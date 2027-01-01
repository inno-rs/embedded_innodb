# page and btr: index pages and B+trees

The chapters [A page](../page.html) and [The tree](../tree.html) explain the ideas, and
[Clustered and secondary B+trees](../concepts/btrees.md) has the rules. This page is about
the code.

## `rem` and `page`

`src/rem/rem0rec.rs` reads and writes physical records of both row formats,
REDUNDANT and COMPACT, as offsets into a byte slice: header fields (`n_owned`,
heap number, info bits, status, next record), `rec_get_offsets` (the field
offsets, SQL NULL and externally stored flags), conversion of a data tuple to a
record, prefix copies and in-place field updates. The layers above describe an
index with `rem::rem0types::IndexDef` (the row format, type flags, `n_uniq` and
per field the column type, fixed length and nullability) instead of the
dictionary cache object. `src/rem/rem0cmp.rs` compares tuples and records with
the 1.0.6 rules: space padding for character types, whole-field comparison of
`FLOAT`, `DOUBLE`, `DECIMAL` and client types, SQL NULL smallest, the
`REC_INFO_MIN_REC_FLAG` rule, and the matched fields and bytes the page search
needs.

`src/page/page0page.rs` works on a page frame: the index page header, the
directory (slot split, balance and delete), the record heap and free list,
`page_create`, the middle record, copying, moving and deleting record lists
(returning the old and new heap numbers of moved records for the lock table),
and `page_validate`. `src/page/page0cur.rs` is the page cursor:
`page_cur_search_with_match` (one search for typed keys, one for
[normalised keys](normalized-keys.md) and one for the key prefixes in the directory), `page_cur_insert_rec_low` (free list reuse, heap
numbers from `PAGE_N_HEAP`, the `PAGE_LAST_INSERT` and direction fields, slot
splits), `page_copy_rec_list_end_to_created_page` and `page_cur_delete_rec`.
Pages built by these functions are byte-identical to the pages 1.0.6 builds for
the same operations. The functions write the frame and don't log; the B-tree
layer logs each operation through `MtrPage`.

## `btr`

The tree layer works on any `btr::btr0io::BtrIo`: the `fsp` page and segment
interface plus the mini-transaction memo (page latches, the index tree latch),
the per-page modify clock and the lock system. `MemBtr` is the in-memory
implementation used by the tests.

`src/btr/btr0cur.rs` has the tree cursor: the search `btr_cur_try_search`, and
`btr_cur_search_level` for all levels and for siblings, with the 1.0.6 latch
modes (`BTR_SEARCH_LEAF`, `BTR_MODIFY_LEAF`, `BTR_MODIFY_TREE`,
`BTR_CONT_MODIFY_TREE`, `BTR_SEARCH_PREV`, `BTR_MODIFY_PREV`), the `>=`/`>`
search modes mapped to `<`/`<=` on the non-leaf levels, and the up/low match
counts; `btr_cur_open_at_index_side`; the optimistic insert (with the 1.0.6
rules for when a page is too full and when a clustered leaf must be split
rather than filled) and the pessimistic insert (free extent reservation, root
raise or split); delete marking; the optimistic delete and the pessimistic
delete (page discard, node pointer fix-up, merge); and the in-place,
optimistic (delete and insert on the page) and pessimistic (split) updates of
`src/btr/btr0upd.rs` update vectors. The lock checks and the undo records go
through the `BtrTrx` trait, which the row layer implements.

`src/btr/btr0btr.rs` has the tree structure: `btr_create`, `btr_free_but_not_root`
and `btr_free_root` on the two file segments of a tree, page allocation (which
takes the segments from `IndexDef::segs`, where the first search has put them,
and so doesn't latch the root as 1.0.6 does) and
freeing, node pointers (`dict_index_build_node_ptr` and the parent lookups),
page reorganization, the root raise and the page split with the 1.0.6 split
point heuristics (`PAGE_LAST_INSERT` for sequential inserts to the right and
to the left, the middle record otherwise, and a split that is sure to make room
on the second try), page merges (`btr_compress` into the left or right
sibling, or lifting the only page of a level into its parent) and discards,
level lists, and `btr_validate_index`, which checks every
page and record and the node pointers, sibling links and record order of every
level. Splits, root raises, merges, discards, reorganizations, deletes and
updates keep the lock table in step through the `lock_update_*`/`lock_move_*`
hooks.

A delete that leaves a page less than half full is repeated with the exclusive index
latch, to merge the page with its sibling. Mostly the sibling is too full for that. So
`btr_cur_delete_on_leaf` looks for room first (`btr_merge_is_futile`), and if there is
none, it deletes the record right there. 1.0.6 finds that out only under the exclusive
latch. `btr_merge_sibling` chooses the sibling and
`btr_merge_fits` compares the sizes, and `btr_compress` calls both, too.
This also holds for the tree of the insert buffer, from which a merge deletes each entry.

- The sibling is latched without waiting. So there can't be a deadlock, although the left
  sibling comes before the page in the order of the latches. If the latch isn't free, the
  delete takes the exclusive index latch as before.
- The sibling stays latched until the commit. After that the mini-transaction only waits for
  the bitmap page of the insert buffer, and nobody who holds one waits for an index page.
- The siblings can't change while the page is latched, because their links are in the page.
- The link to the previous page can be wrong, and nothing in the tree relies on it. So the
  sibling is only asked if it is a leaf of the same index and format, and the left one also
  has to link back to the page. Otherwise `btr_compress` finds it through the father.
- The answer can be out of date right after the commit, when others delete in the sibling.
  The next delete from the page looks again. It's the same in 1.0.6, where a delete from
  the sibling doesn't look at this page either, unless it is the one that the sibling
  would be merged into.

Two leaves are only merged if an eighth of the page stays free. This is a deliberate difference
from 1.0.6, where the merged page may be full. Then the next insert splits it, the next delete merges the halves again, and so on. The
table `new_order` of TPC-C showed this. It is a queue for each district: new orders come at the
end of a district's rows, and the oldest go at the start of the next district's, often on the
same page. Each of these merges and splits changes the tree under the exclusive index latch, and
the other clients wait for that latch.

These are the medians of three runs of TPC-C with 8 threads, on 12 processors of a machine that
others used too. Each run took 4 seconds after a second of warm-up, and the counts include both.
They are for `new_order` only:

| Rule | Splits | Splits after a merge | Merges | Waits for the shared index latch | Insert |
|---|---|---|---|---|---|
| a merged page may be full, as in 1.0.6 | 1,300 | 1,179 | 1,235 | 4,191 | 366 µs |
| the same, but a merge is tried below 3/8 of a page, and not at each delete | 263 | 147 | 157 | 585 | 161 µs |
| a sixteenth stays free | 223 | 109 | 142 | 428 | 140 µs |
| **an eighth stays free** | 121 | 0 | 37 | 97 | 129 µs |
| a quarter stays free | 120 | 0 | 34 | 91 | 128 µs |

A sixteenth isn't enough, because an insert in the order of a clustered index leaves that much
free for updates, and splits the page before.

The price is space. When rows are deleted in random order, the merges begin later. This is the
number of leaves that are left in a tree of 45 leaves with rows of 60 bytes, as the mean of four
orders:

| Rows deleted | Full leaves would be | 1.0.6 | An eighth stays free | A quarter |
|---|---|---|---|---|
| 50 % | 22.5 | 27.5 | 40.3 | 44.3 |
| 70 % | 13.5 | 18.5 | 20.5 | 25.3 |
| 80 % | 9 | 12.8 | 14.3 | 15.8 |
| 90 % | 4.5 | 6.8 | 6.5 | 7.8 |

A page whose last row goes always leaves the tree, however full its neighbours are, and so does
the only page of a level.

Fewer merges also change which inserts wait. When a split moves a locked row to a new page, the
end of the page before inherits the row's lock, as in 1.0.6, and nobody can insert there. The
start of the new page, before the row, isn't locked. Only when the two pages are merged again
does the row inherit that lock, and then all of the gap before it is locked. In 1.0.6 such a
merge can come when the rows before the locked one go again, for example in a rollback. If ours
doesn't come, an insert just before the row goes on, where it waits in 1.0.6. No lock that a
transaction has asked for is missing: a locking read locks its gap itself, and each row that
comes into the gap inherits that lock. The test `gap_after_split` compares both.

The prefix format and the truncated format have their own rule, below. There a merged page is at
most three quarters full, so they don't have this problem: in the test
`a_merged_page_is_not_split_at_once` no split hits a page that was merged just before.

In a compressed tablespace (`ROW_FORMAT=COMPRESSED`) the same functions take
the zip paths of 1.0.6: roots and pages are created with `page_create_zip`
(`btr_create_index` needs the index definition, whose fields are compressed
into the page), header fields and sibling links are written to both images
(`MLOG_ZIP_WRITE_HEADER`), child page numbers with `page_zip_write_node_ptr`, a
reorganization that does not compress leaves the page unchanged, record lists
copied to a new page are compressed (or the page is copied byte for byte with
`page_zip_copy_recs` and the extra records deleted), the split leaves room for
the compressed directory and puts the new record alone on the upper half of a
page that was split already, updates in place check the modification log
(`btr_cur_update_alloc_zip`, `DB_ZIP_OVERFLOW`), system columns go to the
uncompressed trailer, and the insert buffer free bits of compressed leaves use
the room in the modification log. The `btr_oracle_zip` harness test builds the
same trees as the C library at every page size from 1K to 16K: same shape, and
the C library decompresses and recompresses our pages to the same bytes.

The `btr_oracle` harness test cross-checks this against the C library: the
index pages of trees built by 1.0.6 pass our validators, and our code builds
trees of exactly the same shape (pages per level and records per page) for the
same inserts followed by updates that change record sizes, in both row
formats, in ascending, descending and random order, for trees of two and three
levels. For this, a test hook lets a merge fill a page, as in 1.0.6. With our own rule,
the test only compares the rows, and validates the tree. `btr_oracle_zip` does the same.

`src/btr/btr0pcur.rs` is the persistent cursor: open (by search or at either
end), moves within a page and across pages in both directions with the 1.0.6
latch coupling, and `store_position`/`restore_position`, which restores without
a search when the cursor was on a record and the page is still in the same frame
with the same modify clock, and otherwise searches for the stored ordering prefix.
(Behind the last record or before the first one, records can come without a change of
the clock.) To latch left to right, a backward move commits and
then searches again. Unlike 1.0.6, it searches for the last key below the lower
limit of its page, which is the key of the node pointer that the last search
followed, so it doesn't need the link to the previous page. If the limit isn't
known, for example because the cursor came to the page from the left, it
restores the position with `BTR_SEARCH_PREV`/`BTR_MODIFY_PREV` as 1.0.6 does. On
pages in the prefix format it searches for the limit instead, because there the
link may be wrong.

Trees in the [prefix format](../on-disk/index-page.md#the-prefix-format) have two more files. `src/btr/btr0blink.rs` splits a page in
steps (`btr_blink_split`, `btr_blink_finish`), each with a mini-transaction of its own,
under the shared index latch. A search there compares its key with the high key of the page
and goes right if it has to. The split of a leaf cuts the high key short: it is a key
between the two pages, but not always that of a row. `src/btr/btr0merge.rs` merges pages from the parent down, in
steps too or under the exclusive index latch. A delete tries a merge only if less than 3/8
of the page are left, not 1/2 as in the plain format. The steps are
the default, and [a setting](srv.md#splitting-pages) turns them off. The chapters
[Splits that let others pass](../blink.html), [One latch at a time](../one-latch.html) and
[What the high key is for](../high-key.html) explain them.

Trees in the [truncated format](../on-disk/index-page.md#the-truncated-format) use the same code,
but their pages store both limits, the high key and the low key. All keys of a page begin with the
bytes that both limits have in common, so the records leave these bytes out. Whoever needs a
whole key puts them back in front (`src/page/page0key.rs`). When a split, a merge or a node
pointer that moves to the neighbour changes a limit, the two may have more or fewer bytes in
common. Then `btr_set_limits` lays the page out anew: all records are written again with the new
number of bytes left out, and their locks move with them. A merge is only done if the records
fit with the bytes that they get back.

`src/btr/btr0blob.rs` stores columns externally, as 1.0.6 does for clustered
index records that would take more than half a page: `dtuple_convert_big_rec`
moves the longest variable-length columns out, leaving a 768-byte local prefix
(REDUNDANT and COMPACT; none for the newer formats) and a 20-byte field
reference (space, first page, offset, owner/inherited flags and length). The
optimistic and pessimistic inserts and the pessimistic update hand the moved
columns back to the caller, which writes them to a chain of
`FIL_PAGE_TYPE_BLOB` pages from the leaf segment. Deletes free the chains the record owns; updates without undo
(rollback) free the replaced ones, unless inherited. The `btr_oracle` test also
reads the BLOB chains of C-built tables back with this code and checks that our
trees have the same shape and the same local record bytes.

One call stores or frees one page (`btr_store_next_page`, `btr_rec_free_next_page`), in a
mini-transaction that also changes the reference in the row. So after a crash the
reference leads to every page that is in use, and the rollback frees them. The length in
the reference is 0 while the value isn't complete: it is written with the last page, and
the first page that is freed sets it back to 0. (1.0.6 lets the length grow with each page of
an uncompressed value, which nobody can see, because the row stays latched.)

In a compressed tablespace (`ROW_FORMAT=COMPRESSED`) the column is instead one
zlib stream spread over `FIL_PAGE_TYPE_ZBLOB` / `ZBLOB2` pages of the compressed
page size, chained through `FIL_PAGE_NEXT`, with exactly the deflate parameters
and page layout of 1.0.6 (`c_oracle_zblob` compares the pages with C's byte for
byte); the field reference on the compressed record page is updated with
`page_zip_write_blob_ptr`. The inserts and updates of compressed records choose
the columns to store externally with `dtuple_convert_big_rec_zip`.

Inserts into secondary index leaves of compressed tables are buffered as in
1.0.6: `ibuf_insert_low` checks the free bits in `zip_size / 32` byte units,
and the merge inserts into the compressed page (`page_cur_tuple_insert` with
the `page_zip`, then `btr_page_reorganize` and a second try) and sets the free
bits with `ibuf_index_page_calc_free_zip`. `c_oracle_ibuf_zip` checks the
merged pages against C's byte for byte, both for C's buffered entries merged
by us and for ours merged by C.

`src/btr/btr0rea.rs` finds the page numbers for the [read-ahead of scans](../concepts/buffer-pool.md#read-ahead)
in the level above the leaves.
