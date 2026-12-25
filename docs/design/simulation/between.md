# Simulation testing: the rest

This list fills the holes that the lists *log*, *transactions*, *trees* and *tables* leave, and adds the scenarios that fall between two of them. It contains only what the other four don't have. Everything comes from reading the code; no test was written or run for it. Suspicions that were confirmed or fixed since say so.

The notation is that of the other lists. *Coverage* is `covered` (a test forces the situation), `by luck` (a test can run into it), `decided` (no test of its own, for the reason that is given) or `none` (I found no test that produces it). *Risk* is high (lost or wrong data, or a database that doesn't open), medium (hang, crash, wrong error) or low (slow, leak). The tools are Sim (simulated disk), Sim+events, Sim+err, cancel (drop the future at the nth poll), Shuttle, and "ordinary test" where one task and a fixed order are enough. Scenarios of the other lists are written as *log B7*, *trx T-C22*, *trees D15*, *tables A5*. Line numbers are those of the branch at the time of reading.

| | high | medium | low | all |
|---|---|---|---|---|
| none | 0 | 0 | 0 | 0 |
| decided | 0 | 0 | 2 | 2 |
| by luck | 0 | 0 | 0 | 0 |
| known bug | 0 | 0 | 0 | 0 |
| covered | 10 | 8 | 0 | 18 |
| all | 10 | 8 | 2 | 20 |

# New scenarios

## Dictionary transactions and crashes

| Id | What meets what | Rule | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| N1 | **One transaction drops table A, then creates an index on table B, and the process dies before the commit.** `drop_table` sets the operation "table" (`dict/dict0ddl.rs:183`); `create_index_low` sets only the table id (`dict/dict0crea.rs:489`). The insert undo log, which is made at this moment, is therefore marked "drop table B at recovery" (`trx/trx0trx.rs:397`), and recovery obeys (`srv/srv0engine.rs:907`, `dict0ddl.rs:680`). [R1] | After recovery B is there with all its rows. More generally, recovery drops only tables that the transaction created or was dropping. | covered: `crash_after_drop_and_index_create_keeps_both_tables` | ordinary test, built like that one; then Sim with several DDL statements in a transaction | high |
| N2 | **`table_drop` of A fails or is rolled back after it has set the mark, and the same transaction or the same handle goes on with ordinary rows; then a crash.** Neither the end of a transaction nor `Trx::start` (`trx0trx.rs:315`) resets the operation. A deadlock victim can be started again with `api/api0trx.rs:206`. [R2] | A failed DROP has no effect after a crash either. | covered: `a_crash_in_the_rows_after_a_ddl`. The end of a transaction resets the mark now. A DROP that fails because of an I/O error is undone (`failed_ddl_is_undone`) | Sim+err, or a second transaction that holds a lock in the system tables | high |
| N3 | **A transaction with more than one table to clean up, or with rows changed before its DDL; then a crash.** Only the first use of each undo log writes the mark (`trx0trx.rs:374`), one log holds one table id, and `trx_lists_init_at_db_start` ignores the mark of the update undo log if the transaction has an insert undo log (`trx0trx.rs:897-917`). `database_drop` puts all its tables into one transaction (`api/api0eng.rs:750`, `dict0ddl.rs:582`). [R3] | After recovery each table is whole or gone, and its name can be used. | rows before or after one DDL: covered by `crash_undoes_a_ddl_and_rows_of_another_table`. More than one table: covered by `crash_after_dropping_two_tables_keeps_both`. **Fixed:** a drop frees nothing before the commit, so that recovery undoes it like other changes | ordinary test with three tables; Sim+events for the points in between | high |
| N4 | **Savepoint, DDL, rollback to the savepoint, commit.** The rows of the system tables are undone (and the trees of new indexes dropped), but not the dictionary in memory, the freed trees or the file (`trx/trx0roll.rs:201`, `row/row0undo.rs:494`). *Tables F9* is the full rollback; here the transaction lives on and commits. [R4] | The savepoint rollback either undoes the DDL everywhere, or is refused. | CREATE, RENAME and CREATE INDEX: covered by `rollback_of_a_ddl_restores_the_definitions` and `rollback_undoes_the_rows_around_a_ddl`. DROP: covered by `savepoint_rollback_over_a_drop_brings_the_table_back` and `a_transaction_with_drops`. **Fixed** | ordinary test, then the same with a crash after the commit | high |
| N5 | **A DDL gets an error in the middle, and the user commits.** `create_table_low` returned the error of the third index without a rollback (**fixed**); `table_drop` can fail after the first freed tree. The cause can be a lock timeout, a failed read or no space. *Tables F4* is the dropped future, *B-7* the background worker, *H31* the index build. | A commit never makes half a DDL permanent. | covered by `failed_ddl_is_undone` and `failed_database_drop_is_whole`. TRUNCATE: none, stays in #366 (`dropped_truncate_fails`: if the caller has also dropped the statement, the commit gives an error) | Sim+err: the nth I/O fails, commit, restart, compare the definition | high |
| N6 | **A transaction gives up the schema latch before it commits its DDL** (`schema_unlock`, `api0trx.rs:419`), and others use the table: they open it by the new name, insert, commit; then the first one rolls back or the process dies. CREATE and CREATE INDEX are guarded by the table lock that they keep; RENAME takes none (`api0trx.rs:567`). | Committed rows of others survive the end of the DDL transaction, whatever it is, and are found under one name. | covered by `rows_of_others_survive_the_end_of_a_rename`. Others can't open the table by the new name any more (`uncommitted_definitions_are_hidden_from_others`), but a cursor from before the rename still works | Sim+events | high |

## Latches and lock waits

| Id | What meets what | Rule | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| N7 | **The rollback segment's mutex, a leaf page and a full redo log.** A commit locks the segment and then asks for log space (`trx0trx.rs:556`, then `:572` and `:576`). A writer holds a leaf in X and waits for the segment (`report`, `:441`). If that leaf is the oldest dirty page, the checkpoint can't pass it, because a flush skips pages latched in X (`buf/pool/flush.rs:221`). The same holds for `try_truncate` (`trx0roll.rs:84`), `trx_undo_insert_cleanup` (`trx0trx.rs:803`) and purge (`trx/trx0purge.rs:291`, `:543`). *Trx T-C22*, *log B7* and *trees D15* are near it, but none names the circle. It isn't the livelock of *log B7* that was fixed either, which needed only several tasks at the checkpoint lock. A variant needs no full log: the holder of the mutex wants a page frame, and all frames are latched by tasks that wait for the mutex. [R5] | Nobody asks for log space while holding a rollback segment. Or: every task leaves `free_check` in bounded time. | covered: `a_full_log_does_not_block_the_rollback_segment`, but not the variant with frames | ordinary test with a small log | medium |
| N8 | **A DDL waits for a lock on a row of the system tables, and keeps the exclusive dictionary latch while it waits.** `RowEnv::suspend` gives back the latch that it finds in the transaction (`row/row0env.rs`), but a DDL has taken it out of there (`take_latch`, `api0trx.rs`). The owner of the row could be a DDL transaction after `schema_unlock`. Now such a transaction keeps the DDL lock until it ends, and the next one waits for that lock before it takes the latch. For rows that a user reads or changes between `schema_lock_*` and `schema_unlock` the latch is given back. The deadlock search doesn't know the latch. *Trx T-S15* and *T-S16* assume that the latch is released. [R6] | No dictionary latch is held in a lock wait (*trx T-L20*), or the circle is found before the timeout. | covered: `a_ddl_waits_for_another_one_without_the_schema_latch` and `a_wait_for_the_ddl_of_another_times_out`; for inserts, updates and reads `the_schema_latch_is_free_during_a_lock_wait` | assertion as in *trx T-L20*; Shuttle with lock table and `DictSys` | medium |
| N9 | **A transaction with the schema latch needs the latch once more.** A write to a table with a foreign key asks `dict_operation_lock_mode()`, gets "none" for the reason in N8, and waits for a latch that its own transaction holds (`fk_freeze`, `row/row0ins.rs:632`). With the shared latch the same happens as soon as another task waits for the exclusive one. *Tables G8* is the callback case. [R7] | The statement works, as with the latch of 1.0.6, or returns an error. It never waits for itself. | covered: `foreign_keys_are_checked_under_the_own_schema_latch` | ordinary test with a timeout | medium |

## Undo log and versions

| Id | What meets what | Rule | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| N10 | **An undo record that doesn't fit into an empty page, and a crash before the statement is rolled back.** `trx_undo_report` adds a page, finds that the record doesn't fit there either and returns `TooBigRecord` (`trx/trx0undo.rs:1615`); `report` commits the mini-transaction all the same (`trx0trx.rs:482`). Recovery looks only at the last page and takes the log for empty (`trx0undo.rs:1149`). [R8] | Recovery undoes every change of an open transaction. An undo log with an empty last page isn't an empty log. | covered: `a_crash_after_an_undo_record_that_is_too_big` crashes after each mini-transaction of such a statement, and `an_empty_last_page_is_no_empty_log` looks at the undo log itself. Both fail without the fix. `an_undo_record_that_is_too_big` checks that the statement alone is undone | crash after each step | high |
| N11 | **An undo log grows or shrinks, and the operation fails half way.** `trx_undo_add_page` sets `last_page_no` before the page is initialised and in the list (`trx0undo.rs:1245-1255`); `trx_undo_free_page` and `free_page_in_rollback` change `curr_size` and `size` page by page while the caller may still fail (`:1265-1305`). The transaction then goes on, or is rolled back, with memory that doesn't fit the pages. *Trx T-C17/T-C18* are the creation and the reuse, *tables H3* asks only about the pages. | After each error the rollback of the transaction works, or the engine stops; a restart gives the state before the transaction. | covered: `undo_segments_after_a_failed_read` for a log that grows, `an_undo_log_shrinks_and_a_read_fails` for one that shrinks. An error before the first change leaves the memory as it was, and a later one stops the engine | Sim+err on undo pages, and cancel | medium |
| N12 | **A reader with an old view, a prefix index on a column that is stored off-page, and an update of another column.** For an old version `sec_rec_is_for_clust_rec` compares the key of the secondary index with the value in the row, and has to read its beginning from the BLOB pages. The same check runs for READ UNCOMMITTED and for delete-marked entries. [R9] | A scan by the index returns the same rows as a scan by the primary key, for each view. | covered: `a_scan_by_an_off_page_column_finds_every_row`, and the random test of `api0key_tests.rs` compares the scans of all indexes | ordinary test with two transactions | high |
| N13 | **The rollback of an insert over a delete-marked row is cut between its two mini-transactions**: the old version is back (`row0undo.rs:617`), the removal is missing (`:628-645`). The second rollback finds an older roll pointer and does nothing, and purge may have passed the old delete already. This is the crash twin of *trx T-P4*. | After recovery and a full purge no delete-marked record is left that nobody will remove. | decided: not worth a test. 1.0.6 has the same two mini-transactions (`row_undo_mod_clust`). At worst a deleted record stays, which no reader sees | Sim+events, then purge and count the records | low |
| N19 | **The rollback of a CREATE INDEX fails after it has freed the tree, and purge comes to an older change of the table.** The cached definition still had the index with its old root page, because the table could not be loaded again. Purge looks into every secondary index and takes no table lock, and another table can have the pages by then. | Nobody looks into the freed tree. | covered: `nobody_looks_into_the_tree_of_an_undone_index`. Purge failed with `DB_CORRUPTION`, and so did the shutdown. **Fixed:** the index leaves the cache before its tree is freed. Writers wait for the table lock of the transaction, and readers don't find the index | ordinary test with a failing read | high |
| N20 | **Others come in while a rollback waits for its next try.** A dropped transaction is rolled back in the background, and a page can't be read for a while. The dictionary can be half undone then: the rows of a dropped or renamed table are back in part, while the cache still has the old definition. | Others open tables, purge goes on, and foreign keys hold. Nobody sees a half undone table. | covered: `others_go_on_before_the_second_try` for changes of rows and each kind of DDL, `others_go_on_before_recovery_tries_again` for recovery, `purge_goes_on_before_the_second_try` for the history, `nobody_finds_a_half_created_table` for a CREATE TABLE that stops half way. **Fixed:** the rollback kept the dictionary latch during the pause, so nobody could open a table. Without the latch, opening a table whose DROP or RENAME was half undone gave `DB_CORRUPTION` or `DB_DUPLICATE_KEY`. A table whose CREATE had stopped half way gave `DB_CORRUPTION`, too, because it came into the cache only after its rows. Now such tables aren't found. And the transaction kept its read view, so the history grew until the rollback was done | ordinary test with a failing read | high |

## Host and configuration

| Id | What meets what | Rule | Coverage | Tool | Risk |
|---|---|---|---|---|---|
| N14 | **The operating system refuses to give back the memory of evicted pages** (VM pool). A failed `madvise` is only a warning, although the pool takes the memory as released and zeroed (`buf/pool/vm_ops.rs:300`, `:343`). A failed `mmap(MAP_FIXED)`, for example at the limit of mappings, panics (`:289`) while a whole batch of pages is latched in X (`buf/pool/vm.rs`, `evict`). | The pages are evicted or stay; no page is left in X; a page that is created again is zeroed. | covered for `madvise`: `memory_that_is_not_given_back_does_no_harm`. The pages are evicted, and a page that is created again is zeroed. `mmap(MAP_FIXED)` is only used on Unix systems other than Linux, and has no test | unit test with a `VmOps` that fails | medium |
| N15 | **The engine outlives the runtime that started it.** The pool keeps the handle of the runtime of its creation (`buf/pool/runtime.rs:36`, `srv0engine.rs:679`). If the program ends that runtime and uses the engine from another, spawned reads never run and `sleep` panicked. *Log A14* and *trees B5* are the I/O that is under way at that moment. | An error, or it works. Nobody waits for ever for a page. | covered: `a_read_fails_without_its_runtime` and `a_full_pool_fails_without_its_runtime` in every pool, and `the_engine_outlives_its_runtime`. Reads fail with an I/O error. **Fixed** (#366): the page of a read that never ran stayed latched, and the next reader waited for ever. **Fixed** (#483): a wait for a free frame, or for a page that is being written, panicked | ordinary test with two runtimes | medium |
| N16 | **The key format changes between a crash and the restart** (`INNODB_KEY_FORMAT`, `api0eng.rs:416`), with buffered inserts, undo records and unfinished DDL of tables in the old format. | The format of an index comes only from its definition: the merge (`ibuf/ibuf0rec.rs`, `RESTORE_FIELD`), rollback and purge treat old indexes as before. | covered: `another_key_format_after_a_crash`, without unfinished DDL | Sim: draw the format anew at each start | medium |
| N17 | **An mtr or an extension in a small tablespace fails after `fseg_alloc_free_page_low` has entered the page into the segment** (`fsp/fsp0fsp.rs`, `Ok(FILL_NULL)` after `set_frag_page`): "no space" is returned, but the fragment page belongs to the segment now. | After `OutOfFileSpace` the number of used pages is what it was. | decided: it can't happen. `fsp_alloc_free_page` has already made the file long enough for a fragment page, or it returned no page, and nothing was entered. An extent is free only if the file has all of it | unit test with a space that can't grow, then `fsp_validate` | low |
| N18 | **The runtime ends while a transaction is open, and the program drops the engine and opens the database again.** The rollback of a dropped transaction is a task, which never runs then. The lock system keeps the transaction, and the transaction keeps the transaction system, which has the lock system. | The engine is freed when its last handle goes, and gives up the lock on the first data file. The next start rolls the transaction back. | covered: `the_engine_is_freed_without_its_runtime` with an open insert, a waiting lock, an open cursor and DDL. **Fixed:** the engine and the file lock stayed until the process ended | ordinary test with two runtimes | medium |

# Suspected bugs

"Sure" says how sure I am of the reading. Tests have shown some of these since; each says so.

**R1. Recovery drops a table that was never dropped (N1). High; sure of the code path.** **Fixed** (#346): `crash_after_drop_and_index_create_keeps_both_tables`. What follows is the old behavior.
1. Tables `db/a` and `db/b` exist and are committed; `b` has rows.
2. One transaction takes the exclusive schema latch, calls `table_drop("db/a")` and then `index_create` for `db/b`.
3. The log reaches the disk, and the process dies before the commit. `shutdown(NoBufpoolFlush)` should be enough.
4. At the restart I expect `db/b` to be gone, with its rows.

The drop writes only update undo records, so the insert undo log is made by the index creation, when the transaction says "table operation" and the table id is already that of `b`. Recovery reads the insert undo log first. 1.0.6 marks an index creation as `TRX_DICT_OP_INDEX` (`api/api0api.c:1976`), which stores table id 0 with the comment "Do not discard the table on recovery"; this port never sets that operation. (Its debug build doesn't allow the sequence at all.) `table_truncate` through a cursor in the same transaction (`dict0ddl.rs:448`) looks like a second way.

**R2. The mark of a failed DROP stays (N2). High; sure that nothing resets it, less sure how often a drop fails after line 183.** **Fixed:** the end of a transaction resets the mark (`a_crash_in_the_rows_after_a_ddl`). A DROP that fails because of an I/O error is undone (`failed_ddl_is_undone`). What follows is the old behavior. Steps: `table_drop("db/a")` fails in `drop_table_rows` with a lock timeout, a deadlock or a read error. The user goes on in the same transaction, or starts the handle again after the deadlock, and inserts into `db/b`. Crash before the commit: recovery drops `db/a`.

**R3. A crash leaves tables that can't be loaded if a transaction dropped more than one, or changed rows before (N3). High; sure of the code path.** **Confirmed.** The variant with changed rows is fixed (`crash_undoes_a_ddl_and_rows_of_another_table`). So are two dropped tables (#366, `crash_after_dropping_two_tables_keeps_both`). What follows is the old behavior. Steps, first variant: `database_drop` of a database with three tables, crash after the second. Second variant: insert a row into any table, then `table_drop("db/a")`, crash. In both, the rollback puts the rows of the system tables back, but the trees (`PAGE_NO = FIL_NULL`) or the file are gone, and only a marked table is cleaned up. An error inside `database_drop` leads to the same state without a crash, because it rolls the one transaction back (`api0eng.rs`, end of `database_drop`). 1.0.6 also uses one transaction for the database.

**R4. A savepoint rollback over a DDL, then a commit, makes the damage permanent (N4). High; sure of the code.** **Confirmed.** CREATE, RENAME and CREATE INDEX are fixed (`rollback_of_a_ddl_restores_the_definitions`). So is DROP (#366, `savepoint_rollback_over_a_drop_brings_the_table_back`). What follows is the old behavior. Steps: `savepoint_take`, `table_drop("db/a")`, `savepoint_rollback`, `commit`. The rows say that `a` exists, its trees or its file are gone, and no crash was needed. With `table_create` instead, the cache keeps a table without rows in the system tables and with freed trees; the next user of the cached table would write into them.

**R5. A circle of rollback segment, leaf latch and checkpoint (N7). Medium; sure of the order of the locks, the timing needs a nearly full log.** **Fixed** (#338): who needs a rollback segment asks for log space before it locks the segment, and then uses `mtr_nested`. 1.0.6 doesn't ask at all in these places. `a_full_log_does_not_block_the_rollback_segment` forces the circle with a commit, a prepare, a rollback and purge. What follows is the old behavior. Steps: a small log. Writer W has a leaf in X that is already the oldest dirty page, and waits in `report` for the segment. Committer C has that segment, and calls `log_free_check` when the checkpoint age is above the hard limit. C goes round in `checkpoint_margin` (`log/log0log.rs:1004`), W never gets the segment, and soon every writer is in the same loop. The comment at `mtr_nested` (`mtr/mtr0env.rs:118`) states the rule that is broken: log space is asked for only before an operation latches anything. The fix could be `mtr_nested` in these places, with the check before the lock.

**R6. A DDL holds the dictionary latch while it waits for a row lock (N8). Fixed:** a DDL still keeps the latch if it waits for a row of the system tables, but only one transaction at a time can have uncommitted DDL, so nobody else has locks on these rows. The others wait for the DDL lock (`DictSys::lock_ddl`) before they take the latch, at most for the lock wait timeout. What follows is the old behavior. 1.0.6 gives the latch back during every lock wait (`srv_suspend_user_thread`), also in the middle of a DDL. Steps: T1 creates a table, calls `schema_unlock` and stays open. T2 takes the latch and creates a table whose rows go next to those of T1, so it waits. T1 asks for the latch again. Both wait until the lock timeout.

**R7. A write to a table with a foreign key under one's own schema latch waits for ever (N9). Fixed:** the check asks whether the transaction or its API handle holds the latch, and loads a missing table with the mutex that is part of it. What follows is the old behavior. Steps: `schema_lock_exclusive`, then an insert into a child table by a cursor of the same transaction. There is no timeout. The API can't create foreign keys yet, so only databases with constraints made by other means (the C library, `add_foreign_constraints`) get there.

**R8. An empty last undo page hides the whole update undo log from recovery (N10). High in effect, rare.** **Fixed** (#366): the added page is freed again in the same mini-transaction, before the statement gets its error. What follows is the old behavior. Steps:
1. T updates row A.
2. T updates row B in one statement so that the undo record is longer than a page. By my arithmetic a COMPACT row just below the size limit with about 100 indexed columns of 80 bytes is enough: each old value is written twice, once as a changed and once as an ordering column.
3. The log is flushed by another commit, and the process dies before `try_truncate` has freed the added page.
4. After the restart the change of A stays, although T never committed.

The window is short, but it stays open if the statement rollback fails or its future is dropped. 1.0.6 has the same restart code, but doesn't return this error: it goes on adding pages.

**R9. A row is missing from a scan by a prefix index (N12). High (wrong result); sure of the comparison.** **Fixed** (#338). What follows is the old behavior. Steps: a DYNAMIC table with a BLOB of 10,000 bytes and an index on its first 100 bytes. Reader R opens a view. A writer changes another, unindexed column and commits. R reads by the BLOB index: the old version is built, its 20-byte reference is compared with the 100-byte key, and the row is left out without an error. In COMPACT tables 768 bytes are in the record, so the comparison works. 1.0.6 has `row_sel_sec_rec_is_for_blob` (`row/row0sel.c:87`) for exactly this case, and the port didn't. It cuts the value to the length of the key, so it also takes the key `ab` for an entry of the value `abc`. The port cuts it to the length of the prefix.

**Deleting such a row, or changing an indexed column of it,** failed with `Corruption`, because nothing filled `ExtPrefixes` (`row/row0trx.rs`). Fixed before this list was made (#327): the row layer passes on the prefixes that it reads for the index entries. `row0blob_tests.rs` and the random test of `api0key_tests.rs` cover it.

# Pairs of activities

A cell names the scenarios that cover the pair. "log", "trx", "trees" and "tables" are the other lists. "–" means that I see no meaningful meeting: the two share no state, or only state that a third activity stands for. In the lower half the column is left out where the pair is already above.

**Foreground.** "DDL" here is any DDL; the kinds are taken apart below.

| | reader | writer | commit | rollback | savepoint rollback |
|---|---|---|---|---|---|
| **reader** | trees A7, B1 | trees G1-G4, trx T-R5, N12 | trx T-C1, T-C5, T-R2 | trx T-R5, trees H10 | trx T-R5, T-R12 |
| **writer** | | trx T-S6, T-L5, T-L8, trees H1-H3, I11 | trx T-L5, T-C5, **N7** | trx T-C15, T-P4 | trx T-S7, T-P5 |
| **commit** | | | trx T-C2, log A1 | trx T-C2, **N7** | **N7** (truncation of the undo log) |
| **rollback** | | | | trx T-P5 | trx T-S9 |
| **savepoint rollback** | | | | | trx T-S12 (one transaction); two of them: trx T-P5 |

**History.**

| | reader | writer | commit | rollback | savepoint rollback | purge | trim_history | LSN read |
|---|---|---|---|---|---|---|---|---|
| **purge** | trx T-R1, trees I7 | trx T-P1, T-P2 | trx T-P6, T-P7, **N7** | trx T-P4, T-P5 | trx T-P5 | tables E8 | trx T-P11, tables E8 | trx T-R1, T-R4 |
| **trim_history** | trx T-R3 | trx T-P1 | trx T-P6 | trx T-P5 | trx T-P5 | above | trx T-P11 (`run_lock`) | trx T-R3 |
| **LSN read** | – | trx T-R6 | trx T-R2 | trx T-R5 | trx T-R5 | above | above | – |

**Pages and log.** Purge and rollback change pages like a writer, so their cells are those of the writer unless something else is named.

| | insert buffer merge | flush | eviction | checkpoint |
|---|---|---|---|---|
| **reader** | trees K1, K2, K4 | trees D20 | trees C1-C5, B12, N14 | – |
| **writer** | trees K1, K11, K13 | trees D1, D2, X1 | trees C6, C10 | log B1, B6, B7, trees D6, tables E6 |
| **commit** | trees J2 | log C1, trees D5 | **N7** (variant with frames) | **N7**, trx T-C22 |
| **rollback** | trx T-P20 | as writer | trees C10 | **N7**, trx T-C22 |
| **savepoint rollback** | trx T-P20 | as writer | trees C10 | **N7** |
| **purge** | trx T-P20, tables E7 | as writer | trx T-P9 | **N7** |
| **trim_history** | tables E7 | as writer | trx T-P9 | **N7** |
| **LSN read** | trx T-R6 | – | – | – |
| **insert buffer merge** | trees K7, K12 | as writer | trees B10 | trees K16 |
| **flush** | | trees D2, D3, D9, D10 | trees C5, C6, C12 | log B2, C5, trees D11 |
| **eviction** | | | trees B6, C7, C13 | log B2 |
| **checkpoint** | | | | log B9, trees D16, tables E5 |

**DDL.** "Add FK" has no function in the API; it exists only in the dictionary layer.

| | create table | drop table | truncate | rename | create index | drop index | drop database | add FK |
|---|---|---|---|---|---|---|---|---|
| **reader** | **N6** | tables A10, A15 | tables A16, trx T-R14 | tables H22, **N6** | tables A20 | tables A4 | tables A25 | – |
| **writer** | **N6** | tables A12, A13 | tables A16 | tables A3, **N6** | tables A1, A2 | tables A3, A4 | tables A25 | tables A22 |
| **commit** | trx T-X13 | log I10 | log I10 | log I10 | tables H31 | tables C13 | **N3**, tables A25 | tables A22 |
| **rollback** (own) | tables F9 | tables F9 | log I8, I10 | tables F9, B10 | tables F9 | tables C13 | **N3** | – |
| **rollback** (other's) | **N8** | tables A5, A6 | tables A5 | tables F8, **N8** | tables A21 | tables A5 | tables A5 | tables A22 |
| **savepoint rollback** | **N4** | **N4** | commits: tables C13 | **N4** | **N4** | commits: tables C13 | own transaction | **N4** |
| **purge** | trx T-P17 | tables A7, A8, trx T-P16 | tables A7, A8 | – | trx T-P17, tables A21 | tables A7 | tables A7 | – |
| **trim_history** | – | as purge | as purge | – | as purge | as purge | as purge | – |
| **LSN read** | tables A20 | tables A19 | trx T-R13 | – | tables A20 | tables A19, trx T-R13 | tables A19 | – |
| **insert buffer merge** | trees K8 | tables A11, trees K9 | trees K9 | – | trees K8 | trees K8 | trees K9 | – |
| **flush** | log D7 | log C15, trees E1 | log C15 | log I4, tables H21 | as writer | as writer | log C15 | – |
| **eviction** | trees E5 | trees C12, E4 | trees C12, E4 | tables H22 | tables H30 | trees J8 | trees C12 | – |
| **checkpoint** | log B10 | log I8 | log I8 | log B10 | log B10 | log B10 | log I8 | log B10 |
| **another DDL** | **N8**, tables A26 | tables A17, **N8** | tables A17 | tables A18, B-2 | tables A2, **N8** | tables A17 | tables A26, B-3 | tables A22 |
| **DDL in the same transaction** | **N3** | **N1**, **N3** | **N1** | **N3** | **N1** | tables C13 | own transaction | **N3** |
| **background drop** | tables B-1 | tables B-1 | tables A17 | tables B-2 | tables A17 | tables A17 | tables B-3 | tables A14 |

**Life of the engine and failures.** The rows are what goes on; the columns are what happens to it.

| | background drop | startup recovery | background rollback | shutdown | crash | I/O error | cancelled future | config change |
|---|---|---|---|---|---|---|---|---|
| **reader** | tables B-6 | – (not open yet) | trx T-R7 | trees E8, tables D11 | – | trx T-R8, trees B2, B3 | trees B4, C14 | trx T-L16 |
| **writer** | tables B-6 | – | trx T-X6, X7 | trx T-C16, log G4 | trx T-X1-X4, trees L2, **N10** | trx T-S4, tables F10, trees L4, **N11** | trx T-S1, T-S2, tables F6, trees L3 | tables F14, trx T-P18, T-L16 |
| **commit** | – | – | trx T-C2 | tables D11 | trx T-C3, T-C4, T-C10 | trx T-C8, T-C9, T-C11 | trx T-C6, tables F3 | log A11 |
| **rollback** | tables A5 | – | trx T-P5 | tables D12, trx T-C14 | trx T-S11, T-X12, trees I2, **N13** | trx T-C7, tables F11, F12 | trx T-C7, tables F2 | – |
| **savepoint rollback** | tables A5 | – | trx T-P5 | tables D11 | trx T-S10, T-S11, **N10** | trx T-S3, tables F11, **N11** | trx T-S3 | – |
| **purge** | tables A7 | – | trx T-X11 | tables D10, trx T-P19 | trx T-P12, P13, P15 | trx T-P3, T-P9, tables E1 | trx T-P10 | trx T-P18, T-R3 |
| **trim_history** | tables A7 | – | trx T-X11 | tables E8, D11 | trx T-P12 | trx T-P9 | trx T-P10 | trx T-R3 |
| **LSN read** | tables A19 | – | trx T-R16 | tables D11 | trx T-R16 | trx T-R8 | trx T-R15 | trx T-R3 |
| **insert buffer merge** | tables A11 | – | trx T-P20 | tables E7 | trees K3, K6, **N16** | trees K4, K5 | trees K15 | **N16** (restart only) |
| **flush** | trees E1 | – | as writer | trees E8, E10 | log C6-C8, trees D7-D9 | log C11-C13, tables H6-H10 | log C4, trees D3, D4 | log C10 (restart only) |
| **eviction** | trees C12 | – | as writer | trees E8 | – | trees C11, N14 | trees C14 | – (the settings change under the list's mutex) |
| **checkpoint** | log I8 | – | trx T-C22 | log G1 | log B2-B4 | log B5, tables H13 | tables D15, log G3 | log B7 |
| **create table** | tables B-1 | – | tables D7, **N8** | log G4 | tables C1-C3 | tables H25, **N5** | tables F4, log D9 | tables F14, **N16** |
| **drop table** | tables B-1, A34 | – | tables D7 | log G4 | tables C4, C5, **N1-N3** | tables H24, **N2**, **N5** | log I7, tables F4 | – |
| **truncate** | tables A17, A29 | – | tables D7 | log G4 | tables C8-C10, **N1** | log I10, **N5** | tables F5 | tables F14 |
| **rename** | tables B-2 | – | tables D7 | log G4 | tables C6, C7 | tables H22, H23 | tables F4 | – |
| **create index** | tables A17 | – | tables A21 | log G4 | tables C11, **N1** | tables H31 | tables F4 | **N16** |
| **drop index** | tables A17 | – | tables D7 | log G4 | tables C12 | tables H31 | tables F4 | – |
| **drop database** | tables B-3 | – | tables D7 | log G4 | **N3**, log I9 | tables A25, **N3** | tables A25 | – |
| **add FK** | tables A14 | tables D3 | tables D7 | log G4 | tables C18 | tables A22 | tables F4 | – |
| **background drop** | – (one worker) | – | tables D7 | tables B-9, D9 | tables B-5 | tables B-7, B-8 | – (a task of its own) | – |
| **startup recovery** | | – | – (one after the other) | – | log E3-E5 | log E6, E9, tables H4 | log E7 | log E10, **N16** |
| **background rollback** | | | – (one task) | trx T-X9 | trx T-X5, tables C14 | trx T-X8, tables D5, D6 | trx T-X10 | – |
| **shutdown** | | | | tables D14 | log G1, tables D17 | log G2, tables D16 | log G3, tables D15 | – |
| **crash** | | | | | log E3, E4, trx T-X5 | log E6 | – | log C10, H3, F5, **N16** |
| **I/O error** | | | | | log A8, C7 | tables B-7, H9 | log C4 | – |
| **cancelled future** | | | | | tables F1 | trees D4 | trees A2, A3 | – |

Crash, I/O error and cancellation also meet in threes: an error leaves something half done, and a crash comes before it is repaired. N10 is one of these. The other lists describe the errors and the crashes one by one, so a random test should draw both in one run.

The runtime under the engine (N15, N18), the operating system under the VM pool (N14) and a full tablespace (N17, trees H5, trx T-C19, T-S5) have no row in the tables.

# What was not read

- **Source files opened only to count awaits, locks and panics:** `page/*`, `rem/*`, `data/*`, `mach/*`, `que/*`, `buf/buf0checksum.rs`, `lock/lock0types.rs`, `mtr/mtr0types.rs`, `fil/fil0types.rs`, `ibuf/ibuf0types.rs`, `row/row0key.rs`, `row/row0types.rs`, `dict/dict0rec.rs`, `dict/dict0sysmem.rs`, `api/api0cfg.rs`, `log/log0{apply,block,group,recv,types}.rs`, `capi/abi/src/{lsn,tuple,variadic,types}.rs`. They have no await and practically no lock, so I expect at most panics or wrong errors on damaged pages there. Nobody has checked that. A test that flips bits in valid pages and reads them would be the way.
- **Read in part:** `dict/dict0mem.rs` (adding an index), `dict/dict0load.rs` (its awaits), `dict/dict0boot.rs` (from 300), `dict/dict0dict.rs`, `dict/dict0adapt.rs`, `row/row0row.rs`, `srv/srv0conf.rs` (function list), `api/api0eng.rs`, `log/log0log.rs`, `mtr/mtr0env.rs`, `buf/pool/backend.rs`, `buf/pool/{flush,dispatch}.rs`, `trx/trx0sys.rs`, `trx/trx0trx.rs`.
- **Not opened by me, and only partly by the other lists:** `buf/pool/{array,vm_space,lru,rea,buddy,store}.rs` in full, `log/log0recovery.rs` in full, the validation in `btr/btr0btr.rs`, the remaining search variants in `btr/btr0cur.rs`, `docs/design/buffer-pool.md` from the middle of section 5, `spec/`.
- **Tests:** I looked for tests by name and by the errors and functions they use, and opened those that are named here. `none` therefore means that I found none. Of the harness I read `redo_oracle.rs` to the middle and only the function lists of `recovery_oracle.rs`, `scenarios.rs`, `isolation.rs`, `engine_durability.rs` and `logical.rs`.
- **C source of 1.0.6:** only the functions cited here.
- **The matrix** rests on the short descriptions in the other lists. For most cells I didn't check again that the scenario named there covers every order of the two.
