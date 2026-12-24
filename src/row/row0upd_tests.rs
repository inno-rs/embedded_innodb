//! Tests of updating and deleting rows, and of rolling them back, on
//! real B-trees.

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use pretty_assertions::assert_eq;

    use rstest::rstest;

    use crate::{
        innodb::innodb0types::DbErr,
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
        trx::trx0trx::Trx,
    };

    type Row = (u32, Option<Vec<u8>>, Option<Vec<u8>>);

    fn be(v: u32) -> Option<Vec<u8>> {
        Some(v.to_be_bytes().to_vec())
    }

    fn s(v: &[u8]) -> Option<Vec<u8>> {
        Some(v.to_vec())
    }

    /// The rows of `t1` that are not delete-marked, with BLOBs fetched.
    async fn rows(e: &Env, t: &RowTable) -> Vec<Row> {
        let mut io = e.io.mtr().await.unwrap();
        validate(&mut io, t).await;
        let recs = scan(&mut io, t.clust()).await;
        let mut out = Vec::new();
        for r in recs.iter().filter(|r| !r.is_deleted()) {
            let c1 =
                u32::from_be_bytes(r.field(0).unwrap().try_into().unwrap());
            let c3 = match r.field(4) {
                Some(d) if r.is_ext(4) => Some(
                    BtrExtern { io: &mut io, index: &t.clust().def }
                        .ext_full(d)
                        .await
                        .unwrap(),
                ),
                Some(d) => Some(d.to_vec()),
                None => None,
            };
            out.push((c1, r.field(3).map(<[u8]>::to_vec), c3));
        }
        out
    }

    /// Live secondary keys of index `i`.
    async fn live(e: &Env, t: &RowTable, i: usize) -> Vec<Option<Vec<u8>>> {
        let mut io = e.io.mtr().await.unwrap();
        keys(&mut io, &t.indexes[i])
            .await
            .into_iter()
            .filter(|(_, d)| !d)
            .map(|(k, _)| k)
            .collect()
    }

    async fn insert(env: &RowEnv, trx: &Arc<Trx>, t: &Arc<RowTable>, r: &Row) {
        let mut node = InsNode::new(t.clone());
        node.row = t1_row(t, r.0, r.1.as_deref(), r.2.as_deref());
        row_insert_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
    }

    /// `UPDATE t1 SET ... WHERE c1 = old.0` from row `old` to row `new`.
    async fn update(
        e: &Env,
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        old: &Row,
        new: &Row,
    ) -> Result<(), DbErr> {
        let mut node = UpdNode::new(t.clone());
        {
            let mut io = e.io.mtr().await.unwrap();
            assert!(
                node.position_on_ref(
                    &mut io,
                    &key1(t, 0, Some(&old.0.to_be_bytes()))
                )
                .await
                .unwrap()
            );
        }
        let o = t1_row(t, old.0, old.1.as_deref(), old.2.as_deref());
        let n = t1_row(t, new.0, new.1.as_deref(), new.2.as_deref());
        node.update = row_upd_calc_diff(t, &o, &n);
        let r = row_update_for_client(env, trx, &mut node).await;
        trx.mark_sql_stat_end();
        r
    }

    async fn delete(
        e: &Env,
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        locked: bool,
    ) -> Result<(), DbErr> {
        let mut node = UpdNode::new(t.clone());
        {
            let mut io = e.io.mtr().await.unwrap();
            assert!(
                node.position_on_ref(
                    &mut io,
                    &key1(t, 0, Some(&c1.to_be_bytes()))
                )
                .await
                .unwrap()
            );
        }
        node.is_delete = true;
        node.has_clust_rec_x_lock = locked;
        let r = row_update_for_client(env, trx, &mut node).await;
        trx.mark_sql_stat_end();
        r
    }

    async fn setup(
        comp: bool,
        format: KeyFormat,
    ) -> (Env, Arc<RowTable>, RowEnv, Vec<Row>) {
        let mut e = Env::new(format).await;
        let t = Arc::new(e.t1(comp).await);
        let env = e.row_env(&[&t]);
        let rows = (1..=40u32)
            .map(|i| {
                (
                    i * 10,
                    s(format!("c2-{i:03}").as_bytes()),
                    s(format!("c3-{i:03}").as_bytes()),
                )
            })
            .collect();
        (e, t, env, rows)
    }

    async fn load(e: &Env, env: &RowEnv, t: &Arc<RowTable>, rows: &[Row]) {
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        for r in rows {
            insert(env, &trx, t, r).await;
        }
        trx.commit().await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn updates_and_rollback(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        for comp in [false, true] {
            let (e, t, env, base) = setup(comp, format).await;
            load(&e, &env, &t, &base).await;
            let trx =
                e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
            let mut want = base.clone();

            // A non-key column that is a secondary prefix key.
            let new = (50, want[4].1.clone(), s(b"changed"));
            update(&e, &env, &trx, &t, &want[4], &new).await.unwrap();
            want[4] = new;
            // A unique secondary key.
            let new = (60, s(b"zzz"), want[5].2.clone());
            update(&e, &env, &trx, &t, &want[5], &new).await.unwrap();
            want[5] = new;
            // A duplicate of another row's unique key: the statement is
            // rolled back, the transaction goes on.
            let dup = (70, s(b"c2-001"), want[6].2.clone());
            assert_eq!(
                update(&e, &env, &trx, &t, &want[6], &dup).await,
                Err(DbErr::DuplicateKey)
            );
            // The primary key: delete-mark and insert.
            let new = (1000, want[7].1.clone(), want[7].2.clone());
            update(&e, &env, &trx, &t, &want[7], &new).await.unwrap();
            want.remove(7);
            want.push(new);
            // Grow a column to an externally stored one, then move the row.
            let big: Vec<u8> =
                (0..50_000u32).map(|i| (i % 253) as u8).collect();
            assert_eq!(want[7].0, 90);
            let new = (90, want[7].1.clone(), Some(big.clone()));
            update(&e, &env, &trx, &t, &want[7], &new).await.unwrap();
            let moved = (5, new.1.clone(), Some(big.clone()));
            update(&e, &env, &trx, &t, &new, &moved).await.unwrap();
            want.remove(7);
            want.insert(0, moved);
            // A delete.
            delete(&e, &env, &trx, &t, 400, true).await.unwrap();
            want.retain(|r| r.0 != 400);

            assert_eq!(rows(&e, &t).await, want);
            let mut c2: Vec<_> = want.iter().map(|r| r.1.clone()).collect();
            c2.sort();
            assert_eq!(live(&e, &t, 1).await, c2);
            let mut c3: Vec<_> = want
                .iter()
                .map(|r| r.2.as_ref().map(|v| v[..v.len().min(10)].to_vec()))
                .collect();
            c3.sort();
            assert_eq!(live(&e, &t, 2).await, c3);

            trx.rollback(&mut env.undoer()).await.unwrap();
            assert_eq!(rows(&e, &t).await, base);
            let c2: Vec<_> = base.iter().map(|r| r.1.clone()).collect();
            assert_eq!(live(&e, &t, 1).await, c2);
            let c3: Vec<_> = base.iter().map(|r| r.2.clone()).collect();
            assert_eq!(live(&e, &t, 2).await, c3);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn delete_marks_all_entries(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env, base) = setup(true, format).await;
        load(&e, &env, &t, &base[..3]).await;
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        delete(&e, &env, &trx, &t, 20, true).await.unwrap();
        trx.commit().await.unwrap();
        let mut io = e.io.mtr().await.unwrap();
        assert_eq!(
            keys(&mut io, t.clust()).await,
            [(be(10), false), (be(20), true), (be(30), false)]
        );
        for i in 1..3 {
            let k = keys(&mut io, &t.indexes[i]).await;
            assert_eq!(
                k.iter().map(|(_, d)| *d).collect::<Vec<_>>(),
                [false, true, false]
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn delete_waits_for_the_updater(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let (e, t, env, base) = setup(true, format).await;
        load(&e, &env, &t, &base[..3]).await;
        let a = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let new = (20, base[1].1.clone(), s(b"by a"));
        update(&e, &env, &a, &t, &base[1], &new).await.unwrap();
        let b = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let (e2, env2, t2, b2) =
            (Arc::new(e), env.clone(), t.clone(), b.clone());
        let e3 = e2.clone();
        let h = tokio::spawn(async move {
            delete(&e3, &env2, &b2, &t2, 20, false).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!h.is_finished());
        a.commit().await.unwrap();
        h.await.unwrap().unwrap();
        b.commit().await.unwrap();
        assert_eq!(
            rows(&e2, &t).await.iter().map(|r| r.0).collect::<Vec<_>>(),
            [10, 30]
        );
    }
}
