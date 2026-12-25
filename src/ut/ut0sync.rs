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
