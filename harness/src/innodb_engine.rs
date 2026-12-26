//! [`InnodbEngine`]: the [`Engine`] contract implemented over this crate's
//! public API, `innodb::api`.
//!
//! It issues the same `ib_*` call sequences as
//! [`crate::c_oracle`] (see there), through the async Rust API on a
//! multi-thread Tokio runtime. [`InnodbShared`] gives several connections
//! (each with its own transaction) to one engine instance.

use innodb::{
    api::{self as ib, ColType, ColumnDef, Config, LckMode, SrchMode as Mode},
    btr::btr0btr::btr_validate_index,
    lock::lock0lock::LockSys,
};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
};

use tempfile::TempDir;
use tokio::runtime::Runtime;

use crate::{
    dump::Dump,
    engine::{
        DbErr, Direction, Engine, IndexDef, Key, Lsn, OpResult, Row, ScanSpec,
        SharedEngine, TableSchema, TrxLevel, Value,
    },
};

fn code(e: ib::Error) -> DbErr {
    e.code()
}

fn set(t: &mut ib::Tuple, i: usize, c: &ColumnDef, v: &Value) -> OpResult<()> {
    let r = match v {
        Value::Null => t.col_set_value(i, None),
        Value::Bytes(b) => t.col_set_value(i, Some(b)),
        Value::Int(x) => match c.len {
            1 => t.write_i8(i, *x as i8),
            2 => t.write_i16(i, *x as i16),
            4 => t.write_i32(i, *x as i32),
            _ => t.write_i64(i, *x),
        },
        Value::UInt(x) => match c.len {
            1 => t.write_u8(i, *x as u8),
            2 => t.write_u16(i, *x as u16),
            4 => t.write_u32(i, *x as u32),
            _ => t.write_u64(i, *x),
        },
    };
    r.map_err(code)
}

fn get(t: &ib::Tuple, i: usize, c: &ColumnDef) -> OpResult<Value> {
    if c.col_type != ColType::Int {
        let v = t.col_get_value(i).map_err(code)?;
        return Ok(v.map_or(Value::Null, |b| Value::Bytes(b.to_vec())));
    }
    let v = if c.is_unsigned() {
        match c.len {
            1 => t.read_u8(i).map(|v| v.map(u64::from)),
            2 => t.read_u16(i).map(|v| v.map(u64::from)),
            4 => t.read_u32(i).map(|v| v.map(u64::from)),
            _ => t.read_u64(i),
        }
        .map_err(code)?
        .map(Value::UInt)
    } else {
        match c.len {
            1 => t.read_i8(i).map(|v| v.map(i64::from)),
            2 => t.read_i16(i).map(|v| v.map(i64::from)),
            4 => t.read_i32(i).map(|v| v.map(i64::from)),
            _ => t.read_i64(i),
        }
        .map_err(code)?
        .map(Value::Int)
    };
    Ok(v.unwrap_or(Value::Null))
}

fn fill_row(
    t: &mut ib::Tuple,
    schema: &TableSchema,
    row: &Row,
) -> OpResult<()> {
    if row.len() != schema.columns().len() {
        return Err(DbErr::DataMismatch);
    }
    for (i, (c, v)) in schema.columns().iter().zip(row).enumerate() {
        set(t, i, c, v)?;
    }
    Ok(())
}

fn index_cols(
    schema: &TableSchema,
    index: Option<&str>,
) -> OpResult<Vec<usize>> {
    let idx = match index {
        None => match schema.clustered_index() {
            Some(c) => c,
            // GEN_CLUST_INDEX: no user key.
            None => return Ok(Vec::new()),
        },
        Some(i) => schema
            .indexes()
            .iter()
            .find(|x| x.name().eq_ignore_ascii_case(i))
            .ok_or(DbErr::TableNotFound)?,
    };
    Ok(idx
        .columns()
        .iter()
        .map(|c| schema.column_index(&c.name).expect("column"))
        .collect())
}

fn not_found(e: &ib::Error) -> bool {
    matches!(e.code(), DbErr::RecordNotFound | DbErr::EndOfIndex)
}

async fn seek_pk(
    cur: &mut ib::Cursor<'_>,
    schema: &TableSchema,
    pk: &Key,
) -> OpResult<()> {
    let cols = index_cols(schema, None)?;
    if pk.len() != cols.len() {
        return Err(DbErr::RecordNotFound);
    }
    let mut key = cur.clust_search_tuple_create();
    for (i, v) in pk.iter().enumerate() {
        set(&mut key, i, &schema.columns()[cols[i]], v)?;
    }
    match cur.moveto(&key, Mode::Ge).await.into_result() {
        Ok(0) => Ok(()),
        Ok(_) => Err(DbErr::RecordNotFound),
        Err(e) if not_found(&e) => Err(DbErr::RecordNotFound),
        Err(e) => Err(e.code()),
    }
}

/// The rows of a scan. Without `clust_access` a secondary index is read
/// alone: columns it does not have are NULL. An entry that a later
/// transaction delete-marked cannot be read that way, although its row is
/// visible (as in 1.0.6): it gives an empty row.
pub(crate) async fn read_rows(
    engine: &ib::Engine,
    trx: &ib::Trx,
    schema: &TableSchema,
    spec: &ScanSpec,
    clust_access: bool,
    stop: &dyn Fn(&Row) -> bool,
) -> OpResult<Vec<Row>> {
    let cur =
        engine.open_table(schema.name(), Some(trx)).await.map_err(code)?;
    let mut c = match &spec.index {
        Some(i) => {
            let mut s = cur.open_index_using_name(i).await.map_err(code)?;
            if clust_access {
                s.set_cluster_access();
            }
            s
        }
        None => {
            cur.open_index_using_name(cur.index_name()).await.map_err(code)?
        }
    };
    let cols = index_cols(schema, spec.index.as_deref())?;
    let positioned = match &spec.start {
        None => match spec.direction {
            Direction::Forward => c.first().await,
            Direction::Backward => c.last().await,
        },
        Some((key, m)) => {
            let mut k = if spec.index.is_some() {
                c.sec_search_tuple_create()
            } else {
                c.clust_search_tuple_create()
            };
            for (i, v) in key.iter().enumerate() {
                set(&mut k, i, &schema.columns()[cols[i]], v)?;
            }
            c.moveto(&k, *m).await.status
        }
    };
    match positioned {
        Ok(()) => {}
        Err(e) if not_found(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e.code()),
    }
    let mut tpl = cur.clust_read_tuple_create();
    let mut rows = Vec::new();
    let limit = spec.limit.unwrap_or(usize::MAX);
    while rows.len() < limit {
        let row = match c.read_row(&mut tpl).await {
            Ok(()) => Some(
                schema
                    .columns()
                    .iter()
                    .enumerate()
                    .map(|(i, col)| get(&tpl, i, col))
                    .collect::<OpResult<Row>>()?,
            ),
            Err(e) if not_found(&e) && !clust_access => Some(Row::new()),
            // Undone since the search, with READ UNCOMMITTED: only this row
            // is gone, and the scan goes on.
            Err(e) if not_found(&e) => None,
            Err(e) => return Err(e.code()),
        };
        if row.as_ref().is_some_and(stop) {
            break;
        }
        rows.extend(row);
        tpl.clear();
        let moved = match spec.direction {
            Direction::Forward => c.next().await,
            Direction::Backward => c.prev().await,
        };
        match moved {
            Ok(()) => {}
            Err(e) if not_found(&e) => break,
            Err(e) => return Err(e.code()),
        }
    }
    Ok(rows)
}

fn config(home: &str) -> OpResult<Config> {
    let mut cfg = Config::new();
    cfg.set_text("data_home_dir", home).map_err(code)?;
    cfg.set_text("log_group_home_dir", home).map_err(code)?;
    // The files of the C oracle, so that we can open them.
    cfg.set_text("data_file_path", "ibdata1:16M:autoextend").map_err(code)?;
    cfg.set_int("log_files_in_group", 2).map_err(code)?;
    cfg.set_int("log_file_size", 4 << 20).map_err(code)?;
    Ok(cfg)
}

/// One engine instance. Everything here waits as a future does, so it also
/// works in a simulation, which has only one thread.
pub(crate) struct Db {
    engine: Result<ib::Engine, DbErr>,
    /// The schemas of the tables, by name (`"db/table"`).
    tables: Mutex<HashMap<String, TableSchema>>,
}

impl Db {
    /// Starts an engine with `start` and creates the database `test`.
    async fn start(
        start: impl Future<Output = Result<ib::Engine, ib::Error>>,
    ) -> Db {
        let engine = async {
            let e = start.await.map_err(code)?;
            e.database_create("test").await.map_err(code)?;
            Ok(e)
        };
        Db { engine: engine.await, tables: Mutex::default() }
    }

    /// Starts an engine on the disk of `machine`, which has `tables`, or is
    /// empty. The open transactions are rolled back when this returns.
    #[cfg(target_os = "linux")]
    pub(crate) async fn start_on(
        machine: &innodb::tests::test0machine::Machine,
        tables: &[TableSchema],
    ) -> OpResult<Db> {
        use innodb::tests::test0machine::Machine;

        let mut cfg = config(&format!("{}/", Machine::HOME))?;
        // Small files, because each start reads and writes them.
        cfg.set_text("data_file_path", "ibdata1:10M:autoextend")
            .map_err(code)?;
        cfg.set_int("log_file_size", 2 << 20).map_err(code)?;
        cfg.set_int("buffer_pool_size", 5 << 20).map_err(code)?;
        let db = Db::start(machine.start(cfg)).await;
        db.recovered(tables).await?;
        Ok(db)
    }

    /// Waits until the transactions that a crash left open are rolled back.
    /// The files have `tables`.
    async fn recovered(&self, tables: &[TableSchema]) -> OpResult<()> {
        let srv = self.engine()?.srv().expect("a running engine");
        srv.wait_for_recovered_rollback()
            .await
            .map_err(|e| code(ib::Error::from(e)))?;
        self.tables
            .lock()
            .unwrap()
            .extend(tables.iter().map(|t| (t.name().to_owned(), t.clone())));
        Ok(())
    }

    fn engine(&self) -> OpResult<&ib::Engine> {
        self.engine.as_ref().map_err(|e| *e)
    }

    fn schema(&self, table: &str) -> OpResult<TableSchema> {
        self.tables
            .lock()
            .unwrap()
            .get(table)
            .cloned()
            .ok_or(DbErr::TableNotFound)
    }

    /// Runs `f` in a transaction holding the exclusive schema latch,
    /// committed on success and rolled back on failure.
    async fn ddl<T>(
        &self,
        f: impl AsyncFnOnce(&ib::Trx) -> OpResult<T>,
    ) -> OpResult<T> {
        let engine = self.engine()?;
        let trx =
            engine.trx_begin(TrxLevel::RepeatableRead).await.map_err(code)?;
        trx.schema_lock_exclusive().await.map_err(code)?;
        match f(&trx).await {
            Ok(v) => {
                trx.commit().await.map_err(code)?;
                Ok(v)
            }
            Err(e) => {
                trx.rollback().await.map_err(code)?;
                Err(e)
            }
        }
    }

    pub(crate) fn lock_sys(&self) -> Option<&LockSys> {
        self.engine().ok()?.srv().map(|srv| &srv.lock_sys)
    }

    pub(crate) fn keep_history(&self) -> OpResult<()> {
        self.engine()?
            .set_history_retention(ib::HistoryRetention::UntilTrimmed)
            .map_err(code)
    }

    pub(crate) async fn trim_history(&self, lsn: Lsn) -> OpResult<()> {
        self.engine()?.trim_history(lsn).await.map(drop).map_err(code)
    }

    /// See [`SharedEngine::validate`].
    pub(crate) async fn validate(&self, table: &str) -> Result<(), String> {
        let engine = self.engine().map_err(|e| e.name())?;
        let srv = engine.srv().expect("a running engine");
        let id = engine.table_get_id(table).await;
        let id = id.map_err(|e| format!("{table}: {e}"))?;
        let row_table = srv.adapters.row_env().table(id.0);
        let row_table = row_table.ok_or("the table is not loaded")?;
        for index in &row_table.indexes {
            let mut io = srv.io.mtr().await.map_err(|e| format!("{e:?}"))?;
            btr_validate_index(&mut io, &index.def)
                .await
                .map_err(|e| format!("{table}.{}: {e}", index.dict.name))?;
        }
        Ok(())
    }
}

/// A connection to a [`Db`], with its own transaction: the operations of
/// [`Engine`] as futures.
pub(crate) struct Connection {
    db: Arc<Db>,
    trx: Option<ib::Trx>,
}

impl Connection {
    pub(crate) fn new(db: Arc<Db>) -> Connection {
        Connection { db, trx: None }
    }

    fn ctx(
        &self,
        table: &str,
    ) -> OpResult<(&ib::Engine, &ib::Trx, TableSchema)> {
        let engine = self.db.engine()?;
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        let schema = self.db.schema(table)?;
        Ok((engine, trx, schema))
    }

    pub(crate) async fn create_table(
        &mut self,
        schema: &TableSchema,
    ) -> OpResult<()> {
        self.db
            .ddl(async |trx| {
                trx.table_create(schema).await.map(drop).map_err(code)
            })
            .await?;
        self.db
            .tables
            .lock()
            .unwrap()
            .insert(schema.name().to_owned(), schema.clone());
        Ok(())
    }

    pub(crate) async fn truncate_table(
        &mut self,
        table: &str,
    ) -> OpResult<()> {
        let engine = self.db.engine()?;
        engine.table_truncate(table).await.map(drop).map_err(code)
    }

    pub(crate) async fn begin(&mut self, level: TrxLevel) -> OpResult<()> {
        let engine = self.db.engine()?;
        if self.trx.is_some() {
            return Err(DbErr::Error);
        }
        self.trx = Some(engine.trx_begin(level).await.map_err(code)?);
        Ok(())
    }

    pub(crate) async fn commit(&mut self) -> OpResult<()> {
        self.db.engine()?;
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        trx.commit().await.map_err(code)
    }

    pub(crate) async fn rollback(&mut self) -> OpResult<()> {
        self.db.engine()?;
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        trx.rollback().await.map_err(code)
    }

    pub(crate) async fn begin_at_lsn(&mut self, lsn: Lsn) -> OpResult<()> {
        let engine = self.db.engine()?;
        if self.trx.is_some() {
            return Err(DbErr::Error);
        }
        self.trx = Some(engine.trx_begin_at_lsn(lsn).await.map_err(code)?);
        Ok(())
    }

    pub(crate) async fn commit_with_lsn(&mut self) -> OpResult<Option<Lsn>> {
        self.db.engine()?;
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        trx.commit_with_lsn().await.map_err(code)
    }

    pub(crate) async fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.db.engine()?;
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        trx.savepoint_take(name).await.map_err(code)
    }

    pub(crate) async fn rollback_to_savepoint(
        &mut self,
        name: &[u8],
    ) -> OpResult<()> {
        self.db.engine()?;
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        trx.savepoint_rollback(Some(name)).await.map_err(code)
    }

    pub(crate) async fn insert(
        &mut self,
        table: &str,
        row: &Row,
    ) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        let mut cur =
            engine.open_table(table, Some(trx)).await.map_err(code)?;
        let mut t = cur.clust_read_tuple_create();
        fill_row(&mut t, &schema, row)?;
        cur.insert_row(&t).await.map_err(code)
    }

    pub(crate) async fn update(
        &mut self,
        table: &str,
        pk: &Key,
        row: &Row,
    ) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        let mut cur =
            engine.open_table(table, Some(trx)).await.map_err(code)?;
        cur.set_lock_mode(LckMode::X).await.map_err(code)?;
        seek_pk(&mut cur, &schema, pk).await?;
        let mut old = cur.clust_read_tuple_create();
        cur.read_row(&mut old).await.map_err(code)?;
        let mut new = cur.clust_read_tuple_create();
        fill_row(&mut new, &schema, row)?;
        cur.update_row(&old, &new).await.map_err(code)
    }

    pub(crate) async fn delete(
        &mut self,
        table: &str,
        pk: &Key,
    ) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        let mut cur =
            engine.open_table(table, Some(trx)).await.map_err(code)?;
        cur.set_lock_mode(LckMode::X).await.map_err(code)?;
        seek_pk(&mut cur, &schema, pk).await?;
        cur.delete_row().await.map_err(code)
    }

    pub(crate) async fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>> {
        let (engine, trx, schema) = self.ctx(table)?;
        let matcher = crate::KeyMatcher::new(&schema, index, key)?;
        let spec = ScanSpec {
            index: index.map(str::to_owned),
            start: Some((key.clone(), Mode::Ge)),
            direction: Direction::Forward,
            limit: None,
        };
        read_rows(engine, trx, &schema, &spec, true, &|r| !matcher.matches(r))
            .await
    }

    pub(crate) async fn scan(
        &mut self,
        table: &str,
        spec: &ScanSpec,
    ) -> OpResult<Vec<Row>> {
        let (engine, trx, schema) = self.ctx(table)?;
        read_rows(engine, trx, &schema, spec, true, &|_| false).await
    }
}

/// A [`Db`] with the threads that run it.
struct Host {
    rt: Runtime,
    db: Arc<Db>,
    /// The files' directory, unless the caller owns it.
    _dir: Option<TempDir>,
}

impl Host {
    fn start() -> Host {
        let dir = tempfile::tempdir().expect("temp dir");
        let host = Host::start_in(dir.path());
        Host { _dir: Some(dir), ..host }
    }

    /// Starts an engine on the files in `dir`, or on new ones.
    fn start_in(dir: &Path) -> Host {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let cfg = config(&format!("{}/", dir.display()));
        let cfg = cfg.expect("settings that exist");
        let start = ib::Engine::startup(cfg, Some("Barracuda"));
        let db = Arc::new(rt.block_on(Db::start(start)));
        Host { rt, db, _dir: None }
    }
}

/// [`Engine`] over `innodb::api`: one connection (with its own
/// transaction) to an engine instance. See the module docs.
pub struct InnodbEngine {
    host: Arc<Host>,
    c: Connection,
}

impl InnodbEngine {
    /// Starts an engine in a fresh temporary directory. A startup failure
    /// is kept and reported by every operation.
    pub fn new() -> InnodbEngine {
        InnodbEngine::on(Arc::new(Host::start()))
    }

    /// Starts an engine on the files in `dir`, or on new ones. It knows
    /// the tables of an earlier engine only for [`Self::dump`].
    pub fn open(dir: &Path) -> InnodbEngine {
        InnodbEngine::on(Arc::new(Host::start_in(dir)))
    }

    fn on(host: Arc<Host>) -> InnodbEngine {
        let c = Connection::new(host.db.clone());
        InnodbEngine { host, c }
    }

    /// The contents of the database.
    pub fn dump(&self) -> Dump {
        self.host.rt.block_on(Dump::of(self.host.db.engine().unwrap()))
    }

    /// Shuts the engine down. An open transaction stays open, so with
    /// [`ib::ShutdownMode::NoBufpoolFlush`] this is a crash.
    pub fn shutdown(mut self, mode: ib::ShutdownMode) {
        std::mem::forget(self.c.trx.take());
        let engine = self.host.db.engine().unwrap().clone();
        self.host.rt.block_on(engine.shutdown(mode)).unwrap();
    }

    /// The startup error, if the engine did not start.
    pub fn startup_error(&self) -> Option<DbErr> {
        self.host.db.engine.as_ref().err().copied()
    }
}

impl Default for InnodbEngine {
    fn default() -> Self {
        InnodbEngine::new()
    }
}

impl Drop for InnodbEngine {
    fn drop(&mut self) {
        if let Some(trx) = self.c.trx.take() {
            let _ = self.host.rt.block_on(trx.rollback());
        }
    }
}

/// Several connections to one `innodb::api` engine.
pub struct InnodbShared {
    host: Arc<Host>,
}

impl InnodbShared {
    /// Starts an engine in a fresh temporary directory.
    pub fn new() -> InnodbShared {
        InnodbShared { host: Arc::new(Host::start()) }
    }

    /// Starts an engine on the files in `dir`, which have `tables`, or on
    /// new ones. After a crash, the open transactions are rolled back when
    /// this returns.
    pub fn open(dir: &Path, tables: &[TableSchema]) -> OpResult<InnodbShared> {
        let host = Host::start_in(dir);
        host.rt.block_on(host.db.recovered(tables))?;
        Ok(InnodbShared { host: Arc::new(host) })
    }
}

impl Default for InnodbShared {
    fn default() -> Self {
        InnodbShared::new()
    }
}

impl SharedEngine for InnodbShared {
    fn name(&self) -> String {
        "innodb::api".into()
    }

    fn connect(&self) -> Box<dyn Engine + '_> {
        Box::new(InnodbEngine::on(self.host.clone()))
    }

    fn lock_sys(&self) -> Option<&LockSys> {
        self.host.db.lock_sys()
    }

    fn keep_history(&self) -> OpResult<()> {
        self.host.db.keep_history()
    }

    fn trim_history(&self, lsn: Lsn) -> OpResult<()> {
        self.host.rt.block_on(self.host.db.trim_history(lsn))
    }

    fn validate(&self, table: &str) -> Result<(), String> {
        self.host.rt.block_on(self.host.db.validate(table))
    }
}

impl Engine for InnodbEngine {
    fn name(&self) -> String {
        "innodb::api".into()
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        self.host.rt.block_on(self.c.create_table(schema))
    }

    fn drop_table(&mut self, table: &str) -> OpResult<()> {
        let Host { rt, db, .. } = &*self.host;
        rt.block_on(
            db.ddl(async |trx| trx.table_drop(table).await.map_err(code)),
        )?;
        db.tables.lock().unwrap().remove(table);
        Ok(())
    }

    fn truncate_table(&mut self, table: &str) -> OpResult<()> {
        self.host.rt.block_on(self.c.truncate_table(table))
    }

    fn create_index(&mut self, table: &str, index: &IndexDef) -> OpResult<()> {
        let Host { rt, db, .. } = &*self.host;
        rt.block_on(db.ddl(async |trx| {
            let mut idx = trx
                .index_schema_create(&index.name, table)
                .await
                .map_err(code)?;
            for (c, p) in &index.cols {
                idx.add_col(c, *p).map_err(code)?;
            }
            if index.clustered {
                idx.set_clustered();
            }
            if index.unique {
                idx.set_unique();
            }
            trx.index_create(&idx).await.map(drop).map_err(code)
        }))?;
        let mut tables = db.tables.lock().unwrap();
        let schema = tables.get(table).ok_or(DbErr::TableNotFound)?;
        let mut spec = crate::engine::spec_of(schema);
        spec.indexes.push(index.clone());
        let schema = spec.build_as(schema.format(), schema.page_size())?;
        tables.insert(table.to_owned(), schema);
        Ok(())
    }

    fn create_database(&mut self, name: &str) -> OpResult<()> {
        let engine = self.host.db.engine()?;
        self.host.rt.block_on(engine.database_create(name)).map_err(|e| {
            if e.code() == DbErr::InvalidInput {
                DbErr::Error
            } else {
                e.code()
            }
        })
    }

    fn drop_database(&mut self, name: &str) -> OpResult<()> {
        let Host { rt, db, .. } = &*self.host;
        rt.block_on(db.engine()?.database_drop(name)).map_err(code)?;
        let prefix = format!("{name}/");
        db.tables.lock().unwrap().retain(|t, _| !t.starts_with(&prefix));
        Ok(())
    }

    fn list_tables(&mut self, db: &str) -> OpResult<Vec<String>> {
        let prefix = format!("{db}/");
        let names = self.host.rt.block_on(self.host.db.ddl(async |trx| {
            let mut names = Vec::new();
            trx.schema_tables_iterate(&mut |n| {
                names.push(n.to_owned());
                std::ops::ControlFlow::Continue(())
            })
            .await
            .map_err(code)?;
            Ok(names)
        }))?;
        Ok(names.into_iter().filter(|n| n.starts_with(&prefix)).collect())
    }

    fn begin(&mut self, level: TrxLevel) -> OpResult<()> {
        self.host.rt.block_on(self.c.begin(level))
    }

    fn commit(&mut self) -> OpResult<()> {
        self.host.rt.block_on(self.c.commit())
    }

    fn rollback(&mut self) -> OpResult<()> {
        self.host.rt.block_on(self.c.rollback())
    }

    fn begin_at_lsn(&mut self, lsn: Lsn) -> OpResult<()> {
        self.host.rt.block_on(self.c.begin_at_lsn(lsn))
    }

    fn commit_with_lsn(&mut self) -> OpResult<Option<Lsn>> {
        self.host.rt.block_on(self.c.commit_with_lsn())
    }

    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.host.rt.block_on(self.c.savepoint(name))
    }

    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.host.rt.block_on(self.c.rollback_to_savepoint(name))
    }

    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        self.host.rt.block_on(self.c.insert(table, row))
    }

    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        self.host.rt.block_on(self.c.update(table, pk, row))
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        self.host.rt.block_on(self.c.delete(table, pk))
    }

    fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>> {
        self.host.rt.block_on(self.c.get(table, index, key))
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        self.host.rt.block_on(self.c.scan(table, spec))
    }
}
