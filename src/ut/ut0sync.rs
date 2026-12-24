//! The locks, atomics and timers of the parts of the engine that are tested
//! with Shuttle, which runs them under many random schedules.
//!
//! A normal build re-exports the types of `parking_lot`, `std` and `tokio`.
//! A build with `RUSTFLAGS="--cfg innodb_shuttle"` takes Shuttle's versions
//! instead, which only work inside a Shuttle test (`tests::test0shuttle`).
//! So far the lock table (`lock::lock0lock`) uses this module.

#[cfg(not(innodb_shuttle))]
pub(crate) use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(not(innodb_shuttle))]
pub(crate) use parking_lot::Mutex;
#[cfg(innodb_shuttle)]
pub(crate) use shuttle::sync::atomic::{AtomicU64, Ordering};
#[cfg(innodb_shuttle)]
pub(crate) use shuttle_parking_lot::Mutex;
#[cfg(innodb_shuttle)]
pub(crate) use shuttle_tokio::{
    sync::Notify,
    time::{Instant, timeout_at},
};
#[cfg(not(innodb_shuttle))]
pub(crate) use tokio::{
    sync::Notify,
    time::{Instant, timeout_at},
};
