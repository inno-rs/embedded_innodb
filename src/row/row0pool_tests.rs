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

    use crate::{
        buf::pool::PoolImpl,
        lock::lock0trx::IsolationLevel,
        mtr::mtr0mtr::redo_verified_pages,
        row::{
            row0env::RowEnv,
            row0ext::{BtrExtern, ExternRead},
            row0ins::{InsNode, row_insert_for_client},
            row0test::{Env, key1, t1_row},
            row0types::RowTable,
            row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
        },
        trx::{trx0purge::TrxPurge, trx0trx::Trx},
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

    async fn workload(imp: PoolImpl) {
        let verified = redo_verified_pages();
        let mut e = Env::new_pool(imp).await;
        let t = Arc::new(e.t1(true).await);
        let env = e.row_env(&[&t]);
        let purge = TrxPurge::new(&e.sys);
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ imp as u64);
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

    #[tokio::test]
    async fn row_workload_on_the_hash_pool() {
        workload(PoolImpl::Hash).await;
    }

    #[tokio::test]
    async fn row_workload_on_the_vm_pool() {
        workload(PoolImpl::VmCache).await;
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
        let e = Env::new_pool(imp).await;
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
        crate::fsp::fsp0fsp::fsp_validate(&mut m, SPACE).await.unwrap();
        crate::fsp::fsp0fsp::fsp_validate(&mut m, 0).await.unwrap();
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
}
