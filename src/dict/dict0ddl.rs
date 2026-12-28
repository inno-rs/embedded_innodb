//! DROP, RENAME and TRUNCATE (`ddl/ddl0ddl.c`), as direct row operations
//! on the system tables instead of the internal SQL procedures of 1.0.6
//! (`DROP_TABLE_PROC`, `DROP_INDEX_PROC`, `RENAME_TABLE`,
//! `RENAME_CONSTRAINT_IDS`, `RENUMBER_TABLESPACE_PROC`,
//! `DROP_ALL_FOREIGN_KEYS_PROC`). The rows written are those the
//! procedures write.
//!
//! As in 1.0.6, freeing an index tree is not undoable: it writes
//! `PAGE_NO = FIL_NULL` in place (`dict_drop_index_tree`). So the drops and
//! TRUNCATE leave the trees and files to [`DictDdl::free_dropped_index`], after
//! the commit.

use std::sync::Arc;

use tracing::{error, warn};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    api::api0shuttle_tests::CHANGE_OVERLOOKED,
    tests::{test0shuttle::bug_is_planted, test0shuttle_disk::pause},
};
use crate::{
    dict::{
        dict0boot::{
            DictHdrId, DictHeaderOps, SYS_COLUMNS, SYS_FIELDS, SYS_FOREIGN,
            SYS_FOREIGN_COLS, SYS_INDEXES, SYS_TABLES,
        },
        dict0crea::{
            BtreeOps, DdlFil, DictDdl, DictTrx, SysTableWriter, key_of,
        },
        dict0dict::{DictLatch, DictMutexGuard, DroppedIndex},
        dict0err::{DictErr, DictResult},
        dict0load::SysKey,
        dict0mem::{
            DICT_CLUSTERED, DICT_TF2_TEMPORARY, DROPPED_INDEX_TABLE_ID,
            DictName, DictTable, FIL_NULL, TEMP_INDEX_PREFIX,
            dict_tables_have_same_db,
        },
        dict0rec::{
            SysCols, SysColumnsRow, SysFieldsRow, SysForeignColsRow,
            SysForeignRow, SysIndexesRow, SysRec, SysTablesRow,
        },
    },
    fil::fil0fil::ddl_file_name,
    innodb::innodb0types::SpaceId,
    trx::{trx0changes::Changes, trx0types::TrxDictOp},
};

/// The new id of constraint `id` when its table `old` is renamed `new`,
/// as `RENAME_CONSTRAINT_IDS` computes it; `None` for an id without `/`
/// (a pre-4.0.18 id, unchanged).
pub fn renamed_constraint_id(
    id: &[u8],
    old: &[u8],
    new: &[u8],
) -> Option<Vec<u8>> {
    if !id.contains(&b'/') {
        return None;
    }
    let mut prefix = old.to_vec();
    prefix.extend_from_slice(b"_ibfk_");
    let contains = id.windows(prefix.len()).any(|w| w == prefix.as_slice());
    let mut v;
    if contains {
        // CONCAT(new, SUBSTR(id, LENGTH(old), ...))
        v = new.to_vec();
        v.extend_from_slice(id.get(old.len()..).unwrap_or_default());
    } else {
        // CONCAT(new_db, SUBSTR(id, old_db_len, ...)): the '/' and the
        // rest of the id.
        let old_db = old.iter().position(|&b| b == b'/').unwrap_or(0);
        let new_db = new.iter().position(|&b| b == b'/').unwrap_or(0);
        v = new[..new_db].to_vec();
        v.extend_from_slice(id.get(old_db..).unwrap_or_default());
    }
    Some(v)
}

impl<W, B, H, F> DictDdl<'_, W, B, H, F>
where
    W: SysTableWriter,
    B: BtreeOps,
    H: DictHeaderOps,
    F: DdlFil,
{
    /// `dict_drop_index_tree` for SYS_INDEXES record `rec`: frees the tree
    /// and writes `PAGE_NO = FIL_NULL`. Nothing if the tree is already
    /// freed or its tablespace is missing.
    async fn drop_index_tree(&self, rec: &SysRec) -> DictResult<()> {
        let row = SysIndexesRow::from_rec(rec)?;
        if row.page_no == FIL_NULL {
            return Ok(());
        }
        if row.space != 0
            // `true`: no search for a file, as the row has no table name.
            && !self
                .fil
                .space_for_table_exists(row.space, &row.name, true)
                .await?
        {
            return Ok(());
        }
        let si = self.sys_table(SYS_INDEXES)?;
        self.store.drop_index_tree(self.btr, &si, &row).await
    }

    /// `DELETE FROM` every undeleted row of `table` whose clustered key
    /// starts with `key`.
    async fn delete_rows<T: DictTrx>(
        &self,
        trx: &T,
        table: &DictTable,
        key: SysKey,
    ) -> DictResult<Vec<SysRec>> {
        let rows = self.rows(table, key).await?;
        for r in &rows {
            self.store.delete_mark(trx.id(), table, &key_of(table, r)).await?;
        }
        Ok(rows)
    }

    /// Deletes the SYS_FIELDS rows of index `index_id`.
    async fn delete_fields<T: DictTrx>(
        &self,
        trx: &T,
        index_id: u64,
    ) -> DictResult<()> {
        let sf = self.sys_table(SYS_FIELDS)?;
        let key = SysKey::Eq(index_id.to_be_bytes().to_vec());
        self.delete_rows(trx, &sf, key).await.map(drop)
    }

    /// Deletes the SYS_FIELDS rows of index record `rec` and moves its
    /// SYS_INDEXES row to table id 0, for [`Self::free_dropped_index`].
    async fn leave_tree<T: DictTrx>(
        &self,
        trx: &T,
        rec: &SysRec,
    ) -> DictResult<()> {
        let mut row = SysIndexesRow::from_rec(rec)?;
        self.delete_fields(trx, row.id).await?;
        row.table_id = DROPPED_INDEX_TABLE_ID;
        let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
        let si = self.sys_table(SYS_INDEXES)?;
        let key = key_of(&si, rec);
        self.store.update(trx.id(), &si, &key, row.to_rec(sc)).await
    }

    /// Deletes the SYS_FIELDS rows and the SYS_INDEXES row of index
    /// record `rec`, freeing the tree first.
    async fn delete_index_rows<T: DictTrx>(
        &self,
        trx: &T,
        rec: &SysRec,
    ) -> DictResult<()> {
        let row = SysIndexesRow::from_rec(rec)?;
        self.delete_fields(trx, row.id).await?;
        self.drop_index_tree(rec).await?;
        let si = self.sys_table(SYS_INDEXES)?;
        self.store.delete_mark(trx.id(), &si, &key_of(&si, rec)).await?;
        Ok(())
    }

    /// The SYS_FOREIGN and SYS_FOREIGN_COLS tables, if they exist.
    async fn foreign_tables(
        &self,
        g: &DictMutexGuard,
    ) -> DictResult<
        Option<(std::sync::Arc<DictTable>, std::sync::Arc<DictTable>)>,
    > {
        let l = self.loader();
        let a = l.table_get_low(g, SYS_FOREIGN.as_bytes()).await?;
        let b = l.table_get_low(g, SYS_FOREIGN_COLS.as_bytes()).await?;
        Ok(a.zip(b))
    }

    /// Deletes constraint `id` from SYS_FOREIGN_COLS and SYS_FOREIGN.
    async fn delete_constraint_rows<T: DictTrx>(
        &self,
        trx: &T,
        sf: &DictTable,
        sfc: &DictTable,
        id: &[u8],
    ) -> DictResult<()> {
        self.delete_rows(trx, sfc, SysKey::Eq(id.to_vec())).await?;
        self.delete_rows(trx, sf, SysKey::Eq(id.to_vec())).await?;
        Ok(())
    }

    /// `ddl_drop_table`, without a commit. The rows of the table are deleted,
    /// and those of its trees in SYS_INDEXES move to table id 0. After the
    /// commit [`Self::free_dropped_index`] frees the trees or deletes the
    /// file, once nobody has the table open; until then a rollback needs them,
    /// and the table stays in the cache ([`DictTable::dropped`]).
    pub async fn drop_table<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        name: &[u8],
        drop_db: bool,
    ) -> DictResult<()> {
        let g = Self::x(latch)?;
        let Some(table) = self.loader().table_get_low(g, name).await? else {
            return Err(DictErr::TableNotFound);
        };
        if trx.check_foreigns()
            && self.sys.table_referenced_by_other(&table, drop_db).is_some()
        {
            return Err(DictErr::CannotDropConstraint);
        }
        self.note_dropped_table(trx, &table);
        self.drop_table_rows(g, trx, name).await?;
        self.sys.table_set_dropped(table.id)
    }

    /// [`Self::drop_table`] for a user, who can also drop a table whose
    /// definition is damaged, so that its name is free again. 1.0.6 can't. A
    /// definition that can't be read at the moment is not damaged. `is_locked`
    /// tells whether another transaction has a lock on a table. That is one
    /// from before a crash, whose undo would take the table for dropped and
    /// skip its rows.
    pub async fn drop_any_table<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        name: &[u8],
        drop_db: bool,
        is_locked: impl Fn(u64) -> bool,
    ) -> DictResult<()> {
        let g = Self::x(latch)?;
        let loaded = self.loader().table_get_low(g, name).await;
        let st = self.sys_table(SYS_TABLES)?;
        let row = self.rows(&st, SysKey::Eq(name.to_vec())).await?.pop();
        let row = SysTablesRow::from_rec(&row.ok_or(DictErr::TableNotFound)?)?;
        let cached = match loaded {
            Err(e) if e.is_damage() => None,
            // It also finds no table if the type is unknown.
            Ok(None) if row.table_flags().is_some() => {
                return Err(DictErr::TableNotFound);
            }
            r => r?,
        };
        if let Some(t) = &cached
            && self.has_own_pages(t).await?
        {
            return self.drop_table(latch, trx, name, drop_db).await;
        }
        warn!("dropping the damaged table {}", row.name);
        // Its constraints are not in the cache.
        if trx.check_foreigns()
            && let Some((sf, _)) = self.foreign_tables(g).await?
        {
            let ref_ind = sf.indexes.get(2).ok_or(DictErr::Corruption)?;
            let key = SysKey::Eq(name.to_vec());
            let recs = self.store.scan(&sf, ref_ind, &key).await?;
            for r in recs.iter().filter(|r| !r.deleted) {
                let id = SysKey::Eq(r.field(1)?.to_vec());
                for f in self.rows(&sf, id).await? {
                    let child = SysForeignRow::from_rec(&f)?.for_name;
                    let child = child.as_bytes();
                    let same_db = dict_tables_have_same_db(name, child);
                    if child != name && !(drop_db && same_db) {
                        return Err(DictErr::CannotDropConstraint);
                    }
                }
            }
        }
        if is_locked(row.id) {
            return Err(DictErr::TableIsBeingUsed);
        }
        trx.note_ddl(row.id, false);
        // What the rows say about pages may be wrong, and the pages may belong
        // to another table. So only the rows go.
        let si = self.sys_table(SYS_INDEXES)?;
        let (own, rest): (Vec<_>, Vec<_>) = self
            .rows(&si, SysKey::Prefix(Vec::new()))
            .await?
            .into_iter()
            .partition(|r| r.u64(0).ok() == Some(row.id));
        for rec in own {
            let id = rec.u64(1)?;
            // An index of another table can have the same id.
            if !rest.iter().any(|r| r.u64(1).ok() == Some(id)) {
                self.delete_fields(trx, id).await?;
            }
            let key = key_of(&si, &rec);
            self.store.delete_mark(trx.id(), &si, &key).await?;
        }
        self.drop_table_rows(g, trx, name).await?;
        // The file only if nobody else can have it.
        let file = SysIndexesRow {
            table_id: DROPPED_INDEX_TABLE_ID,
            id: self.hdr.get_new_id(DictHdrId::Index).await?,
            name: row.name.clone(),
            n_fields: 1,
            type_: DICT_CLUSTERED,
            space: row.space,
            page_no: FIL_NULL,
        };
        if row.space == 0
            || !self.has_file_name(row.space, &row.name)
            || self.space_has_other_table(row.space, &row.name).await?
        {
            warn!(
                "the pages of the damaged table {} (space {}) stay allocated, \
                 as they may belong to another table",
                row.name, row.space
            );
        } else {
            let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
            self.store.insert(trx.id(), &si, file.to_rec(sc)).await?;
            trx.note_dropped_index(DroppedIndex {
                id: file.id,
                table: cached.as_ref().map(|t| t.shared.clone()),
                table_id: row.id,
                space: row.space,
                directory: None,
            });
        }
        match cached {
            Some(t) => self.sys.table_set_dropped(t.id),
            None => Ok(()),
        }
    }

    /// Whether what a drop of `table` frees is its own. A wrong row can name
    /// the tablespace or an index of another table, or be that of another.
    async fn has_own_pages(&self, table: &DictTable) -> DictResult<bool> {
        let space = table.space;
        // `force_recovery` also loads a part of a definition.
        let key = SysKey::Eq(table.id.to_be_bytes().to_vec());
        let si = self.sys_table(SYS_INDEXES)?;
        let n_rows = self.rows(&si, key).await?.len();
        let indexes = || table.indexes.iter().filter(|i| !i.to_be_dropped);
        let is_taken = |t: &DictTable| {
            t.id != table.id
                && !t.dropped
                && (space != 0 && t.space == space
                    || indexes().any(|i| t.index_on_id(i.id).is_some()))
        };
        if indexes().count() != n_rows
            || indexes().any(|i| i.space != space)
            || self.sys.tables_lru().iter().any(|t| is_taken(t))
        {
            return Ok(false);
        }
        // The file can have another name, for example after a RENAME that isn't
        // committed. A temporary name doesn't say whose file it is.
        Ok(space == 0
            || table.ibd_file_missing
            || self.fil.table_name_of_file(space).as_ref()
                == Some(&table.name)
            || !self.space_has_other_table(space, &table.name).await?)
    }

    /// Whether the file of `space` has the name of `table`, or the one that it
    /// has until the CREATE TABLE is committed.
    fn has_file_name(&self, space: SpaceId, table: &DictName) -> bool {
        let new = ddl_file_name(&table.to_string(), space);
        self.fil
            .table_name_of_file(space)
            .is_some_and(|n| n == *table || n.as_bytes() == new.as_bytes())
    }

    /// Whether another table than `name` has tablespace `space` in its row.
    async fn space_has_other_table(
        &self,
        space: SpaceId,
        name: &DictName,
    ) -> DictResult<bool> {
        let st = self.sys_table(SYS_TABLES)?;
        for rec in self.rows(&st, SysKey::Prefix(Vec::new())).await? {
            let row = SysTablesRow::from_rec(&rec)?;
            if row.space == space && row.name != *name {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Notes that the transaction drops `table`, or replaces it by an empty
    /// one.
    fn note_dropped_table<T: DictTrx>(&self, trx: &T, table: &DictTable) {
        trx.note_ddl(table.id, false);
        // Only the clustered index of a file keeps a row. An index that this
        // transaction has dropped before has one of its own.
        let own_file = table.space != 0;
        let left = table.indexes.iter().filter(|i| !i.to_be_dropped);
        for i in left.take(if own_file { 1 } else { usize::MAX }) {
            trx.note_dropped_index(DroppedIndex {
                id: i.id,
                table: Some(table.shared.clone()),
                table_id: table.id,
                space: table.space,
                directory: None,
            });
        }
    }

    /// Does what is needed with row `rec` of SYS_INDEXES when its table is
    /// dropped, and deletes its rows of SYS_FIELDS.
    async fn drop_index_row<T: DictTrx>(
        &self,
        trx: &T,
        rec: &SysRec,
    ) -> DictResult<()> {
        let row = SysIndexesRow::from_rec(rec)?;
        // A file goes with all its trees, together with the clustered one.
        if row.space == 0 || row.type_ & DICT_CLUSTERED != 0 {
            return self.leave_tree(trx, rec).await;
        }
        self.delete_fields(trx, row.id).await?;
        let si = self.sys_table(SYS_INDEXES)?;
        let key = key_of(&si, rec);
        self.store.delete_mark(trx.id(), &si, &key).await.map(drop)
    }

    /// `DROP_TABLE_PROC`.
    async fn drop_table_rows<T: DictTrx>(
        &self,
        g: &DictMutexGuard,
        trx: &T,
        name: &[u8],
    ) -> DictResult<()> {
        let st = self.sys_table(SYS_TABLES)?;
        let Some(trow) =
            self.rows(&st, SysKey::Eq(name.to_vec())).await?.pop()
        else {
            return Ok(());
        };
        let table_id = SysTablesRow::from_rec(&trow)?.id;
        let is_fk_table = name == SYS_FOREIGN.as_bytes()
            || name == SYS_FOREIGN_COLS.as_bytes();
        if !is_fk_table && let Some((sf, sfc)) = self.foreign_tables(g).await?
        {
            let for_ind = sf.indexes.get(1).ok_or(DictErr::Corruption)?;
            let recs = self
                .store
                .scan(&sf, for_ind, &SysKey::Eq(name.to_vec()))
                .await?;
            for r in recs.iter().filter(|r| !r.deleted) {
                self.delete_constraint_rows(trx, &sf, &sfc, r.field(1)?)
                    .await?;
            }
        }
        let si = self.sys_table(SYS_INDEXES)?;
        let key = SysKey::Eq(table_id.to_be_bytes().to_vec());
        for rec in self.rows(&si, key.clone()).await? {
            self.drop_index_row(trx, &rec).await?;
        }
        let sc = self.sys_table(SYS_COLUMNS)?;
        self.delete_rows(trx, &sc, key).await?;
        self.store.delete_mark(trx.id(), &st, &key_of(&st, &trow)).await?;
        Ok(())
    }

    /// `ddl_drop_index`, without a commit. The SYS_FIELDS rows are deleted,
    /// and the SYS_INDEXES row moves to table id 0. After the commit
    /// [`Self::free_dropped_index`] frees the tree; until then a rollback
    /// needs it, and the index stays in the cache, marked as dropped.
    /// `CannotDropConstraint`, and nothing is changed, if a foreign key needs
    /// the index ([`DictSys::foreigns_without_index`]).
    pub async fn drop_index<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        table_id: u64,
        index_id: u64,
    ) -> DictResult<()> {
        Self::x(latch)?;
        let table = self
            .sys
            .table_get_on_id_in_cache(table_id)
            .ok_or(DictErr::TableNotFound)?;
        let index =
            table.index_on_id(index_id).cloned().ok_or(DictErr::Error)?;
        let foreigns = self.sys.foreigns_without_index(&table, &index)?;
        let si = self.sys_table(SYS_INDEXES)?;
        let key = SysKey::Eq(table_id.to_be_bytes().to_vec());
        let Some(rec) = self
            .rows(&si, key)
            .await?
            .into_iter()
            .find(|r| r.u64(1).ok() == Some(index_id))
        else {
            return Err(DictErr::RecordNotFound);
        };
        trx.note_ddl(table_id, false);
        // Noted now: once this is committed, a rollback of another DDL can
        // load the table again without the index.
        let shared = Some(table.shared.clone());
        trx.note_dropped_index(DroppedIndex {
            id: index_id,
            table: shared,
            table_id: 0,
            space: 0,
            directory: None,
        });
        // First of all, because a read checks it.
        self.sys.index_set_dropped(table_id, index_id)?;
        let nobody = Changes::default();
        let number = trx.engine_changes().unwrap_or(&nobody);
        table.shared.set_index_dropped(number);
        self.leave_tree(trx, &rec).await?;
        #[cfg(test)]
        if is_planted(Plant::ConstraintKeepsIndex) {
            return Ok(());
        }
        self.sys.foreigns_replace(foreigns);
        Ok(())
    }

    /// Frees the tree of index `index_id`, whose drop is committed and which
    /// nobody uses any more, and deletes its row under table id 0. A clustered
    /// index with a tablespace of its own stands for the whole table: its file
    /// is deleted. Doing it again after a crash does no harm. `Corruption` if
    /// the root page belongs to another index; nothing is freed then.
    pub async fn free_dropped_index<T: DictTrx>(
        &self,
        trx: &T,
        index_id: u64,
    ) -> DictResult<()> {
        let si = self.sys_table(SYS_INDEXES)?;
        let key = DROPPED_INDEX_TABLE_ID.to_be_bytes().to_vec();
        let rows = self.rows(&si, SysKey::Eq(key)).await?;
        let Some(rec) = rows.iter().find(|r| r.u64(1).ok() == Some(index_id))
        else {
            return Ok(());
        };
        #[cfg(test)]
        let left = is_planted(Plant::IndexTreeLeft);
        #[cfg(not(test))]
        let left = false;
        let row = SysIndexesRow::from_rec(rec)?;
        if row.space != 0 && row.type_ & DICT_CLUSTERED != 0 {
            let space = row.space;
            // `true`: no search for a file, as in `drop_index_tree`.
            if self.fil.space_for_table_exists(space, &row.name, true).await?
                && !self.fil.delete_tablespace(space).await
            {
                return Err(DictErr::Error);
            }
        } else if !left {
            let r = self.drop_index_tree(rec).await;
            if let Err(DictErr::Corruption) = r {
                error!(
                    "the pages of the dropped index {} (id {}) in space {} \
                     can't be freed, because the lists of its pages or of the \
                     free pages are damaged. If the engine stops at each \
                     start because of that, force_recovery = 1 leaves the \
                     index alone",
                    row.name, row.id, row.space
                );
            }
            r?;
        }
        self.store.delete_mark(trx.id(), &si, &key_of(&si, rec)).await?;
        Ok(())
    }

    /// For DROP DATABASE: leaves a row for the directory of database `db`
    /// (which ends in `/`) under table id 0, without an index: the directory
    /// can go only after the last file, and a cursor can keep that for long.
    /// [`Self::free_dropped_directory`] does it after the commit.
    pub async fn drop_directory<T: DictTrx>(
        &self,
        trx: &T,
        db: &[u8],
    ) -> DictResult<()> {
        let row = SysIndexesRow {
            table_id: DROPPED_INDEX_TABLE_ID,
            id: self.hdr.get_new_id(DictHdrId::Index).await?,
            name: DictName::from(db),
            n_fields: 0,
            type_: 0,
            space: 0,
            page_no: FIL_NULL,
        };
        let sc =
            crate::dict::dict0rec::SysCols { trx_id: trx.id(), roll_ptr: 0 };
        let si = self.sys_table(SYS_INDEXES)?;
        self.store.insert(trx.id(), &si, row.to_rec(sc)).await?;
        trx.note_dropped_index(DroppedIndex {
            id: row.id,
            table: None,
            table_id: 0,
            space: 0,
            directory: Some(row.name),
        });
        Ok(())
    }

    /// Deletes the rows of [`Self::drop_directory`] for database `db`, except
    /// those of transactions that `is_active` tells. With `remove`, first
    /// deletes the directory. False if that has to wait for the files of
    /// dropped tables. If there are none, others use the directory, and it
    /// stays.
    pub async fn free_dropped_directory<T: DictTrx>(
        &self,
        trx: &T,
        db: &DictName,
        remove: bool,
        is_active: impl Fn(u64) -> bool,
    ) -> DictResult<bool> {
        let si = self.sys_table(SYS_INDEXES)?;
        let key = DROPPED_INDEX_TABLE_ID.to_be_bytes().to_vec();
        let mut found = Vec::new();
        let mut files = false;
        for rec in self.rows(&si, SysKey::Eq(key)).await? {
            let row = SysIndexesRow::from_rec(&rec)?;
            files |= row.space != 0 && row.type_ & DICT_CLUSTERED != 0;
            if row.is_directory() && row.name == *db {
                let id = rec.field(2)?.iter();
                if !is_active(id.fold(0, |n, b| n << 8 | u64::from(*b))) {
                    found.push(rec);
                }
            }
        }
        if remove && !found.is_empty() {
            let name = db.to_string();
            let gone = self.fil.rmdir(name.trim_end_matches('/')).await;
            if !gone && files {
                return Ok(false);
            }
        }
        for rec in found {
            self.store.delete_mark(trx.id(), &si, &key_of(&si, &rec)).await?;
        }
        Ok(true)
    }

    /// `ddl_rename_table`: renames the SYS_TABLES row, the constraints of
    /// the table (`RENAME_CONSTRAINT_IDS`) and the cached table, then reloads
    /// the constraints. On an error the caller rolls back the statement. The
    /// file is renamed after the commit
    /// ([`DictLoader::restore_file_names`]).
    ///
    /// [`DictLoader::restore_file_names`]: crate::dict::dict0load::DictLoader::restore_file_names
    pub async fn rename_table<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        old: &[u8],
        new: &[u8],
    ) -> DictResult<()> {
        let g = Self::x(latch)?;
        let table = match self.loader().table_get_low(g, old).await? {
            Some(t) if !t.ibd_file_missing => t,
            _ => return Err(DictErr::TableNotFound),
        };
        let new_name = DictName::from(new);
        if table.space != 0 && !self.fil.database_exists(&new_name).await {
            return Err(DictErr::Error);
        }
        trx.note_ddl(table.id, true);
        table.shared.set_ddl_trx(trx.id());
        self.rename_table_rows(g, trx, old, new).await?;
        self.sys.table_rename_in_cache(table.id, new, true)?;
        self.loader().load_foreigns(g, new, trx.check_foreigns()).await
    }

    async fn rename_table_rows<T: DictTrx>(
        &self,
        g: &DictMutexGuard,
        trx: &T,
        old: &[u8],
        new: &[u8],
    ) -> DictResult<()> {
        let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
        // UPDATE SYS_TABLES SET NAME = :new WHERE NAME = :old
        let st = self.sys_table(SYS_TABLES)?;
        for rec in self.rows(&st, SysKey::Eq(old.to_vec())).await? {
            let mut row = SysTablesRow::from_rec(&rec)?;
            row.name = DictName::from(new);
            self.store
                .update(trx.id(), &st, &key_of(&st, &rec), row.to_rec(sc))
                .await?;
        }
        let Some((sf, sfc)) = self.foreign_tables(g).await? else {
            return Ok(());
        };
        // The constraints of the table (FOR_NAME = old).
        let for_ind = sf.indexes.get(1).ok_or(DictErr::Corruption)?;
        let ids: Vec<Vec<u8>> = self
            .store
            .scan(&sf, for_ind, &SysKey::Eq(old.to_vec()))
            .await?
            .iter()
            .filter(|r| !r.deleted)
            .map(|r| r.field(1).map(<[u8]>::to_vec))
            .collect::<DictResult<_>>()?;
        for id in ids {
            let Some(rec) =
                self.rows(&sf, SysKey::Eq(id.clone())).await?.pop()
            else {
                continue;
            };
            let mut row = SysForeignRow::from_rec(&rec)?;
            row.for_name = DictName::from(new);
            let new_id = renamed_constraint_id(&id, old, new);
            if let Some(n) = &new_id {
                row.id = DictName::from(n.clone());
            }
            self.store
                .update(trx.id(), &sf, &key_of(&sf, &rec), row.to_rec(sc))
                .await?;
            if let Some(n) = new_id {
                for crec in self.rows(&sfc, SysKey::Eq(id.clone())).await? {
                    let mut c = SysForeignColsRow::from_rec(&crec)?;
                    c.id = DictName::from(n.clone());
                    self.store
                        .update(
                            trx.id(),
                            &sfc,
                            &key_of(&sfc, &crec),
                            c.to_rec(sc),
                        )
                        .await?;
                }
            }
        }
        #[cfg(test)]
        if is_planted(Plant::ParentNotRenamed) {
            return Ok(());
        }
        // UPDATE SYS_FOREIGN SET REF_NAME = :new WHERE REF_NAME = :old
        let ref_ind = sf.indexes.get(2).ok_or(DictErr::Corruption)?;
        let ids: Vec<Vec<u8>> = self
            .store
            .scan(&sf, ref_ind, &SysKey::Eq(old.to_vec()))
            .await?
            .iter()
            .filter(|r| !r.deleted)
            .map(|r| r.field(1).map(<[u8]>::to_vec))
            .collect::<DictResult<_>>()?;
        for id in ids {
            if let Some(rec) = self.rows(&sf, SysKey::Eq(id)).await?.pop() {
                let mut row = SysForeignRow::from_rec(&rec)?;
                row.ref_name = DictName::from(new);
                self.store
                    .update(trx.id(), &sf, &key_of(&sf, &rec), row.to_rec(sc))
                    .await?;
            }
        }
        Ok(())
    }

    /// `ddl_truncate_table`: gives table `name` new ids, for itself and its
    /// indexes, and new empty trees, in a new tablespace if it has one of its
    /// own. The old table stays in the cache without a name until its trees
    /// are freed after the commit, as after a DROP. 1.0.6 empties the trees in
    /// place, which a rollback or a crash can't undo, and commits here. Returns
    /// the old table and the new one.
    pub async fn truncate_table<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        name: &[u8],
    ) -> DictResult<(Arc<DictTable>, Arc<DictTable>)> {
        let g = Self::x(latch)?;
        let Some(old) = self.loader().table_get_low(g, name).await? else {
            return Err(DictErr::TableNotFound);
        };
        if trx.check_foreigns()
            && self.sys.table_referenced_by_other(&old, false).is_some()
        {
            return Err(DictErr::Error);
        }
        if old.shared.n_foreign_key_checks_running() > 0 {
            return Err(DictErr::Error);
        }
        if !self.has_own_pages(&old).await? {
            return Err(DictErr::Corruption);
        }
        self.note_dropped_table(trx, &old);
        let id = self.hdr.get_new_id(DictHdrId::Table).await?;
        trx.note_ddl(id, true);
        let mut space = 0;
        if old.space != 0 {
            space = self
                .fil
                .create_tablespace(&old.name, old.space_flags())
                .await?;
            trx.note_new_space(space);
        }
        self.renumber_rows(trx, name, id, space).await?;
        // The table of now, by the names of the indexes.
        let si = self.sys_table(SYS_INDEXES)?;
        let sf = self.sys_table(SYS_FIELDS)?;
        let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
        let key = SysKey::Eq(old.id.to_be_bytes().to_vec());
        for rec in self.rows(&si, key).await? {
            let mut row = SysIndexesRow::from_rec(&rec)?;
            let key = SysKey::Eq(row.id.to_be_bytes().to_vec());
            let fields = self.rows(&sf, key).await?;
            self.drop_index_row(trx, &rec).await?;
            row.table_id = id;
            row.id = self.hdr.get_new_id(DictHdrId::Index).await?;
            row.space = space;
            row.page_no = FIL_NULL;
            self.store.insert(trx.id(), &si, row.to_rec(sc)).await?;
            for f in &fields {
                let mut f = SysFieldsRow::from_rec(f)?;
                f.index_id = row.id;
                self.store.insert(trx.id(), &sf, f.to_rec(sc)).await?;
            }
            let root = self
                .store
                .create_index_tree(self.btr, &si, &row, old.is_comp())
                .await?;
            if root == FIL_NULL {
                return Err(DictErr::OutOfFileSpace);
            }
        }
        self.sys.table_set_dropped(old.id)?;
        let new = self.loader().table_get_low(g, name).await?;
        let new = new.ok_or(DictErr::Corruption)?;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(CHANGE_OVERLOOKED) {
            pause(1_000).await;
        }
        self.sys.table_set_truncated(&old, new.id)?;
        let new = self.sys.table_get_on_id_in_cache(new.id);
        let new = new.ok_or(DictErr::Corruption)?;
        new.shared.set_ddl_trx(trx.id());
        Ok((old, new))
    }

    /// `RENUMBER_TABLESPACE_PROC`: gives the rows of table `name` in
    /// SYS_TABLES and SYS_COLUMNS the table id `id` and space `space`.
    async fn renumber_rows<T: DictTrx>(
        &self,
        trx: &T,
        name: &[u8],
        id: u64,
        space: SpaceId,
    ) -> DictResult<()> {
        let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
        let st = self.sys_table(SYS_TABLES)?;
        let rec = self.rows(&st, SysKey::Eq(name.to_vec())).await?.pop();
        let rec = rec.ok_or(DictErr::Corruption)?;
        let mut row = SysTablesRow::from_rec(&rec)?;
        let old_key = SysKey::Eq(row.id.to_be_bytes().to_vec());
        row.id = id;
        row.space = space;
        self.store
            .update(trx.id(), &st, &key_of(&st, &rec), row.to_rec(sc))
            .await?;
        let scol = self.sys_table(SYS_COLUMNS)?;
        for rec in self.rows(&scol, old_key).await? {
            let mut row = SysColumnsRow::from_rec(&rec)?;
            row.table_id = id;
            self.store
                .update(trx.id(), &scol, &key_of(&scol, &rec), row.to_rec(sc))
                .await?;
        }
        Ok(())
    }

    /// `ddl_drop_database`, without a commit: [`Self::drop_table`] for every
    /// table whose name starts with `db` (which ends in `/`), then deletes the
    /// remaining constraints of the database. Unlike 1.0.6, it doesn't wait
    /// until nobody has the tables open.
    pub async fn drop_database<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        db: &[u8],
        is_locked: impl Fn(u64) -> bool,
    ) -> DictResult<()> {
        if db.last() != Some(&b'/') {
            return Err(DictErr::InvalidInput);
        }
        let g = Self::x(latch)?;
        while let Some(name) =
            self.loader().get_first_table_name_in_db(g, db).await?
        {
            let name = name.as_bytes();
            self.drop_any_table(latch, trx, name, true, &is_locked).await?;
        }
        self.drop_all_foreign_keys_in_db(g, trx, db).await
    }

    /// `DROP_ALL_FOREIGN_KEYS_PROC`: the constraints whose foreign table
    /// is in database `db`.
    async fn drop_all_foreign_keys_in_db<T: DictTrx>(
        &self,
        g: &DictMutexGuard,
        trx: &T,
        db: &[u8],
    ) -> DictResult<()> {
        let Some((sf, sfc)) = self.foreign_tables(g).await? else {
            return Ok(());
        };
        let for_ind = sf.indexes.get(1).ok_or(DictErr::Corruption)?;
        let recs = self
            .store
            .scan(&sf, for_ind, &SysKey::Prefix(db.to_vec()))
            .await?;
        for r in recs.iter().filter(|r| !r.deleted) {
            self.delete_constraint_rows(trx, &sf, &sfc, r.field(1)?).await?;
        }
        Ok(())
    }

    /// What 1.0.6 does after rolling back a dictionary
    /// transaction (`trx->table_id` set) at recovery
    /// (`trx_rollback_active`): drops table
    /// `table_id` if it still exists, which for a rolled-back CREATE
    /// TABLE only removes it from the cache. Callers that roll back a DDL
    /// transaction call this to clean the cache.
    ///
    /// This is for a database that crashed under an older version. This one
    /// sets no `trx->table_id`.
    ///
    /// For a rolled-back DROP TABLE the table is back in SYS_TABLES, but
    /// the trees the drop had freed stay freed (`SYS_INDEXES.PAGE_NO` is
    /// `FIL_NULL`: `dict_drop_index_tree` is not undo-logged), so the table
    /// cannot be loaded. 1.0.6 then finds no table and leaves it in the
    /// dictionary, unloadable for good; this drops it from its system
    /// table rows instead (and deletes its tablespace), which finishes the
    /// interrupted DROP.
    pub async fn cleanup_after_rollback<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        op: TrxDictOp,
        table_id: u64,
    ) -> DictResult<()> {
        let g = Self::x(latch)?;
        if op == TrxDictOp::None || table_id == 0 {
            return Ok(());
        }
        let name = match self.loader().table_get_on_id(g, table_id).await {
            Ok(Some(t)) => t.name.as_bytes().to_vec(),
            Ok(None) => return Ok(()),
            Err(e) if e.is_damage() => {
                return self.drop_unloadable_table(g, trx, table_id).await;
            }
            // It may be whole, and can only not be read now.
            Err(e) => return Err(e),
        };
        trx.set_dict_operation(TrxDictOp::Index);
        self.drop_table(latch, trx, &name, true).await?;
        trx.commit().await
    }

    /// DROP of table `table_id` from its SYS_TABLES, SYS_COLUMNS,
    /// SYS_INDEXES and SYS_FIELDS rows (and constraints), for a table
    /// whose definition cannot be loaded, and a commit. The trees that are left
    /// and the file go as in [`Self::drop_table`].
    async fn drop_unloadable_table<T: DictTrx>(
        &self,
        g: &DictMutexGuard,
        trx: &T,
        table_id: u64,
    ) -> DictResult<()> {
        let st = self.sys_table(SYS_TABLES)?;
        let id_ind = st.indexes.get(1).ok_or(DictErr::Corruption)?;
        let recs = self
            .store
            .scan(&st, id_ind, &SysKey::Eq(table_id.to_be_bytes().to_vec()))
            .await?;
        let Some(rec) = recs.iter().find(|r| !r.deleted) else {
            return Ok(());
        };
        let name = rec.field(1)?.to_vec();
        let Some(row) = self.rows(&st, SysKey::Eq(name.clone())).await?.pop()
        else {
            return Ok(());
        };
        let row = SysTablesRow::from_rec(&row)?;
        if row.id != table_id {
            return Ok(());
        }
        trx.set_dict_operation(TrxDictOp::Index);
        self.drop_table_rows(g, trx, &name).await?;
        trx.commit().await?;
        self.sys.table_remove_from_cache(table_id).ok();
        Ok(())
    }

    /// `ddl_drop_all_temp_indexes`, at startup: drops every index whose
    /// name starts with `TEMP_INDEX_PREFIX` (an index creation or a DROP
    /// INDEX of 1.0.6 or an older version that a crash interrupted),
    /// committing after each.
    ///
    /// 1.0.6 loads the table to drop them and skips a table it cannot
    /// load. A DROP INDEX interrupted after it freed the tree leaves the
    /// renamed SYS_INDEXES row with `PAGE_NO = FIL_NULL`, which makes the
    /// whole table unloadable; such rows (and their SYS_FIELDS rows) are
    /// deleted directly here, after which the table loads again.
    pub async fn drop_all_temp_indexes<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
    ) -> DictResult<()> {
        let si = self.sys_table(SYS_INDEXES)?;
        let mut table_ids = Vec::new();
        for rec in self.rows(&si, SysKey::Prefix(Vec::new())).await? {
            let row = SysIndexesRow::from_rec(&rec)?;
            if row.name.as_bytes().first() == Some(&TEMP_INDEX_PREFIX)
                && row.table_id != DROPPED_INDEX_TABLE_ID
                && table_ids.last() != Some(&row.table_id)
            {
                table_ids.push(row.table_id);
            }
        }
        for table_id in table_ids {
            let g = Self::x(latch)?;
            let table = self.loader().table_get_on_id(g, table_id).await;
            let Ok(Some(table)) = table else {
                let key = SysKey::Eq(table_id.to_be_bytes().to_vec());
                let mut n = 0;
                for rec in self.rows(&si, key).await? {
                    let row = SysIndexesRow::from_rec(&rec)?;
                    if row.name.as_bytes().first() == Some(&TEMP_INDEX_PREFIX)
                        && row.page_no == FIL_NULL
                    {
                        self.delete_index_rows(trx, &rec).await?;
                        n += 1;
                    }
                }
                if n > 0 {
                    trx.commit().await?;
                }
                continue;
            };
            let temp: Vec<u64> = table
                .indexes
                .iter()
                .filter(|i| {
                    i.name.as_bytes().first() == Some(&TEMP_INDEX_PREFIX)
                })
                .map(|i| i.id)
                .collect();
            for id in temp {
                trx.set_dict_operation(TrxDictOp::Index);
                self.drop_index(latch, trx, table_id, id).await?;
                trx.commit().await?;
            }
        }
        Ok(())
    }

    /// `ddl_drop_all_temp_tables`, at startup: drops every table whose
    /// SYS_TABLES row has the COMPACT flag and `DICT_TF2_TEMPORARY` in
    /// `MIX_LEN`, committing after each.
    pub async fn drop_all_temp_tables<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
    ) -> DictResult<()> {
        let st = self.sys_table(SYS_TABLES)?;
        let mut names = Vec::new();
        for rec in self.rows(&st, SysKey::Prefix(Vec::new())).await? {
            let row = SysTablesRow::from_rec(&rec)?;
            if row.n_cols & 0x8000_0000 != 0
                && row.mix_len & DICT_TF2_TEMPORARY != 0
            {
                names.push(row.name);
            }
        }
        for name in names {
            let g = Self::x(latch)?;
            if let Ok(Some(_)) =
                self.loader().table_get_low(g, name.as_bytes()).await
            {
                trx.set_dict_operation(TrxDictOp::Index);
                // 1.0.6 ignores the result.
                let _ =
                    self.drop_table(latch, trx, name.as_bytes(), false).await;
                trx.commit().await?;
            }
        }
        Ok(())
    }
}
