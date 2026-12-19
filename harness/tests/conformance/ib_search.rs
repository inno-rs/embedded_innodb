//! Behavioural port of `ib_search.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: `T(c1 VARCHAR, c2 VARCHAR, c3 INT
//! UNSIGNED, PK(c1, c2))`, six rows, five queries on full and partial
//! keys. The C program positions with `ib_cursor_moveto` and the match
//! modes `IB_EXACT_MATCH` / `IB_CLOSEST_MATCH` / `IB_EXACT_PREFIX`; here
//! the same row sets come from `get` (key prefix) and `scan` (GE + walk).

use harness::{
    ColAttr, ColType, Direction, Engine, IndexDef, Row, ScanSpec, SchemaSpec,
    SrchMode, TrxLevel,
};

use crate::common::{s, scan_all, u};

const T: &str = "test/ib_search";

fn rows(v: &[(&str, &str, u64)]) -> Vec<Row> {
    v.iter().map(|(a, b, c)| vec![s(a), s(b), u(*c)]).collect()
}

pub fn run(e: &mut dyn Engine) {
    let spec = SchemaSpec::new(T)
        .col("c1", ColType::Varchar, ColAttr::NONE, 31)
        .col("c2", ColType::Varchar, ColAttr::NONE, 31)
        .col("c3", ColType::Int, ColAttr::UNSIGNED, 4)
        .index(IndexDef::primary(&["c1", "c2"]));
    e.define_table(&spec).expect("create table");
    let all = rows(&[
        ("abc", "def", 1),
        ("abc", "zzz", 1),
        ("ghi", "jkl", 2),
        ("mno", "pqr", 3),
        ("mno", "xxx", 3),
        ("stu", "vwx", 4),
    ]);
    e.begin(TrxLevel::RepeatableRead).unwrap();
    for r in &all {
        e.insert(T, r).expect("insert");
    }
    e.commit().unwrap();

    e.begin(TrxLevel::RepeatableRead).unwrap();
    assert_eq!(scan_all(e, T), all);
    // c1 = 'abc' AND c2 = 'def' (exact match on the full key).
    assert_eq!(
        e.get(T, None, &vec![s("abc"), s("def")]).unwrap(),
        rows(&[("abc", "def", 1)])
    );
    // c1 = 'abc' (closest match on a prefix).
    assert_eq!(
        e.get(T, None, &vec![s("abc")]).unwrap(),
        rows(&[("abc", "def", 1), ("abc", "zzz", 1)])
    );
    // c1 >= 'g'.
    let ge = |key: Vec<harness::Value>| ScanSpec {
        index: None,
        start: Some((key, SrchMode::Ge)),
        direction: Direction::Forward,
        limit: None,
    };
    assert_eq!(e.scan(T, &ge(vec![s("g")])).unwrap(), all[2..].to_vec());
    // c1 = 'mno' AND c2 >= 'x' (exact prefix, then walk while c1 = 'mno').
    let mno = |e: &mut dyn Engine, c2: &str| -> Vec<Row> {
        e.scan(T, &ge(vec![s("mno"), s(c2)]))
            .unwrap()
            .into_iter()
            .take_while(|r| r[0] == s("mno"))
            .collect()
    };
    assert_eq!(mno(e, "x"), rows(&[("mno", "xxx", 3)]));
    // c1 = 'mno' AND c2 >= 'z': nothing.
    assert_eq!(mno(e, "z"), Vec::<Row>::new());
    e.commit().unwrap();
}
