# The log write of a commit

Status: **proposed**, part of [#901](https://github.com/inno-rs/inno-rs/issues/901). Nothing is implemented. The first
measurement below decides whether it will be.

## The problem

With `flush_log_at_trx_commit=1`, a commit writes the log and syncs it. In 1.0.6 the thread that commits does both itself.
Here `Log::write_to` starts a task, and with the `std` backend that task gives the write to a thread for blocking calls,
and then the fsync. Each of these steps needs a thread to be woken: the task, the write, the task again, the fsync, the
task again, and at last the client.

A transaction of one row takes about 124 µs through the C interface with the files in `/dev/shm`, and 9 µs in 1.0.6. That is
a single run of 10,000 commits. It counted 10,002 tasks, 6,207 waits of the client, and 10,248 blocking calls. From the code I
would expect nearly 20,000 blocking calls, so that count has to be explained before anything is built on it. The 115 µs
between the two engines are also not only the log write, because they contain the insert and the rest of the commit.

## What has to stay true

- **Group commit.** One write and one fsync serve all commits that wait. With many threads, there must not be more fsyncs per
  commit than today.
- **A caller that is dropped** abandons neither a write nor an fsync. Otherwise nobody would notice its error, and a later
  fsync can succeed although the data is lost.
- **An error, or a panic in the write,** sets `failed`, and nothing is written to the log after that. A panic reaches the caller as
  `DbErr::Panic`.
- **The shutdown** waits for calls that are running. If the runtime ends in the middle of a write, `failed` is set.
- **No thread of a runtime waits for the disk.** Other tasks need it, and they can belong to the program that uses the engine.
- **Shuttle and the simulated disk** run the same code as the engine, with the same writes, fsyncs and events in the same order.

## Possibilities

**A. The caller polls the write once itself (recommended).** The write stays the future it is today. `write_to` polls it once, and gives
it to a task only if it isn't finished then, like the reads of cached pages. Between the poll and the start of the task there is no
`.await`, so the caller can't be dropped there.

That alone gains nothing, because the backend still hands over the write and the fsync. A thread that waits in a C call,
however, belongs to that call alone, and may block. So the loop in which C calls wait marks its thread while it polls, and
`write_to` passes that on to the `std` backend for this one poll. The backend then does the write and the fsync at once, on that
thread. If the log is free, no other thread is needed, as in 1.0.6. During the system call the future can't be dropped, because its
own thread is inside it.

If another write is running, the poll ends at the mutex `writer`, and the rest is as today: a task waits its turn, and then finds
its log written, or writes it. The mutex is fair, so a new caller doesn't overtake those that wait. The first commit of
a burst does write sooner, though, and so perhaps with fewer others. That is why the fsyncs per commit are measured.

The mark is needed because the backend can't find out by itself: a future outside any task can also be the main future of a runtime
with one thread, and blocking that would stop all its tasks. So Rust callers keep today's way. `io_uring` does, too,
because its future always waits for the ring.

**B. One hand-over instead of two.** The task gives the write and the fsync to a blocking thread together. That saves two of the six wakeups, for Rust
callers as well. But `IoFile` needs a new operation for it, which each backend and both simulated disks have to provide, and the errors of the
write and of the fsync have to stay distinguishable there. It can follow A if the numbers for Rust callers ask for it.

**C. A thread that writes the log and stays,** as in newer versions of InnoDB. The client would still wait for two wakeups at each
commit, which is more than in A. The thread also needs a start, an end and an answer to a panic, and under Shuttle it
would have to be a task, so the tests would run other code than the engine. It is only worth it if many threads are limited by the
queue at `writer`, and nothing shows that yet.

## The measurement before the code

**How much of a commit on the SSD isn't the fsync?** A small library, loaded with `LD_PRELOAD`, counts and times `pwrite64`, `fsync` and
`fdatasync` on the log files. It works for both engines without a change to either, and also explains the
number of blocking calls. One client commits transactions of one row, on the SSD and in `/dev/shm`. The same run with
`flush_log_at_trx_commit=0` shows what the transaction costs without the log write. So a commit has three parts:

1. the system calls for the log, which stay,
2. the transaction without the log write, which this design doesn't change,
3. the rest, which is the wakeups. Only this part can be saved.

| Part 3 on the SSD, one client | What follows |
|---|---|
| less than 5 % of a commit | nothing is built, and the numbers are added here |
| 5 % or more | A |

5 % is a proposal: it is a little more than the differences between runs that comparisons here often show. A gain in `/dev/shm` alone isn't a
reason, because nobody keeps a log there that has to survive a power failure.

## The measurement after it

The versions are main, A and 1.0.6, with 1, 8 and 32 clients, on the SSD and in `/dev/shm`. Each client inserts rows with keys of its own. There are
five rounds, in which the order of the versions changes, and nothing else runs on the machine. Each run reports commits per second, the median and the 99th
percentile of a commit, fsyncs per commit, and switches between threads per commit.

A is accepted if one client gains about what part 3 promised, and if 8 and 32 clients have neither fewer commits per second nor more fsyncs per
commit than main, beyond the spread of the rounds.

## How it would be tested

- A commit from C with a free log starts no task and no blocking call. A commit from Rust still does its fsync on a blocking thread, also on a runtime with one thread.
- The caller is dropped after each of its polls, on the simulated disk. The log is then written or `failed` is set, and the next commit
  is durable. The planted mistake drops the write after the first poll instead of giving it to a task.
- The write and the fsync fail, or panic, on the thread of the caller: that commit and all later ones return an error.
- The Shuttle tests of the log run unchanged, with their planted mistakes. Their disk can wait at each step, so the write stops both in
  the first poll and in the task. The rules `log_first` and `durable_means_synced` go on checking the simulation.
- A seed of the simulation can give another order of tasks than before, because the first poll is no longer in the task. Tests that name a
  seed have to be checked for that.
