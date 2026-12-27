# Benchmarking

This chapter is a **living performance log**. As features land and the
system improves, we re-run the same workloads and record the numbers in the
[results log](log.md), so the *impact of each change* on performance is
visible over time rather than lost.

The goal is not an absolute score but a consistent, reproducible method so that two
entries can be compared and a feature's effect attributed.

## Workloads

Two end-to-end workload drivers exercise the engine through the C ABI
(`libinnodb`), described in [`capi/ctest/WORKLOADS.md`](https://github.com/inno-rs/embedded_innodb/blob/main/capi/ctest/WORKLOADS.md):

- **YCSB-core** (`capi/ctest/c/ycsb.c`) — a key-value table with the six
  core operations and the standard workloads A–F, uniform or Zipfian keys.
- **TPC-C, faithful core** (`capi/ctest/c/tpcc.c`) — the nine TPC-C tables,
  all five transactions in the 45/43/4/4/4 mix, reporting tpmC.

Build and run them with:

```sh
cargo build -p innodb-capi-ctest --bin ycsb --bin tpcc
./target/debug/ycsb both --records 100000 --ops 100000 --threads 8 --workload a
./target/debug/tpcc --warehouses 1 --threads 4 --duration 30
```

## All of it in one round

`benches/round.py` runs the comparisons and sweeps of
[issue #341](https://github.com/inno-rs/embedded_innodb/issues/341) one after
the other, for some hours on a machine that has nothing else to do:

```sh
python3 benches/round.py --disk DIR --plan   # what would run, and how long
python3 benches/round.py --disk DIR
```

`DIR` is on a real disk and is only used where `fsync` matters: for longer
files, recovery after a crash and some of the scans. Everything else is in
`/dev/shm`, or in the directory given with `--data`. The script first builds
all commits that it compares. Then it repeats and alternates the runs, and
writes the tables to `target/bench-round/report.md`. The results of all runs are
beside it, one file for each step. The step `tables`, which creates many
tablespaces, only runs if `--steps` names it.

The step `scan` measures how many MB/s one thread scans. It limits the memory of
the process and the bandwidth of the disk with a cgroup of `systemd-run --user`.
A user may set the second limit only if the controller `io` is delegated to
`user@.service`. The report names a limit that wasn't in force.

The step `ahead` compares the ways of reading ahead for scans: `off`, `linear` and
`tree`, and `linear before`, an older version that found no free frame for it in a
full pool. It scans a table whose leaves are in order in the file, and one that was
filled in random order. The scans go forwards and backwards, are long or only 10 to
1,000 rows, and run alone or beside reads of another table, with both I/O backends
and with and without `O_DIRECT`. The report has the pages read ahead, and those that
left the pool without having been used.

Before each run, the script waits until other programs leave the machine alone.
`--no-wait` switches that off, and `--tiny` tries every step once with very little
data. Both are for testing the script, and their numbers mean nothing.

If others need the machine as well, it can be divided. `--cpus 0-23,32-55` keeps
the script and all its programs on these CPUs, and only other programs on them
count as a disturbance. Take whole cores, and all that share an L3 cache; the
others have to be kept away with `taskset`, or with a cgroup if the controller
`cpuset` is delegated. The bandwidth of the memory is still shared. `--threads
1-24` leaves out the runs with more threads than these cores have.

The comparison of `ib_perf1` with 1.0.6 needs the sources of the original
library: `git submodule update --init oracle/innodb-c/embedded_innodb`.

## Method

- **Build profile.** State it in the entry. The engine and the drivers build
  with `--release`; the baseline entry predates that and is from a debug
  build. Compare only entries with the same profile.
- **No-WAL isolation for write workloads.** To measure engine concurrency
  rather than disk-fsync latency, write-heavy sweeps are run with
  `INNODB_REDO_LOG=0` ([no-WAL mode](../architecture/srv.md#no-wal-mode)).
  Read-only workloads are unaffected by this setting.
- **Runs side by side, each on its own cores.** Pin with `taskset` inside a
  cgroup that limits the memory, and give each run whole L3 groups:

  ```sh
  systemd-run --user --scope -p MemoryMax=4G taskset -c 8-15,40-47 ./target/release/ycsb ...
  ```

  Don't rely on `-p AllowedCPUs=<set>`. Without root, the `cpuset` controller is
  often not delegated, and systemd then ignores the setting without a word.
  Check `Cpus_allowed_list` in `/proc/self/status` from inside. When comparing
  variants, let them take turns on the sets of cores.
- **Thread scaling.** A thread sweep (1, 2, 4, …, 64) gives each point as many
  cores as it has threads. Points that fit (1+2+4+8+16+32 = 63 cores) run in parallel on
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

The charts in the book's chapter on [benchmarks](https://github.com/inno-rs/embedded_innodb/tree/main/book/chapters/benchmarks.html)
read their numbers from `book/chapters/js/results`, one file for each benchmark. If an
entry replaces one that a chart shows, change that file and the text around the chart.

Keep the config identical between entries you want to compare; change one
variable at a time.
