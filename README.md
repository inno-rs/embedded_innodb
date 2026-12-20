# Embedded InnoDB in Rust

A Rust port of **Embedded InnoDB 1.0.6**, the embeddable form of the InnoDB storage
engine (Innobase Oy / Oracle, later continued as HailDB).

[![Rust](https://github.com/inno-rs/embedded_innodb/actions/workflows/rust.yml/badge.svg)](https://github.com/inno-rs/embedded_innodb/actions/workflows/rust.yml)
[![codecov](https://codecov.io/gh/inno-rs/embedded_innodb/branch/main/graph/badge.svg)](https://codecov.io/gh/inno-rs/embedded_innodb)
[![Rust 1.89.0](https://img.shields.io/badge/rust-1.89.0-orange.svg)](rust-toolchain.toml)

> [!WARNING]
> **Early development. Not usable as a database yet.**
> The engine is being rewritten layer by layer. There is no public API, no
> transactions, no crash recovery, and files written by this crate are not yet
> readable by Embedded InnoDB 1.0.6 (or the other way round). Expect breaking
> changes everywhere.

## Why

Embedded InnoDB gave C programs a transactional B+tree storage engine as a library,
with a small `ib_*` API and no SQL layer. This project aims to provide the same
engine in Rust, keeping compatibility with the original where it matters:

1. **Async Rust API.** An idiomatic, async-first (Tokio) Rust API with the same
   semantics as the 111 `ib_*` functions in Embedded InnoDB 1.0.6's `api0api.h`:
   RAII handles for transactions, cursors and tuples, and errors that map 1:1 onto
   `ib_err_t`.
2. **C ABI.** A synchronous `extern "C"` layer and a generated header, so existing C
   programs compile and link against this crate unchanged. It drives the async
   engine on an internal runtime.
3. **On-disk format.** Byte-compatible pages, records, checksums, redo log and
   system tablespace, in both directions.
4. **Conformance.** Progress is measured by porting the original Embedded InnoDB
   test programs (`ib_test1`, `ib_cursor`, `ib_ddl`, ...) and running the C
   originals against the C ABI: 23 of the 24 conform (`ib_deadlock` and `ib_perf1`
   on Linux only; `ib_zip` needs compressed tables, unsupported by decision).

## Status

The rewrite goes bottom-up: a layer is only started once the layers below it meet
their definition of done. See [`docs/compat/ROADMAP.md`](docs/compat/ROADMAP.md) for
the full plan and [`docs/compat/API.md`](docs/compat/API.md) for per-function status.

| Layer | Modules | State |
|---|---|---|
| Foundations | `mach`, `ut`, `fut`, `data`, `rem`, `page` | Exists, needs fixes (byte-order and format bugs listed in [ON_DISK.md §10](docs/compat/ON_DISK.md)) |
| File I/O | `os`, `fil` | Exists (partial), being rewritten |
| Buffer pool | `buf` | Exists (partial), being rewritten around RAII page guards |
| Mini-transactions and redo | `mtr`, `log` | Exists (partial, no recovery), to be rewritten |
| Space management | `fsp` | Exists (partial), layouts kept, allocation to be rewritten |
| B+tree | `btr` | Exists (partial; cursor, persistent cursor), to be rewritten |
| Dictionary | `dict` | In-memory cache only; no `SYS_*` tables, no DDL. Planned |
| Rows | `row` | Stub (`row0ins` does nothing). Planned |
| Transactions, undo, MVCC | `trx` | Skeleton and partial undo; no read views. Planned |
| Locking | `lock` | Exists (in-memory lock queues, deadlock detection), to be audited and integrated |
| Crash recovery, server lifecycle | `log`, `srv` | Recovery (doublewrite restore, redo scan and apply) and the 1.0.6 startup order: data and log files created or opened, crash recovery, buffer pool, system tablespace, transaction system, dictionary boot, purge and log background tasks, the dictionary load, the insert buffer (merges, background and shutdown merge), the background drop list; the three shutdown modes; all 36 configuration and 41 status variables (`srv::Srv`) |
| `ib_*` Rust API | `api` | All 111 functions work on the engine with 1.0.6 semantics: startup and shutdown, transactions and savepoints, schema latches, DDL, cursors and rows, status. `DB_UNSUPPORTED`: creating compressed tables (pending the compressed B-tree; compressed tables created by the C library are opened and read), `ib_exec_sql` / `ib_exec_ddl_sql`, and `ib_index_create` of a clustered index on an existing table |
| C ABI and header | `capi` | All 111 `ib_*` functions exported with 1.0.6 names, types and error codes (`libinnodb.a`/`.so`, `capi/include/innodb.h`), running on the engine. The 24 original 1.0.6 test programs compile and link unchanged; the native runner compares their output with the C library's (see [CONFORMANCE.md §7](docs/compat/CONFORMANCE.md)). See the [C ABI chapter](https://inno-rs.github.io/embedded_innodb/api/c-abi.html) |

## Architecture

```text
  capi      extern "C" ib_* ABI + innodb.h (sync, internal runtime)
  api       async Rust API (Tokio)
  ------------------------------------------------------------------
  row       insert / update / delete / select on tuples
  trx       transactions, undo, read views  |  lock  |  dict
  ------------------------------------------------------------------
  btr       B+tree, cursors, persistent cursor
  page/rem  index page directory, physical records
  fsp/fut   space header, extents, segments, file lists
  ------------------------------------------------------------------
  mtr/log   mini-transactions (WAL), redo log
  buf       buffer pool: page guards, LRU, flush list, doublewrite
  fil/os    tablespaces, file nodes, async IoBackend (thread pool; io_uring planned)
  ------------------------------------------------------------------
  mach  big-endian codec | ut  utilities | data  typed tuples | sync  latches
```

The main design points that differ from the C code (most are planned and land
with the layer rewrites):

- **Async-first.** The engine is built on Tokio. Engine futures are
  cancellation-safe: dropping one leaves no page latched and no mtr half-applied.
- **Pluggable async I/O.** All file I/O goes through an `IoBackend` trait. The
  default is positional I/O on a thread pool; an `io_uring` backend on Linux is
  planned.
- **RAII page guards.** Pinning (buffer-fix) and latching a page returns a guard;
  dropping the guard releases both. There are no manual fix/unfix or latch/unlatch
  pairs. Page latches are async-aware, so a B-tree descent can await a page read
  instead of blocking a thread.
- **WAL through mini-transactions.** Every page modification goes through an `Mtr`,
  which holds the page guards, writes the redo records and releases the guards at
  commit, as in InnoDB. Commit awaits the log write, with group commit.
- **No blocked threads.** Lock waits are async, and the background work (page
  flusher, checkpoints, purge) runs as tasks rather than dedicated OS threads.

### Module naming

Module and file names mirror the InnoDB C sources, so `src/btr/btr0cur.rs` ports
`btr/btr0cur.c`. The part before `0` is the subsystem:

| Prefix | Subsystem | Prefix | Subsystem |
|---|---|---|---|
| `api` | public API | `log` | redo log |
| `btr` | B+tree | `mach` | machine-format (big-endian) encoding |
| `buf` | buffer pool | `mtr` | mini-transactions |
| `data` | data tuples and types | `os` | OS file I/O |
| `dict` | data dictionary | `page` | index pages |
| `fil` | tablespaces and files | `que` | query graph |
| `fsp` | file space management | `rem` | records |
| `fut` | file-based lists | `row` | row operations |
| `innodb` | shared types | `srv` | server config and startup |
| `lock` | locking | `sync` | latches |
| `trx` | transactions and undo | `ut` | utilities |

Tests live next to the code as `*_tests.rs`; shared helpers are in `src/tests/`.

## Getting started

Prerequisites: [rustup](https://rustup.rs). The toolchain (Rust 1.89.0, edition
2024, with clippy and rustfmt) is pinned in [`rust-toolchain.toml`](rust-toolchain.toml)
and installed automatically.

```bash
git clone https://github.com/inno-rs/embedded_innodb.git
cd embedded_innodb

cargo build
cargo test                    # runs in parallel; tests must pass that way
cargo clippy --all-targets    # warnings are errors (#![deny(warnings)])
cargo fmt --check
```

The library crate is named `innodb` (package `embedded_innodb`). It is not
published on crates.io.

Release builds (`cargo build --release`, `cargo test --release`) do not compile at
the moment: library code uses test and debug helpers that only exist with
`debug_assertions`. Because of this, the criterion benchmark
(`cargo bench`, [`benches/fold_buffer.rs`](benches/fold_buffer.rs)) does not build
either.

Logging uses `tracing`; set `RUST_LOG` (for example `RUST_LOG=debug cargo test`) to
see output.

## Planned API (not implemented)

> [!NOTE]
> Neither snippet below works today. They show the intended shape, following
> `api0api.h` from Embedded InnoDB 1.0.6.

Rust, async (names are provisional):

```rust,ignore
let db = Innodb::open(cfg).await?;                             // ib_init + ib_startup
let mut trx = db.begin(IsolationLevel::RepeatableRead).await?; // ib_trx_begin
let mut cursor = trx.open_table("test/t1").await?;             // ib_cursor_open_table
let mut tuple = cursor.clust_read_tuple();                     // ib_clust_read_tuple_create
tuple.set(0, b"a")?;                                           // ib_col_set_value
tuple.write_u32(1, 42)?;                                       // ib_tuple_write_u32
cursor.insert_row(&tuple).await?;                              // ib_cursor_insert_row
drop(cursor);                                                  // ib_cursor_close
trx.commit().await?;                                           // ib_trx_commit
```

C, unchanged from Embedded InnoDB 1.0.6, linked against this crate's C ABI. The C
API stays synchronous; each call blocks on the async engine's internal runtime:

```c
#include <innodb.h>

ib_trx_t  trx;
ib_crsr_t crsr;
ib_tpl_t  tpl;

ib_init();
ib_startup("barracuda");

trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
ib_cursor_open_table("test/t1", trx, &crsr);
ib_cursor_lock(crsr, IB_LOCK_IX);

tpl = ib_clust_read_tuple_create(crsr);
ib_col_set_value(tpl, 0, "a", 1);
ib_tuple_write_u32(tpl, 1, 42);
ib_cursor_insert_row(crsr, tpl);

ib_tuple_delete(tpl);
ib_cursor_close(crsr);
ib_trx_commit(trx);
ib_shutdown(IB_SHUTDOWN_NORMAL);
```

(Error checks on each `ib_err_t` return are omitted.)

## Documentation

- **The book**: [Embedded InnoDB in Rust](https://inno-rs.github.io/embedded_innodb/)
  (source in [`book/`](book/); build locally with `mdbook serve book`). Covers
  InnoDB concepts, this crate's architecture, the on-disk format, the planned API,
  and contributor guidelines.
- **Compatibility specs** in [`docs/compat/`](docs/compat/):
  - [API.md](docs/compat/API.md): inventory of all 111 `ib_*` functions and their Rust status.
  - [ON_DISK.md](docs/compat/ON_DISK.md): byte layouts that must match 1.0.6, and where the code currently differs.
  - [CONFORMANCE.md](docs/compat/CONFORMANCE.md): the reference test programs and the plan for porting them.
  - [ROADMAP.md](docs/compat/ROADMAP.md): layer plan with definitions of done.

## Roadmap

In order, each layer finishing before the next starts (details in
[ROADMAP.md](docs/compat/ROADMAP.md)):

0. Stabilise: tests pass in parallel, clippy clean, CI, specs and book. *(done)*
1. Foundations audit: fix byte order and format bugs in `mach`, `ut`, `fut`, `rem`, `page`.
2. `os`/`fil` behind the async `IoBackend`, then `buf` with async-aware RAII page guards and 1.0.6 checksums.
3. `mtr`/`log`: mini-transactions and a byte-compatible redo log.
4. `fsp`, then `btr` (split/merge, persistent cursor, external fields).
5. `dict` (`SYS_*` tables), `row`, then `trx`/undo/MVCC and `lock`.
6. Crash recovery and server startup/shutdown.
7. The async `ib_*` Rust API, then the synchronous C ABI; conformance tests ported and passing. *(done)*

Compressed tables, the internal SQL parser (`ib_exec_sql`) and the adaptive hash index
are deferred.

## Contributing

Contributions are welcome. The [contributing chapter of the book](book/src/contributing/overview.md)
has the full workflow; in short:

- Keep PRs small and focused on one layer or one fix.
- `cargo test` must pass with the default parallel runner. Each test uses its own
  temporary directory and its own engine state.
- `cargo clippy --all-targets` must be clean (warnings are denied) and `cargo fmt`
  applied. CI checks both, plus build and tests on Ubuntu and macOS.
- All on-disk integers are big-endian: use the `mach_read_*` / `mach_write_*`
  helpers, never `to_le_bytes` / `from_le_bytes`.
- No manual pin/unpin or latch/unlatch pairs: acquire a page guard and let `Drop`
  (or mtr commit) release it.
- Every `unsafe` block carries a `// SAFETY:` comment stating the invariant it
  relies on.
- When porting a function, cite the reference C function it implements.

See the [coding guidelines](book/src/contributing/guidelines.md) for the reasoning
behind each rule.

## Acknowledgements

This project follows the design and on-disk format of **Embedded InnoDB 1.0.6**,
developed by Innobase Oy and later Oracle, and of its successor **HailDB**. The
module structure deliberately mirrors theirs so that the reference code can be
read side by side with the port.

## License

No license has been declared for this project yet, so no rights are granted beyond
those that apply by default.

Embedded InnoDB is licensed under the GNU General Public License, version 2. This
crate is a structural port of that code base (same module layout and algorithms,
re-implemented in Rust), and is therefore likely a derivative work. A `LICENSE` file
will be added once this has been settled.
