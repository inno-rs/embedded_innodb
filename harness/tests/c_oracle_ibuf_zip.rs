//! The insert buffer on compressed tables against the 1.0.6 C library.
//!
//! As `c_oracle_ibuf`, with `IB_TBL_COMPRESSED` tables of 1, 4 and 8 KiB
//! pages: the C engine (5 MiB buffer pool) fills them, and their random
//! secondary index keys do not fit in the pool.
//! Most of the secondary inserts go to the insert buffer. The engine then
//! shuts down with `IB_SHUTDOWN_NO_IBUFMERGE_PURGE`, which leaves the
//! ibuf records unmerged in `ibdata1`. Then, on two copies of those
//! files:
//!
//! - the C engine starts and shuts down normally, merging everything;
//! - our engine starts, our insert buffer parses the C records and merges
//!   them all into C's compressed pages (`Ibuf::shutdown_merge`;
//!   `page_cur_tuple_insert` on the compressed page, its modification
//!   log, recompression on reorganization), and the engine shuts down.
//!
//! Every compressed page of the tablespaces must then be byte-identical
//! to C's (the secondary index leaves the merge wrote, with their
//! compressed stream, modification log and dense directory, and the ibuf
//! bitmap pages, whose free bits follow `ibuf_index_page_calc_free_zip`),
//! except for the LSN and checksum fields and two page header fields
//! that depend on the order of the merges (see [`masked`]). Both insert
//! buffers must be empty.
//!
//! Each C session runs in a child process (this binary re-executed with
//! `IBUF_ORACLE_CHILD` set), because the C engine starts once per process.
//!
//! Key format: every one ([`FORMATS`]). The C engine created the indexes,
//! so they are typed, and must stay so whatever we create new indexes
//! with. The pages compared are theirs only.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_ibuf_zip
//! ```
#![cfg(feature = "c-oracle")]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use harness::formats::{FORMATS, rerun_in};
use innodb::{
    api::{self as ib, Config},
    ibuf::{Ibuf, ibuf0types::IbufUse},
};
use innodb_oracle::{
    ColAttr, ColType, Shutdown, TableFormat, TrxLevel,
    build_database_files_with,
};

const PAGE: usize = 16384;
const DATA_FILE_PATH: &str = "ibdata1:32M:autoextend";
const ROWS: u32 = 100_000;
/// The tables and their compressed page sizes (KiB).
const TABLES: [(&str, u64); 3] = [("t_z1", 1), ("t_z4", 4), ("t_z8", 8)];

/// The secondary key of row `id`: 60 to 99 pseudo-random bytes.
fn skey(id: u32) -> Vec<u8> {
    let mut x = (id as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let len = 60 + (x % 40) as usize;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn pad(id: u32) -> Vec<u8> {
    vec![(id % 251) as u8; 150 + (id % 50) as usize]
}

/// The C sessions. `build`: create and fill the tables, shut down without
/// the merge (`build-normal`: shut down normally). `merge`: open the
/// files and shut down normally.
fn c_child(mode: &str, dir: &Path) {
    let pool = std::env::var("IBUF_ORACLE_POOL_MB")
        .map(|v| v.parse::<u64>().unwrap())
        .unwrap_or(5)
        * 1024
        * 1024;
    if mode.starts_with("build") {
        build_database_files_with(
            dir,
            DATA_FILE_PATH,
            if mode == "build" {
                Shutdown::NoIbufMergePurge
            } else {
                Shutdown::Normal
            },
            pool,
            |o| {
                for (t, kib) in TABLES {
                    let name = o.table_name(t);
                    let mut s = o
                        .table_schema(&name, TableFormat::Compressed, kib)
                        .unwrap();
                    s.add_col(
                        "id",
                        ColType::Int,
                        ColAttr::NOT_NULL | ColAttr::UNSIGNED,
                        4,
                    )
                    .unwrap();
                    // Nullable, as in c_oracle_ibuf (1.0.6 merges NOT
                    // NULL string columns of compact records wrongly).
                    s.add_col("s", ColType::Varbinary, ColAttr::NONE, 100)
                        .unwrap();
                    s.add_col("pad", ColType::Varbinary, ColAttr::NONE, 200)
                        .unwrap();
                    let mut pk = s.add_index("PRIMARY").unwrap();
                    pk.add_col("id", 0).unwrap();
                    pk.set_clustered().unwrap();
                    drop(pk);
                    let mut sk = s.add_index("idx_s").unwrap();
                    sk.add_col("s", 0).unwrap();
                    drop(sk);
                    o.create_table(&s).unwrap();
                    drop(s);
                    let mut id = 0;
                    let rows = std::env::var("IBUF_ORACLE_ROWS")
                        .map(|v| v.parse::<u32>().unwrap())
                        .unwrap_or(ROWS);
                    while id < rows {
                        let trx = o.begin(TrxLevel::RepeatableRead);
                        let crsr = trx.open_table(&name).unwrap();
                        for _ in 0..500 {
                            let mut tpl = crsr.clust_read_tuple();
                            tpl.write_u32(0, id).unwrap();
                            tpl.set_bytes(1, &skey(id)).unwrap();
                            tpl.set_bytes(2, &pad(id)).unwrap();
                            crsr.insert_row(&tpl).unwrap();
                            id += 1;
                        }
                        drop(crsr);
                        trx.commit().unwrap();
                    }
                }
            },
        );
    } else {
        build_database_files_with(
            dir,
            DATA_FILE_PATH,
            Shutdown::Normal,
            pool,
            |_| {},
        );
    }
    std::process::exit(0);
}

fn run_child(test: &str, mode: &str, dir: &Path, rows: Option<u32>) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    if let Some(rows) = rows {
        cmd.env("IBUF_ORACLE_ROWS", rows.to_string());
    }
    let out = cmd
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("IBUF_ORACLE_CHILD", mode)
        .env("IBUF_ORACLE_DIR", dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{mode} child failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}

fn u16_at(p: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([p[o], p[o + 1]])
}

/// `(level, n_recs)` of the ibuf tree root (page 4 of `ibdata1`).
fn ibuf_root(dir: &Path) -> (u16, u16) {
    let f = std::fs::read(dir.join("ibdata1")).unwrap();
    let root = &f[4 * PAGE..5 * PAGE];
    // PAGE_HEADER + PAGE_LEVEL, PAGE_HEADER + PAGE_N_RECS.
    (u16_at(root, 38 + 26), u16_at(root, 38 + 16))
}

/// Our engine on `dir` with a pool of `pool_mb` MiB.
async fn rust_engine(dir: &Path, pool_mb: u64) -> ib::Engine {
    let mut cfg = Config::new();
    let home = format!("{}/", dir.display());
    cfg.set_text("data_home_dir", &home).unwrap();
    cfg.set_text("log_group_home_dir", &home).unwrap();
    cfg.set_text("data_file_path", DATA_FILE_PATH).unwrap();
    cfg.set_int("log_files_in_group", 2).unwrap();
    cfg.set_int("log_file_size", 4 * 1024 * 1024).unwrap();
    cfg.set_int("buffer_pool_size", pool_mb * 1024 * 1024).unwrap();
    cfg.set_bool_on("file_per_table").unwrap();
    ib::Engine::startup(cfg, Some("Barracuda")).await.unwrap()
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Our engine on `dir` inserts the rows `ids` into every table with a
/// small pool (the insert buffer takes most secondary inserts) and shuts
/// down without merging it (`IB_SHUTDOWN_NO_IBUFMERGE_PURGE`).
fn rust_buffer(dir: &Path, ids: std::ops::Range<u32>) {
    rt().block_on(async {
        let e = rust_engine(dir, 5).await;
        for (t, _) in TABLES {
            let name = format!("oracle/{t}");
            let mut id = ids.start;
            while id < ids.end {
                let trx =
                    e.trx_begin(ib::TrxLevel::RepeatableRead).await.unwrap();
                {
                    let mut c = e.open_table(&name, Some(&trx)).await.unwrap();
                    c.lock(ib::LckMode::Ix).await.unwrap();
                    let mut row = c.clust_read_tuple_create();
                    for _ in 0..500 {
                        if id >= ids.end {
                            break;
                        }
                        row.clear();
                        row.col_set_value(0, Some(&id.to_ne_bytes())).unwrap();
                        row.col_set_value(1, Some(&skey(id))).unwrap();
                        row.col_set_value(2, Some(&pad(id))).unwrap();
                        c.insert_row(&row).await.unwrap();
                        id += 1;
                    }
                }
                trx.commit().await.unwrap();
            }
        }
        let d = e.srv().unwrap().ibuf.data();
        println!("our insert buffer: {d:?}");
        e.shutdown(ib::ShutdownMode::NoIbufmergePurge).await.unwrap();
    })
}

/// Our engine on `dir`: the insert buffer merges everything.
fn rust_merge(dir: &Path) -> (u64, u64) {
    rt().block_on(async {
        let e = rust_engine(dir, 16).await;
        let srv = e.srv().unwrap().clone();
        for (t, _) in TABLES {
            let f = std::fs::read(dir.join("oracle").join(format!("{t}.ibd")))
                .unwrap();
            let space = u32::from_be_bytes(f[34..38].try_into().unwrap());
            assert!(
                srv.fil.space_get_by_id(space).is_some(),
                "{t}.ibd (space {space}) is not open"
            );
        }
        let ibuf =
            Ibuf::init_at_db_start(&srv.stack, IbufUse::Insert).await.unwrap();
        ibuf.install().unwrap();
        ibuf.update_max_tablespace_id().await.unwrap();
        ibuf.set_merge_enabled(true);
        assert!(!ibuf.data().empty, "no ibuf records left");
        ibuf.shutdown_merge(200).await.unwrap();
        let d = ibuf.data();
        assert!(d.empty, "{d:?}");
        ibuf.uninstall();
        drop(ibuf);
        drop(srv);
        e.shutdown(ib::ShutdownMode::Normal).await.unwrap();
        (d.n_merges, d.n_merged_recs)
    })
}

/// `PAGE_HEADER + PAGE_LAST_INSERT` and `PAGE_HEADER + PAGE_MAX_TRX_ID`.
const LAST_INSERT: usize = 38 + 10;
const MAX_TRX_ID: usize = 38 + 18;

/// The bytes of a page that both engines must have written alike: all
/// but the checksums and LSNs, and two header fields that depend on the
/// order of the merges, which the C master thread's timing decides:
/// - `PAGE_MAX_TRX_ID` comes from the ibuf leaf of the entries, whose own
///   value depends on which ibuf pages were merged or split before;
/// - `PAGE_LAST_INSERT` is reset to 0 only if another page's entries
///   follow in the ibuf tree when the page is merged.
///
/// A compressed page has no trailer: its last bytes are the dense
/// directory, compared like the rest.
fn masked(p: &[u8]) -> Vec<u8> {
    let mut v = p.to_vec();
    v[0..4].fill(0); // FIL_PAGE_SPACE_OR_CHKSUM
    v[16..24].fill(0); // FIL_PAGE_LSN
    v[26..34].fill(0); // FIL_PAGE_FILE_FLUSH_LSN
    if u16_at(p, 24) == 17855 {
        v[LAST_INSERT..LAST_INSERT + 2].fill(0);
        v[MAX_TRX_ID..MAX_TRX_ID + 8].fill(0);
    }
    v
}

/// The masked header fields still agree as far as the merge order allows:
/// equal `PAGE_LAST_INSERT`, or 0 on one side; `PAGE_MAX_TRX_ID` both
/// set or both unset.
fn order_fields_agree(c: &[u8], r: &[u8]) -> bool {
    if u16_at(c, 24) != 17855 {
        return true;
    }
    let (cl, rl) = (u16_at(c, LAST_INSERT), u16_at(r, LAST_INSERT));
    let zero =
        |p: &[u8]| p[MAX_TRX_ID..MAX_TRX_ID + 8].iter().all(|&b| b == 0);
    (cl == rl || cl == 0 || rl == 0) && zero(c) == zero(r)
}

/// The byte ranges where `a` and `b` differ.
fn diff_ranges(a: &[u8], b: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = vec![];
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        if x != y {
            match out.last_mut() {
                Some(r) if r.end + 8 >= i => r.end = i + 1,
                _ => out.push(i..i + 1),
            }
        }
    }
    out
}

/// Compares every page of the tables in `c_dir` and `r_dir` (masked).
/// Returns the pages that differ from `base` in `c_dir`, and the
/// differences.
fn compare(base: &Path, c_dir: &Path, r_dir: &Path) -> (usize, Vec<String>) {
    let mut failures = vec![];
    let mut changed = 0;
    for (t, kib) in TABLES {
        let zip = kib as usize * 1024;
        let file = format!("oracle/{t}.ibd");
        let base_f = std::fs::read(base.join(&file)).unwrap();
        let c = std::fs::read(c_dir.join(&file)).unwrap();
        let r = std::fs::read(r_dir.join(&file)).unwrap();
        if c.len() != r.len() {
            failures.push(format!("{t}: {} vs {} bytes", c.len(), r.len()));
            continue;
        }
        for (no, (cp, rp)) in c.chunks(zip).zip(r.chunks(zip)).enumerate() {
            if base_f.len() < (no + 1) * zip
                || masked(cp) != masked(&base_f[no * zip..(no + 1) * zip])
            {
                changed += 1;
            }
            let (cm, rm) = (masked(cp), masked(rp));
            if cm != rm || !order_fields_agree(cp, rp) {
                failures.push(format!(
                    "{t} page {no} (type {}): differs at {:?}",
                    u16_at(cp, 24),
                    diff_ranges(&cm, &rm)
                ));
            }
        }
    }
    (changed, failures)
}

/// The tests, as the children re-run them.
const FWD: &str = "ibuf_zip_merge_matches_c_oracle";
const REV: &str = "ibuf_zip_rust_buffers_c_merges";

fn tmp_dir(tmp: tempfile::TempDir) -> (Option<tempfile::TempDir>, PathBuf) {
    if std::env::var_os("IBUF_ORACLE_KEEP_DIR").is_some() {
        let p = tmp.keep();
        println!("IBUF_ORACLE_DIR={}", p.display());
        (None, p)
    } else {
        let p = tmp.path().to_owned();
        (Some(tmp), p)
    }
}

#[test]
fn ibuf_zip_merge_matches_c_oracle() {
    if rerun_in(FORMATS, "ibuf_zip_merge_matches_c_oracle") {
        return;
    }
    if let Ok(mode) = std::env::var("IBUF_ORACLE_CHILD") {
        let dir = PathBuf::from(std::env::var("IBUF_ORACLE_DIR").unwrap());
        c_child(&mode, &dir);
    }
    let (_tmp, tmp_path) = tmp_dir(tempfile::tempdir().unwrap());
    let base = tmp_path.join("base");
    std::fs::create_dir_all(&base).unwrap();
    run_child(FWD, "build", &base, None);
    let (level, n_recs) = ibuf_root(&base);
    assert!(level > 0 || n_recs > 0, "C left no ibuf records");

    let c_dir = tmp_path.join("c");
    let r_dir = tmp_path.join("rust");
    copy_dir(&base, &c_dir);
    copy_dir(&base, &r_dir);
    run_child(FWD, "merge", &c_dir, None);
    let (n_merges, n_recs_merged) = rust_merge(&r_dir);
    assert!(n_recs_merged > 0);
    assert_eq!(ibuf_root(&c_dir), (0, 0), "C's insert buffer is not empty");
    assert_eq!(ibuf_root(&r_dir), (0, 0), "our insert buffer is not empty");

    let (changed, failures) = compare(&base, &c_dir, &r_dir);
    println!(
        "ibuf zip oracle: {n_recs_merged} records merged in {n_merges} merges; \
         {changed} pages changed by C's merge"
    );
    assert!(changed > 10, "{changed} pages changed");
    assert!(
        failures.is_empty(),
        "{} pages differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The reverse: the C library creates and fills the tables (and merges
/// its own insert buffer), our engine inserts more rows with a small
/// pool, buffering secondary inserts for C's compressed pages, and shuts
/// down without merging. Then on two copies the C engine and ours merge
/// those entries; the pages must again be byte-identical.
#[test]
fn ibuf_zip_rust_buffers_c_merges() {
    if rerun_in(FORMATS, "ibuf_zip_rust_buffers_c_merges") {
        return;
    }
    if let Ok(mode) = std::env::var("IBUF_ORACLE_CHILD") {
        let dir = PathBuf::from(std::env::var("IBUF_ORACLE_DIR").unwrap());
        c_child(&mode, &dir);
    }
    let (_tmp, tmp_path) = tmp_dir(tempfile::tempdir().unwrap());
    let base = tmp_path.join("base");
    std::fs::create_dir_all(&base).unwrap();
    run_child(REV, "build-normal", &base, Some(25_000));
    assert_eq!(ibuf_root(&base), (0, 0));
    rust_buffer(&base, 25_000..45_000);
    let (level, n_recs) = ibuf_root(&base);
    assert!(level > 0 || n_recs > 0, "we left no ibuf records");

    let c_dir = tmp_path.join("c");
    let r_dir = tmp_path.join("rust");
    copy_dir(&base, &c_dir);
    copy_dir(&base, &r_dir);
    run_child(REV, "merge", &c_dir, None);
    let (n_merges, n_recs_merged) = rust_merge(&r_dir);
    assert_eq!(ibuf_root(&c_dir), (0, 0), "C's insert buffer is not empty");
    assert_eq!(ibuf_root(&r_dir), (0, 0), "our insert buffer is not empty");
    let (changed, failures) = compare(&base, &c_dir, &r_dir);
    println!(
        "ibuf zip reverse oracle: {n_recs_merged} records merged in \
         {n_merges} merges; {changed} pages changed by C's merge"
    );
    assert!(changed > 10, "{changed} pages changed");
    assert!(
        failures.is_empty(),
        "{} pages differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
