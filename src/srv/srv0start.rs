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

use std::{collections::BTreeSet, path::PathBuf};

use tracing::{error, info, warn};

use crate::{
    api::RecoveryLevel,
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
/// so is a new database with existing log files. After an error no file has
/// been changed, and none that was created is left.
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
            error!(
                "log files exist, but the data files are new. If the old \
                 database is not needed, delete {paths:?} and start again"
            );
            return Err(DbErr::Error);
        }
        // An engine that was killed may have created them, and not have come
        // this far.
        backend.sync_dir(cfg.log_dir.clone()).await?;
        let files = LogFiles::from_files(opened, cfg.geometry());
        return Ok(SrvLogFiles::Opened(files));
    }
    let mut new = Vec::new();
    let r = async {
        let mut created = Vec::new();
        for path in paths {
            info!(
                "log file {} did not exist: new to be created",
                path.display()
            );
            let mode = CreateMode::OsFileCreate;
            let f = backend.open(path.clone(), mode).await?;
            new.push(path);
            f.set_len(cfg.file_size).await?;
            f.fsync().await?;
            created.push(f);
        }
        backend.sync_dir(cfg.log_dir.clone()).await?;
        Ok(SrvLogFiles::Created(created))
    }
    .await;
    if r.is_err() {
        remove_new_files(backend, &new).await;
    }
    r
}

/// Deletes the files that a failed start has created, so that the next one can
/// create them.
pub(super) async fn remove_new_files(
    backend: &dyn IoBackend,
    new: &[PathBuf],
) {
    for path in new {
        info!(
            "the start has failed: removing its new file {}",
            path.display()
        );
        if let Err(e) = backend.delete(path.clone()).await {
            error!("delete this file before the next start: {e}");
        }
    }
    let dirs: BTreeSet<_> = new.iter().filter_map(|p| p.parent()).collect();
    for dir in dirs {
        if let Err(e) = backend.sync_dir(dir.into()).await {
            warn!(
                "the removed files can come back after a power failure: {e}"
            );
        }
    }
}

/// The log after [`srv_start_log`].
#[derive(Debug)]
pub enum LogStartup {
    /// A new log (new database, log files recreated, or none used because
    /// of `force_recovery`).
    Created(Log),
    /// Recovery has scanned the log; finish it with
    /// [`srv_recovery_finish`].
    Recovering(Recovery),
}

/// A log in the new `files` for existing data files, from their flushed LSN on.
async fn log_for_old_data(
    files: Vec<std::sync::Arc<dyn IoFile>>,
    cfg: &SrvLogConfig,
    (min_flushed_lsn, max_flushed_lsn): (Lsn, Lsn),
) -> Result<Log, DbErr> {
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
    Log::reset_logs(files, cfg.geometry(), cfg.buf_size, max_flushed_lsn).await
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
    if cfg.force_recovery >= RecoveryLevel::NoLogRedo.as_u32() {
        // 1.0.6 doesn't read the log either, but goes on at LOG_START_LSN and
        // writes over it. Here the files stay as they are, so that a normal
        // start is still possible.
        warn!("force_recovery: the redo log is neither read nor written");
        return Ok(LogStartup::Created(Log::without_files(
            geometry,
            cfg.buf_size,
            max_flushed_lsn,
        )));
    }
    match srv_open_or_create_log_files(backend, cfg, create_new_db).await? {
        SrvLogFiles::Created(files) if create_new_db => {
            Ok(LogStartup::Created(Log::with_files(
                files,
                geometry,
                cfg.buf_size,
            )))
        }
        SrvLogFiles::Created(files) => {
            let log = log_for_old_data(files, cfg, flushed_lsn).await;
            if log.is_err() {
                remove_new_files(backend, &srv_log_file_paths(cfg)).await;
            }
            Ok(LogStartup::Created(log?))
        }
        SrvLogFiles::Opened(files) => {
            let rcfg = RecoveryConfig {
                use_checksums: cfg.use_checksums,
                log_buf_size: cfg.buf_size,
                available_memory: cfg.recovery_memory,
                min_flushed_lsn,
                max_flushed_lsn,
                skip_damaged: cfg.force_recovery
                    >= RecoveryLevel::IgnoreCorrupt.as_u32(),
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
