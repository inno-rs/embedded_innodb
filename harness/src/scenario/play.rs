//! Plays the steps of a scenario on one engine, in exactly their order.
//!
//! Each session is a thread with a connection of its own. The player gives
//! it one statement at a time and starts the next step only when every
//! statement has ended or is known to wait for a lock.
//!
//! Who waits is asked from the lock system and never guessed from the time:
//! nothing can happen any more when as many transactions are suspended in
//! a lock wait as there are statements that have not ended.

use std::{
    any::Any,
    collections::{BTreeMap, HashMap},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    time::Duration,
};

use super::{
    Step,
    table::{Table, count, show_row},
};
use crate::engine::{
    DbErr, Engine, Key, Lsn, OpResult, Row, ScanSpec, SharedEngine, TrxLevel,
};

/// What a step does.
#[derive(Clone, Debug)]
pub(super) enum Action {
    Create(Table),
    Statement {
        session: String,
        op: Op,
        expected: Expected,
        waits: bool,
    },
    /// A statement that had to wait has ended: as it says itself, or with
    /// an error.
    WaitEnds {
        session: String,
        error: Option<DbErr>,
    },
    Contents {
        table: String,
        rows: Vec<Row>,
    },
    IndexesValid,
    Crash(Crash),
    Restart,
    KeepHistory,
    TrimHistory {
        before: String,
    },
    MayStayOpen {
        session: String,
    },
}

/// How the engine goes down. Another kind, such as a power failure, is
/// another variant here and is carried out in `run.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Crash {
    /// The process ends at once and does nothing more.
    ProcessKilled,
}

/// A statement of a session. A commit may have a name for its moment, which
/// is then one of the [`Moments`].
#[derive(Clone, Debug)]
pub(super) enum Op {
    Begin(TrxLevel),
    BeginAsOf(String),
    Commit(Option<String>),
    Rollback,
    Savepoint(String),
    RollbackTo(String),
    Insert { table: String, row: Row },
    Update { table: String, key: Key, row: Row },
    Delete { table: String, key: Key },
    Truncate(String),
    Get { table: String, index: Option<String>, key: Key },
    Scan { table: String, index: Option<String> },
}

/// The LSNs of the commits that are remembered, by name.
pub(super) type Moments = Arc<Mutex<BTreeMap<String, Lsn>>>;

/// How a statement must end.
#[derive(Clone, Debug)]
pub(super) enum Expected {
    Done,
    Rows(Vec<Row>),
    Error(DbErr),
}

/// How the story went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    Passed,
    Failed,
    /// The engine must now crash and start again, and the story goes on at
    /// the step with this number.
    CrashBefore(usize),
}

/// Why a step failed, or what the player can't go on from.
pub(super) struct Failure {
    pub expected: String,
    pub found: String,
}

fn failure(expected: impl Into<String>, found: impl Into<String>) -> Failure {
    Failure { expected: expected.into(), found: found.into() }
}

/// How a statement ended: with rows (none for a write), with an error, or
/// with a panic.
type Answer = Result<OpResult<Vec<Row>>, String>;

enum Event {
    Finished {
        session: String,
        answer: Answer,
        /// Whether the session has an open transaction now.
        open: bool,
    },
    /// Some transaction is suspended in a lock wait.
    Suspended,
}

struct SessionState<'a> {
    ops: Sender<Op>,
    /// It has a statement that has not ended.
    running: bool,
    /// How the statement that had to wait must end, until a step says that
    /// it has.
    waits_for: Option<&'a Expected>,
    /// The end of a statement that no step has looked at yet.
    answer: Option<Answer>,
    open: bool,
    may_stay_open: bool,
}

struct Player<'a> {
    engine: &'static dyn SharedEngine,
    /// The tables given so far.
    tables: HashMap<&'a str, &'a Table>,
    sessions: BTreeMap<&'a str, SessionState<'a>>,
    moments: Moments,
    keeps_history: bool,
    events: Receiver<Event>,
    /// For the threads of new sessions.
    sender: Sender<Event>,
    limit: Duration,
}

/// A line of the story: `word`, the step, and its outcome.
pub(super) fn line(word: &str, text: &str, outcome: &str) -> String {
    format!("  {word:<6} {text:<40} {outcome}").trim_end().to_owned()
}

/// The lines below a failed step.
pub(super) fn explain(f: &Failure) -> [String; 2] {
    [
        format!("           expected {}", f.expected),
        format!("           found    {}", f.found),
    ]
}

/// The tables that are given in `steps`.
pub(super) fn tables<'a>(
    steps: &'a [(&'static str, Step)],
) -> impl Iterator<Item = &'a Table> {
    steps.iter().filter_map(|(_, step)| match &step.action {
        Action::Create(table) => Some(table),
        _ => None,
    })
}

/// Plays the steps from number `from` on `engine`, which has just started,
/// and gives the story to `say` line by line. `moments` are those of the
/// steps before, and get the new ones.
///
/// If nothing happens for `limit`, the scenario fails. It is only there to
/// notice a hang: the threads of the sessions are then left behind, and
/// that is why the engine must live for ever.
pub(super) fn play(
    steps: &[(&'static str, Step)],
    from: usize,
    engine: &'static dyn SharedEngine,
    moments: &Moments,
    limit: Duration,
    say: &mut dyn FnMut(String),
) -> End {
    let (sender, events) = channel();
    if let Some(locks) = engine.lock_sys() {
        let sender = sender.clone();
        locks.on_suspend(move || {
            // Fails when the scenario is over.
            let _ = sender.send(Event::Suspended);
        });
    }
    let mut player = Player {
        engine,
        tables: tables(&steps[..from]).map(|t| (t.name.as_str(), t)).collect(),
        sessions: BTreeMap::new(),
        moments: moments.clone(),
        keeps_history: false,
        events,
        sender,
        limit,
    };
    // A wait ends when the story says so.
    player.set_lock_wait_timeout(false);
    // Says how a step went, and whether the story goes on.
    let mut tell =
        |word: &str, text: &str, result: Result<String, Failure>| match result
        {
            Ok(outcome) => {
                say(line(word, text, &outcome));
                true
            }
            Err(f) => {
                say(line(word, text, "FAILED"));
                explain(&f).into_iter().for_each(&mut *say);
                false
            }
        };
    for (n, (word, step)) in steps.iter().enumerate().skip(from) {
        let after_crash = from > 0 && n == from;
        let result = match (after_crash, &step.action) {
            (true, Action::Restart) => Ok("ok".into()),
            (true, _) => {
                Err(failure("the_engine_restarts()", "a crashed engine"))
            }
            (false, action) => player.step(action),
        };
        if !tell(word, &step.text, result) {
            return End::Failed;
        }
        if let Action::Crash(_) = step.action {
            return End::CrashBefore(n + 1);
        }
    }
    match player.end() {
        Ok(()) => End::Passed,
        Err(f) => {
            tell("end", "", Err(f));
            End::Failed
        }
    }
}

impl<'a> Player<'a> {
    /// Does one step; its outcome in a word or two.
    fn step(&mut self, action: &'a Action) -> Result<String, Failure> {
        if !matches!(action, Action::WaitEnds { .. }) {
            self.nobody_went_on("this step")?;
        }
        match action {
            Action::Create(table) => {
                self.create(table)
                    .map_err(|found| failure("a new table", found))?;
                self.tables.insert(&table.name, table);
                Ok(String::new())
            }
            Action::Statement { session, op, expected, waits } => {
                self.statement(session, op, expected, *waits)
            }
            Action::WaitEnds { session, error } => {
                self.wait_ends(session, *error)
            }
            Action::Contents { table, rows } => {
                let t = self.table(table)?;
                rows.iter().try_for_each(|r| t.check_row(r)).map_err(wrong)?;
                let found = self.read(t, None).map_err(|e| {
                    failure(show_rows(rows, rows).0, error_name(e))
                })?;
                compare(rows, &found)
            }
            Action::IndexesValid => {
                for table in self.tables.values() {
                    self.check_indexes(table)
                        .map_err(|found| failure("valid indexes", found))?;
                }
                Ok("ok".into())
            }
            // The caller does it.
            Action::Crash(_) => Ok("ok".into()),
            Action::Restart => Err(wrong("an engine that runs")),
            Action::KeepHistory => {
                self.engine
                    .keep_history()
                    .map_err(|e| failure("ok", error_name(e)))?;
                self.keeps_history = true;
                Ok("ok".into())
            }
            Action::TrimHistory { before } => {
                let lsn = self.moment(before)?;
                self.engine
                    .trim_history(lsn)
                    .map_err(|e| failure("ok", error_name(e)))?;
                Ok("ok".into())
            }
            Action::MayStayOpen { session } => {
                self.session(session).may_stay_open = true;
                Ok(String::new())
            }
        }
    }

    /// What must be true after the last step.
    fn end(&mut self) -> Result<(), Failure> {
        self.nobody_went_on("the end")?;
        for (name, s) in &self.sessions {
            if s.running && !s.may_stay_open {
                return Err(failure(
                    format!("nobody to wait, or {name}.may_stay_open()"),
                    format!("{name} still waits for a lock"),
                ));
            }
            if s.open && !s.may_stay_open {
                return Err(failure(
                    format!("{name} to commit or roll back"),
                    "an open transaction",
                ));
            }
        }
        Ok(())
    }

    /// Every wait that has ended must be told before something else.
    fn nobody_went_on(&self, instead: &str) -> Result<(), Failure> {
        for (name, s) in &self.sessions {
            if s.waits_for.is_some() && !s.running {
                return Err(failure(
                    format!("a step that says how {name}'s wait ended"),
                    format!("{instead}, and {name} no longer waits"),
                ));
            }
        }
        Ok(())
    }

    fn table(&self, name: &str) -> Result<&'a Table, Failure> {
        self.tables.get(name).copied().ok_or_else(|| {
            wrong(format!("no table {name} was given before this step"))
        })
    }

    fn moment(&self, name: &str) -> Result<Lsn, Failure> {
        let lsn = self.moments.lock().unwrap().get(name).copied();
        lsn.ok_or_else(|| {
            wrong(format!(
                "no commit was remembered as {name} before this step"
            ))
        })
    }

    fn create(&self, table: &Table) -> Result<(), String> {
        let schema = table.schema()?;
        table.rows.iter().try_for_each(|r| table.check_row(r))?;
        let mut c = self.engine.connect();
        let name = table.full_name();
        c.create_table(&schema)
            .and_then(|()| c.begin(TrxLevel::RepeatableRead))
            .map_err(error_name)?;
        for row in &table.rows {
            c.insert(&name, row).map_err(|e| {
                format!("{} for {}", error_name(e), show_row(row))
            })?;
        }
        c.commit().map_err(error_name)
    }

    /// The committed rows of a table, in the order of an index.
    fn read(&self, table: &Table, index: Option<&str>) -> OpResult<Vec<Row>> {
        let mut c = self.engine.connect();
        c.begin(TrxLevel::RepeatableRead)?;
        let rows = c.scan(&table.full_name(), &ScanSpec::full(index))?;
        c.commit()?;
        Ok(rows)
    }

    fn check_indexes(&self, table: &Table) -> Result<(), String> {
        let sorted = |index| {
            let mut rows = self.read(table, index).map_err(error_name)?;
            rows.sort();
            Ok::<_, String>(rows)
        };
        let rows = sorted(None)?;
        for index in table.index_names() {
            let entries = sorted(Some(index))?;
            if entries != rows {
                let (rows, entries) = show_rows(&rows, &entries);
                return Err(format!(
                    "{}.{index} gives {entries}, and the table has {rows}",
                    table.name
                ));
            }
        }
        self.engine.validate(&table.full_name())
    }

    /// The state of a session, whose thread starts when it is first used.
    fn session(&mut self, name: &'a str) -> &mut SessionState<'a> {
        self.sessions.entry(name).or_insert_with(|| {
            let (ops, todo) = channel();
            let (engine, events) = (self.engine, self.sender.clone());
            let moments = self.moments.clone();
            let session = name.to_owned();
            std::thread::Builder::new()
                .name(session.clone())
                .spawn(move || {
                    run_session(engine, &session, &moments, &todo, &events)
                })
                .expect("a thread for a session");
            SessionState {
                ops,
                running: false,
                waits_for: None,
                answer: None,
                open: false,
                may_stay_open: false,
            }
        })
    }

    fn statement(
        &mut self,
        name: &'a str,
        op: &Op,
        expected: &'a Expected,
        waits: bool,
    ) -> Result<String, Failure> {
        self.check_op(op, expected)?;
        let session = self.session(name);
        if session.running {
            return Err(wrong(format!("{name} still waits for a lock")));
        }
        match (op, session.open) {
            (Op::Begin(_) | Op::BeginAsOf(_) | Op::Truncate(_), true) => {
                return Err(wrong(format!("{name} is in a transaction")));
            }
            (
                Op::Commit(_)
                | Op::Rollback
                | Op::Savepoint(_)
                | Op::RollbackTo(_),
                false,
            ) => {
                return Err(wrong(format!("{name} is in no transaction")));
            }
            _ => {}
        }
        let times_out = !waits
            && matches!(expected, Expected::Error(DbErr::LockWaitTimeout));
        // Before the statement starts, because a wait reads it once.
        self.set_lock_wait_timeout(times_out);
        let session = self.session(name);
        session.running = true;
        session.ops.send(op.clone()).expect("the session's thread waits");
        self.settle(times_out.then_some(name))?;
        self.set_lock_wait_timeout(false);

        let session = self.session(name);
        match (session.answer.take(), waits) {
            (Some(answer), false) => {
                let outcome = judge(expected, &answer)?;
                if let Op::Commit(Some(name)) = op
                    && self.moment(name).is_err()
                {
                    return Err(failure(
                        "a transaction that changed something",
                        "one that changed nothing, and has no moment",
                    ));
                }
                Ok(outcome)
            }
            (None, true) => {
                session.waits_for = Some(expected);
                Ok("waits".into())
            }
            (Some(answer), true) => Err(failure(WAIT, show_answer(&answer))),
            (None, false) => Err(failure(show_expected(expected), WAIT)),
        }
    }

    /// The statement of `name` that had to wait must have ended.
    fn wait_ends(
        &mut self,
        name: &'a str,
        error: Option<DbErr>,
    ) -> Result<String, Failure> {
        let session = self.session(name);
        let Some(expected) = session.waits_for else {
            return Err(wrong(format!("{name} did not have to wait")));
        };
        let error = error.map(Expected::Error);
        let expected = error.as_ref().unwrap_or(expected);
        let Some(answer) = session.answer.take() else {
            return Err(failure(
                show_expected(expected),
                format!("{name} still waits for a lock"),
            ));
        };
        session.waits_for = None;
        judge(expected, &answer)
    }

    /// Checks the statement against the definition of its table, or its
    /// moment against the story so far.
    fn check_op(&self, op: &Op, expected: &Expected) -> Result<(), Failure> {
        let (table, index, key, row) = match op {
            Op::Insert { table, row } => (table, None, None, Some(row)),
            Op::Update { table, key, row } => {
                (table, None, Some(key), Some(row))
            }
            Op::Delete { table, key } => (table, None, Some(key), None),
            Op::Truncate(table) => (table, None, None, None),
            Op::Get { table, index, key } => {
                (table, index.as_deref(), Some(key), None)
            }
            Op::Scan { table, index } => (table, index.as_deref(), None, None),
            Op::BeginAsOf(name) => return self.moment(name).map(drop),
            Op::Commit(Some(_)) if !self.keeps_history => {
                return Err(failure(
                    "the_engine_keeps_history() before this step",
                    "an engine that keeps no history",
                ));
            }
            Op::Commit(Some(name)) if self.moment(name).is_ok() => {
                return Err(wrong(format!(
                    "an earlier commit is remembered as {name}"
                )));
            }
            _ => return Ok(()),
        };
        let table = self.table(table)?;
        let rows = match expected {
            Expected::Rows(rows) => rows.as_slice(),
            _ => &[],
        };
        row.into_iter()
            .chain(rows)
            .try_for_each(|r| table.check_row(r))
            .and_then(|()| match (key, index) {
                (Some(key), _) => table.check_key(index, key),
                (None, Some(_)) => table.check_key(index, &Key::new()),
                (None, None) => Ok(()),
            })
            .map_err(wrong)
    }

    /// Lock waits that start from now on end at once, or never.
    fn set_lock_wait_timeout(&self, at_once: bool) {
        if let Some(locks) = self.engine.lock_sys() {
            let timeout = at_once.then_some(Duration::from_millis(1));
            locks.set_lock_wait_timeout(timeout);
        }
    }

    /// Waits until nothing can happen any more: every statement has ended
    /// or waits for a lock. The one of `must_end` has to end.
    fn settle(&mut self, must_end: Option<&str>) -> Result<(), Failure> {
        let locks = self.engine.lock_sys();
        loop {
            let running: Vec<&str> = self
                .sessions
                .iter()
                .filter_map(|(name, s)| s.running.then_some(*name))
                .collect();
            let all_wait =
                locks.is_some_and(|l| l.n_suspended() == running.len());
            let goes_on = must_end.is_some_and(|n| running.contains(&n));
            if running.is_empty() || all_wait && !goes_on {
                break;
            }
            match self.events.recv_timeout(self.limit) {
                Ok(Event::Suspended) => {}
                Ok(Event::Finished { session, answer, open }) => {
                    let s = self
                        .sessions
                        .get_mut(session.as_str())
                        .expect("only sessions send");
                    s.running = false;
                    s.answer = Some(answer);
                    s.open = open;
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(failure(
                        "an end or a wait for a lock",
                        format!(
                            "neither for {:?}: {} hangs",
                            self.limit,
                            running.join(" or ")
                        ),
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    unreachable!("the player has a sender")
                }
            }
        }
        Ok(())
    }
}

const WAIT: &str = "a wait for a lock";

/// A step that makes no sense where it is.
fn wrong(found: impl Into<String>) -> Failure {
    failure("a step that is possible here", found)
}

/// Compares the end of a statement with what is expected; the outcome in a
/// word or two.
fn judge(expected: &Expected, answer: &Answer) -> Result<String, Failure> {
    match (expected, answer) {
        (Expected::Done, Ok(Ok(_))) => Ok("ok".into()),
        (Expected::Rows(rows), Ok(Ok(found))) => compare(rows, found),
        (Expected::Error(e), Ok(Err(found))) if e == found => {
            Ok(error_name(*e))
        }
        _ => Err(failure(show_expected(expected), show_answer(answer))),
    }
}

fn show_answer(answer: &Answer) -> String {
    match answer {
        Ok(Ok(rows)) if rows.is_empty() => "ok".into(),
        Ok(Ok(rows)) => show_rows(rows, rows).0,
        Ok(Err(e)) => error_name(*e),
        Err(panic) => format!("a panic: {panic}"),
    }
}

fn compare(expected: &[Row], found: &[Row]) -> Result<String, Failure> {
    if expected == found {
        return Ok("ok".into());
    }
    let (expected, found) = show_rows(expected, found);
    Err(failure(expected, found))
}

fn show_expected(expected: &Expected) -> String {
    match expected {
        Expected::Done => "ok".into(),
        Expected::Rows(rows) => show_rows(rows, rows).0,
        Expected::Error(e) => error_name(*e),
    }
}

/// Two lists of rows, for a report. Of long lists it shows only the first
/// row that is different.
fn show_rows(a: &[Row], b: &[Row]) -> (String, String) {
    const MANY: usize = 5;
    let different = a.iter().zip(b).position(|(a, b)| a != b);
    let first = different.unwrap_or(a.len().min(b.len()));
    let show = |rows: &[Row]| {
        if rows.is_empty() {
            return "no row".into();
        }
        if a.len().max(b.len()) <= MANY {
            let rows: Vec<String> = rows.iter().map(|r| show_row(r)).collect();
            return rows.join(", ");
        }
        match rows.get(first) {
            Some(row) => format!(
                "{}, number {} is {}",
                count(rows.len()),
                first + 1,
                show_row(row)
            ),
            None => count(rows.len()),
        }
    };
    (show(a), show(b))
}

pub(super) fn error_name(e: DbErr) -> String {
    match e {
        DbErr::Deadlock => "deadlock".into(),
        DbErr::LockWait => WAIT.into(),
        DbErr::LockWaitTimeout => "lock wait timeout".into(),
        DbErr::DuplicateKey => "duplicate key".into(),
        DbErr::RecordNotFound => "record not found".into(),
        DbErr::MissingHistory => "missing history".into(),
        DbErr::Readonly => "read-only".into(),
        e => e.name().into(),
    }
}

/// The thread of a session.
fn run_session(
    engine: &'static dyn SharedEngine,
    session: &str,
    moments: &Moments,
    ops: &Receiver<Op>,
    events: &Sender<Event>,
) {
    let mut connection = engine.connect();
    let mut open = false;
    for op in ops {
        let answer = catch_unwind(AssertUnwindSafe(|| {
            execute(connection.as_mut(), &op, moments, &mut open)
        }));
        let answer = answer.map_err(|p| panic_text(p.as_ref()));
        let session = session.to_owned();
        if events.send(Event::Finished { session, answer, open }).is_err() {
            return; // The scenario is over.
        }
    }
}

pub(super) fn panic_text(panic: &(dyn Any + Send)) -> String {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("(without a text)")
        .to_owned()
}

/// Runs one statement. Outside a transaction it gets one of its own.
fn execute(
    c: &mut dyn Engine,
    op: &Op,
    moments: &Moments,
    open: &mut bool,
) -> OpResult<Vec<Row>> {
    let done = |()| Vec::new();
    match op {
        Op::Begin(level) => {
            c.begin(*level)?;
            *open = true;
            return Ok(Vec::new());
        }
        Op::BeginAsOf(name) => {
            let lsn = moments.lock().unwrap()[name];
            c.begin_at_lsn(lsn)?;
            *open = true;
            return Ok(Vec::new());
        }
        Op::Commit(None) => {
            *open = false;
            return c.commit().map(done);
        }
        Op::Commit(Some(name)) => {
            *open = false;
            if let Some(lsn) = c.commit_with_lsn()? {
                moments.lock().unwrap().insert(name.clone(), lsn);
            }
            return Ok(Vec::new());
        }
        // A transaction by itself.
        Op::Truncate(table) => {
            return c.truncate_table(&format!("test/{table}")).map(done);
        }
        Op::Rollback => {
            *open = false;
            return c.rollback().map(done);
        }
        Op::Savepoint(name) => return c.savepoint(name.as_bytes()).map(done),
        Op::RollbackTo(name) => {
            return c.rollback_to_savepoint(name.as_bytes()).map(done);
        }
        _ => {}
    }
    if !*open {
        c.begin(TrxLevel::RepeatableRead)?;
    }
    let name = |table: &String| format!("test/{table}");
    let result = match op {
        Op::Insert { table, row } => c.insert(&name(table), row).map(done),
        Op::Update { table, key, row } => {
            c.update(&name(table), key, row).map(done)
        }
        Op::Delete { table, key } => c.delete(&name(table), key).map(done),
        Op::Get { table, index, key } => {
            c.get(&name(table), index.as_deref(), key)
        }
        Op::Scan { table, index } => {
            c.scan(&name(table), &ScanSpec::full(index.as_deref()))
        }
        _ => unreachable!("done above"),
    };
    if !*open {
        match result {
            Ok(_) => c.commit()?,
            Err(_) => c.rollback()?,
        }
    } else if let Err(DbErr::Deadlock | DbErr::LockWaitTimeout) = result {
        // The engine has rolled the transaction back; this ends it.
        c.rollback()?;
        *open = false;
    }
    result
}
