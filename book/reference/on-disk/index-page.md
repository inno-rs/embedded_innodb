# Index page layout

The chapter [The page, byte by byte](../page-layout.html) shows such a page. New indexes can also have
two other formats. [One](#the-prefix-format) differs at the end of the page, and
[the other](#the-truncated-format) also leaves out the beginning of the keys.

An index page (`FIL_PAGE_INDEX`) holds B+tree records. Its body has four areas:
a fixed **page header**, the two **system records**, the **record heap** growing
upward, and the **page directory** growing downward from the trailer.

```text
      0 +-------------------------------+
        | FIL header (38)               |
     38 +-------------------------------+
        | page header (36)              |
     74 | leaf segment header (10)      |  root page only
     84 | non-leaf segment header (10)  |  root page only
     94 +-------------------------------+  PAGE_DATA
        | infimum + supremum records    |
        +-------------------------------+
        | user records (heap) ...       |
        |              grows down  v    |
        +-------------------------------+  PAGE_HEAP_TOP
        |         free space            |
        +-------------------------------+
        |              grows up    ^    |
        | page directory slots (2 each) |
  16376 +-------------------------------+
        | FIL trailer (8)               |
  16384 +-------------------------------+
```

## Page header (at offset 38)

```text
 page off  hdr off  len  field
 --------  -------  ---  ----------------------------------------------------
       38        0    2  PAGE_N_DIR_SLOTS   number of directory slots
       40        2    2  PAGE_HEAP_TOP      offset of the end of the heap
       42        4    2  PAGE_N_HEAP        records in heap incl. infimum/supremum
                                            and deleted; bit 15 set = compact page
       44        6    2  PAGE_FREE          offset of first record in free list
       46        8    2  PAGE_GARBAGE       bytes in deleted (free list) records
       48       10    2  PAGE_LAST_INSERT   offset of last inserted record, or 0
       50       12    2  PAGE_DIRECTION     last insert direction (left/right/none)
       52       14    2  PAGE_N_DIRECTION   consecutive inserts in that direction
       54       16    2  PAGE_N_RECS        user records on the page
       56       18    8  PAGE_MAX_TRX_ID    highest trx id that modified the page
                                            (secondary index leaves)
       64       26    2  PAGE_LEVEL         0 = leaf
       66       28    8  PAGE_INDEX_ID      id of the index this page belongs to
       74       36   10  PAGE_BTR_SEG_LEAF  segment header (root only)
       84       46   10  PAGE_BTR_SEG_TOP   segment header (root only)
       94       56       PAGE_DATA
```

`PAGE_DIRECTION` and `PAGE_N_DIRECTION` drive the split-point heuristic for
sequential inserts.

## System records

The infimum and supremum are full records with fixed contents (`"infimum\0"` and
`"supremum"` as their data):

| Format | Infimum origin | Supremum origin | First free heap byte |
|---|---|---|---|
| Redundant | 101 | 116 | 125 |
| Compact | 99 | 112 | 120 |

Heap numbers 0 and 1 are infimum and supremum; user records start at 2.

## Record list and free list

Records form a singly linked list in key order: infimum → user records →
supremum, via each record's *next* field. Deleted records (after purge or
rollback) are moved to a separate list starting at `PAGE_FREE`, and their space is
counted in `PAGE_GARBAGE`; it is reused for new records of suitable size, and
reclaimed completely by page reorganisation.

## Page directory

The directory is an array of 2-byte record offsets, stored **backwards** from
offset `16376 - 2` (slot 0) downward. Slot 0 points to infimum, the last slot to
supremum. Each slot points to the *last* record of a group; that record's
`n_owned` says how many records the group contains. Infimum owns only itself;
other groups own between 4 and 8 records (the supremum group 1 to 8). Groups are
split or merged as records come and go.

Search is a binary search over slots followed by a linear scan of at most 8
records.

```text
   infimum -> r1 -> r2 -> r3 -> r4 -> r5 -> r6 -> supremum
   (own 1)                (own 4)                  (own 3)
      ^                      ^                        ^
   slot 0                 slot 1                   slot 2
   @16374                 @16372                   @16370
```

## The prefix format

This format isn't in 1.0.6. New indexes get it if
[`page_format`](../architecture/srv.md#page-format) is `prefix`. The chapter
[The prefix format](../prefix-format.html) explains why it exists, and
[`docs/compat/ON_DISK.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/compat/ON_DISK.md)
has all rules.

The header, the records and the heap are as above. Only the end of the page is different, where
`n` is the number of a slot and `K` the length of the high key:

```text
 page off            len  field
 ------------------  ---  ----------------------------------------------------
 16336 - K - 6(n+1)    6  directory slot n: 4 bytes of the key behind the shared
                          prefix, then the 2-byte record offset
 16336 - K             K  the high key (K = 0 if the page is the last of its level)
 16336                32  the shared prefix, then zeros
 16368                 1  length of the shared prefix, 0 to 32
 16369                 1  flags: bit 0 is UNFINISHED, the others are 0
 16370                 2  K
 16372                 2  size of the record header in the high key, or 0
 16374                 2  0
 16376                 8  FIL trailer
```

- **The mark of the page** is bit 14 of `PAGE_N_HEAP`, always together with bit 15. The number of
  records in the heap is then in the low 14 bits.
- **The mark of the index** is bit 32 of the column `TYPE` in `SYS_INDEXES`.
- **All keys on the page** begin with the shared prefix. An insert can make it shorter.
- **The high key** is above all keys of the page, and not above any key to the right.
  [What the high key is for](../high-key.html) shows how a search uses it.
- **`UNFINISHED`** says that the right neighbour may not have its node pointer yet, because
  the page was split [in steps](../blink.html).
- **Redo** has two more [types of records](redo-log.md), 52 to create such a page, and 53 to
  set the high key and the flags.

## The truncated format

With `page_format=truncated`, a page has the prefix format, but its records leave out the first
bytes of their keys. The flag `TRUNCATED` in the tail marks such a page.

```text
        | free space                    |
        +-------------------------------+
        | directory slots (6 each)      |
        +-------------------------------+  16336 - K - L
        | the rest of the low key (L)   |
        +-------------------------------+  16336 - K
        | high key (K)                  |
  16336 +-------------------------------+
        | tail (40)                     |
  16376 +-------------------------------+
        | FIL trailer (8)               |
  16384 +-------------------------------+

 page off  len  field of the tail
 --------  ---  ----------------------------------------------------------
    16336   32  bytes that follow the first P bytes in every key
    16368    1  S, how many of them are used
    16369    1  flags: 1 UNFINISHED, 2 TRUNCATED, 4 LOW_UNKNOWN
    16370    2  K, the length of the high key
    16372    2  P, the bytes that each record leaves out
    16374    2  L, the length of the rest of the low key
```

The page stores both of its limits, as bytes of a key without a record header. Every key on the
page is between them, so it begins with the bytes that both have in common. The first `P` of
these are left out of the records and of the low key. They are only in the high key. If a page
has no low or no high key, `P` is 0. `LOW_UNKNOWN` says that there is a low key, but that the
page had no room for it.

The record header has the lengths of the whole fields. So the length of a key on the page is
that in the header less `P`, and the columns behind the key begin `P` bytes earlier. A copy of a
record outside of the page is always whole.

`P` only changes when the limits of the page change, in a split or a merge. Then all records of
the page are written again.

The index has bit 64 in `TYPE`, together with bit 32. Record 54 of the
[redo log](redo-log.md) creates such a page, and 55 sets both limits and the flags.
