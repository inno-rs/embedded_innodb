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

1. **Ported to Rust** against the Rust API, as integration tests under `tests/`.
   These are the primary regression suite and run on every PR.
2. **As C**, compiled against our generated `innodb.h` and linked to the C ABI.
   This checks ABI compatibility and is the ultimate acceptance test.

Ported tests keep the original structure, names and expected outputs so
results can be compared line by line with a run of the original library.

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
