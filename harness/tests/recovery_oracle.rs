//! Crash-recovery cross-check against the original Embedded InnoDB 1.0.6
//! C library.
//!
//! 1. A child process runs a workload on the C engine (committed inserts,
//!    updates and deletes on a COMPACT and a REDUNDANT table, then an
//!    uncommitted transaction) and aborts without shutting down.
//! 2. The crashed files are copied twice. The Rust recovery
//!    (`innodb::log::log0recovery`) recovers copy A. The C engine recovers
//!    copy B in another child process, dumps the tables and shuts down.
//! 3. Every page whose LSN is the same in A and B must be byte-identical
//!    (the C engine's later work only raises page LSNs), and no page of A
//!    may be newer than in B. Every page of A must pass the checksum test.
//! 4. The C engine then starts on the Rust-recovered copy A, which it must
//!    accept, and its dump of the tables must equal the dump from B.
//!
//! Key format: typed ([`TYPED`]) only, because pages are compared byte
//! for byte and the C engine opens the files we recovered.
//!
//! Needs `--features c-oracle` and the `oracle/` git submodule:
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test recovery_oracle -- --nocapture
//! ```
#![cfg(feature = "c-oracle")]

use std::{
    collections::BTreeMap,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
};

use harness::formats::{TYPED, rerun_in};
use innodb::log::{
    log0recovery::{
        LogFiles, RecoveryConfig, recv_recovery_from_checkpoint_start,
    },
    log0store::{FilePageStore, PageStore, page_is_corrupted},
};
use innodb_oracle::{
    ColAttr, ColType, Cursor, IbErr, Oracle, TableFormat, TrxLevel,
};

const ROLE_ENV: &str = "RECOVERY_ORACLE_ROLE";
const DB_ENV: &str = "RECOVERY_ORACLE_DB";
const PAGE: usize = 16384;
/// The oracle's log configuration (oracle/innodb-oracle/src/lib.rs).
const LOG_BUFFER_SIZE: usize = 384 * 1024;
const N_ROWS: u32 = 4000;

const TABLES: [(&str, TableFormat); 2] = [
    ("t_compact", TableFormat::Compact),
    ("t_redundant", TableFormat::Redundant),
];

fn value(id: u32, round: u32) -> Vec<u8> {
    let len =
        (id.wrapping_mul(2654435761).wrapping_add(round * 97) % 280) as usize;
    (0..len)
        .map(|i| b'a' + ((id as usize + i + round as usize) % 26) as u8)
        .collect()
}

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

fn insert(crsr: &Cursor<'_>, id: u32, v: &[u8]) {
    let mut tpl = crsr.clust_read_tuple();
    tpl.write_u32(0, id).unwrap();
    tpl.set_bytes(1, v).unwrap();
    crsr.insert_row(&tpl).unwrap();
}

/// Position on `id`; `true` if found.
fn seek(crsr: &Cursor<'_>, id: u32) -> bool {
    let mut key = crsr.clust_search_tuple();
    key.write_u32(0, id).unwrap();
    matches!(crsr.moveto(&key, innodb_oracle::SearchMode::Ge), Ok(0))
}

/// The child that crashes: the workload, then `abort()`.
fn crash_workload() {
    let o = Oracle::acquire();
    println!("DB={}", o.db());
    for (t, format) in TABLES {
        create_table(&o, &o.table_name(t), format);
    }
    for (t, _) in TABLES {
        let name = o.table_name(t);
        // Committed inserts in batches.
        for batch in (0..N_ROWS).step_by(200) {
            let trx = o.begin(TrxLevel::RepeatableRead);
            {
                let crsr = trx.open_table(&name).unwrap();
                crsr.lock(innodb_oracle::LockMode::IntentionExclusive)
                    .unwrap();
                for id in batch..batch + 200 {
                    insert(&crsr, id * 7 % N_ROWS, &value(id * 7 % N_ROWS, 0));
                }
            }
            trx.commit().unwrap();
        }
        // Committed updates (size changes) and deletes.
        let trx = o.begin(TrxLevel::RepeatableRead);
        {
            let crsr = trx.open_table(&name).unwrap();
            crsr.lock(innodb_oracle::LockMode::IntentionExclusive).unwrap();
            crsr.set_lock_mode(innodb_oracle::LockMode::Exclusive).unwrap();
            for id in (0..N_ROWS).step_by(3) {
                assert!(seek(&crsr, id));
                let mut old = crsr.clust_read_tuple();
                crsr.read_row(&mut old).unwrap();
                // A fresh tuple, as harness::c_oracle does (ib_tuple_copy
                // followed by ib_col_set_value with a longer value
                // corrupts the C heap).
                let mut new = crsr.clust_read_tuple();
                new.write_u32(0, id).unwrap();
                new.set_bytes(1, &value(id, 1)).unwrap();
                crsr.update_row(&old, &new).unwrap();
            }
            for id in (1..N_ROWS).step_by(5) {
                assert!(seek(&crsr, id));
                crsr.delete_row().unwrap();
            }
        }
        trx.commit().unwrap();
    }
    // An uncommitted transaction: rolled back by the engine at restart.
    let trx = o.begin(TrxLevel::RepeatableRead);
    {
        let crsr = trx.open_table(&o.table_name(TABLES[0].0)).unwrap();
        crsr.lock(innodb_oracle::LockMode::IntentionExclusive).unwrap();
        for id in N_ROWS..N_ROWS + 300 {
            insert(&crsr, id, &value(id, 2));
        }
    }
    // Make the uncommitted changes reach the log files too.
    let commit = o.begin(TrxLevel::RepeatableRead);
    commit.commit().unwrap();
    println!("READY");
    std::io::stdout().flush().unwrap();
    std::mem::forget(trx);
    std::mem::forget(o);
    std::process::abort();
}

/// The child that recovers with the C engine and dumps the tables.
fn dump_tables() {
    let db = std::env::var(DB_ENV).unwrap();
    let o = Oracle::acquire();
    for (t, _) in TABLES {
        let name = format!("{db}/{t}");
        // A consistent read right after crash recovery sees no rows of the
        // 1.0.6 engine here (the recovered rows' trx ids are above its
        // first read view); read the latest versions instead and leave out
        // the uncommitted rows that the background rollback is removing.
        let trx = o.begin(TrxLevel::ReadUncommitted);
        {
            let crsr = trx.open_table(&name).unwrap();
            let mut tpl = crsr.clust_read_tuple();
            match crsr.first() {
                Ok(()) => loop {
                    match crsr.read_row(&mut tpl) {
                        Ok(()) => {}
                        Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => {
                            break;
                        }
                        Err(e) => panic!("read_row: {e}"),
                    }
                    let id = tpl.read_u32(0).unwrap();
                    let v = tpl.get_bytes(1).unwrap_or_default();
                    if id < N_ROWS {
                        println!(
                            "ROW {t} {id} {}",
                            String::from_utf8(v).unwrap()
                        );
                    }
                    match crsr.next() {
                        Ok(()) => {}
                        Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => {
                            break;
                        }
                        Err(e) => panic!("next: {e}"),
                    }
                    tpl.clear();
                },
                Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => {}
                Err(e) => panic!("first: {e}"),
            }
        }
        trx.commit().unwrap();
    }
    println!("DUMPED");
}

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child() {
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("crash") => crash_workload(),
        Ok("dump") => dump_tables(),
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
    if role == "crash" && !stdout.contains("READY") {
        panic!(
            "crash child did not reach the crash point:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    if role == "dump" {
        assert!(
            out.status.success() && stdout.contains("DUMPED"),
            "dump child failed: {}\n{}",
            stdout,
            String::from_utf8_lossy(&out.stderr)
        );
    }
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

fn rows(dump: &str) -> Vec<&str> {
    dump.lines().filter_map(|l| l.find("ROW ").map(|i| &l[i..])).collect()
}

/// space id -> pages, read from the files of a data directory.
fn read_pages(dir: &Path) -> BTreeMap<u32, Vec<Vec<u8>>> {
    let mut spaces = BTreeMap::new();
    spaces.insert(0, chunks(&std::fs::read(dir.join("ibdata1")).unwrap()));
    for db in std::fs::read_dir(dir).unwrap() {
        let db = db.unwrap().path();
        if !db.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(&db).unwrap() {
            let path = f.unwrap().path();
            if path.extension().is_some_and(|e| e == "ibd") {
                let pages = chunks(&std::fs::read(&path).unwrap());
                let space =
                    u32::from_be_bytes(pages[0][38..42].try_into().unwrap());
                spaces.insert(space, pages);
            }
        }
    }
    spaces
}

fn chunks(bytes: &[u8]) -> Vec<Vec<u8>> {
    bytes.as_chunks::<PAGE>().0.iter().map(|p| p.to_vec()).collect()
}

fn page_lsn(p: &[u8]) -> u64 {
    u64::from_be_bytes(p[16..24].try_into().unwrap())
}

async fn rust_recover(
    dir: &Path,
) -> innodb::log::log0recovery::RecoveryReport {
    let store =
        FilePageStore::open_dir_default(dir, &["ibdata1"]).await.unwrap();
    let (min, max) = store.system_flushed_lsn_range().await.unwrap();
    let files = LogFiles::open_in_dir(dir, 2).await.unwrap();
    let mut cfg = RecoveryConfig::new(LOG_BUFFER_SIZE, max);
    cfg.min_flushed_lsn = min;
    let recovery = recv_recovery_from_checkpoint_start(files, &store, &cfg)
        .await
        .unwrap();
    let (_log, report) = recovery.finish(&store).await.unwrap();
    assert!(store.space_exists(0));
    report
}

#[test]
fn c_crash_recovers_to_the_same_pages_in_rust() {
    if rerun_in(&[TYPED], "c_crash_recovers_to_the_same_pages_in_rust") {
        return;
    }
    if std::env::var_os(ROLE_ENV).is_some() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let crashed: PathBuf = root.path().join("crashed");
    let out = run_child("crash", &crashed, None);
    assert!(
        out.contains("READY"),
        "crash child did not reach the crash point:\n{out}"
    );
    let db = out
        .lines()
        .find_map(|l| l.split_once("DB=").map(|(_, db)| db.trim()))
        .expect("database name")
        .to_owned();

    let a = root.path().join("rust");
    let b = root.path().join("c");
    copy_dir(&crashed, &a);
    copy_dir(&crashed, &b);

    // Rust recovery on A.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let report = rt.block_on(rust_recover(&a));
    println!("rust recovery: {report:?}");
    assert!(report.needed_recovery);
    assert!(!report.found_corrupt_log);
    assert!(report.n_pages_applied > 0);

    // C recovery on B, then a clean shutdown.
    let dump_b = run_child("dump", &b, Some(&db));

    let before = read_pages(&crashed);
    let pages_a = read_pages(&a);
    let pages_b = read_pages(&b);
    let (mut compared, mut recovered_compared, mut newer_in_c) = (0, 0, 0);
    for (space, a_pages) in &pages_a {
        let b_pages = &pages_b[space];
        for (n, pa) in a_pages.iter().enumerate() {
            assert!(
                !page_is_corrupted(pa, true),
                "space {space} page {n} is corrupt after Rust recovery"
            );
            // The doublewrite buffer holds whatever was flushed last.
            if *space == 0 && (64..192).contains(&n) {
                continue;
            }
            let Some(pb) = b_pages.get(n) else { continue };
            let (la, lb) = (page_lsn(pa), page_lsn(pb));
            assert!(
                la <= lb,
                "space {space} page {n}: Rust lsn {la} > C lsn {lb}"
            );
            if la != lb {
                newer_in_c += 1;
                continue;
            }
            let (mut pa, mut pb) = (pa.clone(), pb.clone());
            if n == 0 {
                // FIL_PAGE_FILE_FLUSH_LSN is written at shutdown.
                pa[26..34].fill(0);
                pb[26..34].fill(0);
            }
            if pa != pb {
                let first = pa.iter().zip(&pb).position(|(x, y)| x != y);
                panic!(
                    "space {space} page {n} (lsn {la}) differs at byte {first:?}"
                );
            }
            compared += 1;
            if before.get(space).and_then(|p| p.get(n)) != Some(&a_pages[n]) {
                recovered_compared += 1;
            }
        }
    }
    println!(
        "pages compared: {compared} ({recovered_compared} changed by recovery); \
         {newer_in_c} changed again by the C engine after recovery"
    );
    assert!(recovered_compared > 0);

    // The C engine accepts the Rust-recovered files and sees the same rows.
    let dump_a = run_child("dump", &a, Some(&db));
    let (ra, rb) = (rows(&dump_a), rows(&dump_b));
    assert!(!rb.is_empty(), "no rows dumped:\n{dump_b}");
    assert_eq!(ra, rb);
    // Committed rows only: the uncommitted inserts were rolled back.
    let expected = 2 * (N_ROWS - N_ROWS.div_ceil(5)) as usize;
    assert_eq!(rb.len(), expected);
}
