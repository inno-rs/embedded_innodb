//! Shuttle test of what a cursor asks its transaction before it uses rows that
//! it has read ahead, while another task runs statements of the same
//! transaction. How to run it and replay a failure:
//! book/reference/contributing/testing.md.

use shuttle::future::block_on;
use shuttle_tokio::task::{spawn, yield_now};

use super::*;
use crate::{
    tests::test0shuttle::{assert_bug_is_found, check_n},
    trx::trx0changes::{Flag, RAISED_FIRST},
};

/// The scan doesn't look whether a statement has begun already.
const TURN_OVERLOOKED: &str = "turn_overlooked";
const OVERLOOKED: &str = "the cursor has overlooked a change";
const OLD_ROW: &str = "the scan has kept an old row";

const TABLE: u64 = 7;
const OTHER_TABLE: u64 = 8;

/// `row` is the number of the last statement that has changed it. A copy of it
/// is right if it has all the statements that had returned when the scan went
/// on to it.
#[test]
fn rows_read_ahead_meet_own_changes() {
    check_n(10_000, || {
        block_on(async {
            let trx = Arc::new(Trx::new(TrxId(1)));
            let row = Arc::new(AtomicU64::new(0));
            let returned = Arc::new(AtomicU64::new(0));
            let (t, r, ret) = (trx.clone(), row.clone(), returned.clone());
            let changes = spawn(async move {
                for n in 1..=4 {
                    let turn = t.turn.lock().await;
                    let is_same = thread_rng().gen_bool(0.5);
                    // The undo record comes first.
                    t.written(
                        &mut t.lock_inner(),
                        n,
                        if is_same { TABLE } else { OTHER_TABLE },
                    );
                    if is_same {
                        r.store(n, Ordering::Release);
                    }
                    drop(turn);
                    if is_same {
                        ret.store(n, Ordering::Release);
                    }
                }
            });
            for _ in 0..3 {
                // As in `Cursor::search` and `Way::begin`.
                let then = trx.now();
                if trx.runs_statement() && !bug_is_planted(TURN_OVERLOOKED) {
                    yield_now().await;
                    continue;
                }
                let copy = row.load(Ordering::Acquire);
                for _ in 0..3 {
                    let known = returned.load(Ordering::Acquire);
                    if trx.has_changed_since(TABLE, then) {
                        break;
                    }
                    assert!(copy >= known, "{OLD_ROW}: {copy}, not {known}");
                    yield_now().await;
                }
            }
            changes.await.unwrap();
        });
    });
}

/// A cursor remembers what it has seen before its checks, as in
/// `Cursor::try_move`. Once a change has returned, it doesn't go on.
#[test]
fn remembered_checks_meet_changes() {
    check_n(10_000, || {
        block_on(async {
            let trx = Arc::new(Trx::new(TrxId(1)));
            let engine = Arc::new((Changes::default(), Flag::default()));
            let returned = Arc::new(AtomicBool::new(false));
            let (t, e, ret) = (trx.clone(), engine.clone(), returned.clone());
            let then = trx.n_undone();
            let what = thread_rng().gen_range(0..5);
            let change = spawn(async move {
                match what {
                    0 => _ = e.1.set(&e.0),
                    1 => _ = e.1.set(t.changes()),
                    2 => {
                        let failure = Some((DbErr::Error, 0));
                        t.set_failure(&mut t.lock_inner(), failure);
                    }
                    3 => t.count_undone(),
                    _ => t.written(&mut t.lock_inner(), 1, TABLE),
                }
                ret.store(true, Ordering::Release);
            });
            let moment = trx.now();
            let mut checked = None;
            for _ in 0..4 {
                let known = returned.load(Ordering::Acquire);
                let seen = Seen {
                    trx: trx.changes().now(),
                    own_changes: trx.n_changes.load(Ordering::Acquire),
                    engine: engine.0.now(),
                };
                if checked != Some(seen) {
                    if engine.1.get()
                        || trx.has_failed()
                        || trx.has_undone_since(then)
                        || trx.has_changed_since(TABLE, moment)
                    {
                        break;
                    }
                    checked = Some(seen);
                }
                assert!(!known, "{OVERLOOKED}: {what}");
                yield_now().await;
            }
            change.await.unwrap();
        });
    });
}

#[test]
fn planted_raised_first_is_found() {
    let test = concat!(module_path!(), "::remembered_checks_meet_changes");
    assert_bug_is_found(test, RAISED_FIRST, OVERLOOKED);
}

#[test]
fn planted_turn_overlooked_is_found() {
    let test = concat!(module_path!(), "::rows_read_ahead_meet_own_changes");
    assert_bug_is_found(test, TURN_OVERLOOKED, OLD_ROW);
}
