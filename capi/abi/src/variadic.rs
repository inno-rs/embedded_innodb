//! The variadic entry points `ib_cfg_set`, `ib_exec_sql` and
//! `ib_exec_ddl_sql`.
//!
//! Stable Rust cannot define a C variadic function, so the C shim
//! (`capi/shim/cfg.c`) implements them under internal names. A Rust
//! `cdylib` exports only symbols defined in Rust (rustc hides everything
//! else with a version script / exported-symbols list), so the public
//! names are defined here as naked functions whose whole body is a tail
//! jump to the shim. A jump changes no register and no stack slot, so the
//! shim receives the variadic arguments exactly as the C caller passed
//! them, on every calling convention.
//!
//! The Rust signatures below are placeholders: call these functions from
//! C through `innodb.h`, or from Rust through an `extern "C"` declaration
//! with the variadic prototype.

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("innodb-capi supports x86_64 and aarch64 targets only");

unsafe extern "C" {
    fn innodb_capi_shim_cfg_set();
    fn innodb_capi_shim_exec_sql();
    fn innodb_capi_shim_exec_ddl_sql();
}

macro_rules! tail_jump {
    ($(#[$doc:meta])* $name:ident => $target:ident) => {
        $(#[$doc])*
        #[unsafe(naked)]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name() {
            #[cfg(target_arch = "x86_64")]
            core::arch::naked_asm!("jmp {}", sym $target);
            #[cfg(target_arch = "aarch64")]
            core::arch::naked_asm!("b {}", sym $target);
        }
    };
}

tail_jump! {
    /// `ib_err_t ib_cfg_set(const char* name, ...)`: the single variadic
    /// argument has the variable's C type (`ib_bool_t`, `ib_ulint_t`,
    /// `unsigned long`, `const char*` or `ib_cb_t`).
    ib_cfg_set => innodb_capi_shim_cfg_set
}

tail_jump! {
    /// `ib_err_t ib_exec_sql(const char* sql, ib_ulint_t n_args, ...)`:
    /// always `DB_UNSUPPORTED` (the internal SQL parser is not ported).
    ib_exec_sql => innodb_capi_shim_exec_sql
}

tail_jump! {
    /// `ib_err_t ib_exec_ddl_sql(const char* sql, ib_ulint_t n_args,
    /// ...)`: always `DB_UNSUPPORTED`.
    ib_exec_ddl_sql => innodb_capi_shim_exec_ddl_sql
}
