# The buffer pool and LRU

The **buffer pool** is a fixed-size cache of page frames in memory. Every access
to a database page goes through it.

## Blocks, frames and the page hash

Each slot in the pool is a **block**: a page-sized, page-aligned **frame** plus
control information — the page id it currently holds, its state, a *buffer-fix*
count, an *io-fix* state, a read/write latch, the oldest and newest modification
LSNs, and list links. A hash table maps `(space, page_no)` to the block holding
that page.

## Fixing and latching

Two different things keep a page safe:

- A **buffer fix** (pin) prevents the block from being evicted or reused for
  another page. It says nothing about the page contents.
- A **page latch** (an S or X read/write lock on the block) protects the page
  *contents*. Readers take S, modifiers take X.

`buf_page_get` does both: it finds (or reads) the page, increments the fix count,
and acquires the requested latch. Both are released when the mini-transaction
that requested them commits. A missing release is a leak that eventually wedges
the pool; a double release corrupts it — one of the motivations for RAII
guards in this port (see [buf](../architecture/buf.md)).

## Lists

- **Free list** — blocks holding no page.
- **LRU list** — blocks holding pages, in approximate recency order.
- **Flush list** — dirty blocks, ordered by *oldest modification LSN*. The tail of
  this list determines how far a checkpoint can advance.

## Midpoint insertion LRU

A naive LRU is wrecked by a single table scan. InnoDB splits the LRU list into a
*young* sublist and an *old* sublist (by default the old part is about 3/8 of the
list). Newly read pages are inserted at the **midpoint** (the head of the old
sublist). Pages are evicted from the tail.

When a page moves to the young head depends on `lru_block_access_recency`. If it is
above 0, a page in the old sublist moves only when it is accessed again at least
that many milliseconds after its first access, which keeps a scan out of the young
sublist. The default is 0, as in 1.0.6: once the pool is evicting, a newly read page
moves up on its first access, so a large scan can still push the working set out.
The list is split only when it has at least 512 pages.

To avoid moving blocks on every access, a page in the young sublist is only moved
to the head if it has drifted far enough from it ("too old" check using a
freed-page clock).

## Flushing

Dirty pages are written back by:

- **LRU flushes** — to produce clean, evictable blocks at the LRU tail,
- **flush-list flushes** — to advance the oldest modification LSN so that a
  checkpoint can be taken and redo log space reused,
- **single page flushes** when a user thread cannot find a free block.

Before writing a page the flusher must make sure the redo log is flushed up to
the page's newest modification LSN (WAL). Then it stamps the LSN and checksums
into the FIL header/trailer.

## The doublewrite buffer

A 16 KiB page write is not atomic on most storage; a crash can leave a *torn*
page that redo cannot fix (redo records are physical *deltas*). InnoDB therefore
first writes batches of pages sequentially to the **doublewrite buffer** — two
extents reserved in the system tablespace — fsyncs that, and only then writes
pages to their real locations. On recovery, a torn page is restored from its
doublewrite copy.

## Read-ahead

Linear read-ahead (`buf_read_ahead_linear`) reads the next area of pages in the
background when nearly every page of the current one was accessed in order. The area
is up to 64 pages (an extent), aligned. The next area follows the page's FIL_PAGE_NEXT
or FIL_PAGE_PREV link. The prefetched pages enter the LRU list at the midpoint, so a
scan does not push the working set out. 1.0.6 had removed random read-ahead, and
this engine does not have it either.
