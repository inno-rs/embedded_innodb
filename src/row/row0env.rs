//! What row operations run against: the B-tree pages, the transaction
//! and lock systems, the row id counter and the tables, plus the error
//! handling of a failed row operation (`ib_handle_errors` of
//! `api/api0misc.c`).

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    btr::btr0blob::btr_blob_log_size,
    data::data0types::DField,
    dict::{
        dict0dict::{DdlLock, DictLatch, DictMutexGuard, DictSys},
        dict0mem::DictTable,
    },
    innodb::innodb0types::{DbErr, SpaceId, UNIV_SQL_NULL},
    lock::{
        lock0lock::{LockSys, LockWait},
        lock0types::LockMode,
    },
    mtr::mtr0env::PageEnv,
    row::{
        row0row::RowIdAlloc,
        row0trx::{lock_status, trx_handle},
        row0types::RowTable,
        row0undo::RowUndoer,
    },
    srv::PageSplit,
    trx::{
        trx0sys::TrxSys,
        trx0trx::Trx,
        trx0types::{TrxSavept, TrxState},
    },
    ut::ut0hash::IdMap,
    ut::ut0sync::{RwLock, select},
};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};

/// The loaded table, `None` if there is none, or an error if it may exist, but
/// couldn't be read.
pub type LoadFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<Option<Arc<DictTable>>, DbErr>> + Send + 'a,
    >,
>;

/// `dict_table_get`: loads a table definition that is not in the
/// dictionary cache (the foreign key checks look up the other table of a
/// constraint by name). INTEGRATION(dict): the engine implements it with
/// `DictLoader::load_table` under the dictionary mutex.
pub trait TableLoader: Send + Sync {
    /// The table called `name`, loaded into the cache, or `None`. `held`
    /// is the dictionary mutex, if the caller has it.
    fn load<'a>(
        &'a self,
        held: Option<&'a DictMutexGuard>,
        name: &'a [u8],
    ) -> LoadFuture<'a>;

    /// `dict_table_get_on_id`: the same for the table with id `id`.
    fn load_on_id<'a>(
        &'a self,
        held: Option<&'a DictMutexGuard>,
        id: u64,
    ) -> LoadFuture<'a>;

    /// Loads the tables `undone` again, whose definitions a rollback undid
    /// (`DictLoader::reload_tables`).
    fn reload<'a>(
        &'a self,
        g: &'a DictMutexGuard,
        undone: &'a [(u64, bool)],
    ) -> Pin<Box<dyn Future<Output = Result<(), DbErr>> + Send + 'a>>;

    /// Deletes tablespace `space` of a table whose creation was undone.
    fn delete_space<'a>(
        &'a self,
        space: SpaceId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// The dictionary as the row layer sees it: the cache (with the foreign
/// key constraints and the dictionary latch) and a loader for tables
/// that are not cached.
#[derive(Clone)]
pub struct RowDict {
    /// The dictionary cache.
    pub sys: Arc<DictSys>,
    /// Loads uncached tables; without one, only cached tables are found.
    pub loader: Option<Arc<dyn TableLoader>>,
}

impl RowDict {
    /// The cache only.
    pub fn new(sys: Arc<DictSys>) -> Self {
        RowDict { sys, loader: None }
    }

    /// `dict_table_get(name, FALSE)` for `trx`, which may hold the
    /// dictionary latch: the cached table, else the loaded one.
    pub async fn table_get(
        &self,
        trx: &Trx,
        name: &[u8],
    ) -> Result<Option<Arc<DictTable>>, DbErr> {
        if let Some(t) = self.sys.table_check_if_in_cache(name) {
            return Ok(Some(t));
        }
        match &self.loader {
            Some(l) => {
                let held = trx.held_dict_latch();
                l.load(held.as_deref().and_then(Option::as_ref), name).await
            }
            None => Ok(None),
        }
    }

    /// The table with id `id` of an undo record, cached or loaded, or `None`
    /// if it is dropped. `held` is the dictionary mutex, if the caller has it.
    /// An error means that the undo has to wait: if the record is skipped, its
    /// change can become permanent.
    pub(crate) async fn table_of_undo(
        &self,
        held: Option<&DictMutexGuard>,
        id: u64,
    ) -> Result<Option<Arc<DictTable>>, DbErr> {
        if let Some(t) = self.sys.table_get_on_id_in_cache(id) {
            return Ok(Some(t));
        }
        #[cfg(test)]
        if is_planted(Plant::UnreadableIsDropped) {
            return Ok(None);
        }
        match &self.loader {
            Some(l) => l.load_on_id(held, id).await,
            None => Ok(None),
        }
    }
}

/// The shared state of the row layer.
pub struct RowEnv {
    /// Where the B-tree pages are: each row operation runs its own
    /// mini-transactions on it. The undo pages are the transaction
    /// system's ([`TrxSys::io`]); with the buffer pool both are the same
    /// pool, in tests they may be separate in-memory spaces.
    pub io: PageEnv,
    /// The transaction system.
    pub sys: TrxSys,
    /// `dict_sys->row_id`.
    pub row_ids: Arc<RowIdAlloc>,
    /// The tables by id, for rollback and purge.
    pub tables: Arc<RwLock<IdMap<u64, Arc<RowTable>>>>,
    /// `ses_rollback_on_timeout`: a lock wait timeout rolls back the
    /// whole transaction instead of the statement. Shared with the variable
    /// of the engine, so that a change counts for the next timeout.
    pub rollback_on_timeout: Arc<AtomicBool>,
    /// How inserts split pages in the prefix format.
    pub page_split: PageSplit,
    /// The dictionary, for foreign key constraints. Without it, a table
    /// with constraints cannot be modified (`DB_ERROR`).
    pub dict: Option<RowDict>,
}

impl Clone for RowEnv {
    fn clone(&self) -> Self {
        RowEnv {
            io: self.io.clone(),
            sys: self.sys.clone(),
            row_ids: self.row_ids.clone(),
            tables: self.tables.clone(),
            rollback_on_timeout: self.rollback_on_timeout.clone(),
            page_split: self.page_split,
            dict: self.dict.clone(),
        }
    }
}

impl RowEnv {
    /// Fails with `DB_TOO_BIG_RECORD` if the log has no room for these
    /// values of one row of `table`, all in one go: the page of the row stays
    /// latched until they are stored, so no checkpoint can pass its first
    /// change. 1.0.6 prints an error and overwrites log that recovery needs.
    pub(crate) fn check_values<'a>(
        &self,
        table: &RowTable,
        values: impl Iterator<Item = &'a DField>,
    ) -> Result<(), DbErr> {
        let max = self.io.max_log_of_values();
        let zip_size = table.dict.zip_size();
        let mut bytes = 0;
        for v in values.filter(|v| v.len != UNIV_SQL_NULL) {
            // The parts that stay in the row count, too.
            bytes += btr_blob_log_size(&v.data[..v.len], zip_size, max);
        }
        if bytes <= max {
            return Ok(());
        }
        tracing::error!(
            "the large values of a row need {bytes} bytes of redo log, but \
             only {max} fit. The log files must be larger to store it"
        );
        Err(DbErr::TooBigRecord)
    }

    /// An environment.
    pub fn new(
        io: impl Into<PageEnv>,
        sys: TrxSys,
        row_ids: Arc<RowIdAlloc>,
    ) -> Self {
        RowEnv {
            io: io.into(),
            sys,
            row_ids,
            tables: Arc::new(RwLock::new(IdMap::default())),
            rollback_on_timeout: Arc::default(),
            page_split: PageSplit::default(),
            dict: None,
        }
    }

    /// With the dictionary `dict` (foreign key constraints).
    pub fn with_dict(mut self, dict: RowDict) -> Self {
        self.dict = Some(dict);
        self
    }

    /// The row layer's descriptors of dictionary table `t`: the registered
    /// ones if they describe this very snapshot of the table, else new
    /// ones (registered in their place).
    pub fn row_table(&self, t: &Arc<DictTable>) -> Arc<RowTable> {
        if let Some(rt) = self.table(t.id)
            && Arc::ptr_eq(&rt.dict, t)
        {
            return rt;
        }
        let rt = Arc::new(RowTable::new(t.clone()));
        self.add_table(rt.clone());
        rt
    }

    /// `srv_suspend_user_thread`: waits for the lock request `wait`
    /// (`Ok`: retry), releasing the dictionary latch that `trx` or its owner
    /// holds for the duration of the wait and taking it again afterwards. If
    /// the caller has dropped the statement, or a shutdown begins, it doesn't
    /// wait (`Interrupted`).
    ///
    /// The DDL lock goes and comes back with the X latch, unless `trx` has
    /// uncommitted DDL. If another transaction keeps it for too long, that is
    /// a `LockWaitTimeout`, and `trx` has no latch any more.
    ///
    /// A DDL keeps the latch, unlike in 1.0.6: it has taken it out of the
    /// transaction, and relies on the dictionary staying as it is.
    pub async fn suspend(
        &self,
        trx: &Trx,
        wait: Option<LockWait>,
    ) -> Result<(), DbErr> {
        let had = trx.set_dict_latch(None).map(|l| l.is_exclusive());
        let owner_had = trx.take_owner_latch().map(|l| l.is_exclusive());
        let wait_and_latch = async {
            let r = select! {
                biased;
                r = Self::wait_lock(wait) => r,
                () = trx.abandoned() => Err(DbErr::Interrupted),
            };
            // Never both: a transaction whose owner has the latch takes none.
            if let (Some(x), Some(d)) = (had.or(owner_had), &self.dict) {
                let l = if x {
                    match self.lock_dictionary(trx).await {
                        Ok(l) => l,
                        Err(e) => return r.and(Err(e)),
                    }
                } else {
                    d.sys.freeze_data_dictionary().await
                };
                if had.is_some() {
                    trx.set_dict_latch(Some(l));
                } else {
                    trx.set_owner_latch(l);
                }
            }
            r
        };
        select! {
            biased;
            r = wait_and_latch => r,
            // Without the latch: an idle transaction may keep it for ever.
            () = self.sys.closing() => Err(DbErr::Interrupted),
        }
    }

    /// The DDL lock. Waits at most `lock_wait_timeout` for a transaction with
    /// uncommitted DDL to end (`LockWaitTimeout`), or until a shutdown
    /// begins (`Interrupted`).
    pub(crate) async fn lock_ddl(&self) -> Result<DdlLock, DbErr> {
        let sys = &self.dict.as_ref().ok_or(DbErr::Error)?.sys;
        let lock = sys.lock_ddl_or(self.sys.closing());
        match self.lock_sys().lock_wait_timeout() {
            Some(d) => tokio::time::timeout(d, lock)
                .await
                .map_err(|_| DbErr::LockWaitTimeout)?,
            None => lock.await,
        }
    }

    /// The X latch of the dictionary for `trx`, with the DDL lock. If a
    /// shutdown begins, this gives up (`Interrupted`).
    pub(crate) async fn lock_dictionary(
        &self,
        trx: &Trx,
    ) -> Result<DictLatch, DbErr> {
        let d = self.dict.as_ref().ok_or(DbErr::Error)?;
        let lock = match trx.ddl_lock() {
            Some(l) => l,
            None => self.lock_ddl().await?,
        };
        // An idle transaction may keep the latch for ever.
        let latch = d.sys.lock_data_dictionary_or(self.sys.closing()).await?;
        Ok(latch.with_ddl_lock(lock))
    }

    /// The lock system.
    pub fn lock_sys(&self) -> &LockSys {
        self.sys.lock_sys()
    }

    /// Registers a table (so that rollback and purge find it by id).
    pub fn add_table(&self, table: Arc<RowTable>) {
        self.tables.write().insert(table.id(), table);
    }

    /// The table with id `id`.
    pub fn table(&self, id: u64) -> Option<Arc<RowTable>> {
        self.tables.read().get(&id).cloned()
    }

    /// Takes the IX lock on `table` for a statement of `trx` that modifies
    /// its rows, then replaces `table` by its current definition: a cursor
    /// can be older than an index, and an index can be created during the
    /// wait for the lock, but not while the lock is held.
    /// `DB_TABLESPACE_DELETED` if the table was rebuilt (truncated) or is
    /// dropped, also if `trx` itself did that.
    pub(crate) fn lock_table_ix(
        &self,
        trx: &Arc<Trx>,
        table: &mut Arc<RowTable>,
        wait: &mut Option<LockWait>,
    ) -> Result<(), DbErr> {
        let st = self.lock_sys().lock_table(
            0,
            &trx_handle(trx),
            table.id(),
            LockMode::IX,
        )?;
        lock_status(st, wait)?;
        let Some(now) = self.table(table.id()) else {
            // Dropped or truncated, or the table of a test.
            return match &self.dict {
                Some(d)
                    if d.sys
                        .table_get_on_id_in_cache(table.id())
                        .is_none() =>
                {
                    Err(DbErr::TablespaceDeleted)
                }
                _ => Ok(()),
            };
        };
        if now.dict.dropped {
            // The undo of the drop brings the table back, but the undo of
            // this change could come first and not find it.
            return Err(DbErr::TablespaceDeleted);
        }
        if !Arc::ptr_eq(&now, table) {
            let (a, b) = (&now.clust().def, &table.clust().def);
            if (a.id, a.space, a.page) != (b.id, b.space, b.page) {
                return Err(DbErr::TablespaceDeleted);
            }
            *table = now;
        }
        Ok(())
    }

    /// The [`RowUndo`](crate::trx::trx0roll::RowUndo) of this
    /// environment.
    pub fn undoer(&self) -> RowUndoer {
        RowUndoer::new(self.clone())
    }

    /// The [`RowPurge`](crate::trx::trx0purge::RowPurge) of this
    /// environment.
    pub fn purger(&self) -> crate::row::row0purge::RowPurger {
        crate::row::row0purge::RowPurger {
            env: self.clone(),
            background: true,
        }
    }

    /// `ib_handle_errors` for an error that is not a lock wait: rolls
    /// back the statement (to `savept`) or the whole transaction as
    /// 1.0.6 does, and returns the error to report.
    pub async fn handle_error(
        &self,
        trx: &Arc<Trx>,
        err: DbErr,
        savept: Option<TrxSavept>,
    ) -> DbErr {
        let (env, t) = (self.clone(), trx.clone());
        let r = trx.finish(async move {
            Err::<(), _>(env.handle_error_low(&t, err, savept).await)
        });
        r.await.unwrap_err()
    }

    async fn handle_error_low(
        &self,
        trx: &Trx,
        err: DbErr,
        savept: Option<TrxSavept>,
    ) -> DbErr {
        // Nothing can commit any more, and the next start rolls back.
        if self.sys.check_open().is_err() {
            return err;
        }
        #[cfg(test)]
        let savept = savept.filter(|_| {
            err != DbErr::OutOfMemory || !is_planted(Plant::NoFrameNotUndone)
        });
        let mut undo = self.undoer();
        let r = match err {
            DbErr::LockWaitTimeout
                if self.rollback_on_timeout.load(Ordering::Relaxed) =>
            {
                trx.general_rollback(None, &mut undo).await
            }
            DbErr::Deadlock | DbErr::LockTableFull => {
                trx.general_rollback(None, &mut undo).await
            }
            // Any other, also a failed read, for which 1.0.6 ends the
            // process: half a statement must not be committed.
            _ => match savept {
                Some(s) => trx.general_rollback(Some(s), &mut undo).await,
                None => Ok(()),
            },
        };
        let e = r.err().unwrap_or(err);
        if trx.is_abandoned() && trx.state() == TrxState::NotStarted {
            // The transaction has ended, and nobody has heard of it. The
            // error can be one inside of a DDL statement.
            let failure = Some((e.clone(), 0));
            trx.set_failure(&mut trx.lock_inner(), failure);
        }
        e
    }

    /// Waits for a lock request kept by a failed attempt. `Ok` means the
    /// operation is to be retried.
    pub async fn wait_lock(wait: Option<LockWait>) -> Result<(), DbErr> {
        match wait {
            Some(w) => w.wait().await,
            // A lock wait without a request: the request was granted
            // in the meantime (or cancelled); retry.
            None => Ok(()),
        }
    }
}
