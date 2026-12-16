//! The [`Engine`] trait: the operations a differential test drives, at the
//! level of one statement each, with results and `ib_err_t` codes that can
//! be compared across implementations.
//!
//! # Contract
//!
//! Every implementation must give these semantics (the reference is
//! Embedded InnoDB 1.0.6; [`crate::model::ModelEngine`] is the executable
//! form of this contract):
//!
//! * One connection, at most one open transaction. Row operations need an
//!   open transaction; without one they fail with `DB_ERROR` (the C API
//!   asserts instead, so the runner never does this).
//! * Tables are named `"db/table"`. Schemas used by the harness always
//!   declare a clustered index whose columns are `NOT NULL`.
//! * A [`Row`] lists values in table column order. A [`Key`] lists values
//!   for the leading user-defined columns of one index (a prefix of them is
//!   allowed). Index columns with a prefix length store and compare the
//!   prefix; a search value longer than the prefix is not cut to it, so it
//!   only matches rows whose prefix equals the whole value.
//! * `insert`: `DB_DATA_MISMATCH` if a `NOT NULL` column is NULL;
//!   `DB_DUPLICATE_KEY` if the clustered key or a unique secondary key
//!   already exists (a NULL in a unique secondary key never conflicts);
//!   `DB_TABLE_NOT_FOUND` for an unknown table. Values longer than a
//!   VARCHAR column are truncated to its length (`ib_col_set_value`).
//! * `update(pk, row)`: positions on the row whose full clustered key is
//!   `pk` (`DB_RECORD_NOT_FOUND` if none), then replaces it with `row`
//!   (which may change the key), with the same checks as `insert`. A
//!   failing statement changes nothing.
//! * `delete(pk)`: `DB_RECORD_NOT_FOUND` if there is no such row.
//! * `get(index, key)`: every row whose index key starts with `key`, in
//!   index order, as full rows (secondary indexes read with cluster
//!   access). `DB_TABLE_NOT_FOUND` for an unknown index name.
//! * `scan`: see [`ScanSpec`]. Reads never fail because nothing matched:
//!   `DB_RECORD_NOT_FOUND` / `DB_END_OF_INDEX` from positioning are
//!   normalised to an empty result.
//! * `commit` / `rollback` end the transaction. `savepoint` replaces a
//!   savepoint of the same name; `rollback_to_savepoint` undoes the changes
//!   made after it, keeps it, discards later savepoints, and fails with
//!   `DB_NO_SAVEPOINT` for an unknown name.

use std::fmt;

pub use innodb::api::{DbErr, SrchMode, TableSchema, TrxLevel};

/// A column value as the harness sees it. Within one column every non-NULL
/// value has the same variant, so the derived order (NULL first, then by
/// value) is InnoDB's order for the value domains the generator uses.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Value {
    /// SQL NULL.
    Null,
    /// Signed INT of any width.
    Int(i64),
    /// `IB_COL_UNSIGNED` INT of any width.
    UInt(u64),
    /// VARCHAR / CHAR / BINARY / BLOB bytes.
    Bytes(Vec<u8>),
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Int(v) => write!(f, "{v}"),
            Value::UInt(v) => write!(f, "{v}u"),
            Value::Bytes(b) => write!(f, "{:?}", String::from_utf8_lossy(b)),
        }
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::Bytes(s.as_bytes().to_vec())
    }
}

/// Values in table column order.
pub type Row = Vec<Value>;

/// Values of the leading user-defined columns of an index.
pub type Key = Vec<Value>;

/// Result of one operation.
pub type OpResult<T> = Result<T, DbErr>;

/// Iteration direction of a scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// `ib_cursor_next`.
    Forward,
    /// `ib_cursor_prev`.
    Backward,
}

/// A range scan through a cursor.
///
/// Positioning: without `start`, `ib_cursor_first` (forward) or
/// `ib_cursor_last` (backward). With `start = (key, mode)`,
/// `ib_cursor_moveto(key, mode)`: `G`/`GE` land on the first entry whose
/// key is greater than / at least `key`, `L`/`LE` on the last entry whose
/// key is less than / at most `key`. The comparison covers every
/// user-defined column of the index: columns missing from a partial `key`
/// are SQL NULL in the search tuple, and NULL sorts before every value.
/// So with a partial key, `GE`/`G` both land on the first entry with that
/// prefix and `L`/`LE` both land before it (1.0.6 behaviour, confirmed
/// against the C library). Then rows are read and
/// the cursor moves in `direction` until the end of the index or `limit`
/// rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanSpec {
    /// Secondary index name, `None` for the clustered index.
    pub index: Option<String>,
    /// Start position; `None` starts at an end of the index.
    pub start: Option<(Key, SrchMode)>,
    /// Direction to move after positioning.
    pub direction: Direction,
    /// Maximum number of rows, `None` for all.
    pub limit: Option<usize>,
}

impl ScanSpec {
    /// The whole index in order.
    pub fn full(index: Option<&str>) -> ScanSpec {
        ScanSpec {
            index: index.map(str::to_owned),
            start: None,
            direction: Direction::Forward,
            limit: None,
        }
    }
}

/// An engine under differential test. See the module docs for the
/// contract every implementation follows.
pub trait Engine {
    /// Short name for reports.
    fn name(&self) -> String;

    /// Creates a table in its own DDL transaction
    /// (`ib_schema_lock_exclusive` + `ib_table_create`).
    /// `DB_TABLE_IS_BEING_USED` if it exists.
    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()>;

    /// `ib_trx_begin`.
    fn begin(&mut self, level: TrxLevel) -> OpResult<()>;

    /// `ib_trx_commit`.
    fn commit(&mut self) -> OpResult<()>;

    /// `ib_trx_rollback`.
    fn rollback(&mut self) -> OpResult<()>;

    /// `ib_savepoint_take`.
    fn savepoint(&mut self, name: &[u8]) -> OpResult<()>;

    /// `ib_savepoint_rollback`.
    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()>;

    /// `ib_cursor_insert_row`.
    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()>;

    /// `ib_cursor_moveto` (exact clustered key) + `ib_cursor_update_row`.
    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()>;

    /// `ib_cursor_moveto` (exact clustered key) + `ib_cursor_delete_row`.
    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()>;

    /// Point read: rows whose `index` key starts with `key`.
    fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>>;

    /// Range scan, see [`ScanSpec`].
    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>>;

    /// Internal consistency check run by the runner after every step (the
    /// model checks that its secondary indexes match its rows). Engines
    /// without a cheap check keep the default.
    fn check_invariants(&self) -> Result<(), String> {
        Ok(())
    }
}
