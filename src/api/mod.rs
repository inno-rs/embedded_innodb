//! The public Rust API: `innodb::api`.
//!
//! An async, idiomatic Rust form of the 111 `ib_*` functions of Embedded
//! InnoDB 1.0.6 (`include/api0api.h`), with the same semantics: the same
//! argument validation, error codes ([`DbErr`], exact `ib_err_t` values)
//! and enum values. Handles become owned types whose `Drop` does what the
//! matching `*_delete` / `*_close` / `ib_trx_release` call does. Methods
//! that may do I/O are `async` (the engine runs on Tokio); the synchronous
//! `extern "C"` ABI (crates `innodb-capi` / `innodb-capi-abi` under
//! `capi/`) wraps this module.
//!
//! The per-function contract is `docs/compat/API.md`.
//!
//! # Status
//!
//! The API surface is complete. [`Engine::startup`] starts the engine
//! (`srv::Srv`: data files, redo log and recovery, buffer pool,
//! transactions, dictionary, background tasks) and [`Engine::shutdown`]
//! stops it; the calls on tables, rows and transactions that are still
//! marked *unsupported* below return `DB_UNSUPPORTED`. Calls that
//! are pure in 1.0.6 (schema building and validation, tuples and typed
//! column access, configuration, error strings, enum conversions) are
//! fully implemented. Below, *real* marks an implemented call and
//! *unsupported* one that currently returns `DB_UNSUPPORTED` after doing
//! the validation 1.0.6 does before touching storage.
//!
//! # Mapping of the 111 `ib_*` functions
//!
//! | # | C function | Rust | Now |
//! |---|---|---|---|
//! | 1 | `ib_api_version` | [`api_version`] | real |
//! | 2 | `ib_init` | [`Config::new`] | real |
//! | 3 | `ib_startup` | [`Engine::startup`] | real |
//! | 4 | `ib_shutdown` | [`Engine::shutdown`] | real |
//! | 5 | `ib_cfg_var_get_type` | [`Config::var_get_type`] | real |
//! | 6 | `ib_cfg_set` (+ `ib_cfg_set_int/text/bool_on/bool_off/callback` macros) | [`Config::set`], [`Config::set_int`], …, [`Engine::cfg_set`] | real |
//! | 7 | `ib_cfg_get` | [`Config::get`], [`Engine::cfg_get`] | real |
//! | 8 | `ib_cfg_get_all` | [`Config::get_all`] | real |
//! | 9 | `ib_cfg_init` | [`Config::new`] | real |
//! | 10 | `ib_cfg_shutdown` | `Drop for Config` | real |
//! | 11 | `ib_trx_begin` | [`Engine::trx_begin`] | unsupported |
//! | 12 | `ib_trx_start` | [`Trx::start`] | unsupported |
//! | 13 | `ib_trx_state` | [`Trx::state`] | real |
//! | 14 | `ib_trx_release` | [`Trx::release`] | unsupported |
//! | 15 | `ib_trx_commit` | [`Trx::commit`] | unsupported |
//! | 16 | `ib_trx_rollback` | [`Trx::rollback`] | unsupported |
//! | 17 | `ib_savepoint_take` | [`Trx::savepoint_take`] | unsupported |
//! | 18 | `ib_savepoint_release` | [`Trx::savepoint_release`] | unsupported |
//! | 19 | `ib_savepoint_rollback` | [`Trx::savepoint_rollback`] | unsupported |
//! | 20 | `ib_table_lock` | [`Trx::table_lock`] | unsupported |
//! | 21 | `ib_table_schema_create` | [`TableSchema::new`] | real (COMPRESSED unsupported) |
//! | 22 | `ib_table_schema_add_col` (+ `ib_tbl_sch_add_*_col` macros) | [`TableSchema::add_col`], [`TableSchema::add_varchar_col`], … | real |
//! | 23 | `ib_table_schema_add_index` | [`TableSchema::add_index`] | real |
//! | 24 | `ib_table_schema_delete` | `Drop for TableSchema` | real |
//! | 25 | `ib_index_schema_create` | [`Trx::index_schema_create`] | unsupported |
//! | 26 | `ib_index_schema_add_col` | [`IndexBuilder::add_col`], [`IndexSchema::add_col`] | real |
//! | 27 | `ib_index_schema_set_clustered` | [`IndexBuilder::set_clustered`], [`IndexSchema::set_clustered`] | real |
//! | 28 | `ib_index_schema_set_unique` | [`IndexBuilder::set_unique`], [`IndexSchema::set_unique`] | real |
//! | 29 | `ib_index_schema_delete` | `Drop for IndexSchema` | real |
//! | 30 | `ib_table_create` | [`Trx::table_create`] | unsupported |
//! | 31 | `ib_table_rename` | [`Trx::table_rename`] | unsupported |
//! | 32 | `ib_table_drop` | [`Trx::table_drop`] | unsupported |
//! | 33 | `ib_table_truncate` | [`Engine::table_truncate`] | unsupported |
//! | 34 | `ib_table_get_id` | [`Engine::table_get_id`] | unsupported |
//! | 35 | `ib_index_create` | [`Trx::index_create`] | unsupported |
//! | 36 | `ib_index_drop` | [`Trx::index_drop`] | unsupported |
//! | 37 | `ib_index_get_id` | [`Engine::index_get_id`] | unsupported |
//! | 38 | `ib_database_create` | [`Engine::database_create`] | unsupported |
//! | 39 | `ib_database_drop` | [`Engine::database_drop`] | unsupported |
//! | 40 | `ib_schema_lock_shared` | [`Trx::schema_lock_shared`] | unsupported |
//! | 41 | `ib_schema_lock_exclusive` | [`Trx::schema_lock_exclusive`] | unsupported |
//! | 42 | `ib_schema_lock_is_exclusive` | [`Trx::schema_lock_is_exclusive`] | real |
//! | 43 | `ib_schema_lock_is_shared` | [`Trx::schema_lock_is_shared`] | real |
//! | 44 | `ib_schema_unlock` | [`Trx::schema_unlock`] | unsupported |
//! | 45 | `ib_table_schema_visit` | [`Trx::table_schema_visit`] ([`SchemaVisitor`]) | unsupported |
//! | 46 | `ib_schema_tables_iterate` | [`Trx::schema_tables_iterate`] | unsupported |
//! | 47 | `ib_cursor_open_table` | [`Engine::open_table`] | unsupported |
//! | 48 | `ib_cursor_open_table_using_id` | [`Engine::open_table_using_id`] | unsupported |
//! | 49 | `ib_cursor_open_index_using_id` | [`Engine::open_index_using_id`] | unsupported |
//! | 50 | `ib_cursor_open_index_using_name` | [`Cursor::open_index_using_name`] | real |
//! | 51 | `ib_cursor_reset` | [`Cursor::reset`] | real |
//! | 52 | `ib_cursor_close` | [`Cursor::close`], `Drop` | real |
//! | 53 | `ib_cursor_insert_row` | [`Cursor::insert_row`] | unsupported |
//! | 54 | `ib_cursor_update_row` | [`Cursor::update_row`] | unsupported |
//! | 55 | `ib_cursor_delete_row` | [`Cursor::delete_row`] | unsupported |
//! | 56 | `ib_cursor_read_row` | [`Cursor::read_row`] | unsupported |
//! | 57 | `ib_cursor_prev` | [`Cursor::prev`] | unsupported |
//! | 58 | `ib_cursor_next` | [`Cursor::next`] | unsupported |
//! | 59 | `ib_cursor_first` | [`Cursor::first`] | unsupported |
//! | 60 | `ib_cursor_last` | [`Cursor::last`] | unsupported |
//! | 61 | `ib_cursor_moveto` | [`Cursor::moveto`] | unsupported |
//! | 62 | `ib_cursor_attach_trx` | [`Cursor::attach_trx`] | real |
//! | 63 | `ib_cursor_set_match_mode` | [`Cursor::set_match_mode`] | real |
//! | 64 | `ib_cursor_set_simple_select` | [`Cursor::set_simple_select`] | real |
//! | 65 | `ib_cursor_truncate` | [`Cursor::truncate`] | unsupported |
//! | 66 | `ib_cursor_is_positioned` | [`Cursor::is_positioned`] | real |
//! | 67 | `ib_cursor_lock` | [`Cursor::lock`] | unsupported |
//! | 68 | `ib_cursor_set_lock_mode` | [`Cursor::set_lock_mode`] | unsupported |
//! | 69 | `ib_cursor_set_cluster_access` | [`Cursor::set_cluster_access`] | real |
//! | 70 | `ib_cursor_stmt_begin` | [`Cursor::stmt_begin`] | real |
//! | 71 | `ib_col_set_value` | [`Tuple::col_set_value`] | real |
//! | 72 | `ib_col_get_len` | [`Tuple::col_get_len`] | real |
//! | 73 | `ib_col_copy_value` | [`Tuple::col_copy_value`] | real |
//! | 74 | `ib_col_get_value` | [`Tuple::col_get_value`] | real |
//! | 75 | `ib_col_get_meta` | [`Tuple::col_get_meta`] | real |
//! | 76–83 | `ib_tuple_read_{i8,u8,i16,u16,i32,u32,i64,u64}` | [`Tuple::read_i8`] … [`Tuple::read_u64`] | real |
//! | 84 | `ib_tuple_read_float` | [`Tuple::read_float`] | real |
//! | 85 | `ib_tuple_read_double` | [`Tuple::read_double`] | real |
//! | 86–93 | `ib_tuple_write_{i8,i16,i32,i64,u8,u16,u32,u64}` | [`Tuple::write_i8`] … [`Tuple::write_u64`] | real |
//! | 94 | `ib_tuple_write_float` | [`Tuple::write_float`] | real |
//! | 95 | `ib_tuple_write_double` | [`Tuple::write_double`] | real |
//! | 96 | `ib_tuple_clear` | [`Tuple::clear`] | real |
//! | 97 | `ib_tuple_get_cluster_key` | [`Cursor::tuple_get_cluster_key`] | real |
//! | 98 | `ib_tuple_copy` | [`Tuple::copy_from`] | real |
//! | 99 | `ib_sec_search_tuple_create` | [`Cursor::sec_search_tuple_create`] | real |
//! | 100 | `ib_sec_read_tuple_create` | [`Cursor::sec_read_tuple_create`] | real |
//! | 101 | `ib_clust_search_tuple_create` | [`Cursor::clust_search_tuple_create`] | real |
//! | 102 | `ib_clust_read_tuple_create` | [`Cursor::clust_read_tuple_create`] | real |
//! | 103 | `ib_tuple_get_n_user_cols` | [`Tuple::n_user_cols`] | real |
//! | 104 | `ib_tuple_get_n_cols` | [`Tuple::n_cols`] | real |
//! | 105 | `ib_tuple_delete` | `Drop for Tuple` | real |
//! | 106 | `ib_set_client_compare` | [`Engine::set_client_compare`] | real (not yet used by comparisons) |
//! | 107 | `ib_logger_set` | none: the Rust API logs through `tracing`; the C ABI bridges a `tracing` subscriber to the C callback | by design |
//! | 108 | `ib_strerror` | [`strerror`], [`DbErr::message`] | real |
//! | 109 | `ib_status_get_i64` | [`Engine::status_get_i64`] | real |
//! | 110 | `ib_exec_sql` | [`Engine::exec_sql`] | unsupported (deferred, see ROADMAP) |
//! | 111 | `ib_exec_ddl_sql` | [`Engine::exec_ddl_sql`] | unsupported (deferred) |
//!
//! Cursors exist only once a table can be opened, so the cursor and tuple
//! constructors marked *real* are reachable today only from unit tests.

mod api0cfg;
mod api0cur;
mod api0eng;
mod api0err;
mod api0sch;
mod api0tpl;
mod api0trx;
mod api0types;

#[cfg(test)]
mod api0_tests;

pub use api0cfg::{
    CfgCallback, CfgFlag, CfgValue, Config, FILE_FORMATS, file_format_id,
};
pub use api0cur::Cursor;
pub use api0eng::{ClientCompare, Engine, STATUS_VARIABLES, default_compare};
pub use api0err::{DbErr, Error, Result, strerror, to_ib_err};
pub use api0sch::{
    ColumnDef, IndexBuilder, IndexColDef, IndexSchema, TableSchema,
    table_name_check,
};
pub use api0tpl::{Tuple, TupleKind};
pub use api0trx::{SchemaVisitor, Trx};
pub use api0types::*;
