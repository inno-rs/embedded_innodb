//! The public Rust API: `innodb::api`.
//!
//! An async, idiomatic Rust form of the `ib_*` functions of Embedded
//! InnoDB 1.0.6 (`include/api0api.h`; 110 of the 111), with the same
//! semantics: the same argument validation, error codes ([`DbErr`], exact
//! `ib_err_t` values) and enum values. Handles become owned types whose `Drop` does what the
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
//! stops it. Every call works with 1.0.6 semantics except those marked
//! *unsupported* below, which return `DB_UNSUPPORTED`. Calls that are
//! pure in 1.0.6 (schema building and validation, tuples and typed
//! column access, configuration, error strings, enum conversions) are
//! fully implemented. Below, *real* marks an implemented call and
//! *unsupported* one that currently returns `DB_UNSUPPORTED` after doing
//! the validation 1.0.6 does before touching storage.
//!
//! The C ABI is checked against the original library by a differential
//! suite (`cargo test -p innodb-capi-ctest --features c-oracle --test
//! api_diff`); it lists the few known differences and the cases where
//! 1.0.6 crashes or has undefined behaviour. Notable 1.0.6 behaviours
//! kept on purpose: table names given to `open_table`, `index_get_id`,
//! `index_schema_create`, `table_schema_visit`, `table_drop` and
//! `table_rename` are normalized to their last two components
//! ([`normalize_table_name`]); a unique [`Trx::index_create`] over
//! duplicate rows succeeds and leaves the index empty.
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
//! | 11 | `ib_trx_begin` | [`Engine::trx_begin`] | real |
//! | 12 | `ib_trx_start` | [`Trx::start`] | real |
//! | 13 | `ib_trx_state` | [`Trx::state`] | real |
//! | 14 | `ib_trx_release` | [`Trx::release`] | real |
//! | 15 | `ib_trx_commit` | [`Trx::commit`] | real |
//! | 16 | `ib_trx_rollback` | [`Trx::rollback`] | real |
//! | 17 | `ib_savepoint_take` | [`Trx::savepoint_take`] | real |
//! | 18 | `ib_savepoint_release` | [`Trx::savepoint_release`] | real |
//! | 19 | `ib_savepoint_rollback` | [`Trx::savepoint_rollback`] | real |
//! | 20 | `ib_table_lock` | [`Trx::table_lock`] | real |
//! | 21 | `ib_table_schema_create` | [`Engine::table_schema_create`], [`TableSchema::new`] | real |
//! | 22 | `ib_table_schema_add_col` (+ `ib_tbl_sch_add_*_col` macros) | [`TableSchema::add_col`], [`TableSchema::add_varchar_col`], … | real |
//! | 23 | `ib_table_schema_add_index` | [`TableSchema::add_index`] | real |
//! | 24 | `ib_table_schema_delete` | `Drop for TableSchema` | real |
//! | 25 | `ib_index_schema_create` | [`Trx::index_schema_create`] | real |
//! | 26 | `ib_index_schema_add_col` | [`IndexBuilder::add_col`], [`IndexSchema::add_col`] | real |
//! | 27 | `ib_index_schema_set_clustered` | [`IndexBuilder::set_clustered`], [`IndexSchema::set_clustered`] | real |
//! | 28 | `ib_index_schema_set_unique` | [`IndexBuilder::set_unique`], [`IndexSchema::set_unique`] | real |
//! | 29 | `ib_index_schema_delete` | `Drop for IndexSchema` | real |
//! | 30 | `ib_table_create` | [`Trx::table_create`], [`Trx::table_create_or_get`] | real |
//! | 31 | `ib_table_rename` | [`Trx::table_rename`] | real |
//! | 32 | `ib_table_drop` | [`Trx::table_drop`] | real |
//! | 33 | `ib_table_truncate` | [`Engine::table_truncate`] | real |
//! | 34 | `ib_table_get_id` | [`Engine::table_get_id`] | real |
//! | 35 | `ib_index_create` | [`Trx::index_create`] | real (clustered: unsupported) |
//! | 36 | `ib_index_drop` | [`Trx::index_drop`] | real |
//! | 37 | `ib_index_get_id` | [`Engine::index_get_id`] | real |
//! | 38 | `ib_database_create` | [`Engine::database_create`] | real |
//! | 39 | `ib_database_drop` | [`Engine::database_drop`] | real |
//! | 40 | `ib_schema_lock_shared` | [`Trx::schema_lock_shared`] | real |
//! | 41 | `ib_schema_lock_exclusive` | [`Trx::schema_lock_exclusive`] | real |
//! | 42 | `ib_schema_lock_is_exclusive` | [`Trx::schema_lock_is_exclusive`] | real |
//! | 43 | `ib_schema_lock_is_shared` | [`Trx::schema_lock_is_shared`] | real |
//! | 44 | `ib_schema_unlock` | [`Trx::schema_unlock`] | real |
//! | 45 | `ib_table_schema_visit` | [`Trx::table_schema_visit`] ([`SchemaVisitor`]) | real |
//! | 46 | `ib_schema_tables_iterate` | [`Trx::schema_tables_iterate`] | real |
//! | 47 | `ib_cursor_open_table` | [`Engine::open_table`] | real |
//! | 48 | `ib_cursor_open_table_using_id` | [`Engine::open_table_using_id`] | real |
//! | 49 | `ib_cursor_open_index_using_id` | [`Engine::open_index_using_id`] | real |
//! | 50 | `ib_cursor_open_index_using_name` | [`Cursor::open_index_using_name`] | real |
//! | 51 | `ib_cursor_reset` | [`Cursor::reset`] | real |
//! | 52 | `ib_cursor_close` | [`Cursor::close`], `Drop` | real |
//! | 53 | `ib_cursor_insert_row` | [`Cursor::insert_row`] | real |
//! | 54 | `ib_cursor_update_row` | [`Cursor::update_row`] | real |
//! | 55 | `ib_cursor_delete_row` | [`Cursor::delete_row`] | real |
//! | 56 | `ib_cursor_read_row` | [`Cursor::read_row`] | real |
//! | 57 | `ib_cursor_prev` | [`Cursor::prev`] | real |
//! | 58 | `ib_cursor_next` | [`Cursor::next`] | real |
//! | 59 | `ib_cursor_first` | [`Cursor::first`] | real |
//! | 60 | `ib_cursor_last` | [`Cursor::last`] | real |
//! | 61 | `ib_cursor_moveto` | [`Cursor::moveto`] ([`MovetoOutcome`]: the error and the comparison result) | real |
//! | 62 | `ib_cursor_attach_trx` | [`Cursor::attach_trx`] | real |
//! | 63 | `ib_cursor_set_match_mode` | [`Cursor::set_match_mode`] | real |
//! | 64 | `ib_cursor_set_simple_select` | [`Cursor::set_simple_select`] | real |
//! | 65 | `ib_cursor_truncate` | [`Cursor::truncate`] | real |
//! | 66 | `ib_cursor_is_positioned` | [`Cursor::is_positioned`] | real |
//! | 67 | `ib_cursor_lock` | [`Cursor::lock`] | real |
//! | 68 | `ib_cursor_set_lock_mode` | [`Cursor::set_lock_mode`] | real |
//! | 69 | `ib_cursor_set_cluster_access` | [`Cursor::set_cluster_access`] | real |
//! | 70 | `ib_cursor_stmt_begin` | [`Cursor::stmt_begin`] | real |
//! | 71 | `ib_col_set_value` | [`Tuple::col_set_value`] | real |
//! | 72 | `ib_col_get_len` | [`Tuple::col_get_len`] | real |
//! | 73 | `ib_col_copy_value` | [`Tuple::col_copy_value`] | real |
//! | 74 | `ib_col_get_value` | [`Tuple::col_get_value`] | real |
//! | 75 | `ib_col_get_meta` | [`Tuple::col_get_meta`], [`Tuple::col_get_meta_len`] | real |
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
//! | 106 | `ib_set_client_compare` | none: client types always compare as plain bytes, the default of 1.0.6 | removed |
//! | 107 | `ib_logger_set` | none: the Rust API logs through `tracing` (install a `tracing` subscriber to receive the messages); the C ABI bridges a `tracing` subscriber to the C callback | by design |
//! | 108 | `ib_strerror` | [`strerror`], [`DbErr::message`] | real |
//! | 109 | `ib_status_get_i64` | [`Engine::status_get_i64`] | real |
//! | 110 | `ib_exec_sql` | [`Engine::exec_sql`] | unsupported (deferred, see ROADMAP; 1.0.6 asserts on most input) |
//! | 111 | `ib_exec_ddl_sql` | [`Engine::exec_ddl_sql`] | unsupported (deferred) |
//!
//! Extensions, not in 1.0.6, for reads as of a past LSN
//! (`docs/design/read-at-lsn.md`): [`Engine::trx_begin_at_lsn`],
//! [`Engine::current_lsn`], [`Engine::readable_lsns`],
//! [`Engine::set_history_retention`], [`Engine::trim_history`],
//! [`Trx::commit_with_lsn`], [`Trx::as_of_lsn`].
//!
//! And for the size of the buffer pool: [`Engine::resize_buffer_pool`],
//! [`Engine::buffer_pool_limits`], [`Error::resize_error`].

mod api0cfg;
mod api0cur;
mod api0ddl;
mod api0eng;
mod api0err;
mod api0sch;
mod api0tpl;
mod api0trx;
mod api0types;

#[cfg(test)]
mod api0_tests;
#[cfg(test)]
mod api0ahead_tests;
#[cfg(test)]
mod api0cancel_tests;
#[cfg(test)]
mod api0change_tests;
#[cfg(test)]
mod api0commit_tests;
#[cfg(test)]
mod api0drop_tests;
#[cfg(test)]
mod api0fail_tests;
#[cfg(test)]
mod api0force_tests;
#[cfg(test)]
mod api0history_tests;
#[cfg(test)]
mod api0index_tests;
#[cfg(test)]
mod api0insert_tests;
#[cfg(test)]
mod api0key_tests;
#[cfg(test)]
mod api0lock_tests;
#[cfg(test)]
mod api0long_tests;
#[cfg(test)]
mod api0lsn_model_tests;
#[cfg(test)]
mod api0lsn_tests;
#[cfg(test)]
pub(crate) mod api0meet_tests;
#[cfg(test)]
mod api0names_tests;
#[cfg(test)]
mod api0old_pages_tests;
#[cfg(test)]
mod api0prefix_tests;
#[cfg(test)]
mod api0resize_tests;
#[cfg(test)]
mod api0rows_tests;
#[cfg(test)]
mod api0scan_tests;
#[cfg(all(test, innodb_shuttle))]
pub(crate) mod api0shuttle_tests;
#[cfg(test)]
mod api0truncated_tests;
#[cfg(test)]
mod api0try_tests;
#[cfg(test)]
mod api0turn_tests;
#[cfg(test)]
mod api0update_tests;

pub use api0cfg::{
    CfgCallback, CfgFlag, CfgValue, Config, FILE_FORMATS, file_format_id,
};
pub use api0cur::{Cursor, MovetoOutcome, poll_at_once};
pub(crate) use api0eng::TableMeta;
pub use api0eng::{Engine, STATUS_VARIABLES};
#[cfg(all(test, target_os = "linux"))]
pub(crate) use api0eng::{EngineInner, settings_from_env, srv_startup};
pub use api0err::{DbErr, Error, Result, strerror, to_ib_err};
pub use api0sch::{
    ColumnDef, IndexBuilder, IndexColDef, IndexSchema, TableSchema,
    normalize_table_name, table_name_check, table_schema_check,
};
pub use api0tpl::{Tuple, TupleKind};
pub use api0trx::{SchemaVisitor, Trx};
pub use api0types::*;

pub use crate::{buf::pool::ResizeError, trx::trx0purge::HistoryRetention};
