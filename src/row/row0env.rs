//! What row operations run against: the B-tree pages, the transaction
//! and lock systems, the row id counter and the tables, plus the error
//! handling of a failed row operation (`ib_handle_errors` of
//! `api/api0misc.c`).

use std::{collections::HashMap, sync::Arc};

use parking_lot::RwLock;

use crate::{
    innodb::innodb0types::DbErr,
    lock::lock0lock::{LockSys, LockWait},
    mtr::mtr0env::PageEnv,
    row::{row0row::RowIdAlloc, row0types::RowTable, row0undo::RowUndoer},
    trx::{trx0sys::TrxSys, trx0trx::Trx, trx0types::TrxSavept},
};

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
    pub tables: Arc<RwLock<HashMap<u64, Arc<RowTable>>>>,
    /// `ses_rollback_on_timeout`: a lock wait timeout rolls back the
    /// whole transaction instead of the statement.
    pub rollback_on_timeout: bool,
}

impl Clone for RowEnv {
    fn clone(&self) -> Self {
        RowEnv {
            io: self.io.clone(),
            sys: self.sys.clone(),
            row_ids: self.row_ids.clone(),
            tables: self.tables.clone(),
            rollback_on_timeout: self.rollback_on_timeout,
        }
    }
}

impl RowEnv {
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
            tables: Arc::new(RwLock::new(HashMap::new())),
            rollback_on_timeout: false,
        }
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

    /// The [`RowUndo`](crate::trx::trx0roll::RowUndo) of this
    /// environment.
    pub fn undoer(&self) -> RowUndoer {
        RowUndoer { env: self.clone() }
    }

    /// The [`RowPurge`](crate::trx::trx0purge::RowPurge) of this
    /// environment.
    pub fn purger(&self) -> crate::row::row0purge::RowPurger {
        crate::row::row0purge::RowPurger { env: self.clone() }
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
        let mut undo = self.undoer();
        let r = match err {
            DbErr::LockWaitTimeout if self.rollback_on_timeout => {
                trx.general_rollback(None, &mut undo).await
            }
            DbErr::LockWaitTimeout
            | DbErr::DuplicateKey
            | DbErr::TooBigRecord
            | DbErr::TooManyConcurrentTrxs
            | DbErr::OutOfFileSpace => match savept {
                Some(s) => trx.general_rollback(Some(s), &mut undo).await,
                None => Ok(()),
            },
            DbErr::Deadlock => trx.general_rollback(None, &mut undo).await,
            _ => Ok(()),
        };
        match r {
            Ok(()) => err,
            Err(e) => e,
        }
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
