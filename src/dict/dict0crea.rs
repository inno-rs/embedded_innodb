//! Creating tables and indexes in the system tables (`dict/dict0crea.c`
//! and `ddl_create_table` / `ddl_create_index` of `ddl/ddl0ddl.c`),
//! without the SQL parser.
//!
//! The DDL code reaches the rest of the engine through traits; these are
//! the integration points:
//!
//! * [`SysTableWriter`]: row operations on the system tables under a
//!   transaction (`row_ins` / `row_upd` with undo logging; rolling back
//!   the insert of a SYS_INDEXES record frees its tree, as `row0uins`
//!   does). [`crate::dict::dict0adapt::DictAdapters`] implements it.
//! * [`BtreeOps`]: creating and freeing index trees. [`BtrBtreeOps`] is
//!   the implementation over the B-tree code (`btr_create`,
//!   `btr_free_but_not_root`, `btr_free_root`).
//! * [`DictTrx`]: the transaction of the DDL operation.
//! * [`DdlFil`]: single-table tablespaces.
//! * [`DictHeaderOps`]: table and index ids.

use std::{future::Future, sync::Arc};

use crate::{
    btr::btr0btr::{btr_create, btr_free_but_not_root, btr_free_root},
    data::data0types::{DATA_ENGLISH, DATA_INT, DATA_VARCHAR},
    dict::{
        dict0boot::{
            DictHdrId, DictHeaderOps, SYS_FIELDS, SYS_FOREIGN,
            SYS_FOREIGN_COLS, SYS_INDEXES, SYS_TABLES,
        },
        dict0dict::{
            DictLatch, DictMutexGuard, DictSys, DroppedIndex,
            dict_foreign_find_index,
        },
        dict0err::{DictErr, DictResult},
        dict0load::{DictFil, DictLoader, SysKey, SysTableReader},
        dict0mem::{
            DICT_CLUSTERED, DICT_FOREIGN_ON_DELETE_CASCADE,
            DICT_FOREIGN_ON_DELETE_NO_ACTION, DICT_FOREIGN_ON_DELETE_SET_NULL,
            DICT_FOREIGN_ON_UPDATE_CASCADE, DICT_FOREIGN_ON_UPDATE_NO_ACTION,
            DICT_FOREIGN_ON_UPDATE_SET_NULL, DICT_TF_BITS, DICT_TF_COMPACT,
            DICT_UNIQUE, DictForeign, DictIndex, DictName, DictTable,
            FIL_NULL, dict_get_db_name_len,
        },
        dict0rec::{
            SysCols, SysColumnsRow, SysFieldsRow, SysForeignColsRow,
            SysForeignRow, SysIndexesRow, SysRec, SysTablesRow,
        },
    },
    innodb::innodb0types::{PageNo, SpaceId},
    mtr::mtr0env::PageEnv,
    trx::trx0types::TrxDictOp,
};

/// Row operations on the system tables, in transaction `trx`.
///
/// Records are clustered index records ([`SysRec`], with `DB_TRX_ID` and
/// `DB_ROLL_PTR`); the writer maintains the secondary indexes of the
/// table. A key is the unique prefix of the clustered record (`n_uniq`
/// fields).
pub trait SysTableWriter: SysTableReader {
    /// `row_ins_clust_index_entry` and the secondary entries. Fails with
    /// `DuplicateKey` on a unique key that exists (and is not
    /// delete-marked).
    fn insert(
        &self,
        trx: u64,
        table: &DictTable,
        rec: SysRec,
    ) -> impl Future<Output = DictResult<()>> + Send;

    /// Delete-marks the record with clustered key `key` (`DELETE FROM`),
    /// returning it. `RecordNotFound` if there is no such undeleted
    /// record.
    fn delete_mark(
        &self,
        trx: u64,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
    ) -> impl Future<Output = DictResult<SysRec>> + Send;

    /// Replaces the record with clustered key `key` by `rec`, whose key
    /// may differ (`UPDATE`).
    fn update(
        &self,
        trx: u64,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
        rec: SysRec,
    ) -> impl Future<Output = DictResult<()>> + Send;

    /// `page_rec_write_index_page_no`: writes `PAGE_NO` of SYS_INDEXES
    /// record `(table_id, index_id)` in place, without undo (it survives
    /// a rollback, as in 1.0.6).
    fn write_index_page_no(
        &self,
        sys_indexes: &DictTable,
        table_id: u64,
        index_id: u64,
        page_no: PageNo,
    ) -> impl Future<Output = DictResult<()>> + Send;

    /// `dict_create_index_tree_step`: creates the tree of SYS_INDEXES
    /// record `row` in `row.space` and writes its `PAGE_NO`; `FIL_NULL` if
    /// the space is full. The engine does both in one mini-transaction:
    /// after a crash in between, no record would name the tree. This
    /// default does it in two steps, for tables in memory.
    fn create_index_tree<B: BtreeOps>(
        &self,
        btr: &B,
        sys_indexes: &DictTable,
        row: &SysIndexesRow,
        comp: bool,
    ) -> impl Future<Output = DictResult<PageNo>> + Send
    where
        Self: Sync,
    {
        async move {
            let page = btr
                .create_tree(row.type_, row.space, row.id, comp)
                .await?
                .unwrap_or(FIL_NULL);
            self.write_index_page_no(sys_indexes, row.table_id, row.id, page)
                .await?;
            Ok(page)
        }
    }

    /// `dict_drop_index_tree`: frees the tree of SYS_INDEXES record `row`
    /// and writes `PAGE_NO = FIL_NULL`. The engine frees the root page in
    /// the mini-transaction of the write: after a crash in between, the
    /// record would name a freed tree, which recovery cannot drop. This
    /// default does it in two steps, for tables in memory.
    fn drop_index_tree<B: BtreeOps>(
        &self,
        btr: &B,
        sys_indexes: &DictTable,
        row: &SysIndexesRow,
    ) -> impl Future<Output = DictResult<()>> + Send
    where
        Self: Sync,
    {
        async move {
            btr.free_tree(row.space, row.page_no).await?;
            self.write_index_page_no(
                sys_indexes,
                row.table_id,
                row.id,
                FIL_NULL,
            )
            .await
        }
    }
}

/// Index tree allocation.
pub trait BtreeOps: Send + Sync {
    /// `btr_create`: a new tree with an empty root, or `None` if the
    /// space is full.
    fn create_tree(
        &self,
        type_: u32,
        space: SpaceId,
        index_id: u64,
        comp: bool,
    ) -> impl Future<Output = DictResult<Option<PageNo>>> + Send;

    /// `btr_free_but_not_root` then `btr_free_root`: frees every page of
    /// the tree rooted at `root`.
    fn free_tree(
        &self,
        space: SpaceId,
        root: PageNo,
    ) -> impl Future<Output = DictResult<()>> + Send;
}

/// [`BtreeOps`] over the B-tree code: each operation runs in a
/// mini-transaction of its own (`log_free_check` first) on a [`PageEnv`],
/// in-memory pages or the buffer pool.
#[derive(Clone, Debug)]
pub struct BtrBtreeOps {
    io: PageEnv,
}

impl BtrBtreeOps {
    /// Trees in the pages of `io`.
    pub fn new(io: impl Into<PageEnv>) -> Self {
        BtrBtreeOps { io: io.into() }
    }

    /// The page source.
    pub fn io(&self) -> &PageEnv {
        &self.io
    }
}

impl BtreeOps for BtrBtreeOps {
    async fn create_tree(
        &self,
        type_: u32,
        space: SpaceId,
        index_id: u64,
        comp: bool,
    ) -> DictResult<Option<PageNo>> {
        let mut io = self.io.mtr().await?;
        let r = btr_create(&mut io, type_, space, index_id, comp).await;
        io.commit().await?;
        Ok(r?)
    }

    async fn free_tree(&self, space: SpaceId, root: PageNo) -> DictResult<()> {
        let mut io = self.io.mtr().await?;
        let mut r = btr_free_but_not_root(&mut io, space, root).await;
        if r.is_ok() {
            r = btr_free_root(&mut io, space, root).await;
        }
        io.commit().await?;
        Ok(r?)
    }
}

/// The transaction of a DDL operation. The production implementation,
/// [`crate::dict::dict0adapt::EngineDictTrx`], wraps `trx_t`
/// (`trx_set_dict_operation`, `trx_commit`, `trx_general_rollback` with the
/// row undo of the system tables).
pub trait DictTrx: Send + Sync {
    /// `trx->id`.
    fn id(&self) -> u64;
    /// `trx_set_dict_operation`. Set it together with the table id:
    /// recovery drops that table.
    fn set_dict_operation(&self, op: TrxDictOp);
    /// `trx->table_id`: the table dropped if the transaction is rolled
    /// back at recovery.
    fn set_table_id(&self, table_id: u64);
    /// Notes that the transaction is about to change the definition of
    /// table `table_id`, which its rollback then loads again. `hidden`: the
    /// other transactions must not see the table until the commit.
    fn note_ddl(&self, _table_id: u64, _hidden: bool) {}
    /// Notes that the change of the last [`Self::note_ddl`] has created
    /// tablespace `space`, which a rollback deletes.
    fn note_new_space(&self, _space: SpaceId) {}
    /// Notes that the change of the last [`Self::note_ddl`] has dropped index
    /// `index`, alone or with its table. Its tree is freed after the commit.
    fn note_dropped_index(&self, _index: DroppedIndex) {}
    /// `trx->check_foreigns` (true unless FOREIGN_KEY_CHECKS=0).
    fn check_foreigns(&self) -> bool {
        true
    }
    /// `COMMIT WORK` inside a DDL procedure.
    fn commit(&self) -> impl Future<Output = DictResult<()>> + Send;
    /// `trx_rollback` of the whole transaction.
    fn rollback(&self) -> impl Future<Output = DictResult<()>> + Send;
}

/// Single-table tablespaces.
/// [`crate::dict::dict0adapt::DictAdapters`] implements it over the
/// tablespace registry, with the `MLOG_FILE_*` redo records.
pub trait DdlFil: DictFil {
    /// `fil_create_new_single_table_tablespace` (`FIL_IBD_FILE_INITIAL_SIZE`
    /// pages) and `fsp_header_init`: returns the new space id. The file gets
    /// the name of the table after the commit
    /// ([`DictLoader::restore_file_names`]).
    fn create_tablespace(
        &self,
        name: &DictName,
        flags: u32,
    ) -> impl Future<Output = DictResult<SpaceId>> + Send;

    /// `fil_delete_tablespace`.
    fn delete_tablespace(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = bool> + Send;

    /// Whether the database of `table` has a directory for its file.
    fn database_exists(
        &self,
        table: &DictName,
    ) -> impl Future<Output = bool> + Send;

    /// TRUNCATE of a single-table tablespace: `fil_discard_tablespace`
    /// and a new tablespace with the same flags. `None` if the space does
    /// not exist (the trees are then truncated in place).
    fn recreate_tablespace(
        &self,
        space: SpaceId,
        name: &DictName,
    ) -> impl Future<Output = DictResult<Option<SpaceId>>> + Send;

    /// `fil_mkdir` (`ib_database_create`).
    fn mkdir(&self, _db: &str) -> impl Future<Output = bool> + Send {
        async { true }
    }

    /// Deletes the directory of database `db` if it is empty. Whether it is
    /// gone.
    fn rmdir(&self, _db: &str) -> impl Future<Output = bool> + Send {
        async { true }
    }

    /// `lock_remove_all_on_table`: removes the table and record locks of
    /// every transaction on table `table_id`, which DROP TABLE (with
    /// `remove_also_table_sx_locks`) and TRUNCATE (without: the table S
    /// and X locks stay) call before they change the table. A store
    /// without a lock system has nothing to remove.
    fn remove_all_locks_on_table(
        &self,
        _table_id: u64,
        _remove_also_table_sx_locks: bool,
    ) {
    }
}

/// A referential action of a foreign key constraint (the `ON DELETE` /
/// `ON UPDATE` clause that `dict_create_foreign_constraints_low` parses).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FkAction {
    /// No clause, or `RESTRICT`: no flag.
    #[default]
    Restrict,
    /// `CASCADE`.
    Cascade,
    /// `SET NULL`.
    SetNull,
    /// `NO ACTION` (checked like `RESTRICT`).
    NoAction,
}

/// A `FOREIGN KEY` clause of `ALTER TABLE ... ADD`, already parsed: 1.0.6
/// takes it as SQL text (`dict_create_foreign_constraints`); the Rust
/// port has no SQL parser and takes the parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKeySpec {
    /// `CONSTRAINT name`: the id becomes `db/name` (the database of the
    /// table). `None` generates `<table>_ibfk_<n>`.
    pub name: Option<String>,
    /// The columns of the table (the foreign key).
    pub columns: Vec<String>,
    /// The referenced table, `db/table`, or `table` in the database of the
    /// table.
    pub referenced_table: String,
    /// The referenced columns.
    pub referenced_columns: Vec<String>,
    /// `ON DELETE`.
    pub on_delete: FkAction,
    /// `ON UPDATE`.
    pub on_update: FkAction,
}

impl ForeignKeySpec {
    /// `FOREIGN KEY (columns) REFERENCES table (referenced_columns)`.
    pub fn new(
        columns: &[&str],
        referenced_table: &str,
        referenced_columns: &[&str],
    ) -> Self {
        ForeignKeySpec {
            name: None,
            columns: columns.iter().map(|c| c.to_string()).collect(),
            referenced_table: referenced_table.into(),
            referenced_columns: referenced_columns
                .iter()
                .map(|c| c.to_string())
                .collect(),
            on_delete: FkAction::Restrict,
            on_update: FkAction::Restrict,
        }
    }

    /// `foreign->type` of the actions.
    pub fn type_(&self) -> u32 {
        let d = match self.on_delete {
            FkAction::Restrict => 0,
            FkAction::Cascade => DICT_FOREIGN_ON_DELETE_CASCADE,
            FkAction::SetNull => DICT_FOREIGN_ON_DELETE_SET_NULL,
            FkAction::NoAction => DICT_FOREIGN_ON_DELETE_NO_ACTION,
        };
        let u = match self.on_update {
            FkAction::Restrict => 0,
            FkAction::Cascade => DICT_FOREIGN_ON_UPDATE_CASCADE,
            FkAction::SetNull => DICT_FOREIGN_ON_UPDATE_SET_NULL,
            FkAction::NoAction => DICT_FOREIGN_ON_UPDATE_NO_ACTION,
        };
        d | u
    }
}

/// The dictionary DDL operations.
pub struct DictDdl<'a, W, B, H, F> {
    pub sys: &'a DictSys,
    pub store: &'a W,
    pub btr: &'a B,
    pub hdr: &'a H,
    pub fil: &'a F,
    /// `srv_file_per_table`: new tables get their own tablespace.
    pub file_per_table: bool,
}

/// The rows of a system table whose clustered key starts with `key`.
pub(crate) fn key_of(table: &DictTable, rec: &SysRec) -> Vec<Option<Vec<u8>>> {
    let n = table.indexes[0].n_uniq;
    rec.fields[..n.min(rec.fields.len())].to_vec()
}

impl<'a, W, B, H, F> DictDdl<'a, W, B, H, F>
where
    W: SysTableWriter,
    B: BtreeOps,
    H: DictHeaderOps,
    F: DdlFil,
{
    pub(crate) fn loader(&self) -> DictLoader<'a, W, F> {
        DictLoader::new(self.sys, self.store, self.fil)
    }

    pub(crate) fn sys_table(&self, name: &str) -> DictResult<Arc<DictTable>> {
        self.sys
            .table_check_if_in_cache(name.as_bytes())
            .ok_or(DictErr::Corruption)
    }

    /// The X latch's mutex guard, or `DB_SCHEMA_NOT_LOCKED`.
    pub(crate) fn x(latch: &DictLatch) -> DictResult<&DictMutexGuard> {
        latch.mutex_guard().ok_or(DictErr::SchemaNotLocked)
    }

    /// The undeleted records of the clustered index of `table` whose first
    /// field matches `key`.
    pub(crate) async fn rows(
        &self,
        table: &DictTable,
        key: SysKey,
    ) -> DictResult<Vec<SysRec>> {
        let index = table.first_index().ok_or(DictErr::Corruption)?;
        Ok(self
            .store
            .scan(table, index, &key)
            .await?
            .into_iter()
            .filter(|r| !r.deleted)
            .collect())
    }

    /// `ddl_create_table`: allocates the table id (and tablespace), writes
    /// the SYS_TABLES and SYS_COLUMNS rows and adds the table to the
    /// cache. The table has no index yet. On an error the caller rolls
    /// back the transaction.
    pub async fn create_table<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        table: DictTable,
    ) -> DictResult<Arc<DictTable>> {
        Self::x(latch)?;
        if !table.name.as_bytes().contains(&b'/') {
            return Err(DictErr::Error);
        }
        if (0..table.n_def()).any(|i| {
            DictSys::col_name_is_reserved(table.col_name(i).as_bytes())
        }) {
            return Err(DictErr::Error);
        }
        self.create_table_low(trx, table, self.file_per_table).await
    }

    async fn create_table_low<T: DictTrx>(
        &self,
        trx: &T,
        mut table: DictTable,
        file_per_table: bool,
    ) -> DictResult<Arc<DictTable>> {
        trx.set_dict_operation(TrxDictOp::Table);
        // dict_build_table_def_step
        table.id = self.hdr.get_new_id(DictHdrId::Table).await?;
        trx.set_table_id(table.id);
        trx.note_ddl(table.id, true);
        table.shared.set_ddl_trx(trx.id());
        if file_per_table {
            let flags = table.flags & !(!0u32 << DICT_TF_BITS);
            let flags = if flags == DICT_TF_COMPACT { 0 } else { flags };
            table.space =
                self.fil.create_tablespace(&table.name, flags).await?;
            trx.note_new_space(table.space);
        } else {
            // Disallow new features in the system tablespace.
            table.flags &= (!0u32 << DICT_TF_BITS) | DICT_TF_COMPACT;
            table.space = 0;
        }
        let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
        let st = self.sys_table(SYS_TABLES)?;
        let row = SysTablesRow::from_table(&table);
        // dict_build_col_def_step, for the user columns (n_def before the
        // system columns are added).
        let scol = self.sys_table(crate::dict::dict0boot::SYS_COLUMNS)?;
        let cols: Vec<_> = (0..table.n_def())
            .map(|i| SysColumnsRow::from_table(&table, i))
            .collect();
        // Before the first row, or others could load a half created table
        // from the rows, and wouldn't know that it is hidden. A rollback
        // takes it out again.
        let table = self.sys.table_add_to_cache(table)?;
        self.store.insert(trx.id(), &st, row.to_rec(sc)).await?;
        for row in cols {
            self.store.insert(trx.id(), &scol, row.to_rec(sc)).await?;
        }
        Ok(table)
    }

    /// `ddl_create_index` (`dict_create_index_step`): allocates the index
    /// id, writes the SYS_INDEXES and SYS_FIELDS rows, adds the index to
    /// the cache (with the strict record size check) and creates its tree.
    pub async fn create_index<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        index: DictIndex,
    ) -> DictResult<Arc<DictIndex>> {
        let g = Self::x(latch)?;
        let index = self.create_index_low(g, trx, index).await?;
        // row_merge_create_index: "Note the id of the transaction that
        // created this index, we use it to restrict readers from
        // accessing this index" (`row_merge_is_index_usable`). The
        // indexes of the system tables keep 0.
        let table_id = index.table_id;
        self.sys.index_set_trx_id(table_id, index.id, trx.id())?;
        self.sys
            .table_get_on_id_in_cache(table_id)
            .and_then(|t| t.index_on_id(index.id).cloned())
            .ok_or(DictErr::Corruption)
    }

    async fn create_index_low<T: DictTrx>(
        &self,
        g: &DictMutexGuard,
        trx: &T,
        mut index: DictIndex,
    ) -> DictResult<Arc<DictIndex>> {
        // dict_build_index_def_step
        let table_name = index.table_name.as_bytes().to_vec();
        let Some(table) = self.loader().table_get_low(g, &table_name).await?
        else {
            return Err(DictErr::TableNotFound);
        };
        // 1.0.6 sets `trx->table_id` here, together with the operation
        // "index". The id alone would redirect the mark of an earlier DROP
        // TABLE of this transaction, and recovery would drop this table.
        if table.indexes.is_empty() && !index.is_clust() {
            return Err(DictErr::Corruption);
        }
        self.sys.check_index_type(index.type_)?;
        // Check the definition against a copy of the cached table before
        // anything is written: a definition that `dict_index_add_to_cache`
        // rejects (a column that does not exist by its exact name, a record
        // too big for the tree) must not leave SYS_INDEXES / SYS_FIELDS
        // rows behind in the caller's transaction, which a commit would
        // make permanent and the next `dict_load_indexes` would reject.
        (*table).clone().add_index(index.clone(), FIL_NULL, true)?;
        index.id = self.hdr.get_new_id(DictHdrId::Index).await?;
        index.space = table.space;
        index.trx_id = trx.id();
        trx.note_ddl(table.id, false);
        let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
        let si = self.sys_table(SYS_INDEXES)?;
        let row = SysIndexesRow::from_index(table.id, &index);
        self.store.insert(trx.id(), &si, row.to_rec(sc)).await?;
        // dict_build_field_def_step
        let sf = self.sys_table(SYS_FIELDS)?;
        for i in 0..index.n_fields {
            let field = SysFieldsRow::from_index(&index, i);
            self.store.insert(trx.id(), &sf, field.to_rec(sc)).await?;
        }
        // INDEX_ADD_TO_CACHE
        let id = index.id;
        self.sys.index_add_to_cache(table.id, index, FIL_NULL, true)?;
        // INDEX_CREATE_INDEX_TREE (dict_create_index_tree_step)
        let page = self
            .store
            .create_index_tree(self.btr, &si, &row, table.is_comp())
            .await?;
        if page == FIL_NULL {
            self.sys.index_remove_from_cache(table.id, id)?;
            return Err(DictErr::OutOfFileSpace);
        }
        self.sys.index_set_page(table.id, id, page)?;
        let t = self
            .sys
            .table_get_on_id_in_cache(table.id)
            .ok_or(DictErr::TableNotFound)?;
        t.index_on_id(id).cloned().ok_or(DictErr::Corruption)
    }

    /// `dict_create_or_check_foreign_constraint_tables`: creates
    /// SYS_FOREIGN (ID_IND, FOR_IND, REF_IND) and SYS_FOREIGN_COLS
    /// (ID_IND) in the system tablespace unless both exist with their
    /// indexes; incomplete ones are dropped first. Runs in `trx`, which it
    /// commits, under its own X latch.
    pub async fn create_or_check_foreign_constraint_tables<T: DictTrx>(
        &self,
        trx: &T,
    ) -> DictResult<()> {
        let (t1, t2) = {
            let g = self.sys.mutex_enter().await;
            let l = self.loader();
            (
                l.table_get_low(&g, SYS_FOREIGN.as_bytes()).await?,
                l.table_get_low(&g, SYS_FOREIGN_COLS.as_bytes()).await?,
            )
        };
        if let (Some(a), Some(b)) = (&t1, &t2)
            && a.indexes.len() == 3
            && b.indexes.len() == 1
        {
            return Ok(());
        }
        let latch = self.sys.lock_data_dictionary().await;
        for (t, name) in [(t1, SYS_FOREIGN), (t2, SYS_FOREIGN_COLS)] {
            if t.is_some() {
                self.drop_table(&latch, trx, name.as_bytes(), true).await?;
                trx.commit().await?;
            }
        }
        match self.create_foreign_sys_tables(&latch, trx).await {
            Ok(()) => trx.commit().await,
            Err(DictErr::OutOfFileSpace) => {
                let _ = self
                    .drop_table(&latch, trx, SYS_FOREIGN.as_bytes(), true)
                    .await;
                let _ = self
                    .drop_table(&latch, trx, SYS_FOREIGN_COLS.as_bytes(), true)
                    .await;
                trx.commit().await?;
                Err(DictErr::MustGetMoreFileSpace)
            }
            Err(e) => Err(e),
        }
    }

    /// The `CREATE_FOREIGN_SYS_TABLES_PROC` procedure. The `CHAR` columns
    /// of the internal SQL are `DATA_VARCHAR` / `DATA_ENGLISH`, `INT` is a
    /// 4-byte `DATA_INT`; the tables are REDUNDANT.
    async fn create_foreign_sys_tables<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
    ) -> DictResult<()> {
        let g = Self::x(latch)?;
        let ch = (DATA_VARCHAR as u32, DATA_ENGLISH as u32, 0);
        let int = (DATA_INT as u32, 0, 4);
        type Def<'s> = (
            &'s str,
            [(&'s str, (u32, u32, u32)); 4],
            &'s [(&'s str, u32, &'s [&'s str])],
        );
        let defs: [Def<'_>; 2] = [
            (
                SYS_FOREIGN,
                [
                    ("ID", ch),
                    ("FOR_NAME", ch),
                    ("REF_NAME", ch),
                    ("N_COLS", int),
                ],
                &[
                    ("ID_IND", DICT_UNIQUE | DICT_CLUSTERED, &["ID"]),
                    ("FOR_IND", 0, &["FOR_NAME"]),
                    ("REF_IND", 0, &["REF_NAME"]),
                ],
            ),
            (
                SYS_FOREIGN_COLS,
                [
                    ("ID", ch),
                    ("POS", int),
                    ("FOR_COL_NAME", ch),
                    ("REF_COL_NAME", ch),
                ],
                &[("ID_IND", DICT_UNIQUE | DICT_CLUSTERED, &["ID", "POS"])],
            ),
        ];
        for (name, cols, indexes) in defs {
            let mut t = DictTable::new(name, 0, cols.len(), 0);
            for (c, (m, p, l)) in cols {
                t.add_col(c, m, p, l);
            }
            self.create_table_low(trx, t, false).await?;
            for &(iname, type_, fields) in indexes {
                let mut i =
                    DictIndex::new_proto(name, iname, 0, type_, fields.len());
                for f in fields {
                    i.add_field(*f, 0);
                }
                self.create_index_low(g, trx, i).await?;
            }
        }
        Ok(())
    }

    /// `dict_create_add_foreigns_to_dictionary`: writes the SYS_FOREIGN
    /// and SYS_FOREIGN_COLS rows of the constraints of `table`, naming
    /// unnamed ones `<table>_ibfk_<n>` from `start_id + 1`, and commits
    /// after each constraint (as the 1.0.6 procedure does). Returns the
    /// constraints with their ids.
    pub async fn add_foreigns_to_dictionary<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        start_id: u64,
        table: &DictTable,
        foreigns: Vec<DictForeign>,
    ) -> DictResult<Vec<DictForeign>> {
        let g = Self::x(latch)?;
        let l = self.loader();
        let Some(sf) = l.table_get_low(g, SYS_FOREIGN.as_bytes()).await?
        else {
            return Err(DictErr::Error);
        };
        let Some(sfc) =
            l.table_get_low(g, SYS_FOREIGN_COLS.as_bytes()).await?
        else {
            return Err(DictErr::Error);
        };
        let mut id_nr = start_id + 1;
        let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
        let mut out = Vec::with_capacity(foreigns.len());
        for mut f in foreigns {
            if f.id.is_empty() {
                f.id = format!("{}_ibfk_{id_nr}", table.name).into();
                id_nr += 1;
            }
            f.foreign_table_name = table.name.clone();
            let row = SysForeignRow::from_foreign(&f);
            self.store.insert(trx.id(), &sf, row.to_rec(sc)).await?;
            for i in 0..f.n_fields {
                let c = SysForeignColsRow {
                    id: f.id.clone(),
                    pos: i as u32,
                    for_col_name: f.foreign_col_names[i].clone(),
                    ref_col_name: f.referenced_col_names[i].clone(),
                };
                self.store.insert(trx.id(), &sfc, c.to_rec(sc)).await?;
            }
            trx.commit().await?;
            out.push(f);
        }
        Ok(out)
    }

    /// `ALTER TABLE name ADD [CONSTRAINT c] FOREIGN KEY ...` as 1.0.6's
    /// `row_table_add_foreign_constraints` runs it: the checks of
    /// `dict_create_foreign_constraints_low` (the columns exist; an index
    /// of the table and one of the referenced table start with them, with
    /// comparable types; `SET NULL` only on nullable columns; the
    /// referenced table exists unless `trx` does not check foreign keys),
    /// then the SYS_FOREIGN / SYS_FOREIGN_COLS rows
    /// ([`Self::add_foreigns_to_dictionary`], generated ids numbered after
    /// the highest `<table>_ibfk_<n>` of the table), then
    /// `dict_load_foreigns` to link them in the cache. Returns the
    /// constraint ids.
    ///
    /// Errors: `Error` if the table does not exist; `CannotAddConstraint`
    /// if a check fails (nothing is written then); `DuplicateKey` if a
    /// constraint id exists (the constraints before it are committed, as
    /// in 1.0.6). The caller rolls back on an error.
    pub async fn add_foreign_constraints<T: DictTrx>(
        &self,
        latch: &DictLatch,
        trx: &T,
        name: &[u8],
        specs: &[ForeignKeySpec],
    ) -> DictResult<Vec<DictName>> {
        let g = Self::x(latch)?;
        let l = self.loader();
        let Some(table) = l.table_get_low(g, name).await? else {
            return Err(DictErr::Error);
        };
        let db_len = dict_get_db_name_len(table.name.as_bytes());
        let db = &table.name.as_bytes()[..db_len];
        // dict_scan_col: the column of `t` called `c`
        // (case-insensitively), by its name in the table.
        let col_of = |t: &DictTable, c: &str| -> Option<DictName> {
            (0..t.n_def())
                .map(|i| t.col_name(i))
                .find(|n| n.as_bytes().eq_ignore_ascii_case(c.as_bytes()))
                .cloned()
        };
        let mut foreigns = Vec::with_capacity(specs.len());
        for spec in specs {
            let id = match &spec.name {
                Some(n) => {
                    let mut v = db.to_vec();
                    v.push(b'/');
                    v.extend_from_slice(n.as_bytes());
                    DictName::from(v)
                }
                None => DictName::from(Vec::new()),
            };
            let cols = spec
                .columns
                .iter()
                .map(|c| col_of(&table, c))
                .collect::<Option<Vec<_>>>()
                .ok_or(DictErr::CannotAddConstraint)?;
            let foreign_index =
                dict_foreign_find_index(&table, &cols, None, true, false)
                    .ok_or(DictErr::CannotAddConstraint)?
                    .clone();
            // dict_scan_table_name
            let ref_name = if spec.referenced_table.contains('/') {
                DictName::from(spec.referenced_table.as_str())
            } else {
                let mut v = db.to_vec();
                v.push(b'/');
                v.extend_from_slice(spec.referenced_table.as_bytes());
                DictName::from(v)
            };
            let ref_table = if ref_name == table.name {
                Some(table.clone())
            } else {
                l.table_get_low(g, ref_name.as_bytes()).await?
            };
            if ref_table.is_none() && trx.check_foreigns() {
                return Err(DictErr::CannotAddConstraint);
            }
            let ref_cols = match &ref_table {
                Some(rt) => spec
                    .referenced_columns
                    .iter()
                    .map(|c| col_of(rt, c))
                    .collect::<Option<Vec<_>>>()
                    .ok_or(DictErr::CannotAddConstraint)?,
                None => spec
                    .referenced_columns
                    .iter()
                    .map(|c| DictName::from(c.as_str()))
                    .collect(),
            };
            if cols.is_empty() || ref_cols.len() != cols.len() {
                return Err(DictErr::CannotAddConstraint);
            }
            let type_ = spec.type_();
            if (spec.on_delete == FkAction::SetNull
                || spec.on_update == FkAction::SetNull)
                && foreign_index.fields[..cols.len()]
                    .iter()
                    .any(|f| f.col().is_not_null())
            {
                return Err(DictErr::CannotAddConstraint);
            }
            if let Some(rt) = &ref_table {
                dict_foreign_find_index(
                    rt,
                    &ref_cols,
                    Some(&foreign_index),
                    true,
                    false,
                )
                .ok_or(DictErr::CannotAddConstraint)?;
            }
            foreigns.push(DictForeign {
                id,
                n_fields: cols.len(),
                type_,
                foreign_table_name: table.name.clone(),
                foreign_col_names: cols,
                referenced_table_name: ref_name,
                referenced_col_names: ref_cols,
                foreign_index: None,
                referenced_index: None,
            });
        }
        let highest = self.sys.table_get_highest_foreign_id(&table);
        let out = self
            .add_foreigns_to_dictionary(latch, trx, highest, &table, foreigns)
            .await?;
        l.load_foreigns(g, name, true).await?;
        Ok(out.into_iter().map(|f| f.id).collect())
    }

    /// `ib_database_create`: `false` for a name with a path separator;
    /// with `file_per_table`, the database directory.
    pub async fn create_database(&self, name: &str) -> bool {
        if name.contains('/') {
            return false;
        }
        !self.file_per_table || self.fil.mkdir(name).await
    }
}
