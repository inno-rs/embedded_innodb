//! The conformance suite instantiated for `ArrayPool` (directly, and through
//! the `BufPool` enum with either policy), a differential test against
//! `HashPool`, and checks of the entries: pins, segments, dropped spaces.

use std::{sync::Arc, time::Duration};

use super::{
    conformance::{Env, PoolFactory, SPACE, pid},
    vm_tests::{assert_same_files, workload},
};
use crate::{
    buf::pool::{
        ArrayPool, BufPool, BufPoolConfig, BufferPool, Eviction, GetMode,
        HashPool, LatchMode, PoolBackend, PoolDeps, PoolImpl,
    },
    innodb::innodb0types::{DbErr, PageId},
};

pub(crate) struct ArrayFactory;

impl PoolFactory for ArrayFactory {
    type P = ArrayPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> ArrayPool {
        ArrayPool::new(cfg, deps).unwrap()
    }

    async fn quiescent(p: &ArrayPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

mod array_pool {
    crate::conformance_suite!(super::ArrayFactory);
}

fn through_enum(
    mut cfg: BufPoolConfig,
    deps: PoolDeps,
    eviction: Eviction,
) -> BufPool {
    cfg.pool_impl = PoolImpl::Array;
    cfg.eviction = eviction;
    BufPool::new(cfg, deps).unwrap()
}

pub(crate) struct ArrayEnumFactory;

impl PoolFactory for ArrayEnumFactory {
    type P = BufPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        let p = through_enum(cfg, deps, Eviction::Auto);
        assert!(matches!(p, BufPool::Array(_)));
        p
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

mod array_pool_enum {
    crate::conformance_suite!(super::ArrayEnumFactory);
}

pub(crate) struct ArrayClockFactory;

impl PoolFactory for ArrayClockFactory {
    type P = BufPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        let p = through_enum(cfg, deps, Eviction::Clock);
        assert!(matches!(p, BufPool::ArrayClock(_)));
        p
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

mod array_clock_pool {
    crate::conformance_suite!(super::ArrayClockFactory);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn differential_hash_vs_array() {
    for seed in 1..=12u64 {
        let frames = [6, 8, 16, 64][seed as usize % 4];
        let (eh, ea) = (Env::new(), Env::new());
        let cfg = || BufPoolConfig::with_frames(frames);
        let h = HashPool::new(cfg(), eh.deps()).unwrap();
        let a = ArrayPool::new(cfg(), ea.deps()).unwrap();
        let oh = workload(&eh, &h, seed, 400).await;
        let oa = workload(&ea, &a, seed, 400).await;
        assert_eq!(oh, oa, "seed {seed}");
        ArrayFactory::quiescent(&a).await;
        assert_same_files(&eh, &ea, seed).await;
    }
}

/// Tasks latch two pages X, the lower one first, in a pool with barely
/// enough frames. Nobody waits in a circle as long as everybody waits for
/// the page they asked for; a task that waited for whatever page has moved
/// into the frame would soon close one.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn waits_only_for_the_page_it_wants() {
    const TASKS: u64 = 16;
    let env = Env::new();
    let mut cfg = BufPoolConfig::with_frames(2 * TASKS as usize + 2);
    cfg.alloc_wait = Duration::from_secs(60);
    let p = Arc::new(ArrayPool::new(cfg, env.deps()).unwrap());
    let tasks: Vec<_> = (0..TASKS)
        .map(|t| {
            let p = p.clone();
            tokio::spawn(async move {
                let mut rng = t * 7919 + 1;
                for _ in 0..3000 {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    let a = (rng % 40) as u32;
                    let b = a + 1 + (rng >> 32) as u32 % 8;
                    let get = |n| {
                        p.get(pid(n), LatchMode::Exclusive, GetMode::Always)
                    };
                    let first = get(a).await.unwrap().unwrap();
                    let second = get(b).await.unwrap().unwrap();
                    drop((first, second));
                }
            })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(60), async {
        for t in tasks {
            t.await.unwrap();
        }
    })
    .await
    .expect("deadlock");
    assert!(p.stats().pages_evicted > 0);
    ArrayFactory::quiescent(&p).await;
}

#[tokio::test]
async fn a_pinned_page_is_not_evicted() {
    let env = Env::new();
    let p = ArrayPool::new(BufPoolConfig::with_frames(8), env.deps()).unwrap();
    drop(p.get(pid(3), LatchMode::Shared, GetMode::Always).await.unwrap());
    let found = p.inner.lookup_to_wait(pid(3)).unwrap();
    let b = found.page.b;
    assert_eq!(p.inner.evict([b].into_iter()), 0);
    // It is where it was, and can be latched.
    assert_eq!(p.inner.find(pid(3)), Some(b));
    assert!(p.try_get(pid(3), LatchMode::Exclusive).is_some());
    drop(found);
    assert_eq!(p.inner.evict([b].into_iter()), 1);
    assert!(!p.peek(pid(3)));
    ArrayFactory::quiescent(&p).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn segments_grow_and_dropped_ones_are_reused() {
    let env = Env::new();
    let p =
        ArrayPool::new(BufPoolConfig::with_frames(16), env.deps()).unwrap();
    assert_eq!(p.entry_bytes(), 0);
    drop(p.get(pid(70), LatchMode::Shared, GetMode::Always).await.unwrap());
    // Segments 0 and 1: pages 0..192, 4 bytes each.
    assert_eq!(p.entry_bytes(), 192 * 4);
    p.space_added(7, 1000).unwrap();
    let bytes = p.entry_bytes();
    assert_eq!(bytes, (192 + 1984) * 4);
    p.drop_space(SPACE).await.unwrap();
    assert!(!p.peek(pid(70)));
    p.space_added(8, 192).unwrap();
    assert_eq!(p.entry_bytes(), bytes, "from the dropped space");
    ArrayFactory::quiescent(&p).await;
}

#[tokio::test]
async fn unknown_space_gets_no_entries() {
    let env = Env::new();
    let p = ArrayPool::new(BufPoolConfig::with_frames(8), env.deps()).unwrap();
    let id = PageId { space_id: 77, page_no: 3 };
    let r = p.get(id, LatchMode::Shared, GetMode::Always).await;
    assert_eq!(r.err(), Some(DbErr::TablespaceDeleted));
    assert!(p.create(id).await.is_err());
    let r = p.get(id, LatchMode::Shared, GetMode::IfInPool).await;
    assert!(r.unwrap().is_none());
    assert_eq!(p.entry_bytes(), 0);
    ArrayFactory::quiescent(&p).await;
}
