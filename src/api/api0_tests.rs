//! Unit tests of the API layer that need no storage.

use std::sync::Arc;

use parking_lot::Mutex;
use rstest::rstest;

use super::api0prefix_tests::start as start_with;
use super::{
    api0eng::{EngineInner, TableMeta},
    *,
};
use crate::{
    buf::pool::api::{PoolImpl, ReadAhead},
    os::os0io::uring_backend,
    srv::{KeyFormat, PageFormat},
    tests::{
        test0crash::CrashIo, test0fsync::FsyncCounter, test0logged::Logged,
        test0utils::key_formats,
    },
};

#[test]
fn db_err_values_match_db0err_h() {
    let expected: [(DbErr, i32); 45] = [
        (DbErr::Success, 10),
        (DbErr::Error, 11),
        (DbErr::Interrupted, 12),
        (DbErr::OutOfMemory, 13),
        (DbErr::OutOfFileSpace, 14),
        (DbErr::LockWait, 15),
        (DbErr::Deadlock, 16),
        (DbErr::Rollback, 17),
        (DbErr::DuplicateKey, 18),
        (DbErr::QueThrSuspended, 19),
        (DbErr::MissingHistory, 20),
        (DbErr::ClusterNotFound, 30),
        (DbErr::TableNotFound, 31),
        (DbErr::MustGetMoreFileSpace, 32),
        (DbErr::TableIsBeingUsed, 33),
        (DbErr::TooBigRecord, 34),
        (DbErr::LockWaitTimeout, 35),
        (DbErr::NoReferencedRow, 36),
        (DbErr::RowIsReferenced, 37),
        (DbErr::CannotAddConstraint, 38),
        (DbErr::Corruption, 39),
        (DbErr::ColAppearsTwiceInIndex, 40),
        (DbErr::CannotDropConstraint, 41),
        (DbErr::NoSavepoint, 42),
        (DbErr::TablespaceAlreadyExists, 43),
        (DbErr::TablespaceDeleted, 44),
        (DbErr::LockTableFull, 45),
        (DbErr::ForeignDuplicateKey, 46),
        (DbErr::TooManyConcurrentTrxs, 47),
        (DbErr::Unsupported, 48),
        (DbErr::PrimaryKeyIsNull, 49),
        (DbErr::Fatal, 50),
        (DbErr::Fail, 1000),
        (DbErr::Overflow, 1001),
        (DbErr::Underflow, 1002),
        (DbErr::StrongFail, 1003),
        (DbErr::ZipOverflow, 1004),
        (DbErr::RecordNotFound, 1500),
        (DbErr::EndOfIndex, 1501),
        (DbErr::SchemaError, 2000),
        (DbErr::DataMismatch, 2001),
        (DbErr::SchemaNotLocked, 2002),
        (DbErr::NotFound, 2003),
        (DbErr::Readonly, 2004),
        (DbErr::InvalidInput, 2005),
    ];
    assert_eq!(DbErr::ALL.len(), 45);
    for (i, (e, v)) in expected.iter().enumerate() {
        assert_eq!(e.as_i32(), *v, "{e:?}");
        assert_eq!(DbErr::ALL[i], *e);
        assert_eq!(DbErr::try_from(*v), Ok(*e));
        assert_eq!(i32::from(*e), *v);
        assert!(e.name().starts_with("DB_"));
    }
    assert_eq!(DbErr::try_from(21), Err(21));
    assert_eq!(DbErr::from_i32(0), None);
}

#[test]
fn strerror_messages() {
    assert_eq!(strerror(18), "Duplicate key");
    assert_eq!(strerror(1501), "End of index");
    assert_eq!(strerror(2001), "Type mismatch");
    assert_eq!(strerror(10), "Success");
    assert_eq!(strerror(-1), "Unknown error");
    assert_eq!(strerror(999), "Unknown error");
}

#[test]
fn error_compares_by_code() {
    let a = Error::with_context(DbErr::DuplicateKey, "pk");
    assert_eq!(a, Error::new(DbErr::DuplicateKey));
    assert_eq!(a, DbErr::DuplicateKey);
    assert_eq!(a.context(), Some("pk"));
    assert_eq!(to_ib_err(&Ok::<(), Error>(())), 10);
    assert_eq!(to_ib_err::<()>(&Err(a)), 18);
}

#[test]
fn enum_values_match_api0api_h() {
    assert_eq!(api_version(), 0x0000_0003_0000_0000);
    let col: Vec<u32> = ColType::ALL.iter().map(|c| c.as_u32()).collect();
    assert_eq!(col, [1, 2, 3, 4, 5, 6, 8, 9, 10, 11, 12, 13]);
    assert!(ColType::try_from(7).is_err());
    assert_eq!(TblFmt::Compressed.as_u32(), 3);
    assert_eq!(LckMode::NotUsed.as_u32(), 4);
    assert_eq!(LckMode::None.as_u32(), 5);
    assert_eq!(LckMode::NUM, LckMode::None);
    assert_eq!(SrchMode::try_from(2).unwrap(), SrchMode::Ge);
    assert_eq!(SrchMode::Le.as_u32(), 4);
    assert_eq!(MatchMode::ExactPrefix.as_u32(), 2);
    assert_eq!(TrxState::Prepared.as_u32(), 3);
    assert_eq!(TrxLevel::Serializable.as_u32(), 3);
    assert_eq!(ShutdownMode::NoBufpoolFlush.as_u32(), 2);
    assert_eq!(CfgType::Cb.as_u32(), 4);
    assert_eq!(SchemaVisitorVersion::TableAndIndexCol.as_u32(), 4);
    assert_eq!(RecoveryLevel::NoLogRedo.as_u32(), 6);
    let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
    assert_eq!(attr.bits(), 3);
    assert_eq!(ColAttr::CUSTOM3.bits(), 32);
    assert_eq!(format!("{attr:?}"), "NOT_NULL|UNSIGNED");
    assert_eq!(IB_SQL_NULL, 0xFFFF_FFFF);
    let id = IndexId::pack(7, 3);
    assert_eq!((id.0, id.table_id(), id.index_id()), (7 << 32 | 3, 7, 3));
}

#[test]
fn table_name_rules_match_ib_tablename() {
    for bad in
        ["", "a", "ab", ".", "./", "../", "/", "/aaaaa", "/a/a", "abcdef/"]
    {
        let r = TableSchema::new(bad, TblFmt::Compact, 0);
        assert_eq!(r.unwrap_err(), DbErr::DataMismatch, "{bad:?}");
    }
    assert!(TableSchema::new("a/b", TblFmt::Compact, 0).is_ok());
    let s = TableSchema::new("db/t", TblFmt::Compact, 4).unwrap();
    assert_eq!(s.page_size(), 0, "page size ignored unless compressed");
    let s = TableSchema::new("db/t", TblFmt::Compressed, 4).unwrap();
    assert_eq!(s.page_size(), 4);
}

/// `ib_table_schema_check` as `tests/ib_compressed.c` exercises it.
#[test]
fn compressed_page_sizes_as_ib_table_schema_check() {
    for (p, kib) in [(0, 8), (1, 1), (2, 2), (4, 4), (8, 8), (16, 16)] {
        let s = TableSchema::new("db/t", TblFmt::Compressed, p).unwrap();
        assert_eq!(s.page_size(), kib, "{p}");
        assert_eq!(
            table_schema_check(TblFmt::Compressed, p, true, 1),
            Ok(kib)
        );
    }
    for p in [3, 5, 6, 14, 17, 32, 128, 301, u32::MAX] {
        let r = TableSchema::new("db/t", TblFmt::Compressed, p);
        assert_eq!(r.unwrap_err(), DbErr::Unsupported, "{p}");
        let r = table_schema_check(TblFmt::Compressed, p, true, 1);
        assert_eq!(r.unwrap_err(), DbErr::Unsupported, "{p}");
    }
    // Compressed tables need file_per_table and Barracuda.
    for (per_table, format) in [(false, 1), (true, 0), (false, 0)] {
        let r = table_schema_check(TblFmt::Compressed, 0, per_table, format);
        assert_eq!(r.unwrap_err(), DbErr::Unsupported);
    }
    // Other formats ignore the page size and the configuration.
    for f in [TblFmt::Redundant, TblFmt::Compact, TblFmt::Dynamic] {
        assert_eq!(table_schema_check(f, 3, false, 0), Ok(0));
    }
}

/// `ib_table_def_get_flags` / `ib_table_get_format` for compressed tables.
#[test]
fn compressed_table_flags() {
    use crate::dict::dict0mem::{
        DICT_TF_COMPACT, DICT_TF_FORMAT_SHIFT, DICT_TF_FORMAT_ZIP,
        DICT_TF_ZSSIZE_SHIFT, DictTable,
    };
    let dynamic =
        DICT_TF_COMPACT | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT);
    for (ssize, kib) in [(1, 1), (2, 2), (3, 4), (4, 8), (5, 16)] {
        let s = TableSchema::new("db/t", TblFmt::Compressed, kib).unwrap();
        let flags = api0ddl::table_flags(&s);
        assert_eq!(flags, dynamic | (ssize << DICT_TF_ZSSIZE_SHIFT), "{kib}");
        let t = DictTable::new("db/t", 1, 1, flags);
        assert_eq!(t.zip_size(), kib as usize * 1024);
        // Reported in bytes, as 1.0.6 does.
        assert_eq!(
            api0ddl::table_format(&t),
            (TblFmt::Compressed, kib * 1024)
        );
    }
    let s = TableSchema::new("db/t", TblFmt::Dynamic, 4).unwrap();
    assert_eq!(api0ddl::table_flags(&s), dynamic);
}

#[test]
fn table_schema_create_checks_the_configuration() {
    let mut c = Config::new();
    c.set_text("file_format", "Antelope").unwrap();
    let e = Engine::detached(c.clone());
    let r = e.table_schema_create("db/t", TblFmt::Compressed, 4);
    assert_eq!(r.unwrap_err(), DbErr::Unsupported);
    c.set_text("file_format", "Barracuda").unwrap();
    c.set_bool_off("file_per_table").unwrap();
    let e = Engine::detached(c.clone());
    let r = e.table_schema_create("db/t", TblFmt::Compressed, 4);
    assert_eq!(r.unwrap_err(), DbErr::Unsupported);
    c.set_bool_on("file_per_table").unwrap();
    let e = Engine::detached(c);
    let s = e.table_schema_create("db/t", TblFmt::Compressed, 0).unwrap();
    assert_eq!(s.page_size(), 8);
    let r = e.table_schema_create("db/t", TblFmt::Compressed, 3);
    assert_eq!(r.unwrap_err(), DbErr::Unsupported);
    let r = e.table_schema_create("x", TblFmt::Compressed, 4);
    assert_eq!(r.unwrap_err(), DbErr::DataMismatch);
}

#[test]
fn add_col_validation() {
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_varchar_col("c1", 10).unwrap();
    let dup = s.add_col("C1", ColType::Int, ColAttr::NONE, 0, 4);
    assert_eq!(dup.unwrap_err(), DbErr::DuplicateKey);
    for (t, len) in [
        (ColType::Varchar, 0),
        (ColType::Char, 0),
        (ColType::Binary, 0),
        (ColType::Int, 3),
        (ColType::Float, 8),
        (ColType::Double, 4),
    ] {
        let r = s.add_col("x", t, ColAttr::NONE, 0, len);
        assert_eq!(r.unwrap_err(), DbErr::Error, "{t:?} {len}");
    }
    let long = "x".repeat(IB_MAX_COL_NAME_LEN + 1);
    assert_eq!(s.add_varchar_col(&long, 1).unwrap_err(), DbErr::Error);
    s.add_blob_col("b").unwrap();
    s.add_u64_notnull_col("u").unwrap();
    assert!(s.columns()[2].is_not_null() && s.columns()[2].is_unsigned());
    assert_eq!(s.columns().len(), 3);
}

#[test]
fn index_schema_validation() {
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_varchar_col("c1", 10).unwrap();
    s.add_col("c2", ColType::Int, ColAttr::NONE, 0, 4).unwrap();
    s.add_col("c3", ColType::Decimal, ColAttr::NONE, 0, 10).unwrap();
    assert_eq!(
        s.add_index("gen_clust_index").err().unwrap(),
        DbErr::InvalidInput
    );
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("c1", 4).unwrap();
        assert_eq!(
            pk.add_col("C1", 0).unwrap_err(),
            DbErr::ColAppearsTwiceInIndex
        );
        assert_eq!(pk.add_col("nope", 0).unwrap_err(), DbErr::NotFound);
        assert_eq!(pk.add_col("c2", 4).unwrap_err(), DbErr::SchemaError);
        assert_eq!(pk.add_col("c3", 4).unwrap_err(), DbErr::SchemaError);
        pk.set_clustered();
    }
    assert_eq!(s.add_index("primary").err().unwrap(), DbErr::DuplicateKey);
    {
        let mut sec = s.add_index("sec").unwrap();
        sec.add_col("c2", 0).unwrap();
        sec.set_clustered();
    }
    assert!(!s.indexes()[0].is_clustered(), "set_clustered clears others");
    assert!(s.indexes()[1].is_clustered() && s.indexes()[1].is_unique());
    assert_eq!(s.clustered_index().unwrap().name(), "sec");
}

/// On an existing table (`ib_index_schema_create`) columns are found by
/// exact name, as `dict_table_get_col_no` does; the duplicate check is
/// case-insensitive as `ib_index_find_col`.
#[test]
fn standalone_index_columns_match_exactly() {
    let cols = vec![
        ("c3".to_owned(), ColType::Int),
        ("V".to_owned(), ColType::Varchar),
    ];
    let mut i = IndexSchema::standalone("i3", "db/t", cols).unwrap();
    assert_eq!(i.add_col("C3", 0).unwrap_err(), DbErr::NotFound);
    assert_eq!(i.add_col("v", 2).unwrap_err(), DbErr::NotFound);
    i.add_col("c3", 0).unwrap();
    assert_eq!(i.add_col("C3", 0).unwrap_err(), DbErr::ColAppearsTwiceInIndex);
    i.add_col("V", 2).unwrap();
    assert_eq!(i.columns().len(), 2);
}

#[test]
fn config_defaults_and_validation() {
    let mut c = Config::new();
    assert_eq!(Config::get_all().len(), 36);
    assert_eq!(
        Config::var_get_type("BUFFER_POOL_SIZE").unwrap(),
        CfgType::Ulint
    );
    assert_eq!(Config::var_get_type("nope").unwrap_err(), DbErr::NotFound);
    assert_eq!(c.get("data_home_dir").unwrap(), CfgValue::Text("./".into()));
    assert_eq!(c.get("version").unwrap(), CfgValue::Text("1.0.6.6750".into()));
    assert_eq!(c.get("lru_old_blocks_pct").unwrap(), CfgValue::Ulint(37));
    assert_eq!(
        c.set_text("data_home_dir", "/tmp").unwrap_err(),
        DbErr::InvalidInput
    );
    c.set_text("data_home_dir", "/tmp/").unwrap();
    c.set_int("buffer_pool_size", 0xFFFF_FFFA).unwrap();
    assert_eq!(
        c.set_text("flush_method", "fdatasync").unwrap_err(),
        DbErr::InvalidInput
    );
    c.set_text("flush_method", "O_DIRECT").unwrap();
    assert_eq!(
        c.set_int("lru_old_blocks_pct", 4).unwrap_err(),
        DbErr::InvalidInput
    );
    assert_eq!(
        c.set_int("lru_old_blocks_pct", 96).unwrap_err(),
        DbErr::InvalidInput
    );
    c.set_int("lru_old_blocks_pct", 95).unwrap();
    c.set_int("open_files", 123).unwrap();
    assert_eq!(c.get("open_files").unwrap(), CfgValue::Ulint(123));
    assert_eq!(c.set_text("version", "x").unwrap_err(), DbErr::Readonly);
    assert_eq!(c.set_bool_on("checksum").unwrap_err(), DbErr::NotFound);
    assert_eq!(c.set_int("checksums", 1).unwrap_err(), DbErr::InvalidInput);
    c.set_text("data_file_path", "ibdata1:10M;ibdata2:20M:autoextend")
        .unwrap();
    assert_eq!(
        c.set_text("data_file_path", "ibdata1").unwrap_err(),
        DbErr::InvalidInput
    );
    c.set_text("file_format", "barracuda").unwrap();
    c.set_callback("pre_rollback_hook", Some(|| {})).unwrap();
    c.mark_started();
    assert_eq!(
        c.set_int("buffer_pool_size", 6 << 20).unwrap_err(),
        DbErr::Readonly
    );
    c.set_int("lock_wait_timeout", 3).unwrap();
}

fn int_tuple(attr: ColAttr, len: u32) -> Tuple {
    let meta = ColMeta {
        col_type: ColType::Int,
        attr,
        type_len: len,
        client_type: 0,
    };
    Tuple::new(TupleKind::Row, IndexId(0), 0, true, Arc::from([meta]), 1)
}

#[test]
fn tuple_int_encoding_and_roundtrip() {
    let mut t = int_tuple(ColAttr::NONE, 4);
    t.write_i32(0, -1).unwrap();
    // Signed: plain big-endian two's complement (no sign-bit flip).
    assert_eq!(
        t.col_get_value(0).unwrap(),
        Some(&[0xFF, 0xFF, 0xFF, 0xFF][..])
    );
    assert_eq!(t.read_i32(0).unwrap(), Some(-1));
    // Signed column read as unsigned is allowed (C behaviour).
    assert_eq!(t.read_u32(0).unwrap(), Some(u32::MAX));
    assert_eq!(t.write_i64(0, 1).unwrap_err(), DbErr::DataMismatch);
    assert_eq!(t.read_i16(0).unwrap_err(), DbErr::DataMismatch);
    let mut host = [0u8; 4];
    assert_eq!(t.col_copy_value(0, &mut host).unwrap(), Some(4));
    assert_eq!(i32::from_ne_bytes(host), -1);

    let mut u = int_tuple(ColAttr::UNSIGNED, 4);
    u.write_u32(0, 1).unwrap();
    // Unsigned: big-endian with the top bit flipped.
    assert_eq!(u.col_get_value(0).unwrap(), Some(&[0x80, 0, 0, 1][..]));
    assert_eq!(u.read_i32(0).unwrap_err(), DbErr::DataMismatch);
    u.col_set_value(0, None).unwrap();
    assert_eq!(u.read_u32(0).unwrap(), None);
    assert_eq!(u.col_get_len(0).unwrap(), None);

    for (v, attr) in [(i8::MIN, ColAttr::NONE), (i8::MAX, ColAttr::NONE)] {
        let mut t = int_tuple(attr, 1);
        t.write_i8(0, v).unwrap();
        assert_eq!(t.read_i8(0).unwrap(), Some(v));
    }
    let mut t = int_tuple(ColAttr::UNSIGNED, 8);
    t.write_u64(0, u64::MAX - 1).unwrap();
    assert_eq!(t.read_u64(0).unwrap(), Some(u64::MAX - 1));
    let mut t = int_tuple(ColAttr::NONE, 2);
    t.write_i16(0, -300).unwrap();
    assert_eq!(t.read_i16(0).unwrap(), Some(-300));
    assert_eq!(t.col_set_value(5, None).unwrap_err(), DbErr::InvalidInput);
}

/// Whatever is wrong with a column, a program that reads it gets the same error
/// for a value as for SQL NULL.
#[test]
fn tuple_reads_check_the_column_first() {
    for (attr, len) in [ColAttr::NONE, ColAttr::UNSIGNED]
        .into_iter()
        .flat_map(|a| [1u32, 2, 4, 8].map(|n| (a, n)))
    {
        let mut t = int_tuple(attr, len);
        for is_null in [false, true] {
            let v = [1; 8];
            let v = (!is_null).then_some(&v[..len as usize]);
            t.col_set_value(0, v).unwrap();
            let signed = [
                (1, t.read_i8(0).map(|v| v.is_none())),
                (2, t.read_i16(0).map(|v| v.is_none())),
                (4, t.read_i32(0).map(|v| v.is_none())),
                (8, t.read_i64(0).map(|v| v.is_none())),
            ];
            let unsigned = [
                (1, t.read_u8(0).map(|v| v.is_none())),
                (2, t.read_u16(0).map(|v| v.is_none())),
                (4, t.read_u32(0).map(|v| v.is_none())),
                (8, t.read_u64(0).map(|v| v.is_none())),
            ];
            for (n, r) in signed {
                match n == len && attr == ColAttr::NONE {
                    true => assert_eq!(r.unwrap(), is_null),
                    false => assert_eq!(r.unwrap_err(), DbErr::DataMismatch),
                }
            }
            for (n, r) in unsigned {
                match n == len {
                    true => assert_eq!(r.unwrap(), is_null),
                    false => assert_eq!(r.unwrap_err(), DbErr::DataMismatch),
                }
            }
            assert_eq!(t.read_float(0).unwrap_err(), DbErr::DataMismatch);
            assert_eq!(t.read_double(0).unwrap_err(), DbErr::DataMismatch);
        }
        assert_eq!(t.read_u32(1).unwrap_err(), DbErr::InvalidInput);
        assert_eq!(t.read_float(1).unwrap_err(), DbErr::InvalidInput);
        assert_eq!(t.col_get_value(1).unwrap_err(), DbErr::InvalidInput);
        assert_eq!(t.col_get_len(1).unwrap_err(), DbErr::InvalidInput);
    }
}

#[test]
fn tuple_strings_floats_and_copy() {
    let meta = |col_type, type_len| ColMeta {
        col_type,
        attr: ColAttr::NONE,
        type_len,
        client_type: 0,
    };
    let cols: Arc<[ColMeta]> = Arc::from([
        meta(ColType::Char, 4),
        meta(ColType::Varchar, 3),
        meta(ColType::Float, 4),
        meta(ColType::Double, 8),
        meta(ColType::Blob, 0),
        meta(ColType::Sys, 6),
    ]);
    let mut t = Tuple::new(TupleKind::Row, IndexId(1), 1, true, cols, 5);
    t.col_set_value(0, Some(b"ab")).unwrap();
    assert_eq!(t.col_get_value(0).unwrap(), Some(&b"ab  "[..]));
    t.col_set_value(1, Some(b"abcdef")).unwrap();
    assert_eq!(t.col_get_value(1).unwrap(), Some(&b"abc"[..]));
    t.write_float(2, 1.5).unwrap();
    assert_eq!(t.col_get_value(2).unwrap(), Some(&1.5f32.to_le_bytes()[..]));
    assert_eq!(t.read_float(2).unwrap(), Some(1.5));
    assert_eq!(t.write_double(2, 1.0).unwrap_err(), DbErr::DataMismatch);
    t.write_double(3, -2.25).unwrap();
    assert_eq!(t.read_double(3).unwrap(), Some(-2.25));
    assert_eq!(
        t.col_set_value(2, Some(&[0; 8])).unwrap_err(),
        DbErr::DataMismatch
    );
    t.col_set_value(4, Some(&[7; 10_000])).unwrap();
    assert_eq!(t.col_get_len(4).unwrap(), Some(10_000));
    assert_eq!(
        t.col_set_value(5, Some(&[0; 6])).unwrap_err(),
        DbErr::DataMismatch
    );
    let mut dst = [0u8; 2];
    assert_eq!(t.col_copy_value(0, &mut dst).unwrap(), Some(2));
    assert_eq!(t.n_cols(), 6);
    assert_eq!(t.n_user_cols(), 5);

    let mut c = t.clone();
    c.clear();
    assert_eq!(c.col_get_value(0).unwrap(), None);
    c.copy_from(&t).unwrap();
    assert_eq!(c, t);
    let other = int_tuple(ColAttr::NONE, 4);
    assert_eq!(c.copy_from(&other).unwrap_err(), DbErr::DataMismatch);
}

/// A tuple that is used for row after row allocates only for the first one,
/// also if the program clears it in between. What a column had before is gone
/// for the program.
#[test]
fn a_tuple_keeps_small_buffers() {
    let meta = ColMeta {
        col_type: ColType::Varchar,
        attr: ColAttr::NONE,
        type_len: 0,
        client_type: 0,
    };
    let cols = Arc::from([meta, meta]);
    let mut t = Tuple::new(TupleKind::Row, IndexId(1), 1, true, cols, 2);
    let empty = t.clone();
    let at = |t: &Tuple| t.col_get_value(0).unwrap().unwrap().as_ptr();
    t.col_set_value(0, Some(&[1; 100])).unwrap();
    let first = at(&t);
    t.clear();
    assert_eq!(t.col_get_len(0).unwrap(), None);
    assert_eq!(t, empty);
    assert_eq!(t.clone().col_get_value(0).unwrap(), None);
    t.set_raw(0, Some(&[2; 90]));
    assert_eq!(at(&t), first);
    // The pointer to one column survives a change of another.
    t.col_set_value(1, Some(&[3; 5_000])).unwrap();
    t.clear();
    assert_eq!(t.buffer_size(1), 0, "a large buffer is freed");
    assert!(t.buffer_size(0) >= 100);
    t.col_set_value(1, Some(&[3; 5_000])).unwrap();
    t.col_set_value(1, Some(b"abc")).unwrap();
    assert!(t.buffer_size(1) < 1_000);
}

/// After a clear, no way to read a column shows a byte of the value before,
/// whatever its length was and that of the next one is.
#[test]
fn a_cleared_value_is_gone() {
    let meta = |col_type, type_len| ColMeta {
        col_type,
        attr: ColAttr::NONE,
        type_len,
        client_type: 0,
    };
    let lens = [0, 1, 3, 4, 7, 8, 9, 15, 16, 17, 40, 1_000, 1_024, 5_000];
    for (before, len) in
        lens.iter().flat_map(|&b| lens.iter().map(move |&l| (b, l)))
    {
        for how in 0..3 {
            let cols = [meta(ColType::Varchar, 0), meta(ColType::Char, 20)];
            let cols = Arc::from(cols);
            let mut t =
                Tuple::new(TupleKind::Row, IndexId(1), 1, true, cols, 2);
            let empty = t.clone();
            let old = vec![0xEE; before];
            t.col_set_value(0, Some(&old)).unwrap();
            t.col_set_value(1, Some(&old)).unwrap();
            t.clear();
            for col in 0..2 {
                let mut dst = [0; 64];
                assert_eq!(t.col_get_value(col).unwrap(), None);
                assert_eq!(t.col_get_len(col).unwrap(), None);
                assert_eq!(t.col_copy_value(col, &mut dst).unwrap(), None);
                assert_eq!(dst, [0; 64]);
            }
            assert_eq!(t, empty);
            assert!(t.buffer_size(0) <= 1_024, "a large buffer is freed");
            let new = vec![0x11; len];
            match how {
                0 => t.col_set_value(0, Some(&new)).unwrap(),
                1 => t.set_raw(0, Some(&new)),
                _ => t.set_raw_owned(0, new.clone()),
            }
            // A CHAR value is padded with spaces, not with what was there.
            t.col_set_value(1, Some(&new)).unwrap();
            assert_eq!(t.col_get_value(0).unwrap(), Some(&new[..]));
            assert_eq!(t.col_get_len(0).unwrap(), Some(len));
            let mut padded = vec![0x11; len.min(20)];
            padded.resize(20, b' ');
            assert_eq!(t.col_get_value(1).unwrap(), Some(&padded[..]));
            let copy = t.clone();
            assert_eq!(copy.col_get_value(0).unwrap(), Some(&new[..]));
        }
    }
}

/// A short value is in the tuple itself, and a longer one in a buffer, whatever
/// was there before. A CHAR value is padded across the limit.
#[test]
fn a_tuple_holds_short_values_itself() {
    let meta = |col_type, type_len| ColMeta {
        col_type,
        attr: ColAttr::NONE,
        type_len,
        client_type: 0,
    };
    let new = |meta| {
        let cols = Arc::from([meta]);
        Tuple::new(TupleKind::Row, IndexId(1), 1, true, cols, 1)
    };
    let bytes: Vec<u8> = (0..40).collect();
    let lens = [0, 1, 4, 15, 16, 17, 40];
    for before in lens {
        for len in lens {
            let mut t = new(meta(ColType::Varchar, 0));
            t.col_set_value(0, Some(&bytes[..before])).unwrap();
            assert_eq!(t.buffer_size(0) > 0, before > Tuple::SHORT_MAX);
            t.col_set_value(0, Some(&bytes[..len])).unwrap();
            assert_eq!(t.col_get_value(0).unwrap(), Some(&bytes[..len]));
            assert_eq!(t.clone(), t);
            let mut t = new(meta(ColType::Char, before as u32));
            let v = &bytes[..len.min(before)];
            t.col_set_value(0, Some(v)).unwrap();
            let mut padded = v.to_vec();
            padded.resize(before, b' ');
            assert_eq!(t.col_get_value(0).unwrap(), Some(&*padded));
        }
    }
}

/// The values of a column of row after row, also of the same length as the one
/// before.
#[test]
fn a_tuple_takes_the_values_of_records() {
    let mut t = int_tuple(ColAttr::NONE, 4);
    let values: [Option<&[u8]>; 9] = [
        Some(b"abcd"),
        Some(b"efgh"),
        None,
        // As long as nothing.
        Some(b""),
        Some(b"ijkl"),
        Some(b"mnopqrst"),
        Some(b"uvwxyz01"),
        Some(b"234"),
        None,
    ];
    for v in values {
        t.set_raw(0, v);
        assert_eq!(t.col_get_value(0).unwrap(), v);
    }
    let bytes: Vec<u8> = (1..=80).collect();
    for len in 0..=40 {
        for v in [&bytes[..40], &bytes[40..]] {
            t.set_raw(0, Some(&v[..len]));
            assert_eq!(t.col_get_value(0).unwrap(), Some(&v[..len]));
        }
    }
}

fn test_engine() -> Arc<EngineInner> {
    Arc::new(EngineInner {
        config: Mutex::new(Config::new()).into(),
        srv: None,
    })
}

fn test_table() -> Arc<TableMeta> {
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_varchar_col("c1", 10).unwrap();
    s.add_varchar_col("c2", 10).unwrap();
    s.add_u32_col("c3").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("c1", 0).unwrap();
        pk.add_col("c2", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_c3").unwrap().add_col("c3", 0).unwrap();
    Arc::new(TableMeta::new(TableId(5), s))
}

/// The tuples of a cursor share the description of their columns, and those of
/// another cursor have their own. A tuple still has it when the cursor and the
/// table are gone, as in a C program that closes its cursor first.
#[test]
fn the_tuples_of_a_cursor_share_their_columns() {
    let table = test_table();
    let open = || Cursor::new(test_engine(), None, table.clone(), 0);
    let (cur, other) = (open(), open());
    let mut all = Vec::new();
    for _ in 0..3 {
        all.push(cur.clust_read_tuple_create());
        all.push(cur.clust_search_tuple_create());
    }
    let _more =
        [other.clust_read_tuple_create(), other.clust_search_tuple_create()];
    for cols in [&cur.row_cols, &cur.key_cols] {
        // The cursor and three tuples.
        assert_eq!(Arc::strong_count(cols.get().unwrap()), 4);
    }
    drop((cur, other, table));
    for t in &mut all {
        t.col_set_value(1, Some(b"b")).unwrap();
        assert_eq!(t.col_get_value(1).unwrap(), Some(&b"b"[..]));
        assert_eq!(t.col_get_meta(1).unwrap().col_type, ColType::Varchar);
    }
}

#[tokio::test]
async fn cursor_tuple_constructors() {
    let engine = test_engine();
    let trx = Trx::detached(engine.clone());
    let mut cur = Cursor::new(engine, None, test_table(), 0);
    let row = cur.clust_read_tuple_create();
    assert_eq!((row.n_cols(), row.n_user_cols()), (6, 3));
    assert_eq!(row.col_get_meta(3).unwrap().col_type, ColType::Sys);
    let key = cur.clust_search_tuple_create();
    assert_eq!((key.kind(), key.n_cols()), (TupleKind::Key, 2));

    let err = cur.open_index_using_name("foobar").await.err().unwrap();
    assert_eq!(err, DbErr::TableNotFound);
    let sec = cur.open_index_using_name("BY_C3").await.unwrap();
    assert!(!sec.is_clustered());
    let mut skey = sec.sec_search_tuple_create();
    // Non-unique secondary: c3 + the primary key fields.
    assert_eq!((skey.n_cols(), skey.n_user_cols()), (3, 1));
    skey.write_u32(0, 9).unwrap();
    skey.col_set_value(1, Some(b"a")).unwrap();
    skey.col_set_value(2, Some(b"b")).unwrap();
    let ck = cur.tuple_get_cluster_key(&skey).unwrap();
    assert_eq!(ck.col_get_value(0).unwrap(), Some(&b"a"[..]));
    assert_eq!(ck.col_get_value(1).unwrap(), Some(&b"b"[..]));
    assert_eq!(cur.tuple_get_cluster_key(&key).unwrap_err(), DbErr::Error);
    assert_eq!(sec.sec_read_tuple_create().n_cols(), 3);

    // Row operations without a trx are rejected; with one they are not
    // implemented yet.
    assert_eq!(cur.next().await.unwrap_err(), DbErr::Unsupported);
    assert_eq!(cur.insert_row(&row).await.unwrap_err(), DbErr::Error);
    cur.attach_trx(&trx).unwrap();
    assert_eq!(cur.attach_trx(&trx).unwrap_err(), DbErr::Error);
    assert_eq!(cur.insert_row(&row).await.unwrap_err(), DbErr::Unsupported);
    assert_eq!(
        cur.moveto(&row, SrchMode::Ge).await.status.unwrap_err(),
        DbErr::DataMismatch
    );
    let mut sec = sec;
    sec.attach_trx(&trx).unwrap();
    assert_eq!(sec.delete_row().await.unwrap_err(), DbErr::Error);
    assert_eq!(
        trx.table_lock(TableId(5), LckMode::X).await.unwrap_err(),
        DbErr::InvalidInput
    );
    assert_eq!(
        trx.table_create(&test_table().schema).await.unwrap_err(),
        DbErr::SchemaNotLocked
    );
}

/// Starts an engine whose new indexes have key format `format`.
async fn start(cfg: Config, format: KeyFormat) -> Result<Engine> {
    Engine::startup_with_key_format(cfg, Some("Barracuda"), None, format).await
}

/// A configuration with its files in `dir` and small logs.
fn config_in(dir: &std::path::Path) -> Config {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_int("log_file_size", 4 << 20).unwrap();
    c
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_and_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
        .await
        .unwrap();
    // Read-only after startup.
    assert_eq!(
        e.cfg_set("buffer_pool_size", CfgValue::Ulint(16 << 20)).unwrap_err(),
        DbErr::Readonly
    );
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(3)).unwrap();
    assert_eq!(
        e.srv().unwrap().lock_sys.lock_wait_timeout(),
        Some(std::time::Duration::from_secs(3))
    );
    // max_purge_lag reaches the purge (srv_max_purge_lag).
    assert_eq!(e.srv().unwrap().trx_sys.max_purge_lag(), 0);
    e.cfg_set("max_purge_lag", CfgValue::Ulong(1000)).unwrap();
    assert_eq!(e.srv().unwrap().trx_sys.max_purge_lag(), 1000);
    for name in STATUS_VARIABLES {
        e.status_get_i64(name).unwrap();
    }
    assert_eq!(e.status_get_i64("page_size").unwrap(), 16384);
    assert_eq!(e.status_get_i64("nope").unwrap_err(), DbErr::NotFound);
    let e2 = e.clone();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert_eq!(e2.status_get_i64("page_size").unwrap_err(), DbErr::Error);
    // Restart on the same files.
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    e.shutdown(ShutdownMode::NoIbufmergePurge).await.unwrap();
    assert!(dir.path().join("ibdata1").exists());
}

/// A database is open once (tables D19), and free again after a shutdown,
/// even if a handle of the engine is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_in_use_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let start = || Engine::startup(config_in(dir.path()), None);
    let e = start().await.unwrap();
    assert_eq!(start().await.err().unwrap(), DbErr::Error);
    create_ab(&e, "db/t", 5).await;
    let clone = e.clone();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start().await.unwrap();
    drop(clone);
    assert_eq!(start().await.err().unwrap(), DbErr::Error);
    assert_eq!(rows_of(&e, "db/t").await.unwrap(), 5);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[tokio::test]
async fn restart_in_a_relative_directory() {
    // Not there if `CARGO_TARGET_DIR` is another directory.
    std::fs::create_dir_all("target").unwrap();
    let dir = tempfile::tempdir_in("target").unwrap();
    let cwd = std::env::current_dir().unwrap();
    let path = dir.path();
    let path = path.strip_prefix(&cwd).unwrap_or(path);
    assert!(path.is_relative());
    for _ in 0..2 {
        let e = Engine::startup(config_in(path), None).await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

#[tokio::test]
async fn startup_rejects_unknown_formats() {
    let err =
        Engine::startup(Config::new(), Some("Cheetah")).await.err().unwrap();
    assert_eq!(err, DbErr::Unsupported);
    assert!(err.context().unwrap().contains("unknown file format"));
}

struct Collect(Vec<String>);

impl SchemaVisitor for Collect {
    fn version(&self) -> SchemaVisitorVersion {
        SchemaVisitorVersion::TableAndIndexCol
    }
    fn table(
        &mut self,
        name: &str,
        format: TblFmt,
        page_size: u32,
        n_cols: usize,
        n_indexes: usize,
    ) -> std::ops::ControlFlow<()> {
        self.0.push(format!(
            "{name} {format:?} {page_size} {n_cols} {n_indexes}"
        ));
        std::ops::ControlFlow::Continue(())
    }
    fn table_col(
        &mut self,
        name: &str,
        col_type: ColType,
        len: u32,
        attr: ColAttr,
    ) -> std::ops::ControlFlow<()> {
        self.0.push(format!("col {name} {col_type:?} {len} {}", attr.bits()));
        std::ops::ControlFlow::Continue(())
    }
    fn index(
        &mut self,
        name: &str,
        clustered: bool,
        unique: bool,
        n_cols: usize,
    ) -> std::ops::ControlFlow<()> {
        self.0.push(format!("index {name} {clustered} {unique} {n_cols}"));
        std::ops::ControlFlow::Continue(())
    }
    fn index_col(
        &mut self,
        name: &str,
        prefix_len: u32,
    ) -> std::ops::ControlFlow<()> {
        self.0.push(format!("icol {name} {prefix_len}"));
        std::ops::ControlFlow::Continue(())
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transactions_and_ddl(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), format).await.unwrap();
    e.database_create("db").await.unwrap();
    assert!(dir.path().join("db").is_dir());

    // Schema latches.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    assert_eq!(trx.state(), TrxState::Active);
    assert_eq!(trx.schema_unlock().await.unwrap_err(), DbErr::SchemaNotLocked);
    trx.schema_lock_shared().await.unwrap();
    assert!(trx.schema_lock_is_shared());
    assert_eq!(
        trx.schema_lock_exclusive().await.unwrap_err(),
        DbErr::SchemaNotLocked
    );
    trx.schema_unlock().await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.schema_lock_shared().await.unwrap();
    assert!(trx.schema_lock_is_exclusive());

    // Compressed B-trees are not created yet.
    let mut z = e.table_schema_create("db/z", TblFmt::Compressed, 4).unwrap();
    z.add_col("c1", ColType::Int, ColAttr::UNSIGNED, 0, 4).unwrap();
    assert_eq!(trx.table_create(&z).await.unwrap_err(), DbErr::Unsupported);

    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_col("c1", ColType::Int, ColAttr::UNSIGNED, 0, 4).unwrap();
    s.add_varchar_col("c2", 10).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("c1", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_c2").unwrap().add_col("c2", 4).unwrap();
    let id = trx.table_create(&s).await.unwrap();
    assert_eq!(
        trx.table_create(&s).await.unwrap_err(),
        DbErr::TableIsBeingUsed
    );
    let mut v = Collect(Vec::new());
    trx.table_schema_visit("db/t", &mut v).await.unwrap();
    assert_eq!(
        v.0,
        [
            "db/t Compact 0 5 2",
            "col c1 Int 4 2",
            "col c2 Varchar 10 0",
            "col DB_ROW_ID Sys 6 1",
            "col DB_TRX_ID Sys 6 1",
            "col DB_ROLL_PTR Sys 7 1",
            "index PRIMARY true true 1",
            "icol c1 0",
            "index by_c2 false false 1",
            "icol c2 4",
        ]
    );
    let mut names = Vec::new();
    trx.schema_tables_iterate(&mut |n| {
        names.push(n.to_owned());
        std::ops::ControlFlow::Continue(())
    })
    .await
    .unwrap();
    assert!(names.contains(&"db/t".to_owned()), "{names:?}");
    assert!(names.contains(&"SYS_FOREIGN".to_owned()), "{names:?}");
    trx.commit().await.unwrap();

    assert_eq!(e.table_get_id("db/t").await.unwrap(), id);
    assert_eq!(
        e.table_get_id("db/none").await.unwrap_err(),
        DbErr::TableNotFound
    );
    let ix = e.index_get_id("db/t", "by_c2").await.unwrap();
    assert_eq!(ix.0 >> 32, id.0);

    // Rename, drop the index, truncate; they survive a restart.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.table_rename("db/t", "db/u").await.unwrap();
    assert!(trx.schema_lock_is_exclusive());
    trx.index_drop(ix).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(
        e.table_get_id("db/t").await.unwrap_err(),
        DbErr::TableNotFound
    );
    let new_id = e.table_truncate("db/u").await.unwrap();
    assert_ne!(new_id, id);
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    let e = start(config_in(dir.path()), format).await.unwrap();
    assert_eq!(e.table_get_id("db/u").await.unwrap(), new_id);
    assert_eq!(
        e.index_get_id("db/u", "by_c2").await.unwrap_err(),
        DbErr::TableNotFound
    );
    // A rolled back create leaves no table behind after a restart.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s2 = TableSchema::new("db/v", TblFmt::Redundant, 0).unwrap();
    s2.add_u32_col("a").unwrap();
    trx.table_create(&s2).await.unwrap();
    trx.table_drop("db/u").await.unwrap();
    trx.commit().await.unwrap();
    e.database_drop("db").await.unwrap();
    assert_eq!(
        e.table_get_id("db/v").await.unwrap_err(),
        DbErr::TableNotFound
    );
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The insert buffer through the engine: a table whose secondary index
/// outgrows a small buffer pool buffers inserts into its leaves; they
/// survive a shutdown without the merge (`IB_SHUTDOWN_NO_IBUFMERGE_PURGE`)
/// and a restart, are merged when the leaves are read, and both trees
/// stay valid. Then a normal shutdown merges what is left.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ibuf_survives_restart(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
) {
    for &format in key_formats(pool) {
        ibuf_restart(pool, format).await;
    }
}

async fn ibuf_restart(pool: PoolImpl, format: KeyFormat) {
    const N: u32 = 12_000;
    // A permutation of 0..N: secondary keys arrive in random order.
    let key = |i: u32| (i.wrapping_mul(7919) % N, i);
    let pad = |k: u32| format!("{k:08}{}", "x".repeat(300));
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config_in(dir.path());
    cfg.set_int("buffer_pool_size", 5 << 20).unwrap();
    let start = |cfg: Config| {
        Engine::startup_with_key_format(
            cfg,
            Some("Barracuda"),
            Some(pool),
            format,
        )
    };
    let e = start(cfg.clone()).await.unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_varchar_col("v", 400).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    for chunk in (0..N).collect::<Vec<_>>().chunks(1000) {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        for &i in chunk {
            let (k, id) = key(i);
            row.clear();
            row.write_u32(0, id).unwrap();
            row.col_set_value(1, Some(pad(k).as_bytes())).unwrap();
            c.insert_row(&row).await.unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();
    }
    let buffered = e.srv().unwrap().ibuf.data().n_inserts;
    assert!(buffered > 0, "{pool:?}: nothing was buffered");
    e.shutdown(ShutdownMode::NoIbufmergePurge).await.unwrap();

    for mode in [ShutdownMode::Normal, ShutdownMode::Normal] {
        let e = start(cfg.clone()).await.unwrap();
        let srv = e.srv().unwrap().clone();
        // Every row, in secondary key order.
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut sec = c.open_index_using_name("by_v").await.unwrap();
        let mut t = sec.sec_read_tuple_create();
        let mut n = 0u32;
        let mut r = sec.first().await;
        while r.is_ok() {
            sec.read_row(&mut t).await.unwrap();
            // A secondary read tuple is filled by column number, as in
            // 1.0.6: `v` is column 1.
            let v = t.col_get_value(1).unwrap().unwrap();
            assert_eq!(&v[..8], format!("{n:08}").as_bytes(), "{pool:?}");
            n += 1;
            t.clear();
            r = sec.next().await;
        }
        assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
        assert_eq!(n, N, "{pool:?}");
        drop((sec, c));
        trx.commit().await.unwrap();
        let id = e.table_get_id("db/t").await.unwrap();
        let rt = srv.adapters.row_env().table(id.0).unwrap();
        for index in &rt.indexes {
            let mut io = srv.io.mtr().await.unwrap();
            crate::btr::btr0btr::btr_validate_index(&mut io, &index.def)
                .await
                .unwrap_or_else(|m| panic!("{pool:?}: {m}"));
        }
        e.shutdown(mode).await.unwrap();
    }
}

/// Records whose size is within a few bytes of the free space of a page
/// fit: the size the B-tree checks before an insert includes
/// `DB_ROLL_PTR` (allocated with the row, as `row_ins_alloc_sys_fields`
/// does), so it is the size of the record inserted.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inserts_that_nearly_fill_a_page(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
) {
    const N: u32 = 6000;
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), format).await.unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_varchar_col("k", 128).unwrap();
    s.add_col("b", ColType::Blob, ColAttr::NONE, 0, 0).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("k", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    for i in 0..N {
        let k = format!("{:06}", i.wrapping_mul(7919) % N);
        let b = vec![b'x'; 500 + (i as usize * 613) % 3500];
        row.clear();
        row.col_set_value(0, Some(k.as_bytes())).unwrap();
        row.col_set_value(1, Some(&b)).unwrap();
        c.insert_row(&row)
            .await
            .unwrap_or_else(|e| panic!("row {i}, blob {}: {e:?}", b.len()));
    }
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A key may be longer when normalised than the value is: one for which
/// two node pointers no longer fit on a page is an error, and the row is
/// not inserted. In the prefix page format, a node pointer has at most 3,072
/// bytes, so fewer columns are enough, and an index on the columns of the
/// other cases can't be created.
#[rstest]
#[case(KeyFormat::Typed, PageFormat::Plain, 6)]
#[case(KeyFormat::Normalized, PageFormat::Plain, 6)]
#[case(KeyFormat::Normalized, PageFormat::Prefix, 3)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_long_keys_are_rejected(
    #[case] format: KeyFormat,
    #[case] page: PageFormat,
    #[case] n_cols: usize,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), page, format).await;
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let schema = |name: &str, n_cols: usize| {
        let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
        for i in 0..=n_cols {
            let name = format!("c{i}");
            s.add_col(
                &name,
                ColType::VarcharAnycharset,
                ColAttr::NONE,
                0,
                700,
            )
            .unwrap();
            if i == 0 {
                s.add_index("PRIMARY").unwrap().set_clustered();
                s.index_mut("PRIMARY").unwrap().add_col("c0", 0).unwrap();
                s.add_index("all").unwrap();
            } else {
                s.index_mut("all").unwrap().add_col(&name, 0).unwrap();
            }
        }
        s
    };
    trx.table_create(&schema("db/t", n_cols)).await.unwrap();
    trx.commit().await.unwrap();
    if page == PageFormat::Prefix {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        let r = trx.table_create(&schema("db/six", 6)).await;
        assert_eq!(r.unwrap_err(), DbErr::TooBigRecord);
        trx.rollback().await.unwrap();
    }
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    // Text has room; every zero byte takes two in a normalised key.
    for (k, fill) in [(b"a", b'x'), (b"b", 0)] {
        let mut row = c.clust_read_tuple_create();
        row.col_set_value(0, Some(k)).unwrap();
        for i in 1..=n_cols {
            row.col_set_value(i, Some(&[fill; 700])).unwrap();
        }
        let r = c.insert_row(&row).await;
        if fill == 0 && format == KeyFormat::Normalized {
            assert_eq!(r.unwrap_err(), DbErr::TooBigRecord);
        } else {
            r.unwrap();
        }
    }
    let n = if format == KeyFormat::Normalized { 1 } else { 2 };
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(count_rows(&e, None).await, n);
    assert_eq!(count_rows(&e, Some("all")).await, n);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A long column is stored off-page and the restore field, which follows
/// it in the clustered record, is not; also after an update, a rollback and
/// a crash.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_field_after_an_off_page_column() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), KeyFormat::Normalized).await.unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_varchar_col("k", 400).unwrap();
    s.add_blob_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("k", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();

    let key = [&[b' '; 300][..], b"k", &[b' '; 90]].concat();
    let read = async |e: &Engine| {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.first().await.unwrap();
        let mut row = c.clust_read_tuple_create();
        c.read_row(&mut row).await.unwrap();
        assert_eq!(row.col_get_value(0).unwrap().unwrap(), key);
        let b = row.col_get_value(1).unwrap().unwrap();
        let r = (b[0], b.len());
        drop(c);
        trx.commit().await.unwrap();
        r
    };
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    row.col_set_value(0, Some(&key)).unwrap();
    row.col_set_value(1, Some(&[b'x'; 20_000])).unwrap();
    c.insert_row(&row).await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(read(&e).await, (b'x', 20_000));
    for (fill, commit) in [(b'y', false), (b'z', true)] {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        c.set_lock_mode(LckMode::X).await.unwrap();
        c.first().await.unwrap();
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await.unwrap();
        let mut new = c.clust_read_tuple_create();
        new.copy_from(&old).unwrap();
        new.col_set_value(1, Some(&[fill; 30_000])).unwrap();
        c.update_row(&old, &new).await.unwrap();
        drop(c);
        if commit {
            trx.commit().await.unwrap();
        } else {
            trx.rollback().await.unwrap();
            assert_eq!(read(&e).await, (b'x', 20_000));
        }
    }
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = start(config_in(dir.path()), KeyFormat::Normalized).await.unwrap();
    assert_eq!(read(&e).await, (b'z', 30_000));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Purge skips the undo records of a table truncated (or dropped) after
/// they were written, as 1.0.6 does for a table it no longer finds: a
/// normal shutdown, which purges everything, succeeds.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purge_after_truncate(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), format).await.unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_b").unwrap().add_col("b", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    for i in 0..200u32 {
        row.clear();
        row.write_u32(0, i).unwrap();
        row.write_u32(1, i % 7).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    // Delete them all: delete-mark undo records for purge.
    c.set_lock_mode(LckMode::X).await.unwrap();
    while c.first().await.is_ok() {
        c.delete_row().await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[test]
fn table_names_normalize_to_last_two_components() {
    assert_eq!(normalize_table_name("test/t1"), "test/t1");
    assert_eq!(normalize_table_name("x/test/t1"), "test/t1");
    assert_eq!(normalize_table_name("test\\t1"), "test/t1");
    assert_eq!(normalize_table_name("a\\b/c"), "b/c");
    assert_eq!(normalize_table_name("noslash"), "noslash");
    assert_eq!(normalize_table_name("/t1"), "/t1");
}

#[test]
fn file_format_by_name_or_id() {
    assert_eq!(file_format_id("antelope"), Some(0));
    assert_eq!(file_format_id("BARRACUDA"), Some(1));
    assert_eq!(file_format_id("1"), Some(1));
    assert_eq!(file_format_id("0"), Some(0));
    assert_eq!(file_format_id("2"), None);
    assert_eq!(file_format_id("1x"), None);
    assert_eq!(file_format_id(""), None);
    let mut c = Config::new();
    c.set("file_format", CfgValue::Text("barracuda".into())).unwrap();
    assert_eq!(
        c.get("file_format").unwrap(),
        CfgValue::Text("Barracuda".into())
    );
    c.set("file_format", CfgValue::Text("0".into())).unwrap();
    assert_eq!(
        c.get("file_format").unwrap(),
        CfgValue::Text("Antelope".into())
    );
}

/// Creates `db/t` (PRIMARY on `a`, `by_b` on `b`) with `n` rows.
async fn create_filled_table(e: &Engine, n: u32) {
    e.database_create("db").await.ok();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_b").unwrap().add_col("b", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    for i in 0..n {
        row.clear();
        row.write_u32(0, i).unwrap();
        row.write_u32(1, i % 13).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}

/// The number of rows of `db/t` through index `index`.
async fn count_rows(e: &Engine, index: Option<&str>) -> u32 {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut n = 0;
    {
        let c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut c = match index {
            Some(i) => c.open_index_using_name(i).await.unwrap(),
            None => c,
        };
        let mut r = c.first().await;
        while r.is_ok() {
            n += 1;
            r = c.next().await;
        }
        assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
    }
    trx.commit().await.unwrap();
    n
}

/// An index that DROP INDEX of 1.0.6, or of an older version, has renamed
/// with `TEMP_INDEX_PREFIX` before a crash, with its tree already `freed` or
/// not. `ddl_drop_all_temp_indexes` at the start drops it, and the table is
/// usable. 1.0.6 can't load a table with a freed tree and skips it; here such
/// rows are deleted from the system tables directly.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn temp_indexes_of_older_versions_are_dropped(
    #[values(true, false)] freed: bool,
) {
    use crate::dict::{
        dict0crea::{DictTrx, SysTableWriter, key_of},
        dict0mem::DictName,
        dict0rec::{SysCols, SysIndexesRow},
    };
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
        .await
        .unwrap();
    create_filled_table(&e, 300).await;
    let srv = e.srv().unwrap().clone();
    let t = srv.dict.table_check_if_in_cache(b"db/t").unwrap();
    let si = srv.dict.table_check_if_in_cache(b"SYS_INDEXES").unwrap();
    let mut row = SysIndexesRow::from_index(t.id, &t.indexes[1]);
    row.n_fields = 1;
    row.page_no = t.indexes[1].page;
    row.name = DictName::from(b"\xffby_b".to_vec());
    let store = &*srv.adapters;
    let trx = store.new_dict_trx().await.unwrap();
    let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
    let rec = row.to_rec(sc);
    store.update(trx.id(), &si, &key_of(&si, &rec), rec).await.unwrap();
    trx.commit().await.unwrap();
    if freed {
        store.drop_index_tree(store.btr(), &si, &row).await.unwrap();
    }
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(trx);

    for _ in 0..2 {
        let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
            .await
            .unwrap();
        assert_eq!(
            e.index_get_id("db/t", "by_b").await.unwrap_err().code(),
            DbErr::TableNotFound
        );
        assert_eq!(count_rows(&e, None).await, 300);
        let srv = e.srv().unwrap().clone();
        let t = srv.dict.table_check_if_in_cache(b"db/t").unwrap();
        assert_eq!(t.indexes.len(), 1);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

static HOOK_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// `pre_rollback_hook` runs once at each startup, before the recovered
/// transactions are rolled back (`recv_recovery_rollback_active`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_rollback_hook_runs_at_startup() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_callback(
        "pre_rollback_hook",
        Some(|| {
            HOOK_CALLS.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .unwrap();
    let e = Engine::startup(c.clone(), Some("Barracuda")).await.unwrap();
    // A new database runs no recovery and no hook.
    assert_eq!(HOOK_CALLS.load(Ordering::SeqCst), 0);
    create_filled_table(&e, 10).await;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    assert_eq!(HOOK_CALLS.load(Ordering::SeqCst), 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// DROP TABLE waits for a transaction that has read rows with X locks, and
/// doesn't take its locks away as 1.0.6 does (`lock_remove_all_on_table`).
/// After the drop there is no lock left, so that a new table whose tree reuses
/// the freed pages of the system tablespace is not blocked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drop_waits_for_the_locks_of_others() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config_in(dir.path());
    cfg.set_int("lock_wait_timeout", 1).unwrap();
    let e = Engine::startup(cfg, Some("Barracuda")).await.unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
    e.database_create("db").await.unwrap();
    let srv = e.srv().unwrap().clone();
    let schema = |name: &str| {
        let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
        s.add_u32_col("a").unwrap();
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
        s
    };
    let insert = |name: &'static str, e: Engine| async move {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table(name, Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        for i in [1u32, 2, 3] {
            row.clear();
            row.write_u32(0, i).unwrap();
            c.insert_row(&row).await?;
        }
        drop(c);
        trx.commit().await
    };
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let t1 = trx.table_create(&schema("db/t1")).await.unwrap();
    trx.commit().await.unwrap();
    insert("db/t1", e.clone()).await.unwrap();

    // Trx A locks every row of t1 (and the supremum) and stays active.
    let a = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t1", Some(&a)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    let mut n = 0;
    let mut r = c.first().await;
    while r.is_ok() {
        n += 1;
        r = c.next().await;
    }
    assert_eq!(n, 3);
    drop(c);
    assert!(!srv.lock_sys.table_locks(t1.0).is_empty());

    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let r = trx.table_drop("db/t1").await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    trx.rollback().await.unwrap();
    assert!(!srv.lock_sys.table_locks(t1.0).is_empty(), "trx A keeps them");
    a.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/t1").await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(srv.lock_sys.n_locks(), 0);

    // A new table in the freed pages takes rows at the same places.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema("db/t2")).await.unwrap();
    trx.commit().await.unwrap();
    insert("db/t2", e.clone()).await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `file_format` holds `srv_file_format`: a name (any case) or an id is
/// accepted and read back as the name (`ib_cfg_var_get_file_format`);
/// `ib_startup` with a format sets it, without one resets it to
/// Antelope (1.0.6 sets `srv_file_format` to 0 for a NULL format).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_format_setting_is_srv_file_format() {
    let text = |c: &Config| match c.get("file_format").unwrap() {
        CfgValue::Text(t) => t,
        v => panic!("{v:?}"),
    };
    let mut c = Config::new();
    assert_eq!(text(&c), "Antelope");
    c.set_text("file_format", "barracuda").unwrap();
    assert_eq!(text(&c), "Barracuda");
    c.set_text("file_format", "0").unwrap();
    assert_eq!(text(&c), "Antelope");
    c.set_text("file_format", "1").unwrap();
    assert_eq!(text(&c), "Barracuda");
    for bad in ["2", "", "Cheetah", "-1"] {
        assert_eq!(
            c.set_text("file_format", bad).unwrap_err().code(),
            DbErr::InvalidInput,
            "{bad}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_text("file_format", "1").unwrap();
    let e = Engine::startup(c.clone(), None).await.unwrap();
    assert_eq!(
        e.cfg_get("file_format").unwrap(),
        CfgValue::Text("Antelope".into())
    );
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = Engine::startup(c.clone(), Some("1")).await.unwrap();
    assert_eq!(
        e.cfg_get("file_format").unwrap(),
        CfgValue::Text("Barracuda".into())
    );
    let srv = e.srv().unwrap().clone();
    assert_eq!(
        srv.vars.file_format.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    e.cfg_set("file_format", CfgValue::Text("antelope".into())).unwrap();
    assert_eq!(
        srv.vars.file_format.load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = Engine::startup(c, Some("0")).await.unwrap();
    assert_eq!(
        e.cfg_get("file_format").unwrap(),
        CfgValue::Text("Antelope".into())
    );
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Stamps the system tablespace with file format `id`.
async fn stamp_file_format(srv: &crate::srv::srv0engine::Srv, id: u32) {
    let write = srv
        .io
        .step(|m| crate::trx::trx0sys::trx_sys_file_format_max_write(m, id));
    write.await.unwrap();
}

/// `trx_sys_file_format_max_check`: a system tablespace with an unknown
/// file format number is refused (`DB_ERROR`): 4, or 25 and 26, which builds
/// had before the prefix and the truncated page format were finished. The same
/// happens to number 3 in versions that only know the prefix format.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newer_file_format_is_refused(
    #[values(
        (2, None),
        (3, None),
        (4, Some(DbErr::Error)),
        (25, Some(DbErr::Error)),
        (26, Some(DbErr::Error)),
    )]
    (id, refused): (u32, Option<DbErr>),
) {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
        .await
        .unwrap();
    stamp_file_format(e.srv().unwrap(), id).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let r = Engine::startup(config_in(dir.path()), Some("Barracuda")).await;
    assert_eq!(r.err().map(|e| e.code()), refused);
}

/// A database in a newer file format is refused before anything in its files
/// changes, although it has log to recover and a new data file is configured.
/// The number is on the page, or the page is torn, and the number is in its
/// copy in the doublewrite buffer or on what is left of it. The copy can also
/// be an old one without the number.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newer_file_format_is_refused_before_recovery(
    #[values("intact", "torn, with a copy", "torn, with an old copy", "torn")]
    page5: &str,
) {
    use crate::buf::buf0checksum::buf_flush_init_for_writing;
    const PAGE: usize = crate::innodb::innodb0types::UNIV_PAGE_SIZE;
    let dir = tempfile::tempdir().unwrap();
    // Creating a table in the other format would write a lower number.
    let plain = PageFormat::Plain;
    let e = start_with(dir.path(), plain, KeyFormat::default()).await;
    let srv = e.srv().unwrap().clone();
    stamp_file_format(&srv, 4).await;
    srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await.unwrap();
    let checkpoint = srv.log.get_lsn();
    create_ab(&e, "db/a", 100).await;
    assert!(srv.log.get_lsn() > checkpoint);
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();

    let ibdata = dir.path().join("ibdata1");
    let mut data = std::fs::read(&ibdata).unwrap();
    let home = 5 * PAGE..6 * PAGE;
    match page5 {
        "torn, with a copy" => {
            data.copy_within(home.clone(), 64 * PAGE);
            // The last sector, with the number, is an old one.
            data[home.end - 16..home.end].fill(0);
        }
        "torn, with an old copy" => {
            let mut copy: [u8; PAGE] = data[home.clone()].try_into().unwrap();
            copy[PAGE - 16..PAGE - 8].fill(0);
            buf_flush_init_for_writing(&mut copy, 5000, true);
            data[64 * PAGE..65 * PAGE].copy_from_slice(&copy);
            data[home.start + 16..home.start + 24].fill(0);
        }
        "torn" => {
            data[64 * PAGE..192 * PAGE].fill(0);
            // The first sector is an old one: the LSN.
            data[home.start + 16..home.start + 24].fill(0);
        }
        _ => {}
    }
    std::fs::write(&ibdata, data).unwrap();

    let before = files_in(dir.path());
    assert!(before.len() >= 4);
    let mut config = config_in(dir.path());
    let files = "ibdata1:10M;ibdata2:10M:autoextend";
    config.set_text("data_file_path", files).unwrap();
    for config in [config_in(dir.path()), config] {
        let r = Engine::startup(config, None).await;
        assert_eq!(r.err().map(|e| e.code()), Some(DbErr::Error));
        // (`assert_eq` would print the files.)
        assert!(files_in(dir.path()) == before, "a file has changed");
    }
}

/// The contents of all files in `dir`.
fn files_in(
    dir: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_in(&path));
        } else {
            files.insert(path.clone(), std::fs::read(path).unwrap());
        }
    }
    files
}

/// A newer number that is only in the log is refused too, after recovery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newer_file_format_in_the_log_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    stamp_file_format(e.srv().unwrap(), 4).await;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    for _ in 0..2 {
        let r = Engine::startup(config_in(dir.path()), None).await;
        assert_eq!(r.err().map(|e| e.code()), Some(DbErr::Error));
    }
}

/// The `ib_cfg` variables that reach the engine: their startup values
/// (`flush_method`, the inverted `adaptive_hash_index`, ...) and, for
/// the ones settable at any time, `ib_cfg_set` on the running engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cfg_variables_reach_the_engine() {
    use std::sync::atomic::Ordering::Relaxed;

    use crate::srv::FlushMethod;
    for method in ["nosync", "O_DSYNC", "O_DIRECT", "littlesync"] {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config_in(dir.path());
        c.set_text("flush_method", method).unwrap();
        c.set_bool_off("print_verbose_log").unwrap();
        c.set_bool_on("status_file").unwrap();
        c.set_int("stats_sample_pages", 20).unwrap();
        c.set_int("sync_spin_loops", 7).unwrap();
        c.set_bool_off("adaptive_flushing").unwrap();
        c.set_bool_on("adaptive_hash_index").unwrap();
        let e = Engine::startup(c, None).await.unwrap();
        let srv = e.srv().unwrap().clone();
        assert_eq!(srv.cfg.flush_method, FlushMethod::parse(method).unwrap());
        assert_eq!(srv.log.flush_method(), srv.cfg.flush_method);
        assert!(!srv.cfg.adaptive_flushing);
        // 1.0.6: setting adaptive_hash_index disables the index.
        assert!(!srv.cfg.btr_search_enabled);
        let v = &srv.vars;
        assert!(!v.print_verbose_log.load(Relaxed));
        assert!(v.status_file.load(Relaxed));
        assert_eq!(v.stats_sample_pages.load(Relaxed), 20);
        assert_eq!(v.sync_spin_loops.load(Relaxed), 7);
        // A commit with the method works, and the data survive a restart.
        create_filled_table(&e, 50).await;
        assert_eq!(count_rows(&e, None).await, 50);
        // Settable at any time: the live value follows.
        e.cfg_set("print_verbose_log", CfgValue::Bool(true)).unwrap();
        e.cfg_set("status_file", CfgValue::Bool(false)).unwrap();
        e.cfg_set("stats_sample_pages", CfgValue::Ulint(3)).unwrap();
        e.cfg_set("sync_spin_loops", CfgValue::Ulong(9)).unwrap();
        assert!(v.print_verbose_log.load(Relaxed));
        assert!(!v.status_file.load(Relaxed));
        assert_eq!(v.stats_sample_pages.load(Relaxed), 3);
        assert_eq!(v.sync_spin_loops.load(Relaxed), 9);
        for ro in ["flush_method", "adaptive_flushing", "adaptive_hash_index"]
        {
            let val = e.cfg_get(ro).unwrap();
            assert_eq!(e.cfg_set(ro, val).unwrap_err(), DbErr::Readonly);
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        let mut c = config_in(dir.path());
        c.set_text("flush_method", method).unwrap();
        let e = Engine::startup(c, None).await.unwrap();
        assert_eq!(count_rows(&e, None).await, 50);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// `lru_old_blocks_pct` and `lru_block_access_recency` reach the pool of a
/// running engine. (The tests of the pools look at what they do there.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lru_settings_reach_the_running_pool() {
    use crate::buf::pool::{BufPool, BufferPool};
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_int("buffer_pool_size", 16 << 20).unwrap();
    let pool = Some(PoolImpl::Hash);
    let e = Engine::startup_with_pool(c, None, pool).await.unwrap();
    let srv = e.srv().unwrap().clone();
    // More pages than the pool has.
    create_filled_table(&e, 1).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/wide", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_col("b", ColType::Varbinary, ColAttr::NONE, 0, 7000).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/wide", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    for i in 0..3000 {
        row.clear();
        row.write_u32(0, i).unwrap();
        row.col_set_value(1, Some(&[7; 7000])).unwrap();
        c.insert_row(&row).await.unwrap();
    }

    let BufPool::Hash(pool) = &srv.stack.pool else { panic!("not hash") };
    for pct in [90, 10] {
        e.cfg_set("lru_old_blocks_pct", CfgValue::Ulint(pct)).unwrap();
        let l = pool.debug_lru();
        let old = l.iter().filter(|(_, old)| *old).count() * 100 / l.len();
        assert!(old.abs_diff(pct as usize) <= 4, "{old} % for {pct}");
    }
    let too_early = || srv.stack.pool.stats().pages_not_made_young;
    assert_eq!(too_early(), 0);
    let recency = CfgValue::Ulint(600_000);
    e.cfg_set("lru_block_access_recency", recency).unwrap();
    c.first().await.unwrap();
    while c.next().await.is_ok() {}
    assert!(too_early() > 0);
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `row_merge_is_index_usable`: an index created after a transaction's
/// read view was opened cannot serve that transaction's reads
/// (`DB_MISSING_HISTORY`, as 1.0.6 `row_search_for_client`); a
/// transaction with a newer view, or none yet, can use it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn index_created_after_read_view_is_missing_history(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), format).await.unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    {
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        for i in 0..5u32 {
            row.clear();
            row.write_u32(0, i).unwrap();
            row.write_u32(1, 10 - i).unwrap();
            c.insert_row(&row).await.unwrap();
        }
    }
    trx.commit().await.unwrap();

    // A's read view predates the index.
    let a = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let ca = e.open_table("db/t", Some(&a)).await.unwrap();
    let ddl = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    ddl.schema_lock_exclusive().await.unwrap();
    let mut idx = ddl.index_schema_create("by_b", "db/t").await.unwrap();
    idx.add_col("b", 0).unwrap();
    ddl.index_create(&idx).await.unwrap();
    ddl.commit().await.unwrap();

    let ca2 = e.open_table("db/t", Some(&a)).await.unwrap();
    let mut ia = ca2.open_index_using_name("by_b").await.unwrap();
    assert_eq!(ia.first().await.unwrap_err().code(), DbErr::MissingHistory);
    // The clustered index is still usable.
    let mut ca = ca;
    ca.first().await.unwrap();
    drop((ia, ca, ca2));
    a.commit().await.unwrap();

    // A transaction that starts after the index was created.
    let b = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let b2 = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    {
        let c = e.open_table("db/t", Some(&b)).await.unwrap();
        let mut i = c.open_index_using_name("by_b").await.unwrap();
        i.first().await.unwrap();
        // Reset and attached to a new transaction: usable again.
        i.reset().await.unwrap();
        i.attach_trx(&b2).unwrap();
        i.first().await.unwrap();
    }
    b2.commit().await.unwrap();
    b.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `dict_check_tablespaces_and_store_max_id`: new space ids start above
/// every space id in SYS_TABLES, also that of a table that cannot be
/// loaded and whose `.ibd` file is gone (before, such a table's id was
/// handed out again).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_ids_start_above_sys_tables() {
    use crate::dict::{
        dict0boot::SYS_INDEXES, dict0crea::SysTableWriter, dict0mem::FIL_NULL,
    };
    let dir = tempfile::tempdir().unwrap();
    let schema = |name: &str| {
        let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
        s.add_u32_col("a").unwrap();
        {
            let mut pk = s.add_index("PRIMARY").unwrap();
            pk.add_col("a", 0).unwrap();
            pk.set_clustered();
        }
        s
    };
    let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
        .await
        .unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema("db/t1")).await.unwrap();
    trx.commit().await.unwrap();
    let srv = e.srv().unwrap().clone();
    let t1 = srv.dict.table_check_if_in_cache(b"db/t1").unwrap();
    let space = t1.space;
    // Make db/t1 unloadable (its root freed) and remove its file.
    let si = srv.dict.table_check_if_in_cache(SYS_INDEXES.as_bytes()).unwrap();
    srv.adapters
        .write_index_page_no(&si, t1.id, t1.indexes[0].id, FIL_NULL)
        .await
        .unwrap();
    drop((t1, si, srv));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    std::fs::remove_file(dir.path().join("db/t1.ibd")).unwrap();

    let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
        .await
        .unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema("db/t2")).await.unwrap();
    trx.commit().await.unwrap();
    let srv = e.srv().unwrap().clone();
    let t2 = srv.dict.table_check_if_in_cache(b"db/t2").unwrap();
    assert!(t2.space > space, "{} reuses {space}", t2.space);
    drop((t2, srv));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The doublewrite buffer has a copy of a page that is older than the last
/// checkpoint, because the engine has run without the buffer since. If the
/// page is torn, the start is refused. Before, it took the old copy, and the
/// changes up to the checkpoint were gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_copy_replaces_no_torn_page() {
    const PAGE: usize = 16384;
    // The root of the clustered index, with all rows.
    const ROOT: usize = 3;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config_in(dir.path());
    let page_of = |file: &str, n: usize| {
        let f = std::fs::read(dir.path().join(file)).unwrap();
        f[n * PAGE..][..PAGE].to_vec()
    };
    let e = Engine::startup(cfg.clone(), None).await.unwrap();
    create_filled_table(&e, 10).await;
    set_v_of(&e, 1, 101).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let old = page_of("db/t.ibd", ROOT);

    cfg.set_bool_off("doublewrite").unwrap();
    let e = Engine::startup(cfg.clone(), None).await.unwrap();
    set_v_of(&e, 2, 102).await;
    let srv = e.srv().unwrap().clone();
    let pool = &srv.stack.pool;
    srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
    drop(srv);
    // The page would be written again now, and that write is torn.
    set_v_of(&e, 3, 103).await;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    // (After the header.)
    let copies = (64..192).map(|n| page_of("ibdata1", n));
    assert!(copies.into_iter().any(|p| p[38..] == old[38..]), "no copy");
    let path = dir.path().join("db/t.ibd");
    let mut file = std::fs::read(&path).unwrap();
    file[ROOT * PAGE + PAGE / 2..][..PAGE / 2].fill(7);
    std::fs::write(&path, file).unwrap();

    cfg.set_bool_on("doublewrite").unwrap();
    let r = Engine::startup(cfg, None).await;
    assert_eq!(r.err().map(|e| e.code()), Some(DbErr::Corruption));
}

/// Without a redo log nothing can repair the files, so a start after a crash
/// says so, with and without a log. Before, it looked at the LSN that the last
/// good shutdown had written into the files.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_without_a_redo_log_is_noticed(
    #[values(true, false)] new_database: bool,
    #[values(true, false)] flush_fails: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_in(dir.path());
    let io = CrashIo::new();
    let without_log = async || {
        let io = Some(io.backend());
        let cfg = cfg.clone();
        Engine::startup_impl(cfg, None, None, Some(false), None, io).await
    };
    if !new_database {
        let e = without_log().await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    let e = without_log().await.unwrap();
    create_filled_table(&e, 100).await;
    if flush_fails {
        io.fail_data(true);
        e.shutdown(ShutdownMode::Normal).await.unwrap_err();
        io.fail_data(false);
    } else {
        // Writes only the log, and there is none.
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    }
    for _ in 0..2 {
        assert!(without_log().await.is_err());
        assert!(Engine::startup(cfg.clone(), None).await.is_err());
    }
    let mut forced = cfg.clone();
    forced.set_int("force_recovery", 6).unwrap();
    let e = Engine::startup(forced, None).await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A database can be used with and without a redo log in turn. After work
/// with the log, a start without it recovers from a crash too, and the log
/// goes on after the changes that it doesn't have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_redo_log_is_turned_off_and_on() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_in(dir.path());
    let start = async |redo| {
        let cfg = cfg.clone();
        Engine::startup_impl(cfg, None, None, Some(redo), None, None)
            .await
            .unwrap()
    };
    let check = async |e: &Engine, n| {
        assert_eq!(count_rows(e, None).await, n);
        assert_eq!(count_rows(e, Some("by_b")).await, n);
    };
    let insert = async |e: &Engine, ids: std::ops::Range<u32>| {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        for i in ids {
            row.clear();
            row.write_u32(0, i).unwrap();
            row.write_u32(1, i % 13).unwrap();
            c.insert_row(&row).await.unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();
    };
    let e = start(true).await;
    create_filled_table(&e, 1000).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let mut n = 1000;
    for _ in 0..2 {
        // Many changes without a log, so the pages are far ahead of it.
        let e = start(false).await;
        check(&e, n).await;
        insert(&e, n..n + 3000).await;
        n += 3000;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        // The next changes are only in the log.
        for redo in [true, false] {
            let e = start(true).await;
            check(&e, n).await;
            insert(&e, n..n + 10).await;
            n += 10;
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            let e = start(redo).await;
            check(&e, n).await;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        }
    }
}

/// No-WAL mode: with redo logging off, a coordinated shutdown persists
/// every committed row, and a restart reads it all back without running
/// recovery (there is no redo to apply).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_survives_restart_with_redo_log_off() {
    const N: u32 = 4_000;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_in(dir.path());

    // First run: create a table with a secondary index, insert N rows in
    // batched transactions, commit, and shut down cleanly.
    let e =
        Engine::startup_no_redo(cfg.clone(), Some("Barracuda")).await.unwrap();
    assert!(
        !e.srv().unwrap().cfg.redo_log,
        "redo logging should be off in this engine"
    );
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_varchar_col("v", 64).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    for chunk in (0..N).collect::<Vec<_>>().chunks(1000) {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        for &i in chunk {
            row.clear();
            row.write_u32(0, i).unwrap();
            row.col_set_value(1, Some(format!("v{i:06}").as_bytes())).unwrap();
            c.insert_row(&row).await.unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    // Second run (still no redo): reopen the same directory. No recovery
    // runs; a full clustered scan returns every committed row in order.
    let e = Engine::startup_no_redo(cfg, Some("Barracuda")).await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut t = c.clust_read_tuple_create();
    let mut n = 0u32;
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut t).await.unwrap();
        let v = t.col_get_value(1).unwrap().unwrap();
        assert_eq!(v, format!("v{n:06}").as_bytes(), "row {n} after restart");
        n += 1;
        t.clear();
        r = c.next().await;
    }
    assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
    assert_eq!(n, N, "every committed row survived the restart");
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Sets `v` of row 0 of `db/t` in a transaction of its own.
async fn set_v(e: &Engine, v: u32) {
    set_v_of(e, 0, v).await;
}

async fn set_v_of(e: &Engine, id: u32, v: u32) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, id).unwrap();
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await.unwrap();
    let mut new = c.clust_read_tuple_create();
    new.write_u32(0, id).unwrap();
    new.write_u32(1, v).unwrap();
    c.update_row(&old, &new).await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
}

/// LSN-keyed MVCC trim: it reclaims undo history committed below the LSN,
/// but never history that an open read view still needs — that reader's
/// consistent read keeps working (no `DB_MISSING_HISTORY`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trim_below_lsn_is_reader_safe_and_reclaims() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
        .await
        .unwrap();
    e.database_create("db").await.unwrap();
    // CREATE TABLE t(id INT UNSIGNED PRIMARY KEY, v INT UNSIGNED); one row.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_u32_col("v").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, 0).unwrap();
        row.write_u32(1, 0).unwrap();
        c.insert_row(&row).await.unwrap();
        drop(c);
        trx.commit().await.unwrap();
    }
    let srv = e.srv().unwrap().clone();

    // An old repeatable-read reader whose view predates the updates below,
    // so its consistent read must keep returning the original value.
    let r_trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut r_cur = e.open_table("db/t", Some(&r_trx)).await.unwrap();
    let v0: Vec<u8> = {
        let mut key = r_cur.clust_search_tuple_create();
        key.write_u32(0, 0).unwrap();
        r_cur.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        let mut t = r_cur.clust_read_tuple_create();
        r_cur.read_row(&mut t).await.unwrap();
        t.col_get_value(1).unwrap().unwrap().to_vec()
    };

    // K update transactions on row 0 -> K update-undo logs, all newer than
    // the reader's view.
    const K: u32 = 8;
    for v in 1..=K {
        set_v(&e, v).await;
    }
    let before = srv.trx_sys.history_len();
    assert!(before >= K as u64, "history should hold the updates: {before}");

    // Trim up to the current LSN. The updates are newer than the open
    // reader's view, so the reader-safe clamp reclaims none of them, and
    // the reader's consistent read still returns v = 0.
    let lsn = srv.log.get_lsn();
    srv.trim_mvcc_below_lsn(lsn).await.unwrap();
    assert_eq!(
        srv.trx_sys.history_len(),
        before,
        "trim must not reclaim history an open reader still needs"
    );
    {
        let mut key = r_cur.clust_search_tuple_create();
        key.write_u32(0, 0).unwrap();
        r_cur.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        let mut t = r_cur.clust_read_tuple_create();
        r_cur.read_row(&mut t).await.unwrap();
        assert_eq!(
            t.col_get_value(1).unwrap().unwrap(),
            v0.as_slice(),
            "reader's consistent read is unchanged after the trim"
        );
    }

    // A newer reader and one more update: purge has to stop before the log
    // of this update, whether it is the trim or the background purge. (With
    // no log left to stop at, the purged logs stay in the history list
    // until the next commit, as in 1.0.6.)
    let r2 = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c2 = e.open_table("db/t", Some(&r2)).await.unwrap();
    c2.first().await.unwrap();
    set_v(&e, K + 1).await;

    // Close the old reader: the K logs are now reclaimable.
    drop(r_cur);
    r_trx.commit().await.unwrap();
    srv.trim_mvcc_below_lsn(srv.log.get_lsn()).await.unwrap();
    let after = srv.trx_sys.history_len();
    assert_eq!(after, 1, "only the log the newer reader needs is left");
    drop(c2);
    r2.commit().await.unwrap();

    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `db/t` with the columns `a` (the key) and `b`, the rows (0, 0) to (4, 4)
/// and no index on `b`.
async fn table_without_index(e: &Engine) {
    e.database_create("db").await.ok();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    for i in 0..5 {
        insert_ab(e, &trx, i, i).await;
    }
    trx.commit().await.unwrap();
}

async fn insert_ab(e: &Engine, trx: &Trx, a: u32, b: u32) {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    row.write_u32(0, a).unwrap();
    row.write_u32(1, b).unwrap();
    c.insert_row(&row).await.unwrap();
}

async fn create_by_b(e: &Engine) {
    let ddl = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    ddl.schema_lock_exclusive().await.unwrap();
    let mut idx = ddl.index_schema_create("by_b", "db/t").await.unwrap();
    idx.add_col("b", 0).unwrap();
    ddl.index_create(&idx).await.unwrap();
    ddl.commit().await.unwrap();
}

/// The values of `b` in the order of the index `by_b`.
async fn by_b(e: &Engine) -> Vec<u32> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut found = Vec::new();
    {
        let c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut c = c.open_index_using_name("by_b").await.unwrap();
        c.set_cluster_access();
        let mut row = c.clust_read_tuple_create();
        let mut r = c.first().await;
        while r.is_ok() {
            c.read_row(&mut row).await.unwrap();
            found.push(row.read_u32(1).unwrap().unwrap());
            r = c.next().await;
        }
    }
    trx.commit().await.unwrap();
    found
}

/// A released savepoint is gone, and the later ones are still there.
#[tokio::test]
async fn savepoints_can_be_released() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    table_without_index(&e).await;
    create_by_b(&e).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    for i in 10..13 {
        trx.savepoint_take(&[b's', i as u8]).await.unwrap();
        insert_ab(&e, &trx, i, i).await;
    }
    trx.savepoint_release(b"s\x0a").await.unwrap();
    let gone = Err(DbErr::NoSavepoint.into());
    assert_eq!(trx.savepoint_release(b"s\x0a").await, gone);
    assert_eq!(trx.savepoint_rollback(Some(b"s\x0a")).await, gone);
    trx.savepoint_rollback(Some(b"s\x0b")).await.unwrap();
    // It was after that one.
    assert_eq!(trx.savepoint_release(b"s\x0c").await, gone);
    trx.commit().await.unwrap();
    let found = by_b(&e).await;
    assert!(found.contains(&10) && !found.contains(&11), "{found:?}");
    assert!(!found.contains(&12), "{found:?}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The victim of a deadlock can start again with the same handle, at another
/// isolation level, and what it did before is undone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deadlock_victim_starts_again() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    table_without_index(&e).await;
    create_by_b(&e).await;
    let insert = async |trx: &Trx, a: u32| {
        let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, a).unwrap();
        row.write_u32(1, a).unwrap();
        c.insert_row(&row).await
    };
    let one = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let two = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    assert_eq!(
        one.start(TrxLevel::ReadCommitted).await.unwrap_err(),
        DbErr::Error
    );
    insert(&one, 20).await.unwrap();
    insert(&two, 21).await.unwrap();
    let (a, b) = tokio::join!(insert(&one, 21), insert(&two, 20));
    let victim = if a.is_err() { &one } else { &two };
    assert_eq!(a.and(b).unwrap_err(), DbErr::Deadlock);
    assert_eq!(victim.state(), TrxState::NotStarted);
    victim.start(TrxLevel::ReadCommitted).await.unwrap();
    assert_eq!(victim.state(), TrxState::Active);
    assert_eq!(victim.level(), TrxLevel::ReadCommitted);
    insert(victim, 22).await.unwrap();
    one.commit().await.unwrap();
    two.commit().await.unwrap();
    let found = by_b(&e).await;
    assert!(found.ends_with(&[20, 21, 22]), "{found:?}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `ib_cursor_truncate` needs the schema latch, and gives the table a new id.
#[tokio::test]
async fn a_cursor_truncates_its_table() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    table_without_index(&e).await;
    create_by_b(&e).await;
    let old = e.table_get_id("db/t").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    assert_eq!(c.truncate().await.unwrap_err(), DbErr::SchemaNotLocked);
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::X).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let new = c.truncate().await.unwrap();
    trx.commit().await.unwrap();
    assert_ne!(new, old);
    assert_eq!(e.table_get_id("db/t").await.unwrap(), new);
    assert!(by_b(&e).await.is_empty());
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    insert_ab(&e, &trx, 1, 5).await;
    trx.commit().await.unwrap();
    assert_eq!(by_b(&e).await, [5]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// *Transactions T-C20:* all undo slots are in use. The next transaction gets
/// an error, has changed nothing, and can go on when a slot is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_undo_slot_is_free() {
    use crate::trx::trx0rseg::TRX_RSEG_N_SLOTS;
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    super::api0eng::settings_from_env(&mut c).unwrap();
    let mut s = super::api0eng::srv_startup(&c, 1).unwrap();
    s.cfg.rollback_segments = 1;
    let srv = Some(crate::srv::Srv::startup(s).await.unwrap());
    let config = parking_lot::Mutex::new(c).into();
    let inner = Arc::new(super::api0eng::EngineInner { config, srv });
    let e = Engine { inner };
    table_without_index(&e).await;
    create_by_b(&e).await;
    let before = by_b(&e).await;
    let insert = async |trx: &Trx, a: u32| {
        let mut c = e.open_table("db/t", Some(trx)).await?;
        c.lock(LckMode::Ix).await?;
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, a)?;
        row.write_u32(1, a)?;
        c.insert_row(&row).await
    };
    let mut open = Vec::new();
    let id = |i: usize| 1000 + i as u32;
    for i in 0..TRX_RSEG_N_SLOTS {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        insert(&trx, id(i)).await.unwrap();
        open.push(trx);
    }
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let last = id(TRX_RSEG_N_SLOTS);
    for _ in 0..2 {
        let err = insert(&trx, last).await.unwrap_err();
        assert_eq!(err, DbErr::TooManyConcurrentTrxs);
    }
    open.pop().unwrap().commit().await.unwrap();
    insert(&trx, last).await.unwrap();
    trx.commit().await.unwrap();
    for trx in open {
        trx.rollback().await.unwrap();
    }
    let found = by_b(&e).await;
    assert_eq!(found[..before.len()], before);
    assert_eq!(found[before.len()..], [last - 1, last]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Writes through a cursor that was opened before the index was created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_cursor_maintains_a_new_index() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    table_without_index(&e).await;
    let trx = e.trx_begin(TrxLevel::ReadCommitted).await.unwrap();
    {
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.first().await.unwrap();
        create_by_b(&e).await;
        c.lock(LckMode::Ix).await.unwrap();
        c.set_lock_mode(LckMode::X).await.unwrap();
        c.first().await.unwrap();
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await.unwrap();
        let mut new = c.clust_read_tuple_create();
        new.write_u32(0, 0).unwrap();
        new.write_u32(1, 77).unwrap();
        c.update_row(&old, &new).await.unwrap();
        c.next().await.unwrap();
        c.delete_row().await.unwrap();
        new.write_u32(0, 9).unwrap();
        new.write_u32(1, 9).unwrap();
        c.insert_row(&new).await.unwrap();
    }
    trx.commit().await.unwrap();
    assert_eq!(by_b(&e).await, [2, 3, 4, 9, 77]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// An insert that waits for a table lock behind the creation of an index.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_insert_maintains_a_new_index() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    table_without_index(&e).await;
    let locks = e.srv().unwrap().trx_sys.lock_sys().clone();
    let wait_for = async |n| {
        while locks.n_suspended() < n {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    };
    let holder = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    insert_ab(&e, &holder, 10, 10).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    row.write_u32(0, 11).unwrap();
    row.write_u32(1, 11).unwrap();
    tokio::join!(create_by_b(&e), async {
        wait_for(1).await;
        tokio::join!(async { c.insert_row(&row).await.unwrap() }, async {
            wait_for(2).await;
            holder.commit().await.unwrap();
        });
    });
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(by_b(&e).await, [0, 1, 2, 3, 4, 10, 11]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Creates the table `name` with the columns `a` (the key) and `b` and
/// `n` rows (i, i).
async fn create_ab(e: &Engine, name: &str, n: u32) {
    e.database_create("db").await.ok();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    {
        let mut c = e.open_table(name, Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        for i in 0..n {
            row.clear();
            row.write_u32(0, i).unwrap();
            row.write_u32(1, i).unwrap();
            c.insert_row(&row).await.unwrap();
        }
    }
    trx.commit().await.unwrap();
}

/// The number of rows of the table `name`.
async fn rows_of(e: &Engine, name: &str) -> Result<u32> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await?;
    let mut c = e.open_table(name, Some(&trx)).await?;
    let mut n = 0;
    let mut r = c.first().await;
    while r.is_ok() {
        n += 1;
        r = c.next().await;
    }
    assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
    drop(c);
    trx.commit().await?;
    Ok(n)
}

/// A crash in a transaction that dropped one table and then created an
/// index on another: both are as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_after_drop_and_index_create_keeps_both_tables() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_ab(&e, "db/a", 10).await;
    create_ab(&e, "db/b", 20).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/a").await.unwrap();
    let mut idx = trx.index_schema_create("by_b", "db/b").await.unwrap();
    idx.add_col("b", 0).unwrap();
    trx.index_create(&idx).await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(trx);

    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    assert_eq!(rows_of(&e, "db/b").await.unwrap(), 20);
    assert_eq!(rows_of(&e, "db/a").await.unwrap(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A crash in a transaction that dropped several tables: all of them are
/// whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_after_dropping_two_tables_keeps_both() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_ab(&e, "db/a", 10).await;
    create_ab(&e, "db/b", 20).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/a").await.unwrap();
    trx.table_drop("db/b").await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(trx);

    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    for (name, n) in [("db/a", 10), ("db/b", 20)] {
        assert_eq!(rows_of(&e, name).await.unwrap(), n, "{name}");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A rollback to a savepoint before a DROP TABLE brings the table back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn savepoint_rollback_over_a_drop_brings_the_table_back() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_ab(&e, "db/a", 10).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/a").await.unwrap();
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(rows_of(&e, "db/a").await.unwrap(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    assert_eq!(rows_of(&e, "db/a").await.unwrap(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The transactions of clients and their read views don't count at the
/// transaction system or the engine, where all threads would meet (#890).
#[tokio::test]
async fn transactions_count_at_nothing_that_all_share() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), KeyFormat::Normalized).await.unwrap();
    create_filled_table(&e, 3).await;
    let own = e.with_own_count();
    let srv = e.srv().unwrap();
    let counts = || {
        [
            Arc::strong_count(&e.inner),
            Arc::strong_count(srv),
            Arc::strong_count(&srv.trx_sys.shared),
        ]
    };
    let before = counts();
    let mut open = Vec::new();
    for _ in 0..3 {
        let trx = own.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let c = own.open_table("db/t", Some(&trx)).await.unwrap();
        assert!(trx.itrx().unwrap().read_view().is_some());
        drop(c);
        open.push(trx);
    }
    assert_eq!(counts(), before);
    for trx in open {
        trx.commit().await.unwrap();
    }
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
}

/// What the C interface polls once outside of the runtime: the begin, the
/// reset of a cursor and the commit of a transaction that has only read. They
/// are ready at once. A timer or a new task would panic there.
#[tokio::test]
async fn a_transaction_that_only_reads_needs_no_runtime() {
    use std::{
        pin::pin,
        task::{Context, Poll, Waker},
    };
    fn at_once<T>(f: impl Future<Output = Result<T>>) -> T {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let _no_pauses = crate::tests::test0event::no_pauses();
        let mut cx = Context::from_waker(Waker::noop());
        match pin!(f).poll(&mut cx) {
            Poll::Ready(r) => r.unwrap(),
            Poll::Pending => panic!("it waits"),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), KeyFormat::Normalized).await.unwrap();
    create_filled_table(&e, 3).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    std::thread::scope(|s| {
        s.spawn(|| at_once(c.reset()));
    });
    drop(c);
    std::thread::scope(|s| {
        s.spawn(|| {
            assert!(trx.has_only_read());
            at_once(trx.commit_with_lsn());
            let trx = at_once(e.trx_begin(TrxLevel::RepeatableRead));
            at_once(trx.commit_with_lsn());
        });
    });
    // The commit of this one would become a rollback.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let failure = Some((crate::innodb::innodb0types::DbErr::Error, 0));
    let t = trx.itrx().unwrap();
    t.set_failure(&mut t.lock_inner(), failure);
    assert!(!trx.has_only_read());
    trx.rollback().await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
}

/// Starts the engine again after a crash and waits until all recovered
/// transactions are rolled back.
async fn restart(dir: &std::path::Path) -> Engine {
    let e = Engine::startup(config_in(dir), None).await.unwrap();
    let srv = e.srv().unwrap();
    srv.wait_for_recovered_rollback().await.unwrap();
    e
}

/// The rows of a table of [`create_ab`].
async fn all_ab(e: &Engine, name: &str) -> Vec<(u32, u32)> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut rows = Vec::new();
    {
        let mut c = e.open_table(name, Some(&trx)).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        let mut r = c.first().await;
        while r.is_ok() {
            c.read_row(&mut row).await.unwrap();
            let col = |i| row.read_u32(i).unwrap().unwrap();
            rows.push((col(0), col(1)));
            r = c.next().await;
        }
    }
    trx.commit().await.unwrap();
    rows
}

/// Inserts the row (100, 100) into the table `name`, or changes or deletes
/// its first row.
async fn change_ab(e: &Engine, trx: &Trx, name: &str, change: &str) {
    let mut c = e.open_table(name, Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    if change == "insert" {
        row.write_u32(0, 100).unwrap();
        row.write_u32(1, 100).unwrap();
        return c.insert_row(&row).await.unwrap();
    }
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.first().await.unwrap();
    if change == "delete" {
        return c.delete_row().await.unwrap();
    }
    c.read_row(&mut row).await.unwrap();
    let mut new = c.clust_read_tuple_create();
    new.write_u32(0, row.read_u32(0).unwrap().unwrap()).unwrap();
    new.write_u32(1, 100).unwrap();
    c.update_row(&row, &new).await.unwrap();
}

/// A crash in a transaction with a DDL statement and a change of a row in
/// another table, in either order: both are undone (between N3). The rows
/// survived a DDL before them, because the rollback at the start found no
/// table for them. A DDL after them wasn't recognized as one.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_undoes_a_ddl_and_rows_of_another_table(
    #[values("create", "drop", "index")] ddl: &str,
    #[values("insert", "update", "delete")] change: &str,
    #[values(true, false)] ddl_first: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_ab(&e, "db/a", 10).await;
    create_ab(&e, "db/b", 20).await;
    let before = all_ab(&e, "db/a").await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    if !ddl_first {
        change_ab(&e, &trx, "db/a", change).await;
    }
    trx.schema_lock_exclusive().await.unwrap();
    match ddl {
        "create" => {
            let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
            s.add_u32_col("a").unwrap();
            trx.table_create(&s).await.unwrap();
        }
        "drop" => trx.table_drop("db/b").await.unwrap(),
        _ => {
            let mut i = trx.index_schema_create("by_b", "db/a").await.unwrap();
            i.add_col("b", 0).unwrap();
            trx.index_create(&i).await.unwrap();
        }
    }
    if ddl_first {
        change_ab(&e, &trx, "db/a", change).await;
    }
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(trx);

    // The second start finds nothing left to do.
    for _ in 0..2 {
        let e = restart(dir.path()).await;
        assert_eq!(all_ab(&e, "db/a").await, before);
        let srv = e.srv().unwrap().clone();
        let a = srv.dict.table_check_if_in_cache(b"db/a").unwrap();
        assert_eq!(a.indexes.len(), 1);
        let r = e.table_get_id("db/n").await;
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
        assert_eq!(rows_of(&e, "db/b").await.unwrap(), 20);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// A DDL that commits its transaction ends the DDL before it: a crash later
/// in the same handle must not drop the table that was created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_after_a_commit_inside_a_ddl_keeps_the_created_table() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_filled_table(&e, 10).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    trx.table_create(&s).await.unwrap();
    // It commits, and goes on in a second transaction.
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.truncate().await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(trx);

    let e = restart(dir.path()).await;
    e.table_get_id("db/n").await.unwrap();
    assert_eq!(count_rows(&e, None).await, 0);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The rollback of a DDL transaction at the start reads pages of user
/// tables: entries that wait for them in the insert buffer are merged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_with_ddl_and_buffered_inserts_keeps_the_index_whole() {
    let insert = async |e: &Engine, trx: &Trx, a: u32| {
        let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, a).unwrap();
        row.write_u32(1, 6).unwrap();
        c.insert_row(&row).await.unwrap();
    };
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_filled_table(&e, 5000).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    // No page of the index is in the pool.
    let e = restart(dir.path()).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    insert(&e, &trx, 10_000).await;
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    trx.table_create(&s).await.unwrap();
    insert(&e, &trx, 10_001).await;
    let srv = e.srv().unwrap().clone();
    assert!(!srv.ibuf.data().empty, "nothing was buffered");
    drop(srv);
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(trx);

    let e = restart(dir.path()).await;
    assert_eq!(count_rows(&e, None).await, 5001);
    assert_eq!(count_rows(&e, Some("by_b")).await, 5001);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `db/t` with the number `a` and the text `b`, whose keys are stored in
/// another way in each [`KeyFormat`].
async fn create_table_with_text(e: &Engine, n: u32) {
    e.database_create("db").await.ok();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_varchar_col("b", 20).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_b").unwrap().add_col("b", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    for i in 0..n {
        row.clear();
        row.write_u32(0, i).unwrap();
        // The order of these is not that of their bytes.
        let b = format!("{}{}", ["b", "B"][i as usize % 2], i % 13);
        row.col_set_value(1, Some(b.as_bytes())).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}

/// `db/t` with 5000 rows and a committed one, whose entry of `by_b` is in the
/// insert buffer, and one of a transaction that was open at the crash. Row 0 is
/// deleted, but not purged, because a view is open. Returns the table's id.
async fn crash_with_buffered_and_open_inserts(
    dir: &std::path::Path,
    format: KeyFormat,
) -> u64 {
    let insert = async |e: &Engine, trx: &Trx, a: u32| {
        let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, a).unwrap();
        row.col_set_value(1, Some(b"b6")).unwrap();
        c.insert_row(&row).await.unwrap();
    };
    let e = start(config_in(dir), format).await.unwrap();
    create_table_with_text(&e, 5000).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    // No page of the index is in the pool.
    let e = restart(dir).await;
    let view = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&view)).await.unwrap();
    c.first().await.unwrap();
    drop(c);
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.first().await.unwrap();
    c.delete_row().await.unwrap();
    drop(c);
    insert(&e, &trx, 10_000).await;
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    insert(&e, &trx, 10_001).await;
    assert!(!e.srv().unwrap().ibuf.data().empty, "nothing was buffered");
    let id = e.table_get_id("db/t").await.unwrap().0;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop((trx, view));
    id
}

/// *Between N16:* the key format is another one after a crash. The merge of the
/// insert buffer, the rollback, purge and new rows go by the format of each
/// index, and new tables get the new one.
#[rstest]
#[case(KeyFormat::Typed, KeyFormat::Normalized)]
#[case(KeyFormat::Normalized, KeyFormat::Typed)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_key_format_after_a_crash(
    #[case] old: KeyFormat,
    #[case] new: KeyFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let id = crash_with_buffered_and_open_inserts(dir.path(), old).await;
    for (format, n) in [(new, 5000), (old, 5001)] {
        let e = start(config_in(dir.path()), format).await.unwrap();
        let srv = e.srv().unwrap().clone();
        srv.wait_for_recovered_rollback().await.unwrap();
        assert_eq!(count_rows(&e, None).await, n);
        assert_eq!(count_rows(&e, Some("by_b")).await, n);
        let mut io = srv.io.mtr().await.unwrap();
        for i in &srv.row_table(id).unwrap().indexes {
            crate::btr::btr0btr::btr_validate_index(&mut io, &i.def)
                .await
                .unwrap();
        }
        io.commit().await.unwrap();
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, 20_000 + n).unwrap();
        row.col_set_value(1, Some(b"b6")).unwrap();
        c.insert_row(&row).await.unwrap();
        drop(c);
        trx.commit().await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// Recovery can open the file of a table, but then the engine can't. It must
/// not take the table for a dropped one: that would delete its entries in the
/// insert buffer, and skip the undo of its open transactions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_cannot_be_opened_is_not_a_dropped_table() {
    let dir = tempfile::tempdir().unwrap();
    crash_with_buffered_and_open_inserts(dir.path(), KeyFormat::default())
        .await;
    let io = CrashIo::new();
    io.fail_ibd_opens(1);
    let c = config_in(dir.path());
    let r = Engine::startup_with_backend(c, None, None, io.backend()).await;
    let code = r.as_ref().err().map(|e| e.code());
    if let Ok(e) = r {
        // Whatever it takes for dropped is lost now.
        e.srv().unwrap().wait_for_recovered_rollback().await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }

    let e = restart(dir.path()).await;
    let n = (count_rows(&e, None).await, count_rows(&e, Some("by_b")).await);
    assert_eq!(n, (5000, 5000));
    assert_eq!(code, Some(DbErr::Error));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// With `force_recovery` the engine starts without the file, but keeps the
/// entries in the insert buffer and the undo records for the next start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_recovery_goes_on_without_a_file_that_cannot_be_opened() {
    let dir = tempfile::tempdir().unwrap();
    let table_id =
        crash_with_buffered_and_open_inserts(dir.path(), KeyFormat::default())
            .await;
    // First only recovery can open the file. Then its log is applied, and
    // it can't be opened at all.
    for n_opens in [1, 0] {
        let io = CrashIo::new();
        io.fail_ibd_opens(n_opens);
        let mut c = config_in(dir.path());
        c.set("force_recovery", CfgValue::Ulint(1)).unwrap();
        c.set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
        let e = Engine::startup_with_backend(c, None, None, io.backend())
            .await
            .unwrap();
        // The transaction that is not rolled back keeps its lock, so no
        // index can be created without the rows it has changed.
        let locks = e.srv().unwrap().lock_sys.table_locks(table_id);
        assert_eq!(locks.len(), 1);
        assert_eq!(
            e.open_table("db/t", None).await.err().map(|e| e.code()),
            Some(DbErr::TableNotFound)
        );
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        // Nor can the table be dropped.
        let r = trx.table_drop("db/t").await;
        assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
        trx.rollback().await.unwrap();
        // The background merge and purge get their turn.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }

    let e = restart(dir.path()).await;
    let n = (count_rows(&e, None).await, count_rows(&e, Some("by_b")).await);
    assert_eq!(n, (5000, 5000));
    let srv = e.srv().unwrap().clone();
    let mut purger = srv.row_env().purger();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    let rt = srv.row_table(e.table_get_id("db/t").await.unwrap().0).unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    for index in &rt.indexes {
        let recs = crate::row::row0test::scan(&mut io, index).await;
        assert_eq!(recs.len(), 5000, "not purged");
    }
    drop(io);
    drop((purger, srv));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A table that can't be loaded while a DDL transaction is rolled back at
/// the start: the start fails, instead of keeping the rows that the
/// transaction changed (tables D5). `force_recovery` starts all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_fails_if_the_undo_cannot_load_a_table() {
    use crate::dict::{dict0boot::SYS_COLUMNS, dict0crea::SysTableWriter};
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_ab(&e, "db/a", 10).await;
    // Damage the definition of db/a: its column b has no row.
    let srv = e.srv().unwrap().clone();
    let id = srv.dict.table_check_if_in_cache(b"db/a").unwrap().id;
    let cols =
        srv.dict.table_check_if_in_cache(SYS_COLUMNS.as_bytes()).unwrap();
    let t = srv.trx_sys.trx_allocate();
    let ops = crate::srv::srv0dict::SrvDdl::new(&srv, &t).await.unwrap();
    let key =
        [Some(id.to_be_bytes().to_vec()), Some(1u32.to_be_bytes().to_vec())];
    srv.adapters.delete_mark(t.id(), &cols, &key).await.unwrap();
    drop(ops);
    t.commit().await.unwrap();
    drop(srv);
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    trx.table_create(&s).await.unwrap();
    change_ab(&e, &trx, "db/a", "insert").await;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(trx);

    for _ in 0..2 {
        let r = Engine::startup(config_in(dir.path()), None).await;
        assert_eq!(r.err().map(|e| e.code()), Some(DbErr::Corruption));
    }
    let mut c = config_in(dir.path());
    c.set("force_recovery", CfgValue::Ulint(1)).unwrap();
    let e = Engine::startup(c, None).await.unwrap();
    assert_eq!(
        e.table_get_id("db/n").await.unwrap_err().code(),
        DbErr::TableNotFound
    );
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Runs `f`, which must not wait for a dictionary latch forever.
async fn no_deadlock<T>(f: impl Future<Output = T>) -> T {
    let limit = std::time::Duration::from_secs(20);
    tokio::time::timeout(limit, f).await.expect("a deadlock")
}

/// A drop waits until the undo of a record is done, so it can't free the
/// tree in the middle of it (tables A5): the undo waits for a page of the
/// table here, and the drop doesn't get the dictionary latch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drop_waits_for_the_undo_of_a_record() {
    use crate::{
        fut::fut0fut::{FilePages, PageLatch},
        innodb::innodb0types::PageId,
    };
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_filled_table(&e, 10).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    change_ab(&e, &trx, "db/t", "insert").await;
    let srv = e.srv().unwrap().clone();
    let t = srv.dict.table_check_if_in_cache(b"db/t").unwrap();
    // The undo removes the entry of by_b, then the row.
    let page = PageId { space_id: t.space, page_no: t.indexes[1].page };
    let mut m = srv.io.mtr().await.unwrap();
    m.latch_page(page, PageLatch::X).await.unwrap();
    let rollback = tokio::spawn(trx.rollback());
    no_deadlock(async {
        while !srv.dict.is_operation_latched() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let got_latch = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (got, e2) = (got_latch.clone(), e.clone());
    let dropped = tokio::spawn(async move {
        let trx = e2.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        got.store(true, std::sync::atomic::Ordering::SeqCst);
        trx.table_drop("db/t").await.unwrap();
        trx.commit().await.unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !got_latch.load(std::sync::atomic::Ordering::SeqCst),
        "the drop runs in the middle of the undo of a record"
    );
    m.commit().await.unwrap();
    no_deadlock(rollback).await.unwrap().unwrap();
    no_deadlock(dropped).await.unwrap();
    drop(m);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction that holds the dictionary latch rolls back rows without
/// taking it once more: that waits for itself with the exclusive latch,
/// and with the shared one when another transaction waits for the
/// exclusive one in between.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_uses_the_dictionary_latch_of_its_transaction(
    #[values(true, false)] exclusive: bool,
    #[values("statement", "savepoint", "rollback", "release", "drop")]
    how: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_filled_table(&e, 10).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/u", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
        let mut b = s.add_index("by_b").unwrap();
        b.add_col("b", 0).unwrap();
        b.set_unique();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    change_ab(&e, &trx, "db/t", "insert").await;
    if exclusive {
        trx.schema_lock_exclusive().await.unwrap();
    } else {
        trx.schema_lock_shared().await.unwrap();
    }
    let itrx = trx.itrx().unwrap().clone();
    let e2 = e.clone();
    let waiter = tokio::spawn(async move {
        let trx = e2.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        // The other one gave the latch up after its rollback.
        let undo_no = itrx.get_undo_no();
        trx.commit().await.unwrap();
        undo_no
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    no_deadlock(async {
        match how {
            "statement" => {
                // The second row is in the table when the duplicate is
                // found in by_b.
                let mut c = e.open_table("db/u", Some(&trx)).await.unwrap();
                c.lock(LckMode::Ix).await.unwrap();
                let mut row = c.clust_read_tuple_create();
                row.write_u32(0, 1).unwrap();
                row.write_u32(1, 7).unwrap();
                c.insert_row(&row).await.unwrap();
                row.clear();
                row.write_u32(0, 2).unwrap();
                row.write_u32(1, 7).unwrap();
                let r = c.insert_row(&row).await;
                assert_eq!(r.unwrap_err().code(), DbErr::DuplicateKey);
                drop(c);
                trx.rollback().await.unwrap();
            }
            "savepoint" => {
                trx.savepoint_rollback(Some(b"s")).await.unwrap();
                trx.commit().await.unwrap();
            }
            "rollback" => trx.rollback().await.unwrap(),
            "release" => trx.release().await.unwrap(),
            _ => drop(trx),
        }
        assert_eq!(waiter.await.unwrap(), 0);
    })
    .await;
    assert_eq!(count_rows(&e, None).await, 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// An index `by_b` on the column `b` of the table `name`, in `trx`.
async fn index_by_b(trx: &Trx, name: &str) -> IndexId {
    let mut idx = trx.index_schema_create("by_b", name).await.unwrap();
    idx.add_col("b", 0).unwrap();
    trx.index_create(&idx).await.unwrap()
}

/// What another transaction gets for the table `name`: the number of rows,
/// or the error.
async fn seen(e: &Engine, name: &str) -> std::result::Result<u32, DbErr> {
    rows_of(e, name).await.map_err(|err| err.code())
}

/// Whether another transaction finds an index `by_b` on the table `name`.
async fn has_by_b(e: &Engine, name: &str) -> bool {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let found = {
        let c = e.open_table(name, Some(&trx)).await.unwrap();
        match c.open_index_using_name("by_b").await {
            Ok(_) => true,
            Err(err) => {
                assert_eq!(err.code(), DbErr::TableNotFound);
                false
            }
        }
    };
    trx.commit().await.unwrap();
    found
}

/// Creates the table `name` with the columns `a` (the key) and `b` in
/// `trx`.
async fn create_in(trx: &Trx, name: &str) -> TableId {
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap()
}

/// An engine with the table `db/a`, which has 10 rows. The tables are in
/// the system tablespace: a rollback leaves the file of a new table, so
/// that its name can't be used again (#346).
async fn start_with_a(dir: &std::path::Path) -> Engine {
    let e = Engine::startup(config_in(dir), None).await.unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
    create_ab(&e, "db/a", 10).await;
    e
}

/// Ends or undoes `trx` in the way `how`. All that it did is undone.
async fn undo(trx: Trx, how: &str) {
    match how {
        "savepoint" => {
            trx.savepoint_rollback(Some(b"s")).await.unwrap();
            trx.commit().await.unwrap();
        }
        "rollback" => trx.rollback().await.unwrap(),
        "release" => trx.release().await.unwrap(),
        _ => {
            // Rolled back in the background.
            let t = trx.itrx().unwrap().clone();
            drop(trx);
            while t.state() != crate::trx::trx0types::TrxState::NotStarted {
                tokio::task::yield_now().await;
            }
        }
    }
}

/// After the rollback of a DDL statement, the table has its old name and
/// indexes, and the new names are free, before and after a restart. This
/// is so with and without the dictionary latch.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_of_a_ddl_restores_the_definitions(
    #[values("create", "rename", "index")] ddl: &str,
    #[values("savepoint", "rollback", "release", "drop")] how: &str,
    #[values(true, false)] latched: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    match ddl {
        "create" => {
            create_in(&trx, "db/n").await;
            change_ab(&e, &trx, "db/n", "insert").await;
        }
        "rename" => trx.table_rename("db/a", "db/n").await.unwrap(),
        _ => {
            index_by_b(&trx, "db/a").await;
        }
    }
    if !latched {
        trx.schema_unlock().await.unwrap();
    }
    no_deadlock(undo(trx, how)).await;
    assert_eq!(seen(&e, "db/a").await, Ok(10));
    assert_eq!(seen(&e, "db/n").await, Err(DbErr::TableNotFound));
    assert!(!has_by_b(&e, "db/a").await);

    // Both names and the name of the index can be used.
    create_ab(&e, "db/n", 3).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/a", "db/m").await.unwrap();
    index_by_b(&trx, "db/m").await;
    trx.commit().await.unwrap();
    create_ab(&e, "db/a", 5).await;
    let check = async |e: &Engine| {
        for (name, n) in [("db/a", 5), ("db/m", 10), ("db/n", 3)] {
            assert_eq!(seen(e, name).await, Ok(n), "{name}");
        }
        assert!(has_by_b(e, "db/m").await);
    };
    check(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = restart(dir.path()).await;
    check(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Rows that a transaction changed before and after a DDL statement on the
/// same table are undone. When the rollback reaches the rows from before,
/// the index has no tree any more.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_undoes_the_rows_around_a_ddl(
    #[values("rename", "index", "rename index")] ddl: &str,
    #[values("insert", "update", "delete")] change: &str,
    #[values("savepoint", "rollback")] how: &str,
    #[values(true, false)] latched: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    create_ab(&e, "db/b", 1).await;
    let before = all_ab(&e, "db/a").await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    change_ab(&e, &trx, "db/a", change).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut name = "db/a";
    if ddl.contains("rename") {
        trx.table_rename("db/a", "db/n").await.unwrap();
        name = "db/n";
    }
    if ddl.contains("index") {
        index_by_b(&trx, name).await;
    }
    let other = if change == "insert" { "update" } else { "insert" };
    change_ab(&e, &trx, name, other).await;
    if !latched {
        trx.schema_unlock().await.unwrap();
    }
    no_deadlock(undo(trx, how)).await;
    assert_eq!(all_ab(&e, "db/a").await, before);
    assert!(!has_by_b(&e, "db/a").await);
    // The new index has what the table has.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    index_by_b(&trx, "db/a").await;
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    {
        let c = e.open_table("db/a", Some(&trx)).await.unwrap();
        let mut c = c.open_index_using_name("by_b").await.unwrap();
        let mut n = 0;
        let mut r = c.first().await;
        while r.is_ok() {
            n += 1;
            r = c.next().await;
        }
        assert_eq!(n, before.len());
    }
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = restart(dir.path()).await;
    assert_eq!(all_ab(&e, "db/a").await, before);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A rename to a name that is taken, or to a directory that doesn't exist, is
/// undone alone. What the transaction did before, also with DDL, is committed.
/// The second one fails after it has changed the system tables.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_rename_keeps_what_was_done_before() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    create_ab(&e, "db/b", 1).await;
    e.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
    e.database_create("db").await.unwrap();
    create_ab(&e, "db/f", 2).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    change_ab(&e, &trx, "db/a", "insert").await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/a", "db/n").await.unwrap();
    index_by_b(&trx, "db/n").await;
    no_deadlock(trx.table_rename("db/n", "db/b")).await.unwrap_err();
    no_deadlock(trx.table_rename("db/f", "none/f")).await.unwrap_err();
    change_ab(&e, &trx, "db/n", "delete").await;
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = restart(dir.path()).await;
    let rows = all_ab(&e, "db/n").await;
    assert_eq!((rows.len(), rows.last()), (10, Some(&(100, 100))));
    assert!(has_by_b(&e, "db/n").await);
    assert_eq!(seen(&e, "db/a").await, Err(DbErr::TableNotFound));
    assert_eq!(seen(&e, "db/b").await, Ok(1));
    assert_eq!(seen(&e, "db/f").await, Ok(2));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Other transactions don't see what a transaction creates or renames
/// before it commits, by name or by id. It sees it itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uncommitted_definitions_are_hidden_from_others() {
    let not_found = Err(DbErr::TableNotFound);
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    create_ab(&e, "db/b", 20).await;
    let id_a = e.table_get_id("db/a").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let other = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let by_id = async |id| {
        let r = e.open_table_using_id(id, Some(&other)).await;
        r.map(|_| ()).map_err(|err| err.code())
    };
    trx.savepoint_take(b"s").await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let id_n = create_in(&trx, "db/n").await;
    trx.table_rename("db/a", "db/r").await.unwrap();
    let index = index_by_b(&trx, "db/b").await;
    trx.schema_unlock().await.unwrap();

    for name in ["db/n", "db/a", "db/r"] {
        assert_eq!(seen(&e, name).await, not_found, "{name}");
        // Nor without a transaction.
        let r = e.open_table(name, None).await.map(|_| ());
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound, "{name}");
    }
    assert_eq!(by_id(id_n).await, Err(DbErr::TableNotFound));
    assert_eq!(by_id(id_a).await, Err(DbErr::TableNotFound));
    // Nor can others drop or rename them, or take the names.
    let ddl = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let r = ddl.schema_lock_exclusive().await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    ddl.rollback().await.unwrap();
    // The table can be read, but not with the new index.
    assert_eq!(seen(&e, "db/b").await, Ok(20));
    assert!(!has_by_b(&e, "db/b").await);
    let r = e.open_index_using_id(index, Some(&other)).await;
    assert_eq!(r.err().map(|err| err.code()), Some(DbErr::TableNotFound));
    {
        e.open_table("db/n", Some(&trx)).await.unwrap();
        e.open_table("db/r", Some(&trx)).await.unwrap();
        e.open_index_using_id(index, Some(&trx)).await.unwrap();
        let c = e.open_table("db/b", Some(&trx)).await.unwrap();
        c.open_index_using_name("by_b").await.unwrap();
    }

    // Undone, but the transaction goes on.
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    assert_eq!(seen(&e, "db/a").await, Ok(10));
    assert_eq!(by_id(id_a).await, Ok(()));
    for name in ["db/n", "db/r"] {
        assert_eq!(seen(&e, name).await, not_found, "{name}");
    }

    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/a", "db/r").await.unwrap();
    trx.savepoint_take(b"t").await.unwrap();
    index_by_b(&trx, "db/r").await;
    trx.savepoint_rollback(Some(b"t")).await.unwrap();
    trx.schema_unlock().await.unwrap();
    // The rename is still not committed.
    assert_eq!(seen(&e, "db/r").await, not_found);
    trx.commit().await.unwrap();
    assert_eq!(seen(&e, "db/r").await, Ok(10));
    assert_eq!(by_id(id_a).await, Ok(()));
    other.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The tables get their names back, also when another table of the same
/// transaction has the name now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_of_swapped_names() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    create_ab(&e, "db/b", 20).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/a", "db/t").await.unwrap();
    trx.table_rename("db/b", "db/a").await.unwrap();
    trx.table_rename("db/t", "db/b").await.unwrap();
    trx.rollback().await.unwrap();
    assert_eq!(seen(&e, "db/a").await, Ok(10));
    assert_eq!(seen(&e, "db/b").await, Ok(20));
    assert_eq!(seen(&e, "db/t").await, Err(DbErr::TableNotFound));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A definition that is loaded again keeps what only the memory has: the
/// number of open cursors and the transactions that created the indexes.
/// The table is found by its id, although an old name of it, which purge
/// has not removed yet, comes first there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reloaded_definition_keeps_its_state() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    // Its read view is from before the rename and the index, and purge
    // waits for it.
    let old = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    e.open_table("db/a", Some(&old)).await.unwrap().first().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/a", "db/b").await.unwrap();
    index_by_b(&trx, "db/b").await;
    trx.commit().await.unwrap();

    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let cursor = e.open_table("db/b", Some(&trx)).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/b", "db/c").await.unwrap();
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    trx.schema_unlock().await.unwrap();
    assert_eq!(seen(&e, "db/c").await, Err(DbErr::TableNotFound));
    {
        let c = e.open_table("db/b", Some(&old)).await.unwrap();
        let mut c = c.open_index_using_name("by_b").await.unwrap();
        let r = c.first().await;
        assert_eq!(r.unwrap_err().code(), DbErr::MissingHistory);
    }
    // The cursor is counted: the trees of the table stay until it is closed.
    let srv = e.srv().unwrap();
    let b = srv.dict.table_check_if_in_cache(b"db/b").unwrap();
    assert_eq!(b.shared.n_handles_opened(), 1);
    drop(cursor);
    trx.commit().await.unwrap();
    old.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Creates the empty table db/c, whose column `b` references db/a.a.
async fn reference_a(e: &Engine) {
    use crate::{dict::dict0crea::ForeignKeySpec, srv::srv0dict::SrvDdl};
    create_ab(e, "db/c", 0).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut idx = trx.index_schema_create("fk", "db/c").await.unwrap();
    idx.add_col("b", 0).unwrap();
    trx.index_create(&idx).await.unwrap();
    {
        let srv = e.srv().unwrap().clone();
        let ops = SrvDdl::new(&srv, trx.itrx().unwrap()).await.unwrap();
        let taken = trx.take_latch();
        let spec = ForeignKeySpec::new(&["b"], "a", &["a"]);
        ops.ddl()
            .add_foreign_constraints(
                taken.get().unwrap(),
                &ops.dtrx,
                b"db/c",
                &[spec],
            )
            .await
            .unwrap();
        drop(taken);
    }
    trx.commit().await.unwrap();
}

/// A foreign key is checked as before after a rename of one of its tables,
/// or a new index on it, is rolled back.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_of_a_ddl_keeps_the_foreign_keys(
    #[values("db/a", "db/c")] table: &str,
    #[values("rename", "index")] ddl: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    reference_a(&e).await;

    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    match ddl {
        "rename" => trx.table_rename(table, "db/n").await.unwrap(),
        _ => {
            index_by_b(&trx, table).await;
        }
    }
    trx.rollback().await.unwrap();

    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    {
        let mut c = e.open_table("db/c", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, 1).unwrap();
        row.write_u32(1, 50).unwrap();
        let r = c.insert_row(&row).await;
        assert_eq!(r.unwrap_err().code(), DbErr::NoReferencedRow);
        row.clear();
        row.write_u32(0, 1).unwrap();
        row.write_u32(1, 0).unwrap();
        c.insert_row(&row).await.unwrap();
        // The first row of db/a is referenced now.
        let mut c = e.open_table("db/a", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        c.set_lock_mode(LckMode::X).await.unwrap();
        c.first().await.unwrap();
        let r = c.delete_row().await;
        assert_eq!(r.unwrap_err().code(), DbErr::RowIsReferenced);
    }
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A DROP that is refused while another transaction rolls back doesn't make
/// it skip rows of the table (tables A6). Before the drop is refused, the
/// table is unregistered for a moment, which lasts longer here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_drop_leaves_a_rollback_whole() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    reference_a(&e).await;
    let before = all_ab(&e, "db/a").await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    for change in ["insert", "update", "delete"] {
        change_ab(&e, &trx, "db/a", change).await;
    }
    let srv = e.srv().unwrap().clone();
    let ddl = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    ddl.schema_lock_exclusive().await.unwrap();
    let id = e.table_get_id("db/a").await.unwrap();
    srv.unregister_table(id.0);
    let rollback = tokio::spawn(trx.rollback());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let r = ddl.table_drop("db/a").await;
    assert_eq!(r.unwrap_err().code(), DbErr::CannotDropConstraint);
    ddl.commit().await.unwrap();
    no_deadlock(rollback).await.unwrap().unwrap();
    assert_eq!(all_ab(&e, "db/a").await, before);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Rows that another transaction commits through a cursor from before a
/// rename are there under the old name, once the rename is rolled back or a
/// crash undoes it (between N6).
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rows_of_others_survive_the_end_of_a_rename(
    #[values(true, false)] crash: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start_with_a(dir.path()).await;
    let other = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/a", Some(&other)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/a", "db/n").await.unwrap();
    trx.schema_unlock().await.unwrap();
    let mut row = c.clust_read_tuple_create();
    row.write_u32(0, 100).unwrap();
    row.write_u32(1, 100).unwrap();
    c.insert_row(&row).await.unwrap();
    drop(c);
    other.commit().await.unwrap();
    if crash {
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        drop(trx);
        e = restart(dir.path()).await;
    } else {
        trx.rollback().await.unwrap();
    }
    assert_eq!(seen(&e, "db/a").await, Ok(11));
    assert_eq!(seen(&e, "db/n").await, Err(DbErr::TableNotFound));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The file of a table has the name of its table again after a rename was
/// rolled back or cut short by a crash (tables C6). So the new name is free,
/// and the table can be renamed again. Before that, the files of `a` and `b`
/// have each other's names.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_have_the_names_of_their_tables_after_a_rename(
    #[values("savepoint", "rollback", "crash", "commit")] how: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    create_ab(&e, "db/a", 10).await;
    create_ab(&e, "db/b", 20).await;
    let files = |e: &Engine| {
        let srv = e.srv().unwrap();
        ["db/a", "db/b", "db/n", "db/m"].map(|name| {
            let path = srv.fil.make_ibd_filename(name);
            let space = srv.fil.space_get_by_name(&path).map(|s| s.id);
            assert_eq!(std::path::Path::new(&path).exists(), space.is_some());
            space
        })
    };
    let before @ [a, b, ..] = files(&e);
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/a", "db/n").await.unwrap();
    trx.table_rename("db/b", "db/a").await.unwrap();
    trx.table_rename("db/n", "db/b").await.unwrap();
    // Not before the commit.
    assert_eq!(files(&e), before);
    match how {
        "commit" => {
            trx.commit().await.unwrap();
            assert_eq!(files(&e), [b, a, None, None]);
            assert_eq!(seen(&e, "db/a").await, Ok(20));
            e.shutdown(ShutdownMode::Normal).await.unwrap();
            return;
        }
        "crash" => {
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            drop(trx);
            e = restart(dir.path()).await;
        }
        how => undo(trx, how).await,
    }
    assert_eq!(files(&e), before);
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/b", "db/m").await.unwrap();
    trx.commit().await.unwrap();
    create_ab(&e, "db/n", 3).await;
    for (name, n) in [("db/a", 10), ("db/m", 20), ("db/n", 3)] {
        assert_eq!(seen(&e, name).await, Ok(n), "{name}");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Recovery undoes the drop of a table that was renamed before. It looks
/// for the table by its id, and purge has not removed the entry of the old
/// name yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_during_the_drop_of_a_renamed_table_undoes_the_drop() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    // Purge waits for its read view.
    let old = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    e.open_table("db/a", Some(&old)).await.unwrap().first().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/a", "db/b").await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/b").await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop((trx, old));

    let e = restart(dir.path()).await;
    assert_eq!(seen(&e, "db/a").await, Err(DbErr::TableNotFound));
    assert_eq!(seen(&e, "db/b").await, Ok(10));
    create_ab(&e, "db/a", 5).await;
    assert_eq!(seen(&e, "db/a").await, Ok(5));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The ids of a new table and a new index are found before the commit, as in
/// 1.0.6, but only the transaction that created them can open them by the
/// ids.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ids_are_found_before_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with_a(dir.path()).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let other = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let new_table = create_in(&trx, "db/n").await;
    let new_index = index_by_b(&trx, "db/a").await;
    trx.schema_unlock().await.unwrap();

    let table = e.table_get_id("db/n").await.unwrap();
    let index = e.index_get_id("db/a", "by_b").await.unwrap();
    assert_eq!((table, index), (new_table, new_index));
    e.open_table_using_id(table, Some(&trx)).await.unwrap();
    e.open_index_using_id(index, Some(&trx)).await.unwrap();
    let r = e.open_table_using_id(table, Some(&other)).await.map(|_| ());
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    let r = e.open_index_using_id(index, Some(&other)).await.map(|_| ());
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);

    trx.commit().await.unwrap();
    e.open_table_using_id(table, Some(&other)).await.unwrap();
    e.open_index_using_id(index, Some(&other)).await.unwrap();
    other.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The trees of a truncated table have other file segments than before. All
/// tables are in the system tablespace, and a table that was dropped just
/// before leaves free inodes and pages in front of those of the truncated
/// one. The truncated table is filled again, through a cursor opened anew:
/// `btr_page_alloc` compares the segments it has in memory with the root
/// (in debug builds), and both trees have to be valid.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_trees_have_new_segments(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
) {
    const N: u32 = 3000;
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), format).await.unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
    let srv = e.srv().unwrap().clone();
    let row_table = async || {
        let id = e.table_get_id("db/t").await.unwrap();
        srv.adapters.row_env().table(id.0).unwrap()
    };
    create_ab(&e, "db/first", N).await;
    create_filled_table(&e, N).await;
    let before = row_table().await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/first").await.unwrap();
    trx.commit().await.unwrap();
    e.table_truncate("db/t").await.unwrap();

    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    for i in 0..N {
        row.clear();
        row.write_u32(0, i).unwrap();
        row.write_u32(1, i % 13).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(count_rows(&e, None).await, N);
    assert_eq!(count_rows(&e, Some("by_b")).await, N);
    let after = row_table().await;
    for (old, new) in before.indexes.iter().zip(&after.indexes) {
        assert_eq!((old.def.space, new.def.space), (0, 0));
        assert_ne!(old.def.id, new.def.id);
        let segs = new.def.segs.get();
        assert!(segs.is_some());
        assert_ne!(old.def.segs.get(), segs);
        let mut io = srv.io.mtr().await.unwrap();
        crate::btr::btr0btr::btr_validate_index(&mut io, &new.def)
            .await
            .unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Dropping an index frees its tree, so a rollback after it, or after a
/// failed index build, must not bring its row back. If it did, the next
/// rollback of a DDL, which loads the table again, would lose the table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_does_not_bring_back_a_dropped_index() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(config_in(dir.path()), KeyFormat::Normalized).await.unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("id").unwrap();
    for c in ["a", "b"] {
        s.add_col(c, ColType::Varbinary, ColAttr::NOT_NULL, 0, 3000).unwrap();
    }
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    row.write_u32(0, 1).unwrap();
    // Every zero takes two bytes in a key.
    row.col_set_value(1, Some(&[0; 1200])).unwrap();
    row.col_set_value(2, Some(&[0; 3000])).unwrap();
    c.insert_row(&row).await.unwrap();
    drop(c);
    trx.commit().await.unwrap();

    for (name, cols, fits) in [
        ("too_long", &["a", "b"][..], false),
        ("fits", &["a"][..], true),
        ("dropped", &["a"][..], true),
        ("fits", &["a"][..], true),
    ] {
        let mut trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = trx.index_schema_create(name, "db/t").await.unwrap();
        for c in cols {
            s.add_col(c, 0).unwrap();
        }
        let r = trx.index_create(&s).await;
        assert_eq!(r.is_ok(), fits);
        if name == "dropped" {
            trx.commit().await.unwrap();
            trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
            trx.schema_lock_exclusive().await.unwrap();
            trx.index_drop(r.unwrap()).await.unwrap();
        }
        trx.rollback().await.unwrap();
    }
    e.open_table("db/t", None).await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[test]
fn the_setting_io_backend() {
    let mut c = Config::new();
    let get = |c: &Config| c.get("io_backend").unwrap();
    assert_eq!(get(&c), CfgValue::Text("std".into()));
    for name in ["io_uring", "std"] {
        c.set_text("io_backend", name).unwrap();
        assert_eq!(get(&c), CfgValue::Text(name.into()));
    }
    for wrong in ["", "Std", "uring"] {
        let r = c.set_text("io_backend", wrong);
        assert_eq!(r.unwrap_err(), DbErr::InvalidInput);
    }
    assert!(!Config::get_all().contains(&"io_backend"));
    c.mark_started();
    let r = c.set_text("io_backend", "std");
    assert_eq!(r.unwrap_err(), DbErr::Readonly);
}

#[test]
fn the_setting_read_ahead() {
    let mut c = Config::new();
    let get = |c: &Config| c.get("read_ahead").unwrap();
    assert_eq!(get(&c), CfgValue::Text("tree".into()));
    // A pool without this setting has the same default.
    assert_eq!(ReadAhead::parse("tree"), Some(ReadAhead::default()));
    for name in ["off", "linear", "tree"] {
        c.set_text("read_ahead", name).unwrap();
        assert_eq!(get(&c), CfgValue::Text(name.into()));
    }
    for wrong in ["", "Off", "on"] {
        let r = c.set_text("read_ahead", wrong);
        assert_eq!(r.unwrap_err(), DbErr::InvalidInput);
    }
    assert!(!Config::get_all().contains(&"read_ahead"));
    c.mark_started();
    let r = c.set_text("read_ahead", "off");
    assert_eq!(r.unwrap_err(), DbErr::Readonly);
}

/// The way in which a pool of an engine with `config` reads ahead, and the
/// setting that it has.
fn read_ahead_of(config: Config) -> (String, CfgValue) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let e = Engine::startup(config, None).await.unwrap();
        let way = format!("{:?}", e.srv().unwrap().cfg.read_ahead);
        let setting = e.cfg_get("read_ahead").unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        (way.to_lowercase(), setting)
    })
}

/// `INNODB_READ_AHEAD` is stronger than the setting. A wrong value lets the
/// start fail. In a process of its own, because the environment is that of
/// all tests.
#[test]
fn the_read_ahead_of_the_environment() {
    const CHILD: &str = "INNODB_TEST_READ_AHEAD_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for value in ["", "off", "linear", "tree", "wrong"] {
            let me = std::env::current_exe().unwrap();
            let mut child = std::process::Command::new(me);
            child
                .args(["--exact", "--nocapture"])
                .arg("api::api0_tests::the_read_ahead_of_the_environment")
                .env(CHILD, "1")
                .env_remove("INNODB_READ_AHEAD");
            if !value.is_empty() {
                child.env("INNODB_READ_AHEAD", value);
            }
            let out = child.output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{value}: {out:?}");
            assert!(text.contains("1 passed"), "{text}");
        }
        return;
    }
    let env = std::env::var("INNODB_READ_AHEAD");
    if env.as_deref() == Ok("wrong") {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let start = Engine::startup(config_in(dir.path()), None);
        let e = rt.block_on(start).err().unwrap();
        assert_eq!(e, DbErr::InvalidInput);
        return;
    }
    for name in ["off", "linear", "tree"] {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config_in(dir.path());
        c.set_text("read_ahead", name).unwrap();
        let want = env.clone().unwrap_or(name.into());
        let got = read_ahead_of(c);
        assert_eq!(got, (want.clone(), CfgValue::Text(want)));
    }
}

/// The setting `scan_pages` reaches the pool, and `INNODB_SCAN_PAGES` is
/// stronger. In processes of their own, like
/// [`the_read_ahead_of_the_environment`].
#[test]
fn the_setting_scan_pages() {
    use crate::buf::pool::{BufferPool, ScanMode};
    const CHILD: &str = "INNODB_TEST_SCAN_PAGES_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for value in ["", "off", "own", "counted", "wrong"] {
            let me = std::env::current_exe().unwrap();
            let mut child = std::process::Command::new(me);
            child
                .args(["--exact", "--nocapture"])
                .arg("api::api0_tests::the_setting_scan_pages")
                .env(CHILD, "1")
                .env_remove("INNODB_SCAN_PAGES");
            if !value.is_empty() {
                child.env("INNODB_SCAN_PAGES", value);
            }
            let out = child.output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{value}: {out:?}");
            assert!(text.contains("1 passed"), "{text}");
        }
        return;
    }
    let mut c = Config::new();
    let default = c.get("scan_pages").unwrap();
    assert_eq!(default, CfgValue::Text("own".into()));
    assert_eq!(ScanMode::parse("own"), Some(ScanMode::default()));
    for wrong in ["", "Own", "on"] {
        let r = c.set_text("scan_pages", wrong);
        assert_eq!(r.unwrap_err(), DbErr::InvalidInput);
    }
    assert!(!Config::get_all().contains(&"scan_pages"));
    c.mark_started();
    let r = c.set_text("scan_pages", "own");
    assert_eq!(r.unwrap_err(), DbErr::Readonly);

    let env = std::env::var("INNODB_SCAN_PAGES").ok();
    let rt = tokio::runtime::Runtime::new().unwrap();
    for name in [None, Some("off"), Some("own"), Some("counted")] {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config_in(dir.path());
        if let Some(name) = name {
            c.set_text("scan_pages", name).unwrap();
        }
        let e = rt.block_on(Engine::startup(c, None));
        if env.as_deref() == Some("wrong") {
            assert_eq!(e.err().unwrap(), DbErr::InvalidInput);
            continue;
        }
        let e = e.unwrap();
        let want = env.clone().unwrap_or(name.unwrap_or("own").into());
        let mode = e.srv().unwrap().cfg.scan_pages;
        assert_eq!(format!("{mode:?}").to_lowercase(), want);
        let budgets = e.srv().unwrap().stack.pool.has_budgets();
        assert_eq!(budgets, want != "off");
        assert_eq!(e.cfg_get("scan_pages").unwrap(), CfgValue::Text(want));
        rt.block_on(e.shutdown(ShutdownMode::Normal)).unwrap();
    }
}

/// Starts an engine with `config` on this thread. Returns its I/O backend, the
/// setting that it has, and what it logs.
fn io_backend_of(config: Config) -> (String, CfgValue, String) {
    let mut got = None;
    let log = Logged::of(tracing::Level::WARN, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        got = Some(rt.block_on(async {
            let e = Engine::startup(config, None).await.unwrap();
            let backend = format!("{:?}", e.srv().unwrap().backend);
            let setting = e.cfg_get("io_backend").unwrap();
            e.shutdown(ShutdownMode::Normal).await.unwrap();
            (backend, setting)
        }));
    });
    let (backend, setting) = got.unwrap();
    (backend, setting, log)
}

/// The variable chooses the backend. Where `io_uring` can't be used, the
/// engine takes `std` and says so.
#[test]
fn the_engine_takes_the_io_backend_of_the_setting() {
    if std::env::var("INNODB_IO_BACKEND").is_ok() {
        // It is stronger than the setting.
        return;
    }
    for name in ["std", "io_uring"] {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config_in(dir.path());
        c.set_text("io_backend", name).unwrap();
        let (backend, setting, log) = io_backend_of(c);
        assert_eq!(setting, CfgValue::Text(name.into()));
        let can = name == "io_uring" && uring_backend().is_ok();
        assert_eq!(backend != "StdIoBackend", can, "{name}: {backend}");
        let says_so = log.contains("io_uring unavailable");
        assert_eq!(says_so, name == "io_uring" && !can, "{log}");
    }
}

/// `INNODB_IO_BACKEND` is stronger than the setting, but not than a backend
/// that a test names. A wrong value lets the start fail. In a process of its
/// own, because the environment is that of all tests.
#[test]
fn the_io_backend_of_the_environment() {
    const CHILD: &str = "INNODB_TEST_IO_BACKEND_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for value in ["io_uring", "wrong"] {
            let me = std::env::current_exe().unwrap();
            let out = std::process::Command::new(me)
                .args(["--exact", "--nocapture"])
                .arg("api::api0_tests::the_io_backend_of_the_environment")
                .env(CHILD, "1")
                .env("INNODB_IO_BACKEND", value)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{value}: {out:?}");
            assert!(text.contains("1 passed"), "{text}");
        }
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let c = config_in(dir.path());
    let rt = tokio::runtime::Runtime::new().unwrap();
    if std::env::var("INNODB_IO_BACKEND").unwrap() == "wrong" {
        let e = rt.block_on(Engine::startup(c, None)).err().unwrap();
        assert_eq!(e, DbErr::InvalidInput);
        return;
    }
    let (_, setting, log) = io_backend_of(c.clone());
    assert_eq!(setting, CfgValue::Text("io_uring".into()));
    let says_so = log.contains("io_uring unavailable");
    assert_eq!(says_so, uring_backend().is_err(), "{log}");
    let own = FsyncCounter::default();
    rt.block_on(async {
        let start = Engine::startup_with_backend(c, None, None, own.backend());
        let e = start.await.unwrap();
        let backend = format!("{:?}", e.srv().unwrap().backend);
        assert!(backend.starts_with("FsyncCounter"), "{backend}");
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// A system that forbids `io_uring`, or its use after the setup, as containers
/// do with a filter for system calls: the engine takes `std` and says so. In a
/// process of its own, because nothing can take the filter away again.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_system_that_forbids_io_uring() {
    const CHILD: &str = "INNODB_TEST_FORBID";
    let Ok(what) = std::env::var(CHILD) else {
        for what in ["setup EPERM", "setup ENOSYS", "enter EPERM"] {
            let me = std::env::current_exe().unwrap();
            let out = std::process::Command::new(me)
                .args(["--exact", "--nocapture"])
                .arg("api::api0_tests::a_system_that_forbids_io_uring")
                .env(CHILD, what)
                .env("INNODB_IO_BACKEND", "io_uring")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{what}: {out:?}");
            assert!(text.contains("1 passed"), "{text}");
        }
        return;
    };
    let (call, error) = match &what[..] {
        "setup EPERM" => (libc::SYS_io_uring_setup, libc::EPERM),
        "setup ENOSYS" => (libc::SYS_io_uring_setup, libc::ENOSYS),
        _ => (libc::SYS_io_uring_enter, libc::EPERM),
    };
    let op = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let mut filter = [
        // The number of the call, the first field of `seccomp_data`.
        op((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0, 0, 0),
        op(
            (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            0,
            1,
            call as u32,
        ),
        op(
            (libc::BPF_RET | libc::BPF_K) as u16,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | error as u32,
        ),
        op(
            (libc::BPF_RET | libc::BPF_K) as u16,
            0,
            0,
            libc::SECCOMP_RET_ALLOW,
        ),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the kernel copies the program, which lives during the call. The
    // filter counts for this thread and those that it starts.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        let mode = libc::SECCOMP_MODE_FILTER;
        assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, mode, &program), 0);
    }
    let dir = tempfile::tempdir().unwrap();
    let (backend, setting, log) = io_backend_of(config_in(dir.path()));
    assert_eq!(backend, "StdIoBackend");
    assert_eq!(setting, CfgValue::Text("io_uring".into()));
    assert!(log.contains("io_uring unavailable"), "{log}");
}
