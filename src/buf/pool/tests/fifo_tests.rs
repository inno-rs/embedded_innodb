//! A pool that evicts pages in the order in which they came, written
//! against [`PoolBackend`] alone: what a new pool takes. It runs the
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
        backend::{
            Fix, Latched, PoolBase, Published, free_zip_block, install_zip,
        },
        buddy::BuddyBlock,
        core::{Counters, PoolCore},
        meta::{DescId, F_BEING_WRITTEN, F_READ_IN, encode_page_id},
        word::TryLock,
    },
    innodb::innodb0types::{DbErr, PageId},
};

/// The FIFO pool, as the engine takes it.
pub(crate) const FIFO: PoolImpl = PoolImpl::Custom(PoolBuilder {
    name: "fifo",
    build: |cfg, deps| Ok(BufPool::custom(fifo_pool(cfg, deps))),
});

#[derive(Debug, Default)]
struct Pages {
    map: HashMap<PageId, DescId>,
    /// The pages in `map`, oldest first.
    queue: VecDeque<DescId>,
    free: Vec<DescId>,
}

#[derive(Debug)]
pub(crate) struct Fifo {
    base: PoolBase,
    pages: Mutex<Pages>,
}

fn fifo_pool(cfg: BufPoolConfig, deps: PoolDeps) -> Pool<Fifo> {
    let n = cfg.n_frames;
    let flusher = deps.background_flusher;
    let core = PoolCore::new(n, cfg.lot_buckets);
    let base = PoolBase::new(core, cfg, deps);
    let free = (0..n as DescId).rev().collect();
    let pages = Mutex::new(Pages { free, ..Pages::default() });
    Pool::start(Fifo { base, pages }, flusher)
}

impl Fifo {
    fn latched(&self, b: DescId) -> Latched<'_> {
        let core = &self.base.core;
        Latched { b, word: core.word(b), frame: core.frame_ptr(b) }
    }

    /// Takes the page in `b` (X held) out, if `ok` holds while nobody can
    /// look it up.
    fn remove_if(&self, b: DescId, ok: impl FnOnce() -> bool) -> bool {
        let core = &self.base.core;
        let block = {
            let mut p = self.pages.lock();
            if !ok() {
                return false;
            }
            let id = core.meta(b).page_id().expect("holds a page");
            p.map.remove(&id);
            p.queue.retain(|&x| x != b);
            core.meta(b).reset();
            // SAFETY: U3: X is held until evict_word below.
            let block = unsafe { core.zip_take_block(b) };
            core.evict_word(b);
            block
        };
        free_zip_block(self, block);
        self.push_free(b);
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
            && self.remove_if(b, || m.fix.load(Ordering::Acquire) == 0);
        if evicted {
            Counters::inc(&core.counters.evicted);
        } else {
            core.release(b, LatchMode::Exclusive);
        }
        evicted
    }
}

impl PoolBackend for Fifo {
    fn base(&self) -> &PoolBase {
        &self.base
    }

    fn free_len(&self) -> usize {
        self.pages.lock().free.len()
    }

    fn pop_free(&self) -> Option<DescId> {
        self.pages.lock().free.pop()
    }

    fn push_free(&self, b: DescId) {
        self.pages.lock().free.push(b);
        self.base.core.notify_free_waiters();
    }

    fn find(&self, id: PageId) -> Option<DescId> {
        self.pages.lock().map.get(&id).copied()
    }

    async fn latch_resident(
        &self,
        id: PageId,
        latch: LatchMode,
    ) -> Option<Latched<'_>> {
        let core = &self.base.core;
        loop {
            // Pinned under the lock, so it can't be evicted while we wait.
            let pin = {
                let p = self.pages.lock();
                Fix::new(core, *p.map.get(&id)?)
            };
            let b = pin.desc();
            if core.latch(b, latch).await.is_ok() {
                return Some(self.latched(b));
            }
        }
    }

    fn try_get(&self, id: PageId, latch: LatchMode) -> Option<Latched<'_>> {
        let core = &self.base.core;
        let p = self.pages.lock();
        let b = *p.map.get(&id)?;
        if core.try_lock(b, latch) != TryLock::Acquired {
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
        let mut p = self.pages.lock();
        if p.map.contains_key(&id) {
            drop(p);
            free_zip_block(self, zip.1);
            self.push_free(b);
            return None;
        }
        assert!(core.word(b).claim(), "free frame {b} is in use");
        let m = core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        if read_in {
            m.set_flag(F_READ_IN);
        }
        p.map.insert(id, b);
        p.queue.push_back(b);
        let pin = Some(Fix::new(core, b));
        drop(p);
        install_zip(self, b, zip);
        Some(Published { page: self.latched(b), pin })
    }

    fn discard(&self, b: DescId) {
        self.remove_if(b, || true);
    }

    fn touch(&self, b: DescId) -> u32 {
        self.base.core.set_accessed(b)
    }

    async fn evict_round(&self, want: usize) -> Result<usize, DbErr> {
        let core = &self.base.core;
        let oldest: Vec<_> = self.pages.lock().queue.iter().copied().collect();
        let (clean, mut dirty): (Vec<_>, Vec<_>) =
            oldest.into_iter().partition(|&b| core.meta(b).oldest() == 0);
        let mut freed = 0;
        for b in clean {
            if freed < want && self.try_evict(b) {
                freed += 1;
            }
        }
        if freed < want && !dirty.is_empty() {
            dirty.truncate(self.base.cfg.flush_batch);
            self.base.flush.write_batch(core, &dirty).await?;
            freed += dirty.into_iter().filter(|&b| self.try_evict(b)).count();
        }
        Ok(freed)
    }

    fn check_quiescent(&self) {
        let p = self.pages.lock();
        let core = &self.base.core;
        assert_eq!(p.map.len(), p.queue.len());
        assert_eq!(
            p.free.len() + p.queue.len() + core.buddy_chunks(),
            core.len(),
            "frames leaked"
        );
        for (&id, &b) in &p.map {
            assert_eq!(core.meta(b).page_id(), Some(id));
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
    create_absent_and_resident,
    owned_guard_moves_to_another_task,
    concurrent_misses_read_once,
    read_errors_never_panic,
    concurrent_waiters_on_failed_read,
    eviction_clean_under_pressure,
    exhaustion_times_out_then_recovers,
    flush_list_order_and_wal,
    write_flush_reopen_verify,
    no_flush_shutdown_discards,
    redirty_during_write_stays_dirty,
    drop_space_discards_pages,
    doublewrite_area_and_restore,
    doublewrite_from_trx_sys_header,
    stress_counters_survive_eviction,
    random_cancellation_leaves_pool_consistent,
    cancelled_miss_completes_in_background,
    prefetch_reads_in_background,
    background_flusher_keeps_free_frames,
    linear_read_ahead_follows_a_scan,
);
