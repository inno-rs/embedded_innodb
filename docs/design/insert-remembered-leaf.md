# An insert that remembers its leaf

Status: **implemented**, part of [#901](https://github.com/inno-rs/inno-rs/issues/901). It continues
[an insert without waiting](insert-without-waiting.md).

A cursor that inserts rows in the order of the key goes from the root to the same leaf each time. An insert of `ib_perf1`
needed 13,354 instructions before this, and about 2,500 of them were the latch on the index, the root and the
search in it. 1.0.6 doesn't have them, because its adaptive hash index leads it to the leaf. We don't want a hash index. But the
cursor can remember where its last row went.

> **Note of 2026-12-28:** The numbers of 1.0.6 in this document are from a build without its atomics, so they don't show how fast it really is. See [the results log](../../book/reference/performance/log.md#2026-12-28--106-was-measured-without-its-atomics-901).

## What is remembered

After an insert without waiting, the cursor keeps the number of the leaf and its modify clock
([`BtrIo::modify_clock`](../../src/btr/btr0io.rs)), which is the frame and a counter. This is what a stored cursor position
uses, too. It is one more value beside the memory for the next row, and like that it is dropped when an insert goes the ordinary way, and when
the cursor follows a TRUNCATE.

The value is taken after the row is written and before the mini-transaction commits, so while the leaf is still latched.
If it were taken later, a split could come in between, and the cursor would remember the leaf as it is after the split.

## The next insert

1. Latch the remembered page exclusively, if it is in the pool and the latch is free.
2. Compare the modify clock. If it is another one, forget the leaf.
3. Search in the page, with `PAGE_CUR_LE`. That finds the record before the new one, and the one behind it.
4. The key belongs to this leaf if
   - the record before it is a user record, and
   - the one behind it is a user record too, or the page has no right neighbour.
5. Go on as today with the checks on the leaf, the locks and the undo record.

If one of the steps 1 to 4 fails, the page is released, and the search starts at the root as today. So this decides only how the leaf is
found, and it never leads to the ordinary way by itself.

## Why this is right

- **It is still the same leaf.** The clock changes whenever a record is removed or moved, in a split, a merge or a
  reorganisation, and when the page is freed or leaves the pool. With the same frame and clock, the
  page is a leaf of the same index, and all records that it had are still on it. A page that leaves the pool and comes back
  into the same frame has another clock, because it changes when the page leaves. What the insert buffer adds to
  a page that is read is there before anybody can latch it.
- **The key belongs there.** The records of an index are in order over all leaves. What is between two records of one leaf can't be
  anywhere else, and what is behind the last record of the last leaf can't either. The record before the new one is always
  one of the leaf, so the smallest key of the leaf and its node pointer never change. A key before the first record, or
  behind the last one of any other leaf, may belong to the neighbour. Only the pages above can tell, so then the search
  starts at the root.
- **Without the latch on the index.** It protects the way down from a change of the tree. Here there is no way down. Whoever
  changes the tree at this leaf has to latch the leaf exclusively. 1.0.6 does the same after a hit in its hash index.
- **Without waiting, and in the order of the latches.** Only one page is latched, and only if it is free. When the search
  starts at the root instead, nothing is latched any more.
- **DROP and TRUNCATE.** The transaction has the IX lock on the table, and the definition of the table is compared after the leaf is
  latched, as today. The pages of a dropped tree are freed, which changes their clocks.
- **Page formats.** If the page leaves out the beginning of its keys, the search compares that as well. A page whose split isn't
  finished has moved its records already, so its clock is another one.

## What it costs when it doesn't help

With keys in random order, nearly every insert would latch and search a leaf for nothing. So a cursor
forgets the leaf when step 4 fails, and remembers one again only when two inserts in a row went to the same leaf. Then random
inserts only compare two page numbers.

## How it is tested

- `both_ways_write_the_same`, with keys in order and in random order.
- `an_insert_remembers_the_leaf` has each condition: a key before the first record, behind the last one with and without a right
  neighbour, equal to a record, a latched leaf, and a leaf that was split since then. The root is latched meanwhile, so that only
  the remembered leaf can lead to an insert.
- `a_page_that_comes_back_has_another_clock`, with all three pools.
- Shuttle: `a_remembered_leaf_meets_splits_and_merges`. One cursor inserts in order, while another transaction splits its leaf and
  merges the pages again. Afterwards the tree is valid, and all rows are there.

A merge empties a page before it frees it. So a leaf that was merged is refused even without the clock, and Shuttle can't show there that the
clock is needed. The first test does.

## The gain

Counted with callgrind for one row of `ib_perf1` with keys in order:

| Instructions | before | now | 1.0.6 |
|---|---:|---:|---:|
| Insert | 13,354 | 10,892 | 8,804 |
| Copy | 17,049 | 14,434 | 10,721 |
