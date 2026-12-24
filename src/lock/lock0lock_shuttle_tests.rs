//! Shuttle tests of the lock system: grants, deadlocks, timeouts and
//! cancelled waits that meet in every order. How to run them and replay a
//! failure: book/reference/contributing/testing.md.
//!
//! No timeout is set unless a test is about timeouts, so a lost wakeup
//! leaves a transaction suspended for ever, which Shuttle reports as a
//! deadlock.

use std::{env, process::Command, sync::Mutex as StdMutex};

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::{
    task::{spawn, yield_now},
    time::{clear_triggers, trigger_timeouts},
};

use super::*;
use crate::{
    lock::lock0trx::LockTrx,
    tests::test0shuttle::{ITERATIONS, REPLAY, check},
};

const TABLE: u64 = 1;
const IDX: LockIndex = LockIndex { table_id: TABLE, index_id: 10 };
const REC: usize = 4;

struct TestTrx {
    id: u64,
    undo_no: u64,
}

impl LockTrx for TestTrx {
    fn id(&self) -> TrxId {
        TrxId(self.id)
    }

    fn undo_no(&self) -> u64 {
        self.undo_no
    }
}

fn trx(id: u64) -> TrxHandle {
    Arc::new(TestTrx { id, undo_no: 0 })
}

fn page() -> PageRef {
    PageRef::new(PageId { space_id: 0, page_no: 3 }, 10)
}

fn lock_x(sys: &LockSys, t: &TrxHandle) -> LockStatus {
    sys.rec_lock(false, LockMode::X.bits(), page(), REC, IDX, t).unwrap()
}

fn assert_empty(sys: &LockSys) {
    assert_eq!((sys.n_locks(), sys.n_trxs()), (0, 0));
}

/// The locks the transactions believe they hold. A `std` mutex, because
/// this is not part of what is tested and needs no schedules of its own.
#[derive(Default)]
struct Held(StdMutex<Vec<(TrxId, Option<usize>, LockMode)>>);

impl Held {
    /// `trx` was granted `mode` on a record, or on the table for `None`.
    fn add(&self, trx: TrxId, rec: Option<usize>, mode: LockMode) {
        let mut held = self.0.lock().unwrap();
        for &(other, r, m) in held.iter() {
            assert!(
                other == trx || r != rec || mode.compatible(m),
                "{trx} got {mode:?} on {rec:?} while {other} holds {m:?}"
            );
        }
        held.push((trx, rec, mode));
    }

    fn release(&self, trx: TrxId) {
        self.0.lock().unwrap().retain(|h| h.0 != trx);
    }
}

/// Locks a few random records, and sometimes the whole table.
async fn lock_some(
    sys: &LockSys,
    t: &TrxHandle,
    held: &Held,
) -> Result<(), DbErr> {
    sys.lock_table_wait(t, TABLE, LockMode::IX).await?;
    held.add(t.id(), None, LockMode::IX);
    for _ in 0..3 {
        let mode =
            if thread_rng().gen_bool(0.5) { LockMode::S } else { LockMode::X };
        if thread_rng().gen_bool(0.1) {
            sys.lock_table_wait(t, TABLE, mode).await?;
            held.add(t.id(), None, mode);
        } else {
            let rec = thread_rng().gen_range(2..4);
            sys.rec_lock_wait(mode.bits(), page(), rec, IDX, t).await?;
            held.add(t.id(), Some(rec), mode);
        }
        sys.validate().unwrap();
    }
    Ok(())
}

/// Three transactions lock the same few records. Returns their results.
async fn run_transactions(sys: &LockSys) -> Vec<Result<(), DbErr>> {
    let held = Arc::new(Held::default());
    let mut tasks = Vec::new();
    for id in 1..=3 {
        // The transaction with the fewest changes becomes the victim.
        let undo_no = thread_rng().gen_range(0..3);
        let t: TrxHandle = Arc::new(TestTrx { id, undo_no });
        let (sys, held) = (sys.clone(), held.clone());
        tasks.push(spawn(async move {
            let r = lock_some(&sys, &t, &held).await;
            assert!(!sys.is_waiting(t.id()));
            held.release(t.id());
            sys.release(t.id());
            r
        }));
    }
    let mut results = Vec::new();
    for t in tasks {
        results.push(t.await.unwrap());
    }
    assert_empty(sys);
    results
}

/// Conflicting locks are never held together, every wait ends, and of the
/// transactions in a deadlock not all are rolled back.
#[test]
fn deadlocks() {
    check(|| {
        block_on(async {
            let sys = LockSys::with_lock_wait_timeout(None);
            let results = run_transactions(&sys).await;
            assert!(results.contains(&Ok(())), "{results:?}");
            for r in results {
                assert!(matches!(r, Ok(()) | Err(DbErr::Deadlock)), "{r:?}");
            }
        })
    });
}

/// The same with waits that time out, also while they are being granted or
/// chosen as the victim.
#[test]
fn deadlocks_and_timeouts() {
    check(|| {
        block_on(async {
            let timeout = Some(Duration::from_secs(1));
            let sys = LockSys::with_lock_wait_timeout(timeout);
            let timer = spawn(async {
                for _ in 0..3 {
                    yield_now().await;
                    // Every wait that is in progress now times out.
                    trigger_timeouts(|_| true);
                    clear_triggers();
                }
            });
            for r in run_transactions(&sys).await {
                assert!(
                    matches!(
                        r,
                        Ok(()) | Err(DbErr::Deadlock | DbErr::LockWaitTimeout)
                    ),
                    "{r:?}"
                );
            }
            timer.await.unwrap();
        })
    });
}

/// A wait times out while the lock is being released. Either the lock was
/// granted, or the wait timed out and left nothing behind.
#[test]
fn timeout_meets_grant() {
    check(|| {
        block_on(async {
            let timeout = Some(Duration::from_secs(1));
            let sys = LockSys::with_lock_wait_timeout(timeout);
            let (a, b) = (trx(1), trx(2));
            assert!(lock_x(&sys, &a).is_granted());
            let waiter = spawn(lock_x(&sys, &b).wait());
            let timer = spawn(async { trigger_timeouts(|_| true) });
            sys.release(a.id());

            let result = waiter.await.unwrap();
            let granted = !sys.rec_locks_on(page().page_id, REC).is_empty();
            match result {
                Ok(()) => assert!(granted, "no lock after a granted wait"),
                Err(DbErr::LockWaitTimeout) => {
                    assert!(!granted, "{TIMED_OUT_WITH_LOCK}")
                }
                Err(e) => panic!("{e:?}"),
            }
            timer.await.unwrap();
            sys.release(b.id());
            assert_empty(&sys);
        })
    });
}

/// A wait is cancelled while the lock is being released. The request is
/// gone, and the next transaction in the queue gets the lock.
#[test]
fn cancellation_meets_grant() {
    check(|| {
        block_on(async {
            let sys = LockSys::with_lock_wait_timeout(None);
            let (a, b, c) = (trx(1), trx(2), trx(3));
            assert!(lock_x(&sys, &a).is_granted());
            let cancelled = spawn(lock_x(&sys, &b).wait());
            let next = spawn(lock_x(&sys, &c).wait());
            let sys2 = sys.clone();
            let holder = spawn(async move { sys2.release(TrxId(1)) });
            cancelled.abort();
            let _ = cancelled.await;
            assert!(!sys.is_waiting(b.id()));
            sys.validate().unwrap();
            // The lock may have been granted before the wait was cancelled.
            sys.release(b.id());

            assert_eq!(next.await.unwrap(), Ok(()));
            let held = sys.rec_locks_on(page().page_id, REC);
            assert!(held.len() == 1 && held[0].trx_id == c.id());
            holder.await.unwrap();
            sys.release(c.id());
            assert_empty(&sys);
        })
    });
}

// -------------------------------------------------------------------
// A bug planted on purpose, to show that Shuttle finds such a thing.
// -------------------------------------------------------------------

const PLANT_BUG: &str = "INNODB_SHUTTLE_PLANT_BUG";
const TIMED_OUT_WITH_LOCK: &str = "the wait timed out, but has the lock";

pub(super) fn bug_is_planted() -> bool {
    env::var_os(PLANT_BUG).is_some()
}

/// `Shared::time_out` with a bug: it looks whether the wait is still going
/// on, releases the mutex, and takes it again to end the wait. The lock may
/// be granted in between.
pub(super) fn time_out_in_two_steps(
    shared: &Shared,
    trx_id: TrxId,
    seq: u64,
) -> Result<(), DbErr> {
    if let Some(outcome) = shared.wait_outcome(trx_id, seq) {
        return outcome;
    }
    shared.cancel_wait(trx_id, Some(seq));
    Err(DbErr::LockWaitTimeout)
}

/// Runs `timeout_meets_grant` with the planted bug in a process of its own,
/// and returns what it printed. It has to fail.
fn run_with_bug(replay: Option<&str>) -> String {
    let test = concat!(module_path!(), "::timeout_meets_grant");
    let (_crate, test) = test.split_once("::").unwrap();
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.args([test, "--exact", "--nocapture"])
        .env(PLANT_BUG, "1")
        .env_remove(ITERATIONS);
    match replay {
        Some(schedule) => cmd.env(REPLAY, schedule),
        None => cmd.env_remove(REPLAY),
    };
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success(), "the bug was not found:\n{stderr}");
    assert!(stderr.contains(TIMED_OUT_WITH_LOCK), "{stderr}");
    stderr
}

/// Shuttle finds the planted bug, and the schedule it prints shows the bug
/// again.
#[test]
fn planted_bug_is_found_and_replayed() {
    let printed = run_with_bug(None);
    let (_, rest) = printed.split_once("failing schedule:\n\"\n").unwrap();
    let (schedule, _) = rest.split_once("\n\"\n").unwrap();
    run_with_bug(Some(schedule));
}
