//! Events: what the engine and the simulated disk did, in order, for a test
//! to check afterwards or to stop at.
//!
//! The engine reports with [`probe!`], right after the fact. Each event is
//! a struct with the facts that a check needs. A test that wants them makes
//! a [`Recorder`] and listens with it on its thread, and later reads the
//! [`Trace`]. The recorder belongs to the test, so it outlives an engine
//! that loses its power. Without a recorder a probe does nothing.
//!
//! ```ignore
//! let events = Recorder::default();
//! let _listening = events.listen();
//! // ... run the engine on this thread ...
//! events.trace().each(|w: &PageWritten, before| {
//!     before
//!         .any(|d: &LogDurable| d.up_to >= w.lsn)
//!         .or_fail(|| format!("{} was written before its log", w.page))
//! });
//! ```
//!
//! [`Recorder::pause_at`] stops the task that reports a certain event, right
//! there, until the test lets it go on.
//!
//! Recording and stopping work only on the thread that listens. That is all
//! of the engine in a simulation, and in a `#[tokio::test]` with one thread.
//!
//! [`probe!`]: crate::ut::ut0probe::probe

use std::{
    any::{Any, TypeId},
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    ops::Deref,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use parking_lot::Mutex;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tokio::{sync::oneshot, task::Id, time::Instant};

use crate::{
    buf::pool::runtime::BoxFuture,
    innodb::innodb0types::{Lsn, PageId, PageNo},
    mtr::mtr0stop::Stop,
};

// ---------------------------------------------------------------------
// What the engine reports.

/// `Trx::commit` has something to write, but has changed nothing yet.
/// `has_pages` says whether it has read the pages that it changes.
#[derive(Debug, Clone)]
pub(crate) struct CommitBegins {
    pub(crate) has_pages: bool,
}

/// `Trx::commit` is done: the transaction may tell its client.
#[derive(Debug, Clone)]
pub(crate) struct TrxCommitted {
    pub(crate) trx: u64,
    /// The end of its commit record, if it wrote anything.
    pub(crate) lsn: Option<Lsn>,
    /// `flush_log_at_trx_commit`: with 1 the commit must be durable now.
    pub(crate) flush_mode: u64,
}

/// An undo record went straight into its page.
#[derive(Debug, Clone)]
pub(crate) struct UndoPut;

/// The log counts as durable up to here. This is the engine's own word;
/// [`LogSynced`] is the disk's.
#[derive(Debug, Clone)]
pub(crate) struct LogDurable {
    pub(crate) up_to: Lsn,
}

/// Recovery has read the log, and is about to apply it.
#[derive(Debug, Clone)]
pub(crate) struct LogRecovered {
    /// Where it began to read.
    pub(crate) checkpoint: Lsn,
    /// The end of what it found. The log goes on from here.
    pub(crate) up_to: Lsn,
}

/// Recovery has replaced a page that was written only in part by its copy
/// in the doublewrite buffer. This is before [`LogRecovered`].
#[derive(Debug, Clone)]
pub(crate) struct TornPageRestored {
    pub(crate) page: PageId,
}

/// Recovery has repeated all changes in the log, and the pages are synced.
/// What open transactions did is still to be undone.
#[derive(Debug, Clone)]
pub(crate) struct PagesRecovered {
    pub(crate) up_to: Lsn,
}

/// A mini-transaction has changed a page in the buffer pool. Its log is
/// `start..end`.
#[derive(Debug, Clone)]
pub(crate) struct PageChanged {
    pub(crate) page: PageId,
    pub(crate) start: Lsn,
    pub(crate) end: Lsn,
}

/// A mini-transaction has committed and released its pages. `lsns` are the
/// start and the end of its log, if it has changed anything.
#[derive(Debug, Clone)]
pub(crate) struct ChangesCommitted {
    pub(crate) lsns: Option<(Lsn, Lsn)>,
}

/// A page has its place in the buffer pool, and is about to be read.
#[derive(Debug, Clone)]
pub(crate) struct PageComesIn {
    pub(crate) page: PageId,
}

/// The buffer pool forgets the changes of a page without writing them,
/// because its tablespace is gone.
#[derive(Debug, Clone)]
pub(crate) struct PageDropped {
    pub(crate) page: PageId,
}

/// A page was written to its place in its data file, not yet synced.
#[derive(Debug, Clone)]
pub(crate) struct PageWritten {
    pub(crate) page: PageId,
    /// The newest change in what was written.
    pub(crate) lsn: Lsn,
}

/// A checkpoint was asked for that begins with a flush of the pages. The
/// engine also makes some without, which begin with [`CheckpointStarted`].
#[derive(Debug, Clone)]
pub(crate) struct CheckpointRequested {
    /// Pages with changes before this are written first (all if `None`).
    pub(crate) flush_to: Option<Lsn>,
}

/// A checkpoint is about to be written: if it reaches the disk, recovery
/// will start at `lsn`.
#[derive(Debug, Clone)]
pub(crate) struct CheckpointStarted {
    pub(crate) lsn: Lsn,
}

/// A checkpoint is on the disk: recovery will start at `lsn`.
#[derive(Debug, Clone)]
pub(crate) struct CheckpointDone {
    pub(crate) lsn: Lsn,
}

/// A rollback has undone a change. It can be the rollback of a statement
/// only.
#[derive(Debug, Clone)]
pub(crate) struct ChangeUndone {
    pub(crate) trx: u64,
    /// The changes of a transaction are counted from 0, and undone
    /// backwards.
    pub(crate) undo_no: u64,
    /// Whether recovery found the transaction open.
    pub(crate) recovered: bool,
}

/// The engine shuts down.
#[derive(Debug, Clone)]
pub(crate) struct ShutdownStarted;

/// A shutdown has waited for the calls that ran. From now on only itself and
/// each [`EngineTaskRuns`] may change something.
#[derive(Debug, Clone)]
pub(crate) struct CallsEnded;

/// The task that reports this belongs to the engine, and a shutdown stops it.
#[derive(Debug, Clone)]
pub(crate) struct EngineTaskRuns {
    pub(crate) name: &'static str,
}

/// A shutdown has done everything.
#[derive(Debug, Clone)]
pub(crate) struct ShutdownEnded;

/// A read view was opened. It doesn't see the changes of the transactions
/// with number `needs_from` and above, and maybe not those of others.
#[derive(Debug, Clone)]
pub(crate) struct ViewOpened {
    pub(crate) view: u64,
    /// The first transaction (by its number, which it gets at the commit)
    /// whose undo log the view may need.
    pub(crate) needs_from: u64,
}

/// A read view was closed.
#[derive(Debug, Clone)]
pub(crate) struct ViewClosed {
    pub(crate) view: u64,
}

/// Purge is about to remove the rows, index entries and large values that
/// an undo record made obsolete.
#[derive(Debug, Clone)]
pub(crate) struct UndoRecPurged {
    /// The number of the transaction that wrote it.
    pub(crate) trx_no: u64,
    pub(crate) undo_no: u64,
}

/// Purge removes the undo log of a transaction.
#[derive(Debug, Clone)]
pub(crate) struct UndoLogFreed {
    pub(crate) trx_no: u64,
}

/// A rollback has turned a row back into the deleted one that it was
/// inserted over, and is about to remove that one.
#[derive(Debug, Clone)]
pub(crate) struct DeletedRowRestored {
    pub(crate) trx: u64,
}

/// An insert turns to the next index of its table, or an update or delete to
/// the next secondary one. It has no latch.
#[derive(Debug, Clone)]
pub(crate) struct NextIndex {
    pub(crate) pos: usize,
}

/// An update without waiting has marked the old entry in this index, and turns
/// to the new one. It has no latch.
#[derive(Debug, Clone)]
pub(crate) struct NextEntry {
    pub(crate) pos: usize,
}

/// A change of a row without waiting isn't in all indexes, or has failed. It
/// has no latch, and nobody knows yet what is left to do.
#[derive(Debug, Clone)]
pub(crate) struct ChangeIsHalf;

/// An update or delete asks for the X lock of its row, which its cursor
/// hasn't. It has the page latched.
#[derive(Debug, Clone)]
pub(crate) struct ChangeLocksRow;

/// A change of a row has found the place for its undo record, and has all its
/// latches.
#[derive(Debug, Clone)]
pub(crate) struct UndoPlaceFound {
    /// It has the tree latched, to split or merge pages.
    pub(crate) in_tree: bool,
}

/// `read_row` has to wait before it can go on with a long value of its row. It
/// has no latch.
#[derive(Debug, Clone)]
pub(crate) struct ReadsLongValue;

/// Purge has found the table of an undo log record.
#[derive(Debug, Clone)]
pub(crate) struct PurgeHasTable {
    pub(crate) table: u64,
}

/// A DROP INDEX or a TRUNCATE has committed its transaction, but isn't done.
#[derive(Debug, Clone)]
pub(crate) struct DdlCommitted;

/// An insert into a unique secondary index has found no other entry with its
/// key. Nothing is latched until it searches for its place.
#[derive(Debug, Clone)]
pub(crate) struct NoDuplicateFound {
    pub(crate) trx: u64,
}

/// A merge has deleted an entry from the insert buffer in a mini-transaction
/// of its own, after the one that inserted it into its page.
#[derive(Debug, Clone)]
pub(crate) struct MergedEntryDeleted;

/// An attempt of a search or of a move of a cursor begins. `n_refs`: how many
/// references there are to its table.
#[derive(Debug, Clone)]
pub(crate) struct SearchBegins {
    pub(crate) n_refs: usize,
}

/// A search or a move of a cursor can't go on without waiting. It is recorded
/// twice if the short way of the interface has met the same.
#[derive(Debug, Clone)]
pub(crate) struct SearchStops {
    pub(crate) stop: Stop,
}

/// A cursor is about to check whether its index is still there, before or after
/// a read.
#[derive(Debug, Clone)]
pub(crate) struct ReadIsChecked;

/// The read-ahead of a scan is about to look for the leaves after or before
/// leaf `from`. It has no latch yet.
#[derive(Debug, Clone)]
pub(crate) struct ScanAheadBegins {
    pub(crate) from: u32,
}

/// It has found `pages`, has gone through `until` of them, and has started
/// `started` reads.
#[derive(Debug, Clone)]
pub(crate) struct ScanReadsAhead {
    /// The id of the index.
    pub(crate) index: u64,
    pub(crate) from: u32,
    pub(crate) window: u32,
    pub(crate) pages: Vec<PageNo>,
    pub(crate) until: usize,
    pub(crate) started: usize,
}

/// The read-ahead of the table for a scan of index `index` is about to look for
/// the rows after lookup `row`. It has no latch yet.
#[derive(Debug, Clone)]
pub(crate) struct RowsAheadBegins {
    pub(crate) index: u64,
    pub(crate) row: u32,
}

/// It was to read for the rows from `first` to `to`. It has found that the rows
/// lead to `pages`, has gone through these up to row `last`, and has started
/// `started` reads.
#[derive(Debug, Clone)]
pub(crate) struct RowsReadAhead {
    /// The id of the index that is scanned.
    pub(crate) index: u64,
    pub(crate) row: u32,
    pub(crate) first: u32,
    pub(crate) to: u32,
    pub(crate) last: u32,
    pub(crate) pages: Vec<PageNo>,
    pub(crate) started: usize,
}

/// A task has found no free frame in the buffer pool and none to evict. It
/// is about to wait for one, but no release of a latch would wake it yet.
#[derive(Debug, Clone)]
pub(crate) struct NoFrameFound;

// ---------------------------------------------------------------------
// What the simulated disk reports.

/// A copy of a page, as its header describes it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PageImage {
    pub(crate) page: PageId,
    pub(crate) lsn: Lsn,
}

impl Debug for PageImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let PageId { space_id, page_no } = self.page;
        write!(f, "{space_id}:{page_no} at LSN {}", self.lsn)
    }
}

/// A file was created. It is empty.
#[derive(Debug, Clone)]
pub(crate) struct FileCreated {
    pub(crate) file: PathBuf,
}

/// The engine has asked for a write, and nothing of it has happened yet.
#[derive(Debug, Clone)]
pub(crate) struct WriteAsked {
    pub(crate) file: PathBuf,
}

/// The engine makes a file longer. It hasn't happened yet.
#[derive(Debug, Clone)]
pub(crate) struct FileExtended {
    pub(crate) file: PathBuf,
    /// The new size in bytes.
    pub(crate) size: u64,
}

/// The disk has renamed a file, and the engine doesn't know yet.
#[derive(Debug, Clone)]
pub(crate) struct FileRenamed;

/// A write to a file has begun: from now on some of it may be on the disk.
#[derive(Debug, Clone)]
pub(crate) struct DiskWrite {
    pub(crate) file: PathBuf,
    pub(crate) offset: u64,
    pub(crate) len: usize,
    /// The pages in it, also those written to the doublewrite buffer.
    pub(crate) pages: Vec<PageImage>,
}

/// A file was synced.
#[derive(Debug, Clone)]
pub(crate) struct FileSynced {
    pub(crate) file: PathBuf,
    /// The pages that this made durable in their own places, so without
    /// the copies in the doublewrite buffer.
    pub(crate) pages: Vec<PageImage>,
}

/// All of the log up to here was synced. Read from the log blocks that the
/// disk was given.
#[derive(Debug, Clone)]
pub(crate) struct LogSynced {
    pub(crate) up_to: Lsn,
}

/// A write to the log files has replaced older log, the newest of which
/// ended here. Read from the log blocks that the disk was given.
#[derive(Debug, Clone)]
pub(crate) struct LogOverwritten {
    pub(crate) up_to: Lsn,
}

/// This checkpoint is durable: from now on recovery starts here or later.
/// Read from what the disk was given.
#[derive(Debug, Clone)]
pub(crate) struct CheckpointSynced {
    pub(crate) lsn: Lsn,
}

/// The engine has died. If the power failed, what was not synced is lost, or
/// left in part. If only the process was killed, all that it wrote is there,
/// but no more durable than before.
#[derive(Debug, Clone)]
pub(crate) struct EngineDied {
    /// The next start can read log that is not durable.
    pub(crate) unsynced_log: bool,
    /// The next start can read pages that are not durable.
    pub(crate) unsynced_pages: bool,
}

// ---------------------------------------------------------------------
// Recording.

/// Anything that can be recorded.
pub(crate) trait Event: Any + Debug + Send + Sync {}
impl<T: Any + Debug + Send + Sync> Event for T {}

#[derive(Debug, Clone)]
struct Recorded {
    /// In which life of the engine, counted from 1.
    life: u32,
    /// The simulated time since that began.
    at: Duration,
    /// The task that has reported it.
    task: Option<Id>,
    event: Arc<dyn Event>,
}

/// Looks at an event. If it is the one that a test waits for, gives it to
/// the test, and returns what the engine then has to wait for.
type Trigger =
    Box<dyn FnMut(&dyn Any) -> Option<oneshot::Receiver<()>> + Send>;

/// Decides what a task waits for between two steps, if anything.
type BetweenSteps = Box<dyn FnMut() -> Option<BoxFuture<'static, ()>> + Send>;

#[derive(Default)]
struct State {
    trace: Trace,
    life: u32,
    /// When this life began, and the time of the last event since.
    began: Option<Instant>,
    at: Duration,
    triggers: Vec<Trigger>,
    /// What the running task has to wait for at its next `probe!(stop)`.
    stops: Vec<oneshot::Receiver<()>>,
    between_steps: Option<BetweenSteps>,
    print: bool,
}

/// Records the events of the threads that listen. Clones share the record.
#[derive(Clone, Default)]
pub(crate) struct Recorder(Arc<Mutex<State>>);

thread_local! {
    static LISTENING: RefCell<Option<Recorder>> = const { RefCell::new(None) };
}

/// Calls `f`, and records nothing of what this thread reports in it.
#[cfg(test)]
pub(crate) fn unheard(f: impl FnOnce()) {
    let recorder = LISTENING.take();
    f();
    LISTENING.set(recorder);
}

/// Ends the recording on this thread when it is dropped.
#[must_use]
pub(crate) struct Listening(());

impl Drop for Listening {
    fn drop(&mut self) {
        LISTENING.take();
    }
}

impl Recorder {
    /// Records what this thread reports from now on.
    pub(crate) fn listen(&self) -> Listening {
        let before = LISTENING.replace(Some(self.clone()));
        assert!(before.is_none(), "this thread has a recorder already");
        Listening(())
    }

    /// A new life of the engine begins, with a clock that starts at zero.
    pub(crate) fn new_life(&self) {
        let mut st = self.0.lock();
        st.life += 1;
        st.began = Some(Instant::now());
        st.at = Duration::ZERO;
    }

    /// A life has ended. What was waited for in it no longer stops anything.
    pub(crate) fn end_life(&self) {
        let mut st = self.0.lock();
        st.triggers.clear();
        st.stops.clear();
        st.between_steps = None;
    }

    /// Prints every event from now on.
    pub(crate) fn print(&self) {
        self.0.lock().print = true;
    }

    /// The events so far.
    pub(crate) fn trace(&self) -> Trace {
        self.0.lock().trace.clone()
    }

    /// Stops the task that reports the next event for which `is_it` holds,
    /// right after the event. Only that task stops, and only once. It goes
    /// on when the [`Stopped`] is dropped, or at once if the test no longer
    /// waits.
    pub(crate) fn pause_at<E: Event + Clone>(
        &self,
        mut is_it: impl FnMut(&E) -> bool + Send + 'static,
    ) -> Pause<E> {
        let (tell, told) = oneshot::channel();
        let mut tell = Some(tell);
        self.0.lock().triggers.push(Box::new(move |event| {
            let event = event.downcast_ref::<E>().filter(|e| is_it(e))?;
            let (go_on, wait) = oneshot::channel();
            let stopped = Stopped { event: event.clone(), _go_on: go_on };
            let _ = tell.take()?.send(stopped);
            Some(wait)
        }));
        Pause(told)
    }

    /// Calls `f` at every event, in the task that reports it, with all that it
    /// has locked there. So `f` can panic. If it returns a channel, the task
    /// waits for that at its next `probe!(stop)`, and `f` isn't called again.
    pub(crate) fn at_each(
        &self,
        mut f: impl FnMut() -> Option<oneshot::Receiver<()>> + Send + 'static,
    ) {
        self.0.lock().triggers.push(Box::new(move |_| f()));
    }

    /// Calls `f` at every `probe!(step)` in this life. The task waits there for
    /// the future that `f` returns.
    pub(crate) fn between_steps(
        &self,
        f: impl FnMut() -> Option<BoxFuture<'static, ()>> + Send + 'static,
    ) {
        self.0.lock().between_steps = Some(Box::new(f));
    }

    fn record(&self, event: impl Event) {
        let mut st = self.0.lock();
        let st = &mut *st;
        // Outside of the runtime there is only the real time.
        if let Some(began) = st.began
            && tokio::runtime::Handle::try_current().is_ok()
        {
            st.at = Instant::now() - began;
        }
        st.triggers.retain_mut(|trigger| match trigger(&event) {
            Some(wait) => {
                st.stops.push(wait);
                false
            }
            None => true,
        });
        let (life, at, task) = (st.life, st.at, tokio::task::try_id());
        let r = Recorded { life, at, task, event: Arc::new(event) };
        if st.print {
            println!("{r}");
        }
        st.trace.push(r);
    }
}

/// An event that a test waits for.
pub(crate) struct Pause<E>(oneshot::Receiver<Stopped<E>>);

impl<E> Pause<E> {
    /// Waits until the engine has stopped there.
    pub(crate) async fn reached(self) -> Stopped<E> {
        self.0.await.expect("the recorder is gone")
    }
}

/// The event at which a task of the engine is stopped, until this is
/// dropped.
#[derive(Debug)]
pub(crate) struct Stopped<E> {
    event: E,
    _go_on: oneshot::Sender<()>,
}

impl<E> Deref for Stopped<E> {
    type Target = E;

    fn deref(&self) -> &E {
        &self.event
    }
}

#[cfg(test)]
tokio::task_local! {
    /// Is set while the read hook of a page runs.
    pub(crate) static READ_HOOK: ();
}

/// Whether this task finishes a page that it has read into the buffer pool.
/// Nobody gets the page before that. If the task waits for a test here, the
/// test must not need the page.
#[cfg(test)]
pub(crate) fn in_read_hook() -> bool {
    READ_HOOK.try_with(|_| ()).is_ok()
}

/// Whether this thread has a recorder.
pub(crate) fn is_recording() -> bool {
    LISTENING.with_borrow(Option::is_some)
}

/// For [`probe!`](crate::ut::ut0probe::probe).
pub(crate) fn record(event: impl Event) {
    LISTENING.with_borrow(|r| r.as_ref().unwrap().record(event));
}

/// For [`probe!`](crate::ut::ut0probe::probe). Gives up the thread only if
/// a test wants the task to stop.
pub(crate) async fn stop_if_asked() {
    let stops = LISTENING.with_borrow(|r| {
        std::mem::take(&mut r.as_ref().unwrap().0.lock().stops)
    });
    for wait in stops {
        // An error: the test has dropped its end.
        let _ = wait.await;
    }
}

/// For [`probe!`](crate::ut::ut0probe::probe): what [`stop_if_asked`] does,
/// and then what the test wants to happen between two steps.
pub(crate) async fn between_steps() {
    stop_if_asked().await;
    let wait = LISTENING.with_borrow(|r| {
        r.as_ref().and_then(|r| r.0.lock().between_steps.as_mut()?())
    });
    if let Some(wait) = wait {
        wait.await;
    }
}

thread_local! {
    static NO_PAUSES: Cell<bool> = const { Cell::new(false) };
}

/// No [`random_pause`] on this thread, for a test that counts how often a task
/// waits, or how long.
pub(crate) struct NoPauses(());

pub(crate) fn no_pauses() -> NoPauses {
    assert!(!NO_PAUSES.replace(true));
    NoPauses(())
}

impl Drop for NoPauses {
    fn drop(&mut self) {
        NO_PAUSES.set(false);
    }
}

/// Pauses in `INNODB_STRESS` of 1000 calls, so that other tasks change what the
/// caller has seen before. That makes rare orders of the tasks likely.
/// `INNODB_STRESS_SEED` chooses other pauses. Called between the steps of
/// a statement, and before each wait for a page, a frame or a latch. Not while
/// the thread has [`NoPauses`].
pub(crate) async fn random_pause() {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let var = |name| std::env::var(name).map_or(0, |s| s.parse().unwrap());
    static SHARE: OnceLock<u32> = OnceLock::new();
    static SEED: OnceLock<u32> = OnceLock::new();
    let share = *SHARE.get_or_init(|| var("INNODB_STRESS"));
    if share == 0 || NO_PAUSES.get() {
        return;
    }
    let seed = *SEED.get_or_init(|| var("INNODB_STRESS_SEED"));
    let call = CALLS.fetch_add(1, Relaxed);
    let mut rng = ChaCha8Rng::seed_from_u64(u64::from(seed) << 32 | call);
    if rng.random_range(0..1000) >= share {
        return;
    }
    if rng.random_bool(0.125) {
        let time = Duration::from_micros(rng.random_range(100..3000));
        tokio::time::sleep(time).await;
    } else {
        for _ in 0..rng.random_range(1..20) {
            tokio::task::yield_now().await;
        }
    }
}

// ---------------------------------------------------------------------
// Checking.

/// What a check says of an event; the error is what is wrong.
pub(crate) type Verdict = Result<(), String>;

pub(crate) trait OrFail {
    /// `Ok` if true, else what `why` says.
    fn or_fail(self, why: impl FnOnce() -> String) -> Verdict;
}

impl OrFail for bool {
    fn or_fail(self, why: impl FnOnce() -> String) -> Verdict {
        if self { Ok(()) } else { Err(why()) }
    }
}

/// The events of a run, in order.
#[derive(Debug, Clone, Default)]
pub(crate) struct Trace {
    events: Vec<Recorded>,
    /// Where the events of each type are.
    by_type: BTreeMap<TypeId, Vec<usize>>,
}

impl std::fmt::Display for Recorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Recorded { life, at, event, .. } = self;
        // A write can have many pages.
        let mut event = format!("{event:?}");
        if let Some((end, _)) = event.char_indices().nth(200) {
            event.truncate(end);
            event += " ...";
        }
        write!(f, "  life {life}, {:.3} s: {event}", at.as_secs_f64())
    }
}

impl Trace {
    fn push(&mut self, r: Recorded) {
        let id = (&*r.event as &dyn Any).type_id();
        self.by_type.entry(id).or_default().push(self.events.len());
        self.events.push(r);
    }

    fn get<E: Event>(&self, i: usize) -> Option<&E> {
        (&*self.events[i].event as &dyn Any).downcast_ref()
    }

    fn places<E: Event>(&self) -> &[usize] {
        self.by_type.get(&TypeId::of::<E>()).map_or(&[], |v| v)
    }

    /// All events of one type.
    pub(crate) fn all<E: Event>(&self) -> impl Iterator<Item = &E> {
        self.places::<E>().iter().map(|&i| self.get(i).unwrap())
    }

    /// All events, each with its place.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (usize, &dyn Any)> {
        self.events.iter().map(|r| &*r.event as &dyn Any).enumerate()
    }

    /// The life of the engine and the task in which event `i` happened.
    pub(crate) fn origin(&self, i: usize) -> (u32, Option<Id>) {
        (self.events[i].life, self.events[i].task)
    }

    /// Calls `check` for every `E`, with what happened before it. Panics at
    /// the first that is wrong, with the events that `check` had looked up.
    pub(crate) fn each<E: Event>(
        &self,
        check: impl Fn(&E, &Before<'_>) -> Verdict,
    ) {
        for &i in self.places::<E>() {
            let before =
                Before { trace: self, end: i, used: RefCell::default() };
            if let Err(why) = check(self.get(i).unwrap(), &before) {
                let mut used = before.used.into_inner();
                used.insert(i);
                self.fail(&why, used);
            }
        }
    }

    /// Panics with `why` and the events at `places`.
    pub(crate) fn fail(&self, why: &str, places: BTreeSet<usize>) -> ! {
        let mut text = why.to_owned();
        for i in places {
            text += &format!("\n{}", self.events[i]);
        }
        panic!("{text}")
    }
}

/// The events before a certain one.
pub(crate) struct Before<'a> {
    trace: &'a Trace,
    end: usize,
    /// The events that were found, for the report of a failure.
    used: RefCell<BTreeSet<usize>>,
}

impl<'a> Before<'a> {
    /// The last `E` for which `is_it` holds.
    pub(crate) fn find<E: Event>(
        &self,
        is_it: impl Fn(&E) -> bool,
    ) -> Option<&'a E> {
        let places = self.trace.places::<E>();
        let n = places.partition_point(|&i| i < self.end);
        let i = places[..n]
            .iter()
            .rev()
            .find(|&&i| is_it(self.trace.get(i).unwrap()))?;
        self.used.borrow_mut().insert(*i);
        self.trace.get(*i)
    }

    /// The last `E`, and the events before it.
    pub(crate) fn split<E: Event>(&self) -> Option<(&'a E, Before<'a>)> {
        let places = self.trace.places::<E>();
        let n = places.partition_point(|&i| i < self.end);
        let end = *places[..n].last()?;
        self.used.borrow_mut().insert(end);
        let before =
            Before { trace: self.trace, end, used: RefCell::default() };
        Some((self.trace.get(end).unwrap(), before))
    }

    /// The last `E`.
    pub(crate) fn last<E: Event>(&self) -> Option<&'a E> {
        self.find(|_| true)
    }

    /// Whether there was an `E` for which `is_it` holds.
    pub(crate) fn any<E: Event>(&self, is_it: impl Fn(&E) -> bool) -> bool {
        self.find(is_it).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ut::ut0probe::probe;

    async fn work() {
        for up_to in [10, 20, 30] {
            let lock = Mutex::new(());
            {
                let _g = lock.lock();
                probe!(locked, LogDurable { up_to });
            }
            probe!(stop);
            probe!(CheckpointDone { lsn: up_to - 5 });
        }
    }

    fn checkpoints_follow_the_log(trace: &Trace) {
        trace.each(|c: &CheckpointDone, before| {
            before
                .any(|d: &LogDurable| d.up_to >= c.lsn)
                .or_fail(|| format!("checkpoint {} is too early", c.lsn))
        });
    }

    #[tokio::test]
    async fn events_are_recorded_in_order() {
        let events = Recorder::default();
        {
            let _listening = events.listen();
            work().await;
        }
        work().await;
        let trace = events.trace();
        assert_eq!(trace.events.len(), 6);
        let lsns: Vec<_> =
            trace.all().map(|c: &CheckpointDone| c.lsn).collect();
        assert_eq!(lsns, [5, 15, 25]);
        checkpoints_follow_the_log(&trace);
    }

    #[tokio::test]
    async fn without_a_recorder_nothing_is_evaluated() {
        fn lsn() -> Lsn {
            panic!("evaluated")
        }
        probe!(CheckpointDone { lsn: lsn() });
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "checkpoint 9 is too early\n  \
                               life 1, 0.000 s: LogDurable { up_to: 7 }\n  \
                               life 1, 1.500 s: CheckpointDone { lsn: 9 }")]
    async fn a_failure_shows_the_events_that_were_looked_up() {
        let events = Recorder::default();
        let _listening = events.listen();
        events.new_life();
        probe!(LogDurable { up_to: 5 });
        probe!(LogDurable { up_to: 7 });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        probe!(CheckpointDone { lsn: 9 });
        events.trace().each(|c: &CheckpointDone, before| {
            let safe = before.last::<LogDurable>().map_or(0, |d| d.up_to);
            (safe >= c.lsn)
                .or_fail(|| format!("checkpoint {} is too early", c.lsn))
        });
    }

    #[tokio::test]
    async fn another_task_runs_between_two_steps() {
        async fn steps(log: Arc<Mutex<Vec<u32>>>, name: u32) {
            for i in 0..3 {
                log.lock().push(name + i);
                probe!(step);
            }
        }
        let run = async || {
            let log = Arc::new(Mutex::new(Vec::new()));
            let other = tokio::spawn(steps(log.clone(), 10));
            steps(log.clone(), 0).await;
            other.await.unwrap();
            Arc::into_inner(log).unwrap().into_inner()
        };
        let events = Recorder::default();
        let _listening = events.listen();
        assert_eq!(run().await, [0, 1, 2, 10, 11, 12]);
        events.between_steps(|| Some(Box::pin(tokio::task::yield_now())));
        assert_eq!(run().await, [0, 10, 1, 11, 2, 12]);
        events.end_life();
        assert_eq!(run().await, [0, 1, 2, 10, 11, 12]);
    }

    #[tokio::test]
    async fn a_test_stops_the_engine_at_an_event() {
        let events = Recorder::default();
        let _listening = events.listen();
        // Both forms of a probe stop, and two waits for one event both see
        // it.
        let locked = events.pause_at(|d: &LogDurable| d.up_to == 20);
        let same = events.pause_at(|d: &LogDurable| d.up_to > 10);
        let checkpoint = events.pause_at(|c: &CheckpointDone| c.lsn == 25);
        let given_up = events.pause_at(|_: &CheckpointDone| true);
        drop(given_up);
        let engine = tokio::spawn(work());

        let stopped = (locked.reached().await, same.reached().await);
        assert_eq!((stopped.0.up_to, stopped.1.up_to), (20, 20));
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(events.trace().events.len(), 3);
        drop(stopped);

        let stopped = checkpoint.reached().await;
        assert_eq!(events.trace().events.len(), 6);
        assert!(!engine.is_finished());
        drop(stopped);
        engine.await.unwrap();
    }
}
