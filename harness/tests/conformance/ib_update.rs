//! Behavioural port of `ib_update.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: `T(c1 INT, c2 VARCHAR(10), PK(c1))` with
//! rows (0,'a'), (2,'b') .. (8,'e'); `UPDATE t SET c1 = c1 / 2` walking the
//! clustered index in order with an X lock (a clustered-key update, i.e.
//! delete-mark + insert); the rows are then (0,'a') .. (4,'e').

use harness::{ColAttr, ColType, Engine, IndexDef, SchemaSpec, TrxLevel};

use crate::common::{i, s, scan_all};

const T: &str = "test/ib_update";

pub fn run(e: &mut dyn Engine) {
    let spec = SchemaSpec::new(T)
        .col("c1", ColType::Int, ColAttr::NONE, 4)
        .col("c2", ColType::Varchar, ColAttr::NONE, 10)
        .index(IndexDef::primary(&["c1"]));
    e.define_table(&spec).expect("create table");
    let letters = ["a", "b", "c", "d", "e"];
    e.begin(TrxLevel::RepeatableRead).unwrap();
    for (n, l) in letters.iter().enumerate() {
        e.insert(T, &vec![i(2 * n as i64), s(l)]).expect("insert");
    }
    e.commit().unwrap();

    e.begin(TrxLevel::RepeatableRead).unwrap();
    let before = scan_all(e, T);
    let want: Vec<_> = letters
        .iter()
        .enumerate()
        .map(|(n, l)| vec![i(2 * n as i64), s(l)])
        .collect();
    assert_eq!(before, want);
    for r in before {
        let harness::Value::Int(c1) = r[0] else { panic!("INT") };
        e.update(T, &vec![r[0].clone()], &vec![i(c1 / 2), r[1].clone()])
            .expect("update c1 = c1 / 2");
    }
    e.commit().unwrap();

    e.begin(TrxLevel::RepeatableRead).unwrap();
    let want: Vec<_> = letters
        .iter()
        .enumerate()
        .map(|(n, l)| vec![i(n as i64), s(l)])
        .collect();
    assert_eq!(scan_all(e, T), want, "after the key update");
    e.commit().unwrap();
}
