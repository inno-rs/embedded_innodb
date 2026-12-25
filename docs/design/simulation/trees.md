# Scenarios: trees, buffer pool, space, insert buffer

Paths are relative to `src` unless they say otherwise. `pool/` stands for `buf/pool/`.

**How to read the tables.** Coverage is `covered` (a test really produces the situation and would notice a mistake), `by luck` (a test can hit it but neither forces nor steers it, or hits it without checking the rule), `known bug` (an ignored test shows the engine failing), or `none`. "Sim" is the simulated machine in `the branch `turmoil-tests`` (`tests/test0sim_engine.rs`), which is not merged. Where only Sim reaches a scenario, I call that `by luck`. "Sim+events" means the simulated disk with chosen events (#332). An `X` number refers to the section on suspected bugs at the end. Everything here comes from reading. I ran no test and reproduced nothing.

**What Shuttle needs here.** The pool, its page latches and the index latches use `ut0sync`, which switches them to Shuttle's types:

- **P1, pool:** done for `HashPool`. `ArrayPool` and `VmPool` keep their atomics in memory of their own, which Shuttle's types can't do. The disk is in `tests/test0shuttle_disk.rs`.
- **P2, mtr and tree:** done, see `btr/btr0shuttle_tests.rs`. `MemBtr` has no waiting latches, so it only builds the tree before a test.
- **P3, ibuf:** done, see `ibuf/ibuf0shuttle_tests.rs`. Only `IBUF_BITMAP_MUTEX` in `ibuf/ibuf0bitmap.rs` and the waits of `drop_space` and of the background task still use Tokio's types.
- **P4, failing I/O:** an `IoBackend` that can fail, delay or hold one chosen operation. The pool tests can only delay reads. No test in this area injects a write, fsync or `set_len` error.

## A. Page latch and parking lot

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| A1 | **Release against parking.** A releaser CASes the word (`pool/core.rs:579`) while a waiter sets `W` and queues (`pool/park.rs:220`). | No waiter stays parked while the word is free; the waiter bits are clear when the queue is empty. | covered: loom `x_x_no_lost_wakeup_no_double_x`, `s_x_s_writer_priority_handoff` (all orders with 3 preemptions) | loom | medium |
| A2 | **A notified waiter is dropped.** `Drop` of the latch future (`park.rs:322`) meets the wake-up of `park.rs:154`. | The notification goes to the next waiter. | covered: loom `cancelled_waiter_hands_over`; `cancel_notified_waiter_passes_notification_on` | loom | medium |
| A3 | **The dropped waiter was the only X waiter**, with S requests parked behind `XW`. The loom test has X waiters only. | S waiters are granted after the X waiter leaves. | covered: `pool::shuttle_tests::latches` (readers and writers that give up). The planted mistake doesn't wake the others | loom (add an S waiter) | medium |
| A4 | **Eviction against parking.** `evict_word_at` (`core.rs:603`) calls `unpark_all` while a waiter is between its look at the word and its queue entry. | The waiter gets `Evicted` or never parks. | covered: `pool::shuttle_tests::latches` (evictions at any moment). The planted mistake is an eviction that wakes nobody | loom | medium |
| A5 | **The word is claimed again between wake-up and poll.** The frame is evicted and reused (`EVICTED` to `X`) before the woken waiter runs. | The waiter notices, by page id, and looks the page up again; it does not wait for the new page. | covered: `a_waiter_leaves_a_page_that_is_gone`, in every pool. See X7 | loom or Shuttle (P1) | medium |
| A6 | **S twice in one task with an X waiter between.** `Mtr::get_s` (`mtr/mtr0mtr.rs:779`) avoids it through the memo, but `nested()` mtrs (`mtr0mtr.rs:708`) and the insert buffer's own mtrs have another memo. | No page is latched again by a nested mtr of the same task. | by luck: `recursive_s_is_a_debug_error` tests the assertion itself. The assertion only runs in debug builds, on whatever paths the other tests take | Shuttle (P1, P2); debug assertion | medium |
| A7 | **A stream of X requests against S.** `XW` blocks new readers, and the oldest X waiter goes first (`park.rs:69`). | Every request is granted after finitely many releases; S is not starved for ever by X. | by luck: `writer_priority_blocks_new_readers`, `s_waiters_queued_before_x_are_granted` show one round | loom for safety, real threads for fairness | medium |
| A8 | **Two waiters in one bucket with different words** (few buckets). Clearing `W` looks at the key only (`park.rs:53`). | A wake-up for one word neither clears the bits nor takes the notification of another. | covered: `pool::shuttle_tests::latches` (two words, one bucket). The planted mistake looks at the first waiter, whatever its word is | loom (two words, one bucket) | medium |

## B. Loading a page

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| B1 | **Many misses on one page.** `miss` (`pool/backend.rs:625`) publishes in X before the read. | Exactly one read; everybody sees its bytes. | covered: `concurrent_misses_read_once` (32 tasks, 20 ms read, counts the reads) | real threads | high |
| B2 | **A read fails and several tasks wait.** `Undo::drop` in `read_in` (`backend.rs:882`) discards; the waiters loop in `latch_resident` (`:586`). | Every waiter gets the error or reads itself; none sees the frame; the page isn't resident. | covered: `concurrent_waiters_on_failed_read` (checksum error, reads held 10 ms). The variant in which the frame gets another page at once is A5 | real threads; P4 for `EIO` | high |
| B3 | **The first read fails and the second succeeds** (an I/O error that passes) while waiters race for the retry. | One of them reads again, and all others get the good page. | none | Shuttle (P1) or P4 | medium |
| B4 | **The requester is cancelled during the read** (`backend.rs:648`). | The read ends, the latch is free, the page is resident and right. | covered: `cancelled_miss_completes_in_background` | real threads | medium |
| B5 | **The reading task is dropped** because its runtime shuts down, in the middle of `read_raw`. | `RawIoFuture::drop` waits, then the page is discarded; `in_flight` returns to 0; the page is never seen. | by luck: `dropped_raw_read_never_touches_memory_afterwards` covers `Fil` only, not `Undo` | real threads (drop a runtime) | medium |
| B6 | **Two publishers.** Both have a frame; one loses the insert in `publish` (`hash.rs:190`, `array.rs:353`, `vm.rs:269`). | The loser returns the frame and its buddy block, and waits for the winner. | by luck: `stress_counters_survive_eviction` | Shuttle (P1) | medium |
| B7 | **`create` meets a read of the same page.** `create_page` (`backend.rs:745`) latches a page that is being read, or loses the race and goes on. The other task then gets an initialized page although it asked for the old one. | After `create` returns, nobody sees bytes read from disk; the frame has the right image size. | covered: `pool::shuttle_tests::a_created_page_is_not_read`. The planted mistake keeps the old bytes. Compressed pages aren't covered | Shuttle (P1) | high |
| B8 | **Prefetch meets a miss** (`start_reads`, `backend.rs:794`), also when no frame is free. | One read; a prefetch that can't get a frame gives up without leaking one. | by luck: `prefetch_reads_in_background` has no competitor | Shuttle (P1) | low |
| B9 | **`IfInPool` meets a read that fails** (`backend.rs:538`). | It returns `None`, not an error or a hang. | by luck: `random_cancellation_leaves_pool_consistent` has no failing reads | Shuttle (P1) | low |
| B10 | **The read hook runs with the page in X** (`backend.rs:933`) and needs further pages for the merge, while all frames are latched or being read with X themselves. | Every page that is read gets its buffered entries before anybody sees it. | covered: `a_merge_without_a_free_frame`, `a_failed_read_hook_hides_the_page` in all pools. The read fails with `DB_OUT_OF_MEMORY`, and the page leaves the pool | real threads with a small pool; P1, P3 | high |
| B11 | **A panic in the read hook.** `armed` is false by then, so `in_flight` (`backend.rs:951`) is never decremented. | Shutdown and `wait_io_idle` end. | none. See X11 | unit test with a hook that panics | medium |
| B12 | **VM pool: a page is evicted while a reader has its address.** The descriptor is found through the word (`vm.rs:256`), then the latch is taken on a page whose memory was released with `madvise`. | After the latch, `holds` (`backend.rs:558`) is checked before any byte is read. | by luck: `vm_concurrent_counters_tiny_pool`, `release_drops_resident_memory` | Shuttle (P1) | high |

## C. Eviction and free frames

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| C1 | **HashPool: fix against evict.** `lookup` pins under the shard read lock (`hash.rs:180`); `try_evict` checks the pin under the write lock (`hash.rs:117-165`). | A pinned page isn't evicted. | covered: `pool::shuttle_tests::a_pinned_page_stays`. The planted mistake evicts without a look at the pin | loom or Shuttle (P1) | high |
| C2 | **ArrayPool: fix against evict without a lock.** The evictor sets `LEAVING`, a fence, and reads the pin; the reader pins, a fence, and reads the entry again (`array.rs:252-283`, `:320`). Only the comment argues that this is right. | Never both "evicted" and "pinned with a found entry". | covered: `loom_tests::a_page_is_pinned_or_evicted`. It fails if one of the two fences is missing | **loom**: small, and Shuttle can't see weak memory orders | high |
| C3 | **The evictor stops between `LEAVING` and its decision** (preempted), while readers spin in `lookup_to_wait` (`array.rs:336`, no yield). | Readers proceed; on a single-threaded runtime nobody spins for ever (there is no await between the two). | none | loom / review | low |
| C4 | **VM pool: the rebind check.** `try_lock` on a descriptor (`core.rs:369`) whose word belongs to another page by then. | The latch is taken on the page the descriptor has now, or not at all. | by luck: `vm_concurrent_counters_tiny_pool` | loom or Shuttle (P1) | high |
| C5 | **A victim is used between choice and eviction** (`evict_round`, `backend.rs:990`). Clean victims are looked at again (`still_victim`), dirty ones are not. | It may be evicted, but never while latched, pinned or changed again. | by luck: `stress_counters_survive_eviction` checks the contents | Shuttle (P1) | high |
| C6 | **A dirty victim is written, and changed again before `evict`** (`backend.rs:1003`). | `oldest != 0` keeps it. | covered: `pool::shuttle_tests::evicted_pages_come_back` (three frames, five pages). The planted mistake evicts without looking again | Shuttle (P1) | high |
| C7 | **Policy lists against removal.** `accessed` (make young) after the latch, `remove` of the same frame, `insert` of the next page (`evict.rs:167-198`, `:265-298`); clock: count of old pages; `read_ahead` mark after the latch is gone (`backend.rs:949`). | Each resident page is on the list once; `n_old` is the number of flags. | by luck: `debug_check_quiescent` after the stress tests | Shuttle (P1) | low |
| C8 | **A missed free notification.** Between `has_victim` and the wait (`backend.rs:729-739`) a latch is released. | Somebody wakes up; the poll every 20 or 50 ms hides a miss. | covered since the fix, in all pools without a timer: `end_of_a_flush_wakes_a_waiter`, `cancelled_latch_wait_wakes_a_waiter`, `release_meets_a_new_waiter` (`VmPool` missed the release). A task slept up to 50 ms too long | exists | low |
| C9 | **Every frame is latched.** | `OutOfMemory` after `alloc_wait`; afterwards the pool works. | covered: `exhaustion_times_out_then_recovers` | real threads | medium |
| C10 | **Every frame is latched by tasks that each need one more** (`make_free`, `backend.rs:704`, inside a tree operation). After 10 s one gets `OutOfMemory` in the middle of its mtr. | No change is left half-done. | covered: `inserts_without_a_free_frame` and `a_rollback_without_a_free_frame`. A failed insert is undone, or the transaction can't commit | real threads with a small pool, or P1 with a tiny `alloc_wait` | high |
| C11 | **The write of a victim fails and an uninvolved reader gets the error** (`evict_round(..)?`, `backend.rs:713`). | A read of a good page doesn't fail because another page can't be written; or at least the error says so. | none | P4 | medium |
| C12 | **A victim belongs to a space whose file is gone.** `Fil::write` returns `TablespaceDeleted`, and the whole batch of up to 64 pages fails (`flush.rs:328-341`). | The other pages of the batch are written. DDL drops the pool pages before the file (`dict/dict0adapt.rs:268-279`), so this needs a page loaded or changed in between. | none | Shuttle (P1) or a unit test | medium |
| C13 | **Compressed pages: a frame for a buddy chunk and one for the page** (`alloc`, `zip_block`, `backend.rs:661-692`). Two tasks each hold a block and wait for a descriptor in a tiny pool. | One of them gets on, or both fail cleanly. | by luck: `zip_eviction_under_pressure` has one task | Shuttle (P1) | medium |
| C14 | **Cancellation while waiting for a frame.** The block of `alloc` isn't released by a guard. (The count `free_waiters` is now.) | After any cancellation, the block is back. | by luck: `random_cancellation_leaves_pool_consistent` cancels there but doesn't check it. See X10 | P1 with cancellation at each await | low |
| C15 | **The pool shrinks while tasks need frames** (`resize.rs`). Both want the descriptors that become free. | No change and no descriptor is lost, both get on, and `pages_total` changes once. | covered: `a_busy_pool_shrinks`, `random_sizes_under_load` | real threads | high |
| C16 | **A shrink is dropped or fails while a reader waits for a frame.** | The pool has its old size, and the reader gets one of the frames. | covered: `a_dropped_shrink_wakes_readers`, `one_resize_at_a_time`, `a_failed_write_stops_a_shrink` | real threads | medium |
| C17 | **A shutdown begins during a shrink**, which may be writing pages, or waiting, or not polled any more. | The shrink ends with its old size, and nothing is written after the shutdown. | covered: `a_shutdown_ends_a_shrink`, `a_shutdown_wakes_a_shrink` | real threads | high |
| C18 | **Too many pages are latched for a shrink**, and a reader finds no frame because of it. | `Busy` with the old size. The reader gets a frame back instead of `OutOfMemory`. | covered: `pages_in_use_stop_a_shrink`, `a_shrink_causes_no_error_elsewhere` | real threads | medium |

## D. Flushing, write-ahead log, doublewrite, checkpoint

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| D1 | **A page changes while its copy is written.** `complete` (`pool/flush.rs:118`) compares `newest` with the copied one. | It stays dirty with the old `oldest`; the last version reaches the disk. | covered: `pool::shuttle_tests::pages_are_written_in_order`. The planted mistake doesn't compare the LSNs | Shuttle (P1), or a disk that holds a write (P4) | high |
| D2 | **Two batches choose the same page.** `BEING_WRITTEN` (`flush.rs:228`). | One write per page at a time; an older image never lands after a newer one. | covered: `pool::shuttle_tests::pages_are_written_in_order`. The disk notices two writes at once and older images; the planted mistake ignores the flag | P1; P4 | high |
| D3 | **A batch is cancelled during a home write, and another batch writes the page again.** User tasks run batches (`make_free`, preflush, `free_check`), and dropping a write detaches it (`os/os0io.rs:178`). | No write that was issued for an older image may land after a newer one was completed; the doublewrite slot stays taken until all home writes have ended. | covered: `write_of_a_cancelled_flush_ends_late` (doublewrite block and home page) | P4 (hold the first write) | high |
| D4 | **A write is cancelled between home write and fsync, or its error ends the batch.** `StagedGuard::drop` (`flush.rs:195`). | The pages stay dirty and are written again. | none. Stays in #366 (dropped calls and failing disks) | P4 | high |
| D5 | **WAL rule.** A page is copied with LSN n, and its log isn't on disk (`flush.rs:287`). | At each data write, page LSN ≤ flushed LSN. | covered: `flush_list_order_and_wal`, `wal_rule_end_to_end`, a debug assertion in each batch; Sim finds a missing log fsync | simulated disk | high |
| D6 | **A commit notes its pages while a checkpoint reads the oldest LSN** (`mtr0mtr.rs:1137`, `log/log0log.rs:1077`, both under the log mutex). | No group before the checkpoint has a page that is neither written nor in the flush list. | covered: `pool::shuttle_tests::pages_are_written_in_order`. The planted mistake is `Plant::CheckpointTooFar` | Shuttle (P1 and the log mutex) | high |
| D7 | **Torn home write.** | Restored from the doublewrite area before redo. | covered: `row0pool_tests::crash_matrix` (`Torn`, three pools), `doublewrite_area_and_restore`, Sim | simulated disk | high |
| D8 | **Torn write of the doublewrite block itself.** | The torn copies are ignored, and the home pages are still whole. | covered: `power_failures_at_moments` (`CopiesWritten`) | Sim+events | high |
| D9 | **Two copies of a page, one in each block.** The restore took the first it found. | The newest whole copy wins, and never replaces a newer home page. | covered since the fix: `doublewrite_restore_from_trx_sys_header`, and Sim | Sim | high |
| D10 | **Both blocks are busy, and one waiter is cancelled in `select!`** (`dblwr.rs:297`). | The mutex that was granted at that moment is released. | covered: `pool::shuttle_tests::a_cancelled_batch_leaves_no_block_locked`. The planted mistake waits for one block only | Shuttle (P1) | medium |
| D11 | **Crash between doublewrite fsync, home writes and home fsync.** | Every page is whole after the restore, and the checkpoint isn't newer than any lost page. | covered: `power_failures_at_moments` (`CopiesSynced`, `PagesWritten`, `PagesSynced`), and `finds_a_missing_fsync_of_the_doublewrite_buffer` | Sim+events | high |
| D12 | **fsync fails for one of two batches on the same file** (`Fil::flush`, `fil/fil0fil.rs:803`). The kernel reports a failed write-back once per open file, so the other batch gets "ok". | After a failed fsync no page of that file may be marked clean until it was written again. | none. See **X5**. Stays in #366 (failing disks) | P4 with the semantics of Linux | high |
| D13 | **A home write fails with `ENOSPC`.** Files are extended with `set_len` (`fil0fil.rs:1018`), so they are sparse, and a full disk only shows up here, long after the commit. 1.0.6 writes zeros. | The page stays dirty, the checkpoint stands still, and the log isn't overwritten before the space is there again. | none. Stays in #366 (failing disks) | P4 | high |
| D14 | **Pages stay dirty for ever** (errors, or latched in X), and work goes on. Above the log capacity, `close` only prints an error (`log0log.rs:445`). | The log from the checkpoint on is never overwritten; writers wait or fail instead. | known bug for a page that stays latched: `bug_a_value_larger_than_the_log`. Pages that stay dirty because of I/O errors have no test. In all other work the rule `needed_log_stays` checks every write of the log in the simulation. See **X6** | Sim+events; P4 | high |
| D15 | **The margin loop with pages that can't be written.** `Preflush::flush_list` always says `true` (`preflush.rs:39`), and `checkpoint_margin` (`log0log.rs:1004`) goes round again. `preflush` (`backend.rs:1135`) sleeps 1 ms per round, so this is slow and not a busy loop. | The loop ends once the page is released; it doesn't wait for a page that its own task holds. | none | Shuttle (P1) or real threads | medium |
| D16 | **Several tasks need a checkpoint** (`log0log.rs:1085`). | One of them makes it. | covered since the fix: `concurrent_checkpoints` in Sim | Sim | medium |
| D17 | **`flush_list_up_to` meets a first batch that is all latched** (`backend.rs:315`) and gives up, although later pages could be written. | Progress whenever some page can be written; `flush_all` doesn't end in an error as long as holders let go. | none | unit test | low |
| D18 | **An error ends the background log task for good** (`?` in `LogBackgroundTask`, `log0log.rs:1219-1224`). After one failed page write nobody flushes the log each second or makes checkpoints. | A passing error is retried, or the engine says that it is broken. | none | P4 | medium |
| D19 | **Redo is applied through a pool that has the page** (`PoolPageStore::write_page`, `store.rs:220`), or recovery itself crashes. | Pool and disk agree; a second recovery gives the same result. | covered: `log_margins_flush_...` for the resident page; `power_failures` crashes in recovery, compares the contents afterwards, and fails if no run crashed there | Sim | high |
| D20 | **The image written is of a page X-latched again right after the copy** (S is dropped before the write). | The staging copy is used, never the frame. | by luck: `redirty_during_write_stays_dirty`; the code never reads the frame after the copy | P1; P4 | medium |

## E. Dropping spaces, growing them, shutting down

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| E1 | **`drop_space` meets a page being written** (`backend.rs:1184`): it sleeps with X held until the flag is gone. | No write to the file after `drop_space` returns. | covered: `cancelled_drop_space_keeps_no_latch` (it now waits without X) | Shuttle (P1); see also X1 | high |
| E2 | **The task that drops a space is cancelled in that sleep.** `Place` isn't a guard. | X is released. | covered: `cancelled_drop_space_keeps_no_latch` | cancellation at each await | medium |
| E3 | **A page is loaded during the drop** by a prefetch, a merge or a late reader. `start_delete` (`fil0fil.rs:383`) forbids reads that start later, not those that run. | After the drop no page of the space is resident; the segments are reused only then. | covered: `pool::shuttle_tests::a_tablespace_is_dropped_during_flushes`, for `HashPool`. The planted mistake leaves out `start_delete` | Shuttle (P1) | high |
| E4 | **Recycled memory meets a stale user.** Segments of a dropped space go to another one, and a waiter or a late `publish` still has the old word or entry (`array.rs:186`, `vm_space.rs:503`). | A recycled entry is absent; the old user finds that the page isn't his. | none: the reuse tests have no other task | loom or Shuttle (P1) | high |
| E5 | **Two tasks grow the same space** (`ensure`, `array.rs:155`, `vm_space.rs:425`) while readers look pages up. | A reader sees no segment or a complete one; nothing is allocated twice. | none | loom | medium |
| E6 | **No address space left during an extension** (`space_extended` after the file has grown, `fsp/fsp0io.rs:631`). The mtr fails, but `Fil` has the new size. | The header isn't changed, and the next try works. | by luck: `reservation_exhaustion_is_out_of_file_space` tests the pool alone | unit test | medium |
| E7 | **The space is dropped while a cursor has a stored position, or is reused by a new table.** | Restoring gives an error or searches again; never a row of the other table. | none | Shuttle (P2) | medium |
| E8 | **Shutdown meets reads, the flusher and guards that are still out** (`backend.rs:1288`, `:284`). | It waits for reads and the flusher, and doesn't lose a dirty page. | by luck: `pool_drop_with_owned_guard_outstanding`, `background_flusher_keeps_free_frames` | Shuttle (P1) | medium |
| E9 | **A panic in `flusher_round`** leaves `flusher_busy` set (`backend.rs:977`). | Shutdown ends. | none. See X11 | unit test | medium |
| E10 | **Shutdown's `flush_all` meets a latch held for more than `alloc_wait`** (`backend.rs:334`). | An error is reported, and recovery repairs the rest. | none | unit test | low |

## F. Mini-transactions

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| F1 | **A mini-transaction that only holds latches is cancelled.** | All latches are released. | covered: `cancelled_mtr_releases_everything` | real threads | medium |
| F2 | **An error or a cancellation after the first change.** After an error most callers commit what is there (`row0ins.rs:290`); after a cancellation `Drop for Mtr` (`mtr0mtr.rs:1191`) only writes a message in release builds. | Either no change stays in the frames, or the engine stops. | none: `dropping_modified_mtr_is_a_debug_error` only tests the assertion. See **X2**. Stays in #366 (dropped calls and failing disks) | P4 and cancellation; compare pool, disk and redo | high |
| F3 | **The commit is cancelled while it waits for a full log buffer** (`append_with`, `log0log.rs:845`). | The group is appended with all its pages noted, or the engine stops. | none. See **X2**. Stays in #366 (dropped calls) | Shuttle (P1 and the log), or P4 with a slow log | high |
| F4 | **The commit gets a log error** (`mtr0mtr.rs:1148`). The latches are released, and the frames have changes that no log covers. | No page with such a change is ever written. This relies on the log's sticky `failed` flag. | none. Stays in #366 (failing disks) | P4 | high |
| F5 | **Kill or power failure between two groups.** | Recovery applies whole groups only. | covered: engine_crash; `row0pool_tests` `Lost`; Sim | Sim | high |
| F6 | **A nested mtr commits before its outer one, and the crash comes between.** Free bits (`btr/btr0io.rs:441`), the ibuf bitmap (`ibuf0ibuf.rs:637`), the undo page. | Whatever the nested one says must be safe without the outer one: free bits are too low, never too high. | covered for the free bits and the bit for buffered entries: `a_crash_in_a_split_or_a_merge` lets the engine die after every 41st mini-transaction of inserts, deletes and purge, and compares the bits with the space of each leaf after recovery; `a_crash_in_the_insert_buffer` lets the engine die after each mini-transaction of the last buffered inserts and of all merges. The undo page is not tested | Sim+events (crash between the two groups) | high |
| F7 | **`commit_to_savepoint` and somebody who waits for a page of the group** (`mtr0mtr.rs:1087`). | The older latches are kept and the page notes are right. | covered: `commit_to_savepoint_keeps_the_older_latches`, blob tests | — | high |
| F8 | **The index latch: a nested mtr asks for it again**, with a writer waiting. Tokio's lock is fair, so the second S waits for ever. | No task asks for the latch of an index twice through two mtrs. | by luck: `key_update_after_a_lock_wait_does_not_block_the_tree`, `implicit_lock_check_releases_the_clustered_leaf` force two such paths | Shuttle (P2), or a debug assertion per task | medium |

## G. Searches, scans, saved positions

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| G1 | **Descent under index S against a split or merge under index X** (`btr0cur.rs:478`; the index latch is released at the leaf, `:556`). | A search finds each row that is there all the time. | covered: `searches_and_scans_meet_unfinished_splits` and `scans_meet_splits_and_merges` (Shuttle) check every search. The planted mistake is a search that ignores the high key | Shuttle (P2) with a model of the rows | high |
| G2 | **A forward scan steps to the next page while that page or its own is merged** (`move_to_next_page`; the scan has no index latch). | Rows in order, none missing or twice. The scan must have the next page latched before it lets go of its own. | covered: `btr0shuttle_tests::scans_meet_splits_and_merges`. The planted mistake releases the page before it has the next one. `scans_meet_splits_and_merges` of the engine does it in all pools | Shuttle (P2) | high |
| G3 | **A forward scan (left before right) against a split (left, page, right)** (`btr0cur.rs:297-340`). | No circle. | covered: `btr0shuttle_tests::scans_meet_splits_and_merges`. The planted mistake keeps the page while it latches the left one, and Shuttle finds the deadlock | Shuttle (P2) | medium |
| G4 | **A backward scan gives up its latch between two pages** (`move_backward_from_page`), and the left page is split, merged, or gets rows. | Each row that is there all the time appears once, in order. | covered between two steps: `each_step_matches_the_model` compares each step with a set, `a_split_to_the_left_raises_the_limit`. While others work: `scans_meet_splits_and_merges`, `backward_locking_scans_meet_changes` (all pools), and `btr0shuttle_tests::scans_meet_splits_and_merges` with a planted mistake that skips new rows | exists; Shuttle (P2) | high |
| G5 | **The left sibling is read under S, released, and latched** (`left_sibling`, `btr0cur.rs:358`). The index latch must forbid a change in between. | The check `left.next == page` never fails. | by luck: the multi-task tests | Shuttle (P2) | medium |
| G6 | **A position is restored after its page left the pool and came back in another frame** (`btr0pcur.rs:583`). The clock belongs to the frame. | "Optimistic" only if it is the same frame and the same stay in the pool. | covered: `a_position_in_another_frame_is_searched_again`, in every pool. See **X3** | unit test on a real pool, then P2 | high |
| G7 | **A position is restored on a page that was freed or belongs to another tree now** (`restore_position` in `btr0pcur.rs`). | The clock differs, and the search starts at the root. Nobody waits for the page: purge holds a leaf of another index meanwhile. | covered since the fix: `a_restored_cursor_does_not_wait_for_its_old_page`, `a_stored_position_outlives_its_page`, and `a_stored_position_meets_a_page_of_another_index` (Shuttle) | unit test on a real pool, Shuttle | high |
| G8 | **A position is restored after its record was deleted, purged or moved by a split.** | `false`, and the cursor is where the definition says. | covered: `store_and_restore`, `store_on_infimum_and_supremum` (sequential, which is enough for this rule) | — | high |
| G9 | **An optimistic change fails, the latches are released, and the pessimistic try searches again** (`row/row0updn.rs:280`, `row0ins.rs`, `row0purge.rs`). Somebody else changes or removes the record meanwhile. | The second try works on the record it means, or notices that it is gone. For the clustered index the row lock forbids it; for a secondary index and for purge nothing does. | covered: `row0shuttle_tests::purge_meets_a_value_that_comes_back` (Shuttle). The planted mistake is a second try that doesn't look again whether the entry is needed. The second tries of updates and inserts are run by the other tests there | Shuttle (P2) | high |
| G10 | **Record locks move while the mtr is not committed** (`lock_move_copied`, `btr0btr.rs:796`; split, merge, `lock_store_on_infimum`, `btr0cur.rs:1670`), and then it fails. | Locks and records match after each error; no lock stays on an infimum. | none: `splits_move_record_locks` and `merges_keep_record_locks` have no error. Stays in #366 (failing disks) | P4; part of X2 | high |
| G11 | **A waiter for a record lock while its record is moved by a split or merge.** | It wakes up for the right record, and searches again. | covered: `row0shuttle_tests::record_locks_meet_splits_and_merges`, in both page formats (Shuttle). The planted mistake loses the requests that wait | Shuttle (P2; the lock table is ready) | high |

## H. Splits, merges, root

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| H1 | **The index latch is released before the records are moved** (`btr0btr.rs:1369`), because the insert will fit. It assumes that the loop doesn't come round again. | After the release no page of the tree above the leaf is latched or changed. | by luck: the multi-task tests; no test checks the order | Shuttle (P2), debug assertion | medium |
| H2 | **The root is raised while others wait for the root's latch** (`btr_root_raise_and_insert`, `btr0btr.rs:871`). | Waiters read the level again and go on down. | covered: `inserts_meet_a_root_that_is_raised` (Shuttle), for the prefix format. It failed before the search looked at the level again | Shuttle (P2) | high |
| H3 | **A page is lifted into the root, or the last page of a level goes** (`btr0btr.rs:1725`, `:1982`), with a scan on it. | The scan waits or searches again. | covered: `scans_meet_a_tree_that_becomes_lower`, and with record locks `record_locks_meet_a_tree_that_becomes_lower` (both leaf formats). The planted mistakes are a search that holds nothing on its way down, and a lift that opens the gap at the end. The leaf is always lifted there: the last page of a level doesn't become empty | Shuttle (P2) | high |
| H4 | **A split fails half way:** no page (`btr_page_alloc`), I/O error, no frame, cancelled. The new page is linked in, and the father has a pointer, before the records move (`btr0btr.rs:1160`, `:1362-1400`). | The tree is as before, or the engine stops. | none. See **X2**. Stays in #366 (failing disks) | P4: fail the nth I/O or allocation, then `btr_validate_index` | high |
| H5 | **The space runs out after the undo record was written** (`btr0cur.rs:1041-1060`). | `OutOfFileSpace`, and the rollback finds nothing to undo in the tree. | by luck: `out_of_space_returns_fil_null` is fsp only | real file with a maximum size | medium |
| H6 | **The reservation isn't released** when the operation is cancelled between `btr0cur.rs:1050` and `:1088` (also `:1398`, `:1884`, `trx/trx0undo.rs:1184`, `:1227`). | After any end of the operation `n_reserved_extents` is 0. | covered: `statement_dropped_in_a_mini_transaction` splits a page and checks the reservation | cancellation at each await | medium |
| H7 | **`btr_compress` fails after the records were copied** to the neighbour (`btr0btr.rs:1870-1960`). | No row twice. | none. Part of X2. Stays in #366 (failing disks) | P4 | high |
| H8 | **Crash between the mtrs that free a tree** (`btr_free_but_not_root`, `btr0btr.rs:629`, then `btr_free_root`). | A second drop goes on where the first stopped; no page is lost or freed twice. | by luck: engine_crash drops tables with random kills; Sim; `crash_after_drop_deleted_the_file` crashes after the last step | Sim+events | medium |
| H9 | **`btr_create_index` gets the first segment and not the second** (`btr0btr.rs:597`). | No page or inode leaks (1.0.6 leaks). | none | unit test | low |
| H10 | **Purge or rollback merges pages while a cursor of a client is parked between two fetches.** | The client's next fetch is right. | covered: `row0shuttle_tests::record_locks_meet_splits_and_merges` (Shuttle), for locking reads and rollbacks. The planted mistake is a cursor that goes on at its old place | Shuttle (P2) | high |
| H11 | **The only leaf goes up, and its father isn't the root** (`btr_lift_page_up`). The leaf took the place of its father, whose page belongs to the segment of the upper levels, and freeing it later was `Corruption`. Now the father goes up first. Without compression a father with one child is always merged or lifted at once, so no way there through the API is known. | Each page belongs to the segment of its level. | covered: `the_only_leaf_of_a_high_tree_is_lifted` | exists | low |

## I. Large values

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| I1 | **Crash while a value is written, page by page** (`btr0blob.rs:428`). | Rollback frees each page once, and the row and page counts are as before. | covered: `a_crash_in_a_large_value_is_undone` (four formats, and it requires that at least 2 of 5 crashes hit the value) | Sim | high |
| I2 | **Crash while a rollback frees a value** (`btr0blob.rs:796`). | As I1. | covered: the same test, `UndoInsert` and `UndoUpdate` | Sim | high |
| I3 | **Crash while purge frees a value.** | As I1: purge starts again at the reference. | covered: `a_crash_in_large_values` | the same test with a fifth case | high |
| I4 | **Crash between the row and the first page of its value.** They are two mtrs (`row0ins.rs:285-320`, `row0updn.rs:294-312`). | The reference is all zero, and recovery's rollback accepts that. | covered: `a_crash_in_large_values` | Sim+events | high |
| I5 | **The first page can't be written: disk full, error, cancelled, no crash.** The reference is all zero. | The statement fails, and its rollback succeeds. | covered for a full tablespace: `a_value_that_does_not_fit_is_undone`. See **X8** | real file with a maximum size | high |
| I6 | **It fails in the middle of a value** (`OutOfFileSpace` after k pages). | Rollback frees the k pages. | covered: the same test, with longer values | the same | high |
| I7 | **A reader meets a value that is written or freed.** The reader has no latch on the row while it copies (`btr0blob.rs:939`). | A consistent read gets a whole value. Its read view must hold purge back. | covered: `readers_see_only_whole_values` (4 formats, real threads, values longer than the log buffer) | Shuttle (P2) for the rare orders | high |
| I8 | **READ UNCOMMITTED meets a value that is being written.** | Documented: it may get a part of it. | none that must pass: `a_dirty_read_gets_whole_values` (harness `isolation.rs:190`) is ignored | — | medium |
| I9 | **A value that is larger than the log.** The record's page stays in X for the whole chain, so no checkpoint can pass its first change, and nothing checks the margin (`btr0blob.rs:512`). | The log since the checkpoint is never overwritten, or the insert is refused. | known bug: `bug_a_value_larger_than_the_log` (a value of 5 MB with 4 MB of log). See **X6** | Sim+events | high |
| I10 | **The owner of a value changes hands when a key changes, and the change is rolled back, purged or cut off by a crash** (`btr0blob.rs:188-249`). | Each page has exactly one owner at each moment that survives a crash. | covered: `a_value_moves_to_another_key`, also for the rollback, purge and a crash at the end of the transaction. A crash between the steps stays in #366 | Sim with key changes of rows with values | high |
| I11 | **Two transactions work on the row while the value is stored in the second mtr.** The row lock must keep the second one away. | Nobody but a dirty reader sees the zero reference. | covered: `views_and_locks_meet_values_that_are_being_stored`, with inserts and updates. The planted mistake is a locking read that overlooks who has the row | Shuttle (P2) | high |

## J. Space management

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| J1 | **Two tasks allocate in one space.** Page 0 in X replaces 1.0.6's space latch (`fsp0fsp.rs:1409`). Paths that read the header must take it first. | No page or extent is given twice; `fsp_validate` passes. | covered: `tasks_allocate_pages_in_one_space`. The planted mistakes are a latch on page 0 that comes too late, and a page that isn't marked as used | Shuttle (P2) | high |
| J2 | **Latch order: page 0 against the insert buffer's mutexes and its root** (`ibuf0ibuf.rs:355`, `:428`; `fsp0fsp.rs:1421`). A segment operation in space 0 frees ibuf pages before it takes page 0, but only if this mtr doesn't have it. | No circle between page 0, `pess_mutex`, `mutex`, root and bitmap. | by luck: `free_list_grows_and_excess_is_freed` is one task | Shuttle (P3) | medium |
| J3 | **The file grows, and then the crash comes before the header's new size is logged** (`fsp0fsp.rs:1202`, `:1265`). | The size in the header is ≤ the size of the file, and the rest is used later. | by luck: Sim, engine_crash | Sim+events | medium |
| J4 | **The header's new size survives and the longer file doesn't.** | Recovery makes the file longer, or the growth is durable first. | covered since the fix: `extended_file_is_fsynced`, and Sim | Sim | high |
| J5 | **`set_len` fails** (`fil0fil.rs:1018`). An error of `file.size()` also leads to `set_len`. | `OutOfFileSpace`, nothing changed, and the file is never made shorter. | none | P4 | medium |
| J6 | **Reservations of several tasks against the free extents** (`fsp0fsp.rs:2171`, `mtr0mtr.rs:334`). | With r extents reserved no other task takes the last r. | none: `reserve_free_extents_counts_margins` is one task | Shuttle (P2) | medium |
| J7 | **Crash between the steps that free a segment** (`fseg_free_step`, `fsp0fsp.rs:2394`). | It goes on; `inode not found` is accepted, a page is never freed twice. | by luck: engine_crash, Sim | Sim+events | medium |
| J8 | **A page is freed and allocated again, with an old image on disk, buffered inserts or a reader on its way.** | The new page never shows old bytes or old buffered rows. | covered: `ibuf0shuttle_tests::pages_are_used_again_during_merges` for the entries, with the background merge as the reader; `pool::shuttle_tests::a_created_page_is_not_read` for the old bytes | Shuttle (P3); Sim | high |
| J9 | **Several fields of a list are changed and then an error comes** (`flst_remove` and `flst_add` on several pages, `fsp0fsp.rs:1525-1543`). | As F2. | none. Part of X2. Stays in #366 (failing disks) | P4 | high |

## K. Insert buffer

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| K1 | **An entry is buffered while its page is read.** The insert looks at `peek` with the bitmap page in X (`ibuf0ibuf.rs:647`); the reader publishes the page, and then its hook reads the bit (`ibuf0merge.rs:119`). | Either the insert sees the page, or the merge sees the entry. | covered: `ibuf0shuttle_tests::inserts_meet_reads_of_their_leaves` and `…_of_prefix_leaves`. The planted mistakes leave out the look under the bitmap latch, and show the page before its entries are merged | **Shuttle (P3)** | high |
| K2 | **The bitmap latch is released before the entry is in the tree** (`bm.commit()`, `ibuf0ibuf.rs:676`). A reader then sees the bit, and must wait for the ibuf leaf. | It finds the entry. Its search must end on a page that the insert holds. | covered: `ibuf0shuttle_tests::inserts_meet_reads_of_their_leaves`. The planted mistake holds nothing in the ibuf tree when it sets the bit | Shuttle (P3) | high |
| K3 | **The insert only gets as far as the bit** (`Fail`, error, crash). | A set bit without an entry is harmless; an entry without a bit never happens. | covered for the crash: `a_crash_in_the_insert_buffer` lets the engine die after each mini-transaction of the last buffered inserts and of all merges | Sim+events | high |
| K4 | **The merge fails:** error or no frame when it reads the bitmap or the ibuf tree (`ibuf0merge.rs:119`, `:170`). The hook only writes a message (`:581`), and the page is there for everybody. | A page with buffered entries is never seen without them. | none. See **X4**. Stays in #366 (failing disks) | P4: fail the read of the bitmap page | high |
| K5 | **It fails after some entries were inserted** (`?` at `:214`, `:219`). | As F2. | none. Part of X2. Stays in #366 (failing disks) | P4 | high |
| K6 | **Crash between inserting an entry and deleting it from the ibuf tree** (pessimistic path, `ibuf0merge.rs:235-236`). | Merging it again changes nothing. | covered: `a_crash_in_the_insert_buffer` lets the engine die after each mini-transaction of the last buffered inserts and of all merges, and at least one entry is deleted on its own | Sim+events | high |
| K7 | **Two merges of one page:** the background merge takes a resident page (`ibuf0ibuf.rs:862`) while the page is being read again. | Every entry is applied once. | covered: `ibuf0shuttle_tests::merges_meet_reads` and `…_of_prefix_leaves`, with an insert buffer of several pages. The planted mistake deletes the entries of a page that is in the pool, although the task that reads it is still merging them | Shuttle (P3) | high |
| K8 | **A page is freed and gets a new use while the merge is under way** (`page_created`, `ibuf0ibuf.rs:911`; `contract_ext` reads the list of pages to merge earlier, `:750`). | No entry of the old index gets into the new page. | covered: `ibuf0shuttle_tests::pages_are_used_again_during_merges`: an index is dropped, and another one gets its pages. It found a mistake: the entries were deleted before the page was latched, so a merge could be deleting the same ones, and the insert that needed the page failed with `Corruption`. The planted mistake keeps the entries | Shuttle (P3) | high |
| K9 | **A space is dropped while merges or inserts for it run** (`ibuf0merge.rs:418`). Inserts don't look at `dropping`, and don't have to: a table that somebody has open isn't dropped, `TRUNCATE` has a lock on it, and neither a rollback nor purge inserts index entries. | Nothing is buffered for the space afterwards, since its id could come back. | covered: `ibuf0shuttle_tests::a_space_is_dropped_during_merges` and `a_space_with_prefix_pages_…`, with merges and inserts of another table. It found a mistake: a read that had begun before the drop deleted the entries of its page as the drop did, and one of the two failed with `Corruption`. The planted mistakes delete them twice again, don't wait for merges, and leave entries | Shuttle (P3) | medium |
| K10 | **`drop_space` is cancelled in its wait loop.** The mark in `dropping` stays. | The mark goes, or the drop can be repeated. | none | cancellation | low |
| K11 | **Free bits against the real space.** `ibuf_update_free_bits_if_full` counts on the page latch; two pages need `IBUF_BITMAP_MUTEX` (`ibuf0bitmap.rs:352`). | At each moment, and after each crash, the bits promise at most the space there is. | covered for a crash: `a_crash_in_a_split_or_a_merge` lets the engine die after every 41st mini-transaction of inserts, deletes and purge, and compares the bits with the space of each leaf after recovery. It finds bits that are not lowered. `updates_that_need_room_lower_the_bits` does the same after updates, without a crash. A merge that finds no room for an entry ends the test process. Two tasks at the same time are left to Shuttle | Sim+events; Shuttle (P3) | high |
| K12 | **Two tasks latch two bitmap pages** (a split whose halves have different bitmap pages). | No circle. | none | Shuttle (P3), pages 16383 and 16385 | medium |
| K13 | **The insert buffer is full and contracts inside an insert** (`ibuf0ibuf.rs:563`, `:819`). The caller holds its index latch and a non-leaf page while other pages are read and latched in X. | No circle; no page of the same index that waits for the caller. | covered: `ibuf0shuttle_tests::inserts_contract_a_full_insert_buffer`, `…_of_prefix_leaves` and `a_space_is_dropped_while_the_insert_buffer_is_full`. The last one found a mistake: the insert failed if the entries belonged to a table that was being dropped. The planted mistakes merge while the insert still has its page of the insert buffer, and let the insert fail again | Shuttle (P3) with a small `max_size` | medium |
| K14 | **The free list becomes empty during a pessimistic delete** (`btr0btr.rs:497` calls that corruption). `enough_free_for_insert` is an estimate. | It never becomes empty, also with several merges at once. | covered: `ibuf0shuttle_tests::inserts_contract_a_full_insert_buffer`, where an insert buffer of three levels grows and shrinks. The planted mistake doesn't fill the list | Shuttle (P3) | medium |
| K15 | **`IbufData` against the tree after an error or a cancellation.** It changes before the commit (`ibuf0ibuf.rs:393`, `:473`). | The counts are right after each failure. | none | cancellation | low |
| K16 | **Merges don't check the log margin** (`mtr_on`): thousands of merges in the background or at shutdown, with only the background task's check once a second. | The checkpoint age stays below the capacity. | covered: `merges_wait_for_room_in_the_log` lets a shutdown merge while a checkpoint takes long. It failed before `contract_for_n_pages` checked the margin. `a_drop_waits_for_room_in_the_log` does the same with a drop, which deletes the entries of its table. Reads that merge check it before each step of a cursor, and an insert before it starts. See **X6** | Sim+events | high |
| K17 | **Explicit record locks on a page that isn't in the pool** (`ibuf0ibuf.rs:652`), and a lock is taken right after the look. | A gap lock is never passed by a buffered insert. (To lock a record the page must be in the pool, which `peek` has just denied.) | covered: `ibuf0shuttle_tests::gaps_stay_locked_without_their_page`: transactions lock a range, its pages leave the pool, and they read it again. The planted mistakes don't look at the locks, and don't raise the highest transaction id of the page in a merge | Shuttle (P3) | high |

## L. The whole engine

| ID | Scenario: what meets what | Rule a test can check | Coverage | Best tool | Risk |
|---|---|---|---|---|---|
| L1 | **Any kill of the process, three pools.** | Rows as committed; trees and spaces valid. | covered: `engine_crash` | — | high |
| L2 | **Power failure during splits, merges, buffered inserts and large values.** | As L1, plus durability. | by luck: Sim (random). `power_failures_at_moments` aims at some situations of the parts D and H, but not at those in the trees | Sim+events, and counters | high |
| L3 | **A statement is cancelled by the client at any await.** | The statement did all or nothing, and the engine goes on. | covered: `statement_dropped_at_an_io`, `statement_dropped_in_a_mini_transaction`, `statement_dropped_at_a_lock_wait` | **cancellation at the nth poll**, then validate; no new plumbing | high |
| L4 | **An I/O error at any I/O, once.** | The statement fails or the engine stops; never a damaged tree. | none. Stays in #366 (failing disks) | **P4: fail the nth I/O**, then validate | high |
| L5 | **The pool is so small that tasks run out of frames.** | As L4 with `OutOfMemory`. | by luck: crash tests with 32 and 48 frames have one task | real threads | high |

## Suspected bugs in today's code

None of these was reproduced. I say for each how sure I am.

**X1. A cancelled flush lets an old image overwrite a newer page (high; sure of the mechanism, rare in time).** The design says that an older image can never overwrite a newer one, because a page with `BEING_WRITTEN` isn't chosen again. Cancelling breaks that. **Fixed** (#353): each batch runs in a task that the pool owns.
1. Task A needs a frame and writes a batch in its own task (`make_free`, `evict_round`, `write_batch`). The home write of page P is on Tokio's blocking pool.
2. A is cancelled. `StagedGuard::drop` clears `BEING_WRITTEN` and the doublewrite slot is released, but the write goes on (`os0io.rs:178`: "dropping it detaches the blocking task").
3. P is changed. Batch B writes the new image, fsyncs it and marks P clean. The checkpoint moves on.
4. The write of A lands. P on disk is old, with a right checksum. Once P is evicted, the changes are gone.

The same detached write can also hit after its doublewrite block was reused (a torn page can't be restored then), and after `drop_space` thought that all writes had ended.

**X2. An error or a cancellation in the middle of a changing mini-transaction leaves half a change (high; sure from the code).** Changes are made in the frames at once and nothing can take them back. Example, a split to the left:
1. `btr_attach_half_pages` points the father's node pointer to the new page, which is still empty (`btr0btr.rs:1171-1181`).
2. It then inserts the pointer to the old page (`:1195`). If the father is full, that is another split, which reads and allocates pages. On a non-leaf level it also latches the neighbours (`:1206`, `:1213`). One of these fails: an I/O error, or no free frame within 10 s, or the future is dropped.
3. **After an error** the callers commit the mini-transaction and then return the error (`io.commit().await?; r?`, for example `row0ins.rs:290`, `row0updn.rs:292`, `row0undo.rs`). So the half split is logged, and recovery repeats it. **After a cancellation**, or where `?` leaves the function directly (the ibuf merge), `Mtr::drop` (`mtr0mtr.rs:1191`) writes a message in release builds and releases the latches. The change isn't logged, and the next mini-transaction that touches the page writes it out.
4. Either way, searches for the lower half end on an empty page.

The cancellation is fixed for insert, update and delete (#353), because a task finishes the mini-transaction. The error isn't.

The same holds for merges, list changes in fsp, ibuf merges, and a commit that is dropped while it waits for a full log buffer. As far as I know, 1.0.6 stops the process on such I/O errors, and it has no cancellation.

**X3. A saved cursor position can match by accident (high; quite sure of the logic).** `Stored` (`btr0pcur.rs:70-77`) has the page number and the modify clock. The clock belongs to the frame and survives a change of page (`meta.rs:128`). 1.0.6 compares the block as well. **Fixed** (#338): the cursor compares the frame, too. What follows is the old behavior.
1. A cursor stores its position on page P, in frame 5 with clock c, and releases the latch.
2. Somebody deletes records or reorganizes P (frame 5's clock moves on). P is evicted.
3. P is read into frame 9, whose clock happens to be c. The clocks of a pool that mostly reads count evictions, so they are small and close together.
4. `restore_position` answers `true` at once and uses the old offset, which is now another record or the middle of one. The comparison that would notice is a debug assertion.

**X4. A failed merge makes buffered rows invisible (high; sure from the code).** **Fixed** (#427): the read fails, and the page leaves the pool. The entries that are not merged yet stay in the insert buffer for the next read. Only if the page or the log can't be written then does the page still stay as it is, which belongs to #366. What follows is the old behavior. It needed no failing disk: too few free frames were enough. `on_read` (`ibuf0merge.rs:570`) logs an error and lets the page go.
1. Rows are buffered for leaf P, and P is read.
2. Reading the bitmap page or an ibuf page fails, or there is no free frame within `alloc_wait`, because other tasks hold them. Several reads whose hooks all need a frame can cause this by themselves.
3. P is resident without its buffered rows. Searches through that index don't find them, and nobody gets an error.
4. If P is split now, the entries later go to a page where they don't belong. The comment in `Ibuf::should_try` describes this danger for `force_recovery`.

**X5. An fsync error can be lost between two batches (high; plausible, depends on the kernel).** On Linux a failed write-back is reported once per open file, and both batches use the same handle. Batch A gets `EIO`; batch B, whose pages failed too, gets "ok", marks them clean and advances `flush_counter`. The checkpoint may pass them.

**X6. A large value, or many merges, can overwrite the log that recovery needs (high; confirmed for a large value).** The record's page stays latched in X for the whole value, and each page's mini-transaction changes the reference on it, so the oldest change stays where it was, and no checkpoint can pass it. `btr_store_big_rec_extern_fields` never checks the margin, and `LogState::close` only prints "the age of the last checkpoint … exceeds the log group capacity".
1. The log has its default size of 2 × 16 MB (`srv0conf.rs:284-285`).
2. A row with a value of more than about 30 MB is inserted.
3. The process is killed before the next checkpoint. The checkpoint's LSN points into log that was overwritten.
4. Recovery finds no valid log there: changes are lost or the database doesn't open.

`bug_a_value_larger_than_the_log` shows that the log is overwritten, with a value of 5 MB and a log of 4 MB. In `bug_a_large_value_loses_commits_of_others` the power fails while the value is being stored. The next start succeeds, but 100 rows that another transaction committed before are gone. The only sign is the message "the log scan stopped at lsn …, below the checkpoint lsn …". The bug is not fixed (#366).

As far as I can tell, 1.0.6 has the same limit.

Many merges (K16) did the same, and that is **fixed** (#338). The background log task checks the margin only once a second, and the merges did not wait for it. While one checkpoint took long, the merges of a shutdown wrote over needed log in a log of 2 MB. Now `Ibuf::contract_for_n_pages` checks the margin before each batch of up to 8 pages, where it holds no latches. `Ibuf::delete_for_discarded_space`, which a drop runs, had no check either, and now has one before each page of entries. In 1.0.6 the master thread checks once a second, and in its background loop it writes a checkpoint after each `PCT_IO(100)` pages.

**X7. A waiter can wait for the wrong page (medium; not sure that it can close a circle).** `discard` after a failed read or in `drop_space` ignores pins (`hash.rs:232`, `array.rs:385`). The frame can get page Q before the woken waiter for P runs, and the waiter then waits for Q's latch. It notices afterwards. If Q's holder waits for something the waiter holds, both hang. The comment of `lookup_to_wait` forbids exactly this. **Fixed** (#338): a waiter gives up once its page has left the frame (`ParkingLot::latch_page`). `VmPool` had the same problem, because the state word of a page of a dropped tablespace goes to a page of the next one.

**X8. A failed insert of a large value can't be rolled back (medium to high; sure from the code).** **Fixed** in two steps. Since #353 every rollback accepts the empty reference, as in MySQL 5.5. 1.0.6 accepts it only after a crash.

In a full tablespace the rollback still failed with `OutOfFileSpace`, whether or not the first page was written (#338). Removing a row with a large value reserves a free extent (`btr_cur_pessimistic_delete`). Rows and pages of the tree leave some extents free for that, but `btr_store_big_rec_extern_fields` took the last one. 1.0.6 does the same, and has a "TODO: easiest to crash the database". Now the pages of large values leave those extents free, too. So files with large values grow a little earlier than in 1.0.6, and a file with a maximum size is full a few MB earlier.

The old behavior was:
1. The row is inserted and committed with an all-zero reference.
2. Allocating the first page fails: `OutOfFileSpace`, an I/O error or a cancellation.
3. The rollback of the statement finds the zero reference. Outside recovery that is `DbErr::Corruption` (`btr0blob.rs:811`), so the rollback fails and the row stays.

**X9. Reserved extents leak on cancellation (medium; sure).** **Fixed for insert, update and delete** (#353): a dropped statement still runs to the release. Before: `release_free_extents` is an ordinary call after the operation, and the count lives in memory until a restart. A few cancelled inserts in a small space with a maximum size lead to `OutOfFileSpace` with space left.

**X10. Other leaks on cancellation (low to medium; sure).** The buddy block in `alloc` (`backend.rs:666`), the `free_waiters` count (`:729`), and the X latch in `drop_space` while it sleeps (`:1195`), which leaves that page latched for ever. The latch is fixed (#353), and so is the count (#371). The block remains, and only a table with compressed pages, which the API refuses, loses a block.

**X11. A panic leads to a shutdown that hangs (medium; sure of the code, but it needs a panic).** After a panic in the read hook `in_flight` stays above 0; after one in `flusher_round`, `flusher_busy` stays set.

**Known already, in this area:** D9, D16 and J4, which are fixed, and the three bugs of #327, whose fix isn't on main.

## Later: the B-link split (docs/design/blink-split.md)

These don't count in the numbers. The model in `spec/` checks the design for small trees, not code. "Model" says what it covers.

| ID | Scenario | Model |
|---|---|---|
| Z1 | A search between the father and P while P is split: it must follow the high key, also with each search mode on an equal key | yes |
| Z2 | P is split again before the first pointer is there; the flag is inherited, and step 3 clears it where `next == N` | yes |
| Z3 | Crash after step 1 or 2; a writer completes the split; two complete it at once | yes |
| Z4 | A merge meets an unfinished split, also with different fathers | yes |
| Z5 | A forward scan during a merge; a backward scan that searches by the lower limit; `prev` isn't followed | yes |
| Z6 | An insert is buffered for a leaf with the flag. The free bits must be 0, and every function that raises them must look at the flag. **The crash between the bits' own mtr and step 1 isn't in the model** | partly |
| Z7 | The page allocation latches the root while P is held: deadlock with a search | yes (latches) |
| Z8 | The index latch is held over three mini-transactions and asked for again in a nested one, with a merge waiting | yes (latches) |
| Z9 | Cancellation between the steps: the index latch goes, and nobody is on the list of splits under way. Must be the same as a crash, plus the entry in that list | no |
| Z10 | An error in step 2 (no space, I/O): the insert has succeeded, the split stays unfinished | only "no space" |
| Z11 | Record locks move in step 1, while others wait for a gap at the high key. The design calls this an argument, not a check | no |
| Z12 | Saved positions across step 1 (with X3 fixed first) | no |
| Z13 | Three levels with splits of the father and the root in between | small trees only |
| Z14 | The insert buffer's own tree keeps the old split and follows `prev` | no |
| Z15 | The engine's page latches against the model's "one action is one latch": an implementation test with Shuttle (P2) that runs the model's invariants after each schedule | no |

## What I did not look at

- **Not opened:** `pool/vm_ops.rs`, `pool/runtime.rs`, `pool/api.rs`, `pool/dynamic.rs`, `buf/buf0zip.rs`, `buf/buf0checksum.rs`, all of `page/`, `fsp/fsp0sys.rs`, `ibuf/ibuf0rec.rs`, `ibuf/ibuf0types.rs`, `ibuf/ibuf0zip_tests.rs`, `spec/src`, `spec/proof`, the design notes other than those named. `page/` works on latched pages without awaiting, so I expect nothing there except panics.
- **Not judged:** the undo log's own page allocation, purge, the lock table and recovery's inside, beyond where they touch this area. Lines in `row/` were read only at the calls that store and free large values and restore positions.
- **Read in part:** `btr/btr0btr.rs` (not the validation), `btr/btr0cur.rs` (not all of the search variants), `btr/btr0pcur.rs` (from line 60), `mtr/mtr0mtr.rs`, `mtr/mtr0env.rs`, `log/log0log.rs`, `fil/fil0fil.rs`, `os/os0io.rs`, `fsp/fsp0fsp.rs` (extension, extents, fragment pages, freeing, reservations; not `fseg_alloc_free_page_low`), `fsp/fsp0io.rs`, `pool/store.rs`, `pool/buddy.rs`, `pool/dispatch.rs`, `row/row0ins.rs`, `row/row0updn.rs`, `row/row0undo.rs`, `dict/dict0adapt.rs`, `srv/srv0engine.rs`, `docs/design/buffer-pool.md` (to the middle of section 5; optimistic reads without a latch are described there, I saw no code for them, and they aren't in this list).
- **Tests read in part:** `row0pool_tests`, `row0blob_tests`, `btr0pool_tests`, `ibuf0merge_tests`, `mtr0mtr_tests`, `fil0fil_tests`, `conformance.rs`, `array_tests`, `loom_tests` and `preflush_tests` were opened at the tests named here. `btr0pcur_tests`, `btr0btr_tests`, `btr0blob_tests`, `fsp0fsp_tests`, `ibuf0ibuf_tests`, `vm_tests`, `zip_tests`, `park_tests`, `guard_tests` and `hash_tests` I judged mostly by their names, setup and the way they run (one task or several). `engine_crash.rs` I know from its documentation and function list.
- **Of the #327 branch** I read the messages of the commits and their file list, not the changes. Of Sim I read the documentation, the options and the list of bugs, not the model.

## Numbers

136 scenarios. The B-link section has no coverage and no risks, so it isn't counted.

| | High | Medium | Low | Sum |
|---|---|---|---|---|
| covered | 57 | 14 | 2 | 73 |
| by luck | 5 | 18 | 4 | 27 |
| known bug | 2 | 0 | 0 | 2 |
| none | 14 | 14 | 6 | 34 |
| Sum | 78 | 46 | 12 | 136 |
