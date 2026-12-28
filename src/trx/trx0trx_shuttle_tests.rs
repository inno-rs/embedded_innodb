//! Shuttle test of what a cursor asks its transaction before it uses rows that
//! it has read ahead, while another task runs statements of the same
//! transaction. How to run it and replay a failure:
//! book/reference/contributing/testing.md.

use shuttle::future::block_on;
use shuttle_tokio::task::{spawn, yield_now};

use super::*;
use crate::tests::test0shuttle::{assert_bug_is_found, check_n};

/// The scan doesn't look whether a statement has begun already.
const TURN_OVERLOOKED: &str = "turn_overlooked";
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
                    t.written(n, if is_same { TABLE } else { OTHER_TABLE });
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
                // As in `Cursor::search` and `search_mtr`.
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

#[test]
fn planted_turn_overlooked_is_found() {
    let test = concat!(module_path!(), "::rows_read_ahead_meet_own_changes");
    assert_bug_is_found(test, TURN_OVERLOOKED, OLD_ROW);
}
