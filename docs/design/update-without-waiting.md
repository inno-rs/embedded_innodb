# An update or a delete without waiting

Status: **implemented**, part of [#901](https://github.com/inno-rs/inno-rs/issues/901). It continues
[an insert without waiting](insert-without-waiting.md), and uses its two halves: the first one decides
and may return `None`, and the second one changes pages and never waits.

## The idea

The cursor is already on the row, because a search has found it. The search has stored the page, the place
of the record on it, and the modify clock of the page. If the clock is still the same, the record is still in that place, so no way
down the tree is needed. The ordinary way does the same (`restore_position`), but through several futures.

`Cursor::try_update_row` and `try_delete_row` check the state of the transaction and of the table, find the columns that
differ, and call `row_try_change` (`row0updn.rs`). The C calls try these first and only enter the async runtime
after `None`. The async functions do the same.

## Which changes

The short way returns `None` unless all of this holds:

- The table has a primary key and no foreign key in either direction, and isn't compressed.
- An update changes no column of the primary key or of another unique index, and every new value takes as many bytes as the old one. So the record is changed in place.
- The row has no value that is stored outside the page.
- The row isn't marked as deleted. If it is, the ordinary way returns the error.
- Purge doesn't ask for a delay.
- The cursor has a stored position. A search without a lock by the whole key doesn't store one.

A delete only sets the mark of the record, so the size doesn't matter for it. Both then change
[the other indexes](#the-other-indexes).

## The first half: decide

| | Step | What it leaves behind if a later one fails |
|---|---|---|
| 1 | Take the turn of the transaction, check its state and the table, and find the columns that differ | rows that the cursor has read ahead are forgotten, which the ordinary way does as well |
| 2 | Reserve room in the log files | nothing: a guard gives it back |
| 3 | Latch the stored page exclusively. Its modify clock must be the stored one | nothing: the latch is released. If the page is busy or not in memory, step 5 follows, and then the ordinary way |
| 4 | Check the record: the delete mark, values outside the page, the sizes | nothing: it only reads |
| 5 | If this is the first change of the transaction: get an id, and the IX lock on the table | the id and the lock, which the ordinary way needs as well |
| 6 | Look for others who have the row | nothing: no request is put in the queue |
| 7 | Compare the definition of the table with that of the cursor | nothing |
| 8 | Reserve room in the log buffer | nothing: a guard gives it back |
| 9 | Take the mutexes of the undo logs and of the rollback segment, latch the last undo page exclusively, and check that the record fits | nothing: they are released |

Some of these steps need an explanation.

**The id and the lock on the table (5).** They need the mutexes of the transaction list and of the lock table, which all threads
want. At first they always came here, after the page was latched and the record was checked. If the row is popular, many others wait
for its page meanwhile. Then they always came before the page. But so a transaction has its id for longer, and others find more often
that the last change of a record may be by an active transaction, and need the mutex of the transaction list while they have a page.
Now it depends on the page. If it is free, the order is the first one. If it is busy, the transaction gives back what it has, gets the
id and the lock, and goes the ordinary way, which waits for the page. So a transaction can have an id and the IX lock although its
change then fails. With the ordinary way that was always so, and as there, the lock stays until the transaction ends.

**Others who have the row (6).** There are two kinds of locks. If the last change of the record is by a transaction that is still
active, that one has an implicit lock. And there can be locks in the table of locks. The answer to both stays valid as long as the
page is latched, because others need the latch to lock or to change the record. `LockSys::may_modify` has the rule that the ordinary way uses:

- If the transaction itself has an X lock on the row, it may change the row, also if others wait for it.
- Otherwise there must be no lock and no request that an X lock on the record would have to wait for. A lock on the gap doesn't matter.

The short way adds no lock of its own. As in the ordinary way, the id of the transaction in the record is the lock from then on.

**Undo (9).** An update or a delete mark needs a log for updates. If the transaction has none, it takes a cached segment. This differs from the log of
an insert. A new log for inserts begins at the start of its page, so every key fits. A new log for updates comes behind the
older logs in the page, which purge still needs. So the room behind them is checked, for the header and for the record. The size of
the record isn't known exactly before it is written, so the check uses an upper bound (`trx_undo_modify_max_len`).

## The second half: change

| | Step | If it fails |
|---|---|---|
| 10 | Write the undo record, in the mini-transaction that has latched the page of the row | Only if the undo page is damaged. The engine stops if that page has changed already |
| 11 | Change the record in place, or set its delete mark, with the id of the transaction and the pointer to the undo record | Only if the page is damaged. The engine stops if it has changed already. Otherwise step 12 commits the undo record alone, the result is `Some(error)`, and `Cursor::end_change` rolls the statement back |
| 12 | Commit the mini-transaction, release the pages and then the mutexes of step 9 | The commit can only fail if the log has failed. The engine stops, as in the ordinary way |

Both ways call the same functions for step 11 (`update_in_place_on` and `del_mark_clust_on`), and
for the contents of the undo record (`modify_rec`).

The undo record and the change are one group in the log, as [for an insert](insert-without-waiting.md#one-mini-transaction), so after a
crash there are both or neither. In the ordinary way and after an error, there can also be only the undo record. Then the record in the page doesn't point to it,
so a rollback has nothing to do for it. Nothing between the steps is `async`, so a call can't be dropped there.

One thing differs from an insert. Others can want the page with the undo record: purge, and readers that need an older version of
a row, because it also has the logs of older transactions. They wait until the change is committed. The change itself waits for nobody while it has
the page, so this can't become a deadlock.

## The other indexes

A delete marks the entry of the row in each of them. An update does that in the indexes that have a changed column, and then inserts the
new entry there, as [an insert does](insert-without-waiting.md#the-other-indexes). Both use the steps of the ordinary way (`mark_sec_step` and
`index_entry_step`), each in a mini-transaction of its own, and without an undo record. So an update can stop in one more place: the old
entry is marked, and the new one isn't there yet. The ordinary way has this state, too (`EntryStep::New`), and goes on from it.

The old row is copied before its record changes, and the undo record needs this copy anyway. The entries are made from it directly, those of the new row together
with the new values. Only if the ordinary way has to go on, the whole rows are built for it. The mark of an entry is read in the page.

Marking an entry needs an X lock. If nobody is in the way, no lock is made, as in the ordinary way, because the page with the
mark says from then on that somebody active may have changed the entry.

An update can set a column back to a value that it had before. Then the entry may still be there with its mark, and the insert takes the mark off.
The same happens if the collation takes the new value for the same as the old one, for example `abc` and `ABC`. Then the bytes of the
entry change as well.

If a page is missing or latched, or others have a lock on the entry, the result is `Some(half)`, and `Cursor::end_change` goes on in
the ordinary way with that index. All that is said there about the turn of the transaction, a dropped call, an error, a panic
and a crash holds here as well. A rollback takes the mark off the entries that have one.

## The lock on the table

A search with a lock on its row, and every change, need an intention lock on the table. A transaction takes it with
`ib_cursor_set_lock_mode` or `ib_cursor_lock`. `Cursor::try_lock` and `try_set_lock_mode` do that without waiting:

- They check the state of the transaction, and that the table still exists. Then the transaction gets its id, if it has none.
- `LockSys::try_lock_table` grants the lock if no lock and no request of another transaction conflicts with it. Otherwise nothing is put in
  the queue, and the ordinary way does that. So nobody overtakes a transaction that already waits.
- A transaction asks for this lock several times: for the cursor, for the search, and for the first change. So it remembers the granted
  locks on up to four tables (`TableLocks`), and needs the mutex of the lock table only the first time. Only the lock table writes this, with
  its mutex, where it grants, hands over or removes a lock on a table. A lock that isn't noted there is looked up as before, so a
  missing one only costs time. In the tests, each answer is compared with the lock table.
- Afterwards they check the table once more. Between the first check and the lock, somebody can have dropped or truncated it. A lock that is
  left on the old number of the table does no harm, and the ordinary way leaves it as well.

## The mutex of the lock table

All locks are behind one mutex (`LockSys`). If threads only change tables of their own, they still meet there. An update or a delete in a
transaction of its own needs it four times: for the lock on the table, for the lock of the search on the record, for the check before the
change (step 6), and for the release. The counts here are from a build that measures, for an update, on a machine with 32 cores that also did
other work, as the median of three rounds.

**What takes the time.** With eight threads, the same work with the mutex took about six times as long as with one. Memory isn't the reason:
to allocate the bitmap of a lock took as long with one thread as with eight. The hash tables are. The first look at one of them in a visit grew from about 50 ns to 270 ns or more,
because another thread has just changed it, and its cache lines are at another core. So the number of different cache lines
matters, and not how often the same one is read. Five things follow from that:

- The state has cache lines of its own. Before, it began in the line of the mutex itself, which all waiting threads read again and again.
- A release takes the transaction out of its table first, and then goes through the list of its locks. It no longer looks up the
  transaction for each of them.
- What a release has removed is freed without the mutex (`Gone`), at least for the first four locks.
- The entry of a table stays when its last lock goes, because the next transaction needs it again. When more than 1,024 tables
  (`KEPT_TABLES`) have no lock, all their entries go at once. Otherwise dropped tables, and the old numbers of truncated ones, would fill the room for ever.
- The check before the change asks `TableLocks` for the lock on the table. So with the mutex it only reads the locks on the page.

| Update, per transaction, 8 threads | Mutex held | Waits for it |
|---|---|---|
| Before | 5.7 µs | 14.0 µs |
| Only the cache lines of its own | 4.3 µs | 10.0 µs |
| All five | 3.5 µs | 7.7 µs |

**Possible next step: no check before the change.** The search has just got the X lock on the same record, so the cursor could remember
that: the transaction, the page, the number of the record in the heap, and the modify clock of the page. Step 3 compares the clock anyway. Then
the check wouldn't need the mutex. But what the cursor remembers becomes wrong in several ways: the transaction ends, it unlocks a record, perhaps
through another cursor, or `TRUNCATE` or `DROP` removes its locks. A counter in the transaction that the lock table changes with each removal could
cover the last two. Each move of locks to another record or page would also have to change the clock, and that isn't checked yet.
The guess before the changes above was 5 to 10 % more updates with eight threads. Now the check holds the mutex for 0.5 µs of the 3.5, so it is less. That isn't
worth the risk for now.

**Possible next step: more than one mutex.** The locks could be split by page and by table, each part with a mutex of its own. Threads
with tables of their own would then hardly meet. But the search for a deadlock follows the locks from one transaction to the next, through all
parts, so it would need all of them at once, and so would moving locks between pages when a page is split or merged. And it only helps
with this mutex: before the changes above, a transaction with eight threads waited 12.5 µs for the lock table, 9.6 µs for the list of the transactions and
3.8 µs for the log.

## How it is tested

- For each latch, mutex and reservation of the first half, a test makes just this one fail, for an update and for a delete. The result is
  `None`, the pages, the locks, the log and the undo log are unchanged, and after that the short way makes the change.
- If the leaf is latched by somebody else, the transaction has its id and its lock on the table afterwards. If the leaf is free and the
  change isn't possible, it has neither.
- Each of the rarer changes returns `None`, and the ordinary way makes it or finds the error.
- Others have the row in four ways: with a lock, with a change of their own, as a waiter, and with a lock on the gap. The first two
  take the ordinary way, which waits.
- Both ways make the same random changes, and the pages of the table and the cached undo pages are compared byte by byte.
- The upper bound for the undo record is compared with the record for random rows.
- Three transactions in a row write into the same undo page, which has room for two of them.
- An error planted between steps 10 and 11, in a C call and in the async functions, a crash after it, and a panic at the same point.
- The power fails at each step while a transaction updates or deletes rows, with all three pools. The test finds a planted mistake that logs the row
  without its undo record.
- With Shuttle, several transactions change the same rows, with and without a lock from a search. No change is lost.
- Deletes and updates stop at each page and at a lock in another index, updates also between the two entries, go on, are dropped, wait too long, or meet a crash or a panic, as
  for an insert. Shuttle rolls their transaction back meanwhile.
- The lock on the table: all four modes when it is free, and eight reasons why it isn't granted at once. The ordinary way then gets
  the lock or finds the error. A test also drops or truncates the table just between the first check and the lock.

## What comes later

- **Updates of the columns of other unique indexes.** They need a search for duplicates, which can have to wait.
- **Updates that change the size of a row**, if the page has room.
