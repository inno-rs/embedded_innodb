//! Records what concurrent transactions read and write, and checks
//! afterwards whether their isolation levels allow it.
//!
//! [`Recorder`] is a connection that notes every statement in a
//! [`History`], and [`check`] judges the history without the engine. All
//! statements work on one table ([`create_table`]). Every write stores a
//! value that nobody else writes, so a read says which write it saw.
//!
//! What is checked at which level, and why the engine promises it, is in
//! the table of the section "Isolation checks" of the book page "Testing".

mod check;
mod order;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

pub use self::check::{Anomaly, Stats, Violation, check};
use crate::engine::{
    ColAttr, ColType, DbErr, Direction, Engine, IndexDef, OpResult, Row,
    ScanSpec, SchemaSpec, SrchMode, TrxLevel, Value,
};

/// The table of all statements.
pub const TABLE: &str = "test/history";

/// What a key holds: a value, or `None` if there is no such row.
pub type State = Option<u64>;

/// Stands for a row whose columns were not written together.
const MIXED_ROW: u64 = u64::MAX;

/// One statement. `start` and `end` are readings of a clock that all
/// connections share and that never shows the same time twice. If one
/// statement ends before another starts, it really came first. Otherwise
/// nothing is known about their order.
#[derive(Clone, Debug)]
pub struct Op {
    pub start: u64,
    pub end: u64,
    pub what: What,
}

#[derive(Clone, Debug)]
pub enum What {
    /// A plain read of all rows with keys in `keys`.
    Read {
        /// Through the secondary index.
        by_index: bool,
        /// First and last key.
        keys: (i64, i64),
        rows: OpResult<Vec<(i64, u64)>>,
    },
    /// An insert, or an update or a delete of an existing row.
    Write {
        insert: bool,
        key: i64,
        new: State,
        result: OpResult<()>,
    },
    Savepoint(u8),
    RollbackTo(u8),
    Commit,
    Rollback,
}

/// A transaction. Its last operation is a commit or a rollback.
#[derive(Clone, Debug)]
pub struct Trx {
    pub level: TrxLevel,
    pub ops: Vec<Op>,
}

/// All transactions that ran on the table from one quiet moment to
/// another.
#[derive(Clone, Debug, Default)]
pub struct History {
    /// The rows before the first transaction.
    pub initial: BTreeMap<i64, u64>,
    pub trxs: Vec<Trx>,
}

impl fmt::Display for What {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let outcome = |r: &OpResult<()>| match r {
            Ok(()) => String::new(),
            Err(e) => format!(": {}", e.name()),
        };
        match self {
            What::Read { by_index, keys: (from, to), rows } => {
                match (from, to) {
                    _ if *by_index => write!(f, "scan by index")?,
                    (a, b) if a == b => write!(f, "get {a}")?,
                    (a, &i64::MAX) => write!(f, "scan {a}..")?,
                    (a, b) => write!(f, "scan {a}..={b}")?,
                }
                match rows {
                    Ok(rows) if rows.is_empty() => write!(f, ": nothing"),
                    Ok(rows) => {
                        write!(f, ":")?;
                        for (key, value) in rows {
                            write!(f, " {key}={}", show(Some(*value)))?;
                        }
                        Ok(())
                    }
                    Err(e) => write!(f, ": {}", e.name()),
                }
            }
            What::Write { insert, key, new, result } => {
                match (insert, new) {
                    (true, _) => write!(f, "insert {key}={}", show(*new))?,
                    (_, Some(_)) => write!(f, "update {key}={}", show(*new))?,
                    (_, None) => write!(f, "delete {key}")?,
                }
                f.write_str(&outcome(result))
            }
            What::Savepoint(n) => write!(f, "savepoint {n}"),
            What::RollbackTo(n) => write!(f, "rollback to savepoint {n}"),
            What::Commit => write!(f, "commit"),
            What::Rollback => write!(f, "rollback"),
        }
    }
}

fn show(state: State) -> String {
    match state {
        None => "no row".into(),
        Some(MIXED_ROW) => "a mix of several rows".into(),
        Some(v) => format!("v{v}"),
    }
}

/// Creates [`TABLE`].
pub fn create_table(engine: &mut dyn Engine) -> OpResult<()> {
    let spec = SchemaSpec::new(TABLE)
        .col("id", ColType::Int, ColAttr::NOT_NULL, 8)
        .col("team", ColType::Int, ColAttr::NONE, 8)
        .col("value", ColType::Int, ColAttr::NONE, 8)
        .col("text", ColType::Blob, ColAttr::NONE, 0)
        .index(IndexDef::primary(&["id"]))
        .index(IndexDef::secondary("by_team", &["team"]));
    engine.define_table(&spec)
}

/// The whole row follows from the key and the value, so that a mix of two
/// rows is noticed. The text has different lengths, and some are stored
/// outside of the page.
fn row(key: i64, value: u64) -> Row {
    let len = if value % 16 == 0 { 9000 } else { value * 37 % 300 };
    vec![
        Value::Int(key),
        Value::Int((value % 5) as i64),
        Value::Int(value as i64),
        Value::Bytes(vec![b'a' + (value % 26) as u8; len as usize]),
    ]
}

/// The part of a long column that is in the record itself
/// (`DICT_MAX_INDEX_COL_LEN`).
const LOCAL_PART: usize = 768;

/// The key and the value of a row that a transaction of `level` read.
fn key_and_value(r: &Row, level: TrxLevel) -> (i64, u64) {
    let (Value::Int(key), Value::Int(value)) = (&r[0], &r[2]) else {
        panic!("not a row of {TABLE}: {r:?}");
    };
    let value = *value as u64;
    let mut written = row(*key, value);
    // As in 1.0.6, the rest of a long column is written after the record,
    // and until then a dirty read gets only the beginning.
    if level == TrxLevel::ReadUncommitted
        && let (Value::Bytes(read), Value::Bytes(all)) =
            (&r[3], &mut written[3])
        && read.len() == LOCAL_PART
    {
        all.truncate(LOCAL_PART);
    }
    (*key, if *r == written { value } else { MIXED_ROW })
}

/// A connection that records its statements.
pub struct Recorder<'a> {
    engine: Box<dyn Engine + 'a>,
    clock: &'a AtomicU64,
    trxs: Vec<Trx>,
}

impl<'a> Recorder<'a> {
    /// All recorders of a history have the same `clock`.
    pub fn new(engine: Box<dyn Engine + 'a>, clock: &'a AtomicU64) -> Self {
        Recorder { engine, clock, trxs: Vec::new() }
    }

    /// The recorded transactions.
    pub fn into_trxs(self) -> Vec<Trx> {
        self.trxs
    }

    /// Runs a statement and notes the time before and after it.
    fn record<T>(
        &mut self,
        run: impl FnOnce(&mut dyn Engine) -> OpResult<T>,
        what: impl FnOnce(OpResult<T>) -> What,
    ) -> &What {
        let start = self.clock.fetch_add(1, Ordering::SeqCst);
        let result = run(self.engine.as_mut());
        let end = self.clock.fetch_add(1, Ordering::SeqCst);
        let ops = &mut self.trxs.last_mut().expect("a transaction").ops;
        ops.push(Op { start, end, what: what(result) });
        &ops.last().expect("pushed above").what
    }

    fn control(
        &mut self,
        what: What,
        run: impl FnOnce(&mut dyn Engine) -> OpResult<()>,
    ) {
        self.record(run, |r| {
            r.unwrap_or_else(|e| panic!("{what}: {}", e.name()));
            what
        });
    }

    pub fn begin(&mut self, level: TrxLevel) {
        self.engine.begin(level).expect("begin");
        self.trxs.push(Trx { level, ops: Vec::new() });
    }

    pub fn commit(&mut self) {
        self.control(What::Commit, |e| e.commit());
    }

    pub fn rollback(&mut self) {
        self.control(What::Rollback, |e| e.rollback());
    }

    pub fn savepoint(&mut self, name: u8) {
        self.control(What::Savepoint(name), |e| e.savepoint(&[name]));
    }

    pub fn rollback_to(&mut self, name: u8) {
        self.control(What::RollbackTo(name), |e| {
            e.rollback_to_savepoint(&[name])
        });
    }

    /// Inserts a row. Like every write and read, it returns the error if
    /// there was one.
    pub fn insert(&mut self, key: i64, value: u64) -> OpResult<()> {
        self.write(true, key, Some(value), |e| {
            e.insert(TABLE, &row(key, value))
        })
    }

    pub fn update(&mut self, key: i64, value: u64) -> OpResult<()> {
        self.write(false, key, Some(value), |e| {
            e.update(TABLE, &vec![Value::Int(key)], &row(key, value))
        })
    }

    pub fn delete(&mut self, key: i64) -> OpResult<()> {
        self.write(false, key, None, |e| {
            e.delete(TABLE, &vec![Value::Int(key)])
        })
    }

    fn write(
        &mut self,
        insert: bool,
        key: i64,
        new: State,
        run: impl FnOnce(&mut dyn Engine) -> OpResult<()>,
    ) -> OpResult<()> {
        match self.record(run, |result| What::Write {
            insert,
            key,
            new,
            result,
        }) {
            What::Write { result, .. } => *result,
            _ => unreachable!(),
        }
    }

    /// Reads one row.
    pub fn get(&mut self, key: i64) -> OpResult<()> {
        self.read(false, (key, key), None, |e| {
            e.get(TABLE, None, &vec![Value::Int(key)])
        })
    }

    /// Reads up to `limit` rows from key `from` on.
    pub fn scan(&mut self, from: i64, limit: usize) -> OpResult<()> {
        let spec = ScanSpec {
            start: Some((vec![Value::Int(from)], SrchMode::Ge)),
            limit: Some(limit),
            ..ScanSpec::full(None)
        };
        self.read(false, (from, i64::MAX), Some(limit), |e| {
            e.scan(TABLE, &spec)
        })
    }

    /// Reads all rows through the secondary index.
    pub fn scan_by_index(&mut self, direction: Direction) -> OpResult<()> {
        let spec = ScanSpec { direction, ..ScanSpec::full(Some("by_team")) };
        self.read(true, (i64::MIN, i64::MAX), None, |e| e.scan(TABLE, &spec))
    }

    fn read(
        &mut self,
        by_index: bool,
        mut keys: (i64, i64),
        limit: Option<usize>,
        run: impl FnOnce(&mut dyn Engine) -> OpResult<Vec<Row>>,
    ) -> OpResult<()> {
        let level = self.trxs.last().expect("a transaction").level;
        match self.record(run, |rows| {
            let rows: OpResult<Vec<_>> = rows.map(|rows| {
                rows.iter().map(|r| key_and_value(r, level)).collect()
            });
            if let (Ok(rows), Some(limit)) = (&rows, limit)
                && rows.len() == limit
                && let Some((key, _)) = rows.last()
            {
                // Nothing is known about the keys after the last one.
                keys.1 = *key;
            }
            What::Read { by_index, keys, rows }
        }) {
            What::Read { rows, .. } => rows.as_ref().map(drop).map_err(|e| *e),
            _ => unreachable!(),
        }
    }
}

/// Whether the error has rolled the whole transaction back.
fn ends_trx(e: DbErr) -> bool {
    matches!(e, DbErr::Deadlock | DbErr::LockWaitTimeout)
}
