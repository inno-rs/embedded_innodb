# Testing

## Layers of tests

1. **Unit tests** next to the code (`xxx0yyy_tests.rs`), testing one module with
   in-memory or temporary-file fixtures. Most row, trx and B-tree tests run on
   `PageEnv::Mem`; `src/tests/test0pool.rs` provides a `PoolFixture` that builds
   data files, a `Fil`, the real redo log and a `BufPool` (`PoolImpl::Hash` or
   `PoolImpl::VmCache`) and can shut it down cleanly, drop it as a crash, and
   reopen it through recovery. `row::row0test::Env::new_pool` builds the
   transaction system and tables on top of it.
2. **Format tests** that build pages, records and log blocks and compare them
   byte-for-byte with golden images produced by Embedded InnoDB 1.0.6, and that
   parse 1.0.6-produced files.
3. **Crash tests** that run a workload against a fault-injecting file layer, "crash"
   at a chosen write, then restart and check invariants (committed data present,
   uncommitted data absent, all pages valid). `src/tests/test0crash.rs` has the
   `CrashIo` backend: at a seeded write it persists a random whole-sector prefix
   (a torn page), and everything written afterwards, fsyncs included, is volatile
   and lost when the backend is dropped. `row::row0pool_tests` runs a
   transactional workload on a 32-frame pool with a small log and crashes it
   three ways (lost tail, torn data write, crash in a flush and checkpoint), on
   both pool implementations and for several seeds. Recovery is the real one:
   the redo driver over `PoolPageStore` with the doublewrite restore, then the
   rollback of the recovered transactions and purge. The test then checks
   `btr_validate_index`, `fsp_validate` and the rows against a model. Each run
   prints a summary line (writes, torn write, commits, rolled-back
   transactions, checkpoint and recovered LSN, pages recovered).
   `harness/tests/engine_crash.rs` kills a process running the whole
   engine (`innodb::api`, both pools) at a random moment of a concurrent
   workload of DML (secondary indexes, `BLOB`s, insert buffer), DDL and
   checkpoints, restarts it and checks every tree, tablespace and row
   against what the process reported as committed.
   `harness/tests/c_oracle_roundtrip.rs` (feature `c-oracle`) passes
   databases between our engine and the C library both ways, through
   crashes of each (see [Differential testing and oracles](differential.md)).
   A concurrency test in the same module runs conflicting transactions on a
   multi-thread runtime and checks deadlock victims, lock wait timeouts and the
   final state, with every wait bounded by `tokio::time::timeout`.
4. **Conformance tests** — the original 1.0.6 test programs, run unchanged
   against the original C library and against ours and compared (the
   native runner), and their logic ported to harness scenarios. See
   [Conformance suite](conformance.md).
5. **Differential tests** — random operation sequences run against
   `innodb::api`, an in-memory reference model and the original C library,
   with every result compared. See
   [Differential testing and oracles](differential.md).
   `harness/tests/isolation.rs` checks what concurrent transactions read, see
   [Isolation checks](#isolation-checks).
6. **Scenario tests** — end-to-end tests with several sessions, lock waits and
   crashes that read like a story. See [Scenario tests](scenarios.md).

## Simulated power failures

`src/tests/test0sim_engine.rs` runs the whole engine on a simulated machine
with the file system of [turmoil](https://github.com/tokio-rs/turmoil)
(`turmoil-fs`), on Linux only. A run starts the engine through its public API,
lets three tasks run transactions and one create, index, rename and drop
tables, and cuts the power at a random step of the I/O. It then restarts the
engine on what survived, checks it, and goes on, six times in a row; the power
can also fail during recovery. One time in four only the process is killed. The
head of the file says what is checked.

A write survives a power failure only if it was fsynced, and the name of a file
only if its directory was. Other writes are lost, or survive in part and in any
order. Everything in a run follows from its seed:
the work, the order of the tasks, the time (which is simulated), and what
survives.

```sh
cargo test --lib test0sim_engine                     # the normal run
TURMOIL_SEEDS=1000 cargo test --lib power_failures   # more seeds
TURMOIL_SEED=17 cargo test --lib power_failures -- --nocapture   # one seed
TURMOIL_SEED=17 TURMOIL_TRACE=1 cargo test --lib power_failures  # and its I/O
```

`TURMOIL_SEEDS` is the number of seeds of `power_failures` and `io_errors`. The
other tests run a part of it, because their runs take longer or because
`power_failures` covers much of the same:

| Test | Seeds with `TURMOIL_SEEDS=1000` |
|---|---:|
| `power_failures`, `io_errors` | 1000 |
| `power_failures_at_moments` | 500, and more if a moment didn't come |
| `power_failures_with_random_ddl` | 500 in each page format, or only in the one that `INNODB_PAGE_FORMAT` names |
| `power_failures_with_old_views` | 250 |
| `power_failures_while_the_pool_is_resized` | 250 |
| `power_failures_between_steps` | 250 |
| `power_failures_with_a_small_log` | 125 |

Before a release, or after a change in many places, run many seeds with other
settings, too, because some bugs show only with one of them. An optimised build
is much faster:

```sh
CARGO_PROFILE_DEV_OPT_LEVEL=2 TURMOIL_SEEDS=2000 INNODB_POOL_IMPL=vmcache \
    INNODB_PAGE_FORMAT=prefix INNODB_PAGE_SPLIT=old cargo test --lib power_failures
```

The buffer pools are `hash`, `vmcache` and `array`, the page formats `plain` and
`prefix`, and the splits `old` and `new`. The split only matters with `prefix`, and `new`
is its default. `power_failures_with_random_ddl` uses both, each with every other seed.
`power_failures_while_the_pool_is_resized` always uses `vmcache`.

A failure prints the seed, the check that failed and the log of the engine. The same
seed fails in the same way until the engine or the test does its I/O differently. After
such a change, search for a new seed with `TURMOIL_SEEDS`. The `finds_*` tests
leave out an fsync on purpose. They search on from their seed if it no longer
notices that; give them the new one, so that they stay fast.

A run also fails if it doesn't come to an end: after ten minutes of processor time
(a busy loop), after five minutes in which nothing has run (a deadlock), or after an hour.
A busy machine makes a run slower, but not a failure, and time in which the process is
paused doesn't count.

**Events.** The engine reports what it has done with `probe!` (`src/ut/ut0probe.rs`),
and the simulated disk reports its writes, syncs and power failures. After each life of
the engine, the rules in `src/tests/test0rules.rs` are checked against these events, so a
broken rule is found also when it does no harm. A failure shows the events that belong to
it, and `TURMOIL_TRACE=1` prints all of them. The rules are:

- A page is written only after its log is synced.
- When a commit returns, its log is synced, and so is everything that the engine calls
  durable. Recovery finds all of it.
- A checkpoint passes no change whose page is not synced. This looks at changes since the
  last start, not at those that recovery repeats.
- Purge removes nothing that an open read view may need, and no view is opened that needs
  something already gone.
- Once a shutdown has waited for the calls, only the tasks of the engine change pages. When
  it has ended, nobody does. Every test on a simulated machine checks this one at its end.

`power_failures_with_old_views` adds two tasks that keep a view open for a while and read
the tables in it again and again: they must see the same rows each time. It runs a quarter
of the seeds.

`power_failures_with_random_ddl` (`src/tests/test0sim_ddl.rs`) has other work: random
transactions with several DDL statements and changes of rows, which end with a commit, a
rollback, a dropped handle or call, or a power failure. Some tables have a foreign key to
another one. A model knows the tables, indexes, constraints and rows after each commit, and
also which statements a constraint refuses and which rows a cascade changes. After a
restart, and at times in between, the definitions, the files and all rows must match it. No
tree, page or file may be left over. It runs half of the seeds, in both page formats.

**Did it happen?** A run also counts the rare cases among its events (`CASES` in
`src/tests/test0cases.rs`): a torn page that recovery restored, a power failure during
recovery, one during a checkpoint, and a read view that is open while purge works.
Each of the `power_failures` tests adds them up over all its seeds and fails if one never came up, as the test
would then not test what it is for. That takes 40 runs: the normal local run has 40 and CI
has 300, so both check it. With fewer, the counts are only printed. The same seeds always
give the same counts, so this can fail only after a change of the engine or the test. Each
case comes up in about a quarter of the runs or more; if one is suddenly missing in all of
them, that is hardly bad luck, and the change has made it impossible.

**Crashes at chosen moments.** A random step seldom hits the short moments in which a crash
is most dangerous, such as the write of a checkpoint. `power_failures_at_moments` waits for
such a moment and cuts the power right there. The moments are in
`src/tests/test0moments.rs`; seed `n` uses moment `n % MOMENTS.len()` for all its power
failures. It runs half of the seeds. If a moment was never reached, it goes on with more of
its seeds, at most 7, and then fails.

In two of the moments the power fails after a process kill. The killed process has left log
or pages that it had not synced: the next start can read them, but they are not durable yet.

A test of its own can do the same: `Recorder::pause_at` stops the engine at an event, and
`Disk::cut_power` ends it there. See `a_crash_between_the_log_and_the_answer`.

**Between two steps.** The simulation can switch to another task only where the running one
waits. A statement that finds all its pages in memory never does, so in most runs it is over
before anything else happens. `probe!(step)` marks the places between two mini-transactions of
a statement, where it holds no latch. In `power_failures_between_steps` the seed decides
what happens there: nothing, other tasks run, some time passes, or the log is flushed and
the power fails. The disk then has the first steps of the statement and not the others. Code that
becomes a plain function needs such a probe in the loop around it.

**Missing pages.** A plain function returns when a page isn't in the pool, and is called
again later. It must have changed nothing by then. `stop_at_each_page` in
`src/tests/test0missing.rs` tests that: it calls the function again and again, and lets each
page be missing once, although it is there. It fails if the log has grown at one of these
stops. `at_random` lets pages be missing now and then, for longer tests.

**Failing disks.** `src/tests/test0errors.rs` lets operations of the simulated disk fail
(`Disk::fail`). A failed fsync behaves as on Linux: the error is reported once, the data can
still be read and counts as clean, but it never reaches the disk unless it is written again.
So these tests also start the engine again on what the page cache has, and only then cut the
power.

In a release build `probe!` expands to nothing.
`.github/check-release.sh` checks that no name of an event or of these hooks is in the
release library.

**Failed reads during DDL.** `src/api/api0fail_tests.rs` runs random transactions with
DDL on real files. Single reads fail, and some calls are dropped halfway. After each
transaction the tables, files, rows, indexes and a foreign key must be those of the last
commit.

```sh
INNODB_DDL_SEEDS=100 cargo test --lib failed_reads_meet_random_ddl   # more seeds
INNODB_DDL_SEED=17 INNODB_DDL_SEEDS=1 INNODB_DDL_TRACE=1 \
    cargo test --lib failed_reads_meet_random_ddl -- --nocapture     # one seed
```

### How to add an event and a rule

The rule "when a commit returns, its log is synced" is a good example. This is how it was
made:

1. **Describe the event** in `src/tests/test0event.rs`, above the part about recording. It
   is a struct with the facts that a check needs, not just a name:

   ```rust
   /// `Trx::commit` is done: the transaction may tell its client.
   #[derive(Debug, Clone)]
   pub(crate) struct TrxCommitted {
       pub(crate) trx: u64,
       /// The end of its commit record, if it wrote anything.
       pub(crate) lsn: Option<Lsn>,
       /// `flush_log_at_trx_commit`: with 1 the commit must be durable now.
       pub(crate) flush_mode: u64,
   }
   ```

   Look first whether the disk reports it already. What is durable must come from the disk
   (`LogSynced`, `FileSynced`), because the engine may be wrong about that.
2. **Report it** in the engine, in one line right after the fact:

   ```rust
   probe!(TrxCommitted { trx: id, lsn, flush_mode });
   ```

   A test can stop the engine here, so no lock may be held. Under a lock, write
   `probe!(locked, TrxCommitted { .. })` and, once it is released, `probe!(stop)`. In a
   release build neither the line nor its arguments exist.
3. **Write the rule** in `src/tests/test0rules.rs`, and call it in `check`. `each` goes
   through all events of one type, and `before` knows what happened earlier:

   ```rust
   trace.each(|c: &TrxCommitted, before| {
       let Some(lsn) = c.lsn.filter(|_| c.flush_mode == 1) else {
           return Ok(());
       };
       before
           .any(|s: &LogSynced| s.up_to >= lsn)
           .or_fail(|| format!("transaction {} is not durable", c.trx))
   });
   ```

   A failure shows the events that the rule has looked up. A rule that must remember
   something goes through `trace.iter()` instead, see `purge_leaves_what_views_need`. The
   trace has all lives of the engine; after an `EngineDied` nothing that was only in memory
   counts any more.
4. **Plant a bug** that breaks the rule: a variant of `Plant`, asked for in the engine
   under `#[cfg(test)]`, and listed in `opts_from_env` (one for a
   [scenario](scenarios.md#power-failures-and-schedules) needs another cfg). Here it is `CommitBeforeSync`. Add a test `a_rule_finds_*` with a
   seed that finds it. Without this nobody knows whether the rule can fail at all.
5. **Make sure that it happens.** If the case is rare, count it in `CASES`
   (`src/tests/test0cases.rs`). If a random power failure hardly hits it, add a `Moment`.
6. Run `power_failures` with `TURMOIL_SEEDS=300`, and `.github/check-release.sh`, which
   finds the names of new events and planted bugs by itself. An event must not change what
   the engine does: the hash that each seed prints stays the same.
7. Name the test in the [catalogue of
   scenarios](https://github.com/inno-rs/inno-rs/blob/main/docs/design/simulation-scenarios.md).

If the rule finds a bug of the engine, keep it as an ignored test `bug_*` with its seed
until it is fixed.

### What the simulation does not cover

Scenarios can use the same machine, see [Power failures and
schedules](scenarios.md#power-failures-and-schedules).

The simulation does not cover the thread pool and `io_uring` I/O, or several
threads at once. The vmcache pool runs only in
`power_failures_while_the_pool_is_resized`.

The ignored tests `bug_*` show known bugs of the engine. Whoever fixes one removes the
`#[ignore]` and gives the test a name that says what holds now.

## Rules

- **Tests must pass in parallel.** `cargo test` runs tests on many threads, and
  that is the configuration CI enforces. A test that needs `--test-threads=1` is
  broken. The usual causes and fixes:
  - *Fixed file names* (`/tmp/ibdata1`): use `tempfile::tempdir()` and put every
    file for the test inside it.
  - *Global state* (statics, `ctor`, process-wide singletons): pass an engine
    context explicitly; this is one reason the rewrite removes global singletons.
  - *Timing*: never `sleep` to wait for a background task; wait on an explicit
    signal or LSN.
- **Deterministic randomness.** Randomised tests take a seed (print it on failure)
  and use `rand_chacha` so failures can be reproduced.
- **Commit proptest regressions.** When a `proptest!` test fails, proptest
  writes the shrunk failing seed to `proptest-regressions/<module path>.txt`
  next to the crate's `Cargo.toml` (for the `innodb` crate, the repository
  root's `proptest-regressions/`). These files are source: commit them in the
  PR that fixes the failure, never delete or edit them by hand, and never add
  them to `.gitignore` (the root `.gitignore` explicitly un-ignores them).
  proptest replays every saved seed before generating new cases, so a fixed
  bug stays covered. A regression file whose test was renamed or removed is
  moved or deleted together with that test. Prefer also turning an
  interesting seed into a named deterministic test.
- **No hidden I/O.** A unit test for `page` or `rem` should not touch the file
  system; build a frame in memory.
- **Assert on bytes for format code.** For anything written to disk, assert the
  exact bytes (with `pretty_assertions` for readable diffs), not just
  round-tripping through our own reader — a reader and writer can be consistently
  wrong.
- **A test thread has a stack of 16 MiB**, because `.cargo/config.toml` sets
  `RUST_MIN_STACK`. In a debug build, a call of the C interface with less than
  4 MiB runs on a new stack and never takes its short way. If you start the
  program of a test without Cargo, set the variable yourself. A test of a small
  stack makes a thread of its own.
- **Regression tests first.** When fixing a bug, add the failing test in the same
  PR.

## Shuttle tests

[Shuttle](https://github.com/awslabs/shuttle) runs a test many times and decides
itself, at every lock, atomic and `.await`, which task goes on. It finds races
that a normal test meets only by luck, and it can repeat the schedule that
failed. `loom` tries every schedule and is used for the page latch and for the
eviction of `ArrayPool`. Shuttle tries random ones, so it also works for larger
parts, but a test that passes proves less. So far it covers:

- the lock table: `src/lock/lock0lock_shuttle_tests.rs`;
- read views, reads as of an LSN and purge:
  `src/read/read0read_shuttle_tests.rs`, see [below](#transactions-and-purge);
- the insert buffer: `src/ibuf/ibuf0shuttle_tests.rs`, see
  [below](#insert-buffer);
- changes of tables: `src/api/api0shuttle_tests.rs`, see [below](#ddl);
- the waking of the thread that serves an `io_uring`:
  `src/os/os0uring_shuttle_tests.rs`;
- the latches of the indexes: `src/mtr/mtr0latch_shuttle_tests.rs`;
- the log: `src/log/log0log_shuttle_tests.rs`;
- the page latches, the flush list, the doublewrite buffer, eviction and dropped
  tablespaces: `src/buf/pool/shuttle_tests.rs`;
- searches and scans of a B-tree during splits and merges:
  `src/btr/btr0shuttle_tests.rs`;
- the allocation of pages in a tablespace: `src/fsp/fsp0shuttle_tests.rs`. The
  last four are described [below](#log-buffer-pool-and-b-tree).

**Run.** The tests exist only under a cfg of their own. Normal builds don't use
or download Shuttle. The separate target directory keeps your normal build, and
optimizing the dependencies makes the tests about five times as fast.

```sh
shuttle_test() {
    RUSTFLAGS="--cfg innodb_shuttle" CARGO_TARGET_DIR=target/shuttle \
        cargo test --config 'profile.dev.package."*".opt-level=2' \
        -p inno-rs --lib "$@"
}
shuttle_test shuttle_tests                              # one to two minutes
SHUTTLE_ITERATIONS=1000000 shuttle_test shuttle_tests   # a longer run
```

`SHUTTLE_ITERATIONS` is the number of schedules for each test and each scheduler. By
default it is 20,000 for the lock table and between 500 and 10,000 for the other tests,
which are slower.
Every test runs with two: one picks the next task at random, the other (PCT)
switches tasks only a few times, which finds other bugs.

**Replay.** A failed test prints `failing schedule:` and a long string. Give it
back to the same test, and it runs only that schedule:

```sh
SHUTTLE_REPLAY=9102... shuttle_test deadlocks_and_timeouts -- --nocapture
```

If the string is too long for the shell, write it into a file and give
`SHUTTLE_REPLAY` the name of that file.

The string fits only the code that printed it. After a change that adds or
removes a lock or an `.await`, search for a new one. Keep a bug that was found as
a small test of its own, not as a string.

**Check the replay.** A replay only shows the bug again if everything comes from the
schedule. With `SHUTTLE_CHECK_REPLAY=1` each schedule runs twice, with other addresses on
the heap the second time, and a test fails with "possible nondeterminism" if the two runs
differ. Use it for a new test, or if a replay sometimes ends with "scheduled task is not
runnable". A few schedules are enough:

```sh
SHUTTLE_CHECK_REPLAY=1 SHUTTLE_ITERATIONS=30 shuttle_test my_test
```

**Write.** Wrap the test in `check` from `src/tests/test0shuttle.rs`, or in `check_n` if a
schedule takes long:

```rust,ignore
#[test]
fn my_test() {
    check(|| {
        block_on(async {
            // Start tasks with shuttle_tokio::task::spawn, wait for them, and
            // assert what must be true in every schedule.
        })
    });
}
```

- The tested code takes its locks, atomics and timers from `src/ut/ut0sync.rs`,
  which switches them. Shuttle doesn't see a `std`, `parking_lot` or `tokio` type
  that is used directly. The test then misses schedules without saying so, or
  hangs if a task waits on such a type.
- Create everything inside the closure. A `static` or `thread_local!` keeps its
  value from one schedule to the next, and then a replay may not fail.
- Take random numbers from `shuttle::rand`, so that a replay repeats them. Nothing may
  depend on the order of a `HashMap` or on an address: give a buffer pool one bucket
  for its latches (`lot_buckets`) and one shard for its pages (`hash_shards`). See "Check
  the replay" above.
- There is no clock. A timeout ends when the test calls
  `shuttle_tokio::time::trigger_timeouts`, usually from a task of its own.
- Atomics behave as if every access were `SeqCst`. Shuttle doesn't find an
  `Ordering` that is too weak.
- A task that waits for ever is reported as a deadlock, so a test without
  timeouts also checks for lost wakeups.
- A plain function that has to wait blocks its thread with `block_thread_on`. Shuttle runs
  others meanwhile. Without Shuttle, a latch that is waited for in this way
  (`PoolCore::latch_blocking`) panics on a runtime with one thread, and names the page and its
  holder: nobody else could run, and the test would hang.

- Check how long a reader or a background task waits before it starts. If it is
  always done before the interesting part, a test passes and says nothing.

**Prove that it finds something.** The tests named `planted_...` switch on a bug,
expect another test to fail, and replay the schedule that was printed.
`assert_bug_is_found` does all of that. The bug itself is a few lines in the engine
under `#[cfg(all(test, innodb_shuttle))]`, which ask `bug_is_planted`.
The schedules are random, so the search for a planted bug goes on for many more of
them than the test itself runs. A deadlock can also show as "exceeded max_steps",
because a task that waits with a time-out goes on running.

### Transactions and purge

The transactions, undo logs, history lists, read views and purge are the real ones,
on a real buffer pool that only counts LSNs. The table is a map behind a latch, in
place of the leaf page of a clustered index. Two writers insert, update and delete
one row each and commit at the same time, in two rollback segments.

| Test | Checks | Planted bugs |
|---|---|---|
| `views_meet_commits` | A view as of `L` sees the commits up to `L`, also those still in progress | No wait for the rollback segments. A transaction leaves the list after it has released its segment |
| `floor_meets_commits` | The history floor only moves up, while commits get into the commit log out of order | None in the repository |
| `views_meet_purge` | Purge keeps what every open view needs. A view is refused only below the floor | Purge copies the oldest view, as 1.0.6 does. The floor moves after the purge view is published |
| `older_views_meet_purge` | The same for a view as of an older LSN that is opened after one of now | None in the repository |
| `copied_views_meet_purge` | Views that are copies of an earlier one see all commits that had returned, and purge keeps what they need | The end of a transaction isn't counted, or only after others can see it. A transaction gets its id before its place in the list. Purge looks into the slots before it has the mutex |
| `a_copied_view_meets_one_commit` | The same, while the only transaction that the copy doesn't see commits | The view is compared before the slot is locked for the copy. Purge doesn't look into one of the slots |
| `a_copied_view_meets_its_first_creator` | The copy of a view that a transaction with an id has opened doesn't see the changes of that transaction | The view that is kept for copies is the one of its creator |
| `late_ids_meet_purge` | Transactions that read before their first change see their own changes, and otherwise the same as before | The view doesn't learn the id |
| `rows_read_ahead_meet_own_changes` (`src/trx/trx0trx_shuttle_tests.rs`) | The rows that a scan has read ahead are only used if they have all changes of statements that had returned, while another task runs statements of the same transaction | The scan doesn't look whether a statement runs |
| `remembered_checks_meet_changes` (`src/trx/trx0trx_shuttle_tests.rs`) | A cursor that remembers that everything was in order (`src/trx/trx0changes.rs`) doesn't go on once a change has returned | The number is raised before the change |
| `undo_reads_meet_purge` | A read without a view of its own finds the older version or none, while purge frees the undo log and another transaction uses its page | None in the repository |
| `purge_meets_commits` | Purge reads the logs of all rollback segments in the order of their numbers and overlooks none. In the end the length of the history is zero | A commit counts its log in the history after others can see it. A transaction leaves the list before its log is in the history. At the end of a list, purge notes that it has read all after it has released the page of the last log. Purge chooses a log its view doesn't see yet, as 1.0.6 does |
| `purge_gets_each_record_once` | Purge gets every record of the undo logs once, while new logs are written behind the one it reads | Purge takes the end of the page for the end of the log. The number of the oldest log can be seen before its place. |
| `purge_meets_a_commit_on_the_same_pages` | Purge goes from one log to the next, and a commit latches the same two pages in the other order. Neither waits forever | Purge keeps the page of a log while it waits for that of the next one |
| `views_meet_retention_and_trim` | What the retention promises stays readable while it changes and history is trimmed | None in the repository. It found a real one, now covered by `new_retention_keeps_what_is_left` |

Not covered:

- the B-tree and secondary indexes, the removal of real records by purge, and
  rollbacks, which the tests of the rows below have;
- prepared transactions, recovery and the views of cursors;
- waits for the log and the disk, because this pool has neither.

### Rows

The table, its trees, the record locks, the transactions and purge are the real ones,
on the same buffer pool. A leaf has room for few rows, so that changes split and merge
pages all the time. All transactions work on a few rows next to each other.

| Test | Checks | Planted bugs |
|---|---|---|
| `record_locks_meet_splits_and_merges`, `…_of_prefix_pages`, `…_of_truncated_pages` | Rows and gaps that a transaction has locked stay as they are, no committed update is lost, and everybody who waits for a lock gets it, while others split and merge the pages | A split loses the requests that wait. A split or a merge opens a locked gap. A transaction that has committed gets a lock. A cursor goes on at its old place on a changed page |
| `views_meet_purge_and_rollbacks`, `…_in_prefix_pages`, `…_in_truncated_pages` | A transaction sees the same rows each time, through both indexes, and as they were committed. In the end purge has removed all old versions and nothing else | A new index entry doesn't raise the highest transaction id of the page. A read releases the page before it builds the old version. Purge removes an entry that a later version has again, or a row that was inserted again |
| `purge_meets_a_value_that_comes_back` | Purge looks again whether an index entry is needed when it tries a second time | The second try doesn't look again |
| `purge_meets_the_rollback_of_a_value` | A rollback and purge leave no old index entry | The rollback doesn't look again after the row is back |
| `record_locks_meet_a_tree_that_becomes_lower`, `…_of_prefix_pages_…`, `…_of_truncated_pages_…` | The same as the first test, while the tree gets a new root and loses it again | The locks at the end of a page are lost when it is lifted |
| `statements_wait_between_two_indexes`, `…_in_prefix_pages`, `…_in_truncated_pages` | An insert or update that waits for a lock in one index goes on there. A unique secondary index refuses a value only if a row has it, and in the end all indexes agree | A statement skips the index it waited in. An update begins again after a wait |
| `an_implicit_lock_meets_the_end_of_its_transaction` | Two transactions want a row while the one that has inserted it commits or rolls back. Each gets it in turn, and no lock is left | The commit releases the locks while its transaction is still in the list. A transaction that has committed gets a lock |
| `views_and_locks_meet_values_that_are_being_stored` | Nobody sees a row whose large value isn't stored yet | A locking read overlooks who has the row. The lowest id of a transaction that can be active is one too high |

Not covered:

- isolation levels other than REPEATABLE READ;
- pages that leave the pool, except in the tests of the insert buffer below.

### Insert buffer

Inserts into a secondary index are buffered for leaves that are not in the pool. In
these tests the pool is too small for all pages, the insert buffer is the real one, and
the disk is the one of the next section. In the end, the index is compared with the rows
that were inserted, because a lost entry shows nowhere else.

The tests with prefix pages also run with truncated pages, as `…_of_truncated_leaves`,
`…_truncated_page` or `…_truncated_pages_…`.

| Test | Checks | Planted bugs |
|---|---|---|
| `inserts_meet_reads_of_their_leaves`, `…_of_prefix_leaves` | Whoever reads a leaf finds the rows that were buffered for it | An insert doesn't look again whether the page has come. It marks the page while it has no latch in the insert buffer. The page can be used before its entries are merged |
| `merges_meet_reads`, `…_of_prefix_leaves` | The background merge and the reads of the same pages apply every entry once | The background merge deletes the entries of a page that is being merged |
| `pages_are_used_again_during_merges`, `prefix_pages_…` | An index that gets the pages of a dropped one doesn't get its entries, and a page is only merged by one task at a time | The old entries stay. A page that is used again loses its entries while another task still merges them |
| `gaps_stay_locked_without_their_page`, `…_prefix_page` | An insert into a locked gap waits, also when the page isn't in the pool. A locking read finds only committed rows | The insert doesn't look at the locks. A merge doesn't raise the highest transaction id of the page |
| `a_space_is_dropped_during_merges`, `a_space_with_prefix_pages_…` | A tablespace is dropped while others merge its entries. Nobody fails for that, and no entry is left | The drop doesn't wait for merges, or leaves entries. A read deletes the same entries as the drop |
| `inserts_meet_a_full_insert_buffer`, `…_of_prefix_leaves` | Inserts wake the background merge, which merges the entries of others, and nobody waits for ever | An insert merges while it still has its page of the insert buffer. The insert buffer has no free pages left |
| `a_space_is_dropped_while_the_insert_buffer_is_full` | An insert doesn't fail because of the entries of others | It merges them itself |
| `inserts_meet_reads_of_compressed_leaves`, `merges_meet_…` | The same as with other leaves, and the free bits promise no more room than a compressed page has | After a merge they promise the most there is |
| `reads_fail_during_merges` | A tenth of the reads fails, also while pages of the insert buffer are merged. Whoever reads a leaf gets an error or all its rows, nothing is lost, and the engine never stops | The failure is hidden. The page leaves the pool without the rows it has got. Its free bits promise too much. A page is read after the first change |
| `segments_meet_the_insert_buffer` | The insert buffer gets pages and gives them back while others create and free segments in the system tablespace. Nobody waits for ever | None now. A step only tries its latches, so a wrong order of them harms nobody |
| `inserts_meet_the_entries_of_a_damaged_table` | An insert doesn't fail because the entries of others can't be merged | It merges them itself |

Not covered:

- writes that fail.

### DDL

These tests call the API of the engine, and everything below it is real, on a buffer pool
that only counts LSNs. All tables are in the system tablespace, so the pages that a DDL
frees soon belong to another table. There are no background tasks. The tests run purge and
the freeing of dropped tables themselves.

| Test | Checks | Planted bugs |
|---|---|---|
| `purge_meets_ddl` | Purge removes the old versions of a table that is dropped, truncated or renamed, or gets or loses an index. It changes no page of another table | Purge doesn't hold the dictionary latch. It uses the table that it found before it waited for the latch |
| `purge_meets_a_load` | Purge removes the old versions of a table that isn't in the cache and that somebody else is loading | Purge finds the table before its indexes are loaded |
| `opens_meet_ddl` | Whoever opens a table during a `DROP` or `RENAME` doesn't find it, or its trees stay until it is closed | A handle is counted after the lookup, in a second step |
| `opens_meet_the_drop_of_a_queued_table` | Nobody finds a dropped table whose trees are freed in the background | |
| `reads_meet_a_truncate` | A cursor from before a `TRUNCATE` finds all rows, none, or gives an error | A cursor stays on the old trees, which are freed although it has the table open |
| `cursors_meet_two_truncates` | Cursors from before a `TRUNCATE` go on while there is another one. In the end all old trees are freed | A cursor keeps its handle on the table between the two |
| `past_reads_meet_a_truncate` | The same for reads as of a past LSN through a secondary index. They find all rows of then, or the error that the history is gone | The same. Somebody opens the new table before the `TRUNCATE` has finished it |
| `cascades_meet_ddl` | A delete goes on to the rows of a child table that is dropped or renamed meanwhile | |
| `table_locks_meet_a_drop` | The trees of a dropped table stay while somebody waits for a lock on it | Whoever frees them doesn't see who waits |
| `an_open_meets_the_latch_of_its_transaction` | A transaction opens a table while another task takes the schema latch for it. Nobody waits for ever | The open waits for the dictionary mutex that its own transaction has |
| `statements_of_a_transaction_take_turns` | Two tasks insert rows in one transaction, and a third statement of it fails. Only that one is undone | The statements don't wait for each other |
| `others_meet_an_index_drop` | An index is dropped, and the transaction commits, rolls back all or a part, or drops the call. Meanwhile purge, readers, writers, the creation of an index and the background task run. In the end every index has the rows of the table and nothing else, and no tree is left | The effect of a dropped call stays |
| `purge_meets_an_index_drop` | Purge removes the entries of a dropped index until the commit, and never works in its freed tree | Purge leaves the entries of a dropped index alone. The index leaves the cache without the dictionary latch |
| `an_undone_ddl_meets_an_index_drop` | The tree of a dropped index stays while a cursor on the table is open, also if another DDL loads the table again | The open cursors are not looked at |
| `others_meet_an_undone_ddl` | Two sessions create, rename or drop a table or create an index, and commit it, undo it or drop the call. Others see nothing that isn't committed, and nothing is left of what was undone | Others find a table that isn't committed. The effect of a dropped call stays |
| `purge_meets_an_undone_index` | The creation of an index is undone, with the shared schema latch or without, while purge works on the table. Its tree stays as long as purge uses it, and nobody waits for ever | The rollback is content with the shared latch |
| `loads_meet_ddl` | Nobody has loaded the tables, and the pool is full. Lookups, a DDL and foreign key checks don't wait for each other in a circle | Whoever loads a table takes the dictionary latch after the mutex |

Not covered:

- tables with a file of their own;
- `DROP DATABASE`, which needs a clock.

### Log, buffer pool and B-tree

The log and the buffer pool are the real ones. The disk is in memory
(`src/tests/test0shuttle_disk.rs`). It knows which writes a power failure would keep:
an fsync covers only the writes that ended before it began. It also fails the test if
two writes to one place overlap, if an older page replaces a newer one, or if a page is
written home without a durable copy in the doublewrite buffer. The rules of the
simulated power failures are checked here too.

| Test | Checks | Planted bugs |
|---|---|---|
| `commits_are_durable` | A commit returns when its log and all log before it are synced, also when the log buffer is full | A commit doesn't wait for a write in progress. The flushed LSN is too high. What was appended during a write is lost. A group that waited for room is not appended |
| `waiters_wake_up` | Who waits for an LSN wakes up | The LSN is only sent to those who wait already |
| `log_wraps_during_checkpoints` | The log goes round during checkpoints, and the checkpoint never goes back | A checkpoint that waited writes its old LSN |
| `pages_are_written_in_order` | The log is written before the page, a checkpoint passes no dirty page, a page is written once at a time, and no change is lost | The page is written before its log. The checkpoint goes too far. A page counts as clean before the fsync, or although it was changed again. Two batches write one page. The doublewrite block is given back too early |
| `a_page_is_changed_while_it_is_written` | No checkpoint passes a change that the write of the page came too early for, also if the write fails | The page counts as unchanged up to its last change. It is on no flush list for a moment |
| `a_full_disk_stops_some_pages_of_a_batch` | The copies of all pages that a batch couldn't write stay until these pages are durable, and once there is space everything is written | Only the first of them keeps its copy. They are kept with the block that doesn't have their copies. The second block of a batch is written after the fsync |
| `a_wait_for_a_preflush_ends` | Whoever waits for the batch that the log's margin has in the background is woken at its end | It wakes them before it says that it has ended |
| `evicted_pages_come_back` | A page that was evicted has all its changes when it is read again | A page is evicted although it is dirty |
| `a_frame_gets_another_page_before_its_latch` | A page that is found without a pin is the right one, even if its frame gets another page before the latch | The page isn't compared again once the latch is there |
| `a_page_comes_without_its_reader` | A page comes into the pool although whoever has asked for it gives up, and the others who wait get it | The task that goes on with the read isn't polled after the first poll, which was on the thread of the reader |
| `a_pinned_page_stays` | A page that somebody has pinned stays in its frame | A page is evicted without a look at the pin |
| `batches_share_two_blocks`, `a_cancelled_batch_leaves_no_block_locked` | Every batch gets a doublewrite block, and has it for itself | A batch waits for one block only |
| `a_created_page_is_not_read` | After a page is created, nobody sees the old one | The old bytes stay |
| `a_tablespace_is_dropped_during_flushes` | Nothing of a dropped tablespace is written or stays in the pool | The drop doesn't wait for a write. Pages can still be read |
| `a_pool_is_resized_while_it_is_used` | A pool grows and shrinks while others need frames. No change and no descriptor is lost, and the size is that of the last resize that has ended | A shrink that fails keeps what it has taken |
| `a_dropped_shrink_wakes_a_reader`, `a_shutdown_ends_a_shrink` | A shrink that ends early gives its frames to those who wait. After a shutdown nothing is written | It wakes nobody. A shutdown lets the shrink go on |
| `latches` | No page latch is held twice, and nobody waits for ever, with cancelled waits and evictions | A cancelled waiter wakes nobody. An eviction wakes nobody. The waiter bits of another page are cleared |
| `blocking_latches` | The same without cancelled waits and evictions, while some of those who wait block their thread | The last reader wakes nobody |
| `scans_meet_splits_and_merges` | Scans in both directions see every row once and in order, and no latch order leads to a deadlock | The left page is latched last. A scan releases a page too early, or skips new rows |
| `scans_meet_a_tree_that_becomes_lower` | The same, while the last leaf is lifted into the root and the root is raised again | A search holds nothing on its way down |
| `tasks_allocate_pages_in_one_space` | No page of a tablespace is given to two tasks, and the lists of the space agree in the end | A page isn't marked as used. The space being latched too late harms nobody, because a step only tries its latches |
| `searches_and_scans_meet_unfinished_splits` | While [splits](https://github.com/inno-rs/inno-rs/blob/main/docs/design/blink-split.md) of the prefix format are half done or were left behind, and pages are merged, searches find every key, scans see every row once and in order, and high keys, links, node pointers and flags agree. One task can finish all splits | A search doesn't look at the high key. The new page doesn't inherit the flag. The flag is cleared on the wrong page, or lost in a merge. The allocation of a page latches the root. A cursor that turns round skips rows |
| `a_stored_position_meets_a_page_of_another_index` | Whoever goes back to a stored position doesn't wait for ever if its page belongs to another index by now | It waits for that page |
| `inserts_meet_a_root_that_is_raised` | Two inserts share a root that is a leaf, and one of them raises it. Meanwhile, cursors are opened at both ends of the tree | None. It failed before the search looked at the level again |

Not covered:

- `ArrayPool` and `VmPool`, which can't run under Shuttle;
- compressed pages, read-ahead by itself and the background flusher;
- I/O errors, and most cancelled calls.

## Isolation checks

`harness/tests/isolation.rs` runs random transactions of all four isolation levels in
several threads on eight rows. Every statement is recorded with its result and the time
before and after it. A checker (`harness/src/isolation`) then decides from this record
alone whether the engine kept its promises. Every written value is unique, so a read
says which write it saw.

```sh
cargo test -p harness --test isolation                  # under a minute
INNODB_ISOLATION_SECONDS=300 cargo test --release -p harness --test isolation \
    concurrent -- --nocapture                           # 300 seconds per key format
INNODB_TEST_SEED=7 cargo test -p harness --test isolation
```

With the feature `c-oracle` the C library is judged as well.

A failure prints what is wrong, the statements of the transactions involved, and the seed
of the round. The seed repeats what each thread does, but not the timing, so a rare
failure may need many runs. The printed statements are the better start for a small test.

**How it decides.**

- *Order of writes.* A written row stays locked until its transaction ends. So of two
  transactions that wrote a row, one must have ended before the other wrote, and the
  clock shows which. If it doesn't, that is a dirty write.
- *Snapshots.* Each commit and each snapshot happened at one moment during its
  statement. A read of a version puts the snapshot after the commit of that version and
  before the commit of the next one. The checker looks for moments that fit all of this.
  If there are none, it prints a shortest chain of facts that contradict each other. This
  finds every read that no snapshot explains, whatever the anomaly is called.
- *Time.* Statements that overlap in time prove nothing about their order. The checker
  doubts the engine only if no possible order explains the record.

**What is checked.** The levels are not those of the textbook. RU, RC, RR and S are READ
UNCOMMITTED, READ COMMITTED, REPEATABLE READ and SERIALIZABLE.

| Check | RU | RC | RR | S | Why |
|---|---|---|---|---|---|
| No dirty write (G0) | yes | yes | yes | yes | Writes lock the row until the end: `lock_release_off_kernel` is only called by the commit or rollback (`trx0trx.c`) |
| A write works on the newest row, and fails only if that is missing or there | yes | yes | yes | yes | The harness looks for the row with an X lock, and only reads without a lock use the snapshot (`row_search_for_client`) |
| A failed insert locks the row that was there | yes | yes | yes | yes | `row_ins_duplicate_error_in_clust` takes an S lock |
| A failed update or delete locks the gap | yes | no | yes | yes | Next-key locks, but not with RC (`row0sel.c`, and `lock_rec_inherit_to_gap` in `lock0lock.c`) |
| No value that nobody wrote, no mix of two rows | yes | yes | yes | yes | A record is read under the latch of its page |
| Reads see the newest state, committed or not | yes | – | – | – | `row_search_for_client` skips the snapshot with RU |
| No read of rolled back (G1a) or intermediate (G1b) values, no circular reads (G1c) | no | yes | yes | yes | The snapshot has only what was committed (`read_view_open_now`) |
| Own changes are seen, also after a rollback to a savepoint | yes | yes | yes | yes | `read_view_open_now` does not count its creator as an open transaction |
| One snapshot for all reads: no non-repeatable read, phantom or read skew | no | yes | yes | yes | The first statement of any kind opens the view (`ib_create_cursor`), and `trx_assign_read_view` keeps it until the end, also with RC |
| Lost update and write skew between a plain read and a later write | allowed | allowed | allowed | allowed | Plain reads take no locks, not even with S (`ib_create_cursor` sets `LOCK_NONE`), and nothing compares the snapshot with the row that is written. They are only counted |

A plain scan of a secondary index with RU can miss a row that moves, or see it twice, so
there only the rows it returns are checked. While a long value of the newest version is still
being stored or freed, a read with RU gets the version before, or no row if there was none.
1.0.6 can return the first 768 bytes of such a value.

**What it can't see.** Locking reads, unique secondary keys, tables with other keys, and
crashes are not part of the test. If a row was missing, the read doesn't say which of
several deletes it saw. The checker then uses only what is true for all that are possible
(`open` in the output). And it judges only what happened in a run: a race that needs rare
timing can be missed.

`mistakes_are_found` shows that it works. It puts a careless engine in front of ours,
which sometimes reads the newest row, reads uncommitted rows or forgets an update, and
the checker must notice each. `harness/src/isolation/tests.rs` has a small history for
each anomaly.

## The scenario catalogue

[`docs/design/simulation-scenarios.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/design/simulation-scenarios.md)
lists the situations in which operations, threads and failures can meet, the rule
that must hold in each, and whether a test covers it. A change to locking, logging,
flushing, recovery, purge, page changes or DDL also updates the catalogue:

- Add a scenario for every new situation, for example a new wait, a new write or a
  new step between two mini-transactions.
- When a test covers a scenario, name the test there and change its coverage. It
  counts as covered only if the test makes the situation happen on purpose and would
  notice a mistake.
- Remove a scenario only if it can't happen any more.

## Slow tests in full

Some slow library tests do less in a normal run, so that it stays short. With
`INNODB_FULL_TESTS=1` they do everything:

| Test | Normal run | Full run |
|---|---|---|
| Crash tests of the pools (`crash_recovery_on_the_*_pool`) | two seeds for each format | six seeds for each format |
| Models of past reads (`api0lsn_model_tests`) | one seed for each combination | two seeds for each combination |
| `backward_locking_scans_meet_changes` | one key format for each pool, 12 rounds | both key formats, 25 rounds |
| `ibuf_survives_restart` | one key format for each pool | both key formats |
| `typed_and_normalized_databases_agree` | 16 seeds | 32 seeds |
| Tests of dropped calls (`api0cancel_tests`) | search a part of the rows of a large table | search all rows |
| `changes_do_not_follow_prev` | sets the wrong links every 200 changes | every 20 changes |
| Trees of four levels and more (`row0levels_tests`) | three page formats, three tasks, a small pool | all page formats and compressed sizes, one and three tasks, a small and a large pool |

CI runs them in full on `main`, in the job `power-failures`. Do the same before you
merge a change to what they test. A new test that is too slow for the normal run asks
`full_tests()` in `src/tests/test0utils.rs`.

`row0levels_tests` lets trees split and merge on all levels, and then compares all rows with
a model. After a large change of the B-tree, also run it with other seeds and more rows:

```sh
INNODB_FULL_TESTS=1 INNODB_LEVELS_SEED=2 INNODB_LEVELS_ROWS=1000 cargo test --lib row0levels
```

## Tests with io_uring

The engine uses the thread pool for its I/O unless the setting `io_backend` says
otherwise, and so do the tests. `INNODB_IO_BACKEND` in the environment changes that for
all of them, except those that bring a backend of their own, like the simulation:

```sh
INNODB_REQUIRE_URING=1 INNODB_IO_BACKEND=io_uring cargo test --lib
```

If the system forbids `io_uring`, the engine takes the thread pool, and the tests of the
backend (`src/os/os0uring_tests.rs`) are skipped. With `INNODB_REQUIRE_URING` they fail
instead, so that nobody mistakes such a run for a test of the ring. CI sets both in the job
`io-uring`. It runs the tests of the backend, `api0_tests`, those that kill a process, and
those of the C ABI.

## Useful commands

```sh
cargo test buf::                   # tests under a module path
cargo test -- --nocapture          # show output
RUST_LOG=debug cargo test fsp::    # tracing output (tracing-subscriber, env-filter)
cargo test --lib crash_recovery -- --nocapture   # crash tests, with their summaries
cargo test --lib concurrent_transactions -- --nocapture
INNODB_FULL_TESTS=1 cargo test --lib            # the slow tests in full

# The original 1.0.6 programs on the C library and on ours (needs the
# oracle submodule; slow, so the per-program tests are #[ignore]d).
cargo test -p innodb-capi-ctest --features c-oracle --test original_programs -- --ignored
```

The tests of the library need a debug build, because some of their helpers only exist
with `debug_assertions`. `cargo test --release` doesn't compile them.

## What the tests reach

`.github/coverage.sh` builds the tests of the library, the harness and the C ABI with
the coverage counters of the compiler, runs all of them, and lists the code that none of
them reaches. It needs Linux, Python and the LLVM tools of the toolchain, and it leaves
out the tests that compare with the original C code.

```sh
rustup component add llvm-tools
.github/coverage.sh
```

It takes about 15 minutes on 24 cores. `COVERAGE_JOBS` limits the number of tests that
run at the same time, `CARGO_BUILD_JOBS` that of the compilers, and `COVERAGE_DIR` names
another build directory than `target/coverage`.

The script prints a table with the covered lines, regions and functions of each module.
A region is a piece of code that always runs as a whole, so an unused `return Err(..)`
or `?` counts, even if its line ran. `report/gaps.txt` in the build directory has the
table too, and below it the functions that no test calls, the branches that no test
takes, and the errors that no test passes on. `report/failed.log` has the output of
failed tests, and `report/lcov.info` the counts of the lines, which CI uploads.

Two things to know when reading the lists:

- A process that a test kills leaves no counts, so code that runs only there looks
  unused. That concerns `harness/tests/engine_crash.rs` above all.
- A covered line has run, but that doesn't mean that a test would notice a mistake in
  it. Plant one to find out.
