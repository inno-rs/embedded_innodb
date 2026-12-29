//! A statement stops after each of its steps, as if it had to wait for a lock,
//! and is called again. It must go on there, and do nothing twice.

use std::cell::Cell;

use crate::innodb::innodb0types::DbErr;

thread_local! {
    /// How often a statement has stopped, if it is to stop.
    static STOPS: Cell<Option<usize>> = const { Cell::new(None) };
}

/// At the end of a step, when its changes are committed. The error is that of
/// a lock wait without a request, after which the statement goes on at once.
pub(crate) fn stop_after_step() -> Result<(), DbErr> {
    let Some(n) = STOPS.get() else { return Ok(()) };
    // It would never end if it did the same step again and again. This counts
    // the stops of all statements of a test.
    assert!(n < 100_000, "a statement doesn't get on");
    STOPS.set(Some(n + 1));
    Err(DbErr::LockWait)
}

/// Statements of this thread stop until this is dropped.
pub(crate) struct Stops(());

impl Stops {
    pub(crate) fn new() -> Self {
        STOPS.set(Some(0));
        Stops(())
    }

    pub(crate) fn count(&self) -> usize {
        STOPS.get().unwrap()
    }
}

impl Drop for Stops {
    fn drop(&mut self) {
        STOPS.set(None);
    }
}
