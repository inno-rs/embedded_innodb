# Purge

The chapter [Purge](../purge.html) explains the idea. This page has the rules.

This is what purge has to clear away:

- a `DELETE` only sets the *delete mark* on clustered and secondary records,
- an update of a secondary key column delete-marks the old secondary entry and
  inserts a new one,
- update undo records stay around after commit because read views might still
  need older row versions.

## The purge view and history list

Committed transactions' update undo logs are linked into the rollback segment's
**history list** in commit order. Purge creates its own read view, which sees a
transaction only if every open read view sees it. The undo log of such a
transaction is no longer needed by any reader. (1.0.6 copies the *oldest* open
view, which is the same as long as views are opened in the order of time.)

For each such undo record, purge:

1. removes delete-marked secondary index entries that are no longer referenced,
2. removes the delete-marked clustered record if it is still delete-marked by the
   same transaction (i.e. not re-inserted since),
3. finally truncates the history list and frees undo pages.

Physical removal goes through the normal B+tree delete paths, which may merge
pages and must inherit gap locks to the next record.

The background task is woken when 64 more logs are in the history. It also looks by itself
once a second, for the logs that are left, and because a commit may have to wait for a reader
before it can be purged, and the end of that reader wakes nobody.

Purge moves on only when a record is done. After an error the background task tries the
same record again, first after one second, and then after pauses that double up to one
minute. All history from that record on is kept meanwhile, and `max_purge_lag` delays
nobody.

`max_purge_lag` has no upper limit for the delay, as in 1.0.6. If the history list has
`r` times as many logs as the setting allows, each insert, update and delete waits
`(r - 0.5) * 10` milliseconds: 5 to 15 milliseconds at up to twice the limit, but almost
three hours if a limit of 1 meets a million logs. So the limit shouldn't be small. The
statement has no latch and no lock yet while it waits.

### When the history is cut

Steps 1 and 2 are done in batches of about 20 undo pages. 1.0.6 does step 3 after each batch.
But with 64 rollback segments, the logs of a batch are in about 20 different lists, and each
list would be cut for one log. So the background task cuts the history

- after 64 batches,
- as soon as it has read undo pages worth a sixteenth of the buffer pool since the last cut,
  because these pages shouldn't push others out,
- when nothing is left to purge and nobody has woken it for a second,
- and after each batch if `max_purge_lag` is set, because the logs that aren't cut off yet
  count as well.

A slow shutdown and `Engine::trim_history` cut off all that has been purged. After a crash,
the logs that weren't cut off are purged again. Nothing is left to do for them: the rows are
gone or have a newer version, and a table may have been dropped.

### Freeing a large undo log

The undo log of one transaction can have many thousands of pages, and all the log
records of a mini-transaction must fit into half the log buffer. So a large undo
segment is freed in many mini-transactions, as in 1.0.6. Each one frees one extent or
one page. The header page is freed last, in the same mini-transaction that cuts the log
off the history list. After a crash in between, the log is still in the list, and the
next purge frees the rest. The first step also takes away the mark that says that the
log has delete marks, so that this purge doesn't read pages that are already free.

A commit frees a large insert undo log in the same way. Its segment keeps its slot in
the rollback segment until the last step, and the next start looks there for logs to
free. Each step reserves its own room in the redo log and locks the rollback segment
anew, so other transactions can use the segment in between.

### Several rollback segments

There is a history list in each [rollback segment](undo-mvcc.md#rollback-segments).
Purge always takes the log with the lowest *commit number* of all lists. That is the
number that a transaction with changes gets at its commit, and not its id. It only
looks for it below the view's `low_limit_no`: those logs are all in their lists, while
a higher number may be in one list before a lower one is in another. (1.0.6 has no such
limit. With several segments it can cut off a log that it has not purged.)

Each segment has a hint with the number of its oldest log that purge has not read. It
only changes under the segment's mutex, and purge reads it without the mutex. So purge
locks the segments that have something to do, not all of them after each commit.

## Why it matters for compatibility

Purge does not change the on-disk *format*, but it changes on-disk *contents*.
A database left by the C library may contain delete-marked records and a non-empty
history list; this port must read and eventually purge them correctly.

## Keeping and trimming history (extension)

This project can [read as of a past LSN](read-at-lsn.md). For that,
`Engine::set_history_retention` makes purge keep more history than open
transactions need, and `Engine::trim_history(lsn)` (`Srv::trim_mvcc_below_lsn`)
removes the history that only reads before `lsn` need.

The engine keeps the commit LSN of each transaction that wrote something in
memory. For a trim, it builds the read view as of the LSN from this list and
holds it open while the normal purge runs, so purge stops there. The retention
holds such a view all the time. Both are **reader-safe**: purge respects all open
read views, so neither removes history an active consistent read still needs.
