#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::{SyncPages, ready};
    use pretty_assertions::assert_eq;

    use crate::{
        fil::fil0types::{FIL_PAGE_TYPE, FILL_NULL, FilPageType},
        fsp::{
            fsp0fsp::fsp_validate, fsp0io::MemSpaces,
            fsp0sys::create_system_tablespace,
        },
        innodb::innodb0types::{DbErr, PageNo},
        page::page0types::be,
        trx::{
            trx0rec::{
                RollPtr, UndoField, trx_undo_page_report_insert,
                trx_undo_rec_get_undo_no, trx_undo_rec_parse,
            },
            trx0rseg::{RsegHeader, TrxRseg, trx_rseg_mem_create},
            trx0undo::*,
        },
    };

    const RSEG_PAGE: PageNo = 6;

    fn sys() -> (MemSpaces, TrxRseg) {
        let mut io = MemSpaces::new();
        io.create_space(0, 640);
        ready(create_system_tablespace(&mut io, 640)).unwrap();
        let (rseg, rec, hist) =
            trx_rseg_mem_create(&mut io, 0, 0, RSEG_PAGE).unwrap();
        assert!(rec.insert.is_empty() && rec.update.is_empty());
        assert_eq!(hist, 0);
        assert_eq!(rseg.curr_size, 1);
        assert_eq!(rseg.max_size, 0xFFFF_FFFE);
        (io, rseg)
    }

    fn slot(io: &mut MemSpaces, n: usize) -> PageNo {
        RsegHeader::new_checked(io.page_now(0, RSEG_PAGE).unwrap())
            .unwrap()
            .undo_slot(n)
    }

    /// Writes an insert undo record of a `len`-byte key.
    fn report_insert(
        io: &mut MemSpaces,
        rseg: &mut TrxRseg,
        undo: &mut TrxUndo,
        undo_no: &mut u64,
        len: usize,
    ) -> RollPtr {
        let key = vec![(*undo_no % 251) as u8; len];
        trx_undo_report(io, rseg, undo, undo_no, |page, no| {
            trx_undo_page_report_insert(page, no, 42, &[UndoField::new(&key)])
        })
        .unwrap()
    }

    /// All records of a log, first to last.
    fn walk(io: &mut MemSpaces, undo: &TrxUndo) -> Vec<(UndoRecPos, u64)> {
        let mut out = Vec::new();
        let mut cur =
            trx_undo_get_first_rec(io, 0, undo.hdr_page_no, undo.hdr_offset)
                .unwrap();
        while let Some(pos) = cur {
            let rec = trx_undo_rec_copy(io, 0, pos).unwrap();
            out.push((pos, trx_undo_rec_get_undo_no(&rec).unwrap()));
            cur = trx_undo_get_next_rec(
                io,
                0,
                pos,
                undo.hdr_page_no,
                undo.hdr_offset,
            )
            .unwrap();
        }
        out
    }

    fn walk_back(io: &mut MemSpaces, undo: &TrxUndo) -> Vec<u64> {
        let mut out = Vec::new();
        let p = undo_page(io, 0, undo.last_page_no).unwrap();
        let mut cur = p
            .last_rec(undo.hdr_page_no, undo.hdr_offset)
            .unwrap()
            .map(|offset| UndoRecPos { page_no: undo.last_page_no, offset });
        while let Some(pos) = cur {
            let rec = trx_undo_rec_copy(io, 0, pos).unwrap();
            out.push(trx_undo_rec_get_undo_no(&rec).unwrap());
            cur = trx_undo_get_prev_rec(
                io,
                0,
                pos,
                undo.hdr_page_no,
                undo.hdr_offset,
            )
            .unwrap();
        }
        out
    }

    #[test]
    fn new_insert_undo_segment_layout() {
        let (mut io, mut rseg) = sys();
        let undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            0x1234,
            Xid::NULL,
            false,
        )
        .unwrap();
        assert_eq!(undo.id, 0);
        assert_eq!(undo.hdr_offset, 86);
        assert_eq!(undo.size, 1);
        assert!(undo.empty);
        assert_eq!(rseg.curr_size, 2);
        assert_eq!(slot(&mut io, 0), undo.hdr_page_no);
        let p = undo_page(&mut io, 0, undo.hdr_page_no).unwrap();
        let b = p.as_bytes();
        assert_eq!(
            be::u16_at(b, FIL_PAGE_TYPE).unwrap(),
            FilPageType::UndoLog as u16
        );
        assert_eq!(p.undo_type().unwrap(), TrxUndoType::Insert);
        // 86 + TRX_UNDO_LOG_OLD_HDR_SIZE (no XA space: support_xa is off).
        assert_eq!(p.page_start(), 132);
        assert_eq!(p.page_free(), 132);
        assert_eq!(p.seg_state().unwrap(), TrxUndoState::Active);
        assert_eq!(p.last_log(), 86);
        assert_eq!(p.page_list().len(), 1);
        assert_eq!(p.page_list().first().page_no, undo.hdr_page_no);
        assert_eq!(
            p.page_list().first().off(),
            TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE
        );
        let h = p.log_header(86).unwrap();
        assert_eq!(h.trx_id(), 0x1234);
        assert!(h.del_marks());
        assert_eq!(h.log_start(), 132);
        assert!(!h.xid_exists());
        assert!(!h.dict_trans());
        assert_eq!(h.next_log(), 0);
        assert_eq!(h.prev_log(), 0);
        ready(fsp_validate(&mut io, 0)).unwrap();

        // With XA, the records start after the XID.
        let u2 = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            7,
            Xid::NULL,
            true,
        )
        .unwrap();
        assert_eq!(u2.id, 1);
        let p = undo_page(&mut io, 0, u2.hdr_page_no).unwrap();
        assert_eq!(p.page_free(), 86 + TRX_UNDO_LOG_XA_HDR_SIZE);
        assert_eq!(p.log_header(86).unwrap().log_start(), 272);
    }

    /// Regression: `undo_no` was never incremented. Records also span
    /// pages, and the chain reads back in both directions.
    #[test]
    fn report_assigns_undo_numbers_and_adds_pages() {
        let (mut io, mut rseg) = sys();
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .unwrap();
        let mut undo_no = 0;
        let mut ptrs = Vec::new();
        for _ in 0..200 {
            ptrs.push(report_insert(
                &mut io,
                &mut rseg,
                &mut undo,
                &mut undo_no,
                300,
            ));
        }
        assert_eq!(undo_no, 200);
        assert_eq!(undo.top_undo_no, 199);
        assert!(undo.size > 1);
        assert_eq!(rseg.curr_size, 1 + undo.size);
        assert_eq!(
            trx_undo_seg_n_pages(&mut io, 0, undo.hdr_page_no).unwrap(),
            undo.size
        );
        let pages = trx_undo_seg_pages(&mut io, 0, undo.hdr_page_no).unwrap();
        assert_eq!(*pages.last().unwrap(), undo.last_page_no);
        // Roll pointers point at the records.
        for (i, rp) in ptrs.iter().enumerate() {
            assert!(rp.is_insert);
            assert_eq!(rp.rseg_id, 0);
            let rec = trx_undo_rec_copy(
                &mut io,
                0,
                UndoRecPos { page_no: rp.page_no, offset: rp.offset as usize },
            )
            .unwrap();
            let r = trx_undo_rec_parse(&rec, 1).unwrap();
            assert_eq!(r.pars.undo_no, i as u64);
            assert_eq!(
                r.row_ref[0].data.unwrap(),
                &vec![(i % 251) as u8; 300][..]
            );
        }
        let fwd = walk(&mut io, &undo);
        assert_eq!(
            fwd.iter().map(|x| x.1).collect::<Vec<_>>(),
            (0..200).collect::<Vec<_>>()
        );
        assert_eq!(
            walk_back(&mut io, &undo),
            (0..200).rev().collect::<Vec<_>>()
        );
        // Every page but the last one had its unused end erased.
        for &pg in &pages[..pages.len() - 1] {
            let p = undo_page(&mut io, 0, pg).unwrap();
            let f = p.page_free();
            assert!(p.as_bytes()[f..16384 - 8].iter().all(|&b| b == 0xFF));
        }
        // The memory object rebuilt from the file is the same.
        let again = trx_undo_mem_create_at_db_start(
            &mut io,
            &rseg,
            undo.id,
            undo.hdr_page_no,
        )
        .unwrap();
        assert_eq!(again.last_page_no, undo.last_page_no);
        assert_eq!(again.top_page_no, undo.top_page_no);
        assert_eq!(again.top_offset, undo.top_offset);
        assert_eq!(again.top_undo_no, undo.top_undo_no);
        assert_eq!(again.size, undo.size);
        assert!(!again.empty);
        ready(fsp_validate(&mut io, 0)).unwrap();
    }

    #[test]
    fn truncate_end_frees_pages_and_records() {
        let (mut io, mut rseg) = sys();
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .unwrap();
        let mut undo_no = 0;
        for _ in 0..150 {
            report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 300);
        }
        let size_before = undo.size;
        trx_undo_truncate_end(&mut io, &mut rseg, &mut undo, 20).unwrap();
        assert!(undo.size < size_before);
        assert_eq!(rseg.curr_size, 1 + undo.size);
        let left: Vec<u64> =
            walk(&mut io, &undo).iter().map(|x| x.1).collect();
        assert_eq!(left, (0..20).collect::<Vec<_>>());
        // New records continue after the truncation point.
        undo_no = 20;
        report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 10);
        let left: Vec<u64> =
            walk(&mut io, &undo).iter().map(|x| x.1).collect();
        assert_eq!(left, (0..21).collect::<Vec<_>>());
        trx_undo_truncate_end(&mut io, &mut rseg, &mut undo, 0).unwrap();
        assert!(walk(&mut io, &undo).is_empty());
        assert_eq!(undo.size, 1);
        assert_eq!(undo.last_page_no, undo.hdr_page_no);
        ready(fsp_validate(&mut io, 0)).unwrap();
    }

    #[test]
    fn insert_undo_cache_and_reuse() {
        let (mut io, mut rseg) = sys();
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .unwrap();
        let mut undo_no = 0;
        report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 10);
        let st =
            trx_undo_set_state_at_finish(&mut io, &rseg, &mut undo).unwrap();
        assert_eq!(st, TrxUndoState::Cached);
        assert_eq!(
            undo_page(&mut io, 0, undo.hdr_page_no)
                .unwrap()
                .seg_state()
                .unwrap(),
            TrxUndoState::Cached
        );
        let hdr = undo.hdr_page_no;
        rseg.insert_undo_cached.insert(0, undo);
        let u = trx_undo_reuse_cached(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            9,
            Xid::NULL,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(u.hdr_page_no, hdr);
        assert_eq!(u.hdr_offset, 86);
        assert_eq!(u.trx_id, 9);
        assert!(u.empty);
        let p = undo_page(&mut io, 0, hdr).unwrap();
        assert_eq!(p.page_free(), 132);
        assert_eq!(p.seg_state().unwrap(), TrxUndoState::Active);
        assert_eq!(p.log_header(86).unwrap().trx_id(), 9);
        assert!(
            trx_undo_reuse_cached(
                &mut io,
                &mut rseg,
                TrxUndoType::Insert,
                9,
                Xid::NULL,
                false
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn large_insert_undo_is_freed() {
        let (mut io, mut rseg) = sys();
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .unwrap();
        let mut undo_no = 0;
        for _ in 0..100 {
            report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 300);
        }
        let st =
            trx_undo_set_state_at_finish(&mut io, &rseg, &mut undo).unwrap();
        assert_eq!(st, TrxUndoState::ToFree);
        trx_undo_seg_free(&mut io, &rseg, &undo).unwrap();
        assert_eq!(slot(&mut io, undo.id), FILL_NULL);
        ready(fsp_validate(&mut io, 0)).unwrap();
        // The slot is reused.
        let u = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            6,
            Xid::NULL,
            false,
        )
        .unwrap();
        assert_eq!(u.id, undo.id);
    }

    #[test]
    fn update_undo_reuse_appends_log_headers() {
        let (mut io, mut rseg) = sys();
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            5,
            Xid::NULL,
            false,
        )
        .unwrap();
        let hdr = undo.hdr_page_no;
        // An update undo record via the raw page: a delete mark.
        let mut undo_no = 0;
        let rec_ = crate::trx::trx0rec::ModifyRec {
            fields: vec![
                UndoField::new(b"k"),
                UndoField::new(&[0; 6]),
                UndoField::new(&[0; 7]),
            ],
            n_unique: 1,
            info_bits: 0,
            trx_id: 1,
            roll_ptr: 0,
            ord_part: vec![true, false, false],
            ord_fields: vec![0],
        };
        trx_undo_report(
            &mut io,
            &mut rseg,
            &mut undo,
            &mut undo_no,
            |p, no| {
                Ok(crate::trx::trx0rec::trx_undo_page_report_modify(
                    p,
                    5,
                    no,
                    3,
                    &rec_,
                    crate::trx::trx0rec::ModifyOp::DelMark,
                    0,
                    &mut crate::trx::trx0rec::NoExtern,
                )?
                .map(|r| r.offset))
            },
        )
        .unwrap();
        assert_eq!(
            trx_undo_set_state_at_finish(&mut io, &rseg, &mut undo).unwrap(),
            TrxUndoState::Cached
        );
        let first_end = undo_page(&mut io, 0, hdr).unwrap().page_free();
        rseg.update_undo_cached.insert(0, undo.clone());
        let u2 = trx_undo_reuse_cached(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            8,
            Xid::NULL,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(u2.hdr_offset, first_end);
        {
            let p = undo_page(&mut io, 0, hdr).unwrap();
            assert_eq!(p.last_log(), first_end);
            let h1 = p.log_header(86).unwrap();
            assert_eq!(h1.next_log(), first_end);
            let h2 = p.log_header(first_end).unwrap();
            assert_eq!(h2.prev_log(), 86);
            assert_eq!(h2.trx_id(), 8);
            assert_eq!(p.page_start(), first_end + TRX_UNDO_LOG_OLD_HDR_SIZE);
            // The first log ends where the second header starts.
            assert_eq!(p.get_end(hdr, 86).unwrap(), first_end);
            assert_eq!(p.first_rec(hdr, first_end).unwrap(), None);
        }
        // The old log's record is still readable through its header.
        assert_eq!(walk(&mut io, &undo).len(), 1);
        // Discarding the new, empty log restores the page.
        undo_page_mut(&mut io, 0, hdr)
            .unwrap()
            .discard_latest_update_undo()
            .unwrap();
        let p = undo_page(&mut io, 0, hdr).unwrap();
        assert_eq!(p.last_log(), 86);
        assert_eq!(p.page_free(), first_end);
        assert_eq!(p.page_start(), 132);
        assert_eq!(p.seg_state().unwrap(), TrxUndoState::Cached);
        assert_eq!(p.log_header(86).unwrap().next_log(), 0);
    }

    #[test]
    fn truncate_start_frees_purged_pages() {
        let (mut io, mut rseg) = sys();
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .unwrap();
        let mut undo_no = 0;
        for _ in 0..150 {
            report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 300);
        }
        // Pretend the log is in the history list.
        let size = undo.size;
        RsegHeader::new_checked(io.page_raw(0, RSEG_PAGE).unwrap())
            .unwrap()
            .set_history_size(size);
        let all = walk(&mut io, &undo);
        // Records < limit on whole pages go; the header page is emptied.
        let limit = 120;
        let keep_page = all.iter().find(|x| x.1 == limit).unwrap().0.page_no;
        trx_undo_truncate_start(
            &mut io,
            &mut rseg,
            undo.hdr_page_no,
            undo.hdr_offset,
            limit,
        )
        .unwrap();
        let left = walk(&mut io, &undo);
        let expect: Vec<_> = all
            .iter()
            .skip_while(|x| x.0.page_no != keep_page)
            .copied()
            .collect();
        assert_eq!(left, expect);
        assert!(left.first().unwrap().1 < limit);
        assert_ne!(keep_page, undo.hdr_page_no);
        assert_eq!(left.last().unwrap().1, 149);
        let freed =
            size - trx_undo_seg_n_pages(&mut io, 0, undo.hdr_page_no).unwrap();
        assert!(freed > 0);
        let hist = RsegHeader::new_checked(io.page_now(0, RSEG_PAGE).unwrap())
            .unwrap()
            .history_size();
        assert_eq!(hist, size - freed);
        // limit 0 does nothing.
        trx_undo_truncate_start(
            &mut io,
            &mut rseg,
            undo.hdr_page_no,
            undo.hdr_offset,
            0,
        )
        .unwrap();
        assert_eq!(walk(&mut io, &undo), left);
        ready(fsp_validate(&mut io, 0)).unwrap();
    }

    #[test]
    fn prepare_writes_xid_and_restart_reads_it() {
        let (mut io, mut rseg) = sys();
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            true,
        )
        .unwrap();
        let mut xid = Xid {
            format_id: 1,
            gtrid_length: 3,
            bqual_length: 2,
            ..Xid::NULL
        };
        xid.data[..5].copy_from_slice(b"abcde");
        trx_undo_set_state_at_prepare(&mut io, &mut undo, xid).unwrap();
        let (r, rec, _) =
            trx_rseg_mem_create(&mut io, 0, 0, RSEG_PAGE).unwrap();
        assert_eq!(rec.insert.len(), 1);
        assert_eq!(rec.insert[0].state, TrxUndoState::Prepared);
        assert_eq!(rec.insert[0].xid, xid);
        assert_eq!(r.insert_undo_list, vec![undo.id]);
        assert_eq!(r.curr_size, 2);
    }

    #[test]
    fn mark_as_dict_operation() {
        let (mut io, mut rseg) = sys();
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .unwrap();
        trx_undo_mark_as_dict_operation(&mut io, &mut undo, 0x77).unwrap();
        let p = undo_page(&mut io, 0, undo.hdr_page_no).unwrap();
        let h = p.log_header(undo.hdr_offset).unwrap();
        assert!(h.dict_trans());
        assert_eq!(h.table_id(), 0x77);
    }

    #[test]
    fn rseg_full_and_out_of_slots() {
        let (mut io, mut rseg) = sys();
        rseg.max_size = rseg.curr_size;
        assert_eq!(
            trx_undo_create(
                &mut io,
                &mut rseg,
                TrxUndoType::Insert,
                5,
                Xid::NULL,
                false
            ),
            Err(DbErr::OutOfFileSpace)
        );
        rseg.max_size = u32::MAX;
        {
            let mut h =
                RsegHeader::new_checked(io.page_raw(0, RSEG_PAGE).unwrap())
                    .unwrap();
            for i in 0..crate::trx::trx0rseg::TRX_RSEG_N_SLOTS {
                h.set_undo_slot(i, 1);
            }
        }
        let before = rseg.curr_size;
        assert_eq!(
            trx_undo_create(
                &mut io,
                &mut rseg,
                TrxUndoType::Insert,
                5,
                Xid::NULL,
                false
            ),
            Err(DbErr::TooManyConcurrentTrxs)
        );
        assert_eq!(rseg.curr_size, before);
    }
}
