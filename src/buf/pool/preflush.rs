//! The log's view of the pool: [`Preflush`] for every [`BufferPool`], so
//! log margins (`log_free_check`), checkpoints and the log background task
//! flush the pool's oldest pages and checkpoint at the pool's real oldest
//! modification.
//!
//! ref: log/log0log.c `log_preflush_pool_modified_pages`,
//! `buf_pool_get_oldest_modification`, `fil_flush_file_spaces`.

use super::api::BufferPool;
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    fil::fil0types::FilType,
    innodb::innodb0types::Lsn,
    log::log0log::{Preflush, PreflushFuture},
};

impl<P: BufferPool> Preflush for P {
    fn oldest_modification(&self) -> Option<Lsn> {
        #[cfg(test)]
        if is_planted(Plant::CheckpointTooFar) {
            return None;
        }
        BufferPool::oldest_modification(self)
    }

    /// With `sync`, flushes every page with `oldest_modification <
    /// lsn_limit` that is not X-latched (one pass; pages under X are left
    /// for the next call, as 1.0.6 leaves io-fixed blocks). Pools allow
    /// concurrent batches (pages being written are skipped), so the result
    /// is always `true`.
    ///
    /// Without `sync`, the log only wants its oldest pages to be younger,
    /// and `lsn_limit` is often just above the oldest one. A whole batch is
    /// written then, and in the background, so that nobody waits for it
    /// until the log needs the room.
    fn flush_list(
        &self,
        lsn_limit: Lsn,
        sync: bool,
    ) -> PreflushFuture<'_, bool> {
        Box::pin(async move {
            BufferPool::preflush(self, lsn_limit, sync).await?;
            Ok(true)
        })
    }

    fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
        Box::pin(self.fil().flush_file_spaces(FilType::FilTablespace))
    }
}
