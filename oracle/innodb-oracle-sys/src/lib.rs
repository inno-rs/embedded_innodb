//! Raw FFI bindings to the original Embedded InnoDB 1.0.6 C library.
//!
//! This crate compiles the C sources from the `oracle/innodb-c/embedded_innodb`
//! git submodule (pinned to nextgres/oss-embedded-innodb@20f627d, the
//! 1.0.6.6750 release) into a static library and exposes the public
//! `innodb.h` API. It exists only as a *test oracle* for differential tests
//! against the Rust port; use the safe-ish `innodb-oracle` crate instead of
//! calling these functions directly.
//!
//! `bindings.rs` is generated once by `bindgen` from `innodb.h` and committed,
//! so building this crate does not require libclang. To regenerate it, see
//! `oracle/README.md`.

#![allow(non_camel_case_types, non_upper_case_globals, non_snake_case)]
#![allow(clippy::all)]
#![allow(rustdoc::all)]

// libz is needed by the C library (compressed tables); referencing the crate
// makes sure it is linked.
extern crate libz_sys;

mod bindings;

pub use bindings::*;

unsafe extern "C" {
    /// `ib_exec_ddl_sql()` (api0sql.c): runs a procedure of the internal
    /// SQL parser in a background transaction under the exclusive
    /// dictionary latch. Declared in `api0api.h` outside the public
    /// `innodb.h` block, so it is not in `bindings.rs`. The variadic
    /// arguments are `(ib_col_type_t, name, value...)` triples; with
    /// `n_args == 0` every value is written inline in `sql`.
    ///
    /// 1.0.6 asserts (`ut_a`) that the procedure succeeds: a failing
    /// statement aborts the process.
    pub fn ib_exec_ddl_sql(
        sql: *const ::core::ffi::c_char,
        n_args: ib_ulint_t,
        ...
    ) -> ib_err_t;

    /// Whether all of these `n` transactions wait for a lock at this moment
    /// (`test_locks.c`, not part of the original).
    pub fn innodb_oracle_all_wait(
        trxs: *const ib_trx_t,
        n: ib_ulint_t,
    ) -> ::core::ffi::c_int;

    /// Tells `line` the locks of a transaction (`test_locks.c`, not part of
    /// the original). Returns 0 if the list isn't complete.
    pub fn innodb_oracle_locks(
        trx: ib_trx_t,
        line: lock_line_t,
        arg: *mut ::core::ffi::c_void,
    ) -> ::core::ffi::c_int;
}

/// Is told of a table lock (`index` is NULL), or of one record in a record
/// lock: `(arg, lock, table, index, type_mode, heap_no, key, key_len)`. See
/// `test_locks.c`.
pub type lock_line_t = unsafe extern "C" fn(
    *mut ::core::ffi::c_void,
    *const ::core::ffi::c_void,
    *const ::core::ffi::c_char,
    *const ::core::ffi::c_char,
    ib_ulint_t,
    ib_ulint_t,
    *const u8,
    ib_ulint_t,
);
