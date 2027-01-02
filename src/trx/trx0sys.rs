//! The transaction system header page (`trx/trx0sys.c`,
//! `include/trx0sys.h`): page 5 of the system tablespace, holding the
//! stored max trx id, the rollback segment slots, the doublewrite buffer
//! header and the file format tag (ON_DISK.md section 7).
//!
//! The setters write with `MLOG_2BYTES` / `MLOG_4BYTES` / `MLOG_8BYTES`, as
//! in 1.0.6.

use std::mem::{offset_of, size_of};

use tracing::warn;
use zerocopy::{
    FromBytes, Immutable, KnownLayout, Unaligned,
    big_endian::{U32, U64},
};

use crate::{
    api::RecoveryLevel,
    fil::fil0types::{FIL_PAGE_DATA, FILL_NULL, FilHeader, FilPageType},
    fsp::{
        fsp0ahead::ahead,
        fsp0fsp::{
            FsegHeader, FsegHeaderRef, fseg_alloc_free_page, fseg_create,
        },
        fsp0io::FspIo,
        fsp0types::{
            Direction, FSEG_HEADER_SIZE, FSP_EXTENT_SIZE, FSP_TRX_SYS_PAGE_NO,
            SYS_TABLESPACE, SegHeader,
        },
    },
    innodb::innodb0types::{
        DbErr, Lsn, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE,
    },
    mtr::mtr0env::{EnvMtr, PageEnv},
    mtr::mtr0mtr::MtrPage,
    mtr::mtr0stop::Stop,
    page::page0types::{PageWrite, Sub, set},
    trx::trx0rseg::{RsegHint, TrxRseg, trx_rseg_header_create},
    ut::{
        ut0latch::{Level, StepMutex, may_wait_for},
        ut0sync::{
            AsyncMutex, AtomicU64, Handle, MutexGuard, Ordering, SpinMutex,
        },
    },
};

#[cfg(all(test, innodb_shuttle))]
use shuttle::rand::{Rng, thread_rng};

#[cfg(all(test, innodb_shuttle))]
use crate::{
    row::row0shuttle_tests::MIN_TOO_HIGH, tests::test0shuttle::bug_is_planted,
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
/// The most rollback segments that can be used: a roll pointer has 7 bits
/// for the id.
pub const TRX_SYS_MAX_RSEGS: usize = 128;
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

/// A rollback segment slot as it is stored in the trx sys header;
/// [`RsegSlot`] is its value.
///
/// Like [`FilHeader`], the header structs of this module must not derive
/// `IntoBytes`.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct StoredRsegSlot {
    /// `TRX_SYS_RSEG_SPACE`.
    pub space: U32,
    /// `TRX_SYS_RSEG_PAGE_NO`.
    pub page_no: U32,
}

/// The trx sys header (`trx_sysf_t`).
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct TrxSysFields {
    /// `TRX_SYS_TRX_ID_STORE`.
    pub trx_id_store: U64,
    /// `TRX_SYS_FSEG_HEADER`.
    pub fseg_header: SegHeader,
    /// `TRX_SYS_RSEGS`.
    pub rsegs: [StoredRsegSlot; TRX_SYS_N_RSEGS],
}

/// The magic number and the block addresses of the doublewrite header.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct DoublewriteBlocks {
    /// `TRX_SYS_DOUBLEWRITE_MAGIC`.
    pub magic: U32,
    /// `TRX_SYS_DOUBLEWRITE_BLOCK1`.
    pub block1: U32,
    /// `TRX_SYS_DOUBLEWRITE_BLOCK2`.
    pub block2: U32,
}

/// The doublewrite buffer header.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct DoublewriteFields {
    /// `TRX_SYS_DOUBLEWRITE_FSEG`.
    pub fseg_header: SegHeader,
    /// The magic number and the blocks.
    pub blocks: DoublewriteBlocks,
    /// `TRX_SYS_DOUBLEWRITE_REPEAT`: the same values again.
    pub repeat: DoublewriteBlocks,
    /// `TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED`.
    pub space_id_stored: U32,
}

/// The trx sys header page from its start.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct TrxSysPage {
    /// The FIL header.
    pub fil: FilHeader,
    /// `TRX_SYS`.
    pub sys: TrxSysFields,
    /// Unused.
    pub unused_1:
        [u8; TRX_SYS_DOUBLEWRITE - TRX_SYS - size_of::<TrxSysFields>()],
    /// `TRX_SYS_DOUBLEWRITE`.
    pub doublewrite: DoublewriteFields,
    /// Unused.
    pub unused_2: [u8; TRX_SYS_FILE_FORMAT_TAG
        - TRX_SYS_DOUBLEWRITE
        - TRX_SYS_DOUBLEWRITE_HEADER_SIZE],
    /// `TRX_SYS_FILE_FORMAT_TAG`.
    pub file_format_tag: U64,
}

const _: () = {
    assert!(offset_of!(StoredRsegSlot, space) == TRX_SYS_RSEG_SPACE);
    assert!(offset_of!(StoredRsegSlot, page_no) == TRX_SYS_RSEG_PAGE_NO);
    assert!(size_of::<StoredRsegSlot>() == TRX_SYS_RSEG_SLOT_SIZE);
    assert!(offset_of!(TrxSysFields, trx_id_store) == TRX_SYS_TRX_ID_STORE);
    assert!(offset_of!(TrxSysFields, fseg_header) == TRX_SYS_FSEG_HEADER);
    assert!(offset_of!(TrxSysFields, rsegs) == TRX_SYS_RSEGS);
    assert!(
        offset_of!(DoublewriteFields, fseg_header) == TRX_SYS_DOUBLEWRITE_FSEG
    );
    assert!(
        offset_of!(DoublewriteFields, blocks.magic)
            == TRX_SYS_DOUBLEWRITE_MAGIC
    );
    assert!(
        offset_of!(DoublewriteFields, blocks.block1)
            == TRX_SYS_DOUBLEWRITE_BLOCK1
    );
    assert!(
        offset_of!(DoublewriteFields, blocks.block2)
            == TRX_SYS_DOUBLEWRITE_BLOCK2
    );
    assert!(
        offset_of!(DoublewriteFields, repeat.magic)
            == TRX_SYS_DOUBLEWRITE_REPEAT + TRX_SYS_DOUBLEWRITE_MAGIC
    );
    assert!(
        offset_of!(DoublewriteFields, space_id_stored)
            == TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED
    );
    assert!(size_of::<DoublewriteFields>() == TRX_SYS_DOUBLEWRITE_HEADER_SIZE);
    assert!(offset_of!(TrxSysPage, sys) == TRX_SYS);
    assert!(offset_of!(TrxSysPage, doublewrite) == TRX_SYS_DOUBLEWRITE);
    assert!(
        offset_of!(TrxSysPage, file_format_tag) == TRX_SYS_FILE_FORMAT_TAG
    );
};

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

    fn sys_page(&self) -> &TrxSysPage {
        TrxSysPage::ref_from_prefix(self.page.as_ref()).expect("sized").0
    }

    /// `TRX_SYS_TRX_ID_STORE`.
    pub fn trx_id_store(&self) -> u64 {
        self.sys_page().sys.trx_id_store.get()
    }

    /// `TRX_SYS_FSEG_HEADER`.
    pub fn fseg_header(&self) -> FsegHeader<&[u8]> {
        let s = TRX_SYS + TRX_SYS_FSEG_HEADER;
        FsegHeader::new_checked(&self.page.as_ref()[s..s + FSEG_HEADER_SIZE])
            .expect("sized")
    }

    /// Rollback segment slot `i` (0..256).
    pub fn rseg(&self, i: usize) -> RsegSlot {
        let slot = &self.sys_page().sys.rsegs[i];
        RsegSlot { space: slot.space.get(), page_no: slot.page_no.get() }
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
        self.sys_page().file_format_tag.get()
    }

    /// The file format id of the tag, or `None` if the tag is not set.
    pub fn file_format_id(&self) -> Option<u32> {
        let tag = self.file_format_tag();
        let (high, low) = ((tag >> 32) as u32, tag as u32);
        (high == TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_HIGH)
            .then(|| low.wrapping_sub(TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_LOW))
    }
}

impl<W: PageWrite> TrxSysHeader<W> {
    // Logged setters.

    /// `mlog_write_dulint(TRX_SYS_TRX_ID_STORE)`.
    pub(crate) fn set_trx_id_store(&mut self, id: u64) {
        set!(self.page, TrxSysPage, sys.trx_id_store, id)
    }

    /// `trx_sysf_rseg_set_space` + `trx_sysf_rseg_set_page_no`.
    pub(crate) fn set_rseg(&mut self, i: usize, slot: RsegSlot) {
        assert!(i < TRX_SYS_N_RSEGS);
        let o = TRX_SYS + TRX_SYS_RSEGS + i * TRX_SYS_RSEG_SLOT_SIZE;
        let mut s = self.page.sub(o, TRX_SYS_RSEG_SLOT_SIZE);
        set!(s, StoredRsegSlot, space, slot.space);
        set!(s, StoredRsegSlot, page_no, slot.page_no);
    }

    pub(crate) fn doublewrite_mut(
        &mut self,
    ) -> DoublewriteHeader<Sub<&mut W>> {
        DoublewriteHeader::new_checked(Sub::new(
            &mut self.page,
            TRX_SYS_DOUBLEWRITE,
            TRX_SYS_DOUBLEWRITE_HEADER_SIZE,
        ))
        .expect("sized")
    }

    /// `trx_sys_file_format_max_write`: stamps file format `format_id`.
    pub(crate) fn set_file_format(&mut self, format_id: u32) {
        let tag = u64::from(TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_HIGH) << 32
            | u64::from(format_id + TRX_SYS_FILE_FORMAT_TAG_MAGIC_N_LOW);
        set!(self.page, TrxSysPage, file_format_tag, tag)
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

    fn fields(&self) -> &DoublewriteFields {
        DoublewriteFields::ref_from_prefix(self.buf.as_ref()).expect("sized").0
    }

    /// The doublewrite segment header.
    pub fn fseg_header(&self) -> FsegHeader<&[u8]> {
        FsegHeader::new_checked(&self.buf.as_ref()[..FSEG_HEADER_SIZE])
            .expect("sized")
    }

    /// `TRX_SYS_DOUBLEWRITE_MAGIC` (0 until the buffer is created).
    pub fn magic(&self) -> u32 {
        self.fields().blocks.magic.get()
    }

    /// `TRX_SYS_DOUBLEWRITE_BLOCK1`: first page of block 1 (64).
    pub fn block1(&self) -> PageNo {
        self.fields().blocks.block1.get()
    }

    /// `TRX_SYS_DOUBLEWRITE_BLOCK2`: first page of block 2 (128).
    pub fn block2(&self) -> PageNo {
        self.fields().blocks.block2.get()
    }

    /// The repeated `(magic, block1, block2)`.
    pub fn repeat(&self) -> (u32, PageNo, PageNo) {
        let r = &self.fields().repeat;
        (r.magic.get(), r.block1.get(), r.block2.get())
    }

    /// `TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED`.
    pub fn space_id_stored(&self) -> u32 {
        self.fields().space_id_stored.get()
    }

    /// True if the buffer exists (`magic == TRX_SYS_DOUBLEWRITE_MAGIC_N`).
    pub fn is_created(&self) -> bool {
        self.magic() == TRX_SYS_DOUBLEWRITE_MAGIC_N
    }
}

impl<W: PageWrite> DoublewriteHeader<W> {
    // Logged setters (`mlog_write_ulint(.., MLOG_4BYTES)`).

    pub(crate) fn set_magic(&mut self, v: u32) {
        set!(self.buf, DoublewriteFields, blocks.magic, v)
    }

    pub(crate) fn set_repeat_magic(&mut self, v: u32) {
        set!(self.buf, DoublewriteFields, repeat.magic, v)
    }

    /// Both copies.
    pub(crate) fn set_block1(&mut self, page_no: PageNo) {
        set!(self.buf, DoublewriteFields, blocks.block1, page_no);
        set!(self.buf, DoublewriteFields, repeat.block1, page_no);
    }

    /// Both copies.
    pub(crate) fn set_block2(&mut self, page_no: PageNo) {
        set!(self.buf, DoublewriteFields, blocks.block2, page_no);
        set!(self.buf, DoublewriteFields, repeat.block2, page_no);
    }

    pub(crate) fn set_space_id_stored(&mut self, v: u32) {
        set!(self.buf, DoublewriteFields, space_id_stored, v)
    }
}

fn trx_sys_header<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<TrxSysHeader<MtrPage<'_>>, Stop> {
    let page = io.try_page_mut(TRX_SYS_SPACE as SpaceId, TRX_SYS_PAGE_NO)?;
    Ok(TrxSysHeader::new_checked(page)?)
}

fn trx_sys_header_ro<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<TrxSysHeader<&[u8]>, Stop> {
    let page = io.try_page(TRX_SYS_SPACE as SpaceId, TRX_SYS_PAGE_NO)?;
    Ok(TrxSysHeader::new_checked(page)?)
}

/// `trx_sysf_create`: creates the trx sys header page (5) in a new
/// segment, with trx id 1, all rollback segment slots unused and the
/// doublewrite magic 0, then the first rollback segment (page 6, slot 0).
pub fn trx_sysf_create<IO: FspIo + ?Sized>(io: &mut IO) -> Result<(), Stop> {
    ahead!(io, trx_sysf_create_low(io))
}

/// The one run of [`trx_sysf_create`].
fn trx_sysf_create_low<IO: FspIo + ?Sized>(io: &mut IO) -> Result<(), Stop> {
    let space = TRX_SYS_SPACE as SpaceId;
    let page = fseg_create(io, space, 0, TRX_SYS + TRX_SYS_FSEG_HEADER)?
        .ok_or(DbErr::OutOfFileSpace)?;
    if page != TRX_SYS_PAGE_NO {
        return Err(DbErr::Corruption.into());
    }
    {
        let mut p = io.try_page_mut(space, page)?;
        set!(p, FilHeader, page_type, FilPageType::TrxSys as u16);
        let mut h = TrxSysHeader::new_checked(p)?;
        h.doublewrite_mut().set_magic(0);
        h.set_trx_id_store(1);
        for i in 0..TRX_SYS_N_RSEGS {
            h.set_rseg(i, RsegSlot::UNUSED);
        }
    }
    // ULINT_MAX is (ulint)-2, stored truncated to 32 bits.
    let (slot, page_no) = trx_rseg_header_create(io, space, 0xFFFF_FFFE)?
        .ok_or(DbErr::OutOfFileSpace)?;
    if slot != TRX_SYS_SYSTEM_RSEG_ID || page_no == FILL_NULL {
        return Err(DbErr::Corruption.into());
    }
    Ok(())
}

/// Sets rollback segment slot `slot` of the trx sys header
/// (`trx_sysf_rseg_set_space` / `_page_no`).
pub fn trx_sysf_rseg_set<IO: FspIo + ?Sized>(
    io: &mut IO,
    slot: usize,
    value: RsegSlot,
) -> Result<(), Stop> {
    trx_sys_header(io)?.set_rseg(slot, value);
    Ok(())
}

/// `trx_sysf_rseg_find_free`.
pub fn trx_sysf_rseg_find_free<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<Option<usize>, Stop> {
    Ok(trx_sys_header_ro(io)?.rseg_find_free())
}

/// Creates rollback segments until the database has `n` (1.0.6 never creates
/// a second one). Each is a mini-transaction of its own, so after a crash the
/// next start goes on with the missing ones. It stops without an error if the
/// tablespace is full.
pub async fn trx_sys_create_rsegs(
    io: &PageEnv,
    n: usize,
) -> Result<(), DbErr> {
    let n = n.min(TRX_SYS_MAX_RSEGS);
    let space = TRX_SYS_SPACE as SpaceId;
    loop {
        // How many there are, if no other one can be created.
        let step = io.step(|m| {
            let h = trx_sys_header_ro(m)?;
            let used = |&i: &usize| h.rseg(i).page_no != FILL_NULL;
            let have = (0..TRX_SYS_N_RSEGS).filter(used).count();
            if have >= n {
                return Ok(Some(have));
            }
            let new = trx_rseg_header_create(m, space, 0xFFFF_FFFE)?;
            Ok(new.is_none().then_some(have))
        });
        if let Some(have) = step.await? {
            if have < n {
                warn!(
                    "no space for more than {have} of {n} rollback segments"
                );
            }
            return Ok(());
        }
    }
}

/// `trx_sys_create_doublewrite_buf` for a new database: a segment whose
/// header is on the trx sys page, 32 fragment pages and two 64-page
/// blocks at pages 64..=127 and 128..=191, then the magic numbers. Does
/// nothing if the buffer already exists.
pub fn trx_sys_create_doublewrite_buf<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<(), Stop> {
    ahead!(io, trx_sys_create_doublewrite_buf_low(io))
}

/// The one run of [`trx_sys_create_doublewrite_buf`].
fn trx_sys_create_doublewrite_buf_low<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<(), Stop> {
    let space = TRX_SYS_SPACE as SpaceId;
    if trx_sys_header_ro(io)?.doublewrite().is_created() {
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
            return Err(DbErr::OutOfFileSpace.into());
        }
        let mut h = trx_sys_header(io)?;
        let mut dw = h.doublewrite_mut();
        if i == frag {
            if page_no != FSP_EXTENT_SIZE as u32 {
                return Err(DbErr::Corruption.into());
            }
            dw.set_block1(page_no);
        } else if i == frag + block {
            if page_no != 2 * FSP_EXTENT_SIZE as u32 {
                return Err(DbErr::Corruption.into());
            }
            dw.set_block2(page_no);
        } else if i > frag && page_no != prev_page_no + 1 {
            return Err(DbErr::Corruption.into());
        }
        prev_page_no = page_no;
    }
    let mut h = trx_sys_header(io)?;
    let mut dw = h.doublewrite_mut();
    dw.set_magic(TRX_SYS_DOUBLEWRITE_MAGIC_N);
    dw.set_repeat_magic(TRX_SYS_DOUBLEWRITE_MAGIC_N);
    dw.set_space_id_stored(TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N);
    Ok(())
}

/// `trx_sys_file_format_max_write`: stamps the file format tag.
pub fn trx_sys_file_format_max_write<IO: FspIo + ?Sized>(
    io: &mut IO,
    format_id: u32,
) -> Result<(), Stop> {
    trx_sys_header(io)?.set_file_format(format_id);
    Ok(())
}

// ---------------------------------------------------------------------------
// The in-memory transaction system (`trx_sys_t`).

/// After how many undo logs that go into the history a commit wakes the purge
/// task. Fewer wait for its next look, within a second. Waking it costs more
/// than a small transaction.
pub(crate) const PURGE_WAKE_LOGS: u64 = 64;

/// A rollback segment memory object behind its mutex (`rseg->mutex`). Unlike in
/// 1.0.6, nobody waits for a page or its latch with this mutex: it is taken
/// last, when all pages are latched.
pub type RsegMutex = std::sync::Arc<StepMutex<TrxRseg>>;

/// A transaction in the transaction list, as read views and purge see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrxListEntry {
    /// `trx->no`: `u64::MAX` until the transaction commits with an update
    /// undo log.
    pub no: u64,
    /// `trx->conc_state`.
    pub state: crate::trx::trx0types::TrxState,
}

/// The fields of `trx_sys_t` protected by the trx system mutex (the
/// reference's `kernel_mutex`).
#[derive(Debug, Default)]
pub struct TrxSysState {
    /// The next transaction id or number to assign.
    pub max_trx_id: u64,
    /// Transactions that have an id and are not yet committed, by id
    /// (`trx_sys->trx_list`; the reference keeps it in descending id
    /// order).
    pub trx_list: std::collections::BTreeMap<u64, TrxListEntry>,
    /// Index in the rollback segment list of the last rollback segment
    /// assigned (`trx_sys->latest_rseg`).
    pub latest_rseg: usize,
    /// The purge view (`purge_sys->view`), once purge has run: undo
    /// records of transactions it sees may have been purged.
    pub purge_view: Option<std::sync::Arc<crate::read::read0read::ReadView>>,
    /// The commit log: the transactions that wrote something and
    /// committed after `history_floor`, by commit LSN. In-memory only (no
    /// on-disk format change).
    pub commit_log: std::collections::VecDeque<CommitEntry>,
    /// The oldest LSN at which the database can still be read: the highest
    /// commit LSN of a transaction the purge view sees, or the LSN of the
    /// startup.
    pub history_floor: Lsn,
    /// The highest id of a transaction committed at or below
    /// `history_floor`.
    pub history_floor_id: u64,
}

/// A committed transaction in the commit log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitEntry {
    /// The end LSN of the mini-transaction that finished its undo logs.
    pub lsn: Lsn,
    /// `trx->id`.
    pub trx_id: u64,
    /// `trx->no`: `u64::MAX` for a transaction without update undo.
    pub trx_no: u64,
}

/// The shared part of the transaction system.
pub(crate) struct TrxSysShared {
    /// Where the undo, rollback segment and trx sys pages are.
    pub(crate) io: PageEnv,
    /// Serializes the writes of the stored max trx id. No step takes it.
    pub(crate) flush_lock: AsyncMutex<()>,
    /// The next start gives out ids from here on, by what is stored in
    /// `TRX_SYS_TRX_ID_STORE`.
    pub(crate) reserved_trx_ids: std::sync::atomic::AtomicU64,
    pub(crate) lock_sys: crate::lock::lock0lock::LockSys,
    pub(crate) state: SpinMutex<TrxSysState>,
    /// No transaction with a lower id is in the transaction list. Written with
    /// the mutex of `state`, whenever one leaves the list. A new transaction
    /// gets the next id, and this is never higher than the next id was. So
    /// who reads it without the mutex may only find it too low.
    min_active_id: AtomicU64,
    /// Number of undo logs in all history lists. A commit counts its log
    /// before others can see the transaction as committed, and until then
    /// purge doesn't remove the log. Purge counts a log after it has removed
    /// it. So the number never falls below zero.
    pub(crate) rseg_history_len: AtomicU64,
    /// How many of these logs purge has read. Only they are cut off.
    pub(crate) n_uncut_logs: AtomicU64,
    /// The logs that were added to it since the start.
    pub(crate) n_logs_added: AtomicU64,
    /// See [`TrxSys::take_purge_due`].
    purge_due: std::sync::atomic::AtomicBool,
    /// Open read views (`trx_sys->view_list`).
    pub(crate) views: crate::read::read0read::OpenViews,
    /// Rollback segments by id (`trx_sys->rseg_array`).
    pub(crate) rsegs: Vec<Option<RsegMutex>>,
    /// Their tablespaces by id, which never change. Who only reads an undo
    /// record needs no more, and doesn't have to wait for the mutex.
    rseg_spaces: Vec<Option<SpaceId>>,
    /// Ids of the rollback segments in creation order (`rseg_list`).
    pub(crate) rseg_list: Vec<usize>,
    /// Their hints for purge, in the same order.
    pub(crate) rseg_hints: Vec<std::sync::Arc<RsegHint>>,
    /// `srv_max_purge_lag` (`ib_cfg` `max_purge_lag`): history list
    /// length beyond which DML is delayed; 0 means no limit.
    pub(crate) max_purge_lag: std::sync::atomic::AtomicU64,
    /// `srv_dml_needed_delay`: microseconds each insert, update and delete
    /// sleeps before it starts, set by every purge batch.
    pub(crate) dml_needed_delay: std::sync::atomic::AtomicU64,
    /// The background purge has got an error, and tries again.
    purge_fails: std::sync::atomic::AtomicBool,
    /// `srv_flush_log_at_trx_commit` (0, 1 or 2; `ib_cfg`
    /// `flush_log_at_trx_commit`): how a commit or prepare writes the log.
    pub(crate) flush_log_at_trx_commit: std::sync::atomic::AtomicU64,
    /// The runtime of [`TrxSys::spawn`], and its tasks.
    pub(crate) runtime: Option<Handle>,
    pub(crate) unfinished: std::sync::Arc<crate::trx::trx0finish::Running>,
    pub(crate) closing: crate::trx::trx0finish::Closing,
    /// See [`TrxSys::changes`]. On a cache line that nobody writes otherwise.
    pub(super) changes:
        crate::buf::pool::sync::CachePadded<crate::trx::trx0changes::Changes>,
    /// `srv_force_recovery`.
    force_recovery: u32,
}

/// The transaction system (`trx_sys`): transaction ids and numbers, the
/// transaction list, the rollback segments and the read views. A cheap,
/// clonable `Send + Sync` handle.
#[derive(Clone)]
pub struct TrxSys {
    pub(crate) shared: std::sync::Arc<TrxSysShared>,
}

impl std::fmt::Debug for TrxSys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.shared.state.lock();
        f.debug_struct("TrxSys")
            .field("max_trx_id", &st.max_trx_id)
            .field("trx_list", &st.trx_list.len())
            .field("rseg_history_len", &self.history_len())
            .finish()
    }
}

impl TrxSysState {
    /// Puts a commit into the commit log. Commits come in LSN order from
    /// one rollback segment, whose mutex the caller holds.
    pub(crate) fn log_commit(&mut self, entry: CommitEntry) {
        if self.commit_log.back().is_none_or(|last| last.lsn < entry.lsn) {
            self.commit_log.push_back(entry);
            return;
        }
        let i = self.commit_log.partition_point(|e| e.lsn < entry.lsn);
        self.commit_log.insert(i, entry);
    }

    /// Moves the history floor up to the last commit `purge_view` sees,
    /// and drops the commit log up to there.
    pub(crate) fn advance_history_floor(
        &mut self,
        purge_view: &crate::read::read0read::ReadView,
    ) {
        let log = &mut self.commit_log;
        let seen = |e: &CommitEntry| purge_view.sees_trx_id(e.trx_id);
        let Some(last) = log.iter().rposition(seen) else { return };
        self.history_floor = self.history_floor.max(log[last].lsn);
        for e in log.drain(..=last) {
            self.history_floor_id = self.history_floor_id.max(e.trx_id);
        }
    }
}

/// The first id after a start, by what is in `TRX_SYS_TRX_ID_STORE`.
fn first_trx_id(stored: u64) -> u64 {
    let margin = TRX_SYS_TRX_ID_WRITE_MARGIN;
    stored.next_multiple_of(margin) + 2 * margin
}

impl TrxSys {
    /// `trx_sys_init_at_db_start`: builds the transaction system from the
    /// trx sys header and the rollback segments of an existing (or newly
    /// created) system tablespace. Transactions found in undo logs are
    /// recovered and returned; see [`TrxSys::rollback_or_clean_recovered`].
    pub async fn open(
        io: PageEnv,
        lock_sys: crate::lock::lock0lock::LockSys,
    ) -> Result<(TrxSys, Vec<std::sync::Arc<crate::trx::trx0trx::Trx>>), DbErr>
    {
        Self::open_forced(io, lock_sys, 0).await
    }

    /// [`TrxSys::open`] with `force_recovery`. From
    /// [`RecoveryLevel::NoUndoLogScan`] on, it doesn't look at the rollback
    /// segments, so it finds no transactions, and must not be used for
    /// changes.
    pub async fn open_forced(
        io: PageEnv,
        lock_sys: crate::lock::lock0lock::LockSys,
        force_recovery: u32,
    ) -> Result<(TrxSys, Vec<std::sync::Arc<crate::trx::trx0trx::Trx>>), DbErr>
    {
        use crate::trx::trx0rseg::trx_rseg_mem_create;
        let scan = force_recovery < RecoveryLevel::NoUndoLogScan.as_u32();
        let mut rsegs: Vec<Option<_>> =
            (0..TRX_SYS_N_RSEGS).map(|_| None).collect();
        let mut rseg_spaces = vec![None; TRX_SYS_N_RSEGS];
        let mut rseg_list = Vec::new();
        let mut rseg_hints = Vec::new();
        let mut recovered_undo = Vec::new();
        let mut history_len = 0u64;
        let (slots, stored) = {
            let read = io.read_step(|m| {
                let h = trx_sys_header_ro(m)?;
                let slots: Vec<RsegSlot> =
                    (0..TRX_SYS_N_RSEGS).map(|i| h.rseg(i)).collect();
                Ok((slots, h.trx_id_store()))
            });
            read.await?
        };
        for (i, s) in slots.iter().enumerate() {
            if s.page_no == FILL_NULL {
                continue;
            }
            // One mini-transaction for each (1.0.6 has one for all): the
            // pages of all segments may not fit into the buffer pool.
            let mut m = io.mtr().await?;
            let (rseg, rec, hist) = if scan {
                trx_rseg_mem_create(&mut m, i, s.space, s.page_no).await?
            } else {
                let rseg = TrxRseg::new(i, s.space, s.page_no, u32::MAX);
                (rseg, Default::default(), 0)
            };
            m.commit().await?;
            history_len += hist as u64;
            rseg_hints.push(rseg.hint.clone());
            rseg_spaces[i] = Some(rseg.space);
            rsegs[i] =
                Some(std::sync::Arc::new(StepMutex::new(Level::Rseg, rseg)));
            rseg_list.push(i);
            recovered_undo.push((i, rec));
        }
        if rseg_list.is_empty() {
            return Err(DbErr::Corruption);
        }
        let max_trx_id = first_trx_id(stored);
        let history_floor = io.current_lsn().unwrap_or(0);
        let sys = TrxSys {
            shared: std::sync::Arc::new(TrxSysShared {
                io,
                flush_lock: AsyncMutex::new(()),
                reserved_trx_ids: max_trx_id.into(),
                lock_sys,
                state: SpinMutex::new(TrxSysState {
                    max_trx_id,
                    history_floor,
                    history_floor_id: max_trx_id - 1,
                    ..TrxSysState::default()
                }),
                min_active_id: AtomicU64::new(0),
                rseg_history_len: AtomicU64::new(history_len),
                n_uncut_logs: AtomicU64::new(0),
                n_logs_added: AtomicU64::new(0),
                purge_due: std::sync::atomic::AtomicBool::new(false),
                views: Default::default(),
                rsegs,
                rseg_spaces,
                rseg_list,
                rseg_hints,
                max_purge_lag: std::sync::atomic::AtomicU64::new(0),
                dml_needed_delay: std::sync::atomic::AtomicU64::new(0),
                purge_fails: std::sync::atomic::AtomicBool::new(false),
                flush_log_at_trx_commit: std::sync::atomic::AtomicU64::new(1),
                runtime: Handle::try_current().ok(),
                unfinished: Default::default(),
                closing: Default::default(),
                changes: crate::buf::pool::sync::CachePadded(
                    Default::default(),
                ),
                force_recovery,
            }),
        };
        let recovered = crate::trx::trx0trx::trx_lists_init_at_db_start(
            &sys,
            recovered_undo,
        )
        .await;
        Ok((sys, recovered))
    }

    /// Whether `srv_force_recovery` is `level` or higher.
    pub(crate) fn forces(&self, level: RecoveryLevel) -> bool {
        self.shared.force_recovery >= level.as_u32()
    }

    /// `srv_flush_log_at_trx_commit`: 0, 1 (the default) or 2.
    pub fn flush_log_at_trx_commit(&self) -> u64 {
        self.shared
            .flush_log_at_trx_commit
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets `srv_flush_log_at_trx_commit` (values above 2 act as 1).
    pub fn set_flush_log_at_trx_commit(&self, v: u64) {
        self.shared
            .flush_log_at_trx_commit
            .store(v, std::sync::atomic::Ordering::Relaxed);
    }

    /// The page source.
    pub fn io(&self) -> &PageEnv {
        &self.shared.io
    }

    /// The lock system transactions release their locks to.
    pub fn lock_sys(&self) -> &crate::lock::lock0lock::LockSys {
        &self.shared.lock_sys
    }

    /// The trx system mutex and the state it protects.
    pub fn state(&self) -> MutexGuard<'_, TrxSysState> {
        self.shared.state.lock()
    }

    /// Rollback segment `id` (`trx_sys_get_nth_rseg`).
    pub fn rseg(&self, id: usize) -> Option<&RsegMutex> {
        self.shared.rsegs.get(id).and_then(|r| r.as_ref())
    }

    /// The tablespace of rollback segment `id`.
    pub(crate) fn rseg_space(&self, id: usize) -> Result<SpaceId, DbErr> {
        let space = self.shared.rseg_spaces.get(id).copied().flatten();
        space.ok_or(DbErr::Corruption)
    }

    /// The ids of the rollback segments.
    pub fn rseg_ids(&self) -> &[usize] {
        &self.shared.rseg_list
    }

    /// The ids of the rollback segments and their hints for purge.
    pub(crate) fn rseg_hints(
        &self,
    ) -> impl Iterator<Item = (usize, &RsegHint)> {
        let hints = self.shared.rseg_hints.iter().map(|h| &**h);
        self.rseg_ids().iter().copied().zip(hints)
    }

    /// The hint of rollback segment `id`.
    pub(crate) fn rseg_hint(
        &self,
        id: usize,
    ) -> Result<&std::sync::Arc<RsegHint>, DbErr> {
        // The list is in ascending order.
        let i = self.rseg_ids().binary_search(&id);
        Ok(&self.shared.rseg_hints[i.map_err(|_| DbErr::Corruption)?])
    }

    /// The LSN of the last change made: every commit so far has a commit
    /// LSN at or below it. `None` for in-memory pages, which have no log.
    pub fn current_lsn(&self) -> Option<Lsn> {
        self.shared.io.current_lsn()
    }

    /// `trx_sys_get_new_trx_id`: assigns a transaction id. Every
    /// `TRX_SYS_TRX_ID_WRITE_MARGIN` ids the counter must be written to the
    /// trx sys header: the second value is then `true` and the caller runs
    /// [`TrxSys::flush_max_trx_id`] with the id once it has released the
    /// trx system mutex. Transaction numbers come from the same counter
    /// ([`TrxSys::try_new_trx_no`]).
    pub fn new_trx_id_low(&self, st: &mut TrxSysState) -> (u64, bool) {
        let id = st.max_trx_id;
        // The second case: the write for an earlier id isn't done yet, or
        // has failed. 1.0.6 has the mutex during the write.
        let flush = id.is_multiple_of(TRX_SYS_TRX_ID_WRITE_MARGIN)
            || !self.is_reserved(id);
        st.max_trx_id += 1;
        (id, flush)
    }

    /// `trx_sys_get_new_trx_no`: assigns a transaction number. An
    /// error if [`TrxSys::flush_max_trx_id`] has to run first, with the next
    /// id: the caller has latches that it must release before.
    pub(crate) fn try_new_trx_no(
        &self,
        st: &mut TrxSysState,
    ) -> Result<u64, u64> {
        let no = st.max_trx_id;
        // At that level nothing is written, and no number gets into a page.
        if !self.is_reserved(no) && !self.forces(RecoveryLevel::NoLogRedo) {
            return Err(no);
        }
        st.max_trx_id += 1;
        Ok(no)
    }

    /// Whether the next start can't give out `id` again.
    pub(crate) fn is_reserved(&self, id: u64) -> bool {
        let reserved = &self.shared.reserved_trx_ids;
        id < reserved.load(std::sync::atomic::Ordering::Acquire)
    }

    /// `trx_sys_flush_max_trx_id`: writes `id`, rounded down to the margin,
    /// to `TRX_SYS_TRX_ID_STORE` (`MLOG_8BYTES`) unless a larger value was
    /// written already.
    pub async fn flush_max_trx_id(&self, id: u64) -> Result<(), DbErr> {
        if self.forces(RecoveryLevel::NoLogRedo) {
            // Nothing is written, and no id gets into a page.
            return Ok(());
        }
        let id = id - id % TRX_SYS_TRX_ID_WRITE_MARGIN;
        let sys = self.clone();
        self.finish(async move {
            may_wait_for("the highest transaction id");
            let _g = sys.shared.flush_lock.lock().await;
            let store = |io: &mut EnvMtr<'_>| {
                let mut h = trx_sys_header(io)?;
                if h.trx_id_store() < id {
                    h.set_trx_id_store(id);
                }
                Ok(())
            };
            sys.shared.io.step(store).await?;
            sys.shared.reserved_trx_ids.fetch_max(
                first_trx_id(id),
                std::sync::atomic::Ordering::AcqRel,
            );
            Ok(())
        })
        .await
    }

    /// A new transaction id or number ([`TrxSys::new_trx_id_low`] and the
    /// flush it may need).
    #[cfg(test)]
    pub async fn new_trx_id(&self) -> Result<u64, DbErr> {
        let (id, flush) = {
            let mut st = self.state();
            self.new_trx_id_low(&mut st)
        };
        if flush {
            self.flush_max_trx_id(id).await?;
        }
        Ok(id)
    }

    /// `trx_assign_rseg`: the next rollback segment in round-robin order,
    /// skipping the system one if there are others.
    pub(crate) fn assign_rseg(&self, st: &mut TrxSysState) -> usize {
        let list = &self.shared.rseg_list;
        loop {
            st.latest_rseg = (st.latest_rseg + 1) % list.len();
            let id = list[st.latest_rseg];
            if !(id == TRX_SYS_SYSTEM_RSEG_ID && list.len() > 1) {
                return id;
            }
        }
    }

    /// `trx_list_get_min_trx_id`: the smallest id in the transaction list,
    /// or the next id to assign if the list is empty.
    pub fn min_trx_id(&self) -> u64 {
        let st = self.state();
        st.trx_list.keys().next().copied().unwrap_or(st.max_trx_id)
    }

    /// Takes transaction `id` out of the transaction list. It must not be
    /// active any more.
    pub(crate) fn leave_trx_list(&self, st: &mut TrxSysState, id: u64) {
        st.trx_list.remove(&id);
        let min = st.trx_list.keys().next().copied().unwrap_or(st.max_trx_id);
        #[cfg(all(test, innodb_shuttle))]
        let min = min + u64::from(bug_is_planted(MIN_TOO_HIGH));
        self.shared.min_active_id.store(min, Ordering::Release);
    }

    /// `trx_is_active`: whether transaction `trx_id` is active or
    /// prepared (so that a record it modified carries an implicit lock).
    /// Most records are of transactions that ended long ago, so for these it
    /// doesn't need the mutex.
    pub fn trx_is_active(&self, trx_id: u64) -> bool {
        use crate::trx::trx0types::TrxState;
        if trx_id < self.shared.min_active_id.load(Ordering::Acquire) {
            return false;
        }
        let st = self.state();
        let min = st.trx_list.keys().next().copied().unwrap_or(st.max_trx_id);
        if trx_id < min {
            return false;
        }
        if trx_id >= st.max_trx_id {
            // A corrupt trx id in a record; the reference returns TRUE.
            return true;
        }
        matches!(
            st.trx_list.get(&trx_id).map(|e| e.state),
            Some(TrxState::Active | TrxState::Prepared)
        )
    }

    /// `trx_sys->rseg_history_len`.
    pub fn history_len(&self) -> u64 {
        self.shared.rseg_history_len.load(Ordering::Relaxed)
    }

    /// Counts an undo log that a commit or a rollback has added to the
    /// history. Purge is due after each [`PURGE_WAKE_LOGS`] of them. The
    /// length alone doesn't tell: while purge makes it shorter, it can pass
    /// the same number again and again.
    pub(crate) fn add_to_history(&self) {
        self.shared.rseg_history_len.fetch_add(1, Ordering::Relaxed);
        let n = self.shared.n_logs_added.fetch_add(1, Ordering::Relaxed) + 1;
        // The delay of `max_purge_lag` is computed by purge.
        if n.is_multiple_of(PURGE_WAKE_LOGS) || self.max_purge_lag() != 0 {
            self.shared
                .purge_due
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Whether the purge task should look now, and not only in its next
    /// second. The caller wakes it: nobody else is told.
    pub(crate) fn take_purge_due(&self) -> bool {
        let due = &self.shared.purge_due;
        // Most commits only read.
        due.load(std::sync::atomic::Ordering::Relaxed)
            && due.swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets `srv_max_purge_lag` (`ib_cfg` `max_purge_lag`, settable at
    /// any time): the history list length beyond which purge asks DML to
    /// slow down; 0 (the default) means no limit. Takes effect at the
    /// next purge batch.
    pub fn set_max_purge_lag(&self, lag: u64) {
        self.shared
            .max_purge_lag
            .store(lag, std::sync::atomic::Ordering::Relaxed);
    }

    /// `srv_max_purge_lag`.
    pub fn max_purge_lag(&self) -> u64 {
        self.shared.max_purge_lag.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `srv_dml_needed_delay`: the delay in microseconds the last purge
    /// batch asked of each DML statement.
    pub fn dml_needed_delay(&self) -> u64 {
        self.shared.dml_needed_delay.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the background purge fails.
    pub(crate) fn set_purge_fails(&self, fails: bool) {
        self.shared
            .purge_fails
            .store(fails, std::sync::atomic::Ordering::Relaxed);
    }

    /// The part of `trx_purge` that determines `srv_dml_needed_delay`,
    /// run when a new purge view is opened. No delay unless
    /// `srv_max_purge_lag > 0`. The `n_held` logs that the open read views
    /// keep purge from removing don't count, because delaying DML would not
    /// help. (1.0.6 never delays while any read view is open. With many
    /// clients, one nearly always is.) With `ratio = (rseg_history_len -
    /// n_held) / srv_max_purge_lag` (a `float`, as in 1.0.6), the delay is
    /// `(ratio - 0.5) * 10000` microseconds once `ratio > 1`, and
    /// `ULINT_MAX` if `ratio > ULINT_MAX / 10000`.
    pub(crate) fn compute_dml_needed_delay(&self, n_held: u64) {
        let lag = self.max_purge_lag();
        let mut delay = 0u64;
        if lag > 0 {
            let len = self.history_len().saturating_sub(n_held);
            let ratio = len as f32 / lag as f32;
            if ratio > (u64::MAX / 10000) as f32 {
                delay = u64::MAX;
            } else if ratio > 1.0 {
                // `(ratio - .5) * 10000`: the float ratio is promoted to
                // double by the double literal.
                delay = ((f64::from(ratio) - 0.5) * 10000.0) as u64;
            }
        }
        self.shared
            .dml_needed_delay
            .store(delay, std::sync::atomic::Ordering::Relaxed);
    }

    /// `ib_delay_dml_if_needed`: sleeps for `srv_dml_needed_delay`
    /// microseconds, if purge lags. The API calls it at the start of
    /// every insert, update and delete (`ib_execute_insert_query_graph`,
    /// `ib_execute_update_query_graph`), before the statement takes any
    /// latch or lock. While purge fails it can't catch up, so a delay would
    /// not help.
    pub async fn delay_dml_if_needed(&self) {
        let d = self.dml_needed_delay();
        let fails =
            self.shared.purge_fails.load(std::sync::atomic::Ordering::Relaxed);
        if d > 0 && !fails {
            tokio::time::sleep(std::time::Duration::from_micros(d)).await;
        }
    }

    /// `trx_sys->max_trx_id`.
    pub fn max_trx_id(&self) -> u64 {
        self.state().max_trx_id
    }

    /// [`Self::undo_rec`] without waiting.
    pub(crate) fn try_undo_rec(
        &self,
        roll_ptr: crate::trx::trx0rec::RollPtr,
    ) -> Result<Vec<u8>, Stop> {
        let space_id = self.rseg_space(roll_ptr.rseg_id as usize)?;
        let id = PageId { space_id, page_no: roll_ptr.page_no };
        // In Shuttle, all pages stay in the pool.
        #[cfg(all(test, innodb_shuttle))]
        if thread_rng().gen_bool(0.25) {
            return Err(Stop::Page(id));
        }
        self.shared
            .io
            .try_with_page(id, |p| {
                let p = crate::trx::trx0undo::UndoPage::new_checked(p)?;
                Ok(p.rec(roll_ptr.offset as usize)?.to_vec())
            })?
            .map_err(Stop::Failed)
    }

    /// A copy of the undo record that `roll_ptr` points to.
    #[cfg(test)]
    pub(crate) async fn undo_rec(
        &self,
        roll_ptr: crate::trx::trx0rec::RollPtr,
    ) -> Result<Vec<u8>, DbErr> {
        use crate::trx::trx0undo::{UndoRecPos, trx_undo_rec_copy};
        let space = self.rseg_space(roll_ptr.rseg_id as usize)?;
        let pos = UndoRecPos {
            page_no: roll_ptr.page_no,
            offset: roll_ptr.offset as usize,
        };
        let io = &self.shared.io;
        io.read_step(|m| trx_undo_rec_copy(m, space, pos)).await
    }
}
