//! Loading table definitions from the system tables (`dict/dict0load.c`).
//!
//! The loader reads the system tables through [`SysTableReader`], a scan
//! of one index of a system table by its first field. The production
//! reader is [`crate::dict::dict0adapt::DictAdapters`], a B-tree cursor
//! (`btr_pcur_open_on_user_rec` and `btr_pcur_move_to_next_user_rec`)
//! under a mini-transaction.
//! [`crate::dict::dict0sysmem::MemSysTables`] is an in-memory
//! implementation and [`crate::dict::dict0sysmem::PageSysTableReader`]
//! reads the index pages of a tablespace image.
//!
//! As in 1.0.6, every loader function runs with `dict_sys->mutex` held;
//! the functions take the [`DictMutexGuard`] as proof.
//!
//! Where 1.0.6 asserts on an inconsistent dictionary (`ut_a`), the loader
//! returns `DB_CORRUPTION`.

use std::{collections::HashSet, future::Future, pin::Pin, sync::Arc};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};

use crate::{
    data::data0types::DATA_N_SYS_COLS,
    dict::{
        dict0boot::{
            DICT_HDR_FIRST_ID, SYS_FOREIGN, SYS_FOREIGN_COLS, SYS_INDEXES,
            SYS_TABLES,
        },
        dict0dict::{DictMutexGuard, DictSys},
        dict0err::{DictErr, DictResult},
        dict0mem::{
            DICT_CLUSTERED, DICT_TF2_SHIFT, DICT_TF2_TEMPORARY,
            DROPPED_INDEX_TABLE_ID, DictForeign, DictIndex, DictName,
            DictTable, FIL_NULL,
        },
        dict0rec::{
            SysColumnsRow, SysFieldsRow, SysForeignColsRow, SysForeignRow,
            SysIndexesRow, SysRec, SysTablesRow,
        },
    },
    innodb::innodb0types::SpaceId,
};

/// Which records of an index a [`SysTableReader`] scan returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SysKey {
    /// The records whose first field equals these bytes.
    Eq(Vec<u8>),
    /// The records whose first field starts with these bytes.
    Prefix(Vec<u8>),
}

impl SysKey {
    /// Whether the first field `field` matches.
    pub fn matches(&self, field: Option<&[u8]>) -> bool {
        match (self, field) {
            (SysKey::Eq(k), Some(f)) => f == k.as_slice(),
            (SysKey::Prefix(k), Some(f)) => f.starts_with(k),
            (_, None) => false,
        }
    }
}

/// Read access to the system tables.
pub trait SysTableReader: Send + Sync {
    /// The records of `index`, an index of system table `table`, that
    /// match `key`, in index order, delete-marked records included (the
    /// loader skips them where 1.0.6 does). The index is located by
    /// `index.space` / `index.page`.
    fn scan(
        &self,
        table: &DictTable,
        index: &DictIndex,
        key: &SysKey,
    ) -> impl Future<Output = DictResult<Vec<SysRec>>> + Send;
}

/// Checks that the tablespace of a table is available
/// (`fil_space_for_table_exists_in_mem`, then
/// `fil_open_single_table_tablespace`).
/// [`crate::dict::dict0adapt::DictAdapters`] implements it over the
/// tablespace registry.
pub trait DictFil: Send + Sync {
    /// Whether space `space` of table `name` exists or could be opened. An
    /// error if that is not known, because its file could not be read.
    fn space_for_table_exists(
        &self,
        space: SpaceId,
        name: &DictName,
        temporary: bool,
    ) -> impl Future<Output = DictResult<bool>> + Send;

    /// The name of the table for which the file of `space` is named.
    fn table_name_of_file(&self, _space: SpaceId) -> Option<DictName> {
        None
    }

    /// Gives the file of each space the name of its table (space id and
    /// name), if it has another one: after the commit of a CREATE TABLE or
    /// RENAME, or if an older version undid a rename. If a file that belongs
    /// to no table has the name, that one keeps it, and the table works all
    /// the same. Not in 1.0.6.
    fn restore_file_names(
        &self,
        _tables: Vec<(SpaceId, DictName)>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// The table of space `space` is dropped, and its file is still to be
    /// deleted.
    fn set_space_dropped(&self, _space: SpaceId) {}
}

/// A [`DictFil`] that reports every tablespace as available.
#[derive(Clone, Copy, Debug, Default)]
pub struct AssumeSpacesExist;

impl DictFil for AssumeSpacesExist {
    async fn space_for_table_exists(
        &self,
        _space: SpaceId,
        _name: &DictName,
        _temporary: bool,
    ) -> DictResult<bool> {
        Ok(true)
    }
}

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The dictionary loader.
pub struct DictLoader<'a, R, F = AssumeSpacesExist> {
    pub sys: &'a DictSys,
    pub reader: &'a R,
    pub fil: &'a F,
    /// `srv_force_recovery != IB_RECOVERY_DEFAULT`: keep a table whose
    /// indexes failed to load (to dump its clustered index).
    pub force_recovery: bool,
}

fn sys_table(sys: &DictSys, name: &str) -> DictResult<Arc<DictTable>> {
    sys.table_check_if_in_cache(name.as_bytes()).ok_or(DictErr::Corruption)
}

fn clust(table: &DictTable) -> DictResult<&DictIndex> {
    table.first_index().map(|i| &**i).ok_or(DictErr::Corruption)
}

impl<'a, R: SysTableReader, F: DictFil> DictLoader<'a, R, F> {
    /// A loader over `reader`.
    pub fn new(sys: &'a DictSys, reader: &'a R, fil: &'a F) -> Self {
        DictLoader { sys, reader, fil, force_recovery: false }
    }

    /// `dict_load_sys_table`: loads the indexes of a boot table that are
    /// not hard-coded in `dict_boot`.
    pub async fn load_sys_table(
        &self,
        g: &DictMutexGuard,
        name: &str,
    ) -> DictResult<()> {
        let table = sys_table(self.sys, name)?;
        self.load_indexes(g, &table).await
    }

    /// `dict_table_get_low`: the cached table called `name`, or the table
    /// loaded from the system tables. `Ok(None)` if there is no such
    /// table.
    pub fn table_get_low<'s>(
        &'s self,
        g: &'s DictMutexGuard,
        name: &'s [u8],
    ) -> BoxFut<'s, DictResult<Option<Arc<DictTable>>>> {
        Box::pin(async move {
            if let Some(t) = self.sys.table_check_if_in_cache(name) {
                return Ok(Some(t));
            }
            self.load_table(g, name).await
        })
    }

    /// `dict_table_get`: [`Self::table_get_low`], and with `inc_count`
    /// one more open handle.
    pub async fn table_get(
        &self,
        g: &DictMutexGuard,
        name: &[u8],
        inc_count: bool,
    ) -> DictResult<Option<Arc<DictTable>>> {
        let t = self.table_get_low(g, name).await?;
        if let Some(t) = &t
            && inc_count
        {
            self.sys.table_increment_handle_count(t);
        }
        Ok(t)
    }

    /// `dict_table_get_on_id`: the cached table with id `id`, or the
    /// table loaded through SYS_TABLES.ID_IND.
    pub async fn table_get_on_id(
        &self,
        g: &DictMutexGuard,
        id: u64,
    ) -> DictResult<Option<Arc<DictTable>>> {
        if let Some(t) = self.sys.table_get_on_id_in_cache(id) {
            return Ok(Some(t));
        }
        if DictSys::is_boot_table_id(id) {
            return Ok(None);
        }
        self.load_table_on_id(g, id).await
    }

    /// `dict_load_table`: loads the definition of table `name` into the
    /// cache. `Ok(None)` if there is no (valid) SYS_TABLES row. If the
    /// indexes cannot be loaded, the table is removed from the cache and
    /// the error is returned (1.0.6 returns NULL), unless
    /// `force_recovery`. Errors loading the foreign keys are ignored, as
    /// in 1.0.6, if they say that a constraint is damaged
    /// ([`Self::check_constraints`]).
    pub async fn load_table(
        &self,
        g: &DictMutexGuard,
        name: &[u8],
    ) -> DictResult<Option<Arc<DictTable>>> {
        let sys_tables = sys_table(self.sys, SYS_TABLES)?;
        let recs = self
            .reader
            .scan(&sys_tables, clust(&sys_tables)?, &SysKey::Eq(name.to_vec()))
            .await?;
        let Some(rec) = recs.first() else { return Ok(None) };
        if rec.deleted {
            return Ok(None);
        }
        let row = SysTablesRow::from_rec(rec)?;
        if row.name.as_bytes() != name {
            return Ok(None);
        }
        // Another transaction has dropped or renamed the table, and its
        // rollback is not finished: its rows may be back only in part.
        if self.sys.table_being_loaded(g, row.id).is_some() {
            return Ok(None);
        }
        // "has unknown type": not loadable.
        let Some(flags) = row.table_flags() else { return Ok(None) };
        let mut table = DictTable::new(
            row.name.clone(),
            row.space,
            row.n_user_cols(),
            flags,
        );
        table.id = row.id;
        if row.space != 0 {
            let temporary =
                (flags >> DICT_TF2_SHIFT) & DICT_TF2_TEMPORARY != 0;
            table.ibd_file_missing =
                !self.space_exists(row.space, &table.name, temporary).await?;
        }
        self.load_columns(g, &mut table).await?;
        let (table, loading) = self.sys.table_add_loading(g, table)?;
        match self.load_indexes(g, &table).await {
            Ok(()) => {
                let r = self.load_foreigns(g, name, true).await;
                self.check_constraints(&table.name, r)?;
            }
            Err(e) if !self.force_recovery => return Err(e),
            Err(_) => {}
        }
        loading.finish();
        Ok(self.sys.table_get_on_id_in_cache(table.id))
    }

    /// [`DictFil::space_for_table_exists`]. With `force_recovery`, a table
    /// whose file can't be read is loaded like one without a file.
    async fn space_exists(
        &self,
        space: SpaceId,
        name: &DictName,
        temporary: bool,
    ) -> DictResult<bool> {
        match self.fil.space_for_table_exists(space, name, temporary).await {
            Err(_) if self.force_recovery => Ok(false),
            r => r,
        }
    }

    /// `dict_load_columns`.
    async fn load_columns(
        &self,
        _g: &DictMutexGuard,
        table: &mut DictTable,
    ) -> DictResult<()> {
        let sys_columns =
            sys_table(self.sys, crate::dict::dict0boot::SYS_COLUMNS)?;
        let key = SysKey::Eq(table.id.to_be_bytes().to_vec());
        let recs =
            self.reader.scan(&sys_columns, clust(&sys_columns)?, &key).await?;
        let n = table.n_cols() - DATA_N_SYS_COLS;
        for i in 0..n {
            let rec = recs.get(i).ok_or(DictErr::Corruption)?;
            if rec.deleted {
                return Err(DictErr::Corruption);
            }
            let row = SysColumnsRow::from_rec(rec)?;
            if row.table_id != table.id || row.pos as usize != i {
                return Err(DictErr::Corruption);
            }
            table.add_col(
                row.name.clone(),
                row.mtype,
                row.loaded_prtype(),
                row.len,
            );
        }
        Ok(())
    }

    /// `dict_load_indexes`: loads the indexes of cached table `table`.
    async fn load_indexes(
        &self,
        g: &DictMutexGuard,
        table: &DictTable,
    ) -> DictResult<()> {
        let is_sys_table = table.id < DICT_HDR_FIRST_ID;
        let sys_indexes =
            sys_table(self.sys, crate::dict::dict0boot::SYS_INDEXES)?;
        let key = SysKey::Eq(table.id.to_be_bytes().to_vec());
        let recs =
            self.reader.scan(&sys_indexes, clust(&sys_indexes)?, &key).await?;
        for rec in &recs {
            if rec.deleted {
                continue;
            }
            let row = SysIndexesRow::from_rec(rec)?;
            let is_clust = row.type_ & DICT_CLUSTERED != 0;
            self.sys.check_index_type(row.type_)?;
            if row.page_no == FIL_NULL {
                // The index tree has been freed.
                return Err(DictErr::Corruption);
            } else if !is_clust
                && self
                    .sys
                    .table_being_loaded(g, table.id)
                    .and_then(|t| t.first_index().cloned())
                    .is_none()
            {
                // The first index is not clustered.
                return Err(DictErr::Corruption);
            } else if is_sys_table
                && (is_clust
                    || (table.name == SYS_TABLES && row.name == "ID_IND"))
            {
                // Created by dict_boot.
            } else {
                let mut index = DictIndex::new_proto(
                    table.name.clone(),
                    row.name.clone(),
                    row.space,
                    row.type_,
                    row.n_fields as usize,
                );
                index.id = row.id;
                self.load_fields(g, &mut index).await?;
                self.sys.index_add_to_cache(
                    table.id,
                    index,
                    row.page_no,
                    false,
                )?;
            }
        }
        Ok(())
    }

    /// `dict_load_fields`: the fields of prototype `index`. A
    /// delete-marked record is skipped but still takes a field number, as
    /// in 1.0.6.
    async fn load_fields(
        &self,
        _g: &DictMutexGuard,
        index: &mut DictIndex,
    ) -> DictResult<()> {
        let sys_fields =
            sys_table(self.sys, crate::dict::dict0boot::SYS_FIELDS)?;
        let key = SysKey::Eq(index.id.to_be_bytes().to_vec());
        let recs =
            self.reader.scan(&sys_fields, clust(&sys_fields)?, &key).await?;
        for i in 0..index.n_fields {
            let rec = recs.get(i).ok_or(DictErr::Corruption)?;
            if rec.deleted {
                continue;
            }
            let row = SysFieldsRow::from_rec(rec)?;
            let (_, prefix_len) =
                row.decode_pos(i).ok_or(DictErr::Corruption)?;
            index.add_field(row.col_name.clone(), prefix_len);
        }
        Ok(())
    }

    /// Loads the cached tables `ids` again, after their rows in the system
    /// tables were undone. The new definitions, with their constraints,
    /// appear all at once. A table without a row, or with a damaged definition,
    /// is no longer cached.
    ///
    /// If a definition can't be read, the cache stays as it is, and the caller
    /// has to try again before it gives back its locks. Otherwise the other
    /// table of a constraint would be used without it. With `force_recovery`
    /// this is only a warning.
    ///
    /// Of each table, `undone` has the id and whether the transaction has
    /// created or renamed it before, which it can still undo. The file of such
    /// a table keeps its name until the commit.
    pub async fn reload_tables(
        &self,
        g: &DictMutexGuard,
        undone: &[(u64, bool)],
    ) -> DictResult<()> {
        let ids: Vec<u64> = undone.iter().map(|(id, _)| *id).collect();
        let (copy, others) = self.sys.copy_without(&ids);
        let l = DictLoader { sys: &copy, ..*self };
        for &id in &ids {
            if let Err(e) = l.table_get_on_id(g, id).await {
                tracing::warn!("cannot load table {id} again: {e:?}");
                if !e.is_damage() && !self.force_recovery {
                    return Err(e);
                }
            }
        }
        // Constraints whose other table is gone stay with these.
        for name in others {
            let r = l.load_foreigns(g, name.as_bytes(), true).await;
            self.check_constraints(&name, r)?;
        }
        #[cfg(test)]
        if is_planted(Plant::ConstraintNotReloaded) {
            for t in
                ids.iter().filter_map(|id| copy.table_get_on_id_in_cache(*id))
            {
                for f in t.foreign_list.iter().chain(&t.referenced_list) {
                    copy.foreign_remove_from_cache(f.as_bytes());
                }
            }
        }
        self.sys.publish(copy, &ids);
        let committed = undone.iter().filter(|(_, hidden)| !hidden);
        let committed: Vec<u64> = committed.map(|(id, _)| *id).collect();
        self.restore_file_names(&committed).await;
        Ok(())
    }

    /// [`DictFil::restore_file_names`] for the cached tables `ids`, whose
    /// definitions were committed or undone. If another transaction renames
    /// one of them meanwhile, the end of that one comes later and corrects
    /// it.
    pub async fn restore_file_names(&self, ids: &[u64]) {
        let _names = self.sys.file_names().await;
        let tables = ids
            .iter()
            .filter_map(|&id| self.sys.table_get_on_id_in_cache(id))
            .filter(|t| !t.dropped)
            .map(|t| (t.space, t.name.clone()))
            .collect();
        #[cfg(test)]
        if is_planted(Plant::NewFileNameLeft) {
            return;
        }
        self.fil.restore_file_names(tables).await;
    }

    /// `r` is the result of [`Self::load_foreigns`] for `table`. A damaged
    /// constraint, or one whose other table can't be loaded, is left out, as
    /// in 1.0.6. Any other error is returned, or the table would be used
    /// without its constraints; with `force_recovery` it is only a warning.
    fn check_constraints(
        &self,
        table: &DictName,
        r: DictResult<()>,
    ) -> DictResult<()> {
        match r {
            Err(e) if !e.is_damage() => {
                if !self.force_recovery {
                    return Err(e);
                }
                tracing::warn!(
                    "table {table} is used without its constraints: {e:?}"
                );
            }
            _ => {}
        }
        Ok(())
    }

    /// The spaces of all rows of SYS_TABLES and SYS_INDEXES, also of tables
    /// that can't be loaded and of dropped indexes.
    pub async fn used_spaces(
        &self,
        _g: &DictMutexGuard,
    ) -> DictResult<HashSet<SpaceId>> {
        let all = SysKey::Prefix(Vec::new());
        let st = sys_table(self.sys, SYS_TABLES)?;
        let si = sys_table(self.sys, SYS_INDEXES)?;
        let mut spaces = HashSet::new();
        for rec in self.reader.scan(&st, clust(&st)?, &all).await? {
            spaces.insert(SysTablesRow::from_rec(&rec)?.space);
        }
        for rec in self.reader.scan(&si, clust(&si)?, &all).await? {
            spaces.insert(SysIndexesRow::from_rec(&rec)?.space);
        }
        Ok(spaces)
    }

    /// `dict_load_table_on_id`: looks the name up in SYS_TABLES.ID_IND
    /// and loads the table. 1.0.6 looks only at the first entry, and so
    /// finds no table if that is an old name, which purge has not removed
    /// yet.
    pub async fn load_table_on_id(
        &self,
        g: &DictMutexGuard,
        id: u64,
    ) -> DictResult<Option<Arc<DictTable>>> {
        let sys_tables = sys_table(self.sys, SYS_TABLES)?;
        let id_ind = sys_tables.indexes.get(1).ok_or(DictErr::Corruption)?;
        let recs = self
            .reader
            .scan(&sys_tables, id_ind, &SysKey::Eq(id.to_be_bytes().to_vec()))
            .await?;
        let Some(rec) = recs.iter().find(|r| !r.deleted) else {
            return Ok(None);
        };
        let name = rec.field(1)?.to_vec();
        self.load_table(g, &name).await
    }

    /// `dict_get_first_table_name_in_db`: the first table (in name order)
    /// whose name starts with `db` (a database name ending in `/`).
    pub async fn get_first_table_name_in_db(
        &self,
        _g: &DictMutexGuard,
        db: &[u8],
    ) -> DictResult<Option<DictName>> {
        let sys_tables = sys_table(self.sys, SYS_TABLES)?;
        let recs = self
            .reader
            .scan(
                &sys_tables,
                clust(&sys_tables)?,
                &SysKey::Prefix(db.to_vec()),
            )
            .await?;
        recs.iter().find(|r| !r.deleted).map(|r| r.name(0)).transpose()
    }

    /// The rows of the dropped indexes whose trees are still to be freed.
    pub async fn dropped_indexes(
        &self,
        _g: &DictMutexGuard,
    ) -> DictResult<Vec<SysIndexesRow>> {
        self.dropped_rows().await
    }

    /// Whether the directory of database `db`, which ends in `/`, is still to
    /// be deleted.
    pub async fn has_dropped_directory(
        &self,
        db: &DictName,
    ) -> DictResult<bool> {
        let rows = self.dropped_rows().await?;
        Ok(rows.iter().any(|r| r.is_directory() && r.name == *db))
    }

    async fn dropped_rows(&self) -> DictResult<Vec<SysIndexesRow>> {
        let si = sys_table(self.sys, SYS_INDEXES)?;
        let key = DROPPED_INDEX_TABLE_ID.to_be_bytes().to_vec();
        let recs =
            self.reader.scan(&si, clust(&si)?, &SysKey::Eq(key)).await?;
        let rows = recs.iter().filter(|r| !r.deleted);
        rows.map(SysIndexesRow::from_rec).collect()
    }

    /// `dict_check_tablespaces_and_store_max_id`: the highest space id
    /// in SYS_TABLES, for `fil_set_max_space_id_if_bigger`, read from the
    /// rows themselves (a table that cannot be loaded still owns its
    /// space id), and the tables (not temporary ones) whose tablespace
    /// does not exist. Rows of an unknown type are skipped, as in 1.0.6.
    /// Also restores the names of the files, unless `force_recovery` is set
    /// ([`DictFil::restore_file_names`]).
    pub async fn check_tablespaces_and_store_max_id(
        &self,
        g: &DictMutexGuard,
    ) -> DictResult<(SpaceId, Vec<DictName>)> {
        let sys_tables = sys_table(self.sys, SYS_TABLES)?;
        let recs = self
            .reader
            .scan(
                &sys_tables,
                clust(&sys_tables)?,
                &SysKey::Prefix(Vec::new()),
            )
            .await?;
        let mut max = 0;
        let mut missing = Vec::new();
        let mut found = Vec::new();
        for rec in recs.iter().filter(|r| !r.deleted) {
            let row = SysTablesRow::from_rec(rec)?;
            if row.table_flags().is_none() || row.space == 0 {
                continue;
            }
            max = max.max(row.space);
            // MIX_LEN holds DICT_TF2 only for COMPACT rows.
            let temporary = row.n_cols & 0x8000_0000 != 0
                && row.mix_len & DICT_TF2_TEMPORARY != 0;
            if self.space_exists(row.space, &row.name, temporary).await? {
                found.push((row.space, row.name));
            } else if !temporary {
                missing.push(row.name);
            }
        }
        // What is left to do for a dropped table must not hit a new one.
        for row in self.dropped_indexes(g).await? {
            max = max.max(row.space);
            // The row of another index can name the file of a table of now.
            if row.space != 0 && row.type_ & DICT_CLUSTERED != 0 {
                self.fil.set_space_dropped(row.space);
            }
        }
        if !self.force_recovery {
            self.fil.restore_file_names(found).await;
        }
        Ok((max, missing))
    }

    /// The names of all tables in SYS_TABLES, in name order
    /// (`ib_schema_tables_iterate`).
    pub async fn table_names(
        &self,
        _g: &DictMutexGuard,
    ) -> DictResult<Vec<DictName>> {
        let sys_tables = sys_table(self.sys, SYS_TABLES)?;
        let recs = self
            .reader
            .scan(
                &sys_tables,
                clust(&sys_tables)?,
                &SysKey::Prefix(Vec::new()),
            )
            .await?;
        recs.iter().filter(|r| !r.deleted).map(|r| r.name(0)).collect()
    }

    /// The ids of all tables in SYS_TABLES, whether or not they can be loaded.
    pub async fn table_ids(
        &self,
        _g: &DictMutexGuard,
    ) -> DictResult<Vec<u64>> {
        let sys_tables = sys_table(self.sys, SYS_TABLES)?;
        let all = SysKey::Prefix(Vec::new());
        let recs =
            self.reader.scan(&sys_tables, clust(&sys_tables)?, &all).await?;
        recs.iter()
            .filter(|r| !r.deleted)
            .map(|r| Ok(SysTablesRow::from_rec(r)?.id))
            .collect()
    }

    /// `dict_load_foreigns`: loads the foreign key constraints in which
    /// table `table_name` is the foreign or the referenced table, through
    /// SYS_FOREIGN.FOR_IND and REF_IND. Fails with `DB_ERROR` if there is
    /// no SYS_FOREIGN. A damaged constraint is left out, and its error is
    /// returned at the end; 1.0.6 stops there. `check_charsets`: the charsets
    /// of the constraint columns must match (see [`DictSys::foreign_add_to_cache`]).
    pub async fn load_foreigns(
        &self,
        g: &DictMutexGuard,
        table_name: &[u8],
        check_charsets: bool,
    ) -> DictResult<()> {
        let Some(sys_foreign) =
            self.table_get_low(g, SYS_FOREIGN.as_bytes()).await?
        else {
            return Err(DictErr::Error);
        };
        if sys_foreign.is_comp() {
            return Err(DictErr::Corruption);
        }
        let mut result = Ok(());
        for sec in sys_foreign.indexes.iter().skip(1) {
            let recs = self
                .scan_foreign(
                    &sys_foreign,
                    sec,
                    &SysKey::Eq(table_name.to_vec()),
                )
                .await?;
            for rec in &recs {
                if rec.deleted {
                    continue;
                }
                let id = rec.field(1)?.to_vec();
                match self.load_foreign(g, &id, check_charsets).await {
                    // The others are still needed.
                    Err(e) if e.is_damage() => result = result.and(Err(e)),
                    r => r?,
                }
            }
        }
        result
    }

    /// The records of SYS_FOREIGN or SYS_FOREIGN_COLS for `key`.
    async fn scan_foreign(
        &self,
        table: &DictTable,
        index: &DictIndex,
        key: &SysKey,
    ) -> DictResult<Vec<SysRec>> {
        let r = self.reader.scan(table, index, key).await;
        r.map_err(|e| match e {
            DictErr::Corruption => DictErr::DamagedPage,
            e => e,
        })
    }

    /// `dict_load_foreign`: loads constraint `id` and adds it to the
    /// cache, loading its foreign table first.
    async fn load_foreign(
        &self,
        g: &DictMutexGuard,
        id: &[u8],
        check_charsets: bool,
    ) -> DictResult<()> {
        let sys_foreign = sys_table(self.sys, SYS_FOREIGN)?;
        let recs = self
            .scan_foreign(
                &sys_foreign,
                clust(&sys_foreign)?,
                &SysKey::Eq(id.to_vec()),
            )
            .await?;
        let Some(rec) = recs.first() else { return Err(DictErr::Error) };
        if rec.deleted {
            return Err(DictErr::Error);
        }
        let row = SysForeignRow::from_rec(rec)?;
        let n_fields = row.n_fields();
        let mut foreign = DictForeign {
            id: row.id.clone(),
            n_fields,
            type_: row.type_(),
            foreign_table_name: row.for_name.clone(),
            foreign_col_names: Vec::with_capacity(n_fields),
            referenced_table_name: row.ref_name.clone(),
            referenced_col_names: Vec::with_capacity(n_fields),
            foreign_index: None,
            referenced_index: None,
        };
        // dict_load_foreign_cols (`dict_table_get_low`: loaded if it is not
        // in the cache yet).
        let sys_cols = self
            .table_get_low(g, SYS_FOREIGN_COLS.as_bytes())
            .await?
            .ok_or(DictErr::Corruption)?;
        let recs = self
            .scan_foreign(
                &sys_cols,
                clust(&sys_cols)?,
                &SysKey::Eq(id.to_vec()),
            )
            .await?;
        for i in 0..n_fields {
            let rec = recs.get(i).ok_or(DictErr::Corruption)?;
            if rec.deleted {
                return Err(DictErr::Corruption);
            }
            let c = SysForeignColsRow::from_rec(rec)?;
            if c.pos as usize != i {
                return Err(DictErr::Corruption);
            }
            foreign.foreign_col_names.push(c.for_col_name);
            foreign.referenced_col_names.push(c.ref_col_name);
        }
        // Load the foreign table so that the constraint can be linked to
        // its index.
        let for_name = foreign.foreign_table_name.as_bytes().to_vec();
        self.table_get_low(g, &for_name).await?;
        self.sys.foreign_add_to_cache(foreign, check_charsets)
    }
}
