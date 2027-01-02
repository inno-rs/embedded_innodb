//! The mini-transaction (design 2.3, 2.5, D16 of
//! `docs/design/buffer-pool.md`; `mtr/mtr0mtr.c`, `mtr/mtr0log.c`).
//!
//! # Shape
//!
//! ```text
//! let mut mtr = Mtr::new(&pool, &log).with_room();     // log_free_check + mtr_start
//! let s = mtr.get_x(page_id).await?;                   // X guard kept in the memo
//! let mut p = mtr.page_mut(s);                         // MtrPage: writes AND logs
//! p.write_u32(FIL_PAGE_NEXT, next);                    // MLOG_4BYTES
//! p.logged(rec, |frame| { /* compound change */ });    // any MlogRecord
//! mtr.commit().await?;                                 // log, note LSNs, release
//! ```
//!
//! * The memo owns the guards ([`Slot`] indexes it), so a modified page can
//!   never be unlatched before its modification has an LSN.
//! * [`Mtr::get_s`] returns the existing slot if the page is already
//!   latched by this mtr (S or X): recursive S is forbidden (D18).
//! * [`Mtr::commit`] closes the record group as `mtr_commit` does
//!   (`MLOG_SINGLE_REC_FLAG` on a single record, `MLOG_MULTI_REC_END`
//!   after several), appends it to the log and, *while the log append is
//!   still serialized* (inside [`MtrLogSink::append_group`]), notes
//!   `(start_lsn, end_lsn)` on every modified X page, then releases the
//!   guards in reverse order (`mtr_memo_pop_all`). The mtr can then be
//!   used again, like `mtr_commit` followed by `mtr_start`.
//! * The memo also holds index tree latches ([`IndexLatches`],
//!   `dict_index_get_lock`), released at commit like page latches.
//! * Dropping an mtr without committing releases every latch without
//!   logging. That is only correct if nothing was modified; a modified page
//!   would keep unlogged bytes, so debug builds assert.
//! * **Redo self-check** ([`set_redo_verify`], on by default in debug
//!   builds): every page an mtr modifies is copied when it is first written;
//!   at commit the record group is parsed back and applied to the copy with
//!   the recovery code (`recv_apply_log_rec_body`), and the result must
//!   equal the frame. An unlogged write, a wrong record type or an apply
//!   function that is not the inverse of its encoder fails the commit. So do
//!   records that have moved on a page with the same modify clock.
//!
//! ref: mtr/mtr0mtr.c, mtr/mtr0log.c, include/mtr0log.ic.

use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

#[cfg(any(test, feature = "test-hooks"))]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    buf::pool::shuttle_tests::{PASSES_ALWAYS, SPINNER_PASSES},
    tests::test0shuttle::bug_is_planted,
};
use crate::{
    buf::pool::{
        BufferPool, FreeFrames, GetMode, LatchMode, NewPage, PageGuard,
        PageReadGuard, PageWriteGuard,
        meta::{DescId, FrameMeta, ModifyClock},
        runtime::BoxFuture,
        wal::{LsnSource, RedoWal},
    },
    fil::fil0fil::Fil,
    fsp::fsp0io::SysAutoExtend,
    fut::fut0fut::PageLatch,
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId, UNIV_PAGE_SIZE},
    lock::lock0lock::LockSys,
    log::{
        log0apply::{
            recv_apply_log_rec_body_page, recv_apply_log_rec_body_zip,
        },
        log0log::{Log, Preflush},
        log0recv::{
            InsertRec, MlogBody, MlogRecord, encode_addr, encode_eight_bytes,
            encode_list_end_copy, encode_number, encode_rec_insert,
            encode_undo_insert, recv_parse_log_rec,
        },
        log0room::{LOG_ROOM_PER_TASK, LogRoom},
    },
    mtr::{
        mtr0latch::{IndexGuard, IndexLatches},
        mtr0stop::{Kept, Stop, wait_keeping},
        mtr0types::{MLOG_SINGLE_REC_FLAG, MlogType, MtrLogMode},
    },
    page::{
        page0page::{page_get_user_recs, page_rec_get_heap_no},
        page0types::{Page, PageRedo, PageWrite},
        page0zip::PageZipDes,
    },
    rem::rem0types::IndexDef,
    ut::{ut0latch::may_wait_for, ut0probe::probe},
};

/// How long an mtr tries to get the latch of a page before it stops and sleeps
/// ([`Mtr::try_get`]). To put a thread to sleep and to wake it takes many
/// microseconds. After this time, whoever has the latch most likely waits for
/// something itself, or isn't running.
const SPIN_LIMIT: Duration = Duration::from_micros(20);

#[cfg(test)]
thread_local! {
    /// How often this thread has begun to spin for the latch of a page. Another
    /// thread can wait for that.
    pub(crate) static N_SPINS: Arc<AtomicU64> = Arc::default();
}

static REDO_VERIFY: AtomicBool = AtomicBool::new(cfg!(debug_assertions));

/// Turns the redo self-check (module docs) on or off for mtrs started
/// afterwards. On by default in debug builds.
pub fn set_redo_verify(on: bool) {
    REDO_VERIFY.store(on, Ordering::Relaxed);
}

/// Whether the redo self-check is on.
pub fn redo_verify() -> bool {
    REDO_VERIFY.load(Ordering::Relaxed)
}

static REDO_VERIFIED_PAGES: AtomicU64 = AtomicU64::new(0);

/// How many page images the redo self-check has replayed and compared
/// since the process started (tests check that it ran).
pub fn redo_verified_pages() -> u64 {
    REDO_VERIFIED_PAGES.load(Ordering::Relaxed)
}

/// Where a committed mtr's record group goes.
pub trait MtrLogSink: Send + Sync {
    /// Append `group` (a closed mtr record group, possibly empty for
    /// `MTR_LOG_NONE`) and call `f(start_lsn, end_lsn)` while the append is
    /// still serialized against other appends and checkpoints (the 1.0.6
    /// log mutex), so the flush list never misses a modification that a
    /// checkpoint could skip.
    fn append_group(
        &self,
        group: &[u8],
        f: impl FnOnce(Lsn, Lsn),
    ) -> Result<(Lsn, Lsn), DbErr>;

    /// `log_free_check()`: called before an mtr that will modify pages
    /// starts, holding no latches, so the log can make room before the mtr
    /// needs it: write the log buffer, flush the pool's oldest pages
    /// through `pool` ([`Preflush`]) and checkpoint at the pool's oldest
    /// modification. `bytes` of the log are reserved ([`Log::room`]). The
    /// default (sinks without margins) does nothing.
    fn log_room<'a>(
        &'a self,
        pool: &'a dyn Preflush,
        bytes: u64,
    ) -> BoxFuture<'a, Result<LogRoom, DbErr>> {
        let _ = (pool, bytes);
        Box::pin(async { Ok(LogRoom::unlimited()) })
    }

    /// [`log_room`](Self::log_room) if that takes no waiting.
    fn try_log_room(&self, bytes: u64) -> Option<LogRoom> {
        let _ = bytes;
        Some(LogRoom::unlimited())
    }

    /// Writes the log if its buffer holds more than it should. `None` if there
    /// is nothing to do.
    fn write_if_overfull(&self) -> Option<BoxFuture<'_, Result<(), DbErr>>> {
        None
    }
}

impl MtrLogSink for Log {
    fn append_group(
        &self,
        group: &[u8],
        f: impl FnOnce(Lsn, Lsn),
    ) -> Result<(Lsn, Lsn), DbErr> {
        Ok(self.append_with(group, |r| {
            f(r.start_lsn, r.end_lsn);
            (r.start_lsn, r.end_lsn)
        }))
    }

    fn log_room<'a>(
        &'a self,
        pool: &'a dyn Preflush,
        bytes: u64,
    ) -> BoxFuture<'a, Result<LogRoom, DbErr>> {
        Box::pin(self.room(pool, bytes))
    }

    fn try_log_room(&self, bytes: u64) -> Option<LogRoom> {
        self.try_room(bytes)
    }

    fn write_if_overfull(&self) -> Option<BoxFuture<'_, Result<(), DbErr>>> {
        let lsn = self.overfull()?;
        Some(Box::pin(self.write_overfull(lsn)))
    }
}

impl MtrLogSink for RedoWal {
    fn append_group(
        &self,
        group: &[u8],
        f: impl FnOnce(Lsn, Lsn),
    ) -> Result<(Lsn, Lsn), DbErr> {
        self.0.append_group(group, f)
    }

    fn log_room<'a>(
        &'a self,
        pool: &'a dyn Preflush,
        bytes: u64,
    ) -> BoxFuture<'a, Result<LogRoom, DbErr>> {
        self.0.log_room(pool, bytes)
    }

    fn try_log_room(&self, bytes: u64) -> Option<LogRoom> {
        self.0.try_log_room(bytes)
    }

    fn write_if_overfull(&self) -> Option<BoxFuture<'_, Result<(), DbErr>>> {
        self.0.write_if_overfull()
    }
}

/// Interim sink without redo (design 3.4): LSNs come from the in-memory
/// [`LsnSource`]; the bytes are dropped.
impl MtrLogSink for LsnSource {
    fn append_group(
        &self,
        group: &[u8],
        f: impl FnOnce(Lsn, Lsn),
    ) -> Result<(Lsn, Lsn), DbErr> {
        let (s, e) = if group.is_empty() {
            let c = self.current();
            (c, c)
        } else {
            self.alloc(group.len() as u64)
        };
        f(s, e);
        Ok((s, e))
    }
}

/// The log of an engine: the redo log, or (tests, tools) only LSNs.
#[derive(Clone)]
pub enum LogSink {
    /// The redo log.
    Redo(Arc<Log>),
    /// No redo: LSNs from an in-memory counter.
    NoRedo(Arc<LsnSource>),
}

impl LogSink {
    /// The end LSN of the last mini-transaction that logged something.
    /// Without redo it comes from the in-memory counter; the redo log's
    /// own LSN stands still then.
    pub fn current_lsn(&self) -> Lsn {
        match self {
            LogSink::Redo(l) => l.get_lsn(),
            LogSink::NoRedo(l) => l.current(),
        }
    }

    /// Write and flush the log up to its current end (`log_write_up_to`
    /// with flush; a transaction commit with
    /// `innodb_flush_log_at_trx_commit = 1`; with `flush_method = nosync`
    /// only written). Nothing to do without redo.
    pub async fn flush_to_end(&self) -> Result<(), DbErr> {
        match self {
            LogSink::Redo(l) => l.commit_flush_up_to(l.get_lsn()).await,
            LogSink::NoRedo(_) => Ok(()),
        }
    }

    /// The log write of a transaction commit or prepare
    /// (`trx_commit_off_kernel`, `trx_prepare_off_kernel`) as
    /// `srv_flush_log_at_trx_commit` says: 0 leaves the log to the
    /// once-a-second background write and flush (an error if that has
    /// failed), 1 writes and flushes it
    /// up to its current end (only writes it with `flush_method =
    /// nosync`), 2 only writes it (it survives a process crash but not an
    /// OS crash until the background flush).
    pub async fn commit_write(
        &self,
        flush_log_at_trx_commit: u64,
    ) -> Result<(), DbErr> {
        #[cfg(any(test, feature = "test-hooks"))]
        if is_planted(Plant::CommitBeforeSync)
            && let (LogSink::Redo(l), 1) = (self, flush_log_at_trx_commit)
        {
            return l.write_to(l.get_lsn(), false).await;
        }
        if let Some(r) = self.nothing_to_write(flush_log_at_trx_commit) {
            return r;
        }
        match (self, flush_log_at_trx_commit) {
            (LogSink::NoRedo(_), _) => Ok(()),
            (LogSink::Redo(l), 2) => l.write_to(l.get_lsn(), false).await,
            (LogSink::Redo(l), _) => l.commit_flush_up_to(l.get_lsn()).await,
        }
    }

    /// The result of [`Self::commit_write`], if that writes nothing.
    pub(crate) fn nothing_to_write(
        &self,
        flush_log_at_trx_commit: u64,
    ) -> Option<Result<(), DbErr>> {
        match (self, flush_log_at_trx_commit) {
            (LogSink::NoRedo(_), _) => Some(Ok(())),
            (LogSink::Redo(l), 0) => Some(l.check_not_failed()),
            (LogSink::Redo(_), _) => None,
        }
    }
}

impl MtrLogSink for LogSink {
    fn append_group(
        &self,
        group: &[u8],
        f: impl FnOnce(Lsn, Lsn),
    ) -> Result<(Lsn, Lsn), DbErr> {
        match self {
            LogSink::Redo(l) => l.append_group(group, f),
            LogSink::NoRedo(l) => l.append_group(group, f),
        }
    }

    fn log_room<'a>(
        &'a self,
        pool: &'a dyn Preflush,
        bytes: u64,
    ) -> BoxFuture<'a, Result<LogRoom, DbErr>> {
        match self {
            LogSink::Redo(l) => l.log_room(pool, bytes),
            LogSink::NoRedo(l) => l.log_room(pool, bytes),
        }
    }

    fn try_log_room(&self, bytes: u64) -> Option<LogRoom> {
        match self {
            LogSink::Redo(l) => l.try_log_room(bytes),
            LogSink::NoRedo(l) => l.try_log_room(bytes),
        }
    }

    fn write_if_overfull(&self) -> Option<BoxFuture<'_, Result<(), DbErr>>> {
        match self {
            LogSink::Redo(l) => l.write_if_overfull(),
            LogSink::NoRedo(_) => None,
        }
    }
}

/// What an mtr needs besides the pool and the log to serve the page-access
/// traits of the upper layers (`FspIo`, `BtrIo`): file sizes and extension,
/// extent reservations, the index tree latches and the lock system.
pub struct MtrEnv {
    /// The tablespaces.
    pub fil: Arc<Fil>,
    /// `fil_space_t::n_reserved_extents`.
    reserved: parking_lot::Mutex<HashMap<SpaceId, u32>>,
    /// The system tablespace auto-extend settings.
    autoextend: parking_lot::Mutex<Option<SysAutoExtend>>,
    /// The index tree latches.
    pub index_latches: IndexLatches,
    /// The lock system whose record locks follow records the B-tree moves.
    pub lock_sys: Option<LockSys>,
    /// The insert buffer, once it is started (`ibuf::Ibuf::start`).
    ibuf: parking_lot::RwLock<Option<Arc<dyn crate::ibuf::IbufHooks>>>,
    /// See [`MtrEnv::stop`].
    stopped: AtomicBool,
    /// See [`MtrEnv::shutdown_has_begun`].
    closing: AtomicBool,
}

impl MtrEnv {
    /// An environment over `fil`.
    pub fn new(
        fil: Arc<Fil>,
        autoextend: Option<SysAutoExtend>,
        lock_sys: Option<LockSys>,
    ) -> Self {
        MtrEnv {
            fil,
            reserved: Default::default(),
            autoextend: parking_lot::Mutex::new(autoextend),
            index_latches: IndexLatches::default(),
            lock_sys,
            ibuf: parking_lot::RwLock::new(None),
            stopped: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        }
    }

    /// Frames in the pool have changes that will never be in the log, such as
    /// half a page split after a failed read. Where 1.0.6 ends the process,
    /// nothing is written to a data file any more, and no mini-transaction
    /// gets a page or commits a change. The next start recovers from the log.
    /// The caller still has the latches of these pages.
    pub(crate) fn stop(&self, why: &str) {
        self.fil.fail();
        if !self.stopped.swap(true, Ordering::Release) {
            tracing::error!(
                "{why}: the database can't be used any more until the engine \
                 is started again"
            );
        }
    }

    /// From now on, half a change waits for a frame only as long as others, so
    /// that the shutdown ends.
    pub(crate) fn shutdown_has_begun(&self) {
        self.closing.store(true, Ordering::Release);
    }

    /// Whether nothing works any more until the next start ([`MtrEnv::stop`]).
    pub(crate) fn has_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// An error after [`MtrEnv::stop`].
    fn check_not_stopped(&self) -> Result<(), DbErr> {
        if self.has_stopped() {
            return Err(DbErr::IoError);
        }
        Ok(())
    }

    /// Installs (or with `None` removes) the insert buffer the B-tree
    /// and the file space layer call.
    pub fn set_ibuf_hooks(
        &self,
        hooks: Option<Arc<dyn crate::ibuf::IbufHooks>>,
    ) {
        *self.ibuf.write() = hooks;
    }

    /// The insert buffer, if started.
    pub fn ibuf_hooks(&self) -> Option<Arc<dyn crate::ibuf::IbufHooks>> {
        self.ibuf.read().clone()
    }

    /// `fil_space_reserve_free_extents`.
    pub fn reserve_free_extents(
        &self,
        space: SpaceId,
        n_free_now: u32,
        n_to_reserve: u32,
    ) -> bool {
        let mut m = self.reserved.lock();
        let r = m.entry(space).or_default();
        if *r + n_to_reserve > n_free_now {
            false
        } else {
            *r += n_to_reserve;
            true
        }
    }

    /// `fil_space_release_free_extents`.
    pub fn release_free_extents(&self, space: SpaceId, n: u32) {
        let mut m = self.reserved.lock();
        let r = m.entry(space).or_default();
        *r = r.saturating_sub(n);
    }

    /// Extents currently reserved in `space`.
    pub fn n_reserved_extents(&self, space: SpaceId) -> u32 {
        self.reserved.lock().get(&space).copied().unwrap_or(0)
    }

    /// The system tablespace auto-extend settings.
    pub fn sys_autoextend(&self) -> Option<SysAutoExtend> {
        *self.autoextend.lock()
    }

    /// `autoextend_increment` in pages. Without a file that grows by itself
    /// it has no effect.
    pub(crate) fn set_sys_autoextend_increment(&self, pages: u32) {
        if let Some(a) = self.autoextend.lock().as_mut() {
            a.increment = pages;
        }
    }

    /// Updates the last data file size after an extension of space 0.
    pub(crate) fn set_sys_last_file_size(&self, pages: u32) {
        if let Some(a) = self.autoextend.lock().as_mut() {
            a.last_file_size = pages;
        }
    }
}

// ---------------------------------------------------------------------------
// The record buffer and per-page state.

/// Redo bytes of an mtr being built (`mtr->log` + `n_log_recs`).
#[derive(Debug, Default)]
pub struct MtrLog {
    bytes: Vec<u8>,
    n_recs: usize,
    mode: Option<MtrLogMode>,
    /// `MTR_LOG_NONE` was set at some point: the group does not describe
    /// every change, so the redo self-check is skipped.
    had_none: bool,
}

impl MtrLog {
    /// An empty buffer in `MTR_LOG_ALL` mode.
    pub fn new() -> Self {
        MtrLog { mode: Some(MtrLogMode::MtrLogModeAll), ..Default::default() }
    }

    fn push(&mut self, rec: &MlogRecord) {
        debug_assert!(!rec.single_rec, "the mtr sets the single-record flag");
        self.push_with(|out| rec.encode(out));
    }

    /// Appends the record that `encode` writes.
    fn push_with(&mut self, encode: impl FnOnce(&mut Vec<u8>)) {
        self.push_several(1, encode);
    }

    /// Appends the `n` records that `encode` writes.
    fn push_several(&mut self, n: usize, encode: impl FnOnce(&mut Vec<u8>)) {
        if matches!(self.mode, Some(MtrLogMode::MtrLogNone)) {
            return;
        }
        if self.bytes.capacity() == 0 {
            // Enough for the update of a small row with its undo record, or the
            // buffer grows several times.
            self.bytes.reserve(512);
        }
        encode(&mut self.bytes);
        self.n_recs += n;
    }

    /// `mtr_set_log_mode`; returns the old mode.
    pub fn set_mode(&mut self, mode: MtrLogMode) -> MtrLogMode {
        if mode == MtrLogMode::MtrLogNone {
            self.had_none = true;
        }
        self.mode.replace(mode).unwrap_or(MtrLogMode::MtrLogModeAll)
    }

    /// The current log mode.
    pub fn mode(&self) -> MtrLogMode {
        self.mode.unwrap_or(MtrLogMode::MtrLogModeAll)
    }

    /// Number of records (`mtr->n_log_recs`).
    pub fn n_recs(&self) -> usize {
        self.n_recs
    }

    /// The record bytes so far (before the group is closed).
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Close the group as `mtr_log_reserve_and_write` does and take it,
    /// leaving an empty `MTR_LOG_ALL` buffer.
    pub fn take_group(&mut self) -> Vec<u8> {
        match self.n_recs {
            0 => {}
            1 => self.bytes[0] |= MLOG_SINGLE_REC_FLAG,
            _ => MlogRecord::multi_rec_end().encode(&mut self.bytes),
        }
        let g = std::mem::take(&mut self.bytes);
        *self = MtrLog::new();
        g
    }

    /// Whether the redo self-check applies to this group.
    pub fn verifiable(&self) -> bool {
        !self.had_none
    }
}

/// The log of a mini-transaction, for the records of one page.
struct LogOfPage<'l> {
    log: &'l mut MtrLog,
    id: PageId,
}

impl PageRedo for LogOfPage<'_> {
    fn log(&mut self, ty: MlogType, body: MlogBody) {
        let PageId { space_id, page_no } = self.id;
        self.log.push(&MlogRecord::new(ty, space_id, page_no, body));
    }

    fn log_insert(&mut self, index: &IndexDef, rec: InsertRec<&[u8]>) {
        let page = (self.id.space_id, self.id.page_no);
        self.log.push_with(|out| encode_rec_insert(out, page, index, &rec));
    }

    fn log_list_end_copy(&mut self, index: &IndexDef, inserts: &[u8]) {
        let page = (self.id.space_id, self.id.page_no);
        self.log
            .push_with(|out| encode_list_end_copy(out, page, index, inserts));
    }
}

/// What an mtr knows about a page it X-latched.
#[derive(Debug, Default)]
pub struct PageState {
    /// The page was written (`mtr->modifications`).
    pub modified: bool,
    /// The page was written through [`MtrPage::raw_mut`]: the redo
    /// self-check cannot vouch for it.
    pub raw: bool,
    /// The page before the first write of this mtr (redo self-check). In a
    /// box, because every latched page has a state, and most have no copy.
    pub(crate) before: Option<Box<Before>>,
    /// The compressed page size of the page's space (0: uncompressed);
    /// the self-check applies file-page records the way 1.0.6 applies
    /// them to a page with a `page_zip`.
    pub zip_size: usize,
    /// The modify clock of the page was raised (redo self-check).
    pub clock_raised: bool,
}

/// A page before the first write of an mtr.
#[derive(Debug)]
pub(crate) struct Before {
    pub(crate) frame: Box<[u8]>,
    /// The compressed image, for a page of a compressed tablespace.
    pub(crate) zip: Option<PageZipDes>,
}

impl PageState {
    /// Copy `frame` as the before-image if the self-check is on and none
    /// was taken yet.
    pub fn snapshot(&mut self, frame: &[u8]) {
        self.snapshot_zip(frame, None);
    }

    /// [`PageState::snapshot`] of the frame and, for a page of a
    /// compressed tablespace, its compressed image.
    #[inline(always)]
    pub fn snapshot_zip(&mut self, frame: &[u8], zip: Option<&PageZipDes>) {
        if redo_verify() && self.before.is_none() {
            self.copy_before(frame, zip);
        }
    }

    #[cold]
    #[inline(never)]
    fn copy_before(&mut self, frame: &[u8], zip: Option<&PageZipDes>) {
        let (frame, zip) = (frame.into(), zip.cloned());
        self.before = Some(Box::new(Before { frame, zip }));
    }
}

/// Where `a` and `b` of the same length differ first. The self-check runs
/// after each change, and nearly always they are equal, which `==` sees much
/// faster than a loop over the bytes in a build without optimisation.
pub(crate) fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    if a == b {
        return None;
    }
    a.iter().zip(b).position(|(a, b)| a != b)
}

/// Where the redo of a compressed index page does not reproduce it, if
/// anywhere: compares `FIL_PAGE_PREV`, `FIL_PAGE_NEXT`, `FIL_PAGE_TYPE`
/// and the index page (`PAGE_HEADER` up to the trailer) of the frame, and
/// the compressed page but for its checksum, page number and LSN (which
/// the flush maintains), and the descriptor's `m_end` and `n_blobs`.
/// The other FIL fields of the frame are copied from the compressed
/// page by `page_zip_decompress` and are not kept by the page layer.
fn zip_index_page_diff(
    img: &[u8],
    zimg: &PageZipDes,
    frame: &[u8],
    zip: &PageZipDes,
) -> Option<String> {
    use crate::fil::fil0types::{FIL_PAGE_LSN, FIL_PAGE_PREV, FIL_PAGE_TYPE};
    use crate::{
        fil::fil0types::FIL_PAGE_DATA_END, page::page0page::PAGE_HEADER,
    };
    let frame_ranges = [
        FIL_PAGE_PREV..FIL_PAGE_LSN,
        FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2,
        PAGE_HEADER..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END,
    ];
    for r in frame_ranges {
        if let Some(i) = first_difference(&img[r.clone()], &frame[r.clone()]) {
            let i = r.start + i;
            return Some(format!(
                "frame byte {i} (frame {:#04x}, redo {:#04x})",
                frame[i], img[i]
            ));
        }
    }
    let n = zip.data.len();
    if zimg.data.len() != n {
        return Some("compressed page size".into());
    }
    for r in [FIL_PAGE_PREV..FIL_PAGE_LSN, FIL_PAGE_TYPE..n] {
        if let Some(i) =
            first_difference(&zimg.data[r.clone()], &zip.data[r.clone()])
        {
            let i = r.start + i;
            return Some(format!(
                "compressed byte {i} (page {:#04x}, redo {:#04x})",
                zip.data[i], zimg.data[i]
            ));
        }
    }
    if (zimg.m_end, zimg.n_blobs) != (zip.m_end, zip.n_blobs) {
        return Some(format!(
            "compressed page m_end/n_blobs ({}, {}) != redo ({}, {})",
            zip.m_end, zip.n_blobs, zimg.m_end, zimg.n_blobs
        ));
    }
    None
}

/// Whether a user record of the index page `before` has another place in
/// `after`, or is gone. A page whose records can't be read doesn't count.
fn records_moved(before: &[u8], after: &[u8]) -> bool {
    use crate::{
        buf::buf0zip::fil_page_get_type, fil::fil0types::FilPageType,
    };
    let index = FilPageType::Index as u16;
    if [before, after].iter().any(|p| fil_page_get_type(p) != index) {
        return false;
    }
    let places = |p: &[u8]| {
        let recs = page_get_user_recs(p)?;
        let place = |rec| (rec, page_rec_get_heap_no(p, rec));
        Ok::<Vec<_>, DbErr>(recs.into_iter().map(place).collect())
    };
    let (Ok(before), Ok(after)) = (places(before), places(after)) else {
        return false;
    };
    // Others may have come in between, but the order stays.
    let mut after = after.iter();
    !before.iter().all(|rec| after.any(|r| r == rec))
}

/// The redo self-check (module docs): parse `group` and apply the records
/// of each page to its before-image; the result must equal the frame
/// (and, for a compressed index page, the compressed image: see
/// `zip_index_page_diff`). `pages` gives each page's state, frame and
/// compressed image. Panics with the first difference.
///
/// It also panics if records have moved or gone, but the modify clock of the
/// page wasn't raised: a cursor that has stored its position there would go on
/// at the old place.
pub fn verify_redo_group<'a>(
    group: &[u8],
    pages: impl IntoIterator<
        Item = (PageId, &'a PageState, &'a [u8], Option<&'a PageZipDes>),
    >,
) {
    let mut recs: Vec<MlogRecord> = Vec::new();
    let mut pos = 0;
    while pos < group.len() {
        let (r, len) = recv_parse_log_rec(&group[pos..]).unwrap_or_else(|e| {
            panic!("redo self-check: unparsable record at {pos}: {e:?}")
        });
        pos += len;
        recs.push(r);
    }
    for (id, st, frame, zip) in pages {
        if !st.modified || st.raw {
            continue;
        }
        let Some(before) = &st.before else { continue };
        assert!(
            st.clock_raised || !records_moved(&before.frame, frame),
            "records of page {id} have moved, but its modify clock is the same"
        );
        let mut img = before.frame.to_vec();
        // `MLOG_(COMP_)PAGE_CREATE` is invalid on a compressed page (1.0.6
        // creates those with `page_create_zip`), but `btr_create`
        // (fsp0sys) still creates the root of a compressed index as an
        // uncompressed page until the B-tree supports compressed pages:
        // such a page is checked as a frame only.
        let creates_plain_page = recs.iter().any(|r| {
            r.space == id.space_id
                && r.page_no == id.page_no
                && matches!(
                    r.ty,
                    MlogType::MLogPageCreate | MlogType::MLogCompPageCreate
                )
        });
        let mut zimg = before
            .zip
            .clone()
            .filter(|_| zip.is_some() && !creates_plain_page);
        let page_recs = recs.iter().filter(|r| {
            r.space == id.space_id
                && r.page_no == id.page_no
                && !matches!(
                    r.ty,
                    MlogType::MLogMultiRecEnd
                        | MlogType::MLogDummyRecord
                        | MlogType::MLogFileCreate
                        | MlogType::MLogFileCreate2
                        | MlogType::MLogFileRename
                        | MlogType::MLogFileDelete
                )
        });
        for r in page_recs {
            let res = match zimg.as_mut() {
                Some(z) => recv_apply_log_rec_body_page(r, &mut img, Some(z)),
                None => recv_apply_log_rec_body_zip(r, &mut img, st.zip_size),
            };
            if let Err(e) = res {
                panic!("redo self-check: applying {:?} to {id}: {e:?}", r.ty);
            }
        }
        REDO_VERIFIED_PAGES.fetch_add(1, Ordering::Relaxed);
        let types = || -> Vec<MlogType> {
            recs.iter()
                .filter(|r| r.space == id.space_id && r.page_no == id.page_no)
                .map(|r| r.ty)
                .collect()
        };
        let is_index = crate::buf::buf0zip::fil_page_get_type(frame)
            == crate::fil::fil0types::FilPageType::Index as u16;
        if let (Some(zimg), Some(zip), true) = (&zimg, zip, is_index) {
            if let Some(d) = zip_index_page_diff(&img, zimg, frame, zip) {
                panic!(
                    "redo self-check: compressed page {id} differs from its \
                     redo: {d}; records {:?}",
                    types()
                );
            }
            continue;
        }
        if let Some(i) = first_difference(&img, frame) {
            panic!(
                "redo self-check: page {id} differs from its redo at byte \
                 {i} (frame {:#04x}, redo {:#04x}); records {:?}",
                frame[i],
                img[i],
                types()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// The mtr.

/// Index of a page latched by an mtr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Slot(usize);

enum MemoEntry<'p> {
    S(PageReadGuard<'p>),
    X {
        g: PageWriteGuard<'p>,
        st: PageState,
    },
    /// Will be created ([`Mtr::try_new_page`]).
    New(NewPage<'p>),
    IndexS(PageId, #[allow(dead_code)] IndexGuard<'p>),
    IndexX(PageId, #[allow(dead_code)] IndexGuard<'p>),
    Released,
}

impl MemoEntry<'_> {
    fn page_id(&self) -> Option<PageId> {
        match self {
            MemoEntry::S(g) => Some(g.page_id()),
            MemoEntry::X { g, .. } => Some(g.page_id()),
            _ => None,
        }
    }
}

/// Notes every page that an mtr has modified, while the append is still
/// serialized with others (`buf_flush_note_modification` under the log mutex).
fn note_modified<P: BufferPool>(
    pool: &P,
    memo: &mut [MemoEntry<'_>],
    start: Lsn,
    end: Lsn,
) {
    let mut changed = memo.iter_mut().filter_map(|e| match e {
        MemoEntry::X { g, st } if st.modified => Some(g),
        _ => None,
    });
    pool.note_modifications(&mut changed, start, end);
}

/// A mini-transaction over a [`BufferPool`] (module docs).
pub struct Mtr<'p, P: BufferPool, L: MtrLogSink> {
    pool: &'p P,
    log: &'p L,
    env: Option<&'p MtrEnv>,
    memo: Vec<MemoEntry<'p>>,
    buf: MtrLog,
    /// The room in the log that this mtr reserves with its first latch, or
    /// `None` if it works in the room of another one.
    needs: Option<u64>,
    /// What it has reserved. It ends when the latches are released.
    pub(crate) room: Option<LogRoom>,
    /// It only reads ([`Mtr::read_only`]).
    is_read_only: bool,
    /// A file couldn't grow before the first latch (`Waits::cannot_grow`), and isn't asked to again until the commit.
    pub(crate) cannot_grow: bool,
    /// The frames that [`Self::try_new_page`] takes first. What is left of them
    /// is given back with the latches.
    pub(crate) frames: FreeFrames<'p>,
    /// How many records it had logged when all its changes were whole
    /// ([`Mtr::whole_after`]).
    whole: Option<usize>,
    /// Pages that a step of the tree has waited for
    /// ([`waiting`](crate::fut::fut0fut::waiting)).
    pub(crate) kept: Kept<'p>,
    /// The S latches are for the row of a scan ([`GetMode::ForRows`]).
    pub(crate) for_rows: bool,
}

impl<'p, P: BufferPool, L: MtrLogSink> Mtr<'p, P, L> {
    /// `mtr_start` without `log_free_check` (read-only mtrs, or callers
    /// that already ran it).
    pub fn new(pool: &'p P, log: &'p L) -> Self {
        Self {
            pool,
            log,
            env: None,
            memo: Vec::new(),
            buf: MtrLog::new(),
            needs: None,
            room: None,
            is_read_only: false,
            cannot_grow: false,
            frames: FreeFrames::default(),
            whole: None,
            kept: Kept::default(),
            for_rows: false,
        }
    }

    /// [`Mtr::new`] with an [`MtrEnv`], for the page-access traits.
    pub fn with_env(pool: &'p P, log: &'p L, env: &'p MtrEnv) -> Self {
        Self {
            pool,
            log,
            env: Some(env),
            memo: Vec::new(),
            buf: MtrLog::new(),
            needs: None,
            room: None,
            is_read_only: false,
            cannot_grow: false,
            frames: FreeFrames::default(),
            whole: None,
            kept: Kept::default(),
            for_rows: false,
        }
    }

    /// `log_free_check(); mtr_start()`: for mtrs that will modify pages.
    /// The log's margins are kept through the pool's [`Preflush`]
    /// (`HashPool` and `BufPool` implement it).
    #[cfg(test)]
    pub async fn start(pool: &'p P, log: &'p L) -> Result<Self, DbErr>
    where
        P: Preflush,
    {
        let mut mtr = Self::new(pool, log).with_room();
        mtr.reserve_room().await?;
        Ok(mtr)
    }

    /// `log_free_check` whenever this mtr takes its first latch, also after
    /// a commit. An mtr that is started while its task holds latches of
    /// another one must not wait for the log.
    pub fn with_room(mut self) -> Self {
        self.needs = Some(LOG_ROOM_PER_TASK);
        self
    }

    /// This mtr changes nothing, which debug builds check in its commits.
    pub fn read_only(mut self) -> Self {
        self.is_read_only = true;
        self
    }

    /// Called before each latch.
    pub(crate) async fn reserve_room(&mut self) -> Result<(), DbErr> {
        if let (Some(bytes), None) = (self.needs, &self.room)
            && self.memo.is_empty()
        {
            self.room = Some(match self.log.try_log_room(bytes) {
                Some(room) => room,
                None => self.log.log_room(self.pool, bytes).await?,
            });
        }
        Ok(())
    }

    /// [`Self::reserve_room`], if that takes no waiting.
    fn try_reserve_room(&mut self) -> Result<(), Stop> {
        if let (Some(bytes), None) = (self.needs, &self.room)
            && self.memo.is_empty()
        {
            let room = self.log.try_log_room(bytes);
            self.room = Some(room.ok_or(Stop::LogRoom(bytes))?);
        }
        Ok(())
    }

    /// The pool.
    pub fn pool(&self) -> &'p P {
        self.pool
    }

    /// The environment, if any.
    pub fn env(&self) -> Option<&'p MtrEnv> {
        self.env
    }

    pub(crate) fn env_or_err(&self) -> Result<&'p MtrEnv, DbErr> {
        self.env.ok_or(DbErr::Error)
    }

    /// `mtr_set_log_mode`. Only `MtrLogModeAll` and `MtrLogNone` change
    /// what this mtr writes (`MtrLogShortInserts` / `MtrLogSpace` are
    /// interpreted by the record emitters, as in 1.0.6). Returns the old
    /// mode.
    pub fn set_log_mode(&mut self, mode: MtrLogMode) -> MtrLogMode {
        self.buf.set_mode(mode)
    }

    /// The current log mode.
    pub fn log_mode(&self) -> MtrLogMode {
        self.buf.mode()
    }

    fn find(&self, id: PageId) -> Option<Slot> {
        self.memo.iter().rposition(|e| e.page_id() == Some(id)).map(Slot)
    }

    fn push(&mut self, g: PageGuard<'p>) -> Slot {
        let e = match g {
            PageGuard::Read(g) => MemoEntry::S(g),
            PageGuard::Write(g) => Self::latched_x(g),
        };
        self.memo.push(e);
        Slot(self.memo.len() - 1)
    }

    /// Checks the result of a page access. If it failed after this mtr has
    /// changed a page, half of a change is left, and the engine stops. Not if
    /// the page is of a dropped tablespace: whoever meets those expects it.
    pub(crate) fn accessed<T>(&self, r: Result<T, DbErr>) -> Result<T, DbErr> {
        if self.env.is_none() {
            return r;
        }
        match r {
            Ok(g) => self.not_stopped().map(|()| g),
            Err(e) => {
                if e != DbErr::TablespaceDeleted {
                    self.stop_if_changed(&e);
                }
                Err(e)
            }
        }
    }

    fn not_stopped(&self) -> Result<(), DbErr> {
        self.env.map_or(Ok(()), MtrEnv::check_not_stopped)
    }

    /// Keeps the page that a try has latched, or ends after it has failed.
    #[inline]
    fn keep_tried(
        &mut self,
        g: Result<PageGuard<'p>, Stop>,
    ) -> Result<Slot, Stop> {
        let stop = match g {
            Ok(g) => match self.not_stopped() {
                Ok(()) => return Ok(self.push(g)),
                Err(e) => e.into(),
            },
            Err(stop) => stop,
        };
        self.give_room_back();
        Err(stop)
    }

    /// See [`FilePages::has_half_change`](crate::fut::fut0fut::FilePages::has_half_change).
    pub(crate) fn has_half_change(&self) -> bool {
        self.has_modifications() && self.whole != Some(self.buf.n_recs)
    }

    /// See [`FilePages::whole_after`](crate::fut::fut0fut::FilePages::whole_after).
    pub(crate) fn whole_after(&mut self, was_half: bool) {
        if !was_half && !self.buf.had_none {
            self.whole = Some(self.buf.n_recs);
        }
    }

    /// Stops the engine because of `e`, if this mtr has half a change.
    pub(crate) fn stop_if_changed(&self, e: &DbErr) {
        if let Some(env) = self.env
            && self.has_half_change()
        {
            env.stop(&format!("{e} in the middle of a mini-transaction"));
        }
    }

    /// Whether this mtr has changed the page of `slot`.
    pub(crate) fn has_changed(&self, slot: Slot) -> bool {
        matches!(&self.memo[slot.0], MemoEntry::X { st, .. } if st.modified)
    }

    /// The slot of `id` if this mtr holds it (`mtr_memo_contains`).
    pub fn slot_of(&self, id: PageId) -> Option<Slot> {
        self.find(id)
    }

    /// The latch this mtr holds on `id`.
    pub fn latch_of(&self, id: PageId) -> Option<LatchMode> {
        self.find(id).map(|s| self.latch_at(s))
    }

    /// The latch of a page that this mtr holds.
    pub(crate) fn latch_at(&self, s: Slot) -> LatchMode {
        match self.memo[s.0] {
            MemoEntry::X { .. } => LatchMode::Exclusive,
            _ => LatchMode::Shared,
        }
    }

    /// Whether to go on waiting for a frame after the time limit of the pool.
    /// In the middle of a change, an error would stop the engine, so this
    /// waits as long as it takes, as 1.0.6 always does, but not in a shutdown.
    /// The pool writes a warning each time. Those who have changed nothing give
    /// up, and leave their frames to the others.
    pub(crate) fn waits_on<T>(&self, r: &Result<T, DbErr>) -> bool {
        matches!(r, Err(DbErr::OutOfMemory))
            && self.has_modifications()
            && self.env.is_none_or(|env| {
                env.check_not_stopped().is_ok()
                    && !env.closing.load(Ordering::Acquire)
            })
    }

    /// See [`FilePages::wait_for`](crate::fut::fut0fut::FilePages::wait_for).
    pub(crate) async fn wait_for(&mut self, stop: Stop) -> Result<(), DbErr> {
        if let Stop::Grow(space, size) = stop
            && size > 0
        {
            may_wait_for("a longer file");
            self.grow(space, size).await;
            return Ok(());
        }
        self.frames = FreeFrames::default();
        // A read can merge entries of the insert buffer, and that writes log.
        self.reserve_room().await?;
        if matches!(stop, Stop::LogRoom(_)) {
            return Ok(());
        }
        let r = loop {
            let (pool, log) = (self.pool, self.log);
            let kept = &mut self.kept;
            let r =
                wait_keeping(kept, pool, log, self.env, stop.clone()).await;
            if !self.waits_on(&r) {
                break r;
            }
        };
        self.frames = self.accessed(r)?;
        Ok(())
    }

    /// S-latch `id` (`buf_page_get(.., RW_S_LATCH, ..)`). If this mtr
    /// already holds the page (S or X), returns that slot.
    pub async fn get_s(&mut self, id: PageId) -> Result<Slot, DbErr> {
        if let Some(s) = self.find(id) {
            return Ok(s);
        }
        self.reserve_room().await?;
        let mode =
            if self.for_rows { GetMode::ForRows } else { GetMode::Always };
        let g = loop {
            let g = self.pool.get(id, LatchMode::Shared, mode);
            let g = g.await;
            if !self.waits_on(&g) {
                break g;
            }
        };
        let g = self.accessed(g)?.ok_or(DbErr::Error)?;
        Ok(self.push(g))
    }

    /// X-latch `id`. Returns the slot if already held X; asking for X on a
    /// page this mtr holds S is an error (the upgrade would deadlock).
    pub async fn get_x(&mut self, id: PageId) -> Result<Slot, DbErr> {
        if let Some(s) = self.find(id) {
            return match self.memo[s.0] {
                MemoEntry::X { .. } => Ok(s),
                _ => {
                    debug_assert!(false, "S -> X upgrade of {id} in one mtr");
                    Err(DbErr::Error)
                }
            };
        }
        self.reserve_room().await?;
        let g = loop {
            let g = self.pool.get(id, LatchMode::Exclusive, GetMode::Always);
            let g = g.await;
            if !self.waits_on(&g) {
                break g;
            }
        };
        let g = self.accessed(g)?.ok_or(DbErr::Error)?;
        Ok(self.push(g))
    }

    /// Latches `id` if that takes no waiting and no read. This mtr must not
    /// hold the page already ([`Self::slot_of`]).
    pub fn try_get(
        &mut self,
        id: PageId,
        latch: LatchMode,
    ) -> Result<Slot, Stop> {
        debug_assert!(self.find(id).is_none(), "{id} is latched already");
        self.try_reserve_room()?;
        let g = self.pool.try_get(id, latch);
        let g = match g {
            Err(Stop::PageLatch(..)) => {
                let pool = self.pool;
                self.spin(id, latch, false, || pool.try_get(id, latch))
            }
            g => g,
        };
        self.keep_tried(g)
    }

    /// Somebody else has the latch of `id`. Mostly that is over within a
    /// microsecond or a few, so this tries `f` again for up to [`SPIN_LIMIT`],
    /// without sleeping. But not while this mtr keeps others away from a page or
    /// from a tree. The shared latch of the parent, which a search still has
    /// when it comes to a leaf, only stops those who change the parent.
    #[cold]
    pub(crate) fn spin<T>(
        &self,
        id: PageId,
        latch: LatchMode,
        has_waited: bool,
        f: impl Fn() -> Result<T, Stop>,
    ) -> Result<T, Stop> {
        let end = std::time::Instant::now() + SPIN_LIMIT;
        if !self.holds_exclusive() {
            #[cfg(test)]
            N_SPINS.with(|n| n.fetch_add(1, Ordering::Release));
            while self.pool.spin_for(id, latch, has_waited, end) {
                match f() {
                    Err(Stop::PageLatch(..)) => {}
                    r => return r,
                }
                // The latch was free, but others can be faster every time.
                if !cfg!(innodb_shuttle) && std::time::Instant::now() >= end {
                    break;
                }
            }
        }
        Err(Stop::PageLatch(id, latch))
    }

    /// Whether this mtr has an exclusive latch, of a page or of a tree.
    fn holds_exclusive(&self) -> bool {
        #[cfg(test)]
        if is_planted(Plant::SpinsWithLatch) {
            return false;
        }
        self.memo.iter().any(|e| match e {
            MemoEntry::X { .. }
            | MemoEntry::New(_)
            | MemoEntry::IndexX(..) => true,
            MemoEntry::S(_) | MemoEntry::IndexS(..) | MemoEntry::Released => {
                false
            }
        })
    }

    /// [`Self::try_get`] in shared mode, without a trace in the pool until
    /// [`Self::pages_used`]. After a wait for the page, it may pass a waiting
    /// writer.
    pub fn try_read(&mut self, id: PageId) -> Result<Slot, Stop> {
        debug_assert!(self.find(id).is_none(), "{id} is latched already");
        self.try_reserve_room()?;
        let has_waited = self.kept.has_waited_for(id);
        #[cfg(all(test, innodb_shuttle))]
        let has_waited = has_waited || bug_is_planted(PASSES_ALWAYS);
        let g = self.pool.try_read(id, has_waited);
        let g = match g {
            Err(Stop::PageLatch(..)) => {
                let shared = LatchMode::Shared;
                #[cfg(all(test, innodb_shuttle))]
                let has_waited = has_waited || bug_is_planted(SPINNER_PASSES);
                let pool = self.pool;
                let f = || pool.try_read(id, has_waited);
                self.spin(id, shared, has_waited, f)
            }
            g => g,
        };
        self.keep_tried(g.map(PageGuard::Read))
    }

    /// [`FilePages::try_latch`](crate::fut::fut0fut::FilePages::try_latch) of
    /// a page that this mtr doesn't hold.
    #[inline]
    pub(crate) fn try_latch_new(
        &mut self,
        id: PageId,
        latch: PageLatch,
    ) -> Result<Slot, Stop> {
        match latch {
            PageLatch::S if self.needs_room() => {
                self.try_get(id, LatchMode::Shared)
            }
            PageLatch::S => self.try_read(id),
            PageLatch::X => self.try_get(id, LatchMode::Exclusive),
        }
    }

    /// The pages that this mtr holds from [`Self::try_read`], and it has no
    /// others, have been used.
    pub fn pages_used(&self) {
        for e in &self.memo {
            if let MemoEntry::S(g) = e {
                self.pool.used(g, self.for_rows);
            }
        }
    }

    /// `buf_page_create`: X-latch `id` without reading it (frame
    /// initialized per `BufferPool::create`). The caller then initializes
    /// the page through [`Mtr::page_mut`] with logged records (e.g.
    /// `MLOG_INIT_FILE_PAGE`).
    ///
    /// If this mtr already holds the page X (it freed and re-allocated it),
    /// the frame is re-initialized in place.
    #[cfg(test)]
    pub async fn create(&mut self, id: PageId) -> Result<Slot, DbErr> {
        if let Some(s) = self.find(id) {
            return self.create_held(s);
        }
        self.reserve_room().await?;
        let g = loop {
            let g = self.pool.create(id).await;
            if !self.waits_on(&g) {
                break g;
            }
        };
        let g = self.accessed(g)?;
        self.memo.push(Self::latched_x(g));
        Ok(Slot(self.memo.len() - 1))
    }

    fn latched_x(mut g: PageWriteGuard<'p>) -> MemoEntry<'p> {
        let (f, z) = g.page_and_zip_internal();
        let zip_size = z.as_ref().map_or(0, |z| z.data.len());
        let mut st = PageState { zip_size, ..Default::default() };
        st.snapshot_zip(f, z.as_deref());
        MemoEntry::X { g, st }
    }

    /// Creates the page of `s`, which this mtr has latched, once more.
    fn create_held(&mut self, s: Slot) -> Result<Slot, DbErr> {
        let MemoEntry::X { g, st } = &mut self.memo[s.0] else {
            debug_assert!(false, "create of a page that is S-latched");
            return Err(DbErr::Error);
        };
        let (f, mut zip) = g.page_and_zip_internal();
        crate::buf::pool::init_created_frame(f);
        if let Some(z) = zip.as_deref_mut() {
            z.data.fill(0);
            z.reset_log();
        }
        // buf_page_create is not logged (1.0.6 resets FIL_PAGE_TYPE and
        // the list pointers without redo, and recovery does not redo
        // it): the records this mtr wrote for the page before the
        // re-create no longer describe the frame, so the redo
        // self-check cannot cover it. Exempt it if it was changed.
        if st.modified {
            st.raw = true;
        }
        st.modified = true;
        st.before = None;
        st.snapshot_zip(f, zip.as_deref());
        Ok(s)
    }

    fn find_new(&self, id: PageId) -> Option<usize> {
        let is_it = |e: &MemoEntry<'_>| matches!(e, MemoEntry::New(new) if new.page_id() == id);
        self.memo.iter().position(is_it)
    }

    /// Whether this mtr has latched `id`, or can create it at once.
    pub(crate) fn has_new(&self, id: PageId) -> bool {
        self.find(id).is_some() || self.find_new(id).is_some()
    }

    /// Latches `id` so that [`Self::create_now`] can create it, for a plain
    /// function before its first change. The page isn't changed yet, and this
    /// mtr can't use it before it is created.
    pub fn try_new_page(&mut self, id: PageId) -> Result<(), Stop> {
        if let Some(s) = self.find(id) {
            debug_assert!(matches!(self.memo[s.0], MemoEntry::X { .. }));
            return Ok(());
        }
        if self.find_new(id).is_some() {
            return Ok(());
        }
        self.try_reserve_room()?;
        let new = self.pool.try_new(id, &mut self.frames);
        match new.and_then(|g| Ok(self.accessed(Ok(g))?)) {
            Ok(new) => {
                self.memo.push(MemoEntry::New(new));
                Ok(())
            }
            Err(stop) => {
                self.give_room_back();
                Err(stop)
            }
        }
    }

    /// [`Self::try_new_page`] for all of `ids`. It takes frames only after it
    /// has latched all that are in the pool. If there are too few for all
    /// others, it gives back those that it has got. [`Stop::Frames`] then names
    /// the frames for all of them, and for the new pages that this mtr had
    /// before, because they leave the pool until the next try.
    pub fn try_new_pages(&mut self, ids: &[PageId]) -> Result<(), Stop> {
        let (there, missing): (Vec<_>, Vec<_>) =
            ids.iter().partition(|&&id| self.pool.peek(id));
        for &id in &there {
            self.try_new_page(id)?;
        }
        let before = self.memo.len();
        for &id in &missing {
            match self.try_new_page(id) {
                Ok(()) => {}
                Err(Stop::Frames(_)) => {
                    self.memo.truncate(before);
                    self.give_room_back();
                    let fresh = self.memo.iter().filter_map(|e| match e {
                        MemoEntry::New(p) if p.is_fresh() => Some(p.page_id()),
                        _ => None,
                    });
                    let n = self.frames_for(fresh.chain(missing));
                    return Err(Stop::Frames(n));
                }
                Err(stop) => return Err(stop),
            }
        }
        Ok(())
    }

    /// The frames for new `pages`, with those for their compressed images.
    fn frames_for(&self, pages: impl Iterator<Item = PageId>) -> usize {
        let (mut n_pages, mut zip_bytes) = (0, 0);
        for page in pages {
            n_pages += 1;
            let space = self.pool.fil().loaded(page.space_id);
            zip_bytes += space.map_or(0, |s| s.zip_size());
        }
        n_pages + zip_bytes.div_ceil(UNIV_PAGE_SIZE)
    }

    /// [`Self::create`] for a plain function. The page is latched already
    /// ([`Self::try_new_page`]). If it isn't and can't be now, that is an
    /// error, which stops the engine if something has changed.
    pub fn create_now(&mut self, id: PageId) -> Result<Slot, DbErr> {
        if let Some(s) = self.find(id) {
            return self.create_held(s);
        }
        if self.find_new(id).is_none()
            && let Err(stop) = self.try_new_page(id)
        {
            tracing::error!(
                "page {id} is created without its latch: {stop:?}"
            );
            let e = match stop {
                Stop::Failed(e) => e,
                _ => DbErr::Error,
            };
            return self.accessed(Err(e));
        }
        let at = self.find_new(id).expect("it is latched");
        let e = std::mem::replace(&mut self.memo[at], MemoEntry::Released);
        if let MemoEntry::New(new) = e {
            self.memo[at] = Self::latched_x(new.create());
        }
        Ok(Slot(at))
    }

    /// Bring a guard acquired elsewhere into the memo. If this mtr already
    /// holds the page, the guard is dropped (released) and the existing
    /// slot is returned.
    pub fn adopt(&mut self, g: PageGuard<'p>) -> Slot {
        if let Some(s) = self.find(g.page_id()) {
            drop(g);
            return s;
        }
        self.push(g)
    }

    /// Release a latch before commit: an S latch (latch coupling,
    /// `mtr_release_s_latch_at_savepoint`) or an X latch on a page this mtr
    /// did not modify (`btr_leaf_page_release`). Releasing a modified page
    /// would unlatch it without an LSN; that panics.
    pub fn release(&mut self, s: Slot) {
        match &self.memo[s.0] {
            MemoEntry::S(_) => {}
            MemoEntry::X { st, .. } => {
                assert!(!st.modified, "release of a modified page");
            }
            _ => panic!("slot released twice"),
        }
        self.memo[s.0] = MemoEntry::Released;
        while let Some(MemoEntry::Released) = self.memo.last() {
            self.memo.pop();
        }
    }

    /// See [`BtrIo::keep_only`](crate::btr::btr0io::BtrIo::keep_only).
    pub(crate) fn keep_only(&mut self, savepoint: usize, page: PageId) {
        for e in &self.memo[savepoint..] {
            if let MemoEntry::S(g) = e {
                self.pool.used(g, self.for_rows);
            }
        }
        let kept = match self.find(page) {
            Some(s) if s.0 >= savepoint => {
                self.memo.swap(savepoint, s.0);
                savepoint + 1
            }
            _ => savepoint,
        };
        self.memo.truncate(kept);
    }

    /// Whether this mtr reserves room in the log with its first latch.
    pub(crate) fn needs_room(&self) -> bool {
        self.needs.is_some()
    }

    /// Release an S latch before commit.
    pub fn release_s(&mut self, s: Slot) {
        assert!(
            matches!(self.memo[s.0], MemoEntry::S(_)),
            "release_s on a slot that is not S"
        );
        self.memo[s.0] = MemoEntry::Released;
    }

    /// `mtr_s_lock` / `mtr_x_lock` of the tree latch of `index`. A latch this
    /// mtr already holds is not taken again
    /// (asking for X while holding S is an error: it would deadlock).
    pub async fn lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> Result<(), DbErr> {
        let root = index.root_page_id();
        match self.index_latch(root) {
            Some(true) => return Ok(()),
            Some(false) if !exclusive => return Ok(()),
            Some(false) => {
                debug_assert!(false, "index latch S -> X upgrade");
                return Err(DbErr::Error);
            }
            None => {}
        }
        self.reserve_room().await?;
        let l = &self.env_or_err()?.index_latches;
        let e = if exclusive {
            MemoEntry::IndexX(root, l.lock(index, LatchMode::Exclusive).await)
        } else {
            MemoEntry::IndexS(root, l.lock(index, LatchMode::Shared).await)
        };
        self.memo.push(e);
        Ok(())
    }

    /// [`Self::lock_index`] if that takes no waiting.
    pub fn try_lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> Result<(), Stop> {
        let root = index.root_page_id();
        match self.index_latch(root) {
            Some(has_x) if has_x || !exclusive => return Ok(()),
            Some(_) => {
                debug_assert!(false, "index latch S -> X upgrade");
                return Err(Stop::Failed(DbErr::Error));
            }
            None => {}
        }
        self.try_reserve_room()?;
        let l = &self.env_or_err()?.index_latches;
        let mode = match exclusive {
            true => LatchMode::Exclusive,
            false => LatchMode::Shared,
        };
        match l.try_lock(index, mode) {
            Ok(g) => {
                self.memo.push(match exclusive {
                    true => MemoEntry::IndexX(root, g),
                    false => MemoEntry::IndexS(root, g),
                });
                Ok(())
            }
            Err(stop) => {
                self.give_room_back();
                Err(stop)
            }
        }
    }

    /// The index tree latch this mtr holds: `Some(true)` for X.
    pub fn index_latch(&self, root: PageId) -> Option<bool> {
        let mut out = None;
        for e in &self.memo {
            match e {
                MemoEntry::IndexX(r, _) if *r == root => return Some(true),
                MemoEntry::IndexS(r, _) if *r == root => out = Some(false),
                _ => {}
            }
        }
        out
    }

    /// Release the index tree latch of `root` before commit.
    pub fn release_index(&mut self, root: PageId) {
        for e in &mut self.memo {
            if matches!(e, MemoEntry::IndexS(r, _) | MemoEntry::IndexX(r, _)
                if *r == root)
            {
                *e = MemoEntry::Released;
            }
        }
    }

    /// Read access to a latched page.
    pub fn page(&self, s: Slot) -> Page<&[u8]> {
        Page::new_checked(self.bytes(s)).expect("frames are page sized")
    }

    /// The bytes of a latched page.
    pub fn bytes(&self, s: Slot) -> &[u8] {
        match &self.memo[s.0] {
            MemoEntry::S(g) => g.as_ref(),
            MemoEntry::X { g, .. } => g.as_ref(),
            _ => panic!("slot was released"),
        }
    }

    /// The compressed image of a latched page (`buf_block_get_page_zip`),
    /// for a page of a compressed tablespace.
    pub fn zip(&self, s: Slot) -> Option<&PageZipDes> {
        match &self.memo[s.0] {
            MemoEntry::S(g) => g.zip(),
            MemoEntry::X { g, .. } => g.zip(),
            _ => panic!("slot was released"),
        }
    }

    /// The compressed page size of a latched page (0: uncompressed).
    pub fn zip_size(&self, s: Slot) -> usize {
        self.zip(s).map_or(0, |z| z.data.len())
    }

    /// The page id of a slot.
    pub fn page_id(&self, s: Slot) -> PageId {
        self.memo[s.0].page_id().expect("slot was released")
    }

    /// Logged write access to an X-latched page. Panics on an S slot.
    pub fn page_mut(&mut self, s: Slot) -> MtrPage<'_> {
        let (bytes, zip, st, id) = match &mut self.memo[s.0] {
            MemoEntry::X { g, st } => {
                let id = g.page_id();
                // Not `as_mut`: the guard's dirty flag would demand a
                // note_modification even if nothing is written; the memo's
                // state tracks writes instead.
                // Nearly no page has a compressed image, and to look for it
                // takes longer than all the rest.
                debug_assert_eq!(st.zip_size, g.zip_size());
                let (bytes, zip) = match st.zip_size {
                    0 => (g.bytes_mut_internal(), None),
                    _ => g.page_and_zip_internal(),
                };
                st.snapshot_zip(bytes, zip.as_deref());
                (bytes, zip, st, id)
            }
            MemoEntry::S(_) => panic!("page_mut on an S-latched slot"),
            _ => panic!("slot was released"),
        };
        MtrPage { bytes, zip, log: &mut self.buf, st, id }
    }

    /// The frame of a latched page and its `buf_block_get_modify_clock`.
    pub fn modify_clock(&self, s: Slot) -> ModifyClock {
        let (frame, meta) = self.desc_and_meta(s);
        (frame, meta.modify_clock.load(Ordering::Acquire))
    }

    /// When a latched page was first used since it came into the pool.
    pub fn access_time(&self, s: Slot) -> u32 {
        self.desc_and_meta(s).1.access_time.load(Ordering::Relaxed)
    }

    fn desc_and_meta(&self, s: Slot) -> (DescId, &FrameMeta) {
        match &self.memo[s.0] {
            MemoEntry::S(g) => (g.desc(), g.meta()),
            MemoEntry::X { g, .. } => (g.desc(), g.meta()),
            _ => panic!("slot was released"),
        }
    }

    /// `buf_block_modify_clock_inc` (needs X).
    pub fn modify_clock_inc(&mut self, s: Slot) {
        match &mut self.memo[s.0] {
            MemoEntry::X { g, st } => {
                st.clock_raised = true;
                self.pool.modify_clock_inc(g);
            }
            _ => panic!("modify_clock_inc without an X latch"),
        }
    }

    /// Append a record that is not tied to a page modification through
    /// [`MtrPage`] (file operations, `MLOG_DUMMY_RECORD`). Page records
    /// belong in [`MtrPage::logged`], so the page gets its LSN.
    pub fn log_record(&mut self, rec: MlogRecord) {
        debug_assert!(
            !matches!(
                rec.body,
                MlogBody::NBytes { .. } | MlogBody::EightBytes { .. }
            ),
            "page writes go through page_mut"
        );
        self.buf.push(&rec);
    }

    /// Number of records logged so far (`mtr->n_log_recs`).
    pub fn n_log_recs(&self) -> usize {
        self.buf.n_recs
    }

    /// True if a page was modified (`mtr->modifications`).
    pub fn has_modifications(&self) -> bool {
        self.memo
            .iter()
            .any(|e| matches!(e, MemoEntry::X { st, .. } if st.modified))
    }

    /// The record bytes written so far (before the group is closed).
    pub fn log_bytes(&self) -> &[u8] {
        &self.buf.bytes
    }

    /// `mtr_commit`. Returns `(start_lsn, end_lsn)` of the group, or
    /// `None` if nothing was modified or logged (no log write, latches
    /// released). The mtr is empty afterwards and may be used again.
    pub async fn commit(&mut self) -> Result<Option<(Lsn, Lsn)>, DbErr> {
        let (lsns, _) = self.commit_low(None)?;
        probe!(stop);
        Ok(lsns)
    }

    /// `mtr_commit`, keeping the X latch on `id` (if this mtr holds one):
    /// the page is noted as modified like the others and its guard is
    /// returned, to be [adopted](Self::adopt) by the next mini-transaction
    /// (1.0.6 re-latches a block it holds recursively in a new mtr, as
    /// `ibuf_merge_or_delete_for_page` does with the page being read).
    /// The caller has the `probe!(stop)`.
    pub fn commit_keep(
        &mut self,
        id: PageId,
    ) -> Result<Option<PageWriteGuard<'p>>, DbErr> {
        let keep = self.find(id).map(|s| s.0);
        self.commit_low(keep).map(|(_, g)| g)
    }

    /// `mtr_set_savepoint`: the number of latches in the memo.
    pub fn savepoint(&self) -> usize {
        self.memo.len()
    }

    /// `mtr_commit`, keeping the latches taken before `savepoint` for the
    /// next mini-transaction. The kept pages are noted as modified like
    /// the others. This is what 1.0.6 gets from committing a second mtr
    /// that latched the same blocks recursively. If the commit fails, no
    /// latch is kept.
    ///
    /// Who writes a large value does this after each page, with one room for
    /// all of them. So the log buffer is written here if it is overfull.
    pub async fn commit_to_savepoint(
        &mut self,
        savepoint: usize,
    ) -> Result<(), DbErr> {
        let _lsns = self.commit_log()?;
        while self.memo.len() > savepoint {
            drop(self.memo.pop());
        }
        self.give_room_back();
        for e in &mut self.memo {
            if let MemoEntry::X { st, .. } = e {
                *st =
                    PageState { zip_size: st.zip_size, ..Default::default() };
            }
        }
        probe!(ChangesCommitted { lsns: _lsns });
        if let Some(write) = self.log.write_if_overfull()
            && let Err(e) = write.await
        {
            self.release_all();
            return Err(e);
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn commit_low(
        &mut self,
        keep: Option<usize>,
    ) -> Result<(Option<(Lsn, Lsn)>, Option<PageWriteGuard<'p>>), DbErr> {
        debug_assert!(!self.for_rows, "a row is still looked up");
        let lsns = self.commit_log()?;
        let kept = self.take_kept(keep);
        self.release_all();
        probe!(locked, ChangesCommitted { lsns });
        Ok((lsns, kept))
    }

    /// The part of `mtr_commit` before the latches are released: writes
    /// the log and notes the modified pages. Releases all latches if that
    /// fails.
    fn commit_log(&mut self) -> Result<Option<(Lsn, Lsn)>, DbErr> {
        self.whole = None;
        if !self.has_modifications() && self.buf.n_recs == 0 {
            self.buf = MtrLog::new();
            return Ok(None);
        }
        let group = self.close_group();
        let lsns = match self.env.map(MtrEnv::check_not_stopped) {
            Some(Err(e)) => Err(e),
            _ => {
                let (pool, memo) = (self.pool, &mut self.memo);
                self.log.append_group(&group, |start, end| {
                    note_modified(pool, memo, start, end);
                })
            }
        };
        self.logged(lsns).map(Some)
    }

    /// [`Self::commit`] for a plain function. The caller has the
    /// `probe!(stop)`.
    pub fn commit_now(&mut self) -> Result<Option<(Lsn, Lsn)>, DbErr> {
        let lsns = self.commit_log()?;
        self.release_all();
        probe!(locked, ChangesCommitted { lsns });
        Ok(lsns)
    }

    /// The end of the log of this mtr, which has changed something.
    fn close_group(&mut self) -> Vec<u8> {
        debug_assert!(!self.is_read_only, "a read has changed a page");
        let verifiable = self.buf.verifiable();
        let group = self.buf.take_group();
        if verifiable && redo_verify() {
            verify_redo_group(
                &group,
                self.memo.iter().filter_map(|e| match e {
                    MemoEntry::X { g, st } => {
                        Some((g.page_id(), st, g.as_ref(), g.zip()))
                    }
                    _ => None,
                }),
            );
        }
        group
    }

    /// The end of an append. If it has failed, all latches are released.
    fn logged(
        &mut self,
        lsns: Result<(Lsn, Lsn), DbErr>,
    ) -> Result<(Lsn, Lsn), DbErr> {
        match lsns {
            Ok(l) => Ok(l),
            Err(e) => {
                // The log refused the group (it is full or failed), or this
                // is half a change: the frames hold changes no LSN covers.
                if let Some(env) = self.env {
                    env.stop("changes of a mini-transaction are not logged");
                }
                for e in self.memo.iter_mut() {
                    if let MemoEntry::X { st, .. } = e {
                        st.modified = false;
                    }
                }
                self.release_all();
                Err(e)
            }
        }
    }

    fn take_kept(
        &mut self,
        keep: Option<usize>,
    ) -> Option<PageWriteGuard<'p>> {
        let i = keep?;
        match std::mem::replace(&mut self.memo[i], MemoEntry::Released) {
            MemoEntry::X { g, .. } => Some(g),
            other => {
                self.memo[i] = other;
                None
            }
        }
    }

    /// Release every latch, last acquired first.
    fn release_all(&mut self) {
        self.cannot_grow = false;
        self.frames = FreeFrames::default();
        // In their place: a `pop` would move each one first.
        for i in (0..self.memo.len()).rev() {
            self.memo.truncate(i);
        }
        self.give_room_back();
    }

    /// The room is reserved as long as there are latches.
    fn give_room_back(&mut self) {
        if self.memo.is_empty() {
            self.room = None;
        }
    }
}

impl<P: BufferPool, L: MtrLogSink> Drop for Mtr<'_, P, L> {
    fn drop(&mut self) {
        if self.has_modifications() {
            // Unlogged changes stay in the frames: the caller lost data.
            if let Some(env) = self.env {
                env.stop("a mini-transaction was dropped after a change");
            }
            let ids: Vec<PageId> = self
                .memo
                .iter()
                .filter_map(|e| match e {
                    MemoEntry::X { g, st } if st.modified => Some(g.page_id()),
                    _ => None,
                })
                .collect();
            tracing::error!(
                ?ids,
                "mtr dropped without commit after modifying pages"
            );
            if !std::thread::panicking() {
                debug_assert!(
                    false,
                    "mtr dropped without commit after modifying {ids:?}"
                );
            }
        }
        self.release_all();
    }
}

/// Logged write access to one X-latched page of an mtr (design 2.5). Every
/// setter writes the page *and* appends the matching redo record.
pub struct MtrPage<'m> {
    bytes: &'m mut [u8],
    /// The compressed image, for a page of a compressed tablespace.
    zip: Option<&'m mut PageZipDes>,
    log: &'m mut MtrLog,
    st: &'m mut PageState,
    id: PageId,
}

impl<'m> MtrPage<'m> {
    /// A logged view of `bytes` (page `id`) whose records go to `log`.
    /// For page sources other than [`Mtr`] (the in-memory test spaces);
    /// the caller takes the before-image ([`PageState::snapshot`]).
    pub fn new(
        bytes: &'m mut [u8],
        log: &'m mut MtrLog,
        st: &'m mut PageState,
        id: PageId,
    ) -> Self {
        debug_assert_eq!(bytes.len(), UNIV_PAGE_SIZE);
        MtrPage { bytes, zip: None, log, st, id }
    }

    /// [`MtrPage::new`] for a page of a compressed tablespace, with its
    /// compressed image `zip` (`st.zip_size` is set from it).
    pub fn with_zip(
        bytes: &'m mut [u8],
        zip: Option<&'m mut PageZipDes>,
        log: &'m mut MtrLog,
        st: &'m mut PageState,
        id: PageId,
    ) -> Self {
        debug_assert_eq!(bytes.len(), UNIV_PAGE_SIZE);
        st.zip_size = zip.as_ref().map_or(0, |z| z.data.len());
        MtrPage { bytes, zip, log, st, id }
    }

    fn check(&self, off: usize, len: usize) {
        assert!(
            off.checked_add(len).is_some_and(|e| e <= UNIV_PAGE_SIZE),
            "write of {len} bytes at {off} outside the page"
        );
        // A file-space page of a compressed space is its first zip_size
        // bytes; a write past them would be lost when it is flushed.
        debug_assert!(
            self.zip.as_ref().is_none_or(|z| {
                off + len <= z.data.len()
                    || crate::buf::buf0zip::zip_page_kind(
                        crate::buf::buf0zip::fil_page_get_type(self.bytes),
                    ) != crate::buf::buf0zip::ZipPageKind::Frame
            }),
            "write of {len} bytes at {off} past the compressed page size"
        );
    }

    /// The compressed image (`buf_block_get_page_zip`), for a page of a
    /// compressed tablespace.
    pub fn zip(&self) -> Option<&PageZipDes> {
        self.zip.as_deref()
    }

    /// The compressed page size (0: uncompressed).
    pub fn zip_size(&self) -> usize {
        self.zip.as_ref().map_or(0, |z| z.data.len())
    }

    /// Unlogged access to the frame and the compressed image together.
    /// Marks the page modified; logging the change is the caller's (with
    /// [`MtrPage::log_only`]), so the redo self-check still covers it.
    pub fn split_zip(&mut self) -> (&mut [u8], Option<&mut PageZipDes>) {
        self.st.modified = true;
        (&mut *self.bytes, self.zip.as_deref_mut())
    }

    /// [`MtrPage::logged`] for a change that also updates the compressed
    /// image: `f` gets the frame and the image (if any).
    pub fn logged_zip<R>(
        &mut self,
        rec: MlogRecord,
        f: impl FnOnce(&mut [u8], Option<&mut PageZipDes>) -> R,
    ) -> R {
        assert_eq!(
            (rec.space, rec.page_no),
            (self.id.space_id, self.id.page_no),
            "record for another page"
        );
        let r = f(self.bytes, self.zip.as_deref_mut());
        self.st.modified = true;
        self.log.push(&rec);
        r
    }

    /// [`MtrPage::redo`] for an operation on the frame and the compressed
    /// image (`page_zip_*` functions that log through a `PageRedo`).
    pub fn redo_zip<R>(
        &mut self,
        f: impl FnOnce(&mut [u8], Option<&mut PageZipDes>, &mut dyn PageRedo) -> R,
    ) -> R {
        let mut recs = LogOfPage { log: &mut *self.log, id: self.id };
        let r = f(self.bytes, self.zip.as_deref_mut(), &mut recs);
        self.st.modified = true;
        r
    }

    /// [`MtrPage::redo_zip`] for an insert, which returns `None` if there is
    /// no room. Then nothing has been written, and the page doesn't count as
    /// changed. Not so if it is compressed: the frame was changed and rebuilt.
    pub fn insert_zip<T>(
        &mut self,
        f: impl FnOnce(
            &mut [u8],
            Option<&mut PageZipDes>,
            &mut dyn PageRedo,
        ) -> Result<Option<T>, DbErr>,
    ) -> Result<Option<T>, DbErr> {
        let modified = self.st.modified || self.zip.is_some();
        let r = self.redo_zip(f);
        if matches!(r, Ok(None)) {
            self.st.modified = modified;
        }
        r
    }

    /// A change that `ty` and `body` describe. If `f` returns an error, it has
    /// left the page as it was, so the page doesn't count as changed.
    pub fn try_redo_zip<T>(
        &mut self,
        ty: MlogType,
        body: MlogBody,
        f: impl FnOnce(&mut [u8], Option<&mut PageZipDes>) -> Result<T, DbErr>,
    ) -> Result<T, DbErr> {
        let r = f(self.bytes, self.zip.as_deref_mut())?;
        self.record(ty, body);
        Ok(r)
    }

    fn record_number(&mut self, ty: MlogType, off: usize, v: u32) {
        self.st.modified = true;
        let id = self.id;
        self.log.push_with(|out| encode_number(out, ty, id, off, v));
    }

    /// Logs the undo record that is on the page already, without its first and
    /// its last two bytes, which are `body`.
    pub(crate) fn log_undo_rec(&mut self, body: Range<usize>) {
        self.st.modified = true;
        let (id, body) = (self.id, &self.bytes[body]);
        self.log.push_with(|out| encode_undo_insert(out, id, body));
    }

    fn record(&mut self, ty: MlogType, body: MlogBody) {
        self.st.modified = true;
        self.log.push(&MlogRecord::new(
            ty,
            self.id.space_id,
            self.id.page_no,
            body,
        ));
    }

    /// The page id.
    pub fn page_id(&self) -> PageId {
        self.id
    }

    /// The current log mode of the mtr.
    pub fn log_mode(&self) -> MtrLogMode {
        self.log.mode()
    }

    /// The page bytes.
    pub fn bytes(&self) -> &[u8] {
        self.bytes
    }

    /// A read view of the page.
    pub fn view(&self) -> Page<&[u8]> {
        Page::new_checked(&*self.bytes).expect("frames are page sized")
    }

    /// A compound change described by `rec` (record insert/delete, page
    /// create, undo records, ...): `f` performs the physical change and
    /// `rec` is appended. `rec` must name this page (its space and page
    /// number are checked).
    pub fn logged<R>(
        &mut self,
        rec: MlogRecord,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> R {
        assert_eq!(
            (rec.space, rec.page_no),
            (self.id.space_id, self.id.page_no),
            "record for another page"
        );
        let r = f(self.bytes);
        self.st.modified = true;
        self.log.push(&rec);
        r
    }

    /// A compound change whose record depends on the result: `f` changes
    /// the page and returns its value and the record describing the
    /// change (for example `page_cur_insert_rec` and the insert record
    /// built from the inserted record), or `None` when it changed nothing.
    pub fn logged_with<R>(
        &mut self,
        f: impl FnOnce(&mut [u8]) -> Result<(R, Option<MlogRecord>), DbErr>,
    ) -> Result<R, DbErr> {
        let (r, rec) = f(self.bytes)?;
        self.st.modified = true;
        if let Some(rec) = rec {
            self.log_only(rec);
        }
        Ok(r)
    }

    /// A compound page operation that writes its own records: `f`
    /// changes the page and puts the records describing the change into
    /// the [`PageRedo`](crate::page::page0types::PageRedo) it is given
    /// (they are appended for this page, also when `f` fails half-way).
    pub fn redo<R>(
        &mut self,
        f: impl FnOnce(&mut [u8], &mut dyn crate::page::page0types::PageRedo) -> R,
    ) -> R {
        let mut recs = LogOfPage { log: &mut *self.log, id: self.id };
        let r = f(self.bytes, &mut recs);
        self.st.modified = true;
        r
    }

    /// Raw, *unlogged* access for the cases 2.5 allows (redo apply,
    /// tests). Marks the page modified and exempts it from the redo
    /// self-check.
    pub fn raw_mut(&mut self) -> &mut [u8] {
        self.st.modified = true;
        self.st.raw = true;
        self.bytes
    }

    /// [`MtrPage::raw_mut`] for the whole borrow: unlogged write access
    /// that exempts the page from the redo self-check.
    pub fn into_raw(self) -> &'m mut [u8] {
        self.st.modified = true;
        self.st.raw = true;
        self.bytes
    }

    /// Append `rec` for this page without changing it (the change was
    /// made already, e.g. by a 1.0.6 function that writes then logs).
    pub fn log_only(&mut self, rec: MlogRecord) {
        assert_eq!(
            (rec.space, rec.page_no),
            (self.id.space_id, self.id.page_no),
            "record for another page"
        );
        self.st.modified = true;
        self.log.push(&rec);
    }

    /// Append a body-less record of `ty` for this page
    /// (`mlog_write_initial_log_record`), e.g. `MLOG_INIT_FILE_PAGE`.
    pub fn log_initial(&mut self, ty: MlogType) {
        self.record(ty, MlogBody::Empty);
    }
}

impl crate::page::page0types::PageLog for MtrPage<'_> {
    fn compound_with<R>(
        &mut self,
        f: impl FnOnce(
            &mut [u8],
        ) -> Result<(R, Option<(MlogType, MlogBody)>), DbErr>,
    ) -> Result<R, DbErr> {
        let (r, rec) = f(self.bytes)?;
        self.st.modified = true;
        if let Some((ty, body)) = rec {
            self.record(ty, body);
        }
        Ok(r)
    }
}

impl AsRef<[u8]> for MtrPage<'_> {
    fn as_ref(&self) -> &[u8] {
        self.bytes
    }
}

impl PageWrite for MtrPage<'_> {
    /// `mlog_write_ulint(.., MLOG_1BYTE)`.
    fn write_u8(&mut self, off: usize, v: u8) {
        self.check(off, 1);
        self.bytes[off] = v;
        self.record_number(MlogType::MLog1Byte, off, v.into());
    }

    /// `mlog_write_ulint(.., MLOG_2BYTES)`.
    fn write_u16(&mut self, off: usize, v: u16) {
        self.check(off, 2);
        self.bytes[off..off + 2].copy_from_slice(&v.to_be_bytes());
        self.record_number(MlogType::MLog2Bytes, off, v.into());
    }

    /// `mlog_write_ulint(.., MLOG_4BYTES)`.
    fn write_u32(&mut self, off: usize, v: u32) {
        self.check(off, 4);
        self.bytes[off..off + 4].copy_from_slice(&v.to_be_bytes());
        self.record_number(MlogType::MLog4Bytes, off, v);
    }

    /// `mlog_write_dulint` (`MLOG_8BYTES`).
    fn write_u64(&mut self, off: usize, v: u64) {
        self.check(off, 8);
        self.bytes[off..off + 8].copy_from_slice(&v.to_be_bytes());
        self.st.modified = true;
        let id = self.id;
        self.log.push_with(|out| encode_eight_bytes(out, id, off, v));
    }

    /// `mlog_write_string` (`MLOG_WRITE_STRING`).
    fn write_bytes(&mut self, off: usize, b: &[u8]) {
        self.check(off, b.len());
        self.bytes[off..off + b.len()].copy_from_slice(b);
        self.record(
            MlogType::MLogWriteString,
            MlogBody::WriteString { offset: off as u16, data: b.to_vec() },
        );
    }

    /// The two records of `flst_write_addr`, in one step.
    fn write_addr(&mut self, off: usize, page_no: u32, byte_off: u16) {
        self.check(off, 6);
        let to = &mut self.bytes[off..off + 6];
        to[..4].copy_from_slice(&page_no.to_be_bytes());
        to[4..].copy_from_slice(&byte_off.to_be_bytes());
        self.st.modified = true;
        let id = self.id;
        let encode =
            |out: &mut _| encode_addr(out, id, off, page_no, byte_off);
        self.log.push_several(2, encode);
    }
}
