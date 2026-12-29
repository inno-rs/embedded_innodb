# A synchronous core

This is the design for #1029. It comes from a survey of all waits in the engine at ef9075bc.

## The aim

There is one version of each operation, and it is a plain function. Waiting for the disk, a row lock or
the log happens in a layer around it. Today the engine is async down to the access of a single page, and the
fast paths of #901 have added a second, plain version of the frequent operations. The two versions differ in
more than the waiting: they lock different gaps, write one or two mini-transactions, and look for free room
in different places.

The gain is **one place for each rule**, and no half-changed page when a caller drops a future. It isn't mainly
fewer lines: the surveys estimate some 1,000 to 2,000 of 100,000. It isn't mainly speed either, because the
frequent paths are plain already. Operations that miss the fast path today, such as inserts with random keys,
should gain.

## The unit is one step

A statement can't start again from its beginning: an insert would find its own row as a duplicate. The unit
that starts again is therefore a **step**, which is at most one mini-transaction. The state of the statement (the index it
has reached, the step within the entry, the long values still to be stored) lives outside of the step, in
`InsNode`, `UpdNode` and `BtrPcur`, as it does today for lock waits.

```rust
loop {
    match step(&mut node, mtr) {
        Ok(Done) => return Ok(()),
        Ok(More) => {}                        // committed, the state has moved on
        Err(Stop::Failed(e)) => return Err(e),
        Err(stop) => wait(stop, &mut kept).await?,
    }
}
```

The loop is also where the simulation stops, switches tasks and cuts the power. With whole statements as plain
functions it would lose these moments, and all tests would stay green while they check less.

## Why a step stops

| `Stop` | The outer layer |
|---|---|
| `Page` | reads the page, and keeps it pinned until the next try has ended |
| `Latch` | waits for the latch of a page or an index. Only during the conversion |
| `Lock` | waits for a row or table lock whose request is in its queue |
| `LogRoom`, `Frames` | waits for room in the log files and in the log buffer, or for free frames. The step has looked for a clean page to evict itself, but only at a few. The frames for all new pages of a step are taken together (rule 3) |
| `Grow` | makes the file of a tablespace longer, and notes if that fails |
| `Table`, `Dictionary` | loads a table, or waits for the dictionary latch |
| `Failed` | returns the error |

## Rules

1. A step returns `Stop` only **before its first change**, and has released all its latches by then. An undo record
   counts as a change. If an update wrote its undo record twice, purge could free the pages of the old long
   value twice.
2. No latch of a page or an index is held across an `.await`, and neither is a mutex that a step takes. The dictionary
   latch, the DDL lock, the turn of a transaction and the mutex for writing the highest transaction id are no latches in this
   sense: they are held over waits on purpose, and a step never blocks for them. `wait_for_stop` is the only place that
   waits for what a step needs, and it checks in debug builds that the task has no latch. There are two
   exceptions: a page into which entries of the insert buffer are merged after a read (see below), and the latch of an index
   whose whole tree `btr_validate_index` checks in a test.
3. Pages that were waited for stay **pinned, without a latch**, until the next try has ended. Otherwise two operations
   in a small pool can evict each other's pages for ever. The number of pins has a limit.
   Frames for new pages are the exception: an operation gives up its pins, and the frames that it has, before it
   waits for more (`BufferPool::reserve`). It gets the whole number together, in the order of arrival, for its next
   try. If the pool has fewer frames than that, or if 100 such waits weren't enough, it fails with `OutOfMemory`,
   before its first change. If the pool has no frame for a page that is only read, the operation gives up its pins
   after that wait, three times at most, and waits again.
4. A step that stops or fails **after its first change** has left half a change. Then the engine stops, also in a
   release build and with any error. Nothing of the change gets into the log, and the next start undoes the rest. All loops
   that run steps, and `commit_after`, ask the same function, `FilePages::end_of_step` or `stop_after`. (The issue
   proposed that the thread reads a missing page and blocks. But `io_uring` and the simulated disk have no such read.)
   Some changes can stay although the operation fails: a file that has become longer, a page that was
   reorganized, a raised root. Whoever makes such a change says so with `whole_after`. That only counts if nothing else
   was half done before, and only until the next change. It allows an error, but never a stop.
5. A thread **blocks for a latch only when no holder of that kind of latch waits any more.** Until then a step returns
   `Stop::Latch`. Otherwise blocked threads can take all workers of the runtime, and the holder never goes on.
   With one worker, a single blocked thread is enough.
6. What is written to the files and the log stays the same, except where the borders of mini-transactions move.

## Changes of the tree

- **Splits:** all pages are collected before the first change. In the prefix format these are the father and two children.
  In the old format they are at most three pages on each level (`3H - 2` for `H` levels), found by the walk of
  `pages_of_a_change`.
- **Merges:** one level in each step. In the old format only the removal and the corrected key above it are necessary;
  every merge is optional.
- **Allocation:** page 0 of the space is latched first and stays latched, so a dry run finds all other pages.
- **Undo and splits:** the undo record is a change, so the space for a split has to be reserved before it. But the
  reservation keeps page 0 of the tablespace latched. If the undo log then needs a new page in the same tablespace, in a
  mini-transaction of its own as today, the thread waits for itself. That can happen for an index in the system tablespace.
  So a converted split writes its undo record in the **same mini-transaction**, as the short insert does. Page 0 is then latched
  only once. Adding an empty undo page in a step before is no way out: recovery, also that of 1.0.6, takes a log
  with an empty last page for empty, and would skip the rollback.
  Four things follow:
  - The step latches page 0 of the undo log's tablespace and of the table's, in this order, and reserves in both, before it writes the record.
  - It knows before whether the record fits on an empty undo page. Today a page is added and freed again.
  - `ibuf_free_excess_pages_if_first` runs between two steps, because it uses mini-transactions of its own.
  - The rollback segment stays locked for the whole split, so its other writers wait. That is a cost to measure.
- **Long values:** one page in each step. The reference in the row says how far the value has got.

## What stays async

DDL, start, shutdown, recovery, the flusher, checkpoints, the log writer, `fil`, `os`, foreign key checks between two steps,
and the public Rust interface. They call the plain steps. The rule "no `.await`" is checked for `fut`, `fsp`,
`btr`, the steps of `ibuf`, `trx` and `row`, and `mtr`.

## Order

1. **Preparations on the present code.** Each is useful by itself and changes no interface: see the issue.
2. **The trial:** search and scan. It is judged by whether each rule is written once, by instructions, by the time with
   a pool much smaller than the table, and by the Shuttle tests with their planted mistakes. If it fails, the
   preparations stay, and the rest isn't built.
3. `mtr`, then `fut` and `fsp`, then `btr` and `ibuf`, and beside them undo, purge and rollback. The mutex of a rollback
   segment changes for all its holders at once.
4. Rows, first without foreign keys. Then the C interface with one loop. Async code can always call plain code, so
   `main` works after each part. The other direction, polling an async function once, is used only as a
   check in tests.
5. Latches that block, last.

## The order of latches

From the outside to the inside. What waits for tasks or users stays in the outer layer, and nothing of the core is held
meanwhile: the turn of a transaction, the DDL lock, the dictionary latch and mutex, the mutex for writing the highest transaction id, row and table locks, room in the log.

A step takes, in this order:

1. a secondary index: its latch, then pages from top to bottom and from left to right
2. the clustered index, in the same way
3. the undo mutex of the transaction, or purge's mutex and `purge_latch`
4. the mutex of the rollback segment
5. the page with the transaction ids
6. undo pages and the header page of the rollback segment
7. page 0 of a tablespace, its inode and descriptor pages, a new page
8. the insert buffer: header page, mutexes, its tree from the root down
9. bitmap pages, by page number

`ut::ut0latch` has the same list, and checks it in debug builds.

The short mutexes of the log buffer, the lock table, the transactions and the pool come last and are never held during a wait.

## When threads block

The latches and mutexes of the list wait for each other's holders, so all of them change to blocking **together**, as the last part.
Before that:

- nobody holds one of them at an `.await`. A debug check knows the list. On a runtime with one thread, a latch
  that isn't free panics with its name instead of blocking, which makes the simulation and all tests with one thread a check of rule 2.
- the page whose buffered entries are merged after a read is an exception: it stays latched while other pages are read. It gets a mark
  "in I/O" until the merge ends, so that a step stops with `Page` instead of blocking.
- the runtime of the C interface has two workers. Two blocked tasks are enough to stop everything, if a holder needs a worker.

A blocking latch spins before it sleeps: a thread that sleeps waits 30 to 660 µs for something held for 2 µs. One limit doesn't fit
all latches, because a hot leaf is held for longer than a useful spin.

The number of a commit is drawn after the last place where the commit can stop. Otherwise the history list isn't sorted.

## Open

- Whether an old version of a row may be kept without the latch of its leaf. The survey says yes if its
  transaction has committed and the read view is registered. Shuttle has to confirm it.
