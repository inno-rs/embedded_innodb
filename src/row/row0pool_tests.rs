//! A transactional workload through the row layer over the buffer pool:
//! inserts, updates (some with externally stored columns) and deletes,
//! some transactions committed and some rolled back, then purge — undo
//! logs, trees and system pages all in one `BufPool` built by
//! `BufPool::new` (both implementations), every mini-transaction written to
//! the redo log and checked by the commit-time redo self-check. The trees
//! are validated with `btr_validate_index` and the tablespaces with
//! `fsp_validate`, and the rows are compared with a model.

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use pretty_assertions::assert_eq;

    use rstest::rstest;

    use crate::{
        btr::{
            btr0btr::btr_get_size, btr0io::BtrIo, btr0pcur::BtrPcur,
            btr0types::BTR_SEARCH_LEAF,
        },
        buf::pool::{BufferPool, PoolImpl},
        fut::fut0fut::{FilePages, PageLatch, waiting},
        innodb::innodb0types::{DbErr, PageId, TrxId},
        lock::{lock0trx::IsolationLevel, lock0types::LockMode},
        mtr::mtr0mtr::redo_verified_pages,
        page::{page0cur::PAGE_CUR_LE, page0page::PAGE_HEAP_NO_SUPREMUM},
        row::{
            row0env::RowEnv,
            row0ext::BtrExtern,
            row0ins::{InsNode, row_insert_for_client},
            row0sel::{
                CurOp, MatchMode, Prebuilt, SrchMode, row_search_for_client,
            },
            row0test::{
                Env, Formats, NORMALIZED, PREFIX, TYPED, key1, t1_row,
            },
            row0types::{RecCopy, RowTable},
            row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
            row0vers::{held_user_rec, row_vers_impl_x_locked},
        },
        srv::KeyFormat,
        tests::{
            test0pool::{PoolOpts, pool_from_env},
            test0utils::{full_tests, key_formats},
        },
        trx::{
            trx0purge::TrxPurge, trx0trx::Trx, trx0types::TrxState,
            trx0undo::Xid,
        },
    };

    /// `c1 -> (c2, c3)`.
    type Model = BTreeMap<u32, (Vec<u8>, Vec<u8>)>;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn c2_of(c1: u32, version: u32) -> Vec<u8> {
        format!("k{c1:05}-{version}").into_bytes()
    }

    fn c3_of(rng: &mut Rng) -> Vec<u8> {
        if rng.below(8) == 0 {
            // Externally stored.
            vec![rng.below(250) as u8; 9_000 + rng.below(12_000) as usize]
        } else {
            format!("v{}", rng.below(100_000)).into_bytes()
        }
    }

    async fn node_on(e: &Env, t: &Arc<RowTable>, c1: u32) -> UpdNode {
        let mut node = UpdNode::new(t.clone());
        let mut io = e.io.mtr().await.unwrap();
        assert!(
            node.position_on_ref(
                &mut io,
                &key1(t, 0, Some(&c1.to_be_bytes()))
            )
            .await
            .unwrap()
        );
        io.commit().await.unwrap();
        node
    }

    async fn insert(
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        v: &(Vec<u8>, Vec<u8>),
    ) {
        let mut node = InsNode::new(t.clone());
        node.row = t1_row(t, c1, Some(&v.0), Some(&v.1));
        row_insert_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
    }

    async fn update(
        e: &Env,
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        old: &(Vec<u8>, Vec<u8>),
        new: &(Vec<u8>, Vec<u8>),
    ) {
        let mut node = node_on(e, t, c1).await;
        node.update = row_upd_calc_diff(
            t,
            &t1_row(t, c1, Some(&old.0), Some(&old.1)),
            &t1_row(t, c1, Some(&new.0), Some(&new.1)),
        );
        row_update_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
    }

    /// A stored position isn't trusted if the page has left the pool and
    /// come back in another frame, whose modify clock happens to be the same.
    #[rstest]
    #[tokio::test]
    async fn a_position_in_another_frame_is_searched_again(
        #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
        imp: PoolImpl,
    ) {
        let mut e = Env::new_pool(imp, KeyFormat::default()).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let trx = begin().await.unwrap();
        for c1 in 1..=20 {
            let v = (c2_of(c1, 0), b"v".to_vec());
            insert(&env, &trx, &t, c1, &v).await;
        }
        trx.commit().await.unwrap();

        // The rows are in the root page. Its frame has seen more changes
        // than the others.
        let def = &t.clust().def;
        let root = def.root_page_id();
        let mut io = e.io.mtr().await.unwrap();
        io.latch_page(root, PageLatch::X).await.unwrap();
        for _ in 0..1000 {
            io.modify_clock_inc(root);
        }
        io.commit().await.unwrap();
        let key = |c1: u32| key1(&t, 0, Some(&c1.to_be_bytes()));
        let mut pcur = BtrPcur::new(def);
        pcur.open(&mut io, def, &key(10), PAGE_CUR_LE, BTR_SEARCH_LEAF)
            .await
            .unwrap();
        pcur.store_position(&mut io, def).unwrap();
        let (frame, clock) = io.modify_clock(root);
        pcur.commit_specify_mtr(&mut io).await.unwrap();

        let trx = begin().await.unwrap();
        delete(&e, &env, &trx, &t, 10).await;
        trx.commit().await.unwrap();
        let purge = TrxPurge::new(&e.sys);
        purge.run_until_idle(&mut env.purger()).await.unwrap();

        let pool = &e.pool.as_ref().unwrap().stack.pool;
        pool.flush_all().await.unwrap();
        for others in 1.. {
            pool.drop_space(root.space_id).await.unwrap();
            for n in 0..others {
                let latch = PageLatch::S;
                let id = PageId { page_no: 1000 + n, ..root };
                io.latch_page(id, latch).await.unwrap();
            }
            io.commit().await.unwrap();
            io.latch_page(root, PageLatch::X).await.unwrap();
            let (other, now) = io.modify_clock(root);
            if other != frame {
                assert!(now < clock);
                for _ in now..clock {
                    io.modify_clock_inc(root);
                }
                assert_eq!(io.modify_clock(root).1, clock);
                io.commit().await.unwrap();
                break;
            }
            io.commit().await.unwrap();
        }

        let found = pcur.restore_position(&mut io, def, BTR_SEARCH_LEAF).await;
        assert!(!found.unwrap(), "row 10 is gone");
        let rec = held_user_rec(&mut io, t.clust(), &pcur).unwrap();
        assert_eq!(rec.unwrap().field(0), Some(&9u32.to_be_bytes()[..]));
        io.commit().await.unwrap();
    }

    async fn delete(
        e: &Env,
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
    ) {
        let mut node = node_on(e, t, c1).await;
        node.is_delete = true;
        row_update_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
    }

    /// The rows of the clustered index (none may be delete-marked) with
    /// their BLOBs, and the keys of the secondary index on `c2`.
    async fn contents(e: &Env, t: &RowTable) -> (Model, Vec<Vec<u8>>) {
        let recs = e.scan(t.clust()).await;
        let mut io = e.io.mtr().await.unwrap();
        let mut rows = Model::new();
        for r in &recs {
            assert!(!r.is_deleted(), "a delete-marked row survived purge");
            let c1 =
                u32::from_be_bytes(r.field(0).unwrap().try_into().unwrap());
            let d = r.field(4).unwrap();
            let c3 = if r.is_ext(4) {
                BtrExtern { io: &mut io, index: &t.clust().def }
                    .ext_full(d)
                    .await
                    .unwrap()
            } else {
                d.to_vec()
            };
            rows.insert(c1, (r.field(3).unwrap().to_vec(), c3));
        }
        io.commit().await.unwrap();
        drop(io);
        let sec = e
            .keys(&t.indexes[1])
            .await
            .into_iter()
            .map(|(k, deleted)| {
                assert!(!deleted);
                k.unwrap()
            })
            .collect();
        (rows, sec)
    }

    async fn workload(imp: PoolImpl, formats: Formats) {
        let verified = redo_verified_pages();
        let mut e = Env::new_pool(imp, formats.0).await;
        e.page_format = formats.1;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let purge = TrxPurge::new(&e.sys);
        let mut rng =
            Rng(0x9E37_79B9_7F4A_7C15 ^ (imp == PoolImpl::VmCache) as u64);
        let mut model = Model::new();
        let mut next_c1 = 1u32;
        let (mut committed, mut rolled_back) = (0, 0);
        for round in 0..40u32 {
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            let mut m = model.clone();
            for _ in 0..1 + rng.below(12) {
                let pick = (!m.is_empty()).then(|| {
                    *m.keys().nth(rng.below(m.len() as u64) as usize).unwrap()
                });
                match (rng.below(10), pick) {
                    (0..=4, _) | (_, None) => {
                        let c1 = next_c1;
                        next_c1 += 1;
                        let v = (c2_of(c1, round), c3_of(&mut rng));
                        insert(&env, &trx, &t, c1, &v).await;
                        m.insert(c1, v);
                    }
                    (5..=7, Some(c1)) => {
                        let old = m[&c1].clone();
                        // Sometimes an ordering column changes too.
                        let c2 = if rng.below(3) == 0 {
                            c2_of(c1, round + 1000)
                        } else {
                            old.0.clone()
                        };
                        let new = (c2, c3_of(&mut rng));
                        update(&e, &env, &trx, &t, c1, &old, &new).await;
                        m.insert(c1, new);
                    }
                    (_, Some(c1)) => {
                        delete(&e, &env, &trx, &t, c1).await;
                        m.remove(&c1);
                    }
                }
            }
            if rng.below(3) == 0 {
                trx.rollback(&mut env.undoer()).await.unwrap();
                rolled_back += 1;
            } else {
                trx.commit().await.unwrap();
                model = m;
                committed += 1;
            }
            if round % 10 == 9 {
                purge.run_until_idle(&mut env.purger()).await.unwrap();
                e.validate(&t).await;
            }
        }
        assert!(committed > 0 && rolled_back > 0);
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        e.validate(&t).await;
        let (rows, sec) = contents(&e, &t).await;
        assert_eq!(
            rows.keys().collect::<Vec<_>>(),
            model.keys().collect::<Vec<_>>()
        );
        assert!(rows == model, "row contents differ from the model");
        let mut want: Vec<Vec<u8>> =
            model.values().map(|v| v.0.clone()).collect();
        want.sort();
        assert_eq!(sec, want);
        // Every mini-transaction above ran the redo self-check.
        assert!(redo_verified_pages() > verified);
        let fx = e.pool.as_ref().unwrap();
        assert!(fx.log.get_lsn() > 0);
    }

    #[rstest]
    #[tokio::test]
    async fn row_workload_on_the_hash_pool(
        #[values(TYPED, NORMALIZED, PREFIX)] formats: Formats,
    ) {
        workload(PoolImpl::Hash, formats).await;
    }

    #[rstest]
    #[tokio::test]
    async fn row_workload_on_the_vm_pool(
        #[values(TYPED, NORMALIZED, PREFIX)] formats: Formats,
    ) {
        workload(PoolImpl::VmCache, formats).await;
    }

    #[rstest]
    #[tokio::test]
    async fn row_workload_on_the_array_pool(
        #[values(TYPED, NORMALIZED, PREFIX)] formats: Formats,
    ) {
        workload(PoolImpl::Array, formats).await;
    }

    /// The dictionary header (`MLOG_8BYTES` id counters) and index tree
    /// creation and freeing (`BtrBtreeOps`) on the pool.
    async fn dict_on_the_pool(imp: PoolImpl) {
        use crate::{
            dict::{
                dict0boot::{DictHdrId, DictHeaderOps, FspDictHeader},
                dict0crea::{BtrBtreeOps, BtreeOps},
                dict0mem::DICT_CLUSTERED,
            },
            row::row0test::SPACE,
        };
        let e = Env::new_pool(imp, KeyFormat::Typed).await;
        let hdr = FspDictHeader::new(e.sys.io().clone());
        let before = hdr.read_header().await.unwrap();
        let id = hdr.get_new_id(DictHdrId::Table).await.unwrap();
        assert_eq!(id, before.table_id + 1);
        hdr.flush_row_id(before.row_id + 512).await.unwrap();
        let after = hdr.read_header().await.unwrap();
        assert_eq!((after.table_id, after.row_id), (id, before.row_id + 512));
        let ops = BtrBtreeOps::new(e.io.clone());
        let mut roots = Vec::new();
        for i in 0..4 {
            roots.push(
                ops.create_tree(DICT_CLUSTERED, SPACE, 900 + i, true)
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        for r in roots {
            ops.free_tree(SPACE, r).await.unwrap();
        }
        let mut m = e.io.mtr().await.unwrap();
        waiting(&mut m, |io| crate::fsp::fsp0fsp::fsp_validate(io, SPACE))
            .await
            .unwrap();
        waiting(&mut m, |io| crate::fsp::fsp0fsp::fsp_validate(io, 0))
            .await
            .unwrap();
        m.commit().await.unwrap();
    }

    #[tokio::test]
    async fn dict_on_the_hash_pool() {
        dict_on_the_pool(PoolImpl::Hash).await;
    }

    #[tokio::test]
    async fn dict_on_the_vm_pool() {
        dict_on_the_pool(PoolImpl::VmCache).await;
    }

    #[tokio::test]
    async fn dict_on_the_array_pool() {
        dict_on_the_pool(PoolImpl::Array).await;
    }

    // -----------------------------------------------------------------
    // Crash recovery.

    /// Where a crash test stops the engine.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Crash {
        /// At an operation boundary inside a transaction, after the log
        /// was written: dirty pages are lost, nothing is torn; the open
        /// transaction must be rolled back.
        Lost,
        /// At a random write of a data page, which is torn (doublewrite
        /// restores it).
        Torn,
        /// At a random write during a full flush and checkpoint.
        Checkpoint,
    }

    /// Pages of the files in `dir` that fail the checksum test, outside
    /// the doublewrite area (whose copies may be torn and are ignored).
    async fn corrupt_pages(
        fil: &crate::fil::fil0fil::Fil,
        spaces: &[u32],
    ) -> usize {
        use crate::{
            buf::pool::dblwr::DoubleWrite,
            innodb::innodb0types::UNIV_PAGE_SIZE,
            log::log0store::page_is_corrupted,
        };
        let area = DoubleWrite::from_trx_sys(fil).await.unwrap();
        let mut n = 0;
        for &space in spaces {
            let size = fil.space_get_size(space).await as u32;
            for page_no in 0..size {
                if space == 0
                    && area.as_ref().is_some_and(|d| {
                        d.contains(crate::innodb::innodb0types::PageId {
                            space_id: 0,
                            page_no,
                        })
                    })
                {
                    continue;
                }
                let p =
                    fil.read(space, page_no, 0, UNIV_PAGE_SIZE).await.unwrap();
                if page_is_corrupted(&p, true) {
                    n += 1;
                }
            }
        }
        n
    }

    /// Run the transactional workload until a crash of `kind` (seeded),
    /// recover, roll back the open transactions, purge, and check the
    /// trees, the file spaces and the rows against the model of the
    /// committed transactions. Returns a one-line summary.
    async fn crash_and_recover(
        imp: PoolImpl,
        kind: Crash,
        seed: u64,
        formats: Formats,
    ) -> String {
        use crate::{
            log::log0log::Preflush,
            tests::{test0crash::CrashIo, test0pool::PoolOpts},
        };
        let io = CrashIo::new();
        let mut opts = PoolOpts::new(imp, 32);
        opts.log_file_size = 1 << 20;
        opts.backend = Some(io.backend());
        // A new database, shut down and reopened: from now on the pool
        // writes through the doublewrite buffer.
        // (Creating the doublewrite buffer latches ~180 pages in one
        // mini-transaction, as in 1.0.6: create with a large pool.)
        let mut create = opts.clone();
        create.frames = 512;
        let mut e = Env::new_pool_with(create, formats.0).await;
        e.page_format = formats.1;
        let t = Arc::new(e.t1(true).await);
        let dir = e.shutdown().await;
        let (e, report, recovered) =
            Env::open(dir, opts.clone()).await.unwrap();
        assert!(!report.needed_recovery && recovered.is_empty());
        let fx = e.pool.as_ref().unwrap();
        let has_dblwr =
            crate::buf::pool::dblwr::DoubleWrite::from_trx_sys(&fx.fil)
                .await
                .unwrap()
                .is_some();
        assert!(has_dblwr);

        let env = e.row_env(&[&t]);
        let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
        let mut model = Model::new();
        // The state if the transaction whose commit the crash hit turns
        // out durable.
        let mut alt: Option<Model> = None;
        let mut next_c1 = 1u32;
        let crash_round = rng.below(90) as u32;
        let crash_op = rng.below(6);
        if kind == Crash::Torn {
            io.crash_after(1 + rng.below(60), seed, true);
        }
        let mut committed = 0;
        let mut open_at_crash = false;
        'rounds: for round in 0..100u32 {
            if kind == Crash::Checkpoint && round == crash_round {
                // A full flush and checkpoint, crashing on one of its
                // first writes.
                io.crash_after(1 + rng.below(12), seed, false);
                let p = &fx.stack.pool;
                let _ = Preflush::flush_list(p, u64::MAX, true).await;
                let _ = Preflush::sync_data_files(p).await;
                let _ = fx.log.make_checkpoint_at(p, None, true).await;
                assert!(io.crashed(), "the checkpoint wrote too little");
                break;
            }
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            let mut m = model.clone();
            let n_ops = 1 + rng.below(12);
            // Crash after `1 + crash_op % n_ops` operations of this round.
            let crash_at_op = 1 + crash_op % n_ops;
            for op in 0..=n_ops {
                if kind == Crash::Lost
                    && round == crash_round
                    && op == crash_at_op
                {
                    // The open transaction's changes are in the log; some
                    // pages were written, the rest are lost.
                    fx.log.flush_up_to(fx.log.get_lsn()).await.unwrap();
                    let lsn = fx.log.get_lsn();
                    let _ = Preflush::flush_list(
                        &fx.stack.pool,
                        lsn / 2 + lsn / 4,
                        true,
                    )
                    .await;
                    io.crash_now();
                }
                if io.crashed() {
                    // Recovered as active if it wrote undo log.
                    open_at_crash = op > 0;
                    std::mem::forget(trx);
                    break 'rounds;
                }
                if op == n_ops {
                    break;
                }
                let pick = (!m.is_empty()).then(|| {
                    *m.keys().nth(rng.below(m.len() as u64) as usize).unwrap()
                });
                match (rng.below(10), pick) {
                    (0..=4, _) | (_, None) => {
                        let c1 = next_c1;
                        next_c1 += 1;
                        let v = (c2_of(c1, round), c3_of(&mut rng));
                        insert(&env, &trx, &t, c1, &v).await;
                        m.insert(c1, v);
                    }
                    (5..=7, Some(c1)) => {
                        let old = m[&c1].clone();
                        let c2 = if rng.below(3) == 0 {
                            c2_of(c1, round + 1000)
                        } else {
                            old.0.clone()
                        };
                        let new = (c2, c3_of(&mut rng));
                        update(&e, &env, &trx, &t, c1, &old, &new).await;
                        m.insert(c1, new);
                    }
                    (_, Some(c1)) => {
                        delete(&e, &env, &trx, &t, c1).await;
                        m.remove(&c1);
                    }
                }
            }
            if rng.below(4) == 0 {
                trx.rollback(&mut env.undoer()).await.unwrap();
            } else {
                let before = io.crashed();
                trx.commit().await.unwrap();
                if !io.crashed() {
                    model = m;
                    committed += 1;
                } else if !before {
                    alt = Some(m);
                }
            }
            if io.crashed() {
                break;
            }
            if round % 10 == 9 {
                TrxPurge::new(&e.sys)
                    .run_until_idle(&mut env.purger())
                    .await
                    .unwrap();
            }
        }
        if !io.crashed() {
            io.crash_now();
        }
        let stats = io.stats();
        drop(env);
        let dir = e.crash();

        // Restart: recovery, rollback of the recovered transactions,
        // purge.
        let mut opts = opts;
        opts.backend = None;
        let (e, report, recovered) =
            Env::open(dir, opts.clone()).await.unwrap();
        assert!(report.needed_recovery, "{kind:?} {seed}: {report:?}");
        assert!(!report.found_corrupt_log);
        let fx = e.pool.as_ref().unwrap();
        // Every torn page was restored from the doublewrite buffer.
        assert_eq!(
            corrupt_pages(&fx.fil, &[0, crate::row::row0test::SPACE]).await,
            0
        );
        let n_active = recovered
            .iter()
            .filter(|t| t.state() == crate::trx::trx0types::TrxState::Active)
            .count();
        if open_at_crash && kind == Crash::Lost {
            assert!(n_active >= 1, "the open transaction was not recovered");
        }
        let env = e.row_env(&[&t]);
        e.sys
            .rollback_or_clean_recovered(&recovered, &mut env.undoer())
            .await
            .unwrap();
        let purge = TrxPurge::new(&e.sys);
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        e.validate(&t).await;
        let (rows, sec) = contents(&e, &t).await;
        let matched = if rows == model {
            "committed"
        } else if alt.as_ref() == Some(&rows) {
            "committed incl. the in-flight commit"
        } else {
            panic!(
                "{imp:?} {kind:?} seed {seed}: rows after recovery differ from the model ({} rows, model {}, alt {:?})",
                rows.len(),
                model.len(),
                alt.as_ref().map(|a| a.len())
            );
        };
        let mut want: Vec<Vec<u8>> =
            rows.values().map(|v| v.0.clone()).collect();
        want.sort();
        assert_eq!(sec, want);

        // The engine keeps working, and a normal shutdown needs no
        // recovery.
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let v = (c2_of(90_000, 0), b"after".to_vec());
        insert(&env, &trx, &t, 90_000, &v).await;
        trx.commit().await.unwrap();
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        drop(purge);
        drop(env);
        let dir = e.shutdown().await;
        let crash_report = report;
        let (e, report, recovered) = Env::open(dir, opts).await.unwrap();
        assert!(!report.needed_recovery && recovered.is_empty());
        e.validate(&t).await;
        let (after, _) = contents(&e, &t).await;
        assert_eq!(after.len(), rows.len() + 1);
        format!(
            "{imp:?} {kind:?} seed {seed}: {} writes, torn {:?}{}, {} lost, {committed} commits, {n_active} active rolled back, checkpoint {} -> {}, {} pages recovered, {} rows {matched}",
            stats.writes,
            stats.torn,
            if stats.torn_log { " (log)" } else { "" },
            stats.lost,
            crash_report.checkpoint_lsn,
            crash_report.recovered_lsn,
            crash_report.n_pages_applied,
            rows.len(),
        )
    }

    /// Each pool runs six seeds, two of them with each of the formats, or
    /// all with each in a full run.
    async fn crash_matrix(imp: PoolImpl, formats: Formats) {
        let all = [TYPED, NORMALIZED, PREFIX];
        let i = all.iter().position(|f| *f == formats).unwrap() as u64;
        for kind in [Crash::Lost, Crash::Torn, Crash::Checkpoint] {
            let seeds =
                if full_tests() { 1..=6 } else { 2 * i + 1..=2 * i + 2 };
            for seed in seeds {
                let line = crash_and_recover(imp, kind, seed, formats).await;
                println!("{line}");
            }
        }
    }

    #[rstest]
    #[tokio::test]
    async fn crash_recovery_on_the_hash_pool(
        #[values(TYPED, NORMALIZED, PREFIX)] formats: Formats,
    ) {
        crash_matrix(PoolImpl::Hash, formats).await;
    }

    #[rstest]
    #[tokio::test]
    async fn crash_recovery_on_the_vm_pool(
        #[values(TYPED, NORMALIZED, PREFIX)] formats: Formats,
    ) {
        crash_matrix(PoolImpl::VmCache, formats).await;
    }

    #[rstest]
    #[tokio::test]
    async fn crash_recovery_on_the_array_pool(
        #[values(TYPED, NORMALIZED, PREFIX)] formats: Formats,
    ) {
        crash_matrix(PoolImpl::Array, formats).await;
    }

    /// What a transaction leaves behind that a crash meets before its end, is
    /// removed once it ends: deleted rows, old entries of the secondary indexes
    /// and the pages of replaced long values. A rollback changes nothing.
    #[rstest]
    #[case::commit(true, true, 1)]
    #[case::commit_after_more_starts(true, true, 3)]
    #[case::rollback(true, false, 1)]
    #[case::rollback_after_more_starts(true, false, 3)]
    #[case::open(false, false, 1)]
    #[tokio::test]
    async fn purge_after_a_recovered_transaction(
        #[case] is_prepared: bool,
        #[case] commits: bool,
        #[case] n_starts: usize,
    ) {
        /// A long value of 3 pages, besides what is in the row.
        fn long(version: u8) -> Vec<u8> {
            vec![version; 40_000]
        }
        /// The delete-marked records of each index, and the pages of the
        /// long values: all rows are in the root.
        async fn in_use(e: &Env, t: &RowTable) -> ([usize; 3], usize) {
            let mut marked = [0; 3];
            for (n, index) in marked.iter_mut().zip(&t.indexes) {
                *n = e.keys(index).await.iter().filter(|k| k.1).count();
            }
            let mut io = e.io.mtr().await.unwrap();
            let def = &t.clust().def;
            let pages = btr_get_size(&mut io, def, true).await.unwrap();
            io.commit().await.unwrap();
            (marked, pages)
        }

        let opts = PoolOpts::new(pool_from_env(), 512);
        let mut e = Env::new_pool_with(opts.clone(), KeyFormat::Typed).await;
        let t = Arc::new(e.t1(true).await);
        let (mut e, ..) =
            Env::open(e.shutdown().await, opts.clone()).await.unwrap();
        let env = e.row_env(&[&t]);
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let trx = begin().await.unwrap();
        let mut before = Model::new();
        for c1 in 0..10 {
            let v = (c2_of(c1, 0), long(c1 as u8));
            insert(&env, &trx, &t, c1, &v).await;
            before.insert(c1, v);
        }
        trx.commit().await.unwrap();
        assert_eq!(in_use(&e, &t).await, ([0; 3], 30));

        let trx = begin().await.unwrap();
        trx.set_support_xa(true);
        let mut after = before.clone();
        for (&c1, old) in &before {
            let new = match c1 {
                0..3 => {
                    delete(&e, &env, &trx, &t, c1).await;
                    after.remove(&c1);
                    continue;
                }
                3..6 => (c2_of(c1, 1), old.1.clone()),
                _ => (old.0.clone(), long(100 + c1 as u8)),
            };
            update(&e, &env, &trx, &t, c1, old, &new).await;
            after.insert(c1, new);
        }
        if is_prepared {
            let xid = Xid { format_id: 1, ..Xid::default() };
            trx.prepare(xid).await.unwrap();
        }
        let id = trx.id();
        std::mem::forget(trx);
        drop(env);

        let mut recovered = Vec::new();
        for start in 0..n_starts {
            let log = &e.pool.as_ref().unwrap().log;
            log.flush_up_to(log.get_lsn()).await.unwrap();
            recovered.clear();
            let dir = if start == 1 { e.shutdown().await } else { e.crash() };
            (e, _, recovered) = Env::open(dir, opts.clone()).await.unwrap();
            assert_eq!(recovered.len(), 1);
        }
        let env = e.row_env(&[&t]);
        let trx = &recovered[0];
        assert_eq!(trx.id(), id);
        assert_eq!(trx.state() == TrxState::Prepared, is_prepared);
        let (model, pages) = if commits {
            trx.commit().await.unwrap();
            (after, 21)
        } else {
            trx.rollback(&mut env.undoer()).await.unwrap();
            (before, 30)
        };
        let purge = TrxPurge::new(&e.sys);
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        assert_eq!(in_use(&e, &t).await, ([0; 3], pages));
        e.validate(&t).await;
        let (rows, c2) = contents(&e, &t).await;
        assert!(rows == model);
        assert!(c2.iter().eq(model.values().map(|v| &v.0)));
    }

    // -----------------------------------------------------------------
    // Concurrency.

    /// `UPDATE t1 SET c3 = v WHERE c1 = c1` (`c2` is `k{c1:05}-0`).
    async fn try_update(
        e: &Env,
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        v: &[u8],
    ) -> Result<(), crate::innodb::innodb0types::DbErr> {
        let c2 = c2_of(c1, 0);
        // X-lock the row with a locking read first, as a client does
        // (`ib_cursor_moveto` with `IB_LOCK_X`, then
        // `ib_cursor_update_row`): the update node of the API assumes
        // the lock (`has_clust_rec_x_lock`, always TRUE in
        // `row_create_update_node_for_client`). Without it the row is
        // not protected between a failed optimistic update and the
        // pessimistic one, which release the page latch in between
        // (`row_upd_clust_rec`, which asserts that the caller holds the
        // lock); another transaction could then lock the row while it
        // carries this transaction's id ("granting a record lock that
        // conflicts with another trx", about 1 run in 16).
        let mut pb = Prebuilt::new(t.clone(), 0);
        pb.select_lock_type = LockMode::X;
        pb.search_tuple = key1(t, 0, Some(&c1.to_be_bytes())).into();
        let r = row_search_for_client(
            env,
            trx,
            &mut pb,
            SrchMode::Ge,
            MatchMode::Exact,
            CurOp::MoveTo,
        )
        .await;
        if r.is_err() {
            trx.mark_sql_stat_end();
            return r;
        }
        let mut node = node_on(e, t, c1).await;
        // The diff only needs the columns that change: `c3`, whatever its
        // current value is.
        node.update = row_upd_calc_diff(
            t,
            &t1_row(t, c1, Some(&c2), Some(b"?")),
            &t1_row(t, c1, Some(&c2), Some(v)),
        );
        let r = row_update_for_client(env, trx, &mut node).await;
        trx.mark_sql_stat_end();
        r
    }

    /// An update of the primary key waits for a row lock in its insert.
    /// When it goes on, it must not wait for the tree latch with the leaf
    /// latched: the holder of the tree latch (here the test, otherwise
    /// purge or a page split) latches leaves (#322).
    #[tokio::test]
    async fn key_update_after_a_lock_wait_does_not_block_the_tree() {
        use std::time::Duration;

        let mut e = Env::new_pool(pool_from_env(), KeyFormat::Typed).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let v = |c1| (c2_of(c1, 0), b"v".to_vec());
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let a = begin().await.unwrap();
        insert(&env, &a, &t, 1, &v(1)).await;
        insert(&env, &a, &t, 2, &v(2)).await;
        a.commit().await.unwrap();

        // B moves row 1 to key 2, which A has deleted.
        let a = begin().await.unwrap();
        let b = begin().await.unwrap();
        delete(&e, &env, &a, &t, 2).await;
        let mut node = node_on(&e, &t, 1).await;
        node.update = row_upd_calc_diff(
            &t,
            &t1_row(&t, 1, Some(&v(1).0), Some(&v(1).1)),
            &t1_row(&t, 2, Some(&v(2).0), Some(&v(2).1)),
        );
        let update = tokio::spawn({
            let (env, b) = (env.clone(), b.clone());
            async move { row_update_for_client(&env, &b, &mut node).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!update.is_finished(), "B must wait for A's row lock");

        let root = t.clust().def.root_page_id();
        let mut io = e.io.mtr().await.unwrap();
        io.lock_index(&t.clust().def, true).await.unwrap();
        a.commit().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!update.is_finished(), "B must wait for the tree latch");
        // The tree has one page: its root is the leaf B has changed.
        tokio::time::timeout(
            Duration::from_secs(10),
            io.latch_page(root, PageLatch::X),
        )
        .await
        .expect("deadlock: B waits for the tree latch and holds the leaf")
        .unwrap();
        io.commit().await.unwrap();
        drop(io);
        update.await.unwrap().unwrap();
        b.commit().await.unwrap();

        TrxPurge::new(&e.sys).run_until_idle(&mut env.purger()).await.unwrap();
        e.validate(&t).await;
        let (rows, _) = contents(&e, &t).await;
        assert_eq!(rows, Model::from([(2, v(2))]));
    }

    /// The search for the implicit lock on a secondary index record leaves
    /// no page of the clustered index latched, because the caller may wait
    /// for the tree latch of that index next (#322).
    #[tokio::test]
    async fn implicit_lock_check_releases_the_clustered_leaf() {
        let mut e = Env::new_pool(pool_from_env(), KeyFormat::Typed).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let a = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &a, &t, 1, &(c2_of(1, 0), b"v".to_vec())).await;
        let sec = &t.indexes[1];
        let rec = e.scan(sec).await.remove(0);
        let mut io = e.io.mtr().await.unwrap();
        for holder in [Some(a.id()), None] {
            let found = row_vers_impl_x_locked(&mut io, &e.sys, &t, sec, &rec)
                .await
                .unwrap();
            assert_eq!(found, holder);
            assert_eq!(io.page_latch(t.clust().def.root_page_id()), None);
            if holder.is_some() {
                a.commit().await.unwrap();
            }
        }
        io.commit().await.unwrap();
    }

    /// A locking scan of the clustered index from the right end. Returns
    /// the values of `c1`.
    async fn locking_scan(
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        mode: LockMode,
    ) -> Result<Vec<u32>, DbErr> {
        let mut pb = Prebuilt::new(t.clone(), 0);
        pb.select_lock_type = mode;
        let mut dir = CurOp::MoveTo;
        let mut out = Vec::new();
        loop {
            let r = row_search_for_client(
                env,
                trx,
                &mut pb,
                SrchMode::L,
                MatchMode::Default,
                dir,
            )
            .await;
            match r {
                Ok(()) => {}
                Err(DbErr::EndOfIndex) => return Ok(out),
                Err(e) => return Err(e),
            }
            let c1 = pb.current().unwrap().field(0).unwrap();
            out.push(u32::from_be_bytes(c1.try_into().unwrap()));
            pb.leave_row();
            dir = CurOp::Prev;
        }
    }

    /// The first `c1` of each leaf of the clustered index but the first.
    async fn first_keys(e: &Env, t: &RowTable) -> Vec<u32> {
        let mut io = e.io.mtr().await.unwrap();
        let def = &t.clust().def;
        let mut c = BtrPcur::new(def);
        c.open_at_index_side(&mut io, true, def, BTR_SEARCH_LEAF)
            .await
            .unwrap();
        let (mut out, mut page) = (Vec::new(), c.page());
        while c.move_to_next_user_rec(&mut io).await.unwrap() {
            if c.page() != page {
                page = c.page();
                let p = io.page(page.space_id, page.page_no).await.unwrap();
                let r = RecCopy::from_buf(p, c.rec(), def).unwrap();
                let c1 = r.field(0).unwrap().try_into().unwrap();
                out.push(u32::from_be_bytes(c1));
            }
        }
        io.commit().await.unwrap();
        out
    }

    /// With READ COMMITTED, the locks of a backward locking read are those of
    /// 1.0.6: it locks the supremum of a page if the first record of the page
    /// after it is gone, and otherwise doesn't pass the supremum. In the
    /// prefix format it never does, because a separator doesn't tell. With
    /// REPEATABLE READ it locks the end of every page, unlike 1.0.6.
    #[rstest]
    #[tokio::test]
    async fn backward_locking_reads_lock_the_ends_of_pages(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
        #[values(false, true)] delete_firsts: bool,
        #[values(
            IsolationLevel::ReadCommitted,
            IsolationLevel::RepeatableRead
        )]
        level: IsolationLevel,
    ) {
        let mut e = Env::new(format).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut rows: Vec<u32> = (1..=600).collect();
        for &c1 in &rows {
            insert(&env, &trx, &t, c1, &(c2_of(c1, 0), vec![1; 150])).await;
        }
        trx.commit().await.unwrap();
        let firsts = first_keys(&e, &t).await;
        assert!(firsts.len() > 3);
        if delete_firsts {
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            for &c1 in &firsts {
                delete(&e, &env, &trx, &t, c1).await;
            }
            trx.commit().await.unwrap();
            let purge = TrxPurge::new(&e.sys);
            purge.run_until_idle(&mut env.purger()).await.unwrap();
            rows.retain(|c1| !firsts.contains(c1));
        }
        rows.reverse();

        let trx = e.sys.trx_begin(level).await.unwrap();
        let got = locking_scan(&env, &trx, &t, LockMode::X).await.unwrap();
        assert_eq!(got, rows);
        let on_supremum = e
            .lock_sys
            .trx_locks(TrxId(trx.id()))
            .iter()
            .filter(|l| l.page_id.is_some())
            .filter(|l| l.heap_nos.contains(&PAGE_HEAP_NO_SUPREMUM))
            .count();
        let want = match level {
            // The one at the end of the index.
            IsolationLevel::ReadCommitted
                if !delete_firsts || t.clust().def.has_prefix_pages() =>
            {
                1
            }
            _ => firsts.len() + 1,
        };
        assert_eq!(on_supremum, want);
        trx.commit().await.unwrap();
    }

    /// Backward locking scans while other transactions insert and delete
    /// rows, with purge: the scans wait for row locks in the middle of a
    /// page, and find the page split, merged or gone. The rows that nobody
    /// deletes appear in every scan, each once and in order.
    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn backward_locking_scans_meet_changes(
        #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
        imp: PoolImpl,
    ) {
        for &format in key_formats(imp) {
            backward_locking_scans(imp, format).await;
        }
    }

    async fn backward_locking_scans(imp: PoolImpl, format: KeyFormat) {
        use std::time::Duration;
        const ROWS: u32 = 1500;
        const RR: IsolationLevel = IsolationLevel::RepeatableRead;
        let mut e = Env::new_pool(imp, format).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        e.lock_sys.set_lock_wait_timeout(Some(Duration::from_secs(60)));
        let trx = e.sys.trx_begin(RR).await.unwrap();
        let stable: Vec<u32> =
            (0..ROWS).rev().filter(|c| c % 8 == 0).collect();
        for &c1 in &stable {
            insert(&env, &trx, &t, c1, &(c2_of(c1, 0), vec![1; 200])).await;
        }
        trx.commit().await.unwrap();
        let e = Arc::new(e);

        let writer = {
            let (e, env, t) = (e.clone(), env.clone(), t.clone());
            tokio::spawn(async move {
                let purge = TrxPurge::new(&e.sys);
                let mut rng = Rng(0x51_7CC1_B727_220A);
                for round in 0..if full_tests() { 25 } else { 12 } {
                    let from = rng.below(u64::from(ROWS)) as u32;
                    let mut run: Vec<u32> =
                        (from..from + 100).filter(|c| c % 8 != 0).collect();
                    if round % 2 == 0 {
                        run.reverse();
                    }
                    // Each statement is a transaction, so nobody waits in a
                    // circle.
                    for &c1 in &run {
                        let trx = e.sys.trx_begin(RR).await.unwrap();
                        let v = (c2_of(c1, 0), vec![2; 200]);
                        insert(&env, &trx, &t, c1, &v).await;
                        trx.commit().await.unwrap();
                    }
                    for &c1 in &run {
                        let trx = e.sys.trx_begin(RR).await.unwrap();
                        delete(&e, &env, &trx, &t, c1).await;
                        trx.commit().await.unwrap();
                    }
                    purge.run_until_idle(&mut env.purger()).await.unwrap();
                }
            })
        };
        let mut n = 0;
        while !writer.is_finished() || n == 0 {
            for level in [RR, IsolationLevel::ReadCommitted] {
                let trx = e.sys.trx_begin(level).await.unwrap();
                let mode = if n % 2 == 0 { LockMode::X } else { LockMode::S };
                let mut got = tokio::time::timeout(
                    Duration::from_secs(120),
                    locking_scan(&env, &trx, &t, mode),
                )
                .await
                .expect("the scan hangs")
                .unwrap();
                trx.commit().await.unwrap();
                assert!(got.is_sorted_by(|a, b| a > b), "order: {got:?}");
                got.retain(|c1| c1 % 8 == 0);
                assert_eq!(got, stable);
                n += 1;
            }
            tokio::task::yield_now().await;
        }
        writer.await.unwrap();
        eprintln!("{imp:?} {format:?}: {n} scans");
        TrxPurge::new(&e.sys).run_until_idle(&mut env.purger()).await.unwrap();
        e.validate(&t).await;
    }

    /// Transactions of several tasks on a multi-threaded runtime update
    /// overlapping rows in random order: lock waits, deadlocks (the
    /// victim is rolled back whole) and lock wait timeouts (the statement
    /// is rolled back) all happen, nothing hangs (every wait is bounded
    /// by `tokio::time::timeout`), and the rows end up with the value of
    /// the last committed update of each, the trees and file spaces valid.
    async fn concurrent_transactions(
        imp: PoolImpl,
        format: KeyFormat,
    ) -> String {
        use std::{
            sync::atomic::{AtomicU64, Ordering},
            time::Duration,
        };

        const ROWS: u32 = 24;
        const TASKS: u64 = 6;
        const TRXS: u64 = 30;

        let mut e = Env::new_pool(imp, format).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        {
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            for c1 in 1..=ROWS {
                insert(&env, &trx, &t, c1, &(c2_of(c1, 0), b"init".to_vec()))
                    .await;
            }
            trx.commit().await.unwrap();
        }
        let e = Arc::new(e);

        // A deterministic deadlock: A holds row 1 and waits for row 2, B
        // holds row 2 and asks for row 1; one of them is the victim.
        e.lock_sys.set_lock_wait_timeout(Some(Duration::from_secs(20)));
        let a = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let b = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        try_update(&e, &env, &a, &t, 1, b"a1").await.unwrap();
        try_update(&e, &env, &b, &t, 2, b"b2").await.unwrap();
        let wait_a = {
            let (e, env, a, t) =
                (e.clone(), env.clone(), a.clone(), t.clone());
            tokio::spawn(async move {
                try_update(&e, &env, &a, &t, 2, b"a2").await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        if wait_a.is_finished() {
            panic!("A must wait for B's lock: {:?}", wait_a.await);
        }
        let rb = tokio::time::timeout(
            Duration::from_secs(10),
            try_update(&e, &env, &b, &t, 1, b"b1"),
        )
        .await
        .expect("deadlock not detected");
        let ra = tokio::time::timeout(Duration::from_secs(10), wait_a)
            .await
            .expect("A hangs")
            .unwrap();
        let (winner, victim, want) = match (ra, rb) {
            (Ok(()), Err(DbErr::Deadlock)) => (a, b, [b"a1", b"a2"]),
            (Err(DbErr::Deadlock), Ok(())) => (b, a, [b"b1", b"b2"]),
            other => panic!("one deadlock victim expected: {other:?}"),
        };
        winner.commit().await.unwrap();
        // The victim was rolled back whole; committing it does nothing.
        victim.commit().await.unwrap();
        let (rows, _) = contents(&e, &t).await;
        assert_eq!(rows[&1].1, want[0]);
        assert_eq!(rows[&2].1, want[1]);

        // A lock wait timeout rolls back the statement only.
        e.lock_sys.set_lock_wait_timeout(Some(Duration::from_millis(150)));
        let a = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let b = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        try_update(&e, &env, &b, &t, 4, b"b4").await.unwrap();
        try_update(&e, &env, &a, &t, 3, b"a3").await.unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            try_update(&e, &env, &b, &t, 3, b"b3").await,
            Err(DbErr::LockWaitTimeout)
        );
        assert!(started.elapsed() >= Duration::from_millis(100));
        a.commit().await.unwrap();
        b.commit().await.unwrap();
        let (rows, _) = contents(&e, &t).await;
        assert_eq!(
            (&rows[&3].1[..], &rows[&4].1[..]),
            (&b"a3"[..], &b"b4"[..])
        );

        // The random phase. Each update's value names its writer; the
        // commit sequence number is taken while the transaction still
        // holds its row locks, so for each row the committed write with
        // the highest number must be the final value.
        e.lock_sys.set_lock_wait_timeout(Some(Duration::from_millis(400)));
        let seq = Arc::new(AtomicU64::new(0));
        let mut tasks = Vec::new();
        for task in 0..TASKS {
            let (e, env, t, seq) =
                (e.clone(), env.clone(), t.clone(), seq.clone());
            tasks.push(tokio::spawn(async move {
                let mut rng =
                    Rng(0x51_7CC1_B727_220A ^ ((task + 1) * 0x9E37_79B9));
                let mut committed: Vec<(u64, u32, Vec<u8>)> = Vec::new();
                let (mut deadlocks, mut timeouts, mut commits) = (0, 0, 0);
                for n in 0..TRXS {
                    let trx = e
                        .sys
                        .trx_begin(IsolationLevel::RepeatableRead)
                        .await
                        .unwrap();
                    let mut writes = Vec::new();
                    let mut failed = None;
                    for _ in 0..2 + rng.below(3) {
                        let c1 = 1 + rng.below(ROWS as u64) as u32;
                        let v = format!("t{task}-{n}-{c1}").into_bytes();
                        match try_update(&e, &env, &trx, &t, c1, &v).await {
                            Ok(()) => writes.push((c1, v)),
                            Err(err) => {
                                failed = Some(err);
                                break;
                            }
                        }
                        tokio::task::yield_now().await;
                    }
                    match failed {
                        None => {
                            let s = seq.fetch_add(1, Ordering::SeqCst);
                            trx.commit().await.unwrap();
                            commits += 1;
                            committed.extend(
                                writes.into_iter().map(|(c, v)| (s, c, v)),
                            );
                        }
                        Some(DbErr::Deadlock) => {
                            // Already rolled back whole.
                            deadlocks += 1;
                            trx.commit().await.unwrap();
                        }
                        Some(DbErr::LockWaitTimeout) => {
                            timeouts += 1;
                            trx.rollback(&mut env.undoer()).await.unwrap();
                        }
                        Some(err) => panic!("task {task}: {err:?}"),
                    }
                }
                (committed, deadlocks, timeouts, commits)
            }));
        }
        let mut last: BTreeMap<u32, (u64, Vec<u8>)> = BTreeMap::new();
        let (mut deadlocks, mut timeouts, mut commits) = (0, 0, 0);
        for h in tasks {
            let (c, d, to, n) =
                tokio::time::timeout(Duration::from_secs(120), h)
                    .await
                    .expect("a task hangs")
                    .unwrap();
            deadlocks += d;
            timeouts += to;
            commits += n;
            for (s, c1, v) in c {
                let e = last.entry(c1).or_insert((s, v.clone()));
                if s >= e.0 {
                    *e = (s, v);
                }
            }
        }
        assert!(commits > 0);
        TrxPurge::new(&e.sys).run_until_idle(&mut env.purger()).await.unwrap();
        e.validate(&t).await;
        let (rows, sec) = contents(&e, &t).await;
        assert_eq!(rows.len(), ROWS as usize);
        for (c1, (_, v)) in &last {
            assert_eq!(&rows[c1].1, v, "row {c1}");
        }
        assert_eq!(sec.len(), ROWS as usize);
        format!(
            "{imp:?}: {commits} commits, {deadlocks} deadlock victims and {timeouts} lock wait timeouts in the random phase (plus the forced deadlock and timeout)"
        )
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_transactions_on_the_hash_pool(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(300),
            concurrent_transactions(PoolImpl::Hash, format),
        )
        .await
        .expect("hang");
        println!("{line}");
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_transactions_on_the_vm_pool(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(300),
            concurrent_transactions(PoolImpl::VmCache, format),
        )
        .await
        .expect("hang");
        println!("{line}");
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_transactions_on_the_array_pool(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(300),
            concurrent_transactions(PoolImpl::Array, format),
        )
        .await
        .expect("hang");
        println!("{line}");
    }
}
