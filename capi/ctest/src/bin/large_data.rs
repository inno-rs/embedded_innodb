//! Runs one case of the comparison with data that is larger than the buffer
//! pool (`c/large_data.c`) against our C ABI: `large_data DIR/ CASE ...`.

use std::{
    ffi::{CString, c_char, c_int},
    os::unix::ffi::OsStrExt,
};

// Linked for the C objects and the `ib_*` symbols they call.
use innodb_capi_ctest as _;

unsafe extern "C" {
    fn large_data_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
}

fn main() {
    let args: Vec<CString> = std::env::args_os()
        .map(|a| CString::new(a.as_bytes()).expect("argument without NUL"))
        .collect();
    let mut argv: Vec<*mut c_char> =
        args.iter().map(|a| a.as_ptr().cast_mut()).collect();
    argv.push(std::ptr::null_mut());
    // SAFETY: argv is a NULL-terminated array of NUL-terminated strings
    // that outlive the call, as a C `main` expects.
    let rc =
        unsafe { large_data_main(args.len() as c_int, argv.as_mut_ptr()) };
    // `exit` so that C stdio buffers are flushed.
    std::process::exit(rc)
}
