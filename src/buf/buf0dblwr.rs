//! Doublewrite buffer.
//!
//! ref: trx/trx0sys.c (`trx_sys_doublewrite_init_or_restore_pages`) and
//! buf/buf0flu.c (`buf_flush_buffered_writes`).
//!
//! Layout (1.0.6): two blocks of `FSP_EXTENT_SIZE` = 64 pages in the system
//! tablespace, `TRX_SYS_DOUBLEWRITE_BLOCK1` = 64 and `..._BLOCK2` = 128, so
//! the area is pages 64..=191 of space 0. A flush batch is first written to
//! that area and fsynced, then each page is written to its home position and
//! the data files are fsynced. If the server crashes during the second step,
//! [`DoubleWrite::restore`] repairs torn home pages from the area at
//! startup.
//!
//! **Not yet done (L4/trx-sys):** creating the area (allocating its
//! segment with `fsp` and writing the header with
//! `TRX_SYS_DOUBLEWRITE_MAGIC` at offset 16184 of the trx-sys page 5). Until
//! then the doublewrite buffer is off by default and must only be enabled
//! for a system tablespace whose pages 64..=191 are reserved for it.

use tracing::{info, warn};

use crate::{
    buf::{buf0checksum::buf_page_check, buf0rea::read_page_verified},
    fil::{
        fil0fil::Fil,
        fil0types::{FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_OFFSET},
    },
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE},
    mach::mach0data::mach_read_from_4,
};

/// Pages per doublewrite block. ref: `TRX_SYS_DOUBLEWRITE_BLOCK_SIZE`.
pub const TRX_SYS_DOUBLEWRITE_BLOCK_SIZE: u32 = 64;
/// First page of block 1. ref: `TRX_SYS_DOUBLEWRITE_BLOCK1` (value set at
/// creation; 64 on a fresh 1.0.6 system tablespace).
pub const TRX_SYS_DOUBLEWRITE_BLOCK1: PageNo = 64;
/// First page of block 2.
pub const TRX_SYS_DOUBLEWRITE_BLOCK2: PageNo = 128;
/// Total pages in the area.
pub const TRX_SYS_DOUBLEWRITE_N_PAGES: usize = 2 * TRX_SYS_DOUBLEWRITE_BLOCK_SIZE as usize;
/// Offset of the doublewrite header in the trx-sys page.
/// ref: include/trx0sys.h `TRX_SYS_DOUBLEWRITE` (`UNIV_PAGE_SIZE - 200`).
pub const TRX_SYS_DOUBLEWRITE: usize = UNIV_PAGE_SIZE - 200;
/// ref: include/trx0sys.h `TRX_SYS_DOUBLEWRITE_MAGIC_N`.
pub const TRX_SYS_DOUBLEWRITE_MAGIC_N: u32 = 536_853_855;
/// The system tablespace.
const SYS_SPACE: SpaceId = 0;

/// Page number in space 0 of doublewrite slot `i` (0..128).
pub fn slot_page_no(i: usize) -> PageNo {
    debug_assert!(i < TRX_SYS_DOUBLEWRITE_N_PAGES);
    if i < TRX_SYS_DOUBLEWRITE_BLOCK_SIZE as usize {
        TRX_SYS_DOUBLEWRITE_BLOCK1 + i as PageNo
    } else {
        TRX_SYS_DOUBLEWRITE_BLOCK2 + (i - TRX_SYS_DOUBLEWRITE_BLOCK_SIZE as usize) as PageNo
    }
}

/// The doublewrite buffer.
#[derive(Debug, Clone, Copy)]
pub struct DoubleWrite {
    enabled: bool,
}

impl DoubleWrite {
    /// A doublewrite buffer; `enabled` is the configuration switch.
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// True if writes go through the doublewrite area.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Write `pages` (already checksummed) to the doublewrite area in
    /// chunks of at most 128 and fsync the system tablespace after each
    /// chunk. The caller then writes the pages to their home positions.
    ///
    /// Callers serialize batches (the pool holds its doublewrite mutex), as
    /// the reference does with `trx_doublewrite->mutex`.
    pub async fn write_to_area(
        &self,
        fil: &Fil,
        pages: &[(PageId, &[u8])],
    ) -> Result<(), DbErr> {
        if !self.enabled {
            return Ok(());
        }
        for chunk in pages.chunks(TRX_SYS_DOUBLEWRITE_N_PAGES) {
            for (i, (_, data)) in chunk.iter().enumerate() {
                fil.write(SYS_SPACE, slot_page_no(i), 0, data).await?;
            }
            fil.flush(SYS_SPACE).await?;
        }
        Ok(())
    }

    /// Repair torn data pages from the doublewrite area. For every slot
    /// that holds a valid page copy (non-zero, passes the checksum, belongs
    /// to an existing space), the home page is read; if it is corrupt it is
    /// overwritten with the copy. Returns the number of pages restored.
    ///
    /// ref: trx/trx0sys.c `trx_sys_doublewrite_init_or_restore_pages`.
    pub async fn restore(&self, fil: &Fil, use_checksums: bool) -> Result<usize, DbErr> {
        if !self.enabled {
            return Ok(0);
        }
        let mut restored = 0;
        for i in 0..TRX_SYS_DOUBLEWRITE_N_PAGES {
            let copy = fil.read(SYS_SPACE, slot_page_no(i), 0, UNIV_PAGE_SIZE).await?;
            if copy.iter().all(|&b| b == 0) {
                continue;
            }
            let frame: &[u8; UNIV_PAGE_SIZE] = copy.as_slice().try_into().expect("page sized");
            if buf_page_check(frame, use_checksums).is_err() {
                warn!("doublewrite slot {i} holds a corrupt copy; ignored");
                continue;
            }
            let home = PageId {
                space_id: mach_read_from_4(&copy[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..]),
                page_no: mach_read_from_4(&copy[FIL_PAGE_OFFSET..]),
            };
            if fil.space_get_by_id(home.space_id).is_none() {
                continue;
            }
            match read_page_verified(fil, home, use_checksums).await {
                Ok(_) => {}
                Err(DbErr::Corruption) => {
                    info!("restoring {home} from the doublewrite buffer");
                    fil.write(home.space_id, home.page_no, 0, &copy).await?;
                    restored += 1;
                }
                Err(e) => return Err(e),
            }
        }
        if restored > 0 {
            fil.flush_file_spaces(crate::fil::fil0types::FilType::FilTablespace).await?;
        }
        Ok(restored)
    }
}
