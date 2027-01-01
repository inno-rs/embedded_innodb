//! `HashPool`: the classic buffer pool (design section 4).
//!
//! ```text
//! frames:  one allocation of N frames, in huge pages if possible (PoolCore)
//! words:   [PageWord; N]                                     (PoolCore)
//! meta:    [FrameMeta; N]  (fix count, LSNs, flags, LRU clock) (PoolCore)
//! hash:    [CachePadded<RwLock<HashMap<PageId, DescId>>>; S]
//! hints:   [DescId; 2N..4N]  where a page probably is (4.2)
//! evictor: MidpointLru { SpinMutex<Lru> } or Clock
//! free:    Mutex<Vec<DescId>>                                 (PoolBase)
//! ```
//!
//! # Lock order (design 4.3; debug-checked by `sync::OrderToken`)
//!
//! ```text
//!  L0  page latches (PageWord)  - may span .await
//!  L1  log mutex                - mtr commit only (not in this module)
//!  L2  free list mutex, LRU list mutex - never both
//!  L3  page-hash shard RwLock   - at most one shard at a time
//!  L4  FlushList mutex
//!  L5  ParkingLot bucket mutex  - leaf
//! ```
//!
//! * **L-ORD** locks are taken in increasing level only.
//! * **L-TRY** while holding any of L1..L5 a page latch may only be tried.
//! * **L-IO** no L1..L5 lock is held across `.await`, I/O or a frame
//!   allocation.
//! * **L-HIT** the lookup holds only L3 (read), or nothing if the hint is
//!   right; `make_young` (L2) runs after L3 is released.
//!
//! Eviction skips frames that are fixed (someone is waiting for their
//! latch), latched, dirty, being written or being read. The fix count is
//! held only while waiting for a latch (4.2), so guards carry no pin.

use std::{
    collections::hash_map::Entry, sync::atomic::Ordering, time::Duration,
};

#[cfg(all(test, innodb_shuttle))]
use super::shuttle_tests;
use super::{
    api::{BufPoolConfig, LatchMode},
    backend::{Fix, Found, Place, Pool, PoolBackend, PoolBase, PoolDeps},
    buddy::BuddyBlock,
    core::PoolCore,
    evict::{Clock, Evictor, MidpointLru},
    meta::{DescId, F_BEING_WRITTEN, F_READ_IN, encode_page_id},
    sync::{CachePadded, LockLevel, OrderToken},
    word::{LockState, TryLock},
};
#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{
    innodb::innodb0types::{DbErr, PageId},
    ut::ut0hash::IdMap,
    ut::ut0sync::{AtomicU32, RwLock},
};

type Shard = CachePadded<RwLock<IdMap<PageId, DescId>>>;

/// A page hash over fixed frames, with the policy `E`.
#[derive(Debug)]
pub struct HashBackend<E> {
    base: PoolBase,
    shards: Box<[Shard]>,
    /// Where pages probably are, by [`Self::hint`]. A search for a page that is
    /// there changes nothing in the table, so the processors share its lines.
    /// An entry can be old: who uses it latches the frame and then looks which
    /// page it holds. Written only when a page comes in.
    hints: Box<[AtomicU32]>,
    evictor: E,
}

/// The classic hash-table buffer pool.
pub type HashPool = Pool<HashBackend<MidpointLru>>;

/// The hash-table buffer pool with the clock.
pub type HashClockPool = Pool<HashBackend<Clock>>;

impl<E: Evictor> Pool<HashBackend<E>> {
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
        let backend = HashBackend {
            evictor: E::new(&base),
            base,
            shards: (0..n_shards)
                .map(|_| CachePadded(RwLock::new(IdMap::default())))
                .collect(),
            hints: (0..2 * n.next_power_of_two())
                .map(|_| AtomicU32::new(0))
                .collect(),
        };
        Ok(Self::start(backend, flusher))
    }
}

impl HashPool {
    /// Debug: the LRU list from the most recently used block, with the
    /// "old" flags, as page ids (tests).
    pub fn debug_lru(&self) -> Vec<(PageId, bool)> {
        let core = &self.inner.base.core;
        let order = self.inner.evictor.order();
        let page = |(b, old)| Some((core.meta(b).page_id()?, old));
        order.into_iter().filter_map(page).collect()
    }
}

impl<E: Evictor> HashBackend<E> {
    fn shard(&self, id: PageId) -> &RwLock<IdMap<PageId, DescId>> {
        let h = encode_page_id(id).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        &self.shards[(h >> 32) as usize & (self.shards.len() - 1)].0
    }

    /// The entry for `id`. Pages in a row have entries in a row.
    fn hint(&self, id: PageId) -> &AtomicU32 {
        let h = id.space_id.wrapping_mul(0x9E37_79B9).wrapping_add(id.page_no);
        &self.hints[h as usize & (self.hints.len() - 1)]
    }

    /// Notes that `id` has come into frame `b`, unless the entry is that of
    /// another page that is still here: two pages that are used in turn must
    /// not write it again and again.
    fn note_hint(&self, id: PageId, b: DescId) {
        let hint = self.hint(id);
        let old = self.base.core.meta(hint.load(Ordering::Relaxed)).page_id();
        if old.is_none_or(|old| !std::ptr::eq(self.hint(old), hint)) {
            hint.store(b, Ordering::Relaxed);
        }
    }

    fn place(&self, b: DescId) -> Place<'_> {
        let core = &self.base.core;
        Place { b, word: core.word(b), frame: core.frame_ptr(b) }
    }

    /// Try to evict clean frame `b` (4.4). Never waits.
    fn try_evict(&self, b: DescId) -> bool {
        let core = &self.base.core;
        let m = core.meta(b);
        if core.word(b).try_lock_x() != TryLock::Acquired {
            return false;
        }
        let clean = m.oldest() == 0;
        #[cfg(all(test, innodb_shuttle))]
        let clean = if bug_is_planted(shuttle_tests::EVICT_DIRTY) {
            self.base.flush.list.discard(core, b);
            true
        } else {
            clean
        };
        let unpinned = || m.fix.load(Ordering::Acquire) == 0;
        #[cfg(all(test, innodb_shuttle))]
        let unpinned =
            || unpinned() || bug_is_planted(shuttle_tests::EVICT_PINNED);
        let evicted = m.page_id().is_some()
            && clean
            && !m.has_flag(F_BEING_WRITTEN | F_READ_IN)
            && self.remove_if(b, || {
                let ok = unpinned();
                if ok {
                    core.note_evicted(b);
                }
                ok
            });
        if !evicted {
            core.release(b, LatchMode::Exclusive);
        }
        evicted
    }

    /// Takes the page in frame `b` (X held) out of the pool and frees the
    /// frame, if `ok` holds under the shard lock, where nobody can start
    /// waiting for the page.
    fn remove_if(&self, b: DescId, ok: impl FnOnce() -> bool) -> bool {
        let core = &self.base.core;
        let m = core.meta(b);
        let id = m.page_id().expect("a published frame holds a page");
        {
            let _t = OrderToken::new(LockLevel::HashShard);
            let mut map = self.shard(id).write();
            if !ok() {
                return false;
            }
            if map.get(&id) == Some(&b) {
                map.remove(&id);
            }
        }
        // Nobody finds the page any more, and X is still held.
        self.evictor.remove(&self.base, b);
        m.reset();
        // SAFETY: U3: X is held until evict_word below.
        let block = unsafe { core.zip_take_block(b) };
        core.evict_word(b);
        self.base.free_zip_block(block);
        self.base.push_free(b);
        true
    }
}

impl<E: Evictor> PoolBackend for HashBackend<E> {
    type Evictor = E;

    const FREE_WAIT: Duration = Duration::from_millis(50);

    fn base(&self) -> &PoolBase {
        &self.base
    }

    fn evictor(&self) -> &E {
        &self.evictor
    }

    fn find(&self, id: PageId) -> Option<DescId> {
        self.shard(id).read().get(&id).copied()
    }

    /// By the hint, without a lock and a pin, or as
    /// [`lookup_to_wait`](Self::lookup_to_wait).
    #[inline]
    fn lookup(&self, id: PageId) -> Option<Found<'_>> {
        let b = self.hint(id).load(Ordering::Relaxed);
        if self.base.core.meta(b).page_id() == Some(id) {
            return Some(Found { page: self.place(b), pin: None });
        }
        self.lookup_to_wait(id)
    }

    /// Pins the frame (fix + 1) under the shard read lock.
    fn lookup_to_wait(&self, id: PageId) -> Option<Found<'_>> {
        let (b, pin) = {
            let _t = OrderToken::new(LockLevel::HashShard);
            let map = self.shard(id).read();
            let b = *map.get(&id)?;
            (b, Fix::new(&self.base.core, b))
        };
        Some(Found { page: self.place(b), pin: Some(pin) })
    }

    fn publish(
        &self,
        id: PageId,
        b: DescId,
        zip: (usize, Option<BuddyBlock>),
        read_in: bool,
    ) -> Option<Found<'_>> {
        let core = &self.base.core;
        let m = core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        if read_in {
            m.set_flag(F_READ_IN);
        }
        assert!(core.word(b).claim(), "free frame {b} is not EVICTED");
        self.base.install_zip(b, zip);
        let pin = {
            let _t = OrderToken::new(LockLevel::HashShard);
            let mut map = self.shard(id).write();
            match map.entry(id) {
                Entry::Occupied(_) => None,
                Entry::Vacant(e) => {
                    e.insert(b);
                    Some(Fix::new(core, b))
                }
            }
        };
        if pin.is_none() {
            // SAFETY: U3: X is held on `b` until evict_word below.
            let block = unsafe { core.zip_take_block(b) };
            m.reset();
            core.evict_word(b);
            self.base.free_zip_block(block);
            self.base.push_free(b);
            return None;
        }
        self.note_hint(id, b);
        self.evictor.insert(&self.base, b, read_in);
        if !read_in {
            core.set_accessed(b);
        }
        Some(Found { page: self.place(b), pin })
    }

    fn discard(&self, b: DescId) {
        self.remove_if(b, || true);
    }

    fn evict(&self, victims: impl Iterator<Item = DescId>) -> usize {
        victims.filter(|&b| self.try_evict(b)).count()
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
    }
}
