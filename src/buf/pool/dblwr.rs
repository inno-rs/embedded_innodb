//! Doublewrite for the new pool (design 3.5, D9; ON_DISK.md section 7).
//!
//! The area is two blocks of `FSP_EXTENT_SIZE = 64` pages in the system
//! tablespace (on a 1.0.6-created data dir: `BLOCK1 = 64`, `BLOCK2 = 128`,
//! so pages 64..191). A flush batch is at most 64 pages, one block. The
//! batch is written to a block and space 0 is fsynced; then the pages go
//! to their home locations and the data files are fsynced; only then can
//! the block be reused. Each block has an async mutex held for that whole
//! sequence (the one deliberate lock-across-I/O), so at most two batches
//! are in flight, one per block (resolved Q7).
//!
//! Creating the area (`trx_sys_create_doublewrite_buf`) allocates two
//! extents through an fseg and needs fsp (L4), so it is not done here:
//! [`DoubleWrite::from_trx_sys`] uses the area only if the trx-sys header
//! magic is present, and [`DoubleWrite::new`] takes the block locations
//! explicitly (tests, or a caller that reserved the pages itself).
//!
//! [`DoubleWrite::restore`] runs at startup, before redo recovery: a home
//! page that fails the checksum check is replaced by its copy from the
//! area (`trx_sys_doublewrite_init_or_restore_pages`).

use std::collections::BTreeSet;

use tokio::sync::{Mutex, MutexGuard};
use tracing::{info, warn};

use crate::{
    buf::buf0checksum::buf_page_check,
    fil::{
        fil0fil::Fil,
        fil0types::{FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_OFFSET},
    },
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE},
    mach::mach0data::mach_read_from_4,
};

/// Pages per block. ref: `TRX_SYS_DOUBLEWRITE_BLOCK_SIZE` (=
/// `FSP_EXTENT_SIZE`).
pub const DBLWR_BLOCK_SIZE: usize = 64;
/// First page of block 1 on a 1.0.6-created system tablespace.
pub const DBLWR_DEFAULT_BLOCK1: PageNo = 64;
/// First page of block 2 on a 1.0.6-created system tablespace.
pub const DBLWR_DEFAULT_BLOCK2: PageNo = 128;
/// The trx-sys page. ref: `TRX_SYS_PAGE_NO`.
pub const TRX_SYS_PAGE_NO: PageNo = 5;
/// Offset of the doublewrite header in the trx-sys page. ref:
/// `TRX_SYS_DOUBLEWRITE` (`UNIV_PAGE_SIZE - 200`).
pub const TRX_SYS_DOUBLEWRITE: usize = UNIV_PAGE_SIZE - 200;
/// ref: `TRX_SYS_DOUBLEWRITE_MAGIC` (after the 10-byte fseg header).
pub const TRX_SYS_DOUBLEWRITE_MAGIC: usize = 10;
/// ref: `TRX_SYS_DOUBLEWRITE_BLOCK1`.
pub const TRX_SYS_DOUBLEWRITE_BLOCK1: usize = 14;
/// ref: `TRX_SYS_DOUBLEWRITE_BLOCK2`.
pub const TRX_SYS_DOUBLEWRITE_BLOCK2: usize = 18;
/// ref: `TRX_SYS_DOUBLEWRITE_MAGIC_N`.
pub const TRX_SYS_DOUBLEWRITE_MAGIC_N: u32 = 536_853_855;
/// The system tablespace.
const SYS_SPACE: SpaceId = 0;

/// The doublewrite area and its two block locks.
#[derive(Debug)]
pub struct DoubleWrite {
    blocks: [PageNo; 2],
    locks: [Mutex<()>; 2],
}

/// A reserved block. Hold it until the batch's home writes are fsynced.
#[derive(Debug)]
pub struct DblwrSlot<'a> {
    _g: MutexGuard<'a, ()>,
    /// First page (in space 0) of the block.
    pub first_page: PageNo,
}

impl DoubleWrite {
    /// An area whose blocks start at `block1` and `block2` of space 0
    /// (each [`DBLWR_BLOCK_SIZE`] pages). The caller guarantees these
    /// pages are reserved for doublewrite.
    pub fn new(block1: PageNo, block2: PageNo) -> Self {
        Self {
            blocks: [block1, block2],
            locks: [Mutex::new(()), Mutex::new(())],
        }
    }

    /// The area described by the trx-sys page header of space 0, or `None`
    /// if the doublewrite magic is absent (area not created yet: the pool
    /// then runs with doublewrite off, like 1.0.6 before creation).
    pub async fn from_trx_sys(fil: &Fil) -> Result<Option<Self>, DbErr> {
        let page =
            fil.read(SYS_SPACE, TRX_SYS_PAGE_NO, 0, UNIV_PAGE_SIZE).await?;
        let h = &page[TRX_SYS_DOUBLEWRITE..];
        if mach_read_from_4(&h[TRX_SYS_DOUBLEWRITE_MAGIC..])
            != TRX_SYS_DOUBLEWRITE_MAGIC_N
        {
            return Ok(None);
        }
        Ok(Some(Self::new(
            mach_read_from_4(&h[TRX_SYS_DOUBLEWRITE_BLOCK1..]),
            mach_read_from_4(&h[TRX_SYS_DOUBLEWRITE_BLOCK2..]),
        )))
    }

    /// First pages of the two blocks.
    pub fn blocks(&self) -> [PageNo; 2] {
        self.blocks
    }

    /// Space-0 page number of area slot `i` (0..128).
    pub fn slot_page_no(&self, i: usize) -> PageNo {
        assert!(i < 2 * DBLWR_BLOCK_SIZE);
        self.blocks[i / DBLWR_BLOCK_SIZE] + (i % DBLWR_BLOCK_SIZE) as PageNo
    }

    /// True if `id` lies inside the area.
    pub fn contains(&self, id: PageId) -> bool {
        id.space_id == SYS_SPACE
            && self.blocks.iter().any(|&b| {
                id.page_no >= b && id.page_no < b + DBLWR_BLOCK_SIZE as PageNo
            })
    }

    /// Write `pages` (`n * UNIV_PAGE_SIZE` bytes of stamped page images,
    /// `n <= 64`) to a free block and fsync space 0. The returned slot
    /// must be held until the home writes are durable.
    pub async fn write_block<'a>(
        &'a self,
        fil: &Fil,
        pages: &[u8],
    ) -> Result<DblwrSlot<'a>, DbErr> {
        assert!(pages.len() % UNIV_PAGE_SIZE == 0);
        assert!(pages.len() / UNIV_PAGE_SIZE <= DBLWR_BLOCK_SIZE);
        let (g, i) = match self.locks[0].try_lock() {
            Ok(g) => (g, 0),
            Err(_) => match self.locks[1].try_lock() {
                Ok(g) => (g, 1),
                Err(_) => {
                    // Both blocks busy: queue on either, whichever frees
                    // first.
                    tokio::select! {
                        g = self.locks[0].lock() => (g, 0),
                        g = self.locks[1].lock() => (g, 1),
                    }
                }
            },
        };
        let first_page = self.blocks[i];
        fil.write(SYS_SPACE, first_page, 0, pages).await?;
        fil.flush(SYS_SPACE).await?;
        Ok(DblwrSlot { _g: g, first_page })
    }

    /// Repair torn pages from the area. For each non-zero slot whose home
    /// `(space, page_no)` (from its FIL header) exists, the home page is
    /// read; if it fails the corruption check it is overwritten with the
    /// copy. A slot whose copy is itself corrupt is used only to report a
    /// fatal error when its home page is corrupt too (1.0.6 aborts there).
    /// Returns the number of pages restored.
    ///
    /// ref: trx/trx0sys.c `trx_sys_doublewrite_init_or_restore_pages`.
    pub async fn restore(
        &self,
        fil: &Fil,
        use_checksums: bool,
    ) -> Result<usize, DbErr> {
        let mut restored = 0;
        let mut spaces = BTreeSet::new();
        for i in 0..2 * DBLWR_BLOCK_SIZE {
            let slot = self.slot_page_no(i);
            let copy = match fil.read(SYS_SPACE, slot, 0, UNIV_PAGE_SIZE).await
            {
                Ok(c) => c,
                Err(e) => {
                    warn!(slot, "doublewrite slot unreadable: {e}");
                    continue;
                }
            };
            if copy.iter().all(|&b| b == 0) {
                continue;
            }
            let home = PageId {
                space_id: mach_read_from_4(
                    &copy[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..],
                ),
                page_no: mach_read_from_4(&copy[FIL_PAGE_OFFSET..]),
            };
            if fil.space_get_by_id(home.space_id).is_none()
                || self.contains(home)
            {
                // Dropped space (1.0.6 ignores these), or a stale image
                // naming the area itself.
                continue;
            }
            let Ok(cur) =
                fil.read(home.space_id, home.page_no, 0, UNIV_PAGE_SIZE).await
            else {
                warn!(%home, "doublewrite copy of a page beyond its space; ignored");
                continue;
            };
            let cur: &[u8; UNIV_PAGE_SIZE] =
                cur.as_slice().try_into().expect("page");
            if buf_page_check(cur, use_checksums).is_ok() {
                continue;
            }
            let copy_page: &[u8; UNIV_PAGE_SIZE] =
                copy.as_slice().try_into().expect("page");
            if let Err(c) = buf_page_check(copy_page, use_checksums) {
                tracing::error!(
                    %home,
                    "page is corrupt and its doublewrite copy is corrupt too: {c}"
                );
                return Err(DbErr::Corruption);
            }
            info!(%home, "restoring page from the doublewrite buffer");
            fil.write(home.space_id, home.page_no, 0, &copy).await?;
            spaces.insert(home.space_id);
            restored += 1;
        }
        for s in spaces {
            fil.flush(s).await?;
        }
        Ok(restored)
    }
}
