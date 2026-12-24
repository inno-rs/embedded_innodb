//! The order of the latches, and orders that lead to a deadlock.

use spec::latches::{Latches, NO_DEADLOCK, ONE_PAGE, Program};
use stateright::{Checker, HasDiscoveries, Model};

fn check(threads: usize, programs: &[Program]) -> impl Checker<Latches> {
    Latches { threads, programs: programs.to_vec() }
        .checker()
        .threads(4)
        .finish_when(HasDiscoveries::AnyFailures)
        .spawn_bfs()
        .join()
}

#[test]
fn the_design_has_no_deadlock() {
    let c = check(3, &Program::DESIGN);
    println!("{} states", c.unique_state_count());
    c.assert_properties();
}

#[test]
fn reading_the_segment_headers_from_the_root_can_deadlock() {
    let c = check(2, &[Program::SearchCrabs, Program::SplitReadsRoot]);
    println!("{:?}", c.assert_any_discovery(NO_DEADLOCK).last_state());
    // Searches that let go first don't wait in a circle with it, but the
    // split still holds two pages.
    let c = check(3, &[Program::Search, Program::SplitReadsRoot]);
    c.assert_no_discovery(NO_DEADLOCK);
    c.assert_any_discovery(ONE_PAGE);
}

#[test]
fn asking_for_the_index_latch_twice_can_deadlock() {
    let c = check(2, &[Program::SplitAsksTwice, Program::Merge]);
    println!("{:?}", c.assert_any_discovery(NO_DEADLOCK).last_state());
}

#[test]
fn scanning_backward_with_two_latches_can_deadlock() {
    let c = check(2, &[Program::ScanBackwardCoupled, Program::ScanForward]);
    println!("{:?}", c.assert_any_discovery(NO_DEADLOCK).last_state());
}

/// A removal has to find the page left of the leaf before it latches the leaf.
#[test]
fn latching_the_left_leaf_last_can_deadlock() {
    let c = check(2, &[Program::MergeLatchesLeftLast, Program::ScanForward]);
    println!("{:?}", c.assert_any_discovery(NO_DEADLOCK).last_state());
}

#[test]
fn lazy_merges_have_no_deadlock() {
    let c = check(3, &Program::LAZY);
    println!("{} states", c.unique_state_count());
    c.assert_properties();
}

#[test]
fn a_lazy_merge_that_latches_the_father_last_can_deadlock() {
    let c = check(2, &[Program::LazyMergeFatherLast, Program::LazySearch]);
    println!("{:?}", c.assert_any_discovery(NO_DEADLOCK).last_state());
}
