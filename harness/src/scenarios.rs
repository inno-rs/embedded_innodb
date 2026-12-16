//! Hand-written scenarios ported (behaviourally, re-implemented from
//! `docs/compat/CONFORMANCE.md`) from the Embedded InnoDB 1.0.6 test
//! programs, expressed against the [`Engine`] trait so that they run on
//! every implementation. Each function panics with a description on the
//! first mismatch.

use innodb::api::{ColAttr, ColType, TblFmt};

use crate::engine::{
    DbErr, Direction, Engine, Row, ScanSpec, SrchMode, TableSchema, TrxLevel,
    Value,
};

fn s(v: &str) -> Value {
    Value::from(v)
}

fn u(v: u64) -> Value {
    Value::UInt(v)
}

fn scan_all(e: &mut dyn Engine, table: &str) -> Vec<Row> {
    e.scan(table, &ScanSpec::full(None)).expect("full scan")
}

fn rows(spec: &[(&str, &str, u64)]) -> Vec<Row> {
    spec.iter().map(|(a, b, c)| vec![s(a), s(b), u(*c)]).collect()
}

/// `ib_test1`: `T(c1 VARCHAR, c2 VARCHAR, c3 INT UNSIGNED, PK(c1, c2))`;
/// insert rows; full scan in key order; `UPDATE c3 = c3 + 100 WHERE
/// c1 = 'a'` by positioning with a partial key (`GE 'a'`) and walking
/// forward; delete the first row at or after `'b'`; rescan.
pub fn ib_test1(e: &mut dyn Engine) {
    const T: &str = "test/ib_test1";
    let mut sch = TableSchema::new(T, TblFmt::Compact, 0).unwrap();
    sch.add_varchar_col("c1", 31).unwrap();
    sch.add_varchar_col("c2", 31).unwrap();
    sch.add_u32_col("c3").unwrap();
    {
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("c1", 0).unwrap();
        pk.add_col("c2", 0).unwrap();
        pk.set_clustered();
    }
    e.create_table(&sch).expect("create table");

    e.begin(TrxLevel::RepeatableRead).unwrap();
    let input = rows(&[
        ("x", "q", 11),
        ("a", "m", 12),
        ("k", "b", 13),
        ("a", "c", 14),
        ("k", "z", 15),
        ("b", "b", 16),
        ("a", "z", 17),
    ]);
    for r in &input {
        e.insert(T, r).expect("insert");
    }
    assert_eq!(
        e.insert(T, &input[0]),
        Err(DbErr::DuplicateKey),
        "re-insert of a key"
    );
    e.commit().unwrap();

    e.begin(TrxLevel::RepeatableRead).unwrap();
    assert_eq!(
        scan_all(e, T),
        rows(&[
            ("a", "c", 14),
            ("a", "m", 12),
            ("a", "z", 17),
            ("b", "b", 16),
            ("k", "b", 13),
            ("k", "z", 15),
            ("x", "q", 11),
        ]),
        "scan after insert"
    );

    // UPDATE ... WHERE c1 = 'a': position on the partial key and walk.
    let from_a = ScanSpec {
        index: None,
        start: Some((vec![s("a")], SrchMode::Ge)),
        direction: Direction::Forward,
        limit: None,
    };
    let targets: Vec<Row> = e
        .scan(T, &from_a)
        .unwrap()
        .into_iter()
        .take_while(|r| r[0] == s("a"))
        .collect();
    assert_eq!(targets.len(), 3);
    for r in targets {
        let Value::UInt(c3) = r[2] else { panic!("c3 is unsigned") };
        let new = vec![r[0].clone(), r[1].clone(), u(c3 + 100)];
        e.update(T, &r[..2].to_vec(), &new).expect("update");
    }

    // DELETE the first row with c1 >= 'b'.
    let from_b = ScanSpec {
        start: Some((vec![s("b")], SrchMode::Ge)),
        limit: Some(1),
        ..from_a
    };
    let first_b = e.scan(T, &from_b).unwrap();
    assert_eq!(first_b, rows(&[("b", "b", 16)]));
    e.delete(T, &first_b[0][..2].to_vec()).expect("delete");
    assert_eq!(
        e.delete(T, &first_b[0][..2].to_vec()),
        Err(DbErr::RecordNotFound)
    );
    e.commit().unwrap();

    e.begin(TrxLevel::RepeatableRead).unwrap();
    assert_eq!(
        scan_all(e, T),
        rows(&[
            ("a", "c", 114),
            ("a", "m", 112),
            ("a", "z", 117),
            ("k", "b", 13),
            ("k", "z", 15),
            ("x", "q", 11),
        ]),
        "scan after update and delete"
    );
    e.commit().unwrap();
}

/// `ib_cursor`: positioning with every search mode on
/// `T(c1 INT UNSIGNED PK)` (small values, where 1.0.6's byte order is
/// numeric order; see [`int_ordering`]).
pub fn ib_cursor_search_modes(e: &mut dyn Engine) {
    const T: &str = "test/ib_cursor";
    let mut sch = TableSchema::new(T, TblFmt::Compact, 0).unwrap();
    sch.add_col(
        "c1",
        ColType::Int,
        ColAttr::NOT_NULL | ColAttr::UNSIGNED,
        0,
        4,
    )
    .unwrap();
    {
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("c1", 0).unwrap();
        pk.set_clustered();
    }
    e.create_table(&sch).expect("create table");
    e.begin(TrxLevel::RepeatableRead).unwrap();
    for v in [9, 1, 7, 3, 5] {
        e.insert(T, &vec![u(v)]).unwrap();
    }
    let mut check =
        |key: u64, mode: SrchMode, dir: Direction, want: &[u64]| {
            let spec = ScanSpec {
                index: None,
                start: Some((vec![u(key)], mode)),
                direction: dir,
                limit: None,
            };
            let got: Vec<u64> = e
                .scan(T, &spec)
                .unwrap()
                .into_iter()
                .map(|r| match r[0] {
                    Value::UInt(v) => v,
                    _ => panic!("unsigned column"),
                })
                .collect();
            assert_eq!(got, want, "{mode:?} {key} {dir:?}");
        };
    use Direction::{Backward as B, Forward as F};
    check(5, SrchMode::Ge, F, &[5, 7, 9]);
    check(5, SrchMode::G, F, &[7, 9]);
    check(4, SrchMode::G, F, &[5, 7, 9]);
    check(5, SrchMode::Le, B, &[5, 3, 1]);
    check(5, SrchMode::L, B, &[3, 1]);
    check(0, SrchMode::Ge, F, &[1, 3, 5, 7, 9]);
    check(10, SrchMode::Ge, F, &[]);
    check(1, SrchMode::L, B, &[]);
    check(100, SrchMode::Le, B, &[9, 7, 5, 3, 1]);
    e.commit().unwrap();
}

/// Integer key order in 1.0.6 is byte order of the stored value, which is
/// big-endian with the top bit flipped for UNSIGNED columns only. So a
/// signed `-1` sorts after `1`, and an unsigned value with the top bit set
/// sorts first. (Found by the differential harness against the C library;
/// `ib_test3` round-trips such values but never checks their order.)
pub fn int_ordering(e: &mut dyn Engine) {
    const T: &str = "test/int_order";
    let mut sch = TableSchema::new(T, TblFmt::Compact, 0).unwrap();
    sch.add_col("s", ColType::Int, ColAttr::NOT_NULL, 0, 1).unwrap();
    sch.add_col("u", ColType::Int, ColAttr::UNSIGNED, 0, 1).unwrap();
    {
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("s", 0).unwrap();
        pk.set_clustered();
    }
    sch.add_index("by_u").unwrap().add_col("u", 0).unwrap();
    e.create_table(&sch).expect("create table");
    e.begin(TrxLevel::RepeatableRead).unwrap();
    for (sv, uv) in [(-128, 0), (-1, 255), (0, 128), (1, 127), (127, 1)] {
        e.insert(T, &vec![Value::Int(sv), u(uv)]).unwrap();
    }
    let col = |rows: Vec<Row>, i: usize| -> Vec<Value> {
        rows.into_iter().map(|r| r[i].clone()).collect()
    };
    let by_s = col(scan_all(e, T), 0);
    let want_s: Vec<Value> =
        [0, 1, 127, -128, -1].into_iter().map(Value::Int).collect();
    assert_eq!(by_s, want_s, "signed order");
    let by_u = col(e.scan(T, &ScanSpec::full(Some("by_u"))).unwrap(), 1);
    let want_u: Vec<Value> =
        [128, 255, 0, 1, 127].into_iter().map(u).collect();
    assert_eq!(by_u, want_u, "unsigned order");
    e.commit().unwrap();
}

/// `ib_index`: a clustered key on a 4-byte prefix of a VARCHAR makes
/// `'xxxxaaaa'` and `'xxxxbbbb'` duplicates.
pub fn ib_index_prefix_duplicate(e: &mut dyn Engine) {
    const T: &str = "test/ib_index";
    let mut sch = TableSchema::new(T, TblFmt::Compact, 0).unwrap();
    sch.add_col("c1", ColType::Varchar, ColAttr::NOT_NULL, 0, 8).unwrap();
    {
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("c1", 4).unwrap();
        pk.set_clustered();
    }
    e.create_table(&sch).expect("create table");
    e.begin(TrxLevel::RepeatableRead).unwrap();
    e.insert(T, &vec![s("xxxxaaaa")]).unwrap();
    assert_eq!(e.insert(T, &vec![s("xxxxbbbb")]), Err(DbErr::DuplicateKey));
    assert_eq!(scan_all(e, T), vec![vec![s("xxxxaaaa")]]);
    e.commit().unwrap();
}

/// Rollback and savepoints (exercised by `ib_test2` / `ib_mt_*` with
/// random rollbacks): changes after a savepoint are undone, earlier ones
/// survive until the full rollback.
pub fn rollback_and_savepoints(e: &mut dyn Engine) {
    const T: &str = "test/rollback";
    let mut sch = TableSchema::new(T, TblFmt::Compact, 0).unwrap();
    sch.add_col(
        "k",
        ColType::Int,
        ColAttr::NOT_NULL | ColAttr::UNSIGNED,
        0,
        4,
    )
    .unwrap();
    sch.add_varchar_col("v", 8).unwrap();
    {
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("k", 0).unwrap();
        pk.set_clustered();
    }
    e.create_table(&sch).expect("create table");
    let row = |k: u64, v: &str| vec![u(k), s(v)];

    e.begin(TrxLevel::RepeatableRead).unwrap();
    e.insert(T, &row(1, "one")).unwrap();
    e.commit().unwrap();

    e.begin(TrxLevel::RepeatableRead).unwrap();
    e.insert(T, &row(2, "two")).unwrap();
    e.savepoint(b"sp1").unwrap();
    e.update(T, &vec![u(1)], &row(1, "uno")).unwrap();
    e.delete(T, &vec![u(2)]).unwrap();
    e.insert(T, &row(3, "three")).unwrap();
    e.rollback_to_savepoint(b"sp1").unwrap();
    assert_eq!(scan_all(e, T), vec![row(1, "one"), row(2, "two")]);
    assert_eq!(e.rollback_to_savepoint(b"nope"), Err(DbErr::NoSavepoint));
    e.rollback().unwrap();

    e.begin(TrxLevel::RepeatableRead).unwrap();
    assert_eq!(scan_all(e, T), vec![row(1, "one")]);
    e.commit().unwrap();
}

/// Every scenario, in order, on one engine.
pub fn all(e: &mut dyn Engine) {
    ib_test1(e);
    ib_cursor_search_modes(e);
    int_ordering(e);
    ib_index_prefix_duplicate(e);
    rollback_and_savepoints(e);
}
