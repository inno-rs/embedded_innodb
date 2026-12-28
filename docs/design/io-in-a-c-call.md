# A C call that waits for the disk itself

Status: part of [#901](https://github.com/inno-rs/inno-rs/issues/901). The reads and the log write (possibility A) are **implemented**.

> **Note of 2026-12-28:** The numbers of 1.0.6 in this document are from a build without its atomics, so they don't show how fast it really is. See [the results log](../../book/reference/performance/log.md#2026-12-28--106-was-measured-without-its-atomics-901).

## A thread that may wait

A thread that waits in a C call belongs to that call alone, so it may wait for the disk itself, as in 1.0.6. The loop in which C calls wait,
`wait_for`, marks its thread while it polls. Only two places look at the mark: the read of a page that somebody waits for, and the log
write. All other I/O of a call goes the ordinary way.

- Only the outermost C call of a thread sets the mark, and it's removed when the poll ends, also by a panic. If a C function is called
  on a thread of a runtime, a helper thread runs the call, and that one may wait.
- There is no mark while C callbacks can run: during a whole visit of the schema, in the logger, and in the hook before a rollback. A call from
  a callback doesn't set it again. The callback could run a runtime of its own on this thread, and tasks in it would otherwise block
  that runtime.
- The first poll of `block_on_if_it_waits` has no mark, because it can be on a thread of another runtime.
- `wait_for` polls only the future of its call. The tasks of the engine run on the threads of the runtime, so none of them waits because of it.
- A future can't be dropped while its own thread is inside a system call.

The backend can't find this out by itself: a future outside any task can also be the main future of a runtime with one thread, and
blocking that would stop all its tasks. Without the mark, nothing changes. That holds for Rust callers, for Shuttle and for the simulated disk.
`io_uring` also stays as it is, because its future always waits for the ring.

## Reading a page

With `O_DIRECT` and a pool of a tenth of the data, one thread did 3,928 lookups per second, and 5,673 in 1.0.6. Eight threads did 24,947 and
31,542. A lookup needed 196 µs of processor time, and 92 in 1.0.6. The attempt to read from the system's cache doesn't help here, because the page
isn't there.

With the change, on a quiet machine (medians of five rounds):

| Lookups | 1.0.6 | before | now |
|---|---:|---:|---:|
| per second, 1 thread | 5,730 | 4,012 | 5,538 |
| per second, 8 threads | 33,183 | 25,579 | 37,699 |
| processor time of one, 1 thread | 90 µs | 191 µs | 97 µs |
| processor time of one, 8 threads | 147 µs | 159 µs | 120 µs |

If somebody waits for a page, `spawn_read` already polls the read once itself. On a marked thread, the `std` backend now does the read in this
poll, whether the page is in the system's cache or not. So neither a task nor a thread for blocking calls is needed, and the
attempt with `RWF_NOWAIT` isn't either. An `IoFile` gets one new function for it, which a backend doesn't need to have.

- **Latches** are held during the read as today. Others who want this page wait for it in the same way.
- **Errors and panics** reach whoever waits for the page as today, because the read is the same future.
- **Read-ahead** stays in the background, because nobody waits for those pages.
- **Buffered inserts** are still merged into the page by a task, because the merge yields first. Its own reads go the ordinary way.
- **Compressed pages** are read as before.

## The log write of a commit

With `flush_log_at_trx_commit=1`, a commit writes the log and syncs it. In 1.0.6 the thread that commits does both itself.
Here `Log::write_to` starts a task, and with the `std` backend that task gives the write to a thread for blocking calls,
and then the fsync. Each of these steps needs a thread to be woken: the task, the write, the task again, the fsync, the
task again, and at last the client.

A transaction of one row takes about 124 µs through the C interface with the files in `/dev/shm`, and 9 µs in 1.0.6. That is
a single run. A profile of 10,000 such commits counted 10,002 tasks for the log write and 20,306 blocking calls, 10,248 of them
fsyncs. So each commit does one write and one fsync, and hands over both. The client had to wait for a wakeup 6,207 times. The 115 µs
between the two engines are not only the log write, because they contain the insert and the rest of the commit.

### What has to stay true

- **Group commit.** One write and one fsync serve all commits that wait. With many threads, there must not be more fsyncs per
  commit than today.
- **A caller that is dropped** abandons neither a write nor an fsync. Otherwise nobody would notice its error, and a later
  fsync can succeed although the data is lost.
- **An error, or a panic in the write,** sets `failed`, and nothing is written to the log after that. A panic reaches the caller as
  `DbErr::Panic`.
- **The shutdown** waits for calls that are running. If the runtime ends in the middle of a write, `failed` is set.
- **No thread of a runtime waits for the disk.** Other tasks need it, and they can belong to the program that uses the engine.
- **Shuttle and the simulated disk** go the ordinary way, or see the same writes, fsyncs and events in the same order.

### Possibilities

**A. A C call writes on its own thread (recommended).** On a marked thread, `write_to` polls the write once itself, and gives it to
a task only if it isn't finished then, like the reads. Between the poll and the start of the task there is no `.await`, so
the caller can't be dropped there. During this one poll, the `std` backend does the write and the fsync at once instead of handing them
over (`with_io_here`). If the log is free, no other thread is needed, as in 1.0.6. Without the mark, `write_to` starts a task as today.

If another write is running, the poll ends at the mutex `writer`, and the rest is as today: a task waits its turn, and then finds
its log written, or writes it. The mutex is fair, so a new caller doesn't overtake those that wait. But the first commit of
a burst writes sooner, and so with fewer others.

So a caller only polls the write itself if it seems to be the only one: no write is running, nobody else has asked for one since the last write
began, and that one served a single caller at most. `LogState` counts this under the mutex that each caller takes anyway. With several clients, tasks write
as before. After a burst, the first caller still gets a task, and the next one writes itself again.

**B. One hand-over instead of two.** The task gives the write and the fsync to a blocking thread together. That saves two of the six wakeups, for Rust
callers as well. But `IoFile` needs a new operation for it, which each backend and both simulated disks have to provide, and the errors of the
write and of the fsync have to stay distinguishable there. It can follow A if the numbers for Rust callers ask for it.

**C. A thread that writes the log and stays,** as in newer versions of InnoDB. The client would still wait for two wakeups at each
commit, which is more than in A. The thread also needs a start, an end and an answer to a panic, and under Shuttle it
would have to be a task, so the tests would run other code than the engine. It is only worth it if many threads are limited by the
queue at `writer`, and nothing shows that yet.

### The measurement before the code

**How much of a commit on the SSD isn't the fsync?** A small library, loaded with `LD_PRELOAD`, counts and times `pwrite64`, `fsync` and
`fdatasync` on the log files. It works for both engines without a change to either. One client commits transactions of one row, on the SSD and in `/dev/shm`, with
`flush_log_at_trx_commit` 1 and 2. With 2, which is a common setting, a commit only writes the log. The same run with 0 shows what
the transaction costs without the log write. So a transaction has three parts:

1. the system calls for the log, which stay,
2. everything else that it also does with 0, which this design doesn't change,
3. the rest, which is mostly the wakeups. A can't save more than this part.

A is built if one of these holds on the SSD, with one client:

- With 1, part 3 is at least 5 % of the time.
- With 2, A can bring at least 20 % more transactions per second. For that, part 3 has to be at least a sixth of the time.

Otherwise nothing is built. A gain in `/dev/shm` alone isn't a reason, because nobody keeps a log
there that has to survive a power failure.

These are the results, on a quiet machine (medians of five rounds, for the median transaction). Both limits are reached.

| Files | Setting | 1.0.6 | this engine | of that, system calls | part 3 | share of part 3 |
|---|---:|---:|---:|---:|---:|---:|
| SSD | 1 | 1,030 µs | 1,146 µs | 1,012 µs | 109 µs | 9.3 % (8.4 to 9.9) |
| SSD | 2 | 10 µs | 88 µs | 3 µs | 62 µs | 69.6 % (69.2 to 70.8) |
| `/dev/shm` | 1 | 9 µs | 118 µs | 3 µs | 88 µs | 73.6 % (72.7 to 76.6) |
| `/dev/shm` | 2 | 8 µs | 89 µs | 2 µs | 62 µs | 69.4 % (67.8 to 72.0) |

### The measurement after it

The versions are main, A and 1.0.6, with 1, 8 and 32 clients, on the SSD and in
`/dev/shm`, and with `flush_log_at_trx_commit` 1 and 2. Each client inserts rows with keys of its own. There are
five rounds, in which the order of the versions changes, and nothing else runs on the machine. Each run reports commits per second, the median and the 99th
percentile of a commit, fsyncs per commit, and switches between threads per commit.

A is accepted if one client really gains 5 % with 1, or 20 % with 2, and if 8 and 32 clients have neither fewer commits per second nor more fsyncs per
commit than main, beyond the spread of the rounds.

The first version had no condition for being the only caller. It was measured on a quiet machine (transactions per second, medians of five
rounds, on the SSD):

| Setting | Clients | 1.0.6 | before | first version |
|---:|---:|---:|---:|---:|
| 1 | 1 | 976 | 846 | 958 |
| 1 | 8 | 3,703 | 3,430 | 3,499 |
| 1 | 32 | 13,291 | 13,365 | 13,282 |
| 2 | 1 | 83,510 | 11,495 | 53,951 |
| 2 | 8 | 94,569 | 65,180 | 67,153 |
| 2 | 32 | 65,848 | 58,666 (58,255 to 59,633) | 56,808 (54,624 to 57,266) |

The fsyncs per commit didn't change. But 32 clients with 2 were 3 % slower, with 0.261 writes per commit instead of 0.235. That is
why the condition was added.

Then main, the first version and the version with the condition were measured again on the quiet machine, in seven rounds on the SSD (32 clients with 2 ran three times
in each round). These are medians of transactions per second:

| Setting | Clients | before | first version | with the condition |
|---:|---:|---:|---:|---:|
| 1 | 1 | 870 (851 to 884) | 961 (951 to 995) | 963 (947 to 1,037) |
| 1 | 32 | 13,456 (13,190 to 13,561) | 13,538 (13,283 to 13,841) | 13,508 (13,373 to 13,823) |
| 2 | 1 | 11,875 (10,181 to 12,725) | 53,221 (52,946 to 54,487) | 51,962 (51,332 to 53,006) |
| 2 | 8 | 65,916 (63,213 to 69,588) | 65,671 (50,117 to 66,850) | 64,049 (58,329 to 66,033) |
| 2 | 32 | 57,587 (43,661 to 58,773) | 58,000 (56,017 to 61,103) | 57,697 (40,180 to 59,649) |

Both limits for one client are reached. With 32 clients, there are 0.060 fsyncs per commit with 1 in all three versions, and 0.247, 0.253 and 0.247 writes per commit with 2.
The 3 % that the first version had lost with 32 clients didn't show again, so the condition may not be needed for the speed. It brings the writes per commit back to where
they were, and costs nothing beyond the spread of the rounds.

## How it is tested

- **Who may wait** is tested. In an ordinary C call the thread has the mark. A task that the call starts, the first poll of `block_on_if_it_waits`,
  the logger, the hook and the visitor don't have it, and neither do calls from them or tasks in a runtime that they start. After a call, also after a panic, the
  mark is gone. On a thread of a runtime, only the helper thread has it. The planted mistakes are a mark that stays during each of the three callbacks, one that
  a nested call sets again, and one that stays after the call.
- **Reads** are tested with all pools: a thread with the mark reads the page in its first poll, and gets the error of a damaged page and of a failed read. Without
  the mark, and for the read-ahead, a task reads. The planted mistakes are a mark that nobody looks at, and one that isn't needed.
- **A free log** is written and synced in the first poll of a thread with the mark, although no task runs and no thread for blocking
  calls is free. Without the mark, the same call has to wait for them. The planted mistakes are a backend that hands the calls over all the same, and a
  log that doesn't look at the mark.
- **Callers are dropped** after their first poll, with the mark and without, one during the write or the fsync and one that waits for the first. The log is
  still written, and so is the next commit. The planted mistake drops the write after the first poll instead of giving it to a task.
- **One of several callers** doesn't write itself: not after a write for two callers, and not if another one has asked before. After a write for one
  caller, the next one does it again. The planted mistakes leave out the count of the last write or that of the callers who ask now, or never forget the callers
  of earlier writes.
- The write and the fsync fail, or panic, with the mark and without: that commit and all later ones return an error. The planted mistake lets the
  panic through to the caller.
- The Shuttle tests of the log and the simulation have no mark, so they go the ordinary way, and their seeds keep their meaning.
  The Shuttle tests of group commit run a second time with the mark on some of the callers, with the same planted mistakes. These disks
  don't look at the mark and can wait at each step, so the write stops both in the first poll and in the task. The simulation
  also gets a run with the mark, in which `log_first` and `durable_means_synced` have to hold.
