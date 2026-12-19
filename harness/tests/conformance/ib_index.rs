//! Behavioural port of `ib_index.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: a column prefix is allowed on VARCHAR but
//! not on INT, FLOAT, DOUBLE or DECIMAL (`DB_SCHEMA_ERROR` from
//! `ib_index_schema_add_col`); with a clustered key on a 4-byte prefix of
//! a VARCHAR, 'xxxxaaaa' and 'xxxxbbbb' are duplicates
//! (`harness::scenarios::ib_index_prefix_duplicate`).

use harness::{
    ColAttr, ColType, DbErr, Engine, IndexDef, SchemaSpec, scenarios,
};

pub fn run(e: &mut dyn Engine) {
    let base = SchemaSpec::new("test/ib_index_t")
        .col("c1", ColType::Varchar, ColAttr::NONE, 10)
        .col("c2", ColType::Int, ColAttr::NONE, 4)
        .col("c3", ColType::Float, ColAttr::NONE, 4)
        .col("c4", ColType::Double, ColAttr::NONE, 8)
        .col("c5", ColType::Decimal, ColAttr::NONE, 0);
    for col in ["c2", "c3", "c4", "c5"] {
        let spec = base.clone().index(IndexDef {
            name: "c1".into(),
            cols: vec![("c1".into(), 4), (col.into(), 2)],
            clustered: true,
            unique: true,
        });
        assert_eq!(
            e.define_table(&spec),
            Err(DbErr::SchemaError),
            "prefix on {col}"
        );
    }
    let ok = base.index(IndexDef {
        name: "c1".into(),
        cols: vec![("c1".into(), 4)],
        clustered: true,
        unique: true,
    });
    e.define_table(&ok).expect("prefix on VARCHAR");
    scenarios::ib_index_prefix_duplicate(e);
}
