//! Regression tests for engine bugs found by the API audit, each checked
//! against the 1.0.6 C library: the same scenario runs on the C engine (in
//! a child process, the C engine starts once per process) and on this
//! engine, and the results must agree. Where the bug concerned on-disk
//! state, the other engine also opens the files afterwards.
//!
//! Key format: every one ([`FORMATS`]), but the C engine opens our files
//! only if they are in the typed one ([`TYPED`]).
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_audit
//! ```
#![cfg(feature = "c-oracle")]

use std::{fmt::Write as _, ops::ControlFlow, path::Path, process::Command};

use harness::formats::{FORMATS, TYPED, rerun_in};
use innodb::api::{
    ColAttr as RColAttr, ColType as RColType, Config, DbErr, Engine,
    SchemaVisitor, SchemaVisitorVersion, ShutdownMode, TableSchema as RSchema,
    TblFmt, TrxLevel as RTrxLevel,
};
use innodb_oracle::{
    ColAttr, ColType, IbResult, Oracle, TableFormat, TrxLevel,
    build_database_files,
};

const ROLE_ENV: &str = "AUDIT_ORACLE_ROLE";
const DIR_ENV: &str = "AUDIT_ORACLE_DIR";
const DATA_FILE_PATH: &str = "ibdata1:16M:autoextend";
/// The database of [`build_database_files`] sessions.
const DB: &str = "oracle";
/// `DB_SUCCESS`.
const SUCCESS: i32 = 10;

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child() {
    let Ok(dir) = std::env::var(DIR_ENV) else { return };
    let dir = Path::new(&dir);
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("idx_case") => c_session(dir, c_idx_case),
        Ok("idx_case_check") => c_session(dir, c_idx_case_check),
        _ => {}
    }
}

/// Runs `f` on the C engine over the files in `dir` and prints its
/// report, then `DONE`.
fn c_session(dir: &Path, f: fn(&Oracle) -> String) {
    let out = build_database_files(dir, DATA_FILE_PATH, f);
    print!("{out}");
    println!("DONE");
}

/// Runs the child `role` on `dir` and returns its report (stdout up to
/// `DONE`).
fn run_child(role: &str, dir: &Path) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, role)
        .env(DIR_ENV, dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success() && stdout.contains("DONE"),
        "child {role} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let start = stdout.find("<<<").map_or(0, |i| i + 3);
    let end = stdout.find("DONE").unwrap();
    stdout[start..end].trim_start_matches('\n').to_owned()
}

fn c_code<T>(r: IbResult<T>) -> i32 {
    match r {
        Ok(_) => SUCCESS,
        Err(e) => e.raw() as i32,
    }
}

fn r_code<T>(r: innodb::api::Result<T>) -> i32 {
    match r {
        Ok(_) => SUCCESS,
        Err(e) => e.code() as i32,
    }
}

// ---------------------------------------------------------------------
// This engine.

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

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

/// The visit of a table as `index <name> <n_cols>` lines after a
/// `table <n_indexes>` line, in the format of [`c_visit`].
#[derive(Default)]
struct Visit(String);

impl SchemaVisitor for Visit {
    fn version(&self) -> SchemaVisitorVersion {
        SchemaVisitorVersion::TableAndIndexCol
    }

    fn table(
        &mut self,
        _name: &str,
        _format: TblFmt,
        _page_size: u32,
        _n_cols: usize,
        n_indexes: usize,
    ) -> ControlFlow<()> {
        writeln!(self.0, "table nidx={n_indexes}").unwrap();
        ControlFlow::Continue(())
    }

    fn index(
        &mut self,
        name: &str,
        _clustered: bool,
        _unique: bool,
        n_cols: usize,
    ) -> ControlFlow<()> {
        writeln!(self.0, "index {name} ncols={n_cols}").unwrap();
        ControlFlow::Continue(())
    }

    fn index_col(&mut self, name: &str, prefix_len: u32) -> ControlFlow<()> {
        writeln!(self.0, "icol {name} {prefix_len}").unwrap();
        ControlFlow::Continue(())
    }
}

fn c_visit(o: &Oracle, out: &mut String, table: &str) {
    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    match trx.table_schema_visit(table) {
        Ok(v) => {
            writeln!(out, "table nidx={}", v.n_indexes).unwrap();
            for i in &v.indexes {
                writeln!(out, "index {} ncols={}", i.name, i.n_cols).unwrap();
                for (c, p) in &i.cols {
                    writeln!(out, "icol {c} {p}").unwrap();
                }
            }
        }
        Err(e) => writeln!(out, "visit {}", e.raw()).unwrap(),
    }
    trx.commit().unwrap();
}

async fn r_visit(e: &Engine, out: &mut String, table: &str) {
    let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut v = Visit::default();
    match trx.table_schema_visit(table, &mut v).await {
        Ok(()) => out.push_str(&v.0),
        Err(e) => writeln!(out, "visit {}", e.code() as i32).unwrap(),
    }
    trx.commit().await.unwrap();
}

// ---------------------------------------------------------------------
// 1. Index columns on an existing table are matched by exact name.

/// `t1`: `c1 INT NOT NULL` (PRIMARY), `c2 VARCHAR(10)`, `c3 INT`, with a
/// secondary index `i2(c2)`.
fn c_create_t1(o: &Oracle) {
    let mut s =
        o.table_schema(&o.table_name("t1"), TableFormat::Compact, 0).unwrap();
    s.add_col("c1", ColType::Int, ColAttr::NOT_NULL, 4).unwrap();
    s.add_col("c2", ColType::Varchar, ColAttr::NONE, 10).unwrap();
    s.add_col("c3", ColType::Int, ColAttr::NONE, 4).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("c1", 0).unwrap();
        pk.set_clustered().unwrap();
    }
    s.add_index("i2").unwrap().add_col("c2", 0).unwrap();
    o.create_table(&s).unwrap();
}

async fn r_create_t1(e: &Engine) {
    let mut s = RSchema::new(&format!("{DB}/t1"), TblFmt::Compact, 0).unwrap();
    s.add_col("c1", RColType::Int, RColAttr::NOT_NULL, 0, 4).unwrap();
    s.add_col("c2", RColType::Varchar, RColAttr::NONE, 0, 10).unwrap();
    s.add_col("c3", RColType::Int, RColAttr::NONE, 0, 4).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("c1", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("i2").unwrap().add_col("c2", 0).unwrap();
    let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// The C side of [`index_column_names_are_case_sensitive`].
fn c_idx_case(o: &Oracle) -> String {
    let t1 = o.table_name("t1");
    let mut out = String::from("<<<\n");
    c_create_t1(o);
    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    let mut i = trx.index_schema("i3", &t1).unwrap();
    writeln!(out, "add C3 {}", c_code(i.add_col("C3", 0))).unwrap();
    writeln!(out, "add c3 {}", c_code(i.add_col("c3", 0))).unwrap();
    writeln!(out, "add C3 again {}", c_code(i.add_col("C3", 0))).unwrap();
    writeln!(out, "create i3 {}", c_code(i.create())).unwrap();
    drop(i);
    let mut i = trx.index_schema("i4", &t1).unwrap();
    writeln!(out, "add C2 {}", c_code(i.add_col("C2", 0))).unwrap();
    writeln!(out, "add C1 prefix {}", c_code(i.add_col("C1", 4))).unwrap();
    drop(i);
    trx.commit().unwrap();
    c_visit(o, &mut out, &t1);
    out
}

/// The C engine opens the files our engine left in
/// [`index_column_names_are_case_sensitive`].
fn c_idx_case_check(o: &Oracle) -> String {
    let mut out = String::from("<<<\n");
    c_visit(o, &mut out, &o.table_name("t1"));
    out
}

/// `ib_index_schema_add_col` on an index of an existing table looks the
/// column up with `dict_table_get_col_no` (`strcmp`): `"C3"` is not column
/// `c3` (`DB_NOT_FOUND`), while the duplicate check stays
/// case-insensitive. A wrong case once passed here, made `ib_index_create`
/// fail with `DB_CORRUPTION` after writing SYS_INDEXES and SYS_FIELDS rows
/// that the commit kept, and the table could not be opened after a
/// restart. Both engines must agree, and the C engine must open the
/// files our engine leaves.
#[test]
fn index_column_names_are_case_sensitive() {
    if rerun_in(FORMATS, "index_column_names_are_case_sensitive") {
        return;
    }
    let cdir = tempfile::tempdir().unwrap();
    let c = run_child("idx_case", cdir.path());

    let dir = tempfile::tempdir().unwrap();
    let rt = runtime();
    let ours = rt.block_on(async {
        let e = start(dir.path()).await;
        e.database_create(DB).await.unwrap();
        r_create_t1(&e).await;
        let t1 = format!("{DB}/t1");
        let mut out = String::new();
        let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        let mut i = trx.index_schema_create("i3", &t1).await.unwrap();
        writeln!(out, "add C3 {}", r_code(i.add_col("C3", 0))).unwrap();
        writeln!(out, "add c3 {}", r_code(i.add_col("c3", 0))).unwrap();
        writeln!(out, "add C3 again {}", r_code(i.add_col("C3", 0))).unwrap();
        writeln!(out, "create i3 {}", r_code(trx.index_create(&i).await))
            .unwrap();
        // (No ib_index_create for i4: 1.0.6 creates an index without
        // user columns or not depending on earlier DDL, and reports
        // DB_SUCCESS either way, because ib_create_secondary_index
        // overwrites the error with that of ib_schema_lock_exclusive.)
        let mut i = trx.index_schema_create("i4", &t1).await.unwrap();
        writeln!(out, "add C2 {}", r_code(i.add_col("C2", 0))).unwrap();
        writeln!(out, "add C1 prefix {}", r_code(i.add_col("C1", 4))).unwrap();
        trx.commit().await.unwrap();
        r_visit(&e, &mut out, &t1).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        out
    });
    assert_eq!(ours, c, "ours:\n{ours}\nC:\n{c}");
    assert!(c.contains(&format!("add C3 {}", DbErr::NotFound as i32)));

    // The dictionary our engine wrote loads in both engines.
    let visit = c.lines().skip_while(|l| !l.starts_with("table "));
    let visit: String = visit.map(|l| format!("{l}\n")).collect();
    if TYPED.is_current() {
        assert_eq!(run_child("idx_case_check", dir.path()), visit);
    }
    let again = rt.block_on(async {
        let e = start(dir.path()).await;
        let mut out = String::new();
        r_visit(&e, &mut out, &format!("{DB}/t1")).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        out
    });
    assert_eq!(again, visit);
}
