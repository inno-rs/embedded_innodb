//! The engine's side of the dictionary, over [`DictAdapters`]:
//!
//! * [`SrvDdl`]: [`DictDdl`] in a transaction of the engine;
//! * [`AdapterTableLoader`]: the row layer's [`TableLoader`] for foreign
//!   key checks;
//! * [`build_index`]: filling a new secondary index;
//! * dictionary loading at startup, SYS_FOREIGN creation and the
//!   background drop list.

use std::{future::Future, pin::Pin, sync::Arc};

use tracing::warn;

use crate::{
    btr::{btr0pcur::BtrPcur, btr0types::BTR_SEARCH_LEAF},
    data::data0types::DTuple,
    dict::{
        dict0adapt::{DictAdapters, EngineDictTrx},
        dict0boot::FspDictHeader,
        dict0crea::{BtrBtreeOps, DictDdl},
        dict0dict::DictSys,
        dict0load::DictLoader,
        dict0mem::DictTable,
    },
    innodb::innodb0types::DbErr,
    rem::rem0cmp::cmp_dfield_dfield,
    row::{
        row0env::TableLoader,
        row0ext::BtrExtern,
        row0ins::row_ins_index_entry,
        row0row::{row_build, row_build_index_entry},
        row0trx::RowTrx,
        row0types::RowTable,
        row0vers::pcur_user_rec,
    },
    srv::srv0engine::Srv,
    trx::trx0trx::Trx,
};

/// The dictionary operations of the engine in one transaction: a
/// [`DictDdl`] over the [`DictAdapters`].
pub struct SrvDdl<'a> {
    srv: &'a Srv,
    /// The DDL transaction.
    pub dtrx: EngineDictTrx<'a>,
}

impl<'a> SrvDdl<'a> {
    /// The operations of `srv` in `trx` (started if it is not).
    pub async fn new(srv: &'a Srv, trx: &Arc<Trx>) -> Result<Self, DbErr> {
        let dtrx = srv
            .adapters
            .dict_trx(trx.clone())
            .await
            .map_err(crate::srv::dict_err)?;
        Ok(SrvDdl { srv, dtrx })
    }

    /// The [`DictDdl`] over the adapters.
    pub fn ddl(
        &self,
    ) -> DictDdl<'_, DictAdapters, BtrBtreeOps, FspDictHeader, DictAdapters>
    {
        let srv = self.srv;
        DictDdl {
            sys: &srv.dict,
            store: &*srv.adapters,
            btr: srv.adapters.btr(),
            hdr: srv.adapters.hdr(),
            fil: &*srv.adapters,
            file_per_table: srv
                .vars
                .file_per_table
                .load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}

impl Srv {
    /// The dictionary loader over the B-trees.
    pub fn loader(&self) -> DictLoader<'_, DictAdapters, DictAdapters> {
        let mut l = self.adapters.loader(&self.dict);
        l.force_recovery = self.cfg.force_recovery > 0;
        l
    }
}

/// `row_merge_build_indexes` for one new secondary index: the entries of
/// the clustered index records that are not delete-marked, inserted into
/// index `index_id` of `rt` in transaction `trx`. Duplicates of a unique
/// index fail with `DB_DUPLICATE_KEY` before any entry is inserted, as
/// in 1.0.6. 1.0.6 sorts the entries and bulk-loads the tree; inserting
/// them one by one builds the same index.
pub async fn build_index(
    srv: &Srv,
    trx: &Arc<Trx>,
    rt: &Arc<RowTable>,
    index_id: u64,
) -> Result<(), crate::api::Error> {
    let index = rt.index_by_id(index_id).ok_or(DbErr::Corruption)?;
    let clust = rt.clust();
    let mut rows = Vec::new();
    {
        let mut io = srv.io.mtr().await?;
        let r: Result<(), DbErr> = async {
            let mut pcur = BtrPcur::new(&clust.def);
            pcur.open_at_index_side(
                &mut io,
                true,
                &clust.def,
                BTR_SEARCH_LEAF,
            )
            .await?;
            while pcur.move_to_next(&mut io).await? {
                let Some(rec) = pcur_user_rec(&mut io, clust, &pcur).await?
                else {
                    continue;
                };
                if rec.is_deleted() {
                    continue;
                }
                let mut x = BtrExtern { io: &mut io, index: &clust.def };
                rows.push(row_build(rt, &rec, Some(&mut x)).await?);
            }
            Ok(())
        }
        .await;
        io.commit().await?;
        r?;
    }
    let mut entries = Vec::with_capacity(rows.len());
    for (row, ext) in &rows {
        entries.push(
            row_build_index_entry(row, ext.as_ref(), index)
                .ok_or(DbErr::Corruption)?,
        );
    }
    // 1.0.6 finds the duplicates of a unique index while sorting the
    // entries (`row_merge_tuple_cmp`), before anything is inserted.
    if index.is_unique() {
        let n = index.n_unique();
        let cmp = |a: &DTuple, b: &DTuple| {
            (0..n)
                .map(|i| {
                    cmp_dfield_dfield(
                        index.def.cmp,
                        &a.fields[i],
                        &b.fields[i],
                    )
                })
                .find(|c| *c != 0)
                .unwrap_or(0)
        };
        let mut sorted: Vec<&DTuple> = entries.iter().collect();
        sorted.sort_by(|a, b| cmp(a, b).cmp(&0));
        let dup = sorted.windows(2).any(|w| {
            cmp(w[0], w[1]) == 0
                && !w[0].fields[..n].iter().any(|f| f.dfield_is_null())
        });
        if dup {
            return Err(DbErr::DuplicateKey.into());
        }
    }
    for mut entry in entries {
        let mut io = srv.io.mtr().await?;
        let mut rtx = RowTrx::new(trx, &srv.trx_sys, &srv.lock_sys, rt);
        let r =
            row_ins_index_entry(&mut io, &mut rtx, index, &mut entry, None)
                .await;
        io.commit().await?;
        r?;
    }
    Ok(())
}

impl Srv {
    /// Loads every table of SYS_TABLES into the dictionary cache and
    /// registers it with the row layer, so that the rollback of recovered
    /// transactions and purge find all tables. (1.0.6 loads tables on
    /// demand; its rollback and purge then load them by id.)
    pub async fn load_dictionary(&self) -> Result<(), DbErr> {
        let g = self.dict.mutex_enter().await;
        let l = self.loader();
        // dict_check_tablespaces_and_store_max_id: new space ids start
        // above every id in SYS_TABLES, whether or not the table loads.
        let (max_space, missing) = l
            .check_tablespaces_and_store_max_id(&g)
            .await
            .map_err(crate::srv::dict_err)?;
        self.fil.set_max_space_id_if_bigger(max_space);
        for name in missing {
            warn!("the tablespace of table {name} is missing");
        }
        let names = l.table_names(&g).await.map_err(crate::srv::dict_err)?;
        for name in names {
            match l.table_get(&g, name.as_bytes(), false).await {
                Ok(Some(t)) => {
                    self.fil.set_max_space_id_if_bigger(t.space);
                    self.refresh_row_table(t.id);
                }
                Ok(None) => {}
                Err(e) => warn!("cannot load table {name}: {e:?}"),
            }
        }
        Ok(())
    }

    /// `dict_create_or_check_foreign_constraint_tables` at startup, in a
    /// transaction of its own.
    pub async fn create_foreign_tables(&self) -> Result<(), DbErr> {
        let trx = self.trx_sys.trx_allocate();
        trx.start().await?;
        let ops = SrvDdl::new(self, &trx).await?;
        let r = ops
            .ddl()
            .create_or_check_foreign_constraint_tables(&ops.dtrx)
            .await;
        if let Err(e) = r {
            warn!("creating SYS_FOREIGN failed: {e:?}");
            let mut undo = self.row_env().undoer();
            trx.rollback(&mut undo).await?;
            return Err(crate::srv::dict_err(e));
        }
        trx.commit().await?;
        self.commit_log_write().await?;
        for t in self.dict.tables_lru() {
            self.refresh_row_table(t.id);
        }
        Ok(())
    }
}

/// [`TableLoader`] of the row layer (foreign key checks): loads a table
/// that is not cached under the dictionary mutex, as `dict_table_get`.
pub struct AdapterTableLoader {
    /// The dictionary cache.
    pub sys: Arc<DictSys>,
    /// The system tables and tablespaces.
    pub adapters: Arc<DictAdapters>,
}

impl TableLoader for AdapterTableLoader {
    fn load<'a>(
        &'a self,
        name: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Option<Arc<DictTable>>> + Send + 'a>>
    {
        Box::pin(async move {
            let g = self.sys.mutex_enter().await;
            let l = self.adapters.loader(&self.sys);
            l.table_get(&g, name, false).await.ok().flatten()
        })
    }
}

impl Srv {
    /// `ddl_drop_tables_in_background`: drops the tables of the background
    /// drop list (tables dropped while cursors had them open) whose
    /// handles are now closed, each in a transaction of its own. Returns
    /// the number of tables still waiting.
    pub async fn drop_tables_in_background(&self) -> Result<usize, DbErr> {
        for name in self.dict.background_drop_list() {
            let latch = self.dict.lock_data_dictionary().await;
            let g = latch.mutex_guard().expect("exclusive");
            let t = self
                .loader()
                .table_get_low(g, name.as_bytes())
                .await
                .map_err(crate::srv::dict_err)?;
            let Some(t) = t else {
                self.dict.remove_from_background_drop_list(&name);
                continue;
            };
            if t.shared.n_handles_opened() > 0 {
                continue;
            }
            self.unregister_table(t.id);
            let trx = self.trx_sys.trx_allocate();
            trx.start().await?;
            let ops = SrvDdl::new(self, &trx).await?;
            let r = ops
                .ddl()
                .drop_table(&latch, &ops.dtrx, name.as_bytes(), false)
                .await;
            trx.commit().await?;
            drop(latch);
            // ref: ddl_drop_table_in_background: log_buffer_flush_to_disk.
            self.log.flush_up_to(self.log.get_lsn()).await?;
            self.refresh_row_table(t.id);
            match r {
                Ok(()) => self.dict.remove_from_background_drop_list(&name),
                Err(e) => warn!("background drop of {name} failed: {e:?}"),
            }
        }
        Ok(self.dict.background_drop_list().len())
    }
}
