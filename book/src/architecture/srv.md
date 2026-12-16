# srv and recovery: startup and shutdown

## Current state

`src/srv/srv0srv.rs` has a `Config` (data home, log directory, number and size of
log files, log buffer size, buffer pool size) and an `Innodb` struct whose
`start()` registers `ib_logfile0` as a log space in `Fil`. There is no data file
creation, no recovery, no background threads and no shutdown.

## Target design

`srv` owns the engine context — the object that replaces C's global singletons —
and its lifecycle:

**Startup** (`ib_startup`):

1. Validate configuration (`ib_cfg_*` variables, same names and defaults as 1.0.6).
2. Open or create the system tablespace files and the redo log files.
3. If the data files are new: create the FSP header, the doublewrite buffer, the
   transaction system and rollback segment, and bootstrap the dictionary.
4. Otherwise run [crash recovery](../concepts/recovery.md): doublewrite restore,
   redo scan and apply from the last checkpoint, then dictionary boot, then
   rollback of incomplete transactions (which may proceed in the background).
5. Start background tasks: master (periodic flush and checkpoint), page cleaner,
   log flusher, purge, lock wait timeout monitor.

**Shutdown** (`ib_shutdown`) supports 1.0.6's three modes:
`IB_SHUTDOWN_NORMAL`, `IB_SHUTDOWN_NO_IBUFMERGE_PURGE` (skip purge and insert
buffer merge) and `IB_SHUTDOWN_NO_BUFPOOL_FLUSH` (skip flushing; the next start
runs crash recovery). A normal shutdown stops user
activity, finishes purge as configured, flushes all dirty pages, takes a final
checkpoint and writes the flushed LSN to the system tablespace header
(`FIL_PAGE_FILE_FLUSH_LSN` on page 0).

**Recovery** lives in its own module (`log0recv`): the log scanner and parser,
the per-page hash of pending records, the apply loop (only records with LSN
greater than the page LSN), and the replay of file operations.
