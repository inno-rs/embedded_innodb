//! Behavioural port of `ib_test5.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md, scaled down and deterministic: repeatedly
//! create `T(c1 VARCHAR(128) PK, c2 BLOB, c3 INT, INDEX c3(c3))`, insert
//! random rows (duplicates tolerated), then update rows found through the
//! secondary index (`ib_cursor_open_index_using_name("c3")` with cluster
//! access) and drop the table. Stronger than the original: the rows read
//! through both indexes are checked against the expected contents.

use std::collections::BTreeMap;

use harness::{
    ColAttr, ColType, DbErr, Engine, IndexDef, Row, SchemaSpec, TrxLevel,
    Value,
};
use rand::Rng;

use crate::common::{i, rng, s, scan_all, scan_index, text};

const T: &str = "test/ib_test5";

pub fn run(e: &mut dyn Engine) {
    run_scaled(e, 6, 60);
}

pub fn run_scaled(e: &mut dyn Engine, loops: usize, rows: usize) {
    let mut rng = rng(5);
    let spec = SchemaSpec::new(T)
        .col("c1", ColType::Varchar, ColAttr::NONE, 128)
        .col("c2", ColType::Blob, ColAttr::NONE, 0)
        .col("c3", ColType::Int, ColAttr::NONE, 4)
        .index(IndexDef::primary(&["c1"]))
        .index(IndexDef::secondary("c3", &["c3"]));
    for _ in 0..loops {
        e.define_table(&spec).expect("create table");
        let mut want = BTreeMap::<String, Row>::new();
        e.begin(TrxLevel::RepeatableRead).unwrap();
        for _ in 0..rows {
            let key = text(&mut rng, 3, 5);
            let row = vec![
                s(&key),
                s(&text(&mut rng, 100, 26)),
                i(rng.random_range(0..10)),
            ];
            match e.insert(T, &row) {
                Ok(()) => assert!(want.insert(key, row).is_none()),
                Err(DbErr::DuplicateKey) => assert!(want.contains_key(&key)),
                Err(other) => panic!("insert: {other:?}"),
            }
        }
        e.commit().unwrap();

        // UPDATE T SET c3 = c3 + 100, c2 = 'updated' WHERE c3 = v, through
        // the secondary index.
        e.begin(TrxLevel::RepeatableRead).unwrap();
        let v = rng.random_range(0..10);
        let hits = e.get(T, Some("c3"), &vec![i(v)]).expect("read via c3");
        let mut expect_hits: Vec<Row> =
            want.values().filter(|r| r[2] == i(v)).cloned().collect();
        expect_hits.sort_by(|a, b| a[0].cmp(&b[0]));
        assert_eq!(hits, expect_hits, "rows with c3 = {v}");
        for r in hits {
            let mut new = r.clone();
            new[1] = s("updated");
            new[2] = i(v + 100);
            e.update(T, &vec![r[0].clone()], &new).expect("update");
            let Value::Bytes(k) = &r[0] else { panic!("c1") };
            want.insert(String::from_utf8(k.clone()).unwrap(), new);
        }
        e.commit().unwrap();

        e.begin(TrxLevel::RepeatableRead).unwrap();
        assert_eq!(scan_all(e, T), want.values().cloned().collect::<Vec<_>>());
        let mut by_c3: Vec<Row> = want.values().cloned().collect();
        by_c3.sort_by(|a, b| (&a[2], &a[0]).cmp(&(&b[2], &b[0])));
        assert_eq!(scan_index(e, T, "c3"), by_c3, "secondary index order");
        e.commit().unwrap();
        e.drop_table(T).expect("drop table");
    }
}
