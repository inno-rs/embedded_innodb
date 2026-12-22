# Benchmarking

This chapter is a **living performance log**. As features land and the
system improves, we re-run the same workloads and record the numbers in the
[results log](log.md), so the *impact of each change* on performance is
visible over time rather than lost.

The goal is not an absolute score — the engine is still built in debug (see
the caveat below) — but a consistent, reproducible method so that two
entries can be compared and a feature's effect attributed.

## Workloads

Two end-to-end workload drivers exercise the engine through the C ABI
(`libinnodb`), described in [`capi/ctest/WORKLOADS.md`](https://github.com/inno-rs/embedded_innodb/blob/main/capi/ctest/WORKLOADS.md):

- **YCSB-core** (`capi/ctest/c/ycsb.c`) — a key-value table with the six
  core operations and the standard workloads A–F, uniform or Zipfian keys.
- **TPC-C, faithful core** (`capi/ctest/c/tpcc.c`) — the nine TPC-C tables,
  all five transactions in the 45/43/4/4/4 mix, reporting tpmC.

Build and run them with:

```bash
cargo build -p innodb-capi-ctest --bin ycsb --bin tpcc
./target/debug/ycsb both --records 100000 --ops 100000 --threads 8 --workload a
./target/debug/tpcc --warehouses 1 --threads 4 --duration 30
```

## Method

- **Debug build.** Release does not compile in this repository (library
  code uses debug-only helpers), so all numbers are from `--dev` builds with
  real fsync logging. Absolute throughput is therefore modest; only
  *relative* comparisons between entries are meaningful.
- **No-WAL isolation for write workloads.** To measure engine concurrency
  rather than disk-fsync latency, write-heavy sweeps are run with
  `INNODB_REDO_LOG=0` ([no-WAL mode](../architecture/srv.md#no-wal-mode)).
  Read-only workloads are unaffected by this setting.
- **Thread scaling under cgroup cpusets.** A thread sweep (1, 2, 4, …, 64)
  pins each point to a cgroup `cpuset` sized to its thread count, using
  `systemd-run --user --scope -p AllowedCPUs=<set>` (real cgroup v2, no root
  needed). Points that fit (1+2+4+8+16+32 = 63 cores) run in parallel on
  disjoint core sets; 64 runs alone. The dataset is loaded once and copied
  per point so runs are independent. Operation counts are scaled so each
  point runs long enough to be stable.
  - Caveat: parallel points share memory bandwidth, so a fully-isolated
    (sequential) sweep is slightly smoother. When the bottleneck is
    serialization rather than a shared resource, the parallel packing does
    not distort the curve (the 64-thread point, run alone, confirms this).
- **Hardware.** Record the machine (core count, etc.) in each log entry.

## Recording an entry

Each time a feature lands or the system changes meaningfully, add an entry
to the [results log](log.md) with:

1. **Date and commit** (so the entry is reproducible).
2. **What changed** since the previous entry (the feature under test).
3. **Config** — workload, scale, thread counts, `INNODB_*` / `WL_*` env, and
   the method notes above.
4. **Numbers** — the throughput/latency table.
5. **Delta** — how the numbers moved versus the previous comparable entry,
   and the likely reason.

Keep the config identical between entries you want to compare; change one
variable at a time.
