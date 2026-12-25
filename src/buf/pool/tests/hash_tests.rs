//! The conformance suite instantiated for `HashPool` (and through the
//! `BufPool` enum), plus `HashPool`-specific checks.

use std::{sync::Arc, time::Duration};

use tokio::time::timeout;

use super::conformance::{
    Env, PoolFactory, SPACE, WriteGate, bump, cfg, counter, get, pid,
};
use crate::buf::pool::{
    BufPool, BufPoolConfig, BufferPool, Eviction, HashPool, LatchMode,
    PoolDeps,
    runtime::{Sleeper, TokioRuntime},
};
use crate::fil::fil0types::FilHeader;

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
/// is changed and flushed again: the second write waits for the first.
/// Another page is written meanwhile, through the other doublewrite block.
#[tokio::test]
async fn write_of_a_cancelled_flush_ends_late() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = HashFactory::make(&env, cfg(8), deps);
    let gate = Arc::new(WriteGate::default());
    bump(&env, &p, 3).await.unwrap();
    *env.io.write_gate.lock() = Some(gate.clone());
    tokio::select! {
        biased;
        _ = p.flush_all() => panic!("the write is held back"),
        _ = gate.reached.notified() => {}
    }
    for n in [3, 4] {
        bump(&env, &p, n).await.unwrap();
    }
    let r = timeout(Duration::from_secs(1), p.flush_all()).await;
    assert!(r.is_err(), "page 3 is still being written");
    assert_eq!(p.stats().pages_dirty, 1);
    gate.open.notify_one();
    p.wait_io_idle().await;
    // The first write was that to the doublewrite block.
    let copies = [env.disk_page(0, 64).await, env.disk_page(0, 128).await];
    let of = |c: &Vec<u8>| FilHeader::of(&c[..]).page_no.get();
    assert_eq!(copies.each_ref().map(of), [3, 4]);
    p.flush_all().await.unwrap();
    assert_eq!(counter(&env.disk_page(SPACE, 3).await), 2);
    p.debug_check_quiescent();
}

/// `drop_space` is dropped while it waits for a write of page 3.
#[tokio::test]
async fn cancelled_drop_space_keeps_no_latch() {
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
    let page = get(&*p, 3, LatchMode::Exclusive);
    let r = timeout(Duration::from_secs(1), page).await;
    assert!(r.is_ok(), "page 3 stays latched");
    drop(r);
    let (r, ()) = tokio::join!(p.drop_space(SPACE), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.open.notify_one();
    });
    r.unwrap();
    assert_eq!(counter(&env.disk_page(SPACE, 3).await), 1);
    assert!(!p.peek(pid(3)));
    flush.await.unwrap().unwrap();
    p.debug_check_quiescent();
}

/// The pool of another runtime sleeps by the clock of its caller.
#[tokio::test(start_paused = true)]
async fn a_sleep_is_on_the_runtime_of_its_caller() {
    let other = tokio::runtime::Runtime::new().unwrap();
    let rt = TokioRuntime::new(other.handle().clone());
    let hour = Duration::from_secs(3600);
    timeout(2 * hour, rt.sleep(hour)).await.unwrap();
    other.shutdown_background();
    timeout(2 * hour, rt.sleep(hour)).await.unwrap();
}
