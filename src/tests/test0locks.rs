//! What a test of locks needs and the API doesn't offer: foreign keys, and the
//! locks of a transaction.

use std::sync::Arc;

use crate::{
    api::{Engine, Trx, TrxLevel},
    dict::dict0crea::ForeignKeySpec,
    lock::lock0lock::LockInfo,
    srv::srv0dict::SrvDdl,
    trx::trx0trx::Trx as ITrx,
};

/// A transaction whose locks a test looks at from another thread.
pub struct LocksOf(Arc<ITrx>);

impl LocksOf {
    pub fn new(trx: &Trx) -> LocksOf {
        LocksOf(trx.itrx().unwrap().clone())
    }

    /// Its locks. It has an id, and so locks, only since its first statement
    /// that isn't a read without locks.
    pub fn get(&self, e: &Engine) -> Vec<LockInfo> {
        e.srv().unwrap().lock_sys.trx_locks(self.0.trx_get_id())
    }
}

/// Adds a foreign key to the table `child` in its own transaction.
pub async fn add_foreign_key(e: &Engine, child: &str, key: ForeignKeySpec) {
    let d = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    d.schema_lock_exclusive().await.unwrap();
    {
        let ops = SrvDdl::new(e.srv().unwrap(), d.itrx().unwrap());
        let ops = ops.await.unwrap();
        let taken = d.take_latch();
        ops.ddl()
            .add_foreign_constraints(
                taken.get().unwrap(),
                &ops.dtrx,
                child.as_bytes(),
                &[key],
            )
            .await
            .unwrap();
        drop(taken);
    }
    d.commit().await.unwrap();
}
