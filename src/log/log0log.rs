//! The redo log writer.
//!
//! [`Log`] appends mini-transaction record groups to a log buffer of
//! 512-byte blocks, writes the buffer to the log files of one log group and
//! writes checkpoints, producing the same bytes as 1.0.6:
//!
//! * **LSN accounting.** The LSN counts every byte of the block stream,
//!   headers and trailers included: appending `n` record bytes advances the
//!   LSN by `n` plus 16 for every block boundary crossed. A new log starts at
//!   `LOG_START_LSN + LOG_BLOCK_HDR_SIZE` (8204).
//! * **Block headers** are maintained as in `log_write_low` /
//!   `log_close`: a block that fills up gets `DATA_LEN = 512` and the
//!   current checkpoint number, and `FIRST_REC_GROUP` of the block where an
//!   mtr group ends points at where the next group will start.
//! * **Writes** follow `log_write_up_to` / `log_group_write_buf`: the flush
//!   bit is set on the first block of each write, the last (partial) block
//!   is copied one block up so appends can continue during the I/O, block
//!   checksums are stored just before writing, the write is split at file
//!   boundaries, and the file header is written when a write starts at the
//!   beginning of a file's data.
//! * **Checkpoints** follow `log_checkpoint` / `log_group_checkpoint`.
//!
//! # Concurrency
//!
//! The log state (buffer, LSNs) sits behind a short synchronous mutex that
//! is never held across an `.await` (the 1.0.6 log mutex). File writes are
//! serialized by an async mutex: a task that needs the log durable up to
//! some LSN ([`Log::flush_up_to`]) takes it, and then either finds that a
//! write that finished meanwhile already covered its LSN, or writes and
//! fsyncs everything appended so far. That is group commit: one write and
//! one fsync serve every waiter queued behind it. The writing itself runs
//! in a spawned task, so dropping a `flush_up_to` future never leaves a
//! half-finished write behind. On a thread that may wait for the disk
//! ([`is_own_thread`]), a caller that seems to be the only one first polls it
//! once itself, and mostly that is all. If no fsync is needed, every caller on
//! such a thread does so. [`Log::subscribe_flushed`] exposes the flushed LSN as
//! a `watch` channel.
//!
//! A log created with [`Log::new`] has no files ("detached"): writes only
//! advance the bookkeeping. It stands in for the redo log in tests of the
//! legacy buffer pool and needs no runtime.
//!
//! An existing log is opened by recovery
//! ([`recv_recovery_from_checkpoint_start`](crate::log::log0recovery::recv_recovery_from_checkpoint_start)),
//! which returns the `Log` positioned after the last complete mtr group.
//!
//! # Free space
//!
//! [`Log::room`] keeps the group from overwriting log that no checkpoint
//! covers yet: every task reserves room in the log before it writes
//! ([`log0room`](crate::log::log0room)). [`Log::free_check`]
//! (`log_free_check`) makes the room: with the ages of
//! [`log_calc_max_ages`], it writes the log buffer, asks the buffer pool to
//! flush old pages through [`Preflush`], and checkpoints.
//! [`LogBackgroundTask`] does the master thread's periodic log sync and
//! checkpoint.
//!
//! Not yet ported: archiving, and more than one log group.

use std::{
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

use tracing::error;

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{
    fil::fil0fil::Fil,
    innodb::innodb0types::{DbErr, Lsn, UNIV_PAGE_SIZE},
    log::log0block::log_block_get_first_rec_group,
    log::{
        log0block::{
            log_block_init, log_block_set_checkpoint_no,
            log_block_set_data_len, log_block_set_first_rec_group,
            log_block_set_flush_bit, log_block_store_checksum,
        },
        log0group::{Checkpoint, LogGroupGeometry, log_file_header_write},
        log0room::{LogRoom, LogSpace},
        log0types::{
            LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE, LOG_BLOCK_TRL_SIZE,
            LOG_BUF_FLUSH_MARGIN, LOG_BUF_FLUSH_RATIO, LOG_BUF_WRITE_MARGIN,
            LOG_FILE_HDR_SIZE, LOG_START_LSN,
        },
    },
    os::{
        os0file::{CreateMode, OsError},
        os0io::{IoBackend, IoFile, Pending, is_own_thread, with_io_here},
    },
    srv::{srv0conf::FlushMethod, srv0srv::Config},
    ut::{
        ut0probe::probe,
        ut0sync::{
            AsyncMutex, AsyncMutexGuard, AtomicBool, AtomicU64, Handle,
            Instant, JoinHandle, Mutex, Notify, Ordering, SpinMutex, select,
            spawn, timeout_at, watch,
        },
    },
};

pub use crate::log::log0types::LOG_SPACE_FIRST_ID;

#[cfg(all(test, innodb_shuttle))]
#[path = "log0log_shuttle_tests.rs"]
mod shuttle_tests;

/// LSN range of an appended mtr record group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogWriteResult {
    /// LSN of the first byte of the group.
    pub start_lsn: Lsn,
    /// LSN just past the last byte of the group.
    pub end_lsn: Lsn,
}

/// `LOG_CHECKPOINT_FREE_PER_THREAD`.
pub const LOG_CHECKPOINT_FREE_PER_THREAD: u64 = 4 * UNIV_PAGE_SIZE as u64;
/// `LOG_CHECKPOINT_EXTRA_FREE`.
pub const LOG_CHECKPOINT_EXTRA_FREE: u64 = 8 * UNIV_PAGE_SIZE as u64;
/// `LOG_POOL_CHECKPOINT_RATIO_ASYNC`.
pub const LOG_POOL_CHECKPOINT_RATIO_ASYNC: u64 = 32;
/// `LOG_POOL_PREFLUSH_RATIO_SYNC`.
pub const LOG_POOL_PREFLUSH_RATIO_SYNC: u64 = 16;
/// `LOG_POOL_PREFLUSH_RATIO_ASYNC`.
pub const LOG_POOL_PREFLUSH_RATIO_ASYNC: u64 = 8;

/// The free-space thresholds of the log (the `log_sys` fields set by
/// `log_calc_max_ages`). Ages are LSN distances from the current LSN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogAges {
    /// `log_group_capacity`: the group's capacity less 10%.
    pub log_group_capacity: u64,
    /// Above this modification age, flush pages in the background.
    pub max_modified_age_async: u64,
    /// Above this modification age, flush pages before continuing.
    pub max_modified_age_sync: u64,
    /// Above this checkpoint age, checkpoint in the background.
    pub max_checkpoint_age_async: u64,
    /// Above this checkpoint age, checkpoint before continuing.
    pub max_checkpoint_age: u64,
}

/// The thresholds for a group of `geometry`, or `None` if the log is too
/// small for them ("ib_logfiles are too small"; 1.0.6 refuses to start).
///
/// ref: log/log0log.c `log_calc_max_ages`.
pub fn log_calc_max_ages(geometry: &LogGroupGeometry) -> Option<LogAges> {
    let capacity = geometry.capacity();
    let smallest_capacity = capacity - capacity / 10;
    let free = LOG_CHECKPOINT_FREE_PER_THREAD * 10 + LOG_CHECKPOINT_EXTRA_FREE;
    if free >= smallest_capacity / 2 {
        return None;
    }
    // adm_checkpoint_interval is ULINT_MAX: no further limit.
    let margin = smallest_capacity - free;
    let margin = margin - margin / 10;
    Some(LogAges {
        log_group_capacity: smallest_capacity,
        max_modified_age_async: margin
            - margin / LOG_POOL_PREFLUSH_RATIO_ASYNC,
        max_modified_age_sync: margin - margin / LOG_POOL_PREFLUSH_RATIO_SYNC,
        max_checkpoint_age_async: margin
            - margin / LOG_POOL_CHECKPOINT_RATIO_ASYNC,
        max_checkpoint_age: margin,
    })
}

/// A boxed future returned by [`Preflush`] methods.
pub type PreflushFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, DbErr>> + Send + 'a>>;

/// What the log needs from the buffer pool to keep free space in the log
/// group and to place checkpoints. The buffer pool's flusher implements
/// it; [`NoPreflush`] stands for a pool with no dirty pages.
pub trait Preflush: Send + Sync {
    /// The oldest modification LSN of any dirty page, `None` if no page
    /// is dirty (`buf_pool_get_oldest_modification`).
    fn oldest_modification(&self) -> Option<Lsn>;

    /// Write a batch of the oldest dirty pages if the oldest modification of
    /// some is below `lsn_limit` (`buf_flush_batch(BUF_FLUSH_LIST, ULINT_MAX,
    /// lsn_limit)`), and if `sync` wait until the batch is written
    /// (`buf_flush_wait_batch_end`). It may write younger pages too. With `sync`
    /// and `Lsn::MAX`, it writes batches until none is left. `Ok(false)`
    /// with `sync`: there are still such pages, and the caller has to look again
    /// whether it needs them written. Without `sync`, this may end before the
    /// pages are written; an error then says that none can be written any more.
    /// Pages are written only after the log is flushed up to their newest
    /// modification (see [`Log::flush_up_to`]).
    fn flush_list(
        &self,
        lsn_limit: Lsn,
        sync: bool,
    ) -> PreflushFuture<'_, bool>;

    /// Sync the data files (`fil_flush_file_spaces(FIL_TABLESPACE)`).
    fn sync_data_files(&self) -> PreflushFuture<'_, ()>;
}

/// A [`Preflush`] for a buffer pool that is always clean.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPreflush;

impl Preflush for NoPreflush {
    fn oldest_modification(&self) -> Option<Lsn> {
        None
    }

    fn flush_list(
        &self,
        _lsn_limit: Lsn,
        _sync: bool,
    ) -> PreflushFuture<'_, bool> {
        Box::pin(async { Ok(true) })
    }

    fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// The `log_sys` fields of 1.0.6 that this port uses, for the single log
/// group. All methods are synchronous and do no I/O.
pub(crate) struct LogState {
    /// The log buffer (`buf_size` plus slack for the copied-up block).
    pub(crate) buf: Vec<u8>,
    /// Log buffer size as configured (written to checkpoints).
    pub(crate) buf_size: usize,
    /// First free offset in `buf`.
    pub(crate) buf_free: usize,
    /// Recommended maximum of `buf_free`.
    max_buf_free: usize,
    /// First offset in `buf` not yet written to the files.
    pub(crate) buf_next_to_write: usize,
    /// `buf_free` after the copy-up of the running write.
    write_end_offset: usize,
    /// Current LSN.
    pub(crate) lsn: Lsn,
    /// End LSN of the running (or last) write.
    write_lsn: Lsn,
    /// End LSN of the running (or last) write that also fsyncs.
    current_flush_lsn: Lsn,
    /// Log is durable up to here.
    pub(crate) flushed_to_disk_lsn: Lsn,
    /// Log is written (not necessarily synced) up to here.
    pub(crate) written_to_all_lsn: Lsn,
    /// Number of writes in progress (0 or 1).
    n_pending_writes: usize,
    /// How many callers have asked for a write since the last one began.
    n_asked: usize,
    /// `n_asked` when the last write began: the callers that it serves.
    n_served: usize,
    /// A task was started that will write the buffer, and no write has begun
    /// since then. If its runtime ends before it runs, the next write clears
    /// this, whoever asks for it: a commit, the flush of a page, or the task
    /// that writes the log every second.
    will_be_written: bool,
    /// The room for new log, for tasks that don't take the log mutex. Its
    /// `check` is set when `buf_free > max_buf_free` after an append.
    pub(crate) space: Arc<LogSpace>,
    /// Next checkpoint number.
    pub(crate) next_checkpoint_no: u64,
    /// LSN of the last completed checkpoint.
    pub(crate) last_checkpoint_lsn: Lsn,
    /// The pool's oldest modification when that was last asked for. It can
    /// only have become younger.
    oldest_modification: Lsn,
    /// LSN of the checkpoint being written.
    next_checkpoint_lsn: Lsn,
    /// Value for `LOG_CHECKPOINT_FSP_FREE_LIMIT` (MB).
    fsp_free_limit: u32,
    /// Checkpoint block buffer (zeroed once, like the reference's).
    pub(crate) checkpoint_buf: [u8; LOG_BLOCK_SIZE],
    /// The group's geometry.
    pub(crate) geometry: LogGroupGeometry,
    /// `group->lsn`: an LSN whose group offset is known.
    group_lsn: Lsn,
    /// `group->lsn_offset`.
    group_lsn_offset: u64,
    /// First block of each file's header (zeroed once).
    file_header_bufs: Vec<[u8; LOG_BLOCK_SIZE]>,
    /// Free-space thresholds; `None` if the group is too small for them
    /// (then no margins are kept).
    pub(crate) ages: Option<LogAges>,
    /// The checkpoint-age warning was printed.
    printed_checkpoint_warning: bool,
}

/// One positional write to a log file.
#[derive(Debug)]
pub(crate) struct IoOp {
    pub(crate) file: usize,
    pub(crate) offset: u64,
    pub(crate) bytes: Vec<u8>,
}

impl LogState {
    /// ref: log/log0log.c `innobase_log_init` + `log_group_init`.
    pub(crate) fn new(buf_size: usize, geometry: LogGroupGeometry) -> Self {
        assert!(
            buf_size >= 4 * LOG_BLOCK_SIZE
                && buf_size.is_multiple_of(LOG_BLOCK_SIZE)
        );
        let ages = log_calc_max_ages(&geometry);
        let mut st = Self {
            buf: vec![0; buf_size + 2 * LOG_BLOCK_SIZE],
            buf_size,
            buf_free: 0,
            max_buf_free: (buf_size / LOG_BUF_FLUSH_RATIO)
                .saturating_sub(LOG_BUF_FLUSH_MARGIN),
            buf_next_to_write: 0,
            write_end_offset: 0,
            lsn: LOG_START_LSN,
            write_lsn: 0,
            current_flush_lsn: 0,
            flushed_to_disk_lsn: 0,
            written_to_all_lsn: LOG_START_LSN,
            n_pending_writes: 0,
            n_asked: 0,
            n_served: 0,
            will_be_written: false,
            space: LogSpace::new(ages.map(|a| a.log_group_capacity)),
            next_checkpoint_no: 0,
            last_checkpoint_lsn: LOG_START_LSN,
            oldest_modification: 0,
            next_checkpoint_lsn: 0,
            fsp_free_limit: 0,
            checkpoint_buf: [0; LOG_BLOCK_SIZE],
            geometry,
            group_lsn: LOG_START_LSN,
            group_lsn_offset: LOG_FILE_HDR_SIZE as u64,
            file_header_bufs: vec![
                [0; LOG_BLOCK_SIZE];
                geometry.n_files as usize
            ],
            ages,
            printed_checkpoint_warning: false,
        };
        log_block_init(&mut st.buf, st.lsn);
        log_block_set_first_rec_group(&mut st.buf, LOG_BLOCK_HDR_SIZE);
        st.buf_free = LOG_BLOCK_HDR_SIZE;
        st.lsn = LOG_START_LSN + LOG_BLOCK_HDR_SIZE as Lsn;
        st.space.set_lsn(st.lsn);
        st.space.set_checkpoint(st.last_checkpoint_lsn);
        st
    }

    /// The state after recovery: the log continues at `lsn`, in the last
    /// block read back from the files (`last_block`, the block containing
    /// `lsn`); `checkpoint_lsn` is the checkpoint recovery started from.
    ///
    /// ref: log/log0recv.c `recv_recovery_from_checkpoint_start_func`
    /// (after `recv_synchronize_groups`), `log_group_set_fields`.
    pub(crate) fn recovered(
        buf_size: usize,
        geometry: LogGroupGeometry,
        lsn: Lsn,
        last_block: &[u8],
        checkpoint_lsn: Lsn,
        next_checkpoint_no: u64,
        group_lsn_offset: u64,
    ) -> Self {
        let mut st = Self::new(buf_size, geometry);
        st.buf.fill(0);
        st.buf[..LOG_BLOCK_SIZE]
            .copy_from_slice(&last_block[..LOG_BLOCK_SIZE]);
        st.lsn = lsn;
        st.buf_free = (lsn % LOG_BLOCK_SIZE as Lsn) as usize;
        st.buf_next_to_write = st.buf_free;
        st.written_to_all_lsn = lsn;
        // Recovery fsynced the log that it found.
        st.flushed_to_disk_lsn = lsn;
        st.write_lsn = lsn;
        st.current_flush_lsn = lsn;
        st.last_checkpoint_lsn = checkpoint_lsn;
        st.next_checkpoint_no = next_checkpoint_no;
        st.group_lsn = lsn;
        st.group_lsn_offset = group_lsn_offset;
        st.space.set_lsn(lsn);
        st.space.set_checkpoint(checkpoint_lsn);
        st
    }

    fn block_start(&self) -> usize {
        self.buf_free - self.buf_free % LOG_BLOCK_SIZE
    }

    /// Append a closed mtr record group. Returns its LSN range.
    ///
    /// The buffer grows if the group doesn't fit, because a mini-transaction
    /// that has changed pages can't wait any more. Who begins one waits instead
    /// ([`Self::is_overfull`]), and so does who writes a large value, after each
    /// of its pages. So it grows at most by what the others can write that have
    /// begun already.
    ///
    /// ref: mtr/mtr0mtr.c `mtr_log_reserve_and_write`.
    pub(crate) fn append(&mut self, data: &[u8]) -> LogWriteResult {
        // Two blocks for the copy of the last one, which each write makes.
        let len_upper_limit = LOG_BUF_WRITE_MARGIN + (5 * data.len()) / 4;
        let end = self.buf_free + len_upper_limit + 2 * LOG_BLOCK_SIZE;
        if end > self.buf.len() {
            // The writes have copied what they need.
            self.buf.resize(end.next_multiple_of(LOG_BLOCK_SIZE), 0);
        }
        if let Some(r) = self.reserve_and_write_fast(data) {
            return r;
        }
        let start_lsn = self.lsn;
        self.write_low(data);
        let end_lsn = self.close();
        LogWriteResult { start_lsn, end_lsn }
    }

    /// Whether the buffer holds more than it should. New mini-transactions wait
    /// for a write then.
    fn is_overfull(&self) -> bool {
        self.buf_free > self.buf_size
    }

    /// ref: include/log0log.ic `log_reserve_and_write_fast`.
    fn reserve_and_write_fast(
        &mut self,
        data: &[u8],
    ) -> Option<LogWriteResult> {
        let data_len = data.len() + self.buf_free % LOG_BLOCK_SIZE;
        if data_len >= LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE {
            return None;
        }
        let start_lsn = self.lsn;
        self.buf[self.buf_free..self.buf_free + data.len()]
            .copy_from_slice(data);
        let block = self.block_start();
        log_block_set_data_len(&mut self.buf[block..], data_len);
        self.buf_free += data.len();
        self.lsn += data.len() as Lsn;
        self.space.set_lsn(self.lsn);
        Some(LogWriteResult { start_lsn, end_lsn: self.lsn })
    }

    /// ref: log/log0log.c `log_write_low`.
    fn write_low(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let in_block = self.buf_free % LOG_BLOCK_SIZE;
            let (len, data_len) = if in_block + data.len()
                <= LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE
            {
                (data.len(), in_block + data.len())
            } else {
                (
                    LOG_BLOCK_SIZE - in_block - LOG_BLOCK_TRL_SIZE,
                    LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE,
                )
            };
            self.buf[self.buf_free..self.buf_free + len]
                .copy_from_slice(&data[..len]);
            data = &data[len..];
            let block = self.block_start();
            log_block_set_data_len(&mut self.buf[block..], data_len);
            let advance = if data_len == LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE {
                // This block became full.
                log_block_set_data_len(&mut self.buf[block..], LOG_BLOCK_SIZE);
                log_block_set_checkpoint_no(
                    &mut self.buf[block..],
                    self.next_checkpoint_no,
                );
                let advance = len + LOG_BLOCK_HDR_SIZE + LOG_BLOCK_TRL_SIZE;
                self.lsn += advance as Lsn;
                let lsn = self.lsn;
                log_block_init(&mut self.buf[block + LOG_BLOCK_SIZE..], lsn);
                advance
            } else {
                self.lsn += len as Lsn;
                len
            };
            self.buf_free += advance;
        }
    }

    /// ref: log/log0log.c `log_close` (the free-space bookkeeping part).
    fn close(&mut self) -> Lsn {
        self.space.set_lsn(self.lsn);
        let block = self.block_start();
        if log_block_get_first_rec_group(&self.buf[block..]) == 0 {
            // The next mtr group will start in this block at data_len.
            let data_len = crate::log::log0block::log_block_get_data_len(
                &self.buf[block..],
            );
            log_block_set_first_rec_group(&mut self.buf[block..], data_len);
        }
        if self.buf_free > self.max_buf_free {
            self.space.check.store(true, Ordering::Release);
        }
        if let Some(ages) = self.ages {
            let checkpoint_age = self.lsn - self.last_checkpoint_lsn;
            if checkpoint_age >= ages.log_group_capacity
                && !self.printed_checkpoint_warning
            {
                self.printed_checkpoint_warning = true;
                error!(
                    "the age of the last checkpoint is {checkpoint_age}, \
                     which exceeds the log group capacity {}",
                    ages.log_group_capacity
                );
            }
        }
        if self.may_need_checkpoint() {
            self.space.check.store(true, Ordering::Release);
        }
        self.lsn
    }

    /// Whether the ages demand to flush pages or to write a checkpoint.
    ///
    /// 1.0.6 asks the buffer pool for its oldest modification here. The log
    /// doesn't reach into the pool under its mutex, so this goes by what it
    /// knows. If the oldest modification has become younger since then,
    /// [`Log::checkpoint_margin`] finds nothing to do, and takes note of it.
    fn may_need_checkpoint(&self) -> bool {
        let Some(ages) = self.ages else { return false };
        let oldest = self.oldest_modification.max(self.last_checkpoint_lsn);
        self.lsn.saturating_sub(oldest) > ages.max_modified_age_async
            || self.lsn - self.last_checkpoint_lsn
                > ages.max_checkpoint_age_async
    }

    /// Restart the log at `lsn` rounded up to a block boundary, as after
    /// creating log files for existing data files. The caller then makes
    /// two checkpoints.
    ///
    /// ref: log/log0recv.c `recv_reset_logs` (new logs created).
    pub(crate) fn reset(&mut self, lsn: Lsn) {
        let lsn = lsn.next_multiple_of(LOG_BLOCK_SIZE as Lsn);
        self.lsn = lsn;
        self.group_lsn = lsn;
        self.group_lsn_offset = LOG_FILE_HDR_SIZE as u64;
        self.buf_next_to_write = 0;
        self.written_to_all_lsn = lsn;
        self.next_checkpoint_no = 0;
        // (0 in 1.0.6. No older log is needed.)
        self.last_checkpoint_lsn = lsn;
        log_block_init(&mut self.buf, lsn);
        log_block_set_first_rec_group(&mut self.buf, LOG_BLOCK_HDR_SIZE);
        self.buf_free = LOG_BLOCK_HDR_SIZE;
        self.lsn += LOG_BLOCK_HDR_SIZE as Lsn;
        self.space.set_lsn(self.lsn);
        self.space.set_checkpoint(lsn);
    }

    /// Whether a write (`flush == false`) or write + fsync (`true`) up to
    /// `lsn` is already done.
    pub(crate) fn is_written(&self, lsn: Lsn, flush: bool) -> bool {
        if flush {
            self.flushed_to_disk_lsn >= lsn
        } else {
            self.written_to_all_lsn >= lsn
                || self.buf_free == self.buf_next_to_write
        }
    }

    /// Counts a caller that needs a write. Returns whether it seems to be the
    /// only one: nobody else has asked, and the last write served one caller
    /// at most.
    fn ask_for_write(&mut self) -> bool {
        self.n_asked += 1;
        self.n_asked == 1 && self.n_served <= 1 && self.n_pending_writes == 0
    }

    /// Whether a write of everything appended so far would replace log that
    /// recovery needs. [`Log::room`] prevents that, so it would be a bug.
    fn overwrites_needed_log(&self) -> bool {
        #[cfg(test)]
        if is_planted(Plant::NoLogMargin) {
            return false;
        }
        let block = LOG_BLOCK_SIZE as Lsn;
        let first =
            self.last_checkpoint_lsn - self.last_checkpoint_lsn % block;
        self.lsn.next_multiple_of(block) - first > self.geometry.capacity()
    }

    /// Start a write of everything appended so far. Returns the file
    /// writes to perform, in order.
    ///
    /// ref: log/log0log.c `log_write_up_to` (up to the group writes),
    /// `log_group_write_buf`, `log_group_set_fields`.
    pub(crate) fn prepare_write(&mut self, flush: bool) -> Vec<IoOp> {
        assert_eq!(self.n_pending_writes, 0);
        self.n_pending_writes += 1;
        self.n_served = std::mem::take(&mut self.n_asked);
        self.will_be_written = false;
        let start_offset = self.buf_next_to_write;
        let end_offset = self.buf_free;
        let area_start = start_offset - start_offset % LOG_BLOCK_SIZE;
        let area_end = end_offset.next_multiple_of(LOG_BLOCK_SIZE);
        debug_assert!(area_end > area_start);
        self.write_lsn = self.lsn;
        if flush {
            self.current_flush_lsn = self.lsn;
        }
        log_block_set_flush_bit(&mut self.buf[area_start..], true);
        log_block_set_checkpoint_no(
            &mut self.buf[area_end - LOG_BLOCK_SIZE..],
            self.next_checkpoint_no,
        );
        // Copy the last, incomplete block one block up so that appends can
        // continue while the area is being written.
        self.buf.copy_within(area_end - LOG_BLOCK_SIZE..area_end, area_end);
        self.buf_free += LOG_BLOCK_SIZE;
        self.write_end_offset = self.buf_free;

        let start_lsn = self.written_to_all_lsn
            - self.written_to_all_lsn % LOG_BLOCK_SIZE as Lsn;
        let ops = self.group_write_buf(
            area_start,
            area_end - area_start,
            start_lsn,
            start_offset - area_start,
        );
        // ref: log_group_set_fields.
        let write_lsn = self.write_lsn;
        self.group_lsn_offset = self.calc_lsn_offset(write_lsn);
        self.group_lsn = write_lsn;
        ops
    }

    fn calc_lsn_offset(&self, lsn: Lsn) -> u64 {
        self.geometry.calc_lsn_offset(
            lsn,
            self.group_lsn,
            self.group_lsn_offset,
        )
    }

    /// ref: log/log0log.c `log_group_write_buf`.
    fn group_write_buf(
        &mut self,
        mut buf_off: usize,
        mut len: usize,
        mut start_lsn: Lsn,
        new_data_offset: usize,
    ) -> Vec<IoOp> {
        let file_size = self.geometry.file_size;
        let mut write_header = new_data_offset == 0;
        let mut ops = Vec::new();
        while len > 0 {
            let next_offset = self.calc_lsn_offset(start_lsn);
            let (file, in_file) = self.geometry.file_and_offset(next_offset);
            if in_file == LOG_FILE_HDR_SIZE as u64 && write_header {
                // ref: log_group_file_header_flush.
                let hdr = &mut self.file_header_bufs[file as usize];
                log_file_header_write(hdr, 0, start_lsn);
                ops.push(IoOp {
                    file: file as usize,
                    offset: 0,
                    bytes: hdr.to_vec(),
                });
            }
            let write_len = len.min((file_size - in_file) as usize);
            for b in (buf_off..buf_off + write_len).step_by(LOG_BLOCK_SIZE) {
                log_block_store_checksum(&mut self.buf[b..]);
            }
            ops.push(IoOp {
                file: file as usize,
                offset: in_file,
                bytes: self.buf[buf_off..buf_off + write_len].to_vec(),
            });
            start_lsn += write_len as Lsn;
            len -= write_len;
            buf_off += write_len;
            write_header = true;
        }
        ops
    }

    /// Finish the write started by [`prepare_write`](Self::prepare_write).
    ///
    /// ref: log/log0log.c `log_write_up_to` (after the I/O),
    /// `log_sys_check_flush_completion`.
    pub(crate) fn complete_write(&mut self, flush: bool) {
        assert_eq!(self.n_pending_writes, 1);
        if flush {
            self.flushed_to_disk_lsn = self.write_lsn;
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::LATE_LSN) {
                self.flushed_to_disk_lsn = self.lsn;
            }
            probe!(locked, LogDurable { up_to: self.write_lsn });
        }
        self.n_pending_writes -= 1;
        self.written_to_all_lsn = self.write_lsn;
        self.buf_next_to_write = self.write_end_offset;
        if self.write_end_offset > self.max_buf_free / 2 {
            // Move the unwritten tail to the start of the buffer.
            let move_start =
                self.write_end_offset - self.write_end_offset % LOG_BLOCK_SIZE;
            let move_end = self.buf_free.next_multiple_of(LOG_BLOCK_SIZE);
            #[cfg(all(test, innodb_shuttle))]
            let move_end = if bug_is_planted(shuttle_tests::TAIL_LOST) {
                self.write_end_offset.next_multiple_of(LOG_BLOCK_SIZE)
            } else {
                move_end
            };
            self.buf.copy_within(move_start..move_end, 0);
            self.buf_free -= move_start;
            self.buf_next_to_write -= move_start;
        }
    }

    /// Start a checkpoint at `oldest_lsn`; `None` if not needed. Returns
    /// the block and the offset in file 0 to write it to.
    ///
    /// The caller may have waited for a newer checkpoint. The log before
    /// that one can be overwritten, so this one is never before it.
    ///
    /// ref: log/log0log.c `log_checkpoint`, `log_group_checkpoint`.
    pub(crate) fn prepare_checkpoint(
        &mut self,
        oldest_lsn: Lsn,
        write_always: bool,
    ) -> Option<(usize, [u8; LOG_BLOCK_SIZE])> {
        if !write_always && self.last_checkpoint_lsn >= oldest_lsn {
            return None;
        }
        let last = self.last_checkpoint_lsn;
        #[cfg(all(test, innodb_shuttle))]
        let last = match bug_is_planted(shuttle_tests::OLD_CHECKPOINT) {
            true => 0,
            false => last,
        };
        let oldest_lsn = oldest_lsn.max(last);
        self.next_checkpoint_lsn = oldest_lsn;
        let cp = Checkpoint::new(
            self.next_checkpoint_no,
            oldest_lsn,
            self.calc_lsn_offset(oldest_lsn) as u32,
            self.buf_size as u32,
            self.fsp_free_limit,
        );
        cp.write(&mut self.checkpoint_buf);
        Some((cp.slot_offset(), self.checkpoint_buf))
    }

    /// ref: log/log0log.c `log_complete_checkpoint`.
    pub(crate) fn complete_checkpoint(&mut self) {
        self.next_checkpoint_no += 1;
        self.last_checkpoint_lsn = self.next_checkpoint_lsn;
        self.space.set_checkpoint(self.last_checkpoint_lsn);
    }
}

/// Counters of the status variables. They aren't Shuttle's atomics, because
/// nothing depends on them.
#[derive(Debug, Default)]
pub(crate) struct LogStats {
    /// `srv_log_waits`: how often the log buffer was full, and had to be
    /// written before a mini-transaction could begin.
    pub(crate) waits: std::sync::atomic::AtomicU64,
    /// `srv_os_log_pending_writes`.
    pub(crate) pending_writes: std::sync::atomic::AtomicU64,
    /// Checkpoints that are being written. 1.0.6 counts them only among all
    /// writes (`os_n_pending_writes`).
    pub(crate) pending_checkpoints: std::sync::atomic::AtomicU64,
    /// `fil_n_pending_log_flushes`.
    pub(crate) pending_fsyncs: std::sync::atomic::AtomicU64,
}

struct Shared {
    state: SpinMutex<LogState>,
    stats: LogStats,
    /// [`LogState::space`].
    space: Arc<LogSpace>,
    /// The first task that waits for room has it. The others come after it.
    first_waiting: AsyncMutex<()>,
    /// Log files, `None` for a detached log.
    files: Option<Vec<Arc<dyn IoFile>>>,
    /// Serializes file writes (the reference allows one at a time). For
    /// each file, whether it was written since its last fsync in a flush.
    writer: AsyncMutex<Vec<bool>>,
    /// Tells all who wait for a short write that `writer` was released.
    writer_released: Notify,
    /// Up to where this log has been written since it was opened. Those who wait
    /// for a short write look here, and not under the mutex that they would
    /// keep from others.
    written: AtomicU64,
    /// Serializes checkpoint writes.
    checkpointer: AsyncMutex<()>,
    /// Broadcasts `flushed_to_disk_lsn`.
    flushed_tx: watch::Sender<Lsn>,
    /// Set after a failed write; every later write fails.
    failed: AtomicBool,
    /// `srv_unix_file_flush_method`.
    flush_method: Mutex<FlushMethod>,
    /// A write without an fsync goes only into the cache of the system, on the
    /// thread that asks for it. That takes a few microseconds.
    writes_are_short: AtomicBool,
    /// See [`Log::keep_locked`].
    data_lock: std::sync::OnceLock<Arc<dyn IoFile>>,
}

/// The redo log of one log group.
pub struct Log {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Log {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.shared.state.lock();
        f.debug_struct("Log")
            .field("lsn", &st.lsn)
            .field("flushed_to_disk_lsn", &st.flushed_to_disk_lsn)
            .field("last_checkpoint_lsn", &st.last_checkpoint_lsn)
            .finish_non_exhaustive()
    }
}

impl Log {
    /// A detached log (no files) with a `buffer_size`-byte buffer, for the
    /// legacy buffer pool and tests. Writes only advance the bookkeeping.
    /// The geometry comes from `config` (sizes in pages).
    pub fn new(
        buffer_size: usize,
        _fil: Arc<Fil>,
        config: Arc<Config>,
    ) -> Self {
        let geometry = LogGroupGeometry::new(
            config.n_log_files as u64,
            (config.log_file_size * UNIV_PAGE_SIZE) as u64,
        );
        Self::with_state(LogState::new(buffer_size, geometry), None)
    }

    fn with_state(
        state: LogState,
        files: Option<Vec<Arc<dyn IoFile>>>,
    ) -> Self {
        let (flushed_tx, _) = watch::channel(state.flushed_to_disk_lsn);
        let unsynced = vec![false; files.as_ref().map_or(0, Vec::len)];
        let flush_method = FlushMethod::Fsync;
        let are_short = writes_are_short(files.as_deref(), flush_method);
        Self {
            shared: Arc::new(Shared {
                stats: LogStats::default(),
                space: state.space.clone(),
                first_waiting: AsyncMutex::new(()),
                state: SpinMutex::new(state),
                files,
                writer: AsyncMutex::new(unsynced),
                writer_released: Notify::new(),
                written: AtomicU64::new(0),
                checkpointer: AsyncMutex::new(()),
                flushed_tx,
                failed: AtomicBool::new(false),
                flush_method: Mutex::new(flush_method),
                writes_are_short: AtomicBool::new(are_short),
                data_lock: Default::default(),
            }),
        }
    }

    /// Create the log files `ib_logfile0 .. ib_logfile{n-1}` of `geometry`
    /// in `dir` (they must not exist) and start a new log at
    /// `LOG_START_LSN`, as 1.0.6 does when it creates a database.
    pub async fn create(
        backend: &dyn IoBackend,
        dir: &Path,
        geometry: LogGroupGeometry,
        buf_size: usize,
    ) -> Result<Self, DbErr> {
        let mut files = Vec::new();
        for i in 0..geometry.n_files {
            let path = dir.join(format!("ib_logfile{i}"));
            let f = backend.open(path, CreateMode::OsFileCreate).await?;
            f.set_len(geometry.file_size).await?;
            f.fsync().await?;
            files.push(f);
        }
        backend.sync_dir(dir.into()).await?;
        Ok(Self::with_files(files, geometry, buf_size))
    }

    /// A new log at `LOG_START_LSN` writing to `files` (just created, of
    /// `geometry.file_size` bytes each).
    pub fn with_files(
        files: Vec<Arc<dyn IoFile>>,
        geometry: LogGroupGeometry,
        buf_size: usize,
    ) -> Self {
        assert_eq!(files.len() as u64, geometry.n_files);
        Self::with_state(LogState::new(buf_size, geometry), Some(files))
    }

    /// A log for log files created for existing data files whose flushed
    /// LSN is `lsn`: the log restarts at `lsn` (rounded up to a block)
    /// and two checkpoints are written.
    ///
    /// ref: log/log0recv.c `recv_reset_logs`.
    pub async fn reset_logs(
        files: Vec<Arc<dyn IoFile>>,
        geometry: LogGroupGeometry,
        buf_size: usize,
        lsn: Lsn,
    ) -> Result<Self, DbErr> {
        let mut state = LogState::new(buf_size, geometry);
        state.reset(lsn);
        let log = Self::with_state(state, Some(files));
        log.make_checkpoint_at(&NoPreflush, None, true).await?;
        log.make_checkpoint_at(&NoPreflush, None, true).await?;
        Ok(log)
    }

    /// Writes over the log files as [`Log::reset_logs`] does, so that the log
    /// begins at `lsn` or a little later. Returns where. This log is not used
    /// any more.
    pub async fn restart_files_at(&self, lsn: Lsn) -> Result<Lsn, DbErr> {
        let files = self.shared.files.clone().ok_or(DbErr::Error)?;
        let (geometry, buf_size) = {
            let st = self.shared.state.lock();
            (st.geometry, st.buf_size)
        };
        let log = Self::reset_logs(files, geometry, buf_size, lsn).await?;
        Ok(log.last_checkpoint_lsn())
    }

    /// A log at `lsn` that never writes a file, for `force_recovery=6`.
    pub(crate) fn without_files(
        geometry: LogGroupGeometry,
        buf_size: usize,
        lsn: Lsn,
    ) -> Self {
        let mut state = LogState::new(buf_size, geometry);
        state.reset(lsn);
        Self::with_state(state, None)
    }

    /// The log after recovery, writing to `files` (opened by
    /// [`LogFiles::open`](crate::log::log0recovery::LogFiles::open)).
    pub(crate) fn from_recovered(
        state: LogState,
        files: Vec<Arc<dyn IoFile>>,
    ) -> Self {
        Self::with_state(state, Some(files))
    }

    /// [`create`](Self::create) with the default (std) I/O backend.
    pub async fn create_in_dir(
        dir: &Path,
        geometry: LogGroupGeometry,
        buf_size: usize,
    ) -> Result<Self, DbErr> {
        Self::create(
            &*crate::os::os0io::default_backend(),
            dir,
            geometry,
            buf_size,
        )
        .await
    }

    /// Keeps `file`, and so its lock, as long as anybody can write the log. A
    /// write of the log can outlive an engine that is dropped.
    pub(crate) fn keep_locked(&self, file: Arc<dyn IoFile>) {
        let _ = self.shared.data_lock.set(file);
    }

    /// Set `innodb_flush_method` (see [`FlushMethod`] for what it changes
    /// in the log). The log files must have been opened with
    /// [`FlushMethod::log_open_flags`]. The default is `fsync`.
    pub fn set_flush_method(&self, method: FlushMethod) {
        *self.shared.flush_method.lock() = method;
        let are_short = writes_are_short(self.shared.files.as_deref(), method);
        self.shared.writes_are_short.store(are_short, Ordering::Relaxed);
    }

    /// The flush method.
    pub fn flush_method(&self) -> FlushMethod {
        *self.shared.flush_method.lock()
    }

    /// The current LSN.
    pub fn get_lsn(&self) -> Lsn {
        self.shared.state.lock().lsn
    }

    /// The log is written to the files (not necessarily flushed) up to
    /// this LSN (`written_to_all_lsn`).
    pub fn written_to_all_lsn(&self) -> Lsn {
        self.shared.state.lock().written_to_all_lsn
    }

    /// The log is durable up to this LSN.
    pub fn flushed_to_disk_lsn(&self) -> Lsn {
        self.shared.state.lock().flushed_to_disk_lsn
    }

    /// LSN of the last completed checkpoint.
    pub fn last_checkpoint_lsn(&self) -> Lsn {
        self.shared.state.lock().last_checkpoint_lsn
    }

    /// The group geometry.
    pub fn geometry(&self) -> LogGroupGeometry {
        self.shared.state.lock().geometry
    }

    /// A receiver of `flushed_to_disk_lsn` updates.
    pub fn subscribe_flushed(&self) -> watch::Receiver<Lsn> {
        self.shared.flushed_tx.subscribe()
    }

    /// Set the system tablespace free limit (MB) for the next checkpoint.
    ///
    /// ref: log/log0log.c `log_fsp_current_free_limit_set_and_checkpoint`.
    pub fn set_fsp_free_limit(&self, limit_mb: u32) {
        self.shared.state.lock().fsp_free_limit = limit_mb;
    }

    /// Append a closed mtr record group (see
    /// [`Mtr::close_log_group`](crate::mtr::mtr0mtr::Mtr::close_log_group))
    /// and return the LSN just past it. This never waits: the buffer grows if
    /// it has to, and [`Self::room`] waits.
    pub fn append(&self, group: &[u8]) -> Lsn {
        self.append_with(group, |r| r).end_lsn
    }

    /// Append like [`append`](Self::append) and, still holding the log
    /// mutex, call `f` with the group's LSN range. `Mtr::commit` uses this
    /// to put dirty pages on the flush list in LSN order.
    pub fn append_with<R>(
        &self,
        group: &[u8],
        f: impl FnOnce(LogWriteResult) -> R,
    ) -> R {
        let mut st = self.shared.state.lock();
        f(st.append(group))
    }

    /// The counters of the status variables.
    pub(crate) fn stats(&self) -> &LogStats {
        &self.shared.stats
    }

    /// What is reserved in the files.
    #[cfg(test)]
    pub(crate) fn reserved(&self) -> u64 {
        self.shared.space.reserved()
    }

    /// Make the log durable up to `lsn` (write and fsync; one write serves
    /// all concurrent callers). This is the write-ahead-logging hook: a page
    /// whose newest modification is `lsn` may be written once this returns.
    pub async fn flush_up_to(&self, lsn: Lsn) -> Result<(), DbErr> {
        self.write_to(lsn, true).await
    }

    /// The log write of a transaction commit with
    /// `flush_log_at_trx_commit = 1`: written and flushed up to `lsn`, or
    /// with `nosync` only written.
    ///
    /// ref: trx/trx0trx.c `trx_commit_off_kernel`.
    pub async fn commit_flush_up_to(&self, lsn: Lsn) -> Result<(), DbErr> {
        self.write_to(lsn, self.flush_method().flush_log_at_commit()).await
    }

    /// Write the log up to `lsn` to the files, with fsync if `flush` (with
    /// `O_DSYNC` the write itself is synchronous and no fsync follows).
    ///
    /// On a thread that may wait for the disk, the write is polled here first,
    /// without an `.await` before the task gets it. So a caller that is dropped
    /// never abandons a write that has begun. If there are several callers and
    /// the write takes long, only tasks write: they begin a little later, and so
    /// for more callers at once. If it is short and somebody else is writing, the
    /// caller first waits for a moment without sleeping. That is only so on a
    /// thread that belongs to the call, and once for each call.
    ///
    /// ref: log/log0log.c `log_write_up_to`.
    pub async fn write_to(&self, lsn: Lsn, flush: bool) -> Result<(), DbErr> {
        let is_alone = {
            let mut st = self.shared.state.lock();
            if st.is_written(lsn, flush) {
                return Ok(());
            }
            st.ask_for_write()
        };
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::NO_WAIT)
            && self.shared.state.lock().current_flush_lsn >= lsn
        {
            return Ok(());
        }
        if self.shared.files.is_none() {
            self.shared.write_detached(lsn, flush);
            return Ok(());
        }
        let shared = self.shared.clone();
        let write = async move { shared.write_up_to_task(lsn, flush).await };
        let is_short =
            !flush && self.shared.writes_are_short.load(Ordering::Relaxed);
        let task = if (is_alone || is_short) && is_own_thread() {
            let mut write = Box::pin(write);
            let mut cx = Context::from_waker(Waker::noop());
            let poll = || with_io_here(|| write.as_mut().poll(&mut cx));
            match catch_unwind(AssertUnwindSafe(poll)) {
                Ok(Poll::Ready(r)) => return r,
                Ok(Poll::Pending) => spawn(write),
                Err(_) => return Err(DbErr::Panic),
            }
        } else {
            spawn(write)
        };
        task.await.map_err(|_| DbErr::Panic)?
    }

    /// An error once a write has failed: nothing more becomes durable then.
    pub fn check_not_failed(&self) -> Result<(), DbErr> {
        if self.shared.failed.load(Ordering::Acquire) {
            return Err(DbErr::IoError);
        }
        Ok(())
    }

    /// Write a checkpoint at `oldest_modification` (the buffer pool's oldest
    /// dirty page LSN), or at the current LSN if there is none: the log is
    /// flushed up to that LSN, then the checkpoint block is written to the
    /// alternating slot in `ib_logfile0` and synced. Returns `false` if no
    /// checkpoint was needed (`write_always` forces one).
    ///
    /// ref: log/log0log.c `log_checkpoint`.
    pub async fn checkpoint(
        &self,
        oldest_modification: Option<Lsn>,
        write_always: bool,
    ) -> Result<bool, DbErr> {
        let oldest = oldest_modification.unwrap_or_else(|| self.get_lsn());
        self.flush_up_to(oldest).await?;
        let shared = self.shared.clone();
        spawn(async move {
            let _g = shared.checkpointer.lock().await;
            let Some((slot, block)) =
                shared.state.lock().prepare_checkpoint(oldest, write_always)
            else {
                return Ok(false);
            };
            // (It can be newer than `oldest`.)
            probe!(CheckpointStarted {
                lsn: shared.state.lock().next_checkpoint_lsn
            });
            if let Some(files) = &shared.files {
                // Not while the log is written: an fsync here would get the
                // error that says that log is lost, and the writer's own
                // would then succeed.
                let _writer = shared.lock_writer().await;
                if shared.failed.load(Ordering::Acquire) {
                    return Err(DbErr::IoError);
                }
                // An error of a dropped fsync could be about the log.
                let unfinished = FailedIfDropped(&shared.failed);
                let result = async {
                    {
                        let n = &shared.stats.pending_checkpoints;
                        let _pending = Pending::new(n);
                        let block = block.to_vec();
                        files[0].write_all_at(block, slot as u64).await?;
                    }
                    // ref: log_io_complete (checkpoint write).
                    let sync = shared.flush_method.lock().fsync_checkpoints();
                    #[cfg(test)]
                    let sync = sync && !is_planted(Plant::CheckpointNotSynced);
                    if sync {
                        let n = &shared.stats.pending_fsyncs;
                        let _pending = Pending::new(n);
                        files[0].fsync().await?;
                    }
                    Ok::<(), OsError>(())
                };
                if let Err(e) = result.await {
                    return Err(e.report("writing a checkpoint failed"));
                }
                std::mem::forget(unfinished);
            }
            shared.state.lock().complete_checkpoint();
            probe!(CheckpointDone {
                lsn: shared.state.lock().last_checkpoint_lsn
            });
            Ok(true)
        })
        .await
        .map_err(|_| DbErr::Panic)?
    }

    /// The free-space thresholds (`None` if the group is too small).
    pub fn ages(&self) -> Option<LogAges> {
        self.shared.state.lock().ages
    }

    /// Whether [`free_check`](Self::free_check) has work to do
    /// (`log_sys->check_flush_or_checkpoint`).
    pub fn check_flush_or_checkpoint(&self) -> bool {
        self.shared.space.check.load(Ordering::Acquire)
    }

    /// The largest room that [`room`](Self::room) can reserve: what the log
    /// holds after a checkpoint of everything.
    pub fn max_room(&self) -> u64 {
        self.shared.space.max()
    }

    /// [`room`](Self::room) if that takes no waiting.
    pub fn try_room(&self, bytes: u64) -> Option<LogRoom> {
        #[cfg(test)]
        if is_planted(Plant::NoLogMargin) {
            return Some(LogRoom::unlimited());
        }
        if self.check_flush_or_checkpoint() && !self.only_starts_a_write() {
            return None;
        }
        self.shared.space.try_reserve(bytes)
    }

    /// [`free_check`](Self::free_check) if no checkpoint is due, only a write
    /// of the log buffer. Nobody has to wait for that.
    fn only_starts_a_write(&self) -> bool {
        // A caller outside of the runtime can't start one.
        if !self.flush_margin() {
            return false;
        }
        let st = self.shared.state.lock();
        if st.may_need_checkpoint() || st.is_overfull() {
            return false;
        }
        st.space.check.store(false, Ordering::Release);
        true
    }

    /// The end of the log if its buffer holds more than it should.
    pub(crate) fn overfull(&self) -> Option<Lsn> {
        let st = self.shared.state.lock();
        st.is_overfull().then_some(st.lsn)
    }

    /// Writes the log up to `lsn`, from [`Self::overfull`].
    ///
    /// ref: log/log0log.c `log_buffer_flush_to_disk`.
    pub(crate) async fn write_overfull(&self, lsn: Lsn) -> Result<(), DbErr> {
        self.stats().waits.fetch_add(1, Ordering::Relaxed);
        self.write_to(lsn, true).await
    }

    /// Reserves `bytes` of the log, at most [`max_room`](Self::max_room),
    /// for one task. This is 1.0.6's `log_free_check` for any number of
    /// tasks (see [`log0room`](crate::log::log0room)). The caller holds no
    /// page latches, and no other room.
    pub async fn room<P: Preflush + ?Sized>(
        &self,
        pool: &P,
        bytes: u64,
    ) -> Result<LogRoom, DbErr> {
        if let Some(room) = self.try_room(bytes) {
            return Ok(room);
        }
        if let Some(lsn) = self.overfull() {
            self.write_overfull(lsn).await?;
        }
        self.free_check(pool).await?;
        let space = &self.shared.space;
        if let Some(room) = space.try_reserve(bytes) {
            return Ok(room);
        }
        let _waiting = space.wait();
        let _first = self.shared.first_waiting.lock().await;
        loop {
            let released = space.released.notified();
            let missing = match space.reserve(bytes) {
                Ok(room) => return Ok(room),
                Err(missing) => missing,
            };
            let end = space.end();
            let up_to = self.last_checkpoint_lsn() + missing;
            pool.flush_list(up_to, true).await?;
            self.checkpoint_at_oldest(pool, true, false).await?;
            if space.end() == end {
                // Others have the room, or have latched the oldest page.
                // Not all of them have reserved room.
                let soon = Instant::now() + Duration::from_millis(1);
                let _ = timeout_at(soon, released).await;
            }
        }
    }

    /// Make room in the log before an mtr: if the log buffer is too full,
    /// the buffer pool has too old modifications or the last checkpoint is
    /// too old, write the log, flush pages and checkpoint. The caller holds
    /// no page latches. Who changes pages calls [`room`](Self::room).
    ///
    /// ref: include/log0log.ic `log_free_check`.
    pub async fn free_check<P: Preflush + ?Sized>(
        &self,
        pool: &P,
    ) -> Result<(), DbErr> {
        #[cfg(test)]
        if is_planted(Plant::NoLogMargin) {
            return Ok(());
        }
        if self.check_flush_or_checkpoint() {
            self.check_margins(pool).await?;
        }
        Ok(())
    }

    /// ref: log/log0log.c `log_check_margins`.
    pub async fn check_margins<P: Preflush + ?Sized>(
        &self,
        pool: &P,
    ) -> Result<(), DbErr> {
        loop {
            self.flush_margin();
            self.checkpoint_margin(pool).await?;
            if !self.check_flush_or_checkpoint() {
                return Ok(());
            }
        }
    }

    /// Start writing the log buffer if it is too full (without waiting).
    /// Returns `false` if that takes a runtime, and there is none.
    ///
    /// ref: log/log0log.c `log_flush_margin`.
    fn flush_margin(&self) -> bool {
        let mut st = self.shared.state.lock();
        if st.buf_free <= st.max_buf_free
            || st.n_pending_writes > 0
            || st.will_be_written
        {
            return true;
        }
        let lsn = st.lsn;
        if self.shared.files.is_none() {
            drop(st);
            self.shared.write_detached(lsn, false);
            return true;
        }
        let Ok(runtime) = Handle::try_current() else { return false };
        st.will_be_written = true;
        drop(st);
        let shared = self.shared.clone();
        // LOG_NO_WAIT: a failed write is recorded in `failed`.
        runtime
            .spawn(async move { shared.write_up_to_task(lsn, false).await });
        true
    }

    /// Flush pages and checkpoint as the ages demand.
    ///
    /// ref: log/log0log.c `log_checkpoint_margin`.
    async fn checkpoint_margin<P: Preflush + ?Sized>(
        &self,
        pool: &P,
    ) -> Result<(), DbErr> {
        loop {
            let (oldest_lsn, advance, sync, do_checkpoint, checkpoint_sync) = {
                let mut st = self.shared.state.lock();
                if !st.space.check.load(Ordering::Acquire) {
                    return Ok(());
                }
                let Some(ages) = st.ages else {
                    st.space.check.store(false, Ordering::Release);
                    return Ok(());
                };
                let oldest_lsn = pool.oldest_modification().unwrap_or(st.lsn);
                st.oldest_modification = oldest_lsn;
                let age = st.lsn.saturating_sub(oldest_lsn);
                let (sync, advance) = if age > ages.max_modified_age_sync {
                    (true, 2 * (age - ages.max_modified_age_sync))
                } else if age > ages.max_modified_age_async {
                    (false, age - ages.max_modified_age_async)
                } else {
                    (false, 0)
                };
                let checkpoint_age = st.lsn - st.last_checkpoint_lsn;
                let (do_checkpoint, checkpoint_sync) =
                    if checkpoint_age > ages.max_checkpoint_age {
                        (true, true)
                    } else if checkpoint_age > ages.max_checkpoint_age_async {
                        st.space.check.store(false, Ordering::Release);
                        (true, false)
                    } else {
                        st.space.check.store(false, Ordering::Release);
                        (false, false)
                    };
                (oldest_lsn, advance, sync, do_checkpoint, checkpoint_sync)
            };
            if advance > 0 {
                let ok = pool.flush_list(oldest_lsn + advance, sync).await?;
                if sync && !ok {
                    // One batch wasn't enough, or another thread was flushing:
                    // start again.
                    self.shared.space.check.store(true, Ordering::Release);
                    continue;
                }
            }
            if do_checkpoint {
                self.checkpoint_at_oldest(pool, checkpoint_sync, false)
                    .await?;
                if checkpoint_sync {
                    continue;
                }
            }
            return Ok(());
        }
    }

    /// Write a checkpoint at the buffer pool's oldest modification (or the
    /// current LSN if the pool is clean): the data files are synced and
    /// the log flushed up to that LSN first. If another checkpoint is
    /// being written, waits for it if `sync`, and else returns `false`.
    ///
    /// ref: log/log0log.c `log_checkpoint`.
    pub async fn checkpoint_at_oldest<P: Preflush + ?Sized>(
        &self,
        pool: &P,
        sync: bool,
        write_always: bool,
    ) -> Result<bool, DbErr> {
        if self.flush_method().sync_data_at_checkpoint() {
            pool.sync_data_files().await?;
        }
        // Under the log mutex: with a clean pool, a group appended between
        // the two reads would lie before the checkpoint although its pages
        // are not written, and recovery would skip it.
        let oldest = {
            let st = self.shared.state.lock();
            pool.oldest_modification().unwrap_or(st.lsn)
        };
        self.flush_up_to(oldest).await?;
        if !write_always && self.last_checkpoint_lsn() >= oldest {
            return Ok(true);
        }
        if !sync && self.shared.checkpointer.try_lock().is_err() {
            return Ok(false);
        }
        // 1.0.6 waits and then starts again. That can go on forever if
        // several tasks wait, because one of them always has the lock.
        self.checkpoint(Some(oldest), write_always).await?;
        Ok(true)
    }

    /// Flush the buffer pool up to `lsn` (`None`: everything) and write a
    /// checkpoint.
    ///
    /// ref: log/log0log.c `log_make_checkpoint_at`.
    pub async fn make_checkpoint_at<P: Preflush + ?Sized>(
        &self,
        pool: &P,
        lsn: Option<Lsn>,
        write_always: bool,
    ) -> Result<(), DbErr> {
        probe!(CheckpointRequested { flush_to: lsn });
        while !pool.flush_list(lsn.unwrap_or(Lsn::MAX), true).await? {}
        self.checkpoint_at_oldest(pool, true, write_always).await?;
        Ok(())
    }

    /// Set the system tablespace free limit (MB) and checkpoint.
    ///
    /// ref: log/log0log.c `log_fsp_current_free_limit_set_and_checkpoint`.
    pub async fn fsp_current_free_limit_set_and_checkpoint<
        P: Preflush + ?Sized,
    >(
        &self,
        limit_mb: u32,
        pool: &P,
    ) -> Result<(), DbErr> {
        self.set_fsp_free_limit(limit_mb);
        self.checkpoint_at_oldest(pool, true, true).await?;
        Ok(())
    }

    /// Keeps others from writing, until the first is dropped. The second is up
    /// to where the log is written.
    #[cfg(test)]
    pub(crate) async fn writer(&self) -> (impl Send, &AtomicU64) {
        (self.shared.lock_writer().await, &self.shared.written)
    }

    #[cfg(test)]
    pub(crate) fn with_state_locked<R>(
        &self,
        f: impl FnOnce(&mut LogState) -> R,
    ) -> R {
        f(&mut self.shared.state.lock())
    }
}

/// Sets [`Shared::failed`] when it is dropped.
struct FailedIfDropped<'a>(&'a AtomicBool);

impl Drop for FailedIfDropped<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Who has it is the only one that writes to the files. The fields are dropped
/// in this order, so `writer` is free when the others are told.
struct Writer<'a> {
    /// [`Shared::writer`].
    unsynced: AsyncMutexGuard<'a, Vec<bool>>,
    _tell: TellReleased<'a>,
}

/// Wakes all who wait for [`Shared::writer_released`] when it is dropped.
struct TellReleased<'a>(&'a Notify);

impl Drop for TellReleased<'_> {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

#[cfg(test)]
thread_local! {
    /// How often this thread has begun to wait for a short write without
    /// sleeping.
    pub(crate) static N_SPINS: Arc<std::sync::atomic::AtomicU64> =
        Arc::default();
}

/// How long a caller waits without sleeping while somebody else does a write
/// that is short. The write takes a few microseconds, and to sleep and to be woken
/// takes many. After this time, the writer most likely isn't running.
const SPIN_LIMIT: Duration = Duration::from_micros(20);

/// See [`Shared::writes_are_short`]. With `O_DSYNC` each write waits for the
/// disk, and io_uring doesn't write on the calling thread.
fn writes_are_short(
    files: Option<&[Arc<dyn IoFile>]>,
    method: FlushMethod,
) -> bool {
    method != FlushMethod::ODsync
        && files.is_some_and(|f| f.iter().all(|f| f.runs_here()))
}

impl Shared {
    fn write_detached(&self, _lsn: Lsn, flush: bool) {
        let mut st = self.state.lock();
        let _ops = st.prepare_write(flush);
        st.complete_write(flush);
        self.flushed_tx.send_replace(st.flushed_to_disk_lsn);
    }

    /// Waits in the queue of `writer`.
    async fn lock_writer(&self) -> Writer<'_> {
        let unsynced = self.writer.lock().await;
        Writer { unsynced, _tell: TellReleased(&self.writer_released) }
    }

    fn try_lock_writer(&self) -> Option<Writer<'_>> {
        let unsynced = self.writer.try_lock().ok()?;
        Some(Writer { unsynced, _tell: TellReleased(&self.writer_released) })
    }

    fn has_written(&self, lsn: Lsn) -> bool {
        self.written.load(Ordering::Acquire) >= lsn
    }

    /// Becomes the one who writes, for a write that is short. `None`: the log
    /// has been written up to `lsn` meanwhile.
    ///
    /// It doesn't wait in the queue of `writer`. That one is handed to the first
    /// who sleeps there, and nobody could write until that one runs. The others
    /// would try in vain meanwhile, and then sleep in the queue as well. Here
    /// `writer` is free for whoever is awake.
    ///
    /// All who sleep are told of each release. So it doesn't matter if one of
    /// them is dropped or has nothing left to do, and after a failed write each
    /// of them finds the error itself. None is overtaken for long: a write
    /// that begins after `lsn` was appended writes up to there.
    async fn writer_unless_written(&self, lsn: Lsn) -> Option<Writer<'_>> {
        if is_own_thread() {
            let writer = self.try_writer_for_a_while(lsn);
            if writer.is_some() || self.has_written(lsn) {
                return writer;
            }
        }
        loop {
            // First listen and then look: a release in between would be missed.
            let mut released = pin!(self.writer_released.notified());
            released.as_mut().enable();
            if self.has_written(lsn) {
                return None;
            }
            if let Some(writer) = self.try_lock_writer() {
                return Some(writer);
            }
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::LISTENS_LATE) {
                released.set(self.writer_released.notified());
            }
            released.await;
        }
    }

    /// Tries for up to [`SPIN_LIMIT`] to become the one who writes, unless the
    /// log is written up to `lsn` before that. With Shuttle it tries once,
    /// because a thread that spins keeps the others from running.
    fn try_writer_for_a_while(&self, lsn: Lsn) -> Option<Writer<'_>> {
        let mut start = None;
        loop {
            if let Some(writer) = self.try_lock_writer() {
                return Some(writer);
            }
            #[cfg(test)]
            if start.is_none() {
                N_SPINS.with(|n| n.fetch_add(1, Ordering::Release));
            }
            let start = start.get_or_insert_with(std::time::Instant::now);
            if cfg!(innodb_shuttle)
                || self.has_written(lsn)
                || start.elapsed() >= SPIN_LIMIT
            {
                return None;
            }
            for _ in 0..20 {
                std::hint::spin_loop();
            }
        }
    }

    async fn write_up_to_task(
        &self,
        lsn: Lsn,
        flush: bool,
    ) -> Result<(), DbErr> {
        let is_short = !flush && self.writes_are_short.load(Ordering::Relaxed);
        let mut writer = match is_short {
            true => match self.writer_unless_written(lsn).await {
                Some(writer) => writer,
                None => return Ok(()),
            },
            false => self.lock_writer().await,
        };
        let unsynced = &mut *writer.unsynced;
        if self.failed.load(Ordering::Acquire) {
            return Err(DbErr::IoError);
        }
        let ops = {
            let mut st = self.state.lock();
            if st.is_written(lsn, flush) {
                return Ok(());
            }
            if st.overwrites_needed_log() {
                error!(
                    "the log is full: up to lsn {} it would overwrite what \
                     recovery needs from the last checkpoint at lsn {} on. \
                     Nothing more is written. Restart the database",
                    st.lsn, st.last_checkpoint_lsn
                );
                self.failed.store(true, Ordering::Release);
                return Err(DbErr::IoError);
            }
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(shuttle_tests::BEING_WRITTEN) {
                self.written.store(st.lsn, Ordering::Release);
            }
            st.prepare_write(flush)
        };
        // The write can't be done again if the runtime ends and drops this.
        let unfinished = FailedIfDropped(&self.failed);
        let files = self.files.as_ref().expect("log with files");
        let result = async {
            for op in ops {
                unsynced[op.file] = true;
                let _pending = Pending::new(&self.stats.pending_writes);
                files[op.file].write_all_at(op.bytes, op.offset).await?;
            }
            // ref: log_write_up_to: O_DSYNC files need no fsync.
            if flush && self.flush_method.lock().fsync_log_writes() {
                // Also the files of earlier writes that were not flushes:
                // ref: `fil_flush` of the whole group.
                #[cfg(test)]
                if is_planted(Plant::SyncLeftToOthers)
                    && self.checkpointer.try_lock().is_err()
                {
                    unsynced[0] = false;
                }
                for (f, unsynced) in files.iter().zip(unsynced.iter_mut()) {
                    if *unsynced {
                        let n = &self.stats.pending_fsyncs;
                        let _pending = Pending::new(n);
                        f.fsync().await?;
                        *unsynced = false;
                    }
                }
            }
            Ok::<(), OsError>(())
        }
        .await;
        if let Err(e) = result {
            // The reference treats a failed log write as fatal.
            return Err(e.report("redo log write failed"));
        }
        let flushed = {
            let mut st = self.state.lock();
            st.complete_write(flush);
            self.written.store(st.written_to_all_lsn, Ordering::Release);
            st.flushed_to_disk_lsn
        };
        std::mem::forget(unfinished);
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::LOST_WAKE_UP) {
            let _ = self.flushed_tx.send(flushed);
            return Ok(());
        }
        // Only a flush moves this LSN. A write without one has no news.
        if flush {
            self.flushed_tx.send_replace(flushed);
        }
        probe!(stop);
        Ok(())
    }
}

/// The log duties of 1.0.6's master thread, as a background task: write
/// and sync the log buffer about once a second
/// (`srv_sync_log_buffer_in_background`) and checkpoint about every ten
/// seconds (`log_checkpoint(TRUE, FALSE)`), keeping the margins
/// (`log_free_check`) in between. It tries again after an error.
pub struct LogBackgroundTask {
    stop: watch::Sender<bool>,
    handle: JoinHandle<Result<(), DbErr>>,
}

impl LogBackgroundTask {
    /// Start the task with the given periods.
    pub fn spawn<P: Preflush + ?Sized + 'static>(
        log: Arc<Log>,
        pool: Arc<P>,
        sync_period: Duration,
        checkpoint_period: Duration,
    ) -> Self {
        let (stop, mut stopped) = watch::channel(false);
        let handle = spawn(async move {
            probe!(EngineTaskRuns { name: "log" });
            let mut sync = tokio::time::interval(sync_period);
            let mut checkpoint = tokio::time::interval(checkpoint_period);
            let mut last = Ok(());
            loop {
                let result = select! {
                    _ = stopped.changed() => return last,
                    _ = sync.tick() => async {
                        #[cfg(test)]
                        if is_planted(Plant::LogNotFlushedInTime) {
                            return Ok(());
                        }
                        log.flush_up_to(log.get_lsn()).await?;
                        log.free_check(&*pool).await
                    }.await,
                    _ = checkpoint.tick() => {
                        log.checkpoint_at_oldest(&*pool, true, false)
                            .await
                            .map(|_| ())
                    }
                };
                // Not each time: a log that failed once fails forever.
                if let (Err(e), Ok(())) = (&result, &last) {
                    error!("the background log task failed: {e}");
                }
                last = result;
            }
        });
        Self { stop, handle }
    }

    /// Start the task with 1.0.6's periods (1 s and 10 s).
    pub fn spawn_default<P: Preflush + ?Sized + 'static>(
        log: Arc<Log>,
        pool: Arc<P>,
    ) -> Self {
        Self::spawn(log, pool, Duration::from_secs(1), Duration::from_secs(10))
    }

    /// Stop the task and wait for it; returns the error of its last work,
    /// if that failed.
    pub async fn stop(self) -> Result<(), DbErr> {
        let _ = self.stop.send(true);
        self.handle.await.map_err(|_| DbErr::Panic)?
    }
}
