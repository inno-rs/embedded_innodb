# os and fil: file I/O

## Responsibilities

- **`os`** wraps the operating system: create/open/delete files, positioned read
  and write, `fsync`, size queries and extension. In 1.0.6 it also implements
  simulated asynchronous I/O with a set of I/O handler threads.
- **`fil`** maps the logical address space onto files: it keeps a registry of
  **tablespaces** (`fil_space_t`) each made of one or more **file nodes**
  (`fil_node_t`), opens and closes files under a maximum-open-files budget, turns
  `(space, page_no)` into `(node, byte offset)`, tracks which spaces have unflushed
  writes, and creates/renames/deletes single-table tablespaces.

## Current state

- `src/os/os0file.rs` has `OsFile`: blocking reads and writes at an offset, so
  many threads can use one file, `set_size`, `fsync` and `sync_data`. `OpenFlags`
  has the flags of the flush methods, and `OsError` says what failed on which file.
- `src/os/os0io.rs` has the async traits above it. An `IoBackend` opens, deletes
  and renames files; an `IoFile` reads, writes and syncs one. The head of the file is
  the contract, which says what the engine expects of a backend, and
  `io_contract_suite!` in `os0io_tests.rs` tests it with any backend. Buffers are
  owned by the operation. The buffer pool reads straight into its frames with
  `read_exact_at_raw`, which is `unsafe`. Whoever drops the future of an operation that
  has begun waits until it is over, and blocks the thread meanwhile.
  [To the disk and back](../file-io.html) explains why.
- There are two backends for real files, and [`io_backend`](srv.md#the-io-backend)
  chooses one. `StdIoBackend` runs `OsFile` on Tokio's blocking pool. The engine
  doesn't create a runtime for it. Writes to the page cache wait in a queue of their
  file, and at most two threads (`MAX_WRITERS`) do them. ext4 lets only one write to a
  file at a time, and waking a thread for each page costs more than the write itself.
  Reads, fsyncs, and writes with `O_DIRECT` or `O_SYNC` wait for the disk, so each has a
  thread of its own. `UringBackend` (`src/os/os0uring.rs`, only on Linux)
  sends reads, writes and fsyncs through an `io_uring`, and does everything else as
  `StdIoBackend` does. Each of these backends has one ring and one thread, which is the
  only one that submits operations and collects their results. Linux ties an operation to
  the thread that submitted it, and it can fail when that thread ends. A read that joins
  at least four other operations is handed to a thread of the kernel (`IOSQE_ASYNC`),
  because the ring's thread would otherwise have to begin all reads by itself. The kernel
  uses at most 64 such threads on each NUMA node, also for writes and fsyncs.
  [The two rings](../uring.html) follows one read through the ring.
- With `flush_method=O_DIRECT`, the data files bypass the page cache of Linux, with both
  backends (`src/os/os0direct.rs`). `statx` says what has to be aligned, or it is 4096
  bytes if `statx` doesn't know. Memory that isn't aligned goes through an aligned buffer.
  An offset or a length that isn't aligned, as with compressed pages that are smaller than
  a block of the disk, sends the file back to the page cache for good, because mixing both
  ways could lose a neighbouring page. If the file system refuses `O_DIRECT`, the engine
  uses the page cache and logs that once. If it accepts the flag and an operation then
  fails with `EINVAL`, `StdIoBackend` sends the file to the page cache and repeats the
  operation. `UringBackend` can't, because other direct writes may still be under way. It
  reads the first block when it opens a file (`OsFile::try_direct`), and uses the page
  cache if that fails with `EINVAL`, or if the file is empty. A later `EINVAL` is an error
  like any other. The log files stay in the page cache, and all files are synced as before.
- If the ring itself fails while the engine runs, all operations that the kernel doesn't
  have yet get an error, and so do all later ones. The engine doesn't change to `std`
  before the next start. If the kernel doesn't finish what it has, and nothing is
  completed for 60 seconds, the process aborts, because the kernel could still write into
  the buffers.
- `src/fil/fil0fil.rs` has `Fil`, which is shared as `Arc<Fil>`. It has two short
  locks, one for the maps of the spaces and one per space for its files. Neither is
  held across an `.await`, so I/O on different pages runs at the same time. At most
  `max_n_open` files are open; at the limit, `Fil` closes the least recently used
  file of a single-table tablespace. Files are opened one after the other, because the
  writes of a batch run at the same time and would pass the limit together.
- `Fil` creates, opens, renames, extends and deletes the files. The `MLOG_FILE_*`
  records are written by the caller, `dict0adapt.rs` (see [dict](dict.md)).
- The names of files are durable too, which 1.0.6 leaves to the file system. The
  engine syncs the directory (`IoBackend::sync_dir`) after it has created, renamed
  or deleted a file or a database directory, and all its directories at each start.
  A commit syncs none.
- Files are named after the commit (`DictFil::restore_file_names`). Until then the
  file of a new table is called `#ddl-<space id>.ibd`, and that of a renamed one
  keeps its old name. If a crash comes in between, the next start does it. The table
  works all the same, because the space id in page 0 identifies a file.
- After a write or an fsync of a data file has failed, `Fil` writes and syncs no data file
  any more (`Fil::fail`). Linux reports a failed fsync only once, and the data may never
  reach the disk, so a second try would prove nothing. The changed pages stay in the
  pool, and no checkpoint passes them. The next start brings everything from the log. A
  full disk is the exception: the pages are written when there is space again. See
  [When something fails](../failures.html).
- A file that is created or grows gets all its space at once (`OsFile::set_size`, with
  `fallocate` on Linux). So `ls` and `du` show the same size, and a full disk shows as
  `DB_OUT_OF_FILE_SPACE` when a table grows, not when a page is written. If the file
  system can't reserve space, and on other systems than Linux, the file has holes.
- A file that can't be loaded is not a dropped one. `Fil::acquire` returns
  `TablespaceDeleted` only if the tablespace is gone, and another error if its file can't
  be read. So nobody throws away what belongs to such a table.
- The tests use a backend that injects faults, such as lost and torn writes
  (`tests::test0crash::CrashIo`).

## Target design

This is the original design. It is built, but with the names and the async traits
described above.

- **`os`**: a small `FileIo` trait with `read_at(&self, buf, offset)`,
  `write_at(&self, buf, offset)`, `sync_data`, `set_len`, implemented with
  `std::os::unix::fs::FileExt` (positioned I/O, no shared seek cursor, so `&self`
  suffices and multiple threads can do I/O on one file). Async I/O and io_uring
  must sit behind the same interface. An in-memory
  implementation supports fault-injection tests (torn writes, crashes between
  writes and fsyncs).
- **`fil`**: an `Fil` registry with interior locking (a short mutex around the
  space map; per-node state for open/close), returning `Arc<Space>` handles.
  `Fil::read_page(page_id, &mut frame)` / `write_page(page_id, &frame)` are the only
  entry points used by `buf`. Space creation and deletion are logged with
  `MLOG_FILE_CREATE`/`MLOG_FILE_DELETE`/`MLOG_FILE_RENAME` so recovery can replay
  them.
- File naming, the `ibdata*` layout and single-table `.ibd` files follow 1.0.6
  exactly (see
  [`docs/compat/ON_DISK.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/ON_DISK.md)).
