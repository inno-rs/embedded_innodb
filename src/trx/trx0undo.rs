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
//! INTERIM(P4): every write is a raw, unlogged write through the page
//! frame (resolved Q14). The redo records 1.0.6 writes for them
//! (`MLOG_UNDO_INIT`, `MLOG_UNDO_HDR_CREATE`, `MLOG_UNDO_HDR_REUSE`,
//! `MLOG_UNDO_HDR_DISCARD`, `MLOG_UNDO_INSERT`, `MLOG_UNDO_ERASE_END`, and
//! `MLOG_2BYTES`/`MLOG_4BYTES` for the field writes) come with `MtrPage`.

use crate::fut::fut0fut::{SyncPages, ready};
use crate::{
    fil::fil0types::{FIL_PAGE_OFFSET, FIL_PAGE_TYPE, FILL_NULL, FilPageType},
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, fseg_alloc_free_page_general, fseg_create_general,
            fseg_free_page, fseg_free_step, fsp_reserve_free_extents,
        },
        fsp0io::FspIo,
        fsp0types::{AllocType, Direction, FSEG_HEADER_SIZE},
    },
    fut::fut0lst::{
        FLST_BASE_NODE_SIZE, FLST_NODE_SIZE, FilAddr, FlstBase, FlstNode,
        flst_add_last, flst_get_first, flst_get_last, flst_get_len,
        flst_get_next_addr, flst_init, flst_remove,
    },
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::page0types::be,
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

    fn u16(&self, off: usize) -> u16 {
        be::u16_at(self.page.as_ref(), off).expect("sized")
    }

    /// `FIL_PAGE_OFFSET`.
    pub fn page_no(&self) -> PageNo {
        be::u32_at(self.page.as_ref(), FIL_PAGE_OFFSET).expect("sized")
    }

    /// `TRX_UNDO_PAGE_TYPE` (raw).
    pub fn undo_type_raw(&self) -> u16 {
        self.u16(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_TYPE)
    }

    /// `TRX_UNDO_PAGE_TYPE`.
    pub fn undo_type(&self) -> Result<TrxUndoType, DbErr> {
        TrxUndoType::from_raw(self.undo_type_raw())
    }

    /// `TRX_UNDO_PAGE_START`.
    pub fn page_start(&self) -> usize {
        self.u16(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START) as usize
    }

    /// `TRX_UNDO_PAGE_FREE`.
    pub fn page_free(&self) -> usize {
        self.u16(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE) as usize
    }

    /// `TRX_UNDO_PAGE_NODE`.
    pub fn page_node(&self) -> FlstNode<&[u8]> {
        let s = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE;
        FlstNode::new_checked(&self.page.as_ref()[s..s + FLST_NODE_SIZE])
            .expect("sized")
    }

    /// `TRX_UNDO_STATE` (raw).
    pub fn seg_state_raw(&self) -> u16 {
        self.u16(TRX_UNDO_SEG_HDR + TRX_UNDO_STATE)
    }

    /// `TRX_UNDO_STATE`.
    pub fn seg_state(&self) -> Result<TrxUndoState, DbErr> {
        TrxUndoState::from_raw(self.seg_state_raw())
    }

    /// `TRX_UNDO_LAST_LOG`.
    pub fn last_log(&self) -> usize {
        self.u16(TRX_UNDO_SEG_HDR + TRX_UNDO_LAST_LOG) as usize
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
            Ok(be::u16_at(self.page.as_ref(), offset + TRX_UNDO_LOG_START)?
                as usize)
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
            let end =
                be::u16_at(self.page.as_ref(), offset + TRX_UNDO_NEXT_LOG)?;
            if end != 0 {
                return Ok(end as usize);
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

impl<B: AsRef<[u8]> + AsMut<[u8]>> UndoPage<B> {
    // INTERIM(P4): raw, unlogged setters.

    fn set_u16(&mut self, off: usize, v: usize) {
        be::set_u16(self.page.as_mut(), off, v as u16).expect("sized")
    }

    /// The page bytes, mutably.
    pub(crate) fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.page.as_mut()
    }

    pub(crate) fn set_page_start(&mut self, v: usize) {
        self.set_u16(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START, v)
    }

    pub(crate) fn set_page_free(&mut self, v: usize) {
        self.set_u16(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE, v)
    }

    pub(crate) fn set_seg_state(&mut self, s: TrxUndoState) {
        self.set_u16(TRX_UNDO_SEG_HDR + TRX_UNDO_STATE, s.raw() as usize)
    }

    pub(crate) fn set_last_log(&mut self, v: usize) {
        self.set_u16(TRX_UNDO_SEG_HDR + TRX_UNDO_LAST_LOG, v)
    }

    /// The undo log header at `offset`, mutably.
    pub(crate) fn log_header_mut(
        &mut self,
        offset: usize,
    ) -> Result<UndoLogHeader<&mut [u8]>, DbErr> {
        UndoLogHeader::new_checked(
            self.page.as_mut().get_mut(offset..).ok_or(DbErr::Corruption)?,
        )
    }

    /// `trx_undo_page_init`: initializes the undo page header (type, start
    /// and free right after it) and sets the FIL page type.
    pub(crate) fn init(&mut self, undo_type: TrxUndoType) {
        self.set_u16(
            TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_TYPE,
            undo_type.raw() as usize,
        );
        self.set_page_start(PAGE_DATA_START);
        self.set_page_free(PAGE_DATA_START);
        self.set_u16(FIL_PAGE_TYPE, FilPageType::UndoLog as usize);
    }

    /// `trx_undo_header_create`: creates a new undo log header at
    /// `TRX_UNDO_PAGE_FREE` (old-style size, without XA space) and links it
    /// after the previous last log. Returns its offset.
    pub(crate) fn header_create(
        &mut self,
        trx_id: u64,
    ) -> Result<usize, DbErr> {
        let free = self.page_free();
        if free + TRX_UNDO_LOG_XA_HDR_SIZE >= UNIV_PAGE_SIZE - 100 {
            return Err(DbErr::Corruption);
        }
        let new_free = free + TRX_UNDO_LOG_OLD_HDR_SIZE;
        self.set_page_start(new_free);
        self.set_page_free(new_free);
        self.set_seg_state(TrxUndoState::Active);
        let prev_log = self.last_log();
        if prev_log != 0 {
            self.log_header_mut(prev_log)?.set_next_log(free);
        }
        self.set_last_log(free);
        let mut h = self.log_header_mut(free)?;
        h.set_del_marks(true);
        h.set_trx_id(trx_id);
        h.set_log_start(new_free);
        h.set_xid_exists(false);
        h.set_dict_trans(false);
        h.set_next_log(0);
        h.set_prev_log(prev_log);
        Ok(free)
    }

    /// `trx_undo_insert_header_reuse`: reinitializes a cached insert undo
    /// header page for a new transaction. Returns the header offset.
    pub(crate) fn insert_header_reuse(
        &mut self,
        trx_id: u64,
    ) -> Result<usize, DbErr> {
        if self.undo_type_raw() != TRX_UNDO_INSERT {
            return Err(DbErr::Corruption);
        }
        let free = TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE;
        let new_free = free + TRX_UNDO_LOG_OLD_HDR_SIZE;
        self.set_page_start(new_free);
        self.set_page_free(new_free);
        self.set_seg_state(TrxUndoState::Active);
        let mut h = self.log_header_mut(free)?;
        h.set_trx_id(trx_id);
        h.set_log_start(new_free);
        h.set_xid_exists(false);
        h.set_dict_trans(false);
        Ok(free)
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
    /// a single-page update undo segment and marks the segment cached.
    pub(crate) fn discard_latest_update_undo(&mut self) -> Result<(), DbErr> {
        let free = self.last_log();
        let prev = self.log_header(free)?.prev_log();
        if prev != 0 {
            let start = self.log_header(prev)?.log_start();
            self.set_page_start(start);
            self.log_header_mut(prev)?.set_next_log(0);
        }
        self.set_page_free(free);
        self.set_seg_state(TrxUndoState::Cached);
        self.set_last_log(prev);
        Ok(())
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

    fn b(&self) -> &[u8] {
        self.buf.as_ref()
    }

    /// `TRX_UNDO_TRX_ID`.
    pub fn trx_id(&self) -> u64 {
        be::u64_at(self.b(), TRX_UNDO_TRX_ID).expect("sized")
    }

    /// `TRX_UNDO_TRX_NO`.
    pub fn trx_no(&self) -> u64 {
        be::u64_at(self.b(), TRX_UNDO_TRX_NO).expect("sized")
    }

    /// `TRX_UNDO_DEL_MARKS`.
    pub fn del_marks(&self) -> bool {
        be::u16_at(self.b(), TRX_UNDO_DEL_MARKS).expect("sized") != 0
    }

    /// `TRX_UNDO_LOG_START`.
    pub fn log_start(&self) -> usize {
        be::u16_at(self.b(), TRX_UNDO_LOG_START).expect("sized") as usize
    }

    /// `TRX_UNDO_XID_EXISTS`.
    pub fn xid_exists(&self) -> bool {
        self.b()[TRX_UNDO_XID_EXISTS] != 0
    }

    /// `TRX_UNDO_DICT_TRANS`.
    pub fn dict_trans(&self) -> bool {
        self.b()[TRX_UNDO_DICT_TRANS] != 0
    }

    /// `TRX_UNDO_TABLE_ID`.
    pub fn table_id(&self) -> u64 {
        be::u64_at(self.b(), TRX_UNDO_TABLE_ID).expect("sized")
    }

    /// `TRX_UNDO_NEXT_LOG`.
    pub fn next_log(&self) -> usize {
        be::u16_at(self.b(), TRX_UNDO_NEXT_LOG).expect("sized") as usize
    }

    /// `TRX_UNDO_PREV_LOG`.
    pub fn prev_log(&self) -> usize {
        be::u16_at(self.b(), TRX_UNDO_PREV_LOG).expect("sized") as usize
    }

    /// `TRX_UNDO_HISTORY_NODE`.
    pub fn history_node(&self) -> FlstNode<&[u8]> {
        FlstNode::new_checked(
            &self.b()[TRX_UNDO_HISTORY_NODE
                ..TRX_UNDO_HISTORY_NODE + FLST_NODE_SIZE],
        )
        .expect("sized")
    }

    /// `trx_undo_read_xid`.
    pub fn xid(&self) -> Result<Xid, DbErr> {
        let b = self.b();
        let mut data = [0u8; XIDDATASIZE];
        data.copy_from_slice(
            b.get(TRX_UNDO_XA_XID..TRX_UNDO_XA_XID + XIDDATASIZE)
                .ok_or(DbErr::Corruption)?,
        );
        Ok(Xid {
            format_id: be::u32_at(b, TRX_UNDO_XA_FORMAT)? as i32,
            gtrid_length: be::u32_at(b, TRX_UNDO_XA_TRID_LEN)? as i32,
            bqual_length: be::u32_at(b, TRX_UNDO_XA_BQUAL_LEN)? as i32,
            data,
        })
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> UndoLogHeader<B> {
    // INTERIM(P4): raw, unlogged setters.

    fn bm(&mut self) -> &mut [u8] {
        self.buf.as_mut()
    }

    pub(crate) fn set_trx_id(&mut self, v: u64) {
        be::set_u64(self.bm(), TRX_UNDO_TRX_ID, v).expect("sized")
    }

    pub(crate) fn set_trx_no(&mut self, v: u64) {
        be::set_u64(self.bm(), TRX_UNDO_TRX_NO, v).expect("sized")
    }

    pub(crate) fn set_del_marks(&mut self, v: bool) {
        be::set_u16(self.bm(), TRX_UNDO_DEL_MARKS, v as u16).expect("sized")
    }

    pub(crate) fn set_log_start(&mut self, v: usize) {
        be::set_u16(self.bm(), TRX_UNDO_LOG_START, v as u16).expect("sized")
    }

    pub(crate) fn set_xid_exists(&mut self, v: bool) {
        self.bm()[TRX_UNDO_XID_EXISTS] = v as u8;
    }

    pub(crate) fn set_dict_trans(&mut self, v: bool) {
        self.bm()[TRX_UNDO_DICT_TRANS] = v as u8;
    }

    pub(crate) fn set_table_id(&mut self, v: u64) {
        be::set_u64(self.bm(), TRX_UNDO_TABLE_ID, v).expect("sized")
    }

    pub(crate) fn set_next_log(&mut self, v: usize) {
        be::set_u16(self.bm(), TRX_UNDO_NEXT_LOG, v as u16).expect("sized")
    }

    pub(crate) fn set_prev_log(&mut self, v: usize) {
        be::set_u16(self.bm(), TRX_UNDO_PREV_LOG, v as u16).expect("sized")
    }

    /// `trx_undo_write_xid`.
    pub(crate) fn write_xid(&mut self, xid: &Xid) -> Result<(), DbErr> {
        let b = self.bm();
        be::set_u32(b, TRX_UNDO_XA_FORMAT, xid.format_id as u32)?;
        be::set_u32(b, TRX_UNDO_XA_TRID_LEN, xid.gtrid_length as u32)?;
        be::set_u32(b, TRX_UNDO_XA_BQUAL_LEN, xid.bqual_length as u32)?;
        b.get_mut(TRX_UNDO_XA_XID..TRX_UNDO_XA_XID + XIDDATASIZE)
            .ok_or(DbErr::Corruption)?
            .copy_from_slice(&xid.data);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Page access.

/// `trx_undo_page_get`: the undo page `page_no` of `space`.
pub fn undo_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
) -> Result<UndoPage<&[u8]>, DbErr> {
    UndoPage::new_checked(io.page_now(space, page_no)?)
}

/// The undo page `page_no` of `space`, for modification.
pub fn undo_page_mut<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
) -> Result<UndoPage<&mut [u8]>, DbErr> {
    UndoPage::new_checked(io.page_raw(space, page_no)?)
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
pub fn trx_undo_get_prev_rec<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    rec: UndoRecPos,
    hdr_page_no: PageNo,
    hdr_offset: usize,
) -> Result<Option<UndoRecPos>, DbErr> {
    let p = undo_page(io, space, rec.page_no)?;
    if let Some(off) = p.prev_rec(rec.offset, hdr_page_no, hdr_offset)? {
        return Ok(Some(UndoRecPos { page_no: rec.page_no, offset: off }));
    }
    let prev = p.page_node().prev().page_no;
    if prev == FILL_NULL {
        return Ok(None);
    }
    let p = undo_page(io, space, prev)?;
    Ok(p.last_rec(hdr_page_no, hdr_offset)?
        .map(|offset| UndoRecPos { page_no: prev, offset }))
}

/// `trx_undo_get_next_rec_from_next_page`.
fn next_rec_from_next_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    page_no: PageNo,
    hdr_page_no: PageNo,
    hdr_offset: usize,
) -> Result<Option<UndoRecPos>, DbErr> {
    let p = undo_page(io, space, page_no)?;
    if hdr_page_no == page_no && p.log_header(hdr_offset)?.next_log() != 0 {
        return Ok(None);
    }
    let next = p.page_node().next().page_no;
    if next == FILL_NULL {
        return Ok(None);
    }
    let p = undo_page(io, space, next)?;
    Ok(p.first_rec(hdr_page_no, hdr_offset)?
        .map(|offset| UndoRecPos { page_no: next, offset }))
}

/// `trx_undo_get_next_rec`.
pub fn trx_undo_get_next_rec<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    rec: UndoRecPos,
    hdr_page_no: PageNo,
    hdr_offset: usize,
) -> Result<Option<UndoRecPos>, DbErr> {
    let p = undo_page(io, space, rec.page_no)?;
    if let Some(off) = p.next_rec(rec.offset, hdr_page_no, hdr_offset)? {
        return Ok(Some(UndoRecPos { page_no: rec.page_no, offset: off }));
    }
    next_rec_from_next_page(io, space, rec.page_no, hdr_page_no, hdr_offset)
}

/// `trx_undo_get_first_rec`.
pub fn trx_undo_get_first_rec<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr_page_no: PageNo,
    hdr_offset: usize,
) -> Result<Option<UndoRecPos>, DbErr> {
    let p = undo_page(io, space, hdr_page_no)?;
    if let Some(offset) = p.first_rec(hdr_page_no, hdr_offset)? {
        return Ok(Some(UndoRecPos { page_no: hdr_page_no, offset }));
    }
    next_rec_from_next_page(io, space, hdr_page_no, hdr_page_no, hdr_offset)
}

/// A copy of the record at `pos` (`trx_undo_rec_copy`).
pub fn trx_undo_rec_copy<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    pos: UndoRecPos,
) -> Result<Vec<u8>, DbErr> {
    Ok(undo_page(io, space, pos.page_no)?.rec(pos.offset)?.to_vec())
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
pub fn trx_undo_mem_create_at_db_start<IO: FspIo + ?Sized>(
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
        let p = undo_page(io, space, page_no)?;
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
        let last = undo_page(io, space, undo.last_page_no)?;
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
pub fn trx_undo_seg_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &TrxRseg,
    undo_type: TrxUndoType,
) -> Result<(usize, PageNo), DbErr> {
    let space = rseg.space;
    let slot = {
        let h = RsegHeader::new_checked(io.page_now(space, rseg.page_no)?)?;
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
        ready(fsp_reserve_free_extents(io, space, 2, AllocType::Undo))?;
    if !ok {
        return Err(DbErr::OutOfFileSpace);
    }
    let res = ready(fseg_create_general(
        io,
        space,
        0,
        TRX_UNDO_SEG_HDR + TRX_UNDO_FSEG_HEADER,
        true,
    ));
    io.release_free_extents(space, n_reserved);
    let Some(page_no) = res? else {
        return Err(DbErr::OutOfFileSpace);
    };
    {
        let mut p = undo_page_mut(io, space, page_no)?;
        p.init(undo_type);
        p.set_page_free(TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE);
        p.set_last_log(0);
    }
    ready(flst_init(io, space, page_list_addr(page_no)))?;
    ready(flst_add_last(
        io,
        space,
        page_list_addr(page_no),
        page_node_addr(page_no),
    ))?;
    RsegHeader::new_checked(io.page_raw(space, rseg.page_no)?)?
        .set_undo_slot(slot, page_no);
    Ok((slot, page_no))
}

/// `trx_undo_add_page`: adds a page to the segment of `undo`. Returns the
/// page number, or `FIL_NULL` if the rollback segment is at its maximum
/// size or the space is full.
pub fn trx_undo_add_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &mut TrxUndo,
) -> Result<PageNo, DbErr> {
    if rseg.curr_size == rseg.max_size {
        return Ok(FILL_NULL);
    }
    let space = undo.space;
    let (ok, n_reserved) =
        ready(fsp_reserve_free_extents(io, space, 1, AllocType::Undo))?;
    if !ok {
        return Ok(FILL_NULL);
    }
    let res = ready(fseg_alloc_free_page_general(
        io,
        space,
        fseg_hdr(undo.hdr_page_no),
        undo.top_page_no + 1,
        Direction::FspUp,
        true,
    ));
    io.release_free_extents(space, n_reserved);
    let page_no = res?;
    if page_no == FILL_NULL {
        return Ok(FILL_NULL);
    }
    undo.last_page_no = page_no;
    undo_page_mut(io, space, page_no)?.init(undo.undo_type);
    ready(flst_add_last(
        io,
        space,
        page_list_addr(undo.hdr_page_no),
        page_node_addr(page_no),
    ))?;
    undo.size += 1;
    rseg.curr_size += 1;
    Ok(page_no)
}

/// `trx_undo_free_page`: frees `page_no` (not the header page) of the
/// segment whose header page is `hdr_page_no`. If the log is in the
/// history list, the history size of the rollback segment is decremented.
/// Returns the last page of the remaining page list.
pub fn trx_undo_free_page<IO: FspIo + ?Sized>(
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
    ready(flst_remove(
        io,
        space,
        page_list_addr(hdr_page_no),
        page_node_addr(page_no),
    ))?;
    ready(fseg_free_page(io, space, fseg_hdr(hdr_page_no), page_no))?;
    let last = ready(flst_get_last(io, space, page_list_addr(hdr_page_no)))?;
    rseg.curr_size -= 1;
    if in_history {
        let mut h =
            RsegHeader::new_checked(io.page_raw(space, rseg.page_no)?)?;
        let n = h.history_size();
        if n == 0 {
            return Err(DbErr::Corruption);
        }
        h.set_history_size(n - 1);
    }
    Ok(last.page_no)
}

/// `trx_undo_free_page_in_rollback`.
fn free_page_in_rollback<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &mut TrxUndo,
    page_no: PageNo,
) -> Result<(), DbErr> {
    undo.last_page_no =
        trx_undo_free_page(io, rseg, false, undo.hdr_page_no, page_no)?;
    undo.size -= 1;
    Ok(())
}

/// `trx_undo_truncate_end`: removes the records with undo number `>=
/// limit` from the end of the log (rollback), freeing emptied pages.
pub fn trx_undo_truncate_end<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &mut TrxUndo,
    limit: u64,
) -> Result<(), DbErr> {
    let space = undo.space;
    loop {
        let last_page_no = undo.last_page_no;
        let mut trunc_here = None;
        let p = undo_page(io, space, last_page_no)?;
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
            free_page_in_rollback(io, rseg, undo, last_page_no)?;
            continue;
        }
        if let Some(t) = trunc_here {
            undo_page_mut(io, space, last_page_no)?.set_page_free(t);
        }
        return Ok(());
    }
}

/// `trx_undo_truncate_start`: frees the pages at the start of the log
/// (purge) whose records all have undo numbers `< limit`. The header page
/// is not freed but emptied of this log's records.
pub fn trx_undo_truncate_start<IO: FspIo + ?Sized>(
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
            trx_undo_get_first_rec(io, space, hdr_page_no, hdr_offset)?
        else {
            return Ok(());
        };
        let p = undo_page(io, space, rec.page_no)?;
        let last =
            p.last_rec(hdr_page_no, hdr_offset)?.ok_or(DbErr::Corruption)?;
        if trx_undo_rec_get_undo_no(p.rec(last)?)? >= limit {
            return Ok(());
        }
        if rec.page_no == hdr_page_no {
            // trx_undo_empty_header_page
            let end = p.get_end(hdr_page_no, hdr_offset)?;
            undo_page_mut(io, space, hdr_page_no)?
                .log_header_mut(hdr_offset)?
                .set_log_start(end);
        } else {
            trx_undo_free_page(io, rseg, true, hdr_page_no, rec.page_no)?;
        }
    }
}

/// `trx_undo_seg_free`: frees an undo log segment that is not in the
/// history list, step by step, and clears its rollback segment slot.
pub fn trx_undo_seg_free<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &TrxRseg,
    undo: &TrxUndo,
) -> Result<(), DbErr> {
    loop {
        if ready(fseg_free_step(io, undo.space, fseg_hdr(undo.hdr_page_no)))? {
            RsegHeader::new_checked(io.page_raw(rseg.space, rseg.page_no)?)?
                .set_undo_slot(undo.id, FILL_NULL);
            return Ok(());
        }
    }
}

/// `trx_undo_create`: creates a new undo log segment with one log for
/// `trx_id`.
pub fn trx_undo_create<IO: FspIo + ?Sized>(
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
    let (id, page_no) = match trx_undo_seg_create(io, rseg, undo_type) {
        Ok(v) => v,
        Err(e) => {
            rseg.curr_size -= 1;
            return Err(e);
        }
    };
    let offset = {
        let mut p = undo_page_mut(io, rseg.space, page_no)?;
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
pub fn trx_undo_reuse_cached<IO: FspIo + ?Sized>(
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
    if cached.is_empty() {
        return Ok(None);
    }
    let mut undo = cached.remove(0);
    if undo.size != 1 || undo.id >= TRX_RSEG_N_SLOTS {
        return Err(DbErr::Corruption);
    }
    let offset = {
        let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no)?;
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
        offset
    };
    undo.init_for_reuse(trx_id, xid, offset);
    Ok(Some(undo))
}

/// `trx_undo_mark_as_dict_operation`: marks the log header as a dictionary
/// operation; `table_id` is 0 for index operations (the table is not
/// dropped on recovery).
pub fn trx_undo_mark_as_dict_operation<IO: FspIo + ?Sized>(
    io: &mut IO,
    undo: &mut TrxUndo,
    table_id: u64,
) -> Result<(), DbErr> {
    undo.table_id = table_id;
    let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no)?;
    let mut h = p.log_header_mut(undo.hdr_offset)?;
    h.set_dict_trans(true);
    h.set_table_id(table_id);
    undo.dict_operation = true;
    Ok(())
}

/// `trx_undo_set_state_at_finish`: sets the segment state at commit or
/// rollback: a small single-page log is cached (while fewer than 500 logs
/// of each kind are in use), otherwise insert undo becomes `TO_FREE` and
/// update undo `TO_PURGE`. Returns the new state.
pub fn trx_undo_set_state_at_finish<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &TrxRseg,
    undo: &mut TrxUndo,
) -> Result<TrxUndoState, DbErr> {
    if undo.id >= TRX_RSEG_N_SLOTS {
        return Err(DbErr::Corruption);
    }
    let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no)?;
    let state = if undo.size == 1 && p.page_free() < TRX_UNDO_PAGE_REUSE_LIMIT
    {
        if rseg.update_undo_list.len() < 500
            && rseg.insert_undo_list.len() < 500
        {
            TrxUndoState::Cached
        } else {
            TrxUndoState::ToFree
        }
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
pub fn trx_undo_set_state_at_prepare<IO: FspIo + ?Sized>(
    io: &mut IO,
    undo: &mut TrxUndo,
    xid: Xid,
) -> Result<(), DbErr> {
    if undo.id >= TRX_RSEG_N_SLOTS {
        return Err(DbErr::Corruption);
    }
    undo.state = TrxUndoState::Prepared;
    undo.xid = xid;
    let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no)?;
    p.set_seg_state(TrxUndoState::Prepared);
    let offset = p.last_log();
    let mut h = UndoLogHeader::new_checked(
        p.as_bytes_mut().get_mut(offset..).ok_or(DbErr::Corruption)?,
    )?;
    h.set_xid_exists(true);
    h.write_xid(&xid)
}

/// The core of `trx_undo_report_row_operation`: writes one undo record
/// into `undo` with `write`, adding pages to the log until it fits, and
/// assigns it undo number `*undo_no`, which is then incremented. `write`
/// is called with the page frame and the undo number and returns the
/// record offset, or `None` if the record does not fit (the page end is
/// then erased, as in 1.0.6). Returns the roll pointer of the record.
pub fn trx_undo_report<IO, W>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &mut TrxUndo,
    undo_no: &mut u64,
    mut write: W,
) -> Result<RollPtr, DbErr>
where
    IO: FspIo + ?Sized,
    W: FnMut(&mut [u8], u64) -> Result<Option<usize>, DbErr>,
{
    let mut page_no = undo.last_page_no;
    loop {
        let frame = io.page_raw(undo.space, page_no)?;
        match write(frame, *undo_no)? {
            Some(offset) => {
                undo.empty = false;
                undo.top_page_no = page_no;
                undo.top_offset = offset;
                undo.top_undo_no = *undo_no;
                *undo_no += 1;
                return Ok(undo.roll_ptr(page_no, offset));
            }
            None => trx_undo_erase_page_end(frame)?,
        }
        if page_no != undo.last_page_no {
            return Err(DbErr::Corruption);
        }
        page_no = trx_undo_add_page(io, rseg, undo)?;
        if page_no == FILL_NULL {
            return Err(DbErr::OutOfFileSpace);
        }
    }
}

/// Number of pages in the segment page list of header page `hdr_page_no`.
pub fn trx_undo_seg_n_pages<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr_page_no: PageNo,
) -> Result<u32, DbErr> {
    ready(flst_get_len(io, space, page_list_addr(hdr_page_no)))
}

/// The pages of the segment page list of header page `hdr_page_no`, in
/// list order.
pub fn trx_undo_seg_pages<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    hdr_page_no: PageNo,
) -> Result<Vec<PageNo>, DbErr> {
    let n = ready(flst_get_len(io, space, page_list_addr(hdr_page_no)))?;
    let mut out = Vec::with_capacity(n as usize);
    let mut addr =
        ready(flst_get_first(io, space, page_list_addr(hdr_page_no)))?;
    while !addr.is_null() {
        if out.len() > n as usize {
            return Err(DbErr::Corruption);
        }
        out.push(addr.page_no);
        addr = ready(flst_get_next_addr(io, space, addr))?;
    }
    Ok(out)
}
