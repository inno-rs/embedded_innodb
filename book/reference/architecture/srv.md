# srv and recovery: startup and shutdown

The chapters [After the crash](../recovery.html) and
[When something fails](../failures.html) show parts of this in motion.

`srv` owns the engine context, the object that replaces C's global singletons, and
starts and stops it:

- `src/srv/srv0conf.rs` has `SrvConfig`, the settings of an engine. The API fills it from
  the `ib_cfg` variables and the environment.
- `src/srv/srv0start.rs` opens or creates the log files and decides whether to recover.
- `src/srv/srv0engine.rs` has `Srv`, a running engine, with `Srv::startup` and
  `Srv::shutdown`.
- Recovery itself is in `src/log/log0recovery.rs`; see [mtr and log](mtr-log.md).

## Startup

`ib_startup` takes these steps, in the order of 1.0.6:

1. **The system tablespace files** are opened, or created for a new database. The first
   one is locked until the shutdown, so a second engine can't open the database, neither
   in this process nor in another one. The 1.0.6 C library uses another kind of lock and
   doesn't see this one.
2. **The log files** are opened, or created if none exists. Then
   [crash recovery](../concepts/recovery.md) scans and applies the log since the last
   checkpoint. This is before the engine has a buffer pool.
3. **The files of the tables, the buffer pool and the insert buffer** are set up. All
   directories are synced, because an engine that was killed may not have come to that.
4. **A new database** gets its system tablespace, the transaction system and the
   dictionary.
5. **Missing rollback segments** are created, and the transactions that were open at the
   crash are found by their undo logs. They get back their locks on tables. Those with DDL
   are rolled back now, and files get the names of their tables back.
6. **The background tasks** start: the rollback of the other recovered transactions,
   purge, the merges of the insert buffer, the log (a sync each second, a checkpoint every
   ten), and the drop of tables and indexes that were in use. The buffer pool has its own
   flusher.

If the start fails or its future is dropped, no task is left, and the files are closed. A
dropped start is finished first.

A start that fails also deletes the files that it has created: those of a new database, a
data file that was added to the system tablespace and isn't used yet, and new log files
that the engine couldn't begin to use. It never deletes a file that was there before.

### When the start is refused

The engine refuses to start in these cases, mostly because something would be lost without
a word. The first four give `DB_CORRUPTION`, the others `DB_ERROR`.

| Reason | What to do |
|---|---|
| The log at the last checkpoint is missing or damaged | Restore a backup, or use `force_recovery=6` |
| The log is damaged behind the last checkpoint | Restore a backup, or use `force_recovery=1` to go on without the changes behind the damage |
| The engine ran [without a redo log](#no-wal-mode) and wasn't shut down | Restore a backup, or use `force_recovery=6` |
| A page is damaged, and its copy in the doublewrite buffer is missing or older than the last checkpoint | Restore a backup, or use `force_recovery=1` |
| One of several log files is missing, or one has another size than `log_file_size`. No file is created. | Put the file back, or set the old size |
| An `.ibd` file can't be read, or a directory in the data directory (except `lost+found`) | Repair the cause. `force_recovery=1` starts without the files, and what the log has for them is lost. |
| Another engine has the database open | Shut the other one down |
| The database has a newer file format than this version knows | Use a newer version |
| The process or the power ended while the database was created. It has no data then. | Delete the files that the message names |

**If all log files are missing, the engine creates new ones.** That is how their size is
changed after a normal shutdown. After a crash, everything that was only in the log is
lost, and there is no error, as in 1.0.6.

## Shutdown

`ib_shutdown` has the three modes of 1.0.6:

| Mode | What it does | Next start |
|---|---|---|
| `IB_SHUTDOWN_NORMAL` | purges, merges the whole insert buffer, writes all pages | needs no recovery |
| `IB_SHUTDOWN_NO_IBUFMERGE_PURGE` | writes all pages | needs no recovery |
| `IB_SHUTDOWN_NO_BUFPOOL_FLUSH` | writes the log only | runs crash recovery |

It waits for calls that are running, but not for idle transactions, which the next start
rolls back. After the pages it takes a checkpoint and writes the flushed LSN into the
system tablespace files (`FIL_PAGE_FILE_FLUSH_LSN` in page 0). If something couldn't be
written, the shutdown returns the first error, writes no flushed LSN, and the next start
recovers from the log. It also returns an error if one of the tasks in the background has
panicked. A dropped shutdown goes on in the background.

## No-WAL mode

The chapter [Without a redo log](../no-log.html) shows what this means for the data.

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
flushed LSN. It gets this mark right before a data file is changed for the first
time, at the latest at the end of the start. If a start fails before that, for
example because of a failed read, the next one works. A start that finds the
mark fails with `DB_CORRUPTION`: the process
ended, a page could not be written, or the shutdown was
`IB_SHUTDOWN_NO_BUFPOOL_FLUSH`, which writes only the log. Such a database may
lack changes or have them half done, and nothing can repair it.
`force_recovery=6` opens it nevertheless, to save what is left.

The mode is an internal `SrvConfig` flag, not an `ib_cfg`
variable, so `ib_cfg_get_all` still lists exactly the 36 configuration variables
of 1.0.6.

## Page format

`page_format` is the page format of new indexes: `plain` by default, `prefix` or
`truncated`. The last one is the prefix format with records that leave out what all keys of
their page begin with ([index pages](../on-disk/index-page.md#the-truncated-format)). Like
`buffer_pool_impl` and `buffer_pool_size_max` (see
[the size of the buffer pool](../api/c-abi.md#the-size-of-the-buffer-pool)) it is an
extension that is an `ib_cfg` variable, but `ib_cfg_get_all` doesn't list it.
`INNODB_PAGE_FORMAT` in the environment overrides it, for tests and benchmarks. Existing
indexes keep their format. The first index in the prefix format raises the file format
number of the database to 2, the first one in the truncated format raises it to 3, and from
then on 1.0.6 and older versions of this engine refuse to start with it. That stays so when the index is dropped. Even the attempt with
1.0.6 can destroy committed rows, because it writes into the log when it refuses.

## The I/O backend

`io_backend` is how files are read, written and synced: `std` by default, on Tokio's
threads for blocking calls, or `io_uring`. It is an extension like `page_format`, can't be
changed after the start, and `ib_cfg_get_all` doesn't list it. `INNODB_IO_BACKEND` in the
environment overrides it. A wrong value there lets the start fail with
`DB_INVALID_INPUT`. If the system can't run `io_uring`, the engine takes `std` and logs
the warning `io_uring unavailable`. The variable still says `io_uring` then. The files are
the same with both, so each start can choose again. See [os and fil](os-fil.md),
[To the disk and back](../file-io.html) and [The two rings](../uring.html).

## Read-ahead

`read_ahead` is how pages are read before anybody asks for them: `off`, `linear` (that of
1.0.6) or `tree` (the default, which includes it). It is an extension like `page_format`,
and can't be changed after the start. `INNODB_READ_AHEAD` in the environment overrides it. The
[rules of the buffer pool](../concepts/buffer-pool.md#read-ahead) describe both ways.

`scan_pages` says whether a scan that reads ahead with `tree` has pages of its own in the
buffer pool: `own` (the default), `counted` or `off`. `INNODB_SCAN_PAGES` overrides it. See
[Pages of a scan](../concepts/buffer-pool.md#pages-of-a-scan).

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

## Splitting pages

`INNODB_PAGE_SPLIT`, read by `ib_startup`, says how a page of an index in the
[prefix format](#page-format) is split when an insert finds it full. It is a `SrvConfig`
field (`page_split`), not an `ib_cfg` variable, and changes nothing for other indexes.

| Value | Meaning |
|---|---|
| `old` | The whole split is one mini-transaction with the exclusive latch of the index, as in 1.0.6. |
| `new` (default) | The split has steps, each with a mini-transaction of its own, and only takes the shared latch of the index. Purge and rollback merge pages in the same way. |

The default is `new` because many threads insert faster with it
([the numbers](../performance/log.md)). It was `old` at first. Another value fails with
`DB_INVALID_INPUT`. Both ways can be used on the same tree, so the value may change with
each start, also after a crash. The setting isn't stored in the files. The chapter [Splits that let others pass](../blink.html) shows the
new way, and `docs/design/blink-split.md` is its design.
