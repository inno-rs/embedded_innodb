//! Runs one original Embedded InnoDB 1.0.6 test program against our C ABI.
//!
//! The program is chosen by the `REFPROG` environment variable (for
//! example `REFPROG=ib_test1 refprogs`), not by `argv[0]` or an argument,
//! so the program sees its command line unchanged and `ib_recover`, which
//! re-executes `argv[0]` to simulate a crash, comes back here. The data
//! files go to the current directory, as with the original executables.
//!
//! The exit status is the program's: the value `main` returns, or the
//! status it passes to `exit()` (the `OK()` macro exits with 1), or a
//! signal (`assert()` aborts).

use std::{
    ffi::{CString, c_char, c_int},
    os::unix::ffi::OsStrExt,
    process::ExitCode,
};

use innodb_capi_ctest::refprogs;

fn main() -> ExitCode {
    let Ok(name) = std::env::var("REFPROG") else {
        eprintln!("refprogs: set REFPROG to one of:");
        for (n, _) in refprogs::linked() {
            eprintln!("  {n}");
        }
        return ExitCode::from(2);
    };
    let Some(main) = refprogs::main_of(&name) else {
        eprintln!("refprogs: unknown or unbuilt program {name:?}");
        return ExitCode::from(2);
    };
    let args: Vec<CString> = std::env::args_os()
        .map(|a| CString::new(a.as_bytes()).expect("argument without NUL"))
        .collect();
    let mut argv: Vec<*mut c_char> =
        args.iter().map(|a| a.as_ptr().cast_mut()).collect();
    argv.push(std::ptr::null_mut());
    // SAFETY: argv is a NULL-terminated array of NUL-terminated strings
    // that outlive the call, as a C `main` expects.
    let rc = unsafe { main(args.len() as c_int, argv.as_mut_ptr()) };
    // `exit` (not a return) so that C stdio buffers are flushed, as when
    // a C `main` returns.
    std::process::exit(rc)
}
