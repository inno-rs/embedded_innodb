//! The engine handle: lifecycle (`ib_init`, `ib_startup`, `ib_shutdown`),
//! database and table DDL that does not take a user transaction, cursor
//! opening, status variables and miscellany.
//!
//! **Status.** `Engine::startup` returns `DB_UNSUPPORTED` until the boot
//! layers exist (L1-L6 of `docs/compat/ROADMAP.md`: data files, redo log,
//! fsp, B-trees and the SYS_* dictionary). Every method of [`Engine`],
//! [`crate::api::Trx`] and [`crate::api::Cursor`] that needs storage
//! likewise returns `DB_UNSUPPORTED`. The validation that 1.0.6 performs
//! before touching storage (names, enum ranges, config rules) is real.

use std::{cmp::Ordering, sync::Arc};

use parking_lot::Mutex;

use super::{
    ColAttr, ColMeta, ColType, Config, Cursor, DbErr, Error, IndexId, LckMode,
    Result, ShutdownMode, TableId, TableSchema, Trx, TrxLevel,
    api0cfg::file_format_id, api0sch::table_name_check,
};

/// `ib_client_cmp_t`: comparison hook for BLOB, DECIMAL and client types,
/// installed with `ib_set_client_compare`. Returns the ordering of `a`
/// relative to `b`.
pub type ClientCompare = fn(meta: &ColMeta, a: &[u8], b: &[u8]) -> Ordering;

/// `ib_default_compare`: memcmp on the common prefix, then length.
pub fn default_compare(_meta: &ColMeta, a: &[u8], b: &[u8]) -> Ordering {
    a.cmp(b)
}

/// The 41 status variables of `ib_status_get_i64`, in 1.0.6 order.
pub const STATUS_VARIABLES: [&str; 41] = [
    "read_req_pending",
    "write_req_pending",
    "fsync_req_pending",
    "write_req_done",
    "read_req_done",
    "fsync_req_done",
    "bytes_total_written",
    "bytes_total_read",
    "buffer_pool_current_size",
    "buffer_pool_data_pages",
    "buffer_pool_dirty_pages",
    "buffer_pool_misc_pages",
    "buffer_pool_free_pages",
    "buffer_pool_read_reqs",
    "buffer_pool_reads",
    "buffer_pool_waited_for_free",
    "buffer_pool_pages_flushed",
    "buffer_pool_write_reqs",
    "buffer_pool_total_pages",
    "buffer_pool_pages_read",
    "buffer_pool_pages_written",
    "double_write_pages_written",
    "double_write_invoked",
    "log_buffer_slot_waits",
    "log_write_reqs",
    "log_write_flush_count",
    "log_bytes_written",
    "log_fsync_req_done",
    "log_write_req_pending",
    "log_fsync_req_pending",
    "lock_row_waits",
    "lock_row_waiting",
    "lock_total_wait_time_in_secs",
    "lock_wait_time_avg_in_secs",
    "lock_max_wait_time_in_secs",
    "row_total_read",
    "row_total_inserted",
    "row_total_updated",
    "row_total_deleted",
    "page_size",
    "have_atomic_builtins",
];

/// `DB_UNSUPPORTED` for an entry point whose storage layers are missing.
pub(crate) fn not_yet<T>(what: &str) -> Result<T> {
    Err(Error::unsupported(what))
}

/// Field number of the system columns in a clustered row tuple, relative
/// to the number of user columns.
pub(crate) const SYS_ROW_ID: usize = 0;
pub(crate) const SYS_TRX_ID: usize = 1;
pub(crate) const SYS_ROLL_PTR: usize = 2;

/// API-level description of one index of an open table, derived from the
/// dictionary.
#[derive(Debug, Clone)]
pub(crate) struct IndexMeta {
    pub(crate) id: IndexId,
    pub(crate) name: String,
    pub(crate) clustered: bool,
    pub(crate) unique: bool,
    /// Field numbers of the user-defined key columns. A field number
    /// `>= n_user_cols` is a system column (`DB_ROW_ID` for
    /// `GEN_CLUST_INDEX`).
    pub(crate) key_fields: Vec<usize>,
}

/// API-level description of an open table.
#[derive(Debug, Clone)]
pub(crate) struct TableMeta {
    pub(crate) id: TableId,
    pub(crate) schema: TableSchema,
    /// Clustered index first, then secondary indexes.
    pub(crate) indexes: Vec<IndexMeta>,
}

impl TableMeta {
    /// Derives the index layout from a schema the way `ib_table_create`
    /// does: the declared clustered index, or `GEN_CLUST_INDEX` on
    /// `DB_ROW_ID`, then the secondary indexes in declaration order.
    pub(crate) fn new(id: TableId, schema: TableSchema) -> TableMeta {
        let n_user = schema.columns().len();
        let field = |name: &str| schema.column_index(name).expect("validated");
        let to_meta = |no: u32, s: &super::IndexSchema| IndexMeta {
            id: IndexId::pack(id.0 as u32, no),
            name: s.name().to_owned(),
            clustered: s.is_clustered(),
            unique: s.is_unique(),
            key_fields: s.columns().iter().map(|c| field(&c.name)).collect(),
        };
        let mut indexes = Vec::new();
        match schema.clustered_index() {
            Some(c) => indexes.push(to_meta(0, c)),
            None => indexes.push(IndexMeta {
                id: IndexId::pack(id.0 as u32, 0),
                name: super::GEN_CLUST_INDEX.to_owned(),
                clustered: true,
                unique: true,
                key_fields: vec![n_user + SYS_ROW_ID],
            }),
        }
        let secondary = schema.indexes().iter().filter(|i| !i.is_clustered());
        for (n, s) in secondary.enumerate() {
            indexes.push(to_meta(n as u32 + 1, s));
        }
        TableMeta { id, schema, indexes }
    }

    pub(crate) fn n_user_cols(&self) -> usize {
        self.schema.columns().len()
    }

    /// Metadata of a field number (user column or system column).
    pub(crate) fn field_meta(&self, field: usize) -> ColMeta {
        let n_user = self.n_user_cols();
        if let Some(c) = self.schema.columns().get(field) {
            return ColMeta {
                col_type: c.col_type,
                attr: c.attr,
                type_len: c.len,
                client_type: c.client_type,
            };
        }
        let type_len = match field - n_user {
            SYS_ROW_ID | SYS_TRX_ID => 6,
            _ => 7,
        };
        ColMeta {
            col_type: ColType::Sys,
            attr: ColAttr::NOT_NULL,
            type_len,
            client_type: 0,
        }
    }

    /// Fields stored in an index record, in order: the key fields, then
    /// (secondary indexes) the clustered key fields not already present.
    pub(crate) fn index_fields(&self, index: usize) -> Vec<usize> {
        let mut f = self.indexes[index].key_fields.clone();
        if index != 0 {
            for k in &self.indexes[0].key_fields {
                if !f.contains(k) {
                    f.push(*k);
                }
            }
        }
        f
    }

    /// Fields that make an index entry unique in the tree
    /// (`n_unique_in_tree`): the key fields of a unique index, otherwise
    /// all of [`Self::index_fields`].
    pub(crate) fn unique_fields(&self, index: usize) -> Vec<usize> {
        if self.indexes[index].unique {
            self.indexes[index].key_fields.clone()
        } else {
            self.index_fields(index)
        }
    }
}

pub(crate) struct EngineInner {
    pub(crate) config: Mutex<Config>,
    pub(crate) client_compare: Mutex<ClientCompare>,
}

/// A started engine instance: the Rust form of the process-wide state that
/// `ib_init` / `ib_startup` create in C. Several engines, each with its own
/// directories, may exist in one process (the C ABI will wrap exactly one).
#[derive(Clone)]
pub struct Engine {
    pub(crate) inner: Arc<EngineInner>,
}

impl Engine {
    /// `ib_startup`: creates or opens the data files and redo logs, runs
    /// recovery and starts background tasks.
    ///
    /// `file_format` is a format name (`"Antelope"`, `"Barracuda"`,
    /// case-insensitive) or `None` for Antelope; an unknown name gives
    /// `DB_UNSUPPORTED`, as in 1.0.6.
    ///
    /// **Not implemented yet:** always `DB_UNSUPPORTED` after validation.
    pub async fn startup(
        config: Config,
        file_format: Option<&str>,
    ) -> Result<Engine> {
        if let Some(f) = file_format
            && file_format_id(f).is_none()
        {
            return Err(Error::with_context(
                DbErr::Unsupported,
                format!("unknown file format {f:?}"),
            ));
        }
        let _ = config;
        not_yet("ib_startup: boot (data files, redo, fsp, dictionary)")
    }

    #[allow(dead_code)]
    fn started(mut config: Config) -> Engine {
        config.mark_started();
        Engine {
            inner: Arc::new(EngineInner {
                config: Mutex::new(config),
                client_compare: Mutex::new(default_compare),
            }),
        }
    }

    /// An engine handle with **no storage behind it**: calls validate
    /// their arguments as usual and return `DB_UNSUPPORTED` wherever they
    /// would need storage. The C ABI (`innodb-capi`) delegates to one
    /// before `ib_startup` has succeeded. Not part of the supported API.
    #[doc(hidden)]
    pub fn detached(config: Config) -> Engine {
        Engine {
            inner: Arc::new(EngineInner {
                config: Mutex::new(config),
                client_compare: Mutex::new(default_compare),
            }),
        }
    }

    /// `ib_shutdown`.
    pub async fn shutdown(self, mode: ShutdownMode) -> Result<()> {
        let _ = mode;
        not_yet("ib_shutdown")
    }

    /// `ib_cfg_get` on a running engine.
    pub fn cfg_get(&self, name: &str) -> Result<super::CfgValue> {
        self.inner.config.lock().get(name)
    }

    /// `ib_cfg_set` on a running engine: variables that are read-only
    /// after startup give `DB_READONLY`.
    pub fn cfg_set(&self, name: &str, value: super::CfgValue) -> Result<()> {
        // INTEGRATION(purge-lag): "max_purge_lag" (at startup and here) -> TrxSys::set_max_purge_lag.
        self.inner.config.lock().set(name, value)
    }

    /// `ib_trx_begin`: starts a transaction at the given isolation level.
    pub async fn trx_begin(&self, level: TrxLevel) -> Result<Trx> {
        let _ = level;
        not_yet("ib_trx_begin: trx/undo layer")
    }

    /// `ib_database_create`. 1.0.6 returns `IB_FALSE` when the name
    /// contains a path separator; here that is `DB_INVALID_INPUT`. With
    /// `file_per_table` it creates the database directory.
    pub async fn database_create(&self, name: &str) -> Result<()> {
        if name.contains(['/', '\\']) {
            return Err(Error::with_context(
                DbErr::InvalidInput,
                "database name contains a path separator",
            ));
        }
        // INTEGRATION(dict): DictDdl::create_database (dict0crea) with a DdlFil.
        not_yet("ib_database_create: fil layer")
    }

    /// `ib_database_drop`: drops every table of the database, each in its
    /// own transaction. `DB_INVALID_INPUT` for an empty name.
    pub async fn database_drop(&self, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::new(DbErr::InvalidInput));
        }
        // INTEGRATION(dict): DictDdl::drop_database (dict0ddl).
        not_yet("ib_database_drop: dictionary and DDL")
    }

    /// `ib_table_truncate`: truncates in an internal transaction and
    /// returns the new table id.
    pub async fn table_truncate(&self, name: &str) -> Result<TableId> {
        table_name_check(name)?;
        // INTEGRATION(dict): DictDdl::truncate_table (dict0ddl).
        not_yet("ib_table_truncate: DDL")
    }

    /// `ib_table_get_id`. `DB_TABLE_NOT_FOUND` if the table is unknown.
    pub async fn table_get_id(&self, name: &str) -> Result<TableId> {
        let _ = name;
        not_yet("ib_table_get_id: dictionary")
    }

    /// `ib_index_get_id`: the packed id of `index_name` on `table_name`.
    pub async fn index_get_id(
        &self,
        table_name: &str,
        index_name: &str,
    ) -> Result<IndexId> {
        let _ = (table_name, index_name);
        not_yet("ib_index_get_id: dictionary")
    }

    /// `ib_cursor_open_table`: a cursor on the clustered index. `trx` may
    /// be `None` and attached later with [`Cursor::attach_trx`].
    pub async fn open_table<'t>(
        &self,
        name: &str,
        trx: Option<&'t Trx>,
    ) -> Result<Cursor<'t>> {
        let _ = (name, trx);
        not_yet("ib_cursor_open_table: dictionary and row layer")
    }

    /// `ib_cursor_open_table_using_id`.
    pub async fn open_table_using_id<'t>(
        &self,
        id: TableId,
        trx: Option<&'t Trx>,
    ) -> Result<Cursor<'t>> {
        let _ = (id, trx);
        not_yet("ib_cursor_open_table_using_id: dictionary and row layer")
    }

    /// `ib_cursor_open_index_using_id`: the packed id selects table and
    /// index.
    pub async fn open_index_using_id<'t>(
        &self,
        id: IndexId,
        trx: Option<&'t Trx>,
    ) -> Result<Cursor<'t>> {
        let _ = (id, trx);
        not_yet("ib_cursor_open_index_using_id: dictionary and row layer")
    }

    /// `ib_table_lock` without a cursor; see [`Trx::table_lock`].
    pub async fn table_lock(
        &self,
        trx: &Trx,
        table_id: TableId,
        mode: LckMode,
    ) -> Result<()> {
        trx.table_lock(table_id, mode).await
    }

    /// `ib_status_get_i64`. Lookup is case-insensitive; `DB_NOT_FOUND`
    /// for an unknown name.
    pub fn status_get_i64(&self, name: &str) -> Result<i64> {
        if !STATUS_VARIABLES.iter().any(|s| s.eq_ignore_ascii_case(name)) {
            return Err(Error::new(DbErr::NotFound));
        }
        not_yet("ib_status_get_i64: engine counters")
    }

    /// `ib_set_client_compare`.
    pub fn set_client_compare(&self, f: ClientCompare) {
        *self.inner.client_compare.lock() = f;
    }

    /// `ib_exec_sql`: internal InnoDB SQL. Deferred (needs the SQL
    /// parser); always `DB_UNSUPPORTED`.
    pub async fn exec_sql(&self, sql: &str) -> Result<()> {
        let _ = sql;
        not_yet("ib_exec_sql: internal SQL parser is out of scope")
    }

    /// `ib_exec_ddl_sql`: as [`Self::exec_sql`] under the dictionary latch.
    pub async fn exec_ddl_sql(&self, sql: &str) -> Result<()> {
        let _ = sql;
        not_yet("ib_exec_ddl_sql: internal SQL parser is out of scope")
    }
}
