# The buffer pool and LRU

The chapter [The buffer pool](../buffer-pool.html) explains the idea. This page has the
settings and the exact rules, and [buf](../architecture/buf.md) is about the code.

## Blocks, frames and the page hash

Each slot in the pool is a **block**: a page-sized, page-aligned **frame** plus
control information — the page id it currently holds, its state, a *pin*
count (`buf_fix_count` in 1.0.6), whether it is being read or written, a read/write latch, the oldest and newest modification
LSNs, and list links. How `(space, page_no)` leads to the block is the matter of the
[three pools](../architecture/buf-design.md). 1.0.6 has a hash table for it.

## The memory of the frames

The hash pool and the array pool take all their frames at the start and fill them with zeros. So a pool needs its full size
in memory from then on, even if the data is small. On Linux, a pool of 2 MB or more asks the system for **huge pages**
(`madvise` with `MADV_HUGEPAGE`). One of them covers 2 MB instead of 4 KB. The system has 512 times fewer pieces to hand out, and
the processor finds more addresses without walking through the page tables.

Medians of five starts with about 260 MB of data, all files in memory, on a Threadripper 3970X that had other work at the same time:

|Pool|Start with small pages|Start with huge pages|Memory in use, both|
|---:|---:|---:|---:|
| 32 MB | 43 ms | 16 ms | 41 MB |
| 128 MB | 145 ms | 31 ms | 138 MB |
| 1 GB | 1 079 ms | 179 ms | 1 041 MB |
| 8 GB | 8 742 ms | 1 298 ms | 8 268 MB |

- **A start can take long.** One of the five starts with 8 GB took 11.3 s, and the system gave 8 180 of 8 192 MB in huge pages. Most likely it first had to
  move other memory to make free pieces of 2 MB. This can happen on a machine that has run for a long time.
- **Without huge pages** the pool works as before, in small pages and without an error. That is so if the kernel has none, if none are
  free, or if they are switched off (`never` in `/sys/kernel/mm/transparent_hugepage/enabled`). Other systems than Linux aren't asked.
- **There is no setting** in the engine, because huge pages don't take more memory here, and the system has a switch of its own, for
  all programs or for a single one (`prctl` with `PR_SET_THP_DISABLE`).
- **The work itself** hardly changes. Of eight rounds on a quiet machine, a join of two tables with one thread was faster in all, by 8.2 % (6.5 to 9.1 %).
  Single reads gained 2 to 3 % with 1, 8 and 32 threads, and inserts and copies changed by at most 1.5 % in either direction. So small differences
  can also come from [the place of the code](../performance/log.md#2026-12-31--how-exact-a-comparison-of-two-programs-is-901). With 8 and 32 threads, the
  join was over too soon to be measured well.
- **vmcache** keeps small pages, because it gives back single pages of 16 KB.
- **InnoDB 1.0.6** has no huge pages by default, and its process had none in our measurements. It doesn't fill its pool at the start: with 1 GB, it
  started in 0.46 s (two starts) and had 119 MB in use then. It takes the rest of the memory as pages come in.

## Pins and latches

A **pin** (a *buffer fix* in the code of 1.0.6) keeps the page in its frame, and a **page latch** (S or X) protects its
contents. The chapter explains [why these are two things](../buffer-pool.html).

In 1.0.6, `buf_page_get` does both, and the mini-transaction gives both back when it commits.
Here a [guard](../architecture/buf.md#the-guards) has the latch, and a latch alone keeps the
page in the pool. Only a task that waits for a latch pins the frame.

## Lists

- **Free list** — blocks holding no page.
- **LRU list** — blocks holding pages, in approximate recency order.
- **Flush list** — changed pages (*dirty* in the code), ordered by *oldest modification LSN*. The tail of
  this list determines how far a checkpoint can advance.

## Midpoint insertion LRU

The LRU list has a *young* and an *old* part, so that a scan
[doesn't push everything out](../buffer-pool.html). The old part is 3/8 of the list, or what
`lru_old_blocks_pct` says. Newly read pages enter at the **midpoint**, the head of the old
part, and pages leave from the tail. The list is split only when it has at least 512 pages.

When a page moves to the young head depends on `lru_block_access_recency`:

- Above 0, a page in the old part moves only when it is accessed again at least that many
  milliseconds after its first access.
- The default is 0, as in 1.0.6. Once the pool is evicting, a newly read page moves up on its
  first access, so a large scan can still push the working set out.

A page in the young part is only moved to the head if it has drifted far enough from it
("too old" check using a freed-page clock).

## Eviction policies

The rule that chooses the page to evict is the *eviction policy*. The engine has the
midpoint LRU of 1.0.6 and a **clock**, and the two can be swapped. The
chapter [Making room](../victims.html) shows how the clock works and how both look for a
page, and [LRU or clock?](../bench-eviction.html) has the measurements.

In the code of the clock, the mark is the other way round than the lamp in that chapter:
the hand marks a page that has no mark and goes on, and any access takes the mark away. A
page that the hand finds still marked is evicted.

This engine's clock also imitates the midpoint. A page read from disk is flagged
*old* as long as old pages are under their share of the pool, and the hand takes an
old page without a second turn. The flag is cleared by the same rule that moves a
page to the head of the LRU list, so `lru_old_blocks_pct` and
`lru_block_access_recency` apply to both policies.

The clock is the default for the vmcache pool and LRU for the others.
`BufPoolConfig::eviction`, or `INNODB_POOL_EVICTION=lru|clock` in the environment,
selects one explicitly. [The three pools](../architecture/buf-design.md#a-pool-is-put-together-from-parts) says how
to add another.

`lru_old_blocks_pct` and `lru_block_access_recency` can be changed while the engine
runs, and they count at once. An LRU list is divided again right away. A clock has no
list, so there a new share counts for the pages that are read from then on.

Both policies end their search with enough clean pages or with a full batch of 64 changed
ones, whichever comes first. The operation then writes the batch and evicts it. If it
can't be written, the search goes on past any number of changed pages, so that pages can
still be read. The chapter [Making room](../victims.html) shows why.

A step that holds latches must not wait for a write. If it needs a frame for a new page and
none is free, it looks at 64 pages at most and evicts unchanged ones that nobody uses. If there
is none among them, it gives back its latches, waits for a free frame and begins again.

A split can need several new pages. It gets the frames for all of them or none: if there are too few,
it gives back those that it has, and waits until the pool has reserved the whole number for its next
try. These waits are served in the order in which they began. While the pool can't evict anything for
the one whose turn it is, it lets others have the frames that it has collected. A page that somebody
else wants to read needs one, and that reader may have to go on before anything can be evicted. A
change that needs more frames than the pool has fails with `OutOfMemory` before it has changed
anything.

## Flushing

Changed pages are written back by:

- **LRU flushes** — to produce clean, evictable blocks at the LRU tail,
- **flush-list flushes** — to advance the oldest modification LSN so that a
  checkpoint can be taken and redo log space reused,
- whoever **finds no free frame**, and then writes a batch as described above. (1.0.6 writes a
  single page.)
- an eviction that found enough unchanged pages, but has **passed changed ones** that nobody uses.
  They are written in the background, at most 64 at once, if another eviction passed them before
  and half the pool was evicted since.

A background task looks once a second whether more than `max_dirty_pages_pct` percent of
the pool have changes, and then writes the oldest pages from the flush list, one batch after
the other without a sleep, until there are few enough. A smaller value
makes recovery shorter, and a larger one saves writes of pages that change again and
again. It can be changed at any time, too. The status variable `buffer_pool_dirty_pages`
shows how many there are.

Before writing a page the flusher must make sure the redo log is flushed up to
the page's newest modification LSN (WAL). Then it stamps the LSN and checksums
into the FIL header/trailer.

## The doublewrite buffer

Pages are written twice, first to two extents that are reserved in the system tablespace,
and then to their real places, so that a [torn page](../recovery.html) can be repaired.
[To the disk and back](../file-io.html#batch) shows the order of the writes and syncs. A batch
has up to 64 pages, or up to 128 if the log needs room. After a crash, [recovery](recovery.md#2-doublewrite-restoration) puts
the copies of torn pages back.

## Read-ahead

`read_ahead` (or `INNODB_READ_AHEAD`, which is stronger) chooses how the pages of a scan
are read before it needs them: `off`, `linear` or `tree` (the default). It holds for the
whole pool and is set before the start. `tree` includes what `linear` does.
[Reading ahead](../read-ahead.html) shows both ways. `tree` is the default because scans
of a table from the disk were faster with it in every measured case, most of all if the
leaves aren't in order in the file. The price is that a scan of about 5 leaves reads up to
0.13 MB more.

**`linear`** (`buf_read_ahead_linear`, `src/buf/pool/rea.rs`) is that of 1.0.6. It reads
the next area of pages in the background when nearly every page of the current one was
accessed in order: at most 8 of them may be missing or out of order. The area is up to 64
pages (an extent), aligned. The next area follows the page's `FIL_PAGE_NEXT` or
`FIL_PAGE_PREV` link. It never starts for a table whose leaves aren't in order in the file.

**`tree`** does the same, and for scans it also takes page numbers from the level above the
leaves (`src/row/row0rea.rs` and `src/btr/btr0rea.rs`):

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
  for the leaves of a secondary index, but not if the scan returns whole rows: then it
  does hundreds of searches in the table for each leaf, and these would push out what was
  read ahead. The creation of an index uses it to read the table.
  Long columns in pages of their own and purge don't use it.
- If a scan of a secondary index looks up the rows in the table, it reads the leaves of the
  table ahead instead. It begins after four lookups in leaves that nobody had used before
  the scan. A task gets a copy of the index leaf, searches for the keys of the next
  entries down to level 1 of the table, one page at a time, and starts the reads. The
  first task is for 8 entries, and the next ones for up to twice as many, but only for
  those of the same index leaf. If the pages for 64 entries in a row are in the pool, the
  scan goes on without tasks until it has missed some again.
- For everybody else there is the linear part. It works for every access to an index page,
  so it helps lookups and purge if they go through the leaves in the order of the file.
  Without it, searches by rising key were less than half as fast as with `linear`. It also
  runs in scans, but starts few reads there, because the tasks are further ahead. No page
  is read twice, because both leave out the pages that are in the pool or being read.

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

## Pages of a scan

With `scan_pages` (or `INNODB_SCAN_PAGES`; `own` by default, and only with `tree`), a scan
that reads from the disk has a budget: all such scans share 1/8 of the pool,
and each has 16 to 512 pages. Once it is used
up, the scan gives back its own oldest page for each new one, and not one of the others.
Everybody can still use these pages. With `own`, such a page leaves the pool. With `counted`,
it stays if it was used more often than the one that would be evicted next. With `off`, no scan
has a budget.

Beside one scan of a table of eight times the pool, one thread found 15,170 rows per second by
their keys with `own`, and 2,900 with `off` (pool of 1 GB). The scan was as fast as before.

The budget is only for the leaves that a scan goes through in order, not for the pages of
the table that a secondary index leads to. A scan that looks up whole rows there comes
back to the same pages many times, so it uses the pool like everybody else. But if the
table is larger than the pool and others use the pool, too, its use of a leaf of the table
doesn't make that leaf young. So the pages of the others stay. Beside such a scan, 68 % of
the lookups took less than 35 µs, and only 5 % without this rule (pool of 64 MB, table of
eight times that). With `off` there is no such rule.

Indexes that fit in the pool, short scans and scans in
a pool with free frames have none. The code
is in `src/buf/pool/scan.rs`, and the design in section 3.7b of `docs/design/buffer-pool.md`.
