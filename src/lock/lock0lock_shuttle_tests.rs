//! Shuttle tests of the lock system: grants, deadlocks, timeouts and
//! cancelled waits that meet in every order. How to run them and replay a
//! failure: book/reference/contributing/testing.md.
//!
//! No timeout is set unless a test is about timeouts, so a lost wakeup
//! leaves a transaction suspended for ever, which Shuttle reports as a
//! deadlock.

use std::sync::Mutex as StdMutex;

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
    lock::lock0trx::{LockTrx, TableLocks},
    tests::test0shuttle::{assert_bug_is_found, assert_bug_shows, check},
};

const TABLE: u64 = 1;
const IDX: LockIndex = LockIndex { table_id: TABLE, index_id: 10 };
const REC: usize = 4;

struct TestTrx {
    id: u64,
    undo_no: u64,
    table_locks: TableLocks,
}

impl LockTrx for TestTrx {
    fn id(&self) -> TrxId {
        TrxId(self.id)
    }

    fn undo_no(&self) -> u64 {
        self.undo_no
    }

    fn table_locks(&self) -> Option<&TableLocks> {
        Some(&self.table_locks)
    }
}

fn trx(id: u64) -> TrxHandle {
    trx_with(id, 0)
}

fn trx_with(id: u64, undo_no: u64) -> TrxHandle {
    Arc::new(TestTrx { id, undo_no, table_locks: TableLocks::default() })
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
        let t = trx_with(id, undo_no);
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

/// Transactions with a single table lock each. Nobody waits for ever for one
/// that is released.
async fn table_locks_only() {
    let sys = LockSys::with_lock_wait_timeout(None);
    let held = Arc::new(Held::default());
    let mut tasks = Vec::new();
    for id in 1..=4 {
        let t = trx(id);
        let (sys, held) = (sys.clone(), held.clone());
        let is_x = thread_rng().gen_bool(0.4);
        tasks.push(spawn(async move {
            let mode = if is_x { LockMode::X } else { LockMode::IX };
            sys.lock_table_wait(&t, TABLE, mode).await.unwrap();
            held.add(t.id(), None, mode);
            yield_now().await;
            sys.validate().unwrap();
            held.release(t.id());
            sys.release(t.id());
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_empty(&sys);
}

#[test]
fn single_table_locks() {
    check(|| block_on(table_locks_only()));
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

/// A transaction of a circle. It ends before it releases its locks, as a real
/// one does.
struct InCircle {
    id: u64,
    undo_no: u64,
    has_ended: std::sync::atomic::AtomicBool,
}

impl LockTrx for InCircle {
    fn id(&self) -> TrxId {
        TrxId(self.id)
    }

    fn undo_no(&self) -> u64 {
        self.undo_no
    }

    fn is_active(&self) -> bool {
        !self.has_ended.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// What a transaction has that the next one in the circle waits for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Has {
    /// An intention lock on a table, which the other wants to read.
    Table,
    /// The lock of a row.
    Row,
    /// The lock of a gap, into which the other wants to insert.
    Gap,
    /// It has changed a row. Its lock comes into the queue only when the other
    /// wants to change that row, too.
    Change,
}

impl Has {
    /// `trx` gets it. The number of the transaction says which row or table.
    fn get(self, sys: &LockSys, n: usize, trx: &TrxHandle) -> LockStatus {
        let (x, s) = (LockMode::X.bits(), LockMode::S.bits());
        match self {
            Has::Table => {
                sys.lock_table(0, trx, 100 + n as u64, LockMode::IX).unwrap()
            }
            Has::Row => {
                sys.rec_lock(false, x, page(), 2 + n, IDX, trx).unwrap()
            }
            Has::Gap => {
                let gap = s | LOCK_GAP;
                sys.rec_lock(false, gap, page(), 2 + n, IDX, trx).unwrap()
            }
            Has::Change => LockStatus::Granted,
        }
    }

    /// `trx` wants what it can't have beside `holder`.
    fn want(
        self,
        sys: &LockSys,
        n: usize,
        trx: &TrxHandle,
        holder: &TrxHandle,
    ) -> Result<LockStatus, DbErr> {
        let heap_no = 2 + n;
        match self {
            Has::Table => sys.lock_table(0, trx, 100 + n as u64, LockMode::S),
            Has::Row => {
                let x = LockMode::X.bits();
                sys.rec_lock(false, x, page(), heap_no, IDX, trx)
            }
            Has::Gap => {
                let r = sys.rec_insert_check_and_lock(
                    0,
                    trx,
                    page(),
                    heap_no,
                    IDX,
                );
                r.map(|check| check.status)
            }
            Has::Change => sys.clust_rec_modify_check_and_lock(
                0,
                trx,
                page(),
                heap_no,
                IDX,
                Some(holder),
            ),
        }
    }
}

/// Two or three transactions wait for each other in a circle, whoever comes
/// last. Each link of the circle is a lock of any kind. Sometimes the first
/// transaction gets its own lock only while the others begin to wait behind it.
/// One is rolled back, and the others get on.
async fn a_circle() {
    let sys = LockSys::with_lock_wait_timeout(None);
    let n = thread_rng().gen_range(2..4);
    let trxs: Vec<_> = (0..n)
        .map(|i| {
            Arc::new(InCircle {
                id: i as u64 + 1,
                undo_no: thread_rng().gen_range(0..3),
                has_ended: Default::default(),
            })
        })
        .collect();
    let all = [Has::Table, Has::Row, Has::Gap, Has::Change];
    let has: Vec<_> =
        (0..n).map(|_| all[thread_rng().gen_range(0..4)]).collect();
    // Who has the lock that the first one wants to have in the circle.
    let before = trx(9);
    let mut is_late = thread_rng().gen_bool(0.5);
    is_late &= match has[0] {
        Has::Table => {
            sys.lock_table(0, &before, 100, LockMode::X).unwrap().is_granted()
        }
        Has::Row => Has::Row.get(&sys, 0, &before).is_granted(),
        Has::Gap | Has::Change => false,
    };
    if !is_late {
        sys.release(before.id());
    }
    let mut firsts = Vec::new();
    for (i, t) in trxs.iter().enumerate() {
        let t: TrxHandle = t.clone();
        let ix = sys.lock_table(0, &t, TABLE, LockMode::IX).unwrap();
        assert!(ix.is_granted());
        firsts.push(match has[i].get(&sys, i, &t) {
            LockStatus::Granted => None,
            LockStatus::Waiting(w) => Some(w),
        });
        assert_eq!(firsts[i].is_some(), i == 0 && is_late);
    }
    let mut tasks = Vec::new();
    for (i, first) in firsts.into_iter().enumerate() {
        let (sys, has, trxs) = (sys.clone(), has.clone(), trxs.clone());
        tasks.push(spawn(async move {
            let t: TrxHandle = trxs[i].clone();
            if let Some(first) = first {
                first.wait().await.unwrap();
            }
            let next = (i + 1) % n;
            let holder: TrxHandle = trxs[next].clone();
            let r = match has[next].want(&sys, next, &t, &holder) {
                Ok(LockStatus::Granted) => Ok(()),
                Ok(LockStatus::Waiting(w)) => w.wait().await,
                Err(e) => Err(e),
            };
            sys.validate().unwrap();
            let ended = &trxs[i].has_ended;
            ended.store(true, std::sync::atomic::Ordering::Relaxed);
            sys.release(t.id());
            r
        }));
    }
    if is_late {
        sys.release(before.id());
    }
    let mut results = Vec::new();
    for t in tasks {
        results.push(t.await.unwrap());
    }
    let victims = results.iter().filter(|r| **r == Err(DbErr::Deadlock));
    assert_eq!(victims.count(), 1, "{has:?}: {results:?}");
    let others = results.iter().filter(|r| r.is_ok());
    assert_eq!(others.count(), n - 1, "{has:?}: {results:?}");
    assert_empty(&sys);
}

#[test]
fn each_circle_is_found() {
    check(|| block_on(a_circle()));
}

const WRONG_MEMORY: &str = "still or already knows of its lock";

/// Three transactions lock a table in any mode, and ask for the lock once more.
/// Whoever has got one looks at what the others know of theirs.
async fn what_they_know() {
    let sys = LockSys::new();
    let all: Arc<Vec<_>> = Arc::new((1..=3).map(trx).collect());
    let mut tasks = Vec::new();
    for t in all.iter() {
        let (sys, all, t) = (sys.clone(), all.clone(), t.clone());
        tasks.push(spawn(async move {
            use LockMode::{IS, IX, S, X};
            for _ in 0..2 {
                let mode = [IS, IX, S, X][thread_rng().gen_range(0..4)];
                sys.lock_table_wait(&t, TABLE, mode).await.unwrap();
                for other in all.iter().filter(|o| o.id() != t.id()) {
                    for m in [IS, IX, S, X].into_iter().filter(|m| {
                        // A weaker one that it has can be compatible.
                        !m.compatible(mode)
                    }) {
                        assert!(
                            !sys.knows_table_lock(other, TABLE, m),
                            "{} {WRONG_MEMORY}: {m}, and {} has {mode}",
                            other.id(),
                            t.id()
                        );
                    }
                }
                assert!(sys.knows_table_lock(&t, TABLE, mode));
                yield_now().await;
                assert!(sys.try_lock_table(&t, TABLE, mode));
                sys.validate().unwrap();
                sys.release(t.id());
                assert!(!sys.knows_table_lock(&t, TABLE, IS));
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_empty(&sys);
}

#[test]
fn nobody_knows_of_a_lock_that_it_lacks() {
    check(|| block_on(what_they_know()));
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// A transaction notes a lock on a table that it still waits for.
pub(super) const NOTED_TOO_EARLY: &str = "table_lock_noted_too_early";
/// It forgets its locks only after others can have got theirs.
pub(super) const FORGOTTEN_LATE: &str = "table_lock_forgotten_late";

pub(super) fn release_and_forget_late(sys: &LockSys, trx_id: TrxId) {
    let mut st = sys.shared.state.lock();
    let Some(e) = st.trxs.get_mut(&trx_id) else { return };
    // This one has no memory.
    let t = std::mem::replace(&mut e.trx, Arc::new(TrxById(trx_id.0)));
    st.release(trx_id, &mut Gone::default());
    drop(st);
    if let Some(noted) = t.table_locks() {
        noted.clear();
    }
}

#[test]
fn planted_mistakes_of_the_memory_are_found() {
    let test =
        concat!(module_path!(), "::nobody_knows_of_a_lock_that_it_lacks");
    // `LockState::validate` can see the first one earlier.
    assert_bug_shows(test, NOTED_TOO_EARLY, &[WRONG_MEMORY, "lock on table"]);
    assert_bug_is_found(test, FORGOTTEN_LATE, WRONG_MEMORY);
}

const NEVER_GRANTED: &str = "deadlock";

/// Two transactions want the same row. Each one comes at any time, also right
/// before the other one releases its lock.
async fn a_waiter_comes_before_the_release() {
    let sys = LockSys::new();
    let mut tasks = Vec::new();
    for id in 1..=2 {
        let sys = sys.clone();
        tasks.push(spawn(async move {
            for round in 0..2 {
                let t = trx(id * 10 + round);
                if let LockStatus::Waiting(w) = lock_x(&sys, &t) {
                    w.wait().await.unwrap();
                }
                sys.validate().unwrap();
                yield_now().await;
                sys.release(t.id());
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_empty(&sys);
}

#[test]
fn nobody_waits_for_a_lock_that_is_gone() {
    check(|| block_on(a_waiter_comes_before_the_release()));
}

/// A release grants nothing because it has found nobody in the queues, but
/// that was before it took the mutex.
pub(super) const WAITER_MISSED: &str = "waiter_missed_by_a_release";

pub(super) fn release_after_an_old_look(sys: &LockSys, trx_id: TrxId) {
    let locks = |st: &LockState| {
        st.trxs.get(&trx_id).map_or(Vec::new(), |t| t.locks.clone())
    };
    let st = sys.shared.state.lock();
    let is_alone = locks(&st)
        .iter()
        .all(|id| st.page_locks(st.lock(*id).page_id()) == [*id]);
    drop(st);
    let mut st = sys.shared.state.lock();
    if is_alone {
        for id in locks(&st) {
            st.unqueue(id);
        }
        st.trxs.remove(&trx_id);
    } else {
        st.release(trx_id, &mut Gone::default());
    }
}

#[test]
fn a_planted_old_look_is_found() {
    let test =
        concat!(module_path!(), "::nobody_waits_for_a_lock_that_is_gone");
    assert_bug_is_found(test, WAITER_MISSED, NEVER_GRANTED);
}

/// `LockState::may_be_waited_for` forgets those who wait for a table.
pub(super) const TABLE_WAIT_OVERLOOKED: &str = "table_wait_overlooked";
/// It forgets that somebody can wait for a row that the transaction has.
pub(super) const ROW_LOCK_OVERLOOKED: &str = "row_lock_overlooked";

#[test]
fn planted_oversights_are_found() {
    let test = concat!(module_path!(), "::each_circle_is_found");
    assert_bug_is_found(test, TABLE_WAIT_OVERLOOKED, "deadlock");
    assert_bug_is_found(test, ROW_LOCK_OVERLOOKED, "deadlock");
}

pub(super) const TWO_STEPS: &str = "time_out_in_two_steps";
const TIMED_OUT_WITH_LOCK: &str = "the wait timed out, but has the lock";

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

/// Shuttle finds the planted bug, and the schedule it prints shows the bug
/// again.
#[test]
fn planted_bug_is_found_and_replayed() {
    let test = concat!(module_path!(), "::timeout_meets_grant");
    assert_bug_is_found(test, TWO_STEPS, TIMED_OUT_WITH_LOCK);
}
