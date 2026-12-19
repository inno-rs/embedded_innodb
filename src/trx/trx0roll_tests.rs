//! Tests of the transaction system, the transaction lifecycle, rollback
//! and savepoints, with a fake row layer.

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::{SyncPages, ready};
    use std::sync::Arc;

    use pretty_assertions::assert_eq;

    use crate::{
        fil::fil0types::FILL_NULL,
        fsp::{
            fsp0fsp::fsp_validate, fsp0io::MemSpaces,
            fsp0sys::create_system_tablespace,
        },
        fut::fut0lst::flst_get_len,
        innodb::innodb0types::{DbErr, TrxId},
        lock::{
            lock0lock::LockSys,
            lock0trx::{IsolationLevel, LockTrx, TrxHandle},
            lock0types::LockMode,
        },
        trx::{
            trx0rec::{
                ModifyOp, ModifyRec, NoExtern, RollPtr, TRX_UNDO_DEL_MARK_REC,
                TRX_UNDO_INSERT_REC, TRX_UNDO_UPD_EXIST_REC,
                UPD_NODE_NO_ORD_CHANGE, UndoField, trx_undo_rec_parse,
            },
            trx0roll::{RowUndo, UndoRecToApply},
            trx0rseg::{RsegHeader, TRX_RSEG, TRX_RSEG_HISTORY},
            trx0sys::{
                SharedIo, TRX_SYS_PAGE_NO, TRX_SYS_TRX_ID_WRITE_MARGIN,
                TrxSys, TrxSysHeader, shared_io,
            },
            trx0trx::Trx,
            trx0types::{TrxDictOp, TrxState},
            trx0undo::{TrxUndoState, Xid, undo_page},
        },
    };

    const RSEG_PAGE: u32 = 6;

    fn fresh_io() -> MemSpaces {
        let mut io = MemSpaces::new();
        io.create_space(0, 640);
        ready(create_system_tablespace(&mut io, 640)).unwrap();
        io
    }

    fn open(io: SharedIo) -> (TrxSys, Vec<Arc<Trx>>) {
        TrxSys::open(io, LockSys::new()).unwrap()
    }

    fn image(sys: &TrxSys) -> Vec<u8> {
        // SAFETY of the downcast is not needed: tests use MemSpaces only
        // through this helper, which re-reads every page.
        let mut g = sys.io().lock();
        let n = 640;
        let mut out = Vec::with_capacity(n * 16384);
        for p in 0..n as u32 {
            out.extend_from_slice(g.page_now(0, p).unwrap());
        }
        out
    }

    fn reopen(sys: &TrxSys) -> (TrxSys, Vec<Arc<Trx>>) {
        let mut io = MemSpaces::new();
        io.load_space(0, &image(sys));
        open(shared_io(io))
    }

    fn insert(trx: &Trx, key: &[u8]) -> RollPtr {
        trx.report_insert(42, &[UndoField::new(key)]).unwrap()
    }

    /// Reports an update of field 3 (old value `old`) of the row with
    /// primary key `key` (fields: key, DB_TRX_ID, DB_ROLL_PTR, value).
    fn update(trx: &Trx, key: &[u8], old: &[u8], del_mark: bool) -> RollPtr {
        let trx_id = [0, 0, 0, 0, 0, 7];
        let roll = [0x80, 0, 0, 0, 6, 0, 0x56];
        let rec = ModifyRec {
            fields: vec![
                UndoField::new(key),
                UndoField::new(&trx_id),
                UndoField::new(&roll),
                UndoField::new(old),
            ],
            n_unique: 1,
            info_bits: 0,
            trx_id: 7,
            roll_ptr: RollPtr::new(true, 0, 6, 0x56).to_u64(),
            ord_part: vec![true, false, false, false],
            ord_fields: vec![0],
        };
        let upd = [3usize];
        let op =
            if del_mark { ModifyOp::DelMark } else { ModifyOp::Update(&upd) };
        // An update of a non-ordering field does not set del_marks.
        let cmpl = if del_mark { 0 } else { UPD_NODE_NO_ORD_CHANGE };
        trx.report_modify(42, &rec, op, cmpl, &mut NoExtern).unwrap()
    }

    /// A row layer that records what it is asked to undo.
    #[derive(Default)]
    struct FakeRow {
        undone: Vec<(u8, u64, Vec<u8>, RollPtr)>,
        fail_at: Option<usize>,
    }

    impl FakeRow {
        fn push(&mut self, rec: &UndoRecToApply) -> Result<(), DbErr> {
            if self.fail_at == Some(self.undone.len()) {
                return Err(DbErr::Error);
            }
            let p = trx_undo_rec_parse(&rec.rec, 1)?;
            let key = p.row_ref[0].data.unwrap().to_vec();
            self.undone.push((
                rec.pars.rec_type,
                rec.pars.undo_no,
                key,
                rec.roll_ptr,
            ));
            Ok(())
        }
        fn undo_nos(&self) -> Vec<u64> {
            self.undone.iter().map(|u| u.1).collect()
        }
    }

    impl RowUndo for FakeRow {
        async fn undo_insert(
            &mut self,
            _trx: &Trx,
            rec: &UndoRecToApply,
        ) -> Result<(), DbErr> {
            assert_eq!(rec.pars.rec_type, TRX_UNDO_INSERT_REC);
            assert!(rec.roll_ptr.is_insert);
            self.push(rec)
        }
        async fn undo_modify(
            &mut self,
            _trx: &Trx,
            rec: &UndoRecToApply,
        ) -> Result<(), DbErr> {
            assert_ne!(rec.pars.rec_type, TRX_UNDO_INSERT_REC);
            assert!(!rec.roll_ptr.is_insert);
            self.push(rec)
        }
    }

    fn history_len_on_disk(sys: &TrxSys) -> u32 {
        ready(flst_get_len(
            &mut *sys.io().lock(),
            0,
            crate::fut::fut0lst::FilAddr::new(
                RSEG_PAGE,
                TRX_RSEG + TRX_RSEG_HISTORY,
            ),
        ))
        .unwrap()
    }

    fn check_space(sys: &TrxSys) {
        ready(fsp_validate(&mut *sys.io().lock(), 0)).unwrap();
    }

    #[test]
    fn open_fresh_aligns_trx_id_counter() {
        let (sys, rec) = open(shared_io(fresh_io()));
        assert!(rec.is_empty());
        assert_eq!(sys.rseg_ids(), &[0]);
        // trx_sysf_create stores 1: align_up(1, 256) + 512.
        assert_eq!(sys.max_trx_id(), 256 + 2 * TRX_SYS_TRX_ID_WRITE_MARGIN);
        assert_eq!(sys.history_len(), 0);
    }

    #[test]
    fn trx_ids_are_flushed_every_margin() {
        let (sys, _) = open(shared_io(fresh_io()));
        let stored = |sys: &TrxSys| {
            TrxSysHeader::new_checked(
                sys.io().lock().page_now(0, TRX_SYS_PAGE_NO).unwrap(),
            )
            .unwrap()
            .trx_id_store()
        };
        let first = sys.max_trx_id();
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        assert_eq!(t.id(), first);
        // The first id after startup is divisible by the margin: flushed.
        assert_eq!(stored(&sys), first);
        t.commit().unwrap();
        for _ in 0..TRX_SYS_TRX_ID_WRITE_MARGIN - 1 {
            sys.trx_begin(IsolationLevel::RepeatableRead)
                .unwrap()
                .commit()
                .unwrap();
        }
        assert_eq!(stored(&sys), first);
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        assert_eq!(t.id(), first + TRX_SYS_TRX_ID_WRITE_MARGIN);
        assert_eq!(stored(&sys), first + TRX_SYS_TRX_ID_WRITE_MARGIN);
        // A restart never reuses ids.
        let (sys2, _) = reopen(&sys);
        assert!(sys2.max_trx_id() > t.id());
        assert_eq!(sys2.max_trx_id() % TRX_SYS_TRX_ID_WRITE_MARGIN, 0);
    }

    #[test]
    fn begin_and_commit_read_only() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_allocate();
        assert_eq!(t.state(), TrxState::NotStarted);
        // Committing a transaction that is not started does nothing.
        t.commit().unwrap();
        t.start().unwrap();
        assert_eq!(t.start(), Err(DbErr::Error));
        assert_eq!(t.state(), TrxState::Active);
        assert_eq!(t.no(), u64::MAX);
        assert!(sys.trx_is_active(t.id()));
        assert_eq!(sys.min_trx_id(), t.id());
        t.commit().unwrap();
        assert_eq!(t.state(), TrxState::NotStarted);
        // No undo: no trx number assigned and nothing in the history.
        assert_eq!(t.no(), u64::MAX);
        assert!(!sys.trx_is_active(t.id()));
        assert!(sys.trx_list().is_empty());
        assert_eq!(sys.history_len(), 0);
    }

    #[test]
    fn isolation_level_is_seen_by_lock_trait() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_begin(IsolationLevel::ReadCommitted).unwrap();
        assert_eq!(
            LockTrx::isolation_level(&*t),
            IsolationLevel::ReadCommitted
        );
        t.set_isolation_level(IsolationLevel::Serializable);
        assert_eq!(
            LockTrx::isolation_level(&*t),
            IsolationLevel::Serializable
        );
    }

    #[test]
    fn report_assigns_undo_numbers_and_roll_ptrs() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        let r0 = insert(&t, b"a");
        let r1 = update(&t, b"b", b"old", false);
        let r2 = insert(&t, b"c");
        assert!(r0.is_insert && !r1.is_insert && r2.is_insert);
        assert_eq!(t.get_undo_no(), 3);
        assert_eq!(LockTrx::undo_no(&*t), 3);
        assert_ne!(r0.page_no, r1.page_no);
        assert_eq!(r0.page_no, r2.page_no);
        // The roll pointers address the records.
        let rec = sys.undo_rec(r1).unwrap();
        let p = trx_undo_rec_parse(&rec, 1).unwrap();
        assert_eq!(p.pars.rec_type, TRX_UNDO_UPD_EXIST_REC);
        assert_eq!(p.pars.undo_no, 1);
        assert_eq!(p.update[0].1.data, Some(&b"old"[..]));
        let rec = sys.undo_rec(r2).unwrap();
        assert_eq!(
            trx_undo_rec_parse(&rec, 1).unwrap().row_ref[0].data,
            Some(&b"c"[..])
        );
        // Not started: no undo.
        let t2 = sys.trx_allocate();
        assert_eq!(
            t2.report_insert(1, &[UndoField::new(b"x")]),
            Err(DbErr::Error)
        );
        t.commit().unwrap();
        check_space(&sys);
    }

    #[test]
    fn commit_puts_update_undo_in_history_with_trx_no() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t1 = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        let t2 = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        update(&t1, b"k", b"v", true);
        update(&t2, b"k2", b"v2", false);
        insert(&t2, b"i");
        let (hdr1, off1) = {
            let i = t1.lock_inner();
            let u = i.update_undo.as_ref().unwrap();
            assert!(u.del_marks);
            (u.hdr_page_no, u.hdr_offset)
        };
        let max_before = sys.max_trx_id();
        t2.commit().unwrap();
        // The trx number comes from the id counter.
        assert_eq!(t2.no(), max_before);
        assert_eq!(sys.history_len(), 1);
        t1.commit().unwrap();
        assert_eq!(t1.no(), max_before + 1);
        assert_eq!(sys.history_len(), 2);
        assert_eq!(history_len_on_disk(&sys), 2);
        {
            let mut g = sys.io().lock();
            let p = undo_page(&mut *g, 0, hdr1).unwrap();
            let h = p.log_header(off1).unwrap();
            assert_eq!(h.trx_no(), max_before + 1);
            assert_eq!(h.trx_id(), t1.id());
            assert!(h.del_marks());
        }
        // rseg->last_* is the oldest log in the history: t2's.
        let rseg = sys.rseg(0).unwrap().lock();
        assert_eq!(rseg.last_trx_no, max_before);
        assert!(!rseg.last_del_marks);
        // Both small update logs are cached; the insert log too.
        assert_eq!(rseg.update_undo_cached.len(), 2);
        assert_eq!(rseg.insert_undo_cached.len(), 1);
        assert!(
            rseg.update_undo_list.is_empty()
                && rseg.insert_undo_list.is_empty()
        );
        drop(rseg);
        // The history survives a restart.
        let (sys2, rec) = reopen(&sys);
        assert!(rec.is_empty());
        assert_eq!(sys2.history_len(), 2);
        let rseg = sys2.rseg(0).unwrap().lock();
        assert_eq!(rseg.last_trx_no, max_before);
        assert_eq!(rseg.update_undo_cached.len(), 2);
        check_space(&sys);
    }

    #[test]
    fn large_update_log_is_not_cached_and_counts_in_history_size() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        let old = vec![9u8; 3000];
        for i in 0..12u8 {
            update(&t, &[i], &old, false);
        }
        let (id, size) = {
            let i = t.lock_inner();
            let u = i.update_undo.as_ref().unwrap();
            (u.id, u.size)
        };
        assert!(size > 1);
        t.commit().unwrap();
        let mut g = sys.io().lock();
        let h = RsegHeader::new_checked(g.page_now(0, RSEG_PAGE).unwrap())
            .unwrap();
        assert_eq!(h.undo_slot(id), FILL_NULL);
        assert_eq!(h.history_size(), size);
        drop(g);
        assert!(sys.rseg(0).unwrap().lock().update_undo_cached.is_empty());
    }

    #[tokio::test]
    async fn rollback_applies_undo_in_reverse_and_ends_trx() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        let mut expect = Vec::new();
        for i in 0..40u8 {
            let k = vec![i; 300];
            let rp = if i % 3 == 0 {
                update(&t, &k, b"o", i % 2 == 0)
            } else {
                insert(&t, &k)
            };
            expect.push((i as u64, k, rp));
        }
        let mut row = FakeRow::default();
        t.rollback(&mut row).await.unwrap();
        assert_eq!(row.undo_nos(), (0..40).rev().collect::<Vec<_>>());
        for ((_, no, key, rp), (eno, ekey, erp)) in
            row.undone.iter().zip(expect.iter().rev())
        {
            assert_eq!((no, key, rp), (eno, ekey, erp));
        }
        assert_eq!(row.undone[0].0, TRX_UNDO_UPD_EXIST_REC);
        assert_eq!(row.undone[1].0, TRX_UNDO_INSERT_REC);
        assert!(row.undone.iter().any(|u| u.0 == TRX_UNDO_DEL_MARK_REC));
        assert_eq!(t.state(), TrxState::NotStarted);
        assert_eq!(t.get_undo_no(), 0);
        // As in 1.0.6, the (now empty) update undo log is committed into
        // the history.
        assert_eq!(sys.history_len(), 1);
        assert!(sys.trx_list().is_empty());
        check_space(&sys);
        // Rolling back a transaction that is not started does nothing.
        t.rollback(&mut row).await.unwrap();
        assert_eq!(row.undone.len(), 40);
    }

    #[tokio::test]
    async fn rollback_releases_locks() {
        let lock_sys = LockSys::new();
        let (sys, _) =
            TrxSys::open(shared_io(fresh_io()), lock_sys.clone()).unwrap();
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        let h: TrxHandle = t.clone();
        let _ = lock_sys.lock_table(0, &h, 42, LockMode::IX).unwrap();
        assert_eq!(lock_sys.n_locks(), 1);
        insert(&t, b"x");
        // A partial rollback keeps the locks.
        let mut row = FakeRow::default();
        t.savepoint_take(b"s").unwrap();
        insert(&t, b"y");
        assert!(t.savepoint_rollback(Some(b"s"), &mut row).await.unwrap());
        assert_eq!(lock_sys.n_locks(), 1);
        t.rollback(&mut row).await.unwrap();
        assert_eq!(lock_sys.n_locks(), 0);
        assert_eq!(lock_sys.n_trxs(), 0);
        assert_eq!(row.undo_nos(), vec![1, 0]);
    }

    #[tokio::test]
    async fn commit_releases_locks() {
        let lock_sys = LockSys::new();
        let (sys, _) =
            TrxSys::open(shared_io(fresh_io()), lock_sys.clone()).unwrap();
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        let h: TrxHandle = t.clone();
        let _ = lock_sys.lock_table(0, &h, 42, LockMode::X).unwrap();
        t.commit().unwrap();
        assert_eq!(lock_sys.n_locks(), 0);
        assert_eq!(h.id(), TrxId(t.id()));
    }

    #[tokio::test]
    async fn savepoints_follow_ib_savepoint_semantics() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_allocate();
        let mut row = FakeRow::default();
        // Not started.
        assert_eq!(t.savepoint_take(b"a"), Err(DbErr::Error));
        assert_eq!(
            t.savepoint_rollback(None, &mut row).await,
            Err(DbErr::Error)
        );
        t.start().unwrap();
        // No savepoints.
        assert_eq!(t.savepoint_rollback(None, &mut row).await, Ok(false));
        insert(&t, b"0");
        t.savepoint_take(b"a").unwrap(); // at 1
        insert(&t, b"1");
        update(&t, b"2", b"o", false);
        t.savepoint_take(b"b").unwrap(); // at 3
        insert(&t, b"3");
        t.savepoint_take(b"c").unwrap(); // at 4
        insert(&t, b"4");
        // Re-taking replaces and moves to the end.
        t.savepoint_take(b"b").unwrap(); // at 5
        insert(&t, b"5");
        let names = |t: &Trx| -> Vec<Vec<u8>> {
            t.lock_inner().savepoints.iter().map(|s| s.name.clone()).collect()
        };
        assert_eq!(
            names(&t),
            vec![b"a".to_vec(), b"c".to_vec(), b"b".to_vec()]
        );
        // Unknown name.
        assert_eq!(
            t.savepoint_rollback(Some(b"zz"), &mut row).await,
            Ok(false)
        );
        assert!(!t.savepoint_release(b"zz"));
        // Roll back to c: undoes 5 and 4, drops b (later), keeps c.
        assert!(t.savepoint_rollback(Some(b"c"), &mut row).await.unwrap());
        assert_eq!(row.undo_nos(), vec![5, 4]);
        assert_eq!(names(&t), vec![b"a".to_vec(), b"c".to_vec()]);
        assert_eq!(t.get_undo_no(), 4);
        assert_eq!(t.lock_inner().last_sql_stat_start.least_undo_no, 4);
        // New work continues the undo numbers from the savepoint.
        assert_eq!(insert(&t, b"4b").is_insert, true);
        assert_eq!(t.get_undo_no(), 5);
        // Rolling back to the same savepoint again.
        assert!(t.savepoint_rollback(Some(b"c"), &mut row).await.unwrap());
        assert_eq!(row.undo_nos(), vec![5, 4, 4]);
        // Release removes only that savepoint.
        assert!(t.savepoint_release(b"c"));
        assert_eq!(names(&t), vec![b"a".to_vec()]);
        // NULL name: the first savepoint.
        assert!(t.savepoint_rollback(None, &mut row).await.unwrap());
        assert_eq!(row.undo_nos(), vec![5, 4, 4, 3, 2, 1]);
        assert_eq!(row.undone[4].0, TRX_UNDO_UPD_EXIST_REC);
        assert_eq!(t.state(), TrxState::Active);
        t.commit().unwrap();
        assert!(t.lock_inner().savepoints.is_empty());
        check_space(&sys);
        // The committed rows: insert 0 stays; the update log is empty but
        // goes to the history.
        assert_eq!(sys.history_len(), 1);
    }

    #[tokio::test]
    async fn partial_rollback_frees_emptied_pages() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        insert(&t, b"keep");
        t.savepoint_take(b"s").unwrap();
        for i in 0..60u8 {
            insert(&t, &vec![i; 1000]);
        }
        let size = t.lock_inner().insert_undo.as_ref().unwrap().size;
        assert!(size >= 4);
        let mut row = FakeRow::default();
        assert!(t.savepoint_rollback(Some(b"s"), &mut row).await.unwrap());
        assert_eq!(row.undone.len(), 60);
        {
            let i = t.lock_inner();
            let u = i.insert_undo.as_ref().unwrap();
            assert_eq!(u.size, 1);
            assert_eq!(u.last_page_no, u.hdr_page_no);
            assert!(!u.empty);
            assert_eq!(u.top_undo_no, 0);
        }
        check_space(&sys);
        // Writing after the rollback appends after record 0.
        insert(&t, b"again");
        let mut row = FakeRow::default();
        t.rollback(&mut row).await.unwrap();
        assert_eq!(
            row.undone.iter().map(|u| u.2.clone()).collect::<Vec<_>>(),
            vec![b"again".to_vec(), b"keep".to_vec()]
        );
        check_space(&sys);
    }

    #[tokio::test]
    async fn rollback_error_from_row_layer_is_returned() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        insert(&t, b"a");
        insert(&t, b"b");
        let mut row = FakeRow { fail_at: Some(1), ..FakeRow::default() };
        assert_eq!(t.rollback(&mut row).await, Err(DbErr::Error));
        assert_eq!(t.state(), TrxState::Active);
        // Retrying continues where it stopped (record 0 was popped).
        let mut row = FakeRow::default();
        t.rollback(&mut row).await.unwrap();
        assert!(row.undone.is_empty());
        assert_eq!(t.state(), TrxState::NotStarted);
    }

    #[test]
    fn prepare_needs_xid_space() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        insert(&t, b"a");
        // Without support_xa (the 1.0.6 embedded default) the header has
        // no XID space: writing the XID would overwrite the first record.
        assert_eq!(t.prepare(Xid::NULL), Err(DbErr::Error));
        assert_eq!(t.state(), TrxState::Active);
        t.commit().unwrap();
    }

    #[test]
    fn round_robin_skips_the_system_rseg() {
        use crate::trx::trx0sys::TrxSysState;
        let (sys, _) = open(shared_io(fresh_io()));
        // Only the system rseg exists in 1.0.6: always 0.
        let mut st = TrxSysState::default();
        for _ in 0..3 {
            assert_eq!(sys.assign_rseg(&mut st), 0);
        }
    }

    #[tokio::test]
    async fn crash_recovery_rolls_back_active_and_keeps_prepared() {
        let (sys, _) = open(shared_io(fresh_io()));
        // Committed: nothing to recover.
        let c = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        update(&c, b"c", b"o", false);
        c.commit().unwrap();
        // Active with both logs.
        let a = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        a.set_dict_operation(TrxDictOp::Table, 77);
        insert(&a, b"a0");
        update(&a, b"a1", b"o", true);
        insert(&a, b"a2");
        // Prepared.
        let p = sys.trx_allocate();
        p.set_support_xa(true);
        p.start().unwrap();
        insert(&p, b"p0");
        let mut xid = Xid::NULL;
        xid.format_id = 1;
        xid.gtrid_length = 2;
        xid.data[..2].copy_from_slice(b"gt");
        p.prepare(xid).unwrap();
        assert_eq!(p.state(), TrxState::Prepared);
        // Active, read only: leaves no trace.
        let _r = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();

        let (sys2, rec) = reopen(&sys);
        assert_eq!(rec.len(), 2);
        let ra = rec.iter().find(|t| t.id() == a.id()).unwrap();
        let rp = rec.iter().find(|t| t.id() == p.id()).unwrap();
        assert_eq!(ra.state(), TrxState::Active);
        assert_eq!(ra.get_undo_no(), 3);
        assert_eq!(ra.no(), u64::MAX);
        {
            let i = ra.lock_inner();
            assert!(i.is_recovered);
            assert_eq!((i.dict_operation, i.table_id), (TrxDictOp::Table, 77));
        }
        assert_eq!(rp.state(), TrxState::Prepared);
        assert_eq!(rp.lock_inner().xid, xid);
        assert!(sys2.trx_is_active(a.id()));
        assert!(sys2.trx_is_active(p.id()));
        assert!(sys2.max_trx_id() > p.id());

        let mut row = FakeRow::default();
        sys2.rollback_or_clean_recovered(&rec, &mut row).await.unwrap();
        assert_eq!(row.undo_nos(), vec![2, 1, 0]);
        assert_eq!(ra.state(), TrxState::NotStarted);
        assert!(!sys2.trx_is_active(a.id()));
        assert_eq!(rp.state(), TrxState::Prepared);
        // The prepared one can still be committed by the client.
        rp.commit().unwrap();
        assert!(sys2.trx_list().is_empty());
        assert_eq!(sys2.history_len(), 2);
        check_space(&sys2);

        // After a clean restart there is nothing left.
        let (_sys3, rec) = reopen(&sys2);
        assert!(rec.is_empty());
    }

    #[test]
    fn committed_in_memory_is_cleaned_at_startup() {
        let (sys, _) = open(shared_io(fresh_io()));
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
        insert(&t, &[1; 3000]);
        insert(&t, &[2; 3000]);
        insert(&t, &[3; 3000]);
        insert(&t, &[4; 3000]);
        insert(&t, &[5; 3000]);
        insert(&t, &[6; 3000]);
        // Simulate a crash after the insert undo state was set to
        // TO_FREE but before it was freed.
        {
            let rseg = sys.rseg(0).unwrap().lock();
            let mut i = t.lock_inner();
            let u = i.insert_undo.as_mut().unwrap();
            let st = crate::trx::trx0undo::trx_undo_set_state_at_finish(
                &mut *sys.io().lock(),
                &rseg,
                u,
            )
            .unwrap();
            assert_eq!(st, TrxUndoState::ToFree);
        }
        let (sys2, rec) = reopen(&sys);
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].state(), TrxState::CommittedInMemory);
        futures_lite_block_on(
            sys2.rollback_or_clean_recovered(&rec, &mut FakeRow::default()),
        )
        .unwrap();
        assert!(sys2.trx_list().is_empty());
        let mut g = sys2.io().lock();
        let h = RsegHeader::new_checked(g.page_now(0, RSEG_PAGE).unwrap())
            .unwrap();
        assert!((0..1024).all(|n| h.undo_slot(n) == FILL_NULL));
        drop(g);
        check_space(&sys2);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]
        /// Random writes interleaved with savepoints and rollbacks to
        /// them: each rollback undoes exactly the records written since
        /// the savepoint, newest first, and the space stays consistent.
        #[test]
        fn random_savepoint_rollbacks(
            ops in proptest::collection::vec((0u8..6, 1usize..2500), 1..60)
        ) {
            let (sys, _) = open(shared_io(fresh_io()));
            let t = sys.trx_begin(IsolationLevel::RepeatableRead).unwrap();
            // Model: live undo numbers and their keys; savepoints by name.
            let mut live: Vec<(u64, Vec<u8>)> = Vec::new();
            let mut saves: Vec<(u8, u64)> = Vec::new();
            let mut row = FakeRow::default();
            for (n, (op, len)) in ops.into_iter().enumerate() {
                let key = vec![n as u8; len];
                match op {
                    0 | 1 => { insert(&t, &key); live.push((t.get_undo_no() - 1, key)); }
                    2 => { update(&t, &key, b"o", len % 2 == 0); live.push((t.get_undo_no() - 1, key)); }
                    3 => {
                        let name = (len % 3) as u8;
                        t.savepoint_take(&[name]).unwrap();
                        saves.retain(|s| s.0 != name);
                        saves.push((name, t.get_undo_no()));
                    }
                    _ => {
                        let name = (len % 3) as u8;
                        let before = row.undone.len();
                        let found = futures_lite_block_on(t.savepoint_rollback(Some(&[name]), &mut row)).unwrap();
                        let pos = saves.iter().position(|s| s.0 == name);
                        proptest::prop_assert_eq!(found, pos.is_some());
                        if let Some(p) = pos {
                            let limit = saves[p].1;
                            saves.truncate(p + 1);
                            let mut expect = Vec::new();
                            while live.last().is_some_and(|l| l.0 >= limit) {
                                expect.push(live.pop().unwrap());
                            }
                            let got: Vec<(u64, Vec<u8>)> = row.undone[before..].iter().map(|u| (u.1, u.2.clone())).collect();
                            proptest::prop_assert_eq!(got, expect);
                            proptest::prop_assert_eq!(t.get_undo_no(), limit);
                        }
                    }
                }
            }
            check_space(&sys);
            let before = row.undone.len();
            futures_lite_block_on(t.rollback(&mut row)).unwrap();
            let got: Vec<u64> = row.undone[before..].iter().map(|u| u.1).collect();
            let expect: Vec<u64> = live.iter().rev().map(|l| l.0).collect();
            proptest::prop_assert_eq!(got, expect);
            check_space(&sys);
        }
    }

    fn futures_lite_block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }
}
