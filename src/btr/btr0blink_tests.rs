//! Searches in trees of three levels in the prefix format whose node
//! pointers are partly missing, as if splits were under way or a crash had
//! come between their steps. The trees are made by hand.

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, sync::Arc};

    use crate::fut::fut0fut::waiting;
    use crate::{
        btr::{
            btr0blink::{
                UnfinishedSplit, btr_blink_finish, btr_blink_finish_all,
                btr_page_high_key, btr_page_low_key,
            },
            btr0btr::{
                btr_node_ptr_get_child_page_no, btr_page_alloc,
                btr_page_get_next, btr_page_get_prev, btr_page_set_next,
                btr_page_set_prev, btr_set_min_rec_mark, btr_validate_index,
                dict_index_build_node_ptr,
            },
            btr0btr_tests::tests::{
                height, leaf_pages, new_prefix_tree_of, new_tree, tree_delete,
                tree_delete_in_steps, tree_insert, validate,
            },
            btr0cur::{
                BtrCur, btr_cur_open_at_index_side,
                btr_cur_pessimistic_insert, btr_cur_search_to_nth_level,
            },
            btr0io::{BtrIo, MemBtr, Memo, PageLatch},
            btr0merge_tests::keys_with_stops,
            btr0pcur::BtrPcur,
            btr0rea::{btr_leaf_of, btr_leaves_from},
            btr0types::*,
        },
        buf::buf0zip::fil_page_get_type,
        data::data0types::DTuple,
        fil::fil0types::{FILL_NULL, FilPageType},
        fsp::{fsp0fsp::fsp_validate, fsp0types::Direction},
        fut::fut0fut::FilePages,
        ibuf::{
            ibuf0bitmap::{
                ibuf_bitmap_get_bits, ibuf_index_page_calc_free_bits,
            },
            ibuf0types::IBUF_BITMAP_FREE,
        },
        innodb::innodb0types::{DbErr, PageId, TrxId},
        lock::{
            lock0lock::LockSys,
            lock0trx::{IsolationLevel, LockTrx, TrxHandle},
            lock0types::{LOCK_REC_NOT_GAP, LockIndex, LockMode, PageRef},
        },
        page::{
            page0cur::{
                PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE,
                page_cur_search, page_cur_tuple_insert_logged,
            },
            page0key::{page_rec_cmp, page_rec_get_offsets},
            page0page::{
                HighKey, PAGE_UNFINISHED, page_build_high_key,
                page_create_prefix_logged, page_dir_get_n_heap,
                page_get_infimum_rec, page_get_level, page_get_low_key,
                page_get_max_insert_size_after_reorganize, page_get_user_recs,
                page_is_unfinished, page_rec_get_heap_no, page_rec_get_next,
                page_rec_is_infimum, page_rec_is_supremum,
                page_rec_is_user_rec, page_set_high_key_logged,
                page_set_index_id_logged, page_set_level_logged,
                page_validate,
            },
        },
        rem::{
            rem0rec::rec_convert_dtuple_to_owned,
            rem0types::{DICT_CLUSTERED, DICT_NORMALIZED, IndexDef},
        },
        tests::{
            test0rules::{Plant, plant},
            test0utils::{block, kv_key, kv_key_bytes, kv_rec_key, kv_tuple},
        },
    };
    use proptest::prelude::*;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use rstest::rstest;

    const MODES: [usize; 4] =
        [PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE];

    /// A page below the root.
    #[derive(Debug, Clone)]
    struct Node {
        /// Where its keys begin; 0 for the first page of a level.
        low: u32,
        no: u32,
        /// Whether its node pointer is there.
        pointer: bool,
    }

    struct Tree {
        io: MemBtr,
        index: IndexDef,
        /// From the leaves upwards, without the root.
        levels: Vec<Vec<Node>>,
        rows: Vec<u32>,
    }

    /// The node pointer to `child`, which begins at `low`.
    fn node_ptr(index: &IndexDef, low: u32, child: u32) -> DTuple {
        let t = kv_tuple(index, low, None);
        let (b, rec) = rec_convert_dtuple_to_owned(index, &t, 0).unwrap();
        dict_index_build_node_ptr(index, &b, rec, child, 0).unwrap()
    }

    /// Keys are 1 to 60. `leaves` are the lower limits of the leaves, the
    /// first 0, each with whether its pointer is missing. `fathers` are the
    /// same for the level above. The first child of a father has its pointer.
    fn make(
        leaves: &[(u32, bool)],
        fathers: &[(u32, bool)],
        rows: Vec<u32>,
        normalized: bool,
    ) -> Tree {
        let (mut io, mut index) = new_tree(true);
        if normalized {
            // The key of the index is its own normalised form.
            index.type_ |= DICT_NORMALIZED;
        }
        let mut levels = vec![];
        for (level, limits) in [leaves, fathers].into_iter().enumerate() {
            let above: &[_] = if level == 0 { fathers } else { &[(0, false)] };
            let nodes: Vec<Node> = limits
                .iter()
                .map(|&(low, missing)| Node {
                    low,
                    no: btr_page_alloc(
                        &mut io,
                        &index,
                        0,
                        Direction::FspNoDir,
                        level,
                    )
                    .unwrap()
                    .unwrap()
                    .page_no,
                    pointer: !missing || above.iter().any(|a| a.0 == low),
                })
                .collect();
            levels.push(nodes);
        }
        let root = Node { low: 0, no: index.page, pointer: true };
        let mut below: Vec<Node> = vec![];
        for (level, nodes) in levels.iter().chain([&vec![root]]).enumerate() {
            for (i, node) in nodes.iter().enumerate() {
                let next = nodes.get(i + 1);
                let high = next.map_or(u32::MAX, |n| n.low);
                let here = |k: u32| node.low <= k && k < high;
                let tuples: Vec<DTuple> = if level == 0 {
                    rows.iter()
                        .filter(|&&k| here(k))
                        .map(|&k| kv_tuple(&index, k, Some(b"value")))
                        .collect()
                } else {
                    below
                        .iter()
                        .filter(|c| here(c.low) && c.pointer)
                        .map(|c| node_ptr(&index, c.low, c.no))
                        .collect()
                };
                let high_key = next.map(|n| {
                    page_build_high_key(&index, &node_ptr(&index, n.low, 0))
                        .unwrap()
                });
                let flags = match next {
                    Some(n) if !n.pointer => PAGE_UNFINISHED,
                    _ => 0,
                };
                let mut p = block(io.page_mut(index.space, node.no)).unwrap();
                p.redo(|p, r| {
                    page_create_prefix_logged(p, r).unwrap();
                    page_set_level_logged(p, level, r);
                    page_set_index_id_logged(p, index.id, r);
                    for t in &tuples {
                        let at = page_cur_search(p, &index, t, PAGE_CUR_LE)
                            .unwrap();
                        page_cur_tuple_insert_logged(p, at, &index, t, 0, r)
                            .unwrap()
                            .unwrap();
                    }
                    if level > 0 && node.low == 0 {
                        let first =
                            page_rec_get_next(p, page_get_infimum_rec(p));
                        btr_set_min_rec_mark(p, first.unwrap(), r);
                    }
                    let key = high_key.as_ref().map(|(bytes, header)| {
                        HighKey { bytes, header: *header }
                    });
                    assert!(page_set_high_key_logged(p, key, flags, r));
                    page_validate(p, &index).unwrap();
                });
                btr_page_set_next(&mut p, next.map_or(FILL_NULL, |n| n.no));
                // Nobody may follow this link. It leads too far left.
                let prev = if i == 0 { FILL_NULL } else { nodes[0].no };
                btr_page_set_prev(&mut p, prev);
            }
            below = nodes.clone();
        }
        block(io.commit()).unwrap();
        Tree { io, index, levels, rows }
    }

    /// A random tree. With `empty`, leaves can be without rows.
    fn random(rng: &mut ChaCha8Rng, empty: bool) -> Tree {
        let mut leaves = vec![(0, false)];
        let mut fathers = vec![(0, false)];
        for k in 2..=60 {
            if rng.random_bool(0.25) {
                leaves.push((k, rng.random_bool(0.4)));
                if rng.random_bool(0.3) {
                    fathers.push((k, rng.random_bool(0.4)));
                }
            }
        }
        let mut rows: Vec<u32> =
            (1..=60).filter(|_| rng.random_bool(0.5)).collect();
        if !empty {
            for (i, &(low, _)) in leaves.iter().enumerate() {
                let high = leaves.get(i + 1).map_or(61, |l| l.0);
                if !rows.iter().any(|&k| low <= k && k < high) {
                    rows.push(high - 1);
                }
            }
            rows.sort();
        }
        make(&leaves, &fathers, rows, rng.random())
    }

    impl Tree {
        /// The leaf on which a search for `key` ends.
        fn leaf_for(&self, key: u32, mode: usize) -> usize {
            // `L` and `GE` stay left of a limit that is equal to the key.
            let below = match mode {
                PAGE_CUR_LE | PAGE_CUR_G => key + 1,
                _ => key,
            };
            let n = self.levels[0].iter().filter(|l| l.low < below).count();
            n.saturating_sub(1)
        }

        /// Checks where `cur` is and which latches are held, and commits.
        fn check(&mut self, cur: &BtrCur, leaf: usize, latch_mode: usize) {
            let leaves = &self.levels[0];
            let id = |n: &Node| PageId {
                space_id: self.index.space,
                page_no: n.no,
            };
            assert_eq!(cur.page, id(&leaves[leaf]));
            let mut pages: Vec<(PageId, PageLatch)> = self
                .io
                .memo()
                .iter()
                .filter_map(|m| match m {
                    Memo::Page(p, l) => Some((*p, *l)),
                    _ => None,
                })
                .collect();
            let root = self.index.root_page_id();
            if latch_mode == BTR_MODIFY_TREE {
                assert_eq!(self.io.index_latch(root), Some(true));
                let near = leaf.saturating_sub(1)..=leaf + 1;
                for n in near.filter_map(|i| leaves.get(i)) {
                    assert!(pages.contains(&(id(n), PageLatch::X)));
                }
            } else {
                let latch = PageLatch::from_rw(latch_mode);
                assert_eq!(self.io.index_latch(root), None);
                assert_eq!(std::mem::take(&mut pages), [(cur.page, latch)]);
                // Each page was latched before the one that leads to it
                // was given back.
                assert_eq!(self.io.latched_alone, [root]);
            }
            block(self.io.commit()).unwrap();
            self.io.latched_alone.clear();
        }

        fn check_low(&self, cur: &BtrCur, leaf: usize) {
            let low = cur.low.as_ref().map_or(0, |low| {
                assert_eq!(low.n_fields, 1);
                u32::from_be_bytes(low.fields[0].data[..].try_into().unwrap())
            });
            assert_eq!(low, self.levels[0][leaf].low);
        }
    }

    /// Every search ends on the leaf that its key belongs to, on the right
    /// record, with the latches of its mode and the lower limit of the leaf.
    #[test]
    fn searches_find_pages_without_node_pointers() {
        let mut rng = ChaCha8Rng::seed_from_u64(308);
        for _ in 0..60 {
            let mut t = random(&mut rng, true);
            t.io.latched_alone.clear();
            for key in 0..=62 {
                for (mode, latch_mode) in MODES.into_iter().flat_map(|m| {
                    [BTR_SEARCH_LEAF, BTR_MODIFY_LEAF, BTR_MODIFY_TREE]
                        .map(|l| (m, l))
                }) {
                    let mut cur = BtrCur::for_index(&t.index);
                    cur.keep_low = true;
                    block(btr_cur_search_to_nth_level(
                        &mut t.io,
                        &t.index,
                        0,
                        &kv_key(&t.index, key),
                        mode,
                        latch_mode,
                        &mut cur,
                    ))
                    .unwrap();
                    let leaf = t.leaf_for(key, mode);
                    let low = t.levels[0][leaf].low;
                    let high = t.levels[0].get(leaf + 1).map_or(61, |l| l.low);
                    let mut rows = t
                        .rows
                        .iter()
                        .copied()
                        .filter(|k| (low..high).contains(k));
                    let want = match mode {
                        PAGE_CUR_G => rows.find(|&k| k > key),
                        PAGE_CUR_GE => rows.find(|&k| k >= key),
                        PAGE_CUR_L => rows.rfind(|&k| k < key),
                        _ => rows.rfind(|&k| k <= key),
                    };
                    let p =
                        t.io.spaces
                            .frame(cur.page.space_id, cur.page.page_no)
                            .unwrap();
                    let found = page_rec_is_user_rec(cur.rec)
                        .then(|| kv_rec_key(p, &t.index, cur.rec));
                    assert_eq!(found, want, "{key}, mode {mode}");
                    if want.is_none() {
                        let up = matches!(mode, PAGE_CUR_G | PAGE_CUR_GE);
                        assert_eq!(page_rec_is_supremum(cur.rec), up);
                        assert_eq!(page_rec_is_infimum(cur.rec), !up);
                    }
                    if mode == PAGE_CUR_LE {
                        // An insert looks here for a duplicate. Without a
                        // record it is the match with the limit of the leaf.
                        let equal = match want {
                            Some(k) => k == key,
                            None => low == key && key > 0,
                        };
                        assert_eq!(cur.low_match == 1, equal, "{key}");
                    }
                    t.check_low(&cur, leaf);
                    t.check(&cur, leaf, latch_mode);
                }
            }
        }
    }

    /// The last leaf is found although the last node pointers of both levels
    /// are missing.
    #[test]
    fn the_right_end_is_behind_the_last_node_pointer() {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        for _ in 0..60 {
            let mut t = random(&mut rng, true);
            t.io.latched_alone.clear();
            for latch_mode in
                [BTR_SEARCH_LEAF, BTR_MODIFY_LEAF, BTR_MODIFY_TREE]
            {
                for from_left in [true, false] {
                    let mut cur = BtrCur::for_index(&t.index);
                    cur.keep_low = true;
                    block(btr_cur_open_at_index_side(
                        &mut t.io, from_left, &t.index, latch_mode, &mut cur,
                    ))
                    .unwrap();
                    let last = t.levels[0].len() - 1;
                    let leaf = if from_left { 0 } else { last };
                    assert_eq!(page_rec_is_infimum(cur.rec), from_left);
                    assert_eq!(page_rec_is_supremum(cur.rec), !from_left);
                    t.check_low(&cur, leaf);
                    t.check(&cur, leaf, latch_mode);
                }
            }
        }
    }

    /// `btr_leaves_from` gives the leaves after or before a key that have node
    /// pointers, and `btr_leaf_of` the last one that begins at the key or before
    /// it. They hold no page when they latch another one, because they may have
    /// to wait until it is read.
    #[test]
    fn leaves_from_a_key() {
        let mut rng = ChaCha8Rng::seed_from_u64(766);
        let mut n_steps = [0; 2];
        for _ in 0..60 {
            let mut t = random(&mut rng, true);
            for (key, up) in (0..=62).flat_map(|k| [(k, false), (k, true)]) {
                (t.io.latched, t.io.latched_alone) = Default::default();
                let n = rng.random_range(1..12);
                let k = kv_key(&t.index, key);
                let got = btr_leaves_from(&mut t.io, &t.index, &k, up, n);
                let got = got.unwrap();
                let known: Vec<_> =
                    t.levels[0].iter().filter(|l| l.pointer).collect();
                let at = known.partition_point(|l| l.low <= key);
                let want: Vec<_> = if up {
                    known[at..].iter().take(n).map(|l| l.no).collect()
                } else {
                    let left = known[..at.max(1) - 1].iter().rev();
                    left.take(n).map(|l| l.no).collect()
                };
                assert_eq!(got, want, "{key}, up: {up}");

                let father =
                    t.levels[1].iter().rfind(|f| f.low <= key).unwrap();
                let mut ids = t.io.latched.iter();
                assert!(ids.any(|p| p.page_no == father.no));
                let sideways: Vec<_> = ids.copied().collect();
                n_steps[usize::from(up)] += sideways.len();
                assert_eq!(t.io.latched_alone, t.io.latched);
                block(t.io.commit()).unwrap();

                (t.io.latched, t.io.latched_alone) = Default::default();
                let got = btr_leaf_of(&mut t.io, &t.index, &k).unwrap();
                assert_eq!(got, Some(known[at.max(1) - 1].no), "{key}");
                assert_eq!(t.io.latched_alone, t.io.latched);
                block(t.io.commit()).unwrap();
            }
        }
        assert!(n_steps.iter().all(|&n| n > 100), "{n_steps:?}");
    }

    /// Between two latches, the next page can be freed and used again on the
    /// same level for greater keys. Then the search finds no leaf, or a wrong
    /// one, which costs a read. Here it begins on such a page.
    #[test]
    fn the_leaf_of_a_key_on_a_wrong_page() {
        let mut rng = ChaCha8Rng::seed_from_u64(884);
        let mut n = 0;
        for _ in 0..60 {
            let mut t = random(&mut rng, true);
            for father in t.levels[1].iter().skip(1) {
                let index = IndexDef { page: father.no, ..t.index.clone() };
                let k = kv_key(&index, father.low - 1);
                let leaf = btr_leaf_of(&mut t.io, &index, &k);
                assert_eq!(leaf, Err(DbErr::Corruption.into()));
                block(t.io.commit()).unwrap();
                let leaves = btr_leaves_from(&mut t.io, &index, &k, true, 9);
                leaves.unwrap();
                block(t.io.commit()).unwrap();
                n += 1;
            }
        }
        assert!(n > 50, "{n}");
    }

    /// Scans in both directions see each row once, in order.
    #[test]
    fn scans_see_every_row() {
        let mut rng = ChaCha8Rng::seed_from_u64(2);
        for _ in 0..60 {
            let mut t = random(&mut rng, false);
            for from_left in [true, false] {
                let mut cur = BtrPcur::new(&t.index);
                cur.btr_cur.keep_low = true;
                block(cur.open_at_index_side(
                    &mut t.io,
                    from_left,
                    &t.index,
                    BTR_SEARCH_LEAF,
                ))
                .unwrap();
                let mut found = vec![];
                while if from_left {
                    block(cur.move_to_next_user_rec(&mut t.io)).unwrap()
                } else {
                    block(cur.move_to_prev_user_rec(&mut t.io, &t.index))
                        .unwrap()
                } {
                    let page = cur.btr_cur.page;
                    let p =
                        t.io.spaces
                            .frame(page.space_id, page.page_no)
                            .unwrap();
                    found.push(kv_rec_key(p, &t.index, cur.btr_cur.rec));
                }
                block(t.io.commit()).unwrap();
                if !from_left {
                    found.reverse();
                }
                assert_eq!(found, t.rows);
            }
        }
    }

    /// The insert of a row under the shared index latch, with a split in
    /// steps if the leaf is full. The split isn't finished.
    fn insert(
        io: &mut MemBtr,
        index: &IndexDef,
        key: u32,
    ) -> Result<Option<UnfinishedSplit>, DbErr> {
        let root = index.root_page_id();
        let mut entry = kv_tuple(index, key, Some(&value(index, key)));
        let mut cur = BtrCur::for_index(index);
        let r = block(async {
            btr_cur_search_to_nth_level(
                io,
                index,
                0,
                &entry,
                PAGE_CUR_LE,
                BTR_MODIFY_SPLIT,
                &mut cur,
            )
            .await?;
            assert_eq!(io.index_latch(root), Some(false));
            waiting(io, |io| {
                btr_cur_pessimistic_insert(
                    io,
                    BTR_NO_LOCKING_FLAG
                        | BTR_NO_UNDO_LOG_FLAG
                        | BTR_KEEP_SYS_FLAG,
                    &mut cur,
                    index,
                    &mut entry,
                    0,
                    &mut None,
                    &mut None,
                )
            })
            .await
        });
        if let Ok(rec) = r {
            let page = cur.page;
            let p = io.spaces.frame(page.space_id, page.page_no).unwrap();
            assert_eq!(kv_rec_key(p, index, rec), key);
            assert_eq!(page_rec_get_next(p, cur.rec).unwrap(), rec);
        }
        assert_eq!(io.index_latch(root), Some(false));
        block(io.commit()).unwrap();
        r.map(|_| cur.split.take())
    }

    fn finish(
        io: &mut MemBtr,
        index: &IndexDef,
        split: &UnfinishedSplit,
    ) -> Result<Option<UnfinishedSplit>, DbErr> {
        let r = btr_blink_finish(io, index, split);
        block(io.commit()).unwrap();
        r.map_err(crate::mtr::mtr0stop::failure)
    }

    /// In a secondary index, the value is part of the key.
    fn value(index: &IndexDef, key: u32) -> Vec<u8> {
        let max = if index.is_clust() { 1500 } else { 300 };
        vec![key as u8; (key.wrapping_mul(2_654_435_761) % max) as usize]
    }

    /// Whether each level is one chain whose pages end where the next ones
    /// begin, whether exactly the pages without a node pointer have the flag
    /// before them, and whether the free bits promise nothing on a page with
    /// the flag, nor more than there is on others. Returns the rows and the
    /// number of missing node pointers.
    fn check_tree(io: &mut MemBtr, index: &IndexDef) -> (Vec<u32>, usize) {
        let space = index.space;
        let mut missing = 0;
        let mut first = index.page;
        let mut pointers: Option<Vec<u32>> = None;
        loop {
            let (mut children, mut rows) = (vec![], vec![]);
            let (mut page_no, mut low, mut unfinished) = (first, None, false);
            let mut left = 0;
            let mut above = pointers.take().map(|p| p.into_iter().peekable());
            let level = page_get_level(io.spaces.frame(space, first).unwrap());
            while page_no != FILL_NULL {
                let p = io.spaces.frame(space, page_no).unwrap().to_vec();
                page_validate(&p, index).unwrap();
                assert_eq!(page_get_level(&p), level);
                if let Some(above) = &mut above {
                    let pointer = above.next_if_eq(&page_no).is_some();
                    assert_eq!(pointer, !unfinished, "page {page_no}");
                    missing += usize::from(!pointer);
                }
                assert_eq!(btr_page_get_prev(&p) == FILL_NULL, left == 0);
                for r in page_get_user_recs(&p).unwrap() {
                    let offsets =
                        page_rec_get_offsets(&p, r, index, usize::MAX)
                            .unwrap();
                    if let Some(low) = &low {
                        assert!(page_rec_cmp(low, &p, r, &offsets) <= 0);
                    }
                    if level == 0 {
                        rows.push(kv_rec_key(&p, index, r));
                    } else {
                        children.push(
                            btr_node_ptr_get_child_page_no(&p, r, &offsets)
                                .unwrap(),
                        );
                    }
                }
                // Also behind a page whose split isn't finished.
                if index.has_truncated_pages() && !page_get_low_key(&p).cut {
                    let bytes = |t: DTuple| {
                        t.fields
                            .into_iter()
                            .map(|f| f.data)
                            .collect::<Vec<_>>()
                    };
                    let own = btr_page_low_key(&p, index).unwrap();
                    assert_eq!(own.map(bytes), low.map(bytes));
                }
                unfinished = page_is_unfinished(&p);
                if level == 0 && !index.is_clust() {
                    let page = PageId { space_id: space, page_no };
                    let bits = block(waiting(io, |io| {
                        ibuf_bitmap_get_bits(io, page, IBUF_BITMAP_FREE)
                    }))
                    .unwrap()
                    .unwrap();
                    block(io.commit()).unwrap();
                    let room =
                        page_get_max_insert_size_after_reorganize(&p, 1);
                    assert!(bits <= ibuf_index_page_calc_free_bits(room));
                    assert!(!unfinished || bits == 0, "page {page_no}");
                }
                left = page_no;
                page_no = btr_page_get_next(&p);
                low = (page_no != FILL_NULL)
                    .then(|| btr_page_high_key(&p, index).unwrap());
            }
            assert!(!unfinished);
            assert!(above.is_none_or(|mut a| a.next().is_none()));
            if level == 0 {
                return (rows, missing);
            }
            first = children[0];
            pointers = Some(children);
        }
    }

    /// An empty tree with `kv_index_prefix`, as a clustered or a secondary
    /// index.
    ///
    /// The long keys don't say where they end. So in the truncated format
    /// they can't be followed by more key fields, as in a secondary index.
    fn new_split_tree(
        long_keys: bool,
        truncated: bool,
        clustered: bool,
        n_pages: u32,
    ) -> (MemBtr, IndexDef) {
        let long_keys = long_keys && (clustered || !truncated);
        let (io, mut index) =
            new_prefix_tree_of(long_keys, truncated, n_pages);
        if !clustered {
            index.type_ &= !DICT_CLUSTERED;
        }
        (io, index)
    }

    fn search(io: &mut MemBtr, index: &IndexDef, key: u32) -> bool {
        let mut cur = BtrCur::for_index(index);
        let tuple = kv_key(index, key);
        block(btr_cur_search_to_nth_level(
            io,
            index,
            0,
            &tuple,
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
            &mut cur,
        ))
        .unwrap();
        let p = io.spaces.frame(cur.page.space_id, cur.page.page_no).unwrap();
        let found = page_rec_is_user_rec(cur.rec)
            && kv_rec_key(p, index, cur.rec) == key;
        block(io.commit()).unwrap();
        found
    }

    /// Splits are finished late, in any order, twice, and by the key alone.
    /// In between the tree is right, and at the end it is complete.
    #[rstest]
    fn splits_are_finished_in_any_order(
        #[values(false, true)] long_keys: bool,
        #[values(false, true)] truncated: bool,
        #[values(false, true)] clustered: bool,
        #[values(0, 1, 2)] order: u32,
    ) {
        let n = 1500;
        let mut rng = ChaCha8Rng::seed_from_u64(u64::from(order));
        let (mut io, index) =
            new_split_tree(long_keys, truncated, clustered, 8192);
        let mut unfinished: Vec<UnfinishedSplit> = vec![];
        let (mut n_missing, mut n_above) = (0, 0);
        for i in 0..n {
            let key_of = |i: u32| match order {
                0 => i,
                1 => n - 1 - i,
                _ => i * 677 % n,
            };
            let before = unfinished.len();
            unfinished.extend(insert(&mut io, &index, key_of(i)).unwrap());
            if unfinished.len() > before && rng.random_bool(0.1) {
                // Two threads will finish it.
                unfinished.extend_from_within(before..);
            }
            while unfinished.len() > 12 || rng.random_bool(0.05) {
                if unfinished.is_empty() {
                    break;
                }
                let at = rng.random_range(..unfinished.len());
                let split = unfinished.swap_remove(at);
                let above = finish(&mut io, &index, &split).unwrap();
                n_above += usize::from(above.is_some());
                unfinished.extend(above);
            }
            assert!(search(&mut io, &index, key_of(rng.random_range(..=i))));
            if i % 50 == 0 {
                let (rows, missing) = check_tree(&mut io, &index);
                let mut want: Vec<u32> = (0..=i).map(key_of).collect();
                want.sort();
                assert_eq!(rows, want);
                assert!(missing <= unfinished.len());
                n_missing += missing;
            }
        }
        while let Some(split) = unfinished.pop() {
            unfinished.extend(finish(&mut io, &index, &split).unwrap());
        }
        let (rows, missing) = check_tree(&mut io, &index);
        assert!(rows.into_iter().eq(0..n));
        assert_eq!(missing, 0);
        validate(&mut io, &index);
        // The test has seen what it is about.
        assert!(n_missing > 0);
        let height = height(&mut io, &index);
        assert_eq!(n_above > 0, height == 3, "{n_above}");
        assert!(height == 3 || !(long_keys && clustered));
    }

    /// Splits in steps that are finished late, and merges in steps, mixed with
    /// splits and merges that have the exclusive index latch. Cursors go
    /// through the tree in both directions meanwhile. With `only_long_keys`,
    /// inner pages have few keys, and often no room for another one. `n_ops` is
    /// the number of inserts and deletes while the tree grows or shrinks.
    /// Returns how many node pointers were missing in all checks, how many
    /// leaves were merged in either way, and how high the tree was.
    fn mixed_ops(
        seed: u64,
        truncated: bool,
        clustered: bool,
        only_long_keys: bool,
        n_ops: usize,
    ) -> (usize, [usize; 2], usize) {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let (mut io, index) = new_split_tree(true, truncated, clustered, 8192);
        let mut stops = rng.clone();
        let is_long = |k: &u32| kv_key_bytes(&index, *k).len() > 1500;
        let keys = (0..).filter(|k| !only_long_keys || is_long(k));
        let keys: Vec<u32> = keys.take(1500).collect();
        let mut rows = BTreeSet::new();
        let mut unfinished: Vec<UnfinishedSplit> = vec![];
        let (mut n_missing, mut n_merges, mut max_height) = (0, [0; 2], 0);
        for i in 0..5 * n_ops {
            let key = keys[rng.random_range(0..1500u32) as usize];
            // The tree grows, then it shrinks, and so on.
            let grow =
                rng.random_bool(if i / n_ops % 2 == 0 { 0.8 } else { 0.2 });
            let in_steps = rng.random_bool(0.5);
            if grow && rows.insert(key) {
                if in_steps {
                    let split = insert(&mut io, &index, key).unwrap();
                    unfinished.extend(split);
                } else {
                    let v = value(&index, key);
                    tree_insert(&mut io, &index, key, Some(&v)).unwrap();
                }
            } else if !grow && rows.remove(&key) {
                let before = leaf_pages(&mut io, &index).len();
                assert!(if in_steps {
                    tree_delete_in_steps(&mut io, &index, key)
                } else {
                    tree_delete(&mut io, &index, key).unwrap()
                });
                n_merges[usize::from(in_steps)] +=
                    before - leaf_pages(&mut io, &index).len();
            }
            if unfinished.len() > 20 {
                let at = rng.random_range(..unfinished.len());
                let split = unfinished.swap_remove(at);
                unfinished.extend(finish(&mut io, &index, &split).unwrap());
            }
            if i % 50 == 0 {
                let (found, missing) = check_tree(&mut io, &index);
                assert!(found.iter().eq(&rows));
                let up = i % 100 == 0;
                let found = keys_with_stops(&mut io, &index, up, &mut stops);
                assert!(found.iter().eq(&rows), "up: {up}");
                block(btr_validate_index(&mut io, &index)).unwrap();
                n_missing += missing;
                max_height = max_height.max(height(&mut io, &index));
            }
        }
        while let Some(split) = unfinished.pop() {
            unfinished.extend(finish(&mut io, &index, &split).unwrap());
        }
        for key in rows {
            assert!(tree_delete_in_steps(&mut io, &index, key));
        }
        let (found, missing) = check_tree(&mut io, &index);
        assert_eq!((found.len(), missing), (0, 0));
        assert_eq!(height(&mut io, &index), 1);
        fsp_validate(&mut io, index.space).unwrap();
        (n_missing, n_merges, max_height)
    }

    #[rstest]
    fn exclusive_changes_meet_changes_in_steps(
        #[values(false, true)] truncated: bool,
        #[values(false, true)] clustered: bool,
        #[values(0, 1, 2)] seed: u64,
    ) {
        let (n_missing, n_merges, height) =
            mixed_ops(seed, truncated, clustered, false, 1000);
        // Short keys need few inner pages.
        let short_keys = truncated && !clustered;
        let enough = if short_keys { 5 } else { 100 };
        assert!(n_missing > enough, "{n_missing}");
        let [a, b] = n_merges;
        let right = if short_keys { a + b > 0 } else { a.min(b) > 3 };
        assert!(right, "{n_merges:?}");
        assert!(!clustered || height == 3);
    }

    #[rstest]
    fn changes_in_steps_with_long_keys(
        #[values(false, true)] truncated: bool,
        #[values(0, 1, 2)] seed: u64,
    ) {
        let (n_missing, n_merges, height) =
            mixed_ops(seed, truncated, true, true, 600);
        assert!(n_missing > 0 && height > 3, "{n_missing} {height}");
        assert!(n_merges.iter().all(|n| *n > 3), "{n_merges:?}");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn random_ops_in_steps(
            seed in any::<u64>(),
            truncated in any::<bool>(),
            clustered in any::<bool>(),
            n_ops in 1usize..250,
        ) {
            mixed_ops(seed, truncated, clustered, false, n_ops);
        }
    }

    /// The new page of a split in steps has its low key at once.
    #[test]
    fn planted_split_without_low_key_is_found() {
        plant(Some(Plant::SplitWithoutLowKey));
        let found =
            std::panic::catch_unwind(|| mixed_ops(0, true, true, false, 300));
        plant(None);
        assert!(found.is_err());
    }

    /// The new page and the one that is split, and nothing else of the tree,
    /// not even the page to the right. To finish, the father is latched
    /// before the child.
    #[test]
    fn a_split_latches_two_pages() {
        let (mut io, index) = new_split_tree(false, false, true, 512);
        let mut n_splits = 0;
        for i in 0..600 {
            let key = i * 677 % 600;
            let next_page = |io: &mut MemBtr, page: PageId| {
                btr_page_get_next(
                    io.spaces.frame(page.space_id, page.page_no).unwrap(),
                )
            };
            io.latched.clear();
            let Some(split) = insert(&mut io, &index, key).unwrap() else {
                continue;
            };
            n_splits += 1;
            let is_index = |io: &mut MemBtr, page: &PageId| {
                let p = io.spaces.frame(page.space_id, page.page_no).unwrap();
                fil_page_get_type(p) == FilPageType::Index as u16
            };
            let mut tree: Vec<PageId> = io.latched.clone();
            tree.retain(|p| is_index(&mut io, p));
            // A root that is the leaf is latched again, exclusively.
            tree.dedup();
            // The root, the page (unless it is the root) and the new one.
            // When the root is raised, both others are new.
            assert_eq!(tree.len(), 3, "{tree:?}");
            assert_eq!(tree[0], index.root_page_id());
            assert_eq!(next_page(&mut io, tree[1]), tree[2].page_no);

            io.latched.clear();
            assert!(finish(&mut io, &index, &split).unwrap().is_none());
            let mut finished: Vec<PageId> = io.latched.clone();
            finished.retain(|p| is_index(&mut io, p));
            // The search looks at the root first. Then it is the father.
            let root = index.root_page_id();
            assert_eq!(finished, [root, root, tree[1]]);
        }
        assert!(n_splits > 30);
        validate(&mut io, &index);
    }

    /// Without space for the new page nothing changes, and without space for
    /// a father the split stays unfinished. Every row that was inserted is
    /// found.
    #[test]
    fn without_space_the_tree_stays_right() {
        // Takes `n` pages for `level`, or as many as there are.
        let take = |io: &mut MemBtr, index: &IndexDef, level, n| {
            let mut n_taken = 0;
            while n_taken < n {
                let dir = Direction::FspNoDir;
                let page = btr_page_alloc(io, index, 0, dir, level);
                if page.unwrap().is_none() {
                    break;
                }
                n_taken += 1;
            }
            block(io.commit()).unwrap();
            n_taken
        };
        let full_tree = |n_leaves| {
            let (mut io, index) = new_split_tree(true, false, true, 64);
            io.spaces.set_max_size(index.space, Some(0));
            let n_taken = take(&mut io, &index, 0, n_leaves);
            (io, index, n_taken)
        };
        let n_all = full_tree(u32::MAX).2;
        let mut n_unfinished = 0;
        for n_left in [20, 60, 100] {
            let (mut io, index, _) = full_tree(n_all - n_left);
            // Each level has its own extents: some are left for leaves.
            take(&mut io, &index, 1, u32::MAX);
            let mut rows = vec![];
            let mut n_failed = 0;
            for i in 0..2000 {
                if n_failed == 20 {
                    break;
                }
                let key = i * 677 % 2000;
                match insert(&mut io, &index, key) {
                    Ok(split) => {
                        rows.push(key);
                        if let Some(split) = split {
                            block(btr_blink_finish_all(
                                &mut io, &index, split,
                            ))
                            .unwrap();
                            block(io.commit()).unwrap();
                        }
                    }
                    Err(DbErr::OutOfFileSpace) => n_failed += 1,
                    Err(e) => panic!("{e:?}"),
                }
            }
            assert_eq!(n_failed, 20);
            rows.sort();
            let (found, missing) = check_tree(&mut io, &index);
            assert_eq!(found, rows);
            n_unfinished += missing;
        }
        assert!(n_unfinished > 0);
    }

    /// The record locks go with the rows to the new page.
    #[test]
    fn locks_follow_the_rows() {
        let (mut io, index) = new_split_tree(true, false, true, 2048);
        let sys = LockSys::with_lock_wait_timeout(None);
        io.set_lock_sys(Some(sys.clone()));
        let trx: TrxHandle = Arc::new(Locker);
        let lidx = LockIndex { table_id: index.table_id, index_id: index.id };
        // Where the row is, as (page, heap number).
        let place = |io: &mut MemBtr, key| {
            let mut cur = BtrCur::for_index(&index);
            block(btr_cur_search_to_nth_level(
                io,
                &index,
                0,
                &kv_key(&index, key),
                PAGE_CUR_LE,
                BTR_SEARCH_LEAF,
                &mut cur,
            ))
            .unwrap();
            block(io.commit()).unwrap();
            let p = io.spaces.frame(cur.page.space_id, cur.page.page_no);
            let p = p.unwrap();
            assert_eq!(kv_rec_key(p, &index, cur.rec), key);
            let page = PageRef::new(cur.page, page_dir_get_n_heap(p));
            (page, page_rec_get_heap_no(p, cur.rec))
        };
        for i in 0..800 {
            let key = i * 677 % 800;
            if let Some(split) = insert(&mut io, &index, key).unwrap()
                && i % 3 > 0
            {
                block(btr_blink_finish_all(&mut io, &index, split)).unwrap();
                block(io.commit()).unwrap();
            }
            if key % 7 == 0 {
                let (page, heap_no) = place(&mut io, key);
                let mode = LockMode::X.bits() | LOCK_REC_NOT_GAP;
                let r = sys.rec_lock(false, mode, page, heap_no, lidx, &trx);
                assert!(r.unwrap().is_granted());
            }
        }
        sys.validate().unwrap();
        for key in 0..800 {
            let (page, heap_no) = place(&mut io, key);
            let locked = sys
                .rec_locks(page.page_id)
                .iter()
                .any(|l| l.heap_nos.contains(&heap_no));
            assert!(locked || key % 7 != 0, "key {key} lost its lock");
        }
    }

    struct Locker;

    impl LockTrx for Locker {
        fn id(&self) -> TrxId {
            TrxId(9)
        }
        fn undo_no(&self) -> u64 {
            0
        }
        fn isolation_level(&self) -> IsolationLevel {
            IsolationLevel::RepeatableRead
        }
    }
}
