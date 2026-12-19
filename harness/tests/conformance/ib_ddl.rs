//! Behavioural port of `ib_ddl.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: `T(c1 INT, c2 VARCHAR(10), c3 BLOB)` without
//! a primary key, populated with random rows, then secondary indexes built
//! online on the populated table: on c1, on c2, and on a 10-byte prefix of
//! the BLOB c3. Stronger than the original: each new index returns every
//! row, in index order (ties in insertion order, i.e. by the hidden row
//! id).

use harness::{ColAttr, ColType, Engine, IndexDef, Row, SchemaSpec, TrxLevel};
use rand::Rng;

use crate::common::{i, rng, s, scan_all, scan_index, text};

const T: &str = "test/ib_ddl";

pub fn run(e: &mut dyn Engine) {
    let mut rng = rng(7);
    let spec = SchemaSpec::new(T)
        .col("c1", ColType::Int, ColAttr::NONE, 4)
        .col("c2", ColType::Varchar, ColAttr::NONE, 10)
        .col("c3", ColType::Blob, ColAttr::NONE, 0);
    e.define_table(&spec).expect("create table");
    let rows: Vec<Row> = (0..100)
        .map(|_| {
            vec![
                // Non-negative: signed INT keys sort by stored bytes, so
                // negative values would sort after positive ones.
                i(rng.random_range(0..50)),
                s(&text(&mut rng, 10, 6)),
                s(&text(&mut rng, 40, 3)),
            ]
        })
        .collect();
    e.begin(TrxLevel::RepeatableRead).unwrap();
    for r in &rows {
        e.insert(T, r).expect("insert");
    }
    e.commit().unwrap();

    let prefix = |v: &harness::Value| match v {
        harness::Value::Bytes(b) => b[..b.len().min(10)].to_vec(),
        _ => panic!("bytes"),
    };
    for (name, col, len) in [("c1", 0usize, 0u32), ("c2", 1, 0), ("c3", 2, 10)]
    {
        let index = IndexDef {
            name: name.into(),
            cols: vec![(name.into(), len)],
            clustered: false,
            unique: false,
        };
        e.create_index(T, &index).expect("create index");
        let mut want: Vec<(usize, &Row)> = rows.iter().enumerate().collect();
        if len > 0 {
            want.sort_by(|a, b| {
                (prefix(&a.1[col]), a.0).cmp(&(prefix(&b.1[col]), b.0))
            });
        } else {
            want.sort_by(|a, b| (&a.1[col], a.0).cmp(&(&b.1[col], b.0)));
        }
        let want: Vec<Row> =
            want.into_iter().map(|(_, r)| r.clone()).collect();
        e.begin(TrxLevel::RepeatableRead).unwrap();
        assert_eq!(scan_index(e, T, name), want, "index {name}");
        assert_eq!(scan_all(e, T), rows, "clustered (insertion) order");
        e.commit().unwrap();
    }
}
