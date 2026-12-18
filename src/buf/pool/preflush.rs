//! The log's view of the pool: [`Preflush`] for [`HashPool`] and
//! [`BufPool`], so log margins (`log_free_check`), checkpoints and the
//! log background task flush the pool's oldest pages and checkpoint at
//! the pool's real oldest modification.
//!
//! ref: log/log0log.c `log_preflush_pool_modified_pages`,
//! `buf_pool_get_oldest_modification`, `fil_flush_file_spaces`.

use super::{api::BufferPool, dispatch::BufPool, hash::HashPool, vm::VmPool};
use crate::{
    fil::fil0types::FilType,
    innodb::innodb0types::Lsn,
    log::log0log::{Preflush, PreflushFuture},
};

impl Preflush for HashPool {
    fn oldest_modification(&self) -> Option<Lsn> {
        BufferPool::oldest_modification(self)
    }

    /// Flushes every page with `oldest_modification < lsn_limit` that is
    /// not X-latched (one pass; pages under X are left for the next call,
    /// as 1.0.6 leaves io-fixed blocks). The batch runs in the caller's
    /// task whether or not `sync` is set: the log's margin loop retries
    /// without yielding, so a batch spawned elsewhere might never run on
    /// a current-thread runtime. This pool allows concurrent batches
    /// (pages being written are skipped), so the result is always `true`.
    fn flush_list(
        &self,
        lsn_limit: Lsn,
        _sync: bool,
    ) -> PreflushFuture<'_, bool> {
        Box::pin(async move {
            self.preflush(lsn_limit).await?;
            Ok(true)
        })
    }

    fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
        Box::pin(self.fil().flush_file_spaces(FilType::FilTablespace))
    }
}

impl Preflush for VmPool {
    fn oldest_modification(&self) -> Option<Lsn> {
        BufferPool::oldest_modification(self)
    }

    /// As for `HashPool`: one pass in the caller's task.
    fn flush_list(
        &self,
        lsn_limit: Lsn,
        _sync: bool,
    ) -> PreflushFuture<'_, bool> {
        Box::pin(async move {
            self.preflush(lsn_limit).await?;
            Ok(true)
        })
    }

    fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
        Box::pin(self.fil().flush_file_spaces(FilType::FilTablespace))
    }
}

impl Preflush for BufPool {
    fn oldest_modification(&self) -> Option<Lsn> {
        BufferPool::oldest_modification(self)
    }

    fn flush_list(
        &self,
        lsn_limit: Lsn,
        sync: bool,
    ) -> PreflushFuture<'_, bool> {
        match self {
            BufPool::Hash(p) => Preflush::flush_list(p, lsn_limit, sync),
            BufPool::Vm(p) => Preflush::flush_list(p, lsn_limit, sync),
        }
    }

    fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
        match self {
            BufPool::Hash(p) => p.sync_data_files(),
            BufPool::Vm(p) => p.sync_data_files(),
        }
    }
}
