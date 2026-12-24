//! The model against the original Embedded InnoDB 1.0.6 C library. This
//! validates the model (and the harness) against the real thing, and our
//! engine (`innodb::api`) against it directly; it needs
//! `--features c-oracle` and the `oracle/` git submodule.
//!
//! Key format: our engine runs with every one ([`FORMATS`]), except where a
//! test is about the typed one ([`TYPED`]).
//!
//! ```sh
//! git submodule update --init oracle/innodb-c/embedded_innodb
//! cargo test -p harness --features c-oracle --test c_oracle
//! ```
#![cfg(feature = "c-oracle")]

use harness::{
    COracleEngine, InnodbEngine, ModelEngine,
    dump::assert_same,
    formats::{FORMATS, TYPED, rerun_in},
    opgen, run_case,
    runner::report,
    scenarios,
};
use proptest::{
    prelude::*,
    test_runner::{Config, TestRunner},
};

/// The C engine is process-global, so cases run one at a time (about
/// 2 ms each). Override the count with PROPTEST_CASES.
fn config() -> Config {
    let cases = std::env::var("PROPTEST_CASES").ok();
    Config {
        failure_persistence: None,
        cases: cases.and_then(|v| v.parse().ok()).unwrap_or(256),
        ..Config::default()
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn model_vs_c_oracle(case in opgen::case(30)) {
        let mut model = ModelEngine::new();
        let mut c = COracleEngine::new();
        if let Err(d) = run_case(&case, &mut model, &mut c) {
            return Err(TestCaseError::fail(report(&d)));
        }
    }
}

/// Our engine against the 1.0.6 C library, directly.
#[test]
fn innodb_vs_c_oracle() {
    if rerun_in(FORMATS, "innodb_vs_c_oracle") {
        return;
    }
    let result = TestRunner::new(config()).run(&opgen::case(30), |case| {
        let mut ours = InnodbEngine::new();
        let mut c = COracleEngine::new();
        run_case(&case, &mut ours, &mut c)
            .map_err(|d| TestCaseError::fail(report(&d)))?;
        assert_same(("ours", &ours.dump()), ("C", &c.dump("test")));
        Ok(())
    });
    result.unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn scenarios_on_c_oracle() {
    scenarios::all(&mut COracleEngine::new());
}

/// The same contents in both engines after the same operations, whatever
/// their pages look like.
#[test]
fn same_contents_as_c_oracle() {
    if rerun_in(FORMATS, "same_contents_as_c_oracle") {
        return;
    }
    let mut ours = InnodbEngine::new();
    let mut c = COracleEngine::new();
    scenarios::contents(&mut ours, "test");
    scenarios::contents(&mut c, "test");
    assert_same(("ours", &ours.dump()), ("C", &c.dump("test")));
}

#[test]
fn varbinary_padding_as_c_oracle() {
    if rerun_in(&[TYPED], "varbinary_padding_as_c_oracle") {
        return;
    }
    scenarios::varbinary_padding(&mut COracleEngine::new());
    scenarios::varbinary_padding(&mut InnodbEngine::new());
}
