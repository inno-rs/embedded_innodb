//! Read views (`read/read0read.c`, `include/read0read.ic`).
//!
//! A read view is a snapshot of the set of transactions whose changes a
//! consistent read sees: those that committed before the view was opened
//! (and the creating transaction itself). It is taken under the trx
//! system mutex from the transaction list.
//!
//! 1.0.6 has one list of the open views, under the same mutex. Here they are
//! in slots with a mutex each ([`OpenViews`]), and a thread always uses the
//! same slot. The slot also keeps the last view taken from the transaction
//! list. As long as no transaction has ended since, a view opened now would
//! see the same changes, because it doesn't see those of transactions that
//! have started since. So it is a copy, and needs only the mutex of the slot.
//!
//! Purge has the trx system mutex while it looks into all slots. If it looks
//! into a slot before a copy is made there, then the copy is made after the
//! last end of a transaction that purge knows of, and has been compared with
//! it. So the copy sees whatever the purge view sees.
//!
//! The mutex of a slot comes after the trx system mutex.

use std::sync::Arc;

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{
    buf::pool::sync::CachePadded,
    innodb::innodb0types::{DbErr, Lsn},
    trx::{
        trx0sys::{TrxSys, TrxSysState},
        trx0trx::Trx,
        trx0types::{TrxState, UndoNo},
    },
    ut::{
        ut0probe::probe,
        ut0sync::{AtomicU64, Mutex, Ordering},
    },
};

#[cfg(all(test, innodb_shuttle))]
#[path = "read0read_shuttle_tests.rs"]
pub(crate) mod shuttle_tests;

/// `VIEW_NORMAL` / `VIEW_HIGH_GRANULARITY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadViewType {
    /// A normal transaction-level view.
    Normal,
    /// A cursor view: also hides the creating transaction's own changes
    /// made after the view was created (undo number `>= undo_no`).
    HighGranularity,
}

/// A consistent read view (`read_view_t`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadView {
    /// `type`.
    pub view_type: ReadViewType,
    /// `undo_no`: for a high-granularity view, the creating
    /// transaction's undo number at creation.
    pub undo_no: UndoNo,
    /// `low_limit_no`: purge may remove undo logs of transactions with a
    /// number below this: the view does not need them.
    pub low_limit_no: u64,
    /// `low_limit_id`: changes by transactions with id `>=` this are not
    /// seen.
    pub low_limit_id: u64,
    /// `up_limit_id`: changes by transactions with id `<` this are seen.
    pub up_limit_id: u64,
    /// `trx_ids`: the transactions active when the view was opened, other
    /// than the creator, in descending order.
    pub trx_ids: Vec<u64>,
    /// `creator_trx_id`: 0 for the purge view.
    pub creator_trx_id: u64,
}

impl ReadView {
    /// `read_view_sees_trx_id`: whether the view sees the changes of
    /// transaction `trx_id`.
    pub fn sees_trx_id(&self, trx_id: u64) -> bool {
        // It may have started after the view that this is a copy of.
        let is_own = trx_id == self.creator_trx_id && trx_id != 0;
        if is_own && self.view_type == ReadViewType::Normal {
            return true;
        }
        if trx_id < self.up_limit_id {
            return true;
        }
        if trx_id >= self.low_limit_id {
            return false;
        }
        // Smallest first, like the reference.
        for &id in self.trx_ids.iter().rev() {
            if trx_id <= id {
                return trx_id < id;
            }
        }
        true
    }

    /// `lock_clust_rec_cons_read_sees`: whether a clustered index record
    /// with `DB_TRX_ID = trx_id` is visible as is; if not, an older
    /// version must be built ([`row_vers_build_for_consistent_read`]).
    ///
    /// [`row_vers_build_for_consistent_read`]:
    /// crate::read::row0vers::row_vers_build_for_consistent_read
    pub fn changes_visible(&self, trx_id: u64) -> bool {
        self.sees_trx_id(trx_id)
    }

    /// `lock_sec_rec_cons_read_sees`: whether all records of a secondary
    /// index page whose `PAGE_MAX_TRX_ID` is `max_trx_id` are visible; if
    /// not, the clustered index record must be consulted.
    pub fn sec_rec_visible(&self, max_trx_id: u64) -> bool {
        max_trx_id < self.up_limit_id
    }

    /// `read_view_open_now` over the transaction list in `st`.
    fn open_now(
        st: &TrxSysState,
        creator: u64,
        view_type: ReadViewType,
        undo_no: UndoNo,
    ) -> Self {
        let mut v = ReadView {
            view_type,
            undo_no,
            low_limit_no: st.max_trx_id,
            low_limit_id: st.max_trx_id,
            up_limit_id: 0,
            trx_ids: Vec::new(),
            creator_trx_id: creator,
        };
        // The transaction list is in descending id order.
        for (&id, e) in st.trx_list.iter().rev() {
            // A cursor view also lists its creator: its own changes are
            // filtered by undo number.
            let skip = view_type == ReadViewType::Normal && id == creator;
            if !skip
                && matches!(e.state, TrxState::Active | TrxState::Prepared)
            {
                v.trx_ids.push(id);
                // A transaction with a number below max_trx_id may still
                // be active, in the middle of its commit.
                v.low_limit_no = v.low_limit_no.min(e.no);
            }
        }
        v.up_limit_id = v.trx_ids.last().copied().unwrap_or(v.low_limit_id);
        v
    }

    /// The same view for transaction `creator`, which can be in `trx_ids`.
    fn for_creator(&self, creator: u64) -> Self {
        let mut v = ReadView { creator_trx_id: creator, ..self.clone() };
        v.trx_ids.retain(|&id| id != creator);
        v.up_limit_id = v.trx_ids.last().copied().unwrap_or(v.low_limit_id);
        v
    }

    /// The view as of `lsn`: it sees the transactions with a commit LSN at
    /// or below it. `lsn` must not be below the history floor. A commit
    /// that is not in the commit log yet counts as active.
    fn as_of(st: &TrxSysState, lsn: Lsn) -> Self {
        let n = st.commit_log.partition_point(|e| e.lsn <= lsn);
        // Ids from here on are of transactions that committed later or
        // never, or that wrote nothing.
        let low_limit_id = st
            .commit_log
            .range(..n)
            .map(|e| e.trx_id)
            .fold(st.history_floor_id, u64::max)
            + 1;
        let later = st.commit_log.range(n..).map(|e| (e.trx_id, e.trx_no));
        let active = st.trx_list.iter().filter(|(_, e)| {
            matches!(e.state, TrxState::Active | TrxState::Prepared)
                && e.commit_lsn.is_none_or(|c| c > lsn)
        });
        let mut low_limit_no = st.max_trx_id;
        let mut trx_ids = Vec::new();
        for (id, no) in later.chain(active.map(|(&id, e)| (id, e.no))) {
            low_limit_no = low_limit_no.min(no);
            if id < low_limit_id {
                trx_ids.push(id);
            }
        }
        ReadView {
            view_type: ReadViewType::Normal,
            undo_no: 0,
            low_limit_no,
            low_limit_id,
            up_limit_id: 0,
            trx_ids,
            creator_trx_id: 0,
        }
        .normalize()
    }

    /// Puts collected `trx_ids` in order, without duplicates and without
    /// the ids `low_limit_id` excludes, and sets `up_limit_id`.
    fn normalize(mut self) -> Self {
        self.trx_ids.retain(|&id| id < self.low_limit_id);
        self.trx_ids.sort_unstable_by(|a, b| b.cmp(a));
        self.trx_ids.dedup();
        self.up_limit_id =
            self.trx_ids.last().copied().unwrap_or(self.low_limit_id);
        self
    }

    /// The view purge uses: it sees a transaction only if every open view
    /// sees it, and one opened now would. 1.0.6 copies the oldest view
    /// (`read_view_oldest_copy_or_open_new`), which is the same as long as
    /// each view sees all that the views opened before it see. The
    /// creators of the open views are not seen either.
    fn for_purge(st: &TrxSysState, open: &[Arc<ReadView>]) -> Self {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::OLDEST_VIEW) {
            return shuttle_tests::oldest_view(st, open);
        }
        let mut v = ReadView::open_now(st, 0, ReadViewType::Normal, 0);
        #[cfg(test)]
        if is_planted(Plant::PurgeIgnoresViews) {
            return v;
        }
        for o in open {
            v.low_limit_no = v.low_limit_no.min(o.low_limit_no);
            v.low_limit_id = v.low_limit_id.min(o.low_limit_id);
            v.trx_ids.extend(&o.trx_ids);
            if o.creator_trx_id != 0 {
                v.trx_ids.push(o.creator_trx_id);
            }
        }
        v.normalize()
    }
}

/// The slots for open read views. With Shuttle, more only cost time.
const N_SLOTS: usize = if cfg!(innodb_shuttle) { 3 } else { 64 };

/// The open read views (`trx_sys->view_list`), see the module docs.
#[derive(Debug)]
pub(crate) struct OpenViews {
    slots: Vec<CachePadded<Mutex<ViewSlot>>>,
    /// How many transactions have ended. It changes under the trx system
    /// mutex, together with their state in the transaction list.
    n_ended: CachePadded<AtomicU64>,
}

#[derive(Debug, Default)]
struct ViewSlot {
    /// With their serials.
    open: Vec<(u64, Arc<ReadView>)>,
    n_opened: u64,
    /// The last view of [`ReadView::open_now`] without a creator, and
    /// [`OpenViews::n_ended`] at that time.
    last: Option<(u64, ReadView)>,
}

impl Default for OpenViews {
    fn default() -> Self {
        OpenViews {
            slots: (0..N_SLOTS).map(|_| Default::default()).collect(),
            n_ended: Default::default(),
        }
    }
}

impl OpenViews {
    /// The slot of the running thread.
    #[cfg(not(innodb_shuttle))]
    fn slot() -> usize {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        thread_local! {
            static SLOT: usize =
                NEXT.fetch_add(1, Ordering::Relaxed) as usize % N_SLOTS;
        }
        // While the thread ends, it may drop a transaction.
        SLOT.try_with(|s| *s).unwrap_or(0)
    }

    #[cfg(innodb_shuttle)]
    fn slot() -> usize {
        usize::from(shuttle::current::me()) % N_SLOTS
    }

    /// A transaction has ended: views opened from now on see its changes.
    /// The caller has the trx system mutex.
    pub(crate) fn trx_has_ended(&self, _: &mut TrxSysState) {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::END_NOT_COUNTED) {
            return;
        }
        self.n_ended.fetch_add(1, Ordering::Release);
    }

    /// All open views. For a purge view, the caller has the trx system mutex.
    fn all(&self) -> Vec<Arc<ReadView>> {
        let mut all = Vec::new();
        for slot in &self.slots {
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::SLOT_SKIPPED)
                && std::ptr::eq(slot, &self.slots[0])
            {
                continue;
            }
            all.extend(slot.lock().open.iter().map(|(_, v)| v.clone()));
        }
        all
    }

    /// Whether a view is open.
    pub(crate) fn any(&self) -> bool {
        self.slots.iter().any(|s| !s.lock().open.is_empty())
    }
}

/// An open read view, registered in a slot of [`OpenViews`] until it is
/// closed or dropped (`read_view_close`).
pub struct ReadViewHandle {
    sys: TrxSys,
    slot: usize,
    serial: u64,
    view: Arc<ReadView>,
}

impl std::fmt::Debug for ReadViewHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadViewHandle")
            .field("slot", &self.slot)
            .field("serial", &self.serial)
            .field("view", &self.view)
            .finish()
    }
}

impl std::ops::Deref for ReadViewHandle {
    type Target = ReadView;

    fn deref(&self) -> &ReadView {
        &self.view
    }
}

impl ReadViewHandle {
    /// The view.
    pub fn view(&self) -> &Arc<ReadView> {
        &self.view
    }

    /// Transaction `creator` has got its id, and sees its own changes. Purge
    /// needn't know: the view doesn't see the ids from now on anyway.
    pub(crate) fn set_creator(&mut self, creator: u64) {
        Arc::make_mut(&mut self.view).creator_trx_id = creator;
    }

    /// `read_view_close`.
    pub fn close(self) {}
}

impl Drop for ReadViewHandle {
    fn drop(&mut self) {
        let mut slot = self.sys.shared.views.slots[self.slot].lock();
        slot.open.retain(|(s, _)| *s != self.serial);
        probe!(locked, ViewClosed { view: self.serial });
    }
}

impl TrxSys {
    /// Registers `view`. The caller has the trx system mutex, so that purge
    /// can't overlook the view.
    pub(super) fn register_view(
        &self,
        _: &TrxSysState,
        view: ReadView,
    ) -> ReadViewHandle {
        let n = OpenViews::slot();
        self.register_view_in(n, &mut self.shared.views.slots[n].lock(), view)
    }

    fn register_view_in(
        &self,
        n: usize,
        slot: &mut ViewSlot,
        view: ReadView,
    ) -> ReadViewHandle {
        slot.n_opened += 1;
        let serial = slot.n_opened * N_SLOTS as u64 + n as u64;
        probe!(
            locked,
            ViewOpened { view: serial, needs_from: view.low_limit_no }
        );
        let view = Arc::new(view);
        slot.open.push((serial, view.clone()));
        ReadViewHandle { sys: self.clone(), slot: n, serial, view }
    }

    /// `read_view_open_now`: a view for transaction `creator` (0 for none)
    /// that sees exactly the transactions committed now.
    pub fn read_view_open_now(&self, creator: u64) -> ReadViewHandle {
        let views = &self.shared.views;
        let n = OpenViews::slot();
        {
            let mut slot = views.slots[n].lock();
            // Not before the mutex, see the module docs.
            let n_ended = views.n_ended.load(Ordering::Acquire);
            if let Some((as_of, last)) = &slot.last
                && *as_of == n_ended
            {
                let v = last.for_creator(creator);
                #[cfg(all(test, innodb_shuttle))]
                if bug_is_planted(shuttle_tests::COMPARED_TOO_EARLY) {
                    drop(slot);
                    shuttle_tests::let_others_run(500);
                    let mut slot = views.slots[n].lock();
                    return self.register_view_in(n, &mut slot, v);
                }
                return self.register_view_in(n, &mut slot, v);
            }
        }
        let st = self.state();
        let last = ReadView::open_now(&st, 0, ReadViewType::Normal, 0);
        let v = last.for_creator(creator);
        #[cfg(all(test, innodb_shuttle))]
        let last = match bug_is_planted(shuttle_tests::CREATOR_COPIED) {
            true => v.clone(),
            false => last,
        };
        let mut slot = views.slots[n].lock();
        slot.last = Some((views.n_ended.load(Ordering::Acquire), last));
        self.register_view_in(n, &mut slot, v)
    }

    /// Chooses the view of a purge batch and publishes it as
    /// `purge_sys->view`, in one critical section with moving the history
    /// floor: from then on a view may only be opened if it sees everything
    /// the purge view sees.
    pub fn purge_view_open(&self) -> Arc<ReadView> {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::LATE_FLOOR) {
            return shuttle_tests::purge_view_open_in_two_steps(self);
        }
        #[cfg(all(test, innodb_shuttle))]
        let early = bug_is_planted(shuttle_tests::SLOTS_FIRST).then(|| {
            let open = self.shared.views.all();
            shuttle_tests::let_others_run(100);
            open
        });
        let mut st = self.state();
        // How much DML must be delayed to reduce the purge lag.
        self.compute_dml_needed_delay(&st);
        let open = self.shared.views.all();
        #[cfg(all(test, innodb_shuttle))]
        let open = early.unwrap_or(open);
        let v = Arc::new(ReadView::for_purge(&st, &open));
        // What committed since the same view was opened is not seen.
        if st.purge_view.as_ref() != Some(&v) {
            st.advance_history_floor(&v);
            st.purge_view = Some(v.clone());
        }
        v
    }

    /// Opens a view as of `lsn`: it sees exactly the transactions whose
    /// commit LSN is at or below it. `MissingHistory` if purge may have
    /// removed something the view needs, `Error` if `lsn` is still to come.
    pub async fn read_view_open_at_lsn(
        &self,
        lsn: Lsn,
    ) -> Result<ReadViewHandle, DbErr> {
        if self.current_lsn().is_none_or(|now| lsn > now) {
            return Err(DbErr::Error);
        }
        // A commit is logged before its rollback segment is released. So
        // after this the commits at or below `lsn` are all in the log.
        for &id in self.rseg_ids() {
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::NO_WAIT) {
                break;
            }
            drop(self.rseg(id).ok_or(DbErr::Corruption)?.lock().await);
        }
        let st = self.state();
        if lsn < st.history_floor {
            return Err(DbErr::MissingHistory);
        }
        let v = ReadView::as_of(&st, lsn);
        Ok(self.register_view(&st, v))
    }

    /// Opens a view as of `lsn`, or as of the history floor if that is
    /// higher, to keep purge from going past it. Returns its LSN too.
    pub(crate) fn history_hold(&self, lsn: Lsn) -> (Lsn, ReadViewHandle) {
        let st = self.state();
        let lsn = lsn.max(st.history_floor);
        let v = ReadView::as_of(&st, lsn);
        (lsn, self.register_view(&st, v))
    }

    /// Number of open read views (`UT_LIST_GET_LEN(view_list)`).
    pub fn n_read_views(&self) -> usize {
        self.shared.views.all().len()
    }

    /// `read_cursor_view_create`: a high-granularity view for a cursor of
    /// `trx`, which does not see the changes `trx` makes after it.
    pub fn read_cursor_view_create(&self, trx: &Trx) -> ReadViewHandle {
        let undo_no = trx.get_undo_no();
        let st = self.state();
        let v = ReadView::open_now(
            &st,
            trx.id(),
            ReadViewType::HighGranularity,
            undo_no,
        );
        self.register_view(&st, v)
    }
}

impl Trx {
    /// `trx_assign_read_view`: the transaction's consistent read view,
    /// opened at the first consistent read and kept until commit (or, at
    /// READ COMMITTED, until [`Trx::close_read_view_for_read_committed`]).
    /// The transaction must be active.
    pub fn assign_read_view(&self) -> Result<Arc<ReadView>, DbErr> {
        self.assign_read_view_unless(|| false)
    }

    /// [`Self::assign_read_view`], but an error if `ended` says that another
    /// handle ends the transaction. That one closes the view later, under the
    /// mutex that is held here, so no view is opened after it.
    pub(crate) fn assign_read_view_unless(
        &self,
        ended: impl FnOnce() -> bool,
    ) -> Result<Arc<ReadView>, DbErr> {
        let sys = self.sys_handle()?;
        let mut i = self.lock_inner();
        if i.state != TrxState::Active || ended() {
            return Err(DbErr::Error);
        }
        if let Some(v) = &i.read_view {
            return Ok(v.view().clone());
        }
        let h = sys.read_view_open_now(self.id());
        let v = h.view().clone();
        i.read_view = Some(h);
        Ok(v)
    }

    /// The transaction's read view, if one is open.
    pub fn read_view(&self) -> Option<Arc<ReadView>> {
        self.lock_inner().read_view.as_ref().map(|h| h.view().clone())
    }

    /// `read_view_close_for_read_committed`: closes the read view at the
    /// end of a statement, so that the next one sees newer commits.
    pub fn close_read_view_for_read_committed(&self) {
        let h = self.lock_inner().read_view.take();
        drop(h);
    }
}
