//! Tests of merging, shifting and lifting in the prefix format, and of the
//! rest of the tree with empty leaves.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use rand::{Rng, SeedableRng, seq::SliceRandom};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use crate::{
    btr::{
        btr0btr::{
            btr_page_get_next, btr_page_get_prev, btr_page_reorganize,
            btr_validate_index, dict_index_build_node_ptr, frame_mut,
        },
        btr0btr_tests::tests::{
            SPACE, height, leaf_pages, new_prefix_tree, new_prefix_tree_of,
            new_tree_of, position, scan, tree_delete, tree_delete_in_steps,
            tree_insert, tree_update, validate,
        },
        btr0cur::{BtrCur, btr_cur_delete_on_leaf},
        btr0io::{BtrIo, MemBtr, PageLatch},
        btr0merge::{btr_merge_if_useful, btr_merge_in_steps},
        btr0pcur::{BtrPcur, RelPos},
        btr0types::{BTR_MODIFY_LEAF, BTR_MODIFY_TREE, BTR_SEARCH_LEAF},
    },
    fsp::fsp0fsp::fsp_validate,
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{PageId, TrxId},
    lock::{
        lock0lock::LockSys,
        lock0trx::{IsolationLevel, LockTrx, TrxHandle},
        lock0types::{
            LOCK_GAP, LOCK_REC_NOT_GAP, LockIndex, LockMode, PageRef,
        },
    },
    page::{
        page0cur::{PAGE_CUR_LE, page_cur_delete_rec_logged},
        page0key::page_rec_get_offsets,
        page0page::{
            PAGE_HEAP_NO_SUPREMUM, page_dir_get_n_heap, page_get_infimum_rec,
            page_get_n_left_out, page_get_n_recs, page_get_user_recs,
            page_rec_get_heap_no, page_rec_get_next,
        },
    },
    rem::rem0types::IndexDef,
    tests::{
        test0rules::{Plant, plant},
        test0utils::{block, kv_key_bytes, kv_rec_key, kv_tuple},
    },
};

type Model = BTreeMap<u32, Option<Vec<u8>>>;

/// How often a run came to the interesting cases.
#[derive(Default, Debug)]
struct Seen {
    height: usize,
    empty_leaves: usize,
    emptied_trees: usize,
}

fn val(key: u32, len: usize) -> Option<Vec<u8>> {
    Some(vec![key as u8; len])
}

/// Deletes the row `key` and doesn't look whether the leaf is worth
/// merging, like the new scheme, in which that is done later.
pub(super) fn delete_only(io: &mut MemBtr, index: &IndexDef, key: u32) {
    let mut cur = BtrCur::for_index(index);
    assert!(position(io, index, key, BTR_MODIFY_LEAF, &mut cur));
    frame_mut(io, cur.page)
        .unwrap()
        .redo(|p, r| {
            let offsets = page_rec_get_offsets(p, cur.rec, index, usize::MAX)?;
            page_cur_delete_rec_logged(p, None, cur.rec, index, &offsets, r)
        })
        .unwrap();
    io.modify_clock_inc(cur.page);
    block(io.commit()).unwrap();
}

/// Merges the leaf for `key`, which may be empty, if it is worth it.
fn merge_at(io: &mut MemBtr, index: &IndexDef, key: u32, in_steps: bool) {
    let (tuple, rec) = {
        let t = crate::tests::test0utils::kv_tuple(index, key, Some(&[]));
        crate::rem::rem0rec::rec_convert_dtuple_to_owned(index, &t, 0).unwrap()
    };
    let key_ptr = dict_index_build_node_ptr(index, &tuple, rec, 0, 0).unwrap();
    if in_steps {
        return block(btr_merge_in_steps(io, index, &key_ptr)).unwrap();
    }
    let mut cur = BtrCur::for_index(index);
    position(io, index, key, BTR_MODIFY_TREE, &mut cur);
    btr_merge_if_useful(io, index, cur.page, &key_ptr).unwrap();
    block(io.commit()).unwrap();
}

/// The keys as a cursor sees them that stores its position after each row,
/// like the row layer, and sometimes between the rows. (Not always, because
/// a position between two pages can be restored on the first of them.)
pub(super) fn keys_with_stops(
    io: &mut MemBtr,
    index: &IndexDef,
    up: bool,
    rng: &mut ChaCha8Rng,
) -> Vec<u32> {
    let mut pcur = BtrPcur::new(index);
    block(pcur.open_at_index_side(io, up, index, BTR_SEARCH_LEAF)).unwrap();
    let mut keys = vec![];
    loop {
        let mut pending = false;
        if pcur.is_on_user_rec() || rng.random_bool(0.3) {
            pcur.store_position(io, index).unwrap();
            let rel = pcur.rel_pos().unwrap();
            block(io.commit()).unwrap();
            // As after a change, so that it has to search again.
            io.modify_clock_inc(pcur.page());
            block(pcur.restore_position(io, index, BTR_SEARCH_LEAF)).unwrap();
            // Like `sel_restore_position`.
            let at_row = pcur.is_on_user_rec();
            pending = at_row
                && match rel {
                    RelPos::On => false,
                    RelPos::After | RelPos::AfterLastInTree => up,
                    _ => !up,
                };
        }
        if !pending {
            let moved = if up {
                block(pcur.move_to_next(io)).unwrap()
            } else {
                block(pcur.move_to_prev(io, index)).unwrap()
            };
            if !moved {
                break;
            }
        }
        if pcur.is_on_user_rec() {
            let p = block(io.page(SPACE, pcur.page().page_no)).unwrap();
            keys.push(kv_rec_key(p, index, pcur.rec()));
        }
    }
    block(io.commit()).unwrap();
    if !up {
        keys.reverse();
    }
    keys
}

/// Whether the tree is valid and has the rows of `model`.
fn check(
    io: &mut MemBtr,
    index: &IndexDef,
    model: &Model,
    seen: &mut Seen,
    rng: &mut ChaCha8Rng,
) -> Result<(), String> {
    block(btr_validate_index(io, index))?;
    seen.height = seen.height.max(height(io, index));
    let leaves = leaf_pages(io, index);
    for &page_no in &leaves {
        let n = page_get_n_recs(io.spaces.frame(SPACE, page_no).unwrap());
        seen.empty_leaves += usize::from(leaves.len() > 1 && n == 0);
    }
    if !scan(io, index).into_iter().eq(model.clone()) {
        return Err("the rows differ".into());
    }
    for up in [true, false] {
        if !keys_with_stops(io, index, up, rng).iter().eq(model.keys()) {
            return Err(format!("the rows of a cursor differ, up: {up}"));
        }
    }
    Ok(())
}

/// How long the keys of a tree are.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Keys {
    Short,
    /// Those of [`kv_key_bytes`].
    Mixed,
    /// Only those over 1,500 bytes. Inner pages have few of them, and often no
    /// room for another one.
    Long,
}

/// Random inserts, updates and deletes, and leaves that are merged late.
fn run(
    seed: u64,
    keys: Keys,
    truncated: bool,
    in_steps: bool,
    seen: &mut Seen,
) -> Result<(), String> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let (mut io, index) =
        new_prefix_tree_of(keys != Keys::Short, truncated, 8192);
    let io = &mut io;
    let mut model = Model::new();
    let n_keys = 1500;
    let is_long = |k: &u32| kv_key_bytes(&index, *k).len() > 1500;
    let keys: Vec<u32> = (0..)
        .filter(|k| keys != Keys::Long || is_long(k))
        .take(n_keys)
        .collect();
    for round in 0..6 {
        // The tree grows and shrinks. When it shrinks, rows go in ranges.
        for _ in 0..if round % 2 == 0 { n_keys } else { 40 } {
            let at = rng.random_range(0..n_keys);
            let k = keys[at];
            let len = rng.random_range(0..400);
            if round % 2 == 0 {
                let v = val(rng.random(), len);
                if model.insert(k, v.clone()).is_some() {
                    tree_update(io, &index, k, v.as_deref()).unwrap();
                } else {
                    tree_insert(io, &index, k, v.as_deref()).unwrap();
                }
                continue;
            }
            let late = rng.random_bool(0.6);
            let end = n_keys.min(at + rng.random_range(1..120));
            for &k in &keys[at..end] {
                if !model.contains_key(&k) {
                    continue;
                }
                if late {
                    delete_only(io, &index, k);
                } else if in_steps {
                    assert!(tree_delete_in_steps(io, &index, k));
                } else {
                    tree_delete(io, &index, k).unwrap();
                }
                model.remove(&k);
            }
            if rng.random_bool(0.03) {
                check(io, &index, &model, seen, &mut rng)?;
            }
            if rng.random_bool(0.5) {
                merge_at(
                    io,
                    &index,
                    keys[rng.random_range(0..n_keys)],
                    in_steps,
                );
            }
        }
        check(io, &index, &model, seen, &mut rng)?;
    }
    for &k in &keys {
        if model.remove(&k).is_some() {
            delete_only(io, &index, k);
        }
    }
    check(io, &index, &model, seen, &mut rng)?;
    // Every leaf is empty now, and merging them leaves only the root.
    let mut keys = keys;
    keys.shuffle(&mut rng);
    for k in keys {
        merge_at(io, &index, k, in_steps);
    }
    check(io, &index, &model, seen, &mut rng)?;
    seen.emptied_trees += usize::from(height(io, &index) == 1);
    fsp_validate(io, SPACE).unwrap();
    Ok(())
}

#[rstest]
fn random_changes_with_late_merges(
    #[values(Keys::Short, Keys::Mixed, Keys::Long)] keys: Keys,
    #[values(false, true)] truncated: bool,
    #[values(false, true)] in_steps: bool,
) {
    let mut seen = Seen::default();
    let seeds = 2;
    for seed in 0..seeds {
        run(seed, keys, truncated, in_steps, &mut seen)
            .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
    }
    assert!(seen.empty_leaves > 3, "{seen:?}");
    assert_eq!(seen.emptied_trees, seeds as usize, "{seen:?}");
    let height = match keys {
        Keys::Short => 2,
        Keys::Mixed => 3,
        Keys::Long => 5,
    };
    assert_eq!(seen.height, height, "{seen:?}");
}

#[test]
fn planted_mistake_is_found() {
    plant(Some(Plant::MergeLeavesHighKey));
    let found = std::panic::catch_unwind(|| {
        run(0, Keys::Mixed, false, false, &mut Seen::default())
    });
    plant(None);
    assert!(!matches!(found, Ok(Ok(()))));
}

/// Losing a low key, or keeping the old one when a node pointer moves to the
/// neighbour, is found.
#[rstest]
#[case(Plant::LowKeyLost)]
#[case(Plant::ShiftKeepsLowKey)]
fn planted_wrong_low_keys_are_found(#[case] bug: Plant) {
    plant(Some(bug));
    let found = (0..3).any(|from| {
        std::panic::catch_unwind(|| queue(from, true, true)).is_err()
    });
    plant(None);
    assert!(found);
}

/// A queue: rows go at one place until a tree of three levels is empty. On
/// the way, no empty leaves are left behind.
#[rstest]
fn a_queue_leaves_no_pages_behind(
    #[values(0, 1, 2)] from: u32,
    #[values(false, true)] truncated: bool,
    #[values(false, true)] in_steps: bool,
) {
    queue(from, truncated, in_steps);
}

fn queue(from: u32, truncated: bool, in_steps: bool) {
    let (mut io, index) = new_prefix_tree_of(true, truncated, 4096);
    let n = 2500u32;
    for k in 0..n {
        tree_insert(&mut io, &index, k, val(k, 60).as_deref()).unwrap();
    }
    assert!(height(&mut io, &index) >= 3);
    let keys: Vec<u32> = match from {
        0 => (0..n).collect(),
        1 => (0..n).rev().collect(),
        _ => (n / 2..n).chain((0..n / 2).rev()).collect(),
    };
    for (i, k) in keys.into_iter().enumerate() {
        assert!(if in_steps {
            tree_delete_in_steps(&mut io, &index, k)
        } else {
            tree_delete(&mut io, &index, k).unwrap()
        });
        if i % 100 == 0 {
            validate(&mut io, &index);
        }
        if i % 5 == 0 {
            let leaves = leaf_pages(&mut io, &index);
            let empty = leaves.iter().filter(|&&page_no| {
                page_get_n_recs(io.spaces.frame(SPACE, page_no).unwrap()) == 0
            });
            assert_eq!(empty.count(), 0, "after {i}");
        }
    }
    validate(&mut io, &index);
    assert_eq!(height(&mut io, &index), 1);
    let root = PageId { space_id: SPACE, page_no: index.page };
    let p = io.spaces.frame(root.space_id, root.page_no).unwrap();
    assert_eq!(page_get_n_recs(p), 0);
    fsp_validate(&mut io, SPACE).unwrap();
}

/// A cursor behind the last row of a leaf sees the rows that a merge has
/// moved there meanwhile, although no row of the leaf itself has changed.
#[test]
fn a_stored_position_sees_moved_rows() {
    let (mut io, index) = new_prefix_tree(false, 64);
    let io = &mut io;
    for k in 0..600 {
        tree_insert(io, &index, k, val(k, 100).as_deref()).unwrap();
    }
    let n_leaves = leaf_pages(io, &index).len();
    // Few rows stay on the first leaf, but too many for a merge.
    let mut pcur = BtrPcur::new(&index);
    let open = |io: &mut MemBtr, pcur: &mut BtrPcur| {
        block(pcur.open_at_index_side(io, true, &index, BTR_SEARCH_LEAF))
            .unwrap();
        let mut last = 0;
        loop {
            block(pcur.move_to_next(io)).unwrap();
            if pcur.is_after_last_on_page() {
                return last;
            }
            let p = block(io.page(SPACE, pcur.page().page_no)).unwrap();
            last = kv_rec_key(p, &index, pcur.rec());
        }
    };
    let last = open(io, &mut pcur);
    block(io.commit()).unwrap();
    for k in (0..last).step_by(3) {
        delete_only(io, &index, k);
    }
    assert_eq!(open(io, &mut pcur), last);
    block(io.commit()).unwrap();
    // Now the merge finds room without changing where the rows are.
    block(io.latch_page(pcur.page(), PageLatch::X)).unwrap();
    assert!(btr_page_reorganize(io, pcur.page(), &index).unwrap());
    block(io.commit()).unwrap();
    assert_eq!(open(io, &mut pcur), last);
    pcur.store_position(io, &index).unwrap();
    block(io.commit()).unwrap();
    let mut k = last + 1;
    while leaf_pages(io, &index).len() == n_leaves {
        tree_delete(io, &index, k).unwrap();
        k += 1;
    }
    block(pcur.restore_position(io, &index, BTR_SEARCH_LEAF)).unwrap();
    if !pcur.is_on_user_rec() {
        block(pcur.move_to_next_user_rec(io)).unwrap();
    }
    let p = block(io.page(SPACE, pcur.page().page_no)).unwrap();
    assert_eq!(kv_rec_key(p, &index, pcur.rec()), k);
    block(io.commit()).unwrap();
}

/// A stored position isn't used any more when its page was freed.
#[rstest]
fn a_stored_position_outlives_its_page(#[values(false, true)] in_steps: bool) {
    let (mut io, index) = new_prefix_tree(true, 64);
    let io = &mut io;
    for k in 0..300 {
        tree_insert(io, &index, k, val(k, 100).as_deref()).unwrap();
    }
    let second = leaf_pages(io, &index)[1];
    let first_of = |io: &mut MemBtr, page_no| {
        let p = io.spaces.frame(SPACE, page_no).unwrap();
        let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
        (kv_rec_key(p, &index, rec), page_get_n_recs(p) as u32)
    };
    // Few rows stay on the second leaf, and nobody changes it after that but
    // the merge.
    let (low, n) = first_of(io, second);
    for k in low + 5..low + n {
        delete_only(io, &index, k);
    }
    let mut pcur = BtrPcur::new(&index);
    let row = kv_tuple(&index, low + 2, None);
    block(pcur.open(io, &index, &row, PAGE_CUR_LE, BTR_SEARCH_LEAF)).unwrap();
    assert_eq!(pcur.page().page_no, second);
    pcur.store_position(io, &index).unwrap();
    block(io.commit()).unwrap();
    for k in 0..low {
        if in_steps {
            assert!(tree_delete_in_steps(io, &index, k));
        } else {
            assert!(tree_delete(io, &index, k).unwrap());
        }
    }
    assert!(!leaf_pages(io, &index).contains(&second));
    assert!(
        block(pcur.restore_position(io, &index, BTR_SEARCH_LEAF)).unwrap()
    );
    assert_ne!(pcur.page().page_no, second);
    let p = block(io.page(SPACE, pcur.page().page_no)).unwrap();
    assert_eq!(kv_rec_key(p, &index, pcur.rec()), low + 2);
    block(io.commit()).unwrap();
}

/// Deletes `key`, and returns whether that tried to merge its leaf.
fn delete(
    io: &mut MemBtr,
    index: &IndexDef,
    key: u32,
    in_steps: bool,
) -> bool {
    let mut cur = BtrCur::for_index(index);
    assert!(position(io, index, key, BTR_MODIFY_LEAF, &mut cur));
    let done = block(waiting(io, |io| {
        btr_cur_delete_on_leaf(io, &mut cur, index, in_steps)
    }));
    block(io.commit()).unwrap();
    if let Some(key) = cur.merge.take() {
        block(btr_merge_in_steps(io, index, &key)).unwrap();
        return true;
    }
    let done = done.unwrap();
    if !done {
        assert!(tree_delete(io, index, key).unwrap());
    }
    !done
}

/// Deletes rarely try a merge in vain, and still the tree doesn't keep many more
/// leaves than its rows need.
#[rstest]
#[case::plain(false, false)]
#[case::prefixes(true, false)]
#[case::in_steps(true, true)]
fn few_merges_are_tried_in_vain(
    #[case] prefixes: bool,
    #[case] in_steps: bool,
) {
    const ROWS: u32 = 6000;
    let (mut io, index) = match prefixes {
        true => new_prefix_tree(false, 1024),
        false => new_tree_of(true, 1024, 0),
    };
    let io = &mut io;
    for k in 0..ROWS {
        tree_insert(io, &index, k, val(k, 60).as_deref()).unwrap();
    }
    let full = leaf_pages(io, &index).len();
    let mut keys: Vec<u32> = (0..ROWS).collect();
    keys.shuffle(&mut ChaCha8Rng::seed_from_u64(1));
    let mut tries = 0;
    for (i, k) in (1..).zip(keys) {
        tries += usize::from(delete(io, &index, k, in_steps));
        if i % (ROWS / 10) == 0 {
            // As many leaves as if each was half full, and a few more.
            let leaves = leaf_pages(io, &index).len();
            let needed = full * (ROWS - i) as usize / ROWS as usize;
            assert!(leaves <= 2 * needed + 3, "{leaves} {needed} after {i}");
        }
    }
    validate(io, &index);
    // Two for each leaf that goes, and a few more. It would be 1800 if every
    // delete from a leaf that is less than half full tried.
    assert!(tries < 3 * full, "{tries} tries for {full} leaves");
}

/// Updates that make rows shorter free pages. Later updates of the small leaves
/// that are left don't need the exclusive index latch.
#[test]
fn few_updates_need_the_exclusive_latch() {
    const ROWS: u32 = 4000;
    let (mut io, index) = new_prefix_tree(false, 1024);
    let io = &mut io;
    for k in 0..ROWS {
        tree_insert(io, &index, k, val(k, 200).as_deref()).unwrap();
    }
    let full = leaf_pages(io, &index).len();
    let mut keys: Vec<u32> = (0..ROWS).collect();
    keys.shuffle(&mut ChaCha8Rng::seed_from_u64(1));
    let mut update = |k: u32, len: usize| {
        usize::from(
            tree_update(io, &index, k, val(k, len).as_deref()).unwrap(),
        )
    };
    let tries: usize = keys.iter().map(|&k| update(k, 20)).sum();
    assert!(tries < 3 * full, "{tries} tries for {full} leaves");
    let later: usize =
        keys.iter().map(|&k| update(k, 15 + k as usize % 11)).sum();
    // It would be hundreds if every update of a leaf that is less than half
    // full needed it.
    assert!(later < 10, "{later}");
    let left = leaf_pages(io, &index).len();
    assert!(left <= full / 2, "{left} of {full} leaves");
    validate(io, &index);
}

/// An update leaves its row on the page, so it doesn't try a merge just because
/// that is the only one. And there is nothing to merge the root with.
#[test]
fn updates_of_a_lone_row_or_the_root_try_no_merge() {
    let (mut io, index) = new_prefix_tree(false, 64);
    let io = &mut io;
    let mut n = 0;
    while leaf_pages(io, &index).len() < 3 {
        tree_insert(io, &index, n, val(n, 700).as_deref()).unwrap();
        n += 1;
        if n == 10 {
            // 10 rows on the root: from almost half a page to nearly nothing.
            for k in 0..n {
                let v = val(k, 10);
                assert!(!tree_update(io, &index, k, v.as_deref()).unwrap());
            }
        }
    }
    // The last leaf has one row.
    let last = *leaf_pages(io, &index).last().unwrap();
    let p = block(io.page(SPACE, last)).unwrap();
    assert_eq!(page_get_n_recs(p), 1);
    // It is longer than the step between two tries, but what goes is less.
    for len in [1200, 1210, 1190, 1200] {
        let v = val(n, len);
        assert!(!tree_update(io, &index, n - 1, v.as_deref()).unwrap());
    }
    validate(io, &index);
}

struct Trx(TrxId);

impl LockTrx for Trx {
    fn id(&self) -> TrxId {
        self.0
    }

    fn undo_no(&self) -> u64 {
        0
    }

    fn isolation_level(&self) -> IsolationLevel {
        IsolationLevel::RepeatableRead
    }
}

/// The locks of [`lock_all`]: what a key's row, or the gap behind it if it is
/// the last one on its page, is locked by.
struct Locked {
    sys: LockSys,
    /// Each key, with the key after it.
    keys: Vec<(u32, Option<u32>)>,
    /// The keys that were last on a page.
    last: BTreeSet<u32>,
    left_out: BTreeMap<u32, usize>,
}

/// The transactions that lock the row `key`, wait for it, and lock the gap
/// behind it.
fn trxs(key: u32) -> [TrxId; 3] {
    [0, 1, 2].map(|i| TrxId(u64::from(key) * 3 + i + 1))
}

/// The rows of each leaf, with the heap numbers.
fn leaf_rows(
    io: &mut MemBtr,
    index: &IndexDef,
) -> Vec<(u32, Vec<(u32, usize)>)> {
    let pages = leaf_pages(io, index);
    let mut rows = |page_no| {
        let p = io.spaces.frame(SPACE, page_no).unwrap();
        let recs = page_get_user_recs(p).unwrap();
        recs.into_iter()
            .map(|r| (kv_rec_key(p, index, r), page_rec_get_heap_no(p, r)))
            .collect()
    };
    pages.into_iter().map(|no| (no, rows(no))).collect()
}

/// Locks all rows and the end of each leaf, each for a transaction of its own,
/// and lets another one wait for each row.
fn lock_all(io: &mut MemBtr, index: &IndexDef) -> Locked {
    let sys = LockSys::with_lock_wait_timeout(None);
    let lidx = LockIndex { table_id: index.table_id, index_id: index.id };
    let (mut last, mut left_out) = (BTreeSet::new(), BTreeMap::new());
    let leaves = leaf_rows(io, index);
    for (page_no, rows) in &leaves {
        let p = io.spaces.frame(SPACE, *page_no).unwrap();
        left_out.insert(*page_no, page_get_n_left_out(p));
        let id = PageId { space_id: SPACE, page_no: *page_no };
        let page = PageRef::new(id, page_dir_get_n_heap(p));
        let lock = |id: TrxId, mode, heap_no| {
            let trx: TrxHandle = Arc::new(Trx(id));
            let table = sys.lock_table(0, &trx, index.table_id, LockMode::IX);
            assert!(table.unwrap().is_granted());
            sys.rec_lock(false, mode, page, heap_no, lidx, &trx).unwrap()
        };
        let x = LockMode::X.bits();
        for &(key, heap_no) in rows {
            let [owner, waiter, _] = trxs(key);
            assert!(lock(owner, x | LOCK_REC_NOT_GAP, heap_no).is_granted());
            // Dropping the wait would end it.
            let wait = lock(waiter, x | LOCK_REC_NOT_GAP, heap_no);
            assert!(!wait.is_granted());
            std::mem::forget(wait);
        }
        if let Some(&(key, _)) = rows.last() {
            let gap = lock(trxs(key)[2], x | LOCK_GAP, PAGE_HEAP_NO_SUPREMUM);
            assert!(gap.is_granted());
            last.insert(key);
        }
    }
    io.set_lock_sys(Some(sys.clone()));
    let keys: Vec<u32> =
        leaves.iter().flat_map(|(_, r)| r).map(|r| r.0).collect();
    let next = keys.iter().copied().skip(1).map(Some).chain([None]);
    let keys = keys.iter().copied().zip(next).collect();
    Locked { sys, keys, last, left_out }
}

/// Checks that the locks are where the rows are now. Returns how many leaves
/// that were there before leave out more, and how many leave out less.
fn check_locks(
    io: &mut MemBtr,
    index: &IndexDef,
    Locked { sys, keys, last, left_out }: Locked,
) -> Result<[usize; 2], String> {
    io.set_lock_sys(None);
    sys.validate()?;
    let mut now = BTreeMap::new();
    let mut changed = [0; 2];
    let leaves = leaf_rows(io, index);
    let all: Vec<u32> =
        leaves.iter().flat_map(|(_, r)| r).map(|r| r.0).collect();
    for (page_no, rows) in &leaves {
        let p = io.spaces.frame(SPACE, *page_no).unwrap();
        if let Some(&old) = left_out.get(page_no) {
            let new = page_get_n_left_out(p);
            changed[0] += usize::from(new > old);
            changed[1] += usize::from(new < old);
        }
        for (i, &(key, heap_no)) in rows.iter().enumerate() {
            let behind =
                rows.get(i + 1).map_or(PAGE_HEAP_NO_SUPREMUM, |r| r.1);
            now.insert(key, (*page_no, heap_no, behind));
        }
    }
    let has = |trx: TrxId, page_no, heap_no, waits| {
        let page = PageId { space_id: SPACE, page_no };
        sys.rec_locks_on(page, heap_no)
            .iter()
            .any(|l| l.trx_id == trx && l.is_waiting() == waits)
    };
    for (key, next) in keys {
        let (page_no, heap_no, behind) = now[&key];
        let [owner, waiter, gap] = trxs(key);
        if !has(owner, page_no, heap_no, false) {
            return Err(format!("the row {key} isn't locked"));
        }
        if !has(waiter, page_no, heap_no, true) {
            return Err(format!("nobody waits for the row {key}"));
        }
        // A new row in the gap has the lock only if the insert asks for it.
        let at = all.binary_search(&key).unwrap();
        if last.contains(&key)
            && all.get(at + 1).copied() == next
            && !has(gap, page_no, behind, false)
        {
            return Err(format!("the gap behind {key} isn't locked"));
        }
    }
    Ok(changed)
}

/// Splits and merges of leaves with locks, some of which change what the
/// records leave out. Returns how often it became more, and how often less.
fn run_with_locks(seed: u64, in_steps: bool) -> Result<[usize; 2], String> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let (mut io, index) = new_prefix_tree_of(true, true, 4096);
    let io = &mut io;
    let mut changed = [0; 2];
    let mut add = |[more, less]: [usize; 2]| {
        changed[0] += more;
        changed[1] += less;
    };
    let n_keys = 1200;
    let mut keys: Vec<u32> = (0..n_keys).collect();
    keys.shuffle(&mut rng);
    for some in keys.chunks(20) {
        let locked = lock_all(io, &index);
        for &k in some {
            let v = val(k, rng.random_range(0..400));
            tree_insert(io, &index, k, v.as_deref()).unwrap();
        }
        add(check_locks(io, &index, locked)?);
        block(btr_validate_index(io, &index))?;
    }
    let (gone, _) = keys.split_at(keys.len() * 9 / 10);
    for &k in gone {
        delete_only(io, &index, k);
    }
    for some in (0..n_keys).collect::<Vec<_>>().chunks(20) {
        let locked = lock_all(io, &index);
        for &k in some {
            merge_at(io, &index, k, in_steps);
        }
        add(check_locks(io, &index, locked)?);
        block(btr_validate_index(io, &index))?;
    }
    Ok(changed)
}

/// When a split or a merge changes what the records of a page leave out, the
/// page is laid out anew, and the locks go with the rows: also those that
/// somebody waits for, and those of the gap at the end of the page.
#[rstest]
fn locks_follow_rows_to_new_places(#[values(false, true)] in_steps: bool) {
    let mut changed = [0; 2];
    for seed in 0..3 {
        let [more, less] = run_with_locks(seed, in_steps).unwrap();
        changed = [changed[0] + more, changed[1] + less];
    }
    assert!(changed.iter().all(|&n| n > 10), "{changed:?}");
}

#[test]
fn planted_locks_at_old_places_are_found() {
    plant(Some(Plant::LimitsLeaveLocks));
    let e = (0..3).find_map(|seed| run_with_locks(seed, false).err());
    plant(None);
    let e = e.unwrap();
    assert!(e.contains("lock") || e.contains("waits"), "{e}");
}

/// In a queue, rows come at the end of a range and go at its start, next to the
/// end of the range before. If a full page is split there, the next delete must
/// not merge the two parts, or the insert after it splits them again.
#[rstest]
#[case::plain(false, false)]
#[case::prefixes(true, false)]
#[case::truncated(true, true)]
fn a_merged_page_is_not_split_at_once(
    #[case] prefixes: bool,
    #[case] truncated: bool,
) {
    const RANGES: usize = 6;
    const ROWS: u32 = 900;
    let (mut io, index) = match prefixes {
        true => new_prefix_tree_of(false, truncated, 1024),
        false => new_tree_of(true, 1024, 0),
    };
    let io = &mut io;
    let key = |range: usize, nth: u32| range as u32 * 1_000_000 + nth;
    let n_recs = |io: &mut MemBtr, page_no| {
        let n = page_get_n_recs(block(io.page(SPACE, page_no)).unwrap());
        block(io.commit()).unwrap();
        n
    };
    let insert = |io: &mut MemBtr, key| {
        let mut cur = BtrCur::for_index(&index);
        position(io, &index, key, BTR_SEARCH_LEAF, &mut cur);
        block(io.commit()).unwrap();
        let page_no = cur.page.page_no;
        let before = n_recs(io, page_no);
        tree_insert(io, &index, key, Some(b"0123")).unwrap();
        (n_recs(io, page_no) != before + 1).then_some(page_no)
    };
    let mut ranges = [(0, 0); RANGES];
    for (r, range) in ranges.iter_mut().enumerate() {
        for _ in 0..ROWS {
            insert(io, key(r, range.1));
            range.1 += 1;
        }
    }
    // When rows were merged into a page.
    let mut merged = BTreeMap::new();
    let (mut n_splits, mut n_merges, mut n_again) = (0, 0, 0);
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    for i in 0..6000 {
        let r = rng.random_range(0..RANGES);
        if let Some(page_no) = insert(io, key(r, ranges[r].1)) {
            n_splits += 1;
            let at = merged.get(&page_no);
            n_again += usize::from(at.is_some_and(|at| i - at < 50));
        }
        ranges[r].1 += 1;
        let r = rng.random_range(0..RANGES);
        if ranges[r].0 == ranges[r].1 {
            continue;
        }
        let key = key(r, ranges[r].0);
        let mut cur = BtrCur::for_index(&index);
        assert!(position(io, &index, key, BTR_SEARCH_LEAF, &mut cur));
        let p = block(io.page(SPACE, cur.page.page_no)).unwrap();
        let near =
            [btr_page_get_prev(p), cur.page.page_no, btr_page_get_next(p)];
        block(io.commit()).unwrap();
        let near = near
            .into_iter()
            .filter(|&no| no != crate::dict::dict0mem::FIL_NULL);
        let near: Vec<_> = near.map(|no| (no, n_recs(io, no))).collect();
        delete(io, &index, key, prefixes);
        for (page_no, before) in near {
            if n_recs(io, page_no) > before {
                n_merges += 1;
                merged.insert(page_no, i);
            }
        }
        ranges[r].0 += 1;
    }
    validate(io, &index);
    assert!(n_splits > 5 && n_merges > 0, "{n_splits} {n_merges}");
    assert_eq!(n_again, 0, "of {n_splits}, {n_merges} merges");
}
