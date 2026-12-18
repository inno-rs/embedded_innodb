//! Compiles the C shim (`capi/shim/cfg.c`): the variadic entry points
//! `ib_cfg_set`, `ib_exec_sql` and `ib_exec_ddl_sql`, which stable Rust
//! cannot define. The shim reads the variadic argument according to the
//! variable's type and calls a non-variadic Rust function.

use std::path::PathBuf;

fn main() {
    let capi = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let shim = capi.join("shim/cfg.c");
    let include = capi.join("include");
    println!("cargo:rerun-if-changed={}", shim.display());
    println!("cargo:rerun-if-changed={}", include.join("innodb.h").display());
    cc::Build::new()
        .file(&shim)
        .include(&include)
        .warnings(true)
        .extra_warnings(true)
        .warnings_into_errors(true)
        .compile("innodb_capi_shim");
    // For dependants' build scripts (`DEP_INNODB_CAPI_SHIM_INCLUDE`).
    println!("cargo:include={}", include.display());
}
