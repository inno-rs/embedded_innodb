//! Error codes of the public API: `ib_err_t` (`enum db_err` in
//! `include/db0err.h` of Embedded InnoDB 1.0.6).
//!
//! [`DbErr`] reproduces every one of the 45 codes with its exact numeric
//! value, because the values are part of the C ABI. [`Error`] is the Rust
//! error type: a non-success [`DbErr`] plus optional context for logs. The
//! context never changes the code, so `Err(e)` maps to `e.code() as i32`
//! at the C boundary and `Ok(_)` maps to `DB_SUCCESS`.

use std::fmt;

use crate::{buf::pool::ResizeError, innodb::innodb0types::UNIV_PAGE_SIZE};

/// `ib_err_t`: every code of `enum db_err` with its 1.0.6 value.
///
/// `DbErr::Success` exists so that the full C enum can be represented
/// (for example when decoding an `i32` from the C oracle). Rust API
/// functions never return `Err` with `Success`; they return `Ok`.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DbErr {
    /// `DB_SUCCESS`
    Success = 10,
    /// `DB_ERROR`: generic error.
    Error = 11,
    /// `DB_INTERRUPTED`
    Interrupted = 12,
    /// `DB_OUT_OF_MEMORY`
    OutOfMemory = 13,
    /// `DB_OUT_OF_FILE_SPACE`
    OutOfFileSpace = 14,
    /// `DB_LOCK_WAIT`
    LockWait = 15,
    /// `DB_DEADLOCK`
    Deadlock = 16,
    /// `DB_ROLLBACK`
    Rollback = 17,
    /// `DB_DUPLICATE_KEY`
    DuplicateKey = 18,
    /// `DB_QUE_THR_SUSPENDED`
    QueThrSuspended = 19,
    /// `DB_MISSING_HISTORY`
    MissingHistory = 20,
    /// `DB_CLUSTER_NOT_FOUND`
    ClusterNotFound = 30,
    /// `DB_TABLE_NOT_FOUND`
    TableNotFound = 31,
    /// `DB_MUST_GET_MORE_FILE_SPACE`
    MustGetMoreFileSpace = 32,
    /// `DB_TABLE_IS_BEING_USED`
    TableIsBeingUsed = 33,
    /// `DB_TOO_BIG_RECORD`
    TooBigRecord = 34,
    /// `DB_LOCK_WAIT_TIMEOUT`
    LockWaitTimeout = 35,
    /// `DB_NO_REFERENCED_ROW`
    NoReferencedRow = 36,
    /// `DB_ROW_IS_REFERENCED`
    RowIsReferenced = 37,
    /// `DB_CANNOT_ADD_CONSTRAINT`
    CannotAddConstraint = 38,
    /// `DB_CORRUPTION`
    Corruption = 39,
    /// `DB_COL_APPEARS_TWICE_IN_INDEX`
    ColAppearsTwiceInIndex = 40,
    /// `DB_CANNOT_DROP_CONSTRAINT`
    CannotDropConstraint = 41,
    /// `DB_NO_SAVEPOINT`
    NoSavepoint = 42,
    /// `DB_TABLESPACE_ALREADY_EXISTS`
    TablespaceAlreadyExists = 43,
    /// `DB_TABLESPACE_DELETED`
    TablespaceDeleted = 44,
    /// `DB_LOCK_TABLE_FULL`
    LockTableFull = 45,
    /// `DB_FOREIGN_DUPLICATE_KEY`
    ForeignDuplicateKey = 46,
    /// `DB_TOO_MANY_CONCURRENT_TRXS`
    TooManyConcurrentTrxs = 47,
    /// `DB_UNSUPPORTED`
    Unsupported = 48,
    /// `DB_PRIMARY_KEY_IS_NULL`
    PrimaryKeyIsNull = 49,
    /// `DB_FATAL`
    Fatal = 50,
    /// `DB_FAIL`
    Fail = 1000,
    /// `DB_OVERFLOW`
    Overflow = 1001,
    /// `DB_UNDERFLOW`
    Underflow = 1002,
    /// `DB_STRONG_FAIL`
    StrongFail = 1003,
    /// `DB_ZIP_OVERFLOW`
    ZipOverflow = 1004,
    /// `DB_RECORD_NOT_FOUND`
    RecordNotFound = 1500,
    /// `DB_END_OF_INDEX`
    EndOfIndex = 1501,
    /// `DB_SCHEMA_ERROR`
    SchemaError = 2000,
    /// `DB_DATA_MISMATCH`
    DataMismatch = 2001,
    /// `DB_SCHEMA_NOT_LOCKED`
    SchemaNotLocked = 2002,
    /// `DB_NOT_FOUND`
    NotFound = 2003,
    /// `DB_READONLY`
    Readonly = 2004,
    /// `DB_INVALID_INPUT`
    InvalidInput = 2005,
}

impl DbErr {
    /// Every code, in declaration (and numeric) order.
    pub const ALL: [DbErr; 45] = [
        DbErr::Success,
        DbErr::Error,
        DbErr::Interrupted,
        DbErr::OutOfMemory,
        DbErr::OutOfFileSpace,
        DbErr::LockWait,
        DbErr::Deadlock,
        DbErr::Rollback,
        DbErr::DuplicateKey,
        DbErr::QueThrSuspended,
        DbErr::MissingHistory,
        DbErr::ClusterNotFound,
        DbErr::TableNotFound,
        DbErr::MustGetMoreFileSpace,
        DbErr::TableIsBeingUsed,
        DbErr::TooBigRecord,
        DbErr::LockWaitTimeout,
        DbErr::NoReferencedRow,
        DbErr::RowIsReferenced,
        DbErr::CannotAddConstraint,
        DbErr::Corruption,
        DbErr::ColAppearsTwiceInIndex,
        DbErr::CannotDropConstraint,
        DbErr::NoSavepoint,
        DbErr::TablespaceAlreadyExists,
        DbErr::TablespaceDeleted,
        DbErr::LockTableFull,
        DbErr::ForeignDuplicateKey,
        DbErr::TooManyConcurrentTrxs,
        DbErr::Unsupported,
        DbErr::PrimaryKeyIsNull,
        DbErr::Fatal,
        DbErr::Fail,
        DbErr::Overflow,
        DbErr::Underflow,
        DbErr::StrongFail,
        DbErr::ZipOverflow,
        DbErr::RecordNotFound,
        DbErr::EndOfIndex,
        DbErr::SchemaError,
        DbErr::DataMismatch,
        DbErr::SchemaNotLocked,
        DbErr::NotFound,
        DbErr::Readonly,
        DbErr::InvalidInput,
    ];

    /// The numeric `ib_err_t` value.
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    /// Decodes an `ib_err_t` value. Returns `None` for values that are not
    /// a 1.0.6 code.
    pub fn from_i32(v: i32) -> Option<DbErr> {
        DbErr::ALL.iter().copied().find(|e| e.as_i32() == v)
    }

    /// The C enumerator name, e.g. `"DB_DUPLICATE_KEY"`.
    pub const fn name(self) -> &'static str {
        match self {
            DbErr::Success => "DB_SUCCESS",
            DbErr::Error => "DB_ERROR",
            DbErr::Interrupted => "DB_INTERRUPTED",
            DbErr::OutOfMemory => "DB_OUT_OF_MEMORY",
            DbErr::OutOfFileSpace => "DB_OUT_OF_FILE_SPACE",
            DbErr::LockWait => "DB_LOCK_WAIT",
            DbErr::Deadlock => "DB_DEADLOCK",
            DbErr::Rollback => "DB_ROLLBACK",
            DbErr::DuplicateKey => "DB_DUPLICATE_KEY",
            DbErr::QueThrSuspended => "DB_QUE_THR_SUSPENDED",
            DbErr::MissingHistory => "DB_MISSING_HISTORY",
            DbErr::ClusterNotFound => "DB_CLUSTER_NOT_FOUND",
            DbErr::TableNotFound => "DB_TABLE_NOT_FOUND",
            DbErr::MustGetMoreFileSpace => "DB_MUST_GET_MORE_FILE_SPACE",
            DbErr::TableIsBeingUsed => "DB_TABLE_IS_BEING_USED",
            DbErr::TooBigRecord => "DB_TOO_BIG_RECORD",
            DbErr::LockWaitTimeout => "DB_LOCK_WAIT_TIMEOUT",
            DbErr::NoReferencedRow => "DB_NO_REFERENCED_ROW",
            DbErr::RowIsReferenced => "DB_ROW_IS_REFERENCED",
            DbErr::CannotAddConstraint => "DB_CANNOT_ADD_CONSTRAINT",
            DbErr::Corruption => "DB_CORRUPTION",
            DbErr::ColAppearsTwiceInIndex => "DB_COL_APPEARS_TWICE_IN_INDEX",
            DbErr::CannotDropConstraint => "DB_CANNOT_DROP_CONSTRAINT",
            DbErr::NoSavepoint => "DB_NO_SAVEPOINT",
            DbErr::TablespaceAlreadyExists => "DB_TABLESPACE_ALREADY_EXISTS",
            DbErr::TablespaceDeleted => "DB_TABLESPACE_DELETED",
            DbErr::LockTableFull => "DB_LOCK_TABLE_FULL",
            DbErr::ForeignDuplicateKey => "DB_FOREIGN_DUPLICATE_KEY",
            DbErr::TooManyConcurrentTrxs => "DB_TOO_MANY_CONCURRENT_TRXS",
            DbErr::Unsupported => "DB_UNSUPPORTED",
            DbErr::PrimaryKeyIsNull => "DB_PRIMARY_KEY_IS_NULL",
            DbErr::Fatal => "DB_FATAL",
            DbErr::Fail => "DB_FAIL",
            DbErr::Overflow => "DB_OVERFLOW",
            DbErr::Underflow => "DB_UNDERFLOW",
            DbErr::StrongFail => "DB_STRONG_FAIL",
            DbErr::ZipOverflow => "DB_ZIP_OVERFLOW",
            DbErr::RecordNotFound => "DB_RECORD_NOT_FOUND",
            DbErr::EndOfIndex => "DB_END_OF_INDEX",
            DbErr::SchemaError => "DB_SCHEMA_ERROR",
            DbErr::DataMismatch => "DB_DATA_MISMATCH",
            DbErr::SchemaNotLocked => "DB_SCHEMA_NOT_LOCKED",
            DbErr::NotFound => "DB_NOT_FOUND",
            DbErr::Readonly => "DB_READONLY",
            DbErr::InvalidInput => "DB_INVALID_INPUT",
        }
    }

    /// `ib_strerror`: the 1.0.6 message for this code.
    pub const fn message(self) -> &'static str {
        match self {
            DbErr::Success => "Success",
            DbErr::Error => "Generic error",
            DbErr::Interrupted => "Operation interrupted",
            DbErr::OutOfMemory => "Cannot allocate memory",
            DbErr::OutOfFileSpace => "Out of disk space",
            DbErr::LockWait => "Lock wait",
            DbErr::Deadlock => "Deadlock",
            DbErr::Rollback => "Rollback",
            DbErr::DuplicateKey => "Duplicate key",
            DbErr::QueThrSuspended => "The queue thread has been suspended",
            DbErr::MissingHistory => "Required history data has been deleted",
            DbErr::ClusterNotFound => "Cluster not found",
            DbErr::TableNotFound => "Table not found",
            DbErr::MustGetMoreFileSpace => "More file space needed",
            DbErr::TableIsBeingUsed => "Table is being used",
            DbErr::TooBigRecord => "Record too big",
            DbErr::LockWaitTimeout => "Lock wait timeout",
            DbErr::NoReferencedRow => "Referenced key value not found",
            DbErr::RowIsReferenced => "Row is referenced",
            DbErr::CannotAddConstraint => "Cannot add constraint",
            DbErr::Corruption => "Data structure corruption",
            DbErr::ColAppearsTwiceInIndex => "Column appears twice in index",
            DbErr::CannotDropConstraint => "Cannot drop constraint",
            DbErr::NoSavepoint => "No such savepoint",
            DbErr::TablespaceAlreadyExists => "Tablespace already exists",
            DbErr::TablespaceDeleted => "No such tablespace",
            DbErr::LockTableFull => {
                "Lock structs have exhausted the buffer pool"
            }
            DbErr::ForeignDuplicateKey => {
                "Foreign key activated with duplicate keys"
            }
            DbErr::TooManyConcurrentTrxs => "Too many concurrent transactions",
            DbErr::Unsupported => "Unsupported",
            DbErr::PrimaryKeyIsNull => "Primary key is NULL",
            DbErr::Fatal => "InnoDB fatal error",
            DbErr::Fail => "Failed, retry may succeed",
            DbErr::Overflow => "Overflow",
            DbErr::Underflow => "Underflow",
            DbErr::StrongFail => "Failed, retry will not succeed",
            DbErr::ZipOverflow => "Zip overflow",
            DbErr::RecordNotFound => "Record not found",
            DbErr::EndOfIndex => "End of index",
            DbErr::SchemaError => {
                "Error while validating a table or index schema"
            }
            DbErr::DataMismatch => "Type mismatch",
            DbErr::SchemaNotLocked => "Schema not locked",
            DbErr::NotFound => "Not found",
            DbErr::Readonly => "Readonly",
            DbErr::InvalidInput => "Invalid input",
        }
    }
}

impl From<DbErr> for i32 {
    fn from(e: DbErr) -> i32 {
        e.as_i32()
    }
}

impl TryFrom<i32> for DbErr {
    type Error = i32;

    /// Fails with the original value when it is not a 1.0.6 code.
    fn try_from(v: i32) -> std::result::Result<DbErr, i32> {
        DbErr::from_i32(v).ok_or(v)
    }
}

impl fmt::Display for DbErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name(), self.message())
    }
}

/// `ib_strerror`: message for a raw `ib_err_t` value. Unknown values give
/// `"Unknown error"`, as in 1.0.6.
pub fn strerror(code: i32) -> &'static str {
    DbErr::from_i32(code).map_or("Unknown error", DbErr::message)
}

/// Error returned by the Rust API: an `ib_err_t` code plus optional
/// free-form context. Equality compares the code only.
#[derive(Clone)]
pub struct Error {
    code: DbErr,
    context: Option<Box<str>>,
    resize: Option<Box<ResizeError>>,
}

impl Error {
    /// An error with the given code and no context.
    pub const fn new(code: DbErr) -> Error {
        Error { code, context: None, resize: None }
    }

    /// An error with the given code and a context message.
    #[cold]
    pub fn with_context(code: DbErr, context: impl Into<String>) -> Error {
        Error {
            code,
            context: Some(context.into().into_boxed_str()),
            resize: None,
        }
    }

    /// `DB_UNSUPPORTED` naming the missing piece. Used by every entry point
    /// whose storage layers do not exist yet.
    pub fn unsupported(what: &str) -> Error {
        Error::with_context(DbErr::Unsupported, what)
    }

    /// The `ib_err_t` code.
    pub const fn code(&self) -> DbErr {
        self.code
    }

    /// Extra detail, if any. It never changes [`Error::code`].
    pub fn context(&self) -> Option<&str> {
        self.context.as_deref()
    }

    /// Why [`Engine::resize_buffer_pool`] has failed. Its sizes are in pages.
    ///
    /// [`Engine::resize_buffer_pool`]: super::Engine::resize_buffer_pool
    pub fn resize_error(&self) -> Option<&ResizeError> {
        self.resize.as_deref()
    }
}

impl PartialEq for Error {
    fn eq(&self, other: &Error) -> bool {
        self.code == other.code
    }
}

impl Eq for Error {}

impl PartialEq<DbErr> for Error {
    fn eq(&self, other: &DbErr) -> bool {
        self.code == *other
    }
}

impl From<DbErr> for Error {
    fn from(code: DbErr) -> Error {
        Error::new(code)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.context {
            Some(c) => write!(f, "{}: {c}", self.code.name()),
            None => f.write_str(self.code.name()),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.context {
            Some(c) => write!(f, "{}: {c}", self.code),
            None => write!(f, "{}", self.code),
        }
    }
}

impl std::error::Error for Error {}

/// Result type of the public API.
pub type Result<T> = std::result::Result<T, Error>;

/// Maps an API result to the `ib_err_t` the C ABI would return.
pub fn to_ib_err<T>(r: &Result<T>) -> i32 {
    match r {
        Ok(_) => DbErr::Success.as_i32(),
        Err(e) => e.code().as_i32(),
    }
}

impl From<crate::innodb::innodb0types::DbErr> for Error {
    /// An engine-internal error as an API error.
    fn from(e: crate::innodb::innodb0types::DbErr) -> Error {
        use crate::innodb::innodb0types::DbErr as E;
        let code = match &e {
            E::Panic => DbErr::Fatal,
            E::Error => DbErr::Error,
            E::IoError => DbErr::Error,
            E::TablespaceDeleted => DbErr::TablespaceDeleted,
            E::TooBigRecord => DbErr::TooBigRecord,
            E::Fail(_) => DbErr::Fail,
            E::OutOfFileSpace => DbErr::OutOfFileSpace,
            E::OutOfMemory => DbErr::OutOfMemory,
            E::Corruption => DbErr::Corruption,
            E::Deadlock => DbErr::Deadlock,
            E::LockWait => DbErr::LockWait,
            E::LockWaitTimeout => DbErr::LockWaitTimeout,
            E::TooManyConcurrentTrxs => DbErr::TooManyConcurrentTrxs,
            E::MissingHistory => DbErr::MissingHistory,
            E::DuplicateKey => DbErr::DuplicateKey,
            E::RecordNotFound => DbErr::RecordNotFound,
            E::EndOfIndex => DbErr::EndOfIndex,
            E::Unsupported => DbErr::Unsupported,
            E::NoReferencedRow => DbErr::NoReferencedRow,
            E::RowIsReferenced => DbErr::RowIsReferenced,
            E::ForeignDuplicateKey => DbErr::ForeignDuplicateKey,
            E::CannotAddConstraint => DbErr::CannotAddConstraint,
            E::LockTableFull => DbErr::LockTableFull,
            E::Interrupted => DbErr::Interrupted,
        };
        match e {
            E::IoError => Error::with_context(code, "I/O error"),
            E::Fail(m) => Error::with_context(code, m),
            _ => Error::new(code),
        }
    }
}

impl From<ResizeError> for Error {
    /// Why the buffer pool has kept its size, as an API error with its own
    /// code. [`Error::resize_error`] gives the reason back.
    fn from(e: ResizeError) -> Error {
        let mut error = match &e {
            ResizeError::NotSupported => {
                Error::unsupported("this kind of buffer pool has a fixed size")
            }
            ResizeError::ShuttingDown => Error::with_context(
                DbErr::Interrupted,
                "the engine is being shut down",
            ),
            ResizeError::InProgress => {
                Error::with_context(DbErr::Fail, "another resize is running")
            }
            ResizeError::OutOfRange { min, max } => Error::with_context(
                DbErr::InvalidInput,
                format!(
                    "the buffer pool can have {} to {} bytes",
                    pool_bytes(*min),
                    pool_bytes(*max)
                ),
            ),
            ResizeError::Busy { missing } => Error::with_context(
                DbErr::LockWaitTimeout,
                format!("{missing} more pages would have to leave the pool"),
            ),
            ResizeError::Write(e) => Error::from(e.clone()),
        };
        error.resize = Some(Box::new(e));
        error
    }
}

/// The size in bytes of a buffer pool of `pages` pages.
pub(super) fn pool_bytes(pages: usize) -> u64 {
    (pages as u64).saturating_mul(UNIV_PAGE_SIZE as u64)
}

impl From<crate::dict::dict0err::DictErr> for Error {
    /// A dictionary error as an API error (same `ib_err_t` code).
    fn from(e: crate::dict::dict0err::DictErr) -> Error {
        Error::new(DbErr::from_i32(e.ib_err_code()).unwrap_or(DbErr::Error))
    }
}
