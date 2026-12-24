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

- `src/os/os0file.rs` has free functions (`os_file_create`, `os_file_read`,
  `os_file_write`, `os_file_set_size`, `os_file_fsync`, `os_file_delete`) over
  `std::fs::File`, and an `IORequest` enum (sync/async read/write).
- `src/os/os0io.rs` has `OsIo::submit(IoContext, len, offset)`, which performs
  **synchronous** reads and writes; asynchronous requests are not implemented. A
  Tokio runtime (`os0runtime.rs`) is created and threaded through `OsIo` and `Fil`
  but is not used for actual I/O yet.
- `src/fil/fil0fil.rs` defines `Fil` with `space_by_id`/`space_by_name` maps,
  intrusive lists of spaces and unflushed spaces, `node_create`,
  `node_open_file`, `node_prepare_for_io`, `node_complete_io`,
  `create_new_single_table_space` and `space_get_size`. It is shared as
  `Arc<Mutex<Fil>>`, so every page I/O serialises on one mutex.
- A few header fields are written with native little-endian encoding (e.g. the
  space id when creating a single-table tablespace) instead of `mach`.

## Target design

- **`os`**: a small `FileIo` trait with `read_at(&self, buf, offset)`,
  `write_at(&self, buf, offset)`, `sync_data`, `set_len`, implemented with
  `std::os::unix::fs::FileExt` (positioned I/O, no shared seek cursor, so `&self`
  suffices and multiple threads can do I/O on one file). Async I/O and io_uring are
  optimisations for later and must sit behind the same interface. An in-memory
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
