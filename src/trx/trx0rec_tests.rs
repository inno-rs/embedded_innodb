#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    use crate::{
        innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE},
        page::page0types::Unlogged,
        trx::{
            trx0rec::*,
            trx0undo::{
                TRX_UNDO_PAGE_FREE, TRX_UNDO_PAGE_HDR, TrxUndoType, UndoPage,
            },
        },
    };

    /// A fresh undo page of `undo_type` whose free pointer is `free`.
    fn page(undo_type: TrxUndoType, free: usize) -> Vec<u8> {
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        let mut v = UndoPage::new_checked(Unlogged(&mut p[..])).unwrap();
        v.init(undo_type);
        v.set_page_free(free);
        p
    }

    fn free(p: &[u8]) -> usize {
        u16::from_be_bytes([
            p[TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE],
            p[TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE + 1],
        ]) as usize
    }

    fn rec(p: &[u8], off: usize) -> &[u8] {
        let next = u16::from_be_bytes([p[off], p[off + 1]]) as usize;
        &p[off..next]
    }

    #[tokio::test]
    async fn roll_ptr_golden_bytes() {
        let r = RollPtr::new(true, 5, 0x0102_0304, 0x0506);
        let mut b = [0u8; 7];
        r.write(&mut b);
        assert_eq!(b, [0x85, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
        assert_eq!(RollPtr::read(&b), r);
        assert_eq!(r.to_u64(), 0x0085_0102_0304_0506);
        assert!(RollPtr::u64_is_insert(r.to_u64()));
        let u = RollPtr::new(false, 127, FIL_NULL_PAGE, 0xFFFF);
        assert!(!RollPtr::u64_is_insert(u.to_u64()));
        assert_eq!(RollPtr::from_u64(u.to_u64()), u);
    }

    const FIL_NULL_PAGE: u32 = 0xFFFF_FFFF;

    proptest! {
        #[test]
        fn roll_ptr_round_trip(
            ins in any::<bool>(),
            rseg in 0u8..128,
            page_no in any::<u32>(),
            off in any::<u16>(),
        ) {
            let r = RollPtr::new(ins, rseg, page_no, off);
            prop_assert_eq!(RollPtr::from_u64(r.to_u64()), r);
            let mut b = [0u8; 7];
            r.write(&mut b);
            prop_assert_eq!(RollPtr::read(&b), r);
            prop_assert!(r.to_u64() < 1 << 56);
        }
    }

    /// Regression: the old writer stored the record length (a relative
    /// offset) as `TRX_UNDO_PAGE_FREE` and as the next pointer, so the
    /// second record overwrote the page header, and it had no trailing
    /// start offset; NULL was written as `u32::MAX` truncated.
    #[tokio::test]
    async fn insert_record_golden_bytes_and_absolute_free_pointer() {
        let mut p = page(TrxUndoType::Insert, 132);
        let key = [UndoField::new(b"abc"), UndoField::null()];
        let off =
            trx_undo_page_report_insert(&mut p, 0, 11, &key).unwrap().unwrap();
        assert_eq!(off, 132);
        let end = 132 + 16;
        assert_eq!(
            &p[132..end],
            &[
                0x00, 0x94, // next = 148
                11,   // TRX_UNDO_INSERT_REC
                0x00, // undo_no 0
                0x0B, // table id 11
                0x03, b'a', b'b', b'c', // len 3 + data
                0xF0, 0xFF, 0xFF, 0xFF, 0xFF, // UNIV_SQL_NULL, 5 bytes
                0x00, 0x84, // start = 132
            ][..]
        );
        assert_eq!(free(&p), end);

        // The second record goes after the first, not over the header.
        let hdr = p[..60].to_vec();
        let off2 = trx_undo_page_report_insert(
            &mut p,
            1,
            11,
            &[UndoField::new(b"x")],
        )
        .unwrap()
        .unwrap();
        assert_eq!(off2, end);
        assert_eq!(&p[..TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE], &hdr[..42]);
        assert_eq!(free(&p), end + 9);
        let r = trx_undo_rec_parse(rec(&p, off2), 1).unwrap();
        assert_eq!(r.pars.undo_no, 1);
        assert_eq!(r.row_ref, vec![UndoField::new(b"x")]);
    }

    /// Regression: a record that does not fit returned a slice panic.
    #[tokio::test]
    async fn insert_record_on_full_page_is_reported_not_panicking() {
        let start = UNIV_PAGE_SIZE - 60;
        let mut p = page(TrxUndoType::Insert, start);
        let big = vec![7u8; 100];
        let res = trx_undo_page_report_insert(
            &mut p,
            1,
            11,
            &[UndoField::new(&big)],
        )
        .unwrap();
        assert_eq!(res, None);
        assert_eq!(free(&p), start);
        // The free pointer at the very end: no space even for the header.
        let mut p = page(TrxUndoType::Insert, UNIV_PAGE_SIZE - 8);
        assert_eq!(
            trx_undo_page_report_insert(&mut p, 1, 11, &[]).unwrap(),
            None
        );
        // Past the trailer is corruption.
        let mut p = page(TrxUndoType::Insert, UNIV_PAGE_SIZE - 1);
        assert_eq!(
            trx_undo_page_report_insert(&mut p, 1, 11, &[]),
            Err(DbErr::Corruption)
        );
        // Wrong page type.
        let mut p = page(TrxUndoType::Update, 132);
        assert_eq!(
            trx_undo_page_report_insert(&mut p, 1, 11, &[]),
            Err(DbErr::Corruption)
        );
    }

    /// The space checks are the reference's: a record ending exactly at
    /// the limit fits, one byte more does not.
    #[tokio::test]
    async fn insert_record_fits_up_to_the_safety_margin() {
        // Header: 2 + 1 + 1 + 1 = 5, field: 2-byte len + n, trailer 2.
        // The data check is left >= n with left = 16384 - ptr - 18.
        let n = 200usize;
        let limit = UNIV_PAGE_SIZE - 10 - 8;
        // ptr before the data = start + 5 + 2; it must satisfy
        // limit - ptr >= n and after the data limit - ptr' >= 2.
        let start = limit - 2 - n - 7;
        let mut p = page(TrxUndoType::Insert, start);
        assert!(
            trx_undo_page_report_insert(
                &mut p,
                0,
                1,
                &[UndoField::new(&vec![1; n])]
            )
            .unwrap()
            .is_some()
        );
        let mut p = page(TrxUndoType::Insert, start + 1);
        assert!(
            trx_undo_page_report_insert(
                &mut p,
                0,
                1,
                &[UndoField::new(&vec![1; n])]
            )
            .unwrap()
            .is_none()
        );
    }

    fn modify_rec<'a>(fields: Vec<UndoField<'a>>) -> ModifyRec<'a> {
        let ord_part = &[true, false, false, false, false, false];
        ModifyRec {
            ord_part: &ord_part[..fields.len()],
            fields,
            n_unique: 1,
            info_bits: 0,
            trx_id: 0x102,
            roll_ptr: RollPtr::new(true, 0, 6, 0x110).to_u64(),
            ord_fields: &[0],
        }
    }

    const SYS_TRX: [u8; 6] = [0, 0, 0, 0, 1, 2];
    const SYS_ROLL: [u8; 7] = [0x80, 0, 0, 0, 6, 1, 0x10];

    #[tokio::test]
    async fn update_record_golden_bytes() {
        let mut p = page(TrxUndoType::Update, 132);
        let rec_ = modify_rec(vec![
            UndoField::new(b"k1"),
            UndoField::new(&SYS_TRX),
            UndoField::new(&SYS_ROLL),
            UndoField::new(b"old"),
        ]);
        let r = trx_undo_page_report_modify(
            &mut p,
            0x200,
            3,
            0x1_0000_0005,
            &rec_,
            ModifyOp::Update(&[3]),
            UPD_NODE_NO_ORD_CHANGE,
            &mut NoExtern,
        )
        .unwrap()
        .unwrap();
        assert_eq!(r, ModifyReported { offset: 132, del_marks: false });
        let body: &[u8] = &[
            0x1C, // UPD_EXIST_REC | 1 * 16
            0x03, // undo no
            0xFF, 0x01, 0x05, // table id {1, 5}
            0x00, // info bits
            0x00, 0x00, 0x00, 0x01, 0x02, // trx id
            0xE0, 0x80, 0x00, 0x00, 0x00, 0x06, 0x01, 0x10, // roll ptr
            0x02, b'k', b'1', // row ref
            0x01, // n_updated
            0x03, 0x03, b'o', b'l', b'd', // pos 3, len 3, "old"
        ];
        let end = 132 + 2 + body.len() + 2;
        assert_eq!(&p[132..134], &(end as u16).to_be_bytes());
        assert_eq!(&p[134..end - 2], body);
        assert_eq!(&p[end - 2..end], &[0x00, 0x84]);
        assert_eq!(free(&p), end);

        let u = trx_undo_rec_parse(rec(&p, 132), 1).unwrap();
        assert_eq!(u.pars.rec_type, TRX_UNDO_UPD_EXIST_REC);
        assert_eq!(u.pars.cmpl_info, UPD_NODE_NO_ORD_CHANGE);
        assert_eq!(u.pars.undo_no, 3);
        assert_eq!(u.pars.table_id, 0x1_0000_0005);
        assert_eq!(u.trx_id, 0x102);
        assert_eq!(u.roll_ptr, rec_.roll_ptr);
        assert_eq!(u.update, vec![(3, UndoField::new(b"old"))]);
        assert_eq!(u.ord_fields, None);
        assert_eq!(u.end, end - 132 - 2);
    }

    #[tokio::test]
    async fn del_mark_record_golden_bytes() {
        let mut p = page(TrxUndoType::Update, 132);
        let mut rec_ = modify_rec(vec![
            UndoField::new(b"k1"),
            UndoField::new(&SYS_TRX),
            UndoField::new(&SYS_ROLL),
            UndoField::null(),
        ]);
        rec_.trx_id = 7;
        rec_.roll_ptr = 0;
        let r = trx_undo_page_report_modify(
            &mut p,
            9,
            0,
            11,
            &rec_,
            ModifyOp::DelMark,
            0,
            &mut NoExtern,
        )
        .unwrap()
        .unwrap();
        assert!(r.del_marks);
        let body: &[u8] = &[
            0x0E, // DEL_MARK_REC
            0x00, 0x0B, // undo no, table id
            0x00, // info bits
            0x00, 0x00, 0x00, 0x00, 0x07, // trx id
            0x00, 0x00, 0x00, 0x00, 0x00, // roll ptr
            0x02, b'k', b'1', // row ref
            0x00, 0x06, 0x00, 0x02, b'k', b'1', // ordering fields
        ];
        assert_eq!(&p[134..134 + body.len()], body);
        let u = trx_undo_rec_parse(rec(&p, 132), 1).unwrap();
        assert_eq!(u.pars.rec_type, TRX_UNDO_DEL_MARK_REC);
        assert_eq!(u.ord_fields, Some(vec![(0, UndoField::new(b"k1"))]));
        assert!(u.update.is_empty());
    }

    struct FakeBlob(Vec<u8>);

    impl ExtPrefix for FakeBlob {
        fn prefix(&mut self, local: &[u8]) -> Result<Vec<u8>, DbErr> {
            let mut v =
                local[..local.len() - BTR_EXTERN_FIELD_REF_SIZE].to_vec();
            v.extend_from_slice(&self.0);
            v.truncate(REC_MAX_INDEX_COL_LEN);
            Ok(v)
        }
    }

    #[tokio::test]
    async fn extern_fields_store_prefix_for_ordering_columns() {
        // Field 3 is an externally stored ordering column with a 10-byte
        // local prefix + 20-byte reference.
        let mut local = vec![b'L'; 10];
        local.extend_from_slice(&[0xAB; 20]);
        let mut p = page(TrxUndoType::Update, 132);
        let mut rec_ = modify_rec(vec![
            UndoField::new(b"k1"),
            UndoField::new(&SYS_TRX),
            UndoField::new(&SYS_ROLL),
            UndoField::ext(&local),
        ]);
        rec_.ord_part = &[true, false, false, true];
        rec_.ord_fields = &[0, 3];
        let r = trx_undo_page_report_modify(
            &mut p,
            0x102,
            0,
            11,
            &rec_,
            ModifyOp::Update(&[3]),
            0,
            &mut FakeBlob(vec![b'B'; 2000]),
        )
        .unwrap()
        .unwrap();
        assert!(r.del_marks);
        assert_eq!(p[134], TRX_UNDO_UPD_EXIST_REC | TRX_UNDO_UPD_EXTERN);
        let u = trx_undo_rec_parse(rec(&p, 132), 1).unwrap();
        assert!(u.pars.updated_extern);
        let (pos, f) = u.update[0];
        assert_eq!(pos, 3);
        assert!(f.ext);
        assert_eq!(f.orig_len, 30);
        let data = f.data.unwrap();
        assert_eq!(data.len(), REC_MAX_INDEX_COL_LEN + 20);
        assert_eq!(&data[..10], &[b'L'; 10]);
        assert_eq!(&data[10..REC_MAX_INDEX_COL_LEN], &[b'B'; 758][..]);
        assert_eq!(&data[REC_MAX_INDEX_COL_LEN..], &[0xAB; 20]);
        let ord = u.ord_fields.unwrap();
        assert_eq!(ord.len(), 2);
        assert_eq!(ord[1].1.data.unwrap().len(), REC_MAX_INDEX_COL_LEN + 20);

        // Not an ordering column: only the local part, length marked with
        // UNIV_EXTERN_STORAGE_FIELD.
        let mut p = page(TrxUndoType::Update, 132);
        rec_.ord_part = &[true, false, false, false];
        rec_.ord_fields = &[0];
        trx_undo_page_report_modify(
            &mut p,
            0x102,
            0,
            11,
            &rec_,
            ModifyOp::Update(&[3]),
            UPD_NODE_NO_ORD_CHANGE,
            &mut NoExtern,
        )
        .unwrap()
        .unwrap();
        let u = trx_undo_rec_parse(rec(&p, 132), 1).unwrap();
        assert_eq!(
            u.update[0].1,
            UndoField { data: Some(&local), ext: true, orig_len: 0 }
        );
    }

    /// Updating a delete-marked record of another transaction ignores the
    /// BLOB prefixes; of the same transaction it keeps them.
    #[tokio::test]
    async fn upd_del_rec_ignore_prefix() {
        let mut local = vec![b'L'; 10];
        local.extend_from_slice(&[0xAB; 20]);
        for (rec_trx, expect_prefix) in [(0x102u64, true), (0x55, false)] {
            let mut p = page(TrxUndoType::Update, 132);
            let mut rec_ = modify_rec(vec![
                UndoField::new(b"k1"),
                UndoField::new(&SYS_TRX),
                UndoField::new(&SYS_ROLL),
                UndoField::ext(&local),
            ]);
            rec_.info_bits = REC_INFO_DELETED_FLAG;
            rec_.trx_id = rec_trx;
            rec_.ord_part = &[true, false, false, true];
            trx_undo_page_report_modify(
                &mut p,
                0x102,
                0,
                11,
                &rec_,
                ModifyOp::Update(&[3]),
                UPD_NODE_NO_ORD_CHANGE,
                &mut FakeBlob(vec![b'B'; 100]),
            )
            .unwrap()
            .unwrap();
            let u = trx_undo_rec_parse(rec(&p, 132), 1).unwrap();
            assert_eq!(u.pars.rec_type, TRX_UNDO_UPD_DEL_REC);
            assert_eq!(u.info_bits, REC_INFO_DELETED_FLAG);
            assert_eq!(u.update[0].1.orig_len != 0, expect_prefix);
        }
    }

    #[tokio::test]
    async fn redo_apply_of_undo_insert_matches_the_write() {
        let mut p = page(TrxUndoType::Insert, 132);
        let mut q = p.clone();
        let off = trx_undo_page_report_insert(
            &mut p,
            5,
            77,
            &[UndoField::new(b"hello"), UndoField::new(b"w")],
        )
        .unwrap()
        .unwrap();
        let end = free(&p);
        // MLOG_UNDO_INSERT body: len, then [start + 2, end - 2).
        let len = end - off - 4;
        let mut body = (len as u16).to_be_bytes().to_vec();
        body.extend_from_slice(&p[off + 2..end - 2]);
        assert_eq!(
            trx_undo_parse_add_undo_rec(&body, Some(&mut q)).unwrap(),
            Some(body.len())
        );
        assert_eq!(p, q);
        assert_eq!(
            trx_undo_parse_add_undo_rec(&body[..3], None).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn erase_page_end() {
        let mut p = page(TrxUndoType::Insert, 1000);
        trx_undo_erase_page_end(&mut p).unwrap();
        assert!(p[1000..UNIV_PAGE_SIZE - 8].iter().all(|&b| b == 0xFF));
        assert_eq!(p[999], 0);
        assert!(p[UNIV_PAGE_SIZE - 8..].iter().all(|&b| b == 0));
    }

    #[tokio::test]
    async fn corrupt_records_are_errors() {
        assert_eq!(trx_undo_rec_parse(&[0, 0], 1), Err(DbErr::Corruption));
        // Unknown type.
        assert_eq!(
            trx_undo_rec_parse(&[0, 9, 99, 0, 0, 0, 0, 0, 0], 0).map(|_| ()),
            Err(DbErr::Corruption)
        );
        // Truncated field.
        assert_eq!(
            trx_undo_rec_parse(&[0, 9, 11, 0, 0, 5, b'a', 0, 0], 1)
                .map(|_| ()),
            Err(DbErr::Corruption)
        );
    }

    fn field_strategy() -> impl Strategy<Value = Option<Vec<u8>>> {
        prop_oneof![
            1 => Just(None),
            6 => proptest::collection::vec(any::<u8>(), 0..300).prop_map(Some),
        ]
    }

    proptest! {
        #[test]
        fn insert_records_round_trip(
            undo_no in any::<u64>(),
            table_id in any::<u64>(),
            key in proptest::collection::vec(field_strategy(), 1..4),
            start in 132usize..15000,
        ) {
            let mut p = page(TrxUndoType::Insert, start);
            let fields: Vec<UndoField<'_>> = key
                .iter()
                .map(|k| UndoField { data: k.as_deref(), ext: false, orig_len: 0 })
                .collect();
            match trx_undo_page_report_insert(&mut p, undo_no, table_id, &fields).unwrap() {
                None => prop_assert_eq!(free(&p), start),
                Some(off) => {
                    prop_assert_eq!(off, start);
                    let end = free(&p);
                    prop_assert!(end <= UNIV_PAGE_SIZE - 18);
                    prop_assert_eq!(&p[end - 2..end], &(start as u16).to_be_bytes());
                    let built = NewUndoRec::insert(undo_no, table_id, &fields).unwrap();
                    prop_assert!(built.fits(start));
                    let mut copy = page(TrxUndoType::Insert, start);
                    prop_assert_eq!(trx_undo_page_add_rec(&mut copy, &built.body).unwrap(), start);
                    prop_assert!(copy == p, "not the same bytes");
                    let r = trx_undo_rec_parse(rec(&p, off), fields.len()).unwrap();
                    prop_assert_eq!(r.end, end - off - 2);
                    prop_assert_eq!(r.pars.rec_type, TRX_UNDO_INSERT_REC);
                    prop_assert_eq!(r.pars.undo_no, undo_no);
                    prop_assert_eq!(r.pars.table_id, table_id);
                    prop_assert_eq!(r.row_ref, fields);
                    prop_assert_eq!(trx_undo_rec_get_undo_no(rec(&p, off)).unwrap(), undo_no);
                }
            }
        }

        #[test]
        fn modify_records_round_trip(
            undo_no in any::<u64>(),
            table_id in any::<u64>(),
            trx_id in 0u64..1 << 48,
            roll in 0u64..1 << 56,
            info_bits in prop_oneof![Just(0u8), Just(REC_INFO_DELETED_FLAG)],
            vals in proptest::collection::vec(field_strategy(), 3),
            del_mark in any::<bool>(),
            cmpl_info in 0u8..4,
            start in 132usize..16300,
        ) {
            let mut p = page(TrxUndoType::Update, start);
            let mut fields = vec![UndoField::new(b"pk"), UndoField::new(&SYS_TRX), UndoField::new(&SYS_ROLL)];
            fields.extend(vals.iter().map(|v| UndoField { data: v.as_deref(), ext: false, orig_len: 0 }));
            let rec_ = ModifyRec {
                n_unique: 1,
                info_bits,
                trx_id,
                roll_ptr: roll,
                ord_part: &[true, false, false, false, true, false],
                ord_fields: &[0, 4],
                fields,
            };
            let upd = [3usize, 5];
            let op = if del_mark { ModifyOp::DelMark } else { ModifyOp::Update(&upd) };
            let res = trx_undo_page_report_modify(
                &mut p, 1, undo_no, table_id, &rec_, op, cmpl_info, &mut NoExtern,
            ).unwrap();
            match res {
                None => prop_assert_eq!(free(&p), start),
                Some(r) => {
                    let built = NewUndoRec::modify(
                        1, undo_no, table_id, &rec_, op, cmpl_info, &mut NoExtern,
                    ).unwrap();
                    prop_assert_eq!(built.del_marks, r.del_marks);
                    prop_assert!(built.fits(start));
                    let mut copy = page(TrxUndoType::Update, start);
                    prop_assert_eq!(trx_undo_page_add_rec(&mut copy, &built.body).unwrap(), start);
                    prop_assert!(copy == p, "not the same bytes");
                    let u = trx_undo_rec_parse(rec(&p, r.offset), 1).unwrap();
                    prop_assert_eq!(u.end, free(&p) - r.offset - 2);
                    prop_assert_eq!(u.pars.undo_no, undo_no);
                    prop_assert_eq!(u.pars.table_id, table_id);
                    prop_assert_eq!(u.pars.cmpl_info, cmpl_info);
                    prop_assert_eq!(u.info_bits, info_bits);
                    prop_assert_eq!(u.trx_id, trx_id);
                    prop_assert_eq!(u.roll_ptr, roll);
                    prop_assert_eq!(&u.row_ref, &rec_.fields[..1]);
                    let has_ord = del_mark || cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0;
                    prop_assert_eq!(r.del_marks, has_ord);
                    if del_mark {
                        prop_assert_eq!(u.pars.rec_type, TRX_UNDO_DEL_MARK_REC);
                        prop_assert!(u.update.is_empty());
                    } else {
                        prop_assert_eq!(
                            u.pars.rec_type,
                            if info_bits != 0 { TRX_UNDO_UPD_DEL_REC } else { TRX_UNDO_UPD_EXIST_REC }
                        );
                        prop_assert_eq!(
                            u.update,
                            vec![(3, rec_.fields[3]), (5, rec_.fields[5])]
                        );
                    }
                    if has_ord {
                        prop_assert_eq!(
                            u.ord_fields.unwrap(),
                            vec![(0, rec_.fields[0]), (4, rec_.fields[4])]
                        );
                    } else {
                        prop_assert!(u.ord_fields.is_none());
                    }
                }
            }
        }
    }
}
