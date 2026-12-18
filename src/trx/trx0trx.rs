//! The transaction object (`trx/trx0trx.c`, `include/trx0trx.h`).
//!
//! A [`Trx`] is created by [`TrxSys::trx_allocate`] (or started at once
//! with [`TrxSys::trx_begin`]) and shared as `Arc<Trx>`. It implements
//! [`LockTrx`](crate::lock::lock0trx::LockTrx), so the lock system can hold
//! it directly.
//!
//! # Lifecycle (1.0.6 semantics)
//!
//! * [`Trx::start`] (`trx_start_low`) assigns the id from the trx system
//!   counter, a rollback segment (round robin) and puts the transaction in
//!   the transaction list.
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
//! The order is: the transaction's own mutex (the reference's
//! `undo_mutex`), a rollback segment mutex, the trx system mutex, the page
//! source ([`SharedIo`](crate::trx::trx0sys::SharedIo)). The lock system is
//! never called with any of them held. [`LockTrx`] reads only atomics, so
//! the lock system can call it under its own mutex.

use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU64, Ordering},
};

use parking_lot::{Mutex, MutexGuard};

use crate::{
    innodb::innodb0types::{DbErr, TrxId},
    lock::{lock0trx::IsolationLevel, lock0types::LockId},
    trx::{
        trx0purge::trx_purge_add_update_undo_to_history,
        trx0rec::{
            ExtPrefix, ModifyOp, ModifyRec, RollPtr, UndoField,
            trx_undo_page_report_insert, trx_undo_page_report_modify,
        },
        trx0rseg::{RecoveredUndo, TrxRseg},
        trx0sys::{TrxListEntry, TrxSys},
        trx0types::{TrxDictOp, TrxQueState, TrxSavept, TrxState, UndoNo},
        trx0undo::{
            TrxUndo, TrxUndoState, TrxUndoType, Xid, trx_undo_create,
            trx_undo_mark_as_dict_operation, trx_undo_report,
            trx_undo_reuse_cached, trx_undo_seg_free,
            trx_undo_set_state_at_finish, trx_undo_set_state_at_prepare,
        },
    },
};

/// A named savepoint (`trx_named_savept_t`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedSavepoint {
    /// The name (any bytes).
    pub name: Vec<u8>,
    /// Where to roll back to.
    pub savept: TrxSavept,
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
    /// The insert undo log, once assigned.
    pub insert_undo: Option<TrxUndo>,
    /// The update undo log, once assigned.
    pub update_undo: Option<TrxUndo>,
    /// Named savepoints, oldest first.
    pub savepoints: Vec<NamedSavepoint>,
    /// `dict_operation`.
    pub dict_operation: TrxDictOp,
    /// `table_id` of a `TRX_DICT_OP_TABLE` transaction.
    pub table_id: u64,
    /// `support_xa`: reserve the XID space in undo log headers. Off, as in
    /// the 1.0.6 embedded API.
    pub support_xa: bool,
    /// The XA identifier.
    pub xid: Xid,
    /// Recovered from undo logs at startup.
    pub is_recovered: bool,
    /// Undo pages emptied since the last truncation during a rollback.
    pub pages_undone: u32,
    /// Legacy query-thread state of the old B-tree code.
    pub que_state: TrxQueState,
    /// Legacy: the lock this transaction waits for.
    pub wait_lock: Option<LockId>,
    /// Legacy deadlock mark.
    pub deadlock_mark: bool,
    /// The consistent read view (`trx->read_view`).
    pub read_view: Option<crate::read::read0read::ReadViewHandle>,
    /// Legacy: locks of the old lock table code.
    pub trx_locks: std::collections::HashSet<LockId>,
}

/// A transaction (`trx_t`).
pub struct Trx {
    sys: Option<TrxSys>,
    /// `trx->id`, readable without the mutex (for the lock system).
    id: AtomicU64,
    /// Mirror of `undo_no` for [`LockTrx::undo_no`].
    undo_no: AtomicU64,
    /// [`IsolationLevel`] as a `u8`.
    isolation: AtomicU8,
    inner: Mutex<TrxInner>,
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

    fn with_sys(sys: Option<TrxSys>) -> Self {
        Trx {
            sys,
            id: AtomicU64::new(0),
            undo_no: AtomicU64::new(0),
            isolation: AtomicU8::new(iso_to_u8(
                IsolationLevel::RepeatableRead,
            )),
            inner: Mutex::new(TrxInner {
                no: u64::MAX,
                ..TrxInner::default()
            }),
        }
    }

    fn sys(&self) -> Result<&TrxSys, DbErr> {
        self.sys.as_ref().ok_or(DbErr::Error)
    }

    pub(crate) fn sys_handle(&self) -> Result<&TrxSys, DbErr> {
        self.sys()
    }

    pub(crate) fn set_undo_no_pub(&self, inner: &mut TrxInner, v: UndoNo) {
        self.set_undo_no(inner, v);
    }

    /// The transaction's mutex and the fields it protects.
    pub fn lock_inner(&self) -> MutexGuard<'_, TrxInner> {
        self.inner.lock()
    }

    /// `trx->id` (0 until started).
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

    /// `trx->undo_no`.
    pub fn get_undo_no(&self) -> UndoNo {
        self.undo_no.load(Ordering::Acquire)
    }

    fn set_undo_no(&self, inner: &mut TrxInner, v: UndoNo) {
        inner.undo_no = v;
        self.undo_no.store(v, Ordering::Release);
    }

    /// `trx->isolation_level`.
    pub fn isolation_level(&self) -> IsolationLevel {
        iso_from_u8(self.isolation.load(Ordering::Relaxed))
    }

    /// Sets the isolation level (`ib_trx_begin` / `ib_trx_start`).
    pub fn set_isolation_level(&self, level: IsolationLevel) {
        self.isolation.store(iso_to_u8(level), Ordering::Relaxed);
    }

    /// `trx->support_xa`: reserve XID space in the undo log headers so
    /// that the transaction can be prepared. Set before the first change.
    pub fn set_support_xa(&self, on: bool) {
        self.inner.lock().support_xa = on;
    }

    /// `trx_set_dict_operation`: marks the transaction as a dictionary
    /// operation; with [`TrxDictOp::Table`], `table_id` is dropped if the
    /// transaction is rolled back at recovery.
    pub fn set_dict_operation(&self, op: TrxDictOp, table_id: u64) {
        let mut i = self.inner.lock();
        i.dict_operation = op;
        i.table_id = table_id;
    }

    /// `trx_start` (`trx_start_low` with automatic rollback segment
    /// choice). Starting an active transaction is an error.
    pub fn start(&self) -> Result<(), DbErr> {
        let sys = self.sys()?;
        let mut inner = self.inner.lock();
        if inner.state != TrxState::NotStarted {
            return Err(DbErr::Error);
        }
        let mut st = sys.state();
        let rseg_id = sys.assign_rseg(&mut st);
        let id = sys.new_trx_id_low(&mut st)?;
        self.id.store(id, Ordering::Release);
        inner.no = u64::MAX;
        inner.rseg_id = Some(rseg_id);
        inner.state = TrxState::Active;
        st.trx_list.insert(
            id,
            TrxListEntry { no: u64::MAX, state: TrxState::Active },
        );
        Ok(())
    }

    /// `trx_start_if_not_started`.
    pub fn start_if_not_started(&self) -> Result<(), DbErr> {
        if self.state() == TrxState::NotStarted {
            self.start()?;
        }
        Ok(())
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

    /// `trx_savept_take`.
    pub fn savept_take(&self) -> TrxSavept {
        TrxSavept { least_undo_no: self.inner.lock().undo_no }
    }

    // -------------------------------------------------------------------
    // Undo logging.

    /// `trx_undo_assign_undo`: gets an undo log of `undo_type` for the
    /// transaction, reusing a cached segment if there is one.
    fn assign_undo(
        &self,
        inner: &mut TrxInner,
        rseg: &mut TrxRseg,
        io: &mut (dyn crate::fsp::fsp0io::FspIo + Send),
        undo_type: TrxUndoType,
    ) -> Result<(), DbErr> {
        let trx_id = self.id();
        let mut undo = match trx_undo_reuse_cached(
            io,
            rseg,
            undo_type,
            trx_id,
            inner.xid,
            inner.support_xa,
        )? {
            Some(u) => u,
            None => trx_undo_create(
                io,
                rseg,
                undo_type,
                trx_id,
                inner.xid,
                inner.support_xa,
            )?,
        };
        match inner.dict_operation {
            TrxDictOp::None => {}
            TrxDictOp::Index => {
                trx_undo_mark_as_dict_operation(io, &mut undo, 0)?
            }
            TrxDictOp::Table => {
                trx_undo_mark_as_dict_operation(io, &mut undo, inner.table_id)?
            }
        }
        match undo_type {
            TrxUndoType::Insert => {
                rseg.insert_undo_list.insert(0, undo.id);
                inner.insert_undo = Some(undo);
            }
            TrxUndoType::Update => {
                rseg.update_undo_list.insert(0, undo.id);
                inner.update_undo = Some(undo);
            }
        }
        Ok(())
    }

    /// `trx_undo_report_row_operation` for either kind of record.
    fn report<W>(
        &self,
        undo_type: TrxUndoType,
        mut write: W,
    ) -> Result<RollPtr, DbErr>
    where
        W: FnMut(&mut [u8], u64) -> Result<Option<(usize, bool)>, DbErr>,
    {
        let sys = self.sys()?;
        let mut inner = self.inner.lock();
        if inner.state != TrxState::Active {
            return Err(DbErr::Error);
        }
        let rseg = sys
            .rseg(inner.rseg_id.ok_or(DbErr::Error)?)
            .ok_or(DbErr::Corruption)?;
        let mut rseg = rseg.lock();
        let mut io = sys.io().lock();
        let slot = match undo_type {
            TrxUndoType::Insert => inner.insert_undo.is_none(),
            TrxUndoType::Update => inner.update_undo.is_none(),
        };
        if slot {
            self.assign_undo(&mut inner, &mut rseg, &mut *io, undo_type)?;
        }
        let inner = &mut *inner;
        let mut undo_no = inner.undo_no;
        let undo = match undo_type {
            TrxUndoType::Insert => inner.insert_undo.as_mut(),
            TrxUndoType::Update => inner.update_undo.as_mut(),
        }
        .ok_or(DbErr::Corruption)?;
        let mut del_marks = false;
        let r = trx_undo_report(
            &mut *io,
            &mut rseg,
            undo,
            &mut undo_no,
            |page, no| {
                Ok(write(page, no)?.map(|(off, dm)| {
                    del_marks |= dm;
                    off
                }))
            },
        );
        if del_marks {
            undo.del_marks = true;
        }
        let roll_ptr = r?;
        self.set_undo_no(inner, undo_no);
        Ok(roll_ptr)
    }

    /// Writes the insert undo record of a clustered index entry whose
    /// unique key fields (`dict_index_get_n_unique`) are `key`, and returns
    /// its roll pointer (`trx_undo_report_row_operation` with
    /// `TRX_UNDO_INSERT_OP`).
    pub fn report_insert(
        &self,
        table_id: u64,
        key: &[UndoField<'_>],
    ) -> Result<RollPtr, DbErr> {
        self.report(TrxUndoType::Insert, |page, undo_no| {
            Ok(trx_undo_page_report_insert(page, undo_no, table_id, key)?
                .map(|o| (o, false)))
        })
    }

    /// Writes the update undo record of an update or delete mark of the
    /// clustered index record `rec` and returns its roll pointer
    /// (`trx_undo_report_row_operation` with `TRX_UNDO_MODIFY_OP`).
    pub fn report_modify(
        &self,
        table_id: u64,
        rec: &ModifyRec<'_>,
        op: ModifyOp<'_>,
        cmpl_info: u8,
        ext: &mut dyn ExtPrefix,
    ) -> Result<RollPtr, DbErr> {
        let trx_id = self.id();
        self.report(TrxUndoType::Update, |page, undo_no| {
            Ok(trx_undo_page_report_modify(
                page, trx_id, undo_no, table_id, rec, op, cmpl_info, ext,
            )?
            .map(|r| (r.offset, r.del_marks)))
        })
    }

    // -------------------------------------------------------------------
    // Commit and prepare.

    /// `trx_commit_off_kernel` (`ib_trx_commit`). Committing a transaction
    /// that is not started does nothing.
    pub fn commit(&self) -> Result<(), DbErr> {
        let sys = self.sys()?.clone();
        let id = self.id();
        {
            let mut inner = self.inner.lock();
            match inner.state {
                TrxState::NotStarted => return Ok(()),
                TrxState::Active | TrxState::Prepared => {}
                TrxState::CommittedInMemory => return Err(DbErr::Error),
            }
            let mut no = inner.no;
            if inner.insert_undo.is_some() || inner.update_undo.is_some() {
                let rseg = sys
                    .rseg(inner.rseg_id.ok_or(DbErr::Corruption)?)
                    .ok_or(DbErr::Corruption)?
                    .clone();
                let mut rseg = rseg.lock();
                if let Some(u) = inner.insert_undo.as_mut() {
                    let mut io = sys.io().lock();
                    trx_undo_set_state_at_finish(&mut *io, &rseg, u)?;
                }
                if let Some(mut undo) = inner.update_undo.take() {
                    no = {
                        let mut st = sys.state();
                        sys.new_trx_id_low(&mut st)?
                    };
                    {
                        let mut io = sys.io().lock();
                        trx_undo_set_state_at_finish(
                            &mut *io, &rseg, &mut undo,
                        )?;
                        // trx_undo_update_cleanup
                        trx_purge_add_update_undo_to_history(
                            &mut *io, &mut rseg, &undo, no,
                        )?;
                    }
                    sys.state().rseg_history_len += 1;
                    rseg.update_undo_list.retain(|&i| i != undo.id);
                    if undo.state == TrxUndoState::Cached {
                        rseg.update_undo_cached.insert(0, undo);
                    }
                }
            }
            inner.no = no;
            inner.state = TrxState::CommittedInMemory;
            inner.is_recovered = false;
            let mut st = sys.state();
            if let Some(e) = st.trx_list.get_mut(&id) {
                e.state = TrxState::CommittedInMemory;
                e.no = no;
            }
        }
        // lock_release_off_kernel; no trx latch is held.
        sys.lock_sys().release(TrxId(id));
        self.close_read_view();

        let mut inner = self.inner.lock();
        if let Some(undo) = inner.insert_undo.take() {
            let rseg = sys
                .rseg(inner.rseg_id.ok_or(DbErr::Corruption)?)
                .ok_or(DbErr::Corruption)?
                .clone();
            trx_undo_insert_cleanup(&sys, &mut rseg.lock(), undo)?;
        }
        inner.savepoints.clear();
        inner.state = TrxState::NotStarted;
        inner.rseg_id = None;
        self.set_undo_no(&mut inner, 0);
        inner.last_sql_stat_start = TrxSavept::default();
        inner.pages_undone = 0;
        sys.state().trx_list.remove(&id);
        Ok(())
    }

    /// Closes the read view of the transaction (at commit).
    fn close_read_view(&self) {
        let h = self.inner.lock().read_view.take();
        drop(h);
    }

    /// `trx_prepare_off_kernel`: marks the undo logs prepared with the
    /// transaction's XID.
    pub fn prepare(&self, xid: Xid) -> Result<(), DbErr> {
        let sys = self.sys()?.clone();
        let mut inner = self.inner.lock();
        if inner.state != TrxState::Active {
            return Err(DbErr::Error);
        }
        // In 1.0.6 the XID is written at TRX_UNDO_XA_FORMAT even when the
        // header has no XID space (support_xa is FALSE in the embedded
        // build), overwriting the first undo record; refuse instead.
        if !inner.support_xa
            && (inner.insert_undo.is_some() || inner.update_undo.is_some())
        {
            return Err(DbErr::Error);
        }
        inner.xid = xid;
        if inner.insert_undo.is_some() || inner.update_undo.is_some() {
            let rseg = sys
                .rseg(inner.rseg_id.ok_or(DbErr::Corruption)?)
                .ok_or(DbErr::Corruption)?;
            let _rseg = rseg.lock();
            let mut io = sys.io().lock();
            if let Some(u) = inner.insert_undo.as_mut() {
                trx_undo_set_state_at_prepare(&mut *io, u, xid)?;
            }
            if let Some(u) = inner.update_undo.as_mut() {
                trx_undo_set_state_at_prepare(&mut *io, u, xid)?;
            }
        }
        inner.state = TrxState::Prepared;
        if let Some(e) = sys.state().trx_list.get_mut(&self.id()) {
            e.state = TrxState::Prepared;
        }
        Ok(())
    }

    /// `trx_cleanup_at_db_startup`: finishes the cleanup of a recovered
    /// transaction that had committed (`COMMITTED_IN_MEMORY`).
    pub(crate) fn cleanup_at_db_startup(&self) -> Result<(), DbErr> {
        let sys = self.sys()?.clone();
        let mut inner = self.inner.lock();
        if let Some(undo) = inner.insert_undo.take() {
            let rseg = sys
                .rseg(inner.rseg_id.ok_or(DbErr::Corruption)?)
                .ok_or(DbErr::Corruption)?
                .clone();
            trx_undo_insert_cleanup(&sys, &mut rseg.lock(), undo)?;
        }
        // The update undo log is already in the history list.
        if let Some(undo) = inner.update_undo.take()
            && let Some(r) = inner.rseg_id.and_then(|r| sys.rseg(r))
        {
            r.lock().update_undo_list.retain(|&i| i != undo.id);
        }
        inner.state = TrxState::NotStarted;
        inner.rseg_id = None;
        self.set_undo_no(&mut inner, 0);
        inner.last_sql_stat_start = TrxSavept::default();
        sys.state().trx_list.remove(&self.id());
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

/// `trx_undo_insert_cleanup`: caches or frees the insert undo log of a
/// finished transaction.
pub(crate) fn trx_undo_insert_cleanup(
    sys: &TrxSys,
    rseg: &mut TrxRseg,
    undo: TrxUndo,
) -> Result<(), DbErr> {
    rseg.insert_undo_list.retain(|&i| i != undo.id);
    if undo.state == TrxUndoState::Cached {
        rseg.insert_undo_cached.insert(0, undo);
    } else {
        if undo.state != TrxUndoState::ToFree {
            return Err(DbErr::Corruption);
        }
        trx_undo_seg_free(&mut *sys.io().lock(), rseg, &undo)?;
        rseg.curr_size -= undo.size;
    }
    Ok(())
}

impl TrxSys {
    /// `trx_allocate_for_client`: a new, not started transaction.
    pub fn trx_allocate(&self) -> Arc<Trx> {
        Arc::new(Trx::with_sys(Some(self.clone())))
    }

    /// `ib_trx_begin`: a new transaction, started with isolation level
    /// `level`.
    pub fn trx_begin(&self, level: IsolationLevel) -> Result<Arc<Trx>, DbErr> {
        let trx = self.trx_allocate();
        trx.set_isolation_level(level);
        trx.start()?;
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
pub(crate) fn trx_lists_init_at_db_start(
    sys: &TrxSys,
    recovered: Vec<(usize, RecoveredUndo)>,
) -> Vec<Arc<Trx>> {
    let mut trxs: Vec<Arc<Trx>> = Vec::new();
    let new_trx = |rseg_id: usize, undo: &TrxUndo| -> Arc<Trx> {
        let trx = sys.trx_allocate();
        trx.id.store(undo.trx_id, Ordering::Release);
        {
            let mut i = trx.inner.lock();
            i.is_recovered = true;
            i.xid = undo.xid;
            i.rseg_id = Some(rseg_id);
            match undo.state {
                TrxUndoState::Active => {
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
            if undo.dict_operation {
                i.dict_operation = TrxDictOp::Table;
                i.table_id = undo.table_id;
            }
        }
        trx
    };
    for (rseg_id, rec) in recovered {
        for undo in rec.insert {
            let trx = new_trx(rseg_id, &undo);
            {
                let mut i = trx.inner.lock();
                if !undo.empty {
                    let n = undo.top_undo_no + 1;
                    trx.set_undo_no(&mut i, n);
                }
                i.insert_undo = Some(undo);
            }
            trxs.push(trx);
        }
        for undo in rec.update {
            let trx = match trxs.iter().find(|t| t.id() == undo.trx_id) {
                Some(t) => t.clone(),
                None => {
                    let t = new_trx(rseg_id, &undo);
                    trxs.push(t.clone());
                    t
                }
            };
            let mut i = trx.inner.lock();
            if !undo.empty && undo.top_undo_no >= i.undo_no {
                let n = undo.top_undo_no + 1;
                trx.set_undo_no(&mut i, n);
            }
            i.update_undo = Some(undo);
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
