//! Shuttle tests of the B-tree: searches and scans in both directions meet
//! splits and merges. How to run them and replay a failure:
//! book/reference/contributing/testing.md.
//!
//! The tree is a real one on a real buffer pool that only counts LSNs. The
//! tasks latch pages in all the orders the engine knows, and no test has a
//! timeout, so a latch order that can deadlock shows up as a deadlock.

use std::sync::{Arc, OnceLock};

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::task::spawn;

use crate::{
    btr::{
        btr0io::MemBtr,
        btr0pcur::BtrPcur,
        btr0pool_tests::{create_tree, delete, get, insert, validate},
        btr0types::BTR_SEARCH_LEAF,
    },
    buf::pool::{
        BufPool, BufPoolConfig, LsnSource, NoRedo, PoolDeps, PoolImpl,
    },
    fil::{fil0fil::Fil, fil0types::FilType},
    fsp::{
        fsp0fsp::fsp_validate,
        fsp0io::{FspIo, SysAutoExtend},
    },
    fut::fut0fut::FilePages,
    innodb::innodb0types::{PageNo, UNIV_PAGE_SIZE},
    mtr::{
        mtr0env::{EnvMtr, PageEnv, PoolStack},
        mtr0mtr::{LogSink, MtrEnv, set_redo_verify},
    },
    page::page0types::PageWrite,
    rem::rem0types::IndexDef,
    tests::{
        test0shuttle::{assert_bug_is_found, check_n},
        test0shuttle_disk::{ShuttleRuntime, pause},
        test0utils::{kv_index_sys, kv_rec_key},
    },
};

/// A schedule takes more than ten milliseconds.
const SCHEDULES: usize = 500;

/// Pages of the tablespace.
const PAGES: u32 = 256;

/// The rows that are there all the time. At most five rows fit on a page,
/// and the writers put theirs in between.
const ROWS: std::ops::Range<u32> = 0..12;
const STEP: u32 = 10;

const WRONG_ROWS: &str = "a scan misses rows, or has them twice";

fn row(key: u32) -> Vec<u8> {
    vec![key as u8; 3_000]
}

type NewTree = (IndexDef, Vec<(PageNo, Vec<u8>)>);

struct Tree {
    io: PageEnv,
    index: IndexDef,
}

/// The index and its pages before a test. They never change, so all
/// schedules can use the same.
fn new_tree() -> &'static NewTree {
    static TREE: OnceLock<NewTree> = OnceLock::new();
    TREE.get_or_init(|| {
        let mut io = MemBtr::new();
        io.spaces.create_space(0, PAGES);
        let autoextend = SysAutoExtend::default_for(PAGES);
        io.spaces.set_sys_autoextend(Some(autoextend));
        let mut index = kv_index_sys(true);
        block_on(async {
            create_tree(&mut io, &mut index, true).await;
            for i in ROWS {
                let key = i * STEP;
                insert(&mut io, &index, key, &row(key)).await.unwrap();
            }
        });
        let image = io.spaces.image(0).unwrap();
        let pages = (0..)
            .zip(image.as_chunks::<UNIV_PAGE_SIZE>().0)
            .filter(|(_, page)| page.iter().any(|&b| b != 0))
            .map(|(no, page)| (no, page.to_vec()))
            .collect();
        (index, pages)
    })
}

impl Tree {
    async fn new() -> Arc<Self> {
        set_redo_verify(false);
        let fil = Arc::new(Fil::new(10));
        assert!(fil.space_create("sys", 0, 0, FilType::FilTablespace));
        // There is no such file. The pool is large enough to keep all pages.
        assert!(fil.node_create("none", PAGES as usize, 0, false));
        let mut config = BufPoolConfig::with_frames(64);
        config.pool_impl = PoolImpl::Hash;
        // The same places in every process, for a replay.
        config.lot_buckets = 1;
        config.hash_shards = 1;
        let lsn = Arc::new(LsnSource::default());
        let deps = PoolDeps {
            fil: fil.clone(),
            wal: Arc::new(NoRedo::new(lsn.clone())),
            doublewrite: None,
            runtime: Arc::new(ShuttleRuntime),
            background_flusher: false,
        };
        let pool = BufPool::new(config, deps).unwrap();
        let env =
            MtrEnv::new(fil, Some(SysAutoExtend::default_for(PAGES)), None);
        let sink = LogSink::NoRedo(lsn);
        let io = PageEnv::from(Arc::new(PoolStack::new(pool, sink, env)));
        let (index, pages) = new_tree();
        let mut m = io.mtr().await.unwrap();
        for (page_no, bytes) in pages {
            let mut page = m.page_create(0, *page_no).await.unwrap();
            page.write_bytes(0, bytes);
        }
        m.commit().await.unwrap();
        drop(m);
        Arc::new(Tree { io, index: index.clone() })
    }

    /// Inserts rows next to each other and deletes them again, which splits
    /// and merges pages.
    async fn write(&self, id: u32) {
        let mut m = self.io.mtr().await.unwrap();
        let first = thread_rng().gen_range(ROWS) * STEP + 1 + 3 * id;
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
        assert!(keys.into_iter().eq(ROWS.map(|i| i * STEP)), "{WRONG_ROWS}");
    }

    async fn search(&self) {
        for _ in 0..3 {
            pause(30).await;
            let key = thread_rng().gen_range(ROWS) * STEP;
            let mut m = self.io.mtr().await.unwrap();
            let found = get(&mut m, &self.index, key).await;
            assert_eq!(found, Some(row(key)));
        }
    }
}

/// Two writers split and merge pages, while others search and scan.
#[test]
fn scans_meet_splits_and_merges() {
    check_n(SCHEDULES, || {
        block_on(async {
            let tree = Tree::new().await;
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
            fsp_validate(&mut m, 0).await.unwrap();
            m.commit().await.unwrap();
        })
    });
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// The left sibling is latched while its right one is held.
pub(super) const LEFT_LAST: &str = "left_last";
/// A forward scan gives up a page before it has the next one.
pub(super) const RELEASE_FIRST: &str = "release_first";
/// A backward scan goes to the left page without looking whether there are
/// new rows before its position.
pub(super) const SKIP_ROWS: &str = "skip_rows";

fn finds(bug: &str, message: &str) {
    let test = concat!(module_path!(), "::scans_meet_splits_and_merges");
    assert_bug_is_found(test, bug, message);
}

#[test]
fn planted_wrong_latch_order_is_found() {
    finds(LEFT_LAST, "deadlock");
}

#[test]
fn planted_early_release_is_found() {
    finds(RELEASE_FIRST, WRONG_ROWS);
}

#[test]
fn planted_skipped_rows_are_found() {
    finds(SKIP_ROWS, WRONG_ROWS);
}
