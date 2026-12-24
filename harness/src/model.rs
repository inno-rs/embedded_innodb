//! [`ModelEngine`]: an obviously-correct in-memory reference model of the
//! [`Engine`] contract, used as a test oracle. It lives in the harness, not
//! in the engine.
//!
//! Design: one `BTreeMap<pk, row>` per table for the clustered index and
//! one ordered set of `(secondary key, pk)` per secondary index. Every
//! statement validates first and mutates second, so a failing statement
//! changes nothing. The open transaction keeps an undo log of row images;
//! rollback (full or to a savepoint) replays it backwards.
//!
//! # Supported
//!
//! * INT columns (all widths, signed and unsigned) and VARCHAR / VARBINARY
//!   / BLOB columns, NULLs, `NOT NULL` checks (`DB_DATA_MISMATCH`).
//! * Clustered keys over several columns, unique and non-unique secondary
//!   indexes, index column prefixes, VARCHAR truncation to the column
//!   length.
//! * `DB_DUPLICATE_KEY` on clustered and unique secondary keys (NULLs in a
//!   unique secondary key never conflict, as in InnoDB).
//! * One connection, serial transactions: commit, rollback, savepoints.
//!   With a single connection every isolation level behaves like
//!   REPEATABLE READ (a transaction always sees its own changes and nothing
//!   else runs), so the level is accepted and ignored.
//! * Integer order is 1.0.6's, which is *not* numeric: integers are
//!   stored big-endian with the top bit flipped for UNSIGNED columns only
//!   and indexes compare bytes, so a signed `-1` sorts after `1` and an
//!   unsigned value with the top bit set sorts before `0`. The model
//!   compares the same bytes (found by running the model against the C
//!   library).
//!
//! # Not modelled
//!
//! * Locks, lock waits, deadlocks, lock wait timeouts. [`ModelShared`] adds
//!   other connections and their read views.
//! * Collations: strings compare as bytes. InnoDB compares VARCHAR with the
//!   latin1 collation (case-insensitive, trailing spaces ignored); the
//!   generator only produces `[a-z0-9]` without spaces, where the two
//!   orders agree.
//! * CHAR padding, FLOAT/DOUBLE/DECIMAL columns, BLOB prefix semantics
//!   beyond plain truncation, implicit `GEN_CLUST_INDEX` tables.
//! * Tables without an explicit clustered index (InnoDB's implicit
//!   `GEN_CLUST_INDEX` on a hidden row id) are modelled for inserts and
//!   scans (rows in insertion order); `update`, `delete` and clustered
//!   `get` on them report `DB_UNSUPPORTED` (the harness addresses rows by
//!   their clustered key, which these tables do not expose).
//! * COMPRESSED tables: the schema builder the model relies on
//!   ([`crate::SchemaSpec::build`], `innodb::api`) rejects them.
//! * Transactional DDL: `drop_table`, `truncate_table` and `create_index`
//!   take effect at once (the C library runs them in their own
//!   transaction); undo entries of an open transaction for a dropped or
//!   truncated table are discarded.

mod shared;

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use innodb::api::ColType;

pub use self::shared::ModelShared;

use crate::engine::{
    DbErr, Direction, Engine, IndexDef, Key, OpResult, Row, ScanSpec,
    SrchMode, TableSchema, TrxLevel, Value,
};

/// A deliberate defect, used to prove that the harness detects divergence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// The correct model.
    None,
    /// Unique secondary indexes accept duplicates.
    IgnoreUniqueSecondary,
    /// Rollback does not undo inserts.
    RollbackKeepsInserts,
    /// Scans with more than one row lose the last one.
    ScanDropsLast,
}

#[derive(Clone, Debug)]
struct ColumnInfo {
    col_type: ColType,
    unsigned: bool,
    not_null: bool,
    len: u32,
}

#[derive(Clone, Debug)]
struct IndexInfo {
    name: String,
    /// (column number, prefix length or 0)
    cols: Vec<(usize, u32)>,
    unique: bool,
}

#[derive(Clone, Debug)]
struct Table {
    cols: Vec<ColumnInfo>,
    /// Column names, in column order.
    col_names: Vec<String>,
    /// For a table without a clustered index: the next hidden row id
    /// (the clustered key is `[UInt(row id)]`).
    next_row_id: Option<u64>,
    /// `indexes[0]` is the clustered index.
    indexes: Vec<IndexInfo>,
    rows: BTreeMap<Key, Row>,
    /// One entry per secondary index (`indexes[1..]`).
    secondary: Vec<BTreeSet<(Key, Key)>>,
}

#[derive(Clone, Debug)]
struct Undo {
    table: String,
    /// Clustered key of a row the statement added (to remove on undo).
    added: Option<Key>,
    /// A row the statement removed (to put back on undo).
    removed: Option<Row>,
}

#[derive(Clone, Debug, Default)]
struct TrxState {
    undo: Vec<Undo>,
    savepoints: Vec<(Vec<u8>, usize)>,
}

/// The reference model. See the module docs.
#[derive(Clone, Debug)]
pub struct ModelEngine {
    tables: BTreeMap<String, Table>,
    trx: Option<TrxState>,
    bug: Bug,
}

impl Default for ModelEngine {
    fn default() -> Self {
        ModelEngine::new()
    }
}

fn truncate(v: &Value, len: u32) -> Value {
    match v {
        Value::Bytes(b) if len > 0 && b.len() > len as usize => {
            Value::Bytes(b[..len as usize].to_vec())
        }
        _ => v.clone(),
    }
}

/// Compares an index key with a (possibly shorter) search key on the
/// search key's fields only.
fn cmp_prefix(entry: &[Value], key: &[Value]) -> Ordering {
    entry
        .iter()
        .zip(key)
        .map(|(a, b)| a.cmp(b))
        .find(|o| o.is_ne())
        .unwrap_or(Ordering::Equal)
}

impl Table {
    fn new(schema: &TableSchema) -> Result<Table, DbErr> {
        let cols = schema
            .columns()
            .iter()
            .map(|c| ColumnInfo {
                col_type: c.col_type,
                unsigned: c.is_unsigned(),
                not_null: c.is_not_null(),
                len: c.len,
            })
            .collect();
        let info = |i: &innodb::api::IndexSchema| IndexInfo {
            name: i.name().to_owned(),
            cols: i
                .columns()
                .iter()
                .map(|c| {
                    (
                        schema.column_index(&c.name).expect("validated"),
                        c.prefix_len,
                    )
                })
                .collect(),
            unique: i.is_unique(),
        };
        let (mut indexes, next_row_id) = match schema.clustered_index() {
            Some(clustered) => (vec![info(clustered)], None),
            None => (
                vec![IndexInfo {
                    name: "GEN_CLUST_INDEX".into(),
                    cols: Vec::new(),
                    unique: true,
                }],
                Some(0),
            ),
        };
        indexes.extend(
            schema.indexes().iter().filter(|i| !i.is_clustered()).map(info),
        );
        let secondary = vec![BTreeSet::new(); indexes.len() - 1];
        let col_names =
            schema.columns().iter().map(|c| c.name.clone()).collect();
        Ok(Table {
            cols,
            col_names,
            next_row_id,
            indexes,
            rows: BTreeMap::new(),
            secondary,
        })
    }

    /// Validates the types and NULLs of a row and applies VARCHAR
    /// truncation.
    fn normalize(&self, row: &Row) -> OpResult<Row> {
        if row.len() != self.cols.len() {
            return Err(DbErr::DataMismatch);
        }
        row.iter()
            .zip(&self.cols)
            .map(|(v, c)| {
                let ok = match v {
                    Value::Null => !c.not_null,
                    Value::Int(_) => c.col_type == ColType::Int && !c.unsigned,
                    Value::UInt(_) => c.col_type == ColType::Int && c.unsigned,
                    Value::Bytes(_) => c.col_type != ColType::Int,
                };
                if ok {
                    Ok(truncate(v, c.len))
                } else {
                    Err(DbErr::DataMismatch)
                }
            })
            .collect()
    }

    /// The value as an index compares it: integers become their stored
    /// bytes (see the module docs), strings are cut to the prefix.
    fn order_value(&self, col: usize, prefix: u32, v: &Value) -> Value {
        let len = self.cols[col].len as usize;
        match v {
            Value::Int(x) => Value::Bytes(x.to_be_bytes()[8 - len..].to_vec()),
            Value::UInt(x) => {
                let mut b = x.to_be_bytes()[8 - len..].to_vec();
                b[0] ^= 0x80;
                Value::Bytes(b)
            }
            _ => truncate(v, prefix),
        }
    }

    fn index_key(&self, index: usize, row: &Row) -> Key {
        self.indexes[index]
            .cols
            .iter()
            .map(|(c, p)| self.order_value(*c, *p, &row[*c]))
            .collect()
    }

    /// Normalises a search key the way a key tuple does and maps it to
    /// index order. Key values are truncated to the column length but
    /// **not** to an index prefix length, so a search value longer than
    /// the prefix compares greater than every stored prefix it extends
    /// (1.0.6 behaviour, confirmed against the C library).
    fn search_key(&self, index: usize, key: &Key) -> Key {
        key.iter()
            .zip(&self.indexes[index].cols)
            .map(|(v, (c, _))| {
                self.order_value(*c, 0, &truncate(v, self.cols[*c].len))
            })
            .collect()
    }

    fn pk(&self, row: &Row) -> Key {
        self.index_key(0, row)
    }

    fn put(&mut self, row: Row) {
        let pk = self.pk(&row);
        self.put_at(pk, row);
    }

    fn put_at(&mut self, pk: Key, row: Row) {
        for i in 1..self.indexes.len() {
            let sk = self.index_key(i, &row);
            self.secondary[i - 1].insert((sk, pk.clone()));
        }
        let old = self.rows.insert(pk, row);
        assert!(old.is_none(), "model: put over an existing row");
    }

    fn remove(&mut self, pk: &Key) -> Row {
        let row =
            self.rows.remove(pk).expect("model: remove of a missing row");
        for i in 1..self.indexes.len() {
            let sk = self.index_key(i, &row);
            self.secondary[i - 1].remove(&(sk, pk.clone()));
        }
        row
    }

    /// `DB_DUPLICATE_KEY` if `row` conflicts with a row other than the one
    /// whose clustered key is `ignore`.
    fn check_unique(
        &self,
        row: &Row,
        ignore: Option<&Key>,
        bug: Bug,
    ) -> OpResult<()> {
        let pk = self.pk(row);
        if self.next_row_id.is_none()
            && Some(&pk) != ignore
            && self.rows.contains_key(&pk)
        {
            return Err(DbErr::DuplicateKey);
        }
        if bug == Bug::IgnoreUniqueSecondary {
            return Ok(());
        }
        for i in 1..self.indexes.len() {
            if !self.indexes[i].unique {
                continue;
            }
            let sk = self.index_key(i, row);
            if sk.contains(&Value::Null) {
                continue;
            }
            let lo = (sk.clone(), Vec::new());
            let conflict = self.secondary[i - 1]
                .range(lo..)
                .take_while(|(k, _)| *k == sk)
                .any(|(_, other)| Some(other) != ignore);
            if conflict {
                return Err(DbErr::DuplicateKey);
            }
        }
        Ok(())
    }

    fn index_no(&self, index: Option<&str>) -> OpResult<usize> {
        match index {
            None => Ok(0),
            Some(name) => self
                .indexes
                .iter()
                .position(|i| i.name.eq_ignore_ascii_case(name))
                .ok_or(DbErr::TableNotFound),
        }
    }

    /// Index entries in index order: (index key, row).
    fn entries(&self, index: usize) -> Vec<(Key, &Row)> {
        if index == 0 {
            self.rows.iter().map(|(k, r)| (k.clone(), r)).collect()
        } else {
            self.secondary[index - 1]
                .iter()
                .map(|(sk, pk)| (sk.clone(), &self.rows[pk]))
                .collect()
        }
    }
}

impl ModelEngine {
    /// The correct model.
    pub fn new() -> ModelEngine {
        ModelEngine::with_bug(Bug::None)
    }

    /// A model with a deliberate defect (for harness self-tests).
    pub fn with_bug(bug: Bug) -> ModelEngine {
        ModelEngine { tables: BTreeMap::new(), trx: None, bug }
    }

    /// Discards the open transaction's undo entries for `table` (DDL on
    /// it is not transactional in the model).
    fn forget_undo(&mut self, table: &str) {
        if let Some(trx) = self.trx.as_mut() {
            trx.undo.retain(|u| u.table != table);
            let n = trx.undo.len();
            for sp in &mut trx.savepoints {
                sp.1 = sp.1.min(n);
            }
        }
    }

    fn table(&mut self, name: &str) -> OpResult<&mut Table> {
        self.tables.get_mut(name).ok_or(DbErr::TableNotFound)
    }

    fn trx(&mut self) -> OpResult<&mut TrxState> {
        self.trx.as_mut().ok_or(DbErr::Error)
    }

    fn log(&mut self, undo: Undo) {
        self.trx.as_mut().expect("checked").undo.push(undo);
    }

    fn undo_to(&mut self, len: usize) {
        let trx = self.trx.as_mut().expect("checked");
        let undo: Vec<Undo> = trx.undo.drain(len..).rev().collect();
        for u in undo {
            let t = self.tables.get_mut(&u.table).expect("table exists");
            if let Some(pk) = &u.added {
                if self.bug == Bug::RollbackKeepsInserts && u.removed.is_none()
                {
                    continue;
                }
                t.remove(pk);
            }
            if let Some(row) = u.removed {
                t.put(row);
            }
        }
    }
}

impl Engine for ModelEngine {
    fn name(&self) -> String {
        match self.bug {
            Bug::None => "model".into(),
            bug => format!("model[{bug:?}]"),
        }
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        if self.tables.contains_key(schema.name()) {
            return Err(DbErr::TableIsBeingUsed);
        }
        let t = Table::new(schema)?;
        self.tables.insert(schema.name().to_owned(), t);
        Ok(())
    }

    fn begin(&mut self, _level: TrxLevel) -> OpResult<()> {
        if self.trx.is_some() {
            return Err(DbErr::Error);
        }
        self.trx = Some(TrxState::default());
        Ok(())
    }

    fn commit(&mut self) -> OpResult<()> {
        self.trx()?;
        self.trx = None;
        Ok(())
    }

    fn rollback(&mut self) -> OpResult<()> {
        self.trx()?;
        self.undo_to(0);
        self.trx = None;
        Ok(())
    }

    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        let trx = self.trx()?;
        let at = trx.undo.len();
        trx.savepoints.retain(|(n, _)| n != name);
        trx.savepoints.push((name.to_vec(), at));
        Ok(())
    }

    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        let trx = self.trx()?;
        let pos = trx
            .savepoints
            .iter()
            .position(|(n, _)| n == name)
            .ok_or(DbErr::NoSavepoint)?;
        let at = trx.savepoints[pos].1;
        trx.savepoints.truncate(pos + 1);
        self.undo_to(at);
        Ok(())
    }

    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        self.trx()?;
        let bug = self.bug;
        let t = self.table(table)?;
        let row = t.normalize(row)?;
        t.check_unique(&row, None, bug)?;
        let pk = match t.next_row_id.as_mut() {
            Some(id) => {
                *id += 1;
                vec![Value::UInt(*id)]
            }
            None => t.pk(&row),
        };
        t.put_at(pk.clone(), row);
        self.log(Undo {
            table: table.to_owned(),
            added: Some(pk),
            removed: None,
        });
        Ok(())
    }

    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        self.trx()?;
        let bug = self.bug;
        let t = self.table(table)?;
        if t.next_row_id.is_some() {
            return Err(DbErr::Unsupported);
        }
        let pk = t.search_key(0, pk);
        if pk.len() != t.indexes[0].cols.len() || !t.rows.contains_key(&pk) {
            return Err(DbErr::RecordNotFound);
        }
        let row = t.normalize(row)?;
        t.check_unique(&row, Some(&pk), bug)?;
        let old = t.remove(&pk);
        let new_pk = t.pk(&row);
        t.put(row);
        self.log(Undo {
            table: table.to_owned(),
            added: Some(new_pk),
            removed: Some(old),
        });
        Ok(())
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        self.trx()?;
        let t = self.table(table)?;
        if t.next_row_id.is_some() {
            return Err(DbErr::Unsupported);
        }
        let pk = t.search_key(0, pk);
        if pk.len() != t.indexes[0].cols.len() || !t.rows.contains_key(&pk) {
            return Err(DbErr::RecordNotFound);
        }
        let old = t.remove(&pk);
        self.log(Undo {
            table: table.to_owned(),
            added: None,
            removed: Some(old),
        });
        Ok(())
    }

    fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>> {
        self.trx()?;
        let t = self.table(table)?;
        let i = t.index_no(index)?;
        if i == 0 && t.next_row_id.is_some() {
            return Err(DbErr::Unsupported);
        }
        let key = t.search_key(i, key);
        Ok(t.entries(i)
            .into_iter()
            .filter(|(k, _)| cmp_prefix(k, &key).is_eq())
            .map(|(_, r)| r.clone())
            .collect())
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        self.trx()?;
        let bug = self.bug;
        let t = self.table(table)?;
        let i = t.index_no(spec.index.as_deref())?;
        let e = t.entries(i);
        let start = match &spec.start {
            None => match spec.direction {
                Direction::Forward => (!e.is_empty()).then_some(0),
                Direction::Backward => e.len().checked_sub(1),
            },
            Some((key, mode)) => {
                // `ib_cursor_moveto` compares every user-defined field of
                // the index; fields the caller did not set are SQL NULL,
                // which sorts before any value.
                let mut key = t.search_key(i, key);
                key.resize(t.indexes[i].cols.len(), Value::Null);
                let c = |k: &Key| cmp_prefix(k, &key);
                match mode {
                    SrchMode::Ge => e.iter().position(|(k, _)| c(k).is_ge()),
                    SrchMode::G => e.iter().position(|(k, _)| c(k).is_gt()),
                    SrchMode::Le => e.iter().rposition(|(k, _)| c(k).is_le()),
                    SrchMode::L => e.iter().rposition(|(k, _)| c(k).is_lt()),
                }
            }
        };
        let Some(start) = start else { return Ok(Vec::new()) };
        let limit = spec.limit.unwrap_or(usize::MAX);
        let mut rows: Vec<Row> = match spec.direction {
            Direction::Forward => e[start..]
                .iter()
                .take(limit)
                .map(|(_, r)| (*r).clone())
                .collect(),
            Direction::Backward => e[..=start]
                .iter()
                .rev()
                .take(limit)
                .map(|(_, r)| (*r).clone())
                .collect(),
        };
        if bug == Bug::ScanDropsLast && rows.len() > 1 {
            rows.pop();
        }
        Ok(rows)
    }

    fn drop_table(&mut self, table: &str) -> OpResult<()> {
        self.tables.remove(table).ok_or(DbErr::TableNotFound)?;
        self.forget_undo(table);
        Ok(())
    }

    fn truncate_table(&mut self, table: &str) -> OpResult<()> {
        let t = self.table(table)?;
        t.rows.clear();
        t.secondary.iter_mut().for_each(BTreeSet::clear);
        self.forget_undo(table);
        Ok(())
    }

    fn create_index(&mut self, table: &str, index: &IndexDef) -> OpResult<()> {
        let t = self.table(table)?;
        if index.clustered {
            return Err(DbErr::Unsupported);
        }
        if t.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(&index.name)) {
            return Err(DbErr::DuplicateKey);
        }
        let mut cols = Vec::new();
        for (name, prefix) in &index.cols {
            let c =
                t.col_names.iter().position(|n| n.eq_ignore_ascii_case(name));
            let c = c.ok_or(DbErr::NotFound)?;
            if *prefix > 0 && !t.cols[c].col_type.allows_prefix() {
                return Err(DbErr::SchemaError);
            }
            cols.push((c, *prefix));
        }
        t.indexes.push(IndexInfo {
            name: index.name.clone(),
            cols,
            unique: index.unique,
        });
        let i = t.indexes.len() - 1;
        let set: BTreeSet<(Key, Key)> = t
            .rows
            .iter()
            .map(|(pk, r)| (t.index_key(i, r), pk.clone()))
            .collect();
        if index.unique {
            let keys: Vec<&Key> = set
                .iter()
                .map(|(k, _)| k)
                .filter(|k| !k.contains(&Value::Null))
                .collect();
            if keys.windows(2).any(|w| w[0] == w[1]) {
                t.indexes.pop();
                return Err(DbErr::DuplicateKey);
            }
        }
        t.secondary.push(set);
        Ok(())
    }

    fn create_database(&mut self, _name: &str) -> OpResult<()> {
        Ok(())
    }

    fn drop_database(&mut self, name: &str) -> OpResult<()> {
        let prefix = format!("{name}/");
        let doomed: Vec<String> = self
            .tables
            .keys()
            .filter(|t| t.starts_with(&prefix))
            .cloned()
            .collect();
        for t in doomed {
            self.drop_table(&t)?;
        }
        Ok(())
    }

    fn list_tables(&mut self, db: &str) -> OpResult<Vec<String>> {
        let prefix = format!("{db}/");
        Ok(self
            .tables
            .keys()
            .filter(|t| t.starts_with(&prefix))
            .cloned()
            .collect())
    }

    fn check_invariants(&self) -> Result<(), String> {
        for (name, t) in &self.tables {
            for (pk, row) in &t.rows {
                if t.next_row_id.is_none() && &t.pk(row) != pk {
                    return Err(format!(
                        "{name}: row {row:?} stored under {pk:?}"
                    ));
                }
            }
            for i in 1..t.indexes.len() {
                let expect: BTreeSet<(Key, Key)> = t
                    .rows
                    .iter()
                    .map(|(pk, r)| (t.index_key(i, r), pk.clone()))
                    .collect();
                if expect != t.secondary[i - 1] {
                    return Err(format!(
                        "{name}: secondary index {} out of sync with rows",
                        t.indexes[i].name
                    ));
                }
            }
        }
        Ok(())
    }
}
