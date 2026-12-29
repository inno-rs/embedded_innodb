//! Shuttle tests of the index latches. How to run them and replay a failure:
//! book/reference/contributing/testing.md. No timer ends a wait, so a lost
//! wake-up is a deadlock.

use std::{
    future::{Future, poll_fn},
    pin::pin,
    sync::{Arc, Mutex as StdMutex},
    task::Poll,
};

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::task::{spawn, yield_now};

use super::mtr0latch::{IndexGuard, IndexLatches};
use crate::{
    buf::pool::{LatchMode, shuttle_tests::SILENT_RELEASE},
    rem::rem0types::IndexDef,
    tests::{
        test0rules::{Plant, plant},
        test0shuttle::{
            assert_bug_is_found, bug_is_planted, check_n, check_replays,
        },
    },
};

const SCHEDULES: usize = 10_000;

const NOT_ALONE: &str = "a writer has the latch, and somebody else";

struct Trees {
    latches: IndexLatches,
    /// Two descriptors of one tree, and one of another.
    indexes: [IndexDef; 3],
    /// For each tree the number of readers, or -1 for a writer.
    holders: StdMutex<[i32; 2]>,
}

impl Trees {
    async fn hold(&self, i: usize, mode: LatchMode, guard: IndexGuard<'_>) {
        let by = if mode.is_x() { -1 } else { 1 };
        {
            let n = &mut self.holders.lock().unwrap()[i / 2];
            assert!(*n == 0 || *n > 0 && by > 0, "{NOT_ALONE}");
            *n += by;
        }
        yield_now().await;
        self.holders.lock().unwrap()[i / 2] -= by;
        drop(guard);
    }

    /// Waits for a latch. If it `gives_up`, it does so after the first
    /// attempt.
    async fn lock(&self, i: usize, mode: LatchMode, gives_up: bool) {
        let mut lock = pin!(self.latches.lock(&self.indexes[i], mode));
        let mut again = false;
        let got = poll_fn(|cx| {
            if again && gives_up {
                return Poll::Ready(None);
            }
            again = true;
            let r = lock.as_mut().poll(cx).map(Some);
            if r.is_pending() && gives_up {
                // The task is there again to give up.
                cx.waker().wake_by_ref();
            }
            r
        });
        if let Some(guard) = got.await {
            self.hold(i, mode, guard).await;
        }
    }
}

/// Readers and writers of two trees wait, try and give up. Nobody waits for
/// ever, and a writer is alone in its tree, whichever descriptor it uses.
#[test]
fn index_latches() {
    check_n(SCHEDULES, readers_and_writers);
}

/// The same schedule runs twice in the same way, wherever the latches are in
/// memory. Otherwise a replay sometimes misses the bug.
#[test]
fn index_latches_are_the_same_in_a_replay() {
    check_replays(SCHEDULES / 5, readers_and_writers);
}

fn readers_and_writers() {
    plant(bug_is_planted(OWN_LATCH).then_some(Plant::OwnIndexLatch));
    block_on(async {
        let index = |page| IndexDef { page, ..IndexDef::dummy(true) };
        let t = Arc::new(Trees {
            latches: IndexLatches::default(),
            indexes: [index(3), index(3), index(4)],
            holders: StdMutex::default(),
        });
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let t = t.clone();
                spawn(async move {
                    for _ in 0..2 {
                        // Mostly the first tree.
                        let i = thread_rng().gen_range(0..5) / 2;
                        let mode = if thread_rng().r#gen() {
                            LatchMode::Shared
                        } else {
                            LatchMode::Exclusive
                        };
                        match thread_rng().gen_range(0..8) {
                            0 | 1 => {
                                let index = &t.indexes[i];
                                let got = t
                                    .latches
                                    .try_lock(index, LatchMode::Shared);
                                if let Ok(g) = got {
                                    t.hold(i, LatchMode::Shared, g).await;
                                }
                            }
                            n => t.lock(i, mode, n < 4).await,
                        }
                    }
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        t.latches.assert_unused();
    });
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// [`Plant::OwnIndexLatch`].
const OWN_LATCH: &str = "own_index_latch";

fn finds(bug: &str, message: &str) {
    let test = concat!(module_path!(), "::index_latches");
    assert_bug_is_found(test, bug, message);
}

#[test]
fn planted_own_latch_is_found() {
    finds(OWN_LATCH, NOT_ALONE);
}

#[test]
fn planted_silent_release_is_found() {
    finds(SILENT_RELEASE, "deadlock");
}
