//! Behavioural ports of the 24 original Embedded InnoDB 1.0.6 test
//! programs to the harness [`Engine`] / [`SharedEngine`] traits, each run
//! on the reference model, on the original C library (feature `c-oracle`)
//! and on `innodb::api`. Re-implemented from docs/compat/CONFORMANCE.md;
//! no C is copied. The unchanged C programs themselves are run and
//! compared by `capi/ctest/tests/original_programs.rs` (the native
//! runner).
//!
//! ```sh
//! cargo test -p harness --test conformance                       # model
//! cargo test -p harness --features c-oracle --test conformance   # + C library
//! ```
//!
//! | Program | Port | Engines |
//! |---|---|---|
//! | `ib_test1`, `ib_cursor` | `harness::scenarios` | model, C, ours |
//! | `ib_search`, `ib_update`, `ib_types`, `ib_test3`, `ib_index`, `ib_test2`, `ib_test5`, `ib_drop`, `ib_ddl`, `ib_dict`, `ib_zip`, `ib_tablename` | module of the same name | model, C, ours |
//! | `ib_compressed` | `ib_compressed` | C, ours (the model's schema builder has no COMPRESSED) |
//! | `ib_deadlock`, `ib_mt_drv`, `ib_mt_stress` | module of the same name, concurrent | C, ours (the model has one connection) |
//! | `ib_perf1` | `ib_perf1` | one worker: model, C, ours; three concurrent workers: C, ours |
//! | `ib_cfg` | `src/api/api0_tests.rs` (`innodb::api::Config`) | ours; C vs ours by the native runner |
//! | `ib_shutdown`, `ib_logger`, `ib_status`, `ib_recover` | not ported: process lifecycle (repeated init/shutdown, logger, status counters, crash + restart) is outside the `Engine` trait | native runner |
//!
//! Runs on `innodb::api` are `#[ignore]`d until our engine can start
//! (`innodb_engine_cannot_start_yet` fails when it can, as a reminder to
//! un-ignore them), except `ib_tablename`, which needs no startup.

mod common;
mod ib_compressed;
mod ib_ddl;
mod ib_deadlock;
mod ib_dict;
mod ib_drop;
mod ib_index;
mod ib_mt_drv;
mod ib_mt_stress;
mod ib_perf1;
mod ib_search;
mod ib_tablename;
mod ib_test2;
mod ib_test3;
mod ib_test5;
mod ib_types;
mod ib_update;
mod ib_zip;

#[cfg(feature = "c-oracle")]
use harness::{COracleEngine, COracleShared};
use harness::{DbErr, Engine, InnodbEngine, ModelEngine, scenarios};

fn ib_test1(e: &mut dyn Engine) {
    scenarios::ib_test1(e);
}

fn ib_cursor(e: &mut dyn Engine) {
    scenarios::ib_cursor_search_modes(e);
}

/// Until-integration reason for the runs on our engine.
macro_rules! until_integration {
    () => {
        "until integration: innodb::api::Engine::startup returns DB_UNSUPPORTED \
         (innodb_engine_cannot_start_yet tracks it)"
    };
}

/// Tests of a single-connection port: `model`, `c-oracle` and `innodb`
/// (ignored) variants.
macro_rules! single {
    ($run:path => $model:ident, $c:ident, $ours:ident) => {
        #[test]
        fn $model() {
            $run(&mut ModelEngine::new());
        }
        single!($run => $c, $ours);
    };
    ($run:path => $c:ident, $ours:ident) => {
        #[cfg(feature = "c-oracle")]
        #[test]
        fn $c() {
            $run(&mut COracleEngine::new());
        }
        #[test]
        #[ignore = until_integration!()]
        fn $ours() {
            $run(&mut InnodbEngine::new());
        }
    };
}

/// Tests of a concurrent port: `c-oracle` and `innodb` (ignored).
macro_rules! shared {
    ($run:path => $c:ident, $ours:ident) => {
        #[cfg(feature = "c-oracle")]
        #[test]
        fn $c() {
            $run(&COracleShared::new());
        }
        #[test]
        #[ignore = until_integration!()]
        fn $ours() {
            $run(&common::InnodbShared);
        }
    };
}

single!(ib_test1 => ib_test1_on_model, ib_test1_on_c_oracle, ib_test1_on_innodb);
single!(ib_cursor => ib_cursor_on_model, ib_cursor_on_c_oracle, ib_cursor_on_innodb);
single!(ib_search::run => ib_search_on_model, ib_search_on_c_oracle, ib_search_on_innodb);
single!(ib_update::run => ib_update_on_model, ib_update_on_c_oracle, ib_update_on_innodb);
single!(ib_types::run => ib_types_on_model, ib_types_on_c_oracle, ib_types_on_innodb);
single!(ib_test3::run => ib_test3_on_model, ib_test3_on_c_oracle, ib_test3_on_innodb);
single!(ib_index::run => ib_index_on_model, ib_index_on_c_oracle, ib_index_on_innodb);
single!(ib_test2::run => ib_test2_on_model, ib_test2_on_c_oracle, ib_test2_on_innodb);
single!(ib_test5::run => ib_test5_on_model, ib_test5_on_c_oracle, ib_test5_on_innodb);
single!(ib_drop::run => ib_drop_on_model, ib_drop_on_c_oracle, ib_drop_on_innodb);
single!(ib_ddl::run => ib_ddl_on_model, ib_ddl_on_c_oracle, ib_ddl_on_innodb);
single!(ib_dict::run => ib_dict_on_model, ib_dict_on_c_oracle, ib_dict_on_innodb);
single!(ib_zip::run => ib_zip_on_model, ib_zip_on_c_oracle, ib_zip_on_innodb);
single!(ib_compressed::run => ib_compressed_on_c_oracle, ib_compressed_on_innodb);
single!(ib_perf1::run => ib_perf1_on_model, ib_perf1_on_c_oracle, ib_perf1_on_innodb);
shared!(ib_perf1::run_shared => ib_perf1_threads_on_c_oracle, ib_perf1_threads_on_innodb);
shared!(ib_deadlock::run => ib_deadlock_on_c_oracle, ib_deadlock_on_innodb);
shared!(ib_mt_drv::run => ib_mt_drv_on_c_oracle, ib_mt_drv_on_innodb);
shared!(ib_mt_stress::run => ib_mt_stress_on_c_oracle, ib_mt_stress_on_innodb);

#[test]
fn ib_tablename_on_model() {
    ib_tablename::run(&mut ModelEngine::new());
}

#[cfg(feature = "c-oracle")]
#[test]
fn ib_tablename_on_c_oracle() {
    ib_tablename::run(&mut COracleEngine::new());
}

/// Name validation needs no startup, so this runs on our engine today.
#[test]
fn ib_tablename_on_innodb() {
    ib_tablename::run(&mut InnodbEngine::new());
}

/// Tracks the state of `innodb::api`: it cannot start yet. When this
/// fails, our engine starts: remove the `#[ignore]` from every
/// `*_on_innodb` test in this file (the `until_integration!` reason) and
/// delete this test.
#[test]
fn innodb_engine_cannot_start_yet() {
    assert_eq!(
        InnodbEngine::new().startup_error(),
        Some(DbErr::Unsupported),
        "innodb::api can start now: un-ignore the *_on_innodb tests in \
         harness/tests/conformance/main.rs and delete this test"
    );
}
