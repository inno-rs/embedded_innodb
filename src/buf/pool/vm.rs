//! `VmPool`: the vmcache buffer pool (design section 5; [VMC] = Leis et
//! al., *Virtual-Memory Assisted Buffer Management*, SIGMOD'23).
//!
//! ```text
//! address space: arenas of [frames | PageWords | desc indices]  (vm_space)
//!                per-space doubling segments; page -> addresses is arithmetic
//! descriptors:   PoolCore in External layout: FrameMeta[N] + bound (word, frame)
//!                N = capacity = the memory limit (resident pages)
//! free:          Mutex<Vec<DescId>>                               (L2)
//! clock:         a hand over the descriptor table, UNLOCKED -> MARKED
//! release:       VmOps (madvise / mmap remap / ...)               (vm_ops)
//! ```
//!
//! **Hit path.** Directory and segment loads, then the latch CAS on the
//! page's own word; the descriptor index is read after the latch is held.
//! No hash table and no list mutex.
//!
//! **Miss path** (3.3). Pop a free descriptor (evicting if none), claim the
//! word `EVICTED -> X`, bind the descriptor, and read in a detached task
//! that owns X (`Fil::read_raw` straight into the frame). A cancelled
//! requester leaves the read running; a failed or dropped read releases
//! the frame memory only after the I/O has finished (the raw I/O future
//! blocks in `Drop`) and evicts the word (v+1), so the page never becomes
//! resident with undefined bytes.
//!
//! **Eviction** (5.5). The clock hand marks `UNLOCKED` pages and collects
//! `MARKED` ones; dirty candidates go through the shared write path (try S,
//! staging copy, D19); then each candidate is *tried* X (never waited for),
//! and the whole batch's memory is released in one `VmOps::release` call
//! (adjacent pages coalesced) before the words become `EVICTED` (v+1).
//!
//! Lock order: L0 page latches, L2 free list, L4 flush list, L5 parking
//! lot buckets (design 4.3); the address-space mutex is only taken on
//! segment growth and drop, holding nothing else.
//!
//! Soundness rules U1-U7 (design 6.1) are cited by every `unsafe` block.

use std::{
    ptr::NonNull,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};
use tracing::{error, warn};

use super::{
    api::{
        BufPoolConfig, BufPoolStats, BufferPool, FlushReport, GetMode,
        LatchMode, ShutdownFlush,
    },
    buddy::BuddyBlock,
    core::{Counters, PoolCore},
    dblwr::DoubleWrite,
    flush::{FlushCtx, FlushList},
    guard::{
        CoreOwner, PageGuard, PageReadGuard, PageWriteGuard, PoolRef, RawGuard,
    },
    hash::PoolDeps,
    meta::{DescId, F_BEING_WRITTEN, F_OLD, F_READ_IN, encode_page_id},
    runtime::PoolRuntime,
    sync::{LockLevel, OrderToken, holds_no_pool_lock},
    vm_ops::{VmError, VmOps, coalesce},
    vm_space::{AddressSpace, PageAddr, VmSpaceStats},
    word::{LockState, PageWord, TryLock},
};
use crate::{
    buf::buf0checksum::buf_page_check,
    fil::fil0types::{
        FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_FILE_FLUSH_LSN,
        FIL_PAGE_LSN, FIL_PAGE_NEXT, FIL_PAGE_OFFSET, FIL_PAGE_PREV,
        FIL_PAGE_TYPE,
    },
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId, UNIV_PAGE_SIZE},
    mach::mach0data::mach_read_from_4,
    os::os0io::RawBuf,
};

/// `FIL_NULL`.
const FIL_NULL: u32 = 0xFFFF_FFFF;
/// `FIL_PAGE_TYPE_ALLOCATED`.
const FIL_PAGE_TYPE_ALLOCATED: u16 = 0;

/// `VmPool`-specific statistics (design 3.10, 5.8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmPoolStats {
    /// The `VmOps` implementation.
    pub ops: &'static str,
    /// Address space.
    pub space: VmSpaceStats,
    /// Resident pages (bound descriptors).
    pub resident: usize,
    /// `VmOps::release` system calls.
    pub release_calls: u64,
    /// Pages whose memory was released.
    pub released_pages: u64,
    /// Bytes of per-resident metadata (descriptor table).
    pub overhead_bytes: usize,
}

/// A page latched by the pool-internal paths.
#[derive(Clone, Copy)]
struct Latched<'a> {
    b: DescId,
    word: &'a PageWord,
    frame: NonNull<u8>,
}

// SAFETY: U1-U5: the frame address points into an arena that outlives
// `'a`; it is dereferenced only by the latch holder (whichever thread
// runs its task).
unsafe impl Send for Latched<'_> {}

/// Shared internals; kept alive by the pool, owned guards, read-in tasks
/// and (weakly) the flusher.
pub(crate) struct VmInner {
    // Field order: `core` holds raw pointers into `space`'s arenas and is
    // declared first, so it is dropped first (nothing dereferences them
    // in drop either way).
    core: PoolCore,
    space: AddressSpace,
    ops: Arc<dyn VmOps>,
    free: Mutex<Vec<DescId>>,
    hand: AtomicUsize,
    flush: FlushCtx,
    cfg: BufPoolConfig,
    rt: Arc<dyn PoolRuntime>,
    in_flight: AtomicUsize,
    in_flight_done: Notify,
    shutdown: AtomicBool,
    flusher_wake: Notify,
    flusher_busy: AtomicBool,
    flusher_idle: Notify,
    release_calls: AtomicU64,
    released_pages: AtomicU64,
    /// Pages with `F_OLD` (`LRU_old_len`).
    n_old: AtomicUsize,
    /// Evictions so far (`freed_page_clock`).
    freed_clock: AtomicU64,
}

impl std::fmt::Debug for VmInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmInner")
            .field("space", &self.space)
            .field("frames", &self.core.len())
            .finish_non_exhaustive()
    }
}

impl CoreOwner for VmInner {
    fn core(&self) -> &PoolCore {
        &self.core
    }
}

/// The vmcache buffer pool.
#[derive(Debug)]
pub struct VmPool {
    inner: Arc<VmInner>,
}

impl VmPool {
    /// A pool of `cfg.n_frames` resident pages over the `VmOps` chosen by
    /// `cfg.vm.ops`. Fails (so the caller can fall back to `HashPool`) when
    /// the VM page is larger than 16 KiB or the first arena cannot be
    /// reserved.
    pub fn new(cfg: BufPoolConfig, deps: PoolDeps) -> Result<Self, VmError> {
        let ops = cfg.vm.ops.build()?;
        Self::with_ops(cfg, deps, ops)
    }

    /// Like [`VmPool::new`] with an explicit `VmOps`.
    pub fn with_ops(
        cfg: BufPoolConfig,
        deps: PoolDeps,
        ops: Arc<dyn VmOps>,
    ) -> Result<Self, VmError> {
        if cfg.n_frames < 2 || cfg.n_frames > u32::MAX as usize / 2 {
            return Err(VmError::Config("n_frames out of range"));
        }
        let space = AddressSpace::new(ops.clone(), cfg.vm.space)?;
        let n = cfg.n_frames;
        let inner = Arc::new(VmInner {
            // SAFETY: U7: every word/frame bound to a descriptor lies in
            // `space`'s arenas, which live as long as `core` (same struct,
            // dropped together; arenas are unmapped only after all users).
            core: unsafe { PoolCore::new_external(n, cfg.lot_buckets) },
            space,
            ops,
            // Pop order: descriptor 0 first.
            free: Mutex::new((0..n as DescId).rev().collect()),
            hand: AtomicUsize::new(0),
            flush: FlushCtx {
                list: FlushList::default(),
                fil: deps.fil,
                wal: deps.wal,
                dblwr: deps.doublewrite.map(|[a, b]| DoubleWrite::new(a, b)),
                use_checksums: cfg.use_checksums,
            },
            cfg,
            rt: deps.runtime,
            in_flight: AtomicUsize::new(0),
            in_flight_done: Notify::new(),
            shutdown: AtomicBool::new(false),
            flusher_wake: Notify::new(),
            flusher_busy: AtomicBool::new(false),
            flusher_idle: Notify::new(),
            release_calls: AtomicU64::new(0),
            released_pages: AtomicU64::new(0),
            n_old: AtomicUsize::new(0),
            freed_clock: AtomicU64::new(0),
        });
        inner.core.tuning.lru_old_ratio.store(
            super::lru::old_ratio_for_pct(inner.cfg.lru_old_blocks_pct).0,
            Ordering::Relaxed,
        );
        inner
            .core
            .tuning
            .lru_old_threshold_ms
            .store(inner.cfg.lru_old_threshold_ms, Ordering::Relaxed);
        if deps.background_flusher {
            let weak = Arc::downgrade(&inner);
            inner.rt.spawn(Box::pin(flusher_loop(weak)));
        }
        Ok(Self { inner })
    }

    /// The shared latch and frame core.
    pub(crate) fn core(&self) -> &PoolCore {
        &self.inner.core
    }

    /// `lru_old_blocks_pct`: the share of resident pages that may be old
    /// (read and not made young); returns the percentage the clamped
    /// ratio stands for.
    pub fn set_lru_old_blocks_pct(&self, old_pct: usize) -> usize {
        let (ratio, pct) = super::lru::old_ratio_for_pct(old_pct);
        self.inner.core.tuning.lru_old_ratio.store(ratio, Ordering::Relaxed);
        pct
    }

    /// `lru_block_access_recency` in milliseconds.
    pub fn set_lru_block_access_recency(&self, ms: u32) {
        self.inner
            .core
            .tuning
            .lru_old_threshold_ms
            .store(ms, Ordering::Relaxed);
    }

    /// Number of old pages (tests).
    pub fn n_old(&self) -> usize {
        self.inner.n_old.load(Ordering::Relaxed)
    }

    /// The data files the pool reads and writes.
    pub fn fil(&self) -> &Arc<crate::fil::fil0fil::Fil> {
        &self.inner.flush.fil
    }

    /// The doublewrite area in use, if any.
    pub fn doublewrite(&self) -> Option<&DoubleWrite> {
        self.inner.flush.dblwr.as_ref()
    }

    /// `VmPool`-specific statistics.
    pub fn vm_stats(&self) -> VmPoolStats {
        let i = &self.inner;
        VmPoolStats {
            ops: i.ops.name(),
            space: i.space.stats(),
            resident: i.core.len() - i.free_len(),
            release_calls: i.release_calls.load(Ordering::Relaxed),
            released_pages: i.released_pages.load(Ordering::Relaxed),
            overhead_bytes: i.core.len()
                * (std::mem::size_of::<super::meta::FrameMeta>() + 16),
        }
    }

    /// Debug: assert that nothing is latched, parked, being read or
    /// written, and that the descriptor table matches the address space
    /// (design 7.1 "quiescence").
    pub fn debug_check_quiescent(&self) {
        self.inner.check_quiescent();
    }

    /// Wait until no detached read-in is in flight.
    pub async fn wait_io_idle(&self) {
        self.inner.wait_in_flight().await;
    }

    /// Wake the background flusher now.
    pub fn wake_flusher(&self) {
        self.inner.flusher_wake.notify_one();
    }

    /// One flush-list pass for the log's preflush (as `HashPool::preflush`).
    pub(crate) async fn preflush(&self, lsn: Lsn) -> Result<(), DbErr> {
        let r = self.inner.flush_list_up_to(lsn, usize::MAX).await?;
        if r.pages_written == 0
            && self.inner.flush.list.oldest().is_some_and(|o| o < lsn)
        {
            self.inner.rt.sleep(Duration::from_millis(1)).await;
        }
        Ok(())
    }

    /// Frame address of a page whose segment exists (tests, benchmarks).
    pub fn frame_addr(&self, id: PageId) -> Option<NonNull<u8>> {
        self.inner.space.locate(id).map(|a| a.frame)
    }

    /// The lock state of page `id`'s word, if its segment exists (tests).
    pub fn word_state(&self, id: PageId) -> Option<LockState> {
        self.inner.space.locate(id).map(|a| a.word.load().state())
    }

    /// Pages of `space` covered by its segments.
    pub fn covered_pages(&self, space: SpaceId) -> u64 {
        self.inner.space.covered_pages(space)
    }
}

impl Drop for VmPool {
    fn drop(&mut self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.flusher_wake.notify_one();
    }
}

impl VmInner {
    fn free_list(
        &self,
    ) -> (OrderToken, parking_lot::MutexGuard<'_, Vec<DescId>>) {
        let t = OrderToken::new(LockLevel::Lists);
        (t, self.free.lock())
    }

    fn free_len(&self) -> usize {
        self.free_list().1.len()
    }

    fn push_free(&self, b: DescId) {
        self.free_list().1.push(b);
        self.core.notify_free_waiters();
    }

    fn in_flight_dec(&self) {
        if self.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.in_flight_done.notify_waiters();
        }
    }

    /// Addresses of `id`, growing the space's segments on demand (a miss
    /// or create on a page beyond the reserved range). The space must
    /// exist in `fil`.
    fn locate_or_grow(&self, id: PageId) -> Result<PageAddr<'_>, DbErr> {
        if let Some(a) = self.space.locate(id) {
            return Ok(a);
        }
        if self.flush.fil.space_get_by_id(id.space_id).is_none() {
            // Counted like the failed read HashPool performs here.
            Counters::inc(&self.core.counters.read_errors);
            return Err(DbErr::TablespaceDeleted);
        }
        self.space.ensure(id.space_id, u64::from(id.page_no) + 1)?;
        Ok(self.space.locate(id).expect("segment just ensured"))
    }

    /// After a latch on `at.word` is held: the descriptor and whether it
    /// still holds `id` (a recycled segment of a dropped space can map the
    /// same word to another page; callers guarantee that does not happen
    /// while the space is in use, so this is defensive).
    fn check_latched(&self, at: &PageAddr<'_>, id: PageId) -> Option<DescId> {
        let b = at.desc.load(Ordering::Acquire);
        ((b as usize) < self.core.len()
            && self.core.meta(b).page_id() == Some(id))
        .then_some(b)
    }

    /// Debug check against recursive latching (D18). The descriptor index
    /// is read without the latch: it is either the page's current or last
    /// descriptor, and a descriptor this task holds is bound to the held
    /// page, so the check has no false positives.
    fn debug_not_held(&self, at: &PageAddr<'_>) {
        if cfg!(debug_assertions) && !at.word.load().is_evicted() {
            let b = at.desc.load(Ordering::Acquire);
            if (b as usize) < self.core.len() {
                self.core.debug_assert_not_held(b);
            }
        }
    }

    /// Latch path shared by `get` and `get_owned`.
    async fn acquire(
        self: &Arc<Self>,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> Result<Option<Latched<'_>>, DbErr> {
        debug_assert!(holds_no_pool_lock(), "L-IO: pool lock held at get");
        Counters::inc(&self.core.counters.read_requests);
        loop {
            let at = match self.space.locate(id) {
                Some(a) => a,
                None if mode == GetMode::IfInPool => return Ok(None),
                None => self.locate_or_grow(id)?,
            };
            self.debug_not_held(&at);
            match self.core.lot.latch(at.word, latch).await {
                Ok(()) => match self.check_latched(&at, id) {
                    Some(b) => {
                        if self.touch(b) == 0 {
                            self.read_ahead(id, b);
                        }
                        return Ok(Some(Latched {
                            b,
                            word: at.word,
                            frame: at.frame,
                        }));
                    }
                    None => {
                        self.core.release_word(at.word, latch);
                        tokio::task::yield_now().await;
                        continue;
                    }
                },
                Err(_) if mode == GetMode::IfInPool => return Ok(None),
                Err(_) => {
                    if let Some(l) = self.miss(id, at, latch).await? {
                        if self.touch(l.b) == 0 {
                            self.read_ahead(id, l.b);
                        }
                        return Ok(Some(l));
                    }
                }
            }
        }
    }

    /// The compressed page size of `id`'s space (0: uncompressed or
    /// unknown).
    fn zip_size_of(&self, id: PageId) -> usize {
        self.flush.fil.space_zip_size(id.space_id).unwrap_or(0)
    }

    /// A buddy block for a compressed image of `zip_size` bytes (none for
    /// 0), taking a free descriptor out of circulation as a new chunk if
    /// needed (the chunk counts against the memory limit like a page).
    async fn zip_block(
        self: &Arc<Self>,
        zip_size: usize,
    ) -> Result<Option<BuddyBlock>, DbErr> {
        if zip_size == 0 {
            return Ok(None);
        }
        if let Some(b) = self.core.buddy_try_alloc(zip_size) {
            return Ok(Some(b));
        }
        let chunk = self.alloc_desc().await?;
        Ok(Some(self.core.buddy_add_chunk_alloc(chunk, zip_size)))
    }

    /// Free a buddy block; a chunk that became empty is a free descriptor
    /// again.
    fn free_zip_block(&self, block: Option<BuddyBlock>) {
        if let Some(chunk) = block.and_then(|b| self.core.buddy_free(b)) {
            self.push_free(chunk);
        }
    }

    /// Pop a free descriptor, evicting (and flushing) if none is free.
    async fn alloc_desc(self: &Arc<Self>) -> Result<DescId, DbErr> {
        loop {
            if let Some(b) = self.free_list().1.pop() {
                return Ok(b);
            }
            self.ensure_free(1).await?;
        }
    }

    /// Claim `at` (`EVICTED -> X`) for `id` with descriptor `b`. Returns
    /// false (and frees `b`) if someone else claimed it first.
    fn claim(
        &self,
        at: &PageAddr<'_>,
        id: PageId,
        b: DescId,
        read_in: bool,
        zip: (usize, Option<BuddyBlock>),
    ) -> bool {
        if !at.word.claim() {
            self.push_free(b);
            self.free_zip_block(zip.1);
            return false;
        }
        // SAFETY: U3: X is held on the page `b` is about to describe.
        let old = unsafe { self.core.zip_install(b, zip.0, zip.1) };
        self.free_zip_block(old);
        let m = self.core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        if read_in {
            m.set_flag(F_READ_IN);
            self.insert_old(m);
        }
        at.desc.store(b, Ordering::Release);
        // SAFETY: X is held on `at.word` (claimed above), whose memory and
        // frame live in the arenas (U7).
        unsafe { self.core.bind(b, at.word, at.frame) };
        // SAFETY: U4: X held, no I/O on the frame yet.
        unsafe { self.ops.prepare_reuse(at.frame, UNIV_PAGE_SIZE) };
        true
    }

    /// Miss (3.3): claim, read in a detached task, then latch. `Ok(None)`:
    /// lost a race; retry.
    async fn miss<'a>(
        self: &'a Arc<Self>,
        id: PageId,
        at: PageAddr<'a>,
        latch: LatchMode,
    ) -> Result<Option<Latched<'a>>, DbErr> {
        let zip_size = self.zip_size_of(id);
        let zblock = self.zip_block(zip_size).await?;
        let b = match self.alloc_desc().await {
            Ok(b) => b,
            Err(e) => {
                self.free_zip_block(zblock);
                return Err(e);
            }
        };
        if !self.claim(&at, id, b, true, (zip_size, zblock)) {
            return Ok(None);
        }
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(Box::pin(read_in(self.clone(), b, id, Some(tx))));
        match rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(DbErr::IoError),
        }
        self.debug_not_held(&at);
        match self.core.lot.latch(at.word, latch).await {
            Ok(()) => match self.check_latched(&at, id) {
                Some(b) => {
                    Ok(Some(Latched { b, word: at.word, frame: at.frame }))
                }
                None => {
                    self.core.release_word(at.word, latch);
                    Ok(None)
                }
            },
            Err(_) => Ok(None),
        }
    }

    /// A page read from disk enters "old" (`buf_LRU_add_block(.., TRUE)`)
    /// once [`BUF_LRU_OLD_MIN_LEN`](super::lru::BUF_LRU_OLD_MIN_LEN) pages
    /// are resident and while old pages are under `lru_old_blocks_pct` of
    /// them (1.0.6 then moves the head of the old sublist to the young
    /// one; here the new page is young instead).
    fn insert_old(&self, m: &super::meta::FrameMeta) {
        let resident = self.core.len() - self.free_len();
        let ratio = self.core.tuning.lru_old_ratio();
        if resident >= super::lru::BUF_LRU_OLD_MIN_LEN
            && self.n_old.load(Ordering::Relaxed)
                < resident * ratio / super::lru::BUF_LRU_OLD_RATIO_DIV
        {
            m.set_flag(F_OLD);
            self.n_old.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `buf_page_set_accessed_make_young` on an access to `b`: an old
    /// page accessed again after `lru_block_access_recency` ms since its
    /// first access (with 0, once the clock has evicted a quarter of the
    /// young share of the pool) is made young, as
    /// `buf_page_peek_if_too_old`. Returns the access time before this
    /// access (0: the first).
    fn touch(&self, b: DescId) -> u32 {
        let m = self.core.meta(b);
        let at = m.access_time.load(Ordering::Relaxed);
        if m.has_flag(F_OLD) {
            let clk = self.freed_clock.load(Ordering::Relaxed);
            let t = &self.core.tuning;
            let threshold = t.lru_old_threshold_ms();
            let too_old = if clk == 0 {
                false
            } else if threshold != 0 {
                let r =
                    at > 0 && self.core.now_ms().wrapping_sub(at) >= threshold;
                if !r {
                    Counters::inc(&self.core.counters.not_made_young);
                }
                r
            } else {
                // An old page was put at the midpoint with a freed-page
                // clock of 0.
                clk > self.core.len() as u64
                    * (super::lru::BUF_LRU_OLD_RATIO_DIV - t.lru_old_ratio())
                        as u64
                    / (super::lru::BUF_LRU_OLD_RATIO_DIV as u64 * 4)
            };
            if too_old {
                if m.flags.fetch_and(!F_OLD, Ordering::AcqRel) & F_OLD != 0 {
                    self.n_old.fetch_sub(1, Ordering::Relaxed);
                    Counters::inc(&self.core.counters.made_young);
                }
                return at;
            }
        }
        if at == 0 {
            self.core.set_accessed(b);
        }
        at
    }

    /// Evict X-held descriptor `b` after its memory was released: metadata
    /// reset, unbind, `EVICTED` (v+1, wakes waiters), descriptor freed.
    fn finish_evict(&self, b: DescId) {
        let word = self.core.word(b);
        let m = self.core.meta(b);
        if m.flags.fetch_and(!F_OLD, Ordering::AcqRel) & F_OLD != 0 {
            self.n_old.fetch_sub(1, Ordering::Relaxed);
        }
        // SAFETY: U3: X is held on `b` (caller).
        let zblock = unsafe { self.core.zip_take_block(b) };
        self.free_zip_block(zblock);
        self.core.meta(b).reset();
        self.core.unbind(b);
        self.core.evict_word_at(word);
        self.push_free(b);
    }

    /// Release the memory of X-held frames in one batch (U4).
    fn release_frames(&self, frames: &[NonNull<u8>]) {
        if frames.is_empty() {
            return;
        }
        let mut ranges: Vec<_> =
            frames.iter().map(|&f| (f, UNIV_PAGE_SIZE)).collect();
        coalesce(&mut ranges);
        // SAFETY: U4: the caller holds X on every page in `frames`, none
        // has I/O in flight (no READ_IN, no BEING_WRITTEN; writes go from a
        // staging copy), and no guard (hence no reference) exists.
        let calls = unsafe { self.ops.release(&ranges) };
        self.release_calls.fetch_add(calls as u64, Ordering::Relaxed);
        self.released_pages.fetch_add(frames.len() as u64, Ordering::Relaxed);
    }

    /// Undo a read-in (X held, I/O finished): the page never becomes
    /// resident (3.3).
    fn fail_read_in(&self, b: DescId) {
        let frame = self.core.frame_ptr(b);
        self.release_frames(&[frame]);
        self.finish_evict(b);
        self.in_flight_dec();
    }

    /// Clock sweep: mark `UNLOCKED` pages, collect `MARKED` ones as
    /// `(clean, dirty)` candidates.
    fn clock_candidates(&self, want: usize) -> (Vec<DescId>, Vec<DescId>) {
        let n = self.core.len();
        let mut clean = Vec::new();
        let mut dirty = Vec::new();
        for _ in 0..2 * n {
            let b = (self.hand.fetch_add(1, Ordering::Relaxed) % n) as DescId;
            let m = self.core.meta(b);
            if m.has_flag(F_BEING_WRITTEN | F_READ_IN) {
                continue;
            }
            let w = self.core.word(b);
            match w.load().state() {
                // An old page gets no second chance: it is the tail of the
                // old sublist, whatever its first access did.
                LockState::Unlocked if m.has_flag(F_OLD) && w.mark() => {
                    if m.oldest() == 0 {
                        if clean.len() < want {
                            clean.push(b);
                        }
                    } else if dirty.len() < self.cfg.flush_batch {
                        dirty.push(b);
                    }
                }
                LockState::Unlocked => {
                    w.mark();
                }
                LockState::Marked => {
                    if m.oldest() == 0 {
                        if clean.len() < want {
                            clean.push(b);
                        }
                    } else if dirty.len() < self.cfg.flush_batch {
                        dirty.push(b);
                    }
                }
                _ => {}
            }
            if clean.len() >= want {
                break;
            }
        }
        (clean, dirty)
    }

    /// Try X on candidate `b` (never waits) and check it is evictable.
    fn try_evict_lock(&self, b: DescId, marked_only: bool) -> bool {
        if marked_only && self.core.word(b).load().state() != LockState::Marked
        {
            return false; // accessed since the clock marked it
        }
        if self.core.try_lock(b, LatchMode::Exclusive) != TryLock::Acquired {
            return false;
        }
        let m = self.core.meta(b);
        if m.page_id().is_none()
            || m.oldest() != 0
            || m.has_flag(F_BEING_WRITTEN | F_READ_IN)
        {
            self.core.release(b, LatchMode::Exclusive);
            return false;
        }
        true
    }

    /// One batch eviction round (5.5). Returns the number of descriptors
    /// freed.
    async fn evict_round(&self, want: usize) -> Result<usize, DbErr> {
        let batch =
            want.max((self.core.len() / 8).clamp(1, self.cfg.flush_batch));
        let (clean, dirty) = self.clock_candidates(batch);
        let mut locked: Vec<DescId> = clean
            .into_iter()
            .filter(|&b| self.try_evict_lock(b, true))
            .collect();
        if locked.len() < want && !dirty.is_empty() {
            // X-locked clean candidates wait for the batch: the write path
            // only tries latches, so this cannot deadlock (L-TRY).
            if let Err(e) = self.flush.write_batch(&self.core, &dirty).await {
                for &b in &locked {
                    self.core.release(b, LatchMode::Exclusive);
                }
                return Err(e);
            }
            // The flusher's try-S cleared the mark: accept UNLOCKED.
            locked.extend(
                dirty.into_iter().filter(|&b| self.try_evict_lock(b, false)),
            );
        }
        let frames: Vec<_> =
            locked.iter().map(|&b| self.core.frame_ptr(b)).collect();
        self.release_frames(&frames);
        for &b in &locked {
            self.finish_evict(b);
        }
        Counters::add(&self.core.counters.evicted, locked.len() as u64);
        self.freed_clock.fetch_add(locked.len() as u64, Ordering::Relaxed);
        Ok(locked.len())
    }

    async fn ensure_free(self: &Arc<Self>, n: usize) -> Result<usize, DbErr> {
        let n = n.min(self.core.len());
        let deadline = Instant::now() + self.cfg.alloc_wait;
        loop {
            let free = self.free_len();
            if free >= n {
                return Ok(free);
            }
            if self.evict_round(n - free).await? > 0 {
                continue;
            }
            let now = Instant::now();
            if now >= deadline {
                warn!(
                    n,
                    frames = self.core.len(),
                    "no free frame within alloc_wait: buffer pool too small \
                     or all pages latched"
                );
                return Err(DbErr::OutOfMemory);
            }
            Counters::inc(&self.core.counters.waited_for_free);
            self.core.free_waiters.fetch_add(1, Ordering::AcqRel);
            let notified = self.core.free_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.free_len() < n {
                let wait = (deadline - now).min(Duration::from_millis(20));
                tokio::select! {
                    _ = notified => {}
                    _ = self.rt.sleep(wait) => {}
                }
            }
            self.core.free_waiters.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn page_guard<'p>(
        pool: PoolRef<'p>,
        l: Latched<'_>,
        id: PageId,
        latch: LatchMode,
    ) -> PageGuard<'p> {
        let raw = RawGuard::new_at(pool, l.b, id, latch, l.word, l.frame);
        match latch {
            LatchMode::Shared => PageGuard::Read(PageReadGuard::from_raw(raw)),
            LatchMode::Exclusive => {
                PageGuard::Write(PageWriteGuard::from_raw(raw))
            }
        }
    }

    /// `buf_page_create` (2.2): returns the X-latched page.
    async fn create(
        self: &Arc<Self>,
        id: PageId,
    ) -> Result<Latched<'_>, DbErr> {
        debug_assert!(holds_no_pool_lock());
        loop {
            let at = self.locate_or_grow(id)?;
            self.debug_not_held(&at);
            match self.core.lot.latch(at.word, LatchMode::Exclusive).await {
                Ok(()) => match self.check_latched(&at, id) {
                    Some(b) => {
                        // SAFETY: U3: X held on `b`.
                        unsafe {
                            let block = self.core.zip_take_block(b);
                            let old = self.core.zip_install(
                                b,
                                self.zip_size_of(id),
                                block,
                            );
                            self.free_zip_block(old);
                        }
                        Self::init_created(at.frame);
                        return Ok(Latched {
                            b,
                            word: at.word,
                            frame: at.frame,
                        });
                    }
                    None => {
                        self.core.release_word(at.word, LatchMode::Exclusive);
                        tokio::task::yield_now().await;
                    }
                },
                Err(_) => {
                    let zip_size = self.zip_size_of(id);
                    let zblock = self.zip_block(zip_size).await?;
                    let b = match self.alloc_desc().await {
                        Ok(b) => b,
                        Err(e) => {
                            self.free_zip_block(zblock);
                            return Err(e);
                        }
                    };
                    if !self.claim(&at, id, b, false, (zip_size, zblock)) {
                        continue;
                    }
                    Self::init_created(at.frame);
                    Counters::inc(&self.core.counters.created);
                    return Ok(Latched { b, word: at.word, frame: at.frame });
                }
            }
        }
    }

    /// Initialize a created frame (X held): zero it, then FIL PREV/NEXT =
    /// FIL_NULL, type ALLOCATED, FLUSH_LSN 0 (ON_DISK.md section 2).
    fn init_created(frame: NonNull<u8>) {
        // SAFETY: U3: the caller holds X on the page and no guard exists
        // yet; the frame is a mapped 16 KiB range of an arena.
        let f = unsafe {
            std::slice::from_raw_parts_mut(frame.as_ptr(), UNIV_PAGE_SIZE)
        };
        f.fill(0);
        f[FIL_PAGE_PREV..FIL_PAGE_PREV + 4]
            .copy_from_slice(&FIL_NULL.to_be_bytes());
        f[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]
            .copy_from_slice(&FIL_NULL.to_be_bytes());
        f[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
            .copy_from_slice(&FIL_PAGE_TYPE_ALLOCATED.to_be_bytes());
        f[FIL_PAGE_FILE_FLUSH_LSN..FIL_PAGE_FILE_FLUSH_LSN + 8].fill(0);
    }

    fn try_get(&self, id: PageId, latch: LatchMode) -> Option<Latched<'_>> {
        let at = self.space.locate(id)?;
        let r = if latch.is_x() {
            at.word.try_lock_x()
        } else {
            at.word.try_lock_s()
        };
        if r != TryLock::Acquired {
            return None;
        }
        match self.check_latched(&at, id) {
            Some(b) if !self.core.meta(b).has_flag(F_READ_IN) => {
                Some(Latched { b, word: at.word, frame: at.frame })
            }
            _ => {
                self.core.release_word(at.word, latch);
                None
            }
        }
    }

    /// `buf_read_ahead_linear` on the first access to `id` in descriptor
    /// `b` (latched by the caller).
    fn read_ahead(self: &Arc<Self>, id: PageId, b: DescId) {
        if !self.core.tuning.read_ahead() {
            return;
        }
        // SAFETY: U2: the caller holds a latch on the page bound to `b`
        // until it returns the guard, after this call.
        let frame = unsafe { self.core.frame(b) };
        let ids = super::rea::linear_read_ahead_pages(&**self, id, frame);
        if !ids.is_empty() {
            let n = self.prefetch(&ids);
            Counters::add(&self.core.counters.read_ahead, n as u64);
        }
    }

    /// Starts background reads of the absent pages among `ids`; returns
    /// how many were started.
    fn prefetch(self: &Arc<Self>, ids: &[PageId]) -> usize {
        let mut started = 0;
        for &id in ids {
            let Ok(at) = self.locate_or_grow(id) else { continue };
            if !at.word.load().is_evicted() {
                continue;
            }
            let zip_size = self.zip_size_of(id);
            let zblock = if zip_size == 0 {
                None
            } else if let Some(z) = self.core.buddy_try_alloc(zip_size) {
                Some(z)
            } else {
                let Some(c) = self.free_list().1.pop() else {
                    return started;
                };
                Some(self.core.buddy_add_chunk_alloc(c, zip_size))
            };
            let Some(b) = self.free_list().1.pop() else {
                self.free_zip_block(zblock);
                return started;
            };
            if !self.claim(&at, id, b, true, (zip_size, zblock)) {
                continue;
            }
            self.in_flight.fetch_add(1, Ordering::AcqRel);
            self.rt.spawn(Box::pin(read_in(self.clone(), b, id, None)));
            started += 1;
        }
        started
    }

    fn note_modification(
        &self,
        g: &mut PageWriteGuard<'_>,
        start: Lsn,
        end: Lsn,
    ) {
        assert!(
            std::ptr::eq(g.core(), &self.core),
            "note_modification: guard of another pool"
        );
        debug_assert!(start <= end);
        let f = g.bytes_mut_internal();
        f[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].copy_from_slice(&end.to_be_bytes());
        self.flush.list.note(&self.core, g.desc(), start, end);
        g.clear_dirty();
    }

    async fn flush_list_up_to(
        &self,
        lsn: Lsn,
        max_pages: usize,
    ) -> Result<FlushReport, DbErr> {
        let mut report = FlushReport::default();
        let mut left = max_pages;
        while left > 0 {
            let cands = self.flush.list.candidates(
                &self.core,
                lsn,
                left.min(self.cfg.flush_batch),
            );
            if cands.is_empty() {
                break;
            }
            let r = self.flush.write_batch(&self.core, &cands).await?;
            report.merge(r);
            if r.pages_written == 0 {
                break;
            }
            left = left.saturating_sub(r.pages_written);
        }
        Ok(report)
    }

    async fn flush_all(&self) -> Result<(), DbErr> {
        let mut last_progress = Instant::now();
        loop {
            if self.flush.list.is_empty() {
                return Ok(());
            }
            let r = self.flush_list_up_to(Lsn::MAX, usize::MAX).await?;
            if r.pages_written > 0 {
                last_progress = Instant::now();
            } else {
                if last_progress.elapsed() > self.cfg.alloc_wait {
                    error!("flush_all: dirty pages stay latched");
                    return Err(DbErr::Error);
                }
                self.rt.sleep(Duration::from_millis(1)).await;
            }
        }
    }

    /// Descriptors currently holding a page of `space`.
    fn descs_of(&self, space: SpaceId) -> Vec<(DescId, PageId)> {
        (0..self.core.len() as DescId)
            .filter_map(|b| {
                let id = self.core.meta(b).page_id()?;
                (id.space_id == space).then_some((b, id))
            })
            .collect()
    }

    /// `buf_LRU_invalidate_tablespace` (3.8, 5.7): X-latch every resident
    /// page of `space` (waiting), drop it from the flush list without
    /// writing, release its memory and evict it (v+1); then recycle the
    /// space's segments.
    async fn drop_space(&self, space: SpaceId) -> Result<(), DbErr> {
        for (_, id) in self.descs_of(space) {
            let Some(at) = self.space.locate(id) else { continue };
            if self
                .core
                .lot
                .latch(at.word, LatchMode::Exclusive)
                .await
                .is_err()
            {
                continue;
            }
            let Some(b) = self.check_latched(&at, id) else {
                self.core.release_word(at.word, LatchMode::Exclusive);
                continue;
            };
            let m = self.core.meta(b);
            // A write copied before our X may still be in flight.
            while m.has_flag(F_BEING_WRITTEN) {
                self.rt.sleep(Duration::from_millis(1)).await;
            }
            self.flush.list.discard(&self.core, b);
            self.release_frames(&[at.frame]);
            self.finish_evict(b);
            Counters::inc(&self.core.counters.evicted);
        }
        if self.descs_of(space).is_empty() {
            // SAFETY: U4: no page of `space` is resident (checked above;
            // callers guarantee no new users of a space being dropped).
            unsafe { self.space.release_space(space) };
        } else {
            warn!(
                space,
                "drop_space: pages of the space were loaded again; segments kept"
            );
        }
        Ok(())
    }

    async fn wait_in_flight(&self) {
        loop {
            let n = self.in_flight_done.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.in_flight.load(Ordering::Acquire) == 0 {
                return;
            }
            n.await;
        }
    }

    fn flusher_done(&self) {
        self.flusher_busy.store(false, Ordering::SeqCst);
        self.flusher_idle.notify_waiters();
    }

    async fn stop_flusher(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.flusher_wake.notify_one();
        loop {
            let n = self.flusher_idle.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if !self.flusher_busy.load(Ordering::SeqCst) {
                return;
            }
            n.await;
        }
    }

    fn stats(&self) -> BufPoolStats {
        let c = &self.core.counters;
        let free = self.free_len();
        let chunks = self.core.buddy_chunks();
        BufPoolStats {
            pages_total: self.core.len(),
            pages_free: free,
            zip_chunks: chunks,
            pages_data: self.core.len() - free - chunks,
            pages_dirty: self.flush.list.len(),
            read_requests: Counters::get(&c.read_requests),
            reads: Counters::get(&c.reads),
            pages_created: Counters::get(&c.created),
            pages_written: Counters::get(&c.written),
            pages_evicted: Counters::get(&c.evicted),
            waited_for_free: Counters::get(&c.waited_for_free),
            dblwr_pages_written: Counters::get(&c.dblwr_pages),
            dblwr_writes: Counters::get(&c.dblwr_writes),
            read_errors: Counters::get(&c.read_errors),
            read_ahead_pages: Counters::get(&c.read_ahead),
            pages_made_young: Counters::get(&c.made_young),
            pages_not_made_young: Counters::get(&c.not_made_young),
        }
    }

    fn check_quiescent(&self) {
        let core = &self.core;
        assert_eq!(core.lot.waiter_count(), 0, "parked waiters remain");
        assert_eq!(
            self.in_flight.load(Ordering::Acquire),
            0,
            "reads in flight"
        );
        assert_eq!(
            core.debug_held_count(),
            0,
            "latches still recorded as held"
        );
        let mut bound = 0;
        for b in 0..core.len() as DescId {
            let m = core.meta(b);
            assert!(
                !m.has_flag(F_BEING_WRITTEN | F_READ_IN),
                "desc {b} in I/O"
            );
            let Some(id) = m.page_id() else {
                assert!(!core.is_bound(b), "free desc {b} bound");
                continue;
            };
            bound += 1;
            let w = core.word(b).load();
            assert!(!w.waiters() && !w.x_waiting(), "desc {b}: {w:?}");
            assert!(
                matches!(w.state(), LockState::Unlocked | LockState::Marked),
                "desc {b} ({id}) latched or evicted: {w:?}"
            );
            let at =
                self.space.locate(id).expect("resident page has a segment");
            assert!(std::ptr::eq(at.word, core.word(b)), "desc {b} word");
            assert_eq!(at.frame, core.frame_ptr(b), "desc {b} frame");
            assert_eq!(at.desc.load(Ordering::Acquire), b, "desc {b} index");
        }
        assert_eq!(
            self.free_len() + bound + core.buddy_chunks(),
            core.len(),
            "descriptors leaked"
        );
    }
}

/// The checks of an uncompressed page just read into the frame of `b`
/// (X held by the reading task).
fn uncompressed_read_check(
    inner: &VmInner,
    b: DescId,
    id: PageId,
) -> Result<(), DbErr> {
    let core = &inner.core;
    // SAFETY: U2: X held by the reading task, no writer.
    let frame: &[u8; UNIV_PAGE_SIZE] =
        unsafe { core.frame(b) }.try_into().expect("page sized");
    if let Err(c) = buf_page_check(frame, inner.cfg.use_checksums) {
        error!(%id, "page failed the checksum check on read: {c}");
        return Err(DbErr::Corruption);
    }
    let space = mach_read_from_4(&frame[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..]);
    let page_no = mach_read_from_4(&frame[FIL_PAGE_OFFSET..]);
    if (space, page_no) != (id.space_id, id.page_no)
        && frame.iter().any(|&x| x != 0)
    {
        warn!(%id, space, page_no, "page header names another page");
    }
    Ok(())
}

/// Detached read-in task (3.3, D6). Owns the X latch of the page until it
/// is verified; on failure, or if the task is dropped, the frame is
/// released and the word evicted after the I/O has finished.
async fn read_in(
    inner: Arc<VmInner>,
    b: DescId,
    id: PageId,
    tx: Option<oneshot::Sender<Result<(), DbErr>>>,
) {
    struct Undo {
        inner: Arc<VmInner>,
        b: DescId,
        armed: bool,
    }
    impl Drop for Undo {
        fn drop(&mut self) {
            if self.armed {
                Counters::inc(&self.inner.core.counters.read_errors);
                self.inner.fail_read_in(self.b);
            }
        }
    }
    let mut undo = Undo { inner, b, armed: true };
    let inner = undo.inner.clone();
    let core = &inner.core;
    let frame = core.frame_ptr(b);
    // SAFETY: U2: this task holds X on the page (claimed by the miss).
    let zip_size = unsafe { core.zip(b) }.map_or(0, |z| z.data.len());
    let res = if zip_size != 0 {
        // A compressed page: read zip_size bytes into the image, then
        // check and decompress it into the frame.
        let read =
            inner.flush.fil.read(id.space_id, id.page_no, 0, zip_size).await;
        read.and_then(|img| {
            // SAFETY: U3: X held by this task; no other reference.
            let (frame, zip) = unsafe { core.frame_and_zip_mut(b) };
            let zip = zip.expect("zip slot installed by the miss");
            zip.data.copy_from_slice(&img);
            crate::buf::buf0zip::buf_zip_read_complete(
                id,
                zip,
                frame,
                inner.cfg.use_checksums,
            )
        })
    } else {
        let buf = RawBuf::new(frame, UNIV_PAGE_SIZE);
        // SAFETY: U5: this task holds X on the page (claimed by the miss),
        // so nobody else touches the frame until we release it; the arena
        // lives as long as `inner`, which this task owns. If this future
        // is dropped mid-read, `RawIoFuture::drop` waits for the operation
        // before `undo` releases the memory (never with I/O in flight, U4).
        let res = unsafe {
            inner.flush.fil.read_raw(id.space_id, id.page_no, 0, buf)
        }
        .await;
        res.and_then(|()| uncompressed_read_check(&inner, b, id))
    };
    if res.is_ok() {
        undo.armed = false;
        core.meta(b).clear_flag(F_READ_IN);
        Counters::inc(&core.counters.reads);
        let word = core.word(b);
        match core.read_hook_for(id) {
            Some(hook) => {
                let owner: Arc<dyn CoreOwner> = inner.clone();
                let g = PageWriteGuard::from_raw(RawGuard::new_at(
                    PoolRef::Owned(owner),
                    b,
                    id,
                    LatchMode::Exclusive,
                    word,
                    core.frame_ptr(b),
                ));
                hook.on_read(g).await;
            }
            None => core.release(b, LatchMode::Exclusive),
        }
        if tx.is_none() {
            // Read-ahead is inserted marked (D10): a first access unmarks.
            word.mark();
        }
        inner.in_flight_dec();
    }
    drop(undo);
    if let Some(tx) = tx {
        let _ = tx.send(res);
    }
}

impl super::rea::ReadAheadPool for VmInner {
    fn n_frames(&self) -> usize {
        self.core.len()
    }

    fn pending_reads(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    fn space_size(&self, space: u32) -> Option<(u32, usize)> {
        let s = self.flush.fil.space_get_by_id(space)?;
        Some((s.size_in_pages() as u32, s.zip_size()))
    }

    fn access_time(&self, id: PageId) -> Option<u32> {
        let at = self.space.locate(id)?;
        if at.word.load().is_evicted() {
            return None;
        }
        let b = at.desc.load(Ordering::Acquire);
        if b as usize >= self.core.len() {
            return None;
        }
        let m = self.core.meta(b);
        if m.has_flag(F_READ_IN) || m.page_id() != Some(id) {
            return None;
        }
        Some(m.access_time.load(Ordering::Relaxed))
    }
}

/// Background flusher (3.6), as in `HashPool`.
async fn flusher_loop(weak: Weak<VmInner>) {
    loop {
        let (wake, interval) = {
            let Some(inner) = weak.upgrade() else { return };
            if inner.shutdown.load(Ordering::SeqCst) {
                return;
            }
            (inner.clone(), inner.cfg.flush_interval)
        };
        {
            let n = wake.flusher_wake.notified();
            tokio::select! {
                _ = n => {}
                _ = wake.rt.sleep(interval) => {}
            }
        }
        drop(wake);
        let Some(inner) = weak.upgrade() else { return };
        inner.flusher_busy.store(true, Ordering::SeqCst);
        if inner.shutdown.load(Ordering::SeqCst) {
            inner.flusher_done();
            return;
        }
        let low = inner.cfg.free_low_watermark;
        let free = inner.free_len();
        if free < low
            && let Err(e) = inner.evict_round(low - free).await
        {
            warn!("background flusher: eviction failed: {e}");
        }
        let dirty = inner.flush.list.len();
        if dirty * 100 > inner.core.len() * inner.cfg.max_dirty_pct
            && let Err(e) =
                inner.flush_list_up_to(Lsn::MAX, inner.cfg.flush_batch).await
        {
            warn!("background flusher: flush failed: {e}");
        }
        inner.flusher_done();
    }
}

// The explicit `impl Future + Send` signatures mirror the trait, so the
// `Send` bound of every future stays visible here.
#[allow(clippy::manual_async_fn)]
impl BufferPool for VmPool {
    fn get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'p>>, DbErr>> + Send + 'p
    {
        async move {
            let l = self.inner.acquire(id, latch, mode).await?;
            Ok(l.map(|l| {
                VmInner::page_guard(
                    PoolRef::Borrowed(&self.inner.core),
                    l,
                    id,
                    latch,
                )
            }))
        }
    }

    fn get_owned(
        &self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'static>>, DbErr>> + Send + '_
    {
        async move {
            let l = self.inner.acquire(id, latch, mode).await?;
            Ok(l.map(|l| {
                let owner: Arc<dyn CoreOwner> = self.inner.clone();
                VmInner::page_guard(PoolRef::Owned(owner), l, id, latch)
            }))
        }
    }

    fn create<'p>(
        &'p self,
        id: PageId,
    ) -> impl Future<Output = Result<PageWriteGuard<'p>, DbErr>> + Send + 'p
    {
        async move {
            let l = self.inner.create(id).await?;
            Ok(PageWriteGuard::from_raw(RawGuard::new_at(
                PoolRef::Borrowed(&self.inner.core),
                l.b,
                id,
                LatchMode::Exclusive,
                l.word,
                l.frame,
            )))
        }
    }

    fn try_get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
    ) -> Option<PageGuard<'p>> {
        let l = self.inner.try_get(id, latch)?;
        Some(VmInner::page_guard(
            PoolRef::Borrowed(&self.inner.core),
            l,
            id,
            latch,
        ))
    }

    fn peek(&self, id: PageId) -> bool {
        self.inner
            .space
            .locate(id)
            .is_some_and(|a| !a.word.load().is_evicted())
    }

    fn prefetch(&self, ids: &[PageId]) {
        self.inner.prefetch(ids);
    }

    fn note_modification(
        &self,
        g: &mut PageWriteGuard<'_>,
        start: Lsn,
        end: Lsn,
    ) {
        self.inner.note_modification(g, start, end);
    }

    fn modify_clock_inc(&self, g: &PageWriteGuard<'_>) {
        g.meta().modify_clock.fetch_add(1, Ordering::AcqRel);
    }

    fn oldest_modification(&self) -> Option<Lsn> {
        self.inner.flush.list.oldest()
    }

    fn flush_list_up_to(
        &self,
        lsn: Lsn,
        max_pages: usize,
    ) -> impl Future<Output = Result<FlushReport, DbErr>> + Send + '_ {
        self.inner.flush_list_up_to(lsn, max_pages)
    }

    fn ensure_free(
        &self,
        n: usize,
    ) -> impl Future<Output = Result<usize, DbErr>> + Send + '_ {
        async move { self.inner.ensure_free(n).await }
    }

    fn flush_all(
        &self,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        self.inner.flush_all()
    }

    fn space_added(
        &self,
        space: SpaceId,
        size_pages: u32,
    ) -> Result<(), DbErr> {
        self.inner.space.ensure(space, u64::from(size_pages))
    }

    fn space_extended(
        &self,
        space: SpaceId,
        new_size_pages: u32,
    ) -> Result<(), DbErr> {
        self.inner.space.ensure(space, u64::from(new_size_pages))
    }

    fn drop_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        self.inner.drop_space(space)
    }

    fn space_zip_size(&self, space: SpaceId) -> Option<usize> {
        self.inner.flush.fil.space_zip_size(space)
    }

    fn stats(&self) -> BufPoolStats {
        self.inner.stats()
    }

    fn shutdown(
        &self,
        mode: ShutdownFlush,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            self.inner.stop_flusher().await;
            self.inner.wait_in_flight().await;
            if mode == ShutdownFlush::Normal {
                self.inner.flush_all().await?;
            }
            Ok(())
        }
    }
}
