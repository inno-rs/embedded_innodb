//! [`COracleEngine`]: the [`Engine`] contract implemented over the original
//! Embedded InnoDB 1.0.6 C library (`oracle/innodb-oracle`). Built only
//! with the `c-oracle` feature.
//!
//! Each engine holds one [`Oracle`] session (the process-wide C engine,
//! exclusive while the session lives, with a fresh database), so engines
//! in one test binary run one at a time. Harness table names `"db/t"` are
//! mapped to `"<session db>/t"`.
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

use std::collections::HashMap;

use innodb::api::{ColType, ColumnDef};
use innodb_oracle::{
    self as ora, IbErr, LockMode, Oracle, SearchMode, TableFormat, Trx,
};

use crate::engine::{
    DbErr, Direction, Engine, Key, OpResult, Row, ScanSpec, SrchMode,
    TableSchema, TrxLevel, Value,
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

/// [`Engine`] over the original C library. See the module docs.
pub struct COracleEngine {
    // Declared before `oracle`, so it is dropped (rolled back) first.
    trx: Option<Trx<'static>>,
    tables: HashMap<String, TableSchema>,
    oracle: Box<Oracle>,
}

impl COracleEngine {
    /// Acquires an oracle session (blocks while another engine in this
    /// process holds one).
    pub fn new() -> COracleEngine {
        COracleEngine {
            trx: None,
            tables: HashMap::new(),
            oracle: Box::new(Oracle::acquire()),
        }
    }

    /// The C engine's data directory (`ibdata1`, `ib_logfile*`).
    pub fn data_dir(&self) -> &std::path::Path {
        self.oracle.data_dir()
    }

    fn c_name(&self, table: &str) -> String {
        let t = table.split_once('/').map_or(table, |(_, t)| t);
        self.oracle.table_name(t)
    }

    fn ctx(
        &self,
        table: &str,
    ) -> OpResult<(&Trx<'static>, &TableSchema, String)> {
        let trx = self.trx.as_ref().ok_or(DbErr::Error)?;
        let schema = self.tables.get(table).ok_or(DbErr::TableNotFound)?;
        Ok((trx, schema, self.c_name(table)))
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
        None => schema.clustered_index().ok_or(DbErr::Unsupported)?.columns(),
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

impl Engine for COracleEngine {
    fn name(&self) -> String {
        "c-oracle".into()
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        let name = self.c_name(schema.name());
        let fmt = match schema.format() {
            innodb::api::TblFmt::Redundant => TableFormat::Redundant,
            innodb::api::TblFmt::Compact => TableFormat::Compact,
            innodb::api::TblFmt::Dynamic => TableFormat::Dynamic,
            innodb::api::TblFmt::Compressed => TableFormat::Compressed,
        };
        let mut s = self
            .oracle
            .table_schema(&name, fmt, schema.page_size() as u64)
            .map_err(err)?;
        for c in schema.columns() {
            s.add_col_ext(
                &c.name,
                col_type(c.col_type),
                ora::ColAttr(c.attr.bits()),
                c.client_type,
                c.len as u64,
            )
            .map_err(err)?;
        }
        for i in schema.indexes() {
            let mut idx = s.add_index(i.name()).map_err(err)?;
            for ic in i.columns() {
                idx.add_col(&ic.name, ic.prefix_len as u64).map_err(err)?;
            }
            if i.is_clustered() {
                idx.set_clustered().map_err(err)?;
            }
            if i.is_unique() {
                idx.set_unique().map_err(err)?;
            }
        }
        self.oracle.create_table(&s).map_err(err)?;
        self.tables.insert(schema.name().to_owned(), schema.clone());
        Ok(())
    }

    fn begin(&mut self, l: TrxLevel) -> OpResult<()> {
        if self.trx.is_some() {
            return Err(DbErr::Error);
        }
        let trx = self.oracle.begin(level(l));
        // SAFETY: `trx` borrows the boxed `Oracle`, whose address is stable
        // and which outlives it: `trx` is declared before `oracle` in the
        // struct, so it is dropped first, and it is never moved out.
        let trx: Trx<'static> =
            unsafe { std::mem::transmute::<Trx<'_>, Trx<'static>>(trx) };
        self.trx = Some(trx);
        Ok(())
    }

    fn commit(&mut self) -> OpResult<()> {
        self.trx.take().ok_or(DbErr::Error)?.commit().map_err(err)
    }

    fn rollback(&mut self) -> OpResult<()> {
        self.trx.take().ok_or(DbErr::Error)?.rollback().map_err(err)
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
        fill_row(&mut t, schema, row)?;
        cur.insert_row(&t).map_err(err)
    }

    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        let (trx, schema, name) = self.ctx(table)?;
        let cur = trx.open_table(&name).map_err(err)?;
        cur.set_lock_mode(LockMode::Exclusive).map_err(err)?;
        seek_pk(&cur, schema, pk)?;
        let mut old = cur.clust_read_tuple();
        cur.read_row(&mut old).map_err(err)?;
        let mut new = cur.clust_read_tuple();
        fill_row(&mut new, schema, row)?;
        cur.update_row(&old, &new).map_err(err)
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        let (trx, schema, name) = self.ctx(table)?;
        let cur = trx.open_table(&name).map_err(err)?;
        cur.set_lock_mode(LockMode::Exclusive).map_err(err)?;
        seek_pk(&cur, schema, pk)?;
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
        let matcher = crate::KeyMatcher::new(schema, index, key)?;
        read_rows(trx, schema, &name, &spec, &|row| !matcher.matches(row))
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        let (trx, schema, name) = self.ctx(table)?;
        read_rows(trx, schema, &name, spec, &|_| false)
    }
}
