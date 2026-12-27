# The buffer pool and LRU

The chapter [The buffer pool](../buffer-pool.html) shows this in motion.

The **buffer pool** is a fixed-size cache of page frames in memory. Every access
to a database page goes through it. (One of the pools of this engine can
[change its size](../resize.html) while it runs.)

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

## Eviction policies

The rule that chooses the page to evict is the *eviction policy*. InnoDB uses the
midpoint LRU above. This engine has a second one, and the two can be swapped.

| Policy | A page that is used | The page that goes | Weakness |
|---|---|---|---|
| FIFO | nothing happens | the one that came in first | ignores use altogether |
| Plain LRU | moves to the head of the list | the one unused for longest | a scan replaces everything; the list needs a lock |
| Midpoint LRU | moves only if "too old" | the tail of the old sublist | resists scans only with `lru_block_access_recency` set |
| Clock | its mark is cleared | the first one the hand finds marked | only approximates recency |

FIFO and plain LRU are here for comparison; the engine does not ship them.

A **clock** keeps no order. A hand sweeps over the frames. It marks each unmarked
page and goes on, and any access clears the mark again. A page the hand finds still
marked has not been used for a whole turn, so it is evicted. An access costs no lock
beyond the page latch it takes anyway.

This engine's clock also imitates the midpoint. A page read from disk is flagged
*old* as long as old pages are under their share of the pool, and the hand takes an
old page without a second turn. The flag is cleared by the same rule that moves a
page to the head of the LRU list, so `lru_old_blocks_pct` and
`lru_block_access_recency` apply to both policies.

Which one is better? Measured in the same hash-table pool of 4096 pages:

- **LRU keeps slightly better pages**: 79.9 % against 79.3 % of accesses served from
  memory on skewed (Zipfian) accesses to four times as much data. With scans mixed in
  and a recency of 1 s it is 72.0 % against 66.7 %. With the default of 0 both get
  63.6 %.
- **The clock copes better with many threads that miss**: 0.59 against 0.36 million
  accesses per second at 32 threads. Up to 16 threads they are about equal, and hits
  cost the same.
- **Neither helps with a loop** slightly larger than the pool. Both evict each page
  just before it is needed again, and the hit rate is 0.

In whole-engine YCSB runs the choice made no real difference. The full tables are in
the [results log](../performance/log.md).

The clock is the default for the vmcache pool and LRU for the others.
`BufPoolConfig::eviction`, or `INNODB_POOL_EVICTION=lru|clock` in the environment,
selects one explicitly. How to add another is described in
[Buffer pool redesign](../architecture/buf-design.md#a-pool-is-put-together-from-parts).

`lru_old_blocks_pct` and `lru_block_access_recency` can be changed while the engine
runs, and they count at once. An LRU list is divided again right away. A clock has no
list, so there a new share counts for the pages that are read from then on.

Both policies end their search with enough clean pages or with a full batch of 64 dirty
ones, whichever comes first. The operation then writes the batch and evicts it. If it
can't be written, the search goes on past any number of dirty pages, so that pages can
still be read. The chapter [Making room](../victims.html) shows why.

## Flushing

Dirty pages are written back by:

- **LRU flushes** — to produce clean, evictable blocks at the LRU tail,
- **flush-list flushes** — to advance the oldest modification LSN so that a
  checkpoint can be taken and redo log space reused,
- **single page flushes** when a user thread cannot find a free block.

A background task looks once a second whether more than `max_dirty_pages_pct` percent of
the pool are dirty, and then writes the oldest pages from the flush list. A smaller value
makes recovery shorter, and a larger one saves writes of pages that change again and
again. It can be changed at any time, too. The status variable `buffer_pool_dirty_pages`
shows how many there are.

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

`read_ahead` (or `INNODB_READ_AHEAD`, which is stronger) chooses how the pages of a scan
are read before it needs them: `off`, `linear` (the default) or `tree`. It holds for the
whole pool and is set before the start. The two ways never run together.
[Reading ahead](../read-ahead.html) shows both.

**`linear`** (`buf_read_ahead_linear`, `src/buf/pool/rea.rs`) is that of 1.0.6. It reads
the next area of pages in the background when nearly every page of the current one was
accessed in order: at most 8 of them may be missing or out of order. The area is up to 64
pages (an extent), aligned. The next area follows the page's `FIL_PAGE_NEXT` or
`FIL_PAGE_PREV` link. It never starts for a table whose leaves aren't in order in the file.

**`tree`** takes the page numbers from the level above the leaves (`src/row/row0rea.rs`
and `src/btr/btr0rea.rs`):

- It begins at the third leaf that a cursor has moved to in the same direction, if this
  leaf isn't in the pool. So point reads and short scans request nothing.
- The first request is for 8 leaves. When half of a request is used, the next one asks for
  up to twice as many, at most 256 pages or 1/16 of the pool, whichever is less. A scan
  has one task at a time, and the next one goes on where the last one ended, but never
  behind the scan. If a task finds all its leaves in the pool, the scan goes on without
  one until it misses a leaf, and begins with 8 again.
- A background task searches from the root to level 1 with a key of the current leaf,
  copies the page numbers, releases the page and starts the reads. At the end of a page of
  level 1 it releases it and goes on with the neighbour. The scan never latches the
  parent. Latches are taken from top to bottom, and a split can hold the parent while it
  waits for the leaf of the scan.
- The numbers are only hints. The scan follows the links and latches of the leaves as
  without read-ahead, so a wrong number costs a read, and a missing one means that the
  scan reads the leaf itself. An error of the background read is nothing to the scan.
- It works in both directions, with and without row locks, for the clustered index and
  for the leaves of a secondary index. The lookups from a secondary index into the
  clustered one, long columns in pages of their own, purge and the building of an index
  don't use it.

With both ways, a background task makes room if no frame is free. It evicts pages, and
writes changed ones first. Everybody else goes first: the task leaves the frames free that
the flusher keeps free, and gives up if nothing can be evicted at once, if somebody waits
for a frame, or while more than half of the pool is being read. Pages that were
read ahead and not used yet don't evict others once they are a quarter of the pool. After
a task of `tree` that stopped early, the scan asks again once it has used what was read,
but at the earliest four leaves after the last request.

With both ways, the pages enter the LRU list at the midpoint. `BufPoolStats` counts the
pages that read-ahead has begun to read (`read_ahead_pages`) and those that were evicted
without having been used (`read_ahead_evicted`). 1.0.6 had removed random read-ahead, and
this engine does not have it either.
