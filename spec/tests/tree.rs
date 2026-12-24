//! The split of `docs/design/blink-split.md` on small trees, and its broken
//! variants.

use std::collections::{HashMap, HashSet};

use spec::{
    runs,
    tree::{Config, Op::*, SITUATIONS, State, Tree, property::STEPS},
};
use stateright::{Checker, HasDiscoveries, Model};

fn check(config: Config) -> impl Checker<Tree> {
    Tree::new(config)
        .checker()
        .threads(4)
        .finish_when(HasDiscoveries::AnyFailures)
        .spawn_bfs()
        .join()
}

#[test]
fn small_trees_are_fine() {
    for (name, config) in runs::small() {
        let c = check(config);
        println!("{name}: {} states", c.unique_state_count());
        c.assert_properties();
    }
}

#[test]
fn broken_variants_fail() {
    for (broken, property, config) in runs::broken() {
        println!("{broken:?} breaks \"{property}\":");
        let wrong = Config {
            broken: Some(broken),
            only: Some(property),
            ..config.clone()
        };
        // One thread, so that the path is as short as possible.
        let c = Tree::new(wrong).checker().threads(1).spawn_bfs().join();
        for a in c.assert_any_discovery(property).into_actions() {
            println!("    {a:?}");
        }
        check(Config { symmetry: true, ..config }).assert_properties();
    }
}

/// `prev` can't be followed.
#[test]
fn prev_leads_to_freed_pages() {
    for (name, config) in runs::prev_followed() {
        println!("{name}:");
        let no_merges =
            Config { merges: 0, op_limit: 3, only: None, ..config.clone() };
        let c = check(config);
        println!("{} states", c.unique_state_count());
        for a in c.assert_any_discovery(STEPS).into_actions() {
            println!("    {a:?}");
        }
        // Without merges there is nothing wrong with it.
        check(no_merges).assert_properties();
    }
}

/// The situations that the design is about do come up.
#[test]
fn the_interesting_situations_come_up() {
    let config = Config {
        threads: 2,
        keys: 5,
        op_limit: 5,
        crashes: 1,
        ops: vec![Insert, ScanBackward],
        situations: true,
        ..Config::default()
    };
    let c = Tree::new(config)
        .checker()
        .threads(4)
        .finish_when(HasDiscoveries::All)
        .spawn_bfs()
        .join();
    for (name, _) in SITUATIONS {
        println!(
            "{name}: {} steps",
            c.assert_any_discovery(name).into_actions().len()
        );
    }
}

/// All states that can be reached.
fn reachable(tree: &Tree) -> HashSet<State> {
    let mut seen = HashSet::new();
    let mut todo = vec![tree.start()];
    while let Some(s) = todo.pop() {
        if seen.insert(s) {
            todo.extend(tree.successors(&s).into_iter().map(|a| *a.next));
        }
    }
    seen
}

/// Counting states that only differ in page numbers and in the order of the
/// threads once leaves nothing out: it gives exactly the states that stand
/// for those of the full search.
#[test]
fn symmetry_leaves_nothing_out() {
    for threads in [2, 3] {
        let config = Config {
            threads,
            op_limit: threads as u8,
            crashes: 1,
            merges: 1,
            start_with: vec![1, 2, 4],
            ops: vec![Insert, BufferedInsert, Delete, ScanBackward],
            ..Config::default()
        };
        let with = reachable(&Tree::new(config.clone()));
        let without =
            reachable(&Tree::new(Config { symmetry: false, ..config }));
        println!("{} states instead of {}", with.len(), without.len());
        let stand_for: HashSet<State> =
            without.iter().map(|s| s.canonical(threads)).collect();
        let with: HashSet<State> =
            with.iter().map(|s| s.canonical(threads)).collect();
        assert!(with == stand_for);
    }
}

/// Every split gets finished.
///
/// Stateright's `eventually` doesn't look at cycles, so this walks through
/// all states by itself. With a limited number of operations there is no
/// cycle, so every run comes to an end whatever the order of the steps, and
/// at each end all threads are idle and, without a crash, no split is left
/// unfinished.
#[test]
fn every_run_ends_with_all_splits_finished() {
    for (crashes, threads, op_limit) in [(0, 3, 3), (0, 2, 4), (1, 2, 3)] {
        let tree = Tree::new(Config {
            threads,
            op_limit,
            crashes,
            merges: 1,
            start_with: vec![1, 2, 4],
            ops: vec![Insert, Delete, ScanForward],
            ..Config::default()
        });
        let next = |s: &State| -> Vec<State> {
            tree.successors(s).into_iter().map(|a| *a.next).collect()
        };
        // true: on the path from the start to where we are.
        let mut seen: HashMap<State, bool> = HashMap::new();
        let start = tree.start();
        seen.insert(start, true);
        let mut path = vec![(start, next(&start))];
        let (mut ends, mut unfinished) = (0, 0);
        while let Some((s, rest)) = path.last_mut() {
            let Some(n) = rest.pop() else {
                seen.insert(*s, false);
                path.pop();
                continue;
            };
            match seen.get(&n) {
                Some(true) => panic!("a cycle"),
                Some(false) => continue,
                None => {}
            }
            let after = next(&n);
            if after.is_empty() {
                assert!(n.all_idle(), "a deadlock: {n:#?}");
                assert!(n.abandoned || !n.any_unfinished());
                ends += 1;
                unfinished += usize::from(n.any_unfinished());
            }
            seen.insert(n, true);
            path.push((n, after));
        }
        println!(
            "{crashes} crashes: {} states, {ends} ends, {unfinished} of them \
             with an unfinished split",
            seen.len()
        );
        assert_eq!(crashes > 0, unfinished > 0);
    }
}

/// A merge of pages with different fathers, which moves the limit of the
/// father.
#[test]
fn merges_across_fathers_come_up() {
    let tree = Tree::new(Config {
        merges: 1,
        op_limit: 2,
        keys: 5,
        start_with: vec![1, 3, 5],
        ops: vec![Insert, Delete],
        ..Config::default()
    });
    let mut seen = HashSet::new();
    let mut todo = vec![tree.start()];
    let mut found = false;
    while let Some(s) = todo.pop() {
        if !seen.insert(s) {
            continue;
        }
        for a in tree.successors(&s) {
            let lows = |s: &State| -> Vec<u8> {
                s.used()
                    .filter(|(_, p)| p.level == 1)
                    .map(|(_, p)| p.low)
                    .collect()
            };
            let n = *a.next;
            found |= a.what.starts_with("merge")
                && lows(&n).len() == lows(&s).len()
                && lows(&n) != lows(&s);
            todo.push(n);
        }
    }
    assert!(found);
}
