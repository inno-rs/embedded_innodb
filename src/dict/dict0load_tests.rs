//! Loader tests over the in-memory system table store.

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        },
        task::{Context, Waker},
    };

    use rstest::rstest;

    use crate::{
        data::data0types::{
            DATA_BINARY, DATA_BLOB, DATA_CHAR, DATA_ENGLISH, DATA_INT,
            DATA_NOT_NULL, DATA_UNSIGNED, DATA_VARCHAR,
        },
        dict::{
            dict0boot::{
                DICT_HDR_ROW_ID_WRITE_MARGIN, DictHdrId, DictHdrSnapshot,
                DictHeaderOps, FspDictHeader, SYS_COLUMNS, SYS_FIELDS,
                SYS_FOREIGN, SYS_FOREIGN_COLS, SYS_INDEXES, SYS_TABLES,
                dict_boot,
            },
            dict0dict::DictSys,
            dict0err::{DictErr, DictResult},
            dict0load::{
                AssumeSpacesExist, DictFil, DictLoader, SysKey, SysTableReader,
            },
            dict0mem::*,
            dict0rec::*,
            dict0sysmem::MemSysTables,
        },
        fsp::{fsp0io::MemSpaces, fsp0sys::create_system_tablespace},
        fut::fut0fut::waiting,
        innodb::innodb0types::{DbErr, SpaceId},
        tests::test0rules::{Plant, plant},
    };

    const NN: u32 = DATA_NOT_NULL as u32;
    const SYS: SysCols = SysCols { trx_id: 0x501, roll_ptr: 0x80_0000_0110 };

    fn hdr() -> DictHdrSnapshot {
        DictHdrSnapshot {
            row_id: 300,
            table_id: 10,
            index_id: 10,
            mix_id: 10,
            roots: [8, 9, 10, 11, 12],
        }
    }

    async fn booted() -> DictSys {
        let sys = DictSys::new();
        dict_boot(&sys, &hdr()).await.unwrap();
        sys
    }

    fn cached(sys: &DictSys, name: &str) -> Arc<DictTable> {
        sys.table_check_if_in_cache(name.as_bytes()).unwrap()
    }

    /// What dict0crea writes for a new table: the SYS_TABLES row, the
    /// SYS_COLUMNS rows, and per index (prototype, root) the SYS_INDEXES
    /// row and the SYS_FIELDS rows.
    fn store_table(
        sys: &DictSys,
        mem: &MemSysTables,
        table: &DictTable,
        indexes: &[(DictIndex, u32)],
    ) {
        let st = cached(sys, SYS_TABLES);
        mem.insert(&st, SysTablesRow::from_table(table).to_rec(SYS)).unwrap();
        let sc = cached(sys, SYS_COLUMNS);
        for i in 0..table.n_user_cols() {
            mem.insert(&sc, SysColumnsRow::from_table(table, i).to_rec(SYS))
                .unwrap();
        }
        let si = cached(sys, SYS_INDEXES);
        let sf = cached(sys, SYS_FIELDS);
        for (index, page) in indexes {
            let mut row = SysIndexesRow::from_index(table.id, index);
            row.page_no = *page;
            mem.insert(&si, row.to_rec(SYS)).unwrap();
            for i in 0..index.n_fields {
                mem.insert(
                    &sf,
                    SysFieldsRow::from_index(index, i).to_rec(SYS),
                )
                .unwrap();
            }
        }
    }

    fn proto(
        table: &str,
        name: &str,
        id: u64,
        type_: u32,
        fields: &[(&str, usize)],
    ) -> DictIndex {
        let mut i = DictIndex::new_proto(table, name, 0, type_, fields.len());
        i.id = id;
        for (f, p) in fields {
            i.add_field(*f, *p);
        }
        i
    }

    /// `db/t1(a INT UNSIGNED NOT NULL, b VARCHAR(20), c BLOB, d CHAR(8)
    /// NOT NULL, e BINARY(4))`, COMPACT, with PRIMARY(a), unique u(d),
    /// non-unique s(b(5), d).
    fn t1() -> (DictTable, Vec<(DictIndex, u32)>) {
        let mut t = DictTable::new("db/t1", 5, 5, DICT_TF_COMPACT);
        t.id = 13;
        t.add_col("a", DATA_INT as u32, NN | DATA_UNSIGNED as u32, 4);
        t.add_col("b", DATA_VARCHAR as u32, 0, 20);
        t.add_col("c", DATA_BLOB as u32, 0, 0);
        t.add_col("d", DATA_CHAR as u32, NN, 8);
        t.add_col("e", DATA_BINARY as u32, 0, 4);
        let idx = vec![
            (
                proto(
                    "db/t1",
                    "PRIMARY",
                    15,
                    DICT_CLUSTERED | DICT_UNIQUE,
                    &[("a", 0)],
                ),
                3,
            ),
            (proto("db/t1", "u", 16, DICT_UNIQUE, &[("d", 0)]), 4),
            (proto("db/t1", "s", 17, 0, &[("b", 5), ("d", 0)]), 5),
        ];
        (t, idx)
    }

    #[tokio::test]
    async fn boot_tables() {
        let sys = booted().await;
        assert_eq!(sys.n_tables(), 4);
        let t = cached(&sys, SYS_TABLES);
        assert_eq!(t.id, 1);
        assert_eq!(t.n_cols(), 11);
        assert!(!t.is_comp());
        let names: Vec<_> =
            t.indexes[0].fields.iter().map(|f| f.name.to_string()).collect();
        assert_eq!(
            names,
            [
                "NAME",
                "DB_TRX_ID",
                "DB_ROLL_PTR",
                "ID",
                "N_COLS",
                "TYPE",
                "MIX_ID",
                "MIX_LEN",
                "CLUSTER_NAME",
                "SPACE"
            ]
        );
        assert_eq!(t.indexes[0].page, 8);
        assert_eq!((t.indexes[1].id, t.indexes[1].page), (5, 9));
        let names: Vec<_> =
            t.indexes[1].fields.iter().map(|f| f.name.to_string()).collect();
        assert_eq!(names, ["ID", "NAME"]);
        for (name, id, page, n) in [
            (SYS_COLUMNS, 2, 10, 9),
            (SYS_INDEXES, 3, 11, 9),
            (SYS_FIELDS, 4, 12, 5),
        ] {
            let t = cached(&sys, name);
            assert_eq!(t.id, id);
            assert_eq!(t.indexes[0].page, page);
            assert_eq!(t.indexes[0].n_fields, n, "{name}");
            assert_eq!(t.indexes[0].n_uniq, 2);
        }
        // Row id: 300 rounded up to 512, plus 256.
        let mut spaces = MemSpaces::new();
        spaces.create_space(0, 1024);
        waiting(&mut spaces, |io| create_system_tablespace(io, 1024))
            .await
            .unwrap();
        let h = FspDictHeader::new(spaces);
        assert_eq!(sys.get_new_row_id(&h).await.unwrap(), 768);
        // 768 is a multiple of the margin: it was written to the header.
        assert_eq!(h.read_header().await.unwrap().row_id, 768);
        assert_eq!(sys.get_new_row_id(&h).await.unwrap(), 769);
        assert_eq!(h.read_header().await.unwrap().row_id, 768);
        assert_eq!(DICT_HDR_ROW_ID_WRITE_MARGIN, 256);
        assert_eq!(h.get_new_id(DictHdrId::Table).await.unwrap(), 11);
        assert_eq!(h.get_new_id(DictHdrId::Index).await.unwrap(), 11);
        assert_eq!(
            h.get_new_id(DictHdrId::Row).await.unwrap_err(),
            DictErr::InvalidInput
        );
    }

    #[tokio::test]
    async fn load_table_round_trip() {
        let sys = booted().await;
        let mem = MemSysTables::new();
        let (t, idx) = t1();
        store_table(&sys, &mem, &t, &idx);
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        assert!(l.load_table(&g, b"db/none").await.unwrap().is_none());
        let lt = l.load_table(&g, b"db/t1").await.unwrap().unwrap();
        assert_eq!(lt.id, 13);
        assert_eq!(lt.space, 5);
        assert_eq!(lt.flags, DICT_TF_COMPACT);
        assert_eq!(lt.n_cols(), 8);
        // BINARY gets the binary collation when loaded.
        assert_eq!(lt.col(4).prtype, DATA_CLIENT_BINARY_CHARSET_COLL << 16);
        assert_eq!(lt.col(0).prtype, NN | DATA_UNSIGNED as u32);
        // The same table as one built directly in the cache.
        let direct = DictSys::new();
        direct.table_add_to_cache(t.clone()).unwrap();
        for (p, page) in &idx {
            direct.index_add_to_cache(13, p.clone(), *page, false).unwrap();
        }
        let dt = direct.table_get_on_id_in_cache(13).unwrap();
        assert_eq!(lt.col_names, dt.col_names);
        assert_eq!(lt.indexes.len(), 3);
        for (a, b) in lt.indexes.iter().zip(&dt.indexes) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.id, b.id);
            assert_eq!(a.page, b.page);
            assert_eq!(a.type_, b.type_);
            assert_eq!(a.n_uniq, b.n_uniq);
            assert_eq!(a.n_user_defined_cols, b.n_user_defined_cols);
            assert_eq!(a.trx_id_offset, b.trx_id_offset);
            let fa: Vec<_> = a
                .fields
                .iter()
                .map(|f| (f.name.clone(), f.prefix_len))
                .collect();
            let fb: Vec<_> = b
                .fields
                .iter()
                .map(|f| (f.name.clone(), f.prefix_len))
                .collect();
            assert_eq!(fa, fb);
        }
        // Lookups through the cache and by id.
        assert!(Arc::ptr_eq(
            &l.table_get_low(&g, b"db/t1").await.unwrap().unwrap(),
            &lt
        ));
        sys.table_remove_from_cache(13).unwrap();
        let by_id = l.table_get_on_id(&g, 13).await.unwrap().unwrap();
        assert_eq!(by_id.name, "db/t1");
        assert!(l.table_get_on_id(&g, 99).await.unwrap().is_none());
        let t = l.table_get(&g, b"db/t1", true).await.unwrap().unwrap();
        assert_eq!(t.shared.n_handles_opened(), 1);
    }

    #[tokio::test]
    async fn generated_clustered_index_and_redundant() {
        let sys = booted().await;
        let mem = MemSysTables::new();
        let mut t = DictTable::new("db/r", 0, 2, 0);
        t.id = 12;
        t.add_col("x", DATA_VARCHAR as u32, 0, 10);
        t.add_col("y", DATA_INT as u32, 0, 4);
        let idx = vec![(
            proto("db/r", GEN_CLUST_INDEX, 18, DICT_CLUSTERED, &[]),
            20,
        )];
        store_table(&sys, &mem, &t, &idx);
        let si = mem.records(3);
        assert_eq!(SysIndexesRow::from_rec(&si[0]).unwrap().n_fields, 0);
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        let lt = l.load_table(&g, b"db/r").await.unwrap().unwrap();
        assert_eq!(lt.flags, 0);
        let i = &lt.indexes[0];
        assert_eq!(i.fields[0].name, "DB_ROW_ID");
        assert_eq!(i.n_user_defined_cols, 0);
    }

    #[tokio::test]
    async fn table_flags_from_type_and_mix_len() {
        // DYNAMIC (COMPACT | FORMAT_ZIP) in its own space, and a
        // TEMPORARY table.
        let dynamic =
            DICT_TF_COMPACT | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT);
        let temp = DICT_TF_COMPACT | (DICT_TF2_TEMPORARY << DICT_TF2_SHIFT);
        for (space, flags, type_, mix_len, loaded) in [
            (3, dynamic, dynamic, 0, dynamic),
            (0, dynamic, dynamic, 0, DICT_TF_COMPACT),
            (3, temp, DICT_TABLE_ORDINARY, 1, temp),
            (0, 0, DICT_TABLE_ORDINARY, 0, 0),
        ] {
            let mut t = DictTable::new("db/f", space, 1, flags);
            t.id = 13;
            t.add_col("a", DATA_INT as u32, 0, 4);
            let row = SysTablesRow::from_table(&t);
            assert_eq!(row.type_, type_);
            assert_eq!(row.mix_len, mix_len);
            assert_eq!(row.n_cols >> 31, flags & 1);
            assert_eq!(row.table_flags(), Some(loaded));
        }
        // Invalid TYPE: not loadable.
        let mut row =
            SysTablesRow::from_table(&DictTable::new("db/x", 3, 0, 1));
        row.type_ = 3;
        assert_eq!(row.tf_flags(), None);
        row.type_ = 0x21;
        row.n_cols = 0;
        assert_eq!(row.tf_flags(), None);
        // Unknown MIX_LEN bits are dropped.
        let mut row =
            SysTablesRow::from_table(&DictTable::new("db/x", 0, 0, 1));
        row.mix_len = 0xFF;
        assert_eq!(row.table_flags(), Some(1 | (1 << DICT_TF2_SHIFT)));

        let sys = booted().await;
        let mem = MemSysTables::new();
        let st = cached(&sys, SYS_TABLES);
        let mut bad =
            SysTablesRow::from_table(&DictTable::new("db/bad", 3, 0, 1));
        bad.id = 30;
        bad.type_ = 7;
        mem.insert(&st, bad.to_rec(SYS)).unwrap();
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        assert!(l.load_table(&g, b"db/bad").await.unwrap().is_none());
    }

    struct NoSpaces;
    impl DictFil for NoSpaces {
        async fn space_for_table_exists(
            &self,
            _: SpaceId,
            _: &DictName,
            _: bool,
        ) -> DictResult<bool> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn missing_tablespace_is_flagged() {
        let sys = booted().await;
        let mem = MemSysTables::new();
        let (t, idx) = t1();
        store_table(&sys, &mem, &t, &idx);
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &mem, &NoSpaces);
        let lt = l.load_table(&g, b"db/t1").await.unwrap().unwrap();
        assert!(lt.ibd_file_missing);
    }

    #[tokio::test]
    async fn load_errors() {
        let sys = booted().await;
        let g = sys.mutex_enter().await;
        let si = cached(&sys, SYS_INDEXES);
        let sc = cached(&sys, SYS_COLUMNS);

        // A freed index tree: DB_CORRUPTION, and the table is not cached.
        let mem = MemSysTables::new();
        let (t, mut idx) = t1();
        idx[1].1 = FIL_NULL;
        store_table(&sys, &mem, &t, &idx);
        let mut l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        assert_eq!(
            l.load_table(&g, b"db/t1").await.unwrap_err(),
            DictErr::Corruption
        );
        assert!(sys.table_check_if_in_cache(b"db/t1").is_none());
        // With forced recovery the table stays, with the indexes loaded
        // before the error.
        l.force_recovery = true;
        let lt = l.load_table(&g, b"db/t1").await.unwrap().unwrap();
        assert_eq!(lt.indexes.len(), 1);
        sys.table_remove_from_cache(13).unwrap();

        // An unknown index type.
        let mem = MemSysTables::new();
        let (t, mut idx) = t1();
        idx[2].0.type_ = DICT_IBUF;
        store_table(&sys, &mem, &t, &idx);
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        assert_eq!(
            l.load_table(&g, b"db/t1").await.unwrap_err(),
            DictErr::Unsupported
        );

        // DICT_PREFIX_PAGES without normalised keys, and in tables that are
        // REDUNDANT or compressed.
        use crate::rem::rem0types::{
            DICT_NORMALIZED, DICT_PREFIX_PAGES, DICT_TRUNCATED_PAGES,
        };
        sys.set_file_format(FILE_FORMAT_TRUNCATED_PAGES);
        let prefix = DICT_NORMALIZED | DICT_PREFIX_PAGES;
        let dynamic =
            DICT_TF_COMPACT | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT);
        let zip = dynamic | (1 << DICT_TF_ZSSIZE_SHIFT);
        for (flags, bits, ok) in [
            (DICT_TF_COMPACT, prefix, true),
            (dynamic, prefix, true),
            (DICT_TF_COMPACT, prefix | DICT_TRUNCATED_PAGES, true),
            (DICT_TF_COMPACT, DICT_NORMALIZED | DICT_TRUNCATED_PAGES, false),
            (DICT_TF_COMPACT, DICT_PREFIX_PAGES, false),
            (DICT_TF_COMPACT, DICT_PREFIX_PAGES | DICT_TRUNCATED_PAGES, false),
            (0, prefix, false),
            (0, prefix | DICT_TRUNCATED_PAGES, false),
            (zip, prefix, false),
            (zip, prefix | DICT_TRUNCATED_PAGES, false),
        ] {
            let mem = MemSysTables::new();
            let (mut t, mut idx) = t1();
            t.flags = flags;
            t.space = 5;
            idx[1].0.type_ |= bits;
            store_table(&sys, &mem, &t, &idx);
            let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
            let r = l.load_table(&g, b"db/t1").await;
            if ok {
                r.unwrap().unwrap();
                sys.table_remove_from_cache(13).unwrap();
            } else {
                assert_eq!(r.unwrap_err(), DictErr::Unsupported);
            }
        }

        // The first index is not clustered.
        let mem = MemSysTables::new();
        let (t, mut idx) = t1();
        idx[0].0.id = 19; // sorts after the secondary indexes
        store_table(&sys, &mem, &t, &idx);
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        assert_eq!(
            l.load_table(&g, b"db/t1").await.unwrap_err(),
            DictErr::Corruption
        );

        // A missing column row.
        let mem = MemSysTables::new();
        let (t, idx) = t1();
        store_table(&sys, &mem, &t, &idx);
        let c = SysColumnsRow::from_table(&t, 2).to_rec(SYS);
        mem.remove(&sc, &c).unwrap();
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        assert_eq!(
            l.load_table(&g, b"db/t1").await.unwrap_err(),
            DictErr::Corruption
        );
        assert!(sys.table_check_if_in_cache(b"db/t1").is_none());

        // A delete-marked SYS_INDEXES record is skipped.
        let mem = MemSysTables::new();
        let (t, idx) = t1();
        store_table(&sys, &mem, &t, &idx);
        let mut row = SysIndexesRow::from_index(13, &idx[2].0);
        row.page_no = 5;
        let mut rec = row.to_rec(SYS);
        rec.deleted = true;
        mem.update(&si, rec).unwrap();
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        let lt = l.load_table(&g, b"db/t1").await.unwrap().unwrap();
        assert_eq!(lt.indexes.len(), 2);
        sys.table_remove_from_cache(13).unwrap();

        // A delete-marked SYS_TABLES record: not found.
        let st = cached(&sys, SYS_TABLES);
        let mut rec = SysTablesRow::from_table(&t).to_rec(SYS);
        rec.deleted = true;
        mem.update(&st, rec).unwrap();
        assert!(l.load_table(&g, b"db/t1").await.unwrap().is_none());
        assert!(l.load_table_on_id(&g, 13).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn names_in_database() {
        let sys = booted().await;
        let mem = MemSysTables::new();
        let st = cached(&sys, SYS_TABLES);
        for (id, name, deleted) in [
            (20, "a/x", false),
            (21, "db/b", true),
            (22, "db/c", false),
            (23, "dbx/a", false),
        ] {
            let mut t = DictTable::new(name, 0, 0, 0);
            t.id = id;
            let mut rec = SysTablesRow::from_table(&t).to_rec(SYS);
            rec.deleted = deleted;
            mem.insert(&st, rec).unwrap();
        }
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        let first = l.get_first_table_name_in_db(&g, b"db/").await.unwrap();
        assert_eq!(first.unwrap(), "db/c");
        assert!(
            l.get_first_table_name_in_db(&g, b"zz/").await.unwrap().is_none()
        );
        let all = l.table_names(&g).await.unwrap();
        assert_eq!(
            all,
            vec![DictName::from("a/x"), "db/c".into(), "dbx/a".into()]
        );
    }

    /// SYS_FOREIGN and SYS_FOREIGN_COLS as
    /// `dict_create_or_check_foreign_constraint_tables` creates them.
    fn store_foreign_tables(sys: &DictSys, mem: &MemSysTables) {
        let ch = (DATA_VARCHAR as u32, DATA_ENGLISH as u32, 0);
        let int = (DATA_INT as u32, 0, 4);
        let mut f = DictTable::new(SYS_FOREIGN, 0, 4, 0);
        f.id = 11;
        for (n, (m, p, l)) in
            [("ID", ch), ("FOR_NAME", ch), ("REF_NAME", ch), ("N_COLS", int)]
        {
            f.add_col(n, m, p, l);
        }
        store_table(
            sys,
            mem,
            &f,
            &[
                (proto(SYS_FOREIGN, "ID_IND", 11, 3, &[("ID", 0)]), 46),
                (proto(SYS_FOREIGN, "FOR_IND", 12, 0, &[("FOR_NAME", 0)]), 47),
                (proto(SYS_FOREIGN, "REF_IND", 13, 0, &[("REF_NAME", 0)]), 48),
            ],
        );
        let mut c = DictTable::new(SYS_FOREIGN_COLS, 0, 4, 0);
        c.id = 12;
        for (n, (m, p, l)) in [
            ("ID", ch),
            ("POS", int),
            ("FOR_COL_NAME", ch),
            ("REF_COL_NAME", ch),
        ] {
            c.add_col(n, m, p, l);
        }
        store_table(
            sys,
            mem,
            &c,
            &[(
                proto(
                    SYS_FOREIGN_COLS,
                    "ID_IND",
                    14,
                    3,
                    &[("ID", 0), ("POS", 0)],
                ),
                49,
            )],
        );
    }

    fn store_foreign(sys: &DictSys, mem: &MemSysTables, fk: &DictForeign) {
        let sf = cached(sys, SYS_FOREIGN);
        let row = SysForeignRow::from_foreign(fk);
        assert_eq!(row.n_cols, 1 | (1 << 24));
        mem.insert(&sf, row.to_rec(SYS)).unwrap();
        let sfc = cached(sys, SYS_FOREIGN_COLS);
        mem.insert(
            &sfc,
            SysForeignColsRow {
                id: fk.id.clone(),
                pos: 0,
                for_col_name: "pa".into(),
                ref_col_name: "a".into(),
            }
            .to_rec(SYS),
        )
        .unwrap();
    }

    /// `db/t1` and `db/child`, which refers to it with the constraint that is
    /// returned. SYS_FOREIGN and SYS_FOREIGN_COLS must be loaded.
    fn store_parent_and_child(
        sys: &DictSys,
        mem: &MemSysTables,
    ) -> DictForeign {
        let (parent, idx) = t1();
        store_table(sys, mem, &parent, &idx);
        let mut child = DictTable::new("db/child", 0, 2, DICT_TF_COMPACT);
        child.id = 20;
        child.add_col("id", DATA_INT as u32, NN, 4);
        child.add_col("pa", DATA_INT as u32, NN | DATA_UNSIGNED as u32, 4);
        store_table(
            sys,
            mem,
            &child,
            &[
                (proto("db/child", "PRIMARY", 30, 3, &[("id", 0)]), 40),
                (proto("db/child", "fk_pa", 31, 0, &[("pa", 0)]), 41),
            ],
        );
        let fk = DictForeign {
            id: "db/child_ibfk_1".into(),
            n_fields: 1,
            type_: DICT_FOREIGN_ON_DELETE_CASCADE,
            foreign_table_name: "db/child".into(),
            foreign_col_names: vec!["pa".into()],
            referenced_table_name: "db/t1".into(),
            referenced_col_names: vec!["a".into()],
            foreign_index: None,
            referenced_index: None,
        };
        store_foreign(sys, mem, &fk);
        fk
    }

    #[tokio::test]
    async fn foreign_keys_load_with_tables() {
        let sys = booted().await;
        let mem = MemSysTables::new();
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        // No SYS_FOREIGN: DB_ERROR, which load_table ignores.
        assert_eq!(
            l.load_foreigns(&g, b"db/t1", true).await.unwrap_err(),
            DictErr::Error
        );

        store_foreign_tables(&sys, &mem);
        // Load the constraint tables to write their rows.
        let sf = l
            .table_get_low(&g, SYS_FOREIGN.as_bytes())
            .await
            .unwrap()
            .unwrap();
        l.table_get_low(&g, SYS_FOREIGN_COLS.as_bytes())
            .await
            .unwrap()
            .unwrap();
        let fk = store_parent_and_child(&sys, &mem);

        // A damaged constraint before it, without a row in SYS_FOREIGN_COLS,
        // doesn't hide it.
        let mut damaged = SysForeignRow::from_foreign(&fk);
        damaged.id = "db/a".into();
        mem.insert(&sf, damaged.to_rec(SYS)).unwrap();

        // Loading the parent loads the child (through REF_IND) and links
        // the constraint to both tables.
        let p = l.load_table(&g, b"db/t1").await.unwrap().unwrap();
        assert_eq!(p.referenced_list, vec![fk.id.clone()]);
        let c = cached(&sys, "db/child");
        assert_eq!(c.foreign_list, vec![fk.id.clone()]);
        let f = sys.foreign_get(b"db/child_ibfk_1").unwrap();
        assert_eq!(f.foreign_index.unwrap(), "fk_pa");
        assert_eq!(f.referenced_index.unwrap(), "PRIMARY");
        assert_eq!(f.type_, DICT_FOREIGN_ON_DELETE_CASCADE);
        assert_eq!(f.n_fields, 1);
        // SYS_FOREIGN itself was loaded, with its three indexes.
        let sf = cached(&sys, SYS_FOREIGN);
        assert_eq!(sf.indexes.len(), 3);
        assert_eq!(sf.indexes[0].page, 46);
    }

    /// Can't read SYS_FOREIGN.
    struct NoForeign(MemSysTables, DbErr);

    impl SysTableReader for NoForeign {
        async fn scan(
            &self,
            table: &DictTable,
            index: &DictIndex,
            key: &SysKey,
        ) -> DictResult<Vec<SysRec>> {
            if table.name == SYS_FOREIGN {
                return Err(self.1.clone().into());
            }
            self.0.scan(table, index, key).await
        }
    }

    /// A table whose constraints can't be read isn't loaded without them,
    /// except with `force_recovery`.
    #[tokio::test]
    async fn constraints_that_cannot_be_read() {
        let sys = booted().await;
        let mem = MemSysTables::new();
        let (t, idx) = t1();
        store_table(&sys, &mem, &t, &idx);
        store_foreign_tables(&sys, &mem);
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
        assert!(l.load_table(&g, SYS_FOREIGN.as_bytes()).await.is_ok());
        l.load_table(&g, b"db/t1").await.unwrap().unwrap();
        sys.table_remove_from_cache(13).unwrap();
        let mut reader = NoForeign(mem, DbErr::IoError);
        // The second one: the pool has no free frame.
        for (e, code) in [
            (DbErr::IoError, 11),
            (DbErr::OutOfMemory, 13),
            (DbErr::Interrupted, 11),
            (DbErr::Corruption, 39),
        ] {
            reader.1 = e;
            let mut l = DictLoader::new(&sys, &reader, &AssumeSpacesExist);
            let r = l.load_table(&g, b"db/t1").await;
            assert_eq!(r.unwrap_err().ib_err_code(), code);
            assert!(sys.table_check_if_in_cache(b"db/t1").is_none());
            plant(Some(Plant::EveryErrorIsDamage));
            let r = l.load_table(&g, b"db/t1").await;
            plant(None);
            assert!(r.is_ok());
            // With `force_recovery` it is still better than no table.
            sys.table_remove_from_cache(13).unwrap();
            l.force_recovery = true;
            let t = l.load_table(&g, b"db/t1").await.unwrap().unwrap();
            assert_eq!(t.indexes.len(), 3);
            sys.table_remove_from_cache(13).unwrap();
        }
    }

    /// The scan after `n` more fails.
    struct FailsOnce(MemSysTables, AtomicUsize);

    impl SysTableReader for FailsOnce {
        async fn scan(
            &self,
            table: &DictTable,
            index: &DictIndex,
            key: &SysKey,
        ) -> DictResult<Vec<SysRec>> {
            if self.1.fetch_sub(1, Relaxed) == 0 {
                return Err(DbErr::IoError.into());
            }
            self.0.scan(table, index, key).await
        }
    }

    /// A child refers to its parent with two constraints. Each scan of the load
    /// of the parent, which also loads the child, fails once, or the child is
    /// loaded before. No constraint without a table is left, and the next load
    /// has the constraints with the indexes of both tables.
    #[rstest]
    #[tokio::test]
    async fn a_failed_load_leaves_no_half_constraint(
        #[values(false, true)] child_before: bool,
    ) {
        for n in 0.. {
            let sys = booted().await;
            let mem = MemSysTables::new();
            store_foreign_tables(&sys, &mem);
            let g = sys.mutex_enter().await;
            let l = DictLoader::new(&sys, &mem, &AssumeSpacesExist);
            for t in [SYS_FOREIGN, SYS_FOREIGN_COLS] {
                l.load_table(&g, t.as_bytes()).await.unwrap().unwrap();
            }
            let mut second = store_parent_and_child(&sys, &mem);
            let fks = [second.id.clone(), "db/child_ibfk_2".into()];
            second.id = fks[1].clone();
            store_foreign(&sys, &mem, &second);
            if child_before {
                l.table_get_low(&g, b"db/child").await.unwrap().unwrap();
            }
            let reader = FailsOnce(mem, AtomicUsize::new(n));
            let l = DictLoader::new(&sys, &reader, &AssumeSpacesExist);
            let failed = l.table_get_low(&g, b"db/t1").await.is_err();
            let names: [&[u8]; 2] = [b"db/t1", b"db/child"];
            if names.iter().all(|t| sys.table_check_if_in_cache(t).is_none()) {
                for fk in &fks {
                    assert!(sys.foreign_get(fk.as_bytes()).is_none(), "{n}");
                }
            }
            for t in names {
                l.table_get_low(&g, t).await.unwrap().unwrap();
            }
            for fk in &fks {
                let f = sys.foreign_get(fk.as_bytes()).unwrap();
                assert_eq!(f.foreign_index.unwrap(), "fk_pa", "{n}");
                assert_eq!(f.referenced_index.unwrap(), "PRIMARY", "{n}");
            }
            assert_eq!(cached(&sys, "db/t1").referenced_list, fks);
            assert_eq!(cached(&sys, "db/child").foreign_list, fks);
            if !failed {
                assert!(n > 5, "{n}");
                break;
            }
        }
    }

    /// Suspends once in each scan.
    struct SlowReader(MemSysTables);

    impl SysTableReader for SlowReader {
        async fn scan(
            &self,
            table: &DictTable,
            index: &DictIndex,
            key: &SysKey,
        ) -> DictResult<Vec<SysRec>> {
            tokio::task::yield_now().await;
            self.0.scan(table, index, key).await
        }
    }

    /// Loads `db/t1` up to each scan. Rollback and purge don't find the table
    /// before the load is finished, and nothing stays if it is dropped there.
    async fn stop_a_load_everywhere() {
        let sys = booted().await;
        let mem = MemSysTables::new();
        let (t, idx) = t1();
        store_table(&sys, &mem, &t, &idx);
        store_foreign_tables(&sys, &mem);
        let reader = SlowReader(mem);
        let l = DictLoader::new(&sys, &reader, &AssumeSpacesExist);
        let mut cx = Context::from_waker(Waker::noop());
        let mut began = 0;
        for stop in 1.. {
            let g = sys.mutex_enter().await;
            let mut load = Box::pin(l.load_table(&g, b"db/t1"));
            for _ in 0..stop {
                if load.as_mut().poll(&mut cx).is_ready() {
                    let t = sys.table_get_on_id_in_cache(13).unwrap();
                    assert_eq!(t.indexes.len(), 3);
                    assert!(!t.shared.is_gone());
                    // Its indexes and constraints were read meanwhile.
                    assert!(began > 5, "{began}");
                    return;
                }
                let half = sys.table_check_if_in_cache(b"db/t1");
                began += usize::from(half.is_some());
                assert!(half.is_none_or(|t| t.shared.is_gone()));
                assert!(sys.table_get_on_id_in_cache(13).is_none());
            }
            drop(load);
            assert!(sys.table_check_if_in_cache(b"db/t1").is_none());
        }
    }

    #[test]
    fn nobody_finds_a_half_loaded_table() {
        let run = || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(stop_a_load_everywhere());
        };
        run();
        for bug in [Plant::HalfLoadedTableFound, Plant::HalfLoadedTableStays] {
            plant(Some(bug));
            let r = std::panic::catch_unwind(run);
            plant(None);
            assert!(r.is_err(), "{bug:?} isn't found");
        }
    }
}
