//! Tests of the lock system. A child module of `lock0lock`, so the
//! queue-level rules are tested directly on `LockState` as well as
//! through the public `LockSys` handle.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering},
    },
    time::Duration,
};

use pretty_assertions::assert_eq;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use super::*;
use crate::{
    innodb::innodb0types::{PageId, TrxId},
    lock::{
        lock0trx::{IsolationLevel, LockTrx, TableLocks, TrxHandle},
        lock0types::{
            LOCK_GAP, LOCK_INSERT_INTENTION, LOCK_ORDINARY, LOCK_REC,
            LOCK_REC_NOT_GAP, LOCK_TABLE, LOCK_WAIT, LockIndex, LockMode,
            PageRef, TypeMode,
        },
    },
};

// -------------------------------------------------------------------
// Fixtures.
// -------------------------------------------------------------------

struct TestTrx {
    id: TrxId,
    undo_no: AtomicU64,
    iso: IsolationLevel,
    table_locks: TableLocks,
}

impl LockTrx for TestTrx {
    fn id(&self) -> TrxId {
        self.id
    }

    fn undo_no(&self) -> u64 {
        self.undo_no.load(AtomicOrdering::Relaxed)
    }

    fn isolation_level(&self) -> IsolationLevel {
        self.iso
    }

    fn table_locks(&self) -> Option<&TableLocks> {
        Some(&self.table_locks)
    }
}

fn trx(id: u64) -> TrxHandle {
    trx_with(id, 0, IsolationLevel::RepeatableRead)
}

fn trx_with(id: u64, undo_no: u64, iso: IsolationLevel) -> TrxHandle {
    Arc::new(TestTrx {
        id: TrxId(id),
        undo_no: AtomicU64::new(undo_no),
        iso,
        table_locks: TableLocks::default(),
    })
}

const TABLE: u64 = 1;
const IDX: LockIndex = LockIndex { table_id: TABLE, index_id: 10 };
const S: TypeMode = LockMode::S.bits();
const X: TypeMode = LockMode::X.bits();
const SUP: usize = PAGE_HEAP_NO_SUPREMUM;
const INF: usize = PAGE_HEAP_NO_INFIMUM;

fn page(no: u32) -> PageRef {
    PageRef::new(PageId { space_id: 0, page_no: no }, 10)
}

fn p() -> PageRef {
    page(3)
}

fn sys() -> LockSys {
    LockSys::with_lock_wait_timeout(Some(Duration::from_secs(30)))
}

fn granted(r: Result<LockStatus, DbErr>) {
    match r {
        Ok(LockStatus::Granted) => {}
        Ok(LockStatus::Waiting(_)) => panic!("expected granted, got wait"),
        Err(e) => panic!("expected granted, got {e:?}"),
    }
}

fn waiting(r: Result<LockStatus, DbErr>) -> LockWait {
    match r {
        Ok(LockStatus::Waiting(w)) => w,
        Ok(LockStatus::Granted) => panic!("expected wait, got granted"),
        Err(e) => panic!("expected wait, got {e:?}"),
    }
}

fn rec(
    sys: &LockSys,
    t: &TrxHandle,
    mode: TypeMode,
    heap_no: usize,
) -> Result<LockStatus, DbErr> {
    sys.rec_lock(false, mode, p(), heap_no, IDX, t)
}

fn ix(sys: &LockSys, t: &TrxHandle) {
    granted(sys.lock_table(0, t, TABLE, LockMode::IX));
}

fn valid(sys: &LockSys) {
    sys.validate().unwrap_or_else(|e| panic!("invalid lock table: {e}"));
}

/// A standalone record lock struct for rule tests.
fn rlock(trx_id: u64, type_mode: TypeMode, heap_no: usize) -> Lock {
    let mut bits = FixedBitSet::with_capacity(80);
    bits.insert(heap_no);
    Lock {
        id: LockId(0),
        trx_id: TrxId(trx_id),
        type_mode: type_mode | LOCK_REC,
        kind: LockKind::Rec { page_id: p().page_id, index: IDX, bits },
    }
}

fn tlock(trx_id: u64, mode: LockMode) -> Lock {
    Lock {
        id: LockId(0),
        trx_id: TrxId(trx_id),
        type_mode: mode.bits() | LOCK_TABLE,
        kind: LockKind::Table { table_id: TABLE },
    }
}

// -------------------------------------------------------------------
// Mode matrices.
// -------------------------------------------------------------------

#[test]
fn compatibility_matrix_matches_reference() {
    use LockMode::*;
    let modes = [IS, IX, S, X, AutoInc];
    // IS IX S X AI, rows as in the lock0lock.c comment.
    let expected = [
        [true, true, true, false, true],
        [true, true, false, false, true],
        [true, false, true, false, false],
        [false, false, false, false, false],
        [true, true, false, false, false],
    ];
    for (i, a) in modes.iter().enumerate() {
        for (j, b) in modes.iter().enumerate() {
            assert_eq!(a.compatible(*b), expected[i][j], "{a} vs {b}");
            assert_eq!(a.compatible(*b), b.compatible(*a), "symmetric");
        }
    }
}

#[test]
fn strength_matrix_matches_reference() {
    use LockMode::*;
    let modes = [IS, IX, S, X, AutoInc];
    let expected = [
        [true, false, false, false, false],
        [true, true, false, false, false],
        [true, false, true, false, false],
        [true, true, true, true, true],
        [false, false, false, false, true],
    ];
    for (i, a) in modes.iter().enumerate() {
        for (j, b) in modes.iter().enumerate() {
            assert_eq!(a.stronger_or_eq(*b), expected[i][j], "{a} >= {b}");
        }
    }
}

#[test]
fn type_mode_bits_match_reference() {
    assert_eq!(
        (LOCK_TABLE, LOCK_REC, LOCK_WAIT, LOCK_ORDINARY),
        (16, 32, 256, 0)
    );
    assert_eq!(
        (LOCK_GAP, LOCK_REC_NOT_GAP, LOCK_INSERT_INTENTION),
        (512, 1024, 2048)
    );
    for m in [LockMode::IS, LockMode::IX, LockMode::S, LockMode::X] {
        assert_eq!(LockMode::from_type_mode(m.bits() | LOCK_WAIT), m);
    }
    assert_eq!(LockMode::AutoInc.bits(), 4);
}

// -------------------------------------------------------------------
// lock_rec_has_to_wait / lock_has_to_wait rules.
// -------------------------------------------------------------------

#[test]
fn rec_wait_rule_same_trx_never_waits() {
    assert!(!rec_has_to_wait(TrxId(1), X, &rlock(1, X, 5), false));
}

#[test]
fn rec_wait_rule_compatible_modes_never_wait() {
    assert!(!rec_has_to_wait(TrxId(1), S, &rlock(2, S, 5), false));
}

#[test]
fn rec_wait_rule_incompatible_ordinary_waits() {
    assert!(rec_has_to_wait(TrxId(1), X, &rlock(2, S, 5), false));
    assert!(rec_has_to_wait(TrxId(1), S, &rlock(2, X, 5), false));
    assert!(rec_has_to_wait(
        TrxId(1),
        X | LOCK_REC_NOT_GAP,
        &rlock(2, X | LOCK_REC_NOT_GAP, 5),
        false
    ));
}

#[test]
fn rec_wait_rule_gap_request_never_waits() {
    // Gap locks without insert intention do not wait for anything.
    assert!(!rec_has_to_wait(TrxId(1), X | LOCK_GAP, &rlock(2, X, 5), false));
    // Nor does any non-insert-intention request on the supremum.
    assert!(!rec_has_to_wait(TrxId(1), X, &rlock(2, X, SUP), true));
}

#[test]
fn rec_wait_rule_record_request_ignores_gap_locks() {
    assert!(!rec_has_to_wait(TrxId(1), X, &rlock(2, X | LOCK_GAP, 5), false));
    assert!(!rec_has_to_wait(
        TrxId(1),
        X | LOCK_REC_NOT_GAP,
        &rlock(2, S | LOCK_GAP, 5),
        false
    ));
}

#[test]
fn rec_wait_rule_insert_intention_waits_for_gap_and_next_key() {
    let ii = X | LOCK_GAP | LOCK_INSERT_INTENTION;
    assert!(rec_has_to_wait(TrxId(1), ii, &rlock(2, S | LOCK_GAP, 5), false));
    assert!(rec_has_to_wait(TrxId(1), ii, &rlock(2, S, 5), false));
    assert!(rec_has_to_wait(TrxId(1), ii, &rlock(2, X, SUP), true));
    // ... but not for a record-only lock.
    assert!(!rec_has_to_wait(
        TrxId(1),
        ii,
        &rlock(2, X | LOCK_REC_NOT_GAP, 5),
        false
    ));
}

#[test]
fn rec_wait_rule_nobody_waits_for_insert_intention() {
    let ii = X | LOCK_GAP | LOCK_INSERT_INTENTION;
    assert!(!rec_has_to_wait(TrxId(1), ii, &rlock(2, ii, 5), false));
    assert!(!rec_has_to_wait(TrxId(1), S, &rlock(2, ii, 5), false));
}

#[test]
fn has_to_wait_table_locks() {
    assert!(has_to_wait(&tlock(1, LockMode::S), &tlock(2, LockMode::IX)));
    assert!(!has_to_wait(&tlock(1, LockMode::IS), &tlock(2, LockMode::IX)));
    assert!(!has_to_wait(&tlock(1, LockMode::X), &tlock(1, LockMode::S)));
    assert!(has_to_wait(
        &tlock(1, LockMode::AutoInc),
        &tlock(2, LockMode::AutoInc)
    ));
}

#[test]
fn has_to_wait_record_uses_supremum_bit_of_waiting_lock() {
    // A waiting X on the supremum is a gap request: it waits for nothing
    // (unless insert intention).
    assert!(!has_to_wait(&rlock(1, X, SUP), &rlock(2, X, SUP)));
    let ii = X | LOCK_GAP | LOCK_INSERT_INTENTION;
    assert!(has_to_wait(&rlock(1, ii, SUP), &rlock(2, S, SUP)));
}

// -------------------------------------------------------------------
// Lock creation, fast and slow path.
// -------------------------------------------------------------------

/// Regression: the old rec_create_low asserted that a supremum lock HAS
/// LOCK_REC_NOT_GAP (inverted); every supremum request panicked in debug.
#[test]
fn supremum_lock_drops_gap_and_not_gap_flags() {
    let sys = sys();
    let t = trx(1);
    granted(rec(&sys, &t, X | LOCK_REC_NOT_GAP, SUP));
    granted(rec(&sys, &trx(2), S | LOCK_GAP, SUP));
    for l in sys.rec_locks(p().page_id) {
        assert_eq!(l.flags(), 0, "{l:?}");
    }
    valid(&sys);
}

#[test]
fn bitmap_is_sized_from_n_heap_plus_margin() {
    let mut st = LockState::default();
    let t = trx(1);
    st.ensure_trx(&t);
    let id = st.rec_create(X, PageRef::new(p().page_id, 10), 2, IDX, t.id());
    // 1 + (10 + 64) / 8 = 10 bytes.
    assert_eq!(st.lock(id).n_bits(), 80);
}

#[test]
fn fast_path_reuses_the_single_lock_on_the_page() {
    let sys = sys();
    let t = trx(1);
    for heap_no in 2..6 {
        granted(rec(&sys, &t, X, heap_no));
    }
    let locks = sys.rec_locks(p().page_id);
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].heap_nos, vec![2, 3, 4, 5]);
}

#[test]
fn impl_request_creates_no_lock_without_conflict() {
    let sys = sys();
    granted(sys.rec_lock(true, X | LOCK_REC_NOT_GAP, p(), 4, IDX, &trx(1)));
    assert_eq!(sys.n_locks(), 0);
}

#[test]
fn slow_path_stronger_lock_already_held() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &b, S, 7));
    granted(rec(&sys, &a, X, 4));
    let before = sys.n_locks();
    // X ordinary covers S, S|REC_NOT_GAP and S|GAP.
    granted(rec(&sys, &a, S, 4));
    granted(rec(&sys, &a, S | LOCK_REC_NOT_GAP, 4));
    granted(rec(&sys, &a, X | LOCK_GAP, 4));
    assert_eq!(sys.n_locks(), before);
}

#[test]
fn slow_path_reuses_similar_lock_of_same_trx() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &b, S, 2));
    granted(rec(&sys, &a, S, 3));
    granted(rec(&sys, &a, S, 4));
    assert_eq!(sys.trx_locks(a.id()).len(), 1);
    assert_eq!(sys.trx_locks(a.id())[0].heap_nos, vec![3, 4]);
}

#[test]
fn shared_locks_are_compatible() {
    let sys = sys();
    granted(rec(&sys, &trx(1), S, 4));
    granted(rec(&sys, &trx(2), S, 4));
    valid(&sys);
}

#[test]
fn exclusive_conflict_enqueues_a_waiting_request() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X, 4));
    let _w = waiting(rec(&sys, &b, X, 4));
    let wl = sys.wait_lock(b.id()).unwrap();
    assert!(wl.is_waiting());
    assert_eq!(wl.heap_nos, vec![4]);
    assert!(sys.is_waiting(b.id()));
    valid(&sys);
}

#[test]
fn gap_locks_never_conflict() {
    let sys = sys();
    granted(rec(&sys, &trx(1), X | LOCK_GAP, 4));
    granted(rec(&sys, &trx(2), X | LOCK_GAP, 4));
    granted(rec(&sys, &trx(3), S | LOCK_GAP, 4));
    valid(&sys);
}

#[test]
fn gap_request_does_not_wait_for_record_only_lock() {
    let sys = sys();
    granted(rec(&sys, &trx(1), X | LOCK_REC_NOT_GAP, 4));
    granted(rec(&sys, &trx(2), X | LOCK_GAP, 4));
    // A next-key request does wait.
    let _w = waiting(rec(&sys, &trx(3), S, 4));
    valid(&sys);
}

#[test]
fn waiting_request_blocks_later_requests() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, S, 4));
    let _wb = waiting(rec(&sys, &b, X, 4));
    // S is compatible with A's S but not with B's waiting X.
    let _wc = waiting(rec(&sys, &c, S, 4));
    valid(&sys);
}

// -------------------------------------------------------------------
// Insert intention.
// -------------------------------------------------------------------

#[test]
fn insert_check_without_locks_needs_nothing() {
    let sys = sys();
    let t = trx(1);
    ix(&sys, &t);
    let c = sys.rec_insert_check_and_lock(0, &t, p(), 4, IDX).unwrap();
    assert!(c.status.is_granted());
    assert!(!c.inherit);
    assert_eq!(sys.rec_locks(p().page_id).len(), 0);
}

#[test]
fn insert_check_own_locks_do_not_block() {
    let sys = sys();
    let t = trx(1);
    ix(&sys, &t);
    granted(rec(&sys, &t, X, 4));
    let c = sys.rec_insert_check_and_lock(0, &t, p(), 4, IDX).unwrap();
    assert!(c.status.is_granted());
    assert!(c.inherit);
}

#[test]
fn insert_waits_for_next_key_lock_and_not_for_other_inserts() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    for t in [&a, &b, &c] {
        ix(&sys, t);
    }
    granted(rec(&sys, &a, S, 4));
    let cb = sys.rec_insert_check_and_lock(0, &b, p(), 4, IDX).unwrap();
    let LockStatus::Waiting(wb) = cb.status else { panic!("b must wait") };
    let wl = sys.wait_lock(b.id()).unwrap();
    assert!(wl.is_gap() && wl.is_insert_intention());
    // C's insert waits for A's S but not for B's insert intention.
    let cc = sys.rec_insert_check_and_lock(0, &c, p(), 4, IDX).unwrap();
    let LockStatus::Waiting(wc) = cc.status else { panic!("c must wait") };
    valid(&sys);
    sys.release(a.id());
    assert!(!sys.is_waiting(b.id()) && !sys.is_waiting(c.id()));
    valid(&sys);
    drop((wb, wc));
    // Granted insert intention locks do not block a reader.
    granted(rec(&sys, &a, S | LOCK_REC_NOT_GAP, 4));
}

/// *Transactions T-L4:* two transactions have locked the same gap, and both
/// insert into it. The second one finds the deadlock, and the first one
/// inserts once it has ended.
#[rstest::rstest]
#[tokio::test]
async fn two_inserts_into_a_gap_that_both_have_locked(
    #[values(S, X, S | LOCK_GAP, X | LOCK_GAP)] a_has: TypeMode,
    #[values(S | LOCK_GAP, X | LOCK_GAP)] b_has: TypeMode,
) {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    ix(&sys, &a);
    ix(&sys, &b);
    granted(rec(&sys, &a, a_has, 4));
    granted(rec(&sys, &b, b_has, 4));
    let insert = |t| sys.rec_insert_check_and_lock(0, t, p(), 4, IDX);
    let LockStatus::Waiting(wa) = insert(&a).unwrap().status else {
        panic!("a must wait")
    };
    assert_eq!(insert(&b).err(), Some(DbErr::Deadlock));
    valid(&sys);
    sys.release(b.id());
    assert_eq!(wa.wait().await, Ok(()));
    assert!(insert(&a).unwrap().status.is_granted());
    valid(&sys);
}

#[test]
fn insert_does_not_wait_for_record_only_lock() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    ix(&sys, &a);
    ix(&sys, &b);
    granted(rec(&sys, &a, X | LOCK_REC_NOT_GAP, 4));
    let c = sys.rec_insert_check_and_lock(0, &b, p(), 4, IDX).unwrap();
    assert!(c.status.is_granted());
}

#[test]
fn no_locking_flag_skips_everything() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    ix(&sys, &a);
    granted(rec(&sys, &a, X, 4));
    let c = sys
        .rec_insert_check_and_lock(BTR_NO_LOCKING_FLAG, &b, p(), 4, IDX)
        .unwrap();
    assert!(c.status.is_granted());
    granted(sys.lock_table(BTR_NO_LOCKING_FLAG, &b, TABLE, LockMode::X));
    assert!(sys.trx_locks(b.id()).is_empty());
}

// -------------------------------------------------------------------
// Implicit locks, read/modify checks.
// -------------------------------------------------------------------

#[test]
fn clust_modify_converts_implicit_lock_and_waits() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    ix(&sys, &a);
    ix(&sys, &b);
    // A inserted heap 5 (implicit lock); B wants to modify it.
    let _w = waiting(sys.clust_rec_modify_check_and_lock(
        0,
        &b,
        p(),
        5,
        IDX,
        Some(&a),
    ));
    let on = sys.rec_locks_on(p().page_id, 5);
    assert_eq!(on[0].trx_id, a.id());
    assert!(on[0].is_rec_not_gap() && on[0].mode() == LockMode::X);
    assert!(on[1].is_waiting() && on[1].trx_id == b.id());
    valid(&sys);
}

/// The holder of an implicit lock that committed (released its locks)
/// after the caller read the record.
struct CommittedTrx(TrxId);

impl LockTrx for CommittedTrx {
    fn id(&self) -> TrxId {
        self.0
    }

    fn undo_no(&self) -> u64 {
        0
    }

    fn is_active(&self) -> bool {
        false
    }
}

#[test]
fn implicit_lock_of_a_committed_trx_is_not_converted() {
    let sys = sys();
    let (b, c) = (trx(2), trx(3));
    let a: TrxHandle = Arc::new(CommittedTrx(TrxId(1)));
    granted(sys.lock_table(0, &b, TABLE, LockMode::IS));
    granted(sys.lock_table(0, &c, TABLE, LockMode::IS));
    // C holds S on heap 5; B's read finds A's trx id on the record, but A
    // has committed since: no X lock is made for A (it would conflict
    // with C's S lock and never be released).
    granted(sys.clust_rec_read_check_and_lock(
        0,
        &c,
        p(),
        5,
        IDX,
        LockMode::S,
        LOCK_REC_NOT_GAP,
        None,
    ));
    granted(sys.clust_rec_read_check_and_lock(
        0,
        &b,
        p(),
        5,
        IDX,
        LockMode::S,
        LOCK_REC_NOT_GAP,
        Some(&a),
    ));
    let on = sys.rec_locks_on(p().page_id, 5);
    assert!(on.iter().all(|l| l.trx_id != TrxId(1)), "{on:?}");
    valid(&sys);
}

#[test]
fn modify_of_own_implicit_lock_creates_nothing() {
    let sys = sys();
    let a = trx(1);
    ix(&sys, &a);
    granted(sys.clust_rec_modify_check_and_lock(0, &a, p(), 5, IDX, None));
    granted(sys.sec_rec_modify_check_and_lock(0, &a, p(), 5, IDX));
    assert_eq!(sys.rec_locks(p().page_id).len(), 0);
}

/// A lock that is tried doesn't pass a request that waits. If it isn't granted,
/// nothing is left.
#[test]
fn a_tried_lock_is_granted_at_once_or_not_at_all() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    let try_rec = |t, mode| {
        let (flags, gap) = (LOCK_ONLY_NOW_FLAG, LOCK_REC_NOT_GAP);
        match sys.clust_rec_read_check_and_lock(
            flags,
            t,
            p(),
            5,
            IDX,
            mode,
            gap,
            None,
        ) {
            Err(DbErr::LockWait) => false,
            r => r.unwrap().is_granted(),
        }
    };
    let n_locks = || sys.rec_locks_on(p().page_id, 5).len();
    granted(sys.lock_table(0, &a, TABLE, LockMode::IS));
    assert!(try_rec(&a, LockMode::S));
    ix(&sys, &b);
    ix(&sys, &c);
    assert!(try_rec(&c, LockMode::S));
    assert!(!try_rec(&b, LockMode::X));
    assert_eq!(n_locks(), 2);
    sys.release(c.id());
    let _wait = waiting(rec(&sys, &b, X | LOCK_REC_NOT_GAP, 5));
    ix(&sys, &c);
    assert!(!try_rec(&c, LockMode::S));
    assert_eq!(n_locks(), 2);
    valid(&sys);
}

#[test]
fn locking_read_on_supremum_skips_implicit_conversion() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(sys.lock_table(0, &b, TABLE, LockMode::IS));
    granted(sys.clust_rec_read_check_and_lock(
        0,
        &b,
        p(),
        SUP,
        IDX,
        LockMode::S,
        LOCK_ORDINARY,
        Some(&a),
    ));
    let on = sys.rec_locks_on(p().page_id, SUP);
    assert_eq!(on.len(), 1);
    assert_eq!(on[0].trx_id, b.id());
    granted(sys.sec_rec_read_check_and_lock(
        0,
        &b,
        p(),
        6,
        IDX,
        LockMode::S,
        LOCK_REC_NOT_GAP,
        None,
    ));
}

#[test]
fn rec_unlock_releases_bit_and_grants_waiter() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X | LOCK_REC_NOT_GAP, 4));
    let w = waiting(rec(&sys, &b, X | LOCK_REC_NOT_GAP, 4));
    assert!(!sys.rec_unlock(a.id(), p().page_id, 4, LockMode::S));
    assert!(sys.rec_unlock(a.id(), p().page_id, 4, LockMode::X));
    assert!(!sys.is_waiting(b.id()));
    drop(w);
    valid(&sys);
}

/// The status variables about lock waits. As in 1.0.6, a wait counts from
/// the moment the transaction is suspended, its time counts at the end, and
/// waits for table locks don't count.
#[tokio::test(start_paused = true)]
async fn waits_for_records_are_counted() {
    let sys = sys();
    let stats = || {
        let w = sys.row_waits();
        [&w.count, &w.waiting, &w.total_us, &w.max_us]
            .map(|n| n.load(AtomicOrdering::Relaxed))
    };
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X | LOCK_REC_NOT_GAP, 4));
    let ms = Duration::from_millis;
    let w = waiting(rec(&sys, &b, X | LOCK_REC_NOT_GAP, 4));
    assert_eq!(stats(), [0; 4]);
    let wait = tokio::spawn(w.wait());
    tokio::time::sleep(ms(200)).await;
    assert_eq!(stats(), [1, 1, 0, 0]);
    sys.release(a.id());
    wait.await.unwrap().unwrap();
    assert_eq!(stats(), [1, 0, 200_000, 200_000]);

    // One that runs into the timeout, and one that is given up.
    granted(rec(&sys, &b, X | LOCK_REC_NOT_GAP, 4));
    for (limit, total) in [(500, 700_000), (100, 800_000)] {
        sys.set_lock_wait_timeout(Some(ms(500)));
        let w = waiting(rec(&sys, &a, X | LOCK_REC_NOT_GAP, 4));
        let r = tokio::time::timeout(ms(limit), w.wait()).await;
        assert!(!matches!(r, Ok(Ok(()))));
        assert_eq!(stats()[1..], [0, total, 500_000]);
    }
    assert_eq!(stats()[0], 3);

    granted(sys.lock_table(0, &b, TABLE, LockMode::X));
    let w = waiting(sys.lock_table(0, &a, TABLE, LockMode::X));
    w.wait().await.unwrap_err();
    assert_eq!(stats()[0], 3);
}

#[tokio::test]
async fn a_suspended_transaction_is_reported_and_counted() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    let (tell, told) = std::sync::mpsc::channel();
    sys.on_suspend(move || tell.send(()).unwrap());
    granted(rec(&sys, &a, X | LOCK_REC_NOT_GAP, 4));
    let w = waiting(rec(&sys, &b, X | LOCK_REC_NOT_GAP, 4));
    // The request is in the queue, but the caller still has to release its
    // latches.
    assert_eq!((sys.n_suspended(), told.try_iter().count()), (0, 0));
    let wait = tokio::spawn(w.wait());
    while sys.n_suspended() == 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(told.try_iter().count(), 1);
    sys.release(a.id());
    assert_eq!(sys.n_suspended(), 0);
    wait.await.unwrap().unwrap();
}

// -------------------------------------------------------------------
// Table locks.
// -------------------------------------------------------------------

#[test]
fn table_intention_locks_are_compatible() {
    let sys = sys();
    granted(sys.lock_table(0, &trx(1), TABLE, LockMode::IS));
    granted(sys.lock_table(0, &trx(2), TABLE, LockMode::IX));
    granted(sys.lock_table(0, &trx(3), TABLE, LockMode::AutoInc));
    let _w = waiting(sys.lock_table(0, &trx(4), TABLE, LockMode::S));
    let _w2 = waiting(sys.lock_table(0, &trx(5), TABLE, LockMode::AutoInc));
    valid(&sys);
}

#[test]
fn table_has_stronger_lock() {
    let sys = sys();
    let a = trx(1);
    assert!(!sys.table_has(a.id(), TABLE, LockMode::IS));
    granted(sys.lock_table(0, &a, TABLE, LockMode::X));
    for m in [LockMode::IS, LockMode::IX, LockMode::S, LockMode::X] {
        assert!(sys.table_has(a.id(), TABLE, m));
        granted(sys.lock_table(0, &a, TABLE, m));
    }
    assert_eq!(sys.table_locks(TABLE).len(), 1);
    assert!(!sys.table_has(trx(2).id(), TABLE, LockMode::IS));
}

/// Each transaction knows exactly the locks that it has on the tables 1 to 4.
fn know_what_they_have(sys: &LockSys, trxs: &[&TrxHandle]) {
    for t in trxs {
        for table in 1..=4 {
            let granted = sys.table_locks(table).into_iter();
            let granted = granted.filter(|l| !l.is_waiting());
            let own: Vec<_> = granted.filter(|l| l.trx_id == t.id()).collect();
            for m in (0..5).map(LockMode::from_type_mode) {
                assert_eq!(
                    sys.knows_table_lock(t, table, m),
                    own.iter().any(|l| l.mode().stronger_or_eq(m)),
                    "trx {}, table {table}, {m}",
                    t.id()
                );
            }
        }
    }
    valid(sys);
}

#[test]
fn a_transaction_knows_its_table_locks() {
    use LockMode::{AutoInc, IS, IX, S, X};
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    let all = [&a, &b, &c];
    for m in [IS, IX, AutoInc] {
        granted(sys.lock_table(0, &a, TABLE, m));
        know_what_they_have(&sys, &all);
    }
    for (table, m) in [(2, S), (3, X), (4, IX)] {
        assert!(sys.try_lock_table(&a, table, m));
        know_what_they_have(&sys, &all);
    }
    // There is no room for a fifth table. It has the lock nevertheless.
    granted(sys.lock_table(0, &a, 5, X));
    assert!(!sys.knows_table_lock(&a, 5, X) && sys.table_has(a.id(), 5, X));
    assert!(sys.try_lock_table(&a, 5, IX));
    assert_eq!(sys.table_locks(5).len(), 1);

    // Nobody knows of a lock that it waits for.
    let w = waiting(sys.lock_table(0, &b, 3, IX));
    assert!(!sys.try_lock_table(&c, 3, IS));
    know_what_they_have(&sys, &all);
    drop(w);
    know_what_they_have(&sys, &all);
    let w = waiting(sys.lock_table(0, &b, 3, IX));
    sys.hand_over_table_locks(a.id(), &c, 3);
    assert!(sys.knows_table_lock(&c, 3, X));
    know_what_they_have(&sys, &all);
    assert!(sys.is_waiting(b.id()));
    sys.release(c.id());
    assert!(sys.knows_table_lock(&b, 3, IX));
    know_what_they_have(&sys, &all);
    drop(w);

    // TRUNCATE leaves the locks on the table, and DROP removes them.
    sys.remove_all_on_table(4, false);
    assert!(sys.knows_table_lock(&a, 4, IX));
    sys.remove_all_on_table(4, true);
    assert!(!sys.knows_table_lock(&a, 4, IS));
    know_what_they_have(&sys, &all);
    // Now there is room for another one.
    granted(sys.lock_table(0, &a, 6, S));
    assert!(sys.knows_table_lock(&a, 6, S));
    for t in all {
        sys.release(t.id());
        know_what_they_have(&sys, &all);
        assert!(!sys.knows_table_lock(t, 6, IS));
    }
}

/// The victim of a deadlock loses the request, and keeps what it had.
#[test]
fn a_victim_knows_only_what_it_has_left() {
    use LockMode::{S, X};
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(sys.lock_table(0, &a, 1, S));
    granted(sys.lock_table(0, &b, 2, S));
    let w = waiting(sys.lock_table(0, &a, 2, X));
    let r = sys.lock_table(0, &b, 1, X);
    assert!(matches!(r, Err(DbErr::Deadlock)) || !sys.is_waiting(a.id()));
    know_what_they_have(&sys, &[&a, &b]);
    assert!(sys.knows_table_lock(&a, 1, S));
    assert!(sys.knows_table_lock(&b, 2, S));
    drop((w, r));
    know_what_they_have(&sys, &[&a, &b]);
}

/// A client can ask for `LOCK_NONE` ([`LockMode::compatible`]).
#[test]
fn a_lock_without_a_mode_is_not_noted() {
    let sys = sys();
    let a = trx(1);
    granted(sys.lock_table(0, &a, TABLE, LockMode::None));
    know_what_they_have(&sys, &[&a]);
    sys.release(a.id());
    know_what_they_have(&sys, &[&a]);
}

#[test]
fn table_weaker_lock_does_not_cover_stronger() {
    let sys = sys();
    let a = trx(1);
    granted(sys.lock_table(0, &a, TABLE, LockMode::IS));
    assert!(!sys.table_has(a.id(), TABLE, LockMode::IX));
    granted(sys.lock_table(0, &a, TABLE, LockMode::IX));
    assert_eq!(sys.table_locks(TABLE).len(), 2);
}

#[test]
fn table_waiters_are_granted_in_order() {
    let sys = sys();
    let (a, b, c, d) = (trx(1), trx(2), trx(3), trx(4));
    granted(sys.lock_table(0, &a, TABLE, LockMode::X));
    let wb = waiting(sys.lock_table(0, &b, TABLE, LockMode::S));
    let wc = waiting(sys.lock_table(0, &c, TABLE, LockMode::IS));
    let wd = waiting(sys.lock_table(0, &d, TABLE, LockMode::IX));
    sys.release(a.id());
    // B (S) and C (IS) are granted; D (IX) still waits for B's S.
    assert!(!sys.is_waiting(b.id()));
    assert!(!sys.is_waiting(c.id()));
    assert!(sys.is_waiting(d.id()));
    valid(&sys);
    sys.release(b.id());
    assert!(!sys.is_waiting(d.id()));
    valid(&sys);
    drop((wb, wc, wd));
}

#[test]
fn table_exclusive_check() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    assert!(!sys.is_table_exclusive(TABLE, a.id()));
    granted(sys.lock_table(0, &a, TABLE, LockMode::IX));
    granted(sys.lock_table(0, &a, TABLE, LockMode::AutoInc));
    assert!(sys.is_table_exclusive(TABLE, a.id()));
    granted(sys.lock_table(0, &b, TABLE, LockMode::IS));
    assert!(!sys.is_table_exclusive(TABLE, a.id()));
}

#[test]
fn remove_all_on_table_keeps_sx_unless_asked() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(sys.lock_table(0, &a, TABLE, LockMode::S));
    granted(sys.lock_table(0, &b, TABLE, LockMode::IS));
    granted(rec(&sys, &b, S, 4));
    granted(sys.lock_table(0, &b, 2, LockMode::IX));
    sys.remove_all_on_table(TABLE, false);
    // Truncate: the record locks go; the table locks stay.
    let left: Vec<_> = sys.table_locks(TABLE);
    assert_eq!(left.len(), 2);
    assert!(sys.rec_locks(p().page_id).is_empty());
    assert_eq!(sys.table_locks(2).len(), 1);
    sys.remove_all_on_table(TABLE, true);
    assert!(sys.table_locks(TABLE).is_empty());
    valid(&sys);
}

/// A truncate while another transaction waits for a record lock of the
/// table (ib_mt_drv): the waiting lock is left alone, the blocker's lock
/// goes and the waiter is granted, and both keep their IX table locks.
#[test]
fn remove_all_on_table_for_truncate_with_a_waiter() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(sys.lock_table(0, &a, TABLE, LockMode::IX));
    granted(sys.lock_table(0, &b, TABLE, LockMode::IX));
    granted(rec(&sys, &a, X, 4));
    let w = waiting(rec(&sys, &b, X, 4));
    sys.remove_all_on_table(TABLE, false);
    assert!(!sys.is_waiting(b.id()));
    drop(w);
    assert!(sys.table_has(a.id(), TABLE, LockMode::IX));
    assert!(sys.table_has(b.id(), TABLE, LockMode::IX));
    valid(&sys);
}

/// Somebody waits for a lock on a dropped table, or on one of its records: all
/// locks stay until the wait has ended.
#[rstest::rstest]
fn remove_all_on_table_leaves_a_waiter(#[values(true, false)] record: bool) {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(sys.lock_table(0, &a, TABLE, LockMode::IX));
    let w = if record {
        granted(rec(&sys, &a, X, 4));
        granted(sys.lock_table(0, &b, TABLE, LockMode::IX));
        waiting(rec(&sys, &b, X, 4))
    } else {
        waiting(sys.lock_table(0, &b, TABLE, LockMode::X))
    };
    assert!(!sys.remove_all_on_table(TABLE, true));
    assert!(sys.is_waiting(b.id()));
    assert!(sys.table_has(a.id(), TABLE, LockMode::IX));
    sys.release(a.id());
    assert!(!sys.is_waiting(b.id()));
    drop(w);
    assert!(sys.remove_all_on_table(TABLE, true));
    assert!(sys.table_locks(TABLE).is_empty());
    valid(&sys);
}

// -------------------------------------------------------------------
// Release and grant.
// -------------------------------------------------------------------

#[test]
fn release_grants_record_waiters_fifo() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, X, 4));
    let wb = waiting(rec(&sys, &b, X, 4));
    let wc = waiting(rec(&sys, &c, X, 4));
    sys.release(a.id());
    assert!(!sys.is_waiting(b.id()));
    assert!(sys.is_waiting(c.id()));
    valid(&sys);
    sys.release(b.id());
    assert!(!sys.is_waiting(c.id()));
    valid(&sys);
    sys.release(c.id());
    assert_eq!(sys.n_locks(), 0);
    assert_eq!(sys.n_trxs(), 0);
    drop((wb, wc));
}

#[test]
fn release_grants_all_compatible_waiters() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, X, 4));
    let wb = waiting(rec(&sys, &b, S, 4));
    let wc = waiting(rec(&sys, &c, S, 4));
    sys.release(a.id());
    assert!(!sys.is_waiting(b.id()) && !sys.is_waiting(c.id()));
    valid(&sys);
    drop((wb, wc));
}

/// Regression: rec_dequeue_from_page removed the first lock on the page
/// (its `find` compared the page id with itself) instead of the lock
/// being released, and never granted waiters.
#[test]
fn release_removes_exactly_the_trx_locks_and_grants() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, X, 3));
    granted(rec(&sys, &b, X, 4));
    let wc = waiting(rec(&sys, &c, X, 4));
    sys.release(b.id());
    let on3 = sys.rec_locks_on(p().page_id, 3);
    assert_eq!(on3.len(), 1);
    assert_eq!(on3[0].trx_id, a.id());
    let on4 = sys.rec_locks_on(p().page_id, 4);
    assert_eq!(on4.len(), 1);
    assert_eq!(on4[0].trx_id, c.id());
    assert!(!on4[0].is_waiting());
    valid(&sys);
    drop(wc);
}

/// As 1.0.6 does it (`lock_release_off_kernel`): one lock after the other goes,
/// and the transaction stays until the last one is gone.
fn release_step_by_step(st: &mut LockState, trx_id: TrxId) {
    while let Some(&id) = st.trx(trx_id).locks.last() {
        let is_rec = st.lock(id).is_rec();
        if st.lock(id).is_wait() {
            st.reset_lock_and_trx_wait(id);
        }
        if is_rec {
            st.rec_dequeue_from_page(id);
        } else {
            st.table_dequeue(id);
        }
    }
    let entry = st.trxs.remove(&trx_id).unwrap();
    if let Some(notify) = &entry.notify {
        notify.notify_one();
    }
}

/// A release leaves behind what the one of 1.0.6 does, and grants the same
/// locks, whatever the transaction has and whoever else is in the queues.
#[test]
fn a_release_is_that_of_1_0_6() {
    const TABLE_MODES: [LockMode; 4] =
        [LockMode::IS, LockMode::IX, LockMode::S, LockMode::X];
    let mut rng = ChaCha8Rng::seed_from_u64(901);
    let (mut n_granted, mut n_waited, mut n_many) = (0, 0, 0);
    for _ in 0..20_000 {
        let n_trxs = rng.random_range(1..=5);
        let script: Vec<_> = (0..rng.random_range(1..=12))
            .map(|_| {
                let id = rng.random_range(1..=n_trxs);
                let place: u64 = rng.random_range(0..4);
                (id, place, TABLE_MODES[rng.random_range(0..4)])
            })
            .collect();
        let build = || {
            let mut st = LockState::default();
            for &(id, place, mode) in &script {
                let id = st.ensure_trx(&trx(id));
                // Who waits can't ask for anything else.
                if st.trx(id).lock_wait {
                    continue;
                }
                // The victim of a deadlock keeps what it has.
                let _ = match place {
                    0 | 1 => st.lock_table(id, TABLE + place, mode),
                    _ => {
                        let m = if mode == LockMode::S { S } else { X };
                        let page = page(place as u32);
                        let heap_no = 2 + mode as usize % 2;
                        st.rec_lock(false, m, page, heap_no, IDX, id)
                    }
                };
            }
            st
        };
        let of_all = |st: &LockState| {
            st.validate(true).unwrap();
            let mut locks: Vec<_> =
                st.locks.values().map(Lock::info).collect();
            locks.sort_by_key(|l| l.id);
            let mut trxs: Vec<_> = (st.trxs.iter())
                .map(|(id, t)| {
                    (id.0, t.locks.clone(), t.wait_lock, t.lock_wait)
                })
                .collect();
            trxs.sort();
            (locks, st.rec_hash.len(), trxs)
        };
        let id = TrxId(script[0].0);
        let (mut st, mut expected) = (build(), build());
        let n_waits =
            |st: &LockState| st.trxs.values().filter(|t| t.lock_wait).count();
        let waits = st.trx(id).lock_wait as usize;
        let before = n_waits(&st);
        n_waited += waits;
        let mut gone = Gone::default();
        n_many += (st.trx(id).locks.len() > gone.locks.len()) as usize;
        st.release(id, &mut gone);
        release_step_by_step(&mut expected, id);
        assert_eq!(of_all(&st), of_all(&expected), "{script:?}");
        n_granted += (n_waits(&st) + waits < before) as usize;
    }
    let n = (n_granted, n_waited, n_many);
    assert!(n_granted > 1_000 && n_waited > 1_000 && n_many > 100, "{n:?}");
}

/// A transaction is released while it waits, and after the request it has
/// inherited another lock on the page. The blocker of the request is gone, but
/// nobody has looked at the queue since.
#[test]
fn a_release_grants_nothing_to_itself() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X, 4));
    let w = waiting(rec(&sys, &b, X, 4));
    {
        let mut st = sys.shared.state.lock();
        st.rec_add_to_queue(X | LOCK_GAP, p(), 5, IDX, b.id());
        let of_a = st.trx(a.id()).locks[0];
        st.lock_mut(of_a).reset_nth_bit(4);
    }
    sys.release(b.id());
    assert!(sys.trx_locks(b.id()).is_empty());
    valid(&sys);
    sys.release(a.id());
    assert_eq!((sys.n_locks(), sys.n_trxs()), (0, 0));
    drop(w);
}

/// The wait of a transaction that has ended doesn't get hold of another one
/// with the same id.
#[tokio::test]
async fn an_old_wait_ends_if_its_transaction_has() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X, 4));
    let w = waiting(rec(&sys, &b, X, 4));
    sys.release(b.id());
    granted(rec(&sys, &trx(2), X, 5));
    w.wait().await.unwrap();
    assert_eq!(sys.trx_locks(b.id()).len(), 1);
    valid(&sys);
}

/// The entries of tables without a lock stay, but not more than
/// [`KEPT_TABLES`] of them, also if one transaction had all the locks.
#[test]
fn not_too_many_tables_without_a_lock_stay() {
    let mut st = LockState::default();
    let n = KEPT_TABLES as u64 + 10;
    for id in [1, 2] {
        let id = st.ensure_trx(&trx(id));
        for table in 1..=n {
            st.lock_table(id, table, LockMode::IX).unwrap();
        }
        assert_eq!(st.tables.len(), n as usize);
        st.validate(true).unwrap();
        st.release(id, &mut Gone::default());
        assert!(st.tables.len() <= KEPT_TABLES);
        st.validate(true).unwrap();
    }
}

/// However many tables are dropped or truncated, a table that is still in use
/// keeps its entry between two transactions, also if it is first used after
/// many have gone. It goes only once for each [`KEPT_TABLES`] others.
#[test]
fn dropped_tables_leave_room_for_the_entries_of_others() {
    let sys = sys();
    let n = 3 * KEPT_TABLES as u64;
    let mut n_lost = 0;
    for i in 1..=n {
        let (user, ddl, old) = (trx(3 * i), trx(3 * i + 1), 2 + i);
        let used = if i <= n / 2 { 1 } else { 2 };
        granted(sys.lock_table(0, &ddl, old, LockMode::IX));
        if i % 2 == 0 {
            // A truncate: the lock on the old number goes later.
            assert!(sys.remove_all_on_table(old, false));
            sys.release(ddl.id());
        } else {
            sys.release(ddl.id());
            assert!(sys.remove_all_on_table(old, true));
        }
        granted(sys.lock_table(0, &user, used, LockMode::IX));
        sys.release(user.id());
        let st = sys.shared.state.lock();
        n_lost += !st.tables.contains_key(&used) as u64;
        assert!(st.tables.len() <= KEPT_TABLES);
    }
    valid(&sys);
    assert!(n_lost <= 3, "{n_lost}");
}

/// Regression: txn_locks kept a trx's old wait edge after the grant, so
/// a later request formed a false cycle.
#[test]
fn granted_wait_leaves_no_stale_wait_for_edge() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &b, X, 4));
    let wa = waiting(rec(&sys, &a, X, 4));
    // B gives up its lock on 4 (unlock), A is granted.
    assert!(sys.rec_unlock(b.id(), p().page_id, 4, LockMode::X));
    assert!(sys.wait_lock(a.id()).is_none());
    drop(wa);
    // B waits for A: no deadlock.
    let _wb = waiting(rec(&sys, &b, X, 4));
    valid(&sys);
}

#[test]
fn cancel_wait_removes_request_and_grants_behind() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, S, 4));
    let wb = waiting(rec(&sys, &b, X, 4));
    let wc = waiting(rec(&sys, &c, S, 4));
    sys.cancel_wait(b.id());
    assert!(sys.trx_locks(b.id()).is_empty());
    assert!(!sys.is_waiting(c.id()));
    valid(&sys);
    drop((wb, wc));
}

#[test]
fn dropping_an_unawaited_lock_wait_cancels_it() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X, 4));
    let w = waiting(rec(&sys, &b, X, 4));
    assert_eq!(sys.n_locks(), 2);
    drop(w);
    assert_eq!(sys.n_locks(), 1);
    assert!(!sys.is_waiting(b.id()));
    valid(&sys);
}

#[test]
fn stale_lock_wait_does_not_cancel_a_newer_wait() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X, 4));
    granted(rec(&sys, &a, X, 5));
    let old = waiting(rec(&sys, &b, X, 4));
    assert!(sys.rec_unlock(a.id(), p().page_id, 4, LockMode::X));
    let _new = waiting(rec(&sys, &b, X, 5));
    drop(old);
    assert!(sys.is_waiting(b.id()));
}

// -------------------------------------------------------------------
// Deadlocks.
// -------------------------------------------------------------------

#[test]
fn two_trx_record_deadlock_rolls_back_requester() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X, 3));
    granted(rec(&sys, &b, X, 4));
    let wa = waiting(rec(&sys, &a, X, 4));
    // Equal weights: the requester (start) is the victim.
    assert_eq!(rec(&sys, &b, X, 3).err(), Some(DbErr::Deadlock));
    // B's request was removed, its granted lock kept (old rec_discard
    // removed all of the trx's locks on the page).
    let bl = sys.trx_locks(b.id());
    assert_eq!(bl.len(), 1);
    assert_eq!(bl[0].heap_nos, vec![4]);
    assert!(sys.is_waiting(a.id()));
    valid(&sys);
    sys.release(b.id());
    assert!(!sys.is_waiting(a.id()));
    drop(wa);
}

#[tokio::test]
async fn lighter_waiting_trx_is_chosen_as_victim() {
    let sys = sys();
    let a = trx(1);
    let b = trx_with(2, 100, IsolationLevel::RepeatableRead);
    granted(rec(&sys, &a, X, 3));
    granted(rec(&sys, &b, X, 4));
    let wa = waiting(rec(&sys, &a, X, 4));
    // B is heavier: A (waiting) becomes the victim, B waits.
    let wb = waiting(rec(&sys, &b, X, 3));
    assert_eq!(wa.wait().await, Err(DbErr::Deadlock));
    assert!(sys.wait_lock(a.id()).is_none());
    valid(&sys);
    sys.release(a.id());
    assert_eq!(wb.wait().await, Ok(()));
    valid(&sys);
}

/// *Transactions T-L2:* the victim of a deadlock drops its wait before it
/// hears of it. Its next wait is not taken for one of a victim.
#[tokio::test]
async fn a_victim_that_drops_its_wait_can_wait_again() {
    let sys = sys();
    let a = trx(1);
    let b = trx_with(2, 100, IsolationLevel::RepeatableRead);
    let c = trx(3);
    granted(rec(&sys, &a, X, 3));
    granted(rec(&sys, &b, X, 4));
    granted(rec(&sys, &c, X, 5));
    let wa = waiting(rec(&sys, &a, X, 4));
    let _wb = waiting(rec(&sys, &b, X, 3));
    drop(wa);
    valid(&sys);
    let wa = waiting(rec(&sys, &a, X, 5));
    sys.release(c.id());
    assert_eq!(wa.wait().await, Ok(()));
    valid(&sys);
}

#[test]
fn table_deadlock_is_detected() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(sys.lock_table(0, &a, 1, LockMode::S));
    granted(sys.lock_table(0, &b, 2, LockMode::S));
    let _wa = waiting(sys.lock_table(0, &a, 2, LockMode::X));
    assert_eq!(
        sys.lock_table(0, &b, 1, LockMode::X).err(),
        Some(DbErr::Deadlock)
    );
    assert!(sys.table_locks(1).len() == 1);
    valid(&sys);
}

/// Regression: the old search went in the wrong direction and compared
/// a table wait_lock with itself.
#[test]
fn deadlock_three_trx_cycle_mixed_table_and_record() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(sys.lock_table(0, &a, 7, LockMode::X));
    granted(rec(&sys, &b, X, 4));
    granted(rec(&sys, &c, X, 5));
    let _wb = waiting(sys.lock_table(0, &b, 7, LockMode::IS)); // B -> A
    let _wc = waiting(rec(&sys, &c, X, 4)); // C -> B
    assert_eq!(rec(&sys, &a, X, 5).err(), Some(DbErr::Deadlock)); // A -> C
    valid(&sys);
}

#[test]
fn no_deadlock_for_plain_waits_chain() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, X, 3));
    let _wb = waiting(rec(&sys, &b, X, 3));
    let _wc = waiting(rec(&sys, &c, X, 3));
    valid(&sys);
}

#[test]
fn too_deep_search_rolls_back_requester() {
    let sys = sys();
    let pg = PageRef::new(p().page_id, 400);
    let trxs: Vec<TrxHandle> = (0..260).map(|i| trx(i + 1)).collect();
    granted(sys.rec_lock(false, X, pg, 2, IDX, &trxs[0]));
    let mut waits = vec![];
    let mut failed_at = None;
    for (k, t) in trxs.iter().enumerate().skip(1) {
        granted(sys.rec_lock(false, X, pg, k + 2, IDX, t));
        match sys.rec_lock(false, X, pg, k + 1, IDX, t) {
            Ok(LockStatus::Waiting(w)) => waits.push(w),
            Err(DbErr::Deadlock) => {
                failed_at = Some(k);
                break;
            }
            Ok(LockStatus::Granted) => panic!("must not be granted"),
            Err(e) => panic!("{e:?}"),
        }
    }
    // The chain T_k -> ... -> T_0 hits depth > 200 at k = 202.
    let failed_at = failed_at.unwrap();
    assert_eq!(failed_at, LOCK_MAX_DEPTH_IN_DEADLOCK_CHECK + 2);
    valid(&sys);
    // Nobody can wait for one that has no lock on a row. So it closes no
    // circle, and waits behind the same chain.
    sys.release(trxs[failed_at].id());
    let t = trx(1000);
    ix(&sys, &t);
    waits.push(waiting(sys.rec_lock(false, X, pg, failed_at + 1, IDX, &t)));
    // But not if somebody waits for a lock on a table, which could be its own.
    let (holds, waiter) = (trx(1001), trx(1002));
    ix(&sys, &holds);
    waits.push(waiting(sys.lock_table(0, &waiter, TABLE, LockMode::X)));
    let r = sys.rec_lock(false, X, pg, failed_at + 1, IDX, &holds);
    assert_eq!(r.err(), Some(DbErr::Deadlock));
    valid(&sys);
}

#[test]
fn weight_counts_undo_and_locks() {
    let sys = sys();
    let a = trx_with(1, 5, IsolationLevel::RepeatableRead);
    let b = trx(2);
    granted(rec(&sys, &a, S, 3));
    for h in 4..9 {
        granted(rec(&sys, &b, X | LOCK_REC_NOT_GAP, h));
        granted(rec(&sys, &b, S | LOCK_GAP, h));
    }
    let st = sys.shared.state.lock();
    // a: 5 + 1 lock; b: 0 + 2 locks.
    assert_eq!(st.trx_weight_cmp(a.id(), b.id()), CmpOrdering::Greater);
}

// -------------------------------------------------------------------
// Async waits.
// -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_is_woken_by_release() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X, 4));
    let w = waiting(rec(&sys, &b, X, 4));
    let task = tokio::spawn(w.wait());
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!task.is_finished());
    sys.release(a.id());
    assert_eq!(task.await.unwrap(), Ok(()));
    let on = sys.rec_locks_on(p().page_id, 4);
    assert_eq!(on.len(), 1);
    assert!(!on[0].is_waiting() && on[0].trx_id == b.id());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lock_wait_timeout_cancels_request() {
    let sys =
        LockSys::with_lock_wait_timeout(Some(Duration::from_millis(100)));
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, S, 4));
    let wb = waiting(rec(&sys, &b, X, 4));
    let wc = waiting(rec(&sys, &c, S, 4));
    let started = std::time::Instant::now();
    assert_eq!(wb.wait().await, Err(DbErr::LockWaitTimeout));
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert!(sys.trx_locks(b.id()).is_empty());
    // C was queued behind B's X only, so it is granted now.
    assert_eq!(wc.wait().await, Ok(()));
    valid(&sys);
}

#[tokio::test]
async fn timeout_configuration() {
    let sys = LockSys::new();
    assert_eq!(
        sys.lock_wait_timeout(),
        Some(Duration::from_secs(DEFAULT_LOCK_WAIT_TIMEOUT_SECS))
    );
    sys.set_lock_wait_timeout_secs(LOCK_WAIT_TIMEOUT_INFINITE_SECS);
    assert_eq!(sys.lock_wait_timeout(), None);
    sys.set_lock_wait_timeout_secs(3);
    assert_eq!(sys.lock_wait_timeout(), Some(Duration::from_secs(3)));
}

/// *Transactions T-L16:* the setting is changed while somebody waits. That
/// wait keeps its deadline, and the next one has the new one.
#[rstest::rstest]
#[case(Some(60), Some(1))]
#[case(Some(1), Some(60))]
#[case(Some(60), None)]
#[case(None, Some(1))]
#[tokio::test(start_paused = true)]
async fn a_new_timeout_is_for_the_next_wait(
    #[case] old: Option<u64>,
    #[case] new: Option<u64>,
) {
    let sys = LockSys::with_lock_wait_timeout(old.map(Duration::from_secs));
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, X, 4));
    let set = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        sys.set_lock_wait_timeout(new.map(Duration::from_secs));
    };
    let waits = async |trx, limit: Option<u64>| {
        let start = tokio::time::Instant::now();
        let w = waiting(rec(&sys, trx, X, 4));
        let day = Duration::from_secs(86_400);
        let r = tokio::time::timeout(day, w.wait()).await;
        let expected = limit.map(|_| Err(DbErr::LockWaitTimeout));
        assert_eq!(r.ok(), expected);
        let limit = limit.map_or(day, Duration::from_secs);
        let late = start.elapsed() - limit;
        assert!(late < Duration::from_millis(10), "{late:?} late");
    };
    tokio::join!(waits(&b, old), set);
    waits(&c, new).await;
    valid(&sys);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_wait_future_removes_request() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, S, 4));
    let wb = waiting(rec(&sys, &b, X, 4));
    let wc = waiting(rec(&sys, &c, S, 4));
    // The caller gives up after 50 ms: the future is dropped mid-wait.
    let r = tokio::time::timeout(Duration::from_millis(50), wb.wait()).await;
    assert!(r.is_err());
    assert!(sys.trx_locks(b.id()).is_empty());
    assert!(!sys.is_waiting(b.id()));
    assert_eq!(wc.wait().await, Ok(()));
    valid(&sys);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cross_locking_one_deadlock_victim() {
    for round in 0..20u64 {
        let sys = sys();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = vec![];
        for (i, (first, second)) in
            [(3usize, 4usize), (4, 3)].into_iter().enumerate()
        {
            let sys = sys.clone();
            let barrier = barrier.clone();
            let t = trx(round * 10 + i as u64 + 1);
            tasks.push(tokio::spawn(async move {
                sys.rec_lock_wait(X, p(), first, IDX, &t).await.unwrap();
                barrier.wait().await;
                let r = sys.rec_lock_wait(X, p(), second, IDX, &t).await;
                sys.release(t.id());
                r
            }));
        }
        let mut results = vec![];
        for t in tasks {
            results.push(t.await.unwrap());
        }
        let deadlocks =
            results.iter().filter(|r| **r == Err(DbErr::Deadlock)).count();
        assert_eq!(deadlocks, 1, "{results:?}");
        assert!(results.contains(&Ok(())));
        assert_eq!(sys.n_locks(), 0);
        assert_eq!(sys.n_trxs(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn exclusive_record_lock_serializes_updates() {
    let sys = sys();
    let counter = Arc::new(AtomicUsize::new(0));
    let ids = Arc::new(AtomicU64::new(1));
    let deadlocks = Arc::new(AtomicUsize::new(0));
    let mut tasks = vec![];
    for _ in 0..8 {
        let (sys, counter, ids, deadlocks) =
            (sys.clone(), counter.clone(), ids.clone(), deadlocks.clone());
        tasks.push(tokio::spawn(async move {
            let mut done = 0;
            while done < 40 {
                let t = trx(ids.fetch_add(1, AtomicOrdering::Relaxed));
                let r: Result<(), DbErr> = async {
                    sys.lock_table_wait(&t, TABLE, LockMode::IX).await?;
                    // Take two records in random order to provoke
                    // deadlocks; the counter is guarded by heap 2.
                    let order =
                        if rand::random::<bool>() { [2, 3] } else { [3, 2] };
                    for h in order {
                        sys.rec_lock_wait(X, p(), h, IDX, &t).await?;
                        tokio::task::yield_now().await;
                    }
                    let v = counter.load(AtomicOrdering::SeqCst);
                    tokio::task::yield_now().await;
                    counter.store(v + 1, AtomicOrdering::SeqCst);
                    Ok(())
                }
                .await;
                sys.release(t.id());
                match r {
                    Ok(()) => done += 1,
                    Err(DbErr::Deadlock) => {
                        deadlocks.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    Err(e) => panic!("{e:?}"),
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(counter.load(AtomicOrdering::SeqCst), 8 * 40);
    assert_eq!(sys.n_locks(), 0);
    valid(&sys);
}

#[test]
fn lock_sys_is_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<LockSys>();
    check::<LockWait>();
    fn check_future<F: std::future::Future + Send>(_: F) {}
    let sys = sys();
    let t = trx(1);
    check_future(sys.rec_lock_wait(X, p(), 2, IDX, &t));
    check_future(sys.lock_table_wait(&t, TABLE, LockMode::IX));
}

// -------------------------------------------------------------------
// Page maintenance.
// -------------------------------------------------------------------

#[test]
fn update_delete_inherits_x_locks_as_gap_and_releases_waiters() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, X, 4));
    granted(rec(&sys, &c, S | LOCK_REC_NOT_GAP, 5));
    let wb = waiting(rec(&sys, &b, X, 4));
    sys.update_delete(p(), 4, 5);
    // 4 has no locks; B's wait was cancelled (retry, not an error).
    assert!(sys.rec_locks_on(p().page_id, 4).is_empty());
    assert!(!sys.is_waiting(b.id()));
    let on5 = sys.rec_locks_on(p().page_id, 5);
    // A's X became a gap lock on 5; B's waiting X also became a
    // granted gap lock (1.0.6 inherits waiting requests as granted).
    let gap: Vec<_> = on5.iter().filter(|l| l.is_gap()).collect();
    assert_eq!(gap.len(), 2);
    assert!(gap.iter().all(|l| l.mode() == LockMode::X && !l.is_waiting()));
    valid(&sys);
    drop(wb);
}

#[test]
fn update_delete_inherits_s_locks_on_the_gap() {
    let sys = sys();
    let (a, not_gap) = (trx(1), trx(2));
    let rc = trx_with(3, 0, IsolationLevel::ReadCommitted);
    let rc_x = trx_with(4, 0, IsolationLevel::ReadCommitted);
    granted(rec(&sys, &a, S, 4));
    granted(rec(&sys, &not_gap, S | LOCK_REC_NOT_GAP, 4));
    granted(rec(&sys, &rc, S, 4));
    granted(rec(&sys, &rc_x, X | LOCK_GAP, 4));
    sys.update_delete(p(), 4, 5);
    let on5 = sys.rec_locks_on(p().page_id, 5);
    assert!(on5.iter().all(|l| l.is_gap() && l.mode() == LockMode::S));
    let who: Vec<_> = on5.iter().map(|l| l.trx_id).collect();
    assert_eq!(who, [a.id(), rc.id()]);
    valid(&sys);
}

/// What waits for an S lock on the record alone gets no lock on the gap,
/// but what waits for one with the gap does, as with X locks.
#[test]
fn update_delete_inherits_a_waiting_s_lock_only_with_its_gap() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, X | LOCK_REC_NOT_GAP, 4));
    let wb = waiting(rec(&sys, &b, S | LOCK_REC_NOT_GAP, 4));
    let wc = waiting(rec(&sys, &c, S, 4));
    sys.update_delete(p(), 4, 5);
    assert!(!sys.is_waiting(b.id()) && !sys.is_waiting(c.id()));
    let on5 = sys.rec_locks_on(p().page_id, 5);
    let who: Vec<_> = on5.iter().map(|l| l.trx_id).collect();
    assert_eq!(who, [a.id(), c.id()]);
    valid(&sys);
    drop((wb, wc));
}

#[test]
fn update_insert_inherits_gap_locks_from_successor() {
    let sys = sys();
    let (a, b, c) = (trx(1), trx(2), trx(3));
    granted(rec(&sys, &a, S, 5));
    granted(rec(&sys, &b, S | LOCK_REC_NOT_GAP, 5));
    granted(rec(&sys, &c, X, SUP));
    sys.update_insert(p(), 6, 5);
    let on6 = sys.rec_locks_on(p().page_id, 6);
    assert_eq!(on6.len(), 1);
    assert_eq!(on6[0].trx_id, a.id());
    assert!(on6[0].is_gap() && on6[0].mode() == LockMode::S);
    // Before the supremum, every lock is a gap lock.
    sys.update_insert(p(), 7, SUP);
    let on7 = sys.rec_locks_on(p().page_id, 7);
    assert_eq!(on7.len(), 1);
    assert_eq!(on7[0].trx_id, c.id());
}

#[test]
fn store_and_restore_on_page_infimum() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X | LOCK_REC_NOT_GAP, 4));
    let wb = waiting(rec(&sys, &b, X | LOCK_REC_NOT_GAP, 4));
    sys.rec_store_on_page_infimum(p(), 4);
    assert!(sys.rec_locks_on(p().page_id, 4).is_empty());
    assert_eq!(sys.rec_locks_on(p().page_id, INF).len(), 2);
    // The record moves to page 9, heap 6.
    sys.rec_restore_from_page_infimum(page(9), 6, p());
    let on = sys.rec_locks_on(page(9).page_id, 6);
    assert_eq!(on.len(), 2);
    assert_eq!(on[0].trx_id, a.id());
    assert!(on[1].is_waiting() && on[1].trx_id == b.id());
    assert_eq!(sys.wait_lock(b.id()).unwrap().id, on[1].id);
    valid(&sys);
    // Releasing A grants B at the new place.
    sys.release(a.id());
    assert!(!sys.is_waiting(b.id()));
    drop(wb);
}

#[test]
fn split_right_moves_supremum_and_inherits_first_record() {
    let sys = sys();
    let (left, right) = (page(3), page(4));
    let (a, b) = (trx(1), trx(2));
    granted(sys.rec_lock(false, X, left, SUP, IDX, &a));
    granted(sys.rec_lock(false, X, right, 2, IDX, &b));
    sys.update_split_right(right, left, 2);
    let r = sys.rec_locks_on(right.page_id, SUP);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].trx_id, a.id());
    let l = sys.rec_locks_on(left.page_id, SUP);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].trx_id, b.id());
    valid(&sys);
}

#[test]
fn split_left_inherits_first_record_of_right() {
    let sys = sys();
    let (left, right) = (page(3), page(4));
    let a = trx(1);
    granted(sys.rec_lock(false, X, right, 5, IDX, &a));
    sys.update_split_left(right, left, 5);
    assert_eq!(sys.rec_locks_on(left.page_id, SUP)[0].trx_id, a.id());
}

#[test]
fn merge_left_and_right_discard_the_merged_page() {
    let sys = sys();
    let (left, right) = (page(3), page(4));
    let (a, b) = (trx(1), trx(2));
    granted(sys.rec_lock(false, X, left, SUP, IDX, &a));
    granted(sys.rec_lock(false, X, right, SUP, IDX, &b));
    sys.update_merge_left(left, Some(7), right);
    assert!(sys.rec_locks(right.page_id).is_empty());
    assert_eq!(sys.rec_locks_on(left.page_id, 7)[0].trx_id, a.id());
    assert_eq!(sys.rec_locks_on(left.page_id, SUP)[0].trx_id, b.id());
    valid(&sys);

    let sys = sys_with_left_sup(left);
    sys.update_merge_right(right, 9, left);
    assert!(sys.rec_locks(left.page_id).is_empty());
    assert_eq!(sys.rec_locks_on(right.page_id, 9).len(), 1);
    valid(&sys);
}

/// An empty right page has only a gap, which becomes a part of the one at the
/// end of the left page. An insert that waits for it must not wait for the
/// locks there without a look for deadlocks.
#[test]
fn merge_of_an_empty_page_finds_a_deadlock() {
    let sys = sys();
    let (left, right) = (page(3), page(4));
    let (a, b, c) = (trx(1), trx(2), trx(3));
    ix(&sys, &a);
    ix(&sys, &b);
    granted(sys.rec_lock(false, X, right, SUP, IDX, &c));
    granted(sys.rec_lock(false, X, left, SUP, IDX, &b));
    granted(sys.rec_lock(false, X | LOCK_REC_NOT_GAP, left, 5, IDX, &a));
    let _b_waits = waiting(sys.rec_lock(false, X, left, 5, IDX, &b));
    let insert = |page| {
        Ok(sys.rec_insert_check_and_lock(0, &a, page, SUP, IDX)?.status)
    };
    let _a_waits = waiting(insert(right));

    sys.update_merge_left(left, None, right);
    assert!(sys.rec_locks(right.page_id).is_empty());
    // Both gaps are still locked.
    let on = sys.rec_locks_on(left.page_id, SUP);
    let ids: Vec<_> = on.iter().map(|l| l.trx_id).collect();
    assert_eq!(ids, [b.id(), c.id()]);
    valid(&sys);

    // `a` asks again, and now it is a deadlock.
    assert!(!sys.is_waiting(a.id()));
    assert_eq!(insert(left).err(), Some(DbErr::Deadlock));
}

fn sys_with_left_sup(left: PageRef) -> LockSys {
    let sys = sys();
    granted(sys.rec_lock(false, X, left, SUP, IDX, &trx(1)));
    sys
}

#[test]
fn root_raise_and_copy_and_discard_move_supremum() {
    let sys = sys();
    let (root, new) = (page(3), page(5));
    let a = trx(1);
    granted(sys.rec_lock(false, X, root, SUP, IDX, &a));
    sys.update_root_raise(new, root);
    assert_eq!(sys.rec_locks_on(new.page_id, SUP).len(), 1);
    // Root keeps the (now empty) lock struct, as in the reference.
    assert!(sys.rec_locks_on(root.page_id, SUP).is_empty());
    sys.update_copy_and_discard(page(6), new);
    assert!(sys.rec_locks(new.page_id).is_empty());
    assert_eq!(sys.rec_locks_on(page(6).page_id, SUP).len(), 1);
    valid(&sys);
}

#[test]
fn update_discard_inherits_everything_to_heir() {
    let sys = sys();
    let (heir, gone) = (page(3), page(4));
    let (a, b) = (trx(1), trx(2));
    granted(sys.rec_lock(false, X, gone, 2, IDX, &a));
    granted(sys.rec_lock(false, X, gone, 3, IDX, &b));
    sys.update_discard(heir, 5, gone, &[INF, 2, 3, SUP]);
    assert!(sys.rec_locks(gone.page_id).is_empty());
    let on = sys.rec_locks_on(heir.page_id, 5);
    assert_eq!(on.len(), 2);
    assert!(on.iter().all(LockInfo::is_gap));
    valid(&sys);
}

#[test]
fn move_reorganize_page_maps_heap_numbers_and_keeps_waits() {
    let sys = sys();
    let (a, b) = (trx(1), trx(2));
    granted(rec(&sys, &a, X, 5));
    granted(rec(&sys, &a, X, 7));
    let wb = waiting(rec(&sys, &b, X, 7));
    // Old heap numbers 5, 7 become 2, 3.
    sys.move_reorganize_page(p(), &[(INF, INF), (5, 2), (7, 3), (SUP, SUP)]);
    let on2 = sys.rec_locks_on(p().page_id, 2);
    assert_eq!(on2.len(), 1);
    let on3 = sys.rec_locks_on(p().page_id, 3);
    assert_eq!(on3.len(), 2);
    assert!(on3[1].is_waiting() && on3[1].trx_id == b.id());
    assert!(sys.rec_locks_on(p().page_id, 5).is_empty());
    assert!(sys.rec_locks_on(p().page_id, 7).is_empty());
    sys.validate_structure().unwrap();
    sys.release(a.id());
    assert!(!sys.is_waiting(b.id()));
    drop(wb);
}

#[test]
fn move_rec_list_end_and_start() {
    let sys = sys();
    let (old, new) = (page(3), page(4));
    let (a, b) = (trx(1), trx(2));
    for h in [2, 3, 4] {
        granted(sys.rec_lock(false, S, old, h, IDX, &a));
    }
    let wb = waiting(sys.rec_lock(false, X, old, 4, IDX, &b));
    sys.move_rec_list_end(new, old, &[(3, 2), (4, 3)]);
    assert_eq!(sys.rec_locks_on(old.page_id, 2).len(), 1);
    assert!(sys.rec_locks_on(old.page_id, 3).is_empty());
    assert!(sys.rec_locks_on(old.page_id, 4).is_empty());
    assert_eq!(sys.rec_locks_on(new.page_id, 2).len(), 1);
    let on3 = sys.rec_locks_on(new.page_id, 3);
    assert_eq!(on3.len(), 2);
    assert!(on3[1].is_waiting());
    sys.validate_structure().unwrap();

    sys.move_rec_list_start(page(5), old, &[(2, 4)]);
    assert!(sys.rec_locks_on(old.page_id, 2).is_empty());
    assert_eq!(sys.rec_locks_on(page(5).page_id, 4).len(), 1);
    sys.validate_structure().unwrap();
    drop(wb);
}

#[test]
fn move_without_locks_is_a_no_op() {
    let sys = sys();
    sys.move_rec_list_end(page(4), page(3), &[(2, 2)]);
    sys.move_reorganize_page(p(), &[(INF, INF), (SUP, SUP)]);
    sys.update_discard(page(4), 2, page(3), &[INF, SUP]);
    assert_eq!(sys.n_locks(), 0);
}

// -------------------------------------------------------------------
// Block adapters (lock0page).
// -------------------------------------------------------------------

mod blocks {
    use super::{IDX, TABLE, granted, sys, trx};
    use crate::{
        innodb::innodb0types::{PageId, UNIV_PAGE_SIZE},
        lock::{
            lock0lock::LockStatus,
            lock0page::{
                block_heap_nos, block_page_ref, block_rec_and_next_heap_no,
            },
            lock0types::LockMode,
        },
        tests::test0utils::{FieldType, create_records},
    };

    /// Ported from the old test_rec_insert_check_and_lock and
    /// ..._with_conflict, which went through the block interface.
    #[test]
    fn insert_check_on_a_real_page() {
        let page = create_records(
            20,
            vec![FieldType::String(Some("test".to_string()))],
        );
        let id = PageId { space_id: 0, page_no: 7 };
        let block: &[u8] = &page.frame;
        assert_eq!(block.len(), UNIV_PAGE_SIZE);
        let recs = page.user_records();
        let heap_nos = block_heap_nos(block).unwrap();
        assert_eq!(heap_nos.len(), recs.len() + 2, "{heap_nos:?}");
        let pref = block_page_ref(id, block).unwrap();

        let sys = sys();
        let (a, b) = (trx(1), trx(2));
        granted(sys.lock_table(0, &a, TABLE, LockMode::IX));
        granted(sys.lock_table(0, &b, TABLE, LockMode::IX));
        for rec in &recs {
            let c = sys
                .rec_insert_check_and_lock_block(0, &a, id, block, *rec, IDX)
                .unwrap();
            assert!(c.status.is_granted());
        }

        // A takes a next-key X on the successor of recs[0]: B may not
        // insert right after recs[0], but may elsewhere.
        let (_, heap_no) = block_rec_and_next_heap_no(block, recs[0]).unwrap();
        granted(sys.rec_lock(
            false,
            LockMode::X.bits(),
            pref,
            heap_no,
            IDX,
            &a,
        ));
        let c = sys
            .rec_insert_check_and_lock_block(0, &b, id, block, recs[0], IDX)
            .unwrap();
        assert!(matches!(c.status, LockStatus::Waiting(_)));
        drop(c);
        sys.validate().unwrap();

        // Reorganizing a page onto itself keeps every lock in place.
        let before = sys.rec_locks(pref.page_id);
        sys.move_reorganize_page_blocks(id, block, block).unwrap();
        let after = sys.rec_locks(pref.page_id);
        let bits = |v: &Vec<crate::lock::lock0lock::LockInfo>| {
            let mut x: Vec<_> = v
                .iter()
                .flat_map(|l| l.heap_nos.iter().map(move |h| (l.trx_id, *h)))
                .collect();
            x.sort();
            x
        };
        assert_eq!(bits(&before), bits(&after));
    }
}

// -------------------------------------------------------------------
// Property test: random lock/unlock sequences keep the invariants.
// -------------------------------------------------------------------

#[test]
fn random_sequences_keep_invariants() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    for seed in 0..64u64 {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let sys = sys();
        let mut next_id = 1u64;
        let mut live: Vec<TrxHandle> = vec![];
        let mut tickets: HashMap<TrxId, LockWait> = HashMap::new();
        let pages = [page(3), page(4)];

        for step in 0..400 {
            if live.len() < 5 {
                live.push(trx_with(
                    next_id,
                    rng.random_range(0..3),
                    IsolationLevel::RepeatableRead,
                ));
                next_id += 1;
            }
            let i = rng.random_range(0..live.len());
            let t = live[i].clone();

            // Consume finished waits.
            if let Some(w) = tickets.remove(&t.id()) {
                if sys.is_waiting(t.id()) {
                    match rng.random_range(0..4) {
                        0 => drop(w), // cancel
                        1 => {
                            sys.release(t.id());
                            live.swap_remove(i);
                            drop(w);
                        }
                        _ => {
                            tickets.insert(t.id(), w);
                        }
                    }
                    valid(&sys);
                    continue;
                }
                let r = rt.block_on(w.wait());
                if r.is_err() {
                    sys.release(t.id());
                    live.swap_remove(i);
                    valid(&sys);
                    continue;
                }
            }

            let r = match rng.random_range(0..10) {
                0..=5 => {
                    let mode = if rng.random_bool(0.5) { S } else { X };
                    let gap = match rng.random_range(0..3) {
                        0 => LOCK_ORDINARY,
                        1 => LOCK_GAP,
                        _ => LOCK_REC_NOT_GAP,
                    };
                    let heap_no = rng.random_range(1..8);
                    let pg = pages[rng.random_range(0..2)];
                    sys.rec_lock(false, mode | gap, pg, heap_no, IDX, &t)
                }
                6 => {
                    let mode = [
                        LockMode::IS,
                        LockMode::IX,
                        LockMode::S,
                        LockMode::X,
                        LockMode::AutoInc,
                    ][rng.random_range(0..5)];
                    sys.lock_table(0, &t, rng.random_range(2..4), mode)
                }
                7 => {
                    granted(sys.lock_table(0, &t, TABLE, LockMode::IX));
                    let c = sys.rec_insert_check_and_lock(
                        0,
                        &t,
                        pages[0],
                        rng.random_range(2..8),
                        IDX,
                    );
                    c.map(|c| c.status)
                }
                8 => {
                    let heap_no = rng.random_range(1..8);
                    let m = if rng.random_bool(0.5) {
                        LockMode::S
                    } else {
                        LockMode::X
                    };
                    sys.rec_unlock(t.id(), pages[0].page_id, heap_no, m);
                    Ok(LockStatus::Granted)
                }
                _ => {
                    sys.release(t.id());
                    live.swap_remove(i);
                    Ok(LockStatus::Granted)
                }
            };
            match r {
                Ok(LockStatus::Granted) => {}
                Ok(LockStatus::Waiting(w)) => {
                    tickets.insert(t.id(), w);
                }
                Err(DbErr::Deadlock) => {
                    // The trx rolls back.
                    assert!(!sys.is_waiting(t.id()));
                    sys.release(t.id());
                    if let Some(pos) =
                        live.iter().position(|x| x.id() == t.id())
                    {
                        live.swap_remove(pos);
                    }
                }
                Err(e) => panic!("seed {seed} step {step}: {e:?}"),
            }
            if let Err(e) = sys.validate() {
                panic!("seed {seed} step {step}: {e}");
            }
            // Every waiting trx has a ticket.
            for t in &live {
                if sys.is_waiting(t.id()) {
                    assert!(tickets.contains_key(&t.id()));
                }
            }
        }
        for t in live {
            tickets.remove(&t.id());
            sys.release(t.id());
        }
        drop(tickets);
        assert_eq!(sys.n_locks(), 0, "seed {seed}");
        assert_eq!(sys.n_trxs(), 0, "seed {seed}");
    }
}

/// A transaction without an id would share its locks with all others.
#[test]
fn a_transaction_without_an_id_gets_no_locks() {
    let sys = LockSys::new();
    let r = sys.rec_lock(false, X, p(), 5, IDX, &trx(0));
    assert!(matches!(r, Err(DbErr::Error)));
    assert_eq!(sys.n_locks(), 0);
}
