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

While commits wake it, the task leaves the newest 1,000 logs alone. A client that deletes rows
in the order of their key works on one leaf for several hundred rows. Without the distance,
purge removes the first of them while the client still marks the next ones, and the two wait for
each other's latch: the client slept in every third delete. A leaf has room for about 600 of
the smallest rows, so with 1,000 logs the client has moved on. The logs that are left are
purged when no commit has woken the task for a second. A full purge, for example at a shutdown,
leaves nothing, and with `max_purge_lag` there is no distance, because these logs would count
as lag.

Purge moves on only when a record is done. After an error the background task tries the
same record again, first after one second, and then after pauses that double up to one
minute. All history from that record on is kept meanwhile, and `max_purge_lag` delays
nobody.

`max_purge_lag` limits the history when purge can't keep up. The logs that open read views
hold back don't count, because purge can't remove them however long the clients wait. So a
view that stays open for a long time delays nobody, and the history grows until it is closed.
A short view holds back almost nothing. The engine estimates the number: the transaction of
each log has taken an id and a number from one counter, so it is half the distance from the
oldest number that the views still need to the next one.

This differs from 1.0.6, which never delays a statement if any read view is open when a purge
batch begins. That is meant for an old view, but with many clients a short one is nearly always
open, and then the setting does nothing.

`max_purge_lag` has no upper limit for the delay, as in 1.0.6. If the history list has
`r` times as many of the logs that count as the setting allows, each insert, update and delete waits
`(r - 0.5) * 10` milliseconds: 5 to 15 milliseconds at up to twice the limit, but almost
three hours if a limit of 1 meets a million logs. So the limit shouldn't be small. The
statement has no latch and no lock yet while it waits.

**Measured** on 1 January 2027 on a quiet machine, with 12 processors for the program and threads
that update random rows of 1 KB, each in its own transaction. Each number of updates is the
median of two runs of 8 seconds, with both runs in brackets. The sustained rate counts the
time until the history is empty as well:

| Threads | Limit | Updates a second | Sustained rate | Longest history |
|---:|---:|---:|---:|---:|
| 8 | none | 90,583 (90,142 and 91,024) | 70,855 | 301,900 and 414,095 |
| 8 | 20,000 | 64,362 (63,107 and 65,618) | 63,140 | 21,048 and 21,461 |
| 8 | 100,000 | 68,463 (67,441 and 69,485) | 62,523 | 100,844 and 101,545 |
| 32 | none | 85,404 (84,666 and 86,141) | 66,429 | 352,364 and 399,330 |
| 32 | 20,000 | 61,055 (60,875 and 61,235) | 59,931 | 21,516 and 22,686 |
| 32 | 100,000 | 64,613 (64,179 and 65,047) | 58,907 | 102,168 and 102,263 |

So the limit holds, but it costs 24 to 29 % of the updates while the load lasts, and 10 to 12 %
of the sustained rate. 1.0.6 had 145,604 logs in its history after 6 seconds with 32 threads and a
limit of 20,000, and its delay was 0 each time that the test looked (one run, on a busy machine).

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

Each segment has a hint with the number of its oldest log that purge has not read. Purge
reads it without the segment's mutex. So it looks only into the segments that have
something to do, not into all of them after each commit.

At the start of a batch, right after purge has opened its view, it puts the hints below
`low_limit_no` into a heap. From then on, the first entry of the heap is the next log, and purge
doesn't look at all segments for each log. What commits add during the batch has a higher number
and waits for the next batch, so the heap belongs to purge alone and needs no lock. MySQL 8.0
has such a queue as well, but shares it with the commits, under a mutex.

#### Reading the next log without the mutex

In 1.0.6, purge locks the mutex of the rollback segment to learn where the oldest log is, and
once more to move on to the next one. The first versions of this engine did the same, twice
for each log. A transaction needs the same mutex for its undo records and for its commit. With
32 threads that update random rows, purge spent about half to two thirds of its time waiting
for these two locks.

Now purge reads without the mutex, and needs it only to cut the history. The hint also has
the place of the oldest log, and three rules replace the mutex:

- **The pages stay.** Only the cut frees undo pages of the history, and only those that purge
  has passed. It is a part of a purge batch, and there is one batch at a time.
- **At the end of a list, the page latch decides.** A commit links its log to the one before
  it, on the page of that log, and only then looks whether purge has read all. Purge notes
  that it has read all while it has the same page latched. So either purge sees the link, or
  the commit sees the note and enters its log into the hint.
- **Purge never latches the pages of two logs.** A commit latches the page of its own log and
  then that of the log before it. Both pages can also have older logs, which purge reads in the
  other order, so with both latches they could wait for each other forever.

Once the row is removed, one step passes its undo record, goes on to the next log if this one is
done, and copies the next record. 1.0.6 has five mini-transactions for the same work. If the step
has to wait for a page after it has passed the record, its repetition doesn't pass another one.

**Measured** with threads that update random rows for 8 seconds, on a busy machine with 8
cores for the program, the longest history in three runs:

| Threads | Before | Now |
|---|---|---|
| 1 | 591 to 782 logs | 574 to 833 |
| 8 | 5,567 to 14,633 | 897 to 979 |
| 32 | 37,390 to 176,060 | 2,930 to 6,220 |

Purge needs about 100 instructions less for each log than before, out of 8,200.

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
