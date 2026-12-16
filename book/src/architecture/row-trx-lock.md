# row, trx, lock: rows and transactions

These layers turn B+tree operations into transactional row operations.

## Current state

### `trx`

- `trx0trx.rs` — `Trx` with an id, a query-thread state, a wait-lock reference and
  a deadlock mark; used mainly by `lock`.
- `trx0undo.rs` — `UndoPage` (undo page header accessors, `trx_undo_page_init`,
  `trx_undo_page_report_insert` for insert undo records) and `TrxUndo`
  (navigating undo records within a page).
- `trx0rec.rs` — undo record type constants.
- `trx0sys.rs` — the transaction system tablespace constant.

There is no transaction system header, no rollback segment, no id allocation,
no commit or rollback, and no read views.

### `lock`

`lock0lock.rs` is the most complete upper layer: `Lock` (table and record locks
with heap-number bitmaps and type/mode bits), `LockSys` with record lock queues,
`rec_insert_check_and_lock`, `rec_has_to_wait_in_queue`, `rec_add_to_queue`,
`rec_enqueue_waiting`, `grant`, `rec_move` for page reorganisation, and recursive
deadlock detection (`deadlock_occurs` / `deadlock_recursive`) with a large test
suite. It is shared as `Arc<Mutex<LockSys>>`. Missing: wait/wake-up of real
threads, lock wait timeouts, implicit-to-explicit lock conversion, lock
inheritance on purge, and release at commit.

### `row` and `que`

`row0ins.rs` has the skeleton of `row_ins_index_entry_low`. `que` has only types.
Update, delete, select and purge do not exist yet.

## Target design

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
