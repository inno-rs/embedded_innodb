//! Behavioural port of `ib_drop.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: database `drop_test` with tables t0..t9
//! (one INT column, no primary key, so an implicit row-id clustered
//! index); a cursor is opened on each (here: an empty scan); then
//! `ib_database_drop` removes the database and every table in it.

use harness::{
    ColAttr, ColType, DbErr, Engine, ScanSpec, SchemaSpec, TrxLevel,
};

const DB: &str = "drop_test";

pub fn run(e: &mut dyn Engine) {
    e.create_database(DB).expect("create database");
    let names: Vec<String> = (0..10).map(|n| format!("{DB}/t{n}")).collect();
    for t in &names {
        let spec =
            SchemaSpec::new(t).col("c1", ColType::Int, ColAttr::NONE, 4);
        e.define_table(&spec).expect("create table");
    }
    assert_eq!(e.list_tables(DB).unwrap(), names);
    e.begin(TrxLevel::RepeatableRead).unwrap();
    for t in &names {
        assert_eq!(
            e.scan(t, &ScanSpec::full(None)).unwrap(),
            Vec::<Vec<_>>::new()
        );
    }
    e.commit().unwrap();
    e.drop_database(DB).expect("drop database");
    assert_eq!(e.list_tables(DB).unwrap(), Vec::<String>::new());
    e.begin(TrxLevel::RepeatableRead).unwrap();
    assert_eq!(
        e.scan(&names[0], &ScanSpec::full(None)),
        Err(DbErr::TableNotFound)
    );
    e.commit().unwrap();
}
