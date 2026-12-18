//! The rollback segment header page (`trx/trx0rseg.c`,
//! `include/trx0rseg.h`; ON_DISK.md section 7).
//!
//! INTERIM(P4): raw, unlogged writes through [`FspIo`] (resolved Q14).

use crate::{
    fil::fil0types::{FIL_PAGE_DATA, FILL_NULL},
    fsp::{
        fsp0fsp::{FsegHeader, fseg_create},
        fsp0io::FspIo,
        fsp0types::FSEG_HEADER_SIZE,
    },
    fut::fut0lst::{FLST_BASE_NODE_SIZE, FilAddr, FlstBase, flst_init},
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::page0types::be,
    trx::trx0sys::{RsegSlot, trx_sysf_rseg_find_free, trx_sysf_rseg_set},
};

/// `TRX_RSEG`: the header starts after the FIL header.
pub const TRX_RSEG: usize = FIL_PAGE_DATA;
/// `TRX_RSEG_MAX_SIZE`: maximum size of the segment in pages.
pub const TRX_RSEG_MAX_SIZE: usize = 0;
/// `TRX_RSEG_HISTORY_SIZE`: pages in the history list.
pub const TRX_RSEG_HISTORY_SIZE: usize = 4;
/// `TRX_RSEG_HISTORY`: base node of the history list.
pub const TRX_RSEG_HISTORY: usize = 8;
/// `TRX_RSEG_FSEG_HEADER`.
pub const TRX_RSEG_FSEG_HEADER: usize = 8 + FLST_BASE_NODE_SIZE;
/// `TRX_RSEG_UNDO_SLOTS`.
pub const TRX_RSEG_UNDO_SLOTS: usize =
    8 + FLST_BASE_NODE_SIZE + FSEG_HEADER_SIZE;
/// `TRX_RSEG_N_SLOTS` = 1024.
pub const TRX_RSEG_N_SLOTS: usize = UNIV_PAGE_SIZE / 16;
/// `TRX_RSEG_SLOT_SIZE`.
pub const TRX_RSEG_SLOT_SIZE: usize = 4;

/// A rollback segment header page.
pub struct RsegHeader<B> {
    page: B,
}

impl<B: AsRef<[u8]>> RsegHeader<B> {
    /// Wraps a whole page.
    pub fn new_checked(page: B) -> Result<Self, DbErr> {
        if page.as_ref().len() != UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(RsegHeader { page })
    }

    /// `TRX_RSEG_MAX_SIZE`.
    pub fn max_size(&self) -> u32 {
        be::u32_at(self.page.as_ref(), TRX_RSEG + TRX_RSEG_MAX_SIZE)
            .expect("sized")
    }

    /// `TRX_RSEG_HISTORY_SIZE`.
    pub fn history_size(&self) -> u32 {
        be::u32_at(self.page.as_ref(), TRX_RSEG + TRX_RSEG_HISTORY_SIZE)
            .expect("sized")
    }

    /// The history list base node.
    pub fn history(&self) -> FlstBase<&[u8]> {
        FlstBase::new_checked(
            &self.page.as_ref()[TRX_RSEG + TRX_RSEG_HISTORY..],
        )
        .expect("sized")
    }

    /// `TRX_RSEG_FSEG_HEADER`.
    pub fn fseg_header(&self) -> FsegHeader<&[u8]> {
        let s = TRX_RSEG + TRX_RSEG_FSEG_HEADER;
        FsegHeader::new_checked(&self.page.as_ref()[s..s + FSEG_HEADER_SIZE])
            .expect("sized")
    }

    /// `trx_rsegf_get_nth_undo`: undo log segment slot `n`
    /// (`FIL_NULL` if unused).
    pub fn undo_slot(&self, n: usize) -> PageNo {
        assert!(n < TRX_RSEG_N_SLOTS);
        be::u32_at(
            self.page.as_ref(),
            TRX_RSEG + TRX_RSEG_UNDO_SLOTS + n * TRX_RSEG_SLOT_SIZE,
        )
        .expect("sized")
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> RsegHeader<B> {
    // INTERIM(P4): raw, unlogged setters.

    pub(crate) fn set_max_size(&mut self, v: u32) {
        be::set_u32(self.page.as_mut(), TRX_RSEG + TRX_RSEG_MAX_SIZE, v)
            .expect("sized")
    }

    pub(crate) fn set_history_size(&mut self, v: u32) {
        be::set_u32(self.page.as_mut(), TRX_RSEG + TRX_RSEG_HISTORY_SIZE, v)
            .expect("sized")
    }

    /// `trx_rsegf_set_nth_undo`.
    pub(crate) fn set_undo_slot(&mut self, n: usize, page_no: PageNo) {
        assert!(n < TRX_RSEG_N_SLOTS);
        be::set_u32(
            self.page.as_mut(),
            TRX_RSEG + TRX_RSEG_UNDO_SLOTS + n * TRX_RSEG_SLOT_SIZE,
            page_no,
        )
        .expect("sized")
    }
}

/// `trx_rseg_header_create`: creates a rollback segment header page in a
/// new segment of `space` and registers it in the first free slot of the
/// trx sys header. Returns `(slot, page)`, or `None` if there is no free
/// slot or no space.
pub fn trx_rseg_header_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    max_size: u32,
) -> Result<Option<(usize, PageNo)>, DbErr> {
    let Some(slot) = trx_sysf_rseg_find_free(io)? else {
        return Ok(None);
    };
    let Some(page_no) =
        fseg_create(io, space, 0, TRX_RSEG + TRX_RSEG_FSEG_HEADER)?
    else {
        return Ok(None);
    };
    {
        let mut h = RsegHeader::new_checked(io.page_mut(space, page_no)?)?;
        h.set_max_size(max_size);
        h.set_history_size(0);
    }
    flst_init(io, space, FilAddr::new(page_no, TRX_RSEG + TRX_RSEG_HISTORY))?;
    {
        let mut h = RsegHeader::new_checked(io.page_mut(space, page_no)?)?;
        for n in 0..TRX_RSEG_N_SLOTS {
            h.set_undo_slot(n, FILL_NULL);
        }
    }
    trx_sysf_rseg_set(io, slot, RsegSlot { space, page_no })?;
    Ok(Some((slot, page_no)))
}
