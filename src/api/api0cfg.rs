//! Configuration variables: `ib_cfg_*` (`api/api0cfg.c` in 1.0.6).
//!
//! [`Config`] holds the 36 variables of 1.0.6 and four extensions, with
//! their types, defaults (the values in effect after `ib_init`) and
//! validation rules. It is a
//! plain value: `Config::new()` is `ib_init` + `ib_cfg_init`, setting
//! variables before [`crate::api::Engine::startup`] is `ib_cfg_set`, and
//! the engine keeps the config afterwards so that variables marked
//! read-only-after-startup reject changes with `DB_READONLY`.
//!
//! Sizes are in **bytes**, as in the C API.
//!
//! The extensions can't be changed after the startup. [`Config::get_all`]
//! doesn't list them, because programs written for 1.0.6 may rely on the 36
//! names.
//!
//! [`page_format`] is the page format of new indexes: `plain` (the default),
//! `prefix` or `truncated`. 1.0.6 can't read the last two.
//! `INNODB_PAGE_FORMAT` in the environment overrides it, for tests and
//! benchmarks.
//!
//! `buffer_pool_impl` is the kind of buffer pool: `auto` (the default),
//! `hash`, `vmcache` or `array`. `INNODB_POOL_IMPL` in the environment
//! overrides it. `buffer_pool_size_max` is the largest size that
//! [`Engine::resize_buffer_pool`] can give the pool. It is
//! `buffer_pool_size` if it isn't set, and it can't be smaller.
//!
//! `io_backend` is how files are read and written: `std` (the default), or
//! `io_uring`, which falls back to `std` where it can't be used.
//! `INNODB_IO_BACKEND` in the environment overrides it.
//!
//! `read_ahead` is how pages are read before anybody asks for them: `tree`
//! (the default), which looks up the next leaves of a scan in the index and
//! does what `linear` does, `linear`, as in 1.0.6, or `off`.
//! `INNODB_READ_AHEAD` in the environment overrides it.
//!
//! `scan_pages` is whether a scan that reads from the disk with `tree` has
//! pages of its own in the buffer pool: `own` (the default), where it gives
//! back its oldest page first, and not one of the others, `counted`, where such
//! a page stays if it is used more often than others, or `off`.
//! `INNODB_SCAN_PAGES` in the environment overrides it.
//!
//! [`Engine::resize_buffer_pool`]: super::Engine::resize_buffer_pool
//! [`page_format`]: crate::srv::PageFormat

use std::fmt;

use super::{CfgType, DbErr, Error, INNODB_VERSION_STR, Result};
use crate::{
    buf::pool::{PoolImpl, ReadAhead, ScanMode},
    os::os0io::IoBackendKind,
    srv::{PageFormat, srv0conf::MIN_BUFFER_POOL_SIZE},
};

/// Callback stored in a `IB_CFG_CB` variable (`ib_cb_t`).
pub type CfgCallback = fn();

/// A configuration value. The variant must match the variable's
/// [`CfgType`]. Equality compares callbacks by presence only (function
/// addresses are not meaningful).
#[derive(Clone)]
pub enum CfgValue {
    /// `IB_CFG_IBOOL`
    Bool(bool),
    /// `IB_CFG_ULINT`
    Ulint(u64),
    /// `IB_CFG_ULONG`
    Ulong(u64),
    /// `IB_CFG_TEXT`
    Text(String),
    /// `IB_CFG_CB` (`None` is the C NULL pointer)
    Callback(Option<CfgCallback>),
}

impl fmt::Debug for CfgValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CfgValue::Bool(v) => write!(f, "Bool({v})"),
            CfgValue::Ulint(v) => write!(f, "Ulint({v})"),
            CfgValue::Ulong(v) => write!(f, "Ulong({v})"),
            CfgValue::Text(v) => write!(f, "Text({v:?})"),
            CfgValue::Callback(v) => {
                write!(
                    f,
                    "Callback({})",
                    if v.is_some() { "set" } else { "NULL" }
                )
            }
        }
    }
}

impl PartialEq for CfgValue {
    fn eq(&self, other: &CfgValue) -> bool {
        use CfgValue::*;
        match (self, other) {
            (Bool(a), Bool(b)) => a == b,
            (Ulint(a), Ulint(b)) | (Ulong(a), Ulong(b)) => a == b,
            (Text(a), Text(b)) => a == b,
            (Callback(a), Callback(b)) => a.is_some() == b.is_some(),
            _ => false,
        }
    }
}

impl Eq for CfgValue {}

impl CfgValue {
    fn cfg_type(&self) -> CfgType {
        match self {
            CfgValue::Bool(_) => CfgType::Ibool,
            CfgValue::Ulint(_) => CfgType::Ulint,
            CfgValue::Ulong(_) => CfgType::Ulong,
            CfgValue::Text(_) => CfgType::Text,
            CfgValue::Callback(_) => CfgType::Cb,
        }
    }
}

/// When a variable may be changed (`IB_CFG_FLAG_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CfgFlag {
    /// Settable at any time.
    None,
    /// `READONLY_AFTER_STARTUP`.
    ReadonlyAfterStartup,
    /// `READONLY`: never settable.
    Readonly,
}

#[derive(Debug, Clone, Copy)]
enum Check {
    None,
    Range(u64, u64),
    DataFilePath,
    DirWithSlash,
    NonEmpty,
    FileFormat,
    FlushMethod,
    PageFormat,
    PoolImpl,
    IoBackend,
    ReadAhead,
    ScanPages,
}

struct CfgDef {
    name: &'static str,
    ty: CfgType,
    flag: CfgFlag,
    check: Check,
    default: fn() -> CfgValue,
}

const K: u64 = 1024;
const M: u64 = 1024 * 1024;
const RO_AFTER: CfgFlag = CfgFlag::ReadonlyAfterStartup;
const ANY: CfgFlag = CfgFlag::None;

macro_rules! def {
    ($name:expr, $ty:ident, $flag:expr, $check:expr, $default:expr) => {
        CfgDef {
            name: $name,
            ty: CfgType::$ty,
            flag: $flag,
            check: $check,
            default: || $default,
        }
    };
}

fn text(s: &str) -> CfgValue {
    CfgValue::Text(s.to_owned())
}

/// The number of variables of 1.0.6.
const N_1_0_6: usize = 36;

/// The variables of 1.0.6 in its table order, then the extensions.
static DEFS: [CfgDef; N_1_0_6 + 6] = [
    def!(
        "adaptive_hash_index",
        Ibool,
        RO_AFTER,
        Check::None,
        CfgValue::Bool(false)
    ),
    def!(
        "adaptive_flushing",
        Ibool,
        RO_AFTER,
        Check::None,
        CfgValue::Bool(true)
    ),
    def!(
        "additional_mem_pool_size",
        Ulint,
        RO_AFTER,
        Check::Range(512 * K, u64::MAX),
        CfgValue::Ulint(4 * M)
    ),
    def!(
        "autoextend_increment",
        Ulong,
        ANY,
        Check::Range(1, 1000),
        CfgValue::Ulong(8)
    ),
    def!(
        "buffer_pool_size",
        Ulint,
        RO_AFTER,
        Check::Range(MIN_BUFFER_POOL_SIZE, u64::MAX),
        CfgValue::Ulint(8 * M)
    ),
    def!("checksums", Ibool, RO_AFTER, Check::None, CfgValue::Bool(true)),
    def!(
        "data_file_path",
        Text,
        RO_AFTER,
        Check::DataFilePath,
        text("ibdata1:32M:autoextend")
    ),
    def!("data_home_dir", Text, RO_AFTER, Check::DirWithSlash, text("./")),
    def!("doublewrite", Ibool, RO_AFTER, Check::None, CfgValue::Bool(true)),
    def!("file_format", Text, ANY, Check::FileFormat, text("Antelope")),
    def!(
        "file_io_threads",
        Ulint,
        RO_AFTER,
        Check::Range(4, 64),
        CfgValue::Ulint(4)
    ),
    def!("file_per_table", Ibool, ANY, Check::None, CfgValue::Bool(true)),
    def!(
        "flush_log_at_trx_commit",
        Ulong,
        ANY,
        Check::Range(0, 2),
        CfgValue::Ulong(1)
    ),
    def!("flush_method", Text, RO_AFTER, Check::FlushMethod, text("fsync")),
    def!(
        "force_recovery",
        Ulint,
        RO_AFTER,
        Check::Range(0, 6),
        CfgValue::Ulint(0)
    ),
    def!(
        "io_capacity",
        Ulong,
        ANY,
        Check::Range(100, 1_000_000),
        CfgValue::Ulong(200)
    ),
    def!(
        "lock_wait_timeout",
        Ulint,
        ANY,
        Check::Range(1, 1 << 30),
        CfgValue::Ulint(60)
    ),
    def!(
        "log_buffer_size",
        Ulint,
        RO_AFTER,
        Check::Range(256 * K, u64::MAX),
        CfgValue::Ulint(384 * K)
    ),
    def!(
        "log_file_size",
        Ulint,
        RO_AFTER,
        Check::Range(M, u64::MAX),
        CfgValue::Ulint(16 * M)
    ),
    def!(
        "log_files_in_group",
        Ulint,
        RO_AFTER,
        Check::Range(2, 100),
        CfgValue::Ulint(2)
    ),
    def!("log_group_home_dir", Text, RO_AFTER, Check::NonEmpty, text(".")),
    def!(
        "max_dirty_pages_pct",
        Ulong,
        ANY,
        Check::Range(0, 100),
        CfgValue::Ulong(75)
    ),
    def!("max_purge_lag", Ulong, ANY, Check::None, CfgValue::Ulong(0)),
    def!(
        "lru_old_blocks_pct",
        Ulint,
        ANY,
        Check::Range(5, 95),
        CfgValue::Ulint(37)
    ),
    def!(
        "lru_block_access_recency",
        Ulint,
        ANY,
        Check::Range(0, 0xFFFF_FFFF),
        CfgValue::Ulint(0)
    ),
    def!(
        "open_files",
        Ulint,
        RO_AFTER,
        Check::Range(10, u64::MAX),
        CfgValue::Ulint(300)
    ),
    def!(
        "read_io_threads",
        Ulint,
        RO_AFTER,
        Check::Range(1, 64),
        CfgValue::Ulint(4)
    ),
    def!(
        "write_io_threads",
        Ulint,
        RO_AFTER,
        Check::Range(1, 64),
        CfgValue::Ulint(4)
    ),
    def!("pre_rollback_hook", Cb, ANY, Check::None, CfgValue::Callback(None)),
    def!("print_verbose_log", Ibool, ANY, Check::None, CfgValue::Bool(true)),
    def!("rollback_on_timeout", Ibool, ANY, Check::None, CfgValue::Bool(true)),
    def!(
        "stats_sample_pages",
        Ulint,
        ANY,
        Check::Range(1, u64::MAX),
        CfgValue::Ulint(8)
    ),
    def!("status_file", Ibool, ANY, Check::None, CfgValue::Bool(false)),
    def!("sync_spin_loops", Ulong, ANY, Check::None, CfgValue::Ulong(30)),
    def!("use_sys_malloc", Ibool, ANY, Check::None, CfgValue::Bool(false)),
    def!(
        "version",
        Text,
        CfgFlag::Readonly,
        Check::None,
        text(INNODB_VERSION_STR)
    ),
    def!("page_format", Text, RO_AFTER, Check::PageFormat, text("plain")),
    def!("buffer_pool_impl", Text, RO_AFTER, Check::PoolImpl, text("auto")),
    // 0: not set, so the value of buffer_pool_size.
    def!(
        "buffer_pool_size_max",
        Ulint,
        RO_AFTER,
        Check::Range(MIN_BUFFER_POOL_SIZE, u64::MAX),
        CfgValue::Ulint(0)
    ),
    def!("io_backend", Text, RO_AFTER, Check::IoBackend, text("std")),
    def!("read_ahead", Text, RO_AFTER, Check::ReadAhead, text("tree")),
    def!("scan_pages", Text, RO_AFTER, Check::ScanPages, text("own")),
];

/// The kind of buffer pool called `s` (`buffer_pool_impl`), if any. `vm` is
/// another name of `vmcache`.
pub(super) fn pool_impl(s: &str) -> Option<PoolImpl> {
    Some(match s {
        "auto" => PoolImpl::Auto,
        "hash" => PoolImpl::Hash,
        "vmcache" | "vm" => PoolImpl::VmCache,
        "array" => PoolImpl::Array,
        _ => return None,
    })
}

/// Names accepted by `file_format`, indexed by format id.
pub const FILE_FORMATS: [&str; 2] = ["Antelope", "Barracuda"];

/// `trx_sys_file_format_name_to_id`: the id of a file format given by
/// (case-insensitive) name or by its id in decimal (`"1"` is Barracuda),
/// `None` if there is no such format.
pub fn file_format_id(name: &str) -> Option<usize> {
    // strtoul: leading white space and a sign, then the digits; the whole
    // string must be consumed for the id form.
    let t = name.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'+') => (false, &t[1..]),
        Some(b'-') => (true, &t[1..]),
        _ => (false, t),
    };
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        let id = digits.parse::<u64>().unwrap_or(u64::MAX);
        let id = if neg { id.wrapping_neg() } else { id };
        return usize::try_from(id).ok().filter(|i| *i < FILE_FORMATS.len());
    }
    FILE_FORMATS.iter().position(|f| f.eq_ignore_ascii_case(name))
}

const FLUSH_METHODS: [&str; 5] =
    ["fsync", "O_DSYNC", "O_DIRECT", "littlesync", "nosync"];

/// Simplified `srv_parse_data_file_paths_and_sizes`: `;`-separated
/// `name:size[K|M|G]` entries; the last may end in `:autoextend` with an
/// optional `:max:size`.
fn data_file_path_ok(s: &str) -> bool {
    fn size_ok(s: &str) -> bool {
        let digits = s.trim_end_matches(['K', 'k', 'M', 'm', 'G', 'g']);
        !digits.is_empty()
            && s.len() - digits.len() <= 1
            && digits.bytes().all(|b| b.is_ascii_digit())
    }
    let files: Vec<&str> = s.split(';').collect();
    let n = files.len();
    files.iter().enumerate().all(|(i, f)| {
        let parts: Vec<&str> = f.split(':').collect();
        let last = i + 1 == n;
        match parts.as_slice() {
            [name, size] => !name.is_empty() && size_ok(size),
            [name, size, "autoextend"] => {
                last && !name.is_empty() && size_ok(size)
            }
            [name, size, "autoextend", "max", max] => {
                last && !name.is_empty() && size_ok(size) && size_ok(max)
            }
            _ => false,
        }
    })
}

fn def(name: &str) -> Result<&'static CfgDef> {
    DEFS.iter().find(|d| d.name.eq_ignore_ascii_case(name)).ok_or_else(|| {
        Error::with_context(
            DbErr::NotFound,
            format!("no config variable {name:?}"),
        )
    })
}

/// The configuration table (`ib_cfg_*`).
#[derive(Debug, Clone)]
pub struct Config {
    values: Vec<CfgValue>,
    started: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config::new()
    }
}

impl Config {
    /// `ib_init` + `ib_cfg_init`: every variable at its 1.0.6 default.
    pub fn new() -> Config {
        Config {
            values: DEFS.iter().map(|d| (d.default)()).collect(),
            started: false,
        }
    }

    /// Marks the config as belonging to a started engine: variables
    /// flagged read-only-after-startup now reject `set`.
    pub(crate) fn mark_started(&mut self) {
        // The maximum stays when the size changes.
        let max = self.get("buffer_pool_size_max").expect("in table");
        self.store("buffer_pool_size_max", max);
        self.started = true;
    }

    /// The buffer pool has been resized to `bytes`.
    pub(super) fn set_resized(&mut self, bytes: u64) {
        self.store("buffer_pool_size", CfgValue::Ulint(bytes));
    }

    /// `ib_cfg_get_all`: the 36 names of 1.0.6 in table order.
    pub fn get_all() -> Vec<&'static str> {
        DEFS[..N_1_0_6].iter().map(|d| d.name).collect()
    }

    /// The name of the variable `name` as it is in the table.
    /// `DB_NOT_FOUND` for an unknown name.
    pub fn var_get_name(name: &str) -> Result<&'static str> {
        Ok(def(name)?.name)
    }

    /// `ib_cfg_var_get_type`. `DB_NOT_FOUND` for an unknown name
    /// (lookup is case-insensitive).
    pub fn var_get_type(name: &str) -> Result<CfgType> {
        Ok(def(name)?.ty)
    }

    /// When the variable may be set. `DB_NOT_FOUND` for an unknown name.
    pub fn var_get_flag(name: &str) -> Result<CfgFlag> {
        Ok(def(name)?.flag)
    }

    /// `ib_cfg_get`. Note that `adaptive_hash_index` reports whether the
    /// adaptive hash index is *disabled*, as in 1.0.6. Once the engine
    /// started, the variables that 1.0.6's startup converts in place
    /// report the converted value: `log_file_size` and `log_buffer_size`
    /// in pages, `file_io_threads` as `2 + read_io_threads +
    /// write_io_threads`.
    pub fn get(&self, name: &str) -> Result<CfgValue> {
        let d = def(name)?;
        let v = self.value(d.name);
        if d.name == "buffer_pool_size_max" && v == CfgValue::Ulint(0) {
            return Ok(self.value("buffer_pool_size"));
        }
        if !self.started {
            return Ok(v);
        }
        let page = crate::innodb::innodb0types::UNIV_PAGE_SIZE as u64;
        Ok(match (d.name, v) {
            ("log_file_size" | "log_buffer_size", CfgValue::Ulint(n)) => {
                CfgValue::Ulint(n / page)
            }
            ("file_io_threads", CfgValue::Ulint(_)) => {
                let n = |k| match self.value(k) {
                    CfgValue::Ulint(n) => n,
                    _ => 0,
                };
                CfgValue::Ulint(
                    2 + n("read_io_threads") + n("write_io_threads"),
                )
            }
            (_, v) => v,
        })
    }

    /// The stored value of the variable named exactly `name`.
    fn value(&self, name: &str) -> CfgValue {
        let i = DEFS.iter().position(|x| x.name == name).expect("in table");
        self.values[i].clone()
    }

    /// Stores `v` as the variable named exactly `name`, without any check.
    fn store(&mut self, name: &str, v: CfgValue) {
        let i = DEFS.iter().position(|x| x.name == name).expect("in table");
        self.values[i] = v;
    }

    /// The configured value of `name` as set, without the post-startup
    /// conversions of [`Self::get`].
    pub(crate) fn get_raw(&self, name: &str) -> Result<CfgValue> {
        Ok(self.value(def(name)?.name))
    }

    /// `ib_cfg_set`.
    ///
    /// Errors: `DB_NOT_FOUND` (unknown name), `DB_READONLY` (`version`, or
    /// a read-only-after-startup variable once the engine started),
    /// `DB_INVALID_INPUT` (out of range, failed validation, or a value of
    /// the wrong type; the C API cannot express the last case).
    pub fn set(&mut self, name: &str, value: CfgValue) -> Result<()> {
        let d = def(name)?;
        match d.flag {
            CfgFlag::Readonly => return Err(Error::new(DbErr::Readonly)),
            CfgFlag::ReadonlyAfterStartup if self.started => {
                return Err(Error::new(DbErr::Readonly));
            }
            _ => {}
        }
        let invalid = || {
            Err(Error::with_context(
                DbErr::InvalidInput,
                format!("invalid value {value:?} for {}", d.name),
            ))
        };
        if value.cfg_type() != d.ty {
            return invalid();
        }
        let ok = match (&value, d.check) {
            (_, Check::None) => true,
            (
                CfgValue::Ulint(v) | CfgValue::Ulong(v),
                Check::Range(lo, hi),
            ) => (lo..=hi).contains(v),
            (CfgValue::Text(s), Check::DataFilePath) => data_file_path_ok(s),
            (CfgValue::Text(s), Check::DirWithSlash) => {
                s.ends_with('/') || s.ends_with('\\')
            }
            (CfgValue::Text(s), Check::NonEmpty) => !s.is_empty(),
            (CfgValue::Text(s), Check::FileFormat) => {
                file_format_id(s).is_some()
            }
            (CfgValue::Text(s), Check::FlushMethod) => {
                FLUSH_METHODS.contains(&s.as_str())
            }
            (CfgValue::Text(s), Check::PageFormat) => {
                PageFormat::parse(s).is_some()
            }
            (CfgValue::Text(s), Check::PoolImpl) => pool_impl(s).is_some(),
            (CfgValue::Text(s), Check::IoBackend) => {
                IoBackendKind::parse(s).is_some()
            }
            (CfgValue::Text(s), Check::ReadAhead) => {
                ReadAhead::parse(s).is_some()
            }
            (CfgValue::Text(s), Check::ScanPages) => {
                ScanMode::parse(s).is_some()
            }
            _ => false,
        };
        if !ok {
            return invalid();
        }
        // `file_format` is kept as `srv_file_format`, an id: reading it
        // back gives the format's name (`ib_cfg_var_get_file_format`).
        let value = match (value, d.check) {
            (CfgValue::Text(s), Check::FileFormat) => CfgValue::Text(
                FILE_FORMATS[file_format_id(&s).expect("checked")].to_owned(),
            ),
            (v, _) => v,
        };
        self.store(d.name, value);
        Ok(())
    }

    /// `ib_cfg_set_int`: sets a ULINT or ULONG variable.
    pub fn set_int(&mut self, name: &str, v: u64) -> Result<()> {
        match Config::var_get_type(name)? {
            CfgType::Ulong => self.set(name, CfgValue::Ulong(v)),
            _ => self.set(name, CfgValue::Ulint(v)),
        }
    }

    /// `ib_cfg_set_text`.
    pub fn set_text(&mut self, name: &str, v: &str) -> Result<()> {
        self.set(name, CfgValue::Text(v.to_owned()))
    }

    /// `ib_cfg_set_bool_on`.
    pub fn set_bool_on(&mut self, name: &str) -> Result<()> {
        self.set(name, CfgValue::Bool(true))
    }

    /// `ib_cfg_set_bool_off`.
    pub fn set_bool_off(&mut self, name: &str) -> Result<()> {
        self.set(name, CfgValue::Bool(false))
    }

    /// `ib_cfg_set_callback`.
    pub fn set_callback(
        &mut self,
        name: &str,
        cb: Option<CfgCallback>,
    ) -> Result<()> {
        self.set(name, CfgValue::Callback(cb))
    }
}
