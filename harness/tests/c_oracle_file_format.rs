//! The file format tag of the system tablespace
//! (`TRX_SYS_FILE_FORMAT_TAG` on the transaction system page) and the
//! `file_format` setting, compared with the 1.0.6 C library.
//!
//! The same steps run on two databases, one with each engine (the C
//! engine in a child process per startup, as it starts once per
//! process):
//!
//! 1. a new database, shut down: the tag stays unset;
//! 2. opened again (`trx_sys_file_format_max_check` resets an unset tag
//!    to Antelope, and takes Barracuda as the highest known format);
//! 3. opened again, a DYNAMIC table created: the tag stays Antelope
//!    (Barracuda is already known);
//!
//! and on a second pair of databases, a DYNAMIC table created at once in
//! a new database (`trx_sys_file_format_max_upgrade` stamps Barracuda).
//! After every step the 8 bytes of the tag must be the same. Then the C
//! engine opens the files this engine wrote.
//!
//! Key format: typed ([`TYPED`]) only, because page bytes are compared
//! and the C engine opens the files we wrote.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_file_format
//! ```
#![cfg(feature = "c-oracle")]

use std::{ffi::CStr, path::Path, process::Command};

use harness::formats::{TYPED, rerun_in};
use innodb::{
    api::{
        CfgValue, Config, Engine, ShutdownMode, TableSchema as RTableSchema,
        TblFmt, TrxLevel,
    },
    trx::trx0sys::{TRX_SYS_FILE_FORMAT_TAG, TRX_SYS_PAGE_NO},
};
use innodb_oracle::{
    ColAttr, ColType, Shutdown, TableFormat, build_database_files, sys,
    with_database_files,
};

const ROLE_ENV: &str = "FILE_FORMAT_ORACLE_ROLE";
const DIR_ENV: &str = "FILE_FORMAT_ORACLE_DIR";
const DATA_FILE_PATH: &str = "ibdata1:16M:autoextend";
const PAGE: usize = 16 << 10;

/// The tag bytes of the files in `dir`.
fn tag(dir: &Path) -> String {
    let f = std::fs::read(dir.join("ibdata1")).unwrap();
    let o = TRX_SYS_PAGE_NO as usize * PAGE + TRX_SYS_FILE_FORMAT_TAG;
    f[o..o + 8].iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------
// The C side (child processes).

/// `ib_cfg_get("file_format")`.
fn c_file_format() -> String {
    let mut p: *const std::ffi::c_char = std::ptr::null();
    // SAFETY: the engine is started; "file_format" is a text variable,
    // read into a `const char*`.
    unsafe {
        let r = sys::ib_cfg_get(
            c"file_format".as_ptr(),
            (&raw mut p).cast::<std::ffi::c_void>(),
        );
        assert_eq!(r, sys::DB_SUCCESS);
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

fn c_create_dynamic(o: &innodb_oracle::Oracle, name: &str) {
    let mut sch = o.table_schema(name, TableFormat::Dynamic, 0).unwrap();
    sch.add_col("id", ColType::Int, ColAttr::NOT_NULL, 4).unwrap();
    {
        let mut idx = sch.add_index("PRIMARY").unwrap();
        idx.add_col("id", 0).unwrap();
        idx.set_clustered().unwrap();
    }
    o.create_table(&sch).unwrap();
}

fn child() {
    let Ok(dir) = std::env::var(DIR_ENV) else { return };
    let dir = Path::new(&dir);
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("create") => build_database_files(dir, DATA_FILE_PATH, |_| {
            println!("FORMAT {}", c_file_format());
        }),
        Ok("open") => {
            with_database_files(dir, DATA_FILE_PATH, Shutdown::Normal, |_| {
                println!("FORMAT {}", c_file_format())
            })
        }
        Ok("create_dynamic") => {
            build_database_files(dir, DATA_FILE_PATH, |o| {
                c_create_dynamic(o, "oracle/dyn")
            })
        }
        Ok("open_dynamic") => {
            with_database_files(dir, DATA_FILE_PATH, Shutdown::Normal, |o| {
                c_create_dynamic(o, &o.table_name("dyn2"))
            })
        }
        _ => return,
    }
    println!("DONE");
}

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child_entry() {
    child();
}

fn run_child(role: &str, dir: &Path) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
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
    // As the oracle: the name in lower case.
    Engine::startup(cfg, Some("barracuda")).await.unwrap()
}

fn r_file_format(e: &Engine) -> String {
    match e.cfg_get("file_format").unwrap() {
        CfgValue::Text(t) => t,
        v => panic!("{v:?}"),
    }
}

async fn r_create_dynamic(e: &Engine, name: &str) {
    e.database_create("oracle").await.ok();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = RTableSchema::new(name, TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("id").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

#[test]
fn file_format_tag_matches_c() {
    if rerun_in(&[TYPED], "file_format_tag_matches_c") {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let (c, r) = (tmp.path().join("c"), tmp.path().join("r"));
    std::fs::create_dir_all(&c).unwrap();
    std::fs::create_dir_all(&r).unwrap();

    // 1. A new database.
    let out = run_child("create", &c);
    assert!(out.contains("FORMAT Barracuda"), "{out}");
    rt.block_on(async {
        let e = start(&r).await;
        assert_eq!(r_file_format(&e), "Barracuda");
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
    assert_eq!(tag(&r), tag(&c), "new database");
    assert_eq!(tag(&c), "0000000000000000");

    // 2. Opened again.
    run_child("open", &c);
    rt.block_on(async {
        start(&r).await.shutdown(ShutdownMode::Normal).await.unwrap()
    });
    assert_eq!(tag(&r), tag(&c), "opened");

    // 3. Opened again, a DYNAMIC table.
    run_child("open_dynamic", &c);
    rt.block_on(async {
        let e = start(&r).await;
        r_create_dynamic(&e, "oracle/dyn2").await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
    assert_eq!(tag(&r), tag(&c), "DYNAMIC table in an opened database");

    // A DYNAMIC table in a new database.
    let (c, r) = (tmp.path().join("c2"), tmp.path().join("r2"));
    std::fs::create_dir_all(&c).unwrap();
    std::fs::create_dir_all(&r).unwrap();
    run_child("create_dynamic", &c);
    rt.block_on(async {
        let e = start(&r).await;
        r_create_dynamic(&e, "oracle/dyn").await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
    assert_eq!(tag(&r), tag(&c), "DYNAMIC table in a new database");
    assert_ne!(tag(&c), "0000000000000000");
    // The C engine opens the files this engine stamped.
    let out = run_child("open", &r);
    assert!(out.contains("FORMAT Barracuda"), "{out}");
}
