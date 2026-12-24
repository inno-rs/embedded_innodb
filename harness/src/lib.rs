//! Differential testing harness for the Embedded InnoDB port.
//!
//! The same operation sequence is applied to two implementations of the
//! [`Engine`] trait and every result (rows and `ib_err_t` codes) is
//! compared. Implementations:
//!
//! * [`ModelEngine`] — an in-memory reference model (the oracle that is
//!   always available);
//! * [`InnodbEngine`] — this crate's `innodb::api`;
//! * `COracleEngine` (feature `c-oracle`) — the original Embedded InnoDB
//!   1.0.6 C library, built from the `oracle/` submodule.
//!
//! [`opgen`] generates random schemas and operation sequences with proptest,
//! [`run_case`] runs one case on two engines, and proptest shrinks a
//! failing case to a minimal sequence; the failure message is the
//! [`runner::Divergence`] report. [`scenarios`] holds hand-written flows
//! ported from the 1.0.6 test programs; `tests/conformance` ports the rest,
//! using the DDL operations of [`Engine`] and, for the multithreaded
//! programs, [`SharedEngine`] (one connection per worker thread).
//!
//! [`isolation`] checks what concurrent transactions read.
//!
//! [`scenario`] is a small language for tests that read like a story.
//!
//! [`dump`] compares whole databases by contents, whatever their pages look
//! like, and [`formats`] runs a test once per key or page format.
//!
//! See the book chapter "Differential testing" and
//! `docs/compat/CONFORMANCE.md` for how to run it.

#[cfg(feature = "c-oracle")]
pub mod c_oracle;
pub mod dump;
pub mod engine;
pub mod formats;
pub mod innodb_engine;
pub mod isolation;
pub mod model;
pub mod opgen;
pub mod runner;
pub mod scenario;
pub mod scenarios;

#[cfg(feature = "c-oracle")]
pub use c_oracle::{COracleEngine, COracleShared};
pub use dump::Dump;
pub use engine::{
    ColAttr, ColSpec, ColType, DbErr, Direction, Engine, IndexDef, Key,
    OpResult, Row, ScanSpec, SchemaSpec, SharedEngine, SrchMode, TableSchema,
    TblFmt, TrxLevel, Value,
};
pub use innodb_engine::{InnodbEngine, InnodbShared};
pub use model::{Bug, ModelEngine, ModelShared};
pub use runner::{Divergence, run_case};

/// Decides whether a row's index key starts with a search key. Key values
/// are truncated to the column length (as a key tuple does); row values to
/// the index prefix length (as the index stores them). Used by adapters to implement `get` as
/// `moveto(GE)` + read while matching.
pub struct KeyMatcher {
    cols: Vec<(usize, u32)>,
    key: Key,
}

fn truncate(v: &Value, len: u32) -> Value {
    match v {
        Value::Bytes(b) if len > 0 && b.len() > len as usize => {
            Value::Bytes(b[..len as usize].to_vec())
        }
        _ => v.clone(),
    }
}

impl KeyMatcher {
    /// `DB_TABLE_NOT_FOUND` for an unknown index.
    pub fn new(
        schema: &TableSchema,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<KeyMatcher> {
        let idx = match index {
            None => schema.clustered_index().ok_or(DbErr::Unsupported)?,
            Some(i) => schema
                .indexes()
                .iter()
                .find(|x| x.name().eq_ignore_ascii_case(i))
                .ok_or(DbErr::TableNotFound)?,
        };
        let cols: Vec<(usize, u32)> = idx
            .columns()
            .iter()
            .map(|c| {
                (schema.column_index(&c.name).expect("column"), c.prefix_len)
            })
            .collect();
        let key = key
            .iter()
            .zip(&cols)
            .map(|(v, (c, _))| truncate(v, schema.columns()[*c].len))
            .collect();
        Ok(KeyMatcher { cols, key })
    }

    /// True if `row`'s index key starts with the search key.
    pub fn matches(&self, row: &Row) -> bool {
        self.key
            .iter()
            .zip(&self.cols)
            .all(|(k, (c, p))| truncate(&row[*c], *p) == *k)
    }
}
