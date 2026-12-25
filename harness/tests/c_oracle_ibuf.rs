//! The insert buffer against the 1.0.6 C library.
//!
//! The C engine (16 MiB buffer pool) fills two tables, COMPACT and
//! REDUNDANT, whose random secondary index keys do not fit in the pool.
//! Most of the secondary inserts go to the insert buffer. The engine then
//! shuts down with `IB_SHUTDOWN_NO_IBUFMERGE_PURGE`, which leaves the
//! ibuf records unmerged in `ibdata1`. Then, on two copies of those
//! files:
//!
//! - the C engine starts and shuts down normally, merging everything;
//! - our engine starts, our insert buffer parses the C records and merges
//!   them all (`Ibuf::shutdown_merge`), and the engine shuts down.
//!
//! Every page of the two tablespaces must then be byte-identical to C's
//! (the secondary index leaves the merge wrote and their bitmap page
//! included), except for the LSN and checksum fields and two page header
//! fields that depend on the order of the merges (see [`masked`]). Both
//! insert buffers must be empty.
//!
//! The secondary key column is nullable: for a NOT NULL string column of
//! a COMPACT table, 1.0.6 merges corrupt records, and we deliberately
//! differ there (see `ibuf0rec::dtype_new_read_for_order_and_null_size`).
//!
//! Each C session runs in a child process (this binary re-executed with
//! `IBUF_ORACLE_CHILD` set), because the C engine starts once per process.
//!
//! Key format: every one ([`FORMATS`]). The C engine created the indexes,
//! so they are typed, and must stay so whatever we create new indexes
//! with. The pages compared are theirs only.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_ibuf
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
/// How often the files are built. On a busy machine, the C library sometimes
/// merges nearly everything while it still inserts rows.
const BUILDS: usize = 5;
const TABLES: [(&str, TableFormat); 2] =
    [("t_comp", TableFormat::Compact), ("t_red", TableFormat::Redundant)];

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
/// the merge. `merge`: open the files and shut down normally.
fn c_child(mode: &str, dir: &Path) {
    let pool = std::env::var("IBUF_ORACLE_POOL_MB")
        .map(|v| v.parse::<u64>().unwrap())
        .unwrap_or(16)
        * 1024
        * 1024;
    if mode == "build" {
        build_database_files_with(
            dir,
            DATA_FILE_PATH,
            Shutdown::NoIbufMergePurge,
            pool,
            |o| {
                for (t, format) in TABLES {
                    let name = o.table_name(t);
                    let mut s = o.table_schema(&name, format, 0).unwrap();
                    s.add_col(
                        "id",
                        ColType::Int,
                        ColAttr::NOT_NULL | ColAttr::UNSIGNED,
                        4,
                    )
                    .unwrap();
                    // Nullable: 1.0.6 merges the entries of a NOT NULL
                    // string column of a COMPACT table into corrupt
                    // records (see `dtype_new_read_for_order_and_null_size`).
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

fn run_child(mode: &str, dir: &Path) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "ibuf_merge_matches_c_oracle",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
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

/// `base`, built by the C library, and `c`, a copy with everything merged by
/// it. Returns how many pages that merge has changed.
fn build_and_merge(base: &Path, c: &Path) -> usize {
    for dir in [base, c] {
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
    std::fs::create_dir_all(base).unwrap();
    run_child("build", base);
    if ibuf_root(base) == (0, 0) {
        return 0;
    }
    copy_dir(base, c);
    run_child("merge", c);
    let mut changed = 0;
    for (t, _) in TABLES {
        let file = format!("oracle/{t}.ibd");
        let before = std::fs::read(base.join(&file)).unwrap();
        let after = std::fs::read(c.join(&file)).unwrap();
        let pages = after.chunks(PAGE).zip(before.chunks(PAGE));
        changed += pages.filter(|(a, b)| masked(a) != masked(b)).count();
    }
    changed
}

/// Our engine on `dir`: the insert buffer merges everything.
fn rust_merge(dir: &Path) -> (u64, u64) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut cfg = Config::new();
        let home = format!("{}/", dir.display());
        cfg.set_text("data_home_dir", &home).unwrap();
        cfg.set_text("log_group_home_dir", &home).unwrap();
        cfg.set_text("data_file_path", DATA_FILE_PATH).unwrap();
        cfg.set_int("log_files_in_group", 2).unwrap();
        cfg.set_int("log_file_size", 4 * 1024 * 1024).unwrap();
        cfg.set_int("buffer_pool_size", 16 * 1024 * 1024).unwrap();
        let e = ib::Engine::startup(cfg, Some("Barracuda")).await.unwrap();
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
        assert!(!ibuf.data().empty, "C left no ibuf records");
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
fn masked(p: &[u8]) -> Vec<u8> {
    let mut v = p.to_vec();
    v[0..4].fill(0); // FIL_PAGE_SPACE_OR_CHKSUM
    v[16..24].fill(0); // FIL_PAGE_LSN
    v[26..34].fill(0); // FIL_PAGE_FILE_FLUSH_LSN
    v[PAGE - 8..].fill(0); // FIL_PAGE_END_LSN_OLD_CHKSUM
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

#[test]
fn ibuf_merge_matches_c_oracle() {
    if rerun_in(FORMATS, "ibuf_merge_matches_c_oracle") {
        return;
    }
    if let Ok(mode) = std::env::var("IBUF_ORACLE_CHILD") {
        let dir = PathBuf::from(std::env::var("IBUF_ORACLE_DIR").unwrap());
        c_child(&mode, &dir);
    }
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = if std::env::var_os("IBUF_ORACLE_KEEP_DIR").is_some() {
        let p = tmp.keep();
        println!("IBUF_ORACLE_DIR={}", p.display());
        p
    } else {
        tmp.path().to_owned()
    };
    let base = tmp_path.join("base");
    let c_dir = tmp_path.join("c");
    let r_dir = tmp_path.join("rust");
    let mut changed = 0;
    for build in 1..=BUILDS {
        changed = build_and_merge(&base, &c_dir);
        if changed > 10 {
            break;
        }
        println!("build {build}: {changed} pages changed by C's merge");
    }
    assert!(changed > 10, "{changed} pages changed in the last build");
    copy_dir(&base, &r_dir);
    let (n_merges, n_recs_merged) = rust_merge(&r_dir);
    assert!(n_recs_merged > 0);
    assert_eq!(ibuf_root(&c_dir), (0, 0), "C's insert buffer is not empty");
    assert_eq!(ibuf_root(&r_dir), (0, 0), "our insert buffer is not empty");

    let mut failures = vec![];
    for (t, _) in TABLES {
        let file = format!("oracle/{t}.ibd");
        let c = std::fs::read(c_dir.join(&file)).unwrap();
        let r = std::fs::read(r_dir.join(&file)).unwrap();
        if c.len() != r.len() {
            failures.push(format!("{t}: {} vs {} bytes", c.len(), r.len()));
            continue;
        }
        for (no, (cp, rp)) in c.chunks(PAGE).zip(r.chunks(PAGE)).enumerate() {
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
    println!(
        "ibuf oracle: {n_recs_merged} records merged in {n_merges} merges; \
         {changed} pages changed by C's merge"
    );
    assert!(
        failures.is_empty(),
        "{} pages differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
