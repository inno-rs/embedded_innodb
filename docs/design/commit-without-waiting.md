# A commit without waiting

Status: **built**, first for transactions that have only inserted, and then also for updates and deletes. It is part of [#901](https://github.com/inno-rs/inno-rs/issues/901). It is
`Trx::try_commit` in `src/trx/trx0trx.rs`, and `src/api/api0trx.rs` writes the log after it. It continues
[an insert without waiting](insert-without-waiting.md), and uses its two halves: the first one decides
and may return `None`, and the second one changes pages and never waits.

## Why

A transaction that inserts one row needed about 11,500 instructions for its commit, as many as in 1.0.6 (11,300). But 1.0.6 spends 8,800 of them in
`log_group_write_buf`, mostly on the checksum of the log, for which this engine needs 400. Without these two it is 2,500 against 11,100. The rest goes to
many small things: a future in a box, three async mutexes, a page that is looked up twice, and a
runtime that is entered for a commit that mostly has nothing to wait for but the log.

This can't make up for the whole distance to 1.0.6, because the statements before the commit cost more than there as well.

## Which commits

The short way returns `None` at once unless all of this holds:

- The handle is ready: no statement that its caller has dropped still runs, and none has failed.
- The transaction is active. It isn't prepared (XA).
- It has changed a row, so it has an undo log for inserts, for updates, or both.
- It has changed nothing in the dictionary, and has neither the DDL lock nor the schema latch.
- Its undo log for inserts, if it has one, has one page, and will be kept for the next transaction (`TRX_UNDO_CACHED`). So no page has to be freed. An undo
  log for updates can have any size, because purge frees it later.

## The first half: decide

| | Step | What it leaves behind if a later one fails |
|---|---|---|
| 1 | Check the state of the handle and of the transaction, and count the operation, so that a shutdown waits for it | nothing: a guard ends the count |
| 2 | Reserve room in the log files, and in the log buffer for one small group | nothing: a guard gives both back |
| 3 | Take the mutexes of the undo logs and of the rollback segment, if they are free | nothing: they are released |
| 4 | Latch the pages exclusively, if they are in memory and their latches are free: the first page of each undo log, and for updates also the header page of the rollback segment and the page of the newest log in its history. An engine that has stopped writing doesn't give them | nothing: the latches are released |
| 5 | Check that the log for inserts will be cached: one page, less than three quarters full, and fewer than 500 logs in the lists of the segment | nothing: it only reads |
| 6 | For updates, take the next number of a transaction. It is refused if the numbers up to it aren't reserved on disk yet, which needs a write | nothing: a refused number isn't taken |

The checks of step 5 are those of `trx_undo_set_state_at_finish`. Both must use one function, so that they can't differ.

The latches come in the order of the ordinary way: room, undo logs, rollback segment, page. The ordinary way takes the undo logs before the room. That
makes no difference here, because nothing in this half waits.

## The second half: commit

The order is that of [the end of a commit](read-at-lsn.md#the-end-of-a-commit), and must stay so.

| | Step | Why here |
|---|---|---|
| 1 | From here on, a panic stops the engine (`stop_on_panic`) | The log can say that the transaction is committed while it still seems active in memory |
| 2 | Write the new state into the undo page, and commit the mini-transaction into the reserved room. Its end is the commit LSN | This is the moment of the commit. A crash before it rolls the transaction back |
| 3 | Put the commit LSN into the commit log, and take the transaction out of the list, in one critical section | From now on, others see its changes, and it has no implicit locks any more |
| 4 | Put the undo log into the list of cached ones, and release the rollback segment | `read_view_open_at_lsn` may look for the commit from now on |
| 5 | Mark the transaction as ended, and release its locks | Nobody can make an implicit lock explicit for it any more, so no lock is left behind |
| 6 | Close the read view, and reset the transaction | |
| 7 | Write the log, as `flush_log_at_trx_commit` says | As in 1.0.6, after the locks, so others don't wait for the disk |

**The commit number.** 1.0.6 and this engine give one only to a transaction with an undo log for updates. The numbers must be in the order of the history, so the number is taken under the mutex of
the rollback segment. It can't be given back, so it is the last thing in the first half.

**Purge** learns of the new log in the same way as from the ordinary commit: the commit counts it before others can see the transaction as committed, and
after each 64 logs it wakes purge when the log has been written.

**Step 4 is earlier than in the ordinary way.** There the undo log goes into the list after the locks are released, and the mutex of the segment is taken a second time for that. It
can go there as soon as the transaction has left the list. Then another transaction can use the page at once. That does no harm: its log comes after the
commit in the redo log, because the page is latched for both. Nobody else needs the old records. A read view never
follows the pointer to an undo record of an insert, and the transaction can't roll back any more.

**The order of the mutexes.** Steps 3 and 4 hold the mutex of the rollback segment while the transaction leaves the list, so the order is: undo logs,
rollback segment, undo page, transaction list. The mutex of the list is a `parking_lot` one, and is always the inner one. Nobody can take the two the other way round and wait:

- The mutex of a segment is an async one. To wait for it needs an `.await`, and the Clippy lint `await_holding_lock`, which is an error in this
  crate, forbids one while a `parking_lot` guard is held. `blocking_lock` isn't used anywhere.
- Only `Trx::try_undo_page` and `Trx::try_commit` call `try_lock` of a segment. Neither has the mutex of the list then, and `try_lock` doesn't wait.
- `read_view_open_at_lsn` needs both, but releases each segment before it takes the list.

The lock table comes after the list has been released. So step 5 adds nothing to this order.

**An error in step 2** is only possible if the engine has stopped writing since the check. Then the short way returns this error, and the caller does what the ordinary way does
after a failed commit. The locks stay until then.

**The log write (7)** can wait, so it isn't a part of the function. The function returns the commit LSN and the transaction has ended. With `flush_log_at_trx_commit=0` nothing is to be written, and the commit is
over without a future. Otherwise a C call writes the log on its own thread, if it is alone or if the write needs no fsync. In Rust, the write stays in an operation that goes on if the
caller gives up. Its future is small.

The count of the operation from step 1 of the first half doesn't end with the function. It lasts until this write has ended, also if a C call
leaves it to the runtime. Otherwise a shutdown could close the log while a commit still waits for its write. So the caller begins
to count before the function runs, and stops only when the write is itself counted as an operation of the transaction.

So there is a new moment at which a call from Rust can be dropped: between the two. It must not exist. The function runs inside of the first poll of `commit`,
and the write is handed to `Trx::finish_with` in the same poll, without an `.await` in between.

## Releasing one table lock

A transaction that has only inserted has one explicit lock, the IX lock on its table. To release it took 870 instructions, and takes 91 in 1.0.6,
where a lock is an element of two linked lists. Here it is an entry in a hash table, a number in the queue of the table, and
a number in the list of the transaction. Each is looked up more than once, and the locks behind it in the queue are copied, to grant them.

`LockState::release` gets a short way of its own for this: the transaction has one lock, it is a table lock that was
granted, and no lock behind it in the queue waits. Then nobody has to be granted anything. The entry of the transaction and the lock are taken out of
their tables, and the number out of the queue, with one look-up each. Everything happens in one critical section of the mutex of the lock table, as
now. So the order of the commit doesn't change, and the ordinary commit and the rollback gain from it as well.

The check looks at the locks behind ours. Only these can wait for it, because a request waits only for locks before it in the queue, and
`table_dequeue` looks at no others either. If one of them waits, the ordinary way decides whether to grant it. The wake-up of a parked waiter at the end of `release` isn't needed if the transaction has no wait.

This part doesn't depend on the rest, so it is a commit of its own, and the first one.

Later the locks on records got something similar: if a lock is the only one in the queue of its page, the queue is taken out as a whole, and
nobody is looked for who waits in it.

## What it saves

Counted with callgrind, for a transaction that inserts one row, with one client and `flush_log_at_trx_commit=2`. Both versions have the shorter release
of a table lock, which takes 556 instead of 871 instructions.

| | Before | After |
|---|---:|---:|
| `ib_trx_commit`, instructions | 11,163 | 8,208 |
| The whole transaction, instructions | 30,953 | 27,808 |
| The whole transaction, simulated misses in the L1 data cache | 503 | 332 |

Transactions per second on a quiet machine, medians of nine rounds, with three times as many runs for 1 and 32 clients with 2 on the SSD:

| `flush_log_at_trx_commit` | Clients | Before | After |
|---:|---:|---:|---:|
| 2 | 1 | 61,207 (60,334 to 62,773) | 72,941 (61,046 to 74,518) |
| 2, files in memory | 1 | 69,533 (68,928 to 70,530) | 80,847 (78,940 to 82,441) |
| 2 | 8 | 74,454 (72,280 to 77,627) | 76,496 (73,770 to 79,543) |
| 2 | 32 | 64,236 (47,265 to 66,450) | 66,017 (63,587 to 67,825) |
| 1 | 1 | 976 (948 to 1,033) | 966 (926 to 988) |
| 1 | 32 | 13,529 (1,306 to 13,889) | 13,955 (13,444 to 14,340) |

With one client, that is 19 % more. With 8 and 32 clients the ranges overlap, so the 3 % there aren't certain. With 1, the disk decides.

A C call enters the runtime only if the log has to be written (`Trx::commit_now`).

Updates and deletes came later, and both ways used the same steps by then. So less was left to save. Counted with one client and `flush_log_at_trx_commit=0`,
for a transaction that changes one row:

| Instructions | Before | After |
|---|---:|---:|
| `ib_trx_commit` after an update | 12,200 | 11,000 |
| `ib_trx_commit` after a delete | 12,070 | 10,816 |
| The whole transaction with an update | 42,565 | 41,474 |
| The whole transaction with a delete | 37,689 | 36,479 |

## How it is tested

- For each thing in the first half that a commit would have to wait for, a test makes just this one fail, and also stops the engine. The result is `None`, and the
  undo page, the log, the locks and the lists of the rollback segments are unchanged. Then the commit succeeds.
- The same for an update and a delete, with each of its three pages, the room in the log, and the numbers on disk. The number and the counters of the history are unchanged as well.
  The planted mistake is a number that is taken before the pages are latched.
- Transactions that need something rarer take the ordinary way: a DDL, an undo log for inserts that is too large to be cached, and one that has changed nothing.
- Commits wake purge as often as in the ordinary way. The planted mistake is a short commit that doesn't.
- Both ways leave the same rows, the same pages and the same lists of the rollback segments behind, with all three values of `flush_log_at_trx_commit`.
- The caller drops a commit during its log write. The transaction has ended, a shutdown waits for the write, and the row is there after the next start.
- The tests in which the power fails at each step commit in the short way as well.
- Shuttle, with whole databases: every commit takes one of the two ways at random, so all tests of views, locks and shutdowns meet both. The planted mistake is a short
  commit after an update that releases its locks before it leaves the list.
- Shuttle, with the lock table alone: transactions with one table lock each.
