# A search without waiting

Status: **in use** for every search by a key, in any index, with or without a lock, from Rust and from C (step 3 of
[#901](https://github.com/inno-rs/inno-rs/issues/901)), for a move to a row that was read ahead, and for reading
more rows ahead. It began with one row by its whole primary key, and the measurements below are from that time.

Since the [synchronous core](synchronous-core.md), the ordinary way makes the same attempt (`search_low`), and waits only
between two of them. What this document says about futures in the ordinary way is how it was before.

## Why

With one thread, about a third of the time that this engine needs more than 1.0.6 is the machinery
for waiting. A search that finds all its pages in memory never waits, but it still goes through
about a dozen futures, one inside the other, from the C call to the latch of the page. Each of them
keeps its state in memory instead of in registers.

## The idea

An ordinary function goes from the root to the leaf and takes each latch only if it is free. If
every latch is free, it returns the row. If one isn't, or if a page isn't in memory, it gives back
what it holds, and the search starts again in the ordinary, asynchronous way.

- `Cursor::try_moveto` checks what `search` checks, and calls `row_try_search`.
- `row_try_search` (`row0sel.rs`) uses a mini-transaction that only reads, and `btr_cur_try_search`.
- `btr_cur_try_search` (`btr0cur.rs`) is the way down the tree.
- `Cursor::try_read_row` copies the columns of a row that the search has cached.
- `Cursor::try_move` goes on to a row that the scan has read ahead. In a long scan, that is 14 of
  15 moves. It checks the same as the ordinary way, but decides everything before it changes the cursor. If the
  rows aren't valid any more, the transaction isn't ready, the table was truncated or its index dropped, or
  a shutdown has begun, it returns `None`.
  As long as two numbers stay the same, one of the transaction and one of the engine, it doesn't check
  again (`trx0changes.rs`).
  For the 15th move, when no more rows wait, it calls `row_try_search`, which goes on from the row of the cursor
  and reads the next ones ahead. If that finds no row, it puts back the row and the position, and the ordinary way
  takes over.
  A cursor that locks its rows never reads ahead. So it moves on this way also after a change of its own.

The async functions of the Rust API try these first, and go the ordinary way if they return `None`. The C
calls use the same async functions: they poll one once outside of the runtime (`poll_at_once`), which is enough
if it has nothing to wait for. If it has, it stops there before it takes anything, and the C call enters
the runtime and polls it again.

**`None` always means that nothing has happened**: the cursor is where it was, and no latch is held. So
the ordinary way can always take over, and it is the only one that has to know the rare cases. The
short way returns `None` for all of them: a lock can't be had at once, there is no read view yet, the row has to
be built from the undo log, there is no row with this key and the caller wants the next one, a value is
stored outside the page, the index isn't usable, or there is an error of any kind.
The only exception is an index that was dropped, or a table that was truncated, during the search. The cursor
isn't where it was then, so the short way returns this error itself. The ordinary way would miss a row, or find
none, and that looks like the end of a scan.

Only the new search key stays in the cursor. That does no harm, because `moveto_waiting` sets it again.
A move has no key and empties it, as `move_waiting` does.
A caller of `try_moveto` that stops after `None` has to know it.

## The algorithm exists once

What a search does *with* a page is in `Walk`, which has no `await`: check the page, find the record,
go right after a split, or find the page below. Both ways use it. They only differ in how they latch.
The same goes for the row: `row_on_leaf` decides whether the record on the leaf is the answer, for
the short way and for the shortcut that `search_mtr` always had for unique keys.

One thing differs: the short way searches with `PAGE_CUR_LE`, and the shortcut in `search_mtr` with
`PAGE_CUR_GE`, as 1.0.6 does. If a node pointer has just the key that is searched, `PAGE_CUR_GE` goes to the
leaf on its left, and ends behind the last row there. So the first row of nearly every leaf would be
found only in the ordinary way. With `PAGE_CUR_LE`, the search comes straight to the row if it exists. If
it doesn't, an exact search knows that, and any other one goes the ordinary way.

## With a lock on the row

A search with the lock mode S or X goes the same way, for example before an update or a delete. It reads
the newest version of the row and needs no read view. While it still has the leaf latched, it locks the row
with `LockSys::try_lock_rec`. That is the last step, and the only one that changes anything, so that `None`
never leaves a lock behind, or a request for one. The ordinary way takes over if

- another transaction has a lock on the row that conflicts, or waits for one,
- the transaction that has changed the row last is still active. Then it has a lock that isn't in the lock
  table yet, and the ordinary way writes it there first. This is also so for the transaction's own changes.
- the row is marked as deleted. Then the ordinary way may have to lock the gap before it, too.
- the transaction doesn't have the lock on the table that goes with the row lock. `ib_cursor_set_lock_mode`
  and `ib_cursor_lock` take it, so that a search normally finds it.

Because nobody can change a record without the exclusive latch of its page, what the short way has seen
is still so when it takes the lock. It takes the turn of the transaction, like each statement that can
lock rows.

There is one difference. If the row is the first of its leaf, the ordinary way passes the end of the leaf on
the left (see above), and locks the gap there. (1.0.6 does that only at READ COMMITTED.) The short way doesn't. A search for one row
by its whole key doesn't need that gap: for any other row of a leaf, the ordinary way leaves it free, too.

## One try, and no loop

The first idea was a loop: wait for the one page or latch that was missing, hold nothing meanwhile,
start again from the root, and take the ordinary way after a few failures. Now the search goes the
ordinary way after the first failure, for three reasons:

- The ordinary way waits for just the same page. It walks down through pages that are in memory, and
  that costs little compared with a read or a wait.
- It holds the page above while it waits, so nobody can take away what it has waited for. A loop would
  have to handle a page that is evicted again before the next try.
- It takes its place in the queue of the latch, so no rule against starving is needed.

A loop would help if searches often failed at a latch that is free again at once. In YCSB A with 32
threads, one search in five does fail at the latch of its leaf, because others are changing the same hot
leaves. This workload has become faster all the same, so it stays at one try for now.

## Details

**The latch of the index** is taken shared, as in the ordinary way, and kept until the short way
is finished. It is Tokio's `RwLock`, whose `try_read` fails as soon as a writer waits.

**Fairness.** The word of a page has a bit that says that a writer waits and may not be passed any more, and
`try_lock_s` fails while it is set. The short way keeps to that like any other reader.

**Order of latches.** The short way keeps the shared latches of all its pages until it is finished.
These are as many as the tree has levels, plus one for each step to the right after a split. A
function that never waits can't be part of a deadlock. The debug checks of recursive latches still
see its guards, because they are the usual ones. A writer that needs a page near the root waits a
little longer than for the ordinary way, which gives the page above back earlier.

**Counters and read-ahead.** A try that fails leaves no trace in the pool. Otherwise, its pages would
be counted twice, because the ordinary way passes them again. So the pool has a new function
`try_read`, which latches a page and does nothing else. When the search has its answer and can't fail
any more, it calls `used` for each page that it still holds. That counts the request, marks the page
as used and starts the linear read-ahead at its first use, like `get`. This is the reason why the
latches are kept.

**Damaged pages.** Any error becomes `None`, and the ordinary way finds it again and handles it. With
`force_recovery` at a level that passes over damaged records, the short way isn't used.

**A shutdown** waits for reads that run (`begin_read`), and the short way is counted as one.

**Giving way to other tasks.** An async function that never waits would keep its thread. The ordinary way
uses up some of Tokio's budget with each latch of an index. The short way doesn't, so `moveto` takes one
unit itself. C calls have no budget.

**The stack.** `block_on` moves a call to a new stack if there is little left. A C call only tries the
short way if there is enough.

## How it is tested

- The tests of the API go through the short way by themselves, whenever a row is in memory.
- New tests hold a latch of a page on the way, the latch of the index and a page that isn't in memory, and
  check that the short way returns `None`, leaves the cursor alone, and that the ordinary way finds the row.
- Both ways are compared with each other on random keys, with rows that are missing or deleted.
- The pages of a try that fails aren't counted, and those of one that succeeds are counted like in the
  ordinary way.
- With a lock, both ways leave the same locks behind, at each isolation level, except for that gap. Whatever is in the way of
  a lock, the short way leaves neither a lock nor a request.
- A cursor that has locked a row in the short way and goes on with `next` leaves nobody a gap between the two
  rows, also at the end of a leaf.
- Shuttle: updates of rows that were locked in the short way, beside splits, merges and other locks. No
  update gets lost.
- Shuttle: searches in the short way beside splits. A planted mistake gives back the page above too early.

## What was measured

**Instructions** for one search with `read_row`, by its whole key, with everything in memory and one
thread (callgrind, a table with 20,000 small rows; the difference of two runs with 20,000 and 60,000 searches):

| From | Match mode | before | after | |
|---|---|---:|---:|---:|
| C | closest | 17,875 | 10,423 | -42 % |
| C | exact | 16,273 | 9,635 | -41 % |
| Rust | closest | 16,765 | 10,190 | -39 % |
| Rust | exact | 15,140 | 9,386 | -38 % |

The hash index over the pages that are read most, with which 1.0.6 finds a row without going down the tree, was left out
of the port on purpose, so that part of the difference to 1.0.6 remains.

**Time**, on a quiet machine, in memory (`/dev/shm`), with 200,000 rows. The values are the medians of only two
rounds, which differed by at most 4 %. One search with `read_row` from C, with one thread:

| Match mode | before | after | 1.0.6 without its hash index | 1.0.6 with it |
|---|---:|---:|---:|---:|
| closest | 6.64 µs | 3.33 µs | 2.36 µs | 1.07 µs |
| exact | 6.08 µs | 3.11 µs | 2.23 µs | 0.79 µs |

> **Note of 2026-12-28:** 1.0.6 was built without its atomics when these numbers were taken, so it is faster than they say. See [the results log](../../book/reference/performance/log.md#2026-12-28--106-was-measured-without-its-atomics-901).

YCSB with rows of about 1 KB and a pool of 1 GB, in operations per second:

| Workload | Threads | before | after | |
|---|---:|---:|---:|---:|
| C | 1 | 64,800 | 92,200 | +42 % |
| C | 32 | 580,700 | 715,500 | +23 % |
| A | 1 | 17,200 | 19,700 | +15 % |
| A | 32 | 76,100 | 83,100 | +9 % |

**How the first try ends** in YCSB with 32 threads, in % of all searches (one run each, counted by a temporary patch).
The latch of the index was never the reason.

| Workload | Pool | found | leaf not in memory | latch of the leaf | row needs the ordinary way |
|---|---|---:|---:|---:|---:|
| C | 1 GB | 99.48 | 0.51 | 0.003 | 0 |
| A | 1 GB | 75.23 | 4.09 | 20.12 | 0.56 |
| C | 64 MB | 84.96 | 14.94 | 0.09 | 0 |
| A | 64 MB | 66.22 | 16.15 | 16.97 | 0.63 |

Pages above the leaves are the reason in less than 0.03 % of the searches. The pages that aren't in memory with 1 GB are
those of the start, when the pool is still empty.

## One shared line less can make the next one worse

A search that waits for nobody still writes to cache lines that other threads write to as well: reference counts,
counters, latches and the words of pages. Only one processor can have such a line at a time. #890 took them away one
after the other. After the first five steps, which took away the shared reference counts and counters of a read, YCSB C
was faster with up to 16 threads and only half as fast with 32 (in memory, 200,000 rows, medians of two to four runs):

| Threads | before | after five steps | | Processors busy, before | after |
|---:|---:|---:|---:|---:|---:|
| 1 | 83,100 | 93,700 | +13 % | 1 | 1 |
| 8 | 574,100 | 800,200 | +39 % | 7.7 | 7.8 |
| 16 | 813,000 | 1,047,000 | +29 % | 15.6 | 13.2 |
| 32 | 937,900 | 460,900 | -51 % | 22.8 | 12.3 |

Most of the threads were asleep, and everything points to the latch of the index. Each search took it, and that locked two
mutexes which all threads share: the one of the map of all latches, and the one that Tokio's `RwLock` locks at each
release. Until then, the other lines had probably kept the threads apart. Without them, more threads met at these mutexes,
went to sleep, and had to be woken one after the other.

A trial program without these five steps showed the same. It could leave out each kind of shared line. With only the
latch of the index left, it reached 600,000 operations per second with 12.6 processors busy, and without any of these
lines 3,595,000 with 31.9. It left out the latch as a whole, so it doesn't tell which of the two mutexes cost more. That is
why the latch uses neither of them now.

With the new latch, 32 threads read 2,157,000 rows per second and 64 threads 2,934,000, where it had been 934,000 and
403,000 before the first step. The results log has all numbers.

Three rules follow from this:

- A step that takes away a shared line is measured with 1, 8, 16, 32 and 64 threads, and with keys that are read equally
  often as well as with some that are read much more. It must not be slower anywhere. Fewer instructions or fewer atomic
  operations in one thread don't show it.
- The processor time belongs to the result. If fewer processors are busy than there are threads, the threads sleep, and
  the cause is a lock and not a cache line.
- What each search does must not lock a mutex that others lock as well, however short it is held. A latch that nobody wants
  exclusively is one atomic operation to take and one to release.
