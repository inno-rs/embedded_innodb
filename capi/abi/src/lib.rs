//! The synchronous C ABI of Embedded InnoDB 1.0.6 over [`innodb::api`].
//!
//! Every `ib_*` function of 1.0.6 but `ib_set_client_compare` (106 of
//! `innodb.h` plus `ib_cfg_init`, `ib_cfg_shutdown`, `ib_exec_sql` and
//! `ib_exec_ddl_sql` from `api0api.h`: 110 in all) is exported with
//! its original name, argument types and `ib_err_t` values. The header is
//! `capi/include/innodb.h`; the C library (`libinnodb.a`,
//! `libinnodb.so`/`.dylib`) is built by the `innodb-capi` crate, which
//! re-exports this one. This crate is the implementation and is what Rust
//! code and the tests link.
//!
//! Three entry points are variadic (`ib_cfg_set`, `ib_exec_sql`,
//! `ib_exec_ddl_sql`). Stable Rust cannot define variadic functions, so a
//! small C shim (`capi/shim/cfg.c`) reads the arguments and calls
//! non-variadic Rust functions. The exported names are Rust naked
//! functions that tail-jump into the shim (see `variadic.rs`), because a
//! Rust `cdylib` exports only symbols defined in Rust.
//!
//! # Execution model
//!
//! The Rust API is async. The C layer owns a multi-threaded Tokio runtime,
//! created by `ib_init` (or on the first call that needs it). A transaction
//! and a cursor keep the runtime they began with, and so does an index schema
//! through its transaction. `ib_shutdown` gives the runtime up, and it ends
//! with its last user: a handle that is open for longer keeps its threads.
//! Every C call that awaits runs on the calling thread with `block_on`. C callbacks (visitors, the logger) are therefore
//! called on the thread that made the C call, except for log messages
//! emitted by background tasks. A thread with little stack left gets a
//! larger one for the time of the call. A thread that is inside another
//! Tokio runtime can't wait for this one, so a helper thread runs the call
//! and its callbacks while the calling thread waits.
//!
//! # Ownership of handles
//!
//! Handles are pointers to boxed Rust objects; the rules are those of 1.0.6:
//!
//! | Handle | Created by | Freed by |
//! |---|---|---|
//! | `ib_trx_t` | `ib_trx_begin` | `ib_trx_commit`, `ib_trx_rollback` or `ib_trx_release` (each frees it, whatever it returns) |
//! | `ib_crsr_t` | `ib_cursor_open_*` | `ib_cursor_close`; `ib_cursor_truncate` frees it and sets `*ib_crsr = NULL` |
//! | `ib_tpl_t` | `ib_*_tuple_create`, `ib_tuple_get_cluster_key` | `ib_tuple_delete`; `ib_tuple_clear` returns the handle to use afterwards (here the same one) |
//! | `ib_tbl_sch_t` | `ib_table_schema_create` | `ib_table_schema_delete`, which also frees the index handles added with `ib_table_schema_add_index` |
//! | `ib_idx_sch_t` | `ib_table_schema_add_index` (owned by the table schema) or `ib_index_schema_create` | `ib_index_schema_delete` for the latter only; for the former it does nothing |
//! | `const char*` from `ib_cfg_get` | the library | valid until the variable is set again or `ib_shutdown` / `ib_cfg_shutdown` |
//! | `const char**` from `ib_cfg_get_all` | `malloc` | the caller, with `free`; the strings are static |
//! | `const void*` from `ib_col_get_value` | the tuple | valid until the column is set again or the tuple is cleared or deleted |
//!
//! A cursor or an index schema can still have a transaction that has ended.
//! Its calls are errors then, until the cursor is reset. In 1.0.6 they use
//! freed memory. The handle of the transaction itself is freed, as in 1.0.6.
//!
//! Several threads can use one transaction at the same time. The call that ends
//! it waits for a statement that runs in another thread. No call with the
//! `ib_trx_t` may begin once the ending call has begun: it would use freed
//! memory, and the library can't notice that. Every other handle must not be
//! used by two threads at once; distinct handles may.
//!
//! # Callbacks
//!
//! A schema visitor can call the library with the transaction of the visit,
//! which has the exclusive schema latch. It can also end the transaction, and
//! must not use the handle afterwards. A call with another transaction, or
//! with none, that opens a table or needs the latch waits for the visit, and so
//! for itself. The logger must not call the library: a message can come while
//! the engine holds locks. Both hang in 1.0.6, too.
//!
//! # Fork
//!
//! After `ib_init` a child process of `fork` must not use the library, only
//! `exec` or `_exit`: it has none of the background threads, and the files
//! belong to the parent.
//!
//! # Invalid arguments
//!
//! 1.0.6 checks few arguments: NULL handles and many out-of-range values
//! crash it or trip an assertion (`ut_a`). Here every pointer is checked:
//! a NULL handle, NULL out-pointer or non-UTF-8 name makes a call that
//! returns `ib_err_t` return `DB_INVALID_INPUT`, a call that returns a
//! handle return NULL, `ib_bool_t` calls return `IB_FALSE`, length calls
//! return `IB_SQL_NULL`, and `void` calls do nothing. Where 1.0.6 does
//! return an error code, the same code is returned (it comes from
//! `innodb::api`, which reproduces the 1.0.6 checks).
//!
//! # Panics
//!
//! No panic unwinds into C. Each entry point runs under `catch_unwind`; a
//! panic is reported through the logger and turned into `DB_ERROR` (or the
//! failure value of the function's return type, as above). 1.0.6 has no
//! panic handler callback, so there is none here. After a panic in a call that
//! changes something, the transaction can only be rolled back: `ib_trx_commit`
//! does that and returns an error.
//!
//! # Before `ib_startup` succeeds
//!
//! `ib_startup` starts the engine. Before it has succeeded (or after
//! `ib_shutdown`), calls that need an engine are delegated to
//! [`innodb::api::Engine::detached`], an engine with no storage: they
//! validate their arguments exactly as the Rust API does and then return
//! `DB_UNSUPPORTED`. (1.0.6 leaves such calls undefined.) Only the two calls for
//! the size of the buffer pool return `DB_ERROR`, because `DB_UNSUPPORTED` says
//! there that the kind of pool has a fixed size.
//!
//! # Differences from 1.0.6
//!
//! `capi/ctest/tests/api_diff.rs` runs one C program of API scenarios
//! against the original 1.0.6 library and against this one and requires
//! identical output. Where 1.0.6 crashes, hangs or has undefined
//! behaviour, this library returns an error code or does the evident
//! thing instead; those cases are listed (`EXCLUDED`) in that file.
//!
//! # Safety
//!
//! Every exported function is `unsafe`: pointers must be NULL or valid for
//! the access the 1.0.6 documentation describes, and handles must come
//! from this library and not have been freed.

#![allow(non_camel_case_types)]
#![allow(clippy::missing_safety_doc)]

mod cfg;
mod cursor;
mod lsn;
mod misc;
mod schema;
mod state;
mod trx;
mod tuple;
mod types;
mod variadic;

pub use cfg::*;
pub use cursor::*;
pub use lsn::*;
pub use misc::*;
pub use schema::*;
pub use trx::*;
pub use tuple::*;
pub use types::*;
pub use variadic::*;

#[cfg(test)]
mod tests;
