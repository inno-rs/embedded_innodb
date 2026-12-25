# Rust API design and ib_* mapping

> **Status: implemented.** The `innodb::api` module is the Rust form of 110
> of the 111 `ib_*` functions (its module docs map each one) and runs on the
> engine: startup and shutdown, transactions, DDL, cursors and rows, status. By
> decision, compressed tables, `exec_sql` and `exec_ddl_sql` return
> `DB_UNSUPPORTED`, as does `index_create` of a clustered index on an
> existing table.
> The function-by-function contract, including argument validation and error
> codes for each `ib_*` call, is specified in
> [`docs/compat/API.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/API.md).

## Principles

1. **Same semantics, Rust shape.** Every `ib_*` function has a Rust counterpart
   with identical behaviour — same validation, same error conditions, same locking
   and visibility — but expressed with ownership instead of handles that must be
   freed manually.
2. **The C ABI is a thin shim over the Rust API**, never the other way round. All
   logic lives in the Rust API so both surfaces conform identically.
3. **Errors are values.** Functions return `Result<T, Error>`, where `Error` maps
   1:1 onto `ib_err_t` (see [Error codes](errors.md)). `DB_END_OF_INDEX` and
   `DB_RECORD_NOT_FOUND` are errors too, so a scan ends with `Err`. SQL NULL is not an
   error: the typed getters return `Ok(None)`.
4. **Handles become owned types.** `ib_trx_t`, `ib_crsr_t`, `ib_tpl_t`,
   `ib_tbl_sch_t`, `ib_idx_sch_t` become `Trx`, `Cursor<'t>`, `Tuple`,
   `TableSchema`, `IndexSchema`. Their `Drop` impls do what `ib_*_close` /
   `ib_*_delete` / `ib_trx_release` would.
5. **Lifetimes encode the C rules.** A `Cursor<'t>` attached to a transaction
   borrows it, so a transaction cannot be committed while a cursor on it is still
   open; `ib_cursor_attach_trx` is a method that takes `&'t Trx`.
6. **One engine object.** C globals (`ib_init`, `ib_cfg_*`, `ib_startup`,
   `ib_shutdown`) become a `Config` and an `Engine` value. Only one engine per process may be
   started through the C ABI (as in 1.0.6); the Rust API allows several for
   testing, each with its own directory.

## Mapping by area

| Area | C functions | Rust |
|---|---|---|
| Lifecycle | `ib_init`, `ib_startup`, `ib_shutdown`, `ib_api_version` | `Config::new()`, `Engine::startup(config, format)`, `engine.shutdown(mode)` |
| Configuration | `ib_cfg_init/set/get/get_all/var_get_type/shutdown` | `Config::set`, `set_int`, `set_text`, `get`; `engine.cfg_set` and `cfg_get` while it runs; names and defaults from 1.0.6 |
| Transactions | `ib_trx_begin/start/commit/rollback/release/state`, `ib_savepoint_take/release/rollback` | `engine.trx_begin(level) -> Trx`; `trx.commit()`, `trx.rollback()`, `trx.savepoint_take(name)` |
| Schema locks | `ib_schema_lock_shared/exclusive/is_*`, `ib_schema_unlock` | `trx.schema_lock_shared()`, `trx.schema_lock_exclusive()`, `trx.schema_unlock()` |
| Databases & tables | `ib_database_create/drop`, `ib_table_create/drop/rename/truncate/get_id`, `ib_table_lock` | `Trx`: create, drop and rename a table, and lock it; `Engine`: databases, `table_truncate`, `table_get_id` |
| Schema building | `ib_table_schema_create/add_col/add_index/delete/visit`, `ib_index_schema_*` | `TableSchema`, `IndexSchema`, `IndexBuilder` |
| Indexes | `ib_index_create/drop/get_id` | `trx.index_create(&schema)`, `trx.index_drop(id)`, `engine.index_get_id(table, index)` |
| Cursors | `ib_cursor_open_table/_using_id`, `ib_cursor_open_index_using_id/_name`, `ib_cursor_close/reset/attach_trx` | `engine.open_table(name, Some(&trx)) -> Cursor`, `cursor.open_index_using_name(name)` |
| Positioning | `ib_cursor_first/last/next/prev/moveto`, `ib_cursor_is_positioned`, `ib_cursor_set_match_mode` | `cursor.first()`, `cursor.moveto(&key, SrchMode::Ge)` |
| DML | `ib_cursor_insert_row/update_row/delete_row/read_row` | `cursor.insert_row(&row)`, `cursor.update_row(&old, &new)`, `cursor.delete_row()`, `cursor.read_row(&mut row)` |
| Cursor locking | `ib_cursor_lock`, `ib_cursor_set_lock_mode`, `ib_cursor_set_cluster_access`, `ib_cursor_set_simple_select`, `ib_cursor_stmt_begin` | methods on `Cursor` |
| Tuples | `ib_clust/sec_read/search_tuple_create`, `ib_tuple_*`, `ib_col_*` | `Tuple` with typed `read_u32`/`write_i64`, and `col_set_value`/`col_get_value` |
| Iteration | `ib_schema_tables_iterate` | `trx.schema_tables_iterate` |
| Misc | `ib_strerror`, `ib_status_get_i64`, `ib_logger_set` | `Error: Display`, `engine.status_get_i64(name)`, logging via `tracing` |

The exact list — including the SQL-ish `ib_exec_sql`/`ib_exec_ddl_sql` entry
points and their support status — is in `API.md`.

## Example

[Getting started](../getting-started.md#using-the-library) has a complete program that
creates a table, writes rows and reads them back.
