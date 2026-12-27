# Undo logs, MVCC and read views

The chapter [Old versions](../versions.html) explains the idea, and
[Readers without a shared lock](../readers.html) how a read view is opened. This page has the
rules.

## Transactions and ids

A transaction gets a **transaction id** (`trx_id`) from the transaction system with its first
change or its first lock. (In 1.0.6 it gets one when it begins.) The ids only grow. A
transaction that only reads without locks never has one, and one that reads first lets its
view know the id later. The next id to hand out is kept in memory
and periodically persisted to the transaction system header page in the system
tablespace (with a safety margin, so ids are never reused after a crash).

## Undo logs

Before a transaction changes a clustered-index record, it writes an **undo
record** describing how to reverse the change:

- for an **insert**: the primary key of the inserted row (undo = delete it);
- for an **update** or **delete-mark**: the primary key and the *old values* of
  the changed columns, plus the old `DB_TRX_ID` and `DB_ROLL_PTR`.

The modified clustered record then points to that undo record via its
`DB_ROLL_PTR` (7 bytes: an *is-insert* bit, rollback segment id, undo page
number, offset). Following roll pointers from a record gives its chain of older
versions.

Undo records live in **undo log segments**, which are allocated from a **rollback
segment** whose header has slots for active undo logs. Insert undo and update undo
are kept in separate logs because insert undo can be discarded immediately at
commit (no one can need an older version of a row that did not exist), while
update undo must be kept until no read view needs it.

Undo pages are ordinary pages modified under mtrs, so the undo log is itself
protected by redo. That is what makes rollback after a crash possible.

### Rollback segments

A commit holds the mutex of its rollback segment until its log records are in the log
buffer, so two commits in one segment take turns. Embedded InnoDB 1.0.6 only creates one
segment. This engine creates 64 by default; `INNODB_ROLLBACK_SEGMENTS` sets another
number, see [srv](../architecture/srv.md#rollback-segments). Transactions take turns
with all segments but the first, which is only used if it is the only one.

## Rollback

Rolling back (to the start or to a savepoint) walks the transaction's undo
records newest-first and applies each one in reverse: delete inserted rows,
restore old column values, clear delete marks.

## MVCC and read views

InnoDB provides **consistent non-locking reads**: a `SELECT` sees a snapshot of
the database without taking row locks. The snapshot is a **read view**, created
when the transaction first opens a cursor and kept until the transaction ends.
That is so at read committed too: unlike MySQL, Embedded InnoDB never calls
`read_view_close_for_read_committed`, so a plain read does not see newer commits
until a new transaction starts. A read view records:

- `low_limit_id` — the next transaction id at creation time; anything with id
  `>=` this is invisible,
- `up_limit_id` — the smallest id among transactions active at creation time;
  anything below it is visible,
- the list of transaction ids that were active (and so invisible) in between,
- the creator's own id (its own changes are always visible).

To read a clustered record, InnoDB checks its `DB_TRX_ID` against the view. If it
is not visible, it builds the previous version from the undo record pointed to by
`DB_ROLL_PTR` and repeats until it finds a visible version or reaches a version
that did not exist (the row is then skipped).

For secondary indexes, if the page's `PAGE_MAX_TRX_ID` is older than the view's
`up_limit_id` all records on the page are visible; otherwise the reader must
consult the clustered index.

## Isolation levels

Embedded InnoDB supports `READ UNCOMMITTED`, `READ COMMITTED`, `REPEATABLE READ`
(the default) and `SERIALIZABLE` through `ib_trx_begin`. They differ less than in MySQL:

- `READ UNCOMMITTED` reads the newest version, without a view.
- `READ COMMITTED` has one view for the whole transaction, as said above. It differs from
  `REPEATABLE READ` in the locks: a search or scan with locks leaves the gaps open.
- `SERIALIZABLE` is the same as `REPEATABLE READ`. A plain read takes no locks, so two
  transactions can each read what the other one changes. Whoever needs more has to ask for
  locks with `ib_cursor_set_lock_mode`.
