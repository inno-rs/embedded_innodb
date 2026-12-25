//! Enums, flags and constants of `api0api.h` (Embedded InnoDB 1.0.6),
//! with their exact C values.
//!
//! Every enum is `#[repr(u32)]` (the C enums are int-sized and all values
//! are non-negative) and converts to and from `u32` with the same numbers.

use std::{fmt, ops};

macro_rules! c_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident = $value:expr, )+
        }
    ) => {
        $(#[$meta])*
        #[repr(u32)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $( $(#[$vmeta])* $variant = $value, )+
        }

        impl $name {
            /// Every value, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The C value.
            pub const fn as_u32(self) -> u32 {
                self as u32
            }
        }

        impl From<$name> for u32 {
            fn from(v: $name) -> u32 {
                v as u32
            }
        }

        impl TryFrom<u32> for $name {
            type Error = crate::api::Error;

            /// `DB_INVALID_INPUT` for a value that is not a member.
            fn try_from(v: u32) -> crate::api::Result<$name> {
                $name::ALL
                    .iter()
                    .copied()
                    .find(|x| *x as u32 == v)
                    .ok_or_else(|| {
                        crate::api::Error::with_context(
                            crate::api::DbErr::InvalidInput,
                            format!(
                                "{} is not a valid {}",
                                v,
                                stringify!($name)
                            ),
                        )
                    })
            }
        }
    };
}

/// `IB_TRUE`.
pub const IB_TRUE: u64 = 1;
/// `IB_FALSE`.
pub const IB_FALSE: u64 = 0;
/// `IB_SQL_NULL`: the length that denotes SQL NULL.
pub const IB_SQL_NULL: u32 = 0xFFFF_FFFF;
/// `IB_N_SYS_COLS`: DB_ROW_ID, DB_TRX_ID, DB_ROLL_PTR.
pub const IB_N_SYS_COLS: usize = 3;
/// `MAX_TEXT_LEN`: length used by `ib_tbl_sch_add_text_col`.
pub const MAX_TEXT_LEN: u32 = 4096;
/// `IB_MAX_COL_NAME_LEN` (`64 * 3`).
pub const IB_MAX_COL_NAME_LEN: usize = 64 * 3;
/// `IB_MAX_TABLE_NAME_LEN` (`64 * 3`).
pub const IB_MAX_TABLE_NAME_LEN: usize = 64 * 3;
/// `IB_API_VERSION_CURRENT`.
pub const IB_API_VERSION_CURRENT: u64 = 3;
/// `IB_API_VERSION_REVISION`.
pub const IB_API_VERSION_REVISION: u64 = 0;
/// `IB_API_VERSION_AGE`.
pub const IB_API_VERSION_AGE: u64 = 0;
/// `INNODB_VERSION_STR`, reported by the `version` config variable.
pub const INNODB_VERSION_STR: &str = "1.0.6.6750";
/// Name of the implicit clustered index created when a table has none.
pub const GEN_CLUST_INDEX: &str = "GEN_CLUST_INDEX";

/// `ib_api_version`: `(CURRENT << 32) | (REVISION << 16) | AGE`.
pub const fn api_version() -> u64 {
    (IB_API_VERSION_CURRENT << 32)
        | (IB_API_VERSION_REVISION << 16)
        | IB_API_VERSION_AGE
}

/// Table id (`ib_id_t` for tables).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TableId(pub u64);

/// Index id as `ib_id_t`: `(table_id << 32) | index_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IndexId(pub u64);

impl IndexId {
    /// Packs a table id and an index id as 1.0.6 does.
    pub const fn pack(table_id: u32, index_id: u32) -> IndexId {
        IndexId(((table_id as u64) << 32) | index_id as u64)
    }

    /// The table id in the high 32 bits.
    pub const fn table_id(self) -> u32 {
        (self.0 >> 32) as u32
    }

    /// The index id in the low 32 bits.
    pub const fn index_id(self) -> u32 {
        self.0 as u32
    }
}

c_enum! {
    /// `ib_cfg_type_t`: type of a configuration variable.
    pub enum CfgType {
        /// `IB_CFG_IBOOL`
        Ibool = 0,
        /// `IB_CFG_ULINT`
        Ulint = 1,
        /// `IB_CFG_ULONG`
        Ulong = 2,
        /// `IB_CFG_TEXT`
        Text = 3,
        /// `IB_CFG_CB`
        Cb = 4,
    }
}

c_enum! {
    /// `ib_col_type_t`: column main type. Values equal the internal
    /// `DATA_*` mtypes (7 is the internal `DATA_SYS_CHILD` and has no API
    /// name).
    pub enum ColType {
        /// `IB_VARCHAR`
        Varchar = 1,
        /// `IB_CHAR`
        Char = 2,
        /// `IB_BINARY` (fixed length, `DATA_FIXBINARY`)
        Binary = 3,
        /// `IB_VARBINARY` (`DATA_BINARY`)
        Varbinary = 4,
        /// `IB_BLOB`
        Blob = 5,
        /// `IB_INT`
        Int = 6,
        /// `IB_SYS`: system column (row id, trx id, roll ptr)
        Sys = 8,
        /// `IB_FLOAT`
        Float = 9,
        /// `IB_DOUBLE`
        Double = 10,
        /// `IB_DECIMAL` (stored as a string)
        Decimal = 11,
        /// `IB_VARCHAR_ANYCHARSET`
        VarcharAnycharset = 12,
        /// `IB_CHAR_ANYCHARSET`
        CharAnycharset = 13,
    }
}

impl ColType {
    /// `ib_index_is_prefix_allowed`: an index column prefix is rejected
    /// (`DB_SCHEMA_ERROR`) for INT, FLOAT, DOUBLE and DECIMAL columns.
    pub const fn allows_prefix(self) -> bool {
        !matches!(
            self,
            ColType::Int | ColType::Float | ColType::Double | ColType::Decimal
        )
    }

    /// `ib_col_is_capped`: string types whose values are truncated to the
    /// declared column length (when that length is non-zero).
    pub const fn is_capped(self) -> bool {
        matches!(
            self,
            ColType::Varchar
                | ColType::Char
                | ColType::Binary
                | ColType::Varbinary
                | ColType::VarcharAnycharset
                | ColType::CharAnycharset
        )
    }
}

c_enum! {
    /// `ib_tbl_fmt_t`: table row format.
    pub enum TblFmt {
        /// `IB_TBL_REDUNDANT`
        Redundant = 0,
        /// `IB_TBL_COMPACT`
        Compact = 1,
        /// `IB_TBL_DYNAMIC`
        Dynamic = 2,
        /// `IB_TBL_COMPRESSED`
        Compressed = 3,
    }
}

/// `ib_col_attr_t`: column attribute bit flags.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ColAttr(u32);

impl ColAttr {
    /// `IB_COL_NONE`
    pub const NONE: ColAttr = ColAttr(0);
    /// `IB_COL_NOT_NULL`
    pub const NOT_NULL: ColAttr = ColAttr(1);
    /// `IB_COL_UNSIGNED`
    pub const UNSIGNED: ColAttr = ColAttr(2);
    /// `IB_COL_NOT_USED`
    pub const NOT_USED: ColAttr = ColAttr(4);
    /// `IB_COL_CUSTOM1`
    pub const CUSTOM1: ColAttr = ColAttr(8);
    /// `IB_COL_CUSTOM2`
    pub const CUSTOM2: ColAttr = ColAttr(16);
    /// `IB_COL_CUSTOM3`
    pub const CUSTOM3: ColAttr = ColAttr(32);

    /// Builds the flags from the raw C value.
    pub const fn from_bits(bits: u32) -> ColAttr {
        ColAttr(bits)
    }

    /// The raw C value.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// True if every bit of `other` is set.
    pub const fn contains(self, other: ColAttr) -> bool {
        self.0 & other.0 == other.0
    }
}

impl ops::BitOr for ColAttr {
    type Output = ColAttr;

    fn bitor(self, rhs: ColAttr) -> ColAttr {
        ColAttr(self.0 | rhs.0)
    }
}

impl ops::BitOrAssign for ColAttr {
    fn bitor_assign(&mut self, rhs: ColAttr) {
        self.0 |= rhs.0;
    }
}

impl fmt::Debug for ColAttr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: [(ColAttr, &str); 6] = [
            (ColAttr::NOT_NULL, "NOT_NULL"),
            (ColAttr::UNSIGNED, "UNSIGNED"),
            (ColAttr::NOT_USED, "NOT_USED"),
            (ColAttr::CUSTOM1, "CUSTOM1"),
            (ColAttr::CUSTOM2, "CUSTOM2"),
            (ColAttr::CUSTOM3, "CUSTOM3"),
        ];
        let set: Vec<&str> = NAMES
            .iter()
            .filter(|(a, _)| self.contains(*a))
            .map(|(_, n)| *n)
            .collect();
        if set.is_empty() {
            f.write_str("NONE")
        } else {
            f.write_str(&set.join("|"))
        }
    }
}

c_enum! {
    /// `ib_lck_mode_t`. Values are cast directly to the internal
    /// `enum lock_mode` in 1.0.6, where 4 is `LOCK_AUTO_INC`.
    pub enum LckMode {
        /// `IB_LOCK_IS`
        Is = 0,
        /// `IB_LOCK_IX`
        Ix = 1,
        /// `IB_LOCK_S`
        S = 2,
        /// `IB_LOCK_X`
        X = 3,
        /// `IB_LOCK_NOT_USED` (internal `LOCK_AUTO_INC`)
        NotUsed = 4,
        /// `IB_LOCK_NONE` (also `IB_LOCK_NUM`)
        None = 5,
    }
}

impl LckMode {
    /// `IB_LOCK_NUM`
    pub const NUM: LckMode = LckMode::None;
}

c_enum! {
    /// `ib_srch_mode_t`: cursor search mode for `ib_cursor_moveto`. Values
    /// equal the internal `PAGE_CUR_*` modes.
    pub enum SrchMode {
        /// `IB_CUR_G`: first record greater than the key.
        G = 1,
        /// `IB_CUR_GE`: first record greater than or equal to the key.
        Ge = 2,
        /// `IB_CUR_L`: last record less than the key.
        L = 3,
        /// `IB_CUR_LE`: last record less than or equal to the key.
        Le = 4,
    }
}

c_enum! {
    /// `ib_match_mode_t`: how `ib_cursor_moveto` matches the key.
    pub enum MatchMode {
        /// `IB_CLOSEST_MATCH` (default)
        Closest = 0,
        /// `IB_EXACT_MATCH`
        Exact = 1,
        /// `IB_EXACT_PREFIX`
        ExactPrefix = 2,
    }
}

c_enum! {
    /// `ib_trx_state_t`
    pub enum TrxState {
        /// `IB_TRX_NOT_STARTED`
        NotStarted = 0,
        /// `IB_TRX_ACTIVE`
        Active = 1,
        /// `IB_TRX_COMMITTED_IN_MEMORY`
        CommittedInMemory = 2,
        /// `IB_TRX_PREPARED`
        Prepared = 3,
    }
}

c_enum! {
    /// `ib_trx_level_t`: transaction isolation level.
    pub enum TrxLevel {
        /// `IB_TRX_READ_UNCOMMITTED`
        ReadUncommitted = 0,
        /// `IB_TRX_READ_COMMITTED`
        ReadCommitted = 1,
        /// `IB_TRX_REPEATABLE_READ`
        RepeatableRead = 2,
        /// `IB_TRX_SERIALIZABLE`
        Serializable = 3,
    }
}

c_enum! {
    /// `ib_shutdown_t`
    pub enum ShutdownMode {
        /// `IB_SHUTDOWN_NORMAL`: purge and insert-buffer merge first.
        Normal = 0,
        /// `IB_SHUTDOWN_NO_IBUFMERGE_PURGE`
        NoIbufmergePurge = 1,
        /// `IB_SHUTDOWN_NO_BUFPOOL_FLUSH`: recovery runs at next start.
        NoBufpoolFlush = 2,
    }
}

c_enum! {
    /// `ib_schema_visitor_version_t`: which visitor callbacks run.
    pub enum SchemaVisitorVersion {
        /// `IB_SCHEMA_VISITOR_TABLE`
        Table = 1,
        /// `IB_SCHEMA_VISITOR_TABLE_COL`
        TableCol = 2,
        /// `IB_SCHEMA_VISITOR_TABLE_AND_INDEX`
        TableAndIndex = 3,
        /// `IB_SCHEMA_VISITOR_TABLE_AND_INDEX_COL`
        TableAndIndexCol = 4,
    }
}

c_enum! {
    /// Range of the `force_recovery` config variable (internal
    /// `ib_recovery_t`).
    pub enum RecoveryLevel {
        /// `IB_RECOVERY_DEFAULT`
        Default = 0,
        /// `IB_RECOVERY_IGNORE_CORRUPT`: damaged pages are read as far as
        /// possible, but not changed.
        IgnoreCorrupt = 1,
        /// `IB_RECOVERY_NO_BACKGROUND`: no purge, insert buffer merges or
        /// drops in the background.
        NoBackground = 2,
        /// `IB_RECOVERY_NO_TRX_UNDO`: transactions of before the start stay
        /// open.
        NoTrxUndo = 3,
        /// `IB_RECOVERY_NO_IBUF_MERGE`: no insert buffer. From here on,
        /// changes fail with `DB_READONLY`.
        NoIbufMerge = 4,
        /// `IB_RECOVERY_NO_UNDO_LOG_SCAN`: no undo logs; reads see
        /// uncommitted changes.
        NoUndoLogScan = 5,
        /// `IB_RECOVERY_NO_LOG_REDO`: no redo log, and no file is written.
        NoLogRedo = 6,
    }
}

/// `ib_col_meta_t`: column metadata as reported by `ib_col_get_meta`.
/// The C `charset` pointer is omitted (1.0.6 reports latin1 for all).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColMeta {
    /// Main type.
    pub col_type: ColType,
    /// Attribute flags.
    pub attr: ColAttr,
    /// Declared length (0 for unbounded types such as BLOB).
    pub type_len: u32,
    /// Opaque client type (`prtype & 0xFF`).
    pub client_type: u16,
}
