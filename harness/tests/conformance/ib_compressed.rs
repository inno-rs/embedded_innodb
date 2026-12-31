//! Behavioural port of `ib_compressed.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: with `file_per_table`, a COMPRESSED table
//! can be created (and dropped) with page size 0 (default 8K), 1, 2, 4, 8
//! and 16 KiB; any other page size is rejected by
//! `ib_table_schema_create` (`DB_UNSUPPORTED`). (The original then fails
//! on its own bug, see CONFORMANCE.md section 1e; that is compared by the
//! native runner.)
//!
//! Our engine checks the page size, too, but doesn't create such a table.

use harness::{ColAttr, ColType, DbErr, Engine, SchemaSpec, TblFmt};

const T: &str = "test/t_compressed";

fn table(format: TblFmt, page_size: u32) -> SchemaSpec {
    let mut spec =
        SchemaSpec::new(T).col("c1", ColType::Int, ColAttr::UNSIGNED, 4);
    spec.format = format;
    spec.page_size = page_size;
    spec
}

#[cfg(feature = "c-oracle")]
pub fn run(e: &mut dyn Engine) {
    for page_size in [0, 1, 2, 4, 8, 16] {
        e.define_table(&table(TblFmt::Compressed, page_size))
            .unwrap_or_else(|err| panic!("page size {page_size}: {err:?}"));
        e.drop_table(T).expect("drop table");
    }
    wrong_page_sizes(e);
}

/// The schema is right, but the table is refused, and nothing of it stays.
pub fn run_refused(e: &mut dyn Engine) {
    for page_size in [0, 1, 2, 4, 8, 16] {
        assert_eq!(
            e.check_table_schema(T, TblFmt::Compressed, page_size),
            Ok(()),
            "page size {page_size}"
        );
        assert_eq!(
            e.define_table(&table(TblFmt::Compressed, page_size)),
            Err(DbErr::Unsupported),
            "page size {page_size}"
        );
        assert_eq!(e.drop_table(T), Err(DbErr::TableNotFound));
        e.define_table(&table(TblFmt::Compact, 0)).expect("create table");
        e.drop_table(T).expect("drop table");
    }
    wrong_page_sizes(e);
}

fn wrong_page_sizes(e: &mut dyn Engine) {
    for page_size in [3, 5, 6, 14, 17, 32, 128, 301] {
        assert_eq!(
            e.check_table_schema(T, TblFmt::Compressed, page_size),
            Err(DbErr::Unsupported),
            "page size {page_size}"
        );
    }
}
