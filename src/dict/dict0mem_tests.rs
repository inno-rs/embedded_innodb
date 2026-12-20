//! Tests of the 1.0.6 in-memory dictionary objects and the cache.

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use crate::{
        data::data0types::{
            DATA_BINARY, DATA_BLOB, DATA_CHAR, DATA_INT, DATA_NOT_NULL,
            DATA_ROLL_PTR, DATA_ROW_ID, DATA_SYS, DATA_TRX_ID, DATA_UNSIGNED,
            DATA_VARCHAR,
        },
        dict::{
            dict0dict::{DictSys, dict_foreign_find_index},
            dict0err::DictErr,
            dict0mem::*,
        },
    };

    const NN: u32 = DATA_NOT_NULL as u32;

    /// `t1(c1 INT NOT NULL, c2 VARCHAR(10), c3 CHAR(20) NOT NULL,
    /// c4 BLOB)`, COMPACT, id 11.
    fn t1() -> DictTable {
        let mut t = DictTable::new("db/t1", 0, 4, DICT_TF_COMPACT);
        t.id = 11;
        t.add_col("c1", DATA_INT as u32, NN | DATA_UNSIGNED as u32, 4);
        t.add_col("c2", DATA_VARCHAR as u32, 0, 10);
        t.add_col("c3", DATA_CHAR as u32, NN, 20);
        t.add_col("c4", DATA_BLOB as u32, 0, 0);
        t
    }

    fn proto(name: &str, type_: u32, fields: &[(&str, usize)]) -> DictIndex {
        let mut i =
            DictIndex::new_proto("db/t1", name, 0, type_, fields.len());
        for (f, p) in fields {
            i.add_field(*f, *p);
        }
        i
    }

    fn names(index: &DictIndex) -> Vec<String> {
        index.fields.iter().map(|f| f.name.to_string()).collect()
    }

    #[test]
    fn system_columns_are_last() {
        let sys = DictSys::new();
        let t = sys.table_add_to_cache(t1()).unwrap();
        assert_eq!(t.n_cols(), 7);
        assert_eq!(t.n_def(), 7);
        assert_eq!(t.n_user_cols(), 4);
        let n: Vec<_> = (0..7).map(|i| t.col_name(i).to_string()).collect();
        assert_eq!(
            n,
            ["c1", "c2", "c3", "c4", "DB_ROW_ID", "DB_TRX_ID", "DB_ROLL_PTR"]
        );
        assert_eq!(t.sys_col_no(DATA_ROW_ID), 4);
        let roll = t.sys_col(DATA_ROLL_PTR);
        assert_eq!(roll.mtype as usize, DATA_SYS);
        assert_eq!(roll.prtype, (DATA_ROLL_PTR | DATA_NOT_NULL) as u32);
        assert_eq!(roll.len, 7);
        assert!(t.cached);
        // The BLOB column makes the rows big.
        assert!(t.big_rows);
        for (i, c) in t.cols.iter().enumerate() {
            assert_eq!(c.ind, i);
        }
    }

    #[test]
    fn big_rows_threshold() {
        let sys = DictSys::new();
        let mut t = DictTable::new("db/small", 0, 1, 0);
        t.id = 20;
        t.add_col("a", DATA_VARCHAR as u32, 0, 1000);
        // 1000 + 6 + 6 + 7 = 1019 < 1024.
        assert!(!sys.table_add_to_cache(t).unwrap().big_rows);
        let mut t = DictTable::new("db/big", 0, 1, 0);
        t.id = 21;
        t.add_col("a", DATA_VARCHAR as u32, 0, 1005);
        assert!(sys.table_add_to_cache(t).unwrap().big_rows);
    }

    #[test]
    fn clustered_unique_index() {
        let sys = DictSys::new();
        sys.table_add_to_cache(t1()).unwrap();
        let mut p =
            proto("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0)]);
        p.id = 15;
        let i = sys.index_add_to_cache(11, p, 3, true).unwrap();
        assert_eq!(
            names(&i),
            ["c1", "DB_TRX_ID", "DB_ROLL_PTR", "c2", "c3", "c4"]
        );
        assert_eq!(i.n_user_defined_cols, 1);
        assert_eq!(i.n_uniq, 1);
        assert_eq!(i.n_fields, 6);
        assert_eq!(i.n_def, 6);
        // c1 is a 4-byte INT: DB_TRX_ID starts at offset 4.
        assert_eq!(i.trx_id_offset, 4);
        // c2 and c4 are nullable.
        assert_eq!(i.n_nullable, 2);
        assert_eq!(i.page, 3);
        assert!(i.comp && i.cached);
        assert_eq!(i.table_id, 11);
        assert_eq!(i.stat_n_diff_key_vals, vec![100, 100]);
        // fixed_len: INT 4, sys columns, VARCHAR 0, CHAR 20, BLOB 0.
        let fixed: Vec<_> = i.fields.iter().map(|f| f.fixed_len).collect();
        assert_eq!(fixed, [4, 6, 7, 0, 20, 0]);
        let t = sys.table_check_if_in_cache(b"db/t1").unwrap();
        assert!(t.col(0).ord_part);
        assert!(!t.col(1).ord_part);
        assert_eq!(t.nth_col_pos(2), Some(4));
        assert_eq!(i.sys_col_pos(&t, DATA_TRX_ID), Some(1));
        assert_eq!(i.sys_col_pos(&t, DATA_ROW_ID), None);
        assert!(t.col_in_clustered_key(0));
        assert!(!t.col_in_clustered_key(2));
    }

    #[test]
    fn generated_clustered_index() {
        let sys = DictSys::new();
        sys.table_add_to_cache(t1()).unwrap();
        let mut p = proto(GEN_CLUST_INDEX, DICT_CLUSTERED, &[]);
        p.id = 15;
        let i = sys.index_add_to_cache(11, p, 3, true).unwrap();
        assert_eq!(
            names(&i),
            ["DB_ROW_ID", "DB_TRX_ID", "DB_ROLL_PTR", "c1", "c2", "c3", "c4"]
        );
        assert_eq!(i.n_uniq, 1);
        assert_eq!(i.n_user_defined_cols, 0);
        assert_eq!(i.trx_id_offset, 6);
        let t = sys.table_check_if_in_cache(b"db/t1").unwrap();
        assert!(t.sys_col(DATA_ROW_ID).ord_part);
        assert!(!t.col(0).ord_part);
    }

    #[test]
    fn clustered_non_unique_and_prefix() {
        let sys = DictSys::new();
        sys.table_add_to_cache(t1()).unwrap();
        // A non-unique clustered index on a prefix of c3.
        let p = proto("PK", DICT_CLUSTERED, &[("c3", 5)]);
        let i = sys.index_add_to_cache(11, p, 3, true).unwrap();
        // c3 is only a prefix, so it is added again as a whole column.
        assert_eq!(
            names(&i),
            [
                "c3",
                "DB_ROW_ID",
                "DB_TRX_ID",
                "DB_ROLL_PTR",
                "c1",
                "c2",
                "c3",
                "c4"
            ]
        );
        assert_eq!(i.n_uniq, 2);
        assert_eq!(i.fields[0].fixed_len, 5);
        assert_eq!(i.trx_id_offset, 0);
    }

    #[test]
    fn trx_id_offset_variable_key() {
        let sys = DictSys::new();
        sys.table_add_to_cache(t1()).unwrap();
        let p =
            proto("PK", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0), ("c2", 0)]);
        let i = sys.index_add_to_cache(11, p, 3, true).unwrap();
        assert_eq!(i.trx_id_offset, 0);
        assert_eq!(i.n_uniq, 2);
    }

    #[test]
    fn secondary_indexes() {
        let sys = DictSys::new();
        sys.table_add_to_cache(t1()).unwrap();
        let mut p = proto(
            "PRIMARY",
            DICT_CLUSTERED | DICT_UNIQUE,
            &[("c3", 0), ("c1", 0)],
        );
        p.id = 15;
        sys.index_add_to_cache(11, p, 3, true).unwrap();

        // Non-unique on c2: c2 + the clustered key (c3, c1).
        let mut s = proto("s1", 0, &[("c2", 0)]);
        s.id = 16;
        let s = sys.index_add_to_cache(11, s, 4, true).unwrap();
        assert_eq!(names(&s), ["c2", "c3", "c1"]);
        assert_eq!(s.n_uniq, 3);
        assert_eq!(s.n_fields, 3);
        assert_eq!(s.n_user_defined_cols, 1);
        assert_eq!(s.n_unique_in_tree(), 3);

        // Unique on c1: only c3 is added; n_uniq is the user field count.
        let mut u = proto("u1", DICT_UNIQUE, &[("c1", 0)]);
        u.id = 17;
        let u = sys.index_add_to_cache(11, u, 5, true).unwrap();
        assert_eq!(names(&u), ["c1", "c3"]);
        assert_eq!(u.n_uniq, 1);

        // A prefix of c3 does not count as containing c3.
        let mut x = proto("x1", 0, &[("c3", 4)]);
        x.id = 18;
        let x = sys.index_add_to_cache(11, x, 6, true).unwrap();
        assert_eq!(names(&x), ["c3", "c3", "c1"]);
        assert_eq!(x.fields[0].prefix_len, 4);
        assert_eq!(x.fields[1].prefix_len, 0);

        let t = sys.table_check_if_in_cache(b"db/t1").unwrap();
        assert_eq!(t.indexes.len(), 4);
        assert_eq!(t.index_on_name(b"u1").unwrap().id, 17);
        assert!(t.index_on_name(b"U1").is_none());
        let (tt, ii) = sys.index_find_on_id(18).unwrap();
        assert_eq!((tt.id, ii.name.to_string()), (11, "x1".into()));
        assert!(sys.index_find_on_id(99).is_none());
        // nth_field_pos: field 0 of x (prefix 4 of c3) can be built from
        // field 0 of the clustered index (whole c3).
        assert_eq!(t.indexes[0].nth_field_pos(&x, 0), Some(0));
        assert_eq!(x.nth_field_pos(&t.indexes[0], 0), Some(1));
    }

    #[test]
    fn index_errors() {
        let sys = DictSys::new();
        sys.table_add_to_cache(t1()).unwrap();
        // A secondary index before the clustered index.
        let s = proto("s", 0, &[("c1", 0)]);
        assert_eq!(
            sys.index_add_to_cache(11, s, 4, true).unwrap_err(),
            DictErr::Corruption
        );
        // Unknown column.
        let p = proto("PK", DICT_CLUSTERED | DICT_UNIQUE, &[("nope", 0)]);
        assert_eq!(
            sys.index_add_to_cache(11, p, 4, true).unwrap_err(),
            DictErr::Corruption
        );
        let p = proto("PK", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0)]);
        sys.index_add_to_cache(11, p, 4, true).unwrap();
        // Two clustered indexes.
        let p = proto("PK2", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0)]);
        assert!(sys.index_add_to_cache(11, p, 4, true).is_err());
        // No such table.
        let s = proto("s", 0, &[("c1", 0)]);
        assert_eq!(
            sys.index_add_to_cache(99, s, 4, true).unwrap_err(),
            DictErr::TableNotFound
        );
    }

    #[test]
    fn too_big_for_tree() {
        let sys = DictSys::new();
        let mut t = DictTable::new("db/wide", 0, 3, DICT_TF_COMPACT);
        t.id = 30;
        t.add_col("a", DATA_CHAR as u32, NN, 4100);
        t.add_col("b", DATA_CHAR as u32, NN, 4100);
        t.add_col("c", DATA_BINARY as u32, 0, 9000);
        sys.table_add_to_cache(t).unwrap();
        // a + b = 8200 bytes > half a page (8126).
        let mut p = DictIndex::new_proto(
            "db/wide",
            "PK",
            0,
            DICT_CLUSTERED | DICT_UNIQUE,
            2,
        );
        p.add_field("a", 0);
        p.add_field("b", 0);
        assert_eq!(
            sys.index_add_to_cache(30, p.clone(), 3, true).unwrap_err(),
            DictErr::TooBigRecord
        );
        // Not strict (as when loading): accepted.
        sys.index_add_to_cache(30, p, 3, false).unwrap();
    }

    /// On a compressed page smaller than `UNIV_PAGE_SIZE` the limits come
    /// from `page_zip_empty_size` (node pointers: half of it).
    #[test]
    fn too_big_for_tree_compressed() {
        use crate::dict::dict0mem::{
            DICT_TF_FORMAT_SHIFT, DICT_TF_FORMAT_ZIP, DICT_TF_ZSSIZE_SHIFT,
        };
        let check = |ssize: u32, len: u32| {
            let flags = DICT_TF_COMPACT
                | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT)
                | (ssize << DICT_TF_ZSSIZE_SHIFT);
            let sys = DictSys::new();
            let mut t = DictTable::new("db/z", 5, 1, flags);
            t.id = 31;
            t.add_col("a", DATA_CHAR as u32, NN, len);
            sys.table_add_to_cache(t).unwrap();
            let mut p = DictIndex::new_proto(
                "db/z",
                "PK",
                0,
                DICT_CLUSTERED | DICT_UNIQUE,
                1,
            );
            p.add_field("a", 0);
            sys.index_add_to_cache(31, p, 3, true).map(|_| ())
        };
        // 1 KiB: a 500-byte key does not fit twice in a node pointer
        // page; 100 bytes do.
        assert_eq!(check(1, 500).unwrap_err(), DictErr::TooBigRecord);
        check(1, 100).unwrap();
        // 2 KiB and 16 KiB (the uncompressed limits) take it.
        check(2, 500).unwrap();
        check(5, 4000).unwrap();
        assert_eq!(check(5, 8200).unwrap_err(), DictErr::TooBigRecord);
    }

    #[test]
    fn cache_duplicates_rejected() {
        let sys = DictSys::new();
        let a = sys.table_add_to_cache(t1()).unwrap();
        let mut same_name = t1();
        same_name.id = 12;
        assert_eq!(
            sys.table_add_to_cache(same_name).unwrap_err(),
            DictErr::DuplicateKey
        );
        let mut same_id = t1();
        same_id.name = "db/other".into();
        assert_eq!(
            sys.table_add_to_cache(same_id).unwrap_err(),
            DictErr::DuplicateKey
        );
        // The cached table was not replaced.
        let b = sys.table_get_on_id_in_cache(11).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        assert!(sys.table_check_if_in_cache(b"db/other").is_none());
        assert_eq!(sys.n_tables(), 1);
    }

    #[test]
    fn rename_change_id_remove() {
        let sys = DictSys::new();
        sys.table_add_to_cache(t1()).unwrap();
        let mut t2 = t1();
        t2.id = 12;
        t2.name = "db/t2".into();
        sys.table_add_to_cache(t2).unwrap();
        let p = proto("PK", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0)]);
        sys.index_add_to_cache(11, p, 3, true).unwrap();

        assert_eq!(
            sys.table_rename_in_cache(11, b"db/t2", true).unwrap_err(),
            DictErr::DuplicateKey
        );
        sys.table_rename_in_cache(11, b"db/t3", true).unwrap();
        assert!(sys.table_check_if_in_cache(b"db/t1").is_none());
        let t = sys.table_check_if_in_cache(b"db/t3").unwrap();
        assert_eq!(t.id, 11);
        assert_eq!(t.indexes[0].table_name, "db/t3");

        sys.table_change_id_in_cache(11, 40).unwrap();
        assert!(sys.table_get_on_id_in_cache(11).is_none());
        let t = sys.table_get_on_id_in_cache(40).unwrap();
        assert_eq!(t.name, "db/t3");
        assert_eq!(t.indexes[0].table_id, 40);
        assert_eq!(sys.table_check_if_in_cache(b"db/t3").unwrap().id, 40);
        assert_eq!(
            sys.table_change_id_in_cache(40, 12).unwrap_err(),
            DictErr::DuplicateKey
        );

        let removed = sys.table_remove_from_cache(40).unwrap();
        assert_eq!(removed.name, "db/t3");
        assert!(sys.table_check_if_in_cache(b"db/t3").is_none());
        assert_eq!(sys.n_tables(), 1);
        assert_eq!(
            sys.table_remove_from_cache(40).unwrap_err(),
            DictErr::TableNotFound
        );
        let lru: Vec<_> = sys.tables_lru().iter().map(|t| t.id).collect();
        assert_eq!(lru, [12]);
    }

    #[test]
    fn handle_counts_shared_between_snapshots() {
        let sys = DictSys::new();
        sys.table_add_to_cache(t1()).unwrap();
        let t = sys.table_get_cached(b"db/t1", true).unwrap();
        assert_eq!(t.shared.n_handles_opened(), 1);
        // A new snapshot (after adding an index) shares the counter.
        let p = proto("PK", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0)]);
        sys.index_add_to_cache(11, p, 3, true).unwrap();
        let t2 = sys.table_check_if_in_cache(b"db/t1").unwrap();
        assert!(!std::sync::Arc::ptr_eq(&t, &t2));
        assert_eq!(t2.shared.n_handles_opened(), 1);
        sys.table_decrement_handle_count(&t2);
        assert_eq!(t.shared.n_handles_opened(), 0);
        // The old snapshot is unchanged.
        assert!(t.indexes.is_empty());
    }

    #[test]
    #[should_panic(expected = "underflow")]
    fn handle_count_underflow_panics() {
        let sys = DictSys::new();
        let t = sys.table_add_to_cache(t1()).unwrap();
        sys.table_decrement_handle_count(&t);
    }

    #[test]
    fn reserved_column_names() {
        assert!(DictSys::col_name_is_reserved(b"DB_ROW_ID"));
        assert!(DictSys::col_name_is_reserved(b"db_trx_id"));
        assert!(DictSys::col_name_is_reserved(b"Db_Roll_Ptr"));
        assert!(!DictSys::col_name_is_reserved(b"DB_ROW"));
    }

    #[test]
    fn name_helpers() {
        assert_eq!(dict_get_db_name_len(b"db/t"), 2);
        assert_eq!(dict_remove_db_name(b"db/t"), b"t");
        assert!(dict_tables_have_same_db(b"db/a", b"db/b"));
        assert!(!dict_tables_have_same_db(b"db/a", b"dc/b"));
        assert!(!dict_tables_have_same_db(b"x", b"x"));
        let mut n = vec![TEMP_INDEX_PREFIX];
        n.extend_from_slice(b"idx");
        let n = DictName::from(n);
        assert_eq!(n.len(), 4);
        assert!(n.starts_with(&[0xFF]));
    }

    #[test]
    fn flags() {
        assert_eq!(DICT_TF_FORMAT_MASK, 0x20);
        assert_eq!(DICT_TF_ZSSIZE_MASK, 0x1E);
        let mut t = DictTable::new(
            "db/z",
            0,
            0,
            DICT_TF_COMPACT
                | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT)
                | (4 << DICT_TF_ZSSIZE_SHIFT),
        );
        assert_eq!(t.zip_size(), 8192);
        assert_eq!(t.format(), DICT_TF_FORMAT_ZIP);
        assert!(t.is_comp());
        t.flags = 0;
        assert_eq!(t.zip_size(), 0);
        assert_eq!(page_free_space_of_empty(false), 16247);
        assert_eq!(page_free_space_of_empty(true), 16252);
    }

    /// `cmp_cols_are_equal`: which column types a constraint may pair.
    #[test]
    fn foreign_key_column_types() {
        use crate::{
            data::data0types::{
                DATA_BINARY, DATA_BINARY_TYPE, DATA_BLOB, DATA_FIXBINARY,
                DATA_INT, DATA_UNSIGNED, DATA_VARCHAR,
            },
            dict::dict0dict::cmp_cols_are_equal,
        };
        let col = |mtype: usize, prtype: usize, len: u32| DictCol {
            mtype: mtype as u32,
            prtype: prtype as u32,
            len,
            mbminlen: 0,
            mbmaxlen: 0,
            ind: 0,
            ord_part: false,
        };
        let latin1 = 8 << 16;
        let utf8 = 33 << 16;
        let vc = |cs| col(DATA_VARCHAR, cs, 10);
        assert!(cmp_cols_are_equal(&vc(latin1), &vc(latin1), true));
        assert!(!cmp_cols_are_equal(&vc(latin1), &vc(utf8), true));
        assert!(cmp_cols_are_equal(&vc(latin1), &vc(utf8), false));
        // Text BLOB and VARCHAR are both non-binary strings.
        assert!(cmp_cols_are_equal(&col(DATA_BLOB, 0, 0), &vc(0), true));
        // Binary strings of any kind.
        let bin_blob = col(DATA_BLOB, DATA_BINARY_TYPE, 0);
        assert!(cmp_cols_are_equal(
            &col(DATA_FIXBINARY, 0, 4),
            &col(DATA_BINARY, 0, 9),
            true
        ));
        assert!(cmp_cols_are_equal(&bin_blob, &col(DATA_BINARY, 0, 9), true));
        assert!(!cmp_cols_are_equal(&bin_blob, &vc(0), true));
        // Integers: same signedness and length.
        let int = |p, l| col(DATA_INT, p, l);
        assert!(cmp_cols_are_equal(&int(0, 4), &int(0, 4), true));
        assert!(!cmp_cols_are_equal(&int(DATA_UNSIGNED, 4), &int(0, 4), true));
        assert!(!cmp_cols_are_equal(&int(0, 4), &int(0, 8), true));
        assert!(!cmp_cols_are_equal(&int(0, 4), &vc(0), true));
    }

    #[test]
    fn foreign_keys_in_cache() {
        let sys = DictSys::new();
        let mut parent = t1();
        parent.name = "db/parent".into();
        sys.table_add_to_cache(parent).unwrap();
        let mut p = DictIndex::new_proto(
            "db/parent",
            "PRIMARY",
            0,
            DICT_CLUSTERED | DICT_UNIQUE,
            1,
        );
        p.add_field("c1", 0);
        sys.index_add_to_cache(11, p, 3, true).unwrap();
        let mut child = t1();
        child.id = 12;
        child.name = "db/child".into();
        sys.table_add_to_cache(child).unwrap();
        let mut p = DictIndex::new_proto(
            "db/child",
            "PRIMARY",
            0,
            DICT_CLUSTERED | DICT_UNIQUE,
            1,
        );
        p.add_field("c3", 0);
        sys.index_add_to_cache(12, p, 4, true).unwrap();
        let mut s = DictIndex::new_proto("db/child", "fk", 0, 0, 1);
        s.add_field("c1", 0);
        sys.index_add_to_cache(12, s, 5, true).unwrap();

        let f = DictForeign {
            id: "db/child_ibfk_1".into(),
            n_fields: 1,
            type_: DICT_FOREIGN_ON_DELETE_CASCADE,
            foreign_table_name: "db/child".into(),
            foreign_col_names: vec!["C1".into()],
            referenced_table_name: "db/parent".into(),
            referenced_col_names: vec!["c1".into()],
            foreign_index: None,
            referenced_index: None,
        };
        sys.foreign_add_to_cache(f, true).unwrap();
        let f = sys.foreign_get(b"db/child_ibfk_1").unwrap();
        assert_eq!(f.foreign_index.unwrap(), "fk");
        assert_eq!(f.referenced_index.unwrap(), "PRIMARY");
        let parent = sys.table_check_if_in_cache(b"db/parent").unwrap();
        assert_eq!(parent.referenced_list.len(), 1);
        assert_eq!(
            sys.table_referenced_by_other(&parent, false).unwrap(),
            "db/child"
        );
        assert!(sys.table_referenced_by_other(&parent, true).is_none());
        let child = sys.table_check_if_in_cache(b"db/child").unwrap();
        assert_eq!(child.foreign_list.len(), 1);
        assert!(
            dict_foreign_find_index(&child, &["c3".into()], None, true, false)
                .is_some()
        );

        // Renaming the child renames the generated constraint id.
        sys.table_rename_in_cache(12, b"db2/kid", true).unwrap();
        assert!(sys.foreign_get(b"db/child_ibfk_1").is_none());
        let f = sys.foreign_get(b"db2/kid_ibfk_1").unwrap();
        assert_eq!(f.foreign_table_name, "db2/kid");
        let parent = sys.table_check_if_in_cache(b"db/parent").unwrap();
        assert_eq!(
            parent.referenced_list,
            vec![DictName::from("db2/kid_ibfk_1")]
        );

        // Dropping the child removes the constraint from both tables.
        sys.table_remove_from_cache(12).unwrap();
        assert!(sys.foreign_get(b"db2/kid_ibfk_1").is_none());
        let parent = sys.table_check_if_in_cache(b"db/parent").unwrap();
        assert!(parent.referenced_list.is_empty());
    }

    #[tokio::test]
    async fn latches() {
        let sys = std::sync::Arc::new(DictSys::new());
        let x = sys.lock_data_dictionary().await;
        assert!(x.is_exclusive());
        // The mutex and S latch are not available while X is held.
        let s2 = sys.clone();
        let waiter = tokio::spawn(async move {
            let s = s2.freeze_data_dictionary().await;
            assert!(!s.is_exclusive());
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                sys.mutex_enter()
            )
            .await
            .is_err()
        );
        drop(x);
        waiter.await.unwrap();
        let _m = sys.mutex_enter().await;
    }

    // -----------------------------------------------------------------------
    // Property tests.

    #[derive(Debug, Clone)]
    struct ColSpec {
        mtype: usize,
        not_null: bool,
        len: u32,
    }

    fn col_spec() -> impl Strategy<Value = ColSpec> {
        (
            prop_oneof![
                Just(DATA_INT),
                Just(DATA_VARCHAR),
                Just(DATA_CHAR),
                Just(DATA_BINARY),
                Just(DATA_BLOB)
            ],
            any::<bool>(),
            1u32..300,
        )
            .prop_map(|(mtype, not_null, len)| ColSpec {
                mtype,
                not_null,
                len: match mtype {
                    DATA_INT => 4,
                    DATA_BLOB => 0,
                    _ => len,
                },
            })
    }

    /// Columns, clustered-unique flag, clustered fields and secondary
    /// index fields, as `(column, prefix_len)`.
    type TableSpec =
        (Vec<ColSpec>, bool, Vec<(usize, usize)>, Vec<Vec<(usize, usize)>>);

    fn table_spec() -> impl Strategy<Value = TableSpec> {
        prop::collection::vec(col_spec(), 1..8).prop_flat_map(|cols| {
            let n = cols.len();
            let field = (0..n, prop_oneof![3 => Just(0usize), 1 => 1usize..8]);
            (
                Just(cols),
                any::<bool>(),
                prop::collection::vec(field.clone(), 0..3),
                prop::collection::vec(
                    prop::collection::vec(field, 1..4),
                    0..3,
                ),
            )
        })
    }

    fn build(
        cols: &[ColSpec],
        unique: bool,
        clust: &[(usize, usize)],
        secs: &[Vec<(usize, usize)>],
    ) -> Option<std::sync::Arc<DictTable>> {
        let sys = DictSys::new();
        let mut t = DictTable::new("db/p", 0, cols.len(), DICT_TF_COMPACT);
        t.id = 11;
        for (i, c) in cols.iter().enumerate() {
            let prtype = if c.not_null { NN } else { 0 };
            t.add_col(format!("c{i}"), c.mtype as u32, prtype, c.len);
        }
        sys.table_add_to_cache(t).unwrap();
        // Column prefixes are only for string columns.
        // A column appears at most once in an index
        // (DB_COL_APPEARS_TWICE_IN_INDEX in the API).
        let fix =
            |v: &[(usize, usize)]| {
                let mut seen = std::collections::HashSet::new();
                v.iter()
                    .filter(|(c, _)| seen.insert(*c))
                    .map(|&(c, p)| {
                        if cols[c].mtype == DATA_INT { (c, 0) } else { (c, p) }
                    })
                    .collect::<Vec<_>>()
            };
        let clust = fix(clust);
        let ty = if clust.is_empty() {
            DICT_CLUSTERED
        } else if unique {
            DICT_CLUSTERED | DICT_UNIQUE
        } else {
            DICT_CLUSTERED
        };
        let mut p = DictIndex::new_proto("db/p", "PK", 0, ty, clust.len());
        for &(c, pl) in &clust {
            p.add_field(format!("c{c}"), pl);
        }
        p.id = 100;
        sys.index_add_to_cache(11, p, 3, false).ok()?;
        for (k, s) in secs.iter().enumerate() {
            let s = fix(s);
            let mut p = DictIndex::new_proto(
                "db/p",
                format!("s{k}"),
                0,
                if k % 2 == 0 { 0 } else { DICT_UNIQUE },
                s.len(),
            );
            for &(c, pl) in &s {
                p.add_field(format!("c{c}"), pl);
            }
            p.id = 101 + k as u64;
            sys.index_add_to_cache(11, p, 4, false).ok()?;
        }
        sys.table_get_on_id_in_cache(11)
    }

    proptest! {
        #[test]
        fn internal_index_invariants(
            (cols, unique, clust, secs) in table_spec()
        ) {
            let Some(t) = build(&cols, unique, &clust, &secs) else {
                return Ok(());
            };
            let ci = &t.indexes[0];
            prop_assert!(ci.is_clust());
            prop_assert_eq!(ci.n_fields, ci.fields.len());
            prop_assert_eq!(ci.n_def, ci.n_fields);
            prop_assert!(ci.n_uniq <= ci.n_fields);
            // Every column appears as a whole field of the clustered index,
            // except DB_ROW_ID of a unique one.
            for c in 0..t.n_cols() {
                let whole = ci.fields.iter().filter(
                    |f| f.col_no == Some(c) && f.prefix_len == 0).count();
                let expect = if c == t.sys_col_no(DATA_ROW_ID)
                    && ci.is_unique() { 0 } else { 1 };
                prop_assert_eq!(whole, expect, "column {}", c);
            }
            // The system fields follow the unique prefix.
            let trx = ci.sys_col_pos(&t, DATA_TRX_ID).unwrap();
            prop_assert_eq!(ci.sys_col_pos(&t, DATA_ROLL_PTR), Some(trx + 1));
            prop_assert_eq!(trx, ci.n_uniq);
            // trx_id_offset is the sum of the fixed sizes before DB_TRX_ID,
            // or 0 if one of them is variable or a prefix.
            let fixed: Option<usize> = ci.fields[..trx].iter().map(|f| {
                let s = f.col().fixed_size(true);
                (s != 0 && f.prefix_len == 0).then_some(s)
            }).sum();
            prop_assert_eq!(ci.trx_id_offset, fixed.unwrap_or(0));
            // Ordering columns are flagged.
            for f in &ci.fields[..ci.n_uniq] {
                prop_assert!(t.col(f.col().ind).ord_part);
            }
            let n_nullable = ci.fields.iter().filter(
                |f| !f.col().is_not_null()).count();
            prop_assert_eq!(ci.n_nullable, n_nullable);
            for si in &t.indexes[1..] {
                prop_assert!(!si.is_clust());
                prop_assert_eq!(si.n_fields, si.fields.len());
                // Every clustered key field can be found in the secondary
                // index (the row can be located from a secondary entry).
                for k in 0..ci.n_uniq {
                    let cf = &ci.fields[k];
                    let found = si.fields.iter().any(|f| f.col_no == cf.col_no
                        && (f.prefix_len == cf.prefix_len || f.prefix_len == 0));
                    prop_assert!(found, "clustered field {} missing", k);
                }
                if si.is_unique() {
                    prop_assert_eq!(si.n_uniq, si.n_user_defined_cols);
                } else {
                    prop_assert_eq!(si.n_uniq, si.n_fields);
                }
                for f in &si.fields {
                    prop_assert!(f.fixed_len <= DICT_MAX_INDEX_COL_LEN);
                    if f.prefix_len != 0 {
                        prop_assert!(f.fixed_len <= f.prefix_len);
                    }
                }
            }
        }

        #[test]
        fn cache_matches_model(ops in prop::collection::vec(
            (0u8..4, 0u64..6, 0u8..6), 1..60))
        {
            // Model: id -> name.
            let sys = DictSys::new();
            let mut model: HashMap<u64, String> = HashMap::new();
            for (op, id, n) in ops {
                let name = format!("db/t{n}");
                match op {
                    0 => {
                        let mut t = DictTable::new(name.as_str(), 0, 0, 0);
                        t.id = id;
                        let dup = model.contains_key(&id)
                            || model.values().any(|v| *v == name);
                        let r = sys.table_add_to_cache(t);
                        prop_assert_eq!(r.is_err(), dup);
                        if !dup { model.insert(id, name); }
                    }
                    1 => {
                        let r = sys.table_remove_from_cache(id);
                        prop_assert_eq!(r.is_ok(), model.remove(&id).is_some());
                    }
                    2 => {
                        let exists = model.contains_key(&id);
                        let taken = model.values().any(|v| *v == name);
                        let r = sys.table_rename_in_cache(id, name.as_bytes(), true);
                        if taken {
                            prop_assert_eq!(r.unwrap_err(), DictErr::DuplicateKey);
                        } else if !exists {
                            prop_assert_eq!(r.unwrap_err(), DictErr::TableNotFound);
                        } else {
                            prop_assert!(r.is_ok());
                            model.insert(id, name);
                        }
                    }
                    _ => {
                        let new_id = u64::from(n) + 10;
                        let r = sys.table_change_id_in_cache(id, new_id);
                        if model.contains_key(&new_id) {
                            prop_assert!(r.is_err());
                        } else if let Some(v) = model.remove(&id) {
                            prop_assert!(r.is_ok());
                            model.insert(new_id, v);
                        } else {
                            prop_assert!(r.is_err());
                        }
                    }
                }
                prop_assert_eq!(sys.n_tables(), model.len());
                prop_assert_eq!(sys.tables_lru().len(), model.len());
                for (id, name) in &model {
                    let t = sys.table_get_on_id_in_cache(*id).unwrap();
                    prop_assert_eq!(&t.name.to_string(), name);
                    let t2 = sys.table_check_if_in_cache(name.as_bytes()).unwrap();
                    prop_assert_eq!(t2.id, *id);
                }
            }
        }
    }
}
