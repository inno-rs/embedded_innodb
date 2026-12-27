# page and btr: index pages and B+trees

## `rem` and `page` — current state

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
`page_cur_search_with_match`, `page_cur_insert_rec_low` (free list reuse, heap
numbers from `PAGE_N_HEAP`, the `PAGE_LAST_INSERT` and direction fields, slot
splits), `page_copy_rec_list_end_to_created_page` and `page_cur_delete_rec`.
Pages built by these functions are byte-identical to the pages 1.0.6 builds for
the same operations. The functions write the frame and don't log; the B-tree
layer logs each operation through `MtrPage`.

## `btr` — current state

The tree layer works on any `btr::btr0io::BtrIo`: the `fsp` page and segment
interface plus the mini-transaction memo (page latches, the index tree latch),
the per-page modify clock and the lock system. `MemBtr` is the in-memory
implementation used by the tests.

`src/btr/btr0cur.rs` has the tree cursor: `btr_cur_search_to_nth_level` with the
1.0.6 latch modes (`BTR_SEARCH_LEAF`, `BTR_MODIFY_LEAF`, `BTR_MODIFY_TREE`,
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
freeing, node pointers (`dict_index_build_node_ptr` and the father lookups),
page reorganization, the root raise and the page split with the 1.0.6 split
point heuristics (`PAGE_LAST_INSERT` for sequential inserts to the right and
to the left, the middle record otherwise, and a split that is sure to make room
on the second try), page merges (`btr_compress` into the left or right
sibling, or lifting the only page of a level into its father) and discards,
level lists, and `btr_validate_index`, which checks every
page and record and the node pointers, sibling links and record order of every
level. Splits, root raises, merges, discards, reorganizations, deletes and
updates keep the lock table in step through the `lock_update_*`/`lock_move_*`
hooks.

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
levels.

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

Trees in the prefix format have two more files. `src/btr/btr0blink.rs` splits a page in
steps (`btr_blink_split`, `btr_blink_finish`), each with a mini-transaction of its own,
under the shared index latch. A search there compares its key with the high key of the page
and goes right if it has to. The split of a leaf cuts the high key short: it is a key
between the two pages, but not always that of a row. `src/btr/btr0merge.rs` merges pages from the father down, in
steps too or under the exclusive index latch. A delete tries a merge only if less than 3/8
of the page are left, not 1/2 as in the plain format. The steps are
the default, and [a setting](srv.md#splitting-pages) turns them off. The chapters
[Splits that let others pass](../blink.html), [One latch at a time](../one-latch.html) and
[What the high key is for](../high-key.html) explain them.

`src/btr/btr0blob.rs` stores columns externally, as 1.0.6 does for clustered
index records that would take more than half a page: `dtuple_convert_big_rec`
moves the longest variable-length columns out, leaving a 768-byte local prefix
(REDUNDANT and COMPACT; none for the newer formats) and a 20-byte field
reference (space, first page, offset, owner/inherited flags and length). The
optimistic and pessimistic inserts and the pessimistic update hand the moved
columns back to the caller, which writes them with
`btr_store_big_rec_extern_fields` to a chain of `FIL_PAGE_TYPE_BLOB` pages from
the leaf segment. Deletes free the chains the record owns; updates without undo
(rollback) free the replaced ones, unless inherited. The `btr_oracle` test also
reads the BLOB chains of C-built tables back with this code and checks that our
trees have the same shape and the same local record bytes.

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

## Target design

This is the original design. It is built, as described above.

- **Search** (`btr_cur_search_to_nth_level`): take the index tree latch in S
  (or X for pessimistic modifications), descend with latch coupling using mtr
  savepoints — S-latch child, release parent — and at the leaf take S or X
  depending on the operation. Leaf-level modes `BTR_SEARCH_LEAF`,
  `BTR_MODIFY_LEAF`, `BTR_MODIFY_TREE`, plus "search previous" for backward scans.
- **Insert / update / delete**: optimistic path under one leaf X-latch;
  pessimistic path under the tree X-latch with `fsp_reserve_free_extents`, split
  point selection compatible with 1.0.6, node pointer maintenance and root raise.
  Delete-mark and physical delete (for purge and rollback) are separate.
- **Persistent cursor** (`btr_pcur`): `store_position` saves the record prefix and
  the block's modify clock; `restore_position` tries the optimistic path (on a
  record, same block, same clock) and otherwise re-searches. This is what lets API cursors
  release all latches between `ib_cursor_next` calls.
- **Big records**: externally stored columns (`btr0blob`-style) for rows over half
  a page.
- **Locking hooks**: the cursor calls into `lock` for insert-intention checks and
  into `trx` to write undo before modifying a clustered record.
