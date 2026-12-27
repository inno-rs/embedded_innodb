# History: the first designs

> **This page is history.** It has the designs that were written before the code, and the
> order in which the work was planned. If you want to know how the engine works today, read
> the other pages of this part. Each section names the right one.

The designs are kept because they say why things are the way they are. Nearly all of this
is built, but often under other names, and with changes that came later.

## os and fil

Today: [os and fil](os-fil.md).

It is built, but with other names and with async traits.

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
  [`docs/compat/ON_DISK.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/compat/ON_DISK.md)).

## buf: page guards

Today: [buf](buf.md) and [the three pools](buf-design.md).

The very first `buf` layer had several defects: a miss panicked, latches were never
released, there was no pin or dirty tracking, it handed out `&mut` from `&self`, and it held
locks across I/O. This design was the answer to that. Its guards were built. Its pool was
not, because a second design with a state word for each page replaced it. The old files
(`buf0buf.rs`, `buf0lru.rs` and others) are gone, and so is the old mini-transaction.

The rewrite makes the *type system* enforce the fix/latch protocol.

### Guard types

```rust,ignore
/// A buffer-fixed page with no latch. Keeps the block from being evicted.
pub struct PageFix<'p> { pool: &'p BufPool, block: BlockId }

/// Fixed + S-latched. Derefs to an immutable page frame.
pub struct PageReadGuard<'p> { fix: PageFix<'p>, /* latch token */ }

/// Fixed + X-latched. Derefs to an immutable frame; mutation goes through the mtr.
pub struct PageWriteGuard<'p> { fix: PageFix<'p>, dirty: bool, /* latch token */ }

impl Drop for PageFix<'_>        { fn drop(&mut self) { /* unfix */ } }
impl Drop for PageReadGuard<'_>  { fn drop(&mut self) { /* s-unlatch, then unfix */ } }
impl Drop for PageWriteGuard<'_> { fn drop(&mut self) { /* debug_assert!(!dirty || committed); x-unlatch; unfix */ } }
```

Properties:

1. **Release on drop, always.** A guard owns exactly one fix and at most one
   latch. Early returns, `?` and panics all release correctly. There is no public
   `latch()`/`unlatch()`/`fix()`/`unfix()` API to misuse.
2. **Frame borrows are tied to the guard.** `PageReadGuard::frame(&self) ->
   &[u8; PAGE]`. A `Record<'g>` or `Page<'g>` view borrows from the guard, so it
   cannot outlive the latch.
3. **No unlogged writes.** `PageWriteGuard` does *not* hand out `&mut [u8]`
   directly to general code. Mutation goes through an mtr-aware writer (see
   [mtr](mtr-log.md)) that writes via `mach` and appends the matching redo record,
   and that sets `dirty = true`.
4. **Dirty marking via the guard.** The `dirty` flag is what the mtr inspects at
   commit time to stamp LSNs and insert the block into the flush list. Code never
   calls "add to flush list" itself.
5. **Latch order is checked.** In debug builds each guard registers its latch level
   (e.g. tree root before leaf, left before right, `fsp` header before inode
   page) in a thread-local stack, and acquiring out of order panics.

### Acquiring guards

```rust,ignore
impl BufPool {
    pub fn fix(&self, id: PageId, mode: GetMode) -> Result<Option<PageFix<'_>>, DbErr>;
    pub fn get_s(&self, id: PageId, mode: GetMode) -> Result<Option<PageReadGuard<'_>>, DbErr>;
    pub fn get_x(&self, id: PageId, mode: GetMode) -> Result<Option<PageWriteGuard<'_>>, DbErr>;
    /// Allocate a frame for a page that is being created (no disk read).
    pub fn create(&self, id: PageId) -> Result<PageWriteGuard<'_>, DbErr>;
}
```

`GetMode` replaces the integer constants: `Always`, `IfInPool`, `PeekIfInPool`,
`NoLatch`. A miss allocates a block, io-fixes it for read, inserts it into the
page hash, drops the pool mutex, reads from `fil`, verifies the checksum, clears
the io-fix and wakes waiters, then latches as requested.

In practice most code does not call these directly: it calls
`mtr.get_s(&pool, id)` / `mtr.get_x(&pool, id)`, which acquire the guard and store
it in the mtr's memo so it is released at commit — InnoDB's "latches are held
until mtr commit" rule.

### Internals

- Frames live in large, page-aligned chunks allocated once; a `BlockId` indexes
  into them. The control block is a struct of atomics plus a per-block latch
  (`parking_lot::RawRwLock`), so the page hash and lists hold indices, not
  `Arc<RwLock<..>>`.
- A pool mutex protects the page hash and the free/LRU lists; a separate flush
  list mutex protects the flush list and is taken by mtr commit while the page is
  still X-latched, keeping the list ordered by `oldest_modification`.
- The fix count is atomic and must be zero for eviction or relocation.
- The flusher takes an S-latch (or an io-fix) on a page, checks
  `newest_modification <= log.flushed_to_disk_lsn()` — forcing the log if not —
  stamps the LSN and both checksums **big-endian into the real frame copy** being
  written, goes through the doublewrite buffer, and finally clears
  `oldest_modification` and removes the block from the flush list.

### Why not just `Arc<RwLock<Page>>`?

Because InnoDB needs (a) latches that outlive a lexical scope — held in the mtr
memo across function calls — (b) *fix without latch*, (c) latch release in an
order different from acquisition at savepoints (B+tree latch coupling), and (d)
the ability to evict a block whose `Arc` might still be referenced. Guards backed
by raw latches and explicit fix counts give all four while keeping release
automatic.

## buf: the order of work

Today: [the three pools](buf-design.md).

The pool of today was built in these steps. Steps 1 to 7 are done, and so is `io_uring`, but as
[a backend for all files](os-fil.md) and not as a part of the pool. Optimistic reads and
exmap were never built.

1. `Page<B>` views. Callers move off the unsound `Page { ptr }`.
2. Shared latch and guard core.
3. `HashPool`.
4. Flushing, doublewrite and `MtrPage`.
5. Switching callers and deleting the old pool.
6. Tablespaces and stats.
7. `VmPool`.
8. Optimistic reads for B-tree descent.
9. io_uring and exmap fast paths.

`VmPool` becomes the Linux default only after it passes the conformance,
differential and crash suites on both implementations and meets the benchmark
gates listed in the design document.

## mtr and log

Today: [mtr and log](mtr-log.md).

It is built, with these differences:

- `PageWriter` is called `MtrPage`, and `Mtr::page_mut(slot)` returns it.
- The memo has no `Fix` entries, because a latch also keeps the page in the pool.
  The index tree latches are the entries `IndexS` and `IndexX`.
- `commit` takes `&mut self` and returns the LSN range of the group, or `None` if
  there was nothing to log. The mtr can then be used again.
- Dropping an mtr that has modified pages logs an error. Only debug builds panic.
- The committers wait for the flushed LSN without blocking a thread.

### The mtr owns its guards

```rust,ignore
pub struct Mtr<'p> {
    pool: &'p BufPool,
    log: &'p Log,
    memo: Vec<MemoEntry<'p>>,        // owned guards, released in reverse order
    redo: Vec<u8>,                    // this mtr's redo records
    n_recs: usize,
    log_mode: MtrLogMode,
}

enum MemoEntry<'p> {
    S(PageReadGuard<'p>),
    X(PageWriteGuard<'p>),
    Fix(PageFix<'p>),
    Latch(LatchGuard<'p>),            // index tree latch, fsp latch, ...
}

#[derive(Clone, Copy)]
pub struct Slot(usize);              // handle into `memo`

impl<'p> Mtr<'p> {
    pub fn start(pool: &'p BufPool, log: &'p Log) -> Self;
    pub fn get_s(&mut self, id: PageId) -> Result<Slot, DbErr>;
    pub fn get_x(&mut self, id: PageId) -> Result<Slot, DbErr>;
    pub fn create_page(&mut self, id: PageId) -> Result<Slot, DbErr>;
    pub fn page(&self, s: Slot) -> &PageFrame;            // read access, S or X
    pub fn write(&mut self, s: Slot) -> PageWriter<'_, 'p>; // X only; panics on S
    pub fn savepoint(&self) -> Savepoint;
    pub fn release_s_at(&mut self, s: Slot);              // latch coupling, unmodified only
    pub fn commit(self) -> Lsn;
}
```

`PageWriter` is the only way to modify a latched page. Each method both updates
the frame through `mach` and appends the corresponding redo record:

```rust,ignore
let mut w = mtr.write(slot);
w.write_u32(FIL_PAGE_NEXT, next_page_no);           // MLOG_4BYTES
w.write_bytes(offset, &bytes);                       // MLOG_WRITE_STRING
w.rec_insert(index, cursor_rec, &tuple);             // MLOG_REC_INSERT (logged by rem/page)
```

Writing marks the guard dirty. Because the writer borrows the mtr mutably, it is
impossible to modify a page without the mtr knowing.

### Commit protocol

`Mtr::commit(self)` consumes the mtr, so nothing can be latched or written after
it:

1. **No modifications** → skip to step 4.
2. **Close the record group.** If `n_recs > 1`, append `MLOG_MULTI_REC_END`;
   if exactly 1, OR `MLOG_SINGLE_REC_FLAG` into its type byte.
3. **Append to redo.** Take the log buffer mutex, copy `redo` into the log
   buffer (splitting across 512-byte blocks and filling block headers), obtaining
   `(start_lsn, end_lsn)`. While *still holding the log mutex*, take the flush list
   mutex; for every `X` memo entry whose guard is dirty, set
   `newest_modification = end_lsn` and, if the page was clean,
   `oldest_modification = start_lsn` and push it to the flush list. Holding both
   keeps the flush list sorted by `oldest_modification`, which checkpointing relies
   on. Release the mutexes.
4. **Release.** Drop the memo in reverse order: each guard's `Drop` releases its
   latch and its buffer fix.
5. Return `end_lsn` so the caller (a transaction commit) can do
   `log.flush_up_to(end_lsn)` if it needs durability.

Dropping an `Mtr` without committing is allowed only if it made no modifications
(it just releases its guards); otherwise it is a bug and panics, because physical
changes cannot be rolled back.

### Log

- `Log::append(&self, recs: &[u8]) -> (Lsn, Lsn)` — the fast path described above.
- `Log::flush_up_to(&self, lsn)` — group commit: one thread writes and fsyncs the
  log files while others wait on a condition variable for `flushed_to_disk_lsn`.
- `Log::checkpoint_at_oldest(&self, pool)` — compute `min(oldest_modification)`
  over the flush list (or `lsn` if empty), flush the log up to it, write the
  alternating checkpoint slot, fsync. The flush list and `lsn` must be read
  *under one hold of the log mutex*. Otherwise an mtr can commit between finding
  the list empty and reading `lsn`; the checkpoint then lies after changes that
  are in no data file, and recovery skips them.
- Log free-space margin: before an mtr appends, if `lsn - last_checkpoint_lsn`
  approaches capacity, the caller first triggers a flush-list flush and a
  checkpoint (`Log::free_check`, done). Up to a second limit the flush is one
  batch in the background, and nobody waits for it.
- Recovery that scans blocks from a checkpoint (`log0recovery`, done).

All formats follow [Redo log format](../on-disk/redo-log.md).

## btr

Today: [page and btr](btr.md). This design is built, and since then trees in the prefix
format have got [a split in steps](../blink.html), which isn't in it.

- **Search** (`btr_cur_search_to_nth_level`): take the index tree latch in S
  (or X for pessimistic modifications), descend with latch coupling using mtr
  savepoints — S-latch child, release parent — and at the leaf take S or X
  depending on the operation. Leaf-level modes `BTR_SEARCH_LEAF`,
  `BTR_MODIFY_LEAF`, `BTR_MODIFY_TREE`, plus "search previous" for backward scans.
- **Insert / update / delete**: optimistic path under one leaf X-latch;
  pessimistic path under the tree X-latch with `fsp_reserve_free_extents`, split
  point selection compatible with 1.0.6, node pointer maintenance and root raise.
  Delete-mark and physical delete (for purge and rollback) are separate.
- **Persistent cursor** (`btr_pcur`): `store_position` saves the record prefix and
  the block's modify clock; `restore_position` tries the optimistic path (on a
  record, same block, same clock) and otherwise re-searches. This is what lets API cursors
  release all latches between `ib_cursor_next` calls.
- **Big records**: externally stored columns (`btr0blob`-style) for rows over half
  a page.
- **Locking hooks**: the cursor calls into `lock` for insert-intention checks and
  into `trx` to write undo before modifying a clustered record.

## dict

Today: [dict](dict.md).

It is built, except that the drop of
a table in use is not refused: its name is free at the commit, and its trees or its
file go after its last handle is closed.

- **Dictionary header** page in the system tablespace with the row id, table id,
  index id and space id counters and the root pages of the system indexes, laid
  out exactly as in 1.0.6.
- **Bootstrap** (`dict_create`) on a fresh database: create the header and the
  B+trees for `SYS_TABLES`, `SYS_TABLES.ID_IND`, `SYS_COLUMNS`, `SYS_INDEXES`,
  `SYS_FIELDS`.
- **Boot** on an existing database: hard-wire the system table definitions, open
  their trees from the header, and load user tables lazily (`dict_load_table`)
  by scanning the system tables.
- **DDL** (`ib_table_create`, `ib_index_create`, drop, rename, truncate) as row
  operations on the system tables inside a transaction holding the dictionary
  latch exclusively.
- The cache gets reference counting so that a table in use cannot be dropped
  (`DB_TABLE_IS_BEING_USED`).

## row, trx and lock

Today: [row, trx, lock](row-trx-lock.md). This design is built, with one great difference:
there are 64 rollback segments today, not one.

- **trx**: a `TrxSys` that persists `max_trx_id` in the transaction system header
  (with 1.0.6's write margin), owns the rollback segment, and tracks active
  transactions. `Trx` gains state (not started, active, prepared, committed),
  isolation level, insert and update undo logs, savepoints, a read view, and an
  `undo_no` counter. Commit writes the undo log state change in an mtr, releases
  locks, and flushes the log up to the commit LSN according to
  `flush_log_at_trx_commit`.
- **undo**: undo record formats for insert, update-exist, update-delete-marked and
  delete-mark, byte-compatible with 1.0.6; building previous versions
  (`trx_undo_prev_version_build`); rollback by walking undo newest-first.
- **read views**: creation, visibility check against `DB_TRX_ID`, and the
  `PAGE_MAX_TRX_ID` shortcut for secondary indexes.
- **lock**: keep the queue logic; add a lock-wait mechanism (per-transaction
  condition variable with timeout), implicit lock conversion, inheritance on
  delete/purge, and release-all at commit/rollback. The deadlock search keeps
  1.0.6's depth and cost limits and victim choice.
- **row**: `row_ins`, `row_upd`, `row_sel` (consistent read and locking read),
  `row_purge`, `row_undo` — each built from B+tree cursor calls, undo writes and
  lock calls. The query graph (`que`) is only kept as far as needed to express
  suspension on lock waits; the API layer drives row operations directly.
- **purge**: a background task that processes the history list using the oldest
  read view.
