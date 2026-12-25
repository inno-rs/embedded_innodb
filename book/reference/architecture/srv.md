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
2. Open or create the system tablespace files and the redo log files. The first
   data file is locked until the shutdown, so a second engine can't open the
   database, neither in this process nor in another one. The 1.0.6 C library
   uses another kind of lock and doesn't see this one.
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

## No-WAL mode

A non-1.0.6 extension for throughput experiments and workloads that do not
need durability across a crash. Setting `INNODB_REDO_LOG=0` before
`ib_startup` starts the engine with **redo logging off**: mini-transactions
still stamp page LSNs (from an in-memory counter) but write no redo records,
and the background log writer is not started. There is **no crash recovery**
in this mode — a non-coordinated stop may lose recent writes.

A *coordinated* shutdown is still safe: `IB_SHUTDOWN_NORMAL` flushes every
dirty page, lets the log files begin again at the LSN of the pages, and stamps
the data files' flushed LSN (`FIL_PAGE_FILE_FLUSH_LSN` on page 0). So the next
start opens a consistent, complete database, with or without a redo log. A start
without a redo log also recovers first if the engine ran with one and crashed.

While the engine runs without a redo log, page 0 has the value 1 instead of the
flushed LSN. A start that finds it fails with `DB_CORRUPTION`: the process
ended, a page could not be written, or the shutdown was
`IB_SHUTDOWN_NO_BUFPOOL_FLUSH`, which writes only the log. Such a database may
lack changes or have them half done, and nothing can repair it.
`force_recovery=6` opens it nevertheless, to save what is left.

The mode is an internal `SrvConfig` flag, not an `ib_cfg`
variable, so `ib_cfg_get_all` still lists exactly the 36 configuration variables
of 1.0.6.

## Page format

`page_format`, `plain` by default or `prefix`, is the page format of new indexes. Like
`buffer_pool_impl` and `buffer_pool_size_max` (see
[the size of the buffer pool](../api/c-abi.md#the-size-of-the-buffer-pool)) it is an
extension that is an `ib_cfg` variable, but `ib_cfg_get_all` doesn't list it.
`INNODB_PAGE_FORMAT` in the environment overrides it, for tests and benchmarks. Existing
indexes keep their format. The first index in the prefix format raises the file format
number of the database to 2, and from then on 1.0.6 and older versions of this engine
refuse to start with it. That stays so when the index is dropped. Even the attempt with
1.0.6 can destroy committed rows, because it writes into the log when it refuses.

## Rollback segments

`INNODB_ROLLBACK_SEGMENTS`, read by `ib_startup`, is the number of
[rollback segments](../concepts/undo-mvcc.md#rollback-segments), 1 to 128 (a roll
pointer has 7 bits for the segment). The default is 64. Another value fails with
`DB_INVALID_INPUT`. Like the redo log switch above it is an extension, so it is a
`SrvConfig` field (`rollback_segments`) and not an `ib_cfg` variable.

- **Startup creates the missing segments** after recovery, in an old database too. Each
  is a mini-transaction of its own. After a crash in between, the next start creates
  the rest.
- **None is ever removed.** A lower number changes nothing in a database that has more.
- **None is created** with `force_recovery`, or when the system tablespace is full. The
  engine then starts with those it has.
- **2 is no faster than 1**, because the first segment is not used once there are others.
- **Without the redo log** they are created too. As every other write in that mode, they
  need a coordinated shutdown.
- **Files:** 1.0.6 uses all segments it finds, so it can open the database. The files are
  only the same byte for byte as those of 1.0.6 with the value 1.
- **Space:** each segment takes a page of the system tablespace, and keeps the undo pages
  that it reuses.
