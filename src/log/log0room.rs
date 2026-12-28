//! Room in the log for the changes that tasks are going to make.
//!
//! 1.0.6 checks before a mini-transaction whether the log has room
//! (`log_free_check`), and keeps a margin for what ten threads write after
//! their check. More threads can pass the check, and then wait for a latch
//! before they write. Here each task reserves [`LOG_ROOM_PER_TASK`] bytes
//! and gives them back when it has written its log. A task passes only if
//! all that is reserved still fits behind the last checkpoint, so it doesn't
//! matter how many there are.
//!
//! Who has a reservation may hold page latches and never waits for room.
//! Who waits for room holds no page latches. So the others always finish,
//! and then a checkpoint can go on.

use std::sync::Arc;

use crate::{
    innodb::innodb0types::Lsn,
    log::log0log::{
        LOG_CHECKPOINT_EXTRA_FREE, LOG_CHECKPOINT_FREE_PER_THREAD,
    },
    ut::ut0sync::{AtomicBool, AtomicU64, AtomicUsize, Notify, Ordering},
};

/// What a task may write between two checks, with the undo log and the
/// insert buffer: a split of a leaf and of the pages above it.
pub const LOG_ROOM_PER_TASK: u64 = LOG_CHECKPOINT_FREE_PER_THREAD;

/// How much room the log has, and how much of it is reserved.
#[derive(Debug)]
pub(crate) struct LogSpace {
    /// The current LSN.
    lsn: AtomicU64,
    /// No reservation may go beyond this LSN. Behind it are only the
    /// [`LOG_CHECKPOINT_EXTRA_FREE`] and a tenth of the log.
    end: AtomicU64,
    /// The sum of all reservations.
    reserved: AtomicU64,
    /// The tasks that wait for room. Nobody overtakes them.
    n_waiting: AtomicUsize,
    /// A reservation has ended, and somebody waits.
    pub(crate) released: Notify,
    /// `log_sys->check_flush_or_checkpoint`.
    pub(crate) check: AtomicBool,
    /// The largest possible reservation.
    max: u64,
}

impl LogSpace {
    /// For a log of `capacity` usable bytes, or `None` if it has no limit.
    pub(crate) fn new(capacity: Option<u64>) -> Arc<Self> {
        Arc::new(LogSpace {
            lsn: AtomicU64::new(0),
            end: AtomicU64::new(u64::MAX),
            reserved: AtomicU64::new(0),
            n_waiting: AtomicUsize::new(0),
            released: Notify::new(),
            check: AtomicBool::new(true),
            max: capacity.map_or(u64::MAX, |c| c - LOG_CHECKPOINT_EXTRA_FREE),
        })
    }

    pub(crate) fn max(&self) -> u64 {
        self.max
    }

    pub(crate) fn end(&self) -> Lsn {
        self.end.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn reserved(&self) -> u64 {
        self.reserved.load(Ordering::SeqCst)
    }

    /// Called under the log mutex.
    pub(crate) fn set_lsn(&self, lsn: Lsn) {
        self.lsn.store(lsn, Ordering::SeqCst);
    }

    /// Called under the log mutex.
    pub(crate) fn set_checkpoint(&self, lsn: Lsn) {
        self.end.store(lsn.saturating_add(self.max), Ordering::SeqCst);
    }

    /// Reserves `bytes` if they fit and nobody waits.
    pub(crate) fn try_reserve(
        self: &Arc<Self>,
        bytes: u64,
    ) -> Option<LogRoom> {
        if self.n_waiting.load(Ordering::SeqCst) > 0 {
            return None;
        }
        self.reserve(bytes).ok()
    }

    /// Reserves `bytes`. If they don't fit, returns how much is missing.
    pub(crate) fn reserve(
        self: &Arc<Self>,
        bytes: u64,
    ) -> Result<LogRoom, u64> {
        // Who writes log raises the LSN before the reservation ends. So
        // what isn't in this sum any more is in the LSN that is read next.
        let reserved = self.reserved.fetch_add(bytes, Ordering::SeqCst);
        let lsn = self.lsn.load(Ordering::SeqCst);
        let needed = lsn.saturating_add(reserved + bytes);
        let missing = needed.saturating_sub(self.end());
        if missing == 0 {
            Ok(LogRoom(Some((self.clone(), bytes))))
        } else {
            self.reserved.fetch_sub(bytes, Ordering::SeqCst);
            Err(missing)
        }
    }

    /// Lets nobody overtake the caller until the result is dropped.
    pub(crate) fn wait(&self) -> Waiting<'_> {
        self.n_waiting.fetch_add(1, Ordering::SeqCst);
        Waiting(self)
    }
}

pub(crate) struct Waiting<'a>(&'a LogSpace);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.n_waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Room in the log that is reserved until this is dropped.
#[derive(Debug)]
#[must_use = "the room is given back when this is dropped"]
pub struct LogRoom(Option<(Arc<LogSpace>, u64)>);

impl LogRoom {
    /// For a log without a limit.
    pub fn unlimited() -> Self {
        LogRoom(None)
    }
}

impl Drop for LogRoom {
    fn drop(&mut self) {
        if let Some((space, bytes)) = &self.0 {
            space.reserved.fetch_sub(*bytes, Ordering::SeqCst);
            if space.n_waiting.load(Ordering::SeqCst) > 0 {
                space.released.notify_waiters();
            }
        }
    }
}
