# Testing

## Layers of tests

1. **Unit tests** next to the code (`xxx0yyy_tests.rs`), testing one module with
   in-memory or temporary-file fixtures. Most row, trx and B-tree tests run on
   `PageEnv::Mem`; `src/tests/test0pool.rs` provides a `PoolFixture` that builds
   data files, a `Fil`, the real redo log and a `BufPool` (`PoolImpl::Hash` or
   `PoolImpl::VmCache`) and can shut it down cleanly, drop it as a crash, and
   reopen it through recovery. `row::row0test::Env::new_pool` builds the
   transaction system and tables on top of it.
2. **Format tests** that build pages, records and log blocks and compare them
   byte-for-byte with golden images produced by Embedded InnoDB 1.0.6, and that
   parse 1.0.6-produced files.
3. **Crash tests** that run a workload against a fault-injecting file layer, "crash"
   at a chosen write, then restart and check invariants (committed data present,
   uncommitted data absent, all pages valid). `src/tests/test0crash.rs` has the
   `CrashIo` backend: at a seeded write it persists a random whole-sector prefix
   (a torn page), and everything written afterwards, fsyncs included, is volatile
   and lost when the backend is dropped. `row::row0pool_tests` runs a
   transactional workload on a 32-frame pool with a small log and crashes it
   three ways (lost tail, torn data write, crash in a flush and checkpoint), on
   both pool implementations and for several seeds. Recovery is the real one:
   the redo driver over `PoolPageStore` with the doublewrite restore, then the
   rollback of the recovered transactions and purge. The test then checks
   `btr_validate_index`, `fsp_validate` and the rows against a model. Each run
   prints a summary line (writes, torn write, commits, rolled-back
   transactions, checkpoint and recovered LSN, pages recovered).
   `harness/tests/engine_crash.rs` kills a process running the whole
   engine (`innodb::api`, both pools) at a random moment of a concurrent
   workload of DML (secondary indexes, `BLOB`s, insert buffer), DDL and
   checkpoints, restarts it and checks every tree, tablespace and row
   against what the process reported as committed.
   `harness/tests/c_oracle_roundtrip.rs` (feature `c-oracle`) passes
   databases between our engine and the C library both ways, through
   crashes of each (see [Differential testing and oracles](differential.md)).
   A concurrency test in the same module runs conflicting transactions on a
   multi-thread runtime and checks deadlock victims, lock wait timeouts and the
   final state, with every wait bounded by `tokio::time::timeout`.
4. **Conformance tests** — the original 1.0.6 test programs, run unchanged
   against the original C library and against ours and compared (the
   native runner), and their logic ported to harness scenarios. See
   [Conformance suite](conformance.md).
5. **Differential tests** — random operation sequences run against
   `innodb::api`, an in-memory reference model and the original C library,
   with every result compared. See
   [Differential testing and oracles](differential.md).
6. **Scenario tests** — end-to-end tests with several sessions, lock waits and
   crashes that read like a story. See [Scenario tests](scenarios.md).

## Rules

- **Tests must pass in parallel.** `cargo test` runs tests on many threads, and
  that is the configuration CI enforces. A test that needs `--test-threads=1` is
  broken. The usual causes and fixes:
  - *Fixed file names* (`/tmp/ibdata1`): use `tempfile::tempdir()` and put every
    file for the test inside it.
  - *Global state* (statics, `ctor`, process-wide singletons): pass an engine
    context explicitly; this is one reason the rewrite removes global singletons.
  - *Timing*: never `sleep` to wait for a background task; wait on an explicit
    signal or LSN.
- **Deterministic randomness.** Randomised tests take a seed (print it on failure)
  and use `rand_chacha` so failures can be reproduced.
- **Commit proptest regressions.** When a `proptest!` test fails, proptest
  writes the shrunk failing seed to `proptest-regressions/<module path>.txt`
  next to the crate's `Cargo.toml` (for the `innodb` crate, the repository
  root's `proptest-regressions/`). These files are source: commit them in the
  PR that fixes the failure, never delete or edit them by hand, and never add
  them to `.gitignore` (the root `.gitignore` explicitly un-ignores them).
  proptest replays every saved seed before generating new cases, so a fixed
  bug stays covered. A regression file whose test was renamed or removed is
  moved or deleted together with that test. Prefer also turning an
  interesting seed into a named deterministic test.
- **No hidden I/O.** A unit test for `page` or `rem` should not touch the file
  system; build a frame in memory.
- **Assert on bytes for format code.** For anything written to disk, assert the
  exact bytes (with `pretty_assertions` for readable diffs), not just
  round-tripping through our own reader — a reader and writer can be consistently
  wrong.
- **Regression tests first.** When fixing a bug, add the failing test in the same
  PR.

## Useful commands

```sh
cargo test buf::                   # tests under a module path
cargo test -- --nocapture          # show output
RUST_LOG=debug cargo test fsp::    # tracing output (tracing-subscriber, env-filter)
cargo test --lib crash_recovery -- --nocapture   # crash tests, with their summaries
cargo test --lib concurrent_transactions -- --nocapture
cargo test --release               # catch timing-sensitive or slow tests

# The original 1.0.6 programs on the C library and on ours (needs the
# oracle submodule; slow, so the per-program tests are #[ignore]d).
cargo test -p innodb-capi-ctest --features c-oracle --test original_programs -- --ignored
```
