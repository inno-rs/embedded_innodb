//! Shuttle tests of the [`Inbox`] and the [`Slots`]: no waking of the ring's
//! thread gets lost, and it ends.
//! How to run them and replay a failure:
//! book/reference/contributing/testing.md.

use std::sync::Arc;

use shuttle::{
    rand::{Rng, thread_rng},
    sync::{Condvar, mpsc},
    thread,
};

use super::*;
use crate::tests::test0shuttle::{assert_bug_is_found, check_n};

const SCHEDULES: usize = 5_000;

/// The thread can be woken only after it has let go of the emptied inbox.
pub(super) const ASLEEP_LATE: &str = "asleep-late";

/// The thread checks whether all is over before it throws away the operations
/// that were dropped.
pub(super) const EARLY_CHECK: &str = "early-check";

/// What `io_uring_enter` waits for: the eventfd, or a completion of the disk.
#[derive(Default)]
struct Kernel {
    /// Whether the eventfd is readable, and the completions.
    state: shuttle::sync::Mutex<(bool, usize)>,
    changed: Condvar,
}

impl Kernel {
    fn write_event(&self) {
        self.state.lock().unwrap().0 = true;
        self.changed.notify_all();
    }

    fn complete(&self) {
        self.state.lock().unwrap().1 += 1;
        self.changed.notify_all();
    }

    /// Waits, takes what is there, and returns the number of completions.
    fn enter(&self) -> usize {
        let mut state = self.state.lock().unwrap();
        while *state == (false, 0) {
            state = self.changed.wait(state).unwrap();
        }
        mem::take(&mut *state).1
    }
}

/// An operation is only its answer.
type Answer = mpsc::Sender<()>;

/// Two callers put operations into the inbox. Each waits for its answer, or
/// drops its future, as [`Running`] does it. The last one that goes drops the
/// [`Ring`], maybe right after a future. There is only one slot, and the disk
/// ends the operations on a thread of its own. If a waking gets lost, or the
/// thread waits although nothing is left, Shuttle reports a deadlock.
fn every_operation_gets_an_answer() {
    let inbox = Arc::new(Inbox::<Ticket<Answer>>::new());
    let kernel = Arc::new(Kernel::default());
    let ring = thread::spawn({
        let (inbox, kernel) = (inbox.clone(), kernel.clone());
        move || {
            let mut slots = Slots::new(1);
            while !slots.fill(&inbox, |_, _, _| {
                let kernel = kernel.clone();
                thread::spawn(move || kernel.complete());
            }) {
                let completions = kernel.enter();
                inbox.awake();
                if completions > 0 {
                    slots.take(0).send(()).unwrap();
                }
            }
        }
    });
    let ring_users = Arc::new(());
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let (inbox, kernel) = (inbox.clone(), kernel.clone());
            let ring_user = ring_users.clone();
            thread::spawn(move || {
                for _ in 0..2 {
                    let (reply, answer) = mpsc::channel();
                    let ticket = Arc::new(Mutex::new(Some(reply)));
                    if inbox.put(ticket.clone()) {
                        kernel.write_event();
                    }
                    let is_dropped: bool = thread_rng().r#gen();
                    if !is_dropped || ticket.lock().take().is_none() {
                        answer.recv().unwrap();
                    }
                }
                if Arc::into_inner(ring_user).is_some() {
                    inbox.stop();
                    kernel.write_event();
                }
            })
        })
        .collect();
    if Arc::into_inner(ring_users).is_some() {
        inbox.stop();
        kernel.write_event();
    }
    for caller in callers {
        caller.join().unwrap();
    }
    ring.join().unwrap();
}

#[test]
fn no_waking_gets_lost() {
    check_n(SCHEDULES, every_operation_gets_an_answer);
}

#[test]
fn finds_a_thread_that_falls_asleep_late() {
    let test = concat!(module_path!(), "::no_waking_gets_lost");
    assert_bug_is_found(test, ASLEEP_LATE, "deadlock");
}

#[test]
fn finds_a_check_before_dropped_operations_are_gone() {
    let test = concat!(module_path!(), "::no_waking_gets_lost");
    assert_bug_is_found(test, EARLY_CHECK, "deadlock");
}
