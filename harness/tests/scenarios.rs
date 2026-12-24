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
