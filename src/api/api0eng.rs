//! The engine handle: lifecycle (`ib_init`, `ib_startup`, `ib_shutdown`),
//! database and table DDL that does not take a user transaction, cursor
//! opening, status variables and miscellany.
//!
//! `Engine::startup` runs `srv::Srv::startup` (1.0.6's
//! `innobase_start_or_create`) with the `ib_cfg_*` variables; a
//! *detached* engine (the C ABI before `ib_startup`) has no storage and
//! returns `DB_UNSUPPORTED` from every call that needs it.

use std::{
    ops::RangeInclusive,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use parking_lot::Mutex;

use crate::{
    buf::pool::{Eviction, ReadAhead, ScanMode, api::BufferPool},
    dict::dict0mem::DictTable,
    innodb::innodb0types::{Lsn, UNIV_PAGE_SIZE},
    os::os0io::{IoBackend, IoBackendKind},
    srv::{
        DataFilePath, FlushMethod, KeyFormat, PageFormat, PageSplit, Srv,
        SrvConfig, SrvShutdown, SrvStartup,
        srv0conf::{DEFAULT_ROLLBACK_SEGMENTS, buffer_pool_pages},
        srv0engine::SrvStats,
    },
    trx::{trx0finish::finish_uncounted, trx0sys::TRX_SYS_MAX_RSEGS},
};

use super::{
    CfgValue, ColAttr, ColMeta, ColType, Config, Cursor, DbErr, Error,
    HistoryRetention, IndexId, LckMode, RecoveryLevel, Result, ShutdownMode,
    TableId, TableSchema, TblFmt, Trx, TrxLevel,
    api0cfg::{FILE_FORMATS, file_format_id, pool_impl},
    api0ddl::{
        Lookup, col_attr, is_hidden, lookup_any_table, lookup_table,
        pack_index_id, table_format, with_open_table,
    },
    api0err::pool_bytes,
    api0sch::{normalize_table_name, table_name_check, table_schema_check},
};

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

/// The value of status variable `name` (one of [`STATUS_VARIABLES`]).
pub(super) fn status_value(srv: &Srv, name: &str) -> i64 {
    let p = srv.stack.pool.stats();
    let ld = |a: &AtomicU64| a.load(Ordering::Relaxed) as i64;
    let sum = |get: fn(&SrvStats) -> &AtomicU64| {
        srv.stats.sum(|s| get(s).load(Ordering::Relaxed)) as i64
    };
    let (fil, log) = (srv.stack.pool.fil(), srv.log.stats());
    let locks = srv.lock_sys.row_waits();
    let page = UNIV_PAGE_SIZE as i64;
    let written = (p.pages_written + p.dblwr_writes) as i64;
    match name {
        "read_req_pending" => ld(&fil.pending_reads),
        "write_req_pending" => {
            ld(&fil.pending_writes)
                + ld(&log.pending_writes)
                + ld(&log.pending_checkpoints)
        }
        "fsync_req_pending" => {
            ld(&fil.pending_fsyncs) + ld(&log.pending_fsyncs)
        }
        "log_buffer_slot_waits" => ld(&log.waits),
        "log_write_req_pending" => ld(&log.pending_writes),
        "log_fsync_req_pending" => ld(&log.pending_fsyncs),
        "lock_row_waits" => ld(&locks.count),
        "lock_row_waiting" => ld(&locks.waiting),
        // In milliseconds, as in 1.0.6, although the names say seconds.
        "lock_total_wait_time_in_secs" => ld(&locks.total_us) / 1000,
        "lock_wait_time_avg_in_secs" => {
            ld(&locks.total_us) / 1000 / ld(&locks.count).max(1)
        }
        "lock_max_wait_time_in_secs" => ld(&locks.max_us) / 1000,
        "write_req_done" => written,
        "read_req_done" => p.reads as i64,
        "fsync_req_done" | "log_write_flush_count" | "log_fsync_req_done" => {
            sum(|s| &s.log_flushes)
        }
        "bytes_total_written" => written * page,
        "bytes_total_read" => p.reads as i64 * page,
        "buffer_pool_current_size" | "buffer_pool_total_pages" => {
            p.pages_total as i64
        }
        "buffer_pool_data_pages" => p.pages_data as i64,
        "buffer_pool_dirty_pages" => p.pages_dirty as i64,
        "buffer_pool_misc_pages" => {
            p.pages_total.saturating_sub(p.pages_free + p.pages_data) as i64
        }
        "buffer_pool_free_pages" => p.pages_free as i64,
        "buffer_pool_read_reqs" => p.read_requests as i64,
        "buffer_pool_reads" | "buffer_pool_pages_read" => p.reads as i64,
        "buffer_pool_waited_for_free" => p.waited_for_free as i64,
        "buffer_pool_pages_flushed"
        | "buffer_pool_write_reqs"
        | "buffer_pool_pages_written" => p.pages_written as i64,
        "double_write_pages_written" => p.dblwr_pages_written as i64,
        "double_write_invoked" => p.dblwr_writes as i64,
        "log_write_reqs" => sum(|s| &s.log_write_reqs),
        "log_bytes_written" => srv.log.flushed_to_disk_lsn() as i64,
        "row_total_read" => sum(|s| &s.rows_read),
        "row_total_inserted" => sum(|s| &s.rows_inserted),
        "row_total_updated" => sum(|s| &s.rows_updated),
        "row_total_deleted" => sum(|s| &s.rows_deleted),
        "page_size" => page,
        "have_atomic_builtins" => 1,
        _ => unreachable!("{name} is not in STATUS_VARIABLES"),
    }
}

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
    /// `DictIndex::first_id`, by which tuples are compared.
    pub(crate) first_id: u64,
    pub(crate) name: String,
    pub(crate) clustered: bool,
    pub(crate) unique: bool,
    /// Field numbers of the user-defined key columns. A field number
    /// `>= n_user_cols` is a system column (`DB_ROW_ID` for
    /// `GEN_CLUST_INDEX`).
    pub(crate) key_fields: Vec<usize>,
    /// Every field of an index record (`dict_index_t::fields`), when
    /// known from the dictionary.
    pub(crate) all_fields: Option<Vec<usize>>,
    /// `dict_index_get_n_unique_in_tree`, when known from the
    /// dictionary.
    pub(crate) n_unique_in_tree: Option<usize>,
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
            first_id: IndexId::pack(id.0 as u32, no).0,
            name: s.name().to_owned(),
            clustered: s.is_clustered(),
            unique: s.is_unique(),
            key_fields: s.columns().iter().map(|c| field(&c.name)).collect(),
            all_fields: None,
            n_unique_in_tree: None,
        };
        let mut indexes = Vec::new();
        match schema.clustered_index() {
            Some(c) => indexes.push(to_meta(0, c)),
            None => indexes.push(IndexMeta {
                id: IndexId::pack(id.0 as u32, 0),
                first_id: IndexId::pack(id.0 as u32, 0).0,
                name: super::GEN_CLUST_INDEX.to_owned(),
                clustered: true,
                unique: true,
                key_fields: vec![n_user + SYS_ROW_ID],
                all_fields: None,
                n_unique_in_tree: None,
            }),
        }
        let secondary = schema.indexes().iter().filter(|i| !i.is_clustered());
        for (n, s) in secondary.enumerate() {
            indexes.push(to_meta(n as u32 + 1, s));
        }
        TableMeta { id, schema, indexes }
    }

    /// The layout of a table of the dictionary: its columns (system
    /// columns excluded) and its indexes as the dictionary has them.
    pub(crate) fn from_dict(t: &DictTable) -> Result<TableMeta> {
        let n_user = t.n_user_cols();
        let cols = (0..n_user)
            .map(|i| {
                let c = &t.cols[i];
                super::ColumnDef {
                    name: t.col_names[i].to_string_lossy(),
                    col_type: ColType::try_from(c.mtype)
                        .unwrap_or(ColType::Sys),
                    attr: col_attr(c.prtype),
                    client_type: (c.prtype & 0xFF) as u16,
                    len: c.len,
                }
            })
            .collect();
        // TableSchema keeps the page size in KiB, as it is given to
        // ib_table_schema_create.
        let (fmt, page_size) = table_format(t);
        let schema = TableSchema::from_dict(
            &t.name.to_string_lossy(),
            fmt,
            page_size / 1024,
            cols,
        );
        let mut indexes = Vec::new();
        for i in &t.indexes {
            let all: Vec<usize> =
                i.fields.iter().map(|f| f.col().ind).collect();
            let n_user_def = i.n_user_defined_cols;
            let key_fields = if n_user_def == 0 {
                vec![n_user + SYS_ROW_ID]
            } else {
                all[..n_user_def].to_vec()
            };
            let n_unique = if i.is_clust() { i.n_uniq } else { all.len() };
            indexes.push(IndexMeta {
                id: IndexId(pack_index_id(t.id, i.id)?),
                first_id: i.first_id(),
                name: i.name.to_string_lossy(),
                clustered: i.is_clust(),
                unique: i.is_unique(),
                key_fields,
                all_fields: Some(all),
                n_unique_in_tree: Some(n_unique),
            });
        }
        Ok(TableMeta { id: TableId(t.id), schema, indexes })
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
        // The low byte of the system columns' prtype: DATA_ROW_ID (0),
        // DATA_TRX_ID (1), DATA_ROLL_PTR (2).
        let (type_len, client_type) = match field - n_user {
            SYS_ROW_ID => (6, 0),
            SYS_TRX_ID => (6, 1),
            _ => (7, 2),
        };
        ColMeta {
            col_type: ColType::Sys,
            attr: ColAttr::NOT_NULL,
            type_len,
            client_type,
        }
    }

    /// Fields stored in an index record, in order: the key fields, then
    /// (secondary indexes) the clustered key fields not already present.
    pub(crate) fn index_fields(&self, index: usize) -> Vec<usize> {
        if let Some(f) = &self.indexes[index].all_fields {
            return f.clone();
        }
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
        if let (Some(f), Some(n)) = (
            &self.indexes[index].all_fields,
            self.indexes[index].n_unique_in_tree,
        ) {
            return f[..n.min(f.len())].to_vec();
        }
        if self.indexes[index].unique {
            self.indexes[index].key_fields.clone()
        } else {
            self.index_fields(index)
        }
    }
}

/// Alone in its cache lines, together with the counter of its `Arc`
/// ([`Engine::with_own_count`]).
#[repr(align(128))]
pub(crate) struct EngineInner {
    pub(crate) config: Arc<Mutex<Config>>,
    /// The started engine; `None` for a detached handle.
    pub(crate) srv: Option<Arc<Srv>>,
}

impl EngineInner {
    /// The started engine, or `DB_UNSUPPORTED` for a detached handle
    /// (which has no storage).
    pub(crate) fn srv(&self) -> Result<&Arc<Srv>> {
        match &self.srv {
            Some(s) if !s.is_shut_down() => Ok(s),
            Some(_) => Err(Error::with_context(
                DbErr::Error,
                "the engine has been shut down",
            )),
            None => not_yet("no storage: the engine is not started"),
        }
    }

    /// The engine for an operation, whose caller has got it from
    /// [`Self::srv`]. Meanwhile it may have been shut down.
    pub(crate) fn started(&self) -> &Arc<Srv> {
        self.srv.as_ref().expect("the caller has got it")
    }

    /// [`Self::srv`] for a call that changes data or the dictionary:
    /// `DB_READONLY` with [`RecoveryLevel::NoIbufMerge`] or higher. The
    /// engine leaves changes out then that are in the insert buffer, the undo
    /// logs or the redo log. If a page is changed without them, they may not
    /// fit any more when a normal start brings them in. 1.0.6 allows changes
    /// at every level, and later versions refuse them from this one on.
    ///
    /// Also `DB_READONLY` while a dictionary transaction waits for its
    /// rollback at the next start ([`Srv::open_dict_trx`]).
    pub(crate) fn srv_to_change(&self) -> Result<&Arc<Srv>> {
        let srv = self.srv()?;
        if srv.cfg.forces(RecoveryLevel::NoIbufMerge) {
            return Err(Error::with_context(
                DbErr::Readonly,
                "force_recovery allows no changes from level 4 on",
            ));
        }
        if srv.open_dict_trx.load(Ordering::Relaxed) {
            return Err(Error::with_context(
                DbErr::Readonly,
                "no changes are allowed until a start has rolled back the \
                 transaction that was changing tables or indexes",
            ));
        }
        Ok(srv)
    }
}

fn text(c: &Config, name: &str) -> Result<String> {
    match c.get(name)? {
        CfgValue::Text(t) => Ok(t),
        _ => Err(Error::new(DbErr::InvalidInput)),
    }
}

fn int(c: &Config, name: &str) -> Result<u64> {
    match c.get(name)? {
        CfgValue::Ulint(v) | CfgValue::Ulong(v) => Ok(v),
        _ => Err(Error::new(DbErr::InvalidInput)),
    }
}

fn boolean(c: &Config, name: &str) -> Result<bool> {
    match c.get(name)? {
        CfgValue::Bool(v) => Ok(v),
        _ => Err(Error::new(DbErr::InvalidInput)),
    }
}

/// Takes over the settings in the environment, for tests and benchmarks. They
/// are stronger than those in `c`. A test that calls [`srv_startup`] itself
/// calls this before.
pub(crate) fn settings_from_env(c: &mut Config) -> Result<()> {
    for (var, name) in [
        ("INNODB_PAGE_FORMAT", "page_format"),
        ("INNODB_POOL_IMPL", "buffer_pool_impl"),
        ("INNODB_IO_BACKEND", "io_backend"),
        ("INNODB_READ_AHEAD", "read_ahead"),
        ("INNODB_SCAN_PAGES", "scan_pages"),
    ] {
        if let Ok(s) = std::env::var(var) {
            c.set_text(name, &s)?;
        }
    }
    Ok(())
}

/// The `srv_*` settings of `innobase_start_or_create` from the `ib_cfg_*`
/// variables.
pub(crate) fn srv_startup(c: &Config, format: usize) -> Result<SrvStartup> {
    let bad = |what: &str| {
        Error::with_context(DbErr::InvalidInput, format!("invalid {what}"))
    };
    let data_files = DataFilePath::parse(&text(c, "data_file_path")?)
        .map_err(|_| bad("data_file_path"))?;
    let flush_method = FlushMethod::parse(&text(c, "flush_method")?)
        .ok_or_else(|| bad("flush_method"))?;
    let (size, max) =
        (int(c, "buffer_pool_size")?, int(c, "buffer_pool_size_max")?);
    if max < size {
        let what = format!(
            "buffer_pool_size_max ({max}) is smaller than buffer_pool_size \
             ({size})"
        );
        tracing::error!("{what}");
        return Err(Error::with_context(DbErr::InvalidInput, what));
    }
    let cfg = SrvConfig {
        data_home: text(c, "data_home_dir")?,
        data_files,
        autoextend_increment: int(c, "autoextend_increment")? as u32
            * crate::srv::srv0conf::PAGES_PER_MB,
        log_dir: std::path::PathBuf::from(text(c, "log_group_home_dir")?),
        n_log_files: int(c, "log_files_in_group")?,
        log_file_size: int(c, "log_file_size")?,
        log_buffer_size: int(c, "log_buffer_size")? as usize,
        buf_pool_size: size,
        // Tests change the size later, so an unset maximum has to stay so.
        buf_pool_size_max: (c.get_raw("buffer_pool_size_max")?
            != CfgValue::Ulint(0))
        .then_some(max),
        doublewrite: boolean(c, "doublewrite")?,
        checksums: boolean(c, "checksums")?,
        force_recovery: int(c, "force_recovery")? as u32,
        io_capacity: int(c, "io_capacity")?,
        file_format: format as u32,
        flush_method,
        open_files: int(c, "open_files")? as usize,
        max_dirty_pages_pct: int(c, "max_dirty_pages_pct")? as usize,
        pool_impl: pool_impl(&text(c, "buffer_pool_impl")?)
            .ok_or_else(|| bad("buffer_pool_impl"))?,
        read_ahead: ReadAhead::parse(&text(c, "read_ahead")?)
            .ok_or_else(|| bad("read_ahead"))?,
        scan_pages: ScanMode::parse(&text(c, "scan_pages")?)
            .ok_or_else(|| bad("scan_pages"))?,
        pool_eviction: match std::env::var("INNODB_POOL_EVICTION").as_deref() {
            Ok("lru") => Eviction::Lru,
            Ok("clock") => Eviction::Clock,
            _ => Eviction::Auto,
        },
        print_verbose_log: boolean(c, "print_verbose_log")?,
        status_file: boolean(c, "status_file")?,
        stats_sample_pages: int(c, "stats_sample_pages")?,
        sync_spin_loops: int(c, "sync_spin_loops")?,
        lru_old_blocks_pct: int(c, "lru_old_blocks_pct")?,
        lru_block_access_recency: int(c, "lru_block_access_recency")?,
        adaptive_flushing: boolean(c, "adaptive_flushing")?,
        btr_search_enabled: !boolean(c, "adaptive_hash_index")?,
        // Extension (not in 1.0.6): skip writing the redo log. Set
        // `INNODB_REDO_LOG=0` (or off/false/no). No crash recovery; only a
        // coordinated shutdown and restart are safe.
        redo_log: !matches!(
            std::env::var("INNODB_REDO_LOG").as_deref(),
            Ok("0") | Ok("off") | Ok("OFF") | Ok("false") | Ok("no")
        ),
        key_format: match std::env::var("INNODB_KEY_FORMAT").as_deref() {
            Ok("typed") => KeyFormat::Typed,
            _ => KeyFormat::Normalized,
        },
        rollback_segments: match std::env::var("INNODB_ROLLBACK_SEGMENTS") {
            Ok(n) => n
                .parse()
                .ok()
                .filter(|n| (1..=TRX_SYS_MAX_RSEGS).contains(n))
                .ok_or_else(|| bad("INNODB_ROLLBACK_SEGMENTS"))?,
            Err(_) => DEFAULT_ROLLBACK_SEGMENTS,
        },
        page_split: match std::env::var("INNODB_PAGE_SPLIT") {
            Ok(s) => {
                PageSplit::parse(&s).ok_or_else(|| bad("INNODB_PAGE_SPLIT"))?
            }
            Err(_) => PageSplit::default(),
        },
        page_format: PageFormat::parse(&text(c, "page_format")?)
            .ok_or_else(|| bad("page_format"))?,
    };
    Ok(SrvStartup {
        cfg,
        lock_wait_timeout: int(c, "lock_wait_timeout")?,
        flush_log_at_trx_commit: int(c, "flush_log_at_trx_commit")?,
        file_per_table: boolean(c, "file_per_table")?,
        rollback_on_timeout: boolean(c, "rollback_on_timeout")?,
        max_purge_lag: int(c, "max_purge_lag")?,
        pre_rollback_hook: match c.get("pre_rollback_hook")? {
            CfgValue::Callback(cb) => cb,
            _ => None,
        },
    })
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
    /// `DB_UNSUPPORTED`, as in 1.0.6. The data files are created when the
    /// first one does not exist (a new database), otherwise opened, and
    /// crash recovery runs if the database was not shut down normally.
    ///
    /// If the call is dropped, the start goes on in the background, and then
    /// the engine is shut down as by [`ShutdownMode::NoBufpoolFlush`]. Until
    /// that is done, another start fails, because the files are in use.
    pub async fn startup(
        config: Config,
        file_format: Option<&str>,
    ) -> Result<Engine> {
        Self::startup_with_pool(config, file_format, None).await
    }

    /// [`Engine::startup`] with a given buffer pool implementation
    /// (otherwise that of `buffer_pool_impl`). For tests.
    #[doc(hidden)]
    pub async fn startup_with_pool(
        config: Config,
        file_format: Option<&str>,
        pool: Option<crate::buf::pool::api::PoolImpl>,
    ) -> Result<Engine> {
        Self::startup_impl(config, file_format, pool, None, None, None).await
    }

    /// [`Engine::startup_with_pool`] doing its file I/O through `backend`.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) async fn startup_with_backend(
        config: Config,
        file_format: Option<&str>,
        pool: Option<crate::buf::pool::api::PoolImpl>,
        backend: Arc<dyn IoBackend>,
    ) -> Result<Engine> {
        Self::startup_impl(
            config,
            file_format,
            pool,
            None,
            None,
            Some(backend),
        )
        .await
    }

    /// [`Engine::startup`] forcing redo logging off (no-WAL mode),
    /// regardless of `INNODB_REDO_LOG`. For tests.
    #[doc(hidden)]
    pub async fn startup_no_redo(
        config: Config,
        file_format: Option<&str>,
    ) -> Result<Engine> {
        Self::startup_impl(config, file_format, None, Some(false), None, None)
            .await
    }

    /// [`Engine::startup_with_pool`] with a given key format for new
    /// indexes, regardless of `INNODB_KEY_FORMAT`. For tests.
    #[doc(hidden)]
    pub async fn startup_with_key_format(
        config: Config,
        file_format: Option<&str>,
        pool: Option<crate::buf::pool::api::PoolImpl>,
        key_format: KeyFormat,
    ) -> Result<Engine> {
        Self::startup_impl(
            config,
            file_format,
            pool,
            None,
            Some(key_format),
            None,
        )
        .await
    }

    pub(super) async fn startup_impl(
        config: Config,
        file_format: Option<&str>,
        pool: Option<crate::buf::pool::api::PoolImpl>,
        redo_log: Option<bool>,
        key_format: Option<KeyFormat>,
        backend: Option<Arc<dyn IoBackend>>,
    ) -> Result<Engine> {
        if let Some(f) = file_format
            && file_format_id(f).is_none()
        {
            return Err(Error::with_context(
                DbErr::Unsupported,
                format!("unknown file format {f:?}"),
            ));
        }
        // `ib_startup`: the format becomes `srv_file_format` (and so the
        // value of `file_format`); without one it is Antelope (id 0),
        // whatever `file_format` was set to before.
        let mut config = config;
        config
            .set_text("file_format", file_format.unwrap_or(FILE_FORMATS[0]))?;
        let format = file_format_id(&text(&config, "file_format")?)
            .expect("checked when set");
        settings_from_env(&mut config)?;
        let mut startup = srv_startup(&config, format)?;
        if let Some(p) = pool {
            startup.cfg.pool_impl = p;
        }
        if let Some(r) = redo_log {
            startup.cfg.redo_log = r;
        }
        if let Some(k) = key_format {
            startup.cfg.key_format = k;
        }
        let backend = match backend {
            Some(b) => b,
            None => IoBackendKind::parse(&text(&config, "io_backend")?)
                .expect("checked when set")
                .backend(),
        };
        let rt = crate::ut::ut0sync::Handle::try_current().ok();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut start = finish_uncounted(rt, async move {
            let srv = Srv::startup_with_backend(startup, backend).await?;
            // The caller has dropped the start.
            if let Err(srv) = tx.send(srv) {
                srv.shutdown(SrvShutdown::NoBufpoolFlush).await?;
            }
            Ok(())
        });
        // Dropped before `start`, so that a dropped start sees it.
        let mut rx = rx;
        (&mut start).await.map_err(|e| {
            Error::with_context(Error::from(e).code(), "ib_startup failed")
        })?;
        let srv = rx.try_recv().expect("sent");
        config.mark_started();
        Ok(Engine {
            inner: Arc::new(EngineInner {
                config: Mutex::new(config).into(),
                srv: Some(srv),
            }),
        })
    }

    /// The engine instance (`None` for a detached handle).
    #[doc(hidden)]
    pub fn srv(&self) -> Option<&Arc<Srv>> {
        self.inner.srv.as_ref()
    }

    /// An engine handle with **no storage behind it**: calls validate
    /// their arguments as usual and return `DB_UNSUPPORTED` wherever they
    /// would need storage. The C ABI (`innodb-capi`) delegates to one
    /// before `ib_startup` has succeeded. Not part of the supported API.
    #[doc(hidden)]
    pub fn detached(config: Config) -> Engine {
        Engine {
            inner: Arc::new(EngineInner {
                config: Mutex::new(config).into(),
                srv: None,
            }),
        }
    }

    /// The same engine with a counter of its own for its clones, and for the
    /// transactions and cursors that begin with it. Threads that share a
    /// counter wait for each other whenever one of them begins or ends a
    /// transaction. The C ABI (`innodb-capi`) has one for each thread. Not
    /// part of the supported API.
    #[doc(hidden)]
    pub fn with_own_count(&self) -> Engine {
        let EngineInner { config, srv } = &*self.inner;
        let (config, srv) = (config.clone(), srv.clone());
        Engine { inner: Arc::new(EngineInner { config, srv }) }
    }

    /// `ib_shutdown`: `IB_SHUTDOWN_NORMAL` purges and flushes every page,
    /// `IB_SHUTDOWN_NO_IBUFMERGE_PURGE` only flushes,
    /// `IB_SHUTDOWN_NO_BUFPOOL_FLUSH` only writes the log (the next startup
    /// runs crash recovery).
    ///
    /// Waits for the calls that still read or change data. A future of such a
    /// call must be polled to its end or dropped meanwhile. A task that has
    /// polled it once, keeps it, and awaits the shutdown waits for ever.
    ///
    /// If the shutdown itself is dropped, it goes on in the background. The
    /// caller doesn't learn when it has ended, or whether it failed. If the
    /// process ends before that, the next start runs crash recovery.
    ///
    /// It doesn't wait for idle transactions. If one keeps the schema latch,
    /// what needs the latch (purge, the drop of a table that was in use) is
    /// not done, not even by `IB_SHUTDOWN_NORMAL`. The next start purges the
    /// rest, but it finds such a table again.
    pub async fn shutdown(self, mode: ShutdownMode) -> Result<()> {
        let srv = self.inner.srv()?.clone();
        let mode = match mode {
            ShutdownMode::Normal => SrvShutdown::Normal,
            ShutdownMode::NoIbufmergePurge => SrvShutdown::NoIbufMergePurge,
            ShutdownMode::NoBufpoolFlush => SrvShutdown::NoBufpoolFlush,
        };
        let rt = srv.trx_sys.shared.runtime.clone();
        finish_uncounted(rt, async move { srv.shutdown(mode).await })
            .await
            .map_err(Error::from)
    }

    /// `ib_table_schema_create`: [`TableSchema::new`] plus the checks of
    /// `ib_table_schema_check` against the current `file_per_table` and
    /// `file_format` (a compressed table needs both `file_per_table` and
    /// Barracuda; `DB_UNSUPPORTED` otherwise). Works on a detached engine
    /// too (the configured values are used).
    pub fn table_schema_create(
        &self,
        name: &str,
        format: TblFmt,
        page_size: u32,
    ) -> Result<TableSchema> {
        table_name_check(name)?;
        let (per_table, file_format) = {
            let c = self.inner.config.lock();
            let f = file_format_id(&text(&c, "file_format")?)
                .ok_or_else(|| Error::new(DbErr::Unsupported))?;
            (boolean(&c, "file_per_table")?, f as u32)
        };
        table_schema_check(format, page_size, per_table, file_format)?;
        TableSchema::new(name, format, page_size)
    }

    /// `ib_cfg_get` on a running engine.
    pub fn cfg_get(&self, name: &str) -> Result<super::CfgValue> {
        self.inner.config.lock().get(name)
    }

    /// `ib_cfg_set` on a running engine: variables that are read-only
    /// after startup give `DB_READONLY`.
    pub fn cfg_set(&self, name: &str, value: super::CfgValue) -> Result<()> {
        let mut c = self.inner.config.lock();
        c.set(name, value)?;
        if let Some(srv) = &self.inner.srv {
            let v = &srv.vars;
            match name.to_ascii_lowercase().as_str() {
                "lock_wait_timeout" => srv
                    .lock_sys
                    .set_lock_wait_timeout_secs(int(&c, "lock_wait_timeout")?),
                "flush_log_at_trx_commit" => {
                    srv.trx_sys.set_flush_log_at_trx_commit(int(
                        &c,
                        "flush_log_at_trx_commit",
                    )?)
                }
                "file_per_table" => v
                    .file_per_table
                    .store(boolean(&c, "file_per_table")?, Ordering::Relaxed),
                "file_format" => v.file_format.store(
                    file_format_id(&text(&c, "file_format")?).expect("checked")
                        as u32,
                    Ordering::Relaxed,
                ),
                "rollback_on_timeout" => v.rollback_on_timeout.store(
                    boolean(&c, "rollback_on_timeout")?,
                    Ordering::Relaxed,
                ),
                "io_capacity" => v
                    .io_capacity
                    .store(int(&c, "io_capacity")?, Ordering::Relaxed),
                "max_purge_lag" => {
                    srv.trx_sys.set_max_purge_lag(int(&c, "max_purge_lag")?)
                }
                "print_verbose_log" => v.print_verbose_log.store(
                    boolean(&c, "print_verbose_log")?,
                    Ordering::Relaxed,
                ),
                "status_file" => v
                    .status_file
                    .store(boolean(&c, "status_file")?, Ordering::Relaxed),
                "stats_sample_pages" => v
                    .stats_sample_pages
                    .store(int(&c, "stats_sample_pages")?, Ordering::Relaxed),
                "sync_spin_loops" => v
                    .sync_spin_loops
                    .store(int(&c, "sync_spin_loops")?, Ordering::Relaxed),
                "lru_old_blocks_pct" => {
                    let pct = int(&c, "lru_old_blocks_pct")? as usize;
                    srv.stack.pool.set_lru_old_blocks_pct(pct);
                }
                "lru_block_access_recency" => {
                    let ms = int(&c, "lru_block_access_recency")? as u32;
                    srv.stack.pool.set_lru_block_access_recency(ms);
                }
                "max_dirty_pages_pct" => {
                    let pct = int(&c, "max_dirty_pages_pct")? as usize;
                    srv.stack.pool.set_max_dirty_pages_pct(pct.max(1));
                }
                "autoextend_increment" => {
                    let mb = int(&c, "autoextend_increment")? as u32;
                    let pages = mb * crate::srv::srv0conf::PAGES_PER_MB;
                    srv.stack.env.set_sys_autoextend_increment(pages);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The sizes in bytes that [`Self::resize_buffer_pool`] accepts: from
    /// 5 MiB, the smallest `buffer_pool_size`, to `buffer_pool_size_max`, in
    /// whole pages. A pool can have a higher lower limit. The errors are
    /// `DB_UNSUPPORTED`, `DB_INTERRUPTED` and `DB_ERROR`, as there. An
    /// extension, not in 1.0.6.
    pub fn buffer_pool_limits(&self) -> Result<RangeInclusive<u64>> {
        let (min, max) = self.pool_srv()?.buffer_pool_limits()?.into_inner();
        Ok(pool_bytes(min)..=pool_bytes(max))
    }

    /// Makes the buffer pool `bytes` large while the engine runs. As with
    /// `buffer_pool_size` at the start, a part of a page (16 KiB) at the end
    /// doesn't count. Afterwards `buffer_pool_size` is `bytes`. An extension,
    /// not in 1.0.6.
    ///
    /// Only the pool `vmcache` (`buffer_pool_impl`) can do it. A shrink waits
    /// until enough pages have left the pool. After any error, and if the
    /// future is dropped, the pool has its old size. [`Error::resize_error`]
    /// gives the reason:
    ///
    /// | Code | [`ResizeError`] | Meaning |
    /// |---|---|---|
    /// | `DB_UNSUPPORTED` | `NotSupported` | This kind of pool has a fixed size. |
    /// | `DB_ERROR` | none | The engine isn't started. |
    /// | `DB_INTERRUPTED` | `ShuttingDown` | A shutdown has begun. It doesn't wait for the resize. |
    /// | `DB_FAIL` | `InProgress` | Another resize is running. |
    /// | `DB_INVALID_INPUT` | `OutOfRange` | `bytes` is not within [`Self::buffer_pool_limits`]. |
    /// | `DB_LOCK_WAIT_TIMEOUT` | `Busy` | Too many pages stayed in use. |
    /// | the code of the write | `Write` | A changed page could not be written. |
    ///
    /// [`ResizeError`]: super::ResizeError
    pub async fn resize_buffer_pool(&self, bytes: u64) -> Result<()> {
        let srv = self.pool_srv()?;
        let pages = buffer_pool_pages(bytes);
        srv.resize_buffer_pool(pages).await?;
        // Another resize may have ended since. With the lock, the last one
        // to get here sees the final size.
        let mut config = self.inner.config.lock();
        let now = srv.stack.pool.stats().pages_total;
        srv.ibuf.pool_resized(now);
        if now == pages {
            config.set_resized(bytes);
        }
        Ok(())
    }

    /// The engine whose pool is resized, also after its shutdown.
    fn pool_srv(&self) -> Result<&Arc<Srv>> {
        match &self.inner.srv {
            Some(srv) => Ok(srv),
            // Not DB_UNSUPPORTED as elsewhere: that is for the kind of pool.
            None => Err(Error::with_context(
                DbErr::Error,
                "no buffer pool: the engine is not started",
            )),
        }
    }

    /// `ib_trx_begin`: starts a transaction at the given isolation level.
    pub async fn trx_begin(&self, level: TrxLevel) -> Result<Trx> {
        Trx::begin(self.inner.clone(), level).await
    }

    /// The LSN of the last change made: the commits that have returned by
    /// now have commit LSNs ([`Trx::commit_with_lsn`]) at or below it. An
    /// extension, not in 1.0.6.
    pub fn current_lsn(&self) -> Result<Lsn> {
        Ok(self.inner.srv()?.current_lsn())
    }

    /// The LSNs that [`Self::trx_begin_at_lsn`] can read at now: from the
    /// history floor, which moves up as purge removes history, to the
    /// current LSN. An extension, not in 1.0.6.
    pub fn readable_lsns(&self) -> Result<RangeInclusive<Lsn>> {
        let srv = self.inner.srv()?;
        let floor = srv.trx_sys.state().history_floor;
        Ok(floor..=srv.current_lsn())
    }

    /// Starts a read-only transaction whose cursors see the database as
    /// of `lsn`: the transactions whose commit LSN is at or below it. Purge
    /// keeps what it needs until it ends. `DB_MISSING_HISTORY` if purge has
    /// passed `lsn` or the engine started after it, `DB_INVALID_INPUT` if
    /// `lsn` is still to come. Writes, locks and DDL give `DB_READONLY`.
    /// The dictionary is that of now, but reading a table truncated, or
    /// an index created, after `lsn` gives `DB_MISSING_HISTORY`. An
    /// extension, not in 1.0.6.
    ///
    /// LSNs are only valid within one run of the engine.
    pub async fn trx_begin_at_lsn(&self, lsn: Lsn) -> Result<Trx> {
        let srv = self.inner.srv()?;
        if lsn > srv.current_lsn() {
            return Err(Error::with_context(
                DbErr::InvalidInput,
                "the LSN is still to come",
            ));
        }
        let view = srv.trx_sys.read_view_open_at_lsn(lsn).await?;
        let trx = self.trx_begin(TrxLevel::RepeatableRead).await?;
        trx.itrx()?.read_as_of(lsn, view);
        Ok(trx)
    }

    /// Sets how much history purge keeps for [`Self::trx_begin_at_lsn`];
    /// by default none. What is purged already does not come back. An
    /// extension, not in 1.0.6.
    pub fn set_history_retention(&self, r: HistoryRetention) -> Result<()> {
        self.inner.srv()?.purge.set_history_retention(r);
        Ok(())
    }

    /// Removes the history that only reads as of an LSN before `lsn` need,
    /// whatever the retention, but nothing an open transaction needs.
    /// Returns the undo pages handled. A shutdown ends it with
    /// `DB_INTERRUPTED`. If the call is dropped, the work goes on in the
    /// background. An extension, not in 1.0.6.
    pub async fn trim_history(&self, lsn: Lsn) -> Result<u64> {
        Ok(self.inner.srv_to_change()?.trim_mvcc_below_lsn(lsn).await?)
    }

    /// `ib_database_create`. 1.0.6 returns `IB_FALSE` when the name
    /// contains the platform's path separator (`/`, on Windows `\\`);
    /// here that is `DB_INVALID_INPUT`. With `file_per_table` it creates
    /// the database directory, also if the call is dropped meanwhile.
    pub async fn database_create(&self, name: &str) -> Result<()> {
        if name.contains(std::path::MAIN_SEPARATOR) {
            return Err(Error::with_context(
                DbErr::InvalidInput,
                "database name contains a path separator",
            ));
        }
        let srv = self.inner.srv_to_change()?.clone();
        srv.trx_sys.check_open()?;
        let per_table = srv.vars.file_per_table.load(Ordering::Relaxed);
        let (s, name) = (srv.clone(), name.to_owned());
        let create = async move { s.create_directory(&name).await };
        if !per_table || srv.trx_sys.finish(create).await? {
            Ok(())
        } else {
            Err(Error::with_context(
                DbErr::Error,
                "cannot create the database directory",
            ))
        }
    }

    /// `ib_database_drop`: drops every table of the database, all in one
    /// transaction. `DB_INVALID_INPUT` for an empty name. If this fails, or
    /// the call is dropped before the commit, all tables are still there.
    /// `DB_LOCK_WAIT_TIMEOUT` if another transaction has changed tables and
    /// doesn't end.
    ///
    /// Unlike 1.0.6, it doesn't wait until nobody has a table open, but until
    /// nobody has locks on one ([`Trx::table_drop`]). The file of an open
    /// table stays until it is closed, and with it the directory. If the
    /// background task looks for dropped tables just after the commit, it
    /// deletes the files, and this doesn't wait for it. The directory also
    /// stays if there is anything else in it, or if [`Self::database_create`]
    /// comes first.
    pub async fn database_drop(&self, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::new(DbErr::InvalidInput));
        }
        let srv = self.inner.srv_to_change()?.clone();
        let _running = srv.trx_sys.begin_operation()?;
        let trx = self.trx_begin(TrxLevel::Serializable).await?;
        let mut db = name.to_owned();
        if !db.ends_with('/') {
            db.push('/');
        }
        trx.schema_lock_exclusive().await?;
        if let Err(e) = trx.drop_tables_of(db).await {
            trx.rollback().await?;
            return Err(e);
        }
        trx.commit().await?;
        Ok(())
    }

    /// `ib_table_truncate`: truncates in an internal transaction and
    /// returns the new table id. As in 1.0.6 the name is used as given
    /// (neither checked nor normalized): `DB_TABLE_NOT_FOUND` if no table
    /// has it.
    pub async fn table_truncate(&self, name: &str) -> Result<TableId> {
        let srv = self.inner.srv()?.clone();
        let trx = self.trx_begin(TrxLevel::Serializable).await?;
        let found = lookup_table(&srv, None, Lookup::Name(name))
            .await?
            .filter(|t| !t.indexes.is_empty());
        let Some(table) = found else {
            trx.rollback().await?;
            return Err(Error::new(DbErr::TableNotFound));
        };
        trx.schema_lock_exclusive().await?;
        let r = trx.truncate_low(table, false).await;
        match r {
            Ok(id) => {
                trx.release().await?;
                // If the caller drops this, no index leaves the queue unfreed.
                let s = srv.clone();
                let free = async move {
                    s.try_to_free_dropped_indexes().await;
                    Ok(())
                };
                srv.trx_sys.finish(free).await?;
                Ok(id)
            }
            Err(e) => {
                trx.rollback().await?;
                Err(e)
            }
        }
    }

    /// `ib_table_get_id`. `DB_TABLE_NOT_FOUND` if the table is unknown. As
    /// in 1.0.6, a table is found before the transaction that created it
    /// commits. Others still can't open it by the id.
    pub async fn table_get_id(&self, name: &str) -> Result<TableId> {
        let srv = self.inner.srv()?;
        match lookup_any_table(srv, None, Lookup::Name(name)).await? {
            Some(t) => Ok(TableId(t.id)),
            None => Err(Error::new(DbErr::TableNotFound)),
        }
    }

    /// `ib_index_get_id`: the packed id of `index_name` on `table_name`
    /// (normalized, see [`normalize_table_name`]), committed or not, as
    /// [`Self::table_get_id`].
    pub async fn index_get_id(
        &self,
        table_name: &str,
        index_name: &str,
    ) -> Result<IndexId> {
        let srv = self.inner.srv()?;
        let table_name = normalize_table_name(table_name);
        let Some(t) =
            lookup_any_table(srv, None, Lookup::Name(&table_name)).await?
        else {
            return Err(Error::new(DbErr::TableNotFound));
        };
        match t.index_on_name(index_name.as_bytes()) {
            Some(i) => Ok(IndexId(pack_index_id(t.id, i.id)?)),
            None => Err(Error::new(DbErr::TableNotFound)),
        }
    }

    /// `ib_cursor_open_table`: a cursor on the clustered index. `trx` may
    /// be `None` and attached later with [`Cursor::attach_trx`]. The name
    /// is normalized ([`normalize_table_name`]).
    pub async fn open_table<'t>(
        &self,
        name: &str,
        trx: Option<&'t Trx>,
    ) -> Result<Cursor<'t>> {
        let srv = self.inner.srv()?;
        let name = normalize_table_name(name);
        with_open_table(srv, trx, Lookup::Name(&name), |rt| {
            Cursor::open(self.inner.clone(), trx, rt, 0)
        })
        .await
    }

    /// `ib_cursor_open_table_using_id`.
    pub async fn open_table_using_id<'t>(
        &self,
        id: TableId,
        trx: Option<&'t Trx>,
    ) -> Result<Cursor<'t>> {
        let srv = self.inner.srv()?;
        with_open_table(srv, trx, Lookup::Id(id.0), |rt| {
            Cursor::open(self.inner.clone(), trx, rt, 0)
        })
        .await
    }

    /// `ib_cursor_open_index_using_id`: the packed id selects table and
    /// index.
    pub async fn open_index_using_id<'t>(
        &self,
        id: IndexId,
        trx: Option<&'t Trx>,
    ) -> Result<Cursor<'t>> {
        let srv = self.inner.srv()?;
        let ix = id.0 & 0xFFFF_FFFF;
        with_open_table(srv, trx, Lookup::Id(id.0 >> 32), |rt| {
            let pos = rt
                .indexes
                .iter()
                .position(|i| {
                    i.def.id == ix
                        && !i.is_dropped()
                        && !is_hidden(srv, trx, i.dict.trx_id)
                })
                .ok_or_else(|| Error::new(DbErr::TableNotFound))?;
            Cursor::open(self.inner.clone(), trx, rt, pos)
        })
        .await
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
        let Some(name) =
            STATUS_VARIABLES.iter().find(|s| s.eq_ignore_ascii_case(name))
        else {
            return Err(Error::new(DbErr::NotFound));
        };
        let srv = self.inner.srv()?;
        Ok(status_value(srv, name))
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
