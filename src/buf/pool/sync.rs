//! Synchronization primitives used by the latch core, with a `loom` switch.
//!
//! The state word ([`super::word`]), the parking lot ([`super::park`]) and
//! the entries of `ArrayPool` ([`super::array`]) use the atomics and the mutex re-exported here. A normal build uses
//! `std` atomics and `parking_lot::Mutex`; a build with
//! `RUSTFLAGS="--cfg bufpool_loom"` swaps in `loom`'s model-checked
//! versions so `loom_tests` can explore every interleaving (design 6.3).
//! The cfg is deliberately not `loom`: Tokio reacts to `cfg(loom)` itself.
//! Without it the types come from `ut::ut0sync`, which can switch them to
//! Shuttle's.
//!
//! It also holds [`CachePadded`], [`PerThread`] and the debug lock-order checker for the
//! pool-structure locks L2..L5 (design 4.3).

#[cfg(not(bufpool_loom))]
use crate::ut::ut0sync;
#[cfg(not(bufpool_loom))]
pub(crate) use crate::ut::ut0sync::{AtomicU64, Ordering};
#[cfg(bufpool_loom)]
pub(crate) use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
// `ArrayPool` maps zeroed memory as such, so they are never Shuttle's.
#[cfg(not(bufpool_loom))]
pub(crate) use std::sync::atomic::{AtomicU32, fence};

/// A mutex with an infallible `lock()` (no poisoning).
#[cfg(not(bufpool_loom))]
#[derive(Debug, Default)]
pub(crate) struct Mutex<T>(ut0sync::Mutex<T>);

#[cfg(not(bufpool_loom))]
impl<T> Mutex<T> {
    pub(crate) fn new(v: T) -> Self {
        Self(ut0sync::Mutex::new(v))
    }

    pub(crate) fn lock(&self) -> ut0sync::MutexGuard<'_, T> {
        self.0.lock()
    }
}

/// A mutex with an infallible `lock()` (loom build).
#[cfg(bufpool_loom)]
#[derive(Debug)]
pub(crate) struct Mutex<T>(loom::sync::Mutex<T>);

#[cfg(bufpool_loom)]
impl<T> Mutex<T> {
    pub(crate) fn new(v: T) -> Self {
        Self(loom::sync::Mutex::new(v))
    }

    pub(crate) fn lock(&self) -> loom::sync::MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Pads and aligns a value to a cache line pair (128 bytes covers the
/// adjacent-line prefetcher on x86 and the 128-byte lines on Apple M).
#[derive(Debug, Default)]
#[repr(align(128))]
pub(crate) struct CachePadded<T>(pub(crate) T);

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// The slots of [`thread_slot`]. With Shuttle and loom, more only cost time.
pub(crate) const N_THREAD_SLOTS: usize = if cfg!(bufpool_loom) {
    1
} else if cfg!(innodb_shuttle) {
    3
} else {
    64
};

/// The slot of the running thread, for data that each thread mostly has for
/// itself.
#[cfg(not(innodb_shuttle))]
pub(crate) fn thread_slot() -> usize {
    use std::sync::atomic::AtomicUsize;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SLOT: usize =
            NEXT.fetch_add(1, Ordering::Relaxed) % N_THREAD_SLOTS;
    }
    // While the thread ends, it may drop a transaction.
    SLOT.try_with(|s| *s).unwrap_or(0)
}

#[cfg(innodb_shuttle)]
pub(crate) fn thread_slot() -> usize {
    usize::from(shuttle::current::me()) % N_THREAD_SLOTS
}

/// One `T` for each slot of [`thread_slot`], so that threads that count don't
/// wait for each other. Whoever wants to know the sum looks at all of them.
#[derive(Debug)]
pub(crate) struct PerThread<T>(Box<[CachePadded<T>]>);

impl<T: Default> Default for PerThread<T> {
    fn default() -> Self {
        PerThread(
            (0..N_THREAD_SLOTS).map(|_| CachePadded::default()).collect(),
        )
    }
}

impl<T> PerThread<T> {
    /// The one of the running thread.
    pub(crate) fn mine(&self) -> &T {
        &self.0[thread_slot()]
    }

    /// The sum of what `get` finds in each. They change meanwhile: it isn't
    /// the sum of any one moment.
    pub(crate) fn sum(&self, get: impl Fn(&T) -> u64) -> u64 {
        self.0.iter().map(|t| get(t)).fold(0, u64::wrapping_add)
    }
}

/// Levels of the pool-structure locks (design 4.3). Page latches (L0) and
/// the log mutex (L1) are not tracked here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum LockLevel {
    /// L2: the free list or the LRU list, not both.
    Lists = 2,
    /// L3: one page-hash shard.
    HashShard = 3,
    /// L4: the flush list.
    FlushList = 4,
    /// L5: a parking-lot bucket (leaf).
    Bucket = 5,
}

/// Debug-only lock-order checker. Every L2..L5 acquisition calls
/// [`order_enter`] and its release [`order_exit`]; acquiring a level that
/// is not strictly above every level the thread already holds panics
/// (rule L-ORD). These locks are never held across `.await` (L-IO), so a
/// thread-local is the right scope.
#[cfg(all(debug_assertions, not(bufpool_loom)))]
mod order {
    use std::cell::Cell;

    use super::LockLevel;
    // Shuttle runs all tasks on one thread, each with values of its own.
    #[cfg(innodb_shuttle)]
    use shuttle::thread_local;

    thread_local! {
        static HELD: Cell<u8> = const { Cell::new(0) };
    }

    pub(crate) fn enter(l: LockLevel) {
        HELD.with(|h| {
            let held = h.get();
            let bit = 1u8 << (l as u8);
            assert!(
                held < bit,
                "buffer pool lock order violated: acquiring {l:?} while \
                 holding level mask {held:#010b} (design 4.3, L-ORD)"
            );
            h.set(held | bit);
        });
    }

    pub(crate) fn exit(l: LockLevel) {
        HELD.with(|h| h.set(h.get() & !(1u8 << (l as u8))));
    }

    pub(crate) fn held() -> u8 {
        HELD.with(|h| h.get())
    }
}

/// Record that the current thread acquires a lock of level `l`.
#[inline]
pub(crate) fn order_enter(l: LockLevel) {
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    order::enter(l);
    let _ = l;
}

/// Record that the current thread released a lock of level `l`.
#[inline]
pub(crate) fn order_exit(l: LockLevel) {
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    order::exit(l);
    let _ = l;
}

/// Debug check for rule L-IO/L-TRY: true if the thread holds no tracked
/// pool-structure lock (so it may park on a page latch or await).
#[inline]
pub(crate) fn holds_no_pool_lock() -> bool {
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    return order::held() == 0;
    #[cfg(not(all(debug_assertions, not(bufpool_loom))))]
    true
}

/// RAII marker pairing [`order_enter`] / [`order_exit`].
pub(crate) struct OrderToken(LockLevel);

impl OrderToken {
    #[inline]
    pub(crate) fn new(l: LockLevel) -> Self {
        order_enter(l);
        Self(l)
    }
}

impl Drop for OrderToken {
    #[inline]
    fn drop(&mut self) {
        order_exit(self.0);
    }
}

#[cfg(all(test, not(any(bufpool_loom, innodb_shuttle))))]
mod tests {
    use super::*;

    /// Two threads count in different places, and the sum has both.
    #[test]
    fn threads_count_apart() {
        let n = PerThread::<AtomicU64>::default();
        let count = || {
            n.mine().fetch_add(1, Ordering::Relaxed);
            std::ptr::from_ref(n.mine()).addr()
        };
        let here = count();
        let there = std::thread::scope(|s| {
            // One can get the slot of this one, if others start threads, too.
            let threads = Vec::from_iter((0..2).map(|_| s.spawn(count)));
            Vec::from_iter(threads.into_iter().map(|t| t.join().unwrap()))
        });
        assert!(there.iter().any(|&t| here.abs_diff(t) >= 128));
        assert_eq!(n.sum(|n| n.load(Ordering::Relaxed)), 3);
    }
}
