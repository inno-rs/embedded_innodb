//! Undo logs written by the 1.0.6 C library, read back with the Rust undo
//! page, log header and record views, and re-encoded with the Rust undo
//! record writers byte for byte. Needs `--features c-oracle`; it is a test
//! binary of its own because the C engine can be started once per process.
//!
//! Key format: typed ([`TYPED`]) only, because records are compared byte
//! for byte.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_undo
//! ```
#![cfg(feature = "c-oracle")]

use harness::formats::{TYPED, rerun_in};
#[allow(unused_imports)]
use innodb::fut::fut0fut::FilePages;

/// Runs `fut` on this thread's current-thread runtime (synchronous tests).
fn block<F: std::future::Future>(fut: F) -> F::Output {
    thread_local! {
        static RT: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
    }
    RT.with(|rt| rt.block_on(fut))
}
use innodb::{
    fsp::{fsp0fsp::fsp_validate, fsp0io::MemSpaces},
    trx::{
        trx0rec::{
            ModifyOp, ModifyRec, NoExtern, RollPtr, TRX_UNDO_DEL_MARK_REC,
            TRX_UNDO_INSERT_REC, TRX_UNDO_UPD_EXIST_REC, UndoField, UndoRec,
            trx_undo_page_report_insert, trx_undo_page_report_modify,
            trx_undo_rec_get_pars, trx_undo_rec_parse,
        },
        trx0rseg::{RsegHeader, TRX_RSEG_N_SLOTS, trx_rseg_mem_create},
        trx0undo::{
            TRX_UNDO_HISTORY_NODE, TRX_UNDO_PAGE_FREE, TRX_UNDO_PAGE_HDR,
            TrxUndoState, TrxUndoType, UndoPage, UndoRecPos,
            trx_undo_get_first_rec, trx_undo_get_next_rec, undo_page,
        },
    },
};
use innodb::{
    lock::{lock0lock::LockSys, lock0trx::IsolationLevel},
    read::read0read::ReadView,
    trx::{
        trx0purge::{PurgeRec, RowPurge, TrxPurge},
        trx0sys::TrxSys,
        trx0types::DbErr,
    },
};
use innodb_oracle::{
    ColAttr, ColType, LockMode, SearchMode, Shutdown, TableFormat, TrxLevel,
    with_database_files,
};

const RSEG_PAGE: u32 = 6;

/// The records of the undo log whose header is at `(page_no, offset)`.
fn log_records(
    io: &mut MemSpaces,
    page_no: u32,
    offset: usize,
) -> Vec<(UndoRecPos, Vec<u8>)> {
    let mut out = Vec::new();
    let mut cur =
        block(trx_undo_get_first_rec(io, 0, page_no, offset)).unwrap();
    while let Some(pos) = cur {
        let rec = block(undo_page(io, 0, pos.page_no))
            .unwrap()
            .rec(pos.offset)
            .unwrap()
            .to_vec();
        out.push((pos, rec));
        cur =
            block(trx_undo_get_next_rec(io, 0, pos, page_no, offset)).unwrap();
    }
    out
}

/// Re-encodes `rec` (parsed from a record of table `table_id` with a
/// one-field key) with the Rust writer on a copy of its page, positioned
/// where the C record starts, and checks the bytes are identical.
fn reencode(page: &[u8], pos: UndoRecPos, c_rec: &[u8], r: &UndoRec<'_>) {
    let mut p = page.to_vec();
    p[TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE..][..2]
        .copy_from_slice(&(pos.offset as u16).to_be_bytes());
    p[pos.offset..pos.offset + c_rec.len()].fill(0);
    let off = if r.pars.rec_type == TRX_UNDO_INSERT_REC {
        trx_undo_page_report_insert(
            &mut p,
            r.pars.undo_no,
            r.pars.table_id,
            &r.row_ref,
        )
        .unwrap()
        .unwrap()
    } else {
        // Fields: k, DB_TRX_ID, DB_ROLL_PTR, v.
        let mut trx = [0u8; 6];
        trx.copy_from_slice(&r.trx_id.to_be_bytes()[2..]);
        let mut roll = [0u8; 7];
        RollPtr::from_u64(r.roll_ptr).write(&mut roll);
        let mut fields = vec![
            r.row_ref[0],
            UndoField::new(&trx),
            UndoField::new(&roll),
            UndoField::null(),
        ];
        for (pos, f) in &r.update {
            fields[*pos] = *f;
        }
        let upd: Vec<usize> = r.update.iter().map(|x| x.0).collect();
        let m = ModifyRec {
            fields,
            n_unique: 1,
            info_bits: r.info_bits,
            trx_id: r.trx_id,
            roll_ptr: r.roll_ptr,
            ord_part: vec![true, false, false, false],
            ord_fields: vec![0],
        };
        let op = if r.pars.rec_type == TRX_UNDO_DEL_MARK_REC {
            ModifyOp::DelMark
        } else {
            ModifyOp::Update(&upd)
        };
        // The modifying trx id only matters for UPD_DEL_REC prefixes.
        trx_undo_page_report_modify(
            &mut p,
            0,
            r.pars.undo_no,
            r.pars.table_id,
            &m,
            op,
            r.pars.cmpl_info,
            &mut NoExtern,
        )
        .unwrap()
        .unwrap()
        .offset
    };
    assert_eq!(off, pos.offset);
    assert_eq!(&p[pos.offset..pos.offset + c_rec.len()], c_rec);
}

#[test]
fn c_undo_logs_parse_and_reencode() {
    if rerun_in(&[TYPED], "c_undo_logs_parse_and_reencode") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let table_id = with_database_files(
        dir.path(),
        "ibdata1:16M:autoextend",
        Shutdown::NoIbufMergePurge,
        |o| {
            let name = o.table_name("t");
            let mut s =
                o.table_schema(&name, TableFormat::Compact, 0).unwrap();
            s.add_col("k", ColType::Varchar, ColAttr::NOT_NULL, 8).unwrap();
            s.add_col("v", ColType::Varchar, ColAttr::NONE, 16).unwrap();
            {
                let mut i = s.add_index("PRIMARY").unwrap();
                i.add_col("k", 0).unwrap();
                i.set_clustered().unwrap();
                i.set_unique().unwrap();
            }
            let id = o.create_table(&s).unwrap();

            let trx = o.begin(TrxLevel::RepeatableRead);
            {
                let cur = trx.open_table(&name).unwrap();
                for (k, v) in [("k1", "a"), ("k2", "b")] {
                    let mut t = cur.clust_read_tuple();
                    t.set_str(0, k).unwrap();
                    t.set_str(1, v).unwrap();
                    cur.insert_row(&t).unwrap();
                }
            }
            trx.commit().unwrap();

            let trx = o.begin(TrxLevel::RepeatableRead);
            {
                let cur = trx.open_table(&name).unwrap();
                cur.set_lock_mode(LockMode::Exclusive).unwrap();
                let mut key = cur.clust_search_tuple();
                key.set_str(0, "k1").unwrap();
                assert_eq!(cur.moveto(&key, SearchMode::Ge).unwrap(), 0);
                let mut old = cur.clust_read_tuple();
                cur.read_row(&mut old).unwrap();
                let mut new = cur.clust_read_tuple();
                new.set_str(0, "k1").unwrap();
                new.set_str(1, "zz").unwrap();
                cur.update_row(&old, &new).unwrap();
                let mut key = cur.clust_search_tuple();
                key.set_str(0, "k2").unwrap();
                assert_eq!(cur.moveto(&key, SearchMode::Ge).unwrap(), 0);
                cur.delete_row().unwrap();
            }
            trx.commit().unwrap();
            id
        },
    );

    let image = std::fs::read(dir.path().join("ibdata1")).unwrap();
    let mut io = MemSpaces::new();
    io.load_space(0, &image);
    block(fsp_validate(&mut io, 0)).unwrap();

    // Rollback segment 0 and its history list.
    let (rseg, recovered, hist_len) =
        block(trx_rseg_mem_create(&mut io, 0, 0, RSEG_PAGE)).unwrap();
    assert!(recovered.insert.is_empty() && recovered.update.is_empty());
    assert!(hist_len > 0, "the history list was purged");
    assert_eq!(rseg.max_size, 0xFFFF_FFFE);
    let mut logs = Vec::new();
    {
        let h = RsegHeader::new_checked(block(io.page(0, RSEG_PAGE)).unwrap())
            .unwrap();
        assert_eq!(h.history().len(), hist_len);
        let mut node = h.history().first();
        while !node.is_null() {
            logs.push((node.page_no, node.off() - TRX_UNDO_HISTORY_NODE));
            let p = block(io.page(0, node.page_no)).unwrap();
            node = innodb::fut::fut0lst::FilAddr::read(p, node.off() + 6);
        }
    }
    assert_eq!(logs.len() as u32, hist_len);

    // History order: newest (highest trx no) first.
    let trx_nos: Vec<u64> = logs
        .iter()
        .map(|&(pg, off)| {
            block(undo_page(&mut io, 0, pg))
                .unwrap()
                .log_header(off)
                .unwrap()
                .trx_no()
        })
        .collect();
    assert!(trx_nos.windows(2).all(|w| w[0] > w[1]), "{trx_nos:?}");
    assert_eq!((rseg.last_page_no, rseg.last_offset), *logs.last().unwrap());

    // The log of the update/delete transaction.
    let mut found = None;
    for &(pg, off) in &logs {
        let recs = log_records(&mut io, pg, off);
        if recs.iter().any(|(_, r)| {
            trx_undo_rec_get_pars(r).unwrap().table_id == table_id
        }) {
            found = Some((pg, off, recs));
        }
    }
    let (pg, off, recs) = found.expect("update undo log of table t");
    {
        let p = block(undo_page(&mut io, 0, pg)).unwrap();
        assert_eq!(p.undo_type().unwrap(), TrxUndoType::Update);
        assert!(matches!(
            p.seg_state().unwrap(),
            TrxUndoState::Cached | TrxUndoState::ToPurge
        ));
        let h = p.log_header(off).unwrap();
        assert!(h.del_marks());
        assert!(h.trx_no() > 0);
        assert!(!h.xid_exists());
    }
    assert_eq!(recs.len(), 2);
    let page = block(undo_page(&mut io, 0, recs[0].0.page_no))
        .unwrap()
        .as_bytes()
        .to_vec();
    let r0 = trx_undo_rec_parse(&recs[0].1, 1).unwrap();
    assert_eq!(r0.pars.rec_type, TRX_UNDO_UPD_EXIST_REC);
    assert_eq!(r0.pars.undo_no, 0);
    assert_eq!(r0.row_ref, vec![UndoField::new(b"k1")]);
    assert_eq!(r0.update, vec![(3, UndoField::new(b"a"))]);
    assert!(RollPtr::u64_is_insert(r0.roll_ptr));
    reencode(&page, recs[0].0, &recs[0].1, &r0);
    let r1 = trx_undo_rec_parse(&recs[1].1, 1).unwrap();
    assert_eq!(r1.pars.rec_type, TRX_UNDO_DEL_MARK_REC);
    assert_eq!(r1.pars.undo_no, 1);
    assert_eq!(r1.row_ref, vec![UndoField::new(b"k2")]);
    assert_eq!(r1.ord_fields, Some(vec![(0, UndoField::new(b"k2"))]));
    assert_eq!(r1.trx_id, r0.trx_id);
    let page = block(undo_page(&mut io, 0, recs[1].0.page_no))
        .unwrap()
        .as_bytes()
        .to_vec();
    reencode(&page, recs[1].0, &recs[1].1, &r1);

    // The insert undo of the inserting transaction stays on its cached
    // segment.
    let slots: Vec<u32> = {
        let h = RsegHeader::new_checked(block(io.page(0, RSEG_PAGE)).unwrap())
            .unwrap();
        (0..TRX_RSEG_N_SLOTS)
            .map(|i| h.undo_slot(i))
            .filter(|&p| p != u32::MAX)
            .collect()
    };
    let mut n_ins = 0;
    for pg in slots {
        let (ty, last_log) = {
            let p = block(undo_page(&mut io, 0, pg)).unwrap();
            (p.undo_type().unwrap(), p.last_log())
        };
        if ty != TrxUndoType::Insert {
            continue;
        }
        for (pos, rec) in log_records(&mut io, pg, last_log) {
            let r = trx_undo_rec_parse(&rec, 1).unwrap();
            if r.pars.table_id != table_id {
                continue;
            }
            assert_eq!(r.pars.rec_type, TRX_UNDO_INSERT_REC);
            assert_eq!(r.row_ref.len(), 1);
            let page: Vec<u8> =
                block(io.page(0, pos.page_no)).unwrap().to_vec();
            assert_eq!(page.len(), 16384);
            let _ = UndoPage::new_checked(&page[..]).unwrap();
            reencode(&page, pos, &rec, &r);
            n_ins += 1;
        }
    }
    assert_eq!(n_ins, 2);
    // The roll pointers of the update records point into this insert
    // undo log.
    let rp = RollPtr::from_u64(r0.roll_ptr);
    assert!(rp.is_insert);
    assert_eq!(rp.rseg_id, 0);

    // Purge the C history with the Rust purge system: records arrive in
    // (trx no, undo no) order, the update/delete records of t among them,
    // and the space stays consistent.
    purge_c_history(&image, table_id);
}

/// Records what purge hands over.
#[derive(Default)]
struct SeenPurge(Vec<(u64, u64, u8, u64, Vec<u8>)>);

impl RowPurge for SeenPurge {
    async fn purge(
        &mut self,
        rec: &PurgeRec,
        view: &ReadView,
    ) -> Result<(), DbErr> {
        assert!(rec.trx_no < view.low_limit_no);
        let key = trx_undo_rec_parse(&rec.rec, 1)
            .map(|r| r.row_ref[0].data.unwrap_or_default().to_vec())
            .unwrap_or_default();
        self.0.push((
            rec.trx_no,
            rec.pars.undo_no,
            rec.pars.rec_type,
            rec.pars.table_id,
            key,
        ));
        Ok(())
    }
}

fn purge_c_history(image: &[u8], table_id: u64) {
    let mut io = MemSpaces::new();
    io.load_space(0, image);
    let (sys, recovered) = block(TrxSys::open(
        innodb::mtr::mtr0env::PageEnv::from(io),
        LockSys::new(),
    ))
    .unwrap();
    assert!(recovered.is_empty());
    let hist_len = sys.history_len();
    assert!(hist_len > 0);
    let purge = TrxPurge::new(&sys);
    let mut row = SeenPurge::default();
    block(purge.run_until_idle(&mut row)).unwrap();
    assert!(
        row.0.windows(2).all(|w| (w[0].0, w[0].1) < (w[1].0, w[1].1)),
        "{:?}",
        row.0
    );
    let ours: Vec<(u64, u8, Vec<u8>)> = row
        .0
        .iter()
        .filter(|r| r.3 == table_id)
        .map(|r| (r.1, r.2, r.4.clone()))
        .collect();
    assert_eq!(
        ours,
        vec![
            (0, TRX_UNDO_UPD_EXIST_REC, b"k1".to_vec()),
            (1, TRX_UNDO_DEL_MARK_REC, b"k2".to_vec()),
        ]
    );
    assert!(sys.history_len() <= hist_len);
    block(async {
        let mut m = sys.io().mtr().await.unwrap();
        fsp_validate(&mut m, 0).await.unwrap();
        m.commit().await.unwrap();
        drop(m);
        // New Rust transactions on the C file get ids past the C ones.
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        assert!(t.id() > row.0.last().unwrap().0);
        t.commit().await.unwrap();
    });
}
