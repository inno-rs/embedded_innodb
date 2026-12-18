# mtr and log: mini-transactions and redo

See [Mini-transactions, WAL and redo](../concepts/mtr-wal.md) for the concepts.

## Current state

### `mtr`

`src/mtr/mtr0mtr.rs` defines:

```rust,ignore
pub struct Mtr {
    mtr_state: MtrState,          // Undefined | Active | Committing | Committed
    log_mode: MtrLogMode,         // All | None | ShortInserts
    modifications: bool,
    n_log_records: usize,
    memo: Vec<MemoSlot>,          // PageFix(PageId, FixMode) | PageDirty(PageId) | Latch(..) | Other(..)
    log_buffer: MLog,             // the mtr's private redo bytes
    savepoints: Vec<Savepoint>,   // memo stack depths
    dblwr_create_in_progress: bool,
    magic_n: u32,
}
```

`start`, `memo_push`, `memo_contains`, savepoints and `rollback_to_savepoint`
manage the memo *stack* correctly. `src/mtr/mtr0log.rs` (`MLog`) writes redo
records in the 1.0.6 format through `log::log0recv::MlogRecord`. The format is
described in [Redo log](../on-disk/redo-log.md). `Mtr::close_log_group` closes
the record group the way `mtr_commit` does: it sets the single-record flag or
appends `MLOG_MULTI_REC_END`.

What is missing is the part that makes an mtr an mtr:

- `Mtr::commit` neither appends the group to the redo log nor releases memo
  entries (the loop body is a placeholder), and `memo_slot_release` is a set of
  TODOs. Commit never marks pages dirty with an LSN or adds them to the flush
  list.
- Memo entries are *descriptions* (`PageFix(PageId, FixMode)`), not owned
  resources, so even a completed release routine would have to look the block up
  again.
- `mlog_open_and_write_index` writes no index description, so the compact
  (36–46) record-level records cannot be produced yet. Records for compressed
  pages (`MLOG_ZIP_*`) are not supported.

### `log`

`src/log/log0log.rs` defines `Log`, the redo log of one log group:

- `Log::create` creates the log files.
- `append` / `append_with` / `try_append` add a closed mtr group and return its
  LSN range.
- `flush_up_to(lsn)` makes the log durable up to `lsn`. File writes are
  serialized and each one covers everything appended so far, so one write and
  fsync serve every waiting committer (group commit). `subscribe_flushed`
  broadcasts the flushed LSN.
- `checkpoint` writes a checkpoint block to the alternating slot.

The log state is behind a short `parking_lot` mutex that is never held across an
`.await`, and the I/O runs in a spawned task, so a cancelled caller cannot leave
a write half-done. `Log::new` builds a log with no files for the legacy buffer
pool, which calls the synchronous `write_up_to`.

`src/log/log0recv.rs` parses records and mtr groups and scans a log group from
an LSN (`recv_scan_log`).

Recovery (`src/log/log0recovery.rs`, `log0apply.rs`, `log0dblwr.rs`,
`log0store.rs`):

- `log0apply` applies one record body to a page for every type 1.0.6 applies
  (`recv_parse_or_apply_log_rec_body`), builds the dummy index of compact
  records (`mlog_parse_index`), and `recv_recover_page` applies a page's
  records in LSN order, skipping those older than the page LSN.
- `recv_recovery_from_checkpoint_start` picks the newest valid checkpoint, scans
  the group from it with the 1.0.6 end-of-log rules, hashes the records of
  complete mtr groups per page, restores torn pages from the doublewrite buffer
  before anything is applied, rewrites the checkpoint and returns the `Log`
  positioned after the last complete group. `Recovery::finish` applies the
  records and writes the pages through the doublewrite area.
- Pages are reached through the `PageStore` trait, not the buffer pool
  (`FilePageStore` over the data files, `MemPageStore` for tests). 1.0.6 applies
  records as pages are read into the buffer pool; here they are applied before
  anything else reads pages.
- `srv/srv0start.rs` opens or creates the log files at startup and starts
  recovery, in the 1.0.6 order.

Margins: `Log::free_check` (`log_free_check`) keeps free space in the group
before an mtr: it writes the log buffer, asks the buffer pool to flush old pages
(`Preflush::flush_list`) and checkpoints, with the ages of `log_calc_max_ages`.
`LogBackgroundTask` syncs the log every second and checkpoints every ten.

Gaps:

- The insert buffer is not merged into recovered pages.
- One log group only, and no archiving.

## Target design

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
- `Log::checkpoint(&self)` — compute `min(oldest_modification)` over the flush
  list (or `lsn` if empty), flush the log up to it, write the alternating
  checkpoint slot, fsync.
- Log free-space margin: before an mtr appends, if `lsn - last_checkpoint_lsn`
  approaches capacity, the caller first triggers a flush-list flush and a
  checkpoint (`Log::free_check`, done).
- Recovery that scans blocks from a checkpoint (`log0recovery`, done).

All formats follow [Redo log format](../on-disk/redo-log.md).
