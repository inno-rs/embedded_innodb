//! Parking lot: wakeups, writer priority, cancellation, stress.

use std::{
    future::Future,
    pin::pin,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use crate::buf::pool::{
    api::LatchMode::{self, Exclusive as X, Shared as S},
    core::PoolCore,
    park::Evicted,
    word::{LockState, PageWord, TryLock},
};

/// A core with `n` resident, unlocked frames.
pub(super) fn resident_core(n: usize) -> Arc<PoolCore> {
    let core = Arc::new(PoolCore::new(n, 4));
    for b in 0..n as u32 {
        assert!(core.word(b).claim());
        core.release(b, X);
    }
    core
}

fn poll_once<F: Future>(f: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}

pub(super) fn assert_quiescent(core: &PoolCore) {
    assert_eq!(core.lot.waiter_count(), 0, "parked waiters remain");
    for b in 0..core.len() as u32 {
        let w = core.word(b).load();
        assert!(!w.waiters() && !w.x_waiting(), "frame {b}: bits {w:?}");
        assert!(
            matches!(
                w.state(),
                LockState::Unlocked | LockState::Marked | LockState::Evicted
            ),
            "frame {b} still latched: {w:?}"
        );
    }
}

#[test]
fn uncontended_is_immediate() {
    let core = resident_core(1);
    let mut f = pin!(core.latch(0, S));
    assert_eq!(poll_once(f.as_mut()), Poll::Ready(Ok(())));
    let mut g = pin!(core.latch(0, S));
    assert_eq!(poll_once(g.as_mut()), Poll::Ready(Ok(())));
    core.release(0, S);
    core.release(0, S);
    let mut x = pin!(core.latch(0, X));
    assert_eq!(poll_once(x.as_mut()), Poll::Ready(Ok(())));
    core.release(0, X);
    assert_quiescent(&core);
}

/// A writer that sleeps keeps no reader out. But once it was woken in vain, new
/// readers wait behind it (D18).
#[test]
fn a_writer_woken_in_vain_stops_new_readers() {
    let core = resident_core(1);
    let mut s1 = pin!(core.latch(0, S));
    assert!(poll_once(s1.as_mut()).is_ready());
    let mut x = pin!(core.latch(0, X));
    assert!(poll_once(x.as_mut()).is_pending());
    let w = core.word(0).load();
    assert!(w.waiters() && !w.x_waiting());
    // The holder leaves, and another reader comes before the writer runs.
    core.release(0, S);
    assert_eq!(core.word(0).try_lock_s(), TryLock::Acquired);
    assert!(poll_once(x.as_mut()).is_pending());
    assert!(core.word(0).load().x_waiting());
    let mut s2 = pin!(core.latch(0, S));
    assert!(poll_once(s2.as_mut()).is_pending());
    assert_eq!(core.word(0).try_lock_s(), TryLock::Busy);
    // Releasing the S holder hands the latch to X.
    core.release(0, S);
    assert_eq!(poll_once(x.as_mut()), Poll::Ready(Ok(())));
    assert!(poll_once(s2.as_mut()).is_pending());
    core.release(0, X);
    assert_eq!(poll_once(s2.as_mut()), Poll::Ready(Ok(())));
    core.release(0, S);
    assert_quiescent(&core);
}

/// Readers follow each other without a gap, so the writer is never woken. After
/// a while it keeps new ones out all the same.
#[test]
fn a_writer_that_has_waited_for_long_stops_new_readers() {
    let core = resident_core(1);
    assert_eq!(core.word(0).try_lock_s(), TryLock::Acquired);
    let mut x = pin!(core.latch(0, X));
    assert!(poll_once(x.as_mut()).is_pending());
    assert_eq!(core.word(0).try_lock_s(), TryLock::Acquired);
    std::thread::sleep(Duration::from_millis(1));
    core.release(0, S);
    assert!(core.word(0).load().x_waiting());
    assert_eq!(core.word(0).try_lock_s(), TryLock::Busy);
    core.release(0, S);
    assert_eq!(poll_once(x.as_mut()), Poll::Ready(Ok(())));
    core.release(0, X);
    assert_quiescent(&core);
}

#[test]
fn s_waiters_queued_before_x_are_granted() {
    let core = resident_core(1);
    let mut x1 = pin!(core.latch(0, X));
    assert!(poll_once(x1.as_mut()).is_ready());
    let mut s = pin!(core.latch(0, S));
    assert!(poll_once(s.as_mut()).is_pending());
    let mut x2 = pin!(core.latch(0, X));
    assert!(poll_once(x2.as_mut()).is_pending());
    std::thread::sleep(Duration::from_millis(1));
    core.release(0, X);
    // S was first in the queue: granted although XW is set.
    assert!(core.word(0).load().x_waiting());
    assert_eq!(poll_once(s.as_mut()), Poll::Ready(Ok(())));
    assert!(poll_once(x2.as_mut()).is_pending());
    core.release(0, S);
    assert_eq!(poll_once(x2.as_mut()), Poll::Ready(Ok(())));
    core.release(0, X);
    assert_quiescent(&core);
}

#[test]
fn cancel_parked_waiter_clears_bits() {
    let core = resident_core(1);
    let mut s = pin!(core.latch(0, S));
    assert!(poll_once(s.as_mut()).is_ready());
    {
        let mut x = pin!(core.latch(0, X));
        assert!(poll_once(x.as_mut()).is_pending());
        // Woken in vain.
        core.release(0, S);
        assert_eq!(core.word(0).try_lock_s(), TryLock::Acquired);
        assert!(poll_once(x.as_mut()).is_pending());
        assert!(core.word(0).load().x_waiting());
    } // dropped while parked
    let w = core.word(0).load();
    assert!(!w.waiters() && !w.x_waiting(), "{w:?}");
    assert_eq!(core.lot.waiter_count(), 0);
    // New S is no longer held back.
    let mut s2 = pin!(core.latch(0, S));
    assert!(poll_once(s2.as_mut()).is_ready());
    core.release(0, S);
    core.release(0, S);
    assert_quiescent(&core);
}

#[test]
fn cancel_notified_waiter_passes_notification_on() {
    let core = resident_core(1);
    let mut h = pin!(core.latch(0, X));
    assert!(poll_once(h.as_mut()).is_ready());
    let mut a = Box::pin(core.latch(0, X));
    assert!(poll_once(a.as_mut()).is_pending());
    let mut b = pin!(core.latch(0, X));
    assert!(poll_once(b.as_mut()).is_pending());
    core.release(0, X); // notifies `a` (head)
    drop(a); // notified but never acquired: must hand over to `b`
    assert_eq!(poll_once(b.as_mut()), Poll::Ready(Ok(())));
    core.release(0, X);
    assert_quiescent(&core);
}

#[test]
fn eviction_wakes_everyone_with_evicted() {
    let core = resident_core(1);
    let mut h = pin!(core.latch(0, X));
    assert!(poll_once(h.as_mut()).is_ready());
    let mut s = pin!(core.latch(0, S));
    let mut x = pin!(core.latch(0, X));
    assert!(poll_once(s.as_mut()).is_pending());
    assert!(poll_once(x.as_mut()).is_pending());
    core.evict_word(0);
    assert_eq!(poll_once(s.as_mut()), Poll::Ready(Err(Evicted)));
    assert_eq!(poll_once(x.as_mut()), Poll::Ready(Err(Evicted)));
    assert_quiescent(&core);
    let mut late = pin!(core.latch(0, S));
    assert_eq!(poll_once(late.as_mut()), Poll::Ready(Err(Evicted)));
}

/// Stress sizes (much smaller under Miri, which is ~1000x slower).
const TASKS: usize = if cfg!(miri) { 4 } else { 64 };
const ITERS: usize = if cfg!(miri) { 10 } else { 400 };

/// Hold-and-check stress: S holders never coexist with an X holder.
async fn stress(
    core: Arc<PoolCore>,
    tasks: usize,
    iters: usize,
    cancel: bool,
) {
    let n = core.len();
    let state: Arc<Vec<AtomicI64>> =
        Arc::new((0..n).map(|_| AtomicI64::new(0)).collect());
    let mut hs = Vec::new();
    for t in 0..tasks {
        let (core, state) = (core.clone(), state.clone());
        hs.push(tokio::spawn(async move {
            let mut rng = t as u64 * 7919 + 1;
            let mut next = move || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };
            for _ in 0..iters {
                let b = (next() % n as u64) as u32;
                let mode: LatchMode = if next() % 4 == 0 { X } else { S };
                let fut = core.latch(b, mode);
                let got = if cancel && next() % 3 == 0 {
                    // Cancel at a random point: right away or after a yield.
                    tokio::time::timeout(
                        Duration::from_micros(next() % 50),
                        fut,
                    )
                    .await
                    .ok()
                } else {
                    Some(fut.await)
                };
                let Some(r) = got else { continue };
                r.expect("never evicted here");
                let st = &state[b as usize];
                if mode.is_x() {
                    assert_eq!(st.swap(-1, Ordering::SeqCst), 0);
                    tokio::task::yield_now().await;
                    assert_eq!(st.swap(0, Ordering::SeqCst), -1);
                } else {
                    assert!(st.fetch_add(1, Ordering::SeqCst) >= 0);
                    tokio::task::yield_now().await;
                    assert!(st.fetch_sub(1, Ordering::SeqCst) >= 1);
                }
                core.release(b, mode);
            }
        }));
    }
    for h in hs {
        h.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn stress_mixed_latches_no_deadlock() {
    let core = resident_core(4);
    tokio::time::timeout(
        Duration::from_secs(60),
        stress(core.clone(), TASKS, ITERS, false),
    )
    .await
    .expect("deadlock: stress did not finish");
    assert_quiescent(&core);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn stress_with_random_cancellation() {
    let core = resident_core(3);
    tokio::time::timeout(
        Duration::from_secs(60),
        stress(core.clone(), TASKS, ITERS, true),
    )
    .await
    .expect("deadlock: stress did not finish");
    assert_quiescent(&core);
}

/// Two descriptors of the vm pool exchange their pages all the time. Whoever
/// latches one has the page that it describes then (trees C4).
#[test]
fn a_latch_is_that_of_the_page_of_its_descriptor() {
    // SAFETY: the words live longer than the core, and nobody uses a frame.
    let core = unsafe { PoolCore::new_external(2, 1) };
    let words = [PageWord::new(), PageWord::new()];
    let bind = |first: usize| {
        for b in 0..2 {
            let word = &words[(first + b) % 2];
            assert!(word.claim());
            // SAFETY: X is held on the word, and nobody uses the frame.
            unsafe { core.bind(b as u32, word, NonNull::dangling()) };
        }
        core.release(0, X);
        core.release(1, X);
    };
    bind(0);
    let ended = AtomicBool::new(false);
    let n_latched = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                while !ended.load(Ordering::Relaxed) {
                    for b in 0..2 {
                        if core.try_lock(b, S) == TryLock::Acquired {
                            let state = core.word(b).load().state();
                            let shared = matches!(state, LockState::Shared(_));
                            // The other threads end, too.
                            ended.fetch_or(!shared, Ordering::Relaxed);
                            assert!(shared, "{state:?}");
                            core.release(b, S);
                            n_latched.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
        let mut first = 0;
        while n_latched.load(Ordering::Relaxed) < 200_000
            && !ended.load(Ordering::Relaxed)
        {
            for b in 0..2 {
                while core.try_lock(b, X) != TryLock::Acquired {
                    if ended.load(Ordering::Relaxed) {
                        return;
                    }
                }
            }
            for b in 0..2 {
                let word = core.word(b);
                core.unbind(b);
                word.evict();
            }
            first = 1 - first;
            bind(first);
        }
        ended.store(true, Ordering::Relaxed);
    });
}
