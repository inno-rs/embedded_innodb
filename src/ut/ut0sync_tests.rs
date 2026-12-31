use std::{
    sync::{
        Barrier,
        atomic::{AtomicU64, Ordering},
    },
    thread::{scope, sleep},
    time::Duration,
};

use super::{SPIN_LIMIT, SpinMutex};

/// The processor time of this thread.
fn cpu_time() -> Duration {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is valid for the write.
    let r =
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    assert_eq!(r, 0);
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

#[test]
fn a_thread_that_waits_for_long_sleeps() {
    let m = SpinMutex::new(0);
    scope(|s| {
        let mut guard = m.lock();
        let waiter = s.spawn(|| {
            let before = cpu_time();
            let seen = *m.lock();
            (seen, cpu_time() - before)
        });
        sleep(Duration::from_millis(300));
        *guard = 1;
        drop(guard);
        let (seen, used) = waiter.join().unwrap();
        assert_eq!(seen, 1);
        assert!(used < Duration::from_millis(50), "it spun for {used:?}");
    });
}

#[test]
fn only_one_thread_at_a_time_has_it() {
    let m = SpinMutex::new(0);
    scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..10_000 {
                    let mut n = m.lock();
                    let old = *n;
                    std::hint::spin_loop();
                    *n = old + 1;
                }
            });
        }
    });
    assert_eq!(*m.lock(), 40_000);
}

/// Whoever has the mutex takes it again right after the unlock, so the others
/// practically only get it if it is handed to them.
#[test]
fn a_thread_that_sleeps_gets_it_although_others_keep_taking_it() {
    const THREADS: u64 = 32;
    let m = SpinMutex::new(0);
    let most = AtomicU64::new(0);
    let start = Barrier::new(THREADS as usize);
    scope(|s| {
        for _ in 0..THREADS {
            s.spawn(|| {
                start.wait();
                let mut before = 0;
                while before < 10_000 {
                    let mut n = m.lock();
                    most.fetch_max(*n - before, Ordering::Relaxed);
                    *n += 1;
                    before = *n;
                    // Longer than a thread tries.
                    sleep(5 * SPIN_LIMIT);
                }
            });
        }
    });
    // It is taken about 10 times in the millisecond after which it is handed
    // to the next thread.
    let most = most.into_inner();
    assert!(most < THREADS * 100, "taken {most} times while a thread waited");
}

/// How often this thread has gone to sleep.
#[cfg(target_os = "linux")]
fn sleeps() -> i64 {
    // SAFETY: zeros are a valid `rusage`, which the call then fills.
    unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_THREAD, &mut u), 0);
        u.ru_nvcsw
    }
}

/// If each unlock woke a thread, each wait would sleep about 9 times.
#[cfg(target_os = "linux")]
#[test]
fn a_thread_is_seldom_woken_in_vain() {
    let m = SpinMutex::new(());
    let (waits, slept) = (AtomicU64::new(0), AtomicU64::new(0));
    scope(|s| {
        for _ in 0..32 {
            s.spawn(|| {
                for _ in 0..3_000 {
                    let before = sleeps();
                    let guard = m.lock();
                    let n = (sleeps() - before) as u64;
                    let start = std::time::Instant::now();
                    while start.elapsed() < Duration::from_micros(2) {
                        std::hint::spin_loop();
                    }
                    drop(guard);
                    waits.fetch_add((n > 0) as u64, Ordering::Relaxed);
                    slept.fetch_add(n, Ordering::Relaxed);
                }
            });
        }
    });
    let (waits, slept) = (waits.into_inner(), slept.into_inner());
    assert!(
        slept <= waits + waits / 2 + 32,
        "{waits} waits slept {slept} times"
    );
}
