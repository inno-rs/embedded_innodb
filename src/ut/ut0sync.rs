//! The locks, atomics and timers of the parts of the engine that are tested
//! with Shuttle, which runs them under many random schedules.
//!
//! A normal build re-exports the types of `parking_lot`, `std` and `tokio`.
//! A build with `RUSTFLAGS="--cfg innodb_shuttle"` takes Shuttle's versions
//! instead, which only work inside a Shuttle test (`tests::test0shuttle`).
//! These parts use this module: the lock table (`lock::lock0lock`), the
//! transaction system (`trx::{trx0sys, trx0rseg, trx0trx, trx0purge,
//! trx0finish}`), the log (`log::log0log`), the index latches
//! (`mtr::mtr0mtr`), the insert buffer (`ibuf::ibuf0ibuf`), the dictionary
//! (`dict::{dict0dict, dict0mem, dict0adapt}`), the tables of the row layer
//! (`row::row0env`), and the buffer pool (`buf::pool`) with its page latches,
//! flush list and doublewrite buffer.
//! Of the pools only `HashPool` can run under Shuttle: the others keep their
//! atomics in memory of their own.

#[cfg(not(innodb_shuttle))]
pub(crate) use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

#[cfg(not(innodb_shuttle))]
pub(crate) use parking_lot::{Mutex, MutexGuard, RwLock};
#[cfg(innodb_shuttle)]
pub(crate) use shuttle::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
#[cfg(innodb_shuttle)]
pub(crate) use shuttle_parking_lot::{Mutex, MutexGuard, RwLock};
#[cfg(innodb_shuttle)]
pub(crate) use shuttle_tokio::{
    runtime::Handle,
    select, spawn,
    sync::{
        Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify,
        OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard,
        RwLock as AsyncRwLock, oneshot, watch,
    },
    task::{JoinHandle, yield_now},
    time::{Instant, sleep, timeout_at},
};
/// Runs `f` to its end, and blocks the thread meanwhile. Unlike `block_on` of
/// Tokio it also works on a thread of a runtime, and unlike `std` with
/// Shuttle, which runs another task or thread while this one is parked.
///
/// The thread can't run any other task until `f` is ready. So what `f` waits
/// for must come from another thread.
#[cfg(test)]
pub(crate) fn block_thread_on<F: Future>(f: F) -> F::Output {
    #[cfg(innodb_shuttle)]
    use shuttle::thread::{Thread, current, park};
    #[cfg(not(innodb_shuttle))]
    use std::thread::{Thread, current, park};
    use std::{
        pin::pin,
        sync::Arc,
        task::{Context, Poll, Wake},
    };

    struct Unpark(Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Arc::new(Unpark(current())).into();
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(r) = f.as_mut().poll(&mut cx) {
            return r;
        }
        // It can return too early.
        park();
    }
}

#[cfg(not(innodb_shuttle))]
pub(crate) use tokio::{
    runtime::Handle,
    select, spawn,
    sync::{
        Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify,
        OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard,
        RwLock as AsyncRwLock, oneshot, watch,
    },
    task::{JoinHandle, yield_now},
    time::{Instant, sleep, timeout_at},
};

/// How long a thread tries to get a [`SpinMutex`] before it sleeps. These
/// mutexes are held for a microsecond or a few, while it takes many to put a
/// thread to sleep and to wake it. A thread that has tried for this long most
/// likely waits for one that isn't running, and then it only keeps a processor
/// from others.
#[cfg(not(innodb_shuttle))]
const SPIN_LIMIT: std::time::Duration = std::time::Duration::from_micros(20);

/// A mutex that is held for a short time, but that many threads want: a thread
/// tries for up to [`SPIN_LIMIT`] before it sleeps. With Shuttle it is a plain
/// mutex, because a thread that spins there keeps the others from running.
///
/// Of the threads that have to sleep only one at a time is awake to get the
/// mutex. If each unlock woke another one, most of them would find it taken
/// again and go back to sleep. So they sleep for `turn`, and only who has that
/// waits for `mutex`: it tries once more, and then it sleeps there.
///
/// No thread waits forever, although a thread that is awake can overtake those
/// that sleep. `turn` is given to those that sleep for it in the order in which
/// they came. Whoever has it is the only thread that ever sleeps for `mutex`,
/// and `parking_lot` hands a mutex directly to a sleeping thread at the first
/// unlock after at most a millisecond. So a thread waits for about a
/// millisecond, and the time that it takes to wake one, for itself and for each
/// thread that has gone to sleep before it.
#[cfg(not(innodb_shuttle))]
#[derive(Debug)]
pub(crate) struct SpinMutex<T> {
    mutex: Mutex<T>,
    turn: Mutex<()>,
}
#[cfg(innodb_shuttle)]
pub(crate) use Mutex as SpinMutex;

#[cfg(not(innodb_shuttle))]
impl<T> SpinMutex<T> {
    pub(crate) fn new(value: T) -> Self {
        SpinMutex { mutex: Mutex::new(value), turn: Mutex::new(()) }
    }

    #[inline]
    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        match self.mutex.try_lock() {
            Some(guard) => guard,
            None => self.lock_busy(),
        }
    }

    #[cold]
    fn lock_busy(&self) -> MutexGuard<'_, T> {
        if let Some(guard) = self.spin() {
            return guard;
        }
        let turn = self.turn.lock();
        let guard = self.spin().unwrap_or_else(|| self.mutex.lock());
        // To the first that sleeps, and not to one that comes just now.
        MutexGuard::unlock_fair(turn);
        guard
    }

    fn spin(&self) -> Option<MutexGuard<'_, T>> {
        let start = std::time::Instant::now();
        while start.elapsed() < SPIN_LIMIT {
            for _ in 0..20 {
                std::hint::spin_loop();
            }
            // Who only looks doesn't take the cache line from the others.
            if !self.mutex.is_locked()
                && let Some(guard) = self.mutex.try_lock()
            {
                return Some(guard);
            }
        }
        None
    }
}

#[cfg(all(test, not(innodb_shuttle)))]
#[path = "ut0sync_tests.rs"]
mod tests;
