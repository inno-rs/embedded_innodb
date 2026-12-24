//! A small language for end-to-end tests that read like a story: what is
//! given, what happens, and what must be true afterwards.
//!
//! ```no_run
//! use harness::scenario::*;
//!
//! let [ana, ben] = sessions(["ana", "ben"]);
//! let accounts = table("accounts")
//!     .column("id", Int)
//!     .column("owner", Text(20))
//!     .column("balance", Int)
//!     .primary_key(["id"]);
//!
//! scenario("nobody sees a change before it is committed")
//!     .given(accounts.rows([(1, "Ada", 100), (2, "Mira", 100)]))
//!     .when(ana.begins(RepeatableRead))
//!     .when(ana.updates("accounts", 1, (1, "Ada", 80)))
//!     .then(ben.sees("accounts", 1, (1, "Ada", 100)))
//!     .when(ana.commits())
//!     .then(ben.sees("accounts", 1, (1, "Ada", 80)))
//!     .run();
//! ```
//!
//! A scenario is a list of steps. [`Scenario::run`] runs it on the model,
//! on our engine in every key format, and with the feature `c-oracle` on
//! the C library. If the power fails in it ([`the_power_fails`]) or sessions
//! do something [`at_the_same_time`], it also runs in a simulation, once for
//! each of many seeds. The page "Scenario tests" of the book explains all the
//! words and how to add new ones.
//!
//! A scenario that is not run is noticed by the compiler:
//!
//! ```compile_fail
//! #![deny(unused_must_use)]
//! harness::scenario::scenario("nobody runs this");
//! ```

mod play;
mod run;
#[cfg(target_os = "linux")]
mod simulate;
mod table;
#[cfg(test)]
mod tests;

pub use self::{
    Type::{Blob, Int, Text},
    table::{NO_ROWS, NULL, Table, Type, Values, table},
};
use self::{
    play::{Action, Crash, Expected, Op, error_name},
    table::{count, show_key, show_row},
};
pub use crate::{
    engine::{
        DbErr::{
            self, Deadlock, DuplicateKey, LockWaitTimeout, MissingHistory,
            Readonly, RecordNotFound,
        },
        TblFmt::{self, Compact, Dynamic, Redundant},
        TrxLevel::{
            self, ReadCommitted, ReadUncommitted, RepeatableRead, Serializable,
        },
    },
    row,
};
/// A bug that [`Scenario::finds`] switches on in the engine.
#[cfg(target_os = "linux")]
pub use innodb::tests::test0machine::Plant as Mistake;

/// One step of a scenario: something that happens, or something that must
/// be true. Every step has an expected outcome.
#[derive(Clone, Debug)]
#[must_use = "a step does nothing until it is part of a scenario"]
pub struct Step {
    /// The step as a sentence, for the report.
    text: String,
    action: Action,
}

impl Step {
    fn new(text: impl Into<String>, action: Action) -> Step {
        Step { text: text.into(), action }
    }

    /// The statement must fail with `error`.
    #[track_caller]
    pub fn fails_with(mut self, error: DbErr) -> Step {
        let Action::Statement { expected, .. } = &mut self.action else {
            panic!("only a statement can fail, not \"{}\"", self.text);
        };
        *expected = Expected::Error(error);
        self
    }

    /// The statement must wait for a lock, and still wait when the next
    /// step starts. A later step says how the wait ends:
    /// [`Session::continues`] or [`Session::fails_with`].
    #[track_caller]
    pub fn has_to_wait(mut self) -> Step {
        let Action::Statement { waits, .. } = &mut self.action else {
            panic!("only a statement can wait, not \"{}\"", self.text);
        };
        *waits = true;
        self
    }

    /// The statement may also fail with `error`. What happens then depends on
    /// who was faster, so this is for [`at_the_same_time`]. If the error ends
    /// the transaction, the session leaves out its other steps there.
    #[track_caller]
    pub fn may_fail_with(mut self, error: DbErr) -> Step {
        match &mut self.action {
            Action::Statement { expected: e @ Expected::Done, .. } => {
                *e = Expected::DoneOr(error);
            }
            _ => panic!("only a write may fail, not \"{}\"", self.text),
        }
        self
    }

    /// Remembers the moment of this commit under a name, for
    /// [`Session::begins_as_of`]. The transaction must have changed
    /// something, and [`the_engine_keeps_history`] must come before.
    #[track_caller]
    pub fn remembered_as(mut self, moment: &str) -> Step {
        let Action::Statement { op: Op::Commit(name), .. } = &mut self.action
        else {
            panic!("only a commit can be remembered, not \"{}\"", self.text);
        };
        *name = Some(moment.into());
        self.text += &format!(", remembered as {moment}");
        self
    }
}

/// One or more steps. Words of one's own can return a [`Step`], or an
/// array or [`Vec`] of them.
pub struct Steps(Vec<Step>);

impl From<Step> for Steps {
    fn from(step: Step) -> Steps {
        Steps(vec![step])
    }
}

impl From<Vec<Step>> for Steps {
    fn from(steps: Vec<Step>) -> Steps {
        Steps(steps)
    }
}

impl<const N: usize> From<[Step; N]> for Steps {
    fn from(steps: [Step; N]) -> Steps {
        Steps(steps.into())
    }
}

impl From<Table> for Steps {
    fn from(table: Table) -> Steps {
        let rows = match table.rows.len() {
            0 => "no rows".into(),
            n => count(n),
        };
        let text = format!("{} with {rows}", table.name);
        Step::new(text, Action::Create(table)).into()
    }
}

/// Steps that happen at the same time, see [`at_the_same_time`].
#[must_use = "a step does nothing until it is part of a scenario"]
pub struct Together {
    steps: Vec<Step>,
    power_fails: bool,
}

impl Together {
    /// Somebody else does these steps meanwhile.
    pub fn and(mut self, steps: impl Into<Steps>) -> Together {
        self.steps.extend(steps.into().0);
        self
    }
}

impl From<Together> for Steps {
    fn from(Together { steps, power_fails }: Together) -> Steps {
        let text = if power_fails {
            "the power fails at some moment of"
        } else {
            "at the same time"
        };
        Step::new(text, Action::Together { steps, power_fails }).into()
    }
}

/// Several sessions do their statements at the same time:
/// `at_the_same_time(ana.transfers(20, 1, 2)).and(ben.deletes("accounts", 1))`.
/// The steps of one session keep their order. What comes afterwards must be
/// true whoever was faster.
///
/// In the simulation each seed has another order, always the same one.
pub fn at_the_same_time(steps: impl Into<Steps>) -> Together {
    Together { steps: steps.into().0, power_fails: false }
}

/// The power fails at a random moment while these steps happen, or right after
/// them. As [`at_the_same_time`] otherwise.
///
/// [`the_engine_restarts`] must be the next step.
pub fn the_power_fails_during(steps: impl Into<Steps>) -> Together {
    Together { steps: steps.into().0, power_fails: true }
}

/// A test that is told in steps. See the module docs.
#[must_use = "a scenario does nothing until `.run()`"]
pub struct Scenario {
    title: String,
    /// Each step with "given", "when" or "then".
    steps: Vec<(&'static str, Step)>,
    /// The bug of the C library that makes it fail.
    c_library_bug: Option<&'static str>,
}

/// Starts a scenario. The title says what is true if it passes.
pub fn scenario(title: &str) -> Scenario {
    Scenario {
        title: title.to_owned(),
        steps: Vec::new(),
        c_library_bug: None,
    }
}

impl Scenario {
    /// What the story starts with, usually a [`table`].
    pub fn given(self, steps: impl Into<Steps>) -> Scenario {
        self.add("given", steps.into())
    }

    /// Something that happens.
    pub fn when(self, steps: impl Into<Steps>) -> Scenario {
        self.add("when", steps.into())
    }

    /// Something that must be true now.
    pub fn then(self, steps: impl Into<Steps>) -> Scenario {
        self.add("then", steps.into())
    }

    /// Skips the C library, which has the bug `why`.
    pub fn fails_on_the_c_library(mut self, why: &'static str) -> Scenario {
        self.c_library_bug = Some(why);
        self
    }

    fn add(mut self, word: &'static str, steps: Steps) -> Scenario {
        self.steps.extend(steps.0.into_iter().map(|s| (word, s)));
        self
    }
}

/// Somebody with a connection of their own, on a thread of its own.
///
/// A statement outside a transaction is a transaction by itself, with
/// REPEATABLE READ. A deadlock and a lock wait timeout roll the whole
/// transaction back, and it is over.
#[derive(Clone, Debug)]
pub struct Session {
    name: String,
}

/// One session, see [`Session`].
pub fn session(name: &str) -> Session {
    Session { name: name.to_owned() }
}

/// Several sessions: `let [ana, ben] = sessions(["ana", "ben"]);`.
pub fn sessions<const N: usize>(names: [&str; N]) -> [Session; N] {
    names.map(session)
}

impl Session {
    fn does(&self, what: String, op: Op, expected: Expected) -> Step {
        let session = self.name.clone();
        let text = format!("{session} {what}");
        Step::new(
            text,
            Action::Statement { session, op, expected, waits: false },
        )
    }

    /// Begins a transaction.
    pub fn begins(&self, level: TrxLevel) -> Step {
        let name = match level {
            ReadUncommitted => "read uncommitted",
            ReadCommitted => "read committed",
            RepeatableRead => "repeatable read",
            Serializable => "serializable",
        };
        let text = format!("begins ({name})");
        self.does(text, Op::Begin(level), Expected::Done)
    }

    /// Begins a transaction that reads the database as it was at a moment
    /// ([`Step::remembered_as`]), and can't write.
    pub fn begins_as_of(&self, moment: &str) -> Step {
        let text = format!("begins as of {moment}");
        self.does(text, Op::BeginAsOf(moment.into()), Expected::Done)
    }

    /// Commits the open transaction.
    pub fn commits(&self) -> Step {
        self.does("commits".into(), Op::Commit(None), Expected::Done)
    }

    /// Rolls the open transaction back.
    pub fn rolls_back(&self) -> Step {
        self.does("rolls back".into(), Op::Rollback, Expected::Done)
    }

    /// Sets a savepoint in the open transaction.
    pub fn sets_savepoint(&self, name: &str) -> Step {
        let text = format!("sets savepoint {name}");
        self.does(text, Op::Savepoint(name.into()), Expected::Done)
    }

    /// Undoes what the open transaction did after the savepoint.
    pub fn rolls_back_to(&self, savepoint: &str) -> Step {
        let text = format!("rolls back to savepoint {savepoint}");
        self.does(text, Op::RollbackTo(savepoint.into()), Expected::Done)
    }

    /// Inserts a row.
    pub fn inserts(&self, table: &str, row: impl Values) -> Step {
        let row = row.values();
        let text = format!("inserts into {table} {}", show_row(&row));
        self.does(
            text,
            Op::Insert { table: table.into(), row },
            Expected::Done,
        )
    }

    /// Puts `row` in the place of the row with the primary key `key`.
    pub fn updates(
        &self,
        table: &str,
        key: impl Values,
        row: impl Values,
    ) -> Step {
        let (key, row) = (key.values(), row.values());
        let text = format!("updates {table} {}", show_key(&key));
        self.does(
            text,
            Op::Update { table: table.into(), key, row },
            Expected::Done,
        )
    }

    /// Deletes the row with the primary key `key`.
    pub fn deletes(&self, table: &str, key: impl Values) -> Step {
        let key = key.values();
        let text = format!("deletes {table} {}", show_key(&key));
        self.does(
            text,
            Op::Delete { table: table.into(), key },
            Expected::Done,
        )
    }

    /// Removes all rows of a table at once, outside a transaction.
    pub fn truncates(&self, table: &str) -> Step {
        let text = format!("truncates {table}");
        self.does(text, Op::Truncate(table.into()), Expected::Done)
    }

    /// Reads the row with the primary key `key`, which must be `row`.
    pub fn sees(
        &self,
        table: &str,
        key: impl Values,
        row: impl Values,
    ) -> Step {
        self.gets(table, None, key.values(), vec![row.values()])
    }

    /// Reads the primary key `key`, which must have no row.
    pub fn sees_nothing(&self, table: &str, key: impl Values) -> Step {
        self.gets(table, None, key.values(), Vec::new())
    }

    /// Reads the rows whose key in the secondary index `index` starts with
    /// `key`, which must be `rows` in the order of the index.
    pub fn finds(
        &self,
        table: &str,
        index: &str,
        key: impl Values,
        rows: impl IntoIterator<Item = impl Values>,
    ) -> Step {
        let rows = rows.into_iter().map(Values::values).collect();
        self.gets(table, Some(index.into()), key.values(), rows)
    }

    /// Reads the whole table, which must have `rows` in the order of the
    /// primary key.
    pub fn sees_all(
        &self,
        table: &str,
        rows: impl IntoIterator<Item = impl Values>,
    ) -> Step {
        self.scans(table, None, rows)
    }

    /// Reads the whole table through the secondary index `index`, which
    /// must give `rows` in the order of the index.
    pub fn sees_all_by(
        &self,
        table: &str,
        index: &str,
        rows: impl IntoIterator<Item = impl Values>,
    ) -> Step {
        self.scans(table, Some(index.into()), rows)
    }

    /// The statement that had to wait has gone on and ended as expected.
    /// This must be said as soon as it is true.
    pub fn continues(&self) -> Step {
        let session = self.name.clone();
        let text = format!("{session} continues");
        Step::new(text, Action::WaitEnds { session, error: None })
    }

    /// The statement that had to wait has failed with `error`.
    pub fn fails_with(&self, error: DbErr) -> Step {
        let session = self.name.clone();
        let text = format!("{session} fails with {}", error_name(error));
        Step::new(text, Action::WaitEnds { session, error: Some(error) })
    }

    /// The session may still wait or have an open transaction at the end
    /// of the scenario, which is an error otherwise.
    pub fn may_stay_open(&self) -> Step {
        let session = self.name.clone();
        Step::new(
            format!("{session} may stay open"),
            Action::MayStayOpen { session },
        )
    }

    fn gets(
        &self,
        table: &str,
        index: Option<String>,
        key: Vec<crate::Value>,
        rows: Vec<crate::Row>,
    ) -> Step {
        let key_text = show_key(&key);
        let text = match &index {
            None => format!("sees {table} {key_text}"),
            Some(i) => format!("finds {table} {key_text} by {i}"),
        };
        let table = table.into();
        self.does(text, Op::Get { table, index, key }, Expected::Rows(rows))
    }

    fn scans(
        &self,
        table: &str,
        index: Option<String>,
        rows: impl IntoIterator<Item = impl Values>,
    ) -> Step {
        let rows = rows.into_iter().map(Values::values).collect();
        let text = match &index {
            None => format!("sees all {table}"),
            Some(i) => format!("sees all {table} by {i}"),
        };
        let table = table.into();
        self.does(text, Op::Scan { table, index }, Expected::Rows(rows))
    }
}

/// A table to say something about, see [`TheTable::has`].
pub struct TheTable {
    name: String,
}

/// Starts a step about the committed rows of a table.
pub fn the_table(name: &str) -> TheTable {
    TheTable { name: name.to_owned() }
}

impl TheTable {
    /// The committed rows are exactly `rows`, in the order of the primary
    /// key.
    pub fn has(self, rows: impl IntoIterator<Item = impl Values>) -> Step {
        let text = format!("the table {} has the rows", self.name);
        self.contents(text, [rows])
    }

    /// The committed rows are those of one of the lists. In a simulation each
    /// list must be the right one for some seed, or the test shows less than
    /// it says.
    pub fn has_one_of(
        self,
        lists: impl IntoIterator<Item = impl IntoIterator<Item = impl Values>>,
    ) -> Step {
        let text = format!("the table {} has one list of rows", self.name);
        self.contents(text, lists)
    }

    fn contents(
        self,
        text: String,
        lists: impl IntoIterator<Item = impl IntoIterator<Item = impl Values>>,
    ) -> Step {
        let values = |rows| Values::values(rows);
        let lists = lists
            .into_iter()
            .map(|rows| rows.into_iter().map(values).collect())
            .collect();
        Step::new(text, Action::Contents { table: self.name, lists })
    }
}

/// The engine crashes: its process is killed. What the process gave to the
/// operating system stays, as after a real crash of a program; this is not
/// a power failure. Statements that wait and open transactions are gone.
///
/// [`the_engine_restarts`] must be the next step.
pub fn the_engine_crashes() -> Step {
    Step::new("the engine crashes", Action::Crash(Crash::ProcessKilled))
}

/// The power fails now: what the engine wrote but didn't sync is lost, or left
/// in part and in any order. See also [`the_power_fails_during`].
///
/// [`the_engine_restarts`] must be the next step.
pub fn the_power_fails() -> Step {
    Step::new("the power fails", Action::Crash(Crash::PowerFails))
}

/// The engine starts again after a crash, and recovery is complete: the
/// transactions that were open are rolled back.
pub fn the_engine_restarts() -> Step {
    Step::new("the engine restarts", Action::Restart)
}

/// From now on the engine keeps the old versions of all rows, until
/// [`the_engine_trims_history_before`] or a crash.
pub fn the_engine_keeps_history() -> Step {
    Step::new("the engine keeps history", Action::KeepHistory)
}

/// The engine forgets what was before a moment ([`Step::remembered_as`]),
/// except what an open transaction still needs. The moment itself can still
/// be read.
pub fn the_engine_trims_history_before(moment: &str) -> Step {
    let text = format!("the engine trims history before {moment}");
    Step::new(text, Action::TrimHistory { before: moment.into() })
}

/// Every index of every table has the rows of its table, and our engine
/// also checks each tree page by page.
pub fn all_indexes_are_valid() -> Step {
    Step::new("all indexes are valid", Action::IndexesValid)
}
