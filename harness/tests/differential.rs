//! Differential tests that need no C library: the model against itself,
//! against deliberately buggy models (to prove the harness catches
//! divergence and shrinks it), the ported scenarios, and the (ignored)
//! comparison of `innodb::api` with the model.

use harness::{
    Bug, DbErr, Engine, InnodbEngine, ModelEngine, opgen, run_case,
    runner::report, scenarios,
};
use proptest::{
    prelude::*,
    test_runner::{Config, RngAlgorithm, TestError, TestRng, TestRunner},
};

const MAX_OPS: usize = 40;

proptest! {
    #![proptest_config(Config { failure_persistence: None, ..Config::default() })]

    /// The model against a second instance of itself: any difference is
    /// non-determinism in the model or the runner. Also checks the model's
    /// index invariants after every step.
    #[test]
    fn model_vs_model(case in opgen::case(MAX_OPS)) {
        let (mut a, mut b) = (ModelEngine::new(), ModelEngine::new());
        if let Err(d) = run_case(&case, &mut a, &mut b) {
            return Err(TestCaseError::fail(report(&d)));
        }
    }
}

/// Runs the differential property for `cases` deterministic cases against
/// a model with `bug` and returns the minimal failing case, if any.
fn find_bug(bug: Bug, cases: u32) -> Option<(opgen::Case, String)> {
    let config =
        Config { cases, failure_persistence: None, ..Config::default() };
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[7; 32]);
    let mut runner = TestRunner::new_with_rng(config, rng);
    let result = runner.run(&opgen::case(MAX_OPS), |case| {
        let (mut a, mut b) = (ModelEngine::new(), ModelEngine::with_bug(bug));
        run_case(&case, &mut a, &mut b)
            .map_err(|d| TestCaseError::fail(report(&d)))
    });
    match result {
        Ok(()) => None,
        Err(TestError::Fail(reason, case)) => Some((case, reason.to_string())),
        Err(e) => panic!("unexpected proptest error: {e}"),
    }
}

/// The bug must be found, and the shrunk case must diverge within
/// `max_ops` operations (operations after the divergence are irrelevant).
fn assert_caught(bug: Bug, max_ops: usize) {
    let (case, reason) = find_bug(bug, 2000)
        .unwrap_or_else(|| panic!("{bug:?} was not detected"));
    assert!(reason.contains("differential divergence"), "{reason}");
    let d = run_case(
        &case,
        &mut ModelEngine::new(),
        &mut ModelEngine::with_bug(bug),
    )
    .expect_err("shrunk case still diverges");
    assert!(
        d.ops_run <= max_ops,
        "{bug:?}: shrunk case needs {} ops:\n{d}",
        d.ops_run
    );
}

#[test]
fn harness_catches_unique_secondary_bug() {
    // Two inserts that collide on a unique secondary key (shrinking may
    // keep one update that produces the first key).
    assert_caught(Bug::IgnoreUniqueSecondary, 3);
}

#[test]
fn harness_catches_rollback_bug() {
    // Minimal: insert, rollback (then the final scan differs).
    assert_caught(Bug::RollbackKeepsInserts, 2);
}

#[test]
fn harness_catches_scan_bug() {
    // Minimal: two inserts and a scan (or just the final scan).
    assert_caught(Bug::ScanDropsLast, 3);
}

#[test]
fn divergence_report_is_readable() {
    let (_, reason) = find_bug(Bug::ScanDropsLast, 2000).expect("detected");
    assert!(reason.contains("A=model and B=model[ScanDropsLast]"), "{reason}");
    assert!(reason.contains("schema: test/t("), "{reason}");
    assert!(reason.contains("A: ") && reason.contains("B: "), "{reason}");
}

#[test]
fn scenarios_on_model() {
    scenarios::all(&mut ModelEngine::new());
}

#[test]
fn model_unique_secondary_allows_nulls() {
    use harness::{TableSchema, TrxLevel, Value};
    use innodb::api::{ColAttr, ColType, TblFmt};
    let mut s = TableSchema::new("test/u", TblFmt::Compact, 0).unwrap();
    s.add_col("k", ColType::Int, ColAttr::NOT_NULL, 0, 4).unwrap();
    s.add_col("v", ColType::Int, ColAttr::NONE, 0, 4).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("k", 0).unwrap();
        pk.set_clustered();
    }
    {
        let mut u = s.add_index("u").unwrap();
        u.add_col("v", 0).unwrap();
        u.set_unique();
    }
    let mut m = ModelEngine::new();
    m.create_table(&s).unwrap();
    m.begin(TrxLevel::RepeatableRead).unwrap();
    m.insert("test/u", &vec![Value::Int(1), Value::Null]).unwrap();
    m.insert("test/u", &vec![Value::Int(2), Value::Null]).unwrap();
    m.insert("test/u", &vec![Value::Int(3), Value::Int(5)]).unwrap();
    assert_eq!(
        m.insert("test/u", &vec![Value::Int(4), Value::Int(5)]),
        Err(DbErr::DuplicateKey)
    );
    assert_eq!(
        m.insert("test/u", &vec![Value::Null, Value::Int(6)]),
        Err(DbErr::DataMismatch)
    );
    assert_eq!(
        m.update(
            "test/u",
            &vec![Value::Int(1)],
            &vec![Value::Int(1), Value::Int(5)]
        ),
        Err(DbErr::DuplicateKey)
    );
    let got = m.get("test/u", Some("u"), &vec![Value::Null]).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(
        m.get("test/u", Some("nope"), &vec![]),
        Err(DbErr::TableNotFound)
    );
    m.check_invariants().unwrap();
}

/// Tracks the current state of `innodb::api`: it cannot start yet. When
/// this fails, the vertical slice has landed: un-ignore the two tests
/// below and delete this one.
#[test]
fn innodb_engine_reports_unsupported_until_vertical_slice() {
    let mut e = InnodbEngine::new();
    assert_eq!(e.startup_error(), Some(DbErr::Unsupported));
    let mut s =
        harness::TableSchema::new("test/t", innodb::api::TblFmt::Compact, 0)
            .unwrap();
    s.add_u32_col("c").unwrap();
    assert_eq!(e.create_table(&s), Err(DbErr::Unsupported));
}

proptest! {
    #![proptest_config(Config { failure_persistence: None, cases: 64, ..Config::default() })]

    /// Our engine against the model.
    #[test]
    #[ignore = "expected to fail: innodb::api::Engine::startup returns DB_UNSUPPORTED until the \
                L1-L8 vertical slice (boot, dictionary, row insert/select/update, trx/undo) lands; \
                see docs/compat/CONFORMANCE.md section 6"]
    fn innodb_vs_model(case in opgen::case(MAX_OPS)) {
        let (mut a, mut b) = (ModelEngine::new(), InnodbEngine::new());
        if let Err(d) = run_case(&case, &mut a, &mut b) {
            return Err(TestCaseError::fail(report(&d)));
        }
    }
}

#[test]
#[ignore = "expected to fail: innodb::api::Engine::startup returns DB_UNSUPPORTED until the \
            L1-L8 vertical slice lands; see docs/compat/CONFORMANCE.md section 6"]
fn scenarios_on_innodb() {
    scenarios::all(&mut InnodbEngine::new());
}
