# Clustered and secondary B+trees

The chapter [The tree](../tree.html) explains the idea. This page has the rules.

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

A search does a binary search over the
[page directory](../on-disk/index-page.md#page-directory) on each level, then goes through
the few records of one slot, and remembers how many fields
matched on each side to speed up comparisons ("match cache"). The result is a
**cursor** positioned on a record according to a search mode: `PAGE_CUR_L`,
`PAGE_CUR_LE`, `PAGE_CUR_G`, `PAGE_CUR_GE`.

Latches are taken from top to bottom and from left to right, so they never deadlock.
[Latch crabbing](../latches.html) shows the way down. For a modification that might split,
the exclusive latch of the whole index is taken as well, unless the page is split in steps.

## Inserts, splits and merges

- **Optimistic insert**: the record fits in the leaf page; insert it under an
  X-latch on that one page.
- **Pessimistic insert**: the page is full. The page is split (InnoDB picks a
  split point, preferring to split at the insert point for sequential inserts),
  a node pointer is inserted into the parent (which may recursively split), and
  if the root splits the tree grows by one level.
  Indexes in the [prefix format](../prefix-format.html) and in the
  [truncated format](../low-key.html) are split [in steps](../blink.html)
  instead, without keeping others out of the tree, unless
  [a setting](../architecture/srv.md#splitting-pages) says otherwise.
- **Deletes** first only *delete-mark* the record; the space is reclaimed later
  by purge. When a page becomes less than half full, it is merged with a neighbour if the two
  fit on one page. Unlike in 1.0.6, an eighth of that page has to stay free, because
  [a full page would be split again at once](../architecture/btr.md).

## Persistent cursors

A plain cursor is only valid while the page latch is held. A **persistent
cursor** (`btr_pcur`) remembers its position — the record's key prefix plus the
page's *modify clock* — so it can release all latches between calls (e.g. between
two `ib_cursor_next` calls) and later *restore* its position. If it was on a record and the
modify clock is the same, the record is still there. Otherwise it searches again for the
saved key. (1.0.6 also trusts the clock at the ends of a page, where it can miss rows that
have come since.)

## The adaptive hash index

1.0.6 can build a hash index over frequently accessed B+tree prefixes in memory.
It is a pure optimisation and not persistent. This engine doesn't have it.
