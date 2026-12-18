#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use rstest::rstest;

    use crate::{
        btr::{
            btr0btr::*,
            btr0cur::*,
            btr0io::{BtrIo, MemBtr, Memo, PageLatch},
            btr0types::*,
        },
        fil::fil0types::FILL_NULL,
        fsp::fsp0fsp::{fsp_header_init, fsp_validate},
        fut::fut0fut::FilePages,
        innodb::innodb0types::{DbErr, PageId},
        page::{
            page0cur::{PAGE_CUR_GE, PAGE_CUR_LE},
            page0page::{
                page_get_infimum_rec, page_get_level, page_get_n_recs,
                page_get_user_recs, page_rec_get_heap_no, page_rec_get_next,
                page_rec_is_supremum,
            },
        },
        rem::{
            rem0rec::{rec_get_nth_field, rec_get_offsets},
            rem0types::IndexDef,
        },
        tests::test0utils::{kv_index, kv_key, kv_rec_key, kv_tuple},
    };

    pub(crate) const SPACE: u32 = 5;
    const NO_LOG: usize =
        BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;

    /// A tablespace with an empty tree of [`kv_index`].
    pub(crate) fn new_tree(comp: bool) -> (MemBtr, IndexDef) {
        let mut io = MemBtr::new();
        io.spaces.create_space(SPACE, 64);
        fsp_header_init(&mut io, SPACE, 64, 0).unwrap();
        let root = btr_create(
            &mut io,
            crate::rem::rem0types::DICT_CLUSTERED,
            SPACE,
            7,
            comp,
        )
        .unwrap()
        .unwrap();
        io.commit();
        let mut index = kv_index(comp);
        index.space = SPACE;
        index.page = root;
        (io, index)
    }

    /// `row_ins_index_entry_low`: an optimistic insert under
    /// `BTR_MODIFY_LEAF`, else a pessimistic one under `BTR_MODIFY_TREE`.
    pub(crate) fn tree_insert(
        io: &mut MemBtr,
        index: &IndexDef,
        key: u32,
        val: Option<&[u8]>,
    ) -> Result<(), DbErr> {
        let mut entry = kv_tuple(index, key, val);
        let mut cur = BtrCur::for_index(index);
        btr_cur_search_to_nth_level(
            io,
            index,
            0,
            &entry,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        )?;
        assert!(io.index_latch(index.root_page_id()).is_none());
        let r = btr_cur_optimistic_insert(
            io, NO_LOG, &mut cur, index, &mut entry, 0, &mut None,
        );
        io.commit();
        match r? {
            InsertResult::Inserted(_) => return Ok(()),
            InsertResult::Fail => {}
        }
        btr_cur_search_to_nth_level(
            io,
            index,
            0,
            &entry,
            PAGE_CUR_LE,
            BTR_MODIFY_TREE,
            &mut cur,
        )?;
        let r = btr_cur_pessimistic_insert(
            io, NO_LOG, &mut cur, index, &mut entry, 0, &mut None,
        );
        io.commit();
        r.map(|_| ())
    }

    pub(crate) fn validate(io: &mut MemBtr, index: &IndexDef) {
        if let Err(e) = btr_validate_index(io, index) {
            let dump = btr_print_index(io, index).unwrap_or_default();
            panic!("btr_validate_index: {e}\n{dump}");
        }
        assert!(io.memo().is_empty());
    }

    /// All (key, value) pairs by walking the leaf level from the left.
    pub(crate) fn scan(
        io: &mut MemBtr,
        index: &IndexDef,
    ) -> Vec<(u32, Option<Vec<u8>>)> {
        let mut cur = BtrCur::for_index(index);
        btr_cur_open_at_index_side(io, true, index, BTR_SEARCH_LEAF, &mut cur)
            .unwrap();
        let mut out = vec![];
        let mut page = cur.page;
        loop {
            let p = io.page(page.space_id, page.page_no).unwrap().to_vec();
            for r in page_get_user_recs(&p).unwrap() {
                let offsets =
                    rec_get_offsets(&p, r, index, usize::MAX).unwrap();
                let v =
                    rec_get_nth_field(&p, r, &offsets, 1).map(<[u8]>::to_vec);
                out.push((kv_rec_key(&p, index, r), v));
            }
            let next = btr_page_get_next(&p);
            if next == FILL_NULL {
                break;
            }
            page = PageId { space_id: SPACE, page_no: next };
            io.latch_page(page, PageLatch::S).unwrap();
        }
        io.commit();
        out
    }

    fn height(io: &mut MemBtr, index: &IndexDef) -> usize {
        page_get_level(io.page(SPACE, index.page).unwrap()) + 1
    }

    fn leaf_pages(io: &mut MemBtr, index: &IndexDef) -> Vec<u32> {
        let mut cur = BtrCur::for_index(index);
        btr_cur_open_at_index_side(io, true, index, BTR_SEARCH_LEAF, &mut cur)
            .unwrap();
        io.commit();
        let mut out = vec![cur.page.page_no];
        loop {
            let next = btr_page_get_next(
                io.page(SPACE, *out.last().unwrap()).unwrap(),
            );
            if next == FILL_NULL {
                return out;
            }
            out.push(next);
        }
    }

    fn val(k: u32, len: usize) -> Vec<u8> {
        (0..len).map(|i| (k as usize + i) as u8).collect()
    }

    #[rstest]
    fn create_and_free(#[values(false, true)] comp: bool) {
        let (mut io, index) = new_tree(comp);
        validate(&mut io, &index);
        assert_eq!(height(&mut io, &index), 1);
        let p = io.page(SPACE, index.page).unwrap().to_vec();
        assert_eq!(btr_page_get_prev(&p), FILL_NULL);
        assert_eq!(btr_page_get_next(&p), FILL_NULL);
        for k in 0..2000 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        validate(&mut io, &index);
        let total = btr_get_size(&mut io, &index, false).unwrap();
        let leaves = btr_get_size(&mut io, &index, true).unwrap();
        assert!(leaves >= leaf_pages(&mut io, &index).len(), "{leaves}");
        assert!(total > leaves);
        btr_free_but_not_root(&mut io, SPACE, index.page).unwrap();
        btr_free_root(&mut io, SPACE, index.page).unwrap();
        io.commit();
        fsp_validate(&mut io, SPACE).unwrap();
    }

    /// Regression for the old split: the tuple must be inserted after a
    /// split and node pointers must route every key to its leaf.
    #[rstest]
    fn ascending_descending_random(
        #[values(false, true)] comp: bool,
        #[values(0, 1, 2)] order: u32,
    ) {
        let (mut io, index) = new_tree(comp);
        let n = 3000u32;
        let mut keys: Vec<u32> = (0..n).map(|k| k * 3).collect();
        match order {
            1 => keys.reverse(),
            2 => {
                use rand::{SeedableRng, seq::SliceRandom};
                keys.shuffle(&mut rand_chacha::ChaCha8Rng::seed_from_u64(7));
            }
            _ => {}
        }
        for (i, &k) in keys.iter().enumerate() {
            tree_insert(&mut io, &index, k, Some(&val(k, 60))).unwrap();
            if i % 500 == 0 {
                validate(&mut io, &index);
            }
        }
        validate(&mut io, &index);
        assert!(height(&mut io, &index) >= 2);
        let got = scan(&mut io, &index);
        let want: Vec<_> =
            (0..n).map(|k| (k * 3, Some(val(k * 3, 60)))).collect();
        assert_eq!(got, want);
        // Every key is found by a point search, and absent keys are not.
        for k in [0, 3, 1500, 2997, 8997] {
            let mut cur = BtrCur::for_index(&index);
            btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &kv_key(&index, k),
                PAGE_CUR_GE,
                BTR_SEARCH_LEAF,
                &mut cur,
            )
            .unwrap();
            let p = io.page(SPACE, cur.page.page_no).unwrap().to_vec();
            assert_eq!(kv_rec_key(&p, &index, cur.rec), k);
            assert_eq!(cur.up_match, 1);
            io.commit();
        }
        let mut cur = BtrCur::for_index(&index);
        btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &kv_key(&index, 4),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
            &mut cur,
        )
        .unwrap();
        let p = io.page(SPACE, cur.page.page_no).unwrap().to_vec();
        assert_eq!(kv_rec_key(&p, &index, cur.rec), 3);
        assert_eq!(cur.low_match, 0);
        io.commit();
    }

    /// Sequential inserts split at the insert point (FSP_UP), so the
    /// left pages stay nearly full; random inserts split in the middle.
    #[test]
    fn sequential_inserts_fill_pages() {
        let (mut io, index) = new_tree(true);
        for k in 0..4000u32 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        validate(&mut io, &index);
        let leaves = leaf_pages(&mut io, &index);
        let counts: Vec<usize> = leaves
            .iter()
            .map(|&no| page_get_n_recs(io.page(SPACE, no).unwrap()))
            .collect();
        // The first leaf comes from the root raise, which splits in the
        // middle (the copied page has no PAGE_LAST_INSERT); after that
        // every split happens at the insert point and leaves the left
        // page full but for the 1/16 reserve of clustered indexes.
        let full = counts[1..counts.len() - 1].iter().min().copied().unwrap();
        assert!(full >= 130, "{counts:?}");
        assert!(counts[0] < full, "{counts:?}");
        // Pages are allocated upwards for upward splits.
        assert!(leaves.windows(2).all(|w| w[0] < w[1]), "{leaves:?}");
    }

    #[rstest]
    fn search_latches(#[values(false, true)] comp: bool) {
        let (mut io, index) = new_tree(comp);
        for k in 0..1500 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        let key = kv_key(&index, 700);
        let root = index.root_page_id();
        let mut cur = BtrCur::for_index(&index);

        btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &key,
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
            &mut cur,
        )
        .unwrap();
        assert_eq!(io.page_latch(cur.page), Some(PageLatch::S));
        assert_eq!(io.index_latch(root), None);
        io.commit();

        btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &key,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        )
        .unwrap();
        assert_eq!(io.page_latch(cur.page), Some(PageLatch::X));
        io.commit();

        btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &key,
            PAGE_CUR_LE,
            BTR_MODIFY_TREE,
            &mut cur,
        )
        .unwrap();
        assert_eq!(io.index_latch(root), Some(true));
        let p = io.page(SPACE, cur.page.page_no).unwrap().to_vec();
        for sib in [btr_page_get_prev(&p), btr_page_get_next(&p)] {
            if sib != FILL_NULL {
                assert_eq!(
                    io.page_latch(PageId { space_id: SPACE, page_no: sib }),
                    Some(PageLatch::X)
                );
            }
        }
        io.commit();

        btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &key,
            PAGE_CUR_LE,
            BTR_SEARCH_PREV,
            &mut cur,
        )
        .unwrap();
        let p = io.page(SPACE, cur.page.page_no).unwrap().to_vec();
        let left = btr_page_get_prev(&p);
        assert_ne!(left, FILL_NULL);
        assert_eq!(
            cur.left_page,
            Some(PageId { space_id: SPACE, page_no: left })
        );
        assert_eq!(io.page_latch(cur.left_page.unwrap()), Some(PageLatch::S));
        io.commit();

        // Searching an upper level X-latches the page there.
        let mut cur = BtrCur::for_index(&index);
        io.lock_index(root, true);
        btr_cur_search_to_nth_level(
            &mut io,
            &index,
            1,
            &key,
            PAGE_CUR_LE,
            BTR_CONT_MODIFY_TREE,
            &mut cur,
        )
        .unwrap();
        assert_eq!(io.page_latch(cur.page), Some(PageLatch::X));
        assert_eq!(
            page_get_level(io.page(SPACE, cur.page.page_no).unwrap()),
            1
        );
        assert!(io.memo().contains(&Memo::IndexX(root)));
        io.commit();
    }

    #[rstest]
    fn open_at_index_side(#[values(false, true)] comp: bool) {
        let (mut io, index) = new_tree(comp);
        for k in 0..1000 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        let mut cur = BtrCur::for_index(&index);
        btr_cur_open_at_index_side(
            &mut io,
            true,
            &index,
            BTR_SEARCH_LEAF,
            &mut cur,
        )
        .unwrap();
        let p = io.page(SPACE, cur.page.page_no).unwrap().to_vec();
        assert_eq!(btr_page_get_prev(&p), FILL_NULL);
        let first = page_rec_get_next(&p, cur.rec).unwrap();
        assert_eq!(kv_rec_key(&p, &index, first), 0);
        io.commit();
        btr_cur_open_at_index_side(
            &mut io,
            false,
            &index,
            BTR_SEARCH_LEAF,
            &mut cur,
        )
        .unwrap();
        let p = io.page(SPACE, cur.page.page_no).unwrap().to_vec();
        assert_eq!(btr_page_get_next(&p), FILL_NULL);
        assert!(page_rec_is_supremum(cur.rec));
        io.commit();
    }

    /// Splits and root raises move record locks with their records and
    /// bump the modify clock of the split page.
    #[rstest]
    fn splits_move_record_locks(#[values(false, true)] comp: bool) {
        use std::sync::{Arc, atomic::AtomicU64};

        use crate::{
            innodb::innodb0types::TrxId,
            lock::{
                lock0lock::LockSys,
                lock0trx::{IsolationLevel, LockTrx},
                lock0types::{LOCK_REC_NOT_GAP, LockIndex, LockMode},
            },
        };
        struct T(TrxId, AtomicU64);
        impl LockTrx for T {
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
        let (mut io, index) = new_tree(comp);
        let sys = LockSys::with_lock_wait_timeout(None);
        io.set_lock_sys(Some(sys.clone()));
        let trx: crate::lock::lock0trx::TrxHandle =
            Arc::new(T(TrxId(9), AtomicU64::new(0)));
        let lidx = LockIndex { table_id: index.table_id, index_id: index.id };
        // Lock every 7th key while inserting.
        let mut locked = vec![];
        let root_clock = io.modify_clock(index.root_page_id());
        for k in 0..1200u32 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
            if k % 7 == 0 {
                let mut cur = BtrCur::for_index(&index);
                btr_cur_search_to_nth_level(
                    &mut io,
                    &index,
                    0,
                    &kv_key(&index, k),
                    PAGE_CUR_GE,
                    BTR_SEARCH_LEAF,
                    &mut cur,
                )
                .unwrap();
                let p = io.page(SPACE, cur.page.page_no).unwrap().to_vec();
                let heap_no = page_rec_get_heap_no(&p, cur.rec);
                let pref = crate::lock::lock0types::PageRef::new(
                    cur.page,
                    crate::page::page0page::page_dir_get_n_heap(&p),
                );
                assert!(
                    sys.rec_lock(
                        false,
                        LockMode::X.bits() | LOCK_REC_NOT_GAP,
                        pref,
                        heap_no,
                        lidx,
                        &trx
                    )
                    .unwrap()
                    .is_granted()
                );
                io.commit();
                locked.push(k);
            }
        }
        validate(&mut io, &index);
        assert!(io.modify_clock(index.root_page_id()) > root_clock);
        sys.validate().unwrap();
        // Each locked key's record is still locked where it now lives.
        for k in locked {
            let mut cur = BtrCur::for_index(&index);
            btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &kv_key(&index, k),
                PAGE_CUR_GE,
                BTR_SEARCH_LEAF,
                &mut cur,
            )
            .unwrap();
            let p = io.page(SPACE, cur.page.page_no).unwrap().to_vec();
            let heap_no = page_rec_get_heap_no(&p, cur.rec);
            io.commit();
            let locks = sys.rec_locks(cur.page);
            assert!(
                locks.iter().any(|l| l.heap_nos.contains(&heap_no)),
                "key {k} lost its lock: page {} heap {heap_no} {locks:?}",
                cur.page.page_no
            );
        }
        // No lock points at a record that does not exist.
        for page_no in leaf_pages(&mut io, &index) {
            let page = PageId { space_id: SPACE, page_no };
            let p = io.page(SPACE, page_no).unwrap().to_vec();
            let heaps = crate::page::page0page::page_heap_nos(&p).unwrap();
            for l in sys.rec_locks(page) {
                for h in l.heap_nos {
                    assert!(
                        heaps.contains(&h),
                        "lock on missing heap no {h} of page {page_no}"
                    );
                }
            }
        }
    }

    /// The insert asks the lock system for an insert intention lock on
    /// the gap before the next record: another transaction's gap lock
    /// there makes it wait; without that, the insert proceeds.
    #[rstest]
    fn insert_checks_gap_locks(#[values(false, true)] comp: bool) {
        use std::sync::Arc;

        use crate::{
            innodb::innodb0types::TrxId,
            lock::{
                lock0lock::LockSys,
                lock0trx::{IsolationLevel, LockTrx, TrxHandle},
                lock0types::{LOCK_GAP, LockIndex, LockMode, PageRef},
            },
            page::page0page::page_dir_get_n_heap,
        };
        struct T(TrxId);
        impl LockTrx for T {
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
        let (mut io, index) = new_tree(comp);
        for k in [10, 20, 30] {
            tree_insert(&mut io, &index, k, None).unwrap();
        }
        let sys = LockSys::with_lock_wait_timeout(None);
        let t1: TrxHandle = Arc::new(T(TrxId(1)));
        let t2: TrxHandle = Arc::new(T(TrxId(2)));
        let lidx = LockIndex { table_id: index.table_id, index_id: index.id };
        for t in [&t1, &t2] {
            assert!(
                sys.lock_table(0, t, index.table_id, LockMode::IX)
                    .unwrap()
                    .is_granted()
            );
        }
        // t1 gap-locks the gap before 20.
        let (pref, heap20) = {
            let p = io.page(SPACE, index.page).unwrap();
            let r = page_get_user_recs(p).unwrap()[1];
            (
                PageRef::new(index.root_page_id(), page_dir_get_n_heap(p)),
                page_rec_get_heap_no(p, r),
            )
        };
        assert!(
            sys.rec_lock(
                false,
                LockMode::S.bits() | LOCK_GAP,
                pref,
                heap20,
                lidx,
                &t1
            )
            .unwrap()
            .is_granted()
        );

        let insert = |io: &mut MemBtr, trx: &TrxHandle, k: u32| {
            let mut thr =
                LockOnlyTrx { lock_sys: sys.clone(), trx: trx.clone() };
            let mut entry = kv_tuple(&index, k, None);
            let mut cur = BtrCur::for_index(&index);
            btr_cur_search_to_nth_level(
                io,
                &index,
                0,
                &entry,
                PAGE_CUR_LE,
                BTR_MODIFY_LEAF,
                &mut cur,
            )
            .unwrap();
            let r = btr_cur_optimistic_insert(
                io,
                0,
                &mut cur,
                &index,
                &mut entry,
                0,
                &mut Some(&mut thr as &mut dyn BtrTrx),
            );
            io.commit();
            r
        };
        // 15 goes into the locked gap: t2 must wait, nothing is inserted.
        assert_eq!(insert(&mut io, &t2, 15), Err(DbErr::LockWait));
        assert_eq!(scan(&mut io, &index).len(), 3);
        // 25 goes into a free gap; t1 may insert into its own gap.
        assert!(matches!(
            insert(&mut io, &t2, 25),
            Ok(InsertResult::Inserted(_))
        ));
        assert!(matches!(
            insert(&mut io, &t1, 15),
            Ok(InsertResult::Inserted(_))
        ));
        let keys: Vec<u32> =
            scan(&mut io, &index).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec![10, 15, 20, 25, 30]);
        validate(&mut io, &index);
    }

    #[rstest]
    fn reorganize_keeps_records(#[values(false, true)] comp: bool) {
        let (mut io, index) = new_tree(comp);
        for k in (0..60).rev() {
            tree_insert(&mut io, &index, k, Some(&val(k, 50))).unwrap();
        }
        let root = index.root_page_id();
        io.latch_page(root, PageLatch::X).unwrap();
        let before: Vec<u32> = {
            let p = io.page(SPACE, root.page_no).unwrap();
            page_get_user_recs(p)
                .unwrap()
                .into_iter()
                .map(|r| kv_rec_key(p, &index, r))
                .collect()
        };
        assert!(btr_page_reorganize(&mut io, root, &index).unwrap());
        let p = io.page(SPACE, root.page_no).unwrap().to_vec();
        let after: Vec<u32> = page_get_user_recs(&p)
            .unwrap()
            .into_iter()
            .map(|r| kv_rec_key(&p, &index, r))
            .collect();
        assert_eq!(before, after);
        // After reorganizing, heap numbers follow key order.
        let first = page_rec_get_next(&p, page_get_infimum_rec(&p)).unwrap();
        assert_eq!(page_rec_get_heap_no(&p, first), 2);
        io.commit();
        validate(&mut io, &index);
    }

    #[test]
    fn duplicate_keys_in_non_unique_index() {
        // A secondary-style index whose two fields are both compared.
        let (mut io, mut index) = new_tree(true);
        index.n_uniq = 2;
        index.type_ = 0;
        for i in 0..800u32 {
            let k = i % 10;
            tree_insert(&mut io, &index, k, Some(&i.to_be_bytes())).unwrap();
        }
        validate(&mut io, &index);
        let got = scan(&mut io, &index);
        assert_eq!(got.len(), 800);
        assert!(got.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn too_big_record_is_rejected() {
        let (mut io, index) = new_tree(true);
        let big = vec![b'x'; 9000];
        let mut entry = kv_tuple(&index, 1, Some(&big));
        let mut cur = BtrCur::for_index(&index);
        btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &entry,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        )
        .unwrap();
        assert_eq!(
            btr_cur_optimistic_insert(
                &mut io, NO_LOG, &mut cur, &index, &mut entry, 0, &mut None
            ),
            Err(DbErr::TooBigRecord)
        );
        io.commit();
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// Random inserts keep the tree valid and equal to a model.
        #[test]
        fn random_inserts_keep_tree_valid(
            comp in any::<bool>(),
            ops in proptest::collection::vec((0u32..100_000, 0usize..400), 1..1500),
        ) {
            let (mut io, index) = new_tree(comp);
            let mut model = BTreeMap::new();
            for (k, len) in ops {
                if model.contains_key(&k) {
                    continue;
                }
                tree_insert(&mut io, &index, k, Some(&val(k, len))).unwrap();
                model.insert(k, Some(val(k, len)));
            }
            if let Err(e) = btr_validate_index(&mut io, &index) {
                prop_assert!(false, "{}", e);
            }
            let got = scan(&mut io, &index);
            prop_assert_eq!(got, model.into_iter().collect::<Vec<_>>());
            fsp_validate(&mut io, SPACE).unwrap();
        }
    }
}
