#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rand::{
        SeedableRng,
        prelude::{SliceRandom, StdRng},
    };
    use rstest::{fixture, rstest};
    use tracing::info;

    use crate::{
        buf::buf0checksum::buf_calc_page_new_checksum,
        dict::dict0types::Index,
        fil::fil0types::{FIL_PAGE_NEXT, FIL_PAGE_PREV, FIL_PAGE_SPACE_ID},
        innodb::innodb0types::{DbErr, PageId, TrxId, UNIV_PAGE_SIZE},
        mach::mach0data::{mach_read_from_4, mach_write_to_4},
        page::{page0page::*, page0types::Page},
        rem::rem0rec::RecordFieldData,
        tests::test0utils::{FieldType, OwningPage, create_records},
    };

    /// An empty index page in a plain buffer.
    struct PageFixture {
        buf: Vec<u8>,
    }

    impl PageFixture {
        fn new() -> PageFixture {
            let index = Index::new(PageId { space_id: 0, page_no: 0 });
            let mut buf = vec![0u8; UNIV_PAGE_SIZE];
            IndexPage::page_create(
                Page::new_checked(&mut buf[..]).unwrap(),
                &index,
            )
            .unwrap();
            PageFixture { buf }
        }

        fn page(&self) -> IndexPage<&[u8]> {
            IndexPage::new_checked(&self.buf[..]).unwrap()
        }

        fn page_mut(&mut self) -> IndexPage<&mut [u8]> {
            IndexPage::new_checked(&mut self.buf[..]).unwrap()
        }
    }

    #[fixture]
    fn page_fixture() -> PageFixture {
        PageFixture::new()
    }

    fn foo_page(n: usize) -> OwningPage {
        create_records(n, vec![FieldType::String(Some("foo".to_string()))])
    }

    #[rstest]
    fn test_page_create(page_fixture: PageFixture) {
        let page = page_fixture.page();

        let infimum_rec = page.page_get_infimum_rec();
        let supremum_rec = page.page_get_supremum_rec();
        assert_eq!(infimum_rec, PAGE_INFIMUM);
        assert_eq!(supremum_rec, PAGE_SUPREMUM);

        let extract_data = |off: usize| -> String {
            match page.rec(off).unwrap().rec_get_data(0).unwrap() {
                RecordFieldData::Data(d) => d,
                RecordFieldData::SqlNullData() => {
                    panic!("SQL NULL DATA");
                }
            }
        };

        assert_eq!(extract_data(infimum_rec), "infimum\0");
        info!("{:?}", page.rec(supremum_rec).unwrap().rec_get_n_fields());
        assert_eq!(extract_data(supremum_rec), "supremum\0");

        assert_eq!(page.page_header_get_field(PAGE_N_DIR_SLOTS), 2);
        assert_eq!(
            page.page_header_get_field(PAGE_HEAP_TOP),
            PAGE_SUPREMUM_END
        );
        assert_eq!(page.page_dir_get_n_heap(), PAGE_HEAP_NO_USER_LOW);
        assert_eq!(page.page_header_get_field(PAGE_FREE), 0);
        assert_eq!(page.page_header_get_field(PAGE_GARBAGE), 0);
        assert_eq!(page.page_header_get_field(PAGE_LAST_INSERT), 0);
        assert_eq!(
            page.page_header_get_field(PAGE_DIRECTION),
            PAGE_NO_DIRECTION
        );
        assert_eq!(page.page_header_get_field(PAGE_N_DIRECTION), 0);
        assert_eq!(page.page_header_get_field(PAGE_N_RECS), 0);
        assert_eq!(page.page_get_max_trx_id(), TrxId(0));

        // The directory slots point at infimum and supremum.
        assert_eq!(page.page_dir_slot_get_rec(0).unwrap(), infimum_rec);
        assert_eq!(page.page_dir_slot_get_rec(1).unwrap(), supremum_rec);

        // Next offsets of the infimum and supremum records.
        let infimum = page.rec(infimum_rec).unwrap();
        let supremum = page.rec(supremum_rec).unwrap();
        assert_eq!(infimum.rec_get_next_offs(), PAGE_SUPREMUM);
        assert_eq!(supremum.rec_get_next_offs(), 0);

        // Heap numbers of the infimum and supremum records.
        assert_eq!(infimum.rec_get_heap_no(), 0);
        assert_eq!(supremum.rec_get_heap_no(), 1);

        assert_eq!(page.page_header_get_field(PAGE_FREE), 0);
    }

    /// Golden bytes: the header fields are big-endian at their 1.0.6
    /// offsets.
    #[rstest]
    fn test_page_header_is_big_endian(mut page_fixture: PageFixture) {
        {
            let mut page = page_fixture.page_mut();
            page.page_header_set_field(PAGE_N_RECS, 0x0102);
            page.page_set_max_trx_id(TrxId(0x0102_0304_0506_0708));
        }
        let b = &page_fixture.buf;
        let n_recs = PAGE_HEADER + PAGE_N_RECS;
        assert_eq!(&b[n_recs..n_recs + 2], &[0x01, 0x02]);
        let trx = PAGE_HEADER + PAGE_MAX_TRX_ID;
        assert_eq!(
            &b[trx..trx + 8],
            &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]
        );
        // Two directory slots, big-endian.
        let n_slots = PAGE_HEADER + PAGE_N_DIR_SLOTS;
        assert_eq!(&b[n_slots..n_slots + 2], &[0x00, 0x02]);
    }

    #[test]
    fn test_index_page_new_checked_rejects_corruption() {
        // A zeroed page has no directory slots.
        let zero = vec![0u8; UNIV_PAGE_SIZE];
        assert!(matches!(
            IndexPage::new_checked(&zero[..]),
            Err(DbErr::Corruption)
        ));

        // A short buffer is not a page.
        let short = [0u8; 100];
        assert!(IndexPage::new_checked(&short[..]).is_err());

        // A heap top past the directory.
        let mut fixture = PageFixture::new();
        fixture
            .page_mut()
            .page_header_set_field(PAGE_HEAP_TOP, UNIV_PAGE_SIZE - 1);
        assert!(matches!(
            IndexPage::new_checked(&fixture.buf[..]),
            Err(DbErr::Corruption)
        ));
    }

    #[test]
    fn test_index_page_next_rejects_out_of_page_offset() {
        let mut fixture = PageFixture::new();
        fixture
            .page_mut()
            .rec_mut(PAGE_INFIMUM)
            .unwrap()
            .rec_set_next_offs(UNIV_PAGE_SIZE - 1);
        assert!(fixture.page().next(PAGE_INFIMUM).is_err());
    }

    #[rstest]
    fn test_page_get_n_recs(page_fixture: PageFixture) {
        assert_eq!(page_fixture.page().page_n_get_recs(), 0);
    }

    #[rstest]
    fn test_page_get_next_record(page_fixture: PageFixture) {
        let page = page_fixture.page();

        let infimum_rec = page.page_get_infimum_rec();
        let supremum_rec = page.next(infimum_rec).unwrap().unwrap();

        assert!(page.page_rec_is_infimum(infimum_rec));
        assert!(page.page_rec_is_supremum(supremum_rec));
        assert_eq!(page.next(supremum_rec).unwrap(), None);
    }

    #[test]
    fn test_page_dir_get_nth_slot() {
        let mut expected = UNIV_PAGE_SIZE - PAGE_DIR - PAGE_DIR_SLOT_SIZE;
        for i in 0..100 {
            assert_eq!(expected, page_dir_get_nth_slot(i));
            expected -= PAGE_DIR_SLOT_SIZE;
        }
    }

    #[rstest]
    fn test_page_rec_is_user_record(page_fixture: PageFixture) {
        let page = page_fixture.page();
        assert!(!page.page_rec_is_user_rec(PAGE_INFIMUM));
        assert!(!page.page_rec_is_user_rec(PAGE_SUPREMUM));
    }

    #[rstest]
    fn test_page_set_max_trx_id(mut page_fixture: PageFixture) {
        let max_trx_id: TrxId = TrxId(2352325);
        page_fixture.page_mut().page_set_max_trx_id(max_trx_id);
        assert_eq!(page_fixture.page().page_get_max_trx_id(), max_trx_id);
    }

    #[rstest]
    fn test_page_set_header_field(mut page_fixture: PageFixture) {
        let fields = [
            (PAGE_N_DIR_SLOTS, 42),
            (PAGE_HEAP_TOP, 44),
            (PAGE_FREE, 47),
            (PAGE_GARBAGE, 48),
            (PAGE_LAST_INSERT, 54),
            (PAGE_DIRECTION, 56),
            (PAGE_N_DIRECTION, 58),
            (PAGE_N_RECS, 60),
            (PAGE_MAX_TRX_ID, 62),
            (PAGE_LEVEL, 64),
            (PAGE_INDEX_ID, 66),
        ];
        let mut page = page_fixture.page_mut();
        for (field, value) in fields {
            page.page_header_set_field(field, value);
            assert_eq!(page.page_header_get_field(field), value);
        }

        page.page_dir_set_n_heap(46);
        assert_eq!(page.page_dir_get_n_heap(), 46);
    }

    #[test]
    fn test_page_dir_calc_reserved_space() {
        assert_eq!(page_dir_calc_reserved_space(1), 1);
        assert_eq!(page_dir_calc_reserved_space(100), 50);
    }

    #[test]
    fn test_page_get_free_space_of_empty() {
        assert_eq!(16247, page_get_free_space_of_empty());
    }

    #[test]
    fn test_page_data_calc_checksum() {
        let page = [0u8; UNIV_PAGE_SIZE];
        // 1.0.6 new-formula checksum of an all-zero page (0x5DEFCC00).
        assert_eq!(1_575_996_416, buf_calc_page_new_checksum(&page));
    }

    #[rstest]
    fn test_page_get_max_insert_size(page_fixture: PageFixture) {
        assert_eq!(page_fixture.page().page_get_max_insert_size(1), 16246);
    }

    #[test]
    fn test_page_get_middle_rec_on_empty_page() {
        let owning_page = create_records(0, vec![]);
        assert!(owning_page.with_page(|p| p.page_get_middle_rec()).is_none());
    }

    #[test]
    fn test_page_fil_factor_on_empty_page() {
        let owning_page = create_records(0, vec![]);
        assert_eq!(
            owning_page.with_page(|p| Ok(p.page_get_current_fill_factor())),
            0
        );
    }

    #[test]
    fn test_page_fil_factor_on_non_empty_page() {
        let owning_page = create_records(
            100,
            vec![FieldType::String(Some("hello world!".to_string()))],
        );
        assert_eq!(
            owning_page.with_page(|p| Ok(p.page_get_current_fill_factor())),
            12
        );
    }

    #[test]
    fn test_page_get_middle_rec_on_page_with_2_rec() {
        let owning_page = foo_page(2);
        assert!(owning_page.with_page(|p| p.page_get_middle_rec()).is_some());
    }

    #[test]
    fn test_page_move_rec_list_end() {
        let n_recs = 30;
        let index = Index::new(PageId::dummy());
        for i in 0..n_recs {
            let src_owning_page = foo_page(n_recs);
            let dest_owning_page = create_records(0, vec![]);

            let rec = src_owning_page.user_records()[i];
            assert_eq!(src_owning_page.user_records().len(), n_recs);

            {
                let mut src_g = src_owning_page.buf_block.write().unwrap();
                let mut dst_g = dest_owning_page.buf_block.write().unwrap();
                let mut src =
                    IndexPage::new_checked(src_g.bytes_mut()).unwrap();
                let mut dst =
                    IndexPage::new_checked(dst_g.bytes_mut()).unwrap();
                page_move_rec_list_end(&mut src, &mut dst, rec, &index)
                    .unwrap();
            }

            assert_eq!(src_owning_page.user_records().len(), i);
            assert_eq!(dest_owning_page.user_records().len(), n_recs - i);
        }
    }

    #[test]
    fn test_page_copy_rec_list_start() {
        let n_recs = 20;
        let index = Index::new(PageId::dummy());
        for i in 0..n_recs {
            let src_owning_page = foo_page(n_recs);
            let dest_owning_page = create_records(0, vec![]);
            let rec = src_owning_page.user_records()[i];

            {
                let src_g = src_owning_page.buf_block.read().unwrap();
                let mut dst_g = dest_owning_page.buf_block.write().unwrap();
                let src = IndexPage::new_checked(src_g.bytes()).unwrap();
                let mut dst =
                    IndexPage::new_checked(dst_g.bytes_mut()).unwrap();
                page_copy_rec_list_start(&src, &mut dst, rec, &index).unwrap();
            }

            // The records before `rec` are copied; the source is unchanged.
            assert_eq!(dest_owning_page.user_records().len(), i);
            assert_eq!(src_owning_page.user_records().len(), n_recs);
        }
    }

    #[test]
    fn test_page_delete_rec_list_start() {
        let n_recs = 30;
        for i in 0..n_recs {
            let owning_page = foo_page(n_recs);
            let rec = owning_page.user_records()[i];

            assert_eq!(owning_page.user_records().len(), n_recs);

            // The record `rec` itself is kept.
            owning_page.with_page_mut(|p| p.page_delete_rec_list_start(rec));

            assert_eq!(owning_page.user_records().len(), n_recs - i);
        }
    }

    #[test]
    fn test_page_delete_rec_list_start_when_rec_points_to_supremum() {
        let n_recs = 45;
        let owning_page = foo_page(n_recs);
        assert_eq!(owning_page.user_records().len(), n_recs);

        owning_page
            .with_page_mut(|p| p.page_delete_rec_list_start(PAGE_SUPREMUM));

        assert_eq!(owning_page.user_records().len(), 0);
    }

    #[test]
    fn test_page_delete_rec_list_start_when_rec_points_to_infimum() {
        let n_recs = 45;
        let owning_page = foo_page(n_recs);
        assert_eq!(owning_page.user_records().len(), n_recs);

        owning_page
            .with_page_mut(|p| p.page_delete_rec_list_start(PAGE_INFIMUM));

        assert_eq!(owning_page.user_records().len(), n_recs);
    }

    #[test]
    fn test_page_n_owned() {
        let owning_page = foo_page(100);

        owning_page.with_page(|page| {
            let n_slots = page.page_dir_get_n_slots();
            // The first slot is the infimum, the last the supremum.
            let mut slot_recs = (1..n_slots - 1)
                .map(|slot| page.page_dir_slot_get_rec(slot))
                .collect::<Result<Vec<_>, _>>()?;

            let mut n_owned_recs = vec![];
            for off in page.page_get_user_records()? {
                if page.rec(off)?.rec_get_n_owned() != 0 {
                    n_owned_recs.push(off);
                }
            }

            slot_recs.sort();
            n_owned_recs.sort();
            assert_eq!(slot_recs, n_owned_recs);
            Ok(())
        });
    }

    /* START PAGE DIRECTORY TESTS */

    #[rstest]
    fn test_page_dir_add_slot(mut page_fixture: PageFixture) {
        let mut page = page_fixture.page_mut();

        assert_eq!(2, page.page_dir_get_n_slots());

        page.page_dir_add_slot(1).unwrap();
        assert_eq!(3, page.page_dir_get_n_slots());

        page.page_dir_add_slot(0).unwrap();
        assert_eq!(4, page.page_dir_get_n_slots());

        page.page_dir_add_slot(3).unwrap();
        assert_eq!(5, page.page_dir_get_n_slots());
    }

    #[rstest]
    fn test_page_dir_find_owner_slot_on_empty_page(page_fixture: PageFixture) {
        let page = page_fixture.page();
        assert_eq!(page.page_dir_find_owner_slot(PAGE_INFIMUM).unwrap(), 0);
        assert_eq!(page.page_dir_find_owner_slot(PAGE_SUPREMUM).unwrap(), 1);
    }

    #[test]
    fn test_page_dir_find_owner_slot_with_multiple_records() {
        let mut rng = StdRng::seed_from_u64(42);

        let mut range: Vec<usize> = (1..=200).collect();
        range.shuffle(&mut rng);
        let result: Vec<usize> = range.into_iter().take(10).collect();

        for total_records in result {
            let owning_page = foo_page(total_records);

            owning_page.with_page(|page| {
                let mut slot_map = HashMap::<SlotId, Vec<usize>>::new();
                for off in page.page_get_user_records()? {
                    let slot_id = page.page_dir_find_owner_slot(off)?;
                    slot_map.entry(slot_id).or_default().push(off);
                }

                let mut recs: Vec<usize> =
                    slot_map.into_values().flatten().collect();
                assert_eq!(recs.len(), total_records);
                recs.sort();

                let mut user_recs = page.page_get_user_records()?;
                user_recs.sort();

                assert_eq!(recs, user_recs);
                Ok(())
            });
        }
    }

    #[rstest]
    fn test_page_directory_on_empty_page(page_fixture: PageFixture) {
        let page = page_fixture.page();

        assert_eq!(2, page.page_dir_get_n_slots());

        let rec = page.page_dir_slot_get_rec(0).unwrap();
        assert!(page.page_rec_is_infimum(rec));
        assert_eq!(page.page_dir_find_owner_slot(rec).unwrap(), 0);

        let rec = page.page_dir_slot_get_rec(1).unwrap();
        assert!(page.page_rec_is_supremum(rec));
        assert_eq!(page.page_dir_find_owner_slot(rec).unwrap(), 1);
    }

    #[test]
    fn test_page_directory_slot_size() {
        // With 7 records the supremum owns 8: no split.
        for (n, slots) in [(7, 2), (11, 3), (20, 6)] {
            let owning_page = foo_page(n);
            assert_eq!(
                owning_page.with_page(|p| Ok(p.page_dir_get_n_slots())),
                slots
            );
        }
    }

    /* END PAGE DIRECTORY TESTS */

    /* START PAGE VALIDATION TESTS */

    #[rstest]
    fn test_page_validate(page_fixture: PageFixture) {
        assert!(page_fixture.page().page_validate());
    }

    #[test]
    fn test_page_validate_with_records() {
        let owning_page = create_records(
            20,
            vec![FieldType::String(Some("test validation".to_string()))],
        );
        assert!(owning_page.with_page(|p| Ok(p.page_validate())));
    }

    /* END PAGE VALIDATION TESTS */

    /* START PAGE REORGANIZE TESTS */

    #[rstest]
    fn test_page_get_max_insert_size_after_reorganize(
        page_fixture: PageFixture,
    ) {
        let size =
            page_fixture.page().page_get_max_insert_size_after_reorganize(0);
        assert_eq!(size, page_get_free_space_of_empty());
    }

    #[test]
    fn test_page_get_max_insert_size_after_reorganize_with_records() {
        let owning_page = create_records(
            10,
            vec![FieldType::String(Some("reorganize test".to_string()))],
        );
        let size = owning_page.with_page(|p| {
            let n_recs = p.page_get_user_records()?.len();
            Ok(p.page_get_max_insert_size_after_reorganize(n_recs))
        });

        assert!(size < page_get_free_space_of_empty());
        assert!(size > 0);
    }

    /* END PAGE REORGANIZE TESTS */

    #[test]
    fn test_page_rec_needs_ext() {
        assert!(!page_rec_needs_ext(100));
        assert!(page_rec_needs_ext(UNIV_PAGE_SIZE / 2));
    }

    /* START PAGE NAVIGATION TESTS */

    #[rstest]
    fn test_page_get_prev_next_page(mut page_fixture: PageFixture) {
        {
            let page = page_fixture.page();
            assert_eq!(page.get_prev_page(), 0);
            assert_eq!(page.get_next_page(), 0);
        }

        // Golden bytes: written big-endian at the FIL offsets.
        mach_write_to_4(&mut page_fixture.buf[FIL_PAGE_PREV..], 123);
        mach_write_to_4(&mut page_fixture.buf[FIL_PAGE_NEXT..], 456);
        {
            let page = page_fixture.page();
            assert_eq!(page.get_prev_page(), 123);
            assert_eq!(page.get_next_page(), 456);
        }

        {
            let mut page = page_fixture.page_mut();
            page.set_prev_page(7);
            page.set_next_page(0x0102_0304);
        }
        assert_eq!(
            &page_fixture.buf[FIL_PAGE_PREV..FIL_PAGE_PREV + 4],
            &[0, 0, 0, 7]
        );
        assert_eq!(
            &page_fixture.buf[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4],
            &[1, 2, 3, 4]
        );
    }

    /* END PAGE NAVIGATION TESTS */

    #[rstest]
    fn test_page_space_id(mut page_fixture: PageFixture) {
        mach_write_to_4(&mut page_fixture.buf[FIL_PAGE_SPACE_ID..], 42);
        assert_eq!(page_fixture.page().page_get_space_id(), 42);
        assert_eq!(
            mach_read_from_4(&page_fixture.buf[FIL_PAGE_SPACE_ID..]),
            42
        );
    }

    #[rstest]
    fn test_page_fil_offset(mut page_fixture: PageFixture) {
        page_fixture.page_mut().page_mut().set_page_no(789);
        assert_eq!(page_fixture.page().page_get_fil_offset(), 789);
    }

    #[test]
    fn test_page_get_fill_factor_after_insert() {
        let owning_page = create_records(
            10,
            vec![FieldType::String(Some("fill factor test".to_string()))],
        );
        owning_page.with_page(|page| {
            let factor1 = page.page_get_fill_factor_after_insert(100);
            let factor2 = page.page_get_fill_factor_after_insert(500);

            // The fill factor grows with the insert size.
            assert!(factor2 > factor1);

            let current_factor = page.page_get_current_fill_factor();
            assert!(factor1 > current_factor);
            assert!(factor2 > current_factor);
            Ok(())
        });
    }

    #[rstest]
    fn test_page_is_leaf(mut page_fixture: PageFixture) {
        let mut page = page_fixture.page_mut();

        // A new page is a leaf (level 0).
        assert!(page.page_is_leaf());

        page.page_header_set_field(PAGE_LEVEL, 1);
        assert!(!page.page_is_leaf());
    }

    #[rstest]
    fn test_page_mem_alloc_heap(mut page_fixture: PageFixture) {
        let mut page = page_fixture.page_mut();

        let initial_heap_top = page.page_header_get_field(PAGE_HEAP_TOP);
        let initial_heap_no = page.page_dir_get_n_heap();

        let need = 100;
        let offset = page.page_mem_alloc_heap(need).expect("room on page");
        assert_eq!(offset, initial_heap_top);
        assert_eq!(
            page.page_header_get_field(PAGE_HEAP_TOP),
            initial_heap_top + need
        );
        assert_eq!(page.page_dir_get_n_heap(), initial_heap_no + 1);

        // More than the page can hold.
        assert!(page.page_mem_alloc_heap(UNIV_PAGE_SIZE * 2).is_none());
    }

    #[test]
    fn test_page_dir_split_slot() {
        let owning_page = create_records(
            9,
            vec![FieldType::String(Some("split slot test".to_string()))],
        );
        owning_page.with_page_mut(|page| {
            let initial_slots = page.page_dir_get_n_slots();

            let mut slot_to_split = 0;
            for slot in 1..initial_slots {
                if page.page_dir_get_n_owned(slot)? > 0 {
                    slot_to_split = slot;
                    break;
                }
            }

            page.page_dir_set_n_owned(
                slot_to_split,
                PAGE_DIR_SLOT_MAX_N_OWNED + 1,
            )?;
            page.page_dir_split_slot(slot_to_split)?;

            assert_eq!(page.page_dir_get_n_slots(), initial_slots + 1);
            assert!(page.page_dir_get_n_owned(slot_to_split)? > 0);
            assert!(page.page_dir_get_n_owned(slot_to_split + 1)? > 0);
            Ok(())
        });
    }

    #[rstest]
    fn test_page_dir_set_n_owned(mut page_fixture: PageFixture) {
        let mut page = page_fixture.page_mut();
        for slot in 0..page.page_dir_get_n_slots() {
            let initial_n_owned = page.page_dir_get_n_owned(slot).unwrap();
            page.page_dir_set_n_owned(slot, 5).unwrap();
            assert_eq!(page.page_dir_get_n_owned(slot).unwrap(), 5);
            page.page_dir_set_n_owned(slot, initial_n_owned).unwrap();
        }
    }

    /// ON_DISK.md section 10 row 1: the REDUNDANT system records sit at
    /// the 1.0.6 offsets (PAGE_DATA = 94, infimum origin 101, supremum
    /// origin 116, heap top 125).
    #[test]
    fn test_page_layout_offsets_match_1_0_6() {
        assert_eq!(PAGE_DATA, 94);
        assert_eq!(PAGE_INFIMUM, 101);
        assert_eq!(PAGE_SUPREMUM, 116);
        assert_eq!(PAGE_SUPREMUM_END, 125);

        let fixture = PageFixture::new();
        let b = &fixture.buf;
        // Infimum next pointer (absolute, big-endian) -> supremum.
        assert_eq!(&b[PAGE_INFIMUM - 2..PAGE_INFIMUM], &[0x00, 116]);
        let heap_top = PAGE_HEADER + PAGE_HEAP_TOP;
        assert_eq!(&b[heap_top..heap_top + 2], &[0x00, 125]);
    }

    /// ON_DISK.md section 10 rows 23-26: page_create writes the 1.0.6
    /// page type, system record data, direction and last-insert values.
    #[test]
    fn test_page_create_matches_1_0_6() {
        use crate::fil::fil0types::{FIL_PAGE_TYPE, FilPageType};

        // Dirty frame: page_create must zero what 1.0.6 zeroes.
        let index = Index::new(PageId::dummy());
        let mut buf = vec![0xAAu8; UNIV_PAGE_SIZE];
        IndexPage::page_create(
            Page::new_checked(&mut buf[..]).unwrap(),
            &index,
        )
        .unwrap();

        assert_eq!(
            &buf[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2],
            &(FilPageType::Index as u16).to_be_bytes()
        );
        assert_eq!(&buf[PAGE_INFIMUM..PAGE_INFIMUM + 8], b"infimum\0");
        assert_eq!(&buf[PAGE_SUPREMUM..PAGE_SUPREMUM + 9], b"supremum\0");

        let h = |f: usize| &buf[PAGE_HEADER + f..PAGE_HEADER + f + 2];
        assert_eq!(h(PAGE_LAST_INSERT), &[0, 0]);
        assert_eq!(h(PAGE_DIRECTION), &[0, 5]);
        assert_eq!(h(PAGE_N_DIRECTION), &[0, 0]);
        assert_eq!((PAGE_LEFT, PAGE_NO_DIRECTION), (1, 5));

        // The heap between the supremum and the directory is zeroed.
        let dir_start = UNIV_PAGE_SIZE - PAGE_DIR - 2 * PAGE_DIR_SLOT_SIZE;
        assert!(buf[PAGE_SUPREMUM_END..dir_start].iter().all(|&b| b == 0));
    }
}
