#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rstest::{fixture, rstest};
    use tracing::info;

    use crate::{
        dict::dict0types::Index,
        innodb::innodb0types::PageId,
        mtr::mtr0mtr::Mtr,
        page::{
            page0cur::PageCur,
            page0page::{PAGE_INFIMUM, PAGE_SUPREMUM},
        },
        rem::rem0rec::OrphanRecord,
        tests::test0utils::{
            FieldType, FieldType::Int, OwningPage, create_dtuples,
            create_dtuples_from_input_data_chunk, create_raw_page,
            create_records,
        },
    };

    struct PageCurFixture {
        page: OwningPage,
        page_cur: PageCur,
    }

    impl PageCurFixture {
        fn new() -> PageCurFixture {
            let page = create_raw_page();
            let page_cur =
                PageCur::new(Some(PAGE_INFIMUM), page.buf_block.clone());
            PageCurFixture { page, page_cur }
        }

        fn n_recs(&self) -> usize {
            self.page.with_page(|p| Ok(p.page_n_get_recs()))
        }
    }

    #[fixture]
    fn page_cur_fixture() -> PageCurFixture {
        PageCurFixture::new()
    }

    #[rstest]
    fn test_page_cur_get_rec(page_cur_fixture: PageCurFixture) {
        assert_eq!(page_cur_fixture.page_cur.page_cur_get_rec(), PAGE_INFIMUM);
        assert!(page_cur_fixture.page_cur.page_cur_is_before_first());
    }

    #[rstest]
    fn test_page_cur_insert_low(page_cur_fixture: PageCurFixture) {
        let mut mtr = Mtr::new();
        let dtuples = create_dtuples(
            1,
            vec![FieldType::String(Some("Hello World 89".to_string()))],
        );
        let dtuple = dtuples.first().unwrap();

        let index = Index::new(PageId::dummy());
        let orphan = OrphanRecord::from_dtuple(&index, dtuple, 0).unwrap();
        let rec = orphan.record().unwrap();

        assert_eq!(page_cur_fixture.n_recs(), 0);
        let new_rec = page_cur_fixture
            .page_cur
            .page_cur_insert_rec_low(&rec, &mut mtr)
            .unwrap();

        assert_eq!(page_cur_fixture.n_recs(), 1);
        let off = new_rec.expect("the record fits");
        let n_fields = page_cur_fixture
            .page
            .with_page(|p| Ok(p.rec(off)?.rec_get_n_fields()));
        assert_eq!(n_fields, 1);
    }

    #[rstest]
    fn test_page_cur_insert_multiple(mut page_cur_fixture: PageCurFixture) {
        let mut mtr = Mtr::new();

        let src = create_records(
            10,
            vec![FieldType::String(Some("Hello World 9".to_string()))],
        );

        assert_eq!(page_cur_fixture.n_recs(), 0);

        for n in 0..10 {
            let rec = src.user_record(n);
            let new_rec = page_cur_fixture
                .page_cur
                .page_cur_insert_rec_low(&rec, &mut mtr)
                .unwrap();
            assert!(new_rec.is_some());
            assert_eq!(page_cur_fixture.n_recs(), n + 1);

            page_cur_fixture.page_cur.page_cur_move_to_next().unwrap();

            let off = new_rec.unwrap();
            page_cur_fixture.page.with_page(|p| {
                let r = p.rec(off)?;
                assert_eq!(r.rec_get_n_fields(), 1);
                info!("rec={}", r);
                Ok(())
            });
        }
    }

    #[test]
    fn test_page_cur_delete_rec_single() {
        let mut mtr = Mtr::new();

        let owning_page = create_records(
            1,
            vec![FieldType::String(Some("Hello World 9".to_string()))],
        );

        assert_eq!(owning_page.with_page(|p| Ok(p.page_get_n_recs())), 1);
        let recs = owning_page.user_records();
        assert_eq!(recs.len(), 1);

        let mut page_cur =
            PageCur::new(Some(recs[0]), owning_page.buf_block.clone());

        page_cur.page_cur_delete_rec(Some(&mut mtr)).unwrap();

        assert_eq!(owning_page.with_page(|p| Ok(p.page_get_n_recs())), 0);
        assert_eq!(owning_page.user_records().len(), 0);
    }

    #[test]
    fn test_page_cur_delete_rec_multiple() {
        let mut mtr = Mtr::new();
        let index = Arc::new(Index::new(PageId::dummy()));
        let owning_page = create_records(0, vec![]);
        let mut page_cur = PageCur::new(None, owning_page.buf_block.clone());

        let limit = 700;

        for i in 0..limit {
            let dtuples = create_dtuples_from_input_data_chunk(vec![[
                FieldType::String(Some(format!("hello world {i}"))),
            ]]);

            page_cur
                .page_cur_tuple_insert(&dtuples[0], &index, 0, &mut mtr)
                .unwrap();
        }

        assert_eq!(owning_page.with_page(|p| Ok(p.page_get_n_recs())), limit);
        assert_eq!(owning_page.user_records().len(), limit);

        for rec in owning_page.user_records() {
            page_cur.page_cur_position(rec);
            page_cur.page_cur_delete_rec(Some(&mut mtr)).unwrap();
        }

        assert_eq!(owning_page.with_page(|p| Ok(p.page_get_n_recs())), 0);
        assert_eq!(owning_page.user_records().len(), 0);
    }

    #[test]
    fn test_page_cur_delete_moves_to_next_rec() {
        let limit = 47;
        let mut mtr = Mtr::new();
        let index = Arc::new(Index::new(PageId::dummy()));
        let owning_page = create_records(0, vec![]);
        let mut page_cur = PageCur::new(None, owning_page.buf_block.clone());

        for i in 0..limit {
            let dtuples = create_dtuples_from_input_data_chunk(vec![[
                FieldType::String(Some(format!(
                    "hello world {:05}",
                    limit - i
                ))),
            ]]);

            page_cur.page_cur_set_before_first();
            page_cur
                .page_cur_tuple_insert(&dtuples[0], &index, 0, &mut mtr)
                .unwrap();
        }

        page_cur.page_cur_set_before_first();
        page_cur.page_cur_move_to_next().unwrap();

        for i in 0..limit {
            page_cur.page_cur_delete_rec(Some(&mut mtr)).unwrap();

            let off = page_cur.page_cur_get_rec();
            if i < limit - 1 {
                let row_data = owning_page.with_page(|p| {
                    Ok(p.rec(off)?.rec_get_data(0).unwrap().data_or_panic())
                });
                assert_eq!(row_data, format!("hello world {:05}", i + 2))
            } else {
                // The cursor ends on the supremum.
                assert_eq!(off, PAGE_SUPREMUM);
            }
        }

        assert_eq!(owning_page.with_page(|p| Ok(p.page_get_n_recs())), 0);
    }

    #[test]
    fn test_page_cur_is_before_first() {
        let owning_page = create_records(20, vec![Int(Some(45))]);
        let mut page_cur = PageCur::new(None, owning_page.buf_block.clone());

        page_cur.page_cur_set_before_first();

        assert_eq!(page_cur.page_cur_get_rec(), PAGE_INFIMUM);
        assert!(page_cur.page_cur_is_before_first());
    }

    #[test]
    fn test_page_cur_is_after_last() {
        let owning_page = create_records(20, vec![Int(Some(45))]);
        let mut page_cur = PageCur::new(None, owning_page.buf_block.clone());

        page_cur.page_cur_set_after_last();

        assert_eq!(page_cur.page_cur_get_rec(), PAGE_SUPREMUM);
        assert!(page_cur.page_cur_is_after_last());
    }

    #[test]
    fn test_page_cur_move_prev_from_infimum_fails() {
        let owning_page = create_records(2, vec![Int(Some(1))]);
        let mut page_cur = PageCur::new(None, owning_page.buf_block.clone());

        page_cur.page_cur_set_before_first();
        assert!(page_cur.page_cur_move_to_prev().is_err());
        assert_eq!(page_cur.page_cur_get_rec(), PAGE_INFIMUM);

        page_cur.page_cur_move_to_next().unwrap();
        page_cur.page_cur_move_to_prev().unwrap();
        assert_eq!(page_cur.page_cur_get_rec(), PAGE_INFIMUM);
    }
}
