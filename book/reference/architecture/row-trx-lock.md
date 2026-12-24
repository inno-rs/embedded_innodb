# row, trx, lock: rows and transactions

These layers turn B+tree operations into transactional row operations.

## Current state

### `trx`

- `trx0trx.rs` — `Trx` with an id, a query-thread state, a wait-lock reference and
  a deadlock mark; used mainly by `lock`.
- `trx0undo.rs` — `UndoPage` (undo page header accessors) and `TrxUndo`
  (navigating undo records within a page).
- `trx0rec.rs` — undo records: writing them (`trx_undo_page_report_insert`,
  `trx_undo_page_report_modify`) and reading them.
- `trx0sys.rs` — the transaction system tablespace constant.

There is no transaction system header, no rollback segment, no id allocation,
no commit or rollback, and no read views.

### `lock`

`src/lock` is a re-implementation of `lock/lock0lock.c` with 1.0.6
semantics. `LockSys` is a clonable `Send + Sync` handle; all state sits
behind one internal mutex (the reference's `kernel_mutex`) that is never
held across an `.await`.

- Record locks are kept per page in creation order, one struct per
  (transaction, page, `type_mode`) with a heap-number bitmap sized from
  `PAGE_N_HEAP` plus 64 bits. Table locks are kept per table in FIFO order.
- All modes and flags: table `IS`/`IX`/`S`/`X`/`AUTO_INC`, record `S`/`X`
  with `LOCK_GAP`, `LOCK_REC_NOT_GAP`, `LOCK_INSERT_INTENTION` and next-key,
  the fast and slow `lock_rec_lock` paths, implicit-to-explicit conversion,
  and the read/modify/insert check functions.
- Lock moves for the B-tree (`update_split_*`, `update_merge_*`,
  `update_root_raise`, `update_copy_and_discard`, `update_discard`,
  `update_insert`, `update_delete`, `move_reorganize_page`,
  `move_rec_list_*`, store/restore on the page infimum) take page ids and
  heap numbers; `lock0page` has adapters that read them from buffer blocks.
- A conflicting request returns `LockStatus::Waiting(LockWait)`
  (`DB_LOCK_WAIT`). The caller releases its latches and awaits
  `LockWait::wait`, which parks on a per-transaction `tokio::sync::Notify`
  and ends with `Ok` (retry), `DB_DEADLOCK` (chosen as victim) or
  `DB_LOCK_WAIT_TIMEOUT` (`lock_wait_timeout`, 60 s by default as set by
  `ib_cfg_init`; 100 000 000 s or more means no timeout). Dropping the
  `LockWait` or its future removes the request.
- Deadlock detection follows `lock_deadlock_recursive`: depth limit 200,
  step limit 1 000 000, victim by `TRX_WEIGHT` (undo records plus lock
  structs).
- The trx layer implements the `LockTrx` trait (id, `undo_no`, isolation
  level) and calls `LockSys::release` at commit and rollback.

### `row` and `que`

`row0ins.rs` has the skeleton of `row_ins_index_entry_low`. `que` has only types.

Foreign key constraints are enforced as in 1.0.6 `row0ins.c` / `row0upd.c`.
`row_ins_check_foreign_constraints` runs before every index entry insert.
`row_upd_check_references_constraints` runs after the delete-mark of a
referenced clustered or secondary record.

The check (`row_ins_check_foreign_constraint`) S-locks what it finds in the
other table, as 1.0.6 does:
- a matching record: `LOCK_REC_NOT_GAP`;
- a delete-marked match or the supremum: `LOCK_ORDINARY`;
- the first greater record: `LOCK_GAP`.

It waits for locks itself (`RowEnv::suspend` releases and re-takes the
dictionary latch, like `srv_suspend_user_thread`). The `ON DELETE` /
`ON UPDATE` actions build a cascaded `UpdNode` that runs as the child of the
node that started it. As in 1.0.6, the limits are:
- a cascade more than 15 nodes deep is refused;
- a cascaded update of a table that an ancestor node updates is refused;
- a duplicate key in a cascade is `DB_FOREIGN_DUPLICATE_KEY`.

The futures on that recursive path are boxed where they are created, so a
deep cascade does not need a large stack. The checks need the dictionary
cache: a `RowEnv` built `with_dict`. Without it, a table with constraints
cannot be modified (`DB_ERROR`). `Trx::set_check_foreigns(false)` turns the
checks off (`trx->check_foreigns`).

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
