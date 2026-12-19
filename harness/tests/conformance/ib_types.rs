//! Behavioural port of `ib_types.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: `T(c1 VARCHAR(10), c2 INT NOT NULL,
//! c3 FLOAT, c4 DOUBLE, c5 BLOB, c6 DECIMAL, PK(c1))`; an insert with the
//! NOT NULL column unset fails with `DB_DATA_MISMATCH`, then succeeds once
//! it is set; every value reads back unchanged.
//!
//! FLOAT and DOUBLE travel as their stored bytes (`Value` has no float
//! variant): host-order IEEE 754, which is what `ib_tuple_write_float` /
//! `_double` store on a little-endian host. DECIMAL is the text `"1.23"`,
//! as `ib_col_set_value` stores it.

use harness::{
    ColAttr, ColType, DbErr, Engine, IndexDef, SchemaSpec, TrxLevel, Value,
};

use crate::common::{i, s, scan_all};

const T: &str = "test/ib_types";

pub fn run(e: &mut dyn Engine) {
    let spec = SchemaSpec::new(T)
        .col("c1", ColType::Varchar, ColAttr::NONE, 10)
        .col("c2", ColType::Int, ColAttr::NOT_NULL, 4)
        .col("c3", ColType::Float, ColAttr::NONE, 4)
        .col("c4", ColType::Double, ColAttr::NONE, 8)
        .col("c5", ColType::Blob, ColAttr::NONE, 0)
        .col("c6", ColType::Decimal, ColAttr::NONE, 0)
        .index(IndexDef::primary(&["c1"]));
    e.define_table(&spec).expect("create table");
    let float = Value::Bytes(2.0f32.to_ne_bytes().to_vec());
    let double = Value::Bytes(3.0f64.to_ne_bytes().to_vec());
    let mut row = vec![
        s("abcdefghij"),
        Value::Null,
        float,
        double,
        s("BLOB"),
        s("1.23"),
    ];
    e.begin(TrxLevel::RepeatableRead).unwrap();
    assert_eq!(e.insert(T, &row), Err(DbErr::DataMismatch), "c2 is NOT NULL");
    row[1] = i(1);
    e.insert(T, &row).expect("insert with c2 set");
    e.commit().unwrap();

    e.begin(TrxLevel::RepeatableRead).unwrap();
    assert_eq!(scan_all(e, T), vec![row]);
    e.commit().unwrap();
    e.drop_table(T).expect("drop table");
}
