//! A safe-ish Rust wrapper around the original Embedded InnoDB 1.0.6 C
//! library, for use as a **test oracle** in differential tests against the
//! Rust port.
//!
//! # Process-global state
//!
//! InnoDB 1.0.6 keeps all of its state in C globals: `ib_init()` /
//! `ib_startup()` / `ib_shutdown()` may be called only once per process
//! (restarting is not reliable), and a C assertion failure aborts the whole
//! process. This crate therefore runs **one engine per process**:
//!
//! * The engine is started lazily on the first [`Oracle::acquire`], in a
//!   fresh temporary data directory (system tablespace, logs and
//!   file-per-table `.ibd` files all live there). It is shut down and the
//!   directory removed from an `atexit` hook when the process exits.
//! * [`Oracle::acquire`] returns a session that holds a process-wide mutex,
//!   so tests in the same test binary use the engine one at a time even
//!   though `cargo test` runs them on parallel threads.
//! * Every session gets its own, freshly created database (an InnoDB
//!   "database" is a directory / table-name prefix), named by
//!   [`Oracle::db`]. Use [`Oracle::table_name`] to build `db/table` names.
//!   When the session is dropped, the database and all its tables are
//!   dropped. Tests therefore never see each other's tables.
//!
//! Different test binaries are different processes and so get different
//! engines and data directories. If you need a pristine engine (for example
//! to test recovery or a restart), run that test in its own test binary.
//!
//! Because a single thread drives the engine, two transactions that conflict
//! on a lock will make the second one wait (up to `lock_wait_timeout`,
//! which this crate sets to [`LOCK_WAIT_TIMEOUT_SECS`]) and then fail with
//! [`IbErr::LockWaitTimeout`].
//!
//! # Handles
//!
//! Handles are RAII and borrow from their parent, so the borrow checker
//! enforces the C API's ordering rules:
//!
//! * [`Trx`] borrows the [`Oracle`]; [`Trx::commit`] / [`Trx::rollback`]
//!   consume it. Dropping an unfinished `Trx` rolls it back.
//! * [`Cursor`] borrows the `Trx`, so all cursors must be closed (dropped)
//!   before the transaction can be committed.
//! * [`Tuple`] borrows the `Cursor` it was created from.
//! * [`TableSchema`] is independent; [`IndexSchema`] borrows it.
//!
//! All handles are `!Send` and `!Sync`.
//!
//! # Errors
//!
//! Every fallible call returns `Result<T, IbErr>`; [`IbErr`] has the exact
//! numeric values of the C `enum db_err` (`ib_err_t`), so results can be
//! compared one-to-one with the Rust port.

use std::ffi::{CStr, CString, c_int, c_void};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

pub use innodb_oracle_sys as sys;

/// `lock_wait_timeout` (seconds) configured for the oracle engine.
pub const LOCK_WAIT_TIMEOUT_SECS: u64 = 3;

/// `IB_SQL_NULL`: the length reported for an SQL NULL column.
pub const SQL_NULL: u64 = sys::IB_SQL_NULL as u64;

macro_rules! ib_err {
    ($( $(#[$m:meta])* $name:ident = $c:ident, )*) => {
        /// `ib_err_t` / `enum db_err`, with the exact numeric values of
        /// Embedded InnoDB 1.0.6 (`DB_SUCCESS` = 10, `DB_ERROR` = 11, ...).
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u32)]
        pub enum IbErr {
            $( $(#[$m])* $name = sys::$c, )*
        }

        impl IbErr {
            /// Converts a raw `ib_err_t`. Returns `None` for values that are
            /// not in `enum db_err`.
            pub fn from_raw(raw: u32) -> Option<Self> {
                match raw {
                    $( x if x == sys::$c => Some(Self::$name), )*
                    _ => None,
                }
            }

            /// The C name of the code, e.g. `"DB_DUPLICATE_KEY"`.
            pub fn name(self) -> &'static str {
                match self {
                    $( Self::$name => stringify!($c), )*
                }
            }
        }
    };
}

ib_err! {
    Success = DB_SUCCESS,
    Error = DB_ERROR,
    Interrupted = DB_INTERRUPTED,
    OutOfMemory = DB_OUT_OF_MEMORY,
    OutOfFileSpace = DB_OUT_OF_FILE_SPACE,
    LockWait = DB_LOCK_WAIT,
    Deadlock = DB_DEADLOCK,
    Rollback = DB_ROLLBACK,
    DuplicateKey = DB_DUPLICATE_KEY,
    QueThrSuspended = DB_QUE_THR_SUSPENDED,
    MissingHistory = DB_MISSING_HISTORY,
    ClusterNotFound = DB_CLUSTER_NOT_FOUND,
    TableNotFound = DB_TABLE_NOT_FOUND,
    MustGetMoreFileSpace = DB_MUST_GET_MORE_FILE_SPACE,
    TableIsBeingUsed = DB_TABLE_IS_BEING_USED,
    TooBigRecord = DB_TOO_BIG_RECORD,
    LockWaitTimeout = DB_LOCK_WAIT_TIMEOUT,
    NoReferencedRow = DB_NO_REFERENCED_ROW,
    RowIsReferenced = DB_ROW_IS_REFERENCED,
    CannotAddConstraint = DB_CANNOT_ADD_CONSTRAINT,
    Corruption = DB_CORRUPTION,
    ColAppearsTwiceInIndex = DB_COL_APPEARS_TWICE_IN_INDEX,
    CannotDropConstraint = DB_CANNOT_DROP_CONSTRAINT,
    NoSavepoint = DB_NO_SAVEPOINT,
    TablespaceAlreadyExists = DB_TABLESPACE_ALREADY_EXISTS,
    TablespaceDeleted = DB_TABLESPACE_DELETED,
    LockTableFull = DB_LOCK_TABLE_FULL,
    ForeignDuplicateKey = DB_FOREIGN_DUPLICATE_KEY,
    TooManyConcurrentTrxs = DB_TOO_MANY_CONCURRENT_TRXS,
    Unsupported = DB_UNSUPPORTED,
    PrimaryKeyIsNull = DB_PRIMARY_KEY_IS_NULL,
    Fatal = DB_FATAL,
    Fail = DB_FAIL,
    Overflow = DB_OVERFLOW,
    Underflow = DB_UNDERFLOW,
    StrongFail = DB_STRONG_FAIL,
    ZipOverflow = DB_ZIP_OVERFLOW,
    RecordNotFound = DB_RECORD_NOT_FOUND,
    EndOfIndex = DB_END_OF_INDEX,
    SchemaError = DB_SCHEMA_ERROR,
    DataMismatch = DB_DATA_MISMATCH,
    SchemaNotLocked = DB_SCHEMA_NOT_LOCKED,
    NotFound = DB_NOT_FOUND,
    Readonly = DB_READONLY,
    InvalidInput = DB_INVALID_INPUT,
}

impl IbErr {
    /// The raw `ib_err_t` value.
    pub fn raw(self) -> u32 {
        self as u32
    }

    /// `ib_strerror()` text for this code.
    pub fn message(self) -> String {
        // SAFETY: ib_strerror returns a static, NUL-terminated string.
        unsafe { CStr::from_ptr(sys::ib_strerror(self.raw())) }
            .to_string_lossy()
            .into_owned()
    }

    /// Maps a raw return code to `Ok(())` for `DB_SUCCESS` and `Err` for
    /// everything else.
    ///
    /// # Panics
    /// If `raw` is not a known `db_err` value.
    pub fn check(raw: u32) -> Result<(), IbErr> {
        match Self::from_raw(raw) {
            Some(IbErr::Success) => Ok(()),
            Some(e) => Err(e),
            None => panic!("unknown ib_err_t value {raw}"),
        }
    }
}

impl std::fmt::Display for IbErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.name(), self.raw())
    }
}

impl std::error::Error for IbErr {}

/// Result type used throughout this crate.
pub type IbResult<T> = Result<T, IbErr>;

/// `ib_col_type_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ColType {
    Varchar = sys::IB_VARCHAR,
    Char = sys::IB_CHAR,
    Binary = sys::IB_BINARY,
    Varbinary = sys::IB_VARBINARY,
    Blob = sys::IB_BLOB,
    Int = sys::IB_INT,
    Sys = sys::IB_SYS,
    Float = sys::IB_FLOAT,
    Double = sys::IB_DOUBLE,
    Decimal = sys::IB_DECIMAL,
    VarcharAnycharset = sys::IB_VARCHAR_ANYCHARSET,
    CharAnycharset = sys::IB_CHAR_ANYCHARSET,
}

impl ColType {
    fn from_raw(raw: u32) -> Option<Self> {
        use ColType::*;
        [
            Varchar,
            Char,
            Binary,
            Varbinary,
            Blob,
            Int,
            Sys,
            Float,
            Double,
            Decimal,
            VarcharAnycharset,
            CharAnycharset,
        ]
        .into_iter()
        .find(|t| *t as u32 == raw)
    }
}

/// `ib_col_attr_t` bit flags (`IB_COL_NONE` = 0, `IB_COL_NOT_NULL` = 1,
/// `IB_COL_UNSIGNED` = 2, ...). Combine with `|`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ColAttr(pub u32);

impl ColAttr {
    pub const NONE: ColAttr = ColAttr(sys::IB_COL_NONE);
    pub const NOT_NULL: ColAttr = ColAttr(sys::IB_COL_NOT_NULL);
    pub const UNSIGNED: ColAttr = ColAttr(sys::IB_COL_UNSIGNED);
    pub const CUSTOM1: ColAttr = ColAttr(sys::IB_COL_CUSTOM1);
    pub const CUSTOM2: ColAttr = ColAttr(sys::IB_COL_CUSTOM2);
    pub const CUSTOM3: ColAttr = ColAttr(sys::IB_COL_CUSTOM3);

    pub fn contains(self, other: ColAttr) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for ColAttr {
    type Output = ColAttr;
    fn bitor(self, rhs: ColAttr) -> ColAttr {
        ColAttr(self.0 | rhs.0)
    }
}

/// `ib_tbl_fmt_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum TableFormat {
    Redundant = sys::IB_TBL_REDUNDANT,
    Compact = sys::IB_TBL_COMPACT,
    Dynamic = sys::IB_TBL_DYNAMIC,
    Compressed = sys::IB_TBL_COMPRESSED,
}

/// `ib_trx_level_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum TrxLevel {
    ReadUncommitted = sys::IB_TRX_READ_UNCOMMITTED,
    ReadCommitted = sys::IB_TRX_READ_COMMITTED,
    RepeatableRead = sys::IB_TRX_REPEATABLE_READ,
    Serializable = sys::IB_TRX_SERIALIZABLE,
}

/// `ib_trx_state_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum TrxState {
    NotStarted = sys::IB_TRX_NOT_STARTED,
    Active = sys::IB_TRX_ACTIVE,
    CommittedInMemory = sys::IB_TRX_COMMITTED_IN_MEMORY,
    Prepared = sys::IB_TRX_PREPARED,
}

/// `ib_lck_mode_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum LockMode {
    IntentionShared = sys::IB_LOCK_IS,
    IntentionExclusive = sys::IB_LOCK_IX,
    Shared = sys::IB_LOCK_S,
    Exclusive = sys::IB_LOCK_X,
    None = sys::IB_LOCK_NONE,
}

/// `ib_srch_mode_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum SearchMode {
    /// `IB_CUR_G`
    G = sys::IB_CUR_G,
    /// `IB_CUR_GE`
    Ge = sys::IB_CUR_GE,
    /// `IB_CUR_L`
    L = sys::IB_CUR_L,
    /// `IB_CUR_LE`
    Le = sys::IB_CUR_LE,
}

/// `ib_match_mode_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum MatchMode {
    ClosestMatch = sys::IB_CLOSEST_MATCH,
    ExactMatch = sys::IB_EXACT_MATCH,
    ExactPrefix = sys::IB_EXACT_PREFIX,
}

/// `ib_col_meta_t` plus the value length returned by `ib_col_get_meta()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColMeta {
    /// Column type (`None` if InnoDB reports a value outside `ib_col_type_t`).
    pub col_type: Option<ColType>,
    pub attr: ColAttr,
    /// Declared length of the type.
    pub type_len: u32,
    pub client_type: u16,
    /// Length of the current value; [`SQL_NULL`] if the value is NULL.
    pub data_len: u64,
}

fn cstr(s: &str) -> CString {
    CString::new(s).expect("name contains a NUL byte")
}

// ---------------------------------------------------------------------------
// Process-wide engine.

struct Engine {
    data_dir: PathBuf,
}

static ENGINE: OnceLock<Mutex<Engine>> = OnceLock::new();
static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> c_int;
}

extern "C" fn shutdown_at_exit() {
    let Some(engine) = ENGINE.get() else { return };
    // Never block process exit; if someone still holds the engine, leak it.
    // A poisoned lock (a test panicked) is fine: its handles were dropped.
    let engine = match engine.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    // SAFETY: the engine was started and no session is active.
    unsafe {
        sys::ib_shutdown(sys::IB_SHUTDOWN_NO_IBUFMERGE_PURGE);
    }
    if std::env::var_os("INNODB_ORACLE_KEEP_DIR").is_none()
        && std::env::var_os(DATA_DIR_ENV).is_none()
    {
        let _ = std::fs::remove_dir_all(&engine.data_dir);
    }
}

fn cfg_set_ulint(name: &str, value: u64) {
    let n = cstr(name);
    // SAFETY: integer configuration variables are read with
    // va_arg(ap, ulint/ulong/ib_bool_t), all `unsigned long`.
    let err =
        unsafe { sys::ib_cfg_set(n.as_ptr(), value as std::ffi::c_ulong) };
    IbErr::check(err).unwrap_or_else(|e| panic!("ib_cfg_set({name}): {e}"));
}

fn cfg_set_text(name: &str, value: &str) {
    let n = cstr(name);
    // InnoDB keeps the pointer for text variables; leak it (once per process).
    let v: &'static CStr = Box::leak(cstr(value).into_boxed_c_str());
    // SAFETY: text configuration variables are read with
    // va_arg(ap, const char*).
    let err = unsafe { sys::ib_cfg_set(n.as_ptr(), v.as_ptr()) };
    IbErr::check(err).unwrap_or_else(|e| panic!("ib_cfg_set({name}): {e}"));
}

/// Environment variable naming an existing data directory to run the
/// engine in, instead of a fresh temporary one. The directory is kept at
/// exit. Crash-recovery tests use it to start the engine on the files of
/// a crashed process.
pub const DATA_DIR_ENV: &str = "INNODB_ORACLE_DATA_DIR";

fn start_engine() -> Mutex<Engine> {
    let data_dir = match std::env::var_os(DATA_DIR_ENV) {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            std::fs::create_dir_all(&dir).expect("create oracle data dir");
            dir
        }
        None => tempfile::Builder::new()
            .prefix("innodb-oracle-")
            .tempdir()
            .expect("create oracle data dir")
            .keep(),
    };
    let mut home = data_dir.to_str().expect("utf-8 temp dir").to_owned();
    if !home.ends_with('/') {
        home.push('/');
    }

    // SAFETY: called exactly once per process, before any other ib_* call.
    unsafe {
        IbErr::check(sys::ib_init()).expect("ib_init");
    }
    cfg_set_text("data_home_dir", &home);
    cfg_set_text("log_group_home_dir", &home);
    cfg_set_text("data_file_path", "ibdata1:16M:autoextend");
    cfg_set_ulint("log_files_in_group", 2);
    cfg_set_ulint("log_file_size", 4 * 1024 * 1024);
    cfg_set_ulint("log_buffer_size", 384 * 1024);
    cfg_set_ulint("buffer_pool_size", 16 * 1024 * 1024);
    cfg_set_ulint("additional_mem_pool_size", 4 * 1024 * 1024);
    // Durability is irrelevant for an oracle; keep tests fast.
    cfg_set_ulint("flush_log_at_trx_commit", 2);
    cfg_set_ulint("lock_wait_timeout", LOCK_WAIT_TIMEOUT_SECS);
    cfg_set_ulint("file_per_table", sys::IB_TRUE as u64);
    cfg_set_ulint("doublewrite", sys::IB_TRUE as u64);
    cfg_set_ulint("checksums", sys::IB_TRUE as u64);
    cfg_set_ulint("rollback_on_timeout", sys::IB_TRUE as u64);
    cfg_set_ulint("print_verbose_log", sys::IB_FALSE as u64);

    let fmt = cstr("barracuda");
    // SAFETY: ib_init succeeded and the configuration is set.
    unsafe {
        IbErr::check(sys::ib_startup(fmt.as_ptr())).expect("ib_startup");
        atexit(shutdown_at_exit);
    }
    Mutex::new(Engine { data_dir })
}

/// Creates a brand-new database (system tablespace `ibdata1` and two
/// 4 MiB redo logs) in `dir` with the C library, then shuts the engine down
/// cleanly (`IB_SHUTDOWN_NORMAL`), so every page is flushed to `ibdata1`.
///
/// `data_file_path` is the 1.0.6 `data_file_path` setting, for example
/// `"ibdata1:16M:autoextend"`. The settings other than the paths match
/// those of the shared engine ([`Oracle::acquire`]).
///
/// This uses the process-global C engine, which can be started only once
/// per process: call it at most once, in a test binary of its own that
/// never calls [`Oracle::acquire`]. It panics if the shared engine was
/// already started in this process.
pub fn create_database_files(dir: &Path, data_file_path: &str) {
    start_files_engine(dir, data_file_path, FILES_BUFFER_POOL_SIZE);
    // SAFETY: the engine is started; no handle is open when it is shut
    // down.
    unsafe {
        IbErr::check(sys::ib_shutdown(sys::IB_SHUTDOWN_NORMAL))
            .expect("ib_shutdown");
    }
}

/// How [`with_database_files`] shuts the engine down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    /// `IB_SHUTDOWN_NORMAL`: full purge and insert buffer merge, then a
    /// buffer pool flush.
    Normal,
    /// `IB_SHUTDOWN_NO_IBUFMERGE_PURGE`: no purge or merge (the history
    /// list is left as it is), but the buffer pool is flushed.
    NoIbufMergePurge,
}

/// The engine behind [`with_database_files`] sessions.
static FILES_ENGINE: OnceLock<Mutex<Engine>> = OnceLock::new();

/// As [`create_database_files`], but runs `f` on a session (with its own
/// database, see [`Oracle::acquire`]) before shutting the engine down with
/// `shutdown`, so the files in `dir` hold what `f` did. The session's
/// database is dropped when `f` returns, before the shutdown.
///
/// The same once-per-process rules as [`create_database_files`] apply.
pub fn with_database_files<R>(
    dir: &Path,
    data_file_path: &str,
    shutdown: Shutdown,
    f: impl FnOnce(&Oracle) -> R,
) -> R {
    let db = format!("files_{}", std::process::id());
    files_session(dir, data_file_path, shutdown, db, false, f)
}

/// As [`with_database_files`] with [`Shutdown::Normal`], but the session's
/// database, `"oracle"`, is *kept*: the files in `dir` hold the tables
/// that `f` created (for loading them with the Rust code).
pub fn build_database_files<R>(
    dir: &Path,
    data_file_path: &str,
    f: impl FnOnce(&Oracle) -> R,
) -> R {
    files_session(
        dir,
        data_file_path,
        Shutdown::Normal,
        "oracle".into(),
        true,
        f,
    )
}

/// As [`build_database_files`] (the database `"oracle"` is kept), with
/// the given `shutdown` and `buffer_pool_size` in bytes (at least 5 MiB).
/// It also opens existing files: with [`Shutdown::NoIbufMergePurge`] and
/// a small pool, the files keep unmerged insert buffer records, which a
/// second session on a copy of them merges at its `Shutdown::Normal`.
pub fn build_database_files_with<R>(
    dir: &Path,
    data_file_path: &str,
    shutdown: Shutdown,
    buffer_pool_size: u64,
    f: impl FnOnce(&Oracle) -> R,
) -> R {
    files_session_with(
        dir,
        data_file_path,
        shutdown,
        "oracle".into(),
        true,
        buffer_pool_size,
        f,
    )
}

/// The buffer pool of the files engine.
const FILES_BUFFER_POOL_SIZE: u64 = 16 * 1024 * 1024;

fn files_session<R>(
    dir: &Path,
    data_file_path: &str,
    shutdown: Shutdown,
    db: String,
    keep_db: bool,
    f: impl FnOnce(&Oracle) -> R,
) -> R {
    files_session_with(
        dir,
        data_file_path,
        shutdown,
        db,
        keep_db,
        FILES_BUFFER_POOL_SIZE,
        f,
    )
}

fn files_session_with<R>(
    dir: &Path,
    data_file_path: &str,
    shutdown: Shutdown,
    db: String,
    keep_db: bool,
    buffer_pool_size: u64,
    f: impl FnOnce(&Oracle) -> R,
) -> R {
    start_files_engine(dir, data_file_path, buffer_pool_size);
    let engine = FILES_ENGINE
        .get_or_init(|| Mutex::new(Engine { data_dir: dir.to_owned() }));
    let r = {
        let guard = engine.lock().unwrap_or_else(|p| p.into_inner());
        let oracle =
            Oracle { data_dir: dir.to_owned(), db, keep_db, _guard: guard };
        assert!(oracle.create_database(&oracle.db), "ib_database_create");
        f(&oracle)
    };
    let how = match shutdown {
        Shutdown::Normal => sys::IB_SHUTDOWN_NORMAL,
        Shutdown::NoIbufMergePurge => sys::IB_SHUTDOWN_NO_IBUFMERGE_PURGE,
    };
    // SAFETY: the engine is started and the session (and with it every
    // handle) is gone.
    unsafe {
        IbErr::check(sys::ib_shutdown(how)).expect("ib_shutdown");
    }
    r
}

/// Starts the C engine on database files in `dir` (creating them if
/// needed), once per process.
fn start_files_engine(
    dir: &Path,
    data_file_path: &str,
    buffer_pool_size: u64,
) {
    assert!(
        ENGINE.get().is_none(),
        "the shared oracle engine is already running in this process"
    );
    static STARTED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    assert!(
        !STARTED.swap(true, Ordering::SeqCst),
        "the C engine may be started once per process"
    );
    let mut home = dir.to_str().expect("utf-8 dir").to_owned();
    if !home.ends_with('/') {
        home.push('/');
    }
    // SAFETY: called once per process (checked above), before any other
    // ib_* call (the shared engine is not running).
    unsafe {
        IbErr::check(sys::ib_init()).expect("ib_init");
    }
    cfg_set_text("data_home_dir", &home);
    cfg_set_text("log_group_home_dir", &home);
    cfg_set_text("data_file_path", data_file_path);
    cfg_set_ulint("log_files_in_group", 2);
    cfg_set_ulint("log_file_size", 4 * 1024 * 1024);
    cfg_set_ulint("log_buffer_size", 384 * 1024);
    cfg_set_ulint("buffer_pool_size", buffer_pool_size);
    cfg_set_ulint("additional_mem_pool_size", 4 * 1024 * 1024);
    cfg_set_ulint("lock_wait_timeout", LOCK_WAIT_TIMEOUT_SECS);
    cfg_set_ulint("file_per_table", sys::IB_TRUE as u64);
    cfg_set_ulint("doublewrite", sys::IB_TRUE as u64);
    cfg_set_ulint("checksums", sys::IB_TRUE as u64);
    cfg_set_ulint("print_verbose_log", sys::IB_FALSE as u64);
    let fmt = cstr("barracuda");
    // SAFETY: ib_init succeeded and the configuration is set.
    unsafe {
        IbErr::check(sys::ib_startup(fmt.as_ptr())).expect("ib_startup");
    }
}

/// `ib_api_version()`: `current << 32 | revision << 16 | age`.
pub fn api_version() -> u64 {
    // SAFETY: pure function.
    unsafe { sys::ib_api_version() }
}

/// An exclusive session on the process-wide oracle engine, with its own
/// database. See the [crate docs](crate) for the design.
pub struct Oracle {
    db: String,
    data_dir: PathBuf,
    /// Keep the database when the session ends ([`build_database_files`]).
    keep_db: bool,
    // Last field: released after the database is dropped.
    _guard: MutexGuard<'static, Engine>,
}

impl Oracle {
    /// Starts the engine if needed, waits for exclusive access to it and
    /// creates a fresh database for this session.
    pub fn acquire() -> Oracle {
        let guard = ENGINE
            .get_or_init(start_engine)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let db = format!(
            "oracle_{}_{}",
            std::process::id(),
            SESSION_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let oracle = Oracle {
            data_dir: guard.data_dir.clone(),
            db,
            keep_db: false,
            _guard: guard,
        };
        assert!(
            oracle.create_database(&oracle.db),
            "ib_database_create({}) failed",
            oracle.db
        );
        oracle
    }

    /// This session's database name.
    pub fn db(&self) -> &str {
        &self.db
    }

    /// `"<db>/<table>"`, the form every `ib_*` table function expects.
    pub fn table_name(&self, table: &str) -> String {
        format!("{}/{}", self.db, table)
    }

    /// The engine's data directory (shared by all sessions in the process).
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// `ib_database_create()`. Returns the C `ib_bool_t` result.
    pub fn create_database(&self, name: &str) -> bool {
        let n = cstr(name);
        // SAFETY: engine started; we hold the engine lock.
        unsafe { sys::ib_database_create(n.as_ptr()) != 0 }
    }

    /// `ib_database_drop()`: drops the database and all its tables.
    pub fn drop_database(&self, name: &str) -> IbResult<()> {
        let n = cstr(name);
        // SAFETY: as above.
        IbErr::check(unsafe { sys::ib_database_drop(n.as_ptr()) })
    }

    /// `ib_trx_begin()`.
    pub fn begin(&self, level: TrxLevel) -> Trx<'_> {
        // SAFETY: as above.
        let ptr = unsafe { sys::ib_trx_begin(level as u32) };
        assert!(!ptr.is_null(), "ib_trx_begin returned NULL");
        Trx { ptr, _oracle: PhantomData }
    }

    /// `ib_table_schema_create()`. `name` is the full `db/table` name.
    /// `page_size` 0 means the default.
    pub fn table_schema(
        &self,
        name: &str,
        format: TableFormat,
        page_size: u64,
    ) -> IbResult<TableSchema<'_>> {
        let n = cstr(name);
        let mut ptr = ptr::null_mut();
        // SAFETY: as above; `ptr` is an out-parameter.
        IbErr::check(unsafe {
            sys::ib_table_schema_create(
                n.as_ptr(),
                &mut ptr,
                format as u32,
                page_size as _,
            )
        })?;
        Ok(TableSchema { ptr, _oracle: PhantomData })
    }

    /// Convenience: create a table in its own transaction
    /// (`ib_trx_begin` + `ib_schema_lock_exclusive` + `ib_table_create` +
    /// commit, or rollback on error). Returns the table id.
    pub fn create_table(&self, schema: &TableSchema<'_>) -> IbResult<u64> {
        let trx = self.begin(TrxLevel::RepeatableRead);
        trx.schema_lock_exclusive()?;
        match trx.create_table(schema) {
            Ok(id) => trx.commit().map(|()| id),
            Err(e) => {
                trx.rollback()?;
                Err(e)
            }
        }
    }

    /// Convenience: drop a table in its own transaction.
    pub fn drop_table(&self, name: &str) -> IbResult<()> {
        let trx = self.begin(TrxLevel::RepeatableRead);
        trx.schema_lock_exclusive()?;
        match trx.drop_table(name) {
            Ok(()) => trx.commit(),
            Err(e) => {
                trx.rollback()?;
                Err(e)
            }
        }
    }

    /// `ib_table_get_id()`.
    pub fn table_id(&self, name: &str) -> IbResult<u64> {
        let n = cstr(name);
        let mut id = 0;
        // SAFETY: as above.
        IbErr::check(unsafe { sys::ib_table_get_id(n.as_ptr(), &mut id) })?;
        Ok(id)
    }

    /// `ib_index_get_id()`: `table_id << 32 | index_id`.
    pub fn index_id(&self, table: &str, index: &str) -> IbResult<u64> {
        let t = cstr(table);
        let i = cstr(index);
        let mut id = 0;
        // SAFETY: as above.
        IbErr::check(unsafe {
            sys::ib_index_get_id(t.as_ptr(), i.as_ptr(), &mut id)
        })?;
        Ok(id)
    }

    /// Whether all of these transactions ([`Trx::as_raw`]) wait for a lock at
    /// this moment. The C API doesn't tell (`test_locks.c`).
    ///
    /// # Safety
    ///
    /// None of the transactions has ended.
    pub unsafe fn all_wait(&self, trxs: &[sys::ib_trx_t]) -> bool {
        // SAFETY: the transactions are open.
        unsafe {
            sys::innodb_oracle_all_wait(trxs.as_ptr(), trxs.len() as _) != 0
        }
    }

    /// The locks of a transaction ([`Trx::as_raw`]), or `None` if one of
    /// their pages was latched (`test_locks.c`).
    ///
    /// # Safety
    ///
    /// The transaction has not ended.
    pub unsafe fn locks(&self, trx: sys::ib_trx_t) -> Option<Vec<LockLine>> {
        let mut lines = Vec::<LockLine>::new();
        // SAFETY: the transaction is open, and `line` gets `lines`.
        let complete = unsafe {
            sys::innodb_oracle_locks(trx, lock_line, (&raw mut lines).cast())
        };
        (complete != 0).then_some(lines)
    }

    /// `ib_exec_ddl_sql()` with no arguments: runs the internal SQL
    /// procedure `sql` (values inline) in a background transaction under
    /// the exclusive dictionary latch. This is how 1.0.6 embedded writes
    /// rows of the constraint tables (`SYS_FOREIGN`, `SYS_FOREIGN_COLS`).
    ///
    /// The C library asserts that the procedure succeeds: a failing
    /// statement aborts the process.
    pub fn exec_ddl_sql(&self, sql: &str) -> IbResult<()> {
        let s = cstr(sql);
        // SAFETY: the engine is running and no argument is passed.
        IbErr::check(unsafe { sys::ib_exec_ddl_sql(s.as_ptr(), 0) })
    }

    /// Convenience: rename a table in its own transaction.
    pub fn rename_table(&self, old: &str, new: &str) -> IbResult<()> {
        let trx = self.begin(TrxLevel::RepeatableRead);
        trx.schema_lock_exclusive()?;
        match trx.rename_table(old, new) {
            Ok(()) => trx.commit(),
            Err(e) => {
                trx.rollback()?;
                Err(e)
            }
        }
    }

    /// `ib_table_truncate()`: removes every row (a new table id; the
    /// schema is kept). Returns the new table id.
    pub fn truncate_table(&self, name: &str) -> IbResult<u64> {
        let n = cstr(name);
        let mut id = 0;
        // SAFETY: as above; out-parameter.
        IbErr::check(unsafe { sys::ib_table_truncate(n.as_ptr(), &mut id) })?;
        Ok(id)
    }

    /// `ib_cfg_set()` for an integer/boolean variable (escape hatch; the
    /// configuration is process-global).
    pub fn cfg_set_int(&self, name: &str, value: u64) -> IbResult<()> {
        let n = cstr(name);
        // SAFETY: see cfg_set_ulint.
        IbErr::check(unsafe {
            sys::ib_cfg_set(n.as_ptr(), value as std::ffi::c_ulong)
        })
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        if self.keep_db {
            return;
        }
        // Best effort: if a test leaked a handle (mem::forget) this may fail.
        let _ = self.drop_database(&self.db.clone());
        // Upstream's fil_rmdir() calls rmdir() on the database name relative
        // to the *current directory* instead of the data directory (it
        // prints "Error removing directory"), so remove the now-empty
        // directory ourselves.
        let _ = std::fs::remove_dir(self.data_dir.join(&self.db));
    }
}

// ---------------------------------------------------------------------------
// Schemas.

/// `ib_tbl_sch_t`, deleted on drop.
pub struct TableSchema<'o> {
    ptr: sys::ib_tbl_sch_t,
    _oracle: PhantomData<&'o Oracle>,
}

impl<'o> TableSchema<'o> {
    /// `ib_table_schema_add_col()` with `client_type` 0.
    pub fn add_col(
        &mut self,
        name: &str,
        ty: ColType,
        attr: ColAttr,
        len: u64,
    ) -> IbResult<()> {
        self.add_col_ext(name, ty, attr, 0, len)
    }

    /// `ib_table_schema_add_col()`.
    pub fn add_col_ext(
        &mut self,
        name: &str,
        ty: ColType,
        attr: ColAttr,
        client_type: u16,
        len: u64,
    ) -> IbResult<()> {
        let n = cstr(name);
        // SAFETY: valid schema handle.
        IbErr::check(unsafe {
            sys::ib_table_schema_add_col(
                self.ptr,
                n.as_ptr(),
                ty as u32,
                attr.0,
                client_type,
                len as _,
            )
        })
    }

    /// `ib_table_schema_add_index()`. The index schema is owned by the
    /// table schema.
    pub fn add_index(&mut self, name: &str) -> IbResult<IndexSchema<'_>> {
        let n = cstr(name);
        let mut ptr = ptr::null_mut();
        // SAFETY: valid schema handle; out-parameter.
        IbErr::check(unsafe {
            sys::ib_table_schema_add_index(self.ptr, n.as_ptr(), &mut ptr)
        })?;
        Ok(IndexSchema { ptr, owned: false, _parent: PhantomData })
    }

    /// Raw handle, for calls not wrapped here.
    pub fn as_raw(&self) -> sys::ib_tbl_sch_t {
        self.ptr
    }
}

impl Drop for TableSchema<'_> {
    fn drop(&mut self) {
        // SAFETY: we own the schema.
        unsafe { sys::ib_table_schema_delete(self.ptr) }
    }
}

/// `ib_idx_sch_t`: either part of a [`TableSchema`] or created standalone by
/// [`Trx::index_schema`] (then deleted on drop).
pub struct IndexSchema<'a> {
    ptr: sys::ib_idx_sch_t,
    owned: bool,
    _parent: PhantomData<&'a mut ()>,
}

impl IndexSchema<'_> {
    /// `ib_index_schema_add_col()`; `prefix_len` 0 means the whole column.
    pub fn add_col(&mut self, name: &str, prefix_len: u64) -> IbResult<()> {
        let n = cstr(name);
        // SAFETY: valid index schema handle.
        IbErr::check(unsafe {
            sys::ib_index_schema_add_col(self.ptr, n.as_ptr(), prefix_len as _)
        })
    }

    /// `ib_index_schema_set_clustered()`.
    pub fn set_clustered(&mut self) -> IbResult<()> {
        // SAFETY: valid index schema handle.
        IbErr::check(unsafe { sys::ib_index_schema_set_clustered(self.ptr) })
    }

    /// `ib_index_schema_set_unique()`.
    pub fn set_unique(&mut self) -> IbResult<()> {
        // SAFETY: valid index schema handle.
        IbErr::check(unsafe { sys::ib_index_schema_set_unique(self.ptr) })
    }

    /// `ib_index_create()` (standalone index schemas only). Returns the
    /// index id.
    pub fn create(&mut self) -> IbResult<u64> {
        assert!(self.owned, "use Oracle::create_table for table indexes");
        let mut id = 0;
        // SAFETY: valid index schema handle; out-parameter.
        IbErr::check(unsafe { sys::ib_index_create(self.ptr, &mut id) })?;
        Ok(id)
    }
}

impl Drop for IndexSchema<'_> {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: we own the standalone index schema.
            unsafe { sys::ib_index_schema_delete(self.ptr) }
        }
    }
}

// ---------------------------------------------------------------------------
// Schema visits.

/// A table as [`Trx::table_schema_visit`] reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VisitedTable {
    pub name: String,
    /// `ib_tbl_fmt_t`.
    pub format: u32,
    pub page_size: u64,
    /// `table->n_cols`: includes the three system columns.
    pub n_cols: i32,
    /// The number of indexes, without a generated clustered index.
    pub n_indexes: i32,
    pub cols: Vec<VisitedCol>,
    /// The user-defined indexes (`n_user_defined_cols > 0`).
    pub indexes: Vec<VisitedIndex>,
}

/// A column as the table column visitor reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisitedCol {
    pub name: String,
    /// `col->mtype` (an `ib_col_type_t`, or `DATA_SYS` = 8).
    pub mtype: u32,
    pub len: u64,
    pub attr: ColAttr,
}

/// An index as the index visitor reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisitedIndex {
    pub name: String,
    /// `dict_index_is_clust`. (1.0.6 passes the unique flag in the
    /// `clustered` parameter position and vice versa; this is unswapped.)
    pub clustered: bool,
    pub unique: bool,
    /// `n_user_defined_cols`.
    pub n_cols: i32,
    /// `(column name, prefix length)` of the user-defined fields.
    pub cols: Vec<(String, u64)>,
}

/// # Safety
/// `arg` is the `VisitedTable` of `table_schema_visit`; `p` is NUL-terminated.
unsafe fn visited<'a>(arg: *mut c_void) -> &'a mut VisitedTable {
    // SAFETY: by the caller's contract.
    unsafe { &mut *(arg as *mut VisitedTable) }
}

/// # Safety
/// `p` is a NUL-terminated string.
unsafe fn owned_str(p: *const std::ffi::c_char) -> String {
    // SAFETY: by the caller's contract.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

// `ib_ulint_t` is `unsigned long`: 32 bits on some targets.
#[allow(clippy::unnecessary_cast)]
unsafe extern "C" fn visit_table(
    arg: *mut c_void,
    name: *const std::ffi::c_char,
    tbl_fmt: sys::ib_tbl_fmt_t,
    page_size: sys::ib_ulint_t,
    n_cols: c_int,
    n_indexes: c_int,
) -> c_int {
    // SAFETY: called by ib_table_schema_visit with our `arg`.
    let t = unsafe { visited(arg) };
    t.name = unsafe { owned_str(name) };
    t.format = tbl_fmt;
    t.page_size = page_size as u64;
    t.n_cols = n_cols;
    t.n_indexes = n_indexes;
    0
}

// `ib_ulint_t` is `unsigned long`: 32 bits on some targets.
#[allow(clippy::unnecessary_cast)]
unsafe extern "C" fn visit_table_col(
    arg: *mut c_void,
    name: *const std::ffi::c_char,
    col_type: sys::ib_col_type_t,
    len: sys::ib_ulint_t,
    attr: sys::ib_col_attr_t,
) -> c_int {
    // SAFETY: as above.
    let t = unsafe { visited(arg) };
    t.cols.push(VisitedCol {
        name: unsafe { owned_str(name) },
        mtype: col_type,
        len: len as u64,
        attr: ColAttr(attr),
    });
    0
}

unsafe extern "C" fn visit_index(
    arg: *mut c_void,
    name: *const std::ffi::c_char,
    // 1.0.6 passes dict_index_is_unique here ...
    first: sys::ib_bool_t,
    // ... and dict_index_is_clust here.
    second: sys::ib_bool_t,
    n_cols: c_int,
) -> c_int {
    // SAFETY: as above.
    let t = unsafe { visited(arg) };
    t.indexes.push(VisitedIndex {
        name: unsafe { owned_str(name) },
        clustered: second != 0,
        unique: first != 0,
        n_cols,
        cols: Vec::new(),
    });
    0
}

// `ib_ulint_t` is `unsigned long`: 32 bits on some targets.
#[allow(clippy::unnecessary_cast)]
unsafe extern "C" fn visit_index_col(
    arg: *mut c_void,
    name: *const std::ffi::c_char,
    prefix_len: sys::ib_ulint_t,
) -> c_int {
    // SAFETY: as above.
    let t = unsafe { visited(arg) };
    let name = unsafe { owned_str(name) };
    if let Some(i) = t.indexes.last_mut() {
        i.cols.push((name, prefix_len as u64));
    }
    0
}

/// A table lock, or one record of a record lock ([`Oracle::locks`]).
#[derive(Clone, Debug)]
pub struct LockLine {
    /// The address of the lock, which can have many records of a page.
    pub lock: usize,
    /// The name of the table, `db/table`.
    pub table: String,
    /// The name of the index of a record lock.
    pub index: Option<String>,
    /// `lock->type_mode`.
    pub type_mode: u32,
    /// The heap number of the record.
    pub heap_no: u64,
    /// Whether the record is delete-marked, and the fields that make it
    /// unique: no fields for the infimum and supremum. `None` if there is
    /// no such record.
    pub rec: Option<(bool, Vec<Option<Vec<u8>>>)>,
}

/// Adds a lock to the `Vec<LockLine>` that `arg` points to.
unsafe extern "C" fn lock_line(
    arg: *mut c_void,
    lock: *const c_void,
    table: *const std::ffi::c_char,
    index: *const std::ffi::c_char,
    type_mode: sys::ib_ulint_t,
    heap_no: sys::ib_ulint_t,
    key: *const u8,
    key_len: sys::ib_ulint_t,
) {
    let name = |p| {
        // SAFETY: a name of the dictionary, which ends with a zero.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    };
    let rec = (!key.is_null()).then(|| {
        // SAFETY: `key` has `key_len` bytes.
        let key = unsafe { std::slice::from_raw_parts(key, key_len as usize) };
        let mut fields = Vec::new();
        let mut rest = key.get(1..).unwrap_or_default();
        while let Some((&len, r)) = rest.split_first() {
            let len = if len == 255 { None } else { Some(len as usize) };
            let (field, r) = r.split_at(len.unwrap_or(0));
            fields.push(len.map(|_| field.to_vec()));
            rest = r;
        }
        (key.first() == Some(&1), fields)
    });
    let line = LockLine {
        lock: lock.addr(),
        table: name(table),
        index: (!index.is_null()).then(|| name(index)),
        type_mode: type_mode as u32,
        heap_no,
        rec,
    };
    // SAFETY: see `Oracle::locks`.
    unsafe { &mut *arg.cast::<Vec<LockLine>>() }.push(line);
}

// ---------------------------------------------------------------------------
// Transactions.

/// `ib_trx_t`. Rolled back on drop unless committed / rolled back.
pub struct Trx<'o> {
    ptr: sys::ib_trx_t,
    _oracle: PhantomData<&'o Oracle>,
}

impl<'o> Trx<'o> {
    /// `ib_trx_commit()` (also releases the schema lock and the handle).
    pub fn commit(self) -> IbResult<()> {
        let ptr = self.ptr;
        std::mem::forget(self);
        // SAFETY: valid trx; ownership passes to InnoDB, which frees it.
        IbErr::check(unsafe { sys::ib_trx_commit(ptr) })
    }

    /// `ib_trx_rollback()` (also releases the schema lock and the handle).
    pub fn rollback(self) -> IbResult<()> {
        let ptr = self.ptr;
        std::mem::forget(self);
        // SAFETY: as for commit.
        IbErr::check(unsafe { sys::ib_trx_rollback(ptr) })
    }

    /// `ib_trx_state()`.
    pub fn state(&self) -> TrxState {
        // SAFETY: valid trx.
        let raw = unsafe { sys::ib_trx_state(self.ptr) };
        match raw {
            sys::IB_TRX_NOT_STARTED => TrxState::NotStarted,
            sys::IB_TRX_ACTIVE => TrxState::Active,
            sys::IB_TRX_COMMITTED_IN_MEMORY => TrxState::CommittedInMemory,
            sys::IB_TRX_PREPARED => TrxState::Prepared,
            other => panic!("unknown ib_trx_state_t {other}"),
        }
    }

    /// `ib_schema_lock_exclusive()`; required for DDL.
    pub fn schema_lock_exclusive(&self) -> IbResult<()> {
        // SAFETY: valid trx.
        IbErr::check(unsafe { sys::ib_schema_lock_exclusive(self.ptr) })
    }

    /// `ib_schema_lock_shared()`.
    pub fn schema_lock_shared(&self) -> IbResult<()> {
        // SAFETY: valid trx.
        IbErr::check(unsafe { sys::ib_schema_lock_shared(self.ptr) })
    }

    /// `ib_schema_unlock()`.
    pub fn schema_unlock(&self) -> IbResult<()> {
        // SAFETY: valid trx.
        IbErr::check(unsafe { sys::ib_schema_unlock(self.ptr) })
    }

    /// `ib_table_schema_visit()` with every callback: the table as the C
    /// dictionary cache describes it. Needs
    /// [`Trx::schema_lock_exclusive`] first.
    pub fn table_schema_visit(&self, name: &str) -> IbResult<VisitedTable> {
        let n = cstr(name);
        let mut out = VisitedTable::default();
        let visitor = sys::ib_schema_visitor_t {
            version: sys::IB_SCHEMA_VISITOR_TABLE_AND_INDEX_COL,
            table: Some(visit_table),
            table_col: Some(visit_table_col),
            index: Some(visit_index),
            index_col: Some(visit_index_col),
        };
        // SAFETY: valid trx; the callbacks only write to `out`, which
        // outlives the call.
        IbErr::check(unsafe {
            sys::ib_table_schema_visit(
                self.ptr,
                n.as_ptr(),
                &visitor,
                &mut out as *mut VisitedTable as *mut c_void,
            )
        })?;
        Ok(out)
    }

    /// `ib_schema_tables_iterate()`: the names (`db/table`) of every
    /// table in the data dictionary, in dictionary order. Needs
    /// [`Trx::schema_lock_exclusive`] first (`DB_SCHEMA_NOT_LOCKED`
    /// otherwise, even with the shared lock).
    pub fn tables(&self) -> IbResult<Vec<String>> {
        unsafe extern "C" fn collect(
            arg: *mut c_void,
            name: *const std::ffi::c_char,
            len: std::ffi::c_int,
        ) -> std::ffi::c_int {
            // SAFETY: `arg` is the Vec below; `name` points to `len` bytes.
            unsafe {
                let out = &mut *(arg as *mut Vec<String>);
                let b = std::slice::from_raw_parts(
                    name as *const u8,
                    len as usize,
                );
                out.push(String::from_utf8_lossy(b).into_owned());
            }
            0
        }
        let mut out = Vec::<String>::new();
        // SAFETY: valid trx; the callback only appends to `out`, which
        // outlives the call.
        IbErr::check(unsafe {
            sys::ib_schema_tables_iterate(
                self.ptr,
                Some(collect),
                &mut out as *mut Vec<String> as *mut c_void,
            )
        })?;
        Ok(out)
    }

    /// `ib_trx_release()`: frees a transaction that InnoDB has already
    /// rolled back (after `DB_DEADLOCK`, or `DB_LOCK_WAIT_TIMEOUT` with
    /// `rollback_on_timeout`), as `ib_deadlock` does: its state is then
    /// no longer [`TrxState::Active`]. Use [`Trx::rollback`] for an active
    /// transaction (InnoDB asserts on releasing one).
    pub fn release(self) -> IbResult<()> {
        let ptr = self.ptr;
        std::mem::forget(self);
        // SAFETY: valid trx; ownership passes to InnoDB, which frees it.
        IbErr::check(unsafe { sys::ib_trx_release(ptr) })
    }

    /// `ib_table_create()`. Needs [`Trx::schema_lock_exclusive`] first.
    /// Returns the table id.
    pub fn create_table(&self, schema: &TableSchema<'_>) -> IbResult<u64> {
        let mut id = 0;
        // SAFETY: valid trx and schema; out-parameter.
        IbErr::check(unsafe {
            sys::ib_table_create(self.ptr, schema.ptr, &mut id)
        })?;
        Ok(id)
    }

    /// `ib_table_drop()`. Needs [`Trx::schema_lock_exclusive`] first.
    pub fn drop_table(&self, name: &str) -> IbResult<()> {
        let n = cstr(name);
        // SAFETY: valid trx.
        IbErr::check(unsafe { sys::ib_table_drop(self.ptr, n.as_ptr()) })
    }

    /// `ib_table_rename()`. Needs [`Trx::schema_lock_exclusive`] first.
    /// In 1.0.6 this also loads the table's foreign key constraints from
    /// `SYS_FOREIGN` into the cache (`dict_load_foreigns`).
    pub fn rename_table(&self, old: &str, new: &str) -> IbResult<()> {
        let (o, n) = (cstr(old), cstr(new));
        // SAFETY: valid trx.
        IbErr::check(unsafe {
            sys::ib_table_rename(self.ptr, o.as_ptr(), n.as_ptr())
        })
    }

    /// `ib_index_schema_create()`: a secondary index on an existing table;
    /// add columns, then call [`IndexSchema::create`] (needs the exclusive
    /// schema lock).
    pub fn index_schema(
        &self,
        index_name: &str,
        table_name: &str,
    ) -> IbResult<IndexSchema<'_>> {
        let i = cstr(index_name);
        let t = cstr(table_name);
        let mut ptr = ptr::null_mut();
        // SAFETY: valid trx; out-parameter.
        IbErr::check(unsafe {
            sys::ib_index_schema_create(
                self.ptr,
                i.as_ptr(),
                t.as_ptr(),
                &mut ptr,
            )
        })?;
        Ok(IndexSchema { ptr, owned: true, _parent: PhantomData })
    }

    /// `ib_cursor_open_table()` on the clustered index of `name`
    /// (`db/table`).
    pub fn open_table(&self, name: &str) -> IbResult<Cursor<'_>> {
        let n = cstr(name);
        let mut ptr = ptr::null_mut();
        // SAFETY: valid trx; out-parameter.
        IbErr::check(unsafe {
            sys::ib_cursor_open_table(n.as_ptr(), self.ptr, &mut ptr)
        })?;
        Ok(Cursor { ptr, _trx: PhantomData })
    }

    /// `ib_cursor_open_table_using_id()`.
    pub fn open_table_by_id(&self, table_id: u64) -> IbResult<Cursor<'_>> {
        let mut ptr = ptr::null_mut();
        // SAFETY: valid trx; out-parameter.
        IbErr::check(unsafe {
            sys::ib_cursor_open_table_using_id(table_id, self.ptr, &mut ptr)
        })?;
        Ok(Cursor { ptr, _trx: PhantomData })
    }

    /// `ib_savepoint_take()`.
    pub fn savepoint_take(&self, name: &[u8]) {
        // SAFETY: valid trx; InnoDB copies the name.
        unsafe {
            sys::ib_savepoint_take(
                self.ptr,
                name.as_ptr().cast(),
                name.len() as _,
            )
        }
    }

    /// `ib_savepoint_rollback()`.
    pub fn savepoint_rollback(&self, name: &[u8]) -> IbResult<()> {
        // SAFETY: valid trx.
        IbErr::check(unsafe {
            sys::ib_savepoint_rollback(
                self.ptr,
                name.as_ptr().cast(),
                name.len() as _,
            )
        })
    }

    /// `ib_savepoint_release()`.
    pub fn savepoint_release(&self, name: &[u8]) -> IbResult<()> {
        // SAFETY: valid trx.
        IbErr::check(unsafe {
            sys::ib_savepoint_release(
                self.ptr,
                name.as_ptr().cast(),
                name.len() as _,
            )
        })
    }

    /// Raw handle, for calls not wrapped here.
    pub fn as_raw(&self) -> sys::ib_trx_t {
        self.ptr
    }
}

impl Drop for Trx<'_> {
    fn drop(&mut self) {
        // SAFETY: we still own the trx.
        let _ = unsafe { sys::ib_trx_rollback(self.ptr) };
    }
}

// ---------------------------------------------------------------------------
// Cursors.

/// `ib_crsr_t`, closed on drop.
pub struct Cursor<'t> {
    ptr: sys::ib_crsr_t,
    _trx: PhantomData<&'t Trx<'t>>,
}

impl<'t> Cursor<'t> {
    fn tuple(&self, ptr: sys::ib_tpl_t) -> Tuple<'_> {
        assert!(!ptr.is_null(), "tuple create returned NULL");
        Tuple { ptr, _cursor: PhantomData }
    }

    /// `ib_clust_read_tuple_create()`: a full row of the clustered index.
    pub fn clust_read_tuple(&self) -> Tuple<'_> {
        // SAFETY: valid cursor.
        self.tuple(unsafe { sys::ib_clust_read_tuple_create(self.ptr) })
    }

    /// `ib_clust_search_tuple_create()`: a key of the clustered index.
    pub fn clust_search_tuple(&self) -> Tuple<'_> {
        // SAFETY: valid cursor.
        self.tuple(unsafe { sys::ib_clust_search_tuple_create(self.ptr) })
    }

    /// `ib_sec_read_tuple_create()`: a row of the cursor's index.
    pub fn sec_read_tuple(&self) -> Tuple<'_> {
        // SAFETY: valid cursor.
        self.tuple(unsafe { sys::ib_sec_read_tuple_create(self.ptr) })
    }

    /// `ib_sec_search_tuple_create()`: a key of the cursor's index.
    pub fn sec_search_tuple(&self) -> Tuple<'_> {
        // SAFETY: valid cursor.
        self.tuple(unsafe { sys::ib_sec_search_tuple_create(self.ptr) })
    }

    /// `ib_cursor_open_index_using_name()`: a new cursor on a secondary
    /// index of the same table, in the same transaction.
    pub fn open_index(&self, index_name: &str) -> IbResult<Cursor<'t>> {
        let n = cstr(index_name);
        let mut ptr = ptr::null_mut();
        // SAFETY: valid cursor; out-parameter.
        IbErr::check(unsafe {
            sys::ib_cursor_open_index_using_name(
                self.ptr,
                n.as_ptr(),
                &mut ptr,
            )
        })?;
        Ok(Cursor { ptr, _trx: PhantomData })
    }

    /// `ib_cursor_lock()`: lock the table.
    pub fn lock(&self, mode: LockMode) -> IbResult<()> {
        // SAFETY: valid cursor.
        IbErr::check(unsafe { sys::ib_cursor_lock(self.ptr, mode as u32) })
    }

    /// `ib_cursor_set_lock_mode()`: row lock mode for reads.
    pub fn set_lock_mode(&self, mode: LockMode) -> IbResult<()> {
        // SAFETY: valid cursor.
        IbErr::check(unsafe {
            sys::ib_cursor_set_lock_mode(self.ptr, mode as u32)
        })
    }

    /// `ib_cursor_set_match_mode()`.
    pub fn set_match_mode(&self, mode: MatchMode) {
        // SAFETY: valid cursor.
        unsafe { sys::ib_cursor_set_match_mode(self.ptr, mode as u32) }
    }

    /// `ib_cursor_set_cluster_access()`.
    pub fn set_cluster_access(&self) {
        // SAFETY: valid cursor.
        unsafe { sys::ib_cursor_set_cluster_access(self.ptr) }
    }

    /// `ib_cursor_insert_row()`.
    pub fn insert_row(&self, tuple: &Tuple<'_>) -> IbResult<()> {
        // SAFETY: valid cursor and tuple.
        IbErr::check(unsafe { sys::ib_cursor_insert_row(self.ptr, tuple.ptr) })
    }

    /// `ib_cursor_update_row()`: update the row the cursor is positioned on.
    pub fn update_row(
        &self,
        old: &Tuple<'_>,
        new: &Tuple<'_>,
    ) -> IbResult<()> {
        // SAFETY: valid cursor and tuples.
        IbErr::check(unsafe {
            sys::ib_cursor_update_row(self.ptr, old.ptr, new.ptr)
        })
    }

    /// `ib_cursor_delete_row()`: delete the row the cursor is positioned on.
    pub fn delete_row(&self) -> IbResult<()> {
        // SAFETY: valid cursor.
        IbErr::check(unsafe { sys::ib_cursor_delete_row(self.ptr) })
    }

    /// `ib_cursor_read_row()` into `tuple`.
    pub fn read_row(&self, tuple: &mut Tuple<'_>) -> IbResult<()> {
        // SAFETY: valid cursor and tuple.
        IbErr::check(unsafe { sys::ib_cursor_read_row(self.ptr, tuple.ptr) })
    }

    /// `ib_cursor_first()`.
    pub fn first(&self) -> IbResult<()> {
        // SAFETY: valid cursor.
        IbErr::check(unsafe { sys::ib_cursor_first(self.ptr) })
    }

    /// `ib_cursor_last()`.
    pub fn last(&self) -> IbResult<()> {
        // SAFETY: valid cursor.
        IbErr::check(unsafe { sys::ib_cursor_last(self.ptr) })
    }

    /// `ib_cursor_next()`.
    pub fn next(&self) -> IbResult<()> {
        // SAFETY: valid cursor.
        IbErr::check(unsafe { sys::ib_cursor_next(self.ptr) })
    }

    /// `ib_cursor_prev()`.
    pub fn prev(&self) -> IbResult<()> {
        // SAFETY: valid cursor.
        IbErr::check(unsafe { sys::ib_cursor_prev(self.ptr) })
    }

    /// `ib_cursor_moveto()`. On success returns the C `result` out-value:
    /// 0 if positioned on an exact match, otherwise the comparison of the
    /// row the cursor landed on relative to the key (e.g. -1).
    ///
    /// Note that InnoDB may return an error (e.g. `DB_RECORD_NOT_FOUND`)
    /// *and* a meaningful `result`; use [`Cursor::moveto_raw`] to get both.
    pub fn moveto(&self, key: &Tuple<'_>, mode: SearchMode) -> IbResult<i32> {
        let (err, res) = self.moveto_raw(key, mode);
        err.map(|()| res)
    }

    /// `ib_cursor_moveto()` returning both the error code and `result`.
    pub fn moveto_raw(
        &self,
        key: &Tuple<'_>,
        mode: SearchMode,
    ) -> (IbResult<()>, i32) {
        let mut res: c_int = !0;
        // SAFETY: valid cursor and tuple; out-parameter.
        let err = unsafe {
            sys::ib_cursor_moveto(self.ptr, key.ptr, mode as u32, &mut res)
        };
        (IbErr::check(err), res)
    }

    /// `ib_cursor_reset()`.
    pub fn reset(&self) -> IbResult<()> {
        // SAFETY: valid cursor.
        IbErr::check(unsafe { sys::ib_cursor_reset(self.ptr) })
    }

    /// `ib_cursor_is_positioned()`.
    pub fn is_positioned(&self) -> bool {
        // SAFETY: valid cursor.
        unsafe { sys::ib_cursor_is_positioned(self.ptr) != 0 }
    }

    /// `ib_cursor_close()`, returning its result (drop also closes).
    pub fn close(self) -> IbResult<()> {
        let ptr = self.ptr;
        std::mem::forget(self);
        // SAFETY: we own the cursor.
        IbErr::check(unsafe { sys::ib_cursor_close(ptr) })
    }

    /// Raw handle, for calls not wrapped here.
    pub fn as_raw(&self) -> sys::ib_crsr_t {
        self.ptr
    }
}

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        // SAFETY: we own the cursor.
        let _ = unsafe { sys::ib_cursor_close(self.ptr) };
    }
}

// ---------------------------------------------------------------------------
// Tuples.

/// `ib_tpl_t`, deleted on drop. Column numbers are 0-based user columns.
pub struct Tuple<'c> {
    ptr: sys::ib_tpl_t,
    _cursor: PhantomData<&'c Cursor<'c>>,
}

impl Tuple<'_> {
    /// `ib_col_set_value()` with raw bytes (VARCHAR, CHAR, BINARY, BLOB, or
    /// the native-endian bytes of an INT/FLOAT/DOUBLE).
    pub fn set_bytes(&mut self, col: usize, value: &[u8]) -> IbResult<()> {
        // A dangling-but-non-null pointer for empty values.
        let p = if value.is_empty() { b"".as_ptr() } else { value.as_ptr() };
        // SAFETY: valid tuple; InnoDB copies the value.
        IbErr::check(unsafe {
            sys::ib_col_set_value(
                self.ptr,
                col as _,
                p.cast::<c_void>(),
                value.len() as _,
            )
        })
    }

    /// Set `col` to a string (VARCHAR / CHAR / BLOB).
    pub fn set_str(&mut self, col: usize, value: &str) -> IbResult<()> {
        self.set_bytes(col, value.as_bytes())
    }

    /// Set `col` to SQL NULL (`ib_col_set_value(.., NULL, IB_SQL_NULL)`).
    pub fn set_null(&mut self, col: usize) -> IbResult<()> {
        // SAFETY: valid tuple; NULL with IB_SQL_NULL length is how the API
        // spells SQL NULL.
        IbErr::check(unsafe {
            sys::ib_col_set_value(
                self.ptr,
                col as _,
                ptr::null(),
                sys::IB_SQL_NULL as _,
            )
        })
    }

    /// `ib_tuple_write_i8()`.
    pub fn write_i8(&mut self, col: usize, v: i8) -> IbResult<()> {
        // SAFETY: valid tuple.
        IbErr::check(unsafe {
            sys::ib_tuple_write_i8(self.ptr, col as c_int, v)
        })
    }
    /// `ib_tuple_write_u8()`.
    pub fn write_u8(&mut self, col: usize, v: u8) -> IbResult<()> {
        // SAFETY: valid tuple.
        IbErr::check(unsafe {
            sys::ib_tuple_write_u8(self.ptr, col as c_int, v)
        })
    }
    /// `ib_tuple_write_i16()`.
    pub fn write_i16(&mut self, col: usize, v: i16) -> IbResult<()> {
        // SAFETY: valid tuple.
        IbErr::check(unsafe {
            sys::ib_tuple_write_i16(self.ptr, col as c_int, v)
        })
    }
    /// `ib_tuple_write_u16()`.
    pub fn write_u16(&mut self, col: usize, v: u16) -> IbResult<()> {
        // SAFETY: valid tuple.
        IbErr::check(unsafe {
            sys::ib_tuple_write_u16(self.ptr, col as c_int, v)
        })
    }
    /// `ib_tuple_write_i32()`.
    pub fn write_i32(&mut self, col: usize, v: i32) -> IbResult<()> {
        // SAFETY: valid tuple.
        IbErr::check(unsafe {
            sys::ib_tuple_write_i32(self.ptr, col as c_int, v)
        })
    }
    /// `ib_tuple_write_u32()`.
    pub fn write_u32(&mut self, col: usize, v: u32) -> IbResult<()> {
        // SAFETY: valid tuple.
        IbErr::check(unsafe {
            sys::ib_tuple_write_u32(self.ptr, col as c_int, v)
        })
    }
    /// `ib_tuple_write_i64()`.
    pub fn write_i64(&mut self, col: usize, v: i64) -> IbResult<()> {
        // SAFETY: valid tuple.
        IbErr::check(unsafe {
            sys::ib_tuple_write_i64(self.ptr, col as c_int, v)
        })
    }
    /// `ib_tuple_write_u64()`.
    pub fn write_u64(&mut self, col: usize, v: u64) -> IbResult<()> {
        // SAFETY: valid tuple.
        IbErr::check(unsafe {
            sys::ib_tuple_write_u64(self.ptr, col as c_int, v)
        })
    }

    /// `ib_tuple_read_i8()`.
    pub fn read_i8(&self, col: usize) -> IbResult<i8> {
        let mut v = 0;
        // SAFETY: valid tuple; out-parameter.
        IbErr::check(unsafe {
            sys::ib_tuple_read_i8(self.ptr, col as _, &mut v)
        })
        .map(|()| v)
    }
    /// `ib_tuple_read_u8()`.
    pub fn read_u8(&self, col: usize) -> IbResult<u8> {
        let mut v = 0;
        // SAFETY: valid tuple; out-parameter.
        IbErr::check(unsafe {
            sys::ib_tuple_read_u8(self.ptr, col as _, &mut v)
        })
        .map(|()| v)
    }
    /// `ib_tuple_read_i16()`.
    pub fn read_i16(&self, col: usize) -> IbResult<i16> {
        let mut v = 0;
        // SAFETY: valid tuple; out-parameter.
        IbErr::check(unsafe {
            sys::ib_tuple_read_i16(self.ptr, col as _, &mut v)
        })
        .map(|()| v)
    }
    /// `ib_tuple_read_u16()`.
    pub fn read_u16(&self, col: usize) -> IbResult<u16> {
        let mut v = 0;
        // SAFETY: valid tuple; out-parameter.
        IbErr::check(unsafe {
            sys::ib_tuple_read_u16(self.ptr, col as _, &mut v)
        })
        .map(|()| v)
    }
    /// `ib_tuple_read_i32()`.
    pub fn read_i32(&self, col: usize) -> IbResult<i32> {
        let mut v = 0;
        // SAFETY: valid tuple; out-parameter.
        IbErr::check(unsafe {
            sys::ib_tuple_read_i32(self.ptr, col as _, &mut v)
        })
        .map(|()| v)
    }
    /// `ib_tuple_read_u32()`.
    pub fn read_u32(&self, col: usize) -> IbResult<u32> {
        let mut v = 0;
        // SAFETY: valid tuple; out-parameter.
        IbErr::check(unsafe {
            sys::ib_tuple_read_u32(self.ptr, col as _, &mut v)
        })
        .map(|()| v)
    }
    /// `ib_tuple_read_i64()`.
    pub fn read_i64(&self, col: usize) -> IbResult<i64> {
        let mut v = 0;
        // SAFETY: valid tuple; out-parameter.
        IbErr::check(unsafe {
            sys::ib_tuple_read_i64(self.ptr, col as _, &mut v)
        })
        .map(|()| v)
    }
    /// `ib_tuple_read_u64()`.
    pub fn read_u64(&self, col: usize) -> IbResult<u64> {
        let mut v = 0;
        // SAFETY: valid tuple; out-parameter.
        IbErr::check(unsafe {
            sys::ib_tuple_read_u64(self.ptr, col as _, &mut v)
        })
        .map(|()| v)
    }

    /// `ib_col_get_len()`: value length, [`SQL_NULL`] for NULL.
    pub fn col_len(&self, col: usize) -> u64 {
        // SAFETY: valid tuple.
        unsafe { sys::ib_col_get_len(self.ptr, col as _) as u64 }
    }

    /// `ib_col_get_meta()`.
    pub fn col_meta(&self, col: usize) -> ColMeta {
        // SAFETY: plain C struct, all-zero is valid.
        let mut m: sys::ib_col_meta_t = unsafe { std::mem::zeroed() };
        // SAFETY: valid tuple; out-parameter.
        let data_len =
            unsafe { sys::ib_col_get_meta(self.ptr, col as _, &mut m) } as u64;
        ColMeta {
            col_type: ColType::from_raw(m.type_),
            attr: ColAttr(m.attr),
            type_len: m.type_len,
            client_type: m.client_type,
            data_len,
        }
    }

    /// The column's bytes (`ib_col_get_value()` + `ib_col_get_len()`), or
    /// `None` for SQL NULL. Works for any column type.
    pub fn get_bytes(&self, col: usize) -> Option<Vec<u8>> {
        let len = self.col_len(col);
        if len == SQL_NULL {
            return None;
        }
        // SAFETY: valid tuple; the value is `len` bytes owned by the tuple.
        unsafe {
            let p = sys::ib_col_get_value(self.ptr, col as _);
            if p.is_null() {
                return None;
            }
            Some(
                std::slice::from_raw_parts(p.cast::<u8>(), len as usize)
                    .to_vec(),
            )
        }
    }

    /// [`Tuple::get_bytes`] decoded as UTF-8 (lossy).
    pub fn get_string(&self, col: usize) -> Option<String> {
        self.get_bytes(col).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    /// `ib_tuple_clear()`: reset all fields, ready for reuse.
    pub fn clear(&mut self) {
        // SAFETY: valid tuple; ib_tuple_clear may return a new pointer.
        let p = unsafe { sys::ib_tuple_clear(self.ptr) };
        assert!(!p.is_null(), "ib_tuple_clear returned NULL");
        self.ptr = p;
    }

    /// `ib_tuple_copy(self, src)`.
    pub fn copy_from(&mut self, src: &Tuple<'_>) -> IbResult<()> {
        // SAFETY: valid tuples.
        IbErr::check(unsafe { sys::ib_tuple_copy(self.ptr, src.ptr) })
    }

    /// `ib_tuple_get_n_cols()`.
    pub fn n_cols(&self) -> usize {
        // SAFETY: valid tuple.
        unsafe { sys::ib_tuple_get_n_cols(self.ptr) as usize }
    }

    /// `ib_tuple_get_n_user_cols()`.
    pub fn n_user_cols(&self) -> usize {
        // SAFETY: valid tuple.
        unsafe { sys::ib_tuple_get_n_user_cols(self.ptr) as usize }
    }

    /// Raw handle, for calls not wrapped here.
    pub fn as_raw(&self) -> sys::ib_tpl_t {
        self.ptr
    }
}

impl Drop for Tuple<'_> {
    fn drop(&mut self) {
        // SAFETY: we own the tuple.
        unsafe { sys::ib_tuple_delete(self.ptr) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_have_upstream_values() {
        assert_eq!(IbErr::Success.raw(), 10);
        assert_eq!(IbErr::Error.raw(), 11);
        assert_eq!(IbErr::DuplicateKey.raw(), 18);
        assert_eq!(IbErr::TableNotFound.raw(), 31);
        assert_eq!(IbErr::TableIsBeingUsed.raw(), 33);
        assert_eq!(IbErr::Fatal.raw(), 50);
        assert_eq!(IbErr::Fail.raw(), 1000);
        assert_eq!(IbErr::RecordNotFound.raw(), 1500);
        assert_eq!(IbErr::EndOfIndex.raw(), 1501);
        assert_eq!(IbErr::SchemaError.raw(), 2000);
        assert_eq!(IbErr::InvalidInput.raw(), 2005);
        assert_eq!(IbErr::from_raw(18), Some(IbErr::DuplicateKey));
        assert_eq!(IbErr::from_raw(9), None);
        assert_eq!(IbErr::DuplicateKey.name(), "DB_DUPLICATE_KEY");
    }
}
