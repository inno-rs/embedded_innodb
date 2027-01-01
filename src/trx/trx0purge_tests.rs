//! Tests of purge with a fake row layer.

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::{FilePages, waiting};
    use crate::mtr::mtr0stop::failure;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use parking_lot::Mutex;
    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use tokio::task::unconstrained;

    use crate::{
        fil::fil0types::FILL_NULL,
        fsp::{
            fsp0fsp::fsp_validate, fsp0io::MemSpaces,
            fsp0sys::create_system_tablespace,
        },
        fut::fut0lst::{FilAddr, flst_get_len},
        innodb::innodb0types::DbErr,
        lock::{lock0lock::LockSys, lock0trx::IsolationLevel},
        read::{
            read0read::ReadView, read0read_tests::tests::insert,
            row0vers::try_get_undo_rec,
        },
        trx::{
            trx0purge::{
                CUT_BATCHES, PURGE_BATCH_PAGES, PURGE_DISTANCE, PurgeRec,
                RowPurge, TrxPurge,
            },
            trx0rec::{
                ModifyOp, ModifyRec, NoExtern, RollPtr, TRX_UNDO_DEL_MARK_REC,
                TRX_UNDO_UPD_EXIST_REC, UPD_NODE_NO_ORD_CHANGE, UndoField,
                trx_undo_rec_parse,
            },
            trx0rseg::{
                OldestLog, RsegHeader, TRX_RSEG, TRX_RSEG_HISTORY,
                trx_rseg_header_create,
            },
            trx0sys::{PURGE_WAKE_LOGS, TrxSys},
            trx0trx::Trx,
            trx0undo::Xid,
        },
    };

    const RSEG_PAGE: u32 = 6;

    async fn sys_from(io: MemSpaces) -> TrxSys {
        TrxSys::open(crate::mtr::mtr0env::PageEnv::from(io), LockSys::new())
            .await
            .unwrap()
            .0
    }

    async fn sys() -> TrxSys {
        let mut io = MemSpaces::new();
        io.create_space(0, 1280);
        waiting(&mut io, |io| create_system_tablespace(io, 1280))
            .await
            .unwrap();
        sys_from(io).await
    }

    /// With three rollback segments. Transactions take turns with two of
    /// them, not the system one.
    async fn sys_with_rsegs() -> TrxSys {
        let mut io = MemSpaces::new();
        io.create_space(0, 1280);
        waiting(&mut io, |io| create_system_tablespace(io, 1280))
            .await
            .unwrap();
        for _ in 0..2 {
            waiting(&mut io, |io| trx_rseg_header_create(io, 0, u32::MAX - 1))
                .await
                .unwrap();
        }
        sys_from(io).await
    }

    async fn reopen(sys: &TrxSys) -> TrxSys {
        reopen_recovered(sys).await.0
    }

    /// Returns the transactions that recovery has found as well.
    async fn reopen_recovered(sys: &TrxSys) -> (TrxSys, Vec<Arc<Trx>>) {
        let mut g = sys.io().mtr().await.unwrap();
        let mut img = Vec::new();
        for p in 0..1280 {
            img.extend_from_slice(g.page(0, p).await.unwrap());
        }
        drop(g);
        let mut io = MemSpaces::new();
        io.load_space(0, &img);
        let io = crate::mtr::mtr0env::PageEnv::from(io);
        TrxSys::open(io, LockSys::new()).await.unwrap()
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Kind {
        /// Update of a non-ordering field: nothing to purge.
        Plain,
        /// Update of an ordering field.
        Ord,
        /// Delete mark.
        Del,
    }

    async fn modify(t: &Trx, key: &[u8], kind: Kind, pad: usize) -> RollPtr {
        let trx_id = [0, 0, 0, 0, 0, 1];
        let roll = [0x80, 0, 0, 0, 6, 0, 0x56];
        let val = vec![7u8; pad];
        let rec = ModifyRec {
            fields: vec![
                UndoField::new(key),
                UndoField::new(&trx_id),
                UndoField::new(&roll),
                UndoField::new(&val),
            ],
            n_unique: 1,
            info_bits: 0,
            trx_id: 1,
            roll_ptr: RollPtr::new(true, 0, 6, 0x56).to_u64(),
            ord_part: &[true, false, false, true],
            ord_fields: &[0, 3],
        };
        let upd = [3usize];
        let (op, cmpl) = match kind {
            Kind::Plain => (ModifyOp::Update(&upd), UPD_NODE_NO_ORD_CHANGE),
            Kind::Ord => (ModifyOp::Update(&upd), 0),
            Kind::Del => (ModifyOp::DelMark, 0),
        };
        t.report_modify(42, &rec, op, cmpl, &mut NoExtern).await.unwrap()
    }

    /// What purge handed over: (trx_no, undo_no, type, key).
    type Seen = Vec<(u64, u64, u8, Vec<u8>)>;

    /// Records what purge hands over.
    #[derive(Clone, Default)]
    struct FakePurge {
        seen: Arc<Mutex<Seen>>,
    }

    impl RowPurge for FakePurge {
        async fn purge(
            &mut self,
            rec: &PurgeRec,
            view: &ReadView,
        ) -> Result<(), DbErr> {
            assert!(rec.trx_no < view.low_limit_no);
            assert!(!rec.roll_ptr.is_insert);
            let p = trx_undo_rec_parse(&rec.rec, 1)?;
            assert_eq!(p.pars, rec.pars);
            let key = p.row_ref[0].data.unwrap().to_vec();
            self.seen.lock().push((
                rec.trx_no,
                rec.pars.undo_no,
                rec.pars.rec_type,
                key,
            ));
            Ok(())
        }
    }

    impl FakePurge {
        fn keys(&self) -> Vec<Vec<u8>> {
            self.seen.lock().iter().map(|s| s.3.clone()).collect()
        }
    }

    async fn history_on_disk(sys: &TrxSys) -> (u32, u32) {
        let mut g = sys.io().mtr().await.unwrap();
        let len = waiting(&mut g, |io| {
            flst_get_len(
                io,
                0,
                FilAddr::new(RSEG_PAGE, TRX_RSEG + TRX_RSEG_HISTORY),
            )
        })
        .await
        .unwrap();
        let size =
            RsegHeader::new_checked(g.page(0, RSEG_PAGE).await.unwrap())
                .unwrap()
                .history_size();
        (len, size)
    }

    async fn check_space(sys: &TrxSys) {
        waiting(&mut sys.io().mtr().await.unwrap(), |io| fsp_validate(io, 0))
            .await
            .unwrap();
    }

    async fn commit_mods(sys: &TrxSys, mods: &[(&[u8], Kind)]) -> Arc<Trx> {
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for (k, kind) in mods {
            modify(&t, k, *kind, 4).await;
        }
        t.commit().await.unwrap();
        t
    }

    #[tokio::test]
    async fn purges_in_trx_no_order_and_skips_what_needs_nothing() {
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        let t1 = commit_mods(
            &sys,
            &[(b"a1", Kind::Del), (b"a2", Kind::Plain), (b"a3", Kind::Ord)],
        )
        .await;
        // A log without delete marks or ordering changes is skipped whole.
        let _t2 =
            commit_mods(&sys, &[(b"b1", Kind::Plain), (b"b2", Kind::Plain)])
                .await;
        let t3 =
            commit_mods(&sys, &[(b"c1", Kind::Plain), (b"c2", Kind::Del)])
                .await;
        assert_eq!(sys.history_len(), 3);
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        // c1 is purged: the first record of a log with delete marks is
        // always handed over; on the same page, records that need nothing
        // are skipped after it (a2).
        assert_eq!(
            row.keys(),
            vec![
                b"a1".to_vec(),
                b"a3".to_vec(),
                b"c1".to_vec(),
                b"c2".to_vec()
            ]
        );
        let seen = row.seen.lock().clone();
        assert_eq!(seen[0].0, t1.no());
        assert_eq!((seen[0].1, seen[0].2), (0, TRX_UNDO_DEL_MARK_REC));
        assert_eq!((seen[1].1, seen[1].2), (2, TRX_UNDO_UPD_EXIST_REC));
        assert_eq!(seen[3].0, t3.no());
        assert_eq!(purge.position().0, t3.no() + 1);
        // As in 1.0.6, logs whose segment is not freed (here all three
        // share one cached segment) are cut off the history only when
        // truncation meets a log at or past the limit: a newer one.
        assert_eq!(sys.history_len(), 3);
        assert_eq!(history_on_disk(&sys).await.0, 3);
        // Purging again does not hand them over twice.
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.seen.lock().len(), 4);
        // A reader keeps t4 from being purged: purge stops at t4, and the
        // older logs are cut off.
        let reader =
            sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        reader.assign_read_view().unwrap();
        let t4 = commit_mods(&sys, &[(b"d", Kind::Del)]).await;
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.seen.lock().len(), 4);
        assert_eq!(sys.history_len(), 1);
        assert_eq!(history_on_disk(&sys).await, (1, 0));
        reader.commit().await.unwrap();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys().last().unwrap(), &b"d".to_vec());
        assert_eq!(row.seen.lock().last().unwrap().0, t4.no());
        assert_eq!(sys.history_len(), 1);
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn open_read_view_holds_purge_back() {
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        let _t1 = commit_mods(&sys, &[(b"a", Kind::Del)]).await;
        let reader =
            sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let view = reader.assign_read_view().unwrap();
        let t2 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let rp = modify(&t2, b"b", Kind::Del, 4).await;
        t2.commit().await.unwrap();
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        // The reader may still need t2's undo: only t1 is purged.
        assert_eq!(row.keys(), vec![b"a".to_vec()]);
        assert_eq!(sys.history_len(), 1);
        assert!(!view.changes_visible(t2.id()));
        assert!(try_get_undo_rec(&sys, rp, t2.id()).is_ok());
        reader.commit().await.unwrap();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), vec![b"a".to_vec(), b"b".to_vec()]);
        // t2's log stays in the history until a newer one arrives.
        assert_eq!(sys.history_len(), 1);
        // The purge view now sees t2: its history may be gone.
        assert_eq!(
            try_get_undo_rec(&sys, rp, t2.id()).map_err(failure),
            Err(DbErr::MissingHistory)
        );
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn active_trx_at_purge_start_is_not_purged() {
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        // Active (and later committed) after the purge view was taken.
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        modify(&t, b"x", Kind::Del, 4).await;
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        assert!(row.keys().is_empty());
        t.commit().await.unwrap();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), vec![b"x".to_vec()]);
    }

    #[tokio::test]
    async fn large_logs_are_freed_in_batches() {
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        let mut sizes = Vec::new();
        let mut n_recs = 0;
        for t in 0..4u8 {
            let trx =
                sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            for i in 0..40u8 {
                modify(
                    &trx,
                    &[t, i],
                    if i % 2 == 0 { Kind::Del } else { Kind::Ord },
                    1500,
                )
                .await;
                n_recs += 1;
            }
            sizes.push(trx.undo_logs().update_undo.as_ref().unwrap().size);
            trx.commit().await.unwrap();
        }
        let total: u32 = sizes.iter().sum();
        assert!(sizes.iter().all(|&s| s > 1));
        assert_eq!(history_on_disk(&sys).await, (4, total));
        let curr = sys.rseg(0).unwrap().lock().curr_size;
        let mut row = FakePurge::default();
        // One batch handles a bounded number of pages.
        let n = purge.run_batch(&mut row).await.unwrap();
        assert!(n > 0 && n <= 21, "{n}");
        assert!(row.seen.lock().len() < n_recs);
        check_space(&sys).await;
        purge.run_until_idle(&mut row).await.unwrap();
        let seen = row.seen.lock().clone();
        assert_eq!(seen.len(), n_recs);
        // Strictly increasing (trx_no, undo_no).
        assert!(seen.windows(2).all(|w| (w[0].0, w[0].1) < (w[1].0, w[1].1)));
        assert_eq!(sys.history_len(), 0);
        assert_eq!(history_on_disk(&sys).await, (0, 0));
        // The segments are freed and their slots released.
        let rseg = sys.rseg(0).unwrap().lock();
        assert_eq!(rseg.curr_size, curr - total);
        drop(rseg);
        let mut g = sys.io().mtr().await.unwrap();
        let h = RsegHeader::new_checked(g.page(0, RSEG_PAGE).await.unwrap())
            .unwrap();
        assert!((0..1024).all(|n| h.undo_slot(n) == FILL_NULL));
        drop(g);
        check_space(&sys).await;
    }

    /// With 500 undo logs in use, the log of a small transaction isn't kept
    /// for the next one, and purge frees its page (B17, T-C21).
    #[tokio::test]
    async fn a_small_log_that_is_not_cached_is_freed() {
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        let mut open = Vec::new();
        for i in 0..500u32 {
            let t =
                sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            modify(&t, &i.to_be_bytes(), Kind::Del, 4).await;
            open.push(t);
        }
        let before = sys.rseg(0).unwrap().lock().curr_size;
        commit_mods(&sys, &[(b"x", Kind::Del)]).await;
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), vec![b"x".to_vec()]);
        assert_eq!(sys.history_len(), 0);
        assert_eq!(sys.rseg(0).unwrap().lock().curr_size, before);
        for t in open {
            t.commit().await.unwrap();
        }
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn cached_segment_logs_are_purged_one_by_one() {
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        // Sequential small transactions reuse one cached update segment:
        // several logs in one page.
        let mut nos = Vec::new();
        for i in 0..5u8 {
            nos.push(commit_mods(&sys, &[(&[i], Kind::Del)]).await.no());
        }
        assert_eq!(sys.rseg(0).unwrap().lock().update_undo_cached.len(), 1);
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(
            row.seen.lock().iter().map(|s| s.0).collect::<Vec<_>>(),
            nos
        );
        assert_eq!(sys.history_len(), 5);
        // The cached segment is still usable.
        commit_mods(&sys, &[(b"z", Kind::Del)]).await;
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys().last().unwrap(), &b"z".to_vec());
        assert_eq!(row.seen.lock().len(), 6);
        assert_eq!(sys.history_len(), 6);
        assert_eq!(history_on_disk(&sys).await, (6, 0));
        check_space(&sys).await;
    }

    /// The result of `f`, which runs in another thread, while this one holds
    /// something that `f` must not wait for.
    fn beside<F>(f: F) -> F::Output
    where
        F: Future<Output: Send> + Send + 'static,
    {
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut rt = tokio::runtime::Builder::new_current_thread();
            let rt = rt.enable_all().build().unwrap();
            let _ = tell.send(rt.block_on(f));
        });
        told.recv_timeout(Duration::from_secs(20)).expect("it waits")
    }

    /// Purge locks no rollback segment in which it has nothing to do, and
    /// leaves nothing in the history of the others.
    #[tokio::test]
    async fn purge_locks_only_rsegs_with_history() {
        let sys = sys_with_rsegs().await;
        let purge = TrxPurge::new(&sys);
        let trx = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        modify(&trx, b"a", Kind::Del, 1).await;
        assert_eq!(trx.lock_inner().rseg_id, Some(1));
        trx.commit().await.unwrap();

        let _busy = sys.rseg(2).unwrap().lock();
        let row = FakePurge::default();
        let mut seen = row.clone();
        let r = beside(async move { purge.run_until_idle(&mut seen).await });
        r.unwrap();
        assert_eq!(row.seen.lock().len(), 1);
        assert_eq!(sys.history_len(), 0);
    }

    /// Purge reads the logs of all segments while transactions use them. Only
    /// the cut waits for a segment.
    #[tokio::test]
    async fn purge_reads_logs_of_segments_in_use() {
        let sys = sys_with_rsegs().await;
        let purge = TrxPurge::new(&sys);
        for i in 0..10u8 {
            commit_mods(&sys, &[(&[i], Kind::Del)]).await;
        }
        let mut in_use = Vec::new();
        for &id in sys.rseg_ids() {
            in_use.push(sys.rseg(id).unwrap().lock());
        }
        let mut row = FakePurge::default();
        let (reader, mut seen) = (purge.clone(), row.clone());
        let n = beside(async move { reader.run_batch(&mut seen).await });
        assert_eq!(n, Ok(10));
        assert_eq!(row.seen.lock().len(), 10);
        drop(in_use);
        assert_eq!(purge.run_batch(&mut row).await, Ok(0));
        assert_eq!(sys.history_len(), 0);
    }

    /// A restart finds the oldest logs in the lists, also those that purge had
    /// read, but not cut off.
    #[tokio::test]
    async fn a_restart_finds_an_uncut_history() {
        let sys = sys_with_rsegs().await;
        let mut keys = Vec::new();
        for i in 0..3 * PURGE_BATCH_PAGES as u8 {
            commit_mods(&sys, &[(&[i], Kind::Del)]).await;
            keys.push(vec![i]);
        }
        let mut row = FakePurge::default();
        TrxPurge::new(&sys).run_batch(&mut row).await.unwrap();
        assert_eq!(row.keys(), keys[..PURGE_BATCH_PAGES as usize]);
        assert_eq!(sys.history_len(), keys.len() as u64);

        let sys = reopen(&sys).await;
        let mut row = FakePurge::default();
        TrxPurge::new(&sys).run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), keys);
        assert_eq!(sys.history_len(), 0);
        check_space(&sys).await;
    }

    /// Batches that find something to purge leave the logs in the lists, and
    /// each [`CUT_BATCHES`]th one cuts them off. With a limit for the purge
    /// lag, each one does. A batch that finds nothing leaves none.
    #[rstest]
    #[tokio::test]
    async fn the_history_is_cut_from_time_to_time(
        #[values(0, 1_000_000)] max_purge_lag: u64,
    ) {
        const PER_BATCH: u64 = PURGE_BATCH_PAGES;
        const LOGS: u64 = (CUT_BATCHES + 2) * PER_BATCH;
        let sys = sys_with_rsegs().await;
        sys.set_max_purge_lag(max_purge_lag);
        let purge = TrxPurge::new(&sys);
        for i in 0..LOGS as u32 {
            commit_mods(&sys, &[(&i.to_be_bytes(), Kind::Del)]).await;
        }
        let mut row = FakePurge::default();
        for n in 1..=CUT_BATCHES + 2 {
            assert_eq!(purge.run_batch(&mut row).await.unwrap(), PER_BATCH);
            assert_eq!(row.seen.lock().len() as u64, n * PER_BATCH);
            let n_cut = match max_purge_lag {
                0 if n < CUT_BATCHES => 0,
                0 => CUT_BATCHES * PER_BATCH,
                _ => n * PER_BATCH,
            };
            assert_eq!(sys.history_len(), LOGS - n_cut, "batch {n}");
        }
        assert_eq!(purge.run_batch(&mut row).await.unwrap(), 0);
        assert_eq!(sys.history_len(), 0);
        assert_eq!(row.seen.lock().len() as u64, LOGS);
        check_space(&sys).await;
    }

    /// While others wake the purge task again and again, it often has nothing
    /// to do for a moment. It cuts the history when they are quiet.
    #[tokio::test(start_paused = true)]
    async fn the_purge_task_cuts_the_history_when_others_are_quiet() {
        let sys = sys_with_rsegs().await;
        let purge = TrxPurge::new(&sys);
        let row = FakePurge::default();
        let second = Duration::from_secs(1);
        let task = purge.spawn(row.clone(), second);
        tokio::time::sleep(second / 10).await;
        for i in 0..20u8 {
            commit_mods(&sys, &[(&[i], Kind::Del)]).await;
            task.wake();
            tokio::time::sleep(second / 2).await;
            let n = usize::from(i) + 1;
            assert_eq!(row.seen.lock().len(), n);
            assert_eq!(sys.history_len(), n as u64);
        }
        tokio::time::sleep(second).await;
        assert_eq!(sys.history_len(), 0);
        task.shutdown().await.unwrap();
        check_space(&sys).await;
    }

    /// The hint of the oldest log of each segment, but the empty ones.
    fn oldest_logs(sys: &TrxSys) -> Vec<(usize, OldestLog)> {
        let logs = sys.rseg_hints().map(|(id, h)| (id, h.oldest()));
        logs.filter_map(|(id, log)| Some((id, log?))).collect()
    }

    /// The insert log of a transaction never comes into the history, so its
    /// number is there only once, and no two logs have the same. If two segments
    /// had a log with the same number nevertheless, purge would begin with the
    /// segment with the lowest id. In debug builds, purge compares each choice
    /// with a search of all segments.
    #[tokio::test]
    async fn logs_with_equal_numbers_are_taken_by_segment() {
        let sys = sys_with_rsegs().await;
        for key in 0..2 {
            let level = IsolationLevel::RepeatableRead;
            let t = sys.trx_begin(level).await.unwrap();
            insert(&t, &[9, key], &[0]).await;
            modify(&t, &[key], Kind::Del, 4).await;
            let logs = t.undo_logs();
            assert!(logs.insert_undo.is_some() && logs.update_undo.is_some());
            drop(logs);
            t.commit().await.unwrap();
        }
        assert_eq!(sys.history_len(), 2);
        let logs = oldest_logs(&sys);
        assert_eq!(logs.len(), 2);
        // The key of each segment's log, by the id of the segment.
        let first_is_older = logs[0].1.trx_no < logs[1].1.trx_no;
        let keys = if first_is_older { [[0], [1]] } else { [[1], [0]] };
        let trx_no = logs[0].1.trx_no.min(logs[1].1.trx_no);
        for (id, log) in logs {
            let log = OldestLog { trx_no, ..log };
            sys.rseg_hint(id).unwrap().set_oldest(Some(log));
        }
        let mut row = FakePurge::default();
        TrxPurge::new(&sys).run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), keys);
    }

    /// A start finds the history in all segments, and a log of a prepared
    /// transaction beside it in each. After a start, a prepared transaction has
    /// its id as its number, as in 1.0.6, so purge stops before the logs that are
    /// newer.
    #[tokio::test]
    async fn a_start_finds_history_beside_prepared_transactions() {
        let sys = sys_with_rsegs().await;
        for i in 0..8 {
            if i == 2 || i == 5 {
                let t = sys.trx_allocate();
                t.set_support_xa(true);
                t.start().await.unwrap();
                modify(&t, &[i], Kind::Del, 4).await;
                let xid = Xid { format_id: 1, ..Xid::default() };
                t.prepare(xid).await.unwrap();
            } else {
                commit_mods(&sys, &[(&[i], Kind::Del)]).await;
            }
        }
        let (sys, mut prepared) = reopen_recovered(&sys).await;
        prepared.sort_by_key(|t| t.id());
        let ids: Vec<_> =
            prepared.iter().map(|t| t.lock_inner().rseg_id).collect();
        assert!(ids.len() == 2 && ids[0] != ids[1], "{ids:?}");
        assert_eq!(oldest_logs(&sys).len(), 2);
        let purge = TrxPurge::new(&sys);
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), [[0], [1]]);
        prepared[0].commit().await.unwrap();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), [[0], [1], [3], [4]]);
        prepared[1].commit().await.unwrap();
        purge.run_until_idle(&mut row).await.unwrap();
        // Their own logs come after all others, with the numbers of the commits.
        let all = [[0], [1], [3], [4], [6], [7], [2], [5]];
        assert_eq!(row.keys(), all);
        assert_eq!(oldest_logs(&sys), []);
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn purge_resumes_after_restart() {
        let sys = sys().await;
        let t1 = commit_mods(&sys, &[(b"a", Kind::Del)]).await;
        let _t2 = commit_mods(&sys, &[(b"b", Kind::Ord)]).await;
        let sys2 = reopen(&sys).await;
        assert_eq!(sys2.history_len(), 2);
        let purge = TrxPurge::new(&sys2);
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), vec![b"a".to_vec(), b"b".to_vec()]);
        assert_eq!(row.seen.lock()[0].0, t1.no());
        // Both logs share a cached segment: they stay in the history and,
        // as in 1.0.6, a restart purges them again (row purge checks the
        // roll pointer, so this is harmless).
        assert_eq!(sys2.history_len(), 2);
        check_space(&sys2).await;
        let sys3 = reopen(&sys2).await;
        assert_eq!(sys3.history_len(), 2);
        let purge = TrxPurge::new(&sys3);
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), vec![b"a".to_vec(), b"b".to_vec()]);
    }

    #[tokio::test]
    async fn rolled_back_trx_log_is_purged() {
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        modify(&t, b"r", Kind::Del, 4).await;
        struct NoUndo;
        impl crate::trx::trx0roll::RowUndo for NoUndo {
            async fn undo_insert(
                &mut self,
                _: &Trx,
                _: &crate::trx::trx0roll::UndoRecToApply,
            ) -> Result<(), DbErr> {
                Ok(())
            }
            async fn undo_modify(
                &mut self,
                _: &Trx,
                _: &crate::trx::trx0roll::UndoRecToApply,
            ) -> Result<(), DbErr> {
                Ok(())
            }
        }
        t.rollback(&mut NoUndo).await.unwrap();
        // The empty log is in the history (with del_marks set): purge
        // finds no record and removes it.
        assert_eq!(sys.history_len(), 1);
        let mut row = FakePurge::default();
        purge.run_until_idle(&mut row).await.unwrap();
        assert!(row.keys().is_empty());
        assert_eq!(sys.history_len(), 1);
        commit_mods(&sys, &[(b"s", Kind::Del)]).await;
        purge.run_until_idle(&mut row).await.unwrap();
        assert_eq!(row.keys(), vec![b"s".to_vec()]);
        assert_eq!(sys.history_len(), 2);
        check_space(&sys).await;
    }

    #[tokio::test]
    async fn row_purge_error_stops_the_batch() {
        #[derive(Default)]
        struct Failing;
        impl RowPurge for Failing {
            async fn purge(
                &mut self,
                _: &PurgeRec,
                _: &ReadView,
            ) -> Result<(), DbErr> {
                Err(DbErr::Error)
            }
        }
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        commit_mods(&sys, &[(b"a", Kind::Del)]).await;
        assert_eq!(purge.run_batch(&mut Failing).await, Err(DbErr::Error));
    }

    /// The row layer fails once, or the batch is dropped while it waits, at
    /// each record in turn. The next batch goes on with this record, and the
    /// history is truncated as without that.
    #[rstest]
    #[tokio::test]
    async fn a_batch_goes_on_where_another_stopped(
        #[values(false, true)] dropped: bool,
    ) {
        /// Stops once, before it takes record `at`.
        struct Stops {
            row: FakePurge,
            at: usize,
            dropped: bool,
        }
        impl RowPurge for Stops {
            async fn purge(
                &mut self,
                rec: &PurgeRec,
                view: &ReadView,
            ) -> Result<(), DbErr> {
                if self.row.keys().len() == self.at {
                    self.at = usize::MAX;
                    if self.dropped {
                        std::future::pending::<()>().await;
                    }
                    return Err(DbErr::Error);
                }
                self.row.purge(rec, view).await
            }
        }
        const N: u8 = 6;
        let _no_pauses = crate::tests::test0event::no_pauses();
        let mut wanted = None;
        // The first time nothing stops.
        for at in (0..=2 * usize::from(N)).rev() {
            let sys = sys_with_rsegs().await;
            let purge = TrxPurge::new(&sys);
            for i in 0..N {
                let (a, b) = ([i, 0], [i, 1]);
                commit_mods(&sys, &[(&a, Kind::Del), (&b, Kind::Ord)]).await;
            }
            let row = FakePurge::default();
            let mut stops = Stops { row: row.clone(), at, dropped };
            tokio::select! {
                biased;
                r = unconstrained(purge.run_until_idle(&mut stops)) => {
                    assert_eq!(r.is_ok(), at == 2 * usize::from(N));
                }
                () = std::future::ready(()) => assert!(dropped),
            }
            assert_eq!(row.keys().len(), at);
            purge.run_until_idle(&mut stops).await.unwrap();
            let found = (row.keys(), sys.history_len());
            check_space(&sys).await;
            assert_eq!(found, *wanted.get_or_insert(found.clone()), "{at}");
        }
        let (keys, left) = wanted.unwrap();
        assert_eq!((keys.len(), left), (2 * usize::from(N), 0));
    }

    /// Each page that purge looks for is missing one time, and the step that
    /// needs it is repeated, or the batch is dropped there and the next one goes
    /// on. Purge overlooks no record, and cuts off all logs.
    #[cfg(target_os = "linux")]
    #[rstest]
    #[tokio::test]
    async fn purge_stops_at_each_page(#[values(false, true)] dropped: bool) {
        use crate::tests::{
            test0cancel::{Cut, drop_at},
            test0event::{Recorder, no_pauses},
            test0missing::{nth, nth_was_missing},
            test0pool::{BIG_SPACE_POOL, PoolFixture},
        };

        let _no_pauses = no_pauses();
        let mut wanted = None;
        // The first time nothing is missing.
        for n in std::iter::once(usize::MAX - 1).chain(0..1000) {
            let fx =
                PoolFixture::new(BIG_SPACE_POOL, &[(0, 640)], 256, None).await;
            let io = fx.env();
            let mut m = io.mtr().await.unwrap();
            waiting(&mut m, |io| create_system_tablespace(io, 640))
                .await
                .unwrap();
            for _ in 0..2 {
                waiting(&mut m, |io| {
                    trx_rseg_header_create(io, 0, u32::MAX - 1)
                })
                .await
                .unwrap();
            }
            m.commit().await.unwrap();
            drop(m);
            let sys = TrxSys::open(io, LockSys::new()).await.unwrap().0;
            let purge = TrxPurge::new(&sys);
            for i in 0..8 {
                let level = IsolationLevel::RepeatableRead;
                let t = sys.trx_begin(level).await.unwrap();
                // One log has three pages, and one has nothing for purge.
                let (n_recs, pad, kind) = match i {
                    3 => (5, 7000, Kind::Del),
                    4 => (1, 4, Kind::Plain),
                    _ => (2, 4, Kind::Del),
                };
                for j in 0..n_recs {
                    modify(&t, &[i, j], kind, pad).await;
                }
                t.commit().await.unwrap();
            }
            let mut row = FakePurge::default();
            let missing = nth(n);
            let recorder = Recorder::default();
            let listening = recorder.listen();
            recorder.between_steps(move || {
                let drop_it = dropped && nth_was_missing();
                drop_it.then(|| Box::pin(std::future::pending()) as _)
            });
            let batches = unconstrained(purge.run_until_idle(&mut row));
            let pendings = if dropped { 1 } else { usize::MAX };
            let cut = drop_at(batches, pendings).await;
            let was_missing = nth_was_missing();
            drop(listening);
            drop(missing);
            match cut {
                Cut::Done(r) => r.unwrap(),
                Cut::Dropped => assert!(was_missing),
                Cut::Panicked(e) => panic!("{n}: {e}"),
            }
            purge.run_until_idle(&mut row).await.unwrap();
            let mut keys = row.keys();
            let n_all = keys.len();
            keys.dedup();
            // A batch that is dropped before it has passed a record leaves it
            // to the next one.
            assert!(n_all - keys.len() <= usize::from(dropped), "{n}");
            let found = (keys, sys.history_len());
            check_space(&sys).await;
            assert_eq!(found, *wanted.get_or_insert(found.clone()), "{n}");
            if !was_missing && n < 1000 {
                // So many pages it has looked for.
                assert!(n > 40, "{n}");
                let (keys, left) = wanted.unwrap();
                assert_eq!((keys.len(), left), (6 * 2 + 5, 0));
                return;
            }
        }
        panic!("it always stops");
    }

    /// While commits wake the purge task, it leaves the newest logs alone. It
    /// takes them when it is quiet, when somebody wants a full purge, and with
    /// `max_purge_lag`.
    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn the_purge_task_keeps_its_distance(
        #[values("quiet", "all", "lag")] end: &str,
    ) {
        let _no_pauses = crate::tests::test0event::no_pauses();
        let sys = sys_with_rsegs().await;
        let purge = TrxPurge::new(&sys);
        let row = FakePurge::default();
        let second = Duration::from_secs(1);
        let task = purge.spawn(row.clone(), second);
        tokio::time::sleep(second / 10).await;
        let n_left = |n: u64| n - row.seen.lock().len() as u64;
        let mut n = 0u64;
        for _ in 0..4 {
            for _ in 0..PURGE_DISTANCE / 2 + 50 {
                commit_mods(&sys, &[(&n.to_be_bytes(), Kind::Del)]).await;
                n += 1;
            }
            task.wake_for_logs();
            tokio::time::sleep(second / 2).await;
            let left = PURGE_DISTANCE.min(n);
            let batch = left.saturating_sub(PURGE_BATCH_PAGES);
            assert!(
                (batch..=left).contains(&n_left(n)),
                "{} of {n}",
                n_left(n)
            );
        }
        match end {
            "all" => task.wake(),
            "lag" => {
                sys.set_max_purge_lag(1_000_000);
                task.wake_for_logs();
            }
            _ => tokio::time::sleep(second / 2).await,
        }
        tokio::time::sleep(second / 4).await;
        assert_eq!(n_left(n), 0);
        tokio::time::sleep(second).await;
        assert_eq!(sys.history_len(), 0);
        assert_eq!(sys.shared.n_uncut_logs.load(Ordering::Relaxed), 0);
        task.shutdown().await.unwrap();
        check_space(&sys).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_task_purges_and_shuts_down() {
        let sys = sys().await;
        let purge = TrxPurge::new(&sys);
        let row = FakePurge::default();
        let task = purge.spawn(row.clone(), Duration::from_secs(3600));
        for i in 0..10u8 {
            commit_mods(&sys, &[(&[i], Kind::Del)]).await;
        }
        task.wake();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while row.seen.lock().len() < 10 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "purge did not catch up"
            );
            task.wake();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(row.seen.lock().len(), 10);
        task.shutdown().await.unwrap();
        check_space(&sys).await;
    }

    /// The background purge gets errors. It tries the same record again and
    /// again, with longer and longer pauses, and delays no statement. Once the
    /// errors are over it purges everything, and a shutdown ends a pause.
    #[tokio::test(start_paused = true)]
    async fn background_task_tries_again_after_an_error() {
        /// Fails while `on`, and notes when.
        #[derive(Clone, Default)]
        struct Failing {
            row: FakePurge,
            on: Arc<AtomicBool>,
            tries: Arc<Mutex<Vec<(tokio::time::Instant, u64)>>>,
        }
        impl RowPurge for Failing {
            async fn purge(
                &mut self,
                rec: &PurgeRec,
                view: &ReadView,
            ) -> Result<(), DbErr> {
                if self.on.load(Ordering::Relaxed) {
                    let now = tokio::time::Instant::now();
                    self.tries.lock().push((now, rec.trx_no));
                    return Err(DbErr::Error);
                }
                self.row.purge(rec, view).await
            }
        }
        let sys = sys().await;
        sys.set_max_purge_lag(1);
        let purge = TrxPurge::new(&sys);
        let row = Failing::default();
        row.on.store(true, Ordering::Relaxed);
        for i in 0..5u8 {
            commit_mods(&sys, &[(&[i], Kind::Del)]).await;
        }
        let task = purge.spawn(row.clone(), Duration::from_secs(1));
        tokio::time::sleep(Duration::from_secs(600)).await;
        let tries = row.tries.lock().clone();
        assert!(tries.iter().all(|t| t.1 == tries[0].1), "{tries:?}");
        let pauses: Vec<_> = (tries.windows(2))
            .map(|t| (t[1].0 - t[0].0).as_secs_f64().round() as u64)
            .collect();
        assert_eq!(pauses[..8], [1, 2, 4, 8, 16, 32, 60, 60]);
        assert!(sys.dml_needed_delay() > 0);
        let start = tokio::time::Instant::now();
        sys.delay_dml_if_needed().await;
        assert_eq!(start.elapsed(), Duration::ZERO);

        row.on.store(false, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(61)).await;
        assert_eq!(row.row.keys(), [[0], [1], [2], [3], [4]]);

        row.on.store(true, Ordering::Relaxed);
        commit_mods(&sys, &[(b"k", Kind::Del)]).await;
        tokio::time::sleep(Duration::from_secs(40)).await;
        let start = tokio::time::Instant::now();
        task.shutdown().await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(10));
        check_space(&sys).await;
    }

    /// Purge is due once for each [`PURGE_WAKE_LOGS`], however many commit at
    /// once, and however long the history is.
    #[tokio::test]
    async fn purge_is_due_after_a_number_of_logs() {
        const THREADS: u64 = 8;
        const ROUNDS: u64 = 1000;
        let sys = sys().await;
        let len = &sys.shared.rseg_history_len;
        for start in [0, 1000 * PURGE_WAKE_LOGS + 5] {
            len.store(start, Ordering::Relaxed);
            for n in 1..=3 * PURGE_WAKE_LOGS {
                sys.add_to_history();
                // Purge takes away as many as are added.
                if n > PURGE_WAKE_LOGS {
                    len.fetch_sub(1, Ordering::Relaxed);
                }
                let is_due = n.is_multiple_of(PURGE_WAKE_LOGS);
                assert_eq!(sys.take_purge_due(), is_due, "{n}");
                assert!(!sys.take_purge_due());
            }
            assert_eq!(sys.history_len(), start + PURGE_WAKE_LOGS);
        }
        // All add their logs at once, and then look, like a commit.
        let mut before = 6 * PURGE_WAKE_LOGS;
        for _ in 0..ROUNDS {
            let barrier = std::sync::Barrier::new(THREADS as usize);
            let n_due: u64 = std::thread::scope(|s| {
                let look = || {
                    barrier.wait();
                    sys.add_to_history();
                    barrier.wait();
                    u64::from(sys.take_purge_due())
                };
                let threads: Vec<_> =
                    (0..THREADS).map(|_| s.spawn(look)).collect();
                threads.into_iter().map(|t| t.join().unwrap()).sum()
            });
            let after = before + THREADS;
            let passed = after / PURGE_WAKE_LOGS - before / PURGE_WAKE_LOGS;
            assert_eq!(n_due, passed, "from {before}");
            before = after;
            // The next rounds don't begin at a multiple of `THREADS`.
            sys.add_to_history();
            before += 1;
            let is_due = before.is_multiple_of(PURGE_WAKE_LOGS);
            assert_eq!(sys.take_purge_due(), is_due);
        }
    }

    /// `srv_dml_needed_delay` as `trx_purge` computes it.
    #[tokio::test(start_paused = true)]
    async fn dml_delay_follows_the_purge_lag() {
        let sys = sys_with_rsegs().await;
        let purge = TrxPurge::new(&sys);
        let mut row = FakePurge::default();
        for i in 0..6u8 {
            commit_mods(&sys, &[(&[b'k', i], Kind::Plain)]).await;
        }
        assert_eq!(sys.history_len(), 6);
        // max_purge_lag = 0 (the default): no limit.
        purge.run_batch(&mut row).await.unwrap();
        assert_eq!(sys.dml_needed_delay(), 0);
        let hist = sys.history_len();
        assert!(hist > 2);
        sys.set_max_purge_lag(2);
        assert_eq!(sys.max_purge_lag(), 2);
        // An open read view holds back only what comes after it.
        let reader =
            sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        reader.assign_read_view().unwrap();
        purge.run_batch(&mut row).await.unwrap();
        assert!(sys.dml_needed_delay() > 0);
        for i in 0..6u8 {
            commit_mods(&sys, &[(&[b'l', i], Kind::Plain)]).await;
        }
        purge.run_batch(&mut row).await.unwrap();
        assert!(sys.history_len() >= 6);
        assert_eq!(sys.dml_needed_delay(), 0);
        reader.commit().await.unwrap();
        // Measured at the start of the batch, before it truncates.
        let hist = sys.history_len();
        purge.run_batch(&mut row).await.unwrap();
        let want = ((f64::from(hist as f32 / 2.0) - 0.5) * 10000.0) as u64;
        assert!(hist > 2);
        assert_eq!(sys.dml_needed_delay(), want);
        let t = tokio::time::Instant::now();
        sys.delay_dml_if_needed().await;
        assert!(t.elapsed() >= Duration::from_micros(want));
        // Under the limit again: no delay.
        sys.set_max_purge_lag(1000);
        purge.run_batch(&mut row).await.unwrap();
        assert_eq!(sys.dml_needed_delay(), 0);
        let t = tokio::time::Instant::now();
        sys.delay_dml_if_needed().await;
        assert_eq!(t.elapsed(), Duration::ZERO);
    }

    /// Clients that always have a view open change more than purge, which needs
    /// a millisecond for each row, can remove. `max_purge_lag` keeps the
    /// history short all the same, unless one of the views is old.
    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn short_views_do_not_switch_off_the_delay(
        #[values(false, true)] is_one_old: bool,
    ) {
        #[derive(Clone, Default)]
        struct Slow(FakePurge);
        impl RowPurge for Slow {
            async fn purge(
                &mut self,
                rec: &PurgeRec,
                view: &ReadView,
            ) -> Result<(), DbErr> {
                tokio::time::sleep(Duration::from_millis(1)).await;
                self.0.purge(rec, view).await
            }
        }
        const LIMIT: u64 = 200;
        const CLIENTS: u8 = 8;
        let sys = sys().await;
        sys.set_max_purge_lag(LIMIT);
        let old = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        if is_one_old {
            old.assign_read_view().unwrap();
        }
        let task = TrxPurge::new(&sys)
            .spawn(Slow::default(), Duration::from_millis(10));
        let end = tokio::time::Instant::now() + Duration::from_secs(5);
        let clients = (0..CLIENTS).map(|i| {
            let sys = sys.clone();
            async move {
                let (mut n, mut longest) = (0u32, 0);
                while tokio::time::Instant::now() < end {
                    let t = sys
                        .trx_begin(IsolationLevel::RepeatableRead)
                        .await
                        .unwrap();
                    t.assign_read_view().unwrap();
                    sys.delay_dml_if_needed().await;
                    let pause =
                        Duration::from_micros(2000 + 100 * u64::from(i));
                    tokio::time::sleep(pause).await;
                    let key = [&[i][..], &n.to_be_bytes()].concat();
                    modify(&t, &key, Kind::Del, 4).await;
                    t.commit().await.unwrap();
                    n += 1;
                    longest = sys.history_len().max(longest);
                }
                longest
            }
        });
        let clients: tokio::task::JoinSet<u64> = clients.collect();
        let longest = clients.join_all().await.into_iter().max().unwrap();
        match is_one_old {
            true => assert!(longest > 20 * LIMIT, "{longest}"),
            false => {
                assert!((LIMIT..2 * LIMIT).contains(&longest), "{longest}")
            }
        }
        old.commit().await.unwrap();
        task.shutdown().await.unwrap();
    }

    /// The formula's edges: `ratio > 1` strictly, `(ratio - .5) * 10000`
    /// with a `float` ratio, `ULINT_MAX` past `ULINT_MAX / 10000`.
    #[tokio::test]
    async fn dml_delay_formula() {
        let sys = sys().await;
        let delay = |lag: u64, hist: u64| {
            sys.set_max_purge_lag(lag);
            sys.shared.rseg_history_len.store(hist, Ordering::Relaxed);
            sys.compute_dml_needed_delay(0);
            sys.dml_needed_delay()
        };
        assert_eq!(delay(0, 1 << 40), 0);
        assert_eq!(delay(100, 100), 0);
        // 101.0f / 100 is 1.00999999: truncated, as in 1.0.6.
        assert_eq!(delay(100, 101), 5099);
        assert_eq!(delay(100, 150), 10000);
        assert_eq!(delay(2, 3), 10000);
        assert_eq!(delay(1, 1000), 9_995_000);
        assert_eq!(delay(1, u64::MAX), u64::MAX);
    }
}
