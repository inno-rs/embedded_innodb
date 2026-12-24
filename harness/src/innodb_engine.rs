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
            Ok(()) => schema
                .columns()
                .iter()
                .enumerate()
                .map(|(i, col)| get(&tpl, i, col))
                .collect::<OpResult<Row>>()?,
            Err(e) if not_found(&e) && !clust_access => Row::new(),
            Err(e) if not_found(&e) => break,
            Err(e) => return Err(e.code()),
        };
        if stop(&row) {
            break;
        }
        rows.push(row);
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

/// One engine instance, shared by connections.
struct Db {
    rt: Runtime,
    engine: Result<ib::Engine, DbErr>,
    /// The schemas of the tables, by name (`"db/table"`).
    tables: Mutex<HashMap<String, TableSchema>>,
    /// The files' directory, unless the caller owns it.
    _dir: Option<TempDir>,
}

impl Db {
    fn start() -> Db {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::start_in(dir.path());
        Db { _dir: Some(dir), ..db }
    }

    /// Starts an engine on the files in `dir`, or on new ones.
    fn start_in(dir: &Path) -> Db {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let engine = rt.block_on(async {
            let mut cfg = Config::new();
            let home = format!("{}/", dir.display());
            cfg.set_text("data_home_dir", &home).map_err(code)?;
            cfg.set_text("log_group_home_dir", &home).map_err(code)?;
            // The files of the C oracle, so that we can open them.
            cfg.set_text("data_file_path", "ibdata1:16M:autoextend")
                .map_err(code)?;
            cfg.set_int("log_files_in_group", 2).map_err(code)?;
            cfg.set_int("log_file_size", 4 << 20).map_err(code)?;
            let e = ib::Engine::startup(cfg, Some("Barracuda"))
                .await
                .map_err(code)?;
            e.database_create("test").await.map_err(code)?;
            Ok(e)
        });
        Db { rt, engine, tables: Mutex::default(), _dir: None }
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
    fn ddl<T>(
        &self,
        f: impl AsyncFnOnce(&ib::Trx) -> OpResult<T>,
    ) -> OpResult<T> {
        let engine = self.engine()?;
        self.rt.block_on(async {
            let trx = engine
                .trx_begin(TrxLevel::RepeatableRead)
                .await
                .map_err(code)?;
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
        })
    }
}

/// [`Engine`] over `innodb::api`: one connection (with its own
/// transaction) to an engine instance. See the module docs.
pub struct InnodbEngine {
    db: Arc<Db>,
    trx: Option<ib::Trx>,
}

impl InnodbEngine {
    /// Starts an engine in a fresh temporary directory. A startup failure
    /// is kept and reported by every operation.
    pub fn new() -> InnodbEngine {
        InnodbEngine { db: Arc::new(Db::start()), trx: None }
    }

    /// Starts an engine on the files in `dir`, or on new ones. It knows
    /// the tables of an earlier engine only for [`Self::dump`].
    pub fn open(dir: &Path) -> InnodbEngine {
        InnodbEngine { db: Arc::new(Db::start_in(dir)), trx: None }
    }

    /// The contents of the database.
    pub fn dump(&self) -> Dump {
        self.db.rt.block_on(Dump::of(self.db.engine().unwrap()))
    }

    /// Shuts the engine down. An open transaction stays open, so with
    /// [`ib::ShutdownMode::NoBufpoolFlush`] this is a crash.
    pub fn shutdown(mut self, mode: ib::ShutdownMode) {
        std::mem::forget(self.trx.take());
        let engine = self.db.engine().unwrap().clone();
        self.db.rt.block_on(engine.shutdown(mode)).unwrap();
    }

    /// The startup error, if the engine did not start.
    pub fn startup_error(&self) -> Option<DbErr> {
        self.db.engine.as_ref().err().copied()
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
}

impl Default for InnodbEngine {
    fn default() -> Self {
        InnodbEngine::new()
    }
}

impl Drop for InnodbEngine {
    fn drop(&mut self) {
        if let Some(trx) = self.trx.take() {
            let _ = self.db.rt.block_on(trx.rollback());
        }
    }
}

/// Several connections to one `innodb::api` engine.
pub struct InnodbShared {
    db: Arc<Db>,
}

impl InnodbShared {
    /// Starts an engine in a fresh temporary directory.
    pub fn new() -> InnodbShared {
        InnodbShared { db: Arc::new(Db::start()) }
    }

    /// Starts an engine on the files in `dir`, which have `tables`, or on
    /// new ones. After a crash, the open transactions are rolled back when
    /// this returns.
    pub fn open(dir: &Path, tables: &[TableSchema]) -> OpResult<InnodbShared> {
        let db = Db::start_in(dir);
        let srv = db.engine()?.srv().expect("a running engine");
        db.rt
            .block_on(srv.wait_for_recovered_rollback())
            .map_err(|e| code(ib::Error::from(e)))?;
        db.tables
            .lock()
            .unwrap()
            .extend(tables.iter().map(|t| (t.name().to_owned(), t.clone())));
        Ok(InnodbShared { db: Arc::new(db) })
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
        Box::new(InnodbEngine { db: self.db.clone(), trx: None })
    }

    fn lock_sys(&self) -> Option<&LockSys> {
        let engine = self.db.engine().ok()?;
        engine.srv().map(|srv| &srv.lock_sys)
    }

    fn keep_history(&self) -> OpResult<()> {
        let engine = self.db.engine()?;
        engine
            .set_history_retention(ib::HistoryRetention::UntilTrimmed)
            .map_err(code)
    }

    fn trim_history(&self, lsn: Lsn) -> OpResult<()> {
        let engine = self.db.engine()?;
        self.db.rt.block_on(engine.trim_history(lsn)).map(drop).map_err(code)
    }

    fn validate(&self, table: &str) -> Result<(), String> {
        let engine = self.db.engine().map_err(|e| e.name())?;
        self.db.rt.block_on(async {
            let srv = engine.srv().expect("a running engine");
            let id = engine.table_get_id(table).await;
            let id = id.map_err(|e| format!("{table}: {e}"))?;
            let row_table = srv.adapters.row_env().table(id.0);
            let row_table = row_table.ok_or("the table is not loaded")?;
            for index in &row_table.indexes {
                let mut io =
                    srv.io.mtr().await.map_err(|e| format!("{e:?}"))?;
                btr_validate_index(&mut io, &index.def).await.map_err(
                    |e| format!("{table}.{}: {e}", index.dict.name),
                )?;
            }
            Ok(())
        })
    }
}

impl Engine for InnodbEngine {
    fn name(&self) -> String {
        "innodb::api".into()
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        self.db.ddl(async |trx| {
            trx.table_create(schema).await.map(drop).map_err(code)
        })?;
        self.db
            .tables
            .lock()
            .unwrap()
            .insert(schema.name().to_owned(), schema.clone());
        Ok(())
    }

    fn drop_table(&mut self, table: &str) -> OpResult<()> {
        self.db.ddl(async |trx| trx.table_drop(table).await.map_err(code))?;
        self.db.tables.lock().unwrap().remove(table);
        Ok(())
    }

    fn truncate_table(&mut self, table: &str) -> OpResult<()> {
        let engine = self.db.engine()?;
        self.db
            .rt
            .block_on(engine.table_truncate(table))
            .map(drop)
            .map_err(code)
    }

    fn create_index(&mut self, table: &str, index: &IndexDef) -> OpResult<()> {
        self.db.ddl(async |trx| {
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
        })?;
        let mut tables = self.db.tables.lock().unwrap();
        let schema = tables.get(table).ok_or(DbErr::TableNotFound)?;
        let mut spec = crate::engine::spec_of(schema);
        spec.indexes.push(index.clone());
        let schema = spec.build_as(schema.format(), schema.page_size())?;
        tables.insert(table.to_owned(), schema);
        Ok(())
    }

    fn create_database(&mut self, name: &str) -> OpResult<()> {
        let engine = self.db.engine()?;
        self.db.rt.block_on(engine.database_create(name)).map_err(|e| {
            if e.code() == DbErr::InvalidInput {
                DbErr::Error
            } else {
                e.code()
            }
        })
    }

    fn drop_database(&mut self, name: &str) -> OpResult<()> {
        let engine = self.db.engine()?;
        self.db.rt.block_on(engine.database_drop(name)).map_err(code)?;
        let prefix = format!("{name}/");
        self.db.tables.lock().unwrap().retain(|t, _| !t.starts_with(&prefix));
        Ok(())
    }

    fn list_tables(&mut self, db: &str) -> OpResult<Vec<String>> {
        let prefix = format!("{db}/");
        let names = self.db.ddl(async |trx| {
            let mut names = Vec::new();
            trx.schema_tables_iterate(&mut |n| {
                names.push(n.to_owned());
                std::ops::ControlFlow::Continue(())
            })
            .await
            .map_err(code)?;
            Ok(names)
        })?;
        Ok(names.into_iter().filter(|n| n.starts_with(&prefix)).collect())
    }

    fn begin(&mut self, level: TrxLevel) -> OpResult<()> {
        let engine = self.db.engine()?;
        if self.trx.is_some() {
            return Err(DbErr::Error);
        }
        self.trx =
            Some(self.db.rt.block_on(engine.trx_begin(level)).map_err(code)?);
        Ok(())
    }

    fn commit(&mut self) -> OpResult<()> {
        self.db.engine()?;
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        self.db.rt.block_on(trx.commit()).map_err(code)
    }

    fn rollback(&mut self) -> OpResult<()> {
        self.db.engine()?;
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        self.db.rt.block_on(trx.rollback()).map_err(code)
    }

    fn begin_at_lsn(&mut self, lsn: Lsn) -> OpResult<()> {
        let engine = self.db.engine()?;
        if self.trx.is_some() {
            return Err(DbErr::Error);
        }
        let trx = self.db.rt.block_on(engine.trx_begin_at_lsn(lsn));
        self.trx = Some(trx.map_err(code)?);
        Ok(())
    }

    fn commit_with_lsn(&mut self) -> OpResult<Option<Lsn>> {
        self.db.engine()?;
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        self.db.rt.block_on(trx.commit_with_lsn()).map_err(code)
    }

    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.db.engine()?;
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        self.db.rt.block_on(trx.savepoint_take(name)).map_err(code)
    }

    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.db.engine()?;
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        self.db.rt.block_on(trx.savepoint_rollback(Some(name))).map_err(code)
    }

    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        self.db.rt.block_on(async {
            let mut cur =
                engine.open_table(table, Some(trx)).await.map_err(code)?;
            let mut t = cur.clust_read_tuple_create();
            fill_row(&mut t, &schema, row)?;
            cur.insert_row(&t).await.map_err(code)
        })
    }

    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        self.db.rt.block_on(async {
            let mut cur =
                engine.open_table(table, Some(trx)).await.map_err(code)?;
            cur.set_lock_mode(LckMode::X).await.map_err(code)?;
            seek_pk(&mut cur, &schema, pk).await?;
            let mut old = cur.clust_read_tuple_create();
            cur.read_row(&mut old).await.map_err(code)?;
            let mut new = cur.clust_read_tuple_create();
            fill_row(&mut new, &schema, row)?;
            cur.update_row(&old, &new).await.map_err(code)
        })
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        self.db.rt.block_on(async {
            let mut cur =
                engine.open_table(table, Some(trx)).await.map_err(code)?;
            cur.set_lock_mode(LckMode::X).await.map_err(code)?;
            seek_pk(&mut cur, &schema, pk).await?;
            cur.delete_row().await.map_err(code)
        })
    }

    fn get(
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
        self.db.rt.block_on(read_rows(
            engine,
            trx,
            &schema,
            &spec,
            true,
            &|r| !matcher.matches(r),
        ))
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        let (engine, trx, schema) = self.ctx(table)?;
        self.db.rt.block_on(read_rows(
            engine,
            trx,
            &schema,
            spec,
            true,
            &|_| false,
        ))
    }
}
