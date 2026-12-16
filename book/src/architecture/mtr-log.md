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
manage the memo *stack* correctly, and `src/mtr/mtr0log.rs` (`MLog`) encodes a
useful set of redo records: the initial record header (type + compressed space id
+ compressed page number), `MLOG_1/2/4/8BYTES`, `MLOG_WRITE_STRING`, index
descriptions for record-level records, and `MLOG_MULTI_REC_END`.

What is missing is the part that makes an mtr an mtr:

- `Mtr::commit` neither copies `log_buffer` into the redo log nor releases memo
  entries (the loop body is a placeholder), and `memo_slot_release` is a set of
  TODOs. Pages are never marked dirty with an LSN or added to the flush list by
  commit.
- Memo entries are *descriptions* (`PageFix(PageId, FixMode)`), not owned
  resources, so even a completed release routine would have to look the block up
  again.
- `MLog::mlog_write_u32` writes the value as 4 raw bytes; in 1.0.6 the
  `MLOG_nBYTES` body is a 2-byte page offset followed by the value in
  **compressed** form (and `MLOG_8BYTES` uses the compressed 64-bit form).

### `log`

`src/log/log0log.rs` defines `Log` (buffer, `lsn`, `buf_free`, one `LogGroup`,
flush/write LSN bookkeeping, checkpoint numbers) with block-header helpers,
`reserve_and_write_fast`, `write_low`, `write_up_to`, `flush_margin`,
`checkpoint`, `group_checkpoint` and LSN-to-file-offset arithmetic.
`src/log/log0flusher_loop.rs` is a Tokio task that flushes the log periodically
or on demand and notifies listeners. Gaps:

- Block header and trailer fields are encoded little-endian; 1.0.6 is big-endian.
- The block checksum is not the 1.0.6 algorithm.
- There is no log *reader* or recovery scanner yet.
- `Log` is shared as `Arc<Mutex<Log>>`; there is no separation between the fast
  append path (log buffer mutex) and file writes.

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
  checkpoint.
- A `LogReader` that scans blocks from a checkpoint for recovery.

All formats follow [Redo log format](../on-disk/redo-log.md).
