//! Dictionary DDL round trip between this engine and the 1.0.6 C library,
//! on one set of database files:
//!
//! 1. the C engine (a child process) creates the database and a table
//!    with rows;
//! 2. this engine opens the files, loads the C table, and runs DDL through
//!    the dictionary adapters ([`DictAdapters`] as the system table
//!    writer, transaction and tablespace operations of [`DictDdl`]):
//!    CREATE TABLE and CREATE INDEX (in a `.ibd` file and in the system
//!    tablespace, COMPACT and REDUNDANT), RENAME, TRUNCATE and, through the
//!    API, DROP. It
//!    inserts rows through the row layer and shuts down cleanly;
//! 3. the C engine (a second child) opens the files. It must see our
//!    tables (`ib_table_schema_visit`) and their rows, insert into them,
//!    and run DDL of its own on them (CREATE INDEX, RENAME, DROP, CREATE);
//! 4. this engine opens the files again and loads the C engine's DDL: the
//!    tables, indexes and rows as the C engine left them.
//!
//! A second test crashes this engine in the middle of CREATE TABLE. The C
//! engine recovers the files and rolls the DDL back.
//!
//! Key format: typed ([`TYPED`]) only, because the C engine opens the
//! tables we create.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_dict_ddl
//! ```
#![cfg(feature = "c-oracle")]

use std::{collections::BTreeSet, path::Path, process::Command, sync::Arc};

use harness::formats::{TYPED, rerun_in};
use innodb::{
    api::{Config, Engine, ShutdownMode, TrxLevel as Level},
    dict::{
        dict0adapt::sys_index_scan,
        dict0crea::{DictDdl, DictTrx},
        dict0load::SysKey,
        dict0mem::{
            DICT_CLUSTERED, DICT_TF_COMPACT, DICT_UNIQUE, DictIndex, DictTable,
        },
    },
    row::{
        row0ins::{InsNode, row_insert_for_client},
        row0types::{RowTable, col_dtype, data_field, null_field},
    },
    srv::srv0engine::Srv,
};
use innodb_oracle::{
    ColAttr, ColType, IbErr, LockMode, Oracle, Shutdown, TableFormat,
    TrxLevel, build_database_files, with_database_files,
};

const ROLE_ENV: &str = "DICT_DDL_ORACLE_ROLE";
const DIR_ENV: &str = "DICT_DDL_ORACLE_DIR";
const DATA_FILE_PATH: &str = "ibdata1:16M:autoextend";

/// A row: `(id, v, n)`.
type Row = (u32, Vec<u8>, Option<u32>);

fn row(id: u32) -> Row {
    let v = format!("v{id}-").repeat((id % 7) as usize + 1).into_bytes();
    (id, v, if id % 3 == 0 { None } else { Some(id * 10) })
}

/// The stored form of an integer column: big-endian with the sign bit
/// flipped (`row_mysql_store_col_in_innobase_format`; the C API stores
/// unsigned integers this way too).
fn int_stored(v: u32) -> [u8; 4] {
    (v ^ 0x8000_0000).to_be_bytes()
}

fn int_of(b: Vec<u8>) -> u32 {
    u32::from_be_bytes(b.try_into().unwrap()) ^ 0x8000_0000
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn fmt_row(table: &str, r: &Row) -> String {
    format!(
        "ROW {table} {} {} {}",
        r.0,
        hex(&r.1),
        r.2.map_or("NULL".into(), |n| n.to_string())
    )
}

// ---------------------------------------------------------------------
// The C side (child processes).

/// `id INT UNSIGNED NOT NULL, v VARBINARY(300), n INT UNSIGNED`,
/// `PRIMARY(id)`, `v_idx(v(20))`.
fn c_create_table(o: &Oracle, name: &str, format: TableFormat) {
    let mut sch = o.table_schema(name, format, 0).unwrap();
    sch.add_col(
        "id",
        ColType::Int,
        ColAttr(ColAttr::NOT_NULL.0 | ColAttr::UNSIGNED.0),
        4,
    )
    .unwrap();
    sch.add_col("v", ColType::Varbinary, ColAttr::NONE, 300).unwrap();
    sch.add_col("n", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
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

fn c_insert(o: &Oracle, table: &str, rows: impl Iterator<Item = Row>) {
    let trx = o.begin(TrxLevel::RepeatableRead);
    {
        let crsr = trx.open_table(table).unwrap();
        crsr.lock(LockMode::IntentionExclusive).unwrap();
        for (id, v, n) in rows {
            let mut tpl = crsr.clust_read_tuple();
            tpl.write_u32(0, id).unwrap();
            tpl.set_bytes(1, &v).unwrap();
            match n {
                Some(n) => tpl.write_u32(2, n).unwrap(),
                None => tpl.set_null(2).unwrap(),
            }
            crsr.insert_row(&tpl).unwrap();
        }
    }
    trx.commit().unwrap();
}

/// Every row of `table`, through its clustered index.
fn c_rows(o: &Oracle, table: &str) -> Vec<Row> {
    let mut out = Vec::new();
    let trx = o.begin(TrxLevel::RepeatableRead);
    {
        let crsr = trx.open_table(table).unwrap();
        let mut tpl = crsr.clust_read_tuple();
        match crsr.first() {
            Ok(()) => loop {
                crsr.read_row(&mut tpl).unwrap();
                let id = tpl.read_u32(0).unwrap();
                let v = tpl.get_bytes(1).unwrap_or_default();
                let n = tpl.get_bytes(2).map(|_| tpl.read_u32(2).unwrap());
                out.push((id, v, n));
                match crsr.next() {
                    Ok(()) => {}
                    Err(IbErr::EndOfIndex | IbErr::RecordNotFound) => break,
                    Err(e) => panic!("next: {e}"),
                }
                tpl.clear();
            },
            Err(IbErr::EndOfIndex | IbErr::RecordNotFound) => {}
            Err(e) => panic!("first: {e}"),
        }
    }
    trx.commit().unwrap();
    out
}

/// Step 1: the C engine creates the database and `oracle/c1`.
fn c_build(dir: &Path) {
    build_database_files(dir, DATA_FILE_PATH, |o| {
        let t = o.table_name("c1");
        c_create_table(o, &t, TableFormat::Compact);
        c_insert(o, &t, (1..=40).map(row));
    });
    println!("BUILT");
}

/// Step 3: the C engine opens the database after our DDL.
fn c_check(dir: &Path) {
    with_database_files(dir, DATA_FILE_PATH, Shutdown::Normal, |o| {
        {
            let trx = o.begin(TrxLevel::RepeatableRead);
            trx.schema_lock_exclusive().unwrap();
            for t in trx.tables().unwrap() {
                println!("TABLE {t}");
            }
            for t in ["rs/t1", "rs/t2r", "rs/t3", "oracle/c1"] {
                let v = trx.table_schema_visit(t).unwrap();
                println!(
                    "VISIT {t} format={} n_cols={} n_indexes={}",
                    v.format, v.n_cols, v.n_indexes
                );
                for c in &v.cols {
                    println!(
                        "VCOL {t} {} {} {} {}",
                        c.name, c.mtype, c.len, c.attr.0
                    );
                }
                for i in &v.indexes {
                    println!(
                        "VINDEX {t} {} clust={} unique={} {:?}",
                        i.name, i.clustered, i.unique, i.cols
                    );
                }
            }
            trx.commit().unwrap();
        }
        for t in ["rs/t1", "rs/t2r", "rs/t3", "oracle/c1"] {
            println!("ID {t} {}", o.table_id(t).unwrap());
            for r in c_rows(o, t) {
                println!("{}", fmt_row(t, &r));
            }
        }
        // Usable: rows into our tables, and DDL on them.
        c_insert(o, "rs/t1", (1000..1010).map(row));
        c_insert(o, "rs/t3", (2000..2005).map(row));
        {
            let trx = o.begin(TrxLevel::RepeatableRead);
            trx.schema_lock_exclusive().unwrap();
            let mut idx = trx.index_schema("n_idx", "rs/t1").unwrap();
            idx.add_col("n", 0).unwrap();
            idx.create().unwrap();
            drop(idx);
            trx.commit().unwrap();
        }
        o.rename_table("rs/t2r", "rs/t2c").unwrap();
        o.drop_table("rs/t3").unwrap();
        c_create_table(o, "rs/c2", TableFormat::Redundant);
        c_insert(o, "rs/c2", (1..=5).map(row));
        for t in ["rs/t1", "rs/t2c", "rs/c2"] {
            for r in c_rows(o, t) {
                println!("{}", fmt_row(t, &r));
            }
        }
    });
    println!("CHECKED");
}

/// After our engine crashed in the middle of CREATE TABLE: the C engine
/// recovers, rolls the DDL back and keeps the committed table.
fn c_recover(dir: &Path) {
    with_database_files(dir, DATA_FILE_PATH, Shutdown::Normal, |o| {
        // Recovered transactions are rolled back in the background.
        let mut tables = Vec::new();
        for _ in 0..100 {
            let trx = o.begin(TrxLevel::RepeatableRead);
            trx.schema_lock_exclusive().unwrap();
            tables = trx.tables().unwrap();
            trx.commit().unwrap();
            if !tables.iter().any(|t| t == "rs/x") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        for t in &tables {
            println!("TABLE {t}");
        }
        for r in c_rows(o, "rs/k") {
            println!("{}", fmt_row("rs/k", &r));
        }
        // 1.0.6 leaves the `.ibd` file of a rolled-back CREATE behind
        // (the name cannot be reused until the file is removed); create
        // another table.
        c_create_table(o, "rs/x2", TableFormat::Compact);
        c_insert(o, "rs/x2", (1..=3).map(row));
        println!("ID rs/x2 {}", o.table_id("rs/x2").unwrap());
    });
    println!("RECOVERED");
}

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child() {
    let Ok(dir) = std::env::var(DIR_ENV) else { return };
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("build") => c_build(Path::new(&dir)),
        Ok("check") => c_check(Path::new(&dir)),
        Ok("recover") => c_recover(Path::new(&dir)),
        _ => {}
    }
}

fn run_child(role: &str, dir: &Path, done: &str) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, role)
        .env(DIR_ENV, dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success() && stdout.contains(done),
        "child {role} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

// ---------------------------------------------------------------------
// This engine.

async fn start(dir: &Path) -> Engine {
    let mut cfg = Config::new();
    let home = format!("{}/", dir.display());
    cfg.set_text("data_home_dir", &home).unwrap();
    cfg.set_text("log_group_home_dir", &home).unwrap();
    cfg.set_text("data_file_path", DATA_FILE_PATH).unwrap();
    cfg.set_int("log_files_in_group", 2).unwrap();
    cfg.set_int("log_file_size", 4 << 20).unwrap();
    cfg.set_int("log_buffer_size", 384 << 10).unwrap();
    cfg.set_bool_on("file_per_table").unwrap();
    Engine::startup(cfg, Some("Barracuda")).await.unwrap()
}

type Ddl<'a> = DictDdl<
    'a,
    innodb::dict::dict0adapt::DictAdapters,
    innodb::dict::dict0crea::BtrBtreeOps,
    innodb::dict::dict0boot::FspDictHeader,
    innodb::dict::dict0adapt::DictAdapters,
>;

fn ddl(srv: &Srv, file_per_table: bool) -> Ddl<'_> {
    let ad = &*srv.adapters;
    DictDdl {
        sys: &srv.dict,
        store: ad,
        btr: ad.btr(),
        hdr: ad.hdr(),
        fil: ad,
        file_per_table,
    }
}

async fn load(srv: &Srv, name: &str) -> Option<Arc<DictTable>> {
    let latch = srv.dict.lock_data_dictionary().await;
    let g = latch.mutex_guard().unwrap();
    srv.loader().table_get_low(g, name.as_bytes()).await.unwrap()
}

/// A table with the columns of `like` (a table the C engine created).
fn table_like(like: &DictTable, name: &str, comp: bool) -> DictTable {
    let n = like.n_def() - 3;
    let mut t =
        DictTable::new(name, 0, n, if comp { DICT_TF_COMPACT } else { 0 });
    for i in 0..n {
        let c = &like.cols[i];
        t.add_col(
            like.col_name(i).to_string_lossy(),
            c.mtype,
            c.prtype,
            c.len,
        );
    }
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
    p.add_field("id", 0);
    let mut k = DictIndex::new_proto(name, "v_idx", 0, 0, 1);
    k.add_field("v", 20);
    vec![p, k]
}

/// CREATE TABLE `name` like `like` with [`indexes`], committed.
async fn create(
    srv: &Srv,
    like: &DictTable,
    name: &str,
    fpt: bool,
    comp: bool,
) {
    let latch = srv.dict.lock_data_dictionary().await;
    let trx = srv.adapters.new_dict_trx().await.unwrap();
    let d = ddl(srv, fpt);
    let t = table_like(like, name, comp);
    let t = d.create_table(&latch, &trx, t).await.unwrap();
    for i in indexes(name) {
        d.create_index(&latch, &trx, i).await.unwrap();
    }
    trx.commit().await.unwrap();
    srv.loader().restore_file_names(&[t.id]).await;
}

async fn insert(
    srv: &Srv,
    t: &Arc<DictTable>,
    rows: impl Iterator<Item = Row>,
) {
    let rt = Arc::new(RowTable::new(t.clone()));
    srv.register_row_table(rt.clone());
    let trx = srv.trx_sys.trx_allocate();
    let env = srv.row_env();
    for (id, v, n) in rows {
        let mut node = InsNode::new(rt.clone());
        let ty = |i: usize| col_dtype(&t.cols[i]);
        node.row.fields[0] = data_field(ty(0), &int_stored(id));
        node.row.fields[1] = data_field(ty(1), &v);
        node.row.fields[2] = match n {
            Some(n) => data_field(ty(2), &int_stored(n)),
            None => null_field(ty(2)),
        };
        row_insert_for_client(&env, &trx, &mut node).await.unwrap();
    }
    trx.commit().await.unwrap();
    srv.commit_log_write().await.unwrap();
}

/// DROP TABLE through the API, whose commit deletes the file.
async fn drop_table(e: &Engine, name: &str) {
    let trx = e.trx_begin(Level::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop(name).await.unwrap();
    trx.commit().await.unwrap();
}

/// The committed rows of `t`, read through its clustered index.
async fn rows(srv: &Srv, t: &DictTable) -> Vec<Row> {
    let clust = t.first_index().unwrap();
    let rt = RowTable::new(Arc::new(t.clone()));
    let col_pos = |col: usize| {
        (0..rt.clust().n_fields())
            .find(|&i| rt.clust().col_no(i) == col)
            .unwrap()
    };
    let (pi, pv, pn) = (col_pos(0), col_pos(1), col_pos(2));
    let damaged = Default::default();
    sys_index_scan(&srv.io, t, clust, &SysKey::Prefix(Vec::new()), &damaged)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| !r.deleted)
        .map(|r| {
            let f = |i: usize| r.fields[i].clone();
            (
                int_of(f(pi).unwrap()),
                f(pv).unwrap_or_default(),
                f(pn).map(int_of),
            )
        })
        .collect()
}

fn parse_rows(out: &str, table: &str) -> BTreeSet<String> {
    let prefix = format!("ROW {table} ");
    out.lines().filter(|l| l.starts_with(&prefix)).map(str::to_owned).collect()
}

fn fmt_rows(table: &str, rows: &[Row]) -> BTreeSet<String> {
    rows.iter().map(|r| fmt_row(table, r)).collect()
}

/// Our DDL is visible and usable in the C engine, and the C engine's DDL
/// on our tables loads back.
#[test]
fn ddl_round_trip_with_c_engine() {
    if rerun_in(&[TYPED], "ddl_round_trip_with_c_engine") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    run_child("build", dir.path(), "BUILT");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // Step 2: our DDL on the C database.
    let (ids, expected) = rt.block_on(async {
        let e = start(dir.path()).await;
        let srv = e.srv().unwrap().clone();
        e.database_create("rs").await.unwrap();
        let c1 = load(&srv, "oracle/c1").await.expect("C table loads");
        assert_eq!(
            rows(&srv, &c1).await,
            (1..=40).map(row).collect::<Vec<_>>()
        );

        create(&srv, &c1, "rs/t1", true, true).await;
        create(&srv, &c1, "rs/t2", false, false).await;
        create(&srv, &c1, "rs/t3", true, false).await;
        create(&srv, &c1, "rs/gone", true, true).await;
        assert!(dir.path().join("rs/t1.ibd").exists());
        let t1 = load(&srv, "rs/t1").await.unwrap();
        let t2 = load(&srv, "rs/t2").await.unwrap();
        let t3 = load(&srv, "rs/t3").await.unwrap();
        assert_ne!(t1.space, 0);
        assert_eq!(t2.space, 0);
        insert(&srv, &t1, (1..=300).map(row)).await;
        insert(&srv, &t2, (1..=50).map(row)).await;
        insert(&srv, &t3, (1..=20).map(row)).await;
        insert(&srv, &c1, (41..=60).map(row)).await;

        let latch = srv.dict.lock_data_dictionary().await;
        let trx = srv.adapters.new_dict_trx().await.unwrap();
        let d = ddl(&srv, true);
        d.rename_table(&latch, &trx, b"rs/t2", b"rs/t2r").await.unwrap();
        trx.commit().await.unwrap();
        d.truncate_table(&latch, &trx, b"rs/t3").await.unwrap();
        trx.commit().await.unwrap();
        drop(trx);
        drop(latch);
        drop_table(&e, "rs/gone").await;
        assert!(!dir.path().join("rs/gone.ibd").exists());
        let t3 = load(&srv, "rs/t3").await.unwrap();
        insert(&srv, &t3, (500..=505).map(row)).await;

        let mut expected = Vec::new();
        let mut ids = Vec::new();
        for name in ["rs/t1", "rs/t2r", "rs/t3", "oracle/c1"] {
            let t = load(&srv, name).await.unwrap();
            ids.push(format!("ID {name} {}", t.id));
            expected.push((name, rows(&srv, &t).await));
        }
        assert!(load(&srv, "rs/gone").await.is_none());
        assert!(load(&srv, "rs/t2").await.is_none());
        drop(srv);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        (ids, expected)
    });

    // Step 3: the C engine sees our tables and changes them.
    let out = run_child("check", dir.path(), "CHECKED");
    let tables: BTreeSet<&str> =
        out.lines().filter_map(|l| l.strip_prefix("TABLE ")).collect();
    for t in ["rs/t1", "rs/t2r", "rs/t3", "oracle/c1"] {
        assert!(tables.contains(t), "{t} missing in {tables:?}");
    }
    assert!(!tables.contains("rs/gone") && !tables.contains("rs/t2"));
    for id in &ids {
        assert!(out.contains(id.as_str()), "{id} not in\n{out}");
    }
    // The C engine describes our tables as it describes its own.
    let visit = |t: &str| -> Vec<String> {
        out.lines()
            .filter(|l| {
                l.starts_with(&format!("VCOL {t} "))
                    || l.starts_with(&format!("VINDEX {t} "))
            })
            .map(|l| l.splitn(3, ' ').nth(2).unwrap().to_owned())
            .collect()
    };
    let c1_visit = visit("oracle/c1");
    assert!(!c1_visit.is_empty());
    for t in ["rs/t1", "rs/t2r", "rs/t3"] {
        assert_eq!(visit(t), c1_visit, "{t} as the C engine sees it");
    }
    assert!(out.contains("VISIT rs/t1 format=1 "), "rs/t1 COMPACT:\n{out}");
    assert!(out.contains("VISIT rs/t2r format=0 "), "rs/t2r REDUNDANT");
    // ... with our rows (the lines printed before the C engine's own
    // changes, which only add rows to these tables).
    let before = out.split_once("ROW rs/t1 1000 ").map_or(&*out, |(b, _)| b);
    for (name, rows) in &expected {
        assert_eq!(
            parse_rows(before, name),
            fmt_rows(name, rows),
            "{name} as the C engine reads it"
        );
    }

    // Step 4: our engine loads the C engine's DDL.
    rt.block_on(async {
        let e = start(dir.path()).await;
        let srv = e.srv().unwrap().clone();
        assert!(load(&srv, "rs/t3").await.is_none());
        assert!(load(&srv, "rs/t2r").await.is_none());
        assert!(!dir.path().join("rs/t3.ibd").exists());
        let t1 = load(&srv, "rs/t1").await.unwrap();
        assert!(t1.indexes.iter().any(|i| i.name.as_bytes() == b"n_idx"));
        let mut want: Vec<Row> =
            (1..=300).chain(1000..1010).map(row).collect();
        assert_eq!(rows(&srv, &t1).await, want);
        assert_eq!(fmt_rows("rs/t1", &want), parse_rows(&out, "rs/t1"));
        let t2c = load(&srv, "rs/t2c").await.unwrap();
        assert_eq!(
            rows(&srv, &t2c).await,
            (1..=50).map(row).collect::<Vec<_>>()
        );
        let c2 = load(&srv, "rs/c2").await.unwrap();
        assert!(!c2.is_comp());
        assert_eq!(
            rows(&srv, &c2).await,
            (1..=5).map(row).collect::<Vec<_>>()
        );
        // ... and keeps using it.
        insert(&srv, &t1, (1010..1020).map(row)).await;
        insert(&srv, &c2, (6..=9).map(row)).await;
        want.extend((1010..1020).map(row));
        assert_eq!(rows(&srv, &t1).await, want);
        drop_table(&e, "rs/t2c").await;
        drop(srv);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
    rt.block_on(async {
        let e = start(dir.path()).await;
        let srv = e.srv().unwrap().clone();
        assert!(load(&srv, "rs/t2c").await.is_none());
        let c2 = load(&srv, "rs/c2").await.unwrap();
        assert_eq!(
            rows(&srv, &c2).await,
            (1..=9).map(row).collect::<Vec<_>>()
        );
        drop(srv);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// Our engine crashes in the middle of CREATE TABLE (after the `.ibd`
/// file, the SYS rows and the indexes, before the commit); the C engine
/// recovers the database and rolls the DDL back, as it would its own.
#[test]
fn c_engine_rolls_back_our_crashed_ddl() {
    if rerun_in(&[TYPED], "c_engine_rolls_back_our_crashed_ddl") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    run_child("build", dir.path(), "BUILT");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let e = start(dir.path()).await;
        let srv = e.srv().unwrap().clone();
        e.database_create("rs").await.unwrap();
        let c1 = load(&srv, "oracle/c1").await.unwrap();
        create(&srv, &c1, "rs/k", true, true).await;
        let k = load(&srv, "rs/k").await.unwrap();
        insert(&srv, &k, (1..=25).map(row)).await;
        // CREATE TABLE rs/x, not committed.
        let latch = srv.dict.lock_data_dictionary().await;
        let trx = srv.adapters.new_dict_trx().await.unwrap();
        let d = ddl(&srv, true);
        d.create_table(&latch, &trx, table_like(&c1, "rs/x", true))
            .await
            .unwrap();
        for i in indexes("rs/x") {
            d.create_index(&latch, &trx, i).await.unwrap();
        }
        let space = srv.fil.max_assigned_space_id();
        assert!(dir.path().join(format!("rs/#ddl-{space}.ibd")).exists());
        // The crash: the log is written, the pages are not.
        srv.log.flush_up_to(srv.log.get_lsn()).await.unwrap();
        std::mem::forget(trx);
        drop(latch);
        drop(srv);
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    });
    let out = run_child("recover", dir.path(), "RECOVERED");
    let tables: BTreeSet<&str> =
        out.lines().filter_map(|l| l.strip_prefix("TABLE ")).collect();
    assert!(tables.contains("rs/k"), "{out}");
    assert!(!tables.contains("rs/x"), "rs/x was not rolled back:\n{out}");
    assert_eq!(
        parse_rows(&out, "rs/k"),
        fmt_rows("rs/k", &(1..=25).map(row).collect::<Vec<_>>())
    );
    // Our engine loads what the C engine left.
    rt.block_on(async {
        let e = start(dir.path()).await;
        let srv = e.srv().unwrap().clone();
        assert!(load(&srv, "rs/x").await.is_none());
        let x = load(&srv, "rs/x2").await.unwrap();
        assert!(out.contains(&format!("ID rs/x2 {}", x.id)));
        assert_eq!(rows(&srv, &x).await, (1..=3).map(row).collect::<Vec<_>>());
        let k = load(&srv, "rs/k").await.unwrap();
        assert_eq!(rows(&srv, &k).await.len(), 25);
        drop(srv);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}
