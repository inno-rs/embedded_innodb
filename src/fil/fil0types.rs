use std::{
    mem::{offset_of, size_of},
    ops::Range,
};

use zerocopy::{
    FromBytes, Immutable, KnownLayout, Unaligned,
    big_endian::{U16, U32, U64},
};

use crate::innodb::innodb0types::UNIV_PAGE_SIZE;

/// Initial size of the file in pages.
pub const FIL_IBD_FILE_INITIAL_SIZE: usize = 4;
/// Null or undefined page offset in the context of file spaces.
pub const FILL_NULL: u32 = u32::MAX;

/// Checksum of the page.
pub const FIL_PAGE_SPACE_OR_CHKSUM: usize = 0;

/** Start of the data on the page */
pub const FSEG_PAGE_DATA: usize = 38;

pub const FSEG_HEADER_SIZE: usize = 10;

/// Size of page trailer.
pub const FIL_PAGE_DATA_END: usize = 8;

/// Offset of the 4-byte page number in the page header
pub const FIL_PAGE_OFFSET: usize = 4;

/// The offset of the natural predecessor of the page if present.
/// Otherwise, FIL_NULL.
/// This field is not set on BLOB pages which are stored as a singly linked list.
pub const FIL_PAGE_PREV: usize = 8;

/// The offset of the natural successor of the page if present. Otherwise, FIL_NULL.
pub const FIL_PAGE_NEXT: usize = 12;

/// Offset of the 8-byte page LSN in the page header
pub const FIL_PAGE_LSN: usize = 16;

/// SpaceId of the page.
pub const FIL_PAGE_SPACE_ID: usize = 34;

/// Number of bytes reserved at end of page for end-LSN/checksum
pub const FIL_PAGE_END_LSN_CHKSUM: usize = 8;

/// The trailer starts this many bytes before the end of the page: the first
/// 4 bytes hold the old-formula checksum, the last 4 the low 32 bits of the
/// page LSN. ref: include/fil0fil.h `FIL_PAGE_END_LSN_OLD_CHKSUM`.
pub const FIL_PAGE_END_LSN_OLD_CHKSUM: usize = 8;

/// Alias of [`FIL_PAGE_SPACE_ID`] under its reference name.
pub const FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID: usize = FIL_PAGE_SPACE_ID;

pub const FIL_SPACE_MAGIC_N: usize = 89472;

pub const FIL_NODE_MAGIC_N: usize = 89389;

// start of the data on the page
pub const FIL_PAGE_DATA: usize = 38;

pub const FIL_PAGE_TYPE: usize = 24;

pub const FIL_PAGE_FILE_FLUSH_LSN: usize = 26;

pub const FIL_PAGE_SPACE_ID_RANGE: Range<usize> =
    FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4;
pub const FIL_PAGE_LSN_RANGE: Range<usize> = FIL_PAGE_LSN..FIL_PAGE_LSN + 8;
pub const FIL_PAGE_END_LSN_CHKSUM_RANGE: Range<usize> =
    UNIV_PAGE_SIZE - FIL_PAGE_END_LSN_CHKSUM..UNIV_PAGE_SIZE;
pub const FIL_PAGE_SPACE_OR_CHKSUM_RANGE: Range<usize> =
    FIL_PAGE_SPACE_OR_CHKSUM..FIL_PAGE_SPACE_OR_CHKSUM + 4;

/// The FIL header, the first 38 bytes of every page (`fil0fil.h`).
///
/// Read it with [`FilHeader::of`], write its fields with
/// [`set!`](crate::page::page0types::set). It must not derive `IntoBytes`:
/// then a mutable view does not compile, and no write can miss its redo
/// record.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct FilHeader {
    /// `FIL_PAGE_SPACE_OR_CHKSUM`: the checksum. (Before InnoDB 4.0.14
    /// the space id.)
    pub checksum: U32,
    /// `FIL_PAGE_OFFSET`: the page number.
    pub page_no: U32,
    /// `FIL_PAGE_PREV`.
    pub prev: U32,
    /// `FIL_PAGE_NEXT`.
    pub next: U32,
    /// `FIL_PAGE_LSN`: the LSN of the newest modification.
    pub lsn: U64,
    /// `FIL_PAGE_TYPE`: see [`FilPageType`].
    pub page_type: U16,
    /// `FIL_PAGE_FILE_FLUSH_LSN`: only on the first page of a system
    /// tablespace file. Compressed BLOB pages have a space id and a page
    /// number here; use the offset for those.
    pub file_flush_lsn: U64,
    /// `FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID`: the space id.
    pub space_id: U32,
}

const _: () = {
    assert!(offset_of!(FilHeader, checksum) == FIL_PAGE_SPACE_OR_CHKSUM);
    assert!(offset_of!(FilHeader, page_no) == FIL_PAGE_OFFSET);
    assert!(offset_of!(FilHeader, prev) == FIL_PAGE_PREV);
    assert!(offset_of!(FilHeader, next) == FIL_PAGE_NEXT);
    assert!(offset_of!(FilHeader, lsn) == FIL_PAGE_LSN);
    assert!(offset_of!(FilHeader, page_type) == FIL_PAGE_TYPE);
    assert!(offset_of!(FilHeader, file_flush_lsn) == FIL_PAGE_FILE_FLUSH_LSN);
    assert!(offset_of!(FilHeader, space_id) == FIL_PAGE_SPACE_ID);
    assert!(size_of::<FilHeader>() == FIL_PAGE_DATA);
};

impl FilHeader {
    /// The header of `page`, a slice that starts at a page. Panics if it is
    /// shorter than the header (a programming error).
    #[inline]
    pub fn of(page: &[u8]) -> &Self {
        match Self::ref_from_prefix(page) {
            Ok((h, _)) => h,
            Err(_) => panic!("{} bytes are no page", page.len()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilType {
    /// Tablespace
    FilTablespace,

    /// Redo Log
    FilLog,
}

/// The on-disk page type, as stored in the 2-byte `FIL_PAGE_TYPE` field.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilPageType {
    /// Freshly allocated page
    Allocated = 0,
    /// B+Tree index page
    Index = 17855,
    /// Undo log page
    UndoLog = 2,
    /// Index node
    Inode = 3,
    /// System page
    Sys = 6,
    /// Transaction system data
    TrxSys = 7,
    /// File space header
    FspHdr = 8,
    /// Extent descriptor page
    Xdes = 9,
    /// Insert buffer free list
    IbufFreeList = 4,
    /// Insert buffer bitmap
    IbufBitmap = 5,
    /// Uncompressed BLOB page
    Blob = 10,
    /// First compressed BLOB page
    ZBlob = 11,
    /// Subsequent compressed BLOB page
    ZBlob2 = 12,
}

impl From<FilPageType> for u16 {
    fn from(t: FilPageType) -> u16 {
        t as u16
    }
}
