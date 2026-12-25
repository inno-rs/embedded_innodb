//! Errors of the dictionary layer.
//!
//! [`DictErr`] carries the 1.0.6 `enum db_err` codes the dictionary
//! functions return (`dict0dict.c`, `dict0load.c`, `dict0crea.c`,
//! `ddl0ddl.c`). [`DictErr::ib_err_code`] gives the exact `ib_err_t`
//! value, so the API layer can map a dictionary error one-to-one.
//!
//! INTEGRATION(api): `innodb::api` maps `DictErr` to its own `DbErr` with
//! `ib_err_code`; the two enums are kept apart so that the dictionary does
//! not depend on the API layer.

use std::fmt;

use crate::innodb::innodb0types::DbErr;
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};

/// A dictionary error: a non-success `db_err` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DictErr {
    /// `DB_ERROR`
    Error,
    /// `DB_ERROR`: a page couldn't be read, or something else went wrong
    /// below the dictionary that says nothing about a definition. It may
    /// pass. 1.0.6 ends the process after a failed read.
    IoError,
    /// `DB_OUT_OF_MEMORY`: the buffer pool has no free frame.
    OutOfMemory,
    /// `DB_OUT_OF_FILE_SPACE`
    OutOfFileSpace,
    /// `DB_DUPLICATE_KEY`
    DuplicateKey,
    /// `DB_TABLE_NOT_FOUND`
    TableNotFound,
    /// `DB_MUST_GET_MORE_FILE_SPACE`
    MustGetMoreFileSpace,
    /// `DB_TABLE_IS_BEING_USED`
    TableIsBeingUsed,
    /// `DB_TOO_BIG_RECORD`
    TooBigRecord,
    /// `DB_CANNOT_ADD_CONSTRAINT`
    CannotAddConstraint,
    /// `DB_CORRUPTION`
    Corruption,
    /// `DB_CORRUPTION`: a whole page of SYS_FOREIGN or SYS_FOREIGN_COLS is
    /// damaged, so nobody knows which constraints there are. 1.0.6 ends the
    /// process then, unless `force_recovery` is set.
    DamagedPage,
    /// `DB_COL_APPEARS_TWICE_IN_INDEX`
    ColAppearsTwiceInIndex,
    /// `DB_CANNOT_DROP_CONSTRAINT`
    CannotDropConstraint,
    /// `DB_TABLESPACE_DELETED`
    TablespaceDeleted,
    /// `DB_UNSUPPORTED`
    Unsupported,
    /// `DB_SCHEMA_ERROR`
    SchemaError,
    /// `DB_SCHEMA_NOT_LOCKED`
    SchemaNotLocked,
    /// `DB_INVALID_INPUT`
    InvalidInput,
    /// `DB_RECORD_NOT_FOUND`
    RecordNotFound,
}

impl DictErr {
    /// The `ib_err_t` value of this code in 1.0.6 (`include/db0err.h`).
    pub const fn ib_err_code(self) -> i32 {
        match self {
            DictErr::Error | DictErr::IoError => 11,
            DictErr::OutOfMemory => 13,
            DictErr::OutOfFileSpace => 14,
            DictErr::DuplicateKey => 18,
            DictErr::TableNotFound => 31,
            DictErr::MustGetMoreFileSpace => 32,
            DictErr::TableIsBeingUsed => 33,
            DictErr::TooBigRecord => 34,
            DictErr::CannotAddConstraint => 38,
            DictErr::Corruption | DictErr::DamagedPage => 39,
            DictErr::ColAppearsTwiceInIndex => 40,
            DictErr::CannotDropConstraint => 41,
            DictErr::TablespaceDeleted => 44,
            DictErr::Unsupported => 48,
            DictErr::RecordNotFound => 1500,
            DictErr::SchemaError => 2000,
            DictErr::SchemaNotLocked => 2002,
            DictErr::InvalidInput => 2005,
        }
    }

    /// Whether the error of a load says that a definition is damaged, or that
    /// something it needs isn't there. Only then may the loader go on without
    /// it. After any other error it may still exist, and nobody may take a
    /// table for dropped, or for one without constraints.
    pub(crate) fn is_damage(self) -> bool {
        #[cfg(test)]
        if is_planted(Plant::EveryErrorIsDamage) {
            return true;
        }
        matches!(
            self,
            DictErr::Error
                | DictErr::Corruption
                | DictErr::TableNotFound
                | DictErr::TablespaceDeleted
                | DictErr::DuplicateKey
                | DictErr::CannotAddConstraint
                | DictErr::TooBigRecord
                | DictErr::Unsupported
        )
    }
}

impl fmt::Display for DictErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?} ({})", self.ib_err_code())
    }
}

impl std::error::Error for DictErr {}

impl From<DbErr> for DictErr {
    /// Errors of the page, file-space and record layers.
    fn from(e: DbErr) -> Self {
        match e {
            DbErr::OutOfFileSpace => DictErr::OutOfFileSpace,
            DbErr::Corruption => DictErr::Corruption,
            DbErr::TooBigRecord => DictErr::TooBigRecord,
            DbErr::TablespaceDeleted => DictErr::TablespaceDeleted,
            DbErr::OutOfMemory => DictErr::OutOfMemory,
            _ => DictErr::IoError,
        }
    }
}

/// Result of a dictionary operation.
pub type DictResult<T> = Result<T, DictErr>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_match_db0err() {
        assert_eq!(DictErr::TableNotFound.ib_err_code(), 31);
        assert_eq!(DictErr::SchemaNotLocked.ib_err_code(), 2002);
        assert_eq!(DictErr::from(DbErr::Corruption), DictErr::Corruption);
        assert_eq!(DictErr::from(DbErr::IoError).ib_err_code(), 11);
        assert_eq!(DictErr::from(DbErr::OutOfMemory).ib_err_code(), 13);
        assert!(!DictErr::from(DbErr::Interrupted).is_damage());
    }
}
