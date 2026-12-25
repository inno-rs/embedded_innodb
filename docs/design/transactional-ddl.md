# DDL that can be rolled back

Step 3 of [#346](https://github.com/inno-rs/embedded_innodb/issues/346). This is
a design. [Steps](#steps) says how much of it is implemented.

**The rule:** before its transaction commits, a DDL statement only adds things:
rows, trees and files. It removes things only after the commit. Until then the
old trees and files are untouched, so undoing the rows undoes the statement.

**How a crash can't lose the removal:** the transaction that drops an index or a
table moves its rows in `SYS_INDEXES` to table id 0, which no table has. Such a
row says "this tree is waiting to be freed". It commits or rolls back with the
drop, and it is still there after a crash. No new system table is needed.

**How names stay free:** a new file gets a temporary name that contains its space
id. It gets the name of its table after the commit. The engine finds files by the
space id inside them, so a file with an old name is not a problem.

## What is wrong today

DROP, TRUNCATE and DROP INDEX free trees and delete files inside the statement.
A rollback brings the rows back, but not the trees.

These cases were tried on `main` at `5e22219` with small throwaway tests:

| Case | Result |
|---|---|
| `table_drop`, then `rollback` | The table can't be opened (`DB_CORRUPTION`). With its own file, the file is gone too. |
| `table_rename`, then `rollback` | The old name can't be opened (`DB_DUPLICATE_KEY`). The new name is still found, and the file keeps it. |
| `table_create`, then `rollback` | The table is still found, and its file stays. |
| `index_create`, then `rollback` | The cached table still has the index, whose tree is freed. |
| Insert a row, then `index_create` or `table_create`, then a crash | After recovery the cached table still has the index, or the new table is still found. |
| Insert a row, then `table_drop`, then a crash | The dropped table can't be opened. |
| **`table_create` or `table_drop`, then insert a row into another table, then a crash** | **The row survives, although its transaction never committed.** |

The last one is new. Recovery rolls back a transaction that is marked as DDL
before it loads any user table. The undo of a row whose table isn't known is
skipped without an error (`RowUndoer::undo_insert_rec`). By reading, the same
happens to rows of `SYS_FOREIGN` and `SYS_FOREIGN_COLS`, which aren't loaded at
that point either.

The issue has two more: only one table is cleaned up after a crash, and a
rollback to a savepoint damages a dropped table. By reading, a crash in the
middle of TRUNCATE leaves a table without its file.

## Ways to make the removal durable

| | A. A log table, as in MySQL 8 | B. Purge does it, as in MariaDB 10.6 | C. Rows under table id 0 (**recommended**) |
|---|---|---|---|
| Where the work is written | A new system table | The undo log: purge frees the tree when it removes the deleted `SYS_INDEXES` row | `SYS_INDEXES`, which already has the space, the root page and the type |
| An open cursor on a dropped table | The work waits, nothing else does | Purge waits, and all history grows; or it needs a second list | The work waits, nothing else does |
| Long history (`set_history_retention`) | No effect | Space comes back only after the retention | No effect |
| Crash during CREATE | A row in a transaction of its own, flushed before the file is made | Needs something more, because no row exists yet | The temporary file name says it |
| Databases written before | The table must be created at the first start | **Dangerous:** a TRUNCATE of today leaves a deleted row that names the tree in use, so purge would have to tell the two apart | Nothing to do: no row has table id 0 |
| New code | The table, its bootstrap, a reader and a writer | Changes in purge and in its order of work | One exception in the undo of `SYS_INDEXES`, and a scan of one key |

A also needs temporary file names, because a new table can take the name of one
whose file still waits. With those names, all that is left for a log table is
trees, and `SYS_INDEXES` already describes trees.

A fourth way is to look at the start for files that no table owns and delete
them. It doesn't cover trees in the system tablespace. It would also delete a file
that somebody copied into the directory. This design deletes a file only if a row
under table id 0 names its space, or if it has the engine's own temporary name.

## The two durable marks

### Rows under table id 0

A *pending row* is a row of `SYS_INDEXES` with `TABLE_ID = 0`. Its other columns
are those of the dropped index. Index ids are unique, so its key is too.

| Pending row | Work |
|---|---|
| `SPACE` is 0 | Free the tree at `PAGE_NO`. |
| `SPACE` is not 0, clustered index | Delete the file of the space. |
| `SPACE` is not 0, secondary index | Free the tree, if the file is still there. |

Then the row is deleted in a small transaction of its own.

- **Writing it** is an update of `TABLE_ID`. That is a delete mark and an insert,
  as in the TRUNCATE of today, and has normal undo records.
- **Undoing it** must not free the tree. Today the undo of any insert into
  `SYS_INDEXES` frees the tree of the row, which is right for CREATE. Rows with
  table id 0 become the exception.
- **Doing the work twice is harmless.** `dict_drop_index_tree` frees the root and
  writes `PAGE_NO = FIL_NULL` in one mini-transaction. If the process dies before
  that, the root is still there and the work starts again. A missing file counts
  as deleted.
- **A check before freeing:** the root page must carry the id of the index. If it
  doesn't, the row stays and an error is logged.
- **Space ids** of pending rows count when the highest used id is determined at
  the start. Otherwise a new table could get the space of an old row.

### Temporary file names

A new `.ibd` file is called `#ddl-<space id>.ibd`, in the directory of its
database. After the commit it is renamed to `<table>.ibd`.

This works because the space id identifies a file, not the name. Recovery
(`FilePageStore::open_dir`) and the start (`find_single_table_spaces`) read the
id from page 0 of every `.ibd` file. I renamed the file of a table by hand, after
a clean shutdown and after a crash. Both times the table opened with its rows.

- At the start, a file with a temporary name is renamed if a row of `SYS_TABLES`
  has its space, and deleted if none has. The id in the name is enough for that,
  so a file whose page 0 was never written is no problem.
- If the wanted name is taken, the file keeps the name it has. The table works
  all the same. The rename is tried again when the old file is deleted, and at
  the next start.
- A rename never overwrites a file.
- `table_schema_create` and `table_rename` refuse table names that begin with
  `#ddl-`.
- The scan must also look into the data directory itself. 1.0.6 allows a rename
  to a name without a database, whose file goes there.

## The end of a transaction

### Commit

1. The mini-transaction of the commit, as today. From here on the DDL has
   happened.
2. The log is flushed up to the commit, whatever `flush_log_at_trx_commit` says.
   Only transactions with DDL do this.
3. Under the exclusive dictionary latch, dropped tables and indexes leave the
   cache, and new ones become visible to others.
4. The latch is released.
5. The work that nothing blocks is done: first trees and old files, then renames.
   The rest goes to a list in memory for the background task.
6. `commit` returns `Ok`. If step 5 fails, that is logged and tried again later.
   It doesn't change the result, because the transaction is committed.

If step 2 fails, steps 5 and later don't run. The next start finds the
transaction either committed or not, and both are complete states.

Nobody can reach a tree after step 3, except through a cursor that is already
open or a foreign key check that is running. Rollback and purge look tables up in
the cache and hold the latch in shared mode for each record. Purge does so today.
Rollback doesn't, and has to learn it, as `row_undo` does in 1.0.6.

**The background task** exists today (`DropTask`, once a second). It keeps
pending rows instead of table ids from #344. It takes an item when the table has
no open handles and no running foreign key checks. Just before the work it
removes all locks on the table, because its pages can get a new owner.

### Rollback, to the start or to a savepoint

1. The exclusive latch is taken, if the transaction doesn't hold it.
2. The rows are undone. This frees the trees of new indexes, as today.
3. The cache is brought in line (see below).
4. The files of tables that no longer exist are deleted, after a flush of the log.
5. The latch is released, for a full rollback. Today `release` and a dropped
   transaction give it up before they roll back.

Dropped tables need no step. Their trees and files were never touched.

### Errors

Each DDL statement remembers the undo number at which it began. If it fails, it
rolls back to that point in the same way. The transaction goes on, unless the
error was a deadlock, which ends it as today. So a commit can't make half a
statement permanent.

CREATE TABLE, RENAME, DROP TABLE, CREATE INDEX and DROP INDEX do this
(`Trx::undoable` in `api0trx.rs`, #366). DROP DATABASE has a transaction of its own,
which is rolled back. When a rollback undoes a CREATE TABLE, it also deletes the file, and after an
undone RENAME the file gets its old name back. So the name is free again.

### Dropped futures

A DDL statement, and the commit or rollback of a transaction with DDL, owns its
work and shares the dictionary latch with the transaction. The caller polls it
directly. If the caller drops it, a task takes it over (`trx0finish.rs`).

- If the caller drops the future of a **statement**, the task undoes the
  statement. The next call on the transaction waits until that is done.
- If the caller drops the future of a **commit or rollback**, the task finishes it.

TRUNCATE ends with a commit of its own. A dropped call is undone if it hasn't come to
the commit, and finished otherwise. If the commit fails, the whole transaction is rolled
back. If that fails, too, nothing can be committed any more.

The task needs a runtime even if the caller has none. The engine keeps a handle of
the runtime it was started in.

Row operations work in the same way (#363).

### Crash

At the start, in this order:

1. The log is applied, as today.
2. Transactions that are marked as DDL are rolled back, before anything else uses
   the dictionary. The undo of a row loads its table by id if it isn't cached. If
   that fails for another reason than "there is no such table", the start fails.
3. The dictionary is loaded.
4. Files with temporary names are renamed or deleted.
5. The pending rows go to the background task. They are found with one lookup for
   table id 0. Nobody has to wait for this work, because it blocks no name.

With `force_recovery` above 0, steps 4 and 5 are left out.

**The mark in the undo log** changes in two ways. It no longer names a table: its
table id is 0, because steps 2 to 5 need none. It is also written into undo logs
that already exist when the first DDL statement of a transaction runs. Recovery
accepts it from either of the two logs. Today a transaction that changed a row
first isn't recognised, and `index_create` never sets a mark.

## The dictionary cache

**Dropped tables.** A dropped table stays in the cache under its id until its trees
are freed, with a flag. Rollback and purge still find it. Lookups by name don't, so
the same transaction can create a new table with that name.

**Undo.** The transaction remembers which tables its DDL touched. After rows of a
system table are undone, these tables are loaded again from the system tables,
together with their constraints. The object that is shared by all versions of a
definition stays, because it counts the open handles. A table that has no row any
more is removed.

This also happens in the middle of a rollback, before the next row of a user table
is undone. Take a transaction that inserts a row and then creates an index. When
the undo reaches the row, the index is gone, and the undo must not look for it.

**Other transactions.**

- They can't open a table or an index with uncommitted DDL. They get
  `DB_TABLE_NOT_FOUND`.
- Only one transaction at a time can have uncommitted DDL. `schema_lock_exclusive`
  takes a new DDL lock together with the latch. Both are given back in
  `schema_unlock` and during a wait for a table lock. Once the transaction has
  changed something by DDL, it keeps the DDL lock until it ends. Others wait for it
  in `schema_lock_exclusive`, at most for `lock_wait_timeout`.

Without that lock, two such transactions can wait for each other's rows in the
system tables while one holds the latch. The latch alone isn't enough, because it
is released during each wait for a table lock.

## The statements

"Before" means that a crash leaves the state before the statement. "After" means
that the statement is complete, except for work that the next start does.

### CREATE TABLE

| Step | Crash after it |
|---|---|
| 1. Take a table id and, with a file, a space id. | Before. The ids are lost. |
| 2. Create `#ddl-<id>.ibd`; sync the file and its directory. | Before. The start deletes the file. |
| 3. Insert the rows of the table and its columns. | Before. |
| 4. For each index: insert its rows, then create its tree and write `PAGE_NO`. | Before. The undo frees the trees. |
| 5. Commit. | After. |
| 6. Rename the file to `<table>.ibd`. | After. |

Tree and `PAGE_NO` must be written in one mini-transaction, as in 1.0.6. Today
there are two, and a crash between them leaks the pages.

### DROP TABLE

| Step | Crash after it |
|---|---|
| 1. Lock the tables that this table references in S mode, then the table itself in X mode, until the end of the transaction. Check the constraints, except those of tables that this transaction has dropped. | Before. |
| 2. Delete the rows of the table. Move its rows in `SYS_INDEXES` to table id 0. With a file, only the one of the clustered index is moved and the others are deleted. | Before. |
| 3. Commit. | After, with pending rows. |
| 4. When no handle is open: free each tree, or delete the file. | After. What is left is done at the next start. |
| 5. Delete the pending rows. | After. |

The S locks in step 1 are for foreign keys. Without them, another transaction could
delete a referenced row while the child is hidden, and then the drop is rolled
back. The API can't create foreign keys yet.

An earlier version of this design took no lock on the table itself, as in 1.0.6:
others could still change rows through open cursors. That was wrong. The table has
no foreign keys while it is dropped, so that a rollback brought back rows that
nobody had checked. And the undo after a crash goes backwards: it reached the rows
that the transaction itself had changed after its DROP before those of the system
tables, found no table, and left the changes in. With the X lock nobody else can
change the table, and the transaction gets `DB_TABLE_NOT_FOUND` for a change or a
locking read after its own DROP. Whoever has waited for the lock looks again
whether the table is there.

A lock wait gives the schema latch away. Meanwhile the table can get another
foreign key, or a parent another name. So after every wait the constraints are read
again, until all locks are there. The parents come first, because a cascade locks
them in this order, too.

One deadlock is left. A transaction drops a child, which locks the parent in S mode.
Somebody else waits to change the parent. Then the transaction drops the parent,
too, and its X request has to wait behind the other one. One of them gets
`DB_DEADLOCK`. DROP DATABASE of both doesn't have this.

This is done (#366). If the file can't be deleted, the drop is committed all the
same. The pending row stays, and the next start tries again. The space id in that
row isn't used again before.

### TRUNCATE

TRUNCATE is a CREATE and a DROP under one name.

| Step | Crash after it |
|---|---|
| 1. Lock the table in X mode, as today. | Before. |
| 2. Create the new file, if the table has one. | Before. The start deletes it. |
| 3. Give the table new ids for itself and its indexes, and create empty trees. | Before. |
| 4. Turn the old rows of `SYS_INDEXES` into pending rows, as in DROP TABLE. | Before. |
| 5. Commit. As in 1.0.6, TRUNCATE commits the transaction itself. | After. |
| 6. Delete the old file or free the old trees, then rename the new file. | After. |

This is done (#366). An open cursor keeps the old trees, as after DROP TABLE, until it
goes to the new table or is closed.

The index ids are new too. Otherwise two truncations in a row would need the same
pending row while a cursor is still open.

### RENAME TABLE

| Step | Crash after it |
|---|---|
| 1. Check that the directory of the new name exists. Update the rows of the table and its constraints. | Before. |
| 2. Commit. | After. |
| 3. Rename the file. | After. The start does it if it is missing. |

If the wanted name belongs to the file of another table, as when two tables swap
names, that file first gets its temporary name.

### CREATE INDEX

| Step | Crash after it |
|---|---|
| 1. Lock the table in S mode until the end of the transaction, as today. | Before. |
| 2. Insert the rows, create the tree, fill it. | Before. The undo frees the tree. |
| 3. Commit. | After. |

If the build fails, only this statement is undone. Today the clean-up commits the
whole transaction. One case stays as in 1.0.6: a unique index over duplicate rows
is created and left empty.

### DROP INDEX

| Step | Crash after it |
|---|---|
| 1. Lock the table in X mode until the end of the transaction. | Before. |
| 2. Delete the rows of its fields. Move its row to table id 0. | Before. |
| 3. Commit. | After, with a pending row. |
| 4. When no handle is open: free the tree and delete the pending row. | After. |

This is done (#427, #366). Until the commit the index stays in the cache, marked as
dropped. Statements leave it alone, but purge still removes entries from it, and
the rollback of older changes undoes them there. Otherwise it would not have the
rows of the table after a rollback.

The lock is new. It keeps others from writing rows without the index, which a
rollback would bring back incomplete. It also makes sure that nobody else has
locks on the pages of the index. The commit in the middle of the statement goes
away.

### DROP DATABASE

All tables are dropped in one transaction, as today. A crash before the commit
leaves all of them, and after it none. The statement no longer waits for open
cursors, but for the locks of others, as DROP TABLE does. It locks the tables in X
mode, parents before their children, and each only once, so that a cascade that
waits meanwhile is no deadlock. This is done (#366).

After the commit it deletes the files and then the directory. A cursor can keep a
file for long, and the process can die in between. So the directory has a pending
row of its own: `TABLE_ID = 0`, no fields, and the name of the database as `NAME`.
It is worked off after the files. If the directory isn't empty then, and no other
file is still to be deleted, somebody uses it again, and it stays. Creating the
database again deletes the row first.

## Readers with an older view

A read view alone never needs the tree of a dropped table, because a table can't
be opened after the drop, whatever the view. Only an open cursor needs it, and
that is what the handle count says. So the work waits for handles, not for views
or for purge.

| Cursor opened before | Reads | Writes |
|---|---|---|
| DROP TABLE | Go on until the cursor is closed, as in 1.0.6. | `DB_TABLE_NOT_FOUND` |
| TRUNCATE | The position is gone. Positioned anew, the cursor reads the new table, as today and in 1.0.6. | Go to the new table, as today. |
| DROP INDEX, cursor on that index | `DB_TABLE_NOT_FOUND`. | Not affected. |

A move from the old position gets `DB_RECORD_NOT_FOUND`, and a cursor on a dropped
index an error, because the scan would miss rows. The old tree still
has to wait for the handle, since an operation may be inside it at that moment.

Reads as of a past LSN keep their checks. After a TRUNCATE the new definition
carries the LSN of the commit, and earlier reads return `DB_MISSING_HISTORY`.

Purge skips undo records whose table is no longer cached. That is right after the
commit, because the whole tree goes away. Before the commit the table is still
cached, so purge does its work, which a rollback needs.

## The mode without a log

The statements and their order are the same; the flushes do nothing. Rollback,
savepoints, errors and dropped futures work in full. So does a clean shutdown:
pending rows that still wait for a cursor are done at the next start.

After a crash this mode promises nothing, and this doesn't change that. The files
can be ahead of the system tables. A table can then be there without its file, as
today.

## Databases written before

- **They open, and no conversion is needed.** The formats of the rows and pages
  don't change.
- **After a crash of an older version**, a mark in the undo log has a table id
  that isn't 0. The clean-up of today stays for these. So does the one for indexes
  with a temporary name.
- **Tables that are damaged already** stay damaged. `table_drop` and
  `database_drop` accept them, so that their names become free, and a rollback
  brings back what was there. They refuse a table that another one refers to, as
  for a healthy table, and one on which a recovered transaction has a lock: its
  undo would take the table for dropped. What the damaged rows say about pages
  proves nothing. So only the rows go, and pages in the system tablespace stay
  allocated for good. The file is deleted only if the open tablespace with its
  id has the name of this table, and no other table names that id. A warning
  says what stays. The same goes for a table that can be loaded, but whose rows
  name the file or an index of another table. A definition that can't be read at the moment isn't damaged.
  A start drops no table for that, and none whose file is missing.
- **Files left behind by an older version** have no temporary name and are never
  deleted. If such a file has the name of a new table, that table keeps its
  temporary file name.

The other direction works after a clean shutdown with no work left. An older
version, or the C library, ignores pending rows, so their space is lost. After a
crash in the middle of a DROP, neither may open the database: their undo would
free the trees of the table that comes back.

## Differences from 1.0.6

The original C programs and `api_diff` never roll back a DDL that succeeded, and
never unlock the schema while one is uncommitted. I read their calls, but didn't
run them for this design.

| | 1.0.6 | Here |
|---|---|---|
| DROP TABLE with an open cursor | The table can be found until the cursor is closed. A second drop returns `DB_TABLESPACE_DELETED`, or `DB_SUCCESS` once the cursor is closed. | The table is gone at the commit. A second drop returns `DB_TABLE_NOT_FOUND`. (done) |
| Such a drop, then a crash or a rollback | The table is still there after a crash. A rollback doesn't stop the drop. | It stays dropped after the commit, and comes back with a rollback. |
| Rollback of DDL | Leaves damaged tables | Restores everything |
| DROP TABLE and DROP DATABASE of a table that others have changed | Take no lock, and throw the locks of others away | Wait for the end of the others, with an X lock on the table that is kept until the end (done) |
| DROP INDEX | Commits the transaction, takes no lock | Doesn't commit, and can wait for a table lock (done) |
| `ib_schema_unlock` after DDL | Lets other DDL start | Other DDL waits until the transaction ends |

Effects on the tests:

- `drop_open` in `api_diff` goes to `EXPECTED_DIFF`. Its later calls look for the
  table that was dropped.
- `ib_mt_drv` drops tables while other threads change them. It accepts neither
  `DB_LOCK_WAIT_TIMEOUT` nor `DB_DEADLOCK` from a drop, but its transactions are
  short, and it drops one table in each, so that it gets neither.
- `ib_mt_drv` and `ib_mt_stress` accept `DB_TABLE_NOT_FOUND` from a drop. They
  assert that `ib_schema_lock_exclusive` succeeds. So a TRUNCATE that waits for its
  table lock must not keep the DDL lock, as described above.
- `c_oracle_dict_ddl` calls the dictionary layer directly and has to use the new
  commit. Its crash test looks for `rs/x.ibd`, which will have a temporary name.
  It covers only CREATE, which the C library can still roll back.
- These tests assert the present behaviour and change with the step that changes it:
  `rollback_of_create_table` and `crash_during_drop_index_drops_the_temp_index`.
  Those for DROP TABLE have changed with step 11.

## Costs

None of this is measured.

- **DROP** writes one more row for each tree, and deletes it later in a second
  transaction. That one needs no flush.
- **CREATE and TRUNCATE** with a file rename it once and sync the directory twice.
  CREATE and RENAME sync it once today, and TRUNCATE twice.
- **Commits with DDL** always flush the log, and include the time to delete files.
  Today the statement takes that time.
- **Space** comes back after the commit, not during the statement. A cursor that
  is never closed keeps it until the next start.
- **Rollback** takes the dictionary latch in shared mode for each row.
- **DDL transactions** run one after the other, also after `schema_unlock`.

## Tests

The ids are those of the scenario list for
[#338](https://github.com/inno-rs/embedded_innodb/issues/338). "Crash at each step"
means one run for every row in the tables above.

| Scenario | Test |
|---|---|
| N1, N3 | The three tests of #346. Drop three tables in one transaction and crash: all are whole. |
| N3 | Change a row before and after each kind of DDL, and crash: neither row is there. The case that is new above is one of them. |
| N4 | Savepoint, each DDL, rollback to the savepoint, commit, restart. The cache, the system tables and the files agree before and after the restart. |
| N2, N5, H31 | Let each I/O of a statement fail in turn, then commit: the statement has done nothing. |
| F9, B18, C6, C7, C11 | Each DDL, then a rollback, and the same with a crash. Then use the old and the new name. |
| F4, F5, B17 | Drop the future at every poll, then commit: the statement has done nothing. |
| F2, F3 | Drop the future of a commit or rollback with DDL: it is finished, and the locks are gone. |
| C1 to C4, C9, B9 | CREATE and DROP with a crash at each step, with and without a file. The name can be used again. |
| C8, C10, I2, I8, B11 | TRUNCATE with a crash at each step: the table is whole or empty. |
| C12, C13, B5, A4 | DROP INDEX with a crash at each step, a rollback, and a cursor on the index. |
| C14 | A second crash during the clean-up at the start. |
| C15 | Drop the table with the highest space id while a cursor is open, crash, create a table: it has another space id. |
| A5, B4 | Undo of rows while the table is dropped: a Shuttle model of the latch, the undo and the drop. |
| A6, B8 | A refused drop while another transaction rolls back: all its rows are undone. |
| A16, A19 | Cursors and past reads during TRUNCATE and DROP INDEX. |
| A25, A26 | DROP DATABASE with an open cursor, and with a CREATE in the same database at that moment. |
| B-1 to B-9 | Drop with an open cursor, create the name again, use both. Close, restart or roll back at different points. |
| B10, H21 to H23, B24 | Rename a file while its pages are written. A foreign file with the wanted name is kept. |
| H24, I6 | Deleting a file fails: the commit returns `Ok`, and the next start deletes it. |
| N6, N8 | A second DDL transaction, and an open of the new name, while the first is uncommitted. |
| New | A database from before this change, with unpurged TRUNCATEs and with crashes in each DDL, opens as described. |
| New | The mode without a log: rollback of each DDL, then a clean restart with work left. |

After each of them, `fsp_validate` and `btr_validate_index` pass, and no file and no
pending row is left that has no reason to be there. `power_failures_with_random_ddl`
mixes these statements at random in transactions on the simulated machine, also on tables
with foreign keys. A constraint is added in a transaction of its own, and a DROP DATABASE
has one as well. A TRUNCATE can come after other statements, and ends the transaction.

## Steps

Each step can be merged alone and leaves the tests green.

1. **Fix 1 of #346** and its tests. Done (#349).
2. **Files:** a rename keeps the object of the space, so that a page write that is
   under way counts for the next sync. It never overwrites a file. Creating,
   renaming and deleting sync the directory. Done. Until step 10, a rollback and
   the start also give a file the name of its table, if that name is free.
3. **Tree and `PAGE_NO`** in one mini-transaction. Done.
4. **Rollback takes the dictionary latch** in shared mode for each record, or uses
   the one its transaction holds. Done.
5. **Recovery of DDL transactions** (after 1): mark existing undo logs, mark
   `index_create`, read the mark from both logs, load tables during the undo. This
   fixes the surviving row, so it should come early. Done.
6. **The cache after a rollback** (after 4 and 5): remember the touched tables, load
   them again, hide uncommitted tables from others, and release the latch after the
   rollback. Done.
7. **The DDL lock** (after 6). Done.
8. **Errors and dropped futures** (after 6): roll back the statement, run DDL in a
   task. Done for CREATE TABLE, RENAME, CREATE INDEX and DROP INDEX (#366), and
   with steps 11 and 12 for the drops and TRUNCATE.
9. **Pending rows, with DROP INDEX as the first user** (after 5, 6, 7): the exception
   in the undo, the end of the commit, the background task, the scan at the start.
   Done.
10. **Temporary file names** for CREATE, and RENAME after the commit (after 2, 6 and 9,
    whose commit steps it uses). Done.
11. **DROP TABLE and DROP DATABASE** with pending rows, and cursors on dropped tables
    (after 3, 8, 9, 10). The two ignored tests of #346 pass. Done.
12. **TRUNCATE** (after 11). Done.
13. **Clean up** (after 12): remove the writing of table ids into the mark, and let
    `table_drop` accept damaged tables. Done.

Steps 2, 3, 4 and 5 don't depend on each other.

## Questions for the owner

1. **Should a dropped table disappear at the commit, even if a cursor has it open?**
   This differs from 1.0.6 and changes one test against it. *Recommendation: yes.*
   Keeping the old behaviour needs a second kind of drop that can't be rolled back
   and is lost in a crash.
2. **May a second DDL transaction wait for the first after `schema_unlock`?** A program
   with two of them in one thread gets `DB_LOCK_WAIT_TIMEOUT`, where 1.0.6 went on.
   *Recommendation: yes.*
3. **May DROP INDEX wait for a table lock, and no longer commit the transaction?**
   *Recommendation: yes.* Both are needed for a rollback. Decided, and done.
4. **Should TRUNCATE still commit its transaction?** With this design it could be
   rolled back like the others. *Recommendation: keep the commit for now.* The
   comparison with the C library checks it, and it can change later without a new
   format.
5. **What should a dropped future of a DDL statement do?** It can undo the statement
   or finish it. *Recommendation: undo it.* The caller never saw an `Ok`.
6. **May we give up opening our crashed databases with the C library or an older
   version?** *Recommendation: yes*, for a crash in the middle of DROP or TRUNCATE.
   Clean shutdowns stay compatible.
