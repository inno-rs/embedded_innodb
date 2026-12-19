//! Behavioural port of `ib_mt_drv.c` + `ib_mt_base.c` / `ib_mt_t1.c` /
//! `ib_mt_t2.c` (EI 1.0.6), re-implemented from docs/compat/CONFORMANCE.md,
//! scaled down and deterministic per worker: DML workers run random
//! SELECT / INSERT / UPDATE / DELETE statements (some transactions rolled
//! back) on `t1(first VARCHAR(128), last VARCHAR(128), score INT,
//! ins_run INT, upd_run INT, PK(first, last))` and `t2(c1 INT PK, score
//! INT, ins_run INT, upd_run INT)`, while a DDL worker truncates t2 and
//! drops and re-creates t1. The original has no correctness oracle beyond
//! "no crash, no hang, every error is one it counts"; this port checks
//! that every statement ends with a tolerated code and that both tables
//! are readable at the end, with `upd_run >= ins_run` in every row.

use std::sync::atomic::{AtomicUsize, Ordering};

use harness::{
    ColAttr, ColType, DbErr, IndexDef, OpResult, SchemaSpec, SharedEngine,
    TrxLevel, Value,
};
use rand::Rng;

use crate::common::{i, rng, s, text, tolerated_mt, workers};

const T1: &str = "test/mt_t1";
const T2: &str = "test/mt_t2";

fn t1() -> SchemaSpec {
    SchemaSpec::new(T1)
        .col("first", ColType::Varchar, ColAttr::NONE, 128)
        .col("last", ColType::Varchar, ColAttr::NONE, 128)
        .col("score", ColType::Int, ColAttr::NONE, 4)
        .col("ins_run", ColType::Int, ColAttr::NONE, 4)
        .col("upd_run", ColType::Int, ColAttr::NONE, 4)
        .index(IndexDef::primary(&["first", "last"]))
}

fn t2() -> SchemaSpec {
    SchemaSpec::new(T2)
        .col("c1", ColType::Int, ColAttr::NONE, 4)
        .col("score", ColType::Int, ColAttr::NONE, 4)
        .col("ins_run", ColType::Int, ColAttr::NONE, 4)
        .col("upd_run", ColType::Int, ColAttr::NONE, 4)
        .index(IndexDef::primary(&["c1"]))
}

fn check<T>(what: &str, r: OpResult<T>) -> OpResult<T> {
    assert!(tolerated_mt(&r), "{what}: {:?}", r.as_ref().err());
    r
}

pub fn run(shared: &dyn SharedEngine) {
    run_scaled(shared, 4, 150);
}

pub fn run_scaled(shared: &dyn SharedEngine, dml: usize, ops: usize) {
    {
        let mut c = shared.connect();
        c.define_table(&t1()).expect("create t1");
        c.define_table(&t2()).expect("create t2");
    }
    let ok = AtomicUsize::new(0);
    workers(shared, dml + 1, |w, e, _| {
        let mut rng = rng(100 + w as u64);
        if w == dml {
            // DDL worker.
            for n in 0..ops / 15 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                match n % 3 {
                    0 => drop(check("truncate t2", e.truncate_table(T2))),
                    1 => drop(check("drop t1", e.drop_table(T1))),
                    _ => drop(check("create t1", e.define_table(&t1()))),
                }
            }
            let _ = e.define_table(&t1());
            return;
        }
        let run = w as i64 + 1;
        for _ in 0..ops / 5 {
            e.begin(TrxLevel::RepeatableRead).unwrap();
            let mut failed = false;
            for _ in 0..5 {
                let r: OpResult<()> = match rng.random_range(0..8) {
                    0 => e.scan(T1, &harness::ScanSpec::full(None)).map(drop),
                    1 => e.scan(T2, &harness::ScanSpec::full(None)).map(drop),
                    2 | 3 => e.insert(
                        T1,
                        &vec![
                            s(&text(&mut rng, 2, 4)),
                            s(&text(&mut rng, 2, 4)),
                            i(0),
                            i(run),
                            i(run),
                        ],
                    ),
                    4 => e.insert(
                        T2,
                        &vec![
                            i(rng.random_range(0..50)),
                            i(0),
                            i(run),
                            i(run),
                        ],
                    ),
                    5 => {
                        let k = i(rng.random_range(0..50));
                        match e.get(T2, None, &vec![k.clone()]) {
                            Ok(rows) if !rows.is_empty() => {
                                let mut r = rows[0].clone();
                                let Value::Int(sc) = r[1] else {
                                    panic!("score")
                                };
                                r[1] = i(sc + 1);
                                r[3] = i(run.max(match r[3] {
                                    Value::Int(x) => x,
                                    _ => 0,
                                }));
                                e.update(T2, &vec![k], &r)
                            }
                            Ok(_) => Ok(()),
                            Err(err) => Err(err),
                        }
                    }
                    6 => e.delete(T2, &vec![i(rng.random_range(0..50))]),
                    _ => e.delete(
                        T1,
                        &vec![
                            s(&text(&mut rng, 2, 4)),
                            s(&text(&mut rng, 2, 4)),
                        ],
                    ),
                };
                if r.is_ok() {
                    ok.fetch_add(1, Ordering::Relaxed);
                }
                if check("dml", r).is_err_and(|e| {
                    matches!(e, DbErr::Deadlock | DbErr::LockWaitTimeout)
                }) {
                    failed = true;
                    break;
                }
            }
            if failed || rng.random_range(0..10) == 0 {
                e.rollback().expect("rollback");
            } else {
                check("commit", e.commit()).expect("commit");
            }
        }
    });
    let ok = ok.into_inner();
    eprintln!("{}: {ok} statements succeeded", shared.name());
    assert!(ok > 0, "no statement succeeded");
    let mut c = shared.connect();
    c.begin(TrxLevel::RepeatableRead).unwrap();
    for (t, ins, upd) in [(T1, 3, 4), (T2, 2, 3)] {
        let rows =
            c.scan(t, &harness::ScanSpec::full(None)).expect("final scan");
        for r in rows {
            assert!(r[upd] >= r[ins], "{t}: upd_run < ins_run in {r:?}");
        }
    }
    c.commit().unwrap();
}
