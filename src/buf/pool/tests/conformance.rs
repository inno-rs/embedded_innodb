//! Conformance suite for the `BufferPool` trait (design 7.1, 7.2).
//!
//! Every test is a generic function over a [`PoolFactory`];
//! [`conformance_suite!`] instantiates the whole suite for one factory, so
//! `VmPool` (P7) reuses it unchanged. Tests run on real files in a temp
//! dir, through a [`FaultyBackend`] that counts raw reads and can delay
//! them, and with a [`MockWal`] whose durable LSN is only what the pool
//! asked for, so the WAL assertion of the flusher is meaningful.

use std::{
    collections::HashMap,
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use tokio::sync::Notify;

use crate::{
    buf::{
        buf0checksum::{BUF_NO_CHECKSUM_MAGIC, buf_flush_init_for_writing},
        pool::{
            BufPoolConfig, BufferPool, FreeFrames, GetMode, LatchMode,
            PageGuard, PoolDeps, ReadAhead, ResizeError, ScanMode, ScanPages,
            ShutdownFlush,
            core::ReadHook,
            guard::PageWriteGuard,
            runtime::{BoxFuture, Sleeper, Spawner, TokioRuntime},
            scan::ScanPlant,
            wal::{LsnSource, WalFlush},
        },
    },
    fil::{
        fil0fil::Fil,
        fil0types::{
            FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_FILE_FLUSH_LSN,
            FIL_PAGE_LSN, FIL_PAGE_NEXT, FIL_PAGE_OFFSET, FIL_PAGE_PREV,
            FIL_PAGE_TYPE, FilPageType, FilType,
        },
    },
    innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE},
    mtr::mtr0stop::Stop,
    os::{
        os0file::{CreateMode, OsError, OsFile, OsResult},
        os0io::{
            IoBackend, IoFile, IoFuture, RawBuf, RawIoFuture, StdIoBackend,
            with_own_thread,
        },
    },
    page::page0page::page_set_level,
    tests::{
        test0event::{NoFrameFound, PageDropped, Recorder},
        test0rules::{Plant, plant},
    },
};

/// Data space used by the tests.
pub(crate) const SPACE: u32 = 1;
/// Pages in the data space.
pub(crate) const SPACE_PAGES: u32 = 256;
/// Offset of the test payload (after the FIL header).
pub(crate) const PAYLOAD: usize = 38;
/// Offset of the per-page modification counter used by stress tests.
pub(crate) const COUNTER: usize = 200;

pub(crate) fn pid(n: u32) -> PageId {
    PageId { space_id: SPACE, page_no: n }
}

// ---------------------------------------------------------------------
// Fault-injecting I/O backend
// ---------------------------------------------------------------------

/// Holds back one write.
#[derive(Debug, Default)]
pub(crate) struct WriteGate {
    pub(crate) reached: Notify,
    pub(crate) open: Notify,
}

/// Wraps [`StdIoBackend`]: counts raw reads per (file, offset) and can
/// delay them, and can hold back a write.
#[derive(Debug, Default)]
pub(crate) struct FaultyBackend {
    inner: StdIoBackend,
    pub(crate) raw_reads: AtomicUsize,
    pub(crate) read_delay_us: AtomicU64,
    /// Holds back the next raw read until it is notified.
    pub(crate) read_gate: parking_lot::Mutex<Option<Arc<Notify>>>,
    /// The cache of the system has everything.
    pub(crate) all_cached: AtomicBool,
    /// Raw reads from there. They aren't in `raw_reads`.
    pub(crate) cached_reads: AtomicUsize,
    /// Reads on a thread that may wait. They aren't in `raw_reads` either.
    pub(crate) reads_here: AtomicUsize,
    /// So many of the next raw reads fail.
    pub(crate) fail_reads: AtomicUsize,
    /// For the next write.
    pub(crate) write_gate: parking_lot::Mutex<Option<Arc<WriteGate>>>,
    /// Every write fails: the disk is full.
    pub(crate) fail_writes: AtomicBool,
    /// The next write of a table panics.
    pub(crate) panic_in_write: AtomicBool,
    /// A write that meets one of these offsets of a table ends in the middle of
    /// that page: the disk is full.
    pub(crate) tear_writes_at: parking_lot::Mutex<Vec<u64>>,
    /// The error is a broken disk instead.
    pub(crate) torn_by_error: AtomicBool,
    /// Where the writes of tables begin, and their lengths.
    pub(crate) table_writes: parking_lot::Mutex<Vec<(u64, usize)>>,
    /// fsyncs of tables.
    pub(crate) table_fsyncs: AtomicUsize,
    /// Holds back each write of a table that meets this offset.
    pub(crate) gate_writes_at:
        parking_lot::Mutex<HashMap<u64, Arc<WriteGate>>>,
    per_offset: parking_lot::Mutex<HashMap<(PathBuf, u64), usize>>,
}

impl FaultyBackend {
    pub(crate) fn reads_of(&self, path: &Path, page_no: u32) -> usize {
        let off = u64::from(page_no) * UNIV_PAGE_SIZE as u64;
        *self.per_offset.lock().get(&(path.to_path_buf(), off)).unwrap_or(&0)
    }

    /// Whether this read is one of [`Self::fail_reads`].
    fn read_fails(&self) -> bool {
        self.fail_reads
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                n.checked_sub(1)
            })
            .is_ok()
    }
}

#[derive(Debug)]
struct FaultyFile {
    inner: Arc<dyn IoFile>,
    backend: Arc<FaultyBackend>,
}

impl IoFile for FaultyFile {
    fn path(&self) -> &Path {
        self.inner.path()
    }

    fn read_exact_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        self.inner.read_exact_at(buf, offset)
    }

    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        if self.backend.fail_writes.load(Ordering::SeqCst) {
            let e = std::io::Error::from(std::io::ErrorKind::StorageFull);
            let e = OsError::new("write", self.inner.path(), e);
            return Box::pin(async { Err(e) });
        }
        let is_table =
            self.inner.path().extension().is_some_and(|e| e == "ibd");
        if is_table
            && self.backend.panic_in_write.swap(false, Ordering::SeqCst)
        {
            panic!("planned");
        }
        let len = buf.len();
        if is_table {
            self.backend.table_writes.lock().push((offset, len));
        }
        let covers =
            |at: &u64| (offset..offset + len as u64).contains(at) && is_table;
        let torn_at = self.backend.tear_writes_at.lock();
        let torn_at = torn_at.iter().copied().filter(covers).min();
        let write = if let Some(at) = torn_at {
            let e = match self.backend.torn_by_error.load(Ordering::SeqCst) {
                true => std::io::Error::other("a bad sector"),
                false => std::io::ErrorKind::StorageFull.into(),
            };
            let e = OsError::new("write", self.inner.path(), e);
            // Up to the middle of that page.
            let page =
                (buf.len() - (at - offset) as usize).min(UNIV_PAGE_SIZE);
            let half = buf[..(at - offset) as usize + page / 2].to_vec();
            let write = self.inner.write_all_at(half, offset);
            Box::pin(async { write.await.and(Err(e)) })
        } else {
            self.inner.write_all_at(buf, offset)
        };
        let gate = self.backend.write_gate.lock().take().or_else(|| {
            let gates = self.backend.gate_writes_at.lock();
            gates.iter().find(|(at, _)| covers(at)).map(|(_, g)| g.clone())
        });
        let Some(gate) = gate else { return write };
        // A task, so that the write goes on if its future is dropped. No real
        // backend does that; the pool must not rely on it.
        let write = tokio::spawn(async move {
            gate.reached.notify_one();
            gate.open.notified().await;
            write.await
        });
        Box::pin(async move { write.await.unwrap() })
    }

    unsafe fn read_exact_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        self.backend.raw_reads.fetch_add(1, Ordering::SeqCst);
        *self
            .backend
            .per_offset
            .lock()
            .entry((self.inner.path().to_path_buf(), offset))
            .or_default() += 1;
        let delay = self.backend.read_delay_us.load(Ordering::SeqCst);
        let gate = self.backend.read_gate.lock().take();
        let inner = self.inner.clone();
        let fails = self.backend.read_fails();
        RawIoFuture::from_polled(Box::pin(async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            if delay > 0 {
                tokio::time::sleep(Duration::from_micros(delay)).await;
            }
            if fails {
                let e = std::io::Error::other("a bad sector");
                return Err(OsError::new("read", inner.path(), e));
            }
            let v = inner.read_exact_at(vec![0u8; buf.len()], offset).await?;
            // SAFETY: the raw-read contract: `buf` is valid for writes and
            // unaliased until this future completes or is dropped; the copy
            // happens inside a poll, never after a drop.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    v.as_ptr(),
                    buf.as_ptr(),
                    v.len(),
                )
            };
            Ok(())
        }))
    }

    unsafe fn read_cached_raw(&self, buf: RawBuf, offset: u64) -> bool {
        if !self.backend.all_cached.load(Ordering::SeqCst) {
            return false;
        }
        self.backend.cached_reads.fetch_add(1, Ordering::SeqCst);
        // SAFETY: the contract: `buf` is valid for writes and unaliased.
        let buf =
            unsafe { std::slice::from_raw_parts_mut(buf.as_ptr(), buf.len()) };
        let f = std::fs::File::open(self.inner.path()).unwrap();
        std::os::unix::fs::FileExt::read_exact_at(&f, buf, offset).unwrap();
        true
    }

    unsafe fn read_here_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> Option<OsResult<()>> {
        self.backend.reads_here.fetch_add(1, Ordering::SeqCst);
        if self.backend.read_fails() {
            let e = std::io::Error::other("a bad sector");
            return Some(Err(OsError::new("read", self.inner.path(), e)));
        }
        // SAFETY: the same contract.
        unsafe { self.inner.read_here_raw(buf, offset) }
    }

    unsafe fn write_all_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        // SAFETY: the raw-write contract: `buf` is valid for reads.
        let copy =
            unsafe { std::slice::from_raw_parts(buf.as_ptr(), buf.len()) }
                .to_vec();
        let write = self.write_all_at(copy, offset);
        RawIoFuture::from_polled(Box::pin(
            async move { write.await.map(|_| ()) },
        ))
    }

    fn size(&self) -> IoFuture<'static, u64> {
        self.inner.size()
    }

    fn set_len(&self, size: u64) -> IoFuture<'static, ()> {
        self.inner.set_len(size)
    }

    fn fsync(&self) -> IoFuture<'static, ()> {
        if self.inner.path().extension().is_some_and(|e| e == "ibd") {
            self.backend.table_fsyncs.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.fsync()
    }
}

/// `IoBackend` over a shared [`FaultyBackend`].
#[derive(Debug)]
struct FaultyHandle(Arc<FaultyBackend>);

impl IoBackend for FaultyHandle {
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        let fut = self.0.inner.open(path, mode);
        let backend = self.0.clone();
        Box::pin(async move {
            let inner = fut.await?;
            Ok(Arc::new(FaultyFile { inner, backend }) as Arc<dyn IoFile>)
        })
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.0.inner.delete(path)
    }

    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.0.inner.sync_dir(path)
    }
}

// ---------------------------------------------------------------------
// WAL mock
// ---------------------------------------------------------------------

/// Durable LSN = the largest LSN the pool asked to flush.
#[derive(Debug, Default)]
pub(crate) struct MockWal {
    pub(crate) lsn: Arc<LsnSource>,
    pub(crate) flushed: AtomicU64,
    pub(crate) calls: AtomicUsize,
}

impl WalFlush for MockWal {
    fn flush_up_to(&self, lsn: Lsn) -> BoxFuture<'_, Result<(), DbErr>> {
        assert!(lsn <= self.lsn.current(), "flush beyond the log end");
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.flushed.fetch_max(lsn, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn flushed_lsn(&self) -> Lsn {
        self.flushed.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------
// Environment
// ---------------------------------------------------------------------

/// Data files + backend + WAL shared by the pools of one test.
pub(crate) struct Env {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) fil: Arc<Fil>,
    pub(crate) io: Arc<FaultyBackend>,
    pub(crate) wal: Arc<MockWal>,
}

/// Expected initial image of data page `n` (valid checksums).
pub(crate) fn initial_page(n: u32) -> Box<[u8; UNIV_PAGE_SIZE]> {
    let mut p = Box::new([0u8; UNIV_PAGE_SIZE]);
    p[FIL_PAGE_OFFSET..FIL_PAGE_OFFSET + 4].copy_from_slice(&n.to_be_bytes());
    p[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID + 4]
        .copy_from_slice(&SPACE.to_be_bytes());
    p[PAYLOAD..PAYLOAD + 4].copy_from_slice(&(n ^ 0xA5A5_0000).to_be_bytes());
    buf_flush_init_for_writing(&mut p, 1000 + u64::from(n), true);
    p
}

impl Env {
    pub(crate) fn new() -> Self {
        Self::with_pages(SPACE_PAGES)
    }

    /// An environment whose data space has `space_pages` pages.
    pub(crate) fn with_pages(space_pages: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let io = Arc::new(FaultyBackend::default());
        let fil = Arc::new(Fil::with_backend(
            100,
            Arc::new(crate::srv::srv0srv::Config::default()),
            Arc::new(FaultyHandle(io.clone())),
        ));
        // Space 0: room for the doublewrite area (pages 64..191).
        let sys = dir.path().join("ibdata1");
        let f =
            OsFile::create(sys.to_str().unwrap(), CreateMode::OsFileCreate)
                .unwrap();
        f.set_size(256 * UNIV_PAGE_SIZE as u64).unwrap();
        assert!(fil.space_create("sys", 0, 0, FilType::FilTablespace));
        assert!(fil.node_create(sys.to_str().unwrap(), 256, 0, false));
        // Space 1: SPACE_PAGES valid pages.
        let data = dir.path().join("t1.ibd");
        let f =
            OsFile::create(data.to_str().unwrap(), CreateMode::OsFileCreate)
                .unwrap();
        for n in 0..space_pages {
            f.write_all_at(
                initial_page(n).as_slice(),
                u64::from(n) * UNIV_PAGE_SIZE as u64,
            )
            .unwrap();
        }
        assert!(fil.space_create("t1", SPACE, 0, FilType::FilTablespace));
        assert!(fil.node_create(
            data.to_str().unwrap(),
            space_pages as usize,
            SPACE,
            false
        ));
        Self { dir, fil, io, wal: Arc::new(MockWal::default()) }
    }

    pub(crate) fn data_path(&self) -> PathBuf {
        self.dir.path().join("t1.ibd")
    }

    pub(crate) fn deps(&self) -> PoolDeps {
        PoolDeps {
            fil: self.fil.clone(),
            wal: self.wal.clone(),
            doublewrite: None,
            runtime: TokioRuntime::current(),
            background_flusher: false,
        }
    }

    /// Read page `n` of `space` straight from the file.
    pub(crate) async fn disk_page(&self, space: u32, n: u32) -> Vec<u8> {
        self.fil.read(space, n, 0, UNIV_PAGE_SIZE).await.unwrap()
    }

    /// Overwrite page `n` of the data space on disk.
    pub(crate) async fn put_disk_page(&self, n: u32, bytes: &[u8]) {
        self.fil.write(SPACE, n, 0, bytes).await.unwrap();
    }

    /// Allocate an mtr-like LSN range.
    pub(crate) fn lsn(&self) -> (Lsn, Lsn) {
        self.wal.lsn.alloc(100)
    }
}

/// Builds pools for the suite.
pub(crate) trait PoolFactory: 'static {
    type P: BufferPool;
    /// Whether the pool can be resized.
    const RESIZES: bool = false;
    fn make(env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> Self::P;
    /// Wait for detached I/O, then assert quiescence (design 7.1).
    fn quiescent(p: &Self::P) -> impl Future<Output = ()> + Send;
}

pub(crate) fn cfg(frames: usize) -> BufPoolConfig {
    BufPoolConfig {
        alloc_wait: Duration::from_secs(10),
        ..BufPoolConfig::with_frames(frames)
    }
}

fn payload(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[PAYLOAD..PAYLOAD + 4].try_into().unwrap())
}

pub(crate) fn counter(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[COUNTER..COUNTER + 8].try_into().unwrap())
}

fn be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(b[off..off + 4].try_into().unwrap())
}

pub(crate) async fn get<P: BufferPool>(
    p: &P,
    n: u32,
    l: LatchMode,
) -> Result<PageGuard<'_>, DbErr> {
    Ok(p.get(pid(n), l, GetMode::Always).await?.expect("Always yields"))
}

/// Modify page `n` under X: bump the counter, note the modification.
pub(crate) async fn bump<P: BufferPool>(
    env: &Env,
    p: &P,
    n: u32,
) -> Result<(), DbErr> {
    let mut g = get(p, n, LatchMode::Exclusive).await?.into_write();
    let c = counter(g.as_ref()) + 1;
    g.as_mut()[COUNTER..COUNTER + 8].copy_from_slice(&c.to_be_bytes());
    let (s, e) = env.lsn();
    p.note_modification(&mut g, s, e);
    Ok(())
}

// ---------------------------------------------------------------------
// Access
// ---------------------------------------------------------------------

pub(crate) async fn hit_and_miss<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    let g = get(&p, 3, LatchMode::Shared).await.unwrap();
    assert_eq!(g.as_ref(), initial_page(3).as_slice());
    assert_eq!(payload(g.as_ref()), 3 ^ 0xA5A5_0000);
    drop(g);
    let reads = env.io.raw_reads.load(Ordering::SeqCst);
    let g = get(&p, 3, LatchMode::Shared).await.unwrap();
    assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), reads, "hit read");
    drop(g);
    let st = p.stats();
    assert_eq!(st.reads, 1);
    assert_eq!(st.read_requests, 2);
    assert_eq!(st.pages_data, 1);
    // X on a resident page.
    let g = get(&p, 3, LatchMode::Exclusive).await.unwrap();
    assert_eq!(g.mode(), LatchMode::Exclusive);
    drop(g);
    F::quiescent(&p).await;
}

/// A page that somebody waits for comes from the cache of the system, if it is
/// there, and is checked like any other. One that is read ahead goes the
/// ordinary way.
pub(crate) async fn reads_of_cached_pages<F: PoolFactory>() {
    let env = Env::new();
    let mut bad = initial_page(30);
    bad[UNIV_PAGE_SIZE - 1] ^= 1;
    env.put_disk_page(30, bad.as_slice()).await;
    env.io.all_cached.store(true, Ordering::SeqCst);
    let p = F::make(&env, cfg(16), env.deps());
    let reads = || {
        let io = &env.io;
        [&io.cached_reads, &io.raw_reads].map(|n| n.load(Ordering::SeqCst))
    };
    // It needs neither a task nor a wakeup.
    let read = std::pin::pin!(get(&p, 3, LatchMode::Shared));
    let mut cx = Context::from_waker(Waker::noop());
    let Poll::Ready(g) = read.poll(&mut cx) else { panic!("it waits") };
    assert_eq!(g.unwrap().as_ref(), initial_page(3).as_slice());
    assert_eq!(reads(), [1, 0]);
    let r = get(&p, 30, LatchMode::Shared).await;
    assert_eq!(r.err(), Some(DbErr::Corruption));
    assert!(!p.peek(pid(30)));
    assert_eq!(reads(), [2, 0]);
    p.prefetch(&[pid(4)]);
    while !p.peek(pid(4)) {
        tokio::task::yield_now().await;
    }
    let g = get(&p, 4, LatchMode::Shared).await.unwrap();
    assert_eq!(g.as_ref(), initial_page(4).as_slice());
    drop(g);
    assert_eq!(reads(), [2, 1]);
    F::quiescent(&p).await;
}

/// If somebody waits for a page, its read begins at once, before a task has
/// run. Whoever has asked for it can give up at each moment, also when it has been
/// read (`late`). The page comes into the pool all the same, or its frame is free
/// again after an error.
pub(crate) async fn dropped_misses<F: PoolFactory>() {
    for (fails, late) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        for n_polls in 1.. {
            let env = Env::new();
            // Opens the file.
            env.fil.read(SPACE, 0, 0, UNIV_PAGE_SIZE).await.unwrap();
            let p = F::make(&env, cfg(8), env.deps());
            let gate = Arc::new(Notify::new());
            *env.io.read_gate.lock() = Some(gate.clone());
            env.io.fail_reads.store(fails.into(), Ordering::SeqCst);
            let mut read = Box::pin(get(&p, 5, LatchMode::Exclusive));
            let mut left = n_polls;
            let has_ended = std::future::poll_fn(|cx| {
                let r = read.as_mut().poll(cx).map(|r| r.is_err());
                assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), 1);
                left -= 1;
                match r {
                    Poll::Ready(is_err) => {
                        assert_eq!(is_err, fails);
                        Poll::Ready(true)
                    }
                    Poll::Pending if left == 0 => Poll::Ready(false),
                    Poll::Pending => {
                        gate.notify_one();
                        Poll::Pending
                    }
                }
            });
            let has_ended = has_ended.await;
            if late {
                gate.notify_one();
                p.wait_io_idle().await;
            }
            drop(read);
            gate.notify_one();
            F::quiescent(&p).await;
            assert_eq!(p.peek(pid(5)), !fails);
            assert_eq!(p.stats().pages_free, 7 + usize::from(fails));
            let g = get(&p, 5, LatchMode::Shared).await.unwrap();
            assert_eq!(g.as_ref(), initial_page(5).as_slice());
            assert_eq!(
                env.io.raw_reads.load(Ordering::SeqCst),
                1 + usize::from(fails)
            );
            if has_ended {
                assert!(n_polls > 1);
                break;
            }
        }
    }
}

/// A runtime with one thread for the disk, which `release` lets go on.
fn busy_runtime() -> (tokio::runtime::Runtime, std::sync::mpsc::Sender<()>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let (begins, has_begun) = std::sync::mpsc::channel();
    rt.spawn_blocking(move || {
        begins.send(()).unwrap();
        let _ = wait.recv();
    });
    has_begun.recv().unwrap();
    (rt, release)
}

/// The runtime of somebody who waits for a page ends. The read belongs to that
/// of the pool, so it goes on.
pub(crate) async fn the_runtime_of_a_reader_ends<F: PoolFactory>() {
    let env = Env::new();
    // Opens the file.
    env.fil.read(SPACE, 0, 0, UNIV_PAGE_SIZE).await.unwrap();
    let p = F::make(&env, cfg(8), env.deps());
    env.io.read_delay_us.store(20_000, Ordering::SeqCst);
    let rt = tokio::runtime::Runtime::new().unwrap();
    {
        let _entered = rt.enter();
        let read = std::pin::pin!(get(&p, 5, LatchMode::Shared));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(read.poll(&mut cx).is_pending());
    }
    rt.shutdown_background();
    F::quiescent(&p).await;
    assert!(p.peek(pid(5)));
    assert_eq!(p.stats().read_errors, 0);
}

/// The runtime of the pool ends while a read waits for a thread. Everybody who
/// waits for the page gets an error, and its frame is free again.
pub(crate) async fn a_read_in_the_queue_ends<F: PoolFactory>() {
    let env = Env::new();
    // Opens the file.
    env.fil.read(SPACE, 0, 0, UNIV_PAGE_SIZE).await.unwrap();
    let (rt, release) = busy_runtime();
    let mut deps = env.deps();
    deps.runtime = TokioRuntime::new(rt.handle().clone());
    let p = F::make(&env, cfg(8), deps);
    let read = || get(&p, 5, LatchMode::Shared);
    let limit = Duration::from_secs(60);
    let reads = tokio::time::timeout(limit, async {
        tokio::join!(read(), read(), async {
            assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), 1);
            rt.shutdown_background();
            drop(release);
        })
    });
    let (first, second, ()) = reads.await.expect("the page stays latched");
    assert_eq!(first.err(), Some(DbErr::IoError));
    assert_eq!(second.err(), Some(DbErr::IoError));
    F::quiescent(&p).await;
    assert!(!p.peek(pid(5)));
    assert_eq!(p.stats().pages_free, 8);
}

/// A thread that may wait for the disk reads the page itself, and gets the
/// errors. The read-ahead and the tasks go the ordinary way.
pub(crate) async fn reads_on_an_own_thread<F: PoolFactory>() {
    let env = Env::new();
    let mut bad = initial_page(30);
    bad[UNIV_PAGE_SIZE - 1] ^= 1;
    env.put_disk_page(30, bad.as_slice()).await;
    let p = F::make(&env, cfg(16), env.deps());
    let reads = || {
        let io = &env.io;
        [&io.reads_here, &io.cached_reads, &io.raw_reads]
            .map(|n| n.load(Ordering::SeqCst))
    };
    let mut cx = Context::from_waker(Waker::noop());
    let mut here = |n| {
        let read = std::pin::pin!(get(&p, n, LatchMode::Shared));
        match with_own_thread(true, || read.poll(&mut cx)) {
            Poll::Ready(r) => {
                r.map(|g| assert_eq!(g.as_ref(), initial_page(n).as_slice()))
            }
            Poll::Pending => panic!("it waits"),
        }
    };
    assert_eq!(here(3), Ok(()));
    assert_eq!(reads(), [1, 0, 0]);
    assert_eq!(here(30), Err(DbErr::Corruption));
    assert!(!p.peek(pid(30)));
    assert_eq!(reads(), [2, 0, 0]);
    env.io.fail_reads.store(1, Ordering::SeqCst);
    assert_eq!(here(6), Err(DbErr::IoError));
    assert_eq!(here(6), Ok(()));
    assert_eq!(reads(), [4, 0, 0]);
    // Without the mark, and for the read-ahead, another thread reads.
    drop(get(&p, 4, LatchMode::Shared).await.unwrap());
    with_own_thread(true, || p.prefetch(&[pid(5)]));
    while !p.peek(pid(5)) {
        tokio::task::yield_now().await;
    }
    // This waits until it has been read.
    drop(get(&p, 5, LatchMode::Shared).await.unwrap());
    assert_eq!(reads(), [4, 0, 2]);
    F::quiescent(&p).await;
}

pub(crate) async fn if_in_pool_try_get_peek<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    assert!(!p.peek(pid(5)));
    assert!(
        p.get(pid(5), LatchMode::Shared, GetMode::IfInPool)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), 0, "IfInPool read");
    let r = p.try_get(pid(5), LatchMode::Shared);
    assert_eq!(r.err(), Some(Stop::Page(pid(5))));
    drop(get(&p, 5, LatchMode::Shared).await.unwrap());
    assert!(p.peek(pid(5)));
    let s = p
        .get(pid(5), LatchMode::Shared, GetMode::IfInPool)
        .await
        .unwrap()
        .expect("resident");
    // try_get on an S-held page: S ok, X refused.
    let s2 = p.try_get(pid(5), LatchMode::Shared).expect("try S under S");
    let busy = |latch| Some(Stop::PageLatch(pid(5), latch));
    let try_get = |latch| p.try_get(pid(5), latch).err();
    assert_eq!(try_get(LatchMode::Exclusive), busy(LatchMode::Exclusive));
    drop((s, s2));
    // try_get on an X-held page: both refused.
    let x = p.try_get(pid(5), LatchMode::Exclusive).expect("try X");
    assert_eq!(try_get(LatchMode::Shared), busy(LatchMode::Shared));
    assert_eq!(try_get(LatchMode::Exclusive), busy(LatchMode::Exclusive));
    drop(x);
    F::quiescent(&p).await;
}

/// `try_read` leaves no trace, and `used` does what `get` does.
pub(crate) async fn try_read_counts_with_used<F: PoolFactory>() {
    let env = linked_pages(256).await;
    let way = BufPoolConfig { read_ahead: ReadAhead::Linear, ..cfg(1024) };
    let p = F::make(&env, way, env.deps());
    assert_eq!(p.try_read(pid(5), false).err(), Some(Stop::Page(pid(5))));
    // Nobody has used these yet.
    p.prefetch(&(0..64).map(pid).collect::<Vec<_>>());
    p.wait_io_idle().await;
    let x = p.try_get(pid(5), LatchMode::Exclusive).unwrap();
    let busy = Stop::PageLatch(pid(5), LatchMode::Shared);
    assert_eq!(p.try_read(pid(5), false).err(), Some(busy));
    drop(x);

    let before = p.stats();
    for n in 0..64 {
        drop(p.try_read(pid(n), false).unwrap());
    }
    p.wait_io_idle().await;
    assert_eq!(p.stats(), before);
    for n in 0..64 {
        p.used(&p.try_read(pid(n), false).unwrap(), false);
    }
    p.wait_io_idle().await;
    let after = p.stats();
    assert_eq!(after.read_requests, before.read_requests + 64);
    assert_eq!(after.read_ahead_pages, before.read_ahead_pages + 32);
    assert!((64..96).all(|n| p.peek(pid(n))));
    F::quiescent(&p).await;
}

pub(crate) async fn create_absent_and_resident<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    let check = |b: &[u8]| {
        assert_eq!(be32(b, FIL_PAGE_PREV), 0xFFFF_FFFF);
        assert_eq!(be32(b, FIL_PAGE_NEXT), 0xFFFF_FFFF);
        assert_eq!(
            u16::from_be_bytes([b[FIL_PAGE_TYPE], b[FIL_PAGE_TYPE + 1]]),
            0
        );
        assert!(
            b[FIL_PAGE_FILE_FLUSH_LSN..FIL_PAGE_FILE_FLUSH_LSN + 8]
                .iter()
                .all(|&x| x == 0)
        );
        assert_eq!(payload(b), 0, "frame zeroed");
    };
    let g = p.create(pid(7)).await.unwrap();
    check(g.as_ref());
    assert!(!g.is_dirty());
    drop(g);
    assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), 0, "create read");
    // Resident: read it, then create re-initializes it.
    drop(get(&p, 8, LatchMode::Shared).await.unwrap());
    let g = p.create(pid(8)).await.unwrap();
    check(g.as_ref());
    drop(g);
    assert_eq!(p.stats().pages_created, 1);
    F::quiescent(&p).await;
}

/// With `read_damaged`, a damaged page can only be read, until it is created
/// anew.
pub(crate) async fn a_damaged_page_is_created_anew<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig { read_damaged: true, ..cfg(16) };
    let p = F::make(&env, c, env.deps());
    let mut img = initial_page(20);
    let blob = FilPageType::Blob as u16;
    img[FIL_PAGE_TYPE..][..2].copy_from_slice(&blob.to_be_bytes());
    env.put_disk_page(20, img.as_slice()).await;
    drop(get(&p, 20, LatchMode::Shared).await.unwrap());
    let r = p.get(pid(20), LatchMode::Exclusive, GetMode::Always).await;
    assert_eq!(r.err(), Some(DbErr::Corruption));
    let r = p.try_get(pid(20), LatchMode::Exclusive);
    assert_eq!(r.err(), Some(Stop::Failed(DbErr::Corruption)));
    drop(p.create(pid(20)).await.unwrap());
    drop(get(&p, 20, LatchMode::Exclusive).await.unwrap());
    drop(p.try_get(pid(20), LatchMode::Exclusive).unwrap());
    F::quiescent(&p).await;
}

pub(crate) async fn owned_guard_moves_to_another_task<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    let g = p
        .get_owned(pid(9), LatchMode::Shared, GetMode::Always)
        .await
        .unwrap()
        .unwrap();
    let v = tokio::spawn(async move {
        tokio::task::yield_now().await;
        payload(g.as_ref())
    })
    .await
    .unwrap();
    assert_eq!(v, 9 ^ 0xA5A5_0000);
    F::quiescent(&p).await;
}

// ---------------------------------------------------------------------
// Single load, errors
// ---------------------------------------------------------------------

pub(crate) async fn concurrent_misses_read_once<F: PoolFactory>() {
    let env = Env::new();
    env.io.read_delay_us.store(20_000, Ordering::SeqCst);
    let p = Arc::new(F::make(&env, cfg(16), env.deps()));
    let mut hs = Vec::new();
    for i in 0..32 {
        let p = p.clone();
        hs.push(tokio::spawn(async move {
            let l = if i % 4 == 0 {
                LatchMode::Exclusive
            } else {
                LatchMode::Shared
            };
            let g = p.get(pid(11), l, GetMode::Always).await.unwrap().unwrap();
            payload(g.as_ref())
        }));
    }
    for h in hs {
        assert_eq!(h.await.unwrap(), 11 ^ 0xA5A5_0000);
    }
    assert_eq!(env.io.reads_of(&env.data_path(), 11), 1, "double load");
    assert_eq!(p.stats().reads, 1);
    F::quiescent(&p).await;
}

pub(crate) async fn read_errors_never_panic<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    // Every PageCorruption variant.
    let mut lsn_torn = initial_page(20);
    lsn_torn[UNIV_PAGE_SIZE - 1] ^= 1;
    let mut old_bad = initial_page(21);
    old_bad[UNIV_PAGE_SIZE - 8] ^= 1;
    let mut new_bad = initial_page(22);
    // A body change breaks only the new-formula checksum (the old formula
    // covers the FIL header); recomputing the old one keeps it that way.
    new_bad[PAYLOAD] ^= 1;
    {
        let fixed_old =
            crate::buf::buf0checksum::buf_calc_page_old_checksum(&new_bad);
        new_bad[UNIV_PAGE_SIZE - 8..UNIV_PAGE_SIZE - 4]
            .copy_from_slice(&fixed_old.to_be_bytes());
    }
    for (n, img) in [(20, &lsn_torn), (21, &old_bad), (22, &new_bad)] {
        env.put_disk_page(n, img.as_slice()).await;
    }
    for n in [20, 21, 22] {
        for l in [LatchMode::Shared, LatchMode::Exclusive] {
            let r = p.get(pid(n), l, GetMode::Always).await;
            assert_eq!(r.err(), Some(DbErr::Corruption), "page {n}");
            assert!(!p.peek(pid(n)), "corrupt page must not stay resident");
        }
    }
    // Beyond the end of the space, and a missing space.
    assert!(
        p.get(pid(SPACE_PAGES + 5), LatchMode::Shared, GetMode::Always)
            .await
            .is_err()
    );
    let missing = PageId { space_id: 99, page_no: 0 };
    assert_eq!(
        p.get(missing, LatchMode::Shared, GetMode::Always).await.err(),
        Some(DbErr::TablespaceDeleted)
    );
    assert!(p.stats().read_errors >= 8);
    // The pool is still usable, and a repaired page reads fine.
    env.put_disk_page(20, initial_page(20).as_slice()).await;
    let g = get(&p, 20, LatchMode::Shared).await.unwrap();
    assert_eq!(payload(g.as_ref()), 20 ^ 0xA5A5_0000);
    drop(g);
    // Pages written without checksums (magic) are accepted.
    let mut magic = initial_page(23);
    buf_flush_init_for_writing(&mut magic, 5000, false);
    assert_eq!(be32(magic.as_slice(), 0), BUF_NO_CHECKSUM_MAGIC);
    env.put_disk_page(23, magic.as_slice()).await;
    drop(get(&p, 23, LatchMode::Shared).await.unwrap());
    F::quiescent(&p).await;
}

pub(crate) async fn concurrent_waiters_on_failed_read<F: PoolFactory>() {
    let env = Env::new();
    let mut bad = initial_page(30);
    bad[UNIV_PAGE_SIZE - 1] ^= 1;
    env.put_disk_page(30, bad.as_slice()).await;
    env.io.read_delay_us.store(10_000, Ordering::SeqCst);
    let p = Arc::new(F::make(&env, cfg(16), env.deps()));
    let hs: Vec<_> = (0..8)
        .map(|_| {
            let p = p.clone();
            tokio::spawn(async move {
                p.get(pid(30), LatchMode::Shared, GetMode::Always)
                    .await
                    .map(|_| ())
            })
        })
        .collect();
    for h in hs {
        assert_eq!(h.await.unwrap(), Err(DbErr::Corruption));
    }
    assert!(!p.peek(pid(30)));
    F::quiescent(&p).await;
}

/// Read-ahead fails to read a page that a task already waits for. The task
/// reads it again, and gets the error of its own read, if that fails, too.
pub(crate) async fn a_failed_read_ahead_is_repeated<F: PoolFactory>() {
    let env = Env::new();
    env.io.read_delay_us.store(20_000, Ordering::SeqCst);
    let p = F::make(&env, cfg(16), env.deps());
    for (n, n_fail) in [(30, 1), (31, 2)] {
        env.io.fail_reads.store(n_fail, Ordering::SeqCst);
        p.prefetch(&[pid(n)]);
        while env.io.reads_of(&env.data_path(), n) == 0 {
            tokio::task::yield_now().await;
        }
        let r = get(&p, n, LatchMode::Shared).await;
        let r = r.map(|g| payload(g.as_ref()));
        let own = if n_fail == 1 {
            Ok(n ^ 0xA5A5_0000)
        } else {
            Err(DbErr::IoError)
        };
        assert_eq!(r, own);
        assert_eq!(env.io.reads_of(&env.data_path(), n), 2);
    }
    F::quiescent(&p).await;
}

/// The first read of a page fails, and the next one doesn't. Only the task
/// that began the first one gets the error. One of the others reads the page
/// again, except those that only want it from the pool (trees B3, B9).
pub(crate) async fn a_failed_read_is_repeated<F: PoolFactory>() {
    let env = Env::new();
    env.io.read_delay_us.store(20_000, Ordering::SeqCst);
    env.io.fail_reads.store(1, Ordering::SeqCst);
    let p = Arc::new(F::make(&env, cfg(16), env.deps()));
    let read = |mode| {
        let p = p.clone();
        tokio::spawn(async move {
            let g = p.get(pid(30), LatchMode::Shared, mode).await?;
            Ok::<_, DbErr>(g.map(|g| payload(g.as_ref())))
        })
    };
    let first = read(GetMode::Always);
    while env.io.reads_of(&env.data_path(), 30) == 0 {
        tokio::task::yield_now().await;
    }
    // Nobody reads it again.
    let only_from_the_pool = read(GetMode::IfInPool);
    assert_eq!(first.await.unwrap(), Err(DbErr::IoError));
    assert_eq!(only_from_the_pool.await.unwrap(), Ok(None));
    assert_eq!(env.io.reads_of(&env.data_path(), 30), 1);

    env.io.fail_reads.store(1, Ordering::SeqCst);
    let tasks: Vec<_> = (0..8).map(|_| read(GetMode::Always)).collect();
    let mut n_errors = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(v) => assert_eq!(v, Some(30 ^ 0xA5A5_0000)),
            Err(e) => {
                assert_eq!(e, DbErr::IoError);
                n_errors += 1;
            }
        }
    }
    assert_eq!(n_errors, 1);
    assert_eq!(env.io.reads_of(&env.data_path(), 30), 3);
    F::quiescent(&p).await;
}

/// The runtime of the task that reads a page is shut down (trees B5).
pub(crate) async fn the_runtime_of_a_read_ends<F: PoolFactory>() {
    let env = Env::new();
    env.io.read_delay_us.store(30_000_000, Ordering::SeqCst);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let mut deps = env.deps();
    deps.runtime = TokioRuntime::new(rt.handle().clone());
    let p = F::make(&env, cfg(16), deps);
    let (r, ()) = tokio::join!(get(&p, 30, LatchMode::Shared), async {
        while env.io.raw_reads.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        rt.shutdown_background();
    });
    assert_eq!(r.err(), Some(DbErr::IoError));
    let wait = Duration::from_secs(10);
    tokio::time::timeout(wait, F::quiescent(&p)).await.unwrap();
    assert!(!p.peek(pid(30)));
    assert_eq!(p.stats().pages_free, 16);
}

/// A read hook that fails twice. The second time it has changed the page.
#[derive(Debug)]
struct FailingHook<P> {
    pool: Weak<P>,
    n_calls: AtomicUsize,
    lsns: (Lsn, Lsn),
}

impl<P: BufferPool + std::fmt::Debug + 'static> ReadHook for FailingHook<P> {
    fn wants(&self, id: PageId) -> bool {
        id == pid(30)
    }

    fn on_read(
        &self,
        mut g: PageWriteGuard<'static>,
    ) -> BoxFuture<'static, Result<(), (PageWriteGuard<'static>, DbErr)>> {
        let n = self.n_calls.fetch_add(1, Ordering::SeqCst);
        let (pool, (s, e)) = (self.pool.clone(), self.lsns);
        Box::pin(async move {
            // The others are waiting for the page by then.
            tokio::time::sleep(Duration::from_millis(20)).await;
            if n == 1 {
                g.as_mut()[COUNTER + 7] = 1;
                pool.upgrade().unwrap().note_modification(&mut g, s, e);
            }
            if n < 2 {
                return Err((g, DbErr::OutOfMemory));
            }
            g.complete();
            Ok(())
        })
    }
}

/// If the read hook fails, the read fails, and nobody gets the page as it
/// is. The next one reads it again, with what the hook had changed.
pub(crate) async fn a_failed_read_hook_hides_the_page<F: PoolFactory>()
where
    F::P: std::fmt::Debug,
{
    let env = Env::new();
    let p = Arc::new(F::make(&env, cfg(16), env.deps()));
    let hook = Arc::new(FailingHook {
        pool: Arc::downgrade(&p),
        n_calls: AtomicUsize::new(0),
        lsns: env.lsn(),
    });
    p.set_read_hook(Some(hook.clone()));
    let hs: Vec<_> = (0..8)
        .map(|_| {
            let p = p.clone();
            tokio::spawn(async move {
                let g = get(&*p, 30, LatchMode::Shared).await?;
                Ok(counter(g.as_ref()))
            })
        })
        .collect();
    let mut found = Vec::new();
    for h in hs {
        found.push(h.await.unwrap());
    }
    let n_failed =
        found.iter().filter(|r| **r == Err(DbErr::OutOfMemory)).count();
    let n_right = found.iter().filter(|r| **r == Ok(1)).count();
    assert_eq!((n_failed, n_right), (2, 6), "{found:?}");
    assert_eq!(hook.n_calls.load(Ordering::SeqCst), 3);
    p.set_read_hook(None);
    F::quiescent(&p).await;
}

/// If the hook has changed the page, and the page can't be written, only the
/// pool and the log have the change. Nobody gets the page then.
pub(crate) async fn a_page_that_is_read_in_part_stays_hidden<F: PoolFactory>()
where
    F::P: std::fmt::Debug,
{
    let env = Env::new();
    let p = Arc::new(F::make(&env, cfg(16), env.deps()));
    let hook = Arc::new(FailingHook {
        pool: Arc::downgrade(&p),
        // The first call is the one with the change.
        n_calls: AtomicUsize::new(1),
        lsns: env.lsn(),
    });
    p.set_read_hook(Some(hook.clone()));
    env.fil.fail();
    let r = get(&*p, 30, LatchMode::Shared).await;
    assert_eq!(r.err(), Some(DbErr::OutOfMemory));
    for latch in [LatchMode::Shared, LatchMode::Exclusive] {
        assert_eq!(get(&*p, 30, latch).await.err(), Some(DbErr::IoError));
        let r = p.try_get(pid(30), latch);
        assert_eq!(r.err(), Some(Stop::Failed(DbErr::IoError)));
    }
    assert!(p.oldest_modification().is_some());
    // A new page in its place is complete.
    drop(p.create(pid(30)).await.unwrap());
    drop(get(&*p, 30, LatchMode::Shared).await.unwrap());
    p.set_read_hook(None);
    F::quiescent(&p).await;
}

/// Can abort the last task that it has started.
#[derive(Debug)]
struct AbortsLast {
    rt: Arc<TokioRuntime>,
    last: parking_lot::Mutex<Option<tokio::task::AbortHandle>>,
}

impl Spawner for AbortsLast {
    fn spawn(&self, f: BoxFuture<'static, ()>) {
        *self.last.lock() = Some(tokio::spawn(f).abort_handle());
    }
}

impl Sleeper for AbortsLast {
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        self.rt.sleep(d)
    }
}

/// The hook has changed the page and failed. The task that then writes the page
/// is dropped while it waits for the log or for the disk. Nobody waits for the
/// page or gets it as it is, and its change isn't forgotten.
pub(crate) async fn a_page_that_is_read_in_part_loses_its_task<
    F: PoolFactory,
>()
where
    F::P: std::fmt::Debug,
{
    for in_log in [true, false] {
        let env = Env::new();
        let rt = Arc::new(AbortsLast {
            rt: TokioRuntime::current(),
            last: Default::default(),
        });
        let wal = Arc::new(PanicsLate::default());
        let mut deps = env.deps();
        deps.runtime = rt.clone();
        let write = if in_log {
            deps.wal = wal.clone();
            None
        } else {
            Some(next_write(&env))
        };
        let p = Arc::new(F::make(&env, cfg(16), deps));
        let hook = Arc::new(FailingHook {
            pool: Arc::downgrade(&p),
            // The first call is the one with the change.
            n_calls: AtomicUsize::new(1),
            lsns: env.lsn(),
        });
        p.set_read_hook(Some(hook));
        let (r, ()) = tokio::join!(get(&*p, 30, LatchMode::Shared), async {
            let reached = write.as_ref().map_or(&wal.reached, |w| &w.reached);
            reached.notified().await;
            rt.last.lock().take().unwrap().abort();
        });
        assert_eq!(r.err(), Some(DbErr::IoError));
        for latch in [LatchMode::Shared, LatchMode::Exclusive] {
            let r = p.try_get(pid(30), latch);
            assert_eq!(r.err(), Some(Stop::Failed(DbErr::IoError)));
        }
        assert!(p.oldest_modification().is_some());
        // Nobody knows whether a write that has begun is whole, so no other one
        // begins.
        assert_eq!(env.fil.has_failed(), !in_log);
        let flushed = p.flush_all().await;
        assert_eq!(flushed.is_ok(), in_log);
        assert_eq!(p.oldest_modification().is_none(), in_log);
        if in_log {
            p.ensure_free(16).await.unwrap();
            let g = get(&*p, 30, LatchMode::Shared).await.unwrap();
            assert_eq!(counter(g.as_ref()), 1);
        }
        p.set_read_hook(None);
        F::quiescent(&p).await;
    }
}

/// A read hook that goes on only when it may.
#[derive(Debug, Default)]
struct SlowHook {
    has_begun: Notify,
    may_end: Notify,
}

#[derive(Debug)]
struct SlowHookOf(Arc<SlowHook>);

impl ReadHook for SlowHookOf {
    fn wants(&self, _: PageId) -> bool {
        true
    }

    fn on_read(
        &self,
        g: PageWriteGuard<'static>,
    ) -> BoxFuture<'static, Result<(), (PageWriteGuard<'static>, DbErr)>> {
        let hook = self.0.clone();
        Box::pin(async move {
            hook.has_begun.notify_one();
            hook.may_end.notified().await;
            g.complete();
            Ok(())
        })
    }
}

/// A page counts as being read until the read hook has ended, and then its
/// latch is just a latch.
pub(crate) async fn a_page_is_in_io_until_the_hook_ends<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    let hook = Arc::new(SlowHook::default());
    p.set_read_hook(Some(Arc::new(SlowHookOf(hook.clone()))));
    let (r, ()) = tokio::join!(get(&p, 30, LatchMode::Exclusive), async {
        hook.has_begun.notified().await;
        for latch in [LatchMode::Shared, LatchMode::Exclusive] {
            let r = p.try_get(pid(30), latch);
            assert_eq!(r.err(), Some(Stop::PageInIo(pid(30))));
        }
        hook.may_end.notify_one();
    });
    let g = r.unwrap();
    let r = p.try_read(pid(30), false);
    let busy = Stop::PageLatch(pid(30), LatchMode::Shared);
    assert_eq!(r.err(), Some(busy));
    drop(g);
    p.set_read_hook(None);
    F::quiescent(&p).await;
}

/// A page that is kept isn't latched and doesn't count as used, and it stays
/// while many others come and go.
pub(crate) async fn a_kept_page_stays<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    let kept = p.keep(pid(5), LatchMode::Shared, true).await.unwrap();
    assert_eq!(p.stats().read_requests, 0);
    drop(p.try_get(pid(5), LatchMode::Exclusive).unwrap());
    // Also a page that is there already.
    let again = p.keep(pid(5), LatchMode::Shared, true).await.unwrap();
    drop(kept);
    for n in 100..170 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
        assert!(p.peek(pid(5)), "gone after page {n}");
    }
    drop(again);
    for n in 170..250 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    assert!(!p.peek(pid(5)), "it stays without its pin");
    // Who wants to change a page waits for its readers, too.
    let reader = get(&p, 5, LatchMode::Shared).await.unwrap();
    let mut keep = std::pin::pin!(p.keep(pid(5), LatchMode::Exclusive, true));
    let wait = Duration::from_millis(20);
    assert!(tokio::time::timeout(wait, &mut keep).await.is_err());
    drop(reader);
    keep.await.unwrap();
    F::quiescent(&p).await;
}

/// A page that shall be created is latched first. If that is all, it is as if
/// nothing had happened: a page that was there before keeps its bytes, and any
/// other leaves the pool again.
pub(crate) async fn a_new_page_can_be_given_up<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    let bytes = async |n| {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        g.as_ref().to_vec()
    };
    let old = bytes(5).await;
    let free = p.stats().pages_free;
    for n in [5, 6] {
        let new = p.try_new(pid(n), &mut FreeFrames::default()).unwrap();
        let busy = Stop::PageLatch(pid(n), LatchMode::Shared);
        assert_eq!(p.try_read(pid(n), false).err(), Some(busy));
        drop(new);
        assert_eq!(p.peek(pid(n)), n == 5);
        assert_eq!(p.stats().pages_free, free);
    }
    assert_eq!(bytes(5).await, old);
    let on_disk = bytes(6).await;

    for n in [5, 6, 7] {
        let g =
            p.try_new(pid(n), &mut FreeFrames::default()).unwrap().create();
        assert_eq!(g.page_id(), pid(n));
        assert!(g.as_ref()[100..].iter().all(|&b| b == 0));
    }
    // They are in the pool now, and nothing is read for them.
    let reads = p.stats().reads;
    assert_ne!(bytes(5).await, old);
    assert_ne!(bytes(6).await, on_disk);
    bytes(7).await;
    assert_eq!(p.stats().reads, reads);

    let g = get(&p, 7, LatchMode::Shared).await.unwrap();
    assert_eq!(
        p.try_new(pid(7), &mut FreeFrames::default()).err(),
        Some(Stop::NewPage(pid(7)))
    );
    drop(g);
    p.wait_for_new(pid(7)).await.unwrap();
    // This doesn't read a page that isn't in the pool.
    let reads = p.stats().reads;
    p.wait_for_new(pid(99)).await.unwrap();
    assert_eq!(p.stats().reads, reads);
    let mut all = Vec::new();
    let stop = loop {
        match p
            .try_new(pid(100 + all.len() as u32), &mut FreeFrames::default())
        {
            Ok(new) => all.push(new),
            Err(stop) => break stop,
        }
    };
    assert_eq!(stop, Stop::Frames(1));
    drop(all);
    p.ensure_free(1).await.unwrap();
    drop(p.try_new(pid(100), &mut FreeFrames::default()).unwrap());
    F::quiescent(&p).await;
}

/// In a full pool, a new page takes the frame of a clean page at once, but not
/// that of a page that is dirty, latched or pinned.
pub(crate) async fn a_new_page_evicts_a_clean_one<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    for n in 0..4 {
        bump(&env, &p, n).await.unwrap();
    }
    let kept = p.keep(pid(4), LatchMode::Shared, true).await.unwrap();
    let latched = get(&p, 5, LatchMode::Shared).await.unwrap();
    for n in 6..16 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    assert_eq!(p.stats().pages_free, 0);

    let mut new = Vec::new();
    let stop = loop {
        match p
            .try_new(pid(100 + new.len() as u32), &mut FreeFrames::default())
        {
            Ok(page) => new.push(page),
            Err(stop) => break stop,
        }
    };
    assert_eq!((stop, new.len()), (Stop::Frames(1), 10));
    for n in 0..16 {
        assert_eq!(p.peek(pid(n)), n < 6, "page {n}");
    }
    drop((new, kept, latched));
    for n in 0..4 {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(counter(g.as_ref()), 1);
    }
    F::quiescent(&p).await;
}

/// Only the owner of reserved frames can use them, and those that are left are
/// free again. A pool that is too small says so at once.
pub(crate) async fn frames_are_reserved_together<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    for n in 0..16 {
        bump(&env, &p, n).await.unwrap();
    }
    let mut frames = p.reserve(10, true).await.unwrap();
    assert_eq!(frames.len(), 10);
    let latched = async |n| get(&p, n, LatchMode::Shared).await.unwrap();
    let mut others = Vec::new();
    for n in 20..26 {
        others.push(latched(n).await);
    }
    let none = &mut FreeFrames::default();
    assert_eq!(p.try_new(pid(100), none).err(), Some(Stop::Frames(1)));
    let new = p.try_new(pid(100), &mut frames).unwrap();
    assert_eq!((frames.len(), p.stats().pages_free), (9, 0));
    drop(frames);
    assert_eq!(p.stats().pages_free, 9);
    drop((new, others));

    let begin = std::time::Instant::now();
    let r = p.reserve(17, true).await;
    assert_eq!(r.err(), Some(DbErr::OutOfMemory));
    assert!(begin.elapsed() < Duration::from_secs(5), "it has waited");
    F::quiescent(&p).await;
}

/// Whoever wants a few frames waits behind the one who wants many. Meanwhile
/// nobody has any, so a page can still be read. One who gives up is no
/// hindrance.
pub(crate) async fn frames_are_reserved_in_turns<F: PoolFactory>() {
    let env = Env::new();
    let p = Arc::new(F::make(&env, cfg(16), env.deps()));
    let mut latched = Vec::new();
    for n in 0..8 {
        latched.push(get(&*p, n, LatchMode::Shared).await.unwrap());
    }
    let turns = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let mut tasks = Vec::new();
    for n in [12, 11, 2] {
        let (p, turns) = (p.clone(), turns.clone());
        tasks.push(tokio::spawn(async move {
            let frames = p.reserve(n, true).await.unwrap();
            turns.lock().push(frames.len());
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(turns.lock().is_empty());
    for n in 20..30 {
        drop(get(&*p, n, LatchMode::Shared).await.unwrap());
    }
    tasks.remove(0).abort();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(turns.lock().is_empty());
    drop(latched);
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(*turns.lock(), [11, 2]);
    F::quiescent(&p).await;
}

/// A read hook that panics.
#[derive(Debug)]
struct PanickingHook;

impl ReadHook for PanickingHook {
    fn wants(&self, _: PageId) -> bool {
        true
    }

    fn on_read(
        &self,
        _: PageWriteGuard<'static>,
    ) -> BoxFuture<'static, Result<(), (PageWriteGuard<'static>, DbErr)>> {
        Box::pin(async { panic!("the read hook panics") })
    }
}

/// After a panic in the read hook, nobody gets the page, and the shutdown still
/// ends (trees X11).
pub(crate) async fn a_shutdown_ends_after_a_panic_in_a_read<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    p.set_read_hook(Some(Arc::new(PanickingHook)));
    // In a task, and in the caller itself.
    for (n, cached) in [(30, false), (31, true)] {
        env.io.all_cached.store(cached, Ordering::SeqCst);
        let r = get(&p, n, LatchMode::Shared).await.map(|_| ());
        assert_eq!(r, Err(DbErr::IoError));
        let r = p.try_get(pid(n), LatchMode::Shared);
        assert_eq!(r.err(), Some(Stop::Failed(DbErr::IoError)));
    }
    p.set_read_hook(None);
    let end = p.shutdown(ShutdownFlush::Normal);
    let end = tokio::time::timeout(Duration::from_secs(20), end).await;
    end.expect("the shutdown hangs").unwrap();
    F::quiescent(&p).await;
}

/// The runtime of the pool has ended, so that its reads never run. They fail,
/// and nobody waits for the page of such a read (between N15).
pub(crate) async fn a_read_fails_without_its_runtime<F: PoolFactory>() {
    let env = Env::new();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut deps = env.deps();
    deps.runtime = TokioRuntime::new(rt.handle().clone());
    let p = F::make(&env, cfg(16), deps);
    rt.shutdown_background();
    for _ in 0..2 {
        let read = get(&p, 30, LatchMode::Shared);
        let r = tokio::time::timeout(Duration::from_secs(20), read).await;
        let r = r.expect("the page stays latched");
        assert_eq!(r.err(), Some(DbErr::IoError));
    }
    F::quiescent(&p).await;
}

/// The runtime of the pool has ended, and all pages are in use. A read waits for
/// a frame on the runtime of its caller, or without any, and fails (between
/// N15).
pub(crate) async fn a_full_pool_fails_without_its_runtime<F: PoolFactory>() {
    let env = Env::new();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut deps = env.deps();
    deps.runtime = TokioRuntime::new(rt.handle().clone());
    let c = BufPoolConfig { alloc_wait: Duration::from_millis(100), ..cfg(4) };
    let p = F::make(&env, c, deps);
    let mut held = Vec::new();
    for n in 0..4 {
        held.push(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    tokio::task::spawn_blocking(|| drop(rt)).await.unwrap();
    let r = get(&p, 50, LatchMode::Shared).await;
    assert_eq!(r.err(), Some(DbErr::OutOfMemory));
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut read = std::pin::pin!(get(&p, 50, LatchMode::Shared));
            let mut cx = Context::from_waker(Waker::noop());
            let start = std::time::Instant::now();
            let r = loop {
                let waits = start.elapsed() > Duration::from_secs(20);
                assert!(!waits, "it waits for ever");
                if let Poll::Ready(r) = read.as_mut().poll(&mut cx) {
                    break r;
                }
            };
            assert_eq!(r.err(), Some(DbErr::OutOfMemory));
        });
    });
    drop(held);
    F::quiescent(&p).await;
}

/// Panics once instead of spawning a task, when it is told to.
#[derive(Debug)]
struct PanicsOnce {
    rt: Arc<TokioRuntime>,
    armed: AtomicBool,
}

impl Spawner for PanicsOnce {
    fn spawn(&self, f: BoxFuture<'static, ()>) {
        if self.armed.swap(false, Ordering::SeqCst) {
            panic!("the flusher panics");
        }
        self.rt.spawn(f);
    }
}

impl Sleeper for PanicsOnce {
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        self.rt.sleep(d)
    }
}

/// After a panic in a round of the flusher, the shutdown still ends (trees
/// X11).
pub(crate) async fn a_shutdown_ends_after_a_panic_in_the_flusher<
    F: PoolFactory,
>() {
    let env = Env::new();
    let rt = Arc::new(PanicsOnce {
        rt: TokioRuntime::current(),
        armed: AtomicBool::new(false),
    });
    let mut deps = env.deps();
    deps.runtime = rt.clone();
    deps.background_flusher = true;
    // Each round writes all changed pages.
    let cfg = BufPoolConfig {
        flush_interval: Duration::from_millis(5),
        max_dirty_pct: 0,
        ..cfg(16)
    };
    let p = F::make(&env, cfg, deps);
    let mut g = get(&p, 1, LatchMode::Exclusive).await.unwrap().into_write();
    let (s, e) = env.lsn();
    p.note_modification(&mut g, s, e);
    rt.armed.store(true, Ordering::SeqCst);
    drop(g);
    let end = async {
        while rt.armed.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        p.shutdown(ShutdownFlush::Normal).await
    };
    let end = tokio::time::timeout(Duration::from_secs(20), end).await;
    end.expect("the shutdown hangs").unwrap();
    assert_eq!(p.stats().pages_dirty, 0);
    F::quiescent(&p).await;
}

/// While a task waits for a page, the page leaves the pool, and another one
/// takes its frame and the state word before the task runs. The task must
/// not wait for that page: its holder may be waiting for the task.
pub(crate) async fn a_waiter_leaves_a_page_that_is_gone<F: PoolFactory>() {
    let env = Env::new();
    let p = Arc::new(F::make(&env, cfg(8), env.deps()));
    // Another task has it, because no task may latch a page twice.
    let q = p.clone();
    let holder = tokio::spawn(async move {
        q.get_owned(pid(1), LatchMode::Exclusive, GetMode::Always).await
    });
    let holder = holder.await.unwrap().unwrap().unwrap().into_write();
    let frame = holder.desc();
    let mut waiter = std::pin::pin!(get(&*p, 1, LatchMode::Shared));
    tokio::select! {
        biased;
        _ = &mut waiter => panic!("the page is latched"),
        () = std::future::ready(()) => {}
    }
    drop(holder);
    p.drop_space(SPACE).await.unwrap();
    // `VmPool` gives the memory of the dropped space to the next one.
    assert!(env.fil.space_create("s", SPACE + 1, 0, FilType::FilTablespace));
    p.space_added(SPACE + 1, SPACE_PAGES).unwrap();
    let other = PageId { space_id: SPACE + 1, page_no: 1 };
    let other = p.create(other).await.unwrap();
    assert_eq!(other.desc(), frame);
    let page = tokio::time::timeout(Duration::from_secs(20), waiter).await;
    let page = page.expect("waits for the other page").unwrap();
    assert_eq!(payload(page.as_ref()), 1 ^ 0xA5A5_0000);
    drop((page, other));
    F::quiescent(&p).await;
}

// ---------------------------------------------------------------------
// Eviction
// ---------------------------------------------------------------------

pub(crate) async fn eviction_clean_under_pressure<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(8), env.deps());
    // A latched page must survive the churn.
    let pinned = get(&p, 0, LatchMode::Shared).await.unwrap();
    for round in 0..2 {
        for n in 1..81 {
            let g = get(&p, n, LatchMode::Shared).await.unwrap();
            assert_eq!(payload(g.as_ref()), n ^ 0xA5A5_0000, "round {round}");
        }
    }
    assert_eq!(payload(pinned.as_ref()), 0xA5A5_0000);
    assert!(p.peek(pid(0)));
    drop(pinned);
    let st = p.stats();
    assert!(st.pages_evicted >= 140, "{st:?}");
    assert_eq!(st.pages_free + st.pages_data, 8);
    F::quiescent(&p).await;
}

pub(crate) async fn exhaustion_times_out_then_recovers<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig { alloc_wait: Duration::from_millis(300), ..cfg(4) };
    let p = F::make(&env, c, env.deps());
    let mut held = Vec::new();
    for n in 0..4 {
        held.push(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    let t0 = std::time::Instant::now();
    let r = get(&p, 50, LatchMode::Shared).await;
    assert_eq!(r.err(), Some(DbErr::OutOfMemory));
    assert!(t0.elapsed() >= Duration::from_millis(250));
    assert!(p.stats().waited_for_free > 0);
    // A waiter is released by a guard drop.
    let last = held.pop().unwrap();
    let p2 = &p;
    let (r, ()) = tokio::join!(get(p2, 51, LatchMode::Shared), async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(last);
    });
    drop(r.unwrap());
    drop(held);
    F::quiescent(&p).await;
}

/// Tokio without timers: a task that only a timer would wake sleeps for
/// ever.
#[derive(Debug)]
pub(crate) struct NoTimer(pub(crate) Arc<TokioRuntime>);

impl Spawner for NoTimer {
    fn spawn(&self, f: BoxFuture<'static, ()>) {
        self.0.spawn(f);
    }
}

impl Sleeper for NoTimer {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// A pool of four frames without timers.
fn pool_without_timers<F: PoolFactory>(env: &Env) -> F::P {
    let mut deps = env.deps();
    deps.runtime = Arc::new(NoTimer(TokioRuntime::current()));
    F::make(env, cfg(4), deps)
}

/// Reads page 50 into a full pool. `free` makes a frame evictable, once the
/// read waits for that. It has to wake it.
async fn wakes_a_waiter<P: BufferPool>(p: &P, free: impl Future) {
    let wait = Duration::from_secs(10);
    let read = tokio::time::timeout(wait, get(p, 50, LatchMode::Shared));
    let (r, _) = tokio::join!(read, async {
        while p.stats().waited_for_free == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        free.await
    });
    drop(r.expect("nobody woke the waiter").unwrap());
}

/// All pages are being written by another task (trees C8).
pub(crate) async fn end_of_a_flush_wakes_a_waiter<F: PoolFactory>() {
    let env = Env::new();
    let p = pool_without_timers::<F>(&env);
    for n in 0..4 {
        bump(&env, &p, n).await.unwrap();
    }
    let gate = Arc::new(WriteGate::default());
    *env.io.write_gate.lock() = Some(gate.clone());
    let read = async {
        gate.reached.notified().await;
        wakes_a_waiter(&p, async { gate.open.notify_one() }).await;
    };
    let (r, ()) = tokio::join!(p.flush_list_up_to(Lsn::MAX, 4), read);
    assert_eq!(r.unwrap().pages_written, 4);
    F::quiescent(&p).await;
}

/// All pages are dirty, and none can be written, because the disk is full (log
/// C14). Who needs a frame gets an error, and no change is lost. Once there is
/// space again, there are frames.
pub(crate) async fn a_full_pool_of_dirty_pages<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig { alloc_wait: Duration::from_millis(300), ..cfg(4) };
    let p = F::make(&env, c, env.deps());
    for n in 0..4 {
        bump(&env, &p, n).await.unwrap();
    }
    env.io.fail_writes.store(true, Ordering::SeqCst);
    let wait = Duration::from_secs(20);
    let r = tokio::time::timeout(wait, get(&p, 50, LatchMode::Shared)).await;
    assert!(r.expect("waits for ever").is_err());
    assert_eq!(p.stats().pages_dirty, 4);
    env.io.fail_writes.store(false, Ordering::SeqCst);
    for n in 50..54 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    for n in 0..4 {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(counter(g.as_ref()), 1, "page {n}");
    }
    F::quiescent(&p).await;
}

/// A task that waits for the latch of a page is cancelled after the latch
/// was released. Until then it keeps the page in the pool (trees C8).
pub(crate) async fn cancelled_latch_wait_wakes_a_waiter<F: PoolFactory>() {
    let env = Env::new();
    let p = pool_without_timers::<F>(&env);
    let mut held = Vec::new();
    for n in 0..4 {
        held.push(get(&p, n, LatchMode::Exclusive).await.unwrap());
    }
    let mut cancelled = Box::pin(get(&p, 3, LatchMode::Exclusive));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    let last = held.pop();
    wakes_a_waiter(&p, async {
        drop(last);
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(cancelled);
    })
    .await;
    drop(held);
    F::quiescent(&p).await;
}

/// The only page that isn't held is released just when another task has found
/// no frame and is about to wait (trees C8).
pub(crate) async fn release_meets_a_new_waiter<F: PoolFactory>() {
    let env = Env::new();
    let p = pool_without_timers::<F>(&env);
    let mut held = Vec::new();
    for n in 0..4 {
        held.push(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    let events = Recorder::default();
    let _listening = events.listen();
    let about_to_wait = events.pause_at(|_: &NoFrameFound| true);
    let read = get(&p, 50, LatchMode::Shared);
    let read = tokio::time::timeout(Duration::from_secs(10), read);
    let (r, ()) = tokio::join!(read, async {
        let _stopped = about_to_wait.reached().await;
        held.pop();
    });
    drop(r.expect("nobody woke the waiter").unwrap());
    drop(held);
    F::quiescent(&p).await;
}

// ---------------------------------------------------------------------
// Dirty tracking, flush, WAL, reopen
// ---------------------------------------------------------------------

pub(crate) async fn flush_list_order_and_wal<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(32), env.deps());
    assert_eq!(p.oldest_modification(), None);
    let mut starts = Vec::new();
    for n in [5u32, 3, 9, 1] {
        let mut g =
            get(&p, n, LatchMode::Exclusive).await.unwrap().into_write();
        g.as_mut()[PAYLOAD..PAYLOAD + 4]
            .copy_from_slice(&(n + 100).to_be_bytes());
        let (s, e) = env.lsn();
        p.note_modification(&mut g, s, e);
        // FIL_PAGE_LSN of the frame is the mtr's end LSN.
        assert_eq!(
            u64::from_be_bytes(
                g.as_ref()[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].try_into().unwrap()
            ),
            e
        );
        // A second modification keeps oldest, raises newest.
        let (s2, e2) = env.lsn();
        g.as_mut()[COUNTER] = 1;
        p.note_modification(&mut g, s2, e2);
        assert_eq!(g.meta().oldest(), s);
        assert_eq!(g.meta().newest(), e2);
        starts.push((s, n));
    }
    assert_eq!(p.oldest_modification(), Some(starts[0].0));
    assert_eq!(p.stats().pages_dirty, 4);
    // Flush the two oldest only.
    let cut = starts[2].0;
    let r = p.flush_list_up_to(cut, usize::MAX).await.unwrap();
    assert_eq!(r.pages_written, 2);
    assert_eq!(p.oldest_modification(), Some(starts[2].0));
    assert!(env.wal.flushed_lsn() > 0, "WAL forced before the write");
    // Stamped bytes on disk = buf_flush_init_for_writing(frame copy).
    for &(_, n) in &starts[..2] {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        let mut want: Box<[u8; UNIV_PAGE_SIZE]> =
            Box::new(g.as_ref().try_into().unwrap());
        let newest = g.into_read().meta().newest();
        buf_flush_init_for_writing(&mut want, newest, true);
        assert_eq!(env.disk_page(SPACE, n).await, want.to_vec(), "page {n}");
        assert!(newest <= env.wal.flushed_lsn(), "WAL rule");
    }
    for &(_, n) in &starts[2..] {
        assert_eq!(env.disk_page(SPACE, n).await, initial_page(n).to_vec());
    }
    p.flush_all().await.unwrap();
    assert_eq!(p.oldest_modification(), None);
    assert_eq!(p.stats().pages_dirty, 0);
    F::quiescent(&p).await;
}

pub(crate) async fn write_flush_reopen_verify<F: PoolFactory>() {
    let env = Env::new();
    {
        let p = F::make(&env, cfg(8), env.deps());
        // 40 pages through an 8-frame pool: dirty pages must be written
        // before their frames are reused.
        for n in 0..40 {
            bump(&env, &p, n).await.unwrap();
            if n % 3 == 0 {
                bump(&env, &p, n).await.unwrap();
            }
        }
        // Created pages too.
        for n in 200..204 {
            let mut g = p.create(pid(n)).await.unwrap();
            g.as_mut()[PAYLOAD..PAYLOAD + 4].copy_from_slice(&n.to_be_bytes());
            let (s, e) = env.lsn();
            p.note_modification(&mut g, s, e);
        }
        p.shutdown(ShutdownFlush::Normal).await.unwrap();
        F::quiescent(&p).await;
        assert!(p.stats().pages_written >= 44);
    }
    let p = F::make(&env, cfg(8), env.deps());
    for n in 0..40 {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        let want = if n % 3 == 0 { 2 } else { 1 };
        assert_eq!(counter(g.as_ref()), want, "page {n}");
        assert_eq!(payload(g.as_ref()), n ^ 0xA5A5_0000);
    }
    for n in 200..204 {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(payload(g.as_ref()), n);
    }
    F::quiescent(&p).await;
}

pub(crate) async fn no_flush_shutdown_discards<F: PoolFactory>() {
    let env = Env::new();
    {
        let p = F::make(&env, cfg(16), env.deps());
        bump(&env, &p, 2).await.unwrap();
        p.shutdown(ShutdownFlush::NoFlush).await.unwrap();
    }
    assert_eq!(env.disk_page(SPACE, 2).await, initial_page(2).to_vec());
}

/// A page that is changed while it is written is as old as that change
/// afterwards, and other pages are written before it.
pub(crate) async fn redirty_during_write_is_young<F: PoolFactory>() {
    let env = Env::new();
    let p = Arc::new(F::make(&env, cfg(16), env.deps()));
    bump(&env, &*p, 4).await.unwrap();
    let written = env.wal.lsn.current();
    let gate = Arc::new(WriteGate::default());
    let place = 4 * UNIV_PAGE_SIZE as u64;
    env.io.gate_writes_at.lock().insert(place, gate.clone());
    let flusher = tokio::spawn({
        let p = p.clone();
        async move { p.flush_list_up_to(Lsn::MAX, 1).await }
    });
    gate.reached.notified().await;
    bump(&env, &*p, 5).await.unwrap();
    bump(&env, &*p, 4).await.unwrap();
    env.io.gate_writes_at.lock().clear();
    gate.open.notify_one();
    assert_eq!(flusher.await.unwrap().unwrap().pages_redirtied, 1);
    assert_eq!(p.oldest_modification(), Some(written));
    p.flush_all().await.unwrap();
    assert_eq!(p.oldest_modification(), None);
    assert_eq!(counter(&env.disk_page(SPACE, 4).await), 2);
    F::quiescent(&p).await;
}

pub(crate) async fn redirty_during_write_stays_dirty<F: PoolFactory>() {
    let env = Env::new();
    let p = Arc::new(F::make(&env, cfg(16), env.deps()));
    bump(&env, &*p, 4).await.unwrap();
    // Slow fsync is not injectable; instead race many writers with flushes
    // and check the invariant: after the last flush, nothing is dirty and
    // the disk holds the final counter.
    let mut hs = Vec::new();
    for _ in 0..4 {
        let (p, wal) = (p.clone(), env.wal.clone());
        hs.push(tokio::spawn(async move {
            for _ in 0..25 {
                let mut g = p
                    .get(pid(4), LatchMode::Exclusive, GetMode::Always)
                    .await
                    .unwrap()
                    .unwrap()
                    .into_write();
                let c = counter(g.as_ref()) + 1;
                g.as_mut()[COUNTER..COUNTER + 8]
                    .copy_from_slice(&c.to_be_bytes());
                let (s, e) = wal.lsn.alloc(10);
                p.note_modification(&mut g, s, e);
                drop(g);
                tokio::task::yield_now().await;
            }
        }));
    }
    let flusher = {
        let p = p.clone();
        tokio::spawn(async move {
            for _ in 0..50 {
                p.flush_list_up_to(Lsn::MAX, 64).await.unwrap();
                tokio::task::yield_now().await;
            }
        })
    };
    for h in hs {
        h.await.unwrap();
    }
    flusher.await.unwrap();
    p.flush_all().await.unwrap();
    assert_eq!(p.oldest_modification(), None);
    assert_eq!(counter(&env.disk_page(SPACE, 4).await), 101);
    F::quiescent(&p).await;
}

/// The oldest changed pages stay latched, more than a batch has. A flush of
/// all pages then ends with an error. If they are released one after the
/// other, it ends without one (trees D17, E10).
pub(crate) async fn a_flush_meets_latched_pages<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig {
        alloc_wait: Duration::from_millis(200),
        flush_batch: 2,
        ..cfg(16)
    };
    let p = F::make(&env, c, env.deps());
    for n in 0..5 {
        bump(&env, &p, n).await.unwrap();
    }
    let mut held = Vec::new();
    for n in 0..3 {
        held.push(get(&p, n, LatchMode::Exclusive).await.unwrap());
    }
    assert_eq!(p.flush_all().await, Err(DbErr::Error));
    assert!(p.stats().pages_dirty >= 3);
    let end = p.shutdown(ShutdownFlush::Normal);
    let (r, ()) = tokio::join!(end, async {
        for g in held {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(g);
        }
    });
    r.unwrap();
    for n in 0..5 {
        assert_eq!(counter(&env.disk_page(SPACE, n).await), 1);
    }
    F::quiescent(&p).await;
}

/// Pages 0 to 15 changed one after the other in a pool with batches of four.
/// Returns the LSN before each change, too.
async fn pool_to_preflush<F: PoolFactory>(
    env: &Env,
    deps: PoolDeps,
) -> (F::P, Vec<Lsn>) {
    let c = BufPoolConfig { flush_batch: 4, ..cfg(32) };
    let p = F::make(env, c, deps);
    let mut starts = Vec::new();
    for n in 0..16 {
        starts.push(env.wal.lsn.current());
        bump(env, &p, n).await.unwrap();
    }
    env.wal.flushed.store(env.wal.lsn.current(), Ordering::SeqCst);
    (p, starts)
}

/// Holds back the next write of a page.
fn next_write(env: &Env) -> Arc<WriteGate> {
    let gate = Arc::new(WriteGate::default());
    *env.io.write_gate.lock() = Some(gate.clone());
    gate
}

/// A preflush writes one batch, of the pages that are too old and the
/// next-oldest ones. If the log can wait, it does so in the background. If not,
/// the caller learns whether that was enough.
pub(crate) async fn a_preflush_fills_its_batch<F: PoolFactory>() {
    for sync in [false, true] {
        let env = Env::new();
        let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
        let written = async |n: usize| {
            p.wait_io_idle().await;
            assert_eq!(p.oldest_modification(), starts.get(n).copied());
            assert_eq!(p.stats().pages_dirty, 16 - n);
        };
        if sync {
            // It is more than a batch.
            assert_eq!(p.preflush(starts[9], true).await, Ok(false));
        } else {
            at_once(p.preflush(starts[1], false)).unwrap();
        }
        written(8).await;
        // Nothing is too old.
        at_once(p.preflush(starts[8], false)).unwrap();
        assert_eq!(p.preflush(starts[8], true).await, Ok(true));
        written(8).await;
        assert_eq!(p.preflush(starts[9], true).await, Ok(true));
        written(16).await;
        F::quiescent(&p).await;
    }
}

/// Nobody waits for the log only because the batch is full.
pub(crate) async fn a_full_preflush_needs_no_more_log<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    let calls = || env.wal.calls.load(Ordering::SeqCst);
    // The log of the first two pages is safe, and only the first is too old.
    env.wal.flushed.store(starts[2], Ordering::SeqCst);
    assert_eq!(p.preflush(starts[1], true).await, Ok(true));
    assert_eq!(p.oldest_modification(), Some(starts[2]));
    assert_eq!(p.stats().pages_dirty, 14);
    assert_eq!(env.wal.flushed_lsn(), starts[2]);
    // This one needs the log itself.
    let before = calls();
    assert_eq!(p.preflush(starts[3], true).await, Ok(true));
    assert!(calls() > before);
    assert_eq!(p.oldest_modification(), Some(starts[3]));
    assert_eq!(env.wal.flushed_lsn(), starts[3]);
    F::quiescent(&p).await;
}

/// A caller waits for no page that isn't too old: neither for a latched one, nor
/// for one that others write.
pub(crate) async fn a_full_preflush_waits_for_no_other_page<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    let held = get(&p, 1, LatchMode::Exclusive).await.unwrap();
    let wait = p.preflush(starts[1], true);
    let r = tokio::time::timeout(Duration::from_secs(20), wait).await;
    assert_eq!(r.expect("it waits for the latch"), Ok(true));
    assert_eq!(p.oldest_modification(), Some(starts[1]));
    assert_eq!(p.stats().pages_dirty, 9);
    // Only this one is too old: the others don't help.
    for sync in [true, false] {
        assert_eq!(p.preflush(starts[2], sync).await, Ok(true));
    }
    p.wait_io_idle().await;
    assert_eq!(p.stats().pages_dirty, 9);
    drop(held);
    F::quiescent(&p).await;
}

/// A page that is too old and latched doesn't keep the others from being
/// written. If all that are too old are latched or being written, a caller
/// that tries again and again writes nothing else.
pub(crate) async fn a_preflush_meets_latched_pages<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    let dirty = async || {
        for _ in 0..5 {
            at_once(p.preflush(starts[2], false)).unwrap();
            p.wait_io_idle().await;
        }
        p.stats().pages_dirty
    };
    let held = get(&p, 0, LatchMode::Exclusive).await.unwrap();
    assert_eq!(dirty().await, 9);
    assert_eq!(p.oldest_modification(), Some(starts[0]));
    drop(held);
    assert_eq!(dirty().await, 1);

    // Younger ones that it could write.
    for n in 0..4 {
        bump(&env, &p, n).await.unwrap();
    }
    let limit = starts[15] + 1;
    let gate = next_write(&env);
    let others = p.flush_list_up_to(limit, 1);
    let (r, ()) = tokio::join!(others, async {
        gate.reached.notified().await;
        for _ in 0..5 {
            at_once(p.preflush(limit, false)).unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(p.stats().pages_dirty, 5);
        gate.open.notify_one();
    });
    assert_eq!(r.unwrap().pages_written, 1);
    F::quiescent(&p).await;
}

/// A pool has one batch of the log's preflush at a time. Callers go on
/// meanwhile, but if the log can't wait, they wait for its end, which wakes
/// them.
pub(crate) async fn one_preflush_at_a_time<F: PoolFactory>() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.runtime = Arc::new(NoTimer(TokioRuntime::current()));
    let (p, starts) = pool_to_preflush::<F>(&env, deps).await;
    let gate = next_write(&env);
    at_once(p.preflush(starts[1], false)).unwrap();
    gate.reached.notified().await;
    for _ in 0..5 {
        at_once(p.preflush(starts[8], false)).unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(p.stats().pages_dirty, 16);
    let mut wait = Box::pin(p.preflush(starts[1], true));
    let early = tokio::time::timeout(Duration::from_millis(20), &mut wait);
    assert!(early.await.is_err(), "nothing is written yet");
    gate.open.notify_one();
    let end = tokio::time::timeout(Duration::from_secs(20), wait).await;
    end.expect("nobody woke the caller").unwrap();
    assert_eq!(p.oldest_modification(), Some(starts[8]));
    // The next one can begin.
    at_once(p.preflush(starts[9], false)).unwrap();
    p.wait_io_idle().await;
    assert_eq!(p.oldest_modification(), None);
    F::quiescent(&p).await;
}

/// Callers for whom the log can't wait come while another one writes its
/// batch. They write nothing themselves, and look again after its end.
pub(crate) async fn preflushes_wait_for_each_other<F: PoolFactory>() {
    let long = Duration::from_secs(20);
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    let gate = next_write(&env);
    let mut first = Box::pin(p.preflush(starts[2], true));
    let reached = gate.reached.notified();
    tokio::select! {
        _ = &mut first => panic!("a page is still being written"),
        () = reached => (),
    }
    let mut near = Box::pin(p.preflush(starts[1], true));
    let mut far = Box::pin(p.preflush(starts[13], true));
    let mut middle = Box::pin(p.preflush(starts[9], true));
    let others = async { tokio::join!(&mut near, &mut far, &mut middle) };
    let early = tokio::time::timeout(Duration::from_millis(20), others);
    assert!(early.await.is_err(), "nobody waits for the batch");
    // Nor does one start in the background.
    at_once(p.preflush(starts[9], false)).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(p.stats().pages_dirty, 16);
    gate.open.notify_one();
    let all = async { tokio::join!(first, near, far, middle) };
    let r = tokio::time::timeout(long, all).await.expect("somebody hangs");
    assert_eq!(r, (Ok(true), Ok(true), Ok(false), Ok(false)));
    assert_eq!(p.oldest_modification(), Some(starts[8]));
    F::quiescent(&p).await;
}

/// The batch of one caller fails, and all who wait for it get the error. If
/// the caller is dropped instead, another one writes the pages.
pub(crate) async fn waiting_preflushes_go_on<F: PoolFactory>() {
    let long = Duration::from_secs(20);
    for fails in [true, false] {
        let env = Env::new();
        let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
        if fails {
            env.io.tear_writes_at.lock().push(0);
        }
        let gate = next_write(&env);
        let mut first = Box::pin(p.preflush(starts[2], true));
        let reached = gate.reached.notified();
        tokio::select! {
            _ = &mut first => panic!("a page is still being written"),
            () = reached => (),
        }
        let wait = async {
            tokio::join!(
                p.preflush(starts[2], true),
                p.preflush(starts[4], true)
            )
        };
        let mut wait = Box::pin(wait);
        let early = tokio::time::timeout(Duration::from_millis(20), &mut wait);
        assert!(early.await.is_err(), "nobody waits for the batch");
        let end = async {
            if fails {
                gate.open.notify_one();
                assert_eq!(first.await, Err(DbErr::OutOfFileSpace));
            } else {
                drop(first);
                gate.open.notify_one();
            }
        };
        let both = async { tokio::join!(wait, end) };
        let (r, ()) =
            tokio::time::timeout(long, both).await.expect("somebody hangs");
        if fails {
            let e = Err(DbErr::OutOfFileSpace);
            assert_eq!(r, (e.clone(), e));
            env.io.tear_writes_at.lock().clear();
        } else {
            assert_eq!(r.0, Ok(true));
            assert!(r.1.is_ok());
        }
        // An old error is nobody's. The batch of the dropped caller may still
        // be writing pages, which the others pass.
        let written = async {
            while p.oldest_modification() < Some(starts[4]) {
                p.preflush(starts[4], true).await.unwrap();
            }
        };
        tokio::time::timeout(long, written).await.expect("never written");
        F::quiescent(&p).await;
    }
}

/// A shutdown waits for the batch of a preflush, whether or not it writes
/// all pages. After it has begun, no other batch does.
pub(crate) async fn a_shutdown_meets_a_preflush<F: PoolFactory>() {
    for mode in [ShutdownFlush::NoFlush, ShutdownFlush::Normal] {
        let env = Env::new();
        let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
        let gate = next_write(&env);
        at_once(p.preflush(starts[1], false)).unwrap();
        gate.reached.notified().await;
        let mut end = Box::pin(p.shutdown(mode));
        let early = tokio::time::timeout(Duration::from_millis(20), &mut end);
        assert!(early.await.is_err(), "a page is still being written");
        gate.open.notify_one();
        let end = tokio::time::timeout(Duration::from_secs(20), end).await;
        end.expect("the shutdown hangs").unwrap();
        let left = if mode == ShutdownFlush::NoFlush { 8 } else { 0 };
        assert_eq!(p.stats().pages_dirty, left);
        at_once(p.preflush(Lsn::MAX, false)).unwrap();
        p.wait_io_idle().await;
        assert_eq!(p.stats().pages_dirty, left);
        F::quiescent(&p).await;
    }
}

/// The pool is dropped while the batch of a preflush is written.
pub(crate) async fn a_pool_ends_before_its_preflush<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    let gate = next_write(&env);
    at_once(p.preflush(starts[1], false)).unwrap();
    gate.reached.notified().await;
    drop(p);
    gate.open.notify_one();
    let written = async {
        while counter(&env.disk_page(SPACE, 0).await) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let written = tokio::time::timeout(Duration::from_secs(20), written);
    written.await.expect("the write never ends");
    assert!(!env.fil.has_failed());
}

/// A preflush fails in the background. If the disk is only full, the next one
/// tries again, and nobody gets an error who doesn't write himself. After any
/// other error nothing is written any more, and everybody gets one.
pub(crate) async fn a_preflush_fails<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    env.io.fail_writes.store(true, Ordering::SeqCst);
    at_once(p.preflush(starts[1], false)).unwrap();
    p.wait_io_idle().await;
    for _ in 0..3 {
        at_once(p.preflush(starts[1], false)).unwrap();
        p.wait_io_idle().await;
    }
    let r = p.preflush(starts[1], true).await;
    assert_eq!(r, Err(DbErr::OutOfFileSpace));
    assert_eq!(p.stats().pages_dirty, 16);
    assert!(!env.fil.has_failed());
    env.io.fail_writes.store(false, Ordering::SeqCst);
    at_once(p.preflush(starts[1], false)).unwrap();
    p.wait_io_idle().await;
    assert_eq!(p.stats().pages_dirty, 8);

    env.io.torn_by_error.store(true, Ordering::SeqCst);
    let page_9 = 9 * UNIV_PAGE_SIZE as u64;
    env.io.tear_writes_at.lock().push(page_9);
    at_once(p.preflush(starts[9], false)).unwrap();
    p.wait_io_idle().await;
    assert!(env.fil.has_failed());
    for sync in [false, false, true, false] {
        let r = p.preflush(starts[9], sync).await;
        assert_eq!(r, Err(DbErr::IoError));
    }
    assert_eq!(p.stats().pages_dirty, 8);
    F::quiescent(&p).await;
}

/// The batch of a preflush panics before it writes. The next one writes its
/// pages.
pub(crate) async fn a_preflush_panics<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    let mut g = get(&p, 1, LatchMode::Exclusive).await.unwrap().into_write();
    let (s, e) = env.lsn();
    // The log doesn't have this yet, and panics.
    p.note_modification(&mut g, s, e + 100);
    drop(g);
    at_once(p.preflush(Lsn::MAX, false)).unwrap();
    p.wait_io_idle().await;
    env.lsn();
    at_once(p.preflush(Lsn::MAX, false)).unwrap();
    p.wait_io_idle().await;
    assert_eq!(p.stats().pages_dirty, 0);
    F::quiescent(&p).await;
}

/// The batch of a preflush panics while it writes. Nobody knows which pages
/// are whole, so nothing is written any more, and everybody gets an error.
pub(crate) async fn a_preflush_panics_in_a_write<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    env.io.panic_in_write.store(true, Ordering::SeqCst);
    at_once(p.preflush(starts[1], false)).unwrap();
    let wait = p.preflush(starts[1], true);
    let r = tokio::time::timeout(Duration::from_secs(20), wait).await;
    assert_eq!(r.expect("the waiter hangs"), Err(DbErr::IoError));
    assert!(env.fil.has_failed());
    let r = at_once(p.preflush(starts[1], false));
    assert_eq!(r, Err(DbErr::IoError));
    assert_eq!(p.stats().pages_dirty, 16);
    F::quiescent(&p).await;
}

/// The runtime ends before the batch of a preflush does. Nobody waits for
/// that batch for ever.
pub(crate) async fn the_runtime_of_a_preflush_ends<F: PoolFactory>() {
    let env = Env::new();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut deps = env.deps();
    deps.runtime = TokioRuntime::new(rt.handle().clone());
    let (p, starts) = pool_to_preflush::<F>(&env, deps).await;
    let gate = next_write(&env);
    at_once(p.preflush(starts[1], false)).unwrap();
    gate.reached.notified().await;
    let wait = tokio::time::timeout(
        Duration::from_secs(20),
        p.preflush(starts[1], true),
    );
    let (r, ()) = tokio::join!(wait, async { rt.shutdown_background() });
    assert_eq!(r.expect("waits for ever"), Err(DbErr::IoError));
    // Nobody knows which pages are whole.
    assert!(env.fil.has_failed());
    let r = at_once(p.preflush(starts[1], false));
    assert_eq!(r, Err(DbErr::IoError));
    let wait = tokio::time::timeout(
        Duration::from_secs(20),
        p.preflush(starts[1], true),
    );
    assert_eq!(wait.await.expect("waits for ever"), Err(DbErr::IoError));
    F::quiescent(&p).await;
}

/// A table is dropped while the batch of a preflush writes its pages.
pub(crate) async fn a_drop_meets_a_preflush<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    let gate = next_write(&env);
    at_once(p.preflush(starts[1], false)).unwrap();
    gate.reached.notified().await;
    env.fil.start_delete(SPACE);
    let mut end = Box::pin(p.drop_space(SPACE));
    let early = tokio::time::timeout(Duration::from_millis(20), &mut end);
    assert!(early.await.is_err(), "a page is still being written");
    gate.open.notify_one();
    let end = tokio::time::timeout(Duration::from_secs(20), end).await;
    end.expect("the drop hangs").unwrap();
    p.wait_io_idle().await;
    assert_eq!(p.stats().pages_free, 32);
    // No statement gets an error for it.
    at_once(p.preflush(Lsn::MAX, false)).unwrap();
    F::quiescent(&p).await;
}

/// A batch of a preflush fails because the disk is full for a
/// moment. Then every page is written by somebody else. A later preflush has
/// no reason to fail.
pub(crate) async fn an_old_error_of_a_preflush_is_forgotten<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    env.io.fail_writes.store(true, Ordering::SeqCst);
    at_once(p.preflush(starts[1], false)).unwrap();
    p.wait_io_idle().await;
    env.io.fail_writes.store(false, Ordering::SeqCst);
    p.preflush(Lsn::MAX, true).await.unwrap();
    assert_eq!(p.stats().pages_dirty, 0);
    bump(&env, &p, 20).await.unwrap();
    let r = at_once(p.preflush(Lsn::MAX, false));
    F::quiescent(&p).await;
    assert_eq!(r, Ok(true), "all pages were written since that error");
}

/// Whoever waits for a batch that fails, or that panics, or
/// has latched one of its pages, goes on.
pub(crate) async fn a_waiter_meets_a_bad_preflush<F: PoolFactory>() {
    let long = Duration::from_secs(20);
    // Page 1 can't be written while page 0 still is.
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    let page_1 = UNIV_PAGE_SIZE as u64;
    env.io.tear_writes_at.lock().push(page_1);
    let gate = Arc::new(WriteGate::default());
    env.io.gate_writes_at.lock().insert(0, gate.clone());
    at_once(p.preflush(starts[1], false)).unwrap();
    gate.reached.notified().await;
    let held = get(&p, 5, LatchMode::Exclusive).await.unwrap();
    // As the log does.
    let mut wait = Box::pin(async {
        while !p.preflush(starts[7], true).await.unwrap() {}
    });
    let early = tokio::time::timeout(Duration::from_millis(20), &mut wait);
    assert!(early.await.is_err(), "page 0 is still being written");
    assert_eq!(p.oldest_modification(), Some(starts[0]));
    env.io.tear_writes_at.lock().clear();
    env.io.gate_writes_at.lock().clear();
    gate.open.notify_one();
    let r = tokio::time::timeout(long, wait).await;
    r.expect("the waiter hangs");
    assert_eq!(p.oldest_modification(), Some(starts[5]));
    // Only the page that the caller itself has latched is left.
    for _ in 0..3 {
        let r = tokio::time::timeout(long, p.preflush(starts[6], true)).await;
        r.expect("the waiter hangs").unwrap();
    }
    drop(held);
    F::quiescent(&p).await;

    // The log panics while somebody waits for the batch.
    let env = Env::new();
    let wal = Arc::new(PanicsLate::default());
    let mut deps = env.deps();
    deps.wal = wal.clone();
    let (p, starts) = pool_to_preflush::<F>(&env, deps).await;
    at_once(p.preflush(starts[1], false)).unwrap();
    wal.reached.notified().await;
    let mut wait = Box::pin(p.preflush(starts[1], true));
    let early = tokio::time::timeout(Duration::from_millis(20), &mut wait);
    assert!(early.await.is_err(), "the batch waits for the log");
    wal.open.notify_one();
    let r = tokio::time::timeout(long, wait).await;
    r.expect("the waiter hangs").unwrap();
    assert_eq!(p.oldest_modification(), Some(starts[8]));
    F::quiescent(&p).await;
}

/// Holds all frames of the pool except 10, so evictions soon come back to
/// those. The pages `0..n_dirty` are changed.
async fn pool_with_passed<F: PoolFactory>(
    env: &Env,
    p: &F::P,
    n_dirty: u32,
) -> Vec<PageGuard<'static>> {
    let mut held = Vec::new();
    let n_held = p.stats().pages_total as u32 - 10;
    for n in 90..90 + n_held {
        let g = p.get_owned(pid(n), LatchMode::Shared, GetMode::Always);
        held.push(g.await.unwrap().unwrap());
    }
    for n in 0..n_dirty {
        bump(env, p, n).await.unwrap();
    }
    held
}

fn passed_cfg() -> BufPoolConfig {
    // With the list, a page that is changed again stays where it is.
    BufPoolConfig { lru_old_threshold_ms: 1_000_000, ..cfg(64) }
}

/// Reads other pages, one after the other, until `n` have been evicted.
async fn evict_some<P: BufferPool>(p: &P, next: &mut u32, n: u64) {
    let end = p.stats().pages_evicted + n;
    while p.stats().pages_evicted < end {
        *next = if *next < 250 { *next + 1 } else { 160 };
        drop(get(p, *next, LatchMode::Shared).await.unwrap());
    }
}

/// Runs `test` with the mistake `bug`, and expects that it fails with
/// `message`.
async fn finds_bug(bug: Plant, message: &str, test: impl Future<Output = ()>) {
    plant(Some(bug));
    finds(message, test).await;
    plant(None);
}

const NOT_WRITTEN: &str = "unused pages stay";
const WRITTEN_SOON: &str = "written too soon";
const USED_WRITTEN: &str = "a page in use is written";
const TWO_BATCHES: &str = "two batches at once";

/// Changed pages that nobody uses are written in the background once
/// evictions have passed them for a while, although there are always enough
/// clean ones. Then they can go.
pub(crate) async fn unused_changed_pages_go<F: PoolFactory>() {
    passed_pages_go::<F>().await;
    let bug = Plant::PassedNotWritten;
    finds_bug(bug, NOT_WRITTEN, passed_pages_go::<F>()).await;
    let bug = Plant::PassedWrittenSoon;
    finds_bug(bug, WRITTEN_SOON, passed_pages_go::<F>()).await;
}

async fn passed_pages_go<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, passed_cfg(), env.deps());
    let held = pool_with_passed::<F>(&env, &p, 4).await;
    let mut next = 160;
    evict_some(&p, &mut next, 24).await;
    p.wait_io_idle().await;
    assert_eq!(p.stats().pages_dirty, 4, "{WRITTEN_SOON}");
    evict_some(&p, &mut next, 80).await;
    p.wait_io_idle().await;
    assert_eq!(p.stats().pages_dirty, 0, "{NOT_WRITTEN}");
    // On a slow disk, the write only ends after those evictions.
    evict_some(&p, &mut next, 80).await;
    assert_eq!(n_resident(&p, 0..4), 0, "{NOT_WRITTEN}");
    for n in 0..4 {
        assert_eq!(counter(&env.disk_page(SPACE, n).await), 1);
    }
    drop(held);
    F::quiescent(&p).await;
}

/// A page that is changed now and then isn't written, although evictions pass
/// it in between.
pub(crate) async fn a_page_in_use_is_not_written<F: PoolFactory>() {
    a_page_is_changed_again::<F>().await;
    let bug = Plant::PassedAlthoughUsed;
    finds_bug(bug, USED_WRITTEN, a_page_is_changed_again::<F>()).await;
}

async fn a_page_is_changed_again<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, passed_cfg(), env.deps());
    let held = pool_with_passed::<F>(&env, &p, 1).await;
    let mut next = 160;
    for _ in 0..10 {
        evict_some(&p, &mut next, 20).await;
        p.wait_io_idle().await;
        bump(&env, &p, 0).await.unwrap();
    }
    assert_eq!(p.stats().pages_written, 0, "{USED_WRITTEN}");
    drop(held);
    F::quiescent(&p).await;
}

/// There is one batch of such pages at a time. The next one can begin when it
/// has ended.
pub(crate) async fn one_batch_of_passed_pages<F: PoolFactory>() {
    passed_pages_wait::<F>().await;
    let bug = Plant::PassedWithoutLimit;
    finds_bug(bug, TWO_BATCHES, passed_pages_wait::<F>()).await;
}

/// Evicts pages until the first batch of passed pages is held back.
async fn passed_batch_begins<P: BufferPool>(
    env: &Env,
    p: &P,
    next: &mut u32,
) -> Arc<WriteGate> {
    let gate = next_write(env);
    evict_some(p, next, 80).await;
    let reached = gate.reached.notified();
    let reached = tokio::time::timeout(Duration::from_secs(20), reached);
    reached.await.expect(NOT_WRITTEN);
    gate
}

async fn passed_pages_wait<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, passed_cfg(), env.deps());
    let held = pool_with_passed::<F>(&env, &p, 1).await;
    let mut next = 160;
    let gate = passed_batch_begins(&env, &p, &mut next).await;
    bump(&env, &p, 1).await.unwrap();
    evict_some(&p, &mut next, 100).await;
    // Every batch asks for the log once.
    assert_eq!(env.wal.calls.load(Ordering::SeqCst), 1, "{TWO_BATCHES}");
    assert_eq!(p.stats().pages_dirty, 2, "{TWO_BATCHES}");
    gate.open.notify_one();
    p.wait_io_idle().await;
    evict_some(&p, &mut next, 80).await;
    p.wait_io_idle().await;
    assert_eq!(p.stats().pages_dirty, 0);
    drop(held);
    F::quiescent(&p).await;
}

/// A shutdown and a shrink wait for the batch of passed pages.
pub(crate) async fn others_wait_for_passed_pages<F: PoolFactory>() {
    let long = Duration::from_secs(20);
    for shrinks in [false, true] {
        if shrinks && !F::RESIZES {
            continue;
        }
        let env = Env::new();
        let c = BufPoolConfig {
            lru_old_threshold_ms: 1_000_000,
            min_frames: 64,
            ..cfg(74)
        };
        let p = F::make(&env, c, env.deps());
        let held = pool_with_passed::<F>(&env, &p, 4).await;
        let gate = passed_batch_begins(&env, &p, &mut 160).await;
        // A shrink needs all the frames that aren't held.
        let held = shrinks.then_some(held);
        let mut end = Box::pin(async {
            if shrinks {
                p.resize(64).await.unwrap();
            } else {
                p.shutdown(ShutdownFlush::NoFlush).await.unwrap();
            }
        });
        let early = tokio::time::timeout(Duration::from_millis(20), &mut end);
        assert!(early.await.is_err(), "a page is still being written");
        gate.open.notify_one();
        tokio::time::timeout(long, end).await.expect("waits for ever");
        drop(held);
        F::quiescent(&p).await;
    }
}

/// Passed pages can't be written. If the disk is only full, they are tried
/// again. After any other error, nothing is written any more. Reads go on in
/// both cases.
pub(crate) async fn passed_pages_cannot_be_written<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, passed_cfg(), env.deps());
    let held = pool_with_passed::<F>(&env, &p, 4).await;
    let mut next = 160;
    let calls = || env.wal.calls.load(Ordering::SeqCst);
    env.io.fail_writes.store(true, Ordering::SeqCst);
    evict_some(&p, &mut next, 100).await;
    p.wait_io_idle().await;
    assert!(calls() > 0, "{NOT_WRITTEN}");
    assert_eq!(p.stats().pages_dirty, 4);
    assert!(!env.fil.has_failed());
    env.io.fail_writes.store(false, Ordering::SeqCst);
    evict_some(&p, &mut next, 40).await;
    p.wait_io_idle().await;
    assert_eq!(p.stats().pages_dirty, 0);

    bump(&env, &p, 0).await.unwrap();
    env.io.torn_by_error.store(true, Ordering::SeqCst);
    env.io.tear_writes_at.lock().push(0);
    evict_some(&p, &mut next, 100).await;
    p.wait_io_idle().await;
    assert!(env.fil.has_failed());
    let before = calls();
    evict_some(&p, &mut next, 100).await;
    p.wait_io_idle().await;
    assert_eq!(calls(), before, "nothing can be written");
    assert_eq!(p.stats().pages_dirty, 1);
    drop(held);
    F::quiescent(&p).await;
}

/// The first flush waits until it is told to panic.
#[derive(Debug, Default)]
struct PanicsLate {
    calls: AtomicUsize,
    reached: Notify,
    open: Notify,
}

impl WalFlush for PanicsLate {
    fn flush_up_to(&self, _: Lsn) -> BoxFuture<'_, Result<(), DbErr>> {
        Box::pin(async {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.reached.notify_one();
                self.open.notified().await;
                panic!("planned");
            }
            Ok(())
        })
    }

    fn flushed_lsn(&self) -> Lsn {
        Lsn::MAX
    }
}

/// A page that is being written, or whose write has failed,
/// is still the oldest one for a checkpoint.
pub(crate) async fn a_checkpoint_sees_a_page_being_written<F: PoolFactory>() {
    let env = Env::new();
    let (p, starts) = pool_to_preflush::<F>(&env, env.deps()).await;
    let gate = next_write(&env);
    at_once(p.preflush(starts[1], false)).unwrap();
    gate.reached.notified().await;
    assert_eq!(p.oldest_modification(), Some(starts[0]));
    gate.open.notify_one();
    p.wait_io_idle().await;
    assert_eq!(p.oldest_modification(), Some(starts[8]));
    env.io.torn_by_error.store(true, Ordering::SeqCst);
    let page_10 = 10 * UNIV_PAGE_SIZE as u64;
    env.io.tear_writes_at.lock().push(page_10);
    at_once(p.preflush(starts[9], false)).unwrap();
    p.wait_io_idle().await;
    assert_eq!(p.oldest_modification(), Some(starts[8]));
    F::quiescent(&p).await;
}

/// A shutdown meets a read, a write of the flusher and a guard that outlives
/// it, and another one a page that is being changed (trees E8).
pub(crate) async fn a_shutdown_waits_for_everybody<F: PoolFactory>() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.background_flusher = true;
    let c = BufPoolConfig {
        flush_interval: Duration::from_millis(1),
        max_dirty_pct: 0,
        ..cfg(16)
    };
    let p = F::make(&env, c, deps);
    let owned = p.get_owned(pid(1), LatchMode::Shared, GetMode::Always);
    let owned = owned.await.unwrap().unwrap();
    let gate = Arc::new(WriteGate::default());
    *env.io.write_gate.lock() = Some(gate.clone());
    bump(&env, &p, 3).await.unwrap();
    gate.reached.notified().await;
    env.io.read_delay_us.store(50_000, Ordering::SeqCst);
    p.prefetch(&[pid(30)]);
    let ended = AtomicBool::new(false);
    let end = async {
        p.shutdown(ShutdownFlush::Normal).await.unwrap();
        ended.store(true, Ordering::SeqCst);
    };
    tokio::join!(end, async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!ended.load(Ordering::SeqCst), "the flusher still writes");
        gate.open.notify_one();
    });
    assert_eq!(p.stats().reads, 3, "a read has not ended");
    assert_eq!(counter(&env.disk_page(SPACE, 3).await), 1);

    let mut g = get(&p, 2, LatchMode::Exclusive).await.unwrap().into_write();
    ended.store(false, Ordering::SeqCst);
    let end = async {
        p.shutdown(ShutdownFlush::Normal).await.unwrap();
        ended.store(true, Ordering::SeqCst);
    };
    g.as_mut()[COUNTER + 7] = 1;
    let (s, e) = env.lsn();
    p.note_modification(&mut g, s, e);
    tokio::join!(end, async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!ended.load(Ordering::SeqCst), "a page is not written");
        drop(g);
    });
    assert_eq!(counter(&env.disk_page(SPACE, 2).await), 1);
    assert_eq!(payload(owned.as_ref()), 1 ^ 0xA5A5_0000);
    drop(owned);
    F::quiescent(&p).await;
}

/// All pages have changes and can't be written, so there is no room for
/// another one. Its reader gets an error, and no change is lost (trees C11).
pub(crate) async fn a_victim_cannot_be_written<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(4), env.deps());
    for n in 0..4 {
        bump(&env, &p, n).await.unwrap();
    }
    env.io.fail_writes.store(true, Ordering::SeqCst);
    let r = get(&p, 50, LatchMode::Shared).await.map(drop);
    let e = r.unwrap_err();
    assert!(matches!(e, DbErr::IoError | DbErr::OutOfFileSpace), "{e:?}");
    // Those in the pool can still be used.
    for n in 0..4 {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(counter(g.as_ref()), 1);
    }
    assert_eq!(p.stats().pages_dirty, 4);
    F::quiescent(&p).await;
    env.io.fail_writes.store(false, Ordering::SeqCst);
    drop(get(&p, 50, LatchMode::Shared).await.unwrap());
    p.flush_all().await.unwrap();
    for n in 0..4 {
        assert_eq!(counter(&env.disk_page(SPACE, n).await), 1);
    }
    F::quiescent(&p).await;
}

/// Pages with changes can't be written, and more than a batch of them would be
/// evicted before the clean ones. Pages are still read, in place of the clean
/// ones. Once a write has failed for good, nobody tries to write.
pub(crate) async fn reads_go_on_after_a_failed_write<F: PoolFactory>() {
    for (full, failed_before) in [(true, false), (false, false), (false, true)]
    {
        let env = Env::new();
        let c = BufPoolConfig { flush_batch: 4, ..cfg(32) };
        let p = F::make(&env, c, env.deps());
        for n in 0..28 {
            bump(&env, &p, n).await.unwrap();
        }
        for n in 28..32 {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        }
        env.io.fail_writes.store(full, Ordering::SeqCst);
        env.io.torn_by_error.store(true, Ordering::SeqCst);
        let offsets = (0..32).map(|n| n * UNIV_PAGE_SIZE as u64);
        env.io.tear_writes_at.lock().extend(offsets);
        if failed_before {
            env.fil.fail();
        }
        for n in 32..48 {
            let g = get(&p, n, LatchMode::Shared).await.unwrap();
            assert_eq!(payload(g.as_ref()), n ^ 0xA5A5_0000);
        }
        assert_eq!(p.stats().pages_dirty, 28);
        assert_eq!(env.fil.has_failed(), !full);
        // Each write asks for the log first.
        let tries = env.wal.calls.load(Ordering::SeqCst);
        match (full, failed_before) {
            (true, _) => assert!(tries > 0),
            (_, before) => assert_eq!(tries, usize::from(!before)),
        }
        // Without clean pages there is no room.
        for n in (28..48).filter(|&n| p.peek(pid(n))).collect::<Vec<_>>() {
            bump(&env, &p, n).await.unwrap();
        }
        let r = get(&p, 50, LatchMode::Shared).await.map(drop);
        let e = if full { DbErr::OutOfFileSpace } else { DbErr::IoError };
        assert_eq!(r, Err(e));
        F::quiescent(&p).await;
    }
}

pub(crate) async fn drop_space_discards_pages<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    for n in 0..5 {
        bump(&env, &p, n).await.unwrap();
    }
    drop(get(&p, 6, LatchMode::Shared).await.unwrap());
    assert_eq!(p.stats().pages_dirty, 5);
    p.drop_space(SPACE).await.unwrap();
    assert_eq!(p.stats().pages_dirty, 0);
    for n in 0..7 {
        assert!(!p.peek(pid(n)));
    }
    assert_eq!(env.disk_page(SPACE, 1).await, initial_page(1).to_vec());
    // The file still has the page, without the changes just discarded: once
    // the space is being deleted a reader must not load it again.
    env.fil.start_delete(SPACE);
    assert_eq!(
        get(&p, 1, LatchMode::Shared).await.err(),
        Some(DbErr::TablespaceDeleted)
    );
    p.space_added(SPACE + 1, 10).unwrap();
    p.space_extended(SPACE + 1, 20).unwrap();
    F::quiescent(&p).await;
}

/// Dropping a tablespace panics at its first or last page with changes. Whoever
/// drops it again doesn't wait for a latch that is left.
pub(crate) async fn a_drop_goes_on_after_a_panic<F: PoolFactory>() {
    for at in [1, 5] {
        let env = Env::new();
        let p = F::make(&env, cfg(16), env.deps());
        for n in 0..5 {
            bump(&env, &p, n).await.unwrap();
        }
        let events = Recorder::default();
        let _listening = events.listen();
        let mut n = 0;
        let _ = events.pause_at(move |_: &PageDropped| {
            n += 1;
            assert_ne!(n, at, "on purpose");
            false
        });
        let mut call = Box::pin(p.drop_space(SPACE));
        let r = std::future::poll_fn(|cx| {
            let poll = AssertUnwindSafe(|| call.as_mut().poll(cx));
            match catch_unwind(poll) {
                Ok(r) => r.map(|_| false),
                Err(_) => Poll::Ready(true),
            }
        });
        assert!(r.await, "page {at}: no panic");
        drop(call);
        let again =
            tokio::time::timeout(Duration::from_secs(10), p.drop_space(SPACE));
        again.await.expect("it waits for a latch").unwrap();
        assert_eq!(p.stats().pages_dirty, 0);
        assert!((0..5).all(|n| !p.peek(pid(n))));
        F::quiescent(&p).await;
    }
}

/// A tablespace is dropped while pages of it are read ahead (tables A10). None
/// of them is left, and nothing of the pool is lost.
pub(crate) async fn a_drop_meets_read_ahead<F: PoolFactory>() {
    for _ in 0..200 {
        let env = Env::with_pages(20);
        let p = Arc::new(F::make(&env, cfg(512), env.deps()));
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|i| {
                let (p, stop) = (p.clone(), stop.clone());
                tokio::spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
                        p.prefetch(&[pid(i), pid(i + 4), pid(i + 8)]);
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_micros(200)).await;
        env.fil.start_delete(SPACE);
        p.drop_space(SPACE).await.unwrap();
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.await.unwrap();
        }
        let idle = tokio::time::timeout(Duration::from_secs(10), async {
            F::quiescent(&p).await;
        });
        idle.await.expect("a read of the dropped space never ends");
        assert!((0..12).all(|n| !p.peek(pid(n))));
        assert_eq!(p.stats().pages_free, 512);
    }
}

// ---------------------------------------------------------------------
// Doublewrite
// ---------------------------------------------------------------------

pub(crate) async fn doublewrite_area_and_restore<F: PoolFactory>() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = F::make(&env, cfg(32), deps);
    for n in 0..10 {
        bump(&env, &p, n).await.unwrap();
    }
    let r = p.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
    assert_eq!(r.pages_written, 10);
    assert_eq!(r.dblwr_pages, 10);
    assert_eq!(r.dblwr_writes, 1);
    assert_eq!(p.stats().dblwr_pages_written, 10);
    // The block holds the stamped images, in batch order (flush-list
    // order = page order here), identical to the home pages.
    let mut seen = Vec::new();
    for i in 0..10 {
        let copy = env.disk_page(0, 64 + i).await;
        let home_no = be32(&copy, FIL_PAGE_OFFSET);
        assert_eq!(be32(&copy, FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID), SPACE);
        assert_eq!(copy, env.disk_page(SPACE, home_no).await);
        seen.push(home_no);
    }
    seen.sort();
    assert_eq!(seen, (0..10).collect::<Vec<_>>());
    // Tear a home page (half written), then restore.
    let mut torn = env.disk_page(SPACE, 3).await;
    torn[8192..].copy_from_slice(&initial_page(3)[8192..]);
    torn[UNIV_PAGE_SIZE - 4..].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    env.put_disk_page(3, &torn).await;
    let d = crate::buf::pool::dblwr::DoubleWrite::new(64, 128);
    assert_eq!(d.restore(&env.fil, true).await.unwrap(), 1);
    let fixed = env.disk_page(SPACE, 3).await;
    assert_eq!(counter(&fixed), 1);
    assert!(
        crate::buf::buf0checksum::buf_page_check(
            fixed.as_slice().try_into().unwrap(),
            true
        )
        .is_ok()
    );
    // Restore is idempotent.
    assert_eq!(d.restore(&env.fil, true).await.unwrap(), 0);
    F::quiescent(&p).await;
}

/// The disk is full, and a page that was there before is torn. Its copy stays
/// in the doublewrite buffer until the page is whole again, also if batches
/// without the page come. A newer version is not replaced by the copy.
pub(crate) async fn doublewrite_keeps_a_torn_page<F: PoolFactory>() {
    const TORN: u32 = 3;
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = F::make(&env, cfg(32), deps);
    let flush = || p.flush_list_up_to(Lsn::MAX, usize::MAX);
    bump(&env, &p, TORN).await.unwrap();
    flush().await.unwrap();
    bump(&env, &p, TORN).await.unwrap();
    let offset = u64::from(TORN) * UNIV_PAGE_SIZE as u64;
    *env.io.tear_writes_at.lock() = vec![offset];
    assert_eq!(flush().await.unwrap_err(), DbErr::OutOfFileSpace);
    // Batches leave out a page that is latched.
    let g = get(&p, TORN, LatchMode::Exclusive).await.unwrap();
    for n in 10..14 {
        bump(&env, &p, n).await.unwrap();
        assert_eq!(flush().await.unwrap_err(), DbErr::OutOfFileSpace);
    }
    drop(g);
    // What a start after a power failure would do.
    let d = crate::buf::pool::dblwr::DoubleWrite::new(64, 128);
    env.io.tear_writes_at.lock().clear();
    let torn = env.disk_page(SPACE, TORN).await;
    assert_eq!(d.restore(&env.fil, true).await.unwrap(), 1);
    assert_eq!(counter(&env.disk_page(SPACE, TORN).await), 2);
    env.put_disk_page(TORN, &torn).await;
    // There is space again, and the page has changed.
    bump(&env, &p, TORN).await.unwrap();
    flush().await.unwrap();
    bump(&env, &p, 20).await.unwrap();
    flush().await.unwrap();
    assert_eq!(counter(&env.disk_page(SPACE, TORN).await), 3);
    assert_eq!(d.restore(&env.fil, true).await.unwrap(), 0);
    F::quiescent(&p).await;
}

/// Several pages of one batch are torn. Each keeps its copy until all are
/// whole again, also when there is space for some of them, and a start restores
/// all that are torn. The other pages of the batch are written all the same.
pub(crate) async fn doublewrite_keeps_all_torn_pages<F: PoolFactory>() {
    // No neighbours, so each has a write of its own.
    const PAGES: [u32; 6] = [3, 5, 7, 9, 11, 13];
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = F::make(&env, cfg(32), deps);
    let flush = || p.flush_list_up_to(Lsn::MAX, usize::MAX);
    let tear = |pages: &[u32]| {
        let at = pages.iter().map(|&n| u64::from(n) * UNIV_PAGE_SIZE as u64);
        *env.io.tear_writes_at.lock() = at.collect();
    };
    let counter_on_disk =
        async |n| counter(&env.disk_page(SPACE, n).await[..]);
    for n in PAGES {
        bump(&env, &p, n).await.unwrap();
    }
    flush().await.unwrap();
    for n in PAGES {
        bump(&env, &p, n).await.unwrap();
    }
    tear(&[5, 7, 11]);
    assert_eq!(flush().await.unwrap_err(), DbErr::OutOfFileSpace);
    for n in [3, 9, 13] {
        assert_eq!(counter_on_disk(n).await, 2, "page {n}");
    }
    // Batches leave out pages that are latched. Now there is space for one.
    let mut latched = Vec::new();
    for n in PAGES {
        latched.push(get(&p, n, LatchMode::Exclusive).await.unwrap());
    }
    tear(&[7, 11]);
    for n in [20, 22, 24, 26] {
        bump(&env, &p, n).await.unwrap();
        assert_eq!(flush().await.unwrap_err(), DbErr::OutOfFileSpace);
    }
    drop(latched);
    // What a start after a power failure would do.
    let d = crate::buf::pool::dblwr::DoubleWrite::new(64, 128);
    tear(&[]);
    let torn = [env.disk_page(SPACE, 7).await, env.disk_page(SPACE, 11).await];
    assert_eq!(d.restore(&env.fil, true).await.unwrap(), 2);
    for n in PAGES {
        assert_eq!(counter_on_disk(n).await, 2, "page {n}");
    }
    for (n, page) in [7, 11].into_iter().zip(torn) {
        env.put_disk_page(n, &page).await;
    }
    // There is space again, and one of the pages has changed.
    bump(&env, &p, 7).await.unwrap();
    flush().await.unwrap();
    for n in PAGES {
        assert_eq!(counter_on_disk(n).await, 2 + u64::from(n == 7));
    }
    assert_eq!(d.restore(&env.fil, true).await.unwrap(), 0);
    F::quiescent(&p).await;
}

/// Neighbours are written together, in whatever order they have changed. If
/// such a write fails, any of its pages can be torn, so all of them stay
/// changed and keep their copies.
pub(crate) async fn neighbours_are_written_together<F: PoolFactory>() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = F::make(&env, cfg(32), deps);
    let flush = || p.flush_list_up_to(Lsn::MAX, usize::MAX);
    let writes = || {
        let mut writes = std::mem::take(&mut *env.io.table_writes.lock());
        writes.sort();
        let in_pages =
            |(at, len)| (at / UNIV_PAGE_SIZE as u64, len / UNIV_PAGE_SIZE);
        writes.into_iter().map(in_pages).collect::<Vec<_>>()
    };
    let counters = async || {
        let mut all = Vec::new();
        for n in 3..=9 {
            all.push(counter(&env.disk_page(SPACE, n).await));
        }
        all
    };
    let pages = [7, 4, 9, 3, 6, 5];
    for n in pages {
        bump(&env, &p, n).await.unwrap();
    }
    flush().await.unwrap();
    assert_eq!(writes(), [(3, 5), (9, 1)]);
    assert_eq!(counters().await, [1, 1, 1, 1, 1, 0, 1]);

    for n in pages {
        bump(&env, &p, n).await.unwrap();
    }
    *env.io.tear_writes_at.lock() = vec![5 * UNIV_PAGE_SIZE as u64];
    assert_eq!(flush().await.unwrap_err(), DbErr::OutOfFileSpace);
    assert_eq!(writes(), [(3, 5), (9, 1)]);
    assert_eq!(p.stats().pages_dirty, 6);
    // The disk has written the pages in another order, and not all of them.
    env.io.tear_writes_at.lock().clear();
    env.put_disk_page(3, initial_page(3).as_slice()).await;
    let mut torn = env.disk_page(SPACE, 7).await;
    torn[COUNTER] ^= 1;
    env.put_disk_page(7, &torn).await;
    // They are all repaired from their copies, before another batch takes the
    // place of these.
    let mut latched = Vec::new();
    for n in pages {
        latched.push(get(&p, n, LatchMode::Exclusive).await.unwrap());
    }
    bump(&env, &p, 20).await.unwrap();
    flush().await.unwrap();
    assert_eq!(counters().await, [2, 2, 2, 2, 2, 0, 2]);
    drop(latched);
    flush().await.unwrap();
    assert_eq!(p.stats().pages_dirty, 0);
    F::quiescent(&p).await;
}

/// Pages of a space with two files are written one by one: neighbours can be
/// in different files.
pub(crate) async fn neighbours_in_two_files<F: PoolFactory>() {
    let env = Env::new();
    let second = env.dir.path().join("t1b.ibd");
    let f = OsFile::create(&second, CreateMode::OsFileCreate).unwrap();
    f.set_size(8 * UNIV_PAGE_SIZE as u64).unwrap();
    assert!(env.fil.node_create(second.to_str().unwrap(), 8, SPACE, false));
    let p = F::make(&env, cfg(32), env.deps());
    for n in SPACE_PAGES - 2..SPACE_PAGES + 2 {
        let mut g = p.create(pid(n)).await.unwrap();
        let (start, end) = env.lsn();
        g.as_mut()[PAYLOAD..PAYLOAD + 4].copy_from_slice(&n.to_be_bytes());
        p.note_modification(&mut g, start, end);
    }
    p.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
    for n in SPACE_PAGES - 2..SPACE_PAGES + 2 {
        assert_eq!(payload(&env.disk_page(SPACE, n).await), n);
    }
    F::quiescent(&p).await;
}

/// The same, but the table is dropped. That doesn't stop the other batches.
pub(crate) async fn doublewrite_forgets_a_dropped_page<F: PoolFactory>() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = F::make(&env, cfg(32), deps);
    for n in [3, 4] {
        bump(&env, &p, n).await.unwrap();
    }
    *env.io.tear_writes_at.lock() =
        [3, 4].map(|n| n * UNIV_PAGE_SIZE as u64).to_vec();
    let r = p.flush_list_up_to(Lsn::MAX, usize::MAX).await;
    assert_eq!(r.unwrap_err(), DbErr::OutOfFileSpace);
    p.drop_space(SPACE).await.unwrap();
    env.fil.delete_tablespace(SPACE).await;
    let page = PageId { space_id: 0, page_no: 5 };
    let g = p.get(page, LatchMode::Exclusive, GetMode::Always).await;
    let mut g = g.unwrap().unwrap().into_write();
    let (start, end) = env.lsn();
    p.note_modification(&mut g, start, end);
    drop(g);
    let r = p.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
    assert_eq!(r.pages_written, 1);
    F::quiescent(&p).await;
}

pub(crate) async fn doublewrite_from_trx_sys_header<F: PoolFactory>() {
    use crate::{
        buf::pool::dblwr::DoubleWrite,
        trx::trx0sys::{
            TRX_SYS_DOUBLEWRITE, TRX_SYS_DOUBLEWRITE_BLOCK1,
            TRX_SYS_DOUBLEWRITE_BLOCK2, TRX_SYS_DOUBLEWRITE_MAGIC,
            TRX_SYS_DOUBLEWRITE_MAGIC_N, TRX_SYS_PAGE_NO,
        },
    };
    let env = Env::new();
    assert!(DoubleWrite::from_trx_sys(&env.fil).await.unwrap().is_none());
    let mut page = vec![0u8; UNIV_PAGE_SIZE];
    let h = TRX_SYS_DOUBLEWRITE;
    page[h + TRX_SYS_DOUBLEWRITE_MAGIC..h + TRX_SYS_DOUBLEWRITE_MAGIC + 4]
        .copy_from_slice(&TRX_SYS_DOUBLEWRITE_MAGIC_N.to_be_bytes());
    page[h + TRX_SYS_DOUBLEWRITE_BLOCK1..h + TRX_SYS_DOUBLEWRITE_BLOCK1 + 4]
        .copy_from_slice(&64u32.to_be_bytes());
    page[h + TRX_SYS_DOUBLEWRITE_BLOCK2..h + TRX_SYS_DOUBLEWRITE_BLOCK2 + 4]
        .copy_from_slice(&128u32.to_be_bytes());
    env.fil.write(0, TRX_SYS_PAGE_NO, 0, &page).await.unwrap();
    let d = DoubleWrite::from_trx_sys(&env.fil).await.unwrap().unwrap();
    assert_eq!(d.blocks(), [64, 128]);
    assert_eq!(d.slot_page_no(0), 64);
    assert_eq!(d.slot_page_no(64), 128);
    assert_eq!(d.slot_page_no(127), 191);
}

// ---------------------------------------------------------------------
// Concurrency and cancellation
// ---------------------------------------------------------------------

/// Many tasks, S/X mix, pool much smaller than the working set: X writers
/// bump a per-page counter. At the end every increment is on disk.
pub(crate) async fn stress_counters_survive_eviction<F: PoolFactory>() {
    let env = Env::new();
    let p = Arc::new(F::make(&env, cfg(8), env.deps()));
    let tasks = 24;
    let iters = 120;
    let pages = 20u32;
    let expected: Arc<Vec<AtomicU64>> =
        Arc::new((0..pages).map(|_| AtomicU64::new(0)).collect());
    let mut hs = Vec::new();
    for t in 0..tasks {
        let (p, wal, expected) =
            (p.clone(), env.wal.clone(), expected.clone());
        hs.push(tokio::spawn(async move {
            let mut rng = t as u64 * 2654435761 + 7;
            for _ in 0..iters {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let n = (rng % u64::from(pages)) as u32;
                if rng % 3 == 0 {
                    let mut g = p
                        .get(pid(n), LatchMode::Exclusive, GetMode::Always)
                        .await
                        .unwrap()
                        .unwrap()
                        .into_write();
                    let c = counter(g.as_ref()) + 1;
                    g.as_mut()[COUNTER..COUNTER + 8]
                        .copy_from_slice(&c.to_be_bytes());
                    let (s, e) = wal.lsn.alloc(10);
                    p.note_modification(&mut g, s, e);
                    expected[n as usize].fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await; // hold X across an await
                } else {
                    let g = p
                        .get(pid(n), LatchMode::Shared, GetMode::Always)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(payload(g.as_ref()), n ^ 0xA5A5_0000);
                    tokio::task::yield_now().await;
                }
                if rng % 17 == 0 {
                    p.flush_list_up_to(Lsn::MAX, 16).await.unwrap();
                }
            }
        }));
    }
    let all = async {
        for h in hs {
            h.await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(120), all)
        .await
        .expect("deadlock: stress did not finish");
    p.flush_all().await.unwrap();
    F::quiescent(&p).await;
    for n in 0..pages {
        assert_eq!(
            counter(&env.disk_page(SPACE, n).await),
            expected[n as usize].load(Ordering::SeqCst),
            "page {n}"
        );
    }
}

/// Every get/create/flush raced against a random timeout (cancellation
/// at every await point), with slow reads so misses are in flight.
pub(crate) async fn random_cancellation_leaves_pool_consistent<
    F: PoolFactory,
>() {
    let env = Env::new();
    env.io.read_delay_us.store(300, Ordering::SeqCst);
    let p = Arc::new(F::make(&env, cfg(8), env.deps()));
    let mut hs = Vec::new();
    for t in 0..16u64 {
        let (p, wal) = (p.clone(), env.wal.clone());
        hs.push(tokio::spawn(async move {
            let mut rng = t * 977 + 3;
            for _ in 0..60 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let n = (rng % 24) as u32;
                let budget = Duration::from_micros(rng % 700);
                let op = rng % 5;
                let p2 = p.clone();
                let wal2 = wal.clone();
                let fut = async move {
                    match op {
                        0 => {
                            let mut g = p2
                                .get(
                                    pid(n),
                                    LatchMode::Exclusive,
                                    GetMode::Always,
                                )
                                .await?
                                .unwrap()
                                .into_write();
                            g.as_mut()[COUNTER + 8] ^= 1;
                            let (s, e) = wal2.lsn.alloc(10);
                            p2.note_modification(&mut g, s, e);
                            tokio::task::yield_now().await;
                        }
                        1 => {
                            p2.flush_list_up_to(Lsn::MAX, 8).await?;
                        }
                        2 => {
                            let _ = p2
                                .get(
                                    pid(n),
                                    LatchMode::Shared,
                                    GetMode::IfInPool,
                                )
                                .await?;
                        }
                        _ => {
                            let g = p2
                                .get(
                                    pid(n),
                                    LatchMode::Shared,
                                    GetMode::Always,
                                )
                                .await?
                                .unwrap();
                            assert_eq!(payload(g.as_ref()), n ^ 0xA5A5_0000);
                            tokio::task::yield_now().await;
                        }
                    }
                    Ok::<(), DbErr>(())
                };
                if let Ok(r) = tokio::time::timeout(budget, fut).await {
                    r.unwrap();
                }
            }
        }));
    }
    tokio::time::timeout(Duration::from_secs(120), async {
        for h in hs {
            h.await.unwrap();
        }
    })
    .await
    .expect("deadlock under cancellation");
    p.flush_all().await.unwrap();
    F::quiescent(&p).await;
    // Everything still readable and correct afterwards.
    for n in 0..24 {
        let g = get(&*p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(payload(g.as_ref()), n ^ 0xA5A5_0000);
    }
    F::quiescent(&p).await;
}

/// A miss whose requester is cancelled while the read is in flight: the
/// detached read completes and the page becomes resident (no X leak).
pub(crate) async fn cancelled_miss_completes_in_background<F: PoolFactory>() {
    let env = Env::new();
    env.io.read_delay_us.store(30_000, Ordering::SeqCst);
    let p = F::make(&env, cfg(8), env.deps());
    let r = tokio::time::timeout(
        Duration::from_millis(5),
        p.get(pid(12), LatchMode::Exclusive, GetMode::Always),
    )
    .await;
    assert!(r.is_err(), "should have timed out mid-read");
    F::quiescent(&p).await; // waits for the detached read
    assert!(p.peek(pid(12)));
    let reads = env.io.raw_reads.load(Ordering::SeqCst);
    drop(get(&p, 12, LatchMode::Shared).await.unwrap());
    assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), reads);
}

pub(crate) async fn prefetch_reads_in_background<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(16), env.deps());
    p.prefetch(&[pid(40), pid(41), pid(42)]);
    F::quiescent(&p).await;
    let reads = env.io.raw_reads.load(Ordering::SeqCst);
    assert_eq!(reads, 3);
    for n in 40..43 {
        assert!(p.peek(pid(n)));
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(payload(g.as_ref()), n ^ 0xA5A5_0000);
    }
    assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), 3);
    F::quiescent(&p).await;
}

/// Pages are read ahead while a task reads one of them, and then without a
/// free frame (trees B8).
pub(crate) async fn prefetch_meets_a_miss<F: PoolFactory>() {
    let env = Env::new();
    env.io.read_delay_us.store(10_000, Ordering::SeqCst);
    let p = F::make(&env, cfg(6), env.deps());
    let ids = [pid(40), pid(41)];
    let (g, ()) = tokio::join!(get(&p, 40, LatchMode::Shared), async {
        assert!(p.peek(pid(40)));
        p.prefetch(&ids);
    });
    let g41 = get(&p, 41, LatchMode::Shared).await.unwrap();
    assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), 2);
    let g42 = get(&p, 42, LatchMode::Shared).await.unwrap();
    let g39 = get(&p, 39, LatchMode::Shared).await.unwrap();
    // Two frames are left, and one of them stays free.
    p.prefetch(&[pid(43), pid(44), pid(45)]);
    p.wait_io_idle().await;
    assert_eq!(env.io.raw_reads.load(Ordering::SeqCst), 5);
    assert!(p.peek(pid(43)) && !p.peek(pid(44)) && !p.peek(pid(45)));
    assert_eq!(p.stats().pages_free, 1);
    drop((g, g41, g42, g39));
    F::quiescent(&p).await;
}

pub(crate) async fn background_flusher_keeps_free_frames<F: PoolFactory>() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.background_flusher = true;
    let c = BufPoolConfig {
        flush_interval: Duration::from_millis(5),
        free_low_watermark: Some(4),
        max_dirty_pct: 10,
        ..cfg(16)
    };
    let p = F::make(&env, c, deps);
    for n in 0..16 {
        bump(&env, &p, n).await.unwrap();
    }
    let ok = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let st = p.stats();
            if st.pages_free >= 4 && st.pages_dirty * 100 <= 16 * 10 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(ok.is_ok(), "flusher did not run: {:?}", p.stats());
    p.shutdown(ShutdownFlush::Normal).await.unwrap();
    F::quiescent(&p).await;
}

/// With too many dirty pages, the flusher writes batch after batch without a
/// sleep, until there are few enough or a page can't be written.
pub(crate) async fn the_flusher_goes_on_over_the_limit<F: PoolFactory>() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.background_flusher = true;
    let c = BufPoolConfig {
        flush_interval: Duration::from_secs(3600),
        flush_batch: 2,
        free_low_watermark: Some(0),
        max_dirty_pct: 100,
        ..cfg(16)
    };
    let p = F::make(&env, c, deps);
    let until_dirty = async |n| {
        let few = async {
            while p.stats().pages_dirty > n {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let r = tokio::time::timeout(Duration::from_secs(10), few).await;
        assert!(r.is_ok(), "the flusher sleeps: {:?}", p.stats());
    };
    for n in 0..12 {
        bump(&env, &p, n).await.unwrap();
    }
    // This wakes it once.
    p.set_max_dirty_pages_pct(25);
    until_dirty(4).await;
    F::quiescent(&p).await;
    assert_eq!(p.stats().pages_dirty, 4);
    // The latched ones stay. It must not try again and again.
    let g = get(&p, 11, LatchMode::Exclusive).await.unwrap();
    p.set_max_dirty_pages_pct(1);
    until_dirty(1).await;
    drop(g);
    p.set_max_dirty_pages_pct(1);
    until_dirty(0).await;
    p.shutdown(ShutdownFlush::Normal).await.unwrap();
    F::quiescent(&p).await;
}

/// `lru_block_access_recency` (`buf_LRU_old_threshold_ms`): pages of a
/// scan, read once, stay old and are evicted before a working set that
/// keeps being used.
pub(crate) async fn lru_scan_keeps_the_working_set<F: PoolFactory>() {
    // (The heap-mock VM pool reserves 64 MiB of address space.)
    let env = Env::with_pages(1000);
    let c = BufPoolConfig { lru_old_threshold_ms: 60_000, ..cfg(520) };
    let p = F::make(&env, c, env.deps());
    let ws = 0..100u32;
    for _ in 0..3 {
        for n in ws.clone() {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        }
    }
    // Fill the pool, then scan; the working set is used along the way.
    for (i, n) in (100..1000u32).enumerate() {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
        if i % 100 == 99 {
            for w in ws.clone() {
                drop(get(&p, w, LatchMode::Shared).await.unwrap());
            }
        }
    }
    let kept = ws.clone().filter(|&n| p.peek(pid(n))).count();
    assert!(kept >= 95, "only {kept} of 100 working-set pages kept");
    let st = p.stats();
    assert!(st.pages_evicted >= 300, "{st:?}");
    assert!(st.pages_not_made_young > 0, "{st:?}");
    F::quiescent(&p).await;
}

/// `max_dirty_pages_pct` counts at once for a running pool.
pub(crate) async fn max_dirty_pages_pct_while_running<F: PoolFactory>() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.background_flusher = true;
    let c = BufPoolConfig {
        flush_interval: Duration::from_millis(5),
        free_low_watermark: Some(0),
        max_dirty_pct: 100,
        ..cfg(16)
    };
    let p = F::make(&env, c, deps);
    for n in 0..8 {
        bump(&env, &p, n).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(p.stats().pages_dirty, 8);
    p.set_max_dirty_pages_pct(10);
    let written = tokio::time::timeout(Duration::from_secs(10), async {
        while p.stats().pages_dirty > 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    written.await.expect("the flusher doesn't write");
    p.shutdown(ShutdownFlush::Normal).await.unwrap();
    F::quiescent(&p).await;
}

/// `lru_old_blocks_pct` and `lru_block_access_recency` count at once for a
/// running pool.
pub(crate) async fn lru_settings_while_running<F: PoolFactory>() {
    let env = Env::with_pages(1400);
    let p = F::make(&env, cfg(700), env.deps());
    let scan = async || {
        for n in 0..1400 {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        }
    };
    // The share of old pages in percent. An access to an old page that comes
    // too early for `lru_block_access_recency` is counted.
    let old_share = async || {
        let before = p.stats();
        for n in (0..1400).filter(|&n| p.peek(pid(n))) {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        }
        let old = p.stats().pages_not_made_young - before.pages_not_made_young;
        old * 100 / before.pages_data as u64
    };
    scan().await;
    assert_eq!(old_share().await, 0, "without lru_block_access_recency");
    p.set_lru_block_access_recency(600_000);
    for (pct, want) in [(95, 60..=100), (5, 1..=15), (95, 60..=100)] {
        assert_eq!(p.set_lru_old_blocks_pct(pct), pct);
        // Clock decides only about pages that are read from now on.
        scan().await;
        scan().await;
        let share = old_share().await;
        assert!(want.contains(&share), "{share} % are old with {pct}");
    }
    p.set_lru_block_access_recency(0);
    assert_eq!(old_share().await, 0, "without it again");
    F::quiescent(&p).await;
}

/// So many pages that are linked in their order.
async fn linked_pages(n_pages: u32) -> Env {
    let env = Env::with_pages(n_pages);
    for n in 0..n_pages {
        let mut p = initial_page(n);
        p[FIL_PAGE_PREV..FIL_PAGE_PREV + 4]
            .copy_from_slice(&n.wrapping_sub(1).to_be_bytes());
        p[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]
            .copy_from_slice(&(n + 1).to_be_bytes());
        buf_flush_init_for_writing(&mut p, 1000 + u64::from(n), true);
        env.put_disk_page(n, p.as_slice()).await;
    }
    env
}

/// Linear read-ahead (`buf_read_ahead_linear`): an ascending scan of a
/// chain of linked pages reads the next area in the background once it
/// has accessed a whole area in order. `ReadAhead::Tree` does that, too.
pub(crate) async fn linear_read_ahead_follows_a_scan<F: PoolFactory>() {
    for way in [ReadAhead::Linear, ReadAhead::Tree] {
        linear_read_ahead_with::<F>(way).await;
    }
}

async fn linear_read_ahead_with<F: PoolFactory>(way: ReadAhead) {
    let env = linked_pages(256).await;
    // 1024 frames: areas of 32 pages.
    let cfg = BufPoolConfig { read_ahead: way, ..cfg(1024) };
    let p = F::make(&env, cfg, env.deps());
    for n in 0..64u32 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
        if n == 31 {
            // Or the scan reads the first of the next pages itself.
            p.wait_io_idle().await;
        }
    }
    p.wait_io_idle().await;
    // Reads of 32..64 were requested by read-ahead after the first area;
    // the access to 63 requested 64..96.
    assert!((64..96).all(|n| p.peek(pid(n))));
    assert!(!p.peek(pid(96)));
    let st = p.stats();
    assert!(st.read_ahead_pages >= 64, "{st:?}");
    // A random access pattern reads nothing ahead.
    let before = p.stats().read_ahead_pages;
    for n in [200u32, 130, 250, 170, 140] {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    assert_eq!(p.stats().read_ahead_pages, before);
    F::quiescent(&p).await;
}

/// The counters of read-ahead: pages that nobody used before they were
/// evicted, but not those of a dropped space, nor those of `prefetch`.
/// `ReadAhead::Off` reads nothing ahead.
pub(crate) async fn read_ahead_is_counted<F: PoolFactory>() {
    let env = linked_pages(256).await;
    let scan = async |way, drops: bool| {
        let cfg = BufPoolConfig { read_ahead: way, ..cfg(1024) };
        let p = F::make(&env, cfg, env.deps());
        for n in 0..32u32 {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        }
        p.wait_io_idle().await;
        // One of the pages 32..64 is used.
        drop(get(&p, 40, LatchMode::Shared).await.unwrap());
        p.prefetch(&[pid(200), pid(201)]);
        p.wait_io_idle().await;
        if drops {
            p.drop_space(SPACE).await.unwrap();
        } else {
            p.ensure_free(1024).await.unwrap();
        }
        let st = p.stats();
        assert_eq!(st.pages_data, 0, "{st:?}");
        F::quiescent(&p).await;
        (st.read_ahead_pages, st.read_ahead_evicted)
    };
    assert_eq!(scan(ReadAhead::Linear, false).await, (32, 31));
    assert_eq!(scan(ReadAhead::Linear, true).await, (32, 0));
    assert_eq!(scan(ReadAhead::Off, false).await, (0, 0));
}

/// A scan in a pool that is full, with clean or with dirty pages, still reads
/// most pages ahead. Tasks beside it that hold pages and need more get them.
pub(crate) async fn read_ahead_in_a_full_pool<F: PoolFactory>() {
    for dirty in [false, true] {
        let env = linked_pages(768).await;
        // Areas of 8 pages.
        let p = Arc::new(F::make(&env, cfg(256), env.deps()));
        for n in 0..256 {
            if dirty {
                bump(&env, &*p, n).await.unwrap();
            } else {
                drop(get(&*p, n, LatchMode::Shared).await.unwrap());
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let others: Vec<_> = (0..4u32)
            .map(|i| {
                let (p, stop) = (p.clone(), stop.clone());
                tokio::spawn(async move {
                    let mut n = 64 * i;
                    while !stop.load(Ordering::Relaxed) {
                        n = 64 * i + (n + 7) % 60;
                        let mut held = Vec::new();
                        for k in 0..4 {
                            let g = get(&*p, n + k, LatchMode::Shared).await;
                            held.push(g.expect("no frame"));
                        }
                        drop(held);
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
            })
            .collect();
        let before = p.stats().read_ahead_pages;
        for n in 256..768 {
            drop(get(&*p, n, LatchMode::Shared).await.unwrap());
            // The next area gets the time that it needs.
            if n % 8 == 7 {
                let area = n + 1..(n + 9).min(768);
                for _ in 0..200 {
                    if area.clone().all(|n| p.peek(pid(n))) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        for t in others {
            t.await.unwrap();
        }
        let n = p.stats().read_ahead_pages - before;
        assert!(n > 384, "dirty: {dirty}, {n} of 512 pages");
        F::quiescent(&p).await;
    }
}

/// The read-ahead of scans (`BufferPool::read_ahead`): each page is read once,
/// and pages that nobody has used yet don't push out more than a quarter of
/// the pool.
pub(crate) async fn read_ahead_of_scans<F: PoolFactory>() {
    let env = Env::with_pages(700);
    let make = |way| {
        let cfg = BufPoolConfig { read_ahead: way, ..cfg(256) };
        F::make(&env, cfg, env.deps())
    };
    for way in [ReadAhead::Off, ReadAhead::Linear] {
        assert_eq!(make(way).read_ahead_limit(), 0);
    }
    let p = make(ReadAhead::Tree);
    assert_eq!(p.read_ahead_limit(), 16);

    env.io.read_delay_us.store(20_000, Ordering::SeqCst);
    let reads = || env.io.raw_reads.load(Ordering::SeqCst);
    let ids: Vec<_> = (300..316).map(pid).collect();
    let r = p.read_ahead(ids.clone(), None).await;
    assert_eq!((r.until, r.started), (16, 16));
    // They are still being read.
    let r = p.read_ahead(ids.clone(), None).await;
    assert_eq!((r.until, r.started), (16, 0));
    for id in &ids {
        drop(get(&p, id.page_no, LatchMode::Shared).await.unwrap());
    }
    assert_eq!(reads(), 16);
    env.io.read_delay_us.store(0, Ordering::SeqCst);

    for n in 0..256 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    let mut n_unused = 0;
    for i in 0..32 {
        let ids = (400 + 8 * i..408 + 8 * i).map(pid).collect();
        let r = p.read_ahead(ids, None).await;
        p.wait_io_idle().await;
        assert!(r.until >= r.started);
        n_unused += r.started;
    }
    let st = p.stats();
    assert_eq!(st.read_ahead_pages, 16 + n_unused as u64);
    let n_unused = n_unused - st.read_ahead_evicted as usize;
    // The vmcache pool frees up to 32 frames at once.
    assert!((56..=64 + 32).contains(&n_unused), "{n_unused}, {st:?}");
    F::quiescent(&p).await;
}

/// A page that was read ahead and is created now has been used.
pub(crate) async fn a_page_read_ahead_is_created<F: PoolFactory>() {
    let env = Env::with_pages(64);
    let cfg = BufPoolConfig { read_ahead: ReadAhead::Tree, ..cfg(64) };
    let p = F::make(&env, cfg, env.deps());
    let ids: Vec<_> = (8..16).map(pid).collect();
    assert_eq!(p.read_ahead(ids.clone(), None).await.started, 8);
    p.wait_io_idle().await;
    for &id in &ids[..5] {
        drop(p.create(id).await.unwrap());
    }
    F::quiescent(&p).await;
    let n = p.stats().pages_total;
    p.ensure_free(n).await.unwrap();
    assert_eq!(p.stats().read_ahead_evicted, 3);
    F::quiescent(&p).await;
}

/// A drop begins while read-ahead makes room. None of the pages comes into the
/// pool any more.
pub(crate) async fn a_drop_meets_the_room_for_read_ahead<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(32), env.deps());
    for n in 0..32 {
        bump(&env, &p, n).await.unwrap();
    }
    let gate = Arc::new(WriteGate::default());
    *env.io.write_gate.lock() = Some(gate.clone());
    p.prefetch(&(64..80).map(pid).collect::<Vec<_>>());
    gate.reached.notified().await;
    env.fil.start_delete(SPACE);
    gate.open.notify_one();
    p.wait_io_idle().await;
    // The read of a page that came in would have failed.
    assert_eq!(p.stats().read_errors, 0);
    p.drop_space(SPACE).await.unwrap();
    assert_eq!(p.stats().pages_free, 32);
    F::quiescent(&p).await;
}

/// Read-ahead takes no frame while somebody waits for one, gives up at once if
/// nothing can be evicted, and reads into half of the pool at most.
pub(crate) async fn read_ahead_goes_last<F: PoolFactory>() {
    let env = Env::new();
    let p = F::make(&env, cfg(32), env.deps());
    // No read ends before all have begun.
    env.io.read_delay_us.store(500_000, Ordering::SeqCst);
    let ids: Vec<_> = (100..130).map(pid).collect();
    assert_eq!(p.read_ahead(ids.clone(), None).await.started, 16);
    p.wait_io_idle().await;
    env.io.read_delay_us.store(0, Ordering::SeqCst);

    let mut held = Vec::new();
    for n in 0..30 {
        held.push(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    // The last two are free, and stay so.
    p.ensure_free(2).await.unwrap();
    let begin = std::time::Instant::now();
    p.prefetch(&ids);
    p.wait_io_idle().await;
    assert!(begin.elapsed() < Duration::from_secs(5));
    assert_eq!(p.stats().pages_free, 2);

    // Somebody wants more frames than there are after these.
    held.truncate(24);
    let wants_more = async {
        let mut more = std::pin::pin!(p.ensure_free(12));
        let early = Duration::from_millis(50);
        assert!(tokio::time::timeout(early, &mut more).await.is_err());
        assert_eq!(p.stats().pages_free, 8);
        let reads = p.stats().reads;
        // It looks for a frame again and again, and counts as waiting also in
        // between.
        let again = async {
            for _ in 0..200 {
                p.prefetch(&ids);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            _ = &mut more => panic!("there are too few frames"),
            () = again => {}
        }
        assert_eq!(p.stats().reads, reads);
        held.truncate(20);
        more.await.unwrap()
    };
    assert_eq!(wants_more.await, 12);
    drop(held);
    F::quiescent(&p).await;
}

/// Eight scans read ahead in a pool of the smallest size, while 24 tasks hold
/// four pages each and change one. Nobody goes without a frame, also while the
/// pool shrinks and grows.
pub(crate) async fn many_scans_read_ahead<F: PoolFactory>() {
    let env = Arc::new(linked_pages(1000).await);
    env.io.read_delay_us.store(200, Ordering::SeqCst);
    let p = Arc::new(F::make(&env, cfg(320), env.deps()));
    let stop = Arc::new(AtomicBool::new(false));
    let holders: Vec<_> = (0..24u32)
        .map(|i| {
            let (env, p, stop) = (env.clone(), p.clone(), stop.clone());
            tokio::spawn(async move {
                let mut n = i;
                let mut longest = Duration::ZERO;
                while !stop.load(Ordering::Relaxed) {
                    n = (n * 31 + 7) % 97;
                    // In one order, so that they don't wait for each other.
                    let mut held = Vec::new();
                    for k in 0..4 {
                        let t = std::time::Instant::now();
                        let g = get(&*p, n + 100 * k, LatchMode::Shared).await;
                        held.push(g.expect("no frame"));
                        longest = longest.max(t.elapsed());
                    }
                    drop(held);
                    bump(&env, &*p, n).await.expect("no frame");
                }
                longest
            })
        })
        .collect();
    let scans: Vec<_> = (0..8u32)
        .map(|i| {
            let (p, stop) = (p.clone(), stop.clone());
            tokio::spawn(async move {
                let range = 400 + 72 * i..400 + 72 * (i + 1);
                while !stop.load(Ordering::Relaxed) {
                    for n in range.clone() {
                        let g = get(&*p, n, LatchMode::Shared).await;
                        drop(g.expect("no frame"));
                    }
                }
            })
        })
        .collect();
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if F::RESIZES {
            p.resize(200).await.expect("the pool doesn't shrink");
            tokio::time::sleep(Duration::from_millis(100)).await;
            p.resize(320).await.unwrap();
        }
    }
    stop.store(true, Ordering::Relaxed);
    let mut longest = Duration::ZERO;
    for t in holders {
        longest = longest.max(t.await.unwrap());
    }
    for t in scans {
        t.await.unwrap();
    }
    assert!(longest < Duration::from_secs(5), "{longest:?}");
    F::quiescent(&p).await;
}

/// A pool of 256 frames with `scan_pages`. A window has 16 pages. One scan can
/// have 32 pages, two to four can have 16 each, and more have none.
fn scan_cfg() -> BufPoolConfig {
    BufPoolConfig { scan_pages: ScanMode::Counted, ..cfg(256) }
}

/// More leaves than the pool has frames.
const N_LEAVES: usize = 257;

/// Uses the pages `0..256` once each, so that the pool is full.
async fn fill<P: BufferPool>(p: &P) {
    for n in 0..256 {
        drop(get(p, n, LatchMode::Shared).await.unwrap());
    }
}

/// A budget with the mistake `plant`.
fn begin_scan<P: BufferPool>(p: &P, plant: Option<ScanPlant>) -> ScanPages {
    let mut own = p.begin_scan(N_LEAVES).expect("no budget");
    own.plant = plant;
    own
}

/// Runs `test`, which has a planted mistake, and expects that it fails with
/// `message`.
async fn finds(message: &str, test: impl Future<Output = ()>) {
    let mut test = std::pin::pin!(test);
    let r = std::future::poll_fn(|cx| {
        let poll = AssertUnwindSafe(|| test.as_mut().poll(cx));
        match catch_unwind(poll) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(())) => Poll::Ready(None),
            Err(e) => Poll::Ready(Some(e)),
        }
    });
    let e = r.await.expect("the mistake isn't found");
    let text = e.downcast_ref::<String>().cloned().unwrap_or_else(|| {
        e.downcast_ref::<&str>().map_or("?".into(), |s| s.to_string())
    });
    assert!(text.contains(message), "another failure: {text}");
}

/// How many of the pages `range` are in the pool.
fn n_resident<P: BufferPool>(p: &P, range: Range<u32>) -> usize {
    range.filter(|&n| p.peek(pid(n))).count()
}

const STOPS_EARLY: &str = "the read-ahead stops early";

/// Goes through the pages `range` as a scan does, with the budget `own`. With
/// `ahead`, eight pages at a time are read before the scan comes to them, and
/// otherwise it reads all of them itself. Calls `at` on each page.
async fn scan_with<P: BufferPool>(
    p: &P,
    own: Option<&ScanPages>,
    range: Range<u32>,
    ahead: bool,
    mut at: impl AsyncFnMut(u32),
) {
    let mut missed = !ahead;
    for n in range.clone() {
        if ahead && (n - range.start).is_multiple_of(8) {
            let ids = (n..(n + 8).min(range.end)).map(pid).collect();
            let r = p.read_ahead(ids, own).await;
            let all = 8.min(range.end - n) as usize;
            assert_eq!(r.until, all, "{STOPS_EARLY} at page {n}");
            p.wait_io_idle().await;
        }
        let page = get(p, n, LatchMode::Shared).await.unwrap();
        if let Some(own) = own {
            missed = own.moves(pid(n), missed, pid(n + 1));
        }
        drop(page);
        at(n).await;
    }
}

/// A scan of more pages than the pool has takes only its budget from the
/// others, whether tasks read its pages or it does so itself.
pub(crate) async fn a_scan_leaves_the_pages_of_others<F: PoolFactory>() {
    for ahead in [true, false] {
        for mode in [ScanMode::Own, ScanMode::Counted] {
            others_keep_their_pages::<F>(mode, ahead, None).await;
        }
        let (mode, plant) = (ScanMode::Counted, Some(ScanPlant::NoLimit));
        let test = others_keep_their_pages::<F>(mode, ahead, plant);
        finds("lost during the scan", test).await;
    }
}

async fn others_keep_their_pages<F: PoolFactory>(
    mode: ScanMode,
    ahead: bool,
    plant: Option<ScanPlant>,
) {
    let env = Env::with_pages(900);
    let p = F::make(
        &env,
        BufPoolConfig { scan_pages: mode, ..scan_cfg() },
        env.deps(),
    );
    fill(&p).await;
    let own = begin_scan(&p, plant);
    let before = n_resident(&p, 0..256);
    scan_with(&p, Some(&own), 300..900, ahead, async |_| {}).await;
    let lost = before - n_resident(&p, 0..256);
    // One round of the vmcache pool evicts up to 32.
    assert!(lost <= 32 + 32, "{lost} of {before} lost during the scan");
    drop(own);
    F::quiescent(&p).await;
}

/// A page of the scan that others have used often stays in the pool when the
/// scan gives back its pages.
pub(crate) async fn a_page_used_often_leaves_the_scan<F: PoolFactory>() {
    let counted = ScanMode::Counted;
    a_page_is_used_often::<F>(counted, None).await;
    let plant = Some(ScanPlant::NoComparison);
    finds(GONE, a_page_is_used_often::<F>(counted, plant)).await;
    // Without the counts every page goes.
    finds(GONE, a_page_is_used_often::<F>(ScanMode::Own, None)).await;
}

const GONE: &str = "the page is gone";

async fn a_page_is_used_often<F: PoolFactory>(
    mode: ScanMode,
    plant: Option<ScanPlant>,
) {
    let env = Env::with_pages(700);
    let p = F::make(
        &env,
        BufPoolConfig { scan_pages: mode, ..scan_cfg() },
        env.deps(),
    );
    for _ in 0..6 {
        drop(get(&p, 310, LatchMode::Shared).await.unwrap());
        p.ensure_free(256).await.unwrap();
    }
    fill(&p).await;
    let own = begin_scan(&p, plant);
    let use_it = async |n| {
        if n == 315 {
            drop(get(&p, 310, LatchMode::Shared).await.unwrap());
        }
    };
    scan_with(&p, Some(&own), 300..500, true, use_it).await;
    assert!(p.peek(pid(310)), "{GONE}");
    let n = n_resident(&p, 300..340);
    assert!(n <= 4, "{n} pages of the scan stay");
    drop(own);
    F::quiescent(&p).await;
}

/// A scan doesn't give back pages that somebody holds or has changed, and goes
/// on with the others.
pub(crate) async fn a_scan_keeps_what_others_hold_or_change<F: PoolFactory>() {
    others_hold_or_change::<F>(None).await;
    for plant in [ScanPlant::StopsAtHeld, ScanPlant::KeepsChanged] {
        finds(STOPS_EARLY, others_hold_or_change::<F>(Some(plant))).await;
    }
}

async fn others_hold_or_change<F: PoolFactory>(plant: Option<ScanPlant>) {
    let env = Env::with_pages(700);
    let c = BufPoolConfig { scan_pages: ScanMode::Own, ..scan_cfg() };
    let p = F::make(&env, c, env.deps());
    fill(&p).await;
    let own = begin_scan(&p, plant);
    let held = parking_lot::Mutex::new(Vec::new());
    let others = async |n: u32| {
        if n == 303 {
            let (id, latch) = (pid(301), LatchMode::Shared);
            let page = p.get_owned(id, latch, GetMode::Always).await;
            held.lock().push(page.unwrap().unwrap());
        } else if (310..350).contains(&n) {
            bump(&env, &p, n - 2).await.unwrap();
        }
    };
    scan_with(&p, Some(&own), 300..600, true, others).await;
    assert!(p.peek(pid(301)));
    for n in 308..348 {
        let page = get(&p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(counter(page.as_ref()), 1, "page {n}");
    }
    held.lock().clear();
    drop(own);
    F::quiescent(&p).await;
}

/// Who has a budget and who hasn't, and that it is given back, also by a scan
/// that panics.
pub(crate) async fn budgets_are_given_back<F: PoolFactory>() {
    four_budgets::<F>(None).await;
    finds("no budget", four_budgets::<F>(Some(ScanPlant::KeepsBudget))).await;
    let message = "belongs to a scan that has ended";
    finds(message, four_budgets::<F>(Some(ScanPlant::LeavesPages))).await;

    let env = Env::with_pages(700);
    let linear = ReadAhead::Linear;
    let scan_pages = ScanMode::Off;
    let off = BufPoolConfig { scan_pages, ..scan_cfg() };
    for off in [off, BufPoolConfig { read_ahead: linear, ..scan_cfg() }] {
        let p = F::make(&env, off, env.deps());
        fill(&p).await;
        assert!(p.begin_scan(N_LEAVES).is_none(), "switched off");
    }
}

async fn four_budgets<F: PoolFactory>(plant: Option<ScanPlant>) {
    let env = Env::with_pages(700);
    let p = Arc::new(F::make(&env, scan_cfg(), env.deps()));
    assert!(p.begin_scan(N_LEAVES).is_none(), "the pool has free frames");
    fill(&*p).await;
    let first = begin_scan(&*p, plant);
    let others = [(); 3].map(|()| begin_scan(&*p, None));
    assert!(p.begin_scan(N_LEAVES).is_none(), "a quarter of the pool is used");
    scan_with(&*p, Some(&first), 300..340, true, async |_| {}).await;
    drop(first);
    F::quiescent(&*p).await;
    let again = begin_scan(&*p, None);
    let pool = p.clone();
    let panics = tokio::spawn(async move {
        let ids = (400..408).map(pid).collect();
        pool.read_ahead(ids, Some(&again)).await;
        panic!("planned");
    });
    assert!(panics.await.unwrap_err().is_panic());
    drop(begin_scan(&*p, None));
    drop(others);
    assert!(p.begin_scan(256).is_none(), "the index fits in the pool");
    F::quiescent(&*p).await;
}

/// A scan has less when others come, and more when they have ended. Its
/// read-ahead follows.
pub(crate) async fn scans_share_their_part<F: PoolFactory>() {
    two_scans_share::<F>(None).await;
    let test = two_scans_share::<F>(Some(ScanPlant::SharesNothing));
    finds("beside another scan", test).await;
}

async fn two_scans_share<F: PoolFactory>(plant: Option<ScanPlant>) {
    let env = Env::with_pages(700);
    // Without the counts, so that it is certain which pages go.
    let c = BufPoolConfig { scan_pages: ScanMode::Own, ..scan_cfg() };
    let p = F::make(&env, c, env.deps());
    fill(&p).await;
    let first = begin_scan(&p, plant);
    scan_with(&p, Some(&first), 300..380, true, async |_| {}).await;
    assert_eq!((n_resident(&p, 300..380), first.window()), (32, 16));
    let second = begin_scan(&p, None);
    scan_with(&p, Some(&first), 380..388, true, async |_| {}).await;
    let now = (n_resident(&p, 300..388), first.window());
    assert_eq!(now, (16, 8), "beside another scan");
    scan_with(&p, Some(&second), 500..540, true, async |_| {}).await;
    assert_eq!((n_resident(&p, 500..540), second.window()), (16, 8));
    drop(second);
    scan_with(&p, Some(&first), 388..420, true, async |_| {}).await;
    assert_eq!((n_resident(&p, 300..420), first.window()), (32, 16));
    drop(first);
    F::quiescent(&p).await;
}

/// A scan has to read a leaf itself, and its budget is used up. The pages that
/// were read ahead for it stay.
pub(crate) async fn pages_read_ahead_stay<F: PoolFactory>() {
    a_leaf_is_missed::<F>(None).await;
    // The other pools give back one page at a time, and that is an old one.
    if F::RESIZES {
        let test = a_leaf_is_missed::<F>(Some(ScanPlant::LosesUnread));
        finds("loses pages", test).await;
    }
}

async fn a_leaf_is_missed<F: PoolFactory>(plant: Option<ScanPlant>) {
    let env = Env::with_pages(700);
    let c = BufPoolConfig { scan_pages: ScanMode::Own, ..scan_cfg() };
    let p = F::make(&env, c, env.deps());
    fill(&p).await;
    let own = begin_scan(&p, plant);
    scan_with(&p, Some(&own), 300..302, true, async |_| {}).await;
    let r = p.read_ahead((302..332).map(pid).collect(), Some(&own)).await;
    assert_eq!(r.until, 30);
    p.wait_io_idle().await;
    scan_with(&p, Some(&own), 500..501, false, async |_| {}).await;
    assert_eq!(n_resident(&p, 302..332), 30, "the scan loses pages");
    drop(own);
    F::quiescent(&p).await;
}

/// The tablespace of a scan is dropped, or the pool shrinks. The scan then has
/// pages that are gone, and goes on.
pub(crate) async fn a_scan_meets_a_drop_and_a_shrink<F: PoolFactory>() {
    pages_of_a_scan_go::<F>(None).await;
    let test = pages_of_a_scan_go::<F>(Some(ScanPlant::TrustsQueue));
    finds(STOPS_EARLY, test).await;
}

async fn pages_of_a_scan_go<F: PoolFactory>(plant: Option<ScanPlant>) {
    let env = Env::with_pages(700);
    // Without the counts, so that it is certain which pages go.
    let c = BufPoolConfig { scan_pages: ScanMode::Own, ..scan_cfg() };
    let p = F::make(&env, c, env.deps());
    fill(&p).await;
    let own = begin_scan(&p, plant);
    scan_with(&p, Some(&own), 300..380, true, async |_| {}).await;
    p.drop_space(SPACE).await.unwrap();
    assert_eq!(p.stats().pages_data, 0);
    scan_with(&p, Some(&own), 380..420, true, async |_| {}).await;
    // The budget has room for all of them.
    assert_eq!(n_resident(&p, 388..420), 32, "{STOPS_EARLY} or loses pages");
    if F::RESIZES {
        p.resize(80).await.unwrap();
        scan_with(&p, Some(&own), 420..500, false, async |_| {}).await;
        p.resize(256).await.unwrap();
        scan_with(&p, Some(&own), 500..600, true, async |_| {}).await;
    }
    drop(own);
    F::quiescent(&p).await;
}

/// With `scan_pages`, the linear way still helps those who aren't a scan with a
/// budget. It keeps out of the scans that have one.
pub(crate) async fn linear_read_ahead_beside_budgets<F: PoolFactory>() {
    let env = linked_pages(700).await;
    let p = F::make(&env, scan_cfg(), env.deps());
    fill(&p).await;
    p.wait_io_idle().await;
    let ahead = || p.stats().read_ahead_pages;
    let before = ahead();
    scan_with(&p, None, 304..400, false, async |_| {}).await;
    p.wait_io_idle().await;
    assert!(ahead() - before >= 64, "{} read ahead", ahead() - before);
    let own = begin_scan(&p, None);
    // The scan is on the first page already.
    own.moves(pid(500), false, pid(504));
    let before = ahead();
    scan_with(&p, Some(&own), 504..600, false, async |_| {}).await;
    p.wait_io_idle().await;
    assert_eq!(ahead(), before);
    drop(own);
    F::quiescent(&p).await;
}

/// The rows that a scan of an index looks up. The pool has 800 frames, because
/// a pool of less than 512 has no old pages. The scan goes over the leaves
/// 300..1700 two times, and uses each one twice, a few rows apart. After every 16 rows, others use one of the
/// pages 0..200, if they are `busy`. Returns how many of these, and how many of
/// the last 700 leaves, are in the pool at the end.
async fn rows_of_a_scan<F: PoolFactory>(
    scan_pages: ScanMode,
    mode: GetMode,
    busy: bool,
) -> (usize, usize) {
    let env = Env::with_pages(1700);
    let c = BufPoolConfig { scan_pages, ..cfg(800) };
    let p = F::make(&env, c, env.deps());
    assert_eq!(p.is_large(801), scan_pages != ScanMode::Off);
    assert!(!p.is_large(800), "it fits");
    // More than the pool has, so that it evicts something.
    for n in (200..1100).chain(0..200).chain(0..200) {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    let mut others = (0..200).cycle();
    for i in 0..5600 {
        let n = 300 + (i / 2 + 5 * (i % 2)) % 1400;
        let g = p.get(pid(n), LatchMode::Shared, mode).await.unwrap();
        drop(g.unwrap());
        if busy && i % 16 == 0 {
            let n = others.next().unwrap();
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        }
    }
    let r = (n_resident(&p, 0..200), n_resident(&p, 1000..1700));
    F::quiescent(&p).await;
    r
}

/// A scan that looks up the rows of a large table doesn't push out the pages
/// that others use, though it comes back to its own.
pub(crate) async fn rows_of_a_scan_leave_the_pages_of_others<
    F: PoolFactory,
>() {
    for scan_pages in [ScanMode::Own, ScanMode::Counted] {
        let r = rows_of_a_scan::<F>(scan_pages, GetMode::ForRows, true).await;
        assert!(r.0 >= 180, "{scan_pages:?}: {r:?}");
    }
    for (scan_pages, mode) in
        [(ScanMode::Off, GetMode::ForRows), (ScanMode::Own, GetMode::Always)]
    {
        let r = rows_of_a_scan::<F>(scan_pages, mode, true).await;
        assert!(r.0 <= 120, "{scan_pages:?}, {mode:?}: {r:?}");
    }
}

/// While nobody else uses the pool, such a scan can have all of it.
pub(crate) async fn rows_of_a_scan_alone_get_the_pool<F: PoolFactory>() {
    let (own, rows) = (ScanMode::Own, GetMode::ForRows);
    let r = rows_of_a_scan::<F>(own, rows, false).await;
    assert!(r.0 <= 20 && r.1 >= 680, "{r:?}");
}

/// Beside others, looking up a row makes the inner pages young, and only them.
pub(crate) async fn rows_of_a_scan_make_inner_pages_young<F: PoolFactory>() {
    let env = Env::with_pages(1700);
    let p = F::make(&env, cfg(800), env.deps());
    let (leaves, inner) = (1500..1600, 1600..1700);
    for n in inner.clone() {
        let g = get(&p, n, LatchMode::Exclusive).await.unwrap();
        let mut g = g.into_write();
        page_set_level(g.as_mut(), 1);
        let (s, e) = env.lsn();
        p.note_modification(&mut g, s, e);
    }
    // None of them may be in the pool when they are read ahead.
    p.shutdown(ShutdownFlush::Normal).await.unwrap();
    let p = F::make(&env, cfg(800), env.deps());
    for n in 0..1500 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    // Nobody has used them yet.
    let r = p.read_ahead((1500..1700).map(pid).collect(), None).await;
    assert_eq!(r.until, 200, "{STOPS_EARLY}");
    p.wait_io_idle().await;
    let made_young = async |range: Range<u32>| {
        let before = p.stats().pages_made_young;
        for n in range {
            let g = p.get(pid(n), LatchMode::Shared, GetMode::ForRows).await;
            drop(g.unwrap().unwrap());
        }
        p.stats().pages_made_young - before
    };
    let n = (made_young(leaves).await, made_young(inner).await);
    assert!(n.0 == 0 && n.1 > 20, "{n:?}");
    F::quiescent(&p).await;
}

// ---------------------------------------------------------------------
// Size
// ---------------------------------------------------------------------

/// The result of `f`, which must not wait.
pub(crate) fn at_once<T>(f: impl Future<Output = T>) -> T {
    let mut cx = Context::from_waker(Waker::noop());
    match std::pin::pin!(f).poll(&mut cx) {
        Poll::Ready(r) => r,
        Poll::Pending => panic!("waits"),
    }
}

/// A pool with a fixed size says so at once, for every size and at any
/// moment. Every other pool never does, and checks the size.
pub(crate) async fn resize_refuses_what_it_cannot_do<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig { max_frames: 200, min_frames: 70, ..cfg(100) };
    let p = F::make(&env, c, env.deps());
    let check = |when, not_now: Option<ResizeError>| {
        let limits = p.resize_limits();
        let limits = if F::RESIZES {
            assert_eq!(limits, Ok(70..=200), "{when}");
            limits.unwrap()
        } else {
            assert_eq!(limits, Err(ResizeError::NotSupported), "{when}");
            0..=0
        };
        let (&min, &max) = (limits.start(), limits.end());
        for n in [0, 1, 69, 70, 100, 101, 201, usize::MAX] {
            let want = if !F::RESIZES {
                Err(ResizeError::NotSupported)
            } else if let Some(e) = &not_now {
                Err(e.clone())
            } else if !limits.contains(&n) {
                Err(ResizeError::OutOfRange { min, max })
            } else if n == 100 {
                Ok(())
            } else {
                continue;
            };
            assert_eq!(at_once(p.resize(n)), want, "{n} pages, {when}");
        }
        assert_eq!(p.stats().pages_total, 100, "{when}");
    };
    check("empty", None);
    bump(&env, &p, 1).await.unwrap();
    let held = get(&p, 2, LatchMode::Exclusive).await.unwrap();
    check("in use", None);
    drop(held);
    p.shutdown(ShutdownFlush::Normal).await.unwrap();
    check("shut down", Some(ResizeError::ShuttingDown));
    F::quiescent(&p).await;
}

/// Instantiate the suite for a factory.
#[macro_export]
macro_rules! conformance_suite {
    ($factory:ty) => {
        $crate::conformance_suite!(@t $factory;
            hit_and_miss,
            reads_of_cached_pages,
            reads_on_an_own_thread,
            dropped_misses,
            the_runtime_of_a_reader_ends,
            a_read_in_the_queue_ends,
            if_in_pool_try_get_peek,
            try_read_counts_with_used,
            create_absent_and_resident,
            a_damaged_page_is_created_anew,
            owned_guard_moves_to_another_task,
            concurrent_misses_read_once,
            read_errors_never_panic,
            a_failed_read_hook_hides_the_page,
            a_page_is_in_io_until_the_hook_ends,
            a_kept_page_stays,
            a_new_page_can_be_given_up,
            a_new_page_evicts_a_clean_one,
            frames_are_reserved_together,
            frames_are_reserved_in_turns,
            a_page_that_is_read_in_part_stays_hidden,
            a_page_that_is_read_in_part_loses_its_task,
            a_shutdown_ends_after_a_panic_in_a_read,
            a_shutdown_ends_after_a_panic_in_the_flusher,
            a_read_fails_without_its_runtime,
            a_full_pool_fails_without_its_runtime,
            concurrent_waiters_on_failed_read,
            a_failed_read_is_repeated,
            a_failed_read_ahead_is_repeated,
            the_runtime_of_a_read_ends,
            prefetch_meets_a_miss,
            a_flush_meets_latched_pages,
            a_preflush_fills_its_batch,
            a_full_preflush_needs_no_more_log,
            a_full_preflush_waits_for_no_other_page,
            a_preflush_meets_latched_pages,
            one_preflush_at_a_time,
            preflushes_wait_for_each_other,
            waiting_preflushes_go_on,
            a_shutdown_meets_a_preflush,
            a_pool_ends_before_its_preflush,
            a_preflush_fails,
            a_preflush_panics,
            a_preflush_panics_in_a_write,
            the_runtime_of_a_preflush_ends,
            a_drop_meets_a_preflush,
            an_old_error_of_a_preflush_is_forgotten,
            a_waiter_meets_a_bad_preflush,
            unused_changed_pages_go,
            a_page_in_use_is_not_written,
            one_batch_of_passed_pages,
            others_wait_for_passed_pages,
            passed_pages_cannot_be_written,
            a_checkpoint_sees_a_page_being_written,
            a_shutdown_waits_for_everybody,
            a_victim_cannot_be_written,
            reads_go_on_after_a_failed_write,
            a_waiter_leaves_a_page_that_is_gone,
            eviction_clean_under_pressure,
            exhaustion_times_out_then_recovers,
            end_of_a_flush_wakes_a_waiter,
            a_full_pool_of_dirty_pages,
            cancelled_latch_wait_wakes_a_waiter,
            release_meets_a_new_waiter,
            flush_list_order_and_wal,
            write_flush_reopen_verify,
            no_flush_shutdown_discards,
            redirty_during_write_is_young,
            redirty_during_write_stays_dirty,
            drop_space_discards_pages,
            a_drop_goes_on_after_a_panic,
            a_drop_meets_read_ahead,
            doublewrite_area_and_restore,
            doublewrite_keeps_a_torn_page,
            doublewrite_keeps_all_torn_pages,
            doublewrite_forgets_a_dropped_page,
            neighbours_are_written_together,
            neighbours_in_two_files,
            doublewrite_from_trx_sys_header,
            stress_counters_survive_eviction,
            random_cancellation_leaves_pool_consistent,
            cancelled_miss_completes_in_background,
            prefetch_reads_in_background,
            background_flusher_keeps_free_frames,
            lru_scan_keeps_the_working_set,
            max_dirty_pages_pct_while_running,
            the_flusher_goes_on_over_the_limit,
            lru_settings_while_running,
            linear_read_ahead_follows_a_scan,
            read_ahead_is_counted,
            read_ahead_in_a_full_pool,
            read_ahead_goes_last,
            read_ahead_of_scans,
            a_page_read_ahead_is_created,
            a_drop_meets_the_room_for_read_ahead,
            many_scans_read_ahead,
            a_scan_leaves_the_pages_of_others,
            a_page_used_often_leaves_the_scan,
            a_scan_keeps_what_others_hold_or_change,
            budgets_are_given_back,
            scans_share_their_part,
            pages_read_ahead_stay,
            a_scan_meets_a_drop_and_a_shrink,
            linear_read_ahead_beside_budgets,
            rows_of_a_scan_leave_the_pages_of_others,
            rows_of_a_scan_alone_get_the_pool,
            rows_of_a_scan_make_inner_pages_young,
            resize_refuses_what_it_cannot_do,
        );
    };
    (@t $factory:ty; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
            async fn $name() {
                $crate::buf::pool::tests::conformance::$name::<$factory>().await
            }
        )*
    };
}
