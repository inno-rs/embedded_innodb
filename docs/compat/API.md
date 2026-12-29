# Embedded InnoDB 1.0.6 public C API: compatibility inventory

**Reference:** Embedded InnoDB 1.0.6 (version string `1.0.6.6750`, `IB_API_VERSION` 3.0.0).
Source: https://github.com/nextgres/oss-embedded-innodb, commit `20f627d05773b6fdc7eb25059882e10e96dc6525`.
The files used are `include/api0api.h` (2280 lines), `include/db0err.h`, `api/api0api.c`, `api0cfg.c`, `api0misc.c`, `api0sql.c`, `api0status.c` and `api0ucode.c`.
**HailDB comparison:** https://github.com/nextgres/oss-haildb, commit `eb63370df70f6c85ba5af6522a0d11d29a0ff09f` (`haildb.h`).

**License note:** the reference code is GPLv2 (Innobase Oy / Oracle). This document **summarizes** behaviour. It does not copy it. The only text taken over is one-line C prototypes, enum and constant values, and short `ib_strerror` message strings, because the C ABI and observable behaviour depend on them. No function bodies are reproduced.

**Rust API:** the public module `innodb::api` (`src/api/`) has a Rust counterpart for 110 of the 111 functions (all but `ib_set_client_compare`). Its module documentation maps every function to its Rust item. Where the behaviour differs from 1.0.6, section [11](#11-differences-in-behaviour-from-106) says so.

## How to read the tables

* **Rust**: status of the function in Rust.
  * `exists`: it works on the engine, with the semantics of the table and the differences of section 11.
  * `partial`: a part of it returns `DB_UNSUPPORTED`, as the row says.
  * `unsupported`: the function exists and returns `DB_UNSUPPORTED`.
* **C ABI**: 110 of the 111 functions are exported (all but `ib_set_client_compare`) by the `innodb-capi` crate (`capi/`, header `capi/include/innodb.h`) with the 1.0.6 names, signatures and error codes, delegating to `innodb::api`; each behaves as its Rust API counterpart does today. See the book chapter "C ABI". This is not repeated per row.
* **Layers** are the internal subsystems the C implementation drives. `os`, `fil`, `buf`, `mtr/log`, `fsp`, `btr/pcur`, `page/rem`, `dict`, `row`, `trx`, `undo`, `mvcc` (read view), `lock`, `recv` (recovery), `srv`, and `pars/que` (SQL graph) are used as defined in the task. `row` includes `row0merge`/`ddl0ddl` for DDL. `data` covers dtuple/dfield.
* Errors: an "asserts" note means the C code uses `ut_a()` (process abort) rather than returning an error. Ours returns an error then.

## Summary counts

| Group | Functions | exists | partial | unsupported | removed |
|---|---:|---:|---:|---:|---:|
| 1. Startup / shutdown / config | 10 | 10 | 0 | 0 | 0 |
| 2. Transactions, savepoints, table lock | 10 | 10 | 0 | 0 | 0 |
| 3. Schema / DDL | 26 | 24 | 2 | 0 | 0 |
| 4. Cursor | 24 | 24 | 0 | 0 | 0 |
| 5. Tuple / column access | 35 | 35 | 0 | 0 | 0 |
| 6. Misc (logger, status, SQL, errors, compare hook) | 6 | 3 | 0 | 2 | 1 |
| **Total** | **111** | **106** | **2** | **2** | **1** |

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
| 1 | `ib_u64_t ib_api_version(void)` | Returns `(CURRENT<<32)\|(REVISION<<16)\|AGE` = `(3<<32)\|0\|0` = `0x0000000300000000`. | — | exists |
| 2 | `ib_err_t ib_init(void)` | Must be called first. Calls `ut_mem_init()`, sets the logger to `fprintf`/`stderr`, then calls `ib_cfg_init()` (installs the default config). Only `ib_cfg_*` may be called between `ib_init` and `ib_startup`. Returns the `ib_cfg_init` result (always `DB_SUCCESS`). | srv | exists |
| 3 | `ib_err_t ib_startup(const char* format)` | `format` is a file-format name ("Antelope"/"Barracuda") or NULL (=0, Antelope). An unknown name gives `DB_UNSUPPORTED`. Otherwise it sets `srv_file_format` and runs `innobase_start_or_create()`, which creates or opens the data files and redo logs, runs crash recovery, starts the background threads, and recreates the logs if they were deleted after a clean shutdown. | os, fil, buf, mtr/log, fsp, dict, trx, undo, recv, srv, lock | exists |
| 4 | `ib_err_t ib_shutdown(ib_shutdown_t flag)` | Calls `ib_cfg_shutdown()` (logs on error and continues), resets the format, then `innobase_shutdown(flag)`. The flag controls purge/ibuf merge and buffer-pool flush (see `ib_shutdown_t`). At the end, `srv_var_init()` resets the srv globals. For example, `max_dirty_pages_pct` becomes 90 for a later restart in the same process. | srv, buf, mtr/log, trx, undo, fil | exists |
| 5 | `ib_err_t ib_cfg_var_get_type(const char* name, ib_cfg_type_t* type)` | Case-insensitive lookup (`strcasecmp`). Returns `DB_SUCCESS` or `DB_NOT_FOUND`. Mutex-protected. | srv | exists |
| 6 | `ib_err_t ib_cfg_set(const char* name, ...)` | Variadic. The type of the single value argument comes from the variable type: `ib_bool_t`, `ulint`, `ulong`, `const char*` or `ib_cb_t`. Errors: `DB_NOT_FOUND` (unknown name). `DB_READONLY` (the variable is `READONLY`, or `READONLY_AFTER_STARTUP` and the server was started). `DB_INVALID_INPUT` (out of min/max range, or a failed parse/validation). Strings are **not copied**: the caller owns them. | srv (+ the owning subsystem globals) | exists |
| 7 | `ib_err_t ib_cfg_get(const char* name, void* value)` | Writes the value into `*value`. For text variables it returns a pointer to internal storage. Returns `DB_NOT_FOUND` for an unknown name. Note that `adaptive_hash_index` is reported **inverted** (see §8). | srv | exists |
| 8 | `ib_err_t ib_cfg_get_all(const char*** names, ib_u32_t* names_num)` | `malloc`s an array of the 36 names (in table order). The caller `free()`s the array but not the strings. Returns `DB_OUT_OF_MEMORY` if allocation fails. | — | exists |
| 9 | `ib_err_t ib_cfg_init(void)` | Copies the default table, initializes the cfg mutex, and applies the defaults listed in §8. Called by `ib_init`. Public in 1.0.6. | srv | exists |
| 10 | `ib_err_t ib_cfg_shutdown(void)` | Zeroes the cfg table and frees the mutex. Called by `ib_shutdown`. Public in 1.0.6. | srv | exists |

## 2. Transactions, savepoints, table lock (10)

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 11 | `ib_trx_t ib_trx_begin(ib_trx_level_t ib_trx_level)` | Allocates a client trx and starts it at the given isolation level. Returns the handle. Asserts that the start succeeds. | trx, undo, srv | exists |
| 12 | `ib_err_t ib_trx_start(ib_trx_t ib_trx, ib_trx_level_t ib_trx_level)` | Restarts a handle that is in the `TRX_NOT_STARTED` state, typically after the deadlock detector rolled it back. Returns `DB_ERROR` if the handle is already active. Asserts that the level is in 0..3. | trx | exists |
| 13 | `ib_trx_state_t ib_trx_state(ib_trx_t ib_trx)` | Returns `trx->conc_state` cast directly to the enum (NOT_STARTED=0, ACTIVE=1, COMMITTED_IN_MEMORY=2, PREPARED=3). | trx | exists |
| 14 | `ib_err_t ib_trx_release(ib_trx_t ib_trx)` | Frees the handle (`trx_free_for_client`). Use it on a handle that was rolled back by deadlock or timeout. Returns `DB_SUCCESS`. | trx | exists |
| 15 | `ib_err_t ib_trx_commit(ib_trx_t ib_trx)` | Commits, releases the schema latch, frees the handle and wakes the master thread. Always returns `DB_SUCCESS` (internal failure asserts). | trx, undo, mtr/log, lock, dict, srv | exists |
| 16 | `ib_err_t ib_trx_rollback(ib_trx_t ib_trx)` | Full rollback (`trx_general_rollback`), schema unlock, frees the handle, wakes the master thread. Returns `DB_SUCCESS`. | trx, undo, row, lock, dict | exists |
| 17 | `void ib_savepoint_take(ib_trx_t ib_trx, const void* name, ib_ulint_t name_len)` | Binary-compares the name and replaces any existing savepoint with the same name. Asserts that trx is non-NULL, name is non-NULL, `name_len>0`, and the trx is started. | trx, undo | exists |
| 18 | `ib_err_t ib_savepoint_release(ib_trx_t ib_trx, const void* name, ib_ulint_t name_len)` | Removes the named savepoint. Returns `DB_SUCCESS` or `DB_NO_SAVEPOINT`. | trx | exists |
| 19 | `ib_err_t ib_savepoint_rollback(ib_trx_t ib_trx, const void* name, ib_ulint_t name_len)` | Partial rollback to the savepoint. Later savepoints are freed. **Locks are not released.** With `name==NULL`, rolls back to the first savepoint. Errors: `DB_ERROR` (trx not started, which is also logged) and `DB_NO_SAVEPOINT`. | trx, undo, row | exists |
| 20 | `ib_err_t ib_table_lock(ib_trx_t ib_trx, ib_id_t table_id, ib_lck_mode_t ib_lck_mode)` | Takes a table lock through a dummy select graph. **Only IS or IX are allowed (asserts otherwise).** Returns `DB_TABLE_NOT_FOUND` if the table is unknown. Can return lock errors such as `DB_LOCK_WAIT` or `DB_DEADLOCK`. The trx must be started. | lock, dict, pars/que, trx | exists |

## 3. Schema / DDL (26)

Table names are `"db/table"`. `ib_table_name_check` requires exactly one `/`, a length of at least 2, and no leading or trailing `/`, `./` or `../`. A bad name gives `DB_DATA_MISMATCH`. On Windows, names are lowercased. Calls that need the dictionary latch in **exclusive** mode return `DB_SCHEMA_NOT_LOCKED` without it.

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 21 | `ib_err_t ib_table_schema_create(const char* name, ib_tbl_sch_t* ib_tbl_sch, ib_tbl_fmt_t ib_tbl_fmt, ib_ulint_t page_size)` | Builds an in-memory table definition and normalizes the name. `page_size` is ignored (set to 0) unless the format is COMPRESSED. A compressed page size of 1/2/4/8/16 KiB needs `file_per_table` and a Barracuda format, else `DB_UNSUPPORTED`. COMPRESSED gives `DB_UNSUPPORTED` in builds without `WITH_ZIP`. Other errors: `DB_DATA_MISMATCH` (bad name) and `DB_OUT_OF_MEMORY`. | dict | exists |
| 22 | `ib_err_t ib_table_schema_add_col(ib_tbl_sch_t ib_tbl_sch, const char* name, ib_col_type_t ib_col_type, ib_col_attr_t ib_col_attr, ib_u16_t client_type, ib_ulint_t len)` | Errors: `DB_DUPLICATE_KEY` (name already used, case-insensitive). `DB_ERROR` when the name is longer than 192, VARCHAR/CHAR/BINARY has `len==0`, INT `len` is not 1/2/4/8, FLOAT is not 4, DOUBLE is not 8, or the schema is already bound to a table. `DB_OUT_OF_MEMORY`. | dict, data | exists |
| 23 | `ib_err_t ib_table_schema_add_index(ib_tbl_sch_t ib_tbl_sch, const char* name, ib_idx_sch_t* ib_idx_sch)` | Creates an index definition owned by the table schema. Errors: `DB_INVALID_INPUT` for the name `GEN_CLUST_INDEX`, `DB_DUPLICATE_KEY` for an existing name, `DB_ERROR` (schema already bound to a table), `DB_OUT_OF_MEMORY`. Quirk: an `else` is missing after the bound-table check, so a bound schema still gets the index added even though the call returns `DB_ERROR`. | dict | exists |
| 24 | `void ib_table_schema_delete(ib_tbl_sch_t ib_tbl_sch)` | Frees the schema and the index schemas it owns. Drops the table handle count if the schema is bound to a table. | dict | exists |
| 25 | `ib_err_t ib_index_schema_create(ib_trx_t ib_usr_trx, const char* name, const char* table_name, ib_idx_sch_t* ib_idx_sch)` | Creates a standalone index definition on an existing table, for use with `ib_index_create`. Errors: `DB_SCHEMA_NOT_LOCKED` (X latch required), `DB_INVALID_INPUT` (`GEN_CLUST_INDEX`), `DB_TABLE_NOT_FOUND`, `DB_DUPLICATE_KEY` (index name exists), `DB_OUT_OF_MEMORY`. | dict | exists |
| 26 | `ib_err_t ib_index_schema_add_col(ib_idx_sch_t ib_idx_sch, const char* name, ib_ulint_t prefix_len)` | Errors: `DB_COL_APPEARS_TWICE_IN_INDEX`, `DB_NOT_FOUND` (no such column), `DB_SCHEMA_ERROR` (a prefix is not allowed for this column type), `DB_OUT_OF_MEMORY`. | dict | exists |
| 27 | `ib_err_t ib_index_schema_set_clustered(ib_idx_sch_t ib_idx_sch)` | Marks the index clustered and unique. Clears the clustered flag on any previous clustered index of the same table schema. Returns `DB_SUCCESS`. | dict | exists |
| 28 | `ib_err_t ib_index_schema_set_unique(ib_idx_sch_t ib_idx_sch)` | Sets unique. Returns `DB_SUCCESS`. | dict | exists |
| 29 | `void ib_index_schema_delete(ib_idx_sch_t ib_idx_sch)` | Frees a standalone index schema. Asserts that it is not owned by a table schema. | dict | exists |
| 30 | `ib_err_t ib_table_create(ib_trx_t ib_trx, const ib_tbl_sch_t ib_tbl_sch, ib_id_t* id)` | Needs the X schema latch (`DB_SCHEMA_NOT_LOCKED`). If the table exists, returns **`DB_TABLE_IS_BEING_USED`** and sets `*id` to the existing id. `DB_SCHEMA_ERROR` for no columns or an index with no columns. Creates the table via `ddl_create_table`, then the clustered index (or `GEN_CLUST_INDEX` with DB_ROW_ID when none is given), then the secondary indexes. Upgrades the system file-format tag and returns the table id. | dict, row(ddl/merge), fsp, fil, btr, trx, undo, lock, mtr/log | partial: a compressed table gives `DB_UNSUPPORTED` |
| 31 | `ib_err_t ib_table_rename(ib_trx_t ib_trx, const char* old_name, const char* new_name)` | Takes the X schema latch if it is not held (an error if a shared latch is held). Then `ddl_rename_table` (dictionary rows plus the .ibd file rename). Here the file is renamed after the commit. If a file that belongs to no table has the new name, 1.0.6 fails, and here the table keeps its old file name. A new name `<db>/#ddl-...` is `DB_DATA_MISMATCH`. | dict, row(ddl), fil, trx, lock | exists |
| 32 | `ib_err_t ib_table_drop(ib_trx_t trx, const char* name)` | Needs the X latch (`DB_SCHEMA_NOT_LOCKED`). Then `ddl_drop_table`, which can return `DB_TABLE_NOT_FOUND`. **Differs on purpose:** 1.0.6 frees the trees and deletes the file at once, or later if a cursor is open. Here that happens after the commit, and a rollback brings the table back. It also takes an X lock on the table until the transaction ends, so it can wait, and give `DB_LOCK_WAIT_TIMEOUT` or `DB_DEADLOCK`. | dict, row(ddl), fil, fsp, trx, lock | exists |
| 33 | `ib_err_t ib_table_truncate(const char* table_name, ib_id_t* table_id)` | Self-contained: uses its own SERIALIZABLE trx, X schema latch, an X table lock and `ddl_truncate_table`. Returns the new table id. On success it releases its trx; on failure it rolls back. `DB_TABLE_NOT_FOUND`. | dict, row(ddl), fsp, fil, btr, lock, trx | exists |
| 34 | `ib_err_t ib_table_get_id(const char* table_name, ib_id_t* table_id)` | Looks the name up in the dictionary (loading it if needed) under the dict mutex. Returns `DB_SUCCESS` or `DB_TABLE_NOT_FOUND`. | dict | exists |
| 35 | `ib_err_t ib_index_create(ib_idx_sch_t ib_idx_sch, ib_id_t* index_id)` | Needs the X latch on the trx the index schema was created with. A clustered definition triggers a full table rebuild (clone into a temp table, copy rows, rename); a secondary one goes through `row_merge` create, build and rename. Returns `index_id = (table_id<<32)\|index_id`. Lock errors are possible, and on failure the index is dropped. | row(merge/ddl), dict, btr, lock, trx, undo, mtr/log | partial: a clustered index on an existing table gives `DB_UNSUPPORTED` |
| 36 | `ib_err_t ib_index_drop(ib_trx_t trx, ib_id_t index_id)` | Needs the X latch. The high 32 bits of `index_id` give the table id and the low 32 bits the index id. Returns `DB_TABLE_NOT_FOUND` if the table or index is unknown, otherwise the `ddl_drop_index` result. **Differs on purpose:** 1.0.6 takes no table lock, so a running change can write into the freed tree. Here the call waits for an X lock on the table, with the schema latch released, and can return `DB_LOCK_WAIT_TIMEOUT` or `DB_DEADLOCK`. The index is then as before. `DB_CANNOT_DROP_CONSTRAINT` if a foreign key needs the index and no other one can take over. 1.0.6 commits the transaction; here a rollback brings the index back, and others can't change the table before the transaction ends. | dict, row(ddl), btr, fsp, lock | exists |
| 37 | `ib_err_t ib_index_get_id(const char* table_name, const char* index_name, ib_id_t* index_id)` | Returns the packed `(table_id<<32)\|index_id`, or `DB_TABLE_NOT_FOUND` if the table or index is missing. | dict | exists |
| 38 | `ib_bool_t ib_database_create(const char* dbname)` | **Returns `ib_bool_t`, not `ib_err_t`.** `IB_FALSE` if the name contains a path separator. With `file_per_table` it does `fil_mkdir(dbname)`, otherwise returns `IB_TRUE`. | fil, os | exists |
| 39 | `ib_err_t ib_database_drop(const char* dbname)` | `DB_INVALID_INPUT` for an empty name. Appends `/`, then drops every table of the database in its own SERIALIZABLE trx (commits on success, rolls back on error). When `file_per_table` is on, the empty directory goes after the last file, which can be later if a cursor is open. | dict, row(ddl), fil, os, trx | exists |
| 40 | `ib_err_t ib_schema_lock_shared(ib_trx_t ib_trx)` | Freezes the dictionary (S latch) if the trx holds no latch or already holds S. **Always returns `DB_SUCCESS`**, even when it holds X and does nothing. Here, a shutdown that begins during the wait gives `DB_INTERRUPTED`. **Differs on purpose:** if the transaction has done DDL, 1.0.6 undoes it with the S latch, and frees trees that purge may be using. Here the rollback gives the S latch back and waits for the X latch, so also for all others that hold the S latch. After a rollback to a savepoint, the transaction has the S latch again, unless the rollback has failed. No other DDL can come in between. | dict, trx | exists |
| 41 | `ib_err_t ib_schema_lock_exclusive(ib_trx_t ib_trx)` | Takes the X dict latch (`dict_lock_data_dictionary`) if no latch or X is held. Returns `DB_SCHEMA_NOT_LOCKED` if S is held. Here, a shutdown that begins during the wait gives `DB_INTERRUPTED`. | dict, trx | exists |
| 42 | `ib_bool_t ib_schema_lock_is_exclusive(const ib_trx_t ib_trx)` | `trx->dict_operation_lock_mode == RW_X_LATCH`. | trx | exists |
| 43 | `ib_bool_t ib_schema_lock_is_shared(const ib_trx_t ib_trx)` | `== RW_S_LATCH`. | trx | exists |
| 44 | `ib_err_t ib_schema_unlock(ib_trx_t ib_trx)` | Releases the X or S latch. Returns `DB_SCHEMA_NOT_LOCKED` if none is held. | dict, trx | exists |
| 45 | `ib_err_t ib_table_schema_visit(ib_trx_t ib_trx, const char* name, const ib_schema_visitor_t* visitor, void* arg)` | Needs the X latch. Calls `table(name, fmt, page_size, n_cols, n_indexes)`, then `table_col` for each user column, then `index`/`index_col` for each index. The `visitor->version` setting limits which callbacks run. A non-zero return from a callback aborts the walk and gives `DB_ERROR`. Also `DB_TABLE_NOT_FOUND` and `DB_SCHEMA_NOT_LOCKED`. `page_size` is 0 unless the table is compressed, and then in **bytes** (`(PAGE_ZIP_MIN_SIZE >> 1) << ssize`, 1024..16384), while `ib_table_schema_create` takes KiB; the Rust port reports it the same way. | dict | exists |
| 46 | `ib_err_t ib_schema_tables_iterate(ib_trx_t ib_trx, ib_schema_visitor_table_all_t visitor, void* arg)` | Needs the X latch. Scans `SYS_TABLES` with a cursor and calls `visitor(arg, name, name_len)` for each row; a non-zero return stops the scan. `DB_END_OF_INDEX` becomes `DB_SUCCESS`. | dict, row(sel), btr/pcur, mvcc, trx | exists |

## 4. Cursor (24)

The cursor wraps `row_prebuilt_t`. When it is created with a trx, `trx_assign_read_view` gives it a consistent-read snapshot. The default `select_lock_type` is `LOCK_NONE` (a consistent read). Row operations retry lock waits through `ib_handle_errors`:
* `DB_LOCK_WAIT` suspends the thread and retries.
* `DB_LOCK_WAIT_TIMEOUT` rolls back the whole trx when `rollback_on_timeout` is set. Otherwise it rolls back only the statement.
* `DB_DUPLICATE_KEY` and similar errors roll back to the statement savepoint.

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 47 | `ib_err_t ib_cursor_open_table(const char* name, ib_trx_t ib_trx, ib_crsr_t* ib_crsr)` | Normalizes the name and opens or loads the table (without the X latch it bumps the handle count). The cursor is on the clustered index. `ib_trx` may be NULL (attach later). `DB_TABLE_NOT_FOUND` if the table is missing or has no index. `DB_OUT_OF_MEMORY`. | dict, row, mvcc, trx | exists |
| 48 | `ib_err_t ib_cursor_open_table_using_id(ib_id_t table_id, ib_trx_t ib_trx, ib_crsr_t* ib_crsr)` | Same as above, by id (asserts id < 2^32). `DB_TABLE_NOT_FOUND`. | dict, row, mvcc | exists |
| 49 | `ib_err_t ib_cursor_open_index_using_id(ib_id_t index_id, ib_trx_t ib_trx, ib_crsr_t* ib_crsr)` | The packed id selects the table and the index. `DB_TABLE_NOT_FOUND` if either is missing. | dict, row, mvcc | exists |
| 50 | `ib_err_t ib_cursor_open_index_using_name(ib_crsr_t ib_open_crsr, const char* index_name, ib_crsr_t* ib_crsr)` | Opens a secondary-index cursor on the table of an existing cursor and shares its trx. `DB_TABLE_NOT_FOUND` if the index name is unknown. Notes whether the index is usable (`row_merge_is_index_usable`). | dict, row | exists |
| 51 | `ib_err_t ib_cursor_reset(ib_crsr_t ib_crsr)` | Frees the cached query graphs and resets prebuilt (detaches it from the trx). Returns `DB_SUCCESS`. | row, pars/que | exists |
| 52 | `ib_err_t ib_cursor_close(ib_crsr_t ib_crsr)` | Frees graphs and prebuilt, and decrements the table handle count (dict-locked variant if X is held). Returns `DB_SUCCESS`. | row, dict | exists |
| 53 | `ib_err_t ib_cursor_insert_row(ib_crsr_t ib_crsr, const ib_tpl_t ib_tpl)` | Needs a row tuple and a started trx. `DB_DATA_MISMATCH` if a NOT NULL column is NULL. Builds an INS_DIRECT graph (row id allocation, IX table lock, clustered plus secondary entries, undo). Errors include `DB_DUPLICATE_KEY`, `DB_LOCK_WAIT_TIMEOUT`, `DB_DEADLOCK`, `DB_TOO_BIG_RECORD` and `DB_OUT_OF_FILE_SPACE`. Bumps `srv_n_rows_inserted`. May trigger a statistics update. | row(ins), btr, page/rem, lock, trx, undo, mtr/log, buf, fsp, pars/que, srv | exists |
| 54 | `ib_err_t ib_cursor_update_row(ib_crsr_t ib_crsr, const ib_tpl_t ib_old_tpl, const ib_tpl_t ib_new_tpl)` | The cursor must be on the clustered index, or on a secondary index with cluster access set, else `DB_ERROR`. Diffs old and new row tuples into an update vector (`DB_DATA_MISMATCH` on a type or NOT NULL violation). Runs the update graph at the stored position. Can return `DB_RECORD_NOT_FOUND`, `DB_DUPLICATE_KEY` or lock errors. If the transaction itself has deleted the row since, or given it another key, 1.0.6 asserts in a debug build. A release build brings the row back, but not its secondary index entries. Here that is `DB_RECORD_NOT_FOUND`, and nothing changes. After a read without a lock that was an exact search for a whole primary key, or went through a secondary index, 1.0.6 has no stored position and returns `DB_RECORD_NOT_FOUND` for this function and the next one. Here they find the row by its key. | row(upd), btr/pcur, lock, trx, undo, mtr/log, pars/que | exists |
| 55 | `ib_err_t ib_cursor_delete_row(ib_crsr_t ib_crsr)` | The same clustered/cluster-access rule applies (`DB_ERROR`). Uses the row from the prefetch cache or restores the pcur. `DB_RECORD_NOT_FOUND` if the cursor is not positioned or the row is already delete-marked. (1.0.6 looks at the copy in the prefetch cache if there is one, and then doesn't notice that the transaction has deleted the row since.) Delete-marks the row via an update graph; purge removes it later. | row(upd), btr/pcur, lock, trx, undo, mtr/log | exists |
| 56 | `ib_err_t ib_cursor_read_row(ib_crsr_t ib_crsr, ib_tpl_t ib_tpl)` | Copies the current record (from the prefetch cache or by restoring the pcur) into the tuple. Externally stored BLOBs are copied into the tuple heap. `DB_RECORD_NOT_FOUND` if the cursor is not positioned or the row is gone. Also if the cursor reads only a secondary index and stands on an entry that the transaction still sees, but that is already marked as deleted because another transaction has deleted the row or changed its key there: `ib_cursor_next` stops on such an entry, here as in 1.0.6. `DB_ERROR` on a tuple/index mismatch. Asserts the trx is started. | row(sel), btr/pcur, page/rem, mtr, data | exists |
| 57 | `ib_err_t ib_cursor_prev(ib_crsr_t ib_crsr)` | `row_search_for_client(..., ROW_SEL_PREV)`. Returns `DB_END_OF_INDEX` at the start of the index. Honours MVCC, locks and the row cache. After a locking search that has found a row by its whole primary key, the gap between that row and the one before it stays unlocked, as in 1.0.6. Only if the two rows are on different pages, an insert between them waits here, but not in 1.0.6. | row(sel), btr/pcur, mvcc, lock, undo | exists |
| 58 | `ib_err_t ib_cursor_next(ib_crsr_t ib_crsr)` | Same, with `ROW_SEL_NEXT`. Returns `DB_END_OF_INDEX`. Uses the prefetch row cache. 1.0.6 fills it only for exact matches. Here `next` and `prev` without locks also read up to 15 rows of a page ahead, and forget them if their transaction changes that table or undoes something. They don't read ahead at READ UNCOMMITTED or with cluster access through a secondary index. | row(sel), btr/pcur, mvcc, lock, undo | exists |
| 59 | `ib_err_t ib_cursor_first(ib_crsr_t ib_crsr)` | Positions with an empty search tuple and `IB_CUR_G`. `DB_END_OF_INDEX` or `DB_RECORD_NOT_FOUND` on an empty table. | row(sel), btr, mvcc, lock | exists |
| 60 | `ib_err_t ib_cursor_last(ib_crsr_t ib_crsr)` | Same, with `IB_CUR_L`. | row(sel), btr, mvcc, lock | exists |
| 61 | `ib_err_t ib_cursor_moveto(ib_crsr_t ib_crsr, ib_tpl_t ib_tpl, ib_srch_mode_t ib_srch_mode, int* result)` | Needs a key tuple (asserts). Copies the user-defined ordering fields into the search tuple and searches with the cursor's match mode. Sets `*result` to the comparison of the key with the landed row (-1/0/1). Returns `DB_SUCCESS`, `DB_RECORD_NOT_FOUND` or `DB_END_OF_INDEX`, or lock errors. | row(sel), btr/pcur, page/rem (cmp), mvcc, lock | exists |
| 62 | `void ib_cursor_attach_trx(ib_crsr_t ib_crsr, ib_trx_t ib_trx)` | Asserts the cursor has no trx. Resets prebuilt, binds the trx and assigns a read view. Asserts the trx is started. | row, trx, mvcc | exists |
| 63 | `void ib_cursor_set_match_mode(ib_crsr_t ib_crsr, ib_match_mode_t match_mode)` | Stores the match mode used by `ib_cursor_moveto`. | row | exists |
| 64 | `void ib_cursor_set_simple_select(ib_crsr_t ib_crsr)` | Sets `prebuilt->simple_select = TRUE`. | row | exists |
| 65 | `ib_err_t ib_cursor_truncate(ib_crsr_t* ib_crsr, ib_id_t* table_id)` | Asserts the X schema latch. Takes an X table lock, **closes the cursor** (`*ib_crsr` is invalid afterwards), then `ddl_truncate_table` and returns the new table id. | row(ddl), dict, lock, fsp, btr | exists |
| 66 | `ib_bool_t ib_cursor_is_positioned(const ib_crsr_t ib_crsr)` | True if the pcur has a stored position and is (or was) positioned. | btr/pcur | exists |
| 67 | `ib_err_t ib_cursor_lock(ib_crsr_t ib_crsr, ib_lck_mode_t ib_lck_mode)` | Table lock with retry (`ib_trx_lock_table_with_retry`). Returns lock errors. | lock, pars/que, trx | exists |
| 68 | `ib_err_t ib_cursor_set_lock_mode(ib_crsr_t ib_crsr, ib_lck_mode_t ib_lck_mode)` | Takes IX for `IB_LOCK_X` and IS otherwise, then sets `select_lock_type` (the row lock mode for reads). Asserts the mode is at most `LOCK_NUM`. | lock, row | exists |
| 69 | `void ib_cursor_set_cluster_access(ib_crsr_t ib_crsr)` | `prebuilt->need_to_access_clustered = TRUE`: secondary-index reads also fetch the clustered row. | row | exists |
| 70 | `void ib_cursor_stmt_begin(ib_crsr_t ib_crsr)` | `prebuilt->sql_stat_start = TRUE`, which marks a new statement (read view and lock semantics). | row, trx | exists |

## 5. Tuple / column access (35)

A tuple is `{type: TPL_ROW|TPL_KEY, index, dtuple, heap}`. Integers are stored big-endian by `mach_write_int_type` / `mach_read_int_type`, which flip the top bit **only for UNSIGNED columns** (their `usign` argument); signed values are stored as plain two's complement. Since keys compare as bytes, 1.0.6 orders a signed `-1` after `1` (confirmed against the C library by the differential harness, CONFORMANCE.md §6). `IB_SQL_NULL` (0xFFFFFFFF) is the NULL length.

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 71 | `ib_err_t ib_col_set_value(ib_tpl_t ib_tpl, ib_ulint_t col_no, const void* src, ib_ulint_t len)` | `len==IB_SQL_NULL` sets NULL. A DATA_SYS column gives `DB_DATA_MISMATCH`. Copies into the tuple heap. INT needs `len` equal to the column length (else `DB_DATA_MISMATCH`) and is stored byte-swapped and sign-flipped. FLOAT and DOUBLE need sizes 4 and 8. CHAR is padded to the column length. Fixed-length ("capped") types truncate to the column length. `DB_OUT_OF_MEMORY`. | data, mach | exists |
| 72 | `ib_ulint_t ib_col_get_len(ib_tpl_t ib_tpl, ib_ulint_t i)` | Data length, or `IB_SQL_NULL`. | data | exists |
| 73 | `ib_ulint_t ib_col_copy_value(ib_tpl_t ib_tpl, ib_ulint_t i, void* dst, ib_ulint_t len)` | INT: asserts `len` equals the data length, then converts to host order. FLOAT/DOUBLE: converts if `len` matches, else returns 0. Others: copies `min(len, data_len)`. Returns the bytes copied, or `IB_SQL_NULL`. | data | exists |
| 74 | `const void* ib_col_get_value(ib_tpl_t ib_tpl, ib_ulint_t i)` | Raw pointer to the stored bytes (InnoDB format for INT/FLOAT), or NULL if the value is NULL. | data | exists |
| 75 | `ib_ulint_t ib_col_get_meta(ib_tpl_t ib_tpl, ib_ulint_t i, ib_col_meta_t* ib_col_meta)` | Fills type (mtype), attr (from prtype NOT_NULL/UNSIGNED/CUSTOM bits), type_len and `client_type` (prtype & 0xFF). Returns the data length (`UNIV_SQL_NULL` if NULL). | data, dict | exists |
| 76–83 | `ib_err_t ib_tuple_read_{i8,u8,i16,u16,i32,u32,i64,u64}(ib_tpl_t ib_tpl, ib_ulint_t i, ib_<T>_t* ival)` (8 functions) | `ib_tuple_check_int`: `DB_DATA_MISMATCH` if the column is not IB_INT, the size differs, or the column is UNSIGNED and a signed read is requested. `DB_UNDERFLOW` if `type_len==IB_SQL_NULL`. Then copies the value. **A NULL value is not reported as an error**; the output is left unchanged. | data, mach | exists |
| 84 | `ib_err_t ib_tuple_read_float(ib_tpl_t ib_tpl, ib_ulint_t col_no, float* fval)` | `DB_DATA_MISMATCH` unless the mtype is DATA_FLOAT. | data | exists |
| 85 | `ib_err_t ib_tuple_read_double(ib_tpl_t ib_tpl, ib_ulint_t col_no, double* dval)` | `DB_DATA_MISMATCH` unless the mtype is DATA_DOUBLE. | data | exists |
| 86–93 | `ib_err_t ib_tuple_write_{i8,i16,i32,i64,u8,u16,u32,u64}(ib_tpl_t ib_tpl, int col_no, ib_<T>_t val)` (8 functions; note that `col_no` is `int`) | Wrappers that call `ib_col_set_value(tpl, col_no, &val, sizeof val)`. The size must match the column length, else `DB_DATA_MISMATCH`. | data | exists |
| 94 | `ib_err_t ib_tuple_write_float(ib_tpl_t ib_tpl, int col_no, float val)` | `DB_DATA_MISMATCH` unless the column is DATA_FLOAT. | data | exists |
| 95 | `ib_err_t ib_tuple_write_double(ib_tpl_t ib_tpl, int col_no, double val)` | `DB_DATA_MISMATCH` unless the column is DATA_DOUBLE. | data | exists |
| 96 | `ib_tpl_t ib_tuple_clear(ib_tpl_t ib_tpl)` | Frees the heap and recreates an empty tuple of the same kind. **Returns the new handle; the old one is invalid.** | data, dict | exists |
| 97 | `ib_err_t ib_tuple_get_cluster_key(ib_crsr_t ib_crsr, ib_tpl_t* ib_dst_tpl, const ib_tpl_t ib_src_tpl)` | Takes a secondary key tuple and allocates a clustered search tuple holding a deep copy of the PK fields. `DB_ERROR` if the source is not a key tuple or is already clustered. `DB_DATA_MISMATCH` if it comes from another table. `DB_OUT_OF_MEMORY`. | dict, data | exists |
| 98 | `ib_err_t ib_tuple_copy(ib_tpl_t ib_dst_tpl, const ib_tpl_t ib_src_tpl)` | Deep copy. `DB_DATA_MISMATCH` if the type or index differs. Asserts `src != dst`. | data | exists |
| 99 | `ib_tpl_t ib_sec_search_tuple_create(ib_crsr_t ib_crsr)` | Key tuple for the cursor's index, with `n_unique_in_tree` fields. | dict, data | exists |
| 100 | `ib_tpl_t ib_sec_read_tuple_create(ib_crsr_t ib_crsr)` | Row tuple with all fields of the cursor's index. | dict, data | exists |
| 101 | `ib_tpl_t ib_clust_search_tuple_create(ib_crsr_t ib_crsr)` | Key tuple for the clustered index, with the user-defined ordering fields. | dict, data | exists |
| 102 | `ib_tpl_t ib_clust_read_tuple_create(ib_crsr_t ib_crsr)` | Row tuple with all table columns, including the 3 system columns. | dict, data | exists |
| 103 | `ib_ulint_t ib_tuple_get_n_user_cols(const ib_tpl_t ib_tpl)` | Row tuple: number of user columns of the table. Key tuple: number of user-defined ordering fields. | dict | exists |
| 104 | `ib_ulint_t ib_tuple_get_n_cols(const ib_tpl_t ib_tpl)` | `dtuple_get_n_fields`, which includes the system columns. | data | exists |
| 105 | `void ib_tuple_delete(ib_tpl_t ib_tpl)` | Frees the tuple heap. | data | exists |

## 6. Misc (6)

| # | C signature | Semantics | Layers | Rust |
|---|---|---|---|---|
| 106 | `void ib_set_client_compare(ib_client_cmp_t client_cmp_func)` | Sets the global `ib_client_compare`, which is used by `rem0cmp` for DATA_BLOB, DATA_CLIENT, DATA_VARCLIENT and DATA_DECIMAL, and for custom types. The default is `ib_default_compare` (memcmp, then length). | page/rem | removed on purpose: normalised keys fix the order of an index when it is written, so these types always compare as plain bytes, the 1.0.6 default |
| 107 | `void ib_logger_set(ib_msg_log_t ib_msg_log, ib_msg_stream_t ib_msg_stream)` | Replaces the global logger function and its stream (`fprintf`-compatible). | srv/ut | exists in C. In Rust, the engine logs through `tracing`. |
| 108 | `const char* ib_strerror(ib_err_t db_errno)` | Static message for each code (see §7). Unknown codes give `"Unknown error"`. | — | exists |
| 109 | `ib_err_t ib_status_get_i64(const char* name, ib_i64_t* dst)` | Case-insensitive (`ib_utf8_strcasecmp`) lookup among the 41 names in §9. Refreshes `export_vars` (`srv_export_innodb_status`) and widens ulint/ibool to i64. Returns `DB_NOT_FOUND`, or `DB_DATA_MISMATCH` for a non-int type (none exist in 1.0.6). | srv, buf, log, lock, row | exists |
| 110 | `ib_err_t ib_exec_sql(const char* sql, ib_ulint_t n_args, ...)` | Runs InnoDB internal SQL (`que_eval_sql`) in a new client trx under the dict mutex. Commits, or rolls back on error. Args are typed varargs triplets: `IB_CHAR/IB_VARCHAR, name, value` (a `$` prefix means an identifier, `:` a literal); `IB_INT, len, signed, name, value`; `IB_SYS, name, func, arg` (a user function). **Asserts that the SQL succeeded.** | pars/que, row, dict, trx, lock | unsupported: there is no SQL parser |
| 111 | `ib_err_t ib_exec_ddl_sql(const char* sql, ib_ulint_t n_args, ...)` | Same, but in a background trx holding the X dictionary latch for the whole query. | pars/que, dict, trx | unsupported: there is no SQL parser |

**Exported data symbol:** `extern ib_client_cmp_t ib_client_compare;`. Rust: removed together with `ib_set_client_compare`.

**Header macros** are not functions; they expand to `ib_table_schema_add_col` / `ib_cfg_set`. `capi/include/innodb.h` has them all.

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

Rust has no public counterparts of these.

### Extensions

Five functions that 1.0.6 does not have, for reads as of a past LSN ([design](../design/read-at-lsn.md)). They are not counted in the 111. No 1.0.6 function changes, except that a transaction of `ib_trx_begin_at_lsn` gets `DB_READONLY` from calls that write or lock.

| C signature | Semantics |
|---|---|
| `ib_err_t ib_trx_commit_with_lsn(ib_trx_t ib_trx, ib_u64_t* lsn)` | `ib_trx_commit` that also gives the commit LSN, 0 if the transaction wrote nothing. |
| `ib_err_t ib_trx_begin_at_lsn(ib_u64_t lsn, ib_trx_t* ib_trx)` | Starts a read-only transaction that sees the database as of `lsn`. Errors: `DB_MISSING_HISTORY` (purged, or before the startup), `DB_INVALID_INPUT` (above the current LSN); `*ib_trx` is then NULL. |
| `ib_err_t ib_lsn_readable(ib_u64_t* oldest, ib_u64_t* current)` | The LSNs that can be read at now. |
| `ib_err_t ib_history_set_retention(ib_u64_t log_bytes)` | Keeps the history of the last `log_bytes` bytes of log; 0 (default) none, `IB_HISTORY_KEEP_ALL` all until a trim. |
| `ib_err_t ib_history_trim(ib_u64_t lsn)` | Removes the history that only reads before `lsn` need. |

Two more are for the size of the buffer pool while the engine runs ([#371](https://github.com/inno-rs/inno-rs/issues/371)).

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
| `ib_err_t` | `enum db_err` | int-sized | `DbErr` |
| `ib_byte_t` | `unsigned char` | | `u8` |
| `ib_ulint_t` | `unsigned long` | **LP64: 8 bytes; Win64: 4 bytes** | `usize` or `u64` |
| `ib_opaque_t` | `void*` | | — |
| `ib_bool_t` | `ib_ulint_t` | same size as `unsigned long`, not `int` | `bool` |
| `ib_charset_t` | `ib_opaque_t` | | — |
| `ib_i8_t`…`ib_u64_t` | `<stdint.h>` fixed-width (MSVC `__intN`) | | — |
| `ib_id_t` | `ib_u64_t` | table id, or index id packed as `(table<<32)\|index` | `TableId`, `IndexId` |
| `ib_tpl_t` | `struct ib_tpl_struct*` (opaque) | | `Tuple` |
| `ib_trx_t` | `struct ib_trx_struct*` (really `trx_t*`) | | `Trx` |
| `ib_crsr_t` | `struct ib_crsr_struct*` | | `Cursor` |
| `ib_tbl_sch_t` | `struct ib_tbl_sch_struct*` | | `TableSchema` |
| `ib_idx_sch_t` | `struct ib_idx_sch_struct*` | | `IndexSchema` |
| `ib_msg_stream_t` | `FILE*` | | C only; Rust logs through `tracing` |
| `ib_cb_t` | `void (*)(void)` | generic callback (`pre_rollback_hook`) | `CfgCallback` |
| `ib_msg_log_t` | `int (*)(ib_msg_stream_t, const char*, ...)` | fprintf-like | C only; Rust logs through `tracing` |
| `ib_client_cmp_t` | `int (*)(const ib_col_meta_t*, const ib_byte_t*, ib_ulint_t, const ib_byte_t*, ib_ulint_t)` | returns 1/0/-1 | removed with `ib_set_client_compare` |
| `ib_schema_visitor_table_all_t` | `int (*)(void* arg, const char* name, int name_len)` | | `SchemaVisitor` |
| `ib_schema_visitor_table_t` | `int (*)(void*, const char* name, ib_tbl_fmt_t, ib_ulint_t page_size, int n_cols, int n_indexes)` | | `SchemaVisitor` |
| `ib_schema_visitor_table_col_t` | `int (*)(void*, const char* name, ib_col_type_t, ib_ulint_t len, ib_col_attr_t)` | | `SchemaVisitor` |
| `ib_schema_visitor_index_t` | `int (*)(void*, const char* name, ib_bool_t clustered, ib_bool_t unique, int n_cols)` | | `SchemaVisitor` |
| `ib_schema_visitor_index_col_t` | `int (*)(void*, const char* name, ib_ulint_t prefix_len)` | | `SchemaVisitor` |

### Structs

| Struct | Fields (in order) | Rust |
|---|---|---|
| `ib_col_meta_t` | `ib_col_type_t type; ib_col_attr_t attr; ib_u32_t type_len; ib_u16_t client_type; ib_charset_t* charset;` | `ColMeta`, without `charset` |
| `ib_schema_visitor_t` | `ib_schema_visitor_version_t version; table; table_col; index; index_col` (the last four are function pointers) | `SchemaVisitor` |

### Constants

| Name | Value | Rust |
|---|---|---|
| `IB_TRUE` / `IB_FALSE` | `0x1UL` / `0x0UL` | the same |
| `IB_SQL_NULL` | `0xFFFFFFFF` | the same |
| `IB_N_SYS_COLS` | 3 | the same |
| `MAX_TEXT_LEN` | 4096 | the same |
| `IB_MAX_COL_NAME_LEN` | 192 (`64*3`) | the same |
| `IB_MAX_TABLE_NAME_LEN` | 192 (`64*3`) | the same |
| `UNIV_NO_IGNORE` | `__attribute__((warn_unused_result))` on GCC | n/a (`#[must_use]`) |
| API version | current 3, revision 0, age 0 (`univ.i`) | `api_version()` |
| Version string | `"1.0.6.6750"` (`INNODB_VERSION_STR`, returned by cfg `version`) | `INNODB_VERSION_STR` |

### `ib_err_t` (`enum db_err`, `include/db0err.h`): 45 codes

Values follow the enum's own counting, with explicit initializers at 10, 30, 1000, 1500 and 2000. The message column is the `ib_strerror` text.

| Code | Value | `ib_strerror` text |
|---|---:|---|
| DB_SUCCESS | 10 | Success |
| DB_ERROR | 11 | Generic error |
| DB_INTERRUPTED | 12 | Operation interrupted |
| DB_OUT_OF_MEMORY | 13 | Cannot allocate memory |
| DB_OUT_OF_FILE_SPACE | 14 | Out of disk space |
| DB_LOCK_WAIT | 15 | Lock wait |
| DB_DEADLOCK | 16 | Deadlock |
| DB_ROLLBACK | 17 | Rollback |
| DB_DUPLICATE_KEY | 18 | Duplicate key |
| DB_QUE_THR_SUSPENDED | 19 | The queue thread has been suspended |
| DB_MISSING_HISTORY | 20 | Required history data has been deleted |
| DB_CLUSTER_NOT_FOUND | 30 | Cluster not found |
| DB_TABLE_NOT_FOUND | 31 | Table not found |
| DB_MUST_GET_MORE_FILE_SPACE | 32 | More file space needed |
| DB_TABLE_IS_BEING_USED | 33 | Table is being used |
| DB_TOO_BIG_RECORD | 34 | Record too big |
| DB_LOCK_WAIT_TIMEOUT | 35 | Lock wait timeout |
| DB_NO_REFERENCED_ROW | 36 | Referenced key value not found |
| DB_ROW_IS_REFERENCED | 37 | Row is referenced |
| DB_CANNOT_ADD_CONSTRAINT | 38 | Cannot add constraint |
| DB_CORRUPTION | 39 | Data structure corruption |
| DB_COL_APPEARS_TWICE_IN_INDEX | 40 | Column appears twice in index |
| DB_CANNOT_DROP_CONSTRAINT | 41 | Cannot drop constraint |
| DB_NO_SAVEPOINT | 42 | No such savepoint |
| DB_TABLESPACE_ALREADY_EXISTS | 43 | Tablespace already exists |
| DB_TABLESPACE_DELETED | 44 | No such tablespace |
| DB_LOCK_TABLE_FULL | 45 | Lock structs have exhausted the buffer pool |
| DB_FOREIGN_DUPLICATE_KEY | 46 | Foreign key activated with duplicate keys |
| DB_TOO_MANY_CONCURRENT_TRXS | 47 | Too many concurrent transactions |
| DB_UNSUPPORTED | 48 | Unsupported |
| DB_PRIMARY_KEY_IS_NULL | 49 | Primary key is NULL |
| DB_FATAL | 50 | InnoDB fatal error |
| DB_FAIL | 1000 | Failed, retry may succeed |
| DB_OVERFLOW | 1001 | Overflow |
| DB_UNDERFLOW | 1002 | Underflow |
| DB_STRONG_FAIL | 1003 | Failed, retry will not succeed |
| DB_ZIP_OVERFLOW | 1004 | Zip overflow |
| DB_RECORD_NOT_FOUND | 1500 | Record not found |
| DB_END_OF_INDEX | 1501 | End of index |
| DB_SCHEMA_ERROR | 2000 | Error while validating a table or index schema |
| DB_DATA_MISMATCH | 2001 | Type mismatch |
| DB_SCHEMA_NOT_LOCKED | 2002 | Schema not locked |
| DB_NOT_FOUND | 2003 | Not found |
| DB_READONLY | 2004 | Readonly |
| DB_INVALID_INPUT | 2005 | Invalid input |

`innodb::api::DbErr` has all of them with the same numbers. Inside, the engine has a smaller `DbErr` (`src/innodb/innodb0types.rs`). Its `IoError` becomes `DB_ERROR`, and `Panic` becomes `DB_FATAL`.

### Enums

| Enum | Members = value | Rust |
|---|---|---|
| `ib_cfg_type_t` | IB_CFG_IBOOL=0, IB_CFG_ULINT=1, IB_CFG_ULONG=2, IB_CFG_TEXT=3, IB_CFG_CB=4 | `CfgType` |
| `ib_col_type_t` | IB_VARCHAR=1, IB_CHAR=2, IB_BINARY=3, IB_VARBINARY=4, IB_BLOB=5, IB_INT=6, IB_SYS=8, IB_FLOAT=9, IB_DOUBLE=10, IB_DECIMAL=11, IB_VARCHAR_ANYCHARSET=12, IB_CHAR_ANYCHARSET=13. There is no 7: internally that value is DATA_SYS_CHILD. These map 1:1 to internal `DATA_*` mtypes; BINARY=DATA_FIXBINARY, VARBINARY=DATA_BINARY. | `ColType` |
| `ib_tbl_fmt_t` | IB_TBL_REDUNDANT=0, IB_TBL_COMPACT=1, IB_TBL_DYNAMIC=2, IB_TBL_COMPRESSED=3 | `TblFmt` |
| `ib_col_attr_t` (bit flags) | IB_COL_NONE=0, IB_COL_NOT_NULL=1, IB_COL_UNSIGNED=2, IB_COL_NOT_USED=4, IB_COL_CUSTOM1=8, IB_COL_CUSTOM2=16, IB_COL_CUSTOM3=32. These map to prtype DATA_NOT_NULL=256 and DATA_UNSIGNED=512, with the custom bits in prtype. | `ColAttr` |
| `ib_lck_mode_t` | IB_LOCK_IS=0, IB_LOCK_IX=1, IB_LOCK_S=2, IB_LOCK_X=3, IB_LOCK_NOT_USED=4, IB_LOCK_NONE=5, IB_LOCK_NUM=5. The values are cast directly to the internal `enum lock_mode` (IS, IX, S, X, **AUTO_INC=4**, NONE=5). | `LckMode` |
| `ib_srch_mode_t` | IB_CUR_G=1, IB_CUR_GE=2, IB_CUR_L=3, IB_CUR_LE=4 (must equal `PAGE_CUR_*`) | `SrchMode` |
| `ib_match_mode_t` | IB_CLOSEST_MATCH=0, IB_EXACT_MATCH=1, IB_EXACT_PREFIX=2 | `MatchMode` |
| `ib_trx_state_t` | IB_TRX_NOT_STARTED=0, IB_TRX_ACTIVE=1, IB_TRX_COMMITTED_IN_MEMORY=2, IB_TRX_PREPARED=3 | `TrxState` |
| `ib_trx_level_t` | IB_TRX_READ_UNCOMMITTED=0, IB_TRX_READ_COMMITTED=1, IB_TRX_REPEATABLE_READ=2, IB_TRX_SERIALIZABLE=3 | `TrxLevel` |
| `ib_shutdown_t` | IB_SHUTDOWN_NORMAL=0 (purge and ibuf merge first), IB_SHUTDOWN_NO_IBUFMERGE_PURGE=1, IB_SHUTDOWN_NO_BUFPOOL_FLUSH=2 (also skips the buffer-pool flush; recovery runs at the next start) | `ShutdownMode` |
| `ib_schema_visitor_version_t` | IB_SCHEMA_VISITOR_TABLE=1, _TABLE_COL=2, _TABLE_AND_INDEX=3, _TABLE_AND_INDEX_COL=4 | `SchemaVisitorVersion` |
| internal `ib_recovery_t` (range of `force_recovery`) | IB_RECOVERY_DEFAULT=0, IGNORE_CORRUPT=1, NO_BACKGROUND=2, NO_TRX_UNDO=3, NO_IBUF_MERGE=4, NO_UNDO_LOG_SCAN=5, NO_LOG_REDO=6 | exists: `RecoveryLevel`. From level 4 on, changes give `DB_READONLY`, unlike in 1.0.6 (`book/reference/concepts/recovery.md`). |

---

## 8. Configuration variables (`api0cfg.c`, 36 entries)

Names are matched case-insensitively. **Settable after startup** means the variable has flag `NONE`. `RO-after` means `READONLY_AFTER_STARTUP`, which returns `DB_READONLY` once `srv_was_started` is set. `RO` means always read-only.

Defaults are the effective values after `ib_init()`: the static initializer of the backing global, overridden by `ib_cfg_init()` (those overrides are marked *).

| Name | Type | Settable after startup | Range / validation | Default | Effect in this engine |
|---|---|---|---|---|---|
| adaptive_hash_index | IBOOL | RO-after | **inverted**: set(TRUE) disables AHI, and get returns `!btr_search_enabled` | get → FALSE (AHI enabled) | none, there is no such index |
| adaptive_flushing | IBOOL | RO-after | — | TRUE | none |
| additional_mem_pool_size | ULINT | RO-after | ≥ 512 KiB | 4 MiB* | none |
| autoextend_increment | ULONG | yes | 1..1000 (MB) | 8 | yes |
| buffer_pool_size | ULINT | RO-after | ≥ 5 MiB | 8 MiB* | yes; see also `ib_buffer_pool_resize` |
| checksums | IBOOL | RO-after | — | TRUE | yes |
| data_file_path | TEXT | RO-after | parsed by `srv_parse_data_file_paths_and_sizes`, else `DB_INVALID_INPUT` | `"ibdata1:32M:autoextend"`* | yes |
| data_home_dir | TEXT | RO-after | non-empty and must end in `/` or `\` | `"./"`* | yes |
| doublewrite | IBOOL | RO-after | — | TRUE | yes |
| file_format | TEXT | yes | name to id; an id above the max gives `DB_INVALID_INPUT` | `"Antelope"` (id 0) | yes |
| file_io_threads | ULINT | RO-after | 4..64 | 4* | only its value: after the start it is `2 + read_io_threads + write_io_threads` |
| file_per_table | IBOOL | yes | — | TRUE* | yes |
| flush_log_at_trx_commit | ULONG | yes | 0..2 | 1 | yes |
| flush_method | TEXT | RO-after | Unix: fsync, O_DSYNC, O_DIRECT, littlesync, nosync. Windows: normal, unbuffered, async_unbuffered. Anything else gives `DB_INVALID_INPUT` | `"fsync"`* (non-Windows) | yes. With `O_DIRECT` on Linux, a data file goes through the page cache if the file system refuses, which the log says once, or if its compressed pages are smaller than a block of the disk |
| force_recovery | ULINT | RO-after | 0..6 | 0 | yes |
| io_capacity | ULONG | yes | 100..1000000 | 200 | yes |
| lock_wait_timeout | ULINT | yes | 1..2^30 (s) | 60* | yes |
| log_buffer_size | ULINT | RO-after | ≥ 256 KiB | 384 KiB* | yes |
| log_file_size | ULINT | RO-after | ≥ 1 MiB | 16 MiB* | yes |
| log_files_in_group | ULINT | RO-after | 2..100 | 2* | yes |
| log_group_home_dir | TEXT | RO-after | parsed by `srv_parse_log_group_home_dirs` | `"."`* | yes |
| max_dirty_pages_pct | ULONG | yes | 0..100 | 75 (becomes 90 after a shutdown/restart cycle in the same process, via `srv_var_init`) | yes |
| max_purge_lag | ULONG | yes | 0..2^64-1 | 0 | yes |
| lru_old_blocks_pct | ULINT | yes | 5..95; a custom setter adjusts the LRU | 37* (`3*100/8`) | yes |
| lru_block_access_recency | ULINT | yes | 0..0xFFFFFFFF (ms) | 0* | yes |
| open_files | ULINT | RO-after | ≥ 10 | 300 | yes |
| read_io_threads | ULINT | RO-after | 1..64 | 4* | none |
| write_io_threads | ULINT | RO-after | 1..64 | 4* | none |
| pre_rollback_hook | CB (`ib_cb_t`) | yes | called by recovery before rolling back incomplete trxs | NULL | yes |
| print_verbose_log | IBOOL | yes | — | TRUE | yes |
| rollback_on_timeout | IBOOL | yes | on a lock wait timeout, rolls back the whole trx instead of only the statement | TRUE* | yes |
| stats_sample_pages | ULINT | yes | ≥ 1 | 8 | none |
| status_file | IBOOL | yes | — | FALSE | none |
| sync_spin_loops | ULONG | yes | 0..2^64-1 | 30 | none |
| use_sys_malloc | IBOOL | yes | — | FALSE | none |
| version | TEXT | **RO** (set gives `DB_READONLY`) | — | `"1.0.6.6750"` | yes |

A variable whose effect is "none" can be set and read as in 1.0.6, with the same checks. These are the reasons:

| Name | What 1.0.6 does with it | Why it does nothing here |
|---|---|---|
| adaptive_hash_index | Turns off the hash index that 1.0.6 builds over the pages that are read most | There is no such index. |
| adaptive_flushing | Writes changed pages at a steady rate, so that a checkpoint doesn't have to write many at once | It would change when every engine writes, and nobody has measured yet what that brings. 1.0.6 computes the rate once a second in `buf_flush_get_desired_flush_rate`: the number of changed pages, times the log written per second on average over about 20 seconds, divided by the capacity of the log, minus the pages that were written per second because the pool needed room. |
| additional_mem_pool_size, use_sys_malloc | The size of its own memory pool, and whether to use `malloc` instead of it | There is no such pool. All memory comes from the allocator of the program. |
| file_io_threads, read_io_threads, write_io_threads | 1.0.6 overwrites the first one at the start, and the others are the numbers of its I/O threads | The engine has no I/O threads of its own. Tokio's threads for blocking calls do the reads and writes, and the Tokio runtime sets their number. |
| stats_sample_pages | How many pages of an index 1.0.6 reads to estimate how many different keys it has | There are no such estimates. They are for a query optimizer, and no function of the API returns them. |
| status_file | Writes the report of the InnoDB monitor to the log every 15 seconds | There is no monitor. The status variables in section 9 have the most important numbers. |
| sync_spin_loops | How often a thread looks at a latch again before it goes to sleep | A task that waits for a page latch gives its thread to other tasks at once. Spinning would keep the thread from them. |

`print_verbose_log` turns off the messages of the start and the shutdown. 1.0.6 uses it for nothing else either.

**How large `buffer_pool_size` should be at least:** allow 128 KiB (8 pages) for each task that changes data at the same time. That is 5 MiB for 40 tasks, and the default of 8 MiB for 64. With far fewer, statements fail with `DB_OUT_OF_MEMORY`, and in the extreme case tasks can wait for each other's pages for ever. This is a rule of thumb from measurements, not a proven bound. With 5 MiB and tasks that all split pages of their own tables at the same moment, 40 and 80 tasks had no failures, and from 120 tasks on statements failed ([`buffer-pool.md`](../design/buffer-pool.md), 3.11).

`max_dirty_pages_pct`, `lru_old_blocks_pct` and `lru_block_access_recency` work with every kind of buffer pool. The clock (`INNODB_POOL_EVICTION=clock`, and `vmcache` by default) keeps no list that could be divided again. So there a new `lru_old_blocks_pct` counts for the pages that are read from then on. A pool that somebody else has written may ignore them.

Five more variables are extensions and not in 1.0.6. `ib_cfg_get_all` doesn't list them.

| Name | Type | Settable after startup | Validation | Default |
|---|---|---|---|---|
| page_format | TEXT | RO-after | `plain`, `prefix` or `truncated`, else `DB_INVALID_INPUT` | `"plain"` |
| buffer_pool_impl | TEXT | RO-after | `auto`, `hash`, `vmcache` (or `vm`) or `array`, else `DB_INVALID_INPUT` | `"auto"` |
| buffer_pool_size_max | ULINT | RO-after | ≥ 5 MiB | the value of `buffer_pool_size` |
| io_backend | TEXT | RO-after | `std` or `io_uring`, else `DB_INVALID_INPUT` | `"std"` |
| read_ahead | TEXT | RO-after | `off`, `linear` or `tree`, else `DB_INVALID_INPUT` | `"tree"` |
| scan_pages | TEXT | RO-after | `off`, `own` or `counted`, else `DB_INVALID_INPUT` | `"own"` |

`buffer_pool_impl` is the kind of buffer pool. `auto` is `hash` today. `vmcache` falls back to
`hash`, with a message in the log, on a system that can't run it. `INNODB_POOL_IMPL` in the
environment overrides the variable at startup, and a wrong value there lets `ib_startup` fail
with `DB_INVALID_INPUT`.

`buffer_pool_size_max` is the size up to which `ib_buffer_pool_resize` can let the pool grow. If
it is smaller than `buffer_pool_size`, `ib_startup` fails with `DB_INVALID_INPUT` and a message in
the log. It only matters for a pool that can be resized. It stays when the size changes.

`io_backend` is how the engine reads, writes and syncs its files. `std` uses the calls of the
standard library on Tokio's threads for blocking calls. `io_uring` hands reads, writes and
fsyncs to the Linux kernel through a ring with a thread of its own. It falls back to `std`,
with a message in the log, on a system that can't run it: other systems than Linux, an old
kernel, or a container that forbids it. If the ring itself fails later, all reads and writes
return errors, and the process aborts if the kernel still has operations and none of
them ends for 60 seconds. The files are the same with both, so the variable can have
another value at each start. `INNODB_IO_BACKEND` in the environment overrides it at
startup, and a wrong value there lets `ib_startup` fail with `DB_INVALID_INPUT`.

`read_ahead` is how pages are read before anybody asks for them. `linear` reads the next 64
pages of a file once almost all of the 64 pages before them were used in order. `tree`, the
default, does that too, and it also looks up the next leaves of a scan in the index and reads
those, so it helps a scan whose leaves lie scattered in the file. `off` reads only what is asked
for.

**The default differs from 1.0.6**, which always reads ahead in the linear way and has no
variable for it. A program can only notice this by the time that its scans take and by what they
read from the disk. Scans of a table are faster with `tree`, but one that ends after a few leaves
can read some pages for nothing. `linear` brings back the way of 1.0.6.

With `linear` and `tree`, pages that were read ahead and not used yet
evict no others once they are a quarter of the pool; 1.0.6 has no such limit.
`INNODB_READ_AHEAD` in the environment overrides it at startup, and a wrong value there lets
`ib_startup` fail with `DB_INVALID_INPUT`.

`scan_pages` changes which pages leave the buffer pool when a scan of an index that is larger than
the pool reads from the disk with `read_ahead` = `tree`. With `own`, the default, the scan gives back
its own oldest page first, so that it doesn't push out those of the others. With `counted`, a page
that is used more often than others stays all the same. With both, a scan of an index that looks up whole rows in a
table larger than the pool leaves the pages that others use in the pool. With `off`, as in 1.0.6, a scan takes its pages
from everybody. It has no effect on results. `INNODB_SCAN_PAGES` in
the environment overrides it at startup, and a wrong value there lets `ib_startup` fail with
`DB_INVALID_INPUT`.

`page_format` is the page format of new indexes ([`page-format.md`](../design/page-format.md)).
`truncated` is the prefix format with records that leave out what all keys of their page begin
with ([`prefix-compression.md`](../design/prefix-compression.md)). What follows is true for both
new formats.

* The setting is ignored for typed keys (`INNODB_KEY_FORMAT=typed`), and for `REDUNDANT` and
  compressed tables. The system tables keep their format too, but a table of a user in the
  system tablespace can have a new one. Existing indexes keep their format, and all kinds work
  with all settings.
* **The first index in a new format changes the database for good:** 1.0.6 and older
  versions of this engine refuse to start with it, also after the index is dropped. Versions
  that only know `prefix` refuse a database that has had a `truncated` index. The
  attempt with 1.0.6 can destroy committed rows
  ([ON_DISK.md](ON_DISK.md#the-prefix-format-not-in-106)).
* Keys and rows have lower limits in such an index: 3,072 bytes for a key with its page
  number, and 6,500 bytes for the part of a row that is not stored externally. A larger one
  gives `DB_TOO_BIG_RECORD`.
* Pages of such an index are split in steps, so that others can go on meanwhile.
  `INNODB_PAGE_SPLIT=old` in the environment splits them as in 1.0.6
  ([`srv.md`](../../book/reference/architecture/srv.md#splitting-pages)).
* A backward scan that locks rows at `IB_TRX_READ_COMMITTED` takes fewer locks in such an
  index. If the first rows of a page were deleted and purged, 1.0.6 also locks the gap at the
  end of the page before, and an insert there waits. Here the insert doesn't wait. The rows
  that the scan returns and locks are the same, and nothing changes at higher levels.
* `INNODB_PAGE_FORMAT` in the environment overrides the variable at startup. It is meant for
  tests and benchmarks. A wrong value there lets `ib_startup` fail with `DB_INVALID_INPUT`.

Notes:
* Text values are stored **by reference**, not copied. `data_file_path` and `log_group_home_dir` are parsed into srv structures at set time.
* Numeric validation is inclusive min..max.

Some settings are read from the environment when the engine starts. They are extensions, too, and are described in [`srv.md`](../../book/reference/architecture/srv.md): `INNODB_REDO_LOG`, `INNODB_ROLLBACK_SEGMENTS` and `INNODB_PAGE_SPLIT`. `INNODB_KEY_FORMAT=typed` keeps the keys of new indexes in the format of 1.0.6 ([`normalized-keys.md`](../design/normalized-keys.md)). `INNODB_POOL_EVICTION` (`lru` or `clock`) is for tests.

## 9. Status variables (`api0status.c`, read with `ib_status_get_i64`)

Lookup is case-insensitive. Each value comes from `export_vars.innodb_*`, refreshed on every call. All are ULINT except `have_atomic_builtins` (IBOOL). Rust: all 41 can be read with `Engine::status_get_i64`.

* The times of lock waits are milliseconds, as in 1.0.6, although their names end in `_in_secs`. A wait is added when it ends. Only waits for record locks count, not those for table locks.
* `read_req_pending`, `write_req_pending` and `fsync_req_pending` count the calls for pages of data files and for the log that have begun and not ended. A call that waits for a free thread of the runtime is among them, which 1.0.6 doesn't count.
* `log_buffer_slot_waits` counts how often the log buffer was full, so that it had to be written before a change could begin. If it grows quickly, `log_buffer_size` is too small.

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

---

## 11. Differences in behaviour from 1.0.6

This is the complete list of what a program can notice. The extensions (reads as of a past LSN, the size of the buffer pool, and the settings in section 8) change nothing for a program that doesn't use them, except that `read_ahead` has another default than the way of 1.0.6 (section 8). It changes which pages are read early, and no results. The scenarios of `capi/ctest/tests/api_diff.rs` run on both engines and must give the same output, except for the list in that file. What the engine does when a disk or a file fails is explained in the book's chapter [When something fails](../../book/chapters/failures.html).

### Not supported

| What | Here | 1.0.6 |
|---|---|---|
| Creating compressed tables | `DB_UNSUPPORTED`. Compressed tables of a 1.0.6 database can be used. | Works |
| `ib_index_create` of a clustered index on an existing table | `DB_UNSUPPORTED` | An assertion fails |
| `ib_exec_sql`, `ib_exec_ddl_sql` | `DB_UNSUPPORTED` | An assertion fails for most input |
| `ib_set_client_compare`, `ib_client_compare` | Don't exist, so a program that uses them doesn't link | Set the order of `ANYCHARSET` columns |
| Some configuration variables | Have no effect. Section 8 names them and gives the reasons. | |

### Wrong calls

Where 1.0.6 fails an assertion, crashes or hangs, an error comes back, or the call does what was evidently meant.

| Call | Here |
|---|---|
| NULL handles and pointers, names that aren't UTF-8 | `DB_INVALID_INPUT`, NULL or `IB_FALSE`, by the type of the result |
| A cursor whose transaction has ended, and `ib_index_create` with a schema whose transaction has ended | `DB_ERROR`, the cursor until `ib_cursor_reset` and `ib_cursor_attach_trx`. 1.0.6 uses freed memory. Close, reset and delete still work. The handle of the ended transaction itself can't be used any more. |
| Calls before `ib_startup` or after `ib_shutdown` | `DB_UNSUPPORTED`; those for configuration before `ib_init` give `DB_ERROR`. A transaction or cursor that is still open after `ib_shutdown` gives errors, also when the engine runs again, and keeps two threads of the library until it is closed |
| A second `ib_startup` | `DB_ERROR` |
| `ib_trx_release` of an active transaction | Rolls it back |
| `ib_table_lock` with another mode than IS or IX | `DB_INVALID_INPUT` |
| `ib_schema_lock_shared` or `ib_schema_lock_exclusive` twice | `DB_SUCCESS` |
| `ib_cursor_next`, `ib_cursor_prev` or `ib_cursor_update_row` without a position | `DB_RECORD_NOT_FOUND` |
| `ib_cursor_moveto` with a row tuple | `DB_DATA_MISMATCH` |
| `ib_cursor_truncate` without the exclusive schema latch | `DB_SCHEMA_NOT_LOCKED` |
| `ib_cursor_truncate` that fails | Frees the cursor all the same, and sets it to NULL |
| `ib_table_schema_add_col` with an unknown type | `DB_INVALID_INPUT` |
| `ib_col_set_value` with an `IB_CHAR` value that is too short | Pads it with spaces; a binary value with zeros |
| A cascaded update that has to pad a CHAR value | `DB_ERROR` |

Some wrong calls aren't noticed, as in 1.0.6:

* Two threads must not use the same cursor, tuple or schema at the same time. They can share a transaction, also for calls at the same time. The call that ends it (`ib_trx_commit`, `ib_trx_commit_with_lsn`, `ib_trx_rollback` or `ib_trx_release`) waits for a statement that runs in another thread; other calls that have begun may get an error. But no call with the `ib_trx_t` may begin once the ending call has begun, because that frees the handle: such a call uses freed memory, and the library can't notice it. The threads have to agree on that. Calls with a cursor or an index schema of the transaction may still begin, and are errors then.
* A schema visitor can use the transaction of the visit, and even end it. The visit then goes on, but no call may use the handle any more. If it opens a table or takes the schema latch with another transaction, or with none, it waits for itself until another thread calls `ib_shutdown`. The same happens outside of a visitor, when a thread has the exclusive latch in one transaction and needs it in another.
* The logger must not call the library.
* `fork` after `ib_init` is not supported. The child has none of the background threads, and the files belong to the parent. It can only call `exec` or `_exit`. With `flush_method=O_DIRECT`, don't call `fork` while the engine does I/O: on older kernels a read that is under way can miss the memory of the parent (see `open(2)`).

### Statements and transactions

| What | Here | 1.0.6 |
|---|---|---|
| `ib_cursor_update_row`, `ib_cursor_delete_row` | Lock the row if the cursor has read it without an X lock, so they can wait. An update sets only the columns that differ between the two tuples. If the row is gone or has another key, `DB_RECORD_NOT_FOUND`. | The caller has to lock. Without that, changes that aren't committed are overwritten. |
| Two statements of one transaction at the same time, from two threads or tasks | The second one waits until the first one has ended, and after `lock_wait_timeout` gets `DB_LOCK_WAIT_TIMEOUT`. Then only this statement has failed, and it has done nothing. Reads without locks don't wait. | Nothing keeps them apart. If one fails, it can also undo changes of the other. |
| `ib_cursor_read_row` with READ UNCOMMITTED, for a row with long columns in pages of their own | Searches the row again and returns it as it is now. All columns are from one version, which can be newer than the one that the search found. While another transaction still stores or frees a long value of the newest version, it is the version before. If the row is gone, `DB_RECORD_NOT_FOUND`. A scan then goes on with `ib_cursor_next`, since only this row is gone. | Reads the pages that the row had at the search. After a rollback they can belong to another row, whose value is returned. |
| `ib_cursor_read_row` of a row that the transaction itself has written, if it has undone something since the search (with a savepoint, or because a statement has failed), or with another transaction than at the search | Searches the row again and returns what the transaction may see now, or `DB_RECORD_NOT_FOUND` if that is nothing | Returns the copy from the search with its undone values. Long columns are read from their old pages, which can belong to another row. |
| `ib_cursor_next` and `ib_cursor_prev` after a search with `IB_EXACT_MATCH` that takes no locks, in an index in which several rows can have the key | Go on with the next row, also after the last one with the key | If one row has the key, the row after it is skipped. If several have it, the process ends. |
| `ib_trx_commit` after more than 10,000 searches in the transaction with `IB_EXACT_MATCH` for a whole primary key, without locks | Commits | Can end the process. Each of these searches takes the latch of the hash index (`btr_search_latch`), and after 10,000 of them the transaction keeps it, but a transaction that still has it must not be freed (`trx_free`). This also happens with the hash index turned off, because the latch is taken all the same. A program that compares both engines in this way has to begin a new transaction before the 10,000th search. None of our benchmarks searches with `IB_EXACT_MATCH`. |
| A statement that fails | Is undone as a whole after every error, also after a failed read | Ends the process after a failed read |
| A panic in a call, which is an error of the engine | `DB_ERROR` and a log message. The transaction can only be rolled back: `ib_trx_commit` does that and returns an error. After a panic in the middle of a change to a page or of a commit, every call gives `DB_ERROR` until the next start, which may find the commit. | An assertion ends the process |
| A rollback that fails, for example because the disk is full | Returns the error, and goes on in the background: it is tried again after 1 to 60 seconds, as long as the error may pass, or else by the next start. Until then the transaction keeps its locks. | Ends the process |
| A commit that fails before it has taken effect | Rolls the transaction back and releases its locks | Ends the process after a failed read |
| Large values of one row that need more log than nine tenths of the log files, less 192 KB | Are stored. Each of their pages reserves its own room in the log, and waits for it if necessary. | Prints an error and overwrites log that recovery needs |
| Many transactions write at once and the log is nearly full | Each waits until its log has room | A margin for ten threads. Beyond that, needed log is overwritten. |
| More than 512 to 1024 transactions with changes at once | Possible, because there are 64 rollback segments | `DB_TOO_MANY_CONCURRENT_TRXS`, because it creates only one |
| `ib_cursor_moveto` with a lock at READ COMMITTED, to the first row of a page by its whole primary key | If the row can be locked at once, only the row is locked | Also locks the gap at the end of the page before, so that an insert there waits |

### Creating, changing and dropping tables

| What | Here | 1.0.6 |
|---|---|---|
| Opening a table that isn't committed yet | Only with the transaction that has created or renamed it. Others get `DB_TABLE_NOT_FOUND`. | Anybody can open it |
| Two transactions with DDL | The second one waits in `ib_schema_lock_exclusive` or `ib_database_drop` until the first one ends, also after its `ib_schema_unlock`. After `lock_wait_timeout` it gets `DB_LOCK_WAIT_TIMEOUT`. | Goes on after `ib_schema_unlock`. Both can then wait for each other. |
| A failed `ib_table_create` or `ib_index_create` | Only the statement is undone | A failed index build commits the transaction |
| A failed `ib_table_rename` | Only the statement is undone | Rolls back the whole transaction |
| Rollback of a CREATE TABLE, or a crash before its commit | Also deletes the file | Leaves the file, so the name can't be used again |
| Rollback of a RENAME, or a crash before its commit | The file keeps the old name, because it is renamed after the commit | The file keeps the new name |
| CREATE TABLE and RENAME with a name whose file exists, but belongs to no table | Work. The other file stays, and the table keeps the file name it has until the other one is gone. 1.0.6 can't open this table. | CREATE TABLE fails. RENAME can replace the other file. |
| Table names `<database>/#ddl-...` | `DB_DATA_MISMATCH`: files of tables that aren't committed yet have such names | Allowed |
| `ib_index_drop` | Doesn't commit, and is undone with its transaction. Waits for an X lock on the table, so it can give `DB_LOCK_WAIT_TIMEOUT` or `DB_DEADLOCK`. The space is free after the commit, once no cursor is open on the table. | Commits the transaction, takes no lock, and frees the tree at once |
| `ib_index_drop` of an index that a foreign key needs | `DB_CANNOT_DROP_CONSTRAINT` if no other index of the table begins with the same columns, in the child or the parent. A foreign key from a column to itself needs two such indexes. Turning the checks off for the transaction doesn't help. | For the child, an assertion stops the process. For the parent, the constraint goes on using the freed index. |
| `ib_index_create`, `ib_index_drop` and TRUNCATE after a crash | Can wait for transactions that are still being rolled back, or are prepared, and give `DB_LOCK_WAIT_TIMEOUT` | Don't wait. An index could lack rows. |
| `ib_cursor_next` or `ib_cursor_prev` from a position of before a TRUNCATE by another transaction | `DB_RECORD_NOT_FOUND`. As in 1.0.6, the current row can still be read, and after `ib_cursor_first`, `ib_cursor_last` or `ib_cursor_moveto` the cursor is on the new table. | `DB_END_OF_INDEX` in the middle of the scan. In the system tablespace it reads on in freed pages. |
| Reading a row of before the TRUNCATE that has columns in pages of their own | `DB_RECORD_NOT_FOUND` | Reads freed pages |
| TRUNCATE that fails, or a crash before its commit | The table has all its rows. After an error the transaction is still open with its earlier changes, unless the commit itself failed, which undoes the whole transaction. | Can leave a damaged table |
| TRUNCATE while a cursor is open on the table | The space of the old rows is free once the cursor has gone to the new table or is closed, or after the next start. | Freed at once |
| Reads with a cursor from before, while a TRUNCATE is running | Find all the old rows until it commits | Not protected. The caller must prevent it. |
| `ib_cursor_next` and `ib_cursor_prev` after an exact search that has read rows ahead | If the transaction has changed or rolled back anything since, or the cursor has another transaction, these rows are read again. The cursor can also turn round. | Return the rows as they were at the search, also those that the transaction itself has deleted since. Turning round stops the process. |
| A cursor on a dropped index | `DB_TABLE_NOT_FOUND` | Reads pages that are freed or belong to others |
| Rollback of a DROP TABLE, or a crash before its commit | The table is back with all its rows | Leaves a damaged table, or the next start finishes the drop |
| DROP TABLE and DROP DATABASE while a cursor is open on a table, or a foreign key check uses it | The name is free at the commit. The cursor can still read, and changes with it give `DB_TABLE_NOT_FOUND`. The space is free once the cursor is closed, or after the next start. | The table stays until the cursor is closed. A crash before that brings it back. DROP DATABASE waits. |
| DROP TABLE and DROP DATABASE while another transaction has changed or locked rows of a table | Lock the table in X mode until the transaction ends, so they wait for the other one, and can give `DB_LOCK_WAIT_TIMEOUT` or `DB_DEADLOCK`. Then the other tables that its foreign keys refer to are locked, too, in S mode. | Take no lock, and throw away the locks of others |
| DROP TABLE after a crash, if the undo log of an open transaction can't be read | `DB_LOCK_WAIT_TIMEOUT`, also with `force_recovery` 3: the transaction has a lock on every table. The rows can be read and saved in a new database. | Takes no lock |
| DROP TABLE and DROP DATABASE of a table whose definition is damaged | Work, and the name is free. `DB_CANNOT_DROP_CONSTRAINT` if a table refers to it (for DROP DATABASE, one of another database), and `DB_TABLE_IS_BEING_USED` while a transaction from before a crash has a lock on it. The pages in the system tablespace stay allocated for good, because they may belong to another table. A file is deleted only if it has the name of the table and no other table names its space id. The log says what stays. The same goes for a table that can be loaded, but whose rows name the file or an index of another one, or were only loaded in part with `force_recovery`. TRUNCATE of such a table gives `DB_CORRUPTION`. If the definition can't be read at the moment, the drop fails with `DB_ERROR`. | Fail, so the name can't be used again |
| A change of rows, or a read that locks them, through a cursor on a table that the same transaction has dropped | `DB_TABLE_NOT_FOUND` | Works until the cursor is closed, if that puts the drop off |
| A table that was renamed to a name without a database | Recovery finds its file | Recovery doesn't look there |

As in 1.0.6, `ib_database_drop` commits by itself, and so does TRUNCATE. With `ib_cursor_truncate`, this makes the earlier changes of the transaction permanent, and a rollback after it has nothing left to undo.

### Errors of disks and files

| What | Here | 1.0.6 |
|---|---|---|
| A write or an fsync of a data file fails | Nothing is written to data files until the next start, which recovers from the log. Until then you can read, and commit until the log is full. Then changes give `DB_ERROR`, and so does the shutdown. | Ends the process |
| The disk is full | The statement gets `DB_OUT_OF_FILE_SPACE`. Changed pages have their space already on most file systems. Where they don't, they stay in memory and are written once there is space. Until then the engine writes no other page either, and when the log is full, changes get this error, too. | Ends the process if a page can't be written |
| A tablespace of fewer than 64 pages can't grow | All free pages of the file are used. In a file of fewer than 32 pages, a change that needs more pages than there are gives `DB_OUT_OF_FILE_SPACE` before it changes anything. | A free page is missed if the search begins behind it. Only two pages are reserved, so a change that needs more can end halfway. |
| A write or an fsync of the log fails | The commit gives `DB_ERROR`, and so does every later one, with every value of `flush_log_at_trx_commit`, even if the transaction has only read: what it read may be lost. This is stricter than 1.0.6 would be if it went on: there, a commit without changes doesn't look at the log. Whether the first commit is on the disk shows after the next start. A rollback still works. | Ends the process |
| A page can't be read | The statement gives `DB_ERROR` | Ends the process |
| A page can't be read in the middle of a change of several pages | The engine stops. Every call gives `DB_ERROR` until the next start. | Ends the process |
| A page turns out to be damaged in the middle of a change of several pages | As above: the engine stops. If a dropped index can't be freed because of that, each start stops again until `force_recovery` is set. | Ends the process |
| A damaged page | The statement gives `DB_CORRUPTION` | Ends the process, unless `force_recovery` is set |
| The purge of old versions fails | Is tried again, after 1 to 60 seconds | Ends the process |
| File names after a power failure | Directories are synced after each file is created, renamed or deleted | Depends on the file system |

### Startup and recovery

| What | Here | 1.0.6 |
|---|---|---|
| The log at the last checkpoint is missing | The start gives `DB_CORRUPTION` | Goes on with an empty log, and committed changes are gone |
| The log is damaged behind the last checkpoint | The start gives `DB_CORRUPTION`, unless `force_recovery` is set | Goes on without the changes behind the damage, and advises to check the tables |
| A mini-transaction in the log is larger than 2 MB | Is recovered | Counts as damage, and it and all changes behind it are gone |
| The tablespace of a table that is created after a crash | Gets a higher id than all that the log names behind the last checkpoint | Can get the id of a dropped table that the log still names. After another crash, the changes of the old table can end up in the new one. |
| One of several log files is missing | The start gives `DB_ERROR` and creates no file | Gives an error, but creates an empty file first |
| A torn page whose copy in the doublewrite buffer is older than the last checkpoint | The start gives `DB_CORRUPTION` | Takes the old copy, and changes are gone |
| A damaged page that the log creates anew | Is made from the log | The start fails |
| A page that seems up to date after a crash | Is written again, because an earlier fsync may have failed | Is left alone |
| A crash with `INNODB_REDO_LOG=0` | The start gives `DB_CORRUPTION` | Has no such mode |
| One recovered transaction can't be rolled back | The others are rolled back | Ends the process |
| The definition of a table can't be read | Its changes are rolled back at the next start that can read it, and purged once it can be read | Ends the process |
| `force_recovery` 4 and higher | Changes give `DB_READONLY` | Allows changes |
| `force_recovery` below 4, and DDL that was open at the crash is not rolled back | Changes give `DB_READONLY` | Allows changes |
| `force_recovery=6` | Writes no file and leaves the log as it is | Starts a new log over the old one |
| `force_recovery` with a new database | Is ignored | |
| The file of a table can't be opened | The start gives `DB_ERROR` | Ends the process |
| A directory in the data directory can't be read | The start gives `DB_ERROR`, because there can be tables in it. The log of the engine names the directory. Only `lost+found` is left out. | Takes the tables in it for dropped |
| A start fails while it creates the database | It deletes its new files. If the process or the power ended, the next start names the files to delete. | The files stay, and the next start fails |
| Files of tables that can't be read, with `force_recovery` | As in 1.0.6, the start goes on without them. But nothing is purged or rolled back until a start can read all files. | Takes these tables for dropped |
| Database files that another engine has open | The start gives `DB_ERROR`. This engine and 1.0.6 don't see each other's locks. | Gives an error, too |

If all log files are missing after a crash, both engines create new ones without an error, and the changes that were only in the log are lost.

### Calls that are dropped

1.0.6 has nothing like this, because a call in C always runs to its end. In Rust, a future can be dropped at any time, and no change stays half done. The book's chapter [A call that is given up](../../book/chapters/cancelled.html) says for each call whether it is finished or undone.

### Files

[ON_DISK.md](ON_DISK.md) describes the formats. New indexes have normalised keys, which 1.0.6 can't read, unless `INNODB_KEY_FORMAT=typed` is set. 1.0.6 refuses a database that has ever had an index with `page_format=prefix` or `truncated`.
