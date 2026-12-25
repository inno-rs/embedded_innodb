# Embedded InnoDB 1.0.6 public C API: compatibility inventory

**Reference:** Embedded InnoDB 1.0.6 (version string `1.0.6.6750`, `IB_API_VERSION` 3.0.0).
Source: https://github.com/nextgres/oss-embedded-innodb, commit `20f627d05773b6fdc7eb25059882e10e96dc6525`.
The files used are `include/api0api.h` (2280 lines), `include/db0err.h`, `api/api0api.c`, `api0cfg.c`, `api0misc.c`, `api0sql.c`, `api0status.c` and `api0ucode.c`.
**HailDB comparison:** https://github.com/nextgres/oss-haildb, commit `eb63370df70f6c85ba5af6522a0d11d29a0ff09f` (`haildb.h`).

**License note:** the reference code is GPLv2 (Innobase Oy / Oracle). This document **summarizes** behaviour. It does not copy it. The only text taken over is one-line C prototypes, enum and constant values, and short `ib_strerror` message strings, because the C ABI and observable behaviour depend on them. No function bodies are reproduced.

**Rust tree surveyed:** `src/` of this worktree (about 38.8k lines). Modules: `api/api0kv.rs`, `srv/srv0srv.rs`, `innodb/innodb0types.rs`, `trx/*`, `dict/*`, `row/row0ins.rs`, `btr/*`, `lock/*`, `que/*`, `data/*`, and the others.

**Rust API:** the public module `innodb::api` (`src/api/`) now declares a Rust counterpart for 110 of the 111 functions (all but `ib_set_client_compare`); its module documentation maps every function to its Rust item and says whether it is implemented or still returns `DB_UNSUPPORTED`. The status columns below describe the engine as surveyed for this inventory and are not updated per call.

## How to read the tables

* **Rust**: status of the *API-level* entry point. "Building blocks" are noted separately in the Layers column, not counted as status.
  * `exists`: an equivalent Rust function with comparable semantics is implemented (no `todo!` or `unimplemented!`).
  * `partial`: a Rust function plays the role of this API call, but it is incomplete, a stub (for example it returns `Ok` and does nothing), or its semantics differ materially.
  * `missing`: nothing in Rust plays this role. Internal layers it would need may exist.
* **C ABI**: 110 of the 111 functions are exported (all but `ib_set_client_compare`) by the `innodb-capi` crate (`capi/`, header `capi/include/innodb.h`) with the 1.0.6 names, signatures and error codes, delegating to `innodb::api`; each behaves as its Rust API counterpart does today. See the book chapter "C ABI". This is not repeated per row.
* **Layers** are the internal subsystems the C implementation drives. `os`, `fil`, `buf`, `mtr/log`, `fsp`, `btr/pcur`, `page/rem`, `dict`, `row`, `trx`, `undo`, `mvcc` (read view), `lock`, `recv` (recovery), `srv`, and `pars/que` (SQL graph) are used as defined in the task. `row` includes `row0merge`/`ddl0ddl` for DDL. `data` covers dtuple/dfield.
* Errors: an "asserts" note means the C code uses `ut_a()` (process abort) rather than returning an error. A compatible port must decide whether to reproduce that.

### Rust layer availability (summary, for the Layers column)

| Layer | Rust status | Main Rust symbols |
|---|---|---|
| os | partial | `os::os0file::{os_file_create, os_file_read, os_file_write, os_file_fsync, ...}` |
| fil | partial | `fil::fil0fil::Fil::{space_create, node_create}` |
| buf | partial | `buf::buf0buf::BufPool`, `buf0lru`, `buf0flu`, `buf0dblwr` |
| mtr/log | partial | `mtr::mtr0mtr::Mtr`, `log::log0log::Log` (no recovery) |
| fsp | partial | `fsp::fsp0fsp` |
| btr/pcur | partial | `btr::btr0cur::BTreeCursor::{search_to_nth_level, optimistic_insert, pessimistic_insert, del_mark_set_cluster_rec}` (`attach_half_pages` has a `todo!`); `btr::btr0pcur::{move_to_next, move_to_prev}` |
| page/rem | partial | `page::page0page`, `page::page0cur`, `rem::rem0rec`, `rem::rem0cmp::cmp_dtuple_rec*` |
| data | partial | `data::data0data::{DTuple, DField}`; `data::data0types::DATA_*` |
| dict | partial (in-memory cache only, no SYS_* tables, no DDL) | `dict::dict0dict::DictSys::{table_add_to_cache, table_get_on_id_in_cache, table_check_if_in_cache, index_find_on_id}`; `dict::dict0mem::DictTable::{add_col, add_system_columns}` |
| row | stub | `row::row0ins::RowInsert::{index_entry_low, index}` return `Ok(())` without doing anything; no row0sel/row0upd/row0merge |
| trx | partial skeleton | `trx::trx0trx::Trx` (id, wait lock, lock set). No begin, commit, rollback, isolation level or savepoints |
| undo | partial | `trx::trx0undo`, `trx::trx0rec` |
| mvcc | missing | no read view |
| lock | done (L9 lock system; callers pending) | `lock::lock0lock::LockSys`: table and record locks, async waits with timeout, deadlock detection, B-tree lock moves |
| recv | missing | none |
| srv | minimal | `srv::srv0srv::{Config, Innodb::start}` |
| pars/que | types only | `que::que0types` (no parser and no SQL evaluation) |

## Summary counts

| Group | Functions | missing | partial | exists |
|---|---:|---:|---:|---:|
| 1. Startup / shutdown / config | 10 | 9 | 1 | 0 |
| 2. Transactions, savepoints, table lock | 10 | 10 | 0 | 0 |
| 3. Schema / DDL | 26 | 26 | 0 | 0 |
| 4. Cursor | 24 | 18 | 6 | 0 |
| 5. Tuple / column access | 35 | 35 | 0 | 0 |
| 6. Misc (logger, status, SQL, errors, compare hook) | 6 | 6 | 0 | 0 |
| **Total** | **111** | **104** | **7** | **0** |

Other symbols, counted separately:
* 1 exported data symbol: `ib_client_compare`.
* 11 function-like macros.
* 45 `ib_err_t` codes.
* 36 config variables.
* 41 status variables.

The 111 includes `ib_cfg_init`, `ib_cfg_shutdown`, `ib_exec_sql` and `ib_exec_ddl_sql`. All four are declared in the 1.0.6 public header, but HailDB later made them internal.

---

## 1. Startup / shutdown / configuration (10)

| # | C signature | Semantics (1.0.6) | Layers | Rust |
|---|---|---|---|---|
| 1 | `ib_u64_t ib_api_version(void)` | Returns `(CURRENT<<32)\|(REVISION<<16)\|AGE` = `(3<<32)\|0\|0` = `0x0000000300000000`. | — | missing |
| 2 | `ib_err_t ib_init(void)` | Must be called first. Calls `ut_mem_init()`, sets the logger to `fprintf`/`stderr`, then calls `ib_cfg_init()` (installs the default config). Only `ib_cfg_*` may be called between `ib_init` and `ib_startup`. Returns the `ib_cfg_init` result (always `DB_SUCCESS`). | srv | missing |
| 3 | `ib_err_t ib_startup(const char* format)` | `format` is a file-format name ("Antelope"/"Barracuda") or NULL (=0, Antelope). An unknown name gives `DB_UNSUPPORTED`. Otherwise it sets `srv_file_format` and runs `innobase_start_or_create()`, which creates or opens the data files and redo logs, runs crash recovery, starts the background threads, and recreates the logs if they were deleted after a clean shutdown. | os, fil, buf, mtr/log, fsp, dict, trx, undo, recv, srv, lock | **partial**: `srv::srv0srv::Innodb::start`. It only registers the `ib_logfile0` space and file node, with no data files, recovery, dictionary bootstrap or threads. Config is the struct `srv::srv0srv::Config` |
| 4 | `ib_err_t ib_shutdown(ib_shutdown_t flag)` | Calls `ib_cfg_shutdown()` (logs on error and continues), resets the format, then `innobase_shutdown(flag)`. The flag controls purge/ibuf merge and buffer-pool flush (see `ib_shutdown_t`). At the end, `srv_var_init()` resets the srv globals. For example, `max_dirty_pages_pct` becomes 90 for a later restart in the same process. | srv, buf, mtr/log, trx, undo, fil | missing |
| 5 | `ib_err_t ib_cfg_var_get_type(const char* name, ib_cfg_type_t* type)` | Case-insensitive lookup (`strcasecmp`). Returns `DB_SUCCESS` or `DB_NOT_FOUND`. Mutex-protected. | srv | missing |
| 6 | `ib_err_t ib_cfg_set(const char* name, ...)` | Variadic. The type of the single value argument comes from the variable type: `ib_bool_t`, `ulint`, `ulong`, `const char*` or `ib_cb_t`. Errors: `DB_NOT_FOUND` (unknown name). `DB_READONLY` (the variable is `READONLY`, or `READONLY_AFTER_STARTUP` and the server was started). `DB_INVALID_INPUT` (out of min/max range, or a failed parse/validation). Strings are **not copied**: the caller owns them. | srv (+ the owning subsystem globals) | missing (`srv0srv::Config` has 6 fixed fields and no by-name set) |
| 7 | `ib_err_t ib_cfg_get(const char* name, void* value)` | Writes the value into `*value`. For text variables it returns a pointer to internal storage. Returns `DB_NOT_FOUND` for an unknown name. Note that `adaptive_hash_index` is reported **inverted** (see §8). | srv | missing |
| 8 | `ib_err_t ib_cfg_get_all(const char*** names, ib_u32_t* names_num)` | `malloc`s an array of the 36 names (in table order). The caller `free()`s the array but not the strings. Returns `DB_OUT_OF_MEMORY` if allocation fails. | — | missing |
| 9 | `ib_err_t ib_cfg_init(void)` | Copies the default table, initializes the cfg mutex, and applies the defaults listed in §8. Called by `ib_init`. Public in 1.0.6. | srv | missing |
| 10 | `ib_err_t ib_cfg_shutdown(void)` | Zeroes the cfg table and frees the mutex. Called by `ib_shutdown`. Public in 1.0.6. | srv | missing |

## 2. Transactions, savepoints, table lock (10)

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 11 | `ib_trx_t ib_trx_begin(ib_trx_level_t ib_trx_level)` | Allocates a client trx and starts it at the given isolation level. Returns the handle. Asserts that the start succeeds. | trx, undo, srv | missing (`trx::trx0trx::Trx::new(TrxId)` exists only as a data holder) |
| 12 | `ib_err_t ib_trx_start(ib_trx_t ib_trx, ib_trx_level_t ib_trx_level)` | Restarts a handle that is in the `TRX_NOT_STARTED` state, typically after the deadlock detector rolled it back. Returns `DB_ERROR` if the handle is already active. Asserts that the level is in 0..3. | trx | missing |
| 13 | `ib_trx_state_t ib_trx_state(ib_trx_t ib_trx)` | Returns `trx->conc_state` cast directly to the enum (NOT_STARTED=0, ACTIVE=1, COMMITTED_IN_MEMORY=2, PREPARED=3). | trx | missing (the `trx::trx0types::TrxStatus` enum exists but no API uses it) |
| 14 | `ib_err_t ib_trx_release(ib_trx_t ib_trx)` | Frees the handle (`trx_free_for_client`). Use it on a handle that was rolled back by deadlock or timeout. Returns `DB_SUCCESS`. | trx | missing |
| 15 | `ib_err_t ib_trx_commit(ib_trx_t ib_trx)` | Commits, releases the schema latch, frees the handle and wakes the master thread. Always returns `DB_SUCCESS` (internal failure asserts). | trx, undo, mtr/log, lock, dict, srv | missing |
| 16 | `ib_err_t ib_trx_rollback(ib_trx_t ib_trx)` | Full rollback (`trx_general_rollback`), schema unlock, frees the handle, wakes the master thread. Returns `DB_SUCCESS`. | trx, undo, row, lock, dict | missing |
| 17 | `void ib_savepoint_take(ib_trx_t ib_trx, const void* name, ib_ulint_t name_len)` | Binary-compares the name and replaces any existing savepoint with the same name. Asserts that trx is non-NULL, name is non-NULL, `name_len>0`, and the trx is started. | trx, undo | missing (`Mtr::rollback_to_savepoint` is mtr-level only and unrelated) |
| 18 | `ib_err_t ib_savepoint_release(ib_trx_t ib_trx, const void* name, ib_ulint_t name_len)` | Removes the named savepoint. Returns `DB_SUCCESS` or `DB_NO_SAVEPOINT`. | trx | missing |
| 19 | `ib_err_t ib_savepoint_rollback(ib_trx_t ib_trx, const void* name, ib_ulint_t name_len)` | Partial rollback to the savepoint. Later savepoints are freed. **Locks are not released.** With `name==NULL`, rolls back to the first savepoint. Errors: `DB_ERROR` (trx not started, which is also logged) and `DB_NO_SAVEPOINT`. | trx, undo, row | missing |
| 20 | `ib_err_t ib_table_lock(ib_trx_t ib_trx, ib_id_t table_id, ib_lck_mode_t ib_lck_mode)` | Takes a table lock through a dummy select graph. **Only IS or IX are allowed (asserts otherwise).** Returns `DB_TABLE_NOT_FOUND` if the table is unknown. Can return lock errors such as `DB_LOCK_WAIT` or `DB_DEADLOCK`. The trx must be started. | lock, dict, pars/que, trx | missing (building block `LockSys::table_create`) |

## 3. Schema / DDL (26)

Table names are `"db/table"`. `ib_table_name_check` requires exactly one `/`, a length of at least 2, and no leading or trailing `/`, `./` or `../`. A bad name gives `DB_DATA_MISMATCH`. On Windows, names are lowercased. Calls that need the dictionary latch in **exclusive** mode return `DB_SCHEMA_NOT_LOCKED` without it.

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 21 | `ib_err_t ib_table_schema_create(const char* name, ib_tbl_sch_t* ib_tbl_sch, ib_tbl_fmt_t ib_tbl_fmt, ib_ulint_t page_size)` | Builds an in-memory table definition and normalizes the name. `page_size` is ignored (set to 0) unless the format is COMPRESSED. A compressed page size of 1/2/4/8/16 KiB needs `file_per_table` and a Barracuda format, else `DB_UNSUPPORTED`. COMPRESSED gives `DB_UNSUPPORTED` in builds without `WITH_ZIP`. Other errors: `DB_DATA_MISMATCH` (bad name) and `DB_OUT_OF_MEMORY`. | dict | missing |
| 22 | `ib_err_t ib_table_schema_add_col(ib_tbl_sch_t ib_tbl_sch, const char* name, ib_col_type_t ib_col_type, ib_col_attr_t ib_col_attr, ib_u16_t client_type, ib_ulint_t len)` | Errors: `DB_DUPLICATE_KEY` (name already used, case-insensitive). `DB_ERROR` when the name is longer than 192, VARCHAR/CHAR/BINARY has `len==0`, INT `len` is not 1/2/4/8, FLOAT is not 4, DOUBLE is not 8, or the schema is already bound to a table. `DB_OUT_OF_MEMORY`. | dict, data | missing (`dict::dict0mem::DictTable::add_col` is an internal building block) |
| 23 | `ib_err_t ib_table_schema_add_index(ib_tbl_sch_t ib_tbl_sch, const char* name, ib_idx_sch_t* ib_idx_sch)` | Creates an index definition owned by the table schema. Errors: `DB_INVALID_INPUT` for the name `GEN_CLUST_INDEX`, `DB_DUPLICATE_KEY` for an existing name, `DB_ERROR` (schema already bound to a table), `DB_OUT_OF_MEMORY`. Quirk: an `else` is missing after the bound-table check, so a bound schema still gets the index added even though the call returns `DB_ERROR`. | dict | missing |
| 24 | `void ib_table_schema_delete(ib_tbl_sch_t ib_tbl_sch)` | Frees the schema and the index schemas it owns. Drops the table handle count if the schema is bound to a table. | dict | missing |
| 25 | `ib_err_t ib_index_schema_create(ib_trx_t ib_usr_trx, const char* name, const char* table_name, ib_idx_sch_t* ib_idx_sch)` | Creates a standalone index definition on an existing table, for use with `ib_index_create`. Errors: `DB_SCHEMA_NOT_LOCKED` (X latch required), `DB_INVALID_INPUT` (`GEN_CLUST_INDEX`), `DB_TABLE_NOT_FOUND`, `DB_DUPLICATE_KEY` (index name exists), `DB_OUT_OF_MEMORY`. | dict | missing |
| 26 | `ib_err_t ib_index_schema_add_col(ib_idx_sch_t ib_idx_sch, const char* name, ib_ulint_t prefix_len)` | Errors: `DB_COL_APPEARS_TWICE_IN_INDEX`, `DB_NOT_FOUND` (no such column), `DB_SCHEMA_ERROR` (a prefix is not allowed for this column type), `DB_OUT_OF_MEMORY`. | dict | missing |
| 27 | `ib_err_t ib_index_schema_set_clustered(ib_idx_sch_t ib_idx_sch)` | Marks the index clustered and unique. Clears the clustered flag on any previous clustered index of the same table schema. Returns `DB_SUCCESS`. | dict | missing |
| 28 | `ib_err_t ib_index_schema_set_unique(ib_idx_sch_t ib_idx_sch)` | Sets unique. Returns `DB_SUCCESS`. | dict | missing |
| 29 | `void ib_index_schema_delete(ib_idx_sch_t ib_idx_sch)` | Frees a standalone index schema. Asserts that it is not owned by a table schema. | dict | missing |
| 30 | `ib_err_t ib_table_create(ib_trx_t ib_trx, const ib_tbl_sch_t ib_tbl_sch, ib_id_t* id)` | Needs the X schema latch (`DB_SCHEMA_NOT_LOCKED`). If the table exists, returns **`DB_TABLE_IS_BEING_USED`** and sets `*id` to the existing id. `DB_SCHEMA_ERROR` for no columns or an index with no columns. Creates the table via `ddl_create_table`, then the clustered index (or `GEN_CLUST_INDEX` with DB_ROW_ID when none is given), then the secondary indexes. Upgrades the system file-format tag and returns the table id. | dict, row(ddl/merge), fsp, fil, btr, trx, undo, lock, mtr/log | missing |
| 31 | `ib_err_t ib_table_rename(ib_trx_t ib_trx, const char* old_name, const char* new_name)` | Takes the X schema latch if it is not held (an error if a shared latch is held). Then `ddl_rename_table` (dictionary rows plus the .ibd file rename). | dict, row(ddl), fil, trx, lock | missing |
| 32 | `ib_err_t ib_table_drop(ib_trx_t trx, const char* name)` | Needs the X latch (`DB_SCHEMA_NOT_LOCKED`). Then `ddl_drop_table`, which can return `DB_TABLE_NOT_FOUND`. | dict, row(ddl), fil, fsp, trx, lock | missing |
| 33 | `ib_err_t ib_table_truncate(const char* table_name, ib_id_t* table_id)` | Self-contained: uses its own SERIALIZABLE trx, X schema latch, an X table lock and `ddl_truncate_table`. Returns the new table id. On success it releases its trx; on failure it rolls back. `DB_TABLE_NOT_FOUND`. | dict, row(ddl), fsp, fil, btr, lock, trx | missing |
| 34 | `ib_err_t ib_table_get_id(const char* table_name, ib_id_t* table_id)` | Looks the name up in the dictionary (loading it if needed) under the dict mutex. Returns `DB_SUCCESS` or `DB_TABLE_NOT_FOUND`. | dict | missing (building block `DictSys::table_check_if_in_cache`) |
| 35 | `ib_err_t ib_index_create(ib_idx_sch_t ib_idx_sch, ib_id_t* index_id)` | Needs the X latch on the trx the index schema was created with. A clustered definition triggers a full table rebuild (clone into a temp table, copy rows, rename); a secondary one goes through `row_merge` create, build and rename. Returns `index_id = (table_id<<32)\|index_id`. Lock errors are possible, and on failure the index is dropped. | row(merge/ddl), dict, btr, lock, trx, undo, mtr/log | missing |
| 36 | `ib_err_t ib_index_drop(ib_trx_t trx, ib_id_t index_id)` | Needs the X latch. The high 32 bits of `index_id` give the table id and the low 32 bits the index id. Returns `DB_TABLE_NOT_FOUND` if the table or index is unknown, otherwise the `ddl_drop_index` result. **Differs on purpose:** 1.0.6 takes no table lock, so a running change can write into the freed tree. Here the call waits for an X lock on the table, with the schema latch released, and can return `DB_LOCK_WAIT_TIMEOUT` or `DB_DEADLOCK`. The index is then as before. 1.0.6 commits the transaction; here a rollback brings the index back, and others can't change the table before the transaction ends. | dict, row(ddl), btr, fsp, lock | missing |
| 37 | `ib_err_t ib_index_get_id(const char* table_name, const char* index_name, ib_id_t* index_id)` | Returns the packed `(table_id<<32)\|index_id`, or `DB_TABLE_NOT_FOUND` if the table or index is missing. | dict | missing (building block `DictSys::index_find_on_id`) |
| 38 | `ib_bool_t ib_database_create(const char* dbname)` | **Returns `ib_bool_t`, not `ib_err_t`.** `IB_FALSE` if the name contains a path separator. With `file_per_table` it does `fil_mkdir(dbname)`, otherwise returns `IB_TRUE`. | fil, os | missing |
| 39 | `ib_err_t ib_database_drop(const char* dbname)` | `DB_INVALID_INPUT` for an empty name. Appends `/`, then drops every table of the database in its own SERIALIZABLE trx (commits on success, rolls back on error). Runs `fil_rmdir` when `file_per_table` is on. | dict, row(ddl), fil, os, trx | missing |
| 40 | `ib_err_t ib_schema_lock_shared(ib_trx_t ib_trx)` | Freezes the dictionary (S latch) if the trx holds no latch or already holds S. **Always returns `DB_SUCCESS`**, even when it holds X and does nothing. | dict, trx | missing |
| 41 | `ib_err_t ib_schema_lock_exclusive(ib_trx_t ib_trx)` | Takes the X dict latch (`dict_lock_data_dictionary`) if no latch or X is held. Returns `DB_SCHEMA_NOT_LOCKED` if S is held. | dict, trx | missing |
| 42 | `ib_bool_t ib_schema_lock_is_exclusive(const ib_trx_t ib_trx)` | `trx->dict_operation_lock_mode == RW_X_LATCH`. | trx | missing |
| 43 | `ib_bool_t ib_schema_lock_is_shared(const ib_trx_t ib_trx)` | `== RW_S_LATCH`. | trx | missing |
| 44 | `ib_err_t ib_schema_unlock(ib_trx_t ib_trx)` | Releases the X or S latch. Returns `DB_SCHEMA_NOT_LOCKED` if none is held. | dict, trx | missing |
| 45 | `ib_err_t ib_table_schema_visit(ib_trx_t ib_trx, const char* name, const ib_schema_visitor_t* visitor, void* arg)` | Needs the X latch. Calls `table(name, fmt, page_size, n_cols, n_indexes)`, then `table_col` for each user column, then `index`/`index_col` for each index. The `visitor->version` setting limits which callbacks run. A non-zero return from a callback aborts the walk and gives `DB_ERROR`. Also `DB_TABLE_NOT_FOUND` and `DB_SCHEMA_NOT_LOCKED`. `page_size` is 0 unless the table is compressed, and then in **bytes** (`(PAGE_ZIP_MIN_SIZE >> 1) << ssize`, 1024..16384), while `ib_table_schema_create` takes KiB; the Rust port reports it the same way. | dict | missing |
| 46 | `ib_err_t ib_schema_tables_iterate(ib_trx_t ib_trx, ib_schema_visitor_table_all_t visitor, void* arg)` | Needs the X latch. Scans `SYS_TABLES` with a cursor and calls `visitor(arg, name, name_len)` for each row; a non-zero return stops the scan. `DB_END_OF_INDEX` becomes `DB_SUCCESS`. | dict, row(sel), btr/pcur, mvcc, trx | missing |

## 4. Cursor (24)

The cursor wraps `row_prebuilt_t`. When it is created with a trx, `trx_assign_read_view` gives it a consistent-read snapshot. The default `select_lock_type` is `LOCK_NONE` (a consistent read). Row operations retry lock waits through `ib_handle_errors`:
* `DB_LOCK_WAIT` suspends the thread and retries.
* `DB_LOCK_WAIT_TIMEOUT` rolls back the whole trx when `rollback_on_timeout` is set. Otherwise it rolls back only the statement.
* `DB_DUPLICATE_KEY` and similar errors roll back to the statement savepoint.

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 47 | `ib_err_t ib_cursor_open_table(const char* name, ib_trx_t ib_trx, ib_crsr_t* ib_crsr)` | Normalizes the name and opens or loads the table (without the X latch it bumps the handle count). The cursor is on the clustered index. `ib_trx` may be NULL (attach later). `DB_TABLE_NOT_FOUND` if the table is missing or has no index. `DB_OUT_OF_MEMORY`. | dict, row, mvcc, trx | missing |
| 48 | `ib_err_t ib_cursor_open_table_using_id(ib_id_t table_id, ib_trx_t ib_trx, ib_crsr_t* ib_crsr)` | Same as above, by id (asserts id < 2^32). `DB_TABLE_NOT_FOUND`. | dict, row, mvcc | missing |
| 49 | `ib_err_t ib_cursor_open_index_using_id(ib_id_t index_id, ib_trx_t ib_trx, ib_crsr_t* ib_crsr)` | The packed id selects the table and the index. `DB_TABLE_NOT_FOUND` if either is missing. | dict, row, mvcc | missing |
| 50 | `ib_err_t ib_cursor_open_index_using_name(ib_crsr_t ib_open_crsr, const char* index_name, ib_crsr_t* ib_crsr)` | Opens a secondary-index cursor on the table of an existing cursor and shares its trx. `DB_TABLE_NOT_FOUND` if the index name is unknown. Notes whether the index is usable (`row_merge_is_index_usable`). | dict, row | missing |
| 51 | `ib_err_t ib_cursor_reset(ib_crsr_t ib_crsr)` | Frees the cached query graphs and resets prebuilt (detaches it from the trx). Returns `DB_SUCCESS`. | row, pars/que | missing |
| 52 | `ib_err_t ib_cursor_close(ib_crsr_t ib_crsr)` | Frees graphs and prebuilt, and decrements the table handle count (dict-locked variant if X is held). Returns `DB_SUCCESS`. | row, dict | missing |
| 53 | `ib_err_t ib_cursor_insert_row(ib_crsr_t ib_crsr, const ib_tpl_t ib_tpl)` | Needs a row tuple and a started trx. `DB_DATA_MISMATCH` if a NOT NULL column is NULL. Builds an INS_DIRECT graph (row id allocation, IX table lock, clustered plus secondary entries, undo). Errors include `DB_DUPLICATE_KEY`, `DB_LOCK_WAIT_TIMEOUT`, `DB_DEADLOCK`, `DB_TOO_BIG_RECORD` and `DB_OUT_OF_FILE_SPACE`. Bumps `srv_n_rows_inserted`. May trigger a statistics update. | row(ins), btr, page/rem, lock, trx, undo, mtr/log, buf, fsp, pars/que, srv | **partial**: `api::api0kv::KeyValueStore::insert` does a raw `BTreeCursor::pessimistic_insert` of single-field string tuples. The key is ignored, and there is no trx, undo, locks, secondary indexes, NOT NULL check or duplicate check. `row::row0ins::RowInsert::index` is a stub. |
| 54 | `ib_err_t ib_cursor_update_row(ib_crsr_t ib_crsr, const ib_tpl_t ib_old_tpl, const ib_tpl_t ib_new_tpl)` | The cursor must be on the clustered index, or on a secondary index with cluster access set, else `DB_ERROR`. Diffs old and new row tuples into an update vector (`DB_DATA_MISMATCH` on a type or NOT NULL violation). Runs the update graph at the stored position. Can return `DB_RECORD_NOT_FOUND`, `DB_DUPLICATE_KEY` or lock errors. | row(upd), btr/pcur, lock, trx, undo, mtr/log, pars/que | **partial**: `KeyValueStore::update` is a stub that returns `Ok` and does nothing. |
| 55 | `ib_err_t ib_cursor_delete_row(ib_crsr_t ib_crsr)` | The same clustered/cluster-access rule applies (`DB_ERROR`). Uses the row from the prefetch cache or restores the pcur. `DB_RECORD_NOT_FOUND` if the cursor is not positioned or the row is already delete-marked. Delete-marks the row via an update graph; purge removes it later. | row(upd), btr/pcur, lock, trx, undo, mtr/log | **partial**: `KeyValueStore::delete` is a stub that returns `Ok`. Building block `BTreeCursor::del_mark_set_cluster_rec`. |
| 56 | `ib_err_t ib_cursor_read_row(ib_crsr_t ib_crsr, ib_tpl_t ib_tpl)` | Copies the current record (from the prefetch cache or by restoring the pcur) into the tuple. Externally stored BLOBs are copied into the tuple heap. `DB_RECORD_NOT_FOUND` if the cursor is not positioned or the row is gone. `DB_ERROR` on a tuple/index mismatch. Asserts the trx is started. | row(sel), btr/pcur, page/rem, mtr, data | **partial**: `KeyValueStore::read` turns each field into a string; no typed tuple and no visibility check. |
| 57 | `ib_err_t ib_cursor_prev(ib_crsr_t ib_crsr)` | `row_search_for_client(..., ROW_SEL_PREV)`. Returns `DB_END_OF_INDEX` at the start of the index. Honours MVCC, locks and the row cache. | row(sel), btr/pcur, mvcc, lock, undo | missing (building block `btr0pcur::move_to_prev`) |
| 58 | `ib_err_t ib_cursor_next(ib_crsr_t ib_crsr)` | Same, with `ROW_SEL_NEXT`. Returns `DB_END_OF_INDEX`. Uses the prefetch row cache. | row(sel), btr/pcur, mvcc, lock, undo | **partial**: `KeyValueStore::scan` is a stub that returns `Ok` with no rows. Building block `btr0pcur::move_to_next`. |
| 59 | `ib_err_t ib_cursor_first(ib_crsr_t ib_crsr)` | Positions with an empty search tuple and `IB_CUR_G`. `DB_END_OF_INDEX` or `DB_RECORD_NOT_FOUND` on an empty table. | row(sel), btr, mvcc, lock | missing |
| 60 | `ib_err_t ib_cursor_last(ib_crsr_t ib_crsr)` | Same, with `IB_CUR_L`. | row(sel), btr, mvcc, lock | missing |
| 61 | `ib_err_t ib_cursor_moveto(ib_crsr_t ib_crsr, ib_tpl_t ib_tpl, ib_srch_mode_t ib_srch_mode, int* result)` | Needs a key tuple (asserts). Copies the user-defined ordering fields into the search tuple and searches with the cursor's match mode. Sets `*result` to the comparison of the key with the landed row (-1/0/1). Returns `DB_SUCCESS`, `DB_RECORD_NOT_FOUND` or `DB_END_OF_INDEX`, or lock errors. | row(sel), btr/pcur, page/rem (cmp), mvcc, lock | **partial**: `KeyValueStore::read` calls `BTreeCursor::search_to_nth_level` with `PAGE_CUR_LE` only. No match mode, no `*result`, panics if not found. |
| 62 | `void ib_cursor_attach_trx(ib_crsr_t ib_crsr, ib_trx_t ib_trx)` | Asserts the cursor has no trx. Resets prebuilt, binds the trx and assigns a read view. Asserts the trx is started. | row, trx, mvcc | missing |
| 63 | `void ib_cursor_set_match_mode(ib_crsr_t ib_crsr, ib_match_mode_t match_mode)` | Stores the match mode used by `ib_cursor_moveto`. | row | missing |
| 64 | `void ib_cursor_set_simple_select(ib_crsr_t ib_crsr)` | Sets `prebuilt->simple_select = TRUE`. | row | missing |
| 65 | `ib_err_t ib_cursor_truncate(ib_crsr_t* ib_crsr, ib_id_t* table_id)` | Asserts the X schema latch. Takes an X table lock, **closes the cursor** (`*ib_crsr` is invalid afterwards), then `ddl_truncate_table` and returns the new table id. | row(ddl), dict, lock, fsp, btr | missing |
| 66 | `ib_bool_t ib_cursor_is_positioned(const ib_crsr_t ib_crsr)` | True if the pcur has a stored position and is (or was) positioned. | btr/pcur | missing |
| 67 | `ib_err_t ib_cursor_lock(ib_crsr_t ib_crsr, ib_lck_mode_t ib_lck_mode)` | Table lock with retry (`ib_trx_lock_table_with_retry`). Returns lock errors. | lock, pars/que, trx | missing |
| 68 | `ib_err_t ib_cursor_set_lock_mode(ib_crsr_t ib_crsr, ib_lck_mode_t ib_lck_mode)` | Takes IX for `IB_LOCK_X` and IS otherwise, then sets `select_lock_type` (the row lock mode for reads). Asserts the mode is at most `LOCK_NUM`. | lock, row | missing |
| 69 | `void ib_cursor_set_cluster_access(ib_crsr_t ib_crsr)` | `prebuilt->need_to_access_clustered = TRUE`: secondary-index reads also fetch the clustered row. | row | missing |
| 70 | `void ib_cursor_stmt_begin(ib_crsr_t ib_crsr)` | `prebuilt->sql_stat_start = TRUE`, which marks a new statement (read view and lock semantics). | row, trx | missing |

## 5. Tuple / column access (35)

A tuple is `{type: TPL_ROW|TPL_KEY, index, dtuple, heap}`. Integers are stored big-endian by `mach_write_int_type` / `mach_read_int_type`, which flip the top bit **only for UNSIGNED columns** (their `usign` argument); signed values are stored as plain two's complement. Since keys compare as bytes, 1.0.6 orders a signed `-1` after `1` (confirmed against the C library by the differential harness, CONFORMANCE.md §6). `IB_SQL_NULL` (0xFFFFFFFF) is the NULL length.

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 71 | `ib_err_t ib_col_set_value(ib_tpl_t ib_tpl, ib_ulint_t col_no, const void* src, ib_ulint_t len)` | `len==IB_SQL_NULL` sets NULL. A DATA_SYS column gives `DB_DATA_MISMATCH`. Copies into the tuple heap. INT needs `len` equal to the column length (else `DB_DATA_MISMATCH`) and is stored byte-swapped and sign-flipped. FLOAT and DOUBLE need sizes 4 and 8. CHAR is padded to the column length. Fixed-length ("capped") types truncate to the column length. `DB_OUT_OF_MEMORY`. | data, mach | missing (building blocks `DField::dfield_set_data` / `dfield_set_null`) |
| 72 | `ib_ulint_t ib_col_get_len(ib_tpl_t ib_tpl, ib_ulint_t i)` | Data length, or `IB_SQL_NULL`. | data | missing |
| 73 | `ib_ulint_t ib_col_copy_value(ib_tpl_t ib_tpl, ib_ulint_t i, void* dst, ib_ulint_t len)` | INT: asserts `len` equals the data length, then converts to host order. FLOAT/DOUBLE: converts if `len` matches, else returns 0. Others: copies `min(len, data_len)`. Returns the bytes copied, or `IB_SQL_NULL`. | data | missing |
| 74 | `const void* ib_col_get_value(ib_tpl_t ib_tpl, ib_ulint_t i)` | Raw pointer to the stored bytes (InnoDB format for INT/FLOAT), or NULL if the value is NULL. | data | missing |
| 75 | `ib_ulint_t ib_col_get_meta(ib_tpl_t ib_tpl, ib_ulint_t i, ib_col_meta_t* ib_col_meta)` | Fills type (mtype), attr (from prtype NOT_NULL/UNSIGNED/CUSTOM bits), type_len and `client_type` (prtype & 0xFF). Returns the data length (`UNIV_SQL_NULL` if NULL). | data, dict | missing |
| 76–83 | `ib_err_t ib_tuple_read_{i8,u8,i16,u16,i32,u32,i64,u64}(ib_tpl_t ib_tpl, ib_ulint_t i, ib_<T>_t* ival)` (8 functions) | `ib_tuple_check_int`: `DB_DATA_MISMATCH` if the column is not IB_INT, the size differs, or the column is UNSIGNED and a signed read is requested. `DB_UNDERFLOW` if `type_len==IB_SQL_NULL`. Then copies the value. **A NULL value is not reported as an error**; the output is left unchanged. | data, mach | missing ×8 |
| 84 | `ib_err_t ib_tuple_read_float(ib_tpl_t ib_tpl, ib_ulint_t col_no, float* fval)` | `DB_DATA_MISMATCH` unless the mtype is DATA_FLOAT. | data | missing |
| 85 | `ib_err_t ib_tuple_read_double(ib_tpl_t ib_tpl, ib_ulint_t col_no, double* dval)` | `DB_DATA_MISMATCH` unless the mtype is DATA_DOUBLE. | data | missing |
| 86–93 | `ib_err_t ib_tuple_write_{i8,i16,i32,i64,u8,u16,u32,u64}(ib_tpl_t ib_tpl, int col_no, ib_<T>_t val)` (8 functions; note that `col_no` is `int`) | Wrappers that call `ib_col_set_value(tpl, col_no, &val, sizeof val)`. The size must match the column length, else `DB_DATA_MISMATCH`. | data | missing ×8 |
| 94 | `ib_err_t ib_tuple_write_float(ib_tpl_t ib_tpl, int col_no, float val)` | `DB_DATA_MISMATCH` unless the column is DATA_FLOAT. | data | missing |
| 95 | `ib_err_t ib_tuple_write_double(ib_tpl_t ib_tpl, int col_no, double val)` | `DB_DATA_MISMATCH` unless the column is DATA_DOUBLE. | data | missing |
| 96 | `ib_tpl_t ib_tuple_clear(ib_tpl_t ib_tpl)` | Frees the heap and recreates an empty tuple of the same kind. **Returns the new handle; the old one is invalid.** | data, dict | missing |
| 97 | `ib_err_t ib_tuple_get_cluster_key(ib_crsr_t ib_crsr, ib_tpl_t* ib_dst_tpl, const ib_tpl_t ib_src_tpl)` | Takes a secondary key tuple and allocates a clustered search tuple holding a deep copy of the PK fields. `DB_ERROR` if the source is not a key tuple or is already clustered. `DB_DATA_MISMATCH` if it comes from another table. `DB_OUT_OF_MEMORY`. | dict, data | missing |
| 98 | `ib_err_t ib_tuple_copy(ib_tpl_t ib_dst_tpl, const ib_tpl_t ib_src_tpl)` | Deep copy. `DB_DATA_MISMATCH` if the type or index differs. Asserts `src != dst`. | data | missing |
| 99 | `ib_tpl_t ib_sec_search_tuple_create(ib_crsr_t ib_crsr)` | Key tuple for the cursor's index, with `n_unique_in_tree` fields. | dict, data | missing (building block `Index::build_data_tuple`) |
| 100 | `ib_tpl_t ib_sec_read_tuple_create(ib_crsr_t ib_crsr)` | Row tuple with all fields of the cursor's index. | dict, data | missing |
| 101 | `ib_tpl_t ib_clust_search_tuple_create(ib_crsr_t ib_crsr)` | Key tuple for the clustered index, with the user-defined ordering fields. | dict, data | missing |
| 102 | `ib_tpl_t ib_clust_read_tuple_create(ib_crsr_t ib_crsr)` | Row tuple with all table columns, including the 3 system columns. | dict, data | missing |
| 103 | `ib_ulint_t ib_tuple_get_n_user_cols(const ib_tpl_t ib_tpl)` | Row tuple: number of user columns of the table. Key tuple: number of user-defined ordering fields. | dict | missing (`Table::get_n_user_cols` is a building block) |
| 104 | `ib_ulint_t ib_tuple_get_n_cols(const ib_tpl_t ib_tpl)` | `dtuple_get_n_fields`, which includes the system columns. | data | missing (`DTuple::dtuple_get_n_fields`) |
| 105 | `void ib_tuple_delete(ib_tpl_t ib_tpl)` | Frees the tuple heap. | data | missing |

## 6. Misc (6)

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 106 | `void ib_set_client_compare(ib_client_cmp_t client_cmp_func)` | Sets the global `ib_client_compare`, which is used by `rem0cmp` for DATA_BLOB, DATA_CLIENT, DATA_VARCLIENT and DATA_DECIMAL, and for custom types. The default is `ib_default_compare` (memcmp, then length). | page/rem | removed on purpose: normalised keys fix the order of an index when it is written, so these types always compare as plain bytes, the 1.0.6 default |
| 107 | `void ib_logger_set(ib_msg_log_t ib_msg_log, ib_msg_stream_t ib_msg_stream)` | Replaces the global logger function and its stream (`fprintf`-compatible). | srv/ut | missing (Rust uses `tracing`) |
| 108 | `const char* ib_strerror(ib_err_t db_errno)` | Static message for each code (see §7). Unknown codes give `"Unknown error"`. | — | missing |
| 109 | `ib_err_t ib_status_get_i64(const char* name, ib_i64_t* dst)` | Case-insensitive (`ib_utf8_strcasecmp`) lookup among the 41 names in §9. Refreshes `export_vars` (`srv_export_innodb_status`) and widens ulint/ibool to i64. Returns `DB_NOT_FOUND`, or `DB_DATA_MISMATCH` for a non-int type (none exist in 1.0.6). | srv, buf, log, lock, row | missing |
| 110 | `ib_err_t ib_exec_sql(const char* sql, ib_ulint_t n_args, ...)` | Runs InnoDB internal SQL (`que_eval_sql`) in a new client trx under the dict mutex. Commits, or rolls back on error. Args are typed varargs triplets: `IB_CHAR/IB_VARCHAR, name, value` (a `$` prefix means an identifier, `:` a literal); `IB_INT, len, signed, name, value`; `IB_SYS, name, func, arg` (a user function). **Asserts that the SQL succeeded.** | pars/que, row, dict, trx, lock | missing |
| 111 | `ib_err_t ib_exec_ddl_sql(const char* sql, ib_ulint_t n_args, ...)` | Same, but in a background trx holding the X dictionary latch for the whole query. | pars/que, dict, trx | missing |

**Exported data symbol:** `extern ib_client_cmp_t ib_client_compare;`. Rust: removed together with `ib_set_client_compare`.

**Header macros** are not functions; they expand to `ib_table_schema_add_col` / `ib_cfg_set`. All are missing in Rust.

| Macro | Expansion |
|---|---|
| `ib_tbl_sch_add_blob_col(s,n)` | `(IB_BLOB, IB_COL_NONE, 0, 0)` |
| `ib_tbl_sch_add_text_col(s,n)` | `(IB_VARCHAR, IB_COL_NONE, 0, MAX_TEXT_LEN=4096)` |
| `ib_tbl_sch_add_varchar_col(s,n,l)` | `(IB_VARCHAR, IB_COL_NONE, 0, l)` |
| `ib_tbl_sch_add_u32_col(s,n)` | `(IB_INT, IB_COL_UNSIGNED, 0, 4)` |
| `ib_tbl_sch_add_u64_col(s,n)` | `(IB_INT, IB_COL_UNSIGNED, 0, 8)` |
| `ib_tbl_sch_add_u64_notnull_col(s,n)` | `(IB_INT, IB_COL_NOT_NULL\|IB_COL_UNSIGNED, 0, 8)` |
| `ib_cfg_set_int` / `ib_cfg_set_text` / `ib_cfg_set_callback` | `ib_cfg_set(name, value)` |
| `ib_cfg_set_bool_on` / `ib_cfg_set_bool_off` | `ib_cfg_set(name, IB_TRUE / IB_FALSE)` |

**Internal (non-ABI) helpers** that the API uses but does not export in `api0api.h`:
* `api0ucode.h`: `ib_ucode_get_connection_charset`, `ib_ucode_get_charset`, `ib_ucode_get_charset_width`, `ib_ucode_get_storage_size`, `ib_utf8_strcasecmp`, `ib_utf8_strncasecmp`, `ib_utf8_casedown`, `ib_utf8_isspace`, `ib_utf8_convert_from_table_id`, `ib_utf8_convert_from_id`. These are ASCII/latin1-level helpers used for name comparison.
* `api0misc.h`: `ib_create_tempfile`, `ib_handle_errors`, `ib_trx_lock_table_with_retry`, `ib_update_statistics_if_needed`.
* `trx_is_interrupted` (`api0misc.c`) always returns FALSE.

All of these are missing in Rust.

### Extensions

Five functions that 1.0.6 does not have, for reads as of a past LSN ([design](../design/read-at-lsn.md)). They are not counted in the 111. No 1.0.6 function changes, except that a transaction of `ib_trx_begin_at_lsn` gets `DB_READONLY` from calls that write or lock.

| C signature | Semantics |
|---|---|
| `ib_err_t ib_trx_commit_with_lsn(ib_trx_t ib_trx, ib_u64_t* lsn)` | `ib_trx_commit` that also gives the commit LSN, 0 if the transaction wrote nothing. |
| `ib_err_t ib_trx_begin_at_lsn(ib_u64_t lsn, ib_trx_t* ib_trx)` | Starts a read-only transaction that sees the database as of `lsn`. Errors: `DB_MISSING_HISTORY` (purged, or before the startup), `DB_INVALID_INPUT` (above the current LSN); `*ib_trx` is then NULL. |
| `ib_err_t ib_lsn_readable(ib_u64_t* oldest, ib_u64_t* current)` | The LSNs that can be read at now. |
| `ib_err_t ib_history_set_retention(ib_u64_t log_bytes)` | Keeps the history of the last `log_bytes` bytes of log; 0 (default) none, `IB_HISTORY_KEEP_ALL` all until a trim. |
| `ib_err_t ib_history_trim(ib_u64_t lsn)` | Removes the history that only reads before `lsn` need. |

Two more are for the size of the buffer pool while the engine runs ([#371](https://github.com/inno-rs/embedded_innodb/issues/371)).

| C signature | Semantics |
|---|---|
| `ib_err_t ib_buffer_pool_resize(ib_u64_t bytes)` | Makes the buffer pool `bytes` large. Rust: `Engine::resize_buffer_pool`. |
| `ib_err_t ib_buffer_pool_limits(ib_u64_t* min, ib_u64_t* max)` | The sizes in bytes that `ib_buffer_pool_resize` accepts: from 5 MiB to `buffer_pool_size_max`, in whole pages. A pool can have a higher lower limit. Rust: `Engine::buffer_pool_limits`. |

* Bytes are rounded as with `buffer_pool_size` at the start: a part of a page (16 KiB) at the end doesn't count.
* After a resize, `ib_cfg_get` gives the new `buffer_pool_size`, as it was passed. `ib_cfg_set` of it after the start is still `DB_READONLY`. The status variables `buffer_pool_current_size` and `buffer_pool_total_pages` give the size in pages.
* After any error the pool has its old size. In Rust, `Error::resize_error` gives the reason. A dropped Rust future changes nothing.

| Code | `ResizeError` | Meaning |
|---|---|---|
| `DB_UNSUPPORTED` | `NotSupported` | This kind of pool has a fixed size. Only `vmcache` (the variable `buffer_pool_impl`) can be resized. |
| `DB_ERROR` | none | No engine is started: before the end of `ib_startup`, or after the beginning of `ib_shutdown`. Most other calls return `DB_UNSUPPORTED` then. |
| `DB_INTERRUPTED` | `ShuttingDown` | A shutdown has begun while the call was running. The shutdown doesn't wait for it. In Rust, every call after that gets it, too. |
| `DB_FAIL` | `InProgress` | Another resize is running. |
| `DB_INVALID_INPUT` | `OutOfRange` | The size is not within the limits. |
| `DB_LOCK_WAIT_TIMEOUT` | `Busy` | Too many pages stayed in use. |
| the code of the write, such as `DB_ERROR` or `DB_OUT_OF_FILE_SPACE` | `Write` | A changed page could not be written. |

---

## 7. Types, enums and constants (C ABI values)

### Scalar and opaque typedefs

| C | Definition | ABI note | Rust |
|---|---|---|---|
| `ib_err_t` | `enum db_err` | int-sized | partial: `innodb::innodb0types::DbErr` (see below) |
| `ib_byte_t` | `unsigned char` | | — |
| `ib_ulint_t` | `unsigned long` | **LP64: 8 bytes; Win64: 4 bytes** | — |
| `ib_opaque_t` | `void*` | | — |
| `ib_bool_t` | `ib_ulint_t` | same size as `unsigned long`, not `int` | — |
| `ib_charset_t` | `ib_opaque_t` | | — |
| `ib_i8_t`…`ib_u64_t` | `<stdint.h>` fixed-width (MSVC `__intN`) | | — |
| `ib_id_t` | `ib_u64_t` | table id, or index id packed as `(table<<32)\|index` | `dict::dict0mem::DictTable::id`, `DictIndex::id` (`u64`, not packed) |
| `ib_tpl_t` | `struct ib_tpl_struct*` (opaque) | | missing |
| `ib_trx_t` | `struct ib_trx_struct*` (really `trx_t*`) | | missing |
| `ib_crsr_t` | `struct ib_crsr_struct*` | | missing |
| `ib_tbl_sch_t` | `struct ib_tbl_sch_struct*` | | missing |
| `ib_idx_sch_t` | `struct ib_idx_sch_struct*` | | missing |
| `ib_msg_stream_t` | `FILE*` | | missing |
| `ib_cb_t` | `void (*)(void)` | generic callback (`pre_rollback_hook`) | missing |
| `ib_msg_log_t` | `int (*)(ib_msg_stream_t, const char*, ...)` | fprintf-like | missing |
| `ib_client_cmp_t` | `int (*)(const ib_col_meta_t*, const ib_byte_t*, ib_ulint_t, const ib_byte_t*, ib_ulint_t)` | returns 1/0/-1 | removed with `ib_set_client_compare` |
| `ib_schema_visitor_table_all_t` | `int (*)(void* arg, const char* name, int name_len)` | | missing |
| `ib_schema_visitor_table_t` | `int (*)(void*, const char* name, ib_tbl_fmt_t, ib_ulint_t page_size, int n_cols, int n_indexes)` | | missing |
| `ib_schema_visitor_table_col_t` | `int (*)(void*, const char* name, ib_col_type_t, ib_ulint_t len, ib_col_attr_t)` | | missing |
| `ib_schema_visitor_index_t` | `int (*)(void*, const char* name, ib_bool_t clustered, ib_bool_t unique, int n_cols)` | | missing |
| `ib_schema_visitor_index_col_t` | `int (*)(void*, const char* name, ib_ulint_t prefix_len)` | | missing |

### Structs

| Struct | Fields (in order) | Rust |
|---|---|---|
| `ib_col_meta_t` | `ib_col_type_t type; ib_col_attr_t attr; ib_u32_t type_len; ib_u16_t client_type; ib_charset_t* charset;` | missing |
| `ib_schema_visitor_t` | `ib_schema_visitor_version_t version; table; table_col; index; index_col` (the last four are function pointers) | missing |

### Constants

| Name | Value | Rust |
|---|---|---|
| `IB_TRUE` / `IB_FALSE` | `0x1UL` / `0x0UL` | missing |
| `IB_SQL_NULL` | `0xFFFFFFFF` | **mismatch**: `UNIV_SQL_NULL = usize::MAX` in `innodb0types.rs`. C internal `UNIV_SQL_NULL` is `ULINT32_UNDEFINED` = 0xFFFFFFFF. |
| `IB_N_SYS_COLS` | 3 | exists: `data::data0types::DATA_N_SYS_COLS = 3` |
| `MAX_TEXT_LEN` | 4096 | missing |
| `IB_MAX_COL_NAME_LEN` | 192 (`64*3`) | missing |
| `IB_MAX_TABLE_NAME_LEN` | 192 (`64*3`) | missing |
| `UNIV_NO_IGNORE` | `__attribute__((warn_unused_result))` on GCC | n/a (`#[must_use]`) |
| API version | current 3, revision 0, age 0 (`univ.i`) | missing |
| Version string | `"1.0.6.6750"` (`INNODB_VERSION_STR`, returned by cfg `version`) | missing |

### `ib_err_t` (`enum db_err`, `include/db0err.h`): 45 codes

Values follow the enum's own counting, with explicit initializers at 10, 30, 1000, 1500 and 2000. The message column is the `ib_strerror` text.

| Code | Value | `ib_strerror` text | Rust `DbErr` |
|---|---:|---|---|
| DB_SUCCESS | 10 | Success | (Ok) |
| DB_ERROR | 11 | Generic error | `Error` |
| DB_INTERRUPTED | 12 | Operation interrupted | — |
| DB_OUT_OF_MEMORY | 13 | Cannot allocate memory | — |
| DB_OUT_OF_FILE_SPACE | 14 | Out of disk space | `OutOfFileSpace` |
| DB_LOCK_WAIT | 15 | Lock wait | `LockWait` |
| DB_DEADLOCK | 16 | Deadlock | `Deadlock` |
| DB_ROLLBACK | 17 | Rollback | — |
| DB_DUPLICATE_KEY | 18 | Duplicate key | — |
| DB_QUE_THR_SUSPENDED | 19 | The queue thread has been suspended | — |
| DB_MISSING_HISTORY | 20 | Required history data has been deleted | — |
| DB_CLUSTER_NOT_FOUND | 30 | Cluster not found | — |
| DB_TABLE_NOT_FOUND | 31 | Table not found | — |
| DB_MUST_GET_MORE_FILE_SPACE | 32 | More file space needed | — |
| DB_TABLE_IS_BEING_USED | 33 | Table is being used | — |
| DB_TOO_BIG_RECORD | 34 | Record too big | `TooBigRecord` |
| DB_LOCK_WAIT_TIMEOUT | 35 | Lock wait timeout | — |
| DB_NO_REFERENCED_ROW | 36 | Referenced key value not found | — |
| DB_ROW_IS_REFERENCED | 37 | Row is referenced | — |
| DB_CANNOT_ADD_CONSTRAINT | 38 | Cannot add constraint | — |
| DB_CORRUPTION | 39 | Data structure corruption | — |
| DB_COL_APPEARS_TWICE_IN_INDEX | 40 | Column appears twice in index | — |
| DB_CANNOT_DROP_CONSTRAINT | 41 | Cannot drop constraint | — |
| DB_NO_SAVEPOINT | 42 | No such savepoint | — |
| DB_TABLESPACE_ALREADY_EXISTS | 43 | Tablespace already exists | — |
| DB_TABLESPACE_DELETED | 44 | No such tablespace | `TablespaceDeleted` |
| DB_LOCK_TABLE_FULL | 45 | Lock structs have exhausted the buffer pool | — |
| DB_FOREIGN_DUPLICATE_KEY | 46 | Foreign key activated with duplicate keys | — |
| DB_TOO_MANY_CONCURRENT_TRXS | 47 | Too many concurrent transactions | — |
| DB_UNSUPPORTED | 48 | Unsupported | — |
| DB_PRIMARY_KEY_IS_NULL | 49 | Primary key is NULL | — |
| DB_FATAL | 50 | InnoDB fatal error | — |
| DB_FAIL | 1000 | Failed, retry may succeed | `Fail(String)` (carries a payload, so it is not a C-compatible enum) |
| DB_OVERFLOW | 1001 | Overflow | — |
| DB_UNDERFLOW | 1002 | Underflow | — |
| DB_STRONG_FAIL | 1003 | Failed, retry will not succeed | — |
| DB_ZIP_OVERFLOW | 1004 | Zip overflow | — |
| DB_RECORD_NOT_FOUND | 1500 | Record not found | — |
| DB_END_OF_INDEX | 1501 | End of index | — |
| DB_SCHEMA_ERROR | 2000 | Error while validating a table or index schema | — |
| DB_DATA_MISMATCH | 2001 | Type mismatch | — |
| DB_SCHEMA_NOT_LOCKED | 2002 | Schema not locked | — |
| DB_NOT_FOUND | 2003 | Not found | — |
| DB_READONLY | 2004 | Readonly | — |
| DB_INVALID_INPUT | 2005 | Invalid input | — |

Rust `DbErr` status: **partial**. It has 9 variants, no numeric discriminants and no `#[repr]`. `Panic` and `IoError` have no 1.0.6 equivalent.

### Enums

| Enum | Members = value | Rust |
|---|---|---|
| `ib_cfg_type_t` | IB_CFG_IBOOL=0, IB_CFG_ULINT=1, IB_CFG_ULONG=2, IB_CFG_TEXT=3, IB_CFG_CB=4 | missing |
| `ib_col_type_t` | IB_VARCHAR=1, IB_CHAR=2, IB_BINARY=3, IB_VARBINARY=4, IB_BLOB=5, IB_INT=6, IB_SYS=8, IB_FLOAT=9, IB_DOUBLE=10, IB_DECIMAL=11, IB_VARCHAR_ANYCHARSET=12, IB_CHAR_ANYCHARSET=13. There is no 7: internally that value is DATA_SYS_CHILD. These map 1:1 to internal `DATA_*` mtypes; BINARY=DATA_FIXBINARY, VARBINARY=DATA_BINARY. | exists as internal constants: `data::data0types::DATA_VARCHAR..DATA_CLIENT` have the same values. There is no API enum. |
| `ib_tbl_fmt_t` | IB_TBL_REDUNDANT=0, IB_TBL_COMPACT=1, IB_TBL_DYNAMIC=2, IB_TBL_COMPRESSED=3 | missing |
| `ib_col_attr_t` (bit flags) | IB_COL_NONE=0, IB_COL_NOT_NULL=1, IB_COL_UNSIGNED=2, IB_COL_NOT_USED=4, IB_COL_CUSTOM1=8, IB_COL_CUSTOM2=16, IB_COL_CUSTOM3=32. These map to prtype DATA_NOT_NULL=256 and DATA_UNSIGNED=512, with the custom bits in prtype. | missing (internal `DATA_NOT_NULL`/`DATA_UNSIGNED` exist) |
| `ib_lck_mode_t` | IB_LOCK_IS=0, IB_LOCK_IX=1, IB_LOCK_S=2, IB_LOCK_X=3, IB_LOCK_NOT_USED=4, IB_LOCK_NONE=5, IB_LOCK_NUM=5. The values are cast directly to the internal `enum lock_mode` (IS, IX, S, X, **AUTO_INC=4**, NONE=5). | **mismatch**: `lock::lock0types::LockMode` has `LockNone = 4` and no AUTO_INC. A direct cast would break. |
| `ib_srch_mode_t` | IB_CUR_G=1, IB_CUR_GE=2, IB_CUR_L=3, IB_CUR_LE=4 (must equal `PAGE_CUR_*`) | exists: `innodb0types::IbSearchMode` (same values, plus an extra `IbCurrUnSupp=0`, no `#[repr]`) |
| `ib_match_mode_t` | IB_CLOSEST_MATCH=0, IB_EXACT_MATCH=1, IB_EXACT_PREFIX=2 | missing |
| `ib_trx_state_t` | IB_TRX_NOT_STARTED=0, IB_TRX_ACTIVE=1, IB_TRX_COMMITTED_IN_MEMORY=2, IB_TRX_PREPARED=3 | partial: `trx::trx0types::TrxStatus` (same order, implicit values, no `#[repr]`) |
| `ib_trx_level_t` | IB_TRX_READ_UNCOMMITTED=0, IB_TRX_READ_COMMITTED=1, IB_TRX_REPEATABLE_READ=2, IB_TRX_SERIALIZABLE=3 | missing |
| `ib_shutdown_t` | IB_SHUTDOWN_NORMAL=0 (purge and ibuf merge first), IB_SHUTDOWN_NO_IBUFMERGE_PURGE=1, IB_SHUTDOWN_NO_BUFPOOL_FLUSH=2 (also skips the buffer-pool flush; recovery runs at the next start) | missing |
| `ib_schema_visitor_version_t` | IB_SCHEMA_VISITOR_TABLE=1, _TABLE_COL=2, _TABLE_AND_INDEX=3, _TABLE_AND_INDEX_COL=4 | missing |
| internal `ib_recovery_t` (range of `force_recovery`) | IB_RECOVERY_DEFAULT=0, IGNORE_CORRUPT=1, NO_BACKGROUND=2, NO_TRX_UNDO=3, NO_IBUF_MERGE=4, NO_UNDO_LOG_SCAN=5, NO_LOG_REDO=6 | exists: `RecoveryLevel`. From level 4 on, changes give `DB_READONLY`, unlike in 1.0.6 (`book/reference/concepts/recovery.md`). |

---

## 8. Configuration variables (`api0cfg.c`, 36 entries)

Names are matched case-insensitively. **Settable after startup** means the variable has flag `NONE`. `RO-after` means `READONLY_AFTER_STARTUP`, which returns `DB_READONLY` once `srv_was_started` is set. `RO` means always read-only.

Defaults are the effective values after `ib_init()`: the static initializer of the backing global, overridden by `ib_cfg_init()` (those overrides are marked *).

| Name | Type | Settable after startup | Range / validation | Default | Rust `srv0srv::Config` |
|---|---|---|---|---|---|
| adaptive_hash_index | IBOOL | RO-after | **inverted**: set(TRUE) disables AHI, and get returns `!btr_search_enabled` | get → FALSE (AHI enabled) | missing |
| adaptive_flushing | IBOOL | RO-after | — | TRUE | missing |
| additional_mem_pool_size | ULINT | RO-after | ≥ 512 KiB | 4 MiB* | missing |
| autoextend_increment | ULONG | yes | 1..1000 (MB) | 8 | missing |
| buffer_pool_size | ULINT | RO-after | ≥ 5 MiB | 8 MiB* | partial: `buf_pool_size` (in pages, default 1024) |
| checksums | IBOOL | RO-after | — | TRUE | missing |
| data_file_path | TEXT | RO-after | parsed by `srv_parse_data_file_paths_and_sizes`, else `DB_INVALID_INPUT` | `"ibdata1:32M:autoextend"`* | missing |
| data_home_dir | TEXT | RO-after | non-empty and must end in `/` or `\` | `"./"`* | partial: `data_home` (default `/tmp/`) |
| doublewrite | IBOOL | RO-after | — | TRUE | missing |
| file_format | TEXT | yes | name to id; an id above the max gives `DB_INVALID_INPUT` | `"Antelope"` (id 0) | missing |
| file_io_threads | ULINT | RO-after | 4..64 | 4* | missing |
| file_per_table | IBOOL | yes | — | TRUE* | missing |
| flush_log_at_trx_commit | ULONG | yes | 0..2 | 1 | missing |
| flush_method | TEXT | RO-after | Unix: fsync, O_DSYNC, O_DIRECT, littlesync, nosync. Windows: normal, unbuffered, async_unbuffered. Anything else gives `DB_INVALID_INPUT` | `"fsync"`* (non-Windows) | missing |
| force_recovery | ULINT | RO-after | 0..6 | 0 | exists: `SrvConfig::force_recovery` |
| io_capacity | ULONG | yes | 100..1000000 | 200 | missing |
| lock_wait_timeout | ULINT | yes | 1..2^30 (s) | 60* | missing |
| log_buffer_size | ULINT | RO-after | ≥ 256 KiB | 384 KiB* | partial: `log_buffer_size` (in pages, default 128) |
| log_file_size | ULINT | RO-after | ≥ 1 MiB | 16 MiB* | partial: `log_file_size` (in pages, default 200) |
| log_files_in_group | ULINT | RO-after | 2..100 | 2* | partial: `n_log_files` (default 2) |
| log_group_home_dir | TEXT | RO-after | parsed by `srv_parse_log_group_home_dirs` | `"."`* | partial: `log_dir` (default `/tmp/`) |
| max_dirty_pages_pct | ULONG | yes | 0..100 | 75 (becomes 90 after a shutdown/restart cycle in the same process, via `srv_var_init`) | missing |
| max_purge_lag | ULONG | yes | 0..2^64-1 | 0 | missing |
| lru_old_blocks_pct | ULINT | yes | 5..95; a custom setter adjusts the LRU | 37* (`3*100/8`) | missing |
| lru_block_access_recency | ULINT | yes | 0..0xFFFFFFFF (ms) | 0* | missing |
| open_files | ULINT | RO-after | ≥ 10 | 300 | missing |
| read_io_threads | ULINT | RO-after | 1..64 | 4* | missing |
| write_io_threads | ULINT | RO-after | 1..64 | 4* | missing |
| pre_rollback_hook | CB (`ib_cb_t`) | yes | called by recovery before rolling back incomplete trxs | NULL | missing |
| print_verbose_log | IBOOL | yes | — | TRUE | missing |
| rollback_on_timeout | IBOOL | yes | on a lock wait timeout, rolls back the whole trx instead of only the statement | TRUE* | missing |
| stats_sample_pages | ULINT | yes | ≥ 1 | 8 | missing |
| status_file | IBOOL | yes | — | FALSE | missing |
| sync_spin_loops | ULONG | yes | 0..2^64-1 | 30 | missing |
| use_sys_malloc | IBOOL | yes | — | FALSE | missing |
| version | TEXT | **RO** (set gives `DB_READONLY`) | — | `"1.0.6.6750"` | missing |

Three more variables are extensions and not in 1.0.6. `ib_cfg_get_all` doesn't list them.

| Name | Type | Settable after startup | Validation | Default |
|---|---|---|---|---|
| page_format | TEXT | RO-after | `plain` or `prefix`, else `DB_INVALID_INPUT` | `"plain"` |
| buffer_pool_impl | TEXT | RO-after | `auto`, `hash`, `vmcache` (or `vm`) or `array`, else `DB_INVALID_INPUT` | `"auto"` |
| buffer_pool_size_max | ULINT | RO-after | ≥ 5 MiB | the value of `buffer_pool_size` |

`buffer_pool_impl` is the kind of buffer pool. `auto` is `hash` today. `vmcache` falls back to
`hash`, with a message in the log, on a system that can't run it. `INNODB_POOL_IMPL` in the
environment overrides the variable at startup, and a wrong value there lets `ib_startup` fail
with `DB_INVALID_INPUT`.

`buffer_pool_size_max` is the size up to which `ib_buffer_pool_resize` can let the pool grow. If
it is smaller than `buffer_pool_size`, `ib_startup` fails with `DB_INVALID_INPUT` and a message in
the log. It only matters for a pool that can be resized. It stays when the size changes.

`page_format` is the page format of new indexes ([`page-format.md`](../design/page-format.md)).

* `prefix` is ignored for typed keys (`INNODB_KEY_FORMAT=typed`), and for `REDUNDANT` and
  compressed tables. Existing indexes keep their format, and both kinds work with both
  settings.
* **The first index in the prefix format changes the database for good:** 1.0.6 and older
  versions of this engine refuse to start with it, also after the index is dropped. The
  attempt with 1.0.6 can destroy committed rows
  ([ON_DISK.md](ON_DISK.md#the-prefix-format-not-in-106)).
* Keys and rows have lower limits in such an index: 3,072 bytes for a key with its page
  number, and 6,500 bytes for the part of a row that is not stored externally. A larger one
  gives `DB_TOO_BIG_RECORD`.
* `INNODB_PAGE_FORMAT` in the environment overrides the variable at startup. It is meant for
  tests and benchmarks. A wrong value there lets `ib_startup` fail with `DB_INVALID_INPUT`.

Notes:
* Text values are stored **by reference**, not copied. `data_file_path` and `log_group_home_dir` are parsed into srv structures at set time.
* Numeric validation is inclusive min..max.
* The 6-field Rust `Config` uses **pages** where C uses **bytes**.

## 9. Status variables (`api0status.c`, read with `ib_status_get_i64`)

Lookup is case-insensitive. Each value comes from `export_vars.innodb_*`, refreshed on every call. All are ULINT except `have_atomic_builtins` (IBOOL). **Rust: all 41 are missing** (there is no `export_vars` or counters).

| Name | Source (`export_vars.`) | Name | Source |
|---|---|---|---|
| read_req_pending | innodb_data_pending_reads | buffer_pool_pages_written | innodb_pages_written |
| write_req_pending | innodb_data_pending_writes | double_write_pages_written | innodb_dblwr_pages_written |
| fsync_req_pending | innodb_data_pending_fsyncs | double_write_invoked | innodb_dblwr_writes |
| write_req_done | innodb_data_writes | log_buffer_slot_waits | innodb_log_waits |
| read_req_done | innodb_data_reads | log_write_reqs | innodb_log_write_requests |
| fsync_req_done | innodb_data_fsyncs | log_write_flush_count | innodb_log_writes |
| bytes_total_written | innodb_data_written | log_bytes_written | innodb_os_log_written |
| bytes_total_read | innodb_data_read | log_fsync_req_done | innodb_os_log_fsyncs |
| buffer_pool_current_size | innodb_buffer_pool_pages_total | log_write_req_pending | innodb_os_log_pending_writes |
| buffer_pool_data_pages | innodb_buffer_pool_pages_data | log_fsync_req_pending | innodb_os_log_pending_fsyncs |
| buffer_pool_dirty_pages | innodb_buffer_pool_pages_dirty | lock_row_waits | innodb_row_lock_waits |
| buffer_pool_misc_pages | innodb_buffer_pool_pages_misc | lock_row_waiting | innodb_row_lock_current_waits |
| buffer_pool_free_pages | innodb_buffer_pool_pages_free | lock_total_wait_time_in_secs | innodb_row_lock_time |
| buffer_pool_read_reqs | innodb_buffer_pool_read_requests | lock_wait_time_avg_in_secs | innodb_row_lock_time_avg |
| buffer_pool_reads | innodb_buffer_pool_reads | lock_max_wait_time_in_secs | innodb_row_lock_time_max |
| buffer_pool_waited_for_free | innodb_buffer_pool_wait_free | row_total_read | innodb_rows_read |
| buffer_pool_pages_flushed | innodb_buffer_pool_pages_flushed | row_total_inserted | innodb_rows_inserted |
| buffer_pool_write_reqs | innodb_buffer_pool_write_requests | row_total_updated | innodb_rows_updated |
| buffer_pool_total_pages | innodb_pages_created (sic) | row_total_deleted | innodb_rows_deleted |
| buffer_pool_pages_read | innodb_pages_read | page_size | innodb_page_size |
| | | have_atomic_builtins | innodb_have_atomic_builtins (IBOOL) |

---

## 10. HailDB differences (`haildb.h` at eb63370 vs 1.0.6 `api0api.h`)

HailDB 2.3.2 reports API version **6.0.0**; 1.0.6 reports 3.0.0.

* **Signatures:** all 107 functions common to both are textually identical apart from the added `HAILDB_API` visibility macro. No parameter or return type changed.
* **Removed from the public header** (moved to HailDB's internal `include/api0api.h`): `ib_cfg_init`, `ib_cfg_shutdown`, `ib_exec_sql`, `ib_exec_ddl_sql`.
* **Added public functions (9):**

| Function | Purpose |
|---|---|
| `ib_err_t ib_status_get_all(const char*** names, ib_u32_t* names_num)` | lists the status variable names |
| `void ib_set_panic_handler(ib_panic_handler_t)` | `typedef void (*ib_panic_handler_t)(void*, int, char*, ...)` |
| `void ib_set_trx_is_interrupted_handler(ib_trx_is_interrupted_handler_t)` | `typedef int (*)(void*)`; replaces the always-FALSE `trx_is_interrupted` |
| `void ib_trx_set_client_data(ib_trx_t, void*)` | opaque client pointer passed to the handlers above |
| `ib_err_t ib_get_duplicate_key(ib_trx_t, const char** table_name, const char** index_name)` | reports which index raised `DB_DUPLICATE_KEY` |
| `ib_err_t ib_get_table_statistics(ib_crsr_t, ib_table_stats_t*, size_t sizeof_ib_table_stats_t)` | new struct `ib_table_stats_t {i64 stat_n_rows; u64 stat_clustered_index_size; u64 stat_sum_of_other_index_sizes; u64 stat_modified_counter;}` |
| `ib_err_t ib_get_index_stat_n_diff_key_vals(ib_crsr_t, const char* index_name, ib_u64_t* ncols, ib_i64_t** n_diff)` | index cardinality |
| `ib_err_t ib_update_table_statistics(ib_crsr_t)` | recomputes statistics |
| `ib_err_t ib_error_inject(int)` | test-only fault injection |

* **Enums and constants:**
  * `db_err` has the same members and values (10…2005).
  * `ib_col_type_t`, `ib_tbl_fmt_t`, `ib_col_attr_t`, `ib_lck_mode_t`, `ib_srch_mode_t`, `ib_match_mode_t`, `ib_trx_state_t`, `ib_trx_level_t`, `ib_shutdown_t`, `ib_cfg_type_t` and `ib_schema_visitor_version_t` are unchanged.
  * `IB_SQL_NULL`, `IB_N_SYS_COLS`, `MAX_TEXT_LEN` and the `IB_MAX_*` constants are unchanged.
* **Config and status names:** the same 36 config names and 41 status names. Defaults and flags were not compared.
* **Implication:** a 1.0.6-compatible library should export exactly the 111 symbols listed in §1–§6, plus `ib_client_compare`. Ours exports 110: it leaves out `ib_set_client_compare` and that variable, so a program that uses them does not link. Adding the HailDB extras is optional and ABI-additive. Code built against HailDB can only link if the 4 symbols it removed stay exported, which 1.0.6 requires anyway.
