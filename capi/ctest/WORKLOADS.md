# YCSB and TPC-C workload drivers

Two end-to-end benchmark drivers exercise the engine the way a real embedder
would: as C programs written against `capi/include/innodb.h` and linked with
`libinnodb` (the `innodb-capi` crate). They live beside the conformance
programs:

| Driver | C source | Runner bin | Shared helpers |
|---|---|---|---|
| YCSB-core | [`c/ycsb.c`](c/ycsb.c) | `src/bin/ycsb.rs` | [`c/workload.h`](c/workload.h) |
| TPC-C (faithful core) | [`c/tpcc.c`](c/tpcc.c) | `src/bin/tpcc.rs` | [`c/workload.h`](c/workload.h) |

`workload.h` provides engine startup/shutdown, a monotonic timer, a PCG32
PRNG and environment-driven tunables; each driver links the generated
`ib_*` symbols through the same path the C smoke test uses.

## Building

```bash
cargo build -p innodb-capi-ctest --bin ycsb --bin tpcc
```

Add `--release` for performance numbers (the sample output below is from debug
builds). The build prints a harmless
`oracle submodule missing` warning — that only affects the original 1.0.6
conformance programs, not these drivers.

## Common configuration (environment)

Both drivers read these:

| Variable | Default | Meaning |
|---|---|---|
| `WL_DATA_DIR` | fresh dir under the temp dir | Where data and log files go. A fresh directory is created per run if unset. |
| `WL_BUFFER_POOL_MB` | 256 | Buffer pool size, MiB. |
| `WL_LOG_FILE_MB` | 64 | Redo log file size, MiB. |
| `WL_FLUSH_LOG_AT_COMMIT` | 1 | `0`/`1`/`2`, as InnoDB. `0` is fastest (no per-commit fsync); `1` is durable. |
| `WL_FLUSH_METHOD` | fsync | The setting `flush_method`, such as `O_DIRECT`. |
| `INNODB_REDO_LOG` | 1 | Set to `0` (or `off`) for **no-WAL mode**: the engine writes no redo log at all. There is no crash recovery, but a coordinated shutdown persists all data and a restart reopens it. Engine-wide (honoured by any `ib_*` embedder), not workload-specific. |
| `INNODB_ROLLBACK_SEGMENTS` | 64 | The number of rollback segments, 1 to 128. Missing ones are created at startup, none is removed. Engine-wide as well. |

In an unoptimised **debug** build with real fsync logging,
absolute throughput is modest; the point is that the full workloads run to
completion against the engine.

## YCSB

```bash
# load 100k rows, then run 100k ops (workload A) across 8 threads
./target/debug/ycsb both --records 100000 --ops 100000 --threads 8 --workload a
# read-only, uniform keys
./target/debug/ycsb both --records 100000 --ops 200000 --workload c --distribution uniform
```

`ycsb [load|run|both] [flags]` (default `both`):

| Flag | Default | Meaning |
|---|---|---|
| `--records N` | 100000 | Rows loaded (`recordcount`). |
| `--ops N` | 100000 | Operations in the run phase (`operationcount`). |
| `--seconds S` | — | Run for this time instead of a number of operations. |
| `--warmup S` | 0 | With `--seconds`: run this long first, without counting. |
| `--threads T` | 4 | Worker threads. |
| `--workload a..f` | a | Operation mix: A 50/50 r/u, B 95/5 r/u, C 100 r, D 95/5 r/insert, E 95/5 scan/insert, F 50/50 read / read-modify-write. |
| `--distribution` | zipfian | `uniform` or `zipfian` (theta 0.99). |
| `--fields F` | 10 | Value columns. |
| `--fieldlen L` | 100 | Bytes per value column (≈1 KB rows at the defaults). |

Table `ycsb/usertable` is a `u64` primary key plus `F` `VARCHAR(L)` fields.
Each operation runs in its own transaction and retries on
`DB_LOCK_WAIT`/`DB_DEADLOCK`.

Observed (debug build, workload A, Zipfian, 8 threads, 40k rows / 100k ops):

```
total ops  : 100000     throughput : 743 ops/sec
op       count   avg(ms)  p99(ms)  share%
read     49834   2.934    15.400   49.8
update   50166   18.464   34.900   50.2
```

## TPC-C (faithful core)

```bash
# full minimum population (W=1) then a 30 s measured run, 4 terminals
WL_FLUSH_LOG_AT_COMMIT=0 WL_BUFFER_POOL_MB=1024 \
  ./target/debug/tpcc --warehouses 1 --threads 4 --duration 30
# fast correctness check at reduced population
TPCC_LOAD_SCALE=0.02 ./target/debug/tpcc --warehouses 1 --threads 4 --duration 8
```

`tpcc [load|run] [flags]` does both if neither is given. `run` needs the
files, the warehouses and the scale of a `load`, and the same `WL_DATA_DIR`.

| Flag / env | Default | Meaning |
|---|---|---|
| `--warehouses W` | 1 | Scale factor (W warehouses). |
| `--threads T` | 4 | Terminal threads. |
| `--duration S` | 30 | Measured run length, seconds (mutually exclusive with `--txns`). |
| `--warmup S` | 0 | With `--duration`: run this long first, without counting. |
| `--check 1` | 0 | After the run, check that the tables fit together: the payments, the numbers of the orders and their lines. |
| `--txns N` | — | Stop after N committed transactions instead of a duration. |
| `TPCC_LOAD_SCALE` (env) | 1.0 | Scales item/stock/customer/order counts for fast iteration; use `1.0` for a faithful population. |

All nine tables (warehouse, district, customer + `CUST_LAST` secondary,
history, new_order, order + `ORDER_CUST` secondary, order_line, item, stock)
are created with composite clustered primary keys. All five transactions
run in the standard 45/43/4/4/4 mix with NURand customer/item/last-name
selection; contended rows (`d_next_o_id`, stock, balances) use locking
reads, and transactions retry on `DB_LOCK_WAIT`/`DB_DEADLOCK`. The report
prints per-type commit counts, `tpmC` (New-Order/min) and `tpmTOTAL`.

Observed (debug build, reduced population `TPCC_LOAD_SCALE=0.02`, W=1, 4
threads, 8 s):

```
New-Order 204  Payment 205  Order-Status 20  Delivery 18  Stock-Level 18
total 465  aborted 0   tpmC 1504.7   tpmTOTAL 3429.8
```

Observed (debug build, **full minimum population** `--warehouses 1`,
`TPCC_LOAD_SCALE=1`: 100k items, 100k stock, 30k customers, 30k orders;
load ≈21 min, then a 30 s run at 4 threads):

```
New-Order 732  Payment 712  Order-Status 57  Delivery 65  Stock-Level 59
total 1625  aborted 0   tpmC 1461.2   tpmTOTAL 3243.8
```

The commit mix (45.0 / 43.8 / 3.5 / 4.0 / 3.6 %) matches the TPC-C
45/43/4/4/4 specification.
