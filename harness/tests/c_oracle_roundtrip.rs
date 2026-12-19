//! Round trip between the original Embedded InnoDB 1.0.6 C library and our
//! storage stack, on the same files, under both buffer pool
//! implementations.
//!
//! 1. **C writes, we read.** A child process creates a COMPACT and a
//!    REDUNDANT table on the C engine (`INT` key, `VARBINARY` with a
//!    prefix index, `BLOB`s from a few bytes to several pages), runs
//!    committed inserts, updates and deletes, leaves one transaction open
//!    and aborts without shutting down.
//! 2. For each of `PoolImpl::Hash` and `PoolImpl::VmCache`, a copy of the
//!    crashed files is opened by our stack: redo recovery over
//!    `PoolPageStore` (doublewrite restore included), the dictionary loaded
//!    from `SYS_*`, `TrxSys::open`, the open C transaction rolled back by
//!    our rollback and purged by our purge. `btr_validate_index`,
//!    `fsp_validate` and the rows (BLOBs included) are checked against the
//!    model of the C workload.
//! 3. **We write, C reads.** Our row layer then runs a workload of its own
//!    on the C tables (inserts, updates to and from BLOBs, deletes, a
//!    rolled-back transaction, purge), validates, and shuts down cleanly.
//! 4. A child process starts the C engine on our files, reads every row
//!    through the clustered and the secondary index with a consistent
//!    read (so our transaction ids must be below the C engine's), checks
//!    them against our model, inserts and commits one more row, and shuts
//!    down normally.
//!
//! Needs `--features c-oracle` and the `oracle/` git submodule:
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_roundtrip -- --nocapture
//! ```
#![cfg(feature = "c-oracle")]

use std::{
    collections::BTreeMap,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use innodb::{
    btr::{
        btr0btr::btr_validate_index, btr0io::BtrIo, btr0pcur::BtrPcur,
        btr0types::BTR_SEARCH_LEAF,
    },
    buf::pool::{
        BufPool, BufPoolConfig, BufferPool, PoolDeps, PoolImpl, ShutdownFlush,
        api::VmConfig,
        dblwr::DoubleWrite,
        runtime::TokioRuntime,
        store::PoolPageStore,
        vm_ops::VmOpsKind,
        vm_space::VmSpaceConfig,
        wal::{LsnSource, NoRedo, RedoWal},
    },
    data::data0types::DTuple,
    dict::{
        dict0boot::{
            DictHeader, SYS_COLUMNS, SYS_FIELDS, SYS_INDEXES, SYS_TABLES,
            dict_boot,
        },
        dict0dict::DictSys,
        dict0load::{AssumeSpacesExist, DictLoader},
        dict0sysmem::PageSysTableReader,
    },
    fil::{fil0fil::Fil, fil0types::FilType},
    fsp::{fsp0fsp::fsp_validate, fsp0io::SysAutoExtend},
    innodb::innodb0types::{SpaceId, UNIV_PAGE_SIZE},
    lock::{lock0lock::LockSys, lock0trx::IsolationLevel},
    log::{
        log0log::{Log, Preflush},
        log0recovery::{
            LogFiles, RecoveryConfig, recv_recovery_from_checkpoint_start,
        },
    },
    mtr::{
        mtr0env::{PageEnv, PoolStack},
        mtr0mtr::{LogSink, MtrEnv},
    },
    os::os0io::default_backend,
    row::{
        row0env::RowEnv,
        row0ext::{BtrExtern, ExternRead},
        row0ins::{InsNode, row_insert_for_client},
        row0row::RowIdAlloc,
        row0types::{
            RecCopy, RowIndex, RowTable, col_dtype, data_field, null_field,
            tuple_of,
        },
        row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
        row0vers::pcur_user_rec,
    },
    trx::{trx0purge::TrxPurge, trx0sys::TrxSys, trx0trx::Trx},
};
use innodb_oracle::{
    ColAttr, ColType, Cursor, IbErr, LockMode, Oracle, SearchMode,
    TableFormat, TrxLevel,
};

const ROLE_ENV: &str = "ROUNDTRIP_ORACLE_ROLE";
const DB_ENV: &str = "ROUNDTRIP_ORACLE_DB";
const PAGE: usize = UNIV_PAGE_SIZE;
/// The oracle's log configuration (oracle/innodb-oracle/src/lib.rs).
const LOG_BUFFER_SIZE: usize = 384 * 1024;
/// `FIL_PAGE_FILE_FLUSH_LSN`.
const FLUSH_LSN: usize = 26;
/// Rows the C workload inserts.
const N: u32 = 300;
/// The row the C engine inserts after reading our files.
const C_LAST_ID: u32 = 99_999;

const TABLES: [(&str, TableFormat); 2] =
    [("t_comp", TableFormat::Compact), ("t_red", TableFormat::Redundant)];

/// The key bytes the 1.0.6 client API stores for an `INT UNSIGNED` value:
/// on a little-endian host `mach_write_int_type` flips the top bit of an
/// *unsigned* integer (and not of a signed one), and every row written
/// through `ib_tuple_write_u32` carries it. Our row layer is below the
/// client API, so this test encodes keys the way the C API does.
fn key_bytes(id: u32) -> [u8; 4] {
    (id ^ 0x8000_0000).to_be_bytes()
}

fn key_of(b: &[u8]) -> u32 {
    u32::from_be_bytes(b.try_into().unwrap()) ^ 0x8000_0000
}

/// A row: `(v, b)`.
type Row = (Vec<u8>, Option<Vec<u8>>);
type Model = BTreeMap<u32, Row>;

fn v_of(id: u32, round: u32) -> Vec<u8> {
    let len =
        (id.wrapping_mul(2654435761).wrapping_add(round * 97) % 280) as usize;
    (0..len)
        .map(|i| b'a' + ((id as usize + i + round as usize) % 26) as u8)
        .collect()
}

fn b_of(id: u32, round: u32) -> Option<Vec<u8>> {
    if (id + round) % 3 == 1 {
        return None;
    }
    let len = if (id + round) % 11 == 0 {
        20_000 + id as usize * 7
    } else {
        (id as usize * 13 + round as usize) % 200
    };
    Some(
        (0..len)
            .map(|i| ((i * 31 + id as usize + round as usize * 7) % 251) as u8)
            .collect(),
    )
}

fn row_of(id: u32, round: u32) -> Row {
    (v_of(id, round), b_of(id, round))
}

/// What the C workload leaves committed.
fn c_model() -> Model {
    let mut m = Model::new();
    for id in 0..N {
        m.insert(id, row_of(id, 0));
    }
    for id in (0..N).step_by(4) {
        m.insert(id, row_of(id, 1));
    }
    for id in (1..N).step_by(5) {
        m.remove(&id);
    }
    m
}

/// A short, stable description of a row, as both sides print it.
fn describe(id: u32, r: &Row) -> String {
    let h = |d: &[u8]| {
        d.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
        })
    };
    match &r.1 {
        None => format!("{id} {} {:x} null", r.0.len(), h(&r.0)),
        Some(b) => {
            format!("{id} {} {:x} {} {:x}", r.0.len(), h(&r.0), b.len(), h(b))
        }
    }
}

// ---------------------------------------------------------------------
// The C side (child processes).

fn create_table(o: &Oracle, name: &str, format: TableFormat) {
    let mut sch = o.table_schema(name, format, 0).unwrap();
    sch.add_col(
        "id",
        ColType::Int,
        ColAttr(ColAttr::NOT_NULL.0 | ColAttr::UNSIGNED.0),
        4,
    )
    .unwrap();
    sch.add_col("v", ColType::Varbinary, ColAttr::NONE, 300).unwrap();
    sch.add_col("b", ColType::Blob, ColAttr::NONE, 0).unwrap();
    {
        let mut idx = sch.add_index("PRIMARY").unwrap();
        idx.add_col("id", 0).unwrap();
        idx.set_clustered().unwrap();
    }
    {
        let mut idx = sch.add_index("v_idx").unwrap();
        idx.add_col("v", 20).unwrap();
    }
    o.create_table(&sch).unwrap();
}

fn fill(tpl: &mut innodb_oracle::Tuple<'_>, id: u32, r: &Row) {
    tpl.write_u32(0, id).unwrap();
    tpl.set_bytes(1, &r.0).unwrap();
    match &r.1 {
        Some(b) => tpl.set_bytes(2, b).unwrap(),
        None => tpl.set_null(2).unwrap(),
    }
}

fn c_insert(crsr: &Cursor<'_>, id: u32, r: &Row) {
    let mut tpl = crsr.clust_read_tuple();
    fill(&mut tpl, id, r);
    crsr.insert_row(&tpl).unwrap();
}

fn c_seek(crsr: &Cursor<'_>, id: u32) -> bool {
    let mut key = crsr.clust_search_tuple();
    key.write_u32(0, id).unwrap();
    matches!(crsr.moveto(&key, SearchMode::Ge), Ok(0))
}

fn c_update(crsr: &Cursor<'_>, id: u32, r: &Row) {
    assert!(c_seek(crsr, id), "row {id}");
    let mut old = crsr.clust_read_tuple();
    crsr.read_row(&mut old).unwrap();
    // A fresh tuple (see recovery_oracle.rs).
    let mut new = crsr.clust_read_tuple();
    fill(&mut new, id, r);
    crsr.update_row(&old, &new).unwrap();
}

fn open_x<'t>(trx: &'t innodb_oracle::Trx<'_>, name: &str) -> Cursor<'t> {
    let crsr = trx.open_table(name).unwrap();
    crsr.lock(LockMode::IntentionExclusive).unwrap();
    crsr.set_lock_mode(LockMode::Exclusive).unwrap();
    crsr
}

/// The child that creates the tables, runs the workload and crashes.
fn c_create_and_crash() {
    let o = Oracle::acquire();
    println!("DB={}", o.db());
    for (t, format) in TABLES {
        create_table(&o, &o.table_name(t), format);
    }
    for (t, _) in TABLES {
        let name = o.table_name(t);
        for batch in (0..N).step_by(50) {
            let trx = o.begin(TrxLevel::RepeatableRead);
            {
                let crsr = open_x(&trx, &name);
                for i in batch..batch + 50 {
                    let id = i * 7 % N;
                    c_insert(&crsr, id, &row_of(id, 0));
                }
            }
            trx.commit().unwrap();
        }
        let trx = o.begin(TrxLevel::RepeatableRead);
        {
            let crsr = open_x(&trx, &name);
            for id in (0..N).step_by(4) {
                c_update(&crsr, id, &row_of(id, 1));
            }
            for id in (1..N).step_by(5) {
                assert!(c_seek(&crsr, id));
                crsr.delete_row().unwrap();
            }
        }
        trx.commit().unwrap();
    }
    // One open transaction per table: inserts, updates (BLOBs replaced)
    // and deletes that the restart must roll back.
    let mut open = Vec::new();
    for (t, _) in TABLES {
        let trx = o.begin(TrxLevel::RepeatableRead);
        {
            let crsr = open_x(&trx, &o.table_name(t));
            for id in N..N + 40 {
                c_insert(&crsr, id, &row_of(id, 9));
            }
            for id in (2..N).step_by(6).filter(|id| id % 5 != 1) {
                c_update(&crsr, id, &row_of(id, 9));
            }
            for id in (3..N).step_by(10) {
                assert!(c_seek(&crsr, id));
                crsr.delete_row().unwrap();
            }
        }
        open.push(trx);
    }
    // Make the open transactions' redo reach the log files.
    o.begin(TrxLevel::RepeatableRead).commit().unwrap();
    println!("READY");
    std::io::stdout().flush().unwrap();
    std::mem::forget(open);
    std::mem::forget(o);
    std::process::abort();
}

/// Reads the rows of `crsr`'s index (`sec`: a secondary index, the key
/// is read from the clustered record through cluster access).
fn c_dump(crsr: &Cursor<'_>, out: &mut Vec<String>) {
    let mut tpl = crsr.clust_read_tuple();
    match crsr.first() {
        Ok(()) => loop {
            match crsr.read_row(&mut tpl) {
                Ok(()) => {}
                Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => break,
                Err(e) => panic!("read_row: {e}"),
            }
            let id = tpl.read_u32(0).unwrap();
            let v = tpl.get_bytes(1).unwrap_or_default();
            let b = tpl.get_bytes(2);
            out.push(describe(id, &(v, b)));
            match crsr.next() {
                Ok(()) => {}
                Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => break,
                Err(e) => panic!("next: {e}"),
            }
            tpl.clear();
        },
        Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => {}
        Err(e) => panic!("first: {e}"),
    }
}

/// The child that opens our files: dumps the tables through both
/// indexes with a consistent read, then writes one row per table.
fn c_verify() {
    let db = std::env::var(DB_ENV).unwrap();
    let o = Oracle::acquire();
    for (t, _) in TABLES {
        let name = format!("{db}/{t}");
        let trx = o.begin(TrxLevel::RepeatableRead);
        {
            let crsr = trx.open_table(&name).unwrap();
            let mut rows = Vec::new();
            c_dump(&crsr, &mut rows);
            for r in &rows {
                println!("ROW {t} {r}");
            }
            let sec = crsr.open_index("v_idx").unwrap();
            sec.set_cluster_access();
            let mut by_v = Vec::new();
            c_dump(&sec, &mut by_v);
            by_v.sort_by_key(|r| {
                r.split(' ').next().unwrap().parse::<u32>().unwrap()
            });
            assert_eq!(by_v, rows, "{t}: the secondary index disagrees");
            println!("SEC {t} {}", by_v.len());
        }
        trx.commit().unwrap();
        let trx = o.begin(TrxLevel::RepeatableRead);
        {
            let crsr = open_x(&trx, &name);
            c_insert(&crsr, C_LAST_ID, &row_of(C_LAST_ID, 5));
        }
        trx.commit().unwrap();
        let trx = o.begin(TrxLevel::RepeatableRead);
        {
            let crsr = trx.open_table(&name).unwrap();
            assert!(c_seek(&crsr, C_LAST_ID));
        }
        trx.commit().unwrap();
    }
    println!("VERIFIED");
}

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child() {
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("create") => c_create_and_crash(),
        Ok("verify") => c_verify(),
        _ => {}
    }
}

fn run_child(role: &str, dir: &Path, db: Option<&str>) -> String {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, role)
        .env(innodb_oracle::DATA_DIR_ENV, dir);
    if let Some(db) = db {
        cmd.env(DB_ENV, db);
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let marker = if role == "create" { "READY" } else { "VERIFIED" };
    assert!(
        stdout.contains(marker) && (role == "create" || out.status.success()),
        "{role} child failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let path = e.path();
        if path.is_dir() {
            copy_dir(&path, &to.join(e.file_name()));
        } else {
            std::fs::copy(&path, to.join(e.file_name())).unwrap();
        }
    }
}

// ---------------------------------------------------------------------
// Our side.

fn pool_config(imp: PoolImpl, frames: usize) -> BufPoolConfig {
    let mut cfg = BufPoolConfig::with_frames(frames);
    cfg.pool_impl = imp;
    if imp == PoolImpl::VmCache {
        cfg.vm = VmConfig {
            space: VmSpaceConfig {
                arena_bytes: 64 << 20,
                reserve_bytes: 512 << 20,
            },
            ops: VmOpsKind::HeapMock,
        };
    }
    cfg
}

/// Our stack on a 1.0.6 data directory.
struct Db {
    fil: Arc<Fil>,
    log: Arc<Log>,
    stack: Arc<PoolStack>,
    sys: TrxSys,
    env: RowEnv,
    tables: Vec<Arc<RowTable>>,
    spaces: Vec<SpaceId>,
}

/// Registers `ibdata1` and the `.ibd` files of database `db` in a new
/// `Fil`; returns it, the space ids and the size of the system space.
fn open_files(dir: &Path, db: &str) -> (Arc<Fil>, Vec<SpaceId>, u32) {
    let fil = Arc::new(Fil::with_backend(
        100,
        Arc::new(innodb::srv::srv0srv::Config::default()),
        default_backend(),
    ));
    let pages =
        |p: &Path| (std::fs::metadata(p).unwrap().len() / PAGE as u64) as u32;
    let sys = dir.join("ibdata1");
    let sys_pages = pages(&sys);
    assert!(fil.space_create("ibdata1", 0, 0, FilType::FilTablespace));
    assert!(fil.node_create(
        sys.to_str().unwrap(),
        sys_pages as usize,
        0,
        false
    ));
    let mut spaces = vec![0];
    for e in std::fs::read_dir(dir.join(db)).unwrap() {
        let path = e.unwrap().path();
        if path.extension().is_none_or(|e| e != "ibd") {
            continue;
        }
        let head = std::fs::read(&path).unwrap();
        let id = u32::from_be_bytes(head[38..42].try_into().unwrap());
        let name =
            format!("{db}/{}", path.file_stem().unwrap().to_str().unwrap());
        assert!(fil.space_create(&name, id, 0, FilType::FilTablespace));
        assert!(fil.node_create(
            path.to_str().unwrap(),
            pages(&path) as usize,
            id,
            false
        ));
        spaces.push(id);
    }
    (fil, spaces, sys_pages)
}

impl Db {
    /// Crash recovery if needed, the dictionary, the pool, the
    /// transaction system; the recovered transactions are rolled back.
    /// Returns the database and the number of recovered transactions.
    async fn open(dir: &Path, db: &str, imp: PoolImpl) -> (Db, usize, bool) {
        let (fil, spaces, sys_pages) = open_files(dir, db);
        let p0 = fil.read(0, 0, 0, PAGE).await.unwrap();
        let flushed = u64::from_be_bytes(
            p0[FLUSH_LSN..FLUSH_LSN + 8].try_into().unwrap(),
        );
        let (log, report) = {
            let deps = PoolDeps {
                fil: fil.clone(),
                wal: Arc::new(NoRedo::new(Arc::new(LsnSource::default()))),
                doublewrite: None,
                runtime: TokioRuntime::current(),
                background_flusher: false,
            };
            let rpool = BufPool::new(pool_config(imp, 512), deps).unwrap();
            assert_eq!(rpool.is_vm(), imp == PoolImpl::VmCache);
            let store = PoolPageStore::new(&rpool, fil.clone());
            let files =
                LogFiles::open(&*default_backend(), dir, 2).await.unwrap();
            let mut cfg = RecoveryConfig::new(LOG_BUFFER_SIZE, flushed);
            cfg.min_flushed_lsn = flushed;
            let recovery =
                recv_recovery_from_checkpoint_start(files, &store, &cfg)
                    .await
                    .unwrap();
            let r = recovery.finish(&store).await.unwrap();
            rpool.debug_check_quiescent();
            r
        };
        assert!(!report.found_corrupt_log);
        let log = Arc::new(log);

        // The dictionary, from the recovered system tablespace.
        let img = std::fs::read(dir.join("ibdata1")).unwrap();
        let hdr = DictHeader::new_checked(&img[7 * PAGE..8 * PAGE])
            .unwrap()
            .snapshot();
        let mut reader = PageSysTableReader::new();
        reader.add_space(0, img);
        let dict = DictSys::new();
        dict_boot(&dict, &hdr).await.unwrap();
        let mut tables = Vec::new();
        {
            let g = dict.mutex_enter().await;
            let l = DictLoader::new(&dict, &reader, &AssumeSpacesExist);
            for t in [SYS_TABLES, SYS_COLUMNS, SYS_INDEXES, SYS_FIELDS] {
                l.load_sys_table(&g, t).await.unwrap();
            }
            for (t, format) in TABLES {
                let dt = l
                    .load_table(&g, format!("{db}/{t}").as_bytes())
                    .await
                    .unwrap()
                    .unwrap_or_else(|| panic!("{t} not in the dictionary"));
                assert_eq!(dt.is_comp(), format == TableFormat::Compact);
                assert!(spaces.contains(&dt.space));
                tables.push(Arc::new(RowTable::new(dt)));
            }
        }

        let lock_sys = LockSys::new();
        let doublewrite =
            DoubleWrite::from_trx_sys(&fil).await.unwrap().map(|d| d.blocks());
        assert!(
            doublewrite.is_some(),
            "the C engine creates the doublewrite buffer"
        );
        let deps = PoolDeps {
            fil: fil.clone(),
            wal: Arc::new(RedoWal(log.clone())),
            doublewrite,
            runtime: TokioRuntime::current(),
            background_flusher: false,
        };
        // Small enough that eviction and preflush run.
        let pool = BufPool::new(pool_config(imp, 64), deps).unwrap();
        let menv = MtrEnv::new(
            fil.clone(),
            Some(SysAutoExtend::default_for(sys_pages)),
            Some(lock_sys.clone()),
        );
        let stack =
            Arc::new(PoolStack::new(pool, LogSink::Redo(log.clone()), menv));
        let io = PageEnv::Pool(stack.clone());
        let (sys, recovered) =
            TrxSys::open(io.clone(), lock_sys).await.unwrap();
        let env =
            RowEnv::new(io, sys.clone(), Arc::new(RowIdAlloc::new(512, None)));
        for t in &tables {
            env.add_table(t.clone());
        }
        let n_recovered = recovered.len();
        sys.rollback_or_clean_recovered(&recovered, &mut env.undoer())
            .await
            .unwrap();
        drop(recovered);
        (
            Db { fil, log, stack, sys, env, tables, spaces },
            n_recovered,
            report.needed_recovery,
        )
    }

    fn io(&self) -> &PageEnv {
        &self.env.io
    }

    async fn purge(&self) {
        TrxPurge::new(&self.sys)
            .run_until_idle(&mut self.env.purger())
            .await
            .unwrap();
    }

    /// `btr_validate_index` on every index, `fsp_validate` on every space.
    async fn validate(&self) {
        let mut io = self.io().mtr().await.unwrap();
        for t in &self.tables {
            for i in &t.indexes {
                btr_validate_index(&mut io, &i.def).await.unwrap();
                io.commit().await.unwrap();
            }
        }
        for &s in &self.spaces {
            fsp_validate(&mut io, s).await.unwrap();
            io.commit().await.unwrap();
        }
    }

    /// The committed rows of `t` (clustered index, BLOBs read in full),
    /// and the number of records in each secondary index.
    async fn rows(&self, t: &RowTable) -> (Model, Vec<usize>) {
        let mut io = self.io().mtr().await.unwrap();
        let mut m = Model::new();
        for r in scan(&mut io, t.clust()).await {
            let id = key_of(r.field(0).unwrap());
            let v = r.field(3).unwrap_or_default().to_vec();
            let b = match r.field(4) {
                None => None,
                Some(f) if r.is_ext(4) => Some(
                    BtrExtern { io: &mut io, index: &t.clust().def }
                        .ext_full(f)
                        .await
                        .unwrap(),
                ),
                Some(f) => Some(f.to_vec()),
            };
            io.commit().await.unwrap();
            assert!(m.insert(id, (v, b)).is_none());
        }
        let mut sec = Vec::new();
        for i in t.secondaries() {
            sec.push(scan(&mut io, i).await.len());
        }
        (m, sec)
    }

    async fn check(&self, models: &[Model]) {
        self.validate().await;
        for (t, want) in self.tables.iter().zip(models) {
            let (got, sec) = self.rows(t).await;
            assert_eq!(got.len(), want.len(), "{}", t.dict.name);
            for (id, r) in want {
                assert_eq!(
                    got.get(id).map(|g| describe(*id, g)),
                    Some(describe(*id, r))
                );
            }
            assert_eq!(sec, [want.len()], "{}: secondary index", t.dict.name);
        }
    }

    /// A clean shutdown (`logs_empty_and_mark_files_at_shutdown`).
    async fn shutdown(self) {
        let Db { fil, log, stack, sys, env, .. } = self;
        drop(env);
        drop(sys);
        log.flush_up_to(log.get_lsn()).await.unwrap();
        stack.pool.shutdown(ShutdownFlush::Normal).await.unwrap();
        Preflush::sync_data_files(&stack.pool).await.unwrap();
        log.make_checkpoint_at(&stack.pool, None, true).await.unwrap();
        let lsn = log.get_lsn();
        assert_eq!(log.last_checkpoint_lsn(), lsn);
        let mut p = fil.read(0, 0, 0, PAGE).await.unwrap();
        p[FLUSH_LSN..FLUSH_LSN + 8].copy_from_slice(&lsn.to_be_bytes());
        fil.write(0, 0, 0, &p).await.unwrap();
        fil.flush_file_spaces(FilType::FilTablespace).await.unwrap();
    }
}

/// The non-deleted user records of `index`, in order.
async fn scan<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
) -> Vec<RecCopy> {
    let mut pcur = BtrPcur::new(&index.def);
    pcur.open_at_index_side(io, true, &index.def, BTR_SEARCH_LEAF)
        .await
        .unwrap();
    let mut out = Vec::new();
    while pcur.move_to_next(io).await.unwrap() {
        if let Some(r) = pcur_user_rec(io, index, &pcur).await.unwrap()
            && !r.is_deleted()
        {
            out.push(r);
        }
    }
    io.commit().await.unwrap();
    out
}

fn row_tuple(t: &RowTable, id: u32, r: &Row) -> DTuple {
    let mut row = t.row_template();
    let ty = |i: usize| col_dtype(&t.dict.cols[i]);
    row.fields[0] = data_field(ty(0), &key_bytes(id));
    row.fields[1] = data_field(ty(1), &r.0);
    row.fields[2] =
        r.1.as_ref()
            .map_or_else(|| null_field(ty(2)), |b| data_field(ty(2), b));
    row
}

async fn insert(db: &Db, trx: &Arc<Trx>, t: &Arc<RowTable>, id: u32, r: &Row) {
    let mut node = InsNode::new(t.clone());
    node.row = row_tuple(t, id, r);
    row_insert_for_client(&db.env, trx, &mut node).await.unwrap();
    trx.mark_sql_stat_end();
}

async fn node_on(db: &Db, t: &Arc<RowTable>, id: u32) -> UpdNode {
    let mut node = UpdNode::new(t.clone());
    node.has_clust_rec_x_lock = false;
    let key =
        tuple_of(vec![data_field(col_dtype(&t.dict.cols[0]), &key_bytes(id))]);
    let mut io = db.io().mtr().await.unwrap();
    assert!(node.position_on_ref(&mut io, &key).await.unwrap(), "row {id}");
    node
}

async fn update(
    db: &Db,
    trx: &Arc<Trx>,
    t: &Arc<RowTable>,
    id: u32,
    old: &Row,
    new: &Row,
) {
    let mut node = node_on(db, t, id).await;
    node.update =
        row_upd_calc_diff(t, &row_tuple(t, id, old), &row_tuple(t, id, new));
    row_update_for_client(&db.env, trx, &mut node).await.unwrap();
    trx.mark_sql_stat_end();
}

async fn delete(db: &Db, trx: &Arc<Trx>, t: &Arc<RowTable>, id: u32) {
    let mut node = node_on(db, t, id).await;
    node.is_delete = true;
    row_update_for_client(&db.env, trx, &mut node).await.unwrap();
    trx.mark_sql_stat_end();
}

/// Our workload on the C tables; returns the new models.
async fn our_workload(db: &Db, mut models: Vec<Model>) -> Vec<Model> {
    for (t, m) in db.tables.iter().zip(&mut models) {
        // Committed: inserts, updates (BLOBs of C rows replaced, added,
        // removed), deletes of C rows.
        let trx =
            db.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for id in N + 100..N + 160 {
            let r = row_of(id, 2);
            insert(db, &trx, t, id, &r).await;
            m.insert(id, r);
        }
        let ids: Vec<u32> =
            m.keys().copied().filter(|id| *id < N && id % 4 == 0).collect();
        for id in ids {
            let new = row_of(id, 3);
            update(db, &trx, t, id, &m[&id].clone(), &new).await;
            m.insert(id, new);
        }
        let ids: Vec<u32> =
            m.keys().copied().filter(|id| *id < N && id % 7 == 3).collect();
        for id in ids {
            delete(db, &trx, t, id).await;
            m.remove(&id);
        }
        trx.commit().await.unwrap();

        // Rolled back.
        let trx =
            db.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for id in N + 200..N + 220 {
            insert(db, &trx, t, id, &row_of(id, 4)).await;
        }
        let ids: Vec<u32> =
            m.keys().copied().filter(|id| id % 9 == 5).collect();
        for &id in &ids {
            update(db, &trx, t, id, &m[&id].clone(), &row_of(id, 4)).await;
        }
        for id in ids.into_iter().filter(|id| id % 2 == 0) {
            delete(db, &trx, t, id).await;
        }
        trx.rollback(&mut db.env.undoer()).await.unwrap();
    }
    models
}

fn c_rows(dump: &str, t: &str) -> Vec<String> {
    let p = format!("ROW {t} ");
    dump.lines()
        .filter_map(|l| l.find(&p).map(|i| l[i + p.len()..].to_owned()))
        .collect()
}

async fn our_side(
    dir: PathBuf,
    db: String,
    imp: PoolImpl,
) -> (Vec<Model>, String) {
    let (d, n_recovered, needed) = Db::open(&dir, &db, imp).await;
    assert!(needed, "the C crash needs recovery");
    assert!(n_recovered >= 2, "the open C transactions were recovered");
    d.purge().await;
    let models = vec![c_model(), c_model()];
    d.check(&models).await;
    let models = our_workload(&d, models).await;
    d.purge().await;
    d.check(&models).await;
    let rows: usize = models.iter().map(Model::len).sum();
    d.shutdown().await;

    // Our clean shutdown needs no recovery on our side either.
    let (d, n, needed) = Db::open(&dir, &db, imp).await;
    assert!(!needed && n == 0);
    d.check(&models).await;
    d.shutdown().await;
    let line = format!(
        "{imp:?}: {n_recovered} C transactions rolled back, {rows} rows after our workload"
    );
    (models, line)
}

#[test]
fn c_and_our_stack_read_each_others_files() {
    if std::env::var_os(ROLE_ENV).is_some() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let crashed = root.path().join("crashed");
    let out = run_child("create", &crashed, None);
    let db = out
        .lines()
        .find_map(|l| l.split_once("DB=").map(|(_, db)| db.trim().to_owned()))
        .expect("database name");

    for imp in [PoolImpl::Hash, PoolImpl::VmCache] {
        let dir = root.path().join(format!("{imp:?}"));
        copy_dir(&crashed, &dir);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (models, line) =
            rt.block_on(our_side(dir.clone(), db.clone(), imp));
        drop(rt);
        println!("{line}");

        let dump = run_child("verify", &dir, Some(&db));
        for ((t, _), m) in TABLES.iter().zip(&models) {
            let want: Vec<String> =
                m.iter().map(|(id, r)| describe(*id, r)).collect();
            assert_eq!(
                c_rows(&dump, t),
                want,
                "{imp:?} {t}: C reads our rows"
            );
            assert!(dump.contains(&format!("SEC {t} {}", m.len())));
        }
        println!(
            "{imp:?}: C 1.0.6 read {} rows of ours through both indexes and wrote one row per table",
            models.iter().map(Model::len).sum::<usize>()
        );
    }
}
