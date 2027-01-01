# C ABI

> **Status: implemented.** 110 of the 111 `ib_*` functions (all but
> `ib_set_client_compare`) are exported with their 1.0.6 names, signatures
> and error codes and run on the engine ([`innodb::api`](overview.md)). The original 1.0.6 test programs compile
> and link against our header and library unchanged, and the native
> conformance runner compares their output with the C library's. By
> decision, `IB_TBL_COMPRESSED` tables, `ib_exec_sql` and `ib_exec_ddl_sql`
> return `DB_UNSUPPORTED`.

## Goals

- Existing C programs written against Embedded InnoDB 1.0.6's `innodb.h`
  compile unchanged against our header and run with the same results.
- The ported conformance tests are compiled from C and linked against this ABI,
  so the ABI is exercised by the [conformance suite](../contributing/conformance.md),
  not only by Rust tests.

Five more functions, for [reads as of a past LSN](../concepts/read-at-lsn.md),
are extensions, and so are the two for the
[size of the buffer pool](#the-size-of-the-buffer-pool).

## Crates and files

| Path | What |
|---|---|
| `capi/include/innodb.h` | The public header, written for this project and source-compatible with 1.0.6's `innodb.h`: same type names, enum values, `DB_*` numbers, structs, callbacks and macros (`ib_cfg_set_int`, `ib_tbl_sch_add_u32_col`, ...). It also declares the four functions 1.0.6 kept in its internal `api0api.h` (`ib_cfg_init`, `ib_cfg_shutdown`, `ib_exec_sql`, `ib_exec_ddl_sql`). |
| `capi/` (`innodb-capi`) | The C library: `libinnodb.a` and `libinnodb.so` / `libinnodb.dylib`. Library name `innodb`, so C programs keep linking with `-linnodb`. It only re-exports `innodb-capi-abi`. |
| `capi/abi/` (`innodb-capi-abi`) | The implementation: one `#[unsafe(no_mangle)] pub unsafe extern "C" fn` per `ib_*` function, delegating to `innodb::api`. Rust code and tests link this crate. |
| `capi/shim/cfg.c` | The C shim for the three variadic functions (below). |
| `capi/ctest/` (`innodb-capi-ctest`) | Tests written in C: a smoke test and the link check of the original test programs. |

The C library is a separate crate from the implementation because the main
crate's library is also named `innodb`: two `libinnodb.rlib` outputs in one
workspace collide, so the crate named `innodb` produces only the C artifacts.

## Building and linking

```sh
cargo build -p innodb-capi --release
cc -I capi/include my_app.c target/release/libinnodb.a -lz -lpthread -ldl -lm -o my_app
# or, dynamically:
cc -I capi/include my_app.c -L target/release -linnodb -o my_app
```

The static library doesn't contain the system libraries that it needs. On Linux these are
`-lpthread -ldl -lm`, and on macOS the program gets them anyway. `-lz` is zlib, which
every build of the engine needs, for compressed tables. If the build finds the zlib of
the system, it uses that one, and the program has to link it. If it finds none, or if
`LIBZ_SYS_STATIC=1` is set during the build, zlib is part of `libinnodb.a`, and the
program doesn't need `-lz`. We have tested both on Linux only.
`cargo rustc -p innodb-capi -- --print native-static-libs` prints the exact list for a
build.

### The fastest build

For a program that is finished, use the profile `release-lto`. It optimises the engine
and its dependencies as a whole. With `--profile release-lto` instead of `--release`, the
libraries are in `target/release-lto`. With one thread and everything in memory, single
searches took 9 to 10 % less time, and inserts, copies and joins of `ib_perf1` 14 to 15 %
less. The build takes more than twice as long (5 minutes instead of 2, with 8 jobs on a
busy machine).

If that isn't enough, the compiler can also learn from a run of the engine
(profile-guided optimisation). That took another 32 to 36 % off the time of
`release-lto` for the inserts, copies and joins of `ib_perf1`. There is no profile for it
in the repository, because the gain depends on the run that the compiler learns from. This
command builds a library with a profile of our own YCSB and TPC-C programs, and prints
where it is:

```sh
rustup component add llvm-tools
capi/build-with-profile.sh
```

It builds the engine twice, and needs a C compiler and Linux. After a change of the
engine or of the compiler, it has to run again.

A run that does what your program does is better still. Follow the steps of the script for
that, with your program instead of ours:

1. Build `innodb-capi` with `RUSTFLAGS=-Cprofile-generate`. The `--target` keeps the
   counters out of the build scripts.
2. Link your program with that shared library, because the static one lacks the functions
   that count. Let it do typical work and end normally. `LLVM_PROFILE_FILE` says where the
   counts go. Put them together with `llvm-profdata merge`.
3. Build `innodb-capi` again with `RUSTFLAGS=-Cprofile-use=` and the file from step 2.

**Warning:** don't build `innodb-capi-ctest` in the same command. It turns on code for tests
in the engine (the feature `test-hooks`), and the compiler then ignores the counts of each
function that differs, for example of the insert of a row. Older versions of this page
recommended it.

InnoDB 1.0.6 gains from a profile, too. With a profile of the same runs on both sides, this
engine needs 1.3 to 1.6 times the time of 1.0.6 for these three. All values are in the
[results log](../performance/log.md#2026-12-31--both-engines-with-a-profile-of-the-same-runs-901).

If you can't record a profile, `RUSTFLAGS=-Cllvm-args=-inline-threshold=1000` with
`release-lto` lets the compiler inline more. `ib_perf1` did 15 to 18 % more rows per second
with it, but the machine code grew by 62 %, from 8.6 to 13.9 MB.

## Execution model

The Rust API is async; the C API is synchronous. The C layer owns a
multi-threaded Tokio runtime, created by `ib_init` (or by the first call that
needs it) and shut down by `ib_shutdown`. Every C call that awaits runs the
future on the calling thread with `block_on`, so C callbacks (schema
visitors) run on the thread that made the call. The exception is a call from
inside another Tokio runtime, see
[Threads and the runtime](#threads-and-the-runtime).

Process-wide state (the configuration before startup, the started engine,
the logger) lives in the C layer, as it does in 1.0.6. The Rust API itself
allows several engines per process.

## Handles and ownership

Handles are pointers to boxed Rust objects (`Box::into_raw`); the function
that frees a handle reclaims it with `Box::from_raw`. The rules are those of
1.0.6:

| Handle | Created by | Freed by |
|---|---|---|
| `ib_trx_t` | `ib_trx_begin` | `ib_trx_commit`, `ib_trx_rollback` or `ib_trx_release`. Each frees the handle whatever it returns. |
| `ib_crsr_t` | `ib_cursor_open_table`, `_open_table_using_id`, `_open_index_using_id`, `_open_index_using_name` | `ib_cursor_close`. `ib_cursor_truncate` frees it and sets `*ib_crsr = NULL` (also on failure, unlike 1.0.6). |
| `ib_tpl_t` | `ib_clust_read_tuple_create` and the other `*_tuple_create`, `ib_tuple_get_cluster_key` | `ib_tuple_delete`. `ib_tuple_clear` returns the handle to use afterwards (the same one here). |
| `ib_tbl_sch_t` | `ib_table_schema_create` | `ib_table_schema_delete`, which also frees the index handles of `ib_table_schema_add_index`. |
| `ib_idx_sch_t` | `ib_table_schema_add_index` (owned by the table schema), `ib_index_schema_create` (owned by the caller) | `ib_index_schema_delete`, for the second kind only; on the first kind it does nothing (1.0.6 asserts). |
| `const char*` from `ib_cfg_get` | the library | valid until the variable is set again, or `ib_shutdown` / `ib_cfg_shutdown` |
| `const char**` from `ib_cfg_get_all` | `malloc` | the caller, with `free`; the strings are static |
| `const void*` from `ib_col_get_value` | the tuple | valid until the column is set, or the tuple is cleared or deleted |

A cursor or an index schema can still have a transaction that has ended. Its
calls are errors then, until `ib_cursor_reset` detaches the transaction. In 1.0.6
they use freed memory. The handle of the transaction itself is freed.

Several threads can use one transaction at the same time. Any other handle must
not be used by two threads at once; different handles may be. The call that ends
the transaction waits for a statement that is still running. But once it has begun,
no other thread may begin a call with the `ib_trx_t`, because that is freed and
the library can't notice it. The threads have to agree on that.

A schema visitor can call the library with the transaction of the visit. If it
opens a table or takes the schema latch with another transaction, or with none, it
waits for itself, until another thread calls `ib_shutdown`. The logger must not
call the library. After `ib_init`, a child process of `fork` can only call `exec`
or `_exit`.

## Errors, invalid arguments and panics

- `ib_err_t` values are exactly 1.0.6's `enum db_err`; `ib_strerror` returns
  the 1.0.6 messages.
- Where 1.0.6 returns an error code, the same code is returned: it comes from
  `innodb::api`, which reproduces 1.0.6's checks.
- Where 1.0.6 crashes or asserts (`ut_a`) on bad input, typically a NULL
  handle or out-pointer, we return instead: `DB_INVALID_INPUT` from functions
  returning `ib_err_t`, NULL from functions returning a handle, `IB_FALSE` from
  `ib_bool_t` functions, `IB_SQL_NULL` from `ib_col_get_len` and
  `ib_col_get_meta`, 0 from the counting functions, and nothing from `void`
  functions. Non-UTF-8 names are `DB_INVALID_INPUT` (`ib_startup`:
  `DB_UNSUPPORTED`, the 1.0.6 code for an unknown format).
- No panic unwinds into C. Every entry point runs under `catch_unwind`; a
  panic is reported through the logger and becomes `DB_ERROR` (or the failure
  value above). 1.0.6 has no panic-handler callback, so there is none here.
  If the call has changed something, its transaction can only be rolled back:
  `ib_trx_commit` does that and returns an error. After a panic in the middle of
  a change to a page or of a commit, every call gives `DB_ERROR` until the next
  start.
- Configuration calls made before `ib_init` or after `ib_shutdown` return
  `DB_ERROR` (1.0.6 crashes). `ib_shutdown` without a started engine returns
  `DB_SUCCESS`, as in 1.0.6.
- Unlike in 1.0.6, `ib_cursor_update_row` and `ib_cursor_delete_row` lock the
  row if the cursor has read it without an X lock. So they can wait, and return
  `DB_LOCK_WAIT_TIMEOUT` or `DB_DEADLOCK`. An update sets only the columns that
  differ between the old and the new tuple; the others keep the values that the
  row has by then. If the row is gone or has another key, the result is
  `DB_RECORD_NOT_FOUND`. 1.0.6 leaves the lock to the caller, and without it
  overwrites changes that aren't committed.
- Unlike in 1.0.6, a table that isn't committed yet can only be opened with the
  transaction that created or renamed it. A program that creates a table and
  opens it before the commit must pass its transaction to
  `ib_cursor_open_table`: with NULL it gets `DB_TABLE_NOT_FOUND`.
- An `ib_table_create`, `ib_table_rename` or `ib_index_create` that fails is
  undone, and the transaction keeps what it did before. In 1.0.6 a failed rename
  rolls back the whole transaction, and a failed index build commits it. A
  deadlock still ends the transaction.
- `ib_index_drop` doesn't commit the transaction, unlike in 1.0.6: a rollback
  brings the index back. It waits until no other transaction has changed the
  table, and others can't change it before the transaction ends.
- The rollback of `ib_table_drop` brings the table back. After the commit the name
  is free at once, even if a cursor is open on the table. That cursor can still
  read. 1.0.6 finds the table until the cursor is closed.
- The rollback of a transaction that created a table also deletes the file of the
  table, so that the name can be used again.
- A file that belongs to no table doesn't keep `ib_table_create` or
  `ib_table_rename` from using its name. The file stays as it is, and the table
  works with a file of another name. Table names that begin with `#ddl-` are
  `DB_DATA_MISMATCH` (see [tablespaces](../concepts/tablespaces.md)).

The complete list of differences is in
[`docs/compat/API.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/compat/API.md#11-differences-in-behaviour-from-106).

## Before `ib_startup`

Until an engine has started, calls that need one are delegated to
`Engine::detached`, an engine handle with no storage: they validate their
arguments exactly as `innodb::api` does (`ib_database_create("a/b")` is
`IB_FALSE`, `ib_status_get_i64` of an unknown name is `DB_NOT_FOUND`,
`ib_table_truncate` of a bad name is `DB_DATA_MISMATCH`) and then return
`DB_UNSUPPORTED`. Only the two calls for the
[size of the buffer pool](#the-size-of-the-buffer-pool) return `DB_ERROR`,
because `DB_UNSUPPORTED` says there that the kind of pool has a fixed size.

## Threads and the runtime

Each call runs the engine's future to completion on the calling thread. The
deepest call, a delete that cascades through 15 tables, needs about 270 KiB of
stack in an optimised build, and all others need less than 70 KiB. A debug
build needs up to 1.5 MiB. If the calling thread has less than 384 KiB left
(4 MiB in a debug build), the call runs on a new stack of 8 MiB, which is freed
when the call returns. A program that makes many calls from a thread should
therefore give it a larger stack than that. A C callback that calls back into
the library from inside a call (a schema visitor calling
`ib_table_schema_visit`) runs its call on the same thread. A thread that is
inside another Tokio runtime can't wait for the library's runtime, so a helper
thread runs each of its calls, and the callbacks, while it waits.

A transaction and a cursor keep the runtime they began with, so their calls
take no lock that all threads share. Only calls without a handle, such as
`ib_trx_begin`, ask for the current runtime and engine. `ib_shutdown` gives the
runtime up, and its last user ends it. A program that doesn't close its
transactions and cursors keeps the threads of the runtime after `ib_shutdown`.
Calls with such a handle return errors, also when the engine runs again.

The library installs a `tracing` subscriber that
forwards the engine's log to the `ib_logger_set` callback (`INNODB_LOG` sets
the level, default `warn`). `INNODB_REDO_VERIFY=0` turns off the redo
self-check of debug builds.

## Configuration and the variadic functions

`ib_cfg_set(const char* name, ...)`, `ib_exec_sql` and `ib_exec_ddl_sql` are
variadic, and stable Rust cannot define a C-variadic function. The C shim
`capi/shim/cfg.c` defines them: `ib_cfg_set` looks up the variable's type with
`ib_cfg_var_get_type` and reads the argument as that C type (`ib_bool_t`,
`ib_ulint_t`, `unsigned long`, `const char*` or `ib_cb_t`), then calls the
non-variadic Rust function `innodb_capi_cfg_set`. The SQL functions ignore
their arguments and return `DB_UNSUPPORTED` (the internal SQL parser is not
ported).

A Rust `cdylib` exports only symbols defined in Rust: rustc hides the rest
with a version script (Linux) or an exported-symbols list (macOS). So the shim
functions carry internal names (`innodb_capi_shim_cfg_set`, ...) and the
public names are Rust **naked functions** whose whole body is a tail jump
(`jmp` / `b`) to the shim. A jump changes no register and no stack slot, so
the variadic arguments reach the shim exactly as the caller passed them, on
every calling convention, and the symbols are exported from both the static
and the dynamic library. Supported targets: x86_64 and aarch64.

`ib_cfg_get` writes the value as the variable's C type; text values point to
a C string the library keeps until the value changes. The one callback
variable, `pre_rollback_hook`, keeps the C function pointer in the C layer;
the Rust configuration holds a trampoline that calls it.

Section 8 of [`API.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/compat/API.md) lists all variables. The ones that
can be changed after the start work at once, as in 1.0.6. Ten variables have no effect,
and the section gives the reason for each. Section 9 has the status variables of
`ib_status_get_i64`. The times of lock waits are milliseconds there, although their
names say seconds, because 1.0.6 does it like that.

Five variables are extensions, which `ib_cfg_get_all` doesn't list:
`page_format`, `buffer_pool_impl`, `buffer_pool_size_max`, `io_backend` and
`read_ahead`.

## The size of the buffer pool

Allow at least 128 KiB (8 pages) of `buffer_pool_size` for each task that changes
data at the same time: 5 MiB for 40 tasks, the default of 8 MiB for 64. With far
fewer, statements fail with `DB_OUT_OF_MEMORY`, and in the extreme case tasks can
wait for each other's pages for ever. This is a rule of thumb from measurements.
With 5 MiB and tasks that all split pages at the same moment, 40 and 80 tasks had
no failures, and from 120 on statements failed.

`ib_buffer_pool_resize(bytes)` makes the buffer pool larger or smaller while the
engine runs, and `ib_buffer_pool_limits(&min, &max)` gives the sizes that it
accepts, in bytes. This needs two settings before `ib_startup`:

```text
ib_cfg_set_text("buffer_pool_impl", "vmcache");
ib_cfg_set_int("buffer_pool_size", 64 * 1024 * 1024);
ib_cfg_set_int("buffer_pool_size_max", 1024 * 1024 * 1024);
```

The other pools have a fixed size. Without `buffer_pool_size_max` the pool can
only shrink and grow back to its first size. A maximum below
`buffer_pool_size` lets `ib_startup` fail with `DB_INVALID_INPUT`.

A part of a page (16 KiB) at the end of `bytes` doesn't count, as with
`buffer_pool_size` at the start. Afterwards `ib_cfg_get("buffer_pool_size")`
gives `bytes`. `ib_cfg_set` of that variable is still refused after the start,
as in 1.0.6.

After any error the pool has its old size:

| Code | Meaning | `ResizeError` in Rust |
|---|---|---|
| `DB_UNSUPPORTED` | this kind of pool has a fixed size | `NotSupported` |
| `DB_ERROR` | no engine is started, or `ib_startup` or `ib_shutdown` is running | none |
| `DB_INTERRUPTED` | `ib_shutdown` has begun during the call; it doesn't wait for the resize | `ShuttingDown` |
| `DB_FAIL` | another resize is running | `InProgress` |
| `DB_INVALID_INPUT` | `bytes` is not within the limits | `OutOfRange` |
| `DB_LOCK_WAIT_TIMEOUT` | too many pages stayed in use | `Busy` |
| the code of the write | a changed page could not be written | `Write` |

In Rust the calls are `Engine::resize_buffer_pool` and
`Engine::buffer_pool_limits`, and `Error::resize_error` gives the reason.

## Logging

- `ib_logger_set(log, stream)`: messages of the C layer (panics, an unknown
  startup format) and `tracing` events of the Rust engine are written with
  `log(stream, "%s", message)`. `ib_init` installs a `tracing` subscriber that
  forwards to the logger (unless the process already has one); the level comes
  from the `INNODB_LOG` environment variable (`EnvFilter` syntax, default
  `warn`). The default logger writes to stderr; a NULL logger discards
  messages.

1.0.6's `ib_set_client_compare`, and the variable `ib_client_compare` it sets,
are not provided. Character columns with a client type
(`IB_VARCHAR_ANYCHARSET`, `IB_CHAR_ANYCHARSET`) always compare as plain bytes,
which is what 1.0.6 does by default.

## What works today

| Group | Functions | Today |
|---|---|---|
| Version, errors | `ib_api_version`, `ib_strerror` | real |
| Lifecycle | `ib_init`, `ib_shutdown`, `ib_cfg_init`, `ib_cfg_shutdown` | real |
| | `ib_startup` | real (an unknown format is `DB_UNSUPPORTED` and logged, as in 1.0.6) |
| Configuration | `ib_cfg_var_get_type`, `ib_cfg_set` (all five types), `ib_cfg_get`, `ib_cfg_get_all` | real |
| Logging | `ib_logger_set` | real |
| Table schemas | `ib_table_schema_create`, `_add_col`, `_add_index`, `_delete` | real (`IB_TBL_COMPRESSED` page sizes and the `file_per_table` / Barracuda requirements are checked as in 1.0.6; `ib_table_create` of a compressed table is `DB_UNSUPPORTED` by decision) |
| Index schemas | `ib_index_schema_add_col`, `_set_clustered`, `_set_unique`, `_delete` | real |
| Tuples | `ib_col_*` (5), `ib_tuple_read_*` / `ib_tuple_write_*` (20), `ib_tuple_clear`, `_copy`, `_get_n_cols`, `_get_n_user_cols`, `_delete` | real |
| Cursors | `ib_cursor_open_index_using_name`, `_reset`, `_close`, `_attach_trx`, `_set_match_mode`, `_set_simple_select`, `_set_cluster_access`, `_stmt_begin`, `_is_positioned`, the four `*_tuple_create`, `ib_tuple_get_cluster_key` | real |
| Transactions | `ib_trx_begin`, `ib_trx_start`, `_commit`, `_rollback`, `_release`, `_state`, savepoints, `ib_table_lock`, schema latch calls | real |
| DDL | `ib_table_create`, `_rename`, `_drop`, `_truncate`, `_get_id`, `ib_index_schema_create`, `ib_index_create`, `_drop`, `_get_id`, `ib_database_create`, `_drop`, `ib_table_schema_visit`, `ib_schema_tables_iterate` | real (`ib_index_create` of a clustered index on an existing table is `DB_UNSUPPORTED`) |
| Opening and row access | `ib_cursor_open_table`, `_open_table_using_id`, `_open_index_using_id`, `_insert_row`, `_update_row`, `_delete_row`, `_read_row`, `_first`, `_last`, `_next`, `_prev`, `_moveto`, `_lock`, `_set_lock_mode`, `_truncate` | real |
| Status | `ib_status_get_i64` | real (all 41 variables) |
| Internal SQL | `ib_exec_sql`, `ib_exec_ddl_sql` | `DB_UNSUPPORTED` (deferred) |

## Tests

- `cargo test -p innodb-capi-abi`: Rust tests that call the exported functions
  as C would, including an address-of check of all 110 entry points, every
  configuration type through the variadic `ib_cfg_set`, NULL handling, and the
  panic guard.
- `cargo test -p innodb-capi-ctest`:
  - `c_smoke`: `capi/ctest/c/smoke.c`, compiled by the crate's build script
    against `innodb.h`, exercises version, errors, configuration of every
    type, the logger, schemas and tuples. To reach tuples before tables can be
    opened it uses a test-only entry point,
    `innodb_capi_test_cursor_from_schema` (feature `test-hooks` of
    `innodb-capi-abi`, enabled only by this crate); such a cursor has no
    storage, so its row operations are `DB_UNSUPPORTED`. It then starts the
    engine in a temporary directory and runs transactions and DDL.
  - `reference_programs`: the 24 original 1.0.6 test programs from the oracle
    submodule (`oracle/innodb-c/embedded_innodb/tests`), compiled unchanged
    (only `main`, and the `get_all` helper two of them define, are renamed by
    `-D` so they can share one binary) and linked into the test binary. The
    test takes the address of each program's `main`, so it links only if every
    `ib_*` symbol they use exists. This test doesn't run them; the
    [conformance suite](../contributing/conformance.md) does. All 24
    compile and link on Linux; on macOS 22 do, and `ib_deadlock` and
    `ib_perf1` do not compile because macOS has no `pthread_barrier_t` (the
    same happens with the original library). Without the submodule the check
    is skipped.
- CI (`.github/workflows/rust.yml`, job `capi`, Ubuntu and macOS) runs both
  crates with the submodule and builds C programs against both the static and
  the dynamic library.

The reference programs are GPLv2; they are compiled from the submodule into
test binaries only and never into a published artifact.
