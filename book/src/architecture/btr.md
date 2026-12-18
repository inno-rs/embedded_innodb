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
the same operations. Writes are not yet redo-logged.

## `btr` — current state

The old `BTree`/`BTreeCursor`/`BTreePCursor` code has been removed; the tree
layer is being ported anew on top of `page` and `fsp`. Only the node pointer
child page number codec (big-endian, as `mach_read_from_4`) remains.

## Target design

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
  the block's modify clock; `restore_position` tries the optimistic path (same
  block, same clock) and otherwise re-searches. This is what lets API cursors
  release all latches between `ib_cursor_next` calls.
- **Big records**: externally stored columns (`btr0blob`-style) for rows over half
  a page.
- **Locking hooks**: the cursor calls into `lock` for insert-intention checks and
  into `trx` to write undo before modifying a clustered record.
