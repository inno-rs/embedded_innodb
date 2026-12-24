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
//!
//! The DDL and dictionary operations below the row operations
//! ([`Engine::define_table`], [`Engine::drop_table`],
//! [`Engine::truncate_table`], [`Engine::create_index`],
//! [`Engine::check_table_schema`], databases, [`Engine::list_tables`]) were
//! added for the ports of the 1.0.6 programs (`harness/tests/conformance`).
//! They have default implementations (mostly `DB_UNSUPPORTED`), so an
//! engine implements what it supports. Each runs in its own DDL
//! transaction, with no user transaction open.
//!
//! [`SharedEngine`] gives several connections to one database, for the
//! multithreaded programs.

use std::fmt;

pub use innodb::api::{
    ColAttr, ColType, DbErr, SrchMode, TableSchema, TblFmt, TrxLevel,
};
use innodb::lock::lock0lock::LockSys;

/// A position in the redo log, as `innodb::api` counts it.
pub type Lsn = u64;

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

/// A column of a [`SchemaSpec`] (`ib_table_schema_add_col` arguments).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColSpec {
    pub name: String,
    pub col_type: ColType,
    pub attr: ColAttr,
    pub len: u32,
}

impl ColSpec {
    pub fn new(
        name: &str,
        col_type: ColType,
        attr: ColAttr,
        len: u32,
    ) -> Self {
        ColSpec { name: name.to_owned(), col_type, attr, len }
    }
}

/// An index of a [`SchemaSpec`], or a secondary index for
/// [`Engine::create_index`]: columns with their prefix length (0 = whole
/// column).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDef {
    pub name: String,
    pub cols: Vec<(String, u32)>,
    pub clustered: bool,
    pub unique: bool,
}

impl IndexDef {
    /// A non-unique secondary index on whole columns.
    pub fn secondary(name: &str, cols: &[&str]) -> Self {
        IndexDef {
            name: name.to_owned(),
            cols: cols.iter().map(|c| ((*c).to_owned(), 0)).collect(),
            clustered: false,
            unique: false,
        }
    }

    /// The clustered (primary) index on whole columns.
    pub fn primary(cols: &[&str]) -> Self {
        IndexDef {
            clustered: true,
            unique: true,
            ..IndexDef::secondary("PRIMARY", cols)
        }
    }
}

/// A table definition as the sequence of `ib_table_schema_*` /
/// `ib_index_schema_*` calls a C client makes. Unlike a built
/// [`TableSchema`], it can describe invalid tables, so the schema-building
/// errors themselves can be compared ([`Engine::define_table`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaSpec {
    pub name: String,
    pub format: TblFmt,
    pub page_size: u32,
    pub cols: Vec<ColSpec>,
    pub indexes: Vec<IndexDef>,
}

impl SchemaSpec {
    /// A COMPACT table without columns.
    pub fn new(name: &str) -> Self {
        SchemaSpec {
            name: name.to_owned(),
            format: TblFmt::Compact,
            page_size: 0,
            cols: Vec::new(),
            indexes: Vec::new(),
        }
    }

    /// Adds a column.
    pub fn col(
        mut self,
        name: &str,
        col_type: ColType,
        attr: ColAttr,
        len: u32,
    ) -> Self {
        self.cols.push(ColSpec::new(name, col_type, attr, len));
        self
    }

    /// Adds an index.
    pub fn index(mut self, index: IndexDef) -> Self {
        self.indexes.push(index);
        self
    }

    /// Builds the [`TableSchema`] with `innodb::api`'s schema builder,
    /// which implements the 1.0.6 validation rules; the first failing
    /// call's code is the error. `format` overrides the spec's (for
    /// engines that only need the columns).
    pub fn build_as(
        &self,
        format: TblFmt,
        page_size: u32,
    ) -> OpResult<TableSchema> {
        let e = |e: innodb::api::Error| e.code();
        let mut s =
            TableSchema::new(&self.name, format, page_size).map_err(e)?;
        for c in &self.cols {
            s.add_col(&c.name, c.col_type, c.attr, 0, c.len).map_err(e)?;
        }
        for i in &self.indexes {
            let mut b = s.add_index(&i.name).map_err(e)?;
            for (c, p) in &i.cols {
                b.add_col(c, *p).map_err(e)?;
            }
            if i.clustered {
                b.set_clustered();
            }
            if i.unique {
                b.set_unique();
            }
        }
        Ok(s)
    }

    /// [`SchemaSpec::build_as`] with the spec's own format.
    pub fn build(&self) -> OpResult<TableSchema> {
        self.build_as(self.format, self.page_size)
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

    /// `ib_trx_begin_at_lsn`: [`Engine::begin`], but the transaction reads
    /// as of `lsn` and can't write.
    fn begin_at_lsn(&mut self, _lsn: Lsn) -> OpResult<()> {
        Err(DbErr::Unsupported)
    }

    /// `ib_trx_commit_with_lsn`: [`Engine::commit`], and the LSN of the
    /// commit, or `None` if the transaction wrote nothing.
    fn commit_with_lsn(&mut self) -> OpResult<Option<Lsn>> {
        Err(DbErr::Unsupported)
    }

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

    /// The whole schema-building sequence for `spec`
    /// (`ib_table_schema_create`, `_add_col`, `_add_index`,
    /// `ib_index_schema_add_col`, `_set_clustered`, `_set_unique`) and then
    /// [`Engine::create_table`]; the first failing call's code. The default
    /// builds the schema with `innodb::api`'s builder.
    fn define_table(&mut self, spec: &SchemaSpec) -> OpResult<()> {
        let schema = spec.build()?;
        self.create_table(&schema)
    }

    /// `ib_table_schema_create(name, format, page_size)` alone: the name
    /// and page-size checks (`ib_tablename`, `ib_compressed`). Creates
    /// nothing. The default uses `innodb::api`'s builder.
    fn check_table_schema(
        &mut self,
        name: &str,
        format: TblFmt,
        page_size: u32,
    ) -> OpResult<()> {
        TableSchema::new(name, format, page_size)
            .map(drop)
            .map_err(|e| e.code())
    }

    /// `ib_table_drop` (with `ib_schema_lock_exclusive`).
    /// `DB_TABLE_NOT_FOUND` for an unknown table.
    fn drop_table(&mut self, _table: &str) -> OpResult<()> {
        Err(DbErr::Unsupported)
    }

    /// `ib_table_truncate`: removes every row, keeps the table.
    fn truncate_table(&mut self, _table: &str) -> OpResult<()> {
        Err(DbErr::Unsupported)
    }

    /// `ib_index_schema_create` + `ib_index_schema_add_col` + `ib_index_create`
    /// on an existing (possibly populated) table. `DB_DUPLICATE_KEY` if a
    /// unique index would have duplicates.
    fn create_index(
        &mut self,
        _table: &str,
        _index: &IndexDef,
    ) -> OpResult<()> {
        Err(DbErr::Unsupported)
    }

    /// `ib_database_create`; `DB_ERROR` if it returns `IB_FALSE`.
    fn create_database(&mut self, _name: &str) -> OpResult<()> {
        Err(DbErr::Unsupported)
    }

    /// `ib_database_drop`: drops the database and all its tables.
    fn drop_database(&mut self, _name: &str) -> OpResult<()> {
        Err(DbErr::Unsupported)
    }

    /// `ib_schema_tables_iterate`: the tables of database `db`
    /// (`"db/table"`), in dictionary (name) order.
    fn list_tables(&mut self, _db: &str) -> OpResult<Vec<String>> {
        Err(DbErr::Unsupported)
    }
}

/// Several connections to one database, for the multithreaded programs.
/// Each worker thread opens its own connection with [`SharedEngine::connect`]
/// and uses it as an [`Engine`] (its own transaction); tables created on one
/// connection are visible to all.
pub trait SharedEngine: Sync {
    /// Short name for reports.
    fn name(&self) -> String;

    /// A new connection, used by one thread.
    fn connect(&self) -> Box<dyn Engine + '_>;

    /// The lock system, if the engine can say who waits for a lock.
    fn lock_sys(&self) -> Option<&LockSys> {
        None
    }

    /// `ib_history_set_retention(IB_HISTORY_KEEP_ALL)`.
    fn keep_history(&self) -> OpResult<()> {
        Err(DbErr::Unsupported)
    }

    /// `ib_history_trim`.
    fn trim_history(&self, _lsn: Lsn) -> OpResult<()> {
        Err(DbErr::Unsupported)
    }

    /// Checks the pages of every index of `table`, if the engine can.
    fn validate(&self, _table: &str) -> Result<(), String> {
        Ok(())
    }
}

/// The [`SchemaSpec`] a built schema came from.
pub fn spec_of(schema: &TableSchema) -> SchemaSpec {
    SchemaSpec {
        name: schema.name().to_owned(),
        format: schema.format(),
        page_size: schema.page_size(),
        cols: schema
            .columns()
            .iter()
            .map(|c| ColSpec::new(&c.name, c.col_type, c.attr, c.len))
            .collect(),
        indexes: schema
            .indexes()
            .iter()
            .map(|i| IndexDef {
                name: i.name().to_owned(),
                cols: i
                    .columns()
                    .iter()
                    .map(|c| (c.name.clone(), c.prefix_len))
                    .collect(),
                clustered: i.is_clustered(),
                unique: i.is_unique(),
            })
            .collect(),
    }
}
