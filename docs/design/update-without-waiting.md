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
- A delete: the table has no other index, because the entries of the row there must be marked as well.
- An update changes no column of the primary key or of another index, and every new value takes as many bytes as the old one. So the record is changed in place.
- The row has no value that is stored outside the page.
- The row isn't marked as deleted. If it is, the ordinary way returns the error.
- Purge doesn't ask for a delay.
- The cursor has a stored position. A search without a lock by the whole key doesn't store one.

A delete only sets the mark of the record, so the size doesn't matter for it.

## The first half: decide

| | Step | What it leaves behind if a later one fails |
|---|---|---|
| 1 | Take the turn of the transaction, check its state and the table, and find the columns that differ | rows that the cursor has read ahead are forgotten, which the ordinary way does as well |
| 2 | Reserve room in the log files | nothing: a guard gives it back |
| 3 | Latch the stored page exclusively. Its modify clock must be the stored one | nothing: the latch is released. If this step itself fails, step 5 follows, and then the ordinary way |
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
| 11 | Change the record in place, or set its delete mark, with the id of the transaction and the pointer to the undo record | Only if the page is damaged. The engine stops if it has changed already. Otherwise step 12 commits the undo record alone, the result is `Some(error)`, and `Cursor::undo_failed` rolls the statement back |
| 12 | Commit the mini-transaction, release the pages and then the mutexes of step 9 | The commit can only fail if the log has failed. The engine stops, as in the ordinary way |

Both ways call the same functions for step 11 (`update_in_place_on` and `del_mark_clust_on`), and
for the contents of the undo record (`modify_rec`).

The undo record and the change are one group in the log, as [for an insert](insert-without-waiting.md#one-mini-transaction), so after a
crash there are both or neither. In the ordinary way and after an error, there can also be only the undo record. Then the record in the page doesn't point to it,
so a rollback has nothing to do for it. Nothing between the steps is `async`, so a call can't be dropped there.

One thing differs from an insert. Others can want the page with the undo record: purge, and readers that need an older version of
a row, because it also has the logs of older transactions. They wait until the change is committed. The change itself waits for nobody while it has
the page, so this can't become a deadlock.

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
- The lock on the table: all four modes when it is free, and eight reasons why it isn't granted at once. The ordinary way then gets
  the lock or finds the error. A test also drops or truncates the table just between the first check and the lock.

## What comes later

- **Tables with secondary indexes**, for inserts as well.
- **Updates that change the size of a row**, if the page has room.
