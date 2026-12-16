//! Buffer pool types shared by the pool, the guards and (transitionally)
//! the legacy synchronous callers.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU64, Ordering},
};

use crate::{
    buf::buf0buf::PageFix,
    innodb::innodb0types::{Lsn, PageFrame, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE},
    mtr::mtr0mtr::Mtr,
    page::page0page::Page,
    sync::sync0rw::ReadWriteLatch,
};

/// How [`crate::buf::buf0buf::BufPool::get`] treats a page that is not in
/// the pool. ref: include/buf0buf.h `BUF_GET`, `BUF_GET_IF_IN_POOL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetMode {
    /// Read the page from disk if necessary.
    Always,
    /// Return `None` instead of reading the page.
    IfInPool,
}

/// Which latch a guard holds on the page frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatchMode {
    /// Buffer-fix only (no latch): the page cannot be evicted, but its
    /// contents are not accessible through the guard.
    Fix,
    /// Shared latch: read access.
    Shared,
    /// Exclusive latch: write access and dirty marking.
    Exclusive,
}

/// Legacy `mode` values of [`Request`]. ref: include/buf0buf.h.
pub const BUF_GET_ALWAYS: usize = 10;
/// Legacy: only if the page is already in the pool.
pub const BUF_GET_IF_IN_POOL: usize = 11;
/// Legacy: fix without latching.
pub const BUF_GET_NO_LATCH: usize = 14;

/// Counters exported by the pool. All relaxed atomics.
#[derive(Debug, Default)]
pub struct BufPoolStats {
    /// Page lookups.
    pub n_pages_get: AtomicU64,
    /// Pages read from disk.
    pub n_pages_read: AtomicU64,
    /// Pages written to disk.
    pub n_pages_written: AtomicU64,
    /// Pages created without a read.
    pub n_pages_created: AtomicU64,
    /// Pages evicted from the LRU list.
    pub n_pages_evicted: AtomicU64,
    /// Pages moved from the old to the young LRU sublist.
    pub n_pages_made_young: AtomicU64,
}

impl BufPoolStats {
    pub(crate) fn inc(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// Read a counter.
    pub fn get(c: &AtomicU64) -> u64 {
        c.load(Ordering::Relaxed)
    }
}

/// Raw pointer to a page frame, used only by the legacy `Page` views.
pub type Frame = *mut u8;

/// Legacy page identity carrier kept for the code that builds
/// [`BufBlock`]s over its own memory (page/undo/lock tests).
#[derive(Clone, Debug)]
pub struct BufPage {
    space_id: SpaceId,
    page_no: PageNo,
}

impl BufPage {
    /// A page identity.
    pub fn new(space_id: SpaceId, page_no: PageNo) -> Self {
        Self { space_id, page_no }
    }

    /// Page (0, 0).
    pub fn dummy() -> Self {
        Self::new(0, 0)
    }

    /// The page id.
    pub fn get_page_id(&self) -> PageId {
        PageId { space_id: self.space_id, page_no: self.page_no }
    }
}

/// **Legacy, transitional.** A raw view of a page frame for the layers that
/// still use the pointer-based [`Page`] API (fsp, btr, page, lock, trx).
///
/// A `BufBlock` obtained from the pool owns a buffer-fix ([`PageFix`]), so
/// the frame cannot be evicted or reused while the handle (or any clone of
/// its `Arc`) is alive. It does **not** hold the page latch: callers that
/// use it must not run concurrently with other users of the same page,
/// including the background flusher. The latch protocol is enforced by the
/// guard API ([`crate::buf::buf0buf::PageReadGuard`] /
/// [`crate::buf::buf0buf::PageWriteGuard`]); these callers move to it with
/// the mtr (L3) and fsp/btr (L4/L5) rewrites.
///
/// A handle obtained in exclusive mode marks the page modified when it is
/// dropped (with [`LEGACY_UNLOGGED_LSN`]), so legacy writes are flushed
/// instead of being lost on eviction.
pub struct BufBlock {
    page: BufPage,
    frame: Frame,
    fix: Option<PageFix>,
    dirty_on_drop: bool,
}

/// LSN recorded for modifications made through legacy handles, which do
/// not generate redo yet (the mtr rewrite will supply real LSNs).
pub const LEGACY_UNLOGGED_LSN: Lsn = 1;

impl BufBlock {
    /// A view over caller-owned memory (tests). `frame` must point to
    /// `UNIV_PAGE_SIZE` bytes that outlive the block.
    pub fn new(buf_page: BufPage, frame: Frame) -> Self {
        Self { page: buf_page, frame, fix: None, dirty_on_drop: false }
    }

    pub(crate) fn from_fix(fix: PageFix, frame_addr: usize, dirty_on_drop: bool) -> Self {
        Self {
            page: BufPage::new(fix.page_id().space_id, fix.page_id().page_no),
            frame: frame_addr as Frame,
            fix: Some(fix),
            dirty_on_drop,
        }
    }

    /// Wrap in the `Arc<RwLock<_>>` the legacy callers expect.
    // The legacy view holds a raw pointer and is deliberately !Send.
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn into_shared(self) -> Arc<RwLock<BufBlock>> {
        Arc::new(RwLock::new(self))
    }

    /// The raw frame pointer.
    pub fn get_frame(&self) -> Frame {
        self.frame
    }

    /// A pointer-based page view of the frame.
    pub fn get_page(&self) -> Page {
        Page::new(self.frame)
    }

    /// The page id.
    pub fn get_page_id(&self) -> PageId {
        self.page.get_page_id()
    }

    /// The identity carrier.
    pub fn buf_block_get_page(&self) -> &BufPage {
        &self.page
    }

    /// The frame as a mutable array, through `&mut self`.
    pub fn page_frame_mut(&mut self) -> PageFrame<'_> {
        // SAFETY: `frame` points to UNIV_PAGE_SIZE bytes that stay valid
        // while this handle lives (pool frames are pinned by `fix`; test
        // frames are owned by the test). `&mut self` makes this the only
        // reference created through this handle. Exclusion against other
        // handles is the legacy caller's responsibility (see type docs).
        unsafe { PageFrame::new(&mut *(self.frame as *mut [u8; UNIV_PAGE_SIZE])) }
    }

    /// Release the buffer-fix early (legacy `fix_dec`).
    pub fn fix_dec(&mut self) {
        self.mark_dirty_if_needed();
        self.fix = None;
    }

    fn mark_dirty_if_needed(&mut self) {
        if self.dirty_on_drop
            && let Some(fix) = &self.fix
        {
            fix.note_unlogged_modification(LEGACY_UNLOGGED_LSN);
            self.dirty_on_drop = false;
        }
    }
}

impl Drop for BufBlock {
    fn drop(&mut self) {
        self.mark_dirty_if_needed();
    }
}

/// **Legacy** page request, as used by the synchronous callers.
pub struct Request<'a> {
    /// Latch the caller asked for (see [`BufBlock`] for what is enforced).
    pub rw_latch: ReadWriteLatch,
    /// The page.
    pub page_id: PageId,
    /// `BUF_GET_*`.
    pub mode: usize,
    /// The caller's mini-transaction; it keeps the page fixed until commit.
    pub mtr: &'a mut Mtr,
}
