# Results log

Newest first. See [Benchmarking](benchmarking.md) for the method and how to
add an entry. Compare entries with the same build profile, not absolutes.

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
  the transaction path limits YCSB long before the pool does.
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
