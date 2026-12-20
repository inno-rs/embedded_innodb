//! Insert buffer constants (`ibuf/ibuf0ibuf.c`, `include/ibuf0ibuf.ic`,
//! `include/ibuf0types.h`) and the descriptor of the insert buffer tree.

use crate::{
    data::data0types::DATA_BINARY,
    fsp::{
        fsp0sys::DICT_IBUF_ID_MIN,
        fsp0types::{FSP_IBUF_HEADER_PAGE_NO, FSP_IBUF_TREE_ROOT_PAGE_NO},
    },
    innodb::innodb0types::{PageId, PageNo, SpaceId},
    rem::rem0types::{
        DICT_CLUSTERED, DICT_IBUF, DICT_UNIVERSAL, FieldDef, IndexDef,
        REC_MAX_N_FIELDS,
    },
};

pub use crate::fsp::fsp0sys::{
    IBUF_HEADER, IBUF_TREE_SEG_HEADER, PAGE_BTR_IBUF_FREE_LIST,
};

/// `IBUF_SPACE_ID`: the insert buffer tree lives in the system tablespace.
pub const IBUF_SPACE_ID: SpaceId = 0;
/// `IBUF_TREE_ROOT_PAGE_NO`.
pub const IBUF_TREE_ROOT_PAGE_NO: PageNo = FSP_IBUF_TREE_ROOT_PAGE_NO;
/// `FSP_IBUF_HEADER_PAGE_NO`.
pub const IBUF_HEADER_PAGE_NO: PageNo = FSP_IBUF_HEADER_PAGE_NO;
/// `PAGE_BTR_IBUF_FREE_LIST_NODE`: the free list node of a page in the
/// ibuf free list (in place of the segment headers).
pub const PAGE_BTR_IBUF_FREE_LIST_NODE: usize = PAGE_BTR_IBUF_FREE_LIST;

/// `IBUF_BITS_PER_PAGE`: bits per page in an ibuf bitmap.
pub const IBUF_BITS_PER_PAGE: usize = 4;
/// `IBUF_BITMAP`: the bitmap starts at `PAGE_DATA`.
pub const IBUF_BITMAP: usize = crate::page::page0page::PAGE_DATA;
/// `IBUF_BITMAP_FREE`: two bits of free space on the page.
pub const IBUF_BITMAP_FREE: usize = 0;
/// `IBUF_BITMAP_BUFFERED`: the insert buffer holds changes for the page.
pub const IBUF_BITMAP_BUFFERED: usize = 2;
/// `IBUF_BITMAP_IBUF`: the page belongs to the ibuf tree (not the root)
/// or to its free list.
pub const IBUF_BITMAP_IBUF: usize = 3;

/// `IBUF_PAGE_SIZE_PER_FREE_SPACE`: a leaf needs `UNIV_PAGE_SIZE / 32`
/// bytes of free space for the insert buffer to buffer inserts to it.
pub const IBUF_PAGE_SIZE_PER_FREE_SPACE: usize = 32;

/// `IBUF_POOL_SIZE_PER_MAX_SIZE`: buffer pool pages per page of the
/// maximum insert buffer size.
pub const IBUF_POOL_SIZE_PER_MAX_SIZE: usize = 2;

/// `IBUF_MERGE_AREA`: the area in pages from which contract looks for
/// pages to merge.
pub const IBUF_MERGE_AREA: u32 = 8;
/// `IBUF_MERGE_THRESHOLD`.
pub const IBUF_MERGE_THRESHOLD: usize = 4;
/// `IBUF_MAX_N_PAGES_MERGED`: pages read in one contract batch.
pub const IBUF_MAX_N_PAGES_MERGED: usize = IBUF_MERGE_AREA as usize;

/// `IBUF_CONTRACT_ON_INSERT_NON_SYNC`.
pub const IBUF_CONTRACT_ON_INSERT_NON_SYNC: usize = 0;
/// `IBUF_CONTRACT_ON_INSERT_SYNC`.
pub const IBUF_CONTRACT_ON_INSERT_SYNC: usize = 5;
/// `IBUF_CONTRACT_DO_NOT_INSERT`.
pub const IBUF_CONTRACT_DO_NOT_INSERT: usize = 10;

/// `DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE`: type info bytes per field in a
/// record of the >= 4.1 format.
pub const DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE: usize = 6;
/// `DATA_ORDER_NULL_TYPE_BUF_SIZE`: type info bytes per field in a
/// record of the < 4.1 format.
pub const DATA_ORDER_NULL_TYPE_BUF_SIZE: usize = 4;

/// `IBUF_TABLE_NAME`.
pub const IBUF_TABLE_NAME: &str = "SYS_IBUF_TABLE";

/// `ibuf_use_t`: what the insert buffer buffers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IbufUse {
    /// `IBUF_USE_NONE`.
    None,
    /// `IBUF_USE_INSERT` (the 1.0.6 default).
    #[default]
    Insert,
}

/// The page of the insert buffer tree root.
pub const fn ibuf_root_page_id() -> PageId {
    PageId { space_id: IBUF_SPACE_ID, page_no: IBUF_TREE_ROOT_PAGE_NO }
}

/// The page of the insert buffer header.
pub const fn ibuf_header_page_id() -> PageId {
    PageId { space_id: IBUF_SPACE_ID, page_no: IBUF_HEADER_PAGE_NO }
}

/// The descriptor of the insert buffer tree (`ibuf->index`, built by
/// `ibuf_init_at_db_start`): `CLUST_IND` of `SYS_IBUF_TABLE`, a
/// `DICT_CLUSTERED | DICT_UNIVERSAL | DICT_IBUF` index in REDUNDANT
/// format with the id `DICT_IBUF_ID_MIN + 0`. Its records may have any
/// number of fields; every field compares as `DATA_BINARY`.
pub fn ibuf_index() -> IndexDef {
    let mut index = IndexDef::new(
        DICT_IBUF_ID_MIN + u64::from(IBUF_SPACE_ID),
        IBUF_SPACE_ID,
        IBUF_TREE_ROOT_PAGE_NO,
        false,
        DICT_CLUSTERED | DICT_UNIVERSAL | DICT_IBUF,
        REC_MAX_N_FIELDS,
        vec![FieldDef::new(DATA_BINARY as u16, 0, 0, false)],
    );
    index.table_id = DICT_IBUF_ID_MIN + u64::from(IBUF_SPACE_ID);
    index
}

/// `ibuf_bitmap_page`: is `page_no` an ibuf bitmap page of a space whose
/// compressed page size is `zip_size` (0: uncompressed)?
pub fn ibuf_bitmap_page(zip_size: usize, page_no: PageNo) -> bool {
    page_no as usize & (crate::fsp::fsp0types::fsp_page_size(zip_size) - 1)
        == crate::fsp::fsp0types::FSP_IBUF_BITMAP_OFFSET as usize
}

/// `fsp_descr_page`: is `page_no` an extent descriptor page?
pub fn fsp_descr_page(zip_size: usize, page_no: PageNo) -> bool {
    page_no as usize & (crate::fsp::fsp0types::fsp_page_size(zip_size) - 1)
        == 0
}

/// `ibuf_fixed_addr_page`: the ibuf tree root and every bitmap page.
pub fn ibuf_fixed_addr_page(
    space: SpaceId,
    zip_size: usize,
    page_no: PageNo,
) -> bool {
    (space == IBUF_SPACE_ID && page_no == IBUF_TREE_ROOT_PAGE_NO)
        || ibuf_bitmap_page(zip_size, page_no)
}

/// `trx_sys_hdr_page`: the transaction system header page (5 of space 0).
pub fn trx_sys_hdr_page(space: SpaceId, page_no: PageNo) -> bool {
    space == 0 && page_no == 5
}
