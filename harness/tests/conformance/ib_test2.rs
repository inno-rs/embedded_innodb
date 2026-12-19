//! Behavioural port of `ib_test2.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md, scaled down and deterministic: repeatedly
//! create `T(vchar VARCHAR(128) PK, blob BLOB, count INT UNSIGNED)`, run
//! transactions of random inserts and random clustered-key updates (some
//! rolled back), and drop the table. Inserts and updates may hit
//! `DB_DUPLICATE_KEY` (the keys are drawn from a small space on purpose);
//! everything else must succeed. Stronger than the original: the table
//! contents are checked against the committed changes after every
//! transaction.

use std::collections::BTreeMap;

use harness::{
    ColAttr, ColType, DbErr, Engine, IndexDef, Row, SchemaSpec, TrxLevel,
    Value,
};
use rand::Rng;

use crate::common::{rng, s, scan_all, text, u};

const T: &str = "test/ib_test2";

pub fn run(e: &mut dyn Engine) {
    run_scaled(e, 4, 4, 40);
}

pub fn run_scaled(e: &mut dyn Engine, loops: usize, trxs: usize, ops: usize) {
    let mut rng = rng(2);
    let spec = SchemaSpec::new(T)
        .col("vchar", ColType::Varchar, ColAttr::NONE, 128)
        .col("blob", ColType::Blob, ColAttr::NONE, 0)
        .col("count", ColType::Int, ColAttr::UNSIGNED, 4)
        .index(IndexDef::primary(&["vchar"]));
    for _ in 0..loops {
        e.define_table(&spec).expect("create table");
        let mut committed = BTreeMap::<String, Row>::new();
        for _ in 0..trxs {
            let mut cur = committed.clone();
            e.begin(TrxLevel::RepeatableRead).unwrap();
            for _ in 0..ops {
                let key = text(&mut rng, 3, 4);
                let blob = text(&mut rng, 200, 26);
                let row =
                    vec![s(&key), s(&blob), u(rng.random_range(0..1000))];
                match e.insert(T, &row) {
                    Ok(()) => assert!(cur.insert(key, row).is_none()),
                    Err(DbErr::DuplicateKey) => {
                        assert!(cur.contains_key(&key))
                    }
                    Err(other) => panic!("insert: {other:?}"),
                }
            }
            // Random clustered-key updates: vchar -> new key, count + 1.
            for _ in 0..ops / 4 {
                let Some(old) = cur
                    .keys()
                    .nth(rng.random_range(0..cur.len().max(1)))
                    .cloned()
                else {
                    break;
                };
                let new_key = text(&mut rng, 3, 4);
                let mut row = cur[&old].clone();
                let Value::UInt(c) = row[2] else { panic!("count") };
                row[0] = s(&new_key);
                row[2] = u(c + 1);
                match e.update(T, &vec![s(&old)], &row) {
                    Ok(()) => {
                        cur.remove(&old);
                        assert!(cur.insert(new_key, row).is_none());
                    }
                    Err(DbErr::DuplicateKey) => {
                        assert!(new_key != old && cur.contains_key(&new_key))
                    }
                    Err(other) => panic!("update: {other:?}"),
                }
            }
            assert_eq!(
                scan_all(e, T),
                cur.values().cloned().collect::<Vec<_>>()
            );
            if rng.random_range(0..10) == 0 {
                e.rollback().unwrap();
            } else {
                e.commit().unwrap();
                committed = cur;
            }
            e.begin(TrxLevel::RepeatableRead).unwrap();
            assert_eq!(
                scan_all(e, T),
                committed.values().cloned().collect::<Vec<_>>(),
                "after commit / rollback"
            );
            e.commit().unwrap();
        }
        e.drop_table(T).expect("drop table");
    }
}
