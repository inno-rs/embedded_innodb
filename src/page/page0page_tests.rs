#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use rstest::rstest;

    use crate::{
        innodb::innodb0types::UNIV_PAGE_SIZE,
        page::{
            page0cur::{
                PAGE_CUR_GE, PAGE_CUR_LE, page_cur_search,
                page_cur_tuple_insert_logged,
            },
            page0key::*,
            page0page::*,
            page0types::NoLog,
        },
        rem::rem0types::{DICT_TRUNCATED_PAGES, IndexDef},
        row::row0types::RecCopy,
        tests::test0utils::{
            FieldType,
            Format::{self, Compact, Prefix, Redundant},
            create_records, create_records_fmt, kv_index, kv_key, kv_rec_key,
            kv_tuple, truncated_leaf,
        },
    };

    /// `page_move_rec_list_end`, unlogged.
    fn page_move_rec_list_end(
        dst: &mut [u8],
        src: &mut [u8],
        split_rec: usize,
        index: &IndexDef,
    ) -> Result<MovedRecs, crate::innodb::innodb0types::DbErr> {
        let old_data_size = page_get_data_size(dst);
        let old_n_recs = page_get_n_recs(dst);
        let (_, moved) = page_copy_rec_list_end_logged(
            dst, src, split_rec, index, &mut NoLog,
        )?;
        let new_data_size = page_get_data_size(dst);
        let new_n_recs = page_get_n_recs(dst);
        page_delete_rec_list_end(
            src,
            None,
            split_rec,
            index,
            Some((new_n_recs - old_n_recs, new_data_size - old_data_size)),
        )?;
        Ok(moved)
    }

    /// `page_move_rec_list_start`, unlogged.
    fn page_move_rec_list_start(
        dst: &mut [u8],
        src: &mut [u8],
        split_rec: usize,
        index: &IndexDef,
    ) -> Result<MovedRecs, crate::innodb::innodb0types::DbErr> {
        let (_, moved) = page_copy_rec_list_start_logged(
            dst, src, split_rec, index, &mut NoLog,
        )?;
        page_delete_rec_list_start(src, None, split_rec, index)?;
        Ok(moved)
    }

    fn filled(
        format: Format,
        keys: impl IntoIterator<Item = u32>,
    ) -> (Vec<u8>, IndexDef) {
        let index = kv_index(format.comp());
        let mut p = format.new_page();
        for k in keys {
            let cur =
                page_cur_search(&p, &index, &kv_key(&index, k), PAGE_CUR_LE)
                    .unwrap();
            page_cur_tuple_insert_logged(
                &mut p,
                cur,
                &index,
                &kv_tuple(&index, k, Some(b"value")),
                0,
                &mut NoLog,
            )
            .unwrap()
            .unwrap();
        }
        (p, index)
    }

    fn validate(p: &[u8], index: &IndexDef) {
        if let Err(e) = page_validate(p, index) {
            panic!("page_validate: {e}\n{}", page_header_print(p));
        }
    }

    fn keys(p: &[u8], index: &IndexDef) -> Vec<u32> {
        page_get_user_recs(p)
            .unwrap()
            .into_iter()
            .map(|r| kv_rec_key(p, index, r))
            .collect()
    }

    /// The infimum and supremum of an empty page, byte for byte as 1.0.6
    /// writes them.
    #[test]
    fn empty_page_golden_bytes() {
        let p = Redundant.new_page();
        assert_eq!(
            &p[PAGE_DATA..PAGE_OLD_SUPREMUM_END],
            &[
                0x08, 0x01, 0x00, 0x00, 0x03, 0x00, 0x74, b'i', b'n', b'f',
                b'i', b'm', b'u', b'm', 0x00, 0x09, 0x01, 0x00, 0x08, 0x03,
                0x00, 0x00, b's', b'u', b'p', b'r', b'e', b'm', b'u', b'm',
                0x00,
            ][..]
        );
        assert_eq!(page_header_get_field(&p, PAGE_N_HEAP), 2);
        assert_eq!(
            page_header_get_field(&p, PAGE_HEAP_TOP),
            PAGE_OLD_SUPREMUM_END
        );
        assert_eq!(
            &p[UNIV_PAGE_SIZE - 12..UNIV_PAGE_SIZE - 8],
            &[0x00, 0x74, 0x00, 0x65]
        );

        let p = Compact.new_page();
        assert_eq!(
            &p[PAGE_DATA..PAGE_NEW_SUPREMUM_END],
            &[
                0x01, 0x00, 0x02, 0x00, 0x0d, b'i', b'n', b'f', b'i', b'm',
                b'u', b'm', 0x00, 0x01, 0x00, 0x0b, 0x00, 0x00, b's', b'u',
                b'p', b'r', b'e', b'm', b'u', b'm',
            ][..]
        );
        assert_eq!(page_header_get_field(&p, PAGE_N_HEAP), 0x8002);
        assert_eq!(
            page_header_get_field(&p, PAGE_HEAP_TOP),
            PAGE_NEW_SUPREMUM_END
        );
        assert_eq!(
            &p[UNIV_PAGE_SIZE - 12..UNIV_PAGE_SIZE - 8],
            &[0x00, 0x70, 0x00, 0x63]
        );

        for format in [Redundant, Compact, Prefix] {
            let comp = format.comp();
            let p = format.new_page();
            assert_eq!(page_dir_get_n_slots(&p), 2);
            assert_eq!(
                page_header_get_field(&p, PAGE_DIRECTION),
                PAGE_NO_DIRECTION
            );
            assert_eq!(page_get_n_recs(&p), 0);
            assert_eq!(page_get_data_size(&p), 0);
            assert_eq!(
                u16::from_be_bytes([p[24], p[25]]),
                crate::fil::fil0types::FilPageType::Index as u16
            );
            validate(&p, &kv_index(comp));
            assert_eq!(
                page_get_max_insert_size(&p, 1),
                match format {
                    // The 40 bytes and the 2 slots, and 2 for the record.
                    Prefix => page_get_free_space_of_empty_low(comp) - 50,
                    _ => page_get_free_space_of_empty_low(comp) - 1,
                }
            );
        }
    }

    #[rstest]
    fn middle_and_n_recs_before(
        #[values(Redundant, Compact, Prefix)] format: Format,
    ) {
        for n in [1u32, 2, 3, 8, 9, 17, 100] {
            let (p, index) = filled(format, 0..n);
            let mid = page_get_middle_rec(&p).unwrap();
            // The record at list position (n + 2) / 2, counting the infimum.
            assert_eq!(kv_rec_key(&p, &index, mid), n / 2, "n={n}");
            for (i, r) in
                page_get_user_recs(&p).unwrap().into_iter().enumerate()
            {
                assert_eq!(page_rec_get_n_recs_before(&p, r).unwrap(), i + 1);
            }
            assert_eq!(
                page_rec_get_n_recs_before(&p, page_get_infimum_rec(&p))
                    .unwrap(),
                0
            );
            assert_eq!(
                page_rec_get_n_recs_before(&p, page_get_supremum_rec(&p))
                    .unwrap(),
                n as usize + 1
            );
        }
    }

    #[rstest]
    fn find_rec_with_heap_no(
        #[values(Redundant, Compact, Prefix)] format: Format,
    ) {
        let (p, index) = filled(format, (0..30).rev());
        for r in page_get_user_recs(&p).unwrap() {
            let h = page_rec_get_heap_no(&p, r);
            assert_eq!(page_find_rec_with_heap_no(&p, h), Some(r));
        }
        assert_eq!(
            page_find_rec_with_heap_no(&p, 0),
            Some(page_get_infimum_rec(&p))
        );
        assert_eq!(
            page_find_rec_with_heap_no(&p, 1),
            Some(page_get_supremum_rec(&p))
        );
        assert_eq!(page_find_rec_with_heap_no(&p, 500), None);
        // Reverse inserts: key k has heap number 2 + (29 - k).
        let r = page_cur_search(&p, &index, &kv_key(&index, 0), PAGE_CUR_GE)
            .unwrap();
        assert_eq!(page_rec_get_heap_no(&p, r), 31);
        let heaps = page_heap_nos(&p).unwrap();
        assert_eq!(heaps.len(), 32);
        assert_eq!(heaps[0], 0);
        assert_eq!(heaps[31], 1);
    }

    #[rstest]
    fn copy_end_to_created_page(
        #[values(Redundant, Compact, Prefix)] format: Format,
    ) {
        for n in [1u32, 3, 4, 5, 7, 8, 9, 12, 13, 50] {
            for split in [0, n / 2, n - 1] {
                let (src, index) = filled(format, 0..n);
                let mut dst = format.new_page();
                let rec = page_get_user_recs(&src).unwrap()[split as usize];
                let (_, moved) = page_copy_rec_list_end_logged(
                    &mut dst, &src, rec, &index, &mut NoLog,
                )
                .unwrap();
                validate(&dst, &index);
                assert_eq!(keys(&dst, &index), (split..n).collect::<Vec<_>>());
                assert_eq!(moved.len(), (n - split) as usize);
                for (i, (old, new)) in moved.iter().enumerate() {
                    let src_rec =
                        page_find_rec_with_heap_no(&src, *old).unwrap();
                    let dst_rec =
                        page_find_rec_with_heap_no(&dst, *new).unwrap();
                    assert_eq!(
                        kv_rec_key(&src, &index, src_rec),
                        split + i as u32
                    );
                    assert_eq!(
                        kv_rec_key(&dst, &index, dst_rec),
                        split + i as u32
                    );
                    assert_eq!(*new, PAGE_HEAP_NO_USER_LOW + i);
                }
                assert_eq!(page_header_get_field(&dst, PAGE_LAST_INSERT), 0);
            }
        }
    }

    #[rstest]
    fn move_end_and_start(
        #[values(Redundant, Compact, Prefix)] format: Format,
    ) {
        // Move the upper half to a page that already has smaller keys.
        let (mut src, index) = filled(format, 100..160);
        let (mut dst, _) = filled(format, 0..10);
        let split =
            page_cur_search(&src, &index, &kv_key(&index, 130), PAGE_CUR_GE)
                .unwrap();
        // Records go to the start of the destination: give it larger keys.
        let (mut dst_hi, _) = filled(format, 500..510);
        let moved =
            page_move_rec_list_end(&mut dst_hi, &mut src, split, &index)
                .unwrap();
        assert_eq!(moved.len(), 30);
        validate(&src, &index);
        validate(&dst_hi, &index);
        assert_eq!(keys(&src, &index), (100..130).collect::<Vec<_>>());
        assert_eq!(
            keys(&dst_hi, &index),
            (130..160).chain(500..510).collect::<Vec<_>>()
        );

        // Move the start of src to the end of a page with smaller keys.
        let split =
            page_cur_search(&src, &index, &kv_key(&index, 115), PAGE_CUR_GE)
                .unwrap();
        let moved =
            page_move_rec_list_start(&mut dst, &mut src, split, &index)
                .unwrap();
        assert_eq!(moved.len(), 15);
        validate(&src, &index);
        validate(&dst, &index);
        assert_eq!(keys(&src, &index), (115..130).collect::<Vec<_>>());
        assert_eq!(
            keys(&dst, &index),
            (0..10).chain(100..115).collect::<Vec<_>>()
        );
    }

    #[rstest]
    fn delete_lists(#[values(Redundant, Compact, Prefix)] format: Format) {
        for n in [1u32, 5, 9, 40] {
            for cut in 0..n {
                let (mut p, index) = filled(format, 0..n);
                let rec = page_get_user_recs(&p).unwrap()[cut as usize];
                page_delete_rec_list_end(&mut p, None, rec, &index, None)
                    .unwrap();
                validate(&p, &index);
                assert_eq!(keys(&p, &index), (0..cut).collect::<Vec<_>>());
                // The freed space is reused.
                let cur = page_cur_search(
                    &p,
                    &index,
                    &kv_key(&index, 1000),
                    PAGE_CUR_LE,
                )
                .unwrap();
                page_cur_tuple_insert_logged(
                    &mut p,
                    cur,
                    &index,
                    &kv_tuple(&index, 1000, Some(b"value")),
                    0,
                    &mut NoLog,
                )
                .unwrap()
                .unwrap();
                validate(&p, &index);

                let (mut p, index) = filled(format, 0..n);
                let rec = page_get_user_recs(&p).unwrap()[cut as usize];
                page_delete_rec_list_start(&mut p, None, rec, &index).unwrap();
                validate(&p, &index);
                assert_eq!(keys(&p, &index), (cut..n).collect::<Vec<_>>());
            }
        }
        // Deleting from the infimum empties the page.
        let (mut p, index) = filled(format, 0..20);
        let inf = page_get_infimum_rec(&p);
        page_delete_rec_list_end(&mut p, None, inf, &index, None).unwrap();
        validate(&p, &index);
        assert_eq!(page_get_n_recs(&p), 0);
        assert_eq!(page_dir_get_n_slots(&p), 2);
    }

    #[rstest]
    fn validate_detects_corruption(
        #[values(Redundant, Compact, Prefix)] format: Format,
    ) {
        let (p, index) = filled(format, 0..20);
        validate(&p, &index);

        let mut bad = p.clone();
        page_header_set_field(&mut bad, PAGE_N_RECS, 19);
        assert!(page_validate(&bad, &index).is_err());

        let mut bad = p.clone();
        let recs = page_get_user_recs(&bad).unwrap();
        // Swap the order of two records by relinking.
        let (a, b, c) = (recs[3], recs[4], recs[5]);
        page_rec_set_next(&mut bad, recs[2], b);
        page_rec_set_next(&mut bad, b, a);
        page_rec_set_next(&mut bad, a, c);
        assert!(page_validate(&bad, &index).is_err());

        let mut bad = p.clone();
        let r = recs[7];
        let h = page_rec_get_heap_no(&bad, recs[8]);
        crate::rem::rem0rec::rec_set_heap_no(&mut bad, r, format.comp(), h);
        assert!(page_validate(&bad, &index).is_err());

        let mut bad = p.clone();
        page_header_set_field(&mut bad, PAGE_HEAP_TOP, UNIV_PAGE_SIZE - 10);
        assert!(page_simple_validate(&bad).is_err());

        let mut bad = p;
        page_rec_set_next(&mut bad, recs[10], recs[3]);
        assert!(page_simple_validate(&bad).is_err());
        assert!(
            page_rec_get_prev(&bad, recs[12]).is_err()
                || page_validate(&bad, &index).is_err()
        );
    }

    /// An undamaged page keeps its records.
    #[rstest]
    fn salvage_of_a_sound_page(
        #[values(Redundant, Compact, Prefix)] format: Format,
        #[values(0, 1, 7, 8, 9, 200)] n: u32,
    ) {
        let (mut p, index) = filled(format, (0..n).rev());
        page_salvage_leaf(&mut p);
        page_simple_validate(&p).unwrap();
        assert_eq!(keys(&p, &index), (0..n).collect::<Vec<_>>());
    }

    /// The list is cut where a record points nowhere. What comes before is
    /// found by a search, too.
    #[rstest]
    fn salvage_of_a_broken_list(
        #[values(Redundant, Compact, Prefix)] format: Format,
    ) {
        let (mut p, index) = filled(format, 0..100);
        let recs = page_get_user_recs(&p).unwrap();
        page_rec_set_next(&mut p, recs[40], recs[3]);
        page_dir_set_n_slots(&mut p, 5000);
        page_salvage_leaf(&mut p);
        page_simple_validate(&p).unwrap();
        assert_eq!(keys(&p, &index), (0..=40).collect::<Vec<_>>());
        for k in 0..=40 {
            let key = kv_key(&index, k);
            let cur = page_cur_search(&p, &index, &key, PAGE_CUR_GE).unwrap();
            assert_eq!(kv_rec_key(&p, &index, cur), k);
        }
    }

    /// The whole keys of a page that leaves out their beginning.
    fn whole_keys(p: &[u8], index: &IndexDef) -> Vec<u32> {
        let key = |r| page_rec_prefix_to_dtuple(p, r, index, 1).unwrap();
        page_get_user_recs(p)
            .unwrap()
            .into_iter()
            .map(|r| key(r).fields[0].data[..4].try_into().unwrap())
            .map(u32::from_be_bytes)
            .collect()
    }

    /// A truncated page keeps what its records leave out. A search finds the
    /// records that come before the damage.
    #[rstest]
    fn salvage_of_a_truncated_page(
        #[values(0, 1, 3)] n_left_out: usize,
        #[values(false, true)] damaged: bool,
    ) {
        let index = kv_index(true);
        let mut p = truncated_leaf(1000..1020, 1023, n_left_out);
        if damaged {
            let recs = page_get_user_recs(&p).unwrap();
            page_rec_set_next(&mut p, recs[12], recs[3]);
            page_dir_set_n_slots(&mut p, 5000);
        }
        let n = if damaged { 13 } else { 20 };
        page_salvage_leaf(&mut p);
        assert_eq!(
            whole_keys(&p, &index),
            (1000..1000 + n).collect::<Vec<_>>()
        );
        let recs = page_get_user_recs(&p).unwrap();
        for (k, &rec) in (1000..).zip(&recs) {
            let key = kv_key(&index, k);
            let cur = page_cur_search(&p, &index, &key, PAGE_CUR_GE).unwrap();
            assert_eq!(cur, rec);
        }
    }

    /// If the damage has reached the format, the index still tells
    /// that the records aren't whole.
    #[rstest]
    fn salvage_of_a_page_without_its_format(
        #[values("none", "header", "flag", "sizes")] damage: &str,
    ) {
        let mut index = kv_index(true);
        let mut p = truncated_leaf(1000..1020, 1023, 3);
        match damage {
            "header" => p[42] &= !0x40,
            "flag" => p[PAGE_TAIL + offset_of!(PageTail, flags)] = 0,
            // Less than what is left out.
            "sizes" => {
                let at = PAGE_TAIL + offset_of!(PageTail, high_key_len);
                p[at..at + 2].copy_from_slice(&2u16.to_be_bytes());
            }
            _ => {}
        }
        page_salvage_leaf(&mut p);
        page_simple_validate(&p).unwrap();
        assert_eq!(page_has_lost_format(&p, &index), damage == "none");
        index.type_ |= DICT_TRUNCATED_PAGES;
        for rec in page_get_user_recs(&p).unwrap() {
            let row = RecCopy::from_buf(&p, rec, &index);
            assert_eq!(row.is_ok(), damage == "none");
        }
    }

    /// [`salvage_of_random_damage`] for a page that leaves out bytes.
    #[test]
    fn salvage_of_random_damage_in_a_truncated_page() {
        use rand::{Rng, SeedableRng, rngs::StdRng};

        let index = kv_index(true);
        let sound = truncated_leaf(1024..1174, 1200, 3);
        // Damage in the tail often costs all records.
        let mut found = 0;
        for seed in 0..3000 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut p = sound.clone();
            let used = page_header_get_field(&p, PAGE_HEAP_TOP);
            for _ in 0..rng.random_range(1..5) {
                let at = match rng.random_range(0..4) {
                    0 => rng.random_range(38..130),
                    1 => rng.random_range(PAGE_TAIL - 100..16376),
                    _ => rng.random_range(94..used),
                };
                let end = (at + rng.random_range(1..60)).min(16376);
                rng.fill(&mut p[at..end]);
            }
            page_salvage_leaf(&mut p);
            page_simple_validate(&p).unwrap();
            for r in page_get_user_recs(&p).unwrap() {
                let all = usize::MAX;
                let rec = page_rec_get_offsets(&p, r, &index, all)
                    .and_then(|o| page_rec_to_owned(&p, r, o));
                found += usize::from(rec.is_ok());
            }
            for k in [0, 1100, 2000] {
                let key = kv_key(&index, k);
                let _ = page_cur_search(&p, &index, &key, PAGE_CUR_GE);
            }
        }
        assert!(found > 3000 * 40, "{found}");
    }

    /// Whatever the damage, nothing that a reader does with the page panics.
    #[rstest]
    fn salvage_of_random_damage(
        #[values(Redundant, Compact, Prefix)] format: Format,
    ) {
        use rand::{Rng, SeedableRng, rngs::StdRng};

        use crate::rem::rem0rec::{rec_copy, rec_get_offsets};
        let (sound, index) = filled(format, 0..150);
        let mut found = 0;
        for seed in 0..3000 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut p = sound.clone();
            let used = page_header_get_field(&p, PAGE_HEAP_TOP);
            for _ in 0..rng.random_range(1..5) {
                let at = match rng.random_range(0..4) {
                    0 => rng.random_range(38..130),
                    1 => rng.random_range(UNIV_PAGE_SIZE - 100..16376),
                    _ => rng.random_range(94..used),
                };
                let len = rng.random_range(1..60);
                let end = (at + len).min(UNIV_PAGE_SIZE - 8);
                rng.fill(&mut p[at..end]);
            }
            page_salvage_leaf(&mut p);
            page_simple_validate(&p).unwrap();
            for r in page_get_user_recs(&p).unwrap() {
                let ok =
                    rec_get_offsets(&p, r, &index, usize::MAX).and_then(|o| {
                        rec_copy(&mut [0; UNIV_PAGE_SIZE], 0, &p, r, &o)
                    });
                if ok.is_ok() {
                    found += 1;
                }
            }
            for k in [0, 70, 200] {
                let key = kv_key(&index, k);
                let _ = page_cur_search(&p, &index, &key, PAGE_CUR_GE);
            }
        }
        assert!(found > 3000 * 50, "{found}");
    }

    #[test]
    fn create_records_helper_builds_valid_pages() {
        for comp in [false, true] {
            let page = create_records_fmt(
                30,
                vec![
                    FieldType::String(Some("abc".into())),
                    FieldType::Int(Some(5)),
                    FieldType::StringNullable,
                ],
                comp,
            );
            assert_eq!(page.user_records().len(), 30);
            // Equal keys are allowed only in non-unique order checks:
            // page_validate requires strictly ascending records, so
            // only the structure is checked here.
            page_simple_validate(&page.frame).unwrap();
        }
        let page = create_records(0, vec![]);
        assert!(page.user_records().is_empty());
    }
}
