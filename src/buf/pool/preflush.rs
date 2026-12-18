//! The log's view of the pool: [`Preflush`] for [`HashPool`] and
//! [`BufPool`], so log margins (`log_free_check`), checkpoints and the
//! log background task flush the pool's oldest pages and checkpoint at
//! the pool's real oldest modification.
//!
//! ref: log/log0log.c `log_preflush_pool_modified_pages`,
//! `buf_pool_get_oldest_modification`, `fil_flush_file_spaces`.

use super::{api::BufferPool, dispatch::BufPool, hash::HashPool};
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
    /// as 1.0.6 leaves io-fixed blocks). This pool allows concurrent
    /// batches (candidates being written are skipped), so the result is
    /// always `true`. With `sync == false` the batch runs on the pool's
    /// runtime and the call returns at once.
    fn flush_list(
        &self,
        lsn_limit: Lsn,
        sync: bool,
    ) -> PreflushFuture<'_, bool> {
        if sync {
            return Box::pin(async move {
                self.flush_list_up_to(lsn_limit, usize::MAX).await?;
                Ok(true)
            });
        }
        self.spawn_flush(lsn_limit);
        Box::pin(async { Ok(true) })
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
        }
    }

    fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
        match self {
            BufPool::Hash(p) => p.sync_data_files(),
        }
    }
}
