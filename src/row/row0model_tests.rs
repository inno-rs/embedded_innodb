//! A randomized check of the row layer against a map model: inserts,
//! updates (including key changes and BLOBs), deletes, duplicate keys,
//! commits, rollbacks and purge, verified by scans through every index.

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use pretty_assertions::assert_eq;

    use rstest::rstest;

    use crate::{
        innodb::innodb0types::DbErr,
        lock::lock0trx::IsolationLevel,
        row::{
            row0env::RowEnv,
            row0ins::{InsNode, row_insert_for_client},
            row0sel::{
                CurOp, MatchMode, Prebuilt, SrchMode, row_search_for_client,
            },
            row0test::{Env, key1, keys, t1_row, validate},
            row0types::{RowTable, tuple_of},
            row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
        },
        srv::KeyFormat,
        trx::{trx0purge::TrxPurge, trx0trx::Trx},
    };

    /// `c1 -> (c2, c3)`.
    type Model = BTreeMap<u32, (Option<Vec<u8>>, Vec<u8>)>;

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

    fn gen_c2(rng: &mut Rng) -> Option<Vec<u8>> {
        (rng.below(8) != 0)
            .then(|| format!("c2-{:03}", rng.below(300)).into_bytes())
    }

    fn gen_c3(rng: &mut Rng) -> Vec<u8> {
        if rng.below(12) == 0 {
            let b = rng.below(250) as u8;
            vec![b; 9_000 + rng.below(20_000) as usize]
        } else {
            format!("c3-{}", rng.below(1000)).into_bytes()
        }
    }

    fn c2_taken(m: &Model, c2: &Option<Vec<u8>>, except: Option<u32>) -> bool {
        c2.is_some() && m.iter().any(|(k, v)| Some(*k) != except && v.0 == *c2)
    }

    async fn scan(
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        index: usize,
    ) -> Model {
        let mut pb = Prebuilt::new(t.clone(), index);
        pb.need_to_access_clustered = true;
        pb.search_tuple = tuple_of(Vec::new()).into();
        let mut out = Model::new();
        let mut r = row_search_for_client(
            env,
            trx,
            &mut pb,
            SrchMode::G,
            MatchMode::Default,
            CurOp::MoveTo,
        )
        .await;
        while r.is_ok() {
            let rec = pb.current().unwrap();
            let c1 =
                u32::from_be_bytes(rec.field(0).unwrap().try_into().unwrap());
            let c3 = rec.field(4).unwrap();
            let c3 = if rec.is_ext(4) {
                let mut io = env.io.mtr().await.unwrap();
                crate::row::row0ext::ExternRead::ext_full(
                    &mut crate::row::row0ext::BtrExtern {
                        io: &mut io,
                        index: &t.clust().def,
                    },
                    c3,
                )
                .await
                .unwrap()
            } else {
                c3.to_vec()
            };
            assert!(
                out.insert(c1, (rec.field(3).map(<[u8]>::to_vec), c3))
                    .is_none()
            );
            pb.row_cache.next();
            r = row_search_for_client(
                env,
                trx,
                &mut pb,
                SrchMode::G,
                MatchMode::Default,
                CurOp::Next,
            )
            .await;
        }
        assert_eq!(r, Err(DbErr::EndOfIndex));
        out
    }

    #[rstest]
    #[tokio::test]
    async fn random_operations_match_the_model(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        for (seed, comp) in
            [(0x9e37_79b9_7f4a_7c15u64, true), (0x2545_f491_4f6c_dd1d, false)]
        {
            let mut rng = Rng(seed);
            let mut e = Env::new(format).await;
            let t = Arc::new(e.t1(comp).await);
            let env = e.row_env(&[&t]);
            let purge = TrxPurge::new(&e.sys);
            let mut committed = Model::new();
            for round in 0..40 {
                let trx = e
                    .sys
                    .trx_begin(IsolationLevel::RepeatableRead)
                    .await
                    .unwrap();
                let mut m = committed.clone();
                for _ in 0..25 {
                    let op = rng.below(10);
                    if op < 5 || m.is_empty() {
                        let c1 = rng.below(400) as u32;
                        let (c2, c3) = (gen_c2(&mut rng), gen_c3(&mut rng));
                        let want = if m.contains_key(&c1)
                            || c2_taken(&m, &c2, None)
                        {
                            Err(DbErr::DuplicateKey)
                        } else {
                            Ok(())
                        };
                        let mut node = InsNode::new(t.clone());
                        node.row = t1_row(&t, c1, c2.as_deref(), Some(&c3));
                        let got =
                            row_insert_for_client(&env, &trx, &mut node).await;
                        assert_eq!(got, want, "insert {c1}");
                        if got.is_ok() {
                            m.insert(c1, (c2, c3));
                        }
                    } else {
                        let k = *m
                            .keys()
                            .nth(rng.below(m.len() as u64) as usize)
                            .unwrap();
                        let old = m[&k].clone();
                        let mut node = UpdNode::new(t.clone());
                        {
                            let mut io = e.io.mtr().await.unwrap();
                            assert!(
                                node.position_on_ref(
                                    &mut io,
                                    &key1(&t, 0, Some(&k.to_be_bytes()))
                                )
                                .await
                                .unwrap()
                            );
                        }
                        if op < 7 {
                            node.is_delete = true;
                            row_update_for_client(&env, &trx, &mut node)
                                .await
                                .unwrap();
                            m.remove(&k);
                        } else {
                            let c1 = if rng.below(4) == 0 {
                                rng.below(400) as u32
                            } else {
                                k
                            };
                            let c2 = if rng.below(2) == 0 {
                                gen_c2(&mut rng)
                            } else {
                                old.0.clone()
                            };
                            let c3 = if rng.below(2) == 0 {
                                gen_c3(&mut rng)
                            } else {
                                old.1.clone()
                            };
                            node.update = row_upd_calc_diff(
                                &t,
                                &t1_row(&t, k, old.0.as_deref(), Some(&old.1)),
                                &t1_row(&t, c1, c2.as_deref(), Some(&c3)),
                            );
                            let want = if (c1 != k && m.contains_key(&c1))
                                || c2_taken(&m, &c2, Some(k))
                            {
                                Err(DbErr::DuplicateKey)
                            } else {
                                Ok(())
                            };
                            let got =
                                row_update_for_client(&env, &trx, &mut node)
                                    .await;
                            assert_eq!(got, want, "update {k} -> {c1}");
                            if got.is_ok() {
                                m.remove(&k);
                                m.insert(c1, (c2, c3));
                            }
                        }
                    }
                    trx.mark_sql_stat_end();
                }
                assert_eq!(scan(&env, &trx, &t, 0).await, m, "round {round}");
                assert_eq!(scan(&env, &trx, &t, 1).await, m, "round {round}");
                assert_eq!(scan(&env, &trx, &t, 2).await, m, "round {round}");
                if rng.below(3) == 0 {
                    trx.rollback(&mut env.undoer()).await.unwrap();
                } else {
                    trx.commit().await.unwrap();
                    committed = m;
                }
                if round % 5 == 4 {
                    purge.run_until_idle(&mut env.purger()).await.unwrap();
                    // Nothing is delete-marked once purge has caught up.
                    let mut io = e.io.mtr().await.unwrap();
                    validate(&mut io, &t).await;
                    for i in &t.indexes {
                        let k = keys(&mut io, i).await;
                        assert_eq!(
                            k.len(),
                            committed.len(),
                            "round {round} {}",
                            i.dict.name
                        );
                        assert!(k.iter().all(|(_, d)| !d));
                    }
                }
                let r = e
                    .sys
                    .trx_begin(IsolationLevel::RepeatableRead)
                    .await
                    .unwrap();
                assert_eq!(scan(&env, &r, &t, 0).await, committed);
                r.commit().await.unwrap();
            }
            assert!(committed.len() > 50, "{}", committed.len());
            assert!(committed.values().any(|v| v.1.len() > 9_000));
        }
    }
}
