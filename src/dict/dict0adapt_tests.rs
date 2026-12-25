//! Tests of the dictionary adapters ([`DictAdapters`]) over an engine on
//! disk: data files and `.ibd` files in a temporary directory, the redo
//! log, a buffer pool, the transaction system and the row layer.

#[cfg(test)]
pub(crate) mod disk {
    use std::{path::Path, sync::Arc};

    use crate::{
        buf::pool::{
            BufPool, BufPoolConfig, BufferPool, PoolDeps, PoolImpl,
            ShutdownFlush, runtime::TokioRuntime, wal::RedoWal,
        },
        dict::{
            dict0adapt::DictAdapters,
            dict0boot::{DictHeaderOps, dict_boot},
            dict0dict::DictSys,
        },
        fil::{fil0fil::Fil, fil0types::FilType},
        fsp::{fsp0io::SysAutoExtend, fsp0sys::create_system_tablespace},
        innodb::innodb0types::UNIV_PAGE_SIZE,
        lock::lock0lock::LockSys,
        log::{
            log0group::LogGroupGeometry,
            log0log::Log,
            log0store::{FilePageStore, PageStore},
        },
        mtr::{
            mtr0env::{PageEnv, PoolStack},
            mtr0mtr::{LogSink, MtrEnv},
        },
        os::os0io::default_backend,
        row::{row0env::RowEnv, row0row::RowIdAlloc},
        srv::{
            srv0srv::Config,
            srv0start::{SrvLogConfig, srv_start_log_and_recover},
        },
        trx::{trx0sys::TrxSys, trx0trx::Trx},
    };

    /// Pages of `ibdata1` (16 MiB, auto-extending).
    pub const SYS_PAGES: u32 = 1024;

    /// The redo log configuration of [`DiskDb`] (that of the C oracle).
    pub fn log_cfg(dir: &Path) -> SrvLogConfig {
        SrvLogConfig {
            log_dir: dir.to_path_buf(),
            n_files: 2,
            file_size: 4 << 20,
            buf_size: 384 * 1024,
            use_checksums: true,
            recovery_memory: 32 << 20,
            force_recovery: 0,
        }
    }

    /// An engine on the files of a directory.
    pub struct DiskDb {
        pub fil: Arc<Fil>,
        pub log: Arc<Log>,
        pub stack: Arc<PoolStack>,
        pub lock_sys: LockSys,
        pub sys: TrxSys,
        /// The transactions recovered from the undo logs at startup.
        pub recovered: Vec<Arc<Trx>>,
        /// `dict_operation` and `table_id` of each, before the rollback.
        pub marks: Vec<(crate::trx::trx0types::TrxDictOp, u64)>,
        pub row: RowEnv,
        pub dict: DictSys,
        pub ad: DictAdapters,
    }

    fn config(dir: &Path) -> Arc<Config> {
        let home = format!("{}/", dir.display());
        Arc::new(Config {
            data_home: home.clone(),
            log_dir: home,
            ..Default::default()
        })
    }

    async fn stack(
        fil: Arc<Fil>,
        log: Arc<Log>,
        lock_sys: &LockSys,
        sys_pages: u32,
    ) -> Arc<PoolStack> {
        let mut cfg = BufPoolConfig::with_frames(1024);
        cfg.pool_impl = PoolImpl::Hash;
        let deps = PoolDeps {
            fil: fil.clone(),
            wal: Arc::new(RedoWal(log.clone())),
            doublewrite: None,
            runtime: TokioRuntime::current(),
            background_flusher: false,
        };
        let pool = BufPool::new(cfg, deps).unwrap();
        let menv = MtrEnv::new(
            fil,
            Some(SysAutoExtend::default_for(sys_pages)),
            Some(lock_sys.clone()),
        );
        Arc::new(PoolStack::new(pool, LogSink::Redo(log), menv))
    }

    fn sys_fil(dir: &Path, pages: usize) -> Arc<Fil> {
        let fil = Arc::new(Fil::new_with_config(100, config(dir)));
        let path = dir.join("ibdata1");
        let path = path.to_str().unwrap();
        assert!(fil.space_create(path, 0, 0, FilType::FilTablespace));
        assert!(fil.node_create(path, pages, 0, false));
        fil
    }

    impl DiskDb {
        /// A new database in `dir`: `ibdata1`, two 4 MiB redo logs, the
        /// system tablespace, the transaction system and the dictionary
        /// header and boot tables.
        pub async fn create(dir: &Path) -> DiskDb {
            let path = dir.join("ibdata1");
            std::fs::File::create(&path)
                .unwrap()
                .set_len(u64::from(SYS_PAGES) * UNIV_PAGE_SIZE as u64)
                .unwrap();
            let fil = sys_fil(dir, SYS_PAGES as usize);
            let log = Arc::new(
                Log::create_in_dir(
                    dir,
                    LogGroupGeometry::new(2, 4 << 20),
                    384 * 1024,
                )
                .await
                .unwrap(),
            );
            let lock_sys = LockSys::new();
            let stack =
                stack(fil.clone(), log.clone(), &lock_sys, SYS_PAGES).await;
            log.make_checkpoint_at(&stack.pool, None, true).await.unwrap();
            {
                let mut m = stack.mtr().await.unwrap();
                create_system_tablespace(&mut m, SYS_PAGES).await.unwrap();
                m.commit().await.unwrap();
            }
            Self::boot(fil, log, stack, lock_sys).await
        }

        /// Restarts on the files of `dir`: crash recovery from the redo
        /// log, the transaction system with the recovered transactions
        /// (not rolled back yet), the boot tables.
        pub async fn open(dir: &Path) -> DiskDb {
            let backend = default_backend();
            let store = FilePageStore::open_dir(&*backend, dir, &["ibdata1"])
                .await
                .unwrap();
            let lsns = store.system_flushed_lsn_range().await.unwrap();
            let (log, _) = srv_start_log_and_recover(
                &*backend,
                &log_cfg(dir),
                false,
                &store,
                lsns,
            )
            .await
            .unwrap();
            store.flush().await.unwrap();
            drop(store);
            let log = Arc::new(log);
            let pages = (std::fs::metadata(dir.join("ibdata1")).unwrap().len()
                / UNIV_PAGE_SIZE as u64) as u32;
            let fil = sys_fil(dir, pages as usize);
            fil.load_single_table_tablespaces().await;
            let lock_sys = LockSys::new();
            let stack =
                stack(fil.clone(), log.clone(), &lock_sys, pages).await;
            Self::boot(fil, log, stack, lock_sys).await
        }

        async fn boot(
            fil: Arc<Fil>,
            log: Arc<Log>,
            stack: Arc<PoolStack>,
            lock_sys: LockSys,
        ) -> DiskDb {
            let io = PageEnv::Pool(stack.clone());
            let (sys, recovered) =
                TrxSys::open(io.clone(), lock_sys.clone()).await.unwrap();
            let dict = DictSys::new();
            let hdr = crate::dict::dict0boot::FspDictHeader::new(io.clone());
            let snap = hdr.read_header().await.unwrap();
            dict_boot(&dict, &snap).await.unwrap();
            let row = RowEnv::new(
                io,
                sys.clone(),
                Arc::new(RowIdAlloc::new(
                    crate::dict::dict0boot::dict_boot_row_id(snap.row_id),
                    None,
                )),
            );
            let ad = DictAdapters::new(row.clone(), fil.clone());
            let mark = |t: &Arc<Trx>| {
                let i = t.lock_inner();
                (i.dict_operation, i.table_id)
            };
            let marks = recovered.iter().map(mark).collect();
            DiskDb {
                fil,
                log,
                stack,
                lock_sys,
                sys,
                recovered,
                marks,
                row,
                dict,
                ad,
            }
        }

        /// The page environment.
        pub fn io(&self) -> PageEnv {
            PageEnv::Pool(self.stack.clone())
        }

        /// A clean shutdown: every page written, a checkpoint, the flushed
        /// LSN stamped in `ibdata1`.
        pub async fn shutdown(self) {
            let pool = &self.stack.pool;
            self.log.make_checkpoint_at(pool, None, true).await.unwrap();
            pool.shutdown(ShutdownFlush::Normal).await.unwrap();
            let lsn = self.log.get_lsn();
            self.log.make_checkpoint_at(pool, None, true).await.unwrap();
            self.fil.write_flushed_lsn_to_data_files(lsn).await.unwrap();
        }

        /// A crash: the log is written up to its current end, no page is.
        pub async fn crash(self) {
            let lsn = self.log.get_lsn();
            self.log.flush_up_to(lsn).await.unwrap();
            self.stack.pool.shutdown(ShutdownFlush::NoFlush).await.unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use std::sync::Arc;

    use super::disk::DiskDb;
    use crate::{
        dict::{
            dict0boot::{SYS_COLUMNS, SYS_FIELDS, SYS_INDEXES, SYS_TABLES},
            dict0crea::DdlFil,
            dict0err::DictErr,
            dict0load::{DictFil, SysKey, SysTableReader},
            dict0mem::{DictName, DictTable},
            dict0rec::SysRec,
            dict0sysmem::MemSysTables,
        },
        fsp::fsp0fsp::fsp_validate,
        row::{
            row0ins::{InsNode, row_insert_for_client},
            row0types::RowTable,
        },
    };

    /// The SYS_TABLES / SYS_COLUMNS / SYS_INDEXES / SYS_FIELDS rows of a
    /// few tables, with their keys in a non-sorted order.
    fn sys_rows() -> Vec<(&'static str, SysRec)> {
        use crate::dict::dict0mem::{
            DICT_CLUSTERED, DICT_TF_COMPACT, DICT_UNIQUE, DictIndex,
        };
        use crate::dict::dict0rec::{
            SysCols, SysColumnsRow, SysFieldsRow, SysIndexesRow, SysTablesRow,
        };
        let sc = SysCols { trx_id: 0, roll_ptr: 0 };
        let mut out = Vec::new();
        for (n, name) in ["db/t3", "db/t1", "dc/t2", "db/t10", "dbx/t"]
            .into_iter()
            .enumerate()
        {
            let mut t = DictTable::new(name, 0, 2, DICT_TF_COMPACT);
            t.id = 100 - n as u64;
            t.add_col("a", 6, 0, 4);
            t.add_col("b", 1, 0, 20);
            out.push((SYS_TABLES, SysTablesRow::from_table(&t).to_rec(sc)));
            for i in 0..2 {
                out.push((
                    SYS_COLUMNS,
                    SysColumnsRow::from_table(&t, i).to_rec(sc),
                ));
            }
            let mut i = DictIndex::new_proto(
                name,
                "PRIMARY",
                0,
                DICT_CLUSTERED | DICT_UNIQUE,
                1,
            );
            i.add_field("a", 0);
            i.id = 200 + n as u64;
            out.push((
                SYS_INDEXES,
                SysIndexesRow::from_index(t.id, &i).to_rec(sc),
            ));
            out.push((SYS_FIELDS, SysFieldsRow::from_index(&i, 0).to_rec(sc)));
        }
        out
    }

    /// Inserts `rec` into system table `table` with the row layer, in
    /// transaction `trx`.
    async fn row_insert(
        db: &DiskDb,
        trx: &Arc<crate::trx::trx0trx::Trx>,
        table: &Arc<DictTable>,
        rec: &SysRec,
    ) {
        let rt = Arc::new(RowTable::new(table.clone()));
        db.row.add_table(rt.clone());
        let mut node = InsNode::new(rt.clone());
        node.row = crate::dict::dict0adapt::sys_row_of(&rt, rec).unwrap();
        row_insert_for_client(&db.row, trx, &mut node).await.unwrap();
    }

    /// The reader returns what an in-memory store with the same rows
    /// returns, for equality and prefix scans of every index of the boot
    /// tables, the system columns aside.
    #[tokio::test]
    async fn reader_matches_memory_store() {
        let dir = tempfile::tempdir().unwrap();
        let db = DiskDb::create(dir.path()).await;
        let mem = MemSysTables::new();
        let trx = db.sys.trx_allocate();
        for (name, rec) in sys_rows() {
            let t = db.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
            row_insert(&db, &trx, &t, &rec).await;
            mem.insert(&t, rec).unwrap();
        }
        trx.commit().await.unwrap();
        let strip = |t: &DictTable, v: Vec<SysRec>, clust: bool| {
            v.into_iter()
                .map(|mut r| {
                    if clust {
                        // DB_TRX_ID and DB_ROLL_PTR.
                        let n = t.indexes[0].n_uniq;
                        r.fields[n] = None;
                        r.fields[n + 1] = None;
                    }
                    r
                })
                .collect::<Vec<_>>()
        };
        let keys = |b: &[&[u8]]| -> Vec<SysKey> {
            let mut k = vec![SysKey::Prefix(vec![])];
            for x in b {
                k.push(SysKey::Eq(x.to_vec()));
                k.push(SysKey::Prefix(x.to_vec()));
            }
            k
        };
        let id = |v: u64| v.to_be_bytes().to_vec();
        let cases: Vec<(&str, Vec<SysKey>)> = vec![
            (
                SYS_TABLES,
                keys(&[b"db/", b"db/t1", b"db/t", b"dc/t2", b"zz", b"d"]),
            ),
            (SYS_COLUMNS, keys(&[&id(97), &id(100), &id(5)])),
            (SYS_INDEXES, keys(&[&id(99), &id(1)])),
            (SYS_FIELDS, keys(&[&id(202), &id(204), &id(300)])),
        ];
        let mut n_nonempty = 0;
        for (name, keys) in cases {
            let t = db.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
            for index in &t.indexes {
                let clust = index.is_clust();
                for key in &keys {
                    let got = db.ad.scan(&t, index, key).await.unwrap();
                    let want = mem.scan(&t, index, key).await.unwrap();
                    n_nonempty += usize::from(!got.is_empty());
                    assert_eq!(
                        strip(&t, got, clust),
                        strip(&t, want, clust),
                        "{name}.{} {key:?}",
                        index.name
                    );
                }
            }
        }
        assert!(n_nonempty > 10);
        // SYS_TABLES.ID_IND by table id.
        let st = db.dict.table_check_if_in_cache(b"SYS_TABLES").unwrap();
        let r = db
            .ad
            .scan(&st, &st.indexes[1], &SysKey::Eq(id(98)))
            .await
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].fields[1].as_deref(), Some(&b"dc/t2"[..]));
        db.shutdown().await;
    }

    /// Delete-marked records are returned with their mark.
    #[tokio::test]
    async fn reader_returns_delete_marked_records() {
        use crate::row::row0updn::{UpdNode, row_update_for_client};
        let dir = tempfile::tempdir().unwrap();
        let db = DiskDb::create(dir.path()).await;
        let trx = db.sys.trx_allocate();
        let st = db.dict.table_check_if_in_cache(b"SYS_TABLES").unwrap();
        let rows = sys_rows();
        for (_, rec) in rows.iter().filter(|(n, _)| *n == SYS_TABLES) {
            row_insert(&db, &trx, &st, rec).await;
        }
        trx.commit().await.unwrap();
        // Delete-mark db/t1.
        let rt = Arc::new(RowTable::new(st.clone()));
        let mut node = UpdNode::new(rt.clone());
        node.is_delete = true;
        let key = crate::row::row0types::tuple_of(vec![
            crate::row::row0types::data_field(
                crate::row::row0types::col_dtype(&st.cols[0]),
                b"db/t1",
            ),
        ]);
        {
            let mut m = db.row.io.mtr().await.unwrap();
            node.position_on_ref(&mut m, &key).await.unwrap();
        }
        let trx = db.sys.trx_allocate();
        row_update_for_client(&db.row, &trx, &mut node).await.unwrap();
        let r = db
            .ad
            .scan(&st, &st.indexes[0], &SysKey::Prefix(b"db/".to_vec()))
            .await
            .unwrap();
        let names: Vec<_> = r
            .iter()
            .map(|r| (r.fields[0].clone().unwrap(), r.deleted))
            .collect();
        assert_eq!(
            names,
            vec![
                (b"db/t1".to_vec(), true),
                (b"db/t10".to_vec(), false),
                (b"db/t3".to_vec(), false)
            ]
        );
        trx.commit().await.unwrap();
        db.shutdown().await;
    }

    /// Single-table tablespaces: create (file, registry, pool, header),
    /// rename, reopen after a restart, recreate, delete.
    #[tokio::test]
    async fn tablespace_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let db = DiskDb::create(dir.path()).await;
        assert!(db.ad.mkdir("db").await);
        assert!(db.ad.mkdir("db").await);
        let n1 = DictName::from("db/t1");
        let s1 = db.ad.create_tablespace(&n1, 0).await.unwrap();
        assert!(s1 > 0);
        let new = dir.path().join(format!("db/#ddl-{s1}.ibd"));
        assert!(new.exists());
        let n2 = DictName::from("db/t2");
        let s2 = db.ad.create_tablespace(&n2, 0x21).await.unwrap();
        assert_eq!(s2, s1 + 1);
        for s in [s1, s2] {
            let io = db.io();
            let mut m = io.mtr().await.unwrap();
            fsp_validate(&mut m, s).await.unwrap();
            m.commit().await.unwrap();
        }
        assert_eq!(db.fil.space_get_by_id(s2).unwrap().flags, 0x21);
        // Rename, then use the space (a page write and flush).
        let n3 = DictName::from("db/t3");
        assert!(db.ad.rename_tablespace(s1, "db/t3").await);
        assert!(!new.exists());
        assert!(dir.path().join("db/t3.ibd").exists());
        assert!(db.ad.rename_tablespace(s2, "db/t2").await);
        assert!(!db.ad.rename_tablespace(s1, "db/t2").await);
        {
            let io = db.io();
            let mut m = io.mtr().await.unwrap();
            let r = crate::btr::btr0btr::btr_create(&mut m, 0, s1, 4242, true)
                .await
                .unwrap();
            assert!(r.is_some());
            m.commit().await.unwrap();
        }
        // Recreate: a new id and an empty space.
        let s4 = db.ad.recreate_tablespace(s2, &n2).await.unwrap().unwrap();
        assert!(s4 > s2);
        assert!(!db.fil.space_exists_in_mem(s2));
        assert_eq!(db.fil.space_get_by_id(s4).unwrap().flags, 0x21);
        assert_eq!(db.ad.recreate_tablespace(s2, &n2).await.unwrap(), None);
        {
            let io = db.io();
            let mut m = io.mtr().await.unwrap();
            fsp_validate(&mut m, s1).await.unwrap();
            m.commit().await.unwrap();
        }
        db.shutdown().await;

        // After a restart the spaces are found again.
        let db = DiskDb::open(dir.path()).await;
        assert!(db.fil.space_exists_in_mem(s1));
        assert!(db.fil.space_exists_in_mem(s4));
        assert!(db.fil.max_assigned_space_id() >= s4);
        let io = db.io();
        let mut m = io.mtr().await.unwrap();
        fsp_validate(&mut m, s1).await.unwrap();
        m.commit().await.unwrap();
        drop(m);
        // Delete.
        assert!(db.ad.delete_tablespace(s1).await);
        assert!(!dir.path().join("db/t3.ibd").exists());
        assert!(!db.ad.delete_tablespace(s1).await);
        assert!(!db.ad.space_for_table_exists(s1, &n3, false).await.unwrap());
        db.shutdown().await;

        // A space not loaded at startup is opened on demand, if the id in
        // its file matches.
        let db = DiskDb::open(dir.path()).await;
        assert!(db.fil.space_free(s4));
        assert!(
            !db.ad.space_for_table_exists(s4 + 1, &n2, false).await.unwrap()
        );
        assert!(!db.ad.space_for_table_exists(s4, &n2, true).await.unwrap());
        // If the file is there but can't be opened, nobody knows.
        let path = dir.path().join("db/t2.ibd");
        let aside = dir.path().join("t2");
        std::fs::rename(&path, &aside).unwrap();
        assert!(!db.ad.space_for_table_exists(s4, &n2, false).await.unwrap());
        std::fs::create_dir(&path).unwrap();
        let r = db.ad.space_for_table_exists(s4, &n2, false).await;
        assert_eq!(r, Err(DictErr::IoError));
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&aside, &path).unwrap();
        assert!(db.ad.space_for_table_exists(s4, &n2, false).await.unwrap());
        assert!(db.ad.space_for_table_exists(0, &n2, false).await.unwrap());
        let io = db.io();
        let mut m = io.mtr().await.unwrap();
        fsp_validate(&mut m, s4).await.unwrap();
        m.commit().await.unwrap();
        drop(m);
        db.shutdown().await;
    }
}

#[cfg(test)]
mod ddl_tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use std::sync::Arc;

    use super::disk::DiskDb;
    use crate::{
        btr::btr0btr::btr_validate_index,
        buf::pool::{BufferPool, ShutdownFlush},
        data::data0types::{DATA_INT, DATA_NOT_NULL, DATA_VARCHAR},
        dict::{
            dict0adapt::DictAdapters,
            dict0boot::{
                FspDictHeader, SYS_COLUMNS, SYS_FIELDS, SYS_FOREIGN,
                SYS_FOREIGN_COLS, SYS_INDEXES, SYS_TABLES,
            },
            dict0crea::{
                BtrBtreeOps, DictDdl, DictTrx, ForeignKeySpec, SysTableWriter,
            },
            dict0load::{SysKey, SysTableReader},
            dict0mem::{
                DICT_CLUSTERED, DICT_TF_COMPACT, DICT_UNIQUE, DictIndex,
                DictTable, FIL_NULL,
            },
            dict0rec::{SysIndexesRow, SysRec},
        },
        fsp::fsp0fsp::fsp_validate,
        row::{
            row0ins::{InsNode, row_insert_for_client},
            row0types::{RowTable, col_dtype, data_field, null_field},
        },
        trx::trx0types::TrxDictOp,
    };

    const NN: u32 = DATA_NOT_NULL as u32;

    type Ddl<'a> =
        DictDdl<'a, DictAdapters, BtrBtreeOps, FspDictHeader, DictAdapters>;

    fn ddl(db: &DiskDb, file_per_table: bool) -> Ddl<'_> {
        DictDdl {
            sys: &db.dict,
            store: &db.ad,
            btr: db.ad.btr(),
            hdr: db.ad.hdr(),
            fil: &db.ad,
            file_per_table,
        }
    }

    fn table(name: &str, comp: bool) -> DictTable {
        let mut t =
            DictTable::new(name, 0, 3, if comp { DICT_TF_COMPACT } else { 0 });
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

    /// A summary of a cached table that a reload must reproduce.
    fn summary(t: &DictTable) -> String {
        let mut s = format!(
            "{} id={} space={} flags={:#x} n_cols={}\n",
            t.name,
            t.id,
            t.space,
            t.flags,
            t.n_cols()
        );
        for c in &t.cols {
            s += &format!(
                "  col {} {} {} {}\n",
                c.mtype, c.prtype, c.len, c.ind
            );
        }
        for i in 0..t.n_def() {
            s += &format!("  name {}\n", t.col_name(i));
        }
        for i in &t.indexes {
            s += &format!(
                "  index {} id={} type={} page={} space={} n_uniq={} [{}]\n",
                i.name,
                i.id,
                i.type_,
                i.page,
                i.space,
                i.n_uniq,
                i.fields
                    .iter()
                    .map(|f| format!("{}:{}", f.name, f.prefix_len))
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
        let mut f: Vec<_> =
            t.foreign_list.iter().map(|f| f.to_string()).collect();
        f.sort();
        let mut r: Vec<_> =
            t.referenced_list.iter().map(|f| f.to_string()).collect();
        r.sort();
        s += &format!("  foreign {f:?} referenced {r:?}\n");
        s
    }

    async fn load(db: &DiskDb, name: &str) -> Option<Arc<DictTable>> {
        let g = db.dict.mutex_enter().await;
        db.ad
            .loader(&db.dict)
            .table_get_low(&g, name.as_bytes())
            .await
            .unwrap()
    }

    /// The undeleted rows of system table `name`.
    async fn rows(db: &DiskDb, name: &str) -> Vec<SysRec> {
        let t = db.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
        db.ad
            .scan(&t, &t.indexes[0], &SysKey::Prefix(vec![]))
            .await
            .unwrap()
            .into_iter()
            .filter(|r| !r.deleted)
            .collect()
    }

    /// Validates the trees of `t` and its tablespace.
    async fn validate(db: &DiskDb, t: &DictTable) {
        let rt = RowTable::new(Arc::new(t.clone()));
        let io = db.io();
        let mut m = io.mtr().await.unwrap();
        for i in &rt.indexes {
            btr_validate_index(&mut m, &i.def).await.unwrap();
            m.commit().await.unwrap();
        }
        fsp_validate(&mut m, t.space).await.unwrap();
        m.commit().await.unwrap();
    }

    /// Inserts `(a, b, c)` into `t` in a transaction of its own.
    async fn insert_row(db: &DiskDb, t: &Arc<DictTable>, a: u32, c: u32) {
        let rt = Arc::new(RowTable::new(t.clone()));
        db.row.add_table(rt.clone());
        let mut node = InsNode::new(rt.clone());
        let ty = |i: usize| col_dtype(&t.cols[i]);
        node.row.fields[0] = data_field(ty(0), &a.to_be_bytes());
        node.row.fields[1] = data_field(ty(1), format!("row{a}").as_bytes());
        node.row.fields[2] = if c == 0 {
            null_field(ty(2))
        } else {
            data_field(ty(2), &c.to_be_bytes())
        };
        let trx = db.sys.trx_allocate();
        row_insert_for_client(&db.row, &trx, &mut node).await.unwrap();
        trx.commit().await.unwrap();
    }

    /// The first fields of the clustered records of `t`.
    async fn keys(db: &DiskDb, t: &Arc<DictTable>) -> Vec<Vec<u8>> {
        let rt = RowTable::new(t.clone());
        let io = db.io();
        let mut m = io.mtr().await.unwrap();
        crate::row::row0test::keys(&mut m, rt.clust())
            .await
            .into_iter()
            .filter(|(_, d)| !d)
            .map(|(k, _)| k.unwrap())
            .collect()
    }

    /// Creates `name` (PRIMARY(a), k(c)) and commits.
    async fn create(
        db: &DiskDb,
        name: &str,
        fpt: bool,
        comp: bool,
    ) -> Arc<DictTable> {
        let latch = db.dict.lock_data_dictionary().await;
        let trx = db.ad.new_dict_trx().await.unwrap();
        let d = ddl(db, fpt);
        let t = d.create_table(&latch, &trx, table(name, comp)).await.unwrap();
        for i in indexes(name) {
            d.create_index(&latch, &trx, i).await.unwrap();
        }
        trx.commit().await.unwrap();
        db.dict.table_get_on_id_in_cache(t.id).unwrap()
    }

    /// A new database with SYS_FOREIGN and SYS_FOREIGN_COLS, as at the
    /// first startup.
    async fn new_db(dir: &std::path::Path) -> DiskDb {
        let db = DiskDb::create(dir).await;
        db.ad.register_sys_tables(&db.dict);
        let trx = db.ad.new_dict_trx().await.unwrap();
        ddl(&db, false)
            .create_or_check_foreign_constraint_tables(&trx)
            .await
            .unwrap();
        drop(trx);
        db.ad.register_sys_tables(&db.dict);
        db
    }

    /// A restarted database: recovered transactions rolled back (and the
    /// tables of interrupted CREATEs dropped from the cache), SYS_FOREIGN
    /// loaded.
    async fn reopen(dir: &std::path::Path) -> DiskDb {
        let db = DiskDb::open(dir).await;
        db.ad.register_sys_tables(&db.dict);
        {
            let g = db.dict.mutex_enter().await;
            let l = db.ad.loader(&db.dict);
            l.load_sys_table(&g, SYS_TABLES).await.unwrap();
        }
        // dict_create_or_check_foreign_constraint_tables at startup.
        let trx = db.ad.new_dict_trx().await.unwrap();
        ddl(&db, false)
            .create_or_check_foreign_constraint_tables(&trx)
            .await
            .unwrap();
        drop(trx);
        db.ad.register_sys_tables(&db.dict);
        let mut undo = db.row.undoer();
        db.sys
            .rollback_or_clean_recovered(&db.recovered, &mut undo)
            .await
            .unwrap();
        for &(op, id) in &db.marks {
            let latch = db.dict.lock_data_dictionary().await;
            let trx = db.ad.new_dict_trx().await.unwrap();
            ddl(&db, false)
                .cleanup_after_rollback(&latch, &trx, op, id)
                .await
                .unwrap();
            trx.commit().await.unwrap();
        }
        db
    }

    /// DDL through the adapters on a database on disk, then a restart:
    /// every table loads back as it was cached, with its rows.
    #[tokio::test]
    async fn ddl_then_restart_loads_identical() {
        let dir = tempfile::tempdir().unwrap();
        let db = new_db(dir.path()).await;
        assert!(ddl(&db, true).create_database("db").await);
        let t1 = create(&db, "db/t1", true, true).await;
        let t2 = create(&db, "db/t2", false, false).await;
        let t3 = create(&db, "db/t3", true, true).await;
        let t4 = create(&db, "db/t4", true, false).await;
        assert!(t1.space > 0 && t3.space > t1.space);
        assert_eq!(t2.space, 0);
        for (t, n) in [(&t1, 30), (&t2, 20), (&t3, 10), (&t4, 5)] {
            for a in 1..=n {
                insert_row(&db, t, a, a % 7).await;
            }
        }
        let latch = db.dict.lock_data_dictionary().await;
        let trx = db.ad.new_dict_trx().await.unwrap();
        let d = ddl(&db, true);
        // t3.c references t1.a.
        let ids = d
            .add_foreign_constraints(
                &latch,
                &trx,
                b"db/t3",
                &[ForeignKeySpec::new(&["c"], "t1", &["a"])],
            )
            .await
            .unwrap();
        assert_eq!(ids.len(), 1);
        trx.commit().await.unwrap();
        // RENAME t2 (system tablespace) and t4 (its own tablespace).
        d.rename_table(&latch, &trx, b"db/t2", b"db/t2r").await.unwrap();
        d.rename_table(&latch, &trx, b"db/t4", b"db/t4r").await.unwrap();
        trx.commit().await.unwrap();
        db.ad.loader(&db.dict).restore_file_names(&[t4.id]).await;
        assert!(dir.path().join("db/t4r.ibd").exists());
        assert!(!dir.path().join("db/t4.ibd").exists());
        // DROP INDEX k of t2r.
        let t2r = {
            let g = latch.mutex_guard().unwrap();
            let l = db.ad.loader(&db.dict);
            l.table_get_low(g, b"db/t2r").await.unwrap().unwrap()
        };
        let k = t2r.indexes.iter().find(|i| i.name == "k").unwrap().clone();
        assert_ne!(k.page, FIL_NULL);
        d.drop_index(&latch, &trx, t2r.id, k.id).await.unwrap();
        trx.commit().await.unwrap();
        db.dict.index_remove_from_cache(t2r.id, k.id).unwrap();
        d.free_dropped_index(&trx, k.id).await.unwrap();
        trx.commit().await.unwrap();
        // TRUNCATE t1 is refused: t3 references it.
        assert!(d.truncate_table(&latch, &trx, b"db/t1").await.is_err());
        // TRUNCATE t3: a new table id and a new tablespace.
        d.truncate_table(&latch, &trx, b"db/t3").await.unwrap();
        trx.commit().await.unwrap();
        // DROP t4r.
        d.drop_table(&latch, &trx, b"db/t4r", false).await.unwrap();
        trx.commit().await.unwrap();
        assert!(!dir.path().join("db/t4r.ibd").exists());
        drop(trx);
        drop(latch);
        assert!(load(&db, "db/t4r").await.is_none());
        let names = ["db/t1", "db/t2r", "db/t3"];
        let mut before = Vec::new();
        for n in names {
            let t = load(&db, n).await.unwrap();
            validate(&db, &t).await;
            before.push(summary(&t));
        }
        let t3n = load(&db, "db/t3").await.unwrap();
        assert_ne!(t3n.id, t3.id);
        assert_ne!(t3n.space, t3.space);
        assert!(keys(&db, &t3n).await.is_empty());
        assert!(
            !dir.path().join("db/t3.ibd").exists() || t3n.space != t3.space
        );
        assert_eq!(
            keys(&db, &load(&db, "db/t1").await.unwrap()).await.len(),
            30
        );
        let mut sys_rows = Vec::new();
        for s in [
            SYS_TABLES,
            SYS_COLUMNS,
            SYS_INDEXES,
            SYS_FIELDS,
            SYS_FOREIGN,
            SYS_FOREIGN_COLS,
        ] {
            sys_rows.push(rows(&db, s).await.len());
        }
        // SYS_FOREIGN, SYS_FOREIGN_COLS, t1, t2r, t3; one constraint.
        assert_eq!(sys_rows[0], 5);
        assert_eq!(sys_rows[4], 1);
        assert_eq!(sys_rows[5], 1);
        db.shutdown().await;

        let db = reopen(dir.path()).await;
        assert!(db.recovered.is_empty());
        for (n, b) in names.iter().zip(&before) {
            let t = load(&db, n).await.unwrap();
            assert_eq!(&summary(&t), b, "{n}");
            validate(&db, &t).await;
        }
        assert!(load(&db, "db/t2").await.is_none());
        assert!(load(&db, "db/t4r").await.is_none());
        let t2r = load(&db, "db/t2r").await.unwrap();
        assert_eq!(keys(&db, &t2r).await.len(), 20);
        let t3 = load(&db, "db/t3").await.unwrap();
        assert!(keys(&db, &t3).await.is_empty());
        for s in [
            SYS_TABLES,
            SYS_COLUMNS,
            SYS_INDEXES,
            SYS_FIELDS,
            SYS_FOREIGN,
            SYS_FOREIGN_COLS,
        ]
        .iter()
        .zip(&sys_rows)
        {
            assert_eq!(rows(&db, s.0).await.len(), *s.1, "{}", s.0);
        }
        // The tables are usable: more rows.
        // (t1 and t3 have a foreign key: the row layer does not insert
        // into them until foreign key checks exist.)
        insert_row(&db, &t2r, 21, 3).await;
        assert_eq!(keys(&db, &t2r).await.len(), 21);
        let t1 = load(&db, "db/t1").await.unwrap();
        assert_eq!(keys(&db, &t1).await.len(), 30);

        db.shutdown().await;
    }

    /// Rolling back CREATE TABLE + CREATE INDEX removes the rows and frees
    /// the trees (the undo of the SYS_INDEXES inserts,
    /// `dict_drop_index_tree`); the pages are reused by the next CREATE.
    #[tokio::test]
    async fn rollback_of_create_frees_the_trees() {
        let dir = tempfile::tempdir().unwrap();
        let db = new_db(dir.path()).await;
        let n_tables = rows(&db, SYS_TABLES).await.len();
        let n_indexes = rows(&db, SYS_INDEXES).await.len();
        let latch = db.dict.lock_data_dictionary().await;
        let trx = db.ad.new_dict_trx().await.unwrap();
        let d = ddl(&db, false);
        let t =
            d.create_table(&latch, &trx, table("db/r", true)).await.unwrap();
        let mut pages = Vec::new();
        for i in indexes("db/r") {
            pages.push(d.create_index(&latch, &trx, i).await.unwrap().page);
        }
        assert_eq!(trx.dict_operation(), (TrxDictOp::Table, t.id));
        assert_eq!(rows(&db, SYS_INDEXES).await.len(), n_indexes + 2);
        trx.rollback().await.unwrap();
        d.cleanup_after_rollback(&latch, &trx, TrxDictOp::Table, t.id)
            .await
            .unwrap();
        drop(trx);
        assert!(db.dict.table_get_on_id_in_cache(t.id).is_none());
        assert_eq!(rows(&db, SYS_TABLES).await.len(), n_tables);
        assert_eq!(rows(&db, SYS_INDEXES).await.len(), n_indexes);
        {
            let io = db.io();
            let mut m = io.mtr().await.unwrap();
            fsp_validate(&mut m, 0).await.unwrap();
            m.commit().await.unwrap();
        }
        // The freed roots are allocated again.
        let trx = db.ad.new_dict_trx().await.unwrap();
        let t =
            d.create_table(&latch, &trx, table("db/r", true)).await.unwrap();
        let mut again = Vec::new();
        for i in indexes("db/r") {
            again.push(d.create_index(&latch, &trx, i).await.unwrap().page);
        }
        again.sort();
        pages.sort();
        assert_eq!(again, pages);
        trx.commit().await.unwrap();
        drop(trx);
        drop(latch);
        let t = load(&db, "db/r").await.unwrap();
        validate(&db, &t).await;
        db.shutdown().await;
    }

    /// A crash in the middle of CREATE TABLE (rows, trees and the `.ibd`
    /// written, not committed): recovery rolls the transaction back, the
    /// table is gone, and the other tables are intact.
    #[tokio::test]
    async fn crash_mid_create_is_rolled_back() {
        let dir = tempfile::tempdir().unwrap();
        let db = new_db(dir.path()).await;
        assert!(ddl(&db, true).create_database("db").await);
        let keep = create(&db, "db/keep", true, true).await;
        insert_row(&db, &keep, 1, 1).await;
        let before = summary(&load(&db, "db/keep").await.unwrap());
        let n_tables = rows(&db, SYS_TABLES).await.len();
        let n_indexes = rows(&db, SYS_INDEXES).await.len();
        let latch = db.dict.lock_data_dictionary().await;
        let trx = db.ad.new_dict_trx().await.unwrap();
        let d = ddl(&db, true);
        let t =
            d.create_table(&latch, &trx, table("db/x", true)).await.unwrap();
        for i in indexes("db/x") {
            d.create_index(&latch, &trx, i).await.unwrap();
        }
        let t2 = d.create_table(&latch, &trx, table("db/y", false)).await;
        assert!(t2.is_ok());
        drop(trx);
        drop(latch);
        db.crash().await;

        let db = reopen(dir.path()).await;
        assert_eq!(db.marks, [(TrxDictOp::Table, t.id)]);
        assert!(load(&db, "db/x").await.is_none());
        assert!(load(&db, "db/y").await.is_none());
        assert_eq!(rows(&db, SYS_TABLES).await.len(), n_tables);
        assert_eq!(rows(&db, SYS_INDEXES).await.len(), n_indexes);
        let k = load(&db, "db/keep").await.unwrap();
        assert_eq!(summary(&k), before);
        assert_eq!(keys(&db, &k).await.len(), 1);
        validate(&db, &k).await;
        let io = db.io();
        let mut m = io.mtr().await.unwrap();
        fsp_validate(&mut m, 0).await.unwrap();
        m.commit().await.unwrap();
        drop(m);
        // The SYS_INDEXES rows of the rolled-back indexes are gone, so the
        // name can be used again.
        let t = create(&db, "db/x", false, true).await;
        validate(&db, &t).await;
        let row: Vec<_> = rows(&db, SYS_INDEXES)
            .await
            .iter()
            .map(|r| SysIndexesRow::from_rec(r).unwrap())
            .filter(|r| r.table_id == t.id)
            .collect();
        assert_eq!(row.len(), 2);
        db.shutdown().await;
    }

    /// A crash right after DROP TABLE deleted the `.ibd` file, before the
    /// commit wrote the log: recovery finishes the DROP.
    #[tokio::test]
    async fn crash_after_drop_deleted_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = new_db(dir.path()).await;
        assert!(ddl(&db, true).create_database("db").await);
        create(&db, "db/x", true, true).await;
        let lsn = db.log.get_lsn();
        db.log.flush_up_to(lsn).await.unwrap();
        let latch = db.dict.lock_data_dictionary().await;
        let trx = db.ad.new_dict_trx().await.unwrap();
        let d = ddl(&db, true);
        d.drop_table(&latch, &trx, b"db/x", false).await.unwrap();
        assert!(!dir.path().join("db/x.ibd").exists());
        drop(trx);
        drop(latch);
        // Unlike `crash`, without writing the rest of the log.
        db.stack.pool.shutdown(ShutdownFlush::NoFlush).await.unwrap();
        drop(db);

        let db = reopen(dir.path()).await;
        assert!(rows(&db, SYS_INDEXES).await.iter().all(|r| {
            let r = SysIndexesRow::from_rec(r).unwrap();
            r.name.as_bytes() != b"k"
        }));
        assert!(load(&db, "db/x").await.is_none());
        db.shutdown().await;
    }

    /// Cuts the last mini-transaction, which ends at `end`, off the log
    /// files of a crashed database that never wrapped around.
    fn lose_last_mtr(dir: &std::path::Path, end: u64) {
        use crate::log::{
            log0block::{log_block_set_data_len, log_block_store_checksum},
            log0types::{LOG_FILE_HDR_SIZE, LOG_START_LSN},
        };
        let (mut block, mut len) = (end / 512 * 512, end as usize % 512 - 1);
        if len <= 12 {
            // It ends with the first bytes of a block: cut the one before.
            (block, len) = (block - 512, 507);
        }
        let path = dir.join("ib_logfile0");
        let mut log = std::fs::read(&path).unwrap();
        let at = (block - LOG_START_LSN) as usize + LOG_FILE_HDR_SIZE;
        let (b, rest) = log[at..].split_at_mut(512);
        log_block_set_data_len(b, len);
        log_block_store_checksum(b);
        rest[..512].fill(0);
        std::fs::write(&path, log).unwrap();
    }

    /// A crash that loses the last mini-transaction of
    /// `dict_drop_index_tree`: the root page and `SYS_INDEXES.PAGE_NO` are
    /// freed and written together, so the tree can be dropped again.
    #[tokio::test]
    async fn crash_mid_drop_index_tree_can_be_dropped_again() {
        async fn row_of(db: &DiskDb, id: u64) -> SysIndexesRow {
            rows(db, SYS_INDEXES)
                .await
                .iter()
                .map(|r| SysIndexesRow::from_rec(r).unwrap())
                .find(|r| r.id == id)
                .unwrap()
        }
        async fn drop_tree(db: &DiskDb, id: u64) {
            let name = SYS_INDEXES.as_bytes();
            let si = db.dict.table_check_if_in_cache(name).unwrap();
            let row = row_of(db, id).await;
            assert_ne!(row.page_no, FIL_NULL);
            let d = ddl(db, true);
            d.store.drop_index_tree(d.btr, &si, &row).await.unwrap();
            assert_eq!(row_of(db, id).await.page_no, FIL_NULL);
        }
        let dir = tempfile::tempdir().unwrap();
        let db = new_db(dir.path()).await;
        assert!(ddl(&db, true).create_database("db").await);
        let t = create(&db, "db/x", true, true).await;
        let k = t.indexes[1].id;
        drop_tree(&db, k).await;
        let end = db.log.get_lsn();
        db.crash().await;
        lose_last_mtr(dir.path(), end);

        let db = reopen(dir.path()).await;
        drop_tree(&db, k).await;
        let io = db.io();
        let mut m = io.mtr().await.unwrap();
        fsp_validate(&mut m, t.space).await.unwrap();
        m.commit().await.unwrap();
        drop(m);
        db.shutdown().await;
    }

    /// A crash that loses the last mini-transaction of CREATE INDEX: the
    /// tree and `SYS_INDEXES.PAGE_NO` are written together, so the pages of
    /// the tree don't stay allocated without a row that names them (tables
    /// C1).
    #[tokio::test]
    async fn crash_mid_create_index_leaks_no_page() {
        use crate::fsp::fsp0fsp::{
            XDES_FREE_BIT, xdes_at, xdes_get_descriptor,
        };
        async fn is_free(db: &DiskDb, page: u32) -> bool {
            let io = db.io();
            let mut m = io.mtr().await.unwrap();
            let x = xdes_get_descriptor(&mut m, 0, page).await.unwrap();
            let x = xdes_at(&mut m, 0, x.unwrap()).await.unwrap();
            let free = x.bit(XDES_FREE_BIT, page as usize % 64);
            m.commit().await.unwrap();
            free
        }
        let dir = tempfile::tempdir().unwrap();
        let db = new_db(dir.path()).await;
        let latch = db.dict.lock_data_dictionary().await;
        let trx = db.ad.new_dict_trx().await.unwrap();
        let d = ddl(&db, false);
        d.create_table(&latch, &trx, table("db/x", false)).await.unwrap();
        let i = indexes("db/x").remove(0);
        let root = d.create_index(&latch, &trx, i).await.unwrap().page;
        assert!(!is_free(&db, root).await);
        let end = db.log.get_lsn();
        drop(trx);
        drop(latch);
        db.crash().await;
        lose_last_mtr(dir.path(), end);

        let db = reopen(dir.path()).await;
        assert!(load(&db, "db/x").await.is_none());
        assert!(is_free(&db, root).await, "page {root} is leaked");
        db.shutdown().await;
    }

    /// A crash in the middle of RENAME TABLE (system tablespace): the
    /// rename is rolled back and the table loads under its old name with
    /// its rows.
    #[tokio::test]
    async fn crash_mid_rename_is_rolled_back() {
        let dir = tempfile::tempdir().unwrap();
        let db = new_db(dir.path()).await;
        let s = create(&db, "db/s", false, true).await;
        for a in 1..=5 {
            insert_row(&db, &s, a, a).await;
        }
        let before = summary(&load(&db, "db/s").await.unwrap());
        let latch = db.dict.lock_data_dictionary().await;
        let trx = db.ad.new_dict_trx().await.unwrap();
        ddl(&db, false)
            .rename_table(&latch, &trx, b"db/s", b"db/s2")
            .await
            .unwrap();
        drop(trx);
        drop(latch);
        assert!(db.dict.table_check_if_in_cache(b"db/s2").is_some());
        db.crash().await;

        let db = reopen(dir.path()).await;
        assert_eq!(db.recovered.len(), 1);
        assert!(load(&db, "db/s2").await.is_none());
        let s = load(&db, "db/s").await.unwrap();
        assert_eq!(summary(&s), before);
        assert_eq!(keys(&db, &s).await.len(), 5);
        validate(&db, &s).await;
        db.shutdown().await;
    }
}
