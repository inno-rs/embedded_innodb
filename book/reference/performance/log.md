# Results log

Newest first. See [Benchmarking](benchmarking.md) for the method and how to
add an entry. Compare entries with the same build profile, not absolutes.

---

## 2026-12-23 — Normalised keys against typed keys

**What changed:** new indexes store
[normalised keys](../architecture/normalized-keys.md), which are compared with
one `memcmp`.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux.
**Build:** `--release` with `lto = "fat"` and `codegen-units = 1`, for all three
versions. The thread that the C API starts for every call is switched off,
because it would take most of the time of a read.
**Method:** YCSB with 15 million rows of 1 KB (17 GB of files on `tmpfs`), an
`INT` key, a 22 GiB buffer pool that was filled by a full scan first, and
`WL_FLUSH_LOG_AT_COMMIT=0`. One client thread. The three versions run at the
same time, each with all its threads on one core, in a group of cores with an L3
cache of its own. They change places every round.

Operations per second, median of 9 rounds of about 4 s. The differences are
medians of the differences within a round:

| Workload | Before | New code, typed keys | New code, normalised keys | Normalised to before | Range |
|---|---:|---:|---:|---:|---:|
| C (reads), Zipfian | 38 613 | 38 186 | 40 854 | **+6.0 %** | +4.1 to +10.6 % |
| C (reads), uniform | 35 354 | 35 190 | 37 722 | **+7.2 %** | +4.9 to +16.7 % |
| B (95 % reads) | 33 065 | 33 019 | 34 495 | **+4.3 %** | +3.0 to +8.2 % |
| D (reads of new rows) | 35 103 | 36 570 | 38 801 | **+5.9 %** | +2.6 to +11.2 % |
| A (reads, updates) | 15 096 | 14 922 | 15 187 | +0.7 % | −0.5 to +1.7 % |
| F (read, then update) | 15 461 | 15 168 | 15 315 | +0.3 % | −1.2 to +5.9 % |
| E (scans) | 4 029 | 3 943 | 3 956 | −1.2 % | −5.5 to +0.9 % |

Observations:

- **Reads gain 4 to 7 %.** Only the search in a page gets faster. In a benchmark
  of its own, a search takes about a third of the time it took (257 ns against
  704 for an `INT` key). With 20 000 rows, a read takes 9.6 % fewer instructions.
- **Updates gain next to nothing**, as most of their work is elsewhere.
- **Scans may lose a little.** They search once and then read about 50 rows, and
  getting a value out of a row takes slightly more work than before: 2.5 % more
  instructions per scan. With 200 000 rows, scans were 2 % slower.
- **Small tables gain less.** With 200 000 rows, reads were about 2 % faster. The
  tree is lower, so there is less to search.
- An `INT` key is the simplest case. Keys of text or of several columns are not
  in YCSB. In the benchmark of the search alone, a key of three columns went from
  942 to 284 ns.

---

## 2026-12-23 — Array translation against the hash table and vmcache

**What changed:** a third pool,
[`ArrayPool`](../architecture/buf-design.md#arraypool-as-implemented), finds a
page through an array per tablespace.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux.
**Build:** `--release`. All pools use the LRU list.
**Method:** YCSB with 200 000 rows of 1 KB, Zipfian keys, data files on
`tmpfs`, `WL_FLUSH_LOG_AT_COMMIT=0`. The three pools run at the same time, each
pinned to 8 cores (16 hardware threads) with L3 caches of their own, in a
cgroup limited to 4 GiB. Each run starts from a fresh copy of the data. The
pools take turns on the sets of cores. Runs of a pool alone gave the same
results within 3 %.

### YCSB as it is

Operations per second with 8 threads, median of 3:

| Workload | 1 GiB pool: hash | vmcache | array | array to hash | 32 MiB pool: hash | vmcache | array | array to hash |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| A (reads, updates) | 3 340 | 3 313 | 3 390 | +1.5 % | 3 350 | 3 288 | 3 341 | −0.3 % |
| B (95 % reads) | 4 041 | 3 967 | 4 034 | −0.2 % | 4 032 | 3 938 | 4 009 | −0.6 % |
| C (reads) | 4 156 | 4 067 | 4 120 | −0.9 % | 4 120 | 4 035 | 4 122 | 0.0 % |
| D (latest rows) | 4 133 | 4 057 | 4 143 | +0.2 % | 4 134 | 3 982 | 4 099 | −0.8 % |
| E (scans) | 209 | 206 | 207 | −1.0 % | 206 | 207 | 208 | +1.0 % |
| F (read, change) | 3 336 | 3 296 | 3 350 | +0.4 % | 3 352 | 3 257 | 3 328 | −0.7 % |

The pools can't be told apart, because this measures something else: **the C
API starts an operating-system thread for every call** that enters the engine
(`block_on` in `capi/abi/src/state.rs`), to have a large stack. A read makes
five such calls. With one thread it takes 0.62 ms, and 0.03 ms without the
threads.

### YCSB without the thread per call

The same driver, but with calls running on the caller's thread. This is a
one-line change made **only for this measurement**; it is not in the code.
Operations per second, median of 6.

All data in memory (1 GiB pool):

| Workload | 1 thread: hash | vmcache | array | array to hash | 8 threads: hash | vmcache | array | array to hash |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| A (reads, updates) | 20 622 | 20 317 | 20 348 | −1.3 % | 33 235 | 33 396 | 33 564 | +1.0 % |
| B (95 % reads) | 34 126 | 32 500 | 34 290 | +0.5 % | 186 882 | 182 308 | 190 720 | +2.1 % |
| C (reads) | 36 087 | 34 292 | 36 380 | +0.8 % | 210 513 | 194 370 | 210 704 | +0.1 % |
| D (latest rows) | 32 983 | 32 800 | 33 470 | +1.5 % | 168 156 | 160 046 | 170 288 | +1.3 % |
| E (scans) | 2 928 | 2 964 | 2 988 | +2.0 % | 15 752 | 16 280 | 16 592 | +5.3 % |
| F (read, change) | 20 096 | 19 724 | 20 748 | +3.2 % | 33 146 | 33 370 | 33 564 | +1.3 % |

More data than memory (32 MiB pool):

| Workload | 1 thread: hash | vmcache | array | array to hash | 8 threads: hash | vmcache | array | array to hash |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| A (reads, updates) | 11 594 | 10 993 | 11 728 | +1.2 % | 28 034 | 29 080 | 28 022 | 0.0 % |
| B (95 % reads) | 22 194 | 20 160 | 21 757 | −2.0 % | 89 582 | 84 798 | 90 530 | +1.1 % |
| C (reads) | 22 908 | 20 140 | 22 360 | −2.4 % | 108 662 | 94 348 | 109 858 | +1.1 % |
| D (latest rows) | 21 666 | 19 564 | 22 544 | +4.1 % | 88 963 | 78 826 | 89 868 | +1.0 % |
| E (scans) | 2 599 | 2 549 | 2 644 | +1.7 % | 12 940 | 12 284 | 13 130 | +1.5 % |
| F (read, change) | 11 932 | 10 971 | 11 776 | −1.3 % | 28 411 | 29 016 | 29 084 | +2.4 % |

### The pools alone

Million page accesses per second, median of 5 rounds
(`cargo bench --bench eviction`), up to 32 threads on 32 cores:

| Threads | Hits: hash | vmcache | array | Misses: hash | vmcache | array |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 3.90 | 5.46 | 4.85 | 0.13 | 0.09 | 0.13 |
| 4 | 12.46 | 16.45 | 16.37 | 0.43 | 0.25 | 0.42 |
| 8 | 13.25 | 19.07 | 18.94 | 0.68 | 0.39 | 0.66 |
| 16 | 16.60 | 18.67 | 18.84 | 0.61 | 0.46 | 0.62 |
| 32 | 17.69 | 19.38 | 19.66 | 0.34 | 0.40 | 0.40 |

Observations:

- **The array has the good side of both.** It serves hits about as fast as
  vmcache from 4 threads on (1.4 times the hash table at 8), and misses as fast
  as the hash table.
- **In YCSB it is on average 1 % ahead of the hash table**, which for most
  workloads is within the spread of the runs. The clearest gain is on scans
  with 8 threads and the data in memory, 5 %. A lookup is a small part of an
  operation.
- **vmcache falls behind when pages are evicted**: 13 % on reads with 8
  threads, 12 % with one.
- **The thread per call costs far more than any pool can gain**: without it,
  workload C went from 4 156 to 210 513 operations per second (hash table, 8
  threads). It explains the plateau near 4 000 in the entries below, which
  they put down to transactions and the kernel mutex.

---

## 2026-12-22 — Eviction: midpoint LRU against the clock

**What changed:** the replacement policy became a part of its own
([`Evictor`](../architecture/buf-design.md#a-pool-is-put-together-from-parts)),
so both policies run in both pools and only one thing varies at a time.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux.
**Build:** `--release`.
**Reproduce:** `cargo bench --bench eviction`.

### Hit rate

Share of accesses served from a pool of 4096 pages (64 MiB), one task, fixed
trace, `lru_old_blocks_pct` 37:

| Access pattern | hash + LRU | hash + clock | vmcache + LRU | vmcache + clock |
|---|---:|---:|---:|---:|
| Zipfian, data = 2x pool | 89.1 % | 88.8 % | 89.0 % | 88.7 % |
| Zipfian, data = 4x pool | 79.9 % | 79.3 % | 79.8 % | 79.2 % |
| Zipfian, data = 10x pool | 70.2 % | 69.4 % | 70.1 % | 69.3 % |
| Popular pages change over time | 78.4 % | 78.0 % | 78.3 % | 77.9 % |
| Uniform, data = 2x pool | 49.9 % | 50.0 % | 49.5 % | 49.5 % |
| Cycle over 1.25x pool | 0.0 % | 0.0 % | 0.0 % | 0.0 % |
| Zipfian 2x, interrupted by scans | 63.6 % | 63.6 % | 63.6 % | 63.6 % |
| The same, `lru_block_access_recency` = 1 s | 72.0 % | 66.7 % | 72.0 % | 66.4 % |

### Throughput

Million page accesses per second, median of 5 rounds. *Hits*: every page is
resident. *Misses*: Zipfian over 4x the pool, with the file in the OS page
cache, so this is the pool's own cost without a device.

| Threads | Hits: hash + LRU | hash + clock | vmcache + LRU | vmcache + clock | Misses: hash + LRU | hash + clock | vmcache + LRU | vmcache + clock |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 4.19 | 4.22 | 5.80 | 5.90 | 0.13 | 0.13 | 0.08 | 0.08 |
| 4 | 13.02 | 13.00 | 18.87 | 18.59 | 0.41 | 0.41 | 0.24 | 0.24 |
| 8 | 12.65 | 12.72 | 15.95 | 15.28 | 0.67 | 0.71 | 0.43 | 0.44 |
| 16 | 17.02 | 16.77 | 18.87 | 18.85 | 0.63 | 0.61 | 0.46 | 0.45 |
| 32 | 18.08 | 17.87 | 19.70 | 19.47 | **0.36** | **0.59** | 0.40 | 0.39 |

YCSB, 200 000 rows (355 MB on disk), 32 MiB pool, 16 threads,
`WL_FLUSH_LOG_AT_COMMIT=0`, operations per second, median of 3:

| Workload | hash + LRU | hash + clock | vmcache + LRU | vmcache + clock |
|---|---:|---:|---:|---:|
| A (50 % reads, 50 % updates) | 3 226 | 3 180 | 3 132 | 3 171 |
| C (reads) | 3 944 | 3 954 | 3 881 | 3 900 |
| E (scans) | 200 | 198 | 198 | 199 |

Observations:

- **LRU keeps slightly better pages**: 0.3 to 0.8 points on Zipfian accesses,
  and 5 points when scans interrupt the working set and the recency setting
  protects it. Without that setting neither policy resists scans.
- **Hits cost the same.** LRU moves a page only when it has become too old, so
  its mutex is rarely taken.
- **The clock scales further on misses** in the hash pool: at 32 threads LRU
  falls to 0.36 M/s and the clock stays at 0.59. Evicting in batches of 4 to
  64 lifts LRU to about 0.46, so tasks that go for the same last page of the
  list are part of the reason.
- **In the whole engine the policy makes no difference** (all within 4 %):
  YCSB is limited long before the pool is. (Later found: by a thread that the
  C API starts for every call, see the entry above.)
- **A defect found on the way:** with no dirty pages in the pool, LRU used to
  walk its whole list to evict one page. That made it 7 to 8 times slower than
  the clock on misses from 8 threads on (0.09 against 0.69 M/s at 8). It now
  stops at the first clean victims.

---

## 2026-12-22 — Baseline: workload drivers + no-WAL mode

**Commit:** first benchmarkable point, after the YCSB/TPC-C drivers
(`capi/ctest`) and the no-WAL mode landed.
**Machine:** 64 logical cores.
**Build:** `--dev` (debug). YCSB sweeps use `INNODB_REDO_LOG=0`; each point
pinned to a cgroup `cpuset` of its thread count (1–32 in parallel, 64 alone);
50 000 rows loaded once (~430 rows/s); ops scaled per thread.

> **Corrections, 2026-12-23.** `AllowedCPUs` has no effect in a user session
> without the `cpuset` controller, which is the case on this machine, so these
> runs were most likely not pinned. And the plateau is better explained by the
> thread that the C API starts for every call than by transactions or the kernel
> mutex.

### YCSB suite — throughput (ops/sec) vs threads

| Threads | A 50r/50u | B 95r/5u | C 100r | D 95r/5ins | E 95scan/5ins | F 50r/50rmw |
|---:|---:|---:|---:|---:|---:|---:|
| 1  | 274 | 520   | 585   | 532   | 25  | 272 |
| 2  | 458 | 917   | 1 027 | 933   | 44  | 462 |
| 4  | 632 | 1 494 | 1 630 | 1 457 | 70  | 636 |
| 8  | 687 | 1 894 | 2 015 | 1 915 | 95  | 644 |
| 16 | 633 | 1 830 | 1 953 | 1 804 | 93  | 690 |
| 32 | 638 | 1 756 | 1 824 | 1 734 | 87  | 681 |
| 64 | 706 | 2 203 | 2 266 | 2 199 | 107 | 715 |

Observations:

- **Read-dominated (B/C/D)** scale near-linearly to ~4 threads, then flatten
  to ~2 000 ops/s by 8 threads. Latency grows roughly linearly past the
  knee — the signature of a **serialization bottleneck**, not a core or
  bandwidth limit (the 64-thread point, run alone, barely exceeds the
  8-thread point). The likely cause is **per-operation transactions**: each
  op opens and commits a transaction, and the read-view / trx-system path
  serializes on the kernel mutex.
- **Write-heavy (A, F)** plateau much lower (~650–710 ops/s): writes hit a
  harder serial section (B-tree modify + undo + the per-op transaction
  path), even with no-WAL.
- **E** is low in ops/s because each scan op touches ~50 rows (~5 000
  row-reads/s at peak).
- The dip at 16/32 then rise at 64 is a method artifact (parallel points
  share memory bandwidth; 64 runs alone).

### TPC-C — faithful core, full W=1 population

W=1 (100 000 items, 100 000 stock, 30 000 customers, 30 000 orders), 30 s
run, 4 terminals:

| Metric | Value |
|---|---|
| Total commits (0 aborts) | 1 625 |
| Commit mix | 45.0 / 43.8 / 3.5 / 4.0 / 3.6 % (spec 45/43/4/4/4) |
| tpmC (New-Order/min) | 1 461 |
| tpmTOTAL | 3 244 |

### Baseline takeaway for future work

The clear target this baseline exposes is the **per-operation transaction /
read-view serialization**. Candidate improvements to measure against this
entry: batching, reducing kernel-mutex contention on read-view open, an
io_uring I/O backend, and the LSN-keyed MVCC trim's effect on workloads with
long-lived readers (bounded history growth).

---

<!-- Add newer entries above this line. -->
