//! Files of the 1.0.6 C engine, opened by our engine and compared by
//! contents ([`harness::dump`]): the C engine (a child process) fills
//! tables with every column type, dumps them and shuts down without purge;
//! our engine must read the same. It then makes the same tables next to
//! them, and both sets must survive a restart.
//!
//! Key format: every one ([`FORMATS`]). The tables of the C engine are
//! typed, ours are in the format under test.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_contents
//! ```
#![cfg(feature = "c-oracle")]

use std::{path::Path, process::Command};

use harness::{
    COracleEngine, Dump, Engine, InnodbEngine,
    dump::assert_same,
    formats::{FORMATS, rerun_in},
    scenarios,
};
use innodb::api::ShutdownMode;

/// Set in the child process: the file for the dump.
const OUT_ENV: &str = "CONTENTS_ORACLE_DUMP";

/// Entry point of the child process; a no-op in a normal test run.
#[test]
fn child() {
    let Ok(out) = std::env::var(OUT_ENV) else { return };
    let mut c = COracleEngine::new();
    // Unlike the session's own database, this one is kept.
    c.create_database("c").unwrap();
    scenarios::contents(&mut c, "c");
    std::fs::write(out, c.dump("c").to_string()).unwrap();
}

/// The tables of database `db`, under the name `c`.
fn database(d: &Dump, db: &str) -> Dump {
    let prefix = format!("{db}/");
    let text = d.to_string();
    let lines = text.lines().filter_map(|l| l.strip_prefix(&prefix));
    Dump::parse(&lines.map(|l| format!("c/{l}\n")).collect::<String>())
}

/// The database the C engine made in `dir`.
fn c_database(dir: &Path) -> String {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap());
    let mut names = entries.map(|e| e.file_name().into_string().unwrap());
    names.find(|n| n.ends_with("_c")).expect("C database")
}

#[test]
fn our_engine_reads_c_files_and_adds_tables() {
    if rerun_in(FORMATS, "our_engine_reads_c_files_and_adds_tables") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (dir, out) = (tmp.path().join("data"), tmp.path().join("dump"));
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(OUT_ENV, &out)
        .env(innodb_oracle::DATA_DIR_ENV, &dir)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "the C engine: {}",
        String::from_utf8_lossy(&child.stderr)
    );
    let c = Dump::parse(&std::fs::read_to_string(&out).unwrap());
    assert!(!c.is_empty());

    let db = c_database(&dir);
    let mut e = InnodbEngine::open(&dir);
    assert_same(("C", &c), ("our engine", &database(&e.dump(), &db)));
    scenarios::contents(&mut e, "test");
    let both = e.dump();
    assert_same(("C", &c), ("C tables", &database(&both, &db)));
    assert_same(("C", &c), ("our tables", &database(&both, "test")));
    e.shutdown(ShutdownMode::Normal);
    let e = InnodbEngine::open(&dir);
    assert_same(("before", &both), ("after a restart", &e.dump()));
    e.shutdown(ShutdownMode::Normal);
}
