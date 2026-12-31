# Differential testing and oracles

A port is correct when it behaves like the original. The `harness` crate
checks that directly: it applies the **same random operation sequence** to two
engines and compares every result — returned rows and `ib_err_t` codes — step
by step. When they differ, proptest shrinks the sequence to a minimal one and
prints a readable report.

## The engines

All engines implement one trait, `harness::Engine`: create a table, begin /
commit / rollback, savepoints, insert, update and delete by primary key, point
reads and range scans through cursors. Its documentation is the contract every
implementation follows (error codes, partial keys, prefix indexes, how empty
results are reported).

| Engine | What it is | Available |
|---|---|---|
| `ModelEngine` | An obviously-correct in-memory model: a `BTreeMap` per clustered index, an ordered set per secondary index, unique checks, an undo log for rollback and savepoints. Lives in the harness, never in the engine. | always |
| `COracleEngine` | The original Embedded InnoDB 1.0.6 C library (`oracle/`), called through the `innodb-oracle` wrapper with the same `ib_*` sequences a C client uses. | feature `c-oracle` (needs the git submodule and a C compiler) |
| `InnodbEngine` | This crate's public API, `innodb::api`, on a real engine in a temporary directory (`InnodbShared` for the concurrent ports). | always |

Our engine runs with its 64 [rollback segments](../architecture/srv.md#rollback-segments),
and the C library opens such files (`c_oracle_roundtrip`). No comparison needs
`INNODB_ROLLBACK_SEGMENTS=1` so far: the pages of a new system tablespace are compared
before the engine adds segments (`c_oracle_system_space`). A test that compares the
system tablespace of a running engine would need it.

The two oracles check each other: **model vs C** validates the model against
the real library, and **model vs `innodb::api`** then checks our engine without
needing the C build. Running model vs C already pinned down three 1.0.6
behaviours that the model now reproduces:

- integer keys are ordered by their stored bytes — big-endian, with the top bit
  flipped for `UNSIGNED` columns only — so a signed `-1` sorts *after* `1`;
- a partial key passed to `ib_cursor_moveto` is padded with SQL NULL, which
  sorts first, so `G` and `GE` land on the same row (and so do `L` and `LE`);
- a search value is not cut to an index prefix length, so `"aaa"` does not
  match a row stored under the 2-byte prefix `"aa"`.

What the model does not cover (concurrency, locks, MVCC between connections,
collations beyond `[a-z]`, CHAR/FLOAT/DOUBLE/DECIMAL, implicit
`GEN_CLUST_INDEX`) is listed in `harness/src/model.rs`.

## Generated cases

`harness::opgen` generates a table schema — a one- or two-column clustered key
over INT (every width, signed or unsigned) and VARCHAR columns, one or two
more columns, up to two secondary indexes (unique or not, sometimes with a
prefix) — and up to 40 operations on it: inserts (sometimes with a NULL in a
NOT NULL column), updates that may change the key, deletes, point reads,
scans with every search mode and direction, commits, rollbacks and savepoints.
Value domains are tiny on purpose, so sequences hit duplicates, missing rows
and empty ranges often.

The runner opens a transaction before the first row operation, compares each
step, checks the model's index invariants after each step, and at the end
commits and compares a full scan of every index.

## Running

```sh
# Model against itself, harness self-tests, scenarios (part of `cargo test`):
cargo test -p harness

# Model against the original C library:
git submodule update --init oracle/innodb-c/embedded_innodb
cargo test -p harness --features c-oracle --test c_oracle

# More cases, or a different maximum shrink effort:
PROPTEST_CASES=5000 cargo test -p harness --features c-oracle --test c_oracle

# Our engine against the model, and the scenarios on our engine:
cargo test -p harness --test differential

# Our engine against the original C library, directly:
cargo test -p harness --features c-oracle --test c_oracle innodb_vs_c_oracle
```

The self-tests run the harness against deliberately broken models
(`Bug::IgnoreUniqueSecondary`, `Bug::RollbackKeepsInserts`,
`Bug::ScanDropsLast`) and assert that the divergence is found and shrunk to a
few operations, so a harness that silently compares nothing fails CI.

CI runs `cargo test` (model, self-tests, scenarios) in the main workflow and
the model-vs-C comparison (512 cases) plus the scenarios against the C library
in the `C oracle` workflow.

## Reading a failure

```text
differential divergence between A=model and B=c-oracle: results differ
schema: test/t(c0 INT8 NOT NULL, c1 VARCHAR(3), PRIMARY KEY PRIMARY(c0), UNIQUE s0(c1(2)))
steps (operations 0..2 of 2 ran; implicit steps are the runner's):
     0. create table test/t                                => ok
     1. begin (implicit)                                   => ok
     2. insert [0, "aa"]                                   => ok
>>   3. get s0=["aaa"]
            A: 1 row(s) [[0, "aa"]]
            B: 0 row(s) []
```

Steps where both engines agree show one result; the failing step (`>>`) shows
both. Decide which side is wrong: if the C library disagrees with the model,
the model (or the `Engine` contract) is wrong; once the model agrees with C, a
difference with `innodb::api` is a bug in our engine. Turn a minimal case worth
keeping into a scenario in `harness/src/scenarios.rs`.

## Scenarios

`harness::scenarios` holds hand-written flows ported from the 1.0.6 test
programs (behaviourally, from `docs/compat/CONFORMANCE.md`; no C code is
copied): `ib_test1` (create, insert, scan, update `c3 = c3 + 100` through a
partial-key cursor walk, delete, rescan), `ib_cursor` search modes, `ib_index`
prefix uniqueness, integer ordering, and rollback with savepoints. They run on
every engine: on the model, on the C library and on `innodb::api`.

`harness/tests/conformance/` ports the logic of every original program this
way (one module per program), including the multithreaded ones, which use
`SharedEngine` to open one connection per worker thread (not on the model, which
has a single connection):

```sh
cargo test -p harness --features c-oracle --test conformance
```

## Locks and waits

`harness/tests/c_oracle_locks.rs` compares what transactions do to each other.
Two or three of them, each on its own thread, run a small random schedule in our
engine and in the C library: locking reads, inserts, updates and deletes at every
isolation level, in a table with a unique secondary index and in a child that
references it. A step goes to one transaction, and has ended when every statement
that still runs waits for a lock. Then both engines must have the same transactions
that wait, the same results (rows, errors, the victim of a deadlock) and the same
lock lists. The C API tells neither who waits nor what is locked, so
`oracle/innodb-oracle-sys/test_locks.c`, which is not part of the original, reads
both from the structures of the C library.

Some differences are intended, for example that we lock the gap after the last row.
The head of the test lists them with their reasons, and `the_known_differences`
shows each one. A schedule ends where the first of them comes up. Everything else
is a failure: the test leaves out the steps that aren't needed, and prints the rest
with the locks of both engines.

```sh
cargo test -p harness --features c-oracle --test c_oracle_locks
# More schedules, from another seed, with one key format:
LOCK_SCHEDULES=5000 LOCK_SEED=100000 INNODB_KEY_FORMAT=typed \
    cargo test -p harness --features c-oracle --test c_oracle_locks locks_and_waits
```

## File round trips with the C library

`harness/tests/c_oracle_roundtrip.rs` hands one set of database files back
and forth between the C library and our engine (`innodb::api`), with our
engine on each buffer pool implementation (`Hash`, `VmCache`). Two tables,
COMPACT and REDUNDANT, have an `INT UNSIGNED` key, a `VARBINARY` with a
prefix secondary index and a `BLOB` (NULL, short, or several pages). Every
step of a chain checks the rows it finds through both indexes with a
consistent read against a model, commits a deterministic round of inserts,
updates and deletes, and may leave the next round open and stop uncleanly:
the C engine is aborted, ours is shut down with
`IB_SHUTDOWN_NO_BUFPOOL_FLUSH`. Our steps also run `btr_validate_index` and
`fsp_validate`.

- C first: C creates the tables and crashes; we recover, write and crash;
  C recovers, writes and shuts down; we check, write and shut down; C
  checks.
- Ours first: we create the database and crash; C recovers, writes and
  crashes; we recover, write and shut down; C checks and writes; we check.

Before our engine stops uncleanly it makes a checkpoint, so that the trx
sys page is on disk: 1.0.6 reads `TRX_SYS_TRX_ID_STORE` at startup from a
copy of the page cached before recovery, so a newer value that is only in
the redo log is ignored and transaction ids are handed out again (this
happens after two quick crashes of the C engine too).

```sh
cargo test -p harness --features c-oracle --test c_oracle_roundtrip -- --nocapture
```

The `Engine` trait has DDL and dictionary operations for these ports
(`define_table` with a `SchemaSpec`, `drop_table`, `truncate_table`,
`create_index`, databases, `list_tables`), with default implementations, so
an engine implements what it supports. What the programs use that the trait
or the model still do not cover is listed in `docs/compat/CONFORMANCE.md` §8.
