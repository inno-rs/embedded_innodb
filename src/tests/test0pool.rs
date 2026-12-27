//! A buffer-pool page environment for tests: data files in a temporary
//! directory, a [`Fil`], the real redo log ([`Log`], also the pool's WAL
//! hook through [`RedoWal`]), a [`BufPool`] built by [`BufPool::new`] (so
//! either implementation can be selected) and an [`MtrEnv`], bundled as a
//! [`PoolStack`] / [`PageEnv`].

use std::{path::Path, sync::Arc};

use crate::{
    buf::pool::{
        BufPool, BufPoolConfig, BufferPool, PoolDeps, PoolImpl, ShutdownFlush,
        api::VmConfig,
        dblwr::DoubleWrite,
        runtime::TokioRuntime,
        store::PoolPageStore,
        vm_ops::VmOpsKind,
        vm_space::VmSpaceConfig,
        wal::{LsnSource, NoRedo, RedoWal},
    },
    fil::{fil0fil::Fil, fil0types::FilType},
    fsp::fsp0io::SysAutoExtend,
    innodb::innodb0types::{DbErr, Lsn, SpaceId, UNIV_PAGE_SIZE},
    lock::lock0lock::LockSys,
    log::{
        log0group::LogGroupGeometry,
        log0log::Log,
        log0recovery::{
            LogFiles, RecoveryConfig, RecoveryReport,
            recv_recovery_from_checkpoint_start,
        },
    },
    mtr::{
        mtr0env::{PageEnv, PoolStack},
        mtr0mtr::{LogSink, MtrEnv},
    },
    os::{
        os0file::{CreateMode, OsFile},
        os0io::{IoBackend, default_backend},
    },
};

/// The pool implementations every pool-backed test runs under.
pub const POOL_IMPLS: [PoolImpl; 3] =
    [PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array];

/// The pool that `INNODB_POOL_IMPL` names, otherwise the hash pool. For tests
/// that run with one pool. Those with more than about 1,000 pages in a
/// tablespace need the hash pool ([`BIG_SPACE_POOL`]).
pub fn pool_from_env() -> PoolImpl {
    match std::env::var("INNODB_POOL_IMPL").as_deref() {
        Ok("vmcache" | "vm") => PoolImpl::VmCache,
        Ok("array") => PoolImpl::Array,
        Ok("hash" | "auto") | Err(_) => PoolImpl::Hash,
        Ok(other) => panic!("unknown pool {other}"),
    }
}

/// The pool for tests with a large tablespace, whatever the environment asks
/// for: the vmcache pool of a fixture has too little address space for it.
pub const BIG_SPACE_POOL: PoolImpl = PoolImpl::Hash;

/// `FIL_PAGE_FILE_FLUSH_LSN`.
const FLUSH_LSN: usize = 26;

/// The usual log buffer size of the fixtures.
const LOG_BUF: usize = 256 * 1024;

/// How a [`PoolFixture`] is built.
#[derive(Clone)]
pub struct PoolOpts {
    /// The pool implementation.
    pub imp: PoolImpl,
    /// Pool frames.
    pub frames: usize,
    /// Size of each of the two log files.
    pub log_file_size: u64,
    /// Size of the log buffer.
    pub log_buf: usize,
    /// The lock system whose record locks follow the records the B-tree
    /// moves.
    pub lock_sys: Option<LockSys>,
    /// The I/O backend of the data and log files (default: std).
    pub backend: Option<Arc<dyn IoBackend>>,
    /// The page size of the test tables' tablespace
    /// (`row0test::SPACE`), 0 if it is not compressed.
    pub zip_size: usize,
}

impl PoolOpts {
    /// `frames` frames of kind `imp`, 2 x 4 MiB of log, std I/O.
    pub fn new(imp: PoolImpl, frames: usize) -> Self {
        PoolOpts {
            imp,
            frames,
            log_file_size: 4 << 20,
            log_buf: LOG_BUF,
            lock_sys: None,
            backend: None,
            zip_size: 0,
        }
    }

    fn backend(&self) -> Arc<dyn IoBackend> {
        self.backend.clone().unwrap_or_else(default_backend)
    }

    fn config(&self) -> BufPoolConfig {
        let mut cfg = BufPoolConfig::with_frames(self.frames);
        cfg.pool_impl = self.imp;
        if self.imp == PoolImpl::VmCache {
            cfg.vm = VmConfig {
                space: VmSpaceConfig {
                    arena_bytes: 16 << 20,
                    reserve_bytes: 256 << 20,
                },
                ops: VmOpsKind::HeapMock,
            };
        }
        cfg
    }
}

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
    /// The tablespaces, in creation order.
    pub spaces: Vec<SpaceId>,
}

/// The size of a file page of a space of `zip_size` (0: uncompressed).
fn page_bytes(zip_size: usize) -> usize {
    if zip_size == 0 { UNIV_PAGE_SIZE } else { zip_size }
}

/// The space flags of a compact table with `zip_size` pages (0:
/// uncompressed, flags 0).
pub fn zip_space_flags(zip_size: usize) -> usize {
    if zip_size == 0 {
        return 0;
    }
    (((zip_size / 512).trailing_zeros() as usize) << 1) | 1
}

fn space_path(dir: &Path, id: SpaceId) -> String {
    dir.join(format!("space{id}.ibd")).to_str().unwrap().to_owned()
}

fn build_stack(
    opts: &PoolOpts,
    fil: &Arc<Fil>,
    log: &Arc<Log>,
    doublewrite: Option<[u32; 2]>,
    sys_size: u32,
) -> Arc<PoolStack> {
    let deps = PoolDeps {
        fil: fil.clone(),
        wal: Arc::new(RedoWal(log.clone())),
        doublewrite,
        runtime: TokioRuntime::current(),
        background_flusher: false,
    };
    let pool = BufPool::new(opts.config(), deps).unwrap();
    assert_eq!(pool.is_vm(), opts.imp == PoolImpl::VmCache);
    let menv = MtrEnv::new(
        fil.clone(),
        (sys_size > 0).then(|| SysAutoExtend::default_for(sys_size)),
        opts.lock_sys.clone(),
    );
    Arc::new(PoolStack::new(pool, LogSink::Redo(log.clone()), menv))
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
        let mut opts = PoolOpts::new(imp, frames);
        opts.lock_sys = lock_sys;
        Self::create(&opts, spaces).await
    }

    /// A new database: the files of `spaces` (as [`new`](Self::new)) and
    /// the log in a new directory, through `opts.backend`. Doublewrite is
    /// off until the database is reopened ([`open`](Self::open)), as
    /// before `trx_sys_create_doublewrite_buf`.
    pub async fn create(opts: &PoolOpts, spaces: &[(SpaceId, u32)]) -> Self {
        let spaces: Vec<_> =
            spaces.iter().map(|&(id, n)| (id, n, 0)).collect();
        Self::create_zip(opts, &spaces).await
    }

    /// [`create`](Self::create) with compressed tablespaces: `(id, pages,
    /// zip_size)`, `zip_size` 0 for an uncompressed space (the space
    /// flags of a compact table with that page size otherwise).
    pub async fn create_zip(
        opts: &PoolOpts,
        spaces: &[(SpaceId, u32, usize)],
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let backend = opts.backend();
        let fil = Arc::new(Fil::with_backend(
            100,
            Arc::new(crate::srv::srv0srv::Config::default()),
            backend.clone(),
        ));
        let mut sys_size = 0;
        for &(id, pages, zip_size) in spaces {
            let path = space_path(dir.path(), id);
            let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
            f.set_size(u64::from(pages) * page_bytes(zip_size) as u64)
                .unwrap();
            assert!(fil.space_create(
                &format!("space{id}"),
                id,
                zip_space_flags(zip_size),
                FilType::FilTablespace
            ));
            assert!(fil.node_create(&path, pages as usize, id, false));
            if id == 0 {
                sys_size = pages;
            }
        }
        let log = Arc::new(
            Log::create(
                &*backend,
                dir.path(),
                LogGroupGeometry::new(2, opts.log_file_size),
                opts.log_buf,
            )
            .await
            .unwrap(),
        );
        // 1.0.6 refuses to start with log files too small for the
        // checkpoint margins (`log_calc_max_ages`).
        assert!(log.ages().is_some(), "log files too small");
        let stack = build_stack(opts, &fil, &log, None, sys_size);
        log.make_checkpoint_at(&stack.pool, None, true).await.unwrap();
        PoolFixture {
            dir,
            fil,
            log,
            stack,
            spaces: spaces.iter().map(|s| s.0).collect(),
        }
    }

    /// The page environment.
    pub fn env(&self) -> PageEnv {
        PageEnv::Pool(self.stack.clone())
    }

    /// A normal shutdown: write the log and every dirty page, make a
    /// checkpoint and stamp `FIL_PAGE_FILE_FLUSH_LSN` on page 0 of the
    /// system tablespace (`logs_empty_and_mark_files_at_shutdown`).
    /// Returns the directory and the files' space list.
    pub async fn shutdown(self) -> (tempfile::TempDir, Vec<SpaceId>, Lsn) {
        let PoolFixture { dir, fil, log, stack, spaces } = self;
        log.flush_up_to(log.get_lsn()).await.unwrap();
        stack.pool.shutdown(ShutdownFlush::Normal).await.unwrap();
        crate::log::log0log::Preflush::sync_data_files(&stack.pool)
            .await
            .unwrap();
        log.make_checkpoint_at(&stack.pool, None, true).await.unwrap();
        let lsn = log.get_lsn();
        assert_eq!(log.last_checkpoint_lsn(), lsn);
        if spaces.contains(&0) {
            let mut p = fil.read(0, 0, 0, UNIV_PAGE_SIZE).await.unwrap();
            p[FLUSH_LSN..FLUSH_LSN + 8].copy_from_slice(&lsn.to_be_bytes());
            fil.write(0, 0, 0, &p).await.unwrap();
            fil.flush_file_spaces(FilType::FilTablespace).await.unwrap();
        }
        drop(stack);
        (dir, spaces, lsn)
    }

    /// Open the database in `dir` (files of `spaces`, as left by
    /// [`shutdown`](Self::shutdown) or a crash): crash recovery if the
    /// log has records after the checkpoint (doublewrite restore, redo
    /// applied through a buffer pool with [`PoolPageStore`]), then a pool
    /// of `opts` with the redo log and the doublewrite area of the trx-sys
    /// header. Returns the recovery report.
    pub async fn open(
        dir: tempfile::TempDir,
        spaces: &[SpaceId],
        opts: &PoolOpts,
    ) -> Result<(Self, RecoveryReport), DbErr> {
        let spaces: Vec<_> = spaces.iter().map(|&id| (id, 0)).collect();
        Self::open_zip(dir, &spaces, opts).await
    }

    /// [`open`](Self::open) with compressed tablespaces: `(id,
    /// zip_size)`, as given to [`create_zip`](Self::create_zip).
    pub async fn open_zip(
        dir: tempfile::TempDir,
        spaces: &[(SpaceId, usize)],
        opts: &PoolOpts,
    ) -> Result<(Self, RecoveryReport), DbErr> {
        let backend = opts.backend();
        let fil = Arc::new(Fil::with_backend(
            100,
            Arc::new(crate::srv::srv0srv::Config::default()),
            backend.clone(),
        ));
        let mut sys_size = 0;
        for &(id, zip_size) in spaces {
            let path = space_path(dir.path(), id);
            let len = std::fs::metadata(&path).unwrap().len();
            let pages = (len / page_bytes(zip_size) as u64) as u32;
            assert!(fil.space_create(
                &format!("space{id}"),
                id,
                zip_space_flags(zip_size),
                FilType::FilTablespace
            ));
            assert!(fil.node_create(&path, pages as usize, id, false));
            if id == 0 {
                sys_size = pages;
            }
        }
        let flushed = if spaces.iter().any(|s| s.0 == 0) {
            let p = fil.read(0, 0, 0, UNIV_PAGE_SIZE).await?;
            u64::from_be_bytes(p[FLUSH_LSN..FLUSH_LSN + 8].try_into().unwrap())
        } else {
            0
        };
        // Recovery through a pool of its own (no redo of its own: the
        // store writes the recovered pages through to the files).
        let report = {
            let deps = PoolDeps {
                fil: fil.clone(),
                wal: Arc::new(NoRedo::new(Arc::new(LsnSource::default()))),
                doublewrite: None,
                runtime: TokioRuntime::current(),
                background_flusher: false,
            };
            let rpool = BufPool::new(opts.config(), deps)?;
            let store = PoolPageStore::new(&rpool, fil.clone());
            let files = LogFiles::open(&*backend, dir.path(), 2).await?;
            let mut cfg = RecoveryConfig::new(opts.log_buf, flushed);
            cfg.min_flushed_lsn = flushed;
            let recovery =
                recv_recovery_from_checkpoint_start(files, &store, &cfg)
                    .await?;
            let (log, report) = recovery.finish(&store).await?;
            rpool.debug_check_quiescent();
            (log, report)
        };
        let (log, report) = report;
        let log = Arc::new(log);
        let doublewrite =
            DoubleWrite::from_trx_sys(&fil).await?.map(|d| d.blocks());
        let stack = build_stack(opts, &fil, &log, doublewrite, sys_size);
        Ok((
            PoolFixture {
                dir,
                fil,
                log,
                stack,
                spaces: spaces.iter().map(|s| s.0).collect(),
            },
            report,
        ))
    }
}
