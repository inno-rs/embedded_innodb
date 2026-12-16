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
//!   implementation of these traits; see the `IO_URING SLOT` marker below.

use std::{
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
};

use crate::os::os0file::{
    CreateMode, OsError, OsErrorKind, OsFile, OsResult, os_file_delete,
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

    /// Size of the file in bytes.
    fn size(&self) -> IoFuture<'static, u64>;

    /// Grow (zero-filled) or truncate the file to `size` bytes.
    fn set_len(&self, size: u64) -> IoFuture<'static, ()>;

    /// Flush data and metadata to stable storage (`fsync`).
    fn fsync(&self) -> IoFuture<'static, ()>;
}

/// A file system: creates, opens and deletes [`IoFile`]s.
pub trait IoBackend: Send + Sync + fmt::Debug {
    /// Open or create `path` according to `mode`.
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>>;

    /// Delete `path`.
    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()>;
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
            Err(join) => Err(OsError {
                kind: OsErrorKind::Other,
                op: "spawn_blocking",
                path: PathBuf::new(),
                source: std::io::Error::other(join.to_string()),
            }),
        },
        Err(_) => f(),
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
        Box::pin(run_blocking(move || {
            let file = Arc::new(OsFile::create(&path, mode)?);
            Ok(Arc::new(StdIoFile { file, path }) as Arc<dyn IoFile>)
        }))
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        Box::pin(run_blocking(move || os_file_delete(&path)))
    }
}

// IO_URING SLOT: a Linux `io_uring` backend implementing `IoBackend` /
// `IoFile` goes here (behind `#[cfg(target_os = "linux")]` and a cargo
// feature). The owned-buffer signatures above are designed for it.

/// The backend used when none is configured.
pub fn default_backend() -> Arc<dyn IoBackend> {
    Arc::new(StdIoBackend)
}

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// **Transitional.** Drive `fut` to completion on the current thread.
///
/// This exists only so that layers which are still synchronous (the legacy
/// buffer pool in this PR, and the redo log until the L3 rewrite) can call
/// the async `fil` API. It never touches a global runtime: with no Tokio
/// runtime on the thread, [`StdIoBackend`] runs inline and the future is
/// ready at once; inside a runtime the I/O runs on the blocking pool and this
/// thread parks until it completes. Do not call it from async code.
pub fn legacy_block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park();
    }
}
