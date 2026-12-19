//! Behavioural port of `ib_zip.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: "create if not exists" a COMPRESSED 4K
//! table `T(c1 VARCHAR(10) PK, c2 INT)` and insert ('x', 1), twice (the
//! original is meant to be run twice on the same files). The first round
//! creates and inserts; the second finds the table
//! (`DB_TABLE_IS_BEING_USED`) and the row (`DB_DUPLICATE_KEY`). An engine
//! without compressed tables reports `DB_UNSUPPORTED` from the schema,
//! which the original treats as "skip".

use harness::{
    ColAttr, ColType, DbErr, Engine, IndexDef, SchemaSpec, TblFmt, TrxLevel,
};

use crate::common::{i, s, scan_all};

const T: &str = "test/ib_zip";

pub fn run(e: &mut dyn Engine) {
    let mut spec = SchemaSpec::new(T)
        .col("c1", ColType::Varchar, ColAttr::NONE, 10)
        .col("c2", ColType::Int, ColAttr::NONE, 4)
        .index(IndexDef::primary(&["c1"]));
    spec.format = TblFmt::Compressed;
    spec.page_size = 4;
    for round in 0..2 {
        match e.define_table(&spec) {
            Ok(()) => assert_eq!(round, 0, "created twice"),
            Err(DbErr::TableIsBeingUsed) => assert_eq!(round, 1),
            Err(DbErr::Unsupported) => {
                eprintln!("{}: no compressed tables, skipped", e.name());
                return;
            }
            Err(other) => panic!("create: {other:?}"),
        }
        e.begin(TrxLevel::RepeatableRead).unwrap();
        match e.insert(T, &vec![s("x"), i(1)]) {
            Ok(()) => assert_eq!(round, 0),
            Err(DbErr::DuplicateKey) => assert_eq!(round, 1),
            Err(other) => panic!("insert: {other:?}"),
        }
        assert_eq!(scan_all(e, T), vec![vec![s("x"), i(1)]]);
        e.commit().unwrap();
    }
}
