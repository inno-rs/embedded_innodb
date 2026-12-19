//! Behavioural port of `ib_dict.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: ten tables `dict_test/t0..t9(c1 VARCHAR(10),
//! c2 VARCHAR(10), c3 INT UNSIGNED, PK(c1, c2))`, then
//! `ib_schema_tables_iterate` lists them in dictionary order. (The
//! original also prints each table's columns and indexes with
//! `ib_table_schema_visit`; the native runner compares that output.)

use harness::{ColAttr, ColType, Engine, IndexDef, SchemaSpec};

const DB: &str = "dict_test";

pub fn run(e: &mut dyn Engine) {
    e.create_database(DB).expect("create database");
    let names: Vec<String> = (0..10).map(|n| format!("{DB}/t{n}")).collect();
    for t in &names {
        let spec = SchemaSpec::new(t)
            .col("C1", ColType::Varchar, ColAttr::NONE, 10)
            .col("C2", ColType::Varchar, ColAttr::NONE, 10)
            .col("C3", ColType::Int, ColAttr::UNSIGNED, 4)
            .index(IndexDef::primary(&["C1", "C2"]));
        e.define_table(&spec).expect("create table");
    }
    assert_eq!(e.list_tables(DB).unwrap(), names);
    for t in &names {
        e.drop_table(t).expect("drop table");
    }
    assert_eq!(e.list_tables(DB).unwrap(), Vec::<String>::new());
    e.drop_database(DB).expect("drop database");
}
