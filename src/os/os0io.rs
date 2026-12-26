//! Async I/O backend.
//!
//! The engine is async-first: every disk operation is an `async` call on an
//! [`IoBackend`] (open/create/delete) or an [`IoFile`] (positional
//! read/write, size, fsync). Backends are object safe and shared as
//! `Arc<dyn IoBackend>`.
//!
//! # Buffer ownership
//!
//! Reads and writes take and return *owned* buffers (`Vec<u8>`), the model
//! completion-based backends such as `io_uring` need. This also makes every
//! I/O future cancellation safe: if the future is dropped before completion
//! the in-flight operation keeps its own buffer, and no caller memory (in
//! particular no buffer-pool frame) is ever written after the caller stopped
//! waiting. Callers copy into their frame only after the future resolves.
//!
//! # Backends
//!
//! * [`StdIoBackend`] (default, macOS + Linux): blocking positional I/O via
//!   `std::os::unix::fs::FileExt`, executed on Tokio's blocking pool with
//!   [`tokio::task::spawn_blocking`]. Outside a Tokio runtime the operation
//!   runs inline on the calling thread, so the backend never requires a
//!   particular runtime handle.
//! * `io_uring` (Linux): **not implemented yet.** It is the intended second
//!   implementation of these traits; see `uring_backend`.

use std::{
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    ptr::NonNull,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

pub use crate::os::os0file::OpenFlags;
use crate::os::os0file::{
    CreateMode, OsError, OsErrorKind, OsFile, OsResult, os_dir_sync,
    os_file_delete,
};

/// A boxed, `Send` I/O future.
pub type IoFuture<'a, T> =
    Pin<Box<dyn Future<Output = OsResult<T>> + Send + 'a>>;

/// An open file.
pub trait IoFile: Send + Sync + fmt::Debug {
    /// The path the file was opened with.
    fn path(&self) -> &Path;

    /// Read exactly `buf.len()` bytes at `offset`; returns the filled
    /// buffer. A file that ends first yields [`OsErrorKind::ShortRead`].
    fn read_exact_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>>;

    /// Write all of `buf` at `offset`; returns the buffer for reuse.
    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>>;

    /// Read exactly `buf.len()` bytes at `offset` directly into the memory
    /// described by `buf`. See the module docs (*Raw I/O*).
    ///
    /// # Safety
    ///
    /// `buf` must be valid for writes of `buf.len()` bytes, and no other
    /// code may read or write that memory until the returned future has
    /// completed or been dropped (its `Drop` waits for the operation).
    unsafe fn read_exact_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture;

    /// Write `buf.len()` bytes from the memory described by `buf` at
    /// `offset`.
    ///
    /// # Safety
    ///
    /// `buf` must be valid for reads of `buf.len()` bytes, and no other code
    /// may write that memory until the returned future has completed or
    /// been dropped (its `Drop` waits for the operation).
    unsafe fn write_all_at_raw(&self, buf: RawBuf, offset: u64)
    -> RawIoFuture;

    /// Size of the file in bytes.
    fn size(&self) -> IoFuture<'static, u64>;

    /// Grow (zero-filled) or truncate the file to `size` bytes. See
    /// [`OsFile::set_size`] for the space of a file that grows.
    fn set_len(&self, size: u64) -> IoFuture<'static, ()>;

    /// Flush data and metadata to stable storage (`fsync`).
    fn fsync(&self) -> IoFuture<'static, ()>;

    /// Lock the file until it is closed; an error if it is locked already
    /// ([`OsFile::try_lock`]). Files that only one process can see
    /// (simulated ones) have no locks.
    fn try_lock(&self) -> IoFuture<'static, ()> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Gives the lock back ([`OsFile::unlock`]).
    fn unlock(&self) -> IoFuture<'static, ()> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// A file system: creates, opens and deletes [`IoFile`]s.
pub trait IoBackend: Send + Sync + fmt::Debug {
    /// Open or create `path` according to `mode`.
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>>;

    /// Open or create `path` according to `mode`, with the open `flags`
    /// of the flush method. Backends that do not model them (simulated
    /// files) ignore them.
    fn open_with(
        &self,
        path: PathBuf,
        mode: CreateMode,
        flags: OpenFlags,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        let _ = flags;
        self.open(path, mode)
    }

    /// Delete `path`.
    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()>;

    /// Makes the names in directory `path` durable (an empty path is the
    /// current directory): the files and directories created, renamed or
    /// deleted in it before the call. An fsync of a file does not promise
    /// that for its name.
    ///
    /// There is no default, so that no backend leaves it out by accident.
    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()>;

    // The operations on names below have the std file system as their
    // default; only a backend with files of its own replaces them.

    /// The entries of directory `path`, each with whether it is a
    /// directory, in no particular order.
    fn read_dir(
        &self,
        path: PathBuf,
    ) -> IoFuture<'static, Vec<(PathBuf, bool)>> {
        Box::pin(run_blocking(move || {
            std::fs::read_dir(&path)
                .and_then(|dir| {
                    dir.map(|e| e.map(|e| (e.path(), e.path().is_dir())))
                        .collect()
                })
                .map_err(|e| OsError::new("read_dir", &path, e))
        }))
    }

    /// Rename `from` to `to`.
    fn rename(&self, from: PathBuf, to: PathBuf) -> IoFuture<'static, ()> {
        Box::pin(run_blocking(move || {
            std::fs::rename(&from, to)
                .map_err(|e| OsError::new("rename", &from, e))
        }))
    }

    /// Create directory `path`; its parent must exist.
    fn create_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        Box::pin(run_blocking(move || {
            std::fs::create_dir(&path)
                .map_err(|e| OsError::new("create_dir", &path, e))
        }))
    }

    /// Remove the empty directory `path`.
    fn remove_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        Box::pin(run_blocking(move || {
            std::fs::remove_dir(&path)
                .map_err(|e| OsError::new("remove_dir", &path, e))
        }))
    }
}

/// Whether `dir` is where a file system check puts what it finds. Only root can
/// read it, and it is no database.
pub(crate) fn is_lost_and_found(dir: &Path) -> bool {
    dir.ends_with("lost+found")
}

/// The `*.ibd` files one directory below `data_dir`, sorted, and then those in
/// `data_dir` itself. 1.0.6 doesn't look for the latter, although a table that
/// was renamed to a name without a database has its file there. With
/// `skip_unreadable` a directory in it that cannot be read is left out,
/// otherwise it is an error, except for `lost+found`.
pub(crate) async fn find_ibd_files(
    backend: &dyn IoBackend,
    data_dir: &Path,
    skip_unreadable: bool,
) -> OsResult<Vec<PathBuf>> {
    let is_ibd = |p: &PathBuf| p.extension().is_some_and(|e| e == "ibd");
    let mut files = Vec::new();
    let mut top = Vec::new();
    for (db, is_dir) in backend.read_dir(data_dir.into()).await? {
        if !is_dir {
            top.extend(Some(db).filter(is_ibd));
            continue;
        }
        let lost_and_found = is_lost_and_found(&db);
        let entries = match backend.read_dir(db).await {
            Err(_) if skip_unreadable || lost_and_found => continue,
            r => r?,
        };
        files.extend(entries.into_iter().map(|(path, _)| path).filter(is_ibd));
    }
    files.sort();
    top.sort();
    files.extend(top);
    Ok(files)
}

/// A backend that opens every file of `inner` with `flags` added: the log
/// files (`O_SYNC`) or the data files (no cache) of a flush method.
#[derive(Debug, Clone)]
pub struct FlaggedBackend {
    inner: Arc<dyn IoBackend>,
    flags: OpenFlags,
}

impl FlaggedBackend {
    /// `inner`, or `inner` opening its files with `flags`.
    pub fn wrap(
        inner: Arc<dyn IoBackend>,
        flags: OpenFlags,
    ) -> Arc<dyn IoBackend> {
        if flags == OpenFlags::default() {
            inner
        } else {
            Arc::new(FlaggedBackend { inner, flags })
        }
    }
}

impl IoBackend for FlaggedBackend {
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        self.inner.open_with(path, mode, self.flags)
    }

    fn open_with(
        &self,
        path: PathBuf,
        mode: CreateMode,
        flags: OpenFlags,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        let flags = OpenFlags {
            sync: flags.sync || self.flags.sync,
            nocache: flags.nocache || self.flags.nocache,
        };
        self.inner.open_with(path, mode, flags)
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.inner.delete(path)
    }

    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.inner.sync_dir(path)
    }

    fn read_dir(
        &self,
        path: PathBuf,
    ) -> IoFuture<'static, Vec<(PathBuf, bool)>> {
        self.inner.read_dir(path)
    }

    fn rename(&self, from: PathBuf, to: PathBuf) -> IoFuture<'static, ()> {
        self.inner.rename(from, to)
    }

    fn create_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.inner.create_dir(path)
    }

    fn remove_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.inner.remove_dir(path)
    }
}

/// Run `f` on Tokio's blocking pool if a runtime is available, otherwise
/// inline. The returned future is cancellation safe: dropping it detaches
/// the blocking task, which finishes on its own with its own data.
async fn run_blocking<T, F>(f: F) -> OsResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> OsResult<T> + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => match handle.spawn_blocking(f).await {
            Ok(r) => r,
            Err(join) => Err(not_run(join)),
        },
        Err(_) => f(),
    }
}

fn not_run(join: tokio::task::JoinError) -> OsError {
    OsError {
        kind: match join.is_cancelled() {
            true => OsErrorKind::RuntimeEnded,
            false => OsErrorKind::Other,
        },
        op: "spawn_blocking",
        path: PathBuf::new(),
        source: std::io::Error::other(join.to_string()),
    }
}

/// A caller-owned memory range for raw I/O (address + length).
#[derive(Debug, Clone, Copy)]
pub struct RawBuf {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: a `RawBuf` is only an address and a length; dereferencing it is
// confined to the `unsafe` raw I/O methods, whose callers guarantee the
// memory is valid and exclusively available for the operation, from any
// thread.
unsafe impl Send for RawBuf {}
// SAFETY: as above; `&RawBuf` gives no access to the memory.
unsafe impl Sync for RawBuf {}

impl RawBuf {
    /// Describe `len` bytes at `ptr`. Creating a `RawBuf` is safe; using it
    /// for I/O is not (see [`IoFile::read_exact_at_raw`]).
    pub fn new(ptr: NonNull<u8>, len: usize) -> Self {
        Self { ptr, len }
    }

    /// Describe a slice. The borrow ends here; the raw I/O contract is
    /// what keeps the memory valid afterwards.
    pub fn from_slice(s: &mut [u8]) -> Self {
        let len = s.len();
        Self::new(NonNull::from(s).cast(), len)
    }

    /// The address.
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// The length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True if the length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Default)]
struct Completion {
    done: Mutex<bool>,
    cv: Condvar,
}

impl Completion {
    fn signal(&self) {
        *self.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.cv.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Signals completion when dropped, so a panicking operation still
/// releases a waiting `RawIoFuture::drop`.
struct SignalOnDrop(Arc<Completion>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        self.0.signal();
    }
}

/// Counts a call as pending until it is dropped. For the status variables, so
/// not Shuttle's atomics.
pub(crate) struct Pending<'a>(&'a AtomicU64);

impl<'a> Pending<'a> {
    pub(crate) fn new(n: &'a AtomicU64) -> Self {
        n.fetch_add(1, Ordering::Relaxed);
        Self(n)
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The future of a raw I/O operation. Unlike [`IoFuture`] it is *not*
/// detached on drop: dropping it blocks the current thread until the
/// in-flight operation has finished touching the caller's memory (at most
/// one positional read/write).
pub struct RawIoFuture {
    inner: IoFuture<'static, ()>,
    completion: Option<Arc<Completion>>,
}

impl RawIoFuture {
    /// Wrap a backend future. `completion` must be signalled by the
    /// operation when it no longer accesses the memory; `None` means the
    /// operation only runs while `inner` is polled.
    fn new(
        inner: IoFuture<'static, ()>,
        completion: Option<Arc<Completion>>,
    ) -> Self {
        Self { inner, completion }
    }
}

#[cfg(any(test, feature = "test-hooks"))]
impl RawIoFuture {
    /// Test backends: a raw future that touches the caller's memory only
    /// while it is being polled (so dropping it needs no wait).
    pub(crate) fn from_polled(inner: IoFuture<'static, ()>) -> Self {
        Self::new(inner, None)
    }
}

impl Future for RawIoFuture {
    type Output = OsResult<()>;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output> {
        let r = self.inner.as_mut().poll(cx);
        if r.is_ready() {
            // The operation has finished; nothing to wait for on drop.
            self.completion = None;
        }
        r
    }
}

impl Drop for RawIoFuture {
    fn drop(&mut self) {
        if let Some(c) = self.completion.take() {
            c.wait();
        }
    }
}

impl fmt::Debug for RawIoFuture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawIoFuture").finish_non_exhaustive()
    }
}

/// Run a raw operation like [`run_blocking`], but with a completion signal
/// that [`RawIoFuture`]'s `Drop` waits on.
fn run_blocking_raw<F>(f: F) -> RawIoFuture
where
    F: FnOnce() -> OsResult<()> + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let completion = Arc::new(Completion::default());
            let signal = SignalOnDrop(completion.clone());
            let join = handle.spawn_blocking(move || {
                let _signal = signal;
                f()
            });
            RawIoFuture::new(
                Box::pin(async move {
                    join.await.unwrap_or_else(|join| Err(not_run(join)))
                }),
                Some(completion),
            )
        }
        // No runtime: run inline, now. The memory is not touched afterwards.
        Err(_) => {
            let r = f();
            RawIoFuture::new(Box::pin(std::future::ready(r)), None)
        }
    }
}

/// [`IoFile`] over a blocking [`OsFile`].
#[derive(Debug)]
pub struct StdIoFile {
    file: Arc<OsFile>,
    path: PathBuf,
}

impl IoFile for StdIoFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn read_exact_at(
        &self,
        mut buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let f = self.file.clone();
        Box::pin(run_blocking(move || {
            f.read_exact_at(&mut buf, offset)?;
            Ok(buf)
        }))
    }

    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let f = self.file.clone();
        Box::pin(run_blocking(move || {
            f.write_all_at(&buf, offset)?;
            Ok(buf)
        }))
    }

    unsafe fn read_exact_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        let f = self.file.clone();
        run_blocking_raw(move || {
            // SAFETY: the caller of `read_exact_at_raw` guarantees `buf` is
            // valid for writes and unaliased until the `RawIoFuture`
            // completes or is dropped, and the future's `Drop` waits for
            // this closure to finish.
            let s = unsafe {
                std::slice::from_raw_parts_mut(buf.as_ptr(), buf.len())
            };
            f.read_exact_at(s, offset)
        })
    }

    unsafe fn write_all_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        let f = self.file.clone();
        run_blocking_raw(move || {
            // SAFETY: the caller of `write_all_at_raw` guarantees `buf` is
            // valid for reads and not written until the `RawIoFuture`
            // completes or is dropped; `Drop` waits for this closure.
            let s =
                unsafe { std::slice::from_raw_parts(buf.as_ptr(), buf.len()) };
            f.write_all_at(s, offset)
        })
    }

    fn size(&self) -> IoFuture<'static, u64> {
        let f = self.file.clone();
        Box::pin(run_blocking(move || f.size()))
    }

    fn set_len(&self, size: u64) -> IoFuture<'static, ()> {
        let f = self.file.clone();
        Box::pin(run_blocking(move || f.set_size(size)))
    }

    fn fsync(&self) -> IoFuture<'static, ()> {
        let f = self.file.clone();
        Box::pin(run_blocking(move || f.fsync()))
    }

    fn try_lock(&self) -> IoFuture<'static, ()> {
        let f = self.file.clone();
        Box::pin(run_blocking(move || f.try_lock()))
    }

    fn unlock(&self) -> IoFuture<'static, ()> {
        let f = self.file.clone();
        Box::pin(run_blocking(move || f.unlock()))
    }
}

/// The default backend: std positional I/O on Tokio's blocking pool.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdIoBackend;

impl IoBackend for StdIoBackend {
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        self.open_with(path, mode, OpenFlags::default())
    }

    fn open_with(
        &self,
        path: PathBuf,
        mode: CreateMode,
        flags: OpenFlags,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        Box::pin(run_blocking(move || {
            let file = Arc::new(OsFile::create_with(&path, mode, flags)?);
            Ok(Arc::new(StdIoFile { file, path }) as Arc<dyn IoFile>)
        }))
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        Box::pin(run_blocking(move || os_file_delete(&path)))
    }

    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        Box::pin(run_blocking(move || os_dir_sync(&path)))
    }
}

/// The backend used when none is configured.
pub fn default_backend() -> Arc<dyn IoBackend> {
    Arc::new(StdIoBackend)
}

/// A backend that the setting `io_backend` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IoBackendKind {
    /// [`StdIoBackend`].
    Std,
    /// `io_uring`, or [`StdIoBackend`] where it can't be used.
    IoUring,
}

impl IoBackendKind {
    /// The backend called `s`, if any.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "std" => Self::Std,
            "io_uring" => Self::IoUring,
            _ => return None,
        })
    }

    /// A new backend of this kind.
    pub(crate) fn backend(self) -> Arc<dyn IoBackend> {
        match self {
            Self::Std => default_backend(),
            Self::IoUring => uring_backend().unwrap_or_else(|e| {
                tracing::warn!(
                    "io_uring unavailable ({e}); falling back to the I/O \
                     backend std"
                );
                default_backend()
            }),
        }
    }
}

/// The `io_uring` backend, or why this system can't run it. There is none yet.
pub(crate) fn uring_backend() -> OsResult<Arc<dyn IoBackend>> {
    let e = std::io::Error::from(std::io::ErrorKind::Unsupported);
    Err(OsError::new("io_uring_setup", Path::new(""), e))
}
