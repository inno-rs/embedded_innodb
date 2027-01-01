//! Behavioural ports of the 24 original Embedded InnoDB 1.0.6 test
//! programs to the harness [`Engine`] / [`SharedEngine`] traits, each run
//! on the reference model, on the original C library (feature `c-oracle`)
//! and on `innodb::api`. Re-implemented from docs/compat/CONFORMANCE.md;
//! no C is copied. The unchanged C programs themselves are run and
//! compared by `capi/ctest/tests/original_programs.rs` (the native
//! runner). `innodb::api` runs with every key format ([`FORMATS`]).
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
//! | none | `gap_after_split`: a lock of 1.0.6 that a page split hands on | C, ours |
//! | `ib_cfg` | `src/api/api0_tests.rs` (`innodb::api::Config`) | ours; C vs ours by the native runner |
//! | `ib_shutdown`, `ib_logger`, `ib_status`, `ib_recover` | not ported: process lifecycle (repeated init/shutdown, logger, status counters, crash + restart) is outside the `Engine` trait | native runner |
//!
//! Every port also runs on `innodb::api`. For `ib_compressed` and `ib_zip`
//! this shows that it refuses to create a compressed table.

mod common;
mod gap_after_split;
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
use harness::{
    Engine, InnodbEngine, ModelEngine,
    formats::{FORMATS, rerun_in},
    scenarios,
};

fn ib_test1(e: &mut dyn Engine) {
    scenarios::ib_test1(e);
}

fn ib_cursor(e: &mut dyn Engine) {
    scenarios::ib_cursor_search_modes(e);
}

/// Tests of a single-connection port: `model`, `c-oracle` and `innodb`
/// variants.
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
        fn $ours() {
            if !rerun_in(FORMATS, stringify!($ours)) {
                $run(&mut InnodbEngine::new());
            }
        }
    };
}

/// Tests of a concurrent port: `c-oracle` and `innodb`, with a time limit.
macro_rules! shared {
    ($run:path => $c:ident, $ours:ident) => {
        shared!($run, $run => $c, $ours);
    };
    ($run:path, $run_ours:path => $c:ident, $ours:ident) => {
        #[cfg(feature = "c-oracle")]
        #[test]
        fn $c() {
            common::time_limited(stringify!($c), || {
                $run(&COracleShared::new())
            });
        }
        #[test]
        fn $ours() {
            if !rerun_in(FORMATS, stringify!($ours)) {
                common::time_limited(stringify!($ours), || {
                    $run_ours(&harness::InnodbShared::new())
                });
            }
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
#[cfg(feature = "c-oracle")]
#[test]
fn ib_compressed_on_c_oracle() {
    ib_compressed::run(&mut COracleEngine::new());
}

/// Our engine works with the compressed tables of a 1.0.6 database, but by
/// decision it doesn't create new ones.
#[test]
fn ib_compressed_on_innodb() {
    if !rerun_in(FORMATS, "ib_compressed_on_innodb") {
        ib_compressed::run_refused(&mut InnodbEngine::new());
    }
}
single!(ib_perf1::run => ib_perf1_on_model, ib_perf1_on_c_oracle, ib_perf1_on_innodb);
shared!(ib_perf1::run_shared => ib_perf1_threads_on_c_oracle, ib_perf1_threads_on_innodb);
shared!(ib_deadlock::run => ib_deadlock_on_c_oracle, ib_deadlock_on_innodb);
shared!(ib_mt_drv::run => ib_mt_drv_on_c_oracle, ib_mt_drv_on_innodb);
shared!(ib_mt_stress::run => ib_mt_stress_on_c_oracle, ib_mt_stress_on_innodb);
shared!(gap_after_split::run, gap_after_split::run_on_innodb => gap_after_split_on_c_oracle, gap_after_split_on_innodb);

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
