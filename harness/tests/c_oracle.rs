//! The model against the original Embedded InnoDB 1.0.6 C library. This
//! validates the model (and the harness) against the real thing, and our
//! engine (`innodb::api`) against it directly; it needs
//! `--features c-oracle` and the `oracle/` git submodule.
//!
//! ```sh
//! git submodule update --init oracle/innodb-c/embedded_innodb
//! cargo test -p harness --features c-oracle --test c_oracle
//! ```
#![cfg(feature = "c-oracle")]

use harness::{
    COracleEngine, InnodbEngine, ModelEngine, opgen, run_case, runner::report,
    scenarios,
};
use proptest::{prelude::*, test_runner::Config};

proptest! {
    // The C engine is process-global, so cases run one at a time (about
    // 2 ms each). Override the count with PROPTEST_CASES.
    #![proptest_config(Config {
        failure_persistence: None,
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(256),
        ..Config::default()
    })]

    #[test]
    fn model_vs_c_oracle(case in opgen::case(30)) {
        let mut model = ModelEngine::new();
        let mut c = COracleEngine::new();
        if let Err(d) = run_case(&case, &mut model, &mut c) {
            return Err(TestCaseError::fail(report(&d)));
        }
    }

    /// Our engine against the 1.0.6 C library, directly.
    #[test]
    fn innodb_vs_c_oracle(case in opgen::case(30)) {
        let mut ours = InnodbEngine::new();
        let mut c = COracleEngine::new();
        if let Err(d) = run_case(&case, &mut ours, &mut c) {
            return Err(TestCaseError::fail(report(&d)));
        }
    }
}

#[test]
fn scenarios_on_c_oracle() {
    scenarios::all(&mut COracleEngine::new());
}
