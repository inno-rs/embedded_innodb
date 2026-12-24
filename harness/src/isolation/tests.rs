//! Histories written by hand: one for each anomaly, and those that look
//! suspicious but are allowed.

use proptest::prelude::*;

use super::{order::Moments, *};
use TrxLevel::{ReadCommitted, ReadUncommitted, RepeatableRead, Serializable};

/// The levels at which a transaction has one snapshot.
const SNAPSHOT: [TrxLevel; 3] = [ReadCommitted, RepeatableRead, Serializable];

fn insert(key: i64, value: u64) -> What {
    What::Write { insert: true, key, new: Some(value), result: Ok(()) }
}

fn update(key: i64, value: u64) -> What {
    What::Write { insert: false, key, new: Some(value), result: Ok(()) }
}

fn delete(key: i64) -> What {
    What::Write { insert: false, key, new: None, result: Ok(()) }
}

fn fails(what: What, error: DbErr) -> What {
    let What::Write { insert, key, new, .. } = what else { panic!() };
    What::Write { insert, key, new, result: Err(error) }
}

fn get(key: i64, state: impl Into<State>) -> What {
    let rows = state.into().map(|v| (key, v)).into_iter().collect();
    What::Read { by_index: false, keys: (key, key), rows: Ok(rows) }
}

fn scan(rows: &[(i64, u64)]) -> What {
    let keys = (i64::MIN, i64::MAX);
    What::Read { by_index: true, keys, rows: Ok(rows.to_vec()) }
}

/// The rows 1 and 2 with the values 1 and 2, and transactions of `level`
/// whose statements ran one after the other. Transactions without an end
/// commit after the last one.
fn history(level: TrxLevel, script: &[(usize, What)]) -> History {
    let n = script.iter().map(|(t, _)| t + 1).max().unwrap();
    let mut trxs = vec![Trx { level, ops: Vec::new() }; n];
    let mut clock = 0;
    let mut put = |trx: &mut Trx, what| {
        clock += 2;
        trx.ops.push(Op { start: clock - 1, end: clock, what });
    };
    for (t, what) in script {
        put(&mut trxs[*t], what.clone());
    }
    for trx in &mut trxs {
        if !matches!(
            trx.ops.last().unwrap().what,
            What::Commit | What::Rollback
        ) {
            put(trx, What::Commit);
        }
    }
    History { initial: [(1, 1), (2, 2)].into(), trxs }
}

/// Expects `anomaly` between the transactions `trxs`.
fn found(
    levels: &[TrxLevel],
    script: &[(usize, What)],
    anomaly: Anomaly,
    trxs: &[usize],
) {
    for level in levels {
        let v = check(&history(*level, script)).expect_err("an anomaly");
        println!("{level:?}: {v}");
        assert_eq!(v.anomaly, anomaly, "{level:?}: {v}");
        assert!(v.trxs.iter().eq(trxs), "{level:?}: {v}");
    }
}

fn allowed(levels: &[TrxLevel], script: &[(usize, What)]) -> Stats {
    let mut stats = Stats::default();
    for level in levels {
        stats += check(&history(*level, script))
            .unwrap_or_else(|v| panic!("{level:?}: {v}"));
    }
    stats
}

/// All levels.
const ALL: [TrxLevel; 4] =
    [ReadUncommitted, ReadCommitted, RepeatableRead, Serializable];

#[test]
fn g0_dirty_write() {
    let script = [(0, update(1, 10)), (1, update(1, 20)), (0, What::Commit)];
    found(&ALL, &script, Anomaly::DirtyWrite, &[0, 1]);
    // The lock is kept when a savepoint takes the update back.
    let script = [
        (0, What::Savepoint(0)),
        (0, update(1, 10)),
        (0, What::RollbackTo(0)),
        (1, update(1, 20)),
    ];
    found(&ALL, &script, Anomaly::DirtyWrite, &[0, 1]);
    // That of an insert goes with the record.
    let script = [
        (0, What::Savepoint(0)),
        (0, insert(3, 10)),
        (0, What::RollbackTo(0)),
        (1, insert(3, 20)),
    ];
    allowed(&ALL, &script);
}

#[test]
fn g1a_aborted_read() {
    let script = [(0, update(1, 10)), (1, get(1, 10)), (0, What::Rollback)];
    found(&SNAPSHOT, &script, Anomaly::AbortedRead, &[0, 1]);
    allowed(&[ReadUncommitted], &script);
    // A deadlock rolls back, too.
    let script = [
        (0, update(1, 10)),
        (1, get(1, 10)),
        (0, fails(update(2, 11), DbErr::Deadlock)),
        (0, What::Rollback),
    ];
    found(&SNAPSHOT, &script, Anomaly::AbortedRead, &[0, 1]);
    allowed(&[ReadUncommitted], &script);
}

#[test]
fn g1b_intermediate_read() {
    let script = [(0, update(1, 10)), (1, get(1, 10)), (0, update(1, 11))];
    found(&SNAPSHOT, &script, Anomaly::IntermediateRead, &[0, 1]);
    allowed(&[ReadUncommitted], &script);
}

#[test]
fn g1c_circular_information_flow() {
    let script = [
        (0, update(1, 10)),
        (1, update(2, 20)),
        (0, get(2, 20)),
        (1, get(1, 10)),
    ];
    found(&SNAPSHOT, &script, Anomaly::NoSnapshot, &[0, 1]);
    allowed(&[ReadUncommitted], &script);
}

#[test]
fn a_value_that_nobody_wrote() {
    found(&ALL, &[(0, get(1, 99))], Anomaly::InventedRead, &[0]);
    // Written, but to another row.
    let script = [(0, update(1, 10)), (0, What::Commit), (1, get(2, 10))];
    found(&ALL, &script, Anomaly::InventedRead, &[0, 1]);
    let script = [(0, scan(&[(1, 1), (2, 2), (1, 1)]))];
    found(&SNAPSHOT, &script, Anomaly::InventedRead, &[0]);
    allowed(&[ReadUncommitted], &script);
}

#[test]
fn non_repeatable_read() {
    let script = [
        (1, get(1, 1)),
        (0, update(1, 10)),
        (0, What::Commit),
        (1, get(1, 10)),
    ];
    // Also with read committed, which keeps its snapshot here.
    found(&SNAPSHOT, &script, Anomaly::NonRepeatableRead, &[0, 1]);
    allowed(&[ReadUncommitted], &script);
}

#[test]
fn phantom() {
    let script = [
        (1, scan(&[(1, 1), (2, 2)])),
        (0, insert(3, 30)),
        (0, What::Commit),
        (1, scan(&[(1, 1), (2, 2), (3, 30)])),
    ];
    found(&SNAPSHOT, &script, Anomaly::Phantom, &[0, 1]);
    allowed(&[ReadUncommitted], &script);
}

#[test]
fn read_skew() {
    // One change of T0 is seen, the other isn't.
    let script = [
        (1, get(1, 1)),
        (0, update(1, 10)),
        (0, update(2, 20)),
        (0, What::Commit),
        (1, get(2, 20)),
    ];
    found(&SNAPSHOT, &script, Anomaly::NoSnapshot, &[0, 1]);
    allowed(&[ReadUncommitted], &script);
}

#[test]
fn a_snapshot_that_is_too_old_or_too_new() {
    let script = [(0, update(1, 10)), (0, What::Commit), (1, get(1, 1))];
    found(&SNAPSHOT, &script, Anomaly::NoSnapshot, &[0, 1]);
    // The first statement takes the snapshot, whatever it is.
    let script = [
        (1, fails(insert(2, 20), DbErr::DuplicateKey)),
        (0, update(1, 10)),
        (0, What::Commit),
        (1, get(1, 10)),
    ];
    found(&SNAPSHOT, &script, Anomaly::NoSnapshot, &[0, 1]);
    let script = [
        (1, What::Savepoint(0)),
        (0, update(1, 10)),
        (0, What::Commit),
        (1, get(1, 10)),
    ];
    allowed(&ALL, &script);
}

/// Two readers disagree about which of two commits was first. The four
/// transactions run at the same time, so that only the reads show it.
#[test]
fn long_fork() {
    let script = [
        (0, update(1, 10)),
        (1, update(2, 20)),
        (2, scan(&[(1, 10), (2, 2)])),
        (3, scan(&[(1, 1), (2, 20)])),
    ];
    let mut h = history(RepeatableRead, &script);
    for trx in &mut h.trxs {
        trx.ops[0].start = 0;
        trx.ops[0].end = 100;
        trx.ops[1].start = if trx.ops[0].what.to_string().contains("scan") {
            200
        } else {
            50
        };
        trx.ops[1].end = 300;
    }
    let v = check(&h).unwrap_err();
    assert_eq!(v.anomaly, Anomaly::NoSnapshot, "{v}");
    assert_eq!(v.trxs.len(), 4, "{v}");
    // Without the second reader, there is an order.
    h.trxs.pop();
    check(&h).unwrap();
}

#[test]
fn a_missing_row_belongs_to_one_of_several_versions() {
    // Row 3 was missing before T0 and after T1, but not between them.
    let script = [
        (0, insert(3, 30)),
        (0, update(1, 10)),
        (0, What::Commit),
        (2, get(1, 10)),
        (1, delete(3)),
        (1, What::Commit),
        (2, get(3, None)),
    ];
    found(&SNAPSHOT, &script, Anomaly::NoSnapshot, &[0, 2]);
    // If the times say nothing about it, it stays open.
    let script = [
        (0, insert(3, 30)),
        (0, What::Commit),
        (1, delete(3)),
        (1, What::Commit),
        (2, get(3, None)),
    ];
    let mut h = history(RepeatableRead, &script);
    assert_eq!(check(&h).unwrap().open, 0);
    h.trxs[2].ops[0].start = 0;
    assert_eq!(check(&h).unwrap().open, 1);
}

#[test]
fn a_transaction_sees_its_own_changes() {
    let script = [(0, update(1, 10)), (0, get(1, 1))];
    found(&SNAPSHOT, &script, Anomaly::OwnWriteMissed, &[0]);
    found(&[ReadUncommitted], &script, Anomaly::StaleRead, &[0]);
    let mut script = vec![
        (0, What::Savepoint(0)),
        (0, update(1, 10)),
        (0, What::Savepoint(1)),
        (0, delete(1)),
        (0, get(1, None)),
        (0, What::RollbackTo(1)),
        (0, get(1, 10)),
        (0, What::RollbackTo(0)),
        (0, get(1, 1)),
    ];
    allowed(&ALL, &script);
    script.push((0, get(1, 10)));
    found(&SNAPSHOT, &script, Anomaly::IntermediateRead, &[0]);
    found(&[ReadUncommitted], &script, Anomaly::StaleRead, &[0]);
}

#[test]
fn a_dirty_read_sees_the_newest_row() {
    let script = [(0, update(1, 10)), (1, get(1, 1))];
    found(&[ReadUncommitted], &script, Anomaly::StaleRead, &[0, 1]);
    allowed(&SNAPSHOT, &script);
    let script = [(0, update(1, 10)), (0, What::Rollback), (1, get(1, 10))];
    found(&[ReadUncommitted], &script, Anomaly::StaleRead, &[0, 1]);
}

#[test]
fn a_write_works_on_the_newest_row() {
    let gone = [(0, delete(1)), (0, What::Commit)];
    let script = [&gone[..], &[(1, update(1, 10))]].concat();
    found(&ALL, &script, Anomaly::StaleWrite, &[0, 1]);
    let refused = fails(update(1, 10), DbErr::RecordNotFound);
    allowed(&ALL, &[&gone[..], &[(1, refused.clone())]].concat());
    found(&ALL, &[(0, refused)], Anomaly::StaleWrite, &[0]);
    let refused = fails(insert(1, 10), DbErr::DuplicateKey);
    let script = [&gone[..], &[(1, refused)]].concat();
    found(&ALL, &script, Anomaly::StaleWrite, &[0, 1]);
    found(&ALL, &[(0, insert(1, 10))], Anomaly::StaleWrite, &[0]);
}

#[test]
fn a_failed_write_locks_what_it_found() {
    let script = [
        (0, fails(delete(3), DbErr::RecordNotFound)),
        (1, insert(3, 30)),
        (1, What::Commit),
        (0, What::Commit),
    ];
    let gaps = [ReadUncommitted, RepeatableRead, Serializable];
    found(&gaps, &script, Anomaly::LockIgnored, &[0, 1]);
    allowed(&[ReadCommitted], &script);
    let script = [
        (0, fails(insert(1, 10), DbErr::DuplicateKey)),
        (1, delete(1)),
        (1, What::Commit),
        (0, What::Commit),
    ];
    found(&ALL, &script, Anomaly::LockIgnored, &[0, 1]);
}

#[test]
fn a_failed_read() {
    let rows = Err(DbErr::MissingHistory);
    let read = What::Read { by_index: false, keys: (1, 1), rows };
    found(&ALL, &[(0, read)], Anomaly::WrongError, &[0]);
}

#[test]
fn lost_updates_and_write_skew_are_allowed() {
    let script = [
        (0, get(1, 1)),
        (1, get(1, 1)),
        (0, update(1, 10)),
        (0, What::Commit),
        (1, update(1, 20)),
    ];
    assert_eq!(allowed(&SNAPSHOT, &script).lost_updates, 3);
    let script = [
        (0, get(1, 1)),
        (1, get(2, 2)),
        (0, update(2, 20)),
        (1, update(1, 10)),
    ];
    assert_eq!(allowed(&SNAPSHOT, &script).write_skews, 3);
}

/// Statements that overlap in time prove nothing about their order.
#[test]
fn overlapping_statements_leave_the_order_open() {
    let script = [(0, update(1, 10)), (0, What::Commit), (1, get(1, 1))];
    let mut h = history(RepeatableRead, &script);
    h.trxs[1].ops[0].start = 3;
    h.trxs[0].ops[1].start = 2;
    check(&h).unwrap();
}

#[test]
fn a_report_has_only_the_transactions_involved() {
    let script = [
        (0, get(2, 2)),
        (2, get(1, 1)),
        (1, update(1, 10)),
        (1, What::Commit),
        (3, get(1, 10)),
        (2, get(1, 10)),
    ];
    let v = check(&history(ReadCommitted, &script)).unwrap_err();
    assert_eq!(
        v.to_string(),
        "NonRepeatableRead
  T2 read key 1 and saw v10, but before it saw v1

The transactions, with start and end of each statement:
            3-4  T2     ReadCommitted    get 1: 1=v1
            5-6  T1     ReadCommitted    update 1=v10
            7-8  T1     ReadCommitted    commit
          11-12  T2     ReadCommitted    get 1: 1=v10
          15-16  T2     ReadCommitted    commit
"
    );
}

/// Whether the moments `rest` can follow in some order: nobody is put
/// before a moment that has to be earlier.
fn has_order(
    rest: &[usize],
    time: &[(u64, u64)],
    steps: &[(usize, usize)],
) -> bool {
    rest.is_empty()
        || rest.iter().any(|m| {
            let others: Vec<usize> =
                rest.iter().copied().filter(|o| o != m).collect();
            let first = others.iter().all(|o| {
                time[*o].1 > time[*m].0 && !steps.contains(&(*o, *m))
            });
            first && has_order(&others, time, steps)
        })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 2000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// `solve` finds an order exactly if trying all of them does.
    #[test]
    fn solve_agrees_with_trying_all_orders(
        ticks in Just((1..=12).collect::<Vec<u64>>()).prop_shuffle(),
        steps in prop::collection::vec((0..6usize, 0..6usize), 0..8),
    ) {
        let time: Vec<(u64, u64)> = ticks
            .chunks(2)
            .map(|t| (t[0].min(t[1]), t[0].max(t[1])))
            .collect();
        let steps: Vec<_> =
            steps.into_iter().filter(|(a, b)| a != b).collect();
        let mut moments = Moments::new(time.clone());
        for (from, to) in &steps {
            moments.add(*from, *to, 0);
        }
        let all: Vec<usize> = (0..6).collect();
        let solved = moments.solve();
        prop_assert_eq!(solved.is_ok(), has_order(&all, &time, &steps));
        if let Err(circle) = solved {
            for (i, s) in circle.iter().enumerate() {
                prop_assert_eq!(s.to, circle[(i + 1) % circle.len()].from);
                let holds = match s.key {
                    Some(_) => steps.contains(&(s.from, s.to)),
                    None => time[s.from].1 < time[s.to].0,
                };
                prop_assert!(holds, "{:?}", s);
            }
        }
    }
}
