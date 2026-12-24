# Scenarios for simulation testing

This is the catalogue of situations in which the engine could go wrong: which operations, threads or failures meet, what must hold, and whether a test covers it today (#338). The scenarios are in five files, one for each part of the engine and one for what falls between them:

- [Log, recovery and files](simulation/log.md)
- [Transactions, locks, old versions and purge](simulation/transactions.md)
- [Trees, buffer pool, space and insert buffer](simulation/trees.md)
- [Tables, startup, shutdown, the API and I/O errors](simulation/tables.md)
- [Between the parts](simulation/between.md), with a matrix that names the scenarios for every pair of activities

Scenario ids are unique only within a file, so refer to one as `log A7` or `trees G2`. A few situations touch two parts and are in both files.

## Coverage

As of 24 December 2026:

| File | Scenarios | Covered | By luck | Known bug | None | High risk |
|---|---:|---:|---:|---:|---:|---:|
| Log | 95 | 36 | 16 | 0 | 43 | 65 |
| Transactions | 114 | 54 | 17 | 1 | 42 | 71 |
| Trees | 135 | 49 | 41 | 0 | 45 | 78 |
| Tables | 141 | 36 | 21 | 1 | 83 | 88 |
| Between | 17 | 4 | 0 | 3 | 10 | 8 |
| **Sum** | **502** | **179** | **95** | **5** | **223** | **310** |

- **Covered** means that a test produces the situation on purpose and checks the rule.
- **By luck** means that a test can run into it, but nothing makes it happen, and nothing tells whether it did.
- **Known bug** means that an ignored test shows the engine failing.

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
| A crash while the start finishes an interrupted drop leaves a table that can't be opened | between N3 | #346 |
| Others can insert into a gap that is locked in S mode, once the next record is removed | transactions B5 | #338 |
| Others can insert at the end of every leaf page that a locking scan has read | transactions B6 | #338 |
| The rollback of an insert over a deleted row can remove the row of somebody else | transactions B12 | #338 |
| A reader without a view can read an undo page that purge has freed | transactions B13 | #338 |
| With a full log, a commit and a writer wait for each other for ever | between R5 | #338 |
| An undo page is lost at each small commit while 500 undo logs are open | transactions B17 | #338 |
| A transaction keeps the schema latch while it waits for a row lock (still open for a DDL) | between R6 | #338 |
| A foreign key check waits for the schema latch of its own transaction | between R7 | #338 |
| A scan by a prefix index on an off-page column misses rows | between R9 | #338 |
| A saved cursor position fits by accident after its page came back in another frame | trees X3 | #338 |
| A task can wait for the page that took the frame of the one it wants | trees X7 | #338 |
| The rollback of a large value fails if its first page was never written | trees X8 | #353 |
| In a full tablespace, the insert of a large value can't be rolled back | trees X8 | #338 |
| Two processes, or two engines in one process, can open the same database | tables B6 | #338 |
| Two threads in `ib_startup` start two engines | tables B21 | #338 |
| A page write that meets a rename of its table is never synced, or fails | tables B24, log I4 | #338 |

## What the missing tests need

Most gaps come from a few missing tools, so these come first:

1. **Cancelled futures.** A wrapper polls an operation `n` times and then drops it, for every `n`. Afterwards the test checks the trees and the rows. It needs no simulator, and it covers statements, commits, rollbacks and DDL. The README promises that dropping an engine future is safe.
2. **I/O errors.** A storage backend fails the nth read, write, fsync or extension, or runs out of space. A failed fsync is reported only once, and the data then counts as clean, as on Linux.
3. **A process kill followed by a power failure,** on the simulated disk. What the process wrote without an fsync survives the kill, but not the power failure. (Done: log E4 and E15.)
4. **Events** (#332), to stop or crash at a named step instead of a random one.
5. **Shuttle below the row layer.** The log, the flush lists, the doublewrite buffer, the page latches and the index latches run under Shuttle now. The insert buffer and the space management still use other locks.

## Rules for a new test

- It produces its scenario on purpose, and checks that the situation really happened.
- It finds a bug that was planted for it. If that isn't possible, the test says why.
- It names the scenario's id, and the catalogue names the test.
- Its hooks don't exist in release builds.
