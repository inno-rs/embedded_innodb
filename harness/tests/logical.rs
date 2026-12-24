//! Databases compared by contents ([`harness::dump`]), not by bytes: the
//! same workload must give the same tables, rows and orders in every key
//! and page format ([`FORMATS`]), and a restart or crash recovery must
//! not change them. Needs no C library.
//!
//! ```sh
//! cargo test -p harness --test logical
//! ```

use harness::{
    Dump, Engine, InnodbEngine, ScanSpec, TrxLevel, dump::assert_same,
    formats::FORMATS, scenarios,
};
use innodb::api::ShutdownMode;

/// Set in the child processes: the file for the dump.
const OUT_ENV: &str = "LOGICAL_DUMP";

/// The workload, then a crash with an open transaction, crash recovery
/// and a normal restart, which must keep the contents.
fn workload() -> Dump {
    let dir = tempfile::tempdir().unwrap();
    let mut e = InnodbEngine::open(dir.path());
    scenarios::all(&mut e);
    scenarios::contents(&mut e, "test");
    let committed = e.dump();

    // Changes that the crash undoes, and that a dump does not see.
    const T: &str = "test/text_key";
    e.begin(TrxLevel::RepeatableRead).unwrap();
    let rows = e.scan(T, &ScanSpec::full(None)).unwrap();
    for (i, row) in rows.iter().enumerate() {
        let key = row[..2].to_vec();
        match i % 3 {
            0 => e.delete(T, &key).unwrap(),
            _ => {
                let v = rows[(i + 1) % rows.len()][2].clone();
                let new = vec![row[0].clone(), row[1].clone(), v];
                e.update(T, &key, &new).unwrap()
            }
        }
    }
    assert_same(
        ("committed", &committed),
        ("with an open transaction", &e.dump()),
    );
    e.shutdown(ShutdownMode::NoBufpoolFlush);

    let e = InnodbEngine::open(dir.path());
    assert_same(("committed", &committed), ("recovered", &e.dump()));
    e.shutdown(ShutdownMode::Normal);
    let e = InnodbEngine::open(dir.path());
    assert_same(("committed", &committed), ("restarted", &e.dump()));
    e.shutdown(ShutdownMode::Normal);
    committed
}

#[test]
fn every_format_has_the_same_contents() {
    if let Ok(out) = std::env::var(OUT_ENV) {
        std::fs::write(out, workload().to_string()).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dumps: Vec<Dump> = FORMATS
        .iter()
        .map(|f| {
            let out = dir.path().join(f.name);
            f.run_test(
                "every_format_has_the_same_contents",
                &[(OUT_ENV, out.to_str().unwrap())],
            );
            Dump::parse(&std::fs::read_to_string(out).unwrap())
        })
        .collect();
    assert!(!dumps[0].is_empty());
    for (f, d) in FORMATS.iter().zip(&dumps) {
        assert_same((FORMATS[0].name, &dumps[0]), (f.name, d));
    }
}
