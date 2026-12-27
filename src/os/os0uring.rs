//! The I/O backend for Linux that uses `io_uring`.
//!
//! Reads, writes and fsyncs go through one ring. Everything else (opening,
//! renaming, deleting, locking and growing files) is done as
//! [`StdIoBackend`] does it.
//!
//! # The thread of the ring
//!
//! Whoever reads or writes puts an [`Op`] into the [`Inbox`] under a short lock
//! and wakes the ring's thread, which submits it, collects its completion and
//! wakes the task. Only this thread touches the ring.
//!
//! The callers don't submit by themselves, because Linux ties an operation to
//! the thread that submitted it. If that thread ends, as those of a Tokio
//! runtime do, the operation can fail. In an experiment on Linux 7.0 (ext4),
//! 64 threads submitted 32 operations each to one ring under a lock, and ended.
//! Of the 2048 reads that weren't cached, 1376 failed with `EFAULT`, and of
//! the 2048 buffered writes 1312 failed with `ECANCELED`. The ring's thread
//! lives until all operations are over, so none of this happens, whatever
//! becomes of the callers and their runtime.
//!
//! The ring's thread must never wait for a caller:
//!
//! * The lock of the inbox is held only to move operations in or out.
//! * It wakes a task through its [`Waker`](std::task::Waker), which must not
//!   block. That of Tokio only marks the task as ready. It can't drop the
//!   future of the task, which would wait for this thread: Tokio drops a future
//!   on the thread that polls or cancels it, and the end of a runtime cancels
//!   all tasks before it closes the queue that a waker uses.
//! * It blocks all signals, so that no signal handler of the application runs
//!   on it.
//!
//! A child process after `fork` without `exec` doesn't have this thread. It must
//! not use the backend, nor drop it.
//!
//! # Memory, and dropped futures
//!
//! A caller has a [`Running`] future, which shares the [`Op`] with the ring's
//! thread through a [`Ticket`]. The thread takes the operation out of its ticket
//! when it submits it. While the kernel works on it, it is in [`Slots`].
//! It owns the buffer and the open file, and it leaves its slot only after its
//! completion, or if the kernel has never seen it.
//!
//! Dropping the future takes the operation out of the ticket, if it is still
//! there, and then it never happens. Otherwise the drop waits until it is over.
//! For the memory of a caller (`RawBuf`) that is necessary, and for an owned
//! buffer it means that no operation outlives the runtime of its task. If the
//! future is forgotten, the operation still has all it needs.
//!
//! # `O_DIRECT`
//!
//! For a file opened with [`OpenFlags::nocache`], the caller asks
//! [`OsFile::way`] before it hands over its operation, and copies the data if
//! its memory isn't aligned. So the ring's thread never copies.
//!
//! The file system can report a wrong alignment. After an `EINVAL`, the other
//! backend changes the file to the page cache and repeats the operation. That
//! isn't safe here: a cached write must not meet a direct one of the same file
//! that is still under way (see `os0direct`). So the file is tried out once
//! when it is opened ([`OsFile::try_direct`]), before it has any operations,
//! and an `EINVAL` after that is an error like any other. An empty file can't
//! be tried out, and goes through the page cache.
//!
//! # A full ring
//!
//! There are fewer slots than entries in the submission queue, and the
//! completion queue is twice as long, so neither can overflow. Operations that
//! find no slot stay in [`Slots::waiting`], and no caller blocks.
//!
//! Several rings, each with its thread, could do more than one, but nobody has
//! needed that yet.

use std::{
    collections::VecDeque,
    fmt,
    fs::File,
    io::{self, Read, Write},
    mem,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use io_uring::{IoUring, Probe, opcode, squeue, types::Fd};
use tokio::sync::oneshot;

#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{
    os::{
        os0direct::{AlignedBuf, Way},
        os0file::{CreateMode, OpenFlags, OsError, OsFile, OsResult},
        os0io::{
            Completion, IoBackend, IoFile, IoFuture, RawBuf, RawIoFuture,
            SignalOnDrop, StdIoBackend, StdIoFile, run_blocking,
        },
    },
    ut::ut0sync::Mutex,
};

#[cfg(all(test, innodb_shuttle))]
#[path = "os0uring_shuttle_tests.rs"]
mod shuttle_tests;
#[cfg(all(test, not(innodb_shuttle), not(miri)))]
#[path = "os0uring_tests.rs"]
mod tests;

/// The sizes of a ring. Tests use small ones.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// Entries of the submission queue, at least 2. One of them is for the
    /// event that wakes the ring's thread.
    entries: u32,
    /// The most bytes that one submission reads or writes.
    max_len: usize,
    /// How long to wait for the next completion after the ring has failed.
    patience: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            entries: 512,
            // Linux never transfers more at once.
            max_len: 0x7fff_f000,
            patience: Duration::from_secs(60),
        }
    }
}

/// The `io_uring` backend. Its thread ends when the backend and all its files
/// are dropped. The last drop waits for the operations that are under way.
#[derive(Debug)]
pub struct UringBackend {
    ring: Arc<Ring>,
}

impl UringBackend {
    /// A backend with a ring of its own, or an error if the kernel is too old,
    /// or if the system forbids `io_uring`, as many containers do.
    pub fn new() -> OsResult<Self> {
        Self::with_limits(Limits::default())
    }

    fn with_limits(limits: Limits) -> OsResult<Self> {
        let ring = Worker::new(limits)
            .and_then(Ring::start)
            .map_err(|e| OsError::new("io_uring_setup", Path::new(""), e))?;
        Ok(Self { ring: Arc::new(ring) })
    }
}

impl IoBackend for UringBackend {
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
        let ring = self.ring.clone();
        Box::pin(run_blocking(move || {
            let file = Arc::new(OsFile::create_with(&path, mode, flags)?);
            let file =
                UringFile::new(StdIoFile { file, path, writes: None }, ring);
            Ok(Arc::new(file) as Arc<dyn IoFile>)
        }))
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        StdIoBackend.delete(path)
    }

    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        StdIoBackend.sync_dir(path)
    }
}

/// A file whose reads, writes and fsyncs go through the ring.
#[derive(Debug)]
struct UringFile {
    std: StdIoFile,
    ring: Arc<Ring>,
}

impl UringFile {
    /// Blocks for one read if the file is opened for direct I/O.
    fn new(std: StdIoFile, ring: Arc<Ring>) -> Self {
        std.file.try_direct();
        Self { std, ring }
    }

    /// Does `kind` with an owned buffer, when the future is first polled.
    fn owned(
        &self,
        kind: Kind,
        mut buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let (file, ring) = (self.std.file.clone(), self.ring.clone());
        Box::pin(async move {
            let mut way = Way::AsIs;
            if kind != Kind::Fsync {
                let len = buf.len();
                if let Some(r) = without_kernel(kind, &file, len, offset) {
                    return r.map(|()| buf);
                }
                way = file.way(buf.as_ptr(), len, offset);
            }
            let mem = match way {
                Way::AsIs => Mem::Owned(mem::take(&mut buf)),
                Way::Bounce(mut aligned) => {
                    if kind == Kind::Write {
                        aligned.copy_from_slice(&buf);
                    }
                    Mem::Bounce(aligned)
                }
            };
            // SAFETY: the operation owns its memory.
            match unsafe { ring.submit(file, kind, mem, offset) }.await? {
                Mem::Owned(buf) => return Ok(buf),
                Mem::Bounce(aligned) if kind == Kind::Read => {
                    buf.copy_from_slice(&aligned);
                }
                _ => {}
            }
            Ok(buf)
        })
    }

    /// Does `kind` with the memory of a caller.
    ///
    /// # Safety
    ///
    /// As for [`IoFile::read_exact_at_raw`] or [`IoFile::write_all_at_raw`].
    unsafe fn raw(&self, kind: Kind, buf: RawBuf, offset: u64) -> RawIoFuture {
        let file = self.std.file.clone();
        if let Some(r) = without_kernel(kind, &file, buf.len(), offset) {
            return RawIoFuture::new(Box::pin(std::future::ready(r)), None);
        }
        let mem = match file.way(buf.as_ptr(), buf.len(), offset) {
            Way::AsIs => Mem::Raw(buf),
            Way::Bounce(mut aligned) => {
                if kind == Kind::Write {
                    let to = aligned.as_mut_ptr();
                    // SAFETY: the caller promises that its memory is valid, and
                    // the new buffer is as long.
                    unsafe {
                        buf.as_ptr().copy_to_nonoverlapping(to, buf.len())
                    }
                }
                Mem::Bounce(aligned)
            }
        };
        // SAFETY: the caller keeps the memory until the future ends.
        let running = unsafe { self.ring.submit(file, kind, mem, offset) };
        let all = async move {
            if let Mem::Bounce(aligned) = running.await?
                && kind == Kind::Read
            {
                let from = aligned.as_ptr();
                // SAFETY: as above, and the future hasn't ended yet, so nobody
                // else uses the memory.
                unsafe {
                    buf.as_ptr().copy_from_nonoverlapping(from, buf.len())
                }
            }
            Ok(())
        };
        // Dropping `running` waits by itself.
        RawIoFuture::new(Box::pin(all), None)
    }
}

/// The result of a read or write that the kernel must not see: one of no bytes,
/// or one at an offset that is negative for the kernel. `pread` refuses those,
/// but for `io_uring` the offset -1 is the position of the file.
fn without_kernel(
    kind: Kind,
    file: &OsFile,
    len: usize,
    offset: u64,
) -> Option<OsResult<()>> {
    if len == 0 {
        Some(Ok(()))
    } else if i64::try_from(offset).is_err() {
        let e = io::Error::from_raw_os_error(libc::EINVAL);
        Some(Err(OsError::new(kind.name(), file.path(), e)))
    } else {
        None
    }
}

impl IoFile for UringFile {
    fn path(&self) -> &Path {
        self.std.path()
    }

    fn read_exact_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        self.owned(Kind::Read, buf, offset)
    }

    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        self.owned(Kind::Write, buf, offset)
    }

    unsafe fn read_exact_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        // SAFETY: the same promises.
        unsafe { self.raw(Kind::Read, buf, offset) }
    }

    unsafe fn write_all_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        // SAFETY: the same promises.
        unsafe { self.raw(Kind::Write, buf, offset) }
    }

    fn size(&self) -> IoFuture<'static, u64> {
        self.std.size()
    }

    fn set_len(&self, size: u64) -> IoFuture<'static, ()> {
        self.std.set_len(size)
    }

    fn fsync(&self) -> IoFuture<'static, ()> {
        let fsync = self.owned(Kind::Fsync, Vec::new(), 0);
        Box::pin(async move { fsync.await.map(drop) })
    }

    fn try_lock(&self) -> IoFuture<'static, ()> {
        self.std.try_lock()
    }

    fn unlock(&self) -> IoFuture<'static, ()> {
        self.std.unlock()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    Write,
    Fsync,
}

impl Kind {
    /// The name in errors, as [`OsFile`] has it.
    fn name(self) -> &'static str {
        match self {
            Kind::Read => "read",
            Kind::Write => "write",
            Kind::Fsync => "fsync",
        }
    }
}

/// The memory of an operation.
enum Mem {
    Owned(Vec<u8>),
    Raw(RawBuf),
    /// In place of the caller's memory, which isn't aligned for direct I/O.
    /// The caller copies.
    Bounce(AlignedBuf),
}

/// One read, write or fsync, from the call until it is over.
struct Op {
    file: Arc<OsFile>,
    kind: Kind,
    mem: Mem,
    offset: u64,
    /// The bytes that are already read or written.
    done: usize,
    /// The kernel does it on a thread of its own, which can block, and not
    /// during `io_uring_enter`: a read beside others ([`HAND_OVER_AT`]), or an
    /// attempt after one that ended with `EAGAIN`.
    hand_over: bool,
    reply: oneshot::Sender<OsResult<Mem>>,
    /// Tells [`Running::drop`] that the operation is over.
    signal: SignalOnDrop,
}

/// An operation on its way to the ring's thread. It is empty after the thread
/// or [`Running::drop`] has taken the operation out.
type Ticket<T> = Arc<Mutex<Option<T>>>;

/// The future of an operation. See the module docs about dropping it.
struct Running {
    ticket: Ticket<Op>,
    over: Arc<Completion>,
    result: oneshot::Receiver<OsResult<Mem>>,
    kind: Kind,
}

impl Future for Running {
    type Output = OsResult<Mem>;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output> {
        Pin::new(&mut self.result).poll(cx).map(|result| {
            // It has an answer, unless the ring's thread panicked.
            result.unwrap_or_else(|e| {
                let e = io::Error::other(e);
                Err(OsError::new(self.kind.name(), Path::new(""), e))
            })
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let op = self.ticket.lock().take();
        if op.is_none() {
            self.over.wait();
        }
    }
}

impl Op {
    fn len(&self) -> usize {
        match &self.mem {
            Mem::Owned(buf) => buf.len(),
            Mem::Raw(buf) => buf.len(),
            Mem::Bounce(buf) => buf.len(),
        }
    }

    /// The entry for the part that isn't done yet. With `O_DIRECT` that part is
    /// aligned as well: a write ends only between blocks, and after a read that
    /// didn't, nothing is left ([`OsFile::ends_after`]).
    fn entry(&mut self, max_len: usize) -> squeue::Entry {
        let fd = Fd(self.file.as_raw_fd());
        let len = (self.len() - self.done).min(max_len) as u32;
        let ptr = match &mut self.mem {
            Mem::Owned(buf) => buf.as_mut_ptr(),
            Mem::Raw(buf) => buf.as_ptr(),
            Mem::Bounce(buf) => buf.as_mut_ptr(),
        }
        .wrapping_add(self.done);
        let offset = self.offset + self.done as u64;
        let entry = match self.kind {
            Kind::Read => {
                opcode::Read::new(fd, ptr, len).offset(offset).build()
            }
            Kind::Write => {
                opcode::Write::new(fd, ptr, len).offset(offset).build()
            }
            Kind::Fsync => opcode::Fsync::new(fd).build(),
        };
        match self.hand_over {
            true => entry.flags(squeue::Flags::ASYNC),
            false => entry,
        }
    }

    /// Takes in the result of one submission. `None` if there is more to do.
    /// The rules are those of `read_exact_at` and `write_all_at` of the
    /// standard library.
    fn completed(&mut self, res: i32) -> Option<io::Result<()>> {
        if res < 0 {
            // An fsync isn't repeated after an error, except as the standard
            // library does it. `EAGAIN` can mean that the operation would have
            // blocked during `io_uring_enter`. From a thread of the kernel,
            // which can block, it is an error as it is from `pread`.
            let again = -res == libc::EAGAIN
                && self.kind != Kind::Fsync
                && !mem::replace(&mut self.hand_over, true);
            if again || -res == libc::EINTR {
                return None;
            }
            return Some(Err(io::Error::from_raw_os_error(-res)));
        }
        match (self.kind, res) {
            (Kind::Fsync, _) => Some(Ok(())),
            (Kind::Read, 0) => Some(Err(io::ErrorKind::UnexpectedEof.into())),
            (Kind::Write, 0) => Some(Err(io::ErrorKind::WriteZero.into())),
            (_, n) => {
                self.done += n as usize;
                if self.done >= self.len() {
                    Some(Ok(()))
                } else if self.kind == Kind::Read
                    && self.file.ends_after(n as usize)
                {
                    Some(Err(io::ErrorKind::UnexpectedEof.into()))
                } else {
                    None
                }
            }
        }
    }

    /// Gives the result to the caller. The kernel must be done with the memory.
    fn finish(self, result: io::Result<()>) {
        let Op { file, kind, mem, reply, signal, .. } = self;
        let result = match result {
            Ok(()) => Ok(mem),
            Err(e) => Err(OsError::new(kind.name(), file.path(), e)),
        };
        // Before the caller knows, so that the caller closes the file if it
        // drops the last other reference. (Even so, the kernel itself can hold
        // the file, and its lock, for a moment after the completion.)
        drop(file);
        drop(signal);
        // A waker that panics harms only its own task.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(reply.send(result))));
    }
}

/// The new operations on their way to the ring's thread.
///
/// # Waking the thread
///
/// The thread sleeps in the kernel until a completion arrives. To wake it, a
/// caller writes to an eventfd, for which the ring always has a poll. That is a
/// system call, so callers do it only if the thread sleeps or is about to:
///
/// * [`take`](Self::take) empties the inbox and sets `asleep`, both under one
///   lock. The thread may wait only after it has called it.
/// * [`put`](Self::put) adds an operation and clears `asleep`, also under one
///   lock. If `asleep` was set, the caller writes to the eventfd. The others
///   that come before the thread takes them need no system call.
/// * When the thread wakes up, it calls [`awake`](Self::awake), and before it
///   waits again, it calls `take`.
///
/// So no waking gets lost. An operation that is put before `take` is taken by
/// it. After `take`, the first `put` finds `asleep` set and writes to the
/// eventfd. It doesn't matter whether the thread sleeps already, because the
/// eventfd stays readable until the thread reads it, which it only does before
/// a `take`.
struct Inbox<T> {
    state: Mutex<InboxState<T>>,
}

struct InboxState<T> {
    items: VecDeque<T>,
    asleep: bool,
    /// The [`Ring`] is dropped, and nothing more comes.
    stop: bool,
}

impl<T> Inbox<T> {
    fn new() -> Self {
        let state =
            InboxState { items: VecDeque::new(), asleep: false, stop: false };
        Self { state: Mutex::new(state) }
    }

    /// Adds `item`, and says whether the thread has to be woken.
    #[must_use]
    fn put(&self, item: T) -> bool {
        let mut state = self.state.lock();
        state.items.push_back(item);
        mem::take(&mut state.asleep)
    }

    /// Nothing more comes. The thread has to be woken.
    fn stop(&self) {
        self.state.lock().stop = true;
    }

    /// Moves everything into `items`, and says whether nothing more comes. From
    /// now on the thread has to be woken.
    fn take(&self, items: &mut VecDeque<T>) -> bool {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::ASLEEP_LATE) {
            let stop = {
                let mut state = self.state.lock();
                items.append(&mut state.items);
                state.stop
            };
            self.state.lock().asleep = true;
            return stop;
        }
        let mut state = self.state.lock();
        items.append(&mut state.items);
        state.asleep = true;
        state.stop
    }

    /// The thread is awake and will call [`take`](Self::take) before it waits.
    fn awake(&self) {
        self.state.lock().asleep = false;
    }
}

/// What the callers and the ring's thread share.
struct Shared {
    inbox: Inbox<Ticket<Op>>,
    /// An eventfd.
    event: File,
}

impl Shared {
    fn wake(&self) {
        // It fails only if the counter is full, and then it is readable.
        let _ = (&self.event).write(&1u64.to_ne_bytes());
    }

    /// Waits until the eventfd is readable, and resets it.
    fn take_event(&self) {
        if (&self.event).read(&mut [0; 8]).is_err() {
            // Can't happen, but it must not keep a processor busy.
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// The ring as its users see it. The backend and its files share it, and the
/// last one that is dropped ends the thread.
struct Ring {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for Ring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ring").finish_non_exhaustive()
    }
}

impl Ring {
    fn start(worker: Worker) -> io::Result<Self> {
        let shared = worker.shared.clone();
        let thread = thread::Builder::new()
            .name("innodb-uring".into())
            .spawn(move || worker.run())?;
        Ok(Self { shared, thread: Some(thread) })
    }

    /// Hands an operation to the thread, now.
    ///
    /// # Safety
    ///
    /// The memory of a [`Mem::Raw`] must be valid, and nobody else may use it,
    /// until the future has ended or been dropped. (A write lets others read.)
    unsafe fn submit(
        &self,
        file: Arc<OsFile>,
        kind: Kind,
        mem: Mem,
        offset: u64,
    ) -> Running {
        let (reply, result) = oneshot::channel();
        let over = Arc::new(Completion::default());
        let op = Op {
            file,
            kind,
            mem,
            offset,
            done: 0,
            hand_over: false,
            reply,
            signal: SignalOnDrop(over.clone()),
        };
        let ticket = Arc::new(Mutex::new(Some(op)));
        if self.shared.inbox.put(ticket.clone()) {
            self.shared.wake();
        }
        Running { ticket, over, result, kind }
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.shared.inbox.stop();
        self.shared.wake();
        // A waker can drop the last file on the ring's own thread, which can't
        // wait for itself. It ends all the same.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

/// The `user_data` of the poll for [`Shared::event`]. Those of the operations
/// are their slots.
const EVENT: u64 = u64::MAX;

/// A read beside this many other operations is handed to a thread of the kernel
/// (`IOSQE_ASYNC`). Otherwise the kernel begins it during `io_uring_enter`, and
/// that is so much work that the one thread of the ring limits all reads. With
/// 64 reads of 16 KB at once from an NVMe disk, 39,000 per second end without
/// this, and 189,000 with it. [`StdIoBackend`] does 96,000. It also helps
/// `O_DIRECT`: 83,000 without it, 172,000 with it. A read with few others is
/// faster without the detour if the cache of the kernel has the page.
const HAND_OVER_AT: usize = 4;

/// The most threads that the kernel uses for them, on each NUMA node. Its own
/// limit is four for each processor, but no more than the ring has entries, so
/// that this is a higher limit on a small machine. Writes and fsyncs share it.
/// With 256 reads at once, 64 threads do as many per second as 256, for 80
/// instead of 130 µs of CPU time each.
const MAX_KERNEL_THREADS: u32 = 64;

/// The operations that the ring's thread has. It is generic for the tests with
/// Shuttle.
struct Slots<T> {
    /// Those in the submission queue or in the kernel.
    used: Vec<Option<T>>,
    free: Vec<usize>,
    /// Those without a slot.
    waiting: VecDeque<Ticket<T>>,
}

impl<T> Slots<T> {
    fn new(n: usize) -> Self {
        Self {
            used: (0..n).map(|_| None).collect(),
            free: (0..n).collect(),
            waiting: VecDeque::new(),
        }
    }

    /// The number of used slots.
    fn len(&self) -> usize {
        self.used.len() - self.free.len()
    }

    /// Takes over what is in the inbox, and gives the operations slots as long
    /// as there are any. `submit` gets each with its slot, and the number of
    /// others that have one. Returns whether all is over: nothing is left, and
    /// nothing more comes. Otherwise the thread may wait now, because there will
    /// be a completion or an event.
    fn fill(
        &mut self,
        inbox: &Inbox<Ticket<T>>,
        mut submit: impl FnMut(usize, usize, &mut T),
    ) -> bool {
        let stop = inbox.take(&mut self.waiting);
        #[cfg(all(test, innodb_shuttle))]
        let early = stop && self.waiting.is_empty() && self.len() == 0;
        while !self.free.is_empty()
            && let Some(ticket) = self.waiting.pop_front()
        {
            // Its future was dropped.
            let Some(op) = ticket.lock().take() else { continue };
            let others = self.len();
            let slot = self.free.pop().expect("it isn't empty");
            submit(slot, others, self.used[slot].insert(op));
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::EARLY_CHECK) {
            return early;
        }
        // Only now, without the operations that were dropped: if those are the
        // last ones, there is nothing to wait for.
        stop && self.waiting.is_empty() && self.len() == 0
    }

    /// The operation of a slot that the kernel doesn't use any more.
    fn take(&mut self, slot: usize) -> T {
        let op = self.used[slot].take().expect("one completion per entry");
        self.free.push(slot);
        op
    }
}

/// The ring's thread.
struct Worker {
    ring: IoUring,
    shared: Arc<Shared>,
    slots: Slots<Op>,
    /// The `user_data` of all entries in the submission queue, in order.
    pushed: VecDeque<u64>,
    /// The poll for the event is submitted.
    armed: bool,
    limits: Limits,
}

/// If even [`Worker::fail`] panics, the buffers of unfinished operations would
/// be freed, and everybody else would wait forever.
struct AbortOnPanic;

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        if thread::panicking() {
            std::process::abort();
        }
    }
}

impl Worker {
    /// A new ring, if the system can do what it needs.
    fn new(limits: Limits) -> io::Result<Self> {
        let mut ring = IoUring::new(limits.entries)?;
        let mut probe = Probe::new();
        ring.submitter().register_probe(&mut probe)?;
        let needed = [
            opcode::Read::CODE,
            opcode::Write::CODE,
            opcode::Fsync::CODE,
            opcode::PollAdd::CODE,
        ];
        if !needed.iter().all(|&code| probe.is_supported(code)) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        // A filter for system calls can allow the setup and forbid the use.
        // SAFETY: this operation has no memory.
        unsafe { ring.submission().push(&opcode::Nop::new().build()) }
            .expect("the queue is empty");
        while let Err(e) = ring.submit_and_wait(1) {
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        ring.completion().for_each(drop);

        // SAFETY: the call has no memory. A descriptor that it returns is new
        // and belongs to nobody else.
        let event = unsafe {
            let fd = libc::eventfd(0, libc::EFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            File::from(OwnedFd::from_raw_fd(fd))
        };
        let slots = ring.submission().capacity() - 1;
        Ok(Worker {
            ring,
            shared: Arc::new(Shared { inbox: Inbox::new(), event }),
            slots: Slots::new(slots),
            pushed: VecDeque::new(),
            armed: false,
            limits,
        })
    }

    fn run(mut self) {
        let _abort = AbortOnPanic;
        block_signals();
        self.limit_kernel_threads();
        match catch_unwind(AssertUnwindSafe(|| self.serve())) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => self.fail(e),
            Err(_) => self.fail(io::Error::other("its thread panicked")),
        }
    }

    /// Sets the limit for the thread that calls this and submits. Without the
    /// call (before Linux 5.15) the ring works as well.
    fn limit_kernel_threads(&self) {
        // The second number is for other files. A 0 changes nothing.
        let mut max = [MAX_KERNEL_THREADS, 0];
        let _ = self.ring.submitter().register_iowq_max_workers(&mut max);
    }

    /// Does all operations until the [`Ring`] is dropped, or the ring fails.
    fn serve(&mut self) -> io::Result<()> {
        loop {
            if self.push() {
                return Ok(());
            }
            let entered = self.ring.submit_and_wait(1);
            self.shared.inbox.awake();
            self.forget_submitted();
            if let Err(e) = entered {
                match e.raw_os_error() {
                    Some(libc::EINTR) => {}
                    // The kernel is short of memory for now, or completions
                    // that found no room aren't in their queue yet. The latter
                    // shouldn't happen, because there is room for all.
                    Some(libc::EAGAIN | libc::EBUSY) => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    _ => return Err(e),
                }
            }
            self.collect()?;
        }
    }

    /// Leaves in `pushed` only what the kernel hasn't taken yet. It takes the
    /// entries in order.
    fn forget_submitted(&mut self) {
        let left = self.ring.submission().len();
        let taken = self.pushed.len().saturating_sub(left);
        self.pushed.drain(..taken);
    }

    /// Fills the submission queue, and says whether all is over.
    fn push(&mut self) -> bool {
        let mut queue = self.ring.submission();
        if !self.armed {
            let fd = Fd(self.shared.event.as_raw_fd());
            let poll = opcode::PollAdd::new(fd, libc::POLLIN as u32);
            // SAFETY: a poll has no memory, and `shared` keeps the descriptor
            // open.
            unsafe { queue.push(&poll.build().user_data(EVENT)) }
                .expect("one entry is only for the poll");
            self.pushed.push_back(EVENT);
            self.armed = true;
        }
        self.slots.fill(&self.shared.inbox, |slot, others, op| {
            op.hand_over |= op.kind == Kind::Read && others >= HAND_OVER_AT;
            let entry = op.entry(self.limits.max_len).user_data(slot as u64);
            // SAFETY: the slot has the operation until `collect` sees its
            // completion, or `fail` knows that the kernel never took the entry.
            // The operation keeps its file open. An owned buffer isn't touched
            // or moved meanwhile (only the `Vec` around it can move), and the
            // callers of the raw calls promise that their memory is valid and
            // unused until the signal of the operation, which is dropped in
            // `finish`. After a panic `fail` does the same as `collect`.
            unsafe { queue.push(&entry) }
                .expect("there are fewer slots than entries");
            self.pushed.push_back(slot as u64);
        })
    }

    /// Takes all completions that are there, and says whether there were any.
    /// It is an error if the event can't wake the thread any more.
    fn collect(&mut self) -> io::Result<bool> {
        let mut any = Ok(false);
        loop {
            // A statement of its own, which ends the borrow of the queue.
            let entry = self.ring.completion().next();
            let Some(entry) = entry else { return any };
            any = any.map(|_| true);
            if entry.user_data() == EVENT {
                self.armed = false;
                if entry.result() < 0 {
                    any = Err(io::Error::from_raw_os_error(-entry.result()));
                } else {
                    self.shared.take_event();
                }
                continue;
            }
            let mut op = self.slots.take(entry.user_data() as usize);
            match op.completed(entry.result()) {
                Some(result) => op.finish(result),
                None => {
                    let ticket = Arc::new(Mutex::new(Some(op)));
                    self.slots.waiting.push_front(ticket);
                }
            }
        }
    }

    /// The ring doesn't work any more: all operations get an error, also those
    /// that come later.
    ///
    /// The kernel looks at the submission queue only during `io_uring_enter`,
    /// which isn't called again, so what is still in the queue is over. What it
    /// has taken out goes on, and its completions still arrive in memory that
    /// we share with the kernel. If one doesn't arrive, nobody can know whether
    /// the kernel still writes to the buffer. Then the process aborts, because
    /// both giving the memory back and letting the engine hang are worse: the
    /// recovery after a crash is made for this.
    fn fail(mut self, error: io::Error) {
        let message = format!("io_uring failed: {error}");
        let error = || io::Error::new(error.kind(), message.clone());
        self.forget_submitted();
        for entry in mem::take(&mut self.pushed) {
            if entry != EVENT {
                self.slots.take(entry as usize).finish(Err(error()));
            }
        }
        let mut logged = false;
        let mut last = Instant::now();
        loop {
            let waiting = &mut self.slots.waiting;
            let stop = self.shared.inbox.take(waiting);
            for ticket in mem::take(waiting) {
                let op = ticket.lock().take();
                if let Some(op) = op {
                    op.finish(Err(error()));
                }
            }
            // Now nobody waits any more for what never began: the log belongs
            // to the application, which could wait for such a caller, or panic.
            if !mem::replace(&mut logged, true) {
                let _ = catch_unwind(|| {
                    tracing::error!("{message}. No more reads and writes")
                });
            }
            // After a panic `free` may lack a slot whose operation is gone.
            if self.slots.used.iter().all(Option::is_none) {
                if stop {
                    return;
                }
                self.shared.take_event();
            } else if self.collect().unwrap_or(true) {
                last = Instant::now();
            } else if last.elapsed() > self.limits.patience {
                tracing::error!("io_uring: operations don't end, aborting");
                std::process::abort();
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Blocks all signals for this thread.
fn block_signals() {
    // SAFETY: `set` is initialised by `sigfillset` before it is read, and both
    // calls only use it while they run.
    unsafe {
        let mut set = mem::zeroed();
        libc::sigfillset(&mut set);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}
