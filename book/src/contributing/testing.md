# Testing

## Layers of tests

1. **Unit tests** next to the code (`xxx0yyy_tests.rs`), testing one module with
   in-memory or temporary-file fixtures. `src/tests/test0fixture.rs` provides a
   `CommonFixture` that wires up a runtime, `Fil`, buffer pool, LRU, flusher,
   doublewrite buffer, redo log, `Fsp` and `Dict` for tests that need a stack.
2. **Format tests** that build pages, records and log blocks and compare them
   byte-for-byte with golden images produced by Embedded InnoDB 1.0.6, and that
   parse 1.0.6-produced files.
3. **Crash tests** that run a workload against a fault-injecting file layer, "crash"
   at a chosen write or fsync, then restart and check invariants (committed data
   present, uncommitted data absent, all pages valid).
4. **Conformance tests** — the original 1.0.6 test programs, run unchanged
   against the original C library and against ours and compared (the
   native runner), and their logic ported to harness scenarios. See
   [Conformance suite](conformance.md).
5. **Differential tests** — random operation sequences run against
   `innodb::api`, an in-memory reference model and the original C library,
   with every result compared. See
   [Differential testing and oracles](differential.md).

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
cargo test --release               # catch timing-sensitive or slow tests

# The original 1.0.6 programs on the C library and on ours (needs the
# oracle submodule; slow, so the per-program tests are #[ignore]d).
cargo test -p innodb-capi-ctest --features c-oracle --test original_programs -- --ignored
```
