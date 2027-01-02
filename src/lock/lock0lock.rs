//! The transaction lock system: table and record locks, lock waits and
//! deadlock detection.
//!
//! ref: lock/lock0lock.c, include/lock0lock.h, include/lock0priv.h,
//! srv/srv0srv.c (`srv_suspend_user_thread`,
//! `srv_lock_timeout_thread`).
//!
//! # Structure
//!
//! [`LockSys`] is a cheap, clonable, `Send + Sync` handle. All lock state
//! sits behind one internal `parking_lot` mutex (the reference's
//! `kernel_mutex`). Every public method takes the mutex, does its work
//! synchronously and releases it; nothing holds it across an `.await`.
//!
//! * Record locks are kept per page (`(space, page_no)`, the reference's
//!   `rec_hash` chain) in creation order. A record lock struct covers one
//!   page, one transaction and one `type_mode`, with a bitmap indexed by
//!   heap number and sized from the page's `PAGE_N_HEAP` plus a margin.
//! * Table locks are kept per table in FIFO order.
//! * Per transaction: the list of its lock structs (in creation order),
//!   its waiting lock, the deadlock mark, the "chosen as deadlock victim"
//!   flag and a wait slot (`tokio::sync::Notify`).
//!
//! # Waiting
//!
//! A lock request returns [`LockStatus::Granted`] or
//! [`LockStatus::Waiting`]. `Waiting` corresponds to `DB_LOCK_WAIT`: the
//! waiting request is already enqueued and the deadlock check already
//! ran (a deadlock gives `Err(DbErr::Deadlock)` straight away). The
//! caller releases its page latches and awaits [`LockWait::wait`]:
//!
//! * `Ok(())`: the lock wait ended. As with `que_thr` in the reference,
//!   the caller re-runs the operation; the lock is normally granted by
//!   then, but it may also have been cancelled because the record was
//!   moved or deleted, in which case the retry locks the new position.
//! * `Err(DbErr::Deadlock)`: another transaction's deadlock check chose
//!   this one as the victim and removed its request.
//! * `Err(DbErr::LockWaitTimeout)`: the request waited longer than
//!   `lock_wait_timeout` and was removed from the queue.
//!
//! Dropping a [`LockWait`] (including dropping the future of `wait()`)
//! removes the waiting request and grants whatever it was blocking, so a
//! cancelled caller leaks nothing.
//!
//! # Interface for the B-tree, row and trx layers
//!
//! Records are addressed by [`PageRef`] (page id and `n_heap`) plus a heap
//! number, so callers compute heap numbers under their own page latch.
//!
//! * row: [`LockSys::lock_table`], [`LockSys::rec_insert_check_and_lock`],
//!   [`LockSys::clust_rec_modify_check_and_lock`],
//!   [`LockSys::sec_rec_modify_check_and_lock`],
//!   [`LockSys::clust_rec_read_check_and_lock`],
//!   [`LockSys::sec_rec_read_check_and_lock`], [`LockSys::rec_unlock`].
//! * btr/page: [`LockSys::update_split_right`],
//!   [`LockSys::update_split_left`], [`LockSys::update_merge_right`],
//!   [`LockSys::update_merge_left`], [`LockSys::update_root_raise`],
//!   [`LockSys::update_copy_and_discard`], [`LockSys::update_discard`],
//!   [`LockSys::update_insert`], [`LockSys::update_delete`],
//!   [`LockSys::rec_reset_and_inherit_gap_locks`],
//!   [`LockSys::rec_store_on_page_infimum`],
//!   [`LockSys::rec_restore_from_page_infimum`],
//!   [`LockSys::move_reorganize_page`], [`LockSys::move_rec_list_end`],
//!   [`LockSys::move_rec_list_start`].
//! * trx: [`LockSys::release`] at commit and rollback,
//!   [`LockSys::cancel_wait`], [`LockSys::remove_all_on_table`] for DDL.

use std::{
    cmp::Ordering as CmpOrdering, collections::hash_map::Entry, fmt,
    sync::Arc, time::Duration,
};

use fixedbitset::FixedBitSet;
use tracing::{debug, trace, warn};

#[cfg(any(test, feature = "test-hooks"))]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    innodb::innodb0types::{DbErr, PageId, TrxId},
    lock::{
        lock0trx::{IsolationLevel, TrxHandle},
        lock0types::{
            LOCK_GAP, LOCK_INSERT_INTENTION, LOCK_MODE_MASK, LOCK_REC,
            LOCK_REC_NOT_GAP, LOCK_TABLE, LOCK_TYPE_MASK, LOCK_WAIT, LockId,
            LockIndex, LockMode, PageRef, TypeMode,
        },
    },
    page::page0page::{PAGE_HEAP_NO_INFIMUM, PAGE_HEAP_NO_SUPREMUM},
    row::row0trx::TrxById,
    ut::ut0hash::IdMap,
    ut::ut0sync::{
        AtomicU64, Instant, Notify, Ordering, SpinMutex, timeout_at,
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    row::row0shuttle_tests as row_tests, tests::test0shuttle::bug_is_planted,
};

/// `BTR_NO_LOCKING_FLAG`: the caller asks for no locking at all.
pub const BTR_NO_LOCKING_FLAG: usize = 2;

/// Restricts the length of the search in the waits-for graph.
pub const LOCK_MAX_N_STEPS_IN_DEADLOCK_CHECK: usize = 1_000_000;

/// Restricts the recursion depth of the search in the waits-for graph.
pub const LOCK_MAX_DEPTH_IN_DEADLOCK_CHECK: usize = 200;

/// Safety margin, in bits, added to a new record lock bitmap.
pub const LOCK_PAGE_BITMAP_MARGIN: usize = 64;

/// `lock_wait_timeout` default of the embedded API (`ib_cfg_init` sets
/// 60 seconds; the bare `srv` default of 2^30 means "no timeout").
pub const DEFAULT_LOCK_WAIT_TIMEOUT_SECS: u64 = 60;

/// Timeouts of this many seconds or more mean "wait forever", as in
/// `srv_suspend_user_thread`.
pub const LOCK_WAIT_TIMEOUT_INFINITE_SECS: u64 = 100_000_000;

const NO_TIMEOUT: u64 = u64::MAX;

#[cfg(all(test, not(innodb_shuttle)))]
#[path = "lock0lock_tests.rs"]
mod tests;

#[cfg(all(test, innodb_shuttle))]
#[path = "lock0lock_shuttle_tests.rs"]
mod shuttle_tests;

/// Result of one step of the deadlock search (`lock_deadlock_recursive`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeadlockResult {
    /// No deadlock found.
    NoDeadlock,
    /// A deadlock was found and the starting transaction is the victim.
    VictimIsStart,
    /// A deadlock was found and another transaction was chosen as the
    /// victim; the search must be repeated.
    VictimIsOther,
    /// The search exceeded the depth or step limit.
    ExceedMaxDepth,
}

/// Table or record part of a lock (`lock->un_member`).
#[derive(Clone, Debug)]
enum LockKind {
    Table { table_id: u64 },
    Rec { page_id: PageId, index: LockIndex, bits: FixedBitSet },
}

/// A lock struct (`lock_t`).
#[derive(Clone, Debug)]
struct Lock {
    id: LockId,
    trx_id: TrxId,
    type_mode: TypeMode,
    kind: LockKind,
}

impl Lock {
    fn mode(&self) -> LockMode {
        LockMode::from_type_mode(self.type_mode)
    }

    fn is_rec(&self) -> bool {
        self.type_mode & LOCK_TYPE_MASK == LOCK_REC
    }

    fn is_wait(&self) -> bool {
        self.type_mode & LOCK_WAIT != 0
    }

    fn is_gap(&self) -> bool {
        self.type_mode & LOCK_GAP != 0
    }

    fn is_rec_not_gap(&self) -> bool {
        self.type_mode & LOCK_REC_NOT_GAP != 0
    }

    fn is_insert_intention(&self) -> bool {
        self.type_mode & LOCK_INSERT_INTENTION != 0
    }

    /// `lock_rec_get_nth_bit`: false beyond the bitmap.
    fn nth_bit(&self, n: usize) -> bool {
        match &self.kind {
            LockKind::Rec { bits, .. } => n < bits.len() && bits[n],
            LockKind::Table { .. } => false,
        }
    }

    fn n_bits(&self) -> usize {
        match &self.kind {
            LockKind::Rec { bits, .. } => bits.len(),
            LockKind::Table { .. } => 0,
        }
    }

    fn bits_mut(&mut self) -> &mut FixedBitSet {
        match &mut self.kind {
            LockKind::Rec { bits, .. } => bits,
            LockKind::Table { .. } => unreachable!("table lock has no bitmap"),
        }
    }

    fn set_nth_bit(&mut self, n: usize) {
        let bits = self.bits_mut();
        debug_assert!(n < bits.len());
        bits.insert(n);
    }

    fn reset_nth_bit(&mut self, n: usize) {
        let bits = self.bits_mut();
        if n < bits.len() {
            bits.set(n, false);
        }
    }

    /// `lock_rec_find_set_bit`.
    fn find_set_bit(&self) -> Option<usize> {
        match &self.kind {
            LockKind::Rec { bits, .. } => bits.ones().next(),
            LockKind::Table { .. } => None,
        }
    }

    fn page_id(&self) -> PageId {
        match &self.kind {
            LockKind::Rec { page_id, .. } => *page_id,
            LockKind::Table { .. } => unreachable!("table lock has no page"),
        }
    }

    fn index(&self) -> LockIndex {
        match &self.kind {
            LockKind::Rec { index, .. } => *index,
            LockKind::Table { .. } => unreachable!("table lock has no index"),
        }
    }

    fn table_id(&self) -> u64 {
        match &self.kind {
            LockKind::Rec { index, .. } => index.table_id,
            LockKind::Table { table_id } => *table_id,
        }
    }

    fn info(&self) -> LockInfo {
        let (table_id, page_id, index, heap_nos) = match &self.kind {
            LockKind::Table { table_id } => (*table_id, None, None, vec![]),
            LockKind::Rec { page_id, index, bits } => (
                index.table_id,
                Some(*page_id),
                Some(*index),
                bits.ones().collect(),
            ),
        };
        LockInfo {
            id: self.id,
            trx_id: self.trx_id,
            type_mode: self.type_mode,
            table_id,
            page_id,
            index,
            heap_nos,
        }
    }
}

/// `lock_rec_has_to_wait`: does a new record lock request of `type_mode`
/// by `trx_id` have to wait for `lock2`, which has a bit set on the same
/// record?
fn rec_has_to_wait(
    trx_id: TrxId,
    type_mode: TypeMode,
    lock2: &Lock,
    lock_is_on_supremum: bool,
) -> bool {
    debug_assert!(lock2.is_rec());

    if trx_id == lock2.trx_id
        || LockMode::from_type_mode(type_mode).compatible(lock2.mode())
    {
        return false;
    }

    // Gap type locks without LOCK_INSERT_INTENTION do not need to wait
    // for anything: different users can have conflicting locks on gaps.
    if (lock_is_on_supremum || type_mode & LOCK_GAP != 0)
        && type_mode & LOCK_INSERT_INTENTION == 0
    {
        return false;
    }

    // A record lock (ORDINARY or REC_NOT_GAP) does not need to wait for
    // a gap type lock.
    if type_mode & LOCK_INSERT_INTENTION == 0 && lock2.is_gap() {
        return false;
    }

    // A lock on the gap does not need to wait for a REC_NOT_GAP lock.
    if type_mode & LOCK_GAP != 0 && lock2.is_rec_not_gap() {
        return false;
    }

    // No lock request waits for an insert intention lock.
    !lock2.is_insert_intention()
}

/// `lock_has_to_wait`: does the (waiting) `lock1` have to wait for
/// `lock2`? For record locks both must have the bit of the same record
/// set.
fn has_to_wait(lock1: &Lock, lock2: &Lock) -> bool {
    if lock1.trx_id == lock2.trx_id || lock1.mode().compatible(lock2.mode()) {
        return false;
    }

    if lock1.is_rec() {
        debug_assert!(lock2.is_rec());
        // A request on the supremum has bit 1 set.
        return rec_has_to_wait(
            lock1.trx_id,
            lock1.type_mode,
            lock2,
            lock1.nth_bit(PAGE_HEAP_NO_SUPREMUM),
        );
    }

    true
}

/// A read-only snapshot of a lock struct, for diagnostics and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockInfo {
    /// Lock id.
    pub id: LockId,
    /// Owning transaction.
    pub trx_id: TrxId,
    /// Full `type_mode` word, including `LOCK_TABLE`/`LOCK_REC`.
    pub type_mode: TypeMode,
    /// Table the lock belongs to.
    pub table_id: u64,
    /// Page of a record lock.
    pub page_id: Option<PageId>,
    /// Index of a record lock.
    pub index: Option<LockIndex>,
    /// Heap numbers set in a record lock bitmap.
    pub heap_nos: Vec<usize>,
}

impl LockInfo {
    /// Lock mode.
    pub fn mode(&self) -> LockMode {
        LockMode::from_type_mode(self.type_mode)
    }

    /// `LOCK_WAIT` is set.
    pub fn is_waiting(&self) -> bool {
        self.type_mode & LOCK_WAIT != 0
    }

    /// Record lock.
    pub fn is_rec(&self) -> bool {
        self.type_mode & LOCK_TYPE_MASK == LOCK_REC
    }

    /// `LOCK_GAP` is set.
    pub fn is_gap(&self) -> bool {
        self.type_mode & LOCK_GAP != 0
    }

    /// `LOCK_REC_NOT_GAP` is set.
    pub fn is_rec_not_gap(&self) -> bool {
        self.type_mode & LOCK_REC_NOT_GAP != 0
    }

    /// `LOCK_INSERT_INTENTION` is set.
    pub fn is_insert_intention(&self) -> bool {
        self.type_mode & LOCK_INSERT_INTENTION != 0
    }

    /// The flag bits (`LOCK_GAP`, `LOCK_REC_NOT_GAP`,
    /// `LOCK_INSERT_INTENTION`) without mode, type and wait bits.
    pub fn flags(&self) -> TypeMode {
        self.type_mode & (LOCK_GAP | LOCK_REC_NOT_GAP | LOCK_INSERT_INTENTION)
    }
}

/// What a release has removed. It is dropped without the mutex.
#[derive(Default)]
struct Gone {
    trx: Option<TrxEntry>,
    /// The locks of a short transaction, each with its queue if that was the
    /// last one in it.
    locks: [Option<(Lock, Option<Vec<LockId>>)>; 4],
}

/// Per-transaction lock state.
struct TrxEntry {
    trx: TrxHandle,
    /// `trx->trx_locks`, in creation order.
    locks: Vec<LockId>,
    /// `trx->wait_lock`.
    wait_lock: Option<LockId>,
    /// `trx->que_state == TRX_QUE_LOCK_WAIT`.
    lock_wait: bool,
    /// The current wait has come to [`LockWait::wait`]: it holds no page
    /// latches any more and has read the timeout.
    #[cfg(any(test, feature = "test-hooks"))]
    suspended: bool,
    /// `trx->was_chosen_as_deadlock_victim`.
    victim: bool,
    /// `trx->deadlock_mark`.
    deadlock_mark: bool,
    /// Number of lock waits started so far; a [`LockWait`] only acts on
    /// the wait it was created for.
    wait_seq: u64,
    /// Wait slot: the suspended future parks here. Most transactions never
    /// wait, so the first wait makes it.
    notify: Option<Arc<Notify>>,
}

/// Outcome of a lock request inside the lock mutex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Req {
    Granted,
    /// Waiting; the wait's sequence number.
    Wait(u64),
}

/// How many tables can have an entry in [`LockState::tables`] without a lock.
const KEPT_TABLES: usize = 1024;

/// The lock tables. Every method expects the caller to hold the mutex.
///
/// It has cache lines of its own: the threads that wait for the mutex read its
/// state again and again, and so they would take the line with the first fields
/// from the thread that has it.
#[derive(Default)]
#[repr(align(128))]
struct LockState {
    locks: IdMap<LockId, Lock>,
    rec_hash: IdMap<PageId, Vec<LockId>>,
    /// A table stays when its last lock goes, because the next transaction that
    /// uses it needs the entry again. When there are more than [`KEPT_TABLES`]
    /// without a lock, all of them go: most may be dropped or truncated ones,
    /// which nobody uses again.
    tables: IdMap<u64, Vec<LockId>>,
    /// How many of `tables` have no lock.
    n_idle_tables: usize,
    trxs: IdMap<TrxId, TrxEntry>,
    next_lock_id: u64,
    /// How many requests wait for a lock on a table.
    n_table_waits: usize,
    /// See `LockSys::on_suspend`.
    #[cfg(any(test, feature = "test-hooks"))]
    on_suspend: Option<Box<dyn Fn() + Send + Sync>>,
}

impl LockState {
    fn lock(&self, id: LockId) -> &Lock {
        self.locks.get(&id).expect("lock id is live")
    }

    fn lock_mut(&mut self, id: LockId) -> &mut Lock {
        self.locks.get_mut(&id).expect("lock id is live")
    }

    fn trx(&self, trx_id: TrxId) -> &TrxEntry {
        self.trxs.get(&trx_id).expect("trx has lock state")
    }

    fn trx_mut(&mut self, trx_id: TrxId) -> &mut TrxEntry {
        self.trxs.get_mut(&trx_id).expect("trx has lock state")
    }

    fn ensure_trx(&mut self, trx: &TrxHandle) -> TrxId {
        let id = trx.id();
        debug_assert_ne!(id.0, 0, "a transaction without an id gets a lock");
        self.trxs.entry(id).or_insert_with(|| TrxEntry {
            trx: trx.clone(),
            locks: Vec::new(),
            wait_lock: None,
            lock_wait: false,
            #[cfg(any(test, feature = "test-hooks"))]
            suspended: false,
            victim: false,
            deadlock_mark: false,
            wait_seq: 0,
            notify: None,
        });
        id
    }

    /// [`Self::ensure_trx`] for a request of `trx`. An error if it has ended,
    /// or has no id.
    fn admit(&mut self, trx: &TrxHandle) -> Result<TrxId, DbErr> {
        if trx.has_ended() || trx.id().0 == 0 {
            return Err(DbErr::Error);
        }
        Ok(self.ensure_trx(trx))
    }

    fn page_locks(&self, page_id: PageId) -> &[LockId] {
        self.rec_hash.get(&page_id).map(Vec::as_slice).unwrap_or(&[])
    }

    fn table_locks(&self, table_id: u64) -> &[LockId] {
        self.tables.get(&table_id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Locks on `page_id` with the bit of `heap_no` set, in queue order
    /// (`lock_rec_get_first` / `lock_rec_get_next`).
    fn rec_locks_on(&self, page_id: PageId, heap_no: usize) -> Vec<LockId> {
        self.page_locks(page_id)
            .iter()
            .copied()
            .filter(|id| self.lock(*id).nth_bit(heap_no))
            .collect()
    }

    fn next_id(&mut self) -> LockId {
        self.next_lock_id += 1;
        LockId(self.next_lock_id)
    }

    fn remove_from_trx_list(&mut self, trx_id: TrxId, id: LockId) {
        let locks = &mut self.trx_mut(trx_id).locks;
        let pos = locks
            .iter()
            .rposition(|l| *l == id)
            .expect("lock is in its trx's list");
        locks.remove(pos);
    }

    /// `lock_set_lock_and_trx_wait`.
    fn set_lock_and_trx_wait(&mut self, id: LockId, trx_id: TrxId) {
        let entry = self.trx_mut(trx_id);
        debug_assert!(entry.wait_lock.is_none());
        entry.wait_lock = Some(id);
        let lock = self.lock_mut(id);
        lock.type_mode |= LOCK_WAIT;
        let is_table = !lock.is_rec();
        self.n_table_waits += is_table as usize;
    }

    /// `lock_reset_lock_and_trx_wait`.
    fn reset_lock_and_trx_wait(&mut self, id: LockId) {
        let lock = self.lock_mut(id);
        debug_assert!(lock.is_wait());
        lock.type_mode &= !LOCK_WAIT;
        let (trx_id, is_table) = (lock.trx_id, !lock.is_rec());
        let entry = self.trx_mut(trx_id);
        debug_assert_eq!(entry.wait_lock, Some(id));
        entry.wait_lock = None;
        self.n_table_waits -= is_table as usize;
    }

    /// `trx_end_lock_wait`: resume the suspended transaction.
    fn end_lock_wait(&mut self, trx_id: TrxId) {
        let entry = self.trx_mut(trx_id);
        entry.lock_wait = false;
        if let Some(notify) = &entry.notify {
            notify.notify_one();
        }
    }

    // ---------------------------------------------------------------
    // Record lock queue analysis.
    // ---------------------------------------------------------------

    /// `lock_rec_has_expl`: a GRANTED lock of `trx_id` on the record at
    /// least as strong as `precise_mode`.
    fn rec_has_expl(
        &self,
        precise_mode: TypeMode,
        page_id: PageId,
        heap_no: usize,
        trx_id: TrxId,
    ) -> Option<LockId> {
        let mode = LockMode::from_type_mode(precise_mode);
        debug_assert!(mode.is_rec_mode());
        debug_assert!(precise_mode & LOCK_INSERT_INTENTION == 0);
        let supremum = heap_no == PAGE_HEAP_NO_SUPREMUM;

        self.page_locks(page_id).iter().copied().find(|id| {
            let lock = self.lock(*id);
            lock.nth_bit(heap_no)
                && lock.trx_id == trx_id
                && lock.mode().stronger_or_eq(mode)
                && !lock.is_wait()
                && (!lock.is_rec_not_gap()
                    || precise_mode & LOCK_REC_NOT_GAP != 0
                    || supremum)
                && (!lock.is_gap() || precise_mode & LOCK_GAP != 0 || supremum)
                && !lock.is_insert_intention()
        })
    }

    /// `lock_rec_other_has_expl_req` (debug checks only).
    fn rec_other_has_expl_req(
        &self,
        mode: LockMode,
        gap: bool,
        wait: bool,
        page_id: PageId,
        heap_no: usize,
        trx_id: TrxId,
    ) -> Option<LockId> {
        self.page_locks(page_id).iter().copied().find(|id| {
            let lock = self.lock(*id);
            lock.nth_bit(heap_no)
                && lock.trx_id != trx_id
                && (gap
                    || !(lock.is_gap() || heap_no == PAGE_HEAP_NO_SUPREMUM))
                && (wait || !lock.is_wait())
                && lock.mode().stronger_or_eq(mode)
        })
    }

    /// `lock_rec_other_has_conflicting`: a lock request (granted or
    /// waiting) of another transaction that a new request of `mode` on
    /// the record would have to wait for.
    fn rec_other_has_conflicting(
        &self,
        mode: TypeMode,
        page_id: PageId,
        heap_no: usize,
        trx_id: TrxId,
    ) -> Option<LockId> {
        let supremum = heap_no == PAGE_HEAP_NO_SUPREMUM;
        self.page_locks(page_id).iter().copied().find(|id| {
            let lock = self.lock(*id);
            lock.nth_bit(heap_no)
                && rec_has_to_wait(trx_id, mode, lock, supremum)
        })
    }

    /// `lock_rec_find_similar_on_page`.
    fn rec_find_similar_on_page(
        &self,
        type_mode: TypeMode,
        heap_no: usize,
        page_id: PageId,
        trx_id: TrxId,
    ) -> Option<LockId> {
        self.page_locks(page_id).iter().copied().find(|id| {
            let lock = self.lock(*id);
            lock.trx_id == trx_id
                && lock.type_mode == type_mode
                && lock.n_bits() > heap_no
        })
    }

    /// `lock_rec_has_to_wait_in_queue`: does the waiting record lock
    /// still have to wait for a lock ahead of it?
    fn rec_has_to_wait_in_queue(&self, wait_id: LockId) -> bool {
        let wait_lock = self.lock(wait_id);
        debug_assert!(wait_lock.is_wait());
        let Some(heap_no) = wait_lock.find_set_bit() else {
            return false;
        };

        for id in self.page_locks(wait_lock.page_id()) {
            if *id == wait_id {
                break;
            }
            let lock = self.lock(*id);
            if lock.nth_bit(heap_no) && has_to_wait(wait_lock, lock) {
                return true;
            }
        }
        false
    }

    // ---------------------------------------------------------------
    // Record lock creation and queueing.
    // ---------------------------------------------------------------

    /// `lock_rec_create`: a new record lock struct, last in the page's
    /// queue. Does not check compatibility or deadlocks.
    fn rec_create(
        &mut self,
        mut type_mode: TypeMode,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        trx_id: TrxId,
    ) -> LockId {
        // All locks on the supremum are gap type locks.
        if heap_no == PAGE_HEAP_NO_SUPREMUM {
            type_mode &= !(LOCK_GAP | LOCK_REC_NOT_GAP);
        }

        let n_bytes = 1 + (page.n_heap + LOCK_PAGE_BITMAP_MARGIN) / 8;
        let mut n_bits = n_bytes * 8;
        if heap_no >= n_bits {
            debug_assert!(false, "heap_no {heap_no} beyond n_heap");
            n_bits = (heap_no / 8 + 1) * 8;
        }
        let mut bits = FixedBitSet::with_capacity(n_bits);
        bits.insert(heap_no);

        let id = self.next_id();
        let lock = Lock {
            id,
            trx_id,
            type_mode: (type_mode & !(LOCK_TYPE_MASK | LOCK_WAIT)) | LOCK_REC,
            kind: LockKind::Rec { page_id: page.page_id, index, bits },
        };
        self.locks.insert(id, lock);
        self.trx_mut(trx_id).locks.push(id);
        self.rec_hash.entry(page.page_id).or_default().push(id);

        if type_mode & LOCK_WAIT != 0 {
            self.set_lock_and_trx_wait(id, trx_id);
        }
        id
    }

    /// `lock_rec_add_to_queue`: adds a lock request to the record's
    /// queue, reusing a similar lock struct of the transaction on the
    /// page when nobody waits on the record. Does not check
    /// compatibility or deadlocks.
    fn rec_add_to_queue(
        &mut self,
        mut type_mode: TypeMode,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        trx_id: TrxId,
    ) -> LockId {
        let mode = LockMode::from_type_mode(type_mode);
        assert!(mode.is_rec_mode());

        if type_mode & (LOCK_WAIT | LOCK_GAP) == 0 {
            let other =
                if mode == LockMode::S { LockMode::X } else { LockMode::S };
            debug_assert!(
                self.rec_other_has_expl_req(
                    other,
                    false,
                    true,
                    page.page_id,
                    heap_no,
                    trx_id
                )
                .is_none(),
                "granting a record lock that conflicts with another trx"
            );
        }

        type_mode |= LOCK_REC;

        if heap_no == PAGE_HEAP_NO_SUPREMUM {
            type_mode &= !(LOCK_GAP | LOCK_REC_NOT_GAP);
        }

        let somebody_waits = self.page_locks(page.page_id).iter().any(|id| {
            let lock = self.lock(*id);
            lock.is_wait() && lock.nth_bit(heap_no)
        });

        if !somebody_waits
            && type_mode & LOCK_WAIT == 0
            && let Some(id) = self.rec_find_similar_on_page(
                type_mode,
                heap_no,
                page.page_id,
                trx_id,
            )
        {
            self.lock_mut(id).set_nth_bit(heap_no);
            return id;
        }

        self.rec_create(type_mode, page, heap_no, index, trx_id)
    }

    /// `lock_rec_lock_fast`: no lock on the page, or exactly one lock of
    /// this transaction with the right `type_mode`.
    fn rec_lock_fast(
        &mut self,
        impl_: bool,
        mode: TypeMode,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        trx_id: TrxId,
    ) -> bool {
        let locks = self.page_locks(page.page_id);
        match locks {
            [] => {
                if !impl_ {
                    self.rec_create(mode, page, heap_no, index, trx_id);
                }
                true
            }
            [id] => {
                let id = *id;
                let lock = self.lock(id);
                if lock.trx_id != trx_id
                    || lock.type_mode != (mode | LOCK_REC)
                    || lock.n_bits() <= heap_no
                {
                    return false;
                }
                if !impl_ && !lock.nth_bit(heap_no) {
                    self.lock_mut(id).set_nth_bit(heap_no);
                }
                true
            }
            _ => false,
        }
    }

    /// `lock_rec_lock_slow`.
    fn rec_lock_slow(
        &mut self,
        impl_: bool,
        mode: TypeMode,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        trx_id: TrxId,
    ) -> Result<Req, DbErr> {
        if self.rec_has_expl(mode, page.page_id, heap_no, trx_id).is_some() {
            // The trx already has a strong enough lock.
            Ok(Req::Granted)
        } else if self
            .rec_other_has_conflicting(mode, page.page_id, heap_no, trx_id)
            .is_some()
        {
            self.rec_enqueue_waiting(mode, page, heap_no, index, trx_id)
        } else {
            if !impl_ {
                self.rec_add_to_queue(
                    LOCK_REC | mode,
                    page,
                    heap_no,
                    index,
                    trx_id,
                );
            }
            Ok(Req::Granted)
        }
    }

    /// `lock_rec_lock`.
    fn rec_lock(
        &mut self,
        impl_: bool,
        mode: TypeMode,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        trx_id: TrxId,
    ) -> Result<Req, DbErr> {
        debug_assert!(LockMode::from_type_mode(mode).is_rec_mode());
        debug_assert!(matches!(
            mode & !LOCK_MODE_MASK,
            0 | LOCK_GAP | LOCK_REC_NOT_GAP
        ));
        if self.rec_lock_fast(impl_, mode, page, heap_no, index, trx_id) {
            Ok(Req::Granted)
        } else {
            self.rec_lock_slow(impl_, mode, page, heap_no, index, trx_id)
        }
    }

    /// `lock_rec_enqueue_waiting`: enqueues a waiting request and runs
    /// the deadlock check.
    fn rec_enqueue_waiting(
        &mut self,
        type_mode: TypeMode,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        trx_id: TrxId,
    ) -> Result<Req, DbErr> {
        let id = self.rec_create(
            type_mode | LOCK_WAIT,
            page,
            heap_no,
            index,
            trx_id,
        );

        if self.deadlock_occurs(id, trx_id) {
            // 1.0.6 only resets the bit and the wait flag and leaves an
            // empty struct behind; nobody can be queued behind a request
            // that was created a moment ago, so removing it is the same.
            self.reset_lock_and_trx_wait(id);
            self.rec_discard(id);
            return Err(DbErr::Deadlock);
        }

        self.finish_enqueue(trx_id)
    }

    /// Common tail of the enqueue functions: if deadlock resolution
    /// already granted the request, no wait is needed.
    fn finish_enqueue(&mut self, trx_id: TrxId) -> Result<Req, DbErr> {
        let entry = self.trx_mut(trx_id);
        if entry.wait_lock.is_none() {
            return Ok(Req::Granted);
        }
        entry.lock_wait = true;
        #[cfg(any(test, feature = "test-hooks"))]
        {
            entry.suspended = false;
        }
        entry.victim = false;
        entry.wait_seq += 1;
        entry.notify.get_or_insert_with(|| Arc::new(Notify::new()));
        trace!(trx = %trx_id, "lock wait");
        Ok(Req::Wait(entry.wait_seq))
    }

    // ---------------------------------------------------------------
    // Grant, cancel, dequeue.
    // ---------------------------------------------------------------

    /// `lock_grant`.
    fn grant(&mut self, id: LockId) {
        self.reset_lock_and_trx_wait(id);
        let trx_id = self.lock(id).trx_id;
        trace!(trx = %trx_id, lock = %id, "lock wait ends");
        self.remember_table_lock(id);
        if self.trx(trx_id).lock_wait {
            self.end_lock_wait(trx_id);
        }
    }

    /// `lock_rec_cancel`: cancels a waiting record lock request and
    /// resumes its transaction. Does not grant requests behind it.
    fn rec_cancel(&mut self, id: LockId) {
        let lock = self.lock_mut(id);
        if let Some(heap_no) = lock.find_set_bit() {
            lock.reset_nth_bit(heap_no);
        }
        let trx_id = lock.trx_id;
        self.reset_lock_and_trx_wait(id);
        self.end_lock_wait(trx_id);
    }

    /// Removes a record lock struct from the page queue, the trx list
    /// and the lock table.
    fn rec_discard(&mut self, id: LockId) {
        let (lock, _) = self.unqueue(id);
        self.remove_from_trx_list(lock.trx_id, id);
    }

    /// Removes a lock from its queue and the lock table, but not from the list
    /// of its transaction. Returns it, and its queue if that is gone, too.
    fn unqueue(&mut self, id: LockId) -> (Lock, Option<Vec<LockId>>) {
        let take_out = |queue: &mut Vec<LockId>| {
            // Mostly nobody else has a lock there.
            if *queue == [id] {
                queue.clear();
                return true;
            }
            let pos = queue.iter().position(|l| *l == id);
            queue.remove(pos.expect("lock in queue"));
            queue.is_empty()
        };
        let lock = self.locks.remove(&id).expect("lock id is live");
        let mut rest = None;
        match &lock.kind {
            LockKind::Rec { page_id, .. } => {
                let Entry::Occupied(mut q) = self.rec_hash.entry(*page_id)
                else {
                    unreachable!("page has locks");
                };
                if take_out(q.get_mut()) {
                    rest = Some(q.remove());
                }
            }
            LockKind::Table { table_id } => {
                let queue = self.tables.get_mut(table_id);
                if take_out(queue.expect("table has locks")) {
                    self.n_idle_tables += 1;
                }
                if self.n_idle_tables > KEPT_TABLES {
                    self.tables.retain(|_, queue| !queue.is_empty());
                    self.n_idle_tables = 0;
                }
            }
        }
        (lock, rest)
    }

    /// `lock_rec_dequeue_from_page`: removes the lock struct (all of its
    /// bits) and grants waiting requests on the page that are no longer
    /// blocked, in queue order.
    fn rec_dequeue_from_page(&mut self, id: LockId) {
        let page_id = self.lock(id).page_id();
        self.rec_discard(id);
        self.grant_waiters_on_page(page_id);
    }

    fn grant_waiters_on_page(&mut self, page_id: PageId) {
        for id in self.waiters(self.page_locks(page_id)) {
            if !self.rec_has_to_wait_in_queue(id) {
                self.grant(id);
            }
        }
    }

    fn waiters(&self, queue: &[LockId]) -> Vec<LockId> {
        queue.iter().copied().filter(|l| self.lock(*l).is_wait()).collect()
    }

    /// `lock_rec_free_all_from_discard_page`.
    fn rec_free_all_from_discard_page(&mut self, page_id: PageId) {
        for id in self.page_locks(page_id).to_vec() {
            debug_assert!(self.lock(id).find_set_bit().is_none());
            if self.lock(id).is_wait() {
                self.reset_lock_and_trx_wait(id);
            }
            self.rec_discard(id);
        }
    }

    /// `lock_rec_reset_and_release_wait`: resets the lock bits of one
    /// record; waiting requests on it are cancelled.
    fn rec_reset_and_release_wait(&mut self, page_id: PageId, heap_no: usize) {
        for id in self.rec_locks_on(page_id, heap_no) {
            if self.lock(id).is_wait() {
                self.rec_cancel(id);
            } else {
                self.lock_mut(id).reset_nth_bit(heap_no);
            }
        }
    }

    /// `lock_cancel_waiting_and_release`.
    fn cancel_waiting_and_release(&mut self, id: LockId) {
        let lock = self.lock(id);
        let trx_id = lock.trx_id;
        let is_rec = lock.is_rec();
        self.reset_lock_and_trx_wait(id);
        if is_rec {
            self.rec_dequeue_from_page(id);
        } else {
            self.table_dequeue(id);
        }
        self.end_lock_wait(trx_id);
    }

    // ---------------------------------------------------------------
    // Moving and inheriting record locks.
    // ---------------------------------------------------------------

    /// `lock_rec_inherit_to_gap`: the heir inherits the locks of the
    /// donor record as granted gap locks (the donor keeps its locks).
    /// Insert intention locks are never inherited.
    ///
    /// An S lock is inherited if it covers the gap before the donor. At
    /// READ COMMITTED only a duplicate or foreign key check sets such a
    /// lock, and needs it. 1.0.6 inherits no S lock, so that others could
    /// insert into a gap that was locked. An S lock on the record alone is
    /// mostly that of an insert, which has no use for the gap: two inserts
    /// that wait for a third one of the same key would lock each other out
    /// if that is rolled back.
    ///
    /// Of the other locks, all are inherited but those of READ COMMITTED.
    fn rec_inherit_to_gap(
        &mut self,
        heir: PageRef,
        donor: PageId,
        heir_heap_no: usize,
        heap_no: usize,
    ) {
        for id in self.rec_locks_on(donor, heap_no) {
            let lock = self.lock(id);
            let (mode, index, trx_id) =
                (lock.mode(), lock.index(), lock.trx_id);
            let inherits = if mode == LockMode::S {
                heap_no == PAGE_HEAP_NO_SUPREMUM || !lock.is_rec_not_gap()
            } else {
                self.trx(trx_id).trx.isolation_level()
                    != IsolationLevel::ReadCommitted
            };
            if !lock.is_insert_intention() && inherits {
                self.rec_add_to_queue(
                    LOCK_REC | LOCK_GAP | mode.bits(),
                    heir,
                    heir_heap_no,
                    index,
                    trx_id,
                );
            }
        }
    }

    /// `lock_rec_inherit_to_gap_if_gap_lock`.
    fn rec_inherit_to_gap_if_gap_lock(
        &mut self,
        page: PageRef,
        heir_heap_no: usize,
        heap_no: usize,
    ) {
        for id in self.rec_locks_on(page.page_id, heap_no) {
            let lock = self.lock(id);
            if !lock.is_insert_intention()
                && (heap_no == PAGE_HEAP_NO_SUPREMUM || !lock.is_rec_not_gap())
            {
                let (mode, index, trx_id) =
                    (lock.mode(), lock.index(), lock.trx_id);
                self.rec_add_to_queue(
                    LOCK_REC | LOCK_GAP | mode.bits(),
                    page,
                    heir_heap_no,
                    index,
                    trx_id,
                );
            }
        }
    }

    /// `lock_rec_move`: moves the locks of the donor record to the
    /// receiver (which must have none) and resets the donor's bits.
    /// Waiting requests stay waiting, at the end of the receiver queue.
    fn rec_move(
        &mut self,
        receiver: PageRef,
        donor: PageId,
        receiver_heap_no: usize,
        donor_heap_no: usize,
    ) {
        for id in self.rec_locks_on(donor, donor_heap_no) {
            let lock = self.lock_mut(id);
            let type_mode = lock.type_mode;
            lock.reset_nth_bit(donor_heap_no);
            let (index, trx_id) = (lock.index(), lock.trx_id);
            if type_mode & LOCK_WAIT != 0 {
                self.reset_lock_and_trx_wait(id);
            }
            // The bit is reset first, so this works if donor == receiver.
            self.rec_add_to_queue(
                type_mode,
                receiver,
                receiver_heap_no,
                index,
                trx_id,
            );
        }
    }

    /// Body of `lock_move_rec_list_end` / `lock_move_rec_list_start`:
    /// for every lock on `old`, moves the bits named by `moved` (pairs of
    /// old and new heap numbers, in record order) to `new`.
    fn move_rec_list(
        &mut self,
        new: PageRef,
        old: PageId,
        moved: &[(usize, usize)],
    ) {
        for id in self.page_locks(old).to_vec() {
            let type_mode = self.lock(id).type_mode;
            for &(old_heap_no, new_heap_no) in moved {
                let lock = self.lock_mut(id);
                if !lock.nth_bit(old_heap_no) {
                    continue;
                }
                lock.reset_nth_bit(old_heap_no);
                let (index, trx_id) = (lock.index(), lock.trx_id);
                if type_mode & LOCK_WAIT != 0 && lock.is_wait() {
                    self.reset_lock_and_trx_wait(id);
                }
                #[cfg(all(test, innodb_shuttle))]
                if type_mode & LOCK_WAIT != 0
                    && bug_is_planted(row_tests::WAITERS_LOST)
                {
                    continue;
                }
                self.rec_add_to_queue(
                    type_mode,
                    new,
                    new_heap_no,
                    index,
                    trx_id,
                );
            }
        }
    }

    /// `lock_move_reorganize_page`.
    fn move_reorganize_page(&mut self, page: PageRef, map: &[(usize, usize)]) {
        let ids = self.page_locks(page.page_id).to_vec();
        if ids.is_empty() {
            return;
        }

        // Copy the locks, then reset the bitmaps and wait flags of the
        // originals.
        let mut old_locks = Vec::with_capacity(ids.len());
        for id in ids {
            let copy = self.lock(id).clone();
            if copy.is_wait() {
                self.reset_lock_and_trx_wait(id);
            }
            self.lock_mut(id).bits_mut().clear();
            old_locks.push(copy);
        }

        for mut old in old_locks {
            for &(old_heap_no, new_heap_no) in map {
                if old.nth_bit(old_heap_no) {
                    old.reset_nth_bit(old_heap_no);
                    self.rec_add_to_queue(
                        old.type_mode,
                        page,
                        new_heap_no,
                        old.index(),
                        old.trx_id,
                    );
                }
            }
            debug_assert!(
                old.find_set_bit().is_none(),
                "lock_move_reorganize_page: bit not moved"
            );
        }
    }

    // ---------------------------------------------------------------
    // Table locks.
    // ---------------------------------------------------------------

    /// `lock_table_create`.
    fn table_create(
        &mut self,
        table_id: u64,
        type_mode: TypeMode,
        trx_id: TrxId,
    ) -> LockId {
        let id = self.next_id();
        let lock = Lock {
            id,
            trx_id,
            type_mode: (type_mode & !LOCK_WAIT) | LOCK_TABLE,
            kind: LockKind::Table { table_id },
        };
        self.locks.insert(id, lock);
        self.trx_mut(trx_id).locks.push(id);
        let queue = match self.tables.entry(table_id) {
            Entry::Occupied(queue) => {
                let queue = queue.into_mut();
                self.n_idle_tables -= queue.is_empty() as usize;
                queue
            }
            Entry::Vacant(table) => table.insert(Vec::new()),
        };
        queue.push(id);
        if type_mode & LOCK_WAIT != 0 {
            self.set_lock_and_trx_wait(id, trx_id);
        }
        self.remember_table_lock(id);
        id
    }

    /// Notes the lock in its transaction, if it is on a table and granted.
    fn remember_table_lock(&self, id: LockId) {
        let lock = self.lock(id);
        let waits = lock.is_wait();
        #[cfg(all(test, innodb_shuttle))]
        let waits = waits && !bug_is_planted(shuttle_tests::NOTED_TOO_EARLY);
        if let LockKind::Table { table_id } = lock.kind
            && !waits
            && let Some(noted) = self.trx(lock.trx_id).trx.table_locks()
        {
            noted.add(table_id, lock.mode());
        }
    }

    /// `lock_table_remove_low`.
    fn table_remove_low(&mut self, id: LockId) {
        let (lock, _) = self.unqueue(id);
        if !lock.is_wait()
            && let Some(noted) = self.trx(lock.trx_id).trx.table_locks()
        {
            noted.remove(lock.table_id(), lock.mode());
        }
        self.remove_from_trx_list(lock.trx_id, id);
    }

    /// `lock_table_has`.
    fn table_has(&self, trx_id: TrxId, table_id: u64, mode: LockMode) -> bool {
        self.table_locks(table_id).iter().rev().any(|id| {
            let lock = self.lock(*id);
            let found =
                lock.trx_id == trx_id && lock.mode().stronger_or_eq(mode);
            debug_assert!(!found || !lock.is_wait());
            found
        })
    }

    /// `lock_table_other_has_incompatible`.
    fn table_other_has_incompatible(
        &self,
        trx_id: TrxId,
        wait: bool,
        table_id: u64,
        mode: LockMode,
    ) -> Option<LockId> {
        self.table_locks(table_id).iter().rev().copied().find(|id| {
            let lock = self.lock(*id);
            lock.trx_id != trx_id
                && !lock.mode().compatible(mode)
                && (wait || !lock.is_wait())
        })
    }

    /// `lock_table_has_to_wait_in_queue`.
    fn table_has_to_wait_in_queue(&self, wait_id: LockId) -> bool {
        let wait_lock = self.lock(wait_id);
        for id in self.table_locks(wait_lock.table_id()) {
            if *id == wait_id {
                break;
            }
            if has_to_wait(wait_lock, self.lock(*id)) {
                return true;
            }
        }
        false
    }

    /// `lock_table_dequeue`: removes the lock and grants the waiting
    /// requests behind it that are no longer blocked, in queue order.
    fn table_dequeue(&mut self, id: LockId) {
        let table_id = self.lock(id).table_id();
        self.table_remove_low(id);
        self.grant_waiters_on_table(table_id);
    }

    fn grant_waiters_on_table(&mut self, table_id: u64) {
        if self.n_table_waits == 0 {
            return;
        }
        for id in self.waiters(self.table_locks(table_id)) {
            if !self.table_has_to_wait_in_queue(id) {
                self.grant(id);
            }
        }
    }

    /// `lock_table_enqueue_waiting`.
    fn table_enqueue_waiting(
        &mut self,
        type_mode: TypeMode,
        table_id: u64,
        trx_id: TrxId,
    ) -> Result<Req, DbErr> {
        let id = self.table_create(table_id, type_mode | LOCK_WAIT, trx_id);
        if self.deadlock_occurs(id, trx_id) {
            self.reset_lock_and_trx_wait(id);
            self.table_remove_low(id);
            return Err(DbErr::Deadlock);
        }
        self.finish_enqueue(trx_id)
    }

    /// `lock_table`.
    fn lock_table(
        &mut self,
        trx_id: TrxId,
        table_id: u64,
        mode: LockMode,
    ) -> Result<Req, DbErr> {
        if self.table_has(trx_id, table_id, mode) {
            return Ok(Req::Granted);
        }
        if self
            .table_other_has_incompatible(trx_id, true, table_id, mode)
            .is_some()
        {
            return self.table_enqueue_waiting(mode.bits(), table_id, trx_id);
        }
        self.table_create(table_id, mode.bits(), trx_id);
        Ok(Req::Granted)
    }

    // ---------------------------------------------------------------
    // Deadlock detection.
    // ---------------------------------------------------------------

    /// `trx_weight_cmp`.
    fn trx_weight_cmp(&self, a: TrxId, b: TrxId) -> CmpOrdering {
        let (a, b) = (self.trx(a), self.trx(b));
        let (a_nt, b_nt) =
            (a.trx.edits_nontrans_tables(), b.trx.edits_nontrans_tables());
        if a_nt && !b_nt {
            return CmpOrdering::Greater;
        }
        if !a_nt && b_nt {
            return CmpOrdering::Less;
        }
        let weight = |e: &TrxEntry| e.trx.undo_no() + e.locks.len() as u64;
        weight(a).cmp(&weight(b))
    }

    /// `lock_deadlock_occurs`: true if adding `lock` to the waits-for
    /// graph closes a cycle (or the search is too deep) and `trx_id` is
    /// the victim. Other victims are rolled off the graph on the way.
    fn deadlock_occurs(&mut self, lock: LockId, trx_id: TrxId) -> bool {
        #[cfg(any(test, feature = "test-hooks"))]
        if is_planted(Plant::NoDeadlockCheck) {
            return false;
        }
        if !self.may_be_waited_for(trx_id, lock) {
            return false;
        }
        let mut cost = 0usize;
        loop {
            for entry in self.trxs.values_mut() {
                entry.deadlock_mark = false;
            }

            match self.deadlock_recursive(trx_id, trx_id, lock, &mut cost, 0) {
                DeadlockResult::VictimIsOther => {
                    // Another victim was removed from the graph. If our
                    // request got granted on the way, we are done.
                    if self.trx(trx_id).wait_lock != Some(lock) {
                        return false;
                    }
                }
                DeadlockResult::ExceedMaxDepth => {
                    debug!(
                        trx = %trx_id,
                        lock = %lock,
                        "too deep or long search in the lock table \
                         waits-for graph, rolling back the requester"
                    );
                    return true;
                }
                DeadlockResult::VictimIsStart => {
                    debug!(trx = %trx_id, "deadlock: rolling back (2)");
                    return true;
                }
                DeadlockResult::NoDeadlock => return false,
            }
        }
    }

    /// Whether somebody may wait for a lock that `trx_id` has beside its new
    /// request `lock`. If nobody does, the request closes no circle, and there
    /// is nothing to search for. Nobody waits for the request itself, because
    /// it is the last one in its queue.
    ///
    /// This doesn't look into the queues, so it can say yes although nobody
    /// waits. Most transactions that change a single row have only an intention
    /// lock on its table. If the row is popular, the search would visit all who
    /// wait for it, while nobody can use the lock table.
    ///
    /// An implicit lock needs no care: whoever wants to wait for one first
    /// puts it into the queue (`convert_impl_to_expl`).
    ///
    /// 1.0.6 always searches, and rolls back the requester if that takes too
    /// long. Without a search, that doesn't happen.
    fn may_be_waited_for(&self, trx_id: TrxId, lock: LockId) -> bool {
        let is_table = !self.lock(lock).is_rec();
        let others_wait = self.n_table_waits > is_table as usize;
        #[cfg(all(test, innodb_shuttle))]
        let others_wait = others_wait
            && !bug_is_planted(shuttle_tests::TABLE_WAIT_OVERLOOKED);
        let mut others =
            self.trx(trx_id).locks.iter().filter(|id| **id != lock);
        let has_rec = others.any(|id| self.lock(*id).is_rec());
        #[cfg(all(test, innodb_shuttle))]
        let has_rec =
            has_rec && !bug_is_planted(shuttle_tests::ROW_LOCK_OVERLOOKED);
        others_wait || has_rec
    }

    /// `lock_deadlock_recursive`.
    fn deadlock_recursive(
        &mut self,
        start: TrxId,
        trx_id: TrxId,
        wait_id: LockId,
        cost: &mut usize,
        depth: usize,
    ) -> DeadlockResult {
        if self.trx(trx_id).deadlock_mark {
            // The subtree from this trx was already searched.
            return DeadlockResult::NoDeadlock;
        }

        *cost += 1;
        trace!(start = %start, trx = %trx_id, depth, "deadlock search");

        // The locks ahead of wait_lock in its queue, in the order the
        // reference visits them.
        let wait_lock = self.lock(wait_id);
        let ahead: Vec<LockId> = if wait_lock.is_rec() {
            let heap_no =
                wait_lock.find_set_bit().expect("waiting rec lock has a bit");
            self.page_locks(wait_lock.page_id())
                .iter()
                .copied()
                .take_while(|id| *id != wait_id)
                .filter(|id| self.lock(*id).nth_bit(heap_no))
                .collect()
        } else {
            self.table_locks(wait_lock.table_id())
                .iter()
                .copied()
                .take_while(|id| *id != wait_id)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        };

        for id in ahead {
            let wait_lock = self.lock(wait_id);
            let lock = self.lock(id);
            if !has_to_wait(wait_lock, lock) {
                continue;
            }

            let too_far = depth > LOCK_MAX_DEPTH_IN_DEADLOCK_CHECK
                || *cost > LOCK_MAX_N_STEPS_IN_DEADLOCK_CHECK;
            let lock_trx = lock.trx_id;
            let wait_trx = wait_lock.trx_id;

            if lock_trx == start {
                // Back at the starting point: a deadlock.
                debug!(
                    waiting_trx = %wait_trx,
                    waiting_lock = %wait_id,
                    holding_trx = %lock_trx,
                    holding_lock = %id,
                    "deadlock detected"
                );
                if self.trx_weight_cmp(wait_trx, start) != CmpOrdering::Less {
                    return DeadlockResult::VictimIsStart;
                }
                // Roll back the lighter transaction of wait_lock instead.
                debug!(trx = %wait_trx, "deadlock: rolling back (1)");
                self.trx_mut(wait_trx).victim = true;
                self.cancel_waiting_and_release(wait_id);
                return DeadlockResult::VictimIsOther;
            }

            if too_far {
                return DeadlockResult::ExceedMaxDepth;
            }

            let entry = self.trx(lock_trx);
            if entry.lock_wait
                && let Some(next_wait) = entry.wait_lock
            {
                let ret = self.deadlock_recursive(
                    start,
                    lock_trx,
                    next_wait,
                    cost,
                    depth + 1,
                );
                if ret != DeadlockResult::NoDeadlock {
                    return ret;
                }
            }
        }

        self.trx_mut(trx_id).deadlock_mark = true;
        DeadlockResult::NoDeadlock
    }

    // ---------------------------------------------------------------
    // Release.
    // ---------------------------------------------------------------

    /// `lock_release_off_kernel`: releases all locks of the transaction,
    /// newest first, granting waiters as their blockers go away. The caller
    /// drops `gone` when it has no mutex any more.
    fn release(&mut self, trx_id: TrxId, gone: &mut Gone) {
        // First, so the transaction is looked up only once.
        let Some(entry) = self.trxs.remove(&trx_id) else { return };
        if let Some(noted) = entry.trx.table_locks() {
            noted.clear();
        }
        // A request that still waits goes first (a usage error, too): nobody
        // can grant it any more. It needn't be the newest lock, because a
        // transaction that waits can inherit others.
        let waits = |id: &&LockId| entry.wait_lock == Some(**id);
        let granted = entry.locks.iter().rev().filter(|id| !waits(id));
        for (i, id) in entry.wait_lock.iter().chain(granted).enumerate() {
            let (lock, queue) = self.unqueue(*id);
            if lock.is_rec() {
                // Who waits is in the queue.
                if queue.is_none() {
                    self.grant_waiters_on_page(lock.page_id());
                }
            } else {
                self.n_table_waits -= lock.is_wait() as usize;
                self.grant_waiters_on_table(lock.table_id());
            }
            if let Some(place) = gone.locks.get_mut(i) {
                *place = Some((lock, queue));
            }
        }
        // Wake a waiter that is still parked (a usage error, but do not
        // leave it hanging).
        if let Some(notify) = &entry.notify {
            notify.notify_one();
        }
        gone.trx = Some(entry);
    }

    /// `lock_remove_all_on_table_for_trx`. For a dropped table
    /// (`remove_also_table_sx_locks`) every lock goes, as in 1.0.6, and
    /// none may be waiting.
    ///
    /// For a truncated table only the record locks go: they name pages
    /// of the old trees, which are freed. Unlike 1.0.6:
    /// - a waiting record lock is left to its blocker (1.0.6 asserts;
    ///   the transactions using the table run concurrently with the
    ///   truncate here, so one can be waiting);
    /// - granted ones are dequeued, so their waiters are granted rather
    ///   than left to time out;
    /// - the table-level intention locks stay. 1.0.6 removes them too,
    ///   but a transaction that keeps using the table relies on its
    ///   `IX`/`IS` lock (the insert check asserts it), and no truncate
    ///   waits on them.
    fn remove_all_on_table_for_trx(
        &mut self,
        table_id: u64,
        trx_id: TrxId,
        remove_also_table_sx_locks: bool,
    ) {
        for id in self.trx(trx_id).locks.clone().into_iter().rev() {
            let Some(lock) = self.locks.get(&id) else {
                continue;
            };
            if lock.table_id() != table_id {
                continue;
            }
            if remove_also_table_sx_locks {
                assert!(
                    !lock.is_wait(),
                    "removing a waiting lock of a dropped table"
                );
                if lock.is_rec() {
                    self.rec_discard(id);
                } else {
                    self.table_remove_low(id);
                }
            } else if lock.is_rec() && !lock.is_wait() {
                self.rec_dequeue_from_page(id);
            }
        }
    }

    // ---------------------------------------------------------------
    // Validation.
    // ---------------------------------------------------------------

    /// Checks the invariants of the lock tables (`lock_validate`,
    /// `lock_rec_queue_validate`, `lock_table_queue_validate`).
    fn validate(&self, check_waiters_blocked: bool) -> Result<(), String> {
        let mut seen = 0usize;
        let waits = |l: &&Lock| !l.is_rec() && l.is_wait();
        if self.locks.values().filter(waits).count() != self.n_table_waits {
            return Err("wrong number of waits for tables".into());
        }
        for (page_id, queue) in &self.rec_hash {
            if queue.is_empty() {
                return Err(format!("empty queue for {page_id:?}"));
            }
            for id in queue {
                seen += 1;
                let lock = self.locks.get(id).ok_or("dangling rec lock")?;
                if !lock.is_rec() || lock.page_id() != *page_id {
                    return Err(format!("lock {id} in wrong queue"));
                }
                if lock.is_wait() {
                    if lock.n_bits() == 0 || lock.find_set_bit().is_none() {
                        return Err(format!("waiting lock {id} has no bit"));
                    }
                    if lock.bits_ones() != 1 {
                        return Err(format!("waiting lock {id} has >1 bit"));
                    }
                    if check_waiters_blocked
                        && !self.rec_has_to_wait_in_queue(*id)
                    {
                        return Err(format!("waiting lock {id} not blocked"));
                    }
                }
            }
            // No two granted, conflicting non-gap locks on a record.
            for (i, a) in queue.iter().enumerate() {
                let a = self.lock(*a);
                if a.is_wait() || a.is_gap() {
                    continue;
                }
                for b in &queue[i + 1..] {
                    let b = self.lock(*b);
                    if b.is_wait()
                        || b.is_gap()
                        || a.trx_id == b.trx_id
                        || a.mode().compatible(b.mode())
                    {
                        continue;
                    }
                    if let LockKind::Rec { bits: ab, .. } = &a.kind
                        && let LockKind::Rec { bits: bb, .. } = &b.kind
                        && let Some(h) = ab.ones().find(|h| {
                            *h != PAGE_HEAP_NO_SUPREMUM && bb.contains(*h)
                        })
                    {
                        return Err(format!(
                            "granted locks {} and {} conflict on heap {h}",
                            a.id, b.id
                        ));
                    }
                }
            }
        }
        let empty = self.tables.values().filter(|q| q.is_empty()).count();
        if empty != self.n_idle_tables || empty > KEPT_TABLES {
            let n = self.n_idle_tables;
            return Err(format!("{empty} tables without a lock, not {n}"));
        }
        for (table_id, queue) in &self.tables {
            for (i, id) in queue.iter().enumerate() {
                seen += 1;
                let lock = self.locks.get(id).ok_or("dangling table lock")?;
                if lock.is_rec() || lock.table_id() != *table_id {
                    return Err(format!("lock {id} in wrong table queue"));
                }
                if lock.is_wait() {
                    if check_waiters_blocked
                        && !self.table_has_to_wait_in_queue(*id)
                    {
                        return Err(format!("waiting lock {id} not blocked"));
                    }
                    continue;
                }
                for other in &queue[i + 1..] {
                    let other = self.lock(*other);
                    if !other.is_wait()
                        && other.trx_id != lock.trx_id
                        && !other.mode().compatible(lock.mode())
                    {
                        return Err(format!(
                            "granted table locks {} and {} conflict",
                            lock.id, other.id
                        ));
                    }
                }
            }
        }
        if seen != self.locks.len() {
            return Err(format!(
                "{} locks, {seen} in queues",
                self.locks.len()
            ));
        }
        let mut in_lists = 0usize;
        for (trx_id, entry) in &self.trxs {
            for id in &entry.locks {
                in_lists += 1;
                let lock = self.locks.get(id).ok_or("dangling trx lock")?;
                if lock.trx_id != *trx_id {
                    return Err(format!("lock {id} in wrong trx list"));
                }
            }
            if let Some(noted) = entry.trx.table_locks() {
                noted.check(|table, mode| {
                    entry.locks.iter().map(|id| self.lock(*id)).any(|l| {
                        !l.is_rec()
                            && !l.is_wait()
                            && (l.table_id(), l.mode()) == (table, mode)
                    })
                })?;
            }
            let waiting: Vec<_> = entry
                .locks
                .iter()
                .filter(|id| self.lock(**id).is_wait())
                .collect();
            match (entry.wait_lock, waiting.as_slice()) {
                (None, []) => {}
                (Some(w), [l]) if w == **l => {}
                _ => {
                    return Err(format!(
                        "trx {trx_id}: wait_lock {:?} vs waiting {waiting:?}",
                        entry.wait_lock
                    ));
                }
            }
            if entry.wait_lock.is_none() && entry.lock_wait {
                return Err(format!("trx {trx_id} suspended without a lock"));
            }
        }
        if in_lists != self.locks.len() {
            return Err(format!(
                "{} locks, {in_lists} in trx lists",
                self.locks.len()
            ));
        }
        Ok(())
    }
}

impl Lock {
    fn bits_ones(&self) -> usize {
        match &self.kind {
            LockKind::Rec { bits, .. } => bits.count_ones(..),
            LockKind::Table { .. } => 0,
        }
    }
}

// -------------------------------------------------------------------
// Public handle.
// -------------------------------------------------------------------

/// The waits for record locks, for the status variables. They aren't
/// Shuttle's atomics, because nothing depends on them. 1.0.6 doesn't count
/// waits for table locks either.
#[derive(Debug, Default)]
pub(crate) struct RowWaits {
    /// `srv_n_lock_wait_count`.
    pub(crate) count: std::sync::atomic::AtomicU64,
    /// `srv_n_lock_wait_current_count`.
    pub(crate) waiting: std::sync::atomic::AtomicU64,
    /// `srv_n_lock_wait_time` in microseconds, without the waits that go on.
    pub(crate) total_us: std::sync::atomic::AtomicU64,
    /// `srv_n_lock_max_wait_time` in microseconds.
    pub(crate) max_us: std::sync::atomic::AtomicU64,
}

/// A wait for a record lock, counted until it is dropped.
struct RowWait<'a> {
    stats: &'a RowWaits,
    start: Instant,
}

impl<'a> RowWait<'a> {
    fn new(stats: &'a RowWaits) -> Self {
        stats.count.fetch_add(1, Ordering::Relaxed);
        stats.waiting.fetch_add(1, Ordering::Relaxed);
        Self { stats, start: Instant::now() }
    }
}

impl Drop for RowWait<'_> {
    fn drop(&mut self) {
        let us = (Instant::now() - self.start).as_micros() as u64;
        self.stats.waiting.fetch_sub(1, Ordering::Relaxed);
        self.stats.total_us.fetch_add(us, Ordering::Relaxed);
        self.stats.max_us.fetch_max(us, Ordering::Relaxed);
    }
}

struct Shared {
    state: SpinMutex<LockState>,
    row_waits: RowWaits,
    /// `lock_wait_timeout` in milliseconds; `NO_TIMEOUT` = forever.
    timeout_ms: AtomicU64,
}

impl Shared {
    /// The outcome of a finished wait, or `None` while still suspended.
    fn wait_outcome(
        &self,
        trx_id: TrxId,
        seq: u64,
    ) -> Option<Result<(), DbErr>> {
        let mut st = self.state.lock();
        let Some(entry) = st.trxs.get_mut(&trx_id) else {
            return Some(Ok(()));
        };
        if entry.wait_seq != seq {
            return Some(Ok(()));
        }
        if entry.lock_wait {
            return None;
        }
        if std::mem::take(&mut entry.victim) {
            Some(Err(DbErr::Deadlock))
        } else {
            Some(Ok(()))
        }
    }

    /// Ends a wait that timed out (`srv_lock_timeout_thread`).
    fn time_out(&self, trx_id: TrxId, seq: u64) -> Result<(), DbErr> {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::TWO_STEPS) {
            return shuttle_tests::time_out_in_two_steps(self, trx_id, seq);
        }
        let mut st = self.state.lock();
        let Some(entry) = st.trxs.get_mut(&trx_id) else {
            return Ok(());
        };
        if entry.wait_seq != seq {
            return Ok(());
        }
        if !entry.lock_wait {
            // Granted or chosen as victim just before the timeout fired.
            return if std::mem::take(&mut entry.victim) {
                Err(DbErr::Deadlock)
            } else {
                Ok(())
            };
        }
        debug!(trx = %trx_id, "lock wait timeout");
        match entry.wait_lock {
            Some(id) => st.cancel_waiting_and_release(id),
            None => st.end_lock_wait(trx_id),
        }
        Err(DbErr::LockWaitTimeout)
    }

    /// Removes a pending wait request of the transaction, if any.
    fn cancel_wait(&self, trx_id: TrxId, seq: Option<u64>) {
        let mut st = self.state.lock();
        let Some(entry) = st.trxs.get_mut(&trx_id) else {
            return;
        };
        if seq.is_some_and(|seq| seq != entry.wait_seq) {
            return;
        }
        entry.victim = false;
        if !entry.lock_wait {
            return;
        }
        match entry.wait_lock {
            Some(id) => st.cancel_waiting_and_release(id),
            None => st.end_lock_wait(trx_id),
        }
    }

    fn timeout(&self) -> Option<Duration> {
        match self.timeout_ms.load(Ordering::Relaxed) {
            NO_TIMEOUT => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }
}

/// A flag of the record locks for reads, beside the `BTR_NO_*` flags: if the
/// lock isn't free, the result is [`DbErr::LockWait`], and there is no request
/// that waits.
pub(crate) const LOCK_ONLY_NOW_FLAG: usize = 1 << 16;

/// A pending lock wait (`DB_LOCK_WAIT`). Await [`LockWait::wait`] after
/// releasing page latches. Dropping it without waiting to the end removes
/// the waiting request.
#[must_use = "dropping a LockWait cancels the lock request"]
pub struct LockWait {
    shared: Arc<Shared>,
    trx_id: TrxId,
    seq: u64,
    done: bool,
}

impl fmt::Debug for LockWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LockWait").field("trx_id", &self.trx_id).finish()
    }
}

impl LockWait {
    /// The waiting transaction.
    pub fn trx_id(&self) -> TrxId {
        self.trx_id
    }

    /// Suspends until the lock wait ends (`srv_suspend_user_thread`).
    ///
    /// Returns `Ok(())` when the wait ended normally (retry the
    /// operation), `Err(DbErr::Deadlock)` if this transaction was chosen
    /// as a deadlock victim, `Err(DbErr::LockWaitTimeout)` after
    /// `lock_wait_timeout`. In both error cases the request has been
    /// removed from the queue; the transaction should roll back.
    pub async fn wait(mut self) -> Result<(), DbErr> {
        let shared = self.shared.clone();
        let trx_id = self.trx_id;
        let deadline = shared.timeout().map(|d| Instant::now() + d);
        let mut row_wait = None;
        let (notify, for_row) = {
            let mut st = shared.state.lock();
            let wait_lock = st.trxs.get(&trx_id).and_then(|e| e.wait_lock);
            let for_row = wait_lock.is_some_and(|id| {
                matches!(st.lock(id).kind, LockKind::Rec { .. })
            });
            let Some(entry) = st.trxs.get_mut(&trx_id) else {
                self.done = true;
                return Ok(());
            };
            let Some(notify) = entry.notify.clone() else {
                // Another one with the same id, which has never waited.
                self.done = true;
                return Ok(());
            };
            #[cfg(any(test, feature = "test-hooks"))]
            {
                entry.suspended = true;
                if let Some(f) = &st.on_suspend {
                    f();
                }
            }
            (notify, for_row)
        };

        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(outcome) = shared.wait_outcome(trx_id, self.seq) {
                self.done = true;
                return outcome;
            }
            if for_row && row_wait.is_none() {
                row_wait = Some(RowWait::new(&shared.row_waits));
            }

            match deadline {
                None => notified.await,
                Some(deadline) => {
                    if timeout_at(deadline, notified).await.is_err() {
                        self.done = true;
                        return shared.time_out(trx_id, self.seq);
                    }
                }
            }
        }
    }
}

impl Drop for LockWait {
    fn drop(&mut self) {
        if !self.done {
            self.shared.cancel_wait(self.trx_id, Some(self.seq));
        }
    }
}

/// Result of a lock request.
#[must_use]
#[derive(Debug)]
pub enum LockStatus {
    /// The lock is granted (`DB_SUCCESS`).
    Granted,
    /// The request waits (`DB_LOCK_WAIT`).
    Waiting(LockWait),
}

impl LockStatus {
    /// True for [`LockStatus::Granted`].
    pub fn is_granted(&self) -> bool {
        matches!(self, LockStatus::Granted)
    }

    /// Waits if needed; `Ok(())` once the wait (if any) ended normally.
    #[cfg(test)]
    pub async fn wait(self) -> Result<(), DbErr> {
        match self {
            LockStatus::Granted => Ok(()),
            LockStatus::Waiting(w) => w.wait().await,
        }
    }
}

/// Result of [`LockSys::rec_insert_check_and_lock`].
#[must_use]
#[derive(Debug)]
pub struct InsertCheck {
    /// Granted or waiting.
    pub status: LockStatus,
    /// The inserted record may have to inherit gap locks from its
    /// successor (`*inherit` in the reference).
    pub inherit: bool,
}

/// The lock system (`lock_sys`). Clone to share.
#[derive(Clone)]
pub struct LockSys {
    shared: Arc<Shared>,
}

impl Default for LockSys {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for LockSys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let st = self.shared.state.lock();
        f.debug_struct("LockSys")
            .field("locks", &st.locks.len())
            .field("trxs", &st.trxs.len())
            .finish()
    }
}

impl LockSys {
    /// A lock system with the default `lock_wait_timeout` (60 s).
    pub fn new() -> Self {
        let sys = LockSys {
            shared: Arc::new(Shared {
                state: SpinMutex::new(LockState::default()),
                row_waits: RowWaits::default(),
                timeout_ms: AtomicU64::new(NO_TIMEOUT),
            }),
        };
        sys.set_lock_wait_timeout_secs(DEFAULT_LOCK_WAIT_TIMEOUT_SECS);
        sys
    }

    /// A lock system with the given lock wait timeout (`None` = never).
    pub fn with_lock_wait_timeout(timeout: Option<Duration>) -> Self {
        let sys = Self::new();
        sys.set_lock_wait_timeout(timeout);
        sys
    }

    /// Sets `lock_wait_timeout` (`None` = wait forever). Applies to
    /// waits that start afterwards.
    pub fn set_lock_wait_timeout(&self, timeout: Option<Duration>) {
        let ms = timeout.map_or(NO_TIMEOUT, |d| {
            u64::try_from(d.as_millis()).unwrap_or(NO_TIMEOUT - 1)
        });
        self.shared.timeout_ms.store(ms, Ordering::Relaxed);
    }

    /// Sets `lock_wait_timeout` in seconds, as the `ib_cfg` variable;
    /// values of 100 000 000 or more mean "wait forever".
    pub fn set_lock_wait_timeout_secs(&self, secs: u64) {
        if secs >= LOCK_WAIT_TIMEOUT_INFINITE_SECS {
            self.set_lock_wait_timeout(None);
        } else {
            self.set_lock_wait_timeout(Some(Duration::from_secs(secs)));
        }
    }

    /// Lets go of the transactions, but not of their locks, when the engine is
    /// dropped. A transaction has a handle of the transaction system, and that
    /// one has the lock system. So one whose rollback never ran, because its
    /// runtime has ended, would keep the engine and the lock on its first file
    /// for ever.
    pub(crate) fn forget_trxs(&self) {
        let forget = |(id, e): (&TrxId, &mut TrxEntry)| {
            if let Some(noted) = e.trx.table_locks() {
                noted.clear();
            }
            std::mem::replace(&mut e.trx, Arc::new(TrxById(id.0)))
        };
        // Dropped only when the mutex is free again: a transaction can be the
        // last one that has the transaction system.
        let trxs: Vec<TrxHandle> =
            self.shared.state.lock().trxs.iter_mut().map(forget).collect();
        drop(trxs);
    }

    /// The waits for record locks.
    pub(crate) fn row_waits(&self) -> &RowWaits {
        &self.shared.row_waits
    }

    /// The current lock wait timeout.
    pub fn lock_wait_timeout(&self) -> Option<Duration> {
        self.shared.timeout()
    }

    fn status(&self, trx_id: TrxId, req: Req) -> LockStatus {
        match req {
            Req::Granted => LockStatus::Granted,
            Req::Wait(seq) => LockStatus::Waiting(LockWait {
                shared: self.shared.clone(),
                trx_id,
                seq,
                done: false,
            }),
        }
    }

    // ---------------------------------------------------------------
    // Table locks.
    // ---------------------------------------------------------------

    /// `lock_table`: locks the table in `mode`. With
    /// `BTR_NO_LOCKING_FLAG` in `flags` does nothing.
    // ref: lock/lock0lock.c lock_table
    pub fn lock_table(
        &self,
        flags: usize,
        trx: &TrxHandle,
        table_id: u64,
        mode: LockMode,
    ) -> Result<LockStatus, DbErr> {
        if flags & BTR_NO_LOCKING_FLAG != 0 {
            return Ok(LockStatus::Granted);
        }
        if self.knows_table_lock(trx, table_id, mode) {
            return Ok(LockStatus::Granted);
        }
        let mut st = self.shared.state.lock();
        let trx_id = st.admit(trx)?;
        let req = st.lock_table(trx_id, table_id, mode)?;
        drop(st);
        Ok(self.status(trx_id, req))
    }

    /// Whether the transaction knows, without the mutex, that it has a lock on
    /// the table that is at least as strong as `mode`.
    fn knows_table_lock(
        &self,
        trx: &TrxHandle,
        table_id: u64,
        mode: LockMode,
    ) -> bool {
        let knows = || {
            let noted = trx.table_locks();
            noted.is_some_and(|noted| noted.has(table_id, mode))
        };
        // A transaction that has ended gets an error from `admit`.
        let r = !trx.has_ended() && knows();
        // Somebody can drop the table meanwhile, so it looks once more.
        #[cfg(all(test, not(innodb_shuttle)))]
        if r {
            let st = self.shared.state.lock();
            assert!(
                !knows() || st.table_has(trx.id(), table_id, mode),
                "trx {} has no {mode} lock on table {table_id}",
                trx.id()
            );
        }
        r
    }

    /// [`LockSys::lock_table`], waiting as long as needed.
    pub async fn lock_table_wait(
        &self,
        trx: &TrxHandle,
        table_id: u64,
        mode: LockMode,
    ) -> Result<(), DbErr> {
        loop {
            match self.lock_table(0, trx, table_id, mode)? {
                LockStatus::Granted => return Ok(()),
                LockStatus::Waiting(w) => w.wait().await?,
            }
        }
    }

    /// `lock_table_has`: does the trx hold a granted table lock at least
    /// as strong as `mode`?
    pub fn table_has(
        &self,
        trx_id: TrxId,
        table_id: u64,
        mode: LockMode,
    ) -> bool {
        let st = self.shared.state.lock();
        st.trxs.contains_key(&trx_id) && st.table_has(trx_id, table_id, mode)
    }

    /// [`Self::lock_table`], if the lock is granted at once.
    /// Otherwise there is no new request.
    pub(crate) fn try_lock_table(
        &self,
        trx: &TrxHandle,
        table_id: u64,
        mode: LockMode,
    ) -> bool {
        if self.knows_table_lock(trx, table_id, mode) {
            return true;
        }
        let mut st = self.shared.state.lock();
        let Ok(trx_id) = st.admit(trx) else { return false };
        let other =
            st.table_other_has_incompatible(trx_id, true, table_id, mode);
        other.is_none() && st.lock_table(trx_id, table_id, mode).is_ok()
    }

    /// Whether [`Self::rec_insert_check_and_lock`] would grant the insert at
    /// once and leave no lock behind, for a transaction that has the IX lock
    /// on the table. This only looks. The answer holds as long as the caller
    /// has the page latched exclusively.
    pub(crate) fn may_insert(
        &self,
        trx_id: TrxId,
        table_id: u64,
        page_id: PageId,
        next_heap_no: usize,
    ) -> bool {
        let st = self.shared.state.lock();
        let is_locked = |id: &LockId| st.lock(*id).nth_bit(next_heap_no);
        !st.page_locks(page_id).iter().any(is_locked)
            && st.trxs.contains_key(&trx_id)
            && st.table_has(trx_id, table_id, LockMode::IX)
    }

    /// Whether [`Self::clust_rec_modify_check_and_lock`] would let the
    /// transaction change the record at once. `false` also if it lacks the IX
    /// lock on the table. The caller knows that no other transaction has an
    /// implicit lock on the record. This only looks. The answer holds as long
    /// as the caller has the page latched exclusively.
    pub(crate) fn may_modify(
        &self,
        trx: &TrxHandle,
        table_id: u64,
        page_id: PageId,
        heap_no: usize,
    ) -> bool {
        let (trx_id, ix) = (trx.id(), LockMode::IX);
        let bits = LockMode::X.bits() | LOCK_REC_NOT_GAP;
        let knows = self.knows_table_lock(trx, table_id, ix);
        let st = self.shared.state.lock();
        (knows || st.table_has(trx_id, table_id, ix))
            && (st.rec_has_expl(bits, page_id, heap_no, trx_id).is_some()
                || st
                    .rec_other_has_conflicting(bits, page_id, heap_no, trx_id)
                    .is_none())
    }

    /// Gives the S and X locks that `from` has on table `table_id` to `to`,
    /// which can keep them when `from` commits. They stay where they are in
    /// the queue, so nobody who waits gets in between.
    pub fn hand_over_table_locks(
        &self,
        from: TrxId,
        to: &TrxHandle,
        table_id: u64,
    ) {
        let mut st = self.shared.state.lock();
        let to = st.ensure_trx(to);
        for id in st.table_locks(table_id).to_vec() {
            let l = st.locks.get_mut(&id).expect("lock in queue");
            if l.trx_id == from
                && !l.is_wait()
                && matches!(l.mode(), LockMode::S | LockMode::X)
            {
                l.trx_id = to;
                let mode = l.mode();
                st.trx_mut(from).locks.retain(|i| *i != id);
                st.trx_mut(to).locks.push(id);
                if let Some(noted) = st.trx(from).trx.table_locks() {
                    noted.remove(table_id, mode);
                }
                st.remember_table_lock(id);
            }
        }
    }

    /// `lock_is_table_exclusive`: the table is locked only by `trx_id`,
    /// with IX and possibly AUTO_INC.
    pub fn is_table_exclusive(&self, table_id: u64, trx_id: TrxId) -> bool {
        let st = self.shared.state.lock();
        let mut ok = false;
        for id in st.table_locks(table_id) {
            let lock = st.lock(*id);
            if lock.trx_id != trx_id {
                return false;
            }
            match lock.mode() {
                LockMode::IX => ok = true,
                LockMode::AutoInc => {}
                _ => return false,
            }
        }
        ok
    }

    /// `lock_remove_all_on_table`: removes the locks of every
    /// transaction on a table being dropped or truncated. Table S and X
    /// locks are kept unless `remove_also_table_sx_locks`. With it, this does
    /// nothing and returns false while somebody waits for a lock on the table,
    /// where 1.0.6 fails an assertion.
    pub fn remove_all_on_table(
        &self,
        table_id: u64,
        remove_also_table_sx_locks: bool,
    ) -> bool {
        let mut st = self.shared.state.lock();
        // Who waits for a record lock has a table lock, too.
        let waits = |id: &LockId| {
            let locks = &st.trx(st.lock(*id).trx_id).locks;
            let mut locks = locks.iter().map(|l| st.lock(*l));
            locks.any(|l| l.table_id() == table_id && l.is_wait())
        };
        #[cfg(all(test, innodb_shuttle))]
        let waits = |id: &LockId| {
            use crate::api::api0shuttle_tests::WAIT_OVERLOOKED;
            !crate::tests::test0shuttle::bug_is_planted(WAIT_OVERLOOKED)
                && waits(id)
        };
        if remove_also_table_sx_locks
            && st.table_locks(table_id).iter().any(waits)
        {
            return false;
        }
        let mut done = std::collections::HashSet::new();
        for id in st.table_locks(table_id).to_vec() {
            let Some(lock) = st.locks.get(&id) else {
                continue;
            };
            let trx_id = lock.trx_id;
            if done.insert(trx_id) {
                st.remove_all_on_table_for_trx(
                    table_id,
                    trx_id,
                    remove_also_table_sx_locks,
                );
            }
        }
        true
    }

    // ---------------------------------------------------------------
    // Record locks.
    // ---------------------------------------------------------------

    /// `lock_rec_lock`: locks the record (`heap_no` on `page`) in `mode`
    /// (`LOCK_S` or `LOCK_X`, possibly ORed with `LOCK_GAP` or
    /// `LOCK_REC_NOT_GAP`). With `impl_` no lock struct is created when
    /// no wait is needed (the caller relies on an implicit lock).
    /// Does not look at implicit locks.
    pub fn rec_lock(
        &self,
        impl_: bool,
        mode: TypeMode,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        trx: &TrxHandle,
    ) -> Result<LockStatus, DbErr> {
        let mut st = self.shared.state.lock();
        let trx_id = st.admit(trx)?;
        let req = st.rec_lock(impl_, mode, page, heap_no, index, trx_id)?;
        drop(st);
        Ok(self.status(trx_id, req))
    }

    /// [`LockSys::rec_lock`] (non-implicit), waiting and retrying as long
    /// as needed.
    #[cfg(test)]
    pub async fn rec_lock_wait(
        &self,
        mode: TypeMode,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        trx: &TrxHandle,
    ) -> Result<(), DbErr> {
        loop {
            match self.rec_lock(false, mode, page, heap_no, index, trx)? {
                LockStatus::Granted => return Ok(()),
                LockStatus::Waiting(w) => w.wait().await?,
            }
        }
    }

    /// `lock_rec_convert_impl_to_expl`: if `impl_trx` (the active
    /// transaction whose id is in the record's `DB_TRX_ID`, as determined
    /// by the caller) has no explicit X lock on the record, sets one.
    pub fn rec_convert_impl_to_expl(
        &self,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        impl_trx: &TrxHandle,
    ) {
        let mut st = self.shared.state.lock();
        Self::convert_impl_to_expl(&mut st, page, heap_no, index, impl_trx);
    }

    fn convert_impl_to_expl(
        st: &mut LockState,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        impl_trx: &TrxHandle,
    ) {
        debug_assert!(heap_no >= 2, "implicit lock on a user record only");
        // lock_rec_convert_impl_to_expl checks trx_is_active under the
        // kernel mutex: the holder may have committed (and released its
        // locks) since the caller read the record.
        let active = impl_trx.is_active();
        #[cfg(all(test, innodb_shuttle))]
        let active = active || bug_is_planted(row_tests::LOCK_AFTER_COMMIT);
        if !active {
            return;
        }
        let impl_id = st.ensure_trx(impl_trx);
        if st
            .rec_has_expl(
                LockMode::X.bits() | LOCK_REC_NOT_GAP,
                page.page_id,
                heap_no,
                impl_id,
            )
            .is_none()
        {
            st.rec_add_to_queue(
                LOCK_REC | LockMode::X.bits() | LOCK_REC_NOT_GAP,
                page,
                heap_no,
                index,
                impl_id,
            );
        }
    }

    /// `lock_rec_insert_check_and_lock`: may `trx` insert a record right
    /// before the record `next_heap_no` (the successor of the insert
    /// position)? If another transaction holds or waits for a gap
    /// covering lock there, an insert intention request is enqueued.
    /// On a granted insert into a secondary index the caller updates
    /// `PAGE_MAX_TRX_ID`.
    pub fn rec_insert_check_and_lock(
        &self,
        flags: usize,
        trx: &TrxHandle,
        page: PageRef,
        next_heap_no: usize,
        index: LockIndex,
    ) -> Result<InsertCheck, DbErr> {
        if flags & BTR_NO_LOCKING_FLAG != 0 {
            return Ok(InsertCheck {
                status: LockStatus::Granted,
                inherit: false,
            });
        }
        let mut st = self.shared.state.lock();
        let trx_id = st.admit(trx)?;
        debug_assert!(
            st.table_has(trx_id, index.table_id, LockMode::IX)
                || st.table_has(trx_id, index.table_id, LockMode::S)
        );

        if st.rec_locks_on(page.page_id, next_heap_no).is_empty() {
            return Ok(InsertCheck {
                status: LockStatus::Granted,
                inherit: false,
            });
        }

        let mode = LockMode::X.bits() | LOCK_GAP | LOCK_INSERT_INTENTION;
        let req = if st
            .rec_other_has_conflicting(
                mode,
                page.page_id,
                next_heap_no,
                trx_id,
            )
            .is_some()
        {
            st.rec_enqueue_waiting(mode, page, next_heap_no, index, trx_id)?
        } else {
            Req::Granted
        };
        drop(st);
        Ok(InsertCheck { status: self.status(trx_id, req), inherit: true })
    }

    /// `lock_clust_rec_modify_check_and_lock`: X lock (REC_NOT_GAP) for
    /// an update or delete mark of a clustered index record.
    /// `impl_trx` is the active transaction with an implicit lock on the
    /// record, if any.
    pub fn clust_rec_modify_check_and_lock(
        &self,
        flags: usize,
        trx: &TrxHandle,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        impl_trx: Option<&TrxHandle>,
    ) -> Result<LockStatus, DbErr> {
        if flags & BTR_NO_LOCKING_FLAG != 0 {
            return Ok(LockStatus::Granted);
        }
        let mut st = self.shared.state.lock();
        let trx_id = st.admit(trx)?;
        debug_assert!(st.table_has(trx_id, index.table_id, LockMode::IX));
        if let Some(impl_trx) = impl_trx {
            Self::convert_impl_to_expl(
                &mut st, page, heap_no, index, impl_trx,
            );
        }
        let req = st.rec_lock(
            true,
            LockMode::X.bits() | LOCK_REC_NOT_GAP,
            page,
            heap_no,
            index,
            trx_id,
        )?;
        drop(st);
        Ok(self.status(trx_id, req))
    }

    /// `lock_sec_rec_modify_check_and_lock`: X lock (REC_NOT_GAP) for a
    /// delete (un)mark of a secondary index record. On a grant the
    /// caller updates `PAGE_MAX_TRX_ID`.
    pub fn sec_rec_modify_check_and_lock(
        &self,
        flags: usize,
        trx: &TrxHandle,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
    ) -> Result<LockStatus, DbErr> {
        if flags & BTR_NO_LOCKING_FLAG != 0 {
            return Ok(LockStatus::Granted);
        }
        let mut st = self.shared.state.lock();
        let trx_id = st.admit(trx)?;
        debug_assert!(st.table_has(trx_id, index.table_id, LockMode::IX));
        let req = st.rec_lock(
            true,
            LockMode::X.bits() | LOCK_REC_NOT_GAP,
            page,
            heap_no,
            index,
            trx_id,
        )?;
        drop(st);
        Ok(self.status(trx_id, req))
    }

    /// `lock_sec_rec_read_check_and_lock`: locks a secondary index
    /// record (or the supremum) for a locking read. `gap_mode` is
    /// `LOCK_ORDINARY`, `LOCK_GAP` or `LOCK_REC_NOT_GAP`. The caller
    /// passes `impl_trx` only when `PAGE_MAX_TRX_ID` allows an implicit
    /// lock and it found the owner.
    #[allow(clippy::too_many_arguments)]
    pub fn sec_rec_read_check_and_lock(
        &self,
        flags: usize,
        trx: &TrxHandle,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        mode: LockMode,
        gap_mode: TypeMode,
        impl_trx: Option<&TrxHandle>,
    ) -> Result<LockStatus, DbErr> {
        self.rec_read_check_and_lock(
            flags, trx, page, heap_no, index, mode, gap_mode, impl_trx,
        )
    }

    /// `lock_clust_rec_read_check_and_lock`: locks a clustered index
    /// record (or the supremum) for a locking read, converting an
    /// implicit lock of `impl_trx` first.
    #[allow(clippy::too_many_arguments)]
    pub fn clust_rec_read_check_and_lock(
        &self,
        flags: usize,
        trx: &TrxHandle,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        mode: LockMode,
        gap_mode: TypeMode,
        impl_trx: Option<&TrxHandle>,
    ) -> Result<LockStatus, DbErr> {
        self.rec_read_check_and_lock(
            flags, trx, page, heap_no, index, mode, gap_mode, impl_trx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn rec_read_check_and_lock(
        &self,
        flags: usize,
        trx: &TrxHandle,
        page: PageRef,
        heap_no: usize,
        index: LockIndex,
        mode: LockMode,
        gap_mode: TypeMode,
        impl_trx: Option<&TrxHandle>,
    ) -> Result<LockStatus, DbErr> {
        if flags & BTR_NO_LOCKING_FLAG != 0 {
            return Ok(LockStatus::Granted);
        }
        // Usually S or X; `ib_cursor_set_lock_mode` lets a client select
        // with IS or IX record locks too (1.0.6 checks this with a
        // debug-only assertion), which the lock module then handles as
        // any other mode.
        debug_assert!(matches!(gap_mode, 0 | LOCK_GAP | LOCK_REC_NOT_GAP));
        let mut st = self.shared.state.lock();
        let trx_id = st.admit(trx)?;
        debug_assert!(
            mode != LockMode::X
                || st.table_has(trx_id, index.table_id, LockMode::IX)
        );
        debug_assert!(
            mode != LockMode::S
                || st.table_has(trx_id, index.table_id, LockMode::IS)
        );
        if heap_no != PAGE_HEAP_NO_SUPREMUM
            && let Some(impl_trx) = impl_trx
        {
            Self::convert_impl_to_expl(
                &mut st, page, heap_no, index, impl_trx,
            );
        }
        let bits = mode.bits() | gap_mode;
        if flags & LOCK_ONLY_NOW_FLAG != 0
            && st
                .rec_other_has_conflicting(bits, page.page_id, heap_no, trx_id)
                .is_some()
        {
            return Err(DbErr::LockWait);
        }
        let req = st.rec_lock(false, bits, page, heap_no, index, trx_id)?;
        drop(st);
        Ok(self.status(trx_id, req))
    }

    /// `lock_rec_unlock`: releases a granted record lock bit of `mode`
    /// set by `trx_id` (the last such lock in the queue), granting
    /// waiters on the record. Returns false if no such lock exists.
    pub fn rec_unlock(
        &self,
        trx_id: TrxId,
        page_id: PageId,
        heap_no: usize,
        mode: LockMode,
    ) -> bool {
        let mut st = self.shared.state.lock();
        let release =
            st.rec_locks_on(page_id, heap_no).into_iter().rev().find(|id| {
                let lock = st.lock(*id);
                lock.trx_id == trx_id && lock.mode() == mode
            });
        let Some(release) = release else {
            warn!(
                trx = %trx_id,
                mode = %mode,
                "unlock row could not find a lock on the record"
            );
            return false;
        };
        assert!(!st.lock(release).is_wait());
        st.lock_mut(release).reset_nth_bit(heap_no);

        for id in st.rec_locks_on(page_id, heap_no) {
            if st.lock(id).is_wait() && !st.rec_has_to_wait_in_queue(id) {
                st.grant(id);
            }
        }
        true
    }

    // ---------------------------------------------------------------
    // Commit, rollback, cancellation.
    // ---------------------------------------------------------------

    /// `lock_release_off_kernel`: releases all locks of the transaction
    /// at commit or rollback and grants waiters in FIFO order. Also
    /// drops the lock system's state for the transaction.
    pub fn release(&self, trx_id: TrxId) {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::FORGOTTEN_LATE) {
            return shuttle_tests::release_and_forget_late(self, trx_id);
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::WAITER_MISSED) {
            return shuttle_tests::release_after_an_old_look(self, trx_id);
        }
        let mut gone = Gone::default();
        self.shared.state.lock().release(trx_id, &mut gone);
    }

    /// `lock_cancel_waiting_and_release` of the transaction's waiting
    /// request, if any. The waiting future returns `Ok(())`.
    pub fn cancel_wait(&self, trx_id: TrxId) {
        self.shared.cancel_wait(trx_id, None);
    }

    // ---------------------------------------------------------------
    // Page maintenance, called by the B-tree.
    // ---------------------------------------------------------------

    /// `lock_update_split_right`: `right_min_heap_no` is the heap number
    /// of the first user record of the new right page.
    pub fn update_split_right(
        &self,
        right: PageRef,
        left: PageRef,
        right_min_heap_no: usize,
    ) {
        let mut st = self.shared.state.lock();
        // Move the locks on the supremum of the left page to the supremum
        // of the right page.
        st.rec_move(
            right,
            left.page_id,
            PAGE_HEAP_NO_SUPREMUM,
            PAGE_HEAP_NO_SUPREMUM,
        );
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(row_tests::SPLIT_OPENS_GAP) {
            return;
        }
        #[cfg(test)]
        if is_planted(Plant::SplitOpensGap) {
            return;
        }
        // The left supremum inherits from the first record of the right.
        st.rec_inherit_to_gap(
            left,
            right.page_id,
            PAGE_HEAP_NO_SUPREMUM,
            right_min_heap_no,
        );
    }

    /// `lock_update_split_left`.
    pub fn update_split_left(
        &self,
        right: PageRef,
        left: PageRef,
        right_min_heap_no: usize,
    ) {
        let mut st = self.shared.state.lock();
        #[cfg(test)]
        if is_planted(Plant::SplitOpensGap) {
            return;
        }
        st.rec_inherit_to_gap(
            left,
            right.page_id,
            PAGE_HEAP_NO_SUPREMUM,
            right_min_heap_no,
        );
    }

    /// `lock_update_merge_right`: `orig_succ_heap_no` is the original
    /// successor of the infimum on the right page; the left page will be
    /// discarded.
    pub fn update_merge_right(
        &self,
        right: PageRef,
        orig_succ_heap_no: usize,
        left: PageRef,
    ) {
        let mut st = self.shared.state.lock();
        #[cfg(test)]
        if is_planted(Plant::MergeRightOpensGap) {
            st.rec_reset_and_release_wait(left.page_id, PAGE_HEAP_NO_SUPREMUM);
        }
        st.rec_inherit_to_gap(
            right,
            left.page_id,
            orig_succ_heap_no,
            PAGE_HEAP_NO_SUPREMUM,
        );
        st.rec_reset_and_release_wait(left.page_id, PAGE_HEAP_NO_SUPREMUM);
        st.rec_free_all_from_discard_page(left.page_id);
    }

    /// `lock_update_merge_left`: `left_next_heap_no` is the heap number
    /// of the record after the original predecessor of the supremum on
    /// the left page (the first record moved from the right page), or
    /// `None` if that is the supremum. The right page will be discarded.
    pub fn update_merge_left(
        &self,
        left: PageRef,
        left_next_heap_no: Option<usize>,
        right: PageRef,
    ) {
        let mut st = self.shared.state.lock();
        if let Some(next) = left_next_heap_no {
            debug_assert!(next != PAGE_HEAP_NO_SUPREMUM);
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(row_tests::MERGE_OPENS_GAP) {
                st.rec_reset_and_release_wait(
                    left.page_id,
                    PAGE_HEAP_NO_SUPREMUM,
                );
            }
            #[cfg(test)]
            if is_planted(Plant::MergeLeftOpensGap) {
                st.rec_reset_and_release_wait(
                    left.page_id,
                    PAGE_HEAP_NO_SUPREMUM,
                );
            }
            st.rec_inherit_to_gap(
                left,
                left.page_id,
                next,
                PAGE_HEAP_NO_SUPREMUM,
            );
            st.rec_reset_and_release_wait(left.page_id, PAGE_HEAP_NO_SUPREMUM);
            st.rec_move(
                left,
                right.page_id,
                PAGE_HEAP_NO_SUPREMUM,
                PAGE_HEAP_NO_SUPREMUM,
            );
        } else {
            // The right page is empty (only in the prefix format), so the
            // last gap on the left gets longer, and keeps its locks. Who
            // waits on the right asks again: behind these locks, it could
            // wait for somebody who waits for it, and nobody would notice.
            st.rec_inherit_to_gap(
                left,
                right.page_id,
                PAGE_HEAP_NO_SUPREMUM,
                PAGE_HEAP_NO_SUPREMUM,
            );
            st.rec_reset_and_release_wait(
                right.page_id,
                PAGE_HEAP_NO_SUPREMUM,
            );
        }
        st.rec_free_all_from_discard_page(right.page_id);
    }

    /// `lock_update_root_raise`: the root was copied to `new`.
    pub fn update_root_raise(&self, new: PageRef, root: PageRef) {
        let mut st = self.shared.state.lock();
        st.rec_move(
            new,
            root.page_id,
            PAGE_HEAP_NO_SUPREMUM,
            PAGE_HEAP_NO_SUPREMUM,
        );
    }

    /// `lock_update_copy_and_discard`: `old` (not the root) was copied
    /// to `new` and will be discarded.
    pub fn update_copy_and_discard(&self, new: PageRef, old: PageRef) {
        let mut st = self.shared.state.lock();
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(row_tests::LIFT_OPENS_GAP) {
            st.rec_reset_and_release_wait(old.page_id, PAGE_HEAP_NO_SUPREMUM);
        }
        st.rec_move(
            new,
            old.page_id,
            PAGE_HEAP_NO_SUPREMUM,
            PAGE_HEAP_NO_SUPREMUM,
        );
        st.rec_free_all_from_discard_page(old.page_id);
    }

    /// `lock_rec_reset_and_inherit_gap_locks`.
    pub fn rec_reset_and_inherit_gap_locks(
        &self,
        heir: PageRef,
        heir_heap_no: usize,
        donor: PageRef,
        heap_no: usize,
    ) {
        let mut st = self.shared.state.lock();
        st.rec_reset_and_release_wait(heir.page_id, heir_heap_no);
        st.rec_inherit_to_gap(heir, donor.page_id, heir_heap_no, heap_no);
    }

    /// `lock_update_discard`: `page` will be discarded; `heap_nos` are
    /// the heap numbers of its records in list order, from the infimum
    /// to the supremum. All their locks are inherited as gap locks by
    /// `heir_heap_no` on `heir`.
    pub fn update_discard(
        &self,
        heir: PageRef,
        heir_heap_no: usize,
        page: PageRef,
        heap_nos: &[usize],
    ) {
        let mut st = self.shared.state.lock();
        if st.page_locks(page.page_id).is_empty() {
            return;
        }
        #[cfg(test)]
        if is_planted(Plant::DiscardOpensGap) {
            for &heap_no in heap_nos {
                st.rec_reset_and_release_wait(page.page_id, heap_no);
            }
        }
        debug_assert_eq!(heap_nos.first(), Some(&PAGE_HEAP_NO_INFIMUM));
        debug_assert_eq!(heap_nos.last(), Some(&PAGE_HEAP_NO_SUPREMUM));
        for &heap_no in heap_nos {
            st.rec_inherit_to_gap(heir, page.page_id, heir_heap_no, heap_no);
            st.rec_reset_and_release_wait(page.page_id, heap_no);
        }
        st.rec_free_all_from_discard_page(page.page_id);
    }

    /// `lock_update_insert`: the new record `heap_no` inherits the gap
    /// locks of its successor `next_heap_no`.
    pub fn update_insert(
        &self,
        page: PageRef,
        heap_no: usize,
        next_heap_no: usize,
    ) {
        let mut st = self.shared.state.lock();
        st.rec_inherit_to_gap_if_gap_lock(page, heap_no, next_heap_no);
    }

    /// `lock_update_delete`: the record `heap_no` is removed (purge or
    /// insert rollback); its successor `next_heap_no` inherits its locks
    /// as gap locks and waiters on it are released.
    pub fn update_delete(
        &self,
        page: PageRef,
        heap_no: usize,
        next_heap_no: usize,
    ) {
        let mut st = self.shared.state.lock();
        st.rec_inherit_to_gap(page, page.page_id, next_heap_no, heap_no);
        st.rec_reset_and_release_wait(page.page_id, heap_no);
    }

    /// `lock_rec_store_on_page_infimum`: parks the locks of `heap_no` on
    /// the page infimum while the record is moved by an update.
    pub fn rec_store_on_page_infimum(&self, page: PageRef, heap_no: usize) {
        let mut st = self.shared.state.lock();
        st.rec_move(page, page.page_id, PAGE_HEAP_NO_INFIMUM, heap_no);
    }

    /// `lock_rec_restore_from_page_infimum`: moves the locks parked on
    /// the infimum of `donor` to `heap_no` on `page`.
    pub fn rec_restore_from_page_infimum(
        &self,
        page: PageRef,
        heap_no: usize,
        donor: PageRef,
    ) {
        let mut st = self.shared.state.lock();
        st.rec_move(page, donor.page_id, heap_no, PAGE_HEAP_NO_INFIMUM);
    }

    /// `lock_move_reorganize_page`: `map` pairs, for every record of the
    /// page in list order from the infimum to the supremum, its heap
    /// number in the old (copied) page and in the reorganized page.
    pub fn move_reorganize_page(&self, page: PageRef, map: &[(usize, usize)]) {
        self.shared.state.lock().move_reorganize_page(page, map);
    }

    /// `lock_move_rec_list_end`: the records from some record to the end
    /// of `old` were moved to `new`; `moved` pairs their old and new heap
    /// numbers in list order (user records only).
    pub fn move_rec_list_end(
        &self,
        new: PageRef,
        old: PageRef,
        moved: &[(usize, usize)],
    ) {
        self.shared.state.lock().move_rec_list(new, old.page_id, moved);
    }

    /// `lock_move_rec_list_start`: the records from the start of `old`
    /// up to (not including) some record were moved to `new`; `moved`
    /// pairs their old and new heap numbers in list order.
    pub fn move_rec_list_start(
        &self,
        new: PageRef,
        old: PageRef,
        moved: &[(usize, usize)],
    ) {
        self.shared.state.lock().move_rec_list(new, old.page_id, moved);
    }

    // ---------------------------------------------------------------
    // Introspection.
    // ---------------------------------------------------------------

    /// The record locks on a page, in queue order.
    pub fn rec_locks(&self, page_id: PageId) -> Vec<LockInfo> {
        let st = self.shared.state.lock();
        st.page_locks(page_id).iter().map(|id| st.lock(*id).info()).collect()
    }

    /// The record locks on one record, in queue order.
    pub fn rec_locks_on(
        &self,
        page_id: PageId,
        heap_no: usize,
    ) -> Vec<LockInfo> {
        let st = self.shared.state.lock();
        st.rec_locks_on(page_id, heap_no)
            .into_iter()
            .map(|id| st.lock(id).info())
            .collect()
    }

    /// The table locks on a table, in queue order.
    pub fn table_locks(&self, table_id: u64) -> Vec<LockInfo> {
        let st = self.shared.state.lock();
        st.table_locks(table_id).iter().map(|id| st.lock(*id).info()).collect()
    }

    /// The locks of a transaction, in creation order.
    pub fn trx_locks(&self, trx_id: TrxId) -> Vec<LockInfo> {
        let st = self.shared.state.lock();
        st.trxs.get(&trx_id).map_or_else(Vec::new, |e| {
            e.locks.iter().map(|id| st.lock(*id).info()).collect()
        })
    }

    /// `trx->wait_lock`.
    pub fn wait_lock(&self, trx_id: TrxId) -> Option<LockInfo> {
        let st = self.shared.state.lock();
        st.trxs.get(&trx_id)?.wait_lock.map(|id| st.lock(id).info())
    }

    /// The transaction is suspended in a lock wait.
    pub fn is_waiting(&self, trx_id: TrxId) -> bool {
        let st = self.shared.state.lock();
        st.trxs.get(&trx_id).is_some_and(|e| e.lock_wait)
    }

    /// Number of transactions suspended in a lock wait. With
    /// [`LockSys::on_suspend`], tests use it to know who waits without
    /// looking at the clock.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn n_suspended(&self) -> usize {
        let st = self.shared.state.lock();
        st.trxs.values().filter(|e| e.lock_wait && e.suspended).count()
    }

    /// Calls `f` whenever a transaction is suspended in a lock wait. For
    /// tests. The lock mutex is held, so `f` must not use the lock system.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn on_suspend(&self, f: impl Fn() + Send + Sync + 'static) {
        self.shared.state.lock().on_suspend = Some(Box::new(f));
    }

    /// Number of lock structs.
    pub fn n_locks(&self) -> usize {
        self.shared.state.lock().locks.len()
    }

    /// Number of transactions the lock system has state for.
    pub fn n_trxs(&self) -> usize {
        self.shared.state.lock().trxs.len()
    }

    /// `lock_number_of_rows_locked`: bits set in the trx's record locks.
    pub fn number_of_rows_locked(&self, trx_id: TrxId) -> usize {
        let st = self.shared.state.lock();
        st.trxs.get(&trx_id).map_or(0, |e| {
            e.locks.iter().map(|id| st.lock(*id).bits_ones()).sum()
        })
    }

    /// Checks the lock table invariants (`lock_validate`): queues and
    /// trx lists agree, no two granted conflicting locks, every waiting
    /// request has exactly one bit, matches `trx->wait_lock` and is
    /// blocked by a request ahead of it.
    pub fn validate(&self) -> Result<(), String> {
        self.shared.state.lock().validate(true)
    }

    /// [`LockSys::validate`] without the "every waiter is blocked" check,
    /// which page reorganisation does not maintain in the reference.
    pub fn validate_structure(&self) -> Result<(), String> {
        self.shared.state.lock().validate(false)
    }
}
