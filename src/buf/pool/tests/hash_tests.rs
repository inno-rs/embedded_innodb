//! The conformance suite instantiated for `HashPool` (and through the
//! `BufPool` enum), plus `HashPool`-specific checks.

use std::{sync::Arc, time::Duration};

use tokio::time::timeout;

use super::conformance::{
    Env, PoolFactory, SPACE, WriteGate, bump, cfg, counter, get,
};
use crate::buf::pool::{
    BufPool, BufPoolConfig, BufferPool, Eviction, HashPool, LatchMode,
    PoolDeps,
};

pub(crate) struct HashFactory;

impl PoolFactory for HashFactory {
    type P = HashPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> HashPool {
        HashPool::new(cfg, deps).unwrap()
    }

    async fn quiescent(p: &HashPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

pub(crate) struct EnumFactory;

impl PoolFactory for EnumFactory {
    type P = BufPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        BufPool::Hash(HashPool::new(cfg, deps).unwrap())
    }

    async fn quiescent(p: &BufPool) {
        let BufPool::Hash(h) = p else { panic!("expected the hash pool") };
        h.wait_io_idle().await;
        h.debug_check_quiescent();
    }
}

mod hash_pool {
    crate::conformance_suite!(super::HashFactory);
}

/// `HashPool` through the slot for custom pools.
pub(crate) struct CustomFactory;

impl PoolFactory for CustomFactory {
    type P = BufPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        BufPool::custom(HashPool::new(cfg, deps).unwrap())
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

mod custom_pool {
    crate::conformance_suite!(super::CustomFactory);
}

/// The hash-table pool with the clock, through the enum.
pub(crate) struct ClockFactory;

impl PoolFactory for ClockFactory {
    type P = BufPool;

    fn make(_env: &Env, mut cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        cfg.eviction = Eviction::Clock;
        let p = BufPool::new(cfg, deps).unwrap();
        assert!(matches!(p, BufPool::HashClock(_)));
        p
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

mod hash_clock_pool {
    crate::conformance_suite!(super::ClockFactory);
}

mod buf_pool_enum {
    crate::conformance_suite!(super::EnumFactory);
}

#[tokio::test]
async fn too_small_pool_is_rejected() {
    let env = Env::new();
    assert!(HashPool::new(BufPoolConfig::with_frames(1), env.deps()).is_err());
}

#[tokio::test]
async fn pool_drop_with_owned_guard_outstanding() {
    let env = Env::new();
    let p = HashPool::new(BufPoolConfig::with_frames(4), env.deps()).unwrap();
    let g = p
        .get_owned(
            super::conformance::pid(1),
            crate::buf::pool::LatchMode::Shared,
            crate::buf::pool::GetMode::Always,
        )
        .await
        .unwrap()
        .unwrap();
    drop(p); // internals stay alive through the guard's Arc
    assert_eq!(g.as_ref().len(), crate::innodb::innodb0types::UNIV_PAGE_SIZE);
    drop(g);
    let _ = Arc::new(());
}

/// The real redo log plugs in as the WAL hook: pages are written only
/// after the log is durable up to their newest modification.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redo_log_as_wal_hook() {
    use crate::{
        buf::pool::{GetMode, LatchMode, wal::RedoWal},
        log::{log0group::LogGroupGeometry, log0log::Log},
    };
    let env = Env::new();
    let logdir = tempfile::tempdir().unwrap();
    let log = Arc::new(
        Log::create_in_dir(
            logdir.path(),
            LogGroupGeometry::new(2, 1024 * 1024),
            64 * 1024,
        )
        .await
        .unwrap(),
    );
    let mut deps = env.deps();
    deps.wal = Arc::new(RedoWal(log.clone()));
    let p = HashPool::new(BufPoolConfig::with_frames(8), deps).unwrap();
    let mut g = p
        .get(super::conformance::pid(3), LatchMode::Exclusive, GetMode::Always)
        .await
        .unwrap()
        .unwrap()
        .into_write();
    g.as_mut()[300] = 7;
    // A real mtr would append its redo here; any bytes do for the test.
    let r = log.append_with(&[0u8; 40], |r| r).await.unwrap();
    p.note_modification(&mut g, r.start_lsn, r.end_lsn);
    drop(g);
    assert!(log.flushed_to_disk_lsn() < r.end_lsn);
    let rep = p.flush_list_up_to(u64::MAX, 64).await.unwrap();
    assert_eq!(rep.pages_written, 1);
    assert!(log.flushed_to_disk_lsn() >= r.end_lsn, "WAL rule");
    assert_eq!(env.disk_page(super::conformance::SPACE, 3).await[300], 7);
}

/// `lru_old_blocks_pct` on a running pool moves the midpoint, and a page
/// read from disk enters at it (`buf_LRU_add_block(.., TRUE)`).
#[tokio::test(flavor = "multi_thread")]
async fn lru_old_blocks_pct_moves_the_midpoint() {
    use crate::buf::pool::{GetMode, LatchMode};
    let env = Env::with_pages(800);
    let p =
        HashPool::new(BufPoolConfig::with_frames(700), env.deps()).unwrap();
    for n in 0..600 {
        drop(
            p.get(
                super::conformance::pid(n),
                LatchMode::Shared,
                GetMode::Always,
            )
            .await
            .unwrap(),
        );
    }
    let old_share = |p: &HashPool| {
        let l = p.debug_lru();
        l.iter().filter(|(_, old)| *old).count() * 100 / l.len()
    };
    let near = |got: usize, want: usize| got.abs_diff(want) <= 4;
    assert!(near(old_share(&p), 37), "{}", old_share(&p));
    assert_eq!(p.set_lru_old_blocks_pct(5), 5);
    assert!(near(old_share(&p), 5), "{}", old_share(&p));
    assert_eq!(p.set_lru_old_blocks_pct(95), 95);
    // At most len - 25 blocks are old.
    assert!(near(old_share(&p), 95), "{}", old_share(&p));
    p.set_lru_old_blocks_pct(37);
    // A read: at the head of the old sublist.
    drop(
        p.get(
            super::conformance::pid(700),
            LatchMode::Shared,
            GetMode::Always,
        )
        .await
        .unwrap(),
    );
    let l = p.debug_lru();
    let first_old = l.iter().position(|(_, old)| *old).unwrap();
    assert_eq!(l[first_old].0, super::conformance::pid(700));
    p.wait_io_idle().await;
    p.debug_check_quiescent();
}

/// A flush is dropped during its write of page 3, which goes on. The page
/// is changed and flushed again, and then the old write ends.
#[ignore = "the write of a cancelled flush overwrites a newer image"]
#[tokio::test]
async fn bug_write_of_cancelled_flush_ends_late() {
    let env = Env::new();
    let p = HashFactory::make(&env, cfg(8), env.deps());
    let gate = Arc::new(WriteGate::default());
    bump(&env, &p, 3).await.unwrap();
    *env.io.write_gate.lock() = Some(gate.clone());
    tokio::select! {
        biased;
        _ = p.flush_all() => panic!("the write is held back"),
        _ = gate.reached.notified() => {}
    }
    bump(&env, &p, 3).await.unwrap();
    let r = timeout(Duration::from_secs(1), p.flush_all()).await;
    // A fix may make the second flush wait for the first write.
    gate.open.notify_one();
    gate.written.notified().await;
    if r.is_err() {
        p.flush_all().await.unwrap();
    }
    assert_eq!(p.stats().pages_dirty, 0);
    // 1: the second change is lost, although the page is clean.
    assert_eq!(counter(&env.disk_page(SPACE, 3).await), 2);
}

/// `drop_space` is dropped while it waits for a write of page 3.
#[ignore = "a cancelled drop_space leaves a page X-latched"]
#[tokio::test]
async fn bug_cancelled_drop_space_keeps_a_latch() {
    let env = Env::new();
    let p = Arc::new(HashFactory::make(&env, cfg(8), env.deps()));
    let gate = Arc::new(WriteGate::default());
    bump(&env, &*p, 3).await.unwrap();
    *env.io.write_gate.lock() = Some(gate.clone());
    let p2 = p.clone();
    let flush = tokio::spawn(async move { p2.flush_all().await });
    gate.reached.notified().await;
    let drop_space = timeout(Duration::from_millis(50), p.drop_space(SPACE));
    assert!(drop_space.await.is_err(), "it waits for the write");
    gate.open.notify_one();
    flush.await.unwrap().unwrap();
    let page = get(&*p, 3, LatchMode::Exclusive);
    let r = timeout(Duration::from_secs(1), page).await;
    assert!(r.is_ok(), "page 3 stays latched");
}
