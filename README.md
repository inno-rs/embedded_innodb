<h1 align="center">
  <img src="assets/inno-rs.svg" alt="inno-rs" width="560">
</h1>

<p align="center">
  <a href="https://github.com/inno-rs/inno-rs/actions/workflows/rust.yml"><img src="https://github.com/inno-rs/inno-rs/actions/workflows/rust.yml/badge.svg" alt="Rust"></a>
  <a href="https://codecov.io/gh/inno-rs/inno-rs"><img src="https://codecov.io/gh/inno-rs/inno-rs/branch/main/graph/badge.svg" alt="codecov"></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/rust-1.101.0-orange.svg" alt="Rust 1.101.0"></a>
  <a href="https://inno-rs.github.io/inno-rs/"><img src="https://img.shields.io/badge/docs-the%20book-blue.svg" alt="Docs"></a>
</p>

**inno-rs** is a Rust port of **Embedded InnoDB 1.0.6**, the
embeddable, SQL-less form of the InnoDB storage engine (Innobase Oy / Oracle,
later continued as HailDB), with an async-first Rust API and a drop-in C ABI.

Embedded InnoDB gave C programs a transactional B+tree storage engine as a
library: a small `ib_*` API, ACID transactions, MVCC, crash recovery, and no
SQL layer. This project brings that engine to Rust — idiomatic and async on the
inside, source- and ABI-compatible with 1.0.6 on the outside.

It is a real, working engine. It boots, runs ACID transactions with MVCC and
crash recovery over a buffer-pool-backed B+tree, and drives end-to-end OLTP and
key-value workloads (YCSB and TPC-C) through its C ABI. The original Embedded
InnoDB C test programs compile and link against that ABI unchanged, and 23 of
the 24 pass.

> [!NOTE]
> **Pre-1.0 and under active development.** The engine works and is exercised by
> a large test suite, the reference conformance programs and the bundled
> benchmarks, but it is not production-hardened: the API and on-disk layout may
> still change, full cross-engine on-disk round-trips with 1.0.6 are a goal
> rather than a guarantee, and compressed tables, the internal SQL parser and the
> adaptive hash index are out of scope (see [Status](#status)). The tests need
> a debug build.

## Highlights

- **The full `ib_*` API.** 110 of the 111 functions of 1.0.6's `api0api.h`
  (`ib_set_client_compare` is left out), as an idiomatic async (Tokio) Rust API
  with RAII handles for transactions, cursors and tuples, and errors that map 1:1
  onto `ib_err_t`.
- **A drop-in C ABI.** A synchronous `extern "C"` layer and a generated
  `innodb.h` (`libinnodb.a` / `libinnodb.so`), so existing C programs compile and
  link unchanged unless they call `ib_set_client_compare`; it drives the async
  engine on an internal runtime.
- **ACID storage, the whole stack.** Clustered and secondary B+trees with
  split/merge and persistent cursors; a buffer pool with LRU, flush list and
  doublewrite; write-ahead logging through mini-transactions with group commit
  and checkpoints; MVCC read views, undo logging, rollback, savepoints and purge;
  table and record locking (gap and next-key) with deadlock detection; a
  persistent data dictionary with DDL; and checkpoint-based crash recovery.
- **Async-first, no blocked threads.** Built on Tokio with async-aware page
  latches and lock waits, so a B-tree descent awaits a page read instead of parking
  a thread. Background work — the flusher, checkpoints and purge — runs as tasks
  rather than dedicated OS threads.
- **Benchmarks included.** YCSB-core (workloads A–F, uniform or Zipfian) and a
  faithful-core TPC-C driver, written in C against the ABI and run from `cargo`.
  See [Benchmarking](#benchmarking).
- **Extensions.** An optional no-WAL mode for throughput experiments (skip redo;
  a normal shutdown and restart still work, but a crash loses the database),
  reads as of a past LSN with an on-demand, reader-safe trim of MVCC history, and
  a buffer pool that can grow and shrink while the engine runs.

## Quick start

Prerequisites: [rustup](https://rustup.rs). The toolchain (Rust 1.101.0, edition
2024, with clippy and rustfmt) is pinned in
[`rust-toolchain.toml`](rust-toolchain.toml) and installed automatically.

```bash
git clone https://github.com/inno-rs/inno-rs.git
cd inno-rs

cargo build
cargo test                    # runs in parallel; tests must pass that way
cargo clippy --all-targets    # warnings are errors (#![deny(warnings)])
cargo fmt --check
```

Two warnings are harmless: `oracle submodule missing` only means that the original
1.0.6 test programs aren't compiled, and `cargo fmt` doesn't know two of our settings
on a stable toolchain.

Run a real workload against the engine through the C ABI:

```bash
# A debug build works, too, but loading the warehouse takes minutes instead of seconds.
cargo build --release -p innodb-capi-ctest --bin ycsb --bin tpcc

# YCSB: load 100k rows, then 100k operations of workload A (50% read / 50% update)
./target/release/ycsb both --records 100000 --ops 100000 --threads 8 --workload a

# TPC-C: load one warehouse, then a 30-second run on four terminals
./target/release/tpcc --warehouses 1 --threads 4 --duration 30
```

Options and tunables are documented in
[`capi/ctest/WORKLOADS.md`](capi/ctest/WORKLOADS.md).

The library crate is named `innodb` (package `inno-rs`); it is not
published on crates.io. Logging uses `tracing` — set `RUST_LOG` (for example
`RUST_LOG=debug cargo test`) to see it.

> The engine, the workload drivers and the benchmarks build in release mode; the
> tests (`cargo test --release`) do not, because they use helpers that only exist
> with `debug_assertions`. Each entry of the
> book's performance log names its build; only the oldest ones are from debug builds.

## Usage

Existing C code links against this crate's C ABI unchanged. Build the library, and link
a program with it (on Linux; the
[C ABI chapter](https://inno-rs.github.io/inno-rs/api/c-abi.html) has the details):

```bash
cargo build -p innodb-capi --release
cc -I capi/include my_app.c target/release/libinnodb.a -lz -lpthread -ldl -lm -o my_app
```

The C API stays synchronous — each call blocks on the async engine's internal runtime:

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

(Error checks on each `ib_err_t` return are omitted, and the table `test/t1` with a
`VARCHAR` and an unsigned `INT` column has to exist.) This is exactly how the
bundled YCSB and TPC-C drivers and the reference conformance programs drive the
engine.

The async Rust API mirrors the same operations — startup and shutdown,
transactions and savepoints, schema latches, DDL, cursors and rows — with RAII
handles and a `Result` whose error carries the `ib_err_t` code:

```rust,ignore
// Illustrative shape of the async API (types from the `innodb` crate).
let engine = Engine::startup(config, Some("Barracuda")).await?;
let trx = engine.trx_begin(TrxLevel::RepeatableRead).await?;
let mut cursor = engine.open_table("test/t1", Some(&trx)).await?;
cursor.lock(LckMode::Ix).await?;

let mut row = cursor.clust_read_tuple_create();
row.write_u32(0, 42)?;
row.col_set_value(1, Some(b"hello"))?;
cursor.insert_row(&row).await?;

trx.commit().await?;
engine.shutdown(ShutdownMode::Normal).await?;
```

See [`docs/compat/API.md`](docs/compat/API.md) for the per-function mapping and
the [C ABI chapter](https://inno-rs.github.io/inno-rs/api/c-abi.html) of
the book.

## Architecture

```text
  capi      extern "C" ib_* ABI + innodb.h (sync, internal runtime)
  api       async Rust API (Tokio)
  ------------------------------------------------------------------
  row       insert / update / delete / select on tuples
  trx       transactions, undo, read views  |  lock  |  dict
  ------------------------------------------------------------------
  ibuf      insert buffer
  btr       B+tree, cursors, persistent cursor
  page/rem  index page directory, physical records
  fsp/fut   space header, extents, segments, file lists
  ------------------------------------------------------------------
  mtr/log   mini-transactions (WAL), redo log
  buf       buffer pool: page guards, LRU, flush list, doublewrite
  fil/os    tablespaces, file nodes, async IoBackend (thread pool or io_uring)
  ------------------------------------------------------------------
  mach  big-endian codec | ut  utilities | data  typed tuples
```

The design points that differ from the C code:

- **Futures can be dropped.** Every call can be given up at any time, for example by
  a timeout. No page stays latched, and no change half done: a background task
  finishes the call or undoes it. The chapter
  [A call that is given up](https://inno-rs.github.io/inno-rs/cancelled.html)
  says which call ends how.
- **Pluggable async I/O.** All file I/O goes through an `IoBackend` trait. The
  default is positional I/O on a thread pool. On Linux, the setting `io_backend` can
  be `io_uring`.
- **RAII page guards.** Pinning (buffer-fix) and latching a page returns a guard;
  dropping the guard releases both. There are no manual fix/unfix or latch/unlatch
  pairs, and page latches are async-aware.
- **WAL through mini-transactions.** Every page modification goes through an
  `Mtr`, which holds the page guards, writes the redo records and releases the
  guards at commit, as in InnoDB. Commit awaits the log write, with group commit.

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
| `ibuf` | insert buffer | `srv` | server config and startup |
| `innodb` | shared types | `trx` | transactions and undo |
| `lock` | locking | `ut` | utilities |
| `read` | read views | | |

Tests live next to the code as `*_tests.rs`; shared helpers are in `src/tests/`.

## Status

The engine is implemented bottom-up and runs end-to-end today. See
[`docs/compat/ROADMAP.md`](docs/compat/ROADMAP.md) for the layer plan and
[`docs/compat/API.md`](docs/compat/API.md) for per-function status.

| Subsystem | Modules | State |
|---|---|---|
| Foundations: codec, records, pages | `mach`, `ut`, `fut`, `data`, `rem`, `page` | Implemented |
| File I/O and tablespaces | `os`, `fil` | Implemented; async `IoBackend` (thread pool, or `io_uring` on Linux) |
| Buffer pool | `buf` | Implemented; LRU, flush list, doublewrite, RAII page guards |
| Mini-transactions and redo | `mtr`, `log` | Implemented; WAL, group commit, checkpoints |
| Space management | `fsp` | Implemented; extents, segments, allocation |
| B+tree and cursors | `btr` | Implemented; split/merge, persistent cursor, external (BLOB) fields |
| Insert buffer | `ibuf` | Implemented; buffered inserts, merges in the background and on reads |
| Data dictionary and DDL | `dict` | Implemented; `SYS_*` tables, create/drop/rename/truncate, load on restart |
| Row operations | `row` | Implemented; insert/update/delete/select, duplicate-key and foreign-key checks |
| Transactions, undo, MVCC, purge | `trx`, `read` | Implemented; read views, undo, rollback, savepoints, purge |
| Locking | `lock` | Implemented; table and record locks, gap and next-key, deadlock detection |
| Crash recovery and server lifecycle | `log`, `srv` | Implemented; doublewrite restore, redo scan and apply, the 1.0.6 startup order and three shutdown modes, 36 config and 41 status variables |
| Async Rust API | `api` | Implemented; 110 of the 111 `ib_*` functions on the engine (three documented `DB_UNSUPPORTED` cases) |
| C ABI and header | `capi` | Implemented; 110 of the 111 symbols with 1.0.6 names, types and error codes; the 24 reference programs link unchanged and 23 pass |

**Out of scope / deferred:** compressed tables (`ROW_FORMAT=COMPRESSED`;
tables created by the C library can be used, but creating new ones returns
`DB_UNSUPPORTED`), the internal SQL parser (`ib_exec_sql` / `ib_exec_ddl_sql`),
and the adaptive hash index. `ib_index_create` of a clustered index on an
existing table also returns `DB_UNSUPPORTED`.

**File compatibility with 1.0.6:** files written by Embedded InnoDB 1.0.6 can be
opened. Indexes created with the default settings hold normalised keys, which
1.0.6 cannot read. `INNODB_KEY_FORMAT=typed` keeps the old key format for new
indexes; that format is tested against the original C library (see
[`docs/compat/ON_DISK.md`](docs/compat/ON_DISK.md)). The configuration variable
`page_format` can be set to `prefix`, for new indexes with key prefixes in their
pages, or to `truncated`, whose records also leave out what all keys of a page begin
with. Neither 1.0.6 nor older versions of this engine open a database that has had
one (see [`docs/compat/API.md`](docs/compat/API.md#8-configuration-variables-api0cfgc-36-entries)).

A few settings come from the environment and not from a configuration variable, because
1.0.6 has nothing like them. The pages of indexes in these two formats are split in small
steps, so that other tasks can go on meanwhile. `INNODB_PAGE_SPLIT=old` splits them as
1.0.6 does. `INNODB_ROLLBACK_SEGMENTS` is the number of rollback segments, and
`INNODB_REDO_LOG=0` turns the redo log off. The book describes them in
[Startup and shutdown](https://inno-rs.github.io/inno-rs/architecture/srv.html).

**Behaviour that differs from 1.0.6** is listed in
[`docs/compat/API.md`](docs/compat/API.md#11-differences-in-behaviour-from-106). What the
engine does when a disk or a file fails is shown in the book's chapter
[When something fails](https://inno-rs.github.io/inno-rs/failures.html).

**Not yet guaranteed:** API and on-disk stability (pre-1.0).

## Benchmarking

Two end-to-end workload drivers live beside the conformance programs in
[`capi/ctest`](capi/ctest) and exercise the engine through the C ABI:

- **YCSB-core** (`capi/ctest/c/ycsb.c`) — a key-value table with the six core
  operations and the standard workloads A–F, uniform or Zipfian keys.
- **TPC-C, faithful core** (`capi/ctest/c/tpcc.c`) — the nine TPC-C tables, all
  five transactions in the 45/43/4/4/4 mix, reporting tpmC.

The book's [Benchmarking chapter](https://inno-rs.github.io/inno-rs/performance/benchmarking.html)
is a living performance log: it records results as features land, so each
change's impact is visible over time. The oldest entries are from debug builds, so
their absolute throughput is modest; the log is for tracking *relative*
movement, not headline scores. See
[`capi/ctest/WORKLOADS.md`](capi/ctest/WORKLOADS.md) to run them yourself.

## Documentation

- **The book**: [InnoDB, page by page](https://inno-rs.github.io/inno-rs/)
  (source in [`book/`](book/); build it with `cargo run -p book`). Animated chapters
  show how InnoDB works. A reference covers this crate's architecture, the
  on-disk format, the API, the benchmarking log, and contributor guidelines.
- **Compatibility specs** in [`docs/compat/`](docs/compat/):
  - [API.md](docs/compat/API.md): the 111 `ib_*` functions and their Rust status.
  - [ON_DISK.md](docs/compat/ON_DISK.md): the byte layouts that must match 1.0.6.
  - [CONFORMANCE.md](docs/compat/CONFORMANCE.md): the reference test programs and how they are run.
  - [ROADMAP.md](docs/compat/ROADMAP.md): the layer plan with definitions of done.
- **Running the workloads**: [`capi/ctest/WORKLOADS.md`](capi/ctest/WORKLOADS.md).

## Roadmap

The engine stack (foundations through the C ABI, with conformance tests ported
and passing) is implemented. Work from here focuses on hardening and
performance; details and definitions of done are in
[`docs/compat/ROADMAP.md`](docs/compat/ROADMAP.md):

- Close out byte-exact, cross-engine on-disk round-trips with 1.0.6 in the typed
  key format.
- Make the tests compile in release mode (move debug-only helpers behind a feature).

Compressed tables, the internal SQL parser (`ib_exec_sql`) and the adaptive hash
index remain deferred.

## Contributing

Contributions are welcome. The
[contributing chapter of the book](book/reference/contributing/overview.md) has the
full workflow; in short:

- Keep PRs small and focused on one layer or one fix.
- `cargo test` must pass with the default parallel runner. Each test uses its own
  temporary directory and its own engine state.
- `cargo clippy --all-targets` must be clean (warnings are denied) and
  `cargo fmt` applied. CI checks both, plus build and tests on Ubuntu and macOS.
- All on-disk integers are big-endian: use the `mach_read_*` / `mach_write_*`
  helpers, never `to_le_bytes` / `from_le_bytes`.
- No manual pin/unpin or latch/unlatch pairs: acquire a page guard and let `Drop`
  (or mtr commit) release it.
- Every `unsafe` block carries a `// SAFETY:` comment stating the invariant it
  relies on.
- When porting a function, cite the reference C function it implements.

See the [coding guidelines](book/reference/contributing/guidelines.md) for the
reasoning behind each rule.

## Acknowledgements

This project follows the design and on-disk format of **Embedded InnoDB 1.0.6**,
developed by Innobase Oy and later Oracle, and of its successor **HailDB**. The
module structure deliberately mirrors theirs so that the reference code can be
read side by side with the port.

## License

No license has been declared for this project yet, so no rights are granted
beyond those that apply by default.

Embedded InnoDB is licensed under the GNU General Public License, version 2. This
crate is a structural port of that code base (same module layout and algorithms,
re-implemented in Rust), and is therefore likely a derivative work. A `LICENSE`
file will be added once this has been settled.
