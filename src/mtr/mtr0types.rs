// MLOG_* record types: see `MlogType` and docs/compat/ON_DISK.md section 6.

use innodb::innodb0types::PageId;
use strum_macros::Display;

use crate::innodb;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MtrLogMode {
    /// Default log mode. Log all operations modifying the disk based data.
    MtrLogModeAll = 0,
    /// Log only operations modifying file space page allocation data(e.g., fsp0fsp.rs).
    MtrLogSpace = 1,
    /// Do not log any operations.
    MtrLogNone = 2,
    /// Inserts are logged in short form.
    MtrLogShortInserts = 3,
}

/// Redo log record types.
///
/// ref: include/mtr0mtr.h:61-188. Value 28 is unused in 1.0.6
/// (`MLOG_FULL_PAGE` is commented out and `MLOG_LSN` exists only under
/// `UNIV_LOG_LSN_DEBUG`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MlogType {
    MLog1Byte = 1,
    MLog2Bytes = 2,
    MLog4Bytes = 4,
    MLog8Bytes = 8,
    MLogRecInsert = 9,
    MLogRecClustDeleteMark = 10,
    MLogRecSecDeleteMark = 11,
    MLogRecUpdateInPlace = 13,
    MLogRecDelete = 14,
    MLogListEndDelete = 15,
    MLogListStartDelete = 16,
    MLogListEndCopyCreated = 17,
    MLogPageReorganize = 18,
    MLogPageCreate = 19,
    MLogUndoInsert = 20,
    MLogUndoEraseEnd = 21,
    MLogUndoInit = 22,
    MLogUndoHdrDiscard = 23,
    MLogUndoHdrReuse = 24,
    MLogUndoHdrCreate = 25,
    MLogRecMinMark = 26,
    MLogIbufBitmapInit = 27,
    MLogInitFilePage = 29,
    MLogWriteString = 30,
    MLogMultiRecEnd = 31,
    MLogDummyRecord = 32,
    MLogFileCreate = 33,
    MLogFileRename = 34,
    MLogFileDelete = 35,
    MLogCompRecMinMark = 36,
    MLogCompPageCreate = 37,
    MLogCompRecInsert = 38,
    MLogCompRecClustDeleteMark = 39,
    MLogCompRecSecDeleteMark = 40,
    MLogCompRecUpdateInPlace = 41,
    MLogCompRecDelete = 42,
    MLogCompListEndDelete = 43,
    MLogCompListStartDelete = 44,
    MLogCompListEndCopyCreated = 45,
    MLogCompPageReorganize = 46,
    MLogFileCreate2 = 47,
    MLogZipWriteNodePtr = 48,
    MLogZipWriteBlobPtr = 49,
    MLogZipWriteHeader = 50,
    MLogZipPageCompress = 51,
    /// Not in 1.0.6: `page_create` for a page in the prefix format.
    MLogPageCreatePrefix = 52,
    /// Not in 1.0.6: the high key and the flags of such a page.
    MLogPageSetHighKey = 53,
    /// Not in 1.0.6: `page_create` for a page in the truncated format.
    MLogPageCreateTruncated = 54,
    /// Not in 1.0.6: both limits and the flags of such a page.
    MLogPageSetLimits = 55,
}

/// The biggest valid record type. ref: `MLOG_BIGGEST_TYPE`, 51 in 1.0.6.
pub const MLOG_BIGGEST_TYPE: u8 = 55;
/// OR-ed into the type byte of an mtr's only record.
/// ref: `MLOG_SINGLE_REC_FLAG`.
pub const MLOG_SINGLE_REC_FLAG: u8 = 128;
/// `MLOG_FILE_CREATE2` flag: a temporary tablespace.
/// ref: `MLOG_FILE_FLAG_TEMP`.
pub const MLOG_FILE_FLAG_TEMP: u32 = 1;

impl MlogType {
    /// All types, in value order.
    pub const ALL: [MlogType; 49] = {
        use MlogType::*;
        [
            MLog1Byte,
            MLog2Bytes,
            MLog4Bytes,
            MLog8Bytes,
            MLogRecInsert,
            MLogRecClustDeleteMark,
            MLogRecSecDeleteMark,
            MLogRecUpdateInPlace,
            MLogRecDelete,
            MLogListEndDelete,
            MLogListStartDelete,
            MLogListEndCopyCreated,
            MLogPageReorganize,
            MLogPageCreate,
            MLogUndoInsert,
            MLogUndoEraseEnd,
            MLogUndoInit,
            MLogUndoHdrDiscard,
            MLogUndoHdrReuse,
            MLogUndoHdrCreate,
            MLogRecMinMark,
            MLogIbufBitmapInit,
            MLogInitFilePage,
            MLogWriteString,
            MLogMultiRecEnd,
            MLogDummyRecord,
            MLogFileCreate,
            MLogFileRename,
            MLogFileDelete,
            MLogCompRecMinMark,
            MLogCompPageCreate,
            MLogCompRecInsert,
            MLogCompRecClustDeleteMark,
            MLogCompRecSecDeleteMark,
            MLogCompRecUpdateInPlace,
            MLogCompRecDelete,
            MLogCompListEndDelete,
            MLogCompListStartDelete,
            MLogCompListEndCopyCreated,
            MLogCompPageReorganize,
            MLogFileCreate2,
            MLogZipWriteNodePtr,
            MLogZipWriteBlobPtr,
            MLogZipWriteHeader,
            MLogZipPageCompress,
            MLogPageCreatePrefix,
            MLogPageSetHighKey,
            MLogPageCreateTruncated,
            MLogPageSetLimits,
        ]
    };

    /// The type with value `v` (without `MLOG_SINGLE_REC_FLAG`).
    pub fn from_u8(v: u8) -> Option<Self> {
        Self::ALL.iter().copied().find(|t| *t as u8 == v)
    }

    /// Whether this is one of the compact-format record types (36..=46),
    /// whose body starts with an index field description.
    pub fn is_compact(self) -> bool {
        (MlogType::MLogCompRecMinMark as u8
            ..=MlogType::MLogCompPageReorganize as u8)
            .contains(&(self as u8))
    }
}

#[derive(Display, Clone, Eq, PartialEq, Debug)]
pub enum MtrState {
    /// Undefined state.
    MtrUndefined = 0,
    /// The mini-transaction is active.
    MtrActive = 123,
    /// The mini-transaction is in the process of committing.
    MtrCommitting = 64,
    /// The mini-transaction has committed.
    MtrCommitted = 76,
}

/**
Sync: Indicates that log records are written synchronously.
Async: Indicates that log records are written asynchronously.
*/
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogMode {
    Sync,
    Async,
}

/// Whether you fixed a page in shared or exclusive mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixMode {
    /// Page is fixed in shared mode, allowing concurrent reads.
    Shared,
    /// Page is fixed in exclusive mode, preventing concurrent access.
    Exclusive,
    /// No latch is held on the page.
    NoLatch,
}

/// A handle to an InnoDB latch.  
/// Wraps the raw pointer for safety/documentation.
#[derive(Debug, PartialEq, Copy, Clone)]
pub struct LatchHandle();

/// Whether the latch was taken shared or exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Exclusive,
}

/// Any other kind of resource you might want to memoize.
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub struct OtherResource {
    /// Some identifier unique to that resource
    pub id: u64,
    /// Flags or metadata
    pub flags: u32,
}

/// Now our MemoSlot is a true Rust enum: each variant has its own fields,
/// so you can’t mix page‐IDs with latch‐IDs by accident.
#[derive(PartialEq, Copy, Clone, Debug)]
pub enum MemoSlot {
    /// A page “fix” (latch) in shared or exclusive mode.
    PageFix(PageId, FixMode),

    /// You marked this page dirty.
    PageDirty(PageId),

    /// You acquired a shared or exclusive latch.
    Latch(LatchHandle, LockMode),

    /// Some other resource, with its own metadata.
    Other(OtherResource),
}

/// A savepoint is just the current memo‐stack length at that moment.
pub type Savepoint = usize;
