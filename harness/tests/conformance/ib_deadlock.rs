//! Behavioural port of `ib_deadlock.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: tables T1, T2 `(c1 INT PK, c2 INT)`; two
//! workers synchronised on a barrier insert the same keys, one into T1
//! then T2, the other into T2 then T1, so each ends up waiting for the
//! other. InnoDB must break the cycle: at least one worker gets
//! `DB_DEADLOCK` (or `DB_LOCK_WAIT_TIMEOUT`) and is rolled back by the
//! engine; every other worker commits. Stronger than the original: the
//! tables then hold exactly the committed workers' rows.

use std::sync::Mutex;

use harness::{
    ColAttr, ColType, DbErr, Engine, IndexDef, SchemaSpec, SharedEngine,
    TrxLevel,
};

use crate::common::{i, scan_all, workers};

const T1: &str = "test/ib_deadlock_t1";
const T2: &str = "test/ib_deadlock_t2";
const ROWS: i64 = 20;

pub fn run(shared: &dyn SharedEngine) {
    {
        let mut c = shared.connect();
        for t in [T1, T2] {
            let spec = SchemaSpec::new(t)
                .col("c1", ColType::Int, ColAttr::NONE, 4)
                .col("c2", ColType::Int, ColAttr::NONE, 4)
                .index(IndexDef::primary(&["c1"]));
            c.define_table(&spec).expect("create table");
        }
    }
    let outcomes = Mutex::new(Vec::new());
    workers(shared, 2, |w, e, barrier| {
        let (first, second) = if w % 2 == 0 { (T1, T2) } else { (T2, T1) };
        let insert = |e: &mut dyn Engine, t: &str| -> Result<(), DbErr> {
            (0..ROWS).try_for_each(|k| e.insert(t, &vec![i(k), i(w as i64)]))
        };
        e.begin(TrxLevel::RepeatableRead).unwrap();
        insert(e, first).expect("first table: no conflict yet");
        barrier.wait();
        let r = insert(e, second);
        match r {
            Ok(()) => e.commit().expect("commit"),
            Err(DbErr::Deadlock | DbErr::LockWaitTimeout) => {
                e.rollback().expect("release the rolled-back trx")
            }
            Err(other) => panic!("worker {w}: {other:?}"),
        }
        outcomes.lock().unwrap().push((w, r));
    });
    let outcomes = outcomes.into_inner().unwrap();
    eprintln!("{}: outcomes {outcomes:?}", shared.name());
    let winners: Vec<usize> =
        outcomes.iter().filter(|(_, r)| r.is_ok()).map(|(w, _)| *w).collect();
    assert!(winners.len() < 2, "the cycle was not broken: {outcomes:?}");
    assert_eq!(winners.len(), 1, "nobody committed: {outcomes:?}");
    let mut c = shared.connect();
    c.begin(TrxLevel::RepeatableRead).unwrap();
    let want: Vec<_> =
        (0..ROWS).map(|k| vec![i(k), i(winners[0] as i64)]).collect();
    assert_eq!(scan_all(c.as_mut(), T1), want);
    assert_eq!(scan_all(c.as_mut(), T2), want);
    c.commit().unwrap();
}
