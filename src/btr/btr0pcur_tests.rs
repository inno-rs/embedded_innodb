#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::{SyncPages, ready};
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use rstest::rstest;

    use crate::{
        btr::{
            btr0btr::btr_page_get_prev,
            btr0btr_tests::tests::{
                SPACE, new_tree, tree_delete, tree_insert, validate,
            },
            btr0io::{BtrIo, MemBtr, PageLatch},
            btr0pcur::{BtrPcur, PosState, RelPos},
            btr0types::*,
        },
        fut::fut0fut::FilePages,
        page::page0cur::{PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE},
        rem::rem0types::IndexDef,
        tests::test0utils::{kv_key, kv_rec_key},
    };

    fn tree(
        comp: bool,
        keys: impl IntoIterator<Item = u32>,
    ) -> (MemBtr, IndexDef) {
        let (mut io, index) = new_tree(comp);
        for k in keys {
            tree_insert(&mut io, &index, k, Some(&[k as u8; 120])).unwrap();
        }
        (io, index)
    }

    fn key_at(io: &mut MemBtr, index: &IndexDef, pcur: &BtrPcur) -> u32 {
        let p = io.page_now(SPACE, pcur.page().page_no).unwrap().to_vec();
        kv_rec_key(&p, index, pcur.rec())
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

        ready(pcur.open_at_index_side(&mut io, true, &index, latch)).unwrap();
        assert!(ready(pcur.is_before_first_in_tree(&mut io)).unwrap());
        let mut got = vec![];
        let mut pages = std::collections::BTreeSet::new();
        while ready(pcur.move_to_next_user_rec(&mut io)).unwrap() {
            got.push(key_at(&mut io, &index, &pcur));
            pages.insert(pcur.page().page_no);
            // Only the cursor page is latched.
            assert_eq!(
                io.page_latch(pcur.page()),
                Some(PageLatch::from_rw(latch))
            );
        }
        assert!(ready(pcur.is_after_last_in_tree(&mut io)).unwrap());
        assert!(!ready(pcur.move_to_next(&mut io)).unwrap());
        assert!(!ready(pcur.move_to_next_user_rec(&mut io)).unwrap());
        io.commit_now().unwrap();
        assert_eq!(got, keys);
        assert!(pages.len() > 5);

        ready(pcur.open_at_index_side(&mut io, false, &index, latch)).unwrap();
        assert!(ready(pcur.is_after_last_in_tree(&mut io)).unwrap());
        let mut got = vec![];
        while ready(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap() {
            got.push(key_at(&mut io, &index, &pcur));
            assert_eq!(
                io.page_latch(pcur.page()),
                Some(PageLatch::from_rw(latch))
            );
        }
        assert!(ready(pcur.is_before_first_in_tree(&mut io)).unwrap());
        assert!(!ready(pcur.move_to_prev(&mut io, &index)).unwrap());
        io.commit_now().unwrap();
        got.reverse();
        assert_eq!(got, keys);
    }

    /// `move_to_next` visits every record including the page infimums and
    /// supremums and returns false only after the last supremum.
    #[test]
    fn move_to_next_visits_page_boundaries() {
        let (mut io, index) = tree(true, 0..600);
        let mut pcur = BtrPcur::new(&index);
        ready(pcur.open_at_index_side(&mut io, true, &index, BTR_SEARCH_LEAF))
            .unwrap();
        let (mut user, mut infimums, mut supremums) = (0, 1, 0);
        loop {
            if pcur.is_after_last_on_page() {
                supremums += 1;
            }
            if !ready(pcur.move_to_next(&mut io)).unwrap() {
                break;
            }
            if pcur.is_on_user_rec() {
                user += 1;
            } else if pcur.is_before_first_on_page() {
                infimums += 1;
            }
        }
        io.commit_now().unwrap();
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
            ready(pcur.open(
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
                assert!(ready(pcur.move_to_next_user_rec(&mut io)).unwrap());
            }
            assert_eq!(
                Some(key_at(&mut io, &index, &pcur)),
                want,
                "mode {mode} key {key}"
            );
            io.commit_now().unwrap();
        }
        // Nothing below the first record / above the last.
        ready(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 0),
            PAGE_CUR_L,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        assert!(ready(pcur.is_before_first_in_tree(&mut io)).unwrap());
        io.commit_now().unwrap();
        ready(pcur.open_on_user_rec(
            &mut io,
            &index,
            &kv_key(&index, 5000),
            PAGE_CUR_GE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        assert!(ready(pcur.is_after_last_in_tree(&mut io)).unwrap());
        io.commit_now().unwrap();
        // open_on_user_rec skips to the next page if needed.
        for key in (0..2000).step_by(37) {
            ready(pcur.open_on_user_rec(
                &mut io,
                &index,
                &kv_key(&index, key),
                PAGE_CUR_GE,
                BTR_SEARCH_LEAF,
            ))
            .unwrap();
            assert_eq!(key_at(&mut io, &index, &pcur), key.div_ceil(2) * 2);
            io.commit_now().unwrap();
        }
    }

    /// Store and restore: optimistic (unchanged page, no search) and
    /// pessimistic (page changed) restores on a record, and restores
    /// after the record or its neighbours are gone.
    #[rstest]
    fn store_and_restore(#[values(false, true)] comp: bool) {
        let (mut io, index) = tree(comp, (0..1000).map(|k| k * 2));
        let mut pcur = BtrPcur::new(&index);
        ready(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 800),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        ready(pcur.store_position(&mut io, &index)).unwrap();
        assert_eq!(pcur.rel_pos(), Some(RelPos::On));
        ready(pcur.commit_specify_mtr(&mut io)).unwrap();
        assert!(pcur.is_detached());

        // Unchanged: optimistic.
        let page = pcur.page();
        assert!(
            ready(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        assert_eq!(pcur.page(), page);
        assert_eq!(key_at(&mut io, &index, &pcur), 800);
        assert!(pcur.is_stored());
        ready(pcur.commit_specify_mtr(&mut io)).unwrap();

        // Another record of the page deleted: the clock moved, a search
        // finds the record again.
        let clock = io.modify_clock(page);
        assert!(tree_delete(&mut io, &index, 802).unwrap());
        assert_ne!(io.modify_clock(page), clock);
        assert!(
            ready(pcur.restore_position(&mut io, &index, BTR_MODIFY_LEAF))
                .unwrap()
        );
        assert_eq!(key_at(&mut io, &index, &pcur), 800);
        assert_eq!(io.page_latch(pcur.page()), Some(PageLatch::X));
        assert_eq!(pcur.latch_mode, BTR_MODIFY_LEAF);
        ready(pcur.commit_specify_mtr(&mut io)).unwrap();

        // The record itself deleted: on its predecessor, returns false.
        assert!(tree_delete(&mut io, &index, 800).unwrap());
        assert!(
            !ready(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        assert_eq!(key_at(&mut io, &index, &pcur), 798);
        assert_eq!(pcur.rel_pos(), Some(RelPos::On));
        ready(pcur.commit_specify_mtr(&mut io)).unwrap();

        // Restore with BTR_MODIFY_TREE always searches.
        assert!(
            ready(pcur.restore_position(&mut io, &index, BTR_MODIFY_TREE))
                .unwrap()
        );
        assert_eq!(io.index_latch(index.root_page_id()), Some(true));
        io.commit_now().unwrap();
    }

    /// A cursor stored on a supremum (after the last record of a page)
    /// restores to the first record greater than the page's last record,
    /// and one stored on an infimum to the last record less than the
    /// page's first record.
    #[rstest]
    fn store_on_infimum_and_supremum(#[values(false, true)] comp: bool) {
        let (mut io, index) = tree(comp, 0..1000);
        let mut pcur = BtrPcur::new(&index);
        ready(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 500),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        ready(pcur.move_to_last_on_page(&mut io)).unwrap();
        ready(pcur.move_to_prev_on_page(&mut io)).unwrap();
        let last = key_at(&mut io, &index, &pcur);
        ready(pcur.move_to_next_on_page(&mut io)).unwrap();
        assert!(pcur.is_after_last_on_page());
        ready(pcur.store_position(&mut io, &index)).unwrap();
        assert_eq!(pcur.rel_pos(), Some(RelPos::After));
        ready(pcur.commit_specify_mtr(&mut io)).unwrap();
        // Unchanged: optimistic, still on the supremum.
        assert!(
            !ready(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        assert!(pcur.is_after_last_on_page());
        ready(pcur.commit_specify_mtr(&mut io)).unwrap();
        // The last record deleted: search for the first record > last.
        assert!(tree_delete(&mut io, &index, last).unwrap());
        assert!(
            !ready(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        if !pcur.is_on_user_rec() {
            assert!(ready(pcur.move_to_next_user_rec(&mut io)).unwrap());
        }
        assert_eq!(key_at(&mut io, &index, &pcur), last + 1);
        io.commit_now().unwrap();

        ready(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 700),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        let first = {
            let p = io.page_now(SPACE, pcur.page().page_no).unwrap().to_vec();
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
                io.page_now(SPACE, pcur.page().page_no).unwrap()
            ),
            u32::MAX
        );
        ready(pcur.store_position(&mut io, &index)).unwrap();
        assert_eq!(pcur.rel_pos(), Some(RelPos::Before));
        ready(pcur.commit_specify_mtr(&mut io)).unwrap();
        assert!(tree_delete(&mut io, &index, first - 1).unwrap());
        assert!(
            !ready(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .unwrap()
        );
        if !pcur.is_on_user_rec() {
            assert!(
                ready(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap()
            );
        }
        assert_eq!(key_at(&mut io, &index, &pcur), first - 2);
        io.commit_now().unwrap();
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
            ready(pcur.open_at_index_side(
                &mut io,
                from_left,
                &index,
                BTR_SEARCH_LEAF,
            ))
            .unwrap();
            ready(pcur.store_position(&mut io, &index)).unwrap();
            assert_eq!(pcur.rel_pos(), Some(rel));
            ready(pcur.commit_specify_mtr(&mut io)).unwrap();
            tree_insert(&mut io, &index, 5, None).unwrap();
            assert!(
                !ready(pcur.restore_position(
                    &mut io,
                    &index,
                    BTR_SEARCH_LEAF
                ))
                .unwrap()
            );
            assert_eq!(pcur.is_before_first_on_page(), from_left);
            assert_eq!(pcur.is_after_last_on_page(), !from_left);
            io.commit_now().unwrap();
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
            ready(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF))
                .is_err()
        );
        assert!(ready(pcur.store_position(&mut io, &index)).is_err());
        ready(pcur.open(
            &mut io,
            &index,
            &kv_key(&index, 3),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
        ))
        .unwrap();
        ready(pcur.release_leaf(&mut io)).unwrap();
        assert!(ready(pcur.store_position(&mut io, &index)).is_err());
        io.commit_now().unwrap();
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        /// A scan that stores its position after every record, lets other
        /// inserts and deletes run with no latches held, and restores,
        /// sees exactly the records that stayed in the tree in order.
        #[test]
        fn interrupted_scan(
            comp in any::<bool>(),
            backward in any::<bool>(),
            ops in proptest::collection::vec((any::<bool>(), 0u32..3000), 0..400),
        ) {
            let (mut io, index) = tree(comp, (0..3000).step_by(3));
            let mut model: BTreeMap<u32, ()> = (0..3000).step_by(3).map(|k| (k, ())).collect();
            let mut pcur = BtrPcur::new(&index);
            ready(pcur.open_at_index_side(&mut io, !backward, &index, BTR_SEARCH_LEAF)).unwrap();
            let mut seen: Vec<u32> = vec![];
            let mut deleted = std::collections::BTreeSet::new();
            let mut ops = ops.into_iter();
            loop {
                let more = if backward {
                    ready(pcur.move_to_prev_user_rec(&mut io, &index)).unwrap()
                } else {
                    ready(pcur.move_to_next_user_rec(&mut io)).unwrap()
                };
                if !more {
                    break;
                }
                let k = key_at(&mut io, &index, &pcur);
                if let Some(&last) = seen.last() {
                    prop_assert!(if backward { k < last } else { k > last }, "{} after {}", k, last);
                }
                seen.push(k);
                ready(pcur.store_position(&mut io, &index)).unwrap();
                ready(pcur.commit_specify_mtr(&mut io)).unwrap();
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
                ready(pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF)).unwrap();
            }
            io.commit_now().unwrap();
            // Every key that was in the tree throughout the scan was seen.
            for k in (0..3000u32).step_by(3).filter(|k| !deleted.contains(k)) {
                prop_assert!(seen.contains(&k), "missed {}", k);
            }
            validate(&mut io, &index);
        }
    }
}
