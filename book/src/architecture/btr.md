# page and btr: index pages and B+trees

## `page` — current state (keep the layout)

`src/page/page0page.rs` wraps a page frame (`Page`, holding a raw pointer) and
implements the index page header fields, the record heap (`page_mem_alloc_heap`,
`page_mem_free`), the page directory (slot get/set, `n_owned`, adding and
splitting slots), max insert size, finding records by heap number, copying record
lists for splits, and `page_create_write_log`. `src/page/page0cur.rs` is the page
cursor: positioning, next/prev, `page_cur_search_with_match` (binary search over
directory slots then linear scan with a match cache), `page_cur_insert_rec_low`
and `page_cur_delete_rec`.

The algorithms are right in shape and covered by tests. Changes needed:
`Page`/`PageCur` must borrow from guards instead of raw pointers, mutations must go
through the mtr's `PageWriter` and emit record-level redo, the compact format must
be added, and `page_data_calc_checksum` (CRC32 today) must move to the 1.0.6 fold
checksum in `buf`.

## `btr` — current state (rewrite)

- `btr0btr.rs` — `BTree` (holding `Arc<BufPool>`, `Arc<Mutex<Fsp>>`,
  `Arc<Mutex<LockSys>>`, `Arc<Index>`): page allocation, level and index-id
  setters, prev/next links, root lookup, reorganisation, node pointer decoding,
  and an index printer.
- `btr0cur.rs` — `BTreeCursor`: `search_to_nth_level`, `optimistic_insert`,
  `pessimistic_insert`, `page_split_and_insert`, `root_raise_and_insert`,
  `insert_on_non_leaf_level`.
- `btr0pcur.rs` — `BTreePCursor`: position state (before-first / on-record /
  after-last on page and in tree) and in-page movement; store/restore of position
  is not yet implemented.

Node pointers encode the child page number with native little-endian
`to_le_bytes` (both in `btr0btr.rs` and `dict0types.rs`), which is not
compatible with 1.0.6. Latching during descent is not modelled (pages are fetched
with whatever latch the old `BufPool::get` provides), and modifications are not
redo-logged.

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
