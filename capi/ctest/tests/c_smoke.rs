//! Runs the C smoke test `c/smoke.c` against the C ABI.

#[test]
fn c_smoke_test_passes() {
    // SAFETY: the C test only uses the public API on its own data.
    let failed_line = unsafe { innodb_capi_ctest::capi_c_smoke() };
    assert_eq!(
        failed_line, 0,
        "c/smoke.c: check on line {failed_line} failed"
    );
}
