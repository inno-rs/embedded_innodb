//! Tests of the contract in [`crate::os::os0io`] for any backend with real
//! files. A backend runs all of them with one line:
//!
//! ```ignore
//! io_contract_suite!(my_backend, Some(Arc::new(MyBackend)));
//! ```
//!
//! With `None` they do nothing: this system can't run the backend.

use std::{
    future::{Future, poll_fn},
    path::Path,
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Poll, Wake, Waker},
    thread,
    time::{Duration, Instant},
};

use rand::{Rng, SeedableRng, rngs::StdRng};
use tokio::runtime::{Builder, Handle, Runtime};

use super::{
    os0file::{CreateMode, OpenFlags, OsErrorKind, OsResult},
    os0io::{
        FlaggedBackend, IoBackend, IoFile, MAX_WRITERS, RawBuf, WriteQueue,
        default_backend,
    },
};

/// Defines a module `$name` with all tests of the contract. `$backend` is an
/// `Option<Arc<dyn IoBackend>>`.
macro_rules! io_contract_suite {
    ($name:ident, $backend:expr) => {
        $crate::os::os0io_tests::io_contract_suite!(
            $name,
            $backend,
            buffers_come_back,
            reads_beyond_the_end,
            sizes,
            names,
            locks,
            errors_have_their_kind,
            a_write_that_the_kernel_splits,
            a_thousand_operations_at_once,
            many_tasks_on_one_file,
            dropped_owned_operations,
            dropped_raw_operations,
            the_runtime_ends,
            nothing_runs_after_the_runtime,
            no_runtime,
        );
    };
    ($name:ident, $backend:expr, $($test:ident,)*) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            $(
                #[test]
                fn $test() {
                    let backend: Option<
                        std::sync::Arc<dyn $crate::os::os0io::IoBackend>,
                    > = $backend;
                    if let Some(backend) = backend {
                        $crate::os::os0io_tests::run(
                            backend,
                            $crate::os::os0io_tests::$test,
                        );
                    }
                }
            )*
        }
    };
}
pub(crate) use io_contract_suite;

io_contract_suite!(std_backend, Some(default_backend()));

// `O_DIRECT` on Linux, if the file system of the temporary directory has it.
io_contract_suite!(
    std_backend_direct,
    Some(FlaggedBackend::wrap(
        default_backend(),
        OpenFlags { sync: false, nocache: true },
    ))
);

/// All threads for blocking calls are busy when the runtime ends. A write that
/// waits for one of them never begins, and nobody waits for it.
///
/// The workers of a runtime are such threads as well. With two of them, one can
/// end while the other still drops the task, and then it does the write. The
/// drop waits for that, so nothing changes after it.
#[test]
fn a_queued_operation_is_given_up() {
    run(default_backend(), |backend, dir| {
        let file = block_on(file_of(&*backend, &dir.join("f"), 1, 1));
        for workers in [0, 1, 2] {
            block_on(file.write_all_at(page(1), 0)).unwrap();
            let mut rt = match workers {
                0 => Builder::new_current_thread(),
                _ => Builder::new_multi_thread(),
            };
            rt.worker_threads(workers.max(1)).max_blocking_threads(1);
            let rt = rt.build().unwrap();
            let (release, busy) = mpsc::channel::<()>();
            let (over, blocker) = mpsc::channel::<()>();
            rt.spawn_blocking(move || {
                let _ = busy.recv();
                drop(over);
            });
            let (lock, unlocked) = mpsc::channel::<()>();
            let mut write = file.write_all_at(page(2), 0);
            rt.block_on(async {
                assert!(poll_times(&mut write, 1).await.is_none());
            });
            // Also a task that was never polled drops the write first.
            rt.spawn(async move {
                write.await.unwrap();
                drop(lock);
            });
            rt.shutdown_background();
            unlocked.recv().unwrap_err();
            let before = block_on(read(&*file, 0)).unwrap();
            let given_up = before == page(1);
            assert!(given_up || workers == 2, "{workers} workers: it began");
            assert!(given_up || before == page(2), "half a write");
            drop(release);
            blocker.recv().unwrap_err();
            thread::sleep(Duration::from_millis(20));
            let after = block_on(read(&*file, 0)).unwrap();
            assert!(before == after, "{workers} workers: a late write");
        }
    });
}

/// What the cache of the system has is read at once. If only the beginning is
/// there, that isn't enough, and the ordinary read gets everything.
///
/// The files are in `target`, because the temporary directory is often a tmpfs,
/// which can't read like that. On other such file systems this does nothing.
#[cfg(target_os = "linux")]
#[test]
fn reads_from_the_cache_of_the_system() {
    use std::os::{fd::AsRawFd, unix::fs::FileExt};

    use super::os0file::OsFile;

    const PAGES: usize = 64;
    let dir = tempfile::tempdir_in("target").unwrap();
    let path = dir.path().join("f");
    let content: Vec<u8> = (0..PAGES as u32).flat_map(page).collect();
    let file = block_on(async {
        let file = create(&*default_backend(), &path).await;
        file.write_all_at(content.clone(), 0).await.unwrap();
        file.fsync().await.unwrap();
        file
    });
    let probe = OsFile::create(&path, CreateMode::OsFileOpen).unwrap();
    let mut buf = vec![0; content.len()];
    if !probe.read_cached_at(&mut buf, 0) {
        return;
    }
    buf.fill(0);
    let raw = RawBuf::from_slice(&mut buf);
    // SAFETY: the buffer is used only here.
    let cached = |offset| unsafe { file.read_cached_raw(raw, offset) };
    // Not all of it is in the file.
    assert!(!cached(PAGE as u64));
    assert!(!cached(content.len() as u64));
    assert!(cached(0));
    assert!(buf == content);

    // Leaves only the first page in the cache.
    let first_only = || {
        let f = std::fs::File::open(&path).unwrap();
        for advice in [libc::POSIX_FADV_DONTNEED, libc::POSIX_FADV_RANDOM] {
            // SAFETY: only a hint for an open file.
            let r =
                unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, advice) };
            assert_eq!(r, 0);
        }
        f.read_exact_at(&mut [0; PAGE], 0).unwrap();
    };
    first_only();
    buf.fill(0);
    // SAFETY: as above.
    let raw = RawBuf::from_slice(&mut buf);
    assert!(!unsafe { file.read_cached_raw(raw, 0) });
    first_only();
    runtime(0).block_on(read_raw(&*file, &mut buf, 0)).unwrap();
    assert!(buf == content);
}

/// Only a few threads write to a file at the same time. If a runtime has ended
/// and throws its writers away, the writes of other runtimes are done too.
#[test]
fn a_file_has_few_writers() {
    let queue = Arc::new(WriteQueue::default());
    let (done, results) = mpsc::channel();
    let writers = Arc::new(AtomicUsize::new(0));
    let push = |on: &Handle| {
        let (done, writers) = (done.clone(), writers.clone());
        let write = move || {
            let n = writers.fetch_add(1, Ordering::SeqCst) + 1;
            thread::sleep(Duration::from_millis(1));
            writers.fetch_sub(1, Ordering::SeqCst);
            done.send(n).unwrap();
        };
        queue.push(on, Box::new(write));
    };
    let wait = || {
        let r = results.recv_timeout(Duration::from_secs(60));
        r.expect("nobody does the write")
    };
    let rt = runtime(2);
    // The second time, the first writers have gone.
    for _ in 0..2 {
        (0..50).for_each(|_| push(rt.handle()));
        let most = (0..50).map(|_| wait()).max().unwrap();
        assert!(most <= MAX_WRITERS, "{most}");
        thread::sleep(Duration::from_millis(20));
    }
    let ended = runtime(0).handle().clone();
    for on in [&ended, &ended, rt.handle()] {
        push(on);
    }
    for _ in 0..3 {
        wait();
    }
}

const PAGE: usize = 4096;

/// Runs `test` in a directory of its own. A backend that breaks the contract
/// can hang, so this doesn't wait for ever.
pub(crate) fn run(
    backend: Arc<dyn IoBackend>,
    test: fn(Arc<dyn IoBackend>, &Path),
) {
    let (tx, ended) = mpsc::channel::<()>();
    let t = thread::spawn(move || {
        let _tx = tx;
        let dir = tempfile::tempdir().unwrap();
        test(backend, dir.path());
    });
    let r = ended.recv_timeout(Duration::from_secs(120));
    assert_eq!(r, Err(mpsc::RecvTimeoutError::Disconnected), "it hangs");
    if let Err(e) = t.join() {
        std::panic::resume_unwind(e);
    }
}

/// A runtime with `workers` threads, or only that of the caller. It has no
/// drivers, because a backend must not need them.
fn runtime(workers: usize) -> Runtime {
    match workers {
        0 => Builder::new_current_thread().build(),
        n => Builder::new_multi_thread().worker_threads(n).build(),
    }
    .unwrap()
}

/// Runs `f` without a runtime.
fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(r) = f.as_mut().poll(&mut cx) {
            return r;
        }
        thread::park();
    }
}

/// Polls `f` up to `n` times, and gives up then.
async fn poll_times<F: Future + Unpin>(
    f: &mut F,
    mut n: usize,
) -> Option<F::Output> {
    poll_fn(|cx| {
        if n == 0 {
            return Poll::Ready(None);
        }
        n -= 1;
        match Pin::new(&mut *f).poll(cx) {
            Poll::Ready(r) => Poll::Ready(Some(r)),
            Poll::Pending => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    })
    .await
}

/// A page that has `word` everywhere.
fn page(word: u32) -> Vec<u8> {
    word.to_le_bytes().repeat(PAGE / 4)
}

fn words(page: &[u8]) -> impl Iterator<Item = u32> {
    page.as_chunks().0.iter().map(|w| u32::from_le_bytes(*w))
}

fn at(page_no: usize) -> u64 {
    (page_no * PAGE) as u64
}

async fn create(backend: &dyn IoBackend, path: &Path) -> Arc<dyn IoFile> {
    backend.open(path.into(), CreateMode::OsFileCreate).await.unwrap()
}

/// A new file with `n` pages of `word`.
async fn file_of(
    backend: &dyn IoBackend,
    path: &Path,
    n: usize,
    word: u32,
) -> Arc<dyn IoFile> {
    let file = create(backend, path).await;
    file.write_all_at(page(word).repeat(n), 0).await.unwrap();
    file
}

async fn read(file: &dyn IoFile, page_no: usize) -> OsResult<Vec<u8>> {
    file.read_exact_at(vec![0; PAGE], at(page_no)).await
}

async fn read_raw(
    file: &dyn IoFile,
    buf: &mut [u8],
    offset: u64,
) -> OsResult<()> {
    // SAFETY: `buf` is borrowed until the future has ended or is dropped.
    unsafe { file.read_exact_at_raw(RawBuf::from_slice(buf), offset) }.await
}

async fn write_raw(
    file: &dyn IoFile,
    buf: &mut [u8],
    offset: u64,
) -> OsResult<()> {
    // SAFETY: as above.
    unsafe { file.write_all_at_raw(RawBuf::from_slice(buf), offset) }.await
}

/// Reads and writes of any length, at any offset, return the same buffer. They
/// don't need the handle any more once they are called.
pub(crate) fn buffers_come_back(backend: Arc<dyn IoBackend>, dir: &Path) {
    runtime(0).block_on(async {
        let path = dir.join("f");
        let file = create(&*backend, &path).await;
        assert_eq!(file.path(), path);
        let data: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
        let buf = data.clone();
        let ptr = buf.as_ptr();
        let write = file.write_all_at(buf, 10_003);
        drop(file);
        let buf = write.await.unwrap();
        assert_eq!((buf.as_ptr(), &buf), (ptr, &data));

        let open = backend.open(path, CreateMode::OsFileOpen).await;
        let file = open.unwrap();
        assert_eq!(file.size().await.unwrap(), 15_003);
        let buf = vec![1; 15_003];
        let ptr = buf.as_ptr();
        let read = file.read_exact_at(buf, 0);
        drop(file.clone());
        let buf = read.await.unwrap();
        assert_eq!(buf.as_ptr(), ptr);
        assert!(buf[..10_003].iter().all(|&b| b == 0), "a gap has zeros");
        assert_eq!(buf[10_003..], data);

        let mut frame = data.clone();
        write_raw(&*file, &mut frame, 1).await.unwrap();
        frame.fill(0);
        read_raw(&*file, &mut frame, 1).await.unwrap();
        assert_eq!(frame, data);
        file.fsync().await.unwrap();
    });
}

/// A read that the file is too short for fails. One of nothing works
/// everywhere.
pub(crate) fn reads_beyond_the_end(backend: Arc<dyn IoBackend>, dir: &Path) {
    runtime(0).block_on(async {
        let path = dir.join("f");
        let file = file_of(&*backend, &path, 1, 7).await;
        for offset in [1, PAGE as u64 - 1, PAGE as u64, 1 << 40] {
            let r = file.read_exact_at(vec![0; PAGE], offset).await;
            let e = r.unwrap_err();
            assert_eq!(e.kind, OsErrorKind::ShortRead, "{e}");
            assert_eq!(e.path, path);
            let r = read_raw(&*file, &mut page(0), offset).await;
            let e = r.unwrap_err();
            assert_eq!(e.kind, OsErrorKind::ShortRead, "{e}");
            assert_eq!(e.path, path);
        }
        for offset in [0, PAGE as u64, 1 << 40] {
            let r = file.read_exact_at(Vec::new(), offset).await;
            assert!(r.unwrap().is_empty());
            read_raw(&*file, &mut [], offset).await.unwrap();
        }
        file.write_all_at(Vec::new(), 1 << 40).await.unwrap();
        assert_eq!(file.size().await.unwrap(), PAGE as u64);
        assert_eq!(read(&*file, 0).await.unwrap(), page(7));
    });
}

/// A file grows with zeros, and shrinks.
pub(crate) fn sizes(backend: Arc<dyn IoBackend>, dir: &Path) {
    runtime(0).block_on(async {
        let file = file_of(&*backend, &dir.join("f"), 2, 7).await;
        file.set_len(at(1)).await.unwrap();
        assert_eq!(file.size().await.unwrap(), at(1));
        let e = read(&*file, 1).await.unwrap_err();
        assert_eq!(e.kind, OsErrorKind::ShortRead);
        file.set_len(at(3)).await.unwrap();
        assert_eq!(file.size().await.unwrap(), at(3));
        for (n, word) in [7, 0, 0].into_iter().enumerate() {
            assert_eq!(read(&*file, n).await.unwrap(), page(word));
        }
    });
}

/// How files are opened, renamed and deleted.
pub(crate) fn names(backend: Arc<dyn IoBackend>, dir: &Path) {
    use CreateMode::{OsFileCreatePath, OsFileOpen, OsFileOverwrite};
    let kind = |r: OsResult<Arc<dyn IoFile>>| r.unwrap_err().kind;
    runtime(0).block_on(async {
        let (a, b) = (dir.join("a"), dir.join("b"));
        let open = |path: &Path, mode| backend.open(path.into(), mode);
        assert_eq!(kind(open(&a, OsFileOpen).await), OsErrorKind::NotFound);
        file_of(&*backend, &a, 1, 7).await;
        let r = open(&a, CreateMode::OsFileCreate).await;
        assert_eq!(kind(r), OsErrorKind::AlreadyExists);
        backend.rename(a.clone(), b.clone()).await.unwrap();
        assert_eq!(kind(open(&a, OsFileOpen).await), OsErrorKind::NotFound);
        let file = open(&b, OsFileOpen).await.unwrap();
        assert_eq!(read(&*file, 0).await.unwrap(), page(7));
        let file = open(&b, OsFileOverwrite).await.unwrap();
        assert_eq!(file.size().await.unwrap(), 0);
        let in_new_dir = dir.join("d").join("c");
        open(&in_new_dir, OsFileCreatePath).await.unwrap();

        let mut found = backend.read_dir(dir.into()).await.unwrap();
        found.sort();
        assert_eq!(found, [(b.clone(), false), (dir.join("d"), true)]);
        let e = backend.create_dir(dir.join("d")).await.unwrap_err();
        assert_eq!(e.kind, OsErrorKind::AlreadyExists);
        let e = backend.remove_dir(dir.join("e")).await.unwrap_err();
        assert_eq!(e.kind, OsErrorKind::NotFound);
        backend.sync_dir(dir.into()).await.unwrap();
        backend.sync_dir("".into()).await.unwrap();
        backend.delete(b.clone()).await.unwrap();
        let e = backend.delete(b).await.unwrap_err();
        assert_eq!(e.kind, OsErrorKind::NotFound);
    });
}

/// One open file at a time has the lock, until it is given back or closed.
pub(crate) fn locks(backend: Arc<dyn IoBackend>, dir: &Path) {
    runtime(0).block_on(async {
        let path = dir.join("f");
        let first = create(&*backend, &path).await;
        let open = backend.open(path, CreateMode::OsFileOpen).await;
        let second = open.unwrap();
        first.try_lock().await.unwrap();
        second.try_lock().await.unwrap_err();
        first.unlock().await.unwrap();
        second.try_lock().await.unwrap();
        first.try_lock().await.unwrap_err();
        drop(second);
        // A process that another test starts has a copy of the descriptor for
        // a moment (`OsFile::unlock`).
        let start = Instant::now();
        while let Err(e) = first.try_lock().await {
            assert!(start.elapsed() < Duration::from_secs(5), "{e}");
            thread::sleep(Duration::from_millis(1));
        }
    });
}

/// A full disk is told apart from other errors, and an fsync reports its
/// error.
pub(crate) fn errors_have_their_kind(backend: Arc<dyn IoBackend>, _: &Path) {
    if !cfg!(target_os = "linux") {
        return;
    }
    runtime(0).block_on(async {
        let open =
            |path: &str| backend.open(path.into(), CreateMode::OsFileRaw);
        let full = open("/dev/full").await.unwrap();
        let e = full.write_all_at(page(1), 0).await.unwrap_err();
        assert_eq!(e.kind, OsErrorKind::DiskFull, "{e}");
        assert_eq!(e.path, Path::new("/dev/full"));
        let e = write_raw(&*full, &mut page(1), 0).await.unwrap_err();
        assert_eq!(e.kind, OsErrorKind::DiskFull, "{e}");
        assert_eq!(e.path, Path::new("/dev/full"));
        // Such a device can't do it.
        let e = open("/dev/null").await.unwrap().fsync().await.unwrap_err();
        assert_eq!(e.kind, OsErrorKind::Other, "{e}");
        assert_eq!(e.path, Path::new("/dev/null"));
    });
}

/// Linux writes at most 2 GiB less a page in one call. The rest must follow.
/// The memory is never touched.
pub(crate) fn a_write_that_the_kernel_splits(
    backend: Arc<dyn IoBackend>,
    _: &Path,
) {
    if !cfg!(all(target_os = "linux", target_pointer_width = "64")) {
        return;
    }
    runtime(0).block_on(async {
        let null = backend.open("/dev/null".into(), CreateMode::OsFileRaw);
        let null = null.await.unwrap();
        let mut buf = vec![0; (2 << 30) + PAGE];
        write_raw(&*null, &mut buf, 0).await.unwrap();
        null.write_all_at(buf, 0).await.unwrap();
    });
}

/// One task starts more operations on a file than any queue has room for, and
/// waits for them in another order. Each gets its own result.
pub(crate) fn a_thousand_operations_at_once(
    backend: Arc<dyn IoBackend>,
    dir: &Path,
) {
    const N: usize = 1000;
    /// Starts all of `ops`, and waits for the last one first.
    async fn all<T>(
        mut ops: Vec<Pin<Box<dyn Future<Output = T> + Send + '_>>>,
    ) -> Vec<T> {
        let mut done = Vec::new();
        for op in &mut ops {
            done.push(poll_times(op, 1).await);
        }
        for (op, done) in ops.iter_mut().zip(&mut done).rev() {
            if done.is_none() {
                *done = Some(op.await);
            }
        }
        done.into_iter().map(Option::unwrap).collect()
    }

    runtime(0).block_on(async {
        let file = &*create(&*backend, &dir.join("f")).await;
        let mut frames: Vec<_> = (0..N as u32).map(page).collect();
        let writes = frames.iter_mut().enumerate().map(|(i, frame)| {
            Box::pin(async move {
                match i % 2 {
                    0 => write_raw(file, frame, at(i)).await,
                    _ => file
                        .write_all_at(frame.clone(), at(i))
                        .await
                        .map(|buf| assert_eq!(&buf, frame)),
                }
            }) as _
        });
        for r in all::<OsResult<()>>(writes.collect()).await {
            r.unwrap();
        }
        assert_eq!(file.size().await.unwrap(), at(N));
        // The last ones are beyond the end.
        let reads = (0..N + 100).map(|i| {
            Box::pin(async move {
                let mut frame = page(0);
                match i % 3 {
                    0 => read_raw(file, &mut frame, at(i)).await?,
                    _ => frame = file.read_exact_at(frame, at(i)).await?,
                }
                OsResult::Ok(frame)
            }) as _
        });
        let results = all::<OsResult<Vec<u8>>>(reads.collect()).await;
        for (i, r) in results.into_iter().enumerate() {
            match r {
                Ok(p) => assert!(i < N && p == page(i as u32), "page {i}"),
                Err(e) => {
                    assert!(i >= N, "page {i}: {e}");
                    assert_eq!(e.kind, OsErrorKind::ShortRead);
                }
            }
        }
    });
}

/// Tasks on several threads write and read pages of their own in one file,
/// while others sync it and ask for its size.
pub(crate) fn many_tasks_on_one_file(backend: Arc<dyn IoBackend>, dir: &Path) {
    const TASKS: usize = 32;
    let rt = runtime(4);
    rt.block_on(async {
        let file = file_of(&*backend, &dir.join("f"), TASKS, 0).await;
        let tasks: Vec<_> = (0..TASKS)
            .map(|t| {
                let file = file.clone();
                tokio::spawn(async move {
                    let mut frame = page(0);
                    for round in 0..50 {
                        let now = page((t * 100 + round) as u32);
                        if round % 2 == 0 {
                            file.write_all_at(now.clone(), at(t))
                                .await
                                .unwrap();
                            read_raw(&*file, &mut frame, at(t)).await.unwrap();
                            assert_eq!(frame, now);
                        } else {
                            frame.copy_from_slice(&now);
                            write_raw(&*file, &mut frame, at(t))
                                .await
                                .unwrap();
                            assert_eq!(read(&*file, t).await.unwrap(), now);
                        }
                        match t % 8 {
                            0 => file.fsync().await.unwrap(),
                            1 => assert_eq!(
                                file.size().await.unwrap(),
                                at(TASKS)
                            ),
                            _ => {}
                        }
                    }
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
    });
}

/// Runs `TASKS` tasks at once on runtimes of both kinds.
fn on_each_runtime<F: Future<Output = ()> + Send + 'static>(
    mut task: impl FnMut(usize, usize) -> F,
) {
    for workers in [0, 2] {
        let rt = runtime(workers);
        let tasks: Vec<_> =
            (0..TASKS).map(|t| rt.spawn(task(workers, t))).collect();
        rt.block_on(async {
            for t in tasks {
                t.await.unwrap();
            }
        });
    }
}
const TASKS: usize = 8;

/// Owned operations are dropped at random moments. A write is done, or not, or
/// in part, but nothing else gets into the file, and a read changes no memory
/// that somebody else has by then.
pub(crate) fn dropped_owned_operations(
    backend: Arc<dyn IoBackend>,
    dir: &Path,
) {
    const ROUNDS: usize = 300;
    const OLD: u32 = 1;
    const NEW: u32 = 2;
    const OTHER: u32 = 3;
    on_each_runtime(|workers, t| {
        let backend = backend.clone();
        let path = dir.join(format!("{workers}-{t}"));
        async move {
            let mut rng = StdRng::seed_from_u64(t as u64);
            let file = file_of(&*backend, &path, ROUNDS, OLD).await;
            let mut others = Vec::new();
            let mut written = Vec::new();
            for i in 0..ROUNDS {
                let polls = rng.random_range(0..100);
                let mut write = file.write_all_at(page(NEW), at(i));
                let r = poll_times(&mut write, polls).await;
                written.push(r.map(|r| r.unwrap()).is_some());
                drop(write);
                // It probably gets the memory, if it is free.
                others.push(page(OTHER));

                let polls = rng.random_range(0..100);
                let mut read = file.read_exact_at(page(0), at(i));
                let r = poll_times(&mut read, polls).await;
                if let Some(r) = r {
                    let r = r.unwrap();
                    assert!(words(&r).all(|w| w == OLD || w == NEW));
                }
                drop(read);
                others.push(page(OTHER));
            }
            // What is still running gets time to do harm.
            tokio::task::spawn_blocking(|| {
                thread::sleep(Duration::from_millis(20));
            })
            .await
            .unwrap();
            assert!(others.iter().all(|p| *p == page(OTHER)), "memory");
            for (i, written) in written.into_iter().enumerate() {
                let now = read(&*file, i).await.unwrap();
                assert!(
                    words(&now).all(|w| w == NEW || (w == OLD && !written)),
                    "page {i}, written: {written}"
                );
            }
        }
    });
}

/// Raw operations are dropped at random moments, also by all threads of the
/// runtime at once. When the drop returns, the operation is over: it uses
/// neither the memory nor the file any more.
pub(crate) fn dropped_raw_operations(backend: Arc<dyn IoBackend>, dir: &Path) {
    const ROUNDS: usize = 300;
    const FIRST: u32 = 1;
    const SECOND: u32 = 2;
    const OTHER: u32 = 3;
    on_each_runtime(|workers, t| {
        let backend = backend.clone();
        let path = dir.join(format!("{workers}-{t}"));
        async move {
            let mut rng = StdRng::seed_from_u64(t as u64);
            let file = file_of(&*backend, &path, ROUNDS, 0).await;
            // Each memory is used once, so that a late read shows.
            let mut frames = vec![page(FIRST); ROUNDS];
            for (i, frame) in frames.iter_mut().enumerate() {
                let polls = rng.random_range(0..30);
                // SAFETY: `frame` is not used before the drop.
                let mut write = unsafe {
                    file.write_all_at_raw(RawBuf::from_slice(frame), at(i))
                };
                if let Some(r) = poll_times(&mut write, polls).await {
                    r.unwrap();
                }
                drop(write);
                frame.copy_from_slice(&page(OTHER));
                file.write_all_at(page(SECOND), at(i)).await.unwrap();

                let polls = rng.random_range(0..30);
                // SAFETY: as above.
                let mut read = unsafe {
                    file.read_exact_at_raw(RawBuf::from_slice(frame), at(i))
                };
                if let Some(r) = poll_times(&mut read, polls).await {
                    r.unwrap();
                }
                drop(read);
                frame.copy_from_slice(&page(OTHER));
            }
            for (i, frame) in frames.iter().enumerate() {
                assert_eq!(*frame, page(OTHER), "a late read of page {i}");
                let now = read(&*file, i).await.unwrap();
                assert_eq!(now, page(SECOND), "a late write of page {i}");
            }
        }
    });
}

/// The memory of a raw operation. It is changed as soon as its task has gone,
/// and goes to the test then.
struct Frame {
    mem: Vec<u8>,
    gone: mpsc::Sender<Vec<u8>>,
}

const GONE: u8 = 0xFF;

impl Drop for Frame {
    fn drop(&mut self) {
        self.mem.fill(GONE);
        let _ = self.gone.send(std::mem::take(&mut self.mem));
    }
}

/// The runtime ends while tasks write and read. All writes that returned are in
/// the file, and no read changes memory whose owner has gone.
pub(crate) fn the_runtime_ends(backend: Arc<dyn IoBackend>, dir: &Path) {
    /// So large that some of them are always running.
    const PART: usize = 64 * PAGE;
    const N: usize = 32;
    let part = |word| page(word).repeat(PART / PAGE);
    let place = |t: usize| (t * PART) as u64;
    let mut rng = StdRng::seed_from_u64(1);
    for round in 0..60 {
        let rt = runtime([0, 2][round % 2]);
        let path = dir.join("f");
        let file = block_on(file_of(&*backend, &path, N * PART / PAGE, 0));
        let counters = || -> Arc<Vec<AtomicU32>> {
            Arc::new((0..N).map(|_| AtomicU32::new(0)).collect())
        };
        let (begun, done) = (counters(), counters());
        let (gone, frames) = mpsc::channel();
        for t in 0..N {
            let (begun, done) = (begun.clone(), done.clone());
            let file = file.clone();
            let mut frame = Frame { mem: part(0), gone: gone.clone() };
            rt.spawn(async move {
                for i in 1.. {
                    let kind = t % 3;
                    let r = match kind {
                        0 => {
                            let buf = part(i);
                            begun[t].store(i, Ordering::SeqCst);
                            file.write_all_at(buf, place(t)).await.err()
                        }
                        1 => {
                            frame.mem.copy_from_slice(&part(i));
                            begun[t].store(i, Ordering::SeqCst);
                            let mem = &mut frame.mem;
                            write_raw(&*file, mem, place(t)).await.err()
                        }
                        _ => {
                            let mem = &mut frame.mem;
                            read_raw(&*file, mem, place(t - 1)).await.err()
                        }
                    };
                    if let Some(e) = r {
                        assert_eq!(e.kind, OsErrorKind::RuntimeEnded, "{e}");
                        break;
                    }
                    if kind < 2 {
                        done[t].store(i, Ordering::SeqCst);
                    }
                }
            });
        }
        drop(gone);
        let time = Duration::from_micros(rng.random_range(0..5000));
        rt.block_on(async {
            let start = Instant::now();
            while start.elapsed() < time {
                tokio::task::yield_now().await;
            }
        });
        if round % 4 < 2 {
            drop(rt);
        } else {
            rt.shutdown_background();
        }
        let from: Vec<_> =
            done.iter().map(|n| n.load(Ordering::SeqCst)).collect();
        let buf = vec![0; N * PART];
        let now = block_on(file.read_exact_at(buf, 0)).unwrap();
        for (t, now) in now.chunks(PART).enumerate() {
            let (from, to) = (from[t], begun[t].load(Ordering::SeqCst));
            // Mostly it is all the same.
            let first = words(now).next().unwrap();
            assert!(
                (from..=to).contains(&first) && now == part(first)
                    || words(now).all(|w| (from..=to).contains(&w)),
                "round {round}, part {t}: not from {from} to {to}"
            );
        }
        // Ends when all tasks are gone.
        let frames: Vec<_> = frames.iter().collect();
        assert_eq!(frames.len(), N);
        thread::sleep(Duration::from_millis(5));
        for mem in frames {
            assert!(mem == [GONE; PART], "round {round}: a late read");
        }
        block_on(backend.delete(path)).unwrap();
    }
}

/// Once the tasks of a runtime are gone, none of their operations is running any
/// more, however the runtime ends. Each task of the engine keeps the lock on
/// its files, and the next one may write them when the lock is free.
pub(crate) fn nothing_runs_after_the_runtime(
    backend: Arc<dyn IoBackend>,
    dir: &Path,
) {
    /// They wait for each other in the kernel, so that they take a while.
    const N: usize = 16;
    const LEN: usize = 1024 * PAGE;
    let file = block_on(create(&*backend, &dir.join("f")));
    block_on(file.set_len((N * LEN) as u64)).unwrap();
    // Reading everything would take longer than a late write.
    let last_pages = || -> Vec<_> {
        let last = |i| block_on(read(&*file, (i + 1) * LEN / PAGE - 1));
        (0..N).map(|i| last(i).unwrap()).collect()
    };
    for round in 0..8 {
        let rt = runtime([0, 2][round % 2]);
        let data = page(round as u32 + 1).repeat(LEN / PAGE);
        let begun = Arc::new(AtomicU32::new(0));
        let (lock, unlocked) = mpsc::channel::<()>();
        for i in 0..N {
            let mut write = file.write_all_at(data.clone(), (i * LEN) as u64);
            let (begun, lock) = (begun.clone(), lock.clone());
            rt.spawn(async move {
                let _lock = lock;
                poll_times(&mut write, 1).await;
                begun.fetch_add(1, Ordering::SeqCst);
                write.await.unwrap();
            });
        }
        drop(lock);
        rt.block_on(async {
            while begun.load(Ordering::SeqCst) < N as u32 {
                tokio::task::yield_now().await;
            }
        });
        if round % 4 < 2 {
            drop(rt);
        } else {
            rt.shutdown_background();
        }
        unlocked.recv().unwrap_err();
        let before = last_pages();
        thread::sleep(Duration::from_millis(50));
        assert!(before == last_pages(), "round {round}: a late write");
    }
}

/// All operations work without a runtime. On one that has ended, a read or
/// write is done, or it fails with [`OsErrorKind::RuntimeEnded`] and has done
/// nothing.
pub(crate) fn no_runtime(backend: Arc<dyn IoBackend>, dir: &Path) {
    let path = dir.join("f");
    let file = block_on(file_of(&*backend, &path, 4, 1));
    block_on(async {
        file.set_len(at(3)).await.unwrap();
        assert_eq!(file.size().await.unwrap(), at(3));
        let mut frame = page(2);
        write_raw(&*file, &mut frame, at(1)).await.unwrap();
        read_raw(&*file, &mut frame, at(0)).await.unwrap();
        assert_eq!(frame, page(1));
        assert_eq!(read(&*file, 1).await.unwrap(), page(2));
        file.fsync().await.unwrap();
        file.try_lock().await.unwrap();
        file.unlock().await.unwrap();
        backend.sync_dir(dir.into()).await.unwrap();
    });
    for workers in [0, 2] {
        let rt = runtime(workers);
        let ended = rt.handle().clone();
        drop(rt);
        let (owned, raw) = {
            let _on = ended.enter();
            block_on(async {
                let owned = file.write_all_at(page(3), at(0)).await;
                let raw = write_raw(&*file, &mut page(3), at(1)).await;
                (owned.map(|_| ()), raw)
            })
        };
        for (n, r) in [owned, raw].into_iter().enumerate() {
            let now = block_on(read(&*file, n)).unwrap();
            match r {
                Ok(()) => assert_eq!(now, page(3)),
                Err(e) => {
                    assert_eq!(e.kind, OsErrorKind::RuntimeEnded, "{e}");
                    assert_eq!(now, page(n as u32 + 1));
                }
            }
        }
    }
    block_on(backend.delete(path)).unwrap();
}
