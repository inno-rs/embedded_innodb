//! On-disk layout constants for InnoDB FSP
//!
//! ┌───────────────────────────────────────────────────────────────────────────────┐
// │                              InnoDB 16 KB Page                               │
// │                               (16 384 bytes)                                 │
// ├───────────────┬──────────────────────────────┬───────────────────────────────┤
// │ Off 0..37      │ Off 38..149                   │ Off 150..16383                │
// │ 38 bytes       │ 112 bytes                     │ 16 234 bytes (rest of page)   │
// │               ┌──────────────────────────────┐                               │
// │               │      FSP Header Region      │   Page payload, B‐trees, etc.│
// │               │ ┌───────────┬───────────┬───┐ │                               │
// │               │ │ space_id │ space_sz │…  │ │                               │
// │               │ ├───────────┼───────────┼───┤ │                               │
// │               │ │ LIST #1   │ LIST #2   │…  │ │                               │
// │               │ │ (16 B each)            …  │ │                               │
// │               │ │            NEXT_SEG_ID    │ │                               │
// │               │ └────────────────────────────┘ │                               │
// ├───────────────┴────────────────────────────────┴───────────────────────────────┤
// │ Off 150..189     Off 190..229     Off 230..269     …    Off 150+40N..189+40N  │
// │ Extent Desc 0    Extent Desc 1    Extent Desc 2    …    Extent Desc N         │
// │ (40 bytes each, packed back-to-back)                                             │
// └───────────────────────────────────────────────────────────────────────────────┘
// Page-offset  Length  Field  	Description
// 0..37	38 B	Generic page header	InnoDB’s universal per-page fields (LSN, page number, etc.)
// 38..41	4 B	space_id	Tablespace identifier (LE u32)
// 42..45	4 B	not_used	Reserved (zero)
// 46..49	4 B	space_size	Total number of pages in this space (LE u32)
// 50..53	4 B	free_limit	Maximum pages to allocate (initially = space_size)
// 54..57	4 B	space_flags	Flags (zero on init)
// 58..61	4 B	frag_n_used	Fragment-allocation counter (zero on init)
// 62..77	16 B	FREE list head	(len:4, first:6, last:6) for completely free extents
// 78..93	16 B	FREE_FRAG list head	for partially free extents
// 94..109	16 B	FULL_FRAG list head	for fully used extents
// 110..113	4 B	next_segment_id	Counter for new segments (zero on init)
// 114..117	4 B	(padding/reserved)	Unused on init
// 118..133	16 B	SEG_INODES_FULL list head	for “full” segment‐inode pages
// 134..149	16 B	SEG_INODES_FREE list head	for “free” segment‐inode pages
// 150..16383	16 368 B	Page body	Remainder of the 16 KB page (payload, free space, etc.)
//!
//!

use std::{
    ops::Range,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU32, Ordering},
    },
};

use strum_macros::Display;
use tracing::{error, info};

use crate::{
    buf::{
        buf0buf::BufPool,
        buf0types::{BUF_GET_ALWAYS, BufBlock, Request},
    },
    fil::{
        fil0fil::Fil,
        fil0types::{
            FIL_PAGE_DATA, FIL_PAGE_END_LSN_CHKSUM, FIL_PAGE_LSN,
            FIL_PAGE_OFFSET, FIL_PAGE_SPACE_ID, FIL_PAGE_TYPE, FILL_NULL,
            FilPageType,
        },
    },
    fsp::fsp0types::{Direction, ExtentNo, FSegId, SYS_TABLESPACE},
    fut::fut0lst::{
        FIL_ADDR_BYTE, FLST_FIRST, FLST_LAST, FLST_NEXT, FLST_PREV, FLst,
        FLstBaseNode, FLstNode, FLstOperation, FilAddr, FlstBase, FlstNode,
        PersistFLstOperation,
    },
    innodb::innodb0types::{
        DbErr, PageId, PageNo, ReadOnlyFrame, SpaceId, UNIV_PAGE_SIZE,
    },
    mach::mach0data::{
        mach_read_from_2, mach_read_from_4, mach_read_from_8, mach_write_to_2,
        mach_write_to_4, mach_write_to_8,
    },
    mtr::{
        mtr0mtr::Mtr,
        mtr0types::{FixMode, MemoSlot, MlogType},
    },
    page::page0types::{Page, checked_range},
    some_or_panic,
    sync::sync0rw::ReadWriteLatch,
    ut::{
        ut0dbg::{ut_a, ut_ad},
        ut0math::{ut_2pow_remainder, ut_align_down},
    },
    ut_panic,
};

/// Offset of the segment-inode page data inside a raw page
pub use crate::fut::fut0lst::{FLST_BASE_NODE_SIZE, FLST_NODE_SIZE};

pub const FSEG_PAGE_DATA: usize = FIL_PAGE_DATA;

/// Number of pages per extent in InnoDB
pub const FSP_EXTENT_SIZE: usize = 64;

/// Compute how many bytes are needed to store the given number of bits
#[inline]
pub const fn ut_bits_in_bytes(bits: usize) -> usize {
    bits.div_ceil(8)
}

// Space header offsets and sizes
pub const FSP_HEADER_OFFSET: usize = FIL_PAGE_DATA;
pub const FSP_SPACE_ID: usize = 0;
pub const FSP_NOT_USED: usize = 4;
pub const FSP_SIZE: usize = 8;
pub const FSP_FREE_LIMIT: usize = 12;
pub const FSP_SPACE_FLAGS: usize = 16;
pub const FSP_FRAG_N_USED: usize = 20;
pub const FSP_FREE: usize = 24;
pub const FSP_FREE_FRAG: usize = 24 + FLST_BASE_NODE_SIZE;
pub const FSP_FULL_FRAG: usize = 24 + 2 * FLST_BASE_NODE_SIZE;
pub const FSP_SEG_ID: usize = 24 + 3 * FLST_BASE_NODE_SIZE;
pub const FSP_SEG_INODES_FULL: usize = 32 + 3 * FLST_BASE_NODE_SIZE;
pub const FSP_SEG_INODES_FREE: usize = 32 + 4 * FLST_BASE_NODE_SIZE;
pub const FSP_HEADER_SIZE: usize = 32 + 5 * FLST_BASE_NODE_SIZE;
pub const FSP_FREE_ADD: usize = 4;

// Segment inode page constants
pub const FSEG_INODE_PAGE_NODE: usize = FSEG_PAGE_DATA;
pub const FSEG_ARR_OFFSET: usize = FSEG_PAGE_DATA + FLST_NODE_SIZE;

// Segment header offsets
pub const FSEG_ID: usize = 0;
pub const FSEG_NOT_FULL_N_USED: usize = 8;
pub const FSEG_FREE: usize = 12;
pub const FSEG_NOT_FULL: usize = 12 + FLST_BASE_NODE_SIZE;
pub const FSEG_FULL: usize = 12 + 2 * FLST_BASE_NODE_SIZE;
pub const FSEG_MAGIC_N: usize = 12 + 3 * FLST_BASE_NODE_SIZE;
pub const FSEG_FRAG_ARR: usize = 16 + 3 * FLST_BASE_NODE_SIZE;
pub const FSEG_FRAG_ARR_N_SLOTS: usize = FSP_EXTENT_SIZE / 2;
pub const FSEG_FRAG_SLOT_SIZE: usize = 4;

// Inode size and per-page count
pub const FSEG_INODE_SIZE: usize =
    16 + 3 * FLST_BASE_NODE_SIZE + FSEG_FRAG_ARR_N_SLOTS * FSEG_FRAG_SLOT_SIZE;
pub const FSP_SEG_INODES_PER_PAGE: usize =
    (UNIV_PAGE_SIZE - FSEG_ARR_OFFSET - 10) / FSEG_INODE_SIZE;
pub const FSEG_MAGIC_N_VALUE: usize = 97937874;

// Fillfactor and fragment limits
pub const FSEG_FILLFACTOR: usize = 8;
pub const FSEG_FRAG_LIMIT: usize = FSEG_FRAG_ARR_N_SLOTS;
pub const FSEG_FREE_LIST_LIMIT: usize = 40;
pub const FSEG_FREE_LIST_MAX_LEN: usize = 4;

// Extent descriptor constants
pub const XDES_ID: usize = 0;
pub const XDES_FLST_NODE: usize = 8;
pub const XDES_STATE: usize = FLST_NODE_SIZE + 8;
pub const XDES_BITMAP: usize = FLST_NODE_SIZE + 12;
pub const XDES_BITS_PER_PAGE: usize = 2;
pub const XDES_FREE_BIT: usize = 0;
pub const XDES_CLEAN_BIT: usize = 1;
pub const XDES_FREE: usize = 1;
pub const XDES_FREE_FRAG: usize = 2;
pub const XDES_FULL_FRAG: usize = 3;
pub const XDES_FSEG: usize = 4;
pub const XDES_SIZE: usize =
    XDES_BITMAP + ut_bits_in_bytes(FSP_EXTENT_SIZE * XDES_BITS_PER_PAGE);
pub const XDES_ARR_OFFSET: usize = FSP_HEADER_OFFSET + FSP_HEADER_SIZE;

const FSP_SPACE_ID_RANGE: Range<usize> =
    FSP_HEADER_OFFSET + FSP_SPACE_ID..FSP_HEADER_OFFSET + FSP_SPACE_ID + 4;
const FSP_SPACE_FLAGS_RANGE: Range<usize> = FSP_HEADER_OFFSET + FSP_SPACE_FLAGS
    ..FSP_HEADER_OFFSET + FSP_SPACE_FLAGS + 4;

/// Represents a file space manager for InnoDB tablespaces.
///
/// The `Fsp` struct provides an interface for managing tablespace files,
/// including operations for allocating and deallocating pages and extents.
pub struct Fsp {
    /// The buffer pool used for managing page buffers.
    buf_pool: Arc<BufPool>,
    /// Reference to fil.
    fil: Arc<Fil>,
    /// The page number of the next page to allocate.
    page_no: AtomicU32,
}

impl Fsp {
    /// Creates a new file space manager instance.
    ///
    /// Returns an empty `Fsp` struct that can be used to manage tablespace operations.
    pub fn new(buf_pool: Arc<BufPool>, fil: Arc<Fil>) -> Fsp {
        Fsp { buf_pool, fil, page_no: AtomicU32::new(1) }
    }

    /// Initializes the basic fields in a file space header.
    ///
    /// This method sets up the essential fields in the FSP header of a tablespace:
    /// - The space ID that uniquely identifies this tablespace
    /// - The flags that define tablespace properties and format
    ///
    /// # Arguments
    ///
    /// * `buf` - A mutable byte slice containing the page buffer
    /// * `space_id` - The unique identifier for this tablespace
    /// * `flags` - The flags defining tablespace properties
    ///
    pub fn init_fields(buf: &mut [u8], space_id: SpaceId, flags: usize) {
        // Initialize the fields of the FSP header to zero
        mach_write_to_4(&mut buf[FSP_SPACE_ID_RANGE], space_id);
        mach_write_to_4(&mut buf[FSP_SPACE_FLAGS_RANGE], flags as u32);
    }

    /// Retrieves the space header block for a given tablespace.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace to retrieve the header for
    /// * `mtr` - A mutable reference to the multi-versioning transaction record
    ///
    /// # Returns
    ///
    /// An `Arc<RwLock<BufBlock>>` containing the space header block.
    ///
    pub fn get_space_header_block(
        &self,
        space_id: SpaceId,
        mtr: &mut Mtr,
        lock_mode: ReadWriteLatch,
    ) -> Option<Arc<RwLock<BufBlock>>> {
        let buf_block = self.buf_pool.get(Request {
            rw_latch: lock_mode,
            page_id: PageId { space_id, page_no: 0 },
            mode: BUF_GET_ALWAYS,
            mtr,
        });

        if let Some(buf_block) = buf_block {
            // ut_ad!(
            //     some_or_panic!(Self::get_space_header_from_page(frame))
            //         == space_id
            // );

            return Some(buf_block.clone());
        }

        None
    }

    /// Extracts the space ID from a given page frame.
    ///
    /// # Arguments
    ///
    /// * `page_frame` - The page frame from which to extract the space ID.
    ///
    /// # Returns
    ///
    /// An `Option<SpaceId>` containing the space ID if it can be read, or `None` if the page frame is invalid.
    ///
    pub fn get_space_header_from_page(page_frame: &[u8]) -> Option<SpaceId> {
        FspHeader::new_checked(page_frame).ok().map(|h| h.space_id())
    }

    /// Retrieves the header page for a given tablespace.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace to retrieve the header for
    /// * `mtr` - A mutable reference to the multi-versioning transaction record
    ///
    /// # Returns
    ///
    /// The block holding the header page of the specified tablespace.
    ///
    fn get_header_block(
        &self,
        space_id: SpaceId,
        mtr: &mut Mtr,
    ) -> Option<Arc<RwLock<BufBlock>>> {
        self.get_space_header_block(space_id, mtr, ReadWriteLatch::NoLatch)
    }

    /// Initializes the header of a file space.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace to initialize
    /// * `space_size` - The initial size of the tablespace in pages
    /// * `mtr` - A mutable reference to the mini-transaction for logging
    ///
    pub fn header_init(
        &self,
        space_id: SpaceId,
        space_size: u32,
        mtr: &mut Mtr,
    ) {
        let header_block =
            some_or_panic!(self.get_header_block(space_id, mtr));
        with_fsp_header(&header_block, |h| {
            h.header_init(space_id, space_size)
        });

        self.fill_free_list(true, space_id, mtr);
    }

    /// Populates or extends the FREE extent list for a tablespace.
    ///
    /// When `init_space` is true, this is called during initial space creation
    /// to seed the FREE list.
    /// Otherwise, it attempts to extend the data file if
    /// needed and then links newly available extents into the FREE list.
    ///
    /// # Arguments
    ///
    /// * `init_space` - Whether this call is part of the initial space setup
    /// * `space_id` - The target tablespace ID
    /// * `mtr` - Mini-transaction used for latching and redo logging
    ///
    pub fn fill_free_list(
        &self,
        init_space: bool,
        space_id: SpaceId,
        mtr: &mut Mtr,
    ) {
        let header_block = self.get_space_header_block(
            space_id,
            mtr,
            ReadWriteLatch::NoLatch,
        );

        let header_block = some_or_panic!(header_block);
        // The header page is latched only for each step below, never while
        // another page (or this one) is fetched or persisted.
        let (size, limit, mut fsp_free_list) =
            with_fsp_header(&header_block, |fsp_header_page| {
                let mut size = fsp_header_page.fsp_get_fsp_size();
                let limit = fsp_header_page.fsp_get_fsp_free_limit();
                let extend_file = (size as usize)
                    < (limit as usize + FSP_EXTENT_SIZE * FSP_FREE_ADD);

                if extend_file {
                    self.try_extend_data_file(space_id, fsp_header_page, mtr);

                    size = fsp_header_page.fsp_get_fsp_size();
                }

                let list =
                    fsp_header_page.fsp_get_flst(&FspHeaderLstType::Free);
                (size, limit, list)
            });

        let free_list_base_node = *fsp_free_list.get_base();
        let mut iteration = 0;
        let mut new_limit = limit;
        while (init_space && new_limit < 1)
            || (iteration < FSP_FREE_ADD
                && new_limit + (FSP_EXTENT_SIZE as u32) <= size)
        {
            let last = *free_list_base_node.get_last();

            let last_node = if last.page_no == FILL_NULL {
                None
            } else {
                ut_panic!("last node is not null")
            };

            let current_node =
                self.get_xdes_flst_node(&header_block, new_limit, mtr);

            let mut node = some_or_panic!(current_node);

            if node.get_fil_addr().page_no == 0 {
                with_fsp_header(&header_block, |fsp_header_page| {
                    let mut xdes =
                        fsp_header_page.get_extent_descriptor(ExtentNo(0));
                    xdes.xdes_init();

                    ut_ad!(xdes.free_count() == 64);
                    ut_ad!(xdes.used_count() == 0);

                    // When a file is created for the first time.
                    // 1. The first page is the fsp header page.
                    // 2. The second is the xdes page.
                    // 3. The third and fourth are the segment inode pages.
                    xdes.set_bit(0, XDES_FREE_BIT, false);
                    xdes.set_bit(1, XDES_FREE_BIT, false);
                    xdes.set_bit(2, XDES_FREE_BIT, false);
                    xdes.set_bit(3, XDES_FREE_BIT, false);
                });
            }

            let flst_operation = fsp_free_list.add_last(&mut node, last_node);

            let result = flst_operation.persist(space_id, &self.buf_pool, mtr);

            new_limit += FSP_EXTENT_SIZE as u32;
            iteration += 1
        }
    }

    /// Attempts to extend the data file of a tablespace by one extent.
    ///
    /// This method will:
    /// - Extend the file to the extent size if it is smaller than that
    /// - Increase the file size by a certain amount based on the current size
    ///
    ///  # Arguments
    ///
    /// * `space_id` - The ID of the tablespace to extend
    /// * `fsp_header` - A mutable reference to the file space header page
    /// * `mtr` - A mutable reference to the multi-versioning transaction record
    ///
    /// # Returns
    ///
    /// The number of bytes by which the data file was extended.
    ///
    #[allow(deprecated)] // legacy_block_on: transitional, see its docs
    pub fn try_extend_data_file(
        &self,
        space_id: SpaceId,
        fsp_header: &mut FspHeaderPage,
        mtr: &mut Mtr,
    ) -> usize {
        let extent_size = FSP_EXTENT_SIZE as u32;
        let mut fsp_size = fsp_header.fsp_get_fsp_size();
        let old_size = fsp_size;

        // 1. Extend a single tablespace by one extent at a time.
        if fsp_size < extent_size {
            // First, extend the file to the extent size.
            let success = self.try_extend_data_file_with_pages(
                space_id,
                extent_size - 1,
                fsp_header,
                mtr,
            );

            if !success {
                let new_size = fsp_header.fsp_get_fsp_size();

                return (new_size - old_size) as usize;
            }

            fsp_size = extent_size;
        }

        let size_increase = if fsp_size < 32 * extent_size {
            extent_size
        } else {
            FSP_FREE_ADD as u32 * extent_size
        };

        if size_increase == 0 {
            return 0;
        }

        let ret = crate::os::os0io::legacy_block_on(
            self.fil.extend_space_to_desired_size(
                fsp_size as usize,
                space_id,
                (fsp_size + size_increase) as usize,
            ),
        );

        if ret {
            // Update the file space header with the new size
            fsp_header.fsp_set_fsp_size(fsp_size + size_increase);
            (fsp_size + size_increase - old_size) as usize
        } else {
            ut_panic!("extend_space_to_desired_size failed");
        }
    }

    /// Extend a single table space by one page.
    ///
    /// This method attempts to extend the data file of a tablespace by adding
    /// a new page at the specified page number.
    /// It updates the file space header to reflect the new size of the tablespace.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace to extend
    /// * `page_no` - The page number at which to extend the tablespace
    /// * `fsp_header` - A mutable reference to the file space header page
    ///
    /// # Returns
    ///
    /// A boolean indicating whether the extension was successful.
    ///
    #[allow(deprecated)] // legacy_block_on: transitional, see its docs
    pub fn try_extend_data_file_with_pages(
        &self,
        space_id: SpaceId,
        page_no: u32,
        fsp_header: &mut FspHeaderPage,
        mtr: &mut Mtr,
    ) -> bool {
        ut_a!(space_id != SYS_TABLESPACE as u32);

        let size = fsp_header.fsp_get_fsp_size();
        ut_a!(page_no >= size);

        let ret = crate::os::os0io::legacy_block_on(
            self.fil.extend_space_to_desired_size(
                page_no as usize,
                space_id,
                page_no as usize + 1,
            ),
        );

        if ret {
            true
        } else {
            error!("extend_space_to_desired_size failed");
            false
        }
    }

    /// Get the flst node from an extent descriptor entry.
    ///
    /// # Arguments
    ///
    /// * `fsp_header_page` - The FSP header page containing the extent descriptors.
    /// * `page_no` - The page number for which to get the extent descriptor.
    /// * `mtr` - A mutable reference to the mini-transaction for logging.
    ///
    /// # Returns
    ///
    /// An Option containing the FLstNode if found, or None otherwise.
    ///
    fn get_xdes_flst_node(
        &self,
        header_block: &Arc<RwLock<BufBlock>>,
        page_no: PageNo,
        mtr: &mut Mtr,
    ) -> Option<FLstNode> {
        let (fsp_header_page_no, space_id) = {
            let g = header_block.read().unwrap();
            let h = FspHeader::new_checked(g.bytes()).ok()?;
            (h.page_no(), h.space_id())
        };
        let extent_no = Xdes::<&mut [u8]>::xdes_calc_descriptor_index(page_no);
        let offset = XDES_ARR_OFFSET + XDES_SIZE * extent_no.0 as usize;
        let addr = FilAddr { page_no, byte_off: offset as u16 };

        let node = if page_no == fsp_header_page_no {
            let g = header_block.read().unwrap();
            let h = FspHeader::new_checked(g.bytes()).ok()?;
            h.xdes(extent_no).ok()?.xdes_get_flst_node(&addr)
        } else {
            let mut mtr = Mtr::new();
            mtr.start();
            let block = self.buf_pool.get(Request {
                rw_latch: ReadWriteLatch::NoLatch,
                page_id: PageId { space_id, page_no },
                mode: BUF_GET_ALWAYS,
                mtr: &mut mtr,
            });
            let buf_block = some_or_panic!(block);
            let g = buf_block.read().unwrap();
            let r = checked_range(UNIV_PAGE_SIZE, offset, XDES_SIZE).ok()?;
            Xdes::new_checked(&g.bytes()[r]).ok()?.xdes_get_flst_node(&addr)
        };

        if node.get_prev().page_no != FILL_NULL { Some(node) } else { None }
    }

    /// Allocates a single free page from the segment, attempting to minimize page fragmentation.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace to allocate the page in
    /// * `hint` - A hint for the page number to allocate
    /// * `direction` - The direction to search for a free page (currently unused)
    /// * `reserved` - Whether the page is being allocated from reserved space (currently unused)
    /// * `mtr` - A mutable reference to the mini-transaction for logging
    ///
    /// # Returns
    ///
    /// The page number of the allocated page
    ///
    pub fn fseg_alloc_free_page_general(
        &self,
        space_id: SpaceId,
        hint: PageNo,
        direction: Direction,
        reserved: bool,
        mtr: &mut Mtr,
    ) -> PageNo {
        // let fil_space = {
        //     let fil = &self.fil;
        //     some_or_panic!(fil.space_get_by_id(space_id))
        // };

        let page_no =
            self.page_no.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        if let Some(buf_block) = self.buf_pool.get(Request {
            rw_latch: ReadWriteLatch::NoLatch,
            page_id: PageId { space_id, page_no },
            mode: BUF_GET_ALWAYS,
            mtr,
        }) {
            let mut g = buf_block.write().unwrap();
            let mut page = g.page_mut();
            page.set_space_id(space_id);
            page.set_page_no(page_no);
        }

        page_no
    }

    /// Retrieves a file list node from a file address.
    ///
    /// # Arguments
    ///
    /// * `fsp_header_page` - A mutable reference to the FSP header page.
    /// * `space_id` - The ID of the tablespace containing the file address.
    /// * `fil_addr` - A reference to the file address to retrieve the node from.
    ///
    /// # Returns
    ///
    /// An Option containing the FLstNode if found, or None if the file address is null.
    ///
    pub fn get_flst_node_from_fill_addr(
        &self,
        header_block: &Arc<RwLock<BufBlock>>,
        space_id: SpaceId,
        fil_addr: &FilAddr,
    ) -> Option<FLstNode> {
        if fil_addr.page_no == FILL_NULL {
            return None;
        }

        let header_page_no = header_block.read().unwrap().page().page_no();
        if fil_addr.page_no == header_page_no {
            let g = header_block.read().unwrap();
            read_xdes_flst_node(g.bytes(), fil_addr)
        } else {
            let mut mtr = Mtr::new();
            mtr.start();
            let block = self.buf_pool.get(Request {
                rw_latch: ReadWriteLatch::XLatch,
                page_id: PageId { space_id, page_no: fil_addr.page_no },
                mode: BUF_GET_ALWAYS,
                mtr: &mut mtr,
            });

            let buf_block = some_or_panic!(block);
            let g = buf_block.read().unwrap();
            read_xdes_flst_node(g.bytes(), fil_addr)
        }
    }

    /// Allocates a free extent from the tablespace.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace to allocate the extent from.
    /// * `mtr` - A mutable reference to the mini-transaction for logging.
    ///
    /// # Returns
    ///
    /// An Option containing the file address of the allocated extent if successful, or None if no free extent is available.
    ///
    pub fn alloc_free_extent(
        &self,
        space_id: SpaceId,
        mtr: &mut Mtr,
    ) -> Option<FilAddr> {
        let header_block = self.get_space_header_block(
            space_id,
            mtr,
            ReadWriteLatch::NoLatch,
        );

        let header_block = some_or_panic!(header_block);
        let fseg_free_list = read_fsp_header(&header_block, |h| {
            h.fsp_get_flst(&FspHeaderLstType::Free)
        });

        let extent_addr = fseg_free_list.get_first();
        if extent_addr.page_no == FILL_NULL {
            return None;
        }

        let current_node = some_or_panic!(self.get_flst_node_from_fill_addr(
            &header_block,
            space_id,
            extent_addr,
        ));
        let next_node = self.get_flst_node_from_fill_addr(
            &header_block,
            space_id,
            current_node.get_next(),
        );
        let prev_node = self.get_flst_node_from_fill_addr(
            &header_block,
            space_id,
            current_node.get_prev(),
        );

        let flst_operation =
            fseg_free_list.remove(current_node, next_node, prev_node);

        let result = flst_operation.persist(space_id, &self.buf_pool, mtr);

        match result {
            Ok(_) => Some(*current_node.get_fil_addr()),
            Err(e) => {
                error!("Failed to persist free extent operation: {}", e);
                None
            }
        }
    }

    /// Allocates a segment inode page and adds it to the free list of segment inode pages.
    ///
    /// # Arguments
    ///
    /// * `fsp_header_page`: A mutable reference to the FSP header page for the space id.
    /// * `space_id`: The ID of the tablespace to allocate the segment inode page in.
    /// * `hint`: A hint for the page number to allocate.
    /// * `mtr`: A mutable reference to the mini transaction.
    ///
    /// # Returns
    ///
    /// `bool` - Returns `true` if the allocation was successful, `false` otherwise.
    ///
    pub fn alloc_seg_inode_page(
        &self,
        header_block: &Arc<RwLock<BufBlock>>,
        space_id: SpaceId,
        hint: PageNo,
        mtr: &mut Mtr,
    ) -> bool {
        let space_id = read_fsp_header(header_block, |h| h.fsp_get_space_id());
        let page_no = self.alloc_free_page(space_id, hint, mtr);

        if page_no.is_none() {
            return false;
        }

        let page_no = some_or_panic!(page_no);

        mtr.memo_push(MemoSlot::PageFix(
            PageId { space_id, page_no },
            FixMode::Exclusive,
        ));

        let block = self.buf_pool.get(Request {
            rw_latch: ReadWriteLatch::XLatch,
            page_id: PageId { space_id, page_no },
            mode: BUF_GET_ALWAYS,
            mtr,
        });

        let buf_block = some_or_panic!(block);
        {
            let mut g = buf_block.write().unwrap();
            let mut page = g.page_mut();

            mtr.write_u32(
                &mut page,
                FIL_PAGE_TYPE,
                FilPageType::Inode as u32,
                MlogType::MLog2Bytes,
            );

            let mut fseg_inode_page = InodePage::new(page);
            for i in 0..FSP_SEG_INODES_PER_PAGE {
                let mut fseg_inode =
                    fseg_inode_page.fsp_seg_inode_page_get_nth_inode(i, mtr);
                // todo: mtr log
                // mtr.write_uint64()
                fseg_inode.fseg_inode_set_fseg_id(FSegId(0));
            }
        }

        self.add_to_fseg_inode_free_list_last(header_block, &buf_block, mtr);

        true
    }

    /// Allocates a free page in the specified tablespace.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace to allocate the page in
    /// * `hint_page_no` - A hint for the page number to allocate (currently unused)
    /// * `mtr` - A mutable reference to the mini-transaction for logging
    ///
    /// # Returns
    ///
    /// `Option<PageNo>` - The page number of the allocated page
    ///
    pub fn alloc_free_page(
        &self,
        space_id: SpaceId,
        hint_page_no: PageNo,
        mtr: &mut Mtr,
    ) -> Option<PageNo> {
        let header_block =
            some_or_panic!(self.get_header_block(space_id, mtr));

        // 1. Check if we can use the hinted page.
        // 2. If not, check if there is a free page frag list.
        let mut fseg_frag_list = read_fsp_header(&header_block, |h| {
            h.fsp_get_flst(&FspHeaderLstType::FreeFrag)
        });
        let page_no = if !fseg_frag_list.is_empty() {
            let extent_addr = *fseg_frag_list.get_first();

            let _ret = self.remove_from_lst(
                space_id,
                &header_block,
                &fseg_frag_list,
                &extent_addr,
                mtr,
            );

            let mut fseg_frag_list = read_fsp_header(&header_block, |h| {
                h.fsp_get_flst(&FspHeaderLstType::FreeFrag)
            });
            let len = fseg_frag_list.len();

            let _ret = self.add_to_lst(
                space_id,
                &header_block,
                &mut fseg_frag_list,
                &extent_addr,
                mtr,
            );

            ut_ad!(len + 1 == fseg_frag_list.len());
            Some(extent_addr.page_no)
        } else {
            // Get from the free list.
            let fil_addr = self.alloc_free_extent(space_id, mtr);

            if let Some(fil_addr) = fil_addr {
                let _ret = self.add_to_lst(
                    space_id,
                    &header_block,
                    &mut fseg_frag_list,
                    &fil_addr,
                    mtr,
                );

                Some(fil_addr.page_no)
            } else {
                info!("cannot find free extent");
                None
            }
        };

        Some(self.page_no.fetch_add(1, Ordering::Relaxed))
    }

    /// Adds a node to a file list.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace containing the list.
    /// * `fsp_header_page` - A mutable reference to the FSP header page.
    /// * `lst` - A mutable reference to the file list to add the node to.
    /// * `fil_addr` - A reference to the file address of the node to add.
    /// * `mtr` - A mutable reference to the mini-transaction for logging.
    ///
    /// # Returns
    ///
    /// A Result containing Ok(()) if the operation was successful, or an error message if it failed.
    ///
    fn add_to_lst(
        &self,
        space_id: SpaceId,
        header_block: &Arc<RwLock<BufBlock>>,
        lst: &mut FLst,
        fil_addr: &FilAddr,
        mtr: &mut Mtr,
    ) -> Result<(), String> {
        let mut current_node =
            some_or_panic!(self.get_flst_node_from_fill_addr(
                header_block,
                space_id,
                fil_addr,
            ));
        let last_node_fil_addr = lst.get_last();
        let last_node = if last_node_fil_addr.page_no != FILL_NULL {
            let block = self.buf_pool.get(Request {
                rw_latch: ReadWriteLatch::NoLatch,
                page_id: PageId {
                    space_id,
                    page_no: last_node_fil_addr.page_no,
                },
                mode: BUF_GET_ALWAYS,
                mtr,
            });

            let buf_block = some_or_panic!(block);
            let g = buf_block.read().unwrap();
            let node = read_xdes_flst_node(g.bytes(), last_node_fil_addr);
            Some(node.ok_or("list node address outside the page")?)
        } else {
            None
        };

        let flst_operation = lst.add_last(&mut current_node, last_node);

        flst_operation.persist(space_id, &self.buf_pool, mtr)
    }

    /// Removes a node from a file list.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The ID of the tablespace containing the list.
    /// * `fsp_header_page` - A mutable reference to the FSP header page.
    /// * `lst` - A reference to the file list to remove the node from.
    /// * `fil_addr` - A reference to the file address of the node to remove.
    /// * `mtr` - A mutable reference to the mini-transaction for logging.
    ///
    /// # Returns
    ///
    /// A Result containing Ok(()) if the operation was successful, or an error message if it failed.
    ///
    fn remove_from_lst(
        &self,
        space_id: SpaceId,
        header_block: &Arc<RwLock<BufBlock>>,
        lst: &FLst,
        fil_addr: &FilAddr,
        mtr: &mut Mtr,
    ) -> Result<(), String> {
        let current_node = some_or_panic!(self.get_flst_node_from_fill_addr(
            header_block,
            space_id,
            fil_addr,
        ));
        let next_node = self.get_flst_node_from_fill_addr(
            header_block,
            space_id,
            current_node.get_next(),
        );
        let prev_node = self.get_flst_node_from_fill_addr(
            header_block,
            space_id,
            current_node.get_prev(),
        );

        let flst_operation = lst.remove(current_node, next_node, prev_node);

        flst_operation.persist(space_id, &self.buf_pool, mtr)
    }

    /// Adds a segment inode page to the free list of segment inode pages.
    ///
    /// # Arguments
    ///
    /// * `fsp_header_page` - The FSP header page containing the free list
    /// * `fseg_inode_page` - The segment inode page to add
    /// * `mtr` - A mutable reference to mini transaction
    ///
    pub fn add_to_fseg_inode_free_list_last(
        &self,
        header_block: &Arc<RwLock<BufBlock>>,
        inode_block: &Arc<RwLock<BufBlock>>,
        mtr: &mut Mtr,
    ) {
        // Each page is latched only for its own step, so no step waits on
        // a latch this thread already holds.
        let (space_id, mut fseg_inode_free_list) =
            read_fsp_header(header_block, |h| {
                (
                    h.fsp_get_space_id(),
                    h.fsp_get_flst(&FspHeaderLstType::FSegInodesFree),
                )
            });
        let inode_page_no = inode_block.read().unwrap().page().page_no();
        let this_addr = FilAddr {
            page_no: inode_page_no,
            byte_off: FSEG_INODE_PAGE_NODE as u16,
        };

        let last = *fseg_inode_free_list.get_last();
        let prev_page = if last == FilAddr::NULL {
            fseg_inode_free_list.set_last(this_addr);
            fseg_inode_free_list.set_first(this_addr);
            FILL_NULL
        } else {
            let last_block = self.buf_pool.get(Request {
                rw_latch: ReadWriteLatch::NoLatch,
                page_id: PageId { space_id, page_no: last.page_no },
                mode: BUF_GET_ALWAYS,
                mtr,
            });

            let last_buf_page = some_or_panic!(last_block);
            last_buf_page.write().unwrap().page_mut().set_next(inode_page_no);

            fseg_inode_free_list.set_last(this_addr);
            last.page_no
        };

        {
            let mut g = inode_block.write().unwrap();
            let mut inode_page = InodePage::new(g.page_mut());
            inode_page.set_prev_page(prev_page);
            if prev_page == FILL_NULL {
                inode_page.set_next_page(FILL_NULL);
            }
        }

        fseg_inode_free_list.incr_length();

        let base_node = *fseg_inode_free_list.get_base();
        with_fsp_header(header_block, |h| {
            write_flst_base_node(
                &base_node,
                &mut h.bm()[FSP_HEADER_OFFSET + FSP_SEG_INODES_FREE..],
            )
        });
    }

    /// Initializes a freshly allocated page’s universal header fields.
    ///
    /// Sets the page’s space_id and page_no from the owning BufBlock and resets
    /// its checksums.
    /// This is typically called right after a page is allocated
    /// from the buffer pool/file.
    ///
    /// # Arguments
    ///
    /// * `block` - The buffer pool block whose page should be initialized
    /// * `mtr` - Mini-transaction context (currently unused here)
    ///
    pub fn fsp_init_file_page(&self, block: &mut BufBlock, mtr: &mut Mtr) {
        let page_id = block.get_page_id();
        let mut page = block.page_mut();
        page.set_space_id(page_id.space_id);
        page.set_page_no(page_id.page_no);
        page.set_old_checksum(0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
pub enum FspHeaderLstType {
    Free,
    FreeFrag,
    FullFrag,
    FSegInodesFull,
    FSegInodesFree,
}

pub const ALL_FSP_HEADER_LST_TYPES: &[FspHeaderLstType] = &[
    FspHeaderLstType::Free,
    FspHeaderLstType::FreeFrag,
    FspHeaderLstType::FullFrag,
    FspHeaderLstType::FSegInodesFull,
    FspHeaderLstType::FSegInodesFree,
];

/// Represents a full 16 KiB InnoDB page buffer in memory.
///
/// The `PageFrame` struct provides a safe interface for manipulating the raw bytes
/// of an InnoDB page, particularly for file space management operations. It is typically
/// used to represent page 0 of a tablespace, which contains the file space header and
/// extent descriptors.
///
/// The struct wraps a mutable byte slice and provides methods to read and write
/// various fields on the page according to InnoDB's on-disk format.
///
/// `B` is the whole page. Like every page view, it has read accessors for
/// any `B: AsRef<[u8]>` and writers only for `B: AsMut<[u8]>`. The page type
/// is not checked: pages created by this port do not yet set
/// `FIL_PAGE_TYPE_FSP_HDR` (ON_DISK.md section 10 row 21).
pub struct FspHeader<B> {
    /// The page bytes.
    buf: B,
}

/// The FSP header view over a mutably borrowed page.
pub type FspHeaderPage<'a> = FspHeader<&'a mut [u8]>;

#[cfg(test)]
impl<B: AsRef<[u8]> + AsMut<[u8]>> FspHeader<B> {
    pub fn get_buf_mut(&mut self) -> &mut [u8] {
        self.bm()
    }
}

impl<B: AsRef<[u8]>> FspHeader<B> {
    /// Wraps a full page. Fails with [`DbErr::Corruption`] unless `buf` is
    /// exactly `UNIV_PAGE_SIZE` bytes.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() != UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(FspHeader { buf })
    }

    #[inline]
    fn b(&self) -> &[u8] {
        self.buf.as_ref()
    }

    /// The page number in the FIL header.
    pub fn page_no(&self) -> PageNo {
        Page::new_checked(self.b()).expect("checked in new_checked").page_no()
    }

    /// `FSP_SPACE_ID`.
    pub fn space_id(&self) -> SpaceId {
        mach_read_from_4(&self.b()[FSP_SPACE_ID_RANGE])
    }

    /// `FSP_SIZE`.
    pub fn size(&self) -> u32 {
        mach_read_from_4(&self.b()[FSP_HEADER_OFFSET + FSP_SIZE..])
    }

    /// `FSP_FREE_LIMIT`.
    pub fn free_limit(&self) -> u32 {
        mach_read_from_4(&self.b()[FSP_HEADER_OFFSET + FSP_FREE_LIMIT..])
    }

    /// `FSP_FRAG_N_USED`.
    pub fn frag_n_used(&self) -> u32 {
        mach_read_from_4(&self.b()[FSP_HEADER_OFFSET + FSP_FRAG_N_USED..])
    }

    /// `FSP_SPACE_FLAGS`.
    pub fn space_flags(&self) -> u32 {
        mach_read_from_4(&self.b()[FSP_SPACE_FLAGS_RANGE])
    }

    /// The base node of one of the five FSP lists.
    pub fn flst(&self, flst_type: &FspHeaderLstType) -> FlstBase<&[u8]> {
        let off = FSP_HEADER_OFFSET + fsp_flst_offset(flst_type);
        FlstBase::new_checked(&self.b()[off..off + FLST_BASE_NODE_SIZE])
            .expect("constant offset inside the page")
    }

    /// Read-only view of the descriptor of extent `extent_no` of this page.
    /// Out-of-page descriptors are [`DbErr::Corruption`].
    pub fn xdes(&self, extent_no: ExtentNo) -> Result<Xdes<&[u8]>, DbErr> {
        let off = (extent_no.0 as usize)
            .checked_mul(XDES_SIZE)
            .and_then(|o| o.checked_add(XDES_ARR_OFFSET))
            .ok_or(DbErr::Corruption)?;
        let r = checked_range(UNIV_PAGE_SIZE, off, XDES_SIZE)?;
        Xdes::new_checked(&self.b()[r])
    }

    /// Gets the page number of this FSP header page.
    ///
    /// # Returns
    ///
    /// `PageNo` - The page number
    ///
    pub fn get_page_no(&self) -> PageNo {
        self.page_no()
    }

    /// Get space ID from the FSP header.
    ///
    /// # Returns
    ///
    /// `SpaceId` - FSP space ID
    /// .
    pub fn fsp_get_space_id(&self) -> SpaceId {
        mach_read_from_4(&self.b()[FSP_SPACE_ID_RANGE])
    }

    /// Gets the total size of the tablespace in pages from the FSP header.
    ///
    /// # Returns
    ///
    /// `u32` - The total number of pages in the tablespace
    ///
    pub fn fsp_get_fsp_size(&self) -> u32 {
        mach_read_from_4(
            &self.b()[FSP_HEADER_OFFSET + FSP_SIZE
                ..FSP_HEADER_OFFSET + FSP_SIZE + 4],
        )
    }

    /// Gets the free limit of the tablespace from the FSP header.
    ///
    /// The free limit is the page number limit up to which pages have been allocated.
    ///
    /// # Returns
    ///
    /// `u32` - The free limit page number
    ///
    pub fn fsp_get_fsp_free_limit(&self) -> u32 {
        mach_read_from_4(
            &self.b()[FSP_HEADER_OFFSET + FSP_FREE_LIMIT
                ..FSP_HEADER_OFFSET + FSP_FREE_LIMIT + 4],
        )
    }

    /// Gets the number of used pages in partially filled fragments.
    ///
    /// # Returns
    ///
    /// `u32` - The number of used pages in partially filled fragments
    ///
    pub fn fsp_get_fsp_frag_n_used(&self) -> u32 {
        mach_read_from_4(
            &self.b()[FSP_HEADER_OFFSET + FSP_FRAG_N_USED
                ..FSP_HEADER_OFFSET + FSP_FRAG_N_USED + 4],
        )
    }

    /// Gets the space flags from the FSP header.
    ///
    /// Space flags define various properties of the tablespace.
    ///
    /// # Returns
    ///
    /// `u32` - The space flags
    ///
    pub fn fsp_get_space_flags(&self) -> u32 {
        mach_read_from_4(
            &self.b()[FSP_HEADER_OFFSET + FSP_SPACE_FLAGS
                ..FSP_HEADER_OFFSET + FSP_SPACE_FLAGS + 4],
        )
    }

    /// Retrieves a specific list from the FSP header.
    ///
    /// # Arguments
    ///
    /// * `flst_type` - The type of free list to retrieve (e.g., free, free_frag, full_frag, etc.)
    ///
    /// # Returns
    ///
    /// `FLst` object.
    ///
    pub fn fsp_get_flst(&self, flst_type: &FspHeaderLstType) -> FLst {
        let offset = match flst_type {
            FspHeaderLstType::Free => FSP_HEADER_OFFSET + FSP_FREE,
            FspHeaderLstType::FreeFrag => FSP_HEADER_OFFSET + FSP_FREE_FRAG,
            FspHeaderLstType::FullFrag => FSP_HEADER_OFFSET + FSP_FULL_FRAG,
            FspHeaderLstType::FSegInodesFull => {
                FSP_HEADER_OFFSET + FSP_SEG_INODES_FULL
            }
            FspHeaderLstType::FSegInodesFree => {
                FSP_HEADER_OFFSET + FSP_SEG_INODES_FREE
            }
        };

        let base_node = parse_flst_base_node(
            FilAddr { page_no: 0, byte_off: offset as u16 },
            FLstBaseNodeFrame::new(ReadOnlyFrame(
                <&[u8; FLST_BASE_NODE_SIZE]>::try_from(
                    &self.b()[offset..(offset + FLST_BASE_NODE_SIZE)],
                )
                .unwrap(),
            )),
        );

        FLst::new(base_node)
    }
}

/// Runs `f` on the FSP header view of `block`, under its write latch.
///
/// The latch is held only for `f`; `f` must not fetch `block` again.
pub(crate) fn with_fsp_header<R>(
    block: &Arc<RwLock<BufBlock>>,
    f: impl FnOnce(&mut FspHeaderPage<'_>) -> R,
) -> R {
    let mut g = block.write().unwrap();
    let mut h = FspHeader::new_checked(g.bytes_mut())
        .expect("buffer pool frames are page sized");
    f(&mut h)
}

/// Runs `f` on the FSP header view of `block`, under its read latch.
pub(crate) fn read_fsp_header<R>(
    block: &Arc<RwLock<BufBlock>>,
    f: impl FnOnce(&FspHeader<&[u8]>) -> R,
) -> R {
    let g = block.read().unwrap();
    let h = FspHeader::new_checked(g.bytes())
        .expect("buffer pool frames are page sized");
    f(&h)
}

/// Parses the list node of the extent descriptor at `fil_addr.byte_off` of
/// `page`, or `None` if the descriptor would leave the page.
fn read_xdes_flst_node(page: &[u8], fil_addr: &FilAddr) -> Option<FLstNode> {
    let r = checked_range(page.len(), fil_addr.byte_off as usize, XDES_SIZE)
        .ok()?;
    Some(Xdes::new_checked(&page[r]).ok()?.xdes_get_flst_node(fil_addr))
}

/// Offset of an extent descriptor's list node inside the descriptor.
///
/// The port has always stored it at the start of the descriptor (over
/// `XDES_ID`); 1.0.6 stores it at `XDES_FLST_NODE`.
const XDES_NODE_OFFSET: usize = 0;

/// The list node at byte `off` of a page.
fn local_node(page: &[u8], off: usize) -> Result<FlstNode<&[u8]>, DbErr> {
    let r = checked_range(page.len(), off, FLST_NODE_SIZE)?;
    FlstNode::new_checked(&page[r])
}

/// The list node at byte `off` of a page, mutably.
fn local_node_mut(
    page: &mut [u8],
    off: usize,
) -> Result<FlstNode<&mut [u8]>, DbErr> {
    let r = checked_range(page.len(), off, FLST_NODE_SIZE)?;
    FlstNode::new_checked(&mut page[r])
}

/// The FSP-header base node at `FSP_HEADER_OFFSET + base`, mutably.
fn local_base_mut(
    page: &mut [u8],
    base: usize,
) -> Result<FlstBase<&mut [u8]>, DbErr> {
    let r = checked_range(
        page.len(),
        FSP_HEADER_OFFSET + base,
        FLST_BASE_NODE_SIZE,
    )?;
    FlstBase::new_checked(&mut page[r])
}

/// Offset of the base node of `flst_type` inside the FSP header.
fn fsp_flst_offset(flst_type: &FspHeaderLstType) -> usize {
    match flst_type {
        FspHeaderLstType::Free => FSP_FREE,
        FspHeaderLstType::FreeFrag => FSP_FREE_FRAG,
        FspHeaderLstType::FullFrag => FSP_FULL_FRAG,
        FspHeaderLstType::FSegInodesFull => FSP_SEG_INODES_FULL,
        FspHeaderLstType::FSegInodesFree => FSP_SEG_INODES_FREE,
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> FspHeader<B> {
    #[inline]
    fn bm(&mut self) -> &mut [u8] {
        self.buf.as_mut()
    }

    /// Sets the space ID in the FSP header.
    ///
    /// # Arguments
    ///
    /// * `space_id` - SpaceId to write.
    ///
    pub fn fsp_set_space_id(&mut self, space_id: SpaceId) {
        // Byte 38 to Byte 41
        mach_write_to_4(&mut self.bm()[FSP_SPACE_ID_RANGE], space_id);
    }

    /// Sets the total size of the tablespace in pages in the FSP header.
    ///
    /// # Arguments
    ///
    /// * `fsp_size` - The total number of pages in the tablespace
    ///
    pub fn fsp_set_fsp_size(&mut self, fsp_size: u32) {
        // Byte 46 to 49
        mach_write_to_4(
            &mut self.bm()[FSP_HEADER_OFFSET + FSP_SIZE
                ..FSP_HEADER_OFFSET + FSP_SIZE + 4],
            fsp_size,
        );
    }

    /// Sets the free limit of the tablespace in the FSP header.
    ///
    /// The free limit is the page number limit up to which pages have been allocated.
    ///
    /// # Arguments
    ///
    /// * `limit` - The new free limit page number
    ///
    pub fn fsp_set_fsp_free_limit(&mut self, limit: u32) {
        // Byte 50 to 53
        mach_write_to_4(
            &mut self.bm()[FSP_HEADER_OFFSET + FSP_FREE_LIMIT
                ..FSP_HEADER_OFFSET + FSP_FREE_LIMIT + 4],
            limit,
        );
    }

    /// Retrieves the "not used" field value from the file space system (FSP) header.
    ///
    /// # Returns
    ///
    /// * `u32` - The 4-byte value representing the "not used" field from the FSP header buffer.
    ///
    pub fn fsp_get_not_used(&mut self) -> u32 {
        mach_read_from_4(
            &self.b()[FSP_HEADER_OFFSET + FSP_NOT_USED
                ..FSP_HEADER_OFFSET + FSP_NOT_USED + 4],
        )
    }

    /// Sets the "not used" field in the FSP (File Space Prefix) header.
    ///
    /// This method writes a 4-byte unsigned integer (`val`) into the designated
    /// "not used" field within the FSP header buffer.
    /// The specific field is
    /// located at an offset defined by the constants `FSP_HEADER_OFFSET` and
    /// `FSP_NOT_USED`.
    ///
    /// # Parameters
    ///
    /// - `val`: The 32-bit unsigned integer value to write into the "not used" field.
    ///
    pub fn fsp_set_not_used(&mut self, val: u32) {
        mach_write_to_4(
            &mut self.bm()[FSP_HEADER_OFFSET + FSP_NOT_USED
                ..FSP_HEADER_OFFSET + FSP_NOT_USED + 4],
            val,
        )
    }

    /// Sets the number of used pages in partially filled fragments.
    ///
    /// # Arguments
    ///
    /// * `frag_n_used` - The number of used pages in partially filled fragments
    ///
    pub fn set_fsp_frag_n_used(&mut self, frag_n_used: u32) {
        mach_write_to_4(
            &mut self.bm()[FSP_HEADER_OFFSET + FSP_FRAG_N_USED
                ..FSP_HEADER_OFFSET + FSP_FRAG_N_USED + 4],
            frag_n_used,
        );
    }

    /// Sets the space flags in the FSP header.
    ///
    /// Space flags define various properties of the tablespace.
    ///
    /// # Arguments
    ///
    /// * `space_flags` - The space flags to set
    ///
    pub fn fsp_set_space_flags(&mut self, space_flags: u32) {
        mach_write_to_4(
            &mut self.bm()[FSP_HEADER_OFFSET + FSP_SPACE_FLAGS
                ..FSP_HEADER_OFFSET + FSP_SPACE_FLAGS + 4],
            space_flags,
        )
    }

    /// Initializes the FSP (File Space) header in this page.
    ///
    /// This method sets up the file space header at the beginning of the page,
    /// which includes space ID, size information, and initializes the linked lists
    /// that track free, partially free, and full extents.
    ///
    /// # Arguments
    ///
    /// * `space_id` - The unique identifier for this tablespace
    /// * `space_size` - The initial size of the tablespace in pages
    ///
    pub fn header_init(&mut self, space_id: u32, space_size: u32) {
        let start = FSP_HEADER_OFFSET; // Byte 38
        let end = start + FSP_HEADER_SIZE; // Byte 150 (Total 112 Bytes)
        self.bm()[start..end].fill(0);

        self.fsp_set_space_id(space_id);
        self.fsp_set_not_used(0);

        self.fsp_set_fsp_size(space_size);
        self.fsp_set_space_flags(0);
        self.fsp_set_fsp_free_limit(0);
        self.set_fsp_frag_n_used(0);

        // Flags and frag_n_used are already zeroed

        // Below are 5 linked lists
        let heads = [
            FSP_FREE,            // free list Byte 62-77 [38 + 24 -- 38+24+16]
            FSP_FREE_FRAG,       // partially free extents // Byte 78-93
            FSP_FULL_FRAG,       // list of full extents // Byte 94-109
            FSP_SEG_INODES_FULL, // or “full” segment‐inode pages
            FSP_SEG_INODES_FREE, // for “free” segment‐inode pages
        ];
        for &off in &heads {
            let abs = start + off;
            let base_node = FLstBaseNode::new(
                FilAddr { page_no: 0, byte_off: off as u16 },
                0,
                FilAddr::NULL,
                FilAddr::NULL,
            );

            write_flst_base_node(&base_node, &mut self.bm()[abs..]);
        }

        mach_write_to_4(
            &mut self.bm()[start + FSP_SEG_ID..start + FSP_SEG_ID + 4],
            0,
        );
    }

    /// Allocates a free extent from the FSP_FREE list, marks it as partially used,
    /// and moves it to the FSP_FREE_FRAG list.
    ///
    /// This function will:
    /// • Pick one free extent from the free list
    /// • Mark it as “partially used”
    /// • Move it to the “fragmented list”
    /// • Return its index
    ///
    pub fn alloc_free_extent(&mut self) -> Option<u32> {
        // Step 1: Read the first node in the FSP_FREE list.
        let first = self.flst(&FspHeaderLstType::Free).first();
        if first.is_null() {
            return None;
        }
        let extent_off = first.byte_off as usize;
        let rel_off = extent_off.checked_sub(XDES_ARR_OFFSET)?;

        // Step 2: Initialize the extent descriptor and mark as partially used
        {
            let mut xdes = self.xdes_at_mut(extent_off).ok()?;
            xdes.xdes_init();
            xdes.set_state(XDES_FREE_FRAG);
        }

        // Step 3: Move it from FSP_FREE to FSP_FREE_FRAG.
        self.local_list_remove(FSP_FREE, extent_off).ok()?;
        self.local_list_add_last(FSP_FREE_FRAG, extent_off, first).ok()?;

        // Step 4: Return extent index
        Some((rel_off / XDES_SIZE) as u32)
    }

    /// Mutable view of the descriptor that starts at byte `extent_off`.
    fn xdes_at_mut(
        &mut self,
        extent_off: usize,
    ) -> Result<Xdes<&mut [u8]>, DbErr> {
        if extent_off < XDES_ARR_OFFSET {
            return Err(DbErr::Corruption);
        }
        let r = checked_range(UNIV_PAGE_SIZE, extent_off, XDES_SIZE)?;
        Xdes::new_checked(&mut self.bm()[r])
    }

    /// `flst_remove` for an extent descriptor whose list (base node at
    /// `FSP_HEADER_OFFSET + base`) and neighbours all live on this page; the
    /// neighbours are found through the byte offsets of their addresses.
    fn local_list_remove(
        &mut self,
        base: usize,
        extent_off: usize,
    ) -> Result<(), DbErr> {
        let (prev, next) = {
            let node = local_node(self.b(), extent_off + XDES_NODE_OFFSET)?;
            (node.prev(), node.next())
        };
        let buf = self.bm();
        if prev.is_null() {
            local_base_mut(buf, base)?.set_first(next);
        } else {
            local_node_mut(buf, prev.byte_off as usize + XDES_NODE_OFFSET)?
                .set_next(next);
        }
        if next.is_null() {
            local_base_mut(buf, base)?.set_last(prev);
        } else {
            local_node_mut(buf, next.byte_off as usize + XDES_NODE_OFFSET)?
                .set_prev(prev);
        }
        let mut base_node = local_base_mut(buf, base)?;
        let len = base_node.len().checked_sub(1).ok_or(DbErr::Corruption)?;
        base_node.set_len(len);
        Ok(())
    }

    /// `flst_add_last` for an extent descriptor of this page; see
    /// [`FspHeader::local_list_remove`].
    fn local_list_add_last(
        &mut self,
        base: usize,
        extent_off: usize,
        addr: FilAddr,
    ) -> Result<(), DbErr> {
        let buf = self.bm();
        let (len, last) = {
            let b = local_base_mut(buf, base)?;
            (b.len(), b.last())
        };
        {
            let mut node = local_node_mut(buf, extent_off + XDES_NODE_OFFSET)?;
            node.set_prev(if len == 0 { FilAddr::NULL } else { last });
            node.set_next(FilAddr::NULL);
        }
        if len != 0 {
            local_node_mut(buf, last.byte_off as usize + XDES_NODE_OFFSET)?
                .set_next(addr);
        }
        let mut b = local_base_mut(buf, base)?;
        if len == 0 {
            b.set_first(addr);
        }
        b.set_last(addr);
        b.set_len(len.checked_add(1).ok_or(DbErr::Corruption)?);
        Ok(())
    }

    /// Frees a single page and moves the extent between lists based on usage.
    ///
    /// This method marks a page as free and updates the extent's state. If all pages
    /// in the extent become free, the extent is moved from the FREE_FRAG list to the
    /// FREE list.
    ///
    /// # Arguments
    ///
    /// * `page_no` - The page number to free
    ///
    pub fn free_page(&mut self, page_no: u32) {
        let extent_no = page_no / FSP_EXTENT_SIZE as u32;
        let page_idx = (page_no % FSP_EXTENT_SIZE as u32) as usize;
        let extent_off = XDES_ARR_OFFSET + extent_no as usize * XDES_SIZE;

        let Ok(mut xdes) = self.xdes_at_mut(extent_off) else {
            return;
        };
        xdes.set_bit(page_idx, XDES_FREE_BIT, true);

        if xdes.used_count() == 0 {
            xdes.set_state(XDES_FREE);

            let this_addr = FilAddr {
                page_no: extent_no * FSP_EXTENT_SIZE as u32,
                byte_off: extent_off as u16,
            };

            // A corrupt list is reported by the list helpers; the extent
            // then stays where it is.
            let _ = self
                .local_list_remove(FSP_FREE_FRAG, extent_off)
                .and_then(|()| {
                    self.local_list_add_last(FSP_FREE, extent_off, this_addr)
                });
        } else {
            xdes.set_state(XDES_FREE_FRAG);
        }
    }

    /// Allocates one page from the tablespace.
    ///
    /// This method is responsible for allocating one page from the tablespace. It works by:
    /// 1. Searching partially used extents (i.e., FSP_FREE_FRAG list)
    /// 2. Picking the first extent descriptor from that list
    /// 3. Asking that extent for a free page via `ExtentDescriptor::alloc_page()`
    /// 4. Updating the list pointers and state if the extent becomes full
    ///
    /// # Returns
    ///
    /// * `Some(page_no)` - The page number of the allocated page
    /// * `None` - If no free page could be allocated
    ///
    pub fn alloc_page(&mut self) -> Option<u32> {
        // Get the FSP FREE_FRAG_LIST
        let first = self.flst(&FspHeaderLstType::FreeFrag).first();
        if first.is_null() {
            return None;
        }
        let extent_off = first.byte_off as usize;
        let extent_no = extent_off.checked_sub(XDES_ARR_OFFSET)? / XDES_SIZE;

        let mut xdes = self.xdes_at_mut(extent_off).ok()?;
        let page_no = xdes.alloc_page(extent_no as u32)?;

        if xdes.is_full() {
            // If extent is now full, move it to FSP_FULL_FRAG
            let this_addr =
                FilAddr { page_no: 0, byte_off: extent_off as u16 };
            self.local_list_remove(FSP_FREE_FRAG, extent_off).ok()?;
            self.local_list_add_last(FSP_FULL_FRAG, extent_off, this_addr)
                .ok()?;
        }
        Some(page_no)
    }

    /*
    IMP
    Allocate one page from the tablespace, using this order of preference:
    1.	Try to find a partially used extent (a FREE_FRAG extent) and allocate a page from it.
    2.	If no such extent exists, allocate a brand-new extent (FREE extent),
    convert it into a FREE_FRAG, and allocate the first page from it.
    */
    pub fn alloc_single_page(&mut self) -> Option<u32> {
        // Step 1: Try to allocate from existing partially used extents
        if let Some(page_no) = self.alloc_page() {
            return Some(page_no);
        }

        // Step 2: No FREE_FRAG extents — try allocating a fresh extent
        let extent_no = self.alloc_free_extent()?; // None means space exhausted
        let extent_off = XDES_ARR_OFFSET + extent_no as usize * XDES_SIZE;

        // Step 3: Allocate one page from the fresh extent
        self.xdes_at_mut(extent_off).ok()?.alloc_page(extent_no)
    }

    /*
    This method tries to allocate n pages from a tablespace. But InnoDB (and our simplified model) only supports:
     •	allocating 1 page (from a partially free extent),
     •	or a full extent of 64 pages (all pages from a fresh extent).
    */
    pub fn alloc_n_pages(&mut self, n: usize) -> Option<Vec<u32>> {
        if n == 0 {
            return None;
        }

        if n == 1 {
            // “If alloc_single_page() gives me Some(p),
            // wrap that p in a new vector vec![p]. p = pageNumber. Otherwise, propagate None.”
            return self.alloc_single_page().map(|p| vec![p]);
        }

        if n == FSP_EXTENT_SIZE {
            let extent_no = self.alloc_free_extent()?;
            let base_page = extent_no * (FSP_EXTENT_SIZE as u32);
            let pages =
                (0..FSP_EXTENT_SIZE).map(|i| base_page + i as u32).collect();
            return Some(pages); // Returning page numbers
        }

        // InnoDB doesn't support allocating partial extents
        None
    }

    /// Extends the space by one extent and returns the new extent number
    pub fn extend_space(&mut self) -> Option<u32> {
        // 1. Read the current space size
        let current_pages = self.fsp_get_fsp_size();

        // 2. Determine a new extent number and its byte offset
        let new_extent_no = current_pages / FSP_EXTENT_SIZE as u32;
        let extent_off = XDES_ARR_OFFSET + new_extent_no as usize * XDES_SIZE;

        // 3. Initialize the new extent descriptor: all pages free
        {
            let mut xdes = self.xdes_at_mut(extent_off).ok()?;
            xdes.xdes_init();
            xdes.set_state(XDES_FREE);
        }

        // 4. Add this extent to the FSP_FREE list
        let this_addr = FilAddr {
            page_no: 0, // Can be 0 because we're not using it here
            byte_off: extent_off as u16,
        };
        self.local_list_add_last(FSP_FREE, extent_off, this_addr).ok()?;

        // 5. Update space size
        let new_size = current_pages + FSP_EXTENT_SIZE as u32;
        self.fsp_set_fsp_size(new_size);

        Some(new_extent_no)
    }

    pub fn is_page_free(&mut self, page_no: u32) -> bool {
        let extent_no = page_no / FSP_EXTENT_SIZE as u32;
        let page_idx = (page_no % FSP_EXTENT_SIZE as u32) as usize;
        let extent_off = XDES_ARR_OFFSET + extent_no as usize * XDES_SIZE;

        let xdes = self.get_extent_descriptor(ExtentNo(extent_no));

        xdes.get_bit(page_idx, XDES_FREE_BIT)
    }

    /// Check if the extent is used.
    ///
    /// # Arguments
    ///
    /// * `extent_no`: Extent number to check.
    ///
    /// # Returns
    ///
    /// `true` if the extent is used (has at least one page allocated), `false` otherwise.
    ///
    pub fn is_extent_used(&mut self, extent_no: ExtentNo) -> bool {
        let xdes = self.get_extent_descriptor(extent_no);
        xdes.used_count() > 0
    }

    pub fn space_available(&mut self) -> usize {
        let mut free_pages = 0;
        let total_extents =
            (self.fsp_get_fsp_size()) as usize / FSP_EXTENT_SIZE;

        for extent_no in 0..total_extents {
            let xdes = self.get_extent_descriptor(ExtentNo(extent_no as u32));

            free_pages += xdes.free_count(); // Number of pages marked as free in this extent
        }

        free_pages
    }

    pub fn get_extent_descriptor(
        &mut self,
        extent_no: ExtentNo,
    ) -> ExtentDescriptor<'_> {
        let extent_off = XDES_ARR_OFFSET + extent_no.0 as usize * XDES_SIZE;
        let (_, xdes_area) = self.bm().split_at_mut(XDES_ARR_OFFSET);
        let rel_off = extent_off - XDES_ARR_OFFSET;
        let xdes_buf = &mut xdes_area[rel_off..rel_off + XDES_SIZE];
        ExtentDescriptor::new(xdes_buf)
    }

    pub fn get_extent_descriptor_using_offset(
        &mut self,
        extent_off: usize,
    ) -> ExtentDescriptor<'_> {
        let (_, xdes_area) = self.bm().split_at_mut(XDES_ARR_OFFSET);
        let rel_off = extent_off - XDES_ARR_OFFSET;
        let xdes_buf = &mut xdes_area[rel_off..rel_off + XDES_SIZE];
        ExtentDescriptor::new(xdes_buf)
    }
}

/// Enum representing the possible states of an extent descriptor.
#[repr(u8)]
pub enum XDesState {
    /// XDES_FREE
    Free = 1,
    /// XDES_FREE_FRAG
    FreeFrag = 2,
    /// XDES_FULL_FRAG
    FullFrag = 3,
    /// XDES_FSEG
    Fseg = 4,
}

/// Represents an extent descriptor in the InnoDB tablespace.
///
/// An extent descriptor manages a group of 64 pages (an "extent") and tracks
/// which pages are free or used. It also maintains the state of the extent
/// (free, partially free, or full) and provides methods to allocate and
/// deallocate pages within the extent.
/// `B` starts at the descriptor and holds at least [`XDES_SIZE`] bytes.
pub struct Xdes<B> {
    /// The descriptor bytes.
    buf: B,
}

/// The descriptor view over a mutably borrowed slice.
pub type ExtentDescriptor<'a> = Xdes<&'a mut [u8]>;

impl<B: AsRef<[u8]>> Xdes<B> {
    /// Wraps a descriptor. Fails with [`DbErr::Corruption`] if `buf` is
    /// shorter than [`XDES_SIZE`].
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < XDES_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(Xdes { buf })
    }

    #[inline]
    fn b(&self) -> &[u8] {
        self.buf.as_ref()
    }

    pub fn xdes_get_flst_node(&self, fil_addr: &FilAddr) -> FLstNode {
        parse_flst_node(fil_addr, self.b())
    }

    /// Read one of the two bits (free or clean) for page `page_idx`.
    ///
    /// - `page_idx` is 0..63
    /// - `which` is either `XDES_FREE_BIT` (0) or `XDES_CLEAN_BIT` (1)
    pub fn get_bit(&self, page_idx: usize, which: usize) -> bool {
        // Compute the absolute bit index in the 16-byte (128-bit) bitmap
        let bit = page_idx * XDES_BITS_PER_PAGE + which;
        // Find which byte in the descriptor holds that bit
        let byte_off = XDES_BITMAP + (bit / 8);
        // And which bit position (0-7) inside that byte
        let bit_in_byte = bit % 8;
        // Mask it out and test if it's non-zero
        (self.b()[byte_off] & (1 << bit_in_byte)) != 0
    }

    /// Returns the count of pages in this extent that are currently in use.
    ///
    /// This method counts how many pages have their XDES_FREE_BIT cleared,
    /// indicating that they are allocated and in use.
    ///
    /// # Returns
    ///
    /// The number of pages (0-64) that are currently in use
    ///
    pub fn used_count(&self) -> usize {
        let mut used = 0;
        for page_idx in 0..FSP_EXTENT_SIZE {
            if !self.get_bit(page_idx, XDES_FREE_BIT) {
                used += 1;
            }
        }
        used
    }

    /// Returns the count of pages in this extent that are currently free.
    ///
    /// This method counts how many pages have their XDES_FREE_BIT set,
    /// indicating that they are available for allocation.
    ///
    /// # Returns
    ///
    /// The number of pages (0-64) that are currently free
    ///
    pub fn free_count(&self) -> usize {
        let mut count = 0;
        for page_id in 0..FSP_EXTENT_SIZE {
            if self.get_bit(page_id, XDES_FREE_BIT) {
                count += 1;
            }
        }
        count
    }

    /// Finds the first page index where the specified bit is set.
    ///
    /// This method searches through all pages in the extent to find the first one
    /// where the specified bit (free or clean) is set to 1.
    ///
    /// # Arguments
    ///
    /// * `which` - The bit to check, either XDES_FREE_BIT (0) or XDES_CLEAN_BIT (1)
    ///
    /// # Returns
    ///
    /// * `Some(page_idx)` with the index of the first page where the bit is set
    /// * `None` if no pages have the specified bit set
    ///
    pub fn find_bit(&self, which: usize) -> Option<usize> {
        (0..FSP_EXTENT_SIZE).find(|&page_idx| self.get_bit(page_idx, which))
    }

    /// Reads the 4-byte descriptor state.
    ///
    /// This method retrieves the current state of the extent descriptor, which can be
    /// one of the following values:
    /// - XDES_FREE: All pages in the extent are free
    /// - XDES_FREE_FRAG: Some pages in the extent are free, some are used
    /// - XDES_FULL_FRAG: All pages in the extent are used
    /// - XDES_FSEG: The extent belongs to a specific segment
    ///
    /// # Returns
    ///
    /// The current state of the extent descriptor as an usize value
    ///
    pub fn state(&self) -> usize {
        mach_read_from_4(&self.b()[XDES_STATE..XDES_STATE + 4]) as usize
    }

    /// Returns true if **all** 64 pages are still free.
    pub fn is_free(&self) -> bool {
        self.state() == XDES_FREE
    }

    /// Returns true if **no** pages are free (i.e. all are used).
    pub fn is_full(&self) -> bool {
        self.state() == XDES_FULL_FRAG
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> Xdes<B> {
    /// Wraps a descriptor; panics if `buf` is shorter than [`XDES_SIZE`].
    /// Prefer [`Xdes::new_checked`] for bytes read from disk.
    pub fn new(buf: B) -> Self {
        Xdes::new_checked(buf).expect("extent descriptor buffer too short")
    }

    #[inline]
    fn bm(&mut self) -> &mut [u8] {
        self.buf.as_mut()
    }

    /// In debug builds, mark the memory as invalid (for sanitizer/debug hooks).
    #[cfg(debug_assertions)]
    fn univ_mem_invalid(&mut self) {
        // Fill with a recognizable pattern (0xCC) to catch uninitialized reads
        self.bm().fill(0xCC);
    }

    /// No-op in non-debug builds
    #[cfg(not(debug_assertions))]
    fn univ_mem_invalid(&mut self) {}

    /// Initializes a file page with basic header information.
    ///
    /// This method performs the low-level initialization of a page buffer:
    /// - Zeros out the entire page
    /// - Sets the page number
    /// - Clears the LSN field
    /// - Sets the space ID
    /// - Clears the trailer (checksum) area
    ///
    /// # Arguments
    ///
    /// * `page_no` - The page number to assign to this page
    /// * `space_id` - The space ID to assign to this page
    ///
    pub fn init_file_page_low(&mut self, page_no: PageNo, space_id: SpaceId) {
        // debug‐only memory invalidation
        self.univ_mem_invalid();

        // zero the entire 16 KiB page
        self.bm().fill(0);

        // write the 4-byte page number (big-endian)
        self.bm()[FIL_PAGE_OFFSET..FIL_PAGE_OFFSET + 4]
            .copy_from_slice(&page_no.to_be_bytes());

        // clear the 8-byte LSN
        self.bm()[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].fill(0);

        // write the 4-byte space-ID
        self.bm()[FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4]
            .copy_from_slice(&space_id.to_be_bytes());

        // clear the 8-byte trailer (checksum, etc.)
        let trailer_off = UNIV_PAGE_SIZE - FIL_PAGE_END_LSN_CHKSUM;
        self.bm()[trailer_off..trailer_off + FIL_PAGE_END_LSN_CHKSUM].fill(0);

        // duplicate space‐ID if you want C++ fidelity
        self.bm()[FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4]
            .copy_from_slice(&space_id.to_be_bytes());
    }

    /// Calculate the descriptor page for a given page number.
    ///
    pub fn xdes_calc_descriptor_page(page_no: PageNo) -> PageNo {
        ut_align_down(page_no, UNIV_PAGE_SIZE as PageNo)
    }

    /// Calculate the descriptor index with the descriptor page.
    pub fn xdes_calc_descriptor_index(page_no: PageNo) -> ExtentNo {
        ExtentNo(
            (ut_2pow_remainder(page_no as usize, UNIV_PAGE_SIZE)
                / FSP_EXTENT_SIZE) as u32,
        )
    }

    /// Initializes a file page with transaction logging.
    ///
    /// This method wraps the low-level page initialization in a mini-transaction
    /// and would emit a redo log record in a full implementation. It provides a
    /// higher-level interface for page initialization that ensures proper recovery.
    ///
    /// # Arguments
    ///
    /// * `page_no` - The page number to assign to this page
    /// * `space_id` - The space ID to assign to this page
    /// * `mtr` - The mini-transaction context (commented out in the current implementation)
    ///
    pub fn init_file_page(
        &mut self,
        page_no: u32,
        space_id: u32,
        /* mtr: &mut Mtr */
    ) {
        self.init_file_page_low(page_no, space_id);
        // TODO: mlog_write_initial_log_record(&mut self.buf, MlogType::InitFilePage, mtr);
    }

    /// Initialize this extent descriptor:
    /// - set every page’s two-bit entry to `11` (free & clean)
    /// - write the 4-byte state = XDES_FREE
    pub fn xdes_init(&mut self) {
        // 1) Fill the 16-byte bitmap (bytes 24..40) with 0xFF
        self.bm()[XDES_BITMAP..XDES_SIZE].fill(0xFF);

        // 2) Write the 4-byte state = XDES_FREE at bytes 20..24
        self.set_state(XDES_FREE);

        // TODO: emit corresponding MTR log record here
    }

    /// Set or clear one of the two bits (free or clean) for page `page_idx`.
    ///
    /// * `page_idx` - is 0..63
    /// * `which` - is `XDES_FREE_BIT` or `XDES_CLEAN_BIT`
    /// * `val` - means set the bit to 1; `false` clears it to 0
    ///
    pub fn set_bit(&mut self, page_idx: usize, which: usize, val: bool) {
        let bit = page_idx * XDES_BITS_PER_PAGE + which;
        let byte_off = XDES_BITMAP + (bit / 8);
        let bit_in_byte = bit % 8;
        let mask = 1 << bit_in_byte;
        if val {
            // Turn that bit on, leave others alone
            self.bm()[byte_off] |= mask;
        } else {
            // Turn that bit off, leave others alone
            self.bm()[byte_off] &= !mask;
        }
        // TODO: emit MTR log record for this bit change
    }

    /// Writes the 4-byte descriptor state.
    ///
    /// This method updates the state of the extent descriptor to reflect its current
    /// allocation status.
    ///
    /// # Arguments
    ///
    /// * `state` - The new state to set, one of XDES_FREE, XDES_FREE_FRAG, XDES_FULL_FRAG, or XDES_FSEG
    ///
    pub fn set_state(&mut self, state: usize) {
        mach_write_to_4(
            &mut self.bm()[XDES_STATE..XDES_STATE + 4],
            state as u32,
        );
        // TODO: emit MTR log record for state change
    }

    /// Allocate one free page from this extent.
    ///
    /// - Finds the first free page bit.
    /// - Clears it (marking that page “used”).
    /// - Updates the descriptor state to either FULL (if now empty) or
    ///   FREE_FRAG (still has some left).
    /// - Returns the global page number = `extent_no * 64 + page_idx`.
    /// - Returns `None` if `is_full()`.
    pub fn alloc_page(&mut self, extent_no: u32) -> Option<u32> {
        // 1) Find a free page
        let page_idx = self.find_bit(XDES_FREE_BIT)?;
        // 2) Mark it used
        self.set_bit(page_idx, XDES_FREE_BIT, false);
        // 3) Recompute and write new state
        let used = self.used_count();
        let new_state = if used == FSP_EXTENT_SIZE {
            XDES_FULL_FRAG
        } else {
            XDES_FREE_FRAG
        };
        self.set_state(new_state);
        // 4) Compute and return the global page number
        Some(extent_no * (FSP_EXTENT_SIZE as u32) + page_idx as u32)
    }
}

/// Represents a single **file segment inode** (`fseg_inode_t`)
/// inside an InnoDB inode page (`FIL_PAGE_TYPE_INODE`).
///
/// Each inode entry is a fixed-size structure of [`FSEG_INODE_SIZE`] bytes
/// (192 bytes), which tracks the extents and fragment pages owned by
/// a single file segment (e.g. a B-tree leaf segment, non-leaf segment,
/// or a BLOB column segment).
///
/// # Layout
///
/// An `fseg_inode_t` on the disk contains:
///
/// - **Three extent list heads** (`FREE`, `NOT_FULL`, `FULL`)
///   Each is a [`flst_base_node_t`] (12 bytes) pointing into
///   [`xdes_t`] extent descriptors owned by this segment.
///
/// - **Segment ID** (`FSEG_ID`, 8 bytes)  
///   Uniquely identifies the file segment.
///   `0` means unused/free.
///
/// - **Reserved / Magic (4 bytes)**  
///   Internal marker field.
///
/// - **Fragment page array (`frag_arr`, 32 × 4 = 128 bytes)**  
///   Tracks up to 32 individually allocated pages from
///   fragment extents (for small segments).
///
/// Total size = 192 bytes = [`FSEG_INODE_SIZE`].
///
/// `B` starts at the inode and holds at least [`FSEG_INODE_SIZE`] bytes.
pub struct Inode<B> {
    buf: B,
}

/// The inode view over a mutably borrowed slice.
pub type FSegInode<'a> = Inode<&'a mut [u8]>;

impl<B: AsRef<[u8]>> Inode<B> {
    /// Wraps an inode. Fails with [`DbErr::Corruption`] if `buf` is shorter
    /// than [`FSEG_INODE_SIZE`].
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < FSEG_INODE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(Inode { buf })
    }

    #[inline]
    fn b(&self) -> &[u8] {
        self.buf.as_ref()
    }

    /// Get the segment inode ID from the inode buffer.
    ///
    /// This method reads the first 8 bytes of the inode buffer,
    /// which contains the segment ID.
    ///
    /// # Returns
    ///
    /// The segment ID as a 64-bit unsigned integer.
    ///
    pub fn fseg_inode_get_fseg_id(&self) -> u64 {
        mach_read_from_8(self.b())
    }

    /// Get the page number from the nth fragment page slot.
    ///
    /// # Arguments
    ///
    /// * `n`: The index of the fragment page slot (0-based).
    ///
    /// # Returns
    ///
    /// `PageNo` at the nth frag position.
    pub fn fseg_get_nth_frag_page_no(&self, n: usize) -> PageNo {
        ut_ad!(n < FSEG_FRAG_ARR_N_SLOTS);

        let start = FSEG_ARR_OFFSET + n * FSEG_FRAG_SLOT_SIZE;
        let end = start + FSEG_FRAG_SLOT_SIZE;
        mach_read_from_4(&self.b()[start..end])
    }

    /// Find a free fragment page slot.
    ///
    /// # Returns
    ///
    /// `Some(usize)` is the index of the first free fragment page slot,
    /// or `None` if all slots are used.
    ///
    pub fn fseg_find_free_frag_page_slot(&self) -> Option<usize> {
        (0..FSEG_FRAG_ARR_N_SLOTS)
            .find(|&i| self.fseg_get_nth_frag_page_no(i) == FILL_NULL)
    }

    /// Find a fragment page slot which is used and last in the array.
    ///
    /// # Returns
    ///
    /// `Some(uszie)` is the index of the first free fragment page slot,
    /// or `None` if all slots are used.
    ///
    pub fn fseg_find_last_used_frag_page_slot(&self) -> Option<usize> {
        (0..FSEG_FRAG_ARR_N_SLOTS)
            .rev()
            .find(|&i| self.fseg_get_nth_frag_page_no(i) != FILL_NULL)
    }

    /// Calculate reserved fragment page slots.
    ///
    /// # Returns
    ///
    /// `usize` total count of reserved fragment page slots.
    pub fn fseg_get_n_frag_pages(&self) -> usize {
        (0..FSEG_FRAG_ARR_N_SLOTS)
            .filter(|&i| self.fseg_get_nth_frag_page_no(i) != FILL_NULL)
            .count()
    }

    /// Get all the frag pages from the inode slot.
    #[cfg(test)]
    pub fn fseg_get_all_frag_pages(&self) -> Vec<PageNo> {
        (0..FSEG_FRAG_ARR_N_SLOTS)
            .map(|i| self.fseg_get_nth_frag_page_no(i))
            .collect::<Vec<_>>()
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> Inode<B> {
    #[inline]
    fn bm(&mut self) -> &mut [u8] {
        self.buf.as_mut()
    }

    /// Initialize the inode entry.
    ///
    /// * `mtr` - Mini-transaction for logging the operation
    ///
    pub fn init(&mut self, mtr: &mut Mtr) {
        // Go through all the slots and set the fragment slot to FILL_NULL.
        for i in 0..FSEG_FRAG_ARR_N_SLOTS {
            self.fseg_set_nth_frag_page_no(i, FILL_NULL, mtr);
        }
    }

    /// Set the segment inode ID in the inode buffer.
    ///
    /// # Arguments
    ///
    /// * `fseg_id` - The segment ID to set, represented as a `FSegId`.
    ///
    pub fn fseg_inode_set_fseg_id(&mut self, fseg_id: FSegId) {
        mach_write_to_8(self.bm(), fseg_id.0);
    }

    /// Set the page number for the nth fragment page slot.
    ///
    /// # Arguments
    ///
    /// * `n`: The index of the fragment page slot (0-based).
    /// * `page_no`: The page no to write to the slot.
    /// * `mtr` - Mini-transaction for logging the operation.
    ///
    pub fn fseg_set_nth_frag_page_no(
        &mut self,
        n: usize,
        page_no: PageNo,
        mtr: &mut Mtr,
    ) {
        ut_ad!(n < FSEG_FRAG_ARR_N_SLOTS);

        let start = FSEG_ARR_OFFSET + n * FSEG_FRAG_SLOT_SIZE;
        let end = start + FSEG_FRAG_SLOT_SIZE;
        mach_write_to_4(&mut self.bm()[start..end], page_no);

        // mtr.write_u32()
    }
}

/// Represents a ** InnoDB inode page ** (`FIL_PAGE_TYPE_INODE`).
///
/// An inode page stores multiple [`fseg_inode_t`] entries (each 192 bytes),
/// which describe file segments belonging to B‑trees or BLOB columns.
///
/// # Layout
///
/// Each inode page is 16 KB (`UNIV_PAGE_SIZE`) and consists of:
///
/// - The standard page header (`FIL_PAGE_HEADER`)
/// - An array of [`fseg_inode_t`] entries (≈85 entries per page)
///
pub struct InodePage<B> {
    page: Page<B>,
}

/// The inode page view over a mutably borrowed page.
pub type FSegInodePage<'a> = InodePage<&'a mut [u8]>;

impl<B: AsRef<[u8]>> InodePage<B> {
    /// Creates a new segment inode page from a Page.
    ///
    /// # Arguments
    ///
    /// * `page` - The page to wrap
    ///
    pub fn new(page: Page<B>) -> Self {
        Self { page }
    }

    /// Gets the previous page number in the linked list of segment inode pages.
    ///
    /// # Returns
    ///
    /// `PageNo` - The previous page number
    ///
    pub fn get_prev_page(&self) -> PageNo {
        self.page.prev()
    }

    /// Gets the next page number in the linked list of segment inode pages.
    ///
    /// # Returns
    ///
    /// `PageNo` - The next page number
    ///
    pub fn get_next_page(&self) -> PageNo {
        self.page.next()
    }

    /// Gets the page number of this segment inode page.
    ///
    /// # Returns
    ///
    /// `PageNo` - The page number
    ///
    pub fn get_page_no(&self) -> PageNo {
        self.page.page_no()
    }

    /// Read-only view of the `n`-th inode of the page.
    pub fn nth_inode(&self, n: usize) -> Result<Inode<&[u8]>, DbErr> {
        if n >= FSP_SEG_INODES_PER_PAGE {
            return Err(DbErr::Corruption);
        }
        let start = FSEG_ARR_OFFSET + n * FSEG_INODE_SIZE;
        Inode::new_checked(self.page.slice(start, FSEG_INODE_SIZE)?)
    }

    /// Find an unused segment inode on a segment inode page.
    ///
    /// # Arguments
    ///
    /// * `mtr` - Mini-transaction for logging the operation
    ///
    /// # Returns
    ///
    /// `Some(n)` where `n` is the index of the first unused inode, or `None` if all inodes are used.
    ///
    pub fn fsp_seg_inode_page_find_free(
        &self,
        mtr: &mut Mtr,
    ) -> Option<usize> {
        for n in 0..FSP_SEG_INODES_PER_PAGE {
            let inode =
                self.nth_inode(n).expect("n < FSP_SEG_INODES_PER_PAGE");
            if inode.fseg_inode_get_fseg_id() == 0 {
                return Some(n);
            }
        }

        None
    }

    /// Find a used segment inode on a segment inode page.
    ///
    /// # Arguments
    ///
    /// * `mtr` - Mini-transaction for logging the operation
    ///
    /// # Returns
    ///
    /// `Some(n)` where `n` is the index of the first used inode, or `None` if all inodes are unused.
    ///
    pub fn fsp_seg_inode_page_find_used(
        &self,
        mtr: &mut Mtr,
    ) -> Option<usize> {
        for n in 0..FSP_SEG_INODES_PER_PAGE {
            let inode =
                self.nth_inode(n).expect("n < FSP_SEG_INODES_PER_PAGE");
            if inode.fseg_inode_get_fseg_id() != 0 {
                return Some(n);
            }
        }

        None
    }

    /// Get all the segment ids on the fseg inode page.
    ///
    /// # Returns
    ///
    /// `Vec<FSegId>` containing all the segment ids on the page.
    ///
    #[cfg(test)]
    pub fn fsp_seg_inode_page_get_seg_ids(
        &self,
        mtr: &mut Mtr,
    ) -> Vec<FSegId> {
        let mut seg_ids = Vec::new();
        for n in 0..FSP_SEG_INODES_PER_PAGE {
            let inode =
                self.nth_inode(n).expect("n < FSP_SEG_INODES_PER_PAGE");
            seg_ids.push(FSegId(inode.fseg_inode_get_fseg_id()));
        }
        seg_ids
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> InodePage<B> {
    /// Sets the previous page number in the linked list of segment inode pages.
    ///
    /// # Arguments
    ///
    /// * `prev_page` - The previous page number to set
    ///
    pub fn set_prev_page(&mut self, prev_page: PageNo) {
        self.page.set_prev(prev_page);
    }

    /// Sets the next page number in the linked list of segment inode pages.
    ///
    /// # Arguments
    ///
    /// * `next_page` - The next page number to set
    ///
    pub fn set_next_page(&mut self, next_page: PageNo) {
        self.page.set_next(next_page);
    }

    /// Retrieves the nth inode from the segment inode page.
    ///
    /// # Arguments
    ///
    /// * `n` - The index of the inode to retrieve (0-based)
    /// * `mtr` - Mini-transaction for logging the operation
    ///
    /// # Returns
    ///
    /// A `FsegInode` representing the nth inode in the segment inode page.
    ///
    pub fn fsp_seg_inode_page_get_nth_inode(
        &mut self,
        n: usize,
        mtr: &mut Mtr,
    ) -> Inode<&mut [u8]> {
        ut_ad!(n < FSP_SEG_INODES_PER_PAGE);
        ut_ad!(
            mtr.memo_contains(&MemoSlot::PageFix(
                self.page.page_id(),
                FixMode::Exclusive
            )),
            "page {} not fixed",
            self.page.page_id()
        );

        let start = FSEG_ARR_OFFSET + n * FSEG_INODE_SIZE;
        let buf = self
            .page
            .slice_mut(start, FSEG_INODE_SIZE)
            .expect("inode index inside the page");
        Inode::new_checked(buf).expect("slice has FSEG_INODE_SIZE bytes")
    }
}

pub type FLstBaseNodeFrame<'a> = ReadOnlyFrame<'a, FLST_BASE_NODE_SIZE>;

impl<'a> FLstBaseNodeFrame<'a> {
    /// Wraps a read-only frame of size `FLST_BASE_NODE_SIZE` as an FLstBaseNodeFrame.
    ///
    /// # Arguments
    ///
    /// * `frame` - The underlying fixed-size read-only frame buffer
    ///
    /// # Returns
    ///
    /// A new FLstBaseNodeFrame referencing the same bytes
    pub fn new(frame: ReadOnlyFrame<'a, FLST_BASE_NODE_SIZE>) -> Self {
        ReadOnlyFrame(frame.0)
    }
}

/// Parses a file list base node from a buffer.
///
/// # Arguments
///
/// * `fil_addr` - The file address of the base node
/// * `buf` - The buffer containing the base node data
///
/// # Returns
///
/// A `FLstBaseNode` representing the parsed base node
///
pub fn parse_flst_base_node(
    fil_addr: FilAddr,
    buf: FLstBaseNodeFrame,
) -> FLstBaseNode {
    let len = mach_read_from_4(buf.0);
    let first = parse_fil_addr(&buf.0[FLST_FIRST..]);
    let last = parse_fil_addr(&buf.0[FLST_LAST..]);

    FLstBaseNode::new(fil_addr, len as usize, first, last)
}

/// Parses a file list node from a buffer.
///
/// # Arguments
///
/// * `fil_addr` - A reference to the file address of the node
/// * `buf` - The buffer containing the node data
///
/// # Returns
///
/// A `FLstNode` representing the parsed node
///
pub fn parse_flst_node(fil_addr: &FilAddr, buf: &[u8]) -> FLstNode {
    let prev = parse_fil_addr(&buf[FLST_PREV..]);
    let next = parse_fil_addr(&buf[FLST_NEXT..]);
    FLstNode::new(*fil_addr, Some(prev), Some(next))
}

/// Parses a file address from a buffer.
///
/// # Arguments
///
/// * `buf` - The buffer containing the file address data
///
/// # Returns
///
/// A `FilAddr` representing the parsed file address
///
pub fn parse_fil_addr(buf: &[u8]) -> FilAddr {
    let page_no = mach_read_from_4(buf);
    let page_no =
        if page_no == FILL_NULL { FILL_NULL } else { page_no as PageNo };

    FilAddr { page_no, byte_off: mach_read_from_2(&buf[FIL_ADDR_BYTE..]) }
}

/// Writes a file list base node to a buffer.
///
/// # Arguments
///
/// * `flst_base_node` - A reference to the base node to write
/// * `buf` - The buffer to write the base node data to
///
pub fn write_flst_base_node(flst_base_node: &FLstBaseNode, buf: &mut [u8]) {
    // 1. Write the length.
    mach_write_to_4(buf, flst_base_node.len() as u32);

    // 2. Write the first and last page/byte offsets.
    write_fil_addr(flst_base_node.get_first(), &mut buf[FLST_FIRST..]);

    // 3. Write the last page/byte offsets.
    write_fil_addr(flst_base_node.get_last(), &mut buf[FLST_LAST..]);
}

/// Writes a file list node to a buffer.
///
/// # Arguments
///
/// * `flst_node` - A reference to the node to write
/// * `buf` - The buffer to write the node data to
///
pub fn write_flst_node(flst_node: &FLstNode, buf: &mut [u8]) {
    // 1. Write prev
    write_fil_addr(flst_node.get_prev(), &mut buf[FLST_PREV..]);

    // 2. Write next
    write_fil_addr(flst_node.get_next(), &mut buf[FLST_NEXT..]);
}

/// Writes a file address to a buffer.
///
/// # Arguments
///
/// * `fil_addr` - A reference to the file address to write
/// * `buf` - The buffer to write the file address data to
///
pub fn write_fil_addr(fil_addr: &FilAddr, buf: &mut [u8]) {
    // 1. Write the page number.
    mach_write_to_4(buf, fil_addr.page_no);

    // 2. Write the byte offset.
    mach_write_to_2(&mut buf[FIL_ADDR_BYTE..], fil_addr.byte_off);
}

impl PersistFLstOperation for FLstOperation {
    fn persist(
        &self,
        space_id: SpaceId,
        buf_pool: &Arc<BufPool>,
        mtr: &mut Mtr,
    ) -> Result<(), String> {
        // 1. First, update the fsp header with the new base node.
        let base_fill_addr = self.flst_base_node.get_fil_addr();
        {
            let block = buf_pool.get(Request {
                rw_latch: ReadWriteLatch::NoLatch,
                page_id: PageId { space_id, page_no: base_fill_addr.page_no },
                mode: BUF_GET_ALWAYS,
                mtr,
            });

            let block = some_or_panic!(block);
            let mut buf_block = block.write().unwrap();
            // The base address is relative to FSP_HEADER_OFFSET here.
            let r = checked_range(
                UNIV_PAGE_SIZE,
                FSP_HEADER_OFFSET + base_fill_addr.byte_off as usize,
                FLST_BASE_NODE_SIZE,
            )
            .map_err(|e| format!("list base node outside the page: {e:?}"))?;
            write_flst_base_node(
                &self.flst_base_node,
                &mut buf_block.bytes_mut()[r],
            );
        }

        // 2. Go through all the remaining nodes and update the corresponding page.
        for node in &self.nodes {
            let fil_addr = node.get_fil_addr();
            let block = buf_pool.get(Request {
                rw_latch: ReadWriteLatch::NoLatch,
                page_id: PageId { space_id, page_no: fil_addr.page_no },
                mode: BUF_GET_ALWAYS,
                mtr,
            });

            let block = some_or_panic!(block);
            let mut buf_block = block.write().unwrap();
            let r = checked_range(
                UNIV_PAGE_SIZE,
                fil_addr.byte_off as usize,
                FLST_NODE_SIZE,
            )
            .map_err(|e| format!("list node outside the page: {e:?}"))?;
            write_flst_node(node, &mut buf_block.bytes_mut()[r]);
        }

        Ok(())
    }
}
