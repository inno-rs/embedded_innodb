//! The locks, atomics and timers of the parts of the engine that are tested
//! with Shuttle, which runs them under many random schedules.
//!
//! A normal build re-exports the types of `parking_lot`, `std` and `tokio`.
//! A build with `RUSTFLAGS="--cfg innodb_shuttle"` takes Shuttle's versions
//! instead, which only work inside a Shuttle test (`tests::test0shuttle`).
//! So far the lock table (`lock::lock0lock`) and the transaction system
//! (`trx::{trx0sys, trx0rseg, trx0trx, trx0purge}`) use this module.

#[cfg(not(innodb_shuttle))]
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(not(innodb_shuttle))]
pub(crate) use parking_lot::{Mutex, MutexGuard};
#[cfg(innodb_shuttle)]
pub(crate) use shuttle::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(innodb_shuttle)]
pub(crate) use shuttle_parking_lot::{Mutex, MutexGuard};
#[cfg(innodb_shuttle)]
pub(crate) use shuttle_tokio::{
    sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify},
    time::{Instant, timeout_at},
};
#[cfg(not(innodb_shuttle))]
pub(crate) use tokio::{
    sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify},
    time::{Instant, timeout_at},
};
