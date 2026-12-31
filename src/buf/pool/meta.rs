//! Per-resident metadata: the descriptor table (design 3.4).
//!
//! `HashPool` has one descriptor per frame; `VmPool` one per resident page.
//! The fields are atomics so they can be read without the page latch
//! (e.g. by the flusher's candidate scan); their writers are documented
//! per field.

use std::sync::atomic::{
    AtomicU32 as StdAtomicU32, AtomicU64 as StdAtomicU64,
};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    innodb::innodb0types::{Lsn, PageId},
    ut::ut0sync::{AtomicU8, AtomicU32, AtomicU64, Ordering},
};

/// Index into a descriptor table.
pub type DescId = u32;

/// A frame and its [`FrameMeta::modify_clock`]. If they are the same as
/// before, the page has been in the pool all the time and no record of it
/// has moved. The clock alone doesn't tell: every frame has its own.
pub type ModifyClock = (DescId, u64);

/// Encoded "no page" value of [`FrameMeta::page_id`].
pub const NO_PAGE: u64 = u64::MAX;

/// Flag: a flush of this page is in flight (D19 rule 2).
pub const F_BEING_WRITTEN: u8 = 1 << 0;
/// Flag: the page is on the flush list.
pub const F_IN_FLUSH_LIST: u8 = 1 << 1;
/// Flag: a read of this page is in flight, or the read hook runs (the reader
/// owns X). Cleared under X.
pub const F_READ_IN: u8 = 1 << 2;
/// Flag (`Clock`): the page is "old", read from disk and not made young
/// since (the clock's analogue of the LRU old sublist).
pub const F_OLD: u8 = 1 << 3;
/// Flag: the read hook has failed half way, and the page couldn't be written
/// to be read again later, or the hook was dropped. Nobody gets the page.
pub const F_UNFINISHED: u8 = 1 << 4;
/// Flag: the page is damaged on disk, and only to be read
/// ([`BufPoolConfig::read_damaged`](super::api::BufPoolConfig::read_damaged)).
pub const F_DAMAGED: u8 = 1 << 5;
/// Flag: read-ahead has brought the page into the pool, and nobody has used it
/// yet.
pub const F_READ_AHEAD: u8 = 1 << 6;
/// Flag: the page belongs to the budget of a scan
/// ([`ScanPages`](super::scan::ScanPages)). Set under the page latch.
pub const F_OWN: u8 = 1 << 7;

/// Encode a page id as `(space << 32) | page_no`.
pub fn encode_page_id(id: PageId) -> u64 {
    (u64::from(id.space_id) << 32) | u64::from(id.page_no)
}

/// Decode [`encode_page_id`]; `None` for [`NO_PAGE`].
pub fn decode_page_id(v: u64) -> Option<PageId> {
    (v != NO_PAGE)
        .then_some(PageId { space_id: (v >> 32) as u32, page_no: v as u32 })
}

/// Metadata of one resident page. The fields with the types of `std` are
/// hints or only used under the page latch, so Shuttle needs no switch there.
#[derive(Debug)]
pub struct FrameMeta {
    /// Encoded page id; valid while resident. Written under X (miss claim,
    /// eviction).
    pub page_id: AtomicU64,
    /// LSN of the first unflushed modification; 0 = clean. Written under
    /// the flush-list mutex.
    pub oldest_modification: AtomicU64,
    /// LSN of the last modification. Written under X and the flush-list
    /// mutex.
    pub newest_modification: AtomicU64,
    /// `buf_block_modify_clock`: bumped under X on structural changes,
    /// used by optimistic cursor restore.
    pub modify_clock: StdAtomicU64,
    /// Fix count: tasks that found the frame in the page hash (`HashPool`)
    /// or had a page read into it, and are waiting for its latch. Eviction
    /// requires 0.
    pub fix: AtomicU32,
    /// `F_*` flags.
    pub flags: AtomicU8,
    /// `MidpointLru`: value of the pool's freed-page clock when the page
    /// was last added at the head of the LRU list (`freed_page_clock`,
    /// `buf_page_peek_if_too_old`). For a page read in at the midpoint, the
    /// value at that time with a mark (`AT_MIDDLE`), and it counts as 0.
    pub lru_clock: StdAtomicU64,
    /// `access_time`: [`PoolCore::now_ms`](super::core::PoolCore::now_ms)
    /// of the first access since the page entered the pool, 0 if it has
    /// not been accessed (a read-ahead page). Written by whoever latches
    /// the page first; races only lose a first-access time, as in 1.0.6.
    pub access_time: StdAtomicU32,
    /// The pool's freed-page clock, plus 1, when an eviction passed this
    /// changed page for the first time since it was used or changed. 0: none
    /// has. In `MidpointLru`, a use counts only if it moves the page.
    pub passed_at: StdAtomicU64,
}

impl Default for FrameMeta {
    fn default() -> Self {
        Self {
            page_id: AtomicU64::new(NO_PAGE),
            oldest_modification: AtomicU64::new(0),
            newest_modification: AtomicU64::new(0),
            modify_clock: StdAtomicU64::new(0),
            fix: AtomicU32::new(0),
            flags: AtomicU8::new(0),
            lru_clock: StdAtomicU64::new(0),
            access_time: StdAtomicU32::new(0),
            passed_at: StdAtomicU64::new(0),
        }
    }
}

impl FrameMeta {
    /// The page id, if resident.
    pub fn page_id(&self) -> Option<PageId> {
        decode_page_id(self.page_id.load(Ordering::Acquire))
    }

    /// `oldest_modification`.
    pub fn oldest(&self) -> Lsn {
        self.oldest_modification.load(Ordering::Acquire)
    }

    /// `newest_modification`.
    pub fn newest(&self) -> Lsn {
        self.newest_modification.load(Ordering::Acquire)
    }

    /// True if any of `f` is set.
    pub fn has_flag(&self, f: u8) -> bool {
        self.flags.load(Ordering::Acquire) & f != 0
    }

    /// Set `f`. Returns whether it was set before.
    pub fn set_flag(&self, f: u8) -> bool {
        self.flags.fetch_or(f, Ordering::AcqRel) & f != 0
    }

    /// Clear `f`.
    pub fn clear_flag(&self, f: u8) {
        self.flags.fetch_and(!f, Ordering::AcqRel);
    }

    /// Clear `f`. Returns whether it was set.
    pub fn take_flag(&self, f: u8) -> bool {
        self.flags.fetch_and(!f, Ordering::AcqRel) & f != 0
    }

    /// The page was used or changed ([`passed_at`](Self::passed_at)).
    pub fn forget_passed(&self) {
        #[cfg(test)]
        if is_planted(Plant::PassedAlthoughUsed) {
            return;
        }
        self.passed_at.store(0, Ordering::Relaxed);
    }

    /// Reset to the free state (called under X before the frame is
    /// returned to the free list).
    pub fn reset(&self) {
        self.page_id.store(NO_PAGE, Ordering::Release);
        self.oldest_modification.store(0, Ordering::Release);
        self.newest_modification.store(0, Ordering::Release);
        self.flags.store(0, Ordering::Release);
        self.access_time.store(0, Ordering::Relaxed);
        self.lru_clock.store(0, Ordering::Relaxed);
        self.passed_at.store(0, Ordering::Relaxed);
        // 1.0.6 bumps the modify clock when a block leaves the pool, so a
        // cursor that remembered (block, clock) cannot restore onto a
        // reused frame (buf_LRU_block_remove_hashed_page).
        self.modify_clock.fetch_add(1, Ordering::AcqRel);
    }
}
