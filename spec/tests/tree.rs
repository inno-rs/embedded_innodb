//! The split of `docs/design/blink-split.md` on small trees, and its broken
//! variants.

use std::collections::{BTreeMap, HashMap, HashSet};

use spec::{
    runs,
    tree::{
        Config, MAX_KEY, Op::*, Page, ROOT, SITUATIONS, State, Tree,
        UNLIMITED, every_tree, posted, property::STEPS, sound,
    },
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
    for (name, config) in runs::small().into_iter().chain(runs::lazy_small()) {
        let c = check(config);
        println!("{name}: {} states", c.unique_state_count());
        c.assert_properties();
    }
}

#[test]
fn broken_variants_fail() {
    for (broken, property, config) in
        runs::broken().into_iter().chain(runs::lazy_broken())
    {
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
    for (threads, lazy) in [(2, false), (3, false), (2, true)] {
        let config = Config {
            one_finish: lazy,
            lazy_merges: lazy,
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
    for (crashes, threads, op_limit, lazy) in [
        (0, 3, 3, false),
        (0, 2, 4, false),
        (1, 2, 3, false),
        (0, 2, 4, true),
        (1, 2, 3, true),
    ] {
        let tree = Tree::new(Config {
            one_finish: lazy,
            lazy_merges: lazy,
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

/// Every merge and every removal keeps all invariants, from **every** tree
/// that has them, and not only from those that the other runs come across.
fn merges_keep_every_tree_sound(keys: u8, levels: usize) {
    let tree = Tree::new(Config {
        threads: 1,
        keys,
        page_size: MAX_KEY as u32 + 1,
        op_limit: 0,
        merges: 1,
        symmetry: false,
        make_room: true,
        ..Config::default()
    });
    let mut trees = 0;
    let mut steps = BTreeMap::new();
    every_tree(keys, levels, &mut |mut s| {
        assert!(sound(&tree, &s), "{s:#?}");
        trees += 1;
        (s.merges_left, s.ops_left) = (1, 0);
        for a in tree.successors(&s) {
            assert!(sound(&tree, &a.next), "{s:#?}\n{a:?}\n{:#?}", a.next);
            // The kind of step, and the number of levels that it changes.
            let kind = a.what.split([':', ' ']).next().unwrap().to_string();
            let side = a.what.rsplit(' ').next().unwrap();
            let side = match kind.as_str() {
                "removes" => side.to_string(),
                _ => String::new(),
            };
            let gone = s.used().count() as i32 - a.next.used().count() as i32;
            *steps.entry((kind, side, gone)).or_insert(0) += 1;
        }
    });
    println!("{levels} levels below the root, {keys} keys: {trees} trees");
    for ((kind, side, gone), n) in &steps {
        println!("    {kind} {side}, {gone} pages less: {n}");
    }
    // Pages go to both sides together with all numbers of pages above.
    for side in ["left", "right", "empty"] {
        for gone in 1..=levels as i32 {
            // A tree that gets empty loses a page on each level.
            if side != "empty" || gone == levels as i32 {
                assert!(steps.contains_key(&(
                    "removes".into(),
                    side.into(),
                    gone
                )));
            }
        }
    }
}

#[test]
fn merges_keep_small_trees_sound() {
    merges_keep_every_tree_sound(3, 1);
    merges_keep_every_tree_sound(3, 2);
    merges_keep_every_tree_sound(2, 3);
}

/// `cargo test --release -p spec -- --ignored`
#[test]
#[ignore = "takes long without optimisation"]
fn merges_keep_larger_trees_sound() {
    merges_keep_every_tree_sound(4, 2);
    merges_keep_every_tree_sound(3, 3);
}

#[test]
#[ignore = "takes minutes, also with optimisation"]
fn merges_keep_trees_with_five_keys_sound() {
    merges_keep_every_tree_sound(5, 2);
}

/// Whether a flag is set although the pointer is there. That can't happen if
/// a split is finished in one step.
fn flag_too_long(s: &State) -> bool {
    s.used().any(|(_, p)| p.unfinished && posted(s, p.next))
}

/// The next step on the way to a tree without the empty leaf `leaf`.
///
/// The topmost page above it that has no other child gets a second one from a
/// neighbour. Then the page below is no only child any more.
fn towards_no_empty_leaf(tree: &Tree, s: &State, leaf: u8) -> State {
    let mut p = leaf;
    let father = loop {
        let f = s.father(p).unwrap();
        let (a, b) = (s.page(p), s.page(f));
        if (a.low, a.high) != (b.low, b.high) || f == ROOT {
            break f;
        }
        p = f;
    };
    let q = s.page(p);
    let steps = tree.successors(s);
    let (l, m) = if q.high != s.page(father).high {
        (p, q.next)
    } else if q.low != s.page(father).low {
        (s.left_of(p).unwrap(), p)
    } else {
        // The only child of the root.
        let a = steps.iter().find(|a| a.what.starts_with("lifts"));
        return *a.unwrap().next;
    };
    let merge = format!("merge: page {m} into page {l}");
    if let Some(a) = steps.iter().find(|a| a.what == merge) {
        return *a.next;
    }
    assert!(q.level > 0, "an empty leaf always fits: {s:#?}");
    if s.page(l).unfinished {
        return tree.complete(s, l);
    }
    let more = |n: &State| n.page(p).keys.count_ones() == 2;
    let a = steps
        .iter()
        .find(|a| {
            a.what.starts_with(&format!("shift: page {m} ")) && more(&a.next)
        })
        .unwrap_or_else(|| panic!("no step: {s:#?}"));
    *a.next
}

/// Merges of two pages with the same father are enough: from every tree, they
/// remove every empty leaf, also one that is an only child, and every step
/// keeps all invariants.
fn lazy_merges_from_every_tree(keys: u8, levels: usize) {
    let tree = Tree::new(Config {
        threads: 1,
        keys,
        op_limit: 0,
        merges: 1,
        symmetry: false,
        one_finish: true,
        lazy_merges: true,
        ..Config::default()
    });
    let (mut trees, mut steps, mut most, mut no_space) = (0, 0, 0, 0);
    every_tree(keys, levels, &mut |mut s| {
        let full = |p: &Page| p.keys.count_ones() > tree.config.page_size;
        if flag_too_long(&s) || s.used().any(|(_, p)| full(p)) {
            return;
        }
        assert!(sound(&tree, &s), "{s:#?}");
        trees += 1;
        (s.merges_left, s.ops_left) = (UNLIMITED, 0);
        for a in tree.successors(&s) {
            assert!(sound(&tree, &a.next), "{s:#?}\n{a:?}\n{:#?}", a.next);
            steps += 1;
        }
        let mut n = 0;
        while let Some((leaf, _)) = {
            s.used().find(|&(i, p)| i != ROOT && p.level == 0 && p.keys == 0)
        } {
            s = towards_no_empty_leaf(&tree, &s, leaf);
            assert!(sound(&tree, &s), "{s:#?}");
            // A full father has to be split for a missing pointer, and there
            // is no page left. The empty leaf has to wait.
            if s.used().count() == tree.config.pages && s.abandoned {
                no_space += 1;
                break;
            }
            n += 1;
            assert!(n < 50, "{s:#?}");
        }
        most = most.max(n);
    });
    println!(
        "{levels} levels below the root, {keys} keys: {trees} trees, {steps} \
         steps, at most {most} until no leaf is empty, {no_space} without space"
    );
}

#[test]
fn lazy_merges_remove_all_empty_leaves() {
    lazy_merges_from_every_tree(3, 1);
    lazy_merges_from_every_tree(3, 2);
    lazy_merges_from_every_tree(2, 3);
    lazy_merges_from_every_tree(4, 2);
    lazy_merges_from_every_tree(3, 3);
}
