//! The conformance suite instantiated for `HashPool` (and through the
//! `BufPool` enum), plus `HashPool`-specific checks.

use std::sync::Arc;

use super::conformance::{Env, PoolFactory};
use crate::buf::pool::{
    BufPool, BufPoolConfig, BufferPool, HashPool, PoolDeps,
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
