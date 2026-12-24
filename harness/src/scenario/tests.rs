//! Tests of the language itself: a scenario that must fail has to fail,
//! and with the right story.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    time::Duration,
};

use super::{
    play::{End, panic_text, play},
    *,
};
use crate::{
    ModelShared, Row, ScanSpec,
    engine::{Engine, Key, OpResult, SharedEngine, TableSchema},
};

fn accounts() -> Table {
    table("accounts")
        .column("id", Int)
        .column("owner", Text(20))
        .column("balance", Int)
        .primary_key(["id"])
        .index("by_owner", ["owner"])
        .rows([(1, "Ada", 100), (2, "Mira", 100)])
}

/// The report of a scenario, which must fail.
#[track_caller]
fn report(scenario: Scenario) -> String {
    let result = catch_unwind(AssertUnwindSafe(|| scenario.run()));
    panic_text(result.expect_err("it must fail").as_ref())
}

/// More than a busy machine ever needs.
const LONG: Duration = Duration::from_secs(60);

/// Plays a scenario on `engine` in this process, where it must fail; the
/// last lines of the story.
fn failure_on(
    engine: impl SharedEngine + 'static,
    limit: Duration,
    scenario: Scenario,
) -> String {
    let mut story = Vec::new();
    let engine = Box::leak(Box::new(engine));
    let end = play(&scenario.steps, engine, limit, &mut |l| story.push(l));
    assert_eq!(end, End::Failed, "{story:#?}");
    story.split_off(story.len() - 3).join("\n")
}

/// The failure of a scenario on the model.
fn failure(scenario: Scenario) -> String {
    failure_on(ModelShared::default(), LONG, scenario)
}

#[test]
fn a_failure_tells_the_story() {
    let [ana, ben] = sessions(["ana", "ben"]);
    let told = report(
        scenario("a wrong story")
            .given(accounts())
            .when(ana.begins(RepeatableRead))
            .when(ben.updates("accounts", 1, (1, "Ada", 80)))
            .then(ana.sees("accounts", 1, (1, "Ada", 100)))
            .when(ana.commits()),
    );
    let expected = "\
a wrong story   [model]
  given  accounts with 2 rows
  when   ana begins (repeatable read)             ok
  when   ben updates accounts 1                   ok
  then   ana sees accounts 1                      FAILED
           expected (1, \"Ada\", 100)
           found    (1, \"Ada\", 80)";
    assert_eq!(told, expected);
}

#[test]
fn success_where_an_error_is_expected_is_a_failure() {
    let ana = session("ana");
    let told = failure(
        scenario("")
            .given(accounts())
            .when(ana.deletes("accounts", 1).fails_with(RecordNotFound)),
    );
    let expected = "  \
  when   ana deletes accounts 1                   FAILED
           expected record not found
           found    ok";
    assert_eq!(told, expected);
}

#[test]
fn an_unexpected_error_is_a_failure() {
    let ana = session("ana");
    let told = failure(
        scenario("")
            .given(accounts())
            .when(ana.inserts("accounts", (1, "Cem", 5))),
    );
    let expected = "  \
  when   ana inserts into accounts (1, \"Cem\", 5)  FAILED
           expected ok
           found    duplicate key";
    assert_eq!(told, expected);
}

#[test]
fn an_open_transaction_at_the_end_is_a_failure() {
    let ana = session("ana");
    let story =
        || scenario("").given(accounts()).when(ana.begins(RepeatableRead));
    let expected = "  \
  end                                             FAILED
           expected ana to commit or roll back
           found    an open transaction";
    assert_eq!(failure(story()), expected);
    story().then(ana.may_stay_open()).run();
}

#[test]
fn mistakes_in_a_step_are_explained() {
    let ana = session("ana");
    let found = |step: Step| {
        let told = failure(scenario("").given(accounts()).when(step));
        told.split_once("found    ").unwrap().1.to_owned()
    };
    assert_eq!(
        found(ana.sees("acounts", 1, (1, "Ada", 100))),
        "no table acounts was given before this step"
    );
    assert_eq!(
        found(ana.inserts("accounts", (3, "Cem"))),
        "accounts has 3 columns, but (3, \"Cem\") has 2"
    );
    assert_eq!(
        found(ana.sees("accounts", "Ada", (1, "Ada", 100))),
        "accounts.id is Int, which (\"Ada\") is not"
    );
    assert_eq!(
        found(ana.finds("accounts", "by_name", "Ada", NO_ROWS)),
        "accounts has no index by_name"
    );
    assert_eq!(found(ana.commits()), "ana is in no transaction");
}

#[test]
fn long_values_and_many_rows_are_shown_in_short() {
    let row = |id: i32| (id, "x", id);
    let all = (1..=200).map(row);
    let told = failure(
        scenario("")
            .given(accounts().rows((3..=200).map(row)))
            .then(the_table("accounts").has(all)),
    );
    let expected = "  \
  then   the table accounts has the rows          FAILED
           expected 200 rows, number 1 is (1, \"x\", 1)
           found    200 rows, number 1 is (1, \"Ada\", 100)";
    assert_eq!(told, expected);
}

/// An engine on which every write hangs or panics.
struct Broken {
    model: ModelShared,
    panics: bool,
}

struct BrokenConnection<'a>(Box<dyn Engine + 'a>, bool);

impl SharedEngine for Broken {
    fn name(&self) -> String {
        "broken".into()
    }

    fn connect(&self) -> Box<dyn Engine + '_> {
        Box::new(BrokenConnection(self.model.connect(), self.panics))
    }
}

impl Engine for BrokenConnection<'_> {
    fn name(&self) -> String {
        "broken".into()
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        self.0.create_table(schema)
    }

    fn begin(&mut self, level: TrxLevel) -> OpResult<()> {
        self.0.begin(level)
    }

    fn commit(&mut self) -> OpResult<()> {
        self.0.commit()
    }

    fn rollback(&mut self) -> OpResult<()> {
        self.0.rollback()
    }

    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.0.savepoint(name)
    }

    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.0.rollback_to_savepoint(name)
    }

    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        self.0.insert(table, row)
    }

    fn update(&mut self, _: &str, _: &Key, _: &Row) -> OpResult<()> {
        assert!(!self.1, "page 7 is on fire");
        loop {
            std::thread::park();
        }
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        self.0.delete(table, pk)
    }

    fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>> {
        self.0.get(table, index, key)
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        self.0.scan(table, spec)
    }
}

#[test]
fn a_hang_and_a_panic_are_failures() {
    let ana = session("ana");
    let on = |panics, limit| {
        let engine = Broken { model: ModelShared::default(), panics };
        let update = ana.updates("accounts", 1, (1, "Ada", 80));
        failure_on(engine, limit, scenario("").given(accounts()).when(update))
    };
    let expected = "  \
  when   ana updates accounts 1                   FAILED
           expected ok
           found    ";
    assert_eq!(
        on(false, Duration::from_millis(100)),
        format!("{expected}no answer for 100ms: it hangs")
    );
    assert_eq!(
        on(true, LONG),
        format!("{expected}a panic: page 7 is on fire")
    );
}
