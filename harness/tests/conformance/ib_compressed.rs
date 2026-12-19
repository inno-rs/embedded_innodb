//! Behavioural port of `ib_compressed.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: with `file_per_table`, a COMPRESSED table
//! can be created (and dropped) with page size 0 (default 8K), 1, 2, 4, 8
//! and 16 KiB; any other page size is rejected by
//! `ib_table_schema_create` (`DB_UNSUPPORTED`). (The original then fails
//! on its own bug, see CONFORMANCE.md section 1e; that is compared by the
//! native runner.)

use harness::{ColAttr, ColType, DbErr, Engine, SchemaSpec, TblFmt};

const T: &str = "test/t_compressed";

pub fn run(e: &mut dyn Engine) {
    for page_size in [0, 1, 2, 4, 8, 16] {
        let mut spec =
            SchemaSpec::new(T).col("c1", ColType::Int, ColAttr::UNSIGNED, 4);
        spec.format = TblFmt::Compressed;
        spec.page_size = page_size;
        e.define_table(&spec)
            .unwrap_or_else(|err| panic!("page size {page_size}: {err:?}"));
        e.drop_table(T).expect("drop table");
    }
    for page_size in [3, 5, 6, 14, 17, 32, 128, 301] {
        assert_eq!(
            e.check_table_schema(T, TblFmt::Compressed, page_size),
            Err(DbErr::Unsupported),
            "page size {page_size}"
        );
    }
}
