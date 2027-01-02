# Results log

Newest first. See [Benchmarking](benchmarking.md) for the method and how to
add an entry. Compare entries with the same build profile, not absolutes.

All TPC-C numbers up to 28 December 2026 were measured with too little work: the
driver never found the lines of an order, so Order-Status, Delivery and
Stock-Level left them out. All versions had the same driver. Newer
numbers can't be compared with these.

---

## 2027-01-01 — One change for reading rows goes in, and two stay out (#901)

**What was measured:** three changes that save instructions in TPC-C, and what they do to reads and scans ([issue #901](https://github.com/inno-rs/inno-rs/issues/901)).

- **The ends of the columns:** the engine has to know where each column of a record ends. Now the index notes which columns have a fixed length, and only the others are looked at in each record. This change goes in.
- **Longer values in the tuple:** a tuple of the C interface holds values of up to 16 bytes itself, and each longer one has memory of its own. The change raised the limit to 24 bytes. It stays out.
- **A deleted tuple is used again:** programs in C often make a tuple for each row and delete it afterwards. With the change, the cursor keeps a deleted tuple for the next row. It stays out, too.

**Commit:** aecfb052, without and with each of the first two changes, and ee6df13f, without and with the third. ee6df13f has the first change, but not the second.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`), nothing else running. The programs had 32 processors for the first change and all 64 for the others.
**Build:** `--profile release-lto` with a profile from YCSB A, D, E and F. Each version was linked with its functions in four different orders, because the order alone can change the time by a few percent.
**Method:** one thread, and everything in the buffer pool. TPC-C is the normal mix with 8 warehouses. Reads are YCSB C and scans are YCSB E, with 100 000 rows of 10 columns. All runs were in random order, 4 runs of each program for the first
change and 2 for the others. They took 4 seconds for the first. For the others, they took 5 seconds for TPC-C and 2 for reads and scans. Each number is the mean of the medians of the four orders. The standard error is that of the
difference, from the spread between the orders.

The ends of the columns, in transactions or operations per second:

|Work|before|after|difference|standard error|
|---|---:|---:|---:|---:|
| TPC-C | 4 751 | 4 823 | +1.5 % | 0.2 % |
| reads, columns of 100 bytes | 262 835 | 261 988 | −0.3 % | 0.8 % |
| scans, columns of 100 bytes | 27 363 | 27 984 | +2.3 % | 0.9 % |

For TPC-C and the scans, every order of the new version is faster than every order of the old one. For the reads, the difference is smaller than its error, so they may have become a little slower or not at all.

Longer values in the tuple:

|Work|before|after|difference|standard error|
|---|---:|---:|---:|---:|
| TPC-C | 4 881 | 5 200 | +6.5 % | 0.3 % |
| reads, columns of 10 bytes | 276 873 | 278 214 | +0.5 % | 0.5 % |
| reads, columns of 20 bytes | 276 166 | 273 303 | −1.0 % | 0.2 % |
| reads, columns of 100 bytes | 257 226 | 257 292 | 0.0 % | 0.5 % |
| scans, columns of 10 bytes | 32 537 | 32 071 | −1.4 % | 1.2 % |
| scans, columns of 20 bytes | 33 495 | 31 692 | −5.4 % | 1.3 % |
| scans, columns of 100 bytes | 26 904 | 25 841 | −4.0 % | 0.5 % |

TPC-C gains much, because its names and the texts of a stock row are a little longer than 16 bytes. But scans lose 4 to 5 % with columns of 20 and of 100 bytes, and with 8 threads they lose about as much (one run of each program). Faster
transactions aren't worth slower scans here, so the limit stays at 16 bytes.

A deleted tuple is used again:

|Work|before|after|difference|standard error|
|---|---:|---:|---:|---:|
| TPC-C | 5 017 | 5 110 | +1.9 % | 0.6 % |
| reads, columns of 10 bytes | 284 062 | 278 256 | −2.0 % | 1.6 % |
| reads, columns of 20 bytes | 281 244 | 276 370 | −1.7 % | 1.6 % |
| reads, columns of 100 bytes | 262 569 | 259 429 | −1.2 % | 1.6 % |
| scans, columns of 10 bytes | 33 350 | 33 398 | +0.1 % | 1.0 % |
| scans, columns of 20 bytes | 34 313 | 34 741 | +1.2 % | 1.6 % |
| scans, columns of 100 bytes | 27 508 | 27 764 | +0.9 % | 1.2 % |
| scans, columns of 100 bytes, 8 threads | 197 256 | 193 312 | −2.0 % | 0.7 % |

Most of the loss for reads comes from one of the four orders, which is about 6 % slower than the other three. Without it, the reads would be between 0.5 % slower and 0.4 % faster. So the reason may be where the code lies in memory, and not
what it does. We didn't measure it again, because a gain of at most 2 % isn't worth 500 more lines of code, tests included, that manage memory.

**Not measured:** several threads, except for the scans with the second and the third change, and columns that are NULL or of mixed lengths.

## 2027-01-01 — Changes with several indexes (#901)

**What was measured:** the time of an insert, a delete and an update in a table with one to three indexes, before and after four changes, and in InnoDB 1.0.6
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)).
**Commit:** 746864c3 before and 68cb39cd after. Later commits, such as those that make a commit cheaper, aren't in these numbers. The four changes are b454bf93 (an insert puts its entries into the other indexes without waiting), 56261188 (a delete marks them in the same way),
591c5a43 (a delete makes these entries directly from the record) and b2aa277a (an update changes them without waiting, too). Other commits lie between the two as well, for example in the C layer and in the log.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`), 4 processors for the program, nothing else running.
**Build:** this engine with `--profile release-lto`, and with a profile from YCSB A, D, E and F. 1.0.6 with gcc 15.2 and `-O2`, and with `-O3 -flto` and a profile from the same four kinds of YCSB, always with its atomics.
**Method:** a C program with one thread changes one row in each transaction, through the C interface. An update and a delete first find the row by its primary key and lock it. The table has 100 000 rows of 10 columns of 4 bytes.
The first index is the primary key, and each other index has one column. Their values are scattered, but the rows are inserted, deleted and updated in the order of the primary key. After 2 000 transactions of warm-up, 30 000 are
measured. The pool has 512 MB, so everything is in memory, and `flush_log_at_trx_commit` is 0. All programs took turns. 1.0.6 ran with its adaptive hash index, which is its default, and without it. Each run read from the engine
whether the index was on.

Microseconds for one transaction without a profile, as median (lowest to highest) of 11 rounds. The last two columns compare this engine after the changes with 1.0.6:

|Change|1.0.6|1.0.6, no hash index|before|after|after / 1.0.6|after / 1.0.6, no hash index|
|---|---:|---:|---:|---:|---:|---:|
| insert, 1 index | 5.13 (5.05 to 5.15) | 5.75 (5.70 to 5.77) | 6.05 (5.96 to 6.12) | 5.99 (5.90 to 6.18) | 1.17 | 1.04 |
| insert, 2 indexes | 7.06 (7.02 to 7.11) | 7.68 (7.66 to 7.75) | 14.50 (14.40 to 14.64) | 9.95 (9.89 to 10.14) | 1.41 | 1.30 |
| insert, 3 indexes | 9.11 (9.05 to 9.16) | 9.74 (9.66 to 9.77) | 18.48 (18.38 to 18.84) | 13.72 (13.62 to 13.82) | 1.51 | 1.41 |
| delete, 1 index | 6.42 (6.38 to 6.49) | 6.84 (6.80 to 6.87) | 9.79 (9.70 to 9.90) | 9.66 (9.57 to 10.17) | 1.51 | 1.41 |
| delete, 2 indexes | 7.86 (7.80 to 7.93) | 8.60 (8.55 to 8.65) | 17.92 (17.74 to 18.07) | 12.55 (12.36 to 12.72) | 1.60 | 1.46 |
| delete, 3 indexes | 9.51 (9.45 to 9.55) | 10.34 (10.29 to 10.36) | 21.31 (20.96 to 21.78) | 15.22 (15.10 to 15.38) | 1.60 | 1.47 |
| update of a column with an index, 2 indexes | 11.94 (11.87 to 12.21) | 12.47 (12.42 to 12.55) | 24.27 (23.87 to 24.58) | 17.10 (16.89 to 17.40) | 1.43 | 1.37 |
| update of a column with an index, 3 indexes | 12.14 (12.10 to 12.18) | 12.71 (12.64 to 12.76) | 24.38 (24.12 to 24.70) | 17.17 (17.05 to 17.70) | 1.41 | 1.35 |
| update of a column without an index, 1 index | 7.32 (7.30 to 7.36) | 7.90 (7.84 to 7.98) | 10.60 (10.43 to 10.82) | 10.40 (10.25 to 10.58) | 1.42 | 1.32 |
| update of a column without an index, 2 indexes | 7.32 (7.28 to 7.39) | 7.91 (7.83 to 7.96) | 10.62 (10.41 to 10.88) | 10.42 (10.26 to 10.56) | 1.42 | 1.32 |
| update of a column without an index, 3 indexes | 7.39 (7.35 to 7.50) | 7.97 (7.92 to 8.04) | 10.65 (10.54 to 10.84) | 10.39 (10.24 to 10.55) | 1.41 | 1.30 |

The same with a profile on both sides, with only 3 rounds and without the state before:

|Change|1.0.6|1.0.6, no hash index|this engine|compared with 1.0.6|with 1.0.6, no hash index|
|---|---:|---:|---:|---:|---:|
| insert, 1 index | 4.04 (4.02 to 4.11) | 4.57 (4.57 to 4.66) | 4.52 (4.51 to 4.52) | 1.12 | 0.99 |
| insert, 2 indexes | 5.76 (5.75 to 5.77) | 6.38 (6.34 to 6.40) | 7.42 (7.41 to 7.42) | 1.29 | 1.16 |
| insert, 3 indexes | 7.62 (7.61 to 7.64) | 8.25 (8.16 to 8.31) | 10.18 (10.14 to 10.19) | 1.34 | 1.23 |
| delete, 1 index | 5.03 (5.00 to 5.06) | 5.38 (5.37 to 5.38) | 7.38 (7.36 to 7.40) | 1.47 | 1.37 |
| delete, 2 indexes | 6.38 (6.38 to 6.39) | 7.04 (7.02 to 7.10) | 9.90 (9.89 to 9.91) | 1.55 | 1.41 |
| delete, 3 indexes | 7.89 (7.86 to 7.96) | 8.71 (8.65 to 8.75) | 12.21 (12.17 to 12.28) | 1.55 | 1.40 |
| update of a column with an index, 2 indexes | 9.83 (9.79 to 9.84) | 10.27 (10.26 to 10.29) | 12.85 (12.85 to 12.95) | 1.31 | 1.25 |
| update of a column with an index, 3 indexes | 9.95 (9.95 to 9.98) | 10.50 (10.49 to 10.54) | 13.01 (12.96 to 13.16) | 1.31 | 1.24 |
| update of a column without an index, 1 index | 5.50 (5.46 to 5.51) | 5.98 (5.89 to 5.99) | 7.68 (7.64 to 7.73) | 1.40 | 1.28 |
| update of a column without an index, 2 indexes | 5.43 (5.39 to 5.45) | 5.91 (5.88 to 5.92) | 7.70 (7.67 to 7.73) | 1.42 | 1.30 |
| update of a column without an index, 3 indexes | 5.52 (5.46 to 5.54) | 6.00 (5.96 to 6.04) | 7.68 (7.66 to 7.72) | 1.39 | 1.28 |

- **With several indexes**, an insert takes 26 to 31 % less time than before, a delete 29 to 30 %, and an update of a column with an index 30 %. Before, such a change took the ordinary way through the runtime for all of its indexes.
  Now it changes each index without waiting, and takes the ordinary way only if it has to wait for something.
- **With one index**, and for an update of a column without an index, the medians are 1 to 2 % lower, but the ranges overlap.
- **The second index** now costs an insert 4.0 microseconds instead of 8.4, without a profile. In 1.0.6 it is 1.9, so a further index still costs an insert about twice as much here.
- **1.0.6 is still faster.** Without a profile, this engine takes 1.17 to 1.60 times as long, and with one 1.12 to 1.55 times. The largest difference is in deletes. Without the hash index of 1.0.6, it is 1.04 to 1.47 times and
  0.99 to 1.41 times.
- **The hash index** saves 1.0.6 between 4 and 11 % of the time in the first table, and between 4 and 12 % in the second. At least 92 % of its searches by the primary key go through it. Searches in the other indexes do so mostly for a delete, and hardly ever for an
  insert or an update. This engine has no such index, because it is out of the scope of the port.
- **Three indexes and an update** are nearly the same work as two, because only the column of the second index changes.

**Not measured:** several threads, unique indexes besides the primary key, longer rows, pages that aren't in memory, and how much each of the four changes saves by itself. A table with a second unique index still takes the
ordinary way for an insert, and so does an update that changes a column of a unique index or the size of the row.

## 2027-01-01 — TPC-C with one thread, part by part (#901)

**What was measured:** the time of TPC-C with one thread in this engine and in InnoDB 1.0.6, which is faster, what each kind of transaction costs, and how much a profile helps
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)).
**Commit:** e1a04b4a.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`). Nothing else was running while the time was measured.
**Build:** this engine with `--profile release-lto`, and with a profile as in `capi/build-with-profile.sh`. 1.0.6 with gcc and `-O2`, and with `-O3 -flto` and a profile, always with its atomics. There are two profiles for each
engine, one from YCSB A, D, E and F and one from TPC-C itself. The one from YCSB is the fair one, because it knows nothing of the work that is measured.
**Method:** 8 warehouses, all pages in a pool of 3 GB, `flush_log_at_trx_commit=0`. For the time, the normal mix ran for 5 seconds after 2 seconds of warm-up, five rounds with the programs in random order.
For the costs, `callgrind` counted 500 transactions of one kind after 200 others, with one thread and simulated caches of 32 KB for code and for data. An instruction belongs to the innermost function of the engine that it
was compiled from, and that of a library to the part that called it. The allocator is a part of its own here, together with the memory heaps of 1.0.6. In the
[entry about an insert](#2027-01-01--an-insert-and-a-copy-part-by-part-901), it belongs to the parts that call it, so the parts of the two entries can't be compared one by one.
`callgrind` goes on counting calls while it is switched off for the first 200 transactions. So the instructions and misses are those of 500 transactions, but the calls of `malloc` those of all 700, and each is divided
by its own number.

Transactions per second in the normal mix, the median of five runs. The runs of a program are between 1 and 3 % apart:

|Build|this engine|1.0.6|1.0.6 compared with this engine|
|---|---:|---:|---:|
| without a profile | 3 491 | 6 351 | 1.82 times |
| profile from YCSB | 4 435 | 7 202 | 1.62 times |
| profile from TPC-C | 4 788 | 8 033 | 1.68 times |

What one transaction costs, counted with the same kind of build for both engines. The last rows are the mean of the normal mix:

|Transaction|Build|instructions|1.0.6|misses for code|1.0.6|misses for data|1.0.6|wrong branches|1.0.6|
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| new order | without a profile | 909 855 | 727 026 | 34 019 | 11 516 | 13 344 | 6 229 | 11 666 | 6 839 |
| new order | profile from YCSB | 773 366 | 633 559 | 22 188 | 10 023 | 13 033 | 5 855 | 11 681 | 8 056 |
| new order | profile from TPC-C | 730 047 | 598 372 | 21 607 | 9 715 | 13 002 | 5 684 | 11 163 | 7 647 |
| payment | without a profile | 344 764 | 334 039 | 13 050 | 3 408 | 4 060 | 2 168 | 4 590 | 2 744 |
| payment | profile from YCSB | 300 947 | 298 397 | 9 517 | 2 824 | 4 199 | 2 060 | 4 675 | 2 960 |
| payment | profile from TPC-C | 285 453 | 285 727 | 9 070 | 2 680 | 3 990 | 2 071 | 4 359 | 2 820 |
| order status | profile from YCSB | 381 255 | 423 878 | 9 663 | 1 645 | 4 606 | 1 704 | 5 174 | 2 955 |
| delivery | profile from YCSB | 3 243 998 | 2 616 472 | 132 286 | 26 615 | 26 473 | 10 111 | 43 499 | 25 421 |
| stock level | profile from YCSB | 4 080 184 | 2 568 365 | 71 446 | 9 292 | 15 923 | 5 589 | 49 948 | 17 223 |
| **mix** | profile from YCSB | 793 003 | 642 924 | 22 837 | 7 264 | 9 589 | 4 230 | 11 304 | 6 765 |

The parts of a transaction, as the mean of the normal mix, both engines with the profile from YCSB:

|Part|instructions|1.0.6|misses for code|1.0.6|misses for data|1.0.6|
|---|---:|---:|---:|---:|---:|---:|
| page | 222 922 | 226 697 | 3 526 | 1 604 | 1 338 | 865 |
| C layer | 156 404 | 46 828 | 4 504 | 620 | 2 299 | 157 |
| allocator and memory heaps | 103 958 | 94 549 | 1 073 | 910 | 1 132 | 824 |
| row | 86 675 | 42 200 | 4 447 | 1 031 | 1 409 | 560 |
| log and mini-transaction | 64 144 | 35 756 | 2 985 | 315 | 603 | 131 |
| buffer pool and latches | 57 158 | 110 120 | 1 350 | 760 | 945 | 787 |
| tree and hash index | 29 229 | 20 109 | 1 393 | 674 | 462 | 467 |
| undo record and transaction | 25 085 | 6 682 | 1 544 | 402 | 474 | 152 |
| lock | 20 111 | 6 618 | 871 | 180 | 351 | 75 |
| test program | 12 839 | 13 060 | 760 | 527 | 116 | 69 |
| dictionary | 8 633 | 39 591 | 200 | 225 | 386 | 143 |
| space | 3 659 | 714 | 134 | 15 | 41 | 3 |
| other | 2 187 | 0 | 49 | 0 | 31 | 0 |
| **all** | 793 003 | 642 924 | 22 837 | 7 264 | 9 589 | 4 230 |

- **The profile** makes this engine 27 % faster and 1.0.6 13 %. So 1.0.6 does 1.62 times as many transactions instead of 1.82 times as many, and most of the gap stays. A profile from TPC-C itself doesn't make the gap smaller.
- **The instructions** explain the smaller part of the gap. In the mix, a transaction needs 23 % more of them than in 1.0.6, but 62 % more time: 225 instead of 139 microseconds.
- **The misses** are the larger difference. A transaction misses the cache for code 3.1 times as often, the one for data 2.3 times as often, and takes 1.7 times as many wrong branches. The misses for code are spread over hundreds of
  functions in all parts, and we have found no single place for them. That they cost most of the additional time is a conclusion from the counts. It wasn't measured with the counters of the processor.
- **The C layer and the allocator** make up 79 % of the additional instructions, 118 985 of 150 079. This engine calls `malloc` 993 times for each transaction of the mix and 1.0.6 331 times. In a new order, about half of the calls
  come from tuples: one is allocated for each row that is read, and its fields get their memory one by one when the caller sets them. The C layer also has the most additional misses, both for code and for data.
- **The other parts** add 31 094 instructions together. The buffer pool, the dictionary and the pages take fewer here. The row, the log, the undo record, the lock table and the tree take more.
- **Delivery and stock level** are only 8 % of the transactions, but 38 % of our instructions. Stock level reads many rows and has the largest difference, 59 % more instructions than in 1.0.6. There the pages cost more as well,
  1 397 632 instead of 846 861 instructions.
- **The hash index of 1.0.6** is the reason why it needs fewer instructions for the pages of a stock level. It finds the leaf for about 7 of 10 searches without going down the tree, so 1.0.6 searches 192 pages instead of 655.
  This engine has no such index, because it is out of the scope of the port. Without it, 1.0.6 needs more instructions for the pages than this engine. Both engines have
  the profile from YCSB here. The numbers for the pages leave out library functions like `memcpy`, so they are a little lower than the ones above:

  |Stock level|for the pages|all instructions|
  |---|---:|---:|
  | this engine, 18a17a65 | 1 368 471 | 4 023 318 |
  | 1.0.6 | 841 426 | 2 568 365 |
  | 1.0.6 without its hash index | 1 749 441 | 3 613 818 |

**The C layer is being changed.** Two changes are done: the tuples of a cursor share the description of their columns, and an update compares the rows without copies of them. The table has the profile from YCSB on both sides.
Instructions and calls are those of a new order. The last column has the calls of `malloc`:

|State|transactions per second in the mix|instructions|in the C layer|in the allocator|calls|
|---|---:|---:|---:|---:|---:|
| e1a04b4a, as above | 4 435 | 773 366 | 149 113 | 123 915 | 1 052 |
| fbb1890d, just before the two changes | 4 761 | 760 592 | 149 385 | 119 497 | 1 043 |
| aecfb052, with both | 4 878 | 734 359 | 133 936 | 109 780 | 890 |
| 1.0.6 | 7 188 | 633 559 | 43 153 | 93 014 | 341 |

- **The two changes** save 26 233 instructions and 153 calls of `malloc` for a new order, and the mix is 2.5 % faster. Each run with them was faster than each run without them.
- **The times** of the last three rows were measured together, in the same way as above, but with fewer runs: three for 1.0.6, and three or four for each of three link orders of this engine. For this
  engine, the number is the mean of the three medians. The link orders differ by less than 1 %.
- **The first row** is from the measurement above and has a link order of its own. So the step from 4 435 to 4 761 isn't a clean comparison. Between these two commits are changes to inserts, deletes, the merging of pages,
  cursors and the log.
- **1.0.6** still does 1.47 times as many transactions. A third change, with values of up to 24 instead of 16 bytes in the tuple itself,
  [stays out](#2027-01-01--one-change-for-reading-rows-goes-in-and-two-stay-out-901), because it makes scans slower.

**Not measured:** several threads, the work that other threads do for a transaction, and a processor's own way of loading code and data ahead, which `callgrind` doesn't simulate.

## 2027-01-01 — Purge keeps up with many updates (#901)

**What was measured:** updates of random rows, and the length of the history meanwhile, when purge frees one undo segment at a time, up to 2 or up to 8
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)).
**Commit:** b9dde11d with 427de0f5 on top, without and with the groups.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`), nothing else running. The program had all 64 processors, or 12.
**Method:** 8 or 32 threads update random rows of 1 KB for 8 seconds, each in its own transaction, in a table of 100 000 rows and a pool of 1 GB, with `flush_log_at_trx_commit=0`. Three rounds, the second
in the other order.

The table with all ranges is in [Purge](../concepts/purge.md#several-undo-segments-are-freed-together). Before, the history grew during the whole load in three of the four cases, to between 246 622 and 592 545 logs. With groups of 8 it
doesn't grow in any of them. With 12 processors and 32 threads it settles at about 20 000, otherwise it is at most 5 924 long.

The updates while the load lasts, compared with the version before: 8.6 % fewer with 8 threads on 64 processors, 0.8 % more with 32 threads, and on 12 processors 1.2 % fewer with 8 threads and 6.0 % fewer
with 32. The version before has more because purge falls behind. If the time until the history is empty counts as well, groups of 8 are ahead by 2.5 %, 0.6 %, 16.2 % and 15.0 %.

## 2027-01-01 — A limit for the history that holds (#901)

**What was measured:** updates with `max_purge_lag`, which did nothing while any read view was open
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)).
**Commit:** 72d178a4 with the repair on top.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`), 12 processors for the program, nothing else running.
**Method:** 8 or 32 threads update random rows of 1 KB for 8 seconds, each in its own transaction, in a table of 100 000 rows and a pool of 1 GB, with `flush_log_at_trx_commit=0`. Two runs of each.

The table is in [Purge](../concepts/purge.md#the-purge-view-and-history-list). Without a limit, the history grew to between 301 900 and 414 095 logs. With the limits of 20 000 and 100 000, it was at most
22 686 and 102 263 logs long. That took 24 to 29 % of the updates while the load lasted.

Before the repair, a count showed why the limit did nothing: with 32 threads, a read view was open at the start of 98 to 100 % of the purge batches, and then no statement is delayed. With a limit of 20 000, the
history had 200 502 logs after 6 seconds (one run, on a busy machine).

## 2027-01-01 — An insert and a copy, part by part (#901)

**What was measured:** what one row costs in each part of this engine and of InnoDB 1.0.6, for inserts with rising and with random keys and for the copy of a table
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)).
**Commit:** a7af0ef3 with 035a19e1 on top.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/tmp`). Other programs used the machine as well, which doesn't change what is counted.
**Build:** this engine with `--profile release-lto`, and with `capi/build-with-profile.sh`. 1.0.6 with gcc and `-O2`, and with `-O3 -flto` and a profile, both with its atomics.
All profiles come from the same runs of YCSB and TPC-C.
**Method:** `ib_perf1` with one thread, 200 000 rows of two columns and a pool of 512 MB, one run of each program. `callgrind` counted all that the thread did in the phase, commits included, with simulated
caches of 32 KB for code and for data. For random keys, only the key was changed in a copy of the program. An instruction belongs to the part whose source file it comes from, and that of a library
to the part that called it. A large copy is counted as the loop that the processor runs (`GLIBC_TUNABLES`).

Instructions for each row, both engines with a profile, and 1.0.6 with its hash index. Each column of 1.0.6 belongs to the one before it, which is this engine:

|Part|insert, rising keys|1.0.6|insert, random keys|1.0.6|copy|1.0.6|
|---|---:|---:|---:|---:|---:|---:|
| page | 1 490 | 1 953 | 4 690 | 5 846 | 1 954 | 2 480 |
| log and mini-transaction | 1 370 | 1 113 | 1 865 | 1 404 | 1 415 | 1 076 |
| row | 662 | 569 | 671 | 778 | 1 049 | 912 |
| C layer | 752 | 269 | 756 | 271 | 938 | 455 |
| buffer pool and latches | 587 | 473 | 810 | 649 | 612 | 549 |
| tree and hash index | 340 | 388 | 706 | 473 | 361 | 476 |
| undo record and transaction | 340 | 280 | 341 | 280 | 456 | 285 |
| lock | 132 | 14 | 132 | 14 | 135 | 14 |
| **all** | 5 673 | 5 060 | 9 971 | 9 715 | 6 919 | 6 247 |

All builds, for each row. The last column says how many cache lines of code at least half of the rows went through. The cache has room for 512:

|Work|Build|instructions|atomic|misses for code|misses for data|allocations|lines of code|
|---|---|---:|---:|---:|---:|---:|---:|
| insert, rising keys | this engine, `release-lto` | 8 226 | 29.0 | 333 | 13.1 | 3.2 | 665 |
| insert, rising keys | this engine with a profile | 5 673 | 29.0 | 25 | 13.5 | 3.2 | 502 |
| insert, rising keys | 1.0.6, `-O2` | 6 162 | 33.9 | 41 | 5.8 | 1.7 | 492 |
| insert, rising keys | 1.0.6, `-O2`, no hash index | 9 768 | 38.8 | 77 | 6.0 | 1.7 | 508 |
| insert, rising keys | 1.0.6, `-O3 -flto` with a profile | 5 060 | 33.9 | 9 | 5.7 | 1.7 | 405 |
| insert, rising keys | 1.0.6, `-O3 -flto` with a profile, no hash index | 8 093 | 38.8 | 10 | 5.5 | 1.7 | 445 |
| insert, random keys | this engine, `release-lto` | 13 375 | 34.1 | 554 | 45.3 | 3.3 | 871 |
| insert, random keys | this engine with a profile | 9 971 | 34.2 | 180 | 41.8 | 3.3 | 709 |
| insert, random keys | 1.0.6, `-O2` | 11 536 | 39.0 | 64 | 34.8 | 1.7 | 513 |
| insert, random keys | 1.0.6, `-O2`, no hash index | 11 542 | 39.0 | 63 | 34.9 | 1.7 | 512 |
| insert, random keys | 1.0.6, `-O3 -flto` with a profile | 9 715 | 39.0 | 10 | 34.0 | 1.7 | 449 |
| insert, random keys | 1.0.6, `-O3 -flto` with a profile, no hash index | 9 739 | 39.0 | 10 | 34.0 | 1.7 | 447 |
| copy | this engine, `release-lto` | 9 812 | 33.5 | 481 | 18.9 | 3.5 | 846 |
| copy | this engine with a profile | 6 919 | 33.6 | 108 | 20.3 | 3.5 | 647 |
| copy | 1.0.6, `-O2` | 7 913 | 39.9 | 180 | 10.0 | 1.0 | 646 |
| copy | 1.0.6, `-O2`, no hash index | 11 364 | 44.8 | 233 | 10.8 | 1.0 | 661 |
| copy | 1.0.6, `-O3 -flto` with a profile | 6 247 | 39.9 | 20 | 8.0 | 1.0 | 518 |
| copy | 1.0.6, `-O3 -flto` with a profile, no hash index | 9 335 | 44.8 | 48 | 9.4 | 1.0 | 557 |

- **With a profile on both sides**, this engine needs 12 % more instructions than 1.0.6 for an insert with rising keys, 3 % more with random ones, and 11 % more for a copy. Without its hash index, 1.0.6 needs
  43 % more than this engine for rising keys and 35 % more for a copy. For random keys, the index changes nothing.
- **The pages and the undo record** take less here. The C layer, the log, the transaction and the lock table take more. Of the instructions of 1.0.6 for the log, about 440 are checksums of log blocks.
- **The last change** reads the size of a free record without a list of its offsets. That saves 178 of 13 645 instructions and one allocation for an insert with random keys, with `release-lto`.
- **The numbers for 1.0.6** differ from the next entry, which has 20 000 rows and counts only what happens inside of `ib_cursor_insert_row`. Statistics of the table, for example, are a larger part there.

**Nothing larger is left for an insert.** We know of no single place any more that could save 200 instructions of an insert. Two smaller ones were left out on purpose, both with estimates:

- Each insert looks twice for the places of the system columns, and the index could remember them. That is at most 100 instructions.
- A transaction could remember that it has the lock on the table. That is at most 100 instructions as well, and it would have to stay right when a lock is handed over to another transaction.

**What stays open** is the amount of code. With a profile, an insert with random keys goes through 709 cache lines here and 449 in 1.0.6. So it misses the cache for code 180 times instead of 10. It is
spread over most parts, and we have found no single place for it. The C layer of a copy also takes 938 instructions instead of 455, in many small steps.

**Not measured:** the time, several threads, larger rows, secondary indexes, and work that other threads do for an insert.

---

## 2027-01-01 — What one insert costs, counted again (#828)

**What was measured:** the instructions of one insert with this engine and with InnoDB 1.0.6, as in the
[entry of 27 December](#2026-12-27--what-one-insert-costs), but with the engine of today, and with 1.0.6 built with its atomics
([issue #828](https://github.com/inno-rs/inno-rs/issues/828), step 13).
**Commit:** 71cd4b63.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/tmp`). Other programs used the machine as well, which doesn't change what is counted.
**Build:** this engine with `--release` and with `--profile release-lto`, and 1.0.6 with gcc and `-O2`, with its hash index and its atomics.
**Method:** `ib_perf1` with one thread, 20 000 rows and a pool of 1 GB. It inserts rows of two columns in ascending order of the key. `callgrind` counts what happens inside of `ib_cursor_insert_row`:
40 000 inserts, of which one half belongs to the copy. One run of each program. This entry replaces the numbers of 1.0.6 in the older one.

For one insert. The caches are simulated:

| |`--release`|`release-lto`|1.0.6|
|---|---:|---:|---:|
| Instructions | 8 191 | 7 884 | 8 291 |
| Locked instructions | 29 | 29 | 34 |
| Misses in the first cache, code | 473 | 372 | 91 |
| Misses in the first cache, data | 19 | 13 | 14 |

- **This engine** needs 30 % of the 27 110 instructions of 27 December, and about as many as 1.0.6.
- **1.0.6 computes statistics** of the table now and then during the inserts. That is 2 756 of its instructions, and this engine doesn't do it there. Without them, 1.0.6 has 5 535.
- **The code is still spread wider:** it misses the first cache four to five times as often as that of 1.0.6.
- **Nearly every insert** tries it without waiting, and that is enough. 277 of the 40 000 needed the ordinary way with `--release`.

**Not measured:** the time. Keys in random order, for which neither the hash index of 1.0.6 nor the leaf that a cursor of this engine remembers would help as much. Work that other
threads do for an insert, such as purge or writing the log.

---

## 2027-01-01 — Huge pages for the frames, and the lock of the LRU list (#901)

**What was measured:** two changes of the buffer pool ([issue #901](https://github.com/inno-rs/inno-rs/issues/901)). The [frames in huge pages](../concepts/buffer-pool.md#the-memory-of-the-frames)
ran with `ib_perf1` and YCSB C. The [lock of the LRU list](../architecture/buf-design.md#why-one-case-got-slower), for which a thread now tries for 20 µs before it sleeps, ran in cases that were
missing so far: YCSB A, and single reads from a real disk.
**Commit:** e6768507 with small pages, and the same with the change for huge pages on top. f03e181c is without the new lock, and e6768507 has it.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/tmp`), and on an NVMe disk with ext4 for the reads from the disk. Nothing else was measured or built.
The load average, which includes these runs, was at most 12 in the first part.
**Build:** `--profile release-lto`, each version in a folder of its own.
**Method:** in each round all cases in random order, and in each case the versions in random order. One thread ran on one CPU, 8 and 32 threads on 32 cores. All values are medians. The
differences are the medians of those within a round, with the lowest and the highest.

### Huge pages

Eight rounds. `ib_perf1` had 640 000 rows and a pool of 512 MB. YCSB C had 200 000 rows, uniform keys and a pool of 1 GB. Rows or reads per second:

|Work|Threads|Small pages|Huge pages|Difference|
|---|---:|---:|---:|---:|
| YCSB C | 1 | 158 806 | 162 676 | +2.2 % (+1.0 to +5.5) |
| YCSB C | 8 | 1 120 116 | 1 144 358 | +1.7 % (+0.9 to +3.1) |
| YCSB C | 32 | 3 031 380 | 3 114 162 | +2.8 % (0.0 to +3.5) |
| insert | 1 | 500 601 | 497 422 | -0.4 % (-2.5 to +1.6) |
| insert | 8 | 962 027 | 956 654 | -1.0 % (-4.3 to +2.3) |
| insert | 32 | 881 049 | 874 248 | -1.0 % (-2.0 to +1.8) |
| copy | 1 | 364 409 | 366 816 | +0.7 % (-0.8 to +2.1) |
| copy | 8 | 899 373 | 904 734 | +0.6 % (-1.0 to +2.5) |
| copy | 32 | 791 331 | 778 762 | -1.5 % (-2.2 to +0.2) |
| join | 1 | 1 229 655 | 1 327 619 | +8.2 % (+6.5 to +9.1) |

- **Only the join with one thread** is clearly faster. All other differences are smaller than the [5 %](#2026-12-31--how-exact-a-comparison-of-two-programs-is-901) that the place of the
  code can make, although the reads were never slower in any round.
- **The join with 8 and 32 threads** isn't in the table. It ends in less than a tenth of a second, and the differences went from -18 to +51 %.
- **The change is there for the start**: with a pool of 1 GB it takes 0.18 s instead of 1.08 s.

### The lock of the LRU list

Four rounds with 32 threads. YCSB A had 200 000 rows and zipfian keys. The reads from the disk took 600 000 random rows from a table with 2 500 000 rows and 2.8 GB, with `O_DIRECT` and a pool of 256 MB.
Operations per second, with the lowest and the highest:

|Case|Pool|Without the new lock|With it|With huge pages, too|
|---|---:|---:|---:|---:|
| YCSB A | 1 GB | 158 132 (156 017 to 158 946) | 157 686 (157 297 to 158 997) | 158 684 (157 965 to 159 166) |
| YCSB A | 128 MB | 147 379 (145 315 to 148 689) | 148 220 (148 108 to 149 099) | 148 490 (148 126 to 149 558) |
| reads from the disk | 256 MB | 95 108 (94 962 to 99 800) | 96 549 (96 025 to 99 110) | 98 765 (96 890 to 101 909) |

- **It changes nothing in these cases.** It had doubled the reads of YCSB C with 32 threads and a pool of 128 MB, from 154 100 to 307 800 per second. There, a page that is missing comes
  from memory at once, so the threads meet at the lock all the time. A disk takes much longer for each page, and YCSB A is held up by something else.

**Not measured:** a real disk with another pool size or other numbers of threads, YCSB A with data on the disk, and huge pages with a pool much larger than 1 GB.

---

## 2026-12-31 — How exact a comparison of two programs is (#901)

**What was measured:** how much `ib_perf1` changes if only the place of the machine code changes, and not the code
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)). Beside that, four commits with and without random addresses.
**Commit:** 5ad79791 for the orders of the code, and 4309a06a, 6b031ac3, 78985edf and 5ad79791.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/tmp`). The load average was between 0.7 and 1.4.
**Build:** `--profile release-lto`, all four commits in the same folder. For the orders, `lld` linked one and the same library ten times: as it is, with 16, 1 040 or 4 128 unused
bytes in front of the code, and six times with the functions in a random order, except for those that the compiler had marked as rare.
**Method:** all programs in random order in each round, one thread on one CPU, 640 000 rows, a pool of 512 MB. Six rounds for the orders, ten for the commits. All values are medians,
with the lowest and the highest.

Rows per second with the same code in another order:

|Order|insert|copy|join|
|---|---:|---:|---:|
| as the linker puts it | 389 107 (385 446 to 391 695) | 300 376 (298 213 to 306 813) | 1 098 886 (1 089 397 to 1 108 152) |
| 16 bytes in front | 382 822 (379 098 to 390 047) | 298 409 (293 357 to 306 367) | 1 104 581 (1 100 513 to 1 120 795) |
| 1 040 bytes in front | 373 904 (369 500 to 380 322) | 291 422 (288 719 to 300 055) | 1 115 140 (1 100 666 to 1 123 122) |
| 4 128 bytes in front | 386 012 (372 241 to 387 759) | 299 323 (292 034 to 303 740) | 1 102 622 (1 085 401 to 1 113 454) |
| random order 1 | 358 005 (352 004 to 363 507) | 282 726 (280 028 to 289 242) | 1 102 190 (1 097 942 to 1 103 806) |
| random order 2 | 353 504 (345 094 to 360 796) | 277 222 (265 724 to 283 698) | 1 124 320 (1 111 893 to 1 145 041) |
| random order 3 | 350 873 (338 474 to 355 358) | 274 819 (267 832 to 282 458) | 1 068 342 (1 062 433 to 1 070 037) |
| random order 4 | 357 113 (353 072 to 364 071) | 280 186 (277 352 to 286 604) | 1 120 546 (1 109 693 to 1 127 245) |
| random order 5 | 351 940 (345 781 to 359 774) | 277 299 (275 074 to 283 102) | 1 106 058 (1 102 152 to 1 118 709) |
| random order 6 | 361 814 (358 368 to 366 537) | 285 530 (280 555 to 288 533) | 1 125 968 (1 120 662 to 1 137 717) |

Rows per second of the four commits. With fixed addresses, each run was started with `setarch -R`:

|Commit|Addresses|insert|copy|join|
|---|---|---:|---:|---:|
| 4309a06a | random | 385 490 (383 239 to 386 130) | 298 884 (297 928 to 301 711) | 1 138 795 (1 123 850 to 1 146 469) |
| 4309a06a | fixed | 385 386 (383 959 to 386 620) | 299 058 (297 155 to 299 410) | 1 135 951 (1 131 624 to 1 142 500) |
| 6b031ac3 | random | 388 103 (385 593 to 390 003) | 299 458 (297 715 to 300 473) | 1 158 493 (1 148 419 to 1 161 611) |
| 6b031ac3 | fixed | 387 025 (386 142 to 388 738) | 299 693 (298 923 to 300 184) | 1 156 693 (1 150 680 to 1 161 451) |
| 78985edf | random | 380 929 (378 481 to 382 296) | 297 586 (293 868 to 299 775) | 1 096 232 (1 087 503 to 1 101 674) |
| 78985edf | fixed | 381 043 (380 332 to 382 150) | 298 369 (297 643 to 299 183) | 1 097 280 (1 084 070 to 1 099 235) |
| 5ad79791 | random | 387 394 (383 888 to 391 849) | 298 628 (297 453 to 300 399) | 1 112 294 (952 048 to 1 123 430) |
| 5ad79791 | fixed | 390 559 (390 330 to 391 488) | 299 863 (299 356 to 300 795) | 1 111 444 (1 101 464 to 1 116 134) |

- **Moved by a few bytes**, the same code differs by up to 4 % for inserts, 3 % for copies and 1.5 % for joins. The program with 16 more bytes has its functions at the same places as
  the first one, and still differs by 1.6 % for inserts. So much is left even with six rounds.
- **In a random order**, the code does 7 to 10 % fewer inserts than in the order of the compiler. Among themselves, the six orders differ by 3 % for inserts, 4 % for copies and 5 % for joins.
  A commit changes less than that, but it can also change the order.
- **So a difference of less than about 5 % between two programs says little about a change**, also if it is there in every round, because the order is the same in every round. More rounds don't help.
  This also holds for the single changes in the older entries.
- **Fixed addresses** make the runs steadier: the inserts of 5ad79791 differ by 0.3 % from run to run instead of 2.1 %. The medians stay within 1 %. The effect of the order remains, because it is part
  of the program.
- **Some joins were slow:** 4 of 10 runs of 5ad79791 with random addresses made about 955 000 rows per second instead of 1 115 000, and none with fixed ones. Earlier on this day it was 3 of 10. The pool had no huge pages in
  any run that was looked at, and as many page faults in slow runs as in fast ones. Presumably some addresses are bad for this program, but which ones is open.
- **No loss of inserts after 4309a06a:** an earlier run showed 4 % fewer inserts for 5ad79791 than for 4309a06a, in all ten rounds. The program of 4309a06a came from another folder then. Built
  again from the same commit, it has its functions in another order, and both commits are the same within 1 %. Joins are 2 % slower, which is less than what the order can do.

**Not measured:** other workloads, several threads, builds with a profile, and how much the folder alone changes. How to compare two versions is in [Benchmarking](benchmarking.md#method).

---

## 2026-12-31 — Data larger than memory, before and after the synchronous core, and 1.0.6 (#1056)

**What was measured:** reading and changing tables of more than ten times the buffer pool on an SSD, with two versions of this engine and with InnoDB 1.0.6.
**Commit:** before is 41e33249, the last version before the [synchronous core](../steps.html) ([pull request #1055](https://github.com/inno-rs/inno-rs/pull/1055)). Now is
7b224558, which has the synchronous core and everything that was merged after it until the evening of 31 December.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files on an NVMe SSD with ext4. A sync took 2.7 ms in the middle. Nothing else was measured or built.
**Build:** the release profile for this engine, and 1.0.6 with gcc and `-O2`, with its atomics.
**Method:** `benches/large_data.py` with three versions instead of two, and `capi/ctest/c/large_data.c`, the same C program linked with each library. 3 rounds with 11 cases each, 99 runs, and none
of them failed. In each case the versions ran in random order, and each run began with an empty pool. After each case all three had found the same rows. This entry replaces no older one.

- **Tables:** 2 500 000 rows of about 1 KB in each. `seq` was filled in the order of the primary key (2.8 GB) and `rnd` in random order (4.5 GB). With the secondary index, it is 10.7 GB for each version. They were filled with a
  pool of 8 GB. 41e33249 got a copy of the files that 7b224558 had filled, and 1.0.6 filled its own. So this entry has no times for the filling.
- **Settings:** a pool of 256 MB, two log files of 256 MB, a log buffer of 8 MB, `O_DIRECT`, a sync of the log at each commit, and `io_capacity=20000`. On 28 December that was the best of six settings for
  1.0.6, and it wasn't tuned again. The rest were defaults.

Rows per second, medians with the lowest and the highest. The last two columns are the medians of the quotients within a round:

|Case|Threads|1.0.6|before|now|now / before|now / 1.0.6|
|---|---:|---:|---:|---:|---:|---:|
| scan of `seq` | 1 | 216 910 (215 709 to 222 281) | 435 684 (431 496 to 437 522) | 799 770 (790 264 to 825 110) | 1.83 (1.81 to 1.91) | 3.71 (3.64 to 3.71) |
| scan of `rnd` | 1 | 61 957 (60 681 to 62 217) | 307 514 (305 073 to 311 594) | 573 306 (555 426 to 574 092) | 1.84 (1.82 to 1.87) | 9.21 (8.96 to 9.46) |
| whole rows by an index in random order | 1 | 6 280 (6 155 to 6 282) | 28 091 (27 790 to 28 190) | 49 351 (49 332 to 49 685) | 1.76 (1.76 to 1.78) | 7.91 (7.86 to 8.01) |
| lookups | 1 | 5 626 (5 624 to 5 639) | 5 454 (5 406 to 5 482) | 7 260 (7 222 to 7 410) | 1.34 (1.33 to 1.35) | 1.29 (1.28 to 1.32) |
| lookups | 8 | 32 698 (32 686 to 32 757) | 36 079 (35 841 to 36 116) | 43 218 (41 921 to 43 574) | 1.20 (1.17 to 1.21) | 1.32 (1.28 to 1.33) |
| lookups | 32 | 33 523 (32 947 to 34 866) | 82 306 (80 868 to 82 906) | 93 986 (92 182 to 94 463) | 1.14 (1.14 to 1.14) | 2.75 (2.70 to 2.87) |
| half lookups, half updates | 1 | 627 (617 to 629) | 619 (575 to 628) | 639 (489 to 648) | 1.03 (0.79 to 1.11) | 1.02 (0.79 to 1.03) |
| half lookups, half updates | 8 | 2 500 (2 498 to 2 514) | 2 466 (2 434 to 2 507) | 2 513 (2 488 to 2 534) | 1.02 (1.00 to 1.03) | 1.00 (0.99 to 1.01) |
| half lookups, half updates | 32 | 6 525 (4 455 to 6 563) | 5 258 (2 876 to 5 928) | 6 551 (6 497 to 6 662) | 1.25 (1.10 to 2.32) | 1.00 (1.00 to 1.50) |
| inserts in random order | 1 | 2 838 (2 650 to 3 218) | 2 131 (2 068 to 2 399) | 2 383 (2 299 to 2 953) | 1.08 (0.99 to 1.43) | 0.81 (0.74 to 1.11) |
| inserts in random order | 8 | 3 139 (2 904 to 4 693) | 2 629 (2 303 to 4 823) | 3 285 (2 575 to 3 611) | 1.12 (0.68 to 1.37) | 1.13 (0.55 to 1.15) |

CPU time of the whole process, µs per row:

|Case|Threads|1.0.6|before|now|
|---|---:|---:|---:|---:|
| scan of `seq` | 1 | 7.8 (7.8 to 7.9) | 9.0 (9.0 to 9.0) | 6.6 (6.6 to 6.7) |
| scan of `rnd` | 1 | 8.2 (8.2 to 8.3) | 12.4 (12.3 to 12.5) | 9.2 (9.1 to 9.3) |
| whole rows by an index in random order | 1 | 81.9 (81.7 to 82.4) | 121.0 (120.8 to 121.9) | 90.9 (90.8 to 91.2) |
| lookups | 1 | 91.5 (91.4 to 91.6) | 97.3 (96.6 to 98.2) | 59.9 (58.1 to 60.6) |
| lookups | 8 | 139.3 (139.1 to 139.6) | 117.8 (117.7 to 120.3) | 82.4 (82.1 to 90.4) |
| lookups | 32 | 753.7 (742.6 to 777.6) | 174.1 (173.4 to 179.8) | 137.0 (134.3 to 137.4) |
| half lookups, half updates | 1 | 177.9 (176.1 to 178.9) | 163.5 (160.9 to 169.4) | 119.9 (118.8 to 122.9) |
| half lookups, half updates | 8 | 225.7 (225.2 to 227.7) | 239.7 (239.1 to 241.6) | 198.6 (196.9 to 227.0) |
| half lookups, half updates | 32 | 602.8 (593.7 to 610.3) | 264.1 (262.9 to 266.8) | 226.1 (210.3 to 231.8) |
| inserts in random order | 1 | 198.2 (197.9 to 200.6) | 219.8 (219.6 to 221.9) | 188.6 (175.3 to 203.1) |
| inserts in random order | 8 | 393.9 (386.7 to 396.6) | 285.1 (280.1 to 291.2) | 245.4 (239.6 to 245.9) |

Time of single operations in µs, medians of the rounds:

|Case|Threads|half of them, 1.0.6|half of them, before|half of them, now|99 %, 1.0.6|99 %, before|99 %, now|
|---|---:|---:|---:|---:|---:|---:|---:|
| lookups | 1 | 176 | 184 | 143 | 369 | 377 | 188 |
| lookups | 8 | 238 | 217 | 184 | 524 | 475 | 303 |
| lookups | 32 | 885 | 369 | 336 | 2 359 | 868 | 721 |
| half lookups, half updates | 1 | 2 490 | 2 556 | 2 556 | 4 194 | 3 277 | 3 211 |
| half lookups, half updates | 8 | 3 736 | 3 736 | 3 932 | 14 418 | 11 796 | 11 272 |
| half lookups, half updates | 32 | 4 456 | 4 719 | 4 325 | 22 544 | 33 554 | 18 874 |
| inserts in random order | 1 | 172 | 188 | 152 | 3 408 | 4 981 | 4 325 |
| inserts in random order | 8 | 688 | 786 | 336 | 46 137 | 42 992 | 62 915 |

- **Reading is faster** than before in all six cases, and the ranges don't overlap: scans 1.8 times, whole rows by an index 1.8 times, and lookups 1.34, 1.20 and 1.14 times with 1, 8 and 32 threads. It is also faster than
  in 1.0.6 in all six. Before, 1.0.6 was 3 % ahead for lookups with one thread.
- **CPU time** is lower than before in all eleven cases. Beside 1.0.6 it is higher in two, the scan of `rnd` by 12 % and whole rows by an index by 11 %.
- **Updates** are equal in all three versions with 1 and 8 threads, because nearly all the time goes into the sync.
- **Updates with 32 threads are open.** By chance, 7b224558 was the first of the three in all rounds. So there were four more pairs without 1.0.6, in which the two versions took turns to go first. The disk was slow
  then: 7b224558 had 2 926, 3 260, 3 501 and 3 196 rows a second, and 41e33249 had 3 022, 3 056, 3 245 and 2 898. That is 5 % more on average, too little to count.
- **Inserts in random order are open, too.** The ranges overlap. The runs follow the disk, not the version.
- **The disk was slow in 15 of the 99 runs:** more than a tenth of their seconds had flushes of over 4 ms on average. 14 of them are inserts in random order, and one is an update run of 41e33249 with 32 threads.
- **Up to about 5 %** can come from the place of the code in the program alone. That was seen in [another measurement](#2026-12-31--how-exact-a-comparison-of-two-programs-is-901), with one thread and everything in memory. So a difference of that size says nothing
  about the engine, even if the ranges don't overlap.
- **The older entry** about [data larger than memory](#2026-12-28--data-larger-than-memory-beside-106-901) can't be compared with this one line by line. It is from another day, and 1.0.6 had no atomics there.

**Not known:** why 7b224558 reads about 6 % less from the disk for the same lookups. Another measurement found that it loses about 17 % of the reads with 32 threads and a pool smaller than the data since
d9ce3a1c, which finds pages by a hint. How much that is here wasn't measured.

**Not measured:** filling, inserts in rising order, the effect of each single commit, other settings, and other disks.

---

## 2026-12-31 — Both engines with a profile of the same runs (#901)

**What was measured:** `ib_perf1` with this engine and InnoDB 1.0.6, each as usual and with a profile of a run
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)). Beside them ran this engine with single changes, and with more inlining.
**Commit:** 0f952fc0, and the changes on top of it.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/tmp`). The load average was between 1.1 and 2.3.
**Build:** this engine with `--profile release-lto`, and with `capi/build-with-profile.sh`. 1.0.6 with gcc and `-O2`, and with `-O3 -flto` and a profile, both
with its atomics and its hash index. Both engines learned from the same programs: YCSB with 100 000 rows of 2 fields with 50 bytes and 200 000 operations of each of the workloads A, D, E and F,
and 20 000 transactions of TPC-C, all with one thread.
**Method:** six rounds with all programs in random order, one thread on one CPU, 640 000 rows, a pool of 512 MB. All values are medians, with the lowest and the highest.
For builds with a profile, this entry replaces that of [28 December](#2026-12-28--builds-of-both-engines-901), where 1.0.6 had no atomics.

Rows per second. A `+` marks a change on top of the row before it, all others start from 0f952fc0:

|Build|insert|copy|join|
|---|---:|---:|---:|
| this engine, `release-lto` | 383 802 (380 633 to 386 340) | 298 292 (296 748 to 300 008) | 1 122 655 (1 113 630 to 1 124 600) |
| + an insert through the C API makes no future if it doesn't wait | 387 883 (386 219 to 390 116) | 300 819 (298 015 to 302 911) | 1 124 885 (1 122 061 to 1 136 309) |
| + the small steps of an insert are inlined | 400 454 (399 800 to 403 488) | 307 689 (305 437 to 309 504) | 1 085 984 (1 079 788 to 1 087 234) |
| + the rare paths are marked as rare | 405 788 (401 955 to 409 847) | 317 507 (312 892 to 321 468) | 1 149 436 (1 144 809 to 1 153 565) |
| numbers go straight into the log | 399 188 (396 858 to 400 527) | 307 953 (306 091 to 312 464) | 1 201 149 (1 172 138 to 1 219 545) |
| + the check of a column number is inlined | 395 408 (393 477 to 399 046) | 309 558 (305 737 to 311 023) | 1 190 522 (1 156 723 to 1 220 920) |
| inlining threshold 500 | 422 094 (419 115 to 424 358) | 320 717 (319 556 to 322 784) | 1 208 641 (1 198 659 to 1 221 533) |
| inlining threshold 1 000 | 454 005 (448 388 to 455 135) | 347 435 (342 497 to 348 351) | 1 294 690 (1 278 147 to 1 311 532) |
| this engine with a profile | 584 029 (581 213 to 584 797) | 467 659 (463 722 to 468 520) | 1 646 479 (1 631 579 to 1 659 665) |
| 1.0.6, `-O2` | 759 743 (756 707 to 761 866) | 550 622 (547 919 to 553 634) | 1 359 752 (1 349 878 to 1 360 909) |
| 1.0.6, `-O3 -flto` with a profile | 921 663 (919 318 to 932 824) | 706 606 (704 649 to 711 946) | 2 117 866 (2 100 130 to 2 120 111) |

- **A profile** gives this engine 52 % more inserts, 57 % more copies and 47 % more joins, which is 32 to 36 % less time. 1.0.6 gains 21, 28 and 56 %, from `-O3 -flto` and
  the profile together.
- **Beside each other**, with a profile on both sides, this engine needs 1.58 times the time of 1.0.6 for an insert, 1.51 for a copy and 1.29 for a join. Without a profile on either
  side it is 1.98, 1.85 and 1.21.
- **The three changes of the insert** bring 5.7 % for inserts, 6.4 % for copies and 2.4 % for joins together. The second one alone makes joins 3 % slower, and the third makes up for that.
- **The check of a column number** brought nothing, so it wasn't merged. Numbers that go straight into the log brought 3 to 7 %, and are merged as a7dd72f2.
- **More inlining for all code** (`RUSTFLAGS=-Cllvm-args=-inline-threshold=N`) brings 8 to 10 % with 500, and 15 to 18 % with 1 000. The machine code of the program grows from 8.6 MB
  to 10.5 and 13.9 MB. With a profile it has 8.1 MB and is faster, so the default stays.

**Not measured:** several threads, larger rows, files on a disk, 1.0.6 with `-O3 -flto` and no profile, and a profile from the workload that is measured.

---

## 2026-12-31 — Before and after the synchronous core, and 1.0.6 (#1056)

**What was measured:** three versions of this engine and InnoDB 1.0.6, with the workloads whose files fit into memory: `ib_perf1`, single rows in transactions of
their own, YCSB A, C and E, TPC-C, commits without a sync, and inserts with a full insert buffer.
**Commit:** before is 41e33249, the last version before the [synchronous core](../steps.html) ([pull request #1055](https://github.com/inno-rs/inno-rs/pull/1055)). Right after is
5f254013, which has 29 more commits after that change, mostly repairs of bugs. Now is 16f3b526.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, all files in memory (`/dev/shm`). Nothing else was measured or built. Between the runs, other
programs never used more than 1.6 of the 64 threads of the machine.
**Build:** this engine with `--profile release-lto`, and 1.0.6 with gcc and `-O2`, with its hash index and its atomic operations. All C programs are the same source for
each library.
**Method:** two hours in the morning of 31 December, 1,008 runs, and none of them failed. The versions ran right after each other in random order. All points had at least
5 rounds. After that, only those went on for which a difference between our versions was known less exactly than 3 %, up to 25 rounds. One thread was bound to one
hardware thread, and more threads to one hardware thread of each of the 32 cores. This entry replaces no older one. Entries with `--release` can't be compared with it.

- **`ib_perf1`:** 640 000 rows of all threads together, 10 000 in each transaction, a log of 2 x 32 MB, and two tables of its own for each thread. The pool has 5 MB, or 512 MB where the table says so.
- **One row in each transaction:** 100 000 rows, a pool of 512 MB, `flush_log_at_trx_commit` = 0.
- **YCSB:** 200 000 records of 1 KB, zipfian, a pool of 1 GB, log files of 256 MB, `flush_log_at_trx_commit` = 0, 3 seconds after 1 second to warm up.
- **TPC-C:** 8 warehouses, a pool of 3 GB, log files of 256 MB, `flush_log_at_trx_commit` = 0, 5 seconds after 1 second to warm up. It counts transactions of all five kinds, and
  the driver finds the lines of an order now. So these numbers can't be compared with older ones.
- **One row and a commit:** `flush_log_at_trx_commit` = 2, so each commit writes the log and doesn't sync it. 1 500 commits of each thread.
- **Full insert buffer:** inserts for 10 seconds into a table of 3 million rows with a secondary index, a pool of 32 MB, and an insert buffer that was full from the start. The keys of the secondary index are
  random or rising. The files were in memory, but each read took 100 µs, each write 250 µs and each flush 450 µs longer. This program is written in Rust, so 1.0.6 has no numbers.

Rows, operations or transactions per second, as medians with the lowest and the highest round. An asterisk marks a difference whose ranges overlap:

|Work|Threads|Runs|before|right after|now|1.0.6|now against before|now against right after|now against 1.0.6|
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| insert, pool of 512 MB | 1 | 5 | 400 280 (395 726 to 405 614) | 331 684 (330 297 to 333 394) | 368 935 (365 593 to 370 611) | 759 641 (756 846 to 762 027) | −8 % | +11 % | −51 % |
| copy, pool of 512 MB | 1 | 5 | 307 229 (306 356 to 308 208) | 260 941 (260 300 to 262 204) | 280 266 (279 402 to 281 299) | 546 767 (545 059 to 547 121) | −9 % | +7 % | −49 % |
| join, pool of 512 MB | 1 | 5 | 1 152 424 (1 145 949 to 1 163 141) | 1 033 907 (1 021 992 to 1 037 408) | 1 032 834 (1 026 482 to 1 037 859) | 1 364 512 (1 355 880 to 1 370 191) | −10 % | 0 %* | −24 % |
| insert, one row in each transaction | 1 | 5 | 162 704 (160 762 to 163 449) | 145 386 (144 009 to 146 347) | 154 081 (153 658 to 155 393) | 226 142 (225 254 to 226 732) | −5 % | +6 % | −32 % |
| update, one row in each transaction | 1 | 5 | 66 918 (66 351 to 67 742) | 60 444 (60 103 to 60 835) | 62 556 (61 702 to 63 056) | 151 059 (150 137 to 151 453) | −7 % | +3 % | −59 % |
| delete, one row in each transaction | 1 | 5 | 49 524 (49 078 to 49 725) | 49 043 (48 865 to 49 106) | 50 744 (50 494 to 51 184) | 166 999 (165 833 to 167 559) | +2 % | +3 % | −70 % |
| insert, pool of 5 MB | 1 | 5 | 384 788 (382 176 to 386 354) | 319 500 (318 118 to 321 702) | 352 177 (349 949 to 355 485) | 690 649 (687 442 to 692 196) | −8 % | +10 % | −49 % |
| insert, pool of 5 MB | 8 | 25 | 589 340 (554 457 to 630 925) | 774 787 (698 883 to 794 032) | 858 232 (841 170 to 901 313) | 425 440 (413 788 to 437 717) | +46 % | +11 % | +102 % |
| insert, pool of 5 MB | 32 | 25 | 215 297 (210 695 to 219 508) | 390 877 (371 510 to 407 052) | 796 289 (773 362 to 824 817) | 202 043 (191 321 to 207 679) | +270 % | +104 % | +294 % |
| copy, pool of 5 MB | 1 | 5 | 289 377 (288 655 to 291 422) | 248 525 (248 305 to 249 650) | 271 997 (270 312 to 272 701) | 493 862 (487 554 to 495 824) | −6 % | +9 % | −45 % |
| copy, pool of 5 MB | 8 | 25 | 623 209 (607 098 to 656 394) | 857 382 (831 066 to 867 658) | 863 006 (837 414 to 917 540) | 362 405 (347 102 to 392 342) | +38 % | +1 %* | +138 % |
| copy, pool of 5 MB | 32 | 25 | 211 987 (209 368 to 217 977) | 376 313 (366 600 to 388 048) | 737 607 (722 991 to 749 775) | 161 858 (157 295 to 166 521) | +248 % | +96 % | +356 % |
| join, pool of 5 MB | 1 | 5 | 849 468 (839 993 to 857 981) | 773 930 (766 298 to 777 094) | 857 875 (854 146 to 868 028) | 1 028 750 (1 026 227 to 1 041 679) | +1 %* | +11 % | −17 % |
| join, pool of 5 MB | 8 | 25 | 6 141 976 (5 171 634 to 6 653 567) | 5 925 213 (4 792 177 to 6 270 944) | 6 414 561 (6 044 864 to 6 764 470) | 2 948 724 (2 768 693 to 3 055 695) | +4 %* | +8 %* | +118 % |
| join, pool of 5 MB | 32 | 25 | 5 836 594 (4 655 460 to 7 330 035) | 5 989 593 (4 624 946 to 7 381 265) | 6 561 411 (4 352 883 to 7 894 607) | 2 224 315 (2 159 426 to 2 365 455) | +12 %* | +10 %* | +195 % |
| YCSB A | 1 | 5 | 79 490 (78 914 to 80 050) | 70 971 (70 052 to 71 460) | 85 366 (84 712 to 85 902) | 136 135 (134 822 to 136 798) | +7 % | +20 % | −37 % |
| YCSB A | 8 | 25 | 227 153 (214 179 to 237 312) | 223 604 (210 229 to 229 751) | 229 872 (207 020 to 261 530) | 130 362 (128 478 to 131 448) | +1 %* | +3 %* | +76 % |
| YCSB A | 32 | 25 | 114 388 (111 604 to 116 129) | 83 577 (77 393 to 120 506) | 117 058 (112 177 to 137 974) | 64 092 (63 220 to 67 784) | +2 %* | +40 %* | +83 % |
| YCSB C | 1 | 5 | 163 985 (163 698 to 165 677) | 134 643 (132 218 to 135 651) | 160 975 (159 799 to 161 455) | 297 881 (292 098 to 300 283) | −2 % | +20 % | −46 % |
| YCSB C | 8 | 5 | 1 101 634 (1 077 823 to 1 105 475) | 840 453 (835 694 to 851 242) | 1 022 266 (1 005 135 to 1 031 234) | 255 381 (250 465 to 256 868) | −7 % | +22 % | +300 % |
| YCSB C | 32 | 5 | 2 334 640 (2 288 236 to 2 344 362) | 1 393 564 (1 389 906 to 1 397 902) | 2 199 853 (2 184 743 to 2 266 213) | 139 436 (125 845 to 149 807) | −6 % | +58 % | +1478 % |
| YCSB E | 1 | 5 | 11 958 (11 918 to 12 166) | 12 518 (12 272 to 12 672) | 12 959 (12 925 to 13 188) | 18 637 (18 481 to 18 778) | +8 % | +4 % | −30 % |
| YCSB E | 8 | 13 | 88 233 (83 397 to 89 912) | 74 009 (69 955 to 75 346) | 92 911 (86 275 to 95 233) | 108 834 (107 758 to 110 127) | +5 %* | +26 % | −15 % |
| YCSB E | 32 | 25 | 134 775 (114 033 to 149 543) | 89 492 (84 131 to 91 709) | 130 829 (117 126 to 140 096) | 114 365 (110 072 to 116 545) | −3 %* | +46 % | +14 % |
| TPC-C | 1 | 5 | 2 045 (2 031 to 2 049) | 1 961 (1 958 to 1 962) | 2 344 (2 337 to 2 355) | 4 599 (4 511 to 4 602) | +15 % | +20 % | −49 % |
| TPC-C | 8 | 18 | 10 275 (9 396 to 10 508) | 9 477 (9 024 to 10 597) | 10 614 (10 204 to 11 051) | 12 626 (11 976 to 12 943) | +3 %* | +12 %* | −16 % |
| TPC-C | 32 | 5 | 8 583 (8 570 to 8 684) | 8 452 (8 310 to 8 577) | 9 108 (8 970 to 9 127) | 10 412 (10 312 to 10 440) | +6 % | +8 % | −13 % |
| one row and a commit | 1 | 5 | 104 210 (102 324 to 104 884) | 96 096 (95 500 to 96 631) | 99 933 (98 531 to 101 130) | 121 447 (119 571 to 121 737) | −4 % | +4 % | −18 % |
| one row and a commit | 8 | 5 | 87 140 (85 772 to 87 499) | 85 212 (84 414 to 87 629) | 87 950 (85 013 to 89 788) | 114 263 (112 961 to 116 018) | +1 %* | +3 %* | −23 % |
| one row and a commit | 32 | 6 | 69 463 (68 458 to 69 969) | 68 984 (67 621 to 70 039) | 116 924 (114 435 to 121 165) | 66 134 (65 403 to 66 935) | +68 % | +69 % | +77 % |
| full insert buffer, random keys | 1 | 5 | 2 209 (2 177 to 2 216) | 1 967 (1 948 to 1 997) | 2 397 (2 349 to 2 427) | not measured | +9 % | +22 % |  |
| full insert buffer, random keys | 8 | 9 | 7 145 (7 048 to 7 405) | 8 090 (7 771 to 8 460) | 11 572 (11 311 to 11 830) | not measured | +62 % | +43 % |  |
| full insert buffer, random keys | 32 | 6 | 6 602 (6 526 to 6 673) | 9 380 (9 304 to 9 869) | 10 771 (10 681 to 10 865) | not measured | +63 % | +15 % |  |
| full insert buffer, rising keys | 1 | 9 | 10 458 (10 363 to 10 545) | 8 277 (7 912 to 8 461) | 11 485 (10 948 to 12 066) | not measured | +10 % | +39 % |  |
| full insert buffer, rising keys | 8 | 6 | 17 898 (17 456 to 18 479) | 12 396 (12 013 to 12 647) | 28 704 (28 081 to 29 203) | not measured | +60 % | +132 % |  |
| full insert buffer, rising keys | 32 | 5 | 15 483 (15 282 to 15 592) | 12 443 (12 211 to 12 581) | 28 325 (28 238 to 28 774) | not measured | +83 % | +128 % |  |

- **Slower than before:** nearly everything that one thread does with tiny rows, by 5 to 10 %, and its small commits, by 4 %. Only reading (YCSB C) has 2 % less with one thread, and 7 and
  6 % less with 8 and 32. The reason for that isn't known yet.
- **Faster than before:** inserts and copies with 8 and 32 threads, small commits with 32, everything with the insert buffer, YCSB A and E and TPC-C with one thread, and TPC-C with 32.
- **No clear difference to before:** YCSB A and E with 8 and 32 threads, TPC-C and small commits with 8, and the joins with a small pool.
- **Slower than 1.0.6:** everything with one thread. 1.0.6 does 1.2 to 3.3 times as much there. Also YCSB E (15 %), TPC-C (16 %) and small commits (23 %) with 8 threads, and TPC-C with 32 (13 %).
- **Not exact:** `ib_perf1` with 8 and 32 threads (only the joins), YCSB A with 8 and 32, and YCSB E with 32. After 25 rounds, they were still known less exactly than 3 %.
- **Processor time of one read in YCSB C**, in µs: with one thread 6.1 before, 7.4 right after, 6.2 now and 3.4 in 1.0.6. With 8 threads 7.3, 9.5, 7.9 and 31.4, and with 32 threads 13.7, 23.0, 14.5 and 171.
- **What the single changes have brought** wasn't measured, with one exception, the [mutex of the log](#2026-12-31--the-log-mutex-with-three-ways-to-wait-1026).

**Not measured:** files on a disk, commits with a sync, more than 32 threads, and calls from Rust except those with the insert buffer.

---

## 2026-12-31 — The log mutex, with three ways to wait (#1026)

**What was measured:** `ib_perf1` and YCSB A with three rules for a thread that finds the mutex of the log taken: it sleeps at once, it tries for 20 µs before it sleeps,
or it does the same and only one woken thread at a time is on its way ([issue #1026](https://github.com/inno-rs/inno-rs/issues/1026)).
**Commit:** all three are 74784c6b and differ only in the type of the mutex. "Sleeps at once" is the plain mutex of `parking_lot`, which tries for a very short time, too. The first rule with 20 µs is from
f3973015, and the last one was merged as 23aa1426. The mutexes of the lock table and of the list of transactions already tried for 20 µs in all three, and in the last version they follow its rule, too.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`). Nothing else was measured or built.
**Build:** `--profile release-lto`.
**Method:** 5 rounds, the three versions in random order. `ib_perf1` has 640 000 rows, a pool of 5 MB and 10 000 inserts in each transaction. YCSB A has 200 000 records, a zipfian distribution, a pool of 1 GB and
`flush_log_at_trx_commit` = 0. The sleeps of `ib_perf1` were counted in runs of their own, so that the counting doesn't change the times. All values are medians, with the lowest and the highest.

Rows or operations per second:

|Work|Threads|sleeps at once|tries first|tries first, one at a time|
|---|---:|---:|---:|---:|
| insert | 8 | 757 327 (723 103 to 819 640) | 839 271 (830 957 to 895 121) | 849 771 (830 735 to 857 237) |
| insert | 32 | 402 633 (398 260 to 404 898) | 453 874 (449 744 to 477 928) | 759 677 (746 684 to 793 441) |
| copy | 8 | 827 716 (787 549 to 884 778) | 872 345 (853 438 to 875 391) | 869 882 (847 173 to 874 556) |
| copy | 32 | 388 559 (384 718 to 389 719) | 467 957 (449 555 to 475 560) | 723 448 (712 139 to 736 878) |
| YCSB A | 8 | 232 148 (231 769 to 237 627) | 236 612 (232 981 to 240 483) | 244 415 (238 843 to 247 073) |
| YCSB A | 32 | 131 697 (127 030 to 132 075) | 126 778 (125 607 to 129 911) | 129 549 (127 163 to 132 944) |

How often a thread went to sleep, for 1 000 rows or operations:

|Work|Threads|sleeps at once|tries first|tries first, one at a time|
|---|---:|---:|---:|---:|
| insert | 8 | 80 (55 to 84) | 5.8 (5.7 to 6.1) | 4.5 (4.3 to 4.8) |
| insert | 32 | 1 024 (1 001 to 1 030) | 966 (953 to 969) | 46 (43 to 46) |
| copy | 8 | 45 (27 to 54) | 5.3 (4.7 to 5.5) | 4.2 (4.0 to 4.4) |
| copy | 32 | 996 (968 to 999) | 921 (848 to 939) | 57 (50 to 59) |
| YCSB A | 8 | 183 (181 to 184) | 173 (170 to 174) | 172 (170 to 173) |
| YCSB A | 32 | 696 (683 to 699) | 675 (672 to 691) | 657 (647 to 664) |

- **With 32 threads**, inserts gain 89 % and copies 86 %. With the first rule it was 13 and 20 %, because a thread slept nearly as often as before.
- **With 8 threads**, it is 12 % for inserts. For copies it is 5 %, but the ranges overlap. The last rule adds nothing to the first.
- **YCSB A** has no clear gain with 32 threads. There, the threads mostly sleep for the latch of the busiest leaf, and that latch hasn't changed.
- **Hold time:** the mutex is held for about 0.65 to 0.78 µs, once for each row. More than half of that goes into noting which pages have changed.

---

## 2026-12-28 — A commit that doesn't wait, and 1.0.6 with its atomics (#901)

**What was measured:** transactions that insert one row, from C: with the ordinary commit, with one that first tries to commit without waiting
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)), and with InnoDB 1.0.6, which has its atomics here.
**Commit:** before is 550db547 with the shorter release of a table lock (27717dbb), and after is that with the commit 0639d796. It was merged as "trx: a transaction that has only inserted commits without waiting", with a stop that only tests use.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files on a Crucial T500 SSD with ext4, or in memory (`/dev/shm`). Nothing else was measured or built.
**Build:** this engine with `--release`, and 1.0.6 with gcc and `-O2`. Its start message says "Mutexes and rw_locks use GCC atomic builtins".
**Method:** the same C program linked with each library, on 32 of the 64 threads of the machine. Each client has keys of its own, and each run takes 0.8 seconds. Two series in the same
hour, each with nine rounds in random order: one with before and after, in which one client with setting 2 on the SSD ran three times and 32 clients twice, and one with 1.0.6 and
e02186a6. All values are medians, with the lowest and the highest value.
This entry replaces the numbers of 1.0.6 in [A commit that writes the log itself](#2026-12-28--a-commit-that-writes-the-log-itself-901).

Transactions per second:

|`flush_log_at_trx_commit`|Clients|before|after|1.0.6|
|---:|---:|---:|---:|---:|
| 2 | 1 | 61 207 (60 334 to 62 773) | 72 941 (61 046 to 74 518) | 91 260 (62 247 to 92 103) |
| 2, files in memory | 1 | 69 533 (68 928 to 70 530) | 80 847 (78 940 to 82 441) | not measured |
| 2 | 8 | 74 454 (72 280 to 77 627) | 76 496 (73 770 to 79 543) | 100 299 (6 110 to 104 173) |
| 2 | 32 | 64 236 (47 265 to 66 450) | 66 017 (63 587 to 67 825) | 65 638 (41 428 to 66 686) |
| 1 | 1 | 976 (948 to 1 033) | 966 (926 to 988) | 975 (40 to 1 034) |
| 1 | 32 | 13 529 (1 306 to 13 889) | 13 955 (13 444 to 14 340) | 13 725 (1 936 to 13 929) |

- **One client with 2** has 19 % more transactions, and 16 % more with the files in memory. The median commit takes 5.7 instead of 7.4 µs. It is 6.0 µs in 1.0.6, so what remains of the
  distance (1.25 times as many transactions) isn't in the commit.
- **With 8 and 32 clients and 2**, after has 3 % more, but the ranges overlap. 1.0.6 has 1.3 times as many with 8 clients, and as many with 32.
- **With 1**, there is no difference between the three.
- **8 clients with 2:** a client of 1.0.6 is switched 0.01 times per transaction, and one of this engine 1.86 times. 1.0.6 writes the log 0.55 times per transaction, and this engine 0.26 times.
- **Single runs far below the others:** the series with 1.0.6 had several, for both engines. With 1.0.6: 6 110 with 8 clients and 2 (the next lowest had 96 247), 40 with one client and 1
  (927), and 1 936 and 3 454 with 32 clients and 1 (11 943). With e02186a6: 3 230 and 3 248 with one client and 2 (52 913), 20 914 with 8 clients and 2 (53 767), and 29 with one client and 1
  (905). The other series had two, both before the change: 1 306 and 5 542 with 32 clients and 1 (12 993). Why they were so slow wasn't looked into. They are in the medians and ranges.

The same series had e02186a6, which is older than before, with 2: 53 546 (3 230 to 54 567), 63 149 (20 914 to 70 194) and 58 274 (50 117 to 60 586) with 1, 8 and 32 clients. With 1: 951
(29 to 971) and 13 422 (12 912 to 13 664) with 1 and 32 clients.

**Not measured:** 1.0.6 and after in the same series, calls from Rust, `io_uring`, and transactions with more than one row.

---

## 2026-12-28 — `ib_perf1` and YCSB A after the steps of #890

**What was measured:** the insert, copy and join of `ib_perf1` with 1, 8 and 32 threads, before and after the steps of
[issue #890](https://github.com/inno-rs/inno-rs/issues/890), and with 1.0.6. Then YCSB A with 8 to 64 threads, beside 1.0.6.
**Commit:** before is a83fcc3f, and after is eb982cbb. All other commits between them are in the difference, too.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`). Nothing else was measured or built.
**Build:** this engine with `--release`, and 1.0.6 with gcc and `-O2`, with its hash index and with the atomic operations of GCC,
as its own `configure` builds it. [Earlier entries](#2026-12-28--106-was-measured-without-its-atomics-901) had 1.0.6 without them,
so their numbers of 1.0.6 can't be compared with these.
**Method:** 640 000 rows of all threads together, each thread with two tables of its own, one hardware thread of each of the 32 cores, and the settings of the program. The three programs ran in random
order, 5 times each. Only the version before, with 8 threads, ran 4 times. A part lasts from the first thread that begins it to the last that ends it. In the
[entry before](#2026-12-27--the-c-interface-without-a-global-mutex-750) a part ended when the next began, and the join at the mean end of the threads. All values are medians in rows per second, with the lowest and the highest, and the number of runs.
This entry replaces no older one.

|Part|Threads|before|after|1.0.6|
|---|---:|---:|---:|---:|
| insert | 1 | 112 309 (110 395 to 114 639; 5) | 321 205 (316 522 to 321 399; 5) | 674 054 (668 469 to 676 313; 5) |
| insert | 8 | 442 766 (436 934 to 446 335; 4) | 573 029 (568 388 to 588 721; 5) | 420 960 (417 360 to 424 360; 5) |
| insert | 32 | 186 803 (182 242 to 194 251; 5) | 213 660 (210 631 to 217 875; 5) | 199 621 (198 599 to 203 926; 5) |
| copy | 1 | 78 411 (77 350 to 78 944; 5) | 251 544 (250 849 to 253 918; 5) | 513 370 (509 256 to 516 597; 5) |
| copy | 8 | 374 631 (371 348 to 379 357; 4) | 631 148 (600 736 to 637 563; 5) | 357 237 (355 255 to 358 853; 5) |
| copy | 32 | 185 478 (180 057 to 192 405; 5) | 207 301 (204 426 to 211 377; 5) | 159 118 (158 887 to 165 729; 5) |
| join | 1 | 398 219 (397 003 to 403 536; 5) | 715 460 (712 462 to 719 310; 5) | 1 204 015 (1 195 292 to 1 217 066; 5) |
| join | 8 | 1 069 500 (1 027 515 to 1 107 817; 4) | 4 652 718 (4 434 682 to 4 761 657; 5) | 3 001 482 (2 849 459 to 3 088 818; 5) |
| join | 32 | 1 092 872 (1 084 176 to 1 132 904; 5) | 5 622 568 (5 293 325 to 6 405 509; 5) | 2 222 052 (2 188 229 to 2 273 575; 5) |

- **Compared with the version before #890**, this engine does more rows in every part and with every number of threads. With one thread it is 2.9 times as many inserts, 3.2 times as many copies and 1.8 times as many joined rows.
  With 32 threads, the join does 5.1 times as many, but inserts only 14 % more and copies 12 % more.
- **Beside 1.0.6 with one thread**, this engine is slower: 1.0.6 inserts 2.1 times as many rows, copies 2.0 times as many and joins 1.7 times as many.
- **Beside 1.0.6 with more threads**, this engine does more. With 8 threads it is 1.4 times as many inserts, 1.8 times as many copies and 1.6 times as many joined rows. With 32 it is 7 % more inserts, 30 % more
  copies and 2.5 times as many joined rows.
- **Inserts and copies fall in both engines** from 8 to 32 threads, to about a third here and to a little less than half in 1.0.6. Why they fall here wasn't looked at.

**YCSB A beside 1.0.6:** half reads and half updates, each a transaction of its own. The driver `ycsb` of `capi/ctest` ran with 200 000 rows, a pool of 1 GB and no flush of the log at a commit, for 3 seconds
after 1 second to warm up. Up to 32 threads ran on one hardware thread of each core, and 64 on all. This engine is eb982cbb, and 1.0.6 has the same build as above. The values are medians in operations per second,
with the lowest and the highest, and the number of runs. **Most points have only two runs**, so look at the ranges.

|Keys|Threads|1.0.6|this engine|this engine / 1.0.6|
|---|---:|---:|---:|---:|
| zipfian | 8 | 127 802 (126 461 to 128 068; 3) | 168 246 (163 541 to 172 950; 2) | 1.32 |
| zipfian | 16 | 98 836 (96 764 to 99 678; 3) | 127 845 (122 112 to 133 578; 2) | 1.29 |
| zipfian | 32 | 61 982 (61 512 to 63 010; 3) | 103 476 (100 997 to 105 955; 2) | 1.67 |
| zipfian | 64 | 47 576 (47 548 to 47 604; 2) | 64 944 (64 890 to 64 997; 2) | 1.37 |
| uniform | 8 | 137 184 (133 004 to 141 363; 2) | 248 505 (241 560 to 255 450; 2) | 1.81 |
| uniform | 16 | 101 182 (98 170 to 104 195; 2) | 184 762 (180 717 to 188 806; 2) | 1.83 |
| uniform | 32 | 50 698 (49 757 to 51 640; 2) | 126 193 (119 022 to 128 604; 3) | 2.49 |
| uniform | 64 | 37 744 (36 887 to 38 602; 2) | 98 564 (98 159 to 98 968; 2) | 2.61 |

- **This engine is ahead at each of these points**, and no ranges overlap.
- **Both get slower beyond 8 threads.** [Issue #1026](https://github.com/inno-rs/inno-rs/issues/1026) is about that.
- YCSB A with one thread wasn't measured here.

**Not measured:** which of the commits made the difference, larger rows in `ib_perf1`, and files on a disk.

---

## 2026-12-28 — A read that somebody waits for begins at once (#901)

**What changed:** a caller that misses a page begins the read itself. Before, it only started a task for it, and the task began the read.
**Commit:** "before" is 06043fe9, and "after" is the same with 303b7ee4, which was merged as 08e7ec3d.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files on an NVMe SSD. No other measurements or builds ran.
**Build:** `cargo bench` (the release profile), the hash pool.
**Method:** `benches/scan_pages.rs` with a pool of 64 MB, `O_DIRECT` and `read_ahead=tree`, 5 seconds for each run, 5 rounds, both versions in turns. One thread looks up
rows in a table of twice the pool, 80 % of them in a fifth of it. The scan returns whole rows by an index in random order, from a table of 8 times the pool. The values
are medians, with the lowest and the highest. The change is the median of the changes within a round.
This entry replaces no older one.

|What|before|after|change|
|---|---:|---:|---:|
| lookups alone, per second | 23 559 (21 396 to 23 797) | 24 805 (16 115 to 24 996) | +5.3 % (-24.7 to +6.4) |
| their mean miss, µs | 240.0 (236.5 to 268.9) | 224.0 (223.4 to 377.4) | -6.1 % (-7.2 to +40.3) |
| 99 % of them took less than, µs | 285.5 (284.7 to 420.4) | 268.1 (258.9 to 971.6) | -7.1 % (-9.3 to +131.1) |
| lookups beside a scan, per second | 9 821 (9 739 to 9 859) | 10 306 (10 099 to 10 389) | **+4.6 %** (+2.8 to +6.3) |
| their mean miss, µs | 311.8 (308.8 to 315.6) | 296.4 (292.4 to 300.5) | -4.8 % (-6.7 to -3.4) |
| 99 % of them took less than, µs | 688.7 (677.1 to 717.4) | 662.1 (642.6 to 695.3) | -3.9 % (-9.4 to +1.7) |
| the scan beside the lookups, MB/s | 64.5 (63.5 to 65.1) | 64.5 (64.1 to 65.5) | +1.2 % (-1.5 to +1.9) |
| the scan alone, MB/s | 66.9 (66.1 to 67.1) | 67.3 (66.7 to 68.1) | +0.6 % (-0.3 to +3.0) |

- Beside a scan, each round after the change had more lookups than any round before it. The scan doesn't lose.
- Alone, four of five rounds were faster. The first round was slow in both versions, and much slower after the change. We don't know why.

**Not measured:** several threads of lookups, `io_uring`, and the pools other than the default one.

## 2026-12-28 — A join that reads on without waiting (#901)

**What was measured:** the insert, copy and join of `ib_perf1`, before and after six commits that make a joined row cheaper
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)), and in 1.0.6 with its atomics.
**Commit:** "before" is 5d798cb2. "Three steps" is fe9f6927: a cursor asks its transaction without a mutex, a scan fills its row cache in an ordinary loop, and an index knows the column of each
field. "Reads on" adds two commits: two numbers answer the checks before a move and a read, and a scan reads more rows of a page without waiting. "Columns" adds the last one: a value of the
same length goes straight into the tuple. These three were measured on fe9f6927, before they were merged.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`). Nothing else was measured or built.
**Build:** this engine with `--release`, and 1.0.6 with gcc and `-O2`, for the first time with the atomics of the compiler.
**Method:** eight rounds with the five programs in random order, 640 000 rows, one thread on one CPU, a pool of 512 MB. All values are medians, with the lowest and the highest value. The
instructions and the misses of the instruction cache were counted with callgrind for 40 000 rows.
This entry replaces the numbers of 1.0.6 for `ib_perf1` in the entry about rows that stay read ahead.

|Microseconds per row|before|three steps|reads on|columns|1.0.6|
|---|---:|---:|---:|---:|---:|
| insert | 2.91 (2.89 to 2.92) | 2.96 (2.95 to 2.98) | 2.97 (2.95 to 2.98) | 3.01 (2.98 to 3.05) | 1.32 (1.31 to 1.32) |
| copy | 4.12 (4.10 to 4.13) | 3.97 (3.94 to 4.04) | 3.87 (3.86 to 3.89) | 3.87 (3.86 to 3.91) | 1.90 (1.89 to 1.91) |
| join | 1.81 (1.80 to 1.81) | 1.40 (1.39 to 1.41) | 0.99 (0.98 to 1.00) | 0.96 (0.96 to 0.97) | 0.69 (0.68 to 0.70) |

|Per joined row|before|three steps|reads on|columns|1.0.6|
|---|---:|---:|---:|---:|---:|
| instructions | 7 927 | 6 185 | 5 190 | 4 626 | 3 865 |
| misses of the instruction cache | – | 84 | 13 to 15 | 17 | 0 |

- **The join** takes 47 % less time. It takes 1.4 times as long as in 1.0.6 now, and took 2.6 times as long before.
- **The two commits of "reads on"** save more time than instructions: 29 % against 16 %. Before, every 15th move went through the async runtime, and that pushed the code of the other 14 out
  of the instruction cache.
- **The copy** takes 6 % less time. It reads rows in the same way, but most of its time goes into the insert. It takes 2.0 times as long as in 1.0.6.
- **The insert** isn't touched by these commits. Its medians differ by up to 3 %, with nearly the same number of instructions. It takes 2.2 to 2.3 times as long as in 1.0.6. There, 1 746 of
  the 7 515 instructions for a row estimate the statistics of the index, which this engine doesn't do. So for the same work it is further behind.

**Not measured:** several threads, larger rows, scans through a secondary index, and files on a disk. The instructions of "before" were counted on an older commit, without the misses.

---

## 2026-12-28 — 1.0.6 was measured without its atomics (#901)

**What was wrong:** in all entries before this one, InnoDB 1.0.6 was built without the atomic instructions of the compiler, and was slower than it should be.
Its own `configure` finds them and uses them for its mutexes and latches. `oracle/innodb-oracle-sys/build.rs`, which builds it here, left out one of the two definitions that this
needs (`IB_ATOMIC_MODE_GCC_ATOMIC_BUILTINS`). So each mutex of 1.0.6 was one of the operating system.
**Which numbers are wrong:** all numbers of 1.0.6 in the older entries, and each factor against it. They stay as they were measured, and have a note.
Comparisons between two versions of this engine aren't affected.
**How large the error is:** not measured yet on a quiet machine. In short runs beside other work, 1.0.6 inserted and copied about a quarter more rows with one thread of
`ib_perf1` when it had its atomics. The first new numbers are in
[the entry about `ib_perf1` and YCSB A](#2026-12-28--ib_perf1-and-ycsb-a-after-the-steps-of-890).
**Since then:** the build stops with an error if 1.0.6 doesn't have its atomics. `oracle/README.md` lists what else `configure` chooses.

---

## 2026-12-28 — The latch of an index, with up to 64 threads (#890)

**What was measured:** YCSB C and A in memory, before and after the steps of
[issue #890](https://github.com/inno-rs/inno-rs/issues/890) that take away what all threads of a read write to.
**Commit:** "before" is a83fcc3f. "Five steps" is 282a98b2, which has the first five steps, and all other commits up to it. "Latch" is that with the latch of an index
as one word on top, and "views" also has a trial that wasn't kept: reads of old versions without the latch against purge. The latch was corrected after that, so it was measured
again as it was merged. That is the last table: "main" is d2e6230b, and "latch" is that with 3c0091cd.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`). Nothing else was measured or built.
**Build:** the release profile, the hash pool.
**Method:** `ycsb` of `capi/ctest`, 200 000 rows, a pool of 1 GB, no flush of the log at a commit, 3 seconds after 1 second to warm up. Up to 32 threads ran on one CPU of each core, 64 threads on all
CPUs. The programs ran in random order, 4 or 5 times each, and 4 times for the last table. The values are medians in operations per second, with the lowest and the highest.
This entry replaces no older one.

**YCSB C, only reads:**

|Keys|Threads|before|five steps|latch|latch / before|
|---|---:|---:|---:|---:|---:|
| uniform | 1 | 81 825 (78 316 to 82 655) | – | 96 359 (95 827 to 99 062) | 1.18 |
| uniform | 8 | 584 543 (566 809 to 593 396) | – | 931 662 (911 877 to 949 667) | 1.59 |
| uniform | 16 | 824 188 (819 279 to 829 660) | – | 1 574 274 (1 560 262 to 1 590 874) | 1.91 |
| uniform | 32 | 952 689 (939 749 to 966 399) | 574 139 (495 308 to 897 315) | 2 380 954 (2 374 517 to 2 389 221) | 2.50 |
| uniform | 64 | 404 068 (397 533 to 405 510) | – | 3 147 750 (3 133 163 to 3 189 727) | 7.79 |
| zipfian | 1 | 83 739 (81 350 to 85 070) | – | 99 966 (97 571 to 102 842) | 1.19 |
| zipfian | 8 | 588 067 (572 803 to 593 987) | – | 945 438 (908 801 to 971 301) | 1.61 |
| zipfian | 16 | 809 175 (794 748 to 814 482) | – | 1 577 844 (1 566 952 to 1 581 053) | 1.95 |
| zipfian | 32 | 934 074 (927 661 to 939 474) | 521 735 (488 380 to 622 714) | 2 156 656 (2 138 717 to 2 193 190) | 2.31 |
| zipfian | 64 | 403 264 (399 766 to 413 530) | – | 2 934 276 (2 874 096 to 2 998 898) | 7.28 |

**YCSB A, half of it updates, zipfian:**

|Threads|before|latch|views|
|---:|---:|---:|---:|
| 1 | 31 776 (28 747 to 32 190) | 32 756 (32 141 to 34 669) | 33 218 (33 059 to 34 438) |
| 8 | 140 610 (129 915 to 144 342) | 137 523 (132 947 to 151 008) | 136 353 (132 385 to 146 516) |
| 16 | 103 754 (99 075 to 109 504) | 105 981 (100 483 to 117 115) | 107 345 (106 600 to 117 761) |
| 32 | 81 438 (79 550 to 82 053) | 79 349 (76 692 to 81 293) | 86 033 (83 950 to 88 208) |
| 64 | 43 799 (43 053 to 44 063) | 43 137 (42 471 to 43 599) | 45 073 (44 928 to 45 561) |

- **The five steps alone** made 32 threads slower: 40 and 44 % less than before. With uniform keys, one of the runs was almost as fast as before and the others weren't.
- **With the new latch as well**, reads are faster than before all these steps with every number of threads, by 18 to 19 % with one and more than 7 times with 64. Before, 64 threads did less than half as much as 32. Now
  they do more.
- **YCSB A** didn't change with the latch: the ranges overlap for every number of threads. It is slower with more than 8 threads, before and after.

**The latch as it was merged:** a search now also uses up some of the budget that Tokio gives a task, because without it a scan could keep a writer waiting for ever. Compare this table only with itself: other
commits came to main between the two measurements.

|Workload|Threads|main|latch|views|
|---|---:|---:|---:|---:|
| C, uniform | 1 | 135 866 (135 027 to 136 339) | 137 873 (136 780 to 138 225) | 135 214 (134 440 to 136 769) |
| C, uniform | 32 | 500 714 (469 056 to 570 781) | 2 395 031 (2 387 939 to 2 400 471) | 2 402 301 (2 374 727 to 2 408 125) |
| C, uniform | 64 | 384 760 (382 422 to 389 416) | 3 038 694 (2 995 311 to 3 207 191) | 3 112 448 (3 099 089 to 3 151 748) |
| A, zipfian | 32 | 95 386 (93 116 to 98 417) | 96 810 (95 414 to 100 963) | 99 786 (98 680 to 106 254) |

- **The correction costs nothing that we could measure.** Through the Rust interface, one thread reads 123 036 rows per second (120 357 to 124 040) with it and 120 814 (120 223 to 121 319)
  without it. With 32 threads, the runs there differed too much to compare them (554 299 to 798 012 with it).
- **Reads of old versions without the latch against purge** were not kept. In YCSB A with 32 threads they were 8 % faster in the first measurement and 3 % in the second, where the ranges overlap. That is little
  for more code and one more rule about when a read view may close. A load where each read meets many old versions was not measured, and it could look different there.

**Not measured:** the other workloads, tables larger than the pool, files on a disk, and which of the two mutexes of the old latch cost more.

## 2026-12-28 — A commit that writes the log itself (#901)

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What was measured:** transactions that insert one row, from C, before and after a caller writes the log on its own thread if it is alone
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)).
**Commit:** before is d2e6230b, and after is 98ffd691. The first version, without the condition of being alone, is fd5f057a.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files on a Crucial T500 SSD with ext4. Nothing else was measured or built.
**Build:** this engine with `--release`, and 1.0.6 with gcc and `-O2`.
**Method:** the same C program linked with each library, on 32 of the 64 threads of the machine. Each client has keys of its own, and each run takes 0.8 seconds. Seven rounds with the
versions in random order, in which 32 clients with setting 2 ran three times. 1.0.6 is from a round of the same morning, with five runs of each case. All values are medians, with the lowest
and the highest value. A small library around the system calls counted writes and syncs.
This entry replaces no older one.

Transactions per second:

|`flush_log_at_trx_commit`|Clients|before|first version|after|1.0.6|
|---:|---:|---:|---:|---:|---:|
| 2 | 1 | 11 875 (10 181 to 12 725) | 53 221 (52 946 to 54 487) | 51 962 (51 332 to 53 006) | 83 510 (82 591 to 84 004) |
| 2 | 8 | 65 916 (63 213 to 69 588) | 65 671 (50 117 to 66 850) | 64 049 (58 329 to 66 033) | 94 569 (92 192 to 95 249) |
| 2 | 32 | 57 587 (43 661 to 58 773) | 58 000 (56 017 to 61 103) | 57 697 (40 180 to 59 649) | 65 848 (63 989 to 67 244) |
| 1 | 1 | 870 (851 to 884) | 961 (951 to 995) | 963 (947 to 1 037) | 976 (943 to 997) |
| 1 | 32 | 13 456 (13 190 to 13 561) | 13 538 (13 283 to 13 841) | 13 508 (13 373 to 13 823) | 13 291 (12 564 to 13 689) |

- **One client with 2** has 4.4 times as many transactions. The median commit takes 8.2 instead of 67.2 µs, with 0.01 instead of 6.04 switches between threads. 1.0.6 has 1.6 times as many
  transactions as this engine now.
- **One client with 1** has 11 % more transactions, with 2.2 instead of 11.1 switches per commit.
- **With 8 and 32 clients** the difference is within the spread. One write serves about four commits with 2, and one sync 16.7 commits with 1, as before.
- **The condition:** an earlier round had the first version 3 % behind with 32 clients and 2 (56 808 against 58 666). This one doesn't confirm it. The first version writes 0.253 times per
  commit, and both others 0.247 times.

**Not measured:** calls from Rust and `io_uring`, which a task still serves, and 8 clients with 1 for the version that was merged.

---

## 2026-12-28 — Copy and join, with rows that stay read ahead (#901)

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What was measured:** the insert, copy and join of `ib_perf1`, before and after three commits
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)). Rows that were read ahead stay while the transaction changes other tables, a move to
such a row needs no future, and the columns of a row are copied in one pass.
**Commit:** before is c69b16c9. After is the three commits directly on top of it. They were merged later on top of others, as 50666280, 07e73b46 and bb390288.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`). The load average was between 1.2 and 2.8.
**Build:** this engine with `--release`, and 1.0.6 with gcc and `-O2`.
**Method:** seven rounds with the three programs in random order, 640 000 rows, one thread on one CPU, a pool of 512 MB. 1.0.6 ran with its hash index. All values
are medians, with the lowest and the highest value. The instructions were counted with callgrind for 40 000 rows, on top of 282a98b2.
This entry replaces no older one.

|Microseconds per row|before|after|1.0.6|
|---|---:|---:|---:|
| insert | 4.84 (4.83 to 4.92) | 4.81 (4.80 to 4.83) | 1.61 (1.61 to 1.62) |
| copy | 8.82 (8.71 to 8.90) | 6.44 (6.32 to 6.66) | 2.22 (2.21 to 2.24) |
| join | 2.43 (2.41 to 2.47) | 1.95 (1.94 to 1.96) | 0.81 (0.79 to 0.83) |

- **The copy** takes 27 % less time, and 22 100 instead of 27 300 instructions per row. Before, each row that it inserted made the rows useless that the scan had read ahead, although they belong to
  another table.
- **The join** takes 20 % less time, and 8 560 instead of 10 150 instructions per row.
- **Beside 1.0.6**, a copy takes 2.9 times as long now, and a join 2.4 times. An insert still takes 3.0 times as long.

**Not measured:** the effect of each single commit, several threads, larger rows, and files on a disk.

---

## 2026-12-28 — Data larger than memory, beside 1.0.6 (#901)

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What was measured:** filling a table in the order of its key, and reading and changing tables of about ten times the buffer pool, with this engine and with InnoDB 1.0.6
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)).
**Commit:** 3ed08bf3. It has the insert without waiting (068b189d), the joined writes of neighbouring pages (5a0b26dd), the flusher that doesn't sleep over the limit of
changed pages (78b0c2c3), and the reads from the page cache without a task (3ed08bf3).
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files on a Crucial T500 SSD with ext4. Nothing else was measured or built. The load average was 1 after each
round with the small tables.
**Build:** the release profile, the hash pool.
**Method:** `capi/ctest/c/large_data.c`, the same C program linked with each library, with the versions in random order in each round. The values are medians, with the lowest and the highest.
This entry replaces no older one.

**Filling:** 2 500 000 rows of about 1 KB, one thread, a commit after every 1 000 rows, 3 rounds. Both engines had a pool of 256 MB, two log files of 256 MB, `O_DIRECT`, a sync of the log at each commit
and `io_capacity=2000`.

| |1.0.6|this engine|
|---|---:|---:|
| Rows per second | 54 892 (51 442 to 61 046) | 39 325 (37 606 to 40 979) |
| Seconds | 45.5 (41.0 to 48.6) | 63.6 (61.0 to 66.5) |
| CPU time of the process, µs per row | 11.5 (11.5 to 11.6) | 19.3 (19.0 to 19.4) |
| Written to the disk, MB | 10 595 (10 594 to 10 663) | 7 576 (7 560 to 7 595) |

- Filling takes 1.4 times as long as in 1.0.6, and 1.7 times as much CPU time. It writes 28 % less to the disk.

**Large tables:** `benches/large_data.py`, 3 rounds with 13 cases each. Each table has 2 500 000 rows of about 1 KB. `seq` was filled in the order of the primary key (2.8 GB) and `rnd` in random order (4.5 GB). Both
engines had the settings of the filling, but `io_capacity=20000`. That was the best of six settings for 1.0.6 in a round before (4.5 % faster than its defaults, the mean of six
cases). The rest were defaults, so this engine had `read_ahead=tree` and `scan_pages=own`. Each run began with an empty pool. After each case and at the end, both engines had found the same rows. No run failed.
CPU time is that of the whole process, in µs per row. "Times as fast" is the median of the quotients within a round.

|Case|Threads|1.0.6, rows/s|this engine, rows/s|Times as fast|CPU, 1.0.6|CPU, this engine|
|---|---:|---:|---:|---:|---:|---:|
| scan of `seq` | 1 | 206 897 (190 722 to 236 458) | 430 849 (420 407 to 430 909) | 2.08 (1.82 to 2.20) | 7.8 | 9.4 |
| scan of `rnd` | 1 | 61 219 (60 137 to 61 884) | 309 885 (309 642 to 310 393) | 5.06 (5.01 to 5.16) | 8.4 | 12.7 |
| whole rows by an index in random order | 1 | 6 174 (6 173 to 6 177) | 28 560 (28 233 to 28 916) | 4.63 (4.57 to 4.68) | 83.2 | 121.2 |
| lookups | 1 | 5 673 (5 669 to 5 706) | 3 928 (3 928 to 3 935) | 0.69 (0.69 to 0.69) | 91.7 | 195.6 |
| lookups | 8 | 31 542 (31 373 to 31 559) | 24 947 (24 620 to 24 968) | 0.79 (0.78 to 0.79) | 162.0 | 167.3 |
| lookups | 32 | 32 169 (32 099 to 32 580) | 31 033 (30 956 to 31 046) | 0.96 (0.95 to 0.97) | 853.2 | 179.6 |
| half lookups, half updates | 1 | 857 (856 to 1 406) | 1 107 (763 to 1 112) | 1.29 (0.54 to 1.30) | 176.3 | 385.8 |
| half lookups, half updates | 8 | 3 874 (2 763 to 4 891) | 5 001 (4 959 to 5 001) | 1.28 (1.02 to 1.81) | 226.3 | 342.2 |
| half lookups, half updates | 32 | 6 839 (6 787 to 7 303) | 9 784 (9 245 to 10 017) | 1.35 (1.34 to 1.48) | 630.1 | 339.6 |
| inserts in rising order | 1 | 41 222 (39 944 to 50 424) | 34 589 (33 740 to 36 854) | 0.84 (0.73 to 0.84) | 12.4 | 18.9 |
| inserts in rising order | 8 | 57 742 (52 063 to 78 966) | 57 285 (53 427 to 57 586) | 1.00 (0.73 to 1.03) | 62.0 | 50.6 |
| inserts in random order | 1 | 4 211 (4 200 to 4 217) | 2 780 (2 754 to 2 781) | 0.66 (0.65 to 0.66) | 209.3 | 391.2 |
| inserts in random order | 8 | 5 219 (3 926 to 5 705) | 5 026 (4 954 to 5 354) | 0.96 (0.87 to 1.36) | 436.3 | 412.3 |

99th percentile of single operations, in µs, medians of the rounds:

|Case|Threads|1.0.6|this engine|
|---|---:|---:|---:|
| lookups | 1 | 377 | 524 |
| lookups | 8 | 557 | 704 |
| lookups | 32 | 2 425 | 2 359 |
| half lookups, half updates | 1 | 20 447 | 1 835 |
| half lookups, half updates | 8 | 15 466 | 5 112 |
| half lookups, half updates | 32 | 41 943 | 23 069 |
| inserts in rising order | 1 | 32 | 84 |
| inserts in rising order | 8 | 1 573 | 704 |
| inserts in random order | 1 | 623 | 1 147 |
| inserts in random order | 8 | 32 506 | 9 699 |

- **Faster:** scans take 52 and 80 % less time, and whole rows by an index 78 % less. They use 20, 51 and 46 % more CPU time.
- **Slower:** with one thread, there are 31 % fewer lookups, 34 % fewer inserts in random order and 16 % fewer in rising order. With 8 threads there are 21 % fewer lookups, and with 32 threads 4 % fewer. With one thread, a lookup
  uses 2.1 times as much CPU time.
- **Not decided:** inserts with 8 threads. In some rounds this engine was faster, in others 1.0.6.
- **The disk was slow in 17 of the 78 runs:** more than a tenth of their seconds had flushes of over 0.8 ms on average. All of them are runs with updates, or with inserts in random order and 8 threads. It can be the
  work of the runs themselves. With updates and 1 or 8 threads, this was so in all six runs of 1.0.6 and in one of six of this engine, so these comparisons don't show who is faster. With 32 threads it was so in all runs of both.

**Small tables:** 100 000 rows of 966 bytes, 6 rounds. `seq` was filled in the order of the primary key, and `rnd` in random order. Both engines had a pool of 10 MB, `flush_method=fsync`, two log files of 32 MB,
and otherwise their defaults. "Not cached" means that the files were dropped from the page cache of Linux before each run, and "cached" that all of them were read into it. The sums
over all rows were the same in both engines. Microseconds for each row, over all threads together:

|Case|Threads|Page cache|1.0.6|this engine|CPU, 1.0.6|CPU, this engine|
|---|---:|---|---:|---:|---:|---:|
| scan of `seq` | 1 | not cached | 4.46 (4.43 to 4.49) | 2.46 (2.39 to 2.54) | 8.20 | 10.73 |
| scan of `rnd` | 1 | not cached | 15.65 (15.63 to 15.67) | 3.57 (3.48 to 3.63) | 9.19 | 14.89 |
| whole rows by an index in random order | 1 | not cached | 141.97 (141.48 to 142.85) | 37.95 (37.30 to 38.40) | 85.33 | 141.33 |
| lookups | 8 | not cached | 19.97 (19.61 to 20.31) | 18.83 (18.14 to 19.30) | 131.62 | 122.95 |
| scan of `seq` | 1 | cached | 4.21 (4.14 to 4.24) | 2.25 (2.23 to 2.36) | 8.07 | 7.93 |
| scan of `rnd` | 1 | cached | 6.75 (6.75 to 6.77) | 3.23 (3.20 to 3.37) | 6.75 | 10.73 |
| whole rows by an index in random order | 1 | cached | 63.81 (63.65 to 64.67) | 34.48 (34.03 to 34.90) | 63.75 | 102.00 |
| lookups | 1 | cached | 70.32 (69.92 to 70.85) | 75.27 (74.77 to 76.23) | 70.33 | 75.25 |
| lookups | 8 | cached | 16.50 (16.05 to 16.68) | 11.99 (11.91 to 12.09) | 129.46 | 93.91 |

- Of these, only the lookups with one thread and cached files are slower than in 1.0.6, by 7 %. With 8 threads they take 27 % less time, and 6 % less if the files aren't cached.
- Whole rows by an index take 73 % less time, and 46 % less if the files are cached. In [an older entry](#2026-12-27--scans-from-the-disk-beside-106-937) they took longer
  than in 1.0.6. They still use 66 and 60 % more CPU time.
- Scans take 45 to 77 % less time. Only the scan of `seq` with cached files uses no more CPU time than in 1.0.6.

**Not measured:** where the time of the filling goes on a quiet machine, other settings of this engine, and the effect of each single commit.

---

## 2026-12-28 — Builds of both engines (#901)

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What was measured:** searches, and the insert, copy and join of `ib_perf1`, with three builds of this engine and three of InnoDB 1.0.6
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)). Each build of one engine has a counterpart of the other, so that they can be compared fairly.
**Commit:** c611eff2, on top of 3ed08bf3. It was merged later on top of others, as 3b62a556.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files in memory (`/dev/shm`). The load average was between 0.9 and 2.2. In the
first of the four rounds, another build ran for 21 seconds.
**Build:** this engine with `--release`, with `--profile release-lto`, and with that and a profile of a run (PGO). 1.0.6 with gcc and `-O2`, with `-O3 -flto`, and
with that and a profile. Both engines learned from the same program, YCSB: loading 100 000 rows, and then the workloads A, C and D for 10 seconds each with one thread.
**Method:** four rounds with all programs in random order, one thread on one CPU, a pool of 512 MB. The searches are 1 000 000 for random keys in a table with
200 000 rows (a key of 8 bytes and a value of 100 bytes), with `ib_cursor_moveto` and `ib_cursor_read_row`, and 1.0.6 ran without its adaptive hash index.
`ib_perf1` had 640 000 rows, and 1.0.6 its hash index. All values are medians, with the lowest and the highest value.
This entry replaces no older one.

Microseconds for one search or one row:

|This engine|`release`|`release-lto`|with PGO|
|---|---:|---:|---:|
| closest key | 2.85 (2.83 to 2.89) | 2.57 (2.55 to 2.58) | 1.98 (1.97 to 1.99) |
| exact key | 2.81 (2.78 to 2.82) | 2.55 (2.52 to 2.56) | 1.98 (1.97 to 1.98) |
| insert | 4.80 (4.76 to 4.83) | 4.10 (4.09 to 4.11) | 3.11 (3.11 to 3.13) |
| copy | 8.49 (8.41 to 8.62) | 7.21 (7.07 to 7.26) | 5.18 (5.11 to 5.22) |
| join | 2.40 (2.37 to 2.42) | 2.06 (2.03 to 2.07) | 1.73 (1.72 to 1.74) |

|1.0.6|`-O2`|`-O3 -flto`|with PGO|
|---|---:|---:|---:|
| closest key | 2.36 (2.35 to 2.38) | 2.32 (2.31 to 2.33) | 1.88 (1.87 to 1.91) |
| exact key | 2.27 (2.26 to 2.27) | 2.21 (2.20 to 2.22) | 1.86 (1.83 to 1.87) |
| insert | 1.60 (1.60 to 1.61) | 1.62 (1.60 to 1.62) | 1.36 (1.35 to 1.38) |
| copy | 2.21 (2.21 to 2.22) | 2.14 (2.12 to 2.15) | 1.81 (1.79 to 1.83) |
| join | 0.81 (0.80 to 0.82) | 0.80 (0.80 to 0.81) | 0.67 (0.66 to 0.68) |

- **`release-lto`** takes 9 to 15 % off the time of this engine, and `-O3 -flto` at most 3 % off that of 1.0.6.
- **PGO** takes another 16 to 28 % off here, and 15 to 19 % off there.
- **This engine beside 1.0.6**, each with PGO: 1.05 to 1.07 times the time for a search, 2.3 for an insert, 2.9 for a copy and 2.6 for a join. With
  `release` and `-O2` it is 1.21 to 1.24, 3.0, 3.8 and 3.0.

**Not measured:** several threads, larger rows, files on a disk, and a profile from the workload that is measured.

---

## 2026-12-27 — Whole rows by an index in random order, and lookups beside them (#884, #915)

**What changed:** a scan of a secondary index that looks up whole rows reads the leaves of the table ahead
([issue #884](https://github.com/inno-rs/inno-rs/issues/884)). Then it no longer makes them young while others use
the pool, if the table is larger than the pool ([issue #915](https://github.com/inno-rs/inno-rs/issues/915)).
**Commit:** "read-ahead" is the engine of 8f2d336d. "Both" is the same with the change for #915. "Off" is 8f2d336d with `read_ahead=off`.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files on an NVMe SSD. No other measurements or builds ran, but the
load average was between 1 and 11 in the runs with the disk.
**Build:** `cargo bench` (the release profile), the hash pool.
**Method:** `benches/scan_speed.rs` for the scans, with 200 000 rows of 1 000 bytes, files in the page cache of the system, and a limit of the pool plus
256 MB for all memory. The index is in random order (`index-random`), and the table that is in the pool has an index with regular jumps (`index`).
`benches/scan_pages.rs` for the lookups, with a pool of 64 MB, tables of 8 times the pool, `O_DIRECT` and 8 seconds for each run. One
thread looks up rows in a table of twice the pool, 80 % of them in a fifth of it. The variants took turns. There were 3 rounds, but 2 for the
scans with "off", and 10 with the table in the pool. All values are medians, with the lowest and the highest value.
This entry replaces no older one.

### In short

- Whole rows by an index in random order are 5.5 to 5.9 times as fast as without read-ahead.
- Read-ahead alone left only 5 % of the lookups beside such a scan as fast as from the pool. With #915 it is 68 %, and 72 % without read-ahead. The
  scan loses 3 %.
- There are still 42 % fewer lookups than beside a scan without read-ahead, which reads at a sixteenth of the speed and leaves them the disk.
- With the table in the pool, both changes together cost 2.8 %.

### Scans

MB of rows per second.

|Whole rows by an index|off|read-ahead|both|
|---|---:|---:|---:|
| random order, 100 MB pool | 11.7 (11.6 to 11.8) | 61.0 (60.2 to 64.7) | 64.1 (60.8 to 64.5) |
| random order, 20 MB pool | 8.2 (8.2 to 8.2) | 46.7 (46.4 to 49.8) | 48.6 (46.8 to 48.7) |
| table in the pool | 135.2 (134.0 to 138.6) | 133.0 (132.0 to 136.1) | 131.4 (130.0 to 135.0) |

A scan brought 1 966 to 2 007 MB of pages into the pool of 100 MB, and 3 030 to 3 042 MB into that of 20 MB. In all variants 242 MB of that
came from the disk, and the rest from the page cache.

With the table in the pool, the median of the differences within a round is -2.8 % from off to both (-4.3 to +0.7), and -0.9 % from read-ahead to both
(-4.5 to +1.7). `callgrind` counts about 14 300 instructions for a row in all variants. Read-ahead has 90 more, and the rule of #915 about 17.

### Lookups beside a scan

|Beside|Lookups per second|Took less than 35 µs, %|99 % took less than, µs|Scan, MB/s|
|---|---:|---:|---:|---:|
| nothing | 16 160 (15 959 to 22 855) | 85.2 | 816 | |
| a scan of the table | 9 244 (9 058 to 9 340) | 82.3 | 1 418 | 596 (595 to 605) |
| whole rows by an index, off | 10 164 (8 278 to 10 217) | 72.5 | 1 036 | 3.4 (2.6 to 3.4) |
| whole rows by an index, read-ahead | 1 957 (1 908 to 2 024) | 4.8 | 1 965 | 54.6 (53.7 to 54.7) |
| whole rows by an index, both | 5 845 (5 772 to 6 051) | 68.0 | 1 553 | 52.9 (52.5 to 53.6) |

**Not measured:** tables of 1.1 to 4 times the pool in the engine, several such scans at once, and the pools other than the default one. In
the simulation (`benches/eviction.rs`, part `rows`), a scan of a table of 1.1 times the pool reads 3.7 times as much beside searches.

## 2026-12-27 — A search that doesn't wait (#901)

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What was measured:** reading one row by its primary key, before and after the search tries it without waiting first
([issue #901](https://github.com/inno-rs/inno-rs/issues/901)), and InnoDB 1.0.6 with and without its adaptive hash index.
**Commits:** 47b64fc9 (before), and the same commit with this one change (after). The change was merged later on top of others, as a83fcc3f.
**Machine:** Threadripper 3970X, 32 cores, Linux 7.0, files in memory (`/dev/shm`). The load average was between 1.9 and 5.8, our own threads included.
**Build:** the release profile, the hash pool.
**Method:** two rounds, each with all versions in random order. Values are medians, with the lowest and the highest value. One search: a C program with one thread on
one CPU, a table with 200 000 rows (a key of 8 bytes and a value of 100 bytes), a pool of 512 MB, 2 000 000 searches for random keys, all in one transaction, with
`ib_cursor_moveto` and `ib_cursor_read_row`. YCSB: 200 000 rows of about 1 KB, a pool of 1 GB, 4 seconds after 1 second of warming up, `flush_log_at_trx_commit=0`.
This entry replaces no older one.

### One search

Nanoseconds. "Closest" asks for the first row from a key on, and "exact" only for a row with this key.

|Version|closest|exact|
|---|---:|---:|
| before | 6 640 (6 607 to 6 673) | 6 079 (6 012 to 6 147) |
| after | 3 333 (3 318 to 3 348) | 3 112 (3 107 to 3 117) |
| 1.0.6 without the hash index | 2 360 (2 360 to 2 360) | 2 230 (2 227 to 2 234) |
| 1.0.6 with the hash index | 1 073 (1 064 to 1 082) | 786 (785 to 787) |

### YCSB

Operations per second.

|Workload|Threads|before|after| |
|---|---:|---:|---:|---:|
| C | 1 | 64 826 (64 175 to 65 477) | 92 233 (91 289 to 93 177) | +42 % |
| C | 32 | 580 719 (580 238 to 581 200) | 715 511 (709 079 to 721 943) | +23 % |
| A | 1 | 17 164 (16 877 to 17 450) | 19 730 (19 534 to 19 926) | +15 % |
| A | 32 | 76 095 (75 379 to 76 811) | 83 135 (82 632 to 83 637) | +9 % |

### How the first try ends

In % of all searches, with 32 threads. One run of 3 seconds each, with a temporary patch that counts.

|Workload|Pool|found|leaf not in memory|latch of the leaf|row needs the ordinary way|
|---|---|---:|---:|---:|---:|
| C | 1 GB | 99.48 | 0.51 | 0.003 | 0 |
| A | 1 GB | 75.23 | 4.09 | 20.12 | 0.56 |
| C | 64 MB | 84.96 | 14.94 | 0.09 | 0 |
| A | 64 MB | 66.22 | 16.15 | 16.97 | 0.63 |

---

## 2026-12-27 — Scans from the disk beside 1.0.6 (#937)

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What was measured:** one scan of a table of about ten times the buffer pool, and whole rows by a secondary index, with this engine and with InnoDB 1.0.6.
The runs were made for [issue #901](https://github.com/inno-rs/inno-rs/issues/901), and also have reads of single rows, which aren't listed here.
**Commit:** 1371cf9a with the change that was merged later as 00c4750c (a page that is waited for is read from the page cache at once).
This is older than read-ahead for whole rows by an index (f6cd7637) and than `scan_pages=own` as the default (68b5a57d), so it has neither.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0, files on a Crucial T500 SSD with ext4. The load average was 5.0 before the first round, and 1 to 2 after each of
the five.
**Build:** the release profile, the hash pool.
**Method:** `capi/ctest/c/large_data.c`, the same C program linked with each library, one thread, 5 rounds with the versions in random order. Each table has 100 000 rows
with 966 bytes in four columns. `seq` was filled in the order of the primary key (a file of 122 MB), and `rnd` in random order with 8 threads (189 MB). Both engines had a pool of 10 MB,
`flush_method=fsync` and two log files of 32 MB, and otherwise their defaults, so this engine had `read_ahead=tree` and `scan_pages=off`. "Not cached" means that the files were dropped from the page cache of Linux before
each run, and "cached" that all of them were read into it. The sums over all rows were the same in both engines. All values are medians, and the time also has the lowest and the highest value.
This entry replaces no older one.

Microseconds for each row. CPU time is that of the whole process.

|Case|Page cache|1.0.6|this engine|CPU, 1.0.6|CPU, this engine|
|---|---|---:|---:|---:|---:|
| scan of `seq` | not cached | 4.48 (4.46 to 4.54) | 2.55 (2.51 to 2.59) | 8.22 | 11.43 |
| scan of `rnd` | not cached | 16.03 (16.00 to 16.05) | 3.62 (3.58 to 3.71) | 9.20 | 15.54 |
| scan of `seq` | cached | 4.21 (4.15 to 4.23) | 2.37 (2.27 to 2.38) | 8.06 | 8.54 |
| scan of `rnd` | cached | 6.76 (6.74 to 6.78) | 3.28 (3.16 to 3.32) | 6.75 | 11.31 |
| 6 000 whole rows by an index in random order | not cached | 141.33 (141.12 to 141.72) | 191.50 (187.55 to 193.63) | 85.33 | 168.83 |
| 6 000 whole rows by an index in random order | cached | 63.87 (63.83 to 64.52) | 92.15 (89.07 to 97.07) | 63.83 | 104.17 |

- A scan takes 43 % less time than in 1.0.6 if the leaves are in order in the file, and 77 % less if they aren't. It uses 39 and 69 % more CPU time.
- Whole rows by an index took 36 % longer than in 1.0.6, and 44 % with the files in the page cache.

**Not measured:** the pages that were read ahead, more than one scan at a time, other settings of 1.0.6, `O_DIRECT`, and whole rows by an index with the read-ahead that they have since f6cd7637.

---

## 2026-12-27 — Pages of their own for scans: two cases again (#888)

**What was measured:** the two cases that the entry below left open: four scans at once in a pool of 64 MB, and lookups with everything in memory
([issue #888](https://github.com/inno-rs/inno-rs/issues/888)).
**Commit:** ec99d485.
**Machine:** as in the entry below. No other work was in the lists of busy processes before the runs, after 20, 40 and 60 of them.
**Build and method:** as below, but only `off` and `own`, with 20 runs of each. The two ran one directly after the other, in random order, and so did the pairs.
All values are medians, with the lowest and the highest value.
This entry replaces no older one.

- **Lookups in memory, without scans, are as fast with `own` as with `off`.** The cost of 2 or 3 % that wasn't ruled out isn't there.
- **Beside four scans, there are 3.4 times as many lookups, and the scans are about 11 % slower.** Both are medians of the pairs. The loss of the scans
  was between 1 and 31 %.

|Case|Measure|off|own|own / off, median of the pairs|mean and standard error|
|---|---|---:|---:|---:|---:|
| in memory | lookups per second | 87 845 (85 367 to 90 320) | 88 010 (85 569 to 90 773) | 1.004 | 0.9995 ± 0.0050 |
| 4 scans of 8x | lookups per second | 1 494 (1 064 to 1 679) | 5 029 (4 271 to 5 656) | 3.42 | 3.73 ± 0.17 |
| 4 scans of 8x | all scans, MB of rows per second | 1 210 (1 131 to 1 609) | 1 114 (1 015 to 1 142) | 0.893 | 0.846 ± 0.025 |
| 4 scans of 8x | MB read from the disk | 4 330 (3 782 to 5 373) | 5 205 (4 755 to 5 292) | 1.19 | 1.14 ± 0.03 |

With `off`, the four scans don't have one speed. In 12 of the 20 runs, they got 1 131 to 1 221 MB/s and there were 1 435 to 1 564 lookups per
second. In 6 runs, it was 1 490 to 1 522 MB/s and only 1 064 to 1 100 lookups. In the other two, it was about 1 590 MB/s and 1 670 lookups, with the
fewest reads. The reason wasn't looked for. With `own`, all runs were between 1 015 and 1 142 MB/s.

## 2026-12-27 — Pages of their own for scans: the engine (#888)

**What was measured:** the setting `scan_pages` in the engine, with its values `off`, `own` and `counted`
([issue #888](https://github.com/inno-rs/inno-rs/issues/888)). After this, `own` became the default.
**Commit:** the engine of e8fd6f0b, and `benches/scan_pages.rs` as committed in a7b048c4.
**Machine:** Threadripper 3970X, 16 of its 32 cores with both threads, Linux 7.0, files on a Crucial T500 SSD. The lists of busy
processes before each round show no other work, but the load wasn't recorded during the runs.
**Build:** `cargo bench` (the release profile), the hash pool, `flush_method=O_DIRECT`, `read_ahead=tree`.
**Method:** tables with rows of 1 000 bytes: 8 times the pool ("8x"), 1.1 times and half of it, and one of twice the pool for the lookups. One thread
looks up single rows, 80 % of them in the first fifth of that table. The scans of 8x begin at different places and go round and round, for 4 seconds with 64 MB and 8 with 1 GB.
"In a row" is 20 scans one after the other, and 6 with 1 GB. The three settings ran one directly after the other, in random order. All values
are medians, with the lowest and the highest value. There were 5 runs of each, but 20 of one scan of 8x and of the scans of 0.5x with 64 MB, and
10 of one scan of 8x with 1 GB: 285 in all.
This entry replaces no older one.

### In short

- Beside scans of tables larger than the pool, there are 3 to 6 times as many lookups with `own` as with `off`.
- With `counted`, there are 12 to 29 % fewer lookups than with `own`. Scans of 1.1x in a row read 23 % (1 GB) and 34 % (64 MB) less than with
  `own`, but are only 1 to 3 % faster on this disk.
- Large scans alone, scans of a table that fits, and lookups in memory show no clear difference.

### Lookups beside scans

Lookups per second.

|Beside|Pool|off|own|counted|
|---|---|---:|---:|---:|
| 1 scan of 8x | 64 MB | 2 844 (2 821 to 2 871) | 13 249 (13 171 to 13 375) | 11 438 (11 325 to 11 491) |
| 1 scan of 8x | 1 GB | 2 897 (2 886 to 2 910) | 15 167 (15 093 to 15 244) | 13 315 (13 090 to 13 367) |
| 4 scans of 8x | 64 MB | 1 519 (1 108 to 1 553) | 4 889 (4 180 to 5 345) | 3 555 (3 441 to 3 631) |
| 16 scans of 8x | 64 MB | 817 (802 to 828) | 3 870 (3 171 to 4 109) | 2 741 (2 489 to 2 917) |
| 16 scans of 8x | 1 GB | 397 (373 to 424) | 2 544 (2 455 to 2 608) | 2 082 (2 030 to 2 458) |
| scans of 1.1x in a row | 64 MB | 2 836 (2 792 to 2 845) | 11 760 (11 579 to 11 877) | 10 335 (10 218 to 10 411) |

How many of the lookups found their pages in memory isn't known exactly, but there are two measures. The first is a lower bound: every page that was
read without read-ahead counts as a miss of a lookup, although some of them were read by the scans. With `off` this bound says little.
In %:

|Beside|Pool|off|own|counted|
|---|---|---:|---:|---:|
| 1 scan of 8x | 64 MB |  | at least 83 | at least 79 |
| 1 scan of 8x | 1 GB |  | at least 85 | at least 83 |
| 4 scans of 8x | 64 MB |  | at least 81 | at least 73 |
| 16 scans of 8x | 64 MB |  | at least 81 | at least 72 |
| 16 scans of 8x | 1 GB |  | at least 82 | at least 79 |
| scans of 1.1x in a row | 64 MB |  | at least 82 | at least 78 |

The second is the share of the lookups that took less than 35 µs, in %. The disk needs longer. But with many scans, a lookup can be slower although its pages are
in memory, so this is too low:

|Beside|Pool|off|own|counted|
|---|---|---:|---:|---:|
| 1 scan of 8x | 64 MB | 8.3 | 81.8 | 77.7 |
| 1 scan of 8x | 1 GB | 8.6 | 84.0 | 81.1 |
| 4 scans of 8x | 64 MB | 2.1 | 71.3 | 59.8 |
| 16 scans of 8x | 64 MB | 0.9 | 66.0 | 55.9 |
| 16 scans of 8x | 1 GB | 0.0 | 66.8 | 60.6 |
| scans of 1.1x in a row | 64 MB | 13.2 | 80.7 | 76.5 |

The hit rates differ from those of the simulation below. That one has a fixed ratio, one scanned page for each search. In the engine, a
scan runs much faster than the lookups: beside one scan with 1 GB, about 13 pages were scanned for each lookup with `off`, and 2.5 with `own`. The lookups are
also distributed in another way. How much each of these matters wasn't measured.

99 % of the lookups took less than this, in µs:

|Beside|Pool|off|own|counted|
|---|---|---:|---:|---:|
| 1 scan of 8x | 64 MB | 1 215 | 717 | 720 |
| 1 scan of 8x | 1 GB | 1 170 | 649 | 665 |
| 4 scans of 8x | 64 MB | 2 356 | 2 059 | 2 216 |
| 16 scans of 8x | 64 MB | 3 744 | 2 606 | 2 840 |
| 16 scans of 8x | 1 GB | 9 358 | 5 286 | 5 696 |
| scans of 1.1x in a row | 64 MB | 1 396 | 937 | 904 |

All scans together, in MB of rows per second:

|Beside|Pool|off|own|counted|
|---|---|---:|---:|---:|
| 1 scan of 8x | 64 MB | 567 (560 to 571) | 570 (563 to 584) | 563 (559 to 568) |
| 1 scan of 8x | 1 GB | 572 (570 to 578) | 569 (563 to 582) | 561 (558 to 573) |
| 4 scans of 8x | 64 MB | 1 200 (1 053 to 1 465) | 1 120 (1 062 to 1 124) | 1 104 (1 082 to 1 120) |
| 16 scans of 8x | 64 MB | 883 (854 to 963) | 1 205 (1 119 to 1 232) | 1 156 (1 148 to 1 220) |
| 16 scans of 8x | 1 GB | 1 251 (1 240 to 1 279) | 1 252 (1 206 to 1 278) | 1 240 (1 213 to 1 266) |
| scans of 1.1x in a row | 64 MB | 552 (545 to 553) | 565 (560 to 576) | 567 (558 to 569) |

With 4 scans, `off` varies a lot. This case was [measured again](#2026-12-27--pages-of-their-own-for-scans-two-cases-again-888) with more runs.

### Scans alone

MB of rows per second.

|Scans|Pool|off|own|counted|
|---|---|---:|---:|---:|
| one scan of 8x | 64 MB | 583 (573 to 594) | 590 (578 to 600) | 578 (568 to 587) |
| one scan of 8x | 1 GB | 581 (572 to 589) | 588 (581 to 596) | 580 (565 to 592) |
| scans of 1.1x in a row | 64 MB | 565 (563 to 575) | 578 (574 to 586) | 588 (579 to 603) |
| scans of 1.1x in a row | 1 GB | 581 (577 to 585) | 592 (580 to 592) | 598 (594 to 602) |
| 20 scans of 0.5x in a row | 64 MB | 649 (642 to 673) | 658 (638 to 677) | 657 (639 to 679) |

The time of one scan of 1.1x in seconds, as the median of each run, and what all of them read from the disk in MB:

|Measure|Pool|off|own|counted|
|---|---|---:|---:|---:|
| seconds | 64 MB | 0.120 (0.119 to 0.121) | 0.118 (0.116 to 0.118) | 0.115 (0.111 to 0.117) |
| seconds | 1 GB | 1.874 (1.867 to 1.888) | 1.842 (1.841 to 1.876) | 1.818 (1.803 to 1.826) |
| MB read | 64 MB | 1 585 (1 585 to 1 585) | 1 544 (1 533 to 1 544) | 1 014 (1 004 to 1 015) |
| MB read | 1 GB | 7 606 (7 606 to 7 606) | 7 592 (7 592 to 7 592) | 5 813 (5 790 to 5 960) |

### Lookups in memory

Per second.

|Beside|Pool|off|own|counted|
|---|---|---:|---:|---:|
| no scan, all in memory | 64 MB | 89 310 (82 838 to 91 507) | 86 634 (85 763 to 90 737) | 87 679 (84 990 to 90 503) |

In pairs of runs, `own` was 0.8 ± 2.2 % slower than `off` and `counted` 0.6 ± 1.5 % (mean and standard error of 5 pairs), so a cost of 2 or 3 % isn't ruled out.

**Not measured:** slower disks, several threads of lookups, `io_uring`, and the pools other than the default one.

## 2026-12-27 — The C interface without a global mutex (#750)

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What changed:** every C call that runs engine code locked one global mutex to get the async runtime, and `ib_trx_begin`
locked it again to get the engine. One read of YCSB took it six times. Now a transaction and a cursor keep the runtime, and only
calls without such a handle take the mutex, once ([issue #750](https://github.com/inno-rs/inno-rs/issues/750), step 8).
**Commit:** 3f3baced, measured as a48538a4 before it was merged. **Before:** e31f2c89.
**Machine:** Threadripper 3970X (32 cores, 8 L3 caches for 4 cores each), Linux 7.0. Nothing else ran.
**Build:** `--release`.
**Method:** one hardware thread of each of the 32 cores, files on tmpfs, all runs in random order. YCSB: 200 000 rows
of about 1 KB, a pool of 1 GB, Zipfian keys, 5 seconds after 2 seconds of warm-up. `ib_perf1`: 640 000 rows. All values are medians, with the
lowest and the highest value and the number of runs. The round was stopped early, so some entries have only 2 runs.
This entry replaces no older one.

### In short

- Calls that only read are faster from 8 threads on: YCSB C 6.9 times as fast with 32 threads, and the join 7.4 times.
- YCSB A, inserts and copies aren't clearly faster or slower. YCSB A still falls from 8 to 32 threads, and nobody has looked
  for the reason yet.
- The join is still 4.2, 3.4 and 2.4 times slower than in 1.0.6, with 1, 8 and 32 threads
  ([issue #890](https://github.com/inno-rs/inno-rs/issues/890)).
- The number of reads depends much on which cores the threads run on, up to a factor of two.

### The waiting

With 32 threads, 74 % of the samples of YCSB C waited for the mutex before the change, and 81 % in the join.

### YCSB

Operations per second.

|Workload|Threads|before|after|
|---|---:|---:|---:|
| C | 1 | 69 966 (69 582 to 70 349; 2) | 71 511 (70 543 to 74 243; 3) |
| C | 8 | 319 441 (312 224 to 326 119; 3) | 370 341 (368 531 to 372 151; 2) |
| C | 16 | 169 621 (165 425 to 171 699; 3) | 455 574 (451 944 to 459 204; 2) |
| C | 32 | 75 677 (75 366 to 76 048; 3) | 524 037 (512 942 to 531 220; 3) |
| A | 1 | 28 466 (27 977 to 28 956; 2) | 28 788 (28 432 to 28 982; 3) |
| A | 8 | 118 116 (113 772 to 121 643; 5) | 118 374 (107 766 to 123 778; 6) |
| A | 16 | 93 844 (91 012 to 99 330; 6) | 99 944 (92 850 to 103 368; 5) |
| A | 32 | 78 598 (75 583 to 81 613; 2) | 77 790 (76 905 to 78 674; 2) |

### `ib_perf1` against 1.0.6

Rows per second.

|Workload|Threads|1.0.6|1.0.6 without its hash index|before|after|
|---|---:|---:|---:|---:|---:|
| insert | 1 | 556 284 (551 969 to 558 653; 3) | 404 724 (402 608 to 406 840; 2) | 105 387 (104 339 to 108 049; 3) | 104 493 (102 636 to 106 349; 2) |
| insert | 8 | 352 872 (347 473 to 353 222; 3) | 299 685 (298 528 to 300 842; 2) | 421 017 (412 500 to 429 355; 3) | 432 839 (413 541 to 438 390; 3) |
| insert | 32 | 181 515 (179 155 to 183 876; 2) | 165 367 (163 732 to 167 003; 2) | 185 888 (182 543 to 187 339; 4) | 188 943 (186 534 to 191 351; 2) |
| copy | 1 | 414 921 (414 167 to 416 508; 3) | 326 078 (326 029 to 326 128; 2) | 69 375 (64 361 to 69 845; 3) | 66 203 (65 639 to 66 768; 2) |
| copy | 8 | 287 980 (286 196 to 288 667; 3) | 273 469 (273 168 to 273 770; 2) | 301 740 (294 485 to 321 901; 3) | 332 807 (311 513 to 334 898; 3) |
| copy | 32 | 138 158 (137 757 to 138 559; 2) | 140 048 (139 727 to 140 368; 2) | 186 912 (180 249 to 198 839; 4) | 193 782 (187 022 to 200 541; 2) |
| join | 1 | 1 026 143 (1 019 921 to 1 029 975; 3) | 1 023 820 (1 017 737 to 1 029 903; 2) | 230 597 (229 523 to 230 715; 3) | 245 215 (245 138 to 245 292; 2) |
| join | 8 | 2 502 650 (2 356 806 to 2 552 303; 3) | 2 526 255 (2 470 701 to 2 581 810; 2) | 359 627 (337 702 to 384 741; 3) | 726 149 (719 951 to 737 876; 3) |
| join | 32 | 1 695 198 (1 653 947 to 1 736 448; 2) | 1 623 152 (1 614 012 to 1 632 292; 2) | 95 232 (63 239 to 95 920; 4) | 702 225 (695 749 to 708 702; 2) |

The adaptive hash index of 1.0.6 was really off this time, unlike with `--ib-disable-ahi`. With one thread it makes the inserts of 1.0.6 37 % faster and
the copy 27 % faster. In the join there is no visible difference. A third run without the index, with 8 threads, hung in the
copy and was ended, so it counts as failed. The reason isn't known. The switch that was built for this measurement is a possible one.

### Where the threads run (#803)

The book named 571 000 reads per second with 16 threads for the readers without a shared lock (#803), from a busy machine with
rounds between 278 000 and 738 000. This number wasn't reproduced. On the quiet machine, both versions from before the change above did, with 16 threads:

|Version|on 8 neighbouring cores, 2 threads each|spread over 32 cores|
|---|---:|---:|
| cf16e58f (#803) | 418 555 (415 996 to 422 970; 3) | 185 877 |
| 35b9fcfc | 431 397 (421 904 to 433 183; 3) | 196 133 |

The table for YCSB above has the threads spread over the 32 cores, so these numbers can't be put beside it.

## 2026-12-27 — Pages of their own for scans: a simulation (#888)

**What was tried:** scans that evict their own pages instead of those of everybody else, and three policies
that the engine doesn't have ([issue #888](https://github.com/inno-rs/inno-rs/issues/888)). It is a simulation, made before
the change of the engine, to choose the rule.
**Commit:** c9565f26, `cargo bench --bench eviction -- moved`. The check, the other policies, the table without the limit and the whole
rows by an index are from 276acd4f (`check`, `scans` and `rules`), before the traces with 64 scans were added.
**Method:** fixed traces of page numbers go through each policy. There is no file and no time, so nothing here says
how fast anything is. The searches look up single rows in a table of twice the pool, by a Zipfian distribution. "Beside" means one
scanned page for each search. "8x" is a table with 8 times as many pages as the pool. A scan reads up to 256 pages ahead.
The pools have 4,096 pages (64 MB) and 65,536 pages (1 GB).
**Limits:** the simulation knows the LRU list and not the clock. The real pool was only compared for the behaviour of today.

### In short

- With pages of their own, scans of a table larger than the pool hardly touch the hit rate of the searches.
- A counter that lets pages out of them saves reads if the same table, somewhat larger than the pool, is scanned again and
  again. It costs hits of the searches.
- Tables that fit into the pool must be left out of it. The counter learns too slowly for them.
- Many scans must share the pages. Once some of them get none, the searches lose the protection.
- 2Q, W-TinyLFU and S3-FIFO protect the searches about as well, but not many scans at once that read ahead.

### The check against the real pool

The traces of searches and scans also went through the real hash pool with its LRU list, without read-ahead, with
`lru_block_access_recency` 0 and 1000. The hit rates of the searches and of the scans agree to a tenth of a percent in every one,
also for "zipf 2x with scans" of 22 December (63.6 % and 72.0 %).

### The chosen rules

`off` is as before. `own`: a scan has up to 512 pages, twice its largest read-ahead. All scans together have an eighth of the pool, in equal parts,
but no part is smaller than 16 pages while all of them fit into a quarter. Such a scan makes no common page young. `counted`: before
such a page is evicted, its count is compared with that of the next victim of the LRU list. If it is
strictly greater, it takes that place, in the middle of the list. The counters are a count-min sketch with 8 counters of 4 bits for each frame (4 bytes),
halved after 10 counts for each frame. Both apply only to tables with more pages than the pool.

Hits of the searches beside a table that is scanned again and again, in %:

|Table|off, 64 MB|own, 64 MB|counted, 64 MB|off, 1 GB|own, 1 GB|counted, 1 GB|
|---|---:|---:|---:|---:|---:|---:|
| 0.25x | 84.5 | 84.5 | 84.5 | 87.8 | 87.8 | 87.8 |
| 0.5x | 78.3 | 78.3 | 78.3 | 82.9 | 82.9 | 82.9 |
| 0.75x | 69.8 | 69.8 | 69.8 | 74.4 | 74.4 | 74.4 |
| 0.9x | 69.8 | 69.8 | 69.8 | 75.3 | 75.3 | 75.3 |
| 1.1x | 69.8 | 87.1 | 84.6 | 75.3 | 91.4 | 89.2 |
| 1.5x | 69.8 | 87.1 | 84.7 | 75.3 | 91.4 | 89.1 |
| 2.5x | 69.8 | 87.1 | 85.0 | 75.3 | 91.4 | 89.2 |
| 8x | 69.8 | 87.1 | 86.0 | 75.3 | 91.4 | 89.9 |
| 8x, one scan | 72.1 | 87.4 | 86.9 | 77.1 | 91.4 | 90.6 |
| 4 scans of an 8x table | 68.3 | 87.1 | 85.9 | 75.2 | 91.1 | 89.9 |
| 16 scans of four 2x tables | 69.0 | 87.1 | 85.6 | 74.8 | 89.9 | 88.9 |
| 64 scans of four 2x tables | 68.9 | 84.6 | 83.0 | 73.5 | 89.9 | 88.5 |

Pages read from the disk by the searches and the scans together, in the same runs:

|Table|off, 64 MB|own, 64 MB|counted, 64 MB|off, 1 GB|own, 1 GB|counted, 1 GB|
|---|---:|---:|---:|---:|---:|---:|
| 0.25x | 48,500 | 48,500 | 48,500 | 613,600 | 613,600 | 613,600 |
| 0.5x | 68,800 | 68,800 | 68,800 | 872,400 | 872,400 | 872,400 |
| 0.75x | 399,900 | 399,900 | 399,900 | 1,309,500 | 1,309,500 | 1,309,500 |
| 0.9x | 400,100 | 400,100 | 400,100 | 6,128,500 | 6,128,500 | 6,128,500 |
| 1.1x | 400,100 | 346,900 | 341,700 | 6,128,400 | 5,338,200 | 4,949,000 |
| 1.5x | 399,900 | 346,700 | 353,600 | 6,128,300 | 5,338,100 | 5,203,500 |
| 2.5x | 399,900 | 346,700 | 353,300 | 6,128,300 | 5,338,100 | 5,445,400 |
| 8x | 400,200 | 347,000 | 350,500 | 6,128,500 | 5,338,300 | 5,413,100 |

Pages read by 20 scans of a table with nobody else there. The pool is full of other pages at the beginning:

|Table|off, 64 MB|own, 64 MB|counted, 64 MB|off, 1 GB|own, 1 GB|counted, 1 GB|
|---|---:|---:|---:|---:|---:|---:|
| 0.25x | 1,000 | 1,000 | 1,000 | 16,400 | 16,400 | 16,400 |
| 0.5x | 2,000 | 2,000 | 2,000 | 32,800 | 32,800 | 32,800 |
| 0.75x | 3,100 | 3,100 | 3,100 | 49,200 | 49,200 | 49,200 |
| 0.9x | 3,700 | 3,700 | 3,700 | 59,000 | 59,000 | 59,000 |
| 1.1x | 90,100 | 90,100 | 70,400 | 1,441,800 | 1,441,800 | 1,098,000 |
| 1.5x | 122,900 | 122,900 | 102,400 | 1,966,100 | 1,966,100 | 1,593,000 |
| 2.5x | 204,800 | 204,800 | 183,200 | 3,276,800 | 3,276,800 | 2,901,900 |

Without the limit for small tables, `counted` reads far more for a table that would fit. Pages read by 20 scans alone:

|Table|off, 64 MB|no limit, 64 MB|off, 1 GB|no limit, 1 GB|
|---|---:|---:|---:|---:|
| 0.25x | 1,000 | 10,000 | 16,400 | 216,700 |
| 0.5x | 2,000 | 16,200 | 32,800 | 420,200 |
| 0.75x | 3,100 | 44,700 | 49,200 | 616,300 |
| 0.9x | 3,700 | 48,900 | 59,000 | 717,200 |

Other rules for `counted` weren't chosen. In the last four lines, scans make common pages young, as before.
Hits of the searches beside a 1.1x table, and pages read by 20 scans of it alone:

|Rule|hits, 64 MB|read alone, 64 MB|hits, 1 GB|read alone, 1 GB|
|---|---:|---:|---:|---:|
| `own` | 87.1 | 90,100 | 91.4 | 1,441,800 |
| `counted` | 84.6 | 70,400 | 89.2 | 1,098,000 |
| `counted`, and scans make common pages young | 79.9 | 60,900 | 83.1 | 906,000 |
| moved pages have at most 1/4 of the pool | 82.3 | 74,200 | 88.0 | 1,189,700 |
| moved pages have at most 1/8 of the pool | 84.8 | 81,800 | 89.8 | 1,311,100 |
| counted more than twice as often | 80.7 | 89,900 | 84.2 | 1,440,400 |

### Many scans at once

Hits of the searches in %, 64 MB, `own`, by the smallest part that a scan may get. Once some scans get none, the protection is gone:

|Smallest part|4 scans of an 8x table|16 scans of four 2x tables|64 scans of four 2x tables|
|---|---:|---:|---:|
| `off` | 68.3 | 69.0 | 68.9 |
| 8 pages | 87.1 | 87.1 | 87.0 |
| 16 pages (chosen) | 87.1 | 87.1 | 84.6 |
| 32 pages | 87.1 | 87.1 | 70.5 |
| 64 pages | 87.1 | 84.7 | 67.6 |
| 512 pages for the first scans, none for the others | 69.4 | 67.7 | 67.3 |

### Other policies

A pool of 64 MB. "Pages of their own" are one read-ahead window (256 pages) for each scan here, and a quarter of the pool for all, for tables of
every size. With the ghost queue, a page that comes back while its number is still remembered goes to the common part. For the recency, the simulation
gives each visit 5 us, a search 100 us more for a read and a scan 33 us; for a pool of 1 GB the second is a sixteenth as long.

|Policy|hits, no scan|hits beside 8x|read beside 8x|read, 16 scans of four 2x tables|0.5x alone, read|0.9x alone, read|hits, popular rows change|
|---|---:|---:|---:|---:|---:|---:|---:|
| off | 89.1 | 69.8 | 400,200 | 710,700 | 2,000 | 3,700 | 78.4 |
| `lru_block_access_recency` 1000 | 86.8 | 74.9 | 384,400 | 700,200 | 41,000 | 73,700 | 70.1 |
| the same, time as in a pool of 1 GB | 90.2 | 85.8 | 351,200 | 658,900 | 41,000 | 73,700 | 77.2 |
| pages of their own, no limit | 89.1 | 88.2 | 343,500 | 355,500 | 41,000 | 73,700 | 78.4 |
| the same, with the counter | 89.1 | 86.8 | 347,900 | 358,100 | 24,300 | 58,400 | 78.4 |
| 2Q | 89.2 | 87.6 | 345,500 | 651,100 | 3,100 | 73,700 | 77.4 |
| W-TinyLFU, window 1 % | 91.1 | 88.2 | 642,900 | 646,600 | 41,200 | 109,300 | 73.1 |
| W-TinyLFU, window 6 % | 91.1 | 87.8 | 645,100 | 649,200 | 49,400 | 97,200 | 73.4 |
| S3-FIFO | 90.6 | 88.8 | 344,500 | 670,400 | 4,100 | 10,100 | 77.5 |
| S3-FIFO, 10 uses for each scanned page | 90.6 | 69.8 | 421,800 | 729,600 | 2,700 | 8,600 | 77.5 |
| S3-FIFO, pages of their own | 90.6 | 89.7 | 339,100 | 349,900 | 41,000 | 73,700 | 77.5 |
| the same, with its ghost queue | 90.6 | 90.3 | 337,200 | 346,300 | 5,400 | 12,600 | 77.5 |

- **W-TinyLFU** evicts pages that were read ahead before the scan comes to them, even with a single scan.
- **2Q and S3-FIFO** have one small queue for all new pages. 16 scans that read ahead push each other's pages out of it.
- **S3-FIFO** protects nothing if each latch of a scan counts as a use. A visit has to count once.
- **`lru_block_access_recency` 1000** helps the searches, much more so in a large pool, but 20 scans of a table that fits read all of it
  20 times.
- S3-FIFO with pages of their own and its ghost queue does well without a limit for small tables. It would replace the LRU list.

### Whole rows by an index

A scan of an index in random order that looks up every row, 16 rows for each page. Pages read, 64 MB:

|Table|off|own pages for the index only|for the table too|for the table too, with the counter|
|---|---:|---:|---:|---:|
| 2x | 70,200 | 73,600 | 124,000 | 89,300 |
| 10x | 596,700 | 602,500 | 650,400 | 609,300 |

So the pages of the table that are looked up stay in the common part.

## 2026-12-27 — Read-ahead: the tree and the linear way together (#766)

**What changed:** `read_ahead=tree` becomes the default, and it now includes the linear way for
all accesses to pages ([issue #766](https://github.com/inno-rs/inno-rs/issues/766)). The creation of an
index reads its table ahead with the tree. The question was who loses if the linear way goes.
**Commit:** e91411b0 with two changes. The creation of an index asks the tree, except in the lines
"before the change". A variable of the environment, only for this measurement, switches the linear way
on beside the tree. That is "both", and "tree alone" is without it.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0.
**Build:** `--release`.
**Method:** `benches/scan_speed.rs` with more cases, 3 rounds, all runs of a round in random order. Medians, and
the range in brackets. 200,000 rows of 1,000 bytes, a pool of 100 MB if nothing else is said, hash pool,
plain page format, `std` with fsync, one thread. The files were dropped from the page cache before each run.
Scans and lookups had a limit of the pool plus 256 MB for all their memory, the creation of an index had
none. Unlike in the round of #828, nobody checked whether the disk was in its slow state, and some single
rounds are much slower than the other two.

### In short

- With the tree alone, searches by rising key and whole rows by an index in the order of the table are
  as slow as without read-ahead, or a little slower. The linear way is more than twice as fast there.
- Both together get this back, and scans stay about as fast as with the tree alone.
- Whole rows by an index in random order are about 10 % slower with both than without read-ahead
  ([issue #884](https://github.com/inno-rs/inno-rs/issues/884)).
- The creation of an index takes a fifth to a quarter less time if the table is in random order.

### Scans

MB of rows per second.

|Scan|off|linear|tree alone|both|
|---|---:|---:|---:|---:|
| forward, in order, 100 MB pool | 99.2 (98.2 to 100.5) | 439.0 (437.0 to 447.7) | 598.2 (594.4 to 615.2) | 607.2 (604.4 to 612.6) |
| backward, in order, 100 MB pool | 63.1 (48.5 to 63.4) | 265.9 (265.8 to 266.2) | 453.3 (449.1 to 455.3) | 455.8 (450.1 to 455.8) |
| forward, random order, 100 MB pool | 44.8 (44.3 to 46.1) | 44.0 (40.3 to 46.2) | 507.2 (483.6 to 518.1) | 483.6 (480.9 to 512.6) |
| backward, random order, 100 MB pool | 42.5 (42.2 to 43.3) | 44.9 (38.8 to 45.3) | 406.3 (400.0 to 408.1) | 403.7 (401.3 to 404.6) |
| forward, in order, 20 MB pool | 98.6 (97.6 to 98.8) | 442.5 (434.4 to 442.9) | 595.1 (591.5 to 604.7) | 565.4 (550.7 to 600.4) |
| backward, in order, 20 MB pool | 62.9 (62.7 to 63.3) | 262.0 (229.8 to 266.6) | 363.9 (363.2 to 370.7) | 437.7 (321.6 to 448.1) |
| forward, random order, 20 MB pool | 46.0 (45.4 to 46.2) | 43.4 (42.0 to 46.0) | 459.8 (330.5 to 460.6) | 461.9 (368.5 to 462.3) |
| backward, random order, 20 MB pool | 44.5 (38.6 to 44.6) | 44.3 (39.5 to 44.8) | 393.1 (393.1 to 394.5) | 390.2 (314.0 to 392.2) |

Two forward scans are 5 % slower in the median with both than with the tree alone: in order with 20 MB, and in random
order with 100 MB. The ranges overlap, so this can be chance, but a loss of this size can't be excluded.

A forward scan in order with 100 MB read 14,300 pages ahead with both, and 14,283 with the tree alone. The 17 more
weren't used. In a scan, the linear way starts almost no reads, because the tree is further ahead.

### Lookups

MB of rows per second. "Whole rows by an index" is a scan of a secondary index that looks up each row in the
table.

|Lookups|off|linear|tree alone|both|
|---|---:|---:|---:|---:|
| searches by rising key, table in order | 68.1 (67.4 to 68.3) | 158.9 (156.4 to 160.1) | 67.5 (67.4 to 67.7) | 156.2 (152.1 to 159.0) |
| whole rows by an index in the order of the table | 61.0 (60.7 to 62.1) | 126.0 (125.5 to 128.1) | 56.5 (55.3 to 57.1) | 128.6 (125.9 to 129.3) |
| whole rows by an index in random order | 31.1 (30.7 to 31.2) | 31.5 (28.6 to 31.6) | 28.7 (28.3 to 29.2) | 28.3 (27.8 to 28.9) |

|Pages read ahead, and those never used|off|linear|tree alone|both|
|---|---:|---:|---:|---:|
| searches by rising key, table in order | 0 | 14 207, 17 | 0 | 14 207, 17 |
| whole rows by an index in the order of the table | 0 | 14 400, 89 | 271, 187 | 14 567, 232 |
| whole rows by an index in random order | 0 | 0 | 575, 438 | 575, 438 |

With the index in random order, each scan brought 476 to 483 MB of pages into the pool, and 242 MB came from the disk with
all variants. The rest came from the page cache of the system, because the limit for the memory was 356 MB. So
the comparison is fair, but 28 to 31 MB/s isn't the speed of the disk alone.

*Guess:* in random order, the many lookups for each leaf of the index push out the leaves that were read ahead.

**Note, added later:** the index "in random order" isn't in random order. Its key is the primary key times a constant,
so the next entry is always 18,233, 113,189 or 131,422 rows away in the table, and the scan soon comes back to the same leaves.
In a calculation with an LRU list of 6,400 pages, 27,600 of the 200,000 lookups miss, and 110,000 in a really random order.
All variants had the same order, so the comparison holds, but only for such an order. The other measurements of whole rows with
`benches/scan_speed.rs` in this log have the same kind of index. Its order `index-random` is a random one.

### Creation of an index

Seconds, less is better. The key of the new index is the same in all rows, so its entries are inserted in order.

|CREATE INDEX|off|linear|tree alone|both|
|---|---:|---:|---:|---:|
| table in order, before the change | 13.1 (13.0 to 13.1) | 12.4 (12.4 to 12.6) | 13.1 (13.0 to 13.1) | 12.5 (12.4 to 12.6) |
| table in order, after the change | 13.0 (13.0 to 13.2) | 12.5 (12.5 to 12.5) | 11.2 (10.9 to 11.4) | 11.3 (11.1 to 11.3) |
| table in random order, before the change | 20.8 (20.5 to 22.6) | 22.4 (20.7 to 22.5) | 22.3 (20.7 to 22.5) | 20.7 (20.6 to 20.7) |
| table in random order, after the change | 22.3 (20.6 to 22.5) | 22.5 (22.5 to 22.6) | 16.5 (16.4 to 16.6) | 16.5 (16.4 to 16.7) |

In random order, all variants before the change do the same work, and so do `off` and `linear` after it. They
scatter from 20.5 to 22.6 s. With the tree it is 16.4 to 16.7 s.

**Not measured:** purge, updates beside these scans, `io_uring`, `O_DIRECT`, and short scans with both.

---

## 2026-12-27 — The round of benchmarks of #828

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What changed:** the comparisons that were still missing for the work since the last round
([issue #828](https://github.com/inno-rs/inno-rs/issues/828), step 13): the page formats with
other keys, the C interface, inserts while the log is full, more threads, the I/O backends and
read-ahead. The scans were measured again, and two ways to search in a page were compared.
**Commit:** 35b9fcfc. This is 785d6cf0 with changes to the benchmarks and two files of tests, so
the code of the engine is the same. The older sides of the comparisons are named below.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0. Nothing else ran. Other
programs used at most 0.4 CPUs in each section.
**Build:** `--release`, and `--profile release-lto` where it is named.
**Method:** `benches/round.py`, 5 rounds for the page formats and the C interface, and 3 for
everything else but the last section, with the runs in a random order. Up to 32 threads there is a core for each. All
values are medians. A difference is the median of the differences within a round, and the range
goes from the lowest to the highest, so it can differ a little from the difference of the two medians.
Where a disk is used, the script watches it. A run in which the disk was in its slow state was
repeated, and the text says how often.

### In short

- The truncated format halves an index of long URLs, and is 34 to 37 % faster there with a pool
  that is smaller than the index. In memory it reads URLs 7 % faster, and inserts 3 to 9 % slower
  with all keys.
- `ib_perf1` with one thread is still about 5 to 6 times slower than Embedded InnoDB 1.0.6. The
  join is 6.6 times slower with 8 threads and 17 times with 32.
- While the log is full, inserts are 4 to 11 times as fast as before. The slowest single insert
  takes longer.
- Reads get faster up to 8 threads, and then slower. With 64 threads, there are fewer than with one.
- `O_DIRECT` with the thread pool gains 12 % when the data is larger than the pool. `io_uring` with
  `O_DIRECT` is the fastest with 64 reads at once, but with 8 threads of YCSB or TPC-C it isn't.
- A scan of rows of 1 KB is 1.8 times as fast as on December 25, but slower than then beside many
  readers.
- Reading ahead in the tree is 26 to 78 % faster than the linear way if the leaves are in order,
  and 9 to 12 times as fast if they aren't.

### Page formats with different keys (#799)

300 000 rows with 100 bytes beside the key, and one thread. A URL has about 80 characters, and
all of them begin with the same 25. A UUID has 36 characters and begins with the time. Everything
is in the buffer pool and on tmpfs, unless the line names a smaller pool. Then the files are on the
disk, with `O_DIRECT`, and there are 3 rounds and not 5. The disk was slow in 5 of these 27 runs.

Pages of the index with the keys, after the load:

|Keys and order|leaves, plain|prefix|truncated|inner, plain|prefix|truncated|
|---|---:|---:|---:|---:|---:|---:|
| URL, secondary index, random | 2 401 | 2 459 | 1 151 | 17 | 17 | 9 |
| URL, primary key, random | 5 517 | 5 611 | 4 136 | 37 | 34 | 19 |
| UUID, secondary index, random | 1 435 | 1 528 | 1 241 | 9 | 5 | 5 |
| UUID, primary key, random | 4 508 | 4 545 | 4 335 | 17 | 9 | 9 |
| UUID, primary key, rising | 3 192 | 3 227 | 3 227 | 12 | 7 | 7 |
| BIGINT, primary key, random | 3 616 | 3 680 | 3 532 | 9 | 9 | 7 |
| BIGINT, primary key, rising | 2 543 | 2 565 | 2 565 | 5 | 5 | 5 |

Reads of single entries by key, entries read by scans of the whole index, and new rows, each per
second:

|Work|plain|prefix|truncated|truncated against plain|Range|
|---|---:|---:|---:|---:|---:|
| reads: URL, secondary index, random | 110 579 | 105 600 | 118 115 | **+6.7 %** | +4.0 % to +7.0 % |
| reads: URL, primary key, random | 86 694 | 82 308 | 90 762 | **+7.3 %** | +2.3 % to +8.2 % |
| reads: UUID, secondary index, random | 127 354 | 126 985 | 128 387 | **+0.8 %** | −0.7 % to +2.1 % |
| reads: UUID, primary key, random | 97 114 | 99 896 | 97 435 | **+1.8 %** | −1.7 % to +1.9 % |
| reads: UUID, primary key, rising | 108 943 | 113 323 | 107 467 | **−0.8 %** | −4.0 % to +1.5 % |
| reads: BIGINT, primary key, random | 128 324 | 127 975 | 124 306 | **−4.0 %** | −5.0 % to +1.9 % |
| reads: BIGINT, primary key, rising | 140 737 | 145 537 | 138 946 | **−1.4 %** | −2.5 % to 0.0 % |
| reads: URL, secondary index, random, 8 MB pool | 5 877 | 5 829 | 8 116 | **+37.3 %** | +34.1 % to +39.7 % |
| reads: URL, primary key, random, 16 MB pool | 5 740 | 5 903 | 6 435 | **+11.8 %** | +10.1 % to +13.8 % |
| reads: BIGINT, primary key, random, 16 MB pool | 6 605 | 6 641 | 6 748 | **+2.2 %** | −14.7 % to +18.1 % |
| scanned rows: URL, secondary index, random | 677 688 | 677 581 | 678 233 | **−0.6 %** | −1.3 % to +1.5 % |
| scanned rows: URL, primary key, random | 628 120 | 622 302 | 620 215 | **−1.6 %** | −2.1 % to −0.2 % |
| scanned rows: UUID, secondary index, random | 711 717 | 719 605 | 707 940 | **−0.8 %** | −1.3 % to −0.5 % |
| scanned rows: UUID, primary key, random | 666 393 | 670 060 | 652 910 | **−1.3 %** | −2.4 % to −0.5 % |
| scanned rows: UUID, primary key, rising | 694 847 | 690 138 | 679 283 | **−2.1 %** | −3.3 % to −1.2 % |
| scanned rows: BIGINT, primary key, random | 778 988 | 783 020 | 775 107 | **−1.3 %** | −2.7 % to +1.1 % |
| scanned rows: BIGINT, primary key, rising | 818 966 | 823 238 | 806 476 | **−1.3 %** | −3.5 % to −0.7 % |
| scanned rows: URL, secondary index, random, 8 MB pool | 327 662 | 322 623 | 446 598 | **+36.2 %** | +35.6 % to +38.2 % |
| scanned rows: URL, primary key, random, 16 MB pool | 193 511 | 193 113 | 235 741 | **+21.8 %** | +20.0 % to +22.5 % |
| scanned rows: BIGINT, primary key, random, 16 MB pool | 279 772 | 272 798 | 283 800 | **+1.4 %** | −9.3 % to +12.9 % |
| inserts: URL, secondary index, random | 47 303 | 44 377 | 44 628 | **−5.4 %** | −6.4 % to −4.4 % |
| inserts: URL, primary key, random | 67 492 | 62 739 | 65 815 | **−2.5 %** | −3.4 % to −0.6 % |
| inserts: UUID, secondary index, random | 50 106 | 48 790 | 46 496 | **−6.8 %** | −8.9 % to −5.7 % |
| inserts: UUID, primary key, random | 72 080 | 71 277 | 69 206 | **−4.6 %** | −5.3 % to −0.7 % |
| inserts: UUID, primary key, rising | 87 909 | 84 828 | 80 334 | **−9.0 %** | −9.5 % to −8.1 % |
| inserts: BIGINT, primary key, random | 82 038 | 80 652 | 78 779 | **−3.9 %** | −6.1 % to −3.2 % |
| inserts: BIGINT, primary key, rising | 100 625 | 98 076 | 91 343 | **−9.1 %** | −11.6 % to −7.2 % |
| inserts: URL, secondary index, random, 8 MB pool | 11 812 | 12 275 | 15 806 | **+34.5 %** | +31.4 % to +34.8 % |
| inserts: URL, primary key, random, 16 MB pool | 3 335 | 3 437 | 3 680 | **+10.3 %** | +10.3 % to +14.1 % |
| inserts: BIGINT, primary key, random, 16 MB pool | 3 803 | 3 827 | 3 910 | **+2.8 %** | +2.6 % to +3.1 % |

The prefix format has short separators, too, so it needs half as many inner pages as the plain one
for UUIDs. For URLs that is not so, because they have to be kept up to the place where they differ.

With numbers and a small pool, the rounds of the reads are too far apart to say anything.

### The C interface (#430): `ib_perf1` against 1.0.6

Rows per second. Each thread has tables of its own with tiny rows of two columns.

|Workload|Threads|1.0.6|this engine|Difference|Range|this engine, `release-lto`|
|---|---:|---:|---:|---:|---:|---:|
| insert | 1 | 557 997 | 108 334 | **−80.6 %** | −81.0 % to −80.3 % | 121 806 |
| insert | 8 | 357 123 | 427 413 | **+19.5 %** | +18.4 % to +21.2 % | 439 131 |
| insert | 32 | 179 109 | 188 143 | **+5.1 %** | +3.5 % to +6.7 % | 187 695 |
| copy | 1 | 418 574 | 70 019 | **−83.1 %** | −83.5 % to −83.0 % | 83 791 |
| copy | 8 | 299 348 | 314 307 | **+6.5 %** | +3.9 % to +7.3 % | 346 639 |
| copy | 32 | 139 278 | 186 359 | **+32.0 %** | +29.1 % to +45.5 % | 196 439 |
| join | 1 | 1 085 962 | 228 904 | **−78.9 %** | −79.1 % to −78.5 % | 278 790 |
| join | 8 | 2 483 701 | 375 656 | **−85.3 %** | −86.5 % to −84.0 % | 365 708 |
| join | 32 | 1 623 292 | 95 488 | **−94.2 %** | −94.2 % to −94.1 % | 93 364 |

This engine is faster than in the round of December 25, above all in the join with one thread
(228 904 against 128 786), but that round shared the machine with other programs.

**Not measured:** 1.0.6 without its adaptive hash index. The option `--ib-disable-ahi` leaves it on,
as the entry below says.

### Inserts while the log is full (#774)

**Before:** c133835d. **After:** 27b6d0c8, the next commit, which writes the oldest pages in batches
and in the background. Rows of 1 KB, 100 in a transaction, no sync at a commit, files on the disk.
It is measured once the log has been nearly full for the first time. The disk was slow in 13 of 24 runs.

`insert_ms` are the times of single inserts, and `cpu_us` is the CPU time of the process for each.

|Work and measure|before|after|Difference|Range|
|---|---:|---:|---:|---:|
| rising keys, 2 × 256 MB: `inserts_s` | 5 338 | 56 781 | **+962.3 %** | +928.2 % to +963.7 % |
| rising keys, 2 × 256 MB: `insert_ms_p50` | 0.011 | 0.011 | **−1.9 %** | −2.8 % to −0.9 % |
| rising keys, 2 × 256 MB: `insert_ms_p99` | 2.42 | 0.067 | **−97.2 %** | −97.3 % to −97.2 % |
| rising keys, 2 × 256 MB: `insert_ms_p99.9` | 2.57 | 0.106 | **−95.8 %** | −96.0 % to −95.8 % |
| rising keys, 2 × 256 MB: `insert_ms_max` | 11.2 | 19.9 | **+78.1 %** | +74.6 % to +1561.4 % |
| rising keys, 2 × 256 MB: `pages_s` | 382 | 4 059 | **+959.8 %** | +903.4 % to +963.4 % |
| rising keys, 2 × 256 MB: `cpu_us` | 50.2 | 25.0 | **−50.2 %** | −51.0 % to −49.1 % |
| random keys, 2 × 256 MB: `inserts_s` | 4 240 | 34 347 | **+721.1 %** | +710.1 % to +731.3 % |
| random keys, 2 × 256 MB: `insert_ms_p50` | 0.013 | 0.013 | **−0.8 %** | −0.8 % to +1.6 % |
| random keys, 2 × 256 MB: `insert_ms_p99` | 2.45 | 0.092 | **−96.3 %** | −96.4 % to −96.2 % |
| random keys, 2 × 256 MB: `insert_ms_p99.9` | 3.67 | 3.63 | **−0.8 %** | −5.8 % to +0.1 % |
| random keys, 2 × 256 MB: `insert_ms_max` | 18.5 | 102 | **+424.0 %** | −7.1 % to +608.7 % |
| random keys, 2 × 256 MB: `pages_s` | 382 | 6 374 | **+1586.5 %** | +1568.6 % to +1656.9 % |
| random keys, 2 × 256 MB: `cpu_us` | 62.4 | 41.6 | **−33.7 %** | −35.9 % to −32.2 % |
| random keys, 2 × 64 MB: `inserts_s` | 3 471 | 22 066 | **+536.1 %** | +527.1 % to +538.0 % |
| random keys, 2 × 64 MB: `insert_ms_p50` | 0.013 | 0.013 | **+0.8 %** | +0.8 % to +0.8 % |
| random keys, 2 × 64 MB: `insert_ms_p99` | 2.51 | 0.098 | **−96.1 %** | −96.1 % to −96.0 % |
| random keys, 2 × 64 MB: `insert_ms_p99.9` | 4.65 | 6.30 | **+35.7 %** | +34.5 % to +37.4 % |
| random keys, 2 × 64 MB: `insert_ms_max` | 13.4 | 19.8 | **+47.9 %** | −7.3 % to +792.0 % |
| random keys, 2 × 64 MB: `pages_s` | 431 | 7 525 | **+1650.0 %** | +1612.7 % to +1654.3 % |
| random keys, 2 × 64 MB: `cpu_us` | 73.8 | 55.2 | **−25.1 %** | −26.9 % to −24.7 % |
| random keys, 2 × 64 MB, 8 threads: `inserts_s` | 4 724 | 19 460 | **+317.4 %** | +311.9 % to +325.2 % |
| random keys, 2 × 64 MB, 8 threads: `insert_ms_p50` | 2.09 | 0.122 | **−94.2 %** | −94.4 % to −94.2 % |
| random keys, 2 × 64 MB, 8 threads: `insert_ms_p99` | 7.22 | 7.08 | **−2.0 %** | −6.0 % to +1.5 % |
| random keys, 2 × 64 MB, 8 threads: `insert_ms_p99.9` | 11.1 | 10.6 | **−1.6 %** | −8.6 % to +10.1 % |
| random keys, 2 × 64 MB, 8 threads: `insert_ms_max` | 106 | 430 | **+128.1 %** | +97.9 % to +609.1 % |
| random keys, 2 × 64 MB, 8 threads: `pages_s` | 666 | 6 515 | **+879.7 %** | +861.3 % to +935.5 % |
| random keys, 2 × 64 MB, 8 threads: `cpu_us` | 110 | 86.2 | **−21.9 %** | −22.2 % to −19.6 % |

The slowest insert is a single value of each run, so it differs much between the rounds. But the
medians are higher in all four cases, and with rising keys and with 8 threads every round was
slower than before. For random keys and two log files of 64 MB, so is the 99.9th percentile.

### YCSB C and A by the number of threads (#750)

**Before:** dd435de9, of December 26. **After:** the current state. Operations per second, with
200 000 rows of 1 KB, Zipfian keys, 1 GB buffer pool, no sync at a commit, files on tmpfs.

|Workload|Threads|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| C | 1 | 61 792 | 72 066 | **+12.6 %** | +10.3 % to +18.3 % |
| C | 2 | 117 610 | 148 112 | **+27.4 %** | +21.8 % to +28.0 % |
| C | 4 | 168 148 | 270 855 | **+63.5 %** | +56.4 % to +64.5 % |
| C | 8 | 155 391 | 335 874 | **+116.1 %** | +109.5 % to +118.2 % |
| C | 16 | 80 985 | 189 678 | **+144.6 %** | +134.2 % to +219.6 % |
| C | 32 | 62 887 | 77 242 | **+23.8 %** | +22.3 % to +25.2 % |
| C | 64 | 51 876 | 68 404 | **+31.2 %** | +31.1 % to +34.4 % |
| A | 1 | 26 586 | 29 270 | **+10.6 %** | +4.1 % to +16.9 % |
| A | 2 | 51 379 | 55 415 | **+7.6 %** | +6.7 % to +7.9 % |
| A | 4 | 83 903 | 86 836 | **+2.6 %** | +1.6 % to +4.2 % |
| A | 8 | 107 595 | 118 601 | **+8.3 %** | +7.7 % to +10.6 % |
| A | 16 | 88 324 | 94 686 | **+7.7 %** | +7.2 % to +15.2 % |
| A | 32 | 57 508 | 78 598 | **+37.1 %** | +36.5 % to +39.0 % |
| A | 64 | 27 147 | 42 719 | **+58.0 %** | +56.5 % to +59.6 % |

C only reads. With 16 threads, one of the three rounds had 272 916, and the others about 188 000.
Why reads fall beyond 8 threads isn't known yet.

### I/O backends (#758)

`std` is the thread pool. The files are on the disk, and none of them is in the page cache before a
run. Single reads are from 1 GB of rows, with a pool of 64 MB and little room for the page cache. The
small pool of YCSB and TPC-C has 128 MB, and the large one has 4 GB and holds everything. The disk
was slow in 14 of 180 runs. For the recovery with `std` and `fsync` it was slow in all attempts of
one round.

`cpu_us` is the CPU time of the process for each operation, page or transaction. It has the threads
of the kernel that work for the ring, but not what the kernel writes later on its own.

|Work and measure|std, fsync|std, O_DIRECT|io_uring, fsync|io_uring, O_DIRECT|
|---|---:|---:|---:|---:|
| reads, 1 task: `reads_s` | 5 075 | 5 710 | 5 020 | 5 766 |
| reads, 1 task: `read_us` | 183 | 169 | 184 | 167 |
| reads, 1 task: `read_us_p99` | 468 | 347 | 470 | 338 |
| reads, 1 task: `cpu_us` | 150 | 125 | 154 | 125 |
| reads, 8 tasks: `reads_s` | 28 623 | 30 588 | 22 408 | 29 889 |
| reads, 8 tasks: `read_us` | 246 | 238 | 338 | 248 |
| reads, 8 tasks: `read_us_p99` | 723 | 621 | 882 | 630 |
| reads, 8 tasks: `cpu_us` | 166 | 137 | 147 | 110 |
| reads, 64 tasks: `reads_s` | 74 752 | 83 483 | 76 889 | 91 044 |
| reads, 64 tasks: `read_us` | 663 | 649 | 628 | 604 |
| reads, 64 tasks: `read_us_p99` | 3 273 | 1 907 | 3 294 | 1 702 |
| reads, 64 tasks: `cpu_us` | 305 | 138 | 310 | 111 |
| commits, 1 thread: `commits_s` | 833 | 836 | 796 | 805 |
| commits, 1 thread: `commit_us` | 1 196 | 1 192 | 1 252 | 1 235 |
| commits, 1 thread: `commit_us_p99` | 1 316 | 1 308 | 1 380 | 1 370 |
| commits, 1 thread: `cpu_us` | 293 | 289 | 339 | 328 |
| commits, 8 threads: `commits_s` | 3 348 | 3 313 | 3 265 | 3 291 |
| commits, 8 threads: `commit_us` | 2 376 | 2 402 | 2 434 | 2 422 |
| commits, 8 threads: `commit_us_p99` | 2 724 | 2 695 | 2 799 | 2 663 |
| commits, 8 threads: `cpu_us` | 178 | 174 | 191 | 185 |
| commits, 64 threads: `commits_s` | 16 191 | 16 136 | 16 323 | 15 701 |
| commits, 64 threads: `commit_us` | 3 150 | 3 174 | 3 169 | 3 150 |
| commits, 64 threads: `commit_us_p99` | 13 174 | 13 006 | 12 875 | 13 900 |
| commits, 64 threads: `cpu_us` | 315 | 316 | 312 | 311 |
| commits, 8 threads, beside 64 reading tasks: `reads_s` | 64 156 | 70 202 | 56 582 | 71 115 |
| commits, 8 threads, beside 64 reading tasks: `read_us` | 891 | 838 | 1 034 | 838 |
| commits, 8 threads, beside 64 reading tasks: `read_us_p99` | 2 723 | 2 276 | 2 830 | 2 174 |
| commits, 8 threads, beside 64 reading tasks: `commits_s` | 1 740 | 1 858 | 1 630 | 1 799 |
| commits, 8 threads, beside 64 reading tasks: `commit_us` | 4 506 | 4 200 | 4 874 | 4 317 |
| commits, 8 threads, beside 64 reading tasks: `commit_us_p99` | 7 148 | 6 819 | 6 886 | 6 976 |
| commits, 8 threads, beside 64 reading tasks: `cpu_us` | 259 | 156 | 231 | 122 |
| commits, 8 threads, beside 256 reading tasks: `reads_s` | 67 864 | 72 175 | 72 225 | 81 168 |
| commits, 8 threads, beside 256 reading tasks: `read_us` | 3 110 | 2 880 | 3 000 | 2 686 |
| commits, 8 threads, beside 256 reading tasks: `read_us_p99` | 9 979 | 9 380 | 9 407 | 7 952 |
| commits, 8 threads, beside 256 reading tasks: `commits_s` | 284 | 291 | 410 | 326 |
| commits, 8 threads, beside 256 reading tasks: `commit_us` | 27 464 | 27 056 | 18 434 | 23 972 |
| commits, 8 threads, beside 256 reading tasks: `commit_us_p99` | 45 886 | 44 630 | 39 738 | 39 392 |
| commits, 8 threads, beside 256 reading tasks: `cpu_us` | 271 | 157 | 338 | 123 |
| flushing changed pages: `pages_s` | 7 430 | 9 152 | 7 444 | 8 718 |
| flushing changed pages: `cpu_us` | 114 | 116 | 113 | 80.9 |
| YCSB A, small pool, 8 threads: `ops_s` | 41 031 | 46 164 | 37 770 | 43 063 |
| YCSB A, small pool, 8 threads: `read_ms_p99` | 1.40 | 1.20 | 1.50 | 1.30 |
| YCSB A, small pool, 8 threads: `update_ms_p99` | 1.50 | 1.20 | 1.60 | 1.40 |
| YCSB A, small pool, 8 threads: `cpu_us` | 106 | 100 | 101 | 89.8 |
| YCSB A, large pool, 8 threads: `ops_s` | 111 754 | 107 850 | 119 366 | 116 461 |
| YCSB A, large pool, 8 threads: `read_ms_p99` | 0.4 | 0.4 | 0.4 | 0.4 |
| YCSB A, large pool, 8 threads: `update_ms_p99` | 0.7 | 0.7 | 0.6 | 0.6 |
| YCSB A, large pool, 8 threads: `cpu_us` | 57.9 | 59.0 | 60.1 | 62.2 |
| TPC-C, small pool, 8 threads: `tpmC` | 46 697 | 52 093 | 44 843 | 50 678 |
| TPC-C, small pool, 8 threads: `cpu_us` | 2 054 | 1 947 | 1 969 | 1 717 |
| TPC-C, large pool, 8 threads: `tpmC` | 191 213 | 192 812 | 199 792 | 201 443 |
| TPC-C, large pool, 8 threads: `cpu_us` | 872 | 864 | 870 | 880 |
| TPC-C, large pool, 8 threads, sync at commits: `tpmC` | 76 247 | 75 436 | 79 220 | 78 014 |
| TPC-C, large pool, 8 threads, sync at commits: `cpu_us` | 884 | 883 | 905 | 897 |
| recovery of 256 MB of log: `start_ms` | 9 232 | 9 192 | 9 356 | 9 320 |
| recovery of 256 MB of log: `cpu_ms` | 11 539 | 11 652 | 10 756 | 10 806 |

- With 64 reads at once, `io_uring` with `O_DIRECT` does 22 % more than `std` with `fsync`, and needs
  a third of the CPU time. Most of that comes from `O_DIRECT`: against `std` with `O_DIRECT` it does
  9 % more and needs 20 % less.
- With 8 reads at once, `io_uring` without `O_DIRECT` is 22 % slower than `std`.
- For commits and for the recovery, the four are close to each other.

### Read-ahead for scans (#766)

One thread scans 200 MB of rows of 1 KB. The values are MB of rows per second. `linear` and `tree`
are the settings of the current state. The version before is 2c986042, whose linear read-ahead found
no free frame once the pool was full. In random order, the next leaf is nearly always somewhere else in the
file. The disk was slow in 4 of 282 runs.

|Scan|off|linear, before|linear|tree|tree against linear|Range|
|---|---:|---:|---:|---:|---:|---:|
| forward, in order, 100 MB pool, std, fsync | 99.8 | 82.6 | 441 | 623 | **+41.6 %** | +40.5 % to +45.3 % |
| forward, in order, 100 MB pool, std, O_DIRECT | 83.5 | 67.4 | 452 | 622 | **+37.2 %** | +35.2 % to +38.5 % |
| forward, in order, 20 MB pool, std, fsync | 99.8 | 78.8 | 442 | 612 | **+38.1 %** | +37.8 % to +40.7 % |
| backward, in order, 100 MB pool, std, fsync | 63.1 | 54.9 | 268 | 468 | **+74.8 %** | +74.6 % to +74.8 % |
| beside 8 threads with 100 updates/s each, in order, 100 MB pool, std, fsync | 83.5 | – | 329 | 527 | **+60.4 %** | +59.9 % to +63.9 % |
| 75 rows, about 5 leaves, in order, 100 MB pool, std, fsync | 96.8 | – | 92.0 | 107 | **+17.2 %** | +15.9 % to +17.4 % |
| forward, random order, 100 MB pool, std, fsync | 46.5 | 42.8 | 45.9 | 518 | **+1028.3 %** | +1015.1 % to +1132.1 % |
| forward, random order, 100 MB pool, std, O_DIRECT | 47.1 | 44.1 | 46.5 | 531 | **+1041.3 %** | +1029.9 % to +1047.2 % |
| forward, random order, 20 MB pool, std, fsync | 45.7 | 43.1 | 45.7 | 457 | **+894.3 %** | +891.8 % to +912.4 % |
| backward, random order, 100 MB pool, std, fsync | 44.7 | 42.1 | 44.8 | 418 | **+842.2 %** | +828.8 % to +849.5 % |
| beside 8 threads with 100 updates/s each, random order, 100 MB pool, std, fsync | 41.7 | – | 41.1 | 419 | **+913.3 %** | +911.9 % to +991.1 % |
| 75 rows, about 5 leaves, random order, 100 MB pool, std, fsync | 53.0 | – | 52.6 | 72.7 | **+38.2 %** | +35.1 % to +49.2 % |
| secondary index, 20 MB pool, std, fsync | 10.1 | – | 10.1 | 14.0 | **+37.3 %** | +35.6 % to +39.6 % |
| forward, in order, 100 MB pool, io_uring, fsync | 97.8 | 85.2 | 479 | 627 | **+30.1 %** | +29.8 % to +34.8 % |
| forward, in order, 100 MB pool, io_uring, O_DIRECT | 82.0 | 72.9 | 468 | 626 | **+33.2 %** | +31.3 % to +34.0 % |
| forward, in order, 20 MB pool, io_uring, fsync | 97.7 | 85.3 | 480 | 610 | **+25.8 %** | +25.7 % to +27.8 % |
| backward, in order, 100 MB pool, io_uring, fsync | 61.8 | 56.3 | 265 | 470 | **+77.7 %** | +74.0 % to +83.3 % |
| beside 8 threads with 100 updates/s each, in order, 100 MB pool, io_uring, fsync | 83.9 | – | 349 | 529 | **+49.5 %** | +49.1 % to +56.6 % |
| 75 rows, about 5 leaves, in order, 100 MB pool, io_uring, fsync | 94.7 | – | 94.4 | 107 | **+13.5 %** | +12.1 % to +14.7 % |
| forward, random order, 100 MB pool, io_uring, fsync | 45.4 | 42.4 | 45.4 | 527 | **+1056.5 %** | +1042.4 % to +1060.8 % |
| forward, random order, 100 MB pool, io_uring, O_DIRECT | 46.4 | 43.3 | 45.5 | 539 | **+1084.4 %** | +1056.8 % to +1136.2 % |
| forward, random order, 20 MB pool, io_uring, fsync | 45.2 | 42.6 | 44.9 | 397 | **+777.4 %** | +771.0 % to +853.9 % |
| backward, random order, 100 MB pool, io_uring, fsync | 44.3 | 41.5 | 43.9 | 416 | **+845.3 %** | +838.8 % to +882.2 % |
| beside 8 threads with 100 updates/s each, random order, 100 MB pool, io_uring, fsync | 41.3 | – | 41.2 | 412 | **+895.4 %** | +894.0 % to +932.2 % |
| 75 rows, about 5 leaves, random order, 100 MB pool, io_uring, fsync | 52.3 | – | 52.6 | 73.7 | **+42.0 %** | +36.8 % to +42.2 % |
| secondary index, 20 MB pool, io_uring, fsync | 10.1 | – | 10.1 | 13.6 | **+36.6 %** | +34.7 % to +37.4 % |
| in memory, in order, 800 MB pool, std, fsync | 685 | – | 681 | 684 | **+0.4 %** | +0.2 % to +0.4 % |
| 75 rows in memory, in order, 800 MB pool, std, fsync | 554 | – | 555 | 555 | **0.0 %** | −2.6 % to +1.3 % |

The 8 updating threads were held at 100 updates a second each, and they got as many beside all
scans. How long a single update took wasn't measured.

A scan of 75 rows ends after about 5 leaves, but `tree` has begun to read ahead by then. Times in µs,
and MB and pages for each scan:

|One scan of 75 rows|linear|tree|
|---|---:|---:|
| in order, std: `scan_us` | 930 | 905 |
| in order, std: `scan_us_p99` | 1 510 | 1 509 |
| in order, std: `disk_mb` | 0.131 | 0.179 |
| in order, std: `ahead_pages` | 0 | 4.10 |
| in order, std: `unused_pages` | 0 | 2.31 |
| in order, io_uring: `scan_us` | 900 | 889 |
| in order, io_uring: `scan_us_p99` | 1 480 | 1 482 |
| in order, io_uring: `disk_mb` | 0.133 | 0.188 |
| in order, io_uring: `ahead_pages` | 0 | 4.08 |
| in order, io_uring: `unused_pages` | 0 | 2.30 |
| random order, std: `scan_us` | 1 767 | 1 259 |
| random order, std: `scan_us_p99` | 2 412 | 1 680 |
| random order, std: `disk_mb` | 0.1 | 0.232 |
| random order, std: `ahead_pages` | 0 | 11.2 |
| random order, std: `unused_pages` | 0 | 7.29 |
| random order, io_uring: `scan_us` | 1 794 | 1 205 |
| random order, io_uring: `scan_us_p99` | 2 463 | 1 746 |
| random order, io_uring: `disk_mb` | 0.099 | 0.234 |
| random order, io_uring: `ahead_pages` | 0 | 11.4 |
| random order, io_uring: `unused_pages` | 0 | 7.40 |

The scan of the secondary index only reads its entries of 16 bytes, so its MB are few. Without
read-ahead, about three quarters of its time is computing.

**Not measured:** whole rows by a secondary index, lookups of single rows in the order of their keys,
purge, and the building of an index. The linear way can help these if the leaves are in order in the
file, and `tree` does nothing for them.

### Scans with one thread (#725)

One thread scans 500 MB of rows of 1 KB by primary key, forwards, with everything in the buffer
pool. Each other line changes one thing. The columns are those of the entry of December 25: `cpu_ns` is
the CPU time of the scanning thread for each row, `others_s` the operations per second of the other
threads, and `alone_s` the same before the scans began. The disk was slow in none of the 15 runs that
use it. A limit of 500 MB/s for the disk couldn't be set, so that line is left out.

|Scan|mb_s|rows_s|cpu_ns|others_s|alone_s|engine_cpus|disk_mb_s|
|---|---:|---:|---:|---:|---:|---:|---:|
| alone | 678 | 678 373 | 1 476 |  |  | 0 | 0 |
| array pool | 684 | 683 811 | 1 463 |  |  | 0 | 0 |
| backwards | 517 | 517 165 | 1 935 |  |  | 0 | 0 |
| from the disk | 426 | 426 162 | 1 645 |  |  | 4.03 | 500 |
| inserts, 1 thread | 560 | 559 961 | 1 787 | 15 845 | 15 408 | 0.78 | 0 |
| inserts, 8 threads | 552 | 552 395 | 1 807 | 19 862 | 16 791 | 0.84 | 0 |
| inserts, 24 threads | 541 | 541 431 | 1 843 | 19 033 | 14 989 | 0.82 | 0 |
| prefix format | 680 | 680 407 | 1 471 |  |  | 0 | 0 |
| reads of another table, on a disk, 1 thread | 673 | 672 760 | 1 489 | 3 969 | 3 709 | 0.62 | 68.1 |
| reads of another table, on a disk, 8 threads | 275 | 275 188 | 1 789 | 37 097 | 25 107 | 4.12 | 472 |
| reads of another table, on a disk, 24 threads | 214 | 213 566 | 2 048 | 70 060 | 64 738 | 7.28 | 860 |
| reads, 1 thread | 532 | 532 520 | 1 879 | 64 426 | 84 288 | 0 | 0 |
| reads, 8 threads | 213 | 212 618 | 4 705 | 323 562 | 384 051 | 0 | 0 |
| reads, 24 threads | 91.0 | 91 015 | 10 990 | 505 993 | 525 389 | 0 | 0 |
| rows of 100 bytes | 81.9 | 819 027 | 1 220 |  |  | 0 | 0 |
| rows of 32 KB | 4 445 | 138 913 | 7 219 |  |  | 0 | 0 |
| secondary index alone | 14.0 | 872 201 | 1 146 |  |  | 0 | 0 |
| secondary index, whole rows | 129 | 129 061 | 7 743 |  |  | 0 | 0 |
| updates, 1 thread | 554 | 554 360 | 1 800 | 17 986 | 20 355 | 0.59 | 0 |
| updates, 8 threads | 434 | 433 622 | 2 237 | 41 779 | 63 143 | 1.41 | 0 |
| updates, 24 threads | 338 | 338 526 | 2 284 | 31 052 | 42 411 | 1.13 | 0 |
| vmcache pool | 690 | 689 501 | 1 453 |  |  | 0 | 0 |

- A row of 1 KB takes 1.5 µs, and took 2.7 µs on December 25. Since then, a scan takes several rows
  at once. That round shared the machine with other programs, and other parts of the engine have
  changed as well.
- The scan of whole rows by a secondary index takes one row at a time, and is as fast as before.
- Beside 8 and 24 reading threads the scan is **slower** than before (213 MB/s against 250, and 91 against
  278), and all of that is CPU time. These threads do 5 and 10 times as many reads now. The reason
  wasn't looked for.
- From the disk it is 426 MB/s and not 82, because linear read-ahead now makes room in a full pool.

### Halving the prefixes against counting them with AVX2 (#828, step 11)

The search in a page with prefixes halves the slots. The other way, still in the code, compares all of them, eight
at a time. 300 000 rows as in the first table, random order, one thread, everything in memory, 5
rounds that take turns. Operations per second:

|Keys and format|halving|AVX2|Difference|Range|
|---|---:|---:|---:|---:|
| reads: URL, prefix | 88 639 | 90 607 | **+1.0 %** | +0.2 % to +2.8 % |
| reads: URL, truncated | 97 373 | 98 290 | **+1.2 %** | −1.3 % to +3.2 % |
| reads: UUID, prefix | 105 052 | 107 308 | **+1.5 %** | +0.9 % to +5.0 % |
| reads: UUID, truncated | 104 372 | 105 426 | **+1.4 %** | −1.5 % to +2.3 % |
| reads: BIGINT, prefix | 136 079 | 137 725 | **+1.1 %** | −1.4 % to +4.6 % |
| reads: BIGINT, truncated | 136 071 | 134 674 | **−1.0 %** | −1.7 % to +2.2 % |
| inserts: URL, prefix | 64 835 | 65 622 | **+0.6 %** | −0.8 % to +2.6 % |
| inserts: URL, truncated | 67 308 | 67 964 | **+0.9 %** | −1.0 % to +3.2 % |
| inserts: UUID, prefix | 71 798 | 73 179 | **+1.5 %** | +0.2 % to +2.7 % |
| inserts: UUID, truncated | 71 258 | 72 065 | **+0.4 %** | −2.5 % to +1.9 % |
| inserts: BIGINT, prefix | 82 437 | 83 408 | **+0.7 %** | −1.6 % to +1.9 % |
| inserts: BIGINT, truncated | 82 730 | 80 993 | **−1.9 %** | −2.3 % to +0.2 % |

The differences are mostly within the spread of the rounds. The halving stays, because it is simpler.

---

## 2026-12-27 — What one insert costs

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What changed:** six changes that take work out of an insert
([issue #750](https://github.com/inno-rs/inno-rs/issues/750), step 3), and the
build profile `release-lto`.
**Commit:** 4f5b6e73, measured on its branch before the merge, against 27b6d0c8, on
which it is based.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0. Other programs used the
machine as well. The load was between about 30 and 55 when the numbers were taken.
**Build:** `--release`, and `--profile release-lto` where it is named.
**Method:** `ib_perf1`, which inserts rows of two columns in ascending order of the key, with a
buffer pool of 1 GB, log files of 512 MB and all files on tmpfs. The times are from runs that take
turns, on 16 processors: 12 rounds with 100,000 rows and one thread. The counts are from `callgrind`, which counts only what happens inside
of `ib_cursor_insert_row`: 40,000 inserts, of which one half belongs to the copy.

Instructions for one insert:

|Part|before|after|1.0.6|
|---|---:|---:|---:|
| The C call and the entry of the runtime | 790 | 790 | – |
| The statement: its turn, packing the call, the fields | 3 853 | 3 168 | – |
| Locks: of the table, and the check of the gap | 1 331 | 616 | 144 |
| Building the index entry | 1 066 | 1 066 | – |
| Search in the tree | 9 133 | 8 157 | 1 123 |
| Undo record, with its own mini-transaction | 4 679 | 3 957 | 1 425 |
| Change of the page, and its redo record | 5 964 | 4 090 | 2 065 |
| Adaptive hash index | – | – | 414 |
| Page splits, spread over all inserts | 1 612 | 699 | 210 |
| End of the mini-transactions | 1 371 | 1 299 | 491 |
| Statistics of the table | – | – | 2 777 |
| Everything between | 3 742 | 3 268 | 1 232 |
| **Everything** | **33 541** | **27 110** | **9 881** |

1.0.6 has the parts without a number as well, but they are so small that they are counted in
the last row. With the C interface, 1.0.6 computes statistics from time to time, and this
engine doesn't during an insert.

Other counts for one insert. The caches are simulated:

| |before|after|after, `release-lto`|1.0.6|
|---|---:|---:|---:|---:|
| Instructions | 33 541 | 27 110 | 25 194 | 9 881 |
| Locked instructions | 164 | 154 | 154 | 46 |
| Misses in the first cache, code | 1 797 | 1 639 | 1 548 | 156 |
| Misses in the first cache, data | 579 | 420 | 326 | 14 |
| Allocations | 34 | 29 | not counted | 1 |
| Calls of `realloc` | 4 | 0 | not counted | 0 |

The changes one after the other, in instructions for one insert:

|Commit|Change|after it|saved|
|---|---|---:|---:|
| 27b6d0c8 | (before) | 33 541 |  |
| c4b1a096 | Rare calls in the futures of an insert are boxed | 32 256 | 1 285 |
| 1f7a2397 | The first redo buffer has room for a small row | 30 988 | 1 268 |
| 4f4e4364 | The size and the offsets of a new record are computed once | 30 332 | 656 |
| f5c8b5b0 | No node pointer is built for each record of a page that is split | 29 417 | 915 |
| ebe0a368 | A page that is latched already needs no future | 28 929 | 488 |
| 7de1dfb4 | A cheap hash for maps with ids | 27 110 | 1 819 |

A seventh change kept the offsets of a record in place for up to 16 fields. It saved 3.7
allocations and 147 instructions, and no time that could be measured, so it was dropped.

Time for one row and thread, median and range, in ns:

|Part|Threads|before|after|after, `release-lto`|1.0.6|Difference of after|
|---|---:|---:|---:|---:|---:|---:|
| insert | 1 | 10 036 (9 861 to 13 134) | 8 895 (8 643 to 10 710) | 7 759 (7 513 to 8 388) | 1 815 (1 780 to 1 946) | **−11.3 %** |
| copy | 1 | 14 304 (13 783 to 20 757) | 12 806 (12 559 to 20 005) | 10 756 (10 577 to 11 718) | 2 305 (2 278 to 2 526) | **−10.5 %** |
| join | 1 | 7 180 (6 814 to 9 596) | 7 091 (7 046 to 10 144) | 5 817 (5 762 to 5 875) | 870 (848 to 1 405) | **−0.8 %** |

- **The gain** is 19 % of the instructions, and 11 % of the time of an insert with one
  thread. The join only reads, and didn't change.
- **`release-lto`** takes another 13 % off the insert, 16 % off the copy and 18 % off the join. A
  build of the C library from nothing took 294 and 310 s with it, and 128 and 140 s with
  `--release`, with 8 jobs at a load of 54 to 71.
- **Against 1.0.6**, an insert still needs 2.7 times as many instructions and 4.9 times as much
  time.
- **The adaptive hash index of 1.0.6** saves it 2 947 instructions for each insert. Without it
  (the variable `btr_search_enabled` was set to 0 in a copy of the program), an insert has 12 828
  instructions, and the search 4 114. Of these, 2 729 compare keys, and in this engine 2 666 do. The
  option `--ib-disable-ahi` of the test programs doesn't switch the index off, because the setting
  behind it is inverted in 1.0.6.

**With 8 threads**, the changes were only compared in an earlier series, on top of another
version of `main` (against 08e9edc8, 8 rounds, load 32 to 49). There the median of an insert went
from 27 917 to 21 224 ns, and of a copy from 36 185 to 28 849 ns. In the same series of
measurements (16 rounds, load 52 to 58) an insert with one thread took 19 % less time, and not
11 % as here. We don't know why the two differ.

**Instructions and time:** clocks in a copy of the engine from before the changes gave the search
25 % of the time of an insert, the undo record 14 % and the change of the page 15 %. They have
27 %, 14 % and 18 % of the instructions.

**Not measured:** the time of 1.0.6 without its hash index, 8 threads with 1.0.6 or with
`release-lto`, other rows, and keys in random order. That cache misses and locked instructions
explain why the time differs more than the instructions is a guess.

---

## 2026-12-26 — Reads without room in the log

**What changed:** reads no longer reserve room in the redo log, and undo records
are read without the mutex of the rollback segment
([issue #750](https://github.com/inno-rs/inno-rs/issues/750), step 4).
**Commit:** 35b10480, measured on its branch before the merge, against fb51a994 from the entry below. Between them, no other
commit changes the engine.
**Machine, build and method:** as in the entry below, with `benches/round.py --steps
scan`, 4 rounds, on cores 0 to 23, while other programs used the rest. The two rounds
ran on different days, so small differences mean nothing.

One thread scans 500 MB of rows of 1 KB, alone or beside others. Median and range
in MB/s, then the CPU time of a row in ns and the operations of the others per second:

|Scan|before|after| |CPU before|CPU after|others before|others after|
|---|---:|---:|---:|---:|---:|---:|---:|
| alone | 375 (359 to 378) | 355 (353 to 357) | **−5 %** | 2 665 | 2 821 |  |  |
| reads, 1 thread | 265 (263 to 270) | 274 (266 to 287) | **+3 %** | 3 776 | 3 657 | 45 988 | 45 333 |
| reads, 8 threads | 250 (240 to 258) | 252 (245 to 260) | **+1 %** | 4 005 | 3 963 | 60 408 | 62 936 |
| inserts, 1 thread | 295 (287 to 296) | 304 (298 to 315) | **+3 %** | 3 380 | 3 292 | 13 926 | 13 711 |
| inserts, 8 threads | 154 (147 to 204) | 301 (285 to 311) | **+95 %** | 3 647 | 3 325 | 14 623 | 15 529 |
| updates, 1 thread | 260 (250 to 287) | 275 (272 to 276) | **+6 %** | 3 696 | 3 635 | 17 164 | 16 151 |
| updates, 8 threads | 73.8 (68.8 to 78.2) | 273 (268 to 278) | **+271 %** | 5 095 | 3 606 | 19 342 | 20 160 |
| secondary index alone | 6.3 (6.3 to 6.3) | 6.3 (6.2 to 6.3) | **0 %** | 2 542 | 2 555 |  |  |
| secondary index, whole rows | 129 (128 to 130) | 130 (129 to 133) | **+1 %** | 7 739 | 7 687 |  |  |

Beside 8 updating threads the scan is 3.7 times as fast, and beside 8 inserting ones
about twice as fast. It used to wait for room in the log, which the writers had filled.

What it still waits for beside 8 updating threads was counted in three runs of 20 s with
a throwaway patch: 0.5 to 0.7 % of its time in all. Most of that is the latch that
purge takes for a new view (0.4 to 0.5 %). Room in the log was 0.0 %, page latches and
the mutex of the transaction system 0.1 % at most. So the rest is CPU time. It is
lower than before, and why wasn't checked.

The scan alone looks 5 % slower, but the code isn't the reason: in 8 pairs of runs, one
right after the other, the old program got 359 MB/s (355 to 374) and the new one 356
(353 to 376).

Beside 8 threads that read another table from the disk, the scan got 111 MB/s (102 to
126), and 136 before (131 to 155). Those threads read more than in the round before,
also without the scan (32 714 against 23 769 reads/s). Whether that is the reason
was not checked.

**Not measured:** 24 threads, and the scan of a secondary index beside writers. If the
index isn't unique, such a scan still reserves room and can wait.

---

## 2026-12-25 — The round of benchmarks of #341

**Note of 2026-12-28:** 1.0.6 was built [without its atomics](#2026-12-28--106-was-measured-without-its-atomics-901) here, so its numbers don't show how fast it really is.

**What changed:** the comparisons of
[issue #341](https://github.com/inno-rs/inno-rs/issues/341) for the
changes since the engine was complete, and YCSB, TPC-C and scans with the engine
of today.
**Commit:** fb51a994. The comparisons of two commits are listed in
`benches/round.py`.
**Machine:** Threadripper 3970X (32 cores, 64 threads), Linux 7.0. The round had
cores 0 to 23, and other programs used the rest meanwhile. They had L3 caches of
their own, but the memory bandwidth was shared. So the numbers may be lower than
on a quiet machine, and only the comparisons within this entry are safe. The runs
with 32 and 64 threads came after that and had the whole machine.
**Build:** `--release`.
**Method:** `benches/round.py`, 4 rounds with the runs in a random order, 1 to 64
threads. YCSB: 200,000 rows of 1 KB, Zipfian keys, 1 GB buffer pool, 5 s after a
warm-up of 2 s. TPC-C: 8 warehouses, 4 GB buffer pool, 10 s. No sync at a commit,
and files on tmpfs except where a disk is named. All values are medians. A difference is the median
of the differences within a round, and the range shows all four. On the 24 cores,
other programs used less than one CPU.

**Missing:** many tablespaces (#486).

### In short

- 64 rollback segments make updates up to three times as fast.
- The new page split helps small rows with 4 threads or more, mostly by 3 to 12 %. For
  random inserts of 1 KB rows it brings 21 to 80 % with 2 to 16 threads.
- The prefix format of the pages gains little, and costs a few percent in some
  cases.
- Recovery takes longer, because it writes more. Several other corrections cost
  1 to 8 %.
- `ib_perf1` with one thread is 6 to 8 times slower than Embedded InnoDB 1.0.6.
- From 8 to 16 threads, reads get slower instead of faster. With 64 threads nearly
  everything is slower than with 2.
- With 64 threads the new page split gains 23 to 32 % for ordered inserts of small
  rows.

### Typed page headers (#287)

|Workload|Threads|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| headers: A | 1 | 25 723 | 26 424 | **+2.2 %** | −4.3 % to +24.5 % |
| headers: B | 1 | 53 314 | 57 405 | **+0.5 %** | −4.5 % to +15.6 % |
| headers: C | 1 | 57 893 | 62 035 | **+7.5 %** | +1.3 % to +19.2 % |
| headers: D | 1 | 53 272 | 58 064 | **+3.7 %** | −1.1 % to +13.1 % |
| headers: E | 1 | 3 610 | 3 573 | **−0.4 %** | −3.5 % to −0.3 % |
| headers: F | 1 | 27 968 | 27 078 | **−2.2 %** | −6.7 % to +15.9 % |
| undo headers: A | 1 | 26 018 | 25 840 | **−1.4 %** | −4.8 % to +3.8 % |
| undo headers: D | 1 | 58 496 | 55 734 | **−1.1 %** | −18.1 % to +8.0 % |
| undo headers: F | 1 | 26 166 | 25 705 | **−1.8 %** | −7.5 % to +2.1 % |

There is no clear difference. Only C is faster in all rounds, and the range is
wide.

### Rollback segments (#339)

|Workload|Threads|1 segment(s)|64 segment(s)|Difference|Range|
|---|---:|---:|---:|---:|---:|
| A | 1 | 26 154 | 28 218 | **+7.7 %** | +4.6 % to +11.2 % |
| A | 2 | 34 877 | 54 598 | **+56.1 %** | +46.9 % to +59.1 % |
| A | 4 | 36 002 | 84 736 | **+136.0 %** | +133.1 % to +138.4 % |
| A | 8 | 34 924 | 107 652 | **+206.1 %** | +196.7 % to +217.9 % |
| A | 16 | 31 696 | 84 304 | **+166.0 %** | +156.5 % to +177.0 % |
| D | 1 | 53 683 | 53 448 | **−1.1 %** | −3.5 % to +3.5 % |
| D | 2 | 105 996 | 98 578 | **−5.1 %** | −7.9 % to −0.5 % |
| D | 4 | 140 485 | 145 188 | **+3.7 %** | +0.9 % to +7.1 % |
| D | 8 | 141 136 | 143 846 | **+1.9 %** | −3.6 % to +2.6 % |
| D | 16 | 77 710 | 76 616 | **−1.4 %** | −11.9 % to +7.0 % |

With one segment, updates don't get faster beyond 2 threads. D inserts little, so
the segments hardly matter there.

`split_cost` counts what threads wait for. When 8 threads insert rows of 50 B in
random order, they wait for the mutex of the rollback segment during 84 % of their
time with one segment, and during 0 % with 64.

### The prefix format (#304)

|Workload|Threads|plain|prefix|Difference|Range|
|---|---:|---:|---:|---:|---:|
| falling inserts, 1 KB | 1 | 32 832 | 29 014 | **−12.1 %** | −12.6 % to −6.4 % |
| falling inserts, 1 KB | 8 | 21 340 | 21 232 | **−1.3 %** | −3.7 % to +1.9 % |
| falling inserts, 50 B | 1 | 43 706 | 42 368 | **−2.3 %** | −4.7 % to +1.0 % |
| falling inserts, 50 B | 8 | 51 125 | 48 496 | **−5.0 %** | −6.6 % to −3.5 % |
| random inserts, 1 KB | 1 | 25 710 | 25 260 | **−1.2 %** | −9.6 % to +1.0 % |
| random inserts, 1 KB | 8 | 37 525 | 39 544 | **+1.6 %** | −0.7 % to +11.3 % |
| random inserts, 50 B | 1 | 38 367 | 38 148 | **+0.4 %** | −1.9 % to +3.8 % |
| random inserts, 50 B | 8 | 98 906 | 99 144 | **+0.2 %** | −0.1 % to +0.5 % |
| reads by secondary index, 1 KB | 1 | 82 972 | 77 959 | **−5.2 %** | −8.6 % to −1.1 % |
| reads by secondary index, 1 KB | 8 | 151 175 | 151 333 | **−1.1 %** | −2.6 % to +2.9 % |
| reads by secondary index, 50 B | 1 | 73 249 | 70 662 | **−3.6 %** | −10.6 % to +5.9 % |
| reads by secondary index, 50 B | 8 | 164 488 | 150 064 | **−6.4 %** | −14.0 % to −3.0 % |
| reads, 1 KB | 1 | 72 189 | 74 686 | **+2.5 %** | −3.0 % to +14.0 % |
| reads, 1 KB | 8 | 155 132 | 161 272 | **+4.0 %** | −2.9 % to +13.1 % |
| reads, 50 B | 1 | 77 886 | 73 927 | **−5.1 %** | −12.1 % to +3.4 % |
| reads, 50 B | 8 | 154 536 | 153 482 | **−2.5 %** | −8.7 % to +8.9 % |
| rising inserts, 50 B | 1 | 42 811 | 41 236 | **−2.4 %** | −5.1 % to +1.5 % |
| rising inserts, 50 B | 8 | 50 114 | 50 072 | **+1.0 %** | −2.5 % to +2.2 % |

One process measured both numbers of threads of a line in turn, on a table that
grew.

### The new page split (#308)

|Workload|Threads|old|new|Difference|Range|
|---|---:|---:|---:|---:|---:|
| falling inserts, 50 B | 1 | 41 245 | 41 818 | **+1.6 %** | −3.3 % to +5.5 % |
| falling inserts, 50 B | 2 | 59 802 | 59 794 | **+1.4 %** | −5.3 % to +6.6 % |
| falling inserts, 50 B | 4 | 59 111 | 63 581 | **+7.9 %** | −16.3 % to +21.4 % |
| falling inserts, 50 B | 8 | 47 746 | 49 302 | **+3.3 %** | +0.4 % to +5.2 % |
| falling inserts, 50 B | 16 | 38 984 | 43 636 | **+12.3 %** | +6.0 % to +13.7 % |
| random deletes, 50 B | 1 | 31 184 | 30 854 | **−0.7 %** | −5.8 % to +2.2 % |
| random deletes, 50 B | 8 | 57 346 | 59 907 | **+4.2 %** | +1.4 % to +6.2 % |
| random deletes, 50 B, with purge | 1 | 31 181 | 30 851 | **−0.7 %** | −5.8 % to +2.2 % |
| random deletes, 50 B, with purge | 8 | 35 656 | 36 606 | **+3.0 %** | +2.2 % to +3.1 % |
| random inserts, 50 B | 1 | 37 506 | 36 623 | **−1.1 %** | −8.5 % to +6.2 % |
| random inserts, 50 B | 2 | 65 993 | 68 927 | **+4.9 %** | −7.9 % to +13.8 % |
| random inserts, 50 B | 4 | 106 224 | 118 018 | **+11.1 %** | +7.6 % to +11.9 % |
| random inserts, 50 B | 8 | 98 654 | 109 696 | **+10.3 %** | +8.8 % to +15.1 % |
| random inserts, 50 B | 16 | 70 307 | 69 182 | **−2.9 %** | −14.4 % to +9.1 % |
| rising deletes, 50 B | 1 | 26 077 | 27 039 | **+3.5 %** | +1.5 % to +8.3 % |
| rising deletes, 50 B | 8 | 23 538 | 24 246 | **+3.2 %** | +2.7 % to +4.0 % |
| rising deletes, 50 B, with purge | 1 | 26 076 | 27 038 | **+3.5 %** | +1.5 % to +8.3 % |
| rising deletes, 50 B, with purge | 8 | 23 516 | 24 223 | **+3.2 %** | +2.7 % to +3.9 % |
| rising inserts, 50 B | 1 | 41 447 | 41 282 | **+1.6 %** | −4.3 % to +2.8 % |
| rising inserts, 50 B | 2 | 65 294 | 60 752 | **−6.1 %** | −8.6 % to −2.0 % |
| rising inserts, 50 B | 4 | 65 167 | 69 671 | **+3.9 %** | −5.5 % to +10.3 % |
| rising inserts, 50 B | 8 | 50 264 | 52 072 | **+3.6 %** | +2.0 % to +3.7 % |
| rising inserts, 50 B | 16 | 41 058 | 44 013 | **+7.0 %** | +4.5 % to +9.5 % |

Both variants use the prefix format. With 1 or 2 threads there is no clear
difference in the inserts, except for rising ones with 2 threads, which lose 6 %.
When 8 threads insert in random order, they wait for splits during 10 % of their
time with the old one, and during 0 % with the new one.

The inserts of 1 KB rows were measured again on 26 December, at 270be87d, on the same
24 cores. In the first run they had two speeds. One process measured all numbers of
threads in turn, in a random order, and at some point the log of 512 MB was full. From
then on inserts wait until old pages are written, so the result depended on the order.
Now each number of threads has a process of its own and a log of 2 GB, and the
program checks that it doesn't fill up.

|Workload|Threads|old|new|Difference|Range|
|---|---:|---:|---:|---:|---:|
| falling inserts, 1 KB | 1 | 28 842 | 28 602 | **−0.9 %** | −2.8 % to −0.3 % |
| falling inserts, 1 KB | 2 | 36 463 | 36 353 | **−0.8 %** | −6.8 % to +3.4 % |
| falling inserts, 1 KB | 4 | 27 192 | 30 603 | **+12.5 %** | +9.4 % to +16.6 % |
| falling inserts, 1 KB | 8 | 20 386 | 24 612 | **+20.7 %** | +17.3 % to +24.1 % |
| falling inserts, 1 KB | 16 | 17 875 | 19 602 | **+8.7 %** | +5.2 % to +14.2 % |
| random inserts, 1 KB | 1 | 24 805 | 24 656 | **−0.6 %** | −1.8 % to +3.7 % |
| random inserts, 1 KB | 2 | 35 046 | 42 334 | **+20.7 %** | +19.4 % to +24.0 % |
| random inserts, 1 KB | 4 | 41 672 | 56 626 | **+37.8 %** | +31.1 % to +41.2 % |
| random inserts, 1 KB | 8 | 37 294 | 58 134 | **+54.2 %** | +53.3 % to +61.7 % |
| random inserts, 1 KB | 16 | 31 209 | 56 490 | **+80.3 %** | +77.8 % to +84.1 % |
| rising inserts, 1 KB | 1 | 32 255 | 31 374 | **−4.2 %** | −4.4 % to +2.4 % |
| rising inserts, 1 KB | 2 | 41 028 | 37 236 | **−9.5 %** | −9.7 % to −8.9 % |
| rising inserts, 1 KB | 4 | 26 638 | 30 148 | **+12.3 %** | +9.5 % to +16.5 % |
| rising inserts, 1 KB | 8 | 21 470 | 21 972 | **+2.2 %** | +0.6 % to +3.9 % |
| rising inserts, 1 KB | 16 | 17 902 | 16 921 | **−5.6 %** | −5.9 % to −3.5 % |

About every tenth insert of such a row splits a page. In random order, the threads
wait for splits during 56 % of their time with 8 threads and 69 % with 16 with the old
split, and not at all with the new one. Rising inserts all meet at the end of the
tree. There the wait for splits falls from 78 % to 60 % with 16 threads, but the wait
for the leaves grows from 13 % to 30 %, and in the end they lose 6 %. With 2 threads
they lose 9.5 % in every round, and the reason isn't known.

The rows of 50 B were in that run, too. Their inserts gave much the same as above. The
gain of random deletes with 8 threads didn't come back: −1.3 %, from −4.3 % to +4.3 %.

### Dropped calls (#363)

|Workload|Threads|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| 32 MB pool: A | 1 | 11 110 | 10 988 | **−0.9 %** | −3.9 % to −0.4 % |
| 32 MB pool: A | 8 | 29 602 | 27 926 | **−6.8 %** | −9.4 % to −2.4 % |
| A | 1 | 31 096 | 29 702 | **−5.3 %** | −7.4 % to +2.9 % |
| A | 8 | 37 855 | 37 760 | **−0.7 %** | −0.7 % to +0.2 % |
| D | 1 | 62 747 | 60 748 | **−3.4 %** | −4.3 % to −2.9 % |
| D | 8 | 162 140 | 149 602 | **−7.6 %** | −8.4 % to −5.1 % |
| F | 1 | 30 628 | 29 616 | **−3.7 %** | −8.1 % to +0.2 % |
| F | 8 | 38 164 | 37 635 | **−0.9 %** | −3.0 % to +0.8 % |

A call can now be dropped at any point. That costs D 3 to 8 %, and the other
workloads up to 7 %.

### Longer files (#364)

|Workload|Threads|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| load, flush_log_at_trx_commit = 0 | 1 | 50 422 | 48 744 | **−2.9 %** | −3.6 % to −1.8 % |
| load, flush_log_at_trx_commit = 1 | 1 | 46 546 | 45 090 | **−2.6 %** | −4.0 % to +57.0 % |

On a disk.

### Shutdown waits for reads (#338)

|Workload|Threads|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| C | 1 | 67 412 | 66 322 | **−1.6 %** | −3.1 % to +0.3 % |
| C | 2 | 136 214 | 134 710 | **−1.1 %** | −9.8 % to +10.0 % |
| C | 4 | 180 024 | 178 141 | **+0.1 %** | −4.6 % to +5.3 % |
| C | 8 | 155 710 | 156 494 | **+0.4 %** | −3.5 % to +5.5 % |
| C | 16 | 84 124 | 80 336 | **−4.3 %** | −19.0 % to +5.1 % |

The counter of running reads costs nothing that can be measured up to 8 threads.
With 16 the range is too wide to tell. The fall from 8 to 16 threads was there
before the counter.

### The C interface (#430): `ib_perf1` against 1.0.6

|Workload|Threads|1.0.6|this engine|Difference|Range|
|---|---:|---:|---:|---:|---:|
| ib_perf1, copy | 1 | 410 888 | 65 127 | **−84.1 %** | −84.5 % to −83.4 % |
| ib_perf1, copy | 8 | 292 617 | 256 609 | **−13.2 %** | −20.8 % to −5.4 % |
| ib_perf1, insert | 1 | 540 071 | 95 007 | **−82.4 %** | −82.7 % to −81.7 % |
| ib_perf1, insert | 8 | 355 013 | 380 434 | **+5.6 %** | +1.3 % to +10.8 % |
| ib_perf1, join | 1 | 1 086 139 | 128 786 | **−88.0 %** | −88.2 % to −87.7 % |
| ib_perf1, join | 8 | 2 502 853 | 376 289 | **−85.1 %** | −85.2 % to −84.1 % |

Rows per second. The program works on tiny rows of two columns, and each thread has
tables of its own. With one thread, an insert takes 1.9 µs in 1.0.6 and 10.5 µs here.
Most of that is work of the engine behind the call, spread over many small steps.
Every call also enters the async runtime. A profile shows that everything outside the
engine, with this entry, takes about 5 % of the time of an insert, and about 21 % of
the join, whose calls are the smallest.

With 8 threads, this engine inserts four times as much as with one, and 1.0.6 less
than with one, probably because its threads wait for global mutexes. So both end
at a similar speed. The join only reads. There 1.0.6 gets faster with more
threads, and stays far ahead.

### Buffer pool resize (#371)

|Workload|ms|operations|p99_us|longest_us|
|---|---:|---:|---:|---:|
| resize: 1024 to 512 MB, idle | 172 | | | |
| resize: 1024 to 512 MB, under YCSB | 9 405 | 2 488 | 443 521 | 811 074 |
| resize: 2048 to 512 MB, idle | 493 | | | |
| resize: 2048 to 512 MB, under YCSB | 6 477 | 6 336 | 244 833 | 721 424 |
| resize: 4096 to 512 MB, idle | 1 007 | | | |
| resize: 4096 to 512 MB, under YCSB | 8 659 | 15 796 | 180 988 | 730 212 |
| resize: 512 to 1024 MB, idle | 0.215 | | | |
| resize: 512 to 1024 MB, under YCSB | 0.0415 | 8 | 122 396 | 142 234 |
| resize: 512 to 2048 MB, idle | 0.707 | | | |
| resize: 512 to 2048 MB, under YCSB | 0.247 | 9 | 13 612 | 27 158 |
| resize: 512 to 4096 MB, idle | 1.72 | | | |
| resize: 512 to 4096 MB, under YCSB | 0.23 | 9.5 | 199 912 | 334 254 |
| resize: no resize, 1024 MB | | 77 278 | 4 213 | 14 452 |
| resize: no resize, 2048 MB | | 93 987 | 3 824 | 15 607 |
| resize: no resize, 4096 MB | | 93 448 | 4 046 | 13 836 |
| resize: no resize, 512 MB | | 67 606 | 1 440 | 329 275 |

The times are those until the call returns, with rows that fill 4 GB. YCSB A runs
with 8 threads, and each part without a resize lasts 5 s. The operations are those
that ran during a part of the time, and the last two columns are about these.
Shrinking under load took 8.4 to 10.2 s from 1 GB, 5.6 to 6.9 s from 2 GB and 8.3
to 8.8 s from 4 GB. Meanwhile there were far fewer operations than without a
resize, and the longest took 0.6 to 0.9 s.

### Recovery after a crash (#366)

|Workload|Measure|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| 1024 MB of log, most pages written | ms | 15 001 | 23 447 | **+56.6 %** | +44.5 % to +82.1 % |
| 1024 MB of log, no pages written | ms | 25 020 | 32 285 | **+29.0 %** | −6.8 % to +117.1 % |
| 256 MB of log, most pages written | ms | 5 818 | 11 037 | **+89.6 %** | +46.5 % to +257.3 % |
| 256 MB of log, no pages written | ms | 10 200 | 12 363 | **+21.8 %** | −32.7 % to +60.3 % |
| 64 MB of log, most pages written | ms | 2 889 | 3 894 | **+36.6 %** | +7.9 % to +157.5 % |
| 64 MB of log, no pages written | ms | 4 311 | 4 459 | **+3.1 %** | +1.6 % to +56.9 % |

The time of the start after a crash, on a disk, with a table of 512 MB. More is
slower. "Most pages written" means that a pool of 32 MB had to write most changed
pages before the crash. With 2 GB, none were written.

This is the price of a correction (976d7d7b). After a failed `fsync`, pages can
look right in the page cache of the system without being on the disk. So recovery
now writes the log since the last checkpoint again, and also every page that has
changes in this log, even if it is up to date. If no pages were written before the
crash, recovery always had to write them, and there the loss is smaller. If most
were written, it used to skip them, and there the loss is largest.

With 256 MB of log, two of the four rounds took 47 % longer, and the other two 133
and 257 %. The median of 90 % is between them. With 1 GB of log the loss is 45 to
82 %. So 256 MB is probably not a special case, and the disk was slow in two
rounds. That is a guess.

### Ordinary work after the changes of #371 and #366

|Workload|Threads|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| resizable pool: A | 1 | 30 994 | 31 034 | **+1.0 %** | −1.8 % to +3.7 % |
| resizable pool: C | 1 | 68 117 | 66 866 | **−1.7 %** | −2.4 % to −1.4 % |
| room in the log: A | 1 | 31 014 | 30 086 | **−3.7 %** | −5.1 % to −2.1 % |
| room in the log: A | 8 | 111 113 | 111 230 | **−1.7 %** | −3.9 % to +2.6 % |
| room in the log: TPC-C, tpmC | 1 | 34 529 | 33 934 | **−1.1 %** | −4.5 % to +0.9 % |
| room in the log: TPC-C, tpmC | 8 | 153 506 | 150 151 | **−1.5 %** | −8.2 % to +7.6 % |
| turns: A | 1 | 30 162 | 29 288 | **−2.5 %** | −5.9 % to +0.2 % |
| turns: A | 8 | 109 881 | 109 279 | **−1.5 %** | −2.7 % to +1.2 % |
| turns: TPC-C, tpmC | 1 | 33 851 | 33 478 | **−1.1 %** | −4.0 % to +1.6 % |
| turns: TPC-C, tpmC | 8 | 148 845 | 144 267 | **−1.7 %** | −8.9 % to +1.4 % |

### Scans with one thread (#725)

|Workload|mb_s|pages_mb_s|rows_s|cpu_ns|scans|view_s|others_s|alone_s|engine_cpus|disk_mb_s|
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| alone | 375 | 440 | 375 354 | 2 665 | 4 | 1.34 | | | 0 | 0 |
| array pool | 368 | 431 | 368 329 | 2 716 | 4 | 1.36 | | | 0 | 0 |
| backwards | 306 | 359 | 306 100 | 3 267 | 4 | 1.64 | | | 0 | 0 |
| from the disk | 82.3 | 96.3 | 82 324 | 4 098 | 1 | 6.07 | | | 0.76 | 96.6 |
| inserts, 1 threads | 295 | | 294 898 | 3 380 | 3 | 2.01 | 13 926 | 14 420 | 0.515 | 0 |
| inserts, 8 threads | 154 | | 154 255 | 3 647 | 2 | 5.06 | 14 623 | 16 015 | 1.01 | 0 |
| prefix format | 360 | 422 | 360 400 | 2 776 | 4 | 1.39 | | | 0 | 0 |
| reads of another table, on a disk, 1 threads | 356 | 417 | 355 725 | 2 815 | 4 | 1.41 | 3 343 | 3 026 | 0.565 | 59 |
| reads of another table, on a disk, 8 threads | 136 | 160 | 136 362 | 3 716 | 2 | 5.87 | 37 780 | 23 769 | 4.08 | 432 |
| reads, 1 threads | 265 | 310 | 265 041 | 3 776 | 3 | 1.9 | 45 988 | 64 062 | 0.985 | 0 |
| reads, 8 threads | 250 | 293 | 249 990 | 4 005 | 3 | 2.02 | 60 408 | 64 399 | 0.975 | 0 |
| rows of 100 bytes | 39.2 | 51 | 391 518 | 2 555 | 1 | 12.8 | | |   | 0 |
| rows of 32 KB | 3 696 | 3 890 | 115 486 | 8 668 | 37.5 | 0.137 | | | 0 | 0 |
| secondary index alone | 6.3 | 13.2 | 393 182 | 2 542 | 4 | 1.28 | | | 0 | 0 |
| secondary index, whole rows | 129 | 156 | 129 142 | 7 739 | 2 | 3.88 | | | 0 | 0 |
| updates, 1 threads | 260 | 305 | 260 160 | 3 696 | 3 | 1.96 | 17 164 | 20 638 | 0.52 | 0 |
| updates, 8 threads | 73.8 | 86.4 | 73 768 | 5 095 | 1 | 6.79 | 19 342 | 33 614 | 1.27 | 0 |
| vmcache pool | 368 | 432 | 368 530 | 2 716 | 4 | 1.36 | | | 0 | 0 |

One thread scans a table of 500 MB by primary key, with rows of 1 KB and
everything in the buffer pool. Each other line changes one thing. `mb_s` counts the
bytes of the columns, and `pages_mb_s` those of the pages. `cpu_ns` is the CPU
time of the scanning thread for each row, `view_s` the longest scan. `others_s`
are the operations per second of the other threads, and `alone_s` the same before
the scans began. `engine_cpus` is the CPU time of the engine's own tasks. It is
missing for the rows of 100 bytes, where it was counted wrongly. A limit of 500 MB/s
for the disk couldn't be set, so that line is left out.

Alone, a row takes 2.7 µs, all of it CPU time. With rows of 100 bytes it is nearly the
same, so the time goes into each row and not into its bytes. A profile shows 74 % in
the call for the next row and 22 % in reading its columns. A plain scan fetches no
rows ahead, so it restores its position, copies the row and stores the position for
every row. The profile is from one run of each case, so the shares are rough:

|% of the time|rows of 1 KB|rows of 100 bytes|
|---|---:|---:|
| the call for the next row | 74 | 74 |
| of that, restoring the position | 15 | 17 |
| of that, copying the row | 10 | 7 |
| of that, storing the position | 7 | 8 |
| reading the columns | 22 | 22 |

With 8 updating threads a row takes 13.6 µs, but only 5.1 µs of CPU time. So the scan
mostly waits. A run of 10 s that counted waits shows what for: room in the redo log,
during 59 % and 76 % of the time of two scans. The updates fill the log, and then
everybody who asks for room waits until old pages are written. A search asks for room
even if it only reads. The scan waits for page latches during 1 % at most. Building
old versions from the undo log takes 12 % of its CPU time, so most of the extra CPU
time is not explained.

> **Later, 2026-12-26.** A scan of the table doesn't wait for room in the log any more,
> see the entry above.

The other threads open the table for each operation, and that takes the mutex of
the dictionary. This is probably why 8 reading threads get no more done than one.
So "8 threads" is less load here than in YCSB, which keeps its cursors open.

### YCSB A to F and TPC-C

|Workload|1|2|4|8|16|
|---|---:|---:|---:|---:|---:|
| A | 28 028 | 54 292 | 84 560 | 105 673 | 86 006 |
| B | 52 688 | 103 684 | 149 994 | 159 597 | 89 204 |
| C | 61 254 | 121 420 | 166 029 | 160 022 | 79 444 |
| D | 53 384 | 105 985 | 142 722 | 142 840 | 80 315 |
| E | 3 772 | 7 396 | 10 864 | 15 754 | 14 949 |
| F | 28 020 | 54 032 | 82 464 | 104 648 | 86 142 |
| TPC-C, tpmC | 31 576 | 67 592 | 113 329 | 140 281 | 134 640 |
| prefix format and new split: A | 28 004 | | | 106 528 | |
| prefix format and new split: B | 52 548 | | | 163 544 | |
| prefix format and new split: C | 61 142 | | | 159 434 | |
| prefix format and new split: D | 52 351 | | | 154 268 | |
| prefix format and new split: E | 3 816 | | | 15 646 | |
| prefix format and new split: F | 27 999 | | | 106 526 | |
| prefix format and new split: TPC-C, tpmC | 32 058 | | | 145 328 | |

Operations per second by the number of threads, and new orders per minute for
TPC-C. The prefix format with the new page split is clearly faster only for D with
8 threads, by 6 %.

B, C and D fall by 44 to 50 % from 8 to 16 threads. The likely reason is the one
mutex of the transaction system. Each transaction opens a read view, and takes this
mutex to do so. YCSB itself has no counters of waits, but `split_cost` has. With
95 % reads, its threads wait for this mutex during 19 % of their time with 4
threads, 48 % with 8 and 75 % with 16. That the throughput falls, and doesn't just
stop growing, may come from handing the mutex from one L3 cache to another: four
cores share one.

### With 32 and 64 threads

These runs had the whole machine, and nothing else ran. Up to 32 threads there is a
core for each. With 64, two threads share one. So compare the lines within a table,
and be careful with the tables above, which had 24 cores. Steps with fewer threads
only have no numbers here.

**Rollback segments.** The gain is smaller than with 8 threads, because now both
variants wait for the mutex of the transaction system.

|Workload|Threads|1 segment(s)|64 segment(s)|Difference|Range|
|---|---:|---:|---:|---:|---:|
| A | 32 | 30 458 | 57 245 | **+87.5 %** | +85.2 % to +92.4 % |
| A | 64 | 21 725 | 27 487 | **+27.5 %** | +25.5 % to +28.0 % |
| D | 32 | 59 560 | 59 960 | **+1.1 %** | +0.3 % to +1.2 % |
| D | 64 | 47 700 | 50 584 | **+6.1 %** | +5.4 % to +6.9 % |

**The prefix format**

|Workload|Threads|plain|prefix|Difference|Range|
|---|---:|---:|---:|---:|---:|
| falling inserts, 1 KB | 32 | 17 054 | 16 911 | **−0.8 %** | −1.4 % to +0.1 % |
| falling inserts, 50 B | 32 | 30 959 | 30 492 | **−1.5 %** | −3.7 % to +0.5 % |
| random inserts, 1 KB | 32 | 29 242 | 29 343 | **+0.2 %** | −1.5 % to +3.8 % |
| random inserts, 50 B | 32 | 46 898 | 47 097 | **−0.0 %** | −2.0 % to +5.2 % |
| reads by secondary index, 1 KB | 32 | 66 138 | 67 299 | **−0.8 %** | −1.2 % to +10.8 % |
| reads by secondary index, 50 B | 32 | 64 489 | 65 408 | **+1.4 %** | −3.4 % to +3.9 % |
| reads, 1 KB | 32 | 63 565 | 63 718 | **+0.2 %** | −8.6 % to +12.0 % |
| reads, 50 B | 32 | 64 901 | 64 542 | **+1.2 %** | −8.3 % to +5.1 % |
| rising inserts, 50 B | 32 | 32 437 | 31 104 | **−4.2 %** | −7.0 % to −2.5 % |

**The new page split.** Ordered inserts of small rows gain most. All threads insert at
the same end of the tree there, and with the old split they wait for the index latch.
It is 41 % of their time for rising rows with 32 threads. With the new split it is
nothing, but they wait longer for the pages. Rising inserts of 1 KB lose 3 to 4 %.
These inserts of 1 KB rows can be used, because the speed doesn't depend on the order
of the runs: the log didn't get full.

|Workload|Threads|old|new|Difference|Range|
|---|---:|---:|---:|---:|---:|
| falling inserts, 1 KB | 32 | 13 445 | 14 604 | **+9.9 %** | +4.7 % to +11.6 % |
| falling inserts, 1 KB | 64 | 11 721 | 13 138 | **+11.7 %** | +10.0 % to +15.1 % |
| falling inserts, 50 B | 32 | 23 805 | 29 692 | **+24.1 %** | +22.0 % to +25.6 % |
| falling inserts, 50 B | 64 | 15 942 | 21 002 | **+31.7 %** | +30.5 % to +33.1 % |
| random deletes, 50 B | 32 | 33 135 | 33 511 | **+1.4 %** | −0.3 % to +2.4 % |
| random deletes, 50 B, with purge | 32 | 22 606 | 22 810 | **+1.2 %** | −0.0 % to +1.9 % |
| random inserts, 1 KB | 32 | 32 990 | 39 492 | **+22.2 %** | +14.8 % to +24.7 % |
| random inserts, 1 KB | 64 | 29 485 | 33 899 | **+15.8 %** | +14.4 % to +17.0 % |
| random inserts, 50 B | 32 | 45 962 | 47 460 | **+2.1 %** | +1.3 % to +6.1 % |
| random inserts, 50 B | 64 | 38 514 | 39 650 | **+2.6 %** | +1.3 % to +3.6 % |
| rising deletes, 50 B | 32 | 20 470 | 19 950 | **−1.5 %** | −6.2 % to +3.0 % |
| rising deletes, 50 B, with purge | 32 | 18 964 | 18 333 | **−2.6 %** | −6.8 % to +1.7 % |
| rising inserts, 1 KB | 32 | 13 258 | 12 788 | **−3.7 %** | −5.1 % to −1.5 % |
| rising inserts, 1 KB | 64 | 12 069 | 11 748 | **−2.7 %** | −3.1 % to −1.9 % |
| rising inserts, 50 B | 32 | 24 896 | 28 302 | **+14.4 %** | +12.1 % to +16.7 % |
| rising inserts, 50 B | 64 | 16 302 | 19 996 | **+22.9 %** | +21.9 % to +23.1 % |

**Shutdown waits for reads**

|Workload|Threads|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| C | 32 | 64 242 | 62 909 | **−1.5 %** | −3.8 % to −0.8 % |
| C | 64 | 52 171 | 51 168 | **−2.2 %** | −2.8 % to +1.1 % |

**`ib_perf1` against 1.0.6.** In rows per second. Both are slower than with 8 threads.
The join of this engine is even slower than with one.

|Workload|Threads|1.0.6|this engine|Difference|Range|
|---|---:|---:|---:|---:|---:|
| ib_perf1, copy | 32 | 139 738 | 167 270 | **+18.9 %** | +12.5 % to +26.4 % |
| ib_perf1, insert | 32 | 177 920 | 186 509 | **+4.8 %** | +4.4 % to +6.0 % |
| ib_perf1, join | 32 | 1 601 412 | 91 247 | **−94.3 %** | −94.4 % to −94.2 % |

**Ordinary work after the changes of #371 and #366**

|Workload|Threads|before|after|Difference|Range|
|---|---:|---:|---:|---:|---:|
| resizable pool: A | 64 | 26 990 | 26 690 | **−0.9 %** | −3.9 % to −0.3 % |
| resizable pool: C | 64 | 52 714 | 52 636 | **+0.4 %** | −0.8 % to +1.1 % |
| room in the log: A | 64 | 26 704 | 26 584 | **−0.4 %** | −2.5 % to +2.8 % |
| room in the log: TPC-C, tpmC | 64 | 99 151 | 100 447 | **+1.6 %** | −0.2 % to +2.8 % |
| turns: A | 64 | 26 414 | 26 791 | **+1.2 %** | +0.7 % to +2.1 % |
| turns: TPC-C, tpmC | 64 | 98 551 | 98 863 | **+0.3 %** | −0.9 % to +2.5 % |

**Scans with one thread, beside 24 others**

|Workload|mb_s|pages_mb_s|rows_s|cpu_ns|scans|view_s|others_s|alone_s|engine_cpus|disk_mb_s|
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| inserts, 24 threads | 42.3 | | 42 294 | 4 238 | 3 | 35.8 | 17 055 | 14 632 | 1.51 | 0 |
| reads of another table, on a disk, 24 threads | 95.5 | 112 | 95 468 | 4 371 | 2 | 6.79 | 40 736 | 32 900 | 4.33 | 456 |
| reads, 24 threads | 278 | 326 | 278 172 | 3 598 | 3 | 1.82 | 50 731 | 52 943 | 0.95 | 0 |
| updates, 24 threads | 61.2 | 71.8 | 61 278 | 5 561 | 1 | 8.24 | 22 030 | 33 654 | 1.5 | 0 |

The scan beside inserts took 5 s in one round and 36 to 41 s in the other three. The
reason isn't known.

**YCSB A to F and TPC-C.** Where the second half of the table is empty, only 64
threads were measured.

|Workload|32|64|
|---|---:|---:|
| A | 58 745 | 27 512 |
| B | 64 427 | 52 919 |
| C | 62 307 | 51 517 |
| D | 61 164 | 49 886 |
| E | 4 583 | 3 920 |
| F | 57 760 | 27 406 |
| TPC-C, tpmC | 136 754 | 95 958 |
| prefix format and new split: A | | 27 370 |
| prefix format and new split: B | | 53 166 |
| prefix format and new split: C | | 52 004 |
| prefix format and new split: D | | 50 378 |
| prefix format and new split: E | | 3 940 |
| prefix format and new split: F | | 27 506 |
| prefix format and new split: TPC-C, tpmC | | 97 718 |

With 64 threads, everything but TPC-C is slower than with 2 threads, and TPC-C is
slower than with 4. With 95 % reads, `split_cost` waits for the mutex of the
transaction system during 88 % of its time with 32 threads.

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
