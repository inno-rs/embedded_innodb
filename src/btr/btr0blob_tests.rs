#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use rstest::rstest;

    #[allow(unused_imports)]
    use crate::tests::test0utils::block;

    use crate::{
        btr::{
            btr0blob::*,
            btr0btr::{btr_get_size, btr_page_get_next},
            btr0btr_tests::tests::{
                SPACE, new_tree_sized, tree_delete, tree_insert, tree_update,
                validate,
            },
            btr0cur::{BtrCur, btr_cur_open_at_index_side},
            btr0io::{BtrIo, MemBtr, PageLatch},
            btr0types::*,
            btr0upd::{Upd, UpdField},
        },
        data::data0types::{DATA_BLOB, DATA_NOT_NULL},
        fil::fil0types::{FIL_PAGE_DATA, FIL_PAGE_TYPE, FILL_NULL},
        fsp::fsp0fsp::fsp_validate,
        fut::fut0fut::FilePages,
        innodb::innodb0types::{DbErr, PageId},
        page::page0page::page_get_user_recs,
        rem::{
            rem0rec::{BTR_EXTERN_FIELD_REF_SIZE, rec_get_offsets},
            rem0types::{FieldDef, IndexDef, REC_MAX_INDEX_COL_LEN},
        },
        tests::{
            test0blob::*,
            test0utils::{kv_rec_key, kv_tuple},
        },
    };

    /// A tree whose second column is a BLOB.
    fn blob_tree(comp: bool, format_zip: bool) -> (MemBtr, IndexDef) {
        // Room for the BLOB pages.
        let (io, mut index) = new_tree_sized(comp, 1024);
        index.fields[3] = FieldDef::new(DATA_BLOB as u16, 0, 0, comp);
        index.format_zip = format_zip;
        (io, index)
    }

    fn val(k: u32, len: usize) -> Vec<u8> {
        (0..len).map(|i| (k as usize * 7 + i / 3) as u8).collect()
    }

    /// (key, full value, local length, extern) of every record, reading
    /// the externally stored parts.
    fn rows(
        io: &mut MemBtr,
        index: &IndexDef,
    ) -> Vec<(u32, Option<Vec<u8>>, usize, bool)> {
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
            let p = block(io.page(SPACE, page.page_no)).unwrap().to_vec();
            for r in page_get_user_recs(&p).unwrap() {
                let offsets =
                    rec_get_offsets(&p, r, index, usize::MAX).unwrap();
                let (_, len) = offsets.nth(3);
                let v = len.map(|_| {
                    block(btr_rec_copy_externally_stored_field(
                        io, index, page, r, &offsets, 3,
                    ))
                    .unwrap()
                });
                out.push((
                    kv_rec_key(&p, index, r),
                    v,
                    len.unwrap_or(0),
                    offsets.nth_extern(3),
                ));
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

    fn leaf_seg_pages(io: &mut MemBtr, index: &IndexDef) -> usize {
        block(btr_get_size(io, index, true)).unwrap()
    }

    #[rstest]
    fn store_and_read(
        #[values(false, true)] comp: bool,
        #[values(false, true)] format_zip: bool,
    ) {
        let (mut io, index) = blob_tree(comp, format_zip);
        let sizes = [10usize, 7000, 8200, 16_000, 20_000, 100_000];
        let local_max = if index.has_prefix_pages() { 6400 } else { 8000 };
        for (k, &len) in sizes.iter().enumerate() {
            tree_insert(&mut io, &index, k as u32, Some(&val(k as u32, len)))
                .unwrap();
        }
        validate(&mut io, &index);
        let got = rows(&mut io, &index);
        let local = if format_zip {
            BTR_EXTERN_FIELD_REF_SIZE
        } else {
            REC_MAX_INDEX_COL_LEN + BTR_EXTERN_FIELD_REF_SIZE
        };
        for (k, &len) in sizes.iter().enumerate() {
            let (key, v, local_len, ext) = &got[k];
            assert_eq!(*key, k as u32);
            assert_eq!(v.as_deref(), Some(&val(k as u32, len)[..]), "key {k}");
            // A record must fit in half a page, or have at most 6,500 bytes.
            let must_ext = len > local_max;
            assert_eq!(*ext, must_ext, "key {k} len {len}");
            if *ext {
                assert_eq!(*local_len, local);
            }
        }
        // 100 000 bytes need ceil(100 000 / (16384 - 38 - 8 - 8)) pages.
        let p = BLOB_PART_MAX_FOR_TEST;
        let blob_pages: usize = sizes
            .iter()
            .filter(|&&l| l > local_max)
            .map(|&l| (l - (local - BTR_EXTERN_FIELD_REF_SIZE)).div_ceil(p))
            .sum();
        // The records fit in the root, which belongs to the non-leaf
        // segment: the leaf segment holds just the BLOB pages.
        assert_eq!(leaf_seg_pages(&mut io, &index), blob_pages);
        fsp_validate(&mut io, SPACE).unwrap();
    }

    const BLOB_PART_MAX_FOR_TEST: usize =
        16384 - FIL_PAGE_DATA - BTR_BLOB_HDR_SIZE - 8;

    /// The BLOB pages are typed `FIL_PAGE_TYPE_BLOB` and chained; the
    /// field reference points to the first one.
    #[test]
    fn blob_page_layout() {
        let (mut io, index) = blob_tree(true, false);
        let v = val(3, 40_000);
        tree_insert(&mut io, &index, 3, Some(&v)).unwrap();
        let root = block(io.page(SPACE, index.page)).unwrap().to_vec();
        let r = page_get_user_recs(&root).unwrap()[0];
        let offsets = rec_get_offsets(&root, r, &index, usize::MAX).unwrap();
        let fref = btr_rec_field_ref_offset(r, &offsets, 3).unwrap();
        let be = |b: &[u8], o: usize| {
            u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
        };
        assert_eq!(be(&root, fref + BTR_EXTERN_SPACE_ID), SPACE);
        assert_eq!(be(&root, fref + BTR_EXTERN_OFFSET), FIL_PAGE_DATA as u32);
        assert_eq!(be(&root, fref + BTR_EXTERN_LEN), 0);
        assert_eq!(
            be(&root, fref + BTR_EXTERN_LEN + 4) as usize,
            40_000 - REC_MAX_INDEX_COL_LEN
        );
        let mut page_no = be(&root, fref + BTR_EXTERN_PAGE_NO);
        let mut total = 0;
        let mut n = 0;
        while page_no != FILL_NULL {
            let p = block(io.page(SPACE, page_no)).unwrap().to_vec();
            assert_eq!(
                u16::from_be_bytes([p[FIL_PAGE_TYPE], p[FIL_PAGE_TYPE + 1]]),
                FIL_PAGE_TYPE_BLOB
            );
            let part = be(&p, FIL_PAGE_DATA + BTR_BLOB_HDR_PART_LEN) as usize;
            let start = REC_MAX_INDEX_COL_LEN + total;
            assert_eq!(
                &p[FIL_PAGE_DATA + BTR_BLOB_HDR_SIZE
                    ..FIL_PAGE_DATA + BTR_BLOB_HDR_SIZE + part],
                &v[start..start + part]
            );
            total += part;
            n += 1;
            page_no = be(&p, FIL_PAGE_DATA + BTR_BLOB_HDR_NEXT_PAGE_NO);
        }
        assert_eq!(total, 40_000 - REC_MAX_INDEX_COL_LEN);
        assert_eq!(n, 3);
        // Prefix reads stop early.
        let data = root[fref + BTR_EXTERN_FIELD_REF_SIZE
            - offsets.nth(3).1.unwrap()
            ..fref + BTR_EXTERN_FIELD_REF_SIZE]
            .to_vec();
        let pre = block(btr_copy_externally_stored_field_prefix(
            &mut io, &index, 20_000, &data,
        ))
        .unwrap();
        assert_eq!(pre, &v[..20_000]);
        let pre = block(btr_copy_externally_stored_field_prefix(
            &mut io, &index, 100, &data,
        ))
        .unwrap();
        assert_eq!(pre, &v[..100]);
        assert_eq!(
            btr_rec_get_externally_stored_len(&root, r, &offsets).unwrap(),
            3
        );
    }

    /// Deleting a record frees its BLOB pages; updates free the old BLOB
    /// (in a rollback-style update without undo) and store the new one.
    #[rstest]
    fn delete_and_update_free_pages(#[values(false, true)] comp: bool) {
        let (mut io, index) = blob_tree(comp, false);
        for k in 0..6 {
            tree_insert(&mut io, &index, k, Some(&val(k, 100))).unwrap();
        }
        let base = leaf_seg_pages(&mut io, &index);
        tree_insert(&mut io, &index, 10, Some(&val(10, 60_000))).unwrap();
        let with_blob = leaf_seg_pages(&mut io, &index);
        assert_eq!(
            with_blob - base,
            (60_000 - REC_MAX_INDEX_COL_LEN).div_ceil(BLOB_PART_MAX_FOR_TEST)
        );
        // Grow a small value into a BLOB, shrink a BLOB to a small value.
        tree_update(&mut io, &index, 3, Some(&val(30, 30_000))).unwrap();
        tree_update(&mut io, &index, 10, Some(&val(11, 50))).unwrap();
        let got = rows(&mut io, &index);
        let m: BTreeMap<u32, Option<Vec<u8>>> =
            got.iter().map(|(k, v, _, _)| (*k, v.clone())).collect();
        assert_eq!(m[&3], Some(val(30, 30_000)));
        assert_eq!(m[&10], Some(val(11, 50)));
        assert_eq!(
            leaf_seg_pages(&mut io, &index) - base,
            (30_000 - REC_MAX_INDEX_COL_LEN).div_ceil(BLOB_PART_MAX_FOR_TEST)
        );
        // BLOB to BLOB.
        tree_update(&mut io, &index, 3, Some(&val(31, 45_000))).unwrap();
        assert_eq!(rows(&mut io, &index)[3].1, Some(val(31, 45_000)));
        assert_eq!(
            leaf_seg_pages(&mut io, &index) - base,
            (45_000 - REC_MAX_INDEX_COL_LEN).div_ceil(BLOB_PART_MAX_FOR_TEST)
        );
        assert!(tree_delete(&mut io, &index, 3).unwrap());
        assert_eq!(leaf_seg_pages(&mut io, &index), base);
        validate(&mut io, &index);
        fsp_validate(&mut io, SPACE).unwrap();
    }

    /// A record that does not own its BLOB (the owner flag is set) does
    /// not free it; a rollback does not free an inherited BLOB.
    #[test]
    fn ownership_flags() {
        let (mut io, index) = blob_tree(true, false);
        tree_insert(&mut io, &index, 1, Some(&val(1, 30_000))).unwrap();
        let root = index.root_page_id();
        block(io.lock_index(&index, true)).unwrap();
        block(io.latch_page(root, PageLatch::X)).unwrap();
        let (r, offsets) = {
            let p = block(io.page(SPACE, root.page_no)).unwrap();
            let r = page_get_user_recs(p).unwrap()[0];
            (r, rec_get_offsets(p, r, &index, usize::MAX).unwrap())
        };
        let fref = btr_rec_field_ref_offset(r, &offsets, 3).unwrap();
        let used = |io: &mut MemBtr| {
            crate::fsp::fsp0fsp::fseg_n_reserved_pages(
                io,
                SPACE,
                crate::fsp::fsp0fsp::FsegHeaderRef {
                    page_no: index.page,
                    off: crate::page::page0page::PAGE_HEADER
                        + crate::page::page0page::PAGE_BTR_SEG_LEAF,
                },
            )
            .unwrap()
            .1
        };
        let before = used(&mut io);
        // Not the owner: nothing is freed.
        btr_cur_mark_extern_inherited_fields(
            &mut block(io.page_mut(SPACE, root.page_no)).unwrap(),
            &index,
            r,
            &offsets,
            None,
        )
        .unwrap();
        block(btr_rec_free_externally_stored_fields(
            &mut io,
            &index,
            root,
            r,
            &offsets,
            RbCtx::None,
        ))
        .unwrap();
        assert_eq!(used(&mut io), before);
        // The owner again, but inherited: a rollback keeps it, purge frees.
        btr_cur_unmark_extern_fields(
            &mut block(io.page_mut(SPACE, root.page_no)).unwrap(),
            &index,
            r,
            &offsets,
        )
        .unwrap();
        block(io.page_mut(SPACE, root.page_no))
            .map(crate::mtr::mtr0mtr::MtrPage::into_raw)
            .unwrap()[fref + BTR_EXTERN_LEN] |= BTR_EXTERN_INHERITED_FLAG;
        block(btr_rec_free_externally_stored_fields(
            &mut io,
            &index,
            root,
            r,
            &offsets,
            RbCtx::Normal,
        ))
        .unwrap();
        assert_eq!(used(&mut io), before);
        block(btr_rec_free_externally_stored_fields(
            &mut io,
            &index,
            root,
            r,
            &offsets,
            RbCtx::None,
        ))
        .unwrap();
        assert_eq!(used(&mut io), before - 2);
        // The reference now points nowhere and has length 0.
        let p = block(io.page(SPACE, root.page_no)).unwrap();
        assert_eq!(
            &p[fref + BTR_EXTERN_PAGE_NO..fref + BTR_EXTERN_PAGE_NO + 4],
            &FILL_NULL.to_be_bytes()
        );
        assert_eq!(
            &p[fref + BTR_EXTERN_LEN + 4..fref + BTR_EXTERN_LEN + 8],
            &[0; 4]
        );
        block(io.commit()).unwrap();
        // An all-zero reference (a BLOB never written) is only expected
        // in recovery.
        block(io.lock_index(&index, true)).unwrap();
        block(io.latch_page(root, PageLatch::X)).unwrap();
        block(io.page_mut(SPACE, root.page_no))
            .map(crate::mtr::mtr0mtr::MtrPage::into_raw)
            .unwrap()[fref..fref + BTR_EXTERN_FIELD_REF_SIZE]
            .fill(0);
        assert_eq!(
            block(btr_rec_free_externally_stored_fields(
                &mut io,
                &index,
                root,
                r,
                &offsets,
                RbCtx::None
            )),
            Err(DbErr::Corruption)
        );
        for ctx in [RbCtx::Recovery, RbCtx::Normal] {
            block(btr_rec_free_externally_stored_fields(
                &mut io, &index, root, r, &offsets, ctx,
            ))
            .unwrap();
        }
        block(io.commit()).unwrap();
    }

    /// `dtuple_convert_big_rec` moves the longest fields out, never the
    /// unique prefix or fixed-length fields, and converting back restores
    /// the tuple.
    #[test]
    fn convert_big_rec() {
        let mut index = crate::tests::test0utils::kv_index(true);
        index.fields[1] = FieldDef::new(DATA_BLOB as u16, 0, 0, true);
        index.format_zip = false;
        index.fields.push(FieldDef::new(DATA_BLOB as u16, 0, 0, true));
        index.fields.push(FieldDef::new(
            crate::data::data0types::DATA_FIXBINARY as u16,
            DATA_NOT_NULL as u32,
            200,
            true,
        ));
        let mut t = kv_tuple(&index, 1, Some(&val(1, 9000)));
        let mut t4 = crate::data::data0types::DTuple::new(4);
        t4.fields[0] = t.fields[0].clone();
        t4.fields[1] = t.fields[1].clone();
        t4.fields[2] = t.fields[1].clone();
        t4.fields[2].data = val(2, 12_000);
        t4.fields[2].len = 12_000;
        t4.fields[2].dtype = index.fields[2].dtype();
        t4.fields[3] = t.fields[1].clone();
        t4.fields[3].data = vec![5; 200];
        t4.fields[3].len = 200;
        t4.fields[3].dtype = index.fields[3].dtype();
        t = t4;
        let orig = t.clone();
        let mut n_ext = 0;
        let big = dtuple_convert_big_rec(&index, &mut t, &mut n_ext)
            .unwrap()
            .unwrap();
        // Both long fields go, the longest first.
        assert_eq!(
            big.fields.iter().map(|f| f.field_no).collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_eq!(n_ext, 2);
        assert!(
            t.fields[1].ext
                && t.fields[2].ext
                && !t.fields[3].ext
                && !t.fields[0].ext
        );
        assert_eq!(
            t.fields[2].len,
            REC_MAX_INDEX_COL_LEN + BTR_EXTERN_FIELD_REF_SIZE
        );
        dtuple_convert_back_big_rec(&mut t, big);
        for i in 0..4 {
            assert_eq!(t.fields[i].data, orig.fields[i].data);
            assert!(!t.fields[i].ext);
        }
        // A secondary index cannot store externally.
        index.type_ = crate::tests::test0utils::format_bits(index.comp);
        let mut n_ext = 0;
        assert!(
            dtuple_convert_big_rec(&index, &mut t, &mut n_ext)
                .unwrap()
                .is_none()
        );
    }

    /// `btr_push_update_extern_fields` flags the fields an update stores
    /// externally and restores their original local part.
    #[test]
    fn push_update_extern_fields() {
        let mut index = crate::tests::test0utils::kv_index(true);
        index.fields[1] = FieldDef::new(DATA_BLOB as u16, 0, 0, true);
        let mut t = kv_tuple(&index, 1, Some(&val(1, 900)));
        let mut new_val = t.fields[1].clone();
        new_val.ext = true;
        let update = Upd {
            info_bits: 0,
            fields: vec![UpdField { field_no: 1, new_val, orig_len: 788 }],
        };
        assert_eq!(btr_push_update_extern_fields(&mut t, &update).unwrap(), 1);
        assert!(t.fields[1].ext);
        assert_eq!(t.fields[1].len, 788);
        assert_eq!(&t.fields[1].data[..768], &val(1, 900)[..768]);
        assert_eq!(&t.fields[1].data[768..], &val(1, 900)[880..]);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        /// Random inserts, updates and deletes of values from a few bytes
        /// to several pages keep the tree valid, every value readable, and
        /// return all BLOB pages when the rows go.
        #[test]
        fn random_blobs(
            comp in any::<bool>(),
            format_zip in any::<bool>(),
            ops in proptest::collection::vec((0u8..3, 0u32..40, prop_oneof![0usize..300, 7000usize..40_000]), 1..120),
        ) {
            let (mut io, index) = blob_tree(comp, format_zip);
            let base = leaf_seg_pages(&mut io, &index);
            let mut model = BTreeMap::new();
            for (op, k, len) in ops {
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
            }
            validate(&mut io, &index);
            let got: Vec<(u32, Option<Vec<u8>>)> = rows(&mut io, &index).into_iter().map(|(k, v, _, _)| (k, v)).collect();
            prop_assert_eq!(got, model.clone().into_iter().collect::<Vec<_>>());
            for k in model.keys() {
                tree_delete(&mut io, &index, *k).unwrap();
            }
            prop_assert_eq!(leaf_seg_pages(&mut io, &index), base);
            fsp_validate(&mut io, SPACE).unwrap();
        }
    }
}
