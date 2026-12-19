//! Cursors: `ib_cursor_*` and the tuple constructors that take a cursor
//! (`ib_clust_read_tuple_create` and friends, `ib_tuple_get_cluster_key`).
//!
//! Positioning and row operations follow the C conventions: a move past
//! either end is `Err(DB_END_OF_INDEX)`, a failed search is
//! `Err(DB_RECORD_NOT_FOUND)`.

use std::sync::Arc;

use super::{
    DbErr, Engine, Error, LckMode, MatchMode, Result, SrchMode, TableId,
    TableSchema, Trx, Tuple, TupleKind,
    api0eng::{EngineInner, TableMeta, not_yet},
};

/// `ib_crsr_t`: a cursor on one index of one table, optionally attached
/// to a transaction it borrows. Dropping it is `ib_cursor_close`.
pub struct Cursor<'t> {
    pub(crate) engine: Arc<EngineInner>,
    pub(crate) trx: Option<&'t Trx>,
    pub(crate) table: Arc<TableMeta>,
    /// Index into `table.indexes` (0 = clustered).
    pub(crate) index: usize,
    pub(crate) match_mode: MatchMode,
    pub(crate) lock_mode: LckMode,
    pub(crate) cluster_access: bool,
    pub(crate) simple_select: bool,
    pub(crate) positioned: bool,
}

impl Cursor<'static> {
    /// A cursor on the clustered index of a table that exists only as
    /// `schema` (with id `table_id`), not in storage, and with no
    /// transaction. The tuple constructors and the other calls that need
    /// no storage work; row operations return `DB_UNSUPPORTED`. Used by
    /// the C ABI tests (`innodb-capi`) to reach the tuple functions before
    /// tables can be opened. Not part of the supported API.
    #[doc(hidden)]
    pub fn detached(
        engine: &Engine,
        table_id: TableId,
        schema: TableSchema,
    ) -> Cursor<'static> {
        let table = Arc::new(TableMeta::new(table_id, schema));
        Cursor::new(engine.inner.clone(), None, table, 0)
    }
}

impl<'t> Cursor<'t> {
    pub(crate) fn new(
        engine: Arc<EngineInner>,
        trx: Option<&'t Trx>,
        table: Arc<TableMeta>,
        index: usize,
    ) -> Cursor<'t> {
        Cursor {
            engine,
            trx,
            table,
            index,
            match_mode: MatchMode::Closest,
            lock_mode: LckMode::None,
            cluster_access: false,
            simple_select: false,
            positioned: false,
        }
    }

    /// Table id of the cursor's table.
    pub fn table_id(&self) -> TableId {
        self.table.id
    }

    /// Name of the index the cursor is on.
    pub fn index_name(&self) -> &str {
        &self.table.indexes[self.index].name
    }

    /// True if the cursor is on the clustered index.
    pub fn is_clustered(&self) -> bool {
        self.index == 0
    }

    /// `ib_cursor_open_index_using_name`: a cursor on another index of the
    /// same table sharing this cursor's transaction. `DB_TABLE_NOT_FOUND`
    /// if the table has no index with that name.
    pub async fn open_index_using_name(
        &self,
        name: &str,
    ) -> Result<Cursor<'t>> {
        let index = self
            .table
            .indexes
            .iter()
            .position(|i| i.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                Error::with_context(
                    DbErr::TableNotFound,
                    format!("no index {name:?}"),
                )
            })?;
        Ok(Cursor::new(
            self.engine.clone(),
            self.trx,
            self.table.clone(),
            index,
        ))
    }

    /// `ib_cursor_reset`: drops cached state and detaches the transaction.
    pub async fn reset(&mut self) -> Result<()> {
        self.trx = None;
        self.positioned = false;
        Ok(())
    }

    /// `ib_cursor_close`.
    pub async fn close(self) -> Result<()> {
        Ok(())
    }

    /// `ib_cursor_attach_trx`. 1.0.6 asserts that no transaction is
    /// attached; here that is `DB_ERROR`.
    pub fn attach_trx(&mut self, trx: &'t Trx) -> Result<()> {
        if self.trx.is_some() {
            return Err(Error::with_context(
                DbErr::Error,
                "cursor already has a trx",
            ));
        }
        self.trx = Some(trx);
        Ok(())
    }

    fn require_trx(&self) -> Result<&'t Trx> {
        // 1.0.6 asserts a started trx on row operations.
        self.trx.ok_or_else(|| {
            Error::with_context(DbErr::Error, "no trx attached")
        })
    }

    /// `ib_cursor_insert_row`: inserts a row tuple.
    /// Errors include `DB_DATA_MISMATCH` (NULL in a NOT NULL column),
    /// `DB_DUPLICATE_KEY` and lock errors.
    pub async fn insert_row(&mut self, row: &Tuple) -> Result<()> {
        self.require_trx()?;
        // INTEGRATION(purge-lag): TrxSys::delay_dml_if_needed().await first (ib_execute_insert_query_graph).
        let _ = row;
        not_yet("ib_cursor_insert_row: row insert")
    }

    /// `ib_cursor_update_row`: updates the row the cursor is on from `old`
    /// to `new`. `DB_ERROR` on a secondary index without cluster access.
    pub async fn update_row(
        &mut self,
        old: &Tuple,
        new: &Tuple,
    ) -> Result<()> {
        self.require_trx()?;
        self.require_clustered_access()?;
        // INTEGRATION(purge-lag): TrxSys::delay_dml_if_needed().await first (ib_execute_update_query_graph).
        let _ = (old, new);
        not_yet("ib_cursor_update_row: row update")
    }

    /// `ib_cursor_delete_row`: delete-marks the row the cursor is on.
    /// `DB_RECORD_NOT_FOUND` if not positioned.
    pub async fn delete_row(&mut self) -> Result<()> {
        self.require_trx()?;
        self.require_clustered_access()?;
        // INTEGRATION(purge-lag): TrxSys::delay_dml_if_needed().await first (ib_execute_update_query_graph).
        not_yet("ib_cursor_delete_row: row update")
    }

    fn require_clustered_access(&self) -> Result<()> {
        if self.index != 0 && !self.cluster_access {
            return Err(Error::with_context(
                DbErr::Error,
                "secondary cursor without cluster access",
            ));
        }
        Ok(())
    }

    /// `ib_cursor_read_row`: copies the current row into `row`.
    /// `DB_RECORD_NOT_FOUND` if the cursor is not positioned.
    pub async fn read_row(&mut self, row: &mut Tuple) -> Result<()> {
        self.require_trx()?;
        // INTEGRATION(purge-lag): TrxSys::delay_dml_if_needed().await first (ib_execute_insert_query_graph).
        let _ = row;
        not_yet("ib_cursor_read_row: row select")
    }

    /// `ib_cursor_prev`. `DB_END_OF_INDEX` at the start of the index.
    pub async fn prev(&mut self) -> Result<()> {
        not_yet("ib_cursor_prev: row select")
    }

    /// `ib_cursor_next`. `DB_END_OF_INDEX` at the end of the index.
    pub async fn next(&mut self) -> Result<()> {
        not_yet("ib_cursor_next: row select")
    }

    /// `ib_cursor_first`. `DB_END_OF_INDEX` (or `DB_RECORD_NOT_FOUND`) on
    /// an empty index.
    pub async fn first(&mut self) -> Result<()> {
        not_yet("ib_cursor_first: row select")
    }

    /// `ib_cursor_last`.
    pub async fn last(&mut self) -> Result<()> {
        not_yet("ib_cursor_last: row select")
    }

    /// `ib_cursor_moveto`: positions on `key` with `mode` and the cursor's
    /// match mode. Returns the comparison of the key with the row landed on
    /// (`-1`, `0`, `1`, the C `*result`). Errors: `DB_RECORD_NOT_FOUND`,
    /// `DB_END_OF_INDEX`, lock errors.
    pub async fn moveto(
        &mut self,
        key: &Tuple,
        mode: SrchMode,
    ) -> Result<i32> {
        if key.kind() != TupleKind::Key {
            return Err(Error::with_context(
                DbErr::DataMismatch,
                "moveto needs a key tuple",
            ));
        }
        let _ = mode;
        not_yet("ib_cursor_moveto: row select")
    }

    /// `ib_cursor_set_match_mode`.
    pub fn set_match_mode(&mut self, mode: MatchMode) {
        self.match_mode = mode;
    }

    /// `ib_cursor_set_simple_select`.
    pub fn set_simple_select(&mut self) {
        self.simple_select = true;
    }

    /// `ib_cursor_truncate`: needs the exclusive schema latch; closes the
    /// cursor and returns the new table id.
    pub async fn truncate(self) -> Result<TableId> {
        let trx = self.require_trx()?;
        if !trx.schema_lock_is_exclusive() {
            return Err(Error::new(DbErr::SchemaNotLocked));
        }
        // INTEGRATION(dict): DictDdl::truncate_table (dict0ddl).
        not_yet("ib_cursor_truncate: DDL")
    }

    /// `ib_cursor_is_positioned`.
    pub fn is_positioned(&self) -> bool {
        self.positioned
    }

    /// `ib_cursor_lock`: table lock in `mode`, retried on lock waits.
    pub async fn lock(&mut self, mode: LckMode) -> Result<()> {
        self.require_trx()?;
        let _ = mode;
        not_yet("ib_cursor_lock: lock layer")
    }

    /// `ib_cursor_set_lock_mode`: takes IX (for `IB_LOCK_X`) or IS on the
    /// table and sets the row lock mode used by reads.
    pub async fn set_lock_mode(&mut self, mode: LckMode) -> Result<()> {
        self.require_trx()?;
        let _ = mode;
        not_yet("ib_cursor_set_lock_mode: lock layer")
    }

    /// `ib_cursor_set_cluster_access`: reads on a secondary index also
    /// fetch the clustered row.
    pub fn set_cluster_access(&mut self) {
        self.cluster_access = true;
    }

    /// `ib_cursor_stmt_begin`: marks the start of a new statement.
    pub fn stmt_begin(&mut self) {}

    fn tuple(
        &self,
        kind: TupleKind,
        index: usize,
        fields: Vec<usize>,
        n_user: usize,
    ) -> Tuple {
        let meta: Arc<[_]> =
            fields.iter().map(|f| self.table.field_meta(*f)).collect();
        let index = &self.table.indexes[index];
        Tuple::new(kind, index.id, index.clustered, meta, n_user)
    }

    /// `ib_clust_read_tuple_create`: every column of the table, user
    /// columns first, then `DB_ROW_ID`, `DB_TRX_ID`, `DB_ROLL_PTR`.
    pub fn clust_read_tuple_create(&self) -> Tuple {
        let n_user = self.table.n_user_cols();
        let fields = (0..n_user + super::IB_N_SYS_COLS).collect();
        self.tuple(TupleKind::Row, 0, fields, n_user)
    }

    /// `ib_clust_search_tuple_create`: the user-defined ordering fields of
    /// the clustered index.
    pub fn clust_search_tuple_create(&self) -> Tuple {
        let fields = self.table.indexes[0].key_fields.clone();
        let n = fields.len();
        self.tuple(TupleKind::Key, 0, fields, n)
    }

    /// `ib_sec_read_tuple_create`: every field of the cursor's index.
    pub fn sec_read_tuple_create(&self) -> Tuple {
        let fields = self.table.index_fields(self.index);
        let n = fields.len();
        self.tuple(TupleKind::Row, self.index, fields, n)
    }

    /// `ib_sec_search_tuple_create`: `n_unique_in_tree` fields of the
    /// cursor's index; `ib_tuple_get_n_user_cols` reports the user-defined
    /// ones.
    pub fn sec_search_tuple_create(&self) -> Tuple {
        let fields = self.table.unique_fields(self.index);
        let n_user = self.table.indexes[self.index].key_fields.len();
        self.tuple(TupleKind::Key, self.index, fields, n_user)
    }

    /// `ib_tuple_get_cluster_key`: a clustered search tuple holding a copy
    /// of the primary-key fields of the secondary key tuple `src`.
    /// `DB_ERROR` if `src` is not a key tuple or is already clustered;
    /// `DB_DATA_MISMATCH` if it belongs to another table.
    pub fn tuple_get_cluster_key(&self, src: &Tuple) -> Result<Tuple> {
        if src.kind() != TupleKind::Key || src.is_clustered() {
            return Err(Error::new(DbErr::Error));
        }
        let src_index = self
            .table
            .indexes
            .iter()
            .position(|i| i.id == src.index_id())
            .ok_or_else(|| Error::new(DbErr::DataMismatch))?;
        let src_fields = self.table.unique_fields(src_index);
        let mut dst = self.clust_search_tuple_create();
        for (i, f) in self.table.indexes[0].key_fields.iter().enumerate() {
            if let Some(pos) = src_fields.iter().position(|x| x == f) {
                let v = src.col_get_value(pos)?.map(<[u8]>::to_vec);
                dst.set_raw(i, v);
            }
        }
        Ok(dst)
    }
}
