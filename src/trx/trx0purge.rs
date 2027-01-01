//! Purge (`trx/trx0purge.c`): the history list of committed update undo
//! logs, and the purge system that walks it.
//!
//! Commit puts each update undo log first in its rollback segment's
//! history list; purge reads the lists from the oldest end, in
//! transaction number order over all segments, up to the purge view
//! (which sees only what every open read view sees): the undo records of
//! transactions every view sees describe versions nobody can read any
//! more. The row layer removes delete-marked records and obsolete
//! secondary index entries ([`RowPurge`]); purge then frees the undo
//! logs it passed.
//!
//! Page writes are redo-logged through the mini-transaction, as in 1.0.6.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, binary_heap::PeekMut},
    future::Future,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    buf::pool::BufferPool,
    fil::fil0types::FILL_NULL,
    fsp::{
        fsp0ahead::ahead,
        fsp0fsp::{fseg_free_step, fseg_free_step_not_header},
        fsp0io::FspIo,
    },
    fut::fut0lst::{
        FilAddr, flst_add_first, flst_cut_end, flst_get_last, flst_get_len,
        flst_get_prev_addr, flst_truncate_end,
    },
    innodb::innodb0types::{DbErr, Lsn, PageId, PageNo},
    mtr::mtr0stop::Stop,
    read::read0read::{ReadView, ReadViewHandle},
    trx::{
        trx0rec::{
            RollPtr, TRX_UNDO_DEL_MARK_REC, TRX_UNDO_UPD_EXIST_REC,
            UPD_NODE_NO_ORD_CHANGE, UndoRecPars, trx_undo_rec_get_pars,
            trx_undo_rec_get_undo_no,
        },
        trx0rseg::{
            OldestLog, RsegHeader, RsegPages, TRX_RSEG, TRX_RSEG_HISTORY,
            TrxRseg,
        },
        trx0sys::{RsegMutex, TrxSys},
        trx0undo::{
            TRX_UNDO_HISTORY_NODE, TrxUndo, TrxUndoState, UndoRecPos,
            fseg_hdr, page_list_addr, trx_undo_get_first_rec,
            trx_undo_get_next_rec, trx_undo_rec_copy, trx_undo_truncate_start,
            undo_page, undo_page_mut,
        },
    },
    ut::{
        ut0latch::{Level, StepMutex},
        ut0probe::probe,
        ut0sync::{AsyncMutex, Mutex, Ordering},
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    read::read0read::shuttle_tests,
    tests::test0shuttle::{bug_is_planted, some_bug_is_planted},
};

/// `trx_purge_add_update_undo_to_history`: puts the update undo log of a
/// committing transaction with number `trx_no` first in the history list
/// of its rollback segment, writes the trx number and the delete-mark flag
/// into its header, and, if the segment will not be reused, frees its
/// rollback segment slot and adds its pages to the history size. The
/// caller increments `trx_sys->rseg_history_len`.
pub fn trx_purge_add_update_undo_to_history<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &TrxUndo,
    trx_no: u64,
) -> Result<(), Stop> {
    let space = rseg.space;
    if undo.state != TrxUndoState::Cached {
        let mut h =
            RsegHeader::new_checked(io.try_page_mut(space, rseg.page_no)?)?;
        h.set_undo_slot(undo.id, FILL_NULL);
        let n = h.history_size();
        h.set_history_size(n + undo.size);
    }
    flst_add_first(
        io,
        space,
        FilAddr::new(rseg.page_no, TRX_RSEG + TRX_RSEG_HISTORY),
        FilAddr::new(
            undo.hdr_page_no,
            undo.hdr_offset + TRX_UNDO_HISTORY_NODE,
        ),
    )?;
    {
        let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no)?;
        let mut h = p.log_header_mut(undo.hdr_offset)?;
        h.set_trx_no(trx_no);
        if !undo.del_marks {
            h.set_del_marks(false);
        }
    }
    // Only now, with the page of the log before it latched, because purge may
    // be at the end of the list (`TrxPurge::rseg_get_next_history_log`).
    if rseg.hint.oldest().is_none() {
        rseg.hint.set_oldest(Some(OldestLog {
            trx_no,
            page_no: undo.hdr_page_no,
            offset: undo.hdr_offset,
            del_marks: undo.del_marks,
        }));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The purge system (`purge_sys`).

/// `purge_sys->state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurgeState {
    /// `TRX_PURGE_ON`: a batch is running.
    On,
    /// `TRX_STOP_PURGE`: the batch ended.
    Stop,
}

/// A record handed to the row layer by purge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurgeRec {
    /// The whole update undo record (decode it with
    /// [`trx_undo_rec_parse`](crate::trx::trx0rec::trx_undo_rec_parse)).
    pub rec: Vec<u8>,
    /// Its general parameters.
    pub pars: UndoRecPars,
    /// Its roll pointer: a clustered index record whose `DB_ROLL_PTR` is
    /// this one is still in the state the undo record describes.
    pub roll_ptr: RollPtr,
    /// Number of the transaction that wrote it.
    pub trx_no: u64,
}

/// What the row layer does with each update undo record purge reaches
/// (`row_purge` in 1.0.6). The row layer implements it.
pub trait RowPurge: Send {
    /// Purges what `rec` makes obsolete:
    ///
    /// * `TRX_UNDO_DEL_MARK_REC`: if the clustered index record is still
    ///   delete marked with `DB_ROLL_PTR == rec.roll_ptr`, remove it and
    ///   the secondary index entries of the row that no version visible
    ///   in `view` needs (`row_purge_del_mark`);
    /// * `TRX_UNDO_UPD_EXIST_REC` without `UPD_NODE_NO_ORD_CHANGE`: remove
    ///   the old secondary index entries of the updated ordering fields
    ///   (`row_purge_upd_exist_or_extern`);
    /// * `updated_extern`: free the externally stored fields the update
    ///   replaced.
    fn purge(
        &mut self,
        rec: &PurgeRec,
        view: &ReadView,
    ) -> impl Future<Output = Result<(), DbErr>> + Send;
}

/// The purge position and statistics (`trx_purge_t`), behind the purge
/// mutex.
#[derive(Debug)]
struct PurgeInner {
    state: PurgeState,
    view: Arc<ReadView>,
    /// `next_stored`: the following fields point to the next record to
    /// purge.
    next_stored: bool,
    rseg_id: usize,
    hdr_page_no: PageNo,
    hdr_offset: usize,
    /// `purge_trx_no` / `purge_undo_no`: the next record to purge; all
    /// records with smaller numbers are purged. It moves on only when the
    /// record is done, so that a batch that fails or is dropped leaves it to
    /// the next one. 1.0.6 moves on first, and has a list of the records that
    /// are being purged (`arr`).
    purge_trx_no: u64,
    purge_undo_no: u64,
    /// The next record: offset 0 means "skip the rest of this log" (it
    /// has no delete marks: the dummy record).
    page_no: PageNo,
    offset: usize,
    /// The rollback segments with a log that this batch may purge: the number of
    /// the oldest one, and the id of the segment. [`TrxPurge::find_oldest`]
    /// fills it for each batch.
    oldest: BinaryHeap<Reverse<(u64, usize)>>,
    n_pages_handled: u64,
    handle_limit: u64,
    /// The batches since the history was last cut, and `n_pages_handled` at
    /// that time.
    n_uncut_batches: u64,
    cut_at: u64,
}

/// The purge system: walks the history lists of all rollback segments in
/// transaction number order, hands the undo records of transactions that
/// no read view needs any more to the row layer, and frees the undo logs
/// behind it.
#[derive(Clone)]
pub struct TrxPurge {
    sys: TrxSys,
    inner: Arc<StepMutex<PurgeInner>>,
    /// Serializes whole purge batches so an on-demand trim
    /// ([`TrxPurge::trim_below_lsn`]) cannot corrupt the batch state of the
    /// background purge; they interleave only at batch boundaries.
    run_lock: Arc<AsyncMutex<()>>,
    retention: Arc<Mutex<Retention>>,
}

/// How much history purge keeps for reads as of a past LSN.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HistoryRetention {
    /// None beyond what open read views need.
    #[default]
    None,
    /// The history of at least the last so many bytes of log.
    LogBytes(u64),
    /// All of it, until it is trimmed ([`TrxPurge::trim_below_lsn`]).
    UntilTrimmed,
}

/// The retention, and what enforces it: a read view as of the oldest LSN
/// to keep, which purge respects like that of a client.
#[derive(Debug, Default)]
struct Retention {
    policy: HistoryRetention,
    held: Option<(Lsn, ReadViewHandle)>,
}

impl std::fmt::Debug for TrxPurge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrxPurge").finish_non_exhaustive()
    }
}

/// What [`TrxPurge::fetch_next_rec`] returns.
#[derive(Debug, PartialEq, Eq)]
enum Fetched {
    /// The batch is over.
    Stop,
    /// A log without delete marks (or a skipped tail): nothing to do.
    Dummy,
    /// A record to purge.
    Rec(PurgeRec),
}

/// Where [`TrxPurge::truncate_rseg_history`] is in a history list.
#[derive(Clone)]
struct Truncation {
    limit_trx_no: u64,
    limit_undo_no: u64,
    /// Cut off all logs, if all are below the limit.
    empty: bool,
    /// The log to look at next, or `None` for the oldest.
    node: Option<FilAddr>,
    /// The log before it.
    newest: FilAddr,
    /// The logs that were passed, but are still in the list.
    n_removed: u32,
    /// The segment of `node` is partly freed, or the start of its log.
    freeing: bool,
}

/// What a mini-transaction of [`TrxPurge::truncate_rseg_history`] has done.
struct Truncated {
    at: Truncation,
    rseg: RsegPages,
    /// How many logs it has cut off the list.
    n_cut: u32,
    is_end: bool,
}

impl Truncation {
    /// Passes the logs that stay on their page together, up to the end of the
    /// page, frees up to [`MAX_FREED`] undo segments together, and otherwise
    /// does one [`Self::step`]. Returns what `self` and the rollback segment are
    /// afterwards.
    fn steps<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        rseg: RsegPages,
    ) -> Result<Truncated, Stop> {
        ahead!(io, self.steps_low(io, rseg))
    }

    /// The one run of [`Self::steps`].
    fn steps_low<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        mut rseg: RsegPages,
    ) -> Result<Truncated, Stop> {
        let mut at = self.clone();
        let (mut n_cut, mut n_freed) = (0, 0);
        let mut is_end = false;
        while !is_end {
            let n = n_cut;
            is_end = at.step(io, &mut rseg, &mut n_cut)?;
            n_freed += usize::from(n_cut > n);
            let more = (1..MAX_FREED).contains(&n_freed) && !at.freeing;
            if !more && !at.next_is_on_the_same_page() {
                break;
            }
        }
        Ok(Truncated { at, rseg, n_cut, is_end })
    }

    /// Handles one log, or frees a part of its segment. Returns `true` at the
    /// end. Adds the number of logs it has cut off the list to `n_cut`.
    fn step<IO: FspIo + ?Sized>(
        &mut self,
        io: &mut IO,
        rseg: &mut RsegPages,
        n_cut: &mut u32,
    ) -> Result<bool, Stop> {
        let base = FilAddr::new(rseg.page_no, TRX_RSEG + TRX_RSEG_HISTORY);
        let space = rseg.space;
        let node = match self.node {
            Some(node) => node,
            None => flst_get_last(io, space, base)?,
        };
        if node.page_no == FILL_NULL {
            if self.empty && self.n_removed > 0 {
                flst_cut_end(io, space, base, self.newest, self.n_removed)?;
                *n_cut += self.n_removed;
            }
            return Ok(true);
        }
        let off = usize::from(node.byte_off)
            .checked_sub(TRX_UNDO_HISTORY_NODE)
            .ok_or(DbErr::Corruption)?;
        let (trx_no, state, next_log) = {
            let pg = undo_page(io, space, node.page_no)?;
            let h = pg.log_header(off)?;
            (h.trx_no(), pg.seg_state_raw(), h.next_log())
        };
        if trx_no == self.limit_trx_no {
            let (page, limit) = (node.page_no, self.limit_undo_no);
            if !trx_undo_truncate_start(io, rseg, page, off, limit)? {
                self.node = Some(node);
                self.freeing = true;
                return Ok(false);
            }
        }
        if trx_no >= self.limit_trx_no {
            flst_truncate_end(io, space, base, node, self.n_removed)?;
            *n_cut += self.n_removed;
            return Ok(true);
        }
        let prev = flst_get_prev_addr(io, space, node)?;
        // Not in a dry run.
        if !self.freeing && io.beneath().is_some() {
            probe!(locked, UndoLogFreed { trx_no });
        }
        if state == TrxUndoState::ToPurge.raw() && next_log == 0 {
            if !self.free_segment_step(io, rseg, node, off)? {
                self.node = Some(node);
                self.freeing = true;
                return Ok(false);
            }
            self.freeing = false;
            *n_cut += self.n_removed + 1;
            self.n_removed = 0;
        } else {
            self.n_removed += 1;
        }
        self.newest = node;
        self.node = Some(prev);
        Ok(false)
    }

    /// Whether the last step only passed a log, and the next one is on the
    /// same page. Then the mini-transaction goes on: it has changed nothing
    /// yet, and it needs no other latch.
    fn next_is_on_the_same_page(&self) -> bool {
        self.n_removed > 0
            && !self.freeing
            && self.node.is_some_and(|n| n.page_no == self.newest.page_no)
    }

    /// One step of `trx_purge_free_segment`: frees a part of an undo log
    /// segment whose only log is the oldest in the history. The last step
    /// returns `true`. It frees the header page, and in the same
    /// mini-transaction it cuts the log and the `n_removed` logs after it off
    /// the history list. So after a crash before it, purge finds the segment
    /// again.
    fn free_segment_step<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        rseg: &mut RsegPages,
        node: FilAddr,
        hdr_offset: usize,
    ) -> Result<bool, Stop> {
        let space = rseg.space;
        let hdr_page_no = node.page_no;
        if !self.freeing {
            // Mark the log as having no delete marks: after a crash in the
            // middle, purge must not read its (partly freed) pages again.
            undo_page_mut(io, space, hdr_page_no)?
                .log_header_mut(hdr_offset)?
                .set_del_marks(false);
        }
        if !fseg_free_step_not_header(io, space, fseg_hdr(hdr_page_no))? {
            return Ok(false);
        }
        // The page list is no longer valid, but its length is still that
        // from before the freeing.
        let seg_size = flst_get_len(io, space, page_list_addr(hdr_page_no))?;
        let base = FilAddr::new(rseg.page_no, TRX_RSEG + TRX_RSEG_HISTORY);
        flst_cut_end(io, space, base, node, self.n_removed + 1)?;
        while !fseg_free_step(io, space, fseg_hdr(hdr_page_no))? {}
        let mut h =
            RsegHeader::new_checked(io.try_page_mut(space, rseg.page_no)?)?;
        let hist = h.history_size();
        h.set_history_size(
            hist.checked_sub(seg_size).ok_or(DbErr::Corruption)?,
        );
        rseg.curr_size =
            rseg.curr_size.checked_sub(seg_size).ok_or(DbErr::Corruption)?;
        Ok(true)
    }
}

/// The numbers of the logs that a batch with `view` may purge are below this.
fn purge_limit(view: &ReadView) -> u64 {
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(shuttle_tests::NO_LIMIT) {
        return u64::MAX;
    }
    view.low_limit_no
}

/// Releases all pages but `page`, if that is latched.
fn release_others<IO: FspIo + ?Sized>(io: &mut IO, page: PageId) {
    if io.savepoint() > 1 || io.page_latch(page).is_none() {
        io.release_since(0);
    }
}

/// Pages a batch may handle (`purge_sys->handle_limit` increment).
pub const PURGE_BATCH_PAGES: u64 = 20;

/// After how many batches the history is cut. The logs of one batch lie in
/// about as many rollback segments, so that after each batch nearly every log
/// would be cut off its list alone. And then a list has several undo segments
/// to free ([`MAX_FREED`]).
pub(crate) const CUT_BATCHES: u64 = 256;

/// How many undo segments the cut frees in one mini-transaction. For each it
/// needs the header page of the space, which the transactions want for each new
/// undo segment. With more clients than processors, purge spent most of its time
/// waiting for that page.
pub(crate) const MAX_FREED: usize = 8;

/// The history is cut earlier when its purged pages may take this part of the
/// buffer pool: they shouldn't push other pages out.
pub(crate) const CUT_POOL_PART: u64 = 16;

/// How many of the newest logs the background purge leaves alone while commits
/// wake it. The rows of these are often on the pages that the same clients
/// change next, and purge would hold them up there: a leaf has room for about
/// 600 of the smallest rows. It takes the logs once nobody has woken it for a
/// second.
pub(crate) const PURGE_DISTANCE: u64 = 1000;

/// How long the background purge waits after an error. The pause doubles with
/// each error that follows, up to the maximum.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(60);

impl TrxPurge {
    /// `trx_purge_sys_create`: purge starts with a view that sees nothing
    /// (opened now, before any recovered transaction is rolled back).
    pub fn new(sys: &TrxSys) -> Self {
        let view = sys.purge_view_open();
        TrxPurge {
            sys: sys.clone(),
            run_lock: Arc::new(AsyncMutex::new(())),
            retention: Arc::default(),
            inner: Arc::new(StepMutex::new(
                Level::PurgeState,
                PurgeInner {
                    state: PurgeState::Stop,
                    view,
                    next_stored: false,
                    rseg_id: 0,
                    hdr_page_no: FILL_NULL,
                    hdr_offset: 0,
                    purge_trx_no: 0,
                    purge_undo_no: 0,
                    page_no: FILL_NULL,
                    offset: 0,
                    oldest: BinaryHeap::with_capacity(sys.rseg_ids().len()),
                    n_pages_handled: 0,
                    handle_limit: PURGE_BATCH_PAGES,
                    n_uncut_batches: 0,
                    cut_at: 0,
                },
            )),
        }
    }

    /// `(purge_trx_no, purge_undo_no)`: everything before is purged.
    pub fn position(&self) -> (u64, u64) {
        let i = self.inner.lock();
        (i.purge_trx_no, i.purge_undo_no)
    }

    /// Pages handled so far.
    pub fn n_pages_handled(&self) -> u64 {
        self.inner.lock().n_pages_handled
    }

    /// The current purge view.
    pub fn view(&self) -> Arc<ReadView> {
        self.inner.lock().view.clone()
    }

    fn rseg(&self, id: usize) -> Result<RsegMutex, DbErr> {
        self.sys.rseg(id).cloned().ok_or(DbErr::Corruption)
    }

    /// `trx_purge_rseg_get_next_history_log`: moves on to the next newer log in
    /// the history of the segment purge was reading.
    ///
    /// Without the mutex of the segment, unlike 1.0.6. Purge was often waiting
    /// for it, behind the transactions that use the segment.
    ///
    /// **The pages stay.** The undo pages of a log in the history can't be
    /// freed, or its header overwritten, while purge has not read the log:
    ///
    /// * Only the cut ([`Self::truncate_history`]) frees them, and only those
    ///   of logs, and records, before the purge position. It is a part of a
    ///   batch. All batches, also those of a trim and of a slow shutdown, hold
    ///   `run_lock`, and so does the caller.
    /// * A transaction can write a new log into a cached segment, but behind
    ///   the logs that are on its page. Only insert undo segments are written
    ///   from the start again, and they aren't in the history.
    /// * A rollback frees pages of its own log, which isn't in the history yet.
    /// * `DROP TABLE` and `TRUNCATE` free the pages of tables. The undo logs are
    ///   in the system tablespace.
    ///
    /// **The end of the list.** A commit writes the link to its log on the page
    /// of the newest log before it. Only then it looks whether purge has read
    /// all. Purge notes that it has read all while it has the same page
    /// latched. So either purge sees the link, or the commit sees that note,
    /// and enters its log as the oldest.
    ///
    /// **The order of the latches.** Purge's mutex comes first, then undo pages.
    /// Two undo pages are only latched together if
    ///
    /// * they belong to one log: in the order of its page list, or
    /// * they have neighbours in the history list: a commit latches the page of
    ///   its log and then that of the log before it, and the cut latches the
    ///   page of the oldest log that stays after that of a log it cuts off.
    ///
    /// Purge goes from a log to the next newer one, and a commit the other way,
    /// perhaps on the same two pages. So purge never has the pages of two logs.
    /// It releases that of the old log before it latches that of the next one,
    /// here and in [`Self::choose_next_log`]. A step doesn't wait while it has a
    /// latch, so this is no deadlock today. But the two could make each other
    /// begin again.
    fn rseg_get_next_history_log<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        p: &mut PurgeInner,
    ) -> Result<(), Stop> {
        #[cfg(debug_assertions)]
        self.check_oldest(p);
        let hint = self.sys.rseg_hint(p.rseg_id)?;
        let space = self.sys.rseg_space(p.rseg_id)?;
        let log = hint.oldest().ok_or(DbErr::Corruption)?;
        release_others(io, PageId { space_id: space, page_no: log.page_no });
        let node =
            FilAddr::new(log.page_no, log.offset + TRX_UNDO_HISTORY_NODE);
        let prev = flst_get_prev_addr(io, space, node)?;
        let newer = if prev.page_no == FILL_NULL {
            None
        } else {
            let offset = usize::from(prev.byte_off)
                .checked_sub(TRX_UNDO_HISTORY_NODE)
                .ok_or(DbErr::Corruption)?;
            release_others(
                io,
                PageId { space_id: space, page_no: prev.page_no },
            );
            let page = undo_page(io, space, prev.page_no)?;
            let h = page.log_header(offset)?;
            Some(OldestLog {
                trx_no: h.trx_no(),
                page_no: prev.page_no,
                offset,
                del_marks: h.del_marks(),
            })
        };
        // Nothing can fail from here on.
        p.purge_trx_no = log.trx_no + 1;
        p.purge_undo_no = 0;
        p.next_stored = false;
        p.n_pages_handled += 1;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::LATE_HINT) {
            for page_no in [log.page_no, prev.page_no] {
                let id = PageId { space_id: space, page_no };
                if io.page_latch(id).is_some() {
                    io.release_page(id);
                }
            }
            shuttle::thread::yield_now();
        }
        // Before the page is released.
        hint.set_oldest(newer);
        // The segment was the first when this log was chosen. What has come since
        // has a higher number.
        if let Some(mut first) = p.oldest.peek_mut() {
            match newer.filter(|log| log.trx_no < purge_limit(&p.view)) {
                Some(log) => first.0.0 = log.trx_no,
                None => drop(PeekMut::pop(first)),
            }
        }
        self.sys.shared.n_uncut_logs.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// The numbers of the oldest unpurged logs that `view` allows to purge, with
    /// the ids of their rollback segments.
    fn oldest_logs(
        &self,
        view: &ReadView,
    ) -> impl Iterator<Item = Reverse<(u64, usize)>> {
        let limit = purge_limit(view);
        let hints = self.sys.rseg_hints();
        hints
            .map(|(id, hint)| Reverse((hint.oldest_no(), id)))
            .filter(move |log| log.0.0 < limit)
    }

    /// Fills [`PurgeInner::oldest`] at the start of a batch, when its view is
    /// open. All logs below the view's `low_limit_no` are in the hints then
    /// ([`RsegHint`](crate::trx::trx0rseg::RsegHint)), so no commit has to enter
    /// its log here. MySQL 8.0 keeps its queue (`purge_sys->purge_queue`) from
    /// batch to batch, and commits share it, with a mutex.
    fn find_oldest(&self, p: &mut PurgeInner, view: &ReadView) {
        p.oldest.clear();
        p.oldest.extend(self.oldest_logs(view));
    }

    /// `trx_purge_choose_next_log`: the oldest unpurged log over all
    /// rollback segments, if the purge view allows to purge it. 1.0.6
    /// chooses it in any case. But from `low_limit_no` on, a log with a lower
    /// number may still come into another segment. Purge would then go back
    /// to it, after the truncation had cut it off as purged.
    fn choose_next_log<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        p: &mut PurgeInner,
    ) -> Result<(), Stop> {
        #[cfg(debug_assertions)]
        self.check_oldest(p);
        let Some(&Reverse((trx_no, id))) = p.oldest.peek() else {
            return Ok(());
        };
        let space = self.sys.rseg_space(id)?;
        let log = self.sys.rseg_hint(id)?.oldest();
        let OldestLog { page_no, offset, del_marks, .. } =
            log.ok_or(DbErr::Corruption)?;
        release_others(io, PageId { space_id: space, page_no });
        let first = match del_marks {
            true => trx_undo_get_first_rec(io, space, page_no, offset)?,
            false => None,
        };
        // Offset 0: nothing to do in this log.
        let (pos, undo_no) = match first {
            None => (UndoRecPos { page_no, offset: 0 }, 0),
            Some(pos) => {
                let page = undo_page(io, space, pos.page_no)?;
                (pos, trx_undo_rec_get_undo_no(page.rec(pos.offset)?)?)
            }
        };
        p.next_stored = true;
        p.rseg_id = id;
        p.hdr_page_no = page_no;
        p.hdr_offset = offset;
        p.purge_trx_no = trx_no;
        p.purge_undo_no = undo_no;
        p.page_no = pos.page_no;
        p.offset = pos.offset;
        Ok(())
    }

    /// Compares the first entry of the heap with a search of all segments, and
    /// with the segment that purge reads. For equal numbers, the search takes the
    /// segment with the lowest id.
    #[cfg(debug_assertions)]
    fn check_oldest(&self, p: &PurgeInner) {
        // A planted bug has to show what it does to purge.
        #[cfg(all(test, innodb_shuttle))]
        if some_bug_is_planted() {
            return;
        }
        let first = p.oldest.peek().copied();
        assert_eq!(first, self.oldest_logs(&p.view).max(), "the oldest log");
        if p.next_stored {
            assert_eq!(first.map(|log| log.0.1), Some(p.rseg_id));
        }
    }

    /// Passes the record that is done, and fetches the next one that needs
    /// purging, perhaps in the next log. Only the owner of `run_lock` calls
    /// this, and only when the removal of the row is committed. The cut goes no
    /// further than the position, and comes later in the redo log than the
    /// removal. So after a power failure, no log is gone before its rows.
    ///
    /// All this is one step, and 1.0.6 has five mini-transactions for it. If the
    /// step stops after the position has moved on, its repetition only fetches.
    /// If the batch ends there, the next one does ([`Self::fetch_next_rec`]).
    async fn pass_and_fetch(&self) -> Result<Fetched, DbErr> {
        let mut has_passed = false;
        let step = self.sys.io().read_step(|m| {
            let p = &mut *self.inner.lock();
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::PASSED_TWICE) {
                has_passed = false;
            }
            if !has_passed {
                if !self.pass_rec(m, p)? {
                    self.rseg_get_next_history_log(m, p)?;
                }
                has_passed = true;
            }
            self.fetch_step(m, p)
        });
        step.await
    }

    /// The second half of `trx_purge_get_next_rec`: goes on to the next record
    /// in the log that needs purging (skipping, on the same page, updates that
    /// need nothing: no ordering field changed and no external field). `false`:
    /// there is none.
    fn pass_rec<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        p: &mut PurgeInner,
    ) -> Result<bool, Stop> {
        if p.offset == 0 {
            return Ok(false);
        }
        let space = self.sys.rseg_space(p.rseg_id)?;
        let mut cur = UndoRecPos { page_no: p.page_no, offset: p.offset };
        let (hdr_page_no, hdr_offset) = (p.hdr_page_no, p.hdr_offset);
        let undo_no = loop {
            let next =
                trx_undo_get_next_rec(io, space, cur, hdr_page_no, hdr_offset);
            let Some(next) = next? else { return Ok(false) };
            cur = next;
            let page = undo_page(io, space, cur.page_no)?;
            let pars = trx_undo_rec_get_pars(page.rec(cur.offset)?)?;
            if cur.page_no != p.page_no
                || pars.rec_type == TRX_UNDO_DEL_MARK_REC
                || pars.updated_extern
                || (pars.rec_type == TRX_UNDO_UPD_EXIST_REC
                    && pars.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0)
            {
                break pars.undo_no;
            }
        };
        p.purge_undo_no = undo_no;
        if cur.page_no != p.page_no {
            p.n_pages_handled += 1;
        }
        p.page_no = cur.page_no;
        p.offset = cur.offset;
        Ok(true)
    }

    /// `trx_purge_fetch_next_rec`, for the first record of a batch. Purge stays
    /// at the record until [`Self::pass_and_fetch`].
    async fn fetch_next_rec(&self) -> Result<Fetched, DbErr> {
        let io = self.sys.io();
        io.read_step(|m| self.fetch_step(m, &mut self.inner.lock())).await
    }

    /// [`Self::fetch_next_rec`], without waiting.
    fn fetch_step<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        p: &mut PurgeInner,
    ) -> Result<Fetched, Stop> {
        if p.state == PurgeState::Stop {
            return Ok(Fetched::Stop);
        }
        if !p.next_stored {
            self.choose_next_log(io, p)?;
            if !p.next_stored {
                p.state = PurgeState::Stop;
                return Ok(Fetched::Stop);
            }
        }
        let low_limit_no = p.view.low_limit_no;
        if p.n_pages_handled >= p.handle_limit
            || p.purge_trx_no >= low_limit_no
        {
            p.state = PurgeState::Stop;
            return Ok(Fetched::Stop);
        }
        if p.offset == 0 {
            return Ok(Fetched::Dummy);
        }
        let space = self.sys.rseg_space(p.rseg_id)?;
        let pos = UndoRecPos { page_no: p.page_no, offset: p.offset };
        let rec = trx_undo_rec_copy(io, space, pos)?;
        let pars = trx_undo_rec_get_pars(&rec)?;
        let roll_ptr =
            RollPtr::new(false, p.rseg_id as u8, p.page_no, p.offset as u16);
        Ok(Fetched::Rec(PurgeRec {
            rec,
            pars,
            roll_ptr,
            trx_no: p.purge_trx_no,
        }))
    }

    /// `trx_purge_truncate_history`: frees the undo logs (and the records
    /// of the log being purged) that purge has passed.
    ///
    /// The limits stay right without the mutex: only the owner of `run_lock`
    /// changes them.
    async fn truncate_history(&self) -> Result<(), DbErr> {
        let (mut limit_trx_no, mut limit_undo_no, low_limit_no, reads) = {
            let p = self.inner.lock();
            let reads = p.next_stored.then_some(p.rseg_id);
            let low_limit_no = p.view.low_limit_no;
            (p.purge_trx_no, p.purge_undo_no, low_limit_no, reads)
        };
        if limit_trx_no >= low_limit_no {
            limit_trx_no = low_limit_no;
            limit_undo_no = 0;
        }
        for (id, hint) in self.sys.rseg_hints() {
            // The log being read may have records to cut off.
            if reads != Some(id) && !hint.truncate.load(Ordering::Acquire) {
                continue;
            }
            self.truncate_rseg_history(
                &self.rseg(id)?,
                limit_trx_no,
                limit_undo_no,
            )
            .await?;
        }
        Ok(())
    }

    /// `trx_purge_truncate_rseg_history`: removes from the end (oldest) of
    /// the history list the logs with a trx number `< limit_trx_no`, and
    /// the records with undo number `< limit_undo_no` of the log numbered
    /// `limit_trx_no`.
    ///
    /// If all logs are below the limit, 1.0.6 only frees whole undo segments
    /// and leaves the logs after them until a newer one comes. With several
    /// rollback segments they would add up, and count as purge lag, so then
    /// the list is emptied.
    ///
    /// Each part of a large segment that is freed has its own mini-transaction,
    /// because one for all could be too large for the log buffer. In between,
    /// others can use the rollback segment. Logs that stay on their page
    /// because a newer one is behind them are passed together, up to the end
    /// of the page. In 1.0.6, each has a mini-transaction of its own, too.
    async fn truncate_rseg_history(
        &self,
        rseg: &RsegMutex,
        limit_trx_no: u64,
        limit_undo_no: u64,
    ) -> Result<(), DbErr> {
        let mut t = Truncation {
            limit_trx_no,
            limit_undo_no,
            empty: self.sys.rseg_ids().len() > 1,
            node: None,
            newest: FilAddr::NULL,
            n_removed: 0,
            freeing: false,
        };
        loop {
            // The number of logs goes down in the same step, or a batch that is
            // dropped after it would lose count.
            let done = self.sys.io().step(|m| {
                let before = rseg.lock().pages;
                let done = t.steps(m, before);
                #[cfg(all(test, innodb_shuttle))]
                if done.is_err() && bug_is_planted(shuttle_tests::SPACE_KEPT) {
                    shuttle_tests::keep_space(self.sys.io(), m, before.space);
                }
                let done = done?;
                let mut rseg = rseg.lock();
                rseg.curr_size -= before.curr_size - done.rseg.curr_size;
                if done.is_end {
                    rseg.hint.truncate.store(false, Ordering::Release);
                }
                drop(rseg);
                self.sub_history_len(done.n_cut)?;
                Ok(done)
            });
            let done = done.await?;
            probe!(stop);
            if done.is_end {
                return Ok(());
            }
            t = done.at;
        }
    }

    /// Only purge lowers the number, one batch at a time.
    fn sub_history_len(&self, n: u32) -> Result<(), DbErr> {
        if self.sys.history_len() < u64::from(n) {
            return Err(DbErr::Corruption);
        }
        for len in
            [&self.sys.shared.rseg_history_len, &self.sys.shared.n_uncut_logs]
        {
            len.fetch_sub(u64::from(n), Ordering::Relaxed);
        }
        Ok(())
    }

    /// Whether the logs that aren't purged yet are only those which purge
    /// leaves alone for a while ([`PURGE_DISTANCE`]). With `max_purge_lag` it
    /// leaves none, because they would delay the statements.
    fn is_close(&self) -> bool {
        let n_uncut = self.sys.shared.n_uncut_logs.load(Ordering::Relaxed);
        self.sys.history_len().saturating_sub(n_uncut) <= PURGE_DISTANCE
            && self.sys.max_purge_lag() == 0
    }

    /// `trx_purge`: runs one batch: takes a new purge view
    /// ([`TrxSys::purge_view_open`]), then purges the undo records of the
    /// transactions it sees, up to [`PURGE_BATCH_PAGES`] undo pages. A batch
    /// that finds nothing more cuts the history, others only from time to
    /// time. Returns the number of undo pages handled.
    pub async fn run_batch<R: RowPurge>(
        &self,
        row: &mut R,
    ) -> Result<u64, DbErr> {
        // A trim and the background purge interleave only at batch
        // boundaries.
        let _run = self.run_lock.lock().await;
        self.run_batch_low(row, true).await
    }

    /// [`Self::run_batch`], for the owner of `run_lock`. Without `idle_cut`
    /// it doesn't cut the history only because there is nothing more to purge.
    async fn run_batch_low<R: RowPurge>(
        &self,
        row: &mut R,
        idle_cut: bool,
    ) -> Result<u64, DbErr> {
        self.advance_retention();
        let (old, view) = {
            let mut p = self.inner.lock();
            #[cfg(all(test, innodb_shuttle))]
            let early = bug_is_planted(shuttle_tests::EARLY_HEAP).then(|| {
                let hints = self.sys.rseg_hints();
                let logs = hints.map(|(id, h)| Reverse((h.oldest_no(), id)));
                let logs: Vec<_> = logs.collect();
                shuttle_tests::let_others_run(20);
                logs
            });
            let v = self.sys.purge_view_open();
            self.find_oldest(&mut p, &v);
            #[cfg(all(test, innodb_shuttle))]
            if let Some(mut logs) = early {
                logs.retain(|log| log.0.0 < v.low_limit_no);
                p.oldest = logs.into();
            }
            p.view = v.clone();
            p.state = PurgeState::On;
            p.handle_limit = p.n_pages_handled + PURGE_BATCH_PAGES;
            p.n_uncut_batches += 1;
            (p.n_pages_handled, v)
        };
        let mut next = self.fetch_next_rec().await?;
        loop {
            match next {
                Fetched::Stop => break,
                Fetched::Dummy => {}
                Fetched::Rec(rec) => {
                    let undo_no = rec.pars.undo_no;
                    probe!(UndoRecPurged { trx_no: rec.trx_no, undo_no });
                    // After an error, the next batch or the next start
                    // purges the record again.
                    row.purge(&rec, &view).await?;
                }
            }
            next = self.pass_and_fetch().await?;
        }
        let (n, is_due) = {
            let p = self.inner.lock();
            (p.n_pages_handled - old, self.cut_is_due(&p))
        };
        if idle_cut && n == 0 || is_due {
            self.truncate_history().await?;
            let mut p = self.inner.lock();
            p.n_uncut_batches = 0;
            p.cut_at = p.n_pages_handled;
        }
        Ok(n)
    }

    /// Whether the history has to be cut although purge goes on. The logs
    /// that aren't cut off count as purge lag, so with `max_purge_lag` it is
    /// cut after each batch.
    fn cut_is_due(&self, p: &PurgeInner) -> bool {
        let n_pages = p.n_pages_handled - p.cut_at;
        p.n_uncut_batches >= CUT_BATCHES
            || self.sys.max_purge_lag() != 0
            || self.sys.io().pool_stack().is_some_and(|s| {
                let total = s.pool.stats().pages_total as u64;
                n_pages >= total / CUT_POOL_PART
            })
    }

    /// How much history purge keeps for reads as of a past LSN. It never
    /// goes below the history floor: what is purged stays purged. What is
    /// left is kept, also if the policy before had given it up.
    pub fn set_history_retention(&self, policy: HistoryRetention) {
        let mut r = self.retention.lock();
        r.policy = policy;
        r.held = (policy != HistoryRetention::None)
            .then(|| self.sys.history_hold(0));
    }

    /// With [`HistoryRetention::LogBytes`], lets go of the history that is
    /// too old. This happens in steps of 1/16 of the limit, because opening
    /// a view as of an LSN reads the whole commit log.
    fn advance_retention(&self) {
        let mut r = self.retention.lock();
        if let HistoryRetention::LogBytes(n) = r.policy
            && let Some((held, _)) = r.held
            && let Some(now) = self.sys.current_lsn()
            && now.saturating_sub(n) > held + n / 16
        {
            r.held = Some(self.sys.history_hold(now - n));
        }
    }

    /// Trims history up to `lsn`: reclaims the undo logs and delete-marked
    /// records that only reads as of an earlier LSN need, whatever the
    /// retention, but nothing an open read view needs. Returns the undo
    /// pages handled. The background purge keeps running alongside. A
    /// shutdown ends it between two batches (`Interrupted`).
    pub async fn trim_below_lsn<R: RowPurge>(
        &self,
        row: &mut R,
        lsn: Lsn,
    ) -> Result<u64, DbErr> {
        let lsn = lsn.min(self.sys.current_lsn().unwrap_or(lsn));
        let _hold = {
            let mut r = self.retention.lock();
            match &mut r.held {
                Some(held) => {
                    if lsn > held.0 {
                        *held = self.sys.history_hold(lsn);
                    }
                    None
                }
                // Without retention purge would go on to newer history.
                None => Some(self.sys.history_hold(lsn)),
            }
        };
        let mut total = 0;
        loop {
            // The background purge may keep the lock until this has ended.
            let _run = tokio::select! {
                biased;
                () = self.sys.closing() => return Err(DbErr::Interrupted),
                run = self.run_lock.lock() => run,
            };
            let n = self.run_batch_low(row, true).await?;
            total += n;
            if n == 0 {
                break;
            }
        }
        Ok(total)
    }

    /// Runs batches until one handles no page (`srv_master_thread`'s
    /// "full purge").
    pub async fn run_until_idle<R: RowPurge>(
        &self,
        row: &mut R,
    ) -> Result<(), DbErr> {
        while self.run_batch(row).await? > 0 {}
        Ok(())
    }

    /// Starts the background purge task: a full purge every `interval`,
    /// or at once when [`PurgeTask::wake`] is called, until
    /// [`PurgeTask::shutdown`]. After [`PurgeTask::wake_for_logs`] it keeps
    /// its distance ([`PURGE_DISTANCE`]). After an error it tries the same
    /// record again, after a pause. If that never works, for example because a
    /// page is damaged, the history from there on stays.
    pub fn spawn<R: RowPurge + 'static>(
        &self,
        mut row: R,
        interval: Duration,
    ) -> PurgeTask {
        let notify = Arc::new(tokio::sync::Notify::new());
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let purge = self.clone();
        let n = notify.clone();
        let wants_all = Arc::new(AtomicBool::new(false));
        let all = wants_all.clone();
        let handle = tokio::spawn(async move {
            probe!(EngineTaskRuns { name: "purge" });
            // The pause after the last batch, if it failed.
            let mut failed = None;
            // Nobody has woken purge for a while. While others work, it
            // often has nothing more to do for a moment, and would cut off
            // each log alone.
            let mut idle = true;
            let mut keeps_distance = false;
            loop {
                // Or the engine was dropped without a shutdown.
                if *rx.borrow() || rx.has_changed().is_err() {
                    return Ok(());
                }
                #[cfg(test)]
                if is_planted(Plant::PurgeNotStopped) {
                    purge.run_until_idle(&mut row).await?;
                }
                let r = if keeps_distance && purge.is_close() {
                    Ok(0)
                } else {
                    let _run = purge.run_lock.lock().await;
                    purge.run_batch_low(&mut row, idle).await
                };
                match r {
                    // A shutdown came.
                    Err(DbErr::Interrupted) => return Err(DbErr::Interrupted),
                    Err(e) => {
                        // Not each time: it may fail forever.
                        if failed.is_none() {
                            tracing::error!(
                                "purge failed, and will try again: {e}"
                            );
                        }
                        let pause = failed
                            .map_or(FIRST_PAUSE, |p| MAX_PAUSE.min(2 * p));
                        failed = Some(pause);
                        purge.sys.set_purge_fails(true);
                        tokio::select! {
                            _ = rx.changed() => {}
                            _ = tokio::time::sleep(pause) => {}
                        }
                        continue;
                    }
                    Ok(n) => {
                        if failed.take().is_some() {
                            tracing::info!("purge works again");
                            purge.sys.set_purge_fails(false);
                        }
                        if n > 0 {
                            continue;
                        }
                    }
                }
                tokio::select! {
                    _ = rx.changed() => {}
                    _ = n.notified() => {
                        idle = false;
                        keeps_distance = !all.swap(false, Ordering::Relaxed);
                    }
                    _ = tokio::time::sleep(interval) => {
                        idle = true;
                        keeps_distance = false;
                    }
                }
            }
        });
        PurgeTask {
            notify,
            wants_all,
            shutdown: tx,
            handle,
            #[cfg(test)]
            n_wakes: Default::default(),
        }
    }
}

/// The background purge task (the purge part of `srv_master_thread`).
#[derive(Debug)]
pub struct PurgeTask {
    notify: Arc<tokio::sync::Notify>,
    /// Whoever wakes the task wants a full purge.
    wants_all: Arc<AtomicBool>,
    shutdown: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<Result<(), DbErr>>,
    #[cfg(test)]
    pub(crate) n_wakes: std::sync::atomic::AtomicUsize,
}

impl PurgeTask {
    /// Runs a full purge now.
    pub fn wake(&self) {
        self.wants_all.store(true, Ordering::Relaxed);
        self.wake_for_logs();
    }

    /// Purges all but the newest logs now.
    pub(crate) fn wake_for_logs(&self) {
        #[cfg(test)]
        self.n_wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_one();
    }

    /// Stops the task after its current batch and returns its result.
    pub async fn shutdown(self) -> Result<(), DbErr> {
        let _ = self.shutdown.send(true);
        self.handle.await.map_err(|_| DbErr::Error)?
    }
}
