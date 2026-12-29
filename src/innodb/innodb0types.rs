use std::{
    cmp::Ordering,
    fmt::Display,
    hash::{Hash, Hasher},
};

use strum_macros::Display;

/** The 2-logarithm of UNIV_PAGE_SIZE: */
pub const UNIV_PAGE_SIZE_SHIFT: usize = 14;

/** The universal page size of the database */
pub const UNIV_PAGE_SIZE: usize = 1 << UNIV_PAGE_SIZE_SHIFT;

/// The following number
/// as the length of a logical field means that the field has SQL nullptr as its value.
pub const UNIV_SQL_NULL: usize = usize::MAX;

/// Log Sequence Number type, used to track the order of changes in the redo log.
pub type Lsn = u64;

/// The size of a disk block in bytes, used for I/O operations.
/// This is typically the minimum unit of disk I/O on most systems.
pub const IB_FILE_BLOCK_SIZE: usize = 512;

/// Tablespace identifier type.
/// Each tablespace in InnoDB has a unique ID that identifies it in the system.
pub type SpaceId = u32;

/// Page number type within a tablespace.
/// Each page in a tablespace has a unique page number that identifies its position.
pub type PageNo = u32;

/// Transaction identifier type.
/// Each transaction in InnoDB has a unique ID that identifies it in the system.
#[derive(Clone, Copy, Debug)]
pub struct TrxId(pub u64);

/// Implements the Display trait for TrxId to provide a string representation.
impl Display for TrxId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TrxId({})", self.0)
    }
}

/// Implements the PartialEq trait for TrxId to allow comparison between two TrxId instances.
impl PartialEq for TrxId {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

/// Implements the Eq trait for TrxId to indicate that it has an equivalence relation.
impl Eq for TrxId {}

/// Implements the PartialOrd traits for TrxId to allow ordering of transactions by their IDs.
impl PartialOrd for TrxId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Implements the Ord trait for TrxId to provide a total ordering of transactions.
impl Ord for TrxId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

/// Implements the Hash trait for TrxId to allow it to be used in hash-based collections.
impl Hash for TrxId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

pub struct ReadOnlyFrame<'a, const N: usize>(pub &'a [u8; N]);

pub struct Frame<'a, const N: usize>(pub &'a mut [u8; N]);

/// A wrapper around a mutable byte array representing a database page in memory.
///
/// This struct provides a type-safe way to pass page data around the system.
/// The page size is fixed at UNIV_PAGE_SIZE bytes.
pub type PageFrame<'a> = Frame<'a, UNIV_PAGE_SIZE>;

impl<'a> PageFrame<'a> {
    pub fn new(slice: &'a mut [u8; UNIV_PAGE_SIZE]) -> PageFrame<'a> {
        Frame(slice)
    }
}

#[derive(Hash, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Debug)]
pub struct PageId {
    /// The space id of the page.
    pub space_id: SpaceId,
    /// The page number of the page.
    pub page_no: PageNo,
}

impl Display for PageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "PageId(space_id={}, page_no={})",
            self.space_id, self.page_no
        )
    }
}

impl PageId {
    /// Creates a dummy PageId with space_id and page_no both set to 0.
    ///
    /// This method is useful for initializing PageId in test scenarios
    /// or when a placeholder PageId is needed before the actual page
    /// information is available.
    ///
    /// # Returns
    ///
    /// A PageId instance with space_id=0 and page_no=0.
    pub fn dummy() -> Self {
        PageId { space_id: 0, page_no: 0 }
    }
}

impl PageFrame<'_> {
    /// Set *every* byte of this page to `val`.
    pub fn fill(&mut self, val: u8) {
        self.0.fill(val);
    }
}

/// InnoDB error codes.
/// Most of the error codes are internal to the engine and will not be seen by user applications.
/// The partial error codes reflect the substate of an operation within InnoDB.
#[derive(Clone, Eq, PartialEq, Debug, Display)]
pub enum DbErr {
    /// Internal error cannot proceed.
    Panic,

    /* Following are the error codes. */
    /// This is a generic error code.
    /// It is used to classify error conditions that can't be represented by other codes.
    Error,
    /// I/O error occurred.
    IoError,
    /// Tablespace does not exist or is being deleted right now.
    TablespaceDeleted,
    /// A record in an index would not fit on a compressed page,
    /// or it will become bigger than 1/2 free space in a compressed page frame.
    TooBigRecord,
    /// Partial Failure code.
    Fail(String),
    /// The operating system returned a out of file space error.
    OutOfFileSpace,
    /// No free buffer-pool frame became available in time
    /// (`DB_OUT_OF_MEMORY`).
    OutOfMemory,
    /// A page failed its checksum or consistency check (`DB_CORRUPTION`).
    Corruption,
    /// A lock request by a transaction resulted in a deadlock. The transaction was rolled back.
    Deadlock,
    /// A lock request by a transaction resulted in a lock wait.
    /// The thread is suspended internally, and it is put on the lock wait queue.
    LockWait,
    /// A lock wait lasted longer than `lock_wait_timeout`
    /// (`DB_LOCK_WAIT_TIMEOUT`); the waiting request was removed.
    LockWaitTimeout,
    /// No free undo log slot in the rollback segment
    /// (`DB_TOO_MANY_CONCURRENT_TRXS`).
    TooManyConcurrentTrxs,
    /// The undo log needed for an old version has been purged
    /// (`DB_MISSING_HISTORY`).
    MissingHistory,
    /// A unique key would be violated (`DB_DUPLICATE_KEY`).
    DuplicateKey,
    /// A search found no matching record (`DB_RECORD_NOT_FOUND`).
    RecordNotFound,
    /// A cursor moved past either end of an index (`DB_END_OF_INDEX`).
    EndOfIndex,
    /// The operation is not supported (`DB_UNSUPPORTED`).
    Unsupported,
    /// A foreign key constraint has no matching row in the referenced
    /// table (`DB_NO_REFERENCED_ROW`).
    NoReferencedRow,
    /// A row is referenced by a foreign key constraint of a child row
    /// (`DB_ROW_IS_REFERENCED`).
    RowIsReferenced,
    /// A cascaded foreign key operation hit a duplicate key
    /// (`DB_FOREIGN_DUPLICATE_KEY`).
    ForeignDuplicateKey,
    /// A foreign key constraint cannot be added
    /// (`DB_CANNOT_ADD_CONSTRAINT`).
    CannotAddConstraint,
    /// The lock table is full (`DB_LOCK_TABLE_FULL`).
    LockTableFull,
    /// A lock wait ended because the caller has dropped the operation
    /// (`DB_INTERRUPTED`).
    Interrupted,
}

/// Defines the search modes used when positioning a cursor in the B-tree.
///
/// This enum specifies how the cursor should be positioned when the exact search key
/// is not found in the B-tree. Different search modes are used depending on whether
/// the operation needs to find records greater than, less than, or equal to the search key.
pub enum IbSearchMode {
    /// Unsupported
    IbCurrUnSupp = 0,
    /// If the search key is not found,
    /// then position the cursor on the row that is greater than the search key.
    IbCurG = 1,
    /// If the search key is not found,
    /// then position the cursor on the row that is greater than or equal to the search key.
    IbCurGe = 2,
    /// If the search key is not found,
    /// then position the cursor on the row that is less than the search key.
    IbCurL = 3,
    /// If the search key is not found,
    /// then position the cursor on the row that is less than or equal to the search key.
    IbCurLe = 4,
}
