//! The rollback segment header page (`trx/trx0rseg.c`,
//! `include/trx0rseg.h`; ON_DISK.md section 7).
//!
//! The header fields are written with `MLOG_4BYTES`, as in 1.0.6.

use std::{
    mem::{offset_of, size_of},
    sync::Arc,
};

use zerocopy::{
    FromBytes, Immutable, KnownLayout, Unaligned, big_endian::U32,
};

use crate::{
    fil::fil0types::{FIL_PAGE_DATA, FILL_NULL, FilHeader},
    fsp::{
        fsp0fsp::{FsegHeader, fseg_create},
        fsp0io::FspIo,
        fsp0types::{FSEG_HEADER_SIZE, SegHeader},
    },
    fut::fut0lst::{
        FLST_BASE_NODE_SIZE, FilAddr, FlstBase, ListBase, flst_init,
    },
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::page0types::{PageWrite, set},
    trx::trx0sys::{RsegSlot, trx_sysf_rseg_find_free, trx_sysf_rseg_set},
    ut::ut0sync::{AtomicBool, AtomicU64, Ordering},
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

/// The rollback segment header (`trx_rsegf_t`).
///
/// Like [`FilHeader`], these structs must not derive `IntoBytes`.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct RsegFields {
    /// `TRX_RSEG_MAX_SIZE`.
    pub max_size: U32,
    /// `TRX_RSEG_HISTORY_SIZE`.
    pub history_size: U32,
    /// `TRX_RSEG_HISTORY`.
    pub history: ListBase,
    /// `TRX_RSEG_FSEG_HEADER`.
    pub fseg_header: SegHeader,
    /// `TRX_RSEG_UNDO_SLOTS`.
    pub undo_slots: [U32; TRX_RSEG_N_SLOTS],
}

/// A rollback segment header page from its start.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct RsegPage {
    /// The FIL header.
    pub fil: FilHeader,
    /// `TRX_RSEG`.
    pub rseg: RsegFields,
}

const _: () = {
    assert!(offset_of!(RsegFields, max_size) == TRX_RSEG_MAX_SIZE);
    assert!(offset_of!(RsegFields, history_size) == TRX_RSEG_HISTORY_SIZE);
    assert!(offset_of!(RsegFields, history) == TRX_RSEG_HISTORY);
    assert!(offset_of!(RsegFields, fseg_header) == TRX_RSEG_FSEG_HEADER);
    assert!(offset_of!(RsegFields, undo_slots) == TRX_RSEG_UNDO_SLOTS);
    assert!(
        size_of::<RsegFields>()
            == TRX_RSEG_UNDO_SLOTS + TRX_RSEG_N_SLOTS * TRX_RSEG_SLOT_SIZE
    );
    assert!(offset_of!(RsegPage, rseg) == TRX_RSEG);
};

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

    fn rseg(&self) -> &RsegFields {
        &RsegPage::ref_from_prefix(self.page.as_ref()).expect("sized").0.rseg
    }

    /// `TRX_RSEG_MAX_SIZE`.
    pub fn max_size(&self) -> u32 {
        self.rseg().max_size.get()
    }

    /// `TRX_RSEG_HISTORY_SIZE`.
    pub fn history_size(&self) -> u32 {
        self.rseg().history_size.get()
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
        self.rseg().undo_slots[n].get()
    }
}

impl<W: PageWrite> RsegHeader<W> {
    // Logged setters (`mlog_write_ulint(.., MLOG_4BYTES)`).

    pub(crate) fn set_max_size(&mut self, v: u32) {
        set!(self.page, RsegPage, rseg.max_size, v)
    }

    pub(crate) fn set_history_size(&mut self, v: u32) {
        set!(self.page, RsegPage, rseg.history_size, v)
    }

    /// `trx_rsegf_set_nth_undo`.
    pub(crate) fn set_undo_slot(&mut self, n: usize, page_no: PageNo) {
        assert!(n < TRX_RSEG_N_SLOTS);
        self.page.write_u32(
            TRX_RSEG + TRX_RSEG_UNDO_SLOTS + n * TRX_RSEG_SLOT_SIZE,
            page_no,
        )
    }
}

/// `trx_rseg_header_create`: creates a rollback segment header page in a
/// new segment of `space` and registers it in the first free slot of the
/// trx sys header. Returns `(slot, page)`, or `None` if there is no free
/// slot or no space.
pub async fn trx_rseg_header_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    max_size: u32,
) -> Result<Option<(usize, PageNo)>, DbErr> {
    let Some(slot) = trx_sysf_rseg_find_free(io).await? else {
        return Ok(None);
    };
    let Some(page_no) =
        fseg_create(io, space, 0, TRX_RSEG + TRX_RSEG_FSEG_HEADER).await?
    else {
        return Ok(None);
    };
    {
        let mut h =
            RsegHeader::new_checked(io.page_mut(space, page_no).await?)?;
        h.set_max_size(max_size);
        h.set_history_size(0);
    }
    flst_init(io, space, FilAddr::new(page_no, TRX_RSEG + TRX_RSEG_HISTORY))
        .await?;
    {
        let mut h =
            RsegHeader::new_checked(io.page_mut(space, page_no).await?)?;
        for n in 0..TRX_RSEG_N_SLOTS {
            h.set_undo_slot(n, FILL_NULL);
        }
    }
    trx_sysf_rseg_set(io, slot, RsegSlot { space, page_no }).await?;
    Ok(Some((slot, page_no)))
}

// ---------------------------------------------------------------------------
// The memory object.

/// What purge reads of a rollback segment without its mutex, to find out
/// which segments it has to lock. It is only changed with the mutex held,
/// together with what it describes. So a log is never overlooked: purge
/// opens its view first, and all logs below the view's `low_limit_no` were
/// put into their history list, and into the hint, before that.
#[derive(Debug)]
pub(crate) struct RsegHint {
    /// The number of the oldest log in the history that purge has not read
    /// ([`TrxRseg::last_trx_no`]), `u64::MAX` if it has read all.
    pub(crate) oldest: AtomicU64,
    /// The history may have logs to cut off: purge has read a log, or a
    /// newer one has come, since it was last truncated.
    pub(crate) truncate: AtomicBool,
}

/// A rollback segment memory object (`trx_rseg_t`). The trx system keeps
/// it behind a mutex (the reference's `rseg->mutex`).
///
/// The undo log objects of active transactions are owned by the
/// transactions; the rollback segment counts them (`insert_undo_list` and
/// `update_undo_list` hold their slot ids, most recent first) and owns the
/// cached ones.
#[derive(Debug)]
pub struct TrxRseg {
    /// Id, the slot of the trx sys header that points to it.
    pub id: usize,
    /// Space of the header page.
    pub space: SpaceId,
    /// Header page.
    pub page_no: PageNo,
    /// `TRX_RSEG_MAX_SIZE`: maximum size in pages.
    pub max_size: u32,
    /// Current size in pages (header page, undo segments and history).
    pub curr_size: u32,
    /// Slot ids of the update undo logs of active transactions.
    pub update_undo_list: Vec<usize>,
    /// Cached update undo segments, most recently cached first.
    pub update_undo_cached: Vec<crate::trx::trx0undo::TrxUndo>,
    /// Slot ids of the insert undo logs of active transactions.
    pub insert_undo_list: Vec<usize>,
    /// Cached insert undo segments, most recently cached first.
    pub insert_undo_cached: Vec<crate::trx::trx0undo::TrxUndo>,
    /// Page of the last not yet purged log header in the history list,
    /// `FIL_NULL` if all of it is purged.
    pub last_page_no: PageNo,
    /// Offset of that log header.
    pub last_offset: usize,
    /// Its transaction number.
    pub last_trx_no: u64,
    /// Its `TRX_UNDO_DEL_MARKS`.
    pub last_del_marks: bool,
    /// Tells purge about the fields above.
    pub(crate) hint: Arc<RsegHint>,
}

impl TrxRseg {
    /// A rollback segment object with no undo logs and an empty history,
    /// for a header page created with [`trx_rseg_header_create`].
    pub fn new(
        id: usize,
        space: SpaceId,
        page_no: PageNo,
        max_size: u32,
    ) -> Self {
        TrxRseg {
            id,
            space,
            page_no,
            max_size,
            curr_size: 1,
            update_undo_list: Vec::new(),
            update_undo_cached: Vec::new(),
            insert_undo_list: Vec::new(),
            insert_undo_cached: Vec::new(),
            last_page_no: FILL_NULL,
            last_offset: 0,
            last_trx_no: 0,
            last_del_marks: false,
            hint: Arc::new(RsegHint {
                oldest: AtomicU64::new(u64::MAX),
                truncate: AtomicBool::new(false),
            }),
        }
    }

    /// Brings the hint in line with `last_page_no` and `last_trx_no`. To be
    /// called after each change of them.
    pub(crate) fn update_hint(&self) {
        let oldest = match self.last_page_no {
            FILL_NULL => u64::MAX,
            _ => self.last_trx_no,
        };
        self.hint.truncate.store(true, Ordering::Release);
        self.hint.oldest.store(oldest, Ordering::Release);
    }
}

/// The undo logs found in the slots of a rollback segment at startup that
/// were not cached: they belong to transactions to recover (or to segments
/// being freed or purged).
#[derive(Debug, Default)]
pub struct RecoveredUndo {
    /// Insert undo logs not in state `CACHED`.
    pub insert: Vec<crate::trx::trx0undo::TrxUndo>,
    /// Update undo logs not in state `CACHED`.
    pub update: Vec<crate::trx::trx0undo::TrxUndo>,
}

/// `trx_rseg_mem_create` with `trx_undo_lists_init`: builds the memory
/// object of rollback segment `id` from its header page. Returns the object,
/// the undo logs that are not cached, and the history list length.
pub async fn trx_rseg_mem_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    id: usize,
    space: SpaceId,
    page_no: PageNo,
) -> Result<(TrxRseg, RecoveredUndo, u32), DbErr> {
    use crate::trx::trx0undo::{
        TRX_UNDO_HISTORY_NODE, TrxUndoState, TrxUndoType,
        trx_undo_mem_create_at_db_start, undo_page,
    };
    let (max_size, history_size, slots, hist_len, hist_last) = {
        let h = RsegHeader::new_checked(io.page(space, page_no).await?)?;
        let slots: Vec<(usize, PageNo)> = (0..TRX_RSEG_N_SLOTS)
            .map(|i| (i, h.undo_slot(i)))
            .filter(|&(_, p)| p != FILL_NULL)
            .collect();
        (
            h.max_size(),
            h.history_size(),
            slots,
            h.history().len(),
            h.history().last(),
        )
    };
    let mut rseg = TrxRseg::new(id, space, page_no, max_size);
    let mut recovered = RecoveredUndo::default();
    let mut sum_of_undo_sizes = 0;
    for (slot, undo_page_no) in slots {
        let undo =
            trx_undo_mem_create_at_db_start(io, &rseg, slot, undo_page_no)
                .await?;
        sum_of_undo_sizes += undo.size;
        match (undo.undo_type, undo.state == TrxUndoState::Cached) {
            (TrxUndoType::Insert, true) => rseg.insert_undo_cached.push(undo),
            (TrxUndoType::Update, true) => rseg.update_undo_cached.push(undo),
            (TrxUndoType::Insert, false) => {
                rseg.insert_undo_list.push(undo.id);
                recovered.insert.push(undo);
            }
            (TrxUndoType::Update, false) => {
                rseg.update_undo_list.push(undo.id);
                recovered.update.push(undo);
            }
        }
    }
    rseg.curr_size = history_size + 1 + sum_of_undo_sizes;
    if hist_len > 0 {
        // trx_purge_get_log_from_hist
        let off = hist_last
            .off()
            .checked_sub(TRX_UNDO_HISTORY_NODE)
            .ok_or(DbErr::Corruption)?;
        rseg.last_page_no = hist_last.page_no;
        rseg.last_offset = off;
        let p = undo_page(io, space, hist_last.page_no).await?;
        let h = p.log_header(off)?;
        rseg.last_trx_no = h.trx_no();
        rseg.last_del_marks = h.del_marks();
        rseg.update_hint();
    }
    Ok((rseg, recovered, hist_len))
}
