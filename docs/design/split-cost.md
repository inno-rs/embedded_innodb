# What page splits cost today

**This is the state of 23 December 2026,** before the changes that it led to. "Today" and "as it is" mean the engine of `0a75d40`. Since then:

- The engine creates 64 rollback segments ([#339](https://github.com/inno-rs/inno-rs/issues/339)), so the mutex that is the limit here no longer is.
- The [split in steps](blink-split.md) is built. It is the default for tables in the prefix format.
- Both were measured in the [round of benchmarks of #341](../../book/reference/performance/log.md#2026-12-25--the-round-of-benchmarks-of-341).

Step 4 of [#308](https://github.com/inno-rs/inno-rs/issues/308): is a
B-link tree, which splits a page with one page latch at a time, worth building?

**Not yet.** Today all transactions share one rollback segment, and its mutex
limits inserts to about 15 000 to 20 000 per second, however many threads there
are. Behind that limit, splits cost random inserts nothing that we can measure.
Inserts of 1 KB rows in rising key order do lose with many threads (10 500 per
second with 32), and splits are part of the reason.

Once there are more rollback segments, splits become the largest bottleneck for
inserts of 1 KB rows. For small rows in random order and for a mix with 95 %
reads, they stay unimportant.

## Method

- **Machine:** Threadripper 3970X (32 cores, 64 threads), Linux, 2026-12-23.
  Runs are pinned to CPUs 0 to 31, one hardware thread of each core.
- **Other load:** other programs were building and testing. They used 13 CPUs in
  the median of the runs (2 to 29). A run starts when they use fewer than 22,
  and is repeated if they used more than 33 meanwhile (4 runs were).
- **Build:** `cargo bench` profile (release), engine as of `0a75d40`. The benchmark was
  moved to a later version afterwards, where it was only checked that it runs.
- **Data:** data and log on `tmpfs`, 3 GiB buffer pool that holds everything,
  `flush_log_at_trx_commit = 0`. 200 MB of 1 KB rows or 1 million rows of 50 B
  are loaded first, with a `BIGINT` key. By calculation, the
  shared tree has three levels.
- **Operations:** through the Rust API, so without the thread that the C API
  starts for each call. Each operation is a transaction, as in YCSB.
- **Runs:** 0.5 s for each point, 5 rounds in random order. Tables show the median
  and, in brackets, the range. Everything took 22 minutes of measuring.
- **Counters** of waits are a patch (`benches/split_cost/counters.patch`) that is
  only applied to a copy of the source. They belong to a thread, and the clock is
  read only when a lock isn't free at once.

**64 rollback segments:** half of the runs add 64 rollback segments to the system
tablespace before the start. The file format allows 256 and the engine already
uses all it finds, but only ever creates one. This shows what comes after the first
bottleneck, without changing the engine.

(Since then the engine creates 64 itself, see #339. The benchmark now sets the number with
`INNODB_ROLLBACK_SEGMENTS`, and 64 includes the system one, which is not used.)

Repeat it with `python3 benches/split_cost/run.py`. It prints more than is shown
here. With `--compare split`, it compares the old split with the
[split in steps](blink-split.md) instead, and also measures deletes, whose pages
purge merges.

## Throughput

Thousand operations per second, all threads on one table.

One rollback segment, **the engine as it is**:

| Workload | 1 thread | 2 | 4 | 8 | 16 | 32 |
|---|---:|---:|---:|---:|---:|---:|
| random, 50 B | 22.0 (21.8 to 29.9) | 15.6 (15.5 to 16.2) | 17.3 (16.0 to 18.4) | 18.6 (14.4 to 19.1) | 17.5 (17.0 to 18.1) | 17.4 (17.3 to 17.6) |
| rising, 50 B | 22.5 (20.6 to 34.9) | 15.4 (14.0 to 18.0) | 15.6 (14.6 to 16.2) | 14.6 (13.7 to 15.0) | 13.8 (13.4 to 15.7) | 13.4 (12.3 to 14.3) |
| random, 1 KB | 20.3 (17.6 to 21.6) | 15.4 (12.9 to 19.0) | 16.1 (13.5 to 18.0) | 15.0 (14.8 to 17.5) | 15.5 (14.0 to 16.1) | 14.5 (13.0 to 16.4) |
| rising, 1 KB | 27.6 (20.7 to 32.7) | 17.7 (15.5 to 20.0) | 15.7 (14.4 to 16.0) | 13.5 (12.7 to 14.6) | 13.0 (11.3 to 13.3) | 10.5 (10.3 to 11.5) |
| 95 % reads, 1 KB | 73.5 (68.4 to 76.1) | 98.8 (89.5 to 105.9) | 145.5 (139.3 to 154.7) | 137.8 (129.4 to 147.4) | 73.9 (69.0 to 91.8) | 60.5 (59.2 to 63.4) |

64 rollback segments:

| Workload | 1 thread | 2 | 4 | 8 | 16 | 32 |
|---|---:|---:|---:|---:|---:|---:|
| random, 50 B | 37.3 (35.7 to 38.4) | 60.5 (56.1 to 72.2) | 97.9 (91.1 to 103.8) | 100.7 (90.3 to 102.6) | 64.5 (62.0 to 93.0) | 52.0 (48.4 to 54.8) |
| rising, 50 B | 42.4 (40.6 to 51.2) | 49.8 (48.4 to 54.4) | 52.9 (50.9 to 55.5) | 47.4 (44.5 to 50.1) | 43.8 (37.5 to 45.1) | 33.6 (28.4 to 34.1) |
| random, 1 KB | 27.1 (25.8 to 33.1) | 36.4 (32.8 to 39.9) | 39.1 (34.4 to 49.0) | 37.0 (34.3 to 46.6) | 33.6 (30.2 to 43.9) | 29.8 (25.1 to 30.3) |
| rising, 1 KB | 35.1 (30.0 to 40.2) | 37.7 (33.4 to 44.6) | 27.9 (23.9 to 33.3) | 23.2 (20.8 to 25.3) | 19.7 (18.3 to 20.6) | 16.0 (15.0 to 16.6) |
| 95 % reads, 1 KB | 74.3 (67.3 to 79.4) | 113.7 (111.1 to 119.3) | 182.8 (166.1 to 205.4) | 152.0 (141.3 to 175.1) | 77.7 (71.2 to 83.7) | 65.0 (63.4 to 66.2) |

## Where the threads wait

Shares of the total time of all threads in %, medians. **Splits** adds up the
waits for the index latch (shared and exclusive) and for pages above the leaves.
Those pages are latched exclusively only by changes of the tree, so any wait for
them is caused by one. What is missing to 100 % is mostly work.

One rollback segment:

| Workload | Threads | **Splits** | Index, shared | Index, exclusive | Upper pages | Leaf | Rollback segment | Trx system mutex | Lock system mutex | Log mutex |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| random, 50 B | 8 | **1.9** (1.4 to 2.2) | 1.2 | 0.0 | 0.8 | 0.0 | 88 | 0.0 | 0.0 | 0.0 |
| | 32 | **3.7** (3.2 to 4.2) | 2.6 | 0.0 | 1.0 | 0.0 | 93 | 0.0 | 0.0 | 0.0 |
| rising, 50 B | 8 | **2.7** (2.6 to 2.8) | 1.4 | 1.2 | 0.0 | 69 | 20 | 0.0 | 0.0 | 0.0 |
| | 32 | **16** (16 to 16) | 7.7 | 8.2 | 0.0 | 77 | 4.6 | 0.1 | 0.0 | 0.0 |
| random, 1 KB | 8 | **12** (11 to 14) | 8.7 | 0.4 | 2.4 | 0.0 | 77 | 0.0 | 0.1 | 1.2 |
| | 32 | **31** (31 to 34) | 22 | 4.0 | 5.3 | 0.0 | 65 | 0.0 | 0.1 | 0.4 |
| rising, 1 KB | 8 | **41** (38 to 42) | 22 | 17 | 1.1 | 35 | 14 | 0.1 | 0.0 | 1.2 |
| | 32 | **75** (65 to 75) | 35 | 38 | 0.7 | 19 | 3.0 | 0.1 | 0.0 | 0.0 |
| 95 % reads, 1 KB | 8 | **7.5** (6.7 to 9.1) | 4.7 | 0.1 | 2.7 | 0.0 | 6.4 | 46 | 0.1 | 0.5 |
| | 32 | **3.9** (3.7 to 5.5) | 2.2 | 0.0 | 1.8 | 0.0 | 2.3 | 83 | 0.0 | 0.0 |

64 rollback segments:

| Workload | Threads | **Splits** | Index, shared | Index, exclusive | Upper pages | Leaf | Rollback segment | Trx system mutex | Lock system mutex | Log mutex |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| random, 50 B | 8 | **8.9** (7.5 to 10) | 4.4 | 0.1 | 4.2 | 0.0 | 2.2 | 15 | 22 | 6.1 |
| | 32 | **7.6** (2.2 to 9.9) | 1.5 | 0.0 | 6.0 | 0.0 | 0.2 | 50 | 27 | 4.5 |
| rising, 50 B | 8 | **11** (10 to 14) | 6.3 | 4.3 | 0.5 | 65 | 1.8 | 0.8 | 0.7 | 1.0 |
| | 32 | **44** (42 to 45) | 26 | 17 | 0.2 | 50 | 0.4 | 0.6 | 0.3 | 0.2 |
| random, 1 KB | 8 | **46** (43 to 49) | 31 | 2.6 | 13 | 0.0 | 1.0 | 4.7 | 6.3 | 14 |
| | 32 | **65** (52 to 75) | 44 | 5.3 | 13 | 0.0 | 0.2 | 5.6 | 9.9 | 13 |
| rising, 1 KB | 8 | **55** (48 to 60) | 25 | 26 | 2.3 | 26 | 0.7 | 0.3 | 0.3 | 3.9 |
| | 32 | **85** (81 to 86) | 40 | 43 | 0.8 | 10 | 0.2 | 0.2 | 0.1 | 0.6 |
| 95 % reads, 1 KB | 8 | **7.1** (5.8 to 8.7) | 4.2 | 0.1 | 2.6 | 0.0 | 0.1 | 50 | 0.2 | 4.8 |
| | 32 | **1.3** (1.1 to 2.0) | 0.5 | 0.0 | 0.8 | 0.0 | 0.0 | 86 | 0.0 | 0.1 |

Waits for undo pages, pages of the space management and room in the log were 0.0
in all of these.

## The splits themselves

| Workload | Inserts that split a leaf, one thread | Index latch held exclusively, one segment: 1 thread | 8 | 32 | 64 segments: 1 thread | 8 | 32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| random, 50 B | 0.8 % | 1.2 % (60 µs) | 2.8 % (220 µs) | 9.3 % (790 µs) | 1.6 % (54 µs) | 5.5 % (84 µs) | 5.5 % (166 µs) |
| rising, 50 B | 0.5 % | 0.6 % (48 µs) | 2.3 % (52 µs) | 13 % (70 µs) | 0.9 % (44 µs) | 6.4 % (50 µs) | 20 % (42 µs) |
| random, 1 KB | 10 % | 9.1 % (42 µs) | 33 % (194 µs) | 82 % (574 µs) | 12 % (43 µs) | 48 % (112 µs) | 60 % (176 µs) |
| rising, 1 KB | 7.1 % | 7.0 % (38 µs) | 37 % (76 µs) | 57 % (73 µs) | 9.8 % (37 µs) | 36 % (43 µs) | 53 % (40 µs) |
| 95 % reads, 1 KB | 10 % | 1.7 % (47 µs) | 6.6 % (99 µs) | 7.0 % (238 µs) | 1.9 % (49 µs) | 5.5 % (82 µs) | 3.6 % (118 µs) |

The percentages are shares of the elapsed time, and in brackets is how long it is
held each time.

- **A split holds the index latch while it waits for the rollback segment.** With one
  segment, 82 % of the 574 µs at 32 threads (random, 1 KB) is waiting.
- **Rising keys take the exclusive latch far too often.** Many threads find the
  last page full at the same time, and all of them queue for the exclusive latch,
  though one split makes room for all. With 32 threads and one segment there were
  25 exclusive latches for each split with 50 B rows, and 6 with 1 KB rows.
- **Giving the index latch back early helps only in part.** The mini-transaction goes
  on with the upper pages latched. For random 1 KB rows, 8 threads and 64 segments
  the latch is held 48 % of the time, but such a mini-transaction runs 69 % of it.

## The upper limit: what if splits stopped nobody?

**Separate tables.** The same threads insert, each into a table of its own. The gain
is corrected by the ratio of the two with one thread, as smaller trees are
faster or slower for other reasons.

| Workload | One segment: 8 threads | 32 threads | 64 segments: 8 threads | 32 threads |
|---|---:|---:|---:|---:|
| random, 50 B | +9 % (+1 to +39) | +1 % (−13 to +15) | +10 % (+1 to +25) | −3 % (−37 to +2) |
| rising, 50 B | +45 % (+7 to +61) | +50 % (+26 to +66) | +166 % (+150 to +193) | +56 % (+49 to +78) |
| random, 1 KB | −3 % (−8 to +7) | −1 % (−17 to +15) | **+132 %** (+93 to +159) | +43 % (+23 to +80) |
| rising, 1 KB | +78 % (+51 to +103) | +124 % (+111 to +147) | **+294 %** (+246 to +319) | +190 % (+157 to +250) |
| 95 % reads, 1 KB | +8 % (+2 to +18) | −4 % (−9 to +4) | −19 % (−27 to +3) | −18 % (−26 to −9) |

**Subtracting the waits.** If the time spent waiting for splits became work, throughput
would grow by 1/(1 − share) − 1:

| Workload | One segment: 8 threads | 32 threads | 64 segments: 8 threads | 32 threads |
|---|---:|---:|---:|---:|
| random, 50 B | +2 % (+1 to +2) | +4 % (+3 to +4) | +10 % (+8 to +11) | +8 % (+2 to +11) |
| rising, 50 B | +3 % (+3 to +3) | +19 % (+19 to +19) | +12 % (+11 to +16) | +78 % (+73 to +83) |
| random, 1 KB | +13 % (+12 to +16) | +45 % (+44 to +51) | +85 % (+76 to +96) | +188 % (+107 to +296) |
| rising, 1 KB | +70 % (+62 to +72) | +296 % (+185 to +301) | +121 % (+92 to +152) | +577 % (+428 to +595) |
| 95 % reads, 1 KB | +8 % (+7 to +10) | +4 % (+4 to +6) | +8 % (+6 to +10) | +1 % (+1 to +2) |

Both are too optimistic, for different reasons:

- **Separate tables also remove the queue for the last leaf,** which no split
  algorithm can. For rising keys the figures therefore say little about a B-link
  tree. A better guess is the workload with rising keys and 50 B rows, where splits
  are rare but the queue is the same. It does 33.6 against 16.0 thousand inserts per second
  with 32 threads and 64 segments, and 13.4 against 10.5 with one. So the gain for rising
  1 KB rows is more likely up to 2 times, and 1.3 times today. This compares rows of
  different sizes, so it is a rough guess.
- **They split the space management too:** each table has a file of its own. In a B-link
  tree, allocating a page stays in one place.
- **Subtracting assumes that nothing else gets slower.** In fact the threads would wait
  for the next lock instead. The first table shows this: with one segment, random 1 KB
  rows gain nothing, although 31 % of the time goes to splits at 32 threads.

## The largest bottlenecks

1. **The mutex of the rollback segment**, for all inserts. It is taken for each undo record and
   twice at commit. It is held while undo pages are changed, and threads wait for it with
   the leaf latched. With 64 segments, random inserts of 50 B with 8 threads go from
   18 600 to 100 700 per second. Even a single thread waits for it 23 to 44 % of
   the time. The likely reason is that each commit wakes the purge task, which locks every
   segment to look for work; this wasn't tested on its own.
2. **The transaction system mutex.** It limits the mix with 95 % reads now (46 % of the time
   at 8 threads, 83 % at 32), and small random inserts once there are more segments. It is why
   throughput falls beyond 8 threads even with separate tables.
3. **Splits**, for inserts of 1 KB rows once there are more segments.
4. **The lock system mutex** (22 % for small random inserts at 8 threads) **and the log mutex**
   (14 % for random 1 KB rows, 30 to 34 % with separate tables).

## Recommendation

**Don't build the new split now** (steps 5 and 6 of #308). In this order:

1. **Create more rollback segments,** and keep purge from locking them after each
   commit. This is a small change, and it gives 2.5 to 5 times the throughput of
   random inserts at 8 threads.
2. **Shorten what happens under the transaction system mutex.** Reads gain as well.
3. **Run this benchmark again.** If inserts of large rows still matter then, the split is
   the next bottleneck, and up to 2.3 times the throughput (random, 1 KB, 8 threads) is
   worth the work.

Something smaller may do before that. A thread that finds a page full could check it again
before it queues for the exclusive latch, and MySQL 5.7 has a third mode of the index latch
that lets searches go on during a split. Neither was measured here.

## What is uncertain

- **The machine was busy.** Single points vary by 10 to 30 %, and with one thread by more.
  The conclusions rest on differences of 2 times and more, or on shares of waiting.
- **Counters against no counters:** the medians differ by −16 to +21 %, with both signs and
  ranges that are mostly on both sides of zero, so a cost below about 10 % would be hidden. The mix
  with 95 % reads is an exception: with one segment and 8 or more threads it is 6 to 16 % slower with
  counters in every round. There, the counters make the wait for the transaction system mutex look
  somewhat longer than it is.
- **Now and then an operation stops for a long time.** In 2 of 960 points (1 KB rows, a table per
  thread, one thread) it cost most of the 0.5 s. The counters of other runs show such waits for room
  in the log. The cause wasn't looked into. The medians hide it, the ranges don't.
- **No real disk.** With `flush_log_at_trx_commit = 1` on a disk, the log flush would come
  first, and splits would matter less.
- **Each transaction inserts one row.** Larger transactions put less load on the
  transaction system, so splits would weigh more.
- **Secondary indexes and deletes** (merges take the same exclusive latch) weren't measured.
