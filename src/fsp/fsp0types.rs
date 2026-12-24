//! File-space management types and constants (`include/fsp0types.h`).

use std::mem::{offset_of, size_of};

use zerocopy::{
    FromBytes, Immutable, KnownLayout, Unaligned,
    big_endian::{U16, U32},
};

use crate::innodb::innodb0types::{DbErr, PageNo, UNIV_PAGE_SIZE};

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

/// A file segment header (`fseg_header_t`): where the segment's inode is.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct SegHeader {
    /// `FSEG_HDR_SPACE`.
    pub space: U32,
    /// `FSEG_HDR_PAGE_NO`.
    pub page_no: U32,
    /// `FSEG_HDR_OFFSET`.
    pub offset: U16,
}

const _: () = {
    assert!(offset_of!(SegHeader, space) == FSEG_HDR_SPACE);
    assert!(offset_of!(SegHeader, page_no) == FSEG_HDR_PAGE_NO);
    assert!(offset_of!(SegHeader, offset) == FSEG_HDR_OFFSET);
    assert!(size_of::<SegHeader>() == FSEG_HEADER_SIZE);
};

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

// Compressed tablespaces.

/// `DICT_TF_ZSSIZE_SHIFT`: where the compressed page size code starts in
/// the table flags (and so in `FSP_SPACE_FLAGS`, which are the table
/// flags of a single-table space).
pub const DICT_TF_ZSSIZE_SHIFT: u32 = 1;
/// `DICT_TF_ZSSIZE_MASK`: the compressed page size code (4 bits).
pub const DICT_TF_ZSSIZE_MASK: u32 = 15 << DICT_TF_ZSSIZE_SHIFT;

/// `dict_table_flags_to_zip_size` / `fsp_flags_get_zip_size`: the
/// compressed page size in bytes of a space with flags `flags`, 0 for an
/// uncompressed space. A size code above 16 KiB (`PAGE_ZIP_NUM_SSIZE`) is
/// corruption.
///
/// ref: include/dict0dict.ic `dict_table_flags_to_zip_size`,
/// fsp/fsp0fsp.c `fsp_header_get_zip_size`.
pub fn fsp_flags_get_zip_size(flags: u32) -> Result<usize, DbErr> {
    let ssize = (flags & DICT_TF_ZSSIZE_MASK) >> DICT_TF_ZSSIZE_SHIFT;
    if ssize == 0 {
        return Ok(0);
    }
    let size = crate::page::page0zip::page_zip_ssize_to_size(ssize as u8);
    if ssize as usize >= crate::page::page0zip::PAGE_ZIP_NUM_SSIZE {
        return Err(DbErr::Corruption);
    }
    Ok(size)
}

/// The size in bytes of a page of a space whose compressed page size is
/// `zip_size` (0 = uncompressed: `UNIV_PAGE_SIZE`).
pub const fn fsp_page_size(zip_size: usize) -> usize {
    if zip_size == 0 { UNIV_PAGE_SIZE } else { zip_size }
}

/// Whether `zip_size` is 0 or a valid compressed page size (1..16 KiB, a
/// power of two).
pub const fn fsp_zip_size_is_valid(zip_size: usize) -> bool {
    zip_size == 0
        || (zip_size.is_power_of_two()
            && zip_size >= crate::page::page0zip::PAGE_ZIP_MIN_SIZE
            && zip_size <= UNIV_PAGE_SIZE)
}
