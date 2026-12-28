# The first insert of a transaction without waiting

Status: **implemented**, part of [#901](https://github.com/inno-rs/inno-rs/issues/901). It continues
[an insert without waiting](insert-without-waiting.md), and uses its two halves: the first one decides
and may return `None`, the second one changes pages and never waits.

> **Note of 2026-12-28:** The numbers of 1.0.6 in this document are from a build without its atomics, so they don't show how fast it really is. See [the results log](../../book/reference/performance/log.md#2026-12-28--106-was-measured-without-its-atomics-901).

## Why

With one row per transaction, which is what autocommit does, every insert is a first one. In the ordinary way, it takes 30,782
of the 54,016 instructions of such a transaction, and 1.0.6 needs 30,900 for all of it. The start of the transaction isn't the reason. A
first insert has no undo log yet, so it goes the whole ordinary way.

What it needs in addition is little: an id, the IX lock on the table, and an undo log. The undo log nearly
always comes from a segment that an earlier transaction has left in the cache of the rollback segment. That is one
page, and it only needs a new header.

## The first half: decide

The new steps are in bold. All others are those of the insert without waiting.

| | Step | What a later `None` leaves behind |
|---|---|---|
| 1 | Take the turn of the transaction. Check that the transaction goes on, that changes are allowed, and that no shutdown has begun | nothing |
| 2 | Check the table, the NOT NULL columns, and the delay that purge asks for | nothing |
| 3 | Build the index entry, still without the id, and check that no value is stored outside the page | nothing |
| 4 | Reserve room in the log files and in the log buffer | nothing |
| 5 | **Give the transaction its id and its rollback segment, if it has none**, and set the id in the entry | **the id** |
| 6 | **Take the IX lock, if it is free**, and compare the definition of the table | **the lock** |
| 7 | Go down the tree, latch the leaf exclusively, and check the key, the room and the locks | nothing more |
| 8 | **Take the undo logs of the transaction, the rollback segment, and the header page of the first cached undo segment, latched exclusively** | nothing more |

**All checks come before the id (1 to 4).** An id is an entry in the list of active transactions, and it can't be taken
back. So every check that the ordinary way makes before it gives out an id comes first here as well: a read-only
transaction or one that reads the past, the levels of `force_recovery`, a dictionary transaction that waits for its rollback, a
shutdown, a transaction that has ended, has been handed over or has to be rolled back, and a row whose values are too large.
The error itself always comes from the ordinary way. A failed log isn't among these checks, because the ordinary way
doesn't look at it before it gives out an id either. In both ways, the commit then returns the error.

**The id (5).** `Trx::new_id` doesn't wait, and stays as it is, with one acquisition of the mutex of the transaction system. Now and
then, the highest id has to be written to disk. Then the result is `None`, and the ordinary way does the write, at the latest
before it uses an id that the file doesn't cover yet.

**The IX lock (6).** `lock_table` puts a request in the queue if there is a conflict. The short way needs a variant that grants the
lock at once or does nothing. It counts the requests that wait, too, so it doesn't overtake anybody.

**The undo segment (8).** The result is `None` if

- no segment is cached, because creating one can need new pages,
- its page isn't in memory, or somebody has latched it,
- or the transaction changes the dictionary or supports XA, which need more than the plain header.

The undo record always fits behind the new header. It has only the key of the row, and the whole row takes at most half a
page (step 3).

If the transaction already has an undo log for inserts, step 8 is that of the insert without waiting.

## The order of the latches

The order is: the leaf, the undo logs of the transaction, the mutex of the rollback segment, the header page of the undo
segment. The ordinary way takes them in the same order, because it writes the undo record while it holds the leaf.

The other order would be possible, with the leaf last. The short way can't deadlock in any order, because it only tries. But
then it would hold the mutex of the rollback segment during the whole way down the tree. Every other transaction of this
rollback segment would have to wait meanwhile, or would lose its own short way.

## What a `None` leaves behind

No page has changed, and nothing stays reserved or latched. But the transaction may have two things that it didn't have before: its
id with a rollback segment, and the IX lock. The ordinary way, which follows at once, needs both first of all, and
finds them there. Taking them back would only be extra work.

A transaction can now have an id without any change, if the ordinary way fails afterwards. That is nothing new, since a read
with locks does the same. Its commit writes nothing, has no commit LSN, and leaves the list of active transactions.

## The second half: change

| | Step | If it fails |
|---|---|---|
| 9 | Write the new header. Then the segment moves from the cached ones to the transaction, which can't fail. Write the undo record | Only if the page is damaged. The engine stops |
| 10 | Insert the row on the leaf, and commit all of it in one mini-transaction | `Some(error)`, and the statement is rolled back in the ordinary way. The transaction keeps its undo log, which is empty then |

If the header can't be written, the segment is still among the cached ones. So it is never in both places or in neither.

The records of the older log stay on the page behind the new one, as in the ordinary way. The header says where the log
ends, so nobody reads them.

The room in the log buffer now has to hold the log record of the header as well.

## After a crash

The header, the undo record and the row are in the same group of the log. So there is no state between them. An undo record without
its row is left only by an error between the two.

| What is in the log | What recovery finds |
|---|---|
| nothing of it | The segment is cached, as the last transaction left it |
| the header and the undo record, but not the row | An active transaction with one undo record. It is rolled back, and finds no row |
| the group, but no commit | The insert is rolled back |

## Gain

Measured with `ib_perf1`, with one thread, one row per transaction and a pool of 512 MB. The time is that of whole
transactions, from the begin to the commit. All threads of the program ran on one core, the files were in memory, and the commit
didn't write the log (`flush_log_at_trx_commit=0`). It is the median of 13 runs with 100,000 transactions each.

| Time of a transaction | before | now | 1.0.6 | now against 1.0.6 |
|---|---|---|---|---|
| that inserts one row | 38.8 µs | 27.9 µs | 5.1 µs | 5.4 times |
| that copies one row into another table | 63.6 µs | 51.0 µs | 6.4 µs | 8.0 times |

The instructions, counted with callgrind, show the same gain but a much smaller distance from 1.0.6. Callgrind doesn't count the
kernel, for example when one thread wakes another, and says nothing about cache misses.

| Instructions of a transaction | before | now | 1.0.6 | now against 1.0.6 |
|---|---|---|---|---|
| that inserts one row | 54,016 | 43,388 | 30,900 | 1.40 times |
| that copies one row into another table | 87,348 | 75,944 | 36,368 | 2.09 times |

In batches of 10,000 rows nothing changes, because only one insert in 10,000 is a first one.

## How it is tested

- Each check before the id fails alone. The transaction then still has no id, and the ordinary way returns the error.
- Each later condition fails alone. The pages, the cached segments and the queue of locks are unchanged, and the ordinary insert
  succeeds afterwards.
- A transaction that only got its id and perhaps the lock commits: no commit LSN, no entry in the list of active transactions,
  no lock, and no growth of the log.
- Both ways write the same table and undo pages, byte by byte, also if shorter logs are written over longer ones.
- The planted error between the undo record and the row, in a first insert, and a crash at the same place.
- Shuttle: first inserts of several transactions beside commits that give their segments back. The planted mistake is
  a segment that stays among the cached ones, so that two transactions get it. And first inserts beside a transaction
  that locks the whole table.
