//! Builds the original Embedded InnoDB 1.0.6 C library as a static library.
//!
//! We deliberately do not run autotools/CMake. Instead we:
//!
//! 1. copy the submodule checkout into `OUT_DIR` (the submodule itself is
//!    never modified),
//! 2. apply the small patches in `oracle/innodb-c/patches/*.patch` to that
//!    copy (needed for modern compilers / 64-bit platforms),
//! 3. write our own `include/ib0config.h` for the target, replacing the one
//!    that upstream generated with `configure` on some 2010 Linux box,
//! 4. compile the same source list as upstream's `CMakeLists.txt` with `cc`.
//!
//! Set `INNODB_ORACLE_SRC` to build from a different checkout.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Source files, as listed in upstream's CMakeLists.txt (compression on).
const SOURCES: &[&str] = &[
    "btr/btr0btr.c",
    "btr/btr0cur.c",
    "btr/btr0pcur.c",
    "btr/btr0sea.c",
    "buf/buf0buddy.c",
    "buf/buf0buf.c",
    "buf/buf0flu.c",
    "buf/buf0lru.c",
    "buf/buf0rea.c",
    "data/data0data.c",
    "data/data0type.c",
    "dict/dict0boot.c",
    "dict/dict0crea.c",
    "dict/dict0dict.c",
    "dict/dict0load.c",
    "dict/dict0mem.c",
    "dyn/dyn0dyn.c",
    "eval/eval0eval.c",
    "eval/eval0proc.c",
    "fil/fil0fil.c",
    "fsp/fsp0fsp.c",
    "fut/fut0fut.c",
    "fut/fut0lst.c",
    "ha/ha0ha.c",
    "ha/hash0hash.c",
    "ha/ha0storage.c",
    "ibuf/ibuf0ibuf.c",
    "pars/lexyy.c",
    "pars/pars0grm.c",
    "pars/pars0opt.c",
    "pars/pars0pars.c",
    "pars/pars0sym.c",
    "lock/lock0lock.c",
    "lock/lock0iter.c",
    "log/log0log.c",
    "log/log0recv.c",
    "mach/mach0data.c",
    "mem/mem0mem.c",
    "mtr/mtr0log.c",
    "mtr/mtr0mtr.c",
    "os/os0file.c",
    "os/os0proc.c",
    "os/os0sync.c",
    "os/os0thread.c",
    "page/page0cur.c",
    "page/page0page.c",
    "page/page0zip.c",
    "que/que0que.c",
    "read/read0read.c",
    "rem/rem0cmp.c",
    "rem/rem0rec.c",
    "row/row0ext.c",
    "row/row0ins.c",
    "row/row0merge.c",
    "row/row0purge.c",
    "row/row0row.c",
    "row/row0prebuilt.c",
    "row/row0sel.c",
    "row/row0uins.c",
    "row/row0umod.c",
    "row/row0undo.c",
    "row/row0upd.c",
    "row/row0vers.c",
    "srv/srv0que.c",
    "srv/srv0srv.c",
    "srv/srv0start.c",
    "sync/sync0arr.c",
    "sync/sync0rw.c",
    "sync/sync0sync.c",
    "thr/thr0loc.c",
    "trx/trx0purge.c",
    "trx/trx0rec.c",
    "trx/trx0roll.c",
    "trx/trx0rseg.c",
    "trx/trx0sys.c",
    "trx/trx0trx.c",
    "trx/trx0undo.c",
    "usr/usr0sess.c",
    "ut/ut0byte.c",
    "ut/ut0dbg.c",
    "ut/ut0mem.c",
    "ut/ut0rnd.c",
    "ut/ut0ut.c",
    "ut/ut0vec.c",
    "ut/ut0list.c",
    "ddl/ddl0ddl.c",
    "api/api0api.c",
    "api/api0misc.c",
    "api/api0ucode.c",
    "api/api0cfg.c",
    "api/api0status.c",
    "api/api0sql.c",
];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let oracle_dir = manifest_dir.parent().unwrap().join("innodb-c");
    let patches_dir = oracle_dir.join("patches");

    println!("cargo:rerun-if-env-changed=INNODB_ORACLE_SRC");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=test_locks.c");
    println!("cargo:rerun-if-changed={}", patches_dir.display());

    let upstream = env::var_os("INNODB_ORACLE_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|| oracle_dir.join("embedded_innodb"));
    if !upstream.join("include/api0api.h").exists() {
        panic!(
            "Embedded InnoDB 1.0.6 sources not found at {}.\n\
             The C oracle is built from a git submodule; run\n\
             \n    git submodule update --init oracle/innodb-c/embedded_innodb\n\n\
             (or point INNODB_ORACLE_SRC at a checkout of \
             nextgres/oss-embedded-innodb@20f627d).",
            upstream.display()
        );
    }

    // 1. Fresh copy of the sources in OUT_DIR.
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let src = out_dir.join("embedded_innodb");
    if src.exists() {
        fs::remove_dir_all(&src).expect("remove stale source copy");
    }
    copy_tree(&upstream, &src);

    // 2. Patches, in lexical order.
    let mut patches: Vec<PathBuf> = fs::read_dir(&patches_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|e| e == "patch"))
                .collect()
        })
        .unwrap_or_default();
    patches.sort();
    for patch in &patches {
        println!("cargo:rerun-if-changed={}", patch.display());
        let status = Command::new("patch")
            .args(["-p1", "--forward", "--silent", "-d"])
            .arg(&src)
            .arg("-i")
            .arg(patch)
            .status()
            .expect("failed to run `patch`");
        assert!(status.success(), "applying {} failed", patch.display());
    }

    // 3. Our own config header.
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let pointer_width = env::var("CARGO_CFG_TARGET_POINTER_WIDTH").unwrap();
    assert_eq!(
        pointer_width, "64",
        "the InnoDB oracle is only supported on 64-bit targets"
    );
    assert!(
        target_os == "linux" || target_os == "macos",
        "the InnoDB oracle is only supported on Linux and macOS"
    );
    fs::write(
        src.join("include/ib0config.h"),
        config_header(&target_os, &target_arch),
    )
    .expect("write ib0config.h");

    // A slower 1.0.6 passes all tests, but isn't fit for measurements.
    let check = out_dir.join("check_config.c");
    let text = "#include \"univ.i\"\n#include \"os0sync.h\"\n\
                #if !defined(HAVE_ATOMIC_BUILTINS) \\\n \
                || !defined(INNODB_RW_LOCKS_USE_ATOMICS)\n\
                #error \"1.0.6 without its atomics\"\n#endif\n";
    fs::write(&check, text).expect("write check_config.c");

    // 4. Compile.
    let mut build = cc::Build::new();
    build
        .include(&src)
        .include(src.join("include"))
        .files(SOURCES.iter().map(|f| src.join(f)))
        .file(&check)
        .file(manifest_dir.join("test_locks.c"))
        .define("WITH_ZIP", None)
        .define("WITH_XOPEN", None)
        .define("NDEBUG", None)
        .opt_level(2)
        .debug(true)
        .warnings(false)
        .extra_warnings(false)
        // Old C: implicit declarations, K&R-isms, pointer/int mixing that
        // newer compilers (clang >= 16, gcc >= 14) turn into hard errors.
        .flag_if_supported("-std=gnu89")
        .flag_if_supported("-fcommon")
        .flag_if_supported("-fno-strict-aliasing")
        .flag_if_supported("-Wno-error=implicit-function-declaration")
        .flag_if_supported("-Wno-error=implicit-int")
        .flag_if_supported("-Wno-error=int-conversion")
        .flag_if_supported("-Wno-error=incompatible-pointer-types")
        .flag_if_supported("-Wno-error=incompatible-function-pointer-types")
        .flag_if_supported("-Wno-error=return-type")
        .flag("-w");
    if target_os == "linux" {
        build.define("UNIV_LINUX", None).define("_GNU_SOURCE", None);
    }
    if let Some(inc) = env::var_os("DEP_Z_INCLUDE") {
        build.include(inc);
    }
    build.compile("innodb_c106");
    // For dependents that link the C library into their own executables
    // (capi/ctest builds the original test programs against it): exposed
    // to their build scripts as DEP_INNODB_C106_LIB_DIR and
    // DEP_INNODB_C106_INCLUDE (the patched source copy, with innodb.h).
    println!("cargo:lib_dir={}", out_dir.display());
    println!("cargo:include={}", src.display());

    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-link-lib=m");
}

/// The subset of autoconf results the sources actually look at, for a
/// 64-bit Linux (glibc) or macOS target.
fn config_header(target_os: &str, target_arch: &str) -> String {
    let mut h = String::from(
        "/* Generated by innodb-oracle-sys/build.rs. Do not edit. */\n\
         #ifndef IB0CONFIG_H\n#define IB0CONFIG_H\n",
    );
    let mut def = |name: &str, value: &str| {
        h.push_str(&format!("#define {name} {value}\n"));
    };
    for name in [
        "HAVE_ALLOCA",
        "HAVE_ASSERT_H",
        "HAVE_CTYPE_H",
        "HAVE_DIRENT_H",
        "HAVE_DLFCN_H",
        "HAVE_ERRNO_H",
        "HAVE_FCNTL",
        "HAVE_FCNTL_H",
        "HAVE_FSYNC",
        "HAVE_FTRUNCATE",
        "HAVE_GETCWD",
        "HAVE_GETPAGESIZE",
        "HAVE_GETRUSAGE",
        "HAVE_INDEX",
        "HAVE_INT8_T",
        "HAVE_INT16_T",
        "HAVE_INT32_T",
        "HAVE_INT64_T",
        "HAVE_UINT8_T",
        "HAVE_UINT16_T",
        "HAVE_UINT32_T",
        "HAVE_UINT64_T",
        "HAVE_INTTYPES_H",
        "HAVE_LIBPTHREAD",
        "HAVE_LIBZ",
        "HAVE_LOCALTIME_R",
        "HAVE_LONG_LONG_INT",
        "HAVE_UNSIGNED_LONG_LONG_INT",
        "HAVE_MATH_H",
        "HAVE_MEMCPY",
        "HAVE_MEMMOVE",
        "HAVE_MEMORY_H",
        "HAVE_MMAP",
        "HAVE_OFF_T",
        "HAVE_PERROR",
        "HAVE_PREAD",
        "HAVE_PTHREAD_ATTR_SETSTACKSIZE",
        "HAVE_PTHREAD_H",
        "HAVE_RENAME",
        "HAVE_SCHED_H",
        "HAVE_SIZE_T",
        "HAVE_SLEEP",
        "HAVE_SNPRINTF",
        "HAVE_STDARG_H",
        "HAVE_STDDEF_H",
        "HAVE_STDINT_H",
        "HAVE_STDIO_H",
        "HAVE_STDLIB_H",
        "HAVE_STPCPY",
        "HAVE_STRCASECMP",
        "HAVE_STRDUP",
        "HAVE_STRERROR",
        "HAVE_STRINGS_H",
        "HAVE_STRING_H",
        "HAVE_STRSTR",
        "HAVE_STRTOUL",
        "HAVE_STRUCT_STAT_ST_RDEV",
        "HAVE_SYS_IPC_H",
        "HAVE_SYS_MMAN_H",
        "HAVE_SYS_RESOURCE_H",
        "HAVE_SYS_SELECT_H",
        "HAVE_SYS_SHM_H",
        "HAVE_SYS_STAT_H",
        "HAVE_SYS_TIME_H",
        "HAVE_SYS_TYPES_H",
        "HAVE_SYS_UTSNAME_H",
        "HAVE_SYS_WAIT_H",
        "HAVE_TIME_H",
        "HAVE_UNISTD_H",
        "HAVE_ZLIB_H",
        "STDC_HEADERS",
        "TIME_WITH_SYS_TIME",
        // GCC/clang __sync builtins, also usable on pthread_t (an integer on
        // glibc, a pointer on macOS; both 8 bytes).
        "HAVE_IB_GCC_ATOMIC_BUILTINS",
        "HAVE_IB_ATOMIC_PTHREAD_T_GCC",
        // `configure` chooses them if GCC has them. Without this, the two
        // above have no effect, and each mutex of 1.0.6 is a pthread mutex.
        "IB_ATOMIC_MODE_GCC_ATOMIC_BUILTINS",
    ] {
        def(name, "1");
    }
    if target_os == "linux" {
        def("HAVE_MALLOC_H", "1");
    }
    if target_arch == "x86_64" {
        def("HAVE_IB_PAUSE_INSTRUCTION", "1");
    }
    for (name, value) in [
        ("SIZEOF_CHAR", "1"),
        ("SIZEOF_UCHAR", "1"),
        ("SIZEOF_SHORT", "2"),
        ("SIZEOF_USHORT", "2"),
        ("SIZEOF_INT", "4"),
        ("SIZEOF_UINT", "4"),
        ("SIZEOF_LONG", "8"),
        ("SIZEOF_ULONG", "8"),
        ("SIZEOF_LONG_LONG", "8"),
        ("SIZEOF_ULONG_LONG", "8"),
        ("SIZEOF_CHARP", "8"),
        ("SIZEOF_VOIDP", "8"),
        ("SIZEOF_OFF_T", "8"),
        ("SIZEOF_PTHREAD_T", "8"),
    ] {
        def(name, value);
    }
    h.push_str("#endif /* IB0CONFIG_H */\n");
    h
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create dir");
    for entry in fs::read_dir(from).expect("read dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let ty = entry.file_type().expect("file type");
        let dst = to.join(&name);
        if ty.is_dir() {
            copy_tree(&entry.path(), &dst);
        } else if ty.is_file() {
            fs::copy(entry.path(), &dst).expect("copy file");
        }
    }
}
