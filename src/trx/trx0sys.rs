//! The transaction system header page (`trx/trx0sys.c`,
//! `include/trx0sys.h`): page 5 of the system tablespace, holding the
//! stored max trx id, the rollback segment slots, the doublewrite buffer
//! header and the file format tag (ON_DISK.md section 7).
//!
//! INTERIM(P4): the setters and the creation functions write raw,
//! unlogged bytes through [`FspIo`] (resolved Q14).

use crate::{
    fil::fil0types::{FIL_PAGE_DATA, FIL_PAGE_TYPE, FILL_NULL, FilPageType},
    fsp::{
        fsp0fsp::{
            FsegHeader, FsegHeaderRef, fseg_alloc_free_page, fseg_create,
        },
        fsp0io::FspIo,
        fsp0types::{
            Direction, FSEG_HEADER_SIZE, FSP_EXTENT_SIZE, FSP_TRX_SYS_PAGE_NO,
            SYS_TABLESPACE,
        },
    },
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::page0types::be,
    trx::trx0rseg::trx_rseg_header_create,
};

/// The tablespace where the transaction system is stored.
pub const TRX_SYS_SPACE: usize = SYS_TABLESPACE;
/// `TRX_SYS_PAGE_NO`.
pub const TRX_SYS_PAGE_NO: PageNo = FSP_TRX_SYS_PAGE_NO;

/// `TRX_SYS`: the header starts after the FIL header.
pub const TRX_SYS: usize = FIL_PAGE_DATA;
/// `TRX_SYS_TRX_ID_STORE`: the max trx id, rewritten every
/// `TRX_SYS_TRX_ID_WRITE_MARGIN` ids.
pub const TRX_SYS_TRX_ID_STORE: usize = 0;
/// `TRX_SYS_FSEG_HEADER`: the segment the page belongs to.
pub const TRX_SYS_FSEG_HEADER: usize = 8;
/// `TRX_SYS_RSEGS`: the rollback segment slots.
pub const TRX_SYS_RSEGS: usize = 8 + FSEG_HEADER_SIZE;
/// `TRX_SYS_N_RSEGS`.
pub const TRX_SYS_N_RSEGS: usize = 256;
/// `TRX_SYS_RSEG_SPACE`: offset of the space id in a slot.
pub const TRX_SYS_RSEG_SPACE: usize = 0;
/// `TRX_SYS_RSEG_PAGE_NO`: offset of the page number in a slot.
pub const TRX_SYS_RSEG_PAGE_NO: usize = 4;
/// `TRX_SYS_RSEG_SLOT_SIZE`.
pub const TRX_SYS_RSEG_SLOT_SIZE: usize = 8;
/// `TRX_SYS_SYSTEM_RSEG_ID`.
pub const TRX_SYS_SYSTEM_RSEG_ID: usize = 0;
/// `TRX_SYS_TRX_ID_WRITE_MARGIN`.
pub const TRX_SYS_TRX_ID_WRITE_MARGIN: u64 = 256;

/// `TRX_SYS_DOUBLEWRITE`: the doublewrite header (absolute offset).
pub const TRX_SYS_DOUBLEWRITE: usize = UNIV_PAGE_SIZE - 200;
/// `TRX_SYS_DOUBLEWRITE_FSEG`.
pub const TRX_SYS_DOUBLEWRITE_FSEG: usize = 0;
/// `TRX_SYS_DOUBLEWRITE_MAGIC`.
pub const TRX_SYS_DOUBLEWRITE_MAGIC: usize = FSEG_HEADER_SIZE;
/// `TRX_SYS_DOUBLEWRITE_BLOCK1`.
pub const TRX_SYS_DOUBLEWRITE_BLOCK1: usize = 4 + FSEG_HEADER_SIZE;
/// `TRX_SYS_DOUBLEWRITE_BLOCK2`.
pub const TRX_SYS_DOUBLEWRITE_BLOCK2: usize = 8 + FSEG_HEADER_SIZE;
/// `TRX_SYS_DOUBLEWRITE_REPEAT`: MAGIC, BLOCK1, BLOCK2 are repeated here.
pub const TRX_SYS_DOUBLEWRITE_REPEAT: usize = 12;
/// `TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED`.
pub const TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED: usize = 24 + FSEG_HEADER_SIZE;
/// Size of the doublewrite header fields.
pub const TRX_SYS_DOUBLEWRITE_HEADER_SIZE: usize = 28 + FSEG_HEADER_SIZE;
/// `TRX_SYS_DOUBLEWRITE_MAGIC_N`.
pub const TRX_SYS_DOUBLEWRITE_MAGIC_N: u32 = 536853855;
/// `TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N`.
pub const TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N: u32 = 1783657386;
/// `TRX_SYS_DOUBLEWRITE_BLOCK_SIZE`: pages per doublewrite block.
pub const TRX_SYS_DOUBLEWRITE_BLOCK_SIZE: u32 = FSP_EXTENT_SIZE as u32;

/// `TRX_SYS_FILE_FORMAT_TAG` (absolute offset).
pub const TRX_SYS_FILE_FORMAT_TAG: usize = UNIV_PAGE_SIZE - 16;
/// `TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_LOW`.
pub const TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_LOW: u32 = 3645922177;
/// `TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_HIGH`.
pub const TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_HIGH: u32 = 2745987765;

/// A rollback segment slot of the trx sys header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RsegSlot {
    pub space: SpaceId,
    pub page_no: PageNo,
}

impl RsegSlot {
    /// An unused slot: `{ULINT_UNDEFINED, FIL_NULL}` (both `0xFFFFFFFF`).
    pub const UNUSED: RsegSlot =
        RsegSlot { space: 0xFFFF_FFFF, page_no: FILL_NULL };
}

/// The trx sys header page (page 5).
pub struct TrxSysHeader<B> {
    page: B,
}

impl<B: AsRef<[u8]>> TrxSysHeader<B> {
    /// Wraps a whole page.
    pub fn new_checked(page: B) -> Result<Self, DbErr> {
        if page.as_ref().len() != UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(TrxSysHeader { page })
    }

    /// `TRX_SYS_TRX_ID_STORE`.
    pub fn trx_id_store(&self) -> u64 {
        be::u64_at(self.page.as_ref(), TRX_SYS + TRX_SYS_TRX_ID_STORE)
            .expect("sized")
    }

    /// `TRX_SYS_FSEG_HEADER`.
    pub fn fseg_header(&self) -> FsegHeader<&[u8]> {
        let s = TRX_SYS + TRX_SYS_FSEG_HEADER;
        FsegHeader::new_checked(&self.page.as_ref()[s..s + FSEG_HEADER_SIZE])
            .expect("sized")
    }

    /// Rollback segment slot `i` (0..256).
    pub fn rseg(&self, i: usize) -> RsegSlot {
        assert!(i < TRX_SYS_N_RSEGS);
        let o = TRX_SYS + TRX_SYS_RSEGS + i * TRX_SYS_RSEG_SLOT_SIZE;
        let p = self.page.as_ref();
        RsegSlot {
            space: be::u32_at(p, o + TRX_SYS_RSEG_SPACE).expect("sized"),
            page_no: be::u32_at(p, o + TRX_SYS_RSEG_PAGE_NO).expect("sized"),
        }
    }

    /// `trx_sysf_rseg_find_free`: the first slot whose page is `FIL_NULL`.
    pub fn rseg_find_free(&self) -> Option<usize> {
        (0..TRX_SYS_N_RSEGS).find(|&i| self.rseg(i).page_no == FILL_NULL)
    }

    /// The doublewrite buffer header.
    pub fn doublewrite(&self) -> DoublewriteHeader<&[u8]> {
        DoublewriteHeader::new_checked(
            &self.page.as_ref()[TRX_SYS_DOUBLEWRITE
                ..TRX_SYS_DOUBLEWRITE + TRX_SYS_DOUBLEWRITE_HEADER_SIZE],
        )
        .expect("sized")
    }

    /// `TRX_SYS_FILE_FORMAT_TAG` (0 until a file format is stamped).
    pub fn file_format_tag(&self) -> u64 {
        be::u64_at(self.page.as_ref(), TRX_SYS_FILE_FORMAT_TAG).expect("sized")
    }

    /// The file format id of the tag, or `None` if the tag is not set.
    pub fn file_format_id(&self) -> Option<u32> {
        let tag = self.file_format_tag();
        let (high, low) = ((tag >> 32) as u32, tag as u32);
        (high == TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_HIGH)
            .then(|| low.wrapping_sub(TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_LOW))
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> TrxSysHeader<B> {
    // INTERIM(P4): raw, unlogged setters.

    pub(crate) fn set_trx_id_store(&mut self, id: u64) {
        be::set_u64(self.page.as_mut(), TRX_SYS + TRX_SYS_TRX_ID_STORE, id)
            .expect("sized")
    }

    pub(crate) fn set_rseg(&mut self, i: usize, slot: RsegSlot) {
        assert!(i < TRX_SYS_N_RSEGS);
        let o = TRX_SYS + TRX_SYS_RSEGS + i * TRX_SYS_RSEG_SLOT_SIZE;
        let p = self.page.as_mut();
        be::set_u32(p, o + TRX_SYS_RSEG_SPACE, slot.space).expect("sized");
        be::set_u32(p, o + TRX_SYS_RSEG_PAGE_NO, slot.page_no).expect("sized");
    }

    pub(crate) fn doublewrite_mut(&mut self) -> DoublewriteHeader<&mut [u8]> {
        DoublewriteHeader::new_checked(
            &mut self.page.as_mut()[TRX_SYS_DOUBLEWRITE
                ..TRX_SYS_DOUBLEWRITE + TRX_SYS_DOUBLEWRITE_HEADER_SIZE],
        )
        .expect("sized")
    }

    /// `trx_sys_file_format_max_write`: stamps file format `format_id`.
    pub(crate) fn set_file_format(&mut self, format_id: u32) {
        let tag = u64::from(TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_HIGH) << 32
            | u64::from(format_id + TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_LOW);
        be::set_u64(self.page.as_mut(), TRX_SYS_FILE_FORMAT_TAG, tag)
            .expect("sized")
    }
}

/// The doublewrite buffer header (`TRX_SYS_DOUBLEWRITE`, 38 bytes).
pub struct DoublewriteHeader<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> DoublewriteHeader<B> {
    /// Wraps a slice that starts at the header.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < TRX_SYS_DOUBLEWRITE_HEADER_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(DoublewriteHeader { buf })
    }

    fn u32(&self, off: usize) -> u32 {
        be::u32_at(self.buf.as_ref(), off).expect("sized")
    }

    /// The doublewrite segment header.
    pub fn fseg_header(&self) -> FsegHeader<&[u8]> {
        FsegHeader::new_checked(&self.buf.as_ref()[..FSEG_HEADER_SIZE])
            .expect("sized")
    }

    /// `TRX_SYS_DOUBLEWRITE_MAGIC` (0 until the buffer is created).
    pub fn magic(&self) -> u32 {
        self.u32(TRX_SYS_DOUBLEWRITE_MAGIC)
    }

    /// `TRX_SYS_DOUBLEWRITE_BLOCK1`: first page of block 1 (64).
    pub fn block1(&self) -> PageNo {
        self.u32(TRX_SYS_DOUBLEWRITE_BLOCK1)
    }

    /// `TRX_SYS_DOUBLEWRITE_BLOCK2`: first page of block 2 (128).
    pub fn block2(&self) -> PageNo {
        self.u32(TRX_SYS_DOUBLEWRITE_BLOCK2)
    }

    /// The repeated `(magic, block1, block2)`.
    pub fn repeat(&self) -> (u32, PageNo, PageNo) {
        let r = TRX_SYS_DOUBLEWRITE_REPEAT;
        (
            self.u32(r + TRX_SYS_DOUBLEWRITE_MAGIC),
            self.u32(r + TRX_SYS_DOUBLEWRITE_BLOCK1),
            self.u32(r + TRX_SYS_DOUBLEWRITE_BLOCK2),
        )
    }

    /// `TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED`.
    pub fn space_id_stored(&self) -> u32 {
        self.u32(TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED)
    }

    /// True if the buffer exists (`magic == TRX_SYS_DOUBLEWRITE_MAGIC_N`).
    pub fn is_created(&self) -> bool {
        self.magic() == TRX_SYS_DOUBLEWRITE_MAGIC_N
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> DoublewriteHeader<B> {
    // INTERIM(P4): raw, unlogged setters.

    pub(crate) fn set_u32(&mut self, off: usize, v: u32) {
        be::set_u32(self.buf.as_mut(), off, v).expect("sized")
    }
}

fn trx_sys_header<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<TrxSysHeader<&mut [u8]>, DbErr> {
    TrxSysHeader::new_checked(
        io.page_mut(TRX_SYS_SPACE as SpaceId, TRX_SYS_PAGE_NO)?,
    )
}

/// `trx_sysf_create`: creates the trx sys header page (5) in a new
/// segment, with trx id 1, all rollback segment slots unused and the
/// doublewrite magic 0, then the first rollback segment (page 6, slot 0).
pub fn trx_sysf_create<IO: FspIo + ?Sized>(io: &mut IO) -> Result<(), DbErr> {
    let space = TRX_SYS_SPACE as SpaceId;
    let page = fseg_create(io, space, 0, TRX_SYS + TRX_SYS_FSEG_HEADER)?
        .ok_or(DbErr::OutOfFileSpace)?;
    if page != TRX_SYS_PAGE_NO {
        return Err(DbErr::Corruption);
    }
    {
        let p = io.page_mut(space, page)?;
        be::set_u16(p, FIL_PAGE_TYPE, FilPageType::TrxSys as u16)?;
        let mut h = TrxSysHeader::new_checked(p)?;
        h.doublewrite_mut().set_u32(TRX_SYS_DOUBLEWRITE_MAGIC, 0);
        h.set_trx_id_store(1);
        for i in 0..TRX_SYS_N_RSEGS {
            h.set_rseg(i, RsegSlot::UNUSED);
        }
    }
    // ULINT_MAX is (ulint)-2, stored truncated to 32 bits.
    let (slot, page_no) = trx_rseg_header_create(io, space, 0xFFFF_FFFE)?
        .ok_or(DbErr::OutOfFileSpace)?;
    if slot != TRX_SYS_SYSTEM_RSEG_ID || page_no == FILL_NULL {
        return Err(DbErr::Corruption);
    }
    Ok(())
}

/// Sets rollback segment slot `slot` of the trx sys header
/// (`trx_sysf_rseg_set_space` / `_page_no`).
pub fn trx_sysf_rseg_set<IO: FspIo + ?Sized>(
    io: &mut IO,
    slot: usize,
    value: RsegSlot,
) -> Result<(), DbErr> {
    trx_sys_header(io)?.set_rseg(slot, value);
    Ok(())
}

/// `trx_sysf_rseg_find_free`.
pub fn trx_sysf_rseg_find_free<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<Option<usize>, DbErr> {
    Ok(trx_sys_header(io)?.rseg_find_free())
}

/// `trx_sys_create_doublewrite_buf` for a new database: a segment whose
/// header is on the trx sys page, 32 fragment pages and two 64-page
/// blocks at pages 64..=127 and 128..=191, then the magic numbers. Does
/// nothing if the buffer already exists.
pub fn trx_sys_create_doublewrite_buf<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<(), DbErr> {
    let space = TRX_SYS_SPACE as SpaceId;
    if trx_sys_header(io)?.doublewrite().is_created() {
        return Ok(());
    }
    let hdr = FsegHeaderRef {
        page_no: TRX_SYS_PAGE_NO,
        off: TRX_SYS_DOUBLEWRITE + TRX_SYS_DOUBLEWRITE_FSEG,
    };
    fseg_create(io, space, hdr.page_no, hdr.off)?
        .ok_or(DbErr::OutOfFileSpace)?;

    let frag = FSP_EXTENT_SIZE as u32 / 2;
    let block = TRX_SYS_DOUBLEWRITE_BLOCK_SIZE;
    let mut prev_page_no: PageNo = 0;
    for i in 0..2 * block + frag {
        let page_no = fseg_alloc_free_page(
            io,
            space,
            hdr,
            prev_page_no + 1,
            Direction::FspUp,
        )?;
        if page_no == FILL_NULL {
            return Err(DbErr::OutOfFileSpace);
        }
        let mut h = trx_sys_header(io)?;
        let mut dw = h.doublewrite_mut();
        if i == frag {
            if page_no != FSP_EXTENT_SIZE as u32 {
                return Err(DbErr::Corruption);
            }
            dw.set_u32(TRX_SYS_DOUBLEWRITE_BLOCK1, page_no);
            dw.set_u32(
                TRX_SYS_DOUBLEWRITE_REPEAT + TRX_SYS_DOUBLEWRITE_BLOCK1,
                page_no,
            );
        } else if i == frag + block {
            if page_no != 2 * FSP_EXTENT_SIZE as u32 {
                return Err(DbErr::Corruption);
            }
            dw.set_u32(TRX_SYS_DOUBLEWRITE_BLOCK2, page_no);
            dw.set_u32(
                TRX_SYS_DOUBLEWRITE_REPEAT + TRX_SYS_DOUBLEWRITE_BLOCK2,
                page_no,
            );
        } else if i > frag && page_no != prev_page_no + 1 {
            return Err(DbErr::Corruption);
        }
        prev_page_no = page_no;
    }
    let mut h = trx_sys_header(io)?;
    let mut dw = h.doublewrite_mut();
    dw.set_u32(TRX_SYS_DOUBLEWRITE_MAGIC, TRX_SYS_DOUBLEWRITE_MAGIC_N);
    dw.set_u32(
        TRX_SYS_DOUBLEWRITE_MAGIC + TRX_SYS_DOUBLEWRITE_REPEAT,
        TRX_SYS_DOUBLEWRITE_MAGIC_N,
    );
    dw.set_u32(
        TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED,
        TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N,
    );
    Ok(())
}

/// `trx_sys_file_format_max_write`: stamps the file format tag.
pub fn trx_sys_file_format_max_write<IO: FspIo + ?Sized>(
    io: &mut IO,
    format_id: u32,
) -> Result<(), DbErr> {
    trx_sys_header(io)?.set_file_format(format_id);
    Ok(())
}
