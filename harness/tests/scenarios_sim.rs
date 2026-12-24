//! Scenarios in which the power fails, or in which several sessions do
//! something at the same time. They run on a simulated machine, once for each
//! of many seeds. See "Power failures and schedules" on the page "Scenario
//! tests" of the book.
//!
//! Each has a test `..._finds_...` that switches on a bug in the engine, and
//! in which the same scenario must fail.
//!
//! ```sh
//! cargo test -p harness --test scenarios_sim
//! TURMOIL_SEEDS=300 cargo test -p harness --test scenarios_sim
//! TURMOIL_SEED=17 cargo test -p harness --test scenarios_sim a_transfer
//! ```
#![cfg(target_os = "linux")]

use harness::scenario::*;

fn accounts() -> Table {
    table("accounts")
        .column("id", Int)
        .column("owner", Text(20))
        .column("balance", Int)
        .primary_key(["id"])
        .index("by_owner", ["owner"])
}

/// Moves 20 from Ada's account to Mira's. Both have 100.
fn transfer(who: &Session) -> [Step; 4] {
    [
        who.begins(RepeatableRead),
        who.updates("accounts", 1, (1, "Ada", 80)),
        who.updates("accounts", 2, (2, "Mira", 120)),
        who.commits(),
    ]
}

/// Ben has something else to do, and his commits write the log.
fn other_work(ben: &Session) -> Vec<Step> {
    (1..=8).map(|id| ben.inserts("notes", (id, "bread"))).collect()
}

fn notes() -> Table {
    table("notes")
        .column("id", Int)
        .column("text", Text(20))
        .primary_key(["id"])
}

fn committed_rows_survive() -> Scenario {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("what was committed survives a power failure at any moment")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .given(notes())
        .when(transfer(&ana))
        .when(the_power_fails_during(other_work(&ben)))
        .when(the_engine_restarts())
        .then(the_table("accounts").has([(1, "Ada", 80), (2, "Mira", 120)]))
        .then(all_indexes_are_valid())
}

#[test]
fn committed_rows_survive_a_power_failure() {
    committed_rows_survive().run();
}

#[test]
fn committed_rows_survive_finds_a_missing_fsync() {
    committed_rows_survive().finds(
        Mistake::CommitBeforeSync,
        r#"found    (1, "Ada", 100), (2, "Mira", 100)"#,
    );
}

fn uncommitted_rows_are_gone() -> Scenario {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("a power failure undoes what was not committed")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .when(ana.begins(RepeatableRead))
        .when(ana.updates("accounts", 1, (1, "Zoe", 80)))
        .when(ana.deletes("accounts", 2))
        .when(ana.inserts("accounts", (3, "Cem", 5)))
        // Ben's commit makes the log durable, and with it what Ana did.
        .when(ben.inserts("accounts", (4, "Ben", 7)))
        .when(the_power_fails())
        .when(the_engine_restarts())
        .then(the_table("accounts").has([
            (1, "Ada", 100),
            (2, "Mira", 100),
            (4, "Ben", 7),
        ]))
        .then(all_indexes_are_valid())
}

#[test]
fn uncommitted_rows_are_gone_after_a_power_failure() {
    uncommitted_rows_are_gone().run();
}

#[test]
fn uncommitted_rows_are_gone_finds_a_missing_rollback() {
    uncommitted_rows_are_gone().finds(
        Mistake::RecoveryCommitsOpenTrx,
        r#"found    (1, "Zoe", 80), (3, "Cem", 5), (4, "Ben", 7)"#,
    );
}

fn a_transfer_is_whole_or_absent() -> Scenario {
    let [ana, ben] = sessions(["ana", "ben"]);

    scenario("a power failure leaves a whole transfer, or nothing of it")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .given(notes())
        .when(the_power_fails_during(transfer(&ana)).and(other_work(&ben)))
        .when(the_engine_restarts())
        .then(the_table("accounts").has_one_of([
            [(1, "Ada", 100), (2, "Mira", 100)],
            [(1, "Ada", 80), (2, "Mira", 120)],
        ]))
        .then(all_indexes_are_valid())
}

#[test]
fn a_transfer_is_whole_or_absent_after_a_power_failure() {
    a_transfer_is_whole_or_absent().run();
}

#[test]
fn a_transfer_is_whole_or_absent_finds_half_of_one() {
    a_transfer_is_whole_or_absent().finds(
        Mistake::RecoveryCommitsOpenTrx,
        r#"found    (1, "Ada", 80), (2, "Mira", 100)"#,
    );
}

fn one_of_two_gives_way() -> Scenario {
    let [ana, ben] = sessions(["ana", "ben"]);
    // Each changes both rows, but they begin at different ends.
    let changes = |who: &Session, name: &str, ids: [i32; 2]| {
        [
            who.begins(RepeatableRead),
            who.updates("accounts", ids[0], (ids[0], name, 0))
                .may_fail_with(Deadlock),
            who.updates("accounts", ids[1], (ids[1], name, 0))
                .may_fail_with(Deadlock),
            who.commits(),
        ]
    };

    scenario("two sessions that lock each other out don't wait for ever")
        .given(accounts().rows([(1, "Ada", 100), (2, "Mira", 100)]))
        .when(at_the_same_time(changes(&ana, "Ana", [1, 2])).and(changes(
            &ben,
            "Ben",
            [2, 1],
        )))
        // Whoever came last, or did not have to give way, has both rows.
        .then(the_table("accounts").has_one_of([
            [(1, "Ana", 0), (2, "Ana", 0)],
            [(1, "Ben", 0), (2, "Ben", 0)],
        ]))
        .then(all_indexes_are_valid())
}

#[test]
fn one_of_two_sessions_gives_way() {
    one_of_two_gives_way().run();
}

#[test]
fn one_of_two_gives_way_finds_a_missing_deadlock_check() {
    one_of_two_gives_way()
        .finds(Mistake::NoDeadlockCheck, "ana and ben wait for ever");
}
