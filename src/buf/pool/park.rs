//! Async parking lot for page latches (design 3.2, D5, D18).
//!
//! Tasks waiting for a [`PageWord`] park here, keyed by the word's address.
//! A bucket mutex (lock level L5, a leaf) protects the waiter queues and
//! serializes every change of the word's `W`/`XW` bits, so the invariant
//!
//! > under the bucket lock, `W` is set iff the bucket holds a waiter entry
//! > for the word, and `XW` is set iff one of those entries `blocks`
//!
//! holds whenever the lock is free. A waiter entry stays queued from the
//! first `Pending` until its future acquires, observes `EVICTED`, or is
//! dropped.
//!
//! An X waiter doesn't keep new readers out at first: it sleeps, and if it has
//! to be woken, the page would be free meanwhile and nobody could read it. Those
//! who try in vain then sleep as well, and so there are more and more sleepers.
//! It keeps them out as soon as it was woken in vain, or if it has waited for
//! [`PASSED_FOR`] and a reader leaves. So readers can't starve it.
//!
//! Wake policy ([`ParkingLot::unpark`]): if the oldest entry is X, notify
//! it; otherwise notify every S entry up to the first X entry. A notified
//! S entry is *granted*: it may acquire although `XW` is set (otherwise S
//! waiters queued before an X waiter could never run). Notified entries
//! that cannot acquire re-park, and a notified entry that is dropped passes
//! the notification on, so no wakeup is lost.
//!
//! Only `core::task::Waker` is used: the lot works with any executor and a
//! latch can be released from any thread.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

#[cfg(all(test, innodb_shuttle))]
use super::shuttle_tests;
use super::{
    meta::FrameMeta,
    sync::{AtomicU64, CachePadded, LockLevel, Mutex, OrderToken, Ordering},
    word::{L_EVICTED, LockState, MAX_SHARED, PageWord, TryLock, WordState},
};
#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{buf::pool::api::LatchMode, innodb::innodb0types::PageId};

/// How long new readers may pass a writer that sleeps.
#[cfg(not(any(innodb_shuttle, bufpool_loom)))]
const PASSED_FOR: Duration = Duration::from_micros(500);

/// When a waiter came.
#[cfg(not(any(innodb_shuttle, bufpool_loom)))]
#[derive(Debug)]
struct Since(Instant);

#[cfg(not(any(innodb_shuttle, bufpool_loom)))]
impl Since {
    fn now() -> Self {
        Self(Instant::now())
    }

    fn is_long_ago(&mut self) -> bool {
        self.0.elapsed() >= PASSED_FOR
    }
}

/// Shuttle and loom have no clock. There it is long ago when somebody has
/// asked for the third time.
#[cfg(any(innodb_shuttle, bufpool_loom))]
#[derive(Debug)]
struct Since(u32);

#[cfg(any(innodb_shuttle, bufpool_loom))]
impl Since {
    fn now() -> Self {
        Self(0)
    }

    fn is_long_ago(&mut self) -> bool {
        self.0 += 1;
        self.0 > 2
    }
}

/// How long a waiter that was woken in vain stays awake.
const SPIN_LIMIT: Duration = Duration::from_micros(20);

/// A waiter entry.
#[derive(Debug)]
struct Waiter {
    key: usize,
    id: u64,
    x: bool,
    /// An exclusive entry that new readers may not pass any more.
    blocks: bool,
    since: Since,
    notified: bool,
    waker: Waker,
}

#[derive(Debug, Default)]
struct Bucket {
    waiters: Vec<Waiter>,
}

impl Bucket {
    fn has_key(&self, key: usize) -> (bool, bool) {
        let mut any = false;
        let mut x = false;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::WRONG_PAGE) {
            let first = self.waiters.first();
            return (
                first.is_some_and(|w| w.key == key),
                first.is_some_and(|w| w.key == key && w.blocks),
            );
        }
        for w in self.waiters.iter().filter(|w| w.key == key) {
            any = true;
            x |= w.blocks;
        }
        (any, x)
    }

    /// Lets no new reader pass the first writer if that one has waited for long.
    /// Returns whether it does.
    fn stop_readers(&mut self, key: usize) -> bool {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::NEVER_STOPS_READERS) {
            return false;
        }
        let mut it = self.waiters.iter_mut().filter(|w| w.key == key && w.x);
        let Some(w) = it.next() else { return false };
        w.blocks |= w.since.is_long_ago();
        w.blocks
    }

    fn position(&self, id: u64) -> Option<usize> {
        self.waiters.iter().position(|w| w.id == id)
    }

    /// Notify per the wake policy (module docs); returns the wakers to
    /// call once the bucket lock is released.
    fn notify(&mut self, key: usize, all: bool, out: &mut Vec<Waker>) {
        fn wake(w: &mut Waiter, out: &mut Vec<Waker>) {
            if !w.notified {
                w.notified = true;
                out.push(w.waker.clone());
            }
        }
        let mut it = self.waiters.iter_mut().filter(|w| w.key == key);
        if all {
            it.for_each(|w| wake(w, out));
            return;
        }
        let Some(head) = it.next() else { return };
        let head_x = head.x;
        wake(head, out);
        if head_x {
            return;
        }
        for w in it {
            if w.x {
                break;
            }
            wake(w, out);
        }
    }
}

/// Outcome of a latch wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evicted;

/// The parking lot: a power-of-two array of buckets.
#[derive(Debug)]
pub struct ParkingLot {
    buckets: Box<[CachePadded<Mutex<Bucket>>]>,
    next_id: AtomicU64,
    /// An X waiter keeps new readers out from the start.
    writers_first: bool,
}

impl ParkingLot {
    /// A lot with at least `n` buckets (rounded up to a power of two).
    pub fn new(n: usize) -> Self {
        let n = n.max(1).next_power_of_two();
        Self {
            buckets: (0..n)
                .map(|_| CachePadded(Mutex::new(Bucket::default())))
                .collect(),
            next_id: AtomicU64::new(1),
            writers_first: false,
        }
    }

    /// A lot for latches that are seldom wanted exclusively, and that many
    /// readers have at any time: no new reader may pass a writer, or it would
    /// always have to wait for [`PASSED_FOR`].
    pub(crate) fn writers_first(n: usize) -> Self {
        Self { writers_first: true, ..Self::new(n) }
    }

    /// A lot sized for this machine: 4 buckets per CPU.
    pub fn for_host() -> Self {
        let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
        Self::new(4 * cpus)
    }

    fn bucket(&self, key: usize) -> &Mutex<Bucket> {
        // Fibonacci hashing of the address (words are 8-byte aligned).
        let h = ((key >> 3) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let i = (h >> 32) as usize & (self.buckets.len() - 1);
        &self.buckets[i].0
    }

    /// Wait for `mode` on `word`. The future resolves to `Ok(())` with the
    /// latch held, or `Err(Evicted)` if the word is (or becomes) `EVICTED`.
    pub fn latch<'a>(
        &'a self,
        word: &'a PageWord,
        mode: LatchMode,
    ) -> LatchFuture<'a> {
        let x = mode.is_x();
        LatchFuture { lot: self, word, x, page: None, state: State::Init }
    }

    /// [`latch`](Self::latch) for the page `id`, whose frame `meta`
    /// describes. The pin of a waiter doesn't keep a page from being
    /// discarded, so another page can take the frame before the waiter runs.
    /// The future never waits for that page: it resolves to `Err(Evicted)`.
    /// If it gets the latch, the caller has to check the page.
    pub(crate) fn latch_page<'a>(
        &'a self,
        word: &'a PageWord,
        mode: LatchMode,
        meta: &'a FrameMeta,
        id: PageId,
    ) -> LatchFuture<'a> {
        let mut wait = self.latch(word, mode);
        wait.page = Some((meta, id));
        wait
    }

    /// Release a latch held in `mode` on `word`, and wake the waiters that
    /// can go on then.
    #[inline]
    pub(crate) fn release(&self, word: &PageWord, mode: LatchMode) {
        let old = if mode.is_x() { word.unlock_x() } else { word.unlock_s() };
        if !old.waiters() {
            return;
        }
        let others_read = match old.state() {
            LockState::Shared(n) => {
                #[cfg(all(test, innodb_shuttle))]
                let n = n + bug_is_planted(shuttle_tests::LAST_ONE_IS_SILENT)
                    as u32;
                (2..MAX_SHARED).contains(&n)
            }
            _ => false,
        };
        if others_read && !old.x_waiting() {
            return self.stop_readers(word);
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::SILENT_RELEASE) && !mode.is_x() {
            return;
        }
        // An S release unparks only when it frees the word (X waiters
        // need zero holders; S waiters wait on X/XW or saturation).
        if mode.is_x()
            || matches!(
                old.state(),
                LockState::Shared(1) | LockState::Shared(MAX_SHARED)
            )
        {
            self.unpark(word);
        }
    }

    /// Called after a release whose previous word had `W`: wake per the
    /// policy (module docs), then fix the waiter bits.
    pub fn unpark(&self, word: &PageWord) {
        self.wake(word, false);
    }

    /// Called after an eviction whose previous word had `W`: wake every
    /// waiter (they will all observe `EVICTED`).
    pub fn unpark_all(&self, word: &PageWord) {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::SILENT_EVICTION) {
            return;
        }
        self.wake(word, true);
    }

    /// Readers follow each other without a gap. If a writer has waited for long,
    /// new ones have to wait for it from now on.
    #[cold]
    fn stop_readers(&self, word: &PageWord) {
        let key = word as *const PageWord as usize;
        let _o = OrderToken::new(LockLevel::Bucket);
        let mut b = self.bucket(key).lock();
        if b.stop_readers(key) {
            word.set_waiter_bits(true, true);
        }
    }

    fn wake(&self, word: &PageWord, all: bool) {
        let key = word as *const PageWord as usize;
        let mut wakers = Vec::new();
        {
            let _o = OrderToken::new(LockLevel::Bucket);
            let mut b = self.bucket(key).lock();
            b.notify(key, all, &mut wakers);
            b.stop_readers(key);
            let (any, x) = b.has_key(key);
            word.set_waiter_bits(any, x);
        }
        for w in wakers {
            w.wake();
        }
    }

    /// Number of parked entries (tests, quiescence checks).
    pub fn waiter_count(&self) -> usize {
        self.buckets.iter().map(|b| b.0.lock().waiters.len()).sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Init,
    Queued(u64),
    Done,
}

/// Future returned by [`ParkingLot::latch`]. Cancellation safe: dropping it
/// removes its waiter entry and, if it had been notified, passes the
/// notification on.
#[must_use = "futures do nothing unless polled"]
#[derive(Debug)]
pub struct LatchFuture<'a> {
    lot: &'a ParkingLot,
    word: &'a PageWord,
    x: bool,
    /// The page to wait for ([`ParkingLot::latch_page`]).
    page: Option<(&'a FrameMeta, PageId)>,
    state: State,
}

impl LatchFuture<'_> {
    /// Whether the frame holds another page, or none. A page that takes the
    /// frame is entered in `meta` before its word is claimed, so this is
    /// right for the state of the word that was loaded before.
    fn page_is_gone(&self) -> bool {
        self.page.is_some_and(|(meta, id)| meta.page_id() != Some(id))
    }

    fn try_acquire(&self, granted: bool) -> TryLock {
        if self.x {
            self.word.try_lock_x()
        } else {
            self.word.try_lock_s_inner(granted)
        }
    }

    fn acquirable(&self, w: WordState, granted: bool) -> bool {
        use super::word::LockState::*;
        match w.state() {
            Unlocked | Marked => self.x || granted || !w.x_waiting(),
            Shared(n) => {
                !self.x
                    && n < super::word::MAX_SHARED
                    && (granted || !w.x_waiting())
            }
            Evicted | Exclusive | Reserved(_) => false,
        }
    }
}

impl Future for LatchFuture<'_> {
    type Output = Result<(), Evicted>;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output> {
        let this = &mut *self;
        let was_queued = matches!(this.state, State::Queued(_));
        let mut r = this.poll_once(cx);
        // Shuttle and loom run nobody else meanwhile.
        let may_spin = !cfg!(any(innodb_shuttle, bufpool_loom));
        if may_spin && was_queued && r.is_pending() {
            // It was woken, but somebody was faster.
            let end = Instant::now() + SPIN_LIMIT;
            let mode = match this.x {
                true => LatchMode::Exclusive,
                false => LatchMode::Shared,
            };
            while r.is_pending() && Instant::now() < end {
                for _ in 0..20 {
                    std::hint::spin_loop();
                }
                if this.word.looks_free(mode, false) {
                    r = this.poll_once(cx);
                }
            }
        }
        r
    }
}

impl LatchFuture<'_> {
    fn poll_once(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Evicted>> {
        let this = self;
        match this.state {
            State::Done => panic!("LatchFuture polled after completion"),
            State::Init => match this.try_acquire(false) {
                TryLock::Acquired => {
                    this.state = State::Done;
                    return Poll::Ready(Ok(()));
                }
                TryLock::Evicted => {
                    this.state = State::Done;
                    return Poll::Ready(Err(Evicted));
                }
                TryLock::Busy => {}
            },
            State::Queued(_) => {}
        }

        // Slow path, under the bucket lock.
        let key = this.word as *const PageWord as usize;
        let mut wake_after: Vec<Waker> = Vec::new();
        let out = {
            let _o = OrderToken::new(LockLevel::Bucket);
            let mut b = this.lot.bucket(key).lock();
            let pos = match this.state {
                State::Queued(id) => b.position(id),
                _ => None,
            };
            let granted = pos.is_some_and(|i| b.waiters[i].notified);
            let mut cur = this.word.load();
            let mut blocks = false;
            let result = loop {
                if cur.lock_field() == L_EVICTED {
                    break Some(Err(Evicted));
                }
                if this.acquirable(cur, granted) {
                    match this.try_acquire(granted) {
                        TryLock::Acquired => break Some(Ok(())),
                        TryLock::Evicted => break Some(Err(Evicted)),
                        TryLock::Busy => {
                            cur = this.word.load();
                            continue;
                        }
                    }
                }
                if this.page_is_gone() {
                    break Some(Err(Evicted));
                }
                // Who was woken in vain keeps new readers out from now on.
                let in_vain = granted && this.x;
                #[cfg(all(test, innodb_shuttle))]
                let in_vain = in_vain
                    && !bug_is_planted(shuttle_tests::NEVER_STOPS_READERS);
                let at_once = this.x && this.lot.writers_first;
                blocks = pos.map_or(at_once, |i| {
                    b.waiters[i].blocks |= in_vain;
                    b.waiters[i].blocks
                });
                match this.word.set_waiting(cur, blocks) {
                    Ok(()) => break None,
                    Err(now) => cur = now,
                }
            };
            match result {
                Some(r) => {
                    if let Some(i) = pos {
                        b.waiters.remove(i);
                    }
                    let (any, x) = b.has_key(key);
                    this.word.set_waiter_bits(any, x);
                    if r.is_err() {
                        // Make sure the rest of the queue also learns, and
                        // pass on a notification that was for this page.
                        b.notify(key, true, &mut wake_after);
                    }
                    this.state = State::Done;
                    Poll::Ready(r)
                }
                None => {
                    match pos {
                        Some(i) => {
                            let w = &mut b.waiters[i];
                            w.notified = false;
                            if !w.waker.will_wake(cx.waker()) {
                                w.waker = cx.waker().clone();
                            }
                        }
                        None => {
                            let id = this
                                .lot
                                .next_id
                                .fetch_add(1, Ordering::Relaxed);
                            b.waiters.push(Waiter {
                                key,
                                id,
                                x: this.x,
                                blocks,
                                since: Since::now(),
                                notified: false,
                                waker: cx.waker().clone(),
                            });
                            this.state = State::Queued(id);
                        }
                    }
                    Poll::Pending
                }
            }
        };
        for w in wake_after {
            w.wake();
        }
        out
    }
}

impl Drop for LatchFuture<'_> {
    fn drop(&mut self) {
        let State::Queued(id) = self.state else { return };
        let key = self.word as *const PageWord as usize;
        let mut wakers = Vec::new();
        {
            let _o = OrderToken::new(LockLevel::Bucket);
            let mut b = self.lot.bucket(key).lock();
            if let Some(i) = b.position(id) {
                let w = b.waiters.remove(i);
                // A notified entry passes its notification on; removing an
                // X entry may unblock S waiters held back only by XW.
                let hand_over = w.notified || w.x;
                #[cfg(all(test, innodb_shuttle))]
                let hand_over =
                    hand_over && !bug_is_planted(shuttle_tests::NO_HAND_OVER);
                if hand_over {
                    b.notify(key, false, &mut wakers);
                }
            }
            let (any, x) = b.has_key(key);
            self.word.set_waiter_bits(any, x);
        }
        for w in wakers {
            w.wake();
        }
    }
}
