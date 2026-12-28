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
| `LogRoom`, `Frames` | waits for room in the log, or for free frames |
| `Grow` | makes the file of a tablespace longer, and notes if that fails |
| `Table`, `Dictionary` | loads a table, or waits for the dictionary latch |
| `Failed` | returns the error |

## Rules

1. A step returns `Stop` only **before its first change**, and has released all its latches by then. An undo record
   counts as a change. If an update wrote its undo record twice, purge could free the pages of the old long
   value twice.
2. No latch of a page or an index is held across an `.await`, and neither is a mutex that a step takes. The dictionary
   latch, the DDL lock and the turn of a transaction are no latches in this sense: they are held over waits on
   purpose, and a step never blocks for them.
3. Pages that were waited for stay **pinned, without a latch**, until the next try has ended. Otherwise two operations
   in a small pool can evict each other's pages for ever. The number of pins has a limit.
4. A page that is missing after the first change is a mistake in the step. Tests stop with an error, and release
   builds count it and wait as today. (The issue proposed that the thread reads it and blocks. But `io_uring`
   and the simulated disk have no such read.)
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

## Open

- Whether a mutex or the insert buffer needs another order when threads block, and what that means on a
  runtime with one thread.
- Whether an old version of a row may be kept without the latch of its leaf. The survey says yes if its
  transaction has committed and the read view is registered. Shuttle has to confirm it.
