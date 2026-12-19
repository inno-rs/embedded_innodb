//! Behavioural port of `ib_test3.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: for each integer width (8, 16, 32, 64
//! bits) a table `T(c1 INT signed, c2 INT UNSIGNED)` without a primary key
//! (implicit row-id clustered index); 100 rows `(-(n+1), n+1)`; a scan
//! returns them in insertion order with the values unchanged (sign and
//! width handling); then the table is dropped.

use harness::{ColAttr, ColType, Engine, SchemaSpec, TrxLevel};

use crate::common::{i, scan_all, u};

pub fn run(e: &mut dyn Engine) {
    for bytes in [1u32, 2, 4, 8] {
        let t = format!("test/t{}", bytes * 8);
        let spec = SchemaSpec::new(&t)
            .col("c1", ColType::Int, ColAttr::NONE, bytes)
            .col("c2", ColType::Int, ColAttr::UNSIGNED, bytes);
        e.define_table(&spec).expect("create table");
        let want: Vec<_> =
            (1..=100).map(|n| vec![i(-n), u(n as u64)]).collect();
        e.begin(TrxLevel::RepeatableRead).unwrap();
        for r in &want {
            e.insert(&t, r).expect("insert");
        }
        e.commit().unwrap();
        e.begin(TrxLevel::RepeatableRead).unwrap();
        assert_eq!(scan_all(e, &t), want, "{t}");
        e.commit().unwrap();
        e.drop_table(&t).expect("drop table");
    }
}
