# Glossary

**Buffer fix** — the name of a *pin* in the code of 1.0.6.

**Changed page** — a page whose newest changes are only in memory; *dirty* in the code.

**Checkpoint** — an LSN such that all changes before it are in the data files; redo
before it can be discarded.

**Clustered index** — the B+tree that stores the table's rows, keyed by the primary
key.

**Doublewrite buffer** — an area in the system tablespace where pages are written
before their real location, to survive torn writes.

**Extent** — 64 contiguous pages (1 MiB at 16 KiB pages), the unit of segment
allocation.

**FIL header / trailer** — the 38-byte header and 8-byte trailer present on every
page.

**Flush list** — changed pages ordered by oldest modification LSN.

**Fragment page** — one of the first 32 pages of a segment, allocated individually
rather than as part of a segment-owned extent.

**Heap number** — a record's permanent ordinal within its page; lock bitmaps are
indexed by it.

**Infimum / supremum** — system records bounding every index page's key range.

**Inode** — the on-disk descriptor of a segment.

**Latch** — a short-term mutex or read/write lock protecting a memory structure or
page; not visible to transactions.

**Lock** — a transactional table or record lock, held until commit or rollback.

**LSN** — log sequence number; a byte position in the redo stream.

**Memo** — the stack of resources (page guards, latches) held by a mini-transaction.

**Mini-transaction (mtr)** — an atomic group of page changes and their redo records.

**Next-key lock** — a lock on a record and the gap before it.

**Page directory** — the array of slots at the end of an index page used for binary
search.

**Persistent cursor** — a B+tree cursor that can release its latches and later
restore its position.

**Pin** — a count of users that keeps a page in its frame; separate from the page latch.

**Purge** — background removal of delete-marked records and obsolete undo.

**Read view** — a snapshot definition used by consistent reads.

**Redo log** — the write-ahead log of physical page changes.

**Roll pointer** — `DB_ROLL_PTR`, a pointer from a clustered record to the undo
record for its previous version.

**Segment** — a set of pages and extents that grow together (e.g. a B+tree's leaf
pages).

**Tablespace** — a logical array of pages identified by a space id, backed by one or
more files.

**Undo log** — records allowing a transaction's changes to be reversed and older row
versions to be reconstructed.

**WAL** — write-ahead logging: redo must be durable before the page it describes is
written.
