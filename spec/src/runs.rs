//! The configurations that are checked.

use crate::tree::{Broken, Config, Op::*, Prev, UNLIMITED, property::*};

/// Runs of a second or so, for `cargo test`.
pub fn small() -> Vec<(&'static str, Config)> {
    let d = Config::default();
    let all = vec![
        Search,
        Insert,
        BufferedInsert,
        Delete,
        ScanForward,
        ScanBackward,
    ];
    vec![
        ("no limit on operations", Config { keys: 3, ..d.clone() }),
        ("merges", Config { keys: 4, merges: UNLIMITED, ..d.clone() }),
        (
            "crashes",
            Config {
                op_limit: 4,
                crashes: 2,
                start_with: vec![1, 2, 4],
                ..d.clone()
            },
        ),
        (
            "everything",
            Config {
                op_limit: 4,
                crashes: 1,
                merges: 1,
                ops: all.clone(),
                start_with: vec![1, 2, 4],
                ..d.clone()
            },
        ),
        (
            "three threads",
            Config {
                threads: 3,
                keys: 5,
                op_limit: 3,
                ops: vec![Insert, Delete, ScanBackward],
                start_with: vec![1, 3, 5],
                ..d.clone()
            },
        ),
        (
            "out of space",
            Config { op_limit: 5, pages: 5, merges: 1, ..d.clone() },
        ),
        // Three levels, and each father has one child or two.
        (
            "only children",
            Config {
                op_limit: 3,
                crashes: 1,
                merges: UNLIMITED,
                ops: all,
                start_with: vec![1, 2, 4],
                start_tree: vec![vec![0, 2, 3], vec![0, 2]],
                ..d
            },
        ),
    ]
}

/// The runs of `cargo run --release -p spec`.
pub fn large() -> Vec<(&'static str, Config)> {
    let d = Config::default();
    let all = vec![
        Search,
        Insert,
        BufferedInsert,
        Delete,
        ScanForward,
        ScanBackward,
    ];
    vec![
        // Any number of operations.
        ("splits", Config { threads: 3, ..d.clone() }),
        ("crash", Config { crashes: 1, ..d.clone() }),
        ("scans", Config { ops: all.clone(), merges: UNLIMITED, ..d.clone() }),
        // A limited number of operations, on a tree with some rows.
        (
            "three-writers",
            Config {
                threads: 3,
                keys: 5,
                op_limit: 4,
                crashes: 1,
                start_with: vec![1, 3, 5],
                ops: vec![Insert, Delete],
                ..d.clone()
            },
        ),
        (
            "three-everything",
            Config {
                threads: 3,
                keys: 5,
                op_limit: 4,
                crashes: 1,
                merges: 1,
                start_with: vec![1, 2, 4],
                ops: all.clone(),
                ..d.clone()
            },
        ),
        (
            "two-crashes",
            Config {
                keys: 5,
                op_limit: 6,
                crashes: 2,
                merges: UNLIMITED,
                start_with: vec![1, 2, 3, 5],
                ops: all.clone(),
                ..d.clone()
            },
        ),
        (
            "larger-pages",
            Config {
                keys: 6,
                page_size: 3,
                op_limit: 6,
                crashes: 1,
                merges: 1,
                start_with: vec![1, 2, 3, 4],
                ops: all.clone(),
                ..d.clone()
            },
        ),
        // Three levels, and four. Each father has one child or two.
        (
            "only-children",
            Config {
                keys: 5,
                op_limit: 4,
                crashes: 1,
                merges: UNLIMITED,
                start_with: vec![1, 2, 4],
                start_tree: vec![vec![0, 2, 3, 5], vec![0, 2, 5]],
                page_size: 3,
                ops: all.clone(),
                ..d.clone()
            },
        ),
        (
            "four-levels",
            Config {
                op_limit: 3,
                crashes: 1,
                merges: 3,
                make_room: true,
                start_with: vec![1, 2, 4],
                start_tree: vec![vec![0, 2, 3, 4], vec![0, 2, 3], vec![0, 3]],
                ops: all,
                ..d
            },
        ),
    ]
}

/// The deliberate mistakes, each with the property that it breaks. Without
/// the mistake the same configuration has to be fine.
pub fn broken() -> Vec<(Broken, &'static str, Config)> {
    let d = Config {
        op_limit: 4,
        start_with: vec![1, 2, 4],
        symmetry: false,
        ..Config::default()
    };
    let merges = Config { merges: 1, ..d.clone() };
    let writers = Config { ops: vec![Insert, Delete], ..d.clone() };
    // The first father has one child, and the second one has two.
    let three_levels = Config {
        op_limit: 3,
        start_with: vec![1, 2, 3],
        start_tree: vec![vec![0, 2, 3], vec![0, 2]],
        ops: vec![Search, Insert, Delete, ScanForward],
        ..merges.clone()
    };
    vec![
        (Broken::ParentBeforeLink, ANSWERS, d.clone()),
        (
            Broken::NoHighKeyCheck,
            ANSWERS,
            Config { ops: vec![Search, Insert], ..d.clone() },
        ),
        (
            Broken::MergeWithoutIndexLatch,
            ANSWERS,
            Config { start_with: vec![1, 2, 3, 4], ..merges.clone() },
        ),
        (Broken::IndexLatchPerStep, STEPS, merges.clone()),
        (
            Broken::FlagNotInherited,
            FLAG,
            Config { start_with: vec![1, 3], ..writers.clone() },
        ),
        (
            Broken::FlagClearedBlindly,
            FLAG,
            Config { start_with: vec![1, 3], ..writers.clone() },
        ),
        (
            Broken::MergeLosesFlag,
            FLAG,
            Config {
                keys: 6,
                start_with: vec![1, 2, 4, 5],
                crashes: 1,
                merges: 1,
                op_limit: 3,
                ..writers.clone()
            },
        ),
        (
            Broken::BufferIgnoresFlag,
            ANSWERS,
            Config {
                ops: vec![Search, Insert, BufferedInsert, Delete],
                ..d.clone()
            },
        ),
        (
            Broken::ForwardScanLetsGo,
            SCANS,
            Config {
                ops: vec![Insert, Delete, ScanForward],
                start_with: vec![1, 2, 3, 4],
                ..merges
            },
        ),
        (Broken::MergeAcrossFathers, STEPS, three_levels.clone()),
        (
            Broken::MergeKeepsHighKey,
            ANSWERS,
            Config { start_tree: vec![vec![0, 2, 3]], ..three_levels.clone() },
        ),
        (
            Broken::MergeTrustsFather,
            ANSWERS,
            Config {
                start_with: vec![1, 2, 4],
                start_tree: vec![vec![0, 4]],
                crashes: 1,
                ..three_levels.clone()
            },
        ),
        (Broken::RemovalLeavesPointer, STEPS, three_levels.clone()),
        (Broken::RemovalForgetsNext(0), STEPS, three_levels.clone()),
        (
            // Here the second father has one child.
            Broken::RemovalForgetsNext(1),
            CHAIN,
            Config {
                start_tree: vec![vec![0, 2, 3], vec![0, 3]],
                ..three_levels.clone()
            },
        ),
        (Broken::RemovalKeepsFirstKey, STEPS, three_levels.clone()),
        (
            Broken::RemovalCountsPointers,
            ANSWERS,
            Config {
                start_with: vec![1, 2, 4],
                start_tree: vec![vec![0, 4], vec![0, 4]],
                crashes: 1,
                ..three_levels.clone()
            },
        ),
        (Broken::RemovalPerLevel, STEPS, three_levels),
    ]
}

/// Backward scans that follow `prev`, which merges make impossible: they free
/// a page that a link further right still leads to. If the links are as exact
/// as two latches at a time can make them, it also takes a crash.
pub fn prev_followed() -> Vec<(&'static str, Config)> {
    let d = Config {
        op_limit: 4,
        merges: 1,
        keys: 6,
        start_with: vec![1, 2, 6],
        ops: vec![Insert, ScanBackward],
        only: Some(STEPS),
        ..Config::default()
    };
    vec![
        (
            "hint",
            Config {
                prev: Prev::Hint,
                op_limit: 3,
                symmetry: false,
                ..d.clone()
            },
        ),
        ("exact", Config { prev: Prev::Exact, crashes: 1, ..d }),
    ]
}

/// Merges without the index latch, and splits that are finished in one step:
/// runs for `cargo test`.
pub fn lazy_small() -> Vec<(&'static str, Config)> {
    let d = lazy();
    vec![
        (
            "lazy: any number of operations",
            Config { keys: 3, op_limit: UNLIMITED, ..d.clone() },
        ),
        (
            "lazy: three levels",
            Config { op_limit: 3, crashes: 1, ..d.clone() },
        ),
        (
            "lazy: three threads",
            Config { threads: 3, op_limit: 3, merges: 2, ..d.clone() },
        ),
        // The new end of a split, with the merges of the index latch.
        (
            "one finish",
            Config { lazy_merges: false, op_limit: 3, crashes: 1, ..d },
        ),
    ]
}

/// The same for `cargo run --release -p spec`.
pub fn lazy_large() -> Vec<(&'static str, Config)> {
    let d = lazy();
    vec![
        ("lazy", Config { op_limit: UNLIMITED, crashes: 1, ..d.clone() }),
        (
            "lazy-three-threads",
            Config {
                threads: 3,
                op_limit: 4,
                crashes: 1,
                merges: 2,
                ..d.clone()
            },
        ),
        (
            "lazy-larger-pages",
            Config {
                keys: 5,
                page_size: 3,
                op_limit: 4,
                crashes: 1,
                start_tree: vec![vec![0, 2, 3, 5], vec![0, 2, 5]],
                ..d.clone()
            },
        ),
        (
            "lazy-four-levels",
            Config {
                crashes: 1,
                op_limit: 3,
                merges: 4,
                start_tree: vec![vec![0, 2, 3, 4], vec![0, 2, 3], vec![0, 3]],
                ..d
            },
        ),
    ]
}

/// Three levels, and the first father has one child.
fn lazy() -> Config {
    Config {
        one_finish: true,
        lazy_merges: true,
        merges: UNLIMITED,
        ops: vec![
            Search,
            Insert,
            BufferedInsert,
            Delete,
            ScanForward,
            ScanBackward,
        ],
        start_with: vec![1, 2, 3],
        start_tree: vec![vec![0, 2, 3], vec![0, 2]],
        ..Config::default()
    }
}

/// Mistakes with merges that don't take the index latch.
pub fn lazy_broken() -> Vec<(Broken, &'static str, Config)> {
    let d = Config { op_limit: 3, merges: 2, symmetry: false, ..lazy() };
    let writers = Config { ops: vec![Search, Insert, Delete], ..d.clone() };
    let any_order = Config {
        op_limit: UNLIMITED,
        merges: UNLIMITED,
        ops: vec![Insert, BufferedInsert, Delete],
        symmetry: true,
        ..lazy()
    };
    let two_levels = Config {
        start_with: vec![1, 2, 4],
        start_tree: vec![vec![0, 4]],
        ..writers.clone()
    };
    vec![
        (Broken::LetsGoOfFather, STEPS, writers.clone()),
        (Broken::LetsGoOfLeftPage, STEPS, two_levels.clone()),
        (Broken::SplitRemembersPages, STEPS, two_levels.clone()),
        (Broken::MergeWithoutFather, STEPS, writers.clone()),
        (Broken::ShiftKeepsPointer, STEPS, writers),
        (Broken::ShiftIgnoresFlag, FINISHED, any_order),
        (
            Broken::ForwardScanLetsGo,
            STEPS,
            Config { ops: vec![Delete, ScanForward], ..d },
        ),
        (Broken::MergeLosesFlag, FLAG, Config { op_limit: 4, ..two_levels }),
    ]
}
