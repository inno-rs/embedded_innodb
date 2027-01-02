#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::tests::test0utils::block;
    use std::collections::{BTreeMap, BTreeSet};

    use proptest::prelude::*;
    use rstest::rstest;

    use crate::{
        btr::{
            btr0blink::btr_search_goes_right,
            btr0btr::{
                btr_node_ptr_get_child_page_no, btr_page_get_next,
                btr_page_get_prev, btr_page_set_prev,
            },
            btr0btr_tests::tests::{
                SPACE, new_tree, new_tree_of, new_tree_sized, tree_delete,
                tree_insert, validate,
            },
            btr0cur::{BtrCur, btr_cur_search_to_nth_level},
            btr0io::{BtrIo, MemBtr, PageLatch},
            btr0merge_tests::delete_only,
            btr0pcur::{BtrPcur, PosState, RelPos},
            btr0types::*,
        },
        fil::fil0types::FILL_NULL,
        fut::fut0fut::FilePages,
        innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE},
        page::{
            page0cur::{
                MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE,
                page_cur_lcg_next, page_cur_open_on_nth_rnd_user_rec,
                page_cur_open_on_rnd_user_rec, page_cur_search,
            },
            page0key::{page_rec_get_offsets, page_rec_prefix_to_dtuple},
            page0page::{
                page_get_infimum_rec, page_get_level, page_get_n_recs,
                page_get_supremum_rec, page_get_user_recs, page_is_leaf,
                page_rec_get_next, page_rec_get_prev, page_salvage_leaf,
            },
        },
        rem::rem0types::{
            DICT_NORMALIZED, DICT_PREFIX_PAGES, DICT_TRUNCATED_PAGES,
            FieldDef, IndexDef,
        },
        tests::test0rules::{Plant, plant},
        tests::test0utils::{
            full_tests, kv_index, kv_key, kv_rec_key, truncated_leaf,
        },
    };

    fn tree(
        comp: bool,
        keys: impl IntoIterator<Item = u32>,
    ) -> (MemBtr, IndexDef) {
        fill(new_tree(comp), keys)
    }

    /// The type bits of the truncated format.
    const TRUNCATED: u32 =
        DICT_NORMALIZED | DICT_PREFIX_PAGES | DICT_TRUNCATED_PAGES;

    /// [`tree`], with pages in the prefix format if `prefix` and `comp`.
    fn tree_of(
        comp: bool,
        prefix: bool,
        keys: impl IntoIterator<Item = u32>,
    ) -> (MemBtr, IndexDef) {
        if comp && prefix {
            let format = DICT_NORMALIZED | DICT_PREFIX_PAGES;
            return fill(new_tree_of(comp, 64, format), keys);
        }
        tree(comp, keys)
    }

    fn fill(
        (mut io, index): (MemBtr, IndexDef),
        keys: impl IntoIterator<Item = u32>,
    ) -> (MemBtr, IndexDef) {
        for k in keys {
            tree_insert(&mut io, &index, k, Some(&[k as u8; 120])).unwrap();
        }
        (io, index)
    }

    fn key_at(io: &mut MemBtr, index: &IndexDef, pcur: &BtrPcur) -> u32 {
        let p = block(io.page(SPACE, pcur.page().page_no)).unwrap().to_vec();
        kv_rec_key(&p, index, pcur.rec())
    }

    /// To the record on the same page that `step` finds.
    fn step_on_page(
        io: &mut MemBtr,
        pcur: &mut BtrPcur,
        step: fn(&[u8], usize) -> Result<usize, DbErr>,
    ) {
        let p = block(io.page(SPACE, pcur.page().page_no)).unwrap();
        pcur.go_to(step(p, pcur.rec()).unwrap());
    }

    /// A cursor that stores one position after the other does that in the same
    /// memory, and the stored key is always right. A long key goes with the next
    /// one, or when the cursor is closed.
    #[rstest]
    fn stored_keys_share_memory(#[values(false, true)] long_keys: bool) {
        let format = DICT_NORMALIZED | DICT_PREFIX_PAGES;
        let (io, mut index) = new_tree_of(true, 256, format);
        if long_keys {
            index.fields[0] = FieldDef::encoded(0);
        }
        let (mut io, index) = fill((io, index), 0..600);
        let mut pcur = BtrPcur::new(&index);
        let latch = BTR_SEARCH_LEAF;
        block(pcur.open_at_index_side(&mut io, true, &index, latch)).unwrap();
        let (mut before, mut largest) = (None, 0);
        while block(pcur.move_to_next_user_rec(&mut io)).unwrap() {
            // A copy of the cursor doesn't have the memory.
            assert!(pcur.keys().0.is_none());
            assert!(pcur.clone().keys().1.fields.is_empty());
            pcur.store_position(&mut io, &index).unwrap();
            let p = block(io.page(SPACE, pcur.page().page_no)).unwrap();
            let right = page_rec_prefix_to_dtuple(p, pcur.rec(), &index, 1);
            let right = right.unwrap();
            let key = pcur.keys().0.unwrap();
            assert_eq!(key.fields[0].data, right.fields[0].data);
            assert_eq!(key.fields[0].len, right.fields[0].len);
            // In the memory of the key before, unless that was long.
            let place = key.fields.as_ptr();
            assert!(before.is_none_or(|p| p == place));
            // A short one grows to twice its size at most, or as needed.
            assert!(key.room() <= right.room().max(512));
            before = (key.room() <= 256).then_some(place);
            largest = largest.max(key.room());
            if key.room() > 2_000 {
                let mut copy = pcur.clone();
                copy.close();
                assert_eq!(copy.keys().1.room(), 0);
            }
        }
        block(io.commit()).unwrap();
        assert_eq!(largest > 2_000, long_keys);
    }

    /// Forward and backward scans over all leaf pages, as the row layer
    /// does them, with the latch coupling of 1.0.6. Regression for the
    /// old cursor: `move_to_next_page` never moved, the backward move was
    /// a no-op, and `move_to_next_user_rec` always returned false.
    #[rstest]
    fn full_scans(
        #[values(false, true)] comp: bool,
        #[values(BTR_SEARCH_LEAF, BTR_MODIFY_LEAF)] latch: usize,
    ) {
        let keys: Vec<u32> = (0..1500).map(|k| k * 2).collect();
        let (mut io, index) = tree(comp, keys.clone());
        let mut pcur = BtrPcur::new(&index);

        block(pcur.open_at_index_side(&mut io, true, &index, latch)).unwrap();
        assert!(pcur.is_before_first_in_tree(&mut io).unwrap());
        let mut got = vec![];
        let mut pages = BTreeSet::new();
        while block(pcur.move_to_next_user_rec(&mut io)).unwrap() {
            got.push(key_at(&mut io, &index, &pcur));
            pages.insert(pcur.page().page_no);
            // Only the cursor page is latched.
            assert_eq!(
                io.page_latch(pcur.page()),
                Some(PageLatch::from_rw(latch))
            );
        }
        assert!(pcur.is_after_last_in_tree(&mut io).unwrap());
        assert!(!block(pcur.move_to_next(&mut io)).unwrap());
        assert!(!block(pcur.move_to_next_user_rec(&mut io)).unwrap());
        block(io.commit()).unwrap();
        assert_eq!(got, keys);
        assert!(pages.len() > 5);

        block(pcur.open_at_index_side(&mut io, false, &index, latch)).unwrap();
        assert!(pcur.is_after_last_in_tree(&mut io).unwrap());
        let mut got = vec![];
        while block(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap() {
            got.push(key_at(&mut io, &index, &pcur));
            assert_eq!(
                io.page_latch(pcur.page()),
                Some(PageLatch::from_rw(latch))
            );
        }
        assert!(pcur.is_before_first_in_tree(&mut io).unwrap());
        assert!(!block(pcur.move_to_prev(&mut io, &index)).unwrap());
        block(io.commit()).unwrap();
        got.reverse();
        assert_eq!(got, keys);
    }

    /// `move_to_next` visits every record including the page infimums and
    /// supremums and returns false only after the last supremum.
    #[test]
    fn move_to_next_visits_page_boundaries() {
        let (mut io, index) = tree(true, 0..600);
        let mut pcur = BtrPcur::new(&index);
        block(pcur.open_at_index_side(&mut io, true, &index, BTR_SEARCH_LEAF))
            .unwrap();
        let (mut user, mut infimums, mut supremums) = (0, 1, 0);
        loop {
            if pcur.is_after_last_on_page() {
                supremums += 1;
            }
            if !block(pcur.move_to_next(&mut io)).unwrap() {
                break;
            }
            if pcur.is_on_user_rec() {
                user += 1;
            } else if pcur.is_before_first_on_page() {
                infimums += 1;
            }
        }
        block(io.commit()).unwrap();
        assert_eq!(user, 600);
        assert_eq!(infimums, supremums);
        assert!(infimums > 1);
    }

    #[rstest]
    fn open_modes(#[values(false, true)] comp: bool) {
        let (mut io, index) = tree(comp, (0..1000).map(|k| k * 2));
        let mut pcur = BtrPcur::new(&index);
        for (mode, key, want) in [
            (PAGE_CUR_GE, 501, Some(502)),
            (PAGE_CUR_GE, 500, Some(500)),
            (PAGE_CUR_G, 500, Some(502)),
            (PAGE_CUR_LE, 501, Some(500)),
            (PAGE_CUR_L, 500, Some(498)),
            (PAGE_CUR_LE, 0, Some(0)),
        ] {
            block(pcur.open(
                &mut io,
                &index,
                &kv_key(&index, key),
                mode,
                BTR_SEARCH_LEAF,
            ))
            .unwrap();
            assert_eq!(pcur.latch_mode, BTR_SEARCH_LEAF);
            assert_eq!(pcur.search_mode, mode);
            assert_eq!(pcur.pos_state, PosState::IsPositioned);
            if !pcur.is_on_user_rec() {
                // A GE/G search may end on the supremum of the page
                // before the record.
                assert!(block(pcur.move_to_next_user_rec(&mut io)).unwrap());
            }
            assert_eq!(
                Some(key_at(&mut io, &index, &pcur)),
                want,
                "mode {mode} key {key}"
            );
            block(io.commit()).unwrap();
        }
        // Nothing below the first record / above the last.
        block(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 0),
            PAGE_CUR_L,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        assert!(pcur.is_before_first_in_tree(&mut io).unwrap());
        block(io.commit()).unwrap();
        block(pcur.open_on_user_rec(
            &mut io,
            &index,
            &kv_key(&index, 5000),
            PAGE_CUR_GE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        assert!(pcur.is_after_last_in_tree(&mut io).unwrap());
        block(io.commit()).unwrap();
        // open_on_user_rec skips to the next page if needed.
        for key in (0..2000).step_by(37) {
            block(pcur.open_on_user_rec(
                &mut io,
                &index,
                &kv_key(&index, key),
                PAGE_CUR_GE,
                BTR_SEARCH_LEAF,
            ))
            .unwrap();
            assert_eq!(key_at(&mut io, &index, &pcur), key.div_ceil(2) * 2);
            block(io.commit()).unwrap();
        }
    }

    /// Store and restore: optimistic (unchanged page, no search) and
    /// pessimistic (page changed) restores on a record, and restores
    /// after the record or its neighbours are gone.
    #[rstest]
    fn store_and_restore(#[values(false, true)] comp: bool) {
        let (mut io, index) = tree(comp, (0..1000).map(|k| k * 2));
        let mut pcur = BtrPcur::new(&index);
        block(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 800),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        pcur.store_position(&mut io, &index).unwrap();
        assert_eq!(pcur.rel_pos(), Some(RelPos::On));
        block(pcur.commit_specify_mtr(&mut io)).unwrap();
        assert!(pcur.is_detached());

        // Unchanged: optimistic.
        let page = pcur.page();
        assert!(
            block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        assert_eq!(pcur.page(), page);
        assert_eq!(key_at(&mut io, &index, &pcur), 800);
        assert!(pcur.is_stored());
        block(pcur.commit_specify_mtr(&mut io)).unwrap();

        // Another record of the page deleted: the clock moved, a search
        // finds the record again.
        let clock = io.modify_clock(page);
        assert!(tree_delete(&mut io, &index, 802).unwrap());
        assert_ne!(io.modify_clock(page), clock);
        assert!(
            block(pcur.restore_position(&mut io, &index, BTR_MODIFY_LEAF))
                .unwrap()
        );
        assert_eq!(key_at(&mut io, &index, &pcur), 800);
        assert_eq!(io.page_latch(pcur.page()), Some(PageLatch::X));
        assert_eq!(pcur.latch_mode, BTR_MODIFY_LEAF);
        block(pcur.commit_specify_mtr(&mut io)).unwrap();

        // The record itself deleted: on its predecessor, returns false.
        assert!(tree_delete(&mut io, &index, 800).unwrap());
        assert!(
            !block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        assert_eq!(key_at(&mut io, &index, &pcur), 798);
        assert_eq!(pcur.rel_pos(), Some(RelPos::On));
        block(pcur.commit_specify_mtr(&mut io)).unwrap();

        // Restore with BTR_MODIFY_TREE always searches.
        assert!(
            block(pcur.restore_position(&mut io, &index, BTR_MODIFY_TREE))
                .unwrap()
        );
        assert_eq!(io.index_latch(index.root_page_id()), Some(true));
        block(io.commit()).unwrap();
    }

    /// A stored position has the whole key, also on a page that leaves out its
    /// beginning. So it is found when the page has been rebuilt and leaves out
    /// more or less.
    #[rstest]
    fn a_position_outlives_a_rebuilt_page(
        #[values(0, 1, 3)] before: usize,
        #[values(0, 1, 3)] after: usize,
        #[values(RelPos::On, RelPos::Before)] rel_pos: RelPos,
    ) {
        let (mut io, index) = new_tree_of(true, 64, DICT_NORMALIZED);
        let root = index.root_page_id();
        let build = |io: &mut MemBtr, n_left_out| {
            let new = truncated_leaf(1024..1174, 1200, n_left_out);
            let mut p = block(io.page_mut(SPACE, root.page_no)).unwrap();
            // The level, the index id and the segments stay.
            p.redo(|p, _| {
                p[38..64].copy_from_slice(&new[38..64]);
                let rest = 94..UNIV_PAGE_SIZE - 8;
                p[rest.clone()].copy_from_slice(&new[rest]);
            });
        };
        let key_at = |io: &mut MemBtr, pcur: &BtrPcur| {
            let p = block(io.page(SPACE, root.page_no)).unwrap();
            let key = page_rec_prefix_to_dtuple(p, pcur.rec(), &index, 1);
            u32::from_be_bytes(
                key.unwrap().fields[0].data[..4].try_into().unwrap(),
            )
        };
        build(&mut io, before);
        block(io.commit()).unwrap();

        let mut pcur = BtrPcur::new(&index);
        let first = rel_pos == RelPos::Before;
        let (key, mode) =
            if first { (1024, PAGE_CUR_L) } else { (1077, PAGE_CUR_LE) };
        let key = kv_key(&index, key);
        block(pcur.open(&mut io, &index, &key, mode, BTR_SEARCH_LEAF))
            .unwrap();
        let restore = |io: &mut MemBtr, pcur: &mut BtrPcur| {
            let on = block(pcur.restore_position(io, &index, BTR_SEARCH_LEAF));
            assert_eq!(on.unwrap(), !first);
            if first {
                assert!(pcur.is_before_first_on_page());
            } else {
                assert_eq!(key_at(io, pcur), 1077);
            }
            block(pcur.commit_specify_mtr(io)).unwrap();
        };
        pcur.store_position(&mut io, &index).unwrap();
        assert_eq!(pcur.rel_pos(), Some(rel_pos));
        block(pcur.commit_specify_mtr(&mut io)).unwrap();
        restore(&mut io, &mut pcur);

        build(&mut io, after);
        io.modify_clock_inc(root);
        block(io.commit()).unwrap();
        restore(&mut io, &mut pcur);
    }

    /// The high key of a damaged page doesn't lead a search to the right.
    #[rstest]
    fn a_damaged_page_leads_nowhere(
        #[values(PAGE_CUR_LE, PAGE_CUR_G)] mode: usize,
    ) {
        let mut index = kv_index(true);
        index.type_ |= DICT_NORMALIZED;
        let mut p = truncated_leaf(1024..1040, 1200, 3);
        page_salvage_leaf(&mut p);
        // Above the high key.
        let key = kv_key(&index, 1201);
        let rec = page_cur_search(&p, &index, &key, mode).unwrap();
        let mut m = MatchCache::default();
        let next = btr_search_goes_right(&p, &index, &key, mode, rec, &mut m);
        assert_eq!(next.unwrap(), None);
    }

    /// A cursor stored on a supremum (after the last record of a page)
    /// restores to the first record greater than the page's last record,
    /// and one stored on an infimum to the last record less than the
    /// page's first record.
    #[rstest]
    fn store_on_infimum_and_supremum(#[values(false, true)] comp: bool) {
        let (mut io, index) = tree(comp, 0..1000);
        let mut pcur = BtrPcur::new(&index);
        block(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 500),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        pcur.move_to_last_on_page(&mut io).unwrap();
        step_on_page(&mut io, &mut pcur, page_rec_get_prev);
        let last = key_at(&mut io, &index, &pcur);
        step_on_page(&mut io, &mut pcur, page_rec_get_next);
        assert!(pcur.is_after_last_on_page());
        pcur.store_position(&mut io, &index).unwrap();
        assert_eq!(pcur.rel_pos(), Some(RelPos::After));
        block(pcur.commit_specify_mtr(&mut io)).unwrap();
        // Unchanged: optimistic, still on the supremum.
        assert!(
            !block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        assert!(pcur.is_after_last_on_page());
        block(pcur.commit_specify_mtr(&mut io)).unwrap();
        // The last record deleted: search for the first record > last.
        assert!(tree_delete(&mut io, &index, last).unwrap());
        assert!(
            !block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        if !pcur.is_on_user_rec() {
            assert!(block(pcur.move_to_next_user_rec(&mut io)).unwrap());
        }
        assert_eq!(key_at(&mut io, &index, &pcur), last + 1);
        block(io.commit()).unwrap();

        block(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 700),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        let first = {
            let p =
                block(io.page(SPACE, pcur.page().page_no)).unwrap().to_vec();
            let inf = crate::page::page0page::page_get_infimum_rec(&p);
            pcur.btr_cur.rec = inf;
            kv_rec_key(
                &p,
                &index,
                crate::page::page0page::page_rec_get_next(&p, inf).unwrap(),
            )
        };
        assert_ne!(
            btr_page_get_prev(
                block(io.page(SPACE, pcur.page().page_no)).unwrap()
            ),
            u32::MAX
        );
        pcur.store_position(&mut io, &index).unwrap();
        assert_eq!(pcur.rel_pos(), Some(RelPos::Before));
        block(pcur.commit_specify_mtr(&mut io)).unwrap();
        assert!(tree_delete(&mut io, &index, first - 1).unwrap());
        assert!(
            !block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        if !pcur.is_on_user_rec() {
            assert!(
                block(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap()
            );
        }
        assert_eq!(key_at(&mut io, &index, &pcur), first - 2);
        block(io.commit()).unwrap();
    }

    /// A cursor at the end of a page is stored and restored twice, because the
    /// next step has stopped again. In between, the record that it has passed
    /// goes, and then a row comes in between that one and its neighbour, on the
    /// side that the scan has already been to. The scan doesn't return it.
    fn stop_twice_at_the_end_of_a_page(forward: bool) {
        // Every second key, so that others can come in between.
        let (mut io, index) = tree(true, (0..1000).map(|k| k * 2));
        let mut pcur = BtrPcur::new(&index);
        let key = kv_key(&index, 1000);
        block(pcur.open(&mut io, &index, &key, PAGE_CUR_LE, BTR_SEARCH_LEAF))
            .unwrap();
        // The keys at the end of the page where the scan leaves it, the last
        // one first.
        let page = pcur.page();
        let p = block(io.page(SPACE, page.page_no)).unwrap().to_vec();
        let mut keys: Vec<u32> = page_get_user_recs(&p)
            .unwrap()
            .into_iter()
            .map(|r| kv_rec_key(&p, &index, r))
            .collect();
        if forward {
            keys.reverse();
        }
        block(io.commit()).unwrap();
        // The scan has passed `keys[1]`, which is now at the end.
        assert!(tree_delete(&mut io, &index, keys[0]).unwrap());
        block(io.latch_page(page, PageLatch::S)).unwrap();
        let p = block(io.page(SPACE, page.page_no)).unwrap();
        pcur.go_to(if forward {
            page_get_supremum_rec(p)
        } else {
            page_get_infimum_rec(p)
        });
        for change in 0..2 {
            pcur.store_position(&mut io, &index).unwrap();
            block(pcur.commit_specify_mtr(&mut io)).unwrap();
            if change == 0 {
                assert!(tree_delete(&mut io, &index, keys[1]).unwrap());
            } else {
                let new = (keys[1] + keys[2]) / 2;
                tree_insert(&mut io, &index, new, Some(&[1; 120])).unwrap();
            }
            block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap();
            assert_eq!(pcur.page(), page);
            assert!(!pcur.is_on_user_rec(), "the scan goes back");
        }
        block(io.commit()).unwrap();
    }

    #[rstest]
    fn a_scan_that_stops_twice_does_not_go_back(
        #[values(false, true)] forward: bool,
    ) {
        stop_twice_at_the_end_of_a_page(forward);
        plant(Some(Plant::NeighbourStoredAgain));
        let found = std::panic::catch_unwind(|| {
            stop_twice_at_the_end_of_a_page(forward)
        });
        plant(None);
        assert!(found.is_err());
    }

    /// In an empty tree the position is "before first" / "after last in
    /// tree" and restoring opens at that side.
    #[test]
    fn empty_tree_positions() {
        let (mut io, index) = new_tree(true);
        let mut pcur = BtrPcur::new(&index);
        for (from_left, rel) in [
            (true, RelPos::BeforeFirstInTree),
            (false, RelPos::AfterLastInTree),
        ] {
            block(pcur.open_at_index_side(
                &mut io,
                from_left,
                &index,
                BTR_SEARCH_LEAF,
            ))
            .unwrap();
            pcur.store_position(&mut io, &index).unwrap();
            assert_eq!(pcur.rel_pos(), Some(rel));
            block(pcur.commit_specify_mtr(&mut io)).unwrap();
            tree_insert(&mut io, &index, 5, None).unwrap();
            assert!(
                !block(pcur.restore_position(
                    &mut io,
                    &index,
                    BTR_SEARCH_LEAF
                ))
                .unwrap()
            );
            assert_eq!(pcur.is_before_first_on_page(), from_left);
            assert_eq!(pcur.is_after_last_on_page(), !from_left);
            block(io.commit()).unwrap();
            assert!(tree_delete(&mut io, &index, 5).unwrap());
        }
    }

    /// Restoring needs a stored position; storing needs a positioned and
    /// latched cursor.
    #[test]
    fn misuse_is_an_error() {
        let (mut io, index) = tree(true, 0..10);
        let mut pcur = BtrPcur::new(&index);
        assert!(
            block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .is_err()
        );
        assert!(pcur.store_position(&mut io, &index).is_err());
        block(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 3),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        pcur.release_leaf(&mut io).unwrap();
        assert!(pcur.store_position(&mut io, &index).is_err());
        block(io.commit()).unwrap();
    }

    /// All keys, forward or backward, and the number of leaves and of
    /// searches from the root this took.
    fn scan(
        io: &mut MemBtr,
        index: &IndexDef,
        forward: bool,
        latch: usize,
    ) -> (Vec<u32>, usize, usize) {
        io.latched.clear();
        let mut pcur = BtrPcur::new(index);
        pcur.btr_cur.keep_low = !forward;
        block(pcur.open_at_index_side(io, forward, index, latch)).unwrap();
        let mut keys = vec![];
        let mut leaves = vec![pcur.page()];
        while if forward {
            block(pcur.move_to_next_user_rec(io)).unwrap()
        } else {
            block(pcur.move_to_prev_user_rec(io, index)).unwrap()
        } {
            keys.push(key_at(io, index, &pcur));
            if leaves.last() != Some(&pcur.page()) {
                leaves.push(pcur.page());
            }
            assert_eq!(
                io.page_latch(pcur.page()),
                Some(PageLatch::from_rw(latch))
            );
        }
        block(io.commit()).unwrap();
        let root = index.root_page_id();
        let searches = io.latched.iter().filter(|p| **p == root).count();
        (keys, leaves.len(), searches)
    }

    /// The first keys of the leaves, but not of the first leaf.
    fn first_keys(io: &mut MemBtr, index: &IndexDef) -> Vec<u32> {
        let mut pcur = BtrPcur::new(index);
        let mode = BTR_SEARCH_LEAF;
        block(pcur.open_at_index_side(io, true, index, mode)).unwrap();
        let (mut firsts, mut page) = (vec![], pcur.page());
        while block(pcur.move_to_next_user_rec(io)).unwrap() {
            if pcur.page() != page {
                page = pcur.page();
                firsts.push(key_at(io, index, &pcur));
            }
        }
        block(io.commit()).unwrap();
        firsts
    }

    /// Sets `prev` of all pages on all levels: to the page before, or to
    /// the root if `wrong`. `FIL_NULL` stays. Returns the number of levels.
    fn set_prevs(io: &mut MemBtr, index: &IndexDef, wrong: bool) -> usize {
        let mut levels = 1;
        let mut first = index.page;
        loop {
            let (mut page_no, mut before) = (first, FILL_NULL);
            while page_no != FILL_NULL {
                let p = block(io.page(SPACE, page_no)).unwrap();
                let (old, next) = (btr_page_get_prev(p), btr_page_get_next(p));
                let prev = if wrong { index.page } else { before };
                // Most links are as they should be since the last time.
                if old != FILL_NULL && old != prev {
                    let mut p = block(io.page_mut(SPACE, page_no)).unwrap();
                    btr_page_set_prev(&mut p, prev);
                }
                before = page_no;
                page_no = next;
                block(io.commit()).unwrap();
            }
            let p = block(io.page(SPACE, first)).unwrap();
            if page_is_leaf(p) {
                block(io.commit()).unwrap();
                return levels;
            }
            let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
            let offsets =
                page_rec_get_offsets(p, rec, index, usize::MAX).unwrap();
            first = btr_node_ptr_get_child_page_no(p, rec, &offsets).unwrap();
            block(io.commit()).unwrap();
            levels += 1;
        }
    }

    /// Splits, merges and removals don't follow `prev`: with wrong links on
    /// all levels the tree stays right, except for links that nobody has
    /// written since. Grows a tree to three levels and empties it again.
    #[rstest]
    fn changes_do_not_follow_prev(
        #[values(false, true)] comp: bool,
        #[values(0, 1, 2)] order: u32,
    ) {
        const N: u32 = 4000;
        let (mut io, index) = new_tree_sized(comp, 6000);
        // Rising, falling, or mixed.
        let key = |i: u32| match order {
            0 => i,
            1 => N - 1 - i,
            _ => i * 677 % N,
        };
        let mut model = BTreeSet::new();
        let mut levels = 0;
        let every = if full_tests() { 20 } else { 200 };
        for (delete, i) in
            (0..N).map(|i| (false, i)).chain((0..N).map(|i| (true, i)))
        {
            let k = key(i);
            if delete {
                assert!(tree_delete(&mut io, &index, k).unwrap());
                model.remove(&k);
            } else {
                let v = vec![k as u8; 5500 + (k * 37 % 900) as usize];
                tree_insert(&mut io, &index, k, Some(&v)).unwrap();
                model.insert(k);
            }
            if i % every == 0 {
                levels = levels.max(set_prevs(&mut io, &index, true));
            }
            if i % 1000 == 0 {
                for forward in [true, false] {
                    let latch = BTR_SEARCH_LEAF;
                    let (mut got, ..) = scan(&mut io, &index, forward, latch);
                    if !forward {
                        got.reverse();
                    }
                    assert!(got.iter().eq(&model));
                }
                set_prevs(&mut io, &index, false);
                validate(&mut io, &index);
            }
        }
        assert_eq!(levels, 3);
        assert_eq!(set_prevs(&mut io, &index, false), 1);
        validate(&mut io, &index);
    }

    /// Scans don't follow `prev`: they are right when it is wrong. A
    /// backward scan takes one search for each leaf, whether the first
    /// record of the leaf is still there or not, also where the father has
    /// no pointer before (three levels).
    #[rstest]
    fn scans_do_not_follow_prev(
        #[values(false, true)] comp: bool,
        #[values(0, 1, 2, 3)] format: usize,
        #[values(false, true)] three_levels: bool,
        #[values(false, true)] delete_firsts: bool,
        #[values(BTR_SEARCH_LEAF, BTR_MODIFY_LEAF)] latch: usize,
    ) {
        let format = match format {
            0 => 0,
            2 if comp => DICT_NORMALIZED | DICT_PREFIX_PAGES,
            3 if comp => TRUNCATED,
            _ => DICT_NORMALIZED,
        };
        let (mut io, index) = new_tree_of(comp, 4096, format);
        // Two rows for each leaf, or many.
        let (n, len) = if three_levels { (4000, 6200) } else { (1500, 120) };
        let mut keys: Vec<u32> = (0..n).collect();
        for &k in &keys {
            tree_insert(&mut io, &index, k, Some(&vec![k as u8; len]))
                .unwrap();
        }
        if delete_firsts {
            for k in first_keys(&mut io, &index) {
                if k % 3 != 0 {
                    assert!(tree_delete(&mut io, &index, k).unwrap());
                    keys.retain(|x| *x != k);
                }
            }
        }
        validate(&mut io, &index);
        set_prevs(&mut io, &index, true);

        let (got, leaves, _) = scan(&mut io, &index, true, latch);
        assert_eq!(got, keys);
        assert!(leaves > 5);
        let (mut got, leaves, searches) = scan(&mut io, &index, false, latch);
        got.reverse();
        assert_eq!(got, keys);
        assert_eq!(searches, leaves);
        let mut cur = BtrCur::for_index(&index);
        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &kv_key(&index, 0),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
            &mut cur,
        ))
        .unwrap();
        block(io.commit()).unwrap();
        assert_eq!(cur.tree_height, if three_levels { 3 } else { 2 });
    }

    /// A cursor goes forward to a page, and then back. It doesn't know the
    /// lower limit of the page then. In the prefix format it finds the row
    /// before without `prev`, also over empty leaves and from an empty last
    /// leaf. `rows` says which rows are deleted: none, the first one of each
    /// leaf, or all of some leaves.
    #[rstest]
    fn turning_round_does_not_follow_prev(
        #[values(DICT_NORMALIZED | DICT_PREFIX_PAGES, TRUNCATED)] format: u32,
        #[values(false, true)] three_levels: bool,
        #[values(0, 1, 2)] rows: usize,
        #[values(BTR_SEARCH_LEAF, BTR_MODIFY_LEAF)] latch: usize,
    ) {
        let (mut io, index) = new_tree_of(true, 4096, format);
        let (n, len) = if three_levels { (3000, 6200) } else { (1500, 120) };
        for k in 0..n {
            tree_insert(&mut io, &index, k, Some(&vec![k as u8; len]))
                .unwrap();
        }
        let mut firsts = vec![0];
        firsts.extend(first_keys(&mut io, &index));
        let mut keys: Vec<u32> = (0..n).collect();
        keys.retain(|k| {
            let leaf = firsts.partition_point(|first| first <= k) - 1;
            let deleted = match rows {
                0 => false,
                1 => firsts[leaf] == *k,
                // One, two, and the last three leaves in a row.
                _ => {
                    [1, 4, 5].contains(&(leaf % 7)) || leaf + 3 >= firsts.len()
                }
            };
            if deleted {
                delete_only(&mut io, &index, *k);
            }
            !deleted
        });
        validate(&mut io, &index);
        let levels = set_prevs(&mut io, &index, true);
        assert_eq!(levels, if three_levels { 3 } else { 2 });

        let mut turned = [0; 2];
        for (i, &k) in keys.iter().enumerate() {
            if i % 50 != 0
                && !firsts.iter().any(|f| (k + 1..k + 4).contains(f))
            {
                continue;
            }
            // Turn on the infimum of each page up to the next row, and on
            // that row.
            for pages in 1.. {
                let mut pcur = BtrPcur::new(&index);
                let key = kv_key(&index, k);
                block(pcur.open(&mut io, &index, &key, PAGE_CUR_LE, latch))
                    .unwrap();
                let mut more = true;
                for _ in 0..pages {
                    while more {
                        more = block(pcur.move_to_next(&mut io)).unwrap();
                        if !pcur.is_after_last_on_page() {
                            break;
                        }
                    }
                }
                if !more {
                    break;
                }
                let on_row = pcur.is_on_user_rec();
                let p = block(io.page(SPACE, pcur.page().page_no)).unwrap();
                turned[usize::from(page_get_n_recs(p) == 0)] += 1;
                if !on_row {
                    // One step back from an infimum leaves the page.
                    let page = pcur.page();
                    block(pcur.move_to_prev(&mut io, &index)).unwrap();
                    assert_ne!(pcur.page(), page);
                }
                for (j, want) in keys[..=i].iter().rev().take(3).enumerate() {
                    // The step may have ended on the first of the rows.
                    assert!(
                        j == 0 && pcur.is_on_user_rec() && !on_row
                            || block(
                                pcur.move_to_prev_user_rec(&mut io, &index)
                            )
                            .unwrap()
                    );
                    assert_eq!(key_at(&mut io, &index, &pcur), *want);
                    let held = io.page_latch(pcur.page());
                    assert_eq!(held, Some(PageLatch::from_rw(latch)));
                }
                block(io.commit()).unwrap();
                if on_row {
                    break;
                }
            }
        }
        assert!(turned[0] > 20, "{turned:?}");
        assert_eq!(turned[1] > 5, rows == 2, "{turned:?}");
    }

    /// A backward scan stands on the first record of a page whose lower
    /// limit is below that record. Then keys between the two arrive in
    /// falling order, until the page is split to the left, which raises its
    /// limit. The scan must find them all, also those on the new page.
    #[rstest]
    fn a_split_to_the_left_raises_the_limit(
        #[values(false, true)] comp: bool,
        #[values(false, true)] on_infimum: bool,
    ) {
        let (mut io, index) = tree(comp, (0..600).map(|k| k * 1000));
        let mut model: BTreeSet<u32> = (0..600).map(|k| k * 1000).collect();
        let low = first_keys(&mut io, &index)[2];
        assert!(tree_delete(&mut io, &index, low).unwrap());
        model.remove(&low);
        let first = low + 1000;

        let mut pcur = BtrPcur::new(&index);
        pcur.btr_cur.keep_low = true;
        block(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, first),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        assert_eq!(key_at(&mut io, &index, &pcur), first);
        let page = pcur.page();
        if on_infimum {
            step_on_page(&mut io, &mut pcur, page_rec_get_prev);
            assert!(pcur.is_before_first_on_page());
        }
        pcur.store_position(&mut io, &index).unwrap();
        block(pcur.commit_specify_mtr(&mut io)).unwrap();
        for k in (low + 700..first).rev() {
            tree_insert(&mut io, &index, k, Some(&[1; 200])).unwrap();
            model.insert(k);
        }

        block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
            .unwrap();
        if !on_infimum && !index.has_prefix_pages() {
            // The page has only records from the end of the new keys. (In the
            // prefix format, these go to the new page.)
            assert_eq!(pcur.page(), page);
        }
        let mut got = vec![];
        if on_infimum && pcur.is_on_user_rec() {
            got.push(key_at(&mut io, &index, &pcur));
        }
        while block(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap() {
            got.push(key_at(&mut io, &index, &pcur));
        }
        block(io.commit()).unwrap();
        let limit = first_keys(&mut io, &index);
        assert!(limit.iter().any(|k| *k > low && *k < first), "no split");
        let want: Vec<u32> = model.range(..first).rev().copied().collect();
        assert_eq!(got, want);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        /// A cursor that goes back and forth as the row layer moves it.
        /// Between two steps, runs of keys are inserted (in rising or
        /// falling order, which decides how pages are split) or deleted
        /// (which takes the first records of pages, or merges and removes
        /// whole pages). Each step ends on the next key of a plain set.
        #[test]
        fn each_step_matches_the_model(
            comp in any::<bool>(),
            prefix in any::<bool>(),
            start in 0u32..4000,
            steps in proptest::collection::vec(
                (0u8..12, 0u8..4, -400i32..400, 1u32..300, 0usize..300),
                1..150,
            ),
        ) {
            let (mut io, index) = tree_of(comp, prefix, (0..4000).step_by(4));
            let mut model: BTreeSet<u32> = (0..4000).step_by(4).collect();
            let mut pcur = BtrPcur::new(&index);
            pcur.btr_cur.keep_low = true;
            block(pcur.open(&mut io, &index, &kv_key(&index, start), PAGE_CUR_LE, BTR_SEARCH_LEAF)).unwrap();
            let mut at = key_at(&mut io, &index, &pcur);
            let mut forward = false;
            for (turn, op, near, n, len) in steps {
                // Several rows without a break, to get to other pages.
                for _ in 0..n / 4 {
                    let next = if forward {
                        model.range(at + 1..).next()
                    } else {
                        model.range(..at).next_back()
                    };
                    let Some(&next) = next else { break };
                    let found = if forward {
                        block(pcur.move_to_next_user_rec(&mut io)).unwrap()
                    } else {
                        block(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap()
                    };
                    prop_assert!(found);
                    at = key_at(&mut io, &index, &pcur);
                    prop_assert_eq!(at, next);
                }
                pcur.store_position(&mut io, &index).unwrap();
                block(pcur.commit_specify_mtr(&mut io)).unwrap();

                let from = at.saturating_add_signed(near);
                let mut run: Vec<u32> = (from..from + n).collect();
                if op == 1 {
                    run.reverse();
                }
                for k in run {
                    if op < 2 && model.insert(k) {
                        tree_insert(&mut io, &index, k, Some(&vec![1; len])).unwrap();
                    } else if op == 2 && model.len() > 1 && model.remove(&k) {
                        prop_assert!(tree_delete(&mut io, &index, k).unwrap());
                    }
                }

                if comp && prefix {
                    set_prevs(&mut io, &index, true);
                }
                if turn == 0 {
                    forward = !forward;
                    pcur.btr_cur.keep_low = !forward;
                }
                let same = block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF)).unwrap();
                prop_assert_eq!(same, model.contains(&at));
                if !same {
                    // On the last record before, or an infimum.
                    let next = if forward {
                        block(pcur.move_to_next_user_rec(&mut io)).unwrap()
                    } else {
                        pcur.is_on_user_rec()
                            || block(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap()
                    };
                    let want = if forward {
                        model.range(at..).next()
                    } else {
                        model.range(..at).next_back()
                    };
                    prop_assert_eq!(next, want.is_some());
                    let Some(&want) = want else { break };
                    at = key_at(&mut io, &index, &pcur);
                    prop_assert_eq!(at, want);
                }
            }
            block(io.commit()).unwrap();
            set_prevs(&mut io, &index, false);
            validate(&mut io, &index);
        }

        /// A scan that stores its position after every record, lets other
        /// inserts and deletes run with no latches held, and restores,
        /// sees exactly the records that stayed in the tree in order.
        #[test]
        fn interrupted_scan(
            comp in any::<bool>(),
            prefix in any::<bool>(),
            backward in any::<bool>(),
            ops in proptest::collection::vec((any::<bool>(), 0u32..3000), 0..400),
        ) {
            let (mut io, index) = tree_of(comp, prefix, (0..3000).step_by(3));
            let mut model: BTreeMap<u32, ()> = (0..3000).step_by(3).map(|k| (k, ())).collect();
            let mut pcur = BtrPcur::new(&index);
            block(pcur.open_at_index_side(&mut io, !backward, &index, BTR_SEARCH_LEAF)).unwrap();
            let mut seen: Vec<u32> = vec![];
            let mut deleted = BTreeSet::new();
            let mut ops = ops.into_iter();
            loop {
                let more = if backward {
                    block(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap()
                } else {
                    block(pcur.move_to_next_user_rec(&mut io)).unwrap()
                };
                if !more {
                    break;
                }
                let k = key_at(&mut io, &index, &pcur);
                if let Some(&last) = seen.last() {
                    prop_assert!(if backward { k < last } else { k > last }, "{} after {}", k, last);
                }
                seen.push(k);
                pcur.store_position(&mut io, &index).unwrap();
                block(pcur.commit_specify_mtr(&mut io)).unwrap();
                if let Some((insert, key)) = ops.next() {
                    if insert && !model.contains_key(&key) {
                        tree_insert(&mut io, &index, key, Some(&[1; 200])).unwrap();
                        model.insert(key, ());
                    } else if !insert && model.contains_key(&key) && key != k {
                        tree_delete(&mut io, &index, key).unwrap();
                        model.remove(&key);
                        deleted.insert(key);
                    }
                }
                block(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF)).unwrap();
            }
            block(io.commit()).unwrap();
            // Every key that was in the tree throughout the scan was seen.
            for k in (0..3000u32).step_by(3).filter(|k| !deleted.contains(k)) {
                prop_assert!(seen.contains(&k), "missed {}", k);
            }
            validate(&mut io, &index);
        }
    }

    /// `btr_pcur_open_at_rnd_pos`: always on a user record of a leaf, and
    /// only the leaf stays latched; repeated opens reach records on many
    /// leaves.
    #[rstest]
    fn open_at_rnd_pos(
        #[values(false, true)] comp: bool,
        #[values(BTR_SEARCH_LEAF, BTR_MODIFY_LEAF)] latch: usize,
    ) {
        let keys: Vec<u32> = (0..1500).map(|k| k * 2).collect();
        let (mut io, index) = tree(comp, keys.clone());
        let root = index.root_page_id();
        let mut pcur = BtrPcur::new(&index);
        let mut seen = BTreeSet::new();
        let mut pages = BTreeSet::new();
        for _ in 0..300 {
            pcur.try_open_at_rnd_pos(&mut io, &index, latch).unwrap();
            assert_eq!(pcur.pos_state, PosState::IsPositioned);
            assert_eq!(pcur.search_mode, PAGE_CUR_G);
            assert!(pcur.is_on_user_rec());
            assert_eq!(pcur.btr_cur.tree_height, 2);
            let p =
                block(io.page(SPACE, pcur.page().page_no)).unwrap().to_vec();
            assert_eq!(page_get_level(&p), 0);
            let want = if latch == BTR_SEARCH_LEAF {
                PageLatch::S
            } else {
                PageLatch::X
            };
            assert_eq!(io.page_latch(pcur.page()), Some(want));
            assert_eq!(io.index_latch(root), None);
            let k = key_at(&mut io, &index, &pcur);
            assert!(keys.binary_search(&k).is_ok());
            seen.insert(k);
            pages.insert(pcur.page().page_no);
            block(io.commit()).unwrap();
            assert_eq!(io.index_latch(root), None);
        }
        assert!(pages.len() > 3, "{pages:?}");
        assert!(seen.len() > 50);
    }

    /// On an empty tree the cursor is on the infimum of the root leaf.
    #[rstest]
    fn open_at_rnd_pos_empty(#[values(false, true)] comp: bool) {
        let (mut io, index) = tree(comp, []);
        let mut pcur = BtrPcur::new(&index);
        pcur.try_open_at_rnd_pos(&mut io, &index, BTR_SEARCH_LEAF).unwrap();
        assert_eq!(pcur.page(), index.root_page_id());
        assert!(pcur.is_before_first_on_page());
        assert!(pcur.is_before_first_in_tree(&mut io).unwrap());
        assert!(!block(pcur.move_to_next_user_rec(&mut io)).unwrap());
        block(io.commit()).unwrap();
    }

    /// `page_cur_open_on_rnd_user_rec`: user record number `rnd % n_recs`
    /// (from 0), the infimum on an empty page; and the generator steps.
    #[test]
    fn page_cur_rnd_user_rec() {
        let (mut io, index) = tree(true, 0..20);
        let p = block(io.page(SPACE, index.page)).unwrap().to_vec();
        for rnd in [0u64, 1, 7, 19, 20, 45, u64::MAX] {
            let rec = page_cur_open_on_nth_rnd_user_rec(&p, rnd).unwrap();
            assert_eq!(kv_rec_key(&p, &index, rec) as u64, rnd % 20);
        }
        for _ in 0..50 {
            let rec = page_cur_open_on_rnd_user_rec(&p).unwrap();
            assert!(kv_rec_key(&p, &index, rec) < 20);
        }
        let (mut io, index) = tree(false, []);
        let p = block(io.page(SPACE, index.page)).unwrap().to_vec();
        assert_eq!(
            page_cur_open_on_nth_rnd_user_rec(&p, 5).unwrap(),
            page_get_infimum_rec(&p)
        );
        assert_eq!(
            page_cur_open_on_rnd_user_rec(&p).unwrap(),
            page_get_infimum_rec(&p)
        );
        // LCG_a = 1103515245, LCG_c = 12345, modulo 2^64.
        assert_eq!(page_cur_lcg_next(0), 12_345);
        assert_eq!(page_cur_lcg_next(12_345), 13_622_895_711_870);
        assert_eq!(
            page_cur_lcg_next(u64::MAX),
            12_345u64.wrapping_sub(1_103_515_245)
        );
    }
}
