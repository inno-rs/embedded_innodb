//! The redo log steps of startup (`innobase_start_or_create_for_mysql`).
//!
//! 1.0.6 starts in this order; the steps this module provides are marked:
//!
//! 1. `open_or_create_data_files`: the system tablespace files, and the
//!    smallest and largest `FIL_PAGE_FILE_FLUSH_LSN` of them (see
//!    [`FilePageStore::system_flushed_lsn_range`]).
//! 2. **[`srv_open_or_create_log_files`]**: every `ib_logfile*` is opened,
//!    or every one is created; anything else is an error.
//! 3. **[`srv_start_log`]**:
//!    * new database (log files created with the data files): a new log
//!      at `LOG_START_LSN` ([`LogStartup::Created`]); the caller then runs
//!      `fsp_header_init`, `trx_sys_create` (which creates the doublewrite
//!      buffer and makes a checkpoint) and `dict_create`;
//!    * log files created for existing data files: the log restarts at
//!      the data files' flushed LSN (`recv_reset_logs`,
//!      [`LogStartup::Created`]);
//!    * existing log files: `recv_recovery_from_checkpoint_start`
//!      (doublewrite restore, log scan; [`LogStartup::Recovering`]).
//! 4. **[`srv_recovery_finish`]**: the hashed records are applied. In
//!    1.0.6 this comes after `dict_boot` and `trx_sys_init_at_db_start`,
//!    which read pages through the buffer pool and so recover them as
//!    they are read; this port applies the log outside the buffer pool,
//!    so call it right after step 3, before anything reads pages.
//! 5. `dict_boot`, `trx_sys_init_at_db_start`, the rollback of recovered
//!    transactions (`recv_recovery_rollback_active`): the callers'.

use std::path::PathBuf;

use tracing::{error, info};

use crate::{
    innodb::innodb0types::{DbErr, Lsn},
    log::{
        log0group::LogGroupGeometry,
        log0log::{Log, log_calc_max_ages},
        log0recovery::{
            LogFiles, Recovery, RecoveryConfig, RecoveryReport,
            recv_recovery_from_checkpoint_start,
        },
        log0store::PageStore,
    },
    os::{
        os0file::{CreateMode, OsErrorKind},
        os0io::{IoBackend, IoFile},
    },
};

/// `IB_RECOVERY_NO_LOG_REDO`: from this `force_recovery` on, the database
/// starts even if the log at the last checkpoint is missing.
const RECOVERY_NO_LOG_REDO: u32 = 6;

/// Log configuration (`srv_log_group_home_dirs`, `srv_n_log_files`,
/// `srv_log_file_size`, `srv_log_buffer_size`).
#[derive(Debug, Clone)]
pub struct SrvLogConfig {
    /// Directory of the log files.
    pub log_dir: PathBuf,
    /// Number of log files.
    pub n_files: u64,
    /// Size of each log file in bytes.
    pub file_size: u64,
    /// Log buffer size in bytes.
    pub buf_size: usize,
    /// `srv_use_checksums`.
    pub use_checksums: bool,
    /// Memory for hashed log records during recovery.
    pub recovery_memory: usize,
    /// Extension (not in 1.0.6): when `false`, the engine writes no redo
    /// log, so opened log files are reset to the data files' flushed LSN
    /// instead of being recovered. Only a coordinated shutdown is safe.
    pub redo_log: bool,
    /// `srv_force_recovery`.
    pub force_recovery: u32,
}

impl SrvLogConfig {
    /// The group geometry.
    pub fn geometry(&self) -> LogGroupGeometry {
        LogGroupGeometry::new(self.n_files, self.file_size)
    }
}

/// The log files, after [`srv_open_or_create_log_files`].
#[derive(Debug)]
pub enum SrvLogFiles {
    /// Every file was created.
    Created(Vec<std::sync::Arc<dyn IoFile>>),
    /// Every file existed.
    Opened(LogFiles),
}

/// Open every log file, or create every one if none exists. A file of
/// the wrong size, or some files existing and others not, is an error;
/// so is a new database with existing log files. After such an error no
/// file has been created or changed.
///
/// ref: srv/srv0start.c `open_or_create_log_file` and its caller.
pub async fn srv_open_or_create_log_files(
    backend: &dyn IoBackend,
    cfg: &SrvLogConfig,
    create_new_db: bool,
) -> Result<SrvLogFiles, DbErr> {
    let paths = srv_log_file_paths(cfg);
    let mut opened = Vec::new();
    let mut missing = None;
    for path in &paths {
        match backend.open(path.clone(), CreateMode::OsFileOpen).await {
            Ok(f) => {
                let size = f.size().await?;
                if size != cfg.file_size {
                    error!(
                        "log file {} is of different size {size} bytes than specified \
                         in the configuration file ({} bytes)",
                        path.display(),
                        cfg.file_size
                    );
                    return Err(DbErr::Error);
                }
                opened.push(f);
            }
            Err(e) if e.kind == OsErrorKind::NotFound => missing = Some(path),
            Err(e) => return Err(e.into()),
        }
    }
    if !opened.is_empty() {
        if let Some(path) = missing {
            // Not created: the next start would take it for the lost one.
            error!(
                "log file {} is missing, but others exist: all log files \
                 must be created at the same time",
                path.display()
            );
            return Err(DbErr::Error);
        }
        if create_new_db {
            error!("log files exist, but the data files are new");
            return Err(DbErr::Error);
        }
        let files = LogFiles::from_files(opened, cfg.geometry());
        return Ok(SrvLogFiles::Opened(files));
    }
    let mut created = Vec::new();
    for path in paths {
        info!("log file {} did not exist: new to be created", path.display());
        let f = backend.open(path, CreateMode::OsFileCreate).await?;
        f.set_len(cfg.file_size).await?;
        f.fsync().await?;
        created.push(f);
    }
    Ok(SrvLogFiles::Created(created))
}

/// The log after [`srv_start_log`].
#[derive(Debug)]
pub enum LogStartup {
    /// A new log (new database, or log files recreated).
    Created(Log),
    /// Recovery has scanned the log; finish it with
    /// [`srv_recovery_finish`].
    Recovering(Recovery),
}

/// Start the log: create it, reset it to the data files' flushed LSN, or
/// start recovery. `flushed_lsn` is the smallest and largest
/// `FIL_PAGE_FILE_FLUSH_LSN` of the system tablespace files.
///
/// ref: srv/srv0start.c `innobase_start_or_create_for_mysql` (the log
/// part), log/log0log.c `log_calc_max_ages`.
pub async fn srv_start_log<S: PageStore>(
    backend: &dyn IoBackend,
    cfg: &SrvLogConfig,
    create_new_db: bool,
    store: &S,
    flushed_lsn: (Lsn, Lsn),
) -> Result<LogStartup, DbErr> {
    let geometry = cfg.geometry();
    if log_calc_max_ages(&geometry).is_none() {
        error!(
            "the combined size of the ib_logfiles ({} bytes) is too small for the \
             checkpoint margins",
            geometry.n_files * geometry.file_size
        );
        return Err(DbErr::Error);
    }
    let (min_flushed_lsn, max_flushed_lsn) = flushed_lsn;
    match srv_open_or_create_log_files(backend, cfg, create_new_db).await? {
        SrvLogFiles::Created(files) if create_new_db => {
            Ok(LogStartup::Created(Log::with_files(
                files,
                geometry,
                cfg.buf_size,
            )))
        }
        SrvLogFiles::Created(files) => {
            if min_flushed_lsn != max_flushed_lsn {
                error!(
                    "cannot initialize created log files because data files are \
                     corrupt, or new data files were created when the database was \
                     started previous time but the database was not shut down normally"
                );
                return Err(DbErr::Error);
            }
            if max_flushed_lsn < 1000 {
                error!(
                    "cannot initialize created log files because data files were not shut down cleanly"
                );
                return Err(DbErr::Error);
            }
            let log = Log::reset_logs(
                files,
                geometry,
                cfg.buf_size,
                max_flushed_lsn,
            )
            .await?;
            Ok(LogStartup::Created(log))
        }
        SrvLogFiles::Opened(files) if !cfg.redo_log => {
            // No-WAL mode: nothing was logged, so there is no redo to apply.
            // Reset the opened log files to the data files' flushed LSN and
            // skip recovery, as for log files freshly created for an
            // existing database. Safe only after a coordinated shutdown,
            // which leaves every data file agreeing on the flushed LSN.
            if min_flushed_lsn != max_flushed_lsn || max_flushed_lsn < 1000 {
                error!(
                    "cannot start with redo_log off: the data files were not \
                     shut down cleanly (flushed LSN {min_flushed_lsn}..\
                     {max_flushed_lsn}) and there is no redo log to recover from"
                );
                return Err(DbErr::Error);
            }
            let log = Log::reset_logs(
                files.into_files(),
                geometry,
                cfg.buf_size,
                max_flushed_lsn,
            )
            .await?;
            Ok(LogStartup::Created(log))
        }
        SrvLogFiles::Opened(files) => {
            let rcfg = RecoveryConfig {
                use_checksums: cfg.use_checksums,
                log_buf_size: cfg.buf_size,
                available_memory: cfg.recovery_memory,
                min_flushed_lsn,
                max_flushed_lsn,
                // 1.0.6 doesn't read the log at all at this level.
                ignore_missing_log: cfg.force_recovery >= RECOVERY_NO_LOG_REDO,
            };
            Ok(LogStartup::Recovering(
                recv_recovery_from_checkpoint_start(files, store, &rcfg)
                    .await?,
            ))
        }
    }
}

/// Finish recovery: apply the hashed records and write the pages.
///
/// ref: log/log0recv.c `recv_recovery_from_checkpoint_finish`.
pub async fn srv_recovery_finish<S: PageStore>(
    recovery: Recovery,
    store: &S,
) -> Result<(Log, RecoveryReport), DbErr> {
    recovery.finish(store).await
}

/// [`srv_start_log`] followed by [`srv_recovery_finish`] if recovering.
pub async fn srv_start_log_and_recover<S: PageStore>(
    backend: &dyn IoBackend,
    cfg: &SrvLogConfig,
    create_new_db: bool,
    store: &S,
    flushed_lsn: (Lsn, Lsn),
) -> Result<(Log, Option<RecoveryReport>), DbErr> {
    match srv_start_log(backend, cfg, create_new_db, store, flushed_lsn)
        .await?
    {
        LogStartup::Created(log) => Ok((log, None)),
        LogStartup::Recovering(r) => {
            let (log, report) = srv_recovery_finish(r, store).await?;
            Ok((log, Some(report)))
        }
    }
}

/// The log file paths of `cfg`.
pub fn srv_log_file_paths(cfg: &SrvLogConfig) -> Vec<PathBuf> {
    (0..cfg.n_files)
        .map(|i| cfg.log_dir.join(format!("ib_logfile{i}")))
        .collect()
}
