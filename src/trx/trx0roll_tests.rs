//! Tests of the transaction system, the transaction lifecycle, rollback
//! and savepoints, with a fake row layer.

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::{FilePages, waiting};
    use std::{sync::Arc, time::Duration};

    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use crate::{
        fil::fil0types::FILL_NULL,
        fsp::{
            fsp0fsp::fsp_validate,
            fsp0io::{FspIo, MemSpaces},
            fsp0sys::create_system_tablespace,
        },
        fut::fut0lst::flst_get_len,
        innodb::innodb0types::{DbErr, Lsn, TrxId},
        lock::{
            lock0lock::LockSys,
            lock0trx::{IsolationLevel, LockTrx, TrxHandle},
            lock0types::LockMode,
        },
        log::log0log::Log,
        mtr::mtr0env::PageEnv,
        page::page0types::PageWrite,
        read::read0read::ReadView,
        tests::{
            test0pool::{PoolFixture, PoolOpts, pool_from_env},
            test0rules::{Plant, finds},
        },
        trx::{
            trx0purge::{PurgeRec, RowPurge, TrxPurge},
            trx0rec::{
                ModifyOp, ModifyRec, NoExtern, RollPtr, TRX_UNDO_DEL_MARK_REC,
                TRX_UNDO_INSERT_REC, TRX_UNDO_UPD_EXIST_REC,
                UPD_NODE_NO_ORD_CHANGE, UndoField, trx_undo_rec_parse,
            },
            trx0roll::{RowUndo, UndoRecToApply},
            trx0rseg::{RsegHeader, TRX_RSEG, TRX_RSEG_HISTORY},
            trx0sys::{
                TRX_SYS_PAGE_NO, TRX_SYS_TRX_ID_WRITE_MARGIN, TrxSys,
                TrxSysHeader, trx_sys_create_rsegs,
            },
            trx0trx::Trx,
            trx0types::{TrxDictOp, TrxState},
            trx0undo::{TrxUndoState, Xid, undo_page},
        },
    };

    const RSEG_PAGE: u32 = 6;

    async fn fresh_io() -> MemSpaces {
        let mut io = MemSpaces::new();
        io.create_space(0, 640);
        waiting(&mut io, |io| create_system_tablespace(io, 640))
            .await
            .unwrap();
        io
    }

    async fn open(
        io: crate::mtr::mtr0env::PageEnv,
    ) -> (TrxSys, Vec<Arc<Trx>>) {
        TrxSys::open(io, LockSys::new()).await.unwrap()
    }

    async fn image(sys: &TrxSys) -> Vec<u8> {
        // SAFETY of the downcast is not needed: tests use MemSpaces only
        // through this helper, which re-reads every page.
        let mut g = sys.io().mtr().await.unwrap();
        let n = 640;
        let mut out = Vec::with_capacity(n * 16384);
        for p in 0..n as u32 {
            out.extend_from_slice(g.page(0, p).await.unwrap());
        }
        out
    }

    async fn reopen(sys: &TrxSys) -> (TrxSys, Vec<Arc<Trx>>) {
        let mut io = MemSpaces::new();
        io.load_space(0, &image(sys).await);
        open(crate::mtr::mtr0env::PageEnv::from(io)).await
    }

    async fn insert(trx: &Trx, key: &[u8]) -> RollPtr {
        trx.report_insert(42, &[UndoField::new(key)]).await.unwrap()
    }

    /// Reports an update of field 3 (old value `old`) of the row with
    /// primary key `key` (fields: key, DB_TRX_ID, DB_ROLL_PTR, value).
    async fn update(
        trx: &Trx,
        key: &[u8],
        old: &[u8],
        del_mark: bool,
    ) -> RollPtr {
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
        trx.report_modify(42, &rec, op, cmpl, &mut NoExtern).await.unwrap()
    }

    /// A row layer that records what it is asked to undo.
    #[derive(Default)]
    struct FakeRow {
        undone: Vec<(u8, u64, Vec<u8>, RollPtr)>,
        fail_at: Option<usize>,
        /// The commit after the undo fails.
        fail_commit: bool,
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
        async fn finish(&mut self, trx: &Trx) -> Result<(), DbErr> {
            if self.fail_commit {
                trx.lock_inner().rseg_id = None;
            }
            Ok(())
        }
    }

    async fn history_len_on_disk(sys: &TrxSys) -> u32 {
        waiting(&mut sys.io().mtr().await.unwrap(), |io| {
            flst_get_len(
                io,
                0,
                crate::fut::fut0lst::FilAddr::new(
                    RSEG_PAGE,
                    TRX_RSEG + TRX_RSEG_HISTORY,
                ),
            )
        })
        .await
        .unwrap()
    }

    async fn check_space(sys: &TrxSys) {
        waiting(&mut sys.io().mtr().await.unwrap(), |io| fsp_validate(io, 0))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn open_fresh_aligns_trx_id_counter() {
        let (sys, rec) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        assert!(rec.is_empty());
        assert_eq!(sys.rseg_ids(), &[0]);
        // trx_sysf_create stores 1: align_up(1, 256) + 512.
        assert_eq!(sys.max_trx_id(), 256 + 2 * TRX_SYS_TRX_ID_WRITE_MARGIN);
        assert_eq!(sys.history_len(), 0);
    }

    #[tokio::test]
    async fn trx_ids_are_flushed_every_margin() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let stored = async |sys: &TrxSys| {
            let mut m = sys.io().mtr().await.unwrap();
            TrxSysHeader::new_checked(
                m.page(0, TRX_SYS_PAGE_NO).await.unwrap(),
            )
            .unwrap()
            .trx_id_store()
        };
        let first = sys.max_trx_id();
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        assert_eq!(t.id(), first);
        // The first id after startup is divisible by the margin: flushed.
        assert_eq!(stored(&sys).await, first);
        t.commit().await.unwrap();
        for _ in 0..TRX_SYS_TRX_ID_WRITE_MARGIN - 1 {
            sys.trx_begin(IsolationLevel::RepeatableRead)
                .await
                .unwrap()
                .commit()
                .await
                .unwrap();
        }
        assert_eq!(stored(&sys).await, first);
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        assert_eq!(t.id(), first + TRX_SYS_TRX_ID_WRITE_MARGIN);
        assert_eq!(stored(&sys).await, first + TRX_SYS_TRX_ID_WRITE_MARGIN);
        // A restart never reuses ids.
        let (sys2, _) = reopen(&sys).await;
        assert!(sys2.max_trx_id() > t.id());
        assert_eq!(sys2.max_trx_id() % TRX_SYS_TRX_ID_WRITE_MARGIN, 0);
    }

    #[tokio::test]
    async fn begin_and_commit_read_only() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_allocate();
        assert_eq!(t.state(), TrxState::NotStarted);
        // Committing a transaction that is not started does nothing.
        t.commit().await.unwrap();
        t.start().await.unwrap();
        assert_eq!(t.start().await, Err(DbErr::Error));
        assert_eq!(t.state(), TrxState::Active);
        assert_eq!(t.no(), u64::MAX);
        assert!(sys.trx_is_active(t.id()));
        assert_eq!(sys.min_trx_id(), t.id());
        t.commit().await.unwrap();
        assert_eq!(t.state(), TrxState::NotStarted);
        // No undo: no trx number assigned and nothing in the history.
        assert_eq!(t.no(), u64::MAX);
        assert!(!sys.trx_is_active(t.id()));
        assert!(sys.trx_list().is_empty());
        assert_eq!(sys.history_len(), 0);
        // The next one gets an id, though the list was empty.
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        assert!(sys.trx_is_active(t.id()));
    }

    #[tokio::test]
    async fn isolation_level_is_seen_by_lock_trait() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::ReadCommitted).await.unwrap();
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

    #[tokio::test]
    async fn report_assigns_undo_numbers_and_roll_ptrs() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let r0 = insert(&t, b"a").await;
        let r1 = update(&t, b"b", b"old", false).await;
        let r2 = insert(&t, b"c").await;
        assert!(r0.is_insert && !r1.is_insert && r2.is_insert);
        assert_eq!(t.get_undo_no(), 3);
        assert_eq!(LockTrx::undo_no(&*t), 3);
        assert_ne!(r0.page_no, r1.page_no);
        assert_eq!(r0.page_no, r2.page_no);
        // The roll pointers address the records.
        let rec = sys.undo_rec(r1).await.unwrap();
        let p = trx_undo_rec_parse(&rec, 1).unwrap();
        assert_eq!(p.pars.rec_type, TRX_UNDO_UPD_EXIST_REC);
        assert_eq!(p.pars.undo_no, 1);
        assert_eq!(p.update[0].1.data, Some(&b"old"[..]));
        let rec = sys.undo_rec(r2).await.unwrap();
        assert_eq!(
            trx_undo_rec_parse(&rec, 1).unwrap().row_ref[0].data,
            Some(&b"c"[..])
        );
        // Not started: no undo.
        let t2 = sys.trx_allocate();
        assert_eq!(
            t2.report_insert(1, &[UndoField::new(b"x")]).await,
            Err(DbErr::Error)
        );
        t.commit().await.unwrap();
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn commit_puts_update_undo_in_history_with_trx_no() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t1 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let t2 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        update(&t1, b"k", b"v", true).await;
        update(&t2, b"k2", b"v2", false).await;
        insert(&t2, b"i").await;
        let (hdr1, off1) = {
            let i = t1.undo_logs();
            let u = i.update_undo.as_ref().unwrap();
            assert!(u.del_marks);
            (u.hdr_page_no, u.hdr_offset)
        };
        let max_before = sys.max_trx_id();
        t2.commit().await.unwrap();
        // The trx number comes from the id counter.
        assert_eq!(t2.no(), max_before);
        assert_eq!(sys.history_len(), 1);
        t1.commit().await.unwrap();
        assert_eq!(t1.no(), max_before + 1);
        assert_eq!(sys.history_len(), 2);
        assert_eq!(history_len_on_disk(&sys).await, 2);
        {
            let mut g = sys.io().mtr().await.unwrap();
            let p = undo_page(&mut g, 0, hdr1).unwrap();
            let h = p.log_header(off1).unwrap();
            assert_eq!(h.trx_no(), max_before + 1);
            assert_eq!(h.trx_id(), t1.id());
            assert!(h.del_marks());
        }
        // The oldest log in the history is t2's.
        let oldest = sys.rseg_hint(0).unwrap().oldest().unwrap();
        assert_eq!(oldest.trx_no, max_before);
        assert!(!oldest.del_marks);
        let rseg = sys.rseg(0).unwrap().lock();
        // Both small update logs are cached; the insert log too.
        assert_eq!(rseg.update_undo_cached.len(), 2);
        assert_eq!(rseg.insert_undo_cached.len(), 1);
        assert!(
            rseg.update_undo_list.is_empty()
                && rseg.insert_undo_list.is_empty()
        );
        drop(rseg);
        // The history survives a restart.
        let (sys2, rec) = reopen(&sys).await;
        assert!(rec.is_empty());
        assert_eq!(sys2.history_len(), 2);
        let rseg = sys2.rseg(0).unwrap().lock();
        assert_eq!(rseg.hint.oldest(), Some(oldest));
        assert_eq!(rseg.update_undo_cached.len(), 2);
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn large_update_log_is_not_cached_and_counts_in_history_size() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let old = vec![9u8; 3000];
        for i in 0..12u8 {
            update(&t, &[i], &old, false).await;
        }
        let (id, size) = {
            let i = t.undo_logs();
            let u = i.update_undo.as_ref().unwrap();
            (u.id, u.size)
        };
        assert!(size > 1);
        t.commit().await.unwrap();
        let mut g = sys.io().mtr().await.unwrap();
        let h = RsegHeader::new_checked(g.page(0, RSEG_PAGE).await.unwrap())
            .unwrap();
        assert_eq!(h.undo_slot(id), FILL_NULL);
        assert_eq!(h.history_size(), size);
        drop(g);
        assert!(sys.rseg(0).unwrap().lock().update_undo_cached.is_empty());
    }

    #[tokio::test]
    async fn rollback_applies_undo_in_reverse_and_ends_trx() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut expect = Vec::new();
        for i in 0..40u8 {
            let k = vec![i; 300];
            let rp = if i % 3 == 0 {
                update(&t, &k, b"o", i % 2 == 0).await
            } else {
                insert(&t, &k).await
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
        check_space(&sys).await;
        // Rolling back a transaction that is not started does nothing.
        t.rollback(&mut row).await.unwrap();
        assert_eq!(row.undone.len(), 40);
    }

    /// A page that somebody has latched, and that keeps the checkpoint back.
    struct FullLog {
        io: PageEnv,
        log: Arc<Log>,
        oldest: Lsn,
    }

    impl FullLog {
        const LEAF: u32 = 500;
        const OTHER: u32 = 501;

        async fn write(&self, page: u32) {
            let mut m = self.io.mtr_nested().await.unwrap();
            m.page_mut(0, page).await.unwrap().write_bytes(100, &[1; 8000]);
            m.commit().await.unwrap();
        }

        /// Writes so much that nobody gets log space before the next
        /// checkpoint.
        async fn fill(&self) {
            let max_age = self.log.ages().unwrap().max_checkpoint_age;
            while self.log.get_lsn() - self.oldest <= max_age {
                self.write(Self::OTHER).await;
            }
        }
    }

    impl RowUndo for FullLog {
        async fn undo_insert(
            &mut self,
            _: &Trx,
            _: &UndoRecToApply,
        ) -> Result<(), DbErr> {
            self.fill().await;
            Ok(())
        }
        async fn undo_modify(
            &mut self,
            _: &Trx,
            _: &UndoRecToApply,
        ) -> Result<(), DbErr> {
            unreachable!()
        }
    }

    impl RowPurge for FullLog {
        async fn purge(
            &mut self,
            _: &PurgeRec,
            _: &ReadView,
        ) -> Result<(), DbErr> {
            self.fill().await;
            Ok(())
        }
    }

    /// Nobody waits for log space with the rollback segment locked. The
    /// checkpoint may need a page that is latched by a writer, which waits
    /// for the segment.
    #[rstest]
    #[tokio::test]
    async fn a_full_log_does_not_block_the_rollback_segment(
        #[values("commit", "prepare", "rollback", "purge")] op: &str,
    ) {
        let mut opts = PoolOpts::new(pool_from_env(), 256);
        opts.log_file_size = 1 << 20;
        let fx = PoolFixture::create(&opts, &[(0, 640)]).await;
        let io = fx.env();
        let mut m = io.mtr().await.unwrap();
        waiting(&mut m, |io| create_system_tablespace(io, 640)).await.unwrap();
        m.commit().await.unwrap();
        for page in [FullLog::LEAF, FullLog::OTHER] {
            m.page_create(0, page).unwrap();
            m.commit().await.unwrap();
        }
        let sys = open(io.clone()).await.0;
        let begin = || sys.trx_begin(IsolationLevel::RepeatableRead);
        let trx = begin().await.unwrap();
        trx.set_support_xa(op == "prepare");
        if op == "purge" {
            update(&trx, b"a", b"o", true).await;
            trx.commit().await.unwrap();
        } else {
            insert(&trx, b"a").await;
        }
        let writer = begin().await.unwrap();

        let pool = &fx.stack.pool;
        fx.log.make_checkpoint_at(pool, None, true).await.unwrap();
        let oldest = fx.log.get_lsn();
        let mut full = FullLog { io: io.clone(), log: fx.log.clone(), oldest };
        full.write(FullLog::LEAF).await;
        let mut leaf = io.mtr_nested().await.unwrap();
        leaf.page_mut(0, FullLog::LEAF).await.unwrap();
        let task = match op {
            "commit" | "prepare" => {
                full.fill().await;
                let xa = op == "prepare";
                tokio::spawn(async move {
                    if xa {
                        trx.prepare(Xid::default()).await
                    } else {
                        trx.commit().await
                    }
                })
            }
            "rollback" => {
                tokio::spawn(async move { trx.rollback(&mut full).await })
            }
            _ => {
                let purge = TrxPurge::new(&sys);
                tokio::spawn(
                    async move { purge.run_until_idle(&mut full).await },
                )
            }
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished(), "it did not wait for log space");
        // Another change needs log space first, too, so it can't show whether
        // the segment is free.
        for &id in sys.rseg_ids() {
            let rseg = sys.rseg(id).unwrap().try_lock();
            let rseg = rseg.expect("the rollback segment is locked");
            let mut m = io.mtr_nested().await.unwrap();
            let page = m.try_page(rseg.pages.space, rseg.pages.page_no);
            assert!(page.is_ok(), "the page of the segment is latched");
        }
        leaf.commit().await.unwrap();
        let limit = Duration::from_secs(20);
        let end = tokio::time::timeout(limit, task).await;
        end.expect("it waits forever").unwrap().unwrap();
        let end = tokio::time::timeout(limit, insert(&writer, b"b")).await;
        end.expect("the next change waits forever");
    }

    /// Old versions are read while somebody else has the rollback segment.
    #[tokio::test]
    async fn a_locked_rollback_segment_does_not_block_reads() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let trx = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let pos = insert(&trx, b"a").await;
        let rseg = sys.rseg(pos.rseg_id as usize).unwrap().clone();
        let _locked = rseg.lock();
        let read = sys.undo_rec(pos);
        let rec = tokio::time::timeout(Duration::from_secs(20), read).await;
        rec.expect("it waits for the rollback segment").unwrap();
    }

    #[tokio::test]
    async fn rollback_releases_locks() {
        let lock_sys = LockSys::new();
        let (sys, _) = TrxSys::open(
            crate::mtr::mtr0env::PageEnv::from(fresh_io().await),
            lock_sys.clone(),
        )
        .await
        .unwrap();
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let h: TrxHandle = t.clone();
        let _ = lock_sys.lock_table(0, &h, 42, LockMode::IX).unwrap();
        assert_eq!(lock_sys.n_locks(), 1);
        insert(&t, b"x").await;
        // A partial rollback keeps the locks.
        let mut row = FakeRow::default();
        t.savepoint_take(b"s").unwrap();
        insert(&t, b"y").await;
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
        let (sys, _) = TrxSys::open(
            crate::mtr::mtr0env::PageEnv::from(fresh_io().await),
            lock_sys.clone(),
        )
        .await
        .unwrap();
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let h: TrxHandle = t.clone();
        let _ = lock_sys.lock_table(0, &h, 42, LockMode::X).unwrap();
        t.commit().await.unwrap();
        assert_eq!(lock_sys.n_locks(), 0);
        assert_eq!(h.id(), TrxId(t.id()));
    }

    #[tokio::test]
    async fn savepoints_follow_ib_savepoint_semantics() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_allocate();
        let mut row = FakeRow::default();
        // Not started.
        assert_eq!(t.savepoint_take(b"a"), Err(DbErr::Error));
        assert_eq!(
            t.savepoint_rollback(None, &mut row).await,
            Err(DbErr::Error)
        );
        t.start().await.unwrap();
        // No savepoints.
        assert_eq!(t.savepoint_rollback(None, &mut row).await, Ok(false));
        insert(&t, b"0").await;
        t.savepoint_take(b"a").unwrap(); // at 1
        insert(&t, b"1").await;
        update(&t, b"2", b"o", false).await;
        t.savepoint_take(b"b").unwrap(); // at 3
        insert(&t, b"3").await;
        t.savepoint_take(b"c").unwrap(); // at 4
        insert(&t, b"4").await;
        // Re-taking replaces and moves to the end.
        t.savepoint_take(b"b").unwrap(); // at 5
        insert(&t, b"5").await;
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
        assert_eq!(insert(&t, b"4b").await.is_insert, true);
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
        t.commit().await.unwrap();
        assert!(t.lock_inner().savepoints.is_empty());
        check_space(&sys).await;
        // The committed rows: insert 0 stays; the update log is empty but
        // goes to the history.
        assert_eq!(sys.history_len(), 1);
    }

    #[tokio::test]
    async fn partial_rollback_frees_emptied_pages() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&t, b"keep").await;
        t.savepoint_take(b"s").unwrap();
        for i in 0..60u8 {
            insert(&t, &vec![i; 1000]).await;
        }
        let size = t.undo_logs().insert_undo.as_ref().unwrap().size;
        assert!(size >= 4);
        let mut row = FakeRow::default();
        assert!(t.savepoint_rollback(Some(b"s"), &mut row).await.unwrap());
        assert_eq!(row.undone.len(), 60);
        {
            let i = t.undo_logs();
            let u = i.insert_undo.as_ref().unwrap();
            assert_eq!(u.size, 1);
            assert_eq!(u.last_page_no, u.hdr_page_no);
            assert!(!u.empty);
            assert_eq!(u.top_undo_no, 0);
        }
        check_space(&sys).await;
        // Writing after the rollback appends after record 0.
        insert(&t, b"again").await;
        let mut row = FakeRow::default();
        t.rollback(&mut row).await.unwrap();
        assert_eq!(
            row.undone.iter().map(|u| u.2.clone()).collect::<Vec<_>>(),
            vec![b"again".to_vec(), b"keep".to_vec()]
        );
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn rollback_error_from_row_layer_is_returned() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&t, b"a").await;
        insert(&t, b"b").await;
        let mut row = FakeRow { fail_at: Some(1), ..FakeRow::default() };
        assert_eq!(t.rollback(&mut row).await, Err(DbErr::Error));
        assert_eq!(t.state(), TrxState::Active);
        // A retry goes on with the record that failed.
        let mut row = FakeRow::default();
        t.rollback(&mut row).await.unwrap();
        assert_eq!(row.undo_nos(), [0]);
        assert_eq!(t.state(), TrxState::NotStarted);
    }

    /// Only a rollback that goes as far back as the one that failed repairs
    /// it. Others give its error and undo nothing.
    #[tokio::test]
    async fn a_shorter_rollback_does_not_repair_a_failed_one() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for i in 0..10u8 {
            insert(&t, &[b'a' + i]).await;
        }
        let to =
            |n| Some(crate::trx::trx0types::TrxSavept { least_undo_no: n });
        let mut fails = FakeRow { fail_at: Some(3), ..FakeRow::default() };
        let r = t.general_rollback(to(2), &mut fails).await;
        assert_eq!(r, Err(DbErr::Error));
        let left = t.get_undo_no();
        assert!(2 < left && left < 9, "{left}");
        // One that could fail doesn't replace the limit either.
        for limit in [9, left, 3] {
            let mut row = FakeRow { fail_at: Some(0), ..FakeRow::default() };
            let r = t.general_rollback(to(limit), &mut row).await;
            assert_eq!(r, Err(DbErr::Error), "{limit}");
            assert_eq!((row.undone.len(), t.get_undo_no()), (0, left));
            assert_eq!(t.failure(), Some(DbErr::Error));
        }
        // One that goes farther and fails does.
        let mut fails = FakeRow { fail_at: Some(1), ..FakeRow::default() };
        let r = t.general_rollback(to(1), &mut fails).await;
        assert_eq!(r, Err(DbErr::Error));
        let mut row = FakeRow::default();
        let r = t.general_rollback(to(2), &mut row).await;
        assert_eq!(r, Err(DbErr::Error));
        t.general_rollback(to(1), &mut row).await.unwrap();
        assert_eq!((t.get_undo_no(), t.failure()), (1, None));
        t.commit().await.unwrap();
    }

    /// The same if everything was undone, but the commit at the end failed:
    /// the transaction is still there, without its changes.
    #[tokio::test]
    async fn a_failed_commit_of_a_rollback_is_remembered() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&t, b"a").await;
        let rseg = t.lock_inner().rseg_id;
        let mut row = FakeRow { fail_commit: true, ..FakeRow::default() };
        assert_eq!(t.rollback(&mut row).await, Err(DbErr::Corruption));
        assert_eq!((t.state(), t.get_undo_no()), (TrxState::Active, 0));
        assert_eq!(t.failure(), Some(DbErr::Corruption));
        t.lock_inner().rseg_id = rseg;
        row.fail_commit = false;
        t.rollback(&mut row).await.unwrap();
        assert_eq!((t.state(), t.failure()), (TrxState::NotStarted, None));
    }

    #[tokio::test]
    async fn prepare_needs_xid_space() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&t, b"a").await;
        // Without support_xa (the 1.0.6 embedded default) the header has
        // no XID space: writing the XID would overwrite the first record.
        assert_eq!(t.prepare(Xid::NULL).await, Err(DbErr::Error));
        assert_eq!(t.state(), TrxState::Active);
        t.commit().await.unwrap();
    }

    #[tokio::test]
    async fn round_robin_skips_the_system_rseg() {
        use crate::trx::trx0sys::TrxSysState;
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        // Only the system rseg exists in 1.0.6: always 0.
        let mut st = TrxSysState::default();
        for _ in 0..3 {
            assert_eq!(sys.assign_rseg(&mut st), 0);
        }
    }

    /// With three rollback segments, the system one included.
    async fn open_with_rsegs() -> TrxSys {
        let io = crate::mtr::mtr0env::PageEnv::from(fresh_io().await);
        trx_sys_create_rsegs(&io, 3).await.unwrap();
        open(io).await.0
    }

    /// Transactions take turns with the rollback segments. Each segment
    /// keeps and reuses undo pages of its own.
    #[tokio::test]
    async fn each_rseg_reuses_its_undo_pages() {
        let sys = open_with_rsegs().await;
        let level = IsolationLevel::RepeatableRead;
        for i in 0..20 {
            let t = sys.trx_begin(level).await.unwrap();
            insert(&t, b"k").await;
            update(&t, b"k", b"o", true).await;
            assert_eq!(t.lock_inner().rseg_id, Some(1 + i % 2));
            t.commit().await.unwrap();
        }
        for id in 1..=2 {
            let rseg = sys.rseg(id).unwrap().lock();
            assert_eq!(rseg.insert_undo_cached.len(), 1);
            assert_eq!(rseg.update_undo_cached.len(), 1);
            // The header page and the two undo pages.
            assert_eq!(rseg.curr_size, 3);
        }
        check_space(&sys).await;
    }

    /// Recovery finds the transactions of all rollback segments. Those that
    /// are prepared stay, and the others are rolled back, newest first.
    #[tokio::test]
    async fn crash_recovery_with_several_rsegs() {
        let sys = open_with_rsegs().await;
        let mut trxs = Vec::new();
        for i in 0..6u8 {
            let t = sys.trx_allocate();
            t.set_support_xa(true);
            t.start().await.unwrap();
            update(&t, &[i], b"o", true).await;
            assert_eq!(t.lock_inner().rseg_id, Some(1 + usize::from(i) % 2));
            trxs.push(t);
        }
        let mut xid = Xid::NULL;
        xid.format_id = 1;
        xid.gtrid_length = 1;
        // One in each rollback segment.
        for i in [2, 3] {
            xid.data[0] = i;
            trxs[usize::from(i)].prepare(xid).await.unwrap();
        }

        let (sys, rec) = reopen(&sys).await;
        assert_eq!(rec.len(), 6);
        let mut row = FakeRow::default();
        sys.rollback_or_clean_recovered(&rec, &mut row).await.unwrap();
        let undone: Vec<_> = row.undone.iter().map(|u| u.2[0]).collect();
        assert_eq!(undone, [5, 4, 1, 0]);

        // A commit in one segment doesn't touch the other.
        let find = |i: usize| rec.iter().find(|t| t.id() == trxs[i].id());
        find(3).unwrap().commit().await.unwrap();
        let prepared = find(2).unwrap();
        assert_eq!(prepared.state(), TrxState::Prepared);
        // The logs of the rolled back ones are in the history as well.
        assert_eq!(sys.history_len(), 4 + 1);
        prepared.rollback(&mut row).await.unwrap();
        assert_eq!(row.undone.last().unwrap().2, [2]);
        assert!(sys.trx_list().is_empty());
        check_space(&sys).await;
    }

    /// One of the recovered transactions can't be rolled back. The others
    /// are, the error is returned, and that one stays open for a later try.
    /// If the error may pass, that comes right after the others. Only a
    /// shutdown stops them all.
    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn a_failed_recovered_rollback_stops_no_other(
        #[values(DbErr::Error, DbErr::Interrupted, DbErr::IoError)]
        error: DbErr,
    ) {
        /// Can't undo the row with key 2 so many times.
        struct Failing(FakeRow, DbErr, usize);
        impl RowUndo for Failing {
            async fn undo_insert(
                &mut self,
                trx: &Trx,
                rec: &UndoRecToApply,
            ) -> Result<(), DbErr> {
                let p = trx_undo_rec_parse(&rec.rec, 1)?;
                if p.row_ref[0].data == Some(&[2]) && self.2 > 0 {
                    self.2 -= 1;
                    return Err(self.1.clone());
                }
                self.0.undo_insert(trx, rec).await
            }
            async fn undo_modify(
                &mut self,
                _: &Trx,
                _: &UndoRecToApply,
            ) -> Result<(), DbErr> {
                unreachable!()
            }
        }
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let mut trxs = Vec::new();
        for i in 1..=3 {
            let level = IsolationLevel::RepeatableRead;
            let t = sys.trx_begin(level).await.unwrap();
            insert(&t, &[i]).await;
            trxs.push(t);
        }
        let (sys, rec) = reopen(&sys).await;
        let passes = error == DbErr::IoError;
        let times = if passes { 3 } else { usize::MAX };
        let mut row = Failing(FakeRow::default(), error.clone(), times);
        let r = sys.rollback_or_clean_recovered(&rec, &mut row).await;
        let undone: Vec<_> = row.0.undone.iter().map(|u| u.2[0]).collect();
        if passes {
            assert_eq!((r, undone), (Ok(()), vec![3, 1, 2]));
            assert!(sys.trx_list().is_empty());
            return check_space(&sys).await;
        }
        assert_eq!(r, Err(error.clone()));
        let stopped = error == DbErr::Interrupted;
        assert_eq!(undone, if stopped { vec![3] } else { vec![3, 1] });
        let open = |i: usize| sys.trx_is_active(trxs[i].id());
        assert_eq!([open(0), open(1), open(2)], [stopped, true, false]);

        let mut row = FakeRow::default();
        let left: Vec<_> = (rec.iter())
            .filter(|t| t.state() == TrxState::Active)
            .cloned()
            .collect();
        sys.rollback_or_clean_recovered(&left, &mut row).await.unwrap();
        assert!(sys.trx_list().is_empty());
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn crash_recovery_rolls_back_active_and_keeps_prepared() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        // Committed: nothing to recover.
        let c = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        update(&c, b"c", b"o", false).await;
        c.commit().await.unwrap();
        // Active with both logs.
        let a = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        a.set_dict_operation(TrxDictOp::Table, 77);
        insert(&a, b"a0").await;
        update(&a, b"a1", b"o", true).await;
        insert(&a, b"a2").await;
        // Prepared.
        let p = sys.trx_allocate();
        p.set_support_xa(true);
        p.start().await.unwrap();
        insert(&p, b"p0").await;
        let mut xid = Xid::NULL;
        xid.format_id = 1;
        xid.gtrid_length = 2;
        xid.data[..2].copy_from_slice(b"gt");
        p.prepare(xid).await.unwrap();
        assert_eq!(p.state(), TrxState::Prepared);
        // Active, read only: leaves no trace.
        let _r = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();

        let (sys2, rec) = reopen(&sys).await;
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
        assert!(sys2.trx_is_active(p.id()));
        // The prepared one can still be committed by the client.
        rp.commit().await.unwrap();
        assert!(sys2.trx_list().is_empty());
        assert_eq!(sys2.history_len(), 2);
        check_space(&sys2).await;

        // After a clean restart there is nothing left.
        let (_sys3, rec) = reopen(&sys2).await;
        assert!(rec.is_empty());
    }

    /// *Transactions T-A2:* after a crash anywhere in the rollback of a
    /// prepared transaction, nobody can commit the rest of it.
    /// `force_recovery` takes the transaction for active, although its undo
    /// logs are prepared.
    async fn crash_in_the_rollback_of_a_prepared(forced: bool) {
        for n in 0..5 {
            let io = PageEnv::from(fresh_io().await);
            let (sys, _) = open(io).await;
            let p = sys.trx_allocate();
            p.set_support_xa(true);
            p.start().await.unwrap();
            for key in [b"0", b"1"] {
                insert(&p, key).await;
                update(&p, key, b"o", true).await;
            }
            p.prepare(Xid::default()).await.unwrap();
            let (sys, rec) = reopen(&sys).await;
            assert_eq!(rec[0].state(), TrxState::Prepared);
            if forced {
                rec[0].lock_inner().state = TrxState::Active;
            }
            let mut row = FakeRow { fail_at: Some(n), ..Default::default() };
            let r = rec[0].rollback(&mut row).await;
            assert_eq!(r.is_ok(), n == 4);

            let (sys, rec) = reopen(&sys).await;
            assert_eq!(rec.len(), usize::from(n < 4), "{n}");
            assert!(rec.iter().all(|t| t.state() == TrxState::Active), "{n}");
            let mut row = FakeRow::default();
            sys.rollback_or_clean_recovered(&rec, &mut row).await.unwrap();
            assert!(sys.trx_list().is_empty());
            assert!(row.undo_nos().ends_with(&[1, 0]) || n >= 3, "{n}");
            check_space(&sys).await;
        }
    }

    #[rstest]
    fn a_crash_in_the_rollback_of_a_prepared_transaction(
        #[values(false, true)] forced: bool,
    ) {
        finds(Plant::RollbackStaysPrepared, || {
            crash_in_the_rollback_of_a_prepared(forced)
        });
    }

    /// The tables are found on every page of both undo logs.
    #[tokio::test]
    async fn recovered_transactions_lock_their_tables() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let a = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        a.report_insert(41, &[UndoField::new(b"a")]).await.unwrap();
        for i in 0..20 {
            update(&a, &[i; 3000], b"o", true).await;
            a.report_insert(43, &[UndoField::new(&[i; 3000])]).await.unwrap();
        }
        let c = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        c.report_insert(44, &[UndoField::new(b"c")]).await.unwrap();
        c.commit().await.unwrap();
        let (sys, rec) = reopen(&sys).await;
        for trx in &rec {
            trx.lock_tables_again([]).await.unwrap();
        }
        let locked =
            |t| sys.lock_sys().table_has(TrxId(a.id()), t, LockMode::IX);
        assert_eq!([41, 42, 43, 44].map(locked), [true, true, true, false]);
        sys.rollback_or_clean_recovered(&rec, &mut FakeRow::default())
            .await
            .unwrap();
        assert_eq!(sys.lock_sys().n_locks(), 0);
    }

    #[tokio::test]
    async fn committed_in_memory_is_cleaned_at_startup() {
        let (sys, _) =
            open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&t, &[1; 3000]).await;
        insert(&t, &[2; 3000]).await;
        insert(&t, &[3; 3000]).await;
        insert(&t, &[4; 3000]).await;
        insert(&t, &[5; 3000]).await;
        insert(&t, &[6; 3000]).await;
        // Simulate a crash after the insert undo state was set to
        // TO_FREE but before it was freed.
        {
            let rseg = sys.rseg(0).unwrap().lock();
            let mut i = t.undo_logs();
            let u = i.insert_undo.as_mut().unwrap();
            let st = crate::trx::trx0undo::trx_undo_set_state_at_finish(
                &mut sys.io().mtr().await.unwrap(),
                &rseg,
                u,
            )
            .unwrap();
            assert_eq!(st, TrxUndoState::ToFree);
        }
        let (sys2, rec) = reopen(&sys).await;
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].state(), TrxState::CommittedInMemory);
        sys2.rollback_or_clean_recovered(&rec, &mut FakeRow::default())
            .await
            .unwrap();
        assert!(sys2.trx_list().is_empty());
        let mut g = sys2.io().mtr().await.unwrap();
        let h = RsegHeader::new_checked(g.page(0, RSEG_PAGE).await.unwrap())
            .unwrap();
        assert!((0..1024).all(|n| h.undo_slot(n) == FILL_NULL));
        drop(g);
        check_space(&sys2).await;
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
            let r: Result<(), proptest::test_runner::TestCaseError> =
                crate::tests::test0utils::block(async move {
                let (sys, _) = open(crate::mtr::mtr0env::PageEnv::from(fresh_io().await)).await;
                let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
                // Model: live undo numbers and their keys; savepoints by name.
                let mut live: Vec<(u64, Vec<u8>)> = Vec::new();
                let mut saves: Vec<(u8, u64)> = Vec::new();
                let mut row = FakeRow::default();
                for (n, (op, len)) in ops.into_iter().enumerate() {
                    let key = vec![n as u8; len];
                    match op {
                        0 | 1 => { insert(&t, &key).await; live.push((t.get_undo_no() - 1, key)); }
                        2 => { update(&t, &key, b"o", len % 2 == 0).await; live.push((t.get_undo_no() - 1, key)); }
                        3 => {
                            let name = (len % 3) as u8;
                            t.savepoint_take(&[name]).unwrap();
                            saves.retain(|s| s.0 != name);
                            saves.push((name, t.get_undo_no()));
                        }
                        _ => {
                            let name = (len % 3) as u8;
                            let before = row.undone.len();
                            let found = t.savepoint_rollback(Some(&[name]), &mut row).await.unwrap();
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
                check_space(&sys).await;
                let before = row.undone.len();
                t.rollback(&mut row).await.unwrap();
                let got: Vec<u64> = row.undone[before..].iter().map(|u| u.1).collect();
                let expect: Vec<u64> = live.iter().rev().map(|l| l.0).collect();
                proptest::prop_assert_eq!(got, expect);
                check_space(&sys).await;
                    Ok(())
                });
            r?;
        }
    }
}
