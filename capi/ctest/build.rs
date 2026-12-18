//! Builds the C side of the C ABI tests:
//!
//! 1. `c/smoke.c`, our own smoke test, compiled against
//!    `capi/include/innodb.h` into `libcapi_smoke.a`; it exports
//!    `capi_c_smoke()`.
//! 2. The ORIGINAL Embedded InnoDB 1.0.6 test programs
//!    (`oracle/innodb-c/embedded_innodb/tests/*.c`, from the git
//!    submodule), unchanged, against the same header. Each program goes
//!    into its own static library with `main` renamed to
//!    `refprog_<name>_main` (and `get_all`, defined by two programs, to
//!    `refprog_<name>_get_all`); nothing else is changed. The test
//!    `reference_programs` takes the address of every `main`, so the test
//!    binary only links if every `ib_*` symbol the programs use is
//!    provided by our library: a compile and link check, the programs are
//!    not run.
//!
//! The reference programs are GPLv2 code compiled from the submodule into
//! test binaries only, never into a published artifact. Without the
//! submodule they are skipped (cfg `refprogs_missing`).

use std::{
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

/// Programs and their sources, as in upstream `tests/CMakeLists.txt`.
const PROGRAMS: &[(&str, &[&str])] = &[
    ("ib_cfg", &["ib_cfg.c"]),
    ("ib_compressed", &["ib_compressed.c"]),
    ("ib_cursor", &["ib_cursor.c"]),
    ("ib_ddl", &["ib_ddl.c"]),
    ("ib_dict", &["ib_dict.c"]),
    ("ib_drop", &["ib_drop.c"]),
    ("ib_index", &["ib_index.c"]),
    ("ib_logger", &["ib_logger.c"]),
    ("ib_recover", &["ib_recover.c"]),
    ("ib_shutdown", &["ib_shutdown.c"]),
    ("ib_status", &["ib_status.c"]),
    ("ib_tablename", &["ib_tablename.c"]),
    ("ib_test1", &["ib_test1.c"]),
    ("ib_test2", &["ib_test2.c"]),
    ("ib_test3", &["ib_test3.c"]),
    ("ib_test5", &["ib_test5.c"]),
    ("ib_types", &["ib_types.c"]),
    ("ib_update", &["ib_update.c"]),
    ("ib_zip", &["ib_zip.c"]),
    ("ib_search", &["ib_search.c"]),
    ("ib_deadlock", &["ib_deadlock.c"]),
    (
        "ib_mt_drv",
        &["ib_mt_drv.c", "ib_mt_base.c", "ib_mt_t1.c", "ib_mt_t2.c"],
    ),
    ("ib_mt_stress", &["ib_mt_stress.c"]),
    ("ib_perf1", &["ib_perf1.c"]),
];

fn base(include: &Path) -> cc::Build {
    let mut b = cc::Build::new();
    b.include(include);
    b
}

/// Recompiles the sources of a program that failed and returns the first
/// error line the compiler printed.
fn first_error(
    b: &cc::Build,
    dir: &Path,
    srcs: &[&str],
    out: &Path,
) -> String {
    for s in srcs {
        let o = b
            .get_compiler()
            .to_command()
            .arg("-c")
            .arg(dir.join(s))
            .arg("-o")
            .arg(out.join("probe.o"))
            .output();
        if let Ok(o) = o
            && !o.status.success()
        {
            let err = String::from_utf8_lossy(&o.stderr);
            if let Some(l) = err.lines().find(|l| l.contains("error")) {
                // Drop the absolute path.
                return l
                    .rsplit_once("tests/")
                    .map_or(l, |(_, r)| r)
                    .to_owned();
            }
        }
    }
    "compile error".to_owned()
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(refprogs_missing)");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include = manifest.join("../include");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=c/smoke.c");
    println!("cargo:rerun-if-changed={}", include.join("innodb.h").display());

    base(&include)
        .file(manifest.join("c/smoke.c"))
        .warnings(true)
        .extra_warnings(true)
        .warnings_into_errors(true)
        .compile("capi_smoke");

    let tests = manifest.join("../../oracle/innodb-c/embedded_innodb/tests");
    println!("cargo:rerun-if-changed={}", tests.display());
    let mut code = String::new();
    let mut linked = Vec::new();
    let mut failed = Vec::new();
    if !tests.join("test0aux.c").exists() {
        println!("cargo:rustc-cfg=refprogs_missing");
        println!(
            "cargo:warning=oracle submodule missing: the 1.0.6 test \
             programs are not compiled (git submodule update --init)"
        );
    } else {
        // Old C: the programs predate C99 and rely on common symbols.
        let flags = |b: &mut cc::Build| {
            b.include(&tests)
                // Failures are reported below, without the compiler noise.
                .cargo_warnings(false)
                .flag("-std=gnu89")
                .flag("-fcommon")
                .flag("-w")
                // Every function they call must be declared, so a
                // prototype missing from our header is an error.
                .flag("-Werror=implicit-function-declaration");
        };
        let mut aux = base(&include);
        flags(&mut aux);
        aux.file(tests.join("test0aux.c"))
            .cargo_metadata(false)
            .compile("refprog_test0aux");
        for (name, srcs) in PROGRAMS {
            let mut b = base(&include);
            flags(&mut b);
            b.define("main", Some(format!("refprog_{name}_main").as_str()))
                .define(
                    "get_all",
                    Some(format!("refprog_{name}_get_all").as_str()),
                );
            for s in *srcs {
                b.file(tests.join(s));
            }
            match b.try_compile(&format!("refprog_{name}")) {
                Ok(()) => linked.push(*name),
                Err(_) => {
                    let first = first_error(&b, &tests, srcs, &out);
                    // Expected on macOS, which has no POSIX barriers.
                    let expected = env::var("CARGO_CFG_TARGET_OS")
                        .is_ok_and(|os| os == "macos")
                        && first.contains("pthread_barrier");
                    if !expected {
                        println!(
                            "cargo:warning=1.0.6 test program {name} did not \
                         compile: {first}"
                        );
                    }
                    failed.push((*name, first));
                }
            }
        }
        // test0aux goes after the programs, which reference it.
        println!("cargo:rustc-link-lib=static=refprog_test0aux");
        if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os != "macos") {
            println!("cargo:rustc-link-lib=pthread");
            println!("cargo:rustc-link-lib=m");
        }
    }

    writeln!(code, "unsafe extern \"C\" {{").unwrap();
    for n in &linked {
        writeln!(
            code,
            "    fn refprog_{n}_main(argc: std::ffi::c_int, argv: *mut *mut std::ffi::c_char) -> std::ffi::c_int;"
        )
        .unwrap();
    }
    writeln!(code, "}}").unwrap();
    writeln!(
        code,
        "/// Programs that compiled, with the address of their `main`."
    )
    .unwrap();
    writeln!(code, "pub fn linked() -> Vec<(&'static str, usize)> {{ vec![")
        .unwrap();
    for n in &linked {
        writeln!(code, "    ({n:?}, refprog_{n}_main as usize),").unwrap();
    }
    writeln!(code, "] }}").unwrap();
    writeln!(code, "/// Programs that did not compile, with the first error.")
        .unwrap();
    writeln!(code, "pub const FAILED: &[(&str, &str)] = &[").unwrap();
    for (n, e) in &failed {
        writeln!(code, "    ({n:?}, {e:?}),").unwrap();
    }
    writeln!(code, "];").unwrap();
    fs::write(out.join("refprogs.rs"), code).unwrap();
}
