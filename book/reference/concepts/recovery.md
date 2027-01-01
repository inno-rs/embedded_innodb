# Crash recovery

The chapter [After the crash](../recovery.html) explains the idea, and
[When something fails](../failures.html) shows what stops a start. This page has the steps in
their order, and what to do with a damaged database.

## 1. Find the checkpoint

Read both checkpoint slots in the header of the first log file and pick the valid
one with the higher checkpoint number. It gives the checkpoint LSN and the
corresponding byte offset in the log files.

## 2. Doublewrite restoration

If the log has records after the checkpoint, the database was not shut down
cleanly. Before any redo is applied, scan the doublewrite buffer. For every page
in it, if the copy in the data file is corrupt (bad checksum or LSN mismatch
between header and trailer), overwrite it with the doublewrite copy.

Copies that are older than the checkpoint are ignored: the page was durable at the
checkpoint, perhaps with later changes. (1.0.6 restores them.) If a page that the log
changes is corrupt and has no good copy, the start fails with `DB_CORRUPTION`. A page
whose first record is `MLOG_INIT_FILE_PAGE` needs no copy, because the log has all of it.

## 3. Scan and parse redo

Read log blocks from the checkpoint onward, verifying block checksums and header
numbers, until reaching the end of the valid log. Parse the stream into records
and group them by mtr: a multi-record mtr is only accepted once its
`MLOG_MULTI_REC_END` is seen, so a half-written mtr is discarded. Records are
stored in a hash table keyed by `(space, page_no)`.

If the log at the last checkpoint is missing, or if a record makes no sense, the start fails,
see [When the log is damaged](#when-the-log-is-damaged).

## 4. Apply redo

For each page with pending records, read it and apply, in LSN order, only those
records whose LSN is greater than the page's own LSN (`FIL_PAGE_LSN`). This makes
redo application idempotent.

1.0.6 applies the records as pages are read into the buffer pool. This engine applies them
to the files before it has a buffer pool. It writes every page that has records, through
the doublewrite buffer, up to 128 at the same time, even if the page already has all the
changes. If an fsync failed
before the restart, a page can look right in the page cache and never have reached the
disk.

File operations (`MLOG_FILE_CREATE`, rename, delete) are parsed and skipped, as in
1.0.6; only a backup tool (`ibbackup --apply-log`) replays them.

## 5. Roll back incomplete transactions

With pages now consistent, read the transaction system and the rollback segments:
any transaction whose undo log is in *active* state did not commit. Rebuild those
transactions in memory, reacquire their implicit locks, and roll them back using
their undo logs. Transactions in *prepared* state (XA) are left for the user to
resolve. Committed transactions' leftover undo goes to purge.

When a prepared transaction that was recovered commits, purge looks at each record of its
update undo log. While a transaction runs, the engine remembers in memory whether its log
has anything for purge, and a restart loses that. 1.0.6 then assumes that there is nothing:
deleted rows, old entries of secondary indexes and the pages of replaced long values stay
forever. MySQL 5.7 and 8.0 do the same, and MariaDB 10.6 always looks at the log.

Transactions with DDL are rolled back before the database opens, the others in the
background. Until then an open or prepared transaction has `IX` locks on all tables that
it changed, so nobody can create or drop an index on them or truncate them. (1.0.6 has no
such locks.) If a transaction can't be rolled back in the background, the others still are.
After an error that may pass (a failed read, no free frame, a full disk) it is tried again,
at first after a second and later every minute. Otherwise it keeps its locks until the next
start.

All of this needs every table. If an `.ibd` file or a directory in the data directory can't
be read, the start fails with `DB_ERROR`. Otherwise the engine would take the tables for
dropped ones and throw their undo records away. The log of the engine names the file or
directory. A file that isn't there does count as dropped.
[Startup and shutdown](../architecture/srv.md#when-the-start-is-refused) lists all reasons
why a start is refused.

## Opening a damaged database

The variable `force_recovery` leaves out steps that a damaged file makes
impossible, so that the rest of the data can be read and saved. Use the lowest
level that opens the database, on a copy of the files. Each level includes those
below it.

| Level | What it leaves out | Use it when |
|---|---|---|
| 1 | Damaged pages, files that can't be read, and the log behind a damaged record ([more](#what-level-1-does)) | a page of a table or a record in the log is damaged, a file can't be read, or the engine stops soon after each start because the pages of a dropped index can't be freed |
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

**If an undo log can't be read, the way out is a new database.** Its transaction can't be
rolled back, and may have changed any table. So it keeps a lock on all of them, at every
level up to 3. `ib_table_drop`, `ib_table_truncate`, `ib_index_create` and `ib_index_drop`
fail with `DB_LOCK_WAIT_TIMEOUT`, and from level 4 on no changes are allowed at all. Read
the rows, at the lowest level that shows them, and write them to a new database.

**If DDL isn't rolled back, no changes are allowed.** This happens when a file can't be
read, or when the rollback of the DDL fails at level 3. The tables are then as the
unfinished DDL left them and can be read, but changes fail with `DB_READONLY`. Otherwise a
new row would be missing in a dropped index that the next normal start brings back, or be
lost with a new table that it removes.

### What level 1 does

- **Damaged index and BLOB pages are read as far as possible.** A scan skips the records that
  make no sense and those that can't be reached any more, and rows whose old version is
  needed and can't be found. There is a warning for each of them. Recovery passes over
  damaged pages, so they stay without their changes in the log.
- **A damaged page is never written.** A change of it fails with `DB_CORRUPTION`, because with
  a new checksum it would look sound. To get rid of the damage, copy the rows into a new
  table.
- **Files that can't be read are left out,** and what the log has for them is lost. Until a
  start can read all files, nothing is purged and no transaction is rolled back.
- **If a record in the log is damaged,** recovery ends before it.
- **Prepared transactions are rolled back,** if all files can be read. Tables can't be
  renamed.

Pages with undo logs or the space management are errors at every level.

Some damage is too much for level 1:

- **Nothing is left of a page**, not even the number of the next one, or a compressed page
  can't be decompressed. A scan ends there with `DB_CORRUPTION`. A second scan from the
  other end finds the rows behind it.
- **A page of the system tables is damaged.** Tables can be missing then. The log names the
  page once. The rows are still in their files, but the engine can't find them.
- **A damaged BLOB page** gives a value with wrong bytes. Nothing tells you, except a
  warning with the number of the page.

### Differences from 1.0.6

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

### When the log is damaged

Without level 6, a start fails with `DB_CORRUPTION` if the log at the last checkpoint
is missing. The log is always durable up to a checkpoint before the checkpoint is
written, so then it was overwritten or damaged, and committed changes can be lost.
1.0.6 prints an error and goes on with an empty log.

The same happens if a record behind the checkpoint makes no sense, although the checksum
of its block is right. The engine would write its new log over the rest, and all changes
behind the record would be gone. Nothing is changed in the log, so the start can be tried
again. With `force_recovery` 1 or higher the engine goes on with all changes before the
record. 1.0.6 always does that, with a warning.

**A block whose checksum is wrong is not noticed.** It looks like a write that the crash
cut short, and that is where the log ends after every power failure. So if a disk damages
a block in the middle of the log, the start succeeds without the changes behind it, as in
1.0.6.
