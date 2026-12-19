//! Runs the C smoke test `c/smoke.c` against the C ABI.

#[test]
fn c_smoke_test_passes() {
    let dir = tempfile::tempdir().unwrap();
    let home =
        std::ffi::CString::new(format!("{}/", dir.path().display())).unwrap();
    // SAFETY: the C test only uses the public API on its own data and
    // files in `dir`.
    let failed_line =
        unsafe { innodb_capi_ctest::capi_c_smoke(home.as_ptr()) };
    assert_eq!(
        failed_line, 0,
        "c/smoke.c: check on line {failed_line} failed"
    );
}
