//! DDL tests: the operations of `dict0crea` / `dict0ddl` over the real
//! B-tree and file space code in memory ([`MemBtr`]), the in-memory system
//! table store with its undo journal, and [`FspDictHeader`].

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use std::{future::pending, sync::Arc};

    use crate::{
        btr::btr0io::MemBtr,
        data::data0types::{DATA_INT, DATA_NOT_NULL, DATA_VARCHAR},
        dict::{
            dict0boot::{
                DictHeaderOps, FspDictHeader, SYS_COLUMNS, SYS_FIELDS,
                SYS_FOREIGN, SYS_FOREIGN_COLS, SYS_INDEXES, SYS_TABLES,
                dict_boot,
            },
            dict0crea::{BtrBtreeOps, DictDdl, DictTrx},
            dict0ddl::renamed_constraint_id,
            dict0dict::DictSys,
            dict0err::DictErr,
            dict0load::{DictLoader, SysKey, SysTableReader},
            dict0mem::*,
            dict0rec::*,
            dict0sysmem::{MemDictTrx, MemFil, MemSysTables},
        },
        fsp::{
            fsp0fsp::{
                fseg_create_general, fsp_reserve_free_extents, fsp_validate,
            },
            fsp0io::FspIo,
            fsp0sys::create_system_tablespace,
            fsp0types::AllocType,
        },
        trx::trx0types::TrxDictOp,
    };

    const NN: u32 = DATA_NOT_NULL as u32;

    type Ddl<'a> =
        DictDdl<'a, MemSysTables, BtrBtreeOps, FspDictHeader, MemFil>;
    type Trx<'a> = MemDictTrx<'a, BtrBtreeOps>;

    struct Env {
        sys: DictSys,
        io: Arc<tokio::sync::Mutex<MemBtr>>,
        store: MemSysTables,
        btr: BtrBtreeOps,
        hdr: FspDictHeader,
        fil: MemFil,
    }

    impl Env {
        /// A new system tablespace with the boot tables, with page 45
        /// taken by an undo segment as in a new 1.0.6 database.
        async fn new() -> Env {
            let mut m = MemBtr::new();
            m.spaces.create_space(0, 1024);
            create_system_tablespace(&mut m, 1024).await.unwrap();
            let (ok, n) =
                fsp_reserve_free_extents(&mut m, 0, 2, AllocType::Undo)
                    .await
                    .unwrap();
            assert!(ok);
            assert_eq!(
                fseg_create_general(&mut m, 0, 0, 38 + 18 + 4, true)
                    .await
                    .unwrap(),
                Some(45)
            );
            m.release_free_extents(0, n);
            let io = Arc::new(tokio::sync::Mutex::new(m));
            let hdr = FspDictHeader::new(io.clone());
            let sys = DictSys::new();
            dict_boot(&sys, &hdr.read_header().await.unwrap()).await.unwrap();
            Env {
                sys,
                btr: BtrBtreeOps::new(io.clone()),
                fil: MemFil::new(io.clone()),
                io,
                store: MemSysTables::new(),
                hdr,
            }
        }

        fn ddl(&self, file_per_table: bool) -> Ddl<'_> {
            DictDdl {
                sys: &self.sys,
                store: &self.store,
                btr: &self.btr,
                hdr: &self.hdr,
                fil: &self.fil,
                file_per_table,
            }
        }

        fn trx(&self, id: u64) -> Trx<'_> {
            MemDictTrx::new(id, &self.store, &self.btr)
        }

        fn loader(&self) -> DictLoader<'_, MemSysTables, MemFil> {
            DictLoader::new(&self.sys, &self.store, &self.fil)
        }

        async fn validate(&self, space: u32) {
            fsp_validate(&mut *self.io.lock().await, space).await.unwrap();
        }

        /// The undeleted records of system table `name`.
        async fn rows(&self, name: &str) -> Vec<SysRec> {
            let t = self.sys.table_check_if_in_cache(name.as_bytes()).unwrap();
            self.store
                .scan(&t, &t.indexes[0], &SysKey::Prefix(vec![]))
                .await
                .unwrap()
                .into_iter()
                .filter(|r| !r.deleted)
                .collect()
        }

        async fn foreign_tables(&self) {
            let trx = self.trx(0x300);
            self.ddl(false)
                .create_or_check_foreign_constraint_tables(&trx)
                .await
                .unwrap();
        }

        /// Creates `name(a INT NOT NULL, b VARCHAR(20), c INT)` with
        /// PRIMARY(a) and k(c), committed.
        async fn create(
            &self,
            trx_id: u64,
            name: &str,
            fpt: bool,
        ) -> Arc<DictTable> {
            let latch = self.sys.lock_data_dictionary().await;
            let trx = self.trx(trx_id);
            let ddl = self.ddl(fpt);
            let t = ddl.create_table(&latch, &trx, table(name)).await.unwrap();
            for i in indexes(name) {
                ddl.create_index(&latch, &trx, i).await.unwrap();
            }
            trx.commit().await.unwrap();
            self.sys.table_get_on_id_in_cache(t.id).unwrap()
        }
    }

    fn table(name: &str) -> DictTable {
        let mut t = DictTable::new(name, 0, 3, DICT_TF_COMPACT);
        t.add_col("a", DATA_INT as u32, NN, 4);
        t.add_col("b", DATA_VARCHAR as u32, 0, 20);
        t.add_col("c", DATA_INT as u32, 0, 4);
        t
    }

    fn indexes(name: &str) -> Vec<DictIndex> {
        let mut p = DictIndex::new_proto(
            name,
            "PRIMARY",
            0,
            DICT_CLUSTERED | DICT_UNIQUE,
            1,
        );
        p.add_field("a", 0);
        let mut k = DictIndex::new_proto(name, "k", 0, 0, 1);
        k.add_field("c", 0);
        vec![p, k]
    }

    fn fk(child: &str, parent: &str, id: &str) -> DictForeign {
        DictForeign {
            id: id.into(),
            n_fields: 1,
            type_: 0,
            foreign_table_name: child.into(),
            foreign_col_names: vec!["c".into()],
            referenced_table_name: parent.into(),
            referenced_col_names: vec!["a".into()],
            foreign_index: None,
            referenced_index: None,
        }
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// SYS_FOREIGN and SYS_FOREIGN_COLS are created as the 1.0.6 C library
    /// creates them: the rows of the system tables decode to the same rows
    /// as the records of a new C database (`dict0rec_tests`), with the
    /// same ids and roots.
    #[tokio::test]
    async fn create_foreign_sys_tables_matches_c() {
        let env = Env::new().await;
        env.foreign_tables().await;
        // SYS_TABLES records (origin 16) and SYS_INDEXES records (15) of
        // the C database.
        let c_tables = [
            "38b4343028242018110b0000101500d55359535f464f524549474e000000000300800000002d0084000000000000000b000000040000000100000000000000000000000000000000",
            "3db939352d29251d16100000181500745359535f464f524549474e5f434f4c53000000000300800000002d0175000000000000000c000000040000000100000000000000000000000000000000",
        ];
        let c_indexes = [
            "332f2b27231d1610080000101300ce000000000000000b000000000000000b000000000300800000002d00eb49445f494e440000000100000003000000000000002e",
            "34302c28241d161008000018130111000000000000000b000000000000000c000000000300800000002d0119464f525f494e440000000100000000000000000000002f",
            "34302c28241d161008000020130154000000000000000b000000000000000d000000000300800000002d01475245465f494e4400000001000000000000000000000030",
            "332f2b27231d161008000028130074000000000000000c000000000000000e000000000300800000002d01e149445f494e4400000002000000030000000000000031",
        ];
        let tables = env.rows(SYS_TABLES).await;
        assert_eq!(tables.len(), 2);
        for (r, c) in tables.iter().zip(c_tables) {
            let golden = rec_decode_redundant(&hex(c), 16).unwrap();
            assert_eq!(
                SysTablesRow::from_rec(r).unwrap(),
                SysTablesRow::from_rec(&golden).unwrap()
            );
        }
        let idx = env.rows(SYS_INDEXES).await;
        assert_eq!(idx.len(), 4);
        for (r, c) in idx.iter().zip(c_indexes) {
            let golden = rec_decode_redundant(&hex(c), 15).unwrap();
            assert_eq!(
                SysIndexesRow::from_rec(r).unwrap(),
                SysIndexesRow::from_rec(&golden).unwrap()
            );
        }
        assert_eq!(env.rows(SYS_COLUMNS).await.len(), 8);
        assert_eq!(env.rows(SYS_FIELDS).await.len(), 5);
        // A second call finds both tables complete.
        env.foreign_tables().await;
        assert_eq!(env.rows(SYS_TABLES).await.len(), 2);
        env.validate(0).await;
    }

    #[tokio::test]
    async fn create_table_and_reload() {
        let env = Env::new().await;
        let t = env.create(0x400, "db/t", false).await;
        assert_eq!((t.id, t.space), (11, 0));
        assert_eq!(t.indexes.len(), 2);
        assert!(t.indexes.iter().all(|i| i.page != FIL_NULL));
        // Loading from the system tables gives the same table.
        let g = env.sys.mutex_enter().await;
        env.sys.table_remove_from_cache(t.id).unwrap();
        let l = env.loader().load_table(&g, b"db/t").await.unwrap().unwrap();
        assert_eq!(l.col_names, t.col_names);
        for (a, b) in l.indexes.iter().zip(&t.indexes) {
            assert_eq!(
                (&a.name, a.id, a.page, a.type_),
                (&b.name, b.id, b.page, b.type_)
            );
        }
        drop(g);
        // file_per_table: a new tablespace with its own trees.
        let t2 = env.create(0x401, "db/t2", true).await;
        assert_eq!(t2.space, 1);
        assert!(t2.indexes.iter().all(|i| i.space == 1 && i.page != FIL_NULL));
        assert_eq!(env.fil.space_name(1).unwrap(), DictName::from("db/t2"));
        env.validate(0).await;
        env.validate(1).await;
    }

    /// An index definition that `dict_index_add_to_cache` rejects (a
    /// column that exists only in another case, a record too big for the
    /// tree) fails before anything is written: the committed transaction
    /// leaves no SYS_INDEXES or SYS_FIELDS rows, no index id is used, and
    /// the table still loads.
    #[tokio::test]
    async fn rejected_index_writes_nothing() {
        let env = Env::new().await;
        let t = env.create(0x400, "db/t", false).await;
        let (n_idx, n_fld) = (
            env.rows(SYS_INDEXES).await.len(),
            env.rows(SYS_FIELDS).await.len(),
        );
        let next_id = env.hdr.read_header().await.unwrap().index_id;
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x401);
        let mut k = DictIndex::new_proto("db/t", "k2", 0, 0, 2);
        k.add_field("b", 0);
        k.add_field("C", 0);
        assert_eq!(
            env.ddl(false).create_index(&latch, &trx, k).await.unwrap_err(),
            DictErr::Corruption
        );
        trx.commit().await.unwrap();
        drop(latch);
        assert_eq!(env.rows(SYS_INDEXES).await.len(), n_idx);
        assert_eq!(env.rows(SYS_FIELDS).await.len(), n_fld);
        assert_eq!(env.hdr.read_header().await.unwrap().index_id, next_id);
        let g = env.sys.mutex_enter().await;
        assert_eq!(
            env.sys.table_get_on_id_in_cache(t.id).unwrap().indexes.len(),
            2
        );
        env.sys.table_remove_from_cache(t.id).unwrap();
        let l = env.loader().load_table(&g, b"db/t").await.unwrap().unwrap();
        assert_eq!(l.indexes.len(), 2);
        env.validate(0).await;
    }

    #[tokio::test]
    async fn create_errors() {
        let env = Env::new().await;
        let ddl = env.ddl(false);
        let trx = env.trx(1);
        // Without the X latch.
        let shared = env.sys.freeze_data_dictionary().await;
        assert_eq!(
            ddl.create_table(&shared, &trx, table("db/x")).await.unwrap_err(),
            DictErr::SchemaNotLocked
        );
        drop(shared);
        let latch = env.sys.lock_data_dictionary().await;
        // No database name; a reserved column name.
        assert_eq!(
            ddl.create_table(&latch, &trx, table("x")).await.unwrap_err(),
            DictErr::Error
        );
        let mut t = table("db/x");
        t.add_col("DB_ROW_ID", DATA_INT as u32, 0, 4);
        assert_eq!(
            ddl.create_table(&latch, &trx, t).await.unwrap_err(),
            DictErr::Error
        );
        // An index on a missing table.
        assert_eq!(
            ddl.create_index(&latch, &trx, indexes("db/none").remove(0))
                .await
                .unwrap_err(),
            DictErr::TableNotFound
        );
        drop(latch);
        // A duplicate table name.
        env.create(2, "db/x", false).await;
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(3);
        assert!(ddl.create_table(&latch, &trx, table("db/x")).await.is_err());
        assert!(!ddl.create_database("a/b").await);
        assert!(ddl.create_database("a").await);
    }

    #[tokio::test]
    async fn drop_table_frees_trees_and_rows() {
        let env = Env::new().await;
        let t = env.create(0x400, "db/t", false).await;
        let roots: Vec<_> = t.indexes.iter().map(|i| i.page).collect();
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x401);
        env.ddl(false).drop_table(&latch, &trx, b"db/t", false).await.unwrap();
        assert_eq!(trx.dict_operation(), (TrxDictOp::Table, t.id));
        trx.commit().await.unwrap();
        drop(latch);
        assert!(env.sys.table_get_on_id_in_cache(t.id).is_none());
        for name in [SYS_TABLES, SYS_COLUMNS, SYS_INDEXES, SYS_FIELDS] {
            assert!(env.rows(name).await.is_empty(), "{name}");
        }
        env.validate(0).await;
        // The pages are free again: a new table gets the same roots.
        let t2 = env.create(0x402, "db/t2", false).await;
        let roots2: Vec<_> = t2.indexes.iter().map(|i| i.page).collect();
        assert_eq!(roots, roots2);
        // A missing table.
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x403);
        assert_eq!(
            env.ddl(false)
                .drop_table(&latch, &trx, b"db/t", false)
                .await
                .unwrap_err(),
            DictErr::TableNotFound
        );
        // A single-table tablespace is deleted.
        drop(latch);
        let t3 = env.create(0x404, "db/t3", true).await;
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x405);
        env.ddl(true).drop_table(&latch, &trx, b"db/t3", false).await.unwrap();
        assert!(env.fil.space_name(t3.space).is_none());
    }

    #[tokio::test]
    async fn drop_table_with_open_handles_goes_to_background() {
        let env = Env::new().await;
        let t = env.create(0x400, "db/t", false).await;
        env.sys.table_increment_handle_count(&t);
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x401);
        let ddl = env.ddl(false);
        ddl.drop_table(&latch, &trx, b"db/t", false).await.unwrap();
        assert_eq!(
            ddl.drop_table(&latch, &trx, b"db/t", false).await.unwrap_err(),
            DictErr::TablespaceDeleted
        );
        drop(latch);
        assert!(env.sys.table_get_on_id_in_cache(t.id).is_some());
        assert_eq!(
            ddl.drop_tables_in_background(|| env.trx(0x500)).await.unwrap(),
            1
        );
        env.sys.table_decrement_handle_count(&t);
        assert_eq!(
            ddl.drop_tables_in_background(|| env.trx(0x501)).await.unwrap(),
            0
        );
        assert!(env.sys.table_get_on_id_in_cache(t.id).is_none());
        assert!(env.rows(SYS_TABLES).await.is_empty());
    }

    #[tokio::test]
    async fn rollback_of_create_table() {
        let env = Env::new().await;
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x400);
        let ddl = env.ddl(false);
        let t = ddl.create_table(&latch, &trx, table("db/t")).await.unwrap();
        let roots: Vec<_> = {
            let mut v = Vec::new();
            for i in indexes("db/t") {
                v.push(ddl.create_index(&latch, &trx, i).await.unwrap().page);
            }
            v
        };
        trx.rollback().await.unwrap();
        // The rows are gone and the trees freed; the cache still has the
        // table until the cleanup (as after ib_trx_rollback in 1.0.6).
        for name in [SYS_TABLES, SYS_COLUMNS, SYS_INDEXES, SYS_FIELDS] {
            assert!(env.rows(name).await.is_empty(), "{name}");
        }
        assert!(env.sys.table_get_on_id_in_cache(t.id).is_some());
        let (op, id) = trx.dict_operation();
        let cleanup = env.trx(0x401);
        ddl.cleanup_after_rollback(&latch, &cleanup, op, id).await.unwrap();
        assert!(env.sys.table_get_on_id_in_cache(t.id).is_none());
        drop(latch);
        env.validate(0).await;
        let t2 = env.create(0x402, "db/t", false).await;
        let roots2: Vec<_> = t2.indexes.iter().map(|i| i.page).collect();
        assert_eq!(roots, roots2);
    }

    #[tokio::test]
    async fn rollback_of_drop_table_leaves_freed_trees() {
        let env = Env::new().await;
        let t = env.create(0x400, "db/t", false).await;
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x401);
        let ddl = env.ddl(false);
        ddl.drop_table(&latch, &trx, b"db/t", false).await.unwrap();
        trx.rollback().await.unwrap();
        // The rows are back, but the trees stay freed (PAGE_NO is written
        // without undo), so the indexes cannot be loaded.
        assert_eq!(env.rows(SYS_TABLES).await.len(), 1);
        let idx = env.rows(SYS_INDEXES).await;
        assert_eq!(idx.len(), 2);
        assert!(
            idx.iter()
                .all(|r| SysIndexesRow::from_rec(r).unwrap().page_no
                    == FIL_NULL)
        );
        let g = latch.mutex_guard().unwrap();
        assert!(env.loader().load_table(g, b"db/t").await.is_err());
        assert!(env.sys.table_get_on_id_in_cache(t.id).is_none());
        drop(latch);
        env.validate(0).await;
    }

    #[tokio::test]
    async fn drop_index() {
        let env = Env::new().await;
        let t = env.create(0x400, "db/t", false).await;
        let k = t.indexes[1].clone();
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x401);
        env.ddl(false).drop_index(&latch, &trx, t.id, k.id).await.unwrap();
        trx.commit().await.unwrap();
        assert_eq!(env.rows(SYS_FIELDS).await.len(), 1);
        // The tree is still there, and the row that names it.
        let row = &env.rows(SYS_INDEXES).await[0];
        let row = SysIndexesRow::from_rec(row).unwrap();
        assert_eq!((row.table_id, row.id, row.page_no), (0, k.id, k.page));
        env.ddl(false).free_dropped_index(&trx, k.id).await.unwrap();
        trx.commit().await.unwrap();
        env.sys.index_remove_from_cache(t.id, k.id).unwrap();
        assert_eq!(env.rows(SYS_INDEXES).await.len(), 1);
        drop(latch);
        env.validate(0).await;
        // The table loads without the index.
        let g = env.sys.mutex_enter().await;
        env.sys.table_remove_from_cache(t.id).unwrap();
        let l = env.loader().load_table(&g, b"db/t").await.unwrap().unwrap();
        assert_eq!(l.indexes.len(), 1);
    }

    #[tokio::test]
    async fn constraint_ids_on_rename() {
        let r = |id: &str, o: &str, n: &str| {
            renamed_constraint_id(id.as_bytes(), o.as_bytes(), n.as_bytes())
                .map(|v| String::from_utf8(v).unwrap())
        };
        assert_eq!(
            r("db/c_ibfk_1", "db/c", "db/k").as_deref(),
            Some("db/k_ibfk_1")
        );
        assert_eq!(
            r("db/c_ibfk_1", "db/c", "db2/kid").as_deref(),
            Some("db2/kid_ibfk_1")
        );
        assert_eq!(
            r("db/fk_x", "db/c", "db2/kid").as_deref(),
            Some("db2/fk_x")
        );
        assert_eq!(r("fk_old", "db/c", "db2/kid"), None);
    }

    /// Parent `db/p`, child `db/c` with constraint `db/c_ibfk_1` (c -> a)
    /// and the named `db/fk_n`.
    async fn with_foreigns(env: &Env) -> (Arc<DictTable>, Arc<DictTable>) {
        env.foreign_tables().await;
        let p = env.create(0x400, "db/p", false).await;
        let c = env.create(0x401, "db/c", false).await;
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x402);
        let ddl = env.ddl(false);
        let fs = ddl
            .add_foreigns_to_dictionary(
                &latch,
                &trx,
                0,
                &c,
                vec![fk("db/c", "db/p", ""), fk("db/c", "db/p", "db/fk_n")],
            )
            .await
            .unwrap();
        assert_eq!(fs[0].id, DictName::from("db/c_ibfk_1"));
        let g = latch.mutex_guard().unwrap();
        env.loader().load_foreigns(g, b"db/c", true).await.unwrap();
        assert!(env.sys.foreign_get(b"db/c_ibfk_1").is_some());
        (p, c)
    }

    #[tokio::test]
    async fn rename_table_with_constraints() {
        let env = Env::new().await;
        let (p, c) = with_foreigns(&env).await;
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x403);
        let ddl = env.ddl(false);
        ddl.rename_table(&latch, &trx, b"db/c", b"db2/kid").await.unwrap();
        trx.commit().await.unwrap();
        let ids: Vec<_> = env
            .rows(SYS_FOREIGN)
            .await
            .iter()
            .map(|r| SysForeignRow::from_rec(r).unwrap())
            .map(|f| (f.id.to_string(), f.for_name.to_string()))
            .collect();
        assert_eq!(
            ids,
            [
                ("db2/fk_n".to_string(), "db2/kid".to_string()),
                ("db2/kid_ibfk_1".to_string(), "db2/kid".to_string())
            ]
        );
        let cols: Vec<_> = env
            .rows(SYS_FOREIGN_COLS)
            .await
            .iter()
            .map(|r| SysForeignColsRow::from_rec(r).unwrap().id.to_string())
            .collect();
        assert_eq!(cols, ["db2/fk_n", "db2/kid_ibfk_1"]);
        assert_eq!(
            env.sys.table_get_on_id_in_cache(c.id).unwrap().name,
            DictName::from("db2/kid")
        );
        assert!(env.sys.foreign_get(b"db2/kid_ibfk_1").is_some());
        // Renaming the parent updates REF_NAME.
        let trx = env.trx(0x404);
        ddl.rename_table(&latch, &trx, b"db/p", b"db/q").await.unwrap();
        trx.commit().await.unwrap();
        assert!(
            env.rows(SYS_FOREIGN).await.iter().all(
                |r| SysForeignRow::from_rec(r).unwrap().ref_name == "db/q"
            )
        );
        assert_eq!(
            env.sys.table_get_on_id_in_cache(p.id).unwrap().name,
            DictName::from("db/q")
        );
        // A missing table.
        let trx = env.trx(0x405);
        assert_eq!(
            ddl.rename_table(&latch, &trx, b"db/none", b"db/x")
                .await
                .unwrap_err(),
            DictErr::TableNotFound
        );
    }

    #[tokio::test]
    async fn drop_referenced_table_and_database() {
        let env = Env::new().await;
        let (p, _c) = with_foreigns(&env).await;
        env.create(0x410, "other/t", false).await;
        let latch = env.sys.lock_data_dictionary().await;
        let ddl = env.ddl(false);
        let trx = env.trx(0x411);
        assert_eq!(
            ddl.drop_table(&latch, &trx, b"db/p", false).await.unwrap_err(),
            DictErr::CannotDropConstraint
        );
        assert_eq!(
            ddl.truncate_table(&latch, &trx, b"db/p").await.unwrap_err(),
            DictErr::Error
        );
        drop(latch);
        assert!(env.sys.table_get_on_id_in_cache(p.id).is_some());
        let trx = env.trx(0x412);
        ddl.drop_database(&trx, b"db/", pending).await.unwrap();
        trx.commit().await.unwrap();
        assert!(env.rows(SYS_FOREIGN).await.is_empty());
        assert!(env.rows(SYS_FOREIGN_COLS).await.is_empty());
        let names: Vec<_> = env
            .rows(SYS_TABLES)
            .await
            .iter()
            .map(|r| SysTablesRow::from_rec(r).unwrap().name.to_string())
            .collect();
        assert_eq!(names, ["SYS_FOREIGN", "SYS_FOREIGN_COLS", "other/t"]);
        env.validate(0).await;
        assert_eq!(
            ddl.drop_database(&trx, b"db", pending).await.unwrap_err(),
            DictErr::InvalidInput
        );
    }

    #[tokio::test]
    async fn truncate_table() {
        let env = Env::new().await;
        for fpt in [false, true] {
            let name = if fpt { "db/f" } else { "db/t" };
            let t = env.create(0x400, name, fpt).await;
            let latch = env.sys.lock_data_dictionary().await;
            let trx = env.trx(0x401);
            env.ddl(fpt)
                .truncate_table(&latch, &trx, name.as_bytes())
                .await
                .unwrap();
            drop(latch);
            assert!(env.sys.table_get_on_id_in_cache(t.id).is_none());
            let g = env.sys.mutex_enter().await;
            let n = env.sys.table_check_if_in_cache(name.as_bytes()).unwrap();
            assert_ne!(n.id, t.id);
            assert_eq!(n.indexes.len(), 2);
            assert!(
                n.indexes
                    .iter()
                    .all(|i| i.page != FIL_NULL && i.space == n.space)
            );
            if fpt {
                assert_ne!(n.space, t.space);
                assert!(env.fil.space_name(t.space).is_none());
            }
            // The system tables have the new id, space and roots.
            env.sys.table_remove_from_cache(n.id).unwrap();
            let l = env
                .loader()
                .load_table(&g, name.as_bytes())
                .await
                .unwrap()
                .unwrap();
            assert_eq!((l.id, l.space), (n.id, n.space));
            for (a, b) in l.indexes.iter().zip(&n.indexes) {
                assert_eq!((a.id, a.page), (b.id, b.page));
            }
            drop(g);
            env.validate(0).await;
            env.validate(n.space).await;
        }
        let latch = env.sys.lock_data_dictionary().await;
        let trx = env.trx(0x402);
        assert_eq!(
            env.ddl(false)
                .truncate_table(&latch, &trx, b"db/none")
                .await
                .unwrap_err(),
            DictErr::TableNotFound
        );
    }

    /// Cache invariants after a sequence of DDL: every cached table
    /// reloads to the same definition.
    #[tokio::test]
    async fn cache_matches_system_tables_after_ddl() {
        let env = Env::new().await;
        env.foreign_tables().await;
        for (i, n) in ["a/t1", "a/t2", "b/t3", "b/t4"].iter().enumerate() {
            env.create(0x600 + i as u64, n, i % 2 == 1).await;
        }
        let latch = env.sys.lock_data_dictionary().await;
        let ddl = env.ddl(false);
        let trx = env.trx(0x700);
        ddl.rename_table(&latch, &trx, b"a/t1", b"b/t1").await.unwrap();
        ddl.drop_table(&latch, &trx, b"a/t2", false).await.unwrap();
        ddl.truncate_table(&latch, &trx, b"b/t3").await.unwrap();
        trx.commit().await.unwrap();
        let g = latch.mutex_guard().unwrap();
        let mut names = Vec::new();
        for r in env.rows(SYS_TABLES).await {
            names.push(SysTablesRow::from_rec(&r).unwrap().name);
        }
        for name in names {
            let Some(cached) =
                env.sys.table_check_if_in_cache(name.as_bytes())
            else {
                continue;
            };
            let fresh = DictSys::new();
            dict_boot(&fresh, &env.hdr.read_header().await.unwrap())
                .await
                .unwrap();
            let fg = fresh.mutex_enter().await;
            let l = DictLoader::new(&fresh, &env.store, &env.fil)
                .load_table(&fg, name.as_bytes())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (l.id, l.space, &l.col_names),
                (cached.id, cached.space, &cached.col_names)
            );
            let a: Vec<_> = l
                .indexes
                .iter()
                .map(|i| (i.id, i.page, i.name.clone()))
                .collect();
            let b: Vec<_> = cached
                .indexes
                .iter()
                .map(|i| (i.id, i.page, i.name.clone()))
                .collect();
            assert_eq!(a, b, "{name}");
        }
        let _ = g;
    }

    /// `ALTER TABLE ... ADD FOREIGN KEY` through
    /// [`DictDdl::add_foreign_constraints`]: ids, rows, cache links, the
    /// numbering after the highest generated id, and reloading.
    #[tokio::test]
    async fn add_foreign_constraints_api() {
        use crate::dict::dict0crea::{FkAction, ForeignKeySpec};
        let env = Env::new().await;
        env.foreign_tables().await;
        let p = env.create(0x400, "db/p", false).await;
        let c = env.create(0x401, "db/c", false).await;
        let latch = env.sys.lock_data_dictionary().await;
        let ddl = env.ddl(false);
        let trx = env.trx(0x402);
        let mut s = ForeignKeySpec::new(&["C"], "p", &["A"]);
        s.on_delete = FkAction::Cascade;
        s.on_update = FkAction::SetNull;
        let ids = ddl
            .add_foreign_constraints(&latch, &trx, b"db/c", &[s.clone()])
            .await
            .unwrap();
        assert_eq!(ids, [DictName::from("db/c_ibfk_1")]);
        let mut named = ForeignKeySpec::new(&["c"], "db/p", &["a"]);
        named.name = Some("fk_n".into());
        let ids = ddl
            .add_foreign_constraints(
                &latch,
                &trx,
                b"db/c",
                &[s, named.clone()],
            )
            .await
            .unwrap();
        assert_eq!(
            ids,
            [DictName::from("db/c_ibfk_2"), DictName::from("db/fk_n")]
        );
        trx.commit().await.unwrap();
        let f = env.sys.foreign_get(b"db/c_ibfk_1").unwrap();
        assert_eq!(f.foreign_col_names, [DictName::from("c")]);
        assert_eq!(f.referenced_col_names, [DictName::from("a")]);
        assert_eq!(
            f.type_,
            DICT_FOREIGN_ON_DELETE_CASCADE | DICT_FOREIGN_ON_UPDATE_SET_NULL
        );
        assert_eq!(f.foreign_index.as_ref().unwrap(), "k");
        assert_eq!(f.referenced_index.as_ref().unwrap(), "PRIMARY");
        let pt = env.sys.table_get_on_id_in_cache(p.id).unwrap();
        let ct = env.sys.table_get_on_id_in_cache(c.id).unwrap();
        assert_eq!(pt.referenced_list.len(), 3);
        assert_eq!(ct.foreign_list.len(), 3);
        let rows: Vec<_> = env
            .rows(SYS_FOREIGN)
            .await
            .iter()
            .map(|r| SysForeignRow::from_rec(r).unwrap())
            .map(|f| (f.id.to_string(), f.n_cols))
            .collect();
        assert_eq!(
            rows,
            [
                ("db/c_ibfk_1".to_string(), 1 | (9 << 24)),
                ("db/c_ibfk_2".to_string(), 1 | (9 << 24)),
                ("db/fk_n".to_string(), 1),
            ]
        );
        assert_eq!(env.rows(SYS_FOREIGN_COLS).await.len(), 3);
        // A duplicate constraint name.
        let trx = env.trx(0x403);
        assert_eq!(
            ddl.add_foreign_constraints(&latch, &trx, b"db/c", &[named])
                .await
                .unwrap_err(),
            DictErr::DuplicateKey
        );
        trx.rollback().await.unwrap();
        drop(latch);
        // Reloading the child links the constraints again.
        let g = env.sys.mutex_enter().await;
        env.sys.table_remove_from_cache(c.id).unwrap();
        assert!(env.sys.foreign_get(b"db/c_ibfk_1").is_none());
        let pt = env.sys.table_get_on_id_in_cache(p.id).unwrap();
        assert!(pt.referenced_list.is_empty());
        let l = env.loader().load_table(&g, b"db/c").await.unwrap().unwrap();
        assert_eq!(l.foreign_list.len(), 3);
        let pt = env.sys.table_get_on_id_in_cache(p.id).unwrap();
        assert_eq!(pt.referenced_list.len(), 3);
        assert_eq!(
            env.sys.foreign_get(b"db/fk_n").unwrap().referenced_index,
            Some("PRIMARY".into())
        );
    }

    /// The checks of `dict_create_foreign_constraints_low`.
    #[tokio::test]
    async fn add_foreign_constraints_errors() {
        use crate::dict::dict0crea::{FkAction, ForeignKeySpec};
        let env = Env::new().await;
        env.foreign_tables().await;
        env.create(0x400, "db/p", false).await;
        env.create(0x401, "db/c", false).await;
        let latch = env.sys.lock_data_dictionary().await;
        let ddl = env.ddl(false);
        let mut trx = env.trx(0x402);
        let err = async |trx: &Trx<'_>, name: &[u8], s: ForeignKeySpec| {
            ddl.add_foreign_constraints(&latch, trx, name, &[s])
                .await
                .unwrap_err()
        };
        let cant = DictErr::CannotAddConstraint;
        // An unknown column.
        let s = ForeignKeySpec::new(&["x"], "p", &["a"]);
        assert_eq!(err(&trx, b"db/c", s).await, cant);
        // No index starts with b.
        let s = ForeignKeySpec::new(&["b"], "p", &["a"]);
        assert_eq!(err(&trx, b"db/c", s).await, cant);
        // No index of the parent starts with c.
        let s = ForeignKeySpec::new(&["c"], "p", &["c", "a"]);
        assert_eq!(err(&trx, b"db/c", s).await, cant);
        // Types: INT c against VARCHAR b (the parent has no index on b
        // either), INT NOT NULL a against INT a is fine.
        let s = ForeignKeySpec::new(&["c"], "p", &["b"]);
        assert_eq!(err(&trx, b"db/c", s).await, cant);
        // SET NULL on a NOT NULL column.
        let mut s = ForeignKeySpec::new(&["a"], "p", &["a"]);
        s.on_delete = FkAction::SetNull;
        assert_eq!(err(&trx, b"db/c", s).await, cant);
        // A missing parent, unless foreign keys are not checked.
        let s = ForeignKeySpec::new(&["c"], "none", &["a"]);
        assert_eq!(err(&trx, b"db/c", s.clone()).await, cant);
        // A missing table.
        assert_eq!(err(&trx, b"db/none", s.clone()).await, DictErr::Error);
        assert!(env.rows(SYS_FOREIGN).await.is_empty());
        trx.check_foreigns = false;
        let ids = ddl
            .add_foreign_constraints(&latch, &trx, b"db/c", &[s])
            .await
            .unwrap();
        trx.commit().await.unwrap();
        let f = env.sys.foreign_get(ids[0].as_bytes()).unwrap();
        assert_eq!(f.foreign_index.as_ref().unwrap(), "k");
        assert_eq!(f.referenced_index, None);
        // A self-referencing constraint uses another index for each side.
        let trx = env.trx(0x403);
        let ids = ddl
            .add_foreign_constraints(
                &latch,
                &trx,
                b"db/p",
                &[ForeignKeySpec::new(&["c"], "p", &["a"])],
            )
            .await
            .unwrap();
        let f = env.sys.foreign_get(ids[0].as_bytes()).unwrap();
        assert_eq!(f.foreign_index.as_ref().unwrap(), "k");
        assert_eq!(f.referenced_index.as_ref().unwrap(), "PRIMARY");
        // A key on (a) referencing (a) of the same table cannot use the
        // same index for both sides.
        let s = ForeignKeySpec::new(&["a"], "p", &["a"]);
        assert_eq!(err(&trx, b"db/p", s).await, cant);
    }
}
