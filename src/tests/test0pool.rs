//! A buffer-pool page environment for tests: data files in a temporary
//! directory, a [`Fil`], the real redo log ([`Log`], also the pool's WAL
//! hook through [`RedoWal`]), a [`BufPool`] built by [`BufPool::new`] (so
//! either implementation can be selected) and an [`MtrEnv`], bundled as a
//! [`PoolStack`] / [`PageEnv`].

use std::sync::Arc;

use crate::{
    buf::pool::{
        BufPool, BufPoolConfig, PoolDeps, PoolImpl, api::VmConfig,
        runtime::TokioRuntime, vm_ops::VmOpsKind, vm_space::VmSpaceConfig,
        wal::RedoWal,
    },
    fil::{fil0fil::Fil, fil0types::FilType},
    fsp::fsp0io::SysAutoExtend,
    innodb::innodb0types::{SpaceId, UNIV_PAGE_SIZE},
    lock::lock0lock::LockSys,
    log::{log0group::LogGroupGeometry, log0log::Log},
    mtr::{
        mtr0env::{PageEnv, PoolStack},
        mtr0mtr::{LogSink, MtrEnv},
    },
    os::os0file::{CreateMode, OsFile},
};

/// The pool implementations every pool-backed test runs under.
pub const POOL_IMPLS: [PoolImpl; 2] = [PoolImpl::Hash, PoolImpl::VmCache];

/// A pool-backed page environment and what it owns.
pub struct PoolFixture {
    /// The data and log files.
    pub dir: tempfile::TempDir,
    /// The tablespaces.
    pub fil: Arc<Fil>,
    /// The redo log.
    pub log: Arc<Log>,
    /// Pool, log sink and mini-transaction environment.
    pub stack: Arc<PoolStack>,
}

impl PoolFixture {
    /// Data files of `spaces` (`(id, pages)`, zero-filled; space 0 is the
    /// auto-extending system tablespace), a `frames`-frame pool of kind
    /// `imp` and a 2 x 4 MiB redo log. `lock_sys` is the lock system whose
    /// record locks follow the records the B-tree moves.
    pub async fn new(
        imp: PoolImpl,
        spaces: &[(SpaceId, u32)],
        frames: usize,
        lock_sys: Option<LockSys>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fil = Arc::new(Fil::new(100));
        let mut sys_size = 0;
        for &(id, pages) in spaces {
            let path = dir.path().join(format!("space{id}.ibd"));
            let f = OsFile::create(
                path.to_str().unwrap(),
                CreateMode::OsFileCreate,
            )
            .unwrap();
            f.set_size(u64::from(pages) * UNIV_PAGE_SIZE as u64).unwrap();
            assert!(fil.space_create(
                &format!("space{id}"),
                id,
                0,
                FilType::FilTablespace
            ));
            assert!(fil.node_create(
                path.to_str().unwrap(),
                pages as usize,
                id,
                false
            ));
            if id == 0 {
                sys_size = pages;
            }
        }
        let log = Arc::new(
            Log::create_in_dir(
                dir.path(),
                LogGroupGeometry::new(2, 4 << 20),
                256 * 1024,
            )
            .await
            .unwrap(),
        );
        let mut cfg = BufPoolConfig::with_frames(frames);
        cfg.pool_impl = imp;
        if imp == PoolImpl::VmCache {
            cfg.vm = VmConfig {
                space: VmSpaceConfig {
                    arena_bytes: 16 << 20,
                    reserve_bytes: 256 << 20,
                },
                ops: VmOpsKind::HeapMock,
            };
        }
        let deps = PoolDeps {
            fil: fil.clone(),
            wal: Arc::new(RedoWal(log.clone())),
            doublewrite: None,
            runtime: TokioRuntime::current(),
            background_flusher: false,
        };
        let pool = BufPool::new(cfg, deps).unwrap();
        assert_eq!(pool.is_vm(), imp == PoolImpl::VmCache);
        log.make_checkpoint_at(&pool, None, true).await.unwrap();
        let menv = MtrEnv::new(
            fil.clone(),
            (sys_size > 0).then(|| SysAutoExtend::default_for(sys_size)),
            lock_sys,
        );
        let stack =
            Arc::new(PoolStack::new(pool, LogSink::Redo(log.clone()), menv));
        PoolFixture { dir, fil, log, stack }
    }

    /// The page environment.
    pub fn env(&self) -> PageEnv {
        PageEnv::Pool(self.stack.clone())
    }
}
