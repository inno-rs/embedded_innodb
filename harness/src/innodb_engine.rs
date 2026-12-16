//! [`InnodbEngine`]: the [`Engine`] contract implemented over this crate's
//! public API, `innodb::api`.
//!
//! It issues the same `ib_*` call sequences as
//! [`crate::c_oracle`] (see there), through the async Rust API on a
//! current-thread Tokio runtime. Today [`innodb::api::Engine::startup`]
//! returns `DB_UNSUPPORTED`, so every operation reports that code; the
//! adapter becomes meaningful as the storage layers land.

use innodb::api::{
    self as ib, ColType, ColumnDef, Config, LckMode, SrchMode as Mode,
};
use tempfile::TempDir;
use tokio::runtime::Runtime;

use crate::engine::{
    DbErr, Direction, Engine, Key, OpResult, Row, ScanSpec, TableSchema,
    TrxLevel, Value,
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
        None => schema.clustered_index().ok_or(DbErr::Unsupported)?,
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
    match cur.moveto(&key, Mode::Ge).await {
        Ok(0) => Ok(()),
        Ok(_) => Err(DbErr::RecordNotFound),
        Err(e) if not_found(&e) => Err(DbErr::RecordNotFound),
        Err(e) => Err(e.code()),
    }
}

async fn read_rows(
    engine: &ib::Engine,
    trx: &ib::Trx,
    schema: &TableSchema,
    spec: &ScanSpec,
    stop: &dyn Fn(&Row) -> bool,
) -> OpResult<Vec<Row>> {
    let cur =
        engine.open_table(schema.name(), Some(trx)).await.map_err(code)?;
    let mut c = match &spec.index {
        Some(i) => {
            let mut s = cur.open_index_using_name(i).await.map_err(code)?;
            s.set_cluster_access();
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
            c.moveto(&k, *m).await.map(|_| ())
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
        match c.read_row(&mut tpl).await {
            Ok(()) => {}
            Err(e) if not_found(&e) => break,
            Err(e) => return Err(e.code()),
        }
        let row = schema
            .columns()
            .iter()
            .enumerate()
            .map(|(i, col)| get(&tpl, i, col))
            .collect::<OpResult<Row>>()?;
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

/// [`Engine`] over `innodb::api`. See the module docs.
pub struct InnodbEngine {
    rt: Runtime,
    engine: Result<ib::Engine, DbErr>,
    trx: Option<ib::Trx>,
    tables: std::collections::HashMap<String, TableSchema>,
    _dir: TempDir,
}

impl InnodbEngine {
    /// Starts an engine in a fresh temporary directory. A startup failure
    /// is kept and reported by every operation.
    pub fn new() -> InnodbEngine {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let dir = tempfile::tempdir().expect("temp dir");
        let engine = rt.block_on(async {
            let mut cfg = Config::new();
            let home = format!("{}/", dir.path().display());
            cfg.set_text("data_home_dir", &home).map_err(code)?;
            cfg.set_text("log_group_home_dir", &home).map_err(code)?;
            let e = ib::Engine::startup(cfg, Some("Barracuda"))
                .await
                .map_err(code)?;
            e.database_create("test").await.map_err(code)?;
            Ok(e)
        });
        InnodbEngine {
            rt,
            engine,
            trx: None,
            tables: Default::default(),
            _dir: dir,
        }
    }

    /// The startup error, if the engine did not start.
    pub fn startup_error(&self) -> Option<DbErr> {
        self.engine.as_ref().err().copied()
    }

    fn ctx(
        &self,
        table: &str,
    ) -> OpResult<(&ib::Engine, &ib::Trx, &TableSchema)> {
        let engine = self.engine.as_ref().map_err(|e| *e)?;
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        let schema = self.tables.get(table).ok_or(DbErr::TableNotFound)?;
        Ok((engine, trx, schema))
    }
}

impl Default for InnodbEngine {
    fn default() -> Self {
        InnodbEngine::new()
    }
}

impl Engine for InnodbEngine {
    fn name(&self) -> String {
        "innodb::api".into()
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        let engine = self.engine.as_ref().map_err(|e| *e)?;
        self.rt.block_on(async {
            let trx = engine
                .trx_begin(TrxLevel::RepeatableRead)
                .await
                .map_err(code)?;
            trx.schema_lock_exclusive().await.map_err(code)?;
            match trx.table_create(schema).await {
                Ok(_) => trx.commit().await.map_err(code),
                Err(e) => {
                    trx.rollback().await.map_err(code)?;
                    Err(e.code())
                }
            }
        })?;
        self.tables.insert(schema.name().to_owned(), schema.clone());
        Ok(())
    }

    fn begin(&mut self, level: TrxLevel) -> OpResult<()> {
        let engine = self.engine.as_ref().map_err(|e| *e)?;
        if self.trx.is_some() {
            return Err(DbErr::Error);
        }
        self.trx =
            Some(self.rt.block_on(engine.trx_begin(level)).map_err(code)?);
        Ok(())
    }

    fn commit(&mut self) -> OpResult<()> {
        self.engine.as_ref().map_err(|e| *e)?;
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        self.rt.block_on(trx.commit()).map_err(code)
    }

    fn rollback(&mut self) -> OpResult<()> {
        self.engine.as_ref().map_err(|e| *e)?;
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        self.rt.block_on(trx.rollback()).map_err(code)
    }

    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.engine.as_ref().map_err(|e| *e)?;
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        self.rt.block_on(trx.savepoint_take(name)).map_err(code)
    }

    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.engine.as_ref().map_err(|e| *e)?;
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        self.rt.block_on(trx.savepoint_rollback(Some(name))).map_err(code)
    }

    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        self.rt.block_on(async {
            let mut cur =
                engine.open_table(table, Some(trx)).await.map_err(code)?;
            let mut t = cur.clust_read_tuple_create();
            fill_row(&mut t, schema, row)?;
            cur.insert_row(&t).await.map_err(code)
        })
    }

    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        self.rt.block_on(async {
            let mut cur =
                engine.open_table(table, Some(trx)).await.map_err(code)?;
            cur.set_lock_mode(LckMode::X).await.map_err(code)?;
            seek_pk(&mut cur, schema, pk).await?;
            let mut old = cur.clust_read_tuple_create();
            cur.read_row(&mut old).await.map_err(code)?;
            let mut new = cur.clust_read_tuple_create();
            fill_row(&mut new, schema, row)?;
            cur.update_row(&old, &new).await.map_err(code)
        })
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        let (engine, trx, schema) = self.ctx(table)?;
        self.rt.block_on(async {
            let mut cur =
                engine.open_table(table, Some(trx)).await.map_err(code)?;
            cur.set_lock_mode(LckMode::X).await.map_err(code)?;
            seek_pk(&mut cur, schema, pk).await?;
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
        let matcher = crate::KeyMatcher::new(schema, index, key)?;
        let spec = ScanSpec {
            index: index.map(str::to_owned),
            start: Some((key.clone(), Mode::Ge)),
            direction: Direction::Forward,
            limit: None,
        };
        self.rt.block_on(read_rows(engine, trx, schema, &spec, &|r| {
            !matcher.matches(r)
        }))
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        let (engine, trx, schema) = self.ctx(table)?;
        self.rt.block_on(read_rows(engine, trx, schema, spec, &|_| false))
    }
}
