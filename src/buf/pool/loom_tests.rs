//! `loom` model checks of the state word + parking lot (design 6.3).
//!
//! Run with:
//! `RUSTFLAGS="--cfg bufpool_loom" cargo test --release --lib buf::pool::loom_tests`
//!
//! Properties of the latches: no lost wakeup (loom reports a deadlock if a parked task is
//! never woken), no double X, waiter bits clear once the queue is empty,
//! and cancellation handoff. Of the entries of `ArrayPool`: a page isn't
//! evicted while somebody has it pinned.

use loom::{future::block_on, sync::Arc, thread};

use super::{
    api::LatchMode::{self, Exclusive as X, Shared as S},
    array::{leave, try_pin},
    park::ParkingLot,
    sync::{AtomicU32, Ordering},
    word::{LockState, PageWord},
};

use std::future::Future;

/// Bounded exploration: every interleaving with at most 3 preemptions
/// (the loom docs' recommended bound; covers all the 2-3 step races of
/// the slow path).
fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
}

struct Lot {
    lot: ParkingLot,
    word: PageWord,
}

fn resident() -> Arc<Lot> {
    let l = Lot { lot: ParkingLot::new(1), word: PageWord::new() };
    assert!(l.word.claim());
    l.word.unlock_x();
    Arc::new(l)
}

fn release(l: &Lot, mode: LatchMode) {
    let old = if mode.is_x() { l.word.unlock_x() } else { l.word.unlock_s() };
    let freed = mode.is_x() || old.state() == LockState::Shared(1);
    if old.waiters() && freed {
        l.lot.unpark(&l.word);
    }
}

fn check_quiescent(l: &Lot) {
    let w = l.word.load();
    assert_eq!(w.state(), LockState::Unlocked);
    assert!(!w.waiters() && !w.x_waiting(), "{w:?}");
    assert_eq!(l.lot.waiter_count(), 0);
}

#[test]
fn x_x_no_lost_wakeup_no_double_x() {
    model(|| {
        let l = resident();
        let inside = Arc::new(loom::sync::atomic::AtomicUsize::new(0));
        let ths: Vec<_> = (0..2)
            .map(|_| {
                let (l, inside) = (l.clone(), inside.clone());
                thread::spawn(move || {
                    block_on(l.lot.latch(&l.word, X)).unwrap();
                    assert_eq!(
                        inside.fetch_add(
                            1,
                            loom::sync::atomic::Ordering::SeqCst
                        ),
                        0
                    );
                    inside.fetch_sub(1, loom::sync::atomic::Ordering::SeqCst);
                    release(&l, X);
                })
            })
            .collect();
        for t in ths {
            t.join().unwrap();
        }
        check_quiescent(&l);
    });
}

#[test]
fn s_x_s_writer_priority_handoff() {
    model(|| {
        let l = resident();
        block_on(l.lot.latch(&l.word, S)).unwrap();
        let lx = l.clone();
        let tx = thread::spawn(move || {
            block_on(lx.lot.latch(&lx.word, X)).unwrap();
            release(&lx, X);
        });
        let ls = l.clone();
        let ts = thread::spawn(move || {
            block_on(ls.lot.latch(&ls.word, S)).unwrap();
            release(&ls, S);
        });
        release(&l, S);
        tx.join().unwrap();
        ts.join().unwrap();
        check_quiescent(&l);
    });
}

#[test]
fn cancelled_waiter_hands_over() {
    model(|| {
        let l = resident();
        block_on(l.lot.latch(&l.word, X)).unwrap();
        // A waiter that is polled once (it may park) and then cancelled.
        let lc = l.clone();
        let tc = thread::spawn(move || {
            let mut f = Box::pin(lc.lot.latch(&lc.word, X));
            let w = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(w);
            if f.as_mut().poll(&mut cx).is_ready() {
                release(&lc, X);
            }
            drop(f);
        });
        let lw = l.clone();
        let tw = thread::spawn(move || {
            block_on(lw.lot.latch(&lw.word, X)).unwrap();
            release(&lw, X);
        });
        release(&l, X);
        tc.join().unwrap();
        tw.join().unwrap();
        check_quiescent(&l);
    });
}

/// One task pins a frame through its entry, while another evicts the page
/// in it, writes to the frame and lets go of it. Only the two fences decide
/// who of them has it, and loom reports it if both use it.
#[test]
fn a_page_is_pinned_or_evicted() {
    struct Pool {
        entry: AtomicU32,
        fix: AtomicU32,
        frame: loom::cell::UnsafeCell<u32>,
    }
    const FRAME: u32 = 3;
    model(|| {
        let p = Arc::new(Pool {
            entry: AtomicU32::new(FRAME + 1),
            fix: AtomicU32::new(0),
            frame: loom::cell::UnsafeCell::new(7),
        });
        let p2 = p.clone();
        let reader = thread::spawn(move || {
            let pin = |b| {
                assert_eq!(b, FRAME);
                p2.fix.fetch_add(1, Ordering::AcqRel);
            };
            if let Some(Some(_)) = try_pin(&p2.entry, pin) {
                // SAFETY: loom checks that nobody writes to it.
                p2.frame.with(|f| assert_eq!(unsafe { *f }, 7));
                p2.fix.fetch_sub(1, Ordering::AcqRel);
            }
        });
        let is_pinned = || p.fix.load(Ordering::Acquire) != 0;
        if leave(&p.entry, FRAME, is_pinned) {
            // SAFETY: loom checks that nobody reads it.
            p.frame.with_mut(|f| unsafe { *f = 0 });
            p.entry.store(0, Ordering::Release);
        }
        reader.join().unwrap();
    });
}
