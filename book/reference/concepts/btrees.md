# Clustered and secondary B+trees

The chapter [The tree](../tree.html) shows this in motion.

## The clustered index *is* the table

InnoDB stores each table as a B+tree ordered by the primary key — the
**clustered index**. Leaf pages contain complete rows. If a table has no
primary key, InnoDB uses the first unique non-null index, and failing that it
generates a hidden 6-byte `DB_ROW_ID`.

Every clustered-index record carries two hidden system columns after the key:

- `DB_TRX_ID` (6 bytes) — id of the last transaction that modified the row,
- `DB_ROLL_PTR` (7 bytes) — pointer to the undo record holding the previous
  version.

## Secondary indexes

A secondary index is another B+tree whose leaf records contain the secondary
key columns followed by the primary key columns. Looking up a row through a
secondary index therefore means a second descent of the clustered index. Secondary
records have no `DB_TRX_ID`/`DB_ROLL_PTR`; visibility is checked through the
clustered record (with a per-page `PAGE_MAX_TRX_ID` as a shortcut).

## Tree structure

- All pages of an index have the same structure; the root is just the page at a
  fixed page number recorded in the dictionary, and it never moves (when the root
  splits, its contents are moved down to a new child and the root gains a level).
- Leaf pages have level 0. Non-leaf records are **node pointers**: the minimum
  key of a child page plus the child page number.
- Pages on the same level form a doubly linked list via the FIL header prev/next
  fields, which makes range scans cheap.
- The leftmost non-leaf record on each level carries the *min-rec* flag so that
  it compares smaller than any key.

## Searching

A search descends from the root, at each level doing a binary search over the
page directory and then a short linear scan, and remembers how many fields
matched on each side to speed up comparisons ("match cache"). The result is a
**cursor** positioned on a record according to a search mode: `PAGE_CUR_L`,
`PAGE_CUR_LE`, `PAGE_CUR_G`, `PAGE_CUR_GE`.

Latching during descent follows a fixed order (top-down, left-to-right) so that
latches never deadlock: for a read, child is latched before the parent is
released (latch coupling); for a modification that might split, the whole path
can be held in exclusive mode.

## Inserts, splits and merges

- **Optimistic insert**: the record fits in the leaf page; insert it under an
  X-latch on that one page.
- **Pessimistic insert**: the page is full. The page is split (InnoDB picks a
  split point, preferring to split at the insert point for sequential inserts),
  a node pointer is inserted into the parent (which may recursively split), and
  if the root splits the tree grows by one level.
  Indexes in the [prefix format](../prefix-format.html) can also be split
  [in steps](../blink.html), without keeping others out of the tree.
- **Deletes** first only *delete-mark* the record; the space is reclaimed later
  by purge. When pages become sparse they can be merged with a neighbour.

## Persistent cursors

A plain cursor is only valid while the page latch is held. A **persistent
cursor** (`btr_pcur`) remembers its position — the record's key prefix plus the
page's *modify clock* — so it can release all latches between calls (e.g. between
two `ib_cursor_next` calls) and later *restore* its position: optimistically if the
page has not changed, otherwise by searching again for the saved key.

## The adaptive hash index

InnoDB builds a hash index over frequently accessed B+tree prefixes in memory.
It is a pure optimisation and not persistent; this port does not plan to
implement it initially.
