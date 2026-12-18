# Getting started

## Prerequisites

- A Rust toolchain. The repository pins one in `rust-toolchain.toml`
  (currently 1.89.0 with `clippy` and `rustfmt`); `rustup` will install it
  automatically the first time you run `cargo` in the checkout.
- Linux or macOS. On Linux the crate additionally pulls in `tokio-uring`.

## Build and test

```sh
git clone https://github.com/inno-rs/embedded_innodb.git
cd embedded_innodb

cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The library crate is named `innodb` (see `[lib]` in `Cargo.toml`), so inside
tests and examples you import it as `use innodb::...`.

Tests are expected to pass with the default, **parallel** test runner. If a test
only passes with `--test-threads=1`, that is a bug in the test (shared file
names, global state) — see [Testing](contributing/testing.md).

There is one Criterion benchmark:

```sh
cargo bench --bench fold_buffer
```

## Building this book

```sh
cargo install mdbook --locked --version 0.4.52
mdbook build book      # output in book/book/
mdbook serve book      # live-reloading preview on http://localhost:3000
```

## Using the library

> **Planned.** There is no stable public API yet. The examples below show the
> *target* Rust API, which mirrors the Embedded InnoDB `ib_*` API one-to-one in
> semantics. They do not compile today. See
> [Rust API design](api/overview.md) for the full mapping.

Starting the engine, creating a table and inserting a row:

```rust,ignore
use innodb::{Config, Engine, ColType, ColAttr, TrxLevel};

let mut cfg = Config::default();
cfg.set("data_home_dir", "./db/")?;
cfg.set("log_group_home_dir", "./db/")?;

let engine = Engine::startup(cfg)?;            // ib_init + ib_startup("barracuda")
engine.database_create("test")?;               // ib_database_create

let mut schema = engine.table_schema("test/t1")?   // ib_table_schema_create
    .col("c1", ColType::Int, ColAttr::UNSIGNED, 4)?
    .col("c2", ColType::Varchar, ColAttr::NONE, 32)?;
schema.index("PRIMARY")?.col("c1")?.clustered()?;

let trx = engine.schema_trx()?;                // ib_trx_begin + ib_schema_lock_exclusive
let table_id = trx.table_create(&schema)?;     // ib_table_create
trx.commit()?;

let trx = engine.trx_begin(TrxLevel::RepeatableRead)?;
let mut cur = trx.open_table("test/t1")?;      // ib_cursor_open_table
let mut tpl = cur.clust_read_tuple()?;         // ib_clust_read_tuple_create
tpl.write_u32(0, 1)?;
tpl.set(1, b"hello")?;
cur.insert_row(&tpl)?;                         // ib_cursor_insert_row
drop(cur);                                     // ib_cursor_close
trx.commit()?;                                 // ib_trx_commit

engine.shutdown()?;                            // ib_shutdown
```

The C ABI exposes the same functions with their original names and
signatures (`ib_init`, `ib_cursor_insert_row`, ...): existing C programs
compile against `capi/include/innodb.h` and link against `libinnodb.a` or
`libinnodb.so` / `.dylib`, built with `cargo build -p innodb-capi`. Until the
storage layers land, calls that need storage return `DB_UNSUPPORTED`. See
[C ABI](api/c-abi.md).
