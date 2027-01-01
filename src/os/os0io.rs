//! Async I/O backend.
//!
//! The engine is async-first: every disk operation is an `async` call on an
//! [`IoBackend`] (open/create/delete) or an [`IoFile`] (positional
//! read/write, size, fsync). Backends are object safe and shared as
//! `Arc<dyn IoBackend>`.
//!
//! # The contract
//!
//! What the engine relies on, and so what every backend must do. The tests in
//! `os0io_tests` check it, except for what only a power failure would show.
//!
//! **Buffers.** The owned calls take a `Vec<u8>` and return the same one. The
//! raw calls use memory of the caller, such as a frame of the buffer pool. A
//! call needs the `IoFile` only until it returns its future: the operation
//! itself keeps the file open.
//!
//! **The beginning.** An operation begins when it is called or when its future
//! is polled for the first time. Whoever wants several at once has to poll all
//! of them.
//!
//! **Dropped futures.** When the drop of a future returns, its operation is over
//! or never begins. So the drop can block its thread, for about as long as the
//! operation takes. A dropped write is done, or not, or in part. All threads
//! of the runtime can wait like this at the same time, so the end of an
//! operation must not need any of them. The operation keeps an owned buffer
//! until it is over, also if its future is forgotten and never dropped. The
//! memory of a raw call can't be protected like that.
//!
//! **Several operations on one file** may run at the same time, any number of
//! them, from any thread and in any order. A backend with a queue of limited
//! size lets the others wait, and doesn't fail. Callers never have two writes
//! of the same place at once, or two calls of [`IoFile::set_len`].
//!
//! **What an fsync covers.** All writes and changes of the size whose futures
//! had returned before the call of [`IoFile::fsync`]. Others may be missing,
//! also if they end before the fsync does. It covers no names, see
//! [`IoBackend::sync_dir`]. An error is returned to this caller, and the fsync
//! isn't tried again: the kernel reports an error only once, and what it
//! concerns is lost. With [`OpenFlags::sync`] a write is durable when its
//! future returns.
//!
//! **Short transfers, `EINTR` and `EAGAIN`** stay inside the backend, which goes
//! on until all is read or written. A read that meets the end of the file is
//! [`OsErrorKind::ShortRead`]. An operation on an empty buffer does nothing and
//! works at any offset. A write beyond the end makes the file longer, with
//! zeros in the gap.
//!
//! **Errors.** After an error the buffer is gone or undefined, and a write may
//! be done in part. The path is that of the file. These kinds make a
//! difference to the engine, so [`OsError::new`] has to get the error of the
//! system:
//!
//! * [`OsErrorKind::DiskFull`]: the engine goes on after a failed write of a
//!   page, and writes it again later. After any other error it writes no page
//!   any more.
//! * [`OsErrorKind::NotFound`] and [`OsErrorKind::AlreadyExists`]: decide
//!   whether a database is new, and whether a name is free.
//! * [`OsErrorKind::RuntimeEnded`]: the operation has not begun, and never
//!   will. It isn't logged.
//!
//! **The runtime.** All operations also work without a Tokio runtime. They may
//! block the calling thread then. They need neither the time nor the I/O driver
//! of a runtime. On one that has ended, an operation is done or fails with
//! [`OsErrorKind::RuntimeEnded`], but it never waits for ever.
//!
//! The end of a runtime drops the futures of its tasks, and so no operation of a
//! task is running any more once the task is gone. The engine relies on that:
//! its tasks keep the lock on its files, and the next engine may write the same
//! files when the lock is free. `Runtime::shutdown_background` doesn't wait for
//! the tasks, but the lock stays until the last of them is gone.
//!
//! # Backends
//!
//! * [`StdIoBackend`] (default, macOS + Linux): blocking positional I/O via
//!   `std::os::unix::fs::FileExt`, executed on Tokio's blocking pool with
//!   [`tokio::task::spawn_blocking`]. At most [`MAX_WRITERS`] threads write to
//!   a file through the page cache. Outside a Tokio runtime the operation
//!   runs inline on the calling thread, so the backend never requires a
//!   particular runtime handle.
//! * `os0uring::UringBackend` (Linux): reads, writes and fsyncs go through an
//!   `io_uring` with a thread of its own, the rest is as above.

use std::{
    cell::Cell,
    collections::VecDeque,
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

#[cfg(all(test, innodb_shuttle))]
use shuttle::thread_local;

/// What a thread may do for the call that it polls.
#[derive(Clone, Copy, PartialEq)]
enum Waits {
    /// It must not wait for the disk.
    Never,
    /// It may ([`is_own_thread`]).
    IfAsked,
    /// It does all I/O itself ([`with_io_here`]).
    ForAll,
}

thread_local! {
    static WAITS: Cell<Waits> = const { Cell::new(Waits::Never) };
}

fn with_waits<R>(waits: Waits, f: impl FnOnce() -> R) -> R {
    struct Restore(Waits);
    impl Drop for Restore {
        fn drop(&mut self) {
            WAITS.with(|w| w.set(self.0));
        }
    }
    let _restore = Restore(WAITS.with(|w| w.replace(waits)));
    f()
}

/// Runs `f`. If `is_own`, this thread belongs to the call that `f` polls, so
/// that call may wait for the disk here. Otherwise it may not. That is also so
/// on every thread outside of this function.
pub fn with_own_thread<R>(is_own: bool, f: impl FnOnce() -> R) -> R {
    with_waits(if is_own { Waits::IfAsked } else { Waits::Never }, f)
}

/// Runs `f`, which polls something on a thread that may wait for the disk. The
/// `std` backend does all calls that begin in it at once on this thread.
pub(crate) fn with_io_here<R>(f: impl FnOnce() -> R) -> R {
    debug_assert!(is_own_thread());
    with_waits(Waits::ForAll, f)
}

/// Whether the call that is polled may wait for the disk on this thread
/// ([`with_own_thread`]).
pub fn is_own_thread() -> bool {
    WAITS.with(Cell::get) != Waits::Never
}

/// A boxed, `Send` I/O future.
pub type IoFuture<'a, T> =
    Pin<Box<dyn Future<Output = OsResult<T>> + Send + 'a>>;

/// An open file.
pub trait IoFile: Send + Sync + fmt::Debug {
    /// The path the file was opened with.
    fn path(&self) -> &Path;

    /// Read exactly `buf.len()` bytes at `offset`; returns the filled
    /// buffer. A file that ends first yields [`OsErrorKind::ShortRead`]. Dropping
    /// the future waits for the operation.
    fn read_exact_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>>;

    /// Write all of `buf` at `offset`; returns the buffer for reuse. Dropping
    /// the future waits for the operation. After that, or after an error, the
    /// write can be done in part.
    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>>;

    /// Read exactly `buf.len()` bytes at `offset` directly into the memory
    /// described by `buf`. A file that ends first yields
    /// [`OsErrorKind::ShortRead`]. Dropping the future waits for the
    /// operation, and what the memory has then is undefined.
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

    /// Reads `buf.len()` bytes at `offset` on the calling thread if the system
    /// has them in its cache, and returns whether it did. It never waits for the
    /// disk. After `false` the memory is undefined, and only
    /// [`IoFile::read_exact_at_raw`] tells what is wrong, if anything is. A
    /// backend doesn't need to have this.
    ///
    /// # Safety
    ///
    /// During the call, `buf` must be valid for writes of `buf.len()` bytes,
    /// and no other code may read or write that memory.
    unsafe fn read_cached_raw(&self, _buf: RawBuf, _offset: u64) -> bool {
        false
    }

    /// Like [`IoFile::read_exact_at_raw`], but reads on the calling thread, which
    /// waits for the disk ([`is_own_thread`]). `None` if the backend doesn't
    /// have this.
    ///
    /// # Safety
    ///
    /// As for [`IoFile::read_cached_raw`].
    unsafe fn read_here_raw(
        &self,
        _buf: RawBuf,
        _offset: u64,
    ) -> Option<OsResult<()>> {
        None
    }

    /// Whether the calls that begin in [`with_io_here`] are done at once, on the
    /// calling thread.
    fn runs_here(&self) -> bool {
        false
    }

    /// Write `buf.len()` bytes from the memory described by `buf` at
    /// `offset`. Dropping the future waits for the operation.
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
    /// [`OsFile::set_size`] for the space of a file that grows. One call at a
    /// time: a late one with a smaller size cuts the file.
    fn set_len(&self, size: u64) -> IoFuture<'static, ()>;

    /// Flush data and metadata to stable storage (`fsync`): the writes whose
    /// futures had returned before this call, and maybe others. The caller
    /// must take an error for the loss of all of them, because a later call
    /// can succeed without them.
    fn fsync(&self) -> IoFuture<'static, ()>;

    /// Lock the file until it is closed, which is when the last handle and the
    /// last operation are gone; an error if it is locked already, also by
    /// this process ([`OsFile::try_lock`]). Files that only one process can see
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
/// inline, as in [`with_io_here`]. Dropping the returned future waits for `f` if it has begun: whoever
/// drops it may give up the lock on the files next. Otherwise `f` never runs,
/// and there is nothing to wait for, also if Tokio has thrown the task away.
pub(super) async fn run_blocking<T, F>(f: F) -> OsResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> OsResult<T> + Send + 'static,
{
    run_blocking_in(None, f).await
}

/// [`run_blocking`], in the `queue` if there is one.
async fn run_blocking_in<T, F>(
    queue: Option<Arc<WriteQueue>>,
    f: F,
) -> OsResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> OsResult<T> + Send + 'static,
{
    let is_here = WAITS.with(Cell::get) == Waits::ForAll;
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if !is_here => {
            let completion = Arc::new(Completion::default());
            let signal = SignalOnDrop(completion.clone());
            let f = Arc::new(Mutex::new(Some(f)));
            let _over = EndOnDrop { f: f.clone(), completion };
            let r = start(&handle, queue, move || {
                let _signal = signal;
                take(&f).map(|f| f()).transpose()
            });
            r.await.map(|r| r.expect("only a drop takes `f` away"))
        }
        _ => f(),
    }
}

/// Begins `f` on the blocking pool of `handle`, or puts it into the `queue`.
fn start<T, F>(
    handle: &tokio::runtime::Handle,
    queue: Option<Arc<WriteQueue>>,
    f: F,
) -> IoFuture<'static, T>
where
    T: Send + 'static,
    F: FnOnce() -> OsResult<T> + Send + 'static,
{
    let Some(queue) = queue else {
        let task = handle.spawn_blocking(f);
        return Box::pin(async move {
            task.await.unwrap_or_else(|join| Err(not_run(join)))
        });
    };
    let (result, done) = tokio::sync::oneshot::channel();
    queue.push(handle, Box::new(move || drop(result.send(f()))));
    Box::pin(async move { done.await.expect("a writer does each write") })
}

/// The most threads that write to one file through the page cache. ext4 lets
/// only one write to a file at a time, so more of them only cost processor
/// time. Waking a thread for each write also costs more than the write itself.
pub(super) const MAX_WRITERS: usize = 2;

/// The writes of a file that wait for one of its writers.
#[derive(Default)]
pub(super) struct WriteQueue(Mutex<Waiting>);

#[derive(Default)]
struct Waiting {
    writes: VecDeque<Box<dyn FnOnce() + Send>>,
    n_writers: usize,
}

impl WriteQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets a writer do `write`, which must not wait for another one.
    pub(super) fn push(
        self: &Arc<Self>,
        handle: &tokio::runtime::Handle,
        write: Box<dyn FnOnce() + Send>,
    ) {
        let mut waiting = self.lock();
        waiting.writes.push_back(write);
        if waiting.n_writers < MAX_WRITERS {
            waiting.n_writers += 1;
            drop(waiting);
            let writer = Writer(self.clone());
            handle.spawn_blocking(move || drop(writer));
        }
    }
}

impl fmt::Debug for WriteQueue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteQueue").finish_non_exhaustive()
    }
}

/// Does what is in the queue when it is dropped. So that also happens if the
/// runtime ends and throws it away: the queue can have writes of others.
struct Writer(Arc<WriteQueue>);

impl Drop for Writer {
    fn drop(&mut self) {
        loop {
            let mut waiting = self.0.lock();
            let Some(write) = waiting.writes.pop_front() else {
                waiting.n_writers -= 1;
                return;
            };
            drop(waiting);
            write();
        }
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
pub(super) struct Completion {
    done: Mutex<bool>,
    cv: Condvar,
}

impl Completion {
    fn signal(&self) {
        *self.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cv.notify_all();
    }

    pub(super) fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.cv.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Signals completion when dropped, so a panicking operation still
/// releases a waiting `RawIoFuture::drop`.
pub(super) struct SignalOnDrop(pub(super) Arc<Completion>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        self.0.signal();
    }
}

fn take<F>(f: &Mutex<Option<F>>) -> Option<F> {
    f.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Makes sure that `f` is over, or never begins, when this is dropped.
struct EndOnDrop<F> {
    f: Arc<Mutex<Option<F>>>,
    completion: Arc<Completion>,
}

impl<F> Drop for EndOnDrop<F> {
    fn drop(&mut self) {
        if take(&self.f).is_none() {
            self.completion.wait();
        }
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

/// The future of a raw I/O operation. Dropping it blocks the current thread
/// until the in-flight operation has finished touching the caller's memory
/// (at most one positional read/write).
pub struct RawIoFuture {
    inner: IoFuture<'static, ()>,
    completion: Option<Arc<Completion>>,
}

impl RawIoFuture {
    /// Wrap a backend future. `completion` must be signalled by the
    /// operation when it no longer accesses the memory; `None` means the
    /// operation only runs while `inner` is polled, or that dropping `inner`
    /// waits for it.
    pub(super) fn new(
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
/// that [`RawIoFuture`]'s `Drop` waits on, and in the `queue` if there is one.
fn run_blocking_raw<F>(queue: Option<Arc<WriteQueue>>, f: F) -> RawIoFuture
where
    F: FnOnce() -> OsResult<()> + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let completion = Arc::new(Completion::default());
            let signal = SignalOnDrop(completion.clone());
            let inner = start(&handle, queue, move || {
                let _signal = signal;
                f()
            });
            RawIoFuture::new(inner, Some(completion))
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
    pub(super) file: Arc<OsFile>,
    pub(super) path: PathBuf,
    /// If its writes go to the page cache only. The others wait for the disk,
    /// which can do many at once.
    pub(super) writes: Option<Arc<WriteQueue>>,
}

impl IoFile for StdIoFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn runs_here(&self) -> bool {
        true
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
        Box::pin(run_blocking_in(self.writes.clone(), move || {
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
        run_blocking_raw(None, move || {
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

    unsafe fn read_cached_raw(&self, buf: RawBuf, offset: u64) -> bool {
        // SAFETY: the caller guarantees that `buf` is valid for writes and
        // unaliased during this call.
        let s =
            unsafe { std::slice::from_raw_parts_mut(buf.as_ptr(), buf.len()) };
        self.file.read_cached_at(s, offset)
    }

    unsafe fn read_here_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> Option<OsResult<()>> {
        // SAFETY: as in `read_cached_raw`.
        let s =
            unsafe { std::slice::from_raw_parts_mut(buf.as_ptr(), buf.len()) };
        Some(self.file.read_exact_at(s, offset))
    }

    unsafe fn write_all_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        let f = self.file.clone();
        run_blocking_raw(self.writes.clone(), move || {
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
            let cached = !flags.sync && !flags.nocache;
            let writes = cached.then(Default::default);
            Ok(Arc::new(StdIoFile { file, path, writes }) as Arc<dyn IoFile>)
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

/// The `io_uring` backend, or why this system can't run it.
#[cfg(target_os = "linux")]
pub(crate) fn uring_backend() -> OsResult<Arc<dyn IoBackend>> {
    Ok(Arc::new(crate::os::os0uring::UringBackend::new()?))
}

/// The `io_uring` backend, which only Linux has.
#[cfg(not(target_os = "linux"))]
pub(crate) fn uring_backend() -> OsResult<Arc<dyn IoBackend>> {
    let e = std::io::Error::from(std::io::ErrorKind::Unsupported);
    Err(OsError::new("io_uring_setup", Path::new(""), e))
}
