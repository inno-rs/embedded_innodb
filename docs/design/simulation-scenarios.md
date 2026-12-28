# Scenarios for simulation testing

This is the catalogue of situations in which the engine could go wrong: which operations, threads or failures meet, what must hold, and whether a test covers it today (#338). The scenarios are in five files, one for each part of the engine and one for what falls between them:

- [Log, recovery and files](simulation/log.md)
- [Transactions, locks, old versions and purge](simulation/transactions.md)
- [Trees, buffer pool, space and insert buffer](simulation/trees.md)
- [Tables, startup, shutdown, the API and I/O errors](simulation/tables.md)
- [Between the parts](simulation/between.md), with a matrix that names the scenarios for every pair of activities

Scenario ids are unique only within a file, so refer to one as `log A7` or `trees G2`. A few situations touch two parts and are in both files.

## Coverage

As of 27 December 2026:

| File | Scenarios | Covered | By luck | Known bug | Decided | None | High risk |
|---|---:|---:|---:|---:|---:|---:|---:|
| Log | 97 | 97 | 0 | 0 | 0 | 0 | 66 |
| Transactions | 115 | 107 | 0 | 0 | 8 | 0 | 72 |
| Trees | 145 | 130 | 0 | 0 | 15 | 0 | 83 |
| Tables | 159 | 153 | 0 | 0 | 6 | 0 | 102 |
| Between | 20 | 18 | 0 | 0 | 2 | 0 | 10 |
| **Sum** | **536** | **505** | **0** | **0** | **31** | **0** | **333** |

- **Covered** means that a test produces the situation on purpose and checks the rule.
- **By luck** means that a test can run into it, but nothing makes it happen, and nothing tells whether it did.
- **Known bug** means that an ignored test shows the engine failing.
- **Decided** means that the scenario gets no test of its own, and the entry says why.

The lists were made by reading the code. Some "covered" and "by luck" entries refer to the power failure tests of #310. The pure page and record code was only searched for waits, locks and panics, so its behavior on damaged pages is not in the lists.

## Suspected bugs

Each file also lists suspected bugs. **A suspicion is not a bug until a test shows it.** Several lists may name the same one. Confirmed so far (the issue says whether a bug is fixed):

| Bug | Where | Issue |
|---|---|---|
| Updates and deletes through a cursor older than an index don't maintain the index | tables B2 | #344 |
| An insert that waits behind the creation of an index misses the index | tables B3 | #344 |
| A queued drop deletes a new table of the same name | tables B1 | #344 |
| A crash after dropping one table and indexing another deletes the second one | between R1 | #346 |
| A crash after dropping two tables leaves the second one damaged | between R3 | #346 |
| A savepoint rollback over a drop leaves a damaged table | between R4 | #346 |
| A rollback step that fails or is dropped is never repeated | transactions B2, tables B20 | #353 |
| A dropped commit or rollback leaves a transaction that nobody can end | transactions B4, tables B16 | #353 |
| A dropped statement can be committed half done, or leaves a page half changed | transactions B1, B3, trees X9, tables B15 | #353 |
| The page write of a cancelled flush can overwrite a newer page | trees X1, log 1 | #353 |
| A cancelled `drop_space` leaves a page latched | trees X10 | #353 |
| Confirmed commits are lost if the log goes on in the next file, and other bugs in a power failure | log | #351 |
| With several rollback segments, purge frees an undo log that it has not read | transactions B16 | #339 |
| A crash while the start finishes an interrupted drop leaves a table that can't be opened | between N3, transactions T-X13, tables C14 | #346 |
| Others can insert into a gap that is locked in S mode, once the next record is removed | transactions B5 | #338 |
| Others can insert at the end of every leaf page that a locking scan has read | transactions B6 | #338 |
| The rollback of an insert over a deleted row can remove the row of somebody else | transactions B12 | #338 |
| A reader without a view can read an undo page that purge has freed | transactions B13 | #338 |
| With a full log, a commit and a writer wait for each other for ever | between R5 | #338 |
| An undo page is lost at each small commit while 500 undo logs are open | transactions B17 | #338 |
| A transaction keeps the schema latch while it waits for a row lock | between R6 | #338 |
| A foreign key check waits for the schema latch of its own transaction | between R7 | #338 |
| A scan by a prefix index on an off-page column misses rows | between R9 | #338 |
| A saved cursor position fits by accident after its page came back in another frame | trees X3 | #338 |
| Purge waits for the old page of its cursor, which belongs to another index now, and deadlocks with a merge | trees G7 | #308 |
| A task can wait for the page that took the frame of the one it wants | trees X7 | #338 |
| The rollback of a large value fails if its first page was never written | trees X8 | #353 |
| In a full tablespace, the insert of a large value can't be rolled back | trees X8 | #338 |
| Transaction ids can be given out twice after a crash | transactions B14 | #338 |
| Committed rows are lost in a crash if the table was renamed to a name without a database | tables C22 | #366 |
| Row ids can be given out twice after a crash, if many inserts wait at once | transactions T-S17 | #338 |
| Calls that run when a shutdown begins change pages after its last checkpoint | tables D11, transactions T-C16 | #338 |
| Reads that run when a shutdown begins miss rows that are in the insert buffer | tables D11 | #338 |
| A shutdown waits for ever if an idle transaction keeps the schema latch | tables D9 | #338 |
| Two processes, or two engines in one process, can open the same database | tables B6 | #338 |
| Two threads in `ib_startup` start two engines | tables B21 | #338 |
| After a failed page write, the copies of torn pages in the doublewrite buffer can be overwritten | log C5 | #366 |
| A page that was written in part because the disk was full stops every start | tables H15 | #366 |
| If a half merged page can't be written, rows are missing in it | trees X4, tables H5 | #366 |
| After an error in the middle of a mini-transaction, half of its change stays, in memory and in the log | trees X2, tables B15 | #366 |
| A statement with a failed read can be committed half done; a failed commit leaves its transaction open | transactions B11, tables F10 | #366 |
| The purge task of an engine that is dropped without a shutdown never ends | tables D8 | #366 |
| With `flush_log_at_trx_commit=0`, commits return Ok after the log has failed | log A8 | #366 |
| A page write that meets a rename of its table is never synced, or fails | tables B24, log I4 | #338 |
| A value larger than the log overwrites log that recovery needs, and committed rows are lost | trees X6 | #366 |
| After a crash, an undo log with an empty last page is taken for empty, and its changes stay | between R8 | #366 |
| One recovered transaction that can't be rolled back stops the others | transactions B10 | #366 |
| A failed read of a table's definition makes its uncommitted rows permanent | tables B12, D5 | #366 |
| Purge ends for good at its first error, and passes that record over | transactions B8, tables B14 | #366 |
| A dropped or failed purge batch stops the truncation of the history | transactions B9 | #366 |
| After a failed read of an undo page, purge or a rollback removes an index entry that a reader needs | transactions B7 | #366 |
| Many changes at once overwrite log that recovery needs | log B6 | #366 |
| The engine panics when it frees an undo log of about 700 MB or more, and again at each start | log A16, transactions T-P15 | #366 |
| A merge that finds no free frame leaves committed rows out of an index | trees X4 | #427 |
| A statement that finds no free frame is not undone, and half of it can be committed | tables B19 | #427 |
| Many merges of the insert buffer overwrite log that recovery needs | trees X6, K16 | #338 |
| A change that runs during a DROP INDEX writes into the freed tree | tables B5 | #427 |
| DROP DATABASE fails while a foreign key check uses one of its tables | tables A13 | #427 |
| An index that is built during the rollback after recovery lacks rows | tables D7 | #366 |
| A change through a cursor that has read without a lock overwrites one that isn't committed | transactions T-L19 | #427 |
| A cursor on a dropped index misses rows without an error | tables B5 | #427 |
| `ib_shutdown` during `ib_startup` says `DB_SUCCESS`, and the engine runs on | tables G2 | #427 |
| A transaction of an engine that was shut down writes into the next one, and nothing can undo it | tables G4 | #427 |
| A rename replaces a file that belongs to no table | tables H23 | #427 |
| After a rename that a crash undid, the table can't be renamed | tables B10 | #366 |
| A change that waits behind a TRUNCATE goes on in the old table, and its rollback is lost | tables A16 | #427 |
| Others don't wait for the index entries of a row that was deleted and inserted again | transactions B18 | #427 |
| A merge with an empty page can lead to a deadlock that nobody notices | transactions B19 | #427 |
| An old index entry seems to belong to a new row with the same key | transactions B20 | #427 |
| The rollback of a dropped transaction that finds no free frame is never repeated | trees L5 | #366 |
| A commit that finds no free frame leaves a transaction that nobody can end | trees L5 | #366 |
| The rollback after a recovery that finds no free frame is never repeated | tables H29 | #366 |
| With `vmcache`, tasks that compete for the last free frame can run for ever | trees L5 | #366 |
| The free bits promise room that a record has taken, if the bitmap page can't be read | trees K11 | #366 |
| A rollback and purge both leave an old index entry | transactions B21 | #427 |
| After a failed fsync another one succeeds, and changes that were confirmed are lost | log 6, tables B22, trees X5 | #366 |
| A refused start creates the log file that is missing, and the next start goes on without the commits in it | log F3 | #366 |
| Without a redo log, a start accepts a database after a crash or a failed flush, and a change between the two modes loses commits | log H1, H3 | #366 |
| An old copy in the doublewrite buffer replaces a torn page, after the engine has run without the buffer | log C10 | #366 |
| After a shutdown whose caller dropped it, a second one returns Ok, but nothing was written | log G3, tables D15 | #366 |
| After a panic in a read or in the flusher, a shutdown never ends | trees X11 | #366 |
| A dropped read of a compressed page loses a block of the pool | trees X10 | #366 |
| If the size of a file is unknown, an extension can cut it | trees J5 | #366 |
| After the runtime that started the engine has ended, a reader waits for ever for a page | between N15 | #366 |
| A full disk is noticed only when the pages are written, after the commit, and the log can die of it | tables B23, H16 | #366 |
| A start that fails while it creates the database leaves files, and every later start is refused | tables D22 | #366 |
| An insert fails because the full insert buffer has entries of a table that is being dropped | trees K13 | #483 |
| A drop and a read both delete the buffered entries of a page, and one of them reports a corruption | trees K9 | #483 |
| After a deletion, a compressed page promises the insert buffer more room than it has, and a buffered row can be lost | trees K11 | #483 |
| A cursor from before a TRUNCATE reads the old rows, or pages of another table | transactions T-R14 | #483 |
| A rename during a foreign key check leaves child rows without a parent | transactions T-S15 | #483 |
| A drop overlooks somebody who begins to wait for a table lock, and the engine panics | transactions T-L12 | #483 |
| A block that is freed at the right moment leaves a chunk without blocks, and the pool has one frame less | trees C13 | #483 |
| A TRUNCATE through a cursor empties another table that got the name during the lock wait | tables A18 | #483 |
| The tree of a dropped index is freed while a cursor is open, if another DDL was undone right after the commit | tables A4 | #483 |
| A data file that is added to the system tablespace is never used | log F5, tables D4 | #483 |
| After a failed read, a cached undo segment is lost until the next start | transactions T-C18 | #483 |
| A dropped `trx_begin_at_lsn` can leave a transaction that nobody ends | transactions T-R15 | #483 |
| A tablespace that the vm pool has no address space for grows at the second attempt | trees E6 | #483 |
| A tree that gets only its first segment leaves two pages behind | trees H9 | #483 |
| A read that meets the drop of its tablespace panics, and its frame stays latched | tables A10 | #483 |
| After a DROP INDEX, a foreign key without another index isn't checked any more, and nobody gets an error | tables A27 | #483 |
| After a DROP INDEX, a foreign key from a column to itself refuses new values, and is gone after a restart | tables A27 | #483 |
| Another index takes over during a foreign key check, and a child stays without a parent, or an insert fails | tables A28 | #483 |
| A power failure during a TRUNCATE loses the table | tables C8 to C10, B11 | #366 |
| A failed read during a drop in the background can leave the file of the table | tables B-7 | #366 |
| A shutdown doesn't report a panic in the insert buffer's task or in the one that drops tables | tables E3 | #483 |
| A transaction that has read rows of a lost commit commits with Ok | tables F13 | #483 |
| A DROP whose file can't be deleted leaves a table that nobody can use | log I6 | #366 |
| A power failure during a DROP DATABASE can leave a table that nobody can use | log I9 | #366 |
| After two crashes, recovery applies the log of a dropped table to a new one with the same space id, and the engine can't start any more | tables C15 | #366 |
| An update through a cursor brings back a row that its transaction has deleted, without its index entries | transactions T-S18 | #786 |

## What the missing tests need

Most gaps come from a few missing tools, so these come first:

1. **Cancelled futures.** A wrapper polls an operation `n` times and then drops it, for every `n`. Afterwards the test checks the trees and the rows. It needs no simulator, and it covers statements, commits, rollbacks and DDL. The README promises that dropping an engine future is safe.
2. **I/O errors.** A storage backend fails the nth read, write, fsync or extension, or runs out of space. A failed fsync is reported only once, and the data then counts as clean, as on Linux.
3. **A process kill followed by a power failure,** on the simulated disk. What the process wrote without an fsync survives the kill, but not the power failure. (Done: log E4 and E15.)
4. **Events** (#332), to stop or crash at a named step instead of a random one.
5. **Shuttle below the row layer.** The log, the flush lists, the doublewrite buffer, the page latches, the index latches, the space management, the insert buffer and the dictionary run under Shuttle now.

`src/tests/test0power.rs` lets the power fail many times in one run, at steps that the test chooses, while the engine goes on. Each time another machine starts with the files that are left.

### Left out of the tests that stop at a step

`src/tests/test0steps.rs` has the tests that stop the engine, or let it die, at a named step. These scenarios have events as their tool, but no such test:

- **A crash during DDL, a start, or the creation of files** (tables C14; between N3; log D7, F4, I2, I8). What would break there is recovery, and bugs in recovery are collected in #366. The tests belong to that work.
- **DDL against other sessions** (tables A3, A4, A11, A13, A14, A16 to A19, A21, A22, A25, D7). What matters is who waits for whom, so they belong to the tests of cursors and DDL. For D7, note that recovery gives an open transaction its row locks back, but no table lock.
- **A shutdown while calls run, and a second start** (transactions T-C16; tables D11, D12, D20, G4). They are a task of their own.
- **A full log** (trees D14, log B4) has a rule in `src/tests/test0rules.rs` instead, which checks every run of the simulation. Pages that stay dirty because of I/O errors (trees D14) belong to #366.
- **Large values** (trees I4). They belong to the tests of large values.
- **Not worth a test of their own:**
  - trees J3 and J7: `a_crash_in_a_split_or_a_merge` lets a file grow and frees pages, but no test says that a crash hit exactly these steps. A mistake there loses pages and no rows.
  - trees J3: `a_crash_in_a_split_or_a_merge` lets a file grow, but no test says that a crash hit exactly this step. A mistake there loses pages and no rows.
  - trees L2 is the sum of F6, K3, K6 and K11, which have tests.
  - log A10: the power failure tests check in all modes that only the newest commits of a task are lost. They do not check that the loss covers about a second.
  - between N13: the risk is low, because at worst a deleted row stays in the file, where nobody sees it.

## Rules for a new test

- It produces its scenario on purpose, and checks that the situation really happened.
- It finds a bug that was planted for it. If that isn't possible, the test says why.
- It names the scenario's id, and the catalogue names the test.
- Its hooks don't exist in release builds.
