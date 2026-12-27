//! The contract of [`BufferPool::resize`] for the pools that can do it.
//! [`resize_suite!`] runs all of it on one factory; the part that is the same
//! for pools with a fixed size is in the conformance suite.

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Waker},
    time::Duration,
};

use super::conformance::{
    COUNTER, Env, NoTimer, PoolFactory, SPACE, WriteGate, at_once, bump, cfg,
    counter, get, pid,
};
use crate::{
    buf::pool::{
        BufPoolConfig, BufferPool, GetMode, LatchMode, PageGuard, ResizeError,
        ShutdownFlush, runtime::TokioRuntime,
    },
    innodb::innodb0types::Lsn,
};

/// How long a test waits for something that has to happen.
const LONG: Duration = Duration::from_secs(60);

/// A pool of 128 pages that can have up to 200, and that gives up after
/// `alloc_wait`.
fn make<F: PoolFactory>(env: &Env, alloc_wait: Duration) -> F::P {
    let c = BufPoolConfig { max_frames: 200, alloc_wait, ..cfg(128) };
    F::make(env, c, env.deps())
}

/// Latches the pages `pages`, so that they can't leave the pool.
async fn hold<P: BufferPool>(
    p: &P,
    pages: std::ops::Range<u32>,
) -> Vec<PageGuard<'_>> {
    let mut held = Vec::new();
    for n in pages {
        held.push(get(p, n, LatchMode::Shared).await.unwrap());
    }
    held
}

/// Polls `f` once. It has to wait.
fn begin<T>(f: std::pin::Pin<&mut impl Future<Output = T>>) {
    let mut cx = Context::from_waker(Waker::noop());
    assert!(f.poll(&mut cx).is_pending(), "ends at once");
}

/// The pool has `n` pages, and all of them can be used at the same time.
async fn has_pages<F: PoolFactory>(p: &F::P, n: u32) {
    assert_eq!(p.stats().pages_total, n as usize);
    let held = tokio::time::timeout(LONG, hold(p, 0..n)).await;
    let held = held.expect("pages are missing");
    assert_eq!(p.stats().pages_data, n as usize);
    drop(held);
    F::quiescent(p).await;
}

pub(crate) async fn a_pool_grows_at_once<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig { max_frames: 200, ..cfg(128) };
    let mut deps = env.deps();
    deps.runtime = Arc::new(NoTimer(TokioRuntime::current()));
    let p = F::make(&env, c, deps);
    let held = hold(&p, 0..128).await;
    // It gets one of the new frames, and only the resize can wake it.
    let read = tokio::time::timeout(LONG, get(&p, 150, LatchMode::Shared));
    let (page, ()) = tokio::join!(read, async {
        while p.stats().waited_for_free == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(at_once(p.resize(200)), Ok(()));
    });
    drop((page.expect("nobody woke the reader").unwrap(), held));
    has_pages::<F>(&p, 200).await;
}

pub(crate) async fn a_shrink_writes_changed_pages<F: PoolFactory>() {
    let env = Env::new();
    let p = make::<F>(&env, LONG);
    for n in 0..128 {
        bump(&env, &p, n).await.unwrap();
    }
    // These stay where they are.
    let held = hold(&p, 20..30).await;
    let at: Vec<_> = held.iter().map(|g| g.as_ref().as_ptr()).collect();
    p.resize(64).await.unwrap();
    let st = p.stats();
    assert_eq!(st.pages_total, 64);
    assert!(st.pages_data + st.pages_free <= 64, "{st:?}");
    for (g, at) in held.iter().zip(at) {
        assert_eq!((g.as_ref().as_ptr(), counter(g.as_ref())), (at, 1));
    }
    for n in 0..128 {
        if !p.peek(pid(n)) {
            assert_eq!(counter(&env.disk_page(SPACE, n).await), 1, "page {n}");
        }
    }
    drop(held);
    has_pages::<F>(&p, 64).await;
    for n in 0..128 {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(counter(g.as_ref()), 1, "page {n}");
    }
    // The frames out of use can be used again.
    p.resize(128).await.unwrap();
    has_pages::<F>(&p, 128).await;
}

pub(crate) async fn pages_in_use_stop_a_shrink<F: PoolFactory>() {
    let env = Env::new();
    let p = make::<F>(&env, Duration::from_millis(200));
    let held = hold(&p, 0..100).await;
    let r = p.resize(64).await;
    assert_eq!(r, Err(ResizeError::Busy { missing: 36 }));
    // Nothing is lost, also not for those that still hold their pages.
    let rest = hold(&p, 100..128).await;
    drop((held, rest));
    has_pages::<F>(&p, 128).await;
    p.resize(64).await.unwrap();
    has_pages::<F>(&p, 64).await;
}

/// Also when the future of the first one is dropped.
pub(crate) async fn one_resize_at_a_time<F: PoolFactory>() {
    let env = Env::new();
    let p = make::<F>(&env, LONG);
    let held = hold(&p, 0..100).await;
    {
        let mut first = pin!(p.resize(64));
        begin(first.as_mut());
        for n in [0, 64, 100, 128, 200, usize::MAX] {
            let r = at_once(p.resize(n));
            assert_eq!(r, Err(ResizeError::InProgress), "{n} pages");
        }
        // Until the end the pool has its old size.
        assert_eq!(p.stats().pages_total, 128);
        assert_eq!(p.resize_limits(), Ok(64..=200));
    }
    let rest = hold(&p, 100..128).await;
    drop((held, rest));
    has_pages::<F>(&p, 128).await;
    p.resize(64).await.unwrap();
    has_pages::<F>(&p, 64).await;
}

/// A dropped shrink wakes the readers that wait for one of its frames.
pub(crate) async fn a_dropped_shrink_wakes_readers<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig { alloc_wait: LONG, ..cfg(128) };
    let mut deps = env.deps();
    deps.runtime = Arc::new(NoTimer(TokioRuntime::current()));
    let p = F::make(&env, c, deps);
    let held = hold(&p, 0..100).await;
    let mut shrink = Box::pin(p.resize(64));
    begin(shrink.as_mut());
    // It has the 28 free ones.
    assert_eq!(p.stats().pages_free, 0);
    let read = tokio::time::timeout(LONG / 2, get(&p, 150, LatchMode::Shared));
    let (page, ()) = tokio::join!(read, async {
        while p.stats().waited_for_free == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(shrink);
    });
    drop((page.expect("nobody woke the reader").unwrap(), held));
    has_pages::<F>(&p, 128).await;
}

/// A shrink needs the pages that the log's preflush is writing. The end of
/// that batch wakes it.
pub(crate) async fn a_shrink_meets_a_preflush<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig { alloc_wait: LONG, ..cfg(128) };
    let mut deps = env.deps();
    deps.runtime = Arc::new(NoTimer(TokioRuntime::current()));
    let p = F::make(&env, c, deps);
    for n in 0..64 {
        bump(&env, &p, n).await.unwrap();
    }
    let held = hold(&p, 64..128).await;
    let gate = Arc::new(WriteGate::default());
    *env.io.write_gate.lock() = Some(gate.clone());
    at_once(p.preflush(Lsn::MAX, false)).unwrap();
    gate.reached.notified().await;
    let mut shrink = Box::pin(p.resize(64));
    let early = tokio::time::timeout(Duration::from_millis(20), &mut shrink);
    assert!(early.await.is_err(), "the pages are being written");
    gate.open.notify_one();
    let end = tokio::time::timeout(LONG / 2, shrink).await;
    end.expect("nobody woke the shrink").unwrap();
    drop(held);
    let st = p.stats();
    assert_eq!((st.pages_total, st.pages_dirty), (64, 0));
    F::quiescent(&p).await;
}

/// A shutdown ends a shrink, also one that nobody polls, and waits for what
/// it is writing.
pub(crate) async fn a_shutdown_ends_a_shrink<F: PoolFactory>() {
    let env = Env::new();
    let p = make::<F>(&env, LONG);
    for n in 0..128 {
        bump(&env, &p, n).await.unwrap();
    }
    let gate = Arc::new(WriteGate::default());
    *env.io.write_gate.lock() = Some(gate.clone());
    let mut shrink = Box::pin(p.resize(64));
    begin(shrink.as_mut());
    gate.reached.notified().await;
    let mut shutdown = Box::pin(p.shutdown(ShutdownFlush::NoFlush));
    let early = tokio::time::timeout(Duration::from_millis(50), &mut shutdown);
    assert!(early.await.is_err(), "a page is still being written");
    gate.open.notify_one();
    let end = tokio::time::timeout(LONG, shutdown).await;
    end.expect("the shutdown waits for the shrink").unwrap();
    let written = p.stats().pages_written;
    let r = shrink.await;
    assert_eq!(r, Err(ResizeError::ShuttingDown));
    let st = p.stats();
    assert_eq!((st.pages_total, st.pages_written), (128, written));
    F::quiescent(&p).await;
}

/// The same while the shrink waits for pages that are in use.
pub(crate) async fn a_shutdown_wakes_a_shrink<F: PoolFactory>() {
    let env = Env::new();
    let c = BufPoolConfig { alloc_wait: LONG, ..cfg(128) };
    let mut deps = env.deps();
    deps.runtime = Arc::new(NoTimer(TokioRuntime::current()));
    let p = F::make(&env, c, deps);
    let held = hold(&p, 0..100).await;
    let shrink = tokio::time::timeout(LONG / 2, p.resize(64));
    let (r, ()) = tokio::join!(shrink, async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        p.shutdown(ShutdownFlush::Normal).await.unwrap();
    });
    let r = r.expect("nobody woke the shrink");
    assert_eq!(r, Err(ResizeError::ShuttingDown));
    drop(held);
    assert_eq!(p.stats().pages_total, 128);
    F::quiescent(&p).await;
}

pub(crate) async fn a_failed_write_stops_a_shrink<F: PoolFactory>() {
    let env = Env::new();
    let p = make::<F>(&env, LONG);
    for n in 0..128 {
        bump(&env, &p, n).await.unwrap();
    }
    env.io.fail_writes.store(true, Ordering::SeqCst);
    let r = p.resize(64).await;
    assert!(matches!(r, Err(ResizeError::Write(_))), "{r:?}");
    let st = p.stats();
    assert_eq!((st.pages_total, st.pages_dirty), (128, 128));
    env.io.fail_writes.store(false, Ordering::SeqCst);
    has_pages::<F>(&p, 128).await;
    p.resize(64).await.unwrap();
    for n in 0..128 {
        let g = get(&p, n, LatchMode::Shared).await.unwrap();
        assert_eq!(counter(g.as_ref()), 1, "page {n}");
    }
    F::quiescent(&p).await;
}

/// A reader that finds no frame for `alloc_wait` gets one of those that the
/// shrink holds, before it gives up.
pub(crate) async fn a_shrink_causes_no_error_elsewhere<F: PoolFactory>() {
    let env = Env::new();
    let p = make::<F>(&env, Duration::from_secs(1));
    let mut held = hold(&p, 0..100).await;
    let mut shrink = Box::pin(p.resize(64));
    begin(shrink.as_mut());
    let read = get(&p, 150, LatchMode::Shared);
    let (r, page, ()) = tokio::join!(&mut shrink, read, async {
        // The shrink gets this one, so it waits longer than the reader.
        tokio::time::sleep(Duration::from_millis(500)).await;
        held.pop();
    });
    drop(page.expect("the pool has 28 frames that nobody uses"));
    assert!(matches!(r, Err(ResizeError::Busy { .. })), "{r:?}");
    drop((shrink, held));
    has_pages::<F>(&p, 128).await;
}

/// Tasks that always want more frames than one round of evictions frees don't
/// stop a shrink, and it doesn't stop them.
pub(crate) async fn a_busy_pool_shrinks<F: PoolFactory>() {
    const PAGES: u32 = 1009;
    let env = Env::with_pages(PAGES);
    env.io.read_delay_us.store(1000, Ordering::SeqCst);
    let p = Arc::new(make::<F>(&env, Duration::from_secs(20)));
    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for t in 0..400u32 {
        let (p, done) = (p.clone(), done.clone());
        readers.push(tokio::spawn(async move {
            let mut n = t * 2;
            let mut reads = 0;
            while !done.load(Ordering::SeqCst) {
                n = (n + 101) % PAGES;
                drop(get(&*p, n, LatchMode::Shared).await.unwrap());
                reads += 1;
            }
            reads
        }));
    }
    for n in [64, 200, 64] {
        let evicted = p.stats().pages_evicted;
        while p.stats().pages_evicted < evicted + 500 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let r = tokio::time::timeout(LONG, p.resize(n)).await;
        assert_eq!(r.expect("the resize doesn't end"), Ok(()));
        assert_eq!(p.stats().pages_total, n);
    }
    done.store(true, Ordering::SeqCst);
    for r in readers {
        assert!(r.await.unwrap() > 0);
    }
    F::quiescent(&*p).await;
    has_pages::<F>(&p, 64).await;
}

/// The size changes all the time, and some resizes are dropped, while tasks
/// change pages. No change is lost.
pub(crate) async fn random_sizes_under_load<F: PoolFactory>() {
    const PAGES: u32 = 220;
    let env = Env::new();
    let mut deps = env.deps();
    deps.background_flusher = true;
    let c = BufPoolConfig {
        max_frames: 200,
        flush_interval: Duration::from_millis(5),
        ..cfg(128)
    };
    let p = Arc::new(F::make(&env, c, deps));
    let changes: Arc<Vec<AtomicU64>> =
        Arc::new((0..PAGES).map(|_| AtomicU64::new(0)).collect());
    let next = |rng: &mut u64| {
        *rng ^= *rng << 13;
        *rng ^= *rng >> 7;
        *rng ^= *rng << 17;
        *rng
    };
    let mut tasks = Vec::new();
    for t in 0..16u64 {
        let (p, wal) = (p.clone(), env.wal.clone());
        let changes = changes.clone();
        tasks.push(tokio::spawn(async move {
            let mut rng = t * 2654435761 + 7;
            for _ in 0..300 {
                let n = (next(&mut rng) % u64::from(PAGES)) as u32;
                let id = pid(n);
                let g = p.get(id, LatchMode::Exclusive, GetMode::Always);
                let mut g = g.await.unwrap().unwrap().into_write();
                let c = counter(g.as_ref()) + 1;
                let i = n as usize;
                assert_eq!(c, changes[i].fetch_add(1, Ordering::SeqCst) + 1);
                g.as_mut()[COUNTER..COUNTER + 8]
                    .copy_from_slice(&c.to_be_bytes());
                let (s, e) = wal.lsn.alloc(10);
                p.note_modification(&mut g, s, e);
                tokio::task::yield_now().await;
            }
        }));
    }
    let load = async {
        for t in tasks {
            t.await.unwrap();
        }
    };
    let mut load = pin!(tokio::time::timeout(LONG, load));
    let (mut size, mut done, mut dropped) = (128, 0, 0);
    let mut rng = 11;
    loop {
        let n = 64 + (next(&mut rng) % 137) as usize;
        let wait = Duration::from_micros(next(&mut rng) % 20_000);
        match tokio::time::timeout(wait, p.resize(n)).await {
            Ok(r) => {
                r.unwrap();
                size = n;
                done += 1;
            }
            Err(_) => dropped += 1,
        }
        assert_eq!(p.stats().pages_total, size);
        let pause = Duration::from_micros(200);
        if let Ok(r) = tokio::time::timeout(pause, load.as_mut()).await {
            r.expect("the load doesn't end");
            break;
        }
    }
    println!("{done} resizes, {dropped} dropped");
    assert!(done > 0);
    p.shutdown(ShutdownFlush::Normal).await.unwrap();
    F::quiescent(&*p).await;
    for (n, c) in changes.iter().enumerate() {
        let on_disk = counter(&env.disk_page(SPACE, n as u32).await);
        assert_eq!(on_disk, c.load(Ordering::SeqCst), "page {n}");
    }
}

/// What is computed from the size follows the current one: how much
/// `ensure_free` can free, and how many frames the flusher keeps free.
pub(crate) async fn limits_follow_the_size<F: PoolFactory>() {
    let env = Env::with_pages(1000);
    let mut deps = env.deps();
    deps.background_flusher = true;
    let c = BufPoolConfig {
        max_frames: 800,
        flush_interval: Duration::from_millis(5),
        ..cfg(64)
    };
    let p = F::make(&env, c, deps);
    assert_eq!(p.ensure_free(usize::MAX).await, Ok(64));
    p.resize(800).await.unwrap();
    for n in 0..100 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    assert_eq!(p.ensure_free(usize::MAX).await, Ok(800));
    for n in 0..795 {
        drop(get(&p, n, LatchMode::Shared).await.unwrap());
    }
    // It keeps a hundredth free. In a pool of 64 it would be 2.
    let kept_free = async {
        while p.stats().pages_free < 8 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let kept_free = tokio::time::timeout(LONG / 6, kept_free).await;
    kept_free.expect("too few free frames");
    p.shutdown(ShutdownFlush::Normal).await.unwrap();
    F::quiescent(&p).await;
}

/// Instantiates the tests for a factory whose pools can be resized.
#[macro_export]
macro_rules! resize_suite {
    ($factory:ty) => {
        $crate::resize_suite!(@t $factory;
            a_pool_grows_at_once,
            a_shrink_writes_changed_pages,
            pages_in_use_stop_a_shrink,
            one_resize_at_a_time,
            a_dropped_shrink_wakes_readers,
            a_shrink_meets_a_preflush,
            a_shutdown_ends_a_shrink,
            a_shutdown_wakes_a_shrink,
            a_failed_write_stops_a_shrink,
            a_shrink_causes_no_error_elsewhere,
            a_busy_pool_shrinks,
            random_sizes_under_load,
            limits_follow_the_size,
        );
    };
    (@t $factory:ty; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
            async fn $name() {
                $crate::buf::pool::tests::resize_tests::$name::<$factory>()
                    .await
            }
        )*
    };
}
