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
            DiskDb { fil, log, stack, lock_sys, sys, recovered, row, dict, ad }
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
        assert!(dir.path().join("db/t1.ibd").exists());
        // A second create of the same name fails.
        assert!(db.ad.create_tablespace(&n1, 0).await.is_err());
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
        assert!(db.ad.rename_tablespace(s1, &n1, &n3).await);
        assert!(!dir.path().join("db/t1.ibd").exists());
        assert!(dir.path().join("db/t3.ibd").exists());
        assert!(!db.ad.rename_tablespace(s1, &n1, &n3).await);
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
        assert!(!db.ad.space_for_table_exists(s1, &n3, false).await);
        db.shutdown().await;

        // A space not loaded at startup is opened on demand, if the id in
        // its file matches.
        let db = DiskDb::open(dir.path()).await;
        assert!(db.fil.space_free(s4));
        assert!(!db.ad.space_for_table_exists(s4 + 1, &n2, false).await);
        assert!(!db.ad.space_for_table_exists(s4, &n2, true).await);
        assert!(db.ad.space_for_table_exists(s4, &n2, false).await);
        assert!(db.ad.space_for_table_exists(0, &n2, false).await);
        let io = db.io();
        let mut m = io.mtr().await.unwrap();
        fsp_validate(&mut m, s4).await.unwrap();
        m.commit().await.unwrap();
        drop(m);
        db.shutdown().await;
    }
}
