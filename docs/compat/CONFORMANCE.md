# Conformance test plan: Embedded InnoDB 1.0.6 test-suite parity

**Reference sources (read-only, untrusted data). The copies below are never built or executed; the original
programs are built and run only from the pinned `oracle/` git submodule (same commit), see §7:**

| Source | Location | Upstream |
|---|---|---|
| Embedded InnoDB 1.0.6 `tests/` | `embedded_innodb_ref/embedded_innodb-1.0.6/tests` | https://github.com/nextgres/oss-embedded-innodb @ `20f627d05773b6fdc7eb25059882e10e96dc6525` |
| HailDB `tests/` (comparison only) | `embedded_innodb_ref/haildb/tests` | https://github.com/nextgres/oss-haildb @ `eb63370` |

**Licence note.** The reference test programs are GPLv2 (Oracle/Innobase 2008-2009). This document only *summarises*
what they do. The Rust tests are written from scratch from these summaries and the public API contract
(`api0api.h` semantics). Do not copy C source, comments or data tables into this repo. Phase 5 compiles the
*original* C files unchanged, but fetches them at CI time and never vendors them (see §5).

Layer key used below (the planned build order):
`L1` os/fil · `L2` buf pool · `L3` mtr+redo · `L4` fsp · `L5` btr+pcur · `L6` dict persistence · `L7` row ·
`L8` trx/undo/MVCC · `L9` lock · `L10` recovery · `L11` ib_* Rust API · `L12` C ABI.

**"Boot" = minimum stack for `ib_startup()` on an empty dir:** L1-L6 plus the L8 trx-sys header page and the doublewrite
area. That means creating `ibdata1` (32M autoextend), the `log/ib_logfile0..1` pair (2 x 32 MiB), the FSP header,
the SYS_* dictionary bootstrap, and the trx-sys/rseg header. L9 can be a stub that always grants, and L10 can be "clean
start only", until the tests that need them. Every test that calls `ib_startup` needs Boot. The "Deepest layer"
column names the highest layer whose *real* semantics the test asserts on.

ib_* groups: **CFG** (`ib_cfg_*`), **LIFE** (`ib_init/startup/shutdown`, `ib_logger_set`, `ib_api_version`,
`ib_strerror`, `ib_status_get_i64`), **DB** (`ib_database_create/drop`), **SCH** (`ib_table_schema_*`,
`ib_index_schema_*`, `ib_tbl_sch_add_*`, `ib_table_create/drop/truncate`, `ib_index_create`,
`ib_schema_lock_exclusive`, `ib_table_schema_visit`, `ib_schema_tables_iterate`), **TRX** (`ib_trx_begin/commit/
rollback/release/state`), **CUR** (`ib_cursor_*`), **TPL** (`ib_*_tuple_create`, `ib_tuple_*`), **COL** (`ib_col_*`).

---

## 1. Reference test inventory (Embedded InnoDB 1.0.6)

The suite has 24 executables (22 in `noinst_PROGRAMS`, plus `ib_deadlock` and `ib_perf1`, which are only built when
`pthread_barrier` is available), built from 27 `.c` files plus `test0aux.c/.h`. `ib_mt_drv` links
`ib_mt_base.c` + `ib_mt_t1.c` + `ib_mt_t2.c`. None of them call `ib_exec_sql`/`ib_exec_ddl_sql`. The reference
does run internal InnoDB-SQL (`que_eval_sql`) inside `ddl/ddl0ddl.c`, `dict/dict0crea.c` and `row/row0merge.c` for
create/drop/truncate/index build, so our DDL must reproduce those effects natively. A public SQL parser is **not**
needed.

Common to almost all: `ib_init` → `test_configure()` → `ib_startup("barracuda")` → `ib_database_create("test")`
(asserts `IB_TRUE`) → work → `ib_shutdown(IB_SHUTDOWN_NORMAL)`. All use `IB_TRX_REPEATABLE_READ` unless noted. The
tests check results with `assert()`. Output is `printf` only and is not compared against golden files. Files are
created relative to the cwd (`./`, `./log/`).

### 1a. Single-threaded API/DML tests

| Test | LOC | Exercises | Key assertions / expected output | Preconditions | Deepest layer · groups |
|---|---|---|---|---|---|
| `ib_cfg` | 180 | `ib_cfg_get_all`, `ib_cfg_get` on 31 named vars, `ib_cfg_set`, `ib_cfg_var_get_type`; test0aux config-file parser on `test.conf` (missing file → `perror`, OK). **No `ib_startup`.** | `data_home_dir` without trailing `/` → `DB_INVALID_INPUT`, with `/` → OK and reads back; `buffer_pool_size=0xFFFFFFFA` OK; `flush_method="fdatasync"` → `DB_INVALID_INPUT`; `lru_old_blocks_pct` valid only in 5..=95; `lru_block_access_recency=123`, `open_files=123` round-trip | none | L11 only · CFG, LIFE |
| `ib_logger` | 69 | `ib_logger_set(null_logger)` then startup/shutdown | nothing printed to stderr by engine | empty dir | Boot · LIFE |
| `ib_status` | 119 | `ib_status_get_i64` for 41 counters (IO, buf pool, dblwr, log, lock, row ops, `page_size`, `have_atomic_builtins`) | every name → `DB_SUCCESS`; prints values | empty dir | Boot (+counters in L1-L9) · LIFE |
| `ib_shutdown` | 114 | 10 × (`ib_init`, `test_configure`, `ib_cfg_set_bool_on/off("use_sys_malloc")`, sleep 2s, `ib_shutdown`). **No startup.** `--use-sys-malloc` option | every call OK; checks re-init after shutdown in one process, and that vars reset to defaults (checked externally) | none | L11 · CFG, LIFE |
| `ib_tablename` | 93 | `ib_table_schema_create` name validation | `""`,`a`,`ab`,`.`,`./`,`../`,`/`,`/aaaaa`,`/a/a`,`abcdef/` → `DB_DATA_MISMATCH`; `a/b` → OK | empty dir | Boot · SCH |
| `ib_test1` | 511 | T(c1 VARCHAR, c2 VARCHAR, c3 INT, PK(c1,c2)), COMPACT; insert 5+ rows, full scan, `update_row` c3+=100 where c1='x' via `moveto`+`sec/clust_search_tuple`, `delete_row`, rescan; `ib_tuple_copy`, `ib_col_get_meta/value`, `ib_tuple_read/write_u32`; prints API version | all `DB_SUCCESS`; printed scans reflect update/delete | empty dir | L7 (L8 commit) · LIFE DB SCH TRX CUR TPL COL |
| `ib_types` | 337 | T(c1 VARCHAR(10), c2 INT NOT NULL, c3 FLOAT, c4 DOUBLE, c5 BLOB, c6 DECIMAL, PK c1); `ib_tuple_write_float/double`, `ib_col_set_value` for blob/decimal("1.23") | insert with c2 unset (NULL) → `DB_DATA_MISMATCH`; after setting c2 → OK; scan prints all types | empty dir | L7 · SCH CUR TPL COL |
| `ib_test3` | 501 | Tables T8/T16/T32/T64 (signed + `IB_COL_UNSIGNED` ints); `ib_tuple_write/read_{i,u}{8,16,32,64}`; insert (1,-1),(100,-100); scan; drop each | values round-trip exactly (sign handling, byte order on disk) | empty dir | L7 · TPL COL |
| `ib_cursor` | 398 | T(c1 INT PK); `ib_cursor_first/next`, `ib_clust_search_tuple_create`, `ib_cursor_moveto` with `IB_CUR_GE`/`IB_CUR_G` | `=5` GE → `ret==0`; `>5` G → `ret<0`; range scans print expected subsets | empty dir | L5 (pcur) · CUR TPL |
| `ib_search` | 643 | T(c1 VARCHAR, c2 VARCHAR, c3 INT, PK(c1,c2)); 6 rows; `ib_cursor_set_match_mode` `IB_EXACT_MATCH` / `IB_CLOSEST_MATCH` / `IB_EXACT_PREFIX`; partial-key search tuples | 5 queries return exact expected row sets; last returns nothing (`DB_RECORD_NOT_FOUND`/`END_OF_INDEX`) | empty dir | L5 (+rem0cmp collation) · CUR |
| `ib_update` | 374 | T(c1 INT PK, c2 VARCHAR(10)); insert odd 1..9; `UPDATE c1=c1/2` (**PK update**, i.e. delete-mark+insert) with `ib_cursor_set_lock_mode(IB_LOCK_X)` | scan after update shows new keys | empty dir | L7 (clust key update) + L9 X-lock · CUR |
| `ib_index` | 296 | Prefix-index rules: PK(c1(4)) on VARCHAR OK; prefix on INT/FLOAT/DOUBLE/DECIMAL → `DB_SCHEMA_ERROR`; insert 'xxxxaaaa' then 'xxxxbbbb' | 2nd insert → `DB_DUPLICATE_KEY` (prefix uniqueness) | empty dir; optional page_size arg (0 = COMPACT) | L7 · SCH CUR |
| `ib_test2` | 472 | 100 × {create T(c1 VARCHAR(128) PK, c2 BLOB, c3 INT); 10 × trx{100 random inserts; random PK updates}; drop}; `ib_strerror`, `ib_trx_rollback`, `ib_index_schema_set_unique`; `--page-size N` → COMPRESSED | inserts/updates may return `DB_DUPLICATE_KEY`; else OK. Uses `srandom(time)`, so not deterministic | empty dir | L7 + BLOB extern pages (L4) + drop space · all DML |
| `ib_test5` | 508 | Despite its header comment, it is **single-threaded**. 1000 × {create T(c1 VARCHAR(128) PK, c2 BLOB, c3 INT, INDEX c3); random inserts; update via secondary-index cursor (`ib_cursor_open_index_using_name("c3")` + `ib_cursor_set_cluster_access`); drop} | dup-key tolerated | empty dir; `--page-size` | L7 sec-index maint. · CUR SCH |

### 1b. DDL / dictionary / restart

| Test | LOC | Exercises | Key assertions | Preconditions | Deepest layer · groups |
|---|---|---|---|---|---|
| `ib_drop` | 191 | DB `drop_test`; create t0..t9 (INT, **no explicit PK** → implicit DB_ROW_ID clustered index); open/close cursor on each; `ib_database_drop` | all OK; directory `drop_test/` and all `.ibd` removed | empty dir | L6 + fil delete · DB SCH |
| `ib_ddl` | 415 | T(c1 INT, c2 VARCHAR(10), c3 BLOB) via `ib_tbl_sch_add_varchar_col/blob_col`; random inserts; **online secondary index build** `ib_index_schema_create`+`ib_index_create` on c1, c2, c3(prefix 10) on a populated table; `ib_cursor_open_index_using_name`; rollback on failure | each index create commits OK | empty dir | L7 (row0merge equivalent) + L6 · SCH CUR |
| `ib_dict` | 584 | `ib_table_schema_visit` on `SYS_TABLES`/`SYS_COLUMNS`/`SYS_INDEXES` (SERIALIZABLE trx); 10 tables (c1 INT, c2 UNSIGNED INT, c3 VARCHAR(10) NOT NULL, PK(c1,c2)); `ib_schema_tables_iterate` + visitor callbacks (table/col/index/index-col) | visit without schema lock → `DB_SCHEMA_NOT_LOCKED`; with lock → OK; prints the full schema | empty dir | L6 (SYS_* readback) · SCH |
| `ib_compressed` | 117 | `ib_cfg_set("file_per_table", TRUE)` **after startup**; for page sizes {0,1,2,4,8,16}: create+drop `IB_TBL_COMPRESSED`; for {3,5,6,14,17,32,128,301}: schema_create must fail; `ib_database_drop` | as listed | empty dir; zip | L6 (flags only, no page I/O) · SCH CFG |
| `ib_zip` | 245 | idempotent "create if not exists" COMPRESSED 4K table T(c1 VARCHAR(10) PK, c2 INT); insert ('x',1); **no drop** | create → OK or `DB_TABLE_IS_BEING_USED`; insert → OK or `DB_DUPLICATE_KEY`; `DB_UNSUPPORTED` from schema_create is treated as skip | meant to be **re-run on existing files** (2nd run exercises reopen) ; zip | L4/L5 zip pages (page0zip + zlib) · SCH CUR |
| `ib_recover` | 350 | Phase I: T(c1 INT PK, c2 VARCHAR(256), c3 BLOB(8K)); 10 trx × 100 rows, commit each; then **`execvp(argv[0])` without shutdown** (simulated crash) → 2nd run startup does crash recovery, re-runs phase I | 1st run: 0 dups → restart; 2nd run: **all 10 trx hit `DB_DUPLICATE_KEY`** (assert dups==0 or ==N_TRX) → drop, clean shutdown | empty dir on 1st run; relies on `flush_log_at_trx_commit=1`; test0aux long options | L10 (redo replay + dict reload + BLOB) · all |

### 1c. Concurrency / stress / perf

| Test | LOC | Exercises | Key assertions | Preconditions | Deepest layer · groups |
|---|---|---|---|---|---|
| `ib_deadlock` | 541 | `lock_wait_timeout=3`, `open_files=8192`; T1,T2 (c1 INT PK, c2 INT); N=2 pthreads sync on `pthread_barrier`; even threads lock T1 then T2, odd threads lock T2 then T1, both in IX; 100 inserts each with `sleep(3)`; `ib_cursor_attach_trx`, `ib_cursor_reset`, `ib_trx_state`, `ib_trx_release` | inserts → OK / `DB_DEADLOCK` / `DB_LOCK_WAIT_TIMEOUT`; on success `ib_trx_state==IB_TRX_ACTIVE` then commit; on failure state != ACTIVE (engine already rolled back) then `ib_trx_release` | empty dir; pthread barrier; `--page_size` | L9 deadlock detect + timeout + L8 rollback · TRX CUR |
| `ib_mt_drv` (+`ib_mt_base`, `ib_mt_t1`, `ib_mt_t2`, `.h`) | 686+308+499+493+82 | Driver: 4 DDL + 16 DML threads for 100 s (default). Tables: base class (SELECT/DROP/TRUNCATE via `ib_table_truncate`), t1(first VARCHAR(128), last VARCHAR(128), score, ins_run, upd_run, PK(first,last)), t2(c1 INT PK, score, ins_run, upd_run). DML random select/insert/update/delete with `IB_LOCK_X` and `IB_LOCK_IS`; DDL random create/drop/truncate/alter (alter is a no-op); 10% rollbacks; per-error histograms | No hard correctness oracle. It must not crash or hang, every op returns an error code the stats table can count, and the final `SELECT *` + drop succeed | empty dir; long runtime | L9 + L6 concurrent DDL/DML (dict mutex, table drop while in use) · all |
| `ib_mt_stress` | 1212 | 64 threads, 1800 s default; `blobt3(A INT, D INT, B BLOB, C TEXT, PK(B(10),A,D), INDEX(D), INDEX(A), INDEX(C(255),B(255)), INDEX(B(5),C(10),A))`; 2000 seed rows; insert/update(B where A=?)/delete via sec index + cluster access; batches of 10, 10% rollback; `ib_tbl_sch_add_u32/blob/text_col`, `ib_index_schema_set_unique`, `ib_trx_state==IB_TRX_NOT_STARTED` → `ib_trx_release` | no crash; drop table+db OK at end | empty dir; long; `--page-size` | L9 + BLOB prefix sec indexes + purge · all |
| `ib_perf1` | 901 | N threads (default 1), each with its own Tn1/Tn2 (c1 INT PK, c2 INT); insert 1M rows in batches of 10k; copy Tn1→Tn2; nested-loop join count; times each phase (`ib_op_*`/`ib_stats_collect` are local helpers, not API) | timing only; `--page-size` → COMPRESSED | pthread barrier; large disk/time | L5-L8 perf · CUR TRX |

### 1d. `test0aux.c/.h` helpers (893 + 145 LOC)

| Helper | Behaviour to reproduce in a Rust test-support module |
|---|---|
| `OK(expr)` macro | on non-`DB_SUCCESS` print `#expr: ib_strerror(err)` and `exit(EXIT_FAILURE)` |
| `test_configure()` | mkdir `log`; `flush_method=O_DIRECT` (Win: `async_unbuffered`); `log_files_in_group=2`; `log_file_size=32M`; `log_buffer_size=384K`; `buffer_pool_size=5M`; `additional_mem_pool_size=4M`; `flush_log_at_trx_commit=1`; `file_io_threads=4`; `lock_wait_timeout=60`; `open_files=300`; `doublewrite`, `checksums`, `rollback_on_timeout`, `print_verbose_log`, `file_per_table` on; `data_home_dir="./"`; `log_group_home_dir="log"`; `data_file_path="ibdata1:32M:autoextend"` |
| `ib_longopts[]` + `set_global_option()` | `--ib-buffer-pool-size`, `-log-file-size`, `-disable-ahi`, `-io-capacity`, `-use-sys-malloc`, `-lru-old-ratio`, `-lru-access-threshold`, `-force-recovery`, `-log-dir`, `-data-dir`, `-data-file-path`, `-disble-dblwr`, `-disble-checksum`, `-disble-file-per-table` (typos are upstream's), `-flush-log-at-trx-commit`, `-flush-method`, `-read-threads`, `-write-threads`, `-max-open-files`, `-lock-wait-timeout` → `ib_cfg_set_*`. Note: it sets `"checksum"` (not `"checksums"`), `io_capacity`, `read_io_threads`/`write_io_threads`, and `flush_method` through `_int`. Our cfg must return the same errors for these. `print_usage`, `print_version` |
| `print_tuple`, `print_int_col`, `print_char_array`, `read_int_from_tuple` | walk `ib_tuple_get_n_cols`, use `ib_col_get_meta` type/len/attr to pick `ib_tuple_read_{i,u}{8..64}`/`float`/`double`, print SQL NULL, print chars via `ib_col_get_value`/`ib_col_copy_value` |
| `gen_rand_text` | random A-Z/a-z/0-9 text using `random()` (non-deterministic) |
| `config_parse_file/print/free` | tiny `name = value` parser, `#` comments; used only by `ib_cfg` |
| `drop_table(db, name)` | trx + `ib_schema_lock_exclusive` + `ib_table_drop` + commit |

### 1e. Run characteristics (measured with the native runner, §7)

Runtimes are for the original C library on macOS arm64 (Apple M-series; the library is built with `-O2`), wall
clock, one program at a time; most of the ~5 s floor is the clean shutdown flushing the 32 MiB log files.
"Exit" is what the C library run ends with, i.e. the behaviour our engine must reproduce.

| Program | Threads | Runtime | Exit (C library) | stdout | Config / run needs |
|---|---|---|---|---|---|
| `ib_cfg` | 1 | <1 s | 0 | nothing; stderr `test.conf: No such file or directory` (`perror`, optional config file) | no `ib_startup`; reads `./test.conf` if present |
| `ib_compressed` | 1 | 1 s | **1**: `ib_database_create(DBNAME): Unknown error` | nothing | upstream bug: `OK()` applied to the `ib_bool_t` that `ib_database_create` returns, so `IB_TRUE` (1) is treated as an error. Conformance = the same exit 1 and message |
| `ib_cursor` | 1 | 6 s | 0 | 29 lines (`SELECT ...` headings + rows) | `test_configure()` |
| `ib_ddl` | 1 | 7 s | 0 | nothing | `test_configure()` |
| `ib_dict` | 1 | 6 s | 0 | 104 lines: the `SYS_*` and `t0..t9` schemas as `CREATE TABLE`/`CREATE INDEX` text | `test_configure()` |
| `ib_drop` | 1 | 6 s | 0 | nothing | `test_configure()` |
| `ib_index` | 1 | 5 s | 0 | `API: 3.0.0` | optional page-size argument (unused by the runner) |
| `ib_logger` | 1 | 6 s | 0 | nothing; **stderr empty** (null logger) | `test_configure()` |
| `ib_recover` | 1 (re-execs itself) | 9 s | 0 | `API: 3.0.0` + 10 × `Recover OK` (second incarnation) | `execvp(argv[0])` without shutdown; recovery on the second start |
| `ib_shutdown` | 1 | 20 s | 0 | 10 × `*** STARTING INNODB ***` / `*** SHUTDOWN OF INNODB COMPLETE ***` | no `ib_startup`; `sleep(2)` × 10 |
| `ib_status` | 1 | 5 s | 0 | 41 × `name: value` (I/O, buffer pool, log, lock, row counters) | `test_configure()` |
| `ib_tablename` | 1 | 7 s | 0 | nothing | `test_configure()` |
| `ib_test1` | 1 | 7 s | 0 | 43 lines (progress + scans) | `test_configure()` |
| `ib_test2` | 1 | 11 s | 0 | `API: 3.0.0` + 100 × `Create table`/`Drop table` | `srandom(time)`: random data, deterministic output |
| `ib_test3` | 1 | 6 s | 0 | 420 lines (four tables' rows) | `srandom(time)` (not used for printed values) |
| `ib_test5` | 1 | 66 s | 0 | 1000 × `Create table`/`Drop table` | `srandom(time)` |
| `ib_types` | 1 | 6 s | 0 | 10 lines incl. one row of every type | `test_configure()` |
| `ib_update` | 1 | 5 s | 0 | 12 lines (rows before/after the key update) | `test_configure()` |
| `ib_zip` | 1 | 6 s per run | 0 | `API: 3.0.0`, `Creating compressed table with page size 4` | run **twice** in the same directory (second run reopens) |
| `ib_search` | 1 | 5 s | 0 | 14 lines (5 queries + rows) | `test_configure()` |
| `ib_deadlock` | 2 + main, `pthread_barrier` | not measured (Linux only; sleeps 3 s per phase) | 0 | spawn/insert progress, one `Thread#N - ...` outcome line per thread | `lock_wait_timeout=3`, `open_files=8192`; Linux only |
| `ib_mt_drv` | 4 DDL + 16 DML + main | 106 s | 0 | nothing; stderr: worker up/done lines and a per-operation error histogram | `test_time=100` s fixed; `srandom(time)` |
| `ib_mt_stress` | 64 + main | 1800 s | 0 | nothing; stderr `initial insertions = N` | `test_time=1800` s fixed, no option to shorten it |
| `ib_perf1` | 1 worker (`--threads`) + main, `pthread_barrier` | not measured (Linux only; 1 M rows) | 0 | phase lines and a timing table | Linux only; `--rows`, `--threads` |

### 1f. HailDB extras (eb63370), for reference only

HailDB has the same 1.0.6 programs with small edits (e.g. `ib_ddl` 63 changed lines, `ib_mt_stress` 31, `ib_cfg` 13,
`ib_deadlock` 0). It adds:

| Test | LOC | What | In 1.0.6 API? |
|---|---|---|---|
| `bug579934_open_index_by_name_segv` | 238 | `ib_cursor_open_index_using_name(crsr,"foobar")` → `DB_TABLE_NOT_FOUND`, no segfault | **Yes**: port as a regression in Phase 1 |
| `ib_client_compare` | 542 | `ib_set_client_compare` custom collation + `ib_cursor_prev` + full CRUD | No longer: both exist in 1.0.6, but our library does not provide `ib_set_client_compare` |
| `ib_duplicate_key_name` | 300 | `ib_get_duplicate_key` reports offending index | No (HailDB-only) |
| `ib_panic` | 77 | `ib_set_panic_handler`, `ib_error_inject` | No |
| `ib_table_statistics` | 363 | `ib_get_table_statistics`, `ib_update_table_statistics`, `ib_get_index_stat_n_diff_key_vals` | No |
| `ib_trx_is_interrupted` | 557 | `ib_set_trx_is_interrupted_handler`, `ib_trx_set_client_data` during index build | No |
| `run.sh` | 54 | libtool/valgrind prefix wrapper (BSD, from libdrizzle) | n/a |

---

## 2. Current Rust test structure (this repo)

| Aspect | Finding |
|---|---|
| Location | Unit tests only: `src/<mod>/<file>_tests.rs` / `_test.rs` (24 files) as `#[cfg(test)]` modules. 31 files contain `cfg(test)`. **No `tests/` integration dir**, no C tests. |
| Volume | about 406 `#[test]`/`#[rstest]` annotations, 11 `#[ignore]`. Heaviest: `lock0lock` (71), `rem0rec` (39), `buf0buf` (29), `fsp0fsp` (33), `dict0dict` (23). |
| Harness | `rstest` fixtures; `src/tests/test0pool.rs` builds a buffer pool stack; `src/tests/test0utils.rs` (`cfg(debug_assertions)`) builds in-memory pages/dtuples/B-trees. `pretty_assertions`, `criterion` (bench `fold_buffer`). |
| Files on disk | `srv0srv::Config::default()` uses `data_home="/tmp/"`, `log_dir="/tmp/"`. Fil tests create `/tmp/test_<uuid>.ibd`, but several reuse fixed `space_id` 20/0. `tempfile` is a normal dependency (should be a dev-dependency) and is **not used** by tests. Leftover files are not removed. |
| Global state | `ut0ut::GLOBAL_RUNTIME` (`Lazy<tokio Runtime>`), `#[ctor]` tracing init in `ut0dbg`. No engine singleton yet. |
| Parallel safety | **Not assumed**: CI (`.github/workflows/rust.yml`) runs `cargo test -- --test-threads=1` on toolchain 1.88, while `rust-toolchain.toml` pins 1.89.0. Shared `/tmp` names and fixed space ids make parallel runs fragile. |
| API layer | `innodb::api` (`src/api/api0*.rs`) declares the Rust form of 110 of the 111 `ib_*` functions; pure calls work, storage-backed calls return `DB_UNSUPPORTED` (see API.md). |
| Differential harness | Workspace crate `harness/` (not published): `Engine` trait, `ModelEngine` reference model, `InnodbEngine` (over `innodb::api`), `COracleEngine` (feature `c-oracle`, over `oracle/innodb-oracle`), proptest generators, lock-step runner, ported scenarios. See §6. |

---

## 3. Conventions for all new conformance tests

1. **Instance-scoped engine.** The Rust API (L11) exposes an `Engine`/`Config` value, not a process singleton. Each
   integration test creates `tempfile::TempDir` and points `data_home_dir` and `log_group_home_dir` into it, so
   `cargo test` runs in parallel. The C ABI (L12) wraps exactly one global `Engine` behind `ib_init`/`ib_shutdown`,
   and that global must support full re-init after shutdown (required by `ib_shutdown`).
2. **No cwd reliance in Rust.** The originals use `./` and `log/`. Rust ports pass absolute temp paths. The C harness
   (Phase 5) runs each binary as its own process with `cwd = fresh temp dir`.
3. **Deterministic randomness.** Every port replaces `srandom(time)` with `rand_chacha::ChaCha8Rng::seed_from_u64(seed)`.
   The seed defaults to a constant and can be overridden by `INNODB_TEST_SEED`. Failures print the seed. MT tests
   derive per-thread seeds as `seed ^ thread_idx`.
4. **Bounded runtime.** Long programs (`ib_test5` 1000 loops, `ib_mt_drv` 100 s, `ib_mt_stress` 1800 s,
   `ib_perf1` 1M rows) get a scaled-down default plus an `#[ignore]`d "full" variant, controlled by
   `INNODB_TEST_SCALE` / `INNODB_TEST_DURATION_SECS`.
5. **Stronger oracles than the originals.** Where the C test only prints, the Rust port also compares against an
   in-memory `BTreeMap` model (scan results, row counts after rollback, recovery contents).
6. **Error-code fidelity.** Assert the exact `DbErr` variant the C test accepts (e.g. `DataMismatch`,
   `SchemaError`, `SchemaNotLocked`, `TableIsBeingUsed`, `Deadlock`, `LockWaitTimeout`). Numeric values must match
   `db_err.h` for the C ABI.
7. Location: `tests/conformance/<ib_name>.rs` (one file per original) + `tests/common/mod.rs` (Rust equivalent of
   test0aux: configure, `print_tuple` → `Display`, `drop_table`, model checker). Name tests `ib_<orig>__<case>`.
8. **No copying of GPL text.** Each Rust test starts with a comment `// Behavioural port of ib_<x>.c (EI 1.0.6),
   re-implemented from docs/compat/CONFORMANCE.md`.

---

## 4. Phased porting plan

### Phase 0: layer unit and golden-format tests (L1-L10, before any ib_* exists)

We cannot run the reference here. Golden files must be (a) **hand-built from the format spec** inside the test,
byte by byte with `mach_write_*`, or (b) **generated elsewhere** by the Phase 6 sandbox job and stored as small,
licence-clean binary fixtures (data produced by running GPL code is not GPL source, but keep them minimal and
document their provenance in `tests/golden/README`).

| Area | Golden / unit checks |
|---|---|
| L1 fil | FIL header/trailer layout, page LSN + checksum (old InnoDB fold + new checksum), `.ibd` naming `db/table.ibd`, space flags (COMPACT vs zip ssize) |
| L2 buf | doublewrite block placement in ibdata1, checksum validation on read, LRU old-pct bounds 5..95 |
| L3 mtr/redo | log file header (LOG_GROUP_ID, start LSN, checkpoint 1/2 blocks at 512/1536), 512-byte log block header/trailer + checksum, every MLOG_* record type encoding (compressed ints `mach_*_compressed`) |
| L4 fsp | FSP header on page 0, XDES entries, inode pages, segment allocation, autoextend increment |
| L5 btr/page | COMPACT record header bits, infimum/supremum, page directory slots, `rem0cmp` ordering for every `IB_*` type incl. signed-int sign-bit flip, VARCHAR padding/collation used by `ib_search` |
| L6 dict | SYS_TABLES/SYS_COLUMNS/SYS_INDEXES/SYS_FIELDS record contents and root page numbers on DICT_HDR page, table id/index id allocation, `N_COLS` high bit for COMPACT |
| L7 row | clustered + secondary record build, externally stored BLOB (BTR_EXTERN_FIELD_REF 20 bytes), prefix index columns |
| L8 trx/undo | trx-sys header, rseg header, undo log header/records (insert/update), purge of delete-marked records |
| L9 lock | lock compatibility matrix, deadlock detector on synthetic wait-for graphs, timeout |
| L10 recovery | replay of a hand-built redo log over a hand-built page image (byte-equal result), checkpoint selection |

**Acceptance:** all layer tests pass in parallel (`cargo test` with no `--test-threads=1`), each in its own `TempDir`.
Every on-disk structure has at least one byte-exact golden test against the 1.0.6 layout spec. CI drops
`--test-threads=1`, `tempfile` moves to dev-deps, and fixed `/tmp` paths are removed.

### Phase 1: single-threaded API tests (Rust, needs L11 + Boot, L5-L8)

| Order | Port | Gate layer |
|---|---|---|
| 1 | `ib_cfg` | L11 cfg only (no Boot) |
| 2 | `ib_shutdown` (repeat init/shutdown; vars reset to defaults) | L11 lifecycle |
| 3 | `ib_logger`, `ib_status` | Boot |
| 4 | `ib_tablename` | Boot + SCH validation |
| 5 | `ib_cursor`, `ib_search` | L5 pcur + match modes |
| 6 | `ib_test1`, `ib_types`, `ib_test3` | L7 + L8 commit |
| 7 | `ib_update`, `ib_index`, HailDB `bug579934` | L7 PK update, prefix uniqueness, L9 X-lock stub OK |
| 8 | `ib_test2`, `ib_test5` (scaled) | BLOB extern, sec-index cluster access, table drop |

**Acceptance:** every assertion from §1a is reproduced with the same error code. Scan outputs match the in-memory model.
Running all of them concurrently in one `cargo test` passes, and 50 consecutive runs with random seeds are clean. No
leaked files remain outside the TempDir.

### Phase 2: DDL, dictionary and restart (L6, L10)

| Port | Notes |
|---|---|
| `ib_drop` | implicit DB_ROW_ID PK, `ib_database_drop` removes dir + all `.ibd` |
| `ib_ddl` | online `ib_index_create` on populated table (merge-sort build), prefix on BLOB |
| `ib_dict` | `SYS_*` visit, `DB_SCHEMA_NOT_LOCKED` without lock, iterate all tables |
| `ib_tablename` (re-run after restart) | names persist and validate identically |
| `ib_recover` | In Rust, the "crash" is: drop the `Engine` **without** clean shutdown (`Engine::crash_for_test()`, which aborts flushers and discards dirty pages) and then reopen the same dir. This is a separate process in the C harness. Expect all re-inserts → `DuplicateKey`, and BLOBs read back byte-equal |
| `ib_shutdown` + reopen | clean shutdown → reopen → data intact, no recovery needed (checkpoint LSN == flushed LSN) |
| Extra | kill-points at every mtr commit boundary for a small workload (fault-injection feature flag) with a model check after recovery |

**Acceptance:** all §1b assertions hold. Recovery reproduces exactly the committed set (model check) for 100 random
crash points. Dictionary contents survive restart.

### Phase 3: concurrency (L8 MVCC, L9 locks)

| Port | Notes |
|---|---|
| `ib_deadlock` | Use `std::sync::Barrier`. `lock_wait_timeout=3` is configurable and should be lowered for CI. Assert at least one of the two threads gets `Deadlock` or `LockWaitTimeout`, the loser's `trx_state != Active`, and the winner commits |
| `ib_mt_drv` (t1, t2, base) | 4 DDL + 16 DML threads. Default 10 s, full 100 s `#[ignore]`. DDL includes `ib_table_truncate` and drop-while-open (`TableIsBeingUsed`). Final consistency check: every surviving row's `ins_run/upd_run` ≤ current run number |
| `ib_mt_stress` | 64 threads, multi-column BLOB/TEXT prefix secondary indexes. Default 30 s, full 1800 s `#[ignore]`. After the run, run a CHECK TABLE equivalent: every secondary index entry has a matching clustered row, and the reverse |
| Isolation | Add Rust-only RR/RC/RU/SERIALIZABLE visibility tests, since the reference suite uses only RR (+ SERIALIZABLE for dict reads) |

**Acceptance:** no panics or hangs (watchdog timeout), the error histogram contains only codes the originals tolerate,
and post-run consistency checks pass. Each run logs its deterministic seed, and failing seeds are replayable.
`loom`/`shuttle` model tests cover the lock-table and trx-sys critical sections.

### Phase 4: compressed/zip and performance (optional scope)

| Port | Blocker / note |
|---|---|
| `ib_compressed` | Needs only schema flag validation ({0,1,2,4,8,16} OK, others error). It can land early as long as COMPRESSED creation is accepted. |
| `ib_zip`, `--page-size N` variants of `ib_test2/5`, `ib_deadlock`, `ib_mt_*`, `ib_perf1` | **Blocker: page0zip (zlib-deflated page format, modification log, BLOB zip pages).** This is a large subsystem. Until it exists, return `DB_UNSUPPORTED` from `ib_table_schema_create` for page_size>0. `ib_zip` explicitly tolerates that. The others assert and would fail, so run them with page_size 0 only. |
| `ib_perf1` | Criterion/bench target, not a pass/fail test. Track insert/copy/join throughput vs a baseline and alert on regressions above 20% |

**Acceptance:** if zip is in scope, the zip page round-trips against hand-built golden pages and `ib_zip` passes
twice on the same dir. Perf has a published baseline.

### Phase 5: original C tests unchanged against our C ABI

**Status:** done as the native runner of §7. The 24 programs are compiled unchanged from the
oracle submodule, linked against both the original C library and our C ABI, run and compared
(`cargo test -p innodb-capi-ctest --features c-oracle --test original_programs -- --ignored`).
Against ours, everything past `ib_startup` is an expected failure until the storage stack lands.
On macOS `ib_deadlock` and `ib_perf1` do not compile (no `pthread_barrier_t`). The table below
was the original design; where it differs from §7 (fetching at CI time instead of the submodule,
CMake), §7 is what exists.

| Item | Design |
|---|---|
| Artifacts | `crate-type = ["rlib", "staticlib", "cdylib"]` (or a separate `innodb-capi` crate); generated header `include/innodb.h` (cbindgen + hand-checked) that is **source-compatible with 1.0.6 `innodb.h`/`api0api.h`**: same type names, enum values, `DB_*` numbers, and macros `ib_cfg_set_int/text/bool_on/bool_off` |
| **Blocker: variadic `ib_cfg_set(const char*, ...)`** | Stable Rust cannot *define* C-variadic functions (`c_variadic` is unstable). Ship a ~30-line C shim (built with the `cc` crate) that looks up the var type and calls non-variadic Rust exports (`ib_cfg_set_ptr/_u64/_bool`). Calling the variadic `ib_msg_log_t` logger from Rust is fine. `ib_exec_sql`/`ib_exec_ddl_sql` (also variadic) are not used by any test: export stubs returning `DB_UNSUPPORTED` |
| Harness location | `tests-c/` dir containing **only** our own build glue (CMake `CMakeLists.txt` or a Rust `build.rs` using `cc`) + a pinned manifest `tests-c/UPSTREAM` (repo URL, commit `20f627d…`, SHA-256 of each `.c`). No GPL files are committed (`tests-c/.gitignore` excludes `upstream/`) |
| Fetch | CI step: `git clone` the pinned commit (or download the tarball), verify the hashes, copy `tests/*.c *.h` into `tests-c/upstream/` |
| Build | each of the 24 programs = `test0aux.c + <test>.c` (`ib_mt_drv` adds base/t1/t2), `-I include/`, link `libinnodb.a` (staticlib) + `-lpthread -lm -lz`. `ib_deadlock`/`ib_perf1` only where `pthread_barrier` exists (Linux; macOS lacks it, so skip there) |
| Run | a runner (Rust `xtask` or ctest) gives each binary a fresh temp cwd, a timeout, and extra args (`ib_mt_*`: shortened via a `-D` override only if upstream allows it, otherwise the full run in nightly only). `ib_recover` re-execs itself, so the runner just waits for it. `ib_zip` runs twice in the same dir. Also run under ASan/valgrind nightly |
| Licence hygiene | The resulting binaries are GPL-linked test artifacts. They are never distributed and only run in CI |

**Acceptance:** all 24 programs exit 0 on Linux CI (ignoring zip-dependent paths if Phase 4 is deferred). Nightly runs
the full `ib_mt_drv`/`ib_mt_stress` durations. An ABI check confirms `sizeof`/enum values in the generated header
match a list of expected numbers derived from the 1.0.6 header.

### Phase 6: cross-compatibility (C reference ⇄ Rust), sandbox/CI only

Build and run the reference **only inside an isolated CI container** (no network after fetch, throwaway
filesystem). It must never be run on developer machines, because the reference is untrusted data per project policy.

| Direction | Procedure | Oracle |
|---|---|---|
| C → Rust | Reference `libinnodb` runs a scripted workload (the reference tests with "no drop" patches applied *in the container*, or our own small C driver): tables of every type, BLOBs, sec indexes, multiple `.ibd`. Clean shutdown → tar the data dir → Rust opens it read/write | Rust scans equal a JSON dump emitted by the C driver; Rust-side page checksums validate |
| C crash → Rust recover | C driver `kill -9` mid-workload; Rust performs recovery | committed set equals the C driver's commit log |
| Rust → C | Rust creates the same workload → clean shutdown → reference opens it, runs its own CHECK, and dumps | dumps equal. Reference startup emits no "corruption" or "page checksum" errors |
| Rust crash → C recover | Rust `crash_for_test()` → reference recovery | same as above |
| Golden export | The job also writes minimal golden pages/log blocks back as artifacts for Phase 0 (byte fixtures plus a provenance note) |

**Acceptance:** all four directions pass for COMPACT format (plus zip if in scope) on every release candidate, with
hashes of compared dumps recorded in CI artifacts.

---

## 5. Summary mapping

| Gate (deepest layer) | Tests |
|---|---|
| L11 only (no Boot) | `ib_cfg`, `ib_shutdown` |
| Boot | `ib_logger`, `ib_status`, `ib_tablename` |
| L5 cursor | `ib_cursor`, `ib_search` |
| L7 row (+L8 commit) | `ib_test1`, `ib_types`, `ib_test3`, `ib_update`, `ib_index`, `ib_test2`, `ib_test5` |
| L6 dict / DDL | `ib_drop`, `ib_ddl`, `ib_dict`, `ib_compressed` (flags only) |
| L10 recovery | `ib_recover` |
| L9 lock | `ib_deadlock`, `ib_mt_drv`, `ib_mt_stress` |
| zip (page0zip) | `ib_zip`, `--page-size` variants |
| perf | `ib_perf1` |
| L12 C ABI | all 24 compiled unchanged (Phase 5) |

**Blockers:** (1) page0zip/zlib for `ib_zip` and all `--page-size` runs; (2) variadic `ib_cfg_set` needs a C shim for the C
ABI; (3) internal InnoDB-SQL used by reference DDL must be replaced natively; no public SQL parser is required by any
test; (4) `pthread_barrier` absent on macOS (`ib_deadlock`, `ib_perf1` are Linux-only in Phase 5); (5) the engine must be
instance-scoped and re-initialisable for parallel Rust tests and `ib_shutdown`.

---

## 6. Differential testing (oracles)

Besides ported programs, conformance is checked by **differential testing**:
the `harness` crate runs the same generated operation sequence on two engines
and compares every result (rows and `ib_err_t` codes), shrinking failures to a
minimal sequence. Book chapter: *Contributing → Differential testing and
oracles*.

| Oracle | What | Runs |
|---|---|---|
| `ModelEngine` | in-memory reference model of the `harness::Engine` contract (ordered maps per index, unique checks, undo log, savepoints; single connection) | `cargo test` (every PR) |
| `COracleEngine` | the original 1.0.6 C library via `oracle/innodb-oracle` | `oracle.yml`: `cargo test -p harness --features c-oracle --test c_oracle` (512 cases) |
| `InnodbEngine` | our `innodb::api` | `#[ignore]`d until the vertical slice |

| Test (`harness/tests/`) | Pair | Status |
|---|---|---|
| `differential::model_vs_model` | model vs model (+ invariant checks) | runs |
| `differential::harness_catches_*` | model vs deliberately buggy model; asserts detection and a shrunk case of at most 2-3 operations | runs |
| `differential::scenarios_on_model` | ported scenarios on the model | runs |
| `c_oracle::model_vs_c_oracle`, `c_oracle::scenarios_on_c_oracle` | model vs C library; scenarios on C | runs in `oracle.yml` |
| `c_oracle_fk::foreign_keys_match_c` | foreign keys: C library vs Rust row layer and dictionary loader | run by hand (see below); `oracle.yml` only compiles it |
| `c_oracle_locks::locks_and_waits_match_c` | our engine vs C library: who waits, deadlock victims, results and lock lists of random schedules with two or three transactions | run by hand; `oracle.yml` only compiles it |
| `differential::innodb_vs_model`, `differential::scenarios_on_innodb` | our engine vs model | `#[ignore]`: expected to fail until `Engine::startup` and the L1-L8 vertical slice (boot, dictionary, row insert/select/update, trx/undo) exist. `innodb_engine_reports_unsupported_until_vertical_slice` fails when that changes, as a reminder to un-ignore them |

**Key formats** (`harness/src/formats.rs`, `harness/src/dump.rs`). An index can
have typed (1.0.6) or normalised keys, and page layouts may change again.
Tests that compare pages byte for byte, or in which the C engine opens files
we wrote, run with typed keys only. Tests of behaviour, and tests in which our
engine opens files of the C engine, run once per entry of `formats::FORMATS`.
Databases of different formats are compared by contents: `Dump` lists the
schema of every table and the entries of every index in order, read forwards
and backwards through the public API. `logical` compares the formats with each
other and with themselves after a crash and a restart, `c_oracle` compares ours
with the C engine after the same operations, and `c_oracle_contents` opens the
files of the C engine.

**Foreign keys** (`harness/tests/c_oracle_fk.rs`). 1.0.6 embedded creates a
constraint only by writing `SYS_FOREIGN` / `SYS_FOREIGN_COLS` rows with the
internal SQL parser (`ib_exec_ddl_sql`). `ib_table_rename` then loads the
constraint into the cache (`dict_load_foreigns`). The test does this in C for a
RESTRICT, a CASCADE and a SET NULL child of one parent, and runs a statement
scenario. The statement outcomes (`DB_NO_REFERENCED_ROW`,
`DB_ROW_IS_REFERENCED`, cascaded deletes and updates, SET NULL, NULL keys) and
the final table contents must equal what `row0fk_tests::c_oracle_scenario`
expects of the Rust row layer. The Rust engine does not run over C files yet,
so the scenario is compared through these shared expectations. Then the Rust
loader reads the constraints from the C `ibdata1`:
- the cache links must be as in 1.0.6: loading a child does not load its
  parent; loading the parent loads every child;
- the rows that `DictDdl::add_foreign_constraints` writes must equal the C
  records byte for byte.

Known differences from 1.0.6 in the foreign key code (all others are in
[API.md](API.md#11-differences-in-behaviour-from-106)):
- In 1.0.6 embedded every column has `mbminlen = mbmaxlen = 0`
  (`ib_ucode_get_charset` returns NULL). So a cascaded update that has to pad
  a fixed-length CHAR value hits `ut_error` in `row_ins_cascade_calc_update_vec`
  and aborts the process. The port returns `DB_ERROR` there instead.
- 1.0.6 can only create a constraint through SQL text. The port, which has no
  SQL parser, has `DictDdl::add_foreign_constraints` (the checks of
  `dict_create_foreign_constraints_low`). Neither has a way to drop a single
  constraint: `ALTER TABLE ... DROP FOREIGN KEY` is MySQL-only.

**Ported scenarios** (`harness/src/scenarios.rs`, behavioural re-implementations
of §1a, no C copied): `ib_test1` (all its flows: create, insert, ordered scan,
`c3 += 100` for `c1 = 'a'` via a partial-key `GE` walk, delete of the first row
at `'b'`, rescan; plus a duplicate-key re-insert), `ib_cursor` (G/GE/L/LE in
both directions), `ib_index` (prefix uniqueness on the clustered key),
integer ordering, rollback and savepoints.

**1.0.6 behaviours established by model vs C** (now in the model and, where
they affect encoding, in `innodb::api`):

1. Integers are stored big-endian with the top bit flipped for UNSIGNED
   columns only (`mach_write_int_type`), and keys compare as bytes: a signed
   `-1` sorts after `1`; an unsigned value with the top bit set sorts before
   `0`. `ib_test3` round-trips such values but never checks their order.
2. `ib_cursor_moveto` with a partial key compares all user-defined fields of
   the index; unset fields are SQL NULL (smallest), so `G` behaves like `GE`
   and `L` like `LE` for a prefix.
3. Search values are truncated to the column length but not to an index
   prefix length.

**Scope limits of the model** (not compared yet): concurrency, locks and lock
waits, MVCC across connections, non-binary collation cases (generator uses
`[a-z]` only), CHAR padding, numeric FLOAT/DOUBLE/DECIMAL semantics (they are
carried as bytes), COMPRESSED tables, update/delete on implicit
`GEN_CLUST_INDEX` tables (insert and scan are modelled), transactional DDL.
Extending the model and the generator is the way to bring each of these under
differential test. The full list of what the original programs use and the
harness does not cover is in §8.

---

## 7. Native runner: the original programs on the C library and on ours

`capi/ctest/tests/original_programs.rs` (feature `c-oracle`, needs the submodule). One command:

```sh
git submodule update --init oracle/innodb-c/embedded_innodb
cargo test -p innodb-capi-ctest --features c-oracle --test original_programs -- --ignored
# one program:   ... --test original_programs -- --ignored ib_test1
# keep outputs:  INNODB_CONFORMANCE_OUT=/tmp/conf cargo test ...
```

On Linux, the manual GitHub workflow `conformance.yml` (Actions → *Conformance (original 1.0.6
programs)* → *Run workflow*) runs the same command and uploads every run's raw and normalised output.
It never runs on pull requests.

**How it works.** `capi/ctest/build.rs` builds every program twice from the unchanged sources:
(a) as a standalone executable linked with the original library (`innodb-oracle-sys`, against the
original `innodb.h`), exactly as upstream's Makefile does; (b) into the multi-call executable
`refprogs` linked with our C ABI (against `capi/include/innodb.h`; the program is picked by the
`REFPROG` environment variable so `argv` stays unchanged and `ib_recover`'s `execvp(argv[0])` comes
back to the same program). Each run gets a fresh temporary directory as its working directory and a
timeout, and its exit status, stdout and stderr are captured. Then:

1. (a) must end as expected (exit 0, except `ib_compressed`, see §1e; `ib_mt_stress` must still be
   running at the end of its window). Otherwise the environment is broken and the test fails.
2. (b) must end with the same status and the same normalised output, unless the program is in
   `EXPECTED_FAIL`. A listed program that matches fails its test with "remove it from
   EXPECTED_FAIL", so the list only shrinks. It now holds only `ib_zip`: compressed tables are
   `DB_UNSUPPORTED` by decision (page0zip is not ported).

Our runs of `ib_test5`, `ib_mt_drv`, `ib_mt_stress` and `ib_perf1` set `INNODB_REDO_VERIFY=0`,
which turns off the redo self-check of debug builds (it replays each mini-transaction's log on a
copy of its pages and would multiply their runtime). `ib_test5` always runs in a release build,
which the test makes if it needs one.

**Normalisation.** Always: the executable path (printed in usage messages) becomes `<argv0>`, and
stderr lines written by the engine rather than the program are dropped (`InnoDB: ...`, lines starting
with a `YYMMDD HH:MM:SS` timestamp, InnoDB's deadlock/lock-wait reports, `tracing` lines from our
engine). What is left of stderr is what the program itself printed: `OK()` failures
(`expr: ib_strerror(err)`), `perror`, assertion messages. Per program:

| Rule | Programs | Compared |
|---|---|---|
| `Exact` | all single-threaded programs except `ib_status` | stdout and the program's stderr lines, byte for byte. These are deterministic: two C runs give identical stdout (checked), including the `srandom(time)` programs, which never print random data |
| `StatusNames` | `ib_status` | the 41 counter names in order; values become `<n>` (they depend on the engine's I/O pattern) |
| `MtSummary` | `ib_mt_drv` | number of `dml_worker`/`ddl_worker` up/done lines and the operation names of the report, in order. Every error code in the histograms must be one the program tolerates (`DB_DEADLOCK` 16, `DB_DUPLICATE_KEY` 18, `DB_TABLE_NOT_FOUND` 31, `DB_TABLE_IS_BEING_USED` 33, `DB_LOCK_WAIT_TIMEOUT` 35, `DB_RECORD_NOT_FOUND` 1500, `DB_END_OF_INDEX` 1501); counts are not compared |
| `Deadlock` | `ib_deadlock` | all lines except the per-thread outcomes, plus the number of threads reporting `trx committed.` or `deadlock, trx rolled back.` (which thread is the victim is up to the lock manager) |
| `Perf` | `ib_perf1` | the phase lines with numbers masked; the timing table is dropped |
| `Stress` | `ib_mt_stress` | the program's own lines with numbers masked and repeats collapsed. By default both engines run for a 60 s window (`INNODB_CONFORMANCE_STRESS_SECS`) and must both still be running; `INNODB_CONFORMANCE_FULL=1` runs the full 1800 s and expects exit 0 |

**Per-program status** (macOS arm64 and, for the two barrier programs, Linux via the workflow):

| Program | (a) C library | (b) ours | Rule |
|---|---|---|---|
| `ib_cfg` | pass (exit 0) | **conforms** | Exact |
| `ib_compressed` | exit 1 (upstream bug, expected) | **conforms** | Exact |
| `ib_cursor` | pass | **conforms** | Exact |
| `ib_ddl` | pass | **conforms** | Exact |
| `ib_dict` | pass | **conforms** | Exact |
| `ib_drop` | pass | **conforms** | Exact |
| `ib_index` | pass | **conforms** | Exact |
| `ib_logger` | pass | **conforms** | Exact |
| `ib_recover` | pass (re-exec + recovery) | **conforms** | Exact |
| `ib_shutdown` | pass | **conforms** | Exact |
| `ib_status` | pass | **conforms** | StatusNames |
| `ib_tablename` | pass | **conforms** | Exact |
| `ib_test1` | pass | **conforms** | Exact |
| `ib_test2` | pass | **conforms** | Exact |
| `ib_test3` | pass | **conforms** | Exact |
| `ib_test5` | pass (66 s) | **conforms** (always in a release build: 11 min on the disk on which 1.0.6 needs 9.5 min, and a debug build more than 40) | Exact |
| `ib_types` | pass | **conforms** | Exact |
| `ib_update` | pass | **conforms** | Exact |
| `ib_zip` | pass (two runs) | expected fail: compressed tables are `DB_UNSUPPORTED` by decision (`open_table` asserts) | Exact |
| `ib_search` | pass | **conforms** | Exact |
| `ib_deadlock` | Linux only (no `pthread_barrier_t` on macOS: skipped there) | **conforms** (Linux, Conformance workflow) | Deadlock |
| `ib_mt_drv` | pass (106 s) | **conforms** | MtSummary |
| `ib_mt_stress` | pass (alive after 60 s) | **conforms** (alive after 60 s) | Stress |
| `ib_perf1` | Linux only (as `ib_deadlock`) | **conforms** (Linux, Conformance workflow, about 18 min) | Perf |

`inventory_is_consistent` (not ignored, fast) checks that all 24 programs built against both
libraries (except the two barrier programs on macOS) and that `EXPECTED_FAIL` names only known
programs.

---

## 8. Rust scenario ports of the original programs, and coverage gaps

`harness/tests/conformance/` (one module per program, behavioural re-implementations; no C copied)
runs the logic of each program on the `Engine` / `SharedEngine` traits, so the same flow runs on
the reference model, on the original C library and on `innodb::api`:

```sh
cargo test -p harness --test conformance                        # model and ours
cargo test -p harness --features c-oracle --test conformance    # + the C library
```

The runs on `innodb::api` use every key format. Only `ib_compressed` is `#[ignore]`d there, because
compressed tables are `DB_UNSUPPORTED`. Where the original only prints or only asserts "no crash", the
port checks more:
contents against the committed changes (`ib_test2`, `ib_test5`), index order after an online index
build (`ib_ddl`), the committed winner's rows after a deadlock (`ib_deadlock`), secondary indexes
equal to the clustered index after the stress run (`ib_mt_stress`), `upd_run >= ins_run` after
`ib_mt_drv`. Randomised ports are seeded (`INNODB_TEST_SEED`) and scaled down.

| Program | Port | Model | C library | Ours |
|---|---|---|---|---|
| `ib_test1`, `ib_cursor` | `harness::scenarios` | pass | pass | pass |
| `ib_search` | partial-key `get` / `GE` scans instead of match modes | pass | pass | pass |
| `ib_update` | clustered-key update `c1 = c1 / 2` | pass | pass | pass |
| `ib_types` | all column types, NOT NULL → `DB_DATA_MISMATCH` | pass | pass | pass |
| `ib_test3` | 8/16/32/64-bit signed + unsigned round trip, implicit row id | pass | pass | pass |
| `ib_index` | prefix rules (`DB_SCHEMA_ERROR`), prefix uniqueness | pass | pass | pass |
| `ib_test2`, `ib_test5` | scaled (4 × 4 trx × 40 ops; 6 × 60 rows) | pass | pass | pass |
| `ib_drop`, `ib_dict` | databases, implicit-key tables, `ib_schema_tables_iterate` | pass | pass | pass |
| `ib_ddl` | online secondary index build incl. BLOB prefix | pass | pass | pass |
| `ib_tablename` | `ib_table_schema_create` name rules | pass | pass | pass |
| `ib_zip` | compressed 4K table, two rounds | skip (no COMPRESSED) | pass | skip (no COMPRESSED) |
| `ib_compressed` | page sizes 0/1/2/4/8/16 vs others | n/a | pass | ignored (`DB_UNSUPPORTED`) |
| `ib_perf1` | 1 worker on one connection; 3 concurrent workers | pass (1 worker) | pass | pass |
| `ib_deadlock` | 2 workers + barrier, opposite lock order | n/a (one connection) | pass | pass |
| `ib_mt_drv` | 4 DML + 1 DDL worker (truncate, drop, re-create) | n/a | pass | pass |
| `ib_mt_stress` | 6 workers on `blobt3` with 4 prefix secondary indexes | n/a | pass | pass |
| `ib_cfg` | `src/api/api0_tests.rs` on `innodb::api::Config` | n/a | native runner | pass |
| `ib_shutdown`, `ib_logger`, `ib_status`, `ib_recover` | not ported (process lifecycle) | n/a | native runner | native runner |

Concurrent ports run their workers as OS threads (`std::thread::scope`), one connection each,
rather than as Tokio tasks: the `Engine` calls block (lock waits), and a C-library transaction
handle is not `Send`, so each must stay on the thread that created it, as with the C programs'
pthreads.

**Engine trait additions** (additive; default implementations return `DB_UNSUPPORTED`, or use
`innodb::api`'s schema builder): `define_table(SchemaSpec)` (the whole `ib_table_schema_*` /
`ib_index_schema_*` sequence, so schema-building errors are compared), `check_table_schema`,
`drop_table`, `truncate_table`, `create_index`, `create_database`, `drop_database`, `list_tables`,
and the `SharedEngine` trait (several connections to one database). The oracle wrapper gained
`Oracle::truncate_table`, `Trx::tables` and `Trx::release`.

**Coverage gaps: what the original programs use that the harness does not compare** (each is
still exercised end to end by the native runner, §7):

| Area | Not covered by `Engine` / `ModelEngine` | Used by |
|---|---|---|
| Lifecycle | `ib_init`/`ib_startup`/`ib_shutdown` repeated in one process, shutdown modes, `ib_logger_set`, `ib_status_get_i64` counters, `ib_api_version`, `ib_strerror` text | `ib_shutdown`, `ib_logger`, `ib_status`, all (`OK()`) |
| Configuration | `ib_cfg_*` (only on `innodb::api::Config`, not differential); `ib_cfg_set` after startup (`file_per_table`) | `ib_cfg`, `ib_compressed`, all (`test_configure`) |
| Recovery | crash without shutdown + restart (no `Engine::restart`; the C library cannot restart in-process) | `ib_recover` |
| Cursor | `ib_cursor_set_match_mode` and `ib_cursor_moveto`'s result value; explicit `ib_cursor_lock` / `ib_table_lock` (IX, IS, X); `ib_cursor_attach_trx`, `ib_cursor_reset`, cursor reuse across transactions; `ib_cursor_open_*_using_id`; `ib_cursor_prev` only through backward scans | `ib_search`, `ib_cursor`, `ib_deadlock`, `ib_mt_*` |
| Transactions | `ib_trx_state` (hidden inside `rollback`, which releases a trx InnoDB already rolled back); isolation levels other than REPEATABLE READ (the model treats all alike; `ib_dict` uses SERIALIZABLE) | `ib_deadlock`, `ib_mt_stress`, `ib_dict` |
| Tuples / columns | `ib_col_get_meta` (type, attr, length), `ib_tuple_get_n_cols`, `ib_tuple_copy`, `ib_tuple_clear`, `ib_col_copy_value`; typed `ib_tuple_read/write_*` errors on the wrong type or width; numeric FLOAT/DOUBLE (carried as bytes) | `ib_test1`, `ib_test3`, `ib_types`, `print_tuple` |
| Dictionary | `ib_table_schema_visit` with column/index visitors (only table names are listed); `SYS_*` tables; `DB_SCHEMA_NOT_LOCKED` without the schema lock; `ib_table_get_id` / `ib_index_get_id`; explicit `ib_schema_lock_shared` / `ib_schema_unlock` | `ib_dict` |
| Files | `.ibd` files and database directories removed by drops (only the dictionary effect is checked) | `ib_drop`, `ib_test2`, `ib_test5` |
| Model only | concurrency and locks; COMPRESSED; collations (bytes only); update/delete on implicit-key tables; DDL is not transactional; schema validation comes from `innodb::api`'s builder, not an independent model; database existence | `ib_deadlock`, `ib_mt_*`, `ib_compressed`, `ib_zip` |

