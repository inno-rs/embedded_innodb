# C test oracle

The original **Embedded InnoDB 1.0.6** C library (release 1.0.6.6750), built
from source and callable from Rust, so differential tests can compare the
Rust port against the real thing: same `ib_*` call sequence, same results,
same `ib_err_t` codes.

| Path | What |
| --- | --- |
| `innodb-c/embedded_innodb/` | git submodule: [nextgres/oss-embedded-innodb](https://github.com/nextgres/oss-embedded-innodb) pinned at `20f627d05773b6fdc7eb25059882e10e96dc6525` |
| `innodb-c/patches/` | small build fixes applied to a copy of the sources at build time (currently none) |
| `innodb-oracle-sys/` | `build.rs` that compiles the C library with `cc`; raw FFI bindings (`src/bindings.rs`, generated from `innodb.h` and committed) |
| `innodb-oracle/` | safe-ish wrapper (`Oracle`, `Trx`, `Cursor`, `Tuple`, `TableSchema`, `IbErr`) and its tests |

## Licensing

Embedded InnoDB is licensed under the **GPL v2**. Its sources are **not**
copied into this repository: they come from the git submodule, and the build
compiles a copy inside Cargo's `OUT_DIR`. The two oracle crates link that
code statically, so they are marked `publish = false` and
`license = "GPL-2.0-only"`. They are test-only tools: nothing in the
`inno-rs` crate depends on them, and they must never become a
dependency of it.

## Running

```sh
git submodule update --init oracle/innodb-c/embedded_innodb
cargo test -p innodb-oracle
```

You need a C compiler (Apple clang on macOS, gcc or clang on Linux) and the
`patch` tool. zlib is taken from the system or built by `libz-sys`. Supported
targets: 64-bit macOS (arm64, x86_64) and 64-bit Linux.

A plain `cargo build` / `cargo test` at the repository root does **not**
build the oracle: the oracle crates are workspace members but not default
members, so the submodule is only needed when you ask for them with `-p`.

## How it is built

`innodb-oracle-sys/build.rs` does not run autotools or CMake. It copies the
submodule into `OUT_DIR`, applies `innodb-c/patches/*.patch`, writes its own
`include/ib0config.h` for the target (replacing the 2010 configure output in
the upstream tree), and compiles the source list from upstream's
`CMakeLists.txt` with `WITH_ZIP` and `WITH_XOPEN`. Old-C problems are handled
with flags (`-std=gnu89 -fcommon -w`, implicit declarations and
pointer/int conversions not treated as errors) rather than source patches.
Set `INNODB_ORACLE_SRC=/path/to/checkout` to build from another checkout.
The build script also exports `DEP_INNODB_C106_LIB_DIR` (the directory of
`libinnodb_c106.a`) and `DEP_INNODB_C106_INCLUDE` to dependents' build
scripts; `capi/ctest` uses them to link the original test programs into
standalone executables (the native conformance runner).

### Built like the original

A comparison of speed is only fair if this library is what the original's own
build would make. `./configure` was run on Linux (x86_64, GCC) in a copy of the
submodule, and its `config.h` was compared with our `ib0config.h`, for
all macros that the sources use:

| What `configure` chooses | Here |
| --- | --- |
| GCC atomics for mutexes and latches ("auto selected") | The same. It needs `HAVE_IB_GCC_ATOMIC_BUILTINS` **and** `IB_ATOMIC_MODE_GCC_ATOMIC_BUILTINS`. The second was missing until 2026-12-28, so 1.0.6 used mutexes of the operating system and was slower. `check_config.c`, which `build.rs` writes, now stops the build if the atomics aren't used. |
| `HAVE_IB_PAUSE_INSTRUCTION` | The same on x86_64. |
| Compressed tables and XA (`WITH_ZIP`, `WITH_XOPEN`) | The same, but given as compiler flags. |
| `HAVE_LARGE_PAGES` | Missing. It has no effect, because nothing in the library turns large pages on. |
| `-g -O2` | The same in every Cargo profile, and `-fno-strict-aliasing` in addition, because the old sources may need it with a compiler of today. |
| No `NDEBUG` | Defined, but no source looks at it. |

These are not choices of `configure`, and are the same in both builds: the
adaptive hash index is on (`adaptive_hash_index` turns it off), `UNIV_DEBUG` and
`UNIV_SYNC_DEBUG` are off, and there is no native asynchronous I/O and no
call of `fdatasync` in this version. It has I/O threads of its own, and calls `fsync`,
also with `flush_method=fdatasync`.

To regenerate `src/bindings.rs` (needs `bindgen-cli` and libclang):

```sh
bindgen oracle/innodb-c/embedded_innodb/innodb.h \
  -o oracle/innodb-oracle-sys/src/bindings.rs \
  --allowlist-function 'ib_.*' --allowlist-type 'ib_.*' \
  --allowlist-type 'db_err' --allowlist-var 'IB_.*|DB_.*|MAX_TEXT_LEN' \
  --blocklist-type 'FILE|__sFILE.*|_IO_FILE' \
  --raw-line 'pub type FILE = core::ffi::c_void;' \
  --default-enum-style consts --no-prepend-enum-name \
  --no-layout-tests --use-core --rust-target 1.82
cargo fmt -p innodb-oracle-sys
```

## Using the wrapper

```rust
use innodb_oracle::*;

let o = Oracle::acquire();                // exclusive session + fresh database
let name = o.table_name("t");             // "<session db>/t"
let mut sch = o.table_schema(&name, TableFormat::Compact, 0)?;
sch.add_col("k", ColType::Int, ColAttr::UNSIGNED, 4)?;
sch.add_col("v", ColType::Varchar, ColAttr::NONE, 32)?;
let mut pk = sch.add_index("PRIMARY")?;
pk.add_col("k", 0)?;
pk.set_clustered()?;
drop(pk);
o.create_table(&sch)?;                     // own trx + exclusive schema lock

let trx = o.begin(TrxLevel::RepeatableRead);
let crsr = trx.open_table(&name)?;
let mut tpl = crsr.clust_read_tuple();
tpl.write_u32(0, 1)?;
tpl.set_str(1, "one")?;
crsr.insert_row(&tpl)?;
assert_eq!(crsr.insert_row(&tpl), Err(IbErr::DuplicateKey));
drop(tpl);
drop(crsr);                                // cursors must go before commit
trx.commit()?;
```

Every call maps one-to-one onto an `ib_*` function and returns
`Result<_, IbErr>`, where `IbErr` carries the exact numeric values of the C
`enum db_err` (`DB_SUCCESS` = 10, `DB_DUPLICATE_KEY` = 18,
`DB_TABLE_NOT_FOUND` = 31, `DB_END_OF_INDEX` = 1501, ...). The `as_raw()`
methods and the `sys` re-export give access to anything not wrapped.

### Process-global state

InnoDB 1.0.6 keeps its state in C globals: `ib_init`/`ib_startup`/
`ib_shutdown` can only be used once per process, and a failed C assertion
aborts the process. The wrapper therefore runs **one engine per process**:

- The engine starts lazily on the first `Oracle::acquire()`, in a fresh
  temporary directory, and is shut down (and the directory deleted) from an
  `atexit` hook. Set `INNODB_ORACLE_KEEP_DIR=1` to keep the files, or
  `INNODB_ORACLE_DATA_DIR=<dir>` to run the engine in an existing directory
  (kept at exit; crash-recovery tests start the engine on a crashed
  process's files this way).
- `Oracle::acquire()` takes a process-wide mutex, so tests in one test binary
  use the engine one at a time even though `cargo test` runs them in
  parallel.
- Each session gets its own database (`Oracle::db()`), dropped with all its
  tables when the session ends, so tests do not see each other's tables.
- Handles are RAII and borrow their parent (`Tuple` → `Cursor` → `Trx` →
  `Oracle`), so the borrow checker enforces the C API's ordering rules. An
  unfinished `Trx` is rolled back on drop.

Consequences: a test that needs a pristine engine (recovery, restart,
different startup configuration) must live in its own test binary
(`tests/<name>.rs`). Because one thread drives the engine, a second
transaction that conflicts on a lock waits `LOCK_WAIT_TIMEOUT_SECS` (3 s) and
then fails with `DB_LOCK_WAIT_TIMEOUT`.

### Upstream quirks worth knowing

- `ib_database_drop()` prints `InnoDB: Error removing directory` because
  upstream's `fil_rmdir()` removes the directory relative to the current
  working directory rather than the data directory. The tables are dropped
  correctly; the wrapper removes the empty directory itself.
- Schema errors are coarser than the names suggest: an invalid column
  definition is `DB_ERROR`, a table name without `db/` is
  `DB_DATA_MISMATCH`. The oracle tests record these exact codes.
