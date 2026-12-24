//! The search in normalised indexes must find what the field-by-field
//! search finds.

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use crate::{
        data::data0types::{
            DATA_BINARY, DATA_BINARY_TYPE, DATA_INT, DATA_NOT_NULL,
            DATA_VARCHAR, DField, DTuple, DType,
        },
        innodb::innodb0types::{UNIV_PAGE_SIZE, UNIV_SQL_NULL},
        page::{
            page0cur::*,
            page0page::{
                PAGE_LEVEL, page_create, page_get_infimum_rec,
                page_get_user_recs, page_header_set_field, page_validate,
            },
            page0types::NoLog,
            page0zip::{PageZipDes, page_zip_compress, page_zip_decompress},
        },
        rem::{
            rem0cmp::{TupleKey, cmp_rec_rec},
            rem0key::KeyCol,
            rem0rec::{
                REC_INFO_MIN_REC_FLAG, REC_STATUS_NODE_PTR,
                rec_convert_dtuple_to_owned, rec_get_offsets,
                rec_set_deleted_flag,
            },
            rem0types::{
                DICT_CLUSTERED, DICT_NORMALIZED, DICT_UNIQUE, FieldDef,
                IndexDef,
            },
        },
    };

    const MODES: [usize; 4] =
        [PAGE_CUR_L, PAGE_CUR_LE, PAGE_CUR_G, PAGE_CUR_GE];

    /// The encoded key fields of a row.
    type Key = Vec<Vec<u8>>;

    /// A column and its values. The values share prefixes.
    fn column() -> impl Strategy<Value = (FieldDef, BoxedStrategy<Vec<u8>>)> {
        let text = |max| {
            let b = prop::sample::select(&b" \0\x01a\xFF"[..]);
            prop::collection::vec(b, 0..max)
        };
        let long = (text(6), 100usize..400, text(6))
            .prop_map(|(a, n, b)| [a, vec![b'x'; n], b].concat());
        let columns = [
            (
                (DATA_INT, 0, 4),
                (0u32..300).prop_map(|x| x.to_be_bytes().to_vec()).boxed(),
            ),
            (
                (DATA_INT, 0, 8),
                (0u64..300).prop_map(|x| x.to_be_bytes().to_vec()).boxed(),
            ),
            ((DATA_VARCHAR, 0, 40), text(5).boxed()),
            ((DATA_BINARY, 63 << 16, 40), text(5).boxed()),
            ((DATA_VARCHAR, 0, 500), long.boxed()),
        ];
        let n = columns.len();
        (0..n, any::<bool>()).prop_map(move |(i, not_null)| {
            let ((mtype, prtype, len), s) = columns[i].clone();
            let null = if not_null { DATA_NOT_NULL as u32 } else { 0 };
            (FieldDef::new(mtype as u16, prtype | null, len, true), s)
        })
    }

    /// An index of 1 to 3 columns, clustered (with a nullable column and
    /// a restore field after the key) or not, and sorted distinct keys.
    fn index_and_keys() -> impl Strategy<Value = (IndexDef, Vec<Key>)> {
        (prop::collection::vec(column(), 1..4), any::<bool>(), any::<bool>())
            .prop_flat_map(|(cols, comp, clust)| {
                let row: Vec<_> = cols
                    .iter()
                    .map(|(f, s)| {
                        let c = KeyCol::of(f);
                        let v = if c.nullable {
                            prop::option::weighted(0.8, s.clone()).boxed()
                        } else {
                            s.clone().prop_map(Some).boxed()
                        };
                        v.prop_map(move |v| {
                            let mut key = Vec::new();
                            c.encode(v.as_deref(), &mut key, &mut Vec::new())
                                .unwrap();
                            key
                        })
                    })
                    .collect();
                let index = index_def(
                    &cols.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>(),
                    comp,
                    clust,
                );
                (Just(index), prop::collection::vec(row, 1..150))
            })
            .prop_map(|(index, mut keys)| {
                keys.sort_by_key(|k| k.concat());
                keys.dedup();
                (index, keys)
            })
    }

    fn index_def(cols: &[FieldDef], comp: bool, clust: bool) -> IndexDef {
        let mut fields: Vec<_> = cols
            .iter()
            .map(|f| {
                let fixed = KeyCol::of(f).fixed_len();
                // Compared byte by byte without padding (rem0cmp), so
                // that the slow search is right for prefixes too.
                let len = if fixed != 0 { fixed } else { 2 * f.col_len };
                let not_null = DATA_NOT_NULL as u32;
                let mut d =
                    FieldDef::new(DATA_INT as u16, not_null, len, comp);
                d.fixed_len = fixed;
                d
            })
            .collect();
        let n = fields.len();
        let mut type_ = DICT_NORMALIZED;
        if clust {
            type_ |= DICT_CLUSTERED | DICT_UNIQUE;
            let binary = DATA_BINARY_TYPE as u32;
            let varchar = DATA_VARCHAR as u16;
            fields.push(FieldDef::new(varchar, 0, 300, comp));
            fields.push(FieldDef::new(varchar, binary, 300, comp));
        }
        IndexDef::new(7, 0, 3, comp, type_, n, fields)
    }

    fn field(data: Option<&[u8]>, dtype: DType) -> DField {
        DField {
            data: data.unwrap_or_default().to_vec(),
            len: data.map_or(UNIV_SQL_NULL, <[u8]>::len),
            ext: false,
            dtype,
        }
    }

    fn key_tuple(index: &IndexDef, key: &[Vec<u8>]) -> DTuple {
        let mut t = DTuple::new(key.len());
        for (i, k) in key.iter().enumerate() {
            t.fields[i] = field(Some(k), index.fields[i].dtype());
        }
        t
    }

    fn with_fields(mut t: DTuple, more: Vec<DField>) -> DTuple {
        t.fields.extend(more);
        t.n_fields = t.fields.len();
        t
    }

    /// The leaf record number `i`. The fields after the key vary, so that
    /// comparing them would change the order.
    fn leaf_tuple(index: &IndexDef, key: &Key, i: usize) -> DTuple {
        let rest = &index.fields[key.len()..];
        let noise = [200u8.wrapping_sub(i as u8); 3];
        let more = rest
            .iter()
            .enumerate()
            .map(|(j, f)| {
                let data = (i % 3 != j || !f.nullable()).then_some(&noise[..]);
                field(data, f.dtype())
            })
            .collect();
        with_fields(key_tuple(index, key), more)
    }

    fn node_ptr(index: &IndexDef, key: &Key, i: usize) -> DTuple {
        let child = (1000 - i as u32).to_be_bytes();
        let mut dtype = index.fields[0].dtype();
        dtype.len = 4;
        let mut t = with_fields(
            key_tuple(index, key),
            vec![field(Some(&child), dtype)],
        );
        if index.comp {
            t.info_bits = REC_STATUS_NODE_PTR as usize;
        }
        if i == 0 {
            t.info_bits |= REC_INFO_MIN_REC_FLAG as usize;
        }
        t
    }

    fn new_page(comp: bool, level: usize) -> Vec<u8> {
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        page_create(&mut p, comp).unwrap();
        page_header_set_field(&mut p, PAGE_LEVEL, level);
        p
    }

    /// Appends `t`, unless the page is full.
    fn append(p: &mut [u8], index: &IndexDef, t: &DTuple) -> bool {
        let last = page_get_user_recs(p)
            .unwrap()
            .last()
            .copied()
            .unwrap_or(page_get_infimum_rec(p));
        page_cur_tuple_insert_logged(p, last, index, t, 0, &mut NoLog)
            .unwrap()
            .is_some()
    }

    /// A root and its leaves of at most `per_leaf` records.
    fn tree(
        index: &IndexDef,
        keys: &[Key],
        per_leaf: usize,
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut root = new_page(index.comp, 1);
        let mut leaves: Vec<Vec<u8>> = Vec::new();
        let mut n = per_leaf;
        for (i, key) in keys.iter().enumerate() {
            let t = leaf_tuple(index, key, i);
            if n < per_leaf && append(leaves.last_mut().unwrap(), index, &t) {
                n += 1;
                continue;
            }
            let ptr = node_ptr(index, key, leaves.len());
            if !append(&mut root, index, &ptr) {
                break;
            }
            leaves.push(new_page(index.comp, 0));
            assert!(append(leaves.last_mut().unwrap(), index, &t));
            n = 1;
        }
        for (i, l) in leaves.iter_mut().enumerate() {
            let recs = page_get_user_recs(l).unwrap();
            rec_set_deleted_flag(l, recs[i % recs.len()], index.comp, true);
        }
        (root, leaves)
    }

    /// Searches with both comparators, which must agree.
    fn search_both(
        p: &[u8],
        index: &IndexDef,
        t: &DTuple,
        mode: usize,
        m: &mut MatchCache,
    ) -> usize {
        let mut slow = *m;
        let want = search_typed(p, index, t, mode, &mut slow).unwrap();
        let got = page_cur_search_with_match(p, index, t, mode, m).unwrap();
        assert_eq!((got, *m), (want, slow), "mode {mode} {t:?}");
        got
    }

    /// Searches `t` from the root to the leaf in every mode.
    fn descend(index: &IndexDef, root: &[u8], leaves: &[Vec<u8>], t: &DTuple) {
        let ptrs = page_get_user_recs(root).unwrap();
        for mode in MODES {
            let mut m = MatchCache::default();
            let above = match mode {
                PAGE_CUR_GE => PAGE_CUR_L,
                PAGE_CUR_G => PAGE_CUR_LE,
                m => m,
            };
            let rec = search_both(root, index, t, above, &mut m);
            // The matches of the root are known on the leaf.
            if let Some(i) = ptrs.iter().position(|&r| r == rec) {
                search_both(&leaves[i], index, t, mode, &mut m);
            }
            for p in [root, &leaves[leaves.len() - 1]] {
                search_both(p, index, t, mode, &mut MatchCache::default());
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(500))]

        /// Whole keys, keys of fewer fields, value prefixes and the
        /// minimum record, present or not, in both formats, on node
        /// pointer and leaf pages.
        #[test]
        fn finds_what_the_field_by_field_search_finds(
            (index, keys) in index_and_keys(),
            per_leaf in 1usize..80,
            picks in prop::collection::vec(
                (any::<prop::sample::Index>(), 1usize..4, 0usize..12),
                1..40,
            ),
        ) {
            // Every third key is not in the tree.
            let stored: Vec<Key> = keys
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 3 != 1)
                .map(|(_, k)| k.clone())
                .collect();
            let (root, leaves) = tree(&index, &stored, per_leaf);
            for (key, n, cut) in picks {
                let key = key.get(&keys);
                let mut t = key_tuple(&index, key);
                descend(&index, &root, &leaves, &t);
                t.n_fields_cmp = n.min(key.len());
                descend(&index, &root, &leaves, &t);
                // Only a prefix of the last compared value.
                let last = &mut t.fields[n.min(key.len()) - 1];
                last.len = cut.min(last.len);
                last.data.truncate(last.len);
                descend(&index, &root, &leaves, &t);
            }
            descend(&index, &root, &leaves, &node_ptr(&index, &keys[0], 0));
            let mut t = key_tuple(&index, &keys[0]);
            t.n_fields_cmp = 0;
            descend(&index, &root, &leaves, &t);
        }

        /// Records compare by their key only, and `page_validate`
        /// accepts the order of the encoded keys.
        #[test]
        fn records_sort_as_their_keys(
            (index, keys) in index_and_keys(),
        ) {
            let (root, leaves) = tree(&index, &keys, 40);
            page_validate(&leaves[0], &index).unwrap();
            page_validate(&root, &index).unwrap();
            let rec = |i: usize, noise| {
                let t = leaf_tuple(&index, &keys[i], noise);
                let (b, r) = rec_convert_dtuple_to_owned(&index, &t, 0)
                    .unwrap();
                let o = rec_get_offsets(&b, r, &index, usize::MAX).unwrap();
                (b, r, o)
            };
            let j = keys.len() / 2;
            for i in 0..keys.len() {
                let (b1, r1, o1) = rec(i, 1);
                let (b2, r2, o2) = rec(j, 2);
                let c = cmp_rec_rec(&b1, r1, &o1, &b2, r2, &o2, &index);
                prop_assert_eq!(c.cmp(&0), i.cmp(&j));
            }
        }

        /// A damaged page gives an error or a wrong position.
        #[test]
        fn damaged_pages_do_not_panic(
            (index, keys) in index_and_keys(),
            damage in prop::collection::vec(
                (
                    prop_oneof![
                        38usize..200,
                        200usize..2000,
                        UNIV_PAGE_SIZE - 100..UNIV_PAGE_SIZE,
                    ],
                    prop_oneof![Just(0u8), Just(0xFF), any::<u8>()],
                ),
                1..20,
            ),
        ) {
            let (root, leaves) = tree(&index, &keys, 80);
            for page in [&root, &leaves[0]] {
                let mut p = page.clone();
                for &(at, x) in &damage {
                    p[at] = x;
                    for key in keys.iter().step_by(7) {
                        let mut t = key_tuple(&index, key);
                        for mode in MODES {
                            let _ = page_cur_search(&p, &index, &t, mode);
                        }
                        t.n_fields_cmp = 1;
                        let _ = page_cur_search(&p, &index, &t, PAGE_CUR_LE);
                    }
                }
            }
        }
    }

    fn text_index(comp: bool) -> IndexDef {
        let f = FieldDef::new(DATA_VARCHAR as u16, 256, 40, comp);
        index_def(&[f], comp, true)
    }

    fn text_key(v: &[u8]) -> Key {
        let mut key = Vec::new();
        KeyCol::of(&FieldDef::new(DATA_VARCHAR as u16, 256, 40, true))
            .encode(Some(v), &mut key, &mut Vec::new())
            .unwrap();
        vec![key]
    }

    /// A page of a compressed table is searched in its uncompressed
    /// frame, here one that was read back from the compressed image.
    #[test]
    fn searches_a_decompressed_page() {
        let index = text_index(true);
        let keys: Vec<Key> = (0..100)
            .map(|i| text_key(format!("k{i:03}").as_bytes()))
            .collect();
        let mut leaf = new_page(true, 0);
        // The code that compresses clustered leaves wants DB_TRX_ID and
        // DB_ROLL_PTR, so this is a secondary index.
        let index = IndexDef::new(
            7,
            0,
            3,
            true,
            DICT_NORMALIZED,
            1,
            index.fields[..1].to_vec(),
        );
        for k in &keys {
            assert!(append(&mut leaf, &index, &key_tuple(&index, k)));
        }
        let mut zip = PageZipDes::new(8192);
        assert!(page_zip_compress(&mut zip, &leaf, &index, None));
        let mut p = vec![0xA5; UNIV_PAGE_SIZE];
        assert!(page_zip_decompress(&mut zip, &mut p));
        let recs = page_get_user_recs(&p).unwrap();
        for (k, &rec) in keys.iter().zip(&recs) {
            let t = key_tuple(&index, k);
            for mode in MODES {
                let mut m = MatchCache::default();
                let got = search_both(&p, &index, &t, mode, &mut m);
                if mode == PAGE_CUR_LE || mode == PAGE_CUR_GE {
                    assert_eq!(got, rec);
                }
            }
        }
    }

    /// A prefix has no terminator, and must sort before every value that
    /// starts with it, not equal to it.
    #[test]
    fn a_value_prefix_sorts_before_the_values_it_starts() {
        for comp in [false, true] {
            let index = text_index(comp);
            let mut p = new_page(comp, 0);
            for (i, v) in ["aa", "ab", "ab ", "abc", "b"].iter().enumerate() {
                let key = text_key(v.as_bytes());
                if i != 2 {
                    assert!(append(
                        &mut p,
                        &index,
                        &leaf_tuple(&index, &key, i)
                    ));
                }
            }
            let recs = page_get_user_recs(&p).unwrap();
            let t = key_tuple(&index, &[b"ab".to_vec()]);
            for mode in MODES {
                let mut m = MatchCache::default();
                let rec = search_both(&p, &index, &t, mode, &mut m);
                let greater = mode == PAGE_CUR_G || mode == PAGE_CUR_GE;
                assert_eq!(rec, recs[usize::from(greater)], "mode {mode}");
                assert_eq!((m.up_fields, m.up_bytes), (0, 2));
                assert_eq!((m.low_fields, m.low_bytes), (0, 1));
            }
            // The whole value is found, with or without spaces.
            let t = key_tuple(&index, &text_key(b"ab  "));
            let mut m = MatchCache::default();
            let rec = search_both(&p, &index, &t, PAGE_CUR_LE, &mut m);
            assert_eq!((rec, m.low_fields), (recs[1], 1));
        }
    }

    /// Slots and links that point outside the page, or in a circle.
    #[test]
    fn broken_directory_and_links() {
        for comp in [false, true] {
            let index = text_index(comp);
            let mut page = new_page(comp, 0);
            for i in 0..60 {
                let key = text_key(format!("k{i:03}").as_bytes());
                assert!(append(
                    &mut page,
                    &index,
                    &leaf_tuple(&index, &key, i)
                ));
            }
            let t = key_tuple(&index, &text_key(b"k030"));
            let search = |p: &[u8]| {
                MODES.map(|mode| page_cur_search(p, &index, &t, mode).is_ok())
            };
            assert_eq!(search(&page), [true; 4]);
            for n_slots in [0u16, 1, 9000, 0xFFFF] {
                let mut p = page.clone();
                p[38..40].copy_from_slice(&n_slots.to_be_bytes());
                assert_eq!(search(&p), [false; 4], "{n_slots} slots");
            }
            for rec in [0u16, 1, 5, 0x3FFF, 0x4000, 0xFFFF] {
                let mut p = page.clone();
                for slot in p[UNIV_PAGE_SIZE - 100..UNIV_PAGE_SIZE - 8]
                    .chunks_exact_mut(2)
                {
                    slot.copy_from_slice(&rec.to_be_bytes());
                }
                search(&p);
            }
            // A record that links to itself: the step limit ends the walk.
            let rec = page_get_user_recs(&page).unwrap()[29];
            let mut p = page.clone();
            crate::page::page0page::page_rec_set_next(&mut p, rec, rec);
            assert_eq!(search(&p), [false; 4]);
        }
    }

    #[test]
    fn tuple_key_takes_only_encoded_key_fields() {
        let index = text_index(true);
        let mut t = leaf_tuple(&index, &text_key(b"abc"), 1);
        // All fields, also the restore field, are to be compared.
        assert_eq!(t.n_fields_cmp, 1);
        t.n_fields_cmp = t.n_fields;
        let key = TupleKey::new(&index, &t).unwrap().unwrap();
        assert_eq!(key.bytes(), text_key(b"abc")[0]);
        t.fields[0].len = UNIV_SQL_NULL;
        assert!(TupleKey::new(&index, &t).is_err());
        let mut typed = index.clone();
        typed.type_ &= !DICT_NORMALIZED;
        assert!(TupleKey::new(&typed, &t).unwrap().is_none());
    }
}
