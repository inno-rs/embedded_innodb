//! Shuttle tests of the B-tree: searches and scans in both directions meet
//! splits and merges. How to run them and replay a failure:
//! book/reference/contributing/testing.md.
//!
//! The tree is a real one on a real buffer pool that only counts LSNs. The
//! tasks latch pages in all the orders the engine knows, and no test has a
//! timeout, so a latch order that can deadlock shows up as a deadlock.

use std::{
    cell::Cell,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::task::spawn;

use crate::{
    btr::{
        btr0cur::ROOT_CHANGES,
        btr0io::MemBtr,
        btr0pcur::BtrPcur,
        btr0pool_tests::{create_tree, delete, get, insert, validate},
        btr0types::BTR_SEARCH_LEAF,
    },
    fsp::{
        fsp0fsp::fsp_validate,
        fsp0io::{FspIo, SysAutoExtend},
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{PageNo, UNIV_PAGE_SIZE},
    mtr::{
        mtr0env::{EnvMtr, PageEnv},
        mtr0mtr::set_redo_verify,
    },
    page::{page0page::page_get_level, page0types::PageWrite},
    rem::rem0types::{DICT_NORMALIZED, FieldDef, IndexDef},
    tests::{
        test0shuttle::{assert_bug_is_found, check_n},
        test0shuttle_disk::{memory_env, pause},
        test0utils::{kv_index_sys, kv_key_bytes, kv_rec_key},
    },
};

/// A schedule takes more than ten milliseconds.
const SCHEDULES: usize = 500;

/// Pages of the tablespace.
const PAGES: u32 = 256;

/// The number of rows that are there all the time. At most five rows fit on a
/// page, and the writers put theirs in between.
const ROWS: u32 = 12;
const STEP: u32 = 10;

const WRONG_ROWS: &str = "a scan misses rows, or has them twice";

fn row(key: u32) -> Vec<u8> {
    vec![key as u8; 3_000]
}

type NewTree = (IndexDef, Vec<(PageNo, Vec<u8>)>);

struct Tree {
    io: PageEnv,
    index: IndexDef,
    /// The number of rows that are there all the time.
    rows: u32,
}

/// The index with `rows` rows, and its pages before a test. They never
/// change, so all schedules can use the same.
fn new_tree(rows: u32) -> &'static NewTree {
    static TREES: [OnceLock<NewTree>; ROWS as usize + 1] =
        [const { OnceLock::new() }; ROWS as usize + 1];
    TREES[rows as usize].get_or_init(|| {
        let mut io = MemBtr::new();
        io.spaces.create_space(0, PAGES);
        let autoextend = SysAutoExtend::default_for(PAGES);
        io.spaces.set_sys_autoextend(Some(autoextend));
        let mut index = kv_index_sys(true);
        block_on(async {
            create_tree(&mut io, &mut index, true).await;
            for i in 0..rows {
                let key = i * STEP;
                insert(&mut io, &index, key, &row(key)).await.unwrap();
            }
        });
        (index, pages_of(&io))
    })
}

/// The pages of the tablespace that hold something.
fn pages_of(io: &MemBtr) -> Vec<(PageNo, Vec<u8>)> {
    let image = io.spaces.image(0).unwrap();
    (0..)
        .zip(image.as_chunks::<UNIV_PAGE_SIZE>().0)
        .filter(|(_, page)| page.iter().any(|&b| b != 0))
        .map(|(no, page)| (no, page.to_vec()))
        .collect()
}

impl Tree {
    async fn new(rows: u32) -> Arc<Self> {
        Self::load(new_tree(rows), rows).await
    }

    async fn load((index, pages): &NewTree, rows: u32) -> Arc<Self> {
        set_redo_verify(false);
        let autoextend = Some(SysAutoExtend::default_for(PAGES));
        let io = memory_env(&[(0, PAGES)], 64, autoextend, None);
        let mut m = io.mtr().await.unwrap();
        for (page_no, bytes) in pages {
            let mut page = m.page_create(0, *page_no).unwrap();
            page.write_bytes(0, bytes);
        }
        m.commit().await.unwrap();
        drop(m);
        Arc::new(Tree { io, index: index.clone(), rows })
    }

    /// Inserts rows next to each other and deletes them again, which splits
    /// and merges pages.
    async fn write(&self, id: u32) {
        let mut m = self.io.mtr().await.unwrap();
        let after = thread_rng().gen_range(0..self.rows.max(1));
        let first = after * STEP + 1 + 3 * id;
        for key in first..first + 3 {
            insert(&mut m, &self.index, key, &row(key)).await.unwrap();
        }
        for key in first..first + 3 {
            assert!(delete(&mut m, &self.index, key).await.unwrap());
        }
    }

    /// Reads the row under the cursor.
    async fn key(&self, m: &mut EnvMtr<'_>, cur: &BtrPcur) -> u32 {
        let page = m.page(0, cur.page().page_no).await.unwrap();
        kv_rec_key(page, &self.index, cur.rec())
    }

    /// Scans the whole index. All rows come in order, and none that is there
    /// all the time is missing.
    async fn scan(&self, forward: bool) {
        pause(100).await;
        let index = &self.index;
        let mut m = self.io.mtr().await.unwrap();
        let mut cur = BtrPcur::new(index);
        let open =
            cur.open_at_index_side(&mut m, forward, index, BTR_SEARCH_LEAF);
        open.await.unwrap();
        let mut keys = Vec::new();
        while if forward {
            cur.move_to_next_user_rec(&mut m).await.unwrap()
        } else {
            cur.move_to_prev_user_rec(&mut m, index).await.unwrap()
        } {
            keys.push(self.key(&mut m, &cur).await);
        }
        m.commit().await.unwrap();
        if !forward {
            keys.reverse();
        }
        assert!(keys.is_sorted_by(|a, b| a < b), "{WRONG_ROWS}: {keys:?}");
        keys.retain(|key| key % STEP == 0);
        let rows = (0..self.rows).map(|i| i * STEP);
        assert!(keys.into_iter().eq(rows), "{WRONG_ROWS}");
    }

    async fn search(&self) {
        for _ in 0..3 {
            pause(30).await;
            let i = thread_rng().gen_range(0..self.rows.max(1));
            let key = i * STEP;
            let mut m = self.io.mtr().await.unwrap();
            let found = get(&mut m, &self.index, key).await;
            assert_eq!(found, (i < self.rows).then(|| row(key)));
        }
    }
}

/// Two writers split and merge pages, while others search and scan. The tree
/// has one of these numbers of rows all the time.
fn scans_meet_writers(rows: &'static [u32]) {
    check_n(SCHEDULES, move || {
        let rows_at = thread_rng().gen_range(0..rows.len());
        let rows = rows[rows_at];
        block_on(async {
            let tree = Tree::new(rows).await;
            let mut tasks = Vec::new();
            for id in 0..2 {
                let t = tree.clone();
                tasks.push(spawn(async move { t.write(id).await }));
                let t = tree.clone();
                tasks.push(spawn(async move { t.scan(id == 0).await }));
            }
            let t = tree.clone();
            tasks.push(spawn(async move { t.search().await }));
            for t in tasks {
                t.await.unwrap();
            }
            let mut m = tree.io.mtr().await.unwrap();
            validate(&mut m, &tree.index).await;
            waiting(&mut m, |io| fsp_validate(io, 0)).await.unwrap();
            m.commit().await.unwrap();
        })
    });
}

#[test]
fn scans_meet_splits_and_merges() {
    scans_meet_writers(&[ROWS]);
}

/// The only leaf becomes the root or goes, and the tree grows again.
#[test]
fn scans_meet_a_tree_that_becomes_lower() {
    scans_meet_writers(&[0, 1, 2]);
}

/// The long keys of the tree with three levels. Every second one is there all the
/// time. Two or three rows fit on a leaf, and few node pointers on a father.
fn long_keys(index: &IndexDef) -> impl Iterator<Item = u32> {
    (0..).filter(|&key| kv_key_bytes(index, key).len() > 1_000)
}

const LONG_KEYS: usize = 72;

/// An index with keys of any length, and a tree with three levels.
fn new_high_tree() -> &'static NewTree {
    static TREE: OnceLock<NewTree> = OnceLock::new();
    TREE.get_or_init(|| {
        let mut io = MemBtr::new();
        io.spaces.create_space(0, PAGES);
        let autoextend = SysAutoExtend::default_for(PAGES);
        io.spaces.set_sys_autoextend(Some(autoextend));
        let mut index = kv_index_sys(true);
        index.type_ |= DICT_NORMALIZED;
        index.fields[0] = FieldDef::encoded(0);
        block_on(async {
            create_tree(&mut io, &mut index, true).await;
            for key in long_keys(&index).take(LONG_KEYS).step_by(2) {
                insert(&mut io, &index, key, &row(key)).await.unwrap();
            }
            let root = io.page(0, index.page).await.unwrap();
            assert_eq!(page_get_level(root), 2);
            io.commit().await.unwrap();
        });
        (index, pages_of(&io))
    })
}

std::thread_local! {
    /// Whether a split moves its records and has released the root. All tasks of
    /// a schedule run on one thread of the system.
    static RECORDS_MOVE: Cell<bool> = const { Cell::new(false) };
}

/// The searches that went from the root to a leaf in that time.
static PASSED: AtomicUsize = AtomicUsize::new(0);

/// A split calls this when it has released the root. The others have time to go
/// on before it moves its records.
pub(super) fn before_the_records_move() {
    RECORDS_MOVE.set(true);
    let steps = thread_rng().gen_range(0..200);
    (0..steps).for_each(|_| shuttle::thread::yield_now());
    RECORDS_MOVE.set(false);
}

/// Splits below a father that isn't the root release the root before they move
/// their records. Searches pass it in that time, and find all rows.
#[test]
fn searches_pass_the_root_during_a_split() {
    check_n(SCHEDULES / 5, || {
        block_on(async {
            let tree = Tree::load(new_high_tree(), 0).await;
            let keys: Vec<_> =
                long_keys(&tree.index).take(LONG_KEYS).collect();
            let keys = Arc::new(keys);
            let mut tasks = Vec::new();
            for id in 0..2 {
                let (t, keys) = (tree.clone(), keys.clone());
                tasks.push(spawn(async move {
                    let mut m = t.io.mtr().await.unwrap();
                    for _ in 0..2 {
                        // The keys of the two tasks are different.
                        let i = thread_rng().gen_range(0..keys.len() / 4);
                        let key = keys[4 * i + 1 + 2 * id];
                        let found = get(&mut m, &t.index, key).await;
                        if found.is_none() {
                            let row = row(key);
                            insert(&mut m, &t.index, key, &row).await.unwrap();
                        }
                    }
                }));
            }
            for _ in 0..2 {
                let (t, keys) = (tree.clone(), keys.clone());
                tasks.push(spawn(async move {
                    let mut m = t.io.mtr().await.unwrap();
                    for _ in 0..6 {
                        pause(30).await;
                        let i = thread_rng().gen_range(0..keys.len() / 2);
                        let key = keys[2 * i];
                        let before = RECORDS_MOVE.get();
                        let found = get(&mut m, &t.index, key).await;
                        assert_eq!(found, Some(row(key)));
                        if before && RECORDS_MOVE.get() {
                            PASSED.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
            let mut m = tree.io.mtr().await.unwrap();
            validate(&mut m, &tree.index).await;
            for &key in keys.iter().step_by(2) {
                let found = get(&mut m, &tree.index, key).await;
                assert_eq!(found, Some(row(key)));
            }
        })
    });
    let passed = PASSED.load(Ordering::Relaxed);
    println!("{passed} searches passed the root during a split");
    assert!(passed > 0);
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// A forward scan gives up a page before it has the next one.
pub(super) const RELEASE_FIRST: &str = "release_first";
/// A backward scan goes to the left page without looking whether there are
/// new rows before its position.
pub(super) const SKIP_ROWS: &str = "skip_rows";
/// A search lets go of the index and of the page above before it has the leaf.
pub(super) const NOTHING_HELD: &str = "nothing_held";

/// A split releases the root though it is the father of the leaf.
pub(super) const FATHER_RELEASED: &str = "father_released";

fn finds(bug: &str, message: &str) {
    let test = concat!(module_path!(), "::scans_meet_splits_and_merges");
    assert_bug_is_found(test, bug, message);
}

#[test]
fn planted_early_release_is_found() {
    finds(RELEASE_FIRST, WRONG_ROWS);
}

#[test]
fn planted_release_of_the_father_is_found() {
    finds(FATHER_RELEASED, ROOT_CHANGES);
}

#[test]
fn planted_skipped_rows_are_found() {
    finds(SKIP_ROWS, WRONG_ROWS);
}

#[test]
fn planted_search_that_holds_nothing_is_found() {
    let test =
        concat!(module_path!(), "::scans_meet_a_tree_that_becomes_lower");
    assert_bug_is_found(test, NOTHING_HELD, "panicked at");
}
