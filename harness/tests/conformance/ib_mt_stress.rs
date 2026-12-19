//! Behavioural port of `ib_mt_stress.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md, scaled down and deterministic per worker:
//! `blobt3(A INT, D INT, B BLOB, C TEXT, PK(B(10), A, D), INDEX(D),
//! INDEX(A), INDEX(C(255), B(255)), INDEX(B(5), C(10), A))`, seeded with
//! rows, then concurrent workers insert, update B (found through the
//! secondary index on A, with cluster access) and delete, in small
//! transactions, some rolled back. Stronger than the original ("no
//! crash"): afterwards every secondary index holds exactly the rows of the
//! clustered index.

use std::sync::atomic::{AtomicUsize, Ordering};

use harness::{
    ColAttr, ColType, DbErr, IndexDef, OpResult, Row, SchemaSpec,
    SharedEngine, TrxLevel, Value,
};
use rand::Rng;
use rand_chacha::ChaCha8Rng;

use crate::common::{
    i, rng, s, scan_all, scan_index, text, tolerated_mt, workers,
};

const T: &str = "test/blobt3";
const INDEXES: [&str; 4] = ["idx_d", "idx_a", "idx_cb", "idx_bca"];

fn spec() -> SchemaSpec {
    let idx = |name: &str, cols: &[(&str, u32)]| IndexDef {
        name: name.into(),
        cols: cols.iter().map(|(c, p)| ((*c).into(), *p)).collect(),
        clustered: false,
        unique: false,
    };
    SchemaSpec::new(T)
        .col("A", ColType::Int, ColAttr::NONE, 4)
        .col("D", ColType::Int, ColAttr::NONE, 4)
        .col("B", ColType::Blob, ColAttr::NONE, 0)
        .col("C", ColType::Varchar, ColAttr::NONE, 1024)
        .index(IndexDef {
            name: "PRIMARY".into(),
            cols: vec![("B".into(), 10), ("A".into(), 0), ("D".into(), 0)],
            clustered: true,
            unique: true,
        })
        .index(idx("idx_d", &[("D", 0)]))
        .index(idx("idx_a", &[("A", 0)]))
        .index(idx("idx_cb", &[("C", 255), ("B", 255)]))
        .index(idx("idx_bca", &[("B", 5), ("C", 10), ("A", 0)]))
}

fn row(rng: &mut ChaCha8Rng) -> Row {
    vec![
        i(rng.random_range(0..40)),
        i(rng.random_range(0..40)),
        s(&text(rng, 30, 3)),
        s(&text(rng, 300, 3)),
    ]
}

/// The clustered key of a row: B cut to its 10-byte prefix (a search
/// value is not cut to the prefix, see the Engine contract), A, D.
fn pk(r: &Row) -> Row {
    let Value::Bytes(b) = &r[2] else { panic!("B") };
    vec![
        Value::Bytes(b[..b.len().min(10)].to_vec()),
        r[0].clone(),
        r[1].clone(),
    ]
}

fn check<T>(what: &str, r: OpResult<T>) -> OpResult<T> {
    assert!(tolerated_mt(&r), "{what}: {:?}", r.as_ref().err());
    r
}

pub fn run(shared: &dyn SharedEngine) {
    run_scaled(shared, 6, 120);
}

pub fn run_scaled(shared: &dyn SharedEngine, n: usize, ops: usize) {
    {
        let mut c = shared.connect();
        c.define_table(&spec()).expect("create blobt3");
        let mut rng = rng(300);
        c.begin(TrxLevel::RepeatableRead).unwrap();
        for _ in 0..200 {
            check("seed insert", c.insert(T, &row(&mut rng))).ok();
        }
        c.commit().unwrap();
    }
    let ok = AtomicUsize::new(0);
    workers(shared, n, |w, e, _| {
        let mut rng = rng(400 + w as u64);
        for _ in 0..ops / 10 {
            e.begin(TrxLevel::RepeatableRead).unwrap();
            let mut failed = false;
            for _ in 0..10 {
                let r: OpResult<()> = match rng.random_range(0..3) {
                    0 => e.insert(T, &row(&mut rng)),
                    1 => match e.get(
                        T,
                        Some("idx_a"),
                        &vec![i(rng.random_range(0..40))],
                    ) {
                        Ok(rows) => rows.first().map_or(Ok(()), |old| {
                            let mut new = old.clone();
                            new[2] = s(&text(&mut rng, 30, 3));
                            e.update(T, &pk(old), &new)
                        }),
                        Err(err) => Err(err),
                    },
                    _ => match e.get(
                        T,
                        Some("idx_d"),
                        &vec![i(rng.random_range(0..40))],
                    ) {
                        Ok(rows) => rows
                            .first()
                            .map_or(Ok(()), |old| e.delete(T, &pk(old))),
                        Err(err) => Err(err),
                    },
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
    // CHECK TABLE: every secondary index has exactly the clustered rows.
    let ok = ok.into_inner();
    eprintln!("{}: {ok} statements succeeded", shared.name());
    assert!(ok > 0, "no statement succeeded");
    let mut c = shared.connect();
    c.begin(TrxLevel::RepeatableRead).unwrap();
    let mut rows = scan_all(c.as_mut(), T);
    rows.sort();
    for idx in INDEXES {
        let mut via = scan_index(c.as_mut(), T, idx);
        via.sort();
        assert_eq!(via, rows, "secondary index {idx} out of sync");
    }
    c.commit().unwrap();
}
