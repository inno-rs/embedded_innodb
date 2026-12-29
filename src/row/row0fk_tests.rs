//! Foreign key constraints in the row layer (`row_ins_check_foreign_constraint`
//! and the `ON DELETE` / `ON UPDATE` actions), on real B-trees with the
//! tables and constraints in a dictionary cache.

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use pretty_assertions::assert_eq;

    use rstest::rstest;

    use crate::{
        btr::{btr0btr::btr_create, btr0io::PageLatch},
        buf::pool::PoolImpl,
        data::data0types::{
            DATA_INT, DATA_NOT_NULL, DATA_UNSIGNED, DATA_VARCHAR, DTuple,
        },
        dict::{
            dict0dict::DictSys,
            dict0mem::{
                DICT_CLUSTERED, DICT_FOREIGN_ON_DELETE_CASCADE,
                DICT_FOREIGN_ON_DELETE_NO_ACTION,
                DICT_FOREIGN_ON_DELETE_SET_NULL,
                DICT_FOREIGN_ON_UPDATE_CASCADE,
                DICT_FOREIGN_ON_UPDATE_SET_NULL, DICT_TF_COMPACT, DICT_UNIQUE,
                DictForeign, DictIndex, DictTable,
            },
        },
        fut::fut0fut::{FilePages, waiting},
        innodb::innodb0types::DbErr,
        lock::lock0trx::IsolationLevel,
        row::{
            row0env::{RowDict, RowEnv},
            row0ins::{InsNode, row_insert_for_client},
            row0row::row_build_row_ref_from_row,
            row0test::{Env, IndexSpec, SPACE, scan, validate},
            row0types::{
                RowTable, col_dtype, data_field, null_field, tuple_of,
            },
            row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
        },
        srv::{KeyFormat, PageSplit},
        tests::{
            test0pool::pool_from_env,
            test0rules::{Plant, finds},
            test0stop::Stops,
        },
        trx::trx0trx::Trx,
    };

    /// A row: the user columns, all `INT UNSIGNED` (`None` is NULL).
    type Row = Vec<Option<u32>>;

    const NN: usize = DATA_NOT_NULL | DATA_UNSIGNED;
    const NULLABLE: usize = DATA_UNSIGNED;

    struct Fx {
        e: Env,
        dict: Arc<DictSys>,
        env: RowEnv,
        next_id: u64,
    }

    impl Fx {
        async fn new(pool: Option<PoolImpl>, format: KeyFormat) -> Fx {
            let e = match pool {
                Some(imp) => Env::new_pool(imp, format).await,
                None => Env::new(format).await,
            };
            let dict = Arc::new(DictSys::new());
            let mut env =
                RowEnv::new(e.io.clone(), e.sys.clone(), e.row_ids.clone())
                    .with_dict(RowDict::new(dict.clone()));
            env.page_split = PageSplit::from_env();
            Fx { e, dict, env, next_id: 100 }
        }

        /// Creates table `name` with `INT UNSIGNED` columns `(name,
        /// prtype)` and `indexes`, in the dictionary cache.
        async fn table(
            &mut self,
            name: &str,
            cols: &[(&str, usize)],
            indexes: &[IndexSpec<'_>],
        ) -> Arc<RowTable> {
            let mut t =
                DictTable::new(name, SPACE, cols.len(), DICT_TF_COMPACT);
            for (c, prtype) in cols {
                t.add_col(*c, DATA_INT as u32, *prtype as u32, 4);
            }
            self.create(name, t, indexes).await
        }

        /// Creates `t`, named `name`, with `indexes`.
        async fn create(
            &mut self,
            name: &str,
            mut t: DictTable,
            indexes: &[IndexSpec<'_>],
        ) -> Arc<RowTable> {
            self.next_id += 1;
            t.id = self.next_id;
            let t = self.dict.table_add_to_cache(t).unwrap();
            for (iname, type_, fields) in indexes {
                let type_ = self.e.index_type(&t, *type_);
                let mut p = DictIndex::new_proto(
                    name,
                    *iname,
                    SPACE,
                    type_,
                    fields.len(),
                );
                for (f, pre) in fields.iter() {
                    p.add_field(*f, *pre);
                }
                self.next_id += 1;
                p.id = self.next_id;
                let mut io = self.e.io.mtr().await.unwrap();
                let root = waiting(&mut io, |io| {
                    btr_create(io, type_, SPACE, p.id, true)
                })
                .await
                .unwrap()
                .unwrap();
                io.commit().await.unwrap();
                self.dict.index_add_to_cache(t.id, p, root, false).unwrap();
            }
            self.rt(name)
        }

        /// The row descriptors of the current dictionary table `name`.
        fn rt(&self, name: &str) -> Arc<RowTable> {
            let t =
                self.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
            self.env.row_table(&t)
        }

        /// Adds constraint `id`: `child(cols)` references `parent(rcols)`.
        fn fk(
            &self,
            id: &str,
            child: &str,
            cols: &[&str],
            parent: &str,
            rcols: &[&str],
            type_: u32,
        ) {
            self.dict
                .foreign_add_to_cache(
                    DictForeign {
                        id: id.into(),
                        n_fields: cols.len(),
                        type_,
                        foreign_table_name: child.into(),
                        foreign_col_names: cols
                            .iter()
                            .map(|&c| c.into())
                            .collect(),
                        referenced_table_name: parent.into(),
                        referenced_col_names: rcols
                            .iter()
                            .map(|&c| c.into())
                            .collect(),
                        foreign_index: None,
                        referenced_index: None,
                    },
                    true,
                )
                .unwrap();
        }

        async fn begin(&self) -> Arc<Trx> {
            self.e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap()
        }

        /// The live rows of `table`, by the first column.
        async fn rows(&self, table: &str) -> Vec<Row> {
            let t = self.rt(table);
            let mut io = self.e.io.mtr().await.unwrap();
            validate(&mut io, &t).await;
            let clust = t.clust();
            let mut out = Vec::new();
            for r in
                scan(&mut io, clust).await.iter().filter(|r| !r.is_deleted())
            {
                out.push(
                    (0..t.n_user_cols())
                        .map(|c| {
                            r.field(t.clust_pos(c).unwrap()).map(|d| {
                                u32::from_be_bytes(d.try_into().unwrap())
                            })
                        })
                        .collect(),
                );
            }
            out
        }

        async fn insert(
            &self,
            trx: &Arc<Trx>,
            table: &str,
            r: &[Option<u32>],
        ) -> Result<(), DbErr> {
            let t = self.rt(table);
            let mut node = InsNode::new(t.clone());
            node.row = row(&t, r);
            let res = row_insert_for_client(&self.env, trx, &mut node).await;
            trx.mark_sql_stat_end();
            res
        }

        /// A node on the row of `table` whose first column is `k`.
        async fn node_on(&self, table: &str, k: u32) -> UpdNode {
            let t = self.rt(table);
            let mut node = UpdNode::new(t.clone());
            let mut io = self.e.io.mtr().await.unwrap();
            let ty = col_dtype(&t.dict.cols[0]);
            let key = tuple_of(vec![data_field(ty, &k.to_be_bytes())]);
            assert!(node.position_on_ref(&mut io, &key).await.unwrap());
            node
        }

        async fn delete(
            &self,
            trx: &Arc<Trx>,
            table: &str,
            k: u32,
        ) -> Result<(), DbErr> {
            let mut node = self.node_on(table, k).await;
            node.is_delete = true;
            let r = row_update_for_client(&self.env, trx, &mut node).await;
            trx.mark_sql_stat_end();
            r
        }

        /// Updates row `old` (found by its first column) to `new`.
        async fn update(
            &self,
            trx: &Arc<Trx>,
            table: &str,
            old: &[Option<u32>],
            new: &[Option<u32>],
        ) -> Result<(), DbErr> {
            let t = self.rt(table);
            let mut node = self.node_on(table, old[0].unwrap()).await;
            node.update = row_upd_calc_diff(&t, &row(&t, old), &row(&t, new));
            let r = row_update_for_client(&self.env, trx, &mut node).await;
            trx.mark_sql_stat_end();
            r
        }

        /// No foreign key check is running on any table.
        fn no_checks_running(&self) {
            for t in self.dict.tables_lru() {
                assert_eq!(t.shared.n_foreign_key_checks_running(), 0);
            }
        }
    }

    fn row(
        t: &RowTable,
        vals: &[Option<u32>],
    ) -> crate::data::data0types::DTuple {
        let mut r = t.row_template();
        for (i, v) in vals.iter().enumerate() {
            let ty = col_dtype(&t.dict.cols[i]);
            r.fields[i] = match v {
                Some(v) => data_field(ty, &v.to_be_bytes()),
                None => null_field(ty),
            };
        }
        r
    }

    /// `p(a NOT NULL, r)` with `PRIMARY(a)`, `kr(r)`; `c(id NOT NULL, pa)`
    /// with `PRIMARY(id)`, `k(pa)` and constraint `db/fk`: `c(pa)`
    /// references `p(a)` with `type_`.
    async fn parent_child(
        pool: Option<PoolImpl>,
        type_: u32,
        format: KeyFormat,
    ) -> Fx {
        let mut fx = Fx::new(pool, format).await;
        fx.table(
            "db/p",
            &[("a", NN), ("r", NULLABLE)],
            &[
                ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("a", 0)]),
                ("kr", 0, &[("r", 0)]),
            ],
        )
        .await;
        fx.table(
            "db/c",
            &[("id", NN), ("pa", NULLABLE)],
            &[
                ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("id", 0)]),
                ("k", 0, &[("pa", 0)]),
            ],
        )
        .await;
        fx.fk("db/fk", "db/c", &["pa"], "db/p", &["a"], type_);
        let trx = fx.begin().await;
        for a in [1, 2, 3] {
            fx.insert(&trx, "db/p", &[Some(a), Some(a * 10)]).await.unwrap();
        }
        trx.commit().await.unwrap();
        fx
    }

    /// The scenario of the C cross-check (`harness/tests/c_oracle_fk.rs`)
    /// on one constraint type: inserts and deletes with RESTRICT.
    #[rstest]
    #[tokio::test]
    async fn insert_needs_parent_and_restrict_blocks_delete(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        for pool in [None, Some(pool_from_env())] {
            let fx = parent_child(pool, 0, format).await;
            let trx = fx.begin().await;
            fx.insert(&trx, "db/c", &[Some(10), Some(1)]).await.unwrap();
            assert_eq!(
                fx.insert(&trx, "db/c", &[Some(11), Some(9)]).await,
                Err(DbErr::NoReferencedRow)
            );
            // A NULL in the key is not checked.
            fx.insert(&trx, "db/c", &[Some(12), None]).await.unwrap();
            assert_eq!(
                fx.delete(&trx, "db/p", 1).await,
                Err(DbErr::RowIsReferenced)
            );
            // A parent row nobody references.
            fx.delete(&trx, "db/p", 2).await.unwrap();
            // An update of a column that is not referenced.
            fx.update(
                &trx,
                "db/p",
                &[Some(1), Some(10)],
                &[Some(1), Some(11)],
            )
            .await
            .unwrap();
            // An update of the referenced column.
            assert_eq!(
                fx.update(
                    &trx,
                    "db/p",
                    &[Some(1), Some(11)],
                    &[Some(5), Some(11)]
                )
                .await,
                Err(DbErr::RowIsReferenced)
            );
            // The child key may move to another parent, not to none.
            fx.update(
                &trx,
                "db/c",
                &[Some(10), Some(1)],
                &[Some(10), Some(3)],
            )
            .await
            .unwrap();
            assert_eq!(
                fx.update(
                    &trx,
                    "db/c",
                    &[Some(10), Some(3)],
                    &[Some(10), Some(4)]
                )
                .await,
                Err(DbErr::NoReferencedRow)
            );
            trx.commit().await.unwrap();
            assert_eq!(
                fx.rows("db/p").await,
                [vec![Some(1), Some(11)], vec![Some(3), Some(30)]]
            );
            assert_eq!(
                fx.rows("db/c").await,
                [vec![Some(10), Some(3)], vec![Some(12), None]]
            );
            fx.no_checks_running();
        }
    }

    #[rstest]
    #[tokio::test]
    async fn no_action_is_restrict(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let fx =
            parent_child(None, DICT_FOREIGN_ON_DELETE_NO_ACTION, format).await;
        let trx = fx.begin().await;
        fx.insert(&trx, "db/c", &[Some(10), Some(1)]).await.unwrap();
        assert_eq!(
            fx.delete(&trx, "db/p", 1).await,
            Err(DbErr::RowIsReferenced)
        );
        // No ON UPDATE action.
        assert_eq!(
            fx.update(
                &trx,
                "db/p",
                &[Some(1), Some(10)],
                &[Some(7), Some(10)]
            )
            .await,
            Err(DbErr::RowIsReferenced)
        );
        trx.commit().await.unwrap();
    }

    /// What is in the tables after some statements, and how many undo records
    /// they have written. With `stops`, each stops after each of its steps.
    async fn after_statements(stops: bool) -> (Vec<Vec<Row>>, u64) {
        let cascade =
            DICT_FOREIGN_ON_DELETE_CASCADE | DICT_FOREIGN_ON_UPDATE_CASCADE;
        let mut fx = parent_child(None, cascade, KeyFormat::Typed).await;
        // This one references the secondary index, and restricts.
        fx.table(
            "db/d",
            &[("id", NN), ("pr", NULLABLE)],
            &[
                ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("id", 0)]),
                ("k", 0, &[("pr", 0)]),
            ],
        )
        .await;
        fx.fk("db/fk2", "db/d", &["pr"], "db/p", &["r"], 0);
        let trx = fx.begin().await;
        let stopping = stops.then(Stops::new);
        let row = |a, b| [Some(a), Some(b)];
        for (id, pa) in [(10, 1), (11, 1), (12, 2), (13, 3)] {
            fx.insert(&trx, "db/c", &row(id, pa)).await.unwrap();
        }
        fx.insert(&trx, "db/d", &row(20, 30)).await.unwrap();
        let r = fx.insert(&trx, "db/d", &row(21, 31)).await;
        assert_eq!(r, Err(DbErr::NoReferencedRow));
        // The row of the clustered index is marked, and then that of `kr` is
        // still referenced.
        let r = fx.delete(&trx, "db/p", 3).await;
        assert_eq!(r, Err(DbErr::RowIsReferenced));
        let r = fx.update(&trx, "db/p", &row(3, 30), &row(3, 31)).await;
        assert_eq!(r, Err(DbErr::RowIsReferenced));
        fx.delete(&trx, "db/p", 1).await.unwrap();
        fx.update(&trx, "db/p", &row(2, 20), &row(7, 21)).await.unwrap();
        if let Some(s) = stopping {
            // 5 inserts alone have 2 steps for each of 2 entries.
            assert!(s.count() > 20, "{}", s.count());
        }
        let n = trx.get_undo_no();
        trx.commit().await.unwrap();
        fx.no_checks_running();
        let mut rows = Vec::new();
        for table in ["db/p", "db/c", "db/d"] {
            rows.push(fx.rows(table).await);
        }
        (rows, n)
    }

    /// A statement can stop after each of its steps. When it goes on, it does
    /// nothing twice and forgets nothing.
    #[rstest]
    fn a_statement_goes_on_where_it_has_stopped(
        #[values(Plant::EntryBeginsAgain, Plant::ReferencesForgotten)]
        mistake: Plant,
    ) {
        finds(mistake, || async {
            let expected = after_statements(false).await;
            assert_eq!(after_statements(true).await, expected);
        });
    }

    #[rstest]
    #[tokio::test]
    async fn cascade_and_set_null(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        for pool in [None, Some(PoolImpl::VmCache)] {
            let fx = parent_child(
                pool,
                DICT_FOREIGN_ON_DELETE_CASCADE
                    | DICT_FOREIGN_ON_UPDATE_CASCADE,
                format,
            )
            .await;
            let trx = fx.begin().await;
            for (id, pa) in [(10, 1), (11, 1), (12, 2), (13, 3)] {
                fx.insert(&trx, "db/c", &[Some(id), Some(pa)]).await.unwrap();
            }
            fx.delete(&trx, "db/p", 1).await.unwrap();
            fx.update(
                &trx,
                "db/p",
                &[Some(2), Some(20)],
                &[Some(7), Some(20)],
            )
            .await
            .unwrap();
            trx.commit().await.unwrap();
            assert_eq!(
                fx.rows("db/c").await,
                [vec![Some(12), Some(7)], vec![Some(13), Some(3)]]
            );
            fx.no_checks_running();

            let fx = parent_child(
                pool,
                DICT_FOREIGN_ON_DELETE_SET_NULL
                    | DICT_FOREIGN_ON_UPDATE_SET_NULL,
                format,
            )
            .await;
            let trx = fx.begin().await;
            for (id, pa) in [(10, 1), (12, 2), (13, 3)] {
                fx.insert(&trx, "db/c", &[Some(id), Some(pa)]).await.unwrap();
            }
            fx.delete(&trx, "db/p", 1).await.unwrap();
            fx.update(
                &trx,
                "db/p",
                &[Some(2), Some(20)],
                &[Some(7), Some(20)],
            )
            .await
            .unwrap();
            trx.commit().await.unwrap();
            assert_eq!(
                fx.rows("db/c").await,
                [
                    vec![Some(10), None],
                    vec![Some(12), None],
                    vec![Some(13), Some(3)]
                ]
            );
            assert_eq!(fx.rows("db/p").await.len(), 2);
        }
    }

    /// `p(k VARCHAR NOT NULL PRIMARY KEY)` and `c(id, k VARCHAR)` with a
    /// key on `(k, id)`: the indexes of a constraint differ in nullability,
    /// fields and key format.
    #[rstest]
    #[tokio::test]
    async fn referenced_key_in_another_format(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] parent: KeyFormat,
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] child: KeyFormat,
    ) {
        const VARCHAR: u32 = DATA_VARCHAR as u32;
        let mut fx = Fx::new(None, parent).await;
        let mut t = DictTable::new("db/p", SPACE, 1, DICT_TF_COMPACT);
        t.add_col("k", VARCHAR, DATA_NOT_NULL as u32, 9);
        let pk = DICT_CLUSTERED | DICT_UNIQUE;
        let p = fx.create("db/p", t, &[("PRIMARY", pk, &[("k", 0)])]).await;
        fx.e.key_format = child;
        let mut t = DictTable::new("db/c", SPACE, 2, DICT_TF_COMPACT);
        t.add_col("id", DATA_INT as u32, NN as u32, 4);
        t.add_col("k", VARCHAR, 0, 9);
        let indexes: [IndexSpec<'_>; 2] =
            [("PRIMARY", pk, &[("id", 0)]), ("k", 0, &[("k", 0), ("id", 0)])];
        let c = fx.create("db/c", t, &indexes).await;
        let type_ =
            DICT_FOREIGN_ON_DELETE_SET_NULL | DICT_FOREIGN_ON_UPDATE_CASCADE;
        fx.fk("db/fk", "db/c", &["k"], "db/p", &["k"], type_);
        let (p, c) = (fx.rt(&p.dict.name.to_string()), fx.rt("db/c"));

        let set =
            |t: &RowTable, r: &mut DTuple, i: usize, v: Option<&[u8]>| {
                let ty = col_dtype(&t.dict.cols[i]);
                r.fields[i] = match v {
                    Some(v) => data_field(ty, v),
                    None => null_field(ty),
                };
            };
        let parent_row = |k: &[u8]| {
            let mut r = p.row_template();
            set(&p, &mut r, 0, Some(k));
            r
        };
        let trx = fx.begin().await;
        for k in [&b"a"[..], b"b\0", b"c "] {
            let mut node = InsNode::new(p.clone());
            node.row = parent_row(k);
            row_insert_for_client(&fx.env, &trx, &mut node).await.unwrap();
        }
        for (id, k, found) in [
            (1u32, Some(&b"a  "[..]), true),
            (2, Some(b"b\0"), true),
            (3, Some(b"b"), false),
            (4, Some(b"c"), true),
            (5, None, true),
            (6, Some(b""), false),
        ] {
            let mut node = InsNode::new(c.clone());
            node.row = c.row_template();
            set(&c, &mut node.row, 0, Some(&id.to_be_bytes()));
            set(&c, &mut node.row, 1, k);
            let r = row_insert_for_client(&fx.env, &trx, &mut node).await;
            trx.mark_sql_stat_end();
            let want =
                if found { Ok(()) } else { Err(DbErr::NoReferencedRow) };
            assert_eq!(r, want, "{id}");
        }
        let on = async |k: &[u8]| {
            let mut node = UpdNode::new(p.clone());
            let mut io = fx.e.io.mtr().await.unwrap();
            let r = parent_row(k);
            let key = row_build_row_ref_from_row(&p, &r).unwrap();
            assert!(node.position_on_ref(&mut io, &key).await.unwrap());
            node
        };
        let mut node = on(b"a").await;
        node.is_delete = true;
        row_update_for_client(&fx.env, &trx, &mut node).await.unwrap();
        for (old, new) in [(&b"b\0"[..], &b"d\0 "[..]), (b"c ", b"c  ")] {
            let mut node = on(old).await;
            node.update =
                row_upd_calc_diff(&p, &parent_row(old), &parent_row(new));
            row_update_for_client(&fx.env, &trx, &mut node).await.unwrap();
        }
        trx.commit().await.unwrap();

        let mut io = fx.e.io.mtr().await.unwrap();
        validate(&mut io, &c).await;
        let mut got = Vec::new();
        for r in scan(&mut io, c.clust()).await {
            let v = c.clust().values(&r).unwrap();
            got.push(
                v.get(c.clust_pos(1).unwrap()).unwrap().map(<[u8]>::to_vec),
            );
        }
        // An update to an equal key is cascaded too.
        let want = [None, Some(&b"d\0 "[..]), Some(b"c  "), None];
        assert_eq!(got, want.map(|v| v.map(<[u8]>::to_vec)));
    }

    /// A failed cascade rolls back the whole statement: the parent row and
    /// the children cascaded before the failure are back.
    #[rstest]
    #[tokio::test]
    async fn failed_cascade_rolls_back_the_statement(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut fx =
            parent_child(None, DICT_FOREIGN_ON_DELETE_CASCADE, format).await;
        // A grandchild with RESTRICT on c.
        fx.table(
            "db/g",
            &[("gid", NN), ("cid", NULLABLE)],
            &[
                ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("gid", 0)]),
                ("kc", 0, &[("cid", 0)]),
            ],
        )
        .await;
        fx.fk("db/fk_g", "db/g", &["cid"], "db/c", &["id"], 0);
        let trx = fx.begin().await;
        fx.insert(&trx, "db/c", &[Some(10), Some(1)]).await.unwrap();
        fx.insert(&trx, "db/c", &[Some(11), Some(1)]).await.unwrap();
        fx.insert(&trx, "db/g", &[Some(100), Some(11)]).await.unwrap();
        assert_eq!(
            fx.delete(&trx, "db/p", 1).await,
            Err(DbErr::RowIsReferenced)
        );
        trx.commit().await.unwrap();
        assert_eq!(fx.rows("db/p").await.len(), 3);
        assert_eq!(
            fx.rows("db/c").await,
            [vec![Some(10), Some(1)], vec![Some(11), Some(1)]]
        );
        fx.no_checks_running();
    }

    /// A key that becomes NULL can't be cascaded to a `NOT NULL` column: the
    /// update of the parent is refused, and nothing has changed.
    #[rstest]
    #[tokio::test]
    async fn null_is_not_cascaded_to_a_not_null_column(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let on_update = DICT_FOREIGN_ON_UPDATE_CASCADE;
        let mut fx = parent_child(None, on_update, format).await;
        for (name, prtype) in [("db/n1", NULLABLE), ("db/n2", NN)] {
            fx.table(
                name,
                &[("id", NN), ("pr", prtype)],
                &[
                    ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("id", 0)]),
                    ("k", 0, &[("pr", 0)]),
                ],
            )
            .await;
            let id = format!("{name}_fk");
            fx.fk(&id, name, &["pr"], "db/p", &["r"], on_update);
        }
        let trx = fx.begin().await;
        for name in ["db/n1", "db/n2"] {
            fx.insert(&trx, name, &[Some(5), Some(10)]).await.unwrap();
        }
        let (old, null) = ([Some(1), Some(10)], [Some(1), None]);
        assert_eq!(
            fx.update(&trx, "db/p", &old, &null).await,
            Err(DbErr::RowIsReferenced)
        );
        for name in ["db/n1", "db/n2"] {
            assert_eq!(fx.rows(name).await, [[Some(5), Some(10)]]);
        }
        assert_eq!(fx.rows("db/p").await[0], old);
        // Without the second table the first one gets the NULL.
        fx.delete(&trx, "db/n2", 5).await.unwrap();
        fx.update(&trx, "db/p", &old, &null).await.unwrap();
        trx.commit().await.unwrap();
        assert_eq!(fx.rows("db/n1").await, [[Some(5), None]]);
        fx.no_checks_running();
    }

    /// Cascades go 15 update nodes deep at most
    /// (`row_ins_cascade_n_ancestors(cascade) >= 15`).
    #[rstest]
    #[tokio::test]
    async fn cascade_depth_limit(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut fx = Fx::new(None, format).await;
        let n = 17;
        for i in 0..n {
            fx.table(
                &format!("db/t{i}"),
                &[("id", NN), ("up", NULLABLE)],
                &[
                    ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("id", 0)]),
                    ("ku", 0, &[("up", 0)]),
                ],
            )
            .await;
            if i > 0 {
                fx.fk(
                    &format!("db/fk{i}"),
                    &format!("db/t{i}"),
                    &["up"],
                    &format!("db/t{}", i - 1),
                    &["id"],
                    DICT_FOREIGN_ON_DELETE_CASCADE,
                );
            }
        }
        let trx = fx.begin().await;
        for i in 0..n {
            let up = if i == 0 { None } else { Some(1) };
            fx.insert(&trx, &format!("db/t{i}"), &[Some(1), up])
                .await
                .unwrap();
        }
        trx.commit().await.unwrap();
        let trx = fx.begin().await;
        // t0 .. t15: the 16th update node is not created.
        assert_eq!(
            fx.delete(&trx, "db/t0", 1).await,
            Err(DbErr::RowIsReferenced)
        );
        // From t2: 15 nodes (t2 .. t16).
        fx.delete(&trx, "db/t2", 1).await.unwrap();
        trx.commit().await.unwrap();
        for i in 0..n {
            let want = usize::from(i < 2);
            assert_eq!(fx.rows(&format!("db/t{i}")).await.len(), want, "t{i}");
        }
    }

    /// A self-referencing table: a cascaded delete may cycle through the
    /// table, a cascaded update of it is refused.
    #[rstest]
    #[tokio::test]
    async fn self_reference(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut fx = Fx::new(None, format).await;
        fx.table(
            "db/s",
            &[("id", NN), ("up", NULLABLE)],
            &[
                ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("id", 0)]),
                ("ku", 0, &[("up", 0)]),
            ],
        )
        .await;
        fx.fk(
            "db/fk_s",
            "db/s",
            &["up"],
            "db/s",
            &["id"],
            DICT_FOREIGN_ON_DELETE_CASCADE | DICT_FOREIGN_ON_UPDATE_CASCADE,
        );
        let trx = fx.begin().await;
        fx.insert(&trx, "db/s", &[Some(1), None]).await.unwrap();
        fx.insert(&trx, "db/s", &[Some(2), Some(1)]).await.unwrap();
        fx.insert(&trx, "db/s", &[Some(3), Some(2)]).await.unwrap();
        fx.insert(&trx, "db/s", &[Some(4), None]).await.unwrap();
        assert_eq!(
            fx.update(&trx, "db/s", &[Some(2), Some(1)], &[Some(5), Some(1)])
                .await,
            Err(DbErr::RowIsReferenced)
        );
        fx.delete(&trx, "db/s", 1).await.unwrap();
        trx.commit().await.unwrap();
        assert_eq!(fx.rows("db/s").await, [vec![Some(4), None]]);
    }

    /// `s(k, v)` references itself, and three rows belong together. The first
    /// one is deleted, or its referenced column changes. With `v` on both
    /// sides of the constraint, the action on one row changes what the others
    /// refer to. `c_oracle_fk` does the same with 1.0.6.
    #[rstest]
    #[case::same_column("v", DICT_FOREIGN_ON_DELETE_SET_NULL)]
    #[case::same_column_both("v", DICT_FOREIGN_ON_DELETE_SET_NULL
        | DICT_FOREIGN_ON_UPDATE_CASCADE)]
    #[case::chain("k", DICT_FOREIGN_ON_DELETE_SET_NULL
        | DICT_FOREIGN_ON_UPDATE_CASCADE)]
    #[tokio::test]
    async fn self_reference_of_three_rows(
        #[case] referenced: &str,
        #[case] type_: u32,
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
        #[values(true, false)] delete: bool,
    ) {
        let mut fx = Fx::new(None, format).await;
        fx.table(
            "db/s",
            &[("k", NN), ("v", NULLABLE)],
            &[
                ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("k", 0)]),
                ("iv", 0, &[("v", 0)]),
                // A constraint needs two indexes.
                ("iv2", 0, &[("v", 0)]),
            ],
        )
        .await;
        let same = referenced == "v";
        let first = [Some(1), same.then_some(5)];
        let mut want = vec![
            first.to_vec(),
            vec![Some(2), Some(if same { 5 } else { 1 })],
            vec![Some(3), Some(if same { 5 } else { 2 })],
        ];
        let trx = fx.begin().await;
        for r in &want {
            fx.insert(&trx, "db/s", r).await.unwrap();
        }
        fx.fk("db/fk", "db/s", &["v"], "db/s", &[referenced], type_);
        let r = if delete {
            fx.delete(&trx, "db/s", 1).await
        } else {
            let new = if same { [Some(1), Some(6)] } else { [Some(9), None] };
            fx.update(&trx, "db/s", &first, &new).await
        };
        trx.commit().await.unwrap();
        if delete {
            assert_eq!(r, Ok(()));
            want.remove(0);
            want[0][1] = None;
            if same {
                want[1][1] = None;
            }
        } else {
            assert_eq!(r, Err(DbErr::RowIsReferenced));
        }
        assert_eq!(fx.rows("db/s").await, want);
        fx.no_checks_running();
    }

    /// A duplicate key in a cascaded update is `DB_FOREIGN_DUPLICATE_KEY`.
    #[rstest]
    #[tokio::test]
    async fn foreign_duplicate_key(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut fx = parent_child(None, 0, format).await;
        // u(pu) UNIQUE references p(r) (the non-unique index kr).
        fx.table(
            "db/u",
            &[("id", NN), ("pu", NULLABLE)],
            &[
                ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("id", 0)]),
                ("upu", DICT_UNIQUE, &[("pu", 0)]),
            ],
        )
        .await;
        fx.fk(
            "db/fk_u",
            "db/u",
            &["pu"],
            "db/p",
            &["r"],
            DICT_FOREIGN_ON_UPDATE_CASCADE,
        );
        let trx = fx.begin().await;
        fx.insert(&trx, "db/u", &[Some(1), Some(10)]).await.unwrap();
        fx.insert(&trx, "db/u", &[Some(2), Some(20)]).await.unwrap();
        assert_eq!(
            fx.update(
                &trx,
                "db/p",
                &[Some(1), Some(10)],
                &[Some(1), Some(20)]
            )
            .await,
            Err(DbErr::ForeignDuplicateKey)
        );
        trx.commit().await.unwrap();
        assert_eq!(
            fx.rows("db/u").await,
            [vec![Some(1), Some(10)], vec![Some(2), Some(20)]]
        );
        assert_eq!(fx.rows("db/p").await[0], vec![Some(1), Some(10)]);
    }

    /// `trx->check_foreigns == FALSE` skips the checks.
    #[rstest]
    #[tokio::test]
    async fn checks_off(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let fx = parent_child(None, 0, format).await;
        let trx = fx.begin().await;
        trx.set_check_foreigns(false);
        fx.insert(&trx, "db/c", &[Some(10), Some(9)]).await.unwrap();
        fx.insert(&trx, "db/c", &[Some(11), Some(1)]).await.unwrap();
        fx.delete(&trx, "db/p", 1).await.unwrap();
        trx.commit().await.unwrap();
        assert_eq!(fx.rows("db/c").await.len(), 2);
    }

    /// Without the dictionary, a table with constraints cannot be
    /// modified.
    #[rstest]
    #[tokio::test]
    async fn needs_the_dictionary(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let fx = parent_child(None, 0, format).await;
        let mut env = fx.env.clone();
        env.dict = None;
        let t = fx.rt("db/c");
        let trx = fx.begin().await;
        let mut node = InsNode::new(t.clone());
        node.row = row(&t, &[Some(10), Some(1)]);
        assert_eq!(
            row_insert_for_client(&env, &trx, &mut node).await,
            Err(DbErr::Error)
        );
        trx.commit().await.unwrap();
    }

    /// The check locks the parent record: a child insert waits for the
    /// transaction deleting the parent row, and then fails; a parent
    /// delete waits for the transaction that inserted a child.
    #[rstest]
    #[tokio::test]
    async fn checks_lock_the_parent(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let fx =
            Arc::new(parent_child(Some(pool_from_env()), 0, format).await);
        let a = fx.begin().await;
        fx.delete(&a, "db/p", 1).await.unwrap();
        let b = fx.begin().await;
        let (fx2, b2) = (fx.clone(), b.clone());
        let h = tokio::spawn(async move {
            fx2.insert(&b2, "db/c", &[Some(10), Some(1)]).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!h.is_finished());
        a.commit().await.unwrap();
        assert_eq!(h.await.unwrap(), Err(DbErr::NoReferencedRow));
        fx.insert(&b, "db/c", &[Some(10), Some(2)]).await.unwrap();
        let c = fx.begin().await;
        let (fx2, c2) = (fx.clone(), c.clone());
        let h = tokio::spawn(async move { fx2.delete(&c2, "db/p", 2).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!h.is_finished());
        b.rollback(&mut fx.env.undoer()).await.unwrap();
        h.await.unwrap().unwrap();
        c.commit().await.unwrap();
        assert_eq!(fx.rows("db/p").await, [vec![Some(3), Some(30)]]);
        assert!(fx.rows("db/c").await.is_empty());
        fx.no_checks_running();
    }

    /// The check of a new child has to wait before it can lock the entry of its
    /// parent. Meanwhile another row takes the place of the parent, and its
    /// entry comes before that one.
    #[tokio::test]
    async fn a_check_finds_the_new_parent() {
        let mut fx = parent_child(None, 0, KeyFormat::Typed).await;
        fx.table(
            "db/d",
            &[("id", NN), ("pr", NULLABLE)],
            &[
                ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("id", 0)]),
                ("k", 0, &[("pr", 0)]),
            ],
        )
        .await;
        fx.fk("db/fk2", "db/d", &["pr"], "db/p", &["r"], 0);
        let row = |a, b| [Some(a), Some(b)];
        // As long as this one runs, the check looks for implicit locks.
        let a = fx.begin().await;
        fx.insert(&a, "db/p", &row(100, 1000)).await.unwrap();
        let w = fx.begin().await;
        fx.insert(&w, "db/p", &row(50, 500)).await.unwrap();
        w.commit().await.unwrap();

        let mut io = fx.e.io.mtr().await.unwrap();
        let root = fx.rt("db/p").clust().def.root_page_id();
        io.try_latch(root, PageLatch::X).unwrap();
        let c = fx.begin().await;
        let child = row(20, 500);
        let mut insert = Box::pin(fx.insert(&c, "db/d", &child));
        let wait = Duration::from_millis(50);
        let r = tokio::time::timeout(wait, insert.as_mut()).await;
        assert!(r.is_err(), "it doesn't wait");
        io.commit().await.unwrap();
        let w = fx.begin().await;
        fx.insert(&w, "db/p", &row(40, 500)).await.unwrap();
        fx.delete(&w, "db/p", 50).await.unwrap();
        w.commit().await.unwrap();
        assert_eq!(insert.await, Ok(()));
        for trx in [c, a] {
            trx.commit().await.unwrap();
        }
        fx.no_checks_running();
    }

    /// The scenario of `harness/tests/c_oracle_fk.rs`, where the 1.0.6 C
    /// library gives exactly these outcomes and contents.
    #[rstest]
    #[tokio::test]
    async fn c_oracle_scenario(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut fx = Fx::new(Some(pool_from_env()), format).await;
        let spec: [IndexSpec<'_>; 2] = [
            ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("k", 0)]),
            ("iv", 0, &[("v", 0)]),
        ];
        let cols = [("k", NN), ("v", NULLABLE)];
        fx.table("oracle/p", &cols, &spec).await;
        for (suffix, type_) in [
            ("r", 0),
            (
                "c",
                DICT_FOREIGN_ON_DELETE_CASCADE
                    | DICT_FOREIGN_ON_UPDATE_CASCADE,
            ),
            (
                "n",
                DICT_FOREIGN_ON_DELETE_SET_NULL
                    | DICT_FOREIGN_ON_UPDATE_SET_NULL,
            ),
        ] {
            let child = format!("oracle/c_{suffix}");
            fx.table(&child, &cols, &spec).await;
            let id = format!("oracle/fk_{suffix}");
            fx.fk(&id, &child, &["v"], "oracle/p", &["k"], type_);
        }
        let trx = fx.begin().await;
        let mut out = Vec::new();
        for k in [1, 2, 3] {
            out.push(
                fx.insert(&trx, "oracle/p", &[Some(k), Some(k * 10)]).await,
            );
        }
        for (t, k, v) in [
            ("r", 10, Some(1)),
            ("r", 11, Some(9)),
            ("r", 12, None),
            ("c", 20, Some(1)),
            ("c", 21, Some(2)),
            ("n", 30, Some(1)),
            ("n", 31, Some(3)),
        ] {
            out.push(
                fx.insert(&trx, &format!("oracle/c_{t}"), &[Some(k), v]).await,
            );
        }
        out.push(fx.delete(&trx, "oracle/p", 1).await);
        out.push(
            fx.update(
                &trx,
                "oracle/p",
                &[Some(1), Some(10)],
                &[Some(5), Some(10)],
            )
            .await,
        );
        out.push(fx.delete(&trx, "oracle/c_r", 10).await);
        out.push(fx.delete(&trx, "oracle/p", 1).await);
        out.push(
            fx.update(
                &trx,
                "oracle/p",
                &[Some(2), Some(20)],
                &[Some(7), Some(20)],
            )
            .await,
        );
        out.push(
            fx.update(
                &trx,
                "oracle/p",
                &[Some(3), Some(30)],
                &[Some(8), Some(30)],
            )
            .await,
        );
        trx.commit().await.unwrap();
        const OK: Result<(), DbErr> = Ok(());
        const NRR: Result<(), DbErr> = Err(DbErr::NoReferencedRow);
        const RIR: Result<(), DbErr> = Err(DbErr::RowIsReferenced);
        assert_eq!(
            out,
            [
                OK, OK, OK, OK, NRR, OK, OK, OK, OK, OK, RIR, RIR, OK, OK, OK,
                OK
            ]
        );
        let mut contents = Vec::new();
        for t in ["p", "c_r", "c_c", "c_n"] {
            contents.push(fx.rows(&format!("oracle/{t}")).await);
        }
        assert_eq!(
            contents,
            [
                vec![vec![Some(7), Some(20)], vec![Some(8), Some(30)]],
                vec![vec![Some(12), None]],
                vec![vec![Some(21), Some(7)]],
                vec![vec![Some(30), None], vec![Some(31), None]],
            ]
        );
        fx.no_checks_running();
    }
}
