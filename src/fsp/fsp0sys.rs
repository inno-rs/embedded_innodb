//! Creation of empty index trees on file segments: the insert buffer tree
//! of the system tablespace (`btr_create(DICT_IBUF).await`, called from
//! `fsp_header_init` for space 0) and the empty B-trees whose roots the
//! dictionary header points to (`btr_create` in `dict_hdr_create`).
//!
//! These are the space-management half of 1.0.6 `btr_create`: segments,
//! root page and its empty REDUNDANT index page. They live here until the
//! B-tree layer (L5) creates its trees on segments itself.

use crate::{
    dict::dict0types::Index,
    fil::fil0types::FILL_NULL,
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, fseg_alloc_free_page, fseg_create, fseg_free,
            xdes_calc_descriptor_page,
        },
        fsp0io::FspIo,
        fsp0types::{
            Direction, FSP_IBUF_BITMAP_OFFSET, FSP_IBUF_HEADER_PAGE_NO,
            FSP_IBUF_TREE_ROOT_PAGE_NO,
        },
    },
    fut::fut0lst::{FilAddr, flst_init},
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::{
        page0page::{
            IndexPage, PAGE_BTR_SEG_LEAF, PAGE_DATA, PAGE_HEADER,
            PAGE_INDEX_ID, PAGE_LEVEL,
        },
        page0types::{Page, PageWrite, be},
    },
};

/// `PAGE_BTR_SEG_TOP`: the non-leaf segment header on a root page.
pub const PAGE_BTR_SEG_TOP: usize =
    36 + crate::fsp::fsp0types::FSEG_HEADER_SIZE;
/// `PAGE_BTR_IBUF_FREE_LIST`: the ibuf free list base node on the ibuf
/// tree root (in place of the leaf segment header).
pub const PAGE_BTR_IBUF_FREE_LIST: usize = PAGE_BTR_SEG_LEAF;

/// `IBUF_HEADER`: the ibuf header on the ibuf header page.
pub const IBUF_HEADER: usize = PAGE_DATA;
/// `IBUF_TREE_SEG_HEADER`: the ibuf tree segment header, inside
/// `IBUF_HEADER`.
pub const IBUF_TREE_SEG_HEADER: usize = 0;

/// `DICT_IBUF_ID_MIN`: the ibuf index of space `s` has id
/// `DICT_IBUF_ID_MIN + s`.
pub const DICT_IBUF_ID_MIN: u64 = 0xFFFF_FFFF << 32;

/// `IBUF_BITMAP_FREE`: the free-space bits (2) of a page in the bitmap.
const IBUF_BITMAP_FREE: usize = 0;
/// `IBUF_BITS_PER_PAGE`.
const IBUF_BITS_PER_PAGE: usize = 4;

/// The kind of tree [`btr_create`] makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeType {
    /// A clustered index (`DICT_CLUSTERED`).
    Clustered,
    /// A secondary index.
    Secondary,
}

/// `page_create` + `btr_page_set_level(0)` + `btr_page_set_index_id` +
/// `btr_page_set_next/prev(FIL_NULL)`: an empty REDUNDANT leaf root.
async fn index_root_page_init<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
    index_id: u64,
) -> Result<(), DbErr> {
    // The system tables and the ibuf tree are REDUNDANT
    // (dict_ind_redundant); `Index::new` describes such an index.
    let index = Index::new(PageId { space_id: space, page_no });
    // INTERIM(P5b2): page_create and the B-tree page header writes are
    // not logged yet (MLOG_PAGE_CREATE, MLOG_2BYTES, ...).
    let frame = io.page_mut(space, page_no).await?.into_raw();
    let mut ip =
        IndexPage::page_create(Page::new_checked(&mut *frame)?, &index)?;
    let p = ip.page_mut();
    p.write_u16(PAGE_HEADER + PAGE_LEVEL, 0)?;
    p.write_u64(PAGE_HEADER + PAGE_INDEX_ID, index_id)?;
    p.set_next(FILL_NULL);
    p.set_prev(FILL_NULL);
    Ok(())
}

/// `ibuf_reset_free_bits`: sets the ibuf bitmap free bits of a leaf page to
/// 0 (`MLOG_1BYTE`, as `ibuf_bitmap_page_set_bits`).
async fn ibuf_reset_free_bits<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
) -> Result<(), DbErr> {
    let bitmap = xdes_calc_descriptor_page(page_no) + FSP_IBUF_BITMAP_OFFSET;
    let bit = (page_no as usize % UNIV_PAGE_SIZE) * IBUF_BITS_PER_PAGE
        + IBUF_BITMAP_FREE;
    let mut p = io.page_mut(space, bitmap).await?;
    let off = PAGE_DATA + bit / 8;
    let mut b = be::u8_at(p.as_ref(), off)?;
    b &= !(0b11 << (bit % 8));
    p.write_u8(off, b);
    Ok(())
}

/// `btr_create` for an ordinary (non-ibuf) tree: a segment for the
/// non-leaf pages whose first page is the root, a segment for the leaf
/// pages with its header on the root, and an empty root page. Returns the
/// root page number, or `None` if the space is full.
pub async fn btr_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    index_id: u64,
    tree: TreeType,
) -> Result<Option<PageNo>, DbErr> {
    let Some(page_no) =
        fseg_create(io, space, 0, PAGE_HEADER + PAGE_BTR_SEG_TOP).await?
    else {
        return Ok(None);
    };
    if fseg_create(io, space, page_no, PAGE_HEADER + PAGE_BTR_SEG_LEAF)
        .await?
        .is_none()
    {
        // btr_free_root: free the non-leaf segment again.
        fseg_free(
            io,
            space,
            FsegHeaderRef { page_no, off: PAGE_HEADER + PAGE_BTR_SEG_TOP },
        )
        .await?;
        return Ok(None);
    }
    index_root_page_init(io, space, page_no, index_id).await?;
    if tree == TreeType::Secondary {
        ibuf_reset_free_bits(io, space, page_no).await?;
    }
    Ok(Some(page_no))
}

/// `btr_create(DICT_CLUSTERED | DICT_UNIVERSAL | DICT_IBUF).await` for space 0:
/// the ibuf header page (3) holding the ibuf tree segment, and the empty
/// ibuf tree root (4) with an empty ibuf free list.
pub async fn ibuf_tree_create<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<(), DbErr> {
    let space = 0;
    let hdr_page =
        fseg_create(io, space, 0, IBUF_HEADER + IBUF_TREE_SEG_HEADER)
            .await?
            .ok_or(DbErr::OutOfFileSpace)?;
    if hdr_page != FSP_IBUF_HEADER_PAGE_NO {
        return Err(DbErr::Corruption);
    }
    let root = fseg_alloc_free_page(
        io,
        space,
        FsegHeaderRef {
            page_no: hdr_page,
            off: IBUF_HEADER + IBUF_TREE_SEG_HEADER,
        },
        FSP_IBUF_TREE_ROOT_PAGE_NO,
        Direction::FspUp,
    )
    .await?;
    if root != FSP_IBUF_TREE_ROOT_PAGE_NO {
        return Err(DbErr::Corruption);
    }
    flst_init(
        io,
        space,
        FilAddr::new(root, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST),
    )
    .await?;
    index_root_page_init(io, space, root, DICT_IBUF_ID_MIN + u64::from(space))
        .await
}

/// Creates the system tablespace of a new database in `io`, as 1.0.6
/// `innobase_start_or_create` does with `create_new_db` (srv0start.c):
/// `fsp_header_init(0, size).await` with the insert buffer tree (pages 0..=4),
/// `trx_sys_create` (trx sys header page 5, first rollback segment page 6),
/// `dict_create` (dictionary header page 7, system index roots 8..=12) and
/// `trx_sys_create_doublewrite_buf` (32 fragment pages 13..=44 and the
/// doublewrite blocks 64..=191).
///
/// Space 0 must exist in `io` with at least `size` pages. 1.0.6 then also
/// creates SYS_FOREIGN and SYS_FOREIGN_COLS through internal SQL; that needs
/// B-tree inserts and is not done here.
pub async fn create_system_tablespace<IO: FspIo + ?Sized>(
    io: &mut IO,
    size: u32,
) -> Result<(), DbErr> {
    crate::fsp::fsp0fsp::fsp_header_init(io, 0, size, 0).await?;
    ibuf_tree_create(io).await?;
    crate::trx::trx0sys::trx_sysf_create(io)?;
    crate::dict::dict0boot::dict_hdr_create(io)?;
    crate::trx::trx0sys::trx_sys_create_doublewrite_buf(io)
}
