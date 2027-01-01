//! Tests of the language itself: a scenario that must fail has to fail,
//! and with the right story.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc::{Sender, channel},
    time::Duration,
};

use super::{
    play::{End, Moments, panic_text, play},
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

/// The report of a scenario, which must fail. A test can only have one,
/// because the child process looks for it.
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
    let end = play(
        &scenario.steps,
        0,
        engine,
        &Moments::default(),
        limit,
        &mut |l| story.push(l),
    );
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
    /// Hears of each connection that is closed.
    closed: Option<Sender<()>>,
}

struct BrokenConnection<'a>(Box<dyn Engine + 'a>, bool, Option<Sender<()>>);

impl Drop for BrokenConnection<'_> {
    fn drop(&mut self) {
        if let Some(closed) = &self.2 {
            let _ = closed.send(());
        }
    }
}

impl SharedEngine for Broken {
    fn name(&self) -> String {
        "broken".into()
    }

    fn connect(&self) -> Box<dyn Engine + '_> {
        let connection = self.model.connect();
        let closed = self.closed.clone();
        Box::new(BrokenConnection(connection, self.panics, closed))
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
        let engine =
            Broken { model: ModelShared::default(), panics, closed: None };
        let update = ana.updates("accounts", 1, (1, "Ada", 80));
        failure_on(engine, limit, scenario("").given(accounts()).when(update))
    };
    let expected = "  \
  when   ana updates accounts 1                   FAILED
           expected an end or a wait for a lock
           found    neither for 100ms: ana hangs";
    assert_eq!(on(false, Duration::from_millis(100)), expected);
    let expected = "  \
  when   ana updates accounts 1                   FAILED
           expected ok
           found    a panic: page 7 is on fire";
    assert_eq!(on(true, LONG), expected);
}

/// A story in which ben waits for ana.
fn ben_waits(title: &str) -> Scenario {
    let [ana, ben] = sessions(["ana", "ben"]);
    scenario(title)
        .given(accounts())
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(ben.deletes("accounts", 1).has_to_wait())
}

/// The report of a scenario in which somebody waits, from the step that
/// failed.
fn failure_of_wait(scenario: Scenario) -> String {
    let told = report(scenario);
    let end = "\n  not run on the model: it has no locks to wait for";
    let lines: Vec<&str> = told.strip_suffix(end).unwrap().lines().collect();
    let failed = lines.iter().position(|l| l.ends_with("FAILED"));
    lines[failed.unwrap()..].join("\n")
}

#[test]
fn a_wait_that_goes_on_too_long_is_a_failure() {
    let ben = session("ben");
    let told = report(ben_waits("too early").then(ben.continues()));
    let expected = "\
too early   [innodb, typed keys]
  given  accounts with 2 rows
  when   ana begins (repeatable read)             ok
  when   ana updates accounts 1                   ok
  when   ben deletes accounts 1                   waits
  then   ben continues                            FAILED
           expected ok
           found    ben still waits for a lock
  not run on the model: it has no locks to wait for";
    // The format is another one if the environment asks for it.
    assert_eq!(told.replace("normalized", "typed"), expected);
}

#[test]
fn whoever_waits_can_do_nothing_else() {
    let told = failure_of_wait(
        ben_waits("").then(session("ben").sees_nothing("accounts", 1)),
    );
    let expected = "  \
  then   ben sees accounts 1                      FAILED
           expected a step that is possible here
           found    ben still waits for a lock";
    assert_eq!(told, expected);
}

#[test]
fn nobody_waits_at_the_end() {
    let told =
        failure_of_wait(ben_waits("").then(session("ana").may_stay_open()));
    let expected = "  \
  end                                             FAILED
           expected nobody to wait, or ben.may_stay_open()
           found    ben still waits for a lock";
    assert_eq!(told, expected);
}

#[test]
fn the_end_of_a_wait_must_be_told_at_once() {
    let told = failure_of_wait(
        ben_waits("")
            .when(session("ana").commits())
            .then(the_table("accounts").has(NO_ROWS)),
    );
    let expected = "  \
  then   the table accounts has the rows          FAILED
           expected a step that says how ben's wait ended
           found    this step, and ben no longer waits";
    assert_eq!(told, expected);
}

#[test]
fn the_end_of_a_wait_must_be_told_before_the_end() {
    let told = failure_of_wait(ben_waits("").when(session("ana").commits()));
    let expected = "  \
  end                                             FAILED
           expected a step that says how ben's wait ended
           found    the end, and ben no longer waits";
    assert_eq!(told, expected);
}

#[test]
fn a_wait_must_be_expected() {
    let told = failure_of_wait(
        ben_waits("").when(session("cem").deletes("accounts", 1)),
    );
    let expected = "  \
  when   cem deletes accounts 1                   FAILED
           expected ok
           found    a wait for a lock";
    assert_eq!(told, expected);
}

#[test]
fn an_expected_wait_must_come() {
    let told = failure_of_wait(
        scenario("")
            .given(accounts())
            .when(session("ana").deletes("accounts", 1).has_to_wait()),
    );
    let expected = "  \
  when   ana deletes accounts 1                   FAILED
           expected a wait for a lock
           found    ok";
    assert_eq!(told, expected);
}

#[test]
fn a_crash_is_followed_by_a_restart() {
    let told = report(
        scenario("no restart")
            .given(accounts())
            .when(the_engine_crashes())
            .then(all_indexes_are_valid()),
    );
    let expected = "\
no restart   [model]
  given  accounts with 2 rows
  when   the engine crashes                       ok
  then   all indexes are valid                    FAILED
           expected the_engine_restarts()
           found    a crashed engine";
    assert_eq!(told, expected);
    let told =
        failure(scenario("").given(accounts()).when(the_engine_restarts()));
    assert!(told.ends_with("found    an engine that runs"), "{told}");
}

#[test]
fn a_story_goes_on_after_a_crash() {
    let ben = session("ben");
    let told = failure_of_wait(
        ben_waits("")
            .when(the_engine_crashes())
            .when(the_engine_restarts())
            .when(ben.updates("accounts", 1, (1, "Ada", 90)))
            .then(the_table("accounts").has([(1, "Ada", 80)])),
    );
    let expected = "  \
  then   the table accounts has the rows          FAILED
           expected (1, \"Ada\", 80)
           found    (1, \"Ada\", 90), (2, \"Mira\", 100)";
    assert_eq!(told, expected);
}

/// The engine runs for a moment longer, until its process is killed. Nobody
/// may notice that.
#[test]
fn a_crash_closes_no_connection() {
    let (closed, news) = channel();
    let engine = Box::leak(Box::new(Broken {
        model: ModelShared::default(),
        panics: false,
        closed: Some(closed),
    }));
    let story = scenario("")
        .given(accounts())
        .when(session("ana").begins(RepeatableRead))
        .when(the_engine_crashes());
    let moments = Moments::default();
    let end = play(&story.steps, 0, engine, &moments, LONG, &mut |_| ());
    assert_eq!(end, End::CrashBefore(3));
    // Only the one that made the table is closed, and not that of ana.
    let wait = Duration::from_millis(300);
    let closed = std::iter::from_fn(|| news.recv_timeout(wait).ok());
    assert_eq!(closed.count(), 1);
}

/// A story with a moment called "yesterday", when Ada had 80, and now 60.
fn yesterday(title: &str) -> Scenario {
    let ana = session("ana");
    scenario(title)
        .given(accounts())
        .given(the_engine_keeps_history())
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(ana.commits().remembered_as("yesterday"))
        .when(ana.updates("accounts", 1, (1, "Ada", 60)))
}

#[test]
fn a_wrong_past_is_a_failure() {
    let ben = session("ben");
    let told = report(
        yesterday("yesterday is not today")
            .when(ben.begins_as_of("yesterday"))
            .then(ben.sees("accounts", 1, (1, "Ada", 60))),
    );
    let expected = "\
yesterday is not today   [innodb, typed keys]
  given  accounts with 2 rows
  given  the engine keeps history                 ok
  when   ana begins (repeatable read)             ok
  when   ana updates accounts 1                   ok
  when   ana commits, remembered as yesterday     ok
  when   ana updates accounts 1                   ok
  when   ben begins as of yesterday               ok
  then   ben sees accounts 1                      FAILED
           expected (1, \"Ada\", 60)
           found    (1, \"Ada\", 80)
  not run on the model: it can't read the past";
    // The format is another one if the environment asks for it.
    assert_eq!(told.replace("normalized", "typed"), expected);
}

#[test]
fn a_moment_that_is_gone_is_a_failure() {
    let ben = session("ben");
    let told = report(
        yesterday("")
            .when(the_engine_crashes())
            .when(the_engine_restarts())
            .when(ben.begins_as_of("yesterday")),
    );
    let expected = "  \
  when   the engine restarts                      ok
  when   ben begins as of yesterday               FAILED
           expected ok
           found    missing history
  not run on the model: it can't read the past";
    assert!(told.ends_with(expected), "{told}");
}

#[test]
fn a_moment_needs_a_change() {
    let ana = session("ana");
    let told = report(
        scenario("")
            .given(accounts())
            .given(the_engine_keeps_history())
            .when(ana.begins(RepeatableRead))
            .when(ana.commits().remembered_as("yesterday")),
    );
    let expected = "  \
  when   ana commits, remembered as yesterday     FAILED
           expected a transaction that changed something
           found    one that changed nothing, and has no moment
  not run on the model: it can't read the past";
    assert!(told.ends_with(expected), "{told}");
}

#[test]
fn a_moment_has_one_name_for_one_commit() {
    let ana = session("ana");
    let told = report(
        yesterday("")
            .when(ana.begins(RepeatableRead))
            .when(ana.commits().remembered_as("yesterday")),
    );
    let expected = "found    an earlier commit is remembered as yesterday
  not run on the model: it can't read the past";
    assert!(told.ends_with(expected), "{told}");
}

#[test]
fn a_moment_must_be_remembered_first() {
    let ana = session("ana");
    let told = failure(
        scenario("")
            .given(accounts())
            .when(ana.begins(RepeatableRead))
            .when(ana.commits().remembered_as("yesterday")),
    );
    let expected = "  \
  when   ana commits, remembered as yesterday     FAILED
           expected the_engine_keeps_history() before this step
           found    an engine that keeps no history";
    assert_eq!(told, expected);
    for step in [
        ana.begins_as_of("yesterday"),
        the_engine_trims_history_before("yesterday"),
    ] {
        let told = failure(scenario("").when(step));
        let found =
            "found    no commit was remembered as yesterday before this step";
        assert!(told.ends_with(found), "{told}");
    }
}

#[test]
fn only_statements_that_do_not_wait_happen_at_the_same_time() {
    let ana = session("ana");
    let found = |step: Step| {
        let steps = at_the_same_time(ana.deletes("accounts", 2)).and(step);
        let told = failure(scenario("").given(accounts()).when(steps));
        told.split_once("found    ").unwrap().1.to_owned()
    };
    let expected = "one that is no statement, or that has_to_wait()";
    assert_eq!(found(the_table("accounts").has(NO_ROWS)), expected);
    let waits = session("ben").deletes("accounts", 1).has_to_wait();
    assert_eq!(found(waits), expected);
}

#[test]
fn an_error_that_may_come_is_not_every_error() {
    let ana = session("ana");
    let twice = || ana.inserts("accounts", (1, "Cem", 5));
    scenario("a row that may be there")
        .given(accounts())
        .when(twice().may_fail_with(DuplicateKey))
        .when(ana.deletes("accounts", 1).may_fail_with(RecordNotFound))
        .run();
    let told = failure(
        scenario("").given(accounts()).when(twice().may_fail_with(Deadlock)),
    );
    let expected = "  \
  when   ana inserts into accounts (1, \"Cem\", 5)  FAILED
           expected ok or deadlock
           found    duplicate key";
    assert_eq!(told, expected);
}

#[cfg(target_os = "linux")]
mod simulation {
    use std::{collections::BTreeSet, panic::Location};

    use super::*;
    use crate::formats::TYPED;

    /// Ana changes one row while Ben changes the other.
    fn both_at_once() -> Together {
        let [ana, ben] = sessions(["ana", "ben"]);
        at_the_same_time([
            ana.updates("accounts", 1, (1, "Ada", 1)),
            ana.updates("accounts", 1, (1, "Ada", 2)),
        ])
        .and(ben.updates("accounts", 2, (2, "Mira", 1)))
        .and(ben.updates("accounts", 2, (2, "Mira", 2)))
    }

    /// The last line has a hash of all that the disk did.
    #[test]
    fn a_seed_always_tells_the_same_story() {
        let story =
            scenario("a schedule").given(accounts()).when(both_at_once());
        let place = Location::caller();
        let (id, test) = story.begin(place).expect("this is the only one");
        let tell = |seed| {
            let (end, told) =
                story.simulate_seed(&TYPED, seed, None, &test, &id);
            assert_eq!(end, End::Passed, "{told:#?}");
            told
        };
        let mut orders = BTreeSet::new();
        for seed in 1..=5 {
            let told = tell(seed);
            assert_eq!(told, tell(seed));
            assert!(told.last().unwrap().contains("hash"), "{told:#?}");
            orders.insert(told[..told.len() - 1].to_vec());
        }
        assert!(orders.len() > 1, "{orders:#?}");
    }

    #[test]
    fn a_failure_tells_the_seed_and_when_the_power_failed() {
        let ana = session("ana");
        let told = report(
            scenario("a wrong hope")
                .given(accounts())
                .when(the_power_fails_during(ana.deletes("accounts", 1)))
                .when(the_engine_restarts())
                .then(the_table("accounts").has(NO_ROWS)),
        );
        let lines: Vec<&str> = told.lines().collect();
        assert!(
            lines[0].starts_with("a wrong hope   [simulation, "),
            "{told}"
        );
        assert!(lines[0].contains(" keys, TURMOIL_SEED="), "{told}");
        let during = "  when   the power fails at some moment of";
        assert_eq!(lines[2], during, "{told}");
        let fails = |l: &&str| l.starts_with("         the power fails  ");
        assert!(lines.iter().any(fails), "{told}");
        assert!(told.contains("           expected no row\n"), "{told}");
    }

    #[test]
    fn a_list_that_is_never_right_is_a_failure() {
        let told = report(
            scenario("a list too many")
                .given(accounts())
                .when(the_power_fails())
                .when(the_engine_restarts())
                .then(the_table("accounts").has_one_of([
                    vec![(1, "Ada", 100), (2, "Mira", 100)],
                    vec![(1, "Ada", 100)],
                ])),
        );
        assert!(told.contains("no seed has led to this"), "{told}");
        assert!(told.ends_with("ok, as in list 2"), "{told}");
    }

    /// What a killed process left without a sync is still not durable. The
    /// restart must take care of that, before it confirms anything.
    #[test]
    fn the_power_can_fail_after_a_kill() {
        let [ana, ben] = sessions(["ana", "ben"]);
        scenario("a commit survives a kill, and then a power failure")
            .given(accounts())
            .when(ana.updates("accounts", 1, (1, "Ada", 80)))
            .when(ben.begins(RepeatableRead))
            .when(ben.deletes("accounts", 2))
            .when(the_engine_crashes())
            .when(the_engine_restarts())
            .when(the_power_fails())
            .when(the_engine_restarts())
            .then(
                the_table("accounts").has([(1, "Ada", 80), (2, "Mira", 100)]),
            )
            .then(all_indexes_are_valid())
            .run();
    }
}
