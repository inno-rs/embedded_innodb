# Conformance suite

The definition of "compatible with Embedded InnoDB 1.0.6" is operational: **the
original test programs, ported, pass**. The authoritative list, status and
porting notes are in
[`docs/compat/CONFORMANCE.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/CONFORMANCE.md).

## The original programs

Embedded InnoDB ships a `tests/` directory of standalone C programs, each
exercising part of the API, for example:

| Program | Exercises |
|---|---|
| `ib_test1`, `ib_test2`, `ib_test3`, `ib_test5` | create tables, insert, scan, update, delete |
| `ib_cursor` | cursor positioning and match modes |
| `ib_search` | key searches |
| `ib_index` | secondary index creation and use |
| `ib_types` | every column type, NULLs, tuple accessors |
| `ib_update` | row updates |
| `ib_ddl`, `ib_drop`, `ib_tablename`, `ib_dict` | DDL, naming rules, schema iteration |
| `ib_cfg` | configuration variables |
| `ib_status` | status variables |
| `ib_logger` | logger callback |
| `ib_shutdown` | shutdown modes |
| `ib_deadlock` | deadlock detection between threads |
| `ib_recover` | crash and recovery |
| `ib_mt_*` | multi-threaded stress drivers |
| `ib_perf1` | simple performance workload |
| `ib_compressed`, `ib_zip` | compressed tables (lower priority) |

They share helpers in `test0aux.c`.

## Two ways to run them

1. **Ported to Rust** as scenarios of the `harness` crate, against the
   `Engine` trait, so the same flow runs on the reference model, on the
   original C library and on `innodb::api` (see below).
2. **As C, unchanged: the native runner.** `capi/ctest` builds every
   original program twice, once linked with the original 1.0.6 library and
   once with our C ABI, runs both in fresh temporary directories with a
   timeout, and compares exit status and output. This is the ultimate
   acceptance test:

   ```sh
   git submodule update --init oracle/innodb-c/embedded_innodb
   cargo test -p innodb-capi-ctest --features c-oracle \
       --test original_programs -- --ignored
   ```

   Output is normalised per program before comparing: engine log lines
   and timestamps are dropped, counters masked, and the multithreaded
   programs are compared on invariants (which workers ran, which error
   codes occurred) rather than on their interleaving. Programs that do not
   match yet are listed in `EXPECTED_FAIL`; a listed program that starts
   matching fails the run until it is removed from the list, so the list
   only shrinks. A manual GitHub workflow (`conformance.yml`) runs the
   suite on Linux, where `ib_deadlock` and `ib_perf1` (which need POSIX
   barriers) also build. Rules and per-program status:
   [`docs/compat/CONFORMANCE.md` §7](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/CONFORMANCE.md).

## Differential tests

Ported programs check the cases their authors thought of. The `harness` crate
adds randomised checking: the same operation sequence runs on a reference
model, on the original C library and on `innodb::api`, and every row and
error code is compared. Ported scenarios (`ib_test1`, `ib_cursor`, `ib_index`)
live there too, so they run against all three. See
[Differential testing and oracles](differential.md).

## Cross-compatibility tests

Beyond API behaviour, the suite includes data-file round trips:

- create and populate a database with the original 1.0.6 library, open and verify
  it with this crate;
- create with this crate, open and verify with 1.0.6;
- crash the original library mid-workload and recover with this crate.

These require a built copy of the C library and run in a separate CI job.
