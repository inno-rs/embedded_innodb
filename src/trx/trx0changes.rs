//! Whether anything has changed that a cursor asks for before it moves to a row
//! that it has read ahead, or reads it. Two numbers answer that together, so
//! that the usual case is two comparisons.
//!
//! The number of a transaction ([`Trx::changes`]) stands for:
//!
//! - its start ([`Trx::n_starts`]),
//! - the beginning and the end of each rollback, also of a partial one
//!   ([`Trx::n_undone`]),
//! - a failure, after which it can only be rolled back ([`Trx::has_failed`]),
//! - an operation that goes on in a task, because its caller has dropped it
//!   ([`Trx::is_abandoned`]),
//! - another handle that ends it (`api0trx::Trx::hand_over`).
//!
//! Its own changes of rows have a number already, which each undo record of a
//! row raises ([`Trx::has_changed_since`]). [`Seen`] has both, so that an insert
//! doesn't have to raise a second one.
//!
//! The number of the engine ([`TrxSys::changes`]) stands for:
//!
//! - a TRUNCATE (`TableShared::truncated_id`, `TableShared::truncate_lsn`),
//! - the first index of a table that is dropped (`TableShared::index_dropped`),
//! - a shutdown (`Srv::is_shut_down`, [`TrxSys::check_open`]).
//!
//! Whoever changes one of these first does so, and then raises the number. A
//! cursor first loads the numbers, and then asks for all of the above. If it
//! overlooks a change, the number goes up after it was loaded, so the cursor
//! asks again the next time. A call that begins after the change has returned
//! always finds it.
//!
//! The fields are private, and what sets them raises the number: [`Flag`]
//! for those that are only true or false.
//!
//! [`Trx::changes`]: super::trx0trx::Trx::changes
//! [`Trx::n_starts`]: super::trx0trx::Trx::n_starts
//! [`Trx::n_undone`]: super::trx0trx::Trx::n_undone
//! [`Trx::has_failed`]: super::trx0trx::Trx::has_failed
//! [`Trx::is_abandoned`]: super::trx0trx::Trx::is_abandoned
//! [`Trx::has_changed_since`]: super::trx0trx::Trx::has_changed_since
//! [`TrxSys::changes`]: super::trx0sys::TrxSys::changes
//! [`TrxSys::check_open`]: super::trx0sys::TrxSys::check_open

use crate::ut::ut0sync::{AtomicBool, AtomicU64, Ordering};

/// One of the two numbers. It never goes back, and is never used for another
/// transaction.
#[derive(Debug, Default)]
pub struct Changes(AtomicU64);

impl Changes {
    pub(crate) fn now(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// After the change.
    pub(crate) fn raise(&self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

/// A flag that one of the numbers stands for.
#[derive(Debug, Default)]
pub struct Flag(AtomicBool);

impl Flag {
    pub(crate) fn get(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Returns whether it was set before.
    pub(crate) fn set(&self, number: &Changes) -> bool {
        #[cfg(all(test, innodb_shuttle))]
        if crate::tests::test0shuttle::bug_is_planted(RAISED_FIRST) {
            number.raise();
            return self.0.swap(true, Ordering::SeqCst);
        }
        let before = self.0.swap(true, Ordering::SeqCst);
        number.raise();
        before
    }

    #[cfg(test)]
    pub(crate) fn unset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Planted mistake of [`Flag::set`]: it raises the number before the change.
#[cfg(all(test, innodb_shuttle))]
pub(crate) const RAISED_FIRST: &str = "raised_first";

/// Both numbers and the one of the own changes, at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(super) trx: u64,
    pub(super) own_changes: u64,
    pub(super) engine: u64,
}
