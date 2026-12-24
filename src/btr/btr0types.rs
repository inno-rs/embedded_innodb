//! B-tree constants (`include/btr0btr.h`, `include/btr0cur.h`).

/// `BTR_SEARCH_LEAF` (= `RW_S_LATCH`): search, S-latch the leaf.
pub const BTR_SEARCH_LEAF: usize = 1;
/// `BTR_MODIFY_LEAF` (= `RW_X_LATCH`): X-latch the leaf to modify it.
pub const BTR_MODIFY_LEAF: usize = 2;
/// `BTR_NO_LATCHES` (= `RW_NO_LATCH`).
pub const BTR_NO_LATCHES: usize = 3;
/// `BTR_MODIFY_TREE`: X-latch the tree and the leaf with its siblings.
pub const BTR_MODIFY_TREE: usize = 33;
/// `BTR_CONT_MODIFY_TREE`: continue a tree modification (the tree is
/// already X-latched).
pub const BTR_CONT_MODIFY_TREE: usize = 34;
/// `BTR_SEARCH_PREV`: S-latch the leaf and its left sibling.
pub const BTR_SEARCH_PREV: usize = 35;
/// `BTR_MODIFY_PREV`: X-latch the leaf and its left sibling.
pub const BTR_MODIFY_PREV: usize = 36;
/// Latches the page on the wanted level X, and keeps the index latch, which
/// is shared: for a split in steps (btr0blink.rs).
pub const BTR_MODIFY_SPLIT: usize = 37;

/// `BTR_INSERT`: the search is for an insert (OR-ed to the latch mode).
pub const BTR_INSERT: usize = 512;
/// `BTR_ESTIMATE`: the search is for a range estimate.
pub const BTR_ESTIMATE: usize = 1024;
/// `BTR_IGNORE_SEC_UNIQUE`.
pub const BTR_IGNORE_SEC_UNIQUE: usize = 2048;

/// `BTR_NO_UNDO_LOG_FLAG`: do no undo logging.
pub const BTR_NO_UNDO_LOG_FLAG: usize = 1;
/// `BTR_NO_LOCKING_FLAG`: do no record lock checking.
pub const BTR_NO_LOCKING_FLAG: usize =
    crate::lock::lock0lock::BTR_NO_LOCKING_FLAG;
/// `BTR_KEEP_SYS_FLAG`: keep the system columns of the entry.
pub const BTR_KEEP_SYS_FLAG: usize = 4;

/// `BTR_CUR_PAGE_REORGANIZE_LIMIT`: below this free space an
/// optimistic insert does not reorganize a page with several records.
pub const BTR_CUR_PAGE_REORGANIZE_LIMIT: usize =
    crate::innodb::innodb0types::UNIV_PAGE_SIZE / 32;

/// `BTR_CUR_PAGE_COMPRESS_LIMIT`: a page with less data than this is a
/// candidate for merging with a sibling.
pub const BTR_CUR_PAGE_COMPRESS_LIMIT: usize =
    crate::innodb::innodb0types::UNIV_PAGE_SIZE / 2;

/// `dict_index_get_space_reserve`: free space kept on clustered index
/// leaves for future updates when inserts are sequential.
pub const BTR_SPACE_RESERVE: usize =
    crate::innodb::innodb0types::UNIV_PAGE_SIZE / 16;

/// `btr_cur_t::flag`: how the cursor was positioned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BtrCurFlag {
    /// `BTR_CUR_BINARY`: by a binary search down the tree.
    #[default]
    Binary,
    /// `BTR_CUR_HASH`: by the adaptive hash index (not ported).
    Hash,
    /// `BTR_CUR_INSERT_TO_IBUF`: a `BTR_INSERT` search found the leaf
    /// absent from the buffer pool and the entry was buffered in the
    /// insert buffer instead; the cursor is not positioned.
    InsertToIbuf,
}
