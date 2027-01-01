//! [`probe!`]: the engine tells a test what it has just done.
//!
//! The events, and how a test records them and stops at them, are in
//! `tests::test0event`. Four forms:
//!
//! ```ignore
//! // Right after the fact, in async code that holds no lock. A test can
//! // stop the engine here.
//! probe!(PageWritten { page, lsn });
//!
//! // While a lock is held, for an event that must be recorded before
//! // others can act on the fact ...
//! probe!(locked, LogDurable { up_to });
//! // ... and, once the lock is released, the place where a test can stop
//! // the engine at such an event.
//! probe!(stop);
//!
//! // Between two steps of a statement, where the task holds no latch. Here a
//! // test can also let other tasks run or cut the power
//! // (`Recorder::between_steps`).
//! probe!(step);
//! ```
//!
//! With `INNODB_STRESS`, the last two also pause at random
//! (`tests::test0event::random_pause`).
//!
//! Outside of tests a probe is nothing at all: its tokens are dropped, so
//! its arguments are not evaluated and the event types need not exist. In
//! tests the arguments are evaluated only if the thread has a recorder.

/// See the module docs.
#[cfg(not(test))]
macro_rules! probe {
    ($($nothing:tt)*) => {};
}

/// See the module docs.
#[cfg(test)]
macro_rules! probe {
    (locked, $event:ident { $($fields:tt)* }) => {
        if crate::tests::test0event::is_recording() {
            crate::tests::test0event::record(
                crate::tests::test0event::$event { $($fields)* },
            );
        }
    };
    (stop) => {
        if crate::tests::test0event::is_recording() {
            crate::tests::test0event::stop_if_asked().await;
        }
        crate::tests::test0event::random_pause().await;
    };
    (step) => {
        if crate::tests::test0event::is_recording() {
            crate::tests::test0event::between_steps().await;
        }
        crate::tests::test0event::random_pause().await;
    };
    ($event:ident { $($fields:tt)* }) => {
        crate::ut::ut0probe::probe!(locked, $event { $($fields)* });
        crate::ut::ut0probe::probe!(stop);
    };
}

pub(crate) use probe;
