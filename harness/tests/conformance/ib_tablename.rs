//! Behavioural port of `ib_tablename.c` (EI 1.0.6), re-implemented from
//! docs/compat/CONFORMANCE.md: `ib_table_schema_create` accepts exactly
//! one `db/table` with both parts non-empty; every other form is
//! `DB_DATA_MISMATCH`.

use harness::{DbErr, Engine, TblFmt};

pub fn run(e: &mut dyn Engine) {
    for bad in
        ["", "a", "ab", ".", "./", "../", "/", "/aaaaa", "/a/a", "abcdef/"]
    {
        assert_eq!(
            e.check_table_schema(bad, TblFmt::Compact, 0),
            Err(DbErr::DataMismatch),
            "{bad:?}"
        );
    }
    assert_eq!(e.check_table_schema("a/b", TblFmt::Compact, 0), Ok(()));
}
