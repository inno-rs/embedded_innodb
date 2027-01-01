# Key prefixes in the page directory

**This is the state of 24 December 2026,** before the prefixes were built. Since then they are in the engine, as part of the
[prefix format](page-format.md), and the whole engine was measured with them in the
[round of benchmarks of #341](../../book/reference/performance/log.md#2026-12-25--the-round-of-benchmarks-of-341).

[Issue #304](https://github.com/inno-rs/inno-rs/issues/304) proposes to
keep 4 bytes of the key next to each pointer of the page directory, so that a
search follows fewer pointers to records. This page has the measurements that
decide whether to build it. The engine has none of this: the prefixes exist only
in a benchmark.

**Result:** with a prefix per slot, a whole read of YCSB C would get about 1 % faster,
and with a prefix per record about 1.6 %. That is little for a new page format, so
these measurements alone speak against it. They only cover rows of 1 KB, though. The
idea is kept, and the next step is to measure whole reads with small rows and
through secondary indexes.

## Step 1: what there is to gain

### The share of the search in a read

YCSB C with 15 million rows of 1 KB and a `BIGINT` key: 17 GB of files on `tmpfs`, a
22 GiB buffer pool that a full scan had filled, one client thread, and all threads of
the process on one core. The build has `lto = "fat"` and `codegen-units = 1`, and
the thread that the C API starts for every call is switched off, as in the
performance log. A throwaway patch, which is not in the repository, read the time stamp
counter before and after every search of a normalised page.

The table has the median and the range of 11 rounds of 150,000 reads. Each round
went to the core that was idlest at that moment.

| | Uniform keys | Zipfian keys |
|---|---:|---:|
| One read | 30.0 µs (29.3 to 31.5) | 27.5 µs (27.1 to 30.0) |
| Search in the root (560 records, 141 slots) | 401 ns (397 to 416) | 297 ns (293 to 331) |
| Search in the level below (755 records, 189 slots) | 899 ns (811 to 1,059) | 505 ns (469 to 654) |
| Search in the leaf (14 records, 4 slots) | 850 ns (821 to 913) | 607 ns (579 to 723) |
| All three searches | 2.16 µs (2.03 to 2.38) | 1.41 µs (1.35 to 1.71) |
| **Share of the read** | **7.2 % (6.9 to 7.7)** | **5.1 % (4.9 to 5.7)** |

The records and slots are averages for uniform keys. So the issue's guess of 3 % was
too low, because most of these pages are not in the CPU cache. Still, **a search that
took no time at all would save 5 to 7 %**.

With the counters on, the throughput was 2.5 % lower (median). The times include
the cost of reading the counter.

### What the prefixes leave

Tables of a million rows; averages of searches for the keys of 100 pages, which
random inserts have filled to about 70 %. Leaf records have 80 bytes besides the
key. Inner pages have a child page number, and the key of every 100th row. *Left* are the entries with the same prefix as the search
key, which it can't tell apart. *Keys compared* is for one entry per slot, and includes
the walk through the slot.

| Key | Page | Records | Slots | Shared bytes | Slots left: first 4 bytes | after shared | Records left: first 4 bytes | after shared | Keys compared: today | first 4 bytes | after shared |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `INT` | leaf | 127 | 23 | 2.4 | 0.2 | 0.2 | 1.0 | 1.0 | 7.9 | 3.5 | 3.5 |
| `INT` | inner | 875 | 154 | 1.0 | 0.0 | 0.0 | 0.2 | 0.2 | 10.7 | 3.4 | 3.4 |
| `BIGINT`, counting up | leaf | 122 | 23 | 6.5 | 20.6 | 0.2 | 122.0 | 1.0 | 7.9 | 7.9 | 3.5 |
| `BIGINT`, counting up | inner | 669 | 118 | 5.0 | 116.3 | 0.0 | 669.0 | 0.2 | 10.2 | 10.2 | 3.4 |
| `BIGINT`, random | leaf | 122 | 23 | 1.0 | 0.2 | 0.2 | 1.0 | 1.0 | 7.9 | 3.5 | 3.5 |
| `BIGINT`, random | inner | 669 | 119 | 0.0 | 0.0 | 0.0 | 0.2 | 0.2 | 10.2 | 3.4 | 3.4 |
| text, `user000000123` | leaf | 112 | 21 | 9.8 | 18.7 | 0.3 | 112.0 | 1.6 | 7.7 | 7.7 | 3.6 |
| text, `user000000123` | inner | 455 | 81 | 7.6 | 79.0 | 0.1 | 455.0 | 0.5 | 9.7 | 9.7 | 3.4 |
| text, `first.last7@mail.com` | leaf | 100 | 19 | 7.5 | 16.5 | 0.6 | 99.3 | 3.7 | 7.5 | 7.5 | 3.7 |
| text, `first.last7@mail.com` | inner | 307 | 55 | 0.7 | 5.6 | 5.6 | 32.1 | 32.1 | 9.2 | 6.1 | 6.1 |
| three columns | leaf | 105 | 20 | 14.5 | 17.7 | 0.2 | 105.0 | 1.0 | 7.6 | 7.6 | 3.5 |
| three columns | inner | 355 | 64 | 4.7 | 59.8 | 12.7 | 344.2 | 72.9 | 9.3 | 9.2 | 6.9 |
| customer, order | leaf | 117 | 22 | 2.9 | 1.8 | 1.8 | 10.6 | 10.6 | 7.8 | 4.9 | 4.9 |
| customer, order | inner | 541 | 96 | 1.9 | 0.0 | 0.0 | 0.2 | 0.2 | 10.0 | 3.4 | 3.4 |

- **The shared prefix is needed.** The first 4 bytes of the key alone do nothing for
  most kinds of key: all slots are left.
- **With it, less than one slot is left in most cases.** The search then compares about
  3.5 keys instead of 8 to 10. Those 3.5 are the walk through the slot, which a
  prefix per slot can't shorten.
- **An inner page with several groups of keys is the bad case.** In the row *three
  columns, inner*, the page has keys with different values in the first two columns. Its shared prefix is
  short, the next 4 bytes are the same for a whole group, and 13 of 64 slots are left.
  *customer, order* has it on leaves, where all orders of a customer have
  the same prefix.

## Step 2: the prototype

`benches/key_prefix` has the arrays and the searches, `benches/key_prefix_search.rs`
the timing, and `tests/key_prefix.rs` the comparison with the engine.

### Where the arrays lie

They are inside a real 16 KiB page that the engine's insert has filled. From the end
of the page down:

| Bytes | Part |
|---|---|
| 8 | page trailer |
| 2 per slot | the directory, as it is today |
| 4 per slot, without infimum and supremum | slot prefixes |
| 64 | shared prefix, right before the prefixes: at most 62 bytes, then its length |
| 2 per record | record pointers |
| 4 per record | record prefixes |
| 64 | the shared prefix again |

All variants search the same bytes, and each reads only its own part. The record
arrays would really replace the directory. Here they lie below it, but equally close to
each other, so they cover as many cache lines. The number of slots and records gives
all positions, and both are in one line of the page header.

### Variants

- **Today**: `search_normalized`, called through `page_cur_search_with_key`.
- **Slots**: the prefixes of the slots leave a range, which is then searched as today.
  They are counted by a plain loop, by AVX2 with detection at run time, or halved.
- **Records**: a pointer and a prefix for every record, so there is no walk.

**The matched bytes are included.** All variants return the same `MatchCache` as today.
That costs little: if a neighbour's prefix differs from that of the search key, the
first bit that differs gives the number of matched bytes, without a look at the record.
If it is the same, the record has been compared anyway.

**Left out** is the smallest record of a level (`REC_INFO_MIN_REC_FLAG`), which has no
normal key. The searches check for the flag, as today's does, but no page has such a
record.

The test compares the record and the `MatchCache` with today's search, in all four
modes: for keys on the page, between them and beyond both ends, for keys with fewer
fields or a last field that is cut off, on pages of 0 to 350 records, and with the
shared prefix missing or too short.

### Method

- *In the CPU cache*: one page, a random key each time. *Not in the CPU cache*: 65,536
  copies of the page (1 GiB, 4 KiB memory pages like the buffer pool), one of them at
  random each time.
- After each search the benchmark reads the bytes behind the key of the record found,
  as the engine does to get the child page or the row. The next search depends on them.
- Leaf searches find their key. Inner pages have every 20th key, so most searches there
  don't. Records are inserted in random order. The pages marked *YCSB* are
  filled in ascending order, with 4 records per slot, as in YCSB.
- Inner pages have as many records as fit with all arrays: 400 to 800.
- Threadripper 3970X, the same build options as above. Criterion with 20 samples in
  0.4 s for each time, 8 rounds; within a round, the variants of a page run
  directly after each other. Criterion's median is one value of a round.
- Other work ran on the machine. So each kind of key, in or out of the cache,
  waited for a core that was idle together with its SMT sibling. It was repeated if it
  got less than 97 % of the core or the sibling was busy for more than 30 % of the time.
  That happened to about a quarter of the runs. An earlier series without this rule was
  thrown away, because the load had reached 220.

### Results

The time of today's search, and the difference to it: the median of the 8 rounds, and
the range in brackets. Negative is faster.

**Pages not in the CPU cache:**

| Key | Page | Today, ns | Slots, loop | Slots, AVX2 | Slots, halved | Records, AVX2 | Records, halved |
|---|---|---:|---:|---:|---:|---:|---:|
| `INT` | 15 | 780 (753 to 885) | +8 % (−2 to +13) | +11 % (+6 to +14) | +9 % (+5 to +10) | −39 % (−43 to −27) | −38 % (−44 to −33) |
| `INT` | 150 | 1093 (1070 to 1212) | −25 % (−29 to −18) | −25 % (−32 to −10) | −25 % (−28 to −5) | −41 % (−47 to −31) | −40 % (−44 to −38) |
| `INT` | 400 | 1232 (1220 to 1312) | −32 % (−35 to −17) | −31 % (−37 to −10) | −34 % (−37 to −13) | −36 % (−39 to −32) | −25 % (−26 to −18) |
| `INT` | inner | 1345 (1313 to 1460) | −20 % (−27 to −10) | −22 % (−24 to −17) | −20 % (−27 to −7) | −15 % (−20 to −5) | −20 % (−23 to −9) |
| `BIGINT` | 15 | 796 (758 to 1020) | +10 % (+2 to +22) | +24 % (+17 to +29) | +10 % (0 to +19) | −40 % (−44 to −35) | −41 % (−45 to −30) |
| `BIGINT` | 15, YCSB | 771 (743 to 960) | +18 % (+13 to +20) | +34 % (+20 to +39) | +17 % (0 to +21) | −33 % (−39 to −30) | −38 % (−43 to −34) |
| `BIGINT` | 150 | 1146 (1109 to 1297) | −26 % (−32 to −10) | −18 % (−29 to −11) | −22 % (−27 to −2) | −43 % (−45 to −35) | −42 % (−44 to −26) |
| `BIGINT` | 400 | 1290 (1257 to 1488) | −29 % (−38 to −4) | −23 % (−37 to −8) | −22 % (−37 to −8) | −38 % (−41 to −29) | −27 % (−32 to −9) |
| `BIGINT` | inner | 1464 (1412 to 1655) | −25 % (−30 to −21) | −27 % (−34 to −20) | −29 % (−30 to −10) | −29 % (−37 to −28) | −26 % (−31 to −17) |
| `BIGINT` | inner, YCSB | 1152 (1103 to 1217) | −37 % (−41 to −31) | −37 % (−41 to −30) | −35 % (−40 to −21) | −10 % (−14 to −8) | −3 % (−11 to +36) |
| text | 15 | 840 (787 to 1067) | +8 % (−17 to +15) | +9 % (−16 to +22) | +5 % (−9 to +15) | −41 % (−53 to −30) | −38 % (−48 to −30) |
| text | 150 | 1142 (1099 to 1236) | −19 % (−25 to −7) | −15 % (−28 to −7) | −21 % (−24 to −3) | −39 % (−43 to −33) | −39 % (−44 to −26) |
| text | 400 | 1314 (1207 to 1376) | −28 % (−35 to −16) | −26 % (−30 to −16) | −26 % (−36 to −15) | −38 % (−41 to −35) | −24 % (−28 to −11) |
| text | inner | 1350 (1258 to 1605) | −23 % (−38 to −16) | −24 % (−39 to −14) | −24 % (−36 to −16) | −31 % (−40 to −27) | −21 % (−30 to −2) |
| three columns | 15 | 831 (781 to 911) | +7 % (−1 to +11) | +9 % (+3 to +14) | +7 % (0 to +12) | −37 % (−41 to −31) | −39 % (−44 to −31) |
| three columns | 150 | 1077 (1026 to 1268) | −14 % (−19 to −6) | −15 % (−22 to 0) | −11 % (−24 to +5) | −35 % (−37 to −28) | −34 % (−38 to −22) |
| three columns | 400 | 1272 (1184 to 1307) | −14 % (−31 to +6) | −14 % (−24 to +7) | −18 % (−30 to −13) | −35 % (−37 to −22) | −20 % (−26 to −8) |
| three columns | inner | 1343 (1273 to 1365) | +11 % (+8 to +33) | +11 % (+9 to +28) | +16 % (+11 to +34) | +13 % (+11 to +33) | +49 % (+47 to +86) |
| customer, order | 15 | 740 (730 to 846) | +16 % (+9 to +21) | +19 % (+7 to +24) | +16 % (+8 to +20) | −8 % (−15 to 0) | −8 % (−15 to −1) |
| customer, order | 150 | 1114 (1091 to 1194) | −9 % (−11 to −4) | −9 % (−13 to −4) | −10 % (−11 to −1) | −16 % (−20 to −9) | −14 % (−15 to −4) |
| customer, order | 400 | 1253 (1228 to 1348) | −18 % (−23 to −3) | −17 % (−22 to −6) | −16 % (−21 to −5) | −12 % (−17 to −11) | −1 % (−5 to +5) |
| customer, order | inner | 1398 (1379 to 1504) | −29 % (−32 to −18) | −25 % (−33 to −17) | −28 % (−36 to −12) | −28 % (−32 to −21) | −24 % (−28 to −16) |

**Page in the CPU cache:**

| Key | Page | Today, ns | Slots, loop | Slots, AVX2 | Slots, halved | Records, AVX2 | Records, halved |
|---|---|---:|---:|---:|---:|---:|---:|
| `INT` | 15 | 135 (135 to 136) | +22 % (+21 to +22) | +29 % (+28 to +29) | +10 % (+10 to +11) | −15 % (−15 to −14) | −18 % (−18 to −18) |
| `INT` | 150 | 199 (197 to 291) | −13 % (−40 to −8) | −16 % (−43 to −10) | −15 % (−42 to −14) | −31 % (−53 to −29) | −36 % (−57 to −30) |
| `INT` | 400 | 225 (223 to 228) | −18 % (−19 to −17) | −20 % (−21 to −19) | −21 % (−22 to −19) | −34 % (−35 to −33) | −42 % (−43 to −41) |
| `INT` | inner | 264 (261 to 280) | −21 % (−22 to −5) | −29 % (−29 to −11) | −27 % (−28 to −9) | −20 % (−20 to +4) | −52 % (−55 to −38) |
| `BIGINT` | 15 | 141 (140 to 142) | +21 % (+20 to +22) | +25 % (+25 to +27) | +8 % (+8 to +17) | −18 % (−18 to +3) | −21 % (−22 to −21) |
| `BIGINT` | 15, YCSB | 143 (142 to 198) | +20 % (−13 to +31) | +22 % (−11 to +23) | +10 % (−20 to +11) | −19 % (−41 to −18) | −22 % (−44 to −22) |
| `BIGINT` | 150 | 209 (208 to 275) | −15 % (−36 to +16) | −21 % (−40 to −21) | −19 % (−38 to −18) | −35 % (−51 to −34) | −40 % (−55 to −40) |
| `BIGINT` | 400 | 240 (238 to 244) | −22 % (−23 to −21) | −26 % (−27 to −25) | −26 % (−27 to −25) | −38 % (−40 to −38) | −46 % (−47 to −46) |
| `BIGINT` | inner | 277 (271 to 314) | −25 % (−28 to −22) | −29 % (−30 to −8) | −33 % (−34 to −25) | −34 % (−39 to −31) | −55 % (−59 to −54) |
| `BIGINT` | inner, YCSB | 270 (267 to 278) | −27 % (−27 to −24) | −32 % (−32 to −31) | −36 % (−37 to −36) | −32 % (−33 to −31) | −53 % (−54 to −51) |
| text | 15 | 146 (145 to 211) | +10 % (+9 to +18) | +22 % (+20 to +24) | −1 % (−2 to +6) | −22 % (−45 to −21) | −27 % (−49 to −27) |
| text | 150 | 215 (212 to 217) | −19 % (−20 to −18) | −24 % (−25 to −22) | −22 % (−22 to −21) | −41 % (−42 to −13) | −43 % (−44 to −43) |
| text | 400 | 241 (237 to 243) | −22 % (−23 to +18) | −24 % (−26 to +15) | −27 % (−28 to −22) | −44 % (−45 to −43) | −47 % (−48 to −47) |
| text | inner | 265 (259 to 288) | −26 % (−28 to −25) | −27 % (−31 to −25) | −27 % (−31 to −16) | −37 % (−41 to −8) | −49 % (−52 to −22) |
| three columns | 15 | 147 (147 to 149) | +16 % (+15 to +17) | +24 % (+23 to +25) | 0 % (−2 to +1) | −18 % (−19 to −18) | −23 % (−24 to −23) |
| three columns | 150 | 213 (212 to 216) | −13 % (−14 to −12) | −16 % (−16 to −3) | −21 % (−21 to −21) | −37 % (−37 to −36) | −39 % (−40 to −39) |
| three columns | 400 | 254 (249 to 259) | −22 % (−24 to −22) | −28 % (−30 to −27) | −29 % (−31 to −28) | −45 % (−46 to −43) | −48 % (−49 to −42) |
| three columns | inner | 279 (274 to 355) | +9 % (+5 to +10) | +12 % (+11 to +42) | +24 % (+1 to +26) | +2 % (−15 to +4) | +94 % (+75 to +100) |
| customer, order | 15 | 145 (145 to 147) | +17 % (+16 to +22) | +24 % (+24 to +81) | +5 % (+4 to +55) | +5 % (+5 to +44) | +6 % (+5 to +48) |
| customer, order | 150 | 213 (210 to 318) | −3 % (−34 to −1) | −5 % (−37 to −4) | −5 % (−36 to +13) | −15 % (−43 to +24) | −6 % (−37 to −4) |
| customer, order | 400 | 242 (240 to 248) | −9 % (−11 to −9) | −14 % (−16 to −13) | −11 % (−12 to −10) | −22 % (−24 to −22) | −14 % (−15 to −13) |
| customer, order | inner | 280 (274 to 295) | −32 % (−33 to −29) | −34 % (−36 to −33) | −35 % (−36 to −32) | −37 % (−39 to −36) | −49 % (−50 to −47) |

- **Slots help large pages and hurt small ones.** With 150 records and more they
  mostly save 15 to 35 %. With 15 records the search gets slower in nearly all cases,
  by up to a third: there are only 2 prefixes, which save next to no comparison but are one more place to
  read.
- **Records help small pages most.** Without the walk, a leaf of 15 records takes 30 to
  40 % less outside the cache. Customer and order gain little, as many prefixes are
  equal there.
- **On inner pages filled in ascending order, records are worse than slots** (−10 against
  −37 % outside the cache). The records lie in key order there, so the walk is cheap,
  and the arrays of 650 records are 3.9 KB.
- **AVX2 is not worth its `unsafe`.** It is a few percent faster than the plain loop on
  large pages in the cache, and no better outside. The halved array is as good for slots.
- **The bad case gets slower**: three columns on inner pages, by about 10 % with slots
  and up to 94 % with halved records.
- **Noise:** in the cache most ranges are a few points wide, with single
  outliers. Outside the cache they are 10 to 25 points wide, so differences between two
  prefix variants of less than about 10 points mean nothing there.

## What a whole read would gain

This is an estimate, because no engine has the prefixes. It takes the engine's times of
step 1 for each level, and the time that the *YCSB* pages save in step 2. The benchmark's
search outside the cache takes 771 ns on the leaf and 1,152 ns on the inner page; the
engine needs 850 and 899 ns. So the levels are weighted between in and out of the cache,
by where the engine's time lies between the two.

| | Uniform | Zipfian |
|---|---:|---:|
| Slots, loop | 1.1 % (0.7 to 1.2) | 0.5 % (0.4 to 0.6) |
| Slots, AVX2 | 0.7 % (0.3 to 0.9) | 0.3 % (0.2 to 0.4) |
| Slots, halved | 1.2 % (0.6 to 1.3) | 0.7 % (0.6 to 0.9) |
| Records, AVX2 | 1.6 % (1.5 to 1.6) | 1.4 % (1.3 to 1.5) |
| Records, halved | 1.6 % (0.5 to 1.9) | 1.7 % (1.3 to 1.9) |
| Records on leaves, slots above | 2.4 % (2.2 to 2.5) | 1.6 % (1.5 to 1.7) |

The ranges only have the noise of the benchmark, not the error of the estimate itself.
With slots, the leaf loses about 140 ns of the 450 ns that the two levels above it save.

The costs are not subtracted:

- **Space.** For a `BIGINT` key, a record of an inner page takes about 17.4 bytes with its
  share of the directory today. Slot prefixes add 0.7 bytes, or 4 %. An entry per record
  makes it 23 bytes, so the page holds a quarter fewer records.
- **Writes.** Every insert would move half of the record arrays on average, or
  change the slot arrays when a slot splits. A new key can also force the page
  to rebuild its prefixes. This was not measured.

## Conclusion

**For reads of large rows it is not worth it.** The search in a page does get faster, but it is only 5 to 7 % of a
read, and with one layout for all pages, the prefixes save a quarter to a third of that
at best. Against 1 to 2 % stand a page format of its own, new redo rules, and changes to all
code that writes the directory.

It can be worth it if

- **the rest of a read gets much cheaper.** The gain is about 0.3 to 0.5 µs per read
  with uniform keys. At 30 µs that is little; at 8 µs it would be 4 to 6 %.
- **a workload searches many large pages per operation**, such as lookups through
  secondary indexes or joins. A search in a page with 150 or more records outside the cache
  saves about 0.2 to 0.4 µs with slots, for most kinds of key. This was measured only for the search, not for
  such a workload.

If it is built after all, the shared prefix is needed, a plain loop is enough, and pages
with few records should keep today's search. One rule of the issue also has to change.
Filling up a short *search* key with zeros gives wrong results, because a key with fewer
fields stands for all records that start with it. It needs two bounds, one filled up with
`00` and one with `FF`. The test fails without the second.

## A slot for each record in inner pages

[#799](https://github.com/inno-rs/inno-rs/issues/799) asks again, because short
separators leave little more than the bytes that differ. So a throwaway model outside
the engine counted how many records a search in a full inner page has to compare.
The final read of the child page number, which every search needs, isn't in it. The
separators end at the first byte that differs from the left leaf, the leaves have
about 100 to 400 rows, and the searches are for keys of the table.

| Key | Groups of 4 to 8 | A slot for each record | Separators that fit: groups | each record |
|---|---:|---:|---:|---:|
| `BIGINT`, counting up | 3.2 | 0.0 | 821 | 667 |
| `BIGINT`, random | 3.2 | 0.0 | 1,102 | 841 |
| UUID | 3.2 | 0.0 | 1,102 | 841 |
| text, `user000000123` | 3.3 | 0.5 | 656 | 554 |
| customer, order | 3.2 | 0.0 | 761 | 627 |
| URL | 4.2 | 2.7 | 362 | 328 |
| text, `first.last7@mail.com` | 6.1 | 5.1 | 676 | 568 |
| three columns | 7.0 | 6.1 | 559 | 483 |
| TPC-C, customer by name | 7.9 | 7.1 | 482 | 424 |
| file paths | 6.7 | 5.7 | 196 | 184 |

- **For short keys the 4 bytes do decide alone.** But a page then holds 18 to 24 % fewer
  separators, and an insert moves half of a directory of about 4 KB. Outside the CPU
  cache, the times above were no better than with groups.
- **For long keys they don't.** Many separators have the same 4 bytes there.
- **A mark that the key ends within the 4 bytes changes nothing** in these numbers. It
  only helps if the 4 bytes of the search key and of a separator are equal. Where the key
  ends there, that is at most about one row of each leaf.
- **The limit of 32 shared bytes** only matters for the file paths. Without it they need 5.7
  comparisons, with it 6.6.
- **Halving the slots takes fewer instructions than counting all of them**: 521 against
  633 with AVX2 and 1,390 without, for `BIGINT` and groups. It needs no new format.

So the directory stays as it is, and the search halves it. The time of that hasn't
been measured in the engine yet.

## Running it

```bash
export CARGO_PROFILE_BENCH_LTO=fat CARGO_PROFILE_BENCH_CODEGEN_UNITS=1
taskset -c 9 cargo bench --bench key_prefix_search -- --noplot
cargo bench --bench key_prefix_search -- cold/text/   # one kind of key
cargo bench --bench key_prefix_search -- table        # what the prefixes leave
cargo test --test key_prefix
```
