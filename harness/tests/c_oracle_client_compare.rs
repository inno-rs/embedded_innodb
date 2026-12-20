//! `ib_set_client_compare` against the 1.0.6 C library: B-tree order of
//! `IB_VARCHAR_ANYCHARSET` / `IB_CHAR_ANYCHARSET` columns follows the
//! client's comparison (`cmp_whole_field`), on one set of files:
//!
//! 1. the C engine (a child process) installs a comparison that reverses
//!    columns with `IB_COL_CUSTOM1`, creates a table with such a key and
//!    a secondary index, inserts rows and prints both orders;
//! 2. this engine opens the files with the same comparison, must read the
//!    same orders, inserts more rows and prints the orders;
//! 3. the C engine opens the files again and must read what this engine
//!    read.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_client_compare
//! ```
#![cfg(feature = "c-oracle")]

use std::{cmp::Ordering, path::Path, process::Command};

use innodb::api::{
    ColAttr as RColAttr, ColMeta, Config, Engine, LckMode, ShutdownMode,
    TrxLevel,
};
use innodb_oracle::{
    ColAttr, ColType, IbErr, Oracle, Shutdown, TableFormat,
    TrxLevel as CLevel, build_database_files, sys, with_database_files,
};

const ROLE_ENV: &str = "CLIENT_CMP_ORACLE_ROLE";
const DIR_ENV: &str = "CLIENT_CMP_ORACLE_DIR";
const DATA_FILE_PATH: &str = "ibdata1:16M:autoextend";
const TABLE: &str = "oracle/cc";

/// A row as `k/v` (`k` is a single letter, `v` from the end of the
/// alphabet). The secondary tuple has the same columns, in another order
/// (1.0.6 returns `k` first from `ib_sec_read_tuple_create`; this engine
/// returns the index's order, `v` first): only the row order is
/// compared.
fn pair(a: String, b: String) -> String {
    if a <= b { format!("{a}/{b}") } else { format!("{b}/{a}") }
}

// ---------------------------------------------------------------------
// The C side (child processes).

/// Reverses the order of `IB_COL_CUSTOM1` columns.
unsafe extern "C" fn c_reverse(
    meta: *const sys::ib_col_meta_t,
    p1: *const sys::ib_byte_t,
    l1: sys::ib_ulint_t,
    p2: *const sys::ib_byte_t,
    l2: sys::ib_ulint_t,
) -> std::ffi::c_int {
    // SAFETY: the engine passes valid metadata and fields.
    let (meta, a, b) = unsafe {
        (
            &*meta,
            std::slice::from_raw_parts(p1, l1 as usize),
            std::slice::from_raw_parts(p2, l2 as usize),
        )
    };
    let o =
        if meta.attr & sys::IB_COL_CUSTOM1 != 0 { b.cmp(a) } else { a.cmp(b) };
    o as std::ffi::c_int
}

fn c_install() {
    // SAFETY: the engine is started; the function lives for the process.
    unsafe { sys::ib_set_client_compare(Some(c_reverse)) };
}

/// The values of column 0 of `table` through `index` (the clustered
/// index if `None`).
fn c_order(o: &Oracle, index: Option<&str>) -> String {
    let trx = o.begin(CLevel::RepeatableRead);
    let mut out = Vec::new();
    {
        let crsr = trx.open_table(TABLE).unwrap();
        let crsr = match index {
            Some(i) => crsr.open_index(i).unwrap(),
            None => crsr,
        };
        let mut tpl = match index {
            Some(_) => crsr.sec_read_tuple(),
            None => crsr.clust_read_tuple(),
        };
        let mut r = crsr.first();
        while r.is_ok() {
            crsr.read_row(&mut tpl).unwrap();
            let col =
                |i| String::from_utf8(tpl.get_bytes(i).unwrap()).unwrap();
            out.push(pair(col(0), col(1)));
            tpl.clear();
            r = crsr.next();
        }
        assert!(matches!(r, Err(IbErr::EndOfIndex)), "{r:?}");
    }
    trx.commit().unwrap();
    out.join(",")
}

fn c_print(o: &Oracle) {
    println!("CLUST {}", c_order(o, None));
    println!("SEC {}", c_order(o, Some("by_v")));
}

fn c_build(o: &Oracle) {
    c_install();
    let mut sch = o.table_schema(TABLE, TableFormat::Compact, 0).unwrap();
    sch.add_col(
        "k",
        ColType::VarcharAnycharset,
        ColAttr(ColAttr::NOT_NULL.0 | ColAttr::CUSTOM1.0),
        10,
    )
    .unwrap();
    sch.add_col("v", ColType::VarcharAnycharset, ColAttr::CUSTOM1, 10)
        .unwrap();
    {
        let mut idx = sch.add_index("PRIMARY").unwrap();
        idx.add_col("k", 0).unwrap();
        idx.set_clustered().unwrap();
    }
    sch.add_index("by_v").unwrap().add_col("v", 0).unwrap();
    o.create_table(&sch).unwrap();
    let trx = o.begin(CLevel::RepeatableRead);
    {
        let crsr = trx.open_table(TABLE).unwrap();
        crsr.lock(innodb_oracle::LockMode::IntentionExclusive).unwrap();
        for (k, v) in [("b", "y"), ("a", "z"), ("c", "x")] {
            let mut tpl = crsr.clust_read_tuple();
            tpl.set_bytes(0, k.as_bytes()).unwrap();
            tpl.set_bytes(1, v.as_bytes()).unwrap();
            crsr.insert_row(&tpl).unwrap();
        }
    }
    trx.commit().unwrap();
    c_print(o);
}

fn child() {
    let Ok(dir) = std::env::var(DIR_ENV) else { return };
    let dir = Path::new(&dir);
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("build") => build_database_files(dir, DATA_FILE_PATH, c_build),
        Ok("check") => {
            with_database_files(dir, DATA_FILE_PATH, Shutdown::Normal, |o| {
                c_install();
                c_print(o);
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
        .lines()
        // (libtest may print "test child_entry ... " first.)
        .filter_map(|l| {
            l.find("CLUST ").or_else(|| l.find("SEC ")).map(|i| &l[i..])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------
// This engine.

fn r_reverse(meta: &ColMeta, a: &[u8], b: &[u8]) -> Ordering {
    if meta.attr.contains(RColAttr::CUSTOM1) { b.cmp(a) } else { a.cmp(b) }
}

async fn r_order(e: &Engine, index: Option<&str>) -> String {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut out = Vec::new();
    {
        let c = e.open_table(TABLE, Some(&trx)).await.unwrap();
        let mut c = match index {
            Some(i) => c.open_index_using_name(i).await.unwrap(),
            None => c,
        };
        let mut tpl = match index {
            Some(_) => c.sec_read_tuple_create(),
            None => c.clust_read_tuple_create(),
        };
        let mut r = c.first().await;
        while r.is_ok() {
            tpl.clear();
            c.read_row(&mut tpl).await.unwrap();
            let col = |i| {
                let v = tpl.col_get_value(i).unwrap().unwrap().to_vec();
                String::from_utf8(v).unwrap()
            };
            out.push(pair(col(0), col(1)));
            r = c.next().await;
        }
    }
    trx.commit().await.unwrap();
    out.join(",")
}

async fn r_print(e: &Engine) -> String {
    format!(
        "CLUST {}\nSEC {}",
        r_order(e, None).await,
        r_order(e, Some("by_v")).await
    )
}

#[test]
fn client_compare_order_matches_c() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let built = run_child("build", dir);
    // 1.0.6 orders the keys inserted as b, a, c as c, b, a.
    // (Rows as `k/v`; the secondary tuple holds the columns in table
    // order.)
    assert_eq!(built, "CLUST c/x,b/y,a/z\nSEC a/z,b/y,c/x");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let ours = rt.block_on(async {
        let mut cfg = Config::new();
        let home = format!("{}/", dir.display());
        cfg.set_text("data_home_dir", &home).unwrap();
        cfg.set_text("log_group_home_dir", &home).unwrap();
        cfg.set_text("data_file_path", DATA_FILE_PATH).unwrap();
        cfg.set_int("log_files_in_group", 2).unwrap();
        cfg.set_int("log_file_size", 4 << 20).unwrap();
        cfg.set_int("log_buffer_size", 384 << 10).unwrap();
        let e = Engine::startup(cfg, Some("Barracuda")).await.unwrap();
        e.set_client_compare(r_reverse);
        assert_eq!(r_print(&e).await, built, "the C engine's rows");
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        {
            let mut c = e.open_table(TABLE, Some(&trx)).await.unwrap();
            c.lock(LckMode::Ix).await.unwrap();
            let mut row = c.clust_read_tuple_create();
            for (k, v) in [("bb", "yy"), ("d", "w"), ("aa", "zz")] {
                row.clear();
                row.col_set_value(0, Some(k.as_bytes())).unwrap();
                row.col_set_value(1, Some(v.as_bytes())).unwrap();
                c.insert_row(&row).await.unwrap();
            }
        }
        trx.commit().await.unwrap();
        let ours = r_print(&e).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        ours
    });
    assert_eq!(
        ours,
        "CLUST d/w,c/x,bb/yy,b/y,aa/zz,a/z\nSEC aa/zz,a/z,bb/yy,b/y,c/x,d/w"
    );
    assert_eq!(run_child("check", dir), ours, "the C engine on our rows");
}
