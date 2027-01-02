/// Test utilities' module.
///
/// This module contains utility functions and structures for testing purposes,
/// including helpers for creating test pages and data tuples.
#[cfg(debug_assertions)]
pub(crate) mod test0utils;

/// A buffer-pool page environment for tests.
#[cfg(test)]
pub(crate) mod test0pool;

/// A crash-simulating I/O backend (torn and lost writes).
#[cfg(test)]
pub(crate) mod test0crash;

/// Drops a future at its n-th `Pending`.
#[cfg(test)]
pub(crate) mod test0cancel;

/// Pages that plain functions don't find.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test0missing;

/// An I/O backend that counts fsyncs and records open flags.
#[cfg(test)]
pub(crate) mod test0fsync;

/// The errors that the engine logs.
#[cfg(test)]
pub(crate) mod test0logged;

/// Events that the engine reports to a test, which checks them or stops
/// the engine there.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) mod test0event;

/// The rules that the events of a simulation are checked against.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) mod test0rules;

/// Whether changes without waiting fail between their undo record and the row,
/// on this thread. For the tests of the C interface.
#[doc(hidden)]
#[cfg(any(test, feature = "test-hooks"))]
pub fn plant_change_fails(on: bool) {
    test0rules::plant(on.then_some(test0rules::Plant::ChangeFailsAfterUndo));
}

/// Stops a statement after each of its steps.
#[cfg(test)]
pub(crate) mod test0stop;

/// The rare cases that must come up in some of the simulations.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test0cases;

/// Moments at which the power of a simulation fails.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test0moments;

/// I/O errors, one at a time.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test0errors;

/// Runs a test under many thread schedules with Shuttle.
#[cfg(all(test, innodb_shuttle))]
pub(crate) mod test0shuttle;

/// A disk in memory for those tests, which knows what is durable.
#[cfg(all(test, innodb_shuttle))]
pub(crate) mod test0shuttle_disk;

/// Pages of the two doublewrite blocks of `ibdata1`.
#[cfg(any(test, all(feature = "test-hooks", target_os = "linux")))]
pub(crate) const DBLWR_PAGES: std::ops::Range<u64> = 64..192;

/// A simulated machine whose power can fail, on `turmoil-fs`. (Its events are
/// only recorded in the tests of this crate.)
#[cfg(all(any(test, feature = "test-hooks"), target_os = "linux"))]
#[cfg_attr(not(test), allow(unused_assignments))]
pub(crate) mod test0sim;

/// That machine for tests in other crates.
#[cfg(all(any(test, feature = "test-hooks"), target_os = "linux"))]
pub mod test0machine;

/// The whole engine on it.
#[cfg(all(test, target_os = "linux"))]
mod test0sim_engine;

/// How many updates have changed a row and its entries in other indexes
/// without waiting. For `harness`.
#[doc(hidden)]
#[cfg(any(test, feature = "test-hooks"))]
pub static UPDATES_WITHOUT_WAITING: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Random transactions with DDL on it.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test0sim_ddl;

/// Long values as a whole.
#[cfg(any(test, feature = "test-hooks"))]
pub mod test0blob;

/// Foreign keys and lock lists for tests that use the API.
#[cfg(any(test, feature = "test-hooks"))]
pub mod test0locks;

/// The engine is stopped, or dies, at a step that the test names.
#[cfg(all(test, target_os = "linux"))]
mod test0steps;

/// Scenarios that need only a few lines.
#[cfg(all(test, target_os = "linux"))]
mod test0cheap;

/// The power fails at a step that the test names, many times in one run.
#[cfg(all(test, target_os = "linux"))]
mod test0power;
