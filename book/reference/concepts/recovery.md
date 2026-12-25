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

After this, the database is open for business. Embedded InnoDB exposes
`ib_cfg` options to control the recovery behaviour (for example
`force_recovery` levels that skip phases on a badly damaged database). This port
accepts every level but so far acts on three: any level keeps tables whose
definition fails to load, level 4 and up stop insert buffer merges, and level 6
starts even if the log at the last checkpoint is missing.

Without level 6, such a start fails with `DB_CORRUPTION`. The log is always
durable up to a checkpoint before the checkpoint is written, so if it is missing
there, it was overwritten or damaged, and committed changes can be lost. 1.0.6
prints an error and goes on with an empty log.

## What this means for the port

Crash recovery is the final integration test of everything below it: redo record
formats, mtr atomicity, the WAL rule in the flusher, the doublewrite buffer,
undo, and lock reconstruction. That is why the roadmap builds it only after those
layers are solid, and why the conformance suite includes `ib_recover.c`.
