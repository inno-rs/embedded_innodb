//! Behavioural port of `ib_perf1.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md, scaled down: each worker owns tables
//! `Tn1`, `Tn2 (c1 INT PK, c2 INT)`; it inserts N rows into Tn1 in
//! batches (one transaction per batch), copies Tn1 into Tn2 in batches,
//! and counts the nested-loop join of Tn1 and Tn2 on c1, which must be N.
//! The original only times the phases; timing is not compared.

use harness::{
    ColAttr, ColType, Engine, IndexDef, SchemaSpec, SharedEngine, TrxLevel,
};

use crate::common::{i, scan_all, workers};

const ROWS: i64 = 1000;
const BATCH: i64 = 100;

/// One worker's work, on one connection.
pub fn run(e: &mut dyn Engine) {
    work(e, 0);
}

/// `threads` workers at once, each on its own tables.
pub fn run_shared(shared: &dyn SharedEngine) {
    workers(shared, 3, |w, e, barrier| {
        barrier.wait();
        work(e, w);
    });
}

fn work(e: &mut dyn Engine, w: usize) {
    let (t1, t2) = (format!("test/T{w}1"), format!("test/T{w}2"));
    for t in [&t1, &t2] {
        let spec = SchemaSpec::new(t)
            .col("c1", ColType::Int, ColAttr::NONE, 4)
            .col("c2", ColType::Int, ColAttr::NONE, 4)
            .index(IndexDef::primary(&["c1"]));
        e.define_table(&spec).expect("create table");
    }
    // Insert.
    for b in (0..ROWS).step_by(BATCH as usize) {
        e.begin(TrxLevel::RepeatableRead).unwrap();
        for k in b..b + BATCH {
            e.insert(&t1, &vec![i(k), i(k * 2)]).expect("insert");
        }
        e.commit().unwrap();
    }
    // Copy.
    e.begin(TrxLevel::RepeatableRead).unwrap();
    let rows = scan_all(e, &t1);
    e.commit().unwrap();
    for batch in rows.chunks(BATCH as usize) {
        e.begin(TrxLevel::RepeatableRead).unwrap();
        for r in batch {
            e.insert(&t2, r).expect("copy");
        }
        e.commit().unwrap();
    }
    // Join count.
    e.begin(TrxLevel::RepeatableRead).unwrap();
    let mut count = 0;
    for r in scan_all(e, &t1) {
        count += e.get(&t2, None, &vec![r[0].clone()]).expect("probe").len();
    }
    e.commit().unwrap();
    assert_eq!(count as i64, ROWS, "join count");
}
