//! The startup configuration of an engine instance (the `srv_*` globals
//! that `innobase_start_or_create` reads), parsed from the `ib_cfg_*`
//! variables.
//!
//! Sizes are in pages unless the name says otherwise.

use std::path::{Path, PathBuf};

use crate::{
    buf::pool::PoolImpl,
    innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE},
};

/// Pages per MiB.
pub const PAGES_PER_MB: u32 = (1024 * 1024 / UNIV_PAGE_SIZE) as u32;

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

/// `innodb_flush_method`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushMethod {
    /// `fsync` (the default).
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
    /// `srv_use_doublewrite_buf`.
    pub doublewrite: bool,
    /// `srv_use_checksums`.
    pub checksums: bool,
    /// `srv_force_recovery`.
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
}

impl SrvConfig {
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
            doublewrite: true,
            checksums: true,
            force_recovery: 0,
            io_capacity: 200,
            file_format: 0,
            flush_method: FlushMethod::Fsync,
            open_files: 300,
            max_dirty_pages_pct: 75,
            pool_impl: PoolImpl::Auto,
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
