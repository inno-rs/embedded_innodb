//! Shuttle tests of the B-tree while splits are half done
//! (docs/design/blink-split.md). How to run them and replay a failure:
//! book/reference/contributing/testing.md.
//!
//! The rules are those of the model in spec/: every key is found, a scan has
//! no key twice, high keys and links agree, a page without a node pointer has
//! the flag to its left, and no latch order leads to a deadlock.

use std::sync::{Arc, OnceLock};

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::task::spawn;

use crate::{
    btr::{
        btr0blink::{
            UnfinishedSplit, btr_blink_finish_all, btr_page_high_key,
            btr_page_low_key,
        },
        btr0btr::{
            btr_create_index, btr_node_ptr_get_child_page_no,
            btr_page_get_next, btr_page_get_prev, frame,
        },
        btr0cur::{
            BtrCur, InsertResult, btr_cur_delete_on_leaf,
            btr_cur_optimistic_insert, btr_cur_pessimistic_delete,
            btr_cur_pessimistic_insert, btr_cur_search_to_nth_level,
            btr_cur_try_search,
        },
        btr0io::{BtrIo, MemBtr, PageLatch},
        btr0merge::btr_merge_in_steps,
        btr0pcur::BtrPcur,
        btr0pool_tests::validate,
        btr0rea::btr_leaves_from,
        btr0shuttle_tests::RELEASE_FIRST,
        btr0types::*,
    },
    buf::pool::{
        BufPool, BufPoolConfig, LsnSource, NoRedo, PoolDeps, PoolImpl,
    },
    data::data0types::DTuple,
    fil::{
        fil0fil::Fil,
        fil0types::{FILL_NULL, FilType},
    },
    fsp::{
        fsp0fsp::{fsp_header_init, fsp_validate},
        fsp0io::{FspIo, SysAutoExtend},
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{DbErr, PageId, PageNo, UNIV_PAGE_SIZE},
    mtr::{
        mtr0env::{EnvMtr, PageEnv, PoolStack},
        mtr0mtr::{LogSink, MtrEnv, set_redo_verify},
        mtr0stop::Stop,
    },
    page::{
        page0cur::PAGE_CUR_LE,
        page0page::{
            page_get_high_key, page_get_level, page_get_low_key,
            page_get_user_recs, page_is_unfinished, page_rec_is_user_rec,
        },
        page0types::PageWrite,
    },
    rem::rem0types::{DICT_TRUNCATED_PAGES, IndexDef},
    tests::{
        test0shuttle::{
            FATHER_AFTER_CHILD, LEFT_AFTER_RIGHT, assert_bug_is_found,
            assert_bug_shows, check_n,
        },
        test0shuttle_disk::{ShuttleRuntime, pause},
        test0utils::{kv_index_prefix, kv_rec_key, kv_tuple},
    },
};

/// A schedule takes more than ten milliseconds.
const SCHEDULES: usize = 300;

/// Pages of the tablespace.
const PAGES: u32 = 256;

/// The rows that are there all the time. The writers put theirs in between.
/// With so many, the root is nearly full, and some schedules raise it.
const ROWS: std::ops::Range<u32> = 0..22;
const STEP: u32 = 10;

/// A leaf has room for two rows, and a page above for four node pointers. So
/// the tree has three levels. High keys can't be much longer.
const KEY_LEN: usize = 3_000;
const VALUE_LEN: usize = 3_400;

const NO_LOG: usize =
    BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;

const NOT_FOUND: &str = "a row is missing";
const WRONG_ROWS: &str = "a row is missing from a scan, or there twice";
const NOT_A_LEAF: &str = "a cursor isn't on a leaf";
const WRONG_LEVEL: &str = "high keys, links, node pointers and flags disagree";

/// The row of `key`, or a search tuple that is compared by the key only.
fn row(index: &IndexDef, key: u32) -> DTuple {
    let mut t = kv_tuple(index, key, Some(&[key as u8; VALUE_LEN]));
    let field = &mut t.fields[0];
    field.data = key.to_be_bytes().to_vec();
    field.data.resize(KEY_LEN, 0);
    field.len = KEY_LEN;
    t
}

fn first_field(t: &DTuple) -> u32 {
    u32::from_be_bytes(t.fields[0].data[..4].try_into().unwrap())
}

fn child_of(p: &[u8], index: &IndexDef, rec: usize) -> Result<PageNo, DbErr> {
    let offsets = crate::page::page0key::page_rec_get_offsets(
        p,
        rec,
        index,
        usize::MAX,
    )?;
    btr_node_ptr_get_child_page_no(p, rec, &offsets)
}

// -------------------------------------------------------------------
// The tree and its tasks.
// -------------------------------------------------------------------

/// A second task that finishes a split.
type Helper = shuttle_tokio::task::JoinHandle<()>;

type NewTree = (IndexDef, Vec<(PageNo, Vec<u8>)>);

struct Tree {
    io: PageEnv,
    index: IndexDef,
}

/// Inserts a row with the exclusive index latch.
async fn insert_alone<IO: BtrIo>(io: &mut IO, index: &IndexDef, key: u32) {
    let mut row = row(index, key);
    let mut cur = BtrCur::for_index(index);
    btr_cur_search_to_nth_level(
        io,
        index,
        0,
        &row,
        PAGE_CUR_LE,
        BTR_MODIFY_TREE,
        &mut cur,
    )
    .await
    .unwrap();
    waiting(io, |io| {
        btr_cur_pessimistic_insert(
            io, NO_LOG, &mut cur, index, &mut row, 0, &mut None, &mut None,
        )
    })
    .await
    .unwrap();
    io.commit().await.unwrap();
}

/// The index and its pages before a test, with three levels or with a root
/// that is a leaf, in the prefix or in the truncated format. They never
/// change, so all schedules can use the same.
fn new_tree(leaf_root: bool, truncated: bool) -> &'static NewTree {
    static TREES: [OnceLock<NewTree>; 4] = [const { OnceLock::new() }; 4];
    let nth = usize::from(leaf_root) + 2 * usize::from(truncated);
    TREES[nth].get_or_init(|| {
        let (rows, level) = if leaf_root { (0..1, 0) } else { (ROWS, 2) };
        let mut io = MemBtr::new();
        io.spaces.create_space(0, PAGES);
        let autoextend = SysAutoExtend::default_for(PAGES);
        io.spaces.set_sys_autoextend(Some(autoextend));
        let mut index = kv_index_prefix(true);
        if truncated {
            index.type_ |= DICT_TRUNCATED_PAGES;
        }
        block_on(async {
            waiting(&mut io, |io| fsp_header_init(io, 0, PAGES, 0))
                .await
                .unwrap();
            let root = waiting(&mut io, |io| {
                btr_create_index(io, index.type_, 0, &index)
            });
            index.page = root.await.unwrap().unwrap();
            index.space = 0;
            io.commit().await.unwrap();
            for i in rows {
                insert_alone(&mut io, &index, i * STEP).await;
            }
            let root = index.root_page_id();
            io.latch_page(root, PageLatch::S).await.unwrap();
            let root = frame(&io, root).unwrap();
            // The low keys may take the room of node pointers.
            let more = truncated && !leaf_root;
            let got = page_get_level(root);
            assert!(got == level || more && got > level, "{got}");
            io.commit().await.unwrap();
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

/// A page as [`Tree::check_levels`] sees it.
struct Seen {
    no: PageNo,
    low: u32,
    unfinished: bool,
}

/// Whether `key` is there, with the cursor on it.
fn try_position(
    io: &mut EnvMtr<'_>,
    index: &IndexDef,
    key: u32,
    latch_mode: usize,
    cur: &mut BtrCur,
) -> Result<bool, Stop> {
    let row = row(index, key);
    btr_cur_try_search(io, index, &row, PAGE_CUR_LE, latch_mode, cur)?;
    let p = io.held(cur.page)?;
    Ok(page_rec_is_user_rec(cur.rec) && kv_rec_key(p, index, cur.rec) == key)
}

impl Tree {
    async fn new(leaf_root: bool, truncated: bool) -> Arc<Self> {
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
        let (index, pages) = new_tree(leaf_root, truncated);
        let mut m = io.mtr().await.unwrap();
        for (page_no, bytes) in pages {
            let mut page = m.page_create(0, *page_no).unwrap();
            page.write_bytes(0, bytes);
        }
        m.commit().await.unwrap();
        drop(m);
        Arc::new(Tree { io, index: index.clone() })
    }

    /// The insert of `row_ins_index_entry`. The split that it has made or met
    /// is finished, or by two tasks, or left behind as after a crash, or
    /// because the insert is dropped between the steps.
    async fn insert(self: &Arc<Self>, key: u32, helpers: &mut Vec<Helper>) {
        let index = &self.index;
        let mut row = row(index, key);
        let mut m = self.io.mtr().await.unwrap();
        let mut cur = BtrCur::for_index(index);
        // Updates still split pages under the exclusive index latch.
        let split = match thread_rng().gen_range(0..5) {
            0 => BTR_MODIFY_TREE,
            _ => BTR_MODIFY_SPLIT,
        };
        for mode in [BTR_MODIFY_LEAF, split] {
            let (mut thr, mut big) = (None, None);
            let inserted = waiting(&mut m, |io| {
                try_position(io, index, key, mode, &mut cur)?;
                if mode == BTR_MODIFY_LEAF {
                    let r = btr_cur_optimistic_insert(
                        io, NO_LOG, &mut cur, index, &mut row, 0, &mut thr,
                        &mut big,
                    )?;
                    return Ok(matches!(r, InsertResult::Inserted(_)));
                }
                btr_cur_pessimistic_insert(
                    io, NO_LOG, &mut cur, index, &mut row, 0, &mut thr,
                    &mut big,
                )?;
                Ok(true)
            });
            let inserted = inserted.await.unwrap();
            let split = cur.split.take().filter(|_| inserted);
            if let Some(split) = split {
                let how = thread_rng().gen_range(0..5);
                if how == 4 {
                    m.commit().await.unwrap();
                    pause(20).await;
                    return;
                }
                if how == 1 {
                    let (t, split) = (self.clone(), split.clone());
                    helpers.push(spawn(async move { t.finish(split).await }));
                }
                if how > 0 {
                    btr_blink_finish_all(&mut m, index, split).await.unwrap();
                }
            }
            m.commit().await.unwrap();
            if inserted {
                return;
            }
        }
        panic!("the row wasn't inserted");
    }

    /// Whether `key` is there, with the cursor on it.
    async fn position(
        &self,
        m: &mut EnvMtr<'_>,
        key: u32,
        latch_mode: usize,
        cur: &mut BtrCur,
    ) -> bool {
        waiting(m, |io| try_position(io, &self.index, key, latch_mode, cur))
            .await
            .unwrap()
    }

    /// Deletes a row, and merges pages in steps, or a second task does. Or
    /// it merges them under the exclusive index latch.
    async fn delete(self: &Arc<Self>, key: u32, helpers: &mut Vec<Helper>) {
        let index = &self.index;
        let mut m = self.io.mtr().await.unwrap();
        let mut cur = BtrCur::for_index(index);
        let how = thread_rng().gen_range(0..5);
        let done = waiting(&mut m, |io| {
            let found =
                try_position(io, index, key, BTR_MODIFY_LEAF, &mut cur)?;
            assert!(found, "{NOT_FOUND}: {key}");
            btr_cur_delete_on_leaf(io, &mut cur, index, how > 0)
        })
        .await;
        m.commit().await.unwrap();
        if let Some(key) = cur.merge.take() {
            if how == 1 {
                let t = self.clone();
                helpers.push(spawn(async move { t.merge(&key).await }));
            } else {
                btr_merge_in_steps(&mut m, index, &key).await.unwrap();
            }
        }
        if done.unwrap() {
            return;
        }
        waiting(&mut m, |io| {
            let found =
                try_position(io, index, key, BTR_MODIFY_TREE, &mut cur)?;
            assert!(found, "{NOT_FOUND}: {key}");
            btr_cur_pessimistic_delete(io, false, &mut cur, index)
        })
        .await
        .unwrap();
        m.commit().await.unwrap();
    }

    /// Merges the leaf for `key`, and pages above it.
    async fn merge(&self, key: &DTuple) {
        let mut m = self.io.mtr().await.unwrap();
        btr_merge_in_steps(&mut m, &self.index, key).await.unwrap();
    }

    /// Finishes a split, and those of the pages above that it leads to.
    async fn finish(&self, split: UnfinishedSplit) {
        let mut m = self.io.mtr().await.unwrap();
        btr_blink_finish_all(&mut m, &self.index, split).await.unwrap();
        m.commit().await.unwrap();
    }

    /// Inserts rows next to each other and deletes them again.
    async fn write(self: Arc<Self>, id: u32) {
        // Often both writers split the same page.
        let row = match thread_rng().gen_range(0..2) {
            0 => ROWS.end / 2,
            _ => thread_rng().gen_range(ROWS),
        };
        let first = row * STEP + 1 + 3 * id;
        let mut helpers = Vec::new();
        for key in first..first + 3 {
            self.insert(key, &mut helpers).await;
            self.search(key).await;
        }
        for key in first..first + 3 {
            self.delete(key, &mut helpers).await;
        }
        for t in helpers {
            t.await.unwrap();
        }
    }

    /// Half of the searches try it without waiting first.
    async fn search(&self, key: u32) {
        if thread_rng().gen_bool(0.5) && self.try_search(key).await {
            return;
        }
        let mut m = self.io.mtr().await.unwrap();
        let mut cur = BtrCur::for_index(&self.index);
        let found = self.position(&mut m, key, BTR_SEARCH_LEAF, &mut cur);
        assert!(found.await, "{NOT_FOUND}: {key}");
        m.commit().await.unwrap();
    }

    /// Whether `key` was found without waiting. If the search didn't have to
    /// wait, it is an error if the key isn't there.
    async fn try_search(&self, key: u32) -> bool {
        let index = &self.index;
        let mut io = self.io.read().await.unwrap();
        let EnvMtr::Pool(m) = &mut io else { panic!("not a pool") };
        let mut cur = BtrCur::for_index(index);
        let row = row(index, key);
        let (mode, latch) = (PAGE_CUR_LE, BTR_SEARCH_LEAF);
        match btr_cur_try_search(m, index, &row, mode, latch, &mut cur) {
            Ok(()) => {}
            Err(Stop::Failed(e)) => panic!("{e:?}: {key}"),
            Err(_) => return false,
        }
        let leaf = m.slot_of(cur.page).unwrap();
        let found = page_rec_is_user_rec(cur.rec)
            && kv_rec_key(m.bytes(leaf), index, cur.rec) == key;
        assert!(found, "{NOT_FOUND}: {key}");
        true
    }

    /// The leaves from left to right, with their first keys.
    async fn leaves(&self) -> Vec<(PageNo, u32)> {
        let index = &self.index;
        let mut m = self.io.mtr().await.unwrap();
        let mut cur = BtrPcur::new(index);
        let open =
            cur.open_at_index_side(&mut m, true, index, BTR_SEARCH_LEAF);
        open.await.unwrap();
        let mut leaves = Vec::<(PageNo, u32)>::new();
        while cur.move_to_next_user_rec(&mut m).await.unwrap() {
            let page = cur.page().page_no;
            if leaves.last().is_none_or(|(no, _)| *no != page) {
                leaves.push((page, self.key(&mut m, &cur).await));
            }
        }
        m.commit().await.unwrap();
        leaves
    }

    /// Opens cursors at both ends of the tree with the latches for a change.
    /// They are on a leaf, also if the root was one a moment ago.
    async fn open_at_ends(&self) {
        for from_left in [false, true] {
            pause(100).await;
            let index = &self.index;
            let mut m = self.io.mtr().await.unwrap();
            let mut cur = BtrPcur::new(index);
            let open = cur.open_at_index_side(
                &mut m,
                from_left,
                index,
                BTR_MODIFY_LEAF,
            );
            open.await.unwrap();
            let page = m.page(0, cur.page().page_no).await.unwrap();
            assert_eq!(page_get_level(page), 0, "{NOT_A_LEAF}");
            m.commit().await.unwrap();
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

    /// Looks up leaves as the read-ahead of a scan does. The pages above them
    /// can be split and freed meanwhile.
    async fn leaves_from(&self) {
        for up in [false, true] {
            let key = row(&self.index, thread_rng().gen_range(ROWS) * STEP);
            let mut m = self.io.mtr().await.unwrap();
            let step =
                |m: &mut _| btr_leaves_from(m, &self.index, &key, up, 9);
            let r = waiting(&mut m, step).await;
            m.commit().await.unwrap();
            // `Corruption`: a page was used again. The read-ahead ends there.
            assert!(matches!(r, Ok(_) | Err(DbErr::Corruption)), "{r:?}");
        }
    }

    /// Scans forward for some rows and then back to the first one. The cursor
    /// doesn't know the lower limit of the page on which it turns round.
    async fn turn_round(&self) {
        let index = &self.index;
        let mut m = self.io.mtr().await.unwrap();
        let mut cur = BtrPcur::new(index);
        let open =
            cur.open_at_index_side(&mut m, true, index, BTR_SEARCH_LEAF);
        open.await.unwrap();
        for _ in 0..thread_rng().gen_range(ROWS) + 1 {
            assert!(cur.move_to_next_user_rec(&mut m).await.unwrap());
        }
        let mut keys = vec![self.key(&mut m, &cur).await];
        while cur.move_to_prev_user_rec(&mut m, index).await.unwrap() {
            keys.push(self.key(&mut m, &cur).await);
        }
        m.commit().await.unwrap();
        assert!(keys.is_sorted_by(|a, b| a > b), "{WRONG_ROWS}: {keys:?}");
        let first = keys[0];
        keys.retain(|key| key % STEP == 0);
        let rows = ROWS.map(|i| i * STEP).filter(|&key| key <= first);
        assert!(keys.into_iter().rev().eq(rows), "{WRONG_ROWS}");
    }

    /// Checks the rules for the pages of each level when no task is at work,
    /// and returns the splits that aren't finished.
    async fn check_levels(&self) -> Vec<UnfinishedSplit> {
        let index = &self.index;
        let mut m = self.io.mtr().await.unwrap();
        let mut unfinished = Vec::new();
        let mut first = index.page;
        // The keys and pages of the node pointers of the level above.
        let mut above = vec![(0, index.page)];
        loop {
            let (mut pages, mut pointers) = (Vec::<Seen>::new(), Vec::new());
            let (mut no, mut low) = (first, 0);
            let level = loop {
                let page = PageId { space_id: 0, page_no: no };
                m.latch_page(page, PageLatch::S).await.unwrap();
                let p = frame(&m, page).unwrap();
                let level = page_get_level(p);
                let next = btr_page_get_next(p);
                let is_first = pages.is_empty();
                // The low key is right also behind an unfinished split.
                if index.has_truncated_pages() && !page_get_low_key(p).cut {
                    let own = btr_page_low_key(p, index).unwrap();
                    let own = own.as_ref().map(first_field);
                    assert_eq!(
                        own,
                        (!is_first).then_some(low),
                        "{WRONG_LEVEL}"
                    );
                }
                assert_eq!(
                    btr_page_get_prev(p) == FILL_NULL,
                    is_first,
                    "{WRONG_LEVEL}"
                );
                assert_eq!(
                    page_get_high_key(p).is_none(),
                    next == FILL_NULL,
                    "{WRONG_LEVEL}"
                );
                let key = (next != FILL_NULL)
                    .then(|| btr_page_high_key(p, index).unwrap());
                let high = key.as_ref().map_or(u32::MAX, first_field);
                for rec in page_get_user_recs(p).unwrap() {
                    let k = kv_rec_key(p, index, rec);
                    assert!(
                        (low..high).contains(&k),
                        "{WRONG_LEVEL}: {k} on page {no}"
                    );
                    if level > 0 {
                        pointers.push((k, child_of(p, index, rec).unwrap()));
                    }
                }
                pages.push(Seen {
                    no,
                    low,
                    unfinished: page_is_unfinished(p),
                });
                if page_is_unfinished(p) {
                    let key = key.expect(WRONG_LEVEL);
                    unfinished.push(UnfinishedSplit { level, key });
                }
                if next == FILL_NULL {
                    break level;
                }
                (no, low) = (next, high);
            };
            // The pages with a node pointer, in the same order.
            let mut left_unfinished = false;
            let mut with_pointer = Vec::new();
            for page in &pages {
                if !left_unfinished {
                    with_pointer.push((page.low, page.no));
                }
                left_unfinished = page.unfinished;
            }
            assert_eq!(with_pointer, above, "{WRONG_LEVEL}, level {level}");
            if level == 0 {
                break;
            }
            first = pointers[0].1;
            above = pointers;
        }
        m.commit().await.unwrap();
        unfinished
    }

    /// One task can finish the splits that are left. Then the tree is as
    /// `btr_validate_index` wants it.
    async fn check_end(&self) {
        for s in self.check_levels().await {
            self.finish(s).await;
        }
        assert!(self.check_levels().await.is_empty());
        let mut m = self.io.mtr().await.unwrap();
        validate(&mut m, &self.index).await;
        waiting(&mut m, |io| fsp_validate(io, 0)).await.unwrap();
        m.commit().await.unwrap();
    }
}

/// Two writers split and merge pages, in steps or not, and finish the splits
/// or not, while others search and scan. At the end, one task finishes the
/// splits that are left.
#[test]
fn searches_and_scans_meet_unfinished_splits() {
    searches_and_scans(false);
}

/// The same with a low key on each page that has room for it.
#[test]
fn searches_and_scans_meet_unfinished_splits_with_low_keys() {
    searches_and_scans(true);
}

fn searches_and_scans(truncated: bool) {
    check_n(SCHEDULES, move || {
        block_on(async {
            let tree = Tree::new(false, truncated).await;
            let mut tasks = Vec::new();
            for id in 0..2 {
                tasks.push(spawn(tree.clone().write(id)));
                let t = tree.clone();
                tasks.push(spawn(async move { t.scan(id == 0).await }));
            }
            let t = tree.clone();
            tasks.push(spawn(async move {
                for _ in 0..3 {
                    pause(30).await;
                    t.search(thread_rng().gen_range(ROWS) * STEP).await;
                }
                t.turn_round().await;
                t.leaves_from().await;
            }));
            for t in tasks {
                t.await.unwrap();
            }
            tree.check_end().await;
        })
    });
}

/// A thread does what purge does: it holds a leaf of one index and goes back to
/// a stored position in another one. The page of that position was freed, and
/// now it is the left neighbour of that leaf. A merge latches it exclusively and
/// then waits for the leaf.
#[test]
fn a_stored_position_meets_a_page_of_another_index() {
    check_n(SCHEDULES, || {
        block_on(async {
            let tree = Tree::new(false, false).await;
            let mut m = tree.io.mtr().await.unwrap();
            let mut index = kv_index_prefix(true);
            index.id += 1;
            let root = waiting(&mut m, |io| {
                btr_create_index(io, index.type_, 0, &index)
            });
            index.page = root.await.unwrap().unwrap();
            index.space = 0;
            m.commit().await.unwrap();
            let other = Arc::new(Tree { io: tree.io.clone(), index });
            for key in 0..4 {
                insert_alone(&mut m, &other.index, key).await;
            }
            let mut stored = BtrPcur::new(&other.index);
            let last = row(&other.index, 3);
            stored
                .open(
                    &mut m,
                    &other.index,
                    &last,
                    PAGE_CUR_LE,
                    BTR_SEARCH_LEAF,
                )
                .await
                .unwrap();
            let page = stored.page().page_no;
            stored.store_position(&mut m, &other.index).unwrap();
            m.commit().await.unwrap();
            let mut helpers = Vec::new();
            for key in 0..3 {
                other.delete(key, &mut helpers).await;
            }
            for t in helpers {
                t.await.unwrap();
            }
            // The tree takes the page.
            let key = 'found: {
                for key in 1..STEP * 3 {
                    if key % STEP != 0 {
                        insert_alone(&mut m, &tree.index, key).await;
                    }
                    let leaves = tree.leaves().await;
                    let at = leaves.iter().position(|(no, _)| *no == page);
                    if let Some(at) = at
                        && let Some(next) = leaves.get(at + 1)
                    {
                        break 'found next.1;
                    }
                }
                panic!("page {page} isn't used again");
            };

            let t = tree.clone();
            let merge =
                spawn(async move { t.merge(&row(&t.index, key)).await });
            pause(20).await;
            let mut cur = BtrCur::for_index(&tree.index);
            assert!(
                tree.position(&mut m, key, BTR_MODIFY_LEAF, &mut cur).await
            );
            pause(20).await;
            assert!(
                stored
                    .restore_position(&mut m, &other.index, BTR_SEARCH_LEAF)
                    .await
                    .unwrap()
            );
            assert_eq!(other.key(&mut m, &stored).await, 3);
            assert_eq!(m.page_latch(cur.page), Some(PageLatch::X));
            m.commit().await.unwrap();
            merge.await.unwrap();
            tree.check_end().await;
        })
    });
}

/// Two tasks insert into a root that is a leaf, and the first one that finds
/// it full raises it.
#[test]
fn inserts_meet_a_root_that_is_raised() {
    inserts_raise_the_root(false);
}

#[test]
fn inserts_meet_a_root_that_is_raised_with_low_keys() {
    inserts_raise_the_root(true);
}

fn inserts_raise_the_root(truncated: bool) {
    check_n(SCHEDULES, move || {
        block_on(async {
            let tree = Tree::new(true, truncated).await;
            let mut tasks = Vec::new();
            for id in 0..2 {
                let t = tree.clone();
                tasks.push(spawn(async move {
                    let mut helpers = Vec::new();
                    for key in [1 + id, 11 + id] {
                        t.insert(key, &mut helpers).await;
                        t.search(key).await;
                    }
                    for t in helpers {
                        t.await.unwrap();
                    }
                }));
            }
            let t = tree.clone();
            tasks.push(spawn(async move { t.open_at_ends().await }));
            for t in tasks {
                t.await.unwrap();
            }
            tree.check_end().await;
        })
    });
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things. They are
// from the list in spec/README.md.
// -------------------------------------------------------------------

/// A search doesn't compare its key with the high key.
pub(super) const NEVER_RIGHT: &str = "never_right";
/// The new page doesn't inherit the flag.
pub(super) const FLAG_LOST: &str = "flag_lost";
/// The flag is cleared on the page that was split first, without looking at
/// `next`.
pub(super) const FLAG_OF_CHILD: &str = "flag_of_child";
/// Allocating the new page reads the segment headers from the root.
pub(super) const ALLOC_LATCHES_ROOT: &str = "alloc_latches_root";
/// A merge doesn't take over the flag of the page that goes.
pub(super) const MERGE_LOSES_FLAG: &str = "merge_loses_flag";
/// A search lets go of a page before it has latched the next one, below it or
/// to the right.
pub(super) const SEARCH_RELEASES_FIRST: &str = "search_releases_first";
/// The same in a search that doesn't wait.
pub(super) const TRY_RELEASES_FIRST: &str = "try_releases_first";
/// A merge in steps latches the page before its father.
pub(super) const MERGE_LATCHES_FATHER_LAST: &str = "merge_latches_father_last";
/// A shift doesn't change the key in the father.
pub(super) const SHIFT_KEEPS_KEY: &str = "shift_keeps_key";
/// A restored cursor waits for the page where it was stored. Not in the model.
pub(super) const RESTORE_WAITS: &str = "restore_waits";
/// A cursor that turns round goes below the limit of the page without looking
/// whether rows came to it. Not in the model.
pub(super) const TURN_SKIPS_ROWS: &str = "turn_skips_rows";

/// A change of the tree latches a leaf before the one on its left.
pub(super) const LEFT_LAST: &str = "left_last";

fn finds(bug: &str, message: &str) {
    let test =
        concat!(module_path!(), "::searches_and_scans_meet_unfinished_splits");
    assert_bug_is_found(test, bug, message);
}

#[test]
fn planted_wait_for_a_stored_page_is_found() {
    let test = concat!(
        module_path!(),
        "::a_stored_position_meets_a_page_of_another_index"
    );
    assert_bug_shows(test, RESTORE_WAITS, &["deadlock", LEFT_AFTER_RIGHT]);
}

/// An insert that goes to the right after an unfinished split waits for the
/// right page with the left one latched.
#[test]
fn planted_wrong_order_of_neighbours_is_found() {
    let test =
        concat!(module_path!(), "::searches_and_scans_meet_unfinished_splits");
    assert_bug_shows(test, LEFT_LAST, &["deadlock", LEFT_AFTER_RIGHT]);
}

#[test]
fn planted_missing_high_key_check_is_found() {
    let test =
        concat!(module_path!(), "::searches_and_scans_meet_unfinished_splits");
    // A writer can also put its row into the wrong page, and the next split
    // of that page notices it.
    let messages = [NOT_FOUND, "isn't below the high key"];
    assert_bug_shows(test, NEVER_RIGHT, &messages);
}

#[test]
fn planted_lost_flag_is_found() {
    finds(FLAG_LOST, WRONG_LEVEL);
}

#[test]
fn planted_flag_of_the_wrong_page_is_found() {
    finds(FLAG_OF_CHILD, WRONG_LEVEL);
}

#[test]
fn planted_latch_of_the_root_is_found() {
    let test =
        concat!(module_path!(), "::searches_and_scans_meet_unfinished_splits");
    // A plain function doesn't wait for the root any more: it stops.
    let stops = "not in the plan: PageLatch";
    let messages = ["deadlock", FATHER_AFTER_CHILD, stops];
    assert_bug_shows(test, ALLOC_LATCHES_ROOT, &messages);
}

#[test]
fn planted_merge_without_the_flag_is_found() {
    finds(MERGE_LOSES_FLAG, WRONG_LEVEL);
}

#[test]
fn planted_early_release_by_a_search_is_found() {
    finds(SEARCH_RELEASES_FIRST, "");
}

#[test]
fn planted_early_release_by_a_try_is_found() {
    finds(TRY_RELEASES_FIRST, "");
}

#[test]
fn planted_early_release_by_a_scan_is_found() {
    finds(RELEASE_FIRST, "");
}

#[test]
fn planted_wrong_order_of_a_merge_is_found() {
    let test =
        concat!(module_path!(), "::searches_and_scans_meet_unfinished_splits");
    // While neither page is latched, another merge can also free the page, and
    // `btr_page_free_low` fills it with zeros. Then its heap ends before it
    // begins, or a search finds it and fails with `Corruption`. In the right
    // order, the father stays latched from when the number of the page is read
    // until the page is latched, and nobody frees a page without the latch of
    // its father. The father can also change meanwhile, and then the merge goes
    // on with the wrong node pointer.
    let messages = [
        "deadlock",
        FATHER_AFTER_CHILD,
        WRONG_LEVEL,
        "attempt to subtract with overflow",
        "Corruption",
    ];
    assert_bug_shows(test, MERGE_LATCHES_FATHER_LAST, &messages);
}

#[test]
fn planted_shift_without_the_father_is_found() {
    finds(SHIFT_KEEPS_KEY, "");
}

#[test]
fn planted_skipped_rows_are_found() {
    finds(TURN_SKIPS_ROWS, WRONG_ROWS);
}
