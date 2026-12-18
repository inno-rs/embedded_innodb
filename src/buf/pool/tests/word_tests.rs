//! Every transition of the state-word table (design 3.1).

use crate::buf::pool::word::*;

const L_SHIFT: u32 = 48;
/// Iterations per thread (smaller under Miri).
const N: usize = if cfg!(miri) { 50 } else { 10_000 };

fn word(lock: u16, w: bool, xw: bool, v: u64) -> PageWord {
    PageWord::from_raw(
        (u64::from(lock) << L_SHIFT)
            | if w { W_BIT } else { 0 }
            | if xw { XW_BIT } else { 0 }
            | v,
    )
}

#[test]
fn all_zero_is_evicted() {
    let w = PageWord::new();
    let s = w.load();
    assert_eq!(s.raw(), 0);
    assert_eq!(s.state(), LockState::Evicted);
    assert!(s.is_evicted());
    assert_eq!(w.try_lock_s(), TryLock::Evicted);
    assert_eq!(w.try_lock_x(), TryLock::Evicted);
}

#[test]
fn decode_lock_field() {
    let cases = [
        (0u16, LockState::Evicted),
        (1, LockState::Unlocked),
        (2, LockState::Shared(1)),
        (0xFFFB, LockState::Shared(MAX_SHARED)),
        (0xFFFC, LockState::Marked),
        (0xFFFD, LockState::Exclusive),
        (0xFFFE, LockState::Reserved(0xFFFE)),
        (0xFFFF, LockState::Reserved(0xFFFF)),
    ];
    for (l, st) in cases {
        assert_eq!(word(l, false, false, 7).load().state(), st, "{l:#x}");
    }
    assert_eq!(MAX_SHARED, 65_530);
}

#[test]
fn s_acquire_from_unlocked_marked_shared() {
    for from in [1u16, 0xFFFC] {
        let w = word(from, false, false, 5);
        assert_eq!(w.try_lock_s(), TryLock::Acquired);
        assert_eq!(w.load().state(), LockState::Shared(1));
        assert_eq!(w.load().version(), 5, "S acquire keeps the version");
    }
    let w = word(3, false, false, 5); // SHARED(2)
    assert_eq!(w.try_lock_s(), TryLock::Acquired);
    assert_eq!(w.load().state(), LockState::Shared(3));
}

#[test]
fn s_acquire_refused_when_saturated_exclusive_or_xw() {
    assert_eq!(word(0xFFFB, false, false, 0).try_lock_s(), TryLock::Busy);
    assert_eq!(word(0xFFFD, false, false, 0).try_lock_s(), TryLock::Busy);
    // Writer priority: XW blocks new S, even on an unlocked word.
    let w = word(1, true, true, 0);
    assert_eq!(w.try_lock_s(), TryLock::Busy);
    // ...but a granted waiter may take it.
    assert_eq!(w.try_lock_s_inner(true), TryLock::Acquired);
    assert!(w.load().waiters() && w.load().x_waiting(), "bits preserved");
}

#[test]
fn s_release() {
    let w = word(3, true, false, 9); // SHARED(2), W
    let old = w.unlock_s();
    assert_eq!(old.state(), LockState::Shared(2));
    assert_eq!(w.load().state(), LockState::Shared(1));
    w.unlock_s();
    assert_eq!(w.load().state(), LockState::Unlocked);
    assert_eq!(w.load().version(), 9, "S release keeps the version");
    assert!(w.load().waiters(), "W preserved");
}

#[test]
#[should_panic(expected = "not held shared")]
fn s_release_unlocked_panics() {
    word(1, false, false, 0).unlock_s();
}

#[test]
fn x_acquire_and_release_bumps_version() {
    for from in [1u16, 0xFFFC] {
        let w = word(from, false, false, 41);
        assert_eq!(w.try_lock_x(), TryLock::Acquired);
        assert_eq!(w.load().state(), LockState::Exclusive);
        assert_eq!(w.load().version(), 41);
        let old = w.unlock_x();
        assert_eq!(old.state(), LockState::Exclusive);
        assert_eq!(w.load().state(), LockState::Unlocked);
        assert_eq!(w.load().version(), 42);
    }
    // X ignores XW (only S is held back) but needs zero holders.
    assert_eq!(word(1, true, true, 0).try_lock_x(), TryLock::Acquired);
    assert_eq!(word(2, false, false, 0).try_lock_x(), TryLock::Busy);
    assert_eq!(word(0xFFFD, false, false, 0).try_lock_x(), TryLock::Busy);
}

#[test]
fn version_wraps_at_46_bits() {
    let w = word(0xFFFD, true, false, VERSION_MASK);
    w.unlock_x();
    let s = w.load();
    assert_eq!(s.version(), 0);
    assert_eq!(s.state(), LockState::Unlocked);
    assert!(s.waiters(), "wrap must not spill into W");
}

#[test]
fn miss_claim_and_evict() {
    let w = word(0, false, false, 17);
    assert!(w.claim());
    assert_eq!(w.load().state(), LockState::Exclusive);
    assert_eq!(w.load().version(), 17, "claim keeps the version");
    assert!(!w.claim(), "claim needs EVICTED");
    let old = w.evict();
    assert_eq!(old.state(), LockState::Exclusive);
    assert_eq!(w.load().state(), LockState::Evicted);
    assert_eq!(w.load().version(), 18, "evict bumps the version");
    assert!(word(1, false, false, 0).load().state() != LockState::Evicted);
    assert!(!word(1, false, false, 0).claim());
}

#[test]
#[should_panic(expected = "not held exclusively")]
fn evict_requires_x() {
    word(1, false, false, 0).evict();
}

#[test]
fn mark_only_from_unlocked() {
    let w = word(1, false, false, 3);
    assert!(w.mark());
    assert_eq!(w.load().state(), LockState::Marked);
    assert!(!w.mark());
    assert!(!word(2, false, false, 0).mark());
    assert!(!word(0, false, false, 0).mark());
    // A marked page is unmarked by its next access.
    assert_eq!(w.try_lock_s(), TryLock::Acquired);
    assert_eq!(w.load().state(), LockState::Shared(1));
}

#[test]
fn waiter_bits() {
    let w = word(0xFFFD, false, false, 1);
    let cur = w.load();
    assert!(w.set_waiting(cur, true).is_ok());
    assert!(w.load().waiters() && w.load().x_waiting());
    w.set_waiter_bits(true, false);
    assert!(w.load().waiters() && !w.load().x_waiting());
    w.set_waiter_bits(false, false);
    assert_eq!(w.load().raw() & (W_BIT | XW_BIT), 0);
    assert_eq!(w.load().state(), LockState::Exclusive);
    // set_waiting fails if the word changed underneath.
    let stale = w.load();
    w.unlock_x();
    assert!(w.set_waiting(stale, false).is_err());
}

#[test]
fn concurrent_s_counts_are_exact() {
    let w = std::sync::Arc::new(word(1, false, false, 0));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let w = w.clone();
            std::thread::spawn(move || {
                for _ in 0..N {
                    assert_eq!(w.try_lock_s(), TryLock::Acquired);
                    w.unlock_s();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(w.load().state(), LockState::Unlocked);
}

#[test]
fn x_is_mutually_exclusive_across_threads() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let w = std::sync::Arc::new(word(1, false, false, 0));
    let inside = std::sync::Arc::new(AtomicU64::new(0));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (w, inside) = (w.clone(), inside.clone());
            std::thread::spawn(move || {
                let mut got = 0;
                while got < N / 5 {
                    if w.try_lock_x() == TryLock::Acquired {
                        assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                        inside.fetch_sub(1, Ordering::SeqCst);
                        w.unlock_x();
                        got += 1;
                    } else {
                        std::hint::spin_loop();
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(w.load().version(), 8 * (N / 5) as u64);
}
