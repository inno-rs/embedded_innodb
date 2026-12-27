//! Tests of purge on real B-trees.

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use std::sync::Arc;

    use pretty_assertions::assert_eq;

    use crate::mtr::mtr0env::EnvMtr;
    use rstest::rstest;

    use crate::{
        lock::lock0trx::IsolationLevel,
        row::{
            row0env::RowEnv,
            row0ext::{BtrExtern, ExternRead},
            row0ins::{InsNode, row_insert_for_client},
            row0test::{Env, key1, keys, scan, t1_row, validate},
            row0types::RowTable,
            row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
        },
        srv::KeyFormat,
        tests::test0pool::pool_from_env,
        trx::{trx0purge::TrxPurge, trx0trx::Trx},
    };

    fn be(v: u32) -> Option<Vec<u8>> {
        Some(v.to_be_bytes().to_vec())
    }

    async fn insert(
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        c2: &[u8],
        c3: &[u8],
    ) {
        let mut node = InsNode::new(t.clone());
        node.row = t1_row(t, c1, Some(c2), Some(c3));
        row_insert_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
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
        node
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

    async fn update(
        e: &Env,
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        old: (u32, &[u8], &[u8]),
        new: (u32, &[u8], &[u8]),
    ) {
        let mut node = node_on(e, t, old.0).await;
        node.update = row_upd_calc_diff(
            t,
            &t1_row(t, old.0, Some(old.1), Some(old.2)),
            &t1_row(t, new.0, Some(new.1), Some(new.2)),
        );
        row_update_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
    }

    async fn setup(
        n: u32,
        format: KeyFormat,
    ) -> (Env, Arc<RowTable>, RowEnv, TrxPurge) {
        setup_in(Env::new(format).await, n).await
    }

    async fn setup_in(
        mut e: Env,
        n: u32,
    ) -> (Env, Arc<RowTable>, RowEnv, TrxPurge) {
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let purge = TrxPurge::new(&e.sys);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for i in 1..=n {
            insert(
                &env,
                &trx,
                &t,
                i,
                format!("k{i:04}").as_bytes(),
                format!("v{i:04}").as_bytes(),
            )
            .await;
        }
        trx.commit().await.unwrap();
        (e, t, env, purge)
    }

    async fn counts(e: &Env, t: &RowTable) -> Vec<(usize, usize)> {
        let mut io = e.io.mtr().await.unwrap();
        validate(&mut io, t).await;
        let mut out = Vec::new();
        for i in &t.indexes {
            let k = keys(&mut io, i).await;
            out.push((k.len(), k.iter().filter(|(_, d)| *d).count()));
        }
        out
    }

    #[rstest]
    #[tokio::test]
    async fn purge_removes_deleted_rows_once_no_view_needs_them(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env, purge) = setup(200, format).await;
        // An old reader keeps the deleted rows alive.
        let reader =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        reader.assign_read_view().unwrap();

        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for i in (2..=200).step_by(2) {
            delete(&e, &env, &trx, &t, i).await;
        }
        trx.commit().await.unwrap();
        assert_eq!(counts(&e, &t).await, [(200, 100); 3]);

        purge.run_until_idle(&mut env.purger()).await.unwrap();
        assert_eq!(counts(&e, &t).await, [(200, 100); 3]);

        reader.commit().await.unwrap();
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        assert_eq!(counts(&e, &t).await, [(100, 0); 3]);
        let mut io = e.io.mtr().await.unwrap();
        assert_eq!(
            keys(&mut io, t.clust()).await[..2],
            [(be(1), false), (be(3), false)]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn purge_removes_old_secondary_entries_of_updates(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env, purge) = setup(20, format).await;
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        // c2 and c3 change: the old entries are delete-marked.
        update(&e, &env, &trx, &t, (5, b"k0005", b"v0005"), (5, b"x5", b"w5"))
            .await;
        // Changed and changed back: the entry must stay.
        update(
            &e,
            &env,
            &trx,
            &t,
            (6, b"k0006", b"v0006"),
            (6, b"y6", b"v0006"),
        )
        .await;
        update(
            &e,
            &env,
            &trx,
            &t,
            (6, b"y6", b"v0006"),
            (6, b"k0006", b"v0006"),
        )
        .await;
        trx.commit().await.unwrap();
        assert_eq!(counts(&e, &t).await, [(20, 0), (22, 2), (21, 1)]);
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        assert_eq!(counts(&e, &t).await, [(20, 0), (20, 0), (20, 0)]);
        let mut io = e.io.mtr().await.unwrap();
        let c2: Vec<_> = keys(&mut io, &t.indexes[1])
            .await
            .into_iter()
            .map(|(k, _)| k.unwrap())
            .collect();
        assert!(
            c2.contains(&b"x5".to_vec()) && c2.contains(&b"k0006".to_vec())
        );
        assert!(
            !c2.contains(&b"k0005".to_vec()) && !c2.contains(&b"y6".to_vec())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn purge_keeps_a_row_inserted_again(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env, purge) = setup(10, format).await;
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        delete(&e, &env, &trx, &t, 4).await;
        trx.commit().await.unwrap();
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &trx, &t, 4, b"k0004", b"v0004").await;
        trx.commit().await.unwrap();
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        assert_eq!(counts(&e, &t).await, [(10, 0); 3]);
    }

    #[rstest]
    #[tokio::test]
    async fn purge_frees_replaced_blobs(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env, purge) = setup(3, format).await;
        let big1 = vec![1u8; 30_000];
        let big2 = vec![2u8; 30_000];
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        update(
            &e,
            &env,
            &trx,
            &t,
            (2, b"k0002", b"v0002"),
            (2, b"k0002", &big1),
        )
        .await;
        trx.commit().await.unwrap();
        let clust = t.clust().def.clone();
        let used = async |io: &mut EnvMtr<'_>| {
            let n = crate::btr::btr0btr::btr_get_size(io, &clust, true)
                .await
                .unwrap();
            io.commit().await.unwrap();
            n
        };
        let used_before = {
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            update(
                &e,
                &env,
                &trx,
                &t,
                (2, b"k0002", &big1),
                (2, b"k0002", &big2),
            )
            .await;
            trx.commit().await.unwrap();
            let mut io = e.io.mtr().await.unwrap();
            used(&mut io).await
        };
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        let mut io = e.io.mtr().await.unwrap();
        validate(&mut io, &t).await;
        let recs = scan(&mut io, t.clust()).await;
        let r = &recs[1];
        assert!(r.is_ext(4));
        let got = BtrExtern { io: &mut io, index: &t.clust().def }
            .ext_full(r.field(4).unwrap())
            .await
            .unwrap();
        assert_eq!(got, big2);
        // The two pages of the first BLOB are freed.
        assert_eq!(used(&mut io).await, used_before - 2);
    }

    /// Purges every record twice, as a purge repeated after a crash does
    /// (an undo log stays in the history until it is truncated).
    struct Twice(crate::row::row0purge::RowPurger);

    impl crate::trx::trx0purge::RowPurge for Twice {
        async fn purge(
            &mut self,
            rec: &crate::trx::trx0purge::PurgeRec,
            view: &crate::read::read0read::ReadView,
        ) -> Result<(), crate::innodb::innodb0types::DbErr> {
            self.0.purge(rec, view).await?;
            self.0.purge(rec, view).await
        }
    }

    /// `row_purge_upd_exist_or_extern` advances the BLOB reference in the
    /// undo record as it frees the pages (`MLOG_4BYTES`), so purging the
    /// record again frees nothing twice.
    async fn purge_of_a_replaced_blob_is_idempotent(e: Env) {
        let (e, t, env, purge) = setup_in(e, 3).await;
        let big1 = vec![1u8; 40_000];
        let big2 = vec![2u8; 40_000];
        for (old, new) in [(&b"v0002"[..], &big1[..]), (&big1, &big2)] {
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            update(&e, &env, &trx, &t, (2, b"k0002", old), (2, b"k0002", new))
                .await;
            trx.commit().await.unwrap();
        }
        purge.run_until_idle(&mut Twice(env.purger())).await.unwrap();
        e.validate(&t).await;
        let mut io = e.io.mtr().await.unwrap();
        let recs = scan(&mut io, t.clust()).await;
        let got = BtrExtern { io: &mut io, index: &t.clust().def }
            .ext_full(recs[1].field(4).unwrap())
            .await
            .unwrap();
        assert_eq!(got, big2);
        io.commit().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn purge_of_a_replaced_blob_is_idempotent_in_memory(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        purge_of_a_replaced_blob_is_idempotent(Env::new(format).await).await;
    }

    #[rstest]
    #[tokio::test]
    async fn purge_of_a_replaced_blob_is_idempotent_on_the_pool(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        purge_of_a_replaced_blob_is_idempotent(
            Env::new_pool(pool_from_env(), format).await,
        )
        .await;
    }
}
