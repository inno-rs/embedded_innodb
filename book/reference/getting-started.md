# Getting started

## Prerequisites

- A Rust toolchain. The repository pins one in `rust-toolchain.toml`
  (currently 1.101.0 with `clippy` and `rustfmt`); `rustup` will install it
  automatically the first time you run `cargo` in the checkout.
- Linux or macOS.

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

The Criterion benchmarks are in `benches/`. To run one:

```sh
cargo bench --bench page_search
```

## Building this book

```sh
cargo run -p book      # output in target/book/
```

Open `target/book/index.html` in a browser. The chapters with the animations are
plain HTML in `book/chapters`, the reference pages are Markdown in
`book/reference`. The build fails if a link leads nowhere.

## Using the library

This program is `examples/getting_started.rs`. It creates a database in the folder
`db`, with one table, writes two rows and reads them back. To run it, use
`cargo run --example getting_started`. It works once: the second time, the table is
there already.

```rust
use innodb::api::{
    ColAttr, ColType, Config, DbErr, Engine, LckMode, Result, ShutdownMode,
    TableSchema, TblFmt, TrxLevel,
};

#[tokio::main]
async fn main() -> Result<()> {
    std::fs::create_dir_all("db").unwrap();
    let mut config = Config::new();
    config.set_text("data_home_dir", "./db/")?;
    config.set_text("log_group_home_dir", "./db/")?;
    let engine = Engine::startup(config, Some("Barracuda")).await?;

    // A table with a number as its key, and a text.
    engine.database_create("test").await?;
    let mut table = TableSchema::new("test/t1", TblFmt::Compact, 0)?;
    table.add_col("id", ColType::Int, ColAttr::UNSIGNED, 0, 4)?;
    table.add_col("name", ColType::Varchar, ColAttr::NONE, 0, 32)?;
    let mut key = table.add_index("PRIMARY")?;
    key.add_col("id", 0)?;
    key.set_clustered();

    let trx = engine.trx_begin(TrxLevel::Serializable).await?;
    trx.schema_lock_exclusive().await?;
    trx.table_create(&table).await?;
    trx.commit().await?;

    // Insert two rows.
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await?;
    let mut cursor = engine.open_table("test/t1", Some(&trx)).await?;
    cursor.lock(LckMode::Ix).await?;
    for (id, name) in [(1, "Ada"), (2, "Mira")] {
        let mut row = cursor.clust_read_tuple_create();
        row.write_u32(0, id)?;
        row.col_set_value(1, Some(name.as_bytes()))?;
        cursor.insert_row(&row).await?;
    }

    // Read them back in the order of the key.
    let mut row = cursor.clust_read_tuple_create();
    let mut at = cursor.first().await;
    while at.is_ok() {
        cursor.read_row(&mut row).await?;
        println!("{:?} {:?}", row.read_u32(0)?, row.col_get_value(1)?);
        at = cursor.next().await;
    }
    assert_eq!(at.unwrap_err(), DbErr::EndOfIndex);
    cursor.close().await?;
    trx.commit().await?;

    engine.shutdown(ShutdownMode::Normal).await
}
```

See [Rust API design](api/overview.md) for how the Rust API follows the functions of
Embedded InnoDB.

The C ABI exposes the same functions with their original names and
signatures (`ib_init`, `ib_cursor_insert_row`, ...): existing C programs
compile against `capi/include/innodb.h` and link against `libinnodb.a` or
`libinnodb.so` / `.dylib`, built with `cargo build -p innodb-capi`. See
[C ABI](api/c-abi.md).
