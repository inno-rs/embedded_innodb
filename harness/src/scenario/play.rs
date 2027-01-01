//! Plays the steps of a scenario on one engine, in exactly their order.
//!
//! Each session is a thread with a connection of its own. The player gives
//! it one statement at a time and starts the next step only when every
//! statement has ended or is known to wait for a lock.
//!
//! Who waits is asked from the lock system and never guessed from the time:
//! nothing can happen any more when as many transactions are suspended in
//! a lock wait as there are statements that have not ended.
//!
//! In a simulation ([`Stage::Simulated`]) the sessions are tasks and not
//! threads, because the simulated machine has only one. The player is the
//! same: it is written as a future, which never has to wait if the sessions
//! are threads ([`play`]).

use std::{
    any::Any,
    collections::{BTreeMap, HashMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    rc::Rc,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, Sender, TryRecvError, channel},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    time::{Instant, sleep},
};

use innodb::lock::lock0lock::LockSys;

use super::{
    Step,
    table::{Table, count, show_row},
};
use crate::{
    engine::{
        DbErr, Engine, Key, Lsn, OpResult, Row, ScanSpec, SharedEngine,
        TrxLevel,
    },
    innodb_engine::{self, Db},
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
    /// Statements of several sessions, each in the order of its session. If
    /// `power_fails`, the power fails at a random moment meanwhile.
    Together {
        steps: Vec<Step>,
        power_fails: bool,
    },
    /// A statement that had to wait has ended: as it says itself, or with
    /// an error.
    WaitEnds {
        session: String,
        error: Option<DbErr>,
    },
    /// The table has the rows of one of the lists.
    Contents {
        table: String,
        lists: Vec<Vec<Row>>,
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

/// How the engine goes down, which is carried out in `run.rs` and
/// `simulate.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Crash {
    /// The process ends at once and does nothing more.
    ProcessKilled,
    /// And what was not synced is lost, or left in part.
    PowerFails,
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
    DoneOr(DbErr),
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

/// What the scenario is played on.
#[derive(Clone)]
pub(super) enum Stage {
    /// An engine whose statements block the thread. Each session has one.
    Threads(&'static dyn SharedEngine),
    /// An engine on a simulated machine, on whose thread everything runs.
    Simulated(Arc<Db>, Rc<dyn Chance>),
}

/// What the seed of a simulation decides.
pub(super) trait Chance {
    /// A random number below `n`.
    fn below(&self, n: u64) -> u64;
    /// The power fails soon.
    fn fail_soon(&self);
}

/// A connection of a session.
enum Connection<'a> {
    Blocking(Box<dyn Engine + 'a>),
    Simulated(innodb_engine::Connection),
}

/// Calls a method that [`Engine`] and [`innodb_engine::Connection`] have.
macro_rules! call {
    ($c:ident.$method:ident($($arg:expr),*)) => {
        match $c {
            Connection::Blocking(c) => c.$method($($arg),*),
            Connection::Simulated(c) => c.$method($($arg),*).await,
        }
    };
}

impl Stage {
    fn connect(&self) -> Connection<'static> {
        match self {
            Stage::Threads(engine) => Connection::Blocking(engine.connect()),
            Stage::Simulated(db, _) => Connection::Simulated(
                innodb_engine::Connection::new(db.clone()),
            ),
        }
    }

    fn lock_sys(&self) -> Option<&LockSys> {
        match self {
            Stage::Threads(engine) => engine.lock_sys(),
            Stage::Simulated(db, _) => db.lock_sys(),
        }
    }

    fn keep_history(&self) -> OpResult<()> {
        match self {
            Stage::Threads(engine) => engine.keep_history(),
            Stage::Simulated(db, _) => db.keep_history(),
        }
    }

    async fn trim_history(&self, lsn: Lsn) -> OpResult<()> {
        match self {
            Stage::Threads(engine) => engine.trim_history(lsn),
            Stage::Simulated(db, _) => db.trim_history(lsn).await,
        }
    }

    async fn validate(&self, table: &str) -> Result<(), String> {
        match self {
            Stage::Threads(engine) => engine.validate(table),
            Stage::Simulated(db, _) => db.validate(table).await,
        }
    }

    /// Starts the thread or the task of a session.
    fn start_session(
        &self,
        name: &str,
        moments: Moments,
        ops: UnboundedReceiver<(Op, Duration)>,
        events: Sender<Event>,
    ) {
        match self {
            Stage::Threads(engine) => {
                let (engine, session) = (*engine, name.to_owned());
                std::thread::Builder::new()
                    .name(session.clone())
                    .spawn(move || {
                        run_session(engine, &session, &moments, ops, &events)
                    })
                    .expect("a thread for a session");
            }
            Stage::Simulated(..) => {
                let session = name.to_owned();
                tokio::task::spawn_local(simulate_session(
                    self.connect(),
                    session,
                    moments,
                    ops,
                    events,
                ));
            }
        }
    }

    /// The next event, unless none comes for `limit`. (The player has a
    /// sender, so the channel is never closed.)
    async fn next_event(
        &self,
        events: &Receiver<Event>,
        limit: Duration,
    ) -> Option<Event> {
        match self {
            Stage::Threads(_) => events.recv_timeout(limit).ok(),
            Stage::Simulated(..) => {
                // The time is simulated, so to sleep costs nothing.
                let end = Instant::now() + limit;
                loop {
                    match events.try_recv() {
                        Err(TryRecvError::Empty) if Instant::now() < end => {
                            sleep(Duration::from_millis(1)).await;
                        }
                        event => return event.ok(),
                    }
                }
            }
        }
    }

    /// A random number below `n`. Threads are random enough themselves.
    fn below(&self, n: usize) -> usize {
        match self {
            Stage::Threads(_) => 0,
            Stage::Simulated(_, chance) => chance.below(n as u64) as usize,
        }
    }
}

struct SessionState<'a> {
    /// Statements, each with the time to wait before it.
    ops: UnboundedSender<(Op, Duration)>,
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
    stage: Stage,
    say: &'a mut dyn FnMut(String),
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

/// [`play_on`] an engine whose statements block, on this thread.
pub(super) fn play(
    steps: &[(&'static str, Step)],
    from: usize,
    engine: &'static dyn SharedEngine,
    moments: &Moments,
    limit: Duration,
    say: &mut dyn FnMut(String),
) -> End {
    let stage = Stage::Threads(engine);
    finish(play_on(steps, from, stage, moments, limit, say))
}

/// The result of a future that blocks where others would wait.
fn finish<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result,
        Poll::Pending => unreachable!("only a simulation waits"),
    }
}

/// Plays the steps from number `from` on `stage`, whose engine has just started,
/// and gives the story to `say` line by line. `moments` are those of the
/// steps before, and get the new ones.
///
/// If nothing happens for `limit`, the scenario fails. It is only there to
/// notice a hang: the threads of the sessions are then left behind, and
/// that is why the engine must live for ever.
pub(super) async fn play_on(
    steps: &[(&'static str, Step)],
    from: usize,
    stage: Stage,
    moments: &Moments,
    limit: Duration,
    say: &mut dyn FnMut(String),
) -> End {
    let (sender, events) = channel();
    if let Some(locks) = stage.lock_sys() {
        let sender = sender.clone();
        locks.on_suspend(move || {
            // Fails when the scenario is over.
            let _ = sender.send(Event::Suspended);
        });
    }
    let mut player = Player {
        stage,
        say,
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
    for (n, (word, step)) in steps.iter().enumerate().skip(from) {
        let after_crash = from > 0 && n == from;
        let result = match (after_crash, &step.action) {
            (true, Action::Restart) => Ok("ok".into()),
            (true, _) => {
                Err(failure("the_engine_restarts()", "a crashed engine"))
            }
            (false, Action::Together { steps, power_fails }) => {
                (player.say)(line(word, &step.text, ""));
                if !player.together(steps, *power_fails).await {
                    return End::Failed;
                }
                if *power_fails {
                    return End::CrashBefore(n + 1);
                }
                continue;
            }
            (false, action) => player.step(action).await,
        };
        if !player.tell(word, &step.text, result) {
            return End::Failed;
        }
        if let Action::Crash(_) = step.action {
            // A crash leaves no time to close a connection. That would roll its
            // transaction back, and who waits for it would go on.
            std::mem::forget(player.sessions);
            return End::CrashBefore(n + 1);
        }
    }
    match player.end() {
        Ok(()) => End::Passed,
        Err(f) => {
            player.tell("end", "", Err(f));
            End::Failed
        }
    }
}

impl<'a> Player<'a> {
    /// Says how a step went, and returns whether the story goes on.
    fn tell(
        &mut self,
        word: &str,
        text: &str,
        result: Result<String, Failure>,
    ) -> bool {
        match result {
            Ok(outcome) => {
                (self.say)(line(word, text, &outcome));
                true
            }
            Err(f) => {
                (self.say)(line(word, text, "FAILED"));
                explain(&f).into_iter().for_each(&mut self.say);
                false
            }
        }
    }

    /// Does one step; its outcome in a word or two.
    async fn step(&mut self, action: &'a Action) -> Result<String, Failure> {
        if !matches!(action, Action::WaitEnds { .. }) {
            self.nobody_went_on("this step")?;
        }
        match action {
            Action::Create(table) => {
                self.create(table)
                    .await
                    .map_err(|found| failure("a new table", found))?;
                self.tables.insert(&table.name, table);
                Ok(String::new())
            }
            Action::Statement { session, op, expected, waits } => {
                self.statement(session, op, expected, *waits).await
            }
            Action::WaitEnds { session, error } => {
                self.wait_ends(session, *error)
            }
            Action::Contents { table, lists } => {
                let t = self.table(table)?;
                let mut rows = lists.iter().flatten();
                rows.try_for_each(|r| t.check_row(r)).map_err(wrong)?;
                let found = self.read(t, None).await;
                one_of(lists, found)
            }
            Action::IndexesValid => {
                for table in self.tables.values() {
                    self.check_indexes(table)
                        .await
                        .map_err(|found| failure("valid indexes", found))?;
                }
                Ok("ok".into())
            }
            Action::Together { .. } => unreachable!("the caller does it"),
            // The caller does the rest.
            Action::Crash(_) => Ok("ok".into()),
            Action::Restart => Err(wrong("an engine that runs")),
            Action::KeepHistory => {
                self.stage
                    .keep_history()
                    .map_err(|e| failure("ok", error_name(e)))?;
                self.keeps_history = true;
                Ok("ok".into())
            }
            Action::TrimHistory { before } => {
                let lsn = self.moment(before)?;
                self.stage
                    .trim_history(lsn)
                    .await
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

    async fn create(&self, table: &Table) -> Result<(), String> {
        let schema = table.schema()?;
        table.rows.iter().try_for_each(|r| table.check_row(r))?;
        let c = &mut self.stage.connect();
        let name = table.full_name();
        call!(c.create_table(&schema)).map_err(error_name)?;
        call!(c.begin(TrxLevel::RepeatableRead)).map_err(error_name)?;
        for row in &table.rows {
            call!(c.insert(&name, row)).map_err(|e| {
                format!("{} for {}", error_name(e), show_row(row))
            })?;
        }
        call!(c.commit()).map_err(error_name)
    }

    /// The committed rows of a table, in the order of an index.
    async fn read(
        &self,
        table: &Table,
        index: Option<&str>,
    ) -> OpResult<Vec<Row>> {
        let c = &mut self.stage.connect();
        call!(c.begin(TrxLevel::RepeatableRead))?;
        let all = ScanSpec::full(index);
        let rows = call!(c.scan(&table.full_name(), &all))?;
        call!(c.commit())?;
        Ok(rows)
    }

    async fn check_indexes(&self, table: &Table) -> Result<(), String> {
        let sorted = async |index| {
            let rows = self.read(table, index).await;
            let mut rows = rows.map_err(error_name)?;
            rows.sort();
            Ok::<_, String>(rows)
        };
        let rows = sorted(None).await?;
        for index in table.index_names() {
            let entries = sorted(Some(index)).await?;
            if entries != rows {
                let (rows, entries) = show_rows(&rows, &entries);
                return Err(format!(
                    "{}.{index} gives {entries}, and the table has {rows}",
                    table.name
                ));
            }
        }
        self.stage.validate(&table.full_name()).await
    }

    /// The state of a session, whose thread or task starts when it is first
    /// used.
    fn session(&mut self, name: &'a str) -> &mut SessionState<'a> {
        self.sessions.entry(name).or_insert_with(|| {
            let (ops, todo) = unbounded_channel();
            let (moments, events) =
                (self.moments.clone(), self.sender.clone());
            self.stage.start_session(name, moments, todo, events);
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

    /// Gives a session a statement, which it starts after `delay`.
    fn start(
        &mut self,
        name: &'a str,
        op: &Op,
        expected: &Expected,
        delay: Duration,
    ) -> Result<(), Failure> {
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
        session.running = true;
        let sent = session.ops.send((op.clone(), delay));
        sent.expect("the session waits for it");
        Ok(())
    }

    /// Looks at the end of a statement; the outcome in a word or two.
    fn ended(
        &self,
        op: &Op,
        expected: &Expected,
        answer: &Answer,
    ) -> Result<String, Failure> {
        let outcome = judge(expected, answer)?;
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

    async fn statement(
        &mut self,
        name: &'a str,
        op: &Op,
        expected: &'a Expected,
        waits: bool,
    ) -> Result<String, Failure> {
        let times_out = !waits
            && matches!(expected, Expected::Error(DbErr::LockWaitTimeout));
        // Before the statement starts, because a wait reads it once.
        self.set_lock_wait_timeout(times_out);
        self.start(name, op, expected, Duration::ZERO)?;
        self.settle(times_out.then_some(name)).await?;
        self.set_lock_wait_timeout(false);

        let session = self.session(name);
        match (session.answer.take(), waits) {
            (Some(answer), false) => self.ended(op, expected, &answer),
            (None, true) => {
                session.waits_for = Some(expected);
                Ok("waits".into())
            }
            (Some(answer), true) => Err(failure(WAIT, show_answer(&answer))),
            (None, false) => Err(failure(show_expected(expected), WAIT)),
        }
    }

    /// Plays [`Action::Together`]: every session begins its next statement
    /// when its last one has ended, and in a simulation also waits for a
    /// random time. Tells how each statement ended. Returns whether the story
    /// goes on.
    async fn together(
        &mut self,
        steps: &'a [Step],
        power_fails: bool,
    ) -> bool {
        if let Err(f) = self.nobody_went_on("this step") {
            return self.tell("", "", Err(f));
        }
        let mut todo = BTreeMap::<&str, VecDeque<&Step>>::new();
        for step in steps {
            let Action::Statement { session, waits: false, .. } = &step.action
            else {
                let found = "one that is no statement, or that has_to_wait()";
                return self.tell("", &step.text, Err(wrong(found)));
            };
            todo.entry(session).or_default().push_back(step);
        }
        if power_fails && let Stage::Simulated(_, chance) = &self.stage {
            chance.fail_soon();
        }
        // The sessions whose turn it is to begin a statement.
        let mut free: Vec<&str> = todo.keys().copied().collect();
        loop {
            while !free.is_empty() {
                let name = free.swap_remove(self.stage.below(free.len()));
                let Some(step) = todo[name].front() else { continue };
                let Action::Statement { op, expected, .. } = &step.action
                else {
                    unreachable!("only statements are in the list")
                };
                let delay = Duration::from_millis(self.stage.below(10) as u64);
                if let Err(f) = self.start(name, op, expected, delay) {
                    return self.tell("", &step.text, Err(f));
                }
            }
            let busy: Vec<&str> = todo
                .iter()
                .filter_map(|(name, left)| (!left.is_empty()).then_some(*name))
                .collect();
            if busy.is_empty() {
                return true;
            }
            let ended = if self.all_wait() {
                let found = format!("{} wait for ever", busy.join(" and "));
                Err(failure("somebody to go on", found))
            } else {
                self.next_event().await
            };
            let name = match ended {
                Ok(Some(name)) => name,
                Ok(None) => continue,
                Err(f) => {
                    return self.tell("", "everybody goes on", Err(f));
                }
            };
            // (Not one that waited since before this step.)
            let Some((name, left)) = todo
                .iter_mut()
                .find(|(n, left)| **n == name && !left.is_empty())
            else {
                continue;
            };
            let step = left.pop_front().expect("it is not empty");
            let Action::Statement { op, expected, .. } = &step.action else {
                unreachable!("only statements are in the list")
            };
            let session = self.session(name);
            let answer = session.answer.take().expect("it has ended");
            if let (Expected::DoneOr(_), Ok(Err(_))) = (expected, &answer)
                && !session.open
            {
                // Its transaction is over, so it can't go on with it.
                left.clear();
            }
            let result = self.ended(op, expected, &answer);
            if !self.tell("", &step.text, result) {
                return false;
            }
            free.push(name);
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
        if let Some(locks) = self.stage.lock_sys() {
            let timeout = at_once.then_some(Duration::from_millis(1));
            locks.set_lock_wait_timeout(timeout);
        }
    }

    fn running(&self) -> Vec<&'a str> {
        let running = self.sessions.iter().filter(|(_, s)| s.running);
        running.map(|(name, _)| *name).collect()
    }

    /// Every statement that has not ended waits for a lock.
    fn all_wait(&self) -> bool {
        let locks = self.stage.lock_sys();
        locks.is_some_and(|l| l.n_suspended() == self.running().len())
    }

    /// Waits until nothing can happen any more: every statement has ended
    /// or waits for a lock. The one of `must_end` has to end.
    async fn settle(&mut self, must_end: Option<&str>) -> Result<(), Failure> {
        loop {
            let running = self.running();
            let goes_on = must_end.is_some_and(|n| running.contains(&n));
            if running.is_empty() || self.all_wait() && !goes_on {
                return Ok(());
            }
            self.next_event().await?;
        }
    }

    /// Waits for the next event. If a statement has ended, returns its
    /// session.
    async fn next_event(&mut self) -> Result<Option<String>, Failure> {
        match self.stage.next_event(&self.events, self.limit).await {
            Some(Event::Suspended) => Ok(None),
            Some(Event::Finished { session, answer, open }) => {
                let s = self
                    .sessions
                    .get_mut(session.as_str())
                    .expect("only sessions send");
                s.running = false;
                s.answer = Some(answer);
                s.open = open;
                Ok(Some(session))
            }
            None => Err(failure(
                "an end or a wait for a lock",
                format!(
                    "neither for {:?}: {} hangs",
                    self.limit,
                    self.running().join(" or ")
                ),
            )),
        }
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
        (Expected::DoneOr(_), Ok(Ok(_))) => Ok("ok".into()),
        (Expected::Error(e) | Expected::DoneOr(e), Ok(Err(found)))
            if e == found =>
        {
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

/// Compares the rows of a table with several lists, of which one must be
/// right.
fn one_of(
    lists: &[Vec<Row>],
    found: OpResult<Vec<Row>>,
) -> Result<String, Failure> {
    let expected = || {
        let lists = lists.iter().map(|rows| show_rows(rows, rows).0);
        lists.collect::<Vec<_>>().join(", or ")
    };
    let found = found.map_err(|e| failure(expected(), error_name(e)))?;
    match lists {
        [rows] => compare(rows, &found),
        _ => match lists.iter().position(|rows| *rows == found) {
            Some(n) => Ok(outcome_of(n)),
            None => Err(failure(expected(), show_rows(&found, &found).0)),
        },
    }
}

/// The outcome if the rows are those of list number `n`, counted from 0.
pub(super) fn outcome_of(n: usize) -> String {
    format!("ok, as in list {}", n + 1)
}

fn show_expected(expected: &Expected) -> String {
    match expected {
        Expected::Done => "ok".into(),
        Expected::Rows(rows) => show_rows(rows, rows).0,
        Expected::Error(e) => error_name(*e),
        Expected::DoneOr(e) => format!("ok or {}", error_name(*e)),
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
    mut ops: UnboundedReceiver<(Op, Duration)>,
    events: &Sender<Event>,
) {
    let mut connection = Connection::Blocking(engine.connect());
    let mut open = false;
    while let Some((op, _)) = ops.blocking_recv() {
        let answer = catch_unwind(AssertUnwindSafe(|| {
            finish(execute(&mut connection, &op, moments, &mut open))
        }));
        let answer = answer.map_err(|p| panic_text(p.as_ref()));
        let session = session.to_owned();
        if events.send(Event::Finished { session, answer, open }).is_err() {
            return; // The scenario is over.
        }
    }
}

/// The task of a session in a simulation. (There a panic of any task ends
/// the process.)
async fn simulate_session(
    mut connection: Connection<'static>,
    session: String,
    moments: Moments,
    mut ops: UnboundedReceiver<(Op, Duration)>,
    events: Sender<Event>,
) {
    let mut open = false;
    while let Some((op, delay)) = ops.recv().await {
        sleep(delay).await;
        let answer = execute(&mut connection, &op, &moments, &mut open).await;
        let (session, answer) = (session.clone(), Ok(answer));
        if events.send(Event::Finished { session, answer, open }).is_err() {
            return;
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
async fn execute(
    c: &mut Connection<'_>,
    op: &Op,
    moments: &Moments,
    open: &mut bool,
) -> OpResult<Vec<Row>> {
    let done = |()| Vec::new();
    match op {
        Op::Begin(level) => {
            call!(c.begin(*level))?;
            *open = true;
            return Ok(Vec::new());
        }
        Op::BeginAsOf(name) => {
            let lsn = moments.lock().unwrap()[name];
            call!(c.begin_at_lsn(lsn))?;
            *open = true;
            return Ok(Vec::new());
        }
        Op::Commit(None) => {
            *open = false;
            return call!(c.commit()).map(done);
        }
        Op::Commit(Some(name)) => {
            *open = false;
            if let Some(lsn) = call!(c.commit_with_lsn())? {
                moments.lock().unwrap().insert(name.clone(), lsn);
            }
            return Ok(Vec::new());
        }
        // A transaction by itself.
        Op::Truncate(table) => {
            return call!(c.truncate_table(&format!("test/{table}")))
                .map(done);
        }
        Op::Rollback => {
            *open = false;
            return call!(c.rollback()).map(done);
        }
        Op::Savepoint(name) => {
            return call!(c.savepoint(name.as_bytes())).map(done);
        }
        Op::RollbackTo(name) => {
            return call!(c.rollback_to_savepoint(name.as_bytes())).map(done);
        }
        _ => {}
    }
    if !*open {
        call!(c.begin(TrxLevel::RepeatableRead))?;
    }
    let name = |table: &String| format!("test/{table}");
    let result = match op {
        Op::Insert { table, row } => {
            call!(c.insert(&name(table), row)).map(done)
        }
        Op::Update { table, key, row } => {
            call!(c.update(&name(table), key, row)).map(done)
        }
        Op::Delete { table, key } => {
            call!(c.delete(&name(table), key)).map(done)
        }
        Op::Get { table, index, key } => {
            call!(c.get(&name(table), index.as_deref(), key))
        }
        Op::Scan { table, index } => {
            call!(c.scan(&name(table), &ScanSpec::full(index.as_deref())))
        }
        _ => unreachable!("done above"),
    };
    if !*open {
        match result {
            Ok(_) => call!(c.commit())?,
            Err(_) => call!(c.rollback())?,
        }
    } else if let Err(DbErr::Deadlock | DbErr::LockWaitTimeout) = result {
        // The engine has rolled the transaction back; this ends it.
        call!(c.rollback())?;
        *open = false;
    }
    result
}
