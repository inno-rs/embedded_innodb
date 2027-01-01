# A synchronous core

This is the design for #1029. It comes from a survey of all waits in the engine at ef9075bc, and was built with #1055.
What was built otherwise than planned is described here as it is now. What is still missing is at the
[end](#not-built-yet). The speed **has not been measured yet**.

## The aim

There is one version of each operation, and it is a plain function. Waiting for the disk, a row lock or the log
happens in a layer around it. Before, the engine was async down to the access of a single page, and the fast paths of
#901 had added a second, plain version of the frequent operations. The two versions differed in more than the waiting:
they locked different gaps, wrote one or two mini-transactions, and looked for free room in different places.

The gain is **one place for each rule**, and no half-changed page when a caller drops a future. It isn't mainly fewer
lines, and it isn't mainly speed either, because the frequent paths were plain already. Operations that miss the fast
path, such as inserts with random keys, should gain, but that is an expectation and not a result.

The fast paths of #901 still exist. They try an operation once and leave everything unusual to the steps.

## The unit is one step

A statement can't start again from its beginning: an insert would find its own row as a duplicate. The unit that
starts again is therefore a **step**, which is at most one mini-transaction. The state of the statement (the index it
has reached, the step within the entry, the long values still to be stored) lives outside of the step, in `InsNode`,
`UpdNode` and `BtrPcur`, as it did before for lock waits.

A step is a plain function that returns `Result<T, Stop>`. The loop around it is written once, in
`src/mtr/mtr0env.rs`:

```rust
let mut waits = Waits::new(env);
loop {
    let r = {
        let mut m = env.mtr().await?;
        m.take_from(&mut waits);        // the frames that the last wait has brought
        let r = step(&mut m);
        let r = m.end_of_step(r, 0);    // did it fail or stop after a change?
        let committed = m.commit_now(); // gives all latches back
        r.and_then(|x| Ok(committed.map(|_| x)?))
    };
    match r {
        Ok(x) => return Ok(x),
        Err(stop) => waits.wait(stop).await?,
    }
}
```

That is `PageEnv::step`, a little shortened. `PageEnv::read_step` is the same for a step that only reads, which needs
no room in the log. `fut0fut::waiting` is the form for a caller that has a mini-transaction already: before each wait
it releases what the function has latched since it began. Such a caller should hold no latches of its own. A few
operations use `Waits` directly, because something has to happen between two tries, such as the wait for a row lock in
a search.

The loop is also where the simulation stops, switches tasks and cuts the power. With whole statements as plain
functions it would lose these moments, and all tests would stay green while they check less.

## Why a step stops

| `Stop` | The outer layer |
|---|---|
| `Page` | reads the page, and keeps it pinned until the operation has ended or has too many |
| `PageInIo` | waits until the read of the page, or the merge of the insert buffer into it, has ended |
| `PageLatch`, `IndexLatch` | waits until the latch is free in this mode, and gives it back at once. The page stays pinned. After its wait, a reader may pass a waiting writer once (rule 8) |
| `NewPage` | waits until others have given back the latch of a page that is about to be created. It doesn't look at what the page was, and never reads it |
| `LogRoom` | waits for room in the log files, and the next try gets it. Given back, it could be refused then, because nobody overtakes those who wait |
| `Frames` | waits for this many free frames, for all new pages of the step together (rule 4) |
| `Grow` | makes the file of a tablespace longer, or notes that it can't. Then the next try does without |
| `OldEntries` | removes the entries that the insert buffer still has for a page which is about to be used again |
| `IbufExcess` | gives back the free pages of the insert buffer that it doesn't need |
| `Turn` | gives the others a turn |
| `Failed` | returns the error |

A row or table lock isn't a `Stop`. The step puts its request into the queue and ends with the error `LockWait`, and
the statement waits outside of its steps (`RowEnv::suspend`). A search that stops for something else before it has its
lock first locks the gap. Otherwise somebody could insert a row there that it would miss. The dictionary is latched,
and a table loaded, before a step begins.

## Rules

1. A step returns `Stop` only **before its first change**. An undo record counts as a change. If an update wrote its
   undo record twice, purge could free the pages of the old long value twice.
2. No latch of a page or an index is held across an `.await`, and neither is a mutex that a step takes. The dictionary
   latch, the DDL lock, the turn of a transaction and the mutex for writing the highest transaction id are no latches
   in this sense: they are held over waits on purpose, and a step never blocks for them. `wait_for_stop` is the only
   place that waits for what a step needs, and it checks in debug builds that the task has no latch. There are two
   exceptions: a page into which entries of the insert buffer are merged after a read (see below), and the latch of an
   index whose whole tree `btr_validate_index` checks in a test.
3. Pages that were waited for stay **pinned, without a latch**, the last 16 of them. Otherwise two operations in a
   small pool can evict each other's pages for ever. Frames are the exception. If the pool can evict nothing for a
   page that is read or for a new one, the operation gives up its pins before it waits for others.
4. A step gets the frames for its new pages **all together or none**. It takes free frames, or evicts clean pages
   itself, but it only looks at a few. If there aren't enough, it gives back those that it has, and stops with the
   whole number. `BufferPool::reserve` serves such operations in the order of arrival, and the next try takes the
   frames with it. An operation that has given up its pins ten times goes in circles, because the pool evicts its own
   pages for the frames that are missing. From then on it waits for the frames of its pages, too. It fails with
   `OutOfMemory`, before its first change, if the pool is smaller than that, if one wait takes longer than
   `alloc_wait`, or if it has given up its pins 100 times.
5. A step that stops or fails **after its first change** has left half a change. Then the engine stops, also in a
   release build and with any error. Nothing of the change gets into the log, and the next start undoes the rest. See
   [the safety net](#the-safety-net).
6. A thread **blocks for a latch only when no holder of that kind of latch waits any more.** Otherwise blocked threads
   can take all workers of the runtime, and the holder never goes on. With one worker, a single blocked thread is
   enough. Today that is so for the mutexes of the insert buffer, of purge, of a rollback segment and of a
   transaction's undo logs (`StepMutex`). The latches of pages and indexes are only tried, and a step that doesn't get
   one stops.
7. What is written to the files and the log stays the same, except where the borders of mini-transactions moved.
8. A waiting writer stops new readers of a page, as soon as it was woken in vain or has waited for 0.5 ms
   ([D18](buffer-pool.md)). Then **a reader that has waited for the shared latch of a page may still pass
   it once**, at its next attempt on this page. The wait gives the latch back, so the reader would otherwise lose the
   turn that it has waited for: on a page that is changed all the time, the next writer already waits, and the reader
   starts again and again. A page that is latched exclusively still stops it. The writer doesn't starve, because the
   next wait of the reader is behind it. The latch is only tried, so this can't be a part of a deadlock. `Kept` notes
   the page, and the next attempt uses the note up.

## The safety net

Rule 1 says what a step has to do. The end of each step checks whether it did, because a mistake would otherwise write
half of a change into the log. All loops that run steps, and `commit_after`, ask the same functions,
`FilePages::end_of_step` and `stop_after`:

- A `Stop` after a change is a bug. The engine stops, and a debug build panics.
- An error after a change stops the engine, too, unless the change can stay.

Some changes can stay although the operation fails: a file that has become longer, a page that was reorganized, a
raised root, a higher `PAGE_MAX_TRX_ID`, an undo record whose row then didn't change. Whoever makes such a change
calls `whole_after(was_half)`. `was_half` is what `has_half_change` said before, so the call never excuses something
that others had half done. It counts only until the next change, and it allows an error but never a stop.

A page that is missing after the first change isn't read by the blocked thread, as the issue had proposed, because
`io_uring` and the simulated disk have no such read.

## Changes of the tree

A change that may split or merge pages has to know all its pages before it changes one. There are three ways to that.

- **Splits in steps**, in the prefix format, hold the shared latch of the index. Each step cuts one page or adds one
  node pointer. The possible orders in which it takes its one or two new pages are listed (`btr_blink_orders`), and
  only their allocation runs on copies.
- **Simple splits** hold the exclusive latch of the index, but only their allocation runs on copies, too. The row goes
  to a leaf that isn't compressed and isn't the root, it fits on its half, and the father has room for the node pointer.
  So the split takes one new page, and the plan names everything else. The plan (`plan_simple_split`) asks the same
  functions as the split, and the pages stay latched in between. It also builds the node pointer, so it knows its exact
  size, and one byte less room in the father makes the split one of the third kind. If the father isn't the root, the
  root stays as it is, and the split releases it together with the index, before it moves the records. A debug build
  still runs each such split on copies, after everything is latched. That run must not latch another page, and the real
  pages must be the same afterwards.
- **All other splits, merges and pessimistic deletes** hold the exclusive latch of the index. They run **on copies
  first** (`btr_run_ahead`):
  1. The pages that the plan names (`pages_of_a_change`) are latched by page number: the pages that may be split or
     merged, their neighbours, and the ways to them. In the old format they are at most three pages on each level,
     `3H-2` for `H` levels.
  2. The reservation of extents and the undo record run on copies.
  3. The change itself runs on copies of the pages (`Ahead`), with the same functions as later. It latches each page
     that it meets, and stops if one is missing. That can happen at any time, because nothing real has changed yet.
  4. At its end it creates exactly the pages that it has taken. All frames come together (rule 4).
  5. The bitmap pages are latched, by number.
  6. The extents are really reserved. This is the first change. The undo record follows.
  7. The same change runs again, on the pages.

  The second run takes the same way, because the latches of the index and of page 0 of the tablespace are held from
  the first run on. The run on copies writes no log, moves no row locks and leaves counters and modify clocks alone.
  It doesn't look at bitmap pages; an empty page stands in for them.

  The plan was an estimate before, and a compressed page that is split again and again had no exact one. In the tests
  a change now creates at most five new pages, and at most four in compressed tablespaces, where up to 26 were asked
  for before. The price is that the work of a split or merge is done twice, and a compressed page is compressed twice.
  What that costs isn't measured.
- **Allocation:** page 0 of the space is latched first and stays latched, so a dry run finds all other pages (`ahead!`
  in `src/fsp/fsp0ahead.rs`). This is where the run on copies comes from.
  A new page gets a copy only when something reads or changes it.
  An undo record that needs a new page has a dry run of its own in `undo_reserve`, for all that `undo_write` is going
  to do. So the allocations in `undo_write` run only once, without `ahead!`. A debug build checks that `undo_write`
  latches no page.
- **Merges in the prefix format:** one level in each step. They know their pages, and only freeing the empty one runs
  on copies.
- **Undo and splits:** the undo record is a change, so the space for a split has to be reserved before it. But the
  reservation keeps page 0 of the tablespace latched. If the undo log then needed a new page in the same tablespace,
  in a mini-transaction of its own as before, the thread would wait for itself. That can happen for an index in the
  system tablespace. So a split writes its undo record in the **same mini-transaction**, as the short insert does.
  Adding an empty undo page in a step before is no way out: recovery, also that of 1.0.6, takes a log with an empty
  last page for empty, and would skip the rollback. The insert buffer gives back its excess pages between two steps
  (`Stop::IbufExcess`), because that uses mini-transactions of its own.
- **Long values:** one page in each step. The reference in the row says how far the value has got.

## What stays async

The functions around the steps: a statement with its lock waits, DDL, foreign key checks between two steps, start,
shutdown, recovery, the flusher, checkpoints, the log writer, `fil`, `os`, and the public Rust interface. `btr`,
`row`, `trx` and `ibuf` still have async functions, too. They are mostly loops around plain functions of the same
work.

No async function runs inside of a step.

`tests/plain_modules.rs` fails if any other function of `btr`, `data`, `fsp`, `fut`, `mach`, `page`, `rem`, or of the
modules of steps in `ibuf`, `mtr`, `row` and `trx`, begins to wait. It lists the functions that may, each with the
reason. It also lists the modules of the outer layer, and fails if any other module of the engine waits.

## The order of latches

From the outside to the inside. What waits for tasks or users stays in the outer layer, and nothing of the core is
held meanwhile: the turn of a transaction, the DDL lock, the dictionary latch and mutex, the mutex for writing the
highest transaction id, row and table locks, room in the log.

A step takes, in this order:

1. a secondary index: its latch, then pages from top to bottom and from left to right; then the clustered index, in
   the same way
2. purge's mutex
3. the page with the transaction ids, and the dictionary header
4. undo pages and the header page of the rollback segment
5. page 0 of a tablespace, then its inode and descriptor pages, and new pages
6. the insert buffer: header page, its two mutexes, its tree from the root down
7. bitmap pages, by page number
8. the mutex of the transaction's undo logs, and that of the rollback segment. Whoever has the latter waits for
   nothing else

`ut::ut0latch` has the same list (`Level`), and checks it in debug builds wherever somebody waits for a latch. A latch
that is only tried can't be a part of a deadlock, so it may be taken against the order: the pages of a plan are tried
by page number, for example. It only goes into the list of what is held. Whoever has page 0 of a tablespace is alone
with its inode and descriptor pages, and whoever has an index exclusively is alone with its inner pages. These may
also be taken later than the list says.

The short mutexes of the log buffer, the lock table, the transactions and the pool come last and are never held during
a wait.

The page whose buffered entries are merged after a read is the exception to rule 2: it stays latched while other pages
are read. It counts as being read until the merge ends, so a step stops with `PageInIo` instead of waiting for its
latch.

The number of a commit is drawn after the last place where the commit can stop. Otherwise the history list isn't
sorted.

## Not built yet

- **One run instead of two.** The change on the copies could be published, with its log records and the moves of the
  row locks held back until the end. Then nothing is done twice.
- **Latches of pages and indexes that block.** Then no step begins again because of a latch, and nobody can lose the
  race for one again and again. The latches wait for each other's holders, so all kinds have to change **together**,
  and the order of latches must hold everywhere, because a wrong one is a deadlock then and not a second try. The page
  into which the insert buffer is merged needs a solution first: the runtime of the C interface has two workers, so
  two threads that block for such a page stop everything. A blocking latch also has to spin before it sleeps: a thread
  that sleeps waits 30 to 660 µs for something held for 2 µs. One limit doesn't fit all latches, because a hot leaf is
  held for longer than a useful spin.
  **Decided on 1 January 2027: this isn't built,** because the numbers promise little. A thread already tries for up to
  20 µs before it sleeps for a page, 99.5 % of the searches of YCSB C succeed at the first try, and with popular keys and
  16 or 32 threads 1.0.6 slept more often than this engine, although its latches block (303 and 1,504 times for 1,000
  transactions of YCSB A, and 285 and 499 here). What the repeated steps cost was never counted.
- **Speed.** Nothing of the whole change is measured. Things to look at: the second try after a stop, a split or merge
  that runs twice, and the latches of all pages of a split, which are held for longer.
