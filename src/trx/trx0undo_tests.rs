#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use pretty_assertions::assert_eq;

    use crate::{
        fil::fil0types::{FIL_PAGE_TYPE, FILL_NULL, FilPageType},
        fsp::{
            fsp0fsp::fsp_validate, fsp0io::MemSpaces,
            fsp0sys::create_system_tablespace,
        },
        innodb::innodb0types::{DbErr, PageNo},
        mtr::mtr0mtr::MtrPage,
        page::page0types::{PageWrite, be},
        trx::{
            trx0rec::{
                RollPtr, UndoField, trx_undo_page_report_insert,
                trx_undo_rec_get_undo_no, trx_undo_rec_parse,
            },
            trx0rseg::{RsegHeader, TrxRseg, trx_rseg_mem_create},
            trx0sys::{RsegSlot, TrxSysHeader},
            trx0undo::*,
        },
    };

    const RSEG_PAGE: PageNo = 6;

    async fn sys() -> (MemSpaces, TrxRseg) {
        let mut io = MemSpaces::new();
        io.create_space(0, 640);
        create_system_tablespace(&mut io, 640).await.unwrap();
        let (rseg, rec, hist) =
            trx_rseg_mem_create(&mut io, 0, 0, RSEG_PAGE).await.unwrap();
        assert!(rec.insert.is_empty() && rec.update.is_empty());
        assert_eq!(hist, 0);
        assert_eq!(rseg.curr_size, 1);
        assert_eq!(rseg.max_size, 0xFFFF_FFFE);
        (io, rseg)
    }

    async fn slot(io: &mut MemSpaces, n: usize) -> PageNo {
        RsegHeader::new_checked(io.page(0, RSEG_PAGE).await.unwrap())
            .unwrap()
            .undo_slot(n)
    }

    /// Writes an insert undo record of a `len`-byte key.
    async fn report_insert(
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
        .await
        .unwrap()
    }

    /// All records of a log, first to last.
    async fn walk(
        io: &mut MemSpaces,
        undo: &TrxUndo,
    ) -> Vec<(UndoRecPos, u64)> {
        let mut out = Vec::new();
        let mut cur =
            trx_undo_get_first_rec(io, 0, undo.hdr_page_no, undo.hdr_offset)
                .await
                .unwrap();
        while let Some(pos) = cur {
            let rec = trx_undo_rec_copy(io, 0, pos).await.unwrap();
            out.push((pos, trx_undo_rec_get_undo_no(&rec).unwrap()));
            cur = trx_undo_get_next_rec(
                io,
                0,
                pos,
                undo.hdr_page_no,
                undo.hdr_offset,
            )
            .await
            .unwrap();
        }
        out
    }

    async fn walk_back(io: &mut MemSpaces, undo: &TrxUndo) -> Vec<u64> {
        let mut out = Vec::new();
        let p = undo_page(io, 0, undo.last_page_no).await.unwrap();
        let mut cur = p
            .last_rec(undo.hdr_page_no, undo.hdr_offset)
            .unwrap()
            .map(|offset| UndoRecPos { page_no: undo.last_page_no, offset });
        while let Some(pos) = cur {
            let rec = trx_undo_rec_copy(io, 0, pos).await.unwrap();
            out.push(trx_undo_rec_get_undo_no(&rec).unwrap());
            cur = trx_undo_get_prev_rec(
                io,
                0,
                pos,
                undo.hdr_page_no,
                undo.hdr_offset,
            )
            .await
            .unwrap();
        }
        out
    }

    #[tokio::test]
    async fn new_insert_undo_segment_layout() {
        let (mut io, mut rseg) = sys().await;
        let undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            0x1234,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        assert_eq!(undo.id, 0);
        assert_eq!(undo.hdr_offset, 86);
        assert_eq!(undo.size, 1);
        assert!(undo.empty);
        assert_eq!(rseg.curr_size, 2);
        assert_eq!(slot(&mut io, 0).await, undo.hdr_page_no);
        let p = undo_page(&mut io, 0, undo.hdr_page_no).await.unwrap();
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
        fsp_validate(&mut io, 0).await.unwrap();

        // With XA, the records start after the XID.
        let u2 = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            7,
            Xid::NULL,
            true,
        )
        .await
        .unwrap();
        assert_eq!(u2.id, 1);
        let p = undo_page(&mut io, 0, u2.hdr_page_no).await.unwrap();
        assert_eq!(p.page_free(), 86 + TRX_UNDO_LOG_XA_HDR_SIZE);
        assert_eq!(p.log_header(86).unwrap().log_start(), 272);
    }

    /// Regression: `undo_no` was never incremented. Records also span
    /// pages, and the chain reads back in both directions.
    #[tokio::test]
    async fn report_assigns_undo_numbers_and_adds_pages() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        let mut undo_no = 0;
        let mut ptrs = Vec::new();
        for _ in 0..200 {
            ptrs.push(
                report_insert(
                    &mut io,
                    &mut rseg,
                    &mut undo,
                    &mut undo_no,
                    300,
                )
                .await,
            );
        }
        assert_eq!(undo_no, 200);
        assert_eq!(undo.top_undo_no, 199);
        assert!(undo.size > 1);
        assert_eq!(rseg.curr_size, 1 + undo.size);
        assert_eq!(
            trx_undo_seg_n_pages(&mut io, 0, undo.hdr_page_no).await.unwrap(),
            undo.size
        );
        let pages =
            trx_undo_seg_pages(&mut io, 0, undo.hdr_page_no).await.unwrap();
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
            .await
            .unwrap();
            let r = trx_undo_rec_parse(&rec, 1).unwrap();
            assert_eq!(r.pars.undo_no, i as u64);
            assert_eq!(
                r.row_ref[0].data.unwrap(),
                &vec![(i % 251) as u8; 300][..]
            );
        }
        let fwd = walk(&mut io, &undo).await;
        assert_eq!(
            fwd.iter().map(|x| x.1).collect::<Vec<_>>(),
            (0..200).collect::<Vec<_>>()
        );
        assert_eq!(
            walk_back(&mut io, &undo).await,
            (0..200).rev().collect::<Vec<_>>()
        );
        // Every page but the last one had its unused end erased.
        for &pg in &pages[..pages.len() - 1] {
            let p = undo_page(&mut io, 0, pg).await.unwrap();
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
        .await
        .unwrap();
        assert_eq!(again.last_page_no, undo.last_page_no);
        assert_eq!(again.top_page_no, undo.top_page_no);
        assert_eq!(again.top_offset, undo.top_offset);
        assert_eq!(again.top_undo_no, undo.top_undo_no);
        assert_eq!(again.size, undo.size);
        assert!(!again.empty);
        fsp_validate(&mut io, 0).await.unwrap();
    }

    #[tokio::test]
    async fn truncate_end_frees_pages_and_records() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        let mut undo_no = 0;
        for _ in 0..150 {
            report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 300)
                .await;
        }
        let size_before = undo.size;
        trx_undo_truncate_end(&mut io, &mut rseg, &mut undo, 20)
            .await
            .unwrap();
        assert!(undo.size < size_before);
        assert_eq!(rseg.curr_size, 1 + undo.size);
        let left: Vec<u64> =
            walk(&mut io, &undo).await.iter().map(|x| x.1).collect();
        assert_eq!(left, (0..20).collect::<Vec<_>>());
        // New records continue after the truncation point.
        undo_no = 20;
        report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 10).await;
        let left: Vec<u64> =
            walk(&mut io, &undo).await.iter().map(|x| x.1).collect();
        assert_eq!(left, (0..21).collect::<Vec<_>>());
        trx_undo_truncate_end(&mut io, &mut rseg, &mut undo, 0).await.unwrap();
        assert!(walk(&mut io, &undo).await.is_empty());
        assert_eq!(undo.size, 1);
        assert_eq!(undo.last_page_no, undo.hdr_page_no);
        fsp_validate(&mut io, 0).await.unwrap();
    }

    #[tokio::test]
    async fn insert_undo_cache_and_reuse() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        let mut undo_no = 0;
        report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 10).await;
        let st = trx_undo_set_state_at_finish(&mut io, &rseg, &mut undo)
            .await
            .unwrap();
        assert_eq!(st, TrxUndoState::Cached);
        assert_eq!(
            undo_page(&mut io, 0, undo.hdr_page_no)
                .await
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
        .await
        .unwrap()
        .unwrap();
        assert_eq!(u.hdr_page_no, hdr);
        assert_eq!(u.hdr_offset, 86);
        assert_eq!(u.trx_id, 9);
        assert!(u.empty);
        let p = undo_page(&mut io, 0, hdr).await.unwrap();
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
            .await
            .unwrap()
            .is_none()
        );
    }

    #[tokio::test]
    async fn large_insert_undo_is_freed() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        let mut undo_no = 0;
        for _ in 0..100 {
            report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 300)
                .await;
        }
        let st = trx_undo_set_state_at_finish(&mut io, &rseg, &mut undo)
            .await
            .unwrap();
        assert_eq!(st, TrxUndoState::ToFree);
        while !trx_undo_seg_free_step(&mut io, &rseg, &undo).await.unwrap() {}
        assert_eq!(slot(&mut io, undo.id).await, FILL_NULL);
        fsp_validate(&mut io, 0).await.unwrap();
        // The slot is reused.
        let u = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            6,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        assert_eq!(u.id, undo.id);
    }

    #[tokio::test]
    async fn update_undo_reuse_appends_log_headers() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            5,
            Xid::NULL,
            false,
        )
        .await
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
        .await
        .unwrap();
        assert_eq!(
            trx_undo_set_state_at_finish(&mut io, &rseg, &mut undo)
                .await
                .unwrap(),
            TrxUndoState::Cached
        );
        let first_end = undo_page(&mut io, 0, hdr).await.unwrap().page_free();
        rseg.update_undo_cached.insert(0, undo.clone());
        let u2 = trx_undo_reuse_cached(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            8,
            Xid::NULL,
            false,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(u2.hdr_offset, first_end);
        {
            let p = undo_page(&mut io, 0, hdr).await.unwrap();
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
        assert_eq!(walk(&mut io, &undo).await.len(), 1);
        // Discarding the new, empty log restores the page.
        undo_page_mut(&mut io, 0, hdr)
            .await
            .unwrap()
            .discard_latest_update_undo()
            .unwrap();
        let p = undo_page(&mut io, 0, hdr).await.unwrap();
        assert_eq!(p.last_log(), 86);
        assert_eq!(p.page_free(), first_end);
        assert_eq!(p.page_start(), 132);
        assert_eq!(p.seg_state().unwrap(), TrxUndoState::Cached);
        assert_eq!(p.log_header(86).unwrap().next_log(), 0);
    }

    #[tokio::test]
    async fn truncate_start_frees_purged_pages() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        let mut undo_no = 0;
        for _ in 0..150 {
            report_insert(&mut io, &mut rseg, &mut undo, &mut undo_no, 300)
                .await;
        }
        // Pretend the log is in the history list.
        let size = undo.size;
        RsegHeader::new_checked(io.page_mut(0, RSEG_PAGE).await.unwrap())
            .unwrap()
            .set_history_size(size);
        let all = walk(&mut io, &undo).await;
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
        .await
        .unwrap();
        let left = walk(&mut io, &undo).await;
        let expect: Vec<_> = all
            .iter()
            .skip_while(|x| x.0.page_no != keep_page)
            .copied()
            .collect();
        assert_eq!(left, expect);
        assert!(left.first().unwrap().1 < limit);
        assert_ne!(keep_page, undo.hdr_page_no);
        assert_eq!(left.last().unwrap().1, 149);
        let freed = size
            - trx_undo_seg_n_pages(&mut io, 0, undo.hdr_page_no)
                .await
                .unwrap();
        assert!(freed > 0);
        let hist =
            RsegHeader::new_checked(io.page(0, RSEG_PAGE).await.unwrap())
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
        .await
        .unwrap();
        assert_eq!(walk(&mut io, &undo).await, left);
        fsp_validate(&mut io, 0).await.unwrap();
    }

    #[tokio::test]
    async fn prepare_writes_xid_and_restart_reads_it() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            true,
        )
        .await
        .unwrap();
        let mut xid = Xid {
            format_id: 1,
            gtrid_length: 3,
            bqual_length: 2,
            ..Xid::NULL
        };
        xid.data[..5].copy_from_slice(b"abcde");
        trx_undo_set_state_at_prepare(&mut io, &mut undo, xid).await.unwrap();
        let (r, rec, _) =
            trx_rseg_mem_create(&mut io, 0, 0, RSEG_PAGE).await.unwrap();
        assert_eq!(rec.insert.len(), 1);
        assert_eq!(rec.insert[0].state, TrxUndoState::Prepared);
        assert_eq!(rec.insert[0].xid, xid);
        assert_eq!(r.insert_undo_list, vec![undo.id]);
        assert_eq!(r.curr_size, 2);
    }

    #[tokio::test]
    async fn mark_as_dict_operation() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        trx_undo_mark_as_dict_operation(&mut io, &mut undo, 0x77)
            .await
            .unwrap();
        let p = undo_page(&mut io, 0, undo.hdr_page_no).await.unwrap();
        let h = p.log_header(undo.hdr_offset).unwrap();
        assert!(h.dict_trans());
        assert_eq!(h.table_id(), 0x77);
    }

    #[tokio::test]
    async fn rseg_full_and_out_of_slots() {
        let (mut io, mut rseg) = sys().await;
        rseg.max_size = rseg.curr_size;
        assert_eq!(
            trx_undo_create(
                &mut io,
                &mut rseg,
                TrxUndoType::Insert,
                5,
                Xid::NULL,
                false
            )
            .await,
            Err(DbErr::OutOfFileSpace)
        );
        rseg.max_size = u32::MAX;
        {
            let mut h = RsegHeader::new_checked(
                io.page_mut(0, RSEG_PAGE).await.unwrap(),
            )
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
            )
            .await,
            Err(DbErr::TooManyConcurrentTrxs)
        );
        assert_eq!(rseg.curr_size, before);
    }

    /// The pages `0..n` of space 0.
    async fn snapshot(io: &mut MemSpaces, n: PageNo) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for p in 0..n {
            out.push(io.page(0, p).await.unwrap().to_vec());
        }
        io.commit().await.unwrap();
        out
    }

    /// Commits the mini-transaction of `io`, then decodes its record group
    /// and applies it with the recovery code to `before` (the pages as
    /// they were before it): the result must be the pages as written.
    /// Returns the record types.
    async fn commit_and_replay(
        io: &mut MemSpaces,
        mut before: Vec<Vec<u8>>,
    ) -> Vec<crate::mtr::mtr0types::MlogType> {
        use crate::{
            log::{
                log0apply::recv_apply_log_rec_body,
                log0recv::recv_parse_log_rec,
            },
            mtr::mtr0types::MlogType,
        };
        let n = before.len() as PageNo;
        io.committed.clear();
        io.commit().await.unwrap();
        let group = io.committed.pop().expect("a record group");
        let mut types = Vec::new();
        let mut pos = 0;
        while pos < group.len() {
            let (r, len) = recv_parse_log_rec(&group[pos..]).unwrap();
            pos += len;
            if matches!(
                r.ty,
                MlogType::MLogMultiRecEnd | MlogType::MLogDummyRecord
            ) {
                continue;
            }
            assert_eq!(r.space, 0);
            assert!(r.page_no < n, "{:?} on page {}", r.ty, r.page_no);
            if r.ty == MlogType::MLogInitFilePage {
                // The page is re-created: buf_page_create (unlogged) on a
                // zeroed frame (design 10), then the record.
                let f = &mut before[r.page_no as usize];
                f.fill(0);
                f[8..16].fill(0xff); // FIL_PAGE_PREV, FIL_PAGE_NEXT
                f[24..26].copy_from_slice(
                    &(FilPageType::Allocated as u16).to_be_bytes(),
                );
            }
            recv_apply_log_rec_body(&r, &mut before[r.page_no as usize])
                .unwrap_or_else(|e| panic!("{:?}: {e:?}", r.ty));
            types.push(r.ty);
        }
        let after = snapshot(io, n).await;
        for (no, (a, b)) in after.iter().zip(&before).enumerate() {
            let diff: Vec<usize> =
                (0..a.len()).filter(|&i| a[i] != b[i]).collect();
            assert!(
                diff.is_empty(),
                "page {no} differs at {:?} (written {:?}, replayed {:?}) after replaying {types:?}",
                &diff[..diff.len().min(16)],
                diff.iter().take(16).map(|&i| a[i]).collect::<Vec<_>>(),
                diff.iter().take(16).map(|&i| b[i]).collect::<Vec<_>>(),
            );
        }
        types
    }

    /// Every undo page record type 1.0.6 writes — `MLOG_UNDO_INIT`,
    /// `MLOG_UNDO_HDR_CREATE`, `MLOG_UNDO_INSERT`, `MLOG_UNDO_ERASE_END`,
    /// `MLOG_UNDO_HDR_REUSE`, `MLOG_UNDO_HDR_DISCARD` — is produced by the
    /// operation that 1.0.6 logs it for, and decoding plus applying it
    /// (the recovery path) on the before-image reproduces the page.
    #[tokio::test]
    async fn undo_records_encode_and_apply() {
        use crate::mtr::mtr0types::MlogType::*;
        const N: PageNo = 96;
        let (mut io, mut rseg) = sys().await;
        io.commit().await.unwrap();

        // trx_undo_seg_create: MLOG_UNDO_INIT + MLOG_UNDO_HDR_CREATE.
        let before = snapshot(&mut io, N).await;
        let mut ins = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        let t = commit_and_replay(&mut io, before).await;
        assert!(t.contains(&MLogUndoInit), "{t:?}");
        assert!(t.contains(&MLogUndoHdrCreate), "{t:?}");

        // A record: MLOG_UNDO_INSERT.
        let mut undo_no = 0;
        let before = snapshot(&mut io, N).await;
        report_insert(&mut io, &mut rseg, &mut ins, &mut undo_no, 40).await;
        let t = commit_and_replay(&mut io, before).await;
        assert_eq!(t, vec![MLogUndoInsert]);

        // Records until one does not fit: MLOG_UNDO_ERASE_END, then a new
        // page (MLOG_UNDO_INIT) and the record on it.
        let mut seen_erase = false;
        while !seen_erase {
            let before = snapshot(&mut io, N).await;
            report_insert(&mut io, &mut rseg, &mut ins, &mut undo_no, 3000)
                .await;
            let t = commit_and_replay(&mut io, before).await;
            if t.contains(&MLogUndoEraseEnd) {
                assert!(t.contains(&MLogUndoInit), "{t:?}");
                assert_eq!(t.last(), Some(&MLogUndoInsert), "{t:?}");
                seen_erase = true;
            } else {
                assert_eq!(t, vec![MLogUndoInsert]);
            }
        }

        // A one-page insert log is cached at commit and reused:
        // MLOG_UNDO_HDR_REUSE.
        let mut small = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            7,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        report_insert(&mut io, &mut rseg, &mut small, &mut 0, 10).await;
        assert_eq!(
            trx_undo_set_state_at_finish(&mut io, &rseg, &mut small)
                .await
                .unwrap(),
            TrxUndoState::Cached
        );
        io.commit().await.unwrap();
        rseg.insert_undo_cached.insert(0, small.clone());
        let before = snapshot(&mut io, N).await;
        let reused = trx_undo_reuse_cached(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            9,
            Xid::NULL,
            false,
        )
        .await
        .unwrap()
        .unwrap();
        let t = commit_and_replay(&mut io, before).await;
        assert!(t.contains(&MLogUndoHdrReuse), "{t:?}");
        assert_eq!(reused.hdr_page_no, small.hdr_page_no);

        // An update log appended to a cached page (MLOG_UNDO_HDR_CREATE)
        // and dropped again: MLOG_UNDO_HDR_DISCARD.
        let mut upd = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            11,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            trx_undo_set_state_at_finish(&mut io, &rseg, &mut upd)
                .await
                .unwrap(),
            TrxUndoState::Cached
        );
        io.commit().await.unwrap();
        rseg.update_undo_cached.insert(0, upd.clone());
        let before = snapshot(&mut io, N).await;
        let u2 = trx_undo_reuse_cached(
            &mut io,
            &mut rseg,
            TrxUndoType::Update,
            12,
            Xid::NULL,
            false,
        )
        .await
        .unwrap()
        .unwrap();
        let t = commit_and_replay(&mut io, before).await;
        assert!(t.contains(&MLogUndoHdrCreate), "{t:?}");
        let before = snapshot(&mut io, N).await;
        undo_page_mut(&mut io, 0, u2.hdr_page_no)
            .await
            .unwrap()
            .discard_latest_update_undo()
            .unwrap();
        let t = commit_and_replay(&mut io, before).await;
        assert_eq!(t, vec![MLogUndoHdrDiscard]);
        fsp_validate(&mut io, 0).await.unwrap();
    }

    /// The bytes of page 3 and the redo records after `f` wrote to it.
    async fn written(f: impl FnOnce(MtrPage<'_>)) -> (Vec<u8>, Vec<u8>) {
        let mut io = MemSpaces::new();
        io.create_space(0, 64);
        f(io.page_mut(0, 3).await.unwrap());
        io.commit().await.unwrap();
        let page = io.page(0, 3).await.unwrap().to_vec();
        (page, io.committed.pop().expect("a record group"))
    }

    /// The setters of the header views give the page and the redo records
    /// of the write calls at the offsets of 1.0.6.
    #[tokio::test]
    async fn header_setters_log_the_field_writes() {
        const TRX_ID: u64 = 0x0102_0304_0506_0708;
        const LOG: usize = 300;
        let xid = Xid {
            format_id: 0x1122_3344,
            gtrid_length: 5,
            bqual_length: 6,
            data: std::array::from_fn(|i| i as u8),
        };
        let by_view = written(|p| {
            let mut p = UndoPage::new_checked(p).unwrap();
            p.set_page_start(0x0123);
            p.set_page_free(0x0456);
            p.set_seg_state(TrxUndoState::Prepared);
            p.set_last_log(0x0789);
            let mut h = p.log_header_mut(LOG).unwrap();
            h.set_trx_id(TRX_ID);
            h.set_trx_no(TRX_ID + 1);
            h.set_del_marks(true);
            h.set_log_start(0x0ABC);
            h.set_xid_exists(true);
            h.set_dict_trans(true);
            h.set_table_id(TRX_ID + 2);
            h.set_next_log(0x0DEF);
            h.set_prev_log(0x1234);
            h.write_xid(&xid).unwrap();
        })
        .await;
        let by_call = written(|mut p| {
            p.write_u16(40, 0x0123);
            p.write_u16(42, 0x0456);
            p.write_u16(56, 5);
            p.write_u16(58, 0x0789);
            p.write_u64(LOG, TRX_ID);
            p.write_u64(LOG + 8, TRX_ID + 1);
            p.write_u16(LOG + 16, 1);
            p.write_u16(LOG + 18, 0x0ABC);
            p.write_u8(LOG + 20, 1);
            p.write_u8(LOG + 21, 1);
            p.write_u64(LOG + 22, TRX_ID + 2);
            p.write_u16(LOG + 30, 0x0DEF);
            p.write_u16(LOG + 32, 0x1234);
            p.write_u32(LOG + 46, 0x1122_3344);
            p.write_u32(LOG + 50, 5);
            p.write_u32(LOG + 54, 6);
            p.write_bytes(LOG + 58, &xid.data);
        })
        .await;
        assert_eq!(by_view, by_call);
        let p = UndoPage::new_checked(&by_view.0[..]).unwrap();
        assert_eq!((p.page_start(), p.page_free()), (0x0123, 0x0456));
        assert_eq!(p.seg_state().unwrap(), TrxUndoState::Prepared);
        assert_eq!(p.last_log(), 0x0789);
        let h = p.log_header(LOG).unwrap();
        assert_eq!((h.trx_id(), h.trx_no()), (TRX_ID, TRX_ID + 1));
        assert!(h.del_marks() && h.xid_exists() && h.dict_trans());
        assert_eq!((h.log_start(), h.table_id()), (0x0ABC, TRX_ID + 2));
        assert_eq!((h.next_log(), h.prev_log()), (0x0DEF, 0x1234));
        assert_eq!(h.xid().unwrap(), xid);

        let by_view = written(|p| {
            let mut h = RsegHeader::new_checked(p).unwrap();
            h.set_max_size(0x0102_0304);
            h.set_history_size(7);
            h.set_undo_slot(1023, 9);
        })
        .await;
        let by_call = written(|mut p| {
            p.write_u32(38, 0x0102_0304);
            p.write_u32(42, 7);
            p.write_u32(72 + 1023 * 4, 9);
        })
        .await;
        assert_eq!(by_view, by_call);
        let h = RsegHeader::new_checked(&by_view.0[..]).unwrap();
        assert_eq!((h.max_size(), h.history_size()), (0x0102_0304, 7));
        assert_eq!((h.undo_slot(1022), h.undo_slot(1023)), (0, 9));

        let slot = RsegSlot { space: 0x0A0B_0C0D, page_no: 0x0E0F_1011 };
        let by_view = written(|p| {
            let mut h = TrxSysHeader::new_checked(p).unwrap();
            h.set_trx_id_store(TRX_ID);
            h.set_rseg(255, slot);
            h.set_file_format(0);
        })
        .await;
        let by_call = written(|mut p| {
            p.write_u64(38, TRX_ID);
            p.write_u32(56 + 255 * 8, 0x0A0B_0C0D);
            p.write_u32(60 + 255 * 8, 0x0E0F_1011);
            p.write_u64(16384 - 16, 2745987765 << 32 | 3645922177);
        })
        .await;
        assert_eq!(by_view, by_call);
        let h = TrxSysHeader::new_checked(&by_view.0[..]).unwrap();
        assert_eq!((h.trx_id_store(), h.rseg(255)), (TRX_ID, slot));
        assert_eq!(h.file_format_id(), Some(0));
    }

    /// The compound undo page operations change exactly the bytes that
    /// they changed when they wrote the fields by offset.
    #[test]
    fn compound_operations_write_the_same_bytes() {
        use crate::{innodb::innodb0types::TrxId, log::log0apply};
        fn put(p: &mut [u8], changes: &[(usize, &[u8])]) {
            for &(off, b) in changes {
                p[off..off + b.len()].copy_from_slice(b);
            }
        }
        const ID: TrxId = TrxId(0x0102_0304_0506_0708);
        const ID_BYTES: &[u8] = &[1, 2, 3, 4, 5, 6, 7, 8];
        let mut p: Vec<u8> = (0..16384).map(|i| (i * 7) as u8).collect();
        let mut want = p.clone();

        log0apply::trx_undo_page_init(&mut p, 1);
        put(&mut want, &[(24, &[0, 2]), (38, &[0, 1, 0, 56, 0, 56])]);
        assert!(p == want, "init");

        // The first log header, at 86. Its records start at 132.
        put(&mut p, &[(42, &[0, 86]), (58, &[0, 0])]);
        put(&mut want, &[(42, &[0, 86]), (58, &[0, 0])]);
        assert_eq!(log0apply::trx_undo_header_create(&mut p, ID), Ok(86));
        put(
            &mut want,
            &[
                (40, &[0, 132, 0, 132]),
                (56, &[0, 1, 0, 86]),
                (86, ID_BYTES),
                (102, &[0, 1, 0, 132, 0, 0]),
                (116, &[0, 0, 0, 0]),
            ],
        );
        assert!(p == want, "first header");

        log0apply::trx_undo_page_add_undo_rec(&mut p, b"rec").unwrap();
        put(&mut want, &[(42, &[0, 139]), (132, b"\0\x8brec\0\x84")]);
        assert!(p == want, "record");

        // The second log header, at 139, linked to the first.
        assert_eq!(log0apply::trx_undo_header_create(&mut p, ID), Ok(139));
        put(
            &mut want,
            &[
                (40, &[0, 185, 0, 185]),
                (58, &[0, 139]),
                (116, &[0, 139]),
                (139, ID_BYTES),
                (155, &[0, 1, 0, 185, 0, 0]),
                (169, &[0, 0, 0, 86]),
            ],
        );
        assert!(p == want, "second header");

        log0apply::trx_undo_discard_latest_update_undo(&mut p).unwrap();
        put(
            &mut want,
            &[(40, &[0, 132, 0, 139]), (56, &[0, 2, 0, 86]), (116, &[0, 0])],
        );
        assert!(p == want, "discard");

        assert_eq!(
            log0apply::trx_undo_insert_header_reuse(&mut p, ID),
            Ok(86)
        );
        put(&mut want, &[(40, &[0, 132, 0, 132]), (56, &[0, 1])]);
        assert!(p == want, "reuse");

        log0apply::trx_undo_erase_page_end(&mut p).unwrap();
        want[132..16376].fill(0xFF);
        assert!(p == want, "erase");
    }

    /// A record that needs more than a page leaves no empty page at the end
    /// of the log. After a crash before the statement is undone, the records
    /// before it have to be found (between N10).
    #[tokio::test]
    async fn an_empty_last_page_is_no_empty_log() {
        let (mut io, mut rseg) = sys().await;
        let mut undo = trx_undo_create(
            &mut io,
            &mut rseg,
            TrxUndoType::Insert,
            5,
            Xid::NULL,
            false,
        )
        .await
        .unwrap();
        let mut no = 0;
        report_insert(&mut io, &mut rseg, &mut undo, &mut no, 100).await;
        let before = (undo.clone(), rseg.curr_size);
        let r =
            trx_undo_report(&mut io, &mut rseg, &mut undo, &mut no, |_, _| {
                Ok(None)
            })
            .await;
        assert_eq!(r.unwrap_err(), DbErr::TooBigRecord);
        assert_eq!((undo.clone(), rseg.curr_size), before);
        let found = trx_undo_mem_create_at_db_start(
            &mut io,
            &rseg,
            undo.id,
            undo.hdr_page_no,
        )
        .await
        .unwrap();
        assert!(!found.empty);
        assert_eq!(found.top_undo_no, 0);
    }
}
