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
//! half-finished write behind. [`Log::subscribe_flushed`] exposes the
//! flushed LSN as a `watch` channel.
//!
//! A log created with [`Log::new`] has no files ("detached"): writes only
//! advance the bookkeeping. It stands in for the redo log in tests of the
//! legacy buffer pool and needs no runtime.
//!
//! An existing log is opened by recovery
//! ([`recv_recovery_from_checkpoint_start`](crate::log::log0recovery::recv_recovery_from_checkpoint_start)),
//! which returns the `Log` positioned after the last complete mtr group.
//!
//! Not yet ported: the checkpoint and buffer-pool flush margins
//! (`log_check_margins`), archiving, and more than one log group.

use std::{path::Path, sync::Arc};

use parking_lot::Mutex;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tracing::error;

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
        log0types::{
            LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE, LOG_BLOCK_TRL_SIZE,
            LOG_BUF_FLUSH_MARGIN, LOG_BUF_FLUSH_RATIO, LOG_BUF_WRITE_MARGIN,
            LOG_FILE_HDR_SIZE, LOG_START_LSN,
        },
    },
    os::{
        os0file::CreateMode,
        os0io::{IoBackend, IoFile},
    },
    srv::srv0srv::Config,
};

pub use crate::log::log0types::LOG_SPACE_FIRST_ID;

/// How long a legacy caller waits (kept for the legacy buffer pool's
/// signature; the detached log ignores it).
pub enum LogWaitMode {
    LogNoWait,
    LogWait,
}

/// LSN range of an appended mtr record group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogWriteResult {
    /// LSN of the first byte of the group.
    pub start_lsn: Lsn,
    /// LSN just past the last byte of the group.
    pub end_lsn: Lsn,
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
    /// Set when `buf_free > max_buf_free` after an append.
    pub(crate) check_flush_or_checkpoint: bool,
    /// Next checkpoint number.
    pub(crate) next_checkpoint_no: u64,
    /// LSN of the last completed checkpoint.
    pub(crate) last_checkpoint_lsn: Lsn,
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
}

/// One positional write to a log file.
#[derive(Debug)]
pub(crate) struct IoOp {
    pub(crate) file: usize,
    pub(crate) offset: u64,
    pub(crate) bytes: Vec<u8>,
}

/// What [`LogState::append`] needs before it can append.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AppendBlocked {
    /// The log buffer must be written out first.
    BufferFull,
}

impl LogState {
    /// ref: log/log0log.c `innobase_log_init` + `log_group_init`.
    pub(crate) fn new(buf_size: usize, geometry: LogGroupGeometry) -> Self {
        assert!(
            buf_size >= 4 * LOG_BLOCK_SIZE && buf_size % LOG_BLOCK_SIZE == 0
        );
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
            check_flush_or_checkpoint: true,
            next_checkpoint_no: 0,
            last_checkpoint_lsn: LOG_START_LSN,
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
        };
        log_block_init(&mut st.buf, st.lsn);
        log_block_set_first_rec_group(&mut st.buf, LOG_BLOCK_HDR_SIZE);
        st.buf_free = LOG_BLOCK_HDR_SIZE;
        st.lsn = LOG_START_LSN + LOG_BLOCK_HDR_SIZE as Lsn;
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
        // The log up to `lsn` is in the files: nothing to fsync for it.
        st.flushed_to_disk_lsn = lsn;
        st.write_lsn = lsn;
        st.current_flush_lsn = lsn;
        st.last_checkpoint_lsn = checkpoint_lsn;
        st.next_checkpoint_no = next_checkpoint_no;
        st.group_lsn = lsn;
        st.group_lsn_offset = group_lsn_offset;
        st
    }

    fn block_start(&self) -> usize {
        self.buf_free - self.buf_free % LOG_BLOCK_SIZE
    }

    /// Append a closed mtr record group. Returns its LSN range.
    ///
    /// ref: mtr/mtr0mtr.c `mtr_log_reserve_and_write`.
    pub(crate) fn append(
        &mut self,
        data: &[u8],
    ) -> Result<LogWriteResult, AppendBlocked> {
        assert!(data.len() < self.buf_size / 2, "mtr log too big");
        // ref: log_reserve_and_open. The reference relies on
        // log_free_check() for the fast path; checking here as well keeps
        // the buffer in bounds without changing any byte that is written.
        let len_upper_limit = LOG_BUF_WRITE_MARGIN + (5 * data.len()) / 4;
        if self.buf_free + len_upper_limit > self.buf_size {
            return Err(AppendBlocked::BufferFull);
        }
        if let Some(r) = self.reserve_and_write_fast(data) {
            return Ok(r);
        }
        let start_lsn = self.lsn;
        self.write_low(data);
        let end_lsn = self.close();
        Ok(LogWriteResult { start_lsn, end_lsn })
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
        let block = self.block_start();
        if log_block_get_first_rec_group(&self.buf[block..]) == 0 {
            // The next mtr group will start in this block at data_len.
            let data_len = crate::log::log0block::log_block_get_data_len(
                &self.buf[block..],
            );
            log_block_set_first_rec_group(&mut self.buf[block..], data_len);
        }
        if self.buf_free > self.max_buf_free {
            self.check_flush_or_checkpoint = true;
        }
        self.lsn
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

    /// Start a write of everything appended so far. Returns the file
    /// writes to perform, in order.
    ///
    /// ref: log/log0log.c `log_write_up_to` (up to the group writes),
    /// `log_group_write_buf`, `log_group_set_fields`.
    pub(crate) fn prepare_write(&mut self, flush: bool) -> Vec<IoOp> {
        assert_eq!(self.n_pending_writes, 0);
        self.n_pending_writes += 1;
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
        }
        self.n_pending_writes -= 1;
        self.written_to_all_lsn = self.write_lsn;
        self.buf_next_to_write = self.write_end_offset;
        if self.write_end_offset > self.max_buf_free / 2 {
            // Move the unwritten tail to the start of the buffer.
            let move_start =
                self.write_end_offset - self.write_end_offset % LOG_BLOCK_SIZE;
            let move_end = self.buf_free.next_multiple_of(LOG_BLOCK_SIZE);
            self.buf.copy_within(move_start..move_end, 0);
            self.buf_free -= move_start;
            self.buf_next_to_write -= move_start;
        }
    }

    /// Start a checkpoint at `oldest_lsn`; `None` if not needed. Returns
    /// the block and the offset in file 0 to write it to.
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
    }
}

struct Shared {
    state: Mutex<LogState>,
    /// Log files, `None` for a detached log.
    files: Option<Vec<Arc<dyn IoFile>>>,
    /// Serializes file writes (the reference allows one at a time).
    writer: AsyncMutex<()>,
    /// Serializes checkpoint writes.
    checkpointer: AsyncMutex<()>,
    /// Broadcasts `flushed_to_disk_lsn`.
    flushed_tx: watch::Sender<Lsn>,
    /// Set after a failed write; every later write fails.
    failed: Mutex<bool>,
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
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(state),
                files,
                writer: AsyncMutex::new(()),
                checkpointer: AsyncMutex::new(()),
                flushed_tx,
                failed: Mutex::new(false),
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
            files.push(f);
        }
        Ok(Self::with_state(LogState::new(buf_size, geometry), Some(files)))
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

    /// The current LSN.
    pub fn get_lsn(&self) -> Lsn {
        self.shared.state.lock().lsn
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
    /// and return the LSN just past it. If the log buffer is too full, the
    /// buffer is written out first.
    pub async fn append(&self, group: &[u8]) -> Result<Lsn, DbErr> {
        Ok(self.append_with(group, |r| r).await?.end_lsn)
    }

    /// Append like [`append`](Self::append) and, still holding the log
    /// mutex, call `f` with the group's LSN range. `Mtr::commit` uses this
    /// to put dirty pages on the flush list in LSN order.
    pub async fn append_with<R>(
        &self,
        group: &[u8],
        f: impl FnOnce(LogWriteResult) -> R,
    ) -> Result<R, DbErr> {
        let mut f = Some(f);
        loop {
            {
                let mut st = self.shared.state.lock();
                if let Ok(r) = st.append(group) {
                    return Ok((f.take().expect("called once"))(r));
                }
            }
            let lsn = self.get_lsn();
            // ref: log_buffer_flush_to_disk.
            self.write_to(lsn, true).await?;
        }
    }

    /// Append without waiting: `None` if the buffer must be written out
    /// first (call [`flush_up_to`](Self::flush_up_to) and retry).
    pub fn try_append(&self, group: &[u8]) -> Option<LogWriteResult> {
        self.shared.state.lock().append(group).ok()
    }

    /// Make the log durable up to `lsn` (write and fsync; one write serves
    /// all concurrent callers). This is the write-ahead-logging hook: a page
    /// whose newest modification is `lsn` may be written once this returns.
    pub async fn flush_up_to(&self, lsn: Lsn) -> Result<(), DbErr> {
        self.write_to(lsn, true).await
    }

    /// Write the log up to `lsn` to the files, with fsync if `flush`.
    ///
    /// ref: log/log0log.c `log_write_up_to`.
    pub async fn write_to(&self, lsn: Lsn, flush: bool) -> Result<(), DbErr> {
        if self.shared.state.lock().is_written(lsn, flush) {
            return Ok(());
        }
        if self.shared.files.is_none() {
            self.shared.write_detached(lsn, flush);
            return Ok(());
        }
        let shared = self.shared.clone();
        tokio::spawn(async move { shared.write_up_to_task(lsn, flush).await })
            .await
            .map_err(|_| DbErr::Panic)?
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
        tokio::spawn(async move {
            let _g = shared.checkpointer.lock().await;
            let Some((slot, block)) =
                shared.state.lock().prepare_checkpoint(oldest, write_always)
            else {
                return Ok(false);
            };
            if let Some(files) = &shared.files {
                files[0].write_all_at(block.to_vec(), slot as u64).await?;
                files[0].fsync().await?;
            }
            shared.state.lock().complete_checkpoint();
            Ok(true)
        })
        .await
        .map_err(|_| DbErr::Panic)?
    }

    /// Legacy synchronous `log_write_up_to` for the old buffer pool. Only a
    /// detached log ([`Log::new`]) can be written synchronously; for a log
    /// with files this logs an error and does nothing (use
    /// [`flush_up_to`](Self::flush_up_to)). INTERIM: removed with the old
    /// buffer pool (docs/design/buffer-pool.md, P5).
    pub fn write_up_to_sync(&self, lsn: Lsn, _wait: LogWaitMode, flush: bool) {
        if self.shared.state.lock().is_written(lsn, flush) {
            return;
        }
        if self.shared.files.is_some() {
            error!(
                "synchronous log write on a log with files; use flush_up_to"
            );
            return;
        }
        self.shared.write_detached(lsn, flush);
    }

    /// Legacy name of [`write_up_to_sync`](Self::write_up_to_sync).
    pub fn write_up_to(&mut self, lsn: Lsn, wait: LogWaitMode, flush: bool) {
        self.write_up_to_sync(lsn, wait, flush)
    }

    #[cfg(test)]
    pub(crate) fn with_state_locked<R>(
        &self,
        f: impl FnOnce(&mut LogState) -> R,
    ) -> R {
        f(&mut self.shared.state.lock())
    }
}

impl Shared {
    fn write_detached(&self, _lsn: Lsn, flush: bool) {
        let mut st = self.state.lock();
        let _ops = st.prepare_write(flush);
        st.complete_write(flush);
        let _ = self.flushed_tx.send(st.flushed_to_disk_lsn);
    }

    async fn write_up_to_task(
        &self,
        lsn: Lsn,
        flush: bool,
    ) -> Result<(), DbErr> {
        let _w = self.writer.lock().await;
        if *self.failed.lock() {
            return Err(DbErr::IoError);
        }
        let ops = {
            let mut st = self.state.lock();
            if st.is_written(lsn, flush) {
                return Ok(());
            }
            st.prepare_write(flush)
        };
        let files = self.files.as_ref().expect("log with files");
        let result = async {
            let mut touched = vec![false; files.len()];
            for op in ops {
                touched[op.file] = true;
                files[op.file].write_all_at(op.bytes, op.offset).await?;
            }
            if flush {
                for (f, t) in files.iter().zip(touched) {
                    if t {
                        f.fsync().await?;
                    }
                }
            }
            Ok::<(), DbErr>(())
        }
        .await;
        if let Err(e) = result {
            // The reference treats a failed log write as fatal.
            error!("redo log write failed: {e}");
            *self.failed.lock() = true;
            return Err(e);
        }
        let flushed = {
            let mut st = self.state.lock();
            st.complete_write(flush);
            st.flushed_to_disk_lsn
        };
        let _ = self.flushed_tx.send(flushed);
        Ok(())
    }
}
