//! Searches in trees of three levels in the prefix format whose node
//! pointers are partly missing, as if splits were under way or a crash had
//! come between their steps. The trees are made by hand.

#[cfg(test)]
mod tests {
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    use crate::{
        btr::{
            btr0btr::{
                btr_page_alloc, btr_page_set_next, btr_page_set_prev,
                btr_set_min_rec_mark, dict_index_build_node_ptr,
            },
            btr0btr_tests::tests::new_tree,
            btr0cur::{
                BtrCur, btr_cur_open_at_index_side,
                btr_cur_search_to_nth_level,
            },
            btr0io::{BtrIo, MemBtr, Memo, PageLatch},
            btr0pcur::BtrPcur,
            btr0types::*,
        },
        data::data0types::DTuple,
        fil::fil0types::FILL_NULL,
        fsp::fsp0types::Direction,
        fut::fut0fut::FilePages,
        innodb::innodb0types::PageId,
        page::{
            page0cur::{
                PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE,
                page_cur_search, page_cur_tuple_insert_logged,
            },
            page0page::{
                HighKey, PAGE_UNFINISHED, page_build_high_key,
                page_create_prefix_logged, page_get_infimum_rec,
                page_rec_get_next, page_rec_is_infimum, page_rec_is_supremum,
                page_rec_is_user_rec, page_set_high_key_logged,
                page_set_index_id_logged, page_set_level_logged,
                page_validate,
            },
        },
        rem::{
            rem0rec::rec_convert_dtuple_to_owned,
            rem0types::{DICT_NORMALIZED, IndexDef},
        },
        tests::test0utils::{block, kv_key, kv_rec_key, kv_tuple},
    };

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
                    no: block(btr_page_alloc(
                        &mut io,
                        &index,
                        0,
                        Direction::FspNoDir,
                        level,
                    ))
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
}
