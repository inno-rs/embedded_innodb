//! Transactions: `ib_trx_*`, savepoints, table locks, schema latches and
//! the DDL calls that run inside a user transaction.
//!
//! A [`Trx`] is used through `&self` so that cursors can borrow it
//! (`Cursor<'t>` holds `&'t Trx`); committing or rolling back consumes the
//! transaction, so the borrow checker rejects ending a transaction while
//! one of its cursors is still open.

use std::{ops::ControlFlow, sync::Arc};

use parking_lot::Mutex;

use super::{
    ColAttr, ColType, DbErr, Error, IndexId, IndexSchema, LckMode, Result,
    SchemaVisitorVersion, TableId, TableSchema, TblFmt, TrxLevel, TrxState,
    api0eng::{EngineInner, not_yet},
    api0sch::table_name_check,
};

/// Dictionary latch held by a transaction (`trx->dict_operation_lock_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchemaLatch {
    None,
    Shared,
    Exclusive,
}

pub(crate) struct TrxInner {
    pub(crate) state: TrxState,
    pub(crate) level: TrxLevel,
    pub(crate) schema_latch: SchemaLatch,
}

/// `ib_trx_t`. Dropping a transaction that was not committed or rolled
/// back is `ib_trx_release` (the engine rolls it back).
pub struct Trx {
    pub(crate) engine: Arc<EngineInner>,
    pub(crate) inner: Mutex<TrxInner>,
}

/// Callbacks of `ib_table_schema_visit` (`ib_schema_visitor_t`). Return
/// `ControlFlow::Break(())` to stop the walk; the visit then fails with
/// `DB_ERROR`, as a non-zero C callback return does.
pub trait SchemaVisitor {
    /// Which callbacks run (`ib_schema_visitor_version_t`).
    fn version(&self) -> SchemaVisitorVersion;

    /// Table header: name, format, page size, column and index counts.
    fn table(
        &mut self,
        name: &str,
        format: TblFmt,
        page_size: u32,
        n_cols: usize,
        n_indexes: usize,
    ) -> ControlFlow<()>;

    /// One user column.
    fn table_col(
        &mut self,
        name: &str,
        col_type: ColType,
        len: u32,
        attr: ColAttr,
    ) -> ControlFlow<()> {
        let _ = (name, col_type, len, attr);
        ControlFlow::Continue(())
    }

    /// One index.
    fn index(
        &mut self,
        name: &str,
        clustered: bool,
        unique: bool,
        n_cols: usize,
    ) -> ControlFlow<()> {
        let _ = (name, clustered, unique, n_cols);
        ControlFlow::Continue(())
    }

    /// One index column.
    fn index_col(&mut self, name: &str, prefix_len: u32) -> ControlFlow<()> {
        let _ = (name, prefix_len);
        ControlFlow::Continue(())
    }
}

impl Trx {
    /// `ib_trx_state`.
    pub fn state(&self) -> TrxState {
        self.inner.lock().state
    }

    /// Isolation level the transaction was (last) started with.
    pub fn level(&self) -> TrxLevel {
        self.inner.lock().level
    }

    /// `ib_trx_start`: restarts a handle in `IB_TRX_NOT_STARTED` state
    /// (for example after the deadlock detector rolled it back).
    /// `DB_ERROR` if it is already active.
    pub async fn start(&self, level: TrxLevel) -> Result<()> {
        if self.state() != TrxState::NotStarted {
            return Err(Error::with_context(DbErr::Error, "trx is active"));
        }
        let _ = level;
        not_yet("ib_trx_start: trx/undo layer")
    }

    /// `ib_trx_release`: frees a handle, typically one already rolled back
    /// by deadlock or timeout.
    pub async fn release(self) -> Result<()> {
        not_yet("ib_trx_release: trx layer")
    }

    /// `ib_trx_commit`.
    pub async fn commit(self) -> Result<()> {
        not_yet("ib_trx_commit: trx/undo/redo layers")
    }

    /// `ib_trx_rollback`.
    pub async fn rollback(self) -> Result<()> {
        not_yet("ib_trx_rollback: undo layer")
    }

    /// `ib_savepoint_take`: replaces any savepoint with the same name
    /// (compared as bytes). The C function asserts a non-empty name; here
    /// an empty name is `DB_INVALID_INPUT`.
    pub async fn savepoint_take(&self, name: &[u8]) -> Result<()> {
        if name.is_empty() {
            return Err(Error::new(DbErr::InvalidInput));
        }
        not_yet("ib_savepoint_take: undo layer")
    }

    /// `ib_savepoint_release`. `DB_NO_SAVEPOINT` if there is none.
    pub async fn savepoint_release(&self, name: &[u8]) -> Result<()> {
        let _ = name;
        not_yet("ib_savepoint_release: undo layer")
    }

    /// `ib_savepoint_rollback`: partial rollback; later savepoints are
    /// freed, locks are kept. `None` rolls back to the first savepoint.
    /// Errors: `DB_NO_SAVEPOINT`, `DB_ERROR` (trx not started).
    pub async fn savepoint_rollback(&self, name: Option<&[u8]>) -> Result<()> {
        let _ = name;
        not_yet("ib_savepoint_rollback: undo layer")
    }

    /// `ib_table_lock`. Only `IB_LOCK_IS` and `IB_LOCK_IX` are allowed
    /// (1.0.6 asserts; here `DB_INVALID_INPUT`).
    pub async fn table_lock(
        &self,
        table_id: TableId,
        mode: LckMode,
    ) -> Result<()> {
        if !matches!(mode, LckMode::Is | LckMode::Ix) {
            return Err(Error::with_context(
                DbErr::InvalidInput,
                "ib_table_lock accepts only IS or IX",
            ));
        }
        let _ = table_id;
        not_yet("ib_table_lock: lock layer")
    }

    /// `ib_schema_lock_shared`: always succeeds in 1.0.6, even when the
    /// exclusive latch is held (it then does nothing).
    pub async fn schema_lock_shared(&self) -> Result<()> {
        // INTEGRATION(dict): DictSys::freeze_data_dictionary (dict0dict).
        not_yet("ib_schema_lock_shared: dictionary latch")
    }

    /// `ib_schema_lock_exclusive`. `DB_SCHEMA_NOT_LOCKED` if the shared
    /// latch is held.
    pub async fn schema_lock_exclusive(&self) -> Result<()> {
        if self.inner.lock().schema_latch == SchemaLatch::Shared {
            return Err(Error::new(DbErr::SchemaNotLocked));
        }
        // INTEGRATION(dict): DictSys::lock_data_dictionary (dict0dict).
        not_yet("ib_schema_lock_exclusive: dictionary latch")
    }

    /// `ib_schema_lock_is_exclusive`.
    pub fn schema_lock_is_exclusive(&self) -> bool {
        self.inner.lock().schema_latch == SchemaLatch::Exclusive
    }

    /// `ib_schema_lock_is_shared`.
    pub fn schema_lock_is_shared(&self) -> bool {
        self.inner.lock().schema_latch == SchemaLatch::Shared
    }

    /// `ib_schema_unlock`. `DB_SCHEMA_NOT_LOCKED` if no latch is held.
    pub async fn schema_unlock(&self) -> Result<()> {
        if self.inner.lock().schema_latch == SchemaLatch::None {
            return Err(Error::new(DbErr::SchemaNotLocked));
        }
        // INTEGRATION(dict): drop the DictLatch held by the transaction.
        not_yet("ib_schema_unlock: dictionary latch")
    }

    fn require_exclusive(&self) -> Result<()> {
        if !self.schema_lock_is_exclusive() {
            return Err(Error::new(DbErr::SchemaNotLocked));
        }
        Ok(())
    }

    /// `ib_table_create`: needs the exclusive schema latch
    /// (`DB_SCHEMA_NOT_LOCKED`). If the table exists, 1.0.6 returns
    /// `DB_TABLE_IS_BEING_USED`; the Rust API reports that as
    /// `Err(DB_TABLE_IS_BEING_USED)` and the id is obtained with
    /// [`super::Engine::table_get_id`]. `DB_SCHEMA_ERROR` for a schema
    /// without columns or with an index without columns.
    pub async fn table_create(&self, schema: &TableSchema) -> Result<TableId> {
        self.require_exclusive()?;
        if schema.columns().is_empty()
            || schema.indexes().iter().any(|i| i.columns().is_empty())
        {
            return Err(Error::new(DbErr::SchemaError));
        }
        // INTEGRATION(dict): DictDdl::create_table, then DictDdl::create_index per index (dict0crea).
        not_yet("ib_table_create: dictionary, fsp and btr layers")
    }

    /// `ib_table_rename`.
    pub async fn table_rename(
        &self,
        old_name: &str,
        new_name: &str,
    ) -> Result<()> {
        table_name_check(old_name)?;
        table_name_check(new_name)?;
        // INTEGRATION(dict): DictDdl::rename_table (dict0ddl).
        not_yet("ib_table_rename: DDL")
    }

    /// `ib_table_drop`: needs the exclusive schema latch.
    /// `DB_TABLE_NOT_FOUND` if the table does not exist.
    pub async fn table_drop(&self, name: &str) -> Result<()> {
        self.require_exclusive()?;
        let _ = name;
        // INTEGRATION(dict): DictDdl::drop_table (dict0ddl).
        not_yet("ib_table_drop: DDL")
    }

    /// `ib_index_schema_create`: a standalone index definition on an
    /// existing table, for [`Self::index_create`]. Errors:
    /// `DB_SCHEMA_NOT_LOCKED`, `DB_INVALID_INPUT` (`GEN_CLUST_INDEX`),
    /// `DB_TABLE_NOT_FOUND`, `DB_DUPLICATE_KEY` (index name exists).
    pub async fn index_schema_create(
        &self,
        name: &str,
        table_name: &str,
    ) -> Result<IndexSchema> {
        self.require_exclusive()?;
        IndexSchema::new(name, table_name)?;
        not_yet("ib_index_schema_create: dictionary")
    }

    /// `ib_index_create`: builds the index (a clustered definition rebuilds
    /// the table) and returns its packed id.
    pub async fn index_create(&self, schema: &IndexSchema) -> Result<IndexId> {
        self.require_exclusive()?;
        let _ = schema;
        // INTEGRATION(dict): DictDdl::create_index (dict0crea); filling it needs row merge.
        not_yet("ib_index_create: row merge / DDL")
    }

    /// `ib_index_drop`: needs the exclusive schema latch.
    pub async fn index_drop(&self, index_id: IndexId) -> Result<()> {
        self.require_exclusive()?;
        let _ = index_id;
        // INTEGRATION(dict): DictDdl::drop_index (dict0ddl).
        not_yet("ib_index_drop: DDL")
    }

    /// `ib_table_schema_visit`: needs the exclusive schema latch. A
    /// `Break` from the visitor ends the walk with `DB_ERROR`.
    pub async fn table_schema_visit(
        &self,
        name: &str,
        visitor: &mut dyn SchemaVisitor,
    ) -> Result<()> {
        self.require_exclusive()?;
        let _ = (name, visitor);
        not_yet("ib_table_schema_visit: dictionary")
    }

    /// `ib_schema_tables_iterate`: calls `visitor` with every table name in
    /// `SYS_TABLES` order; `Break` stops the scan (and is not an error).
    pub async fn schema_tables_iterate(
        &self,
        visitor: &mut dyn FnMut(&str) -> ControlFlow<()>,
    ) -> Result<()> {
        self.require_exclusive()?;
        let _ = visitor;
        not_yet("ib_schema_tables_iterate: dictionary scan")
    }
}
