//! Builds the C side of the C ABI tests:
//!
//! 1. `c/smoke.c`, our own smoke test, compiled against
//!    `capi/include/innodb.h` into `libcapi_smoke.a`; it exports
//!    `capi_c_smoke(dir)`.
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
//!    The same objects back the `refprogs` executable (`src/bin`), which
//!    runs one program, chosen by the `REFPROG` environment variable,
//!    against our library.
//! 3. With the `c-oracle` feature: every original program again, as a
//!    standalone executable linked with the ORIGINAL 1.0.6 C library
//!    (`innodb-oracle-sys`) against the original `innodb.h`, the way
//!    upstream's Makefile builds them. `tests/original_programs.rs` runs
//!    both builds and compares them.
//!
//! 4. `c/api_diff.c`, the ib_* API differential test program, against
//!    our header (`main` renamed to `api_diff_main`, run by the `apidiff`
//!    executable) and, with `c-oracle`, against the original header and
//!    library. `tests/api_diff.rs` runs both and compares.
//!
//! 5. `c/large_data.c`, the comparison with data larger than the buffer
//!    pool, built in the same two ways: the `large_data` executable, and
//!    `oracle-progs/large_data`. `benches/large_data.py` runs both.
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
    println!("cargo:rerun-if-env-changed=DEP_INNODB_C106_LIB_DIR");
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

    // The workload drivers (ycsb.c, tpcc.c), each against our header and the
    // shared c/workload.h, exporting a `<name>_run(dir, argc, argv)` entry
    // point that the matching bin (src/bin/<name>.rs) calls. Always built;
    // they do not need the oracle submodule.
    println!("cargo:rerun-if-changed=c/workload.h");
    for drv in ["ycsb", "tpcc"] {
        println!("cargo:rerun-if-changed=c/{drv}.c");
        base(&include)
            .include(manifest.join("c"))
            .file(manifest.join(format!("c/{drv}.c")))
            .cargo_warnings(false)
            .flag("-std=gnu99")
            .flag("-w")
            .flag("-Werror=implicit-function-declaration")
            .compile(drv);
    }
    // The drivers use pthreads and libm.
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os != "macos") {
        println!("cargo:rustc-link-lib=pthread");
        println!("cargo:rustc-link-lib=m");
    }

    // 4. The API differential test program (`c/api_diff.c`), against our
    // header, with `main` renamed; the `apidiff` executable runs it.
    println!("cargo:rerun-if-changed=c/api_diff.c");
    println!("cargo:rerun-if-changed=c/ahi.c");
    base(&include)
        .file(manifest.join("c/api_diff.c"))
        .cargo_warnings(false)
        .flag("-std=gnu99")
        .flag("-w")
        .flag("-Werror=implicit-function-declaration")
        .define("main", Some("api_diff_main"))
        .compile("capi_api_diff");

    // 5. The comparison with data larger than the buffer pool.
    println!("cargo:rerun-if-changed=c/large_data.c");
    base(&include)
        .file(manifest.join("c/large_data.c"))
        .cargo_warnings(false)
        .flag("-std=gnu99")
        .flag("-w")
        .flag("-Werror=implicit-function-declaration")
        .opt_level(2)
        .define("main", Some("large_data_main"))
        .compile("capi_large_data");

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

    writeln!(
        code,
        "/// The signature of a renamed program `main`.\n\
         pub type RefMain = unsafe extern \"C\" fn(std::ffi::c_int, *mut *mut std::ffi::c_char) -> std::ffi::c_int;"
    )
    .unwrap();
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
        writeln!(code, "    ({n:?}, refprog_{n}_main as *const () as usize),")
            .unwrap();
    }
    writeln!(code, "] }}").unwrap();
    writeln!(code, "/// Programs that did not compile, with the first error.")
        .unwrap();
    writeln!(code, "pub const FAILED: &[(&str, &str)] = &[").unwrap();
    for (n, e) in &failed {
        writeln!(code, "    ({n:?}, {e:?}),").unwrap();
    }
    writeln!(code, "];").unwrap();
    writeln!(
        code,
        "/// The `main` of a program that compiled, by name.\n\
         #[allow(clippy::match_single_binding)] // without the submodule\n\
         pub fn main_of(name: &str) -> Option<RefMain> {{ match name {{"
    )
    .unwrap();
    for n in &linked {
        writeln!(code, "    {n:?} => Some(refprog_{n}_main),").unwrap();
    }
    writeln!(code, "    _ => None, }} }}").unwrap();

    // 3. The programs against the original C library.
    let oracle = if env::var_os("CARGO_FEATURE_C_ORACLE").is_some()
        && tests.join("test0aux.c").exists()
    {
        oracle_programs(&tests, &out)
    } else {
        (Vec::new(), Vec::new())
    };
    writeln!(
        code,
        "/// With feature `c-oracle`: (program, path of its executable built \
         against the original C library).\n\
         pub const ORACLE_EXES: &[(&str, &str)] = &["
    )
    .unwrap();
    for (n, p) in &oracle.0 {
        writeln!(code, "    ({n:?}, {:?}),", p.display()).unwrap();
    }
    writeln!(code, "];").unwrap();
    writeln!(
        code,
        "/// With feature `c-oracle`: programs that did not build against \
         the original C library, with the first error.\n\
         pub const ORACLE_FAILED: &[(&str, &str)] = &["
    )
    .unwrap();
    for (n, e) in &oracle.1 {
        writeln!(code, "    ({n:?}, {e:?}),").unwrap();
    }
    writeln!(code, "];").unwrap();
    let api_diff = if env::var_os("CARGO_FEATURE_C_ORACLE").is_some()
        && tests.join("test0aux.c").exists()
    {
        let build = |name, opt| {
            let src = manifest.join(format!("c/{name}.c"));
            oracle_program(&tests, &out, &src, name, opt)
        };
        build("large_data", "-O2");
        Some(build("api_diff", "-O1"))
    } else {
        None
    };
    writeln!(
        code,
        "/// With feature `c-oracle`: the `c/api_diff.c` executable built \
         against the original C library.\n\
         pub const ORACLE_API_DIFF: Option<&str> = {:?};",
        api_diff.map(|p| p.display().to_string())
    )
    .unwrap();
    fs::write(out.join("refprogs.rs"), code).unwrap();
}

/// Builds each original program as an executable linked with the original
/// C library, exactly as upstream does (`cc <program>.c test0aux.c
/// -linnodb`), and returns the executables and the programs that failed.
#[allow(clippy::type_complexity)]
fn oracle_programs(
    tests: &Path,
    out: &Path,
) -> (Vec<(&'static str, PathBuf)>, Vec<(&'static str, String)>) {
    let lib_dir = PathBuf::from(
        env::var("DEP_INNODB_C106_LIB_DIR")
            .expect("innodb-oracle-sys exports lib_dir"),
    );
    // The original public header lives at the root of the source tree.
    println!(
        "cargo:rerun-if-changed={}",
        lib_dir.join("libinnodb_c106.a").display()
    );
    let header_dir = tests.parent().unwrap().to_path_buf();
    let exe_dir = out.join("oracle-progs");
    fs::create_dir_all(&exe_dir).unwrap();
    let linux = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "linux");
    let compiler = cc::Build::new()
        .cargo_metadata(false)
        .cargo_warnings(false)
        .get_compiler();
    let (mut ok, mut failed) = (Vec::new(), Vec::new());
    for (name, srcs) in PROGRAMS {
        let exe = exe_dir.join(name);
        let mut cmd = compiler.to_command();
        cmd.args(["-std=gnu89", "-fcommon", "-w", "-g", "-O1"])
            .arg("-I")
            .arg(&header_dir)
            .arg("-I")
            .arg(tests)
            .arg("-o")
            .arg(&exe);
        for s in *srcs {
            cmd.arg(tests.join(s));
        }
        cmd.arg(tests.join("test0aux.c"))
            .arg("c/ahi.c")
            .arg(lib_dir.join("libinnodb_c106.a"));
        if let Some(root) = env::var_os("DEP_Z_ROOT") {
            cmd.arg(format!("-L{}/lib", Path::new(&root).display()));
        }
        cmd.arg("-lz").arg("-lpthread").arg("-lm");
        if linux {
            cmd.arg("-ldl");
        }
        match cmd.output() {
            Ok(o) if o.status.success() => ok.push((*name, exe)),
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let first = err
                    .lines()
                    .find(|l| l.contains("error"))
                    .unwrap_or("link error");
                let first = first
                    .rsplit_once("tests/")
                    .map_or(first, |(_, r)| r)
                    .to_owned();
                let expected = env::var("CARGO_CFG_TARGET_OS")
                    .is_ok_and(|os| os == "macos")
                    && first.contains("pthread_barrier");
                if !expected {
                    println!(
                        "cargo:warning=1.0.6 test program {name} did not \
                         build against the C library: {first}"
                    );
                }
                failed.push((*name, first));
            }
            Err(e) => panic!("running the C compiler: {e}"),
        }
    }
    (ok, failed)
}

/// Builds `src` as the executable `name`, linked with the original C library
/// and its own header.
fn oracle_program(
    tests: &Path,
    out: &Path,
    src: &Path,
    name: &str,
    opt: &str,
) -> PathBuf {
    let lib_dir = PathBuf::from(
        env::var("DEP_INNODB_C106_LIB_DIR")
            .expect("innodb-oracle-sys exports lib_dir"),
    );
    let header_dir = tests.parent().unwrap();
    let exe = out.join("oracle-progs").join(name);
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    let mut cmd = cc::Build::new()
        .cargo_metadata(false)
        .cargo_warnings(false)
        .get_compiler()
        .to_command();
    cmd.args(["-std=gnu99", "-w", "-g", opt])
        .arg("-I")
        .arg(header_dir)
        .arg("-o")
        .arg(&exe)
        .arg(src)
        .arg(lib_dir.join("libinnodb_c106.a"));
    if let Some(root) = env::var_os("DEP_Z_ROOT") {
        cmd.arg(format!("-L{}/lib", Path::new(&root).display()));
    }
    cmd.arg("-lz").arg("-lpthread").arg("-lm");
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "linux") {
        cmd.arg("-ldl");
    }
    let o = cmd.output().expect("running the C compiler");
    assert!(
        o.status.success(),
        "{name}.c did not build against the C library:\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    exe
}
