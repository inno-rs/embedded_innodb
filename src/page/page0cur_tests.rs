#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use rstest::rstest;

    use crate::{
        innodb::innodb0types::UNIV_PAGE_SIZE,
        page::page0types::NoLog,
        page::{
            page0cur::{
                MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE,
                page_cur_delete_rec, page_cur_move_to_next,
                page_cur_move_to_prev, page_cur_search,
                page_cur_search_with_match, page_cur_tuple_insert_logged,
            },
            page0page::{
                PAGE_DIRECTION, PAGE_FREE, PAGE_GARBAGE,
                PAGE_HEAP_NO_USER_LOW, PAGE_LAST_INSERT, PAGE_LEFT,
                PAGE_N_DIRECTION, PAGE_NO_DIRECTION, PAGE_RIGHT, page_create,
                page_dir_get_n_heap, page_get_infimum_rec, page_get_n_recs,
                page_get_supremum_rec, page_get_user_recs,
                page_header_get_field, page_rec_get_heap_no,
                page_rec_is_infimum, page_rec_is_supremum, page_validate,
            },
        },
        rem::{rem0rec::rec_get_offsets, rem0types::IndexDef},
        tests::test0utils::{kv_index, kv_key, kv_rec_key, kv_tuple},
    };

    fn new_page(comp: bool) -> (Vec<u8>, IndexDef) {
        let mut frame = vec![0u8; UNIV_PAGE_SIZE];
        page_create(&mut frame, comp).unwrap();
        (frame, kv_index(comp))
    }

    fn validate(p: &[u8], index: &IndexDef) {
        if let Err(e) = page_validate(p, index) {
            panic!("page_validate: {e}");
        }
    }

    /// Inserts `key` at its position; returns the new record.
    fn insert(
        p: &mut [u8],
        index: &IndexDef,
        key: u32,
        val: Option<&[u8]>,
    ) -> Option<usize> {
        let cur = page_cur_search(p, index, &kv_key(index, key), PAGE_CUR_LE)
            .unwrap();
        page_cur_tuple_insert_logged(
            p,
            cur,
            index,
            &kv_tuple(index, key, val),
            0,
            &mut NoLog,
        )
        .unwrap()
    }

    fn delete(p: &mut [u8], index: &IndexDef, key: u32) {
        let rec = page_cur_search(p, index, &kv_key(index, key), PAGE_CUR_GE)
            .unwrap();
        assert_eq!(kv_rec_key(p, index, rec), key);
        let offsets = rec_get_offsets(p, rec, index, usize::MAX).unwrap();
        page_cur_delete_rec(p, None, rec, index, &offsets).unwrap();
    }

    fn keys(p: &[u8], index: &IndexDef) -> Vec<u32> {
        page_get_user_recs(p)
            .unwrap()
            .into_iter()
            .map(|r| kv_rec_key(p, index, r))
            .collect()
    }

    /// Regression: page_cur_tuple_insert left every new record with heap
    /// number 0. Heap numbers must come from PAGE_N_HEAP.
    #[rstest]
    fn insert_assigns_heap_numbers(#[values(false, true)] comp: bool) {
        let (mut p, index) = new_page(comp);
        let mut prev = page_get_infimum_rec(&p);
        for i in 0..50u32 {
            let rec = page_cur_tuple_insert_logged(
                &mut p,
                prev,
                &index,
                &kv_tuple(&index, i, Some(b"v")),
                0,
                &mut NoLog,
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                page_rec_get_heap_no(&p, rec),
                PAGE_HEAP_NO_USER_LOW + i as usize
            );
            assert_eq!(
                page_dir_get_n_heap(&p),
                PAGE_HEAP_NO_USER_LOW + i as usize + 1
            );
            prev = rec;
        }
        validate(&p, &index);
        assert_eq!(page_get_n_recs(&p), 50);
        assert_eq!(keys(&p, &index), (0..50).collect::<Vec<_>>());
    }

    /// Regression: page_cur_move_to_prev was todo!().
    #[rstest]
    fn move_to_prev_walks_backwards(#[values(false, true)] comp: bool) {
        let (mut p, index) = new_page(comp);
        for i in 0..37u32 {
            insert(&mut p, &index, i * 2, Some(b"x")).unwrap();
        }
        let mut rec = page_get_supremum_rec(&p);
        let mut seen = vec![];
        loop {
            rec = page_cur_move_to_prev(&p, rec).unwrap();
            if page_rec_is_infimum(rec) {
                break;
            }
            seen.push(kv_rec_key(&p, &index, rec));
        }
        seen.reverse();
        assert_eq!(seen, (0..37).map(|i| i * 2).collect::<Vec<_>>());
        assert!(page_cur_move_to_prev(&p, page_get_infimum_rec(&p)).is_err());
        let first =
            page_cur_move_to_next(&p, page_get_infimum_rec(&p)).unwrap();
        assert_eq!(kv_rec_key(&p, &index, first), 0);
    }

    #[rstest]
    fn search_modes(#[values(false, true)] comp: bool) {
        let (mut p, index) = new_page(comp);
        for i in 1..=40u32 {
            insert(&mut p, &index, i * 10, None).unwrap();
        }
        let s = |mode, key| {
            let r = page_cur_search(&p, &index, &kv_key(&index, key), mode)
                .unwrap();
            if page_rec_is_infimum(r) {
                "inf".to_string()
            } else if page_rec_is_supremum(r) {
                "sup".to_string()
            } else {
                kv_rec_key(&p, &index, r).to_string()
            }
        };
        assert_eq!(s(PAGE_CUR_GE, 100), "100");
        assert_eq!(s(PAGE_CUR_G, 100), "110");
        assert_eq!(s(PAGE_CUR_LE, 100), "100");
        assert_eq!(s(PAGE_CUR_L, 100), "90");
        assert_eq!(s(PAGE_CUR_GE, 105), "110");
        assert_eq!(s(PAGE_CUR_LE, 105), "100");
        assert_eq!(s(PAGE_CUR_L, 10), "inf");
        assert_eq!(s(PAGE_CUR_LE, 5), "inf");
        assert_eq!(s(PAGE_CUR_G, 400), "sup");
        assert_eq!(s(PAGE_CUR_GE, 401), "sup");

        // The matched fields: an exact match on the one compared field.
        let mut m = MatchCache::default();
        page_cur_search_with_match(
            &p,
            &index,
            &kv_key(&index, 100),
            PAGE_CUR_LE,
            &mut m,
        )
        .unwrap();
        assert_eq!(m.low_fields, 1);
        assert_eq!(m.up_fields, 0);
        let mut m = MatchCache::default();
        page_cur_search_with_match(
            &p,
            &index,
            &kv_key(&index, 100),
            PAGE_CUR_GE,
            &mut m,
        )
        .unwrap();
        assert_eq!(m.up_fields, 1);
    }

    #[rstest]
    fn last_insert_direction(#[values(false, true)] comp: bool) {
        let (mut p, index) = new_page(comp);
        for i in 0..5u32 {
            insert(&mut p, &index, 100 + i, None).unwrap();
        }
        assert_eq!(page_header_get_field(&p, PAGE_DIRECTION), PAGE_RIGHT);
        assert_eq!(page_header_get_field(&p, PAGE_N_DIRECTION), 4);
        for i in 0..3u32 {
            insert(&mut p, &index, 50 - i, None).unwrap();
        }
        assert_eq!(page_header_get_field(&p, PAGE_DIRECTION), PAGE_LEFT);
        assert_eq!(page_header_get_field(&p, PAGE_N_DIRECTION), 2);
        insert(&mut p, &index, 75, None).unwrap();
        assert_eq!(
            page_header_get_field(&p, PAGE_DIRECTION),
            PAGE_NO_DIRECTION
        );
        assert_eq!(page_header_get_field(&p, PAGE_N_DIRECTION), 0);
        delete(&mut p, &index, 75);
        assert_eq!(page_header_get_field(&p, PAGE_LAST_INSERT), 0);
        validate(&p, &index);
    }

    #[rstest]
    fn delete_reuses_free_space(#[values(false, true)] comp: bool) {
        let (mut p, index) = new_page(comp);
        for i in 0..20u32 {
            insert(&mut p, &index, i, Some(b"abcdef")).unwrap();
        }
        let n_heap = page_dir_get_n_heap(&p);
        let victim =
            page_cur_search(&p, &index, &kv_key(&index, 7), PAGE_CUR_GE)
                .unwrap();
        let victim_heap = page_rec_get_heap_no(&p, victim);
        delete(&mut p, &index, 7);
        assert_eq!(page_header_get_field(&p, PAGE_FREE), victim);
        assert!(page_header_get_field(&p, PAGE_GARBAGE) > 0);
        validate(&p, &index);
        // A record of the same size takes the freed space and heap number.
        let rec = insert(&mut p, &index, 100, Some(b"uvwxyz")).unwrap();
        assert_eq!(rec, victim);
        assert_eq!(page_rec_get_heap_no(&p, rec), victim_heap);
        assert_eq!(page_dir_get_n_heap(&p), n_heap);
        assert_eq!(page_header_get_field(&p, PAGE_FREE), 0);
        assert_eq!(page_header_get_field(&p, PAGE_GARBAGE), 0);
        validate(&p, &index);
        // A bigger record does not fit in a freed smaller one.
        delete(&mut p, &index, 3);
        let rec =
            insert(&mut p, &index, 101, Some(b"a much longer value")).unwrap();
        assert_ne!(page_rec_get_heap_no(&p, rec), victim_heap);
        assert_eq!(page_dir_get_n_heap(&p), n_heap + 1);
        validate(&p, &index);
    }

    #[rstest]
    fn fill_until_full(#[values(false, true)] comp: bool) {
        let (mut p, index) = new_page(comp);
        let val = [b'z'; 100];
        let mut n = 0u32;
        while insert(&mut p, &index, n, Some(&val)).is_some() {
            n += 1;
        }
        assert!(n > 100, "{n}");
        validate(&p, &index);
        assert_eq!(page_get_n_recs(&p), n as usize);
        // Delete everything.
        for i in 0..n {
            delete(&mut p, &index, i);
        }
        validate(&p, &index);
        assert_eq!(page_get_n_recs(&p), 0);
    }

    #[derive(Debug, Clone)]
    enum Op {
        Insert(u32, Option<Vec<u8>>),
        Delete(usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => (0u32..2000, proptest::option::of(proptest::collection::vec(any::<u8>(), 0..60)))
                .prop_map(|(k, v)| Op::Insert(k, v)),
            1 => any::<usize>().prop_map(Op::Delete),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Random inserts and deletes keep the page valid and equal to a
        /// model, in both formats.
        #[test]
        fn random_ops_keep_page_valid(comp in any::<bool>(), ops in proptest::collection::vec(op(), 1..300)) {
            let (mut p, index) = new_page(comp);
            let mut model: BTreeMap<u32, Option<Vec<u8>>> = BTreeMap::new();
            for op in ops {
                match op {
                    Op::Insert(k, v) => {
                        if model.contains_key(&k) {
                            continue;
                        }
                        if insert(&mut p, &index, k, v.as_deref()).is_some() {
                            model.insert(k, v);
                        }
                    }
                    Op::Delete(i) => {
                        if model.is_empty() {
                            continue;
                        }
                        let k = *model.keys().nth(i % model.len()).unwrap();
                        delete(&mut p, &index, k);
                        model.remove(&k);
                    }
                }
                if let Err(e) = page_validate(&p, &index) {
                    prop_assert!(false, "page_validate: {}", e);
                }
            }
            prop_assert_eq!(keys(&p, &index), model.keys().copied().collect::<Vec<_>>());
            for r in page_get_user_recs(&p).unwrap() {
                let k = kv_rec_key(&p, &index, r);
                let offsets = rec_get_offsets(&p, r, &index, usize::MAX).unwrap();
                let v = crate::rem::rem0rec::rec_get_nth_field(&p, r, &offsets, 1).map(<[u8]>::to_vec);
                prop_assert_eq!(&v, model.get(&k).unwrap());
            }
        }
    }
}
