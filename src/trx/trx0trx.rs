//! The transaction object (`trx/trx0trx.c`, `include/trx0trx.h`).
//!
//! A [`Trx`] is created by [`TrxSys::trx_allocate`] (or started at once
//! with [`TrxSys::trx_begin`]) and shared as `Arc<Trx>`. It implements
//! [`LockTrx`](crate::lock::lock0trx::LockTrx), so the lock system can hold
//! it directly.
//!
//! # Lifecycle (1.0.6 semantics)
//!
//! * [`Trx::start_to_read`] begins a transaction without an id. That is
//!   enough for reads without locks, and it needs nothing that all
//!   transactions share. 1.0.6 has nothing like it.
//! * [`Trx::start_if_not_started`] comes before every other statement. It
//!   assigns the id from the trx system counter, a rollback segment (round
//!   robin) and puts the transaction in the transaction list
//!   (`trx_start_low`). [`Trx::start`] does both.
//! * The row layer reports every clustered index change with
//!   [`Trx::report_insert`] / [`Trx::report_modify`]
//!   (`trx_undo_report_row_operation`), which writes the undo record and
//!   returns the roll pointer for `DB_ROLL_PTR`.
//! * [`Trx::commit`] (`trx_commit_off_kernel`) sets the undo segment
//!   states, gives a transaction with update undo a transaction number and
//!   puts the update undo log into the history list, releases the locks,
//!   and frees or caches the insert undo log.
//! * Rollback and savepoints are in `trx0roll`.
//!
//! # Latching
//!
//! The order is: the transaction's undo mutex (`undo_mutex`, a Tokio
//! mutex held across page accesses), a rollback segment mutex (Tokio),
//! the page latches of a mini-transaction of the transaction system's
//! [`PageEnv`](crate::mtr::mtr0env::PageEnv), then the transaction's own
//! fields mutex and the trx system mutex (`parking_lot`, never held across
//! an `.await`). The lock system is never called with any of them held.
//! [`LockTrx`] reads only atomics, so the lock system can call it under its
//! own mutex.

use std::sync::{
    Arc, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

#[cfg(all(test, innodb_shuttle))]
use crate::btr::btr0io::BtrIo;
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    api::RecoveryLevel,
    buf::pool::sync::{CachePadded, N_THREAD_SLOTS, thread_slot},
    dict::dict0dict::{DdlLock, DroppedIndex, HeldDictMutex},
    fsp::fsp0ahead::ahead,
    fut::{
        fut0fut::FilePages,
        fut0lst::{FilAddr, flst_get_first},
    },
    innodb::innodb0types::{DbErr, Lsn, SpaceId, TrxId},
    lock::{
        lock0trx::{IsolationLevel, TableLocks},
        lock0types::LockId,
    },
    mtr::{mtr0env::EnvMtr, mtr0mtr::Mtr, mtr0stop::Stop},
    row::row0rea::OwnPages,
    trx::{
        trx0changes::{Changes, Seen},
        trx0purge::trx_purge_add_update_undo_to_history,
        trx0rseg::{
            RecoveredUndo, RsegPages, TRX_RSEG, TRX_RSEG_HISTORY, TrxRseg,
        },
        trx0sys::{CommitEntry, RsegMutex, TrxListEntry, TrxSys},
        trx0types::{TrxDictOp, TrxQueState, TrxSavept, TrxState, UndoNo},
        trx0undo::{
            TrxUndo, TrxUndoState, Xid, trx_undo_seg_free_step,
            trx_undo_set_active, trx_undo_set_state_at_finish,
            trx_undo_set_state_at_prepare, trx_undo_will_be_cached, undo_page,
        },
    },
    ut::{
        ut0latch::{Level, StepGuard, StepMutex},
        ut0probe::probe,
        ut0sync::{AsyncMutex, Mutex, MutexGuard, Notify, OwnedMutexGuard},
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    read::read0read::shuttle_tests::{self, OWN_CHANGES_HIDDEN},
    row::row0shuttle_tests,
    tests::test0shuttle::bug_is_planted,
};
#[cfg(all(test, innodb_shuttle))]
use shuttle::rand::{Rng, thread_rng};

#[cfg(all(test, innodb_shuttle))]
#[path = "trx0trx_shuttle_tests.rs"]
mod trx_shuttle_tests;

/// A named savepoint (`trx_named_savept_t`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedSavepoint {
    /// The name (any bytes).
    pub name: Vec<u8>,
    /// Where to roll back to.
    pub savept: TrxSavept,
}

/// Which tables a transaction has changed last, for the cursors that have read
/// rows ahead ([`Trx::has_changed_since`]).
///
/// It counts the undo records, but never backwards, unlike the undo number. So
/// the same count can't come again after a rollback.
#[derive(Debug, Default)]
pub(super) struct ChangedTables {
    n: u64,
    /// The id of a table, and the count after its last undo record.
    last: [(u64, u64); 8],
    /// The highest count of the tables that had to give up their place. A table
    /// without a place may be one of them.
    others: u64,
}

impl ChangedTables {
    pub(super) fn add(&mut self, table_id: u64) {
        self.n += 1;
        let i = match self.last.iter().position(|t| t.0 == table_id) {
            Some(i) => i,
            None => {
                let oldest =
                    (0..self.last.len()).min_by_key(|&i| self.last[i].1);
                let i = oldest.unwrap_or(0);
                self.others = self.others.max(self.last[i].1);
                i
            }
        };
        self.last[i] = (table_id, self.n);
    }

    /// The count after the last change of the table, or a higher one.
    pub(super) fn last_change(&self, table_id: u64) -> u64 {
        let t = self.last.iter().find(|t| t.0 == table_id);
        t.map_or(self.others, |t| t.1)
    }
}

/// A moment in the life of a transaction ([`Trx::now`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct TrxMoment {
    /// [`Trx::n_starts`].
    pub(crate) n_starts: u64,
    /// [`ChangedTables`]
    n_changes: u64,
}

/// The fields of a transaction protected by its mutex.
#[derive(Debug, Default)]
pub struct TrxInner {
    /// `conc_state`.
    pub state: TrxState,
    /// `no`: the transaction number, `u64::MAX` until it commits with an
    /// update undo log.
    pub no: u64,
    /// Rollback segment id while started.
    pub rseg_id: Option<usize>,
    /// The next undo number to assign: the number of undo records written
    /// (or, during a rollback, of those not yet rolled back).
    pub undo_no: UndoNo,
    /// `last_sql_stat_start`: the undo number at the start of the current
    /// statement.
    pub last_sql_stat_start: TrxSavept,
    /// Named savepoints, oldest first.
    pub savepoints: Vec<NamedSavepoint>,
    /// `dict_operation`.
    pub dict_operation: TrxDictOp,
    /// `table_id` of a `TRX_DICT_OP_TABLE` transaction.
    pub table_id: u64,
    /// The table definitions that DDL of this transaction changed, oldest
    /// first.
    ddl_tables: Vec<DdlTable>,
    /// See [`Trx::take_dropped_indexes`].
    dropped_indexes: Vec<DroppedIndex>,
    /// See [`Trx::take_changed_tables`].
    changed_tables: Vec<u64>,
    /// `support_xa`: reserve the XID space in undo log headers. Off, as in
    /// the 1.0.6 embedded API.
    pub support_xa: bool,
    /// The XA identifier.
    pub xid: Xid,
    /// Recovered from undo logs at startup.
    pub is_recovered: bool,
    /// Legacy query-thread state of the old B-tree code.
    pub que_state: TrxQueState,
    /// Legacy: the lock this transaction waits for.
    pub wait_lock: Option<LockId>,
    /// Legacy deadlock mark.
    pub deadlock_mark: bool,
    /// The consistent read view (`trx->read_view`).
    pub read_view: Option<crate::read::read0read::ReadViewHandle>,
    /// See [`Trx::failure`]; and the undo number down to which a rollback has
    /// to go to repair it. [`Trx::set_failure`] changes it.
    pub(super) failure: Option<(DbErr, UndoNo)>,
    /// Its owner ends it, and it can't start again. A read without locks may
    /// still run in another thread.
    pub ending: bool,
    /// The scans that have had pages of their own ([`Trx::add_scan`]).
    scans: Vec<Weak<OwnPages>>,
    /// Written together with `undo_no`, for each undo record.
    changed: ChangedTables,
    /// Legacy: locks of the old lock table code.
    pub trx_locks: std::collections::HashSet<LockId>,
}

/// What a commit needs to know of a transaction that has begun.
#[derive(Clone, Copy)]
struct Begun {
    rseg_id: Option<usize>,
    no: u64,
}

impl TrxInner {
    /// `None` if it hasn't.
    fn begun(&self) -> Result<Option<Begun>, DbErr> {
        match self.state {
            TrxState::NotStarted => Ok(None),
            TrxState::Active | TrxState::Prepared => {
                Ok(Some(Begun { rseg_id: self.rseg_id, no: self.no }))
            }
            TrxState::CommittedInMemory => Err(DbErr::Error),
        }
    }
}

/// A change of a table definition by a transaction.
#[derive(Clone, Debug)]
struct DdlTable {
    /// The number of the first undo record of the change.
    undo_no: UndoNo,
    /// The table.
    table_id: u64,
    /// Whether the change hides the table from other transactions.
    hidden: bool,
    /// The tablespace that the change created, or 0.
    new_space: SpaceId,
    /// The index that the change dropped, or those of the table.
    dropped: Vec<DroppedIndex>,
}

/// The undo logs of a transaction, behind its undo mutex
/// (`trx->undo_mutex`): held across the page accesses of undo logging,
/// commit and rollback.
#[derive(Debug, Default)]
pub struct TrxUndoLogs {
    /// The insert undo log, once assigned.
    pub insert_undo: Option<TrxUndo>,
    /// The update undo log, once assigned.
    pub update_undo: Option<TrxUndo>,
    /// Undo pages emptied since the last truncation during a rollback.
    pub pages_undone: u32,
    /// Recovery has found these logs, and no insert has been undone since. A
    /// rollback cuts the insert log first. If the engine died before it cut
    /// the other one, the numbers of the inserts are missing between those of
    /// the updates.
    pub inserts_can_be_cut: bool,
}

impl TrxUndoLogs {
    /// Whether an undo log is assigned.
    pub fn any(&self) -> bool {
        self.insert_undo.is_some() || self.update_undo.is_some()
    }
}

type WeakDdlLock = std::sync::Weak<OwnedMutexGuard<()>>;

/// A transaction (`trx_t`).
pub struct Trx {
    /// See [`ClientTrxSys`].
    sys: Option<Arc<CachePadded<TrxSys>>>,
    /// `trx->id`, readable without the mutex (for the lock system). 0 while
    /// it has only read.
    id: AtomicU64,
    /// It has committed or rolled back, and has not started again: it gets no
    /// locks. Set before its locks are released.
    has_ended: AtomicBool,
    /// See [`TableLocks`].
    pub(crate) table_locks: TableLocks,
    /// Mirror of `undo_no` for [`LockTrx::undo_no`].
    undo_no: AtomicU64,
    /// See [`Trx::n_undone`].
    n_undone: AtomicU64,
    /// See [`Trx::n_starts`].
    n_starts: AtomicU64,
    /// The count of [`ChangedTables`], for [`Trx::has_changed_since`].
    n_changes: AtomicU64,
    /// Whether there is a [`TrxInner::failure`].
    has_failed: AtomicBool,
    /// See [`Trx::changes`].
    changes: Changes,
    /// [`IsolationLevel`] as a `u8`.
    isolation: AtomicU8,
    /// For a read-only transaction as of a past LSN, that LSN: the read
    /// view is of then, and the transaction cannot be started again.
    as_of_lsn: OnceLock<Lsn>,
    /// Whoever takes it together with `undo` takes it second.
    inner: Mutex<TrxInner>,
    undo: StepMutex<TrxUndoLogs>,
    /// `trx->check_foreigns`.
    check_foreigns: AtomicBool,
    /// The dictionary latch the transaction holds
    /// (`trx->dict_operation_lock_mode`).
    dict_latch: Mutex<Option<crate::dict::dict0dict::DictLatch>>,
    /// The dictionary latch its owner (the API handle) holds for it. Empty
    /// while a DDL works with it, or a lock wait has given it back.
    owner_latch: Mutex<Option<crate::dict::dict0dict::DictLatch>>,
    /// What tells whether that latch is held, wherever it is.
    schema_latch: Mutex<std::sync::Weak<HeldDictMutex>>,
    /// The owner has got a latch ([`Trx::latched`]).
    latched: Notify,
    /// The DDL lock that came with that latch.
    latch_ddl_lock: Mutex<WeakDdlLock>,
    /// The DDL lock, from the first change by DDL to the end of the
    /// transaction.
    ddl_lock: Mutex<Option<DdlLock>>,
    /// The operations that their caller has dropped.
    pub(crate) unfinished: Arc<crate::trx::trx0finish::Unfinished>,
    /// Whoever has it runs a statement ([`Trx::turn`]).
    pub(crate) turn: AsyncMutex<()>,
}

impl std::fmt::Debug for Trx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Trx").field("id", &self.id()).finish()
    }
}

fn iso_to_u8(l: IsolationLevel) -> u8 {
    match l {
        IsolationLevel::ReadUncommitted => 0,
        IsolationLevel::ReadCommitted => 1,
        IsolationLevel::RepeatableRead => 2,
        IsolationLevel::Serializable => 3,
    }
}

fn iso_from_u8(v: u8) -> IsolationLevel {
    match v {
        0 => IsolationLevel::ReadUncommitted,
        1 => IsolationLevel::ReadCommitted,
        3 => IsolationLevel::Serializable,
        _ => IsolationLevel::RepeatableRead,
    }
}

impl Trx {
    /// A transaction with a fixed id that is not attached to a transaction
    /// system (for components tested on their own, such as the lock
    /// system). It cannot write undo, commit or roll back.
    pub fn new(id: TrxId) -> Self {
        let t = Trx::with_sys(None);
        t.id.store(id.0, Ordering::Relaxed);
        t
    }

    fn with_sys(sys: Option<Arc<CachePadded<TrxSys>>>) -> Self {
        Trx {
            sys,
            id: AtomicU64::new(0),
            has_ended: AtomicBool::new(false),
            table_locks: TableLocks::default(),
            undo_no: AtomicU64::new(0),
            n_undone: AtomicU64::new(0),
            n_starts: AtomicU64::new(0),
            n_changes: AtomicU64::new(0),
            has_failed: AtomicBool::new(false),
            changes: Changes::default(),
            isolation: AtomicU8::new(iso_to_u8(
                IsolationLevel::RepeatableRead,
            )),
            as_of_lsn: OnceLock::new(),
            inner: Mutex::new(TrxInner {
                no: u64::MAX,
                ..TrxInner::default()
            }),
            undo: StepMutex::new(Level::UndoLogs, TrxUndoLogs::default()),
            check_foreigns: AtomicBool::new(true),
            dict_latch: Mutex::new(None),
            owner_latch: Mutex::new(None),
            schema_latch: Mutex::new(std::sync::Weak::new()),
            latched: Notify::new(),
            latch_ddl_lock: Mutex::new(std::sync::Weak::new()),
            ddl_lock: Mutex::new(None),
            unfinished: Default::default(),
            turn: AsyncMutex::new(()),
        }
    }

    /// The end of the transaction takes `pages` from the scan. `false`: it has
    /// ended already.
    pub(crate) fn add_scan(&self, pages: &Arc<OwnPages>) -> bool {
        let mut inner = self.inner.lock();
        if inner.ending || inner.state == TrxState::NotStarted {
            return false;
        }
        inner.scans.retain(|s| s.strong_count() > 0);
        inner.scans.push(Arc::downgrade(pages));
        true
    }

    fn sys(&self) -> Result<&TrxSys, DbErr> {
        self.sys.as_ref().map(|s| &***s).ok_or(DbErr::Error)
    }

    pub(crate) fn sys_handle(&self) -> Result<&TrxSys, DbErr> {
        self.sys()
    }

    pub(crate) fn set_undo_no_pub(&self, inner: &mut TrxInner, v: UndoNo) {
        self.set_undo_no(inner, v);
    }

    /// The undo mutex and the undo logs it protects.
    pub fn undo_logs(&self) -> StepGuard<'_, TrxUndoLogs> {
        self.undo.lock()
    }

    /// The transaction's mutex and the fields it protects.
    pub fn lock_inner(&self) -> MutexGuard<'_, TrxInner> {
        self.inner.lock()
    }

    /// `trx->id` (0 until its first statement that isn't a read without
    /// locks).
    pub fn id(&self) -> u64 {
        self.id.load(Ordering::Acquire)
    }

    /// `trx->id` as a [`TrxId`].
    pub fn trx_get_id(&self) -> TrxId {
        TrxId(self.id())
    }

    /// `trx->no`.
    pub fn no(&self) -> u64 {
        self.inner.lock().no
    }

    /// `trx->conc_state`.
    pub fn state(&self) -> TrxState {
        self.inner.lock().state
    }

    /// See [`LockTrx::has_ended`](crate::lock::lock0trx::LockTrx::has_ended).
    pub(crate) fn has_ended(&self) -> bool {
        self.has_ended.load(Ordering::Acquire)
    }

    /// From now on the consistent reads see the database as of `lsn`, with
    /// `view` of [`TrxSys::read_view_open_at_lsn`]. The transaction has just
    /// begun with `REPEATABLE READ`, and must not write or lock.
    pub(crate) fn read_as_of(
        &self,
        lsn: Lsn,
        view: crate::read::read0read::ReadViewHandle,
    ) {
        self.inner.lock().read_view = Some(view);
        let was_set = self.as_of_lsn.set(lsn).is_err();
        debug_assert!(!was_set);
    }

    /// The LSN of [`Self::read_as_of`].
    pub fn as_of_lsn(&self) -> Option<Lsn> {
        self.as_of_lsn.get().copied()
    }

    /// `trx->undo_no`.
    pub fn get_undo_no(&self) -> UndoNo {
        self.undo_no.load(Ordering::Acquire)
    }

    fn set_undo_no(&self, inner: &mut TrxInner, v: UndoNo) {
        inner.undo_no = v;
        self.undo_no.store(v, Ordering::Release);
    }

    /// Sets or removes [`TrxInner::failure`].
    pub(crate) fn set_failure(
        &self,
        inner: &mut TrxInner,
        failure: Option<(DbErr, UndoNo)>,
    ) {
        let has_failed = failure.is_some();
        inner.failure = failure;
        // Under the mutex, so nobody else sets it.
        if has_failed != self.has_failed() {
            self.has_failed.store(has_failed, Ordering::Release);
            self.changes.raise();
        }
    }

    /// Whether [`Self::failure`] would return an error. An operation that its
    /// caller has dropped sets it before it counts as finished
    /// ([`Self::is_abandoned`]), so ask for that first.
    pub(crate) fn has_failed(&self) -> bool {
        self.has_failed.load(Ordering::Acquire)
    }

    /// `trx->isolation_level`.
    pub fn isolation_level(&self) -> IsolationLevel {
        iso_from_u8(self.isolation.load(Ordering::Relaxed))
    }

    /// Sets the isolation level (`ib_trx_begin` / `ib_trx_start`).
    pub fn set_isolation_level(&self, level: IsolationLevel) {
        self.isolation.store(iso_to_u8(level), Ordering::Relaxed);
    }

    /// `trx->check_foreigns`: foreign key constraints are checked (true
    /// unless switched off, as `FOREIGN_KEY_CHECKS=0` does).
    pub fn check_foreigns(&self) -> bool {
        self.check_foreigns.load(Ordering::Relaxed)
    }

    /// Sets `trx->check_foreigns`.
    pub fn set_check_foreigns(&self, on: bool) {
        self.check_foreigns.store(on, Ordering::Relaxed);
    }

    /// `trx->dict_operation_lock_mode`: `None`, or whether the dictionary
    /// latch the transaction holds is the X latch.
    pub fn dict_operation_lock_mode(&self) -> Option<bool> {
        self.dict_latch.lock().as_ref().map(|l| l.is_exclusive())
    }

    /// Hands the dictionary latch to the transaction (or takes it back
    /// with `None`), returning the one it held.
    pub fn set_dict_latch(
        &self,
        latch: Option<crate::dict::dict0dict::DictLatch>,
    ) -> Option<crate::dict::dict0dict::DictLatch> {
        std::mem::replace(&mut *self.dict_latch.lock(), latch)
    }

    /// Keeps `latch`, which the owner of the transaction holds for it. It
    /// counts until it is dropped, also after [`Self::take_owner_latch`].
    pub fn set_owner_latch(&self, latch: crate::dict::dict0dict::DictLatch) {
        *self.schema_latch.lock() = latch.held();
        *self.latch_ddl_lock.lock() =
            latch.ddl_lock().map(Arc::downgrade).unwrap_or_default();
        *self.owner_latch.lock() = Some(latch);
        self.latched.notify_waiters();
    }

    /// Whether the transaction has the dictionary mutex, which is part of the
    /// X latch, wherever the latch is.
    pub(crate) fn has_dict_mutex(&self) -> bool {
        self.held_dict_latch().is_some_and(|m| m.is_some())
    }

    /// Ends when the transaction has the X latch of the dictionary, which a
    /// statement of it may take meanwhile.
    pub(crate) async fn latched(&self) {
        while !self.has_dict_mutex() {
            let latched = self.latched.notified();
            tokio::pin!(latched);
            latched.as_mut().enable();
            if !self.has_dict_mutex() {
                latched.await;
            }
        }
    }

    /// Takes out the latch of [`Self::set_owner_latch`]. A lock wait doesn't
    /// give it back then.
    pub fn take_owner_latch(
        &self,
    ) -> Option<crate::dict::dict0dict::DictLatch> {
        self.owner_latch.lock().take()
    }

    /// Whether the latch of [`Self::set_owner_latch`] is there, and is the X
    /// latch.
    pub fn owner_latch_mode(&self) -> Option<bool> {
        self.owner_latch.lock().as_ref().map(|l| l.is_exclusive())
    }

    /// Whether the transaction or its owner holds the dictionary latch, in
    /// either mode.
    pub fn holds_dict_latch(&self) -> bool {
        self.held_dict_latch().is_some()
    }

    /// The dictionary mutex, if the transaction or its owner holds the X
    /// latch; `Some(None)` in S mode.
    pub fn held_dict_latch(&self) -> Option<Arc<HeldDictMutex>> {
        let held = self.dict_latch.lock().as_ref().map(|l| l.held());
        held.unwrap_or_else(|| self.schema_latch.lock().clone()).upgrade()
    }

    /// The DDL lock, if the transaction has it, with the X latch or without.
    pub fn ddl_lock(&self) -> Option<DdlLock> {
        let own = self.ddl_lock.lock().clone();
        own.or_else(|| self.latch_ddl_lock.lock().upgrade())
    }

    /// Keeps the DDL lock `lock` until the transaction ends.
    pub fn keep_ddl_lock(&self, lock: DdlLock) {
        *self.ddl_lock.lock() = Some(lock);
    }

    /// Notes that the transaction is about to change the definition of
    /// table `table_id` ([`DictTrx::note_ddl`]).
    ///
    /// [`DictTrx::note_ddl`]: crate::dict::dict0crea::DictTrx::note_ddl
    pub fn note_ddl(&self, table_id: u64, hidden: bool) {
        let mut i = self.inner.lock();
        let undo_no = i.undo_no;
        i.ddl_tables.push(DdlTable {
            undo_no,
            table_id,
            hidden,
            new_space: 0,
            dropped: Vec::new(),
        });
    }

    /// Notes that the change of the last [`Self::note_ddl`] has created
    /// tablespace `space`, which a rollback deletes.
    pub fn note_new_space(&self, space: SpaceId) {
        if let Some(t) = self.inner.lock().ddl_tables.last_mut() {
            t.new_space = space;
        }
    }

    /// Notes that the change of the last [`Self::note_ddl`] has dropped index
    /// `index`, alone or with its table.
    pub fn note_dropped_index(&self, index: DroppedIndex) {
        if let Some(t) = self.inner.lock().ddl_tables.last_mut() {
            t.dropped.push(index);
        }
    }

    /// Whether the transaction has dropped index `index_id`, and has not
    /// undone that.
    pub fn has_dropped_index(&self, index_id: u64) -> bool {
        let i = self.inner.lock();
        let mut dropped = i.ddl_tables.iter().flat_map(|t| &t.dropped);
        dropped.any(|i| i.id == index_id)
    }

    /// The indexes that the transaction dropped and whose drop is committed.
    pub fn take_dropped_indexes(&self) -> Vec<DroppedIndex> {
        std::mem::take(&mut self.inner.lock().dropped_indexes)
    }

    /// The tables that the transaction created or renamed, once that is
    /// committed.
    pub fn take_changed_tables(&self) -> Vec<u64> {
        std::mem::take(&mut self.inner.lock().changed_tables)
    }

    /// The tablespaces that the changes of [`Self::undone_ddl`] created.
    pub fn undone_spaces(&self, undo_no: UndoNo) -> Vec<SpaceId> {
        let i = self.inner.lock();
        let undone = i.ddl_tables.iter().filter(|t| t.undo_no >= undo_no);
        undone.map(|t| t.new_space).filter(|s| *s != 0).collect()
    }

    /// The tables whose definitions a rollback down to `undo_no` changed
    /// back, and whether an earlier change still hides them.
    pub fn undone_ddl(&self, undo_no: UndoNo) -> Vec<(u64, bool)> {
        let i = self.inner.lock();
        let n = i.ddl_tables.partition_point(|t| t.undo_no < undo_no);
        let (left, undone) = i.ddl_tables.split_at(n);
        let mut ids: Vec<u64> = undone.iter().map(|t| t.table_id).collect();
        ids.sort_unstable();
        ids.dedup();
        let hidden = |id| left.iter().any(|t| t.table_id == id && t.hidden);
        ids.into_iter().map(|id| (id, hidden(id))).collect()
    }

    /// Forgets the changes that [`Self::undone_ddl`] returned.
    pub fn forget_undone_ddl(&self, undo_no: UndoNo) {
        self.inner.lock().ddl_tables.retain(|t| t.undo_no < undo_no);
    }

    /// `trx->support_xa`: reserve XID space in the undo log headers so
    /// that the transaction can be prepared. Set before the first change.
    pub fn set_support_xa(&self, on: bool) {
        self.inner.lock().support_xa = on;
    }

    /// `trx_set_dict_operation`: marks the transaction as a dictionary
    /// operation; with [`TrxDictOp::Table`], `table_id` is dropped if the
    /// transaction is rolled back at recovery. The transaction then keeps the
    /// DDL lock that it has with the X latch.
    pub fn set_dict_operation(&self, op: TrxDictOp, table_id: u64) {
        if op != TrxDictOp::None
            && let Some(lock) = self.ddl_lock()
        {
            self.keep_ddl_lock(lock);
        }
        let mut i = self.inner.lock();
        i.dict_operation = op;
        i.table_id = table_id;
    }

    /// `trx_start` (`trx_start_low` with automatic rollback segment
    /// choice). Starting an active transaction is an error.
    pub async fn start(&self) -> Result<(), DbErr> {
        self.start_to_read()?;
        self.get_id().await
    }

    /// Starts the transaction for reads without locks. It gets its id with
    /// the first other statement ([`Self::start_if_not_started`]).
    pub(crate) fn start_to_read(&self) -> Result<(), DbErr> {
        self.sys()?;
        let mut inner = self.inner.lock();
        if inner.state != TrxState::NotStarted
            || self.as_of_lsn.get().is_some()
            || inner.ending
        {
            return Err(DbErr::Error);
        }
        self.id.store(0, Ordering::Release);
        self.has_ended.store(false, Ordering::Release);
        inner.no = u64::MAX;
        inner.state = TrxState::Active;
        self.set_failure(&mut inner, None);
        self.n_starts.fetch_add(1, Ordering::AcqRel);
        self.changes.raise();
        Ok(())
    }

    /// Gives the transaction an id, a rollback segment and its place in the
    /// transaction list, if it has none.
    pub(crate) async fn get_id(&self) -> Result<(), DbErr> {
        let sys = self.sys()?;
        let (id, flush) = {
            let mut inner = self.inner.lock();
            let id = self.id();
            if id != 0 {
                // The write for it may have failed.
                (id, !sys.is_reserved(id))
            } else {
                if inner.state != TrxState::Active {
                    return Err(DbErr::Error);
                }
                self.new_id(sys, &mut inner)
            }
        };
        if flush {
            sys.flush_max_trx_id(id).await?;
        }
        Ok(())
    }

    /// The new id, and whether [`TrxSys::flush_max_trx_id`] must follow.
    fn new_id(&self, sys: &TrxSys, inner: &mut TrxInner) -> (u64, bool) {
        let (id, flush) = {
            let mut st = sys.state();
            let rseg_id = sys.assign_rseg(&mut st);
            let (id, flush) = sys.new_trx_id_low(&mut st);
            self.id.store(id, Ordering::Release);
            inner.rseg_id = Some(rseg_id);
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::LISTED_LATE) {
                drop(st);
                shuttle_tests::let_others_run(100);
                st = sys.state();
            }
            st.trx_list.insert(
                id,
                TrxListEntry { no: u64::MAX, state: TrxState::Active },
            );
            (id, flush)
        };
        // The view is older than the id.
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(OWN_CHANGES_HIDDEN) {
            return (id, flush);
        }
        if let Some(view) = &mut inner.read_view {
            view.set_creator(id);
        }
        (id, flush)
    }

    /// `trx_start_if_not_started`. Every statement begins with it, but for a
    /// read without locks, which needs only
    /// [`Self::start_to_read_if_not_started`].
    pub async fn start_if_not_started(&self) -> Result<(), DbErr> {
        self.start_to_read_if_not_started()?;
        self.get_id().await
    }

    /// [`Self::start_to_read`], unless it has started.
    pub(crate) fn start_to_read_if_not_started(&self) -> Result<(), DbErr> {
        if self.state() == TrxState::NotStarted {
            self.start_to_read()?;
        }
        Ok(())
    }

    /// See `trx0changes`.
    pub(crate) fn changes(&self) -> &Changes {
        &self.changes
    }

    /// See `trx0changes`. `sys`: the transaction system of this transaction.
    pub(crate) fn seen(&self, sys: &TrxSys) -> Seen {
        Seen {
            trx: self.changes.now(),
            own_changes: self.n_changes.load(Ordering::Acquire),
            engine: sys.changes().now(),
        }
    }

    /// How often the transaction has started. Two that have only read are both
    /// without an id.
    pub(crate) fn n_starts(&self) -> u64 {
        self.n_starts.load(Ordering::Acquire)
    }

    /// `trx_mark_sql_stat_end`: the current undo number becomes the start
    /// of the next statement.
    pub fn mark_sql_stat_end(&self) {
        let mut i = self.inner.lock();
        if i.state == TrxState::NotStarted {
            self.set_undo_no(&mut i, 0);
        }
        i.last_sql_stat_start = TrxSavept { least_undo_no: i.undo_no };
    }

    /// For [`Self::has_changed_since`]. Neither number ever goes back. So if
    /// one changes between the two loads, the answer can only be a needless
    /// "yes".
    pub(crate) fn now(&self) -> TrxMoment {
        TrxMoment {
            n_starts: self.n_starts(),
            n_changes: self.n_changes.load(Ordering::Acquire),
        }
    }

    /// Whether the transaction may have written a row of the table since
    /// `then`, or has started again. It says nothing about rollbacks
    /// ([`Self::has_undone_since`]).
    ///
    /// Each change of a row writes its undo record first, also those of
    /// a cascade. So the change is noted before anybody can see it.
    ///
    /// The usual case takes no mutex. A statement stores the number before it
    /// returns. Whoever knows that the statement has returned therefore loads
    /// this number or a later one. If the statement still runs, both answers
    /// are right, as they were with the mutex.
    pub(crate) fn has_changed_since(
        &self,
        table_id: u64,
        then: TrxMoment,
    ) -> bool {
        self.n_starts() != then.n_starts
            || self.n_changes.load(Ordering::Acquire) != then.n_changes
                && self.inner.lock().changed.last_change(table_id)
                    > then.n_changes
    }

    /// Counts the beginning and the end of each rollback, also of a partial
    /// one.
    pub(crate) fn n_undone(&self) -> u64 {
        self.n_undone.load(Ordering::Acquire)
    }

    /// Whether a version that this transaction has written, and that was there
    /// when [`Self::n_undone`] gave `n`, may be undone.
    pub(crate) fn has_undone_since(&self, n: u64) -> bool {
        // If it is odd, a rollback is running.
        self.n_undone() != n || n % 2 == 1
    }

    pub(crate) fn count_undone(&self) {
        self.n_undone.fetch_add(1, Ordering::AcqRel);
        self.changes.raise();
    }

    /// Whether another task runs a statement, or one still runs that was
    /// dropped. (For a caller that runs none itself.)
    pub(crate) fn runs_statement(&self) -> bool {
        // A dropped statement counts before it gives its turn back.
        self.turn.try_lock().is_err() || self.is_abandoned()
    }

    /// Whether a rollback to a savepoint would undo a change that is there
    /// now, or another task runs a statement, which can fail. (For a caller
    /// that runs none itself.)
    pub(crate) fn may_undo_a_part(&self) -> bool {
        if self.runs_statement() {
            return true;
        }
        let i = self.inner.lock();
        i.savepoints.iter().any(|s| s.savept.least_undo_no < i.undo_no)
    }

    /// `trx_savept_take`, for whoever has the turn.
    pub fn savept_take(&self) -> TrxSavept {
        TrxSavept { least_undo_no: self.get_undo_no() }
    }

    // -------------------------------------------------------------------
    // Undo logging.

    /// [`Self::get_id`], if nothing has to be written for that. `false`: the
    /// transaction may have an id now, but [`Self::get_id`] has to follow.
    pub(crate) fn try_get_id(&self) -> bool {
        let Ok(sys) = self.sys() else { return false };
        let mut inner = self.inner.lock();
        match self.id() {
            _ if inner.state != TrxState::Active => false,
            0 => !self.new_id(sys, &mut inner).1,
            id => sys.is_reserved(id),
        }
    }

    /// An undo record for a row of the table `changed` is on its page, which is
    /// still latched. `undo_no` is the next number.
    pub(super) fn written(
        &self,
        inner: &mut TrxInner,
        undo_no: UndoNo,
        changed: u64,
    ) {
        self.set_undo_no(inner, undo_no);
        inner.changed.add(changed);
        self.n_changes.store(inner.changed.n, Ordering::Release);
    }

    // -------------------------------------------------------------------
    // Commit and prepare.

    /// `trx_commit_off_kernel` (`ib_trx_commit`). Committing a transaction
    /// that is not started does nothing.
    pub async fn commit(&self) -> Result<(), DbErr> {
        self.commit_with_lsn().await.map(|_| ())
    }

    /// [`Trx::commit`], returning the commit LSN: the end LSN of the
    /// mini-transaction that made the changes committed. `None` if the
    /// transaction wrote nothing (or its pages are in memory and have no
    /// log).
    pub async fn commit_with_lsn(&self) -> Result<Option<Lsn>, DbErr> {
        let sys = self.sys()?;
        if !self.undo.lock().any() {
            if let Some(_id) = self.commit_without_changes(sys)? {
                probe!(TrxCommitted {
                    trx: _id,
                    lsn: None,
                    flush_mode: sys.flush_log_at_trx_commit()
                });
            }
            return Ok(None);
        }
        // So all tests meet both ways.
        #[cfg(all(test, innodb_shuttle))]
        if thread_rng().gen_bool(0.5)
            && let Some(lsn) = self.try_commit()
        {
            let lsn = lsn?;
            sys.io().commit_log_write(sys.flush_log_at_trx_commit()).await?;
            return Ok(Some(lsn));
        }
        probe!(CommitBegins { has_pages: false });
        let Committed { id, lsn, to_free } = loop {
            let step = |m: &mut EnvMtr<'_>| {
                let begun = self.inner.lock().begun()?;
                match begun {
                    Some(begun) => self.commit_step(m, begun),
                    None => Ok(Err(CommitStop::NotStarted)),
                }
            };
            match sys.io().step(step).await? {
                Ok(done) => break done,
                Err(CommitStop::NotStarted) => return Ok(None),
                Err(CommitStop::Ids(next)) => {
                    sys.flush_max_trx_id(next).await?;
                }
            }
        };
        if let Some((rseg, undo)) = to_free {
            // The transaction is committed, whatever happens to its log. The
            // next start frees it.
            if let Err(e) = trx_undo_insert_free(sys, &rseg, undo).await {
                tracing::error!(
                    "freeing the undo log of transaction {id}: {e}"
                );
            }
        }
        // ref: trx_commit_off_kernel: as srv_flush_log_at_trx_commit says
        // (0: nothing, the master task writes and flushes once a second;
        // 1: written and flushed up to the commit record; 2: only
        // written); as in 1.0.6 this happens after the locks are released.
        sys.io().commit_log_write(sys.flush_log_at_trx_commit()).await?;
        probe!(TrxCommitted {
            trx: id,
            lsn,
            flush_mode: sys.flush_log_at_trx_commit()
        });
        Ok(lsn)
    }

    /// The commit of a transaction that has no undo log. It changes no page, so
    /// it needs no mini-transaction, and there is nothing to wait for.
    /// Returns its id, or `None` if it hasn't started.
    fn commit_without_changes(
        &self,
        sys: &TrxSys,
    ) -> Result<Option<u64>, DbErr> {
        let Some(begun) = self.inner.lock().begun()? else {
            return Ok(None);
        };
        self.leave_list(sys, begun.no, None);
        Ok(Some(self.end_commit(sys)))
    }

    /// [`Self::commit_with_lsn`] up to the log write, if that takes no waiting
    /// and leaves nothing to do (`docs/design/commit-without-waiting.md`). The
    /// caller must then write the log. `None` if it isn't possible: then
    /// nothing has changed.
    pub(crate) fn try_commit(&self) -> Option<Result<Lsn, DbErr>> {
        #[cfg(test)]
        if is_planted(Plant::CommitsWait) {
            return None;
        }
        let sys = self.sys().ok()?;
        let stack = sys.io().pool_stack()?;
        let begun = {
            let inner = self.inner.lock();
            let is_plain = inner.state == TrxState::Active
                && inner.dict_operation == TrxDictOp::None
                && inner.ddl_tables.is_empty()
                && inner.dropped_indexes.is_empty()
                && inner.changed_tables.is_empty();
            if !is_plain || self.ddl_lock.lock().is_some() {
                return None;
            }
            inner.begun().ok()??
        };
        let mut m = EnvMtr::Pool(
            Mtr::with_env(&stack.pool, &stack.log, &stack.env).with_room(),
        );
        {
            let logs = self.undo.lock();
            if !logs.any() {
                return None;
            }
            // Another log for inserts would have to be freed.
            if let Some(undo) = &logs.insert_undo {
                let p =
                    undo_page(&mut m, undo.space, undo.hdr_page_no).ok()?;
                let rseg = sys.rseg(begun.rseg_id?)?.lock();
                if !trx_undo_will_be_cached(&p, &rseg, undo) {
                    return None;
                }
            }
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(row0shuttle_tests::SHORT_UNLOCKED_EARLY)
            && self.undo.lock().update_undo.is_some()
        {
            sys.lock_sys().release(TrxId(self.id()));
            shuttle_tests::let_others_run(100);
        }
        match self.commit_step(&mut m, begun) {
            Ok(Ok(done)) => match (done.lsn, done.to_free) {
                (Some(lsn), None) => Some(Ok(lsn)),
                _ => Some(Err(DbErr::Error)),
            },
            Err(Stop::Failed(e)) => {
                // As at the end of each step. If the engine has stopped, this
                // gives back the pages with half a change.
                let _ = m.commit_now();
                Some(Err(e))
            }
            Ok(Err(_)) | Err(_) => None,
        }
    }

    /// The commit up to the log write, without waiting. If it stops, nothing
    /// has changed.
    fn commit_step(
        &self,
        m: &mut EnvMtr<'_>,
        Begun { rseg_id, mut no }: Begun,
    ) -> Result<Result<Committed, CommitStop>, Stop> {
        let sys = self.sys()?;
        let id = self.id();
        let (mut insert, mut update) = {
            let logs = self.undo.lock();
            (logs.insert_undo.clone(), logs.update_undo.clone())
        };
        let mut to_free = None;
        #[cfg(all(test, innodb_shuttle))]
        let mut log_counted_late = false;
        let rseg = sys
            .rseg(rseg_id.ok_or(DbErr::Corruption)?)
            .ok_or(DbErr::Corruption)?;
        // All pages before the first change, in the same order. If one
        // can't be read or finds no frame, nothing has changed, and the
        // commit can be repeated.
        let latch_pages = |m: &mut EnvMtr<'_>| -> Result<(), Stop> {
            for undo in insert.iter().chain(&update) {
                m.try_page(undo.space, undo.hdr_page_no)?;
            }
            if update.is_some() {
                let RsegPages { space, page_no, .. } = rseg.lock().pages;
                let history =
                    FilAddr::new(page_no, TRX_RSEG + TRX_RSEG_HISTORY);
                let first = flst_get_first(m, space, history)?;
                if !first.is_null() {
                    m.try_page(space, first.page_no)?;
                }
            }
            Ok(())
        };
        #[cfg(test)]
        if update.is_some() && is_planted(Plant::NumberBeforePages) {
            let _ = sys.try_new_trx_no(&mut sys.state());
        }
        latch_pages(m)?;
        // From here on, nobody else sees the segment, so its history is in
        // the order of the numbers, and a commit that is in the log has
        // left the list when the segment is free
        // (`TrxSys::read_view_open_at_lsn`).
        #[cfg(all(test, innodb_shuttle))]
        let segment = rseg.clone();
        let mut rseg = rseg.lock();
        if update.is_some() {
            // Number and transaction list entry change together, as in
            // 1.0.6 under the kernel mutex: a read view opened before
            // this commit completes does not see the transaction, and
            // its `low_limit_no` must keep purge off the undo log.
            let mut st = sys.state();
            match sys.try_new_trx_no(&mut st) {
                Ok(new_no) => no = new_no,
                // Nobody has to wait for the segment during the write,
                // unlike in 1.0.6.
                Err(next) => return Ok(Err(CommitStop::Ids(next))),
            }
            if let Some(e) = st.trx_list.get_mut(&id) {
                e.no = no;
            }
        }
        #[cfg(all(test, innodb_shuttle))]
        if update.is_some() && bug_is_planted(shuttle_tests::LEFT_EARLY) {
            self.leave_list(sys, no, None);
            // Purge may want the segment or its pages, and then it
            // wouldn't look.
            drop(rseg);
            let nowhere = crate::innodb::innodb0types::PageId {
                space_id: u32::MAX,
                page_no: u32::MAX,
            };
            BtrIo::keep_only(m, 0, nowhere);
            shuttle_tests::let_others_run(400);
            while latch_pages(m).is_err() {
                BtrIo::keep_only(m, 0, nowhere);
                shuttle_tests::let_others_run(10);
            }
            rseg = segment.lock();
        }
        probe!(locked, CommitBegins { has_pages: true });
        // From here on the log can say that the transaction is committed, and
        // in memory it still seems active. If this panics between the two,
        // neither a rollback nor another commit may follow.
        let half_committed = sys.io().stop_on_panic("a commit panicked");
        // One mini-transaction, as trx_commit_off_kernel.
        let r = finish_logs(m, &mut rseg, &mut insert, &mut update, no);
        let r = r.map_err(Stop::unexpected);
        m.stop_after(&r);
        r?;
        let lsn = m.commit_now()?.map(|(_, end)| end);
        // Before the segment is free, and before the locks.
        // `docs/design/read-at-lsn.md` has the reasons for the order.
        if let Some(undo) = update {
            sys.add_to_history();
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::LOG_COUNTED_LATE) {
                log_counted_late = true;
                sys.shared.rseg_history_len.fetch_sub(1, Ordering::Relaxed);
            }
            rseg.update_undo_list.retain(|&i| i != undo.id);
            if undo.state == TrxUndoState::Cached {
                rseg.update_undo_cached.insert(0, undo);
            }
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(row0shuttle_tests::UNLOCKED_EARLY) {
            sys.lock_sys().release(TrxId(id));
            shuttle_tests::let_others_run(100);
        }
        #[cfg(all(test, innodb_shuttle))]
        let mut rseg = match bug_is_planted(shuttle_tests::LEFT_LATE) {
            true => {
                let mutex = sys.rseg(rseg.id).ok_or(DbErr::Corruption)?;
                drop(rseg);
                shuttle_tests::let_others_run(100);
                mutex.lock()
            }
            false => rseg,
        };
        self.leave_list(sys, no, lsn);
        match insert {
            Some(undo) if undo.state == TrxUndoState::Cached => {
                rseg.insert_undo_list.retain(|&i| i != undo.id);
                rseg.insert_undo_cached.insert(0, undo);
            }
            Some(undo) => {
                let id = rseg.id;
                let rseg = sys.rseg(id).ok_or(DbErr::Corruption)?;
                to_free = Some((rseg.clone(), undo));
            }
            None => {}
        }
        drop(rseg);
        #[cfg(all(test, innodb_shuttle))]
        if log_counted_late {
            shuttle_tests::let_others_run(100);
            sys.shared.rseg_history_len.fetch_add(1, Ordering::Relaxed);
        }
        let id = self.end_commit(sys);
        drop(half_committed);
        Ok(Ok(Committed { id, lsn, to_free }))
    }

    /// The end of a commit, after the transaction has left the list: gives back
    /// what it holds. Returns its id.
    fn end_commit(&self, sys: &TrxSys) -> u64 {
        let id = self.id();
        // Others see what a DDL has done from here on. Whoever wants one of
        // its tables waits for the locks until they are released. A dropped
        // index is freed only after the caller has queued it, and the next DDL
        // waits for the DDL lock. The tests with Shuttle wait for that.
        #[cfg(all(test, innodb_shuttle))]
        if self.ddl_lock().is_some() && thread_rng().gen_bool(0.5) {
            shuttle_tests::let_others_run(1_000);
        }
        self.has_ended.store(true, Ordering::Release);
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::VIEW_CLOSED_EARLY) {
            self.close_read_view();
            shuttle_tests::let_others_run(20);
        }
        if id != 0 {
            // lock_release_off_kernel; no trx latch is held.
            sys.lock_sys().release(TrxId(id));
        }
        self.reset();
        // Not before the changes can be seen: the next DDL must find them.
        *self.ddl_lock.lock() = None;
        id
    }

    /// The end of a commit: the read view is closed, and the transaction can
    /// start again. For others that is one step.
    fn reset(&self) {
        #[cfg(all(test, innodb_shuttle))]
        let mut late = None;
        let scans = {
            let mut undo = self.undo.lock();
            let mut inner = self.inner.lock();
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::VIEW_CLOSED_LATE) {
                late = inner.read_view.take();
            }
            drop(inner.read_view.take());
            *undo = TrxUndoLogs::default();
            inner.savepoints.clear();
            inner.state = TrxState::NotStarted;
            inner.rseg_id = None;
            self.set_undo_no(&mut inner, 0);
            inner.last_sql_stat_start = TrxSavept::default();
            inner.dict_operation = TrxDictOp::None;
            inner.table_id = 0;
            let ddl = std::mem::take(&mut inner.ddl_tables);
            let changed = ddl.iter().filter(|t| t.hidden).map(|t| t.table_id);
            inner.changed_tables.extend(changed);
            let dropped = ddl.into_iter().flat_map(|t| t.dropped);
            inner.dropped_indexes.extend(dropped);
            std::mem::take(&mut inner.scans)
        };
        #[cfg(all(test, innodb_shuttle))]
        if late.is_some() {
            shuttle_tests::let_others_run(20);
            drop(late);
        }
        for pages in scans.iter().filter_map(Weak::upgrade) {
            let own = pages.lock().take();
            drop(own);
        }
    }

    /// The transaction is committed: its changes become visible, and it holds
    /// no implicit locks any more. All of that is one step for the others.
    pub(crate) fn leave_list(
        &self,
        sys: &TrxSys,
        no: u64,
        commit_lsn: Option<Lsn>,
    ) {
        let mut inner = self.inner.lock();
        inner.no = no;
        inner.state = TrxState::CommittedInMemory;
        inner.is_recovered = false;
        // From here on it gets no id any more.
        let id = self.id();
        if id == 0 {
            return;
        }
        let mut st = sys.state();
        if let Some(lsn) = commit_lsn {
            st.log_commit(CommitEntry { lsn, trx_id: id, trx_no: no });
        }
        sys.leave_trx_list(&mut st, id);
        #[cfg(all(test, innodb_shuttle))]
        let mut st = if bug_is_planted(shuttle_tests::COUNTED_LATE) {
            drop(st);
            shuttle_tests::let_others_run(100);
            sys.state()
        } else {
            st
        };
        sys.shared.views.trx_has_ended(&mut st);
    }

    /// Closes the read view of the transaction (at commit).
    pub(crate) fn close_read_view(&self) {
        let h = self.inner.lock().read_view.take();
        drop(h);
    }

    /// Changes the headers of the undo logs with `f`, that of the inserts first,
    /// in one mini-transaction.
    async fn change_headers(
        &self,
        f: impl Fn(&mut EnvMtr<'_>, &mut TrxUndo) -> Result<(), Stop> + Send,
    ) -> Result<(), DbErr> {
        self.sys()?
            .io()
            .step(|m| {
                let mut logs = self.undo.lock();
                let logs = &mut *logs;
                // Before the first change, as in a commit.
                for undo in logs.insert_undo.iter().chain(&logs.update_undo) {
                    m.try_page(undo.space, undo.hdr_page_no)?;
                }
                let undo = [&mut logs.insert_undo, &mut logs.update_undo];
                for undo in undo.into_iter().flatten() {
                    f(m, undo)?;
                }
                Ok(())
            })
            .await
    }

    /// `trx_prepare_off_kernel`: marks the undo logs prepared with the
    /// transaction's XID.
    pub async fn prepare(&self, xid: Xid) -> Result<(), DbErr> {
        let sys = self.sys()?.clone();
        self.get_id().await?;
        let wrote = self.undo.lock().any();
        {
            let mut inner = self.inner.lock();
            if inner.state != TrxState::Active {
                return Err(DbErr::Error);
            }
            // In 1.0.6 the XID is written at TRX_UNDO_XA_FORMAT even when
            // the header has no XID space (support_xa is FALSE in the
            // embedded build), overwriting the first undo record; refuse
            // instead.
            if !inner.support_xa && wrote {
                return Err(DbErr::Error);
            }
            inner.xid = xid;
        }
        if wrote {
            self.change_headers(|m, undo| {
                trx_undo_set_state_at_prepare(m, undo, xid)
            })
            .await?;
            // ref: trx_prepare_off_kernel: the prepare is made durable as
            // srv_flush_log_at_trx_commit says, as a commit.
            sys.io().commit_log_write(sys.flush_log_at_trx_commit()).await?;
        }
        self.inner.lock().state = TrxState::Prepared;
        if let Some(e) = sys.state().trx_list.get_mut(&self.id()) {
            e.state = TrxState::Prepared;
        }
        Ok(())
    }

    /// Before a prepared transaction is rolled back, it becomes active again,
    /// also in its undo logs. Otherwise somebody could commit the rest of it
    /// after a crash in the rollback.
    pub(crate) async fn unprepare(&self) -> Result<(), DbErr> {
        let sys = self.sys()?.clone();
        let is_prepared = {
            let logs = self.undo.lock();
            let mut undo = logs.insert_undo.iter().chain(&logs.update_undo);
            undo.any(|u| u.state == TrxUndoState::Prepared)
        };
        #[cfg(test)]
        let is_prepared =
            is_prepared && !is_planted(Plant::RollbackStaysPrepared);
        if is_prepared {
            self.change_headers(|m, undo| trx_undo_set_active(m, undo))
                .await?;
        }
        self.inner.lock().state = TrxState::Active;
        if let Some(e) = sys.state().trx_list.get_mut(&self.id()) {
            e.state = TrxState::Active;
        }
        Ok(())
    }

    /// `trx_cleanup_at_db_startup`: finishes the cleanup of a recovered
    /// transaction that had committed (`COMMITTED_IN_MEMORY`).
    pub(crate) async fn cleanup_at_db_startup(&self) -> Result<(), DbErr> {
        let sys = self.sys()?.clone();
        let logs = std::mem::take(&mut *self.undo.lock());
        let rseg_id = self.inner.lock().rseg_id;
        if let Some(undo) = logs.insert_undo {
            let rseg = sys
                .rseg(rseg_id.ok_or(DbErr::Corruption)?)
                .ok_or(DbErr::Corruption)?
                .clone();
            trx_undo_insert_free(&sys, &rseg, undo).await?;
        }
        // The update undo log is already in the history list.
        if let Some(undo) = logs.update_undo
            && let Some(r) = rseg_id.and_then(|r| sys.rseg(r))
        {
            r.lock().update_undo_list.retain(|&i| i != undo.id);
        }
        let mut inner = self.inner.lock();
        inner.state = TrxState::NotStarted;
        inner.rseg_id = None;
        self.set_undo_no(&mut inner, 0);
        inner.last_sql_stat_start = TrxSavept::default();
        sys.leave_trx_list(&mut sys.state(), self.id());
        Ok(())
    }

    // -------------------------------------------------------------------
    // Legacy accessors used by the old B-tree / query code.

    /// Sets the lock the transaction waits for.
    pub fn set_wait_lock(&self, lock_id: Option<LockId>) {
        self.inner.lock().wait_lock = lock_id;
    }

    /// The lock the transaction waits for.
    pub fn get_wait_lock(&self) -> Option<LockId> {
        self.inner.lock().wait_lock
    }

    /// The query-thread state.
    pub fn trx_get_que_state(&self) -> TrxQueState {
        self.inner.lock().que_state.clone()
    }

    /// Sets the query-thread state.
    pub fn trx_set_que_state(&self, state: TrxQueState) {
        self.inner.lock().que_state = state;
    }

    /// The deadlock mark.
    pub fn trx_is_deadlock_mark(&self) -> bool {
        self.inner.lock().deadlock_mark
    }

    /// Sets the deadlock mark.
    pub fn trx_set_deadlock_mark(&self, deadlock_mark: bool) {
        self.inner.lock().deadlock_mark = deadlock_mark;
    }

    /// Legacy: records a lock as held. Adding a held lock panics.
    pub fn add_lock(&self, lock_id: LockId) {
        assert!(self.inner.lock().trx_locks.insert(lock_id));
    }

    /// Legacy: forgets a held lock. Removing a lock not held panics.
    pub fn remove_lock(&self, lock_id: LockId) {
        assert!(self.inner.lock().trx_locks.remove(&lock_id));
    }

    /// `trx_end_lock_wait`: the transaction must be waiting for a lock.
    pub fn end_lock_wait(&self) {
        let mut i = self.inner.lock();
        assert!(i.que_state == TrxQueState::TrxQueLockWait);
        i.que_state = TrxQueState::TrxQueRunning;
    }
}

/// What a commit has done ([`Trx::commit_step`]).
struct Committed {
    id: u64,
    /// The end LSN of the mini-transaction.
    lsn: Option<Lsn>,
    /// The insert undo log, if its segment isn't cached.
    to_free: Option<(RsegMutex, TrxUndo)>,
}

/// Why a commit hasn't done anything, besides [`Stop`].
enum CommitStop {
    NotStarted,
    /// [`TrxSys::flush_max_trx_id`] has to run first, with this id.
    Ids(u64),
}

/// The changes of the undo logs in a commit with the number `no`. The caller
/// has latched all pages.
fn finish_logs(
    m: &mut EnvMtr<'_>,
    rseg: &mut TrxRseg,
    insert: &mut Option<TrxUndo>,
    update: &mut Option<TrxUndo>,
    no: u64,
) -> Result<(), Stop> {
    if let Some(undo) = insert {
        trx_undo_set_state_at_finish(m, rseg, undo)?;
    }
    if let Some(undo) = update {
        trx_undo_set_state_at_finish(m, rseg, undo)?;
        // trx_undo_update_cleanup
        trx_purge_add_update_undo_to_history(m, rseg, undo, no)?;
    }
    Ok(())
}

/// `trx_undo_insert_cleanup`: frees the insert undo log of a finished
/// transaction, whose segment isn't cached. A log can be so large that freeing
/// it doesn't fit into one mini-transaction, so there is one for each step.
async fn trx_undo_insert_free(
    sys: &TrxSys,
    rseg: &RsegMutex,
    undo: TrxUndo,
) -> Result<(), DbErr> {
    if undo.state != TrxUndoState::ToFree {
        return Err(DbErr::Corruption);
    }
    let pages = rseg.lock().pages;
    let step = |m: &mut EnvMtr<'_>| {
        let finished = ahead!(m, trx_undo_seg_free_step(m, &pages, &undo))?;
        if finished {
            // Before the slot can be used again.
            let mut rseg = rseg.lock();
            rseg.insert_undo_list.retain(|&i| i != undo.id);
            rseg.curr_size -= undo.size;
        }
        Ok(finished)
    };
    while !sys.io().step(step).await? {}
    Ok(())
}

/// The transaction system for the transactions of clients. Each of them keeps
/// it, and all threads would wait for one counter if each cloned it. So there
/// is a handle for each slot of threads ([`thread_slot`]), at which its
/// transactions count.
pub(crate) struct ClientTrxSys(Vec<Arc<CachePadded<TrxSys>>>);

impl ClientTrxSys {
    pub(crate) fn new(sys: &TrxSys) -> Self {
        let handle = |_| Arc::new(CachePadded(sys.clone()));
        ClientTrxSys((0..N_THREAD_SLOTS).map(handle).collect())
    }

    /// [`TrxSys::trx_allocate`].
    pub(crate) fn trx_allocate(&self) -> Arc<Trx> {
        Arc::new(Trx::with_sys(Some(self.0[thread_slot()].clone())))
    }
}

impl TrxSys {
    /// `trx_allocate_for_client`: a new, not started transaction.
    pub fn trx_allocate(&self) -> Arc<Trx> {
        let sys = Arc::new(CachePadded(self.clone()));
        Arc::new(Trx::with_sys(Some(sys)))
    }

    /// `ib_trx_begin`: a new transaction, started with isolation level
    /// `level`.
    pub async fn trx_begin(
        &self,
        level: IsolationLevel,
    ) -> Result<Arc<Trx>, DbErr> {
        let trx = self.trx_allocate();
        trx.set_isolation_level(level);
        if let Err(e) = trx.start().await {
            // It may be active already, and nobody else could end it.
            let _ = trx.commit().await;
            return Err(e);
        }
        Ok(trx)
    }

    /// The state of the transaction list (for tests and diagnostics).
    pub fn trx_list(&self) -> Vec<(u64, TrxListEntry)> {
        self.state().trx_list.iter().map(|(k, v)| (*k, *v)).collect()
    }
}

/// `trx_lists_init_at_db_start`: recreates the transactions whose undo
/// logs were found in the rollback segments, and puts them in the
/// transaction list.
pub(crate) async fn trx_lists_init_at_db_start(
    sys: &TrxSys,
    recovered: Vec<(usize, RecoveredUndo)>,
) -> Vec<Arc<Trx>> {
    let mut trxs: Vec<Arc<Trx>> = Vec::new();
    let new_trx = |rseg_id: usize, undo: &TrxUndo, xid: Xid| -> Arc<Trx> {
        let trx = sys.trx_allocate();
        trx.id.store(undo.trx_id, Ordering::Release);
        {
            let mut i = trx.inner.lock();
            i.is_recovered = true;
            i.xid = xid;
            i.rseg_id = Some(rseg_id);
            match undo.state {
                TrxUndoState::Active => {
                    i.state = TrxState::Active;
                    i.no = u64::MAX;
                }
                // Nobody is there to decide.
                TrxUndoState::Prepared
                    if sys.forces(RecoveryLevel::IgnoreCorrupt) =>
                {
                    i.state = TrxState::Active;
                    i.no = u64::MAX;
                }
                TrxUndoState::Prepared => {
                    i.state = TrxState::Prepared;
                    i.no = undo.trx_id;
                }
                _ => {
                    i.state = TrxState::CommittedInMemory;
                    i.no = undo.trx_id;
                }
            }
        }
        trx
    };
    // Either log can have the mark. The table id of the update undo log is
    // taken last and wins: a DROP writes only there, and its table needs
    // the clean-up.
    let take_mark = |i: &mut TrxInner, undo: &TrxUndo| {
        if undo.dict_operation {
            i.dict_operation = TrxDictOp::Table;
            if undo.table_id != 0 {
                i.table_id = undo.table_id;
            }
        }
    };
    for (rseg_id, rec) in recovered {
        for (undo, xid) in rec.insert {
            let trx = new_trx(rseg_id, &undo, xid);
            {
                let mut i = trx.inner.lock();
                take_mark(&mut i, &undo);
                if !undo.empty {
                    let n = undo.top_undo_no + 1;
                    trx.set_undo_no(&mut i, n);
                }
            }
            {
                let mut logs = trx.undo.lock();
                logs.insert_undo = Some(undo);
                logs.inserts_can_be_cut = true;
            }
            trxs.push(trx);
        }
        for (undo, xid) in rec.update {
            let trx = match trxs.iter().find(|t| t.id() == undo.trx_id) {
                Some(t) => t.clone(),
                None => {
                    let t = new_trx(rseg_id, &undo, xid);
                    trxs.push(t.clone());
                    t
                }
            };
            {
                let mut i = trx.inner.lock();
                take_mark(&mut i, &undo);
                if !undo.empty && undo.top_undo_no >= i.undo_no {
                    let n = undo.top_undo_no + 1;
                    trx.set_undo_no(&mut i, n);
                }
            }
            trx.undo.lock().update_undo = Some(undo);
        }
    }
    let mut st = sys.state();
    for t in &trxs {
        let i = t.inner.lock();
        st.trx_list.insert(t.id(), TrxListEntry { no: i.no, state: i.state });
    }
    trxs.sort_by_key(|t| std::cmp::Reverse(t.id()));
    trxs
}
