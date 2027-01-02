//! Blocking, positional file primitives and the `os` error type.
//!
//! ref: os/os0file.c (`os_file_create`, `os_file_read`, `os_file_write`,
//! `os_file_set_size`, `os_file_flush`, `os_file_delete`).
//!
//! [`OsFile`] is the *blocking* building block that the default async
//! backend ([`crate::os::os0io::StdIoBackend`]) runs on Tokio's blocking pool.
//! Engine code does not call it directly; it goes through the async
//! [`crate::os::os0io::IoBackend`] / [`crate::os::os0io::IoFile`] traits.
//!
//! Reads and writes are *positional* (`pread`/`pwrite` on Unix), so an
//! [`OsFile`] has no shared seek cursor and can be used from many threads at
//! once through `&self`.
//!
//! Every fallible operation returns [`OsResult`]. No function in this module
//! panics on an I/O error; short reads (EOF before the buffer is filled) and
//! short writes are reported as errors, never as silent partial transfers.

use std::{
    fmt,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use strum_macros::Display;

#[cfg(target_os = "linux")]
use super::os0direct::Direct;
use crate::innodb::innodb0types::DbErr;

/// Classification of an operating-system file error.
///
/// ref: os/os0file.c `os_file_get_last_error` (`OS_FILE_NOT_FOUND`,
/// `OS_FILE_DISK_FULL`, `OS_FILE_ALREADY_EXISTS`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
pub enum OsErrorKind {
    /// The file does not exist (`OS_FILE_NOT_FOUND`).
    NotFound,
    /// The file already exists (`OS_FILE_ALREADY_EXISTS`).
    AlreadyExists,
    /// The device is full (`OS_FILE_DISK_FULL`), or the user may not use more
    /// of it.
    DiskFull,
    /// Permission denied.
    AccessDenied,
    /// The file ended before the whole buffer could be read.
    ShortRead,
    /// The kernel accepted fewer bytes than requested and then refused more.
    ShortWrite,
    /// The operation was not run, because the tokio runtime has ended.
    RuntimeEnded,
    /// Any other I/O error (`OS_FILE_ERROR_NOT_SPECIFIED`).
    Other,
}

/// An error returned by the `os` layer.
#[derive(Debug)]
pub struct OsError {
    /// What went wrong, independent of the platform error code.
    pub kind: OsErrorKind,
    /// The operation that failed, e.g. `"read"`.
    pub op: &'static str,
    /// The file the operation was applied to.
    pub path: PathBuf,
    /// The underlying OS error.
    pub source: io::Error,
}

impl OsError {
    pub(crate) fn new(
        op: &'static str,
        path: &Path,
        source: io::Error,
    ) -> Self {
        let kind = match source.kind() {
            io::ErrorKind::NotFound => OsErrorKind::NotFound,
            io::ErrorKind::AlreadyExists => OsErrorKind::AlreadyExists,
            io::ErrorKind::PermissionDenied => OsErrorKind::AccessDenied,
            io::ErrorKind::UnexpectedEof => OsErrorKind::ShortRead,
            io::ErrorKind::WriteZero => OsErrorKind::ShortWrite,
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
                OsErrorKind::DiskFull
            }
            _ => OsErrorKind::Other,
        };
        Self { kind, op, path: path.to_path_buf(), source }
    }

    /// Logs the error and what follows from it. The end of the runtime is no
    /// error that a user has to know of: mostly the process ends, too.
    pub(crate) fn report(self, what: &str) -> DbErr {
        if self.kind != OsErrorKind::RuntimeEnded {
            tracing::error!("{self}: {what}");
        }
        self.code()
    }

    /// The engine error code (`db_err` / `ib_err_t`), for an error that is
    /// logged already.
    ///
    /// ref: fil/fil0fil.c, which turns a full disk into `DB_OUT_OF_FILE_SPACE`
    /// and every other I/O failure into `DB_ERROR`-class codes.
    pub(crate) fn code(&self) -> DbErr {
        match self.kind {
            OsErrorKind::DiskFull => DbErr::OutOfFileSpace,
            OsErrorKind::NotFound => DbErr::TablespaceDeleted,
            _ => DbErr::IoError,
        }
    }
}

impl fmt::Display for OsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} failed on '{}': {} ({})",
            self.op,
            self.path.display(),
            self.kind,
            self.source
        )
    }
}

impl std::error::Error for OsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Logs the error, because the code has neither the file nor the reason. See
/// [`OsError::code`].
impl From<OsError> for DbErr {
    fn from(e: OsError) -> Self {
        if e.kind != OsErrorKind::RuntimeEnded {
            tracing::error!("{e}");
        }
        e.code()
    }
}

/// Result type of the `os` layer.
pub type OsResult<T> = Result<T, OsError>;

/// How to open or create a file.
///
/// ref: include/os0file.h `OS_FILE_OPEN`, `OS_FILE_CREATE`,
/// `OS_FILE_OVERWRITE`, `OS_FILE_OPEN_RAW`, `OS_FILE_CREATE_PATH`.
// Variant names mirror the original InnoDB constants.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateMode {
    /// Open an existing file; fail with [`OsErrorKind::NotFound`] if absent.
    OsFileOpen,
    /// Create a new file; fail with [`OsErrorKind::AlreadyExists`] if present.
    OsFileCreate,
    /// Create a new file, truncating an existing one.
    OsFileOverwrite,
    /// Open an existing raw device (treated like `OsFileOpen`).
    OsFileRaw,
    /// Like `OsFileCreate`, but first create missing parent directories.
    OsFileCreatePath,
}

/// The kind of I/O request (kept for the `fil` layer's bookkeeping).
///
/// The `Async*` variants are accepted for source compatibility with the
/// reference API, but are executed synchronously.
#[derive(Display, PartialEq, Eq, Clone, Copy, Debug)]
pub enum IORequest {
    /// No I/O operation.
    None,
    /// Asynchronous read (executed synchronously).
    AsyncRead,
    /// Asynchronous write (executed synchronously).
    AsyncWrite,
    /// Asynchronous log read (executed synchronously).
    AsyncLogRead,
    /// Asynchronous log write (executed synchronously).
    AsyncLogWrite,
    /// Synchronous read.
    SyncRead,
    /// Synchronous write.
    SyncWrite,
    /// Synchronous log read.
    SyncLogRead,
    /// Synchronous log write.
    SyncLogWrite,
}

impl IORequest {
    /// True for every read variant.
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            IORequest::AsyncRead
                | IORequest::SyncRead
                | IORequest::AsyncLogRead
                | IORequest::SyncLogRead
        )
    }

    /// True for every write variant.
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            IORequest::AsyncWrite
                | IORequest::SyncWrite
                | IORequest::AsyncLogWrite
                | IORequest::SyncLogWrite
        )
    }

    /// True for log reads.
    pub fn is_log_read(&self) -> bool {
        matches!(self, IORequest::AsyncLogRead | IORequest::SyncLogRead)
    }

    /// True for log writes.
    pub fn is_log_write(&self) -> bool {
        matches!(self, IORequest::AsyncLogWrite | IORequest::SyncLogWrite)
    }

    /// True for the `Sync*` variants.
    pub fn is_sync(&self) -> bool {
        matches!(
            self,
            IORequest::SyncRead
                | IORequest::SyncWrite
                | IORequest::SyncLogRead
                | IORequest::SyncLogWrite
        )
    }
}

/// Open options beyond the [`CreateMode`] that `innodb_flush_method`
/// asks for (`os_file_create` with `srv_unix_file_flush_method`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenFlags {
    /// Open with `O_SYNC`: every write is durable when it returns (1.0.6
    /// opens the log files so with `O_DSYNC`).
    pub sync: bool,
    /// Bypass the OS page cache (1.0.6 `os_file_set_nocache` on the data
    /// files with `O_DIRECT`), on Linux with `O_DIRECT` (see
    /// `os0direct`), on macOS with `F_NOCACHE`. A no-op on other systems. If
    /// the file system refuses, the file is used with the cache.
    pub nocache: bool,
}

/// An open file with blocking, positional I/O. `&self` is enough and an
/// `OsFile` may be shared between threads (it is `Send + Sync`).
#[derive(Debug)]
pub struct OsFile {
    pub(super) file: File,
    pub(super) path: PathBuf,
    /// Set if the file was opened for direct I/O, and the system agreed.
    #[cfg(target_os = "linux")]
    pub(super) direct: Option<Direct>,
}

impl OsFile {
    /// Open or create `path` according to `mode`.
    ///
    /// ref: os/os0file.c `os_file_create`.
    pub fn create(path: impl AsRef<Path>, mode: CreateMode) -> OsResult<Self> {
        Self::create_with(path, mode, OpenFlags::default())
    }

    /// [`create`](Self::create) with the `flags` of the flush method.
    ///
    /// ref: os/os0file.c `os_file_create` (`O_SYNC` for log files with
    /// `O_DSYNC`, `os_file_set_nocache` for data files with `O_DIRECT`).
    pub fn create_with(
        path: impl AsRef<Path>,
        mode: CreateMode,
        flags: OpenFlags,
    ) -> OsResult<Self> {
        let path = path.as_ref();
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        #[cfg(unix)]
        if flags.sync {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_SYNC);
        }
        match mode {
            CreateMode::OsFileOpen | CreateMode::OsFileRaw => {}
            CreateMode::OsFileCreate => {
                opts.create_new(true);
            }
            CreateMode::OsFileOverwrite => {
                opts.create(true).truncate(true);
            }
            CreateMode::OsFileCreatePath => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| OsError::new("create_dir", parent, e))?;
                }
                opts.create_new(true);
            }
        }
        let file =
            opts.open(path).map_err(|e| OsError::new("open", path, e))?;
        #[cfg(not(target_os = "linux"))]
        if flags.nocache {
            sys::set_nocache(&file, path);
        }
        Ok(Self {
            #[cfg(target_os = "linux")]
            direct: match flags.nocache {
                true => Direct::start(&file, path),
                false => None,
            },
            file,
            path: path.to_path_buf(),
        })
    }

    /// The path this file was opened with.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read exactly `buf.len()` bytes starting at byte `offset`.
    ///
    /// A file that ends before the buffer is filled yields
    /// [`OsErrorKind::ShortRead`]; the contents of `buf` are then unspecified.
    ///
    /// ref: os/os0file.c `os_file_read` / `os_file_pread`.
    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> OsResult<()> {
        #[cfg(target_os = "linux")]
        if self.direct.is_some() {
            return self
                .read_direct(buf, offset)
                .map_err(|e| OsError::new("read", &self.path, e));
        }
        sys::read_exact_at(&self.file, buf, offset)
            .map_err(|e| OsError::new("read", &self.path, e))
    }

    /// Reads `buf` if the system has all of it in its page cache, and returns
    /// whether it did. It never waits for the disk, so it needs no thread of
    /// its own. After `false`, which also stands for every error, `buf` is
    /// undefined and the ordinary read has to follow.
    ///
    /// Linux has that for most file systems, but not for tmpfs.
    pub fn read_cached_at(&self, buf: &mut [u8], offset: u64) -> bool {
        #[cfg(target_os = "linux")]
        if self.direct.is_none() {
            use std::os::fd::AsRawFd;
            let io = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            // SAFETY: a file descriptor owned by `self.file`, and one buffer
            // that is valid for writes of its length during the call.
            let n = unsafe {
                libc::preadv2(
                    self.file.as_raw_fd(),
                    &io,
                    1,
                    offset as libc::off_t,
                    libc::RWF_NOWAIT,
                )
            };
            // Linux 5.9 and 5.10 can return 0 before the end of the file (see
            // BUGS in readv(2)), so less than all never means the end.
            return n == buf.len() as isize;
        }
        let _ = (buf, offset);
        false
    }

    /// Write all of `buf` starting at byte `offset`, extending the file if
    /// needed.
    ///
    /// ref: os/os0file.c `os_file_write` / `os_file_pwrite`.
    pub fn write_all_at(&self, buf: &[u8], offset: u64) -> OsResult<()> {
        #[cfg(target_os = "linux")]
        if self.direct.is_some() {
            return self
                .write_direct(buf, offset)
                .map_err(|e| OsError::new("write", &self.path, e));
        }
        sys::write_all_at(&self.file, buf, offset)
            .map_err(|e| OsError::new("write", &self.path, e))
    }

    /// Current size of the file in bytes.
    ///
    /// ref: os/os0file.c `os_file_get_size`.
    pub fn size(&self) -> OsResult<u64> {
        self.file
            .metadata()
            .map(|m| m.len())
            .map_err(|e| OsError::new("stat", &self.path, e))
    }

    /// Set the file size to `size` bytes. Growing the file fills the new
    /// area with zeros and takes the space for it, so that a full disk shows
    /// here and not when a page is written; shrinking truncates. After an
    /// error the file can have grown in part.
    ///
    /// ref: os/os0file.c `os_file_set_size` (which writes zero blocks).
    pub fn set_size(&self, size: u64) -> OsResult<()> {
        let len = self.size()?;
        let r = if size > len {
            sys::grow(&self.file, len, size)
        } else {
            self.file.set_len(size)
        };
        r.map_err(|e| OsError::new("set_len", &self.path, e))
    }

    /// Flush file data and metadata to stable storage (`fsync`).
    ///
    /// ref: os/os0file.c `os_file_flush`.
    pub fn fsync(&self) -> OsResult<()> {
        self.file.sync_all().map_err(|e| OsError::new("fsync", &self.path, e))
    }

    /// Lock the file until it is closed. Fails if another open file has the
    /// lock, in this process or another one.
    ///
    /// ref: os/os0file.c `os_file_lock`, whose `fcntl` lock is not seen by
    /// the own process, and is lost when the process closes any other
    /// descriptor of the file.
    pub fn try_lock(&self) -> OsResult<()> {
        self.file
            .try_lock()
            .map_err(|e| OsError::new("lock", &self.path, e.into()))
    }

    /// Gives the lock back. Closing the file isn't always enough: a child
    /// process has a copy of the descriptor until it calls `exec`.
    pub fn unlock(&self) -> OsResult<()> {
        self.file.unlock().map_err(|e| OsError::new("unlock", &self.path, e))
    }

    /// Flush file data (not necessarily metadata) to stable storage
    /// (`fdatasync`).
    pub fn sync_data(&self) -> OsResult<()> {
        self.file
            .sync_data()
            .map_err(|e| OsError::new("fdatasync", &self.path, e))
    }
}

#[cfg(unix)]
impl std::os::fd::AsRawFd for OsFile {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }
}

/// Makes the names in directory `path` durable; an empty path is the current
/// directory. Not in 1.0.6, which never does this.
///
/// Some file systems refuse to sync a directory; there is nothing more to do
/// on those. Windows has no such call for a directory, and NTFS keeps names in
/// its journal, so this does nothing there.
pub fn os_dir_sync(path: impl AsRef<Path>) -> OsResult<()> {
    let path = path.as_ref();
    #[cfg(unix)]
    {
        let dir =
            if path.as_os_str().is_empty() { Path::new(".") } else { path };
        let r = File::open(dir).and_then(|d| d.sync_all());
        if let Err(e) = r
            && !matches!(
                e.raw_os_error(),
                Some(libc::EINVAL | libc::EBADF | libc::ENOTSUP)
            )
        {
            return Err(OsError::new("sync_dir", path, e));
        }
    }
    let _ = path;
    Ok(())
}

/// Delete the file at `path`.
///
/// ref: os/os0file.c `os_file_delete`.
pub fn os_file_delete(path: impl AsRef<Path>) -> OsResult<()> {
    let path = path.as_ref();
    std::fs::remove_file(path).map_err(|e| OsError::new("delete", path, e))
}

/// Returns true if `path` exists.
pub fn os_file_exists(path: impl AsRef<Path>) -> bool {
    path.as_ref().exists()
}

#[cfg(unix)]
mod sys {
    use std::{fs::File, io, os::unix::fs::FileExt};

    pub(super) fn read_exact_at(
        f: &File,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<()> {
        f.read_exact_at(buf, offset)
    }

    pub(super) fn write_all_at(
        f: &File,
        buf: &[u8],
        offset: u64,
    ) -> io::Result<()> {
        f.write_all_at(buf, offset)
    }

    /// Grows `f` from `len` to `size` bytes and reserves the space, unless
    /// the file system can't do that. `posix_fallocate` would write to each
    /// block then.
    #[cfg(target_os = "linux")]
    pub(super) fn grow(f: &File, len: u64, size: u64) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let (offset, n) = (len as libc::off_t, (size - len) as libc::off_t);
        loop {
            // SAFETY: a file descriptor owned by `f`, which stays open for
            // the duration of the call.
            if unsafe { libc::fallocate(f.as_raw_fd(), 0, offset, n) } == 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EOPNOTSUPP | libc::ENOSYS) => {
                    return f.set_len(size);
                }
                _ => return Err(e),
            }
        }
    }

    /// The same without the space.
    #[cfg(not(target_os = "linux"))]
    pub(super) fn grow(f: &File, _len: u64, size: u64) -> io::Result<()> {
        f.set_len(size)
    }

    /// ref: os/os0file.c `os_file_set_nocache`: a failure is reported and
    /// the file used with the cache.
    #[cfg(target_os = "macos")]
    pub(super) fn set_nocache(f: &File, path: &std::path::Path) {
        use std::os::fd::AsRawFd;
        // SAFETY: `fcntl(F_NOCACHE)` on a file descriptor owned by `f`,
        // which stays open for the duration of the call.
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1) } == -1 {
            tracing::warn!(
                "failed to set F_NOCACHE on {}: {}",
                path.display(),
                io::Error::last_os_error()
            );
        }
    }

    /// See [`super::OpenFlags::nocache`]: a no-op here.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(super) fn set_nocache(_f: &File, _path: &std::path::Path) {}
}

#[cfg(windows)]
mod sys {
    use std::{fs::File, io, os::windows::fs::FileExt};

    /// Grows `f` to `size` bytes.
    pub(super) fn grow(f: &File, _len: u64, size: u64) -> io::Result<()> {
        f.set_len(size)
    }

    /// See [`super::OpenFlags::nocache`]: a no-op here.
    pub(super) fn set_nocache(_f: &File, _path: &std::path::Path) {}

    pub(super) fn read_exact_at(
        f: &File,
        mut buf: &mut [u8],
        mut offset: u64,
    ) -> io::Result<()> {
        while !buf.is_empty() {
            match f.seek_read(buf, offset) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "failed to fill whole buffer",
                    ));
                }
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub(super) fn write_all_at(
        f: &File,
        mut buf: &[u8],
        mut offset: u64,
    ) -> io::Result<()> {
        while !buf.is_empty() {
            match f.seek_write(buf, offset) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write whole buffer",
                    ));
                }
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
