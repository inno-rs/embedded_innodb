//! The conformance suite instantiated for `HashPool` (and through the
//! `BufPool` enum), plus `HashPool`-specific checks.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use rstest::rstest;
use tokio::time::timeout;

use super::conformance::{
    COUNTER, Env, PoolFactory, SPACE, WriteGate, bump, cfg, counter, get, pid,
};
use crate::buf::pool::{
    BufPool, BufPoolConfig, BufferPool, Eviction, GetMode, HashPool,
    LatchMode, PoolDeps, ScanMode,
    backend::PoolBackend,
    runtime::{BoxFuture, Sleeper, Spawner, TokioRuntime},
};
use crate::fil::fil0types::FilHeader;
use crate::innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE};

pub(crate) struct HashFactory;

impl PoolFactory for HashFactory {
    type P = HashPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> HashPool {
        HashPool::new(cfg, deps).unwrap()
    }

    async fn quiescent(p: &HashPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

pub(crate) struct EnumFactory;

impl PoolFactory for EnumFactory {
    type P = BufPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        BufPool::Hash(HashPool::new(cfg, deps).unwrap())
    }

    async fn quiescent(p: &BufPool) {
        let BufPool::Hash(h) = p else { panic!("expected the hash pool") };
        h.wait_io_idle().await;
        h.debug_check_quiescent();
    }
}

mod hash_pool {
    crate::conformance_suite!(super::HashFactory);
}

/// `HashPool` through the slot for custom pools.
pub(crate) struct CustomFactory;

impl PoolFactory for CustomFactory {
    type P = BufPool;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        BufPool::custom(HashPool::new(cfg, deps).unwrap())
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

mod custom_pool {
    crate::conformance_suite!(super::CustomFactory);
}

/// The hash-table pool with the clock, through the enum.
pub(crate) struct ClockFactory;

impl PoolFactory for ClockFactory {
    type P = BufPool;

    fn make(_env: &Env, mut cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        cfg.eviction = Eviction::Clock;
        let p = BufPool::new(cfg, deps).unwrap();
        assert!(matches!(p, BufPool::HashClock(_)));
        p
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

mod hash_clock_pool {
    crate::conformance_suite!(super::ClockFactory);
}

mod buf_pool_enum {
    crate::conformance_suite!(super::EnumFactory);
}

#[tokio::test]
async fn too_small_pool_is_rejected() {
    let env = Env::new();
    assert!(HashPool::new(BufPoolConfig::with_frames(1), env.deps()).is_err());
}

#[tokio::test]
async fn pool_drop_with_owned_guard_outstanding() {
    let env = Env::new();
    let p = HashPool::new(BufPoolConfig::with_frames(4), env.deps()).unwrap();
    let g = p
        .get_owned(
            super::conformance::pid(1),
            crate::buf::pool::LatchMode::Shared,
            crate::buf::pool::GetMode::Always,
        )
        .await
        .unwrap()
        .unwrap();
    drop(p); // internals stay alive through the guard's Arc
    assert_eq!(g.as_ref().len(), crate::innodb::innodb0types::UNIV_PAGE_SIZE);
    drop(g);
    let _ = Arc::new(());
}

/// Two pages have the same place in the table of hints. The first keeps it
/// while it is in the pool, and the other is found by the map. When the first
/// has gone, its old hint leads nobody to a wrong page, and the place is free.
#[tokio::test]
async fn two_pages_with_one_hint() {
    let env = Env::new();
    let p = HashPool::new(cfg(4), env.deps()).unwrap();
    // The table has 8 places.
    let (first, other) = (1, 9);
    for n in [first, other] {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    // Whether `n` is found by its hint, which takes no pin.
    let by_hint = |n| {
        let found = p.inner.lookup(pid(n))?;
        assert_eq!(Some(found.page.b), p.inner.find(pid(n)));
        Some(found.pin.is_none())
    };
    let evict = |n| p.inner.evict(p.inner.find(pid(n)).into_iter());
    assert_eq!([by_hint(first), by_hint(other)], [Some(true), Some(false)]);

    assert_eq!(evict(first), 1);
    assert_eq!([by_hint(first), by_hint(other)], [None, Some(false)]);

    assert_eq!(evict(other), 1);
    for n in [other, first] {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    assert_eq!([by_hint(first), by_hint(other)], [Some(false), Some(true)]);
}

/// The frames of a pool from 2 MB on are marked for huge pages. Whether the
/// system has some left is its own matter, so this only looks for the mark.
#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn frames_ask_for_huge_pages() {
    use crate::buf::pool::core::FrameArray;
    let setting = "/sys/kernel/mm/transparent_hugepage/enabled";
    if !std::path::Path::new(setting).exists() {
        return; // A kernel without them.
    }
    let frames = FrameArray::new(256);
    let at = frames.frame(0).as_ptr() as usize;
    assert_eq!(at % (2 << 20), 0);
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    // The range that begins here, or the one around it.
    let mut inside = false;
    let flags = smaps.lines().find(|l| {
        let range = l.split(' ').next().unwrap().split_once('-');
        let hex = |s| usize::from_str_radix(s, 16);
        if let Some((Ok(from), Ok(to))) = range.map(|(a, b)| (hex(a), hex(b)))
        {
            inside = (from..to).contains(&at);
        }
        inside && l.starts_with("VmFlags:")
    });
    assert!(flags.unwrap().split(' ').any(|f| f == "hg"), "{flags:?}");
}

/// The real redo log plugs in as the WAL hook: pages are written only
/// after the log is durable up to their newest modification.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redo_log_as_wal_hook() {
    use crate::{
        buf::pool::{GetMode, LatchMode, wal::RedoWal},
        log::{log0group::LogGroupGeometry, log0log::Log},
    };
    let env = Env::new();
    let logdir = tempfile::tempdir().unwrap();
    let log = Arc::new(
        Log::create_in_dir(
            logdir.path(),
            LogGroupGeometry::new(2, 1024 * 1024),
            64 * 1024,
        )
        .await
        .unwrap(),
    );
    let mut deps = env.deps();
    deps.wal = Arc::new(RedoWal(log.clone()));
    let p = HashPool::new(BufPoolConfig::with_frames(8), deps).unwrap();
    let mut g = p
        .get(super::conformance::pid(3), LatchMode::Exclusive, GetMode::Always)
        .await
        .unwrap()
        .unwrap()
        .into_write();
    g.as_mut()[300] = 7;
    // A real mtr would append its redo here; any bytes do for the test.
    let r = log.append_with(&[0u8; 40], |r| r);
    p.note_modification(&mut g, r.start_lsn, r.end_lsn);
    drop(g);
    assert!(log.flushed_to_disk_lsn() < r.end_lsn);
    let rep = p.flush_list_up_to(u64::MAX, 64).await.unwrap();
    assert_eq!(rep.pages_written, 1);
    assert!(log.flushed_to_disk_lsn() >= r.end_lsn, "WAL rule");
    assert_eq!(env.disk_page(super::conformance::SPACE, 3).await[300], 7);
}

/// `lru_old_blocks_pct` on a running pool moves the midpoint, and a page
/// read from disk enters at it (`buf_LRU_add_block(.., TRUE)`).
#[tokio::test(flavor = "multi_thread")]
async fn lru_old_blocks_pct_moves_the_midpoint() {
    use crate::buf::pool::{GetMode, LatchMode};
    let env = Env::with_pages(800);
    let p =
        HashPool::new(BufPoolConfig::with_frames(700), env.deps()).unwrap();
    for n in 0..600 {
        drop(
            p.get(
                super::conformance::pid(n),
                LatchMode::Shared,
                GetMode::Always,
            )
            .await
            .unwrap(),
        );
    }
    let old_share = |p: &HashPool| {
        let l = p.debug_lru();
        l.iter().filter(|(_, old)| *old).count() * 100 / l.len()
    };
    let near = |got: usize, want: usize| got.abs_diff(want) <= 4;
    assert!(near(old_share(&p), 37), "{}", old_share(&p));
    assert_eq!(p.set_lru_old_blocks_pct(5), 5);
    assert!(near(old_share(&p), 5), "{}", old_share(&p));
    assert_eq!(p.set_lru_old_blocks_pct(95), 95);
    // At most len - 25 blocks are old.
    assert!(near(old_share(&p), 95), "{}", old_share(&p));
    p.set_lru_old_blocks_pct(37);
    // A read: at the head of the old sublist.
    drop(
        p.get(
            super::conformance::pid(700),
            LatchMode::Shared,
            GetMode::Always,
        )
        .await
        .unwrap(),
    );
    let l = p.debug_lru();
    let first_old = l.iter().position(|(_, old)| *old).unwrap();
    assert_eq!(l[first_old].0, super::conformance::pid(700));
    p.wait_io_idle().await;
    p.debug_check_quiescent();
}

/// A flush is dropped during its write of page 3, which goes on. The page
/// is changed and flushed again: the second write waits for the first.
/// Another page is written meanwhile, through the other doublewrite block.
#[tokio::test]
async fn write_of_a_cancelled_flush_ends_late() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = HashFactory::make(&env, cfg(8), deps);
    let gate = Arc::new(WriteGate::default());
    bump(&env, &p, 3).await.unwrap();
    *env.io.write_gate.lock() = Some(gate.clone());
    tokio::select! {
        biased;
        _ = p.flush_all() => panic!("the write is held back"),
        _ = gate.reached.notified() => {}
    }
    for n in [3, 4] {
        bump(&env, &p, n).await.unwrap();
    }
    let r = timeout(Duration::from_secs(1), p.flush_all()).await;
    assert!(r.is_err(), "page 3 is still being written");
    assert_eq!(p.stats().pages_dirty, 1);
    gate.open.notify_one();
    p.wait_io_idle().await;
    // The first write was that to the doublewrite block.
    let copies = [env.disk_page(0, 64).await, env.disk_page(0, 128).await];
    let of = |c: &Vec<u8>| FilHeader::of(&c[..]).page_no.get();
    assert_eq!(copies.each_ref().map(of), [3, 4]);
    p.flush_all().await.unwrap();
    assert_eq!(counter(&env.disk_page(SPACE, 3).await), 2);
    p.debug_check_quiescent();
}

/// Holds back the writes of these pages.
fn gates<const N: usize>(env: &Env, pages: [u32; N]) -> [Arc<WriteGate>; N] {
    pages.map(|n| {
        let gate = Arc::new(WriteGate::default());
        let at = u64::from(n) * UNIV_PAGE_SIZE as u64;
        env.io.gate_writes_at.lock().insert(at, gate.clone());
        gate
    })
}

/// A full batch has all its 64 writes under way at once: none of them ends
/// before every one has begun.
#[tokio::test]
async fn a_batch_writes_all_pages_at_the_same_time() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = Arc::new(HashFactory::make(&env, cfg(100), deps));
    // Neighbours would share a write.
    let pages: [u32; 64] = std::array::from_fn(|i| 2 * i as u32);
    for n in pages {
        bump(&env, &*p, n).await.unwrap();
    }
    let held = gates(&env, pages);
    let p2 = p.clone();
    let flush = tokio::spawn(async move { p2.flush_all().await });
    for (n, gate) in held.iter().enumerate() {
        let reached =
            timeout(Duration::from_secs(60), gate.reached.notified());
        assert!(reached.await.is_ok(), "only {n} writes are under way");
    }
    for gate in &held {
        gate.open.notify_one();
    }
    flush.await.unwrap().unwrap();
    assert_eq!(p.stats().pages_dirty, 0);
    for n in pages {
        assert_eq!(counter(&env.disk_page(SPACE, n).await), 1);
    }
    p.debug_check_quiescent();
}

/// One write of a batch fails, while two others are still under way: the batch
/// waits for both. Before that nothing is synced, and nobody else gets the
/// block with the copies. The last write fails, because nothing begins any more
/// once the disk is broken.
#[rstest]
#[tokio::test]
async fn a_batch_ends_after_all_its_writes(
    #[values(false, true)] broken: bool,
) {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = Arc::new(HashFactory::make(&env, cfg(16), deps));
    for n in [3, 5, 7] {
        bump(&env, &*p, n).await.unwrap();
    }
    *env.io.tear_writes_at.lock() = vec![7 * UNIV_PAGE_SIZE as u64];
    env.io.torn_by_error.store(broken, Ordering::SeqCst);
    let held = gates(&env, [3, 5]);
    let p2 = p.clone();
    let mut flush = tokio::spawn(async move { p2.flush_all().await });
    for gate in &held {
        let reached =
            timeout(Duration::from_secs(60), gate.reached.notified());
        reached.await.expect("one write waits for another");
    }
    let copies = async || {
        let mut copies = Vec::new();
        for n in 64..67 {
            let page = env.disk_page(0, n).await;
            copies.push(FilHeader::of(&page[..]).page_no.get());
        }
        copies
    };
    for (i, gate) in held.iter().enumerate().rev() {
        let early = timeout(Duration::from_millis(50), &mut flush).await;
        assert!(early.is_err(), "{} writes are under way", i + 1);
        assert_eq!(env.io.table_fsyncs.load(Ordering::SeqCst), 0);
        // The other block is free.
        for _ in 0..2 {
            bump(&env, &*p, 10).await.unwrap();
            let r = p.flush_list_up_to(Lsn::MAX, usize::MAX).await;
            assert_eq!(r.is_ok(), !broken);
        }
        assert_eq!(copies().await, [3, 5, 7]);
        env.io.table_fsyncs.store(0, Ordering::SeqCst);
        gate.open.notify_one();
    }
    let error = if broken { DbErr::IoError } else { DbErr::OutOfFileSpace };
    assert_eq!(flush.await.unwrap(), Err(error));
    for n in [3, 5] {
        assert_eq!(counter(&env.disk_page(SPACE, n).await), 1);
    }
    assert_eq!(copies().await, [3, 5, 7]);
    let n_fsyncs = env.io.table_fsyncs.load(Ordering::SeqCst);
    assert_eq!(n_fsyncs, usize::from(!broken));
    env.io.gate_writes_at.lock().clear();
    env.io.tear_writes_at.lock().clear();
    assert_eq!(p.flush_all().await.is_ok(), !broken);
    let written = counter(&env.disk_page(SPACE, 7).await);
    assert!(broken || written == 1);
    p.debug_check_quiescent();
}

/// A tablespace is dropped while a batch writes two of its pages. The drop
/// waits for both, and the file goes afterwards. The page of another
/// tablespace in the batch is written.
#[tokio::test]
async fn a_drop_waits_for_all_writes_of_a_batch() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = Arc::new(HashFactory::make(&env, cfg(16), deps));
    for n in [3, 5] {
        bump(&env, &*p, n).await.unwrap();
    }
    let other = PageId { space_id: 0, page_no: 5 };
    let g = p.get(other, LatchMode::Exclusive, GetMode::Always).await;
    let mut g = g.unwrap().unwrap().into_write();
    g.as_mut()[COUNTER + 7] = 1;
    let (start, end) = env.lsn();
    p.note_modification(&mut g, start, end);
    drop(g);
    let held = gates(&env, [3, 5]);
    let p2 = p.clone();
    let flush = tokio::spawn(async move { p2.flush_all().await });
    for gate in &held {
        gate.reached.notified().await;
    }
    env.fil.start_delete(SPACE);
    let dropped = async {
        p.drop_space(SPACE).await.unwrap();
        env.fil.delete_tablespace(SPACE).await.unwrap();
    };
    let mut dropped = Box::pin(dropped);
    for gate in &held {
        let early = timeout(Duration::from_millis(50), &mut dropped).await;
        assert!(early.is_err(), "a page is still being written");
        gate.open.notify_one();
    }
    dropped.await;
    assert_eq!(flush.await.unwrap(), Ok(()));
    assert_eq!(counter(&env.disk_page(0, 5).await), 1);
    assert_eq!(p.stats().pages_dirty, 0);
    p.debug_check_quiescent();
}

/// The runtime ends while the pages of a batch are written. Nobody learns
/// whether they are whole. So nothing is written any more, and the copies stay.
#[test]
fn the_runtime_ends_in_a_batch() {
    let new_rt = || tokio::runtime::Runtime::new().unwrap();
    let first = new_rt();
    let (env, _pool) = first.block_on(async {
        let env = Env::new();
        let mut deps = env.deps();
        deps.doublewrite = Some([64, 128]);
        let p = Arc::new(HashFactory::make(&env, cfg(16), deps));
        for n in [3, 5] {
            bump(&env, &*p, n).await.unwrap();
        }
        let [gate] = gates(&env, [5]);
        let p2 = p.clone();
        tokio::spawn(async move { p2.flush_all().await });
        gate.reached.notified().await;
        (env, p)
    });
    first.shutdown_timeout(Duration::from_secs(60));
    new_rt().block_on(async {
        let page = env.disk_page(SPACE, 3).await;
        let r = env.fil.write(SPACE, 3, 0, &page).await;
        assert_eq!(r, Err(DbErr::IoError));
    });
}

/// `drop_space` is dropped while it waits for a write of page 3.
#[tokio::test]
async fn cancelled_drop_space_keeps_no_latch() {
    let env = Env::new();
    let p = Arc::new(HashFactory::make(&env, cfg(8), env.deps()));
    let gate = Arc::new(WriteGate::default());
    bump(&env, &*p, 3).await.unwrap();
    *env.io.write_gate.lock() = Some(gate.clone());
    let p2 = p.clone();
    let flush = tokio::spawn(async move { p2.flush_all().await });
    gate.reached.notified().await;
    let drop_space = timeout(Duration::from_millis(50), p.drop_space(SPACE));
    assert!(drop_space.await.is_err(), "it waits for the write");
    let page = get(&*p, 3, LatchMode::Exclusive);
    let r = timeout(Duration::from_secs(1), page).await;
    assert!(r.is_ok(), "page 3 stays latched");
    drop(r);
    let (r, ()) = tokio::join!(p.drop_space(SPACE), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.open.notify_one();
    });
    r.unwrap();
    assert_eq!(counter(&env.disk_page(SPACE, 3).await), 1);
    assert!(!p.peek(pid(3)));
    flush.await.unwrap().unwrap();
    p.debug_check_quiescent();
}

/// The pool of another runtime sleeps by the clock of its caller.
#[tokio::test(start_paused = true)]
async fn a_sleep_is_on_the_runtime_of_its_caller() {
    let other = tokio::runtime::Runtime::new().unwrap();
    let rt = TokioRuntime::new(other.handle().clone());
    let hour = Duration::from_secs(3600);
    timeout(2 * hour, rt.sleep(hour)).await.unwrap();
    other.shutdown_background();
    timeout(2 * hour, rt.sleep(hour)).await.unwrap();
}

/// Tasks of the pool, for the test to run.
#[derive(Debug, Clone, Default)]
struct HeldTasks(Arc<parking_lot::Mutex<HeldList>>);

#[derive(Default)]
struct HeldList(Vec<BoxFuture<'static, ()>>);

impl std::fmt::Debug for HeldList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} tasks", self.0.len())
    }
}

impl Spawner for HeldTasks {
    fn spawn(&self, f: BoxFuture<'static, ()>) {
        self.0.lock().0.push(f);
    }
}

impl Sleeper for HeldTasks {
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(d))
    }
}

/// Runs its function in the first call of `wake`.
struct OnWake(parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>);

impl std::task::Wake for OnWake {
    fn wake(self: Arc<Self>) {
        let f = self.0.lock().take();
        if let Some(f) = f {
            f()
        }
    }
}

/// A batch is dropped during its home write (its runtime ends, or it panics).
/// Another one waits for a block and runs in another thread as soon as it is
/// woken. It must not replace the copy of the page that may be torn.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_batch_keeps_its_copies() {
    let env = Env::new();
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let held = HeldTasks::default();
    deps.runtime = Arc::new(held.clone());
    let p = Arc::new(HashFactory::make(&env, cfg(16), deps));
    // Read in by a runtime that runs.
    let mut batches = Vec::new();
    for n in 3..6 {
        let bump_task = bump(&env, &*p, n);
        let reads = async {
            loop {
                let tasks = std::mem::take(&mut held.0.lock().0);
                for t in tasks {
                    t.await;
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            r = bump_task => { r.unwrap(); }
            _ = reads => {}
        }
        let p2 = p.clone();
        tokio::spawn(async move { p2.flush_list_up_to(Lsn::MAX, 1).await });
        let batch = loop {
            if let Some(b) = held.0.lock().0.pop() {
                break b;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        batches.push(batch);
        if n < 5 {
            let [gate] = gates(&env, [n]);
            let batch = batches.last_mut().unwrap();
            tokio::select! {
                _ = batch => panic!("not held"),
                _ = gate.reached.notified() => {}
            }
        } else {
            let batch = batches.last_mut().unwrap();
            let nothing = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(nothing);
            assert!(batch.as_mut().poll(&mut cx).is_pending());
        }
    }
    let copy = env.disk_page(0, 64).await;
    assert_eq!(FilHeader::of(&copy[..]).page_no.get(), 3);
    let mut third = batches.pop().unwrap();
    let _second = batches.pop().unwrap();
    let first = batches.pop().unwrap();
    let cell = Arc::new(parking_lot::Mutex::new(None));
    let (fil, rt) = (env.fil.clone(), tokio::runtime::Handle::current());
    let seen = Arc::new(parking_lot::Mutex::new(None));
    let (cell2, seen2) = (cell.clone(), seen.clone());
    let waker =
        Arc::new(OnWake(parking_lot::Mutex::new(Some(Box::new(move || {
            *seen2.lock() = Some(fil.has_failed());
            let third = cell2.lock().take().unwrap();
            let other = std::thread::spawn(move || {
                rt.block_on(async {
                    let third: BoxFuture<_> = third;
                    let _ = timeout(Duration::from_millis(500), third).await;
                });
            });
            other.join().unwrap();
        })))));
    let waker = std::task::Waker::from(waker);
    let mut cx = std::task::Context::from_waker(&waker);
    assert!(third.as_mut().poll(&mut cx).is_pending());
    *cell.lock() = Some(third);
    tokio::task::block_in_place(|| drop(first));
    assert!(env.fil.has_failed());
    let copy = env.disk_page(0, 64).await;
    let page_no = FilHeader::of(&copy[..]).page_no.get();
    assert_eq!((*seen.lock(), page_no), (Some(true), 3));
}

/// The fsync of a table can't start any more, because the runtime has ended.
/// The page isn't durable, so this has to count as a failed fsync.
#[test]
fn an_fsync_after_the_end_of_the_runtime() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let handle = rt.handle().clone();
    let env = rt.block_on(async {
        let env = Env::new();
        let page = env.disk_page(SPACE, 3).await;
        env.put_disk_page(3, &page).await;
        env
    });
    rt.shutdown_timeout(Duration::from_secs(60));
    let _entered = handle.enter();
    let mut flush = std::pin::pin!(env.fil.flush(SPACE));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let r = flush.as_mut().poll(&mut cx);
    assert_eq!(r, std::task::Poll::Ready(Err(DbErr::Panic)));
    assert!(env.fil.has_failed());
}

/// The pages that a scan leaves behind are at the end of the LRU list, the
/// oldest last, except the one that somebody else has used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pages_of_an_ended_scan_go_first() {
    let env = Env::with_pages(900);
    // With an old part, and without one.
    for frames in [600, 256] {
        let c = BufPoolConfig { scan_pages: ScanMode::Own, ..cfg(frames) };
        let p = HashPool::new(c, env.deps()).unwrap();
        for n in 0..frames as u32 {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        }
        let own = p.begin_scan(frames + 1).unwrap();
        let ids = (700..708).map(pid).collect();
        assert_eq!(p.read_ahead(ids, Some(&own)).await.started, 8);
        p.wait_io_idle().await;
        drop(get(&p, 703, LatchMode::Shared).await.unwrap());
        drop(own);
        let order = p.debug_lru();
        let last = order.iter().rev().map(|(id, _)| id.page_no);
        let last: Vec<_> = last.take(8).collect();
        assert_eq!(last[..7], [700, 701, 702, 704, 705, 706, 707]);
        assert_ne!(last[7], 703);
        assert_eq!(order[order.len() - 1].1, frames == 600);
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

/// The read-ahead goes on with the few clean pages that it can evict, and
/// doesn't wait until dirty ones are written.
#[tokio::test]
async fn a_read_ahead_does_not_wait_for_writes() {
    let env = Env::with_pages(60);
    let c = BufPoolConfig { free_low_watermark: Some(0), ..cfg(32) };
    let p = HashPool::new(c, env.deps()).unwrap();
    for n in 0..24 {
        bump(&env, &p, n).await.unwrap();
    }
    let mut in_use = Vec::new();
    for n in 24..32 {
        in_use.push(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    in_use.truncate(6);
    let gate = Arc::new(WriteGate::default());
    *env.io.write_gate.lock() = Some(gate.clone());
    // It wants room for all of them.
    let ids = [40, 0, 1, 2, 3, 4, 5, 6].map(pid).to_vec();
    let r = timeout(Duration::from_secs(5), p.read_ahead(ids, None)).await;
    let r = r.expect("it waits for a write");
    assert_eq!((r.started, r.until), (1, 8));
    *env.io.write_gate.lock() = None;
    gate.open.notify_one();
    drop(in_use);
    HashFactory::quiescent(&p).await;
}

/// A scan that looks up a row moves the page to the front of the old ones, but
/// not again soon after that. For others the page stays an old one.
#[tokio::test]
async fn rows_of_a_scan_move_a_page_now_and_then() {
    let env = Env::with_pages(1700);
    let p = HashPool::new(cfg(800), env.deps()).unwrap();
    let read = async |pages: std::ops::Range<u32>| {
        for n in pages {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        }
    };
    let look_up = async || {
        let g = p.get(pid(1600), LatchMode::Shared, GetMode::ForRows).await;
        drop(g.unwrap().unwrap());
    };
    // How many of the old pages are in front of it.
    let rank = || {
        let old = p.debug_lru().into_iter().filter(|b| b.1);
        old.map(|b| b.0).position(|id| id == pid(1600)).unwrap()
    };
    read(0..900).await;
    p.read_ahead(vec![pid(1600)], None).await;
    p.wait_io_idle().await;
    read(900..940).await;
    let order = p.debug_lru();
    look_up().await;
    assert_eq!(p.debug_lru(), order, "it has just come in");
    read(940..1100).await;
    assert!(rank() > 100);
    look_up().await;
    // `Lru::insert_old` puts it behind the first one.
    assert_eq!(rank(), 1);
    read(1100..1140).await;
    let order = p.debug_lru();
    look_up().await;
    assert_eq!(p.debug_lru(), order, "it has just moved");
    read(1600..1601).await;
    assert_eq!(p.debug_lru()[0], (pid(1600), false));
    HashFactory::quiescent(&p).await;
}
