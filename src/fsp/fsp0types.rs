//! File-space management types and constants (`include/fsp0types.h`).

use crate::innodb::innodb0types::PageNo;

/// The ID of the system tablespace.
pub const SYS_TABLESPACE: usize = 0;

/// `FSP_EXTENT_SIZE`: pages per extent (1 MiB of 16 KiB pages).
pub const FSP_EXTENT_SIZE: usize = 64;

/// Direction hint for page allocation (`FSP_UP`, `FSP_DOWN`, `FSP_NO_DIR`):
/// when a page is needed because of an index page split and records are
/// inserted in order, into which direction they go alphabetically.
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Variant names mirror the original InnoDB constants.
#[allow(clippy::enum_variant_names)]
pub enum Direction {
    /// `FSP_UP`: alphabetically upwards.
    FspUp = 111,
    /// `FSP_DOWN`: alphabetically downwards.
    FspDown = 112,
    /// `FSP_NO_DIR`: no order.
    FspNoDir = 113,
}

/// The kind of an allocation, for [`fsp_reserve_free_extents`]
/// (`FSP_NORMAL`, `FSP_UNDO`, `FSP_CLEANING`).
///
/// [`fsp_reserve_free_extents`]: super::fsp0fsp::fsp_reserve_free_extents
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocType {
    /// An operation that will probably use more space (a B-tree insert).
    Normal,
    /// An allocation for undo logs.
    Undo,
    /// An allocation for a cleaning operation (purge, delete).
    Cleaning,
}

/// A file segment id (`FSEG_ID`, 8 bytes on disk).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FSegId(pub u64);

/// An extent number inside its descriptor page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExtentNo(pub u32);

// File segment header (`fseg_header_t`), 10 bytes, placed on a page of
// another segment (or on the segment's own first page).

/// `FSEG_HDR_SPACE`: space id of the inode.
pub const FSEG_HDR_SPACE: usize = 0;
/// `FSEG_HDR_PAGE_NO`: page number of the inode.
pub const FSEG_HDR_PAGE_NO: usize = 4;
/// `FSEG_HDR_OFFSET`: byte offset of the inode on its page.
pub const FSEG_HDR_OFFSET: usize = 8;
/// `FSEG_HEADER_SIZE`.
pub const FSEG_HEADER_SIZE: usize = 10;

// Fixed pages of every tablespace.

/// `FSP_XDES_OFFSET`: the extent descriptor page of each group of
/// `UNIV_PAGE_SIZE` pages (page 0 is the space header page).
pub const FSP_XDES_OFFSET: PageNo = 0;
/// `FSP_IBUF_BITMAP_OFFSET`: the insert buffer bitmap page of each group.
pub const FSP_IBUF_BITMAP_OFFSET: PageNo = 1;
/// `FSP_FIRST_INODE_PAGE_NO`: the first segment inode page.
pub const FSP_FIRST_INODE_PAGE_NO: PageNo = 2;

// Fixed pages of the system tablespace (space 0).

/// `FSP_IBUF_HEADER_PAGE_NO`: insert buffer header page.
pub const FSP_IBUF_HEADER_PAGE_NO: PageNo = 3;
/// `FSP_IBUF_TREE_ROOT_PAGE_NO`: insert buffer tree root.
pub const FSP_IBUF_TREE_ROOT_PAGE_NO: PageNo = 4;
/// `FSP_TRX_SYS_PAGE_NO`: transaction system header page.
pub const FSP_TRX_SYS_PAGE_NO: PageNo = 5;
/// `FSP_FIRST_RSEG_PAGE_NO`: first rollback segment header page.
pub const FSP_FIRST_RSEG_PAGE_NO: PageNo = 6;
/// `FSP_DICT_HDR_PAGE_NO`: data dictionary header page.
pub const FSP_DICT_HDR_PAGE_NO: PageNo = 7;
