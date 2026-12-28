# A C call that waits for the disk itself

Status: part of [#901](https://github.com/inno-rs/inno-rs/issues/901). The reads are **implemented**. The log write is **proposed**, and the measurement below decides.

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
a single run of 10,000 commits. It counted 10,002 tasks, 6,207 waits of the client, and 10,248 blocking calls. From the code I
would expect nearly 20,000 blocking calls, so that count has to be explained before anything is built on it. The 115 µs
between the two engines are also not only the log write, because they contain the insert and the rest of the commit.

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
over. If the log is free, no other thread is needed, as in 1.0.6. Without the mark, `write_to` starts a task as today.

If another write is running, the poll ends at the mutex `writer`, and the rest is as today: a task waits its turn, and then finds
its log written, or writes it. The mutex is fair, so a new caller doesn't overtake those that wait. The first commit of
a burst does write sooner, though, and so perhaps with fewer others. That is why the fsyncs per commit are measured.

**B. One hand-over instead of two.** The task gives the write and the fsync to a blocking thread together. That saves two of the six wakeups, for Rust
callers as well. But `IoFile` needs a new operation for it, which each backend and both simulated disks have to provide, and the errors of the
write and of the fsync have to stay distinguishable there. It can follow A if the numbers for Rust callers ask for it.

**C. A thread that writes the log and stays,** as in newer versions of InnoDB. The client would still wait for two wakeups at each
commit, which is more than in A. The thread also needs a start, an end and an answer to a panic, and under Shuttle it
would have to be a task, so the tests would run other code than the engine. It is only worth it if many threads are limited by the
queue at `writer`, and nothing shows that yet.

### The measurement before the code

**How much of a commit on the SSD isn't the fsync?** A small library, loaded with `LD_PRELOAD`, counts and times `pwrite64`, `fsync` and
`fdatasync` on the log files. It works for both engines without a change to either, and also explains the
number of blocking calls. One client commits transactions of one row, on the SSD and in `/dev/shm`, with
`flush_log_at_trx_commit` 1 and 2. With 2, which is a common setting, a commit only writes the log. The same run with 0 shows what
the transaction costs without the log write. So a transaction has three parts:

1. the system calls for the log, which stay,
2. everything else that it also does with 0, which this design doesn't change,
3. the rest, which is mostly the wakeups. A can't save more than this part.

A is built if one of these holds on the SSD, with one client:

- With 1, part 3 is at least 5 % of the time.
- With 2, A can bring at least 20 % more transactions per second. For that, part 3 has to be at least a sixth of the time.

Otherwise nothing is built, and the numbers are added here. A gain in `/dev/shm` alone isn't a reason, because nobody keeps a log
there that has to survive a power failure.

### The measurement after it

The versions are main, A and 1.0.6, with 1, 8 and 32 clients, on the SSD and in
`/dev/shm`, and with `flush_log_at_trx_commit` 1 and 2. Each client inserts rows with keys of its own. There are
five rounds, in which the order of the versions changes, and nothing else runs on the machine. Each run reports commits per second, the median and the 99th
percentile of a commit, fsyncs per commit, and switches between threads per commit.

A is accepted if one client really gains 5 % with 1, or 20 % with 2, and if 8 and 32 clients have neither fewer commits per second nor more fsyncs per
commit than main, beyond the spread of the rounds.

## How it is tested

The tests of the log write are planned.

- **Who may wait** is tested. In an ordinary C call the thread has the mark. A task that the call starts, the first poll of `block_on_if_it_waits`,
  the logger, the hook and the visitor don't have it, and neither do calls from them or tasks in a runtime that they start. After a call, also after a panic, the
  mark is gone. On a thread of a runtime, only the helper thread has it. The planted mistakes are a mark that stays during each of the three callbacks, one that
  a nested call sets again, and one that stays after the call.
- **Reads** are tested with all pools: a thread with the mark reads the page in its first poll, and gets the error of a damaged page and of a failed read. Without
  the mark, and for the read-ahead, a task reads. The planted mistakes are a mark that nobody looks at, and one that isn't needed.
- For the log write, a backend for tests notes the thread of each write and fsync. With a free log, a C commit does both on its own thread, and a
  Rust commit never does.
- The caller is dropped after each of its polls, on the simulated disk, with the mark and without. The log is then written or `failed` is set, and the next commit
  is durable. The planted mistake drops the write after the first poll instead of giving it to a task.
- The write and the fsync fail, or panic, on the thread of the caller: that commit and all later ones return an error.
- The Shuttle tests of the log and the simulation have no mark, so they go the ordinary way, and their seeds keep their meaning.
  The Shuttle tests of group commit run a second time with the mark on some of the callers, with the same planted mistakes. These disks
  don't look at the mark and can wait at each step, so the write stops both in the first poll and in the task. The simulation
  also gets a run with the mark, in which `log_first` and `durable_means_synced` have to hold.
