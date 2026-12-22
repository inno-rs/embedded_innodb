//! Runs the TPC-C C driver (`c/tpcc.c`) against our C ABI.
//!
//! ```text
//! cargo run --release -p innodb-capi-ctest --bin tpcc -- [driver args]
//! ```
//!
//! Data and log files go to `$WL_DATA_DIR` if set, otherwise a fresh,
//! uniquely named directory under the system temp directory (printed on
//! start, left in place for inspection). Driver tunables are read from the
//! environment; see `c/workload.h` and `c/tpcc.c`.

use std::{
    ffi::{CString, c_char, c_int},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("WL_DATA_DIR") {
        return PathBuf::from(d);
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    std::env::temp_dir()
        .join(format!("innodb-tpcc-{}-{millis}", std::process::id()))
}

fn main() -> ExitCode {
    let dir = data_dir();
    std::fs::create_dir_all(&dir).expect("create data dir");
    println!("[tpcc] data dir: {}", dir.display());
    let home = CString::new(format!("{}/", dir.display())).unwrap();

    let args: Vec<CString> = std::env::args_os()
        .map(|a| CString::new(a.as_bytes()).expect("argument without NUL"))
        .collect();
    let mut argv: Vec<*mut c_char> =
        args.iter().map(|a| a.as_ptr().cast_mut()).collect();
    argv.push(std::ptr::null_mut());

    // SAFETY: `home` and `argv` (a NULL-terminated array of NUL-terminated
    // strings) outlive the call; the driver uses only the public C API and
    // writes under `dir`.
    let rc = unsafe {
        innodb_capi_ctest::tpcc_run(
            home.as_ptr(),
            args.len() as c_int,
            argv.as_mut_ptr(),
        )
    };
    ExitCode::from((rc & 0xff) as u8)
}
