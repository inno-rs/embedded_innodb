//! Tests of what is special to the `io_uring` backend. They are skipped where
//! the system doesn't allow `io_uring`, unless `INNODB_REQUIRE_URING` is set.
//!
//! A named pipe makes them exact: a read from it stays in the kernel until the
//! test writes to the pipe, and ends early if the test writes less.

use std::{
    os::{fd::RawFd, unix::process::ExitStatusExt},
    process::{Command, Output},
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    task::{Context, Poll, Wake, Waker},
};

use rand::{Rng, SeedableRng, rngs::StdRng};
use tempfile::TempDir;

use super::*;
use crate::os::{
    os0direct::Direct, os0file::OsErrorKind, os0io::uring_backend,
    os0io_tests::io_contract_suite,
};

io_contract_suite!(contract, uring_backend().ok());

// `O_DIRECT`, if the file system of the temporary directory has it.
io_contract_suite!(
    contract_direct,
    uring_backend().ok().map(|b| Arc::new(DirectFiles(b)) as _)
);

const DIRECT: OpenFlags = OpenFlags { sync: false, nocache: true };

const PAGE: usize = 16384;

/// Opens all files for direct I/O. A new one isn't empty then, because an empty
/// file goes through the page cache.
#[derive(Debug)]
struct DirectFiles(Arc<dyn IoBackend>);

impl IoBackend for DirectFiles {
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        let b = self.0.clone();
        Box::pin(async move {
            let is_new = !matches!(
                mode,
                CreateMode::OsFileOpen | CreateMode::OsFileRaw
            );
            if is_new {
                let file = b.open(path.clone(), mode).await?;
                file.write_all_at(vec![0; 4096], 0).await?;
            }
            let file =
                b.open_with(path, CreateMode::OsFileOpen, DIRECT).await?;
            if is_new {
                file.set_len(0).await?;
            }
            Ok(file)
        })
    }

    fn open_with(
        &self,
        path: PathBuf,
        mode: CreateMode,
        _: OpenFlags,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        self.open(path, mode)
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.0.delete(path)
    }

    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.0.sync_dir(path)
    }
}

/// So long a wait means that something doesn't happen.
const A_WHILE: Duration = Duration::from_millis(100);

/// A backend, or `None` if this system can't have one and it isn't required.
fn with_limits(limits: Limits) -> Option<UringBackend> {
    match UringBackend::with_limits(limits) {
        Ok(backend) => Some(backend),
        Err(e) if std::env::var_os("INNODB_REQUIRE_URING").is_some() => {
            panic!("INNODB_REQUIRE_URING is set, but: {e}")
        }
        Err(e) => {
            eprintln!("skipped, there is no io_uring: {e}");
            None
        }
    }
}

fn small(entries: u32) -> Option<UringBackend> {
    with_limits(Limits { entries, ..Limits::default() })
}

/// Waits for `f` without any runtime.
fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let mut f = std::pin::pin!(f);
    let waker = Arc::new(Unpark(thread::current())).into();
    loop {
        match f.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(r) => return r,
            Poll::Pending => thread::park(),
        }
    }
}

/// Polls `f` once, which starts it. It must not be ready.
fn start<F: Future + Unpin>(f: &mut F) {
    let mut cx = Context::from_waker(Waker::noop());
    assert!(std::pin::Pin::new(f).poll(&mut cx).is_pending());
}

fn create(b: &dyn IoBackend, dir: &TempDir, name: &str) -> Arc<dyn IoFile> {
    let path = dir.path().join(name);
    block_on(b.open(path, CreateMode::OsFileCreate)).unwrap()
}

fn open(b: &dyn IoBackend, path: impl Into<PathBuf>) -> Arc<dyn IoFile> {
    block_on(b.open(path.into(), CreateMode::OsFileOpen)).unwrap()
}

/// A named pipe in `dir`: as the backend sees it, and the end to write to.
fn pipe(b: &dyn IoBackend, dir: &TempDir) -> (Arc<dyn IoFile>, File) {
    let path = dir.path().join("pipe");
    let status = Command::new("mkfifo").arg(&path).status().unwrap();
    assert!(status.success());
    let file = open(b, &path);
    let end = File::options().write(true).open(&path).unwrap();
    // A test that fails drops its reads and waits for them. This ends them.
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(100));
        if let Ok(mut end) = File::options().write(true).open(path) {
            let _ = end.write_all(&[0; 3 * PAGE]);
        }
    });
    (file, end)
}

fn page(i: usize) -> Vec<u8> {
    (0..PAGE).map(|n| (i * 31 + n / 512) as u8).collect()
}

/// Runs the test `name` with `mode` in a process of its own, for what concerns
/// the whole process. There, [`mode`] returns it.
fn alone(name: &str, mode: &str) -> Output {
    let name = format!("{}::{name}", module_path!());
    let (_crate, name) = name.split_once("::").unwrap();
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(ALONE, mode)
        .output()
        .unwrap()
}

const ALONE: &str = "INNODB_URING_TEST_ALONE";

fn mode() -> Option<String> {
    std::env::var(ALONE).ok()
}

#[track_caller]
fn assert_passed(out: &Output) {
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The numbers of the descriptors of this process that are a `kind`.
fn descriptors(kind: &str) -> Vec<RawFd> {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|fd| {
            std::fs::read_link(fd)
                .is_ok_and(|l| l.to_str().unwrap().ends_with(kind))
        })
        .map(|fd| fd.file_name().unwrap().to_str().unwrap().parse().unwrap())
        .collect()
}

/// Thousands of operations at once, far more than fit into the ring. With two
/// entries there is only one slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn more_operations_than_entries() {
    for entries in [2, 8, 512] {
        let Some(b) = small(entries) else { return };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let file = b.open(path.clone(), CreateMode::OsFileCreate).await;
        let file = file.unwrap();
        let mut pages: Vec<_> = (0..3000).map(page).collect();
        let writes: Vec<_> = pages
            .iter_mut()
            .enumerate()
            .map(|(i, page)| {
                let buf = RawBuf::from_slice(page);
                // SAFETY: `pages` lives until all writes have ended, and nobody
                // changes it meanwhile.
                unsafe { file.write_all_at_raw(buf, (i * PAGE) as u64) }
            })
            .collect();
        for write in writes {
            write.await.unwrap();
        }
        file.fsync().await.unwrap();
        let on_disk = std::fs::read(path).unwrap();
        assert!(on_disk == pages.concat());
        let reads: Vec<_> = (0..pages.len())
            .map(|i| {
                let offset = (i * PAGE) as u64;
                tokio::spawn(file.read_exact_at(vec![0; PAGE], offset))
            })
            .collect();
        for (i, read) in reads.into_iter().enumerate() {
            assert!(read.await.unwrap().unwrap() == pages[i], "page {i}");
        }
    }
}

/// Reads beside others go to threads of the kernel, and writes don't.
#[test]
fn reads_beside_others_are_handed_over() {
    let Some(b) = small(16) else { return };
    let dir = tempfile::tempdir().unwrap();
    let path = create(&b, &dir, "f").path().to_path_buf();
    // This ring has no thread, and the kernel never sees its operations.
    let mut worker =
        Worker::new(Limits { entries: 16, ..Limits::default() }).unwrap();
    let ring = Ring { shared: worker.shared.clone(), thread: None };
    let file = OsFile::create(&path, CreateMode::OsFileOpen).unwrap();
    let std = StdIoFile { file: Arc::new(file), path, writes: None };
    let file = UringFile { std, ring: Arc::new(ring) };
    let mut futures: Vec<_> = (0..HAND_OVER_AT + 3)
        .map(|_| file.read_exact_at(vec![0; 10], 0))
        .collect();
    futures.push(file.write_all_at(vec![0; 10], 0));
    futures.iter_mut().for_each(start);
    assert!(!worker.push());
    let handed_over = |kind| {
        let ops = worker.slots.used.iter().flatten();
        ops.filter(|op| op.kind == kind && op.hand_over).count()
    };
    let counts = (handed_over(Kind::Read), handed_over(Kind::Write));
    // The futures wait for their operations, which go away here.
    drop(worker);
    assert_eq!(counts, (3, 0));
}

#[test]
fn the_kernel_has_few_threads() {
    let Some(_) = small(512) else { return };
    let mut worker = Worker::new(Limits::default()).unwrap();
    worker.limit_kernel_threads();
    // The limit counts from the first submission on.
    // SAFETY: this operation has no memory.
    unsafe { worker.ring.submission().push(&opcode::Nop::new().build()) }
        .unwrap();
    worker.ring.submit_and_wait(1).unwrap();
    let mut max = [0, 0];
    let submitter = worker.ring.submitter();
    submitter.register_iowq_max_workers(&mut max).unwrap();
    assert_eq!(max[0], MAX_KERNEL_THREADS);
}

/// Only the first operation after the thread fell asleep has to wake it.
#[test]
fn one_waking_for_many_operations() {
    let inbox = Inbox::new();
    assert!(!inbox.put(1), "the thread hasn't looked yet");
    let mut items = VecDeque::new();
    assert!(!inbox.take(&mut items));
    assert!(inbox.put(2));
    assert!(!inbox.put(3));
    inbox.awake();
    assert!(!inbox.put(4));
    assert!(!inbox.take(&mut items));
    inbox.awake();
    assert!(!inbox.put(5));
    inbox.stop();
    assert!(inbox.take(&mut items));
    assert_eq!(items, [1, 2, 3, 4, 5]);
}

/// Dropping the future of a read that is in the kernel waits until it is over.
/// Then the memory is free, and nothing outlives the runtime of the task.
#[test]
fn dropping_a_future_waits() {
    let Some(b) = small(8) else { return };
    let dir = tempfile::tempdir().unwrap();
    let (file, mut end) = pipe(&b, &dir);
    let mut buf = vec![0; PAGE];
    let raw = RawBuf::from_slice(&mut buf);
    // SAFETY: `buf` isn't used until the future is dropped.
    let raw = unsafe { file.read_exact_at_raw(raw, 0) };
    let raw = Box::pin(async move { raw.await.map(|()| Vec::new()) });
    let owned = file.read_exact_at(vec![0; PAGE], 0);
    for mut read in [raw as IoFuture<'static, Vec<u8>>, owned] {
        start(&mut read);
        // The read is in the kernel when a later operation is over.
        let other = create(&b, &dir, "f");
        block_on(other.fsync()).unwrap();
        block_on(b.delete(other.path().into())).unwrap();
        let over = AtomicBool::new(false);
        thread::scope(|s| {
            let dropped = s.spawn(|| {
                drop(read);
                assert!(over.load(SeqCst), "the kernel still had the memory");
            });
            // Half of it isn't enough.
            end.write_all(&page(1)[..PAGE / 2]).unwrap();
            thread::sleep(A_WHILE);
            over.store(true, SeqCst);
            end.write_all(&page(1)[PAGE / 2..]).unwrap();
            dropped.join().unwrap();
        });
    }
    assert!(buf == page(1));
}

/// An operation that still waits for a slot never happens if its future is
/// dropped, and the drop doesn't wait.
#[test]
fn a_dropped_future_leaves_the_queue() {
    let Some(b) = small(2) else { return };
    let dir = tempfile::tempdir().unwrap();
    let file = create(&b, &dir, "f");
    let (fifo, mut end) = pipe(&b, &dir);
    let mut read = fifo.read_exact_at(vec![0; 1], 0);
    start(&mut read);
    thread::sleep(A_WHILE); // The read has the only slot.
    let mut write = file.write_all_at(page(0), 0);
    start(&mut write);
    thread::sleep(A_WHILE); // The write is with the ring's thread.
    drop(write);
    let path = file.path().to_path_buf();
    drop(file);
    // The operation has let go of the file, too.
    assert!(descriptors(path.to_str().unwrap()).is_empty());
    let mut sync = fifo.fsync();
    start(&mut sync);
    end.write_all(&[1]).unwrap();
    block_on(read).unwrap();
    block_on(sync).unwrap_err();
    assert!(std::fs::read(path).unwrap().is_empty());
}

/// A forgotten future has all that its operation needs.
#[test]
fn forgotten_futures() {
    let Some(b) = small(8) else { return };
    let dir = tempfile::tempdir().unwrap();
    let file = create(&b, &dir, "f");
    let path = file.path().to_path_buf();
    for i in 0..100 {
        let mut write = file.write_all_at(page(i), (i * PAGE) as u64);
        let mut cx = Context::from_waker(Waker::noop());
        let _ = write.as_mut().poll(&mut cx);
        mem::forget(write);
    }
    drop((file, b));
    let expected: Vec<_> = (0..100).flat_map(page).collect();
    let started = Instant::now();
    while std::fs::read(&path).unwrap() != expected {
        assert!(started.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(1));
    }
}

/// Reads whose futures are dropped at random moments: from then on, the memory
/// belongs to the test, and nobody else writes to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn futures_dropped_at_random() {
    let Some(b) = small(16) else { return };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    std::fs::write(&path, vec![1; 256 * PAGE]).unwrap();
    let file = b.open(path, CreateMode::OsFileOpen).await.unwrap();
    // So that there is something to read from the disk.
    file.fsync().await.unwrap();
    let tasks: Vec<_> = (0..32)
        .map(|seed| {
            let file = file.clone();
            tokio::spawn(async move {
                let mut rng = StdRng::seed_from_u64(seed);
                let mut buf = vec![0; PAGE];
                for _ in 0..200 {
                    if rng.random_bool(0.1) {
                        drop_from_cache(file.path());
                    }
                    let offset = (rng.random_range(0..256) * PAGE) as u64;
                    let wait = Duration::from_micros(rng.random_range(0..100));
                    if rng.random() {
                        let read = file.read_exact_at(vec![0; PAGE], offset);
                        let _ = tokio::time::timeout(wait, read).await;
                    }
                    let raw = RawBuf::from_slice(&mut buf);
                    // SAFETY: `buf` isn't used before the future is gone.
                    let read = unsafe { file.read_exact_at_raw(raw, offset) };
                    let _ = tokio::time::timeout(wait, read).await;
                    buf.fill(2);
                    tokio::task::yield_now().await;
                    assert!(buf.iter().all(|&b| b == 2));
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
}

/// Removes the pages of `path` from the cache of the kernel.
fn drop_from_cache(path: &Path) {
    let file = File::open(path).unwrap();
    // SAFETY: the call has no memory, and `file` is open.
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED)
    };
}

/// The runtime ends while the operations are under way. They go on, and their
/// results are there without a runtime.
#[test]
fn the_runtime_ends() {
    let Some(b) = small(16) else { return };
    let dir = tempfile::tempdir().unwrap();
    let (pipe, mut end) = pipe(&b, &dir);
    let file = create(&b, &dir, "f");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (reads, writes) = runtime.block_on(async {
        // Each starts on a thread of the runtime, and is left there.
        let mut reads = Vec::new();
        let mut writes = Vec::new();
        for i in 0..100 {
            let mut read = pipe.read_exact_at(vec![0; 1], 0);
            let mut write = file.write_all_at(page(i), (i * PAGE) as u64);
            let started = tokio::spawn(async move {
                if i < 10 {
                    start(&mut read);
                }
                let mut cx = Context::from_waker(Waker::noop());
                let written = write.as_mut().poll(&mut cx).is_ready();
                (read, (!written).then_some(write))
            });
            let (read, write) = started.await.unwrap();
            if i < 10 {
                reads.push(read);
            }
            writes.extend(write);
        }
        (reads, writes)
    });
    drop(runtime);
    end.write_all(&[7; 10]).unwrap();
    for read in reads {
        assert_eq!(block_on(read).unwrap(), [7]);
    }
    for write in writes {
        block_on(write).unwrap();
    }
    block_on(file.fsync()).unwrap();
    let expected: Vec<_> = (0..100).flat_map(page).collect();
    assert!(std::fs::read(file.path()).unwrap() == expected);
}

/// Reads and writes that end early go on where they stopped.
#[test]
fn short_reads_and_writes_go_on() {
    let limits = Limits { max_len: 1000, ..Limits::default() };
    let Some(b) = with_limits(limits) else { return };
    let dir = tempfile::tempdir().unwrap();
    let file = create(&b, &dir, "f");
    block_on(file.write_all_at(page(3), 100)).unwrap();
    let written = std::fs::read(file.path()).unwrap();
    assert!(written[100..] == page(3));
    let read = block_on(file.read_exact_at(vec![0; PAGE], 100)).unwrap();
    assert!(read == page(3));
    // One byte more than there is.
    let e = block_on(file.read_exact_at(vec![0; PAGE], 101)).unwrap_err();
    assert_eq!((e.kind, e.op), (OsErrorKind::ShortRead, "read"));

    // Here the kernel itself gives less than it was asked for.
    let Some(b) = small(8) else { return };
    let (file, mut end) = pipe(&b, &dir);
    let mut read = file.read_exact_at(vec![0; PAGE], 0);
    start(&mut read);
    for part in page(4).chunks(5000) {
        thread::sleep(Duration::from_millis(5));
        end.write_all(part).unwrap();
    }
    assert!(block_on(read).unwrap() == page(4));
}

/// What [`Op`] makes of the results of the kernel, one after the other.
#[test]
fn results_of_the_kernel() {
    let path = PathBuf::from("/dev/null");
    let file = OsFile::create(&path, CreateMode::OsFileOpen).unwrap();
    let file = Arc::new(file);
    let run = |kind, results: &[i32]| {
        let over = Arc::new(Completion::default());
        let mut op = Op {
            file: file.clone(),
            kind,
            mem: Mem::Owned(vec![0; if kind == Kind::Fsync { 0 } else { 10 }]),
            offset: 0,
            done: 0,
            hand_over: false,
            reply: oneshot::channel().0,
            signal: SignalOnDrop(over),
        };
        let (last, before) = results.split_last().unwrap();
        for &res in before {
            assert!(op.completed(res).is_none(), "{kind:?} {results:?}");
        }
        let r = op.completed(*last).expect("it is over");
        (op.done, r.map_err(|e| (e.kind(), e.raw_os_error())))
    };
    use Kind::*;
    use io::ErrorKind::{UnexpectedEof, WriteZero};
    let (eintr, eagain) = (-libc::EINTR, -libc::EAGAIN);
    for kind in [Read, Write] {
        assert_eq!(run(kind, &[10]), (10, Ok(())));
        assert_eq!(run(kind, &[3, eintr, 6, eagain, eintr, 1]), (10, Ok(())));
        // The second one comes from an attempt that could have blocked.
        let (_, e) = run(kind, &[eagain, eagain]);
        assert_eq!(e.unwrap_err().1, Some(libc::EAGAIN));
        let (done, e) = run(kind, &[3, -libc::ENOSPC]);
        assert_eq!((done, e.unwrap_err().1), (3, Some(libc::ENOSPC)));
    }
    assert_eq!(run(Read, &[4, 0]), (4, Err((UnexpectedEof, None))));
    assert_eq!(run(Write, &[4, 0]), (4, Err((WriteZero, None))));
    assert_eq!(run(Fsync, &[eintr, 0]), (0, Ok(())));
    for error in [libc::EIO, libc::EAGAIN] {
        let (_, e) = run(Fsync, &[-error]);
        assert_eq!(e.unwrap_err().1, Some(error));
    }
}

/// Every error is the one of the standard backend.
#[test]
fn the_same_errors_as_the_standard_backend() {
    let Some(b) = small(8) else { return };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    let (fifo, _end) = pipe(&b, &dir);
    let results = |b: &dyn IoBackend| {
        std::fs::write(&path, page(0)).unwrap();
        let file = open(b, &path);
        let full = open(b, "/dev/full");
        let fifo = open(b, fifo.path());
        let mut results = Vec::new();
        for offset in [0, PAGE as u64, i64::MAX as u64, 1 << 63, u64::MAX] {
            for len in [0, 10] {
                let read = file.read_exact_at(vec![0; len], offset);
                results.push(block_on(read).map(drop));
                let mut buf = vec![0; len];
                let buf = RawBuf::from_slice(&mut buf);
                // SAFETY: the memory is unused until the read is over.
                let read = unsafe { file.read_exact_at_raw(buf, offset) };
                results.push(block_on(read));
            }
        }
        for offset in [0, PAGE as u64, i64::MAX as u64, 1 << 63, u64::MAX] {
            for len in [0, 10] {
                let write = file.write_all_at(vec![0; len], offset);
                results.push(block_on(write).map(drop));
            }
        }
        results.push(block_on(full.write_all_at(vec![0; 10], 0)).map(drop));
        results.push(block_on(fifo.fsync()));
        results
            .into_iter()
            .map(|r| {
                r.map_err(|e| (e.kind, e.op, e.path, e.source.raw_os_error()))
            })
            .collect::<Vec<_>>()
    };
    let (ours, std) = (results(&b), results(&StdIoBackend));
    assert_eq!(ours, std);
    let kinds: Vec<_> =
        ours.into_iter().filter_map(|r| Some(r.err()?.0)).collect();
    assert!(kinds.contains(&OsErrorKind::ShortRead), "{kinds:?}");
    assert!(kinds.contains(&OsErrorKind::DiskFull), "{kinds:?}");
}

/// The kernel writes a part, up to the limit of the process, and then refuses.
#[test]
fn a_write_that_reaches_the_size_limit() {
    const TEST: &str = "a_write_that_reaches_the_size_limit";
    let Some(b) = small(8) else { return };
    if mode().is_none() {
        return assert_passed(&alone(TEST, "limit"));
    }
    let limit = libc::rlimit { rlim_cur: 5000, rlim_max: 5000 };
    // SAFETY: `limit` lives during the call. No code of ours depends on what
    // the signal does by default, which is to end the process.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
    let dir = tempfile::tempdir().unwrap();
    let result = |b: &dyn IoBackend, name: &str| {
        let file = create(b, &dir, name);
        let e = block_on(file.write_all_at(page(5), 0)).unwrap_err();
        let written = std::fs::read(file.path()).unwrap();
        (e.kind, e.source.raw_os_error(), written)
    };
    let ours = result(&b, "ours");
    assert_eq!((ours.1, ours.2.len()), (Some(libc::EFBIG), 5000));
    assert!(ours == result(&StdIoBackend, "std"));
}

/// Dropping the backend and its files waits for what is under way, although
/// nobody waits for the results. Then nothing of the ring is left.
#[test]
fn dropping_the_backend_waits_and_leaves_nothing() {
    const TEST: &str = "dropping_the_backend_waits_and_leaves_nothing";
    let Some(b) = small(8) else { return };
    if mode().is_none() {
        return assert_passed(&alone(TEST, "drop"));
    }
    let threads = || {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .map(|t| t.unwrap().path().join("comm"))
            .filter_map(|comm| std::fs::read_to_string(comm).ok())
            .filter(|comm| comm.trim() == "innodb-uring")
            .count()
    };
    let dir = tempfile::tempdir().unwrap();
    let (fifo, mut end) = pipe(&b, &dir);
    let file = create(&b, &dir, "f");
    let path = file.path().to_path_buf();
    // Forgotten raw futures: owned ones would keep the ring.
    let forget = |file: &dyn IoFile, i: usize, buf: Vec<u8>, write: bool| {
        let buf = RawBuf::from_slice(buf.leak());
        // SAFETY: the memory is never used again.
        mem::forget(unsafe {
            match write {
                true => file.write_all_at_raw(buf, (i * PAGE) as u64),
                false => file.read_exact_at_raw(buf, 0),
            }
        });
    };
    forget(&*fifo, 0, vec![0], false);
    for i in 0..100 {
        forget(&*file, i, page(i), true);
    }
    drop((file, fifo));
    assert_eq!(threads(), 1);
    assert_eq!(descriptors("[io_uring]").len(), 1);

    let over = AtomicBool::new(false);
    thread::scope(|s| {
        s.spawn(|| {
            drop(b);
            assert!(over.load(SeqCst), "a read was still under way");
        });
        thread::sleep(A_WHILE);
        over.store(true, SeqCst);
        end.write_all(&[1]).unwrap();
    });
    let expected: Vec<_> = (0..100).flat_map(page).collect();
    assert!(std::fs::read(path).unwrap() == expected);
    assert_eq!(threads(), 0);
    assert!(descriptors("[io_uring]").is_empty());
    assert!(descriptors("[eventfd]").is_empty());
    assert!(descriptors("/f").is_empty() && descriptors("/pipe").len() == 1);
}

/// A waker may drop the last file, and it runs on the ring's thread, which must
/// not wait for its own end.
#[test]
fn the_last_file_is_dropped_by_a_waker() {
    struct DropFile {
        file: StdMutex<Option<Arc<dyn IoFile>>>,
        dropped: mpsc::Sender<()>,
    }
    impl Wake for DropFile {
        fn wake(self: Arc<Self>) {
            drop(self.file.lock().unwrap().take());
            self.dropped.send(()).unwrap();
        }
    }
    let Some(b) = small(8) else { return };
    let dir = tempfile::tempdir().unwrap();
    let (file, mut end) = pipe(&b, &dir);
    let mut buf = [0];
    // A raw future, because an owned one also has a reference to the ring.
    // SAFETY: `buf` isn't used until the future is dropped.
    let mut read =
        unsafe { file.read_exact_at_raw(RawBuf::from_slice(&mut buf), 0) };
    let (dropped, is_dropped) = mpsc::channel();
    let waker = DropFile { file: StdMutex::new(Some(file)), dropped };
    let waker = Arc::new(waker).into();
    let mut read = std::pin::Pin::new(&mut read);
    assert!(read.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
    drop(b);
    end.write_all(&[1]).unwrap();
    is_dropped.recv_timeout(Duration::from_secs(20)).unwrap();
    block_on(read).unwrap();
}

/// A waker that panics harms nobody else.
#[test]
fn a_waker_panics() {
    struct Panic;
    impl Wake for Panic {
        fn wake(self: Arc<Self>) {
            panic!("a planted panic");
        }
    }
    let Some(b) = small(8) else { return };
    let dir = tempfile::tempdir().unwrap();
    let (file, mut end) = pipe(&b, &dir);
    let mut read = file.read_exact_at(vec![0; 1], 0);
    let waker = Arc::new(Panic).into();
    assert!(read.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
    end.write_all(&[1]).unwrap();
    block_on(create(&b, &dir, "f").write_all_at(page(0), 0)).unwrap();
    block_on(read).unwrap();
}

/// `io_uring_enter` fails. What the kernel has already goes on and gets its
/// result, and everything else gets an error at once. If the kernel doesn't
/// finish an operation, the process aborts.
#[test]
fn the_ring_fails() {
    let patience = match mode().as_deref() {
        None => {
            let Some(_) = small(8) else { return };
            assert_passed(&alone("the_ring_fails", "goes on"));
            let out = alone("the_ring_fails", "stuck");
            assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{out:?}");
            return;
        }
        Some("stuck") => A_WHILE,
        Some(_) => Duration::from_secs(60),
    };
    let limits = Limits { entries: 8, patience, ..Limits::default() };
    let worker = Worker::new(limits).unwrap();
    let shared = worker.shared.clone();
    // The log of the application panics.
    let log = tracing_subscriber::fmt()
        .with_writer(|| -> io::Stdout { panic!("a planted panic") })
        .finish();
    let thread = thread::spawn(move || {
        tracing::subscriber::with_default(log, || worker.run());
    });
    let b =
        UringBackend { ring: Arc::new(Ring { shared, thread: Some(thread) }) };
    let dir = tempfile::tempdir().unwrap();
    let (fifo, mut end) = pipe(&b, &dir);
    let file = create(&b, &dir, "f");
    let mut read = fifo.read_exact_at(vec![0; PAGE], 0);
    start(&mut read);
    block_on(file.fsync()).unwrap();
    // Something else takes the place of the ring.
    let null = File::open("/dev/null").unwrap();
    // SAFETY: the call has no memory. The ring's thread finds out by an error.
    unsafe { libc::dup2(null.as_raw_fd(), descriptors("[io_uring]")[0]) };
    for _ in 0..3 {
        let e = block_on(file.write_all_at(page(0), 0)).unwrap_err();
        assert_eq!((e.kind, e.op), (OsErrorKind::Other, "write"));
        assert!(e.to_string().contains("io_uring failed"), "{e}");
    }
    assert!(std::fs::read(file.path()).unwrap().is_empty());
    if mode().unwrap() == "stuck" {
        thread::sleep(Duration::from_secs(20));
        return;
    }
    start(&mut read);
    end.write_all(&page(1)).unwrap();
    assert!(block_on(read).unwrap() == page(1));
    block_on(file.fsync()).unwrap_err();
    // The thread still ends.
    drop((file, fifo, b));
}

/// The ring's thread panics. The operation in the kernel gets its result, and
/// all others get an error.
#[test]
fn the_thread_of_the_ring_panics() {
    let limits = Limits { entries: 2, ..Limits::default() };
    let Some(_) = with_limits(limits) else { return };
    let mut worker = Worker::new(limits).unwrap();
    // The second operation finds a slot that doesn't exist.
    worker.slots.used.push(None);
    worker.slots.free.insert(0, usize::MAX);
    let b = UringBackend { ring: Arc::new(Ring::start(worker).unwrap()) };
    let dir = tempfile::tempdir().unwrap();
    let (fifo, mut end) = pipe(&b, &dir);
    let file = create(&b, &dir, "f");
    let mut read = fifo.read_exact_at(vec![0; PAGE], 0);
    start(&mut read);
    thread::sleep(A_WHILE); // The kernel has the read.
    for _ in 0..3 {
        block_on(file.write_all_at(page(0), 0)).unwrap_err();
    }
    start(&mut read);
    end.write_all(&page(1)).unwrap();
    assert!(block_on(read).unwrap() == page(1));
    block_on(file.fsync()).unwrap_err();
}

/// The backend is dropped right after the future of an operation that its
/// thread hasn't seen yet. The thread finds only an empty ticket, and must end.
#[test]
fn the_backend_is_dropped_after_a_future() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    std::fs::write(&path, page(1)).unwrap();
    let (ended, all) = mpsc::channel();
    thread::spawn(move || {
        for i in 0..10_000 {
            let Some(b) = small(8) else { return };
            let file = open(&b, &path);
            let mut read = file.read_exact_at(vec![0; PAGE], 0);
            start(&mut read);
            drop(read);
            drop(file);
            drop(b);
            ended.send(i).unwrap();
        }
    });
    let mut n = 0;
    loop {
        match all.recv_timeout(Duration::from_secs(20)) {
            Ok(_) => n += 1,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(_) => panic!("the drop hangs, after {n} good ones"),
        }
    }
}

/// A file for the ring that is opened with `O_DIRECT`, has `len` bytes, and
/// whose file system says that it wants these alignments. `None` if it has no
/// `O_DIRECT`.
fn direct_file(
    b: &UringBackend,
    dir: &TempDir,
    len: usize,
    (mem, block): (usize, usize),
) -> Option<UringFile> {
    let path = dir.path().join("direct");
    let data: Vec<u8> = (0..len).map(|i| (i / 512) as u8).collect();
    std::fs::write(&path, data).unwrap();
    let mut file =
        OsFile::create_with(&path, CreateMode::OsFileOpen, DIRECT).unwrap();
    file.direct.as_ref()?;
    file.direct = Some(Direct::new(mem, block));
    let std = StdIoFile { file: Arc::new(file), path, writes: None };
    Some(UringFile::new(std, b.ring.clone()))
}

fn is_direct(file: &UringFile) -> bool {
    // SAFETY: an open descriptor and no pointers.
    let flags =
        unsafe { libc::fcntl(file.std.file.as_raw_fd(), libc::F_GETFL) };
    assert_ne!(flags, -1);
    flags & libc::O_DIRECT != 0
}

/// A file system that reports too small an alignment, for the memory or for
/// offsets, is found out when the file is opened. No operation fails.
#[test]
fn a_wrong_alignment_is_found_at_the_opening() {
    let Some(b) = small(8) else { return };
    let dir = tempfile::tempdir().unwrap();
    let Some(file) = direct_file(&b, &dir, 4 * PAGE, (4096, 4096)) else {
        return;
    };
    assert!(is_direct(&file));
    // Does this one take anything? Then nothing is wrong with 1.
    let (mut takes_all, buf) = (true, &mut [0; 8]);
    for offset in [0, 1] {
        use std::os::unix::fs::FileExt;
        let file = &file.std.file.file;
        takes_all &= file.read_at(&mut buf[1..4], offset).is_ok();
    }
    let file = direct_file(&b, &dir, 4 * PAGE, (1, 1)).unwrap();
    assert_eq!(is_direct(&file), takes_all);
    let read = block_on(file.read_exact_at(vec![0; 700], 513)).unwrap();
    assert!(read[..511] == [1; 511] && read[511..] == [2; 189]);
    // Nothing can be found out about an empty file.
    let file = direct_file(&b, &dir, 0, (1, 1)).unwrap();
    assert!(!is_direct(&file));
    block_on(file.write_all_at(vec![3; 700], 513)).unwrap();
}

/// Memory that isn't aligned is copied, and the file stays direct.
#[test]
fn direct_operations_with_any_memory() {
    let Some(b) = small(8) else { return };
    let dir = tempfile::tempdir().unwrap();
    let Some(file) = direct_file(&b, &dir, 4 * PAGE, (4096, 4096)) else {
        return;
    };
    let mut memory = vec![0; PAGE + 4096];
    let aligned = memory.as_ptr().align_offset(4096);
    for (i, shift) in [0, 1, 512].into_iter().enumerate() {
        let start = (aligned + shift) % 4096;
        let part = &mut memory[start..start + PAGE];
        let offset = (i * PAGE) as u64;
        part.copy_from_slice(&page(i));
        let raw = RawBuf::from_slice(part);
        // SAFETY: `memory` lives longer, and nobody else uses it meanwhile.
        block_on(unsafe { file.write_all_at_raw(raw, offset) }).unwrap();
        part.fill(0);
        let raw = RawBuf::from_slice(part);
        // SAFETY: as above.
        block_on(unsafe { file.read_exact_at_raw(raw, offset) }).unwrap();
        assert!(*part == page(i));
        let read = file.read_exact_at(vec![0; PAGE], offset);
        assert!(block_on(read).unwrap() == page(i));
        let write = file.write_all_at(page(i + 5), offset);
        assert!(block_on(write).unwrap() == page(i + 5));
        let read = file.read_exact_at(vec![0; PAGE], offset);
        assert!(block_on(read).unwrap() == page(i + 5));
    }
    assert!(is_direct(&file));
}

/// A direct read that ends in the middle of a block has met the end of the
/// file. The kernel isn't asked again, which could be an `EINVAL`.
#[test]
fn a_direct_read_at_an_odd_end() {
    let Some(b) = small(8) else { return };
    let dir = tempfile::tempdir().unwrap();
    let len = PAGE + 5000;
    let Some(file) = direct_file(&b, &dir, len, (4096, 4096)) else { return };
    let read = file.read_exact_at(vec![0; PAGE], PAGE as u64);
    let e = block_on(read).unwrap_err();
    assert_eq!(e.kind, OsErrorKind::ShortRead, "{e}");
    assert!(is_direct(&file));
    let over = Arc::new(Completion::default());
    let mut op = Op {
        file: file.std.file.clone(),
        kind: Kind::Read,
        mem: Mem::Owned(vec![0; PAGE]),
        offset: 0,
        done: 0,
        hand_over: false,
        reply: oneshot::channel().0,
        signal: SignalOnDrop(over),
    };
    assert!(op.completed(8192).is_none());
    let e = op.completed(904).unwrap().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
}
