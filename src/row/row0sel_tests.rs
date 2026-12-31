//! Tests of searching and fetching rows: scans, exact and prefix
//! matches, consistent reads through read views and locking reads.

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use pretty_assertions::assert_eq;

    use rstest::rstest;

    use crate::{
        btr::btr0io::PageLatch,
        fut::fut0fut::FilePages,
        innodb::innodb0types::DbErr,
        lock::{lock0trx::IsolationLevel, lock0types::LockMode},
        row::{
            row0env::RowEnv,
            row0ins::{InsNode, row_insert_for_client},
            row0sel::{
                CurOp, MatchMode, Prebuilt, SrchMode, row_search_for_client,
            },
            row0test::{Env, key1, t1_row},
            row0trx::trx_handle,
            row0types::{RowTable, tuple_of},
            row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
        },
        srv::KeyFormat,
        trx::trx0trx::Trx,
    };

    fn c1_of(pb: &Prebuilt) -> u32 {
        u32::from_be_bytes(
            pb.current().unwrap().field(0).unwrap().try_into().unwrap(),
        )
    }

    /// `(c1, c2)` of the current (clustered) row.
    fn row_of(pb: &Prebuilt) -> (u32, Vec<u8>) {
        let r = pb.current().unwrap();
        (c1_of(pb), r.field(3).unwrap().to_vec())
    }

    async fn insert(
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        c2: &[u8],
        c3: &[u8],
    ) -> Result<(), DbErr> {
        let mut node = InsNode::new(t.clone());
        node.row = t1_row(t, c1, Some(c2), Some(c3));
        let r = row_insert_for_client(env, trx, &mut node).await;
        trx.mark_sql_stat_end();
        r
    }

    async fn setup(n: u32, format: KeyFormat) -> (Env, Arc<RowTable>, RowEnv) {
        let mut e = Env::new(format).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for i in 1..=n {
            // c3 has two rows per 10-byte prefix.
            insert(
                &env,
                &trx,
                &t,
                i * 10,
                format!("k{i:04}").as_bytes(),
                format!("prefix{:04}{i}", i / 2).as_bytes(),
            )
            .await
            .unwrap();
        }
        trx.commit().await.unwrap();
        (e, t, env)
    }

    /// All rows from one end in `dir`, as `(c1, c2)`.
    async fn scan(
        env: &RowEnv,
        trx: &Arc<Trx>,
        pb: &mut Prebuilt,
        up: bool,
    ) -> Vec<(u32, Vec<u8>)> {
        pb.search_tuple = tuple_of(Vec::new()).into();
        let (mode, dir) = if up {
            (SrchMode::G, CurOp::Next)
        } else {
            (SrchMode::L, CurOp::Prev)
        };
        let mut out = Vec::new();
        let mut r = row_search_for_client(
            env,
            trx,
            pb,
            mode,
            MatchMode::Default,
            CurOp::MoveTo,
        )
        .await;
        while r.is_ok() {
            out.push(row_of(pb));
            pb.leave_row();
            r = row_search_for_client(
                env,
                trx,
                pb,
                mode,
                MatchMode::Default,
                dir,
            )
            .await;
        }
        assert_eq!(r, Err(DbErr::EndOfIndex));
        out
    }

    fn rows(range: impl Iterator<Item = u32>) -> Vec<(u32, Vec<u8>)> {
        range.map(|i| (i * 10, format!("k{i:04}").into_bytes())).collect()
    }

    #[rstest]
    #[tokio::test]
    async fn scans_both_ways(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env) = setup(500, format).await;
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut pb = Prebuilt::new(t.clone(), 0);
        assert_eq!(scan(&env, &trx, &mut pb, true).await, rows(1..=500));
        let mut pb = Prebuilt::new(t.clone(), 0);
        assert_eq!(
            scan(&env, &trx, &mut pb, false).await,
            rows((1..=500).rev())
        );
        // Through the unique secondary index, fetching whole rows.
        let mut pb = Prebuilt::new(t.clone(), 1);
        pb.need_to_access_clustered = true;
        assert_eq!(scan(&env, &trx, &mut pb, true).await, rows(1..=500));
        trx.commit().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn exact_and_prefix_matches(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env) = setup(50, format).await;
        for lock in [LockMode::None, LockMode::X] {
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            let mut pb = Prebuilt::new(t.clone(), 0);
            pb.select_lock_type = lock;
            // Twice: the second time a consistent read may take the
            // shortcut (the read view exists).
            for _ in 0..2 {
                pb.search_tuple =
                    key1(&t, 0, Some(&70u32.to_be_bytes())).into();
                row_search_for_client(
                    &env,
                    &trx,
                    &mut pb,
                    SrchMode::Ge,
                    MatchMode::Exact,
                    CurOp::MoveTo,
                )
                .await
                .unwrap();
                assert_eq!(row_of(&pb), (70, b"k0007".to_vec()));
                assert_eq!(pb.result, 0);
            }
            pb.search_tuple = key1(&t, 0, Some(&75u32.to_be_bytes())).into();
            assert_eq!(
                row_search_for_client(
                    &env,
                    &trx,
                    &mut pb,
                    SrchMode::Ge,
                    MatchMode::Exact,
                    CurOp::MoveTo
                )
                .await,
                Err(DbErr::RecordNotFound)
            );
            // Closest match.
            row_search_for_client(
                &env,
                &trx,
                &mut pb,
                SrchMode::Ge,
                MatchMode::Default,
                CurOp::MoveTo,
            )
            .await
            .unwrap();
            assert_eq!(c1_of(&pb), 80);
            assert!(pb.result < 0);
            row_search_for_client(
                &env,
                &trx,
                &mut pb,
                SrchMode::Le,
                MatchMode::Default,
                CurOp::MoveTo,
            )
            .await
            .unwrap();
            assert_eq!(c1_of(&pb), 70);

            // A unique secondary key.
            let mut pb = Prebuilt::new(t.clone(), 1);
            pb.select_lock_type = lock;
            pb.need_to_access_clustered = true;
            pb.search_tuple = key1(&t, 1, Some(b"k0033")).into();
            row_search_for_client(
                &env,
                &trx,
                &mut pb,
                SrchMode::Ge,
                MatchMode::Exact,
                CurOp::MoveTo,
            )
            .await
            .unwrap();
            assert_eq!(row_of(&pb), (330, b"k0033".to_vec()));

            // Two rows share each prefix of the c3 index: a consistent
            // read prefetches both; the API then moves with
            // ROW_SEL_DEFAULT.
            let mut pb = Prebuilt::new(t.clone(), 2);
            pb.select_lock_type = lock;
            pb.need_to_access_clustered = true;
            pb.search_tuple = key1(&t, 2, Some(b"prefix0010")).into();
            row_search_for_client(
                &env,
                &trx,
                &mut pb,
                SrchMode::Ge,
                MatchMode::Exact,
                CurOp::MoveTo,
            )
            .await
            .unwrap();
            let mut got = vec![c1_of(&pb)];
            for _ in 0..2 {
                pb.leave_row();
                pb.search_tuple = tuple_of(Vec::new()).into();
                row_search_for_client(
                    &env,
                    &trx,
                    &mut pb,
                    SrchMode::G,
                    MatchMode::Default,
                    CurOp::Next,
                )
                .await
                .unwrap();
                got.push(c1_of(&pb));
            }
            // The row that ended the prefetch (220) is not skipped, as it
            // is in 1.0.6.
            assert_eq!(got, [200, 210, 220]);

            // A byte prefix of a VARCHAR key.
            let mut pb = Prebuilt::new(t.clone(), 1);
            pb.select_lock_type = lock;
            pb.need_to_access_clustered = true;
            pb.search_tuple = key1(&t, 1, Some(b"k002")).into();
            row_search_for_client(
                &env,
                &trx,
                &mut pb,
                SrchMode::Ge,
                MatchMode::ExactPrefix,
                CurOp::MoveTo,
            )
            .await
            .unwrap();
            assert_eq!(c1_of(&pb), 200);
            pb.search_tuple = key1(&t, 1, Some(b"k009")).into();
            assert_eq!(
                row_search_for_client(
                    &env,
                    &trx,
                    &mut pb,
                    SrchMode::Ge,
                    MatchMode::ExactPrefix,
                    CurOp::MoveTo
                )
                .await,
                Err(DbErr::RecordNotFound)
            );
            trx.commit().await.unwrap();
        }
    }

    #[rstest]
    #[tokio::test]
    async fn consistent_read_sees_its_snapshot(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env) = setup(20, format).await;
        let reader =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut pb = Prebuilt::new(t.clone(), 0);
        pb.search_tuple = key1(&t, 0, Some(&10u32.to_be_bytes())).into();
        row_search_for_client(
            &env,
            &reader,
            &mut pb,
            SrchMode::Ge,
            MatchMode::Exact,
            CurOp::MoveTo,
        )
        .await
        .unwrap();

        // Another transaction changes rows and commits.
        let w = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &w, &t, 55, b"new", b"new").await.unwrap();
        for (c1, c2) in [(30u32, "k0003"), (100, "k0010")] {
            let mut node = UpdNode::new(t.clone());
            {
                let mut io = e.io.mtr().await.unwrap();
                assert!(
                    node.position_on_ref(
                        &mut io,
                        &key1(&t, 0, Some(&c1.to_be_bytes()))
                    )
                    .await
                    .unwrap()
                );
            }
            let old = t1_row(&t, c1, Some(c2.as_bytes()), None);
            let new =
                t1_row(&t, c1, Some(format!("{c2}-upd").as_bytes()), None);
            node.update = row_upd_calc_diff(&t, &old, &new);
            row_update_for_client(&env, &w, &mut node).await.unwrap();
        }
        let mut node = UpdNode::new(t.clone());
        {
            let mut io = e.io.mtr().await.unwrap();
            assert!(
                node.position_on_ref(
                    &mut io,
                    &key1(&t, 0, Some(&150u32.to_be_bytes()))
                )
                .await
                .unwrap()
            );
        }
        node.is_delete = true;
        row_update_for_client(&env, &w, &mut node).await.unwrap();
        w.commit().await.unwrap();

        // The reader still sees its snapshot, through either index.
        pb.sql_stat_start = false;
        assert_eq!(scan(&env, &reader, &mut pb, true).await, rows(1..=20));
        let mut pb = Prebuilt::new(t.clone(), 1);
        pb.sql_stat_start = false;
        pb.need_to_access_clustered = true;
        assert_eq!(scan(&env, &reader, &mut pb, true).await, rows(1..=20));
        reader.commit().await.unwrap();

        // A new transaction sees the changes.
        let r2 =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut pb = Prebuilt::new(t.clone(), 1);
        pb.need_to_access_clustered = true;
        let got = scan(&env, &r2, &mut pb, true).await;
        assert_eq!(got.len(), 20);
        assert!(got.contains(&(30, b"k0003-upd".to_vec())));
        assert!(got.contains(&(55, b"new".to_vec())));
        assert!(!got.iter().any(|r| r.0 == 150));
        r2.commit().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn locking_read_blocks_inserts_into_the_range(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env) = setup(10, format).await;
        let a = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut pb = Prebuilt::new(t.clone(), 0);
        pb.select_lock_type = LockMode::S;
        // c1 >= 40, next-key locked up to 60.
        pb.search_tuple = key1(&t, 0, Some(&40u32.to_be_bytes())).into();
        row_search_for_client(
            &env,
            &a,
            &mut pb,
            SrchMode::Ge,
            MatchMode::Default,
            CurOp::MoveTo,
        )
        .await
        .unwrap();
        for _ in 0..2 {
            pb.leave_row();
            row_search_for_client(
                &env,
                &a,
                &mut pb,
                SrchMode::Ge,
                MatchMode::Default,
                CurOp::Next,
            )
            .await
            .unwrap();
        }
        assert_eq!(c1_of(&pb), 60);

        let b = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        // Before the range: not blocked.
        insert(&env, &b, &t, 35, b"b35", b"x").await.unwrap();
        let (env2, t2, b2) = (env.clone(), t.clone(), b.clone());
        let h = tokio::spawn(async move {
            insert(&env2, &b2, &t2, 45, b"b45", b"x").await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!h.is_finished());
        a.commit().await.unwrap();
        h.await.unwrap().unwrap();
        b.commit().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn locking_read_waits_for_the_writer(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env) = setup(10, format).await;
        let w = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut node = UpdNode::new(t.clone());
        {
            let mut io = e.io.mtr().await.unwrap();
            assert!(
                node.position_on_ref(
                    &mut io,
                    &key1(&t, 0, Some(&50u32.to_be_bytes()))
                )
                .await
                .unwrap()
            );
        }
        node.update = row_upd_calc_diff(
            &t,
            &t1_row(&t, 50, Some(b"k0005"), None),
            &t1_row(&t, 50, Some(b"w"), None),
        );
        row_update_for_client(&env, &w, &mut node).await.unwrap();

        let r = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let (env2, t2, r2) = (env.clone(), t.clone(), r.clone());
        let h = tokio::spawn(async move {
            let mut pb = Prebuilt::new(t2.clone(), 1);
            pb.select_lock_type = LockMode::X;
            pb.need_to_access_clustered = true;
            pb.search_tuple = key1(&t2, 1, Some(b"w")).into();
            let res = row_search_for_client(
                &env2,
                &r2,
                &mut pb,
                SrchMode::Ge,
                MatchMode::Exact,
                CurOp::MoveTo,
            )
            .await;
            res.map(|()| row_of(&pb))
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!h.is_finished());
        w.commit().await.unwrap();
        assert_eq!(h.await.unwrap(), Ok((50, b"w".to_vec())));
        r.commit().await.unwrap();
    }

    /// Lets `search` run until it waits.
    async fn until_it_waits<T>(
        search: std::pin::Pin<&mut impl Future<Output = T>>,
    ) {
        let r = tokio::time::timeout(Duration::from_millis(50), search).await;
        assert!(r.is_err(), "it doesn't wait");
    }

    /// Searches the whole key `key` of the index `pb.index`.
    async fn find_exactly(
        env: &RowEnv,
        trx: &Arc<Trx>,
        pb: &mut Prebuilt,
        key: &[u8],
    ) -> Result<(), DbErr> {
        let (t, col) = (pb.table.clone(), pb.index);
        pb.search_tuple = key1(&t, col, Some(key)).into();
        let (mode, exact) = (SrchMode::Ge, MatchMode::Exact);
        row_search_for_client(env, trx, pb, mode, exact, CurOp::MoveTo).await
    }

    /// A search gives the row that it finds the memory of the row that the last
    /// search has replaced, unless that is large.
    #[rstest]
    #[case(700, true)]
    #[case(2000, false)]
    #[tokio::test]
    async fn a_search_uses_the_memory_of_a_replaced_row(
        #[case] len: usize,
        #[case] is_kept: bool,
    ) {
        let (e, t, env) = setup(10, KeyFormat::Typed).await;
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &trx, &t, 45, b"long", &vec![7; len]).await.unwrap();
        let mut pb = Prebuilt::new(t.clone(), 0);
        let mut sizes = Vec::new();
        for c1 in [45u32, 10, 20] {
            let key = c1.to_be_bytes();
            find_exactly(&env, &trx, &mut pb, &key).await.unwrap();
            assert_eq!(c1_of(&pb), c1);
            sizes.push(pb.current().unwrap().buf.capacity());
        }
        assert!(sizes[0] >= len && sizes[1] < 700, "{sizes:?}");
        assert_eq!(sizes[2] == sizes[0], is_kept, "{sizes:?}");
        trx.commit().await.unwrap();
    }

    /// A locking search waits for the lock on the table. The row that it looks
    /// for is inserted meanwhile, before the one that it has come to.
    #[tokio::test]
    async fn a_search_that_has_waited_for_the_table_finds_a_new_row() {
        let (e, t, env) = setup(10, KeyFormat::Typed).await;
        let w = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let locks = e.sys.lock_sys();
        let s = locks.lock_table(0, &trx_handle(&w), t.id(), LockMode::X);
        assert!(s.unwrap().is_granted());

        let r = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut pb = Prebuilt::new(t.clone(), 0);
        pb.select_lock_type = LockMode::S;
        let key = 45u32.to_be_bytes();
        let mut search = Box::pin(find_exactly(&env, &r, &mut pb, &key));
        until_it_waits(search.as_mut()).await;
        insert(&env, &w, &t, 45, b"new", b"x").await.unwrap();
        w.commit().await.unwrap();
        assert_eq!(search.await, Ok(()));
        assert_eq!(c1_of(&pb), 45);
        r.commit().await.unwrap();
    }

    /// A locking search in a unique secondary index has to wait before it can
    /// lock the entry. Meanwhile another row gets the key, and its entry comes
    /// before that one.
    #[tokio::test]
    async fn a_search_finds_the_new_row_with_its_unique_key() {
        let (e, t, env) = setup(10, KeyFormat::Typed).await;
        // As long as this one runs, the search looks for implicit locks.
        let a = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &a, &t, 1000, b"z", b"x").await.unwrap();
        let mut io = e.io.mtr().await.unwrap();
        io.try_latch(t.clust().def.root_page_id(), PageLatch::X).unwrap();

        let r = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut pb = Prebuilt::new(t.clone(), 1);
        pb.select_lock_type = LockMode::S;
        pb.need_to_access_clustered = true;
        let mut search = Box::pin(find_exactly(&env, &r, &mut pb, b"k0005"));
        until_it_waits(search.as_mut()).await;
        io.commit().await.unwrap();
        let w = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut node = UpdNode::new(t.clone());
        let mut io = e.io.mtr().await.unwrap();
        let key = key1(&t, 0, Some(&50u32.to_be_bytes()));
        assert!(node.position_on_ref(&mut io, &key).await.unwrap());
        node.is_delete = true;
        row_update_for_client(&env, &w, &mut node).await.unwrap();
        insert(&env, &w, &t, 45, b"k0005", b"x").await.unwrap();
        w.commit().await.unwrap();
        assert_eq!(search.await, Ok(()));
        assert_eq!(c1_of(&pb), 45);
        for trx in [r, a] {
            trx.commit().await.unwrap();
        }
    }
}
