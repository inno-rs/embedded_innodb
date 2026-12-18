//! Compile-and-link check of the original Embedded InnoDB 1.0.6 test
//! programs against our `innodb.h` and library. The programs are not run:
//! this test binary linking at all proves that every `ib_*` symbol they
//! reference exists with a compatible C declaration.

use innodb_capi_ctest::refprogs;

#[test]
fn reference_programs_link() {
    if cfg!(refprogs_missing) {
        eprintln!("oracle submodule missing: reference programs skipped");
        return;
    }
    let linked = refprogs::linked();
    for (name, addr) in &linked {
        assert_ne!(*addr, 0, "{name}");
        eprintln!("linked: {name}");
    }
    for (name, err) in refprogs::FAILED {
        eprintln!("did not compile: {name}: {err}");
    }
    // Only programs that need POSIX barriers (absent on macOS) may fail,
    // and only where the platform lacks them.
    for (name, err) in refprogs::FAILED {
        assert!(
            cfg!(target_os = "macos")
                && matches!(*name, "ib_deadlock" | "ib_perf1")
                && err.contains("pthread_barrier"),
            "{name} did not compile: {err}"
        );
    }
    assert_eq!(linked.len() + refprogs::FAILED.len(), 24);
}
