#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use rstest::rstest;

    #[allow(unused_imports)]
    use crate::tests::test0utils::{alloc_page, block};

    use crate::{
        btr::{
            btr0btr::*,
            btr0cur::*,
            btr0io::{BtrIo, MemBtr, Memo, PageLatch},
            btr0merge::btr_merge_in_steps,
            btr0merge_tests::delete_only,
            btr0types::*,
            btr0upd::{Upd, UpdField},
        },
        data::data0types::{BigRec, DTuple},
        fil::fil0types::FILL_NULL,
        fsp::fsp0fsp::{
            FsegHeaderRef, FspHeader, InodeRef, fseg_create, fseg_free_step,
            fseg_free_step_not_header, fseg_id, fseg_inode_get,
            fseg_n_reserved_pages_low, fsp_header_init, fsp_validate,
        },
        fsp::fsp0types::Direction,
        fut::fut0fut::{FilePages, waiting},
        innodb::innodb0types::{DbErr, PageId},
        mtr::mtr0mtr::redo_verified_pages,
        page::{
            page0cur::{
                PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE, page_cur_tuple_insert,
            },
            page0key::page_rec_get_offsets,
            page0page::{
                LowKey, PAGE_BTR_SEG_LEAF, PAGE_BTR_SEG_TOP, PAGE_DATA,
                PAGE_HEADER, page_copy_rec_list_end,
                page_create_prefix_logged, page_create_truncated_logged,
                page_get_data_size, page_get_high_key, page_get_infimum_rec,
                page_get_level, page_get_low_key, page_get_max_insert_size,
                page_get_max_insert_size_after_reorganize,
                page_get_n_left_out, page_get_n_recs, page_get_user_recs,
                page_has_prefixes, page_is_leaf, page_rec_get_heap_no,
                page_rec_get_next, page_rec_is_supremum,
                page_set_index_id_logged, page_set_level_logged,
                page_set_limits_logged, page_validate,
            },
            page0types::PageWrite,
        },
        rem::{
            rem0rec::{
                REC_INFO_MIN_REC_FLAG, rec_convert_dtuple_to_owned,
                rec_get_converted_size, rec_get_nth_field, rec_get_offsets,
            },
            rem0types::{
                DICT_CLUSTERED, DICT_NORMALIZED, DICT_PREFIX_PAGES,
                DICT_TRUNCATED_PAGES, IndexDef, PREFIX_MAX_NODE_PTR_SIZE,
                PREFIX_MAX_REC_SIZE,
            },
        },
        tests::test0blob::*,
        tests::test0utils::{
            format_bits, kv_index_prefix, kv_index_sys, kv_key, kv_rec_key,
            kv_tuple, kv_val_field,
        },
    };

    pub(crate) const SPACE: u32 = 5;
    const NO_LOG: usize =
        BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;

    /// A tablespace with an empty tree of [`kv_index_sys`].
    pub(crate) fn new_tree(comp: bool) -> (MemBtr, IndexDef) {
        new_tree_sized(comp, 64)
    }

    /// [`new_tree`] in a tablespace of `n_pages` pages.
    pub(crate) fn new_tree_sized(
        comp: bool,
        n_pages: u32,
    ) -> (MemBtr, IndexDef) {
        new_tree_of(comp, n_pages, format_bits(comp))
    }

    /// [`new_tree_sized`] with the type bits `format`.
    pub(crate) fn new_tree_of(
        comp: bool,
        n_pages: u32,
        format: u32,
    ) -> (MemBtr, IndexDef) {
        let mut io = MemBtr::new();
        io.spaces.create_space(SPACE, n_pages);
        fsp_header_init(&mut io, SPACE, n_pages, 0).unwrap();
        let root = block(waiting(&mut io, |io| {
            btr_create(io, DICT_CLUSTERED | format, SPACE, 7, comp)
        }))
        .unwrap()
        .unwrap();
        block(io.commit()).unwrap();
        let mut index = kv_index_sys(comp);
        index.type_ |= format;
        index.space = SPACE;
        index.page = root;
        (io, index)
    }

    /// [`new_tree`] without prefixes, whatever the environment asks for. Only
    /// there, a delete looks for itself whether a merge is futile.
    fn new_plain_tree(comp: bool) -> (MemBtr, IndexDef) {
        new_tree_of(comp, 64, 0)
    }

    /// An empty tree of [`kv_index_prefix`].
    pub(crate) fn new_prefix_tree(
        long_keys: bool,
        n_pages: u32,
    ) -> (MemBtr, IndexDef) {
        new_prefix_tree_of(long_keys, false, n_pages)
    }

    /// [`new_prefix_tree`], or the same in the truncated format.
    pub(crate) fn new_prefix_tree_of(
        long_keys: bool,
        truncated: bool,
        n_pages: u32,
    ) -> (MemBtr, IndexDef) {
        let mut io = MemBtr::new();
        io.spaces.create_space(SPACE, n_pages);
        fsp_header_init(&mut io, SPACE, n_pages, 0).unwrap();
        let mut index = kv_index_prefix(long_keys);
        if truncated {
            index.type_ |= DICT_TRUNCATED_PAGES;
        }
        let root = block(waiting(&mut io, |io| {
            btr_create_index(io, index.type_, SPACE, &index)
        }))
        .unwrap()
        .unwrap();
        block(io.commit()).unwrap();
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
        let big_rec =
            tree_insert_entry(io, index, &mut kv_tuple(index, key, val))?;
        store_big_rec(io, index, key, big_rec)
    }

    /// [`tree_insert`] of a whole entry, without the externally stored fields.
    fn tree_insert_entry(
        io: &mut MemBtr,
        index: &IndexDef,
        entry: &mut DTuple,
    ) -> Result<Option<BigRec>, DbErr> {
        let mut cur = BtrCur::for_index(index);
        block(btr_cur_search_to_nth_level(
            io,
            index,
            0,
            entry,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        ))?;
        assert!(io.index_latch(index.root_page_id()).is_none());
        let mut big_rec = None;
        let r = block(waiting(io, |io| {
            btr_cur_optimistic_insert(
                io,
                NO_LOG,
                &mut cur,
                index,
                entry,
                0,
                &mut None,
                &mut big_rec,
            )
        }));
        block(io.commit()).unwrap();
        match r? {
            InsertResult::Inserted(_) => return Ok(big_rec),
            InsertResult::Fail => {}
        }
        block(btr_cur_search_to_nth_level(
            io,
            index,
            0,
            entry,
            PAGE_CUR_LE,
            BTR_MODIFY_TREE,
            &mut cur,
        ))?;
        let r = block(waiting(io, |io| {
            btr_cur_pessimistic_insert(
                io,
                NO_LOG,
                &mut cur,
                index,
                entry,
                0,
                &mut None,
                &mut big_rec,
            )
        }));
        block(io.commit()).unwrap();
        r?;
        Ok(big_rec)
    }

    /// The second half of `row_ins_index_entry_low` /
    /// `row_upd_clust_rec`: writes the externally stored fields of the
    /// record `key` under `BTR_MODIFY_TREE`.
    fn store_big_rec(
        io: &mut MemBtr,
        index: &IndexDef,
        key: u32,
        big_rec: Option<crate::data::data0types::BigRec>,
    ) -> Result<(), DbErr> {
        let Some(big_rec) = big_rec else {
            return Ok(());
        };
        let mut cur = BtrCur::for_index(index);
        assert!(position(io, index, key, BTR_MODIFY_TREE, &mut cur));
        let offsets = {
            let p = block(io.page(SPACE, cur.page.page_no)).unwrap();
            page_rec_get_offsets(p, cur.rec, index, usize::MAX).unwrap()
        };
        let r = block(btr_store_big_rec_extern_fields(
            io, index, cur.page, cur.rec, &offsets, &big_rec,
        ));
        block(io.commit()).unwrap();
        r
    }

    /// Positions a cursor on `key` with `latch_mode`; returns whether the
    /// key exists.
    pub(crate) fn position(
        io: &mut MemBtr,
        index: &IndexDef,
        key: u32,
        latch_mode: usize,
        cur: &mut BtrCur,
    ) -> bool {
        block(btr_cur_search_to_nth_level(
            io,
            index,
            0,
            &kv_key(index, key),
            PAGE_CUR_LE,
            latch_mode,
            cur,
        ))
        .unwrap();
        let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
        crate::page::page0page::page_rec_is_user_rec(cur.rec)
            && kv_rec_key(&p, index, cur.rec) == key
    }

    /// `row_purge_remove_clust_if_poss`: an optimistic delete under
    /// `BTR_MODIFY_LEAF`, else a pessimistic one under `BTR_MODIFY_TREE`.
    pub(crate) fn tree_delete(
        io: &mut MemBtr,
        index: &IndexDef,
        key: u32,
    ) -> Result<bool, DbErr> {
        let search = kv_key(index, key);
        block(btr_free_values_before(io, index, &search, None))?;
        let mut cur = BtrCur::for_index(index);
        if !position(io, index, key, BTR_MODIFY_LEAF, &mut cur) {
            block(io.commit()).unwrap();
            return Ok(false);
        }
        let r = block(waiting(io, |io| {
            btr_cur_optimistic_delete(io, &mut cur, index)
        }));
        block(io.commit()).unwrap();
        if r? {
            return Ok(true);
        }
        assert!(position(io, index, key, BTR_MODIFY_TREE, &mut cur));
        let r = block(waiting(io, |io| {
            btr_cur_pessimistic_delete(io, false, &mut cur, index)
        }));
        block(io.commit()).unwrap();
        r.map(|_| true)
    }

    /// [`tree_delete`] for the prefix format, without the exclusive index
    /// latch. Nobody latches a page but the root without holding the page
    /// that leads to it.
    pub(crate) fn tree_delete_in_steps(
        io: &mut MemBtr,
        index: &IndexDef,
        key: u32,
    ) -> bool {
        let mut cur = BtrCur::for_index(index);
        io.latched_alone.clear();
        let found = position(io, index, key, BTR_MODIFY_LEAF, &mut cur);
        if found {
            let r = block(waiting(io, |io| {
                btr_cur_delete_on_leaf(io, &mut cur, index, true)
            }));
            assert!(r.unwrap());
        }
        block(io.commit()).unwrap();
        if let Some(key) = cur.merge.take() {
            block(btr_merge_in_steps(io, index, &key)).unwrap();
        }
        let root = index.root_page_id();
        assert!(io.latched_alone.iter().all(|p| *p == root));
        assert_eq!(io.index_latch(root), None);
        found
    }

    /// `row_upd_clust_rec`: an optimistic update under `BTR_MODIFY_LEAF`,
    /// else a pessimistic one under `BTR_MODIFY_TREE`. Returns whether it was
    /// pessimistic.
    pub(crate) fn tree_update(
        io: &mut MemBtr,
        index: &IndexDef,
        key: u32,
        val: Option<&[u8]>,
    ) -> Result<bool, DbErr> {
        let update = Upd {
            info_bits: 0,
            fields: vec![UpdField {
                field_no: kv_val_field(index),
                new_val: kv_tuple(index, key, val).fields[kv_val_field(index)]
                    .clone(),
                orig_len: 0,
            }],
        };
        let search = kv_key(index, key);
        block(btr_free_values_before(io, index, &search, Some(&update)))?;
        let mut cur = BtrCur::for_index(index);
        assert!(position(io, index, key, BTR_MODIFY_LEAF, &mut cur));
        let r = block(waiting(io, |io| {
            btr_cur_optimistic_update(
                io, NO_LOG, &mut cur, index, &update, 0, &mut None,
            )
        }));
        block(io.commit()).unwrap();
        if r? == UpdateResult::Success {
            return Ok(false);
        }
        assert!(position(io, index, key, BTR_MODIFY_TREE, &mut cur));
        let mut big_rec = None;
        let r = block(waiting(io, |io| {
            btr_cur_pessimistic_update(
                io,
                NO_LOG,
                &mut cur,
                index,
                &update,
                0,
                &mut None,
                &mut big_rec,
            )
        }));
        block(io.commit()).unwrap();
        r?;
        store_big_rec(io, index, key, big_rec)?;
        Ok(true)
    }

    /// Inserts and updates on a page that leaves out the first 3 bytes of its
    /// keys. The limits are set on the root, which has none in a real tree, and
    /// the cursor is put on its record without a search. The last record fits
    /// exactly, but only without these bytes.
    #[test]
    fn changes_of_a_truncated_page() {
        const N: usize = 3;
        let (mut io, index) = new_prefix_tree(false, 64);
        let page = index.root_page_id();
        block(io.latch_page(page, PageLatch::X)).unwrap();
        frame_mut(&mut io, page).unwrap().redo(|p, r| {
            page_create_truncated_logged(p, r).unwrap();
            let low = LowKey { bytes: vec![0, 0, 1], cut: false };
            let high = [0, 0, 1, 0xFF];
            page_set_limits_logged(p, &index, &low, &high, false, r)
                .unwrap()
                .unwrap();
        });
        block(io.commit()).unwrap();
        let mut rows = BTreeMap::new();
        // The cursor on the last record up to `key`.
        let cursor = |rows: &BTreeMap<u32, Vec<u8>>, p: &[u8], key: u32| {
            let recs = page_get_user_recs(p).unwrap();
            let mut cur = BtrCur::for_index(&index);
            cur.rec = match rows.range(..=key).count() {
                0 => page_get_infimum_rec(p),
                n => recs[n - 1],
            };
            cur
        };
        let check = |rows: &BTreeMap<u32, Vec<u8>>, p: &[u8]| {
            let recs = page_get_user_recs(p).unwrap();
            assert_eq!(recs.len(), rows.len());
            for (&rec, (key, val)) in recs.iter().zip(rows) {
                let t = kv_tuple(&index, *key, Some(val));
                let (b, at) =
                    rec_convert_dtuple_to_owned(&index, &t, 0).unwrap();
                let data = &b[at + N..];
                assert_eq!(p[rec - at..rec - 5], b[..at - 5], "{key}");
                assert_eq!(&p[rec..rec + data.len()], data, "{key}");
            }
        };
        let mut n_updates = [0; 2];
        for i in 0u32.. {
            // In no order, so that no split at the last insert is prepared.
            let key = 0x100 + i * 37 % 251;
            let p = block(io.page(SPACE, page.page_no)).unwrap().to_vec();
            let room = page_get_max_insert_size(&p, 1);
            let empty = kv_tuple(&index, key, Some(&[]));
            let size = rec_get_converted_size(&index, &empty, 0).unwrap() - N;
            let last = room < 450;
            // A length from 128 on takes one byte more.
            let len =
                if last { room - size - 1 } else { 40 + i as usize % 200 };
            assert!(!last || len >= 128);
            let val = vec![i as u8; len];
            let mut entry = kv_tuple(&index, key, Some(&val));
            let mut cur = cursor(&rows, &p, key);
            block(io.latch_page(page, PageLatch::X)).unwrap();
            let done = block(waiting(&mut io, |io| {
                btr_cur_optimistic_insert(
                    io, NO_LOG, &mut cur, &index, &mut entry, 0, &mut None,
                    &mut None,
                )
            }));
            assert!(matches!(done, Ok(InsertResult::Inserted(_))), "{done:?}");
            rows.insert(key, val);
            block(io.commit()).unwrap();
            let p = block(io.page(SPACE, page.page_no)).unwrap().to_vec();
            check(&rows, &p);
            if last {
                assert_eq!(page_get_max_insert_size(&p, 0), 0);
                break;
            }
            if room < 1000 {
                // No more updates, and no room of deleted records, which
                // would hide a record that is counted as too large.
                assert!(btr_page_reorganize(&mut io, page, &index).unwrap());
                block(io.commit()).unwrap();
                continue;
            }

            // An older row gets a value of the same or of another size.
            let (&key, val) = rows.iter().nth(rows.len() / 2).unwrap();
            let len = (val.len() + i as usize % 2 * 50) % 200;
            n_updates[usize::from(len != val.len())] += 1;
            let val = vec![!i as u8; len];
            let field = kv_val_field(&index);
            let update = Upd {
                info_bits: 0,
                fields: vec![UpdField {
                    field_no: field,
                    new_val: kv_tuple(&index, key, Some(&val)).fields[field]
                        .clone(),
                    orig_len: 0,
                }],
            };
            let mut cur = cursor(&rows, &p, key);
            block(io.latch_page(page, PageLatch::X)).unwrap();
            let done = block(waiting(&mut io, |io| {
                btr_cur_optimistic_update(
                    io, NO_LOG, &mut cur, &index, &update, 0, &mut None,
                )
            }));
            assert_eq!(done, Ok(UpdateResult::Success));
            rows.insert(key, val);
            block(io.commit()).unwrap();
            let p = block(io.page(SPACE, page.page_no)).unwrap().to_vec();
            check(&rows, &p);
        }
        assert!(n_updates.iter().all(|&n| n > 5), "{n_updates:?}");
    }

    pub(crate) fn validate(io: &mut MemBtr, index: &IndexDef) {
        if let Err(e) = block(btr_validate_index(io, index)) {
            let dump = block(btr_print_index(io, index)).unwrap_or_default();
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
        block(btr_cur_open_at_index_side(
            io,
            true,
            index,
            BTR_SEARCH_LEAF,
            &mut cur,
        ))
        .unwrap();
        let mut out = vec![];
        let mut page = cur.page;
        loop {
            let p =
                block(io.page(page.space_id, page.page_no)).unwrap().to_vec();
            for r in page_get_user_recs(&p).unwrap() {
                let offsets =
                    page_rec_get_offsets(&p, r, index, usize::MAX).unwrap();
                let v =
                    rec_get_nth_field(&p, r, &offsets, kv_val_field(index))
                        .map(<[u8]>::to_vec);
                out.push((kv_rec_key(&p, index, r), v));
            }
            let next = btr_page_get_next(&p);
            if next == FILL_NULL {
                break;
            }
            page = PageId { space_id: SPACE, page_no: next };
            block(io.latch_page(page, PageLatch::S)).unwrap();
        }
        block(io.commit()).unwrap();
        out
    }

    pub(crate) fn height(io: &mut MemBtr, index: &IndexDef) -> usize {
        page_get_level(block(io.page(SPACE, index.page)).unwrap()) + 1
    }

    pub(crate) fn leaf_pages(io: &mut MemBtr, index: &IndexDef) -> Vec<u32> {
        let mut cur = BtrCur::for_index(index);
        block(btr_cur_open_at_index_side(
            io,
            true,
            index,
            BTR_SEARCH_LEAF,
            &mut cur,
        ))
        .unwrap();
        block(io.commit()).unwrap();
        let mut out = vec![cur.page.page_no];
        loop {
            let next = btr_page_get_next(
                block(io.page(SPACE, *out.last().unwrap())).unwrap(),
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
        let p = block(io.page(SPACE, index.page)).unwrap().to_vec();
        assert_eq!(btr_page_get_prev(&p), FILL_NULL);
        assert_eq!(btr_page_get_next(&p), FILL_NULL);
        for k in 0..2000 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        validate(&mut io, &index);
        let total = block(btr_get_size(&mut io, &index, false)).unwrap();
        let leaves = block(btr_get_size(&mut io, &index, true)).unwrap();
        assert!(leaves >= leaf_pages(&mut io, &index).len(), "{leaves}");
        assert!(total > leaves);
        block(btr_free_but_not_root(&mut io, SPACE, index.page)).unwrap();
        block(waiting(&mut io, |io| btr_free_root(io, SPACE, index.page)))
            .unwrap();
        block(io.commit()).unwrap();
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
            block(btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &kv_key(&index, k),
                PAGE_CUR_GE,
                BTR_SEARCH_LEAF,
                &mut cur,
            ))
            .unwrap();
            let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
            assert_eq!(kv_rec_key(&p, &index, cur.rec), k);
            assert_eq!(cur.up_match, 1);
            block(io.commit()).unwrap();
        }
        let mut cur = BtrCur::for_index(&index);
        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &kv_key(&index, 4),
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
            &mut cur,
        ))
        .unwrap();
        let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
        assert_eq!(kv_rec_key(&p, &index, cur.rec), 3);
        assert_eq!(cur.low_match, 0);
        block(io.commit()).unwrap();
    }

    /// A search gives the match of the key with the records on both sides,
    /// also if one of them is on the next page.
    #[rstest]
    fn the_match_with_both_limits(
        #[values(
            0,
            DICT_NORMALIZED,
            DICT_NORMALIZED | DICT_PREFIX_PAGES,
            DICT_NORMALIZED | DICT_PREFIX_PAGES | DICT_TRUNCATED_PAGES
        )]
        format: u32,
    ) {
        use rand::{SeedableRng, seq::SliceRandom};
        let (mut io, index) = if format & DICT_PREFIX_PAGES == 0 {
            new_tree_of(true, 64, format)
        } else {
            let truncated = format & DICT_TRUNCATED_PAGES != 0;
            new_prefix_tree_of(false, truncated, 64)
        };
        let n = 3000u32;
        let mut keys: Vec<u32> = (0..n).map(|k| k * 3).collect();
        keys.shuffle(&mut rand_chacha::ChaCha8Rng::seed_from_u64(7));
        for k in keys {
            tree_insert(&mut io, &index, k, Some(&val(k, 60))).unwrap();
        }
        assert!(height(&mut io, &index) >= 2);
        let (mut n_at_end, mut n_up_at_end) = (0, 0);
        for k in 0..3 * n {
            for mode in [PAGE_CUR_L, PAGE_CUR_LE] {
                let mut cur = BtrCur::for_index(&index);
                let key = kv_key(&index, k);
                let latch = BTR_SEARCH_LEAF;
                block(btr_cur_search_to_nth_level(
                    &mut io, &index, 0, &key, mode, latch, &mut cur,
                ))
                .unwrap();
                let p = io.held(cur.page).unwrap().to_vec();
                block(io.commit()).unwrap();
                let equal = k % 3 == 0;
                let low = match mode {
                    PAGE_CUR_L if equal => k.checked_sub(3),
                    _ => Some(k - k % 3),
                };
                let up = low.map_or(0, |low| low + 3);
                let matched = |other: Option<u32>| match other {
                    Some(other) if other == k => (1, 0),
                    Some(other) => {
                        (0, (k ^ other).leading_zeros() as usize / 8)
                    }
                    None => (0, 0),
                };
                let case = format!("{k} {mode}");
                let got = (cur.low_match, cur.low_bytes);
                assert_eq!(got, matched(low), "{case}");
                let up = (up < 3 * n).then_some(up);
                let next = page_rec_get_next(&p, cur.rec).unwrap();
                let at_end = page_rec_is_supremum(next) && up.is_some();
                n_at_end += u32::from(at_end);
                n_up_at_end += u32::from(at_end && cur.up_match == 1);
                let got = (cur.up_match, cur.up_bytes);
                if at_end && format & DICT_TRUNCATED_PAGES != 0 {
                    // The high key can be shorter than the next key.
                    assert!(got <= matched(up), "{case}");
                } else {
                    assert_eq!(got, matched(up), "{case}");
                }
            }
        }
        assert!(n_at_end > 20);
        if format & DICT_TRUNCATED_PAGES == 0 {
            assert!(n_up_at_end > 5);
        }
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
            .map(|&no| page_get_n_recs(block(io.page(SPACE, no)).unwrap()))
            .collect();
        // The first leaf comes from the root raise, which splits in the
        // middle (the copied page has no PAGE_LAST_INSERT); after that
        // every split happens at the insert point and leaves the left
        // page full but for the 1/16 reserve of clustered indexes.
        let full = counts[1..counts.len() - 1].iter().min().copied().unwrap();
        assert!(full >= 115, "{counts:?}");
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

        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &key,
            PAGE_CUR_LE,
            BTR_SEARCH_LEAF,
            &mut cur,
        ))
        .unwrap();
        assert_eq!(io.page_latch(cur.page), Some(PageLatch::S));
        assert_eq!(io.index_latch(root), None);
        block(io.commit()).unwrap();

        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &key,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        ))
        .unwrap();
        assert_eq!(io.page_latch(cur.page), Some(PageLatch::X));
        block(io.commit()).unwrap();

        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &key,
            PAGE_CUR_LE,
            BTR_MODIFY_TREE,
            &mut cur,
        ))
        .unwrap();
        assert_eq!(io.index_latch(root), Some(true));
        let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
        for sib in [btr_page_get_prev(&p), btr_page_get_next(&p)] {
            if sib != FILL_NULL {
                assert_eq!(
                    io.page_latch(PageId { space_id: SPACE, page_no: sib }),
                    Some(PageLatch::X)
                );
            }
        }
        block(io.commit()).unwrap();

        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &key,
            PAGE_CUR_LE,
            BTR_SEARCH_PREV,
            &mut cur,
        ))
        .unwrap();
        let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
        let left = btr_page_get_prev(&p);
        assert_ne!(left, FILL_NULL);
        assert_eq!(
            cur.left_page,
            Some(PageId { space_id: SPACE, page_no: left })
        );
        assert_eq!(io.page_latch(cur.left_page.unwrap()), Some(PageLatch::S));
        block(io.commit()).unwrap();

        // Searching an upper level X-latches the page there.
        let mut cur = BtrCur::for_index(&index);
        block(io.lock_index(&index, true)).unwrap();
        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            1,
            &key,
            PAGE_CUR_LE,
            BTR_CONT_MODIFY_TREE,
            &mut cur,
        ))
        .unwrap();
        assert_eq!(io.page_latch(cur.page), Some(PageLatch::X));
        assert_eq!(
            page_get_level(block(io.page(SPACE, cur.page.page_no)).unwrap()),
            1
        );
        assert!(io.memo().contains(&Memo::IndexX(root)));
        block(io.commit()).unwrap();
    }

    #[rstest]
    fn open_at_index_side(#[values(false, true)] comp: bool) {
        let (mut io, index) = new_tree(comp);
        for k in 0..1000 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        let mut cur = BtrCur::for_index(&index);
        block(btr_cur_open_at_index_side(
            &mut io,
            true,
            &index,
            BTR_SEARCH_LEAF,
            &mut cur,
        ))
        .unwrap();
        let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
        assert_eq!(btr_page_get_prev(&p), FILL_NULL);
        let first = page_rec_get_next(&p, cur.rec).unwrap();
        assert_eq!(kv_rec_key(&p, &index, first), 0);
        block(io.commit()).unwrap();
        block(btr_cur_open_at_index_side(
            &mut io,
            false,
            &index,
            BTR_SEARCH_LEAF,
            &mut cur,
        ))
        .unwrap();
        let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
        assert_eq!(btr_page_get_next(&p), FILL_NULL);
        assert!(page_rec_is_supremum(cur.rec));
        block(io.commit()).unwrap();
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
                block(btr_cur_search_to_nth_level(
                    &mut io,
                    &index,
                    0,
                    &kv_key(&index, k),
                    PAGE_CUR_GE,
                    BTR_SEARCH_LEAF,
                    &mut cur,
                ))
                .unwrap();
                let p =
                    block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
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
                block(io.commit()).unwrap();
                locked.push(k);
            }
        }
        validate(&mut io, &index);
        assert!(io.modify_clock(index.root_page_id()) > root_clock);
        sys.validate().unwrap();
        // Each locked key's record is still locked where it now lives.
        for k in locked {
            let mut cur = BtrCur::for_index(&index);
            block(btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &kv_key(&index, k),
                PAGE_CUR_GE,
                BTR_SEARCH_LEAF,
                &mut cur,
            ))
            .unwrap();
            let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
            let heap_no = page_rec_get_heap_no(&p, cur.rec);
            block(io.commit()).unwrap();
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
            let p = block(io.page(SPACE, page_no)).unwrap().to_vec();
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
            let p = block(io.page(SPACE, index.page)).unwrap();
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
            block(btr_cur_search_to_nth_level(
                io,
                &index,
                0,
                &entry,
                PAGE_CUR_LE,
                BTR_MODIFY_LEAF,
                &mut cur,
            ))
            .unwrap();
            let r = block(waiting(io, |io| {
                btr_cur_optimistic_insert(
                    io,
                    0,
                    &mut cur,
                    &index,
                    &mut entry,
                    0,
                    &mut Some(&mut thr as &mut dyn BtrTrx<_>),
                    &mut None,
                )
            }));
            block(io.commit()).unwrap();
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
        block(io.latch_page(root, PageLatch::X)).unwrap();
        let before: Vec<u32> = {
            let p = block(io.page(SPACE, root.page_no)).unwrap();
            page_get_user_recs(p)
                .unwrap()
                .into_iter()
                .map(|r| kv_rec_key(p, &index, r))
                .collect()
        };
        assert!(btr_page_reorganize(&mut io, root, &index).unwrap());
        let p = block(io.page(SPACE, root.page_no)).unwrap().to_vec();
        let after: Vec<u32> = page_get_user_recs(&p)
            .unwrap()
            .into_iter()
            .map(|r| kv_rec_key(&p, &index, r))
            .collect();
        assert_eq!(before, after);
        // After reorganizing, heap numbers follow key order.
        let first = page_rec_get_next(&p, page_get_infimum_rec(&p)).unwrap();
        assert_eq!(page_rec_get_heap_no(&p, first), 2);
        block(io.commit()).unwrap();
        validate(&mut io, &index);
    }

    #[test]
    fn duplicate_keys_in_non_unique_index() {
        // A secondary-style index whose two fields are both compared.
        let (mut io, mut index) = new_tree(true);
        index.n_uniq = 2;
        index.type_ = format_bits(index.comp);
        for i in 0..800u32 {
            let k = i % 10;
            tree_insert(&mut io, &index, k, Some(&i.to_be_bytes())).unwrap();
        }
        validate(&mut io, &index);
        let got = scan(&mut io, &index);
        assert_eq!(got.len(), 800);
        assert!(got.windows(2).all(|w| w[0] < w[1]));
    }

    /// Only clustered index records can store columns externally: a
    /// secondary index record that does not fit is refused.
    #[test]
    fn too_big_record_is_rejected() {
        let (mut io, mut index) = new_tree(true);
        index.type_ = format_bits(index.comp);
        index.n_uniq = 2;
        let big = vec![b'x'; 9000];
        let mut entry = kv_tuple(&index, 1, Some(&big));
        let mut cur = BtrCur::for_index(&index);
        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &entry,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        ))
        .unwrap();
        assert_eq!(
            block(waiting(&mut io, |io| btr_cur_optimistic_insert(
                io, NO_LOG, &mut cur, &index, &mut entry, 0, &mut None,
                &mut None,
            ))),
            Err(DbErr::TooBigRecord)
        );
        block(io.commit()).unwrap();
    }

    /// Deleting every record in ascending, descending or random order
    /// merges, discards and lifts pages until only the empty root is
    /// left, and returns all pages to the file segments.
    #[rstest]
    fn delete_everything(
        #[values(false, true)] comp: bool,
        #[values(0, 1, 2)] order: u32,
    ) {
        let (mut io, index) = new_tree(comp);
        let n = 3000u32;
        for k in 0..n {
            tree_insert(&mut io, &index, k, Some(&val(k, 60))).unwrap();
        }
        assert!(height(&mut io, &index) >= 2);
        let pages_full = block(btr_get_size(&mut io, &index, false)).unwrap();
        let mut keys: Vec<u32> = (0..n).collect();
        match order {
            1 => keys.reverse(),
            2 => {
                use rand::{SeedableRng, seq::SliceRandom};
                keys.shuffle(&mut rand_chacha::ChaCha8Rng::seed_from_u64(11));
            }
            _ => {}
        }
        let mut model: BTreeMap<u32, Option<Vec<u8>>> =
            (0..n).map(|k| (k, Some(val(k, 60)))).collect();
        for (i, &k) in keys.iter().enumerate() {
            assert!(tree_delete(&mut io, &index, k).unwrap());
            model.remove(&k);
            if i % 300 == 0 {
                validate(&mut io, &index);
                assert_eq!(
                    scan(&mut io, &index),
                    model.clone().into_iter().collect::<Vec<_>>()
                );
            }
        }
        validate(&mut io, &index);
        assert_eq!(height(&mut io, &index), 1);
        assert_eq!(
            page_get_n_recs(block(io.page(SPACE, index.page)).unwrap()),
            0
        );
        assert!(!tree_delete(&mut io, &index, 5).unwrap());
        // All pages but the root went back to the segments' free lists
        // (fragment pages are returned to the space).
        let used = block(btr_get_size(&mut io, &index, true)).unwrap();
        assert!(used <= 1, "{used} leaf pages still used (of {pages_full})");
        fsp_validate(&mut io, SPACE).unwrap();
        // The tree is usable again.
        for k in 0..500 {
            tree_insert(&mut io, &index, k, Some(&val(k, 60))).unwrap();
        }
        validate(&mut io, &index);
    }

    /// Deletes `key` with the tree latched exclusively, also if that isn't
    /// needed.
    fn delete_pessimistic(io: &mut MemBtr, index: &IndexDef, key: u32) {
        let mut cur = BtrCur::for_index(index);
        assert!(position(io, index, key, BTR_MODIFY_TREE, &mut cur));
        block(waiting(io, |io| {
            btr_cur_pessimistic_delete(io, false, &mut cur, index)
        }))
        .unwrap();
        block(io.commit()).unwrap();
    }

    /// Whether [`btr_cur_optimistic_delete`] deletes `key`.
    fn delete_optimistic(io: &mut MemBtr, index: &IndexDef, key: u32) -> bool {
        let mut cur = BtrCur::for_index(index);
        assert!(position(io, index, key, BTR_MODIFY_LEAF, &mut cur));
        let r = block(waiting(io, |io| {
            btr_cur_optimistic_delete(io, &mut cur, index)
        }));
        block(io.commit()).unwrap();
        r.unwrap()
    }

    /// A delete that finds out on the leaf that no merge is possible leaves the
    /// same pages as one that tries it with the exclusive index latch. And that
    /// latch is taken only if a page goes.
    #[rstest]
    fn futile_merges_are_not_tried(
        #[values(false, true)] comp: bool,
        #[values(0, 1, 2)] order: u32,
    ) {
        use rand::{SeedableRng, seq::SliceRandom};
        const ROWS: u32 = 3000;
        let (mut io, index) = new_plain_tree(comp);
        let (mut io2, index2) = new_plain_tree(comp);
        for k in 0..ROWS {
            let v = val(k, 60 + k as usize % 50);
            tree_insert(&mut io, &index, k, Some(&v)).unwrap();
            tree_insert(&mut io2, &index2, k, Some(&v)).unwrap();
        }
        let full = leaf_pages(&mut io, &index).len();
        let mut keys: Vec<u32> = (0..ROWS).collect();
        match order {
            1 => keys.reverse(),
            2 => keys.shuffle(&mut rand_chacha::ChaCha8Rng::seed_from_u64(3)),
            _ => {}
        }
        block(io.commit()).unwrap();
        let (mut leaves, mut n_futile) = (full, 0);
        for k in keys {
            let on_leaf = delete_optimistic(&mut io, &index, k);
            if !on_leaf {
                delete_pessimistic(&mut io, &index, k);
            }
            delete_pessimistic(&mut io2, &index2, k);
            let pages = leaf_pages(&mut io, &index);
            assert_eq!(pages, leaf_pages(&mut io2, &index2), "{k}");
            // The last leaf is lifted, and then the root is one.
            let went = pages.len() < leaves || pages == [index.page];
            assert!(on_leaf || went, "{k}");
            leaves = pages.len();
            for page_no in pages {
                let p = block(io.page(SPACE, page_no)).unwrap().to_vec();
                let p2 = block(io2.page(SPACE, page_no)).unwrap();
                // Without the LSN.
                assert!(p[38..16_376] == p2[38..16_376], "{page_no} {k}");
                let small =
                    page_get_data_size(p2) < BTR_CUR_PAGE_COMPRESS_LIMIT;
                n_futile += usize::from(on_leaf && small);
            }
            block(io.commit()).unwrap();
            block(io2.commit()).unwrap();
        }
        assert_eq!(leaves, 1);
        assert!(n_futile > full, "{n_futile} {full}");
        validate(&mut io, &index);
    }

    /// The rows of a page are merged if the sibling has just enough room for
    /// them and keeps an eighth of a page free, and one byte more is too much.
    /// The page at the left end is merged to the right.
    #[rstest]
    fn a_merge_needs_just_enough_room(
        #[values(false, true)] comp: bool,
        #[values(false, true)] to_the_right: bool,
        #[values(0, 1)] too_much: usize,
        #[values(false, true)] latched: bool,
    ) {
        let (mut io, index) = new_plain_tree(comp);
        let io = &mut io;
        let mut n = 0;
        while leaf_pages(io, &index).len() < 4 {
            tree_insert(io, &index, n, Some(&val(n, 300))).unwrap();
            n += 1;
        }
        let keys_of = |io: &mut MemBtr, page_no: u32| {
            let p = block(io.page(SPACE, page_no)).unwrap();
            let recs = page_get_user_recs(p).unwrap();
            let keys = recs.iter().map(|&r| kv_rec_key(p, &index, r));
            let keys = keys.collect::<Vec<u32>>();
            block(io.commit()).unwrap();
            keys
        };
        let leaves = leaf_pages(io, &index);
        let (page, sibling) = match to_the_right {
            true => (leaves[0], leaves[1]),
            false => (leaves[2], leaves[1]),
        };
        // Three rows are left on the page. The sibling gets some room.
        let keys = keys_of(io, page);
        for &k in &keys[3..] {
            delete_only(io, &index, k);
        }
        for k in keys_of(io, sibling).into_iter().skip(3).take(20) {
            delete_only(io, &index, k);
        }
        // Without the second row, the page gets the size that is wanted.
        let m = block(io.page(SPACE, sibling)).unwrap();
        let room = page_get_max_insert_size_after_reorganize(m, 2)
            - crate::innodb::innodb0types::UNIV_PAGE_SIZE / 8;
        block(io.commit()).unwrap();
        let mut cur = BtrCur::for_index(&index);
        assert!(position(io, &index, keys[1], BTR_SEARCH_LEAF, &mut cur));
        let p = block(io.page(SPACE, page)).unwrap();
        let offsets =
            page_rec_get_offsets(p, cur.rec, &index, usize::MAX).unwrap();
        let size = page_get_data_size(p) - offsets.size();
        block(io.commit()).unwrap();
        delete_only(io, &index, keys[2]);
        let long = val(keys[2], 300 + room + too_much - size);
        assert!((1000..7000).contains(&long.len()), "{}", long.len());
        tree_insert(io, &index, keys[2], Some(&long)).unwrap();
        assert_eq!(leaf_pages(io, &index), leaves);
        block(io.commit()).unwrap();

        assert!(position(io, &index, keys[1], BTR_MODIFY_LEAF, &mut cur));
        if latched {
            let id = PageId { space_id: SPACE, page_no: sibling };
            block(io.latch_page(id, PageLatch::S)).unwrap();
        }
        let r = block(waiting(io, |io| {
            btr_cur_optimistic_delete(io, &mut cur, &index)
        }));
        block(io.commit()).unwrap();
        // It may have latched the sibling already.
        assert_eq!(r.unwrap(), too_much > 0);
        if too_much == 0 {
            assert_eq!(keys_of(io, page), keys[..3]);
            delete_pessimistic(io, &index, keys[1]);
        }
        let merged = leaf_pages(io, &index).len() < leaves.len();
        assert_eq!(merged, too_much == 0);
        validate(io, &index);
    }

    /// A page that isn't the left sibling says nothing about a merge. With a
    /// wrong link, the merge finds the sibling through the father.
    #[rstest]
    #[case::sound(None, true)]
    #[case::not_an_index(Some((24, &[0, 0][..])), false)]
    #[case::other_index(Some((66, &[9; 8][..])), false)]
    #[case::not_a_leaf(Some((64, &[0, 1][..])), false)]
    #[case::link(None, false)]
    fn only_the_sibling_tells_that_a_merge_is_futile(
        #[values(false, true)] comp: bool,
        #[case] damage: Option<(usize, &[u8])>,
        #[case] futile: bool,
    ) {
        let (mut io, index) = new_plain_tree(comp);
        let io = &mut io;
        let mut n = 0;
        while leaf_pages(io, &index).len() < 5 {
            tree_insert(io, &index, n, Some(&val(n, 300))).unwrap();
            n += 1;
        }
        let leaves = leaf_pages(io, &index);
        let mut keys = [vec![], vec![]];
        for (keys, &no) in keys.iter_mut().zip(&leaves[1..]) {
            let p = block(io.page(SPACE, no)).unwrap();
            let recs = page_get_user_recs(p).unwrap();
            keys.extend(recs.iter().map(|&r| kv_rec_key(p, &index, r)));
            block(io.commit()).unwrap();
        }
        let [left, page] = keys;
        for &k in &page[20..] {
            delete_only(io, &index, k);
        }
        let wrong_link = !futile && damage.is_none();
        if wrong_link {
            // The sibling has room, but the link names a full page, which is
            // the one on the right.
            for &k in &left[3..] {
                delete_only(io, &index, k);
            }
            let mut p = block(io.page_mut(SPACE, leaves[2])).unwrap();
            btr_page_set_prev(&mut p, leaves[3]);
        }
        let mut sound = vec![];
        if let Some((at, bytes)) = damage {
            let p = block(io.page(SPACE, leaves[1])).unwrap();
            sound = p[at..at + bytes.len()].to_vec();
            let mut p = block(io.page_mut(SPACE, leaves[1])).unwrap();
            p.write_bytes(at, bytes);
        }
        block(io.commit()).unwrap();

        assert_eq!(delete_optimistic(io, &index, page[1]), futile);
        if let Some((at, _)) = damage {
            let mut p = block(io.page_mut(SPACE, leaves[1])).unwrap();
            p.write_bytes(at, &sound);
            block(io.commit()).unwrap();
        }
        if !futile {
            delete_pessimistic(io, &index, page[1]);
        }
        let n = leaves.len() - usize::from(wrong_link);
        assert_eq!(leaf_pages(io, &index).len(), n);
        block(io.commit()).unwrap();
        validate(io, &index);
    }

    /// The same for a sibling that seems to have the other row format.
    #[rstest]
    fn a_sibling_of_the_other_format_tells_nothing(
        #[values(false, true)] comp: bool,
    ) {
        let (mut io, index) = new_plain_tree(comp);
        let io = &mut io;
        let mut n = 0;
        while leaf_pages(io, &index).len() < 4 {
            tree_insert(io, &index, n, Some(&val(n, 300))).unwrap();
            n += 1;
        }
        let leaves = leaf_pages(io, &index);
        let p = block(io.page(SPACE, leaves[2])).unwrap();
        let recs = page_get_user_recs(p).unwrap();
        let keys = recs.iter().map(|&r| kv_rec_key(p, &index, r));
        let keys = keys.collect::<Vec<u32>>();
        block(io.commit()).unwrap();
        for &k in &keys[20..] {
            delete_only(io, &index, k);
        }
        // The highest bit of the number of records on the heap.
        let mut p = block(io.page_mut(SPACE, leaves[1])).unwrap();
        let byte = p.bytes()[42] ^ 0x80;
        p.write_bytes(42, &[byte]);
        block(io.commit()).unwrap();
        assert!(!delete_optimistic(io, &index, keys[1]));
    }

    /// Updates in place (same size), by delete and insert on the page,
    /// and with a page split (the record grows beyond the free space).
    #[rstest]
    fn updates(#[values(false, true)] comp: bool) {
        let (mut io, index) = new_tree(comp);
        for k in 0..1000 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        let clock = |io: &mut MemBtr, k: u32| {
            let mut cur = BtrCur::for_index(&index);
            assert!(position(io, &index, k, BTR_SEARCH_LEAF, &mut cur));
            block(io.commit()).unwrap();
            (cur.page, io.modify_clock(cur.page))
        };
        // Same size: in place, the modify clock does not move.
        let (page, c0) = clock(&mut io, 500);
        tree_update(&mut io, &index, 500, Some(&[7u8; 100])).unwrap();
        assert_eq!(clock(&mut io, 500), (page, c0));
        // Smaller and larger values: delete + insert.
        tree_update(&mut io, &index, 501, Some(&[8u8; 10])).unwrap();
        tree_update(&mut io, &index, 502, Some(&[9u8; 150])).unwrap();
        // SQL NULL, and back.
        tree_update(&mut io, &index, 503, None).unwrap();
        tree_update(&mut io, &index, 504, Some(&[])).unwrap();
        // Grow many records on one page until it must split.
        for k in 600..640 {
            tree_update(&mut io, &index, k, Some(&[k as u8; 390])).unwrap();
        }
        validate(&mut io, &index);
        let got = scan(&mut io, &index);
        assert_eq!(got.len(), 1000);
        let m: BTreeMap<u32, Option<Vec<u8>>> = got.into_iter().collect();
        assert_eq!(m[&500], Some(vec![7u8; 100]));
        assert_eq!(m[&501], Some(vec![8u8; 10]));
        assert_eq!(m[&502], Some(vec![9u8; 150]));
        assert_eq!(m[&503], None);
        assert_eq!(m[&504], Some(vec![]));
        assert_eq!(m[&620], Some(vec![620u32 as u8; 390]));
        // Shrink them all again: pages merge.
        for k in 0..1000 {
            tree_update(&mut io, &index, k, Some(&[1])).unwrap();
        }
        validate(&mut io, &index);
        assert!(
            scan(&mut io, &index)
                .iter()
                .all(|(_, v)| v.as_deref() == Some(&[1u8][..]))
        );
    }

    /// Delete marking sets the flag and (without `BTR_KEEP_SYS_FLAG`)
    /// the transaction id of a clustered index record.
    #[rstest]
    fn delete_mark(#[values(false, true)] comp: bool) {
        use std::sync::Arc;

        use crate::{
            data::data0types::{
                DATA_NOT_NULL, DATA_ROLL_PTR, DATA_SYS, DATA_TRX_ID,
            },
            innodb::innodb0types::TrxId,
            lock::{
                lock0lock::LockSys,
                lock0trx::{IsolationLevel, LockTrx, TrxHandle},
                lock0types::LockMode,
            },
            rem::{
                rem0rec::rec_get_deleted_flag,
                rem0types::{DICT_CLUSTERED, DICT_UNIQUE, FieldDef},
            },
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
        // A clustered index with system columns: k, DB_TRX_ID, DB_ROLL_PTR.
        let (mut io, base) = new_tree(comp);
        let mut index = IndexDef::new(
            base.id,
            base.space,
            base.page,
            comp,
            DICT_CLUSTERED | DICT_UNIQUE | format_bits(comp),
            1,
            vec![
                base.fields[0].clone(),
                FieldDef::new(
                    DATA_SYS as u16,
                    (DATA_TRX_ID | DATA_NOT_NULL) as u32,
                    6,
                    comp,
                ),
                FieldDef::new(
                    DATA_SYS as u16,
                    (DATA_ROLL_PTR | DATA_NOT_NULL) as u32,
                    7,
                    comp,
                ),
            ],
        );
        index.table_id = 3;
        let entry = |k: u32| {
            let mut t = crate::data::data0types::DTuple::new(3);
            let data = [k.to_be_bytes().to_vec(), vec![0; 6], vec![0; 7]];
            for (i, d) in data.into_iter().enumerate() {
                t.fields[i] =
                    crate::data::data0types::DFieldBuilder::default()
                        .len(d.len())
                        .data(d)
                        .dtype(index.fields[i].dtype())
                        .build()
                        .unwrap();
            }
            t
        };
        for k in 0..10 {
            let mut e = entry(k);
            let mut cur = BtrCur::for_index(&index);
            block(btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &e,
                PAGE_CUR_LE,
                BTR_MODIFY_LEAF,
                &mut cur,
            ))
            .unwrap();
            block(waiting(&mut io, |io| {
                btr_cur_optimistic_insert(
                    io, NO_LOG, &mut cur, &index, &mut e, 0, &mut None,
                    &mut None,
                )
            }))
            .unwrap();
            block(io.commit()).unwrap();
        }
        let sys = LockSys::with_lock_wait_timeout(None);
        let t1: TrxHandle = Arc::new(T(TrxId(0x0012_3456_789a)));
        let t2: TrxHandle = Arc::new(T(TrxId(77)));
        for t in [&t1, &t2] {
            assert!(
                sys.lock_table(0, t, index.table_id, LockMode::IX)
                    .unwrap()
                    .is_granted()
            );
        }
        let mark = |io: &mut MemBtr, t: &TrxHandle, k: u32, flags: usize| {
            let mut thr =
                LockOnlyTrx { lock_sys: sys.clone(), trx: t.clone() };
            let mut cur = BtrCur::for_index(&index);
            block(btr_cur_search_to_nth_level(
                io,
                &index,
                0,
                &entry(k),
                PAGE_CUR_LE,
                BTR_MODIFY_LEAF,
                &mut cur,
            ))
            .unwrap();
            let r = block(waiting(io, |io| {
                btr_cur_del_mark_set_clust_rec(
                    io,
                    flags,
                    &cur,
                    &index,
                    true,
                    &mut Some(&mut thr as &mut dyn BtrTrx<_>),
                )
            }));
            let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
            block(io.commit()).unwrap();
            r.map(|()| (p, cur.rec))
        };
        let (p, rec) = mark(&mut io, &t1, 4, BTR_NO_UNDO_LOG_FLAG).unwrap();
        assert!(rec_get_deleted_flag(&p, rec, comp));
        let offsets = rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
        assert_eq!(
            rec_get_nth_field(&p, rec, &offsets, 1).unwrap(),
            &[0, 0x12, 0x34, 0x56, 0x78, 0x9a]
        );
        // A modification relies on the implicit lock of the record's
        // DB_TRX_ID and creates no lock; an explicit lock of another
        // transaction makes it wait.
        {
            let mut cur = BtrCur::for_index(&index);
            block(btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &entry(6),
                PAGE_CUR_LE,
                BTR_SEARCH_LEAF,
                &mut cur,
            ))
            .unwrap();
            let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
            let pref = crate::lock::lock0types::PageRef::new(
                cur.page,
                crate::page::page0page::page_dir_get_n_heap(&p),
            );
            let lidx = crate::lock::lock0types::LockIndex {
                table_id: index.table_id,
                index_id: index.id,
            };
            assert!(
                sys.rec_lock(
                    false,
                    LockMode::S.bits(),
                    pref,
                    page_rec_get_heap_no(&p, cur.rec),
                    lidx,
                    &t1
                )
                .unwrap()
                .is_granted()
            );
            block(io.commit()).unwrap();
        }
        assert_eq!(
            mark(&mut io, &t2, 6, BTR_NO_UNDO_LOG_FLAG).err(),
            Some(DbErr::LockWait)
        );
        // With BTR_KEEP_SYS_FLAG the system columns stay.
        let (p, rec) =
            mark(&mut io, &t2, 5, BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG)
                .unwrap();
        let offsets = rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
        assert!(rec_get_deleted_flag(&p, rec, comp));
        assert_eq!(rec_get_nth_field(&p, rec, &offsets, 1).unwrap(), &[0; 6]);
    }

    /// Merges and discards move record locks to the page that keeps the
    /// records, and leave no locks on freed pages.
    #[rstest]
    fn merges_keep_record_locks(#[values(0, 1, 2)] format: u32) {
        use std::sync::Arc;

        use crate::{
            innodb::innodb0types::TrxId,
            lock::{
                lock0lock::LockSys,
                lock0trx::{IsolationLevel, LockTrx, TrxHandle},
                lock0types::{LOCK_REC_NOT_GAP, LockIndex, LockMode, PageRef},
            },
            page::page0page::{page_dir_get_n_heap, page_heap_nos},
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
        let (mut io, index) = match format {
            2 => new_prefix_tree(false, 64),
            _ => new_tree(format == 1),
        };
        let sys = LockSys::with_lock_wait_timeout(None);
        io.set_lock_sys(Some(sys.clone()));
        let trx: TrxHandle = Arc::new(T(TrxId(5)));
        let lidx = LockIndex { table_id: index.table_id, index_id: index.id };
        for k in 0..2000u32 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        let keep: Vec<u32> = (0..2000).filter(|k| k % 97 == 0).collect();
        for &k in &keep {
            let mut cur = BtrCur::for_index(&index);
            assert!(position(&mut io, &index, k, BTR_SEARCH_LEAF, &mut cur));
            let p = block(io.page(SPACE, cur.page.page_no)).unwrap().to_vec();
            let pref = PageRef::new(cur.page, page_dir_get_n_heap(&p));
            assert!(
                sys.rec_lock(
                    false,
                    LockMode::X.bits() | LOCK_REC_NOT_GAP,
                    pref,
                    page_rec_get_heap_no(&p, cur.rec),
                    lidx,
                    &trx
                )
                .unwrap()
                .is_granted()
            );
            block(io.commit()).unwrap();
        }
        for k in (0..2000u32).filter(|k| k % 97 != 0) {
            assert!(tree_delete(&mut io, &index, k).unwrap());
        }
        validate(&mut io, &index);
        sys.validate().unwrap();
        for &k in &keep {
            let mut cur = BtrCur::for_index(&index);
            assert!(position(&mut io, &index, k, BTR_SEARCH_LEAF, &mut cur));
            let heap_no = page_rec_get_heap_no(
                block(io.page(SPACE, cur.page.page_no)).unwrap(),
                cur.rec,
            );
            block(io.commit()).unwrap();
            let locks = sys.rec_locks(cur.page);
            assert!(
                locks.iter().any(|l| l.type_mode & LOCK_REC_NOT_GAP != 0
                    && l.heap_nos.contains(&heap_no)),
                "key {k} lost its lock"
            );
        }
        let live = leaf_pages(&mut io, &index);
        for page_no in 0..64u32 {
            let page = PageId { space_id: SPACE, page_no };
            let locks = sys.rec_locks(page);
            if live.contains(&page_no) {
                let heaps =
                    page_heap_nos(block(io.page(SPACE, page_no)).unwrap())
                        .unwrap();
                for l in locks {
                    assert!(
                        l.heap_nos.iter().all(|h| heaps.contains(h)),
                        "page {page_no}: {l:?}"
                    );
                }
            } else {
                assert!(
                    locks.is_empty(),
                    "locks left on freed page {page_no}: {locks:?}"
                );
            }
        }
    }

    /// A three-level tree whose middle level shrinks to one page and
    /// whose leaves then shrink to one page: the leaf is lifted into its
    /// father while the root stays two levels up.
    #[test]
    fn lift_page_up_below_root() {
        let (mut io, mut index) = new_tree(true);
        // A non-unique index on both fields has node pointers as big as
        // its records, so a few thousand keys give a three-level tree.
        index.n_uniq = 2;
        index.type_ = format_bits(index.comp);
        let n = 3000u32;
        for k in 0..n {
            tree_insert(&mut io, &index, k, Some(&val(k, 390))).unwrap();
        }
        assert!(height(&mut io, &index) >= 3, "{}", height(&mut io, &index));
        for k in 0..n - 3 {
            assert!(tree_delete(&mut io, &index, k).unwrap());
            if k % 100 == 0 {
                validate(&mut io, &index);
            }
        }
        validate(&mut io, &index);
        let got: Vec<u32> =
            scan(&mut io, &index).into_iter().map(|(k, _)| k).collect();
        assert_eq!(got, vec![n - 3, n - 2, n - 1]);
    }

    /// Moves the root's records to a new page below it, as a split of the
    /// root begins (`btr_root_raise_and_insert`).
    fn raise_root(io: &mut MemBtr, index: &IndexDef) {
        block(io.lock_index(index, true)).unwrap();
        let root = block(btr_root_block_get(io, index)).unwrap();
        let copy = block(io.page(SPACE, root.page_no)).unwrap().to_vec();
        let level = page_get_level(&copy);
        let new = alloc_page(io, index, Direction::FspNoDir, level)
            .unwrap()
            .unwrap();
        btr_page_create(io, new, index, level).unwrap();
        let mut p = frame_mut(io, new).unwrap();
        btr_page_set_prev(&mut p, FILL_NULL);
        btr_page_set_next(&mut p, FILL_NULL);
        let inf = page_get_infimum_rec(&copy);
        p.redo_zip(|p, z, r| {
            page_copy_rec_list_end(p, z, &copy, inf, index, r)
        })
        .unwrap()
        .unwrap();
        let p = block(io.page(SPACE, new.page_no)).unwrap();
        let first = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
        let mut ptr =
            dict_index_build_node_ptr(index, p, first, new.page_no, level)
                .unwrap();
        ptr.info_bits |= REC_INFO_MIN_REC_FLAG as usize;
        btr_page_empty(io, root, index, level + 1).unwrap();
        let mut p = frame_mut(io, root).unwrap();
        p.redo_zip(|p, z, r| {
            let mut inf = page_get_infimum_rec(p);
            page_cur_tuple_insert(p, z, &mut inf, index, &ptr, 0, r)
        })
        .unwrap()
        .unwrap();
        block(io.commit()).unwrap();
    }

    /// The only leaf of a tree with three levels, below the only page of the
    /// level above it, is lifted. The leaf that is left must belong to the
    /// segment of the leaves, or it can't be freed later.
    #[test]
    fn the_only_leaf_of_a_high_tree_is_lifted() {
        let (mut io, index) = new_tree(true);
        for k in 0..10 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        raise_root(&mut io, &index);
        raise_root(&mut io, &index);
        validate(&mut io, &index);
        assert_eq!(height(&mut io, &index), 3);
        let rows = scan(&mut io, &index);

        let mut cur = BtrCur::for_index(&index);
        assert!(position(&mut io, &index, 5, BTR_MODIFY_TREE, &mut cur));
        assert!(btr_compress(&mut io, &mut cur, &index).unwrap());
        block(io.commit()).unwrap();
        validate(&mut io, &index);
        assert_eq!(height(&mut io, &index), 2);
        assert_eq!(scan(&mut io, &index), rows);

        for k in 10..400 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        for k in 0..400 {
            assert!(tree_delete(&mut io, &index, k).unwrap());
        }
        validate(&mut io, &index);
        assert_eq!(height(&mut io, &index), 1);
        fsp_validate(&mut io, SPACE).unwrap();
    }

    /// The segments that the root of `index` names.
    fn segs_on_root(io: &mut MemBtr, index: &IndexDef) -> [InodeRef; 2] {
        [PAGE_BTR_SEG_LEAF, PAGE_BTR_SEG_TOP].map(|off| {
            let h =
                FsegHeaderRef { page_no: index.page, off: PAGE_HEADER + off };
            fseg_inode_get(io, index.space, h).unwrap()
        })
    }

    /// Allocating a page doesn't latch the root: it takes the segments from
    /// memory. The latch of the space comes first, then the inodes and at
    /// last the new page. Without a search before, it reads the root once.
    #[rstest]
    fn allocating_a_page_leaves_the_root_alone(
        #[values(false, true)] comp: bool,
        #[values(0, 1)] level: usize,
    ) {
        let (mut io, index) = new_tree(comp);
        let root = index.root_page_id();
        assert_eq!(index.segs.get(), None);
        tree_insert(&mut io, &index, 1, None).unwrap();
        let on_root = segs_on_root(&mut io, &index);
        let segs = index.segs.get().unwrap();
        assert_eq!([segs.leaf, segs.top], on_root);
        let used = |io: &mut MemBtr| {
            on_root.map(|i| fseg_n_reserved_pages_low(io, SPACE, i).unwrap().1)
        };

        // A copy doesn't take the segments along.
        let unknown = index.clone();
        for (index, reads_root) in
            [(&index, false), (&unknown, true), (&unknown, false)]
        {
            let mut want = used(&mut io);
            want[level] += 1;
            block(io.commit()).unwrap();
            block(io.lock_index(index, true)).unwrap();
            io.latched.clear();
            let dir = Direction::FspNoDir;
            let new = alloc_page(&mut io, index, dir, level).unwrap().unwrap();
            let mut order = std::mem::take(&mut io.latched);
            block(io.commit()).unwrap();
            if reads_root {
                assert_eq!(order.remove(0), root);
            }
            let inodes = on_root[level].page_no;
            let want_order = [0, inodes, new.page_no]
                .map(|page_no| PageId { space_id: SPACE, page_no });
            assert_eq!(order, want_order);
            assert_eq!(used(&mut io), want);
        }
    }

    /// The used pages in the extents that the segments share.
    fn frag_n_used(io: &mut MemBtr) -> u32 {
        let page = block(io.page(SPACE, 0)).unwrap();
        FspHeader::new_checked(page).unwrap().frag_n_used()
    }

    /// The process dies after each step of `btr_free_but_not_root`, and the
    /// tree is freed again from the start (trees H8, J7).
    #[test]
    fn a_tree_is_freed_in_two_attempts() {
        let mut done = 0;
        for n_steps in 0.. {
            let (mut io, index) = new_tree_sized(true, 256);
            for k in 0..450 {
                tree_insert(&mut io, &index, k, Some(&val(k, 1500))).unwrap();
            }
            let root = index.page;
            let [leaf, top] =
                [PAGE_BTR_SEG_LEAF, PAGE_BTR_SEG_TOP].map(|off| {
                    FsegHeaderRef { page_no: root, off: PAGE_HEADER + off }
                });
            done = 0;
            for _ in 0..n_steps {
                let r = match done {
                    0 => fseg_free_step(&mut io, SPACE, leaf),
                    1 => fseg_free_step_not_header(&mut io, SPACE, top),
                    _ => break,
                };
                done += usize::from(r.unwrap());
                block(io.commit()).unwrap();
            }
            block(btr_free_but_not_root(&mut io, SPACE, root)).unwrap();
            block(waiting(&mut io, |io| btr_free_root(io, SPACE, root)))
                .unwrap();
            block(io.commit()).unwrap();
            fsp_validate(&mut io, SPACE).unwrap();
            // Page 0 and the bitmap page.
            assert_eq!(frag_n_used(&mut io), 2, "after {n_steps} steps");
            block(io.commit()).unwrap();
            if done == 2 {
                break;
            }
        }
        assert_eq!(done, 2);
    }

    /// The first try to free a tree ends before it frees the root. Meanwhile
    /// others make segments. The second try leaves those alone, also if the
    /// first one was that of an older version, which has freed the inode of the
    /// leaf segment (trees H8).
    #[rstest]
    fn a_tree_freed_again_spares_new_segments(
        #[values(0, 450)] n_rows: u32,
        #[values(false, true)] older: bool,
    ) {
        let (mut io, index) = new_tree_sized(true, 256);
        for k in 0..n_rows {
            tree_insert(&mut io, &index, k, Some(&val(k, 1500))).unwrap();
        }
        block(btr_free_but_not_root(&mut io, SPACE, index.page)).unwrap();
        let off = PAGE_HEADER + PAGE_BTR_SEG_LEAF;
        let leaf = FsegHeaderRef { page_no: index.page, off };
        assert!(fseg_id(&mut io, SPACE, leaf).unwrap().is_some());
        if older {
            assert!(fseg_free_step(&mut io, SPACE, leaf).unwrap());
        }
        block(io.commit()).unwrap();
        let mut new = Vec::new();
        for _ in 0..3 {
            let page = fseg_create(&mut io, SPACE, 0, PAGE_DATA);
            new.push(page.unwrap().unwrap());
            block(io.commit()).unwrap();
        }
        block(btr_free_but_not_root(&mut io, SPACE, index.page)).unwrap();
        block(waiting(&mut io, |io| btr_free_root(io, SPACE, index.page)))
            .unwrap();
        block(io.commit()).unwrap();
        fsp_validate(&mut io, SPACE).unwrap();
        for page_no in new {
            let hdr = FsegHeaderRef { page_no, off: PAGE_DATA };
            let inode = fseg_inode_get(&mut io, SPACE, hdr).unwrap();
            let n = fseg_n_reserved_pages_low(&mut io, SPACE, inode);
            assert_eq!(n.unwrap(), (1, 1), "the segment of page {page_no}");
        }
        // Page 0, the bitmap page, the inodes and the new segments.
        assert_eq!(frag_n_used(&mut io), 6);
        block(io.commit()).unwrap();
    }

    /// The tablespace has room for the first segment of a tree, but not for
    /// the second. Then nothing stays (trees H9).
    #[test]
    fn a_tree_gets_only_one_segment() {
        let mut n_created = [0; 2];
        for max in 4..16 {
            let mut io = MemBtr::new();
            io.spaces.create_space(SPACE, 4);
            io.spaces.set_max_size(SPACE, Some(max));
            fsp_header_init(&mut io, SPACE, 4, 0).unwrap();
            block(io.commit()).unwrap();
            let before = frag_n_used(&mut io);
            let root = block(waiting(&mut io, |io| {
                btr_create(io, DICT_CLUSTERED, SPACE, 7, true)
            }));
            let created = root.unwrap().is_some();
            block(io.commit()).unwrap();
            fsp_validate(&mut io, SPACE).unwrap();
            n_created[usize::from(created)] += 1;
            if !created {
                assert_eq!(frag_n_used(&mut io), before, "{max} pages");
            }
        }
        assert!(n_created.iter().all(|&n| n > 0), "{n_created:?}");
    }

    /// A tree is freed, and a new one gets the same root page and index id,
    /// but other inodes. Its `IndexDef` is made from that of the old tree,
    /// and must not have the old segments.
    #[rstest]
    fn a_new_tree_on_the_same_root_has_its_own_segments(
        #[values(false, true)] comp: bool,
    ) {
        let (mut io, old) = new_tree(comp);
        for k in 0..300 {
            tree_insert(&mut io, &old, k, Some(&val(k, 200))).unwrap();
        }
        let old_segs = old.segs.get().unwrap();
        // A page for the header of another segment, which takes the first
        // inode that the old tree gives back.
        let other =
            fseg_create(&mut io, SPACE, 0, PAGE_DATA).unwrap().unwrap();
        block(io.commit()).unwrap();
        block(btr_free_but_not_root(&mut io, SPACE, old.page)).unwrap();
        block(waiting(&mut io, |io| btr_free_root(io, SPACE, old.page)))
            .unwrap();
        block(io.commit()).unwrap();
        fseg_create(&mut io, SPACE, other, PAGE_DATA + 100).unwrap().unwrap();
        block(io.commit()).unwrap();
        let root = block(waiting(&mut io, |io| {
            btr_create(io, old.type_, SPACE, old.id, comp)
        }))
        .unwrap()
        .unwrap();
        block(io.commit()).unwrap();
        assert_eq!(root, old.page);

        let index = old.clone();
        for k in 0..2000 {
            tree_insert(&mut io, &index, k, Some(&val(k, 200))).unwrap();
        }
        assert_ne!(index.segs.get(), Some(old_segs));
        validate(&mut io, &index);
    }

    /// Splits in the prefix format: rising, falling and mixed keys, up to
    /// three levels. Every page but the last of its level has the high key
    /// that the validation expects, and so has the low key, in the truncated
    /// format.
    #[rstest]
    fn splits_set_limits(
        #[values(false, true)] long_keys: bool,
        #[values(false, true)] truncated: bool,
        #[values(0, 1, 2)] order: u32,
        #[values(20, 1500, 3500)] max_len: u32,
    ) {
        let n = if max_len == 20 { 6000 } else { 2500 };
        let (mut io, index) = new_prefix_tree_of(long_keys, truncated, 8192);
        for i in 0..n {
            let k: u32 = match order {
                0 => i,
                1 => n - 1 - i,
                _ => i * 677 % n,
            };
            let len = k.wrapping_mul(2_654_435_761) % max_len;
            tree_insert(&mut io, &index, k, Some(&val(k, len as usize)))
                .unwrap();
            if i % 200 == 0 {
                validate(&mut io, &index);
            }
        }
        validate(&mut io, &index);
        // Falling keys leave short first keys on the leaves, so that with
        // short values the root has room for all of them.
        let three_levels = long_keys && (order, max_len) != (1, 20);
        let levels = if three_levels { 3 } else { 2 };
        // The low keys take room from the node pointers.
        let more = truncated && long_keys && max_len == 20 && order != 2;
        assert_eq!(height(&mut io, &index), levels + usize::from(more));
        let keys: Vec<u32> =
            scan(&mut io, &index).into_iter().map(|r| r.0).collect();
        assert!(keys.into_iter().eq(0..n));
    }

    /// Rows of 4,000 and 6,500 bytes with the longest keys. A leaf with two
    /// rows of 4,000 bytes gets one of 6,500 between them, and has no room for
    /// both limits then. It leaves out the low key, and the tree stays right.
    /// A leaf with one row of 4,000 bytes and both limits is split for it.
    #[test]
    fn the_longest_limits_and_rows_fit() {
        let (mut io, index) = new_prefix_tree_of(true, true, 4096);
        let key_len = PREFIX_MAX_NODE_PTR_SIZE - 4 - 7;
        let n = 400u32;
        let mut n_cut = 0;
        for i in 0..n {
            let k = i * 163 % n;
            // The keys of 4,000 bytes come first, the others between them.
            let (k, size) = match i < n / 2 {
                true => (k / 2 * 4 + k % 2 * 2, 4000),
                false => (k * 2 + 1, PREFIX_MAX_REC_SIZE),
            };
            let mut t = kv_tuple(&index, k, Some(&[]));
            t.fields[0].data.resize(key_len, 0);
            t.fields[0].len = key_len;
            let size_of =
                |t: &DTuple| rec_get_converted_size(&index, t, 0).unwrap();
            let mut len = size - size_of(&t) - 2;
            loop {
                t.fields[3].data = vec![0; len];
                t.fields[3].len = len;
                match size - size_of(&t) {
                    0 => break,
                    more => len += more,
                }
            }
            let big = tree_insert_entry(&mut io, &index, &mut t).unwrap();
            assert!(big.is_none());
            validate(&mut io, &index);
            // All keys begin with the same bytes. If other pages leave some
            // out, so do pages without room for the low key.
            let (mut some, mut all_cut) = (false, true);
            for page in leaf_pages(&mut io, &index) {
                let p = block(io.page(SPACE, page)).unwrap();
                let left_out = page_get_n_left_out(p) > 0;
                some |= left_out;
                if page_get_low_key(p).cut {
                    n_cut += 1;
                    all_cut &= left_out || page_get_high_key(p).is_none();
                }
            }
            block(io.commit()).unwrap();
            assert!(all_cut || !some);
        }
        assert!(n_cut > 0);
    }

    /// Updates that split a leaf in the prefix format. The split gives the
    /// index latch back before the update is done. Each leaf gets about one
    /// update, at a different place, so that none becomes empty enough for a
    /// merge.
    #[test]
    fn updates_split_pages_with_high_keys() {
        let (mut io, index) = new_prefix_tree(false, 4096);
        let n = 12_000;
        for k in 0..n {
            tree_insert(&mut io, &index, k, Some(&val(k, 200))).unwrap();
        }
        let before = leaf_pages(&mut io, &index).len();
        let changed = |k: u32| k % 67 == 5;
        for k in (0..n).filter(|&k| changed(k)) {
            tree_update(&mut io, &index, k, Some(&val(k, 6400))).unwrap();
        }
        validate(&mut io, &index);
        assert!(leaf_pages(&mut io, &index).len() > before + 100);
        for (k, v) in scan(&mut io, &index) {
            let len = if changed(k) { 6400 } else { 200 };
            assert_eq!(v, Some(val(k, len)), "{k}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// Random inserts keep the tree valid and equal to a model.
        #[test]
        fn random_inserts_keep_tree_valid(
            comp in any::<bool>(),
            format in 0usize..4,
            ops in proptest::collection::vec((0u32..100_000, 0usize..400), 1..1500),
        ) {
            // The key of the index is its own normalised form.
            let format = match format {
                0 => 0,
                2 if comp => DICT_NORMALIZED | DICT_PREFIX_PAGES,
                3 if comp => {
                    DICT_NORMALIZED | DICT_PREFIX_PAGES | DICT_TRUNCATED_PAGES
                }
                _ => DICT_NORMALIZED,
            };
            let (mut io, index) = new_tree_of(comp, 64, format);
            let mut model = BTreeMap::new();
            for (k, len) in ops {
                if model.contains_key(&k) {
                    continue;
                }
                tree_insert(&mut io, &index, k, Some(&val(k, len))).unwrap();
                model.insert(k, Some(val(k, len)));
            }
            if let Err(e) = block(btr_validate_index(&mut io, &index)) {
                prop_assert!(false, "{}", e);
            }
            let got = scan(&mut io, &index);
            prop_assert_eq!(got, model.into_iter().collect::<Vec<_>>());
            fsp_validate(&mut io, SPACE).unwrap();
        }
        /// Random inserts, deletes and updates keep the tree valid and
        /// equal to a model.
        #[test]
        fn random_ops_keep_tree_valid(
            comp in any::<bool>(),
            format in 0usize..4,
            ops in proptest::collection::vec((0u8..3, 0u32..3000, 0usize..400), 1..2500),
        ) {
            // The key of the index is its own normalised form.
            let format = match format {
                0 => 0,
                2 if comp => DICT_NORMALIZED | DICT_PREFIX_PAGES,
                3 if comp => {
                    DICT_NORMALIZED | DICT_PREFIX_PAGES | DICT_TRUNCATED_PAGES
                }
                _ => DICT_NORMALIZED,
            };
            let (mut io, index) = new_tree_of(comp, 64, format);
            let mut model = BTreeMap::new();
            for (i, (op, k, len)) in ops.into_iter().enumerate() {
                match (op, model.contains_key(&k)) {
                    (0, false) | (2, false) => {
                        tree_insert(&mut io, &index, k, Some(&val(k, len))).unwrap();
                        model.insert(k, Some(val(k, len)));
                    }
                    (1, present) => {
                        prop_assert_eq!(tree_delete(&mut io, &index, k).unwrap(), present);
                        model.remove(&k);
                    }
                    (_, true) => {
                        tree_update(&mut io, &index, k, Some(&val(k + 1, len))).unwrap();
                        model.insert(k, Some(val(k + 1, len)));
                    }
                    _ => unreachable!(),
                }
                if i % 500 == 0
                    && let Err(e) = block(btr_validate_index(&mut io, &index))
                {
                    prop_assert!(false, "{}", e);
                }
            }
            if let Err(e) = block(btr_validate_index(&mut io, &index)) {
                prop_assert!(false, "{}", e);
            }
            prop_assert_eq!(scan(&mut io, &index), model.into_iter().collect::<Vec<_>>());
            fsp_validate(&mut io, SPACE).unwrap();
        }
    }

    /// The self-check at each commit of a mini-transaction covers the new
    /// format: a tree whose root is created in it, until it splits.
    #[test]
    fn redo_self_check_of_a_page_with_prefixes() {
        let (mut io, index) = new_tree(true);
        let root = PageId { space_id: index.space, page_no: index.page };
        block(io.page_mut(root.space_id, root.page_no)).unwrap().redo(
            |p, r| {
                page_create_prefix_logged(p, r).unwrap();
                page_set_level_logged(p, 0, r);
                page_set_index_id_logged(p, index.id, r);
            },
        );
        block(io.commit()).unwrap();
        let before = redo_verified_pages();
        for i in 0..120u32 {
            let key = i.wrapping_mul(7919) % 1000;
            tree_insert(&mut io, &index, key, Some(&[7; 40])).unwrap();
            let p = io.spaces.frame(root.space_id, root.page_no).unwrap();
            assert!(page_has_prefixes(p) && page_is_leaf(p));
            page_validate(p, &index).unwrap();
            assert_eq!(page_get_n_recs(p), i as usize + 1);
        }
        assert!(redo_verified_pages() >= before + 120);
    }
}
