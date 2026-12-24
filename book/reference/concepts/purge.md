# Purge

The chapter [Purge](../purge.html) shows this in motion.

Deletes and updates leave garbage behind:

- a `DELETE` only sets the *delete mark* on clustered and secondary records,
- an update of a secondary key column delete-marks the old secondary entry and
  inserts a new one,
- update undo records stay around after commit because read views might still
  need older row versions.

**Purge** is the background work that removes this garbage once it can no longer
be seen by anyone.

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

## Why it matters for compatibility

Purge does not change the on-disk *format*, but it changes on-disk *contents*.
A database left by the C library may contain delete-marked records and a non-empty
history list; this port must read and eventually purge them correctly.

## LSN-keyed history trim (extension)

A non-1.0.6 extension (`Srv::trim_mvcc_below_lsn`) reclaims MVCC history on
demand up to a given LSN, in addition to the ordinary background purge. The
engine keeps the commit LSN of each transaction that wrote something in memory.
For a trim, it builds the read view as of the LSN from this list and holds it
open while the normal purge runs, so purge stops there. It is **reader-safe**: purge
respects all open read views, so a trim never removes history an active
consistent read still needs.
