//! [`COracleEngine`]: the [`Engine`] contract implemented over the original
//! Embedded InnoDB 1.0.6 C library (`oracle/innodb-oracle`). Built only
//! with the `c-oracle` feature.
//!
//! Each [`COracleShared`] holds one [`Oracle`] session (the process-wide
//! C engine, exclusive while the session lives, with a fresh database), so
//! engines in one test binary run one at a time. A [`COracleEngine`] is one
//! connection with its own session; [`COracleShared`] hands out several
//! connections ([`SharedEngine`]) for multithreaded tests. Harness table
//! names `"test/t"` are mapped to `"<session db>/t"`, and `"db/t"` for any
//! other database to `"<session db>_db/t"`. DDL runs in its own
//! transaction with the exclusive schema lock.
//!
//! Every operation is the `ib_*` call sequence a C client would use:
//!
//! * `insert`: `ib_cursor_open_table`, `ib_clust_read_tuple_create`,
//!   `ib_col_set_value` / `ib_tuple_write_*`, `ib_cursor_insert_row`.
//! * `update` / `delete`: `ib_cursor_set_lock_mode(IB_LOCK_X)`,
//!   `ib_cursor_moveto(GE)` on the full clustered key (result 0
//!   required), `ib_cursor_read_row`, `ib_cursor_update_row` /
//!   `ib_cursor_delete_row`.
//! * reads: `ib_cursor_open_index_using_name`,
//!   `ib_cursor_set_cluster_access`, `ib_cursor_first` / `last` /
//!   `moveto`, then `ib_cursor_read_row` and `ib_cursor_next` / `prev`.

use std::{collections::HashMap, sync::Mutex};

use innodb::api::{ColType, ColumnDef};
use innodb_oracle::{
    self as ora, IbErr, LockMode, Oracle, SearchMode, TableFormat, Trx,
};

use crate::{
    dump::{Dump, index_names},
    engine::{
        ColAttr, ColSpec, DbErr, Direction, Engine, IndexDef, Key, OpResult,
        Row, ScanSpec, SchemaSpec, SharedEngine, SrchMode, TableSchema,
        TblFmt, TrxLevel, Value, spec_of,
    },
};

fn err(e: IbErr) -> DbErr {
    DbErr::from_i32(e.raw() as i32).expect("1.0.6 error code")
}

fn level(l: TrxLevel) -> ora::TrxLevel {
    match l {
        TrxLevel::ReadUncommitted => ora::TrxLevel::ReadUncommitted,
        TrxLevel::ReadCommitted => ora::TrxLevel::ReadCommitted,
        TrxLevel::RepeatableRead => ora::TrxLevel::RepeatableRead,
        TrxLevel::Serializable => ora::TrxLevel::Serializable,
    }
}

fn mode(m: SrchMode) -> SearchMode {
    match m {
        SrchMode::G => SearchMode::G,
        SrchMode::Ge => SearchMode::Ge,
        SrchMode::L => SearchMode::L,
        SrchMode::Le => SearchMode::Le,
    }
}

fn col_type(t: ColType) -> ora::ColType {
    match t {
        ColType::Varchar => ora::ColType::Varchar,
        ColType::Char => ora::ColType::Char,
        ColType::Binary => ora::ColType::Binary,
        ColType::Varbinary => ora::ColType::Varbinary,
        ColType::Blob => ora::ColType::Blob,
        ColType::Int => ora::ColType::Int,
        ColType::Sys => ora::ColType::Sys,
        ColType::Float => ora::ColType::Float,
        ColType::Double => ora::ColType::Double,
        ColType::Decimal => ora::ColType::Decimal,
        ColType::VarcharAnycharset => ora::ColType::VarcharAnycharset,
        ColType::CharAnycharset => ora::ColType::CharAnycharset,
    }
}

/// Writes a harness value into a tuple field of column `c`.
fn set(
    t: &mut ora::Tuple<'_>,
    i: usize,
    c: &ColumnDef,
    v: &Value,
) -> OpResult<()> {
    let r = match v {
        Value::Null => t.set_null(i),
        Value::Bytes(b) => t.set_bytes(i, b),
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
    r.map_err(err)
}

/// Reads tuple field `i` (column `c`) as a harness value.
fn get(t: &ora::Tuple<'_>, i: usize, c: &ColumnDef) -> OpResult<Value> {
    if t.col_len(i) == ora::SQL_NULL {
        return Ok(Value::Null);
    }
    if c.col_type != ColType::Int {
        return Ok(Value::Bytes(t.get_bytes(i).unwrap_or_default()));
    }
    let v = if c.is_unsigned() {
        Value::UInt(
            match c.len {
                1 => t.read_u8(i).map(u64::from),
                2 => t.read_u16(i).map(u64::from),
                4 => t.read_u32(i).map(u64::from),
                _ => t.read_u64(i),
            }
            .map_err(err)?,
        )
    } else {
        Value::Int(
            match c.len {
                1 => t.read_i8(i).map(i64::from),
                2 => t.read_i16(i).map(i64::from),
                4 => t.read_i32(i).map(i64::from),
                _ => t.read_i64(i),
            }
            .map_err(err)?,
        )
    };
    Ok(v)
}

/// The definition of a table as the C dictionary has it.
fn visited_spec(t: &ora::VisitedTable) -> SchemaSpec {
    let col = |c: &ora::VisitedCol| {
        let col_type = ColType::try_from(c.mtype).unwrap();
        let attr = ColAttr::from_bits(c.attr.0);
        ColSpec::new(&c.name, col_type, attr, c.len as u32)
    };
    let index = |i: &ora::VisitedIndex| IndexDef {
        name: i.name.clone(),
        cols: i.cols.iter().map(|(c, p)| (c.clone(), *p as u32)).collect(),
        clustered: i.clustered,
        unique: i.unique,
    };
    SchemaSpec {
        name: t.name.clone(),
        format: TblFmt::try_from(t.format).unwrap(),
        page_size: t.page_size as u32,
        cols: t
            .cols
            .iter()
            .map(col)
            .filter(|c| c.col_type != ColType::Sys)
            .collect(),
        indexes: t.indexes.iter().map(index).collect(),
    }
}

/// The C engine's database shared by connections: the oracle session and
/// the schemas of the tables created through any connection. Implements
/// [`SharedEngine`] (one connection per worker thread); [`COracleEngine`]
/// is one connection that owns its `COracleShared`.
pub struct COracleShared {
    oracle: Oracle,
    tables: Mutex<HashMap<String, TableSchema>>,
}

impl COracleShared {
    /// Acquires an oracle session (blocks while another engine in this
    /// process holds one).
    pub fn new() -> COracleShared {
        COracleShared {
            oracle: Oracle::acquire(),
            tables: Mutex::new(HashMap::new()),
        }
    }

    /// The C engine's data directory (`ibdata1`, `ib_logfile*`).
    pub fn data_dir(&self) -> &std::path::Path {
        self.oracle.data_dir()
    }

    /// The C database for harness database `db`: `test` is the session's
    /// own database, any other is `<session db>_<db>` (created with
    /// [`Engine::create_database`]).
    fn c_db(&self, db: &str) -> String {
        if db == "test" {
            self.oracle.db().to_owned()
        } else {
            format!("{}_{db}", self.oracle.db())
        }
    }

    /// The C name of harness table `db/t`.
    fn c_name(&self, table: &str) -> String {
        match table.split_once('/') {
            Some((db, t)) => format!("{}/{t}", self.c_db(db)),
            None => self.oracle.table_name(table),
        }
    }

    fn schema(&self, table: &str) -> OpResult<TableSchema> {
        let tables = self.tables.lock().unwrap();
        tables.get(table).cloned().ok_or(DbErr::TableNotFound)
    }

    /// The contents of the harness database `db`.
    fn dump(&self, db: &str) -> Dump {
        let prefix = format!("{}/", self.c_db(db));
        let schemas = self
            .ddl(|trx| {
                let mut names = trx.tables()?;
                names.retain(|n| n.starts_with(&prefix));
                names.sort();
                names.iter().map(|n| trx.table_schema_visit(n)).collect()
            })
            .expect("schemas");
        let schemas: Vec<ora::VisitedTable> = schemas;
        let mut dump = Dump::default();
        let trx = self.oracle.begin(ora::TrxLevel::RepeatableRead);
        for t in &schemas {
            let mut spec = visited_spec(t);
            spec.name = t.name.replacen(&prefix, &format!("{db}/"), 1);
            let schema = spec.build_as(TblFmt::Compact, 0).unwrap();
            dump.add_schema(&spec);
            let scan = |index, direction| {
                let s = ScanSpec { direction, ..ScanSpec::full(index) };
                read_rows(&trx, &schema, &t.name, &s, &|_| false)
                    .unwrap_or_else(|e| panic!("{} {s:?}: {e:?}", t.name))
            };
            for index in index_names(&spec) {
                let rows = scan(index, Direction::Forward);
                let back = scan(index, Direction::Backward);
                dump.add_rows(&spec.name, index, &rows, back);
            }
        }
        trx.commit().unwrap();
        dump
    }

    /// Runs `f` in a DDL transaction holding the exclusive schema lock;
    /// commits on success, rolls back on error.
    fn ddl<T>(
        &self,
        f: impl FnOnce(&Trx<'_>) -> Result<T, IbErr>,
    ) -> OpResult<T> {
        let trx = self.oracle.begin(ora::TrxLevel::RepeatableRead);
        trx.schema_lock_exclusive().map_err(err)?;
        match f(&trx) {
            Ok(v) => trx.commit().map(|()| v).map_err(err),
            Err(e) => {
                let _ = trx.rollback();
                Err(err(e))
            }
        }
    }
}

impl Default for COracleShared {
    fn default() -> Self {
        COracleShared::new()
    }
}

impl SharedEngine for COracleShared {
    fn name(&self) -> String {
        "c-oracle".into()
    }

    fn connect(&self) -> Box<dyn Engine + '_> {
        Box::new(COracleConn { trx: None, shared: self })
    }
}

/// One connection to a [`COracleShared`]: at most one open transaction.
pub struct COracleConn<'a> {
    trx: Option<Trx<'a>>,
    shared: &'a COracleShared,
}

/// [`Engine`] over the original C library: one connection with its own
/// [`COracleShared`]. See the module docs.
pub struct COracleEngine {
    // Declared before `shared`, so it is dropped (rolled back) first.
    conn: COracleConn<'static>,
    shared: Box<COracleShared>,
}

impl COracleEngine {
    /// Acquires an oracle session (blocks while another engine in this
    /// process holds one).
    pub fn new() -> COracleEngine {
        let shared = Box::new(COracleShared::new());
        // SAFETY: `conn` borrows the boxed `COracleShared`, whose address
        // is stable and which outlives it: `conn` is declared before
        // `shared`, so it is dropped first, and `shared` is never moved
        // out or replaced.
        let r: &'static COracleShared =
            unsafe { &*(shared.as_ref() as *const COracleShared) };
        COracleEngine { conn: COracleConn { trx: None, shared: r }, shared }
    }

    /// The C engine's data directory (`ibdata1`, `ib_logfile*`).
    pub fn data_dir(&self) -> &std::path::Path {
        self.shared.data_dir()
    }

    /// The contents of the harness database `db`.
    pub fn dump(&self, db: &str) -> Dump {
        self.shared.dump(db)
    }
}

impl Default for COracleEngine {
    fn default() -> Self {
        COracleEngine::new()
    }
}

/// Positions `cur` on the row whose full clustered key is `pk`.
fn seek_pk(
    cur: &ora::Cursor<'_>,
    schema: &TableSchema,
    pk: &Key,
) -> OpResult<()> {
    let clustered = schema.clustered_index().ok_or(DbErr::Unsupported)?;
    if pk.len() != clustered.columns().len() {
        return Err(DbErr::RecordNotFound);
    }
    let mut key = cur.clust_search_tuple();
    for (i, (ic, v)) in clustered.columns().iter().zip(pk).enumerate() {
        let c =
            &schema.columns()[schema.column_index(&ic.name).expect("column")];
        set(&mut key, i, c, v)?;
    }
    match cur.moveto(&key, SearchMode::Ge) {
        Ok(0) => Ok(()),
        Ok(_) | Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => {
            Err(DbErr::RecordNotFound)
        }
        Err(e) => Err(err(e)),
    }
}

fn fill_row(
    t: &mut ora::Tuple<'_>,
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

fn read_row(t: &ora::Tuple<'_>, schema: &TableSchema) -> OpResult<Row> {
    schema.columns().iter().enumerate().map(|(i, c)| get(t, i, c)).collect()
}

/// Shared read path of `get` and `scan`. `stop` ends the scan early.
fn read_rows(
    trx: &Trx<'_>,
    schema: &TableSchema,
    name: &str,
    spec: &ScanSpec,
    stop: &dyn Fn(&Row) -> bool,
) -> OpResult<Vec<Row>> {
    let cur = trx.open_table(name).map_err(err)?;
    let sec = match &spec.index {
        Some(i) => {
            let s = cur.open_index(i).map_err(err)?;
            s.set_cluster_access();
            Some(s)
        }
        None => None,
    };
    let c = sec.as_ref().unwrap_or(&cur);
    let index_cols: Vec<usize> = match &spec.index {
        // A table without a clustered index (implicit GEN_CLUST_INDEX)
        // can be scanned, but not positioned on a key.
        None => schema.clustered_index().map_or(&[][..], |i| i.columns()),
        Some(i) => schema
            .indexes()
            .iter()
            .find(|x| x.name().eq_ignore_ascii_case(i))
            .ok_or(DbErr::TableNotFound)?
            .columns(),
    }
    .iter()
    .map(|ic| schema.column_index(&ic.name).expect("column"))
    .collect();
    let positioned = match &spec.start {
        None => match spec.direction {
            Direction::Forward => c.first(),
            Direction::Backward => c.last(),
        },
        Some((key, m)) => {
            let mut k = if spec.index.is_some() {
                c.sec_search_tuple()
            } else {
                c.clust_search_tuple()
            };
            for (i, v) in key.iter().enumerate() {
                set(&mut k, i, &schema.columns()[index_cols[i]], v)?;
            }
            c.moveto(&k, mode(*m)).map(|_| ())
        }
    };
    match positioned {
        Ok(()) => {}
        Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(err(e)),
    }
    let mut tpl = cur.clust_read_tuple();
    let mut rows = Vec::new();
    let limit = spec.limit.unwrap_or(usize::MAX);
    while rows.len() < limit {
        match c.read_row(&mut tpl) {
            Ok(()) => {}
            Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => break,
            Err(e) => return Err(err(e)),
        }
        let row = read_row(&tpl, schema)?;
        if stop(&row) {
            break;
        }
        rows.push(row);
        tpl.clear();
        let moved = match spec.direction {
            Direction::Forward => c.next(),
            Direction::Backward => c.prev(),
        };
        match moved {
            Ok(()) => {}
            Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => break,
            Err(e) => return Err(err(e)),
        }
    }
    Ok(rows)
}

impl<'a> COracleConn<'a> {
    fn ctx(&self, table: &str) -> OpResult<(&Trx<'a>, TableSchema, String)> {
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        let schema = self.shared.schema(table)?;
        Ok((trx, schema, self.shared.c_name(table)))
    }

    /// The C `ib_table_schema_*` / `ib_index_schema_*` sequence for
    /// `spec`, named `name`, then `ib_table_create`.
    fn create_c_table(&self, name: &str, spec: &SchemaSpec) -> OpResult<()> {
        let fmt = match spec.format {
            TblFmt::Redundant => TableFormat::Redundant,
            TblFmt::Compact => TableFormat::Compact,
            TblFmt::Dynamic => TableFormat::Dynamic,
            TblFmt::Compressed => TableFormat::Compressed,
        };
        let oracle = &self.shared.oracle;
        let mut s = oracle
            .table_schema(name, fmt, spec.page_size as u64)
            .map_err(err)?;
        for c in &spec.cols {
            s.add_col_ext(
                &c.name,
                col_type(c.col_type),
                ora::ColAttr(c.attr.bits()),
                0,
                c.len as u64,
            )
            .map_err(err)?;
        }
        for i in &spec.indexes {
            let mut idx = s.add_index(&i.name).map_err(err)?;
            for (c, p) in &i.cols {
                idx.add_col(c, *p as u64).map_err(err)?;
            }
            if i.clustered {
                idx.set_clustered().map_err(err)?;
            }
            if i.unique {
                idx.set_unique().map_err(err)?;
            }
        }
        oracle.create_table(&s).map_err(err)?;
        Ok(())
    }
}

impl Engine for COracleEngine {
    fn name(&self) -> String {
        self.conn.name()
    }
    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        self.conn.create_table(schema)
    }
    fn begin(&mut self, l: TrxLevel) -> OpResult<()> {
        self.conn.begin(l)
    }
    fn commit(&mut self) -> OpResult<()> {
        self.conn.commit()
    }
    fn rollback(&mut self) -> OpResult<()> {
        self.conn.rollback()
    }
    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.conn.savepoint(name)
    }
    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.conn.rollback_to_savepoint(name)
    }
    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        self.conn.insert(table, row)
    }
    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        self.conn.update(table, pk, row)
    }
    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        self.conn.delete(table, pk)
    }
    fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>> {
        self.conn.get(table, index, key)
    }
    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        self.conn.scan(table, spec)
    }
    fn define_table(&mut self, spec: &SchemaSpec) -> OpResult<()> {
        self.conn.define_table(spec)
    }
    fn check_table_schema(
        &mut self,
        name: &str,
        format: TblFmt,
        page_size: u32,
    ) -> OpResult<()> {
        self.conn.check_table_schema(name, format, page_size)
    }
    fn drop_table(&mut self, table: &str) -> OpResult<()> {
        self.conn.drop_table(table)
    }
    fn truncate_table(&mut self, table: &str) -> OpResult<()> {
        self.conn.truncate_table(table)
    }
    fn create_index(&mut self, table: &str, index: &IndexDef) -> OpResult<()> {
        self.conn.create_index(table, index)
    }
    fn create_database(&mut self, name: &str) -> OpResult<()> {
        self.conn.create_database(name)
    }
    fn drop_database(&mut self, name: &str) -> OpResult<()> {
        self.conn.drop_database(name)
    }
    fn list_tables(&mut self, db: &str) -> OpResult<Vec<String>> {
        self.conn.list_tables(db)
    }
}

impl<'a> Engine for COracleConn<'a> {
    fn name(&self) -> String {
        "c-oracle".into()
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        self.define_table(&spec_of(schema))
    }

    fn define_table(&mut self, spec: &SchemaSpec) -> OpResult<()> {
        let name = self.shared.c_name(&spec.name);
        self.create_c_table(&name, spec)?;
        // The row codec needs the columns; describe the table to it as
        // COMPACT (the format does not change how rows are written).
        let schema = spec.build_as(TblFmt::Compact, 0).unwrap_or_else(|e| {
            panic!(
                "the C library accepted {spec:?}, which innodb::api's \
                 schema builder rejects with {e:?}"
            )
        });
        self.shared.tables.lock().unwrap().insert(spec.name.clone(), schema);
        Ok(())
    }

    fn check_table_schema(
        &mut self,
        name: &str,
        format: TblFmt,
        page_size: u32,
    ) -> OpResult<()> {
        let fmt = match format {
            TblFmt::Redundant => TableFormat::Redundant,
            TblFmt::Compact => TableFormat::Compact,
            TblFmt::Dynamic => TableFormat::Dynamic,
            TblFmt::Compressed => TableFormat::Compressed,
        };
        // The name is passed as given: this checks the name itself.
        self.shared
            .oracle
            .table_schema(name, fmt, page_size as u64)
            .map(drop)
            .map_err(err)
    }

    fn drop_table(&mut self, table: &str) -> OpResult<()> {
        let name = self.shared.c_name(table);
        self.shared.ddl(|trx| trx.drop_table(&name))?;
        self.shared.tables.lock().unwrap().remove(table);
        Ok(())
    }

    fn truncate_table(&mut self, table: &str) -> OpResult<()> {
        let name = self.shared.c_name(table);
        self.shared.oracle.truncate_table(&name).map(drop).map_err(err)
    }

    fn create_index(&mut self, table: &str, index: &IndexDef) -> OpResult<()> {
        let name = self.shared.c_name(table);
        self.shared.ddl(|trx| {
            let mut idx = trx.index_schema(&index.name, &name)?;
            for (c, p) in &index.cols {
                idx.add_col(c, *p as u64)?;
            }
            if index.clustered {
                idx.set_clustered()?;
            }
            if index.unique {
                idx.set_unique()?;
            }
            idx.create().map(drop)
        })?;
        let mut tables = self.shared.tables.lock().unwrap();
        let schema = tables.get(table).ok_or(DbErr::TableNotFound)?;
        let mut spec = spec_of(schema);
        spec.indexes.push(index.clone());
        let schema = spec.build_as(TblFmt::Compact, 0)?;
        tables.insert(table.to_owned(), schema);
        Ok(())
    }

    fn create_database(&mut self, name: &str) -> OpResult<()> {
        let db = self.shared.c_db(name);
        if self.shared.oracle.create_database(&db) {
            Ok(())
        } else {
            Err(DbErr::Error)
        }
    }

    fn drop_database(&mut self, name: &str) -> OpResult<()> {
        let db = self.shared.c_db(name);
        self.shared.oracle.drop_database(&db).map_err(err)?;
        let prefix = format!("{name}/");
        self.shared
            .tables
            .lock()
            .unwrap()
            .retain(|t, _| !t.starts_with(&prefix));
        // Upstream's fil_rmdir() removes the directory relative to the
        // current directory, not the data directory (see Oracle's Drop).
        let _ = std::fs::remove_dir(self.shared.data_dir().join(&db));
        Ok(())
    }

    fn list_tables(&mut self, db: &str) -> OpResult<Vec<String>> {
        let c_prefix = format!("{}/", self.shared.c_db(db));
        let names = self.shared.ddl(|trx| trx.tables())?;
        Ok(names
            .into_iter()
            .filter_map(|n| {
                n.strip_prefix(&c_prefix).map(|t| format!("{db}/{t}"))
            })
            .collect())
    }

    fn begin(&mut self, l: TrxLevel) -> OpResult<()> {
        if self.trx.is_some() {
            return Err(DbErr::Error);
        }
        self.trx = Some(self.shared.oracle.begin(level(l)));
        Ok(())
    }

    fn commit(&mut self) -> OpResult<()> {
        self.trx.take().ok_or(DbErr::Error)?.commit().map_err(err)
    }

    /// Rolls back; a transaction InnoDB already rolled back (after
    /// `DB_DEADLOCK`, or `DB_LOCK_WAIT_TIMEOUT` with `rollback_on_timeout`)
    /// is released instead, as `ib_deadlock` does.
    fn rollback(&mut self) -> OpResult<()> {
        let trx = self.trx.take().ok_or(DbErr::Error)?;
        if trx.state() == ora::TrxState::Active {
            trx.rollback().map_err(err)
        } else {
            trx.release().map_err(err)
        }
    }

    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.trx.as_ref().ok_or(DbErr::Error)?.savepoint_take(name);
        Ok(())
    }

    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.trx
            .as_ref()
            .ok_or(DbErr::Error)?
            .savepoint_rollback(name)
            .map_err(err)
    }

    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        let (trx, schema, name) = self.ctx(table)?;
        let cur = trx.open_table(&name).map_err(err)?;
        let mut t = cur.clust_read_tuple();
        fill_row(&mut t, &schema, row)?;
        cur.insert_row(&t).map_err(err)
    }

    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        let (trx, schema, name) = self.ctx(table)?;
        let cur = trx.open_table(&name).map_err(err)?;
        cur.set_lock_mode(LockMode::Exclusive).map_err(err)?;
        seek_pk(&cur, &schema, pk)?;
        let mut old = cur.clust_read_tuple();
        cur.read_row(&mut old).map_err(err)?;
        let mut new = cur.clust_read_tuple();
        fill_row(&mut new, &schema, row)?;
        cur.update_row(&old, &new).map_err(err)
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        let (trx, schema, name) = self.ctx(table)?;
        let cur = trx.open_table(&name).map_err(err)?;
        cur.set_lock_mode(LockMode::Exclusive).map_err(err)?;
        seek_pk(&cur, &schema, pk)?;
        cur.delete_row().map_err(err)
    }

    fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>> {
        let (trx, schema, name) = self.ctx(table)?;
        let spec = ScanSpec {
            index: index.map(str::to_owned),
            start: Some((key.clone(), SrchMode::Ge)),
            direction: Direction::Forward,
            limit: None,
        };
        let matcher = crate::KeyMatcher::new(&schema, index, key)?;
        read_rows(trx, &schema, &name, &spec, &|row| !matcher.matches(row))
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        let (trx, schema, name) = self.ctx(table)?;
        read_rows(trx, &schema, &name, spec, &|_| false)
    }
}
