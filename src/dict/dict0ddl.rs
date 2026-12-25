//! DROP, RENAME and TRUNCATE (`ddl/ddl0ddl.c`), as direct row operations
//! on the system tables instead of the internal SQL procedures of 1.0.6
//! (`DROP_TABLE_PROC`, `DROP_INDEX_PROC`, `RENAME_TABLE`,
//! `RENAME_CONSTRAINT_IDS`, `RENUMBER_TABLESPACE_PROC`,
//! `DROP_ALL_FOREIGN_KEYS_PROC`). The rows written are those the
//! procedures write.
//!
//! As in 1.0.6, freeing an index tree is not undoable: it writes
//! `PAGE_NO = FIL_NULL` in place (`dict_drop_index_tree`). DROP INDEX
//! therefore leaves the tree to [`DictDdl::free_dropped_index`], after the
//! commit. DROP TABLE frees the trees at once, so rolling it back restores
//! rows of a table that can no longer be loaded.

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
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
            DICT_TF2_TEMPORARY, DROPPED_INDEX_TABLE_ID, DictName, DictTable,
            FIL_NULL, TEMP_INDEX_PREFIX,
        },
        dict0rec::{
            SysColumnsRow, SysForeignColsRow, SysForeignRow, SysIndexesRow,
            SysRec, SysTablesRow,
        },
    },
    innodb::innodb0types::SpaceId,
    trx::trx0types::TrxDictOp,
    ut::ut0probe::probe,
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
            && !self
                .fil
                .space_for_table_exists(row.space, &row.name, false)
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

    /// Deletes the SYS_FIELDS rows and the SYS_INDEXES row of index
    /// record `rec`, freeing the tree first.
    async fn delete_index_rows<T: DictTrx>(
        &self,
        trx: &T,
        rec: &SysRec,
    ) -> DictResult<()> {
        let row = SysIndexesRow::from_rec(rec)?;
        let sf = self.sys_table(SYS_FIELDS)?;
        self.delete_rows(trx, &sf, SysKey::Eq(row.id.to_be_bytes().to_vec()))
            .await?;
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

    /// `ddl_drop_table`. With open handles (or running foreign key
    /// checks) the table goes to the background drop list instead
    /// (`DB_TABLESPACE_DELETED` if it is there already).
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
        if table.shared.n_handles_opened() > 0
            || table.shared.n_foreign_key_checks_running() > 0
        {
            return if self.sys.add_to_background_drop_list(table.id) {
                Ok(())
            } else {
                Err(DictErr::TablespaceDeleted)
            };
        }
        // Remove any locks there are on the table or its records.
        self.fil.remove_all_locks_on_table(table.id, true);
        trx.set_dict_operation(TrxDictOp::Table);
        trx.set_table_id(table.id);
        self.drop_table_rows(g, trx, name).await?;

        let space = table.space;
        self.sys.table_remove_from_cache(table.id)?;
        if self.loader().load_table(g, name).await.ok().flatten().is_some() {
            return Err(DictErr::Error);
        }
        if space > 0
            && self
                .fil
                .space_for_table_exists(space, &table.name, false)
                .await?
            && !self.fil.delete_tablespace(space).await
        {
            return Err(DictErr::Error);
        }
        Ok(())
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
            self.delete_index_rows(trx, &rec).await?;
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
        trx.note_dropped_index(DroppedIndex { id: index_id, table: shared });
        // First of all, because a read checks it.
        self.sys.index_set_dropped(table_id, index_id)?;
        table.shared.set_index_dropped();
        let sf = self.sys_table(SYS_FIELDS)?;
        let fields = SysKey::Eq(index_id.to_be_bytes().to_vec());
        self.delete_rows(trx, &sf, fields).await?;
        let mut row = SysIndexesRow::from_rec(&rec)?;
        row.table_id = DROPPED_INDEX_TABLE_ID;
        let sc =
            crate::dict::dict0rec::SysCols { trx_id: trx.id(), roll_ptr: 0 };
        self.store
            .update(trx.id(), &si, &key_of(&si, &rec), row.to_rec(sc))
            .await?;
        #[cfg(test)]
        if is_planted(Plant::ConstraintKeepsIndex) {
            return Ok(());
        }
        self.sys.foreigns_replace(foreigns);
        Ok(())
    }

    /// Frees the tree of index `index_id`, whose drop is committed and which
    /// nobody uses any more, and deletes its row under table id 0. Doing it
    /// again after a crash does no harm. `Corruption` if the root page
    /// belongs to another index; nothing is freed then.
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
        if !left {
            self.drop_index_tree(rec).await?;
        }
        self.store.delete_mark(trx.id(), &si, &key_of(&si, rec)).await?;
        Ok(())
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
        let sc =
            crate::dict::dict0rec::SysCols { trx_id: trx.id(), roll_ptr: 0 };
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

    /// `ddl_truncate_table`: new trees for every index (in a new
    /// tablespace for a single-table tablespace), a new table id in
    /// SYS_TABLES, SYS_COLUMNS and SYS_INDEXES, a commit, and the new id in
    /// the cache.
    pub async fn truncate_table<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        name: &[u8],
    ) -> DictResult<()> {
        let g = Self::x(latch)?;
        let Some(table) = self.loader().table_get_low(g, name).await? else {
            return Err(DictErr::TableNotFound);
        };
        if trx.check_foreigns()
            && self.sys.table_referenced_by_other(&table, false).is_some()
        {
            return Err(DictErr::Error);
        }
        if table.shared.n_foreign_key_checks_running() > 0 {
            return Err(DictErr::Error);
        }
        // Remove all locks except the table-level S and X locks.
        self.fil.remove_all_locks_on_table(table.id, false);
        let mut recreate_space: SpaceId = 0;
        if table.space != 0 && table.dir_path_of_temp_table.is_none() {
            match self.fil.recreate_tablespace(table.space, &table.name).await
            {
                Ok(Some(space)) => {
                    recreate_space = space;
                    self.sys.update_table(table.id, |t| {
                        t.space = space;
                        for i in &mut t.indexes {
                            std::sync::Arc::make_mut(i).space = space;
                        }
                        Ok(())
                    })?;
                }
                Ok(None) => {}
                Err(_) => {
                    self.sys.update_table(table.id, |t| {
                        t.ibd_file_missing = true;
                        Ok(())
                    })?;
                    return Err(DictErr::Error);
                }
            }
        }
        // dict_truncate_index_tree for each SYS_INDEXES row.
        let si = self.sys_table(SYS_INDEXES)?;
        let key = SysKey::Eq(table.id.to_be_bytes().to_vec());
        for rec in self.rows(&si, key.clone()).await? {
            let mut row = SysIndexesRow::from_rec(&rec)?;
            let drop = recreate_space == 0 && row.page_no != FIL_NULL;
            let space = if drop { row.space } else { recreate_space };
            if space != 0
                && !self
                    .fil
                    .space_for_table_exists(space, &table.name, false)
                    .await?
            {
                continue;
            }
            if drop {
                self.store.drop_index_tree(self.btr, &si, &row).await?;
            } else {
                self.store
                    .write_index_page_no(&si, table.id, row.id, FIL_NULL)
                    .await?;
            }
            if table.index_on_id(row.id).is_none() {
                continue;
            }
            row.space = space;
            let root = self
                .store
                .create_index_tree(self.btr, &si, &row, table.is_comp())
                .await?;
            self.sys.index_set_page(table.id, row.id, root)?;
        }
        let new_id = self.hdr.get_new_id(DictHdrId::Table).await?;
        let space = self
            .sys
            .table_get_on_id_in_cache(table.id)
            .map_or(table.space, |t| t.space);
        match self.renumber_rows(trx, table.id, new_id, space).await {
            Ok(()) => {
                trx.commit().await?;
                probe!(DdlCommitted {});
                self.sys.table_change_id_in_cache(table.id, new_id)
            }
            Err(_) => {
                trx.rollback().await?;
                Err(DictErr::Error)
            }
        }
    }

    /// `RENUMBER_TABLESPACE_PROC`.
    async fn renumber_rows<T: DictTrx>(
        &self,
        trx: &T,
        old_id: u64,
        new_id: u64,
        space: SpaceId,
    ) -> DictResult<()> {
        let sc =
            crate::dict::dict0rec::SysCols { trx_id: trx.id(), roll_ptr: 0 };
        let st = self.sys_table(SYS_TABLES)?;
        let id_ind = st.indexes.get(1).ok_or(DictErr::Corruption)?;
        let old_key = old_id.to_be_bytes().to_vec();
        let names: Vec<Vec<u8>> = self
            .store
            .scan(&st, id_ind, &SysKey::Eq(old_key.clone()))
            .await?
            .iter()
            .filter(|r| !r.deleted)
            .map(|r| r.field(1).map(<[u8]>::to_vec))
            .collect::<DictResult<_>>()?;
        for n in names {
            for rec in self.rows(&st, SysKey::Eq(n)).await? {
                let mut row = SysTablesRow::from_rec(&rec)?;
                row.id = new_id;
                row.space = space;
                self.store
                    .update(trx.id(), &st, &key_of(&st, &rec), row.to_rec(sc))
                    .await?;
            }
        }
        let scol = self.sys_table(SYS_COLUMNS)?;
        for rec in self.rows(&scol, SysKey::Eq(old_key.clone())).await? {
            let mut row = SysColumnsRow::from_rec(&rec)?;
            row.table_id = new_id;
            self.store
                .update(trx.id(), &scol, &key_of(&scol, &rec), row.to_rec(sc))
                .await?;
        }
        let si = self.sys_table(SYS_INDEXES)?;
        for rec in self.rows(&si, SysKey::Eq(old_key)).await? {
            let mut row = SysIndexesRow::from_rec(&rec)?;
            row.table_id = new_id;
            row.space = space;
            self.store
                .update(trx.id(), &si, &key_of(&si, &rec), row.to_rec(sc))
                .await?;
        }
        Ok(())
    }

    /// `ddl_drop_database`: drops every table whose name starts with
    /// `db` (which ends in `/`), then the remaining constraints of the
    /// database. Takes the X latch itself; a table with open handles is
    /// waited for (1 s sleeps with the latch released), as in 1.0.6. So is
    /// one that a foreign key check uses, which 1.0.6 doesn't look at here.
    /// The waits end when `give_up` does, and its result is that of the call.
    pub async fn drop_database<T, G>(
        &self,
        trx: &T,
        db: &[u8],
        give_up: impl Fn() -> G,
    ) -> DictResult<()>
    where
        T: DictTrx,
        G: Future<Output = DictResult<()>>,
    {
        if db.last() != Some(&b'/') {
            return Err(DictErr::InvalidInput);
        }
        'retry: loop {
            let mut end = Ok(());
            let given_up = async { end = give_up().await };
            let latch = self.sys.lock_data_dictionary_or(given_up).await;
            let Ok(latch) = latch else { return end };
            let g = Self::x(&latch)?;
            while let Some(name) =
                self.loader().get_first_table_name_in_db(g, db).await?
            {
                let table = self
                    .loader()
                    .table_get_low(g, name.as_bytes())
                    .await?
                    .ok_or(DictErr::Corruption)?;
                if table.shared.n_handles_opened() > 0
                    || table.shared.n_foreign_key_checks_running() > 0
                {
                    drop(latch);
                    let second = std::time::Duration::from_secs(1);
                    if let Ok(end) =
                        tokio::time::timeout(second, give_up()).await
                    {
                        return end;
                    }
                    continue 'retry;
                }
                self.drop_table(&latch, trx, name.as_bytes(), true).await?;
            }
            return self.drop_all_foreign_keys_in_db(g, trx, db).await;
        }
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

    /// `ddl_drop_tables_in_background`: drops the tables of the
    /// background drop list whose handles are closed, each in a new
    /// transaction from `new_trx` that does not check foreign keys and is
    /// committed. Returns the number of tables still waiting.
    pub async fn drop_tables_in_background<T: DictTrx>(
        &self,
        new_trx: impl Fn() -> T,
    ) -> DictResult<usize> {
        for id in self.sys.background_drop_list() {
            let latch = self.sys.lock_data_dictionary().await;
            let g = Self::x(&latch)?;
            let Some(t) = self.loader().table_get_on_id(g, id).await? else {
                self.sys.remove_from_background_drop_list(id);
                continue;
            };
            if t.shared.n_handles_opened() > 0 {
                continue;
            }
            let trx = new_trx();
            let r =
                self.drop_table(&latch, &trx, t.name.as_bytes(), false).await;
            trx.commit().await?;
            if r.is_ok() {
                self.sys.remove_from_background_drop_list(id);
            }
        }
        Ok(self.sys.background_drop_list().len())
    }

    /// What 1.0.6 does after rolling back a dictionary
    /// transaction (`trx->table_id` set) at recovery
    /// (`trx_rollback_active`): drops table
    /// `table_id` if it still exists, which for a rolled-back CREATE
    /// TABLE only removes it from the cache. Callers that roll back a DDL
    /// transaction call this to clean the cache.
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
            Err(_) => {
                return self.drop_unloadable_table(g, trx, table_id).await;
            }
        };
        self.drop_table(latch, trx, &name, true).await?;
        trx.commit().await
    }

    /// DROP of table `table_id` from its SYS_TABLES, SYS_COLUMNS,
    /// SYS_INDEXES and SYS_FIELDS rows (and constraints), for a table
    /// whose definition cannot be loaded; frees the trees that are left
    /// and deletes its tablespace, then commits.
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
        trx.set_dict_operation(TrxDictOp::Table);
        trx.set_table_id(table_id);
        self.drop_table_rows(g, trx, &name).await?;
        trx.commit().await?;
        self.sys.table_remove_from_cache(table_id).ok();
        if row.space != 0
            && self
                .fil
                .space_for_table_exists(row.space, &row.name, false)
                .await?
        {
            self.fil.delete_tablespace(row.space).await;
        }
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
                // 1.0.6 ignores the result.
                let _ =
                    self.drop_table(latch, trx, name.as_bytes(), false).await;
                trx.commit().await?;
            }
        }
        Ok(())
    }
}
