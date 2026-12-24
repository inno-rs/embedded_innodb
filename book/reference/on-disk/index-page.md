# Index page layout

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
