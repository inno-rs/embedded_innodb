//! Undo log pages, segments and logs (`trx/trx0undo.c`,
//! `include/trx0undo.h`, `include/trx0undo.ic`), byte-compatible with
//! Embedded InnoDB 1.0.6 (ON_DISK.md section 8).
//!
//! # On-disk structure
//!
//! An undo log segment is a file segment whose first page (the header
//! page) carries, after the FIL header:
//!
//! * the undo page header (`TRX_UNDO_PAGE_HDR = 38`, on every page):
//!   type, start and free offsets, and the node in the segment page list;
//! * the undo segment header (`TRX_UNDO_SEG_HDR = 56`): state, offset of
//!   the last log header, the fseg header and the page list base node;
//! * one or more undo log headers (from offset 86), each followed by its
//!   records. An insert undo segment holds one log; an update undo
//!   segment that is reused from the cache gets a new log header after the
//!   previous one on its single page.
//!
//! # Interface
//!
//! [`UndoPage`] and [`UndoLogHeader`] are typed views of a page frame. The
//! functions taking an [`FspIo`] are the multi-page algorithms of
//! `trx0undo.c`; they run on any page source, like `fsp`. [`TrxUndo`] is
//! the memory object (`trx_undo_t`).
//!
//! Every write is redo-logged with the record 1.0.6 writes for it:
//! `MLOG_UNDO_INIT`, `MLOG_UNDO_HDR_CREATE`, `MLOG_UNDO_HDR_REUSE`,
//! `MLOG_UNDO_HDR_DISCARD`, `MLOG_UNDO_INSERT` and `MLOG_UNDO_ERASE_END`
//! for the compound operations, `MLOG_1BYTE` .. `MLOG_8BYTES` and
//! `MLOG_WRITE_STRING` for the field writes.

use std::mem::{offset_of, size_of};

use zerocopy::{
    FromBytes, Immutable, KnownLayout, Unaligned,
    big_endian::{U16, U32, U64},
};

use crate::{
    fil::fil0types::{FILL_NULL, FilHeader},
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, fseg_alloc_free_page_general, fseg_create_general,
            fseg_free_page, fseg_free_step, fseg_inode_get, fsp_lock_space,
            fsp_note_segments, fsp_reserve_free_extents,
        },
        fsp0io::FspIo,
        fsp0types::{AllocType, Direction, FSEG_HEADER_SIZE, SegHeader},
    },
    fut::fut0lst::{
        FLST_BASE_NODE_SIZE, FLST_NODE_SIZE, FilAddr, FlstBase, FlstNode,
        ListBase, ListNode, flst_add_last, flst_get_first, flst_get_last,
        flst_get_len, flst_get_next_addr, flst_init, flst_remove,
    },
    innodb::innodb0types::{DbErr, PageNo, SpaceId, TrxId, UNIV_PAGE_SIZE},
    log::{log0apply, log0recv::MlogBody},
    mtr::{mtr0mtr::MtrPage, mtr0types::MlogType},
    page::page0types::{PageLog, PageWrite, Sub, be, set},
    trx::{
        trx0rec::{
            RollPtr, trx_undo_erase_page_end, trx_undo_rec_get_undo_no,
        },
        trx0rseg::{RsegHeader, TRX_RSEG_N_SLOTS, TrxRseg},
    },
};

// ---------------------------------------------------------------------------
// Constants.

/// Undo log segment type: insert undo.
pub const TRX_UNDO_INSERT: u16 = 1;
/// Undo log segment type: update (and delete mark) undo.
pub const TRX_UNDO_UPDATE: u16 = 2;

/// Segment state: holds the undo log of an active transaction.
pub const TRX_UNDO_ACTIVE: u16 = 1;
/// Segment state: cached for quick reuse.
pub const TRX_UNDO_CACHED: u16 = 2;
/// Segment state: an insert undo segment that can be freed.
pub const TRX_UNDO_TO_FREE: u16 = 3;
/// Segment state: an update undo segment that will not be reused; purge
/// frees it once all its undo data is purged.
pub const TRX_UNDO_TO_PURGE: u16 = 4;
/// Segment state: holds the undo log of a prepared transaction.
pub const TRX_UNDO_PREPARED: u16 = 5;

/// `TRX_UNDO_PAGE_HDR`: the undo page header follows the FIL header.
pub const TRX_UNDO_PAGE_HDR: usize = 38;
/// `TRX_UNDO_PAGE_TYPE`: `TRX_UNDO_INSERT` or `TRX_UNDO_UPDATE`.
pub const TRX_UNDO_PAGE_TYPE: usize = 0;
/// `TRX_UNDO_PAGE_START`: offset of the first record of the latest log on
/// this page.
pub const TRX_UNDO_PAGE_START: usize = 2;
/// `TRX_UNDO_PAGE_FREE`: first free byte on the page.
pub const TRX_UNDO_PAGE_FREE: usize = 4;
/// `TRX_UNDO_PAGE_NODE`: node in the segment page list.
pub const TRX_UNDO_PAGE_NODE: usize = 6;
/// `TRX_UNDO_PAGE_HDR_SIZE`.
pub const TRX_UNDO_PAGE_HDR_SIZE: usize = 6 + FLST_NODE_SIZE;
/// `TRX_UNDO_PAGE_REUSE_LIMIT`: a single-page log whose free offset is
/// below this is cached for reuse.
pub const TRX_UNDO_PAGE_REUSE_LIMIT: usize = 3 * UNIV_PAGE_SIZE / 4;

/// `TRX_UNDO_SEG_HDR`: the segment header (header page only).
pub const TRX_UNDO_SEG_HDR: usize = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE;
/// `TRX_UNDO_STATE`.
pub const TRX_UNDO_STATE: usize = 0;
/// `TRX_UNDO_LAST_LOG`: offset of the last undo log header, 0 if none.
pub const TRX_UNDO_LAST_LOG: usize = 2;
/// `TRX_UNDO_FSEG_HEADER`.
pub const TRX_UNDO_FSEG_HEADER: usize = 4;
/// `TRX_UNDO_PAGE_LIST`: base node of the segment page list.
pub const TRX_UNDO_PAGE_LIST: usize = 4 + FSEG_HEADER_SIZE;
/// `TRX_UNDO_SEG_HDR_SIZE`.
pub const TRX_UNDO_SEG_HDR_SIZE: usize =
    4 + FSEG_HEADER_SIZE + FLST_BASE_NODE_SIZE;

/// `TRX_UNDO_TRX_ID`.
pub const TRX_UNDO_TRX_ID: usize = 0;
/// `TRX_UNDO_TRX_NO`: defined once the log is in the history list.
pub const TRX_UNDO_TRX_NO: usize = 8;
/// `TRX_UNDO_DEL_MARKS`: purge must look at the log.
pub const TRX_UNDO_DEL_MARKS: usize = 16;
/// `TRX_UNDO_LOG_START`: offset of the first record of the log on the
/// header page.
pub const TRX_UNDO_LOG_START: usize = 18;
/// `TRX_UNDO_XID_EXISTS`.
pub const TRX_UNDO_XID_EXISTS: usize = 20;
/// `TRX_UNDO_DICT_TRANS`: the log is of a dictionary operation.
pub const TRX_UNDO_DICT_TRANS: usize = 21;
/// `TRX_UNDO_TABLE_ID`.
pub const TRX_UNDO_TABLE_ID: usize = 22;
/// `TRX_UNDO_NEXT_LOG`: offset of the next log header on the page, 0 if
/// none.
pub const TRX_UNDO_NEXT_LOG: usize = 30;
/// `TRX_UNDO_PREV_LOG`.
pub const TRX_UNDO_PREV_LOG: usize = 32;
/// `TRX_UNDO_HISTORY_NODE`: node in the rollback segment history list.
pub const TRX_UNDO_HISTORY_NODE: usize = 34;
/// `TRX_UNDO_LOG_OLD_HDR_SIZE`: header size without the XA fields.
pub const TRX_UNDO_LOG_OLD_HDR_SIZE: usize = 34 + FLST_NODE_SIZE;
/// `TRX_UNDO_XA_FORMAT`.
pub const TRX_UNDO_XA_FORMAT: usize = TRX_UNDO_LOG_OLD_HDR_SIZE;
/// `TRX_UNDO_XA_TRID_LEN`.
pub const TRX_UNDO_XA_TRID_LEN: usize = TRX_UNDO_XA_FORMAT + 4;
/// `TRX_UNDO_XA_BQUAL_LEN`.
pub const TRX_UNDO_XA_BQUAL_LEN: usize = TRX_UNDO_XA_TRID_LEN + 4;
/// `TRX_UNDO_XA_XID`.
pub const TRX_UNDO_XA_XID: usize = TRX_UNDO_XA_BQUAL_LEN + 4;
/// `XIDDATASIZE`.
pub const XIDDATASIZE: usize = 128;
/// `TRX_UNDO_LOG_XA_HDR_SIZE`.
pub const TRX_UNDO_LOG_XA_HDR_SIZE: usize = TRX_UNDO_XA_XID + XIDDATASIZE;

/// The undo page header (`trx_upagef_t`), on every undo log page.
///
/// Like [`FilHeader`], the header structs of this module must not derive
/// `IntoBytes`.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct UndoPageHeader {
    /// `TRX_UNDO_PAGE_TYPE`.
    pub undo_type: U16,
    /// `TRX_UNDO_PAGE_START`.
    pub start: U16,
    /// `TRX_UNDO_PAGE_FREE`.
    pub free: U16,
    /// `TRX_UNDO_PAGE_NODE`.
    pub node: ListNode,
}

/// The undo segment header (`trx_usegf_t`).
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct UndoSegHeader {
    /// `TRX_UNDO_STATE`.
    pub state: U16,
    /// `TRX_UNDO_LAST_LOG`.
    pub last_log: U16,
    /// `TRX_UNDO_FSEG_HEADER`.
    pub fseg_header: SegHeader,
    /// `TRX_UNDO_PAGE_LIST`.
    pub page_list: ListBase,
}

/// An undo log page from its start.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct UndoFrame {
    /// The FIL header.
    pub fil: FilHeader,
    /// `TRX_UNDO_PAGE_HDR`.
    pub page: UndoPageHeader,
    /// `TRX_UNDO_SEG_HDR`: on the header page only. The other pages have
    /// records here.
    pub seg: UndoSegHeader,
}

/// An undo log header (`trx_ulogf_t`) without the XA fields.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct UlogHeader {
    /// `TRX_UNDO_TRX_ID`.
    pub trx_id: U64,
    /// `TRX_UNDO_TRX_NO`.
    pub trx_no: U64,
    /// `TRX_UNDO_DEL_MARKS`.
    pub del_marks: U16,
    /// `TRX_UNDO_LOG_START`.
    pub log_start: U16,
    /// `TRX_UNDO_XID_EXISTS`.
    pub xid_exists: u8,
    /// `TRX_UNDO_DICT_TRANS`.
    pub dict_trans: u8,
    /// `TRX_UNDO_TABLE_ID`.
    pub table_id: U64,
    /// `TRX_UNDO_NEXT_LOG`.
    pub next_log: U16,
    /// `TRX_UNDO_PREV_LOG`.
    pub prev_log: U16,
    /// `TRX_UNDO_HISTORY_NODE`.
    pub history_node: ListNode,
}

/// An undo log header with the XA fields.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct UlogXaHeader {
    /// The fields that every header has.
    pub log: UlogHeader,
    /// `TRX_UNDO_XA_FORMAT`.
    pub format: U32,
    /// `TRX_UNDO_XA_TRID_LEN`.
    pub trid_len: U32,
    /// `TRX_UNDO_XA_BQUAL_LEN`.
    pub bqual_len: U32,
    /// `TRX_UNDO_XA_XID`.
    pub xid: [u8; XIDDATASIZE],
}

const _: () = {
    assert!(offset_of!(UndoPageHeader, undo_type) == TRX_UNDO_PAGE_TYPE);
    assert!(offset_of!(UndoPageHeader, start) == TRX_UNDO_PAGE_START);
    assert!(offset_of!(UndoPageHeader, free) == TRX_UNDO_PAGE_FREE);
    assert!(offset_of!(UndoPageHeader, node) == TRX_UNDO_PAGE_NODE);
    assert!(size_of::<UndoPageHeader>() == TRX_UNDO_PAGE_HDR_SIZE);
    assert!(offset_of!(UndoSegHeader, state) == TRX_UNDO_STATE);
    assert!(offset_of!(UndoSegHeader, last_log) == TRX_UNDO_LAST_LOG);
    assert!(offset_of!(UndoSegHeader, fseg_header) == TRX_UNDO_FSEG_HEADER);
    assert!(offset_of!(UndoSegHeader, page_list) == TRX_UNDO_PAGE_LIST);
    assert!(size_of::<UndoSegHeader>() == TRX_UNDO_SEG_HDR_SIZE);
    assert!(offset_of!(UndoFrame, page) == TRX_UNDO_PAGE_HDR);
    assert!(offset_of!(UndoFrame, seg) == TRX_UNDO_SEG_HDR);
    assert!(offset_of!(UlogHeader, trx_id) == TRX_UNDO_TRX_ID);
    assert!(offset_of!(UlogHeader, trx_no) == TRX_UNDO_TRX_NO);
    assert!(offset_of!(UlogHeader, del_marks) == TRX_UNDO_DEL_MARKS);
    assert!(offset_of!(UlogHeader, log_start) == TRX_UNDO_LOG_START);
    assert!(offset_of!(UlogHeader, xid_exists) == TRX_UNDO_XID_EXISTS);
    assert!(offset_of!(UlogHeader, dict_trans) == TRX_UNDO_DICT_TRANS);
    assert!(offset_of!(UlogHeader, table_id) == TRX_UNDO_TABLE_ID);
    assert!(offset_of!(UlogHeader, next_log) == TRX_UNDO_NEXT_LOG);
    assert!(offset_of!(UlogHeader, prev_log) == TRX_UNDO_PREV_LOG);
    assert!(offset_of!(UlogHeader, history_node) == TRX_UNDO_HISTORY_NODE);
    assert!(size_of::<UlogHeader>() == TRX_UNDO_LOG_OLD_HDR_SIZE);
    assert!(offset_of!(UlogXaHeader, format) == TRX_UNDO_XA_FORMAT);
    assert!(offset_of!(UlogXaHeader, trid_len) == TRX_UNDO_XA_TRID_LEN);
    assert!(offset_of!(UlogXaHeader, bqual_len) == TRX_UNDO_XA_BQUAL_LEN);
    assert!(offset_of!(UlogXaHeader, xid) == TRX_UNDO_XA_XID);
    assert!(size_of::<UlogXaHeader>() == TRX_UNDO_LOG_XA_HDR_SIZE);
};

impl UndoFrame {
    /// The headers of `page`, a slice that starts at a page. Panics if it
    /// is shorter than the headers (a programming error).
    #[inline]
    pub fn of(page: &[u8]) -> &Self {
        match Self::ref_from_prefix(page) {
            Ok((h, _)) => h,
            Err(_) => panic!("{} bytes are no undo log page", page.len()),
        }
    }
}

impl UlogHeader {
    /// The header at the start of `log`. Panics if it is shorter than the
    /// header (a programming error).
    #[inline]
    pub fn of(log: &[u8]) -> &Self {
        match Self::ref_from_prefix(log) {
            Ok((h, _)) => h,
            Err(_) => panic!("{} bytes are no undo log header", log.len()),
        }
    }
}

/// First record offset on a page that is not the log header page.
const PAGE_DATA_START: usize = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE;

/// Undo log segment type (`TRX_UNDO_INSERT` / `TRX_UNDO_UPDATE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrxUndoType {
    /// Insert undo.
    Insert,
    /// Update undo.
    Update,
}

impl TrxUndoType {
    /// The on-disk value.
    pub fn raw(self) -> u16 {
        match self {
            TrxUndoType::Insert => TRX_UNDO_INSERT,
            TrxUndoType::Update => TRX_UNDO_UPDATE,
        }
    }

    /// From the on-disk value.
    pub fn from_raw(v: u16) -> Result<Self, DbErr> {
        match v {
            TRX_UNDO_INSERT => Ok(TrxUndoType::Insert),
            TRX_UNDO_UPDATE => Ok(TrxUndoType::Update),
            _ => Err(DbErr::Corruption),
        }
    }
}

/// Undo segment state (`TRX_UNDO_STATE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrxUndoState {
    /// `TRX_UNDO_ACTIVE`.
    Active,
    /// `TRX_UNDO_CACHED`.
    Cached,
    /// `TRX_UNDO_TO_FREE`.
    ToFree,
    /// `TRX_UNDO_TO_PURGE`.
    ToPurge,
    /// `TRX_UNDO_PREPARED`.
    Prepared,
}

impl TrxUndoState {
    /// The on-disk value.
    pub fn raw(self) -> u16 {
        match self {
            TrxUndoState::Active => TRX_UNDO_ACTIVE,
            TrxUndoState::Cached => TRX_UNDO_CACHED,
            TrxUndoState::ToFree => TRX_UNDO_TO_FREE,
            TrxUndoState::ToPurge => TRX_UNDO_TO_PURGE,
            TrxUndoState::Prepared => TRX_UNDO_PREPARED,
        }
    }

    /// From the on-disk value.
    pub fn from_raw(v: u16) -> Result<Self, DbErr> {
        match v {
            TRX_UNDO_ACTIVE => Ok(TrxUndoState::Active),
            TRX_UNDO_CACHED => Ok(TrxUndoState::Cached),
            TRX_UNDO_TO_FREE => Ok(TrxUndoState::ToFree),
            TRX_UNDO_TO_PURGE => Ok(TrxUndoState::ToPurge),
            TRX_UNDO_PREPARED => Ok(TrxUndoState::Prepared),
            _ => Err(DbErr::Corruption),
        }
    }
}

/// An X/Open XA transaction identifier (`XID`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Xid {
    /// `formatID`; -1 means a null XID.
    pub format_id: i32,
    /// `gtrid_length`.
    pub gtrid_length: i32,
    /// `bqual_length`.
    pub bqual_length: i32,
    /// `data`.
    pub data: [u8; XIDDATASIZE],
}

impl Xid {
    /// The null XID (`formatID == -1`, as `trx_create` sets it).
    pub const NULL: Xid = Xid {
        format_id: -1,
        gtrid_length: 0,
        bqual_length: 0,
        data: [0; XIDDATASIZE],
    };

    /// True for the null XID.
    pub fn is_null(&self) -> bool {
        self.format_id == -1
    }
}

impl Default for Xid {
    fn default() -> Self {
        Xid::NULL
    }
}

// ---------------------------------------------------------------------------
// Views.

/// A typed view of an undo log page frame (`FIL_PAGE_UNDO_LOG`). The
/// segment header accessors are meaningful on the header page only.
pub struct UndoPage<B> {
    page: B,
}

impl<B: AsRef<[u8]>> UndoPage<B> {
    /// Wraps a whole page.
    pub fn new_checked(page: B) -> Result<Self, DbErr> {
        if page.as_ref().len() != UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(UndoPage { page })
    }

    /// The page bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.page.as_ref()
    }

    fn frame(&self) -> &UndoFrame {
        UndoFrame::of(self.page.as_ref())
    }

    /// `FIL_PAGE_OFFSET`.
    pub fn page_no(&self) -> PageNo {
        self.frame().fil.page_no.get()
    }

    /// `TRX_UNDO_PAGE_TYPE` (raw).
    pub fn undo_type_raw(&self) -> u16 {
        self.frame().page.undo_type.get()
    }

    /// `TRX_UNDO_PAGE_TYPE`.
    pub fn undo_type(&self) -> Result<TrxUndoType, DbErr> {
        TrxUndoType::from_raw(self.undo_type_raw())
    }

    /// `TRX_UNDO_PAGE_START`.
    pub fn page_start(&self) -> usize {
        self.frame().page.start.get() as usize
    }

    /// `TRX_UNDO_PAGE_FREE`.
    pub fn page_free(&self) -> usize {
        self.frame().page.free.get() as usize
    }

    /// `TRX_UNDO_PAGE_NODE`.
    pub fn page_node(&self) -> FlstNode<&[u8]> {
        let s = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE;
        FlstNode::new_checked(&self.page.as_ref()[s..s + FLST_NODE_SIZE])
            .expect("sized")
    }

    /// `TRX_UNDO_STATE` (raw).
    pub fn seg_state_raw(&self) -> u16 {
        self.frame().seg.state.get()
    }

    /// `TRX_UNDO_STATE`.
    pub fn seg_state(&self) -> Result<TrxUndoState, DbErr> {
        TrxUndoState::from_raw(self.seg_state_raw())
    }

    /// `TRX_UNDO_LAST_LOG`.
    pub fn last_log(&self) -> usize {
        self.frame().seg.last_log.get() as usize
    }

    /// `TRX_UNDO_PAGE_LIST`.
    pub fn page_list(&self) -> FlstBase<&[u8]> {
        let s = TRX_UNDO_SEG_HDR + TRX_UNDO_PAGE_LIST;
        FlstBase::new_checked(&self.page.as_ref()[s..s + FLST_BASE_NODE_SIZE])
            .expect("sized")
    }

    /// The undo log header at `offset`.
    pub fn log_header(
        &self,
        offset: usize,
    ) -> Result<UndoLogHeader<&[u8]>, DbErr> {
        UndoLogHeader::new_checked(
            self.page.as_ref().get(offset..).ok_or(DbErr::Corruption)?,
        )
    }

    /// `trx_undo_page_get_start`: start offset of the records of the log
    /// whose header is at `(page_no, offset)`, on this page.
    pub fn get_start(
        &self,
        page_no: PageNo,
        offset: usize,
    ) -> Result<usize, DbErr> {
        if page_no == self.page_no() {
            Ok(self.log_header(offset)?.log_start())
        } else {
            Ok(PAGE_DATA_START)
        }
    }

    /// `trx_undo_page_get_end`.
    pub fn get_end(
        &self,
        page_no: PageNo,
        offset: usize,
    ) -> Result<usize, DbErr> {
        if page_no == self.page_no() {
            let end = self.log_header(offset)?.next_log();
            #[cfg(all(test, innodb_shuttle))]
            let end = if crate::tests::test0shuttle::bug_is_planted(
                crate::read::read0read::shuttle_tests::END_OF_PAGE,
            ) {
                0
            } else {
                end
            };
            if end != 0 {
                return Ok(end);
            }
        }
        Ok(self.page_free())
    }

    /// `trx_undo_page_get_first_rec`.
    pub fn first_rec(
        &self,
        page_no: PageNo,
        offset: usize,
    ) -> Result<Option<usize>, DbErr> {
        let start = self.get_start(page_no, offset)?;
        let end = self.get_end(page_no, offset)?;
        Ok((start != end).then_some(start))
    }

    /// `trx_undo_page_get_last_rec`.
    pub fn last_rec(
        &self,
        page_no: PageNo,
        offset: usize,
    ) -> Result<Option<usize>, DbErr> {
        let start = self.get_start(page_no, offset)?;
        let end = self.get_end(page_no, offset)?;
        if start == end {
            return Ok(None);
        }
        let end = end.checked_sub(2).ok_or(DbErr::Corruption)?;
        Ok(Some(be::u16_at(self.page.as_ref(), end)? as usize))
    }

    /// `trx_undo_page_get_next_rec`.
    pub fn next_rec(
        &self,
        rec: usize,
        page_no: PageNo,
        offset: usize,
    ) -> Result<Option<usize>, DbErr> {
        let end = self.get_end(page_no, offset)?;
        let next = be::u16_at(self.page.as_ref(), rec)? as usize;
        Ok((next != end).then_some(next))
    }

    /// `trx_undo_page_get_prev_rec`.
    pub fn prev_rec(
        &self,
        rec: usize,
        page_no: PageNo,
        offset: usize,
    ) -> Result<Option<usize>, DbErr> {
        let start = self.get_start(page_no, offset)?;
        if start == rec {
            return Ok(None);
        }
        let p = rec.checked_sub(2).ok_or(DbErr::Corruption)?;
        Ok(Some(be::u16_at(self.page.as_ref(), p)? as usize))
    }

    /// The bytes of the record at `rec`: `[rec, next)`.
    pub fn rec(&self, rec: usize) -> Result<&[u8], DbErr> {
        let next = be::u16_at(self.page.as_ref(), rec)? as usize;
        if next <= rec + 4 {
            return Err(DbErr::Corruption);
        }
        self.page.as_ref().get(rec..next).ok_or(DbErr::Corruption)
    }
}

impl<W: PageLog> UndoPage<W> {
    // Logged setters: `mlog_write_ulint(.., MLOG_2BYTES)` where 1.0.6
    // writes the field on its own; the compound operations below log the
    // undo page records of 1.0.6 instead of their field writes.

    pub(crate) fn set_page_start(&mut self, v: usize) {
        set!(self.page, UndoFrame, page.start, v as u16)
    }

    pub(crate) fn set_page_free(&mut self, v: usize) {
        set!(self.page, UndoFrame, page.free, v as u16)
    }

    pub(crate) fn set_seg_state(&mut self, s: TrxUndoState) {
        set!(self.page, UndoFrame, seg.state, s.raw())
    }

    pub(crate) fn set_last_log(&mut self, v: usize) {
        set!(self.page, UndoFrame, seg.last_log, v as u16)
    }

    /// The undo log header at `offset`, for logged modification.
    pub(crate) fn log_header_mut(
        &mut self,
        offset: usize,
    ) -> Result<UndoLogHeader<Sub<&mut W>>, DbErr> {
        if offset + TRX_UNDO_LOG_OLD_HDR_SIZE > UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        UndoLogHeader::new_checked(Sub::new(
            &mut self.page,
            offset,
            UNIV_PAGE_SIZE - offset,
        ))
    }

    /// The raw page, for a compound change (the undo record writers).
    pub(crate) fn page_log(&mut self) -> &mut W {
        &mut self.page
    }

    /// `trx_undo_page_init`: initializes the undo page header (type, start
    /// and free right after it) and sets the FIL page type
    /// (`MLOG_UNDO_INIT`).
    pub(crate) fn init(&mut self, undo_type: TrxUndoType) {
        let t = undo_type.raw() as u32;
        self.page
            .compound(
                MlogType::MLogUndoInit,
                MlogBody::UndoInit { undo_type: t },
                |p| {
                    log0apply::trx_undo_page_init(p, t);
                    Ok(())
                },
            )
            .expect("cannot fail")
    }

    /// `trx_undo_header_create`: creates a new undo log header at
    /// `TRX_UNDO_PAGE_FREE` (old-style size, without XA space) and links it
    /// after the previous last log (`MLOG_UNDO_HDR_CREATE`). Returns its
    /// offset.
    pub(crate) fn header_create(
        &mut self,
        trx_id: u64,
    ) -> Result<usize, DbErr> {
        let free = self.page_free();
        if free + TRX_UNDO_LOG_XA_HDR_SIZE >= UNIV_PAGE_SIZE - 100 {
            return Err(DbErr::Corruption);
        }
        self.page.compound(
            MlogType::MLogUndoHdrCreate,
            MlogBody::UndoHdr { trx_id },
            |p| {
                log0apply::trx_undo_header_create(p, TrxId(trx_id))
                    .map_err(|_| DbErr::Corruption)
            },
        )
    }

    /// `trx_undo_insert_header_reuse`: reinitializes a cached insert undo
    /// header page for a new transaction (`MLOG_UNDO_HDR_REUSE`). Returns
    /// the header offset.
    pub(crate) fn insert_header_reuse(
        &mut self,
        trx_id: u64,
    ) -> Result<usize, DbErr> {
        if self.undo_type_raw() != TRX_UNDO_INSERT {
            return Err(DbErr::Corruption);
        }
        self.page.compound(
            MlogType::MLogUndoHdrReuse,
            MlogBody::UndoHdr { trx_id },
            |p| {
                log0apply::trx_undo_insert_header_reuse(p, TrxId(trx_id))
                    .map_err(|_| DbErr::Corruption)
            },
        )
    }

    /// `trx_undo_header_add_space_for_xid`: moves the record start past the
    /// XA fields of the header at `offset` (only for `trx->support_xa`,
    /// which the 1.0.6 embedded API never sets).
    pub(crate) fn header_add_space_for_xid(
        &mut self,
        offset: usize,
    ) -> Result<(), DbErr> {
        let free = self.page_free();
        if free != offset + TRX_UNDO_LOG_OLD_HDR_SIZE {
            return Err(DbErr::Corruption);
        }
        let new_free =
            free + (TRX_UNDO_LOG_XA_HDR_SIZE - TRX_UNDO_LOG_OLD_HDR_SIZE);
        self.set_page_start(new_free);
        self.set_page_free(new_free);
        self.log_header_mut(offset)?.set_log_start(new_free);
        Ok(())
    }

    /// `trx_undo_discard_latest_update_undo`: drops the last (empty) log of
    /// a single-page update undo segment and marks the segment cached
    /// (`MLOG_UNDO_HDR_DISCARD`).
    pub(crate) fn discard_latest_update_undo(&mut self) -> Result<(), DbErr> {
        let free = self.last_log();
        let prev = self.log_header(free)?.prev_log();
        if prev != 0 {
            self.log_header(prev)?;
        }
        self.page.compound(
            MlogType::MLogUndoHdrDiscard,
            MlogBody::Empty,
            |p| {
                log0apply::trx_undo_discard_latest_update_undo(p)
                    .map_err(|_| DbErr::Corruption)
            },
        )
    }
}

/// A typed view of an undo log header: a slice starting at the header, at
/// least `TRX_UNDO_LOG_OLD_HDR_SIZE` bytes (the XA accessors need
/// `TRX_UNDO_LOG_XA_HDR_SIZE`).
pub struct UndoLogHeader<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> UndoLogHeader<B> {
    /// Wraps a slice that starts at the header.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < TRX_UNDO_LOG_OLD_HDR_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(UndoLogHeader { buf })
    }

    fn log(&self) -> &UlogHeader {
        UlogHeader::of(self.buf.as_ref())
    }

    /// `TRX_UNDO_TRX_ID`.
    pub fn trx_id(&self) -> u64 {
        self.log().trx_id.get()
    }

    /// `TRX_UNDO_TRX_NO`.
    pub fn trx_no(&self) -> u64 {
        self.log().trx_no.get()
    }

    /// `TRX_UNDO_DEL_MARKS`.
    pub fn del_marks(&self) -> bool {
        self.log().del_marks.get() != 0
    }

    /// `TRX_UNDO_LOG_START`.
    pub fn log_start(&self) -> usize {
        self.log().log_start.get() as usize
    }

    /// `TRX_UNDO_XID_EXISTS`.
    pub fn xid_exists(&self) -> bool {
        self.log().xid_exists != 0
    }

    /// `TRX_UNDO_DICT_TRANS`.
    pub fn dict_trans(&self) -> bool {
        self.log().dict_trans != 0
    }

    /// `TRX_UNDO_TABLE_ID`.
    pub fn table_id(&self) -> u64 {
        self.log().table_id.get()
    }

    /// `TRX_UNDO_NEXT_LOG`.
    pub fn next_log(&self) -> usize {
        self.log().next_log.get() as usize
    }

    /// `TRX_UNDO_PREV_LOG`.
    pub fn prev_log(&self) -> usize {
        self.log().prev_log.get() as usize
    }

    /// `TRX_UNDO_HISTORY_NODE`.
    pub fn history_node(&self) -> FlstNode<&[u8]> {
        FlstNode::new_checked(
            &self.buf.as_ref()[TRX_UNDO_HISTORY_NODE
                ..TRX_UNDO_HISTORY_NODE + FLST_NODE_SIZE],
        )
        .expect("sized")
    }

    /// `trx_undo_read_xid`.
    pub fn xid(&self) -> Result<Xid, DbErr> {
        let (h, _) = UlogXaHeader::ref_from_prefix(self.buf.as_ref())
            .map_err(|_| DbErr::Corruption)?;
        Ok(Xid {
            format_id: h.format.get() as i32,
            gtrid_length: h.trid_len.get() as i32,
            bqual_length: h.bqual_len.get() as i32,
            data: h.xid,
        })
    }
}

impl<W: PageWrite> UndoLogHeader<W> {
    // Logged setters (`mlog_write_ulint` / `mlog_write_dulint` /
    // `mlog_write_string`).

    pub(crate) fn set_trx_id(&mut self, v: u64) {
        set!(self.buf, UlogHeader, trx_id, v)
    }

    pub(crate) fn set_trx_no(&mut self, v: u64) {
        set!(self.buf, UlogHeader, trx_no, v)
    }

    pub(crate) fn set_del_marks(&mut self, v: bool) {
        set!(self.buf, UlogHeader, del_marks, v as u16)
    }

    pub(crate) fn set_log_start(&mut self, v: usize) {
        set!(self.buf, UlogHeader, log_start, v as u16)
    }

    pub(crate) fn set_xid_exists(&mut self, v: bool) {
        set!(self.buf, UlogHeader, xid_exists, v as u8)
    }

    pub(crate) fn set_dict_trans(&mut self, v: bool) {
        set!(self.buf, UlogHeader, dict_trans, v as u8)
    }

    pub(crate) fn set_table_id(&mut self, v: u64) {
        set!(self.buf, UlogHeader, table_id, v)
    }

    pub(crate) fn set_next_log(&mut self, v: usize) {
        set!(self.buf, UlogHeader, next_log, v as u16)
    }

    pub(crate) fn set_prev_log(&mut self, v: usize) {
        set!(self.buf, UlogHeader, prev_log, v as u16)
    }

    /// `trx_undo_write_xid`.
    pub(crate) fn write_xid(&mut self, xid: &Xid) -> Result<(), DbErr> {
        if self.buf.as_ref().len() < TRX_UNDO_XA_XID + XIDDATASIZE {
            return Err(DbErr::Corruption);
        }
        set!(self.buf, UlogXaHeader, format, xid.format_id as u32);
        set!(self.buf, UlogXaHeader, trid_len, xid.gtrid_length as u32);
        set!(self.buf, UlogXaHeader, bqual_len, xid.bqual_length as u32);
        self.buf.write_bytes(TRX_UNDO_XA_XID, &xid.data);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Page access.

/// `trx_undo_page_get`: the undo page `page_no` of `space`.
pub async fn undo_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
) -> Result<UndoPage<&[u8]>, DbErr> {
    UndoPage::new_checked(io.page(space, page_no).await?)
}

/// The undo page `page_no` of `space`, for modification.
pub async fn undo_page_mut<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
) -> Result<UndoPage<MtrPage<'_>>, DbErr> {
    UndoPage::new_checked(io.page_mut(space, page_no).await?)
}

/// The file address of the segment page list base on header page
/// `hdr_page_no`.
pub(crate) fn page_list_addr(hdr_page_no: PageNo) -> FilAddr {
    FilAddr::new(hdr_page_no, TRX_UNDO_SEG_HDR + TRX_UNDO_PAGE_LIST)
}

/// The file address of the page list node of page `page_no`.
fn page_node_addr(page_no: PageNo) -> FilAddr {
    FilAddr::new(page_no, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE)
}

/// The segment's fseg header on header page `hdr_page_no`.
pub(crate) fn fseg_hdr(hdr_page_no: PageNo) -> FsegHeaderRef {
    FsegHeaderRef {
        page_no: hdr_page_no,
        off: TRX_UNDO_SEG_HDR + TRX_UNDO_FSEG_HEADER,
    }
}

/// An undo record position: page number and byte offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UndoRecPos {
    /// Page number.
    pub page_no: PageNo,
    /// Byte offset of the record on the page.
    pub offset: usize,
}

/// `trx_undo_get_prev_rec`: the record before `rec` in the log whose header
/// is at `(hdr_page_no, hdr_offset)`, possibly on the previous page.
pub async fn trx_undo_get_prev_rec<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    rec: UndoRecPos,
    hdr_page_no: PageNo,
    hdr_offset: usize,
) -> Result<Option<UndoRecPos>, DbErr> {
    let p = undo_page(io, space, rec.page_no).await?;
    if let Some(off) = p.prev_rec(rec.offset, hdr_page_no, hdr_offset)? {
        return Ok(Some(UndoRecPos { page_no: rec.page_no, offset: off }));
    }
    let prev = p.page_node().prev().page_no;
    if prev == FILL_NULL {
        return Ok(None);
    }
    let p = undo_page(io, space, prev).await?;
    Ok(p.last_rec(hdr_page_no, hdr_offset)?
        .map(|offset| UndoRecPos { page_no: prev, offset }))
}

/// `trx_undo_get_next_rec_from_next_page`.
async fn next_rec_from_next_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
    hdr_page_no: PageNo,
    hdr_offset: usize,
) -> Result<Option<UndoRecPos>, DbErr> {
    let p = undo_page(io, space, page_no).await?;
    if hdr_page_no == page_no && p.log_header(hdr_offset)?.next_log() != 0 {
        return Ok(None);
    }
    let next = p.page_node().next().page_no;
    if next == FILL_NULL {
        return Ok(None);
    }
    let p = undo_page(io, space, next).await?;
    Ok(p.first_rec(hdr_page_no, hdr_offset)?
        .map(|offset| UndoRecPos { page_no: next, offset }))
}

/// `trx_undo_get_next_rec`.
pub async fn trx_undo_get_next_rec<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    rec: UndoRecPos,
    hdr_page_no: PageNo,
    hdr_offset: usize,
) -> Result<Option<UndoRecPos>, DbErr> {
    let p = undo_page(io, space, rec.page_no).await?;
    if let Some(off) = p.next_rec(rec.offset, hdr_page_no, hdr_offset)? {
        return Ok(Some(UndoRecPos { page_no: rec.page_no, offset: off }));
    }
    next_rec_from_next_page(io, space, rec.page_no, hdr_page_no, hdr_offset)
        .await
}

/// `trx_undo_get_first_rec`.
pub async fn trx_undo_get_first_rec<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr_page_no: PageNo,
    hdr_offset: usize,
) -> Result<Option<UndoRecPos>, DbErr> {
    let p = undo_page(io, space, hdr_page_no).await?;
    if let Some(offset) = p.first_rec(hdr_page_no, hdr_offset)? {
        return Ok(Some(UndoRecPos { page_no: hdr_page_no, offset }));
    }
    next_rec_from_next_page(io, space, hdr_page_no, hdr_page_no, hdr_offset)
        .await
}

/// A copy of the record at `pos` (`trx_undo_rec_copy`).
pub async fn trx_undo_rec_copy<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    pos: UndoRecPos,
) -> Result<Vec<u8>, DbErr> {
    Ok(undo_page(io, space, pos.page_no).await?.rec(pos.offset)?.to_vec())
}

// ---------------------------------------------------------------------------
// The memory object.

/// An undo log memory object (`trx_undo_t`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrxUndo {
    /// Slot index within the rollback segment.
    pub id: usize,
    /// Insert or update.
    pub undo_type: TrxUndoType,
    /// State of the segment.
    pub state: TrxUndoState,
    /// Update undo: the transaction may have delete marked records or
    /// updated an externally stored field, so purge must look at it.
    pub del_marks: bool,
    /// The transaction the log belongs to.
    pub trx_id: u64,
    /// XA identifier.
    pub xid: Xid,
    /// The log is of a dictionary operation.
    pub dict_operation: bool,
    /// Table id of a dictionary operation (`TRX_DICT_OP_TABLE`).
    pub table_id: u64,
    /// Rollback segment id.
    pub rseg_id: usize,
    /// Space of the segment.
    pub space: SpaceId,
    /// Header page.
    pub hdr_page_no: PageNo,
    /// Header offset on the header page.
    pub hdr_offset: usize,
    /// Last page of the segment.
    pub last_page_no: PageNo,
    /// Pages in the segment.
    pub size: u32,
    /// No records written yet (or all were rolled back / truncated).
    pub empty: bool,
    /// Page of the latest record.
    pub top_page_no: PageNo,
    /// Offset of the latest record.
    pub top_offset: usize,
    /// Undo number of the latest record.
    pub top_undo_no: u64,
}

impl TrxUndo {
    /// `trx_undo_mem_create`.
    pub fn new(
        rseg: &TrxRseg,
        id: usize,
        undo_type: TrxUndoType,
        trx_id: u64,
        xid: Xid,
        page_no: PageNo,
        offset: usize,
    ) -> Self {
        assert!(id < TRX_RSEG_N_SLOTS, "undo->id is {id}");
        TrxUndo {
            id,
            undo_type,
            state: TrxUndoState::Active,
            del_marks: false,
            trx_id,
            xid,
            dict_operation: false,
            table_id: 0,
            rseg_id: rseg.id,
            space: rseg.space,
            hdr_page_no: page_no,
            hdr_offset: offset,
            last_page_no: page_no,
            size: 1,
            empty: true,
            top_page_no: page_no,
            top_offset: 0,
            top_undo_no: 0,
        }
    }

    /// `trx_undo_mem_init_for_reuse`.
    pub fn init_for_reuse(&mut self, trx_id: u64, xid: Xid, offset: usize) {
        self.state = TrxUndoState::Active;
        self.del_marks = false;
        self.trx_id = trx_id;
        self.xid = xid;
        self.dict_operation = false;
        self.hdr_offset = offset;
        self.empty = true;
    }

    /// The roll pointer of the record at `(page_no, offset)` of this log.
    pub fn roll_ptr(&self, page_no: PageNo, offset: usize) -> RollPtr {
        RollPtr::new(
            self.undo_type == TrxUndoType::Insert,
            self.rseg_id as u8,
            page_no,
            offset as u16,
        )
    }
}

/// `trx_undo_mem_create_at_db_start`: builds the memory object of the
/// segment in slot `id` (header page `page_no`) from the file.
pub async fn trx_undo_mem_create_at_db_start<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &TrxRseg,
    id: usize,
    page_no: PageNo,
) -> Result<TrxUndo, DbErr> {
    if id >= TRX_RSEG_N_SLOTS {
        return Err(DbErr::Corruption);
    }
    let space = rseg.space;
    let (
        undo_type,
        state,
        offset,
        trx_id,
        xid,
        dict_trans,
        table_id,
        size,
        last_addr,
    ) = {
        let p = undo_page(io, space, page_no).await?;
        let undo_type = p.undo_type()?;
        let state = p.seg_state()?;
        let offset = p.last_log();
        let h = p.log_header(offset)?;
        let xid = if h.xid_exists() { h.xid()? } else { Xid::NULL };
        (
            undo_type,
            state,
            offset,
            h.trx_id(),
            xid,
            h.dict_trans(),
            h.table_id(),
            p.page_list().len(),
            p.page_list().last(),
        )
    };
    let mut undo =
        TrxUndo::new(rseg, id, undo_type, trx_id, xid, page_no, offset);
    undo.dict_operation = dict_trans;
    undo.table_id = table_id;
    undo.state = state;
    undo.size = size;
    // A segment being freed has an inconsistent page list.
    if state != TrxUndoState::ToFree {
        undo.last_page_no = last_addr.page_no;
        undo.top_page_no = last_addr.page_no;
        let last = undo_page(io, space, undo.last_page_no).await?;
        match last.last_rec(page_no, offset)? {
            None => undo.empty = true,
            Some(rec) => {
                undo.empty = false;
                undo.top_offset = rec;
                undo.top_undo_no = trx_undo_rec_get_undo_no(last.rec(rec)?)?;
            }
        }
    }
    Ok(undo)
}

// ---------------------------------------------------------------------------
// Creation, reuse, growth and freeing.

/// `trx_undo_seg_create`: creates a new undo log segment in a free slot of
/// the rollback segment, with its header page initialized (page header,
/// segment header, page list holding the header page) but no log header
/// yet. Returns `(slot, header page)`.
pub async fn trx_undo_seg_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &TrxRseg,
    undo_type: TrxUndoType,
) -> Result<(usize, PageNo), DbErr> {
    let space = rseg.space;
    let slot = {
        let h = RsegHeader::new_checked(io.page(space, rseg.page_no).await?)?;
        (0..TRX_RSEG_N_SLOTS).find(|&i| h.undo_slot(i) == FILL_NULL)
    };
    let Some(slot) = slot else {
        tracing::warn!(
            "cannot find a free slot for an undo log; too many active \
             transactions running concurrently?"
        );
        return Err(DbErr::TooManyConcurrentTrxs);
    };
    let (ok, n_reserved) =
        fsp_reserve_free_extents(io, space, 2, AllocType::Undo).await?;
    if !ok {
        return Err(DbErr::OutOfFileSpace);
    }
    let res = fseg_create_general(
        io,
        space,
        0,
        TRX_UNDO_SEG_HDR + TRX_UNDO_FSEG_HEADER,
        true,
    )
    .await;
    io.release_free_extents(space, n_reserved);
    let Some(page_no) = res? else {
        return Err(DbErr::OutOfFileSpace);
    };
    {
        let mut p = undo_page_mut(io, space, page_no).await?;
        p.init(undo_type);
        p.set_page_free(TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE);
        p.set_last_log(0);
    }
    flst_init(io, space, page_list_addr(page_no)).await?;
    flst_add_last(io, space, page_list_addr(page_no), page_node_addr(page_no))
        .await?;
    RsegHeader::new_checked(io.page_mut(space, rseg.page_no).await?)?
        .set_undo_slot(slot, page_no);
    Ok((slot, page_no))
}

/// `trx_undo_add_page`: adds a page to the segment of `undo`. Returns the
/// page number, or `FIL_NULL` if the rollback segment is at its maximum
/// size or the space is full.
pub async fn trx_undo_add_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &mut TrxUndo,
) -> Result<PageNo, DbErr> {
    if rseg.curr_size == rseg.max_size {
        return Ok(FILL_NULL);
    }
    let space = undo.space;
    fsp_lock_space(io, space).await?;
    let header = fseg_hdr(undo.hdr_page_no);
    let inode = fseg_inode_get(io, space, header).await?;
    fsp_note_segments(io, space, &[inode], undo.top_page_no + 1, 1).await?;
    let (ok, n_reserved) =
        fsp_reserve_free_extents(io, space, 1, AllocType::Undo).await?;
    if !ok {
        return Ok(FILL_NULL);
    }
    let res = fseg_alloc_free_page_general(
        io,
        space,
        header,
        undo.top_page_no + 1,
        Direction::FspUp,
        true,
    )
    .await;
    io.release_free_extents(space, n_reserved);
    let page_no = res?;
    if page_no == FILL_NULL {
        return Ok(FILL_NULL);
    }
    undo.last_page_no = page_no;
    undo_page_mut(io, space, page_no).await?.init(undo.undo_type);
    flst_add_last(
        io,
        space,
        page_list_addr(undo.hdr_page_no),
        page_node_addr(page_no),
    )
    .await?;
    undo.size += 1;
    rseg.curr_size += 1;
    Ok(page_no)
}

/// `trx_undo_free_page`: frees `page_no` (not the header page) of the
/// segment whose header page is `hdr_page_no`. If the log is in the
/// history list, the history size of the rollback segment is decremented.
/// Returns the last page of the remaining page list.
pub async fn trx_undo_free_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    in_history: bool,
    hdr_page_no: PageNo,
    page_no: PageNo,
) -> Result<PageNo, DbErr> {
    if hdr_page_no == page_no {
        return Err(DbErr::Corruption);
    }
    let space = rseg.space;
    flst_remove(
        io,
        space,
        page_list_addr(hdr_page_no),
        page_node_addr(page_no),
    )
    .await?;
    fseg_free_page(io, space, fseg_hdr(hdr_page_no), page_no).await?;
    let last = flst_get_last(io, space, page_list_addr(hdr_page_no)).await?;
    rseg.curr_size -= 1;
    if in_history {
        let mut h =
            RsegHeader::new_checked(io.page_mut(space, rseg.page_no).await?)?;
        let n = h.history_size();
        if n == 0 {
            return Err(DbErr::Corruption);
        }
        h.set_history_size(n - 1);
    }
    Ok(last.page_no)
}

/// `trx_undo_free_page_in_rollback`.
async fn free_page_in_rollback<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &mut TrxUndo,
    page_no: PageNo,
) -> Result<(), DbErr> {
    undo.last_page_no =
        trx_undo_free_page(io, rseg, false, undo.hdr_page_no, page_no).await?;
    undo.size -= 1;
    Ok(())
}

/// `trx_undo_truncate_end`: removes the records with undo number `>=
/// limit` from the end of the log (rollback), freeing emptied pages.
pub async fn trx_undo_truncate_end<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &mut TrxUndo,
    limit: u64,
) -> Result<(), DbErr> {
    let space = undo.space;
    loop {
        let last_page_no = undo.last_page_no;
        let mut trunc_here = None;
        let p = undo_page(io, space, last_page_no).await?;
        let mut rec = p.last_rec(undo.hdr_page_no, undo.hdr_offset)?;
        let free_page = loop {
            let Some(r) = rec else {
                if last_page_no == undo.hdr_page_no {
                    break false;
                }
                break true;
            };
            if trx_undo_rec_get_undo_no(p.rec(r)?)? >= limit {
                trunc_here = Some(r);
            } else {
                break false;
            }
            rec = p.prev_rec(r, undo.hdr_page_no, undo.hdr_offset)?;
        };
        if free_page {
            free_page_in_rollback(io, rseg, undo, last_page_no).await?;
            continue;
        }
        if let Some(t) = trunc_here {
            undo_page_mut(io, space, last_page_no).await?.set_page_free(t);
        }
        return Ok(());
    }
}

/// `trx_undo_truncate_start`: frees the pages at the start of the log
/// (purge) whose records all have undo numbers `< limit`. The header page
/// is not freed but emptied of this log's records.
pub async fn trx_undo_truncate_start<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    hdr_page_no: PageNo,
    hdr_offset: usize,
    limit: u64,
) -> Result<(), DbErr> {
    if limit == 0 {
        return Ok(());
    }
    let space = rseg.space;
    loop {
        let Some(rec) =
            trx_undo_get_first_rec(io, space, hdr_page_no, hdr_offset).await?
        else {
            return Ok(());
        };
        let p = undo_page(io, space, rec.page_no).await?;
        let last =
            p.last_rec(hdr_page_no, hdr_offset)?.ok_or(DbErr::Corruption)?;
        if trx_undo_rec_get_undo_no(p.rec(last)?)? >= limit {
            return Ok(());
        }
        if rec.page_no == hdr_page_no {
            // trx_undo_empty_header_page
            let end = p.get_end(hdr_page_no, hdr_offset)?;
            undo_page_mut(io, space, hdr_page_no)
                .await?
                .log_header_mut(hdr_offset)?
                .set_log_start(end);
        } else {
            trx_undo_free_page(io, rseg, true, hdr_page_no, rec.page_no)
                .await?;
        }
    }
}

/// One step of `trx_undo_seg_free`: frees a part of an undo log segment that
/// is not in the history list. Call repeatedly, each time in a new
/// mini-transaction, until it returns `true`. The last step frees the header
/// page and clears the rollback segment slot, so after a crash before it the
/// next start finds the segment and frees the rest.
pub async fn trx_undo_seg_free_step<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &TrxRseg,
    undo: &TrxUndo,
) -> Result<bool, DbErr> {
    let finished =
        fseg_free_step(io, undo.space, fseg_hdr(undo.hdr_page_no)).await?;
    if finished {
        RsegHeader::new_checked(io.page_mut(rseg.space, rseg.page_no).await?)?
            .set_undo_slot(undo.id, FILL_NULL);
    }
    Ok(finished)
}

/// `trx_undo_create`: creates a new undo log segment with one log for
/// `trx_id`.
pub async fn trx_undo_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo_type: TrxUndoType,
    trx_id: u64,
    xid: Xid,
    support_xa: bool,
) -> Result<TrxUndo, DbErr> {
    if rseg.curr_size == rseg.max_size {
        return Err(DbErr::OutOfFileSpace);
    }
    rseg.curr_size += 1;
    let (id, page_no) = match trx_undo_seg_create(io, rseg, undo_type).await {
        Ok(v) => v,
        Err(e) => {
            rseg.curr_size -= 1;
            return Err(e);
        }
    };
    let offset = {
        let mut p = undo_page_mut(io, rseg.space, page_no).await?;
        let offset = p.header_create(trx_id)?;
        if support_xa {
            p.header_add_space_for_xid(offset)?;
        }
        offset
    };
    Ok(TrxUndo::new(rseg, id, undo_type, trx_id, xid, page_no, offset))
}

/// `trx_undo_reuse_cached`: takes a cached segment of `undo_type` from the
/// rollback segment and starts a new log in it, or returns `None` if there
/// is none.
pub async fn trx_undo_reuse_cached<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo_type: TrxUndoType,
    trx_id: u64,
    xid: Xid,
    support_xa: bool,
) -> Result<Option<TrxUndo>, DbErr> {
    let cached = match undo_type {
        TrxUndoType::Insert => &mut rseg.insert_undo_cached,
        TrxUndoType::Update => &mut rseg.update_undo_cached,
    };
    let Some(undo) = cached.first() else {
        return Ok(None);
    };
    if undo.size != 1 || undo.id >= TRX_RSEG_N_SLOTS {
        return Err(DbErr::Corruption);
    }
    // If the page can't be read, the segment stays.
    let p = undo_page_mut(io, undo.space, undo.hdr_page_no).await?;
    trx_undo_start_cached(p, cached, undo_type, trx_id, xid, support_xa)
        .map(Some)
}

/// Starts a new log in the first segment of `cached`, whose header page is
/// `p`, and takes it from there.
pub(crate) fn trx_undo_start_cached(
    mut p: UndoPage<MtrPage<'_>>,
    cached: &mut Vec<TrxUndo>,
    undo_type: TrxUndoType,
    trx_id: u64,
    xid: Xid,
    support_xa: bool,
) -> Result<TrxUndo, DbErr> {
    let offset = match undo_type {
        TrxUndoType::Insert => p.insert_header_reuse(trx_id)?,
        TrxUndoType::Update => {
            if p.undo_type_raw() != TRX_UNDO_UPDATE {
                return Err(DbErr::Corruption);
            }
            p.header_create(trx_id)?
        }
    };
    if support_xa {
        p.header_add_space_for_xid(offset)?;
    }
    #[cfg(all(test, innodb_shuttle))]
    if crate::tests::test0shuttle::bug_is_planted(
        crate::row::row0shuttle_tests::SEGMENT_KEPT,
    ) {
        let copy = cached[0].clone();
        cached.push(copy);
    }
    let mut undo = cached.remove(0);
    undo.init_for_reuse(trx_id, xid, offset);
    Ok(undo)
}

/// `trx_undo_mark_as_dict_operation`: marks the log header as a dictionary
/// operation; `table_id` is 0 for index operations (the table is not
/// dropped on recovery).
pub async fn trx_undo_mark_as_dict_operation<IO: FspIo + ?Sized>(
    io: &mut IO,
    undo: &mut TrxUndo,
    table_id: u64,
) -> Result<(), DbErr> {
    undo.table_id = table_id;
    let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no).await?;
    let mut h = p.log_header_mut(undo.hdr_offset)?;
    h.set_dict_trans(true);
    h.set_table_id(table_id);
    undo.dict_operation = true;
    Ok(())
}

/// Whether the segment of `undo` is kept for the next transaction when this
/// one ends. `p` is its header page.
pub(crate) fn trx_undo_will_be_cached<B: AsRef<[u8]>>(
    p: &UndoPage<B>,
    rseg: &TrxRseg,
    undo: &TrxUndo,
) -> bool {
    undo.size == 1
        && p.page_free() < TRX_UNDO_PAGE_REUSE_LIMIT
        && rseg.update_undo_list.len() < 500
        && rseg.insert_undo_list.len() < 500
}

/// `trx_undo_set_state_at_finish`: sets the segment state at commit or
/// rollback: a small single-page log is cached (while fewer than 500 logs
/// of each kind are in use), otherwise insert undo becomes `TO_FREE` and
/// update undo `TO_PURGE`. Returns the new state.
///
/// 1.0.6 makes a small update undo log `TO_FREE` too when it isn't cached.
/// Purge frees only `TO_PURGE`, so that its page was lost.
pub async fn trx_undo_set_state_at_finish<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &TrxRseg,
    undo: &mut TrxUndo,
) -> Result<TrxUndoState, DbErr> {
    if undo.id >= TRX_RSEG_N_SLOTS {
        return Err(DbErr::Corruption);
    }
    let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no).await?;
    let state = if trx_undo_will_be_cached(&p, rseg, undo) {
        TrxUndoState::Cached
    } else if undo.undo_type == TrxUndoType::Insert {
        TrxUndoState::ToFree
    } else {
        TrxUndoState::ToPurge
    };
    undo.state = state;
    p.set_seg_state(state);
    Ok(state)
}

/// `trx_undo_set_state_at_prepare`: marks the segment prepared and writes
/// the XID into the last log header. Like 1.0.6, the XID is written even if
/// the header has no XA space (`support_xa` off), over the first record
/// bytes.
pub async fn trx_undo_set_state_at_prepare<IO: FspIo + ?Sized>(
    io: &mut IO,
    undo: &mut TrxUndo,
    xid: Xid,
) -> Result<(), DbErr> {
    if undo.id >= TRX_RSEG_N_SLOTS {
        return Err(DbErr::Corruption);
    }
    undo.state = TrxUndoState::Prepared;
    undo.xid = xid;
    let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no).await?;
    p.set_seg_state(TrxUndoState::Prepared);
    let offset = p.last_log();
    let mut h = p.log_header_mut(offset)?;
    h.set_xid_exists(true);
    h.write_xid(&xid)
}

/// Marks a prepared segment active again, before its transaction is rolled
/// back. 1.0.6 has nothing like it; later versions do the same
/// (`trx_undo_set_state_at_prepare` with `rollback`).
pub(crate) async fn trx_undo_set_active<IO: FspIo + ?Sized>(
    io: &mut IO,
    undo: &mut TrxUndo,
) -> Result<(), DbErr> {
    let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no).await?;
    p.set_seg_state(TrxUndoState::Active);
    undo.state = TrxUndoState::Active;
    Ok(())
}

/// Writes one undo record with `write` into `page`, which is `page_no` of
/// `undo`, and assigns it undo number `*undo_no`, which is then incremented.
/// `None` if it does not fit: then the caller has to erase the end of the
/// page.
pub(crate) fn trx_undo_write(
    page: &mut MtrPage<'_>,
    undo: &mut TrxUndo,
    page_no: PageNo,
    undo_no: &mut u64,
    write: &mut impl FnMut(&mut [u8], u64) -> Result<Option<usize>, DbErr>,
) -> Result<Option<RollPtr>, DbErr> {
    let no = *undo_no;
    // trx_undo_page_report_*: the record bytes and the page header are
    // written directly and described by one MLOG_UNDO_INSERT
    // (trx_undof_page_add_undo_rec_log).
    let r = page.compound_with(|frame| {
        let first_free = UndoFrame::of(frame).page.free.get() as usize;
        match write(frame, no)? {
            Some(offset) => {
                let end = UndoFrame::of(frame).page.free.get() as usize;
                if offset != first_free || end < first_free + 4 {
                    return Err(DbErr::Corruption);
                }
                let data = frame[first_free + 2..end - 2].to_vec();
                Ok((
                    Some(offset),
                    Some((
                        MlogType::MLogUndoInsert,
                        MlogBody::UndoInsert { data },
                    )),
                ))
            }
            None => Ok((None, None)),
        }
    })?;
    let Some(offset) = r else { return Ok(None) };
    undo.empty = false;
    undo.top_page_no = page_no;
    undo.top_offset = offset;
    undo.top_undo_no = no;
    *undo_no += 1;
    Ok(Some(undo.roll_ptr(page_no, offset)))
}

/// The core of `trx_undo_report_row_operation`: writes one undo record
/// into `undo` with `write`, adding a page to the log if it doesn't fit, and
/// assigns it undo number `*undo_no`, which is then incremented. `write`
/// is called with the page frame and the undo number and returns the
/// record offset, or `None` if the record does not fit (the page end is
/// then erased, as in 1.0.6). Returns the roll pointer of the record.
pub async fn trx_undo_report<IO, W>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &mut TrxUndo,
    undo_no: &mut u64,
    mut write: W,
) -> Result<RollPtr, DbErr>
where
    IO: FspIo + ?Sized,
    W: FnMut(&mut [u8], u64) -> Result<Option<usize>, DbErr> + Send,
{
    let mut page_no = undo.last_page_no;
    let mut added = false;
    loop {
        let mut page = io.page_mut(undo.space, page_no).await?;
        let r = trx_undo_write(&mut page, undo, page_no, undo_no, &mut write)?;
        if let Some(roll_ptr) = r {
            return Ok(roll_ptr);
        }
        page.compound_with(|frame| {
            trx_undo_erase_page_end(frame)?;
            Ok(((), Some((MlogType::MLogUndoEraseEnd, MlogBody::Empty))))
        })?;
        if page_no != undo.last_page_no {
            return Err(DbErr::Corruption);
        }
        // 1.0.6 adds pages until the tablespace is full. The empty page must
        // not stay: after a crash, the log would count as empty.
        if added {
            Box::pin(free_page_in_rollback(io, rseg, undo, page_no)).await?;
            return Err(DbErr::TooBigRecord);
        }
        added = true;
        // Boxed, because each undo record allocates this future.
        page_no = Box::pin(trx_undo_add_page(io, rseg, undo)).await?;
        if page_no == FILL_NULL {
            return Err(DbErr::OutOfFileSpace);
        }
    }
}

/// Number of pages in the segment page list of header page `hdr_page_no`.
pub async fn trx_undo_seg_n_pages<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr_page_no: PageNo,
) -> Result<u32, DbErr> {
    flst_get_len(io, space, page_list_addr(hdr_page_no)).await
}

/// The pages of the segment page list of header page `hdr_page_no`, in
/// list order.
pub async fn trx_undo_seg_pages<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr_page_no: PageNo,
) -> Result<Vec<PageNo>, DbErr> {
    let n = flst_get_len(io, space, page_list_addr(hdr_page_no)).await?;
    let mut out = Vec::with_capacity(n as usize);
    let mut addr =
        flst_get_first(io, space, page_list_addr(hdr_page_no)).await?;
    while !addr.is_null() {
        if out.len() > n as usize {
            return Err(DbErr::Corruption);
        }
        out.push(addr.page_no);
        addr = flst_get_next_addr(io, space, addr).await?;
    }
    Ok(out)
}
