//! What a new policy and a new pool take: [`Fifo`] evicts pages in the
//! order in which they came, and [`MapBackend`] finds them in one map
//! under one lock. Together they run the
//! conformance suite, except for the test of scan resistance, and is
//! plugged into the engine through [`PoolImpl::Custom`].

use std::{
    collections::{HashMap, VecDeque},
    sync::atomic::Ordering,
};

use parking_lot::Mutex;

use super::conformance::{Env, PoolFactory};
use crate::{
    buf::pool::{
        BufPool, BufPoolConfig, BufferPool, LatchMode, Pool, PoolBackend,
        PoolBuilder, PoolDeps, PoolImpl,
        backend::{Fix, Found, Place, PoolBase},
        buddy::BuddyBlock,
        core::PoolCore,
        evict::{Evictor, Victims, evictable},
        meta::{DescId, F_BEING_WRITTEN, F_READ_IN, encode_page_id},
        word::TryLock,
    },
    innodb::innodb0types::PageId,
};

/// The FIFO pool, as the engine takes it.
pub(crate) const FIFO: PoolImpl = PoolImpl::Custom(PoolBuilder {
    name: "fifo",
    build: |cfg, deps| Ok(BufPool::custom(fifo_pool(cfg, deps))),
});

/// The pages in the pool, oldest first.
#[derive(Debug)]
struct Fifo(Mutex<VecDeque<DescId>>);

impl Evictor for Fifo {
    fn new(_base: &PoolBase) -> Self {
        Self(Mutex::default())
    }

    fn insert(&self, _base: &PoolBase, b: DescId, _read_in: bool) {
        self.0.lock().push_back(b);
    }

    fn remove(&self, _base: &PoolBase, b: DescId) {
        self.0.lock().retain(|&x| x != b);
    }

    fn accessed(&self, _base: &PoolBase, _b: DescId, _first: u32) -> bool {
        false
    }

    fn victims(
        &self,
        base: &PoolBase,
        want: usize,
        _: bool,
        _: usize,
    ) -> Victims {
        let q = self.0.lock();
        let (mut clean, mut dirty): (Vec<_>, Vec<_>) = q
            .iter()
            .filter(|&&b| evictable(base, b))
            .partition(|&&b| base.core.meta(b).oldest() == 0);
        clean.truncate(want);
        dirty.truncate(base.cfg.flush_batch);
        Victims { clean, dirty }
    }

    fn check_quiescent(&self, base: &PoolBase) {
        let q = self.0.lock();
        assert!(q.iter().all(|&b| base.core.meta(b).page_id().is_some()));
    }
}

#[derive(Debug)]
struct MapBackend {
    base: PoolBase,
    map: Mutex<HashMap<PageId, DescId>>,
    fifo: Fifo,
}

fn fifo_pool(cfg: BufPoolConfig, deps: PoolDeps) -> Pool<MapBackend> {
    let flusher = deps.background_flusher;
    let core = PoolCore::new(cfg.n_frames, cfg.lot_buckets);
    let base = PoolBase::new(core, cfg, deps);
    let fifo = Fifo::new(&base);
    Pool::start(MapBackend { base, map: Mutex::default(), fifo }, flusher)
}

impl MapBackend {
    fn place(&self, b: DescId) -> Place<'_> {
        let core = &self.base.core;
        Place { b, word: core.word(b), frame: core.frame_ptr(b) }
    }

    /// Takes the page in `b` (X held) out, if `ok` holds while nobody can
    /// look it up.
    fn remove_if(&self, b: DescId, ok: impl FnOnce() -> bool) -> bool {
        let core = &self.base.core;
        {
            let mut map = self.map.lock();
            if !ok() {
                return false;
            }
            map.remove(&core.meta(b).page_id().expect("holds a page"));
        }
        self.fifo.remove(&self.base, b);
        core.meta(b).reset();
        // SAFETY: U3: X is held until evict_word below.
        let block = unsafe { core.zip_take_block(b) };
        core.evict_word(b);
        self.base.free_zip_block(block);
        self.base.push_free(b);
        true
    }

    fn try_evict(&self, b: DescId) -> bool {
        let core = &self.base.core;
        let m = core.meta(b);
        if core.try_lock(b, LatchMode::Exclusive) != TryLock::Acquired {
            return false;
        }
        let evicted = m.page_id().is_some()
            && m.oldest() == 0
            && !m.has_flag(F_BEING_WRITTEN | F_READ_IN)
            && self.remove_if(b, || {
                let ok = m.fix.load(Ordering::Acquire) == 0;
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
}

impl PoolBackend for MapBackend {
    type Evictor = Fifo;

    fn base(&self) -> &PoolBase {
        &self.base
    }

    fn evictor(&self) -> &Fifo {
        &self.fifo
    }

    fn find(&self, id: PageId) -> Option<DescId> {
        self.map.lock().get(&id).copied()
    }

    /// Pinned under the lock, so that it can't be evicted before the
    /// caller has latched it.
    fn lookup(&self, id: PageId) -> Option<Found<'_>> {
        let map = self.map.lock();
        let b = *map.get(&id)?;
        let pin = Some(Fix::new(&self.base.core, b));
        Some(Found { page: self.place(b), pin })
    }

    fn publish(
        &self,
        id: PageId,
        b: DescId,
        zip: (usize, Option<BuddyBlock>),
        read_in: bool,
    ) -> Option<Found<'_>> {
        let core = &self.base.core;
        let mut map = self.map.lock();
        if map.contains_key(&id) {
            drop(map);
            self.base.free_zip_block(zip.1);
            self.base.push_free(b);
            return None;
        }
        assert!(core.word(b).claim(), "free frame {b} is in use");
        let m = core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        if read_in {
            m.set_flag(F_READ_IN);
        }
        map.insert(id, b);
        let pin = Some(Fix::new(core, b));
        drop(map);
        self.base.install_zip(b, zip);
        self.fifo.insert(&self.base, b, read_in);
        Some(Found { page: self.place(b), pin })
    }

    fn discard(&self, b: DescId) {
        self.remove_if(b, || true);
    }

    fn evict(&self, victims: impl Iterator<Item = DescId>) -> usize {
        victims.filter(|&b| self.try_evict(b)).count()
    }

    fn check_quiescent(&self) {
        for (&id, &b) in &*self.map.lock() {
            assert_eq!(self.base.core.meta(b).page_id(), Some(id));
        }
    }
}

struct FifoFactory;

impl PoolFactory for FifoFactory {
    type P = BufPool;

    fn make(_env: &Env, mut cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        cfg.pool_impl = FIFO;
        let p = BufPool::new(cfg, deps).unwrap();
        assert!(matches!(p, BufPool::Custom(_)));
        p
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

crate::conformance_suite!(@t FifoFactory;
    hit_and_miss,
    if_in_pool_try_get_peek,
    try_read_counts_with_used,
    create_absent_and_resident,
    owned_guard_moves_to_another_task,
    concurrent_misses_read_once,
    read_errors_never_panic,
    concurrent_waiters_on_failed_read,
    a_waiter_leaves_a_page_that_is_gone,
    eviction_clean_under_pressure,
    exhaustion_times_out_then_recovers,
    flush_list_order_and_wal,
    write_flush_reopen_verify,
    no_flush_shutdown_discards,
    redirty_during_write_is_young,
    redirty_during_write_stays_dirty,
    drop_space_discards_pages,
    a_drop_goes_on_after_a_panic,
    doublewrite_area_and_restore,
    doublewrite_from_trx_sys_header,
    stress_counters_survive_eviction,
    random_cancellation_leaves_pool_consistent,
    cancelled_miss_completes_in_background,
    prefetch_reads_in_background,
    background_flusher_keeps_free_frames,
    linear_read_ahead_follows_a_scan,
    read_ahead_is_counted,
    read_ahead_in_a_full_pool,
    read_ahead_goes_last,
    read_ahead_of_scans,
    a_page_read_ahead_is_created,
    a_drop_meets_the_room_for_read_ahead,
);
