# An insert without waiting

Status: **implemented** for tables without a second unique index, part of [#901](https://github.com/inno-rs/inno-rs/issues/901). It continues
[a search without waiting](search-without-waiting.md), and uses its `Walk`.

> **Note of 2026-12-28:** The numbers of 1.0.6 in this document are from a build without its atomics, so they don't show how fast it really is. See [the results log](../../book/reference/performance/log.md#2026-12-28--106-was-measured-without-its-atomics-901).

## The idea

An ordinary function inserts one row, if every page is in memory and every latch and lock is free.
Otherwise it returns `None`, and the insert starts again in the ordinary, asynchronous way.

A search changes nothing, so it can give up at any point. An insert can't: once a page has
changed, it has to finish. So the function has two halves. The first one decides, and may return
`None`. The second one changes pages, never waits, and returns `Some`, with the row inserted or with
an error.

## Which inserts

The short way returns `None` at once unless all of this holds:

- The transaction is active, has an id, holds the IX lock on the table and has an undo log for inserts.
  [The first insert](first-insert-without-waiting.md) of a transaction gets these three on the way.
- The table has a primary key, no other unique index, no foreign key in either direction, and isn't compressed.
- No value has to be stored outside the page. So the row is shorter than 8.2 KB, and the room of one step in the log is
  enough for it.
- Purge doesn't ask for a delay, and this isn't a change of the dictionary.

## The first half: decide

| | Step | What it leaves behind if a later one fails |
|---|---|---|
| 1 | Take the turn of the transaction, and check its state, the table and the values | nothing: the turn is given back |
| 2 | Build the index entry | buffers that the ordinary way overwrites |
| 3 | Reserve room in the log files, and in the log buffer | nothing: a guard gives both back |
| 4 | Latch the index shared, then the pages from the root, shared, and the leaf exclusively | nothing that matters: the latches are released. The leaf, and after step 5 the pages above it, may count as used once more |
| 5 | On the leaf: no page to the right to go to, no split to finish, no record with the same key, and room for the record without reorganizing the page: behind the other records, or in the place of the one that was removed last | nothing: it only reads |
| 6 | Look for locks on the next record. If there is any, return `None` | nothing: no request is put in the queue |
| 7 | Take the mutexes of the undo log and of the rollback segment, latch the last undo page exclusively, and check that the record fits | nothing: they are released |

From here on, nothing returns `None`.

Some of these steps need an explanation.

**The log buffer (3).** Room in the log files isn't enough. A commit also waits if the buffer of the log is
full, and then the pages have changed already. So the log gets a second kind of reservation: under the
mutex of the log, a number of bytes that other groups leave free. All these reservations together get at most a quarter
of the buffer. A group is always shorter than half of the buffer, and `append` asks for 5/4 of its length and a small
margin. So the largest group still fits beside all reservations once the buffer has been written out, and its commit waits for that
write, as today, but never for a reservation. (This needs a buffer of at least 32 KB, and a smaller one gives no
reservations. The default is 384 KB.) If it holds a latch that the short way wants, the short
way returns `None` and gives its reservation back, because it never waits.

**The log files (3).** The ordinary way first looks after the log (`Log::free_check`) if it is told to: the
buffer is more than half full, old pages have to be flushed, or a checkpoint is due. The short way does the first of these
itself, because it only starts a task that writes the buffer, and goes on. For the other two it returns `None`. A thread
of the C interface isn't in the runtime and can't start a task. So one row goes the ordinary way for each such write.

**The leaf (4).** The level of the page above says that the next page is a leaf, so it is latched
exclusively at once. If the root is itself the leaf, that isn't known before it is latched shared, and
the short way returns `None`. As soon as the leaf is latched and has passed step 5, the pages above and
the index are released, because the commit shouldn't hold the root.

**A key that exists (5).** A record with the same key can be a duplicate, or one that is marked as
deleted. Both need locks or an update, so both go the ordinary way.

**Room on the leaf (5).** The ordinary way sometimes splits a page before it is full, if rows arrive in order. The
rule is moved into one function that both use, so that the trees stay the same.

**Locks (6).** `rec_insert_check_and_lock` puts a request in the queue if there is a conflict. The short way
needs a variant that only looks. The answer stays valid, because a new lock on the next record needs a latch
on the leaf, which the insert holds exclusively. That is true for all callers that create, move or inherit record locks: reads
and changes of a row, splits, merges, raising and lowering the root, discarding and reorganizing a page, and the removal of a record
by purge or a rollback. Each of them has latched the page that gets the lock, also if the lock comes from a neighbour. A
request that already waits is in the queue, so the short way sees it. There is no lock to inherit either, and the new record is
locked implicitly by the id of its transaction.

**Undo (7).** An upper bound for the size of the record is computed first. If the page has that much room, the record goes
straight into it (`Trx::undo_put`). Otherwise the record is built outside of the page, and the page gets it if it fits
(`Trx::undo_reserve` and `Trx::undo_write`). In 1.0.6, a record that doesn't fit is noticed while it is written.

## The second half: change

| | Step | If it fails |
|---|---|---|
| 8 | Write the undo record, in the mini-transaction that has latched the leaf | Only if the page is damaged. The engine stops if the undo page has changed already |
| 9 | Set the roll pointer in the entry | can't fail |
| 10 | Insert the record on the leaf, with its log record | Only if the page is damaged. Then step 11 commits the undo record alone. The result is `Some(error)`. The C call and the async function both pass it to `handle_error`, as `row_insert_for_client` does today, and that rolls the statement back with the undo record |
| 11 | Commit the mini-transaction, release the pages and then the mutexes of step 7 | The commit can only fail if the log has failed. The engine stops, as today |

After a crash, the undo record and the row are either both there or neither. A panic is handled as in the
ordinary way: whoever drops a mini-transaction that has changed pages stops the engine. A
dropped call isn't possible between the steps, because nothing in them is `async`.

## The other indexes

Then the other indexes get their entries, one after the other. An entry has no undo record of its own: a rollback finds
it through the row, and doesn't mind if it isn't there. So each index is a mini-transaction of its own, as in the ordinary
way, which writes the same pages and the same log. The short way runs the same step (`index_entry_step`) as the
ordinary one, once. It stops there in these cases:

- A page isn't in memory or is latched by somebody else, or the log has no room.
- The leaf is full, so that the entry needs a split, or a split that it meets is still to be finished.
- Another transaction has locked the gap. The step takes its request back, and the ordinary way makes it again.

Then the row is in some indexes, and the insert can't begin again. So the result is `Some(half)`, and `Cursor::end_change`
goes on in the ordinary way with the index that has stopped. Until then:

- **The transaction stays taken.** `HalfChange` has the turn of its transaction, as a statement that waits. No other
  statement, commit or rollback gets in between, so none of them meets a row that isn't in all indexes.
- **The rest counts as unfinished.** It is a `Finish`, which belongs to the transaction and not to the caller. If the
  caller drops it, a task takes it over before the turn is given back. The next statement and a shutdown
  wait for that task. If the rest had not begun, the task rolls the statement back, because the caller has heard of an
  error, or has given up. If it had begun, it ends as in the ordinary way: a wait for a lock is interrupted, and the
  statement is rolled back.
- **After an error or a panic** it is as in the ordinary way too. The statement is rolled back with its undo record,
  which removes all entries that are there. After a panic the whole transaction can only be rolled back. This is
  settled before the turn is given back, wherever the panic happens (`Trx::run_part`).
- **After a crash** recovery does the same with the undo record. This state isn't new: the ordinary way has it between two
  indexes as well.

Other transactions may see the row in one index and not in the other. That is so in the ordinary way too, and they decide by
the id of the transaction in the row.

A second unique index needs a search for duplicates with locks first, so such a table goes the ordinary way.

## One mini-transaction

This is about the clustered index.

An insert commits three mini-transactions in the ordinary way, and 1.0.6 two. The third one is empty.
`index_entry_low` commits, as `row_ins_index_entry_low` does in 1.0.6, and `row_ins_step` commits the same object
again, for the case that something is left.

The short way has only one: the undo record and the row are in the same group of the log. This is right for these reasons:

- **After a crash.** With two groups, recovery finds neither, only the undo record, or both. With one group it finds
  neither or both. So there is no new state, and one less. An undo record without its row stays possible in the ordinary
  way and after an error, so the rollback still has to expect it.
- **On disk.** Both pages get the end of the group as their LSN, and a page is only written after the log up to its LSN. So
  neither can be on disk before the log of both is.
- **Latches.** The order stays: the leaf, the mutexes of the undo log, the undo page. The undo page and the mutexes are now
  held until the row is written. Nothing in between waits. Only the same transaction and its rollback want the undo page,
  and the mutex of the rollback segment is held during one insert on a page more, but not during a commit of its own.
- **Others.** Nobody finds the undo record before the row has its roll pointer, and the leaf is latched until the end.
- **Between the two.** Nothing can fail there for lack of room. The room on the undo page, on the leaf and in the log, and
  the formats that the short way doesn't know, are all checked before the undo record is written. What is left is damage that only the
  insert itself finds. Then the undo record is committed alone, or the engine stops if the leaf has changed.
- **After a panic.** The mini-transaction is dropped with a changed undo page, and that stops the engine, as
  everywhere else. The page has no log, so nothing writes it any more, and the next start finds neither the record nor the row.

## The undo record in the ordinary way

Steps 7 and 8 are a function of their own. `Trx::report` tries it first, for updates and
deletes as well, and takes the ordinary way if it returns `None`. So it helps every change of a row, and it
can be built and measured first.

## What it saves

Instructions for one insert of `ib_perf1`, with one thread and everything in memory, measured with callgrind and
40,000 rows. "Before" already has the undo record that is written without waiting. The estimate is the one from before
this was built, as a comparison.

| Part | estimate | measured |
|---|---:|---:|
| Around the insert: the program, the C call, the tuple, the statement | 3,030 | 1,750 |
| State, system columns, index entry | 1,700 | 2,300 |
| Room in the log, way down the tree | 4,350 | 5,550 |
| Checks on the leaf, locks | 500 | 400 |
| Undo record with its commit | 1,700 | 2,800 |
| Insert on the page with its log record | 3,200 | 3,400 |
| Commit of the leaf | 700 | 700 |
| Inserts that still go the ordinary way | 490 | 950 |
| The rest | | 435 |
| **Sum** | **15,670** | **18,285** |

| For one insert | before | now | 1.0.6 |
|---|---:|---:|---:|
| Instructions | 24,851 | 18,285 | 8,847 |
| Atomic operations | 118 | 82 | 45 |
| Code that runs, in KB | 92 | 50 | 26 |

So an insert needs 2.07 times as many instructions as in 1.0.6, against 2.81 times before. **That alone doesn't
reach 1.5**, for which it would have to be 13,270. The largest parts that are left are the search within the pages (3,060),
the allocations (1,600), and the conversion of the entry into a record (1,070). Time isn't the same as
instructions, and it isn't measured yet.

## What comes later

- **Tables with a second unique index.**

## How it is tested

- Both ways insert the same rows into tables with one to three indexes, and the pages are compared.
- An insert stops at another index because of a lock or a page that isn't in memory. It goes on, is dropped before or while it waits, or
  waits for too long. Afterwards all indexes have the same rows, and nobody gets the turn of the transaction before that.
- A crash between two indexes, and a panic at each event of an insert, in one go or after a stop: no index has the row afterwards,
  and the transaction can't commit.
- Shuttle, with the API: an insert waits between two indexes while another handle rolls its transaction back. The planted mistake is a
  rest that gives the turn back before it begins.
- For each condition and each latch or lock of the first half, a test makes just this one fail. It
  checks that the result is `None`, that the pages, the locks, the log and the undo log are unchanged, that no
  room stays reserved, and that the ordinary way then inserts the row.
- Both ways insert the same random rows into two tables, and the pages are compared byte by byte.
- The same with rows that go into the gaps that splits and purge have left, in all three page formats. Nearly all of them have
  to go the short way, and after a crash the log gives the same pages again. The planted mistake is a gap that is one
  byte too small.
- A log buffer that is nearly full: the short way returns `None`, and never waits after a change.
- An error planted between steps 9 and 10, once in a C call and once in the async function: the statement is rolled back, the
  table is as before, and the transaction can go on.
- The largest possible group is committed while as much as possible is reserved, and it finishes without the
  reservations being given back.
- A crash between steps 8 and 11: the error between steps 9 and 10 is planted, and the engine crashes before the
  rollback. Recovery rolls the undo record back and finds no row for it.
- Shuttle, with whole databases: inserts in the short way beside splits, merges and locks on the gap. The planted mistake
  is a look at the locks before the leaf is latched. These databases have no log, so there the reservation always succeeds.
- Shuttle, with the API: inserts in the short way while another handle rolls their transaction back. The planted mistake
  is a look at the state of the transaction before the insert has its turn.
- Shuttle, with the log alone: reserved groups are appended to a buffer that others fill. The planted mistake is
  an append that ignores the reservation.
