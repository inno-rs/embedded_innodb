# Rust API design and ib_* mapping

> **Status: surface defined, storage pending.** The `innodb::api` module
> declares the Rust form of all 111 `ib_*` functions (its module docs map each
> one). Pure calls — schema building and validation, tuples and typed column
> access, configuration, error codes — work today. Calls that need storage,
> starting with `Engine::startup`, return `DB_UNSUPPORTED` until the layers
> below exist. `api::api0kv::KeyValueStore` is an internal test facade and is
> not part of the public surface.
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
   1:1 onto `ib_err_t` (see [Error codes](errors.md)). Status-like successes
   (`DB_END_OF_INDEX`, `DB_RECORD_NOT_FOUND`) are modelled as `Ok` values where the
   C API treats them as normal outcomes of a call, and as errors otherwise —
   `API.md` fixes the choice per function.
4. **Handles become owned types.** `ib_trx_t`, `ib_crsr_t`, `ib_tpl_t`,
   `ib_tbl_sch_t`, `ib_idx_sch_t` become `Trx`, `Cursor<'t>`, `Tuple`,
   `TableSchema`, `IndexSchema`. Their `Drop` impls do what `ib_*_close` /
   `ib_*_delete` / `ib_trx_release` would.
5. **Lifetimes encode the C rules.** A `Cursor<'t>` attached to a transaction
   borrows it, so a transaction cannot be committed while a cursor on it is still
   open; `ib_cursor_attach_trx` becomes a method that takes `&'t Trx`.
6. **One engine object.** C globals (`ib_init`, `ib_cfg_*`, `ib_startup`,
   `ib_shutdown`) become an `Engine` value. Only one engine per process may be
   started through the C ABI (as in 1.0.6); the Rust API allows several for
   testing, each with its own directory.

## Mapping by area

| Area | C functions | Rust shape (planned) |
|---|---|---|
| Lifecycle | `ib_init`, `ib_startup`, `ib_shutdown`, `ib_api_version` | `Config` → `Engine::startup(cfg)` → `engine.shutdown(mode)` |
| Configuration | `ib_cfg_init/set/get/get_all/var_get_type/shutdown` | `Config::set(name, value)`, typed getters; names and defaults from 1.0.6 |
| Transactions | `ib_trx_begin/start/commit/rollback/release/state`, `ib_savepoint_take/release/rollback` | `engine.trx_begin(level) -> Trx`; `trx.commit()`, `trx.rollback()`, `trx.savepoint(name)` |
| Schema locks | `ib_schema_lock_shared/exclusive/is_*`, `ib_schema_unlock` | `trx.lock_schema_shared()` / `exclusive()` guards |
| Databases & tables | `ib_database_create/drop`, `ib_table_create/drop/rename/truncate/get_id`, `ib_table_lock` | methods on `Trx` |
| Schema building | `ib_table_schema_create/add_col/add_index/delete/visit`, `ib_index_schema_*` | builder types `TableSchema`, `IndexSchema` |
| Indexes | `ib_index_create/drop/get_id` | methods on `Trx` |
| Cursors | `ib_cursor_open_table/_using_id`, `ib_cursor_open_index_using_id/_name`, `ib_cursor_close/reset/attach_trx` | `trx.open_table(name) -> Cursor`, `cursor.open_index(name)` |
| Positioning | `ib_cursor_first/last/next/prev/moveto`, `ib_cursor_is_positioned`, `ib_cursor_set_match_mode` | `cursor.first()`, `cursor.moveto(&key, SearchMode::Ge)` |
| DML | `ib_cursor_insert_row/update_row/delete_row/read_row` | `cursor.insert(&tpl)`, `cursor.update(&old, &new)`, `cursor.delete()`, `cursor.read(&mut tpl)` |
| Cursor locking | `ib_cursor_lock`, `ib_cursor_set_lock_mode`, `ib_cursor_set_cluster_access`, `ib_cursor_set_simple_select`, `ib_cursor_stmt_begin` | methods on `Cursor` |
| Tuples | `ib_clust/sec_read/search_tuple_create`, `ib_tuple_*`, `ib_col_*` | `Tuple` with typed `read_u32`/`write_i64`/`set`/`get` |
| Iteration | `ib_schema_tables_iterate` | iterator over table names |
| Misc | `ib_strerror`, `ib_status_get_i64`, `ib_logger_set`, `ib_set_client_compare` | `Error: Display`, `engine.status(name)`, logging via `tracing`, custom comparator trait |

The exact list — including the SQL-ish `ib_exec_sql`/`ib_exec_ddl_sql` entry
points and their support status — is in `API.md`.

## Example (planned)

Reading every row of a table in primary key order:

```rust,ignore
let trx = engine.trx_begin(TrxLevel::RepeatableRead)?;
let mut cur = trx.open_table("test/t1")?;
let mut tpl = cur.clust_read_tuple()?;

let mut more = cur.first()?;          // false == DB_END_OF_INDEX
while more {
    cur.read(&mut tpl)?;
    let c1 = tpl.read_u32(0)?;
    let c2 = tpl.get(1)?;             // Option<&[u8]>, None for SQL NULL
    println!("{c1} {:?}", c2);
    more = cur.next()?;
}
drop(cur);
trx.commit()?;
```
