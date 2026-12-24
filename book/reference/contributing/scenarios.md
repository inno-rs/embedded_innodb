# Scenario tests

A scenario is an end-to-end test that reads like a story: what is given, what
happens, and what must be true afterwards. It is written in Rust with the words of
`harness::scenario`. The tests are in `harness/tests/scenarios.rs`.

## An example

```rust
use harness::scenario::*;

fn accounts() -> Table {
    table("accounts")
        .column("id", Int)
        .column("owner", Text(20))
        .column("balance", Int)
        .primary_key(["id"])
        .index("by_owner", ["owner"])
}

#[test]
fn a_second_update_waits_for_the_first() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("two updates of one row are made one after the other")
        .given(accounts().rows([(1, "Ada", 100)]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(ben.updates("accounts", 1, (1, "Ada", 70)).has_to_wait())
        .when(ana.commits())
        .then(ben.continues())
        .then(the_table("accounts").has([(1, "Ada", 70)]))
        .run();
}
```

If a step does not go as expected, the test fails with the story up to there:

```text
a reader keeps its view while somebody else commits   [innodb, normalized keys]
  given  accounts with 2 rows
  when   ana begins (repeatable read)             ok
  when   ben updates accounts 1                   ok
  then   ana sees accounts 1                      FAILED
           expected (1, "Ada", 100)
           found    (1, "Ada", 80)
```

## Running scenarios

```sh
cargo test -p harness --test scenarios
cargo test -p harness --test scenarios a_reader -- --nocapture     # one, and where it ran
INNODB_KEY_FORMAT=typed cargo test -p harness --test scenarios     # one key format
cargo test -p harness --features c-oracle --test scenarios         # also the C library
```

`run` plays the same steps on the reference model, on our engine in every key format,
and with the feature `c-oracle` on the original C library. Some engines can't play every
scenario. They skip it, and the output says so:

| Engine | Skips |
|---|---|
| Model | scenarios in which somebody waits for a lock, because it has no locks, truncates a table, or reads [the past](#the-past) |
| C library | scenarios in which somebody waits, because its API does not tell who, scenarios with a crash, and those that read the past |

`.fails_on_the_c_library(why)` also skips the C library, for a scenario that shows a bug
of 1.0.6.

Our engine and the C library run in child processes, which are the test binary started
again with the same test. The code of the test before `.run()` therefore runs several
times, and must build the same scenario each time.

## The words

**The scenario.** `scenario(title)` starts one, `.given(…)`, `.when(…)` and `.then(…)`
add steps, and `.run()` plays it. The three words only differ in the report. The compiler
warns if `.run()` is missing.

**Tables.** `table(name)` with `.column(name, type)`, `.primary_key([…])`,
`.index(name, […])`, `.unique_index(name, […])`, `.prefix_index(name, column, length)`,
`.row_format(format)` (`Redundant`, `Compact`, which is the default, or `Dynamic`) and
`.rows([…])`. The types are `Int` (8 bytes, signed), `Text(length)` and `Blob`. Columns outside the primary key may be NULL.
As in 1.0.6, negative keys sort after positive ones.

**Rows and keys** are tuples of numbers, strings, `Vec<u8>` and `NULL`. A key of one
column needs no tuple. If the rows of a list have different types in a column, write them
with `row!`: `[row![1, "Ada"], row![2, NULL]]`. An empty list is `NO_ROWS`.

**Sessions.** `session(name)` or `sessions([…])`. Each session has a connection of its
own.

| Word | Meaning |
|---|---|
| `ana.begins(level)` | begins a transaction: `ReadUncommitted`, `ReadCommitted`, `RepeatableRead` or `Serializable` |
| `ana.commits()`, `ana.rolls_back()` | ends it |
| `ana.sets_savepoint(name)`, `ana.rolls_back_to(name)` | a savepoint, and undoing what came after it |
| `ana.inserts(table, row)` | inserts a row |
| `ana.updates(table, key, row)` | puts a whole row in the place of the one with this primary key |
| `ana.deletes(table, key)` | deletes the row with this primary key |
| `ana.truncates(table)` | removes all rows at once; not possible inside a transaction |
| `ana.sees(table, key, row)`, `ana.sees_nothing(table, key)` | reads by the primary key |
| `ana.finds(table, index, key, rows)` | reads by a secondary index; the key may be only its first columns |
| `ana.sees_all(table, rows)`, `ana.sees_all_by(table, index, rows)` | reads the whole table, in the order of the primary key or of an index |
| `ana.may_stay_open()` | allows an open transaction or a wait at the end of the story |

A statement outside a transaction is a transaction by itself. Reads take no locks. A
transaction keeps the view of its first statement until it ends, even with
`ReadCommitted`; 1.0.6 does the same.

**Errors.** `step.fails_with(error)` expects an error: `DuplicateKey`, `RecordNotFound`,
`Deadlock`, `LockWaitTimeout`, `MissingHistory`, `Readonly` or any other `DbErr`. A deadlock and a lock wait timeout roll
the whole transaction back, and it is over. A step without `fails_with` must succeed.

**Waiting.** `step.has_to_wait()` says that a statement waits for a lock and still waits
when the next step starts. As soon as the wait has ended, the next step must say how:
`ben.continues()` if the statement ended as expected, or `ben.fails_with(error)`.

**Crash.** `the_engine_crashes()`, and then `the_engine_restarts()`. Recovery is
complete when the restart is done.

**The state of the database.** `the_table(name).has(rows)` compares the committed rows.
`all_indexes_are_valid()` compares every index with its table and checks each tree with
`btr_validate_index`.

## The past

A transaction can read the database [as it was at an earlier
commit](../concepts/read-at-lsn.md). A scenario gives that commit a name, and never sees
its LSN:

```rust
#[test]
fn a_report_of_yesterday() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("a report shows yesterday, although a row has changed since")
        .given(accounts())
        .given(the_engine_keeps_history())
        .given(ana.begins(RepeatableRead))
        .given(ana.inserts("accounts", (1, "Ada", 100)))
        .given(ana.commits().remembered_as("yesterday"))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(ben.begins_as_of("yesterday"))
        .then(ben.sees("accounts", 1, (1, "Ada", 100)))
        .when(ben.commits())
        .then(ben.sees("accounts", 1, (1, "Ada", 80)))
        .run();
}
```

| Word | Meaning |
|---|---|
| `the_engine_keeps_history()` | from now on old versions of rows are kept |
| `ana.commits().remembered_as(moment)` | gives the moment of this commit a name |
| `ana.begins_as_of(moment)` | begins a transaction that reads as of that moment |
| `the_engine_trims_history_before(moment)` | forgets what is older, except what an open transaction needs; the moment itself stays readable |

- `the_engine_keeps_history()` must come before the first moment. Without it, the
  background purge would decide whether the moment can still be read.
- The transaction must have changed something, or its commit has no moment. A name
  belongs to one commit.
- `ana.begins_as_of(moment).fails_with(MissingHistory)` says that the moment is gone:
  trimmed, or before a crash. After a restart, history must be kept again.
- Reading a table that was truncated since then also `fails_with(MissingHistory)`, and a
  write in the past `fails_with(Readonly)`. The transaction goes on after both.

These scenarios run only on our engine.

## How steps are ordered

The steps happen in exactly the written order. A step is over when every statement has
either ended or waits for a lock. The lock system says who waits (`LockSys::on_suspend` and
`LockSys::n_suspended`), so no step depends on how fast the machine is. If nothing happens
for 60 seconds, the scenario fails and says who hangs. The two functions exist only with the
feature `test-hooks`, which `harness` turns on.

Lock waits have no timeout of their own. A statement that `fails_with(LockWaitTimeout)` is
the exception: its wait times out at once.

## What kind of crash it is

The process of the engine is killed with `SIGKILL`. Whatever it gave to the operating
system before is still there, so no write is lost or torn. It is the crash of a program,
not a power failure.

Changes of an open transaction are often still in the log buffer and vanish with the
process. To test that recovery undoes them, let another session commit something before the
crash: a commit writes the whole log up to it.

Another kind of crash would be a variant of `Crash` in `harness/src/scenario/play.rs`,
carried out in `play_in_children` in `run.rs`.

## Adding words

Most new words are functions that return a step or an array of steps, and need no change
in the harness:

```rust
fn moves_in(who: &Session, id: i32, name: &str) -> [Step; 3] {
    [
        who.begins(RepeatableRead),
        who.inserts("accounts", (id, name, 0)),
        who.commits(),
    ]
}

// .when(moves_in(&ana, 3, "Cem"))
```

To write `ana.moves_in(3, "Cem")`, put the function in a trait of the test and implement it
for `Session`, as `Transfers` in `harness/tests/scenarios.rs` does. A scenario is built
before it runs, so a word can't use what an earlier step has read: it needs the values
themselves.

A word that does something new needs three changes in `harness/src/scenario`: the function
in `mod.rs` with the sentence for the report, a variant of `Action` or `Op` in `play.rs`,
and the code that carries it out there. If an engine can't do it, `cannot_run` in `run.rs`
says why. Add a test to `tests.rs` that shows the report when the step fails.
