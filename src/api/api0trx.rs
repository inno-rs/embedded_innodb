//! Transactions: `ib_trx_*`, savepoints, table locks, schema latches and
//! the DDL calls that run inside a user transaction.
//!
//! A [`Trx`] is used through `&self` so that cursors can borrow it
//! (`Cursor<'t>` holds `&'t Trx`); committing or rolling back consumes the
//! transaction, so the borrow checker rejects ending a transaction while
//! one of its cursors is still open.

use std::{
    collections::HashSet,
    ops::{ControlFlow, Deref},
    sync::Arc,
};

use super::{
    ColAttr, ColType, DbErr, Error, IndexId, IndexSchema, LckMode, Result,
    SchemaVisitorVersion, TableId, TableSchema, TblFmt, TrxLevel, TrxState,
    api0ddl::{
        Lookup, check_is_there, col_attr, ddl_err, gen_clust_proto,
        index_proto, is_hidden, lookup_any_table, lookup_table,
        new_index_format, pack_index_id, table_format, table_proto,
        with_open_table_in_turn,
    },
    api0eng::EngineInner,
    api0sch::{is_ddl_name, normalize_table_name},
    api0types::RecoveryLevel,
};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    api::api0shuttle_tests::{DROPPED_CALL_KEPT, NO_TURNS},
    tests::{test0shuttle::bug_is_planted, test0shuttle_disk::pause},
};
use crate::{
    dict::{
        dict0dict::DictLatch,
        dict0mem::{DictName, DictTable, OpenHandle, TableShared},
    },
    innodb::innodb0types::{self, Lsn, TrxId},
    lock::{
        lock0lock::LockStatus, lock0trx::IsolationLevel, lock0types::LockMode,
    },
    row::row0trx::trx_handle,
    srv::{
        Srv,
        srv0dict::{SrvDdl, build_index},
    },
    trx::{
        trx0changes::{Changes, Flag},
        trx0finish::Finish,
        trx0trx::Trx as ITrx,
        trx0types::{TrxDictOp, TrxState as ITrxState},
    },
    ut::ut0probe::probe,
    ut::ut0sync::{AsyncMutexGuard, Ordering},
};

/// Dictionary latch held by a transaction (`trx->dict_operation_lock_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchemaLatch {
    None,
    Shared,
    Exclusive,
}

/// `ib_trx_level_t` as the transaction system's isolation level.
pub(crate) fn isolation(level: TrxLevel) -> IsolationLevel {
    match level {
        TrxLevel::ReadUncommitted => IsolationLevel::ReadUncommitted,
        TrxLevel::ReadCommitted => IsolationLevel::ReadCommitted,
        TrxLevel::RepeatableRead => IsolationLevel::RepeatableRead,
        TrxLevel::Serializable => IsolationLevel::Serializable,
    }
}

/// `ib_lck_mode_t` as a lock mode.
pub(crate) fn lock_mode(mode: LckMode) -> LockMode {
    match mode {
        LckMode::Is => LockMode::IS,
        LckMode::Ix => LockMode::IX,
        LckMode::S => LockMode::S,
        LckMode::X => LockMode::X,
        LckMode::NotUsed => LockMode::AutoInc,
        LckMode::None => LockMode::None,
    }
}

/// `ib_trx_t`. Dropping a transaction that was not committed or rolled
/// back is `ib_trx_release`: an active one is rolled back (in the
/// background, as `Drop` cannot wait).
///
/// If several statements of one transaction are polled at the same time, they
/// run one after the other. One that has waited for longer than
/// `lock_wait_timeout` fails with `DB_LOCK_WAIT_TIMEOUT` and has done nothing.
/// Reads without locks don't wait.
pub struct Trx {
    pub(crate) engine: Arc<EngineInner>,
    /// The transaction (`None` only for a detached test handle).
    pub(crate) trx: Option<Arc<ITrx>>,
    /// Another handle has the transaction now ([`Self::hand_over`]).
    handed_over: Flag,
}

/// The handle of a transaction for a DDL statement that may outlive its
/// caller. It doesn't end the transaction.
struct Shared(Trx);

impl Deref for Shared {
    type Target = Trx;

    fn deref(&self) -> &Trx {
        &self.0
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.0.trx = None;
    }
}

/// The handle of a transaction during its commit, which rolls it back if that
/// panics.
struct Committing(Trx);

impl Drop for Committing {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.0.trx = None;
        }
    }
}

/// The schema latch while the dictionary uses it. It goes back into the
/// transaction when this is dropped, also with a dropped or failed call.
/// Meanwhile a wait for a row lock doesn't give it back.
pub(crate) struct TakenLatch<'t> {
    trx: &'t Trx,
    latch: Option<DictLatch>,
}

impl TakenLatch<'_> {
    pub(crate) fn get(&self) -> Option<&DictLatch> {
        self.latch.as_ref()
    }
}

impl Drop for TakenLatch<'_> {
    fn drop(&mut self) {
        if let Some(l) = self.latch.take() {
            self.trx.restore_latch(l);
        }
    }
}

/// Callbacks of `ib_table_schema_visit` (`ib_schema_visitor_t`). Return
/// `ControlFlow::Break(())` to stop the walk; the visit then fails with
/// `DB_ERROR`, as a non-zero C callback return does.
pub trait SchemaVisitor {
    /// Which callbacks run (`ib_schema_visitor_version_t`).
    fn version(&self) -> SchemaVisitorVersion;

    /// Table header: name, format, page size, column and index counts.
    /// The page size is 0 unless the table is compressed, and then in
    /// bytes (1024 .. 16384), as 1.0.6 `ib_table_get_format` reports it.
    fn table(
        &mut self,
        name: &str,
        format: TblFmt,
        page_size: u32,
        n_cols: usize,
        n_indexes: usize,
    ) -> ControlFlow<()>;

    /// One user column.
    fn table_col(
        &mut self,
        name: &str,
        col_type: ColType,
        len: u32,
        attr: ColAttr,
    ) -> ControlFlow<()> {
        let _ = (name, col_type, len, attr);
        ControlFlow::Continue(())
    }

    /// One index. As in 1.0.6, `clustered` carries whether the index is
    /// unique and `unique` whether it is clustered (`ib_table_schema_visit`
    /// passes them swapped).
    fn index(
        &mut self,
        name: &str,
        clustered: bool,
        unique: bool,
        n_cols: usize,
    ) -> ControlFlow<()> {
        let _ = (name, clustered, unique, n_cols);
        ControlFlow::Continue(())
    }

    /// One index column.
    fn index_col(&mut self, name: &str, prefix_len: u32) -> ControlFlow<()> {
        let _ = (name, prefix_len);
        ControlFlow::Continue(())
    }
}

impl Trx {
    fn new(engine: Arc<EngineInner>, trx: Option<Arc<ITrx>>) -> Trx {
        Trx { engine, trx, handed_over: Flag::default() }
    }

    /// A started transaction of `engine` (`ib_trx_begin`).
    pub(crate) async fn begin(
        engine: Arc<EngineInner>,
        level: TrxLevel,
    ) -> Result<Trx> {
        let mut trx = Trx::new(engine, None);
        let srv = trx.engine.srv()?;
        let running = srv.trx_sys.begin_read()?;
        let t = trx.trx.insert(srv.client_trx_sys.trx_allocate());
        t.set_isolation_level(isolation(level));
        t.start_to_read()?;
        drop(running);
        Ok(trx)
    }

    /// A handle with no transaction behind it (tests of the calls that
    /// need no storage).
    #[cfg(test)]
    pub(crate) fn detached(engine: Arc<EngineInner>) -> Trx {
        Trx::new(engine, None)
    }

    /// The transaction, or `DB_UNSUPPORTED` for a detached handle.
    pub(crate) fn itrx(&self) -> Result<&Arc<ITrx>> {
        self.trx.as_ref().ok_or_else(|| {
            Error::unsupported("no storage: the transaction is detached")
        })
    }

    /// Waits for an operation that its caller has dropped. The error is
    /// the one that the caller missed, if it has ended the transaction or
    /// only a rollback can go on.
    pub(crate) async fn ready(&self) -> Result<()> {
        self.wait_unfinished().await;
        self.check_ready()
    }

    fn check_ready(&self) -> Result<()> {
        self.check_owned()?;
        match self.trx.as_ref().and_then(|t| t.failure()) {
            Some(e) => Err(Error::from(e)),
            None => Ok(()),
        }
    }

    /// Whether [`Self::ready`] would return `Ok` without waiting.
    pub(crate) fn is_ready(&self) -> bool {
        !self.is_handed_over()
            && self.trx.as_ref().is_some_and(|t| {
                // `failure` would take the error away from the caller.
                !t.is_abandoned() && !t.has_failed()
            })
    }

    /// An error if another handle ends the transaction ([`Self::hand_over`]).
    fn check_owned(&self) -> Result<()> {
        if self.is_handed_over() {
            return Err(Error::with_context(
                DbErr::Error,
                "the transaction has ended",
            ));
        }
        Ok(())
    }

    /// Another handle of the transaction, to end it while cursors still borrow
    /// this one, as they can in C. Their calls get an error from now on. This
    /// waits for a statement that runs. It doesn't wait for a read without
    /// locks, which can get an error in the middle.
    #[doc(hidden)]
    pub async fn hand_over(&self) -> Trx {
        let _turn = loop {
            match self.turn().await {
                Err(e) if e.code() == DbErr::LockWaitTimeout => {}
                // After a shutdown, no statement runs.
                turn => break turn.ok(),
            }
        };
        match &self.trx {
            Some(t) => {
                self.handed_over.set(t.changes());
                t.lock_inner().ending = true;
            }
            // No cursor has read anything ahead.
            None => _ = self.handed_over.set(&Changes::default()),
        }
        Trx::new(self.engine.clone(), self.trx.clone())
    }

    /// Whether another handle has the transaction ([`Self::hand_over`]).
    pub(crate) fn is_handed_over(&self) -> bool {
        self.handed_over.get()
    }

    /// [`ITrx::turn`], which a detached handle doesn't need.
    pub(crate) async fn turn(
        &self,
    ) -> Result<Option<AsyncMutexGuard<'_, ()>>> {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(NO_TURNS) {
            self.wait_unfinished().await;
            return Ok(None);
        }
        let Some(t) = &self.trx else { return Ok(None) };
        let turn = t.turn().await?;
        // Meanwhile it can have ended.
        self.check_owned()?;
        Ok(Some(turn))
    }

    /// Begins a statement: [`Self::turn`] and [`Self::ready`]. If there is
    /// nothing to wait for, this asks for each only once.
    pub(crate) async fn statement(
        &self,
    ) -> Result<Option<AsyncMutexGuard<'_, ()>>> {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(NO_TURNS) {
            self.ready().await?;
            return Ok(None);
        }
        if let Some(turn) = self.trx.as_ref().and_then(|t| t.try_turn()) {
            self.check_ready()?;
            return Ok(Some(turn));
        }
        let turn = self.turn().await?;
        self.ready().await?;
        Ok(turn)
    }

    pub(crate) async fn wait_unfinished(&self) {
        if let Some(t) = &self.trx {
            t.wait_unfinished().await;
        }
    }

    /// Runs the DDL statement `f`. If it fails, or if its caller drops it,
    /// everything that it did is undone, and the transaction goes on. (A
    /// deadlock has already ended the transaction.)
    async fn undoable<T, F>(
        &self,
        f: impl FnOnce(Arc<Srv>, Shared) -> F + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        self.ready().await?;
        let srv = self.engine.srv_to_change()?.clone();
        let t = self.itrx()?.clone();
        let shared = Shared(Trx::new(self.engine.clone(), Some(t.clone())));
        let ddl = async move {
            srv.trx_sys.check_open()?;
            t.start_if_not_started().await?;
            let savept = t.savept_take();
            let r = f(srv.clone(), shared).await;
            // The caller can drop it there, though its steps hardly ever wait.
            #[cfg(all(test, innodb_shuttle))]
            crate::tests::test0shuttle_disk::pause(100).await;
            // Nothing can commit during a shutdown, and the next start rolls
            // back.
            if srv.trx_sys.check_open().is_err() {
                return Ok(r);
            }
            let is_abandoned = t.is_abandoned();
            #[cfg(all(test, innodb_shuttle))]
            let is_abandoned =
                is_abandoned && !bug_is_planted(DROPPED_CALL_KEPT);
            // Nobody gets the result of a dropped statement.
            if r.is_err() || is_abandoned {
                let mut undo = srv.row_env().undoer();
                t.general_rollback(Some(savept), &mut undo).await?;
            }
            Ok(r)
        };
        self.itrx()?.finish(ddl).await?
    }

    /// The latch held, as an enum.
    pub(crate) fn schema_latch(&self) -> SchemaLatch {
        match self.trx.as_ref().and_then(|t| t.owner_latch_mode()) {
            None => SchemaLatch::None,
            Some(true) => SchemaLatch::Exclusive,
            Some(false) => SchemaLatch::Shared,
        }
    }

    /// `ib_trx_state`.
    pub fn state(&self) -> TrxState {
        match self.trx.as_ref().map(|t| t.state()) {
            None | Some(ITrxState::NotStarted) => TrxState::NotStarted,
            Some(ITrxState::Active) => TrxState::Active,
            Some(ITrxState::CommittedInMemory) => TrxState::CommittedInMemory,
            Some(ITrxState::Prepared) => TrxState::Prepared,
        }
    }

    /// Isolation level the transaction was (last) started with.
    pub fn level(&self) -> TrxLevel {
        match self.trx.as_ref().map(|t| t.isolation_level()) {
            Some(IsolationLevel::ReadUncommitted) => TrxLevel::ReadUncommitted,
            Some(IsolationLevel::ReadCommitted) => TrxLevel::ReadCommitted,
            Some(IsolationLevel::Serializable) => TrxLevel::Serializable,
            _ => TrxLevel::RepeatableRead,
        }
    }

    /// The LSN a transaction reads at, if it was begun at a past LSN.
    pub fn as_of_lsn(&self) -> Option<Lsn> {
        self.trx.as_ref().and_then(|t| t.as_of_lsn())
    }

    /// An error unless the transaction belongs to `srv`. The locks and the
    /// undo log of another engine are no use there.
    pub(crate) fn require_engine(&self, srv: &Srv) -> Result<()> {
        if !std::ptr::eq(&**self.engine.srv()?, srv) {
            return Err(Error::with_context(
                DbErr::InvalidInput,
                "the transaction belongs to another engine",
            ));
        }
        Ok(())
    }

    /// `DB_READONLY` for a transaction begun at a past LSN, which can only
    /// read.
    pub(crate) fn require_writable(&self) -> Result<()> {
        if self.as_of_lsn().is_some() {
            return Err(Error::with_context(
                DbErr::Readonly,
                "the transaction reads as of a past LSN",
            ));
        }
        Ok(())
    }

    /// `ib_trx_start`: restarts a handle in `IB_TRX_NOT_STARTED` state
    /// (for example after the deadlock detector rolled it back).
    /// `DB_ERROR` if it is already active.
    pub async fn start(&self, level: TrxLevel) -> Result<()> {
        self.require_writable()?;
        let t = self.itrx()?;
        let _turn = self.turn().await?;
        if self.state() != TrxState::NotStarted {
            return Err(Error::with_context(DbErr::Error, "trx is active"));
        }
        t.set_isolation_level(isolation(level));
        let _running = self.engine.srv()?.trx_sys.begin_read()?;
        t.start_to_read().map_err(Error::from)
    }

    /// Whether its commit has nothing to wait for and needs no runtime: it has
    /// no id, so it has neither locks nor an undo log, and it has no schema
    /// latch. No dropped statement still runs, which could change that, and
    /// none has failed, so the commit doesn't become a rollback.
    #[doc(hidden)]
    pub fn has_only_read(&self) -> bool {
        self.is_ready()
            && self
                .trx
                .as_ref()
                .is_some_and(|t| t.id() == 0 && t.owner_latch_mode().is_none())
    }

    /// [`Self::commit_with_lsn`] for a caller that is no future: `wait` is
    /// called only if the log has to be written. `None` if the commit can't
    /// do without waiting: then nothing has changed.
    #[doc(hidden)]
    pub fn commit_now(
        &mut self,
        wait: impl FnOnce(
            Finish<'_, Option<Lsn>>,
        ) -> Result<
            std::result::Result<Option<Lsn>, innodb0types::DbErr>,
        >,
    ) -> Option<Result<Option<Lsn>>> {
        let t = self.trx.clone()?;
        Some(match self.try_commit(&t)? {
            ShortCommit::Ended(r) => r,
            ShortCommit::Writes(f) => {
                wait(f).and_then(|r| r.map_err(Error::from))
            }
        })
    }

    /// Commits without waiting ([`ITrx::try_commit`]), up to the write of the
    /// log. `None` if it isn't possible: then nothing has changed.
    fn try_commit<'t>(&mut self, t: &'t Arc<ITrx>) -> Option<ShortCommit<'t>> {
        if !self.is_ready() || t.owner_latch_mode().is_some() {
            return None;
        }
        let srv = self.engine.srv().ok()?;
        // A shutdown waits for this, and then for the write. In between, it
        // would find neither.
        let running = srv.trx_sys.begin_read().ok()?;
        let log = &srv.io.pool_stack()?.log;
        let lsn = match t.try_commit()? {
            Ok(lsn) => lsn,
            Err(e) => return Some(ShortCommit::Ended(Err(e.into()))),
        };
        self.trx = None;
        let _id = t.id();
        let mode = srv.trx_sys.flush_log_at_trx_commit();
        if let Some(r) = log.nothing_to_write(mode) {
            if r.is_ok() {
                probe!(
                    locked,
                    TrxCommitted {
                        trx: _id,
                        lsn: Some(lsn),
                        flush_mode: mode
                    }
                );
                after_short_commit(srv);
            }
            let r = r.map(|()| Some(lsn)).map_err(Error::from);
            return Some(ShortCommit::Ended(r));
        }
        let engine = self.engine.clone();
        let write = t.finish_with(|| async move {
            let srv = engine.started();
            // Before the log write: a test that stops there holds the log.
            probe!(stop);
            srv.io.commit_log_write(mode).await?;
            probe!(TrxCommitted {
                trx: _id,
                lsn: Some(lsn),
                flush_mode: mode
            });
            after_short_commit(srv);
            Ok(Some(lsn))
        });
        drop(running);
        Some(ShortCommit::Writes(write))
    }

    /// Releases the schema latch, if any (the end of a transaction).
    fn unlatch(&self) {
        self.take_latch().latch.take();
    }

    /// `ib_trx_release`: frees a handle, typically one already rolled back
    /// by deadlock or timeout. An active transaction is rolled back first.
    pub async fn release(mut self) -> Result<()> {
        self.wait_unfinished().await;
        if self.state() != TrxState::NotStarted {
            self.rollback_low().await?;
        }
        // Not before the rollback: others would see half of an undone DDL.
        self.unlatch();
        self.trx = None;
        Ok(())
    }

    /// `ib_trx_commit`: commits (writing and flushing the log as
    /// `flush_log_at_trx_commit` says), releases the schema latch and
    /// frees the handle. Once the log has failed, this is an error even if
    /// the transaction has only read: what it read may be lost.
    pub async fn commit(self) -> Result<()> {
        self.commit_with_lsn().await.map(|_| ())
    }

    /// [`Self::commit`], returning the transaction's commit LSN, or `None`
    /// if it wrote nothing. An extension, not in 1.0.6. LSNs are only
    /// comparable within one run of the engine.
    pub async fn commit_with_lsn(mut self) -> Result<Option<Lsn>> {
        if let Err(e) = self.ready().await {
            self.rollback().await?;
            return Err(e);
        }
        self.engine.srv()?;
        let Some(t) = self.trx.clone() else {
            return Err(Error::new(DbErr::Error));
        };
        match self.try_commit(&t) {
            Some(ShortCommit::Ended(r)) => {
                probe!(stop);
                return r;
            }
            Some(ShortCommit::Writes(f)) => {
                return f.await.map_err(Error::from);
            }
            None => {}
        }
        let latch = t.take_owner_latch();
        // The operation gets the handle, because the caller may drop this.
        let committing = Committing(self);
        t.finish_with(|| async move {
            let Trx { engine, trx: Some(t), .. } = &committing.0 else {
                unreachable!("nobody has taken it");
            };
            let srv = engine.started();
            srv.trx_sys.check_open()?;
            let started = t.state() != ITrxState::NotStarted;
            #[cfg(all(test, innodb_shuttle))]
            let is_ddl = t.ddl_lock().is_some();
            // If the commit fails, the rollback may have to give it back.
            if let Some(latch) = latch {
                t.set_owner_latch(latch);
            }
            let r = commit_or_undo(srv, t).await;
            let latch = t.take_owner_latch();
            // Others may begin a DDL now.
            #[cfg(all(test, innodb_shuttle))]
            if is_ddl {
                pause(1_000).await;
            }
            if r.is_err() && t.state() == ITrxState::Active {
                // The drop of a handle rolls back in the background.
                if let Some(latch) = latch {
                    t.set_owner_latch(latch);
                }
                drop(Trx::new(engine.clone(), Some(t.clone())));
                return r;
            }
            let latched = latch.as_ref().is_some_and(|l| l.is_exclusive());
            let dropped = srv.queue_dropped_indexes(t, latched);
            drop(latch);
            let lsn = r?;
            if started && lsn.is_none() {
                // It may have read what is lost with the log. 0 only
                // asks whether the log has failed, and never waits.
                srv.io.commit_log_write(0).await?;
            }
            if started {
                srv.count_commit_log_write();
            }
            // Purge also looks once a second: for less, and after the end of
            // a read view that has held it up.
            if srv.trx_sys.take_purge_due() {
                srv.wake_purge_for_logs();
            }
            if dropped {
                // Whatever `flush_log_at_trx_commit` says.
                srv.log.flush_up_to(srv.log.get_lsn()).await?;
                srv.try_to_free_dropped_indexes().await;
            }
            srv.name_files(t).await?;
            Ok(lsn)
        })
        .await
        .map_err(Error::from)
    }

    /// `ib_trx_rollback`: rolls back the whole transaction, releases the
    /// schema latch and frees the handle.
    pub async fn rollback(mut self) -> Result<()> {
        self.wait_unfinished().await;
        self.rollback_low().await?;
        self.unlatch();
        self.trx = None;
        Ok(())
    }

    /// Rolls back. The handle keeps the transaction, so that if this fails,
    /// `Drop` tries again.
    async fn rollback_low(&self) -> Result<()> {
        self.engine.srv()?;
        let (engine, t) = (self.engine.clone(), self.itrx()?.clone());
        self.itrx()?
            .finish(async move {
                let srv = engine.started();
                srv.trx_sys.check_open()?;
                t.rollback(&mut srv.row_env().undoer()).await
            })
            .await
            .map_err(Error::from)
    }

    /// `ib_savepoint_take`: replaces any savepoint with the same name
    /// (compared as bytes). The C function asserts a non-empty name and a
    /// started transaction; here those are `DB_INVALID_INPUT` and
    /// `DB_ERROR`.
    pub async fn savepoint_take(&self, name: &[u8]) -> Result<()> {
        if name.is_empty() {
            return Err(Error::new(DbErr::InvalidInput));
        }
        let _turn = self.statement().await?;
        self.itrx()?.savepoint_take(name).map_err(Error::from)
    }

    /// `ib_savepoint_release`. `DB_NO_SAVEPOINT` if there is none.
    pub async fn savepoint_release(&self, name: &[u8]) -> Result<()> {
        let _turn = self.statement().await?;
        if self.itrx()?.savepoint_release(name) {
            Ok(())
        } else {
            Err(Error::new(DbErr::NoSavepoint))
        }
    }

    /// `ib_savepoint_rollback`: partial rollback; later savepoints are
    /// freed, locks are kept. `None` rolls back to the first savepoint.
    /// Errors: `DB_NO_SAVEPOINT`, `DB_ERROR` (trx not started).
    pub async fn savepoint_rollback(&self, name: Option<&[u8]>) -> Result<()> {
        let t = self.itrx()?;
        let _turn = self.turn().await?;
        if t.state() == ITrxState::NotStarted {
            self.ready().await?;
        }
        self.engine.srv()?;
        let engine = self.engine.clone();
        let (t, name) = (t.clone(), name.map(<[u8]>::to_vec));
        let done = self.itrx()?.finish(async move {
            let srv = engine.started();
            srv.trx_sys.check_open()?;
            let mut undo = srv.row_env().undoer();
            t.savepoint_rollback(name.as_deref(), &mut undo).await
        });
        match done.await? {
            true => Ok(()),
            false => Err(Error::new(DbErr::NoSavepoint)),
        }
    }

    /// Takes a table lock in `mode`, waiting as needed; a deadlock or a
    /// lock wait timeout is handled as `ib_handle_errors` does (the
    /// transaction or the statement is rolled back).
    pub(crate) async fn lock_table_wait(
        &self,
        table_id: u64,
        mode: LockMode,
    ) -> Result<()> {
        self.require_writable()?;
        // Not `ready`: a DDL that its caller has dropped would wait for
        // itself.
        self.engine.srv()?;
        let (engine, t) = (self.engine.clone(), self.itrx()?.clone());
        // The schema latch is out of the transaction during the wait.
        self.itrx()?
            .finish(async move {
                lock_table_wait_low(engine.started(), &t, table_id, mode).await
            })
            .await
            .map_err(|e| match e {
                innodb0types::DbErr::TablespaceDeleted => {
                    Error::new(DbErr::TableNotFound)
                }
                e => e.into(),
            })
    }

    /// `ib_table_lock`. Only `IB_LOCK_IS` and `IB_LOCK_IX` are allowed
    /// (1.0.6 asserts; here `DB_INVALID_INPUT`). `DB_TABLE_NOT_FOUND` if
    /// there is no such table.
    pub async fn table_lock(
        &self,
        table_id: TableId,
        mode: LckMode,
    ) -> Result<()> {
        if !matches!(mode, LckMode::Is | LckMode::Ix) {
            return Err(Error::with_context(
                DbErr::InvalidInput,
                "ib_table_lock accepts only IS or IX",
            ));
        }
        let _turn = self.statement().await?;
        let srv = self.engine.srv()?;
        // Counted in one step with the lookup, so that a DROP doesn't miss it.
        let key = Lookup::Id(table_id.0);
        let open = with_open_table_in_turn(srv, self, key, |t| {
            Ok(OpenHandle::new(t.dict.shared.clone()))
        })
        .await?;
        self.lock_table_now(table_id.0, &open.0, lock_mode(mode)).await
    }

    /// Locks table `id`, or if it was truncated during the wait, the table
    /// under its new id. `DB_TABLE_NOT_FOUND` if it is dropped.
    pub(crate) async fn lock_table_now(
        &self,
        mut id: u64,
        table: &TableShared,
        mode: LockMode,
    ) -> Result<()> {
        let srv = self.engine.srv()?;
        loop {
            let r = self.lock_table_wait(id, mode).await;
            if let Err(e) = &r
                && e.code() != DbErr::TableNotFound
            {
                return r;
            }
            match table.truncated_id() {
                Some(now) if now != id => id = now,
                _ => {
                    r?;
                    return check_is_there(srv, id, table);
                }
            }
        }
    }

    /// `ib_schema_lock_shared`: always succeeds in 1.0.6, even when the
    /// exclusive latch is held (it then does nothing).
    ///
    /// If the transaction has created, changed or dropped a table or an index,
    /// a rollback of that gives the shared latch back and waits for the
    /// exclusive one, so also for all others with the shared latch. After a
    /// rollback to a savepoint, the transaction has the shared latch again,
    /// unless the rollback has failed. No other DDL comes in between.
    pub async fn schema_lock_shared(&self) -> Result<()> {
        // Another statement may take the latch, or have it.
        let _turn = self.turn().await?;
        if self.schema_latch() != SchemaLatch::None {
            return Ok(());
        }
        let srv = self.engine.srv()?;
        // An idle transaction may keep the latch for ever.
        let give_up = srv.trx_sys.closing();
        let l = srv.dict.freeze_data_dictionary_or(give_up).await?;
        self.restore_latch(l);
        Ok(())
    }

    /// `ib_schema_lock_exclusive`. `DB_SCHEMA_NOT_LOCKED` if the shared
    /// latch is held.
    ///
    /// Unlike in 1.0.6, a transaction that has created, changed or dropped a
    /// table keeps others from doing so until it ends, also after
    /// [`Self::schema_unlock`]. This waits for it, and fails with
    /// `DB_LOCK_WAIT_TIMEOUT` if that takes longer than `lock_wait_timeout`.
    pub async fn schema_lock_exclusive(&self) -> Result<()> {
        self.require_writable()?;
        let _turn = self.turn().await?;
        self.schema_lock_exclusive_low().await
    }

    /// [`Self::schema_lock_exclusive`] of a caller that has the turn.
    async fn schema_lock_exclusive_low(&self) -> Result<()> {
        self.require_writable()?;
        match self.schema_latch() {
            SchemaLatch::Shared => Err(Error::new(DbErr::SchemaNotLocked)),
            SchemaLatch::Exclusive => Ok(()),
            SchemaLatch::None => {
                let srv = self.engine.srv()?;
                let (t, env) = (self.itrx()?, srv.row_env());
                match env.lock_dictionary(t).await {
                    Ok(l) => {
                        self.restore_latch(l);
                        Ok(())
                    }
                    Err(e) => Err(env.handle_error(t, e, None).await.into()),
                }
            }
        }
    }

    /// `ib_schema_lock_is_exclusive`.
    ///
    /// A wait for a row or table lock gives the latch back and takes it again
    /// afterwards. If the caller drops the waiting call, a task takes it again,
    /// and until then this is false. The next call of the transaction waits for
    /// that. If the task fails, because another transaction keeps its DDL for
    /// longer than `lock_wait_timeout`, the next DDL gets
    /// `DB_SCHEMA_NOT_LOCKED`.
    pub fn schema_lock_is_exclusive(&self) -> bool {
        self.schema_latch() == SchemaLatch::Exclusive
    }

    /// `ib_schema_lock_is_shared`.
    pub fn schema_lock_is_shared(&self) -> bool {
        self.schema_latch() == SchemaLatch::Shared
    }

    /// `ib_schema_unlock`. `DB_SCHEMA_NOT_LOCKED` if no latch is held.
    pub async fn schema_unlock(&self) -> Result<()> {
        let _turn = self.turn().await?;
        match self.take_latch().latch.take() {
            Some(_) => Ok(()),
            None => Err(Error::new(DbErr::SchemaNotLocked)),
        }
    }

    /// Begins a statement that needs the exclusive schema latch.
    pub(crate) async fn require_exclusive(
        &self,
    ) -> Result<Option<AsyncMutexGuard<'_, ()>>> {
        self.require_writable()?;
        // Another statement may have the latch.
        let turn = self.turn().await?;
        if !self.schema_lock_is_exclusive() {
            return Err(Error::new(DbErr::SchemaNotLocked));
        }
        Ok(turn)
    }

    /// Takes the schema latch, if there is one, out of the transaction, to
    /// pass it to the dictionary.
    pub(crate) fn take_latch(&self) -> TakenLatch<'_> {
        let latch = self.trx.as_ref().and_then(|t| t.take_owner_latch());
        TakenLatch { trx: self, latch }
    }

    /// Gives the transaction a latch. Its rollback must not take it again.
    fn restore_latch(&self, latch: DictLatch) {
        if let Some(t) = &self.trx {
            t.set_owner_latch(latch);
        }
    }

    /// The table `name`, looked up under this transaction's latch.
    pub(crate) async fn lookup(
        &self,
        name: &str,
    ) -> Result<Option<Arc<DictTable>>> {
        let srv = self.engine.srv()?;
        lookup_table(srv, Some(self), Lookup::Name(name)).await
    }

    /// Locks `table` for a DDL operation of this transaction, which holds
    /// the X schema latch, and returns the table's id. The latch is released
    /// during a lock wait, so that another TRUNCATE may have renumbered the
    /// table meanwhile, or a DROP removed it.
    async fn lock_table_ddl(
        &self,
        table: &DictTable,
        mode: LockMode,
    ) -> Result<u64> {
        let name = table.name.to_string();
        let mut id = table.id;
        loop {
            self.lock_table_wait(id, mode).await?;
            let now = self.lookup(&name).await?.ok_or(DbErr::TableNotFound)?;
            if now.id == id {
                return Ok(id);
            }
            id = now.id;
        }
    }

    /// A transaction that keeps the lock on a truncated table, which the
    /// commit would free, until the old table is gone from the cache.
    async fn begin_keeper(&self) -> Result<Trx> {
        let keeper =
            Trx::begin(self.engine.clone(), TrxLevel::ReadCommitted).await?;
        // It gets a lock without asking for one.
        keeper.itrx()?.start_if_not_started().await?;
        Ok(keeper)
    }

    /// `ddl_truncate_table` of `table` (the transaction holds the X
    /// schema latch): X-locks the table, truncates it and commits; returns
    /// the table's new id. During the lock wait another table can get the
    /// name. With `same`, that is an error, else that one is truncated.
    ///
    /// If the TRUNCATE fails, it is undone. If its commit fails, so is the
    /// whole transaction.
    ///
    /// The old trees or file are left to the caller, who may give up the latch
    /// for that, or to the background task.
    pub(crate) async fn truncate_low(
        &self,
        table: Arc<DictTable>,
        same: bool,
    ) -> Result<TableId> {
        let truncated = self.undoable(async move |srv, trx| {
            let name = table.name.to_string();
            let table_id = trx.lock_table_ddl(&table, LockMode::X).await?;
            // Not `table`: during the lock wait it may have been replaced.
            let now = srv.dict.table_get_on_id_in_cache(table_id);
            if same
                && now.is_some_and(|t| !t.shared.is_same_table(&table.shared))
            {
                return Err(Error::new(DbErr::TableNotFound));
            }
            let keeper = trx.begin_keeper().await?;
            let ops = SrvDdl::new(&srv, trx.itrx()?).await?;
            trx.mark_ddl()?;
            let taken = trx.take_latch();
            let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
            let name = name.as_bytes();
            let r = ops.ddl().truncate_table(latch, &ops.dtrx, name).await;
            srv.refresh_row_table(table_id);
            let (old, new) = r.map_err(ddl_err)?;
            srv.refresh_row_table(new.id);
            Ok((keeper, old, new))
        });
        let (keeper, old, new) = truncated.await?;
        // This follows without a wait, so if the caller drops the call, the
        // table is either as before or truncated and committed.
        let srv = self.engine.srv()?.clone();
        let t = self.itrx()?.clone();
        let to = keeper.itrx()?.clone();
        let done = self
            .itrx()?
            .finish(async move {
                srv.trx_sys.check_open()?;
                // Who waits for the old table must not get it before it is
                // gone from the cache.
                let from = TrxId(t.id());
                let locks = &srv.lock_sys;
                locks.hand_over_table_locks(from, &trx_handle(&to), old.id);
                let r = commit_or_undo(&srv, &t).await;
                if r.is_ok() {
                    probe!(DdlCommitted {});
                    let (lsn, sys) = (srv.current_lsn(), &srv.trx_sys);
                    let (from, to) = (&old.shared, &new.shared);
                    from.set_truncated(to, new.id, lsn, sys.changes());
                } else if t.state() == ITrxState::Active {
                    // The handle lives on. If this fails, nothing can be
                    // committed any more.
                    t.rollback(&mut srv.row_env().undoer()).await.ok();
                }
                if t.state() == ITrxState::Active {
                    let from = TrxId(to.id());
                    locks.hand_over_table_locks(from, &trx_handle(&t), old.id);
                }
                srv.queue_dropped_indexes(&t, true);
                to.commit().await?;
                drop(keeper);
                r?;
                // Whatever `flush_log_at_trx_commit` says, before the file
                // gets its name.
                srv.log.flush_up_to(srv.log.get_lsn()).await?;
                srv.wake_purge();
                srv.name_files(&t).await?;
                Ok(TableId(new.id))
            })
            .await;
        Ok(done?)
    }

    /// `ib_table_create`: needs the exclusive schema latch
    /// (`DB_SCHEMA_NOT_LOCKED`). If the table exists, 1.0.6 returns
    /// `DB_TABLE_IS_BEING_USED` with the table's id; here that is
    /// `Err(DB_TABLE_IS_BEING_USED)`, and [`Self::table_create_or_get`]
    /// gives the existing table's id instead. `DB_SCHEMA_ERROR` for a
    /// schema without columns, with an index without columns or with two
    /// clustered indexes.
    pub async fn table_create(&self, schema: &TableSchema) -> Result<TableId> {
        match self.table_create_or_get(schema).await? {
            (id, true) => Ok(id),
            (_, false) => Err(Error::new(DbErr::TableIsBeingUsed)),
        }
    }

    /// [`Self::table_create`], except that an existing table is not an
    /// error: `(id, true)` for a table created, `(id, false)` with the id
    /// of the table of that name that already exists (what 1.0.6's
    /// `ib_table_create` writes to `*id` with `DB_TABLE_IS_BEING_USED`).
    pub async fn table_create_or_get(
        &self,
        schema: &TableSchema,
    ) -> Result<(TableId, bool)> {
        let _turn = self.require_exclusive().await?;
        // Also a table that another transaction has not committed yet.
        let key = Lookup::Name(schema.name());
        let srv = self.engine.srv()?;
        if let Some(t) = lookup_any_table(srv, Some(self), key).await? {
            return Ok((TableId(t.id), false));
        }
        if schema.columns().is_empty()
            || schema.indexes().iter().any(|i| i.columns().is_empty())
            || schema.indexes().iter().filter(|i| i.is_clustered()).count() > 1
        {
            return Err(Error::new(DbErr::SchemaError));
        }
        if schema.format() == TblFmt::Compressed {
            zip_btree_pending()?;
        }
        let schema = schema.clone();
        self.undoable(async move |srv, trx| {
            let table = create_table_low(&srv, &trx, &schema).await?;
            srv.refresh_row_table(table);
            // trx_sys_file_format_max_upgrade: a table of a newer format
            // stamps it in the system tablespace.
            if let Some(t) = srv.dict.table_get_on_id_in_cache(table) {
                srv.file_format_max_upgrade(t.format()).await?;
            }
            Ok((TableId(table), true))
        })
        .await
    }

    /// `ib_table_rename`: takes the exclusive schema latch if it is not
    /// held (and keeps it, as 1.0.6 does). Both names are normalized
    /// ([`normalize_table_name`]) and, as in 1.0.6, not otherwise
    /// checked, except that a new name like `db/#ddl-1` is
    /// `DB_DATA_MISMATCH`. The file gets the new name after the commit.
    pub async fn table_rename(
        &self,
        old_name: &str,
        new_name: &str,
    ) -> Result<()> {
        let old_name = normalize_table_name(old_name).into_owned();
        let new_name = normalize_table_name(new_name).into_owned();
        if is_ddl_name(&new_name) {
            return Err(Error::new(DbErr::DataMismatch));
        }
        let _turn = self.turn().await?;
        if !self.schema_lock_is_exclusive() {
            self.schema_lock_exclusive_low().await?;
        }
        // 1.0.6 refuses it from level 1 on too (`ddl_rename_table`).
        if self.engine.srv()?.cfg.forces(RecoveryLevel::IgnoreCorrupt) {
            return Err(Error::with_context(
                DbErr::Error,
                "tables can't be renamed with force_recovery",
            ));
        }
        self.undoable(async move |srv, trx| {
            let t = trx.itrx()?;
            let table = trx.lookup(&old_name).await?;
            let id = table.ok_or(DbErr::TableNotFound)?.id;
            let ops = SrvDdl::new(&srv, t).await?;
            let taken = trx.take_latch();
            let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
            // As in `index_create`. 1.0.6 sets no mark, and rolls the rename
            // back after a crash when it may have loaded the table.
            if t.lock_inner().dict_operation == TrxDictOp::None {
                t.set_dict_operation(TrxDictOp::Index, 0);
            }
            let (old, new) = (old_name.as_bytes(), new_name.as_bytes());
            let r = ops.ddl().rename_table(latch, &ops.dtrx, old, new).await;
            r.map_err(ddl_err)?;
            srv.refresh_row_table(id);
            Ok(())
        })
        .await
    }

    /// `ib_table_drop`: needs the exclusive schema latch.
    /// `DB_TABLE_NOT_FOUND` if the table does not exist. The name is
    /// normalized ([`normalize_table_name`]).
    ///
    /// Unlike in 1.0.6, a cursor that has the table open doesn't put off the
    /// drop. It can read on until it is closed, but every change of a row
    /// and every read that locks rows fails with `DB_TABLE_NOT_FOUND`, also
    /// in this transaction. The pages or the file of the table become free
    /// after the commit, once no such cursor is open. A rollback brings the
    /// table back.
    ///
    /// Also unlike in 1.0.6, which throws the locks of others away, this waits
    /// until no other transaction has a lock on the table (one that has
    /// changed or locked rows has one until it ends), or is changing the
    /// tables that its foreign keys refer to. It can fail with
    /// `DB_LOCK_WAIT_TIMEOUT` or `DB_DEADLOCK`. One case of a deadlock: this
    /// transaction has dropped a child and drops the parent, too, while
    /// another one is waiting to change the parent.
    /// [`Engine::database_drop`] of both doesn't have it.
    ///
    /// [`Engine::database_drop`]: super::Engine::database_drop
    pub async fn table_drop(&self, name: &str) -> Result<()> {
        let _turn = self.require_exclusive().await?;
        let name = normalize_table_name(name).into_owned();
        self.undoable(async move |srv, trx| {
            trx.lock_to_drop(&srv, &name, false).await?;
            // It is cached now, unless its definition is damaged.
            let name = name.as_bytes();
            let table = srv.dict.table_check_if_in_cache(name);
            if let Some(t) = &table
                && is_hidden(&srv, Some(&trx), t.shared.ddl_trx())
            {
                return Err(Error::new(DbErr::TableNotFound));
            }
            let ops = SrvDdl::new(&srv, trx.itrx()?).await?;
            trx.mark_ddl()?;
            let taken = trx.take_latch();
            let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
            let (ddl, locked) = (ops.ddl(), trx.locked_by_others(&srv)?);
            let r = ddl
                .drop_any_table(latch, &ops.dtrx, name, false, locked)
                .await;
            if let Some(t) = table {
                srv.refresh_row_table(t.id);
            }
            r.map_err(ddl_err)
        })
        .await
    }

    /// Drops all tables of a database, whose name `db` ends in `/`.
    pub(crate) async fn drop_tables_of(&self, db: String) -> Result<()> {
        let _turn = self.require_exclusive().await?;
        self.undoable(async move |srv, trx| {
            trx.lock_to_drop(&srv, &db, true).await?;
            let ops = SrvDdl::new(&srv, trx.itrx()?).await?;
            trx.mark_ddl()?;
            let taken = trx.take_latch();
            let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
            let db = db.as_bytes();
            let ddl = ops.ddl();
            let locked = trx.locked_by_others(&srv)?;
            let mut r = ddl.drop_database(latch, &ops.dtrx, db, locked).await;
            if r.is_ok() && srv.vars.file_per_table.load(Ordering::Relaxed) {
                r = ddl.drop_directory(&ops.dtrx, db).await;
            }
            for t in srv.dict.tables_lru() {
                srv.refresh_row_table(t.id);
            }
            r.map_err(ddl_err)
        })
        .await
    }

    /// Locks table `name`, or with `database` all tables of database `name`,
    /// until the transaction ends. They are to be dropped, and nobody else can
    /// change their rows while that can still be undone. Also locks the other
    /// tables that their foreign keys refer to: a check doesn't find the rows
    /// of a dropped table, and a rollback of the drop would bring them back
    /// without their parents. Not in 1.0.6.
    ///
    /// The schema latch is released during a lock wait, so that others can
    /// add tables and foreign keys and change names. That is why this starts
    /// again until there is nothing left to lock.
    async fn lock_to_drop(
        &self,
        srv: &Srv,
        name: &str,
        database: bool,
    ) -> Result<()> {
        let mut locked = HashSet::new();
        loop {
            let n = locked.len();
            let mut left = Vec::new();
            let names = match database {
                true => self.tables_of(srv, name).await?,
                false => vec![DictName::from(name.as_bytes())],
            };
            for name in names {
                if let Some(t) = self.lookup_to_drop(srv, &name).await? {
                    let f = srv.dict.table_foreigns(&t).0.into_iter();
                    let parents = f.map(|f| f.referenced_table_name);
                    let parents: Vec<_> =
                        parents.filter(|p| *p != t.name).collect();
                    left.push((t, parents));
                }
            }
            let name = |(t, _): &(Arc<DictTable>, _)| t.name.clone();
            let dropped: HashSet<_> = left.iter().map(name).collect();
            while !left.is_empty() {
                // Parents first, as a cascade locks them, too.
                let names: HashSet<_> = left.iter().map(name).collect();
                let (mut later, mut now): (Vec<_>, Vec<_>) = left
                    .into_iter()
                    .partition(|(_, p)| p.iter().any(|p| names.contains(p)));
                if now.is_empty() {
                    // They refer to each other.
                    now.extend(later.pop());
                }
                for (t, parents) in now {
                    for p in parents.iter().filter(|&p| !dropped.contains(p)) {
                        if let Some(p) = self.lookup_to_drop(srv, p).await?
                            && locked.insert((p.id, LockMode::S))
                        {
                            self.lock_table_wait(p.id, LockMode::S).await?;
                        }
                    }
                    // It may be gone after a wait. The next round sees that.
                    let now = self.lookup_to_drop(srv, &t.name).await?;
                    if now.is_some_and(|n| n.id == t.id)
                        && locked.insert((t.id, LockMode::X))
                    {
                        self.lock_table_wait(t.id, LockMode::X).await?;
                    }
                }
                left = later;
            }
            if locked.len() == n {
                return Ok(());
            }
        }
    }

    /// [`Self::lookup`] for a DROP: also finds a table whose file is missing.
    /// `None` for one with a damaged definition, which nobody can use.
    async fn lookup_to_drop(
        &self,
        srv: &Srv,
        name: &DictName,
    ) -> Result<Option<Arc<DictTable>>> {
        let taken = self.take_latch();
        let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
        let g = latch.mutex_guard().ok_or(DbErr::SchemaNotLocked)?;
        let t = match srv.loader().table_get_low(g, name.as_bytes()).await {
            Err(e) if e.is_damage() => None,
            r => r.map_err(ddl_err)?,
        };
        if let Some(t) = &t {
            srv.refresh_row_table(t.id);
        }
        Ok(t.filter(|t| {
            !t.dropped && !is_hidden(srv, Some(self), t.shared.ddl_trx())
        }))
    }

    /// Whether another transaction has a lock on a table.
    fn locked_by_others(&self, srv: &Srv) -> Result<impl Fn(u64) -> bool> {
        let (own, locks) = (self.itrx()?.id(), srv.lock_sys.clone());
        Ok(move |table_id| {
            locks.table_locks(table_id).iter().any(|l| l.trx_id.0 != own)
        })
    }

    /// The names of the tables of a database, whose name `db` ends in `/`.
    async fn tables_of(&self, srv: &Srv, db: &str) -> Result<Vec<DictName>> {
        let taken = self.take_latch();
        let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
        let g = latch.mutex_guard().ok_or(DbErr::SchemaNotLocked)?;
        let mut all = srv.loader().table_names(g).await.map_err(ddl_err)?;
        all.retain(|n| n.as_bytes().starts_with(db.as_bytes()));
        Ok(all)
    }

    /// Marks the transaction as one with DDL, which recovery rolls back before
    /// it loads the dictionary. The mark of a CREATE TABLE stays.
    pub(super) fn mark_ddl(&self) -> Result<()> {
        let t = self.itrx()?;
        if t.lock_inner().dict_operation == TrxDictOp::None {
            t.set_dict_operation(TrxDictOp::Index, 0);
        }
        Ok(())
    }

    /// `ib_index_schema_create`: a standalone index definition on an
    /// existing table, for [`Self::index_create`]. Errors:
    /// `DB_SCHEMA_NOT_LOCKED`, `DB_INVALID_INPUT` (`GEN_CLUST_INDEX`),
    /// `DB_TABLE_NOT_FOUND`, `DB_DUPLICATE_KEY` (index name exists). The
    /// table name is normalized ([`normalize_table_name`]).
    pub async fn index_schema_create(
        &self,
        name: &str,
        table_name: &str,
    ) -> Result<IndexSchema> {
        let _turn = self.require_exclusive().await?;
        IndexSchema::new(name, table_name)?;
        let table_name = &*normalize_table_name(table_name);
        let Some(table) = self.lookup(table_name).await? else {
            return Err(Error::new(DbErr::TableNotFound));
        };
        if table.index_on_name(name.as_bytes()).is_some() {
            return Err(Error::new(DbErr::DuplicateKey));
        }
        let cols = (0..table.n_user_cols())
            .map(|i| {
                let c = &table.cols[i];
                (
                    table.col_names[i].to_string(),
                    ColType::try_from(c.mtype).unwrap_or(ColType::Sys),
                )
            })
            .collect();
        IndexSchema::standalone(name, table.name.to_string().as_str(), cols)
    }

    /// `ib_index_create`: builds the index from the table's rows and
    /// returns its packed id. A clustered definition (which 1.0.6 handles
    /// by copying the table) is `DB_UNSUPPORTED`.
    pub async fn index_create(&self, schema: &IndexSchema) -> Result<IndexId> {
        let _turn = self.require_exclusive().await?;
        if schema.is_clustered() {
            return Err(Error::unsupported(
                "ib_index_create of a clustered index (table rebuild)",
            ));
        }
        let schema = schema.clone();
        self.undoable(async move |srv, trx| {
            let t = trx.itrx()?;
            let Some(table) = trx.lookup(schema.table_name()).await? else {
                return Err(Error::new(DbErr::TableNotFound));
            };
            if table.zip_size() != 0 {
                zip_btree_pending()?;
            }
            // ib_create_secondary_index: S lock on the table, then the
            // index.
            let table_id = trx.lock_table_ddl(&table, LockMode::S).await?;
            let format = new_index_format(&srv, &table).await?;
            let ops = SrvDdl::new(&srv, t).await?;
            // The mark of an earlier CREATE or DROP TABLE stays.
            if t.lock_inner().dict_operation == TrxDictOp::None {
                t.set_dict_operation(TrxDictOp::Index, 0);
            }
            let name = table.name.to_string();
            let proto = index_proto(&name, &schema, false, format);
            let taken = trx.take_latch();
            let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
            let r = ops.ddl().create_index(latch, &ops.dtrx, proto).await;
            drop(taken);
            let index = r.map_err(ddl_err)?;
            let rt =
                srv.refresh_row_table(table_id).ok_or(DbErr::TableNotFound)?;
            match build_index(&srv, t, &rt, index.id).await {
                Ok(()) => {}
                // 1.0.6 (`ib_create_secondary_index`) overwrites the build
                // error with the result of re-taking the schema latch and
                // keeps the index. A unique index over duplicate rows thus
                // "succeeds"; its tree stays empty (the duplicates are found
                // while sorting, before any insert) and only rows inserted
                // later go into it. Done the same way for compatibility.
                Err(e) if e.code() == DbErr::DuplicateKey => {
                    tracing::warn!(
                        "ib_index_create: unique index {} over duplicate rows \
                         is left empty, as 1.0.6 does",
                        schema.name()
                    );
                }
                Err(e) => return Err(e),
            }
            Ok(IndexId(pack_index_id(table_id, index.id)?))
        })
        .await
    }

    /// `ib_index_drop`: needs the exclusive schema latch. `DB_TABLE_NOT_FOUND`
    /// if the table or the index does not exist. Unlike 1.0.6, it doesn't
    /// commit the transaction, and it waits until no other transaction has
    /// changed rows of the table, and so it can fail with
    /// `DB_LOCK_WAIT_TIMEOUT` or `DB_DEADLOCK`; the index is then as before.
    ///
    /// `DB_CANNOT_DROP_CONSTRAINT` if a foreign key needs the index, in the
    /// child or the parent, and no other index has its columns first. (One
    /// from columns to the same columns needs two others.) This
    /// also holds if the transaction checks no foreign keys, because the
    /// constraint would stop working for everybody.
    ///
    /// Until the transaction ends, others can't use the table, except for
    /// reads without locks. The pages of the index become free after the
    /// commit, once no cursor on the table from before is open.
    pub async fn index_drop(&self, index_id: IndexId) -> Result<()> {
        let _turn = self.require_exclusive().await?;
        let table_id = index_id.0 >> 32;
        let id = index_id.0 & 0xFFFF_FFFF;
        self.undoable(async move |srv, trx| {
            let t = trx.itrx()?;
            let check = async || {
                let key = Lookup::Id(table_id);
                let table = lookup_table(&srv, Some(&trx), key).await?;
                let table = table.ok_or(DbErr::TableNotFound)?;
                match table.index_on_id(id) {
                    Some(i) if !i.to_be_dropped => {
                        srv.dict
                            .foreigns_without_index(&table, i)
                            .map_err(ddl_err)?;
                        Ok(())
                    }
                    _ => Err(Error::new(DbErr::TableNotFound)),
                }
            };
            check().await?;
            // Not in 1.0.6: running changes hold no latch, and a rollback
            // would bring the index back without them. The schema latch is
            // released during the wait, so that they can end.
            lock_table_wait_low(&srv, t, table_id, LockMode::X).await?;
            check().await?;
            let ops = SrvDdl::new(&srv, t).await?;
            // As in `index_create`.
            if t.lock_inner().dict_operation == TrxDictOp::None {
                t.set_dict_operation(TrxDictOp::Index, 0);
            }
            let taken = trx.take_latch();
            let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
            let r = ops.ddl().drop_index(latch, &ops.dtrx, table_id, id).await;
            drop(taken);
            srv.refresh_row_table(table_id);
            r.map_err(ddl_err)
        })
        .await
    }

    /// `ib_table_schema_visit`: needs the exclusive schema latch. A
    /// `Break` from the visitor ends the walk with `DB_ERROR`. The name
    /// is normalized ([`normalize_table_name`]).
    pub async fn table_schema_visit(
        &self,
        name: &str,
        visitor: &mut dyn SchemaVisitor,
    ) -> Result<()> {
        let turn = self.require_exclusive().await?;
        let Some(table) = self.lookup(&normalize_table_name(name)).await?
        else {
            return Err(Error::new(DbErr::TableNotFound));
        };
        // In C, the visitor can call the API with this transaction.
        drop(turn);
        match visit(&table, visitor) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => Err(Error::new(DbErr::Error)),
        }
    }

    /// `ib_schema_tables_iterate`: calls `visitor` with every table name in
    /// `SYS_TABLES` order; `Break` stops the scan (and is not an error).
    pub async fn schema_tables_iterate(
        &self,
        visitor: &mut dyn FnMut(&str) -> ControlFlow<()>,
    ) -> Result<()> {
        let turn = self.require_exclusive().await?;
        let srv = self.engine.srv()?;
        let taken = self.take_latch();
        let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
        let r = srv
            .loader()
            .table_names(latch.mutex_guard().expect("exclusive"))
            .await;
        drop(taken);
        // As in `table_schema_visit`.
        drop(turn);
        for name in r.map_err(ddl_err)? {
            if visitor(&name.to_string()).is_break() {
                break;
            }
        }
        Ok(())
    }
}

/// `ib_table_schema_visit` without the latch checks.
fn visit(table: &DictTable, v: &mut dyn SchemaVisitor) -> ControlFlow<()> {
    let version = v.version();
    let (fmt, page_size) = table_format(table);
    // 1.0.6 counts every index but a generated clustered index (only the
    // first index can be one), so a secondary index without user columns
    // is counted although the walk below skips it.
    let user_indexes =
        table.indexes.iter().filter(|i| !i.to_be_dropped).count()
            - table.indexes.first().is_some_and(|i| i.n_user_defined_cols == 0)
                as usize;
    if version < SchemaVisitorVersion::Table {
        return ControlFlow::Continue(());
    }
    v.table(
        &table.name.to_string(),
        fmt,
        page_size,
        table.n_cols,
        user_indexes,
    )?;
    if version < SchemaVisitorVersion::TableCol {
        return ControlFlow::Continue(());
    }
    for (i, c) in table.cols.iter().enumerate() {
        v.table_col(
            &table.col_names[i].to_string(),
            ColType::try_from(c.mtype).unwrap_or(ColType::Sys),
            c.len,
            col_attr(c.prtype),
        )?;
    }
    if version < SchemaVisitorVersion::TableAndIndex {
        return ControlFlow::Continue(());
    }
    for index in &table.indexes {
        let n = index.n_user_defined_cols;
        if n == 0 || index.to_be_dropped {
            continue;
        }
        // 1.0.6 passes the unique flag as `clustered` and the clustered
        // flag as `unique` (the arguments are swapped in api0api.c);
        // programs depend on it, so this does the same.
        v.index(
            &index.name.to_string(),
            index.is_unique(),
            index.is_clust(),
            n,
        )?;
        if version >= SchemaVisitorVersion::TableAndIndexCol {
            for f in &index.fields[..n] {
                v.index_col(&f.name.to_string(), f.prefix_len as u32)?;
            }
        }
    }
    ControlFlow::Continue(())
}

/// Commits `t`, or rolls it back if that fails: its handle is gone, or will be,
/// so nobody else can end it. Not once it is committed, and only the log
/// couldn't be written. Without a free frame, the rollback would have to wait
/// for one, too, and is left to the drop of the handle.
pub(crate) async fn commit_or_undo(
    srv: &Srv,
    t: &ITrx,
) -> std::result::Result<Option<Lsn>, innodb0types::DbErr> {
    let r = t.commit_with_lsn().await;
    let no_frame = matches!(r, Err(innodb0types::DbErr::OutOfMemory));
    if r.is_err() && !no_frame && t.state() == ITrxState::Active {
        let mut undo = srv.row_env().undoer();
        if let Err(e) = t.rollback(&mut undo).await {
            tracing::error!("rollback after a commit: {e:?}");
        }
    }
    r
}

/// [`Trx::lock_table_wait`], in an operation that ends even if its caller
/// drops it.
async fn lock_table_wait_low(
    srv: &Srv,
    t: &Arc<ITrx>,
    table_id: u64,
    mode: LockMode,
) -> std::result::Result<(), innodb0types::DbErr> {
    let _running = srv.trx_sys.begin_read()?;
    t.start_if_not_started().await?;
    let handle = trx_handle(t);
    // The trees of a table that is dropped during the wait stay, as for an
    // open cursor. Nobody waits for a table that is gone already.
    let table = srv.dict.table_get_on_id_in_cache(table_id);
    let table = table.ok_or(innodb0types::DbErr::TablespaceDeleted)?;
    let _open = OpenHandle::new(table.shared.clone());
    let r = loop {
        match srv.lock_sys.lock_table(0, &handle, table_id, mode) {
            Ok(LockStatus::Granted) => break Ok(()),
            Ok(LockStatus::Waiting(w)) => {
                // srv_suspend_user_thread: the dictionary latch is not
                // held during the wait. The lock's owner may need the
                // dictionary mutex to finish.
                if let Err(e) = srv.row_env().suspend(t, Some(w)).await {
                    break Err(e);
                }
            }
            Err(e) => break Err(e),
        }
    };
    match r {
        Ok(()) => Ok(()),
        Err(e) => {
            let env = srv.row_env();
            Err(env.handle_error(t, e, None).await)
        }
    }
}

/// `ib_table_create` after the checks: the table, then its clustered
/// index (the declared one or `GEN_CLUST_INDEX`) under an X lock, then
/// the secondary indexes. Returns the table id.
pub(super) async fn create_table_low(
    srv: &Srv,
    trx: &Trx,
    schema: &TableSchema,
) -> Result<u64> {
    let t = trx.itrx()?;
    let ops = SrvDdl::new(srv, t).await?;
    let taken = trx.take_latch();
    let latch = taken.get().ok_or(DbErr::SchemaNotLocked)?;
    let ddl = ops.ddl();
    let table = ddl
        .create_table(latch, &ops.dtrx, table_proto(schema))
        .await
        .map_err(ddl_err)?;
    srv.refresh_row_table(table.id);
    let name = schema.name();
    let format = new_index_format(srv, &table).await?;
    let clust = match schema.clustered_index() {
        Some(c) => index_proto(name, c, true, format),
        None => gen_clust_proto(name, format),
    };
    lock_table_wait_low(srv, t, table.id, LockMode::X).await?;
    ddl.create_index(latch, &ops.dtrx, clust).await.map_err(ddl_err)?;
    for s in schema.indexes().iter().filter(|i| !i.is_clustered()) {
        let proto = index_proto(name, s, false, format);
        ddl.create_index(latch, &ops.dtrx, proto).await.map_err(ddl_err)?;
    }
    Ok(table.id)
}

/// What [`Trx::try_commit`] leaves to do.
enum ShortCommit<'t> {
    /// Nothing: no log has to be written.
    Ended(Result<Option<Lsn>>),
    /// The write of the log, which ends even if it is dropped.
    Writes(Finish<'t, Option<Lsn>>),
}

/// The end of a short commit, after the write of its log.
fn after_short_commit(srv: &Srv) {
    srv.count_commit_log_write();
    let purge_due = srv.trx_sys.take_purge_due();
    #[cfg(test)]
    let purge_due = purge_due && !is_planted(Plant::PurgeNotWoken);
    if purge_due {
        srv.wake_purge_for_logs();
    }
}

impl Drop for Trx {
    fn drop(&mut self) {
        let Some(t) = self.trx.take() else { return };
        if self.handed_over.get() {
            return;
        }
        // Kept for the first try of the rollback, as in `release`. But the
        // rollback of a dropped statement that still runs may have to give the
        // shared latch back.
        let latch = match t.owner_latch_mode() {
            Some(false) if t.is_abandoned() => None,
            _ => t.take_owner_latch(),
        };
        if t.state() == ITrxState::NotStarted && !t.is_abandoned() {
            return;
        }
        // ib_trx_release of an active transaction: roll it back.
        let Ok(srv) = self.engine.srv().cloned() else { return };
        let Ok(_running) = srv.trx_sys.begin_operation() else {
            t.take_owner_latch();
            return;
        };
        Abandoned { srv, t, last_try: false }.roll_back(latch);
    }
}

/// A transaction whose handle was dropped, during its rollback in the
/// background. If that panics, it is tried once more: nobody else can end the
/// transaction.
struct Abandoned {
    srv: Arc<Srv>,
    t: Arc<ITrx>,
    last_try: bool,
}

impl Abandoned {
    fn roll_back(self, latch: Option<DictLatch>) {
        self.srv.trx_sys.clone().spawn(async move {
            let Abandoned { srv, t, .. } = &self;
            t.wait_unfinished().await;
            // A dropped operation may have had the latch.
            let latch = latch.or_else(|| t.take_owner_latch());
            // Nobody reads with it any more, and purge would wait for it.
            t.close_read_view();
            let undoer = || srv.row_env().undoer();
            // An error is logged.
            let _ = t.rollback_until_done(latch, undoer).await;
        });
    }
}

impl Drop for Abandoned {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let id = self.t.id();
        if self.last_try {
            tracing::error!(
                "the rollback of transaction {id} has panicked again: it \
                 stays open with its changes and locks until the next start"
            );
            return;
        }
        tracing::error!(
            "the rollback of transaction {id} has panicked, and is tried once \
             more"
        );
        let (srv, t) = (self.srv.clone(), self.t.clone());
        Abandoned { srv, t, last_try: true }.roll_back(None);
    }
}

/// The compressed tables of a 1.0.6 database can be used, but by decision
/// `ib_table_create` of an `IB_TBL_COMPRESSED` schema and `ib_index_create`
/// on a compressed table return `DB_UNSUPPORTED`.
fn zip_btree_pending() -> Result<()> {
    Err(Error::unsupported(
        "creating the B-tree of a compressed table (btr_create on a \
         compressed page)",
    ))
}
