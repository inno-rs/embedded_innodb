//! The `BufferPool` interface (design 2.1, 2.2): modes, the trait,
//! configuration and statistics shared by every implementation.

use std::{
    future::{Future, ready},
    ops::RangeInclusive,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use super::{
    backend::{FreeFrames, KeptPage, NewPage, PoolDeps},
    core::ReadHook,
    dispatch::BufPool,
    guard::{PageGuard, PageReadGuard, PageWriteGuard},
    scan::ScanPages,
    vm_ops::VmOpsKind,
    vm_space::VmSpaceConfig,
};
use crate::{
    fil::fil0fil::Fil,
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId},
    mtr::mtr0stop::Stop,
};

/// Page latch mode (`RW_S_LATCH` / `RW_X_LATCH`). There is intentionally
/// no `NO_LATCH` (D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LatchMode {
    /// Shared latch (`RW_S_LATCH`).
    Shared,
    /// Exclusive latch (`RW_X_LATCH`).
    Exclusive,
}

impl LatchMode {
    /// True for [`LatchMode::Exclusive`].
    pub fn is_x(self) -> bool {
        matches!(self, LatchMode::Exclusive)
    }
}

/// What `get` does on a miss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GetMode {
    /// `BUF_GET`: read the page on a miss.
    Always,
    /// The same for a scan of a secondary index that looks up the row of an
    /// entry in a table that is larger than the pool
    /// ([`BufferPool::is_large`]). Its use of a leaf doesn't make that young.
    ForRows,
    /// `BUF_GET_IF_IN_POOL`: `Ok(None)` on a miss; waits if the page is
    /// being read in.
    IfInPool,
}

/// What `shutdown` does with dirty pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownFlush {
    /// `IB_SHUTDOWN_NORMAL`: write every dirty page first.
    Normal,
    /// `IB_SHUTDOWN_NO_BUFPOOL_FLUSH`: drop dirty pages.
    NoFlush,
}

/// Why a pool has kept its size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResizeError {
    /// This kind of pool has a fixed size.
    NotSupported,
    /// The pool is being shut down.
    ShuttingDown,
    /// Another resize is running.
    InProgress,
    /// The size is not within [`BufferPool::resize_limits`].
    OutOfRange {
        /// The smallest size.
        min: usize,
        /// The largest size.
        max: usize,
    },
    /// Too many pages stayed in use for `alloc_wait` without any progress.
    Busy {
        /// How many more pages had to go.
        missing: usize,
    },
    /// A changed page could not be written.
    Write(DbErr),
}

/// Result of a flush batch or a series of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlushReport {
    /// Pages written to their home location.
    pub pages_written: usize,
    /// Pages skipped because they were latched, being written, or
    /// re-dirtied during the write.
    pub pages_skipped: usize,
    /// Pages written but modified again during the write (they stay
    /// dirty, D19 rule 3).
    pub pages_redirtied: usize,
    /// Pages written through the doublewrite area.
    pub dblwr_pages: usize,
    /// Doublewrite block writes (each followed by an fsync of space 0).
    pub dblwr_writes: usize,
}

impl FlushReport {
    /// Add `o` to `self`.
    pub fn merge(&mut self, o: FlushReport) {
        self.pages_written += o.pages_written;
        self.pages_skipped += o.pages_skipped;
        self.pages_redirtied += o.pages_redirtied;
        self.dblwr_pages += o.dblwr_pages;
        self.dblwr_writes += o.dblwr_writes;
    }
}

/// A snapshot of pool statistics (design 3.10; the `buffer_pool_*` and
/// `double_write_*` status variables of API.md section 9 map onto these).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BufPoolStats {
    /// Frames in the pool.
    pub pages_total: usize,
    /// Free frames.
    pub pages_free: usize,
    /// Frames holding compressed page images (buddy chunks; 1.0.6 takes
    /// them from the free frames too).
    pub zip_chunks: usize,
    /// Resident pages (on the LRU).
    pub pages_data: usize,
    /// Dirty pages (on the flush list).
    pub pages_dirty: usize,
    /// Logical read requests (`buffer_pool_read_requests`).
    pub read_requests: u64,
    /// Pages read from disk (`buffer_pool_reads`).
    pub reads: u64,
    /// Pages created without a read (`pages_created`).
    pub pages_created: u64,
    /// Pages written (`buffer_pool_pages_flushed`).
    pub pages_written: u64,
    /// Pages evicted.
    pub pages_evicted: u64,
    /// Waits for a free frame (`buffer_pool_wait_free`).
    pub waited_for_free: u64,
    /// Pages written through the doublewrite area
    /// (`double_write_pages_written`).
    pub dblwr_pages_written: u64,
    /// Doublewrite block writes (`double_write_writes`).
    pub dblwr_writes: u64,
    /// Read errors (I/O or checksum).
    pub read_errors: u64,
    /// Pages that read-ahead has begun to read (`n_ra_pages_read`).
    pub read_ahead_pages: u64,
    /// Those of them that were evicted before anybody used them
    /// (`n_ra_pages_evicted`). The pages of a dropped space don't count.
    pub read_ahead_evicted: u64,
    /// Old pages made young on an access (`n_pages_made_young`).
    pub pages_made_young: u64,
    /// Accesses to old pages that left them old because of
    /// `lru_block_access_recency` (`n_pages_not_made_young`).
    pub pages_not_made_young: u64,
}

/// Pool settings that may change while it runs (`ib_cfg_set` after
/// startup), read with relaxed loads.
#[derive(Debug)]
pub struct PoolTuning {
    /// `buf_LRU_old_ratio`, in 1/1024 (`lru_old_blocks_pct`).
    pub(crate) lru_old_ratio: AtomicUsize,
    /// `buf_LRU_old_threshold_ms` (`lru_block_access_recency`).
    pub(crate) lru_old_threshold_ms: AtomicU32,
    /// `srv_max_buf_pool_modified_pct` (`max_dirty_pages_pct`).
    pub(crate) max_dirty_pct: AtomicUsize,
}

impl Default for PoolTuning {
    fn default() -> Self {
        Self {
            lru_old_ratio: AtomicUsize::new(
                super::lru::old_ratio_for_pct(
                    super::lru::DEFAULT_OLD_BLOCKS_PCT,
                )
                .0,
            ),
            lru_old_threshold_ms: AtomicU32::new(0),
            max_dirty_pct: AtomicUsize::new(90),
        }
    }
}

impl PoolTuning {
    /// `buf_LRU_old_ratio`.
    pub fn lru_old_ratio(&self) -> usize {
        self.lru_old_ratio.load(Ordering::Relaxed)
    }

    /// `buf_LRU_old_threshold_ms`.
    pub fn lru_old_threshold_ms(&self) -> u32 {
        self.lru_old_threshold_ms.load(Ordering::Relaxed)
    }

    /// `srv_max_buf_pool_modified_pct`.
    pub fn max_dirty_pct(&self) -> usize {
        self.max_dirty_pct.load(Ordering::Relaxed)
    }
}

/// Which pool implementation `BufPool::new` builds (`buf_pool_impl`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PoolImpl {
    /// The classic hash-table pool.
    Hash,
    /// The vmcache pool; falls back to `Hash` (logged) when the host
    /// cannot run it (VM page > 16 KiB, reservation refused).
    VmCache,
    /// The pool with array translation.
    Array,
    /// `Hash` until the gates of design 7.4 pass for `VmCache`.
    #[default]
    Auto,
    /// A pool from outside this module.
    Custom(PoolBuilder),
}

/// Builds the pool of [`PoolImpl::Custom`].
///
/// ```
/// use innodb::buf::pool::{BufPool, HashPool, PoolBuilder, PoolImpl};
///
/// let mine = PoolImpl::Custom(PoolBuilder {
///     name: "mine",
///     build: |cfg, deps| Ok(BufPool::custom(HashPool::new(cfg, deps)?)),
/// });
/// ```
#[derive(Debug, Clone, Copy)]
pub struct PoolBuilder {
    /// Names the pool; builders with the same name are equal.
    pub name: &'static str,
    /// Makes the pool.
    pub build: fn(BufPoolConfig, PoolDeps) -> Result<BufPool, DbErr>,
}

impl PartialEq for PoolBuilder {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for PoolBuilder {}

/// Which pages are read before anybody asks for them (`read_ahead`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadAhead {
    /// None.
    Off,
    /// The next 64 pages of the file, once almost all of the 64 before them
    /// were used in order, as in 1.0.6 (`buf_read_ahead_linear`).
    Linear,
    /// Also the next leaves of a scan, which the level above them names
    /// ([`row0rea`](crate::row::row0rea)).
    #[default]
    Tree,
}

impl ReadAhead {
    /// The way called `s`, if any.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "off" => Self::Off,
            "linear" => Self::Linear,
            "tree" => Self::Tree,
            _ => return None,
        })
    }
}

/// Whether a scan that reads from the disk has pages of its own, and gives
/// those back first (`scan_pages`, see [`scan`](super::scan)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScanMode {
    /// It has none.
    Off,
    /// It has, and evicts what it gives back.
    #[default]
    Own,
    /// The same, but a page that is used more often than others stays.
    Counted,
}

impl ScanMode {
    /// The mode called `s`, if any.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "off" => Self::Off,
            "own" => Self::Own,
            "counted" => Self::Counted,
            _ => return None,
        })
    }
}

/// Which pages the pool evicts (`BufPoolConfig::eviction`). Pools of
/// [`PoolImpl::Custom`] decide for themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Eviction {
    /// `Clock` for the vmcache pool, `Lru` for the others.
    #[default]
    Auto,
    /// [`MidpointLru`](super::evict::MidpointLru).
    Lru,
    /// [`Clock`](super::evict::Clock).
    Clock,
}

/// The result of [`BufferPool::read_ahead`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadsStarted {
    /// How many of the pages it has gone through, from the first one.
    pub until: usize,
    /// How many reads it has started.
    pub started: usize,
}

/// `VmPool` configuration (design 5.2, 5.6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmConfig {
    /// Arena size and total address-space reserve.
    pub space: VmSpaceConfig,
    /// How memory is released to the OS.
    pub ops: VmOpsKind,
}

/// Pool configuration.
#[derive(Debug, Clone)]
pub struct BufPoolConfig {
    /// Number of 16 KiB frames.
    pub n_frames: usize,
    /// The most frames that [`BufferPool::resize`] can give the pool
    /// (default and at least `n_frames`). Pools with a fixed size ignore it.
    pub max_frames: usize,
    /// The fewest frames that [`BufferPool::resize`] can leave the pool
    /// (default and at least 64, at most `n_frames`).
    pub min_frames: usize,
    /// Verify and write the 1.0.6 page checksums (`checksums`).
    pub use_checksums: bool,
    /// `IB_RECOVERY_IGNORE_CORRUPT`: index and BLOB pages that fail the
    /// checks can be read, as far as possible. Exclusive latches on them
    /// fail with `DbErr::Corruption`, so nothing makes them look sound.
    pub read_damaged: bool,
    /// How long `ensure_free` (and so a miss) waits for a frame before
    /// failing with `DbErr::OutOfMemory` (design 3.9).
    pub alloc_wait: Duration,
    /// Page-hash shards (rounded up to a power of two). 0 = 4 x CPUs.
    pub hash_shards: usize,
    /// Parking-lot buckets (rounded up to a power of two). 0 = 4 x CPUs.
    pub lot_buckets: usize,
    /// Maximum pages per flush batch (at most one doublewrite block, 64).
    pub flush_batch: usize,
    /// Free-frame low watermark kept by the background flusher. `None`: a
    /// hundredth of the current size, but at least 2 frames.
    pub free_low_watermark: Option<usize>,
    /// Background flusher period.
    pub flush_interval: Duration,
    /// The flusher writes from the flush list while dirty pages exceed
    /// this percentage of the pool (`max_dirty_pages_pct`).
    pub max_dirty_pct: usize,
    /// `lru_old_blocks_pct`: the share of the LRU list kept for pages
    /// read from disk and not accessed since (5..=95, default 37).
    pub lru_old_blocks_pct: usize,
    /// `lru_block_access_recency` in milliseconds: an old page is made
    /// young only when accessed this long after its first access (0: by
    /// the freed-page clock rule).
    pub lru_old_threshold_ms: u32,
    /// Implementation chosen by `BufPool::new`.
    pub pool_impl: PoolImpl,
    /// Its replacement policy.
    pub eviction: Eviction,
    /// `VmPool` settings.
    pub vm: VmConfig,
    /// How pages are read ahead.
    pub read_ahead: ReadAhead,
    /// Whether scans have pages of their own. Only with [`ReadAhead::Tree`].
    pub scan_pages: ScanMode,
}

impl Default for BufPoolConfig {
    fn default() -> Self {
        Self::with_frames(512)
    }
}

impl BufPoolConfig {
    /// Defaults for a pool of `n_frames` frames.
    pub fn with_frames(n_frames: usize) -> Self {
        Self {
            n_frames,
            max_frames: n_frames,
            min_frames: super::resize::MIN_PAGES,
            use_checksums: true,
            read_damaged: false,
            // A Shuttle test must not depend on the clock. There, whoever waits
            // for ever reaches the limit of the steps.
            alloc_wait: Duration::from_secs(match cfg!(innodb_shuttle) {
                true => 24 * 60 * 60,
                false => 10,
            }),
            hash_shards: 0,
            lot_buckets: 0,
            flush_batch: 64,
            free_low_watermark: None,
            flush_interval: Duration::from_secs(1),
            max_dirty_pct: 90,
            lru_old_blocks_pct: super::lru::DEFAULT_OLD_BLOCKS_PCT,
            lru_old_threshold_ms: 0,
            pool_impl: PoolImpl::Auto,
            eviction: Eviction::Auto,
            vm: VmConfig::default(),
            read_ahead: ReadAhead::default(),
            scan_pages: ScanMode::default(),
        }
    }

    /// How many frames the background flusher keeps free in a pool of `size`.
    pub(crate) fn low_watermark(&self, size: usize) -> usize {
        let default = (size / 100).max(2).min(size / 4);
        self.free_low_watermark.unwrap_or(default)
    }
}

/// The buffer pool interface (design 2.1): all that the engine asks of a
/// pool. Methods return `impl Future + Send`, so the trait is not object
/// safe; the engine uses the `BufPool` enum, which implements it.
pub trait BufferPool: Send + Sync + 'static {
    // ---- page access (2.2) ----

    /// Fix and latch page `id`, reading it on a miss (`GetMode::Always`).
    /// `Ok(None)` only for `GetMode::IfInPool` misses. The guard borrows
    /// the pool.
    fn get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'p>>, DbErr>> + Send + 'p;

    /// Like [`BufferPool::get`], returning a `'static` guard that keeps
    /// the pool alive (one `Arc` count per access; not for hot paths).
    fn get_owned(
        &self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'static>>, DbErr>> + Send + '_;

    /// `buf_page_create`: X-latch page `id` without reading it and
    /// initialize the frame (zeroed; FIL `PREV`/`NEXT` = `FIL_NULL`, type
    /// `ALLOCATED`, flush LSN 0).
    fn create<'p>(
        &'p self,
        id: PageId,
    ) -> impl Future<Output = Result<PageWriteGuard<'p>, DbErr>> + Send + 'p;

    /// [`create`](Self::create) in two steps, for a plain function: this one
    /// may stop, and has changed nothing then. [`NewPage::create`] is the
    /// other. The tablespace is in use by the caller. It takes the frames that
    /// it needs out of `frames` as long as there are any.
    fn try_new<'p>(
        &'p self,
        id: PageId,
        frames: &mut FreeFrames<'_>,
    ) -> Result<NewPage<'p>, Stop>;

    /// Waits until `n` frames are free, and reserves them all together, for the
    /// next try after [`Stop::Frames`]. Whoever comes first gets them first.
    /// Those who only read a page don't wait in this queue. The caller has no
    /// latches. If it has pinned pages, it asks without `may_wait`, as in
    /// [`keep`](Self::keep). A pool that never has `n` frames says so at once.
    fn reserve<'p>(
        &'p self,
        n: usize,
        may_wait: bool,
    ) -> impl Future<Output = Result<FreeFrames<'p>, DbErr>> + Send + 'p;

    /// Waits until nobody has page `id` latched, for the next try after
    /// [`Stop::NewPage`]. The page isn't read if it leaves the pool.
    fn wait_for_new(
        &self,
        id: PageId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            self.get(id, LatchMode::Exclusive, GetMode::IfInPool).await?;
            Ok(())
        }
    }

    /// Reads page `id` unless it is in the pool, and waits until `latch` can be
    /// had. The page isn't latched afterwards, but it stays in the pool as long
    /// as the result exists. For the next try of a function that has returned a
    /// [`Stop`]. The page doesn't count as used, because that try uses it. The
    /// default can't pin it.
    ///
    /// Without `may_wait`, this is `OutOfMemory` at once if the page needs a
    /// frame and all others are in use. Whoever keeps pages asks like that, and
    /// gives them up before it waits. The default waits in any case.
    fn keep<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
        may_wait: bool,
    ) -> impl Future<Output = Result<KeptPage<'p>, DbErr>> + Send + 'p {
        async move {
            let _ = may_wait;
            self.get(id, latch, GetMode::Always).await?;
            Ok(KeptPage::not_pinned())
        }
    }

    /// `buf_page_try_get`: latch a resident page with a CAS. Never waits,
    /// never reads, but says why it would have to. The page counts as used, as
    /// with [`get`](Self::get).
    fn try_get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
    ) -> Result<PageGuard<'p>, Stop>;

    /// [`try_get`](Self::try_get) in shared mode, but it leaves no trace: the
    /// page doesn't count as used until [`used`](Self::used). For those who
    /// don't know yet whether they can finish without waiting.
    ///
    /// `has_waited`: the caller has just waited for the shared latch of this
    /// page, and has given it back. So it had its turn, and may pass a writer
    /// that waits for the page.
    fn try_read<'p>(
        &'p self,
        id: PageId,
        has_waited: bool,
    ) -> Result<PageReadGuard<'p>, Stop>;

    /// Waits until the latch of `id` looks free, without sleeping and until `end`
    /// at most. `false`: somebody still has it. With Shuttle it looks once,
    /// because a thread that spins keeps the others from running. `has_waited`: as
    /// with [`try_read`](Self::try_read).
    fn spin_for(
        &self,
        id: PageId,
        latch: LatchMode,
        has_waited: bool,
        end: std::time::Instant,
    ) -> bool;

    /// The page of `g`, from [`try_read`](Self::try_read), has been used: does
    /// what [`get`](Self::get) does besides latching, that is, it counts the
    /// request, and can start the linear read-ahead. `for_rows`: as with
    /// [`GetMode::ForRows`].
    fn used(&self, _g: &PageReadGuard<'_>, _for_rows: bool) {}

    /// `buf_page_peek`: residency hint only.
    fn peek(&self, id: PageId) -> bool;

    /// Read-ahead: start reads of the absent pages among `ids` (inserted
    /// as old), fire and forget.
    fn prefetch(&self, ids: &[PageId]);

    /// How many pages one scan may read ahead with
    /// [`read_ahead`](Self::read_ahead). 0 unless [`ReadAhead::Tree`] is
    /// chosen.
    fn read_ahead_limit(&self) -> usize;

    /// The time by the clock of the pages' first accesses
    /// ([`FrameMeta::access_time`](super::meta::FrameMeta::access_time)).
    fn now_ms(&self) -> u32;

    /// Starts to read those of the pages `ids` that aren't in the pool, in this
    /// order, and counts them as read ahead. It makes room for them, but
    /// everything else goes first: it stops when it can't have a frame at once.
    /// With `scan`, the pages count for that budget, and once it is used up
    /// the scan gives back others for them. The caller must not hold latches.
    fn read_ahead<'p>(
        &'p self,
        ids: Vec<PageId>,
        scan: Option<&'p ScanPages>,
    ) -> impl Future<Output = ReadsStarted> + Send + 'p;

    /// Whether scans can have budgets (`scan_pages`).
    fn has_budgets(&self) -> bool {
        false
    }

    /// Whether an index with `n_leaves` leaves doesn't fit in the pool, and
    /// `scan_pages` protects the others from its scans.
    fn is_large(&self, _n_leaves: usize) -> bool {
        false
    }

    /// A budget for a scan that reads an index with `n_leaves` leaves from the
    /// disk, if it needs one and can have it now.
    fn begin_scan(&self, _n_leaves: usize) -> Option<ScanPages> {
        None
    }

    /// Installs (or with `None` removes) the hook run on every page read
    /// from disk.
    fn set_read_hook(&self, hook: Option<Arc<dyn ReadHook>>);

    // ---- mtr hooks (3.4) ----

    /// Record the modifications made under the X latches of `pages` by an mtr
    /// covering LSNs `start..end` (`buf_flush_note_modification`): sets
    /// `newest_modification = end` and the frame's `FIL_PAGE_LSN`; a clean
    /// page also gets `oldest_modification = start` and joins the flush
    /// list. That list is locked once for all of them.
    fn note_modifications(
        &self,
        pages: &mut dyn Iterator<Item = &mut PageWriteGuard<'_>>,
        start: Lsn,
        end: Lsn,
    );

    /// [`Self::note_modifications`] of one page.
    fn note_modification(
        &self,
        g: &mut PageWriteGuard<'_>,
        start: Lsn,
        end: Lsn,
    ) {
        self.note_modifications(&mut std::iter::once(g), start, end);
    }

    /// `buf_block_modify_clock_inc`.
    fn modify_clock_inc(&self, g: &PageWriteGuard<'_>);

    // ---- flushing / checkpoint (3.4-3.6) ----

    /// Smallest `oldest_modification` over the dirty pages, if any.
    fn oldest_modification(&self) -> Option<Lsn>;

    /// Write dirty pages with `oldest_modification < lsn`, at most
    /// `max_pages` of them.
    fn flush_list_up_to(
        &self,
        lsn: Lsn,
        max_pages: usize,
    ) -> impl Future<Output = Result<FlushReport, DbErr>> + Send + '_;

    /// Writes the oldest pages for the log.
    ///
    /// With `sync` one flush-list pass: once the batch in the background has
    /// ended, every page with `oldest_modification < lsn` that is not
    /// X-latched is written. If nothing could be written while such pages
    /// remain (latched, or being written by another batch), sleeps briefly,
    /// so that a caller retrying in a loop lets the other side progress.
    /// Only one such pass runs at a time, except for those with [`Lsn::MAX`].
    /// `false` says that the caller has only waited for the pass of another
    /// one, and that such pages remain. If that pass has failed, the caller
    /// gets its error.
    ///
    /// Without `sync` nothing waits. If there are such pages, a batch of the
    /// oldest ones, also younger than `lsn`, is written in the background,
    /// at most one at a time. If that fails, the pages stay dirty. Such a
    /// call fails only if no page can be written any more.
    fn preflush(
        &self,
        lsn: Lsn,
        sync: bool,
    ) -> impl Future<Output = Result<bool, DbErr>> + Send + '_;

    /// Evict (flushing if needed) until at least `n` frames are free.
    /// Returns the number of free frames.
    fn ensure_free(
        &self,
        n: usize,
    ) -> impl Future<Output = Result<usize, DbErr>> + Send + '_;

    /// Write every dirty page.
    fn flush_all(&self)
    -> impl Future<Output = Result<(), DbErr>> + Send + '_;

    // ---- tablespaces (3.8) ----

    /// The data files the pool reads and writes.
    fn fil(&self) -> &Arc<Fil>;

    /// A tablespace was added (`VmPool` reserves address space).
    fn space_added(
        &self,
        space: SpaceId,
        size_pages: u32,
    ) -> Result<(), DbErr>;

    /// A tablespace grows. The file may do so only if this succeeds.
    fn space_extended(
        &self,
        space: SpaceId,
        new_size_pages: u32,
    ) -> Result<(), DbErr>;

    /// `buf_LRU_invalidate_tablespace`: discard every page of `space`
    /// without writing it.
    fn drop_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_;

    /// `fil_space_get_zip_size`: the compressed page size of `space` in
    /// bytes (0: not compressed), `None` if the pool's files do not have
    /// the space. Pages of a compressed space carry a compressed image
    /// (`PageGuard::zip`).
    fn space_zip_size(&self, space: SpaceId) -> Option<usize>;

    // ---- settings that may change while the pool runs ----

    /// `lru_old_blocks_pct` (`buf_LRU_old_ratio_update` with adjust);
    /// returns the percentage in force, which `ib_cfg_get` then reports. A
    /// pool without such a setting returns `old_pct`.
    fn set_lru_old_blocks_pct(&self, old_pct: usize) -> usize;

    /// `lru_block_access_recency` (`buf_LRU_old_threshold_ms`) in
    /// milliseconds.
    fn set_lru_block_access_recency(&self, ms: u32);

    /// `max_dirty_pages_pct` (`srv_max_buf_pool_modified_pct`): the
    /// background flusher writes pages while more than `pct` percent of the
    /// pool are dirty.
    fn set_max_dirty_pages_pct(&self, pct: usize);

    // ---- size ----

    /// The sizes, in pages, that [`resize`](Self::resize) accepts.
    fn resize_limits(&self) -> Result<RangeInclusive<usize>, ResizeError> {
        Err(ResizeError::NotSupported)
    }

    /// Makes the pool exactly `n_pages` large.
    ///
    /// 1. All or nothing. After `Ok(())`, `stats().pages_total` is
    ///    `n_pages`, and the memory of the frames that a shrink has removed
    ///    was returned to the system. After any error, and if the future is
    ///    dropped, the pool has its old size.
    /// 2. [`ResizeError::NotSupported`] belongs to the kind of pool. Both
    ///    methods return it at once, for every size, also the current one,
    ///    and before any other check. If `resize_limits` returns a range,
    ///    `resize` never returns it.
    /// 3. The other checks come in the order of [`ResizeError`], before
    ///    anything changes. The current size is `Ok(())` at once.
    /// 4. Nobody else notices more than a smaller pool: guards stay valid,
    ///    no page moves, no committed change is lost, and `get` waits for a
    ///    free frame at most as it does when the pool is full.
    ///    `pages_total` changes once, at the end.
    /// 5. The caller holds no page while it waits for a shrink. Otherwise it
    ///    can get [`ResizeError::Busy`].
    fn resize(
        &self,
        _n_pages: usize,
    ) -> impl Future<Output = Result<(), ResizeError>> + Send + '_ {
        ready(Err(ResizeError::NotSupported))
    }

    // ---- lifecycle / stats ----

    /// A statistics snapshot.
    fn stats(&self) -> BufPoolStats;

    /// Wait until no background read is in flight.
    fn wait_io_idle(&self) -> impl Future<Output = ()> + Send + '_;

    /// Debug: asserts that nothing is latched, parked, fixed, being read
    /// or written, and that the pool's structures agree (design 7.1
    /// "quiescence").
    fn debug_check_quiescent(&self);

    /// Stop background work and, for [`ShutdownFlush::Normal`], write every
    /// dirty page.
    fn shutdown(
        &self,
        mode: ShutdownFlush,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_;
}
