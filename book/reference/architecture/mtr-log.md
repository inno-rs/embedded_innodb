# mtr and log: mini-transactions and redo

The chapter [Log first](../redo.html) explains the idea, and
[Mini-transactions, WAL and redo](../concepts/mtr-wal.md) has the rules.

## `mtr`

`src/mtr/mtr0mtr.rs` defines the mini-transaction over the buffer pool
(`Mtr<'p, P: BufferPool, L: MtrLogSink>`). The memo owns the page guards (`get_s`, `get_x`,
`create`) and the index tree latches (`lock_index`, async rw-latches in
`MtrEnv::index_latches`). `page_mut(slot)` returns an `MtrPage` whose writes
go through the `PageWrite` trait and are logged with the record 1.0.6 writes
(`MLOG_1BYTE`..`MLOG_8BYTES`, `MLOG_WRITE_STRING`, and compound records
through `MtrPage::logged` / `logged_with`). `commit` closes the record group
(single-record flag or `MLOG_MULTI_REC_END`), appends it to the log, notes the
modification LSNs on the pages while the append is serialized, and releases
the memo; the mtr can then be reused.

The algorithm layers reach pages through traits the mtr implements:
`FilePages` (`fut`), `FspIo` (`fsp`, through an `MtrEnv` holding `fil`, the
extent reservations and the system tablespace auto-extend settings) and
`BtrIo` (`btr`: index latch, modify clocks, lock system). They are async
(`impl Future + Send`). `MemSpaces` / `MemBtr` are in-memory implementations
for tests that log and check like the mtr.

In debug builds every commit runs a **redo self-check**: each modified page
is copied before its first write, and at commit the group is parsed and
applied to the copy with the recovery code; the result must equal the
frame. Pages written through `MtrPage::raw_mut` / `into_raw` are exempt.

Every page write outside redo apply and page creation is logged.
`fut` and `fsp` (headers, descriptors, inodes, segment and file lists,
`MLOG_INIT_FILE_PAGE`, `MLOG_IBUF_BITMAP_INIT`), the B-tree and index pages
(record inserts and deletes, list copies, reorganize, BLOB pages), and the
transaction system log what 1.0.6 logs:

| Operation | Records |
|---|---|
| undo page init (`trx_undo_page_init`) | `MLOG_UNDO_INIT` |
| undo log header create / reuse / discard | `MLOG_UNDO_HDR_CREATE` / `_REUSE` / `_DISCARD` |
| undo record (`trx_undo_page_report_*`) | `MLOG_UNDO_INSERT` |
| record that does not fit (`trx_undo_erase_page_end`) | `MLOG_UNDO_ERASE_END` |
| undo segment create | `MLOG_2BYTES` (`PAGE_FREE`, `LAST_LOG`), file list records, rseg slot `MLOG_4BYTES` |
| XID write, space for XID | `MLOG_4BYTES` x3 + `MLOG_WRITE_STRING`; `MLOG_2BYTES` x3 |
| state at finish / prepare, truncate | `MLOG_2BYTES` (+ `MLOG_1BYTE` XID flag) |
| dictionary operation mark | `MLOG_1BYTE` + `MLOG_8BYTES` |
| add to history (commit) | rseg `MLOG_4BYTES`, file list records, `MLOG_8BYTES` commit number, `MLOG_2BYTES` del marks |
| rseg header create | `MLOG_4BYTES` (max size, history size, 1024 slots), list init, trx-sys slot |
| trx-sys header, doublewrite header, file format | `MLOG_2BYTES`, `MLOG_4BYTES`, `MLOG_8BYTES` |
| trx id flush, dictionary header ids | `MLOG_8BYTES`; roots `MLOG_4BYTES` |

The undo page records are compound: `PageLog::compound` runs the same
`log0apply` function recovery uses as the physical operation and logs the
record, so the write and its redo cannot diverge. The transaction system, the
row layer and the dictionary open their mini-transactions on a `PageEnv`
(the buffer pool, or in-memory pages in tests); see [buf](buf.md).

## `log`

`src/log/log0log.rs` defines `Log`, the redo log of one log group:

- `Log::create` creates the log files. `log0group.rs` has their headers and
  the place of each LSN, and `log0block.rs` the blocks of 512 bytes.
- `append` / `append_with` / `try_append` add a closed mtr group and return its
  LSN range.
- `flush_up_to(lsn)` makes the log durable up to `lsn`. File writes are
  serialized and each one covers everything appended so far, so one write and
  fsync serve every waiting committer (group commit). `subscribe_flushed`
  broadcasts the flushed LSN.
- `checkpoint` writes a checkpoint block to the alternating slot.

The log state is behind a short `parking_lot` mutex that is never held across an
`.await`, and the I/O runs in a spawned task, so a cancelled caller cannot leave
a write half-done. A C call waits for the disk on its own thread, so it first polls the
write once itself, if it seems to be the only caller. Mostly that is all, and no task is
started. Otherwise the same future goes on as a task. If the last write served several callers,
or another one waits, a task writes from the beginning: it starts a little later, and so
serves more of them. That only pays if the write takes long. Without an fsync it goes into the
cache of the system, so then every C call polls it itself first (not with `O_DSYNC`, and not
with io_uring). If somebody else is writing, the call waits for up to 20 µs without sleeping:
the log may be written by then, or the call writes next. Only after that does it go on as a task.
Such a task doesn't wait in the queue of the writer's lock, because the lock would then belong to
a task that still has to wake up, and nobody could write meanwhile. Every release of the lock
wakes all of these tasks instead, and each looks whether its log is written or the lock is free.
Callers of the async API never wait like this. `Log::new` builds a log with no files (tests).

`src/log/log0recv.rs` parses records and mtr groups and scans a log group from
an LSN (`recv_scan_log`).

Recovery (`src/log/log0recovery.rs`, `log0apply.rs`, `log0store.rs`, and
`src/buf/pool/dblwr.rs` for the doublewrite restore):

- `log0apply` applies one record body to a page for every type 1.0.6 applies
  (`recv_parse_or_apply_log_rec_body`), builds the dummy index of compact
  records (`mlog_parse_index`), and `recv_recover_page` applies a page's
  records in LSN order, skipping those older than the page LSN.
- `recv_recovery_from_checkpoint_start` picks the newest valid checkpoint, scans
  the group from it with the 1.0.6 end-of-log rules, hashes the records of
  complete mtr groups per page, restores torn pages from the doublewrite buffer
  before anything is applied, rewrites the checkpoint and returns the `Log`
  positioned after the last complete group. If the log at the checkpoint is missing or
  damaged, it fails with `DB_CORRUPTION` before a data file is written. It also fails at a
  record that makes no sense, unless `force_recovery` is set. `Recovery::finish` applies the
  records and writes all pages that have some through the doublewrite area. It takes up
  to 128 pages, as many as fit into that area, reads them at the same time, applies the
  records of one page after the other, and writes the pages at the same time. No page
  needs another one for that, so their order doesn't matter.
- Pages are reached through the `PageStore` trait (`buf::pool::store::PoolPageStore`
  through a buffer pool, `FilStore` / `FilePageStore` over the data files,
  `MemPageStore` for tests). 1.0.6 applies records as pages are read into the
  buffer pool; here they are applied before anything else reads pages.
  `PoolPageStore` reads a page that fails its checksum (a torn write) raw from
  the file, so the doublewrite restore and the apply see it.
- `srv/srv0start.rs` opens or creates the log files at startup and starts
  recovery, in the 1.0.6 order.

Margins ([Room in the log](../log-room.html) shows why): an mtr reserves 64 KB of the log with its first latch (`Log::room`,
`log/log0room.rs`), and gives them back when it has written its log and released
its latches. It waits, without latches, until all that is reserved fits behind
the last checkpoint, so any number of tasks can't overwrite log that recovery
needs. 1.0.6 only checks the free space (`log_free_check`) and keeps a margin for
ten threads. `Log::free_check` makes the room: it writes the log buffer, asks the
buffer pool to flush old pages (`Preflush::flush_list`) and checkpoints, with the
ages of `log_calc_max_ages`. If only the buffer is too full, `Log::try_room` starts the
write and doesn't wait for it. If a bug lets somebody write without room, the log
fails with an error before it overwrites anything that is needed.
`LogBackgroundTask` syncs the log every second and checkpoints every ten.

Commit durability: a transaction that wrote undo makes its commit record as
durable as `flush_log_at_trx_commit` says before `Trx::commit` returns, after it
has released its locks (`trx_commit_off_kernel`; a prepare does the same):

| `flush_log_at_trx_commit` | At commit | Background (`LogBackgroundTask`, once a second) |
|---|---|---|
| 1 (default) | write and fsync (only write with `flush_method = nosync`) | write and fsync |
| 2 | write (survives a process crash, not an OS crash) | write and fsync |
| 0 | nothing (a process crash loses up to about a second of commits) | write and fsync |

Once a write of the log has failed, nothing is written to it any more, and every
later commit returns the error, with 0 as well. So does the commit of a transaction that
has only read: it can have seen the rows of a commit that had released its locks before
its log failed, and the next start doesn't have them. For such a commit the engine only
looks at a flag. 1.0.6 ends the process when the log fails.

Changes are made in the pool at once, and nothing can take them back. So if a
page can't be read after a mini-transaction has changed another one, half of a
change is left. 1.0.6 ends the process then. Here the engine stops
(`MtrEnv::stop`): nothing is written to a data file any more, and every access
to a page fails. The next start recovers from the log. It is the same if the log
refuses a finished mini-transaction, or if a page that was read turns out to be
damaged after the first change, such as a list of free extents or an undo page
(`FilePages::commit_after`). If nothing was changed
before the error, only the statement fails, and it is rolled back.

The setting can be changed on a running engine (`ib_cfg_set`);
`harness/tests/engine_durability.rs` kills a process after a commit under each
mode and checks what recovery finds.

The crash tests in `row::row0pool_tests` (see [Testing](../contributing/testing.md))
cover the whole path: a workload on the pool and the real log, a crash with lost
or torn writes (also in the middle of a checkpoint), then recovery, the
doublewrite restore, the rollback of the recovered transactions and purge.

Differences from 1.0.6:

- The insert buffer is not merged into pages during recovery. That happens when such a
  page is read into the pool for the first time afterwards.
- There is only one log group, and no archiving.
