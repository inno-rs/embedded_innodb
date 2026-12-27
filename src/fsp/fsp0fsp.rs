//! File-space management (`fsp/fsp0fsp.c`, Embedded InnoDB 1.0.6).
//!
//! A tablespace is a sequence of 16 KiB pages grouped into 64-page
//! extents. Page 0 holds the space header ([`FspHeader`]) followed by the
//! extent descriptors ([`Xdes`]) of the first 256 extents; every
//! `UNIV_PAGE_SIZE`-th page holds the descriptors of the next 256 extents
//! (an `XDES` page) and the page after it is an insert buffer bitmap page.
//! Segments are described by inodes ([`Inode`]) on inode pages
//! ([`InodePage`]) and referred to by 10-byte segment headers
//! ([`FsegHeader`]).
//!
//! Extents are on one of the space lists `FSP_FREE`, `FSP_FREE_FRAG` (some
//! pages used as single "fragment" pages), `FSP_FULL_FRAG`, or belong to a
//! segment and are on its `FSEG_FREE`, `FSEG_NOT_FULL` or `FSEG_FULL`
//! list. A segment first takes up to 32 fragment pages, then whole
//! extents.
//!
//! Layout: ON_DISK.md section 3. The algorithms are ports of the 1.0.6
//! functions of the same name and run on any [`FspIo`]; they produce the
//! same bytes as 1.0.6 for the same sequence of calls.
//!
//! Compressed tablespaces (`FSP_SPACE_FLAGS` with a compressed page size
//! `zip_size`, [`FilePages::space_zip_size`]) use the same layout on pages
//! of `zip_size` bytes: every `zip_size`-th page is a descriptor page
//! holding `zip_size / 64` descriptors and followed by an ibuf bitmap
//! page of `zip_size * 4` bits, an inode page holds
//! `(zip_size - 60) / 192` inodes, and the file is extended by megabytes
//! of `zip_size` pages. Only the first `zip_size` bytes of such a page's
//! frame are used (they are what the buffer pool writes).
//!
//! Every modification is a logged write through [`FilePages::page_mut`]
//! (an [`MtrPage`](crate::mtr::mtr0mtr::MtrPage)) with the records 1.0.6
//! writes: `MLOG_1BYTE` for descriptor bitmap bytes, `MLOG_2BYTES` /
//! `MLOG_4BYTES` for header fields and list nodes, `MLOG_8BYTES` for
//! segment and extent ids, `MLOG_INIT_FILE_PAGE` for a new page and
//! `MLOG_IBUF_BITMAP_INIT` for an insert buffer bitmap page.
//!
//! Every entry point X-latches the space header page first. That stands in
//! for the space latch of 1.0.6 (`mtr_x_lock(fil_space_get_latch(space))`):
//! it serializes the file-space operations of a space, so their page
//! latches never deadlock among themselves.
//!
//! Not ported: `btr_search_drop_page_hash_when_freed` (there is no adaptive
//! hash index), and the call of the log free-limit checkpoint
//! (`log_fsp_current_free_limit_set_and_checkpoint`).

use std::mem::{offset_of, size_of};

use tracing::error;
use zerocopy::{
    FromBytes, Immutable, KnownLayout, Unaligned,
    big_endian::{U32, U64},
};

use crate::{
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_OFFSET, FIL_PAGE_SPACE_ID, FILL_NULL,
        FilHeader, FilPageType,
    },
    fsp::{
        fsp0io::FspIo,
        fsp0types::{
            AllocType, Direction, FSEG_HEADER_SIZE, FSP_EXTENT_SIZE,
            FSP_IBUF_BITMAP_OFFSET, SegHeader, fsp_flags_get_zip_size,
            fsp_page_size, fsp_zip_size_is_valid,
        },
    },
    fut::{
        fut0fut::{FilePages, PageLatch},
        fut0lst::{
            FilAddr, FlstBase, FlstNode, ListBase, ListNode, flst_add_last,
            flst_collect, flst_get_first, flst_get_len, flst_get_next_addr,
            flst_remove, flst_validate,
        },
    },
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE},
    log::{
        log0apply,
        log0recv::{MlogBody, MlogRecord},
    },
    mtr::{mtr0mtr::MtrPage, mtr0types::MlogType},
    page::page0types::{PageWrite, Sub, Unlogged, be, checked_range, set},
};
#[cfg(all(test, innodb_shuttle))]
use crate::{fsp::fsp0shuttle_tests, tests::test0shuttle::bug_is_planted};

pub use crate::fut::fut0lst::{FLST_BASE_NODE_SIZE, FLST_NODE_SIZE};

/// `FSEG_PAGE_DATA`: where segment-related data starts on a page.
pub const FSEG_PAGE_DATA: usize = FIL_PAGE_DATA;

const EXTENT: u32 = FSP_EXTENT_SIZE as u32;
const PAGE: u32 = UNIV_PAGE_SIZE as u32;

// ---------------------------------------------------------------------------
// Space header (page 0, at FSP_HEADER_OFFSET).

/// `FSP_HEADER_OFFSET`: the space header starts after the FIL header.
pub const FSP_HEADER_OFFSET: usize = FIL_PAGE_DATA;
/// `FSP_SPACE_ID`.
pub const FSP_SPACE_ID: usize = 0;
/// `FSP_NOT_USED`.
pub const FSP_NOT_USED: usize = 4;
/// `FSP_SIZE`: current size of the space in pages.
pub const FSP_SIZE: usize = 8;
/// `FSP_FREE_LIMIT`: the first page not yet added to the free lists.
pub const FSP_FREE_LIMIT: usize = 12;
/// `FSP_SPACE_FLAGS`.
pub const FSP_SPACE_FLAGS: usize = 16;
/// `FSP_FRAG_N_USED`: used pages in the `FSP_FREE_FRAG` extents.
pub const FSP_FRAG_N_USED: usize = 20;
/// `FSP_FREE`: base node of the list of free extents.
pub const FSP_FREE: usize = 24;
/// `FSP_FREE_FRAG`: base node of the extents with free fragment pages.
pub const FSP_FREE_FRAG: usize = 24 + FLST_BASE_NODE_SIZE;
/// `FSP_FULL_FRAG`: base node of the full fragment extents.
pub const FSP_FULL_FRAG: usize = 24 + 2 * FLST_BASE_NODE_SIZE;
/// `FSP_SEG_ID`: the next segment id (8 bytes).
pub const FSP_SEG_ID: usize = 24 + 3 * FLST_BASE_NODE_SIZE;
/// `FSP_SEG_INODES_FULL`: base node of the full inode pages.
pub const FSP_SEG_INODES_FULL: usize = 32 + 3 * FLST_BASE_NODE_SIZE;
/// `FSP_SEG_INODES_FREE`: base node of the inode pages with free slots.
pub const FSP_SEG_INODES_FREE: usize = 32 + 4 * FLST_BASE_NODE_SIZE;
/// `FSP_HEADER_SIZE`.
pub const FSP_HEADER_SIZE: usize = 32 + 5 * FLST_BASE_NODE_SIZE;
/// `FSP_FREE_ADD`: extents added to the free list at a time.
pub const FSP_FREE_ADD: u32 = 4;

/// The space header (`fsp_header_t`). [`SpacePage`] has it at its place in
/// page 0.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct SpaceHeader {
    /// `FSP_SPACE_ID`.
    pub space_id: U32,
    /// `FSP_NOT_USED`.
    pub not_used: U32,
    /// `FSP_SIZE`: current size of the space in pages.
    pub size: U32,
    /// `FSP_FREE_LIMIT`: the first page not yet added to the free lists.
    pub free_limit: U32,
    /// `FSP_SPACE_FLAGS`.
    pub space_flags: U32,
    /// `FSP_FRAG_N_USED`: used pages in the `FSP_FREE_FRAG` extents.
    pub frag_n_used: U32,
    /// `FSP_FREE`: the free extents.
    pub free: ListBase,
    /// `FSP_FREE_FRAG`: the extents with free fragment pages.
    pub free_frag: ListBase,
    /// `FSP_FULL_FRAG`: the full fragment extents.
    pub full_frag: ListBase,
    /// `FSP_SEG_ID`: the next segment id.
    pub seg_id: U64,
    /// `FSP_SEG_INODES_FULL`: the full inode pages.
    pub seg_inodes_full: ListBase,
    /// `FSP_SEG_INODES_FREE`: the inode pages with free slots.
    pub seg_inodes_free: ListBase,
}

/// The headers of page 0 of a space, from the start of the page to
/// `XDES_ARR_OFFSET`.
///
/// Like [`FilHeader`], the header structs of this module must not derive
/// `IntoBytes`.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct SpacePage {
    /// The FIL header.
    pub fil: FilHeader,
    /// The space header.
    pub fsp: SpaceHeader,
}

const _: () = {
    assert!(offset_of!(SpaceHeader, space_id) == FSP_SPACE_ID);
    assert!(offset_of!(SpaceHeader, not_used) == FSP_NOT_USED);
    assert!(offset_of!(SpaceHeader, size) == FSP_SIZE);
    assert!(offset_of!(SpaceHeader, free_limit) == FSP_FREE_LIMIT);
    assert!(offset_of!(SpaceHeader, space_flags) == FSP_SPACE_FLAGS);
    assert!(offset_of!(SpaceHeader, frag_n_used) == FSP_FRAG_N_USED);
    assert!(offset_of!(SpaceHeader, free) == FSP_FREE);
    assert!(offset_of!(SpaceHeader, free_frag) == FSP_FREE_FRAG);
    assert!(offset_of!(SpaceHeader, full_frag) == FSP_FULL_FRAG);
    assert!(offset_of!(SpaceHeader, seg_id) == FSP_SEG_ID);
    assert!(offset_of!(SpaceHeader, seg_inodes_full) == FSP_SEG_INODES_FULL);
    assert!(offset_of!(SpaceHeader, seg_inodes_free) == FSP_SEG_INODES_FREE);
    assert!(size_of::<SpaceHeader>() == FSP_HEADER_SIZE);
    assert!(offset_of!(SpacePage, fil) == 0);
    assert!(offset_of!(SpacePage, fsp) == FSP_HEADER_OFFSET);
    assert!(size_of::<SpacePage>() == XDES_ARR_OFFSET);
};

// ---------------------------------------------------------------------------
// Segment inode pages and inodes.

/// `FSEG_INODE_PAGE_NODE`: the inode page's node in the inode page lists.
pub const FSEG_INODE_PAGE_NODE: usize = FSEG_PAGE_DATA;
/// `FSEG_ARR_OFFSET`: the first inode on an inode page.
pub const FSEG_ARR_OFFSET: usize = FSEG_PAGE_DATA + FLST_NODE_SIZE;

/// `FSEG_ID`: segment id (8 bytes); 0 means the inode slot is unused.
pub const FSEG_ID: usize = 0;
/// `FSEG_NOT_FULL_N_USED`: used pages in the `FSEG_NOT_FULL` extents.
pub const FSEG_NOT_FULL_N_USED: usize = 8;
/// `FSEG_FREE`: base node of the segment's free extents.
pub const FSEG_FREE: usize = 12;
/// `FSEG_NOT_FULL`: base node of the segment's partly used extents.
pub const FSEG_NOT_FULL: usize = 12 + FLST_BASE_NODE_SIZE;
/// `FSEG_FULL`: base node of the segment's full extents.
pub const FSEG_FULL: usize = 12 + 2 * FLST_BASE_NODE_SIZE;
/// `FSEG_MAGIC_N`.
pub const FSEG_MAGIC_N: usize = 12 + 3 * FLST_BASE_NODE_SIZE;
/// `FSEG_FRAG_ARR`: the fragment page array.
pub const FSEG_FRAG_ARR: usize = 16 + 3 * FLST_BASE_NODE_SIZE;
/// `FSEG_FRAG_ARR_N_SLOTS`.
pub const FSEG_FRAG_ARR_N_SLOTS: usize = FSP_EXTENT_SIZE / 2;
/// `FSEG_FRAG_SLOT_SIZE`.
pub const FSEG_FRAG_SLOT_SIZE: usize = 4;
/// `FSEG_INODE_SIZE` = 192.
pub const FSEG_INODE_SIZE: usize =
    FSEG_FRAG_ARR + FSEG_FRAG_ARR_N_SLOTS * FSEG_FRAG_SLOT_SIZE;
/// `FSP_SEG_INODES_PER_PAGE` = 85 (uncompressed pages).
pub const FSP_SEG_INODES_PER_PAGE: usize = fsp_seg_inodes_per_page(0);

/// `FSP_SEG_INODES_PER_PAGE(zip_size)`: inodes on an inode page of a space
/// whose compressed page size is `zip_size` (0: uncompressed).
pub const fn fsp_seg_inodes_per_page(zip_size: usize) -> usize {
    (fsp_page_size(zip_size) - FSEG_ARR_OFFSET - 10) / FSEG_INODE_SIZE
}
/// `FSEG_MAGIC_N_VALUE`.
pub const FSEG_MAGIC_N_VALUE: u32 = 97937874;
/// The magic number `fsp_free_seg_inode` writes into a freed inode.
pub const FSEG_MAGIC_N_FREED: u32 = 0xfa05_1ce3;
/// `FSEG_FILLFACTOR`: a segment gets a new extent only if fewer than
/// 1/8 of its reserved pages are free.
pub const FSEG_FILLFACTOR: u32 = 8;
/// `FSEG_FRAG_LIMIT`: fragment pages a segment uses before extents.
pub const FSEG_FRAG_LIMIT: u32 = FSEG_FRAG_ARR_N_SLOTS as u32;
/// `FSEG_FREE_LIST_LIMIT`: extents a segment must have reserved before
/// its free list is filled ahead.
pub const FSEG_FREE_LIST_LIMIT: u32 = 40;
/// `FSEG_FREE_LIST_MAX_LEN`.
pub const FSEG_FREE_LIST_MAX_LEN: u32 = 4;

/// A segment inode (`fseg_inode_t`).
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct SegInode {
    /// `FSEG_ID`: 0 means the slot is unused.
    pub id: U64,
    /// `FSEG_NOT_FULL_N_USED`: used pages in the `FSEG_NOT_FULL` extents.
    pub not_full_n_used: U32,
    /// `FSEG_FREE`: the free extents.
    pub free: ListBase,
    /// `FSEG_NOT_FULL`: the partly used extents.
    pub not_full: ListBase,
    /// `FSEG_FULL`: the full extents.
    pub full: ListBase,
    /// `FSEG_MAGIC_N`.
    pub magic: U32,
    /// `FSEG_FRAG_ARR`: the fragment pages, `FIL_NULL` in free slots.
    pub frag_arr: [U32; FSEG_FRAG_ARR_N_SLOTS],
}

const _: () = {
    assert!(offset_of!(SegInode, id) == FSEG_ID);
    assert!(offset_of!(SegInode, not_full_n_used) == FSEG_NOT_FULL_N_USED);
    assert!(offset_of!(SegInode, free) == FSEG_FREE);
    assert!(offset_of!(SegInode, not_full) == FSEG_NOT_FULL);
    assert!(offset_of!(SegInode, full) == FSEG_FULL);
    assert!(offset_of!(SegInode, magic) == FSEG_MAGIC_N);
    assert!(offset_of!(SegInode, frag_arr) == FSEG_FRAG_ARR);
    assert!(size_of::<SegInode>() == FSEG_INODE_SIZE);
};

// ---------------------------------------------------------------------------
// Extent descriptors.

/// `XDES_ID`: the owning segment id, if the state is `XDES_FSEG`.
pub const XDES_ID: usize = 0;
/// `XDES_FLST_NODE`: the descriptor's list node.
pub const XDES_FLST_NODE: usize = 8;
/// `XDES_STATE`.
pub const XDES_STATE: usize = FLST_NODE_SIZE + 8;
/// `XDES_BITMAP`: 2 bits per page.
pub const XDES_BITMAP: usize = FLST_NODE_SIZE + 12;
/// `XDES_BITS_PER_PAGE`.
pub const XDES_BITS_PER_PAGE: usize = 2;
/// `XDES_FREE_BIT`: 1 if the page is free.
pub const XDES_FREE_BIT: usize = 0;
/// `XDES_CLEAN_BIT`: 1 if the page has no unflushed changes (unused).
pub const XDES_CLEAN_BIT: usize = 1;
/// `XDES_FREE`: the extent is on the space free list.
pub const XDES_FREE: u32 = 1;
/// `XDES_FREE_FRAG`: on the space free-fragment list.
pub const XDES_FREE_FRAG: u32 = 2;
/// `XDES_FULL_FRAG`: on the space full-fragment list.
pub const XDES_FULL_FRAG: u32 = 3;
/// `XDES_FSEG`: belongs to the segment `XDES_ID`.
pub const XDES_FSEG: u32 = 4;
/// `XDES_SIZE` = 40.
pub const XDES_SIZE: usize =
    XDES_BITMAP + (FSP_EXTENT_SIZE * XDES_BITS_PER_PAGE).div_ceil(8);
/// An extent descriptor (`xdes_t`).
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct ExtentDescr {
    /// `XDES_ID`: the owning segment id, if the state is `XDES_FSEG`.
    pub id: U64,
    /// `XDES_FLST_NODE`.
    pub node: ListNode,
    /// `XDES_STATE`.
    pub state: U32,
    /// `XDES_BITMAP`: 2 bits per page. See [`Xdes::bit`].
    pub bitmap: [u8; XDES_SIZE - XDES_BITMAP],
}

const _: () = {
    assert!(offset_of!(ExtentDescr, id) == XDES_ID);
    assert!(offset_of!(ExtentDescr, node) == XDES_FLST_NODE);
    assert!(offset_of!(ExtentDescr, state) == XDES_STATE);
    assert!(offset_of!(ExtentDescr, bitmap) == XDES_BITMAP);
    assert!(size_of::<ExtentDescr>() == XDES_SIZE);
};

/// `XDES_ARR_OFFSET`: the descriptor array on a descriptor page.
pub const XDES_ARR_OFFSET: usize = FSP_HEADER_OFFSET + FSP_HEADER_SIZE;
/// Descriptors on one descriptor page (uncompressed).
pub const XDES_PER_PAGE: usize = UNIV_PAGE_SIZE / FSP_EXTENT_SIZE;

/// Descriptors on one descriptor page of a space whose compressed page
/// size is `zip_size` (0: uncompressed).
pub const fn xdes_per_page(zip_size: usize) -> usize {
    fsp_page_size(zip_size) / FSP_EXTENT_SIZE
}

// ---------------------------------------------------------------------------
// Insert buffer bitmap page (initialized by fsp_fill_free_list).

pub use crate::log::log0apply::{IBUF_BITMAP, IBUF_BITS_PER_PAGE};

/// The space-header lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FspList {
    Free,
    FreeFrag,
    FullFrag,
    SegInodesFull,
    SegInodesFree,
}

impl FspList {
    /// Offset of the base node, relative to `FSP_HEADER_OFFSET`.
    pub const fn offset(self) -> usize {
        match self {
            FspList::Free => FSP_FREE,
            FspList::FreeFrag => FSP_FREE_FRAG,
            FspList::FullFrag => FSP_FULL_FRAG,
            FspList::SegInodesFull => FSP_SEG_INODES_FULL,
            FspList::SegInodesFree => FSP_SEG_INODES_FREE,
        }
    }

    /// File address of the base node (page 0).
    pub const fn base(self) -> FilAddr {
        FilAddr::new(0, FSP_HEADER_OFFSET + self.offset())
    }
}

/// The segment extent lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsegList {
    Free,
    NotFull,
    Full,
}

impl FsegList {
    /// Offset of the base node inside the inode.
    pub const fn offset(self) -> usize {
        match self {
            FsegList::Free => FSEG_FREE,
            FsegList::NotFull => FSEG_NOT_FULL,
            FsegList::Full => FSEG_FULL,
        }
    }
}

fn sub(b: &[u8], off: usize, len: usize) -> Result<&[u8], DbErr> {
    Ok(&b[checked_range(b.len(), off, len)?])
}

/// The compressed page size of `space` (0: uncompressed), checked to be
/// a valid size.
fn zip_size_of<IO: FilePages + ?Sized>(
    io: &IO,
    space: SpaceId,
) -> Result<usize, DbErr> {
    let z = io.space_zip_size(space)?;
    if !fsp_zip_size_is_valid(z) || (space == 0 && z != 0) {
        return Err(DbErr::Corruption);
    }
    Ok(z)
}

// ---------------------------------------------------------------------------
// Views.

/// The space header page (page 0): FIL header, space header and the first
/// extent descriptor array. Big-endian throughout.
pub struct FspHeader<B> {
    page: B,
}

impl<B: AsRef<[u8]>> FspHeader<B> {
    /// Wraps a whole page.
    pub fn new_checked(page: B) -> Result<Self, DbErr> {
        if page.as_ref().len() != UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(FspHeader { page })
    }

    fn fsp(&self) -> &SpaceHeader {
        &SpacePage::ref_from_prefix(self.page.as_ref()).expect("sized").0.fsp
    }

    /// `FSP_SPACE_ID`.
    pub fn space_id(&self) -> SpaceId {
        self.fsp().space_id.get()
    }

    /// `FSP_NOT_USED`.
    pub fn not_used(&self) -> u32 {
        self.fsp().not_used.get()
    }

    /// `FSP_SIZE`.
    pub fn size(&self) -> u32 {
        self.fsp().size.get()
    }

    /// `FSP_FREE_LIMIT`.
    pub fn free_limit(&self) -> u32 {
        self.fsp().free_limit.get()
    }

    /// `FSP_SPACE_FLAGS`.
    pub fn space_flags(&self) -> u32 {
        self.fsp().space_flags.get()
    }

    /// `FSP_FRAG_N_USED`.
    pub fn frag_n_used(&self) -> u32 {
        self.fsp().frag_n_used.get()
    }

    /// `FSP_SEG_ID`: the next segment id.
    pub fn seg_id(&self) -> u64 {
        self.fsp().seg_id.get()
    }

    /// The base node of `list`.
    pub fn list(&self, list: FspList) -> FlstBase<&[u8]> {
        FlstBase::new_checked(
            sub(
                self.page.as_ref(),
                FSP_HEADER_OFFSET + list.offset(),
                FLST_BASE_NODE_SIZE,
            )
            .expect("space header lists lie inside the page"),
        )
        .expect("sized above")
    }

    /// The descriptor of extent `i` (0..256) of this descriptor page.
    pub fn xdes(&self, i: usize) -> Result<Xdes<&[u8]>, DbErr> {
        xdes_on_page(self.page.as_ref(), i)
    }
}

impl<B: PageWrite> FspHeader<B> {
    pub fn set_space_id(&mut self, v: SpaceId) {
        set!(self.page, SpacePage, fsp.space_id, v)
    }

    pub fn set_not_used(&mut self, v: u32) {
        set!(self.page, SpacePage, fsp.not_used, v)
    }

    pub fn set_size(&mut self, v: u32) {
        set!(self.page, SpacePage, fsp.size, v)
    }

    pub fn set_free_limit(&mut self, v: u32) {
        set!(self.page, SpacePage, fsp.free_limit, v)
    }

    pub fn set_space_flags(&mut self, v: u32) {
        set!(self.page, SpacePage, fsp.space_flags, v)
    }

    pub fn set_frag_n_used(&mut self, v: u32) {
        set!(self.page, SpacePage, fsp.frag_n_used, v)
    }

    pub fn set_seg_id(&mut self, v: u64) {
        set!(self.page, SpacePage, fsp.seg_id, v)
    }

    /// The base node of `list`, mutably.
    pub fn list_mut(&mut self, list: FspList) -> FlstBase<Sub<&mut B>> {
        FlstBase::new_checked(Sub::new(
            &mut self.page,
            FSP_HEADER_OFFSET + list.offset(),
            FLST_BASE_NODE_SIZE,
        ))
        .expect("sized above")
    }
}

/// The descriptor `i` of the descriptor array on `page`.
pub fn xdes_on_page(page: &[u8], i: usize) -> Result<Xdes<&[u8]>, DbErr> {
    if i >= XDES_PER_PAGE {
        return Err(DbErr::Corruption);
    }
    Xdes::new_checked(sub(page, XDES_ARR_OFFSET + i * XDES_SIZE, XDES_SIZE)?)
}

/// An extent descriptor (`xdes_t`, 40 bytes).
pub struct Xdes<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> Xdes<B> {
    /// Wraps a slice that starts at the descriptor.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < XDES_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(Xdes { buf })
    }

    fn descr(&self) -> &ExtentDescr {
        ExtentDescr::ref_from_prefix(self.buf.as_ref()).expect("sized").0
    }

    /// `XDES_ID`.
    pub fn id(&self) -> u64 {
        self.descr().id.get()
    }

    /// The list node (`XDES_FLST_NODE`).
    pub fn node(&self) -> FlstNode<&[u8]> {
        FlstNode::new_checked(&self.buf.as_ref()[XDES_FLST_NODE..])
            .expect("sized")
    }

    /// `XDES_STATE` (0 if never initialized).
    pub fn state(&self) -> u32 {
        self.descr().state.get()
    }

    /// `xdes_get_bit`: bit `bit` (`XDES_FREE_BIT` / `XDES_CLEAN_BIT`) of
    /// page `offset` (0..64) of the extent.
    pub fn bit(&self, bit: usize, offset: usize) -> bool {
        debug_assert!(bit <= XDES_CLEAN_BIT && offset < FSP_EXTENT_SIZE);
        let index = bit + XDES_BITS_PER_PAGE * offset;
        (self.buf.as_ref()[XDES_BITMAP + index / 8] >> (index % 8)) & 1 == 1
    }

    /// `xdes_get_n_used`.
    pub fn n_used(&self) -> u32 {
        (0..FSP_EXTENT_SIZE).filter(|&i| !self.bit(XDES_FREE_BIT, i)).count()
            as u32
    }

    /// `xdes_is_free`.
    pub fn is_free(&self) -> bool {
        self.n_used() == 0
    }

    /// `xdes_is_full`.
    pub fn is_full(&self) -> bool {
        self.n_used() == EXTENT
    }

    /// `xdes_find_bit`: the first page from `hint` upwards, wrapping, whose
    /// `bit` equals `val`.
    pub fn find_bit(
        &self,
        bit: usize,
        val: bool,
        hint: usize,
    ) -> Option<usize> {
        (hint..FSP_EXTENT_SIZE)
            .chain(0..hint)
            .find(|&i| self.bit(bit, i) == val)
    }

    /// `xdes_find_bit_downward`: as [`Xdes::find_bit`], scanning down.
    pub fn find_bit_downward(
        &self,
        bit: usize,
        val: bool,
        hint: usize,
    ) -> Option<usize> {
        (0..=hint)
            .rev()
            .chain((hint + 1..FSP_EXTENT_SIZE).rev())
            .find(|&i| self.bit(bit, i) == val)
    }
}

impl<B: PageWrite> Xdes<B> {
    /// `XDES_ID` (`MLOG_8BYTES`).
    pub fn set_id(&mut self, id: u64) {
        set!(self.buf, ExtentDescr, id, id)
    }

    /// `xdes_set_state` (`MLOG_4BYTES`).
    pub fn set_state(&mut self, state: u32) {
        debug_assert!((XDES_FREE..=XDES_FSEG).contains(&state));
        set!(self.buf, ExtentDescr, state, state)
    }

    /// `xdes_set_bit`: rewrites the bitmap byte (`MLOG_1BYTE`).
    pub fn set_bit(&mut self, bit: usize, offset: usize, val: bool) {
        debug_assert!(bit <= XDES_CLEAN_BIT && offset < FSP_EXTENT_SIZE);
        let index = bit + XDES_BITS_PER_PAGE * offset;
        let at = XDES_BITMAP + index / 8;
        let mut b = self.buf.as_ref()[at];
        if val {
            b |= 1 << (index % 8);
        } else {
            b &= !(1 << (index % 8));
        }
        self.buf.write_u8(at, b)
    }

    /// `xdes_init`: every page free and clean (the bitmap as
    /// `MLOG_4BYTES` writes of all-ones, as 1.0.6), state `XDES_FREE`.
    pub fn init(&mut self) {
        let mut i = XDES_BITMAP;
        while i < XDES_SIZE {
            self.buf.write_u32(i, 0xFFFF_FFFF);
            i += 4;
        }
        self.set_state(XDES_FREE);
    }
}

/// A segment inode (`fseg_inode_t`, 192 bytes).
pub struct Inode<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> Inode<B> {
    /// Wraps a slice that starts at the inode.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < FSEG_INODE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(Inode { buf })
    }

    fn inode(&self) -> &SegInode {
        SegInode::ref_from_prefix(self.buf.as_ref()).expect("sized").0
    }

    /// `FSEG_ID` (0: unused slot).
    pub fn id(&self) -> u64 {
        self.inode().id.get()
    }

    /// `FSEG_NOT_FULL_N_USED`.
    pub fn not_full_n_used(&self) -> u32 {
        self.inode().not_full_n_used.get()
    }

    /// The base node of `list`.
    pub fn list(&self, list: FsegList) -> FlstBase<&[u8]> {
        FlstBase::new_checked(&self.buf.as_ref()[list.offset()..])
            .expect("sized")
    }

    /// `FSEG_MAGIC_N`.
    pub fn magic(&self) -> u32 {
        self.inode().magic.get()
    }

    /// `fseg_get_nth_frag_page_no`.
    pub fn frag_page(&self, n: usize) -> PageNo {
        self.inode().frag_arr[n].get()
    }

    /// The used fragment pages, in slot order.
    pub fn frag_pages(&self) -> Vec<PageNo> {
        (0..FSEG_FRAG_ARR_N_SLOTS)
            .map(|i| self.frag_page(i))
            .filter(|&p| p != FILL_NULL)
            .collect()
    }

    /// `fseg_find_free_frag_page_slot`.
    pub fn find_free_frag_slot(&self) -> Option<usize> {
        (0..FSEG_FRAG_ARR_N_SLOTS).find(|&i| self.frag_page(i) == FILL_NULL)
    }

    /// `fseg_find_last_used_frag_page_slot`.
    pub fn find_last_used_frag_slot(&self) -> Option<usize> {
        (0..FSEG_FRAG_ARR_N_SLOTS)
            .rev()
            .find(|&i| self.frag_page(i) != FILL_NULL)
    }

    /// `fseg_get_n_frag_pages`.
    pub fn n_frag_pages(&self) -> u32 {
        (0..FSEG_FRAG_ARR_N_SLOTS)
            .filter(|&i| self.frag_page(i) != FILL_NULL)
            .count() as u32
    }
}

impl<B: PageWrite> Inode<B> {
    /// `FSEG_ID` (`MLOG_8BYTES`).
    pub fn set_id(&mut self, id: u64) {
        set!(self.buf, SegInode, id, id)
    }

    /// `FSEG_NOT_FULL_N_USED` (`MLOG_4BYTES`).
    pub fn set_not_full_n_used(&mut self, v: u32) {
        set!(self.buf, SegInode, not_full_n_used, v)
    }

    /// `FSEG_MAGIC_N` (`MLOG_4BYTES`).
    pub fn set_magic(&mut self, v: u32) {
        set!(self.buf, SegInode, magic, v)
    }

    /// `fseg_set_nth_frag_page_no` (`MLOG_4BYTES`).
    pub fn set_frag_page(&mut self, n: usize, page_no: PageNo) {
        self.buf.write_u32(FSEG_FRAG_ARR + n * FSEG_FRAG_SLOT_SIZE, page_no)
    }

    /// The base node of `list`, mutably.
    pub fn list_mut(&mut self, list: FsegList) -> FlstBase<Sub<&mut B>> {
        FlstBase::new_checked(Sub::new(
            &mut self.buf,
            list.offset(),
            FLST_BASE_NODE_SIZE,
        ))
        .expect("sized")
    }
}

/// A segment inode page (`FIL_PAGE_INODE`).
pub struct InodePage<B> {
    page: B,
    /// `FSP_SEG_INODES_PER_PAGE(zip_size)`.
    n_inodes: usize,
}

impl<B: AsRef<[u8]>> InodePage<B> {
    /// Wraps a whole page of an uncompressed space.
    pub fn new_checked(page: B) -> Result<Self, DbErr> {
        Self::new_checked_zip(page, 0)
    }

    /// Wraps a whole page (frame) of a space whose compressed page size is
    /// `zip_size` (0: uncompressed).
    pub fn new_checked_zip(page: B, zip_size: usize) -> Result<Self, DbErr> {
        if page.as_ref().len() != UNIV_PAGE_SIZE
            || !fsp_zip_size_is_valid(zip_size)
        {
            return Err(DbErr::Corruption);
        }
        Ok(InodePage { page, n_inodes: fsp_seg_inodes_per_page(zip_size) })
    }

    /// `FSP_SEG_INODES_PER_PAGE(zip_size)` of this page.
    pub fn n_inodes(&self) -> usize {
        self.n_inodes
    }

    /// The page's node in `FSP_SEG_INODES_FULL` / `FSP_SEG_INODES_FREE`.
    pub fn node(&self) -> FlstNode<&[u8]> {
        FlstNode::new_checked(&self.page.as_ref()[FSEG_INODE_PAGE_NODE..])
            .expect("sized")
    }

    /// `fsp_seg_inode_page_get_nth_inode`.
    pub fn inode(&self, i: usize) -> Result<Inode<&[u8]>, DbErr> {
        if i >= self.n_inodes {
            return Err(DbErr::Corruption);
        }
        Inode::new_checked(sub(
            self.page.as_ref(),
            FSEG_ARR_OFFSET + i * FSEG_INODE_SIZE,
            FSEG_INODE_SIZE,
        )?)
    }

    /// `fsp_seg_inode_page_find_used`.
    pub fn find_used(&self) -> Option<usize> {
        (0..self.n_inodes)
            .find(|&i| self.inode(i).map(|n| n.id() != 0).unwrap_or(false))
    }

    /// `fsp_seg_inode_page_find_free` from slot `from` upwards.
    pub fn find_free(&self, from: usize) -> Option<usize> {
        (from..self.n_inodes)
            .find(|&i| self.inode(i).map(|n| n.id() == 0).unwrap_or(false))
    }
}

impl<B: PageWrite> InodePage<B> {
    /// Inode `i`, mutably.
    pub fn inode_mut(
        &mut self,
        i: usize,
    ) -> Result<Inode<Sub<&mut B>>, DbErr> {
        if i >= self.n_inodes {
            return Err(DbErr::Corruption);
        }
        Inode::new_checked(Sub::new(
            &mut self.page,
            FSEG_ARR_OFFSET + i * FSEG_INODE_SIZE,
            FSEG_INODE_SIZE,
        ))
    }
}

/// A file segment header (`fseg_header_t`, 10 bytes).
pub struct FsegHeader<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> FsegHeader<B> {
    /// Wraps a slice that starts at the header.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < FSEG_HEADER_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(FsegHeader { buf })
    }

    fn seg(&self) -> &SegHeader {
        SegHeader::ref_from_prefix(self.buf.as_ref()).expect("sized").0
    }

    /// `FSEG_HDR_SPACE`.
    pub fn space(&self) -> SpaceId {
        self.seg().space.get()
    }

    /// `FSEG_HDR_PAGE_NO`: page of the inode.
    pub fn page_no(&self) -> PageNo {
        self.seg().page_no.get()
    }

    /// `FSEG_HDR_OFFSET`: byte offset of the inode.
    pub fn offset(&self) -> u16 {
        self.seg().offset.get()
    }

    /// The inode's address.
    pub fn inode_addr(&self) -> InodeRef {
        InodeRef { page_no: self.page_no(), off: self.offset() as usize }
    }
}

impl<B: PageWrite> FsegHeader<B> {
    /// Points the header at `inode` (`MLOG_2BYTES` offset, `MLOG_4BYTES`
    /// page and space, in the order of `fseg_create_general`).
    pub fn set(&mut self, space: SpaceId, inode: InodeRef) {
        set!(self.buf, SegHeader, offset, inode.off as u16);
        set!(self.buf, SegHeader, page_no, inode.page_no);
        set!(self.buf, SegHeader, space, space);
    }
}

// ---------------------------------------------------------------------------
// Addresses of descriptors, inodes and segment headers.

/// Where an extent descriptor lives: descriptor page and byte offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XdesRef {
    pub page_no: PageNo,
    pub off: usize,
}

impl XdesRef {
    /// The descriptor's list node.
    pub fn node(self) -> FilAddr {
        FilAddr::new(self.page_no, self.off + XDES_FLST_NODE)
    }

    /// `xdes_lst_get_descriptor`: the descriptor whose node is `node`.
    pub fn from_node(node: FilAddr) -> Result<XdesRef, DbErr> {
        let off =
            node.off().checked_sub(XDES_FLST_NODE).ok_or(DbErr::Corruption)?;
        if node.is_null()
            || off < XDES_ARR_OFFSET
            || !(off - XDES_ARR_OFFSET).is_multiple_of(XDES_SIZE)
            || (off - XDES_ARR_OFFSET) / XDES_SIZE >= XDES_PER_PAGE
        {
            return Err(DbErr::Corruption);
        }
        Ok(XdesRef { page_no: node.page_no, off })
    }

    /// `xdes_get_offset`: the first page of the extent.
    pub fn first_page(self) -> PageNo {
        self.page_no
            + ((self.off - XDES_ARR_OFFSET) / XDES_SIZE) as u32 * EXTENT
    }
}

/// Where a segment inode lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InodeRef {
    pub page_no: PageNo,
    pub off: usize,
}

impl InodeRef {
    /// Base node of the segment list `list`.
    pub fn list(self, list: FsegList) -> FilAddr {
        FilAddr::new(self.page_no, self.off + list.offset())
    }

    pub(crate) fn slot(self) -> Result<usize, DbErr> {
        let rel =
            self.off.checked_sub(FSEG_ARR_OFFSET).ok_or(DbErr::Corruption)?;
        if rel % FSEG_INODE_SIZE != 0
            || rel / FSEG_INODE_SIZE >= FSP_SEG_INODES_PER_PAGE
        {
            return Err(DbErr::Corruption);
        }
        Ok(rel / FSEG_INODE_SIZE)
    }
}

/// Where a segment header lives: page and byte offset (the space is passed
/// separately, as the C functions take it from the page).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsegHeaderRef {
    pub page_no: PageNo,
    pub off: usize,
}

// ---------------------------------------------------------------------------
// Page access helpers.

async fn header<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<FspHeader<&[u8]>, DbErr> {
    let h = FspHeader::new_checked(io.page(space, 0).await?)?;
    if h.space_id() != space {
        return Err(DbErr::Corruption);
    }
    Ok(h)
}

async fn header_mut<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<FspHeader<MtrPage<'_>>, DbErr> {
    let h = FspHeader::new_checked(io.page_mut(space, 0).await?)?;
    if h.space_id() != space {
        return Err(DbErr::Corruption);
    }
    Ok(h)
}

/// The descriptor at `x`.
pub async fn xdes_at<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    x: XdesRef,
) -> Result<Xdes<&[u8]>, DbErr> {
    let p = io.page(space, x.page_no).await?;
    Xdes::new_checked(sub(p, x.off, XDES_SIZE)?)
}

async fn xdes_mut<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    x: XdesRef,
) -> Result<Xdes<Sub<MtrPage<'_>>>, DbErr> {
    let p = io.page_mut(space, x.page_no).await?;
    checked_range(UNIV_PAGE_SIZE, x.off, XDES_SIZE)?;
    Xdes::new_checked(Sub::new(p, x.off, XDES_SIZE))
}

/// The inode at `i`.
pub async fn inode_at<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    i: InodeRef,
) -> Result<Inode<&[u8]>, DbErr> {
    let p = io.page(space, i.page_no).await?;
    Inode::new_checked(sub(p, i.off, FSEG_INODE_SIZE)?)
}

async fn inode_mut<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    i: InodeRef,
) -> Result<Inode<Sub<MtrPage<'_>>>, DbErr> {
    let p = io.page_mut(space, i.page_no).await?;
    checked_range(UNIV_PAGE_SIZE, i.off, FSEG_INODE_SIZE)?;
    Inode::new_checked(Sub::new(p, i.off, FSEG_INODE_SIZE))
}

async fn set_page_type<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
    ty: FilPageType,
) -> Result<(), DbErr> {
    let mut p = io.page_mut(space, page_no).await?;
    set!(p, FilHeader, page_type, ty as u16);
    Ok(())
}

// ---------------------------------------------------------------------------
// Page initialization.

pub use crate::log::log0apply::fsp_init_file_page_low;

/// `fsp_init_file_page`: [`fsp_init_file_page_low`] (page number, space id,
/// LSN fields), logged as `MLOG_INIT_FILE_PAGE`. A page of a compressed
/// space is zeroed entirely, frame and compressed image, before the page
/// number and space id are set in both (the `page_zip` branch).
pub fn fsp_init_file_page(p: &mut MtrPage<'_>) {
    let id = p.page_id();
    p.logged_zip(
        MlogRecord::new(
            MlogType::MLogInitFilePage,
            id.space_id,
            id.page_no,
            MlogBody::Empty,
        ),
        |b, zip| match zip {
            None => fsp_init_file_page_low(b, id.space_id, id.page_no),
            Some(z) => {
                log0apply::fsp_init_file_page_low_zip(
                    b,
                    id.space_id,
                    id.page_no,
                );
                z.data.fill(0);
                z.data[FIL_PAGE_OFFSET..FIL_PAGE_OFFSET + 4]
                    .copy_from_slice(&b[FIL_PAGE_OFFSET..FIL_PAGE_OFFSET + 4]);
                z.data[FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4]
                    .copy_from_slice(
                        &b[FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4],
                    );
            }
        },
    )
}

/// `buf_page_create` + `fsp_init_file_page`.
async fn create_and_init_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
) -> Result<(), DbErr> {
    let mut p = io.page_create(space, page_no).await?;
    fsp_init_file_page(&mut p);
    Ok(())
}

/// `ibuf_bitmap_page_init`: page type `IBUF_BITMAP` and a zeroed bitmap
/// (4 bits per page of the group, `UNIV_PAGE_SIZE` or `zip_size` pages),
/// logged as `MLOG_IBUF_BITMAP_INIT`. The rest of the page is left as is.
pub fn ibuf_bitmap_page_init(p: &mut MtrPage<'_>) {
    let id = p.page_id();
    let zip_size = p.zip_size();
    p.logged(
        MlogRecord::new(
            MlogType::MLogIbufBitmapInit,
            id.space_id,
            id.page_no,
            MlogBody::Empty,
        ),
        |b| log0apply::ibuf_bitmap_page_init_zip(b, zip_size),
    )
}

/// `fsp_header_init_fields`: writes only the space id and flags (used past
/// the buffer pool when `fil` creates a new `.ibd` file).
pub fn fsp_header_init_fields(page: &mut [u8], space: SpaceId, flags: u32) {
    let mut p = Unlogged(page);
    set!(p, SpacePage, fsp.space_id, space);
    set!(p, SpacePage, fsp.space_flags, flags);
}

/// `fsp_header_get_space_id`: the space id stored on a first page, or
/// `None` if the header and FIL copies disagree.
pub fn fsp_header_get_space_id(page: &[u8]) -> Option<SpaceId> {
    let fsp_id = be::u32_at(page, FSP_HEADER_OFFSET + FSP_SPACE_ID).ok()?;
    let id = FilHeader::ref_from_prefix(page).ok()?.0.space_id.get();
    (id == fsp_id).then_some(id)
}

/// `fsp_header_get_flags`.
pub fn fsp_header_get_flags(page: &[u8]) -> Option<u32> {
    be::u32_at(page, FSP_HEADER_OFFSET + FSP_SPACE_FLAGS).ok()
}

// ---------------------------------------------------------------------------
// Space header.

/// `fsp_header_init`: initializes the space header of a new space of `size`
/// pages and its first extent descriptor page and ibuf bitmap page. For a
/// single-table space only the first extent is described; for the system
/// space up to `FSP_FREE_ADD` more extents are added to the free list.
///
/// For the system space 1.0.6 then creates the insert buffer tree
/// (`btr_create(DICT_IBUF).await`); that is [`super::fsp0sys::ibuf_tree_create`],
/// which the system tablespace creation calls right after this.
pub async fn fsp_header_init<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    size: u32,
    flags: u32,
) -> Result<(), DbErr> {
    // The pages are created with the page size of the space's flags, so
    // they must agree with the flags written here.
    if fsp_flags_get_zip_size(flags)? != zip_size_of(io, space)? {
        error!("fsp_header_init: flags {flags:#x} do not match space {space}");
        return Err(DbErr::Corruption);
    }
    create_and_init_page(io, space, 0).await?;
    {
        let mut p = io.page_mut(space, 0).await?;
        set!(p, FilHeader, page_type, FilPageType::FspHdr as u16);
        let mut h = FspHeader::new_checked(p)?;
        h.set_space_id(space);
        h.set_not_used(0);
        h.set_size(size);
        h.set_free_limit(0);
        h.set_space_flags(flags);
        h.set_frag_n_used(0);
        for l in [
            FspList::Free,
            FspList::FreeFrag,
            FspList::FullFrag,
            FspList::SegInodesFull,
            FspList::SegInodesFree,
        ] {
            h.list_mut(l).init();
        }
        h.set_seg_id(1);
    }
    fsp_fill_free_list(io, space != 0, space).await
}

/// `fsp_header_inc_size`.
pub async fn fsp_header_inc_size<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    size_inc: u32,
) -> Result<(), DbErr> {
    let mut h = header_mut(io, space).await?;
    let size = h.size();
    h.set_size(size + size_inc);
    Ok(())
}

/// `fsp_header_get_free_limit` for space 0: the free limit in MiB.
pub async fn fsp_header_get_free_limit<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<u32, DbErr> {
    Ok(header(io, 0).await?.free_limit() / (1024 * 1024 / PAGE))
}

/// `fsp_header_get_tablespace_size` for space 0.
pub async fn fsp_header_get_tablespace_size<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<u32, DbErr> {
    Ok(header(io, 0).await?.size())
}

/// `fsp_try_extend_data_file_with_pages`: extends a single-table space so
/// that `page_no` fits.
async fn fsp_try_extend_data_file_with_pages<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
) -> Result<bool, DbErr> {
    if space == 0 {
        return Err(DbErr::Corruption);
    }
    let size = header(io, space).await?.size();
    if page_no < size {
        return Err(DbErr::Corruption);
    }
    let (success, actual) = io.extend_space(space, page_no + 1).await?;
    header_mut(io, space).await?.set_size(actual);
    Ok(success)
}

/// `fsp_try_extend_data_file`: extends the space (for space 0, its last,
/// auto-extending file). Returns `(false, _)` if the space cannot be
/// extended at all, else `(true, pages added)` as measured by the header.
pub async fn fsp_try_extend_data_file<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<(bool, u32), DbErr> {
    let autoextend = io.sys_autoextend();
    if space == 0 && autoextend.is_none() {
        error!(
            "data file(s) ran out of space; add a data file or use autoextend"
        );
        return Ok((false, 0));
    }
    let mut size = header(io, space).await?.size();
    let zip_size = zip_size_of(io, space)?;
    // One megabyte in pages of the space.
    let mb = (1024 * 1024 / fsp_page_size(zip_size)) as u32;
    let old_size = size;
    let size_increase = if let (0, Some(a)) = (space, autoextend) {
        if a.last_file_size_max == 0 {
            a.increment
        } else {
            if a.last_file_size_max < a.last_file_size {
                error!(
                    "last data file size is {}, max size allowed {}",
                    a.last_file_size, a.last_file_size_max
                );
            }
            // ulint arithmetic: a negative difference wraps to a huge
            // value and is then capped at the increment.
            a.last_file_size_max
                .checked_sub(a.last_file_size)
                .map_or(a.increment, |d| d.min(a.increment))
        }
    } else {
        // Single-table spaces grow one extent at a time, then by
        // FSP_FREE_ADD extents; the "extent" is a megabyte of the space's
        // pages (64 uncompressed pages, 1024 pages of 1 KiB).
        let extent_size = EXTENT * (PAGE / fsp_page_size(zip_size) as u32);
        if size < extent_size {
            if !fsp_try_extend_data_file_with_pages(io, space, extent_size - 1)
                .await?
            {
                let new_size = header(io, space).await?.size();
                return Ok((false, new_size.saturating_sub(old_size)));
            }
            size = extent_size;
        }
        if size < 32 * extent_size {
            extent_size
        } else {
            FSP_FREE_ADD * extent_size
        }
    };
    if size_increase == 0 {
        return Ok((true, 0));
    }
    let (_, actual) = io.extend_space(space, size + size_increase).await?;
    // Fragments of a whole megabyte are ignored in the header.
    let new_size = actual / mb * mb;
    header_mut(io, space).await?.set_size(new_size);
    Ok((true, new_size.saturating_sub(old_size)))
}

/// `fsp_fill_free_list`: adds extents above the free limit to the free
/// lists (at most `FSP_FREE_ADD` to `FSP_FREE`). An extent that holds a
/// descriptor page goes to `FSP_FREE_FRAG` with its first two pages (the
/// descriptor page and the ibuf bitmap page) marked used.
pub async fn fsp_fill_free_list<IO: FspIo + ?Sized>(
    io: &mut IO,
    init_space: bool,
    space: SpaceId,
) -> Result<(), DbErr> {
    let (mut size, limit) = {
        let h = header(io, space).await?;
        (h.size(), h.free_limit())
    };
    let zip_size = zip_size_of(io, space)?;
    let page_size = fsp_page_size(zip_size) as u32;

    if space == 0
        && io.sys_autoextend().is_some()
        && size < limit + EXTENT * FSP_FREE_ADD
    {
        fsp_try_extend_data_file(io, space).await?;
        size = header(io, space).await?.size();
    }
    if space != 0 && !init_space && size < limit + EXTENT * FSP_FREE_ADD {
        fsp_try_extend_data_file(io, space).await?;
        size = header(io, space).await?.size();
    }

    let mut i = limit;
    let mut count = 0;
    while (init_space && i < 1) || (i + EXTENT <= size && count < FSP_FREE_ADD)
    {
        let init_xdes = i % page_size == 0;
        header_mut(io, space).await?.set_free_limit(i + EXTENT);

        if init_xdes {
            if i > 0 {
                create_and_init_page(io, space, i).await?;
                set_page_type(io, space, i, FilPageType::Xdes).await?;
            }
            let bitmap = i + FSP_IBUF_BITMAP_OFFSET;
            create_and_init_page(io, space, bitmap).await?;
            ibuf_bitmap_page_init(&mut io.page_mut(space, bitmap).await?);
        }

        let descr = xdes_get_descriptor_with_space_hdr(io, space, i)
            .await?
            .ok_or(DbErr::Corruption)?;
        xdes_mut(io, space, descr).await?.init();

        if init_xdes {
            {
                let mut x = xdes_mut(io, space, descr).await?;
                x.set_bit(XDES_FREE_BIT, 0, false);
                x.set_bit(
                    XDES_FREE_BIT,
                    FSP_IBUF_BITMAP_OFFSET as usize,
                    false,
                );
                x.set_state(XDES_FREE_FRAG);
            }
            flst_add_last(io, space, FspList::FreeFrag.base(), descr.node())
                .await?;
            let mut h = header_mut(io, space).await?;
            let n = h.frag_n_used();
            h.set_frag_n_used(n + 2);
        } else {
            flst_add_last(io, space, FspList::Free.base(), descr.node())
                .await?;
            count += 1;
        }
        i += EXTENT;
    }
    Ok(())
}

/// `xdes_calc_descriptor_page`: the descriptor page of page `offset` of
/// a space whose compressed page size is `zip_size` (0: uncompressed).
pub const fn xdes_calc_descriptor_page(
    zip_size: usize,
    offset: PageNo,
) -> PageNo {
    offset & !(fsp_page_size(zip_size) as u32 - 1)
}

/// `xdes_calc_descriptor_index`: the descriptor of page `offset` on its
/// descriptor page.
pub const fn xdes_calc_descriptor_index(
    zip_size: usize,
    offset: PageNo,
) -> usize {
    ((offset % fsp_page_size(zip_size) as u32) / EXTENT) as usize
}

/// `xdes_get_descriptor_with_space_hdr` / `xdes_get_descriptor`: the
/// descriptor of the extent of page `offset`, or `None` if the page is past
/// the space size or above the free limit. If `offset` equals the free
/// limit, the free list is filled first.
// Boxed: fsp_fill_free_list looks descriptors up through here (async
// recursion).
pub fn xdes_get_descriptor_with_space_hdr<'a, IO: FspIo + ?Sized>(
    io: &'a mut IO,
    space: SpaceId,
    offset: PageNo,
) -> crate::buf::pool::runtime::BoxFuture<'a, Result<Option<XdesRef>, DbErr>> {
    Box::pin(async move {
        let (limit, size) = {
            let h = header(io, space).await?;
            (h.free_limit(), h.size())
        };
        let zip_size = zip_size_of(io, space)?;
        if offset >= size || offset > limit {
            return Ok(None);
        }
        if offset == limit {
            fsp_fill_free_list(io, false, space).await?;
        }
        Ok(Some(XdesRef {
            page_no: xdes_calc_descriptor_page(zip_size, offset),
            off: XDES_ARR_OFFSET
                + XDES_SIZE * xdes_calc_descriptor_index(zip_size, offset),
        }))
    })
}

/// `xdes_get_descriptor`.
pub async fn xdes_get_descriptor<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    offset: PageNo,
) -> Result<Option<XdesRef>, DbErr> {
    xdes_get_descriptor_with_space_hdr(io, space, offset).await
}

/// `mtr_x_lock(fil_space_get_latch(space), mtr)`: X-latches the space
/// header page, which serializes the file-space operations of `space`
/// (module docs).
pub async fn fsp_lock_space<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<(), DbErr> {
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(fsp0shuttle_tests::SPACE_NOT_LOCKED) {
        return Ok(());
    }
    io.latch_page(PageId { space_id: space, page_no: 0 }, PageLatch::X).await
}

/// 1.0.6 frees excess pages of the insert buffer free list when a segment
/// operation takes the system tablespace latch for the first time in a
/// mini-transaction (`rw_lock_get_x_lock_count(latch) == 1`). The latch
/// is page 0 here, and the ibuf works in mini-transactions of its own
/// that X-latch page 0, so this runs before it is taken.
async fn ibuf_free_excess_pages_if_first<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<(), DbErr> {
    if space == 0
        && io.page_latch(PageId { space_id: 0, page_no: 0 }).is_none()
    {
        io.ibuf_free_excess_pages().await?;
    }
    Ok(())
}

/// [`FspIo::note_buffered_pages`] for the group that a page near `hint` is
/// allocated in if there is room.
async fn note_buffered_pages<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hint: PageNo,
) -> Result<bool, DbErr> {
    match header(io, space).await?.free_limit() {
        // There are no bitmap pages yet.
        0 => Ok(true),
        limit if hint < limit => io.note_buffered_pages(space, hint).await,
        _ => io.note_buffered_pages(space, 0).await,
    }
}

/// The same for the first `n` extents of each list, from which pages are
/// allocated if there is no room near the hint.
async fn note_buffered_pages_of<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    lists: &[FilAddr],
    n: u32,
) -> Result<(), DbErr> {
    let group = fsp_page_size(zip_size_of(io, space)?) as u32;
    if header(io, space).await?.free_limit() <= group || io.has_changes() {
        return Ok(());
    }
    for &list in lists {
        let mut node = flst_get_first(io, space, list).await?;
        for _ in 0..n {
            if node.is_null() {
                break;
            }
            let d = XdesRef::from_node(node)?;
            note_buffered_pages(io, space, d.first_page()).await?;
            node = flst_get_next_addr(io, space, node).await?;
        }
    }
    Ok(())
}

/// Notes the buffered pages where up to `n_ext` extents or pages are allocated,
/// near `hint`, in the segments of `inodes` or elsewhere. A reservation does
/// this without a segment. Called before the first change ([`FspIo::note_buffered_pages`]).
pub async fn fsp_note_segments<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inodes: &[InodeRef],
    hint: PageNo,
    n_ext: u32,
) -> Result<(), DbErr> {
    fsp_lock_space(io, space).await?;
    let limit = header(io, space).await?.free_limit();
    for hint in [hint, 0, limit.saturating_sub(1)] {
        note_buffered_pages(io, space, hint).await?;
    }
    for inode in inodes {
        let lists = [FsegList::NotFull, FsegList::Free].map(|l| inode.list(l));
        note_buffered_pages_of(io, space, &lists, n_ext).await?;
    }
    let lists = [FspList::Free, FspList::FreeFrag].map(FspList::base);
    note_buffered_pages_of(io, space, &lists, n_ext).await
}

fn must<T>(v: Option<T>) -> Result<T, DbErr> {
    v.ok_or(DbErr::Corruption)
}

// ---------------------------------------------------------------------------
// Extents and fragment pages of the space.

/// `fsp_alloc_free_extent`: takes a free extent off `FSP_FREE`, preferably
/// the one of `hint`.
pub async fn fsp_alloc_free_extent<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hint: PageNo,
) -> Result<Option<XdesRef>, DbErr> {
    let hinted = xdes_get_descriptor_with_space_hdr(io, space, hint).await?;
    let descr = match hinted {
        Some(d) if xdes_at(io, space, d).await?.state() == XDES_FREE => d,
        _ => {
            let mut first =
                flst_get_first(io, space, FspList::Free.base()).await?;
            if first.is_null() {
                fsp_fill_free_list(io, false, space).await?;
                first =
                    flst_get_first(io, space, FspList::Free.base()).await?;
            }
            if first.is_null() {
                return Ok(None);
            }
            XdesRef::from_node(first)?
        }
    };
    flst_remove(io, space, FspList::Free.base(), descr.node()).await?;
    Ok(Some(descr))
}

/// `fsp_alloc_free_page`: allocates a single fragment page, preferably
/// `hint`. Returns `FIL_NULL` if the space is full.
pub async fn fsp_alloc_free_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    mut hint: PageNo,
) -> Result<PageNo, DbErr> {
    let hinted = xdes_get_descriptor_with_space_hdr(io, space, hint).await?;
    let descr = match hinted {
        Some(d) if xdes_at(io, space, d).await?.state() == XDES_FREE_FRAG => d,
        _ => {
            let first =
                flst_get_first(io, space, FspList::FreeFrag.base()).await?;
            let d = if first.is_null() {
                // Take a free extent; the allocation may as a side effect
                // add an extent holding a descriptor page to FREE_FRAG.
                let Some(d) = fsp_alloc_free_extent(io, space, hint).await?
                else {
                    return Ok(FILL_NULL);
                };
                xdes_mut(io, space, d).await?.set_state(XDES_FREE_FRAG);
                flst_add_last(io, space, FspList::FreeFrag.base(), d.node())
                    .await?;
                d
            } else {
                XdesRef::from_node(first)?
            };
            hint = 0;
            d
        }
    };

    let Some(mut free) = xdes_at(io, space, descr).await?.find_bit(
        XDES_FREE_BIT,
        true,
        (hint % EXTENT) as usize,
    ) else {
        error!("fsp_alloc_free_page: no free page in a FREE_FRAG extent");
        return Err(DbErr::Corruption);
    };
    let mut page_no = descr.first_page() + free as u32;

    let space_size = header(io, space).await?.size();
    if space_size <= page_no {
        // A single-table space whose size is still < 64 pages.
        if space == 0 {
            return Err(DbErr::Corruption);
        }
        if page_no >= EXTENT {
            error!(
                "trying to extend a single-table tablespace {space} by single \
                 page(s) though the space size {space_size}; page no {page_no}"
            );
            return Ok(FILL_NULL);
        }
        if !fsp_try_extend_data_file_with_pages(io, space, page_no).await? {
            // 1.0.6 gives up, but there may be a free page before the hint,
            // and it may have been reserved.
            let d = xdes_at(io, space, descr).await?;
            free = d.find_bit(XDES_FREE_BIT, true, 0).unwrap_or(free);
            page_no = descr.first_page() + free as u32;
            if header(io, space).await?.size() <= page_no {
                return Ok(FILL_NULL);
            }
        }
    }

    xdes_mut(io, space, descr).await?.set_bit(XDES_FREE_BIT, free, false);
    let frag_n_used = {
        let mut h = header_mut(io, space).await?;
        let n = h.frag_n_used() + 1;
        h.set_frag_n_used(n);
        n
    };
    if xdes_at(io, space, descr).await?.is_full() {
        flst_remove(io, space, FspList::FreeFrag.base(), descr.node()).await?;
        xdes_mut(io, space, descr).await?.set_state(XDES_FULL_FRAG);
        flst_add_last(io, space, FspList::FullFrag.base(), descr.node())
            .await?;
        header_mut(io, space).await?.set_frag_n_used(frag_n_used - EXTENT);
    }

    create_and_init_page(io, space, page_no).await?;
    Ok(page_no)
}

/// `fsp_free_page`: frees a fragment page.
pub async fn fsp_free_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page: PageNo,
) -> Result<(), DbErr> {
    let descr =
        must(xdes_get_descriptor_with_space_hdr(io, space, page).await?)?;
    let state = xdes_at(io, space, descr).await?.state();
    if state != XDES_FREE_FRAG && state != XDES_FULL_FRAG {
        error!("extent descriptor of page {page} has state {state}");
        // 1.0.6 tolerates freeing a page of a free extent.
        return if state == XDES_FREE {
            Ok(())
        } else {
            Err(DbErr::Corruption)
        };
    }
    let bit = (page % EXTENT) as usize;
    if xdes_at(io, space, descr).await?.bit(XDES_FREE_BIT, bit) {
        error!("extent descriptor of page {page} says it is free");
        return Ok(());
    }
    {
        let mut x = xdes_mut(io, space, descr).await?;
        x.set_bit(XDES_FREE_BIT, bit, true);
        x.set_bit(XDES_CLEAN_BIT, bit, true);
    }
    let frag_n_used = header(io, space).await?.frag_n_used();
    if state == XDES_FULL_FRAG {
        flst_remove(io, space, FspList::FullFrag.base(), descr.node()).await?;
        xdes_mut(io, space, descr).await?.set_state(XDES_FREE_FRAG);
        flst_add_last(io, space, FspList::FreeFrag.base(), descr.node())
            .await?;
        header_mut(io, space).await?.set_frag_n_used(frag_n_used + EXTENT - 1);
    } else {
        if frag_n_used == 0 {
            return Err(DbErr::Corruption);
        }
        header_mut(io, space).await?.set_frag_n_used(frag_n_used - 1);
    }
    if xdes_at(io, space, descr).await?.is_free() {
        flst_remove(io, space, FspList::FreeFrag.base(), descr.node()).await?;
        fsp_free_extent(io, space, page).await?;
    }
    Ok(())
}

/// `fsp_free_extent`: returns the extent of `page` to `FSP_FREE`.
pub async fn fsp_free_extent<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page: PageNo,
) -> Result<(), DbErr> {
    let descr =
        must(xdes_get_descriptor_with_space_hdr(io, space, page).await?)?;
    if xdes_at(io, space, descr).await?.state() == XDES_FREE {
        return Err(DbErr::Corruption);
    }
    xdes_mut(io, space, descr).await?.init();
    flst_add_last(io, space, FspList::Free.base(), descr.node()).await
}

// ---------------------------------------------------------------------------
// Segment inodes.

/// `fsp_alloc_seg_inode_page`: allocates a new inode page.
async fn fsp_alloc_seg_inode_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<bool, DbErr> {
    let page_no = fsp_alloc_free_page(io, space, 0).await?;
    if page_no == FILL_NULL {
        return Ok(false);
    }
    {
        let zip_size = zip_size_of(io, space)?;
        let mut p = io.page_mut(space, page_no).await?;
        set!(p, FilHeader, page_type, FilPageType::Inode as u16);
        let mut ip = InodePage::new_checked_zip(p, zip_size)?;
        for i in 0..ip.n_inodes() {
            ip.inode_mut(i)?.set_id(0);
        }
    }
    flst_add_last(
        io,
        space,
        FspList::SegInodesFree.base(),
        FilAddr::new(page_no, FSEG_INODE_PAGE_NODE),
    )
    .await?;
    Ok(true)
}

/// `fsp_alloc_seg_inode`: takes a free inode slot, allocating an inode
/// page if needed.
async fn fsp_alloc_seg_inode<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<Option<InodeRef>, DbErr> {
    if flst_get_len(io, space, FspList::SegInodesFree.base()).await? == 0
        && !fsp_alloc_seg_inode_page(io, space).await?
    {
        return Ok(None);
    }
    let page_no = flst_get_first(io, space, FspList::SegInodesFree.base())
        .await?
        .page_no;
    let zip_size = zip_size_of(io, space)?;
    let (n, more) = {
        let ip = InodePage::new_checked_zip(
            io.page(space, page_no).await?,
            zip_size,
        )?;
        let n = must(ip.find_free(0))?;
        (n, ip.find_free(n + 1).is_some())
    };
    let node = FilAddr::new(page_no, FSEG_INODE_PAGE_NODE);
    if !more {
        flst_remove(io, space, FspList::SegInodesFree.base(), node).await?;
        flst_add_last(io, space, FspList::SegInodesFull.base(), node).await?;
    }
    Ok(Some(InodeRef { page_no, off: FSEG_ARR_OFFSET + n * FSEG_INODE_SIZE }))
}

/// `fsp_free_seg_inode`.
async fn fsp_free_seg_inode<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
) -> Result<(), DbErr> {
    let node = FilAddr::new(inode.page_no, FSEG_INODE_PAGE_NODE);
    let zip_size = zip_size_of(io, space)?;
    let had_free = InodePage::new_checked_zip(
        io.page(space, inode.page_no).await?,
        zip_size,
    )?
    .find_free(0)
    .is_some();
    if !had_free {
        flst_remove(io, space, FspList::SegInodesFull.base(), node).await?;
        flst_add_last(io, space, FspList::SegInodesFree.base(), node).await?;
    }
    {
        let mut i = inode_mut(io, space, inode).await?;
        i.set_id(0);
        i.set_magic(FSEG_MAGIC_N_FREED);
    }
    let any_used = InodePage::new_checked_zip(
        io.page(space, inode.page_no).await?,
        zip_size,
    )?
    .find_used()
    .is_some();
    if !any_used {
        flst_remove(io, space, FspList::SegInodesFree.base(), node).await?;
        fsp_free_page(io, space, inode.page_no).await?;
    }
    Ok(())
}

/// The segment header at `hdr`.
pub async fn fseg_header_at<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<FsegHeader<&[u8]>, DbErr> {
    let p = io.page(space, hdr.page_no).await?;
    FsegHeader::new_checked(sub(p, hdr.off, FSEG_HEADER_SIZE)?)
}

/// `fseg_inode_try_get`: the inode of the segment whose header is at
/// `hdr`, or `None` if it has been freed.
pub async fn fseg_inode_try_get<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<Option<InodeRef>, DbErr> {
    let addr = fseg_header_at(io, space, hdr).await?.inode_addr();
    addr.slot()?;
    let i = inode_at(io, space, addr).await?;
    if i.id() == 0 {
        return Ok(None);
    }
    if i.magic() != FSEG_MAGIC_N_VALUE {
        return Err(DbErr::Corruption);
    }
    Ok(Some(addr))
}

/// The id of the segment whose header is at `hdr`, or `None` if its inode is
/// free or not an inode any more.
pub async fn fseg_id<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<Option<u64>, DbErr> {
    fsp_lock_space(io, space).await?;
    match fseg_inode_try_get(io, space, hdr).await {
        Ok(Some(inode)) => Ok(Some(inode_at(io, space, inode).await?.id())),
        Ok(None) | Err(DbErr::Corruption) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `fseg_inode_get`.
pub async fn fseg_inode_get<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<InodeRef, DbErr> {
    must(fseg_inode_try_get(io, space, hdr).await?)
}

// ---------------------------------------------------------------------------
// Segments.

/// `fseg_create_general`: creates a segment whose header is placed at
/// `byte_offset` of `page`; if `page` is 0, a new page is allocated to the
/// segment for the header (and gets page type `SYS`). Returns the page of
/// the header, or `None` if there was no space.
pub async fn fseg_create_general<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page: PageNo,
    byte_offset: usize,
    has_done_reservation: bool,
) -> Result<Option<PageNo>, DbErr> {
    ibuf_free_excess_pages_if_first(io, space).await?;
    fsp_lock_space(io, space).await?;
    note_buffered_pages(io, space, 0).await?;
    if byte_offset + FSEG_HEADER_SIZE > UNIV_PAGE_SIZE - 8 {
        return Err(DbErr::Corruption);
    }
    let mut n_reserved = 0;
    if !has_done_reservation {
        let (ok, n) =
            fsp_reserve_free_extents(io, space, 2, AllocType::Normal).await?;
        if !ok {
            return Ok(None);
        }
        n_reserved = n;
    }
    let res = fseg_create_low(io, space, page, byte_offset).await;
    if !has_done_reservation {
        io.release_free_extents(space, n_reserved);
    }
    res
}

async fn fseg_create_low<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    mut page: PageNo,
    byte_offset: usize,
) -> Result<Option<PageNo>, DbErr> {
    let Some(inode) = fsp_alloc_seg_inode(io, space).await? else {
        return Ok(None);
    };
    let seg_id = {
        let mut h = header_mut(io, space).await?;
        let id = h.seg_id();
        h.set_seg_id(id + 1);
        id
    };
    {
        let mut i = inode_mut(io, space, inode).await?;
        i.set_id(seg_id);
        i.set_not_full_n_used(0);
        i.list_mut(FsegList::Free).init();
        i.list_mut(FsegList::NotFull).init();
        i.list_mut(FsegList::Full).init();
        i.set_magic(FSEG_MAGIC_N_VALUE);
        for n in 0..FSEG_FRAG_ARR_N_SLOTS {
            i.set_frag_page(n, FILL_NULL);
        }
    }
    if page == 0 {
        page = fseg_alloc_free_page_low(io, space, inode, 0, Direction::FspUp)
            .await?;
        if page == FILL_NULL {
            fsp_free_seg_inode(io, space, inode).await?;
            return Ok(None);
        }
        set_page_type(io, space, page, FilPageType::Sys).await?;
    }
    let p = io.page_mut(space, page).await?;
    checked_range(UNIV_PAGE_SIZE, byte_offset, FSEG_HEADER_SIZE)?;
    FsegHeader::new_checked(Sub::new(p, byte_offset, FSEG_HEADER_SIZE))?
        .set(space, inode);
    Ok(Some(page))
}

/// `fseg_create`.
pub async fn fseg_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page: PageNo,
    byte_offset: usize,
) -> Result<Option<PageNo>, DbErr> {
    fseg_create_general(io, space, page, byte_offset, false).await
}

/// `fseg_n_reserved_pages_low`: `(reserved, used)` pages of the segment.
pub async fn fseg_n_reserved_pages_low<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
) -> Result<(u32, u32), DbErr> {
    let i = inode_at(io, space, inode).await?;
    let frag = i.n_frag_pages();
    let free = i.list(FsegList::Free).len();
    let not_full = i.list(FsegList::NotFull).len();
    let full = i.list(FsegList::Full).len();
    let used = i.not_full_n_used() + EXTENT * full + frag;
    let reserved = frag + EXTENT * (free + not_full + full);
    Ok((reserved, used))
}

/// `fseg_n_reserved_pages`: `(reserved, used)` of the segment at `hdr`.
pub async fn fseg_n_reserved_pages<IO: FilePages + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<(u32, u32), DbErr> {
    let inode = fseg_inode_get(io, space, hdr).await?;
    fseg_n_reserved_pages_low(io, space, inode).await
}

/// `fseg_fill_free_list`: puts up to `FSEG_FREE_LIST_MAX_LEN` consecutive
/// free extents from `hint` on the segment free list, if the segment is big
/// enough and its free list is empty.
async fn fseg_fill_free_list<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
    mut hint: PageNo,
) -> Result<(), DbErr> {
    let (reserved, _) = fseg_n_reserved_pages_low(io, space, inode).await?;
    if reserved < FSEG_FREE_LIST_LIMIT * EXTENT {
        return Ok(());
    }
    if flst_get_len(io, space, inode.list(FsegList::Free)).await? > 0 {
        return Ok(());
    }
    let seg_id = inode_at(io, space, inode).await?.id();
    for _ in 0..FSEG_FREE_LIST_MAX_LEN {
        match xdes_get_descriptor(io, space, hint).await? {
            Some(d) if xdes_at(io, space, d).await?.state() == XDES_FREE => {}
            _ => return Ok(()),
        }
        let d = must(fsp_alloc_free_extent(io, space, hint).await?)?;
        {
            let mut x = xdes_mut(io, space, d).await?;
            x.set_state(XDES_FSEG);
            x.set_id(seg_id);
        }
        flst_add_last(io, space, inode.list(FsegList::Free), d.node()).await?;
        hint += EXTENT;
    }
    Ok(())
}

/// `fseg_alloc_free_extent`: an extent for the segment, from its free list
/// or else from the space. The extent stays on the segment free list.
async fn fseg_alloc_free_extent<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
) -> Result<Option<XdesRef>, DbErr> {
    if flst_get_len(io, space, inode.list(FsegList::Free)).await? > 0 {
        let first =
            flst_get_first(io, space, inode.list(FsegList::Free)).await?;
        return Ok(Some(XdesRef::from_node(first)?));
    }
    let Some(d) = fsp_alloc_free_extent(io, space, 0).await? else {
        return Ok(None);
    };
    let seg_id = inode_at(io, space, inode).await?.id();
    {
        let mut x = xdes_mut(io, space, d).await?;
        x.set_state(XDES_FSEG);
        x.set_id(seg_id);
    }
    flst_add_last(io, space, inode.list(FsegList::Free), d.node()).await?;
    fseg_fill_free_list(io, space, inode, d.first_page() + EXTENT).await?;
    Ok(Some(d))
}

/// `fseg_alloc_free_page_low`: the 1.0.6 allocation strategy (hinted page
/// in an own extent; a new extent at the hint; any own extent in the given
/// direction; same extent as the hint; any free page of the segment; a
/// fragment page while fewer than 32 pages are used; else a new extent).
/// Returns `FIL_NULL` if no page could be allocated.
pub async fn fseg_alloc_free_page_low<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
    mut hint: PageNo,
    direction: Direction,
) -> Result<PageNo, DbErr> {
    let seg_id = {
        let i = inode_at(io, space, inode).await?;
        if i.magic() != FSEG_MAGIC_N_VALUE {
            return Err(DbErr::Corruption);
        }
        i.id()
    };
    let (reserved, used) = fseg_n_reserved_pages_low(io, space, inode).await?;
    let descr =
        match xdes_get_descriptor_with_space_hdr(io, space, hint).await? {
            Some(d) => d,
            None => {
                // Hint outside the space or too far above the free limit.
                hint = 0;
                must(xdes_get_descriptor(io, space, hint).await?)?
            }
        };
    let (d_state, d_id, d_hint_free, d_full) = {
        let x = xdes_at(io, space, descr).await?;
        (
            x.state(),
            x.id(),
            x.bit(XDES_FREE_BIT, (hint % EXTENT) as usize),
            x.is_full(),
        )
    };
    let fill_ok = (reserved - used) < reserved / FSEG_FILLFACTOR
        && used >= FSEG_FRAG_LIMIT;

    let mut frag_page_allocated = false;
    let ret_page: PageNo;
    let mut ret_descr: Option<XdesRef> = None;

    if d_state == XDES_FSEG && d_id == seg_id && d_hint_free {
        // 1. The hinted page.
        ret_descr = Some(descr);
        ret_page = hint;
    } else if d_state == XDES_FREE && fill_ok {
        // 2. Allocate the free extent of the hint and take the hinted page.
        let d = must(fsp_alloc_free_extent(io, space, hint).await?)?;
        if d != descr {
            return Err(DbErr::Corruption);
        }
        {
            let mut x = xdes_mut(io, space, d).await?;
            x.set_state(XDES_FSEG);
            x.set_id(seg_id);
        }
        flst_add_last(io, space, inode.list(FsegList::Free), d.node()).await?;
        fseg_fill_free_list(io, space, inode, hint + EXTENT).await?;
        ret_descr = Some(d);
        ret_page = hint;
    } else if let Some(d) = if direction != Direction::FspNoDir && fill_ok {
        fseg_alloc_free_extent(io, space, inode).await?
    } else {
        None
    } {
        // 3. Any free extent; its lowest or highest page by direction.
        ret_descr = Some(d);
        ret_page = d.first_page()
            + if direction == Direction::FspDown { EXTENT - 1 } else { 0 };
    } else if d_state == XDES_FSEG && d_id == seg_id && !d_full {
        // 4. A page of the hinted extent, which belongs to the segment.
        let free = must(xdes_at(io, space, descr).await?.find_bit(
            XDES_FREE_BIT,
            true,
            (hint % EXTENT) as usize,
        ))?;
        ret_descr = Some(descr);
        ret_page = descr.first_page() + free as u32;
    } else if reserved - used > 0 {
        // 5. Any unused page of the segment.
        let first = if flst_get_len(io, space, inode.list(FsegList::NotFull))
            .await?
            > 0
        {
            flst_get_first(io, space, inode.list(FsegList::NotFull)).await?
        } else if flst_get_len(io, space, inode.list(FsegList::Free)).await?
            > 0
        {
            flst_get_first(io, space, inode.list(FsegList::Free)).await?
        } else {
            return Err(DbErr::Corruption);
        };
        let d = XdesRef::from_node(first)?;
        let free = must(xdes_at(io, space, d).await?.find_bit(
            XDES_FREE_BIT,
            true,
            0,
        ))?;
        ret_descr = Some(d);
        ret_page = d.first_page() + free as u32;
    } else if used < FSEG_FRAG_LIMIT {
        // 6. A fragment page from the space.
        ret_page = fsp_alloc_free_page(io, space, hint).await?;
        frag_page_allocated = true;
        if ret_page != FILL_NULL {
            let mut i = inode_mut(io, space, inode).await?;
            let n = must(i.find_free_frag_slot())?;
            i.set_frag_page(n, ret_page);
        }
    } else {
        // 7. A new extent; its first page.
        match fseg_alloc_free_extent(io, space, inode).await? {
            Some(d) => {
                ret_descr = Some(d);
                ret_page = d.first_page();
            }
            None => ret_page = FILL_NULL,
        }
    }

    if ret_page == FILL_NULL {
        return Ok(FILL_NULL);
    }

    if space != 0 {
        let space_size = io.space_size(space).await?;
        if space_size <= ret_page {
            // A single-table space whose size is still < 64 pages.
            if ret_page >= EXTENT {
                error!(
                    "(2) trying to extend a single-table tablespace {space} \
                     by single page(s) though the space size {space_size}; \
                     page no {ret_page}"
                );
                return Ok(FILL_NULL);
            }
            if !fsp_try_extend_data_file_with_pages(io, space, ret_page)
                .await?
            {
                return Ok(FILL_NULL);
            }
        }
    }

    if !frag_page_allocated {
        create_and_init_page(io, space, ret_page).await?;
        let d = must(ret_descr)?;
        if must(xdes_get_descriptor(io, space, ret_page).await?)? != d
            || !xdes_at(io, space, d)
                .await?
                .bit(XDES_FREE_BIT, (ret_page % EXTENT) as usize)
        {
            return Err(DbErr::Corruption);
        }
        fseg_mark_page_used(io, space, inode, ret_page).await?;
    }
    Ok(ret_page)
}

/// `fseg_alloc_free_page_general`: allocates a page for the segment whose
/// header is at `hdr`. Unless the caller has already reserved extents
/// (`has_done_reservation`), 2 extents are reserved for the operation.
/// Returns `FIL_NULL` if no page could be allocated.
pub async fn fseg_alloc_free_page_general<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
    hint: PageNo,
    direction: Direction,
    has_done_reservation: bool,
) -> Result<PageNo, DbErr> {
    ibuf_free_excess_pages_if_first(io, space).await?;
    fsp_lock_space(io, space).await?;
    let inode = fseg_inode_get(io, space, hdr).await?;
    let mut n_reserved = 0;
    if has_done_reservation {
        note_buffered_pages(io, space, hint).await?;
    } else {
        fsp_note_segments(io, space, &[inode], hint, 2).await?;
        let (ok, n) =
            fsp_reserve_free_extents(io, space, 2, AllocType::Normal).await?;
        if !ok {
            return Ok(FILL_NULL);
        }
        n_reserved = n;
    }
    let res =
        fseg_alloc_free_page_low(io, space, inode, hint, direction).await;
    if !has_done_reservation {
        io.release_free_extents(space, n_reserved);
    }
    res
}

/// [`fseg_alloc_free_page_general`] for the segment of `inode`, without
/// looking at its header. The caller has reserved extents. After a change, the
/// hint is only followed to pages whose entries in the insert buffer are known.
pub async fn fseg_alloc_free_page_of<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
    hint: PageNo,
    direction: Direction,
) -> Result<PageNo, DbErr> {
    ibuf_free_excess_pages_if_first(io, space).await?;
    fsp_lock_space(io, space).await?;
    let known = note_buffered_pages(io, space, hint).await?;
    let hint = if known { hint } else { 0 };
    fseg_alloc_free_page_low(io, space, inode, hint, direction).await
}

/// `fseg_alloc_free_page`.
pub async fn fseg_alloc_free_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
    hint: PageNo,
    direction: Direction,
) -> Result<PageNo, DbErr> {
    fseg_alloc_free_page_general(io, space, hdr, hint, direction, false).await
}

/// `fsp_reserve_free_pages`: for a single-table space of fewer than 32
/// pages, makes sure 2 more pages fit in the first extent.
async fn fsp_reserve_free_pages<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    size: u32,
    n_pages: u32,
) -> Result<bool, DbErr> {
    if space == 0 || size >= EXTENT / 2 {
        return Err(DbErr::Corruption);
    }
    let descr = must(xdes_get_descriptor_with_space_hdr(io, space, 0).await?)?;
    let n_used = xdes_at(io, space, descr).await?.n_used();
    if n_used > size {
        return Err(DbErr::Corruption);
    }
    if size >= n_used + n_pages {
        return Ok(true);
    }
    fsp_try_extend_data_file_with_pages(io, space, n_used + n_pages - 1).await
}

/// Free extents counted for reservations: the free list plus the extents
/// above the free limit, minus one, minus those holding descriptor pages
/// (one per `zip_size` or `UNIV_PAGE_SIZE` pages).
fn n_free_extents(
    size: u32,
    free_limit: u32,
    n_free_list_ext: u32,
    zip_size: usize,
) -> u32 {
    let mut n_free_up = size.saturating_sub(free_limit) / EXTENT;
    if n_free_up > 0 {
        n_free_up -= 1;
        n_free_up -= n_free_up / (fsp_page_size(zip_size) as u32 / EXTENT);
    }
    n_free_list_ext + n_free_up
}

/// `fsp_reserve_free_extents`: reserves `n_ext` free extents for an
/// operation that may use several pages (for example a B-tree split),
/// extending the space if needed. `FSP_NORMAL` keeps 2 extents + 1% of the
/// space back, `FSP_UNDO` 1 extent + 0.5%, `FSP_CLEANING` nothing.
/// Returns whether the reservation succeeded and the number of extents to
/// release with [`FspIo::release_free_extents`] (0 for spaces of fewer than
/// 32 pages).
pub async fn fsp_reserve_free_extents<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    n_ext: u32,
    alloc_type: AllocType,
) -> Result<(bool, u32), DbErr> {
    fsp_reserve_free_extents_or_pages(io, space, n_ext, 2, alloc_type).await
}

/// Whether the space has fewer than 32 pages. Extents can't be reserved there.
pub async fn fsp_has_no_extents<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<bool, DbErr> {
    Ok(header(io, space).await?.size() < EXTENT / 2)
}

/// The same for an operation that may need more than two pages: a space of
/// fewer than 32 pages has no extents to reserve, but must have `n_pages`
/// unused pages. (1.0.6 always takes two.)
pub async fn fsp_reserve_free_extents_or_pages<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    n_ext: u32,
    n_pages: u32,
    alloc_type: AllocType,
) -> Result<(bool, u32), DbErr> {
    // The file may grow, which is a change.
    fsp_note_segments(io, space, &[], 0, n_ext).await?;
    loop {
        let (size, free_limit) = {
            let h = header(io, space).await?;
            (h.size(), h.free_limit())
        };
        let zip_size = zip_size_of(io, space)?;
        if size < EXTENT / 2 {
            return Ok((
                fsp_reserve_free_pages(io, space, size, n_pages).await?,
                0,
            ));
        }
        let n_free_list_ext =
            flst_get_len(io, space, FspList::Free.base()).await?;
        let n_free =
            n_free_extents(size, free_limit, n_free_list_ext, zip_size);
        let enough = match alloc_type {
            AllocType::Normal => {
                n_free > 2 + ((size / EXTENT) * 2) / 200 + n_ext
            }
            AllocType::Undo => n_free > 1 + (size / EXTENT) / 200 + n_ext,
            AllocType::Cleaning => true,
        };
        if enough && io.reserve_free_extents(space, n_free, n_ext) {
            return Ok((true, n_ext));
        }
        let (success, added) = fsp_try_extend_data_file(io, space).await?;
        if !(success && added > 0) {
            return Ok((false, n_ext));
        }
    }
}

/// `fsp_get_available_space_in_free_extents`: kilobytes that can still be
/// used in free extents, after the `FSP_NORMAL` safety margin.
pub async fn fsp_get_available_space_in_free_extents<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<u64, DbErr> {
    let (size, free_limit) = {
        let h = header(io, space).await?;
        (h.size(), h.free_limit())
    };
    let n_free_list_ext =
        flst_get_len(io, space, FspList::Free.base()).await?;
    if size < EXTENT {
        return Ok(0);
    }
    let zip_size = zip_size_of(io, space)?;
    let n_free = n_free_extents(size, free_limit, n_free_list_ext, zip_size);
    let reserve = 2 + ((size / EXTENT) * 2) / 200;
    if reserve > n_free {
        return Ok(0);
    }
    Ok(u64::from(n_free - reserve)
        * u64::from(EXTENT)
        * (fsp_page_size(zip_size) as u64 / 1024))
}

/// `fseg_mark_page_used`: marks a page of an extent of the segment used,
/// moving the extent between the segment lists as needed.
async fn fseg_mark_page_used<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
    page: PageNo,
) -> Result<(), DbErr> {
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(fsp0shuttle_tests::PAGE_NOT_MARKED) {
        return Ok(());
    }
    let descr = must(xdes_get_descriptor(io, space, page).await?)?;
    if xdes_at(io, space, descr).await?.is_free() {
        flst_remove(io, space, inode.list(FsegList::Free), descr.node())
            .await?;
        flst_add_last(io, space, inode.list(FsegList::NotFull), descr.node())
            .await?;
    }
    xdes_mut(io, space, descr).await?.set_bit(
        XDES_FREE_BIT,
        (page % EXTENT) as usize,
        false,
    );
    let n = inode_at(io, space, inode).await?.not_full_n_used() + 1;
    inode_mut(io, space, inode).await?.set_not_full_n_used(n);
    if xdes_at(io, space, descr).await?.is_full() {
        flst_remove(io, space, inode.list(FsegList::NotFull), descr.node())
            .await?;
        flst_add_last(io, space, inode.list(FsegList::Full), descr.node())
            .await?;
        inode_mut(io, space, inode).await?.set_not_full_n_used(n - EXTENT);
    }
    Ok(())
}

/// `fseg_free_page_low`.
async fn fseg_free_page_low<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
    page: PageNo,
) -> Result<(), DbErr> {
    let descr = must(xdes_get_descriptor(io, space, page).await?)?;
    let bit = (page % EXTENT) as usize;
    let (state, descr_id) = {
        let x = xdes_at(io, space, descr).await?;
        if x.bit(XDES_FREE_BIT, bit) {
            error!(
                "trying to free page {page} of space {space} though it is \
                 already marked free; the free space info is corrupt"
            );
            return Err(DbErr::Corruption);
        }
        (x.state(), x.id())
    };
    if state != XDES_FSEG {
        // A fragment page of the segment.
        let mut i = inode_mut(io, space, inode).await?;
        let slot = must(
            (0..FSEG_FRAG_ARR_N_SLOTS).find(|&n| i.frag_page(n) == page),
        )?;
        i.set_frag_page(slot, FILL_NULL);
        return fsp_free_page(io, space, page).await;
    }
    let seg_id = inode_at(io, space, inode).await?.id();
    if descr_id != seg_id {
        error!(
            "trying to free page {page} of space {space}, which belongs to \
             segment {descr_id}, not to segment {seg_id}"
        );
        return Err(DbErr::Corruption);
    }
    let n = inode_at(io, space, inode).await?.not_full_n_used();
    if xdes_at(io, space, descr).await?.is_full() {
        flst_remove(io, space, inode.list(FsegList::Full), descr.node())
            .await?;
        flst_add_last(io, space, inode.list(FsegList::NotFull), descr.node())
            .await?;
        inode_mut(io, space, inode).await?.set_not_full_n_used(n + EXTENT - 1);
    } else {
        if n == 0 {
            return Err(DbErr::Corruption);
        }
        inode_mut(io, space, inode).await?.set_not_full_n_used(n - 1);
    }
    {
        let mut x = xdes_mut(io, space, descr).await?;
        x.set_bit(XDES_FREE_BIT, bit, true);
        x.set_bit(XDES_CLEAN_BIT, bit, true);
    }
    if xdes_at(io, space, descr).await?.is_free() {
        flst_remove(io, space, inode.list(FsegList::NotFull), descr.node())
            .await?;
        fsp_free_extent(io, space, page).await?;
    }
    Ok(())
}

/// `fseg_free_page`: frees a page of the segment whose header is at `hdr`.
pub async fn fseg_free_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
    page: PageNo,
) -> Result<(), DbErr> {
    fsp_lock_space(io, space).await?;
    let inode = fseg_inode_get(io, space, hdr).await?;
    fseg_free_page_low(io, space, inode, page).await
}

/// [`fseg_free_page`] for the segment of `inode`, without looking at its
/// header.
pub async fn fseg_free_page_of<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
    page: PageNo,
) -> Result<(), DbErr> {
    fsp_lock_space(io, space).await?;
    fseg_free_page_low(io, space, inode, page).await
}

/// `fseg_free_extent`: frees a whole extent of the segment.
async fn fseg_free_extent<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
    page: PageNo,
) -> Result<(), DbErr> {
    let descr = must(xdes_get_descriptor(io, space, page).await?)?;
    let seg_id = inode_at(io, space, inode).await?.id();
    let (full, free, n_used) = {
        let x = xdes_at(io, space, descr).await?;
        if x.state() != XDES_FSEG || x.id() != seg_id {
            return Err(DbErr::Corruption);
        }
        (x.is_full(), x.is_free(), x.n_used())
    };
    if full {
        flst_remove(io, space, inode.list(FsegList::Full), descr.node())
            .await?;
    } else if free {
        flst_remove(io, space, inode.list(FsegList::Free), descr.node())
            .await?;
    } else {
        flst_remove(io, space, inode.list(FsegList::NotFull), descr.node())
            .await?;
        let n = inode_at(io, space, inode).await?.not_full_n_used();
        if n < n_used {
            return Err(DbErr::Corruption);
        }
        inode_mut(io, space, inode).await?.set_not_full_n_used(n - n_used);
    }
    fsp_free_extent(io, space, page).await
}

/// `fseg_get_first_extent`: the first extent of the segment, taking the
/// lists in the order `FSEG_FULL`, `FSEG_NOT_FULL`, `FSEG_FREE`.
async fn fseg_get_first_extent<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
) -> Result<Option<XdesRef>, DbErr> {
    for l in [FsegList::Full, FsegList::NotFull, FsegList::Free] {
        if flst_get_len(io, space, inode.list(l)).await? > 0 {
            let first = flst_get_first(io, space, inode.list(l)).await?;
            return Ok(Some(XdesRef::from_node(first)?));
        }
    }
    Ok(None)
}

/// `fseg_free_step`: frees part of a segment (one extent, or one or two
/// fragment pages). Call repeatedly, each time in a new mini-transaction,
/// until it returns `true`; the last step frees the inode. The header page
/// itself, if it is a fragment page of the segment, is freed last.
pub async fn fseg_free_step<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<bool, DbErr> {
    fsp_lock_space(io, space).await?;
    let descr = must(xdes_get_descriptor(io, space, hdr.page_no).await?)?;
    if xdes_at(io, space, descr)
        .await?
        .bit(XDES_FREE_BIT, (hdr.page_no % EXTENT) as usize)
    {
        // The header page has been freed already.
        return Err(DbErr::Corruption);
    }
    let Some(inode) = fseg_inode_try_get(io, space, hdr).await? else {
        error!(
            "double free of inode from space {space}, page {}",
            hdr.page_no
        );
        return Ok(true);
    };
    if let Some(d) = fseg_get_first_extent(io, space, inode).await? {
        fseg_free_extent(io, space, inode, d.first_page()).await?;
        return Ok(false);
    }
    let Some(n) = inode_at(io, space, inode).await?.find_last_used_frag_slot()
    else {
        fsp_free_seg_inode(io, space, inode).await?;
        return Ok(true);
    };
    let page = inode_at(io, space, inode).await?.frag_page(n);
    fseg_free_page_low(io, space, inode, page).await?;
    if inode_at(io, space, inode).await?.find_last_used_frag_slot().is_none() {
        fsp_free_seg_inode(io, space, inode).await?;
        return Ok(true);
    }
    Ok(false)
}

/// `fseg_free_step_not_header`: as [`fseg_free_step`], but leaves the
/// header page (which must be the segment's first fragment page). Returns
/// `true` when only the header page is left.
pub async fn fseg_free_step_not_header<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<bool, DbErr> {
    fsp_lock_space(io, space).await?;
    let inode = fseg_inode_get(io, space, hdr).await?;
    if let Some(d) = fseg_get_first_extent(io, space, inode).await? {
        fseg_free_extent(io, space, inode, d.first_page()).await?;
        return Ok(false);
    }
    let n =
        must(inode_at(io, space, inode).await?.find_last_used_frag_slot())?;
    let page_no = inode_at(io, space, inode).await?.frag_page(n);
    if page_no == hdr.page_no {
        return Ok(true);
    }
    fseg_free_page_low(io, space, inode, page_no).await?;
    Ok(false)
}

/// As [`fseg_free_step`], but leaves the last step, which also frees the
/// inode. Returns `true` when only that is left.
pub async fn fseg_free_step_not_last<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<bool, DbErr> {
    fsp_lock_space(io, space).await?;
    let inode = fseg_inode_get(io, space, hdr).await?;
    if fseg_get_first_extent(io, space, inode).await?.is_none()
        && inode_at(io, space, inode).await?.n_frag_pages() <= 1
    {
        return Ok(true);
    }
    fseg_free_step(io, space, hdr).await?;
    Ok(false)
}

/// Frees a whole segment with [`fseg_free_step`] (each step would be its
/// own mini-transaction in 1.0.6).
pub async fn fseg_free<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr: FsegHeaderRef,
) -> Result<(), DbErr> {
    while !fseg_free_step(io, space, hdr).await? {}
    Ok(())
}

// ---------------------------------------------------------------------------
// Validation (`fsp_validate`, `fseg_validate`).

fn verr(msg: String) -> DbErr {
    error!("fsp_validate: {msg}");
    DbErr::Fail(msg)
}

/// `fseg_validate_low`: the segment's lists are consistent with the
/// descriptors and `FSEG_NOT_FULL_N_USED`.
pub async fn fseg_validate<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
) -> Result<(), DbErr> {
    let (seg_id, not_full_n_used) = {
        let i = inode_at(io, space, inode).await?;
        if i.magic() != FSEG_MAGIC_N_VALUE {
            return Err(verr(format!("bad magic in inode {inode:?}")));
        }
        (i.id(), i.not_full_n_used())
    };
    let mut n_used2 = 0;
    for l in [FsegList::Free, FsegList::NotFull, FsegList::Full] {
        if !flst_validate(io, space, inode.list(l)).await? {
            return Err(verr(format!("segment {seg_id} list {l:?} broken")));
        }
        for node in flst_collect(io, space, inode.list(l)).await? {
            let d = XdesRef::from_node(node)?;
            let x = xdes_at(io, space, d).await?;
            let n = x.n_used();
            let ok = x.state() == XDES_FSEG
                && x.id() == seg_id
                && match l {
                    FsegList::Free => n == 0,
                    FsegList::NotFull => n > 0 && n < EXTENT,
                    FsegList::Full => n == EXTENT,
                };
            if !ok {
                return Err(verr(format!(
                    "segment {seg_id}: extent {} on {l:?} has state {} id {} \
                     used {n}",
                    d.first_page(),
                    x.state(),
                    x.id()
                )));
            }
            if l == FsegList::NotFull {
                n_used2 += n;
            }
        }
    }
    if n_used2 != not_full_n_used {
        return Err(verr(format!(
            "segment {seg_id}: NOT_FULL_N_USED {not_full_n_used}, counted {n_used2}"
        )));
    }
    Ok(())
}

/// `fsp_validate`: checks the space lists against the descriptors, the
/// segment lists of every used inode, `FSP_FRAG_N_USED`, and that every
/// extent below the free limit is on exactly one list.
pub async fn fsp_validate<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<(), DbErr> {
    let (size, free_limit, frag_n_used) = {
        let h = header(io, space).await?;
        (h.size(), h.free_limit(), h.frag_n_used())
    };
    if free_limit > size.max(1).next_multiple_of(EXTENT) {
        return Err(verr(format!("free limit {free_limit} > size {size}")));
    }
    let n_extents = free_limit.div_ceil(EXTENT) as usize;
    let mut seen = vec![false; n_extents];
    let mut mark = |d: XdesRef| -> Result<(), DbErr> {
        let e = (d.first_page() / EXTENT) as usize;
        if e >= seen.len() || std::mem::replace(&mut seen[e], true) {
            return Err(verr(format!(
                "extent {e} listed twice or above the limit"
            )));
        }
        Ok(())
    };

    let mut frag_used = 0;
    for (l, state) in [
        (FspList::Free, XDES_FREE),
        (FspList::FreeFrag, XDES_FREE_FRAG),
        (FspList::FullFrag, XDES_FULL_FRAG),
    ] {
        if !flst_validate(io, space, l.base()).await? {
            return Err(verr(format!("space list {l:?} broken")));
        }
        for node in flst_collect(io, space, l.base()).await? {
            let d = XdesRef::from_node(node)?;
            mark(d)?;
            let x = xdes_at(io, space, d).await?;
            let n = x.n_used();
            let ok = x.state() == state
                && match l {
                    FspList::Free => n == 0,
                    FspList::FreeFrag => n > 0 && n < EXTENT,
                    _ => n == EXTENT,
                };
            if !ok {
                return Err(verr(format!(
                    "extent {} on {l:?} has state {} used {n}",
                    d.first_page(),
                    x.state()
                )));
            }
            if l == FspList::FreeFrag {
                frag_used += n;
            }
        }
    }
    if frag_used != frag_n_used {
        return Err(verr(format!(
            "FRAG_N_USED {frag_n_used}, counted {frag_used}"
        )));
    }

    for l in [FspList::SegInodesFull, FspList::SegInodesFree] {
        if !flst_validate(io, space, l.base()).await? {
            return Err(verr(format!("space list {l:?} broken")));
        }
        let zip_size = zip_size_of(io, space)?;
        for node in flst_collect(io, space, l.base()).await? {
            let used: Vec<usize> = {
                let ip = InodePage::new_checked_zip(
                    io.page(space, node.page_no).await?,
                    zip_size,
                )?;
                let has_free = ip.find_free(0).is_some();
                if has_free != (l == FspList::SegInodesFree) {
                    return Err(verr(format!(
                        "inode page {} on the wrong list {l:?}",
                        node.page_no
                    )));
                }
                (0..ip.n_inodes())
                    .filter(|&i| {
                        ip.inode(i).map(|n| n.id() != 0).unwrap_or(false)
                    })
                    .collect()
            };
            for i in used {
                let inode = InodeRef {
                    page_no: node.page_no,
                    off: FSEG_ARR_OFFSET + i * FSEG_INODE_SIZE,
                };
                fseg_validate(io, space, inode).await?;
                for l in [FsegList::Free, FsegList::NotFull, FsegList::Full] {
                    for n in flst_collect(io, space, inode.list(l)).await? {
                        mark(XdesRef::from_node(n)?)?;
                    }
                }
            }
        }
    }
    if let Some(e) = seen.iter().position(|s| !s) {
        return Err(verr(format!("extent {e} is on no list")));
    }
    Ok(())
}
