//! The startup configuration of an engine instance (the `srv_*` globals
//! that `innobase_start_or_create` reads), parsed from the `ib_cfg_*`
//! variables.
//!
//! Sizes are in pages unless the name says otherwise.

use std::path::{Path, PathBuf};

use crate::{
    api::RecoveryLevel,
    buf::pool::{Eviction, PoolImpl, ReadAhead, ScanMode},
    innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE},
    os::os0file::OpenFlags,
};

/// Pages per MiB.
pub const PAGES_PER_MB: u32 = (1024 * 1024 / UNIV_PAGE_SIZE) as u32;

/// The smallest `buffer_pool_size` in bytes.
pub const MIN_BUFFER_POOL_SIZE: u64 = 5 << 20;

/// The pages of a buffer pool of `bytes` bytes, at the start and when it is
/// resized. A part of a page at the end doesn't count.
pub fn buffer_pool_pages(bytes: u64) -> usize {
    (bytes / UNIV_PAGE_SIZE as u64) as usize
}

/// One file of the system tablespace (`srv_data_file_names[i]`,
/// `srv_data_file_sizes[i]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataFileSpec {
    /// File name, relative to the data home directory.
    pub name: String,
    /// Size in pages (whole MiB).
    pub size: u32,
}

/// `innodb_data_file_path`, parsed (`srv_parse_data_file_paths_and_sizes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataFilePath {
    /// The files, in order.
    pub files: Vec<DataFileSpec>,
    /// `srv_auto_extend_last_data_file`.
    pub autoextend: bool,
    /// `srv_last_file_size_max` in pages (0: unlimited).
    pub max_last: u32,
}

/// A size such as `32M`, `1G` or `10485760` (bytes), in whole MiB as
/// 1.0.6 computes it (`K` is accepted as kibibytes).
fn parse_mb(s: &str) -> Option<u32> {
    let (digits, unit) = match s.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => (&s[..i], Some(c)),
        _ => (s, None),
    };
    let n: u64 = digits.parse().ok()?;
    let mb = match unit.map(|c| c.to_ascii_uppercase()) {
        Some('G') => n * 1024,
        Some('M') => n,
        Some('K') => n / 1024,
        None => n / (1024 * 1024),
        Some(_) => return None,
    };
    u32::try_from(mb).ok()
}

impl DataFilePath {
    /// Parses `ibdata1:32M;ibdata2:16M:autoextend:max:500M`.
    pub fn parse(s: &str) -> Result<Self, DbErr> {
        let mut files = Vec::new();
        let mut autoextend = false;
        let mut max_last = 0;
        let parts: Vec<&str> = s.split(';').collect();
        for (i, f) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let p: Vec<&str> = f.split(':').collect();
            let (name, size) = match p.as_slice() {
                [name, size, ..] => (*name, parse_mb(size)),
                _ => return Err(DbErr::Error),
            };
            let size = size.ok_or(DbErr::Error)?;
            match &p[2..] {
                [] => {}
                ["autoextend"] if last => autoextend = true,
                ["autoextend", "max", m] if last => {
                    autoextend = true;
                    max_last = parse_mb(m).ok_or(DbErr::Error)? * PAGES_PER_MB;
                }
                _ => return Err(DbErr::Error),
            }
            if name.is_empty() || size == 0 {
                return Err(DbErr::Error);
            }
            files.push(DataFileSpec {
                name: name.to_owned(),
                size: size * PAGES_PER_MB,
            });
        }
        Ok(DataFilePath { files, autoextend, max_last })
    }
}

/// `innodb_flush_method` (`srv_unix_file_flush_method`).
///
/// What each method changes, as in 1.0.6:
///
/// * `fsync`: log and data files are written with `write` and synced
///   with `fsync`.
/// * `O_DSYNC`: the log files are opened with `O_SYNC` and not fsynced
///   after a log write or a checkpoint write (`log_group_write_buf`,
///   `log_io_complete`).
/// * `O_DIRECT`: the data files bypass the OS cache (`O_DIRECT` on Linux,
///   `F_NOCACHE` on macOS, a no-op elsewhere, see
///   [`OpenFlags::nocache`](crate::os::os0file::OpenFlags::nocache)). They
///   are synced as with `fsync`.
/// * `littlesync`: in 1.0.6 it only drops the fsync after every page
///   write that `UNIV_DO_FLUSH` builds add; that fsync is not compiled
///   into 1.0.6 by default and does not exist here, so it behaves as
///   `fsync`.
/// * `nosync`: a commit (`flush_log_at_trx_commit = 1`) writes the log
///   without syncing it, a checkpoint neither syncs the data files first
///   (`log_checkpoint`) nor the checkpoint block after. The log is still
///   synced where 1.0.6 syncs it regardless of the method: the master
///   thread's once-a-second log flush, the write-ahead flush before a page
///   write, shutdown; and the buffer pool's doublewrite batches still
///   sync the data files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlushMethod {
    /// `fsync` (the default).
    #[default]
    Fsync,
    /// `O_DSYNC`.
    ODsync,
    /// `O_DIRECT`.
    ODirect,
    /// `littlesync`.
    LittleSync,
    /// `nosync`.
    NoSync,
}

impl FlushMethod {
    /// The method called `s`, if any.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "fsync" => FlushMethod::Fsync,
            "O_DSYNC" => FlushMethod::ODsync,
            "O_DIRECT" => FlushMethod::ODirect,
            "littlesync" => FlushMethod::LittleSync,
            "nosync" => FlushMethod::NoSync,
            _ => return None,
        })
    }

    /// The open flags of the log files: `O_SYNC` with `O_DSYNC`.
    pub fn log_open_flags(self) -> OpenFlags {
        OpenFlags { sync: self == FlushMethod::ODsync, nocache: false }
    }

    /// The open flags of the data files: no OS cache with `O_DIRECT`.
    pub fn data_open_flags(self) -> OpenFlags {
        OpenFlags { sync: false, nocache: self == FlushMethod::ODirect }
    }

    /// Whether a log write that must be durable is followed by an fsync
    /// (not with `O_DSYNC`, whose writes are synchronous).
    pub fn fsync_log_writes(self) -> bool {
        self != FlushMethod::ODsync
    }

    /// Whether a checkpoint block write is fsynced (`log_io_complete`).
    pub fn fsync_checkpoints(self) -> bool {
        !matches!(self, FlushMethod::ODsync | FlushMethod::NoSync)
    }

    /// Whether a checkpoint first syncs the data files
    /// (`log_checkpoint`).
    pub fn sync_data_at_checkpoint(self) -> bool {
        self != FlushMethod::NoSync
    }

    /// Whether a commit with `flush_log_at_trx_commit = 1` flushes the log
    /// to disk, or only writes it (`trx_commit_off_kernel`).
    pub fn flush_log_at_commit(self) -> bool {
        self != FlushMethod::NoSync
    }
}

/// The settings `innobase_start_or_create` reads.
#[derive(Debug, Clone)]
pub struct SrvConfig {
    /// `srv_data_home`, with the trailing separator.
    pub data_home: String,
    /// The system tablespace files.
    pub data_files: DataFilePath,
    /// `srv_auto_extend_increment` in pages.
    pub autoextend_increment: u32,
    /// `srv_log_group_home_dirs[0]`.
    pub log_dir: PathBuf,
    /// `srv_n_log_files`.
    pub n_log_files: u64,
    /// `srv_log_file_size` in bytes.
    pub log_file_size: u64,
    /// `srv_log_buffer_size` in bytes.
    pub log_buffer_size: usize,
    /// `srv_buf_pool_size` in bytes.
    pub buf_pool_size: u64,
    /// Extension (not in 1.0.6): the size in bytes up to which the buffer
    /// pool can grow. `None` is `buf_pool_size`. The variable
    /// `buffer_pool_size_max` in the C/Rust API path.
    pub buf_pool_size_max: Option<u64>,
    /// `srv_use_doublewrite_buf`.
    pub doublewrite: bool,
    /// `srv_use_checksums`.
    pub checksums: bool,
    /// `srv_force_recovery`: how much damage the start works around
    /// ([`SrvConfig::forces`]).
    pub force_recovery: u32,
    /// `srv_io_capacity`: pages per second of background I/O (the insert
    /// buffer merge does `PCT_IO` of it).
    pub io_capacity: u64,
    /// `srv_file_format`: 0 Antelope, 1 Barracuda.
    pub file_format: u32,
    /// `srv_unix_file_flush_method`.
    pub flush_method: FlushMethod,
    /// `srv_max_n_open_files`.
    pub open_files: usize,
    /// `srv_max_buf_pool_modified_pct`.
    pub max_dirty_pages_pct: usize,
    /// The buffer pool implementation.
    pub pool_impl: PoolImpl,
    /// How pages are read ahead.
    pub read_ahead: ReadAhead,
    /// Whether scans have pages of their own in the buffer pool.
    pub scan_pages: ScanMode,
    /// The buffer pool's replacement policy.
    pub pool_eviction: Eviction,
    /// `srv_print_verbose_log`: print the startup and shutdown messages
    /// (changeable at run time, see [`SrvVars`](super::srv0engine::SrvVars)).
    pub print_verbose_log: bool,
    /// `srv_innodb_status` (`status_file`). 1.0.6's master thread prints
    /// the InnoDB monitor output when it is set; this engine has no
    /// monitor (`srv_printf_innodb_monitor`), so it has no effect.
    pub status_file: bool,
    /// `srv_stats_sample_pages`: the leaf pages that
    /// `btr_estimate_number_of_different_key_vals` samples. This engine
    /// does not estimate index statistics (no `dict_update_statistics`;
    /// nothing in the embedded API reads them), so nothing samples.
    pub stats_sample_pages: u64,
    /// `srv_n_spin_wait_rounds` (`sync_spin_loops`): no effect, this
    /// engine has no spinning mutexes or rw-locks (its latches are
    /// parking-lot and Tokio primitives).
    pub sync_spin_loops: u64,
    /// `buf_LRU_old_ratio_update` (`lru_old_blocks_pct`, 5..=95): the
    /// share of the buffer pool's LRU list kept for pages read from disk
    /// and not made young since (the old sublist).
    pub lru_old_blocks_pct: u64,
    /// `buf_LRU_old_threshold_ms` (`lru_block_access_recency`): an old
    /// page is made young only when accessed this many ms after its first
    /// access.
    pub lru_block_access_recency: u64,
    /// `srv_adaptive_flushing`: no effect, the buffer pool's background
    /// flusher has no redo-rate based flushing
    /// (`buf_flush_get_desired_flush_rate`) to switch off.
    pub adaptive_flushing: bool,
    /// `btr_search_enabled`. 1.0.6's `adaptive_hash_index` variable is
    /// inverted (setting it disables the index). No effect: the adaptive
    /// hash index is not ported.
    pub btr_search_enabled: bool,
    /// Extension (not in 1.0.6): skip writing the redo log. With this off
    /// there is no crash recovery; only a coordinated shutdown and restart
    /// are safe. Toggled by `INNODB_REDO_LOG` in the C/Rust API path.
    /// Default `true` (redo logging on).
    pub redo_log: bool,
    /// Extension (not in 1.0.6): the key format of new indexes of user
    /// tables. Set by `INNODB_KEY_FORMAT` in the C/Rust API path.
    pub key_format: KeyFormat,
    /// Extension (not in 1.0.6): the number of rollback segments, 1 to 128.
    /// The startup creates the missing ones and never removes any. With 1
    /// the files are as those of 1.0.6. Set by `INNODB_ROLLBACK_SEGMENTS` in
    /// the C/Rust API path.
    pub rollback_segments: usize,
    /// Extension (not in 1.0.6): the page format of new indexes of user
    /// tables. The variable `page_format` in the C/Rust API path. Ignored
    /// for typed keys, and for REDUNDANT and compressed tables.
    pub page_format: PageFormat,
    /// Extension (not in 1.0.6): how pages are split and merged in the prefix
    /// format. Set by `INNODB_PAGE_SPLIT` in the C/Rust API path. The default
    /// is [`PageSplit::New`].
    pub page_split: PageSplit,
}

/// The default of [`SrvConfig::rollback_segments`].
pub const DEFAULT_ROLLBACK_SEGMENTS: usize = 64;

/// How an index stores its keys (docs/design/normalized-keys.md).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyFormat {
    /// Encoded so that they compare as plain bytes.
    #[default]
    Normalized,
    /// The column values, as in 1.0.6.
    Typed,
}

/// How an insert splits a page in the prefix format, and how purge and
/// rollback merge pages. Both ways can be used on the same tree. Trees in the
/// plain format always use the old one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageSplit {
    /// In one mini-transaction with the exclusive index latch, as in 1.0.6.
    Old,
    /// In steps, with the shared index latch (docs/design/blink-split.md).
    #[default]
    New,
}

impl PageSplit {
    /// The setting `INNODB_PAGE_SPLIT`: `old` or `new`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "old" => Some(PageSplit::Old),
            "new" => Some(PageSplit::New),
            _ => None,
        }
    }

    /// The split that the environment asks for, for tests without the API.
    #[cfg(test)]
    pub fn from_env() -> Self {
        std::env::var("INNODB_PAGE_SPLIT")
            .map_or(PageSplit::default(), |s| Self::parse(&s).unwrap())
    }
}

/// The format of the pages of an index (docs/design/page-format.md).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageFormat {
    /// As in 1.0.6.
    #[default]
    Plain,
    /// With key prefixes and a high key. 1.0.6 and older versions of this
    /// engine refuse a database that has or had such an index.
    Prefix,
    /// The prefix format with both limits of a page, whose records leave out
    /// what the limits have in common (docs/design/prefix-compression.md).
    /// Versions that only know the prefix format refuse such a database, too.
    Truncated,
}

impl PageFormat {
    /// The format called `s`, if any: `plain`, `prefix` or `truncated`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "plain" => PageFormat::Plain,
            "prefix" => PageFormat::Prefix,
            "truncated" => PageFormat::Truncated,
            _ => return None,
        })
    }

    /// The format that the environment asks for, for tests without the API.
    #[cfg(test)]
    pub fn from_env() -> Self {
        std::env::var("INNODB_PAGE_FORMAT")
            .map_or(PageFormat::Plain, |s| Self::parse(&s).unwrap())
    }

    /// The bits of `SYS_INDEXES.TYPE` for this format.
    pub fn index_type(self) -> u32 {
        use crate::rem::rem0types::{DICT_PREFIX_PAGES, DICT_TRUNCATED_PAGES};
        match self {
            PageFormat::Plain => 0,
            PageFormat::Prefix => DICT_PREFIX_PAGES,
            PageFormat::Truncated => DICT_PREFIX_PAGES | DICT_TRUNCATED_PAGES,
        }
    }
}

impl SrvConfig {
    /// Whether `force_recovery` is `level` or higher. Each level includes
    /// those below it.
    pub fn forces(&self, level: RecoveryLevel) -> bool {
        self.force_recovery >= level.as_u32()
    }

    /// A configuration with 1.0.6's defaults for the files in `dir` (data
    /// files and logs both there).
    pub fn in_dir(dir: &Path) -> Self {
        let mut home = dir.display().to_string();
        if !home.ends_with('/') {
            home.push('/');
        }
        SrvConfig {
            data_home: home,
            data_files: DataFilePath::parse("ibdata1:32M:autoextend")
                .expect("valid"),
            autoextend_increment: 8 * PAGES_PER_MB,
            log_dir: dir.to_path_buf(),
            n_log_files: 2,
            log_file_size: 16 << 20,
            log_buffer_size: 384 << 10,
            buf_pool_size: 8 << 20,
            buf_pool_size_max: None,
            doublewrite: true,
            checksums: true,
            force_recovery: 0,
            io_capacity: 200,
            file_format: 0,
            flush_method: FlushMethod::Fsync,
            open_files: 300,
            max_dirty_pages_pct: 75,
            pool_impl: PoolImpl::Auto,
            read_ahead: ReadAhead::default(),
            scan_pages: ScanMode::default(),
            pool_eviction: Eviction::Auto,
            print_verbose_log: true,
            status_file: false,
            stats_sample_pages: 8,
            sync_spin_loops: 30,
            lru_old_blocks_pct: 37,
            lru_block_access_recency: 0,
            adaptive_flushing: true,
            btr_search_enabled: true,
            redo_log: true,
            key_format: KeyFormat::default(),
            rollback_segments: DEFAULT_ROLLBACK_SEGMENTS,
            page_format: PageFormat::default(),
            page_split: PageSplit::default(),
        }
    }

    /// The path of system data file `name`.
    pub fn data_file(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("{}{}", self.data_home, name))
    }

    /// The data home directory.
    pub fn data_dir(&self) -> PathBuf {
        PathBuf::from(&self.data_home)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_file_path_parsing() {
        let p = DataFilePath::parse("ibdata1:32M:autoextend").unwrap();
        assert_eq!(
            p.files,
            vec![DataFileSpec { name: "ibdata1".into(), size: 2048 }]
        );
        assert!(p.autoextend);
        let p = DataFilePath::parse("a:10M;b:1G:autoextend:max:2G").unwrap();
        assert_eq!(p.files[1].size, 1024 * 64);
        assert_eq!(p.max_last, 2048 * 64);
        let p = DataFilePath::parse("a:20971520").unwrap();
        assert_eq!(p.files[0].size, 20 * 64);
        assert!(!p.autoextend);
        assert!(DataFilePath::parse("a:10M:autoextend;b:10M").is_err());
        assert!(DataFilePath::parse("a").is_err());
        assert!(DataFilePath::parse("a:0M").is_err());
    }
}
