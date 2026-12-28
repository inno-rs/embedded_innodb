# A commit without waiting

Status: **proposed**, part of [#901](https://github.com/inno-rs/inno-rs/issues/901). Nothing of it is built. It continues
[an insert without waiting](insert-without-waiting.md), and uses its two halves: the first one decides
and may return `None`, and the second one changes pages and never waits.

## Why

A transaction that inserts one row needs about 12,800 instructions for its commit, as many as in 1.0.6. But 1.0.6 spends 8,300 of them in
`log_group_write_buf`, mostly on the checksum of the log, for which this engine needs 400. Without these two it is 4,400 against 12,400. The rest goes to
many small things: a future in a box, three async mutexes, a page that is looked up twice, and a
runtime that is entered for a commit that mostly has nothing to wait for but the log.

This can't make up for the whole distance to 1.0.6. With one client and `flush_log_at_trx_commit=2`, the median transaction takes
16.3 µs, and 10.4 µs in 1.0.6. The commit is 1.9 µs of the difference, and the statements before it are the rest.

## Which commits

The short way returns `None` at once unless all of this holds:

- The handle is ready: no statement that its caller has dropped still runs, and none has failed.
- The transaction is active. It isn't prepared (XA).
- It has an undo log for inserts, and none for updates. So it needs no transaction number, and nothing goes into the history.
- It has changed nothing in the dictionary, and has neither the DDL lock nor the schema latch.
- Its undo log has one page, and will be kept for the next transaction (`TRX_UNDO_CACHED`). So no page has to be freed.

Updates and deletes are the second step, described at the end.

## The first half: decide

| | Step | What it leaves behind if a later one fails |
|---|---|---|
| 1 | Check the state of the handle and of the transaction, and count the operation, so that a shutdown waits for it | nothing: a guard ends the count |
| 2 | Reserve room in the log files, and in the log buffer for one small group | nothing: a guard gives both back |
| 3 | Take the mutexes of the undo logs and of the rollback segment, if they are free | nothing: they are released |
| 4 | Latch the undo page exclusively, if it is in memory and the latch is free | nothing: the latch is released |
| 5 | Check that the log will be cached: one page, less than three quarters full, and fewer than 500 logs in the lists of the segment | nothing: it only reads |
| 6 | Check that the engine hasn't stopped writing | nothing |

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

**There is no commit number.** 1.0.6 and this engine give one only to a transaction with an undo log for updates.

**Step 4 is earlier than today.** Now the undo log goes into the list after the locks are released, and the mutex of the segment is taken a second time for that. It
can go there as soon as the transaction has left the list. Then another transaction can use the page at once. That does no harm: its log comes after the
commit in the redo log, because the page is latched for both. Nobody else needs the old records. A read view never
follows the pointer to an undo record of an insert, and the transaction can't roll back any more.

**The order of the mutexes.** Steps 3 and 4 hold the mutex of the rollback segment while the transaction leaves the list, so the order is: undo logs,
rollback segment, undo page, transaction list. The mutex of the list is a `parking_lot` one, and is always the inner one. Nobody can take the two the other way round and wait:

- The mutex of a segment is an async one. To wait for it needs an `.await`, and the Clippy lint `await_holding_lock`, which is an error in this
  crate, forbids one while a `parking_lot` guard is held. `blocking_lock` isn't used anywhere.
- The only `try_lock` of a segment is in `Trx::try_undo_page`. It holds no mutex of the list, and doesn't wait.
- `read_view_open_at_lsn` needs both, but releases each segment before it takes the list.

The lock table comes after the list has been released. So step 5 adds nothing to this order.

**An error in step 2** is only possible if the engine has stopped writing since the check. Then the short way returns this error, and the caller does what the ordinary way does
after a failed commit. The locks stay until then.

**The log write (7)** can wait, so it isn't a part of the function. The function returns the commit LSN and the transaction has ended. A C call then writes the log on its
own thread, if it is alone. It only enters the runtime if the first attempt doesn't finish. In Rust, the write stays in an operation that goes on if the
caller gives up. Its future is small.

The count of the operation from step 1 of the first half doesn't end with the function. It lasts until this write has ended, also if a C call
leaves it to the runtime. Otherwise a shutdown could close the log while a commit still waits for its write. So the function returns the guard
together with the LSN, and the write takes it along.

So there is a new moment at which a call from Rust can be dropped: between the two. It must not exist. The function runs inside of the first poll of `commit`,
and the write is handed to `Trx::finish_with` in the same poll, without an `.await` in between.

## Releasing one table lock

A transaction that has only inserted has one explicit lock, the IX lock on its table. To release it takes 870 instructions, and 98 in 1.0.6,
where a lock is an element of two linked lists. Here it is an entry in a hash table, a number in the queue of the table, and
a number in the list of the transaction. Each is looked up more than once, and the locks behind it in the queue are copied, to grant them.

`LockState::release` gets a short way of its own for this: the transaction has one lock, it is a table lock that was
granted, and no lock behind it in the queue waits. Then nobody has to be granted anything. The entry of the transaction and the lock are taken out of
their tables, and the number out of the queue, with one look-up each. Everything happens in one critical section of the mutex of the lock table, as
now. So the order of the commit doesn't change, and the ordinary commit and the rollback gain from it as well.

The check looks at the locks behind ours. Only these can wait for it, because a request waits only for locks before it in the queue, and
`table_dequeue` looks at no others either. If one of them waits, the ordinary way decides whether to grant it. The wake-up of a parked waiter at the end of `release` isn't needed if the transaction has no wait.

This part doesn't depend on the rest, so it is a commit of its own, and the first one.

## What it should save

These are estimates from a profile with callgrind, after the future is no longer copied:

| | Instructions |
|---|---:|
| The box for the future, and the way through several of them | about 700 |
| Entering the runtime | about 400 |
| The undo page is looked up once, and not twice, without a future | about 800 |
| The mutex of the rollback segment is taken once, and the mutexes without a future | about 300 |
| Room in the log without a future | about 200 |
| Releasing one table lock | about 400 |

Together, this would be a quarter of what the commit needs now. If the measurement doesn't show at least 3 % more transactions per second with one client and
`flush_log_at_trx_commit=2`, only the shorter release of the lock stays. Several clients must not become slower.

## How it is tested

- The short way and the ordinary one leave the same pages, the same lists of the rollback segment and the same locks behind.
- Each condition of the first half, one at a time, leads to `None`, and nothing has changed then. The ordinary way commits after that.
- The power fails at each step, with all three values of `flush_log_at_trx_commit`.
- Shuttle, with whole databases: commits in the short way beside a reader at an LSN, somebody who makes an implicit lock explicit, a
  transaction that takes over the cached undo log, and a shutdown.
- Shuttle, with the lock table alone: the short release beside somebody who begins to wait.
- Planted mistakes: the transaction leaves the list after the locks are released; it leaves after the segment is released; the undo log is cached before the
  mini-transaction has committed; the short release overlooks a lock that waits; the check for a cached log differs from the ordinary one.

## What comes later

A transaction that has updated a row has an undo log for updates. Its commit gets a number and goes into the history, and the numbers must be in the order of
the history. So the number is taken under the mutex of the rollback segment, before the state is written, as now. The page of
the segment has to be latched as well, and also the first page of the history list. All pages must be latched before the number is given, because a number
can't be given back. This is worth it only if the first step is.
