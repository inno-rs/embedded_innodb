//! The write-ahead-log hook of the flusher (design 3.4).
//!
//! Before any page of a write batch reaches disk, the flusher calls
//! [`WalFlush::flush_up_to`] once with the largest `newest_modification`
//! in the batch. Until the redo layer (L3) provides the real
//! `log.flush_up_to`, the pool runs with the interim [`LsnSource`] (an
//! in-memory monotonic LSN counter that callers use to stamp their
//! modifications) and [`NoRedo`] (`flushed_lsn() == current`). Flush-list
//! order, checkpoint queries and the WAL assertion are exercised for real;
//! crash safety is not claimed until L3 plugs in its own `WalFlush`.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use super::runtime::BoxFuture;
use crate::innodb::innodb0types::{DbErr, Lsn};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};

/// `LOG_START_LSN` of 1.0.6 (`include/log0log.h`): the first LSN.
pub const LOG_START_LSN: Lsn = 8192;

/// The log, as seen by the flusher.
pub trait WalFlush: Send + Sync + fmt::Debug {
    /// Make the log durable up to at least `lsn` (`log_write_up_to(lsn,
    /// LOG_WAIT_ALL_GROUPS, TRUE)`).
    fn flush_up_to(&self, lsn: Lsn) -> BoxFuture<'_, Result<(), DbErr>>;

    /// The LSN up to which the log is durable.
    fn flushed_lsn(&self) -> Lsn;
}

/// Interim LSN allocator (design 3.4): hands out increasing, non-empty LSN
/// ranges. Becomes the log's LSN once L3 lands.
#[derive(Debug)]
pub struct LsnSource {
    next: AtomicU64,
}

impl Default for LsnSource {
    fn default() -> Self {
        Self::new(LOG_START_LSN)
    }
}

impl LsnSource {
    /// Start at `lsn`.
    pub fn new(lsn: Lsn) -> Self {
        Self { next: AtomicU64::new(lsn) }
    }

    /// Reserve `len` (> 0) bytes of log: returns `(start, end)`.
    pub fn alloc(&self, len: u64) -> (Lsn, Lsn) {
        let len = len.max(1);
        let start = self.next.fetch_add(len, Ordering::AcqRel);
        (start, start + len)
    }

    /// The next LSN to be handed out (= the end of the log).
    pub fn current(&self) -> Lsn {
        self.next.load(Ordering::Acquire)
    }
}

/// Interim `WalFlush` with no redo: everything allocated is "durable".
#[derive(Debug, Clone)]
pub struct NoRedo {
    lsn: Arc<LsnSource>,
}

impl NoRedo {
    /// Over `lsn`.
    pub fn new(lsn: Arc<LsnSource>) -> Self {
        Self { lsn }
    }

    /// The LSN source.
    pub fn lsn_source(&self) -> &Arc<LsnSource> {
        &self.lsn
    }
}

impl WalFlush for NoRedo {
    fn flush_up_to(&self, lsn: Lsn) -> BoxFuture<'_, Result<(), DbErr>> {
        let cur = self.lsn.current();
        Box::pin(async move {
            debug_assert!(
                lsn <= cur,
                "flush_up_to({lsn}) beyond the end of the log ({cur})"
            );
            Ok(())
        })
    }

    fn flushed_lsn(&self) -> Lsn {
        self.lsn.current()
    }
}

/// The real redo log (`src/log`) as the flusher's WAL hook:
/// `flush_up_to` is `Log::flush_up_to` (write + fsync, shared by
/// concurrent callers) and the durable LSN is `flushed_to_disk_lsn`.
#[derive(Clone)]
pub struct RedoWal(pub Arc<crate::log::log0log::Log>);

impl fmt::Debug for RedoWal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedoWal")
            .field("flushed_to_disk_lsn", &self.0.flushed_to_disk_lsn())
            .finish()
    }
}

impl WalFlush for RedoWal {
    fn flush_up_to(&self, lsn: Lsn) -> BoxFuture<'_, Result<(), DbErr>> {
        #[cfg(test)]
        if is_planted(Plant::PageBeforeLog) {
            return Box::pin(async { Ok(()) });
        }
        Box::pin(self.0.flush_up_to(lsn))
    }

    fn flushed_lsn(&self) -> Lsn {
        // Or a debug assertion of the flush would find the bug.
        #[cfg(test)]
        if is_planted(Plant::PageBeforeLog) {
            return Lsn::MAX;
        }
        self.0.flushed_to_disk_lsn()
    }
}
