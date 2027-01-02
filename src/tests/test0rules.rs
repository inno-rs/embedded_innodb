//! The rules that the engine has to keep while it runs, checked in the
//! [`Trace`] of a simulation.
//!
//! A look at the tables after a crash shows a broken rule only if the power
//! failed at the one moment when it mattered. The trace shows it whenever it
//! was broken.
//!
//! What is durable is the word of the simulated disk, never the engine's.
//! For each rule there is a planted bug ([`Plant`]) that it must find.

use std::{any::Any, cell::Cell, collections::BTreeMap};

use crate::{
    innodb::innodb0types::{Lsn, PageId},
    tests::test0event::{
        Before, CallsEnded, ChangesCommitted, CheckpointStarted,
        CheckpointSynced, DiskWrite, EngineDied, EngineTaskRuns, FileSynced,
        LogDurable, LogOverwritten, LogRecovered, LogSynced, OrFail,
        PageChanged, PageDropped, ShutdownEnded, Trace, TrxCommitted,
        UndoLogFreed, UndoRecPurged, ViewClosed, ViewOpened,
    },
};

/// Checks all rules. Panics if one was broken.
pub(crate) fn check(trace: &Trace) {
    log_first(trace);
    durable_means_synced(trace);
    checkpoints_pass_nothing(trace);
    purge_leaves_what_views_need(trace);
    needed_log_stays(trace);
    calls_end_before_a_shutdown(trace);
}

/// Once a shutdown has waited for the calls, only the tasks of the engine
/// change pages, and nobody does when it has ended. The change of a call that
/// it doesn't know of could come after the last checkpoint.
pub(crate) fn calls_end_before_a_shutdown(trace: &Trace) {
    // The life, its tasks that may change something, and when the calls or
    // the shutdown had ended.
    let mut life = 0;
    let mut tasks = Vec::new();
    let mut ended = None;
    for (i, event) in trace.iter() {
        let (l, task) = trace.origin(i);
        if l != life {
            (life, ended) = (l, None);
            tasks.clear();
        }
        if event.is::<LogRecovered>() {
            // Another start in the same life.
            ended = None;
            tasks.clear();
        } else if event.is::<EngineTaskRuns>() {
            tasks.push(task);
        } else if event.is::<CallsEnded>() {
            tasks.push(task);
            ended = Some(i);
        } else if event.is::<ShutdownEnded>() {
            tasks.clear();
            ended = Some(i);
        } else if let Some(c) = event.downcast_ref::<ChangesCommitted>()
            && c.lsns.is_some()
            && let Some(end) = ended
            && !tasks.contains(&task)
        {
            let why = "a call changes something that a shutdown didn't \
                       wait for";
            trace.fail(why, [end, i].into());
        }
    }
}

/// How much of the log is certainly on the disk.
fn synced_log(before: &Before<'_>) -> Lsn {
    let synced = before.last::<LogSynced>().map_or(0, |e| e.up_to);
    // What recovery has read is there, unless a killed process left log that
    // it had not synced.
    let mut recovery = before.split::<LogRecovered>();
    while let Some((found, earlier)) = recovery {
        if earlier.last::<EngineDied>().is_none_or(|d| !d.unsynced_log) {
            return synced.max(found.up_to);
        }
        recovery = earlier.split();
    }
    synced
}

/// No page is written, not even to the doublewrite buffer, before the log
/// of its changes is synced. Otherwise a crash could leave changes that
/// recovery doesn't know and can't undo.
fn log_first(trace: &Trace) {
    trace.each(|w: &DiskWrite, before| {
        let log = synced_log(before);
        match w.pages.iter().find(|p| p.lsn > log) {
            None => Ok(()),
            Some(early) => Err(format!(
                "{} was written with changes up to LSN {}, but the log is \
                 only synced up to {log}",
                early.page, early.lsn
            )),
        }
    });
}

/// The log of a commit is synced before the commit returns, if
/// `flush_log_at_trx_commit` is 1, and so is all that the engine calls
/// durable. After a power failure, recovery finds it. (It needn't find all
/// that was synced: a write can go on in the next log file, and if only the
/// first part was synced, that ends in the middle of a mini-transaction.)
fn durable_means_synced(trace: &Trace) {
    trace.each(|c: &TrxCommitted, before| {
        let Some(lsn) = c.lsn.filter(|_| c.flush_mode == 1) else {
            return Ok(());
        };
        let log = synced_log(before);
        (lsn <= log).or_fail(|| {
            format!(
                "transaction {} has committed at LSN {lsn}, but the log is \
                 only synced up to {log}",
                c.trx
            )
        })
    });
    trace.each(|d: &LogDurable, before| {
        let log = synced_log(before);
        (d.up_to <= log).or_fail(|| {
            format!(
                "the engine takes the log for durable up to LSN {}, but it \
                 is only synced up to {log}",
                d.up_to
            )
        })
    });
    trace.each(|r: &LogRecovered, before| {
        let log = before.last::<LogDurable>().map_or(0, |e| e.up_to);
        (r.up_to >= log).or_fail(|| {
            format!(
                "recovery read the log up to LSN {}, but it was durable up \
                 to {log}",
                r.up_to
            )
        })
    });
}

/// A checkpoint at LSN `c` lets recovery ignore the log before `c`. So all
/// changes that begin before `c` must be in pages that are synced, even
/// before the checkpoint is written: it may reach the disk at once.
///
/// Only changes since the last start are looked at, not those that recovery
/// repeats.
fn checkpoints_pass_nothing(trace: &Trace) {
    // For each page the changes that are not on the disk, and their places
    // in the trace.
    let mut unsynced = BTreeMap::<_, Vec<(usize, &PageChanged)>>::new();
    let key = |p: PageId| (p.space_id, p.page_no);
    for (i, event) in trace.iter() {
        if let Some(c) = event.downcast_ref::<PageChanged>() {
            let changes = unsynced.entry(key(c.page)).or_default();
            changes.push((i, c));
        } else if let Some(s) = event.downcast_ref::<FileSynced>() {
            for image in &s.pages {
                if let Some(changes) = unsynced.get_mut(&key(image.page)) {
                    changes.retain(|(_, c)| c.end > image.lsn);
                }
            }
        } else if let Some(d) = event.downcast_ref::<PageDropped>() {
            unsynced.remove(&key(d.page));
        } else if event.is::<EngineDied>() {
            unsynced.clear();
        } else if let Some(c) = event.downcast_ref::<CheckpointStarted>() {
            let passed = unsynced
                .values()
                .filter_map(|changes| changes.first())
                .find(|(_, change)| change.start < c.lsn);
            if let Some(&(place, change)) = passed {
                let why = format!(
                    "the checkpoint at LSN {} passes a change at LSN {} of \
                     {}, which is not synced",
                    c.lsn, change.start, change.page
                );
                trace.fail(&why, [place, i].into());
            }
        }
    }
}

/// The log files are written in a circle. No write replaces log that
/// recovery would need if the power failed now: that after the last
/// checkpoint that is durable. A newer one that is only written may be lost.
fn needed_log_stays(trace: &Trace) {
    trace.each(|w: &LogOverwritten, before| {
        let checkpoint = before.last::<CheckpointSynced>();
        let lsn = checkpoint.map_or(0, |c| c.lsn);
        (w.up_to <= lsn).or_fail(|| {
            format!(
                "log up to LSN {} was overwritten, but recovery would start \
                 at the checkpoint at LSN {lsn}",
                w.up_to
            )
        })
    });
}

/// Purge removes nothing of a transaction whose undo log an open view may
/// need, and no view is opened that needs what is gone already.
fn purge_leaves_what_views_need(trace: &Trace) {
    // The open views, and the newest transaction of which something is
    // gone, each with its place in the trace.
    let mut open = BTreeMap::new();
    let mut gone: Option<(u64, usize)> = None;
    for (i, event) in trace.iter() {
        if let Some(v) = event.downcast_ref::<ViewOpened>() {
            if let Some((trx_no, place)) = gone
                && trx_no >= v.needs_from
            {
                let why = format!(
                    "a view was opened that needs the undo logs from \
                     transaction number {} on, but purge has been at {trx_no}",
                    v.needs_from
                );
                trace.fail(&why, [place, i].into());
            }
            open.insert(v.view, (v.needs_from, i));
        } else if let Some(v) = event.downcast_ref::<ViewClosed>() {
            open.remove(&v.view);
        } else if event.is::<EngineDied>() {
            open.clear();
            gone = None;
        } else if let Some(trx_no) = purged(event) {
            let needed = open.values().find(|(from, _)| trx_no >= *from);
            if let Some(&(from, place)) = needed {
                let why = format!(
                    "purge removes something of transaction number \
                     {trx_no}, but an open view needs the undo logs from \
                     {from} on"
                );
                trace.fail(&why, [place, i].into());
            }
            gone = gone.max(Some((trx_no, i)));
        }
    }
}

/// The number of the transaction of which purge removes something.
fn purged(event: &dyn Any) -> Option<u64> {
    let rec = event.downcast_ref::<UndoRecPurged>().map(|e| e.trx_no);
    rec.or_else(|| Some(event.downcast_ref::<UndoLogFreed>()?.trx_no))
}

// ---------------------------------------------------------------------
// Planted bugs.

/// A bug that a test switches on in the engine, to see that a rule finds
/// it. The engine asks for it under `#[cfg(test)]`, or if a scenario of
/// `harness` can switch it on, also with the feature `test-hooks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plant {
    /// A change without waiting fails between its undo record and the row.
    ChangeFailsAfterUndo,
    /// An insert without waiting takes a removed record for large enough that
    /// is one byte too small.
    GapOneByteTooSmall,
    /// It panics there.
    ChangePanicsAfterUndo,
    /// An undo record fails after its first bytes are on the page.
    UndoPutFails,
    /// Its log has the row without the undo record.
    UndoNotLogged,
    /// The flush of a page doesn't wait for the log.
    PageBeforeLog,
    /// A commit writes the log, but returns without the fsync.
    CommitBeforeSync,
    /// A checkpoint is made as if no page had changes to write.
    CheckpointTooFar,
    /// A page that was changed while it was written counts as unchanged up to
    /// its last change.
    OldestTooNew,
    /// Purge removes all that a view opened now would not need.
    PurgeIgnoresViews,
    /// The pages of a batch go home before the second block of their copies is
    /// synced.
    SecondBlockLate,
    /// Recovery writes the repaired pages without copies in the doublewrite
    /// buffer.
    RecoveryWithoutCopies,
    /// Recovery repairs only the first of several neighbours that were written
    /// together.
    OneOfNeighboursRestored,
    /// Recovery doesn't sync the log that a killed process has left.
    RecoveryWithoutLogSync,
    /// Recovery goes on when an fsync of the log has failed.
    RecoveryIgnoresLogSync,
    /// Recovery commits the transactions that it finds open.
    RecoveryCommitsOpenTrx,
    /// Nobody looks whether two transactions wait for each other.
    NoDeadlockCheck,
    /// An insert that cuts the shared prefix of a page leaves the prefixes
    /// in the directory as they are.
    SlotsNotComputedAgain,
    /// A prefix in the directory goes on behind the end of a short key.
    PrefixBehindKey,
    /// Reorganising a page loses its high key.
    HighKeyLost,
    /// Reorganising a page loses its low key.
    LowKeyLost,
    /// The new page of a split gets no low key.
    SplitWithoutLowKey,
    /// It gets one only when the split is finished, in another
    /// mini-transaction.
    LowKeyWhenFinished,
    /// The right page keeps its low key when a node pointer moves between it
    /// and the left one.
    ShiftKeepsLowKey,
    /// A page that is written anew because `P` changes loses its delete marks.
    RebuildForgetsDeleteMarks,
    /// Replay sets the limits of a page, but keeps the old `P` and records.
    LimitsReplayedWithoutRebuild,
    /// Whether two pages fit on one is computed from the bytes that their
    /// records have now, though `P` gets shorter.
    MergeCountsOldLength,
    /// A page that takes over the rows of its right neighbour keeps its own
    /// high key.
    MergeLeavesHighKey,
    /// Records that move because a page gets new limits leave their locks at
    /// their old heap numbers.
    LimitsLeaveLocks,
    /// A secondary leaf keeps its free bits when it takes over rows.
    MergeKeepsFreeBits,
    /// A search key that ends within a prefix is only filled up with zeros,
    /// so it is below all records that begin with it.
    ShortKeyFilledWithZerosOnly,
    /// A search that is decided by a prefix doesn't count the shared prefix
    /// of the page as matched.
    SharedPrefixNotMatched,
    /// A search that is decided by a prefix doesn't count the bytes that the
    /// records of the page lack as matched.
    LeftOutNotMatched,
    /// A search key that differs from the bytes that the records of the page
    /// lack is compared with what the records have.
    KeyOutsideComparedWithRest,
    /// Nobody finishes a split in steps, as if a crash came after the first
    /// step.
    SplitsLeftBehind,
    /// The log is not flushed once a second.
    LogNotFlushedInTime,
    /// Nobody makes room in a full log.
    NoLogMargin,
    /// Reads reserve room in the log.
    ReadsTakeRoom,
    /// The space before a checkpoint is free as soon as that is written.
    CheckpointNotSynced,
    /// The undo of an insert removes the row before its index entries. If
    /// it stops in between, the next try doesn't find them.
    RowUndoneFirst,
    /// The undo of an insert fails if an index entry isn't there, as after a
    /// crash between two steps of the insert.
    UndoNeedsAllEntries,
    /// The bitmap of the insert buffer promises space that an insert has
    /// used.
    FreeBitsNotLowered,
    /// The bitmap says that nothing is buffered for a page before that is
    /// merged into it.
    MergeMarkedFirst,
    /// A locking read of a secondary index doesn't see the locks that only
    /// the transaction ids of the rows tell of.
    SecondaryLocksForgotten,
    /// A cursor at the end of a page that is restored twice remembers the
    /// record next to it instead of the one that it has passed.
    NeighbourStoredAgain,
    /// A scan doesn't let the task run that it has started for its read-ahead.
    ScanGoesOnAtOnce,
    /// Purge removes a row by its key, though it was inserted again.
    PurgeTakesNewRow,
    /// Purge removes an index entry that a later version of the row has
    /// again.
    PurgeForgetsVersions,
    /// Purge frees a page of a large value in one mini-transaction, and says
    /// so in the undo record in the next one.
    ValueFreedFirst,
    /// A drop forgets a page whose write still runs.
    DropDuringWrite,
    /// The split of a leaf cuts the separator one character too early, so it
    /// isn't above the last key on the left.
    SeparatorTooShort,
    /// The separator is the last key on the left, and not above it.
    SeparatorIsLeftKey,
    /// The split of an inner page also cuts its separator.
    InnerSeparatorCut,
    /// A shutdown goes on while recovery's rollback still runs.
    RollbackNotAwaited,
    /// A shutdown doesn't wait for the statements and rollbacks that run.
    StatementsNotAwaited,
    /// A shutdown has to wait until purge has nothing left to do.
    PurgeNotStopped,
    /// Rollback and purge take a table that can't be loaded for a dropped one.
    UnreadableIsDropped,
    /// Lookups find a table whose indexes aren't loaded yet.
    HalfLoadedTableFound,
    /// The loader of table definitions takes every error for damage.
    EveryErrorIsDamage,
    /// A table whose load is dropped stays in the cache.
    HalfLoadedTableStays,
    /// The log doesn't sync the first file while a checkpoint is written to
    /// it, which syncs it anyway.
    SyncLeftToOthers,
    /// A file is closed to open another one, though it is not synced.
    DirtyFileClosed,
    /// A split takes the father to have room for a node pointer, though it has
    /// none.
    FatherHasRoom,
    /// A rollback that makes a row longer can't use the extents that are kept
    /// for it in a full tablespace.
    UndoWithoutReserve,
    /// A statement that finds no free frame is not undone.
    NoFrameNotUndone,
    /// Directories are not synced.
    NamesNotSynced,
    /// The new length of a file is not synced before it is logged.
    ExtensionNotSynced,
    /// A file can't grow, but the header of the space gets the new size.
    FailedGrowthCounted,
    /// The row of a dropped index is deleted, but its tree is not freed.
    IndexTreeLeft,
    /// The indexes whose drop was committed before a crash are never freed.
    LeftIndexesForgotten,
    /// The undo of a CREATE TABLE leaves the file.
    CreatedFileLeft,
    /// The undo of a RENAME leaves the new name of the file.
    NewFileNameLeft,
    /// The undo of a DDL statement leaves the definition in the cache.
    DefinitionNotReloaded,
    /// An index whose creation is undone stays in the cache until the table is
    /// loaded again.
    UndoneIndexCached,
    /// The rollback of a prepared transaction leaves its undo logs prepared.
    RollbackStaysPrepared,
    /// A reader takes a version whose undo record can't be read for a row that
    /// didn't exist yet.
    UnreadableVersionSkipped,
    /// A RENAME doesn't tell the constraints of the children.
    ParentNotRenamed,
    /// A constraint goes on with an index that is dropped.
    ConstraintKeepsIndex,
    /// The undo of a DDL statement loads the table without its constraints.
    ConstraintNotReloaded,
    /// Changed pages that evictions pass are never written.
    PassedNotWritten,
    /// They are written the second time, however soon that is.
    PassedWrittenSoon,
    /// An eviction doesn't notice that a page was used since it was passed.
    PassedAlthoughUsed,
    /// Several batches of passed pages are written at the same time.
    PassedWithoutLimit,
    /// The descriptor of an index makes a latch of its own.
    OwnIndexLatch,
    /// It doesn't keep the latch that it has found.
    IndexLatchForgotten,
    /// A mini-transaction spins for a latch while it has an exclusive one.
    SpinsWithLatch,
    /// Not a mistake: every commit takes the ordinary way.
    CommitsWait,
    /// A commit takes its number before it has latched all its pages.
    NumberBeforePages,
    /// A commit without waiting doesn't wake purge.
    PurgeNotWoken,
    /// A statement that goes on begins again with the index entry.
    EntryBeginsAgain,
    /// It forgets the foreign keys that reference the old entry.
    ReferencesForgotten,
    /// It forgets the long values of the row.
    LongValuesForgotten,
    /// The undo record of an update or a delete mark is written twice.
    UndoWrittenTwice,
    /// Not a mistake: no undo record goes straight into its page.
    UndoPlanned,
    /// The place for an undo record on a new page doesn't have that page.
    UndoPageNotLatched,
    /// A split doesn't hand on the locks on the gap between the two pages.
    SplitOpensGap,
    /// A merge into the left page loses the locks at the end of that page.
    MergeLeftOpensGap,
    /// A merge into the right page loses the locks at the end of the left one.
    MergeRightOpensGap,
    /// A page is discarded with its locks.
    DiscardOpensGap,
    /// A search forgets the match with the upper limit on the pages above.
    UpperLimitForgotten,
    /// A record is read as if it had no SQL NULL.
    NullNotSeen,
}

thread_local! {
    static PLANTED: Cell<Option<Plant>> = const { Cell::new(None) };
}

/// Switches `bug` on for this thread.
pub(crate) fn plant(bug: Option<Plant>) {
    PLANTED.set(bug);
}

pub(crate) fn is_planted(bug: Plant) -> bool {
    PLANTED.get() == Some(bug)
}

/// Runs `test`, which has to succeed, and once more with `bug`, when it has to
/// fail.
#[cfg(test)]
pub(crate) fn finds<F: Future<Output = ()>>(bug: Plant, test: impl Fn() -> F) {
    let run = || {
        let mut b = tokio::runtime::Builder::new_current_thread();
        let rt = b.enable_all().start_paused(true).build().unwrap();
        rt.block_on(test());
    };
    run();
    plant(Some(bug));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    plant(None);
    assert!(r.is_err(), "{bug:?} isn't found");
}
