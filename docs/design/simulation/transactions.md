# Scenarios: transactions, locks, MVCC and purge

The code is `main` at 3ac3184 (#340). During the work the Shuttle tests for read views and purge were merged, so they count as existing tests here. Paths are below `src/` unless they start with something else. "1.0.6" is `oracle/innodb-c/embedded_innodb`.

How to read the tables:

- **Must hold** is what a test would assert.
- **Coverage** is `covered` (a test really produces the situation), `by luck` (a test can get there, but nothing makes it, and nothing tells whether it did), `decided` (no test of its own, for the reason that is given) or `none`. I opened the tests that I name, except where the last section says otherwise.
- **Tool** is the best one, with what it needs. *Shuttle-trx* means the harness of `read/read0read_shuttle_tests.rs` (real transactions, undo log and purge under Shuttle, the table is a map). *Shuttle-row* is the harness of `row/row0shuttle_tests.rs`, the same with real B-trees and record locks. *Sim* is the simulated disk of `tests/test0sim_engine.rs`, *sim+events* is #332, and *cancel* is a new wrapper that polls a future `n` times and then drops it, for every `n`.
- **Risk** is high (lost or wrong data, or the database does not open), medium (hang, crash, wrong error) or low (slow, leak).
- There are 115 scenarios: 107 covered and 8 decided. The risk is high for 72, medium for 35 and low for 8.
- `[B1]` points to the list of suspected bugs, which comes first.

---

## 1. Suspected bugs

These come from reading the code. Nothing was reproduced on the whole engine. For B2 an existing unit test shows the mechanism, and I ran that test.

The README promised: "Engine futures are cancellation-safe: dropping one leaves no page latched and no mtr half-applied." B1 to B4 broke this promise, or what a caller will take it to mean. The C API can't drop futures. A Rust caller does it with every `tokio::time::timeout` or `select!`.

### B1. A statement that is dropped while it waits for a lock stays half done, and can be committed

**Fixed** (#353): the statement owns its work (`trx/trx0finish.rs`). If it is dropped, a task takes it over: it stops waiting and rolls the statement back, and the next call of the transaction waits for it (`statement_dropped_at_a_lock_wait`). What follows is the old behavior.

1. T1 inserts a row with the value `k` in a unique secondary index, and stays open.
2. T2 calls `insert_row` with another primary key and the same `k`. The clustered record is inserted and its mini-transaction committed. Then the duplicate check waits for T1 (`row/row0ins.rs:225`, `row_insert_for_client` 540).
3. The caller gives up, for example with `timeout(1 s, cursor.insert_row(..))`. The future is dropped. `LockWait::drop` removes the request (`lock/lock0lock.rs:1782`), but nobody rolls back the statement: only `handle_error` does that (`row/row0env.rs:183`), and it is not reached.
4. The caller commits T2, or goes on with it.

The row is now committed without its secondary entry. A scan of the primary key finds it, a scan of the secondary index doesn't, and uniqueness was never checked. An update (`row/row0updn.rs:711`) and a cascade behave alike. *Sure: high.* No mini-transaction is open during the wait, so the debug assertion of B3 does not fire either.

### B2. A rollback step that fails or is dropped is never repeated, and its change gets committed

**Fixed** (#353): the record leaves the log only after it was applied, so the next rollback applies it again. `row/row0undo.rs` says why that is harmless for every kind of record, and `a_failed_rollback_is_repeated` tests it with failed reads. A dropped rollback runs to its end in a task, and after a failed one a commit gives the error and rolls back everything (`failed_savepoint_rollback`). What follows is the old behavior.

1. `roll_pop_top_rec` (`trx/trx0roll.rs:137`) takes undo record N off the log in memory and lowers `undo_no` to N.
2. `row.undo_insert` / `undo_modify` (lines 216, 218) returns an error (failed read, `OutOfFileSpace`), or the future is dropped in it.
3. The transaction is still active. The next rollback goes on with record N-1. At its end it truncates the undo log from N on and commits.

Change N stays in the table as if committed. The public ways to get there are `savepoint_rollback(&self)` that fails or is dropped and is followed by `rollback()`, `commit()` or a drop of the handle, and the statement or deadlock rollback inside `handle_error` that fails and is followed by the same. The test `rollback_error_from_row_layer_is_returned` (`trx/trx0roll_tests.rs:562`) even asserts it: after the failed rollback the second one undoes nothing and ends the transaction. I ran it, and it passes. 1.0.6 stops the process in this case (`row/row0undo.c:356`), so that recovery does the rollback. *Sure: high.*

There is a second form: `pop_top_rec` can set the new top and then fail to read it. From then on `pars.undo_no + 1 != inner.undo_no` gives `Corruption` at every attempt, and the transaction keeps its locks until a restart.

### B3. A future dropped inside a mini-transaction leaves unlogged changes in the pages

**Fixed for insert, update and delete** (#353): the task of B1 runs the mini-transaction to its end (`statement_dropped_in_a_mini_transaction`). What follows is the old behavior.

`Mtr::drop` (`mtr/mtr0mtr.rs:1190`) logs an error and lets go of the latches. A debug build panics, and `dropping_modified_mtr_is_a_debug_error` expects that. In a release build the frames keep changes that are not in the redo log, and others see them.

One way: an insert splits a page, has moved records, and waits for the read of a sibling or for a new extent. The caller's timeout drops the future. The tree in memory is now half split. Later changes to these pages are logged against a state that recovery doesn't have. The same goes for the undo page mini-transactions in `Trx::report` (`trx/trx0trx.rs:422`), for `commit_with_lsn` (577) and for `try_truncate`. The only existing cancellation test, `cancelled_mtr_releases_everything`, drops a mini-transaction that has changed nothing. *Sure: high that it can happen, not measured how often.*

### B4. A commit or rollback that is dropped, or a rollback that fails, leaves a transaction nobody can end

**Fixed** (#353), except for a commit that fails: a dropped commit or rollback runs to its end in a task, and a failed rollback is tried once more in the background. What follows is the old behavior.

`Trx::commit_with_lsn`, `rollback` and `release` of the API take the inner transaction out of the handle before they await (`api/api0trx.rs:223-267`). If the future is dropped then, `Drop for Trx` (870) finds nothing to roll back.

1. T1 updates row 1 and calls `timeout(.., trx.commit())`. The future is dropped while it waits for the rollback segment mutex, for a page or in `flush_max_trx_id`.
2. T1 stays `Active` in the transaction list with all its locks.

Everybody who wants row 1 gets a timeout until the engine restarts, and purge can't go past T1. The same follows if `t.rollback()` returns an error. If the drop comes later, in the cleanup of the insert undo log (`trx/trx0trx.rs:624-630`), the locks are gone and the commit is in the log, but the entry stays in the list as `CommittedInMemory`, which holds purge back, and the undo segment is lost until a restart. *Sure: high.*

### B5. Shared gap locks vanish when the record that carries them is removed (as in 1.0.6)

**Fixed:** an S lock that covers a gap is passed on, at every isolation level, because at READ COMMITTED only a duplicate or foreign key check sets one. A lock on the record alone is not passed on, because an insert sets one for its duplicate check, and it would then keep others out of a gap that it doesn't need. A locking read of a key whose record is deleted therefore locks the gap too. The price is one more kind of deadlock: if two inserts of the same key into a unique secondary index wait for a third one, and that is rolled back, both get a lock on the gap, and one of the two is rolled back. What follows is the old behavior, which 1.0.6 has too (`lock_rec_inherit_to_gap`).

`rec_inherit_to_gap` (`lock/lock0lock.rs:970`) passes on only X locks of transactions that are not READ COMMITTED. The comment in 1.0.6 (`lock/lock0lock.c:2427`) says that S locks of a constraint check *should* be passed on, but its condition does not do it. The test `update_delete_does_not_inherit_s_or_read_committed` asserts the behavior.

1. A table has the rows 10 and 30. T2 inserts 20 and stays open.
2. T1 (REPEATABLE READ) looks for 15 with `LOCK_S` and an exact match. There is none, so it gets an S gap lock on the next record, which is 20 (`row/row0sel.rs:773-779`). A gap lock doesn't wait for T2.
3. T2 rolls back. The record 20 is removed, and T1's lock with it. Nothing goes to 30.
4. T3 inserts 15 and commits. T1 looks again and finds it.

No race is needed. Purge can remove the record too, but in the API a transaction opens its read view with its first cursor (`api/api0cur.rs:173`), and that holds back the purge of later deletes. With `LOCK_X` the lock is passed on and all is well.

The same hole weakens the duplicate check of a unique secondary index: two inserts that both checked, and then lost their S locks because purge removed older delete-marked records, could both insert (T-L8). *Sure: high for the phantom, low for the duplicate, which needs three tasks in short windows.*

### B6. A locking scan leaves a hole at the end of every leaf page (as in 1.0.6)

**Fixed:** a locking read locks the supremum at every level. A scan backwards comes from the first record of a page to the last user record of the page before, without a stop at the supremum, so it locks the gap after that record. A locking read that comes to the end of the table now also keeps others from inserting after the last row. READ COMMITTED still locks the supremum, as in 1.0.6, although it doesn't have to. What follows is the old behavior, which 1.0.6 has too (`row_search_for_client`).

At REPEATABLE READ and SERIALIZABLE a scan skips the supremum without locking it. The condition is `iso == ReadCommitted` (`row/row0sel.rs:744-753`, the same in 1.0.6 `row/row0sel.c:3305`), which looks turned around.

1. A table has two leaf pages, with 1 to 100 and 200 to 300.
2. T1 scans all with X locks. It locks every record, but not the supremum of the first page.
3. T2 inserts 150. The search ends on the first page after 100, so the insert checks the supremum there, finds no lock and goes on. T2 commits.
4. T1 scans again and finds 150.

No race is needed. The book knows it for the gap after the last row (`harness/tests/isolation.rs`, constant `LAST`), not for page ends. *Sure: high.*

### B7. A read error during purge or rollback counts as "nobody needs this entry"

**Fixed** (#366): the error is returned, so the rollback can be repeated, and purge keeps the entry (`a_failed_read_of_undo_keeps_the_entry`). An undo record that purge may have removed is still no error. That purge doesn't try again is B8. What follows is the old behavior.

`row_vers_old_has_index_entry` (`row/row0vers.rs:258-263`) uses `.unwrap_or_default()`, so any error ends the version chain. The comment there says that 1.0.6 does the same, but I know of no read error that 1.0.6 would return at this place.

1. Row 1 goes from the secondary key `a` to `b` (T1), then back to `a` (T2). R opens its view and sees `a`. Then the row goes from `a` to `c` (T3), which delete-marks the entry `a`.
2. R lets purge go as far as T1. Purge handles T1's undo record and asks whether any version still needs the entry `a`. The version of T2 does. To find it, purge reads the undo record of T3, and this read fails once.
3. The answer is "no", and the entry `a` is removed. R doesn't find the row through this index any more.

A rollback asks the same question in `del_mark_or_remove_sec`, and gets the same wrong answer. *Sure: a test showed it.*

### B8. Purge ends for good at its first error

**Fixed** (#366): the background task tries the same record again, after a pause that grows from 1 to 60 seconds, and logs the first error of a row of them. No record is passed over ([B9](#b9-a-dropped-or-failed-purge-batch-stops-the-truncation-of-the-history)), and meanwhile `max_purge_lag` delays no statement. If the error never ends, for example because a page is damaged, purge stays at this record, and all history after it is kept: the undo logs grow, but nothing is lost. What follows is the old behavior.

The background task runs `purge.run_until_idle(&mut row).await?` (`trx/trx0purge.rs:775`). One failed read, and the task is over. Nobody hears of it until the shutdown. The history then grows without limit, and `dml_needed_delay` keeps its last value, so with `max_purge_lag` every statement may be delayed until the restart. The record that failed is also skipped by the next purge (a trim or the shutdown), because `rec_release` runs before the error is returned (`run_batch`, 656). *Sure: high.*

### B9. A dropped or failed purge batch stops the truncation of the history

**Fixed** (#366): purge moves on only when a record is done, and there is no list of unfinished records (`arr`) any more. The next batch goes on with the same record, which is harmless as after a crash (`a_batch_goes_on_where_another_stopped`). A trim whose caller drops it runs to its end in a task (`dropped_trim`), because it could also stop in the middle of a mini-transaction. What follows is the old behavior.

`fetch_next_rec` puts an entry into `arr` and then awaits (`trx/trx0purge.rs:467-468`). If `Engine::trim_history` is dropped in the await, or in `row.purge`, or if the read fails, the entry stays. `truncate_if_arr_empty` (487) never truncates again in this run. The undo log grows until a restart. *Sure: high.*

### B10. One recovered transaction that can't be rolled back stops all others

**Fixed** (#366): the others are rolled back, and the log names the one that failed. It keeps its locks until the next start, which tries again (`a_failed_recovered_rollback_stops_no_other`). A shutdown still stops all of them. A failed rollback of a DDL still stops the start, as before. What follows is the old behavior.

`rollback_or_clean_recovered` (`trx/trx0roll.rs:310`) returns at the first error. The transactions after it stay active and keep their implicit locks. The engine only logs it (`srv/srv0engine.rs:976`). *Sure: high.*

### B11. An error that `handle_error` doesn't know leaves half a statement

**Fixed:** the statement is rolled back after every error (`api0cancel_tests::statement_with_a_failed_read`). A commit that fails before the transaction is committed now rolls it back, because its handle is gone; an error while the log of its inserts is freed no longer makes a commit fail that is in effect (`commit_with_a_failed_read`). An error in the middle of a mini-transaction still leaves half of its change (tables B15). What follows is the old behavior.

I/O errors, `Corruption` and `MissingHistory` fall into `_ => Ok(())` (`row/row0env.rs:209`), without a rollback of the statement. An insert whose second index fails with a read error returns the error, but its clustered record stays, and a commit makes it permanent. 1.0.6 ends the process for an unknown error (`api/api0misc.c:245`) and does no rollback only for `DB_CORRUPTION`. *Sure: high for the code. It is a bug only if the caller may go on after such an error, and nothing says that it may not.*

### B12. The rollback of an insert over a delete-marked row can delete the row of somebody else

**Fixed:** the record is removed only if it is still the version that the rollback restored. The steps below happened as described. In 1.0.6 they can't, because a rollback holds the dictionary latch in X mode for each undo record (`row0undo.c`, `row_undo`) and purge needs it in S mode. This port takes it in S mode in both places.

There is a second way, which needs no purge, and 1.0.6 has it too: a transaction that recovery rolls back has no lock on the record. As soon as the old version is restored, U can insert over it, and the rollback then removes the row of U. What follows is the old behavior.

`undo_modify_rec` works in two mini-transactions: it restores the delete-marked version, commits, and then removes the record if purge would (`row/row0undo.rs:606-643`). The check before the removal is `|_, _| Ok(true)`, and `restore_position` only compares the key.

1. T has inserted key 5 over a row that was deleted and committed. T rolls back and restores the delete-marked version.
2. Purge comes to the undo record of the old delete. The roll pointer fits again, so it removes the record. T's S lock on it is not passed on (B5).
3. U inserts key 5.
4. T restores its cursor, finds key 5 and removes it. The row of U is gone from the clustered index.

The three steps have to meet in one short window.

### B13. The purge view is checked, then the undo page is read, with nothing in between

**Fixed** (#338): `purge_latch` does what `purge_sys->latch` does in 1.0.6. A reader holds it in S mode over the check and the read, and purge takes a new view in X mode. The Shuttle test `undo_reads_meet_purge` got the record of another transaction before. What follows is the old behavior.

`trx_undo_get_undo_rec` (`read/row0vers.rs:61`) looks at the purge view, lets go of the mutex, and then waits for the rollback segment and the page. 1.0.6 holds `purge_sys->latch` over both (`trx/trx0rec.c:1377`). A consistent read is protected by its own view. The implicit lock check (`row/row0vers.rs:154`) and the checks of a rollback have none.

1. U looks for the implicit lock of T on a secondary record, and passes the check for an older version.
2. T commits, purge goes on, truncates the log and frees the page, and another transaction uses it.
3. U reads bytes of something else, and gets `Corruption`, or a wrong answer.

*Sure: medium.*

### B14. Transaction ids can be given out twice after a crash

**Fixed:** an id that the next start could give out again, by the value in the header, now waits until a higher value is written. The third step below happened: after ids up to 2280 were committed, the next start began at 1794.

An id that is a multiple of 256 must be written to the header, but this happens after the mutex is released, and only the transaction with that id waits for it (`trx/trx0trx.rs:315-343`, also 573). 1.0.6 writes it under the kernel mutex, before anybody can get a later id. Recovery starts at the stored value plus 512.

1. The stored value is S. The transaction with id S+256 is dropped or fails before its write.
2. The transaction with id S+512 is slow with its write. Others with higher ids commit, and their commits are durable.
3. The power fails. The next id is S+512 again. New transactions share ids with committed ones. While such a new one is open, the old rows with its id count as uncommitted.

One lost write is not enough because of the margin of 512, and the first id of each run is written before users can start. *Sure: high for the arithmetic, but it takes two events at two exact ids.*

A begin that is dropped in that write also leaves an active entry that nobody owns, which holds purge back until the restart.

### B15. A prepared transaction that was half rolled back can be committed after a crash (as in 1.0.6)

`general_rollback` accepts a `Prepared` transaction (`trx/trx0roll.rs:206-210`) and doesn't change the state in the undo header. After a crash in the middle, recovery reports it as prepared again, and `commit` makes the rest permanent. *Sure: high, but not reachable today, because the API has no XA.*

**Fixed:** a rollback of the whole transaction first marks its undo logs as active again, in one mini-transaction (`Trx::unprepare`). After a crash the next start rolls it back (T-A2). What is above is the old behavior.

### B16. With several rollback segments purge can truncate what it has not purged

`choose_next_log` (`trx/trx0purge.rs:320`) looks at the segments one after the other. A log with number 10 can come into segment A after A was looked at, while number 11 in B is chosen. If the batch ends in the middle of 11, `truncate_history` (500) uses the limit 11 for all segments and drops number 10 unpurged. *Sure: medium.* Today there is only one segment, so this matters for #339. `views_meet_purge` runs with three segments, but its assertions are about views, and nothing counts logs that were dropped without being purged.

**Fixed** (#339): purge only chooses a log below the `low_limit_no` of its view, where no lower number can come any more (`purge_misses_no_lower_number_in_another_rseg`).

### B17. An undo page leaks with 500 open undo logs (as in 1.0.6)

**Fixed:** such a log gets the state `ToPurge`. Pages that were lost before stay lost. What follows is the old behavior, which 1.0.6 has too (`trx_undo_set_state_at_finish`).

A small update undo log then gets the state `ToFree` (`trx/trx0undo.rs:1501-1523`), and purge frees only `ToPurge`. The page and its slot are lost. *Sure: high. Risk: low.*

### B18. The index entries of a row that comes back seem to belong to nobody (as in 1.0.6)

**Fixed:** a live entry belongs to the transaction that inserted the row again. The price is that others wait for that transaction, where they got an error at once. What follows is the old behavior, which 1.0.6 has too (`row_vers_impl_x_locked_off_kernel`).

1. A row is deleted, and the delete is committed. Purge has not removed the row yet.
2. T1 inserts a row with the same primary key and stays open. Its new entry in a secondary index carries no lock, so others have to find out from the old versions that it belongs to T1.
3. `impl_x_locked_by` (`row/row0vers.rs`) comes to the deleted version, which is of another transaction, and answers that nobody has the entry.
4. T2 inserts another row with the same value in a unique secondary index. It gets `DuplicateKey` at once, although T1 may still roll back. A locking read that finds the entry gets a lock on it without a wait.

`duplicate_check_waits_for_a_row_that_comes_back` tests it on one thread. *Sure: a test showed it.*

### B19. A merge with an empty page can lead to a deadlock that nobody notices

**Fixed:** who waits for the gap of the empty page asks again. What follows is the old behavior. Only the prefix format merges a page without records.

`update_merge_left` (`lock/lock0lock.rs`) moved the locks at the end of the empty right page behind those at the end of the left page. An insert that waited on the right then also waited for the owners of the locks on the left. If one of them waited for the insert's transaction, that was a deadlock. The search for deadlocks runs only for new requests, so both waited until the lock wait timeout, or for ever without one.

`record_locks_meet_a_tree_of_prefix_pages_that_becomes_lower` found it, and `merge_of_an_empty_page_finds_a_deadlock` tests it on one thread. *Sure: a test showed it.*

### B20. An old index entry seems to belong to a new row with the same key (as in 1.0.6)

**Fixed:** an entry with a delete mark doesn't belong to a transaction that has only inserted the row. What follows is the old behavior, which 1.0.6 has too.

A row is deleted, inserted again with another value, and that is rolled back. The rollback removes the row if no view needs the deleted one (`row/row0undo.rs`), but its old index entry stays until purge gets there. If T1 now inserts a row with the same primary key, `impl_x_locked_by` finds a fresh insert and answers that T1 has the old entry too. T1 gets a lock on it, although others may have one that doesn't fit. A debug build stops at an assertion, and in a release build others wait for T1 without a need.

`statements_wait_between_two_indexes` found it in one of some thousand schedules, and `an_old_index_entry_is_not_of_a_new_row` tests it on one thread. *Sure: a test showed it.*

### B21. A rollback and purge both leave an old index entry (as in 1.0.6)

**Fixed:** when the row is back, the rollback looks again at the entries that it has only marked. After a crash between the two steps an entry can still stay. What follows is the old behavior, which 1.0.6 has too (`row_undo_mod`).

1. T1 updates an indexed column from 4 to 5 and commits. The entry with 4 has a delete mark now.
2. T2 changes the column back to 4, so that the entry is live again, and then rolls back. The rollback begins with the index entry. An old version still needs it, so it gets the delete mark again.
3. Purge comes to the update of T1. The row still has the 4 of T2, so purge keeps the entry.
4. The rollback restores the row. Now nobody needs the entry, and nobody comes back to remove it.

Reads skip such an entry, so no result is wrong. But it takes room until the row gets the same value again. `statements_wait_between_two_indexes` found it, and `purge_meets_the_rollback_of_a_value` tests only this. *Sure: a test showed it.*

---

## 2. Beginning, committing and rolling back

| ID | What meets what | Must hold | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| T-C1 | The number of a commit (`trx0trx.rs:562-570`) meets a read view or purge view that is opened before the commit is done. | The view does not see the transaction, and purge keeps its undo log. | covered: `views_meet_commits` and `views_meet_purge` run real commits with views in every order; `low_limit_no_covers_committing_trx` checks one order. | Shuttle-trx, exists | high |
| T-C2 | Two commits in different rollback segments get numbers and LSNs in opposite orders. | The commit log is sorted by LSN, purge goes by number, and the floor never moves back. | covered: `floor_meets_commits` with two usable segments under PCT, with a planted bug. | Shuttle-trx, exists | high |
| T-C3 | The power fails after the commit mini-transaction, before its log is flushed (`trx0trx.rs:594` to 648). | The transaction is there as a whole or not at all, and it is there if `commit` returned with mode 1. | covered: `power_failures` on the simulation branch checks every task's commits as a prefix. On main `crash_recovery_on_*` tears the same write. `a_transfer_is_whole_or_absent_after_a_power_failure` (`harness/tests/scenarios_sim.rs`) tells it as a scenario, with a planted bug. | Sim, on the branch | high |
| T-C4 | Modes 0 and 2, and the power fails within the second before the flush. | Only the newest commits are missing, no older one than a survivor. | covered: the model of the simulation checks it for modes 0 and 2. `engine_durability.rs` only kills a process. | Sim, on the branch | high |
| T-C5 | T2 reads a row of T1 after T1 let its locks go (`trx0trx.rs:621`) but before T1's log is flushed (648), then T2 returns it to a client, and the power fails. | T2's own commit is durable only together with T1's. A read-only T2 may have shown a value that is lost, and this should be written down. | covered: `a_commit_depends_on_one_that_is_not_durable`: the second transaction changes the row of the first, whose log isn't written, and the power fails after its commit. A read-only transaction may have shown a value that is lost, as in 1.0.6. Only once the log is known to have failed, its commit gives an error (tables F13). | Sim with a reader that records what it saw | medium |
| T-C6 | The future of `commit` is dropped at any await: undo mutex, segment mutex, `flush_max_trx_id`, page reads, insert undo cleanup, log write. | The transaction ends as committed or as rolled back, all its locks go, and the list is empty. [B4] | covered: `dropped_commit`, `commit_dropped_at_the_log_write` (also with a crash) | cancel on `Trx::commit`, then check `n_locks`, `trx_list`, rows | high |
| T-C7 | The future of `rollback` or `release` is dropped, or it fails with a read error. | A later rollback finishes the job, and no lock stays. [B2] [B4] | covered: `dropped_rollback`, `failed_rollback`. **Fixed:** the rollback of a dropped handle was repeated only without a free frame. Now it is after every error that may pass: `a_dropped_transaction_and_a_failed_read` fails reads in turn, also after a DDL. `a_dropped_transaction_and_a_damaged_page` sees it end | cancel, and Sim with read errors | high |
| T-C8 | The commit mini-transaction can't be appended (`commit_lsn().await?`, log failed), after undo states were changed in the frames. | The engine stops taking changes, or the transaction is still whole. Memory (`undo.state`, still `Active`) and pages must not differ. | can't happen any more: an append never fails, because the log buffer grows. `a_commit_is_whole_when_the_log_fails` lets the log fail at each await of a commit, with a full buffer. Readers find the old rows, the new ones or an error, and the next start has the old rows | Sim with an error on log writes | high |
| T-C9 | The insert undo log is marked finished, then the read of the update undo page fails, and the mini-transaction is committed all the same (`trx0trx.rs:577-594`). | After a crash the transaction is not half committed, half active. | covered: `api0cancel_tests::commit_with_a_failed_read`. **Fixed:** a commit gets all its pages before it changes the first, in the same order as before: the headers of its undo logs, the header of the rollback segment and the log that is first in the history list. If one of them fails, nothing has changed. The transaction is rolled back then, and the engine goes on. An error after the first change stops the engine (trees X2) | Sim with a read error on undo pages | high |
| T-C10 | The crash comes after the commit, before the insert undo segment is freed. | Recovery frees it, and neither loses the rows nor rolls them back. | covered: `committed_in_memory_is_cleaned_at_startup` builds that state by hand. No real crash hits it on purpose. | Sim | medium |
| T-C11 | Freeing the insert undo segment after the commit fails with an error, which `commit` returns although the commit is done. | The caller can tell "committed" from "not committed". The entry must leave the list. | covered: `commit_with_a_failed_read` (`Unread::Segments`). The commit returns Ok, and the next start frees the log. | Sim with errors | medium |
| T-C12 | The write of the transaction id (each 256) is late, dropped or fails, while others go on with higher ids, and the power fails. | No id is used twice in the life of a database. [B14] | covered: `a_slow_write_of_the_transaction_id` holds the write up while others commit, and then cuts the power. | Shuttle-trx with a copy of the header at each step; or Sim | high |
| T-C13 | The first change or lock of a transaction is dropped or fails in that write, after the entry is in the list. (Before, it was `trx_begin`.) | The next statement repeats the write. Nothing stays in `trx_list` after the transaction. | covered: `dropped_first_statement`, `a_failed_write_of_the_largest_id_is_repeated` | cancel on the exact id | medium |
| T-C14 | An active handle is dropped with no runtime, or just before `shutdown`. The rollback is a task, and `shutdown` has to wait for it. | After the shutdown the files are consistent, and the next start rolls back what is left. The task must not touch the pool after its shutdown. | covered: `a_shutdown_waits_for_the_rollback_of_a_dropped_handle` drops the handle in a thread without a runtime, and shuts down in the rollback, with a planted bug. | Sim+events, exists | medium |
| T-C15 | A dropped handle's rollback runs in the background while the next transaction of the same task updates the same row. | The next one waits for the lock and never sees half of the rollback. | covered: `the_rollback_of_a_dropped_handle_meets_the_next_change`. The planted mistakes let the explicit and the implicit locks go before the rollback, or take the transaction off the active list. Without the explicit locks alone nothing goes wrong, because the row still has the id of an active transaction. | Shuttle-row, or an ordinary test with a slow pool | medium |
| T-C16 | User transactions are still running when `shutdown` starts (checkpoint, pool shutdown). | They get an error or are waited for, and no change comes after the last checkpoint without log. | covered: `a_shutdown_waits_for_running_calls` shuts down after different steps of a transaction, in every mode, with a planted bug. `a_shutdown_ends_lock_waits` has calls that wait for locks. | Sim+events, exists | high |
| T-C17 | A new undo segment is made (`trx_undo_create`, `trx0undo.rs:1408`) and a later step of `assign_undo` (374) fails or is dropped. | `curr_size`, slot and lists fit the pages. The segment is freed or used again. | covered for a failed read: `undo_segments_after_a_failed_read` (`New`). A dropped statement goes on in the background | Sim with errors, `check_space` afterwards | low |
| T-C18 | A cached segment is taken off the list (`trx_undo_reuse_cached`, 1441), and the read of its page fails or is dropped. | The segment is not lost. | covered for a failed read: `undo_segments_after_a_failed_read` (`Cached`). **Fixed:** the segment was lost until the next start. A dropped statement goes on in the background | as above | low |
| T-C19 | An undo record needs a new page, and the tablespace is full (`trx_undo_add_page`, 1217). | The statement is rolled back, the row and the undo log are as before, and the transaction can go on. | covered: `a_full_system_tablespace`, with `ibdata1` of a fixed size | Sim with a full disk, or a fixed size for `ibdata1` | high |
| T-C20 | All 1024 undo slots are in use when another transaction makes its first change. | `TooManyConcurrentTrxs`, nothing is changed, and it works after a commit. | covered: `no_undo_slot_is_free`, with rows. The planted mistake takes a slot that is in use. | ordinary test | medium |
| T-C21 | 500 or more undo logs are open at a commit of a small update. | The page is free or cached again some time later. [B17] | covered: `a_small_log_that_is_not_cached_is_freed`. | ordinary test, count pages | low |
| T-C22 | A redo log that is full makes a commit or a rollback wait for a checkpoint, while others hold the segment mutex. | Nothing hangs. | covered: `a_full_log_does_not_block_the_rollback_segment` (*between N7*). The simulation had found a livelock that way, which is fixed (*log B7*). | ordinary test, with a small log | medium |

## 3. Statements, savepoints and partial rollback

| ID | What meets what | Must hold | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| T-S1 | A statement is dropped while it waits for a lock, after it has changed the clustered index (`row0ins.rs:540`, `row0env.rs:135`). | The statement is undone or finished, in all indexes, whatever the caller does next. [B1] | covered: `statement_dropped_at_a_lock_wait` | cancel, plus a check that all indexes agree | high |
| T-S2 | A statement is dropped inside a mini-transaction (split, BLOB page, undo page). | The pages are as before, or the change is in the log. [B3] | covered: `statement_dropped_in_a_mini_transaction`, `statement_dropped_at_an_io` (also with a crash) | cancel at every poll in a release build, then crash and compare | high |
| T-S3 | A savepoint rollback is dropped or fails in the middle, and then the transaction is committed or rolled back. | No change since the savepoint survives. [B2] | covered: `dropped_savepoint_rollback`, `failed_savepoint_rollback`, `failed_far_back`, `a_failed_rollback_is_repeated` | cancel and Sim with errors | high |
| T-S4 | A statement fails with a read error or `Corruption` after a part of it is done. | The part is undone, or the transaction can't be committed. [B11] | covered: `api0cancel_tests::statement_with_a_failed_read` fails every read of a statement. It could be committed half done, without entries in some indexes. **Fixed:** B11 | Sim with read errors | high |
| T-S5 | A statement fails because the disk is full, and its rollback needs space too (`row0undo.rs`, the pessimistic update of `del_unmark_sec_and_undo_update` returns `OutOfFileSpace`). | The rollback succeeds, or everything is refused until a restart. [B2] | covered: `a_rollback_on_a_full_disk`, and `a_rollback_needs_pages_in_a_full_tablespace` for the space that is reserved for an undo. The rollback gives the error; 1.0.6 ends the process. The transaction stays with its locks, nobody sees its changes, and the engine goes on. The rollback is repeated in the background until there is space (`a_rollback_in_the_background_on_a_full_disk`). After a failed fsync no file can grow, and the next start undoes the rest. A small file is always full, so this needs no more than a rollback that merges two pages. `a_full_system_tablespace` undoes statements in a full tablespace | Sim with a full disk | high |
| T-S6 | An update that moves a row to another key has marked the old record deleted and waits for a lock in the insert. The state is `InsertClustered` (`row0updn.rs:322`). | After the wait it goes on where it was. After a timeout or deadlock the old row is back. | covered for "goes on": `key_update_after_a_lock_wait_does_not_block_the_tree`. The timeout and the deadlock in this state: none. | ordinary test; Shuttle-row for the order | high |
| T-S7 | A statement waits at index 2 of 3, and in that time another transaction changes the page of its cursor, or purge removes the record next to it. | It goes on at the same index, and finds its record again. | covered: `statements_wait_between_two_indexes` (both leaf formats) with a unique secondary index and purge. It found B18, B20 and B21. The planted mistakes are a statement that skips the index after a wait, and an update that begins again | Shuttle-row | high |
| T-S8 | A lock wait times out in a statement that already changed something. | Only this statement is undone, all earlier ones stay, and the locks stay. | covered: `a_timeout_in_the_middle_of_a_statement` | ordinary test with a unique secondary key | high |
| T-S9 | A deadlock victim is rolled back inside `handle_error`, and the caller rolls back or commits again, or takes a savepoint. | The second call does nothing. No savepoint of the dead transaction is found. | covered: `a_deadlock_victim_has_no_savepoint`. The planted mistake keeps the savepoints. | ordinary test | medium |
| T-S10 | A savepoint rollback of a long transaction truncates the undo log in steps (`try_truncate`, `trx0roll.rs:75`), and the crash comes between two steps. | Recovery undoes the rest once, and nothing twice (`search_clust` compares roll pointers). | covered: `a_crash_in_a_rollback`. The rollback to the savepoint frees undo pages in steps there | Sim, with transactions of many undo pages and savepoints | high |
| T-S11 | The rollback of an insert or an update removes secondary entries in mini-transactions of their own, and the crash comes between them (`row0undo.rs:460-645`). | The second rollback finds missing entries and goes on, and all indexes agree at the end. | covered for inserts and updates without large values: `a_crash_in_a_rollback` lets the engine die after every ninth mini-transaction of a rollback to a savepoint, and counts the index entries after recovery. It finds an undo that removes the row first. | Sim | high |
| T-S12 | The same statement or a second one runs on the same transaction from two tasks. | One is refused or waits (the undo mutex), and `savept_take` and `mark_sql_stat_end` of one don't cut the statement of the other. | covered: `a_failed_statement_and_another_of_the_same_transaction` had found that a failing statement also undid what the other one had done. **Fixed:** the statements of a transaction take turns (`Trx::turn`). `src/api/api0turn_tests.rs` has all pairs of an insert, an update, a delete and a DDL, and savepoints, a statement that is forgotten or dropped, and a shutdown; `statements_of_a_transaction_take_turns` runs under random schedules. The planted mistake lets nobody wait. A call that opens a table takes no turn. It waited for the dictionary mutex for ever if another call took the schema latch meanwhile. **Fixed:** it then goes on with the mutex of its own transaction: `a_table_is_opened_while_the_latch_is_taken`, and under random schedules `an_open_meets_the_latch_of_its_transaction`. | Shuttle-trx | medium |
| T-S13 | A cascade has changed the parent and three children, then waits or fails at the fourth (`row0ins.rs:1024-1041`, `row0updn.rs:711`). | The whole statement is undone. | covered for a failure: `failed_cascade_rolls_back_the_statement`. For a deadlock, a timeout or a drop in the cascade: none. | ordinary tests; cancel | high |
| T-S14 | A cascaded update returns `RecordNotFound`, which `row_update_for_client` passes on without a rollback, because it reads it as "the row to update is gone". | A cascade never returns it after the parent was changed. | decided: there is no way to get there, since the child is locked before. | ordinary test with an assertion | medium |
| T-S15 | A foreign key check lets go of the dictionary latch for its wait (`row0env.rs:135`), and the other table is dropped, truncated or altered in that time. The guard is `n_foreign_key_checks_running`. | The check goes on with the table as it is, and never touches freed pages. | covered: `a_rename_during_a_foreign_key_check`, `a_drop_during_a_cascade` and, under random schedules, `cascades_meet_ddl` in `src/api/api0shuttle_tests.rs`. A DROP waits for the transaction whose check is running, because that has locks on both tables: `a_check_waits_during_a_drop_of_both`. After a rename, a waiting check didn't find the table any more: a delete left the child rows behind without an error, and an insert got `DB_NO_REFERENCED_ROW`. So did an update with `ON UPDATE CASCADE`, because the cascade no longer recognised its own constraint. A `TRUNCATE` of a table that a check uses is refused, as in 1.0.6; no test does that. | Shuttle-row, or an ordinary test with the wait held | medium |
| T-S16 | The wait is dropped there, so that the transaction has lost the dictionary latch that it had. | The next step of the DDL gets an error, and doesn't run without the latch. **Fixed:** the transaction keeps the latch. | covered: `ddl_dropped_at_its_first_wait` | cancel | medium |
| T-S17 | More than 128 inserts into tables without a primary key are between the check of the stored value and the use of the id, and then the engine crashes. | No row id is used twice after the restart. | covered: `many_inserts_that_need_a_row_id` lets 600 inserts wait for a table lock at once. | Sim, exists | high |
| T-S18 | A cursor is on a row, and its transaction deletes the row or changes its key with another cursor, or a cascade does. Then the cursor updates or deletes the row. | `DB_RECORD_NOT_FOUND`, and no change. If the row was inserted again, the new one is changed. An update that has marked the row itself, and then waits to insert the new key, goes on. **Fixed:** the update brought the row back, and it was missing in the secondary indexes. | covered: `a_change_finds_no_row_that_its_transaction_has_removed`, `a_change_goes_on_after_it_has_marked_its_row` | ordinary test | high |

## 4. Row and table locks

| ID | What meets what | Must hold | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| T-L1 | A wait times out while the lock is granted (`lock0lock.rs:1658`). | Either granted or timed out, never both. | covered: `timeout_meets_grant`, with a planted bug. | Shuttle, exists | high |
| T-L2 | A wait is cancelled while the lock is granted or while the waiter is chosen as a victim (1687). | The next one in the queue gets the lock, and no victim mark stays for the next wait. | covered for the grant: `cancellation_meets_grant`. For the mark of a victim: `a_victim_that_drops_its_wait_can_wait_again`. | Shuttle, one more test | medium |
| T-L3 | Deadlocks of up to three transactions on rows and tables, with timeouts. | Somebody gets on, and nobody waits forever. | covered: `deadlocks`, `deadlocks_and_timeouts`. Only record locks without gaps, and one page. `one_of_two_sessions_gives_way` (`harness/tests/scenarios_sim.rs`) does it with two sessions of the whole engine, with a planted bug. | Shuttle, exists | medium |
| T-L4 | A gap or next-key lock meets insert intentions of two others, which then wait for each other. | A deadlock is found, or both insert. | covered: `two_inserts_into_a_gap_that_both_have_locked`. One of them is the victim of a deadlock. Under schedules only `random_sequences_keep_invariants`, on one thread | Shuttle, extend the lock test | medium |
| T-L5 | T has an implicit lock (its id in the record). U looks (`impl_lock_holder`, `row0trx.rs:84`) and asks for an explicit one (`convert_impl_to_expl`, 2062), while T commits. | U gets the lock at once, or waits and is woken. No lock is made for a transaction that is gone. | covered: `row0shuttle_tests::record_locks_meet_splits_and_merges` (Shuttle). The planted mistake makes a lock for a transaction that is gone. Two orders are also tested on one thread: `implicit_lock_of_a_committed_trx_is_not_converted`, `clust_modify_converts_implicit_lock_and_waits`. | Shuttle-trx with the real lock system | high |
| T-L6 | The same through a secondary index: the old versions are read to find the holder (`row0vers.rs:154`), while T commits and purge truncates. | The right holder or none. No `Corruption`. [B13] | covered: `undo_reads_meet_purge` does it with `trx_undo_prev_version_build`, without real pages of an index. | Shuttle-trx | high |
| T-L7 | A locking read has an S gap lock on a record, and the insert of that record is rolled back, or purge removes it (`update_delete`, 2528). | No insert comes into the gap until the reader's transaction ends. [B5] | covered: `a_locked_gap_outlives_the_next_record` for a rollback, `a_locked_key_outlives_its_deleted_record` for purge, `locks_outlive_a_tree_that_becomes_empty` for purge that removes whole pages. | ordinary test (the steps of B5) | high |
| T-L8 | Two inserts of the same unique secondary key check for duplicates (`scan_sec_index_for_duplicate`, `row0ins.rs:225`), commit that mini-transaction, search again and insert, while purge removes the records that carry their S locks. | One of them fails or waits. The index has no two live entries with the key. [B5] | covered: `two_inserts_of_a_key_that_is_purged`. The planted mistake is a check that locks no gaps | Shuttle-row | high |
| T-L9 | A locking scan passes the end of a leaf page, and another transaction inserts there (`row0sel.rs:744`). | No phantom at REPEATABLE READ and SERIALIZABLE. [B6] | covered: `a_locking_scan_leaves_no_hole`, forwards, backwards and for missing keys. | ordinary test with two pages | high |
| T-L10 | A request waits for a record, and the page is split, merged, emptied or reorganized (`update_split_right`, `rec_move` 1025, `move_reorganize_page` 1084). | The waiter waits for the same row afterwards, or is woken and looks again. Nobody waits for a lock that no longer blocks. | covered: `row0shuttle_tests::record_locks_meet_splits_and_merges`, in both page formats (Shuttle). The planted mistakes lose waiting requests, or open a gap in a split or a merge. | Shuttle on the lock system with moves as steps; then Shuttle-row | high |
| T-L11 | A waiter's record is removed by purge or by a rollback (`rec_reset_and_release_wait`, 935). | The waiter is woken, searches again and does not use the old position. Its inherited gap lock (1.0.6 passes it on as granted) blocks nobody forever. | covered at the lock layer: `update_delete_inherits_x_locks_as_gap_and_releases_waiters`; and with rows, for the rollback of an insert: `duplicate_check_waits_for_the_inserter`. For purge with rows: none. | Shuttle-row | high |
| T-L12 | The table is dropped while somebody waits for a table lock on it (`remove_all_on_table` had an `assert!` for that). | The waiter gets an error or goes on, and the engine doesn't panic. | covered: `table_locks_meet_a_drop` in `src/api/api0shuttle_tests.rs`. The drop waits for those who came first, and its trees are freed once those who came later have ended their waits. It could overlook one who was just beginning to wait, and then the assertion failed. Now the trees wait instead (`remove_all_on_table_leaves_a_waiter`). Nobody begins to wait for a table that is gone: `a_table_dropped_while_a_drop_waits`, `locks_through_cursors_on_a_dropped_table`. | Shuttle | medium |
| T-L13 | A transaction that is committing lets its locks go (1414), while a new request of the same transaction comes from another task. | No lock is left for a transaction that has ended. | decided: can't happen. A cursor borrows its transaction, and `commit` takes it by value, so the compiler refuses such a program. What a dropped statement still does ends before the commit begins | Shuttle with the real `Trx` | medium |
| T-L14 | The holder of an implicit lock is known to the lock system only as `ImplHolder` (`row0trx.rs:62`), with undo number 0 and REPEATABLE READ. A deadlock search weighs it, or its lock is inherited. | The victim is the lighter one. A READ COMMITTED transaction passes no gap locks on. Neither depends on who came first. | decided: can't happen. Whoever has an implicit lock on a row has an IX lock on its table, so the lock system already knows the real transaction, and `ensure_trx` keeps it. Recovered transactions get their table locks back before the start ends (tables D7) | Shuttle or ordinary test | low |
| T-L15 | A chain of more than 200 waiters, or a search with more steps than allowed (1359). | The requester is rolled back, and the others go on. | covered: `too_deep_search_rolls_back_requester`. | exists | low |
| T-L16 | The timeout setting is changed during a wait. | A running wait keeps its deadline, or takes the new one, as documented. Nobody waits forever. | covered: `a_new_timeout_is_for_the_next_wait`. A running wait keeps its deadline. | Shuttle | low |
| T-L17 | A `LockWait` waits for the dictionary latch or the page latches to be free first: the mini-transaction is committed between the request and `wait()` (`row0sel.rs:952-961`), and the grant or the timeout comes in between. | The wakeup is not lost, since `wait_outcome` is asked before the first sleep. | covered: Shuttle switches between the request and the first poll of `wait` in all four lock tests. | Shuttle, exists | medium |
| T-L18 | READ COMMITTED releases the lock of a row that doesn't fit (`unlock_for_client`, `row0sel.rs:448`, `rec_unlock` 2307), on two pages, after a wait that moved the cursor. | Only the lock of this search is released, never one that an earlier statement took on the same row. | decided: nothing gets there. The lock of a deleted record is not released, as in 1.0.6, which `a_locking_read_through_a_secondary_index_locks_rows` checks. The other call needs a live secondary entry with a deleted clustered record, which the locks prevent. (`rec_unlock` would take the last lock with that mode, whoever set it.) | ordinary test: lock a row in statement 1, skip it in statement 2 | medium |
| T-L19 | An update without a lock taken by its cursor (`has_clust_rec_x_lock` was always true): between a failed optimistic update and the pessimistic one the page latch is free (`row0updn.rs:238-300`). | The API never starts an update on a row that is not X-locked. | covered: `a_change_meets_a_newer_row`, `a_change_waits_for_an_insert`, `changes_with_shared_locks_deadlock`, `a_change_after_a_failed_one`, `a_change_never_goes_to_another_row`. The change takes the lock itself, unlike in 1.0.6 | ordinary test of the API: update after `IB_LOCK_NONE` | high |
| T-L20 | A lock wait holds a page latch, a rollback segment or the dictionary latch by mistake. | At every `LockWait::wait` nothing is held that the owner needs. | covered for one case: `key_update_after_a_lock_wait_does_not_block_the_tree` (#322). Others by luck. | an assertion in `LockWait::wait` that no latch is held, on in all tests | medium |

## 5. Read views, old versions and reads as of an LSN

| ID | What meets what | Must hold | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| T-R1 | Views are opened and closed in any order while purge copies the oldest limits (`read0read.rs:267`). | Purge never removes what an open view needs. | covered: `views_meet_purge`, with the planted bug `oldest_view`. In the whole engine: `power_failures_with_old_views` and the rule `purge_leaves_what_views_need`, with the planted bug `PurgeIgnoresViews`. | Shuttle-trx, exists | high |
| T-R2 | `read_view_open_at_lsn` (287) meets commits that have an LSN but are not in the commit log. | It waits for them and sees exactly the commits up to the LSN. | covered: `views_meet_commits` with the planted bug `no_wait`; `a_past_read_waits_for_a_commit_in_progress`. | Shuttle-trx, exists | high |
| T-R3 | The retention is changed or history is trimmed while a view in the past is opened. | Either the view opens and stays readable, or `MissingHistory`. | covered: `views_meet_retention_and_trim` (it found the bug fixed in #340). | Shuttle-trx, exists | high |
| T-R4 | `history_hold` (313) opens a view at an LSN without waiting for the segments, as `read_view_open_at_lsn` does. A commit below that LSN is still on its way into the log. | Purge still keeps what a later view as of that LSN needs. | covered for retention and trim by T-R3, which has commits running. | Shuttle-trx, exists | high |
| T-R5 | A consistent read builds an old version (`row/row0vers.rs:223`) while the newer transaction rolls back and truncates its undo log. | It sees its version. The clustered page latch it holds must keep the rollback from removing the undo record it needs. | covered: `row0shuttle_tests::views_meet_purge_and_rollbacks` (Shuttle). The planted mistake releases the page before the old version is built. | Shuttle-trx with rollbacks; then Shuttle-row | high |
| T-R6 | The same through a secondary index: `PAGE_MAX_TRX_ID` is set after the insert (`row0ins.rs:428-434`), or by ibuf merges and splits. | A page is never taken as visible to all while it has an entry that the view doesn't see. | covered: `row0shuttle_tests::views_meet_purge_and_rollbacks` (Shuttle), without the insert buffer. The planted mistake doesn't raise `PAGE_MAX_TRX_ID`. | Shuttle-row | high |
| T-R7 | After a crash a new view reads secondary pages while recovered transactions are rolled back. Whether an entry is visible depends on `PAGE_MAX_TRX_ID` as recovery left it. | A secondary scan during the background rollback agrees with the clustered one. | covered: `others_meet_the_rollback_after_recovery` stops the rollback after its first change, and a new view reads the same rows through both indexes. | Sim, with the rollback held back | high |
| T-R8 | A read of an undo page fails while a version is built. | The read returns the error. It never returns an older or a newer version. | covered: `a_reader_gets_the_error_of_an_undo_page` | Sim with read errors | high |
| T-R9 | A reader reads a BLOB of a version whose pages are being written, or are freed by purge or rollback. | It gets the whole value of its version. | covered: `readers_see_only_whole_values` for REPEATABLE READ and READ COMMITTED (timing by luck, but with values of 400 KB and a small pool). | Shuttle-row later | high |
| T-R10 | READ UNCOMMITTED reads a BLOB that is half written. | It returns the newest version with whole values. 1.0.6 can return a part. | covered: `a_dirty_read_gets_no_other_value` and `a_rollback_waits_for_a_dirty_read`. If the transaction itself undoes the row: `a_read_after_an_undone_change`, `an_entry_of_an_undone_change`, `a_locked_entry_of_a_marked_row`, `a_scan_over_undone_changes` and `a_scan_over_a_failed_statement`. Between any two pages: `readers_between_any_two_pages`, and with threads `a_dirty_read_gets_whole_values` in the harness. | ordinary test with the content of freed pages checked | medium |
| T-R11 | A READ COMMITTED view is closed at the end of a statement (`read0read.rs:367`), while a cursor of the same transaction still has rows in its cache. | The cached rows are of one snapshot, and the next statement opens a new view. | covered as far as it can happen: as in 1.0.6, nobody calls `read_view_close_for_read_committed`, so a transaction keeps its first view until it ends (`only_read_uncommitted_sees_dirty_rows`). | ordinary test | medium |
| T-R12 | A cursor view of high granularity, and its own transaction changes the row afterwards and rolls back to a savepoint. | The cursor sees what was there when it was opened. The undo record it asks for still exists. | decided: the API doesn't use such views. | Shuttle-trx | medium |
| T-R13 | A past read meets `TRUNCATE` or the drop of an index. | All rows of that time, or an error. | covered: `past_scans_race_with_ddl` (8 rounds with three readers each). | exists | high |
| T-R14 | An ordinary reader with an old view meets `CREATE INDEX`, `DROP INDEX`, `TRUNCATE`. | `MissingHistory` or its rows, never an empty result. | covered: `index_created_after_read_view_is_missing_history` for `CREATE INDEX`, `a_cursor_on_a_dropped_index` for `DROP INDEX`, and `a_reader_meets_a_truncate` for a cursor that is older than a `TRUNCATE`. In the system tablespace, such a cursor returned the old rows to new transactions, or read pages of another table. Now it has lost its position, and reads the new table once it is positioned anew, as in 1.0.6 (`a_cursor_goes_on_after_a_truncate`). While the `TRUNCATE` is running, it gets `DB_TABLE_NOT_FOUND`. A cursor that an old transaction opens after the `TRUNCATE` finds an empty table, as in 1.0.6. | ordinary test | high |
| T-R15 | `trx_begin_at_lsn` (`trx0trx.rs:833`) is dropped between the opening of the view and the start of its transaction. | The view closes, and no transaction stays. | covered: `a_begin_in_the_past_takes_no_id`, so there is no wait between the two any more. **Fixed:** if the call was dropped while it wrote the transaction id, its transaction stayed active until the restart | cancel | low |
| T-R16 | The engine restarts, and the floor after recovery is the LSN at the end of recovery (`trx0sys.rs:716`), while the recovered transactions are rolled back later. | A past read right after the start doesn't see changes of the recovered transactions as committed, before and after their rollback. | covered: `others_meet_the_rollback_after_recovery` stops the rollback after its first change, and a read as of the floor sees only what was committed. | Sim: read as of the floor during the background rollback | high |

## 6. Purge

| ID | What meets what | Must hold | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| T-P1 | Purge reads a delete-marked row, and a new transaction inserts the same key over it before purge latches the leaf (`row0purge.rs:87`, check of the roll pointer). | The new row stays, in all indexes. | covered between the mini-transactions of purge: `others_change_what_purge_removes` stops purge before it handles a row and after each of its changes, and somebody inserts the row again. It finds a purge that removes the new row. | Shuttle-row | high |
| T-P2 | Purge checks that no version needs a secondary entry (`remove_sec_low`, 143) while a transaction updates the row back to that key, or a rollback restores it. | The entry is there if a version needs it. | covered between the mini-transactions of purge: `others_change_what_purge_removes` stops purge before it handles a row and after each of its changes, and somebody brings the old key back, by an update or a rollback. It finds a purge that removes the entry. | Shuttle-row | high |
| T-P3 | A read error in that check. | The entry stays, and the error is returned. That purge tries again is T-P9. [B7] | covered: `a_failed_read_of_undo_keeps_the_entry`, for purge and for a rollback | failed reads with a small pool | high |
| T-P4 | A rollback restores a delete-marked row, purge removes it, another transaction inserts the key, and the rollback goes on (`row0undo.rs:606-643`). | The rollback removes only what it restored. [B12] | covered: `a_rollback_does_not_remove_the_row_of_somebody_else`, and the same for a recovered transaction. | Shuttle-row with three tasks | high |
| T-P5 | Purge and a rollback of another transaction work on entries of the same secondary page. | No entry is removed twice, and none is forgotten. | covered between the mini-transactions of purge: `others_change_what_purge_removes` stops purge before it handles a row and after each of its changes, and somebody rolls back a change of the same row. | Shuttle-row | high |
| T-P6 | A commit adds to the history (`trx0purge.rs:53`) while purge truncates its end (556) in the same segment. | The list and `history_len` agree. | covered: `views_meet_purge` runs commits against purge under schedules. It notices a length below zero, but compares the list and the length nowhere. | Shuttle-trx, plus a check at the end | high |
| T-P7 | A cached update undo segment gets a new log header while purge stands on the last record of the log before it (`next_rec_from_next_page` reads `next_log`). | Purge doesn't read records of the new log as part of the old one, and skips none. | covered: `read0read_shuttle_tests::purge_gets_each_record_once` compares what purge got with what the transactions wrote. The planted mistake takes the end of the page for the end of the log | Shuttle-trx: record what purge got | high |
| T-P8 | Several segments: numbers become visible out of order while purge picks the next log (320), and a batch ends in the middle of a log. | No log is truncated before it is purged. [B16] | covered: `purge_meets_commits` checks the order, and that all is purged, with two planted bugs. | Shuttle-trx: count purged records against written ones | high |
| T-P9 | Purge gets an error once: a failed read, a full pool. | It tries again later. No record is skipped. [B8] | covered: `background_task_tries_again_after_an_error` with the real task and a fake row layer, and `a_batch_goes_on_where_another_stopped` fails at each record | ordinary test with paused time | medium |
| T-P10 | `trim_history` is dropped by its caller in the middle of a batch. | The next batch goes on where it was, and the history is truncated. [B9] | covered: `dropped_trim` drops it at each step, and `a_batch_goes_on_where_another_stopped` drops a batch at each record | cancel | medium |
| T-P11 | A trim by a caller meets the background task (`run_lock`, 660). | They take turns, and none waits forever. | covered: `views_meet_retention_and_trim`; `concurrent_past_reads_match_the_model` with the real task. | exists | medium |
| T-P12 | The crash comes after purge removed the records, before the history was truncated. | The second purge finds nothing to do and removes nothing new. | covered: `purge_resumes_after_restart` with a fake row layer, and the BLOB tests run each record twice with real rows. In a real crash: `power_failures_at_moments` (`Purge`). | Sim | high |
| T-P13 | The crash comes between two pages of a BLOB that purge frees (`free_extern_from_undo`, 275). | Each page is freed once, and the reference in the undo record moves with it. | covered: `a_crash_in_large_values` | Sim, with larger BLOBs | high |
| T-P14 | A purged BLOB page is used again for another value, and purge repeats the old free after a crash. | The new value is not touched. | covered: `a_purge_after_a_crash_spares_new_values` | Sim | high |
| T-P15 | Purge frees an undo segment of many pages (`Truncation::free_segment_step`). It takes many mini-transactions, the header page comes last. **Fixed** (#366): it was one mini-transaction, and from about 700 MB of undo log on, it was larger than half of the smallest log buffer, so purge panicked. | Each mini-transaction is small. After a crash between two of them, the next purge frees the rest, and doesn't read the log again. | covered: `an_undo_segment_larger_than_the_log_buffer`, and `a_crash_while_an_undo_segment_is_freed` with a crash after each step | ordinary test | medium |
| T-P16 | Purge works on a table that is dropped, truncated or altered. | Purge skips it, and never writes to a freed or reused page. | covered: `purge_meets_ddl` in `src/api/api0shuttle_tests.rs`, with `DROP`, `TRUNCATE`, `RENAME`, `CREATE INDEX` and `DROP INDEX`. Another table gets the freed pages. | Shuttle | high |
| T-P17 | The table object that purge finds by id is an old one (`RowEnv::tables`) after an index was added. | Purge knows all indexes. | covered: `purge_knows_a_new_index` | ordinary test | high |
| T-P18 | Purge is late with `max_purge_lag` set, and the delay is large or the purge task has ended (`compute_dml_needed_delay`, `trx0sys.rs:904`). | A statement is delayed for a bounded time. | covered: `a_statement_that_waits_for_purge`. There is no bound, as in 1.0.6 (`trx_purge`, `ib_delay_dml_if_needed`), and `purge.md` says so. But a caller can drop such a statement, which has done nothing then, and a shutdown doesn't wait for it. The statement has no latch and no lock yet when it waits. `dml_delay_follows_the_purge_lag` and `dml_delay_formula` check the number. With a small setting it can be hours, as in 1.0.6. `background_task_tries_again_after_an_error` checks that there is no delay while purge fails. | ordinary test with paused time | medium |
| T-P19 | `PurgeTask::shutdown` comes during a batch, with a long history. | The batch ends, the task stops soon, and nothing is half done. | covered: `a_shutdown_stops_purge_after_a_batch` found that the task went on until nothing was left (100 of 100 records). Now it ends after its batch (20), as in 1.0.6. | Shuttle-trx | medium |
| T-P20 | A buffered insert (insert buffer) for an entry is not merged yet when purge or a rollback looks for it (`row_search_index_entry`). | The leaf is read, which merges, and the entry is found. | covered: `purge_and_rollback_meet_buffered_entries` | Sim, with the same small pool | high |

## 7. Crash, power failure and recovery

| ID | What meets what | Must hold | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| T-X1 | The power fails between the undo record's mini-transaction and the change of the row (`trx0trx.rs:443-482`, then the tree). | The rollback finds a record whose roll pointer doesn't fit, and does nothing. | covered: `crash_recovery_on_*` (Lost, Torn) and `power_failures`. The point is hit at random, with many seeds. The changes without waiting have one mini-transaction for both: `the_power_fails_during_inserts_without_waiting`, and the same for updates and deletes. | Sim, on the branch | high |
| T-X2 | Between the clustered change and the secondary ones. | The rollback makes all indexes agree. | covered: the same tests compare each index. | Sim, on the branch | high |
| T-X3 | Between the record and its BLOB pages (`row0ins.rs:292-321`), or in the middle of them. | The row is removed, and all its pages are free. | covered: `a_crash_in_a_large_value_is_undone` asserts that at least 2 of 5 crashes hit it. | exists | high |
| T-X4 | Between the delete mark and the insert, when the primary key changes (`row0updn.rs:322`), with BLOBs that go over to the new record ("inherited"). | The old row is back with its BLOB, and the pages have one owner. | covered: `a_value_moves_to_another_key`, with a rollback, a savepoint and a crash at the end of the transaction. A crash between the two steps stays in #366 | Sim: add key updates to `dml_task` | high |
| T-X5 | A crash during the rollback of recovered transactions, then a second one. | The third start gives the same rows as the first would have. | covered: the simulation cuts the power "in recovery, in the check or in the shutdown too". | Sim, on the branch | high |
| T-X6 | A recovered transaction is rolled back in the background while new transactions want its rows (`srv0engine.rs:838`). | New ones wait for its implicit locks, and never see its changes. | covered: `others_meet_the_rollback_after_recovery` stops the rollback after its first change, and four writers wait for its rows. | Sim: start writers at once, on the rows of the last open transactions | high |
| T-X7 | A lock conversion needs `min_trx_id` and `PAGE_MAX_TRX_ID` to find a recovered holder on a secondary index. | The implicit lock is found. | covered: `others_meet_the_rollback_after_recovery` stops the rollback after its first change, and a locking read of the index alone waits. It finds a read that forgets these locks. | ordinary test: crash, then a locking read by the secondary index with the rollback held back | high |
| T-X8 | One recovered transaction can't be rolled back. | The others are, and the locks of the bad one are reported. [B10] | covered: `a_failed_recovered_rollback_stops_no_other`, with a fake row layer | ordinary test | medium |
| T-X9 | The normal or fast shutdown comes while the background rollback runs. `NoBufpoolFlush` too. | It waits for the rollback, or the next start goes on with it. | covered: `a_shutdown_waits_for_the_rollback_after_recovery` stops the rollback in all three modes. It finds a shutdown that goes on. | Sim, more modes, with the rollback held back | medium |
| T-X10 | `wait_for_recovered_rollback` is dropped after it took the task out (`srv0engine.rs:983`). | The shutdown still waits for the rollback. | decided: only tests call it. | cancel | low |
| T-X11 | Purge starts together with the background rollback, and both reach the same rows. | Purge does nothing with what isn't committed. | covered: `others_meet_the_rollback_after_recovery` stops the rollback after its first change, and a complete purge runs over a deleted row that the open transaction had inserted again. | Sim | high |
| T-X12 | The crash comes when the insert undo segment is half freed (`trx_undo_seg_free_step`), or the truncation of an undo log is half done. | The segment keeps its slot until its last page is free, so the next start finds it and frees the rest. | covered: `a_crash_while_an_undo_segment_is_freed` for the commit, and for a second crash in the start after it. For a rollback `a_crash_in_a_rollback` | ordinary test | medium |
| T-X13 | The dictionary transaction is rolled back at the start, and then the crash comes before its table is dropped (`srv0engine.rs:907-940`). | The next start drops it. The undo log that said so is gone by then. | covered: `the_power_fails_after_the_start_undid_a_drop`. **Fixed** (#366): a drop frees nothing before the commit, so the start only undoes it, and what a committed drop has left to do is in SYS_INDEXES | Sim: check for orphans | medium |
| T-X14 | Known from the simulation: a rolled-back `CREATE INDEX` or `RENAME` is still in the loaded table. | The loaded dictionary fits the tables on disk. | covered: `crash_undoes_a_ddl_and_rows_of_another_table` and `unfinished_rename_after_recovery`. | exists | high |

## 8. XA

The API has no prepare, no recover and no commit by XID. The internal functions exist, so these are for the day when it gets them.

| ID | What meets what | Must hold | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| T-A1 | A crash after the prepare is durable. | The transaction is recovered as prepared, holds its locks and can be committed or rolled back. | covered without rows and locks: `crash_recovery_rolls_back_active_and_keeps_prepared`. | Sim | high |
| T-A2 | A crash in the rollback of a prepared transaction. | It can only be rolled back afterwards. [B15] | covered: `a_crash_in_the_rollback_of_a_prepared_transaction`. **Fixed**, see B15 | Sim | high |
| T-A3 | `prepare` (`trx0trx.rs:661`) fails or is dropped after the undo pages say "prepared", in the log write. | Memory and disk agree. Today memory says active, and the undo log prepared. | decided: the API has no `prepare`, only tests call it. A rollback after it first makes the undo logs active again, if memory or pages say "prepared" (B15). | cancel | medium |
| T-A4 | The recovered prepared transaction is forgotten: the engine drops its handle after the background rollback, and nobody can reach it. | A client can list and end it. Until then it holds back purge and locks its rows. | decided: the API has no `prepare`, so only a database that another program has written can have such a transaction. A test needs a call that lists prepared transactions, which the API doesn't have | ordinary test, needs an API | high |
| T-A5 | A prepare marks the insert undo log, then the read of the update undo page fails, and the mini-transaction is committed (`trx0trx.rs:684-697`). | Both logs say "prepared", or none. | covered: `api0cancel_tests::prepare_with_a_failed_read`. **Fixed** as T-C9: nothing has changed, and the prepare can be repeated | Sim with errors | high |

---

## 9. What I would build first

1. **The cancel wrapper.** It polls an engine future `n` times, drops it, and then checks that all indexes agree, that no lock and no transaction stays, and that the rows are the same after a crash. It needs no simulator, it covers T-C6, T-C7, T-C13, T-S1, T-S2, T-S3, T-S16, T-P10 and T-A3, and I expect it to fail at once. Before that somebody has to decide what the promise in the README means. One possible answer is that every statement, commit and rollback runs in a task of its own, so that dropping the future only stops the waiting.
2. **Read and write errors in the simulated disk.** They cover T-C8, T-C9, T-S4, T-S5, T-R8, T-P3, T-P9 and T-X8.
3. **Two small tests without any tool** for T-L7 and T-L9. Done (`api/api0lock_tests.rs`).
4. **Shuttle-row**, for T-L8, T-L10, T-P1, T-P2, T-P4 and T-R6. It exists now (`row/row0shuttle_tests.rs`), and covers T-L5, T-L10, T-R5 and T-R6.

## 10. What I did not look at

**Read only in part.** `trx/trx0rseg.rs`, `trx/trx0undo.rs` (from 700 on), `row/row0updn.rs` (from 60 on), `row/row0ins.rs` (from 100 on, without the helpers of the foreign key code around 460-750), `row/row0sel.rs` (200-972), `api/api0trx.rs` (to 640, and the end), `api/api0cur.rs` (330-1022), `api/api0eng.rs` (445-919), `srv/srv0engine.rs` (740-1215), `mtr/mtr0mtr.rs` (225-335, 1060-1225), `mtr/mtr0env.rs` (40-260), `lock/lock0lock.rs` (all but short pieces around 1750 and 2230), `docs/design/blink-split.md` (only hits of a search), the 1.0.6 sources (only the functions that I cite).

**Not read.** `trx/trx0rec.rs`, `row/row0{upd,row,ext,key,types}.rs`, `row/row0lock.rs` beyond its lock calls, `lock/lock0{page,types}.rs`, the DDL code (`api0ddl`, `srv0dict`, `ddl/`), and the insides of the B-tree, the insert buffer, the log and the pool. Where a scenario touches them, the claim is about the transaction side only.

**Tests.** I opened, whole or in the parts I cite: the Shuttle tests, `trx0roll`, `trx0purge`, `trx0undo` (one test), `read0read`, `lock0lock`, `row0pool`, `row0blob`, `row0purge` (the BLOB part), `row0fk`, `row0ins`, `row0sel`, `row0upd`, `row0row` (one test), `api0`, `api0lsn`, `api0lsn_model`, the simulation, `engine_crash` (its description and model), `isolation` and one part of `scenarios`. I know only by name: `row0model_tests`, `engine_durability` beyond its description (T-C4), the C oracle tests, the conformance suite, and the loom tests of the pool. For the simulation I read the work and the model, not every check in `test0sim.rs`.

**Runs.** I ran one existing test, `trx::trx0roll_tests::tests::rollback_error_from_row_layer_is_returned`, from the binary already built in `shuttle-purge`. It passed. Nothing else was run or built.
