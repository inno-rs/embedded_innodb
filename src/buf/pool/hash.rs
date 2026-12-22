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
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use parking_lot::{Mutex, RwLock};

use super::{
    api::{BufPoolConfig, LatchMode},
    backend::{
        Fix, Latched, Pool, PoolBackend, PoolBase, PoolDeps, Published,
        free_zip_block, install_zip,
    },
    buddy::BuddyBlock,
    core::{Counters, PoolCore},
    lru::Lru,
    meta::{DescId, F_BEING_WRITTEN, F_READ_IN, encode_page_id},
    sync::{CachePadded, LockLevel, OrderToken},
    word::{LockState, TryLock},
};
use crate::innodb::innodb0types::{DbErr, PageId};

type Shard = CachePadded<RwLock<HashMap<PageId, DescId>>>;

#[derive(Debug)]
struct Lists {
    free: Vec<DescId>,
    lru: Lru,
}

/// [`HashPool`]'s backend: a page hash over fixed frames and the midpoint
/// LRU list.
#[derive(Debug)]
pub struct HashBackend {
    base: PoolBase,
    shards: Box<[Shard]>,
    lists: Mutex<Lists>,
    /// The LRU list's "old" flags (`bpage->old`), read on hits without
    /// the `Lists` mutex.
    old: Arc<[AtomicBool]>,
}

/// The classic hash-table buffer pool.
pub type HashPool = Pool<HashBackend>;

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
        let flusher = deps.background_flusher;
        let base = PoolBase::new(PoolCore::new(n, cfg.lot_buckets), cfg, deps);
        let mut lru = Lru::new(n);
        lru.set_old_ratio(base.core.tuning.lru_old_ratio());
        let old = lru.old_flags();
        let backend = HashBackend {
            base,
            shards: (0..n_shards)
                .map(|_| CachePadded(RwLock::new(HashMap::new())))
                .collect(),
            lists: Mutex::new(Lists {
                // Pop order: frame 0 first.
                free: (0..n as DescId).rev().collect(),
                lru,
            }),
            old,
        };
        Ok(Self::start(backend, flusher))
    }

    /// Debug: the LRU list from the most recently used block, with the
    /// "old" flags, as page ids (tests).
    pub fn debug_lru(&self) -> Vec<(PageId, bool)> {
        let (_t, l) = self.inner.lists();
        l.lru
            .iter_from_head()
            .filter_map(|b| {
                Some((
                    self.inner.base.core.meta(b).page_id()?,
                    l.lru.is_old(b),
                ))
            })
            .collect()
    }
}

impl HashBackend {
    fn shard(&self, id: PageId) -> &RwLock<HashMap<PageId, DescId>> {
        let h = encode_page_id(id).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        &self.shards[(h >> 32) as usize & (self.shards.len() - 1)].0
    }

    fn lists(&self) -> (OrderToken, parking_lot::MutexGuard<'_, Lists>) {
        let t = OrderToken::new(LockLevel::Lists);
        (t, self.lists.lock())
    }

    /// Find `id` and pin its frame (fix + 1) under the shard read lock.
    fn lookup_fix(&self, id: PageId) -> Option<Fix<'_>> {
        let _t = OrderToken::new(LockLevel::HashShard);
        let map = self.shard(id).read();
        Some(Fix::new(&self.base.core, *map.get(&id)?))
    }

    fn latched(&self, b: DescId) -> Latched<'_> {
        let core = &self.base.core;
        Latched { b, word: core.word(b), frame: core.frame_ptr(b) }
    }

    /// `buf_page_peek_if_too_old`: whether an access to `b` should move
    /// it to the head of the LRU list.
    fn peek_if_too_old(&self, b: DescId) -> bool {
        let clk = self.base.freed_clock.load(Ordering::Relaxed);
        if clk == 0 {
            // No eviction yet: the warm-up phase or an in-memory workload.
            return false;
        }
        let m = self.base.core.meta(b);
        let t = &self.base.core.tuning;
        let threshold = t.lru_old_threshold_ms();
        if threshold != 0 && self.old[b as usize].load(Ordering::Relaxed) {
            let at = m.access_time.load(Ordering::Relaxed);
            if at > 0 && self.base.core.now_ms().wrapping_sub(at) >= threshold
            {
                return true;
            }
            Counters::inc(&self.base.core.counters.not_made_young);
            return false;
        }
        // The front quarter of the young sublist (in evictions since the
        // block was last put at the head) is not moved.
        let window = self.base.core.len() as u64
            * (super::lru::BUF_LRU_OLD_RATIO_DIV - t.lru_old_ratio()) as u64
            / (super::lru::BUF_LRU_OLD_RATIO_DIV as u64 * 4);
        (clk & ((1 << 31) - 1)) > m.lru_clock.load(Ordering::Relaxed) + window
    }

    /// Adds `b` to the LRU list (`buf_LRU_add_block`); a block put at the
    /// head records the freed-page clock.
    fn lru_add(&self, b: DescId, old: bool) {
        let (_t, mut l) = self.lists();
        let at_head = l.lru.add(b, old);
        self.base.core.meta(b).lru_clock.store(
            if at_head {
                self.base.freed_clock.load(Ordering::Relaxed)
            } else {
                0
            },
            Ordering::Relaxed,
        );
    }

    /// Try to evict clean frame `b` (4.4). Never waits.
    fn try_evict(&self, b: DescId) -> bool {
        let core = &self.base.core;
        let m = core.meta(b);
        if core.word(b).try_lock_x() != TryLock::Acquired {
            return false;
        }
        if m.page_id().is_none()
            || m.oldest() != 0
            || m.has_flag(F_BEING_WRITTEN | F_READ_IN)
            || !self.unpublish_if(b, || m.fix.load(Ordering::Acquire) == 0)
        {
            core.release(b, LatchMode::Exclusive);
            return false;
        }
        self.base.freed_clock.fetch_add(1, Ordering::Relaxed);
        Counters::inc(&core.counters.evicted);
        true
    }

    /// Takes the page in frame `b` (X held) out of the hash and the LRU
    /// list and frees the frame, if `ok` holds under the shard lock: then
    /// nobody can start waiting for the page any more.
    fn unpublish_if(&self, b: DescId, ok: impl FnOnce() -> bool) -> bool {
        let core = &self.base.core;
        let m = core.meta(b);
        let id = m.page_id().expect("a published frame holds a page");
        let zblock = {
            let _t = OrderToken::new(LockLevel::HashShard);
            let mut map = self.shard(id).write();
            if !ok() {
                return false;
            }
            if map.get(&id) == Some(&b) {
                map.remove(&id);
            }
            // Still X: the page is unpublished, nobody else can reach it.
            m.reset();
            // SAFETY: U3: X is held until evict_word below.
            let zblock = unsafe { core.zip_take_block(b) };
            core.evict_word(b);
            zblock
        };
        let chunk = zblock.and_then(|z| core.buddy_free(z));
        let (_t, mut l) = self.lists();
        l.lru.remove(b);
        l.free.push(b);
        l.free.extend(chunk);
        true
    }

    /// LRU-tail candidates: `(clean, dirty)` frames that look evictable.
    fn lru_candidates(&self, want: usize) -> (Vec<DescId>, Vec<DescId>) {
        let (_t, l) = self.lists();
        let mut clean = Vec::new();
        let mut dirty = Vec::new();
        for b in l.lru.iter_from_tail() {
            let m = self.base.core.meta(b);
            if m.fix.load(Ordering::Relaxed) != 0
                || m.has_flag(F_BEING_WRITTEN | F_READ_IN)
            {
                continue;
            }
            let w = self.base.core.word(b).load();
            if !matches!(w.state(), LockState::Unlocked | LockState::Marked) {
                continue;
            }
            if m.oldest() == 0 {
                if clean.len() < want {
                    clean.push(b);
                }
            } else if dirty.len() < self.base.cfg.flush_batch {
                dirty.push(b);
            }
            if clean.len() >= want && dirty.len() >= self.base.cfg.flush_batch
            {
                break;
            }
        }
        (clean, dirty)
    }
}

impl PoolBackend for HashBackend {
    const FREE_WAIT: Duration = Duration::from_millis(50);

    fn base(&self) -> &PoolBase {
        &self.base
    }

    fn free_len(&self) -> usize {
        self.lists().1.free.len()
    }

    fn pop_free(&self) -> Option<DescId> {
        self.lists().1.free.pop()
    }

    fn push_free(&self, b: DescId) {
        self.lists().1.free.push(b);
        self.base.core.notify_free_waiters();
    }

    fn find(&self, id: PageId) -> Option<DescId> {
        self.shard(id).read().get(&id).copied()
    }

    async fn latch_resident(
        &self,
        id: PageId,
        latch: LatchMode,
    ) -> Option<Latched<'_>> {
        let core = &self.base.core;
        loop {
            let pin = self.lookup_fix(id)?;
            let b = pin.desc();
            core.debug_assert_not_held(b);
            if core.latch(b, latch).await.is_err() {
                // Evicted while we waited (failed read, eviction): look it
                // up again.
                continue;
            }
            drop(pin);
            if core.meta(b).page_id() == Some(id) {
                return Some(self.latched(b));
            }
            // Defensive (4.2 step 4): frame was reused.
            core.release(b, latch);
        }
    }

    fn try_get(&self, id: PageId, latch: LatchMode) -> Option<Latched<'_>> {
        let b = {
            let _t = OrderToken::new(LockLevel::HashShard);
            let map = self.shard(id).read();
            let b = *map.get(&id)?;
            // L-TRY: only a CAS while holding L3.
            let r = if latch.is_x() {
                self.base.core.word(b).try_lock_x()
            } else {
                self.base.core.word(b).try_lock_s()
            };
            if r != TryLock::Acquired {
                return None;
            }
            b
        };
        if self.base.core.meta(b).page_id() != Some(id)
            || self.base.core.meta(b).has_flag(F_READ_IN)
        {
            self.base.core.release(b, latch);
            return None;
        }
        Some(self.latched(b))
    }

    fn publish(
        &self,
        id: PageId,
        b: DescId,
        zip: (usize, Option<BuddyBlock>),
        read_in: bool,
    ) -> Option<Published<'_>> {
        let core = &self.base.core;
        let m = core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        if read_in {
            m.set_flag(F_READ_IN);
        }
        assert!(core.word(b).claim(), "free frame {b} is not EVICTED");
        install_zip(self, b, zip);
        let pin = {
            let _t = OrderToken::new(LockLevel::HashShard);
            let mut map = self.shard(id).write();
            if map.contains_key(&id) {
                None
            } else {
                map.insert(id, b);
                Some(Fix::new(core, b))
            }
        };
        if pin.is_none() {
            // SAFETY: U3: X is held on `b` until evict_word below.
            let block = unsafe { core.zip_take_block(b) };
            m.reset();
            core.evict_word(b);
            free_zip_block(self, block);
            self.push_free(b);
            return None;
        }
        self.lru_add(b, read_in);
        if !read_in {
            core.set_accessed(b);
        }
        Some(Published { page: self.latched(b), pin })
    }

    fn discard(&self, b: DescId) {
        self.unpublish_if(b, || true);
        self.base.core.notify_free_waiters();
    }

    /// `buf_page_set_accessed_make_young` on an access to `b` (L-HIT:
    /// called with no pool lock held). Returns the page's access time
    /// before the access (0: the first access).
    fn touch(&self, b: DescId) -> u32 {
        let m = self.base.core.meta(b);
        let at = m.access_time.load(Ordering::Relaxed);
        if self.peek_if_too_old(b) {
            let (_t, mut l) = self.lists();
            if l.lru.make_young(b) {
                Counters::inc(&self.base.core.counters.made_young);
            }
            m.lru_clock.store(
                self.base.freed_clock.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
        } else if at == 0 {
            self.base.core.set_accessed(b);
        }
        at
    }

    /// One eviction round: evict clean tail pages; if that is not enough,
    /// write a batch of dirty tail pages and evict them. Returns the
    /// number of frames freed.
    async fn evict_round(&self, want: usize) -> Result<usize, DbErr> {
        let (clean, dirty) = self.lru_candidates(want);
        let mut freed =
            clean.into_iter().filter(|&b| self.try_evict(b)).count();
        if freed < want && !dirty.is_empty() {
            self.base.flush.write_batch(&self.base.core, &dirty).await?;
            freed += dirty.into_iter().filter(|&b| self.try_evict(b)).count();
        }
        Ok(freed)
    }

    fn has_victim(&self) -> bool {
        let (clean, dirty) = self.lru_candidates(1);
        !clean.is_empty() || !dirty.is_empty()
    }

    fn set_old_ratio(&self, ratio: usize) {
        self.lists().1.lru.set_old_ratio(ratio);
    }

    fn check_quiescent(&self) {
        let core = &self.base.core;
        for b in 0..core.len() as DescId {
            let w = core.word(b).load();
            assert!(!w.waiters() && !w.x_waiting(), "frame {b}: {w:?}");
            assert!(
                matches!(
                    w.state(),
                    LockState::Unlocked
                        | LockState::Marked
                        | LockState::Evicted
                ),
                "frame {b} latched: {w:?}"
            );
            assert_eq!(
                w.is_evicted(),
                core.meta(b).page_id().is_none(),
                "frame {b} residency"
            );
        }
        let (_t, l) = self.lists();
        assert_eq!(
            l.free.len() + l.lru.len() + core.buddy_chunks(),
            core.len(),
            "frames leaked"
        );
        if let Err(e) = l.lru.validate() {
            panic!("LRU invalid: {e}");
        }
    }
}
