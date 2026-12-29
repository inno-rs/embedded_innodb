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
