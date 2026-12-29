//! Tests of inserting rows and of rolling inserts back, on real B-trees.

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use std::{sync::Arc, time::Duration};

    use pretty_assertions::assert_eq;

    use rstest::rstest;

    use crate::fut::fut0fut::waiting;
    use crate::{
        btr::{
            btr0cur::{
                BtrCur, BtrTrx, btr_cur_del_mark_set_clust_rec,
                btr_cur_del_mark_set_sec_rec,
            },
            btr0pcur::BtrPcur,
            btr0types::BTR_MODIFY_LEAF,
        },
        data::data0types::DATA_INT,
        dict::dict0mem::{DICT_CLUSTERED, DictTable},
        innodb::innodb0types::DbErr,
        lock::lock0trx::IsolationLevel,
        row::{
            row0env::RowEnv,
            row0ext::BtrExtern,
            row0ins::{InsNode, row_insert_for_client},
            row0row::{row_build_index_entry, row_search_index_entry},
            row0test::{Env, SPACE, keys, scan, t1_row, validate},
            row0trx::RowTrx,
            row0types::RowTable,
            row0vers::pcur_user_rec,
        },
        srv::KeyFormat,
        trx::trx0trx::Trx,
    };

    async fn insert(
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        c2: Option<&[u8]>,
        c3: Option<&[u8]>,
    ) -> Result<(), DbErr> {
        let mut node = InsNode::new(t.clone());
        node.row = t1_row(t, c1, c2, c3);
        let r = row_insert_for_client(env, trx, &mut node).await;
        trx.mark_sql_stat_end();
        r
    }

    fn be(v: u32) -> Option<Vec<u8>> {
        Some(v.to_be_bytes().to_vec())
    }

    #[rstest]
    #[tokio::test]
    async fn inserts_and_duplicate_keys(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        for comp in [false, true] {
            let mut e = Env::new(format).await;
            let t = Arc::new(e.t1(comp).await);
            let env = e.row_env(&[&t]);
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            // Descending, to split pages from the other end too.
            for i in (1..=300u32).rev() {
                let k = format!("key{i:04}");
                insert(
                    &env,
                    &trx,
                    &t,
                    i,
                    Some(k.as_bytes()),
                    Some(b"blob value"),
                )
                .await
                .unwrap();
            }
            trx.commit().await.unwrap();
            {
                let mut io = e.io.mtr().await.unwrap();
                validate(&mut io, &t).await;
                let c = keys(&mut io, t.clust()).await;
                assert_eq!(
                    c,
                    (1..=300).map(|i| (be(i), false)).collect::<Vec<_>>()
                );
                assert_eq!(scan(&mut io, &t.indexes[1]).await.len(), 300);
                assert_eq!(scan(&mut io, &t.indexes[2]).await.len(), 300);
            }

            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            // Primary key.
            assert_eq!(
                insert(&env, &trx, &t, 7, Some(b"new"), None).await,
                Err(DbErr::DuplicateKey)
            );
            // Unique secondary key: the clustered record is inserted first
            // and removed by the statement rollback.
            assert_eq!(
                insert(&env, &trx, &t, 1000, Some(b"key0003"), None).await,
                Err(DbErr::DuplicateKey)
            );
            // SQL NULL is never a duplicate.
            insert(&env, &trx, &t, 1001, None, None).await.unwrap();
            insert(&env, &trx, &t, 1002, None, None).await.unwrap();
            assert_eq!(trx.state(), crate::trx::trx0types::TrxState::Active);
            trx.commit().await.unwrap();
            let mut io = e.io.mtr().await.unwrap();
            validate(&mut io, &t).await;
            let c = keys(&mut io, t.clust()).await;
            assert_eq!(c.len(), 302);
            assert_eq!(c[300..], [(be(1001), false), (be(1002), false)]);
            let s = keys(&mut io, &t.indexes[1]).await;
            assert_eq!(s.len(), 302);
            assert_eq!(s[..2], [(None, false), (None, false)]);
            assert!(!s.iter().any(|(k, _)| k.as_deref() == Some(b"new")));
        }
    }

    #[rstest]
    #[tokio::test]
    async fn rollback_removes_inserted_rows(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut e = Env::new(format).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &trx, &t, 1, Some(b"one"), None).await.unwrap();
        trx.commit().await.unwrap();
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let big = vec![0x5a_u8; 40_000];
        for i in 2..200 {
            insert(
                &env,
                &trx,
                &t,
                i,
                Some(format!("{i}").as_bytes()),
                Some(if i % 50 == 0 { &big } else { b"x" }),
            )
            .await
            .unwrap();
        }
        trx.rollback(&mut env.undoer()).await.unwrap();
        let mut io = e.io.mtr().await.unwrap();
        validate(&mut io, &t).await;
        for i in &t.indexes {
            assert_eq!(scan(&mut io, i).await.len(), 1, "{}", i.dict.name);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn externally_stored_column(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        for comp in [false, true] {
            let mut e = Env::new(format).await;
            let t = Arc::new(e.t1(comp).await);
            let env = e.row_env(&[&t]);
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            let big: Vec<u8> =
                (0..60_000u32).map(|i| (i * 7 % 251) as u8).collect();
            insert(&env, &trx, &t, 3, Some(b"three"), Some(&big))
                .await
                .unwrap();
            trx.commit().await.unwrap();
            let mut io = e.io.mtr().await.unwrap();
            validate(&mut io, &t).await;
            let recs = scan(&mut io, t.clust()).await;
            assert_eq!(recs.len(), 1);
            let r = &recs[0];
            assert!(r.is_ext(4));
            let full = BtrExtern { io: &mut io, index: &t.clust().def }
                .ext_full(r.field(4).unwrap())
                .await
                .unwrap();
            assert_eq!(full, big);
            let sec = scan(&mut io, &t.indexes[2]).await;
            let sec = t.indexes[2].values(&sec[0]).unwrap();
            assert_eq!(sec.get(0).unwrap(), Some(&big[..10]));
        }
    }

    #[rstest]
    #[tokio::test]
    async fn generated_row_ids(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut e = Env::new(format).await;
        let mut d = DictTable::new("db/t2", SPACE, 1, 0);
        d.id = 22;
        d.add_col("a", DATA_INT as u32, 0, 4);
        let t = Arc::new(
            e.create_table(d, &[("GEN_CLUST_INDEX", DICT_CLUSTERED, &[])])
                .await,
        );
        let env = e.row_env(&[&t]);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for _ in 0..3 {
            let mut node = InsNode::new(t.clone());
            node.row.fields[0] = crate::row::row0types::data_field(
                node.row.fields[0].dtype.clone(),
                &5u32.to_be_bytes(),
            );
            row_insert_for_client(&env, &trx, &mut node).await.unwrap();
        }
        trx.commit().await.unwrap();
        let mut io = e.io.mtr().await.unwrap();
        let ids: Vec<_> = scan(&mut io, t.clust())
            .await
            .iter()
            .map(|r| r.field(0).unwrap().to_vec())
            .collect();
        assert_eq!(
            ids,
            [512u64, 513, 514].map(|i| i.to_be_bytes()[2..].to_vec())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn duplicate_check_waits_for_the_inserter(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut e = Env::new(format).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        for commit in [true, false] {
            let a =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            let k = if commit { 5 } else { 6 };
            insert(&env, &a, &t, k, None, None).await.unwrap();
            let b =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            let (env2, t2, b2) = (env.clone(), t.clone(), b.clone());
            let h = tokio::spawn(async move {
                insert(&env2, &b2, &t2, k, None, None).await
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!h.is_finished());
            if commit {
                a.commit().await.unwrap();
                assert_eq!(h.await.unwrap(), Err(DbErr::DuplicateKey));
            } else {
                a.rollback(&mut env.undoer()).await.unwrap();
                h.await.unwrap().unwrap();
            }
            b.commit().await.unwrap();
        }
        let mut io = e.io.mtr().await.unwrap();
        assert_eq!(
            keys(&mut io, t.clust()).await,
            [(be(5), false), (be(6), false)]
        );
    }

    /// A row was deleted and is inserted again. Its new index entry belongs
    /// to a transaction that hasn't committed.
    #[rstest]
    #[tokio::test]
    async fn duplicate_check_waits_for_a_row_that_comes_back(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
        #[values(b"old", b"new")] c2: &'static [u8],
        #[values(true, false)] commit: bool,
    ) {
        let mut e = Env::new(format).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let a = begin().await.unwrap();
        insert(&env, &a, &t, 1, Some(b"old"), None).await.unwrap();
        a.commit().await.unwrap();
        let a = begin().await.unwrap();
        delete_mark(&e, &a, &t, 1).await;
        a.commit().await.unwrap();

        let a = begin().await.unwrap();
        insert(&env, &a, &t, 1, Some(c2), None).await.unwrap();
        let b = begin().await.unwrap();
        let (env2, t2, b2) = (env.clone(), t.clone(), b.clone());
        let h = tokio::spawn(async move {
            insert(&env2, &b2, &t2, 2, Some(c2), None).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!h.is_finished());
        if commit {
            a.commit().await.unwrap();
            assert_eq!(h.await.unwrap(), Err(DbErr::DuplicateKey));
        } else {
            a.rollback(&mut env.undoer()).await.unwrap();
            h.await.unwrap().unwrap();
        }
        b.commit().await.unwrap();
    }

    /// Purge has not removed the index entry of a row that is gone. It doesn't
    /// belong to the transaction that inserts a row with the same key.
    #[rstest]
    #[tokio::test]
    async fn an_old_index_entry_is_not_of_a_new_row(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut e = Env::new(format).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let a = begin().await.unwrap();
        insert(&env, &a, &t, 1, Some(b"old"), None).await.unwrap();
        a.commit().await.unwrap();
        let a = begin().await.unwrap();
        delete_mark(&e, &a, &t, 1).await;
        a.commit().await.unwrap();
        // The rollback removes the row, because purge needs it no more.
        let a = begin().await.unwrap();
        insert(&env, &a, &t, 1, Some(b"new"), None).await.unwrap();
        e.sys.purge_view_open();
        a.rollback(&mut env.undoer()).await.unwrap();
        let mut io = e.io.mtr().await.unwrap();
        assert_eq!(keys(&mut io, t.clust()).await, []);
        assert_eq!(scan(&mut io, &t.indexes[1]).await.len(), 1);
        drop(io);

        // `b` has locked the old entry.
        let b = begin().await.unwrap();
        insert(&env, &b, &t, 2, Some(b"old"), None).await.unwrap();
        let c = begin().await.unwrap();
        let (env2, t2, c2) = (env.clone(), t.clone(), c.clone());
        let h = tokio::spawn(async move {
            insert(&env2, &c2, &t2, 1, Some(b"old"), None).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!h.is_finished());
        b.commit().await.unwrap();
        assert_eq!(h.await.unwrap(), Err(DbErr::DuplicateKey));
        c.commit().await.unwrap();
    }

    /// Delete-marks row `c1` of `t1` in the clustered and secondary
    /// indexes, as a delete does.
    async fn delete_mark(e: &Env, trx: &Arc<Trx>, t: &RowTable, c1: u32) {
        let mut io = e.io.mtr().await.unwrap();
        let io = &mut io;
        let st = e
            .lock_sys
            .lock_table(
                0,
                &crate::row::row0trx::trx_handle(trx),
                t.id(),
                crate::lock::lock0types::LockMode::IX,
            )
            .unwrap();
        assert!(matches!(st, crate::lock::lock0lock::LockStatus::Granted));
        let mut rt = RowTrx::new(trx, &e.sys, &e.lock_sys, t);
        let clust = t.clust();
        let r = crate::row::row0test::key1(t, 0, Some(&c1.to_be_bytes()));
        let mut pcur = BtrPcur::new(&clust.def);
        assert!(
            row_search_index_entry(
                io,
                &clust.def,
                &r,
                BTR_MODIFY_LEAF,
                &mut pcur
            )
            .await
            .unwrap()
        );
        let rec = pcur_user_rec(io, clust, &pcur).await.unwrap().unwrap();
        waiting(io, |io| {
            btr_cur_del_mark_set_clust_rec(
                io,
                0,
                &pcur.btr_cur,
                &clust.def,
                true,
                &mut Some(&mut rt as &mut dyn BtrTrx<_>),
            )
        })
        .await
        .unwrap();
        io.commit().await.unwrap();
        let (row, ext) = {
            let mut x = BtrExtern { io: &mut *io, index: &clust.def };
            crate::row::row0row::try_row_build(t, &rec, Some(&mut x)).unwrap()
        };
        for index in t.secondaries() {
            let entry =
                row_build_index_entry(&row, ext.as_ref(), index).unwrap();
            let mut pcur = BtrPcur::new(&index.def);
            assert!(
                row_search_index_entry(
                    io,
                    &index.def,
                    &entry,
                    BTR_MODIFY_LEAF,
                    &mut pcur
                )
                .await
                .unwrap()
            );
            let cur: &BtrCur = &pcur.btr_cur;
            btr_cur_del_mark_set_sec_rec(
                io,
                0,
                cur,
                &index.def,
                true,
                &mut Some(&mut rt as &mut dyn BtrTrx<_>),
            )
            .unwrap();
            io.commit().await.unwrap();
        }
        assert!(rt.wait.is_none());
    }

    #[rstest]
    #[tokio::test]
    async fn insert_over_delete_marked_record_and_rollback(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        for comp in [false, true] {
            let mut e = Env::new(format).await;
            let t = Arc::new(e.t1(comp).await);
            let env = e.row_env(&[&t]);
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            insert(&env, &trx, &t, 9, Some(b"nine"), Some(b"old"))
                .await
                .unwrap();
            trx.commit().await.unwrap();
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            delete_mark(&e, &trx, &t, 9).await;
            trx.commit().await.unwrap();
            {
                let mut io = e.io.mtr().await.unwrap();
                assert_eq!(keys(&mut io, t.clust()).await, [(be(9), true)]);
            }

            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            insert(&env, &trx, &t, 9, Some(b"nine"), Some(b"new"))
                .await
                .unwrap();
            {
                let mut io = e.io.mtr().await.unwrap();
                validate(&mut io, &t).await;
                let c = scan(&mut io, t.clust()).await;
                assert_eq!(c.len(), 1);
                assert!(!c[0].is_deleted());
                assert_eq!(c[0].field(4), Some(&b"new"[..]));
                assert_eq!(
                    keys(&mut io, &t.indexes[1]).await,
                    [(Some(b"nine".to_vec()), false)]
                );
                // The c3 entries differ: the old one stays delete-marked.
                assert_eq!(
                    keys(&mut io, &t.indexes[2]).await,
                    [
                        (Some(b"new".to_vec()), false),
                        (Some(b"old".to_vec()), true)
                    ]
                );
            }
            trx.rollback(&mut env.undoer()).await.unwrap();
            let mut io = e.io.mtr().await.unwrap();
            validate(&mut io, &t).await;
            let c = scan(&mut io, t.clust()).await;
            assert_eq!(c.len(), 1);
            assert!(c[0].is_deleted());
            assert_eq!(c[0].field(4), Some(&b"old"[..]));
            assert_eq!(
                keys(&mut io, &t.indexes[1]).await,
                [(Some(b"nine".to_vec()), true)]
            );
            // The entry of the rolled-back version is not needed by any
            // version and is removed.
            assert_eq!(
                keys(&mut io, &t.indexes[2]).await,
                [(Some(b"old".to_vec()), true)]
            );
        }
    }
}
