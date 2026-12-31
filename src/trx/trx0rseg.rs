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
        fsp0ahead::ahead,
        fsp0fsp::{FsegHeader, fseg_create},
        fsp0io::FspIo,
        fsp0types::{FSEG_HEADER_SIZE, SegHeader},
    },
    fut::fut0fut::waiting,
    fut::fut0lst::{
        FLST_BASE_NODE_SIZE, FilAddr, FlstBase, ListBase, flst_init,
    },
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
    mtr::mtr0stop::Stop,
    page::page0types::{PageWrite, set},
    trx::{
        trx0sys::{RsegSlot, trx_sysf_rseg_find_free, trx_sysf_rseg_set},
        trx0undo::{TrxUndo, Xid},
    },
    ut::ut0sync::{AtomicBool, AtomicU64, Ordering},
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    read::read0read::shuttle_tests, tests::test0shuttle::bug_is_planted,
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
pub fn trx_rseg_header_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    max_size: u32,
) -> Result<Option<(usize, PageNo)>, Stop> {
    ahead!(io, trx_rseg_header_create_low(io, space, max_size))
}

/// The one run of [`trx_rseg_header_create`].
fn trx_rseg_header_create_low<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    max_size: u32,
) -> Result<Option<(usize, PageNo)>, Stop> {
    let Some(slot) = trx_sysf_rseg_find_free(io)? else {
        return Ok(None);
    };
    let header = TRX_RSEG + TRX_RSEG_FSEG_HEADER;
    let Some(page_no) = fseg_create(io, space, 0, header)? else {
        return Ok(None);
    };
    let mut h = RsegHeader::new_checked(io.try_page_mut(space, page_no)?)?;
    h.set_max_size(max_size);
    h.set_history_size(0);
    let history = FilAddr::new(page_no, TRX_RSEG + TRX_RSEG_HISTORY);
    flst_init(io, space, history)?;
    let mut h = RsegHeader::new_checked(io.try_page_mut(space, page_no)?)?;
    for n in 0..TRX_RSEG_N_SLOTS {
        h.set_undo_slot(n, FILL_NULL);
    }
    trx_sysf_rseg_set(io, slot, RsegSlot { space, page_no })?;
    Ok(Some((slot, page_no)))
}

// ---------------------------------------------------------------------------
// The memory object.

/// The oldest log in a history list that purge has not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OldestLog {
    /// Its transaction number.
    pub(crate) trx_no: u64,
    /// The page of its header.
    pub(crate) page_no: PageNo,
    /// The offset of its header.
    pub(crate) offset: usize,
    /// Its `TRX_UNDO_DEL_MARKS`.
    pub(crate) del_marks: bool,
}

/// What purge reads of a rollback segment without its mutex.
///
/// The oldest log that purge has not read has only one writer at a time.
/// While there is none, that is a commit, which holds the mutex. From then on
/// it is purge, until it has read all. How the two meet at the end of the
/// list, `TrxPurge::rseg_get_next_history_log` explains.
///
/// A log is never overlooked: purge opens its view first, and all logs below
/// the view's `low_limit_no` were put into their history list, and into the
/// hint, before that.
#[derive(Debug)]
pub(crate) struct RsegHint {
    /// The number of the log, `u64::MAX` if purge has read all.
    trx_no: AtomicU64,
    /// The rest of [`OldestLog`]. It is written before the number and read
    /// after it, so whoever sees a number also sees its place.
    place: AtomicU64,
    /// The history may have logs to cut off: purge has read a log, or a
    /// newer one has come, since it was last truncated.
    pub(crate) truncate: AtomicBool,
}

impl RsegHint {
    fn new() -> Self {
        RsegHint {
            trx_no: AtomicU64::new(u64::MAX),
            place: AtomicU64::new(0),
            truncate: AtomicBool::new(false),
        }
    }

    /// The number of the oldest log, `u64::MAX` if purge has read all.
    #[inline]
    pub(crate) fn oldest_no(&self) -> u64 {
        self.trx_no.load(Ordering::Acquire)
    }

    /// The oldest log, `None` if purge has read all.
    pub(crate) fn oldest(&self) -> Option<OldestLog> {
        let trx_no = self.oldest_no();
        let place = self.place.load(Ordering::Relaxed);
        (trx_no != u64::MAX).then_some(OldestLog {
            trx_no,
            page_no: (place >> 32) as PageNo,
            offset: (place as u32 >> 1) as usize,
            del_marks: place & 1 != 0,
        })
    }

    /// Sets the oldest log, or `None` when purge has read all.
    pub(crate) fn set_oldest(self: &Arc<Self>, log: Option<OldestLog>) {
        self.truncate.store(true, Ordering::Release);
        let Some(log) = log else {
            return self.trx_no.store(u64::MAX, Ordering::Release);
        };
        let place = u64::from(log.page_no) << 32
            | (log.offset as u64) << 1
            | u64::from(log.del_marks);
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::LATE_PLACE) {
            self.trx_no.store(log.trx_no, Ordering::Release);
            let hint = self.clone();
            shuttle::future::spawn(async move {
                shuttle_tests::let_others_run(100);
                hint.place.store(place, Ordering::Relaxed);
            });
            return;
        }
        self.place.store(place, Ordering::Relaxed);
        self.trx_no.store(log.trx_no, Ordering::Release);
    }
}

/// The pages of a rollback segment. A step works on a copy of this, and stores
/// it once it can't stop any more.
#[derive(Clone, Copy, Debug)]
pub struct RsegPages {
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
}

impl std::ops::Deref for TrxRseg {
    type Target = RsegPages;

    fn deref(&self) -> &RsegPages {
        &self.pages
    }
}

impl std::ops::DerefMut for TrxRseg {
    fn deref_mut(&mut self) -> &mut RsegPages {
        &mut self.pages
    }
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
    /// Its pages.
    pub pages: RsegPages,
    /// Slot ids of the update undo logs of active transactions.
    pub update_undo_list: Vec<usize>,
    /// Cached update undo segments, most recently cached first.
    pub update_undo_cached: Vec<crate::trx::trx0undo::TrxUndo>,
    /// Slot ids of the insert undo logs of active transactions.
    pub insert_undo_list: Vec<usize>,
    /// Cached insert undo segments, most recently cached first.
    pub insert_undo_cached: Vec<crate::trx::trx0undo::TrxUndo>,
    /// The oldest log in the history that purge has not read (`last_page_no`,
    /// `last_offset`, `last_trx_no` and `last_del_marks`), for purge without
    /// the mutex.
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
            pages: RsegPages { id, space, page_no, max_size, curr_size: 1 },
            update_undo_list: Vec::new(),
            update_undo_cached: Vec::new(),
            insert_undo_list: Vec::new(),
            insert_undo_cached: Vec::new(),
            hint: Arc::new(RsegHint::new()),
        }
    }

    /// Page and offset of the oldest log in the history that purge has not
    /// read.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn oldest_log(&self) -> Option<(PageNo, usize)> {
        self.hint.oldest().map(|log| (log.page_no, log.offset))
    }
}

/// The undo logs found in the slots of a rollback segment at startup that
/// were not cached: they belong to transactions to recover (or to segments
/// being freed or purged). Each has the XID of its transaction beside it.
#[derive(Debug, Default)]
pub struct RecoveredUndo {
    /// Insert undo logs not in state `CACHED`.
    pub insert: Vec<(TrxUndo, Xid)>,
    /// Update undo logs not in state `CACHED`.
    pub update: Vec<(TrxUndo, Xid)>,
}

/// `trx_rseg_mem_create` with `trx_undo_lists_init`: builds the memory
/// object of rollback segment `id` from its header page. Returns the object,
/// the undo logs that are not cached, and the history list length. `io` must
/// hold nothing. Nobody else uses the pages at that time, so they are read in
/// several mini-transactions.
pub async fn trx_rseg_mem_create<IO: FspIo + ?Sized>(
    io: &mut IO,
    id: usize,
    space: SpaceId,
    page_no: PageNo,
) -> Result<(TrxRseg, RecoveredUndo, u32), DbErr> {
    use crate::trx::trx0undo::{
        TRX_UNDO_HISTORY_NODE, TrxUndoState, TrxUndoType, UndoPage,
        trx_undo_mem_create_at_db_start,
    };
    let header = waiting(io, |io| {
        let h = RsegHeader::new_checked(io.try_page(space, page_no)?)?;
        let slots: Vec<(usize, PageNo)> = (0..TRX_RSEG_N_SLOTS)
            .map(|i| (i, h.undo_slot(i)))
            .filter(|&(_, p)| p != FILL_NULL)
            .collect();
        let list = h.history();
        Ok((h.max_size(), h.history_size(), slots, list.len(), list.last()))
    });
    let (max_size, history_size, slots, hist_len, hist_last) = header.await?;
    io.commit().await?;
    let mut rseg = TrxRseg::new(id, space, page_no, max_size);
    let mut recovered = RecoveredUndo::default();
    let mut sum_of_undo_sizes = 0;
    for (slot, undo_page_no) in slots {
        let (undo, xid) = waiting(io, |io| {
            trx_undo_mem_create_at_db_start(io, &rseg, slot, undo_page_no)
        })
        .await?;
        io.commit().await?;
        sum_of_undo_sizes += undo.size;
        match (undo.undo_type, undo.state == TrxUndoState::Cached) {
            (TrxUndoType::Insert, true) => rseg.insert_undo_cached.push(undo),
            (TrxUndoType::Update, true) => rseg.update_undo_cached.push(undo),
            (TrxUndoType::Insert, false) => {
                rseg.insert_undo_list.push(undo.id);
                recovered.insert.push((undo, xid));
            }
            (TrxUndoType::Update, false) => {
                rseg.update_undo_list.push(undo.id);
                recovered.update.push((undo, xid));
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
        let oldest = waiting(io, |io| {
            let p = io.try_page(space, hist_last.page_no)?;
            let p = UndoPage::new_checked(p)?;
            let h = p.log_header(off)?;
            Ok(OldestLog {
                trx_no: h.trx_no(),
                page_no: hist_last.page_no,
                offset: off,
                del_marks: h.del_marks(),
            })
        });
        rseg.hint.set_oldest(Some(oldest.await?));
    }
    Ok((rseg, recovered, hist_len))
}
