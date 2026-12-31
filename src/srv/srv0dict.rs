//! The engine's side of the dictionary, over [`DictAdapters`]:
//!
//! * [`SrvDdl`]: [`DictDdl`] in a transaction of the engine;
//! * [`AdapterTableLoader`]: the row layer's [`TableLoader`] for foreign
//!   key checks;
//! * [`build_index`]: filling a new secondary index;
//! * dictionary loading at startup, SYS_FOREIGN creation and the
//!   background drop list.

use std::{
    collections::BTreeSet, future::Future, path::Path, pin::Pin, sync::Arc,
};

use tracing::{error, warn};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    btr::{btr0pcur::BtrPcur, btr0types::BTR_SEARCH_LEAF},
    data::data0types::DTuple,
    dict::{
        dict0adapt::{DictAdapters, EngineDictTrx},
        dict0boot::{FspDictHeader, SYS_INDEXES},
        dict0crea::{BtrBtreeOps, DdlFil, DictDdl},
        dict0dict::{DictLatch, DictMutexGuard, DictSys, DroppedIndex},
        dict0load::{DictFil, DictLoader, SysKey, SysTableReader},
        dict0mem::{DICT_CLUSTERED, DictName, FIL_NULL},
        dict0rec::SysIndexesRow,
    },
    fil::fil0fil::ddl_file_space,
    innodb::innodb0types::{DbErr, SpaceId},
    lock::lock0trx::IsolationLevel,
    mtr::mtr0stop::Stop,
    os::os0io::find_ibd_files,
    page::page0page::page_rec_is_supremum,
    rem::rem0cmp::cmp_dfield_dfield,
    row::{
        row0env::{LoadFuture, TableLoader},
        row0ext::BtrExtern,
        row0ins::{EntryStep, row_ins_index_entry},
        row0rea::ScanAhead,
        row0row::{row_build_index_entry, try_row_build},
        row0sel::LEAVES_PER_TURN,
        row0trx::RowTrx,
        row0types::RowTable,
        row0undo::RowUndoer,
        row0vers::held_user_rec,
    },
    srv::srv0engine::Srv,
    trx::{
        trx0roll::{RowUndo, UndoRecToApply},
        trx0trx::Trx,
        trx0types::TrxDictOp,
    },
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
        let mut dtrx = srv
            .adapters
            .dict_trx(trx.clone())
            .await
            .map_err(crate::srv::dict_err)?;
        dtrx.undo_env = srv.row_env().clone();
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
    let mut pcur = BtrPcur::new(&clust.def);
    let mut scan = ScanAhead::default();
    // Whether the row under the cursor is still to be read.
    let mut is_next = false;
    srv.io
        .read_step(|io| {
            let mut n_leaves = 0;
            if !pcur.is_stored() {
                let leaf = BTR_SEARCH_LEAF;
                pcur.try_open_at_index_side(io, true, &clust.def, leaf)?;
            } else if pcur
                .try_restore_position(io, &clust.def, BTR_SEARCH_LEAF)?
                .is_some()
            {
                // Before the place of the record, which is gone.
                is_next = false;
            }
            let mut go_on = || loop {
                if !is_next {
                    if page_rec_is_supremum(pcur.rec()) {
                        if n_leaves == LEAVES_PER_TURN {
                            return Err(Stop::Turn);
                        }
                        n_leaves += 1;
                        let page = pcur.page();
                        scan.leaves(io, &srv.trx_sys, rt, 0, page, true);
                    }
                    if !pcur.try_move_to_next(io)? {
                        return Ok(());
                    }
                    is_next = true;
                }
                if let Some(rec) = held_user_rec(io, clust, &pcur)?
                    && !rec.is_deleted()
                {
                    let mut x = BtrExtern { io, index: &clust.def };
                    rows.push(try_row_build(rt, &rec, Some(&mut x))?);
                }
                is_next = false;
            };
            let r = go_on();
            if matches!(&r, Err(stop) if !matches!(stop, Stop::Failed(_))) {
                pcur.store_here(io, &clust.def)?;
            }
            r
        })
        .await?;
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
                .map(|i| cmp_dfield_dfield(&a.fields[i], &b.fields[i]))
                .find(|c| *c != 0)
                .unwrap_or(0)
        };
        let mut sorted: Vec<&DTuple> = entries.iter().collect();
        sorted.sort_by(|a, b| cmp(a, b).cmp(&0));
        let dup = sorted.windows(2).any(|w| {
            cmp(w[0], w[1]) == 0
                && !(0..n).any(|i| index.is_null(i, &w[0].fields[i]))
        });
        if dup {
            return Err(DbErr::DuplicateKey.into());
        }
    }
    for mut entry in entries {
        if trx.is_abandoned() {
            // The index is going to be undone.
            return Err(DbErr::Interrupted.into());
        }
        let mut rtx = RowTrx::new(trx, &srv.trx_sys, &srv.lock_sys, rt);
        rtx.page_split = srv.cfg.page_split;
        row_ins_index_entry(
            &srv.io,
            &mut rtx,
            index,
            &mut entry,
            None,
            &mut EntryStep::New,
        )
        .await?;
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
        // A new table must not get the space of a dropped one, either.
        let dropped =
            l.dropped_indexes(&g).await.map_err(crate::srv::dict_err)?;
        for i in dropped {
            self.fil.set_max_space_id_if_bigger(i.space);
        }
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
        let level = IsolationLevel::RepeatableRead;
        let trx = self.trx_sys.trx_begin(level).await?;
        let ops = SrvDdl::new(self, &trx).await?;
        let r = ops
            .ddl()
            .create_or_check_foreign_constraint_tables(&ops.dtrx)
            .await;
        if let Err(e) = r {
            warn!("creating SYS_FOREIGN failed: {e:?}");
            self.undo_internal(&trx, || {}).await;
            return Err(crate::srv::dict_err(e));
        }
        if let Err(e) = trx.commit().await {
            self.undo_internal(&trx, || {}).await;
            return Err(e);
        }
        self.queue_dropped_indexes(&trx, false);
        self.commit_log_write().await?;
        for t in self.dict.tables_lru() {
            self.refresh_row_table(t.id);
        }
        Ok(())
    }
}

/// The rollback of a dictionary transaction at the start, before the
/// dictionary is loaded: loads the table of an undo record by its id
/// (`dict_table_get_on_id` in `row_undo_ins_parse_undo_rec`).
///
/// When a record is reached, the DDL statements after it are undone and
/// those before it are not, so the system tables have the definition the
/// record was written with.
pub struct RecoveryUndoer<'a> {
    srv: &'a Srv,
    latch: &'a DictLatch,
    undo: RowUndoer,
}

impl<'a> RecoveryUndoer<'a> {
    /// For `srv`, whose exclusive dictionary latch is `latch`.
    pub fn new(srv: &'a Srv, latch: &'a DictLatch) -> Self {
        // Without the dictionary: `latch` covers the whole rollback.
        let undo = srv.adapters.row_env().undoer();
        RecoveryUndoer { srv, latch, undo }
    }

    /// Registers table `id` with the row layer. Without a row in
    /// SYS_TABLES there is nothing to undo; any other error ends the
    /// start, because the rows would become permanent (unless
    /// `force_recovery` is set).
    async fn load(&self, id: u64) -> Result<(), DbErr> {
        if self.srv.row_table(id).is_some() {
            return Ok(());
        }
        let g = self.latch.mutex_guard().ok_or(DbErr::Error)?;
        let l = self.srv.adapters.loader(&self.srv.dict);
        match l.table_get_on_id(g, id).await {
            Ok(_) => {
                self.srv.refresh_row_table(id);
                Ok(())
            }
            Err(e) if tree_is_freed(&l, id).await? => {
                // DROP frees the trees before the commit (#346).
                warn!("table {id} has a freed tree, not undone: {e:?}");
                Ok(())
            }
            Err(e) if self.srv.cfg.force_recovery > 0 => {
                warn!("cannot load table {id}, its rows stay: {e:?}");
                Ok(())
            }
            Err(e) => {
                error!("cannot load table {id} to undo its rows: {e:?}");
                Err(crate::srv::dict_err(e))
            }
        }
    }

    /// After the undo of a record of table `id`: a change of the system
    /// tables makes the loaded definitions stale.
    fn undone(&self, id: u64) {
        if DictSys::is_boot_table_id(id) {
            self.srv.forget_user_tables();
        }
    }
}

/// Whether an index of table `id` has no tree any more
/// (`PAGE_NO = FIL_NULL`), so that the table can't be loaded.
async fn tree_is_freed(
    l: &DictLoader<'_, DictAdapters, DictAdapters>,
    id: u64,
) -> Result<bool, DbErr> {
    let si = l.sys.table_check_if_in_cache(SYS_INDEXES.as_bytes());
    let si = si.ok_or(DbErr::Corruption)?;
    let clust = si.first_index().ok_or(DbErr::Corruption)?;
    let key = SysKey::Eq(id.to_be_bytes().to_vec());
    let rows = l.reader.scan(&si, clust, &key).await;
    let rows = rows.map_err(crate::srv::dict_err)?;
    for r in rows.iter().filter(|r| !r.deleted) {
        let row = SysIndexesRow::from_rec(r).map_err(crate::srv::dict_err)?;
        if row.page_no == FIL_NULL {
            return Ok(true);
        }
    }
    Ok(false)
}

impl RowUndo for RecoveryUndoer<'_> {
    async fn undo_insert(
        &mut self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        self.load(rec.pars.table_id).await?;
        self.undo.undo_insert(trx, rec).await?;
        self.undone(rec.pars.table_id);
        Ok(())
    }

    async fn undo_modify(
        &mut self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        self.load(rec.pars.table_id).await?;
        self.undo.undo_modify(trx, rec).await?;
        self.undone(rec.pars.table_id);
        Ok(())
    }
}

impl Srv {
    /// Takes every table but the ones of `dict_boot` out of the dictionary
    /// cache and the row layer. Only for the start, while no table is open.
    pub(crate) fn forget_user_tables(&self) {
        for t in self.dict.tables_lru() {
            if !DictSys::is_boot_table_id(t.id) {
                self.dict.table_remove_from_cache(t.id).ok();
                self.unregister_table(t.id);
            }
        }
    }
}

/// [`TableLoader`] of the row layer (foreign key checks, rollback and purge):
/// loads a table that is not cached under the dictionary mutex, as
/// `dict_table_get`.
pub struct AdapterTableLoader {
    /// The dictionary cache.
    pub sys: Arc<DictSys>,
    /// The system tables and tablespaces.
    pub adapters: Arc<DictAdapters>,
    /// Whether `force_recovery` is set.
    pub force_recovery: bool,
}

impl AdapterTableLoader {
    /// The dictionary mutex, unless the caller has it.
    async fn mutex(&self, held: bool) -> Option<DictMutexGuard> {
        if held { None } else { Some(self.sys.mutex_enter().await) }
    }
}

impl TableLoader for AdapterTableLoader {
    fn load<'a>(
        &'a self,
        held: Option<&'a DictMutexGuard>,
        name: &'a [u8],
    ) -> LoadFuture<'a> {
        Box::pin(async move {
            let own = self.mutex(held.is_some()).await;
            let g = held.or(own.as_ref()).ok_or(DbErr::Error)?;
            let mut l = self.adapters.loader(&self.sys);
            // As for a cursor ([`Srv::loader`]).
            l.force_recovery = self.force_recovery;
            match l.table_get(g, name, false).await {
                Err(e) if !e.is_damage() => Err(crate::srv::dict_err(e)),
                // A damaged definition counts as none.
                r => Ok(r.ok().flatten()),
            }
        })
    }

    /// As in the rollback at the start ([`RecoveryUndoer`]), a table counts as
    /// dropped if a DROP has freed a tree, or if it is damaged and
    /// `force_recovery` is set. Other errors, such as a failed read, may
    /// pass, so they are returned at every level.
    fn load_on_id<'a>(
        &'a self,
        held: Option<&'a DictMutexGuard>,
        id: u64,
    ) -> LoadFuture<'a> {
        Box::pin(async move {
            let own = self.mutex(held.is_some()).await;
            let g = held.or(own.as_ref()).ok_or(DbErr::Error)?;
            let l = self.adapters.loader(&self.sys);
            let e = match l.table_get_on_id(g, id).await {
                Ok(t) => return Ok(t),
                Err(e) => e,
            };
            if self.force_recovery && e.is_damage()
                || tree_is_freed(&l, id).await?
            {
                warn!("cannot load table {id}, taken for dropped: {e:?}");
                return Ok(None);
            }
            error!("cannot load table {id} to undo or purge its rows: {e:?}");
            Err(crate::srv::dict_err(e))
        })
    }

    fn reload<'a>(
        &'a self,
        g: &'a DictMutexGuard,
        undone: &'a [(u64, bool)],
    ) -> Pin<Box<dyn Future<Output = Result<(), DbErr>> + Send + 'a>> {
        Box::pin(async move {
            let mut l = self.adapters.loader(&self.sys);
            // As for a cursor ([`Srv::loader`]).
            l.force_recovery = self.force_recovery;
            l.reload_tables(g, undone).await.map_err(crate::srv::dict_err)
        })
    }

    fn delete_space<'a>(
        &'a self,
        space: SpaceId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            // A DROP of the same transaction may have deleted it already.
            if let Err(e) = self.adapters.delete_space(space).await
                && self.adapters.fil().loaded(space).is_some()
            {
                warn!("the file of space {space} is deleted later: {e:?}");
                self.sys.add_dropped_index(DroppedIndex {
                    id: 0,
                    table: None,
                    table_id: 0,
                    space,
                    directory: None,
                });
            }
        })
    }
}

impl Srv {
    /// After a commit of `trx`: queues the indexes that it has dropped, also
    /// with their tables, for [`Self::free_dropped_indexes`]. With `latched`,
    /// the caller holds the X dictionary latch, and they leave the cache now.
    /// Returns whether there are any.
    pub(crate) fn queue_dropped_indexes(
        &self,
        trx: &Trx,
        latched: bool,
    ) -> bool {
        let dropped = trx.take_dropped_indexes();
        let any = !dropped.is_empty();
        for index in dropped {
            if latched {
                self.forget_index(&index);
            }
            if index.space != 0 {
                self.adapters.set_space_dropped(index.space);
            }
            self.dict.add_dropped_index(index);
        }
        any
    }

    /// After a commit of `trx`: gives the files of the tables that it has
    /// created or renamed their names. The commit is in the log files first,
    /// so that no file has the name of a table that isn't there.
    pub(crate) async fn name_files(&self, trx: &Trx) -> Result<(), DbErr> {
        let mut tables = trx.take_changed_tables();
        tables.retain(|&id| {
            let t = self.dict.table_get_on_id_in_cache(id);
            t.is_some_and(|t| t.space != 0)
        });
        if !tables.is_empty() {
            self.log.flush_up_to(self.log.get_lsn()).await?;
            self.loader().restore_file_names(&tables).await;
        }
        Ok(())
    }

    /// Deletes the files of tables whose creation was not committed.
    pub(crate) async fn delete_left_files(&self) -> Result<(), DbErr> {
        let dir = self.cfg.data_dir();
        let files = find_ibd_files(&*self.backend, &dir, true).await;
        let mut files = files.map_err(|e| {
            error!("cannot look for files without a table: {e}");
            DbErr::IoError
        })?;
        files.retain(|f| ddl_file_space(f).is_some());
        if files.is_empty() {
            return Ok(());
        }
        let g = self.dict.mutex_enter().await;
        let used = self.loader().used_spaces(&g).await;
        let used = used.map_err(crate::srv::dict_err)?;
        let mut dirs = BTreeSet::new();
        for f in files {
            // What page 0 says counts, unless it was never written.
            let space = self.fil.space_get_by_name(&f.display().to_string());
            let known = space.is_some();
            let space = space.map(|s| s.id).or_else(|| ddl_file_space(&f));
            let Some(space) = space.filter(|s| !used.contains(s)) else {
                continue;
            };
            warn!("deleting {}, which has no table", f.display());
            if known {
                self.adapters.delete_tablespace(space).await;
            } else {
                self.fil.before_change().await?;
                dirs.extend(f.parent().map(Path::to_owned));
                if let Err(e) = self.backend.delete(f).await {
                    warn!("{e}");
                }
            }
        }
        // Before a new table gets the space of such a file. Should the file
        // come back after a power failure, it would look used.
        for dir in dirs {
            if let Err(e) = self.backend.sync_dir(dir).await {
                warn!("{e}");
            }
        }
        Ok(())
    }

    /// Takes `index`, or the whole table if that is dropped, out of the
    /// dictionary cache and the row layer. The caller holds the X dictionary
    /// latch.
    fn forget_index(&self, index: &DroppedIndex) {
        if let Some((t, _)) = self.dict.index_find_on_id(index.id) {
            // Not `t.dropped`: that drop may be a later one, which can still
            // be undone. Without the table, purge would skip its records.
            if index.table_id != 0 {
                self.forget_table(t.id);
                return;
            }
            self.dict.index_remove_from_cache(t.id, index.id).ok();
            self.refresh_row_table(t.id);
        }
    }

    /// Takes a dropped table out of the dictionary cache and the row layer.
    /// The caller holds the X dictionary latch.
    fn forget_table(&self, id: u64) {
        self.dict.table_remove_from_cache(id).ok();
        self.unregister_table(id);
    }

    /// Queues the dropped indexes that the last run of the engine has left.
    pub(crate) async fn queue_left_indexes(&self) -> Result<(), DbErr> {
        #[cfg(test)]
        if is_planted(Plant::LeftIndexesForgotten) {
            return Ok(());
        }
        let g = self.dict.mutex_enter().await;
        let left = self.loader().dropped_indexes(&g).await;
        for i in left.map_err(crate::srv::dict_err)? {
            let file = i.type_ & DICT_CLUSTERED != 0;
            self.dict.add_dropped_index(DroppedIndex {
                id: i.id,
                table: None,
                table_id: 0,
                space: if file { i.space } else { 0 },
                directory: i.is_directory().then_some(i.name),
            });
        }
        Ok(())
    }

    /// [`Self::free_dropped_indexes`] without a wait. If something fails, the
    /// background task tries again.
    pub(crate) async fn try_to_free_dropped_indexes(&self) {
        if let Err(e) = self.free_dropped_indexes(false).await {
            tracing::warn!("freeing a dropped index: {e:?}");
        }
    }

    /// Frees the trees of the queued indexes that no cursor may use any more.
    /// The others stay in the queue. An index that is still in the dictionary
    /// cache leaves it first, which waits for the X dictionary latch; without
    /// `may_wait`, it stays in the queue. Once a shutdown has begun, the wait
    /// ends with `Interrupted`.
    pub(crate) async fn free_dropped_indexes(
        &self,
        may_wait: bool,
    ) -> Result<(), DbErr> {
        let mut result = Ok(());
        let mut dropped = self.dict.take_dropped_indexes();
        // A directory goes after its files.
        dropped.sort_by_key(|i| i.directory.is_some());
        for index in dropped {
            if let Some(db) = &index.directory {
                let one = self.dict.freeing().await;
                let r = self.free_dropped_directory(db, Some(&index)).await;
                drop(one);
                match r {
                    Ok(true) => {}
                    Ok(false) => self.dict.add_dropped_index(index),
                    Err(e) => {
                        self.dict.add_dropped_index(index);
                        result = Err(e);
                    }
                }
                continue;
            }
            match self.free_dropped_index(&index, may_wait).await {
                Ok(true) => {}
                Ok(false) => self.dict.add_dropped_index(index),
                Err(DbErr::Corruption) => {
                    let id = index.id;
                    error!("the tree of the dropped index {id} is not its");
                }
                // The deletion of the file has begun, and the next start tries
                // it again. Before that, a later try can do it.
                Err(e)
                    if index.space != 0
                        && self.fil.loaded(index.space).is_none() =>
                {
                    let space = index.space;
                    error!("deleting the file of space {space}: {e:?}");
                }
                Err(e) => {
                    self.dict.add_dropped_index(index);
                    result = Err(e);
                }
            }
        }
        result
    }

    /// Rolls back `trx`, an internal transaction that has failed, unless it
    /// has ended. Nobody else can, so if this fails, too, it goes on in the
    /// background, and calls `undone` at the end. False then.
    pub(crate) async fn undo_internal(
        &self,
        trx: &Arc<Trx>,
        undone: impl FnOnce() + Send + 'static,
    ) -> bool {
        if trx.rollback(&mut self.row_env().undoer()).await.is_ok() {
            return true;
        }
        let (trx, env) = (trx.clone(), self.row_env().clone());
        self.trx_sys.spawn(async move {
            if trx.rollback_until_done(None, || env.undoer()).await.is_ok() {
                undone();
            }
        });
        false
    }

    /// [`Self::free_dropped_indexes`] for one of them. False if it has to
    /// wait.
    async fn free_dropped_index(
        &self,
        index: &DroppedIndex,
        may_wait: bool,
    ) -> Result<bool, DbErr> {
        if self.dict.index_get_if_in_cache(index.id).is_some() {
            if !may_wait {
                return Ok(false);
            }
            #[cfg(all(test, innodb_shuttle))]
            if crate::tests::test0shuttle::bug_is_planted(
                crate::api::api0shuttle_tests::FORGOTTEN_WITHOUT_LATCH,
            ) {
                self.forget_index(index);
            }
            let give_up = self.trx_sys.closing();
            let _latch = self.dict.lock_data_dictionary_or(give_up).await?;
            self.forget_index(index);
        }
        // Nobody can begin to use the index any more. A DROP INDEX had the
        // table lock, so that nobody has locks on its records.
        if index.is_in_use() {
            return Ok(false);
        }
        let _one = self.dict.freeing().await;
        if index.id == 0 {
            // Without a file, `Fil` has logged why it couldn't be deleted.
            let r = self.adapters.delete_space(index.space).await;
            r.map_err(crate::srv::dict_err)?;
            return Ok(self.fil.loaded(index.space).is_none());
        }
        // Those who waited for the DROP TABLE got their locks after it, and the
        // pages get new owners.
        if index.table_id != 0
            && !self.lock_sys.remove_all_on_table(index.table_id, true)
        {
            return Ok(false);
        }
        let file = self.fil.loaded(index.space).filter(|s| s.id != 0);
        let level = IsolationLevel::RepeatableRead;
        let trx = self.trx_sys.trx_begin(level).await?;
        // After a crash it is undone before the queue is filled again.
        trx.set_dict_operation(TrxDictOp::Index, 0);
        let ops = SrvDdl::new(self, &trx).await?;
        let r = ops.ddl().free_dropped_index(&ops.dtrx, index.id).await;
        let r = match r {
            Ok(()) => trx.commit().await,
            Err(e) => Err(crate::srv::dict_err(e)),
        };
        // Also after an error: the file may be gone, and the next try doesn't
        // know its name any more.
        if let Some(file) = file {
            self.name_file_again(&file.name).await;
        }
        if r.is_err() {
            // The next try has to wait until this one is undone.
            let (dict, i) = (self.dict.clone(), index.clone());
            let again = move || dict.add_dropped_index(i);
            if !self.undo_internal(&trx, again).await {
                return Ok(true);
            }
        }
        r?;
        Ok(true)
    }

    /// [`DictDdl::free_dropped_directory`] in a transaction of its own.
    /// Deletes the directory only for a `queued` one. False if that has to
    /// wait.
    ///
    /// [`DictDdl::free_dropped_directory`]: crate::dict::dict0ddl::DictDdl::free_dropped_directory
    async fn free_dropped_directory(
        &self,
        db: &DictName,
        queued: Option<&DroppedIndex>,
    ) -> Result<bool, DbErr> {
        let level = IsolationLevel::RepeatableRead;
        let trx = self.trx_sys.trx_begin(level).await?;
        trx.set_dict_operation(TrxDictOp::Index, 0);
        let ops = SrvDdl::new(self, &trx).await?;
        let is_active = |id| self.trx_sys.trx_is_active(id);
        let r = ops
            .ddl()
            .free_dropped_directory(&ops.dtrx, db, queued.is_some(), is_active)
            .await;
        let r = match r {
            Ok(done) => trx.commit().await.map(|_| done),
            Err(e) => Err(crate::srv::dict_err(e)),
        };
        if r.is_err() {
            // As in `free_dropped_index`.
            let (dict, i) = (self.dict.clone(), queued.cloned());
            let again =
                move || i.into_iter().for_each(|i| dict.add_dropped_index(i));
            if !self.undo_internal(&trx, again).await && queued.is_some() {
                return Ok(true);
            }
        }
        r
    }

    /// Creates the directory of database `name`. If the database was dropped
    /// before, its directory stays now, also after a crash. The caller sees
    /// to it that this ends.
    pub(crate) async fn create_directory(
        &self,
        name: &str,
    ) -> Result<bool, DbErr> {
        let db = DictName::from(format!("{name}/").as_bytes());
        let _one = self.dict.freeing().await;
        let left = self.loader().has_dropped_directory(&db).await;
        if left.map_err(crate::srv::dict_err)? {
            self.free_dropped_directory(&db, None).await?;
        }
        // Others may have deleted the row, too.
        self.log.flush_up_to(self.log.get_lsn()).await?;
        Ok(self.adapters.mkdir(name).await)
    }

    /// File `path` of a dropped table is gone. A new table may have been
    /// waiting for its name.
    async fn name_file_again(&self, path: &str) {
        let name = self.fil.table_name_of(path);
        let table = self.dict.table_check_if_in_cache(name.as_bytes());
        // If it isn't committed yet, its commit does this.
        if let Some(t) = table
            && !self.trx_sys.trx_is_active(t.shared.ddl_trx())
            && self.log.flush_up_to(self.log.get_lsn()).await.is_ok()
        {
            self.loader().restore_file_names(&[t.id]).await;
        }
    }
}
