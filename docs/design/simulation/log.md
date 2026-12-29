# Scenarios: log, recovery and files

This list comes from reading the code. I ran no test and no build, so nothing in the section "Suspected real bugs" had been reproduced. Bugs that have been fixed since are marked there.

All paths are relative to `src/` unless they start with `harness/`. "Sim" means the simulated machine in `src/tests/test0sim_engine.rs`, which is not merged and was being edited while I read it.

**Coverage.** `covered` means that a test forces the situation and checks the rule. `by luck` means that a test can run into it but doesn't steer towards it. Random power failures in Sim count as `by luck`. `known bug` means that an ignored test produces it.

**Tools.** The plumbing that each tool lacks is described once, here:

- **Sim+err** is the simulated disk with I/O errors, failing fsyncs and a full disk. A failing fsync must behave as on Linux: the error is reported once per open file, and the dirty data counts as clean afterwards.
- **Sim+kill** is the simulated disk with a process kill that keeps unsynced writes, optionally followed by a power failure.
- **Sim+cancel** is the simulated disk with dropped futures, where a blocking write that has started still finishes later.
- **Sim+events** is the simulated disk with the events of #332, to crash or pause at a named step.
- **Shuttle** runs the log, the buffer pool (`HashPool` only), the flush lists, the doublewrite buffer and the index latches, on the disk in memory of `src/tests/test0shuttle_disk.rs`. The mutexes in `fil/fil0fil.rs` are not switched to `ut0sync`: they are never held across an `.await`, so tasks only switch at the reads and writes of the disk.

## Totals

| Coverage | High | Medium | Low | Sum |
|---|---|---|---|---|
| none | 0 | 0 | 0 | 0 |
| by luck | 0 | 0 | 0 | 0 |
| known bug | 0 | 0 | 0 | 0 |
| covered | 66 | 28 | 3 | 97 |
| decided | 0 | 0 | 0 | 0 |
| Sum | 66 | 28 | 3 | 97 |

## A. Writing the log and group commit

### A1. A commit queues behind a running log write
- Coverage: covered | Risk: high | Tool: Shuttle
- What meets what: task 1 is in `write_up_to_task` (log/log0log.rs:1143) and holds `writer`. Tasks 2 and 3 have appended later groups and wait for the same mutex.
- Rule: `commit_flush_up_to(lsn)` returns Ok only when an fsync that began after the write of `lsn` has finished. Task 3 does no second write if task 2's write covered it.
- Now: `log0log::shuttle_tests::commits_are_durable`, on a disk in memory that knows what is synced. The planted mistake is a commit that doesn't wait for the write of somebody else. `log0log_tests::group_commit` also runs 64 tasks on 4 threads.

### A2. An append during a running write, then the buffer moves down
- Coverage: covered | Risk: high | Tool: Shuttle, or loom on `LogState` alone
- What meets what: `prepare_write` (504) has copied the area to write; another task appends into the same last block; `complete_write` (595) moves the tail to the start of the buffer.
- Rule: the bytes scanned from the files equal the appended groups, in LSN order, for every interleaving.
- Now: `log0log::shuttle_tests::commits_are_durable`. Its buffer is so small that the rest is moved after every write. The planted mistakes are a tail that isn't moved, and a flushed LSN that counts what was appended meanwhile.

### A3. Several tasks append while the buffer is full
- Coverage: covered | Risk: medium | Tool: Shuttle
- What meets what: several tasks in `append_with` (845) get `BufferFull`, await `write_to`, and retry. Meanwhile others fill the buffer again.
- Rule: each group is appended exactly once, its note closure runs once and under the log mutex, and no task retries forever.
- Now: `log0log::shuttle_tests::commits_are_durable`. The planted mistake is a group that waited for room and is then not appended.

### A4. One write covers the end of one log file and the start of the next
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: `group_write_buf` (551) yields operations for two files plus the new file header; the power fails after any subset of them reached the disk.
- Rule: recovery ends at the first missing block, every commit acknowledged before this write is there, and no commit of this write was acknowledged.
- Now: `power_failures_at_moments` cuts the power here (`LogGoesOnInNextFile`), and the model checks the commits. `wraps_across_files_and_checkpoints` has no crash.

### A5. The log wraps onto file 0 while a checkpoint is written there
- Coverage: covered | Risk: high | Tool: Shuttle, then Sim+events
- What meets what: the log writer writes header and blocks to `files[0]` under `writer`; the checkpointer writes a slot of the same file under `checkpointer`. Since a failed fsync stops the log (#366), it takes `writer` for that, too.
- Rule: neither write begins while the other one isn't synced, and both survive.
- Now: `log0log::shuttle_tests::log_wraps_during_checkpoints` lets both happen in many schedules and checks what is durable. `test0power::the_log_wraps_during_a_checkpoint` stops each of the two writes in turn, checks that the other one waits, lets the power fail at each step, and finds a log writer that leaves the fsync to the checkpointer.

### A6. The last, partly filled block is rewritten and the rewrite is torn or lost
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: commit 1 is durable in block B; commit 2 rewrites B with more data; the power fails during that write.
- Rule: commit 1 survives. This assumes that a 512-byte sector is written atomically. That holds for real disks, but not with 4 KiB physical sectors that do read-modify-write.
- Now: `a_torn_write_of_the_last_log_block` puts any part of the sectors of such a write on the disk, for two sizes of the second commit. Commit 1 is there, and commit 2 only with all of its sectors. Sectors of 4 KiB are not simulated.

### A7. A commit written without an fsync, then an fsync of only the next file
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: a write with `flush_log_at_trx_commit` 0 or 2, or for the buffer margin, ends in file 0; the next flushing write touches only file 1, and only the files of that write were synced. `flushed_to_disk_lsn` then covered both.
- Rule: `flushed_to_disk_lsn >= x` implies that every byte before `x` is durable in every log file.
- Now: fixed. `log0log_tests::a_flush_covers_every_file_written_before`, and Sim.

### A8. A log write or fsync fails
- Coverage: covered | Risk: high | Tool: Sim+err
- What meets what: the disk is full or reports an error in `write_up_to_task`; others wait on `writer`; `failed` is set (1180).
- Rule: no waiting or later commit gets Ok, nobody hangs, and after a restart the database holds exactly the acknowledged commits, plus possibly unacknowledged ones. A full disk is realistic here, because the log files are sparse (srv/srv0start.rs:107).
- Now: `commits_fail_after_the_log` covers the commits after the error. With mode 0 they returned Ok, because they looked at nothing. **Fixed:** they give the error, as in the other modes.
- Now: `each_write_of_the_log_fails` and `each_fsync_of_the_log_fails` cover the error itself, the checkpoint and the shutdown after it, and the restart. Several tasks that wait for the same write are only in the random `io_errors`.

### A9. The checkpointer's fsync takes the error that belongs to the log writer
- Coverage: covered | Risk: high | Tool: Sim+err
- See suspected bug 6. The rule is that a commit is acknowledged only if no fsync error was reported for its file since its write, no matter who received the error.
- Now: fixed. A checkpoint is not written while the log is, and if its write or fsync fails, the log takes nothing any more. `a_checkpoint_gets_the_error_of_the_log` in `src/tests/test0errors.rs` lets the fsync of the checkpoint fail between the write and the fsync of a commit.

### A10. Modes 0 and 2: what a crash may take away
- Coverage: covered | Risk: medium | Tool: Sim+events
- What meets what: commits in mode 0 or 2, the background task (1203), and a kill or power failure.
- Rule: the lost commits are the last ones in LSN order, never one in the middle. In mode 2 a process kill loses nothing. The loss covers about a second.
- Now: `a_crash_takes_only_the_last_second` cuts the power and kills the process in both modes. What is left are the first commits in LSN order, a power failure loses some, and none that is lost is older than 1.5 seconds. In mode 2 a kill loses nothing. The planted mistake is a log that is not flushed once a second.

### A11. The mode is changed while commits run
- Coverage: covered | Risk: medium | Tool: Shuttle or Sim
- What meets what: `ib_cfg_set("flush_log_at_trx_commit")` between a commit's append and its `commit_log_write` (trx/trx0trx.rs:648).
- Rule: a commit that begins after the change to 1 is durable when it returns, including all earlier log that it depends on. This meets A7.
- Now: `a_commit_is_durable_once_the_setting_says_so` commits with 0 or 2, changes the setting to 1, commits again, and the power fails. The planted mistake is a change to 1 that has no effect. `log0log::shuttle_tests::commits_are_durable` mixes commits with and without an fsync.

### A12. The background log task meets an error
- Coverage: covered | Risk: high | Tool: Sim+err
- See suspected bug 5. The rule is that after a transient error the log is still flushed about once a second, or the engine reports the failure to its user at once.
- Now: fixed. In `background_task_syncs_and_checkpoints` the first checkpoints fail, and the task goes on.

### A13. The caller of a commit is dropped during the log write
- Coverage: covered | Risk: medium | Tool: Sim+cancel
- What meets what: the write runs in its own task (`write_to`, 890), so it finishes; the transaction has already released its locks.
- Rule: the log stays usable, the next commit works, and the dropped commit is either there or not as a whole.
- Now: `commit_dropped_at_the_log_write`, with and without a crash, and `next_statement_after_a_dropped_one`.

### A14. The runtime ends during a log write
- Coverage: covered | Risk: medium | Tool: real threads
- What meets what: the spawned write task is dropped between two writes or before the fsync, and the process continues with another runtime.
- Rule: no commit was acknowledged for it, the files recover, and dropping the engine doesn't hang.
- Now: fixed. A write or fsync whose end nobody knows counts as failed, so later commits get an error until the restart. Before, each of them ran into an assertion of the log. `the_runtime_ends_in_a_log_write`, and `the_runtime_ends_in_a_checkpoint` for the fsync of a checkpoint, which can have the error of a log write. The same holds for the fsync of a data file: `the_runtime_ends_in_an_fsync`. The pages of a dropped batch stay dirty: `the_runtime_ends_in_a_page_write`. Such a batch counts as a failed write, too: `the_runtime_ends_in_a_batch`.

### A15. The commit returns an I/O error although the transaction is visible
- Coverage: covered | Risk: medium | Tool: Sim+err
- What meets what: `Trx::commit` releases locks and leaves the active list before it writes the log (trx/trx0trx.rs:609-649). Others may read the rows and commit on top of them.
- Rule: whoever depends on the failed commit can't get Ok either. The sticky `failed` flag should guarantee this, and that is what the test should check.
- Now: `commits_fail_after_the_log`: after the error every later commit that has changed something fails too, in each mode.

### A16. A mini-transaction larger than half the log buffer
- Coverage: covered | Risk: medium | Tool: real threads (an ordinary test)
- What meets what: an assertion ("mtr log too big") panicked under the log mutex while the pages were latched. It is gone, because the buffer grows now (`the_buffer_grows`).
- Rule: with the smallest `log_buffer_size` that the configuration accepts, no operation reaches the assert. Creating the doublewrite buffer and dropping large segments are the largest candidates.
- Now: `the_smallest_log_buffer_is_large_enough` creates a database, stores values of 3 MB, deletes one and drops the table. The planted mistake stores ten pages of a value in one mini-transaction. A large undo segment did reach the assert, in the commit, in the next start and in purge (#366). It is freed in many mini-transactions now, and `an_undo_segment_larger_than_the_log_buffer` checks that.

## B. Checkpoints and free space in the log

### B1. A group is appended while the checkpoint LSN is chosen
- Coverage: covered | Risk: high | Tool: Shuttle as a second check
- What meets what: `checkpoint_at_oldest` (1065) reads the oldest modification while an mtr appends and notes its pages.
- Rule: the checkpoint is never later than the oldest change that isn't on disk.
- Now: `log0margin_tests::checkpoint_does_not_pass_a_concurrent_append` appends from another thread exactly between the two reads.

### B2. Pages finish between the sync of the data files and the choice of the LSN
- Coverage: covered | Risk: high | Tool: Shuttle with a fake disk
- What meets what: `sync_data_files` ends; a batch then writes, syncs and completes its pages; only afterwards does the checkpoint read `oldest`.
- Rule: every page that left the flush list was synced by its own batch. The order in `write_batch` (fsync at flush.rs:339, completion at 345) guarantees it, and a test must fail if the two are swapped.
- Now: `pool::shuttle_tests::pages_are_written_in_order`. The planted mistake is the swapped order. A checkpoint that reads the oldest page before the end of the log is another one.

### B3. The checkpoint block is torn or lost
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: a write to one of two slots and a power failure before its fsync.
- Rule: recovery starts from the other slot and finds all log since then.
- Now: `power_failures_at_moments` cuts the power in this write (`CheckpointBlock`), so that it is lost or not. It is never torn: the block is one sector of 512 bytes. For a damaged block there is the unit test `max_checkpoint_picks_highest_valid_and_prefers_slot_2_on_tie` in `log0group.rs`.

### B4. Old log is overwritten before the new checkpoint is durable
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: `complete_checkpoint` (639) frees log space for appenders after the fsync of slot N.
- Rule: at no moment does the only durable checkpoint point into overwritten log. `nosync` gives this up by design.
- Now: the rule `needed_log_stays` compares every write of the log with the last checkpoint that is durable, in every run of the simulation. In `power_failures_with_a_small_log` the log is often full. One planted mistake is a checkpoint that is not synced, the other is that nobody makes room in the log. A value that is larger than the log once broke the rule, see trees X6.

### B5. Writing the checkpoint fails
- Coverage: covered | Risk: high | Tool: Sim+err
- What meets what: the write or fsync fails at 927-930. The number isn't raised, and a retry would use the same slot.
- Rule: the other slot stays intact and valid until the retry is durable. Because of A9, an Ok from the second fsync proves nothing.
- Now: there is no retry any more: after such an error the log takes nothing until a restart (A9). `each_write_of_the_log_fails` and `each_fsync_of_the_log_fails` include the writes of checkpoints.

### B6. More tasks than the margin allows for
- Coverage: covered | Risk: high | Tool: Sim or real threads, with a small log
- See suspected bug 13. The rule is that the LSN never passes the last durable checkpoint plus the log capacity.
- Now: `more_tasks_than_the_log_has_room_for`. With the smallest log that the tests use (two files of 1 MB), 200 inserts at once overwrote log that recovery needs. Now each task reserves room in the log (`log0room.rs`), and waits without latches until there is some. `log0margin_tests::rooms_never_add_up_to_more_than_the_log` checks the reservations, and `needed_log_is_not_overwritten` checks that the log fails rather than overwrite needed log if somebody writes without room.

### B7. Tasks wait for a checkpoint that can't progress
- Coverage: covered | Risk: medium | Tool: Sim
- What meets what: several tasks loop in `checkpoint_margin` (1004) while the oldest page is latched by one of them, or by a task that waits for them.
- Rule: every task leaves `free_check` within a bounded time once the pages can be written.
- Now: tasks that only waited for each other's checkpoint did so forever. This is fixed (`concurrent_checkpoints` in Sim). In `tasks_wait_for_a_checkpoint_that_cannot_progress` a page stays latched for two minutes while five tasks fill the log. All of them wait, and go on afterwards. The planted mistake is that nobody waits.

### B8. A nested mini-transaction skips the margin check
- Coverage: covered | Risk: medium | Tool: Sim, small log
- What meets what: `PageEnv::mtr_nested` doesn't wait for room in the log; a long operation holds an outer mtr and runs many nested ones.
- Rule: the same as for B6, for the largest possible number of nested mtrs within one outer one.
- Now: the nested ones write into the room of the outer one, which keeps it until its latches are released. In B6's test the undo records are written like that. The rule `needed_log_stays` checks every run.

### B9. Two checkpoints with `write_always` at the same time
- Coverage: covered | Risk: low | Tool: Shuttle
- What meets what: `checkpoint(oldest, true)` queues on `checkpointer` with an LSN chosen before. An older one can be written after a newer one.
- Rule: the last checkpoint LSN never goes down. In production `write_always` is used only at creation and shutdown, so this is a guard for later callers.
- Now: `log0log::shuttle_tests::log_wraps_during_checkpoints`. The planted mistake writes the LSN that the checkpoint came with.

### B10. A forced checkpoint during DML, DDL and a crash
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: `make_checkpoint_at` (1100) against running mtrs, and a power failure in it.
- Rule: every acknowledged commit survives.
- Now: Sim, `harness/tests/engine_crash.rs` (process kill) and `crash_matrix` (one task) each do this at random moments. `test0power::power_failures_in_forced_checkpoints` lets the power fail at writes and fsyncs of forced checkpoints while other tasks change rows and build an index, and finds a checkpoint that goes too far.

### B11. Reads while the log is full
- Coverage: covered | Risk: medium | Tool: Sim
- What meets what: the writers wait for a checkpoint that can't go on, and others only read.
- Rule: a read reserves no room, and so doesn't wait. The exception is an index that isn't unique and not clustered: its leaves can have entries in the insert buffer, and merging them writes log. Such a read reserves its room before its first latch, or it could wait for room with a latch that a writer needs.
- Now: `reads_do_not_wait_for_a_full_log` latches the oldest page, lets five tasks fill the log, and scans rows with old versions and large values meanwhile. A scan of the index that isn't unique waits, and goes on afterwards. The planted mistake is that all reads reserve room. In debug builds the commit of a read fails if it has changed a page (`a_read_must_not_change_a_page`).

## C. Page flushing and the doublewrite buffer

### C1. A page is written before its log
- Coverage: covered | Risk: high | Tool: none needed
- What meets what: `write_batch` (buf/pool/flush.rs:207) and unflushed log.
- Rule: a page with LSN `x` reaches the disk only when the log up to `x` is durable.
- Now: `mtr0mtr_tests::wal_rule_end_to_end` uses the real log, and Sim's `finds_a_missing_fsync_of_the_log` shows that the rule is checked under power failures.

### C2. A page is changed again while its copy is being written
- Coverage: covered | Risk: high | Tool: Shuttle with a fake disk, or Sim+events
- What meets what: the flusher has released S and is writing; a writer gets X and raises `newest`; `complete` (118) compares.
- Rule: the page stays dirty, and its `oldest_modification` becomes the LSN of the copy. No checkpoint passes the new change, which reaches the disk later.
- Now: `pool::shuttle_tests::pages_are_written_in_order`. The planted mistake is a `complete` that doesn't compare the LSNs. `pool::shuttle_tests::a_page_is_changed_while_it_is_written` makes checkpoints meanwhile, also when the write fails. The planted mistakes are an `oldest_modification` that is the LSN of the last change, and a page that is taken off the flush list and put back in two steps. `test0power::a_checkpoint_after_changes_during_a_page_write` lets the power fail during the write and after the checkpoint that follows it.

### C3. Two batches want the same page
- Coverage: covered | Risk: high | Tool: Shuttle
- What meets what: `flush_list_up_to` from a user task and `evict_round` (buf/pool/backend.rs:990) from another. `F_BEING_WRITTEN` decides (flush.rs:228).
- Rule: at most one write of a page is under way at any time.
- Now: `pool::shuttle_tests::pages_are_written_in_order`. The disk refuses two writes to one page at the same time. The planted mistake ignores `F_BEING_WRITTEN`.

### C4. A flush is cancelled while its page write runs
- Coverage: covered: `write_of_a_cancelled_flush_ends_late` | Risk: high | Tool: Sim+cancel
- See suspected bug 1. The rule is the same as for C3, and it includes writes whose caller is gone.
- Now: `conformance::random_cancellation_leaves_pool_consistent` cancels flushes at random, but it never compares the byte that it changes. A lost update would pass that test.

### C5. The doublewrite block is reused while home writes still run
- Coverage: covered | Risk: high | Tool: Sim+cancel, Sim+err
- What meets what: the slot is released early because the batch was cancelled, or because one home write failed after others had been written but not synced (flush.rs:327-341). The next batch overwrites the block, and the power fails.
- Now: a cancelled caller no longer releases the slot (the test of C4).
- Rule: a doublewrite copy is replaced only when its home page is durable or can no longer be torn.
- Now: **Fixed** for a failed home write. If the disk is full, the pages of the batch that were written are synced before the slot is free (`the_disk_is_full`). The pages that failed can be torn, also old ones if the file system never writes in place (Btrfs, ZFS, XFS with reflinks). So their slot keeps the copies, and the next batch writes these pages again before anything else, or fails too (`the_disk_is_full_for_old_pages`, `doublewrite_keeps_a_torn_page`, `a_torn_page_is_written_before_a_newer_version`). The pages of a batch are written at the same time, so several can be torn at once, and each keeps its copy until all are whole (`doublewrite_keeps_all_torn_pages`, `several_writes_of_a_batch_fail`, and `pool::shuttle_tests::a_full_disk_stops_some_pages_of_a_batch` with the planted mistake that only the first copy is kept). All of them are under way at once (`a_batch_writes_all_pages_at_the_same_time`). The batch waits for all its writes, also after one has failed (`a_batch_ends_after_all_its_writes`), and a tablespace is dropped only after them (`a_drop_waits_for_all_writes_of_a_batch`). If the runtime ends during the writes, that counts as a failed one (`the_runtime_ends_in_a_batch`). Until there is space for it, no page of any table is written. The copy is given up when a DROP has taken the tablespace out of the registry. If the power fails right then, before the file is gone, the next start can find the torn page without its copy. That window has no test, and nothing is done about it. After any other error nothing is written any more (`each_write_of_a_table_fails`).

### C6. Both doublewrite blocks are busy
- Coverage: covered | Risk: medium | Tool: Shuttle
- What meets what: three or more batches in `write_block` (buf/pool/dblwr.rs:283); the third waits in `select!` on both locks; one holder fails or is dropped.
- Rule: every batch gets a block, nobody waits forever, and no block has two owners.
- Now: `pool::shuttle_tests::batches_share_two_blocks` with four batches, and `a_cancelled_batch_leaves_no_block_locked`. The planted mistakes are a block that is given back too early, and a batch that waits for the first block only.

### C7. The power fails while the doublewrite block itself is written
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: the copy is torn, and the home page is intact because its write hasn't begun.
- Rule: recovery uses the home page and doesn't fail because of the broken copy.
- Now: `power_failures_at_moments` cuts the power here (`CopiesWritten`).

### C8. The power fails during the home writes
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: a torn home page and an intact copy.
- Rule: recovery restores every torn page.
- Now: `log0recovery_tests::torn_page_is_restored_from_the_doublewrite_buffer`, `crash_matrix` with `Crash::Torn` through the real pool, and Sim's `finds_a_missing_fsync_of_the_doublewrite_buffer`. Neighbours are written together, and Sim tears each page of such a write on its own: it finds the planted bug `OneOfNeighboursRestored`, which repairs only the first of them (`a_torn_page_behind_another_one_needs_its_copy`). One torn page looks sound, and isn't restored: a new one whose first and last sector still have the zeros of the file, because 1.0.6 takes LSN 0 and checksum 0 as valid. The log has it from its creation on, and rebuilds it (`log0recovery_tests::a_new_page_with_only_its_middle_is_rebuilt`).

### C9. An old copy of a page is restored
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: the two blocks hold copies of the same page from different times; `restore_pages` took the first one and compared no LSN.
- Rule: the newest intact copy is restored, and never one that is older than the checkpoint.
- Now: fixed. `preflush_tests::doublewrite_restore_from_trx_sys_header`, and Sim.

### C10. The doublewrite buffer is turned off and on between starts
- Coverage: covered | Risk: high | Tool: an ordinary test
- See suspected bug 14.
- Now: `api0_tests::an_old_copy_replaces_no_torn_page`. **Fixed:** a copy older than the last checkpoint is ignored.
- Left open: a copy whose LSN is exactly that of the checkpoint counts. It can be of a dropped table whose space id a new one has now (tables C15), because the log behind the checkpoint doesn't name that id. It would replace a page only if the engine ran without the doublewrite buffer between two crashes and this page is torn in the second one.

### C11. An fsync of a data file fails while two batches use the file
- Coverage: covered | Risk: high | Tool: Sim+err
- See suspected bug 6. The rule is that pages become clean only if every fsync since their write succeeded.
- Now: fixed. There is one fsync of a file at a time, and after a failed one nothing is written to any data file until a restart. Recovery then writes the pages again, because they can be in the page cache only. `another_fsync_gets_the_error_of_a_page`, `each_fsync_of_a_table_fails` and `each_fsync_of_the_system_tablespace_fails`.

### C12. The disk is full when a page is written home
- Coverage: covered | Risk: medium | Tool: Sim+err
- What meets what: an extended file is sparse (fil/fil0fil.rs:1018), so a page write can fail long after the extension succeeded. The page stays dirty and the checkpoint can't advance.
- Rule: no data is lost, operations fail with an error instead of hanging, reads still work, and the engine recovers without a restart once there is space.
- Now: a file that grows reserves its space, so the page has room and the statement gets the error (`a_statement_finds_no_space`). `the_disk_is_full` and `the_disk_is_full_without_copies` check the rule for file systems that can't reserve space.

### C13. A flush error hits a user who has nothing to do with it
- Coverage: covered | Risk: medium | Tool: Sim+err
- What meets what: `free_check` and eviction run the flush in the caller's task, so an error in table A's file fails an operation on table B.
- Rule: the operation on B fails cleanly, with its mini-transaction not started, and B isn't damaged.
- Now: `a_table_whose_file_cannot_be_written_meets_work_on_another`. After the first failed write no data file is written any more, so work on B fails once the log or the pool needs that. It changes nothing, and after a restart both tables are whole.

### C14. Eviction finds only dirty, latched or busy pages
- Coverage: covered | Risk: medium | Tool: Shuttle
- What meets what: `make_free` (backend.rs:704), a full pool and slow writes.
- Rule: a frame is freed, or the caller gets an error after `alloc_wait`.
- Now: `exhaustion_times_out_then_recovers` latches all pages, and `end_of_a_flush_wakes_a_waiter` writes all of them slowly. In `a_full_pool_of_dirty_pages` all are dirty and no write succeeds: the caller gets an error, no change is lost, and there are frames once there is space on the disk.

### C15. A tablespace is dropped while a batch writes its pages
- Coverage: covered | Risk: high | Tool: Shuttle or Sim+events
- What meets what: `drop_space` (backend.rs:1184) waits for `F_BEING_WRITTEN` and then discards the page; the batch still has to sync the file that is about to be deleted.
- Rule: the batch completes its pages of other tables, no error reaches other users, and no write goes to a new file under the old path. After a cancelled flush (C4) the flag no longer shows the running write.
- Now: `pool::shuttle_tests::a_tablespace_is_dropped_during_flushes`. The disk refuses writes to a file that is gone. The planted mistake drops the pages without waiting for a write.

## D. Data files

### D1. The power fails after a file was extended
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: `extend_space_to_desired_size` (fil0fil.rs:973) set the length without an fsync; the redo for the space header is durable.
- Rule: the length is durable before the header is changed.
- Now: fixed. `fil0fil_tests::extended_file_is_fsynced`, and Sim, which loses every length that was not fsynced.

### D2. Two tasks extend the same tablespace
- Coverage: covered | Risk: high | Tool: Shuttle
- Now: `two_tasks_extend_a_file`. The second task waits for the header page. A file can also grow before the header is latched, so `fil` lets one extension of a space run at a time (`a_late_extension_does_not_cut`). An extension whose caller is gone stays in #366.
- What meets what: the size is read, then `set_len(want)` runs without a lock. The comment at 1000 states the assumption that the X latch on the space header serializes the callers.
- Rule: the file never gets shorter and no page is given out twice. The test should also cover a cancelled extension, whose `set_len` can still run after the latch was released.

### D3. The extension fails because the disk is full
- Coverage: covered | Risk: medium | Tool: Sim+err
- What meets what: `set_len` fails in the middle of an mtr that has already changed pages.
- Rule: the user gets an out-of-space error, the statement is rolled back, and the space header agrees with the file.
- Now: `the_header_of_a_space_on_a_full_disk` compares the header with the size in memory and with the file, and `a_failed_extension_changes_nothing` checks the registry. For the statement and its rollback: `a_statement_finds_no_space`, `a_rollback_on_a_full_disk`.

### D4. The open-file limit closes a file that others use
- Coverage: covered | Risk: high | Tool: Shuttle as a second check
- What meets what: `try_to_close_file_in_lru` (491) and running I/O or unsynced writes.
- Rule: a file with running I/O or unsynced writes isn't closed.
- Now: `fil0fil_tests::a_file_with_io_in_flight_is_not_closed` holds the handle and checks both. The concurrent version isn't steered.

### D5. Two tasks open the same file at once
- Coverage: covered | Risk: low | Tool: Shuttle
- What meets what: `node_file` (423). One task opens the file, and the other one waits for that and looks again.
- Rule: both use one handle and `n_open` counts it once.
- Now: `two_tasks_open_the_same_file` holds the first task in its `open`, and the second one doesn't open the file, too.

### D6. Many tasks need files beyond the limit
- Coverage: covered | Risk: medium | Tool: real threads
- What meets what: `prepare_for_open` sleeps and syncs all tablespaces while pages are latched. It only logs an fsync error.
- Rule: no hang, and an fsync error isn't lost.
- Now: `many_tasks_need_files_beyond_the_limit`. After two rounds a file is opened beyond the limit, and since a failed fsync is remembered, all later ones fail, too. The planted mistakes are a loop without an end, and an error that is forgotten. The writes of a batch need up to 64 files at the same time. Files are opened one after the other, so these writes don't pass the limit together (`a_batch_of_writes_keeps_the_limit`).

### D7. A power failure during the creation of an `.ibd` file
- Coverage: covered | Risk: medium | Tool: Sim+events
- What meets what: `create_new_single_table_space` (891): created, sized, page 0 written, synced.
- Rule: after recovery the table is gone or whole, the start doesn't fail because of an empty or half file, and the same name can be used again.
- Now: `power_failures_at_moments` cuts the power after the creation of the file and after each of its first writes (`NewFile`). `a_file_without_its_first_page` starts with files of several lengths whose first page is missing or written in part: the table is gone, the file is deleted, and a table with the name can be created. Since a new file has a name of its own until the commit, a file that is left over can't block the name of a table.

### D8. The file's name isn't durable
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: create, rename, unlink or mkdir, and a power failure before or after the fsync of the directory.
- Rule: a table with acknowledged rows has its file under the right name.
- Now: fixed (#366). The engine syncs the directory after each of them, and all its directories at the start, because an engine that was killed may not have come to it. Every run of Sim loses names that are not synced, and `finds_a_missing_fsync_of_a_directory` shows that it notices. `directories_are_fsynced`, `new_log_files_are_fsynced` and `the_start_and_a_database_drop_sync_directories` check each call, and `each_fsync_of_a_directory_fails` lets each one fail. `test0power::names_after_a_power_failure` lets the power fail right after a table or a database was created or dropped, or a table renamed, and finds a missing fsync in each but the creation of a database. If the fsync of a directory fails after a rename or for a new database directory, `Fil` repeats it before it syncs another one, and at the shutdown: the file would be lost if its old name is gone and the new one isn't durable, and so would the tables of the new database. `a_table_is_not_lost_between_two_directories` and `each_fsync_of_a_directory_fails` find that, and `a_failed_fsync_of_a_directory_is_repeated` checks the order. One gap is left: a start doesn't know which directory was missing. It syncs them in the order of their names, so on a file system that doesn't keep the order of renames, a power failure in the middle of that could still lose the file. Sim can't show a missing fsync of the old directory after a rename into another one, because the file is there either way.

### D9. An error or a cancellation during the creation of a file
- Coverage: covered | Risk: medium | Tool: Sim+err, Sim+cancel
- What meets what: the error path at 933 deletes the file. A dropped future deleted nothing and left the file behind (**fixed:** a task undoes the statement).
- Rule: the next CREATE TABLE with the same name works.
- Now: `name_after_an_undone_create` drops the call at each wait, or lets a read fail, and then creates the table again.

### D10. A read or prefetch of a tablespace that is being deleted
- Coverage: covered | Risk: medium | Tool: Shuttle as a second check
- What meets what: `start_delete` (383) and `read_raw` (707).
- Rule: no page of the dropped space enters the pool.
- Now: `conformance::drop_space_discards_pages` checks the read after `start_delete`. `a_drop_meets_a_waiting_miss` has a read that passed the check just before, in the vmcache pool.

## E. Recovery

### E1. A mini-transaction is incomplete at the end of the log
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: the power fails between two blocks or files of one group.
- Rule: nothing of the group is applied, and the log goes on where the last complete group ends.
- Now: `trailing_incomplete_group_is_discarded` plants one and recovers twice. The group that crosses a file boundary is only hit by luck.

### E2. Old blocks follow the end of the log
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: blocks of a previous round, or of a previous recovery's discarded tail, look like a continuation.
- Rule: recovery stops at the true end.
- Now: fixed. `log0recovery_tests::log_of_before_the_last_recovery_is_not_read` plants such a block. In Sim it is luck.

### E3. The power fails again during recovery
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: `restore_pages`, the apply batches (log/log0recovery.rs:526, 651) and the rewritten checkpoint (909), each interrupted, several times in a row.
- Rule: any number of interrupted recoveries leads to the same state as a single complete one.
- Now: `power_failures_at_moments` interrupts recovery at each of its steps, up to five times in a row: while it restores torn pages (`TornPages`), when it has read the log (`LogRead`), at one of its writes (`RecoveredPages`), and at its end (`PagesRecovered`). The planted bug `RecoveryWithoutCopies` is found this way. This includes the case where recovery's own doublewrite batch overwrites the only good copy of a page.

### E4. The process is killed, recovery runs, then the power fails
- Coverage: covered | Risk: high | Tool: Sim+kill
- See suspected bug 3. The rule is that recovery makes the log it read durable before it writes any page from it.
- Now: fixed. `log0recovery_tests::the_log_is_durable_after_recovery`, and `power_failures_at_moments` (`LogOfKilledProcess`): the process is killed while its log is not synced, and the power fails while recovery writes pages. The planted bug `RecoveryWithoutLogSync` is found this way. In the random runs one failure in four is only a kill, but this combination came up in just one of 40.

### E5. The power fails after recovery and before the rollback of open transactions ends
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: the background rollback (srv/srv0engine.rs:966), new user transactions and a second failure.
- Rule: every transaction that was open is fully rolled back after the next start, and new commits survive.
- Now: `a_crash_while_recovery_rolls_back`, with a commit beside the rollback, and `power_failures_at_moments` (`RecoveredRollback`) with many transactions, but no new ones beside the rollback.

### E6. An I/O error during recovery
- Coverage: covered | Risk: high | Tool: Sim+err
- What meets what: a read or write fails, or the disk is full, in any step of `recv_recovery_from_checkpoint_start` (752) or `finish`.
- Rule: the start fails with an error and changes nothing that prevents a later start from succeeding.
- Now: `each_open_in_a_start_fails`, `each_fsync_in_a_start_fails`, `reads_in_a_start_fail` and `writes_in_a_start_fail`. The start fails, or it goes on without what failed, such as a read ahead, and the next one has everything. There, the log is on the disk before the start. `each_fsync_of_the_log_in_a_recovery_fails` begins with log that only the page cache has: the start fails before it writes a page with changes from there, and the next one begins at the same checkpoint. The planted bug `RecoveryIgnoresLogSync` is found by the rule that no page is written before its log. Recovery writes the pages of a batch at the same time, so others can be under way when a write fails: `a_write_of_a_batch_fails` checks that they have ended when recovery returns the error, that no fsync follows, and that a recovery after a power failure has every page.

### E7. The start is cancelled during recovery
- Coverage: covered | Risk: high | Tool: an ordinary test
- What meets what: the future of `Srv::startup` is dropped by a timeout, and the application starts the engine again while the last blocking write is still running.
- Rule: the second start isn't disturbed by the first one's write.
- Now: `a_start_meets_a_dropped_one`. A dropped start goes on in a task and holds the lock of the first data file, so another start is refused until it has ended. The test fails if the lock is not taken. `dropped_startup_is_finished` drops the start at each of its steps.

### E8. A corrupt record in the middle of the log
- Coverage: covered | Risk: high | Tool: an ordinary test that plants the record
- What meets what: `report_corrupt_log` only warned; `finish` returned Ok and the engine went on writing at that point.
- Rule: the start is refused and leaves the log as it is, unless `force_recovery` is set. 1.0.6 goes on, and asks the user to check the tables. A log that a healthy engine wrote is never refused.
- Now: fixed. `a_corrupt_record_is_not_the_end_of_the_log` fails without the refusal. A torn end of the log, old blocks behind it and new log files are in A6, E2 and F4. A block with a wrong checksum still counts as the end of the log, wherever it is: a power failure leaves the same.

### E9. A table's file is missing or unreadable at one start only
- Coverage: covered for an unreadable file | Risk: high | Tool: Sim+err
- What meets what: `add_to_hash_table` (419) drops records of unknown spaces; a new checkpoint follows; the file is back at the next start.
- Rule: such a table is refused instead of being opened without its changes.
- Now: `records_for_missing_spaces_are_skipped` checks the skipping. A start that can't open or read a file fails (`each_open_in_a_start_fails`, `a_file_that_cannot_be_opened_is_not_a_dropped_table`).
- A file that is gone at one start is taken for dropped, as in 1.0.6: the log can't tell, because a DROP deletes the file before its record is durable. If the file comes back, it lacks those changes (the ignored test `test0power::bug_a_file_is_missing_at_one_start` shows it). That needs somebody who moves files between two starts, so nothing is done about it.

### E10. Recovery with little memory applies in batches while it scans
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: the hash is full (812) and pages are written before the scan has reached the end of the log.
- Rule: the result is the same as with one batch.
- Now: `apply_batches_when_the_hash_is_full`. A power failure between two batches is part of E3 and E4.

### E11. A group larger than the parsing buffer
- Coverage: covered | Risk: medium | Tool: an ordinary test
- What meets what: an mtr of nearly half of a large `log_buffer_size` and the parsing buffer, which had a fixed size of 2 MiB.
- Rule: whatever the engine can write, it can recover.
- Now: fixed. The buffer grows. `a_group_larger_than_the_parsing_buffer` fails with the old limit. `recovery_reads_what_a_large_log_buffer_writes` shows that a value of 3 MiB is written in many small groups, so today's engine doesn't need a large one.

### E12. A crash with a compressed table
- Coverage: covered | Risk: high | Tool: an ordinary test
- See suspected bug 15. Today's API can't create such a table, so this concerns databases from 1.0.6 and the day when creation is ported.
- Rule: every page of the file is as before the crash.
- Now: fixed. `recovers_the_file_of_a_compressed_table`, for all five page sizes. The tests before it recovered such pages only in memory, where the size of the pages was given.

### E13. The system tablespace grew and the crash came before the extension was durable
- Coverage: covered | Risk: high | Tool: Sim
- Rule: a file is at least as long as its header says once the log has that header, and the new pages can be used.
- Now: `test0power::a_power_failure_when_the_system_tablespace_grows` lets the power fail when the new size is in the log and nothing was synced after that. It finds an extension that is not synced. See also bug 16 and D1.

### E14. A clean shutdown is followed by a start without recovery
- Coverage: covered | Risk: high | Tool: none needed
- What meets what: the checkpoint LSN and the LSN stamped into the data files.
- Rule: equal LSNs mean no recovery, and unequal ones mean recovery.
- Now: `clean_shutdown_needs_no_recovery` checks both.

### E15. A killed process leaves pages that it has not synced
- Coverage: covered | Risk: high | Tool: Sim+kill
- What meets what: recovery finds the changes in the files already, so it doesn't write these pages. The next checkpoint lets go of their log, and then the power fails.
- Rule: the pages are synced before that checkpoint.
- Now: the engine is right, because `FilePageStore::flush` syncs all data files at the start, not only those that recovery has written. `a_killed_process_leaves_pages_that_are_not_synced` fails if it syncs only the latter, and `power_failures_at_moments` cuts the power after this checkpoint (`PagesOfKilledProcess`). Seven seeds of that moment did not find the same mistake: recovery nearly always writes to every file.

### E16. The log at the last checkpoint is missing
- Coverage: covered | Risk: high | Tool: an ordinary test that damages the log
- What meets what: something has overwritten or damaged the log block of the last checkpoint, and the database is started.
- Rule: the start is refused before it changes a data file. A checkpoint is written only when its log is durable, so committed changes can be missing. 1.0.6 prints an error and goes on with an empty log. With `force_recovery=6` it doesn't read the log at all, and then we start, too.
- Now: `srv0start_tests::missing_log_at_the_checkpoint_is_refused`. It fails without the check. At level 6 no file is written, so that a normal start stays possible: `api0force_tests::a_damaged_log`.

## F. Creating the database and the log files

### F1. The power fails while the database is created
- Coverage: covered | Risk: medium | Tool: Sim+events
- What meets what: `open_or_create_data_files` (srv/srv0engine.rs:373), then the log files, then the system pages, then the first checkpoint.
- Rule: the next start creates the database or continues, or it says clearly that the files must be deleted.
- Now: `the_power_fails_while_a_database_is_created` cuts the power at many steps. Without log files, `ibdata1` is refused as "not shut down cleanly", which is safe but final.

### F2. The new log files aren't durable
- Coverage: covered | Risk: high | Tool: none needed
- See suspected bug 4.
- Now: fixed. `srv0start_tests::new_log_files_are_fsynced`. It also checks that their directory is synced.

### F3. Some of the log files exist
- Coverage: covered | Risk: medium | Tool: none needed
- What meets what: a crash between the creation of file 0 and file 1.
- Rule: the start is refused and nothing is overwritten.
- Now: `srv0start_tests::missing_or_mis_sized_log_files_are_refused`, and `a_refused_start_creates_no_log_file` starts twice. **Fixed:** the check ran after the missing file was created, so the next start saw a full set of files.

### F4. The power fails while log files are recreated
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: `Log::reset_logs` writes two checkpoints with new numbers; either of them can be missing afterwards.
- Rule: the next start uses the new checkpoint or is refused.
- Now: `a_crash_while_log_files_are_made_anew`, with a power failure or a kill at each step. If the start is refused, it works again when somebody has removed the new files. The planted mistake is a log that begins at the first LSN and not where the pages are.

### F5. The power fails while a data file is added to the system tablespace
- Coverage: covered | Risk: medium | Tool: Sim+events
- What meets what: the new file exists with flushed LSN 0, while the space header doesn't know it yet.
- Rule: the next start works, and the file is part of the space exactly once.
- Now: `the_power_fails_while_a_data_file_is_added` cuts such a start at one step after the other. **Fixed:** the header kept its size, so the engine never used the file, not even without a power failure. Now each start raises the size to that of the files (`a_data_file_makes_room_in_a_full_tablespace`). 1.0.6 does so only in the start that creates the file. The same start uses what a cut extension has left (`a_data_file_is_longer_than_its_header_says`).

## G. Shutdown

### G1. The power fails during a clean shutdown
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: the last flush, the last checkpoint and the stamping of each data file (srv0engine.rs:1195).
- Rule: the next start recovers, whichever of the files are stamped.
- Now: `power_failures_at_moments` cuts the power at one of the last writes (`Shutdown`) and at the stamp (`FilesClosed`). The simulation has only one data file; for several see tables D17.

### G2. The shutdown gets an I/O error
- Coverage: covered | Risk: high | Tool: Sim+err
- What meets what: `shutdown` (1107) notes errors and continues. With the log on, the stamp uses the last real checkpoint, so recovery should still work. Without the log, see suspected bug 2.
- Rule: files are stamped as clean only if everything before succeeded.
- Now: with the log on, `each_write_of_the_system_tablespace_fails` and the other tests of `fail_each` shut down while writes and fsyncs fail. Without the log, see H1. **Fixed:** page 0 keeps its mark after a failed flush.

### G3. Two shutdowns, or a cancelled one
- Coverage: covered | Risk: medium | Tool: Sim+cancel, or real threads
- Now: fixed. `two_shutdowns_at_once` and `dropped_shutdown_is_finished`. See suspected bug 12.

### G4. Shutdown while transactions, DDL or background drops run
- Coverage: covered | Risk: high | Tool: Sim
- Now: `a_shutdown_waits_for_running_calls`, `a_shutdown_ends_lock_waits`, `a_shutdown_waits_for_the_rollback_of_a_dropped_handle` and `a_shutdown_waits_for_running_reads`.
- What meets what: user tasks that still append and dirty pages after the last checkpoint has begun.
- Rule: the files are stamped clean only when nothing can change any more, or the next start recovers.

### G5. Shutdown without a flush, then a crash or a normal start
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: `NoBufpoolFlush` flushes the log only.
- Rule: the next start recovers everything.
- Now: `a_shutdown_without_a_flush`, with a power failure and with a normal start, after commits that were not durable before the shutdown.

## H. The mode without a log

### H1. A crash after an earlier clean shutdown
- Coverage: covered | Risk: high | Tool: Sim+kill, or a child process that is killed
- See suspected bug 2.
- Now: `a_crash_without_a_redo_log_is_noticed`, after a shutdown without a flush and after one with failed writes. **Fixed:** page 0 has a mark while the engine runs without a log, and a start refuses such a database, unless `force_recovery` is 6.

### H2. The coordinated shutdown is interrupted
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: the power fails while the last pages are flushed or the stamp is written.
- Rule: the next start refuses the database or finds it complete.
- Now: `the_power_fails_in_a_shutdown_without_a_log` cuts the power at each step. The mark in page 0 (H1) is replaced only when all pages are durable and the log files begin again at their LSN, so an earlier stop is refused.

### H3. The mode changes between two starts
- Coverage: covered | Risk: high | Tool: an ordinary test
- See suspected bug 2.
- Now: `the_redo_log_is_turned_off_and_on`. **Fixed:** a shutdown without a log lets the log files begin again where the pages are, and a start without a log recovers from them like any other start.

### H4. A clean shutdown and a restart
- Coverage: covered | Risk: high | Tool: none needed
- What meets what: `LsnSource` and the pages' LSNs across a restart.
- Rule: every commit is there and LSNs never go back.
- Now: `api0_tests::data_survives_restart_with_redo_log_off`, for one table with 4000 rows.

### H5. The log is reset over old checkpoints and the power fails
- Coverage: covered | Risk: high | Tool: Sim+events
- What meets what: `reset_logs` restarts the checkpoint numbers at 0, while the slots still hold higher numbers from an earlier run with the log on.
- Rule: a later start with the log on doesn't pick the older checkpoint. This needs H3 as well.
- Now: `the_power_fails_in_a_shutdown_without_a_log`. The log is only reset over old checkpoints by a shutdown without a log. Until that has written both new ones, page 0 has the mark of H1, and the next start is refused.

## I. DDL and files

### I1. DROP TABLE is cut short before or after the file is deleted
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: the file is deleted after the commit.
- Rule: a drop that isn't committed is undone, and one that is gets finished; there is never a table without its file.
- Now: `a_transaction_with_drops` and `an_end_while_a_dropped_table_is_open`, also with a file that is gone already. The moment between `drop_space`, which discards dirty pages, and the unlink isn't forced.

### I2. TRUNCATE is cut short
- Coverage: covered | Risk: high | Tool: Sim+events
- Rule: the table is whole or empty, and can be used.
- Now: `the_power_fails_during_a_truncate` cuts the power at each step, with a file of its own and in the system tablespace.
- See suspected bug 9.

### I3. RENAME of a table with its own file is cut short
- Coverage: covered | Risk: high | Tool: Sim
- What meets what: the file is renamed before the commit, and `MLOG_FILE_RENAME` isn't replayed.
- Rule: name and file agree after recovery.
- Now: fixed (#366). The start, and a rollback, give the file the name of its table: `files_have_the_names_of_their_tables_after_a_rename`, `a_rename_after_an_undone_one`, `a_crash_around_a_rename`, `a_power_failure_before_a_rename_is_in_the_log`.

### I4. RENAME while a batch writes the table's pages
- Coverage: covered by `a_rename_during_a_page_write` and `a_page_write_during_a_rename` | Risk: high | Tool: Shuttle, or Sim+events
- See suspected bug 8.

### I5. An unfinished CREATE INDEX after recovery
- Coverage: covered by `crash_undoes_a_ddl_and_rows_of_another_table` for a finished build (it was the known bug `bug_unfinished_index_after_recovery`) | Risk: high | Tool: Sim
- What meets what: a crash before the DDL transaction commits.
- Rule: the index isn't used and its pages are free.

### I6. Deleting the file fails
- Coverage: covered | Risk: medium | Tool: Sim+err
- What meets what: `delete_tablespace` (fil0fil.rs:1070) has removed the space from memory when the unlink fails; the caller sees only `false`.
- Rule: the table is dropped and the leftover file doesn't block the name or the next start, or the drop fails and the table still works.
- Now: `a_file_cannot_be_deleted` and `the_file_of_a_dropped_table_cannot_be_deleted`. **Fixed:** the file is deleted after the commit, which succeeds. If that fails, the next start tries again.

### I7. DROP or TRUNCATE is cancelled after `start_delete`
- Coverage: covered | Risk: medium | Tool: Sim+cancel
- What meets what: the flag "is being deleted" stays set when the future is dropped, and part of the dirty pages is discarded.
- Rule: the operation is finished in the background or undone. A table that can't be read any more isn't acceptable.
- Now: `dropped_drop_is_finished` for DROP TABLE, DROP DATABASE and TRUNCATE, which go on in the background, and `dropped_drop_fails` for one that then gets an error.

### I8. Dirty pages are discarded, the checkpoint passes them, and the DDL is rolled back
- Coverage: covered | Risk: high | Tool: Sim+events
- Now: `a_checkpoint_before_the_file_of_a_table_is_deleted` for DROP and TRUNCATE, `the_power_fails_during_a_drop_table` and `the_power_fails_during_a_truncate`.
- What meets what: `drop_space` empties the flush list; the background checkpoint moves on; the power fails before the unlink. The file still exists with old pages, and the log that would repair them is behind the checkpoint.
- Rule: no such table is ever used again. The file is only emptied after the commit, and a new table never gets the number of its tablespace.

### I9. A background drop, DROP DATABASE and a crash
- Coverage: covered | Risk: medium | Tool: Sim
- What meets what: trees and files wait for an open cursor, and the process ends.
- Rule: the drop stays, and the next start does what is left.
- Now: `an_end_while_a_dropped_table_is_open` and `a_shutdown_ends_when_a_drop_waits_for_the_latch`; `the_power_fails_during_a_drop_database` and `the_power_fails_during_a_drop_in_the_background` cut the power at each step. What is left to do is in SYS_INDEXES, where it was only in memory before (**fixed**).

### I10. The transaction of a finished file operation fails to commit
- Coverage: covered | Risk: high | Tool: Sim+err
- Now: `ddl_that_fails_to_commit` for CREATE, DROP, RENAME and TRUNCATE, `each_error_during_a_truncate`, and `a_truncate_without_a_free_frame` for a commit that finds no free frame. The files only change after the commit.
- What meets what: the file is deleted, renamed or recreated, and then the commit or a later step gets an I/O error (dict0ddl.rs:515-523).
- Rule: the dictionary in memory, the dictionary on disk and the files agree.

## J. Mini-transactions, errors and cancellation

### J1. The log refuses a finished mini-transaction
- Coverage: covered by `an_unlogged_change_stops_the_engine` | Risk: high | Tool: Sim+err
- **Fixed:** the engine stops (suspected bug 7). The rule is that changes without log never reach the disk.

### J2. An operation is dropped in the middle of a mini-transaction
- Coverage: covered by `an_unlogged_change_stops_the_engine` | Risk: high | Tool: Sim+cancel, in a release build
- What meets what: `Drop for Mtr` (mtr/mtr0mtr.rs:1190) with modified pages, at an await for another page or for log space.
- Rule: either this can't happen, because operations run in a task of their own, or the engine stops.
- **Fixed:** it stops (suspected bug 7). Before: `cancelled_mtr_releases_everything` cancels an mtr that has changed nothing, and `dropping_modified_mtr_is_a_debug_error` only shows the assertion.

### J3. `nosync`, `littlesync` and `O_DSYNC`
- Coverage: covered | Risk: medium | Tool: Sim
- What meets what: each value skips certain fsyncs.
- Rule: with `O_DSYNC` and `littlesync` no commit is lost. With `nosync`, commits may be lost, but after a process kill nothing is.
- Now: `commits_with_each_flush_method`; `flush_method_controls_log_fsyncs` counts the fsyncs.

### J4. `O_DIRECT` and a file system that refuses it
- Coverage: covered | Risk: low | Tool: real threads
- What meets what: the data files are opened uncached, and buffers or lengths may not be aligned.
- Rule: the engine works or falls back, and it still syncs metadata after an extension.
- Now: the tests in `os/os0direct_tests.rs`. `an_engine_with_o_direct` goes through a crash with a table larger than the pool, and `compressed_pages_of_all_sizes` writes neighbouring pages while the file grows, on a disk with blocks of 512 and of 4096 bytes. `a_refusal_is_said_once` and `einval_is_repeated_once` have the refusals. `o_direct_opens_data_files_uncached` counts the fsyncs of a checkpoint; an extension is synced with every flush method.

# Suspected real bugs

They are ordered by how much I think they matter. "Sure" refers to the code path. How often it would happen is stated separately.

**1. A cancelled flush can bring back an old page (C4, C5).** I'm fairly sure. **Fixed** (#353): each batch runs in a task that the pool owns.
1. A user's operation flushes pages in `free_check` or in eviction, in its own task. Page P is copied at version 1 and its home write goes to the blocking pool.
2. The application drops the operation, for example with `tokio::time::timeout`. `StagedGuard::drop` (flush.rs:195) clears `F_BEING_WRITTEN` and the doublewrite block is released, but `run_blocking` (os/os0io.rs:179) lets the write continue.
3. Another task changes P to version 2. A second batch writes and syncs it and marks it clean.
4. The first write now runs and puts version 1 over it. If P is evicted and read again, the change is gone, even without a crash. After a checkpoint, recovery can't repair it.

The window is narrow, because a blocking write must stay behind a whole second batch. A second form is likelier: the doublewrite block is reused while the old home write still runs, and a power failure then tears P with no copy left.

**2. The mode without a log accepts damaged databases (H1, H3, G2).** **Fixed** (#366), see H1 and H3. What follows is the old behavior. A fourth form was the switch in the other direction: after a crash with the log on, a start without it threw the log away. There were three more:
- *Crash:* start, clean shutdown, start again, work, kill the process. Page 0 still has the LSN stamped by the clean shutdown, and nothing marks the database as in use. The next start sees `min == max >= 1000` (srv0start.rs:206-219) and opens a mix of old and new pages without a word. The error message there shows that this was meant to be refused.
- *Failed shutdown:* the flush at shutdown fails, `shutdown` notes the error, and it stamps the files with `s.current()` anyway. The next start accepts them.
- *Switching:* clean shutdown without the log, then start with it. The log goes on at an LSN below that of the pages. After a crash, recovery skips the new records and commits are lost. `srv.md` forbade this switch, but nothing checked it.

**3. Recovery doesn't make the log it used durable (E4).** Fixed. Once Sim killed the process, two of 3,000 seeds lost data, one of them with `flush_log_at_trx_commit` 1. The rule about pages and their log finds it in 4 of 100 seeds.
1. The process is killed. The end of the log is in the page cache only, in `ib_logfile1`, for instance with mode 2.
2. Recovery reads it, applies it, and writes and syncs the data pages. It syncs only `ib_logfile0` (log0recovery.rs:911). `LogState::recovered` says "nothing to fsync for it" (log0log.rs:334).
3. The power fails before anything syncs `ib_logfile1`. The data pages now contain changes, and undo of open transactions, for which there is no log.

The next flushing log write to the same file closes the window. If the recovered end has already crossed into file 0, that write doesn't come until the log wraps around. 1.0.6 probably has the same hole.

**4. The new log files' length isn't synced (F2).** Fixed. I'm fairly sure of the code; whether it bites depends on the file system. `srv_open_or_create_log_files` calls `set_len` without an fsync (srv0start.rs:107), and `ib_logfile1` is synced for the first time when the log reaches it. If the power fails before that and the length is lost, the start is refused with "is of different size", although commits were acknowledged. 1.0.6 writes the whole file and flushes it.

**5. The background log task ends at the first error (A12).** Fixed. I'm very sure. Every step in log0log.rs:1219-1223 uses `?`. If one fsync of a data file fails, the task is gone, and the error is reported only at shutdown. With modes 0 and 2, commits are then no longer flushed each second, and there are no periodic checkpoints.

**6. An fsync error goes to the wrong caller (A9, C11).** Fixed. I'm fairly sure; it relies on Linux reporting a write-back error once per open file.
- *Log:* commit writes to `ib_logfile0`; the checkpointer's fsync of the same handle gets the error, and that one isn't sticky; the log writer's fsync then returns Ok, and the lost commit is acknowledged.
- *Data:* batches A and B have written to one file; A's fsync gets the error; B's succeeds and marks B's pages clean, though they may be lost. The next checkpoint passes them.

**7. Changes without log can reach the disk (J1, J2).** **Fixed:** before the latches of such pages are released, the engine stops (`MtrEnv::stop`): nothing is written to a data file any more, and no mini-transaction gets a page or commits a change. The next start recovers from the log. The same happens after an error in the middle of a change (trees X2). What follows is the old behavior. I'm fairly sure. When the append fails, `commit_log` (mtr0mtr.rs:1151-1164) releases pages that still hold the changes; the comment there says "They must not be flushed". If such a page was already dirty with an older LSN that is flushed, `write_to` returns Ok before it looks at `failed` (log0log.rs:891), and the page is written. After a restart half a mini-transaction is on disk. The same happens in a release build when an operation is dropped after its mtr changed a page.

**8. RENAME against page flushing (I4).** I'm moderately sure; I didn't find anything that stops the flusher, but I didn't read every caller.
1. `rename_tablespace` flushes the space. A batch then writes a page to it.
2. Rename takes the handle out of the node (fil0fil.rs:1141). The batch calls `Fil::flush`, which skips nodes without a handle (815-817) and returns Ok, so the page becomes clean without an fsync.
3. The checkpoint's sync skips the node for the same reason until someone opens the file again. A power failure after that checkpoint loses the page.

Confirmed and fixed: a rename and the I/O of the space now wait for each other (*tables* B24).

In another order, the batch finds the old space object without nodes, fails with "outside the tablespace bounds", and that error can end the background task (bug 5).

**9. A crash during TRUNCATE (I2, I8).** **Fixed** (#366): the old table is only freed after the commit. What follows is the old behavior. I'm fairly sure; 1.0.6 probably behaves the same way. `truncate_table` deletes the old file and creates a new one before the commit (dict0ddl.rs:451), and it sets the table id but doesn't mark a dictionary operation (448). After a crash the rollback leaves `SYS_TABLES` pointing at the deleted space. The table can't be opened, and the new file stays and blocks the name.

**10. A refused start creates a log file (F3).** **Fixed** (#366): the start looks for all files before it creates one. What follows is the old behavior. 1.0.6 creates an empty file, which the next start refuses because of its size. If `ib_logfile1` is missing, the start creates it (srv0start.rs:101-108) and only then refuses. The next start sees both files and recovers with an empty second file. If the end of the log was in the lost file, commits vanish without an error. I haven't traced what recovery does in every such case.

**11. Known already:** the ignored `bug_*` tests in Sim. They're entered above as `known bug`. Six of the seven that this list began with are fixed (A7, B7, C9, D1, E2, I5).

**12. A second or cancelled shutdown reports success (G3).** **Fixed** (#338, #366): a second shutdown waits for the first, and a dropped one goes on in a task. What follows is the old behavior. I'm very sure of the wrong Ok. The flag is set first (srv0engine.rs:1108), so a second caller gets Ok while the first is still flushing, and also after the first was dropped halfway. With the log on, recovery repairs it. Without the log, data is lost.

**13. The log margin allows for about ten tasks (B6).** **Fixed** (#366), see B6. What follows is the old behavior. 1.0.6 has the same constant. `log_calc_max_ages` (log0log.rs:127) reserves space for 10 threads. Each task passes `free_check` and then appends, so many more tasks with a small log can overwrite log that the checkpoint still needs. Only an error line is written. A crash at that moment can't be recovered.

**14. The doublewrite buffer turned off (C10).** **Fixed** (#366): a copy older than the last checkpoint is ignored, so the start is refused if the log has changes for the torn page. A copy that is needed is always newer, because no checkpoint passes a page before it is durable at home. What follows is the old behavior, which 1.0.6 has too. Run with it, then without it, and a power failure tears a page. `restore_pages` finds an intact copy from the earlier run and restores it, although it's older than the checkpoint. The page is silently out of date instead of being reported as corrupt.

**15. Recovery of a compressed table (E12).** **Fixed:** the start reads the size of the pages from the header of each file. What follows is the old behavior. I'm very sure of the code, but it can't be reached with tables created here, because creating them returns `DB_UNSUPPORTED`. Startup uses `FilePageStore`, whose `zip_size` is the default 0 (log0store.rs:56) and which looks for page N at N * 16 KiB. For a database from 1.0.6 with a compressed table and unapplied log, recovery reads the wrong place and fails with corruption, or it writes a 16 KiB page over its neighbours.

**16. The size of the system tablespace is read before recovery (E13).** **It can't happen** since D1 is fixed: `Fil::extend_space_to_desired_size` syncs the longer file before its new size is logged (`extended_file_is_fsynced`), and the system tablespace grows by whole megabytes. So a page in the log is never behind the end that the start has read. What follows is the first suspicion. `open_or_create_data_files` reads the size (srv0engine.rs:420-449), and recovery can then make the file longer. The engine registers the old, rounded size, so valid pages may be "outside the tablespace bounds".

# What I didn't look at

**Not opened:** `mtr/mtr0types.rs`, `fil/fil0types.rs`, `buf/buf0zip.rs`, `buf/buf0checksum.rs`, and in `buf/pool` the files `core.rs`, `word.rs`, `park.rs`, `guard.rs`, `array.rs`, `hash.rs`, `lru.rs`, `rea.rs`, `buddy.rs` and `vm*.rs`. The latches and the page table of the pool are therefore not in this list. I also didn't compare with the C source of 1.0.6; where I say that it "probably" does the same, that is from the comments and from memory.

**Read only in part:** `mtr/mtr0mtr.rs`, `buf/pool/backend.rs`, `log/log0apply.rs`, `log/log0block.rs`, `log/log0types.rs`, `dict/dict0adapt.rs`, `dict/dict0ddl.rs`, `dict/dict0crea.rs`, `srv/srv0conf.rs`, `srv/srv0dict.rs`, `trx/trx0trx.rs`, `trx/trx0sys.rs`, `fsp/fsp0io.rs`, `api/api0eng.rs`, `api/api0trx.rs`, `book/reference/architecture/srv.md` and `mtr-log.md`.

**Tests:** I read the bodies of the tests named as evidence. I read `harness/tests/engine_crash.rs`, `engine_durability.rs`, `src/tests/test0crash.rs`, `test0fsync.rs`, `buf/pool/tests/conformance.rs`, `fil0fil_tests.rs`, `api0_tests.rs`, `buf/pool/tests/preflush_tests.rs`, `harness/tests/engine_open_files.rs` and `recovery_oracle.rs` in part. I didn't open `harness/tests/redo_oracle.rs`, and for the remaining tests I know only the names, so a scenario marked `none` could be touched by one of them.

**Subjects left out:** the insert buffer, purge and undo across a crash, XA prepare across a crash, the C ABI, and behaviour on macOS and Windows.
