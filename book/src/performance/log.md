# Results log

Newest first. See [Benchmarking](benchmarking.md) for the method and how to
add an entry. All numbers are debug builds; compare entries, not absolutes.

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
