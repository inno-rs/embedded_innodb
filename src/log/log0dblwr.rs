//! The doublewrite buffer as recovery uses it: restoring half-written
//! pages before the log is applied, and writing recovered pages through
//! the doublewrite area.
//!
//! CONSOLIDATE(trx, buf): the doublewrite header layout belongs to
//! `trx0sys` and the batch write to the buffer pool flusher. This module
//! holds the parts recovery needs until those land; both follow 1.0.6.

use tracing::{error, info};

use crate::{
    buf::buf0checksum::buf_page_is_corrupted,
    fil::fil0types::{FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_OFFSET},
    fsp::fsp0types::{FSEG_HEADER_SIZE, FSP_EXTENT_SIZE},
    innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE},
    log::log0store::PageStore,
    mach::mach0data::{mach_read_from_4, mach_write_to_4},
};

/// `TRX_SYS_SPACE`.
pub const TRX_SYS_SPACE: u32 = 0;
/// `TRX_SYS_PAGE_NO`.
pub const TRX_SYS_PAGE_NO: u32 = 5;
/// `TRX_SYS_DOUBLEWRITE`: offset of the doublewrite header on the trx
/// sys page.
pub const TRX_SYS_DOUBLEWRITE: usize = UNIV_PAGE_SIZE - 200;
/// `TRX_SYS_DOUBLEWRITE_MAGIC`.
pub const TRX_SYS_DOUBLEWRITE_MAGIC: usize = FSEG_HEADER_SIZE;
/// `TRX_SYS_DOUBLEWRITE_BLOCK1`.
pub const TRX_SYS_DOUBLEWRITE_BLOCK1: usize = 4 + FSEG_HEADER_SIZE;
/// `TRX_SYS_DOUBLEWRITE_BLOCK2`.
pub const TRX_SYS_DOUBLEWRITE_BLOCK2: usize = 8 + FSEG_HEADER_SIZE;
/// `TRX_SYS_DOUBLEWRITE_REPEAT`.
pub const TRX_SYS_DOUBLEWRITE_REPEAT: usize = 12;
/// `TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED`.
pub const TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED: usize = 24 + FSEG_HEADER_SIZE;
/// `TRX_SYS_DOUBLEWRITE_MAGIC_N`.
pub const TRX_SYS_DOUBLEWRITE_MAGIC_N: u32 = 536_853_855;
/// `TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N`.
pub const TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N: u32 = 1_783_657_386;
/// `TRX_SYS_DOUBLEWRITE_BLOCK_SIZE`: pages per doublewrite block.
pub const TRX_SYS_DOUBLEWRITE_BLOCK_SIZE: u32 = FSP_EXTENT_SIZE as u32;

/// The two blocks of the doublewrite buffer (`trx_doublewrite_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Doublewrite {
    /// First page of block 1.
    pub block1: u32,
    /// First page of block 2.
    pub block2: u32,
}

impl Doublewrite {
    /// The `i`th page of the doublewrite area (`0 .. 2 * BLOCK_SIZE`).
    pub fn page_no(&self, i: u32) -> u32 {
        if i < TRX_SYS_DOUBLEWRITE_BLOCK_SIZE {
            self.block1 + i
        } else {
            self.block2 + i - TRX_SYS_DOUBLEWRITE_BLOCK_SIZE
        }
    }

    /// Whether `page_no` of the system tablespace is a doublewrite page.
    pub fn contains(&self, space: u32, page_no: u32) -> bool {
        space == TRX_SYS_SPACE
            && ((self.block1..self.block1 + TRX_SYS_DOUBLEWRITE_BLOCK_SIZE)
                .contains(&page_no)
                || (self.block2..self.block2 + TRX_SYS_DOUBLEWRITE_BLOCK_SIZE)
                    .contains(&page_no))
    }

    /// Write `pages` (at most `2 * BLOCK_SIZE` of them) to the doublewrite
    /// area, flush, then write them to their homes and flush again.
    ///
    /// ref: buf/buf0flu.c `buf_flush_buffered_writes`.
    pub async fn write_pages<S: PageStore>(
        &self,
        store: &S,
        pages: &[(u32, u32, &[u8; UNIV_PAGE_SIZE])],
    ) -> Result<(), DbErr> {
        assert!(pages.len() <= 2 * TRX_SYS_DOUBLEWRITE_BLOCK_SIZE as usize);
        for (i, (_, _, page)) in pages.iter().enumerate() {
            store
                .write_page(TRX_SYS_SPACE, self.page_no(i as u32), page)
                .await?;
        }
        store.flush().await?;
        for (space, page_no, page) in pages {
            store.write_page(*space, *page_no, page).await?;
        }
        store.flush().await
    }
}

/// Read the doublewrite header from the trx sys page and, if
/// `restore_corrupt_pages`, restore every page whose copy in the
/// doublewrite area is intact while the page itself is corrupt (a write
/// torn by the crash). `None` if the database has no doublewrite buffer.
///
/// A page that is corrupt both in its home and in the doublewrite buffer
/// is fatal in 1.0.6 (`exit(1)`); here it is [`DbErr::Corruption`].
///
/// ref: trx/trx0sys.c `trx_sys_doublewrite_init_or_restore_pages`.
pub async fn trx_sys_doublewrite_init_or_restore_pages<S: PageStore>(
    store: &S,
    restore_corrupt_pages: bool,
    use_checksums: bool,
) -> Result<Option<Doublewrite>, DbErr> {
    if !store.space_exists(TRX_SYS_SPACE) {
        return Ok(None);
    }
    let sys = store.read_page(TRX_SYS_SPACE, TRX_SYS_PAGE_NO).await?;
    let hdr = &sys[TRX_SYS_DOUBLEWRITE..];
    if mach_read_from_4(&hdr[TRX_SYS_DOUBLEWRITE_MAGIC..])
        != TRX_SYS_DOUBLEWRITE_MAGIC_N
    {
        return Ok(None);
    }
    let dblwr = Doublewrite {
        block1: mach_read_from_4(&hdr[TRX_SYS_DOUBLEWRITE_BLOCK1..]),
        block2: mach_read_from_4(&hdr[TRX_SYS_DOUBLEWRITE_BLOCK2..]),
    };
    let must_reset_space_ids =
        mach_read_from_4(&hdr[TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED..])
            != TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N;
    if must_reset_space_ids {
        info!("resetting space id's in the doublewrite buffer");
    }

    for i in 0..2 * TRX_SYS_DOUBLEWRITE_BLOCK_SIZE {
        let source_page_no = dblwr.page_no(i);
        let mut page = store.read_page(TRX_SYS_SPACE, source_page_no).await?;
        let page_no = mach_read_from_4(&page[FIL_PAGE_OFFSET..]);
        let space_id = if must_reset_space_ids {
            mach_write_to_4(&mut page[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..], 0);
            store.write_page(TRX_SYS_SPACE, source_page_no, &page).await?;
            0
        } else {
            mach_read_from_4(&page[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..])
        };

        if !restore_corrupt_pages || !store.space_exists(space_id) {
            // Shut down cleanly, or a page of a dropped tablespace.
            continue;
        }
        if store.space_size(space_id).is_none_or(|size| page_no >= size) {
            info!(
                "doublewrite page {i} is for space {space_id} page {page_no} \
                 beyond the end of the space; ignored"
            );
            continue;
        }
        if dblwr.contains(space_id, page_no) {
            // An unwritten doublewrite page.
            continue;
        }
        let home = store.read_page(space_id, page_no).await?;
        if buf_page_is_corrupted(&home, use_checksums) {
            info!(
                "restoring space {space_id} page {page_no} from the doublewrite buffer"
            );
            if buf_page_is_corrupted(&page, use_checksums) {
                error!(
                    "space {space_id} page {page_no} is corrupt in the data file \
                     and in the doublewrite buffer"
                );
                return Err(DbErr::Corruption);
            }
            store.write_page(space_id, page_no, &page).await?;
        }
    }
    store.flush().await?;
    Ok(Some(dblwr))
}
