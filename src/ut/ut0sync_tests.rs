use std::{
    thread::{scope, sleep},
    time::Duration,
};

use super::SpinMutex;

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
