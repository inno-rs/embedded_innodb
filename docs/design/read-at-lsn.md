# Reading as of an LSN

A read-only transaction can be started at a past LSN. Its cursors see the
database as it was then. This is an extension; 1.0.6 has nothing like it.

```rust
let lsn = trx.commit_with_lsn().await?;        // None if it wrote nothing
let past = engine.trx_begin_at_lsn(l).await?;  // then cursors as usual
```

## What it means

The **commit LSN** of a transaction is the end LSN of the mini-transaction
that commits it. A read as of `L` sees the transactions whose commit LSN is at
or below `L`, and nothing of the others.

`L` can be any LSN from the **history floor** to the current LSN
(`Engine::readable_lsns`). An LSN that can't be read is an error, never wrong
data:

| `L` | Error |
|---|---|
| below the floor | `DB_MISSING_HISTORY` |
| above the current LSN | `DB_INVALID_INPUT` |

## From an LSN to a read view

Records carry transaction ids, not LSNs. So `TrxSysState::commit_log` keeps
`(commit LSN, transaction id, transaction number)` of every commit that wrote
something and is above the floor. It is in memory only, so the floor of a new
run is the LSN of its startup.

`ReadView::as_of(L)` builds an ordinary read view from it:

- `low_limit_id` is one more than the highest id that committed at or below
  `L`. Higher ids committed later or never, or wrote nothing.
- `trx_ids` are the lower ids that committed above `L` or are still active.
- `low_limit_no` is the lowest transaction number among those not seen, so
  that purge keeps their undo logs.

From there on it is the normal read path.

A commit gets its LSN shortly before it is in the commit log. It holds the
mutex of its rollback segment until it is there. `read_view_open_at_lsn` therefore
takes and releases the mutex of every rollback segment first; after that all
commits at or below `L` are in the log.

## The end of a commit

A commit ends in this order. The steps of the transaction list are one critical
section of the transaction system's mutex, so nobody sees a part of them.

1. **The undo log gets into the history**, in the mini-transaction of the commit.
   Purge takes the logs in the order of their numbers. As long as a transaction is
   in the list, purge's view doesn't pass its number. If it left the list first,
   purge could take a log with a higher number before this one. The
   mini-transaction can also fail, and then nobody has seen the changes yet.
2. **The transaction gets into the commit log and leaves the list.** From then on
   its changes are visible, and it has no implicit locks any more.
3. **The rollback segment is released.** `read_view_open_at_lsn` has to wait for
   nothing else to find every commit at or below `L` in the commit log.
4. **The locks are released.** Somebody who finds an implicit lock makes it an
   explicit one for its owner. That is done with the mutex of the lock table, and
   only if the owner is still in the list. So the lock is either there before the
   owner releases its locks, or it isn't created. In the other order, the owner
   could get a lock that nobody releases.

Between the last two steps, a transaction has explicit locks and no implicit ones.
Who wants such a row waits for the explicit lock if there is one, and otherwise
gets the row, which is committed.

A rollback ends in the same way, once it has undone the changes, and so does a
transaction with DDL. One that has written nothing skips the first and the third
step.

The three steps of the transaction list were critical sections of their own
before. The mutex was held for little time, but it was taken so often that many
threads waited for it. Three changes together (#890) make YCSB A with 32 threads
and equally popular rows 46 % faster: this one, a history length without the mutex,
and a check for implicit locks that mostly needs no mutex. With 8 threads they
make no difference.

## Purge and the floor

The purge view sees a transaction only if **every** open read view sees it, and
a view opened now too. 1.0.6 copies the oldest view instead, which is enough
only if views are opened in the order of what they see.

Choosing the purge view, publishing it and moving the floor to the last commit
it sees is one critical section of the transaction system's mutex. So is
checking `L` against the floor and registering the view. A view is thus either
seen by purge or refused.

An ordinary view can be a copy of an earlier one, which is opened without this
mutex. `src/read/read0read.rs` explains why purge respects it, too.

## Retention

By default purge keeps only what open transactions need, so the floor follows
the current LSN closely. `Engine::set_history_retention` changes that:

| `HistoryRetention` | Keeps |
|---|---|
| `None` (default) | nothing extra |
| `LogBytes(n)` | the history of at least the last `n` bytes of log |
| `UntilTrimmed` | everything, until `Engine::trim_history(lsn)` |

The retention is a read view as of the oldest LSN to keep, held by `TrxPurge`.
Purge treats it like any reader. With `LogBytes` it moves forward before a purge
batch, in steps of `n / 16`. Writers never wait for it. A trim moves it to the
LSN given. An open transaction holds back both. A change of the retention starts
at the floor again, so it keeps all history that is left.

A normal shutdown lifts the retention first, and purges everything as ever.

The limit counts bytes of log, not of undo: the log contains the undo, so it is
an upper bound of the undo written. `max_purge_lag` delays writers only while no
read view is open, as in 1.0.6, so with a retention it never does.

## What a past transaction can do

| Case | Result |
|---|---|
| Scans and searches of any index, off-page columns | as of `L` |
| Writes, locks, DDL, the exclusive schema latch, `start` | `DB_READONLY` |
| Table or index created after `L` | `DB_MISSING_HISTORY` |
| Table truncated after `L` | `DB_MISSING_HISTORY` |
| Dropped table or index | `DB_TABLE_NOT_FOUND` |
| Renamed table | found by its current name |

The dictionary has no versions: names and definitions are those of now.

A TRUNCATE removes rows without undo, so the table would look empty. Its
`TableShared` keeps the LSN of the last one, `u64::MAX` while it runs. A cursor
checks it **after** each read, and so finds a TRUNCATE that began during the
read. The same goes for an index being dropped (`DictIndex::to_be_dropped`).

Cursors differ in two more ways in a past transaction. `read_row` returns only
the row the search built and never goes back to the page, which has the current
version. And a cursor loses its position when it is attached to a past
transaction, or to another one after it.

## Limits

- **One run of the engine.** LSNs must not be kept across a restart. After a
  crash, LSNs that were not yet durable are given out again for other changes,
  and this can't be detected.
- **Disk space.** Undo pages of kept history are in the system tablespace, which
  never shrinks.
- **Memory.** 24 bytes for each commit above the floor.
- **Opening a view** reads the commit log while it holds the transaction
  system's mutex: 0.7 ms for 200,000 commits (release build, busy machine).
- **Speed of reads.** Every version between `L` and now is built in turn, so reads get
  slower with the number of changes to a row since `L`. In a secondary index
  they also visit every entry that is delete-marked but not purged. A scan of
  8,000 rows that had changed 25 times each took 5.6 s as of the oldest LSN and
  17 ms as of the current one (same machine).
