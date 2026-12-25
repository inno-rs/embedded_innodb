# Crash recovery

The chapter [After the crash](../recovery.html) shows this in motion.

After a crash the data files contain a mix of up-to-date pages, stale pages and
possibly torn pages, and the redo log contains everything since the last
checkpoint. Recovery restores a consistent, committed state in several phases.

## 1. Find the checkpoint

Read both checkpoint slots in the header of the first log file and pick the valid
one with the higher checkpoint number. It gives the checkpoint LSN and the
corresponding byte offset in the log files.

## 2. Doublewrite restoration

If the log has records after the checkpoint, the database was not shut down
cleanly. Before any redo is applied, scan the doublewrite buffer. For every page
in it, if the copy in the data file is corrupt (bad checksum or LSN mismatch
between header and trailer), overwrite it with the doublewrite copy.

## 3. Scan and parse redo

Read log blocks from the checkpoint onward, verifying block checksums and header
numbers, until reaching the end of the valid log. Parse the stream into records
and group them by mtr: a multi-record mtr is only accepted once its
`MLOG_MULTI_REC_END` is seen, so a half-written mtr is discarded. Records are
stored in a hash table keyed by `(space, page_no)`.

## 4. Apply redo

For each page with pending records, read it and apply, in LSN order, only those
records whose LSN is greater than the page's own LSN (`FIL_PAGE_LSN`). This makes
redo application idempotent. Pages whose first record is an
`MLOG_INIT_FILE_PAGE`/page-create need not even be read. Applied pages are
dirtied and flushed normally.

File operations (`MLOG_FILE_CREATE`, rename, delete) are parsed and skipped, as in
1.0.6; only a backup tool (`ibbackup --apply-log`) replays them.

## 5. Roll back incomplete transactions

With pages now consistent, read the transaction system and the rollback segment:
any transaction whose undo log is in *active* state did not commit. Rebuild those
transactions in memory, reacquire their implicit locks, and roll them back using
their undo logs. Transactions in *prepared* state (XA) are left for the user to
resolve. Committed transactions' leftover undo goes to purge.

After this, the database is open for business.

## Opening a damaged database

The variable `force_recovery` leaves out steps that a damaged file makes
impossible, so that the rest of the data can be read and saved. Use the lowest
level that opens the database, on a copy of the files. Each level includes those
below it.

| Level | What it leaves out | Use it when |
|---|---|---|
| 1 | A damaged index or BLOB page is read as far as possible. Recovery passes over damaged pages and `.ibd` files that can't be read. While such a file can't be read, nothing is purged and no transaction is rolled back. Prepared transactions are rolled back. Tables can't be renamed. | a page of a table is damaged |
| 2 | Purge, insert buffer merges and dropping tables in the background, also at the shutdown | purge meets a damaged undo log |
| 3 | The rollback of transactions that were open at the crash | the rollback fails |
| 4 | The insert buffer. Secondary indexes lack the rows that are still buffered, so read by the clustered index. No changes are allowed. | the insert buffer is damaged |
| 5 | The undo logs. Every read sees the newest version of a row, also of transactions that never committed. | an undo log or a rollback segment can't be read at the start |
| 6 | The redo log, and with it all recovery. No file is written. | the log is damaged or missing |

**After level 3, 4, 5 or 6, a normal start does what was left out,** if the files allow
it. A transaction that isn't rolled back keeps its undo log, and at level 3 also its
locks: others can't change its rows and don't see its changes. So it is never taken for
committed. Up to level 5 the engine applies the redo log and writes a checkpoint as
usual. At level 6 it writes none, because the next normal start still needs the old one.

**A damaged page is never written.** Reading it at level 1 skips the records that make
no sense, and those that can't be reached any more. A change of the page fails with
`DB_CORRUPTION`, because with a new checksum it would look sound. Pages with undo logs or
the space management are errors at every level. To get rid of the
damage, copy the rows into a new table.

The levels do the same as in 1.0.6, with these exceptions:

- **From level 4 on, changes fail with `DB_READONLY`.** 1.0.6 allows them at every level.
  But a page that is changed without its buffered rows, or over the changes of an open
  transaction, may not fit what a later normal start brings in. MySQL refuses changes
  from this level on since 5.6. The engine itself doesn't roll back DDL then, either.
- **At level 6, 1.0.6 starts a new log over the old one.** What was only in the old log is
  lost then.
- **1.0.6 writes damaged pages** with a new checksum when something changes them.
- **The log is written every second at level 2, too.** 1.0.6 does that in the task that it
  stops.
- **A new database ignores the setting**, because there is nothing to recover.

Without level 6, a start fails with `DB_CORRUPTION` if the log at the last checkpoint
is missing. The log is always durable up to a checkpoint before the checkpoint is
written, so then it was overwritten or damaged, and committed changes can be lost.
1.0.6 prints an error and goes on with an empty log.

## What this means for the port

Crash recovery is the final integration test of everything below it: redo record
formats, mtr atomicity, the WAL rule in the flusher, the doublewrite buffer,
undo, and lock reconstruction. That is why the roadmap builds it only after those
layers are solid, and why the conformance suite includes `ib_recover.c`.
