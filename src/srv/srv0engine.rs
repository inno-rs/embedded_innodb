//! The engine instance: everything `innobase_start_or_create` creates
//! (`srv/srv0start.c`), owned by one value, [`Srv`], and its shutdown
//! (`innobase_shutdown`).
//!
//! Startup follows 1.0.6's order:
//!
//! 1. the file format of an existing database is checked, before anything
//!    is changed in a file; then the system tablespace files are opened, or
//!    created for a new database (`open_or_create_data_files`), and their
//!    smallest and largest flushed LSN read;
//! 2. the log files are opened or created and the log started; for an
//!    existing database, crash recovery runs (doublewrite restore, log
//!    scan, apply). This port applies the log to the files before the
//!    buffer pool exists ([`super::srv0start`]);
//! 3. the file spaces ([`Fil`]: the system tablespace and the `.ibd`
//!    files under the data home), the buffer pool with the redo log as
//!    its WAL hook and doublewrite, and the mini-transaction environment;
//! 4. a new database: the system tablespace (`fsp_header_init`, insert
//!    buffer, trx sys, dictionary header, doublewrite) and a checkpoint;
//! 5. the missing rollback segments
//!    ([`rollback_segments`](SrvConfig::rollback_segments)), the
//!    transaction system from the rollback segments
//!    (`trx_sys_init_at_db_start`), the dictionary cache (`dict_boot`),
//!    the row layer;
//! 6. background work: the rollback of recovered transactions, purge and
//!    the log duties of the master thread (log sync, checkpoints).
//!
//! The dictionary steps that write or read the system tables through the
//! B-trees (SYS_FOREIGN creation, loading tables) need the row-layer
//! adapters of the dictionary ([`super::srv0dict`]).

use std::{
    collections::BTreeSet,
    ops::RangeInclusive,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;

use crate::dict::dict0mem::{
    DICT_TF_FORMAT_51, DICT_TF_FORMAT_MAX, file_format_is_known,
};
use crate::ibuf::{Ibuf, ibuf0merge::IbufBackground, ibuf0types::IbufUse};
use crate::srv::srv0dict::{RecoveryUndoer, SrvDdl};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::ut::ut0probe::probe;

/// `FILE_FORMAT_NAME_N`: a tag from this number on is garbage, and is reset.
/// 1.0.6 has 26 names ("Antelope" to "Zebra"), so 26 is garbage there. Here it
/// is refused, because databases had it while the truncated page format was in
/// work ([`crate::dict::dict0mem::FILE_FORMAT_TRUNCATED_PAGES`]).
const FILE_FORMAT_NAME_N: u32 = 27;
use crate::{
    dict::dict0adapt::DictAdapters, srv::srv0dict::AdapterTableLoader,
};
use tracing::{error, info, warn};

use crate::{
    api::RecoveryLevel,
    buf::buf0checksum::buf_page_is_corrupted,
    buf::pool::{
        BufPool, BufPoolConfig, PoolDeps, ResizeError,
        api::{BufferPool, ShutdownFlush},
        dblwr::{DblwrArea, DoubleWrite},
        runtime::TokioRuntime,
        sync::PerThread,
        wal::{LsnSource, NoRedo, RedoWal, WalFlush},
    },
    dict::{
        dict0boot::{
            DictHeaderOps, FspDictHeader, dict_boot, dict_boot_row_id,
        },
        dict0dict::DictSys,
        dict0err::DictErr,
    },
    fil::{
        fil0fil::Fil,
        fil0types::{FilHeader, FilType},
    },
    fsp::{
        fsp0fsp::{fsp_header_get_tablespace_size, fsp_header_inc_size},
        fsp0io::SysAutoExtend,
        fsp0sys::create_system_tablespace,
        fsp0types::{fsp_flags_get_zip_size, fsp_page_size},
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{DbErr, Lsn, SpaceId, UNIV_PAGE_SIZE},
    lock::lock0lock::LockSys,
    log::{
        log0log::{Log, LogBackgroundTask, Preflush, PreflushFuture},
        log0store::{FilePageStore, PageStore},
        log0types::{LOG_BLOCK_SIZE, LOG_CHECKPOINT_1, LOG_CHECKPOINT_2},
    },
    mach::mach0data::mach_read_from_4,
    mtr::{
        mtr0env::{PageEnv, PoolStack},
        mtr0mtr::{LogSink, MtrEnv},
    },
    os::{
        os0file::{CreateMode, OsError, OsErrorKind},
        os0io::{
            FlaggedBackend, IoBackend, IoFile, default_backend,
            find_ibd_files, is_lost_and_found,
        },
    },
    page::page0types::{PageWrite, set},
    row::{row0env::RowEnv, row0row::RowIdAlloc, row0types::RowTable},
    srv::{
        srv0conf::{
            MIN_BUFFER_POOL_SIZE, PAGES_PER_MB, SrvConfig, buffer_pool_pages,
        },
        srv0start::{
            SrvLogConfig, remove_new_files, srv_log_file_paths,
            srv_start_log_and_recover,
        },
    },
    trx::{
        trx0changes::Flag,
        trx0purge::{HistoryRetention, PurgeTask, TrxPurge},
        trx0sys::{
            TrxSys, TrxSysHeader, trx_sys_create_rsegs,
            trx_sys_file_format_max_write,
        },
        trx0trx::{ClientTrxSys, Trx},
        trx0types::{TrxDictOp, TrxState},
    },
};

/// `FSP_HEADER_OFFSET + FSP_SPACE_ID`.
const FSP_SPACE_ID_OFFSET: usize = 38;
/// `PAGE_ZIP_MIN_SIZE`: the smallest page of a tablespace.
const PAGE_ZIP_MIN_SIZE: usize = 1024;
/// `FSP_HEADER_OFFSET + FSP_SPACE_FLAGS`.
const FSP_SPACE_FLAGS_OFFSET: usize = 38 + 16;
/// Stands for the flushed LSN in page 0 while the engine runs without a redo
/// log. If it is still there at a start, changes may be missing, and nothing
/// can repair the files.
const IN_USE_WITHOUT_LOG: Lsn = 1;
/// The trx sys header page.
const TRX_SYS_PAGE_NO: u32 = 5;
/// Pages of the two doublewrite blocks of a new database.
const NEW_DB_DOUBLEWRITE: [u32; 2] = [64, 128];

/// A dictionary error as an engine error (the codes the internal
/// [`DbErr`] has are kept; the others become `DB_ERROR`).
pub fn dict_err(e: DictErr) -> DbErr {
    match e {
        DictErr::OutOfFileSpace | DictErr::MustGetMoreFileSpace => {
            DbErr::OutOfFileSpace
        }
        DictErr::IoError => DbErr::IoError,
        DictErr::OutOfMemory => DbErr::OutOfMemory,
        DictErr::DuplicateKey => DbErr::DuplicateKey,
        DictErr::TooBigRecord => DbErr::TooBigRecord,
        DictErr::Corruption | DictErr::DamagedPage => DbErr::Corruption,
        DictErr::TablespaceDeleted => DbErr::TablespaceDeleted,
        DictErr::Unsupported => DbErr::Unsupported,
        DictErr::RecordNotFound => DbErr::RecordNotFound,
        _ => DbErr::Error,
    }
}

/// The current `srv_io_capacity`.
fn cfg_io_capacity(srv: &Srv) -> usize {
    srv.vars.io_capacity.load(Ordering::Relaxed) as usize
}

/// `ib_shutdown_t` (`srv_fast_shutdown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrvShutdown {
    /// 0: full purge (and insert buffer merge) and a full flush.
    Normal,
    /// 1: no purge or merge; full flush.
    NoIbufMergePurge,
    /// 2: only the log is flushed; recovery runs at the next start.
    NoBufpoolFlush,
}

/// Variables that may change while the engine runs.
#[derive(Debug)]
pub struct SrvVars {
    /// `srv_file_per_table`.
    pub file_per_table: AtomicBool,
    /// `ses_rollback_on_timeout`.
    pub rollback_on_timeout: Arc<AtomicBool>,
    /// `srv_io_capacity`.
    pub io_capacity: Arc<AtomicU64>,
    /// `srv_print_verbose_log`: the startup and shutdown messages are
    /// printed.
    pub print_verbose_log: AtomicBool,
    /// `srv_innodb_status`; no effect (see [`SrvConfig::status_file`]).
    pub status_file: AtomicBool,
    /// `srv_stats_sample_pages`; no effect (see
    /// [`SrvConfig::stats_sample_pages`]).
    pub stats_sample_pages: AtomicU64,
    /// `srv_n_spin_wait_rounds`; no effect (see
    /// [`SrvConfig::sync_spin_loops`]).
    pub sync_spin_loops: AtomicU64,
    /// `srv_file_format`: the format given to `ib_startup`, or the
    /// `file_format` setting.
    pub file_format: AtomicU32,
}

impl SrvVars {
    /// The run-time variables at their startup values.
    fn new(s: &SrvStartup) -> Self {
        let c = &s.cfg;
        SrvVars {
            file_per_table: AtomicBool::new(s.file_per_table),
            rollback_on_timeout: Arc::new(AtomicBool::new(
                s.rollback_on_timeout,
            )),
            io_capacity: Arc::new(AtomicU64::new(c.io_capacity)),
            print_verbose_log: AtomicBool::new(c.print_verbose_log),
            status_file: AtomicBool::new(c.status_file),
            stats_sample_pages: AtomicU64::new(c.stats_sample_pages),
            sync_spin_loops: AtomicU64::new(c.sync_spin_loops),
            file_format: AtomicU32::new(c.file_format),
        }
    }
}

/// Counters of the status variables that no layer keeps itself.
#[derive(Debug, Default)]
pub struct SrvStats {
    /// `srv_n_rows_read`.
    pub rows_read: AtomicU64,
    /// `srv_n_rows_inserted`.
    pub rows_inserted: AtomicU64,
    /// `srv_n_rows_updated`.
    pub rows_updated: AtomicU64,
    /// `srv_n_rows_deleted`.
    pub rows_deleted: AtomicU64,
    /// Commits that wrote the log (`log_write_requests`).
    pub log_write_reqs: AtomicU64,
    /// Log flushes requested by commits.
    pub log_flushes: AtomicU64,
}

/// The settings of [`Srv::startup`] beyond the files.
#[derive(Debug, Clone)]
pub struct SrvStartup {
    /// Files, sizes and fixed settings.
    pub cfg: SrvConfig,
    /// `srv_lock_wait_timeout` in seconds.
    pub lock_wait_timeout: u64,
    /// `srv_flush_log_at_trx_commit`.
    pub flush_log_at_trx_commit: u64,
    /// `srv_file_per_table`.
    pub file_per_table: bool,
    /// `ses_rollback_on_timeout`.
    pub rollback_on_timeout: bool,
    /// `srv_max_purge_lag` (0: no limit).
    pub max_purge_lag: u64,
    /// `recv_pre_rollback_hook` (`pre_rollback_hook`): called once at
    /// startup, after the dictionary transactions are rolled back and
    /// before the temporary indexes and tables are dropped and the other
    /// recovered transactions rolled back (to set up a client comparison
    /// function, for one).
    pub pre_rollback_hook: Option<fn()>,
}

/// Background tasks stopped at shutdown.
struct Tasks {
    log: Option<LogBackgroundTask>,
    purge: Option<PurgeTask>,
    rollback: Option<tokio::task::JoinHandle<Result<(), DbErr>>>,
    ibuf: Option<IbufBackground>,
    drop: Option<DropTask>,
}

/// The part of `srv_master_thread` that drops tables in the background
/// (`ddl_drop_tables_in_background`): once a second, it frees the trees of
/// dropped tables and indexes, or deletes the files.
struct DropTask {
    stop: Arc<tokio::sync::Notify>,
    handle: tokio::task::JoinHandle<()>,
}

impl DropTask {
    fn spawn(srv: &Arc<Srv>) -> DropTask {
        let stop = Arc::new(tokio::sync::Notify::new());
        let weak = Arc::downgrade(srv);
        let s = stop.clone();
        let handle = tokio::spawn(async move {
            probe!(EngineTaskRuns { name: "drop" });
            loop {
                tokio::select! {
                    _ = s.notified() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                let Some(srv) = weak.upgrade() else { return };
                if srv.dict.has_dropped_indexes()
                    && let Err(e) = srv.free_dropped_indexes(true).await
                {
                    warn!("freeing a dropped index: {e:?}");
                }
            }
        });
        DropTask { stop, handle }
    }

    /// Stops the task between two rounds. An error if it has panicked.
    async fn stop(self) -> Result<(), DbErr> {
        self.stop.notify_one();
        self.handle.await.map_err(|_| DbErr::Panic)
    }
}

/// The [`Preflush`] of the engine's buffer pool, owned through the stack.
pub(super) struct StackPreflush(pub(super) Arc<PoolStack>);

impl Preflush for StackPreflush {
    fn oldest_modification(&self) -> Option<Lsn> {
        Preflush::oldest_modification(&self.0.pool)
    }

    fn flush_list(
        &self,
        lsn_limit: Lsn,
        sync: bool,
    ) -> PreflushFuture<'_, bool> {
        self.0.pool.flush_list(lsn_limit, sync)
    }

    fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
        self.0.pool.sync_data_files()
    }
}

/// A started engine.
pub struct Srv {
    /// The startup configuration.
    pub cfg: SrvConfig,
    /// Variables changeable at run time.
    pub vars: SrvVars,
    /// Counters for `ib_status_get_i64`.
    pub(crate) stats: PerThread<SrvStats>,
    /// File I/O.
    pub backend: Arc<dyn IoBackend>,
    /// The file spaces.
    pub fil: Arc<Fil>,
    /// The redo log.
    pub log: Arc<Log>,
    /// Buffer pool, log sink and mini-transaction environment.
    pub stack: Arc<PoolStack>,
    /// The page environment of every layer.
    pub io: PageEnv,
    /// The lock system.
    pub lock_sys: LockSys,
    /// The transaction system.
    pub trx_sys: TrxSys,
    /// The same for the transactions of clients.
    pub(crate) client_trx_sys: ClientTrxSys,
    /// The dictionary cache and latches.
    pub dict: Arc<DictSys>,
    /// The dictionary header (ids).
    pub dict_hdr: Arc<FspDictHeader>,
    /// The row layer.
    row: RowEnv,
    /// The dictionary's system table reader and tablespace operations.
    pub adapters: Arc<DictAdapters>,
    /// The insert buffer.
    pub ibuf: Arc<Ibuf>,
    /// Purge.
    pub purge: TrxPurge,
    /// Whether the database was created by this startup.
    pub created: bool,
    /// Whether the start left a dictionary transaction open. The dictionary
    /// has its changes, which the next normal start undoes: a row that is
    /// changed now would be missing in an index that comes back then. So
    /// nobody may change anything.
    pub(crate) open_dict_trx: AtomicBool,
    /// `file_format_max.id`: the highest file format known to be used,
    /// stamped in the system tablespace when it grows.
    file_format_max: tokio::sync::Mutex<u32>,
    /// The headroom kept for the row id counter (see
    /// [`Srv::new_row_id`]).
    row_id_flushed: tokio::sync::Mutex<u64>,
    /// No-WAL mode's LSN source (`None` when redo logging is on); used at
    /// shutdown to stamp the data files' flushed LSN.
    lsn_source: Option<Arc<LsnSource>>,
    /// The first data file, locked while the database is open.
    data_lock: Mutex<Option<Arc<dyn IoFile>>>,
    tasks: Mutex<Option<Tasks>>,
    shut_down: Flag,
    /// Held by [`Srv::shutdown`].
    shutting_down: tokio::sync::Mutex<()>,
}

impl Drop for Srv {
    fn drop(&mut self) {
        self.lock_sys.forget_trxs();
    }
}

impl std::fmt::Debug for Srv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Srv").field("data_home", &self.cfg.data_home).finish()
    }
}

/// The system tablespace files after [`open_or_create_data_files`].
struct DataFiles {
    create_new_db: bool,
    /// `(path, size in pages)`.
    files: Vec<(PathBuf, u32)>,
    flushed_lsn: (Lsn, Lsn),
    /// The first file, locked.
    lock: Option<Arc<dyn IoFile>>,
}

/// Whether nothing was ever written to page 0 of `file`.
async fn is_unused(file: &dyn IoFile) -> Result<bool, OsError> {
    let n = file.size().await?.min(UNIV_PAGE_SIZE as u64) as usize;
    let page = file.read_exact_at(vec![0; n], 0).await?;
    Ok(n < UNIV_PAGE_SIZE || page.iter().all(|&b| b == 0))
}

/// `file` is too small. Says what to do if a start was adding it.
async fn may_be_new(file: &dyn IoFile, i: usize) {
    if i > 0 && matches!(is_unused(file).await, Ok(true)) {
        error!(
            "if a start was cut short while it added {} to the database, \
             delete this file and start again",
            file.path().display()
        );
    }
}

/// Whether the start that created the database was cut short, so that it has no
/// data: a database gets page 0 and a checkpoint before anything else. If it was
/// ever shut down, only its log files are new, and the start that made them was
/// cut short.
pub(crate) async fn creation_was_cut(
    backend: &dyn IoBackend,
    data_file: PathBuf,
    log_file: PathBuf,
) -> Result<bool, OsError> {
    let mode = CreateMode::OsFileOpen;
    let data = backend.open(data_file, mode).await?;
    if is_unused(&*data).await? {
        return Ok(true);
    }
    let page0 = data.read_exact_at(vec![0; UNIV_PAGE_SIZE], 0).await?;
    if FilHeader::of(&page0).file_flush_lsn.get() != 0 {
        return Ok(false);
    }
    let log = backend.open(log_file, mode).await?;
    for offset in [LOG_CHECKPOINT_1, LOG_CHECKPOINT_2] {
        let block = vec![0; LOG_BLOCK_SIZE];
        let block = log.read_exact_at(block, offset as u64).await?;
        if block.iter().any(|&b| b != 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What a start has to clean up if it fails.
#[derive(Default)]
struct NewFiles {
    /// The files that it has created and that nothing depends on yet: those of
    /// a new database, or the ones added to an existing one.
    paths: Vec<PathBuf>,
    /// Keeps other engines out until they are gone.
    lock: Option<Arc<dyn IoFile>>,
    /// It may write to them.
    stack: Option<Arc<PoolStack>>,
}

impl NewFiles {
    async fn remove(self, backend: &dyn IoBackend) {
        if self.paths.is_empty() {
            return;
        }
        if let Some(stack) = &self.stack {
            // Never fails without a flush.
            let _ = stack.pool.shutdown(ShutdownFlush::NoFlush).await;
        }
        remove_new_files(backend, &self.paths).await;
    }
}

/// `os_file_lock` of the first data file. 1.0.6 locks every file; one is
/// enough to keep a second engine out. 1.0.6 waits up to 100 seconds for it
/// (`OS_FILE_OPEN_RETRY`). One second is enough for the tasks of an engine
/// that was dropped without a shutdown (see [`Fil::keep_locked`]).
async fn lock_data_file(
    file: Arc<dyn IoFile>,
) -> Result<Arc<dyn IoFile>, DbErr> {
    let mut tries = 100;
    while let Err(e) = file.try_lock().await {
        tries -= 1;
        if tries == 0 {
            error!("is the database open already, maybe elsewhere? {e}");
            return Err(DbErr::Error);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(file)
}

/// The file format id on the trx sys page. An unset tag, or garbage in it,
/// is `None` (`trx_sys_file_format_max_read`).
fn file_format_of(trx_sys_page: &[u8]) -> Result<Option<u32>, DbErr> {
    let id = TrxSysHeader::new_checked(trx_sys_page)?.file_format_id();
    Ok(id.filter(|&id| id < FILE_FORMAT_NAME_N))
}

/// Refuses a file format that this version doesn't know.
fn check_file_format(id: Option<u32>) -> Result<(), DbErr> {
    if let Some(id) = id
        && !file_format_is_known(id)
    {
        error!(
            "the system tablespace is in a file format that this version \
             doesn't support - {id}"
        );
        return Err(DbErr::Error);
    }
    Ok(())
}

/// `trx_sys_file_format_max_check`, before recovery: refuses a database in a
/// newer file format while its files are untouched. Recovery would replay
/// log on pages that this version can't read. Only the first data file is
/// read, which has the trx sys page and the doublewrite buffer.
///
/// The number is durable before the first page in the new format exists, so
/// all later versions of the trx sys page have it, and so has any mix of them,
/// a torn page. If the page is torn, the copy counts too from which recovery
/// would restore it. (That can be an old one, without the number, if the
/// doublewrite buffer was off.)
///
/// A number that is only in the log is not found here. There are no pages in
/// the new format then, and the check after recovery refuses the database.
async fn check_file_format_before_recovery(
    backend: &dyn IoBackend,
    cfg: &SrvConfig,
) -> Result<(), DbErr> {
    let path = cfg.data_file(&cfg.data_files.files[0].name);
    let file = match backend.open(path, CreateMode::OsFileOpen).await {
        Ok(file) => file,
        // A new database.
        Err(e) if e.kind == OsErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let store = FilePageStore::new();
    store.add_space(0, 0, vec![file]).await?;
    let page = store.read_page(0, TRX_SYS_PAGE_NO).await?;
    check_file_format(file_format_of(&page[..])?)?;
    if buf_page_is_corrupted(&page, cfg.checksums)
        && let Some(area) = DblwrArea::from_trx_sys_page(&page[..])?
        && let Some(copy) =
            area.newest_copy(&store, TRX_SYS_PAGE_NO, cfg.checksums).await?
    {
        check_file_format(file_format_of(&copy[..])?)?;
    }
    Ok(())
}

/// `open_or_create_data_files`: opens the system tablespace files, or
/// creates them for a new database, and reads their flushed LSNs.
async fn open_or_create_data_files(
    backend: &dyn IoBackend,
    cfg: &SrvConfig,
    new: &mut NewFiles,
) -> Result<DataFiles, DbErr> {
    let n = cfg.data_files.files.len();
    let mut create_new_db = false;
    let mut one_opened = false;
    let mut lock = None;
    let mut files = Vec::with_capacity(n);
    let (mut min_lsn, mut max_lsn) = (Lsn::MAX, 0);
    for (i, spec) in cfg.data_files.files.iter().enumerate() {
        let path = cfg.data_file(&spec.name);
        let last = i + 1 == n;
        match backend.open(path.clone(), CreateMode::OsFileCreate).await {
            Ok(file) => {
                new.paths.push(path.clone());
                if i == 0 {
                    info!(
                        "data file {} did not exist: new to be created",
                        path.display()
                    );
                    create_new_db = true;
                    lock = Some(lock_data_file(file.clone()).await?);
                    new.lock.clone_from(&lock);
                } else if one_opened {
                    info!(
                        "data file {} did not exist: new to be created \
                         (added to the system tablespace)",
                        path.display()
                    );
                }
                info!(
                    "setting file {} size to {} MB",
                    path.display(),
                    spec.size / PAGES_PER_MB
                );
                file.set_len(u64::from(spec.size) * UNIV_PAGE_SIZE as u64)
                    .await?;
                file.fsync().await?;
                files.push((path, spec.size));
            }
            Err(e) if e.kind == OsErrorKind::AlreadyExists => {
                if create_new_db {
                    error!(
                        "data file {} exists, but the first data file had to \
                         be created: cannot create a new database over old \
                         data files",
                        path.display()
                    );
                    return Err(DbErr::Error);
                }
                let file =
                    backend.open(path.clone(), CreateMode::OsFileOpen).await?;
                if i == 0 {
                    lock = Some(lock_data_file(file.clone()).await?);
                    new.lock.clone_from(&lock);
                }
                let bytes = file.size().await?;
                let pages = (bytes / UNIV_PAGE_SIZE as u64) as u32;
                let size = if last && cfg.data_files.autoextend {
                    let rounded = pages / PAGES_PER_MB * PAGES_PER_MB;
                    if rounded < spec.size {
                        error!(
                            "auto-extending data file {} is of a smaller size \
                             {} pages than specified ({} pages)",
                            path.display(),
                            rounded,
                            spec.size
                        );
                        may_be_new(&*file, i).await;
                        return Err(DbErr::Error);
                    }
                    rounded
                } else {
                    if pages != spec.size {
                        error!(
                            "data file {} is of a different size {} pages than \
                             specified ({} pages)",
                            path.display(),
                            pages,
                            spec.size
                        );
                        if pages < spec.size {
                            may_be_new(&*file, i).await;
                        }
                        return Err(DbErr::Error);
                    }
                    pages
                };
                let page0 =
                    file.read_exact_at(vec![0u8; UNIV_PAGE_SIZE], 0).await?;
                let lsn = FilHeader::of(&page0).file_flush_lsn.get();
                if i == 0 && lsn == IN_USE_WITHOUT_LOG {
                    error!(
                        "the engine ran without a redo log and was not shut \
                         down normally, so changes can be missing or half \
                         done. Restore a backup, or start with \
                         force_recovery=6 to save what \
                         is left"
                    );
                    if !cfg.forces(RecoveryLevel::NoLogRedo) {
                        return Err(DbErr::Corruption);
                    }
                }
                min_lsn = min_lsn.min(lsn);
                max_lsn = max_lsn.max(lsn);
                one_opened = true;
                files.push((path, size));
            }
            Err(e) => {
                error!(
                    "cannot open or create data file {}: {e}",
                    path.display()
                );
                return Err(e.into());
            }
        }
    }
    // The names of the data files, and of the databases and their tables. An
    // engine that was killed may have changed them, and not have come to the
    // sync. If a directory can't be read, the start fails, and the log names
    // it.
    let home = cfg.data_dir();
    let mut dirs = BTreeSet::from([home.clone()]);
    dirs.extend(files.iter().filter_map(|f| f.0.parent().map(Into::into)));
    let skip_unreadable = create_new_db || cfg.force_recovery > 0;
    let unreadable = |e: OsError| {
        error!("cannot look for tablespaces: {e}");
        DbErr::IoError
    };
    let entries = backend.read_dir(home.clone()).await.map_err(unreadable)?;
    for (path, is_dir) in entries {
        if !is_dir {
            continue;
        }
        match backend.read_dir(path.clone()).await {
            Ok(_) => _ = dirs.insert(path),
            Err(_) if skip_unreadable || is_lost_and_found(&path) => {}
            Err(e) => return Err(unreadable(e)),
        }
    }
    for dir in dirs {
        backend.sync_dir(dir).await?;
    }
    let flushed_lsn = if one_opened { (min_lsn, max_lsn) } else { (0, 0) };
    Ok(DataFiles { create_new_db, files, flushed_lsn, lock })
}

/// Raises the size in the header of the system tablespace to `pages`, the
/// size of its data files, if it is lower. Then a data file has been added,
/// or a power failure has cut an extension. The new pages are above the free
/// limit, so nobody reads them before they are initialised.
///
/// 1.0.6 adds the size of the files that this start has created. If that
/// start is cut, the next one finds the files and never uses them.
async fn use_new_data_files(io: &PageEnv, pages: u32) -> Result<(), DbErr> {
    let mut m = io.mtr().await?;
    let size = waiting(&mut m, fsp_header_get_tablespace_size).await?;
    if size < pages {
        info!("the system tablespace grows from {size} to {pages} pages");
        waiting(&mut m, |io| fsp_header_inc_size(io, 0, pages - size)).await?;
    }
    m.commit().await
}

/// The `.ibd` files of `data_dir` (`find_ibd_files`), with their space ids
/// (`fil_load_single_table_tablespaces`).
///
/// A file that can't be read is an error, as in 1.0.6. The engine would take
/// its tablespace for a dropped one, and throw away the buffered entries and
/// the undo records. With `force` it is left out, and the second result is
/// `true`: see [`Fil::set_files_unread`].
async fn find_single_table_spaces(
    backend: &dyn IoBackend,
    data_dir: &std::path::Path,
    new_db: bool,
    force: bool,
) -> Result<(Vec<(PathBuf, SpaceId, u32, usize)>, bool), DbErr> {
    let mut unread = false;
    let mut failed = |e: OsError| {
        if force {
            warn!("going on without some tablespace: {e}");
            unread = true;
            return Ok(());
        }
        error!("cannot look for tablespaces: {e}");
        Err(DbErr::IoError)
    };
    let paths = find_ibd_files(backend, data_dir, new_db).await;
    let paths = match paths {
        Ok(paths) => paths,
        Err(e) => {
            failed(e)?;
            find_ibd_files(backend, data_dir, true).await?
        }
    };
    let mut out = Vec::new();
    for p in paths {
        let read = async {
            let file = backend.open(p.clone(), CreateMode::OsFileOpen).await?;
            let bytes = file.size().await?;
            let len = PAGE_ZIP_MIN_SIZE.min(bytes as usize);
            let page = file.read_exact_at(vec![0u8; len], 0).await?;
            Ok((bytes, page))
        };
        let (bytes, page) = match read.await {
            Ok(r) => r,
            Err(e) => {
                failed(e)?;
                continue;
            }
        };
        // The space id and flags are in the first bytes of page 0, which
        // is only zip_size bytes in a compressed space (a new 1K or 2K one
        // is smaller than UNIV_PAGE_SIZE).
        if page.len() < PAGE_ZIP_MIN_SIZE {
            warn!("{} is too small to be a tablespace; ignored", p.display());
            continue;
        }
        let space = mach_read_from_4(&page[FSP_SPACE_ID_OFFSET..]);
        if space == 0 || space == u32::MAX {
            warn!("{} has an invalid space id {space}; ignored", p.display());
            continue;
        }
        let flags = mach_read_from_4(&page[FSP_SPACE_FLAGS_OFFSET..]);
        let Ok(zip_size) = fsp_flags_get_zip_size(flags) else {
            warn!("{} has invalid flags {flags:#x}; ignored", p.display());
            continue;
        };
        // fil_node_open_file: the size of a compressed space is counted
        // in compressed pages.
        let pages = (bytes / fsp_page_size(zip_size) as u64) as usize;
        out.push((p, space, flags, pages));
    }
    Ok((out, unread))
}

impl Srv {
    /// `innobase_start_or_create`.
    pub async fn startup(s: SrvStartup) -> Result<Arc<Srv>, DbErr> {
        Self::startup_with_backend(s, default_backend()).await
    }

    /// [`Srv::startup`] doing its file I/O through `backend`.
    pub async fn startup_with_backend(
        s: SrvStartup,
        backend: Arc<dyn IoBackend>,
    ) -> Result<Arc<Srv>, DbErr> {
        let mut new = NewFiles::default();
        let data = s.cfg.data_files.files.iter();
        let mut files: Vec<_> =
            data.map(|f| s.cfg.data_file(&f.name)).collect();
        let n_data = files.len();
        let logs = 0..s.cfg.n_log_files;
        files.extend(
            logs.map(|i| s.cfg.log_dir.join(format!("ib_logfile{i}"))),
        );
        let r = Self::start(s, backend.clone(), &mut new).await;
        if r.is_err() && new.lock.is_some() {
            new.remove(&*backend).await;
            let (data, log) = (files[0].clone(), files[n_data].clone());
            if let Ok(true) = creation_was_cut(&*backend, data, log).await {
                error!(
                    "the start that created this database was cut short. If \
                     the database has never worked, delete what there is of \
                     these files and start again: {files:?}"
                );
            }
        }
        r
    }

    async fn start(
        s: SrvStartup,
        backend: Arc<dyn IoBackend>,
        new: &mut NewFiles,
    ) -> Result<Arc<Srv>, DbErr> {
        let vars = SrvVars::new(&s);
        let mut cfg = s.cfg;
        // `innodb_flush_method`: O_SYNC log files, uncached data files.
        let log_backend = FlaggedBackend::wrap(
            backend.clone(),
            cfg.flush_method.log_open_flags(),
        );
        let data_backend = FlaggedBackend::wrap(
            backend.clone(),
            cfg.flush_method.data_open_flags(),
        );
        let data_dir = cfg.data_dir();
        if backend.read_dir(data_dir.clone()).await.is_err() {
            error!(
                "data home directory {} does not exist",
                data_dir.display()
            );
            return Err(DbErr::Error);
        }
        check_file_format_before_recovery(&*backend, &cfg).await?;
        // 1. The system tablespace files.
        let data = open_or_create_data_files(&*backend, &cfg, new).await?;
        if data.create_new_db {
            // There is nothing to recover.
            cfg.force_recovery = 0;
        }
        if cfg.forces(RecoveryLevel::IgnoreCorrupt) {
            warn!("force_recovery is set to {}", cfg.force_recovery);
        }
        // Nothing is written then, neither to the log nor to the data files.
        let no_log = cfg.forces(RecoveryLevel::NoLogRedo);
        let may_change = !cfg.forces(RecoveryLevel::NoIbufMerge);
        // 2. The log, and crash recovery.
        let log_cfg = SrvLogConfig {
            log_dir: cfg.log_dir.clone(),
            n_files: cfg.n_log_files,
            file_size: cfg.log_file_size,
            buf_size: cfg.log_buffer_size,
            use_checksums: cfg.checksums,
            recovery_memory: (cfg.buf_pool_size as usize).max(8 << 20),
            force_recovery: cfg.force_recovery,
        };
        let (log, report) = {
            let store = if data.create_new_db || no_log {
                FilePageStore::new()
            } else {
                let names: Vec<&str> = cfg
                    .data_files
                    .files
                    .iter()
                    .map(|f| f.name.as_str())
                    .collect();
                FilePageStore::open_dir_or_skip(
                    &*backend,
                    &data_dir,
                    &names,
                    cfg.force_recovery > 0,
                )
                .await?
            };
            let r = srv_start_log_and_recover(
                &*log_backend,
                &log_cfg,
                data.create_new_db,
                &store,
                data.flushed_lsn,
            )
            .await?;
            if data.create_new_db {
                new.paths.extend(srv_log_file_paths(&log_cfg));
            }
            store.flush().await?;
            r
        };
        if let Some(r) = &report
            && r.needed_recovery
        {
            info!(
                "crash recovery from checkpoint {} to {}: {} pages applied",
                r.checkpoint_lsn, r.recovered_lsn, r.n_pages_applied
            );
        }
        log.set_flush_method(cfg.flush_method);
        if let Some(lock) = &data.lock {
            log.keep_locked(lock.clone());
        }
        let log = Arc::new(log);

        // 3. File spaces, buffer pool, mini-transaction environment.
        let fil_cfg = crate::srv::srv0srv::Config {
            data_home: cfg.data_home.clone(),
            ..Default::default()
        };
        let fil = Arc::new(Fil::with_backend(
            cfg.open_files,
            Arc::new(fil_cfg),
            data_backend,
        ));
        if let Some(lock) = &data.lock {
            fil.keep_locked(lock.clone());
        }
        if let Some(r) = &report {
            fil.set_max_space_id_if_bigger(r.max_space_id);
        }
        let sys_name = data.files[0].0.display().to_string();
        if !fil.space_create(&sys_name, 0, 0, FilType::FilTablespace) {
            return Err(DbErr::Error);
        }
        let mut sys_size = 0u32;
        for (path, size) in &data.files {
            let p = path.display().to_string();
            if !fil.node_create(&p, *size as usize, 0, false) {
                return Err(DbErr::Error);
            }
            sys_size += size;
        }
        let mut ibd_spaces = Vec::new();
        let (found, files_unread) = find_single_table_spaces(
            &*backend,
            &data_dir,
            data.create_new_db,
            cfg.force_recovery > 0,
        )
        .await?;
        if files_unread {
            warn!(
                "until all files can be read, nothing is purged and no \
                 recovered transaction is rolled back"
            );
            fil.set_files_unread();
        }
        for (path, space, flags, pages) in found {
            let p = path.display().to_string();
            if fil.space_get_by_id(space).is_some() {
                warn!(
                    "{p} has the space id {space} of another tablespace; ignored"
                );
                continue;
            }
            fil.set_max_space_id_if_bigger(space);
            if fil.space_create(
                &p,
                space,
                flags as usize,
                FilType::FilTablespace,
            ) && fil.node_create(&p, pages, space, false)
            {
                ibd_spaces.push((space, pages));
            }
        }
        let doublewrite = if !cfg.doublewrite {
            None
        } else if data.create_new_db {
            Some(NEW_DB_DOUBLEWRITE)
        } else {
            DoubleWrite::from_trx_sys(&fil).await?.map(|d| d.blocks())
        };
        let n_frames = buffer_pool_pages(cfg.buf_pool_size).max(64);
        let mut pcfg = BufPoolConfig::with_frames(n_frames);
        if let Some(max) = cfg.buf_pool_size_max {
            pcfg.max_frames = buffer_pool_pages(max).max(n_frames);
        }
        pcfg.min_frames = buffer_pool_pages(MIN_BUFFER_POOL_SIZE);
        // A process has room for 127 arenas of the normal size, and the tests
        // leave more dead engines behind. The next one would get a hash pool.
        #[cfg(test)]
        {
            pcfg.vm.space.arena_bytes = 16 << 30;
        }
        pcfg.use_checksums = cfg.checksums;
        pcfg.read_damaged = cfg.forces(RecoveryLevel::IgnoreCorrupt);
        pcfg.max_dirty_pct = cfg.max_dirty_pages_pct.max(1);
        pcfg.lru_old_blocks_pct = cfg.lru_old_blocks_pct as usize;
        pcfg.lru_old_threshold_ms =
            cfg.lru_block_access_recency.min(u64::from(u32::MAX)) as u32;
        pcfg.pool_impl = cfg.pool_impl;
        pcfg.read_ahead = cfg.read_ahead;
        pcfg.scan_pages = cfg.scan_pages;
        pcfg.eviction = cfg.pool_eviction;
        // No-WAL mode (redo_log off): page writes are not logged, so LSNs
        // come from an in-memory counter that begins where the log ends, or at
        // the data files' flushed LSN. (Older versions left the log behind
        // that.) No crash recovery; only a coordinated shutdown is safe.
        let without_log = !cfg.redo_log || no_log;
        let lsn_source: Option<Arc<LsnSource>> = without_log.then(|| {
            let lsn = log.get_lsn().max(data.flushed_lsn.1);
            Arc::new(LsnSource::new(lsn))
        });
        let wal: Arc<dyn WalFlush> = match &lsn_source {
            Some(s) => Arc::new(NoRedo::new(s.clone())),
            None => Arc::new(RedoWal(log.clone())),
        };
        let deps = PoolDeps {
            fil: fil.clone(),
            wal,
            doublewrite,
            runtime: TokioRuntime::current(),
            background_flusher: !no_log,
        };
        let pool = BufPool::new(pcfg, deps)?;
        for (space, pages) in ibd_spaces {
            pool.space_added(space, pages as u32)?;
        }
        let last_size = data.files.last().map_or(0, |f| f.1);
        let autoextend = cfg.data_files.autoextend.then_some(SysAutoExtend {
            increment: cfg.autoextend_increment,
            last_file_size_max: cfg.data_files.max_last,
            last_file_size: last_size,
        });
        let lock_sys = LockSys::with_lock_wait_timeout(Some(
            Duration::from_secs(s.lock_wait_timeout),
        ));
        let menv =
            MtrEnv::new(fil.clone(), autoextend, Some(lock_sys.clone()));
        let log_sink = match &lsn_source {
            Some(s) => LogSink::NoRedo(s.clone()),
            None => LogSink::Redo(log.clone()),
        };
        let stack = Arc::new(PoolStack::new(pool, log_sink, menv));
        new.stack = Some(stack.clone());
        let io = PageEnv::Pool(stack.clone());

        // 4. A new database: the system tablespace.
        if data.create_new_db {
            info!("creating the system tablespace ({sys_size} pages)");
            let create = io.step(|m| {
                create_system_tablespace(m, sys_size)?;
                if !cfg.redo_log {
                    let mut p = m.try_page_mut(0, 0)?;
                    set!(p, FilHeader, file_flush_lsn, IN_USE_WITHOUT_LOG);
                }
                Ok(())
            });
            create.await?;
            log.make_checkpoint_at(&stack.pool, None, true).await?;
        } else if !cfg.redo_log && !no_log {
            // The file gets the mark before its first change: if this start
            // fails before that, the files are as they were.
            fil.mark_first_change(IN_USE_WITHOUT_LOG).await;
            if cfg.force_recovery == 0 {
                // A later write of page 0 from the pool keeps the mark.
                let mut m = io.mtr().await?;
                let mut p = m.page_mut(0, 0).await?;
                set!(p, FilHeader, file_flush_lsn, IN_USE_WITHOUT_LOG);
                m.commit().await?;
            } else {
                // The page can be damaged, and a write from the pool would
                // give it a good checksum. It isn't in the pool yet.
                fil.before_change().await?;
            }
        }
        if !data.create_new_db {
            // From here on the database can depend on an added file.
            new.paths.clear();
        }
        // Not with force_recovery, where page 0 can be damaged.
        if !data.create_new_db && cfg.force_recovery == 0 {
            use_new_data_files(&io, sys_size).await?;
        }
        // The insert buffer (`ibuf_init_at_db_start`): its tree exists
        // now. Nothing is buffered or merged until merges are enabled
        // below (`recv_no_ibuf_operations`).
        let ibuf = if may_change {
            Ibuf::init_at_db_start(&stack, IbufUse::Insert).await?
        } else {
            Ibuf::unread(&stack, IbufUse::Insert)
        };
        ibuf.set_force_recovery(cfg.force_recovery as usize);
        ibuf.install()?;
        // trx_sys_file_format_init, then for an existing database
        // trx_sys_file_format_max_check(DICT_TF_FORMAT_MAX) and
        // trx_sys_file_format_tag_init. The check before recovery, as in
        // 1.0.6, is what protects the files. This one is for a number that
        // was only in the log. A new database keeps its tag unset until a
        // table of a newer format is created.
        let file_format = cfg.file_format;
        let file_format_max = if data.create_new_db {
            DICT_TF_FORMAT_51
        } else {
            let read = io.step(|m| {
                let p = m.try_page(0, TRX_SYS_PAGE_NO)?;
                // trx_sys_file_format_max_read: an unset (or garbage) tag is
                // reset to the minimum.
                if let Some(id) = file_format_of(p)? {
                    return Ok(id);
                }
                if may_change {
                    trx_sys_file_format_max_write(m, DICT_TF_FORMAT_51)?;
                }
                Ok(DICT_TF_FORMAT_51)
            });
            let id = read.await?;
            check_file_format(Some(id))?;
            id.max(DICT_TF_FORMAT_MAX)
        };

        // 5. Transactions, dictionary, rows.
        if cfg.force_recovery == 0 {
            trx_sys_create_rsegs(&io, cfg.rollback_segments).await?;
        }
        let (trx_sys, mut recovered) = TrxSys::open_forced(
            io.clone(),
            lock_sys.clone(),
            cfg.force_recovery,
        )
        .await?;
        trx_sys.set_max_purge_lag(s.max_purge_lag);
        trx_sys.set_flush_log_at_trx_commit(s.flush_log_at_trx_commit);
        let dict = Arc::new(DictSys::new());
        dict.set_file_format(file_format_max);
        let dict_hdr = Arc::new(FspDictHeader::new(io.clone()));
        let hdr = dict_hdr.read_header().await.map_err(dict_err)?;
        dict_boot(&dict, &hdr).await.map_err(dict_err)?;
        let row_start = dict_boot_row_id(hdr.row_id);
        let mut base = RowEnv::new(
            io.clone(),
            trx_sys.clone(),
            Arc::new(RowIdAlloc::new(row_start, None)),
        );
        base.page_split = cfg.page_split;
        let adapters = Arc::new(DictAdapters::new(base.clone(), fil.clone()));
        // Foreign key checks look up the other table in the cache, else
        // load it.
        let mut row = base.with_dict(crate::row::row0env::RowDict {
            sys: dict.clone(),
            loader: Some(Arc::new(AdapterTableLoader {
                sys: dict.clone(),
                adapters: adapters.clone(),
                force_recovery: cfg.forces(RecoveryLevel::IgnoreCorrupt),
            })),
        });
        row.rollback_on_timeout = vars.rollback_on_timeout.clone();
        for t in dict.tables_lru() {
            row.add_table(Arc::new(RowTable::new(t)));
        }
        let purge = TrxPurge::new(&trx_sys);

        let srv = Arc::new(Srv {
            cfg,
            vars,
            stats: PerThread::default(),
            backend,
            fil,
            log: log.clone(),
            stack: stack.clone(),
            io,
            lock_sys,
            client_trx_sys: ClientTrxSys::new(&trx_sys),
            trx_sys,
            dict,
            dict_hdr,
            row,
            adapters,
            ibuf,
            purge,
            created: data.create_new_db,
            open_dict_trx: AtomicBool::new(false),
            file_format_max: tokio::sync::Mutex::new(file_format_max),
            row_id_flushed: tokio::sync::Mutex::new(hdr.row_id),
            lsn_source,
            data_lock: Mutex::new(data.lock),
            tasks: Mutex::new(None),
            shut_down: Flag::default(),
            shutting_down: tokio::sync::Mutex::new(()),
        });

        // The rollback of dictionary transactions and the clean-up after it
        // read pages of user tables, whose buffered entries must be merged
        // (1.0.6 clears recv_no_ibuf_operations once the log is applied).
        // Every tablespace found is registered (a missing one is treated
        // as dropped).
        if may_change {
            srv.ibuf.update_max_tablespace_id().await?;
        }
        srv.ibuf.set_merge_enabled(true);
        srv.adapters.set_ibuf(&srv.ibuf);
        // recv_recovery_from_checkpoint_finish:
        // trx_rollback_or_clean_recovered(FALSE), the dictionary
        // transactions first, synchronously.
        // Not if a file could not be read: the undo of its table would be
        // skipped. The next start does it. Until then all recovered
        // transactions keep their table locks.
        if may_change && !files_unread {
            recovered = srv.rollback_recovered_dict_trxs(recovered).await?;
        }
        let is_open_dict_trx = |t: &Arc<Trx>| {
            t.state() != TrxState::CommittedInMemory
                && t.lock_inner().dict_operation != TrxDictOp::None
        };
        if recovered.iter().any(is_open_dict_trx) {
            warn!(
                "a transaction that changed tables or indexes is not rolled \
                 back yet, so no changes are allowed until a start has done it"
            );
            srv.open_dict_trx.store(true, Ordering::Relaxed);
        }
        // The tables, for the rollback of recovered transactions and purge.
        srv.load_dictionary().await?;
        // recv_recovery_rollback_active: the hook, then the temporary
        // indexes and tables, before the other transactions are rolled
        // back in the background.
        // (Only for an existing database, as in 1.0.6.)
        if !data.create_new_db {
            if let Some(hook) = s.pre_rollback_hook {
                hook();
            }
            if may_change && !files_unread {
                srv.drop_all_temp_indexes_and_tables().await?;
            }
            if srv.cfg.force_recovery == 0 {
                srv.queue_left_indexes().await?;
                srv.delete_left_files().await?;
            }
        }

        // Before anybody can create an index or truncate a table.
        if !recovered.is_empty() {
            let g = srv.dict.mutex_enter().await;
            // Some of them may not be in the cache, because they couldn't be
            // loaded.
            let tables = srv.loader().table_ids(&g).await.map_err(dict_err)?;
            drop(g);
            for trx in &recovered {
                trx.lock_tables_again(tables.iter().copied()).await?;
            }
        }

        // 6. Background work.
        let rollback = if recovered.is_empty() || files_unread {
            None
        } else if srv.cfg.forces(RecoveryLevel::NoTrxUndo) {
            let (ended, open): (Vec<_>, Vec<_>) = recovered
                .into_iter()
                .partition(|t| t.state() == TrxState::CommittedInMemory);
            if may_change {
                // An error is logged, and the next start tries it again.
                let _ = srv.rollback_recovered(ended).await;
            }
            // Their undo logs and locks are not touched by a shutdown.
            warn!(
                "force_recovery: {} transaction(s) stay open; the next \
                 normal start rolls them back",
                open.len()
            );
            None
        } else {
            info!(
                "{} transaction(s) recovered from the undo logs",
                recovered.len()
            );
            let srv2 = srv.clone();
            Some(tokio::spawn(async move {
                probe!(EngineTaskRuns { name: "rollback" });
                srv2.rollback_recovered(recovered).await
            }))
        };
        // Without the master thread, 1.0.6 has no writes of the log every
        // second either. They can't fail because of a damaged page.
        let background = !srv.cfg.forces(RecoveryLevel::NoBackground);
        let purge_task = background.then(|| {
            srv.purge.spawn(srv.row.purger(), Duration::from_secs(1))
        });
        // No-WAL mode has no redo to write or checkpoint in the background.
        let log_task = srv.lsn_source.is_none().then(|| {
            LogBackgroundTask::spawn_default(
                log,
                Arc::new(StackPreflush(stack)),
            )
        });
        let ibuf_task = background
            .then(|| srv.ibuf.spawn_background(srv.vars.io_capacity.clone()));
        *srv.tasks.lock() = Some(Tasks {
            log: log_task,
            purge: purge_task,
            rollback,
            ibuf: ibuf_task,
            drop: background.then(|| DropTask::spawn(&srv)),
        });
        // 7. SYS_FOREIGN and SYS_FOREIGN_COLS.
        let mut r = Ok(());
        if may_change {
            r = srv.create_foreign_tables().await;
            if srv.cfg.forces(RecoveryLevel::IgnoreCorrupt) {
                // They may exist on a damaged page.
                r = Ok(());
            }
        }
        if r.is_ok() {
            // Without a log, a crash after this start can lose commits, even
            // if the files haven't changed.
            r = srv.fil.before_change().await;
        }
        if let Err(e) = r {
            // Or the tasks would run on.
            let _ = srv.shutdown(SrvShutdown::NoBufpoolFlush).await;
            return Err(e);
        }
        if srv.verbose() {
            info!(
                "Embedded InnoDB {} started; log sequence number {}",
                crate::api::INNODB_VERSION_STR,
                srv.log.get_lsn()
            );
        }
        Ok(srv)
    }

    /// An engine on the system tablespace in `stack`, without background
    /// tasks, files and recovery, which can't run under Shuttle. `log` is not
    /// written.
    #[cfg(all(test, innodb_shuttle))]
    pub(crate) async fn over(
        s: SrvStartup,
        stack: Arc<PoolStack>,
        log: Log,
    ) -> Result<Arc<Srv>, DbErr> {
        let io = PageEnv::Pool(stack.clone());
        let fil = stack.env.fil.clone();
        let lock_sys = stack.env.lock_sys.clone().expect("a lock system");
        let ibuf = Ibuf::init_at_db_start(&stack, IbufUse::Insert).await?;
        let (trx_sys, _) = TrxSys::open(io.clone(), lock_sys.clone()).await?;
        let dict = Arc::new(DictSys::new());
        dict.set_file_format(s.cfg.file_format);
        let dict_hdr = Arc::new(FspDictHeader::new(io.clone()));
        let hdr = dict_hdr.read_header().await.map_err(dict_err)?;
        dict_boot(&dict, &hdr).await.map_err(dict_err)?;
        let row_ids = RowIdAlloc::new(dict_boot_row_id(hdr.row_id), None);
        let mut base =
            RowEnv::new(io.clone(), trx_sys.clone(), Arc::new(row_ids));
        base.page_split = s.cfg.page_split;
        let adapters = Arc::new(DictAdapters::new(base.clone(), fil.clone()));
        let row = base.with_dict(crate::row::row0env::RowDict {
            sys: dict.clone(),
            loader: Some(Arc::new(AdapterTableLoader {
                sys: dict.clone(),
                adapters: adapters.clone(),
                force_recovery: s.cfg.forces(RecoveryLevel::IgnoreCorrupt),
            })),
        });
        for t in dict.tables_lru() {
            row.add_table(Arc::new(RowTable::new(t)));
        }
        let srv = Arc::new(Srv {
            vars: SrvVars::new(&s),
            file_format_max: tokio::sync::Mutex::new(s.cfg.file_format),
            cfg: s.cfg,
            stats: PerThread::default(),
            backend: default_backend(),
            fil,
            log: Arc::new(log),
            stack,
            io,
            lock_sys,
            purge: TrxPurge::new(&trx_sys),
            client_trx_sys: ClientTrxSys::new(&trx_sys),
            trx_sys,
            dict,
            dict_hdr,
            row,
            adapters,
            ibuf,
            created: false,
            open_dict_trx: AtomicBool::new(false),
            row_id_flushed: tokio::sync::Mutex::new(hdr.row_id),
            lsn_source: None,
            data_lock: Mutex::new(None),
            tasks: Mutex::new(None),
            shut_down: Flag::default(),
            shutting_down: tokio::sync::Mutex::new(()),
        });
        srv.load_dictionary().await?;
        Ok(srv)
    }

    /// `trx_sys_file_format_max_upgrade`: stamps `format_id` in the
    /// system tablespace if it is newer than the highest known format
    /// (after a table of that format was created). Returns whether it
    /// did.
    ///
    /// A number above [`DICT_TF_FORMAT_MAX`] announces pages that older
    /// versions would damage, even in recovery. So it is raised before the
    /// first such page exists, and is in the data file, not only in the log,
    /// when this returns.
    pub async fn file_format_max_upgrade(
        &self,
        format_id: u32,
    ) -> Result<bool, DbErr> {
        assert!(file_format_is_known(format_id));
        let mut max = self.file_format_max.lock().await;
        if format_id <= *max {
            return Ok(false);
        }
        let write =
            self.io.step(|m| trx_sys_file_format_max_write(m, format_id));
        write.await?;
        if format_id > DICT_TF_FORMAT_MAX {
            let pool = &self.stack.pool;
            if self.lsn_source.is_some() {
                // No redo log, so no checkpoint.
                while !pool.flush_list(Lsn::MAX, true).await? {}
                pool.sync_data_files().await?;
            } else {
                self.log.make_checkpoint_at(pool, None, true).await?;
            }
        }
        // Last, so that a call that failed or was dropped is repeated.
        *max = format_id;
        self.dict.set_file_format(format_id);
        Ok(true)
    }

    /// `file_format_max.id`.
    pub async fn file_format_max(&self) -> u32 {
        *self.file_format_max.lock().await
    }

    /// `trx_rollback_or_clean_recovered(FALSE)`: rolls back the active
    /// recovered transactions that were dictionary operations, under the
    /// dictionary latch, before the dictionary is loaded
    /// ([`RecoveryUndoer`] loads the tables it needs). As
    /// `trx_rollback_active`, the table of a rolled-back
    /// `TRX_DICT_OP_TABLE` transaction is then dropped if it is still
    /// there (a CREATE TABLE that did not finish; or a DROP TABLE that
    /// did not, whose freed trees leave the table unloadable). Returns
    /// the other transactions.
    ///
    /// With [`RecoveryLevel::NoTrxUndo`], as in 1.0.6, they are rolled back
    /// all the same, because the dictionary needs it. But one that can't be
    /// rolled back stays open with the others.
    async fn rollback_recovered_dict_trxs(
        &self,
        recovered: Vec<Arc<Trx>>,
    ) -> Result<Vec<Arc<Trx>>, DbErr> {
        let mut rest = Vec::with_capacity(recovered.len());
        for trx in recovered {
            let (op, table_id) = {
                let i = trx.lock_inner();
                (i.dict_operation, i.table_id)
            };
            if trx.state() != TrxState::Active || op == TrxDictOp::None {
                rest.push(trx);
                continue;
            }
            info!(
                "rolling back recovered dictionary transaction {}",
                trx.id()
            );
            let latch = self.dict.lock_data_dictionary().await;
            let mut undo = RecoveryUndoer::new(self, &latch);
            match trx.rollback(&mut undo).await {
                Err(e) if self.cfg.forces(RecoveryLevel::NoTrxUndo) => {
                    warn!(
                        "force_recovery: transaction {} can't be rolled \
                         back: {e}",
                        trx.id()
                    );
                    self.forget_user_tables();
                    rest.push(trx);
                    continue;
                }
                r => r?,
            }
            if table_id != 0 {
                let t = self.trx_sys.trx_allocate();
                let ops = SrvDdl::new(self, &t).await?;
                ops.ddl()
                    .cleanup_after_rollback(&latch, &ops.dtrx, op, table_id)
                    .await
                    .map_err(dict_err)?;
                drop(ops);
                t.commit().await?;
                self.refresh_row_table(table_id);
            }
            self.forget_user_tables();
            drop(latch);
        }
        Ok(rest)
    }

    /// `ddl_drop_all_temp_indexes` and `ddl_drop_all_temp_tables`.
    async fn drop_all_temp_indexes_and_tables(&self) -> Result<(), DbErr> {
        let t = self.trx_sys.trx_allocate();
        let ops = SrvDdl::new(self, &t).await?;
        let latch = self.dict.lock_data_dictionary().await;
        let ddl = ops.ddl();
        let r = async {
            ddl.drop_all_temp_indexes(&latch, &ops.dtrx).await?;
            ddl.drop_all_temp_tables(&latch, &ops.dtrx).await
        }
        .await;
        drop(ops);
        t.commit().await?;
        self.queue_dropped_indexes(&t, true);
        drop(latch);
        r.map_err(dict_err)?;
        for table in self.dict.tables_lru() {
            self.refresh_row_table(table.id);
        }
        Ok(())
    }

    /// `trx_rollback_or_clean_all_recovered`.
    async fn rollback_recovered(
        &self,
        recovered: Vec<Arc<Trx>>,
    ) -> Result<(), DbErr> {
        let mut undo = self.row.undoer();
        undo.background = true;
        let r = self
            .trx_sys
            .rollback_or_clean_recovered(&recovered, &mut undo)
            .await;
        if let Err(e) = &r {
            error!("rollback of recovered transactions failed: {e:?}");
        }
        r
    }

    /// Waits until the transactions that recovery found open are rolled
    /// back, which happens in the background. For tests.
    pub async fn wait_for_recovered_rollback(&self) -> Result<(), DbErr> {
        let task = self.tasks.lock().as_mut().and_then(|t| t.rollback.take());
        match task {
            Some(task) => task.await.unwrap_or(Err(DbErr::Error)),
            None => Ok(()),
        }
    }

    /// The row layer environment.
    pub fn row_env(&self) -> &RowEnv {
        &self.row
    }

    /// Registers the row-layer descriptor of a cached table (after DDL or
    /// a load), replacing an older one.
    pub fn register_table(
        &self,
        table: Arc<crate::dict::dict0mem::DictTable>,
    ) {
        self.row.add_table(Arc::new(RowTable::new(table)));
    }

    /// Registers a row-layer descriptor.
    pub fn register_row_table(&self, table: Arc<RowTable>) {
        self.row.add_table(table);
    }

    /// Brings the row-layer descriptor of table `id` in line with the
    /// dictionary cache: a new descriptor when the cached table changed
    /// (indexes added or dropped, renamed), none when it is gone.
    pub fn refresh_row_table(&self, id: u64) -> Option<Arc<RowTable>> {
        let Some(dict) = self.dict.table_get_on_id_in_cache(id) else {
            self.unregister_table(id);
            return None;
        };
        if let Some(rt) = self.row.table(id)
            && Arc::ptr_eq(&rt.dict, &dict)
        {
            return Some(rt);
        }
        let rt = Arc::new(RowTable::new(dict));
        self.row.add_table(rt.clone());
        Some(rt)
    }

    /// Forgets the row-layer descriptor of a dropped table.
    pub fn unregister_table(&self, id: u64) {
        self.row.tables.write().remove(&id);
    }

    /// The row-layer descriptor of table `id`.
    pub fn row_table(&self, id: u64) -> Option<Arc<RowTable>> {
        self.row.table(id)
    }

    /// `dict_sys_get_new_row_id`: a row id for a table without a unique
    /// clustered index. The dictionary header is written first if the next
    /// start could give out the same id. This is one step, because any number
    /// of inserts can be between here and the use of their ids.
    pub async fn new_row_id(&self) -> Result<u64, DbErr> {
        use crate::dict::dict0boot::DICT_HDR_ROW_ID_WRITE_MARGIN as M;
        let mut stored = self.row_id_flushed.lock().await;
        let next = self.row.row_ids.peek();
        if next + M / 2 >= dict_boot_row_id(*stored) {
            self.dict_hdr.flush_row_id(next).await.map_err(dict_err)?;
            *stored = next;
        }
        self.row.row_ids.next()
    }

    /// Counts a transaction commit that wrote the log, for the status
    /// variables. The log itself is written by [`Trx::commit`] as
    /// `flush_log_at_trx_commit` says (`trx_commit_off_kernel`).
    ///
    /// [`Trx::commit`]: crate::trx::trx0trx::Trx::commit
    pub async fn commit_log_write(&self) -> Result<(), DbErr> {
        self.stats.mine().log_write_reqs.fetch_add(1, Ordering::Relaxed);
        if self.trx_sys.flush_log_at_trx_commit() == 1 {
            self.stats.mine().log_flushes.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Wakes the purge task for a full purge. Without this, it looks once a
    /// second.
    pub fn wake_purge(&self) {
        if let Some(t) = self.tasks.lock().as_ref()
            && let Some(p) = &t.purge
        {
            p.wake();
        }
    }

    /// Wakes the purge task after commits that added history. It leaves the
    /// newest logs for later.
    pub(crate) fn wake_purge_for_logs(&self) {
        if let Some(t) = self.tasks.lock().as_ref()
            && let Some(p) = &t.purge
        {
            p.wake_for_logs();
        }
    }

    /// From now on, purge only runs when the test calls it.
    #[cfg(test)]
    pub(crate) async fn stop_purge_task(&self) {
        let task = self.tasks.lock().as_mut().and_then(|t| t.purge.take());
        task.unwrap().shutdown().await.unwrap();
    }

    /// How often the purge task was woken.
    #[cfg(test)]
    pub(crate) fn n_purge_wakes(&self) -> usize {
        let tasks = self.tasks.lock();
        let purge = tasks.as_ref().and_then(|t| t.purge.as_ref()).unwrap();
        purge.n_wakes.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `srv_print_verbose_log`: whether the informational startup and
    /// shutdown messages are printed.
    pub fn verbose(&self) -> bool {
        self.vars.print_verbose_log.load(Ordering::Relaxed)
    }

    /// The LSN of the last change made. Unlike `log.get_lsn()` it also
    /// advances in no-WAL mode.
    pub fn current_lsn(&self) -> Lsn {
        self.stack.log.current_lsn()
    }

    /// Trims history up to `lsn` ([`TrxPurge::trim_below_lsn`]): reclaims
    /// old row versions and undo that only reads as of an earlier LSN
    /// need, but nothing an open read view needs. The background purge
    /// keeps running. Returns the undo pages reclaimed. If the caller drops
    /// the call, the trim goes on in the background.
    pub async fn trim_mvcc_below_lsn(&self, lsn: Lsn) -> Result<u64, DbErr> {
        let _running = self.trx_sys.begin_operation()?;
        let mut purger = self.row.purger();
        purger.background = false;
        let purge = self.purge.clone();
        let trim = async move { purge.trim_below_lsn(&mut purger, lsn).await };
        self.trx_sys.finish(trim).await
    }

    /// The sizes in pages that [`Srv::resize_buffer_pool`] accepts.
    pub fn buffer_pool_limits(
        &self,
    ) -> Result<RangeInclusive<usize>, ResizeError> {
        let limits = self.stack.pool.resize_limits()?;
        if self.trx_sys.check_open().is_err() {
            return Err(ResizeError::ShuttingDown);
        }
        Ok(limits)
    }

    /// [`BufferPool::resize`] that ends with [`ResizeError::ShuttingDown`]
    /// when a shutdown begins. The shutdown doesn't wait for it, so it may be
    /// dropped, polled or kept meanwhile.
    pub async fn resize_buffer_pool(
        &self,
        n_pages: usize,
    ) -> Result<(), ResizeError> {
        // The pool itself checks the rest, in the order of its contract.
        self.buffer_pool_limits()?;
        tokio::select! {
            biased;
            _ = self.trx_sys.closing() => Err(ResizeError::ShuttingDown),
            r = self.stack.pool.resize(n_pages) => r,
        }
    }

    /// Whether [`Srv::shutdown`] has begun.
    pub fn is_shut_down(&self) -> bool {
        self.shut_down.get()
    }

    /// Returns whether it had begun already.
    pub(crate) fn begin_shutdown(&self) -> bool {
        self.shut_down.set(self.trx_sys.changes())
    }

    /// `innobase_shutdown` / `logs_empty_and_mark_files_at_shutdown`.
    /// A second call only waits for the first.
    pub async fn shutdown(&self, mode: SrvShutdown) -> Result<(), DbErr> {
        let _one = self.shutting_down.lock().await;
        if self.begin_shutdown() {
            return Ok(());
        }
        if self.verbose() {
            info!("starting shutdown");
        }
        probe!(ShutdownStarted {});
        self.stack.env.shutdown_has_begun();
        #[cfg(test)]
        let wait = !is_planted(Plant::StatementsNotAwaited);
        #[cfg(not(test))]
        let wait = true;
        if wait {
            self.trx_sys.close().await;
        }
        let tasks = self.tasks.lock().take();
        let mut first_err = Ok(());
        let mut note = |r: Result<(), DbErr>| {
            if let Err(e) = r {
                error!("shutdown: {e:?}");
                if first_err.is_ok() {
                    first_err = Err(e);
                }
            }
        };
        if let Some(mut t) = tasks {
            // What needs the dictionary latch is left to the next start if an
            // idle transaction keeps it.
            let unless_latched = |what, r| match r {
                Err(DbErr::Interrupted) => {
                    warn!(
                        "{what} is not done, because a transaction keeps the \
                         schema latch"
                    );
                    Ok(())
                }
                r => r,
            };
            if let Some(d) = t.drop.take() {
                note(d.stop().await);
            }
            self.trx_sys.calls_have_ended();
            probe!(CallsEnded {});
            #[cfg(test)]
            t.rollback.take_if(|_| is_planted(Plant::RollbackNotAwaited));
            if let Some(h) = t.rollback.take() {
                let r = h.await.unwrap_or(Err(DbErr::Error));
                note(unless_latched("the rollback after recovery", r));
            }
            if mode == SrvShutdown::Normal {
                self.purge.set_history_retention(HistoryRetention::None);
            }
            if let Some(p) = t.purge.take() {
                note(unless_latched("the purge", p.shutdown().await));
            }
            // The tables whose handles are closed by now
            // (`srv_master_thread` drops them before it stops). After the
            // tasks above, which have the latch from time to time.
            if self.dict.has_dropped_indexes() {
                let r = self.free_dropped_indexes(true).await;
                note(unless_latched("the freeing of an index", r));
            }
            // As the background tasks (`srv_master_thread` does both).
            let background = !self.cfg.forces(RecoveryLevel::NoBackground);
            if mode == SrvShutdown::Normal && background {
                let mut purger = self.row.purger();
                let r = self.purge.run_until_idle(&mut purger).await;
                note(unless_latched("the purge", r));
            }
            if let Some(b) = t.ibuf.take() {
                note(b.stop().await);
            }
            // srv_fast_shutdown 0 merges the whole insert buffer. Entries
            // for a file that can't be read have to stay.
            if mode == SrvShutdown::Normal
                && background
                && !self.fil.files_unread()
            {
                note(
                    self.ibuf
                        .shutdown_merge(cfg_io_capacity(self))
                        .await
                        .map(|_| ()),
                );
            }
            if let Some(l) = t.log.take() {
                note(l.stop().await);
            }
        }
        self.ibuf.uninstall();
        // Before the last write of the log: a page read whose caller has
        // dropped it still merges the insert buffer.
        let no_log = self.cfg.forces(RecoveryLevel::NoLogRedo);
        let flush = match mode {
            _ if no_log => ShutdownFlush::NoFlush,
            SrvShutdown::NoBufpoolFlush => ShutdownFlush::NoFlush,
            _ => ShutdownFlush::Normal,
        };
        let r = self.stack.pool.shutdown(flush).await;
        let flushed = r.is_ok();
        note(r);
        match mode {
            // The next normal start recovers from the old checkpoint.
            _ if no_log => {}
            SrvShutdown::NoBufpoolFlush => {
                note(self.log.flush_up_to(self.log.get_lsn()).await);
            }
            _ => {
                let r = self
                    .log
                    .make_checkpoint_at(&self.stack.pool, None, true)
                    .await;
                let flushed = flushed && r.is_ok();
                note(r);
                let lsn = match &self.lsn_source {
                    None if flushed => Ok(self.log.last_checkpoint_lsn()),
                    // The log goes on where the pages are, so the next start
                    // may use it.
                    Some(s) if flushed => {
                        self.log.restart_files_at(s.current()).await
                    }
                    // The files don't have everything. Without a log no
                    // recovery can help, so page 0 keeps its mark.
                    _ => Err(DbErr::IoError),
                };
                match lsn {
                    Ok(lsn) => {
                        note(self.write_flushed_lsn_to_data_files(lsn).await);
                        if self.verbose() {
                            info!(
                                "shutdown completed; log sequence number {lsn}"
                            );
                        }
                    }
                    Err(e) => note(Err(e)),
                }
            }
        }
        note(self.fil.flush_file_spaces(FilType::FilTablespace).await);
        note(self.fil.sync_names().await);
        let lock = self.data_lock.lock().take();
        if let Some(file) = lock {
            note(file.unlock().await.map_err(DbErr::from));
        }
        probe!(ShutdownEnded {});
        first_err
    }

    /// `fil_write_flushed_lsn_to_data_files`: writes `lsn` to
    /// the first page of every system tablespace file.
    async fn write_flushed_lsn_to_data_files(
        &self,
        lsn: Lsn,
    ) -> Result<(), DbErr> {
        let mut first_page = 0u32;
        let sizes: Vec<usize> = {
            let space = self.fil.space_get_by_id(0).ok_or(DbErr::Error)?;
            space.nodes().nodes.iter().map(|n| n.size_in_pages).collect()
        };
        for size in sizes {
            self.fil.write_flushed_lsn(first_page, lsn).await?;
            first_page += size as u32;
        }
        self.fil.flush(0).await
    }
}
