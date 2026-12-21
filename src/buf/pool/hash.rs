//! `HashPool`: the classic buffer pool (design section 4).
//!
//! ```text
//! frames:  one UNIV_PAGE_SIZE-aligned allocation of N frames  (PoolCore)
//! words:   [PageWord; N]                                     (PoolCore)
//! meta:    [FrameMeta; N]  (fix count, LSNs, flags, LRU clock) (PoolCore)
//! hash:    [CachePadded<RwLock<HashMap<PageId, DescId>>>; S]
//! lists:   Mutex<Lists { free: Vec<DescId>, lru: Lru }>
//! ```
//!
//! # Lock order (design 4.3; debug-checked by `sync::OrderToken`)
//!
//! ```text
//!  L0  page latches (PageWord)  - may span .await
//!  L1  log mutex                - mtr commit only (not in this module)
//!  L2  Lists mutex (free + LRU)
//!  L3  page-hash shard RwLock   - at most one shard at a time
//!  L4  FlushList mutex
//!  L5  ParkingLot bucket mutex  - leaf
//! ```
//!
//! * **L-ORD** locks are taken in increasing level only.
//! * **L-TRY** while holding any of L1..L5 a page latch may only be tried.
//! * **L-IO** no L1..L5 lock is held across `.await`, I/O or a frame
//!   allocation.
//! * **L-HIT** the lookup holds only L3 (read); `make_young` (L2) runs after
//!   L3 is released.
//!
//! Eviction skips frames that are fixed (someone is waiting for their
//! latch), latched, dirty, being written or being read. The fix count is
//! held only while waiting for a latch (4.2), so guards carry no pin.

use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::{Mutex, RwLock};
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
    lru::{Lru, old_ratio_for_pct},
    meta::{DescId, F_BEING_WRITTEN, F_READ_IN, encode_page_id},
    runtime::{PoolRuntime, TokioRuntime},
    sync::{CachePadded, LockLevel, OrderToken, holds_no_pool_lock},
    wal::{LsnSource, NoRedo, WalFlush},
    word::TryLock,
};
use crate::{
    buf::buf0checksum::buf_page_check,
    fil::{
        fil0fil::Fil,
        fil0types::{
            FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_LSN, FIL_PAGE_OFFSET,
        },
    },
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId, UNIV_PAGE_SIZE},
    mach::mach0data::mach_read_from_4,
    os::os0io::RawBuf,
};

/// External dependencies of a pool.
#[derive(Clone)]
pub struct PoolDeps {
    /// Data files.
    pub fil: Arc<Fil>,
    /// The log hook (interim: [`NoRedo`]).
    pub wal: Arc<dyn WalFlush>,
    /// Doublewrite area locations, if doublewrite is on.
    pub doublewrite: Option<[u32; 2]>,
    /// Runtime shim.
    pub runtime: Arc<dyn PoolRuntime>,
    /// Start the background flusher task.
    pub background_flusher: bool,
}

impl std::fmt::Debug for PoolDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolDeps")
            .field("wal", &self.wal)
            .field("doublewrite", &self.doublewrite)
            .field("runtime", &self.runtime)
            .field("background_flusher", &self.background_flusher)
            .finish_non_exhaustive()
    }
}

impl PoolDeps {
    /// Defaults: interim LSN source + [`NoRedo`], doublewrite off, the
    /// current Tokio runtime, background flusher on.
    pub fn new(fil: Arc<Fil>) -> Self {
        Self {
            fil,
            wal: Arc::new(NoRedo::new(Arc::new(LsnSource::default()))),
            doublewrite: None,
            runtime: TokioRuntime::current(),
            background_flusher: true,
        }
    }
}

type Shard = CachePadded<RwLock<HashMap<PageId, DescId>>>;

#[derive(Debug)]
struct Lists {
    free: Vec<DescId>,
    lru: Lru,
}

/// Shared internals; kept alive by the pool, owned guards, read-in tasks
/// and (weakly) the flusher.
#[derive(Debug)]
pub(crate) struct HashInner {
    core: PoolCore,
    shards: Box<[Shard]>,
    lists: Mutex<Lists>,
    flush: FlushCtx,
    cfg: BufPoolConfig,
    rt: Arc<dyn PoolRuntime>,
    in_flight: AtomicUsize,
    in_flight_done: Notify,
    /// `buf_pool->freed_page_clock`: number of evictions so far.
    freed_clock: AtomicU64,
    /// The LRU list's "old" flags (`bpage->old`), read on hits without
    /// the `Lists` mutex.
    old: Arc<[AtomicBool]>,
    shutdown: AtomicBool,
    flusher_wake: Notify,
    /// The background flusher is inside a round (it may hold try-latches);
    /// `shutdown` waits for it (Dekker pairing with `shutdown`, SeqCst).
    flusher_busy: AtomicBool,
    flusher_idle: Notify,
}

impl CoreOwner for HashInner {
    fn core(&self) -> &PoolCore {
        &self.core
    }
}

/// The classic hash-table buffer pool.
#[derive(Debug)]
pub struct HashPool {
    inner: Arc<HashInner>,
}

/// Decrements a frame's fix count on drop (pin held while waiting).
struct Fix<'a>(&'a PoolCore, DescId);

impl Drop for Fix<'_> {
    fn drop(&mut self) {
        self.0.meta(self.1).fix.fetch_sub(1, Ordering::AcqRel);
    }
}

impl HashPool {
    /// A pool of `cfg.n_frames` frames over `deps`.
    pub fn new(cfg: BufPoolConfig, deps: PoolDeps) -> Result<Self, DbErr> {
        if cfg.n_frames < 2 || cfg.n_frames > u32::MAX as usize / 2 {
            return Err(DbErr::OutOfMemory);
        }
        let n = cfg.n_frames;
        let cpus = std::thread::available_parallelism().map_or(4, |c| c.get());
        let n_shards =
            if cfg.hash_shards == 0 { 4 * cpus } else { cfg.hash_shards }
                .next_power_of_two();
        let mut lru = Lru::new(n);
        let ratio = old_ratio_for_pct(cfg.lru_old_blocks_pct).0;
        lru.set_old_ratio(ratio);
        let old = lru.old_flags();
        let core = PoolCore::new(n, cfg.lot_buckets);
        core.tuning.lru_old_ratio.store(ratio, Ordering::Relaxed);
        core.tuning
            .lru_old_threshold_ms
            .store(cfg.lru_old_threshold_ms, Ordering::Relaxed);
        let inner = Arc::new(HashInner {
            core,
            shards: (0..n_shards)
                .map(|_| CachePadded(RwLock::new(HashMap::new())))
                .collect(),
            lists: Mutex::new(Lists {
                // Pop order: frame 0 first.
                free: (0..n as DescId).rev().collect(),
                lru,
            }),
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
            freed_clock: AtomicU64::new(0),
            old,
            shutdown: AtomicBool::new(false),
            flusher_wake: Notify::new(),
            flusher_busy: AtomicBool::new(false),
            flusher_idle: Notify::new(),
        });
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

    /// The data files the pool reads and writes.
    pub fn fil(&self) -> &Arc<Fil> {
        &self.inner.flush.fil
    }

    /// The doublewrite area in use, if any.
    pub fn doublewrite(&self) -> Option<&DoubleWrite> {
        self.inner.flush.dblwr.as_ref()
    }

    /// Debug: assert that nothing is latched, parked, fixed, being read or
    /// written (design 7.1 "quiescence").
    pub fn debug_check_quiescent(&self) {
        self.inner.check_quiescent();
    }

    /// Wait until no detached read-in is in flight.
    pub async fn wait_io_idle(&self) {
        self.inner.wait_in_flight().await;
    }

    /// One flush-list pass for the log's preflush: every page with
    /// `oldest_modification < lsn` that is not X-latched is written. If
    /// nothing could be written while such pages remain (latched, or being
    /// written by another batch), sleeps briefly on the pool's runtime so
    /// that a caller retrying in a loop lets the other side progress.
    pub(crate) async fn preflush(&self, lsn: Lsn) -> Result<(), DbErr> {
        let r = self.inner.flush_list_up_to(lsn, usize::MAX).await?;
        if r.pages_written == 0
            && self.inner.flush.list.oldest().is_some_and(|o| o < lsn)
        {
            self.inner.rt.sleep(Duration::from_millis(1)).await;
        }
        Ok(())
    }

    /// Wake the background flusher now.
    pub fn wake_flusher(&self) {
        self.inner.flusher_wake.notify_one();
    }

    /// `buf_LRU_old_ratio_update(old_pct, TRUE)`
    /// (`lru_old_blocks_pct`): resizes the old sublist; returns the
    /// percentage the clamped ratio stands for.
    pub fn set_lru_old_blocks_pct(&self, old_pct: usize) -> usize {
        let (ratio, pct) = old_ratio_for_pct(old_pct);
        let (_t, mut l) = self.inner.lists();
        l.lru.set_old_ratio(ratio);
        self.inner.core.tuning.lru_old_ratio.store(ratio, Ordering::Relaxed);
        pct
    }

    /// `buf_LRU_old_threshold_ms` (`lru_block_access_recency`).
    pub fn set_lru_block_access_recency(&self, ms: u32) {
        self.inner
            .core
            .tuning
            .lru_old_threshold_ms
            .store(ms, Ordering::Relaxed);
    }

    /// Debug: the LRU list from the most recently used block, with the
    /// "old" flags, as page ids (tests).
    pub fn debug_lru(&self) -> Vec<(PageId, bool)> {
        let (_t, l) = self.inner.lists();
        l.lru
            .iter_from_head()
            .filter_map(|b| {
                Some((self.inner.core.meta(b).page_id()?, l.lru.is_old(b)))
            })
            .collect()
    }
}

impl Drop for HashPool {
    fn drop(&mut self) {
        self.inner.shutdown.store(true, Ordering::Release);
        self.inner.flusher_wake.notify_one();
    }
}

impl HashInner {
    fn shard(&self, id: PageId) -> &RwLock<HashMap<PageId, DescId>> {
        let h = encode_page_id(id).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        &self.shards[(h >> 32) as usize & (self.shards.len() - 1)].0
    }

    fn lists(&self) -> (OrderToken, parking_lot::MutexGuard<'_, Lists>) {
        let t = OrderToken::new(LockLevel::Lists);
        (t, self.lists.lock())
    }

    /// Find `id` and pin its frame (fix + 1) under the shard read lock.
    fn lookup_fix(&self, id: PageId) -> Option<DescId> {
        let _t = OrderToken::new(LockLevel::HashShard);
        let map = self.shard(id).read();
        let b = *map.get(&id)?;
        self.core.meta(b).fix.fetch_add(1, Ordering::AcqRel);
        Some(b)
    }

    fn free_len(&self) -> usize {
        self.lists().1.free.len()
    }

    /// `buf_page_peek_if_too_old`: whether an access to `b` should move
    /// it to the head of the LRU list.
    fn peek_if_too_old(&self, b: DescId) -> bool {
        let clk = self.freed_clock.load(Ordering::Relaxed);
        if clk == 0 {
            // No eviction yet: the warm-up phase or an in-memory workload.
            return false;
        }
        let m = self.core.meta(b);
        let t = &self.core.tuning;
        let threshold = t.lru_old_threshold_ms();
        if threshold != 0 && self.old[b as usize].load(Ordering::Relaxed) {
            let at = m.access_time.load(Ordering::Relaxed);
            if at > 0 && self.core.now_ms().wrapping_sub(at) >= threshold {
                return true;
            }
            Counters::inc(&self.core.counters.not_made_young);
            return false;
        }
        // The front quarter of the young sublist (in evictions since the
        // block was last put at the head) is not moved.
        let window = self.core.len() as u64
            * (super::lru::BUF_LRU_OLD_RATIO_DIV - t.lru_old_ratio()) as u64
            / (super::lru::BUF_LRU_OLD_RATIO_DIV as u64 * 4);
        (clk & ((1 << 31) - 1)) > m.lru_clock.load(Ordering::Relaxed) + window
    }

    /// `buf_page_set_accessed_make_young` on an access to `b` (L-HIT:
    /// called with no pool lock held). Returns the page's access time
    /// before the access (0: the first access).
    fn touch(&self, b: DescId) -> u32 {
        let m = self.core.meta(b);
        let at = m.access_time.load(Ordering::Relaxed);
        if self.peek_if_too_old(b) {
            let (_t, mut l) = self.lists();
            if l.lru.make_young(b) {
                Counters::inc(&self.core.counters.made_young);
            }
            m.lru_clock.store(
                self.freed_clock.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
        } else if at == 0 {
            self.core.set_accessed(b);
        }
        at
    }

    /// Adds `b` to the LRU list (`buf_LRU_add_block`); a block put at the
    /// head records the freed-page clock.
    fn lru_add(&self, b: DescId, old: bool) {
        let (_t, mut l) = self.lists();
        let at_head = l.lru.add(b, old);
        self.core.meta(b).lru_clock.store(
            if at_head { self.freed_clock.load(Ordering::Relaxed) } else { 0 },
            Ordering::Relaxed,
        );
    }

    fn in_flight_dec(&self) {
        if self.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.in_flight_done.notify_waiters();
        }
    }

    /// Fix + latch path shared by `get` and `get_owned`. Returns a frame
    /// latched in `latch` that holds `id`.
    async fn acquire(
        self: &Arc<Self>,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> Result<Option<DescId>, DbErr> {
        debug_assert!(holds_no_pool_lock(), "L-IO: pool lock held at get");
        Counters::inc(&self.core.counters.read_requests);
        loop {
            if let Some(b) = self.lookup_fix(id) {
                let pin = Fix(&self.core, b);
                self.core.debug_assert_not_held(b);
                match self.core.latch(b, latch).await {
                    Ok(()) => {
                        drop(pin);
                        if self.core.meta(b).page_id() != Some(id) {
                            // Defensive (4.2 step 4): frame was reused.
                            self.core.release(b, latch);
                            continue;
                        }
                        if self.touch(b) == 0 {
                            self.read_ahead(id, b);
                        }
                        return Ok(Some(b));
                    }
                    // Evicted while we waited (failed read, eviction):
                    // look it up again; a miss becomes our own read.
                    Err(_) => continue,
                }
            }
            if mode == GetMode::IfInPool {
                return Ok(None);
            }
            if let Some(b) = self.miss(id, latch).await? {
                if self.touch(b) == 0 {
                    self.read_ahead(id, b);
                }
                return Ok(Some(b));
            }
        }
    }

    /// The compressed page size of `id`'s space (0: uncompressed, or the
    /// space is unknown and the read will fail).
    fn zip_size_of(&self, id: PageId) -> usize {
        self.flush.fil.space_zip_size(id.space_id).unwrap_or(0)
    }

    /// A buddy block for a compressed image of `zip_size` bytes (none for
    /// 0), taking a free frame as a new chunk if needed (1.0.6
    /// `buf_buddy_alloc` with `buf_LRU_get_free_block`).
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
        let chunk = self.alloc_frame().await?;
        Ok(Some(self.core.buddy_add_chunk_alloc(chunk, zip_size)))
    }

    /// Free a buddy block; a chunk that became empty goes back to the free
    /// list.
    fn free_zip_block(&self, block: Option<BuddyBlock>) {
        if let Some(chunk) = block.and_then(|b| self.core.buddy_free(b)) {
            self.lists().1.free.push(chunk);
            self.core.notify_free_waiters();
        }
    }

    /// Give frame `b` (X held) the compressed image of a page of a space
    /// with `zip_size` (none for 0), accounted to `block`.
    fn install_zip(
        &self,
        b: DescId,
        zip_size: usize,
        block: Option<BuddyBlock>,
    ) {
        // SAFETY: U3: the caller holds X on `b`.
        let old = unsafe { self.core.zip_install(b, zip_size, block) };
        self.free_zip_block(old);
    }

    /// Release the buddy block of frame `b`, whose page leaves the pool
    /// (X held, or the frame is unreachable).
    fn release_zip(&self, b: DescId) {
        // SAFETY: U3: the caller holds X on `b`.
        let old = unsafe { self.core.zip_take_block(b) };
        self.free_zip_block(old);
    }

    /// Pop a free frame, evicting (and flushing) if none is free.
    async fn alloc_frame(self: &Arc<Self>) -> Result<DescId, DbErr> {
        loop {
            if let Some(b) = self.lists().1.free.pop() {
                return Ok(b);
            }
            self.ensure_free(1).await?;
        }
    }

    /// Return a claimed (X-held) but unpublished frame to the free list.
    fn unclaim(&self, b: DescId) {
        self.release_zip(b);
        self.core.meta(b).reset();
        self.core.evict_word(b);
        self.lists().1.free.push(b);
        self.core.notify_free_waiters();
    }

    /// Miss (4.5): claim a frame, publish it X-latched in the hash, read it
    /// in a detached task, then latch it. `Ok(None)`: lost a race, retry
    /// the lookup.
    async fn miss(
        self: &Arc<Self>,
        id: PageId,
        latch: LatchMode,
    ) -> Result<Option<DescId>, DbErr> {
        let zip_size = self.zip_size_of(id);
        let zblock = self.zip_block(zip_size).await?;
        let b = match self.alloc_frame().await {
            Ok(b) => b,
            Err(e) => {
                self.free_zip_block(zblock);
                return Err(e);
            }
        };
        let m = self.core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        m.set_flag(F_READ_IN);
        let claimed = self.core.word(b).claim();
        assert!(claimed, "free frame {b} is not EVICTED");
        self.install_zip(b, zip_size, zblock);
        {
            let _t = OrderToken::new(LockLevel::HashShard);
            let mut map = self.shard(id).write();
            if map.contains_key(&id) {
                drop(map);
                drop(_t);
                self.unclaim(b);
                return Ok(None);
            }
            map.insert(id, b);
            // The initiator's pin: the frame cannot be evicted (except by
            // a failed read) before we latch it.
            m.fix.fetch_add(1, Ordering::AcqRel);
        }
        let pin = Fix(&self.core, b);
        self.lru_add(b, true);
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(Box::pin(read_in(self.clone(), b, id, Some(tx))));
        match rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(DbErr::IoError),
        }
        self.core.debug_assert_not_held(b);
        match self.core.latch(b, latch).await {
            Ok(()) => {
                drop(pin);
                if self.core.meta(b).page_id() != Some(id) {
                    self.core.release(b, latch);
                    return Ok(None);
                }
                Ok(Some(b))
            }
            Err(_) => Ok(None),
        }
    }

    /// Undo a published read-in: unpublish, evict (v+1, wakes everyone),
    /// free the frame. The page never becomes resident (3.3).
    fn fail_read_in(&self, b: DescId, id: PageId) {
        {
            let _t = OrderToken::new(LockLevel::HashShard);
            let mut map = self.shard(id).write();
            if map.get(&id) == Some(&b) {
                map.remove(&id);
            }
        }
        self.release_zip(b);
        self.core.meta(b).reset();
        self.core.evict_word(b);
        {
            let (_t, mut l) = self.lists();
            l.lru.remove(b);
            l.free.push(b);
        }
        self.core.notify_free_waiters();
        self.in_flight_dec();
    }

    /// Try to evict clean frame `b` (4.4). Never waits.
    fn try_evict(&self, b: DescId) -> bool {
        let m = self.core.meta(b);
        if self.core.word(b).try_lock_x() != TryLock::Acquired {
            return false;
        }
        let Some(id) = m.page_id() else {
            self.core.release(b, LatchMode::Exclusive);
            return false;
        };
        if m.oldest() != 0 || m.has_flag(F_BEING_WRITTEN | F_READ_IN) {
            self.core.release(b, LatchMode::Exclusive);
            return false;
        }
        let zblock = {
            let _t = OrderToken::new(LockLevel::HashShard);
            let mut map = self.shard(id).write();
            if m.fix.load(Ordering::Acquire) != 0 {
                drop(map);
                drop(_t);
                self.core.release(b, LatchMode::Exclusive);
                return false;
            }
            if map.get(&id) == Some(&b) {
                map.remove(&id);
            }
            // Still X: the page is unpublished, nobody else can reach it.
            m.reset();
            // SAFETY: U3: X is held until evict_word below.
            let zblock = unsafe { self.core.zip_take_block(b) };
            self.core.evict_word(b);
            zblock
        };
        let chunk = zblock.and_then(|z| self.core.buddy_free(z));
        {
            let (_t, mut l) = self.lists();
            l.lru.remove(b);
            l.free.push(b);
            l.free.extend(chunk);
        }
        self.freed_clock.fetch_add(1, Ordering::Relaxed);
        Counters::inc(&self.core.counters.evicted);
        true
    }

    /// LRU-tail candidates: `(clean, dirty)` frames that look evictable.
    fn lru_candidates(&self, want: usize) -> (Vec<DescId>, Vec<DescId>) {
        let (_t, l) = self.lists();
        let mut clean = Vec::new();
        let mut dirty = Vec::new();
        for b in l.lru.iter_from_tail() {
            let m = self.core.meta(b);
            if m.fix.load(Ordering::Relaxed) != 0
                || m.has_flag(F_BEING_WRITTEN | F_READ_IN)
            {
                continue;
            }
            let w = self.core.word(b).load();
            if !matches!(
                w.state(),
                super::word::LockState::Unlocked
                    | super::word::LockState::Marked
            ) {
                continue;
            }
            if m.oldest() == 0 {
                if clean.len() < want {
                    clean.push(b);
                }
            } else if dirty.len() < self.cfg.flush_batch {
                dirty.push(b);
            }
            if clean.len() >= want && dirty.len() >= self.cfg.flush_batch {
                break;
            }
        }
        (clean, dirty)
    }

    /// One eviction round: evict clean tail pages; if that is not enough,
    /// write a batch of dirty tail pages and evict them. Returns the
    /// number of frames freed.
    async fn evict_round(&self, want: usize) -> Result<usize, DbErr> {
        let (clean, dirty) = self.lru_candidates(want);
        let mut freed =
            clean.into_iter().filter(|&b| self.try_evict(b)).count();
        if freed < want && !dirty.is_empty() {
            self.flush.write_batch(&self.core, &dirty).await?;
            freed += dirty.into_iter().filter(|&b| self.try_evict(b)).count();
        }
        Ok(freed)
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
            // Nothing evictable: everything is latched, fixed or in I/O.
            // Wait for a guard drop or a finished batch (3.9).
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
            let recheck = self.lru_candidates(1);
            if recheck.0.is_empty()
                && recheck.1.is_empty()
                && self.free_len() < n
            {
                let wait = (deadline - now).min(Duration::from_millis(50));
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
        b: DescId,
        id: PageId,
        latch: LatchMode,
    ) -> PageGuard<'p> {
        let raw = RawGuard::new(pool, b, id, latch);
        match latch {
            LatchMode::Shared => PageGuard::Read(PageReadGuard::from_raw(raw)),
            LatchMode::Exclusive => {
                PageGuard::Write(PageWriteGuard::from_raw(raw))
            }
        }
    }

    /// `buf_page_create` (2.2): returns the X-latched frame.
    async fn create(self: &Arc<Self>, id: PageId) -> Result<DescId, DbErr> {
        debug_assert!(holds_no_pool_lock());
        loop {
            if let Some(b) = self.lookup_fix(id) {
                let pin = Fix(&self.core, b);
                self.core.debug_assert_not_held(b);
                match self.core.latch(b, LatchMode::Exclusive).await {
                    Ok(()) => {
                        drop(pin);
                        if self.core.meta(b).page_id() != Some(id) {
                            self.core.release(b, LatchMode::Exclusive);
                            continue;
                        }
                        // SAFETY: U3: X held on `b`.
                        let block = unsafe { self.core.zip_take_block(b) };
                        self.install_zip(b, self.zip_size_of(id), block);
                        self.init_created(b);
                        return Ok(b);
                    }
                    Err(_) => continue,
                }
            }
            let zip_size = self.zip_size_of(id);
            let zblock = self.zip_block(zip_size).await?;
            let b = match self.alloc_frame().await {
                Ok(b) => b,
                Err(e) => {
                    self.free_zip_block(zblock);
                    return Err(e);
                }
            };
            let m = self.core.meta(b);
            m.page_id.store(encode_page_id(id), Ordering::Release);
            assert!(
                self.core.word(b).claim(),
                "free frame {b} is not EVICTED"
            );
            self.install_zip(b, zip_size, zblock);
            {
                let _t = OrderToken::new(LockLevel::HashShard);
                let mut map = self.shard(id).write();
                if map.contains_key(&id) {
                    drop(map);
                    drop(_t);
                    self.unclaim(b);
                    continue;
                }
                map.insert(id, b);
            }
            self.lru_add(b, false);
            self.core.set_accessed(b);
            self.init_created(b);
            Counters::inc(&self.core.counters.created);
            return Ok(b);
        }
    }

    /// Initialize a created frame (X held): zero it, then FIL PREV/NEXT =
    /// FIL_NULL, type ALLOCATED, FLUSH_LSN 0 (ON_DISK.md section 2).
    fn init_created(&self, b: DescId) {
        // SAFETY: U3: the caller holds X on frame `b` and no guard exists
        // yet.
        let f = unsafe { self.core.frame_mut(b) };
        super::init_created_frame(f);
    }

    fn try_get(&self, id: PageId, latch: LatchMode) -> Option<DescId> {
        let b = {
            let _t = OrderToken::new(LockLevel::HashShard);
            let map = self.shard(id).read();
            let b = *map.get(&id)?;
            // L-TRY: only a CAS while holding L3.
            let r = if latch.is_x() {
                self.core.word(b).try_lock_x()
            } else {
                self.core.word(b).try_lock_s()
            };
            if r != TryLock::Acquired {
                return None;
            }
            b
        };
        if self.core.meta(b).page_id() != Some(id)
            || self.core.meta(b).has_flag(F_READ_IN)
        {
            self.core.release(b, latch);
            return None;
        }
        Some(b)
    }

    /// `buf_read_ahead_linear` on the first access to `id` in frame `b`
    /// (latched by the caller).
    fn read_ahead(self: &Arc<Self>, id: PageId, b: DescId) {
        if !self.core.tuning.read_ahead() {
            return;
        }
        // SAFETY: U2: the caller holds a latch on `b` until it returns
        // the guard, after this call.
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
            if self.shard(id).read().contains_key(&id) {
                continue;
            }
            let zip_size = self.zip_size_of(id);
            let zblock = if zip_size == 0 {
                None
            } else if let Some(z) = self.core.buddy_try_alloc(zip_size) {
                Some(z)
            } else {
                // No waiting here: take a free frame as a chunk or give up.
                let Some(c) = self.lists().1.free.pop() else {
                    return started;
                };
                Some(self.core.buddy_add_chunk_alloc(c, zip_size))
            };
            let Some(b) = self.lists().1.free.pop() else {
                self.free_zip_block(zblock);
                return started;
            };
            let m = self.core.meta(b);
            m.page_id.store(encode_page_id(id), Ordering::Release);
            m.set_flag(F_READ_IN);
            assert!(self.core.word(b).claim());
            self.install_zip(b, zip_size, zblock);
            {
                let _t = OrderToken::new(LockLevel::HashShard);
                let mut map = self.shard(id).write();
                if map.contains_key(&id) {
                    drop(map);
                    drop(_t);
                    self.unclaim(b);
                    continue;
                }
                map.insert(id, b);
            }
            self.lru_add(b, true);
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
                break; // everything left is latched X; caller retries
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

    async fn drop_space(&self, space: SpaceId) -> Result<(), DbErr> {
        let mut ids: Vec<PageId> = Vec::new();
        for s in self.shards.iter() {
            ids.extend(s.read().keys().filter(|id| id.space_id == space));
        }
        for id in ids {
            let Some(b) = self.lookup_fix(id) else { continue };
            let pin = Fix(&self.core, b);
            if self.core.latch(b, LatchMode::Exclusive).await.is_err() {
                continue;
            }
            drop(pin);
            let m = self.core.meta(b);
            if m.page_id() != Some(id) {
                self.core.release(b, LatchMode::Exclusive);
                continue;
            }
            // A write copied before our X may still be in flight.
            while m.has_flag(F_BEING_WRITTEN) {
                self.rt.sleep(Duration::from_millis(1)).await;
            }
            self.flush.list.discard(&self.core, b);
            let zblock = {
                let _t = OrderToken::new(LockLevel::HashShard);
                let mut map = self.shard(id).write();
                if map.get(&id) == Some(&b) {
                    map.remove(&id);
                }
                m.reset();
                // SAFETY: U3: X is held until evict_word below.
                let z = unsafe { self.core.zip_take_block(b) };
                self.core.evict_word(b);
                z
            };
            let chunk = zblock.and_then(|z| self.core.buddy_free(z));
            {
                let (_t, mut l) = self.lists();
                l.lru.remove(b);
                l.free.push(b);
                l.free.extend(chunk);
            }
            Counters::inc(&self.core.counters.evicted);
            self.core.notify_free_waiters();
        }
        Ok(())
    }

    fn flusher_done(&self) {
        self.flusher_busy.store(false, Ordering::SeqCst);
        self.flusher_idle.notify_waiters();
    }

    /// Stop the background flusher and wait until it is out of its round.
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

    fn stats(&self) -> BufPoolStats {
        let c = &self.core.counters;
        let (free, data) = {
            let (_t, l) = self.lists();
            (l.free.len(), l.lru.len())
        };
        BufPoolStats {
            pages_total: self.core.len(),
            zip_chunks: self.core.buddy_chunks(),
            pages_free: free,
            pages_data: data,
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
        for b in 0..core.len() as DescId {
            let w = core.word(b).load();
            let m = core.meta(b);
            assert!(!w.waiters() && !w.x_waiting(), "frame {b}: {w:?}");
            assert!(
                matches!(
                    w.state(),
                    super::word::LockState::Unlocked
                        | super::word::LockState::Marked
                        | super::word::LockState::Evicted
                ),
                "frame {b} latched: {w:?}"
            );
            assert_eq!(m.fix.load(Ordering::Acquire), 0, "frame {b} fixed");
            assert!(
                !m.has_flag(F_BEING_WRITTEN | F_READ_IN),
                "frame {b} in I/O"
            );
            assert_eq!(
                w.is_evicted(),
                m.page_id().is_none(),
                "frame {b} residency"
            );
        }
        let chunks = core.buddy_chunks();
        let (_t, l) = self.lists();
        assert_eq!(
            l.free.len() + l.lru.len() + chunks,
            core.len(),
            "frames leaked"
        );
        if let Err(e) = l.lru.validate() {
            panic!("LRU invalid: {e}");
        }
    }
}

/// Detached read-in task (3.3, D6). Owns the X latch of frame `b` until the
/// page is verified; on any failure, or if the task itself is dropped,
/// the page is unpublished and evicted, so it never becomes resident with
/// undefined bytes.
async fn read_in(
    inner: Arc<HashInner>,
    b: DescId,
    id: PageId,
    tx: Option<oneshot::Sender<Result<(), DbErr>>>,
) {
    struct Undo {
        inner: Arc<HashInner>,
        b: DescId,
        id: PageId,
        armed: bool,
    }
    impl Drop for Undo {
        fn drop(&mut self) {
            if self.armed {
                Counters::inc(&self.inner.core.counters.read_errors);
                self.inner.fail_read_in(self.b, self.id);
            }
        }
    }
    let mut undo = Undo { inner, b, id, armed: true };
    let inner = undo.inner.clone();
    let core = &inner.core;
    // SAFETY: U2: this task holds X on frame `b` (claimed by the miss).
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
        let buf = RawBuf::new(core.frame_ptr(b), UNIV_PAGE_SIZE);
        // SAFETY: U5: this task holds X on frame `b` (claimed by the
        // miss), so nobody else reads or writes the frame until we
        // release it; the frame memory lives as long as `inner`, which
        // this task owns. If this future is dropped mid-read,
        // `RawIoFuture::drop` waits for the operation before `undo`
        // evicts the page.
        let res = unsafe {
            inner.flush.fil.read_raw(id.space_id, id.page_no, 0, buf)
        }
        .await;
        res.and_then(|()| {
            // SAFETY: U2: X held by this task, no writer.
            let frame: &[u8; UNIV_PAGE_SIZE] =
                unsafe { core.frame(b) }.try_into().expect("page sized");
            if let Err(c) = buf_page_check(frame, inner.cfg.use_checksums) {
                error!(%id, "page failed the checksum check on read: {c}");
                return Err(DbErr::Corruption);
            }
            let space =
                mach_read_from_4(&frame[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..]);
            let page_no = mach_read_from_4(&frame[FIL_PAGE_OFFSET..]);
            if (space, page_no) != (id.space_id, id.page_no)
                && frame.iter().any(|&x| x != 0)
            {
                // 1.0.6 only warns here (buf_page_io_complete).
                warn!(%id, space, page_no, "page header names another page");
            }
            Ok(())
        })
    };
    if res.is_ok() {
        undo.armed = false;
        core.meta(b).clear_flag(F_READ_IN);
        Counters::inc(&core.counters.reads);
        match core.read_hook_for(id) {
            Some(hook) => {
                let owner: Arc<dyn CoreOwner> = inner.clone();
                let g = PageWriteGuard::from_raw(RawGuard::new(
                    PoolRef::Owned(owner),
                    b,
                    id,
                    LatchMode::Exclusive,
                ));
                hook.on_read(g).await;
            }
            None => core.release(b, LatchMode::Exclusive),
        }
        inner.in_flight_dec();
    }
    drop(undo);
    if let Some(tx) = tx {
        let _ = tx.send(res);
    }
}

impl super::rea::ReadAheadPool for HashInner {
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
        let b = *self.shard(id).read().get(&id)?;
        let m = self.core.meta(b);
        if m.has_flag(F_READ_IN) || m.page_id() != Some(id) {
            return None;
        }
        Some(m.access_time.load(Ordering::Relaxed))
    }
}

/// Background flusher (3.6): keeps free frames above the low watermark
/// and dirty pages below `max_dirty_pct`. Holds only a `Weak`, so it never
/// keeps a dropped pool alive.
async fn flusher_loop(weak: Weak<HashInner>) {
    loop {
        let (wake, interval) = {
            let Some(inner) = weak.upgrade() else { return };
            if inner.shutdown.load(Ordering::Acquire) {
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
        flusher_round(&inner).await;
        inner.flusher_done();
    }
}

async fn flusher_round(inner: &HashInner) {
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
}

// The explicit `impl Future + Send` signatures mirror the trait, so the
// `Send` bound of every future stays visible here.
#[allow(clippy::manual_async_fn)]
impl BufferPool for HashPool {
    fn get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'p>>, DbErr>> + Send + 'p
    {
        async move {
            let b = self.inner.acquire(id, latch, mode).await?;
            Ok(b.map(|b| {
                HashInner::page_guard(
                    PoolRef::Borrowed(&self.inner.core),
                    b,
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
            let b = self.inner.acquire(id, latch, mode).await?;
            Ok(b.map(|b| {
                let owner: Arc<dyn CoreOwner> = self.inner.clone();
                HashInner::page_guard(PoolRef::Owned(owner), b, id, latch)
            }))
        }
    }

    fn create<'p>(
        &'p self,
        id: PageId,
    ) -> impl Future<Output = Result<PageWriteGuard<'p>, DbErr>> + Send + 'p
    {
        async move {
            let b = self.inner.create(id).await?;
            Ok(PageWriteGuard::from_raw(RawGuard::new(
                PoolRef::Borrowed(&self.inner.core),
                b,
                id,
                LatchMode::Exclusive,
            )))
        }
    }

    fn try_get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
    ) -> Option<PageGuard<'p>> {
        let b = self.inner.try_get(id, latch)?;
        Some(HashInner::page_guard(
            PoolRef::Borrowed(&self.inner.core),
            b,
            id,
            latch,
        ))
    }

    fn peek(&self, id: PageId) -> bool {
        self.inner.shard(id).read().contains_key(&id)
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
        _space: SpaceId,
        _size_pages: u32,
    ) -> Result<(), DbErr> {
        Ok(())
    }

    fn space_extended(
        &self,
        _space: SpaceId,
        _new_size_pages: u32,
    ) -> Result<(), DbErr> {
        Ok(())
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
