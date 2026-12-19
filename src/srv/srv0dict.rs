//! The dictionary's integration points over the engine that
//! [`DictAdapters`] (system table reads, tablespaces) does not cover:
//!
//! * [`RowSysWriter`]: [`SysTableWriter`] with the row layer's insert and
//!   update (undo-logged and locked in the DDL transaction, so a rollback
//!   undoes them as 1.0.6's internal SQL does);
//! * [`SrvDictTrx`]: [`DictTrx`] over a transaction of the transaction
//!   system;
//! * [`SrvDdl`]: [`DictDdl`] over these and the adapters;
//! * [`AdapterTableLoader`]: the row layer's [`TableLoader`] for foreign
//!   key checks;
//! * [`build_index`]: filling a new secondary index.

use std::{future::Future, pin::Pin, sync::Arc};

use tracing::warn;

use crate::{
    btr::{
        btr0pcur::BtrPcur,
        btr0types::{BTR_MODIFY_LEAF, BTR_SEARCH_LEAF},
    },
    data::data0types::DTuple,
    dict::{
        dict0adapt::DictAdapters,
        dict0crea::{BtrBtreeOps, DictDdl, DictTrx, SysTableWriter},
        dict0dict::DictSys,
        dict0err::{DictErr, DictResult},
        dict0load::{DictLoader, SysKey, SysTableReader},
        dict0mem::{DictIndex, DictTable},
        dict0rec::SysRec,
    },
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr, PageNo},
    page::page0types::PageWrite,
    rem::rem0rec::rec_get_offsets,
    row::{
        row0env::TableLoader,
        row0ext::BtrExtern,
        row0ins::{InsNode, row_ins_index_entry, row_insert_for_client},
        row0row::{row_build, row_build_index_entry, row_search_index_entry},
        row0trx::RowTrx,
        row0types::{
            RecCopy, RowTable, col_dtype, data_field, null_field, tuple_of,
        },
        row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
        row0vers::pcur_user_rec,
    },
    srv::srv0engine::Srv,
    trx::{trx0trx::Trx, trx0types::TrxDictOp},
};

fn sys_rec(r: &RecCopy) -> SysRec {
    SysRec {
        deleted: r.is_deleted(),
        fields: (0..r.n_fields())
            .map(|i| r.field(i).map(<[u8]>::to_vec))
            .collect(),
    }
}

/// [`SysTableWriter`] through the row layer, in transaction `trx`.
pub struct RowSysWriter<'a> {
    /// The engine.
    pub srv: &'a Srv,
    /// The DDL transaction.
    pub trx: &'a Arc<Trx>,
}

impl RowSysWriter<'_> {
    fn row_table(&self, table: &DictTable) -> Arc<RowTable> {
        if let Some(t) = self.srv.row_table(table.id) {
            return t;
        }
        let t = Arc::new(RowTable::new(Arc::new(table.clone())));
        self.srv.register_row_table(t.clone());
        t
    }

    /// The row (by column number) of clustered record fields `fields`.
    fn row_of(rt: &RowTable, fields: &[Option<Vec<u8>>]) -> DTuple {
        let mut row = rt.row_template();
        let clust = rt.clust();
        for (i, f) in fields.iter().enumerate().take(clust.n_fields()) {
            let col_no = clust.col_no(i);
            if col_no >= rt.n_user_cols() {
                continue;
            }
            let ty = col_dtype(&rt.dict.cols[col_no]);
            row.fields[col_no] = match f {
                Some(b) => data_field(ty, b),
                None => null_field(ty),
            };
        }
        row
    }

    /// The clustered key tuple of `key` (the unique prefix).
    fn key_tuple(rt: &RowTable, key: &[Option<Vec<u8>>]) -> DTuple {
        let clust = rt.clust();
        tuple_of(
            key.iter()
                .enumerate()
                .map(|(i, f)| {
                    let ty = col_dtype(&rt.dict.cols[clust.col_no(i)]);
                    match f {
                        Some(b) => data_field(ty, b),
                        None => null_field(ty),
                    }
                })
                .collect(),
        )
    }

    /// The undeleted record with clustered key `key`, positioned.
    async fn find(
        &self,
        rt: &Arc<RowTable>,
        key: &[Option<Vec<u8>>],
    ) -> DictResult<(UpdNode, RecCopy)> {
        let t = Self::key_tuple(rt, key);
        let mut io = self.srv.io.mtr().await?;
        let clust = rt.clust();
        let mut pcur = BtrPcur::new(&clust.def);
        let r = async {
            if !row_search_index_entry(
                &mut io,
                &clust.def,
                &t,
                BTR_SEARCH_LEAF,
                &mut pcur,
            )
            .await?
            {
                return Ok(None);
            }
            let rec = pcur_user_rec(&mut io, clust, &pcur).await?;
            pcur.store_position(&mut io, &clust.def).await?;
            Ok::<_, DbErr>(rec)
        }
        .await;
        io.commit().await?;
        let rec = match r? {
            Some(rec) if !rec.is_deleted() => rec,
            _ => return Err(DictErr::RecordNotFound),
        };
        let mut node = UpdNode::new(rt.clone());
        node.has_clust_rec_x_lock = false;
        node.set_position(&pcur)?;
        Ok((node, rec))
    }

    async fn run_update(&self, node: &mut UpdNode) -> DictResult<()> {
        let env = self.srv.row_env();
        let r = row_update_for_client(&env, self.trx, node).await;
        self.trx.mark_sql_stat_end();
        Ok(r?)
    }
}

impl SysTableReader for RowSysWriter<'_> {
    async fn scan(
        &self,
        table: &DictTable,
        index: &DictIndex,
        key: &SysKey,
    ) -> DictResult<Vec<SysRec>> {
        self.srv.adapters.scan(table, index, key).await
    }
}

impl SysTableWriter for RowSysWriter<'_> {
    async fn insert(
        &self,
        _trx: u64,
        table: &DictTable,
        rec: SysRec,
    ) -> DictResult<()> {
        let rt = self.row_table(table);
        let mut node = InsNode::new(rt.clone());
        node.row = Self::row_of(&rt, &rec.fields);
        let env = self.srv.row_env();
        let r = row_insert_for_client(&env, self.trx, &mut node).await;
        self.trx.mark_sql_stat_end();
        Ok(r?)
    }

    async fn delete_mark(
        &self,
        _trx: u64,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
    ) -> DictResult<SysRec> {
        let rt = self.row_table(table);
        let (mut node, rec) = self.find(&rt, key).await?;
        node.is_delete = true;
        self.run_update(&mut node).await?;
        Ok(sys_rec(&rec))
    }

    async fn update(
        &self,
        _trx: u64,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
        rec: SysRec,
    ) -> DictResult<()> {
        let rt = self.row_table(table);
        let (mut node, old) = self.find(&rt, key).await?;
        let old_fields: Vec<Option<Vec<u8>>> = sys_rec(&old).fields;
        let old_row = Self::row_of(&rt, &old_fields);
        let new_row = Self::row_of(&rt, &rec.fields);
        node.update = row_upd_calc_diff(&rt, &old_row, &new_row);
        if node.update.fields.is_empty() {
            return Ok(());
        }
        self.run_update(&mut node).await
    }

    async fn write_index_page_no(
        &self,
        sys_indexes: &DictTable,
        table_id: u64,
        index_id: u64,
        page_no: PageNo,
    ) -> DictResult<()> {
        use crate::dict::dict0rec::sys_indexes::PAGE_NO;
        let rt = self.row_table(sys_indexes);
        let clust = rt.clust();
        let key = Self::key_tuple(
            &rt,
            &[
                Some(table_id.to_be_bytes().to_vec()),
                Some(index_id.to_be_bytes().to_vec()),
            ],
        );
        let mut io = self.srv.io.mtr().await?;
        let mut pcur = BtrPcur::new(&clust.def);
        let r = async {
            if !row_search_index_entry(
                &mut io,
                &clust.def,
                &key,
                BTR_MODIFY_LEAF,
                &mut pcur,
            )
            .await?
            {
                return Err(DbErr::RecordNotFound);
            }
            let pid = pcur.page();
            let rec = pcur.rec();
            let off = {
                let p = io.page(pid.space_id, pid.page_no).await?;
                let offs = rec_get_offsets(p, rec, &clust.def, usize::MAX)?;
                let (start, len) = offs.nth(PAGE_NO);
                if len != Some(4) {
                    return Err(DbErr::Corruption);
                }
                rec + start
            };
            let mut page = io.page_mut(pid.space_id, pid.page_no).await?;
            page.write_u32(off, page_no);
            Ok(())
        }
        .await;
        io.commit().await?;
        Ok(r?)
    }
}

/// [`DictTrx`] over a transaction of the transaction system. A commit or
/// rollback inside a DDL operation leaves the transaction not started, as
/// `trx_commit_for_client` does; the next write starts it again.
pub struct SrvDictTrx<'a> {
    /// The engine.
    pub srv: &'a Srv,
    /// The transaction.
    pub trx: &'a Arc<Trx>,
}

impl DictTrx for SrvDictTrx<'_> {
    fn id(&self) -> u64 {
        self.trx.id()
    }

    fn set_dict_operation(&self, op: TrxDictOp) {
        self.trx.lock_inner().dict_operation = op;
    }

    fn set_table_id(&self, table_id: u64) {
        self.trx.lock_inner().table_id = table_id;
    }

    async fn commit(&self) -> DictResult<()> {
        self.trx.commit().await?;
        self.srv.commit_log_write().await?;
        Ok(())
    }

    async fn rollback(&self) -> DictResult<()> {
        let mut undo = self.srv.row_env().undoer();
        self.trx.rollback(&mut undo).await?;
        Ok(())
    }
}

/// The dictionary operations of the engine, in transaction `trx`.
pub struct SrvDdl<'a> {
    /// The system table writer.
    pub writer: RowSysWriter<'a>,
    /// Index trees.
    pub btr: BtrBtreeOps,
    /// The DDL transaction.
    pub dtrx: SrvDictTrx<'a>,
}

impl<'a> SrvDdl<'a> {
    /// The operations of `srv` in `trx`.
    pub fn new(srv: &'a Srv, trx: &'a Arc<Trx>) -> Self {
        SrvDdl {
            writer: RowSysWriter { srv, trx },
            btr: BtrBtreeOps::new(srv.io.clone()),
            dtrx: SrvDictTrx { srv, trx },
        }
    }

    /// The [`DictDdl`] over these.
    pub fn ddl(
        &self,
    ) -> DictDdl<
        '_,
        RowSysWriter<'a>,
        BtrBtreeOps,
        crate::dict::dict0boot::FspDictHeader,
        DictAdapters,
    > {
        let srv = self.writer.srv;
        DictDdl {
            sys: &srv.dict,
            store: &self.writer,
            btr: &self.btr,
            hdr: &srv.dict_hdr,
            fil: &srv.adapters,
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
/// index `index_id` of `rt` in transaction `trx` (duplicates of a unique
/// index fail with `DB_DUPLICATE_KEY`). 1.0.6 sorts the entries and
/// bulk-loads the tree; inserting them one by one builds the same index.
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
    for (row, ext) in rows {
        let mut entry = row_build_index_entry(&row, ext.as_ref(), index)
            .ok_or(DbErr::Corruption)?;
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
        let ops = SrvDdl::new(self, &trx);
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
            let ops = SrvDdl::new(self, &trx);
            let r = ops
                .ddl()
                .drop_table(&latch, &ops.dtrx, name.as_bytes(), false)
                .await;
            trx.commit().await?;
            self.commit_log_write().await?;
            drop(latch);
            self.refresh_row_table(t.id);
            match r {
                Ok(()) => self.dict.remove_from_background_drop_list(&name),
                Err(e) => warn!("background drop of {name} failed: {e:?}"),
            }
        }
        Ok(self.dict.background_drop_list().len())
    }
}
