# Benchmarking

This page says how to run the benchmarks, and how to write down a result. What the results
mean is in the chapters, from [Benchmarks](../benchmarks.html) on. All numbers are in the
[results log](log.md), one entry for each round, and old entries stay as they were.

The goal is not an absolute score but a consistent, reproducible method so that two
entries can be compared and a feature's effect attributed.

## Workloads

Two end-to-end workload drivers exercise the engine through the C ABI
(`libinnodb`), described in [`capi/ctest/WORKLOADS.md`](https://github.com/inno-rs/inno-rs/blob/main/capi/ctest/WORKLOADS.md):

- **YCSB-core** (`capi/ctest/c/ycsb.c`) — a key-value table with the six
  core operations and the standard workloads A–F, uniform or Zipfian keys.
- **TPC-C, faithful core** (`capi/ctest/c/tpcc.c`) — the nine TPC-C tables,
  all five transactions in the 45/43/4/4/4 mix, reporting tpmC. Up to
  28 December 2026, Order-Status, Delivery and Stock-Level never found the lines
  of an order, so the older numbers were measured with too little work. Don't
  compare newer ones with them.

Build and run them with:

```sh
cargo build -p innodb-capi-ctest --bin ycsb --bin tpcc
./target/debug/ycsb both --records 100000 --ops 100000 --threads 8 --workload a
./target/debug/tpcc --warehouses 1 --threads 4 --duration 30
```

## All of it in one round

`benches/round.py` runs the comparisons and sweeps of
[issue #341](https://github.com/inno-rs/inno-rs/issues/341) one after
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

The step `core` also runs only if `--steps` names it. It compares three versions: this
engine before the synchronous core (41e33249), this engine now, and InnoDB 1.0.6 with its
atomics and its hash index. The last two are also built with a profile of typical work. They run
YCSB A to F with 1 to 64 threads, TPC-C and `ib_perf1`. All libraries are built in the same
directory, because its name can change the order of the code and so the speed. After
each run of TPC-C, the driver checks that the tables fit together. A complete step takes
hours, so it can run in parts:

```sh
python3 benches/round.py --steps core --build                # needs no quiet machine
python3 benches/round.py --steps core --go-on --minutes 120  # again until it is complete
```

Five more steps are for single pages of the book, and also only run if `--steps` names them.
`readers` runs YCSB C with the versions before and after readers got rid of the shared lock. `past`
scans rows as they were before 25 changes, and opens a view after many commits. `history` counts
the undo logs that wait for purge while threads update rows. `builds` compares `--release` with
`release-lto`, and 1.0.6 with and without its hash index, with single searches
(`benches/search.c`) and `ib_perf1`. `pools` runs YCSB with the three kinds of buffer pool.

Every result is written at once. `--go-on` keeps the points that all versions have run in a
round, and runs the rest. With a larger `--rounds`, it adds rounds.

The step `scan` measures how many MB/s one thread scans. It limits the memory of
the process and the bandwidth of the disk with a cgroup of `systemd-run --user`.
A user may set the second limit only if the controller `io` is delegated to
`user@.service`. The report names a limit that wasn't in force.

The step `ahead` compares the ways of reading ahead for scans: `off`, `linear` and
`tree`. For the main cases it adds `linear before`, an older version that found no free
frame for it in a full pool. One thread scans a table whose leaves are in order in the
file, and one that was filled in random order, forwards and backwards, with a pool of
20 or 100 MB. Other cases are a secondary index, 8 threads that each update 100 rows per second,
short scans that end after about 5 leaves, and a table in memory. Both I/O backends run,
and the main case also with `O_DIRECT`. The report has the pages read ahead, and those
that left the pool without having been used.

The step `writes` measures inserts once the log is nearly full, so that changed pages
have to be written: the rows per second, and the slowest inserts. The step `threads`
runs YCSB C and A with 1 to 64 threads. Both compare two commits, which stand at the top
of the script.

The step `keys` compares the page formats `plain`, `prefix` and `truncated`: the pages
of an index, point reads, scans and inserts, with one thread. The keys are URLs and
UUIDs that begin with the time, as primary key and in a secondary index, and `BIGINT`.
Rows arrive in random order, and for UUIDs and `BIGINT` also in the order of their keys.

The step `io` compares the I/O backends `std` and `io_uring`, each with `fsync` and
with `O_DIRECT`: reads that miss the pool, commits with a sync, both together,
flushing many changed pages, YCSB A and TPC-C with a small and a large pool, and
recovery. Every case also has the CPU time for each operation. The base case has 8
threads, and each other case changes one thing. The programs print the backend that
really runs, and a run fails if the engine has fallen back to `std`.

Before each run, the script waits until other programs leave the machine alone. If
the run uses the disk, it also waits until the [disk is calm](#the-two-states-of-an-ssd),
and repeats the run if the disk became slow. `--no-wait` switches both off, and `--tiny` tries every step once with very little
data. Both are for testing the script, and their numbers mean nothing.

If others need the machine as well, it can be divided. `--cpus 0-23,32-55` keeps
the script and all its programs on these CPUs, and only other programs on them
count as a disturbance. Take whole cores, and all that share an L3 cache; the
others have to be kept away with `taskset`, or with a cgroup if the controller
`cpuset` is delegated. The bandwidth of the memory is still shared. `--threads
1-24` leaves out the runs with more threads than these cores have.

The comparison of `ib_perf1` with 1.0.6 needs the sources of the original
library: `git submodule update --init oracle/innodb-c/embedded_innodb`.

`benches/large_data.py` compares both engines on a disk, with tables of ten times the
buffer pool: scans of a table that was filled in the order of its keys or in random
order, whole rows by a secondary index, single reads, inserts, and a mix of reads and
updates. The same C program, `capi/ctest/c/large_data.c`, is linked against each library.
Both have the same pool, log and durability, and `O_DIRECT` keeps the page cache out of
it. For 1.0.6 the script first tries several settings, and takes the best if it is at least
3 % faster than the defaults. This engine then has the same `io_capacity` and numbers of
I/O threads, and otherwise its defaults. The report names the settings. Both engines must
find the same rows with the same checksums. A run that fails, takes too long or finds
other rows is noted in the report, and the script goes on. The step `compare` adds rows,
so it can run only once on the same files.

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
- **Two versions are two programs.** The place of the code in memory alone can change
  the speed by [about 5 %](log.md#2026-12-31--how-exact-a-comparison-of-two-programs-is-901),
  and it is the same in every round. So more rounds don't help, and a smaller difference
  says little about a change. Count instructions and cache misses for small changes, and
  measure the time of several changes together. Build all versions in the same folder,
  because its path can change the order of the code. `setarch -R` switches the random
  addresses off and makes the runs steadier, but it doesn't change this limit.
- **Checking a larger claim.** The 5 % were measured with `ib_perf1` and one thread.
  Before you claim a gain in time for another workload, measure how much the order of
  the code does there:

  1. Build the library of each version once, and link the benchmark with it in a few
     orders. This takes a second for each, because nothing is compiled again:

     ```sh
     cargo rustc --profile release-lto -p innodb-capi --crate-type staticlib
     gcc -fuse-ld=lld '-Wl,--shuffle-sections=.text._*=SEED' \
         bench.o target/release-lto/libinnodb.a -lz -lpthread -lm -ldl -lrt -o bench-SEED
     ```

     Each `SEED` above 0 gives another order of the functions. The pattern leaves out
     those that the compiler has marked as rare, which stay together.
     If `lld` isn't installed, Rust has one: add
     `-B$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld`.
  2. Measure all programs of both versions in one round, in random order. Six orders of
     each version are a good start.
  3. Compare the medians of the orders. The change is faster if nearly all orders of the
     new version are faster than nearly all orders of the old one. If the two groups
     overlap a lot, the result is open.

  Shuffled programs are slower than normal ones, by 7 to 10 % for inserts. So compare
  them only with each other, and take the absolute numbers from the normal programs.
- **Hardware.** Record the machine (core count, etc.) in each log entry.

## The two states of an SSD

The SSD of our machine has two states, and a comparison of runs on it means nothing
unless all of them had the same one:

| | Calm | Slow |
|---|---|---|
| Flush | 0.4 to 0.6 ms | 1 to 13 ms |
| Small write that waits for a flush | 0.6 ms | 1.6 to 20 ms |
| Random writes of 16 KB, 8 at a time | about 1,800 MB/s | 270 to 600 MB/s |

A burst of writes makes it slow. A few GB can be enough, and copying the files for a
run right before it often is. The slow state mostly lasts for about ten seconds, but
sometimes for minutes. This once looked like a backend that was slower than the other:
only its runs had come right after a copy.

So look at the disk before, during and after each run. The kernel has the numbers in
`/sys/block/DEVICE/stat`: the 16th is the number of flushes, and the 17th is the time
they took in ms. Divide the differences between two moments.

- Judge by the time of a **flush**. In the calm state it stays below 0.6 ms, even
  beside 64 random reads at a time or 1,800 MB/s of writes. An exception are 64
  random writes at a time: beside them a flush took 1.7 ms and more from the start,
  and 0.5 ms again as soon as they had ended.
- Don't judge by the time of a write. If a program writes 100 MB at once, most of them
  wait in the queue, and the average is 10 ms and more on a calm disk.
- An idle disk has no numbers. Write a few pages, each with an `fdatasync`.
- After copying files, wait until the disk is calm again.
- Repeat a run during which the disk was slow, and say in the entry how many there
  were. If the disk is slow in every attempt of one variant, its own writes may be the
  reason, and that is a result as well.

`benches/round.py` does all this for each run with files in `--disk`. A flush of more
than 0.8 ms is slow for it, which `--calm-disk` changes for other disks. It repeats a
run if the disk was slow in more than a tenth of the seconds, at most three times. If
the run had hardly any flushes, the state right after it decides. If all attempts were
slow, the best one counts, and the report says so. The state is also beside each
result, as `disk` in the files with the results.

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

The charts of the chapters read their numbers from `book/chapters/js/results`, one file for
each benchmark. If an entry replaces one that a chart shows, change that file, with its `date`,
its `version` (the commit, or `"PR 284"` for a pull request) and its `log`. The line below the
answer and the ones below the charts follow by themselves. Then read the text of the page: the
answer in its second paragraph, the numbers in between, and "Since then" under "How it was
measured", which tells what has changed in the engine after the measurement.

Keep the config identical between entries you want to compare; change one
variable at a time.
