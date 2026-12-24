//! End-to-end tests as scenarios (see [`harness::scenario`] and the page
//! "Scenario tests" of the book). Each runs on the model and on our engine
//! in every key format, and with the feature `c-oracle` on the C library,
//! as far as they can.
//!
//! ```sh
//! cargo test -p harness --test scenarios
//! cargo test -p harness --test scenarios a_reader -- --nocapture
//! ```

use harness::scenario::*;

/// Accounts that belong to somebody, with an index on the owner.
fn accounts() -> Table {
    table("accounts")
        .column("id", Int)
        .column("owner", Text(20))
        .column("balance", Int)
        .primary_key(["id"])
        .index("by_owner", ["owner"])
}

/// Words of these tests, built from those of the language.
trait Transfers {
    /// Moves money between Ada's account 1 and Mira's account 2, which
    /// have 100 each.
    fn transfers(&self, amount: i32, from: i32, to: i32) -> [Step; 4];
}

impl Transfers for Session {
    fn transfers(&self, amount: i32, from: i32, to: i32) -> [Step; 4] {
        let account =
            |id, balance| (id, if id == 1 { "Ada" } else { "Mira" }, balance);
        [
            self.begins(RepeatableRead),
            self.updates("accounts", from, account(from, 100 - amount)),
            self.updates("accounts", to, account(to, 100 + amount)),
            self.commits(),
        ]
    }
}

#[test]
fn a_reader_keeps_its_view() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("a reader keeps its view while somebody else commits")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .when(ana.begins(RepeatableRead))
        .then(ana.sees("accounts", 1, (1, "Ada", 100)))
        .when(ben.begins(RepeatableRead))
        .when(ben.updates("accounts", 1, (1, "Ada", 80)))
        .when(ben.commits())
        .then(ana.sees("accounts", 1, (1, "Ada", 100)))
        .when(ana.commits())
        .then(ana.sees("accounts", 1, (1, "Ada", 80)))
        .run();
}

#[test]
fn only_read_uncommitted_sees_dirty_rows() {
    let [ana, ben, cem, dora] = sessions(["ana", "ben", "cem", "dora"]);
    let before = (1, "Ada", 100);
    let after = (1, "Ada", 80);

    scenario("only read uncommitted sees a change before it is committed")
        .given(accounts().rows([before]))
        .given(ben.begins(ReadUncommitted))
        .given(cem.begins(ReadCommitted))
        .given(dora.begins(Serializable))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, after))
        .then(ben.sees("accounts", 1, after))
        .then(cem.sees("accounts", 1, before))
        .then(dora.sees("accounts", 1, before))
        .when(ana.commits())
        // As in 1.0.6, a transaction keeps its first view until it ends,
        // even with read committed.
        .then(cem.sees("accounts", 1, before))
        .then(dora.sees("accounts", 1, before))
        .when([ben.commits(), cem.commits(), dora.commits()])
        .then(cem.sees("accounts", 1, after))
        .run();
}

#[test]
fn a_savepoint_takes_back_only_what_came_after_it() {
    let ana = session("ana");

    scenario("a rollback to a savepoint keeps what came before it")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .when(ana.begins(RepeatableRead))
        .when(ana.inserts("accounts", (3, "Cem", 5)))
        .when(ana.sets_savepoint("before_the_mistake"))
        .when(ana.updates("accounts", 3, (3, "Cem", 5000)))
        .when(ana.deletes("accounts", 1))
        .when(ana.inserts("accounts", (4, "Noor", 7)))
        .when(ana.rolls_back_to("before_the_mistake"))
        .then(ana.sees("accounts", 3, (3, "Cem", 5)))
        .then(ana.sees_nothing("accounts", 4))
        .when(ana.commits())
        .then(the_table("accounts").has([
            (1, "Ada", 100),
            (2, "Mira", 100),
            (3, "Cem", 5),
        ]))
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn a_unique_key_is_unique_and_null_is_no_key() {
    let ana = session("ana");
    let people = table("people")
        .column("id", Int)
        .column("email", Text(50))
        .primary_key(["id"])
        .unique_index("by_email", ["email"]);

    scenario("no two people have the same address, but several have none")
        .given(people.rows([(1, "ada@example.org")]))
        .when(ana.begins(RepeatableRead))
        .when(ana.inserts("people", (2, NULL)))
        .when(ana.inserts("people", (3, NULL)))
        .when(
            ana.inserts("people", (4, "ada@example.org"))
                .fails_with(DuplicateKey),
        )
        .when(
            ana.inserts("people", (1, "new@example.org"))
                .fails_with(DuplicateKey),
        )
        .when(
            ana.updates("people", 2, (2, "ada@example.org"))
                .fails_with(DuplicateKey),
        )
        // A statement that fails does not end the transaction.
        .when(ana.commits())
        .then(the_table("people").has([
            row![1, "ada@example.org"],
            row![2, NULL],
            row![3, NULL],
        ]))
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn a_secondary_index_follows_a_changed_key() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("a changed key moves in the index, but not for older readers")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .given(ben.begins(RepeatableRead))
        .then(ben.finds("accounts", "by_owner", "Ada", [(1, "Ada", 100)]))
        .when(ana.updates("accounts", 1, (1, "Zoe", 100)))
        .then(ana.finds("accounts", "by_owner", "Ada", NO_ROWS))
        .then(ana.finds("accounts", "by_owner", "Zoe", [(1, "Zoe", 100)]))
        .then(ana.sees_all_by(
            "accounts",
            "by_owner",
            [(2, "Mira", 100), (1, "Zoe", 100)],
        ))
        .then(ben.finds("accounts", "by_owner", "Ada", [(1, "Ada", 100)]))
        .then(ben.finds("accounts", "by_owner", "Zoe", NO_ROWS))
        .when(ben.commits())
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn a_second_update_waits_for_the_first() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("two updates of one row are made one after the other")
        .given(accounts().rows([(1, "Ada", 100)]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(ben.begins(RepeatableRead))
        .when(ben.updates("accounts", 1, (1, "Ada", 70)).has_to_wait())
        .then(ana.sees("accounts", 1, (1, "Ada", 80)))
        .when(ana.commits())
        .then(ben.continues())
        .then(ben.sees("accounts", 1, (1, "Ada", 70)))
        .then(ana.sees("accounts", 1, (1, "Ada", 80)))
        .when(ben.commits())
        .then(the_table("accounts").has([(1, "Ada", 70)]))
        .run();
}

#[test]
fn an_update_that_waited_works_on_the_newest_row() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("an update does not bring back a row that was deleted meanwhile")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .given(ben.begins(RepeatableRead))
        .then(ben.sees("accounts", 1, (1, "Ada", 100)))
        .when(ana.begins(RepeatableRead))
        .when(ana.deletes("accounts", 1))
        .when(ben.updates("accounts", 1, (1, "Ada", 80)).has_to_wait())
        .when(ana.commits())
        .then(ben.fails_with(RecordNotFound))
        .when(ben.commits())
        .then(the_table("accounts").has([(2, "Mira", 100)]))
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn a_gap_lock_blocks_an_insert() {
    let [ana, ben, cem] = sessions(["ana", "ben", "cem"]);

    scenario("nobody inserts where somebody looked for a row to delete")
        .given(accounts().rows([(10, "Ada", 100), (20, "Mira", 100)]))
        .when(ana.begins(RepeatableRead))
        // There is no 15, so this locks the gap between 10 and 20.
        .when(ana.deletes("accounts", 15).fails_with(RecordNotFound))
        .when(ben.inserts("accounts", (12, "Ben", 1)).has_to_wait())
        .when(cem.inserts("accounts", (25, "Cem", 1)))
        .when(ana.commits())
        .then(ben.continues())
        .then(the_table("accounts").has([
            (10, "Ada", 100),
            (12, "Ben", 1),
            (20, "Mira", 100),
            (25, "Cem", 1),
        ]))
        .run();
}

/// The scenario of `conformance/ib_deadlock.rs`.
#[test]
fn a_deadlock_rolls_one_transaction_back() {
    let [ana, ben] = sessions(["ana", "ben"]);
    let numbers = |name| {
        table(name).column("c1", Int).column("c2", Int).primary_key(["c1"])
    };

    scenario("of two transactions that lock each other out, one has to go")
        .given(numbers("t1"))
        .given(numbers("t2"))
        .when([ana.begins(RepeatableRead), ben.begins(RepeatableRead)])
        .when(ana.inserts("t1", (1, 100)))
        .when(ben.inserts("t2", (1, 200)))
        .when(ana.inserts("t2", (1, 100)).has_to_wait())
        .when(ben.inserts("t1", (1, 200)).fails_with(Deadlock))
        .then(ana.continues())
        .when(ana.commits())
        .then(the_table("t1").has([(1, 100)]))
        .then(the_table("t2").has([(1, 100)]))
        .run();
}

#[test]
fn a_lock_wait_timeout_rolls_the_transaction_back() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("whoever waits too long loses the whole transaction")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(ben.begins(RepeatableRead))
        .when(ben.updates("accounts", 2, (2, "Mira", 70)))
        .when(
            ben.updates("accounts", 1, (1, "Ada", 70))
                .fails_with(LockWaitTimeout),
        )
        .when(ana.commits())
        .then(the_table("accounts").has([(1, "Ada", 80), (2, "Mira", 100)]))
        .run();
}

#[test]
fn a_committed_transfer_survives_a_crash() {
    let ana = session("ana");

    scenario("a committed transfer survives a crash, an open one doesn't")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .when(ana.transfers(20, 1, 2))
        .when(ana.begins(RepeatableRead))
        .when(ana.deletes("accounts", 2))
        .when(the_engine_crashes())
        .when(the_engine_restarts())
        .then(the_table("accounts").has([(1, "Ada", 80), (2, "Mira", 120)]))
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn recovery_undoes_what_reached_the_log() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("a crash undoes an open transaction that reached the log")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Zoe", 80)))
        .when(ana.deletes("accounts", 2))
        .when(ana.inserts("accounts", (3, "Cem", 5)))
        // Ben's commit writes the log, and with it what Ana did before.
        .when(ben.inserts("accounts", (4, "Ben", 7)))
        .when(the_engine_crashes())
        .when(the_engine_restarts())
        .then(the_table("accounts").has([
            (1, "Ada", 100),
            (2, "Mira", 100),
            (4, "Ben", 7),
        ]))
        .then(all_indexes_are_valid())
        // Ana's locks are gone, too.
        .when(ben.deletes("accounts", 2))
        .run();
}

/// Letters with a body of any length.
fn letters() -> Table {
    table("letters").column("id", Int).column("body", Blob).primary_key(["id"])
}

/// A text of `len` bytes that begins with `first`.
fn body(len: usize, first: u8) -> Vec<u8> {
    (0..len).map(|i| first + (i % 23) as u8).collect()
}

#[test]
fn a_large_blob_survives_a_crash() {
    let [ana, ben] = sessions(["ana", "ben"]);
    // The first two need several pages of 16 KiB each.
    let long = body(150_000, b'a');
    let other = body(100_000, b'A');
    let short = body(50, b'a');

    scenario("a value of many pages survives a crash, an open change doesn't")
        .given(letters().rows([(1, short.clone())]))
        .when(ana.inserts("letters", (2, long.clone())))
        .when(ana.updates("letters", 1, (1, other.clone())))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("letters", 2, (2, other.clone())))
        .when(ana.deletes("letters", 1))
        .when(ben.inserts("letters", (3, short.clone())))
        .when(the_engine_crashes())
        .when(the_engine_restarts())
        .then(the_table("letters").has([(1, other), (2, long), (3, short)]))
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn a_blob_can_be_larger_than_the_log_buffer() {
    let ana = session("ana");
    let long = body(500_000, b'a');

    scenario("a value can be larger than the log buffer")
        .given(letters())
        .when(ana.inserts("letters", (1, long.clone())))
        .then(the_table("letters").has([(1, long)]))
        .run();
}

#[test]
fn a_large_blob_can_be_rolled_back() {
    let [ana, ben] = sessions(["ana", "ben"]);
    let long = body(500_000, b'a');
    let other = body(600_000, b'A');
    let short = body(50, b'a');

    scenario("nobody else sees a large value that is rolled back")
        .given(letters().rows([(1, short.clone()), (2, long.clone())]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("letters", 1, (1, other.clone())))
        .when(ana.updates("letters", 2, (2, other.clone())))
        .when(ana.inserts("letters", (3, other.clone())))
        .then(ben.sees_all("letters", [(1, short.clone()), (2, long.clone())]))
        .when(ana.rolls_back())
        .then(the_table("letters").has([(1, short), (2, long)]))
        .then(all_indexes_are_valid())
        // The freed pages can be used again.
        .when(ana.inserts("letters", (3, other)))
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn recovery_undoes_a_large_blob() {
    let ana = session("ana");
    let long = body(500_000, b'a');
    let other = body(600_000, b'A');
    let short = body(50, b'a');

    // Most of the log of the values is written before the crash, because
    // it is larger than the log buffer.
    scenario("a crash undoes large values that were not committed")
        .given(letters().rows([(1, short.clone()), (2, long.clone())]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("letters", 1, (1, other.clone())))
        .when(ana.updates("letters", 2, (2, other.clone())))
        .when(ana.inserts("letters", (3, other.clone())))
        .when(the_engine_crashes())
        .when(the_engine_restarts())
        .then(the_table("letters").has([(1, short), (2, long)]))
        .then(all_indexes_are_valid())
        .when(ana.inserts("letters", (3, other)))
        .then(all_indexes_are_valid())
        .run();
}

/// Ada's and Mira's accounts, committed at a moment called "yesterday".
fn yesterday(ana: &Session) -> [Step; 5] {
    [
        the_engine_keeps_history(),
        ana.begins(RepeatableRead),
        ana.inserts("accounts", (1, "Ada", 100)),
        ana.inserts("accounts", (2, "Mira", 100)),
        ana.commits().remembered_as("yesterday"),
    ]
}

#[test]
fn a_report_as_of_yesterday() {
    let [ana, ben, cem] = sessions(["ana", "ben", "cem"]);
    let then = [(1, "Ada", 100), (2, "Mira", 100)];

    scenario("a report shows yesterday while others change and delete rows")
        .given(accounts())
        .given(yesterday(&ana))
        .when(ana.updates("accounts", 1, (1, "Zoe", 80)))
        .when(ben.begins_as_of("yesterday"))
        .then(ben.sees_all("accounts", then))
        .when(ana.deletes("accounts", 2))
        .when(cem.begins(RepeatableRead))
        .when(cem.inserts("accounts", (3, "Cem", 5)))
        .then(ben.sees("accounts", 2, (2, "Mira", 100)))
        .then(ben.sees_nothing("accounts", 3))
        .then(ben.finds("accounts", "by_owner", "Ada", [(1, "Ada", 100)]))
        .then(ben.finds("accounts", "by_owner", "Zoe", NO_ROWS))
        .when(cem.commits())
        .then(ben.sees_all("accounts", then))
        .when(ben.commits())
        .then(ben.sees_all("accounts", [(1, "Zoe", 80), (3, "Cem", 5)]))
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn trimmed_history_is_refused() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("what was before the trimmed moment can't be read, the rest can")
        .given(accounts())
        .given(yesterday(&ana))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(ana.commits().remembered_as("today"))
        .when(ana.deletes("accounts", 1))
        .when(the_engine_trims_history_before("today"))
        .then(ben.begins_as_of("yesterday").fails_with(MissingHistory))
        .when(ben.begins_as_of("today"))
        .then(ben.sees_all("accounts", [(1, "Ada", 80), (2, "Mira", 100)]))
        .when(ben.commits())
        .then(the_table("accounts").has([(2, "Mira", 100)]))
        .run();
}

#[test]
fn an_open_report_keeps_its_history() {
    let [ana, ben] = sessions(["ana", "ben"]);
    let then = [(1, "Ada", 100), (2, "Mira", 100)];

    scenario("trimming takes nothing away from a report that has begun")
        .given(accounts())
        .given(yesterday(&ana))
        .given(ben.begins_as_of("yesterday"))
        .when(ana.begins(RepeatableRead))
        .when(ana.deletes("accounts", 1))
        .when(ana.commits().remembered_as("today"))
        .when(the_engine_trims_history_before("today"))
        .then(ben.sees_all("accounts", then))
        .when(ben.commits())
        .run();
}

#[test]
fn a_truncated_table_has_no_past() {
    let [ana, ben] = sessions(["ana", "ben"]);
    let then = [(1, "Ada", 100), (2, "Mira", 100)];

    scenario("a table truncated since then is refused, and not shown empty")
        .given(accounts())
        .given(yesterday(&ana))
        .given(ben.begins_as_of("yesterday"))
        .then(ben.sees_all("accounts", then))
        .when(ana.truncates("accounts"))
        .then(ben.sees_all("accounts", then).fails_with(MissingHistory))
        .when(ben.commits())
        .then(ben.sees_all("accounts", NO_ROWS))
        .run();
}

#[test]
fn nobody_changes_the_past() {
    let [ana, ben] = sessions(["ana", "ben"]);
    let then = [(1, "Ada", 100), (2, "Mira", 100)];

    scenario("a transaction in the past can't write, but goes on reading")
        .given(accounts())
        .given(yesterday(&ana))
        .when(ben.begins_as_of("yesterday"))
        .when(ben.inserts("accounts", (3, "Ben", 7)).fails_with(Readonly))
        .when(ben.updates("accounts", 1, (1, "Ben", 7)).fails_with(Readonly))
        .when(ben.deletes("accounts", 2).fails_with(Readonly))
        .then(ben.sees_all("accounts", then))
        .when(ben.commits())
        .then(the_table("accounts").has(then))
        .run();
}

#[test]
fn a_moment_does_not_survive_a_crash() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("after a restart there is no way back to a moment before it")
        .given(accounts())
        .given(yesterday(&ana))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(the_engine_crashes())
        .when(the_engine_restarts())
        .then(ben.begins_as_of("yesterday").fails_with(MissingHistory))
        .then(the_table("accounts").has([(1, "Ada", 80), (2, "Mira", 100)]))
        .run();
}

#[test]
fn a_truncation_waits_for_an_open_change() {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("a table is truncated only when nobody is changing it")
        .given(accounts().rows([(1, "Ada", 100)]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Ada", 80)))
        .when(ben.truncates("accounts").has_to_wait())
        .when(ana.commits())
        .then(ben.continues())
        .then(the_table("accounts").has(NO_ROWS))
        .run();
}

/// [`letters`] with an index on the beginning of the body.
fn indexed_letters(row_format: TblFmt) -> Table {
    letters().row_format(row_format).prefix_index("by_body", "body", 20)
}

#[test]
fn a_row_with_an_indexed_large_value_can_be_deleted() {
    let ana = session("ana");
    let long = body(20_000, b'a');
    let other = body(30_000, b'A');

    for row_format in [Redundant, Compact, Dynamic] {
        let rows = [(1, long.clone()), (2, long.clone()), (3, long.clone())];
        scenario(&format!("large indexed values change, {row_format:?}"))
            .given(indexed_letters(row_format).rows(rows.clone()))
            .when(ana.begins(RepeatableRead))
            .when(ana.deletes("letters", 1))
            .when(ana.updates("letters", 2, (2, other.clone())))
            .when(ana.updates("letters", 3, (4, long.clone())))
            // Again, in the place of the deleted row.
            .when(ana.inserts("letters", (1, other.clone())))
            .when(ana.rolls_back())
            .then(the_table("letters").has(rows))
            .then(all_indexes_are_valid())
            .when(ana.deletes("letters", 1))
            .when(ana.updates("letters", 2, (2, other.clone())))
            .when(ana.updates("letters", 3, (4, long.clone())))
            .then(
                the_table("letters")
                    .has([(2, other.clone()), (4, long.clone())]),
            )
            .then(all_indexes_are_valid())
            .run();
    }
}

#[test]
fn a_changed_key_that_keeps_a_large_value_can_be_rolled_back() {
    let ana = session("ana");
    let long = body(20_000, b'a');
    let other = body(30_000, b'A');

    scenario("the old row gets its large value back")
        .fails_on_the_c_library("it frees the value twice")
        .given(letters().rows([(1, long.clone())]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("letters", 1, (2, long.clone())))
        .when(ana.rolls_back())
        // The pages of the value would be used again here.
        .when(ana.inserts("letters", (3, other.clone())))
        .then(the_table("letters").has([(1, long), (3, other)]))
        .then(all_indexes_are_valid())
        .run();
}

#[test]
fn recovery_undoes_a_changed_key_that_keeps_a_large_value() {
    let [ana, ben] = sessions(["ana", "ben"]);
    let long = body(20_000, b'a');
    let other = body(30_000, b'A');

    scenario("the old row gets its large value back after a crash")
        .given(letters().rows([(1, long.clone())]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("letters", 1, (2, long.clone())))
        // Ben's commit writes the log, and with it what Ana did before.
        .when(ben.inserts("letters", (4, other.clone())))
        .when(the_engine_crashes())
        .when(the_engine_restarts())
        .when(ben.inserts("letters", (3, other.clone())))
        .then(the_table("letters").has([
            (1, long),
            (3, other.clone()),
            (4, other),
        ]))
        .then(all_indexes_are_valid())
        .run();
}
