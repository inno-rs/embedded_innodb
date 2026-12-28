//! The pages that a scan has to itself (`scan_pages`, not in 1.0.6).
//!
//! A scan that reads its leaves from the disk has a budget ([`ScanPages`]).
//! Once it is used up, the scan gives back its own oldest page for each new one
//! instead of asking the evictor, so it doesn't push out the pages of the
//! others. "Own" says no more than that. The pages are in the page table and
//! on the evictor's list like all others, and everybody can use them.
//!
//! A small table ([`Counts`]) estimates how often each page was used lately,
//! also of pages that aren't in the pool. A page that is about to be given back
//! stays in the pool if it was used more often than the page that the evictor
//! would take next. That is only with [`ScanMode::Counted`].
//!
//! The numbers at the beginning of this file are the whole policy. The design
//! is in `docs/design/buffer-pool.md`, 3.7b.

use std::{
    collections::VecDeque,
    fmt::Debug,
    sync::{
        Weak,
        atomic::{AtomicU64 as StdAtomicU64, AtomicUsize as StdAtomicUsize},
    },
};

#[cfg(all(test, innodb_shuttle))]
use shuttle::rand::Rng;

use super::{
    api::{LatchMode, ScanMode},
    backend::{PoolBackend, PoolBase},
    evict::{Evictor, evictable},
    meta::{DescId, F_OWN, F_READ_AHEAD, encode_page_id},
    word::TryLock,
};
use crate::{
    innodb::innodb0types::PageId,
    ut::ut0sync::{AtomicBool, AtomicU64, Mutex, Ordering},
};

/// The largest budget of a scan, in windows of the read-ahead.
const WINDOWS: usize = 2;
/// The scans that have a budget share this part of the pool in equal parts.
const SHARE_OF_ALL: usize = 8;
/// But each of them can have so many pages, even if all together then have more
/// than their share,
const MIN_PAGES: usize = 16;
/// up to this part of the pool. More scans can't have a budget.
const MAX_OF_ALL: usize = 4;
/// Scans of an index whose leaves are at most this percentage of the pool have
/// no budget. It fits, and with a budget it would come into the pool only after
/// several scans.
const FITS_PCT: usize = 100;
/// Whether others use the pool is decided again after this part of it was
/// evicted. It is more than the front quarter of the young pages, where a use
/// isn't noticed.
const OTHERS_PERIOD: usize = 4;
/// They do if they have made a page young, or were the first to use one, at
/// least once for so many evictions.
const OTHERS_LEAST: u64 = 64;
/// Counters for each frame, of 4 bits.
const COUNTERS_PER_FRAME: usize = 8;
/// The counts are halved after so many for each frame.
const COUNTS_PER_FRAME: u64 = 10;
/// How many scans can have a budget at the same time.
const SLOTS: usize = 256;

/// The budget of one scan. It is given back when this is dropped.
#[derive(Debug)]
pub struct ScanPages {
    pool: Weak<dyn ScanHost>,
    /// Names this budget in [`Budgets::owners`]. No other one ever has it.
    tag: u64,
    /// The own pages, the oldest first. A page may have left the pool, or
    /// belong to nobody any more ([`Budgets::is_own`]).
    pages: Mutex<VecDeque<(DescId, PageId)>>,
    /// A mistake that a test wants to find.
    #[cfg(test)]
    pub(crate) plant: Option<ScanPlant>,
}

/// Mistakes that the conformance suite must find.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanPlant {
    /// The budget is never used up.
    NoLimit,
    /// A scan doesn't care how many others there are.
    SharesNothing,
    /// Pages aren't compared with those of the others.
    NoComparison,
    /// A page that is held ends the search for pages to give back.
    StopsAtHeld,
    /// Changed pages stay in the budget.
    KeepsChanged,
    /// A scan that had to read a page itself gives back pages that it still
    /// needs.
    LosesUnread,
    /// Entries of the queue are never out of date.
    TrustsQueue,
    /// The end of the scan leaves its pages as they are.
    LeavesPages,
    /// The end of the scan doesn't give the budget back.
    KeepsBudget,
}

impl ScanPages {
    #[cfg(test)]
    fn has(&self, plant: ScanPlant) -> bool {
        self.plant == Some(plant)
    }

    /// The scan has finished the leaf `from` and moves to `to`. It had to read
    /// `from` itself if it `missed` it. Returns whether `to` isn't in the
    /// pool. The scan holds its latch on `from`.
    pub(crate) fn moves(
        &self,
        from: PageId,
        missed: bool,
        to: PageId,
    ) -> bool {
        let Some(pool) = self.pool.upgrade() else { return false };
        pool.scan_moves(self, from, missed, to)
    }

    /// Takes the page `id`, which the caller has latched in `b`. `false`: it
    /// belongs to a scan. Two scans can try it at once, because their latches
    /// are shared.
    pub(super) fn take(&self, base: &PoolBase, b: DescId, id: PageId) -> bool {
        let Some(budgets) = &base.budgets else { return false };
        // The owner only after the flag: only one of them sets that, and
        // nobody else changes the owner while it is set.
        if base.core.meta(b).set_flag(F_OWN) {
            return false;
        }
        budgets.owners[b as usize].store(self.tag << 1, Ordering::Release);
        self.pages.lock().push_back((b, id));
        true
    }

    /// How far its read-ahead may go now.
    pub(crate) fn window(&self) -> usize {
        self.pool.upgrade().map_or(0, |pool| pool.scan_window(self))
    }

    /// How many pages it can have now. That changes with the number of the
    /// scans and with the size of the pool.
    fn limit(&self, base: &PoolBase) -> usize {
        let Some(budgets) = &base.budgets else { return 0 };
        let n = budgets.n_scans.load(Ordering::Relaxed);
        #[cfg(test)]
        let n = match self.plant {
            Some(ScanPlant::NoLimit) => return usize::MAX,
            Some(ScanPlant::SharesNothing) => 1,
            _ => n,
        };
        let share = base.size() / SHARE_OF_ALL / n.max(1);
        share.max(MIN_PAGES).min(WINDOWS * base.scan_window())
    }

    /// Makes room for up to `n` pages, if the budget is used up. Returns how
    /// many it can take.
    pub(super) fn make_room<B: PoolBackend>(
        &self,
        pool: &B,
        n: usize,
    ) -> usize {
        let len = || self.pages.lock().len();
        let limit = self.limit(pool.base());
        let used = len();
        if used >= limit {
            give_back(pool, self, n.min(limit) + used - limit, false);
        }
        n.min(limit.saturating_sub(len()))
    }
}

impl Drop for ScanPages {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.scan_ends(self);
        }
    }
}

/// What [`ScanPages`] needs of its pool.
trait ScanHost: Send + Sync + Debug {
    /// [`ScanPages::moves`].
    fn scan_moves(
        &self,
        scan: &ScanPages,
        from: PageId,
        missed: bool,
        to: PageId,
    ) -> bool;

    /// [`ScanPages::window`].
    fn scan_window(&self, scan: &ScanPages) -> usize;

    /// The drop of the budget.
    fn scan_ends(&self, scan: &ScanPages);
}

/// Where a scan with a budget is.
#[derive(Debug, Default)]
struct Slot {
    is_taken: AtomicBool,
    /// The tag of the scan that has it, or had it last.
    tag: StdAtomicU64,
    /// The leaf that the scan is on, and the one before, which it latches again
    /// when it goes backwards (as [`encode_page_id`] plus one, 0 for none).
    at: [StdAtomicU64; 2],
}

/// What a pool with `scan_pages` has for all its scans.
#[derive(Debug)]
pub(crate) struct Budgets {
    slots: Box<[Slot]>,
    /// No slot from this one on was ever taken.
    n_slots: StdAtomicUsize,
    /// How many scans have a budget.
    n_scans: StdAtomicUsize,
    /// For each descriptor with [`F_OWN`]: the tag of the owner, and in the
    /// lowest bit whether somebody else has used the page.
    owners: Box<[AtomicU64]>,
    /// Only with [`ScanMode::Counted`].
    counts: Option<Counts>,
    others: Others,
}

/// Whether anybody but the scans that look up whole rows uses the pool.
#[derive(Debug, Default)]
struct Others {
    /// How often they have made a page young or used one for the first time,
    /// since `since`.
    n_uses: StdAtomicU64,
    /// The number of evictions when this was last decided.
    since: StdAtomicU64,
    are_idle: AtomicBool,
}

impl Budgets {
    /// For a pool with `n` descriptors.
    pub(super) fn new(mode: ScanMode, n: usize) -> Option<Self> {
        let is_counted = match mode {
            ScanMode::Off => return None,
            ScanMode::Own => false,
            ScanMode::Counted => true,
        };
        Some(Self {
            slots: (0..SLOTS).map(|_| Slot::default()).collect(),
            n_slots: StdAtomicUsize::new(0),
            n_scans: StdAtomicUsize::new(0),
            owners: (0..n).map(|_| AtomicU64::new(0)).collect(),
            counts: is_counted.then(|| Counts::new(n)),
            others: Others::default(),
        })
    }

    /// Counts a use of `id` in a pool of `frames` frames.
    fn count(&self, id: PageId, frames: usize) {
        if let Some(counts) = &self.counts {
            counts.add(id, frames);
        }
    }

    /// How often `id` was used lately. 0 if that isn't counted.
    fn count_of(&self, id: PageId) -> u64 {
        self.counts.as_ref().map_or(0, |c| c.get(id))
    }

    fn slot(&self, tag: u64) -> &Slot {
        &self.slots[tag as usize % SLOTS]
    }

    /// Whether `b` still holds `id`, as a page of `scan`.
    fn is_own(
        &self,
        base: &PoolBase,
        b: DescId,
        id: PageId,
        scan: &ScanPages,
    ) -> bool {
        #[cfg(test)]
        if scan.has(ScanPlant::TrustsQueue) {
            return true;
        }
        let m = base.core.meta(b);
        m.has_flag(F_OWN)
            && self.owners[b as usize].load(Ordering::Acquire) >> 1 == scan.tag
            && m.page_id() == Some(id)
    }

    /// Whether a scan with a budget is on the page `id` now.
    fn is_scanned(&self, id: PageId) -> bool {
        let id = encode_page_id(id) + 1;
        let n = self.n_slots.load(Ordering::Relaxed);
        self.slots[..n]
            .iter()
            .any(|s| s.at.iter().any(|a| a.load(Ordering::Relaxed) == id))
    }

    /// Everybody can take the budget, and the scan is nowhere any more.
    fn free(&self, tag: u64) {
        let slot = self.slot(tag);
        slot.at.iter().for_each(|a| a.store(0, Ordering::Relaxed));
        self.n_scans.fetch_sub(1, Ordering::Relaxed);
        slot.is_taken.store(false, Ordering::Release);
    }
}

impl PoolBase {
    /// The page in `b` (latched) belongs to a scan and was used. Counts it
    /// once if that wasn't the scan itself.
    #[cold]
    pub(super) fn own_page_used(&self, b: DescId) {
        let Some(budgets) = &self.budgets else { return };
        let Some(id) = self.core.meta(b).page_id() else { return };
        let owner = &budgets.owners[b as usize];
        let old = owner.load(Ordering::Acquire);
        let at = &budgets.slot(old >> 1).at;
        let is_own = |a: &StdAtomicU64| {
            a.load(Ordering::Relaxed) == encode_page_id(id) + 1
        };
        if old & 1 == 0
            && !at.iter().any(is_own)
            && owner.fetch_or(1, Ordering::AcqRel) & 1 == 0
        {
            budgets.count(id, self.size());
        }
    }

    /// Whether a scan with a budget is on the page in `b` now. Its visit
    /// doesn't make the page young.
    pub(super) fn is_scanned(&self, b: DescId) -> bool {
        self.budgets.as_ref().is_some_and(|budgets| {
            let id = self.core.meta(b).page_id();
            id.is_some_and(|id| budgets.is_scanned(id))
        })
    }

    /// The evictor has noticed that the page in `b`, which is no scan's own,
    /// is in use.
    pub(super) fn count_use(&self, b: DescId) {
        if let Some(budgets) = &self.budgets
            && let Some(id) = self.core.meta(b).page_id()
        {
            budgets.count(id, self.size());
        }
    }

    /// Somebody who isn't a scan that looks up whole rows has made a page young,
    /// or is its first user.
    pub(super) fn note_other_use(&self) {
        if let Some(budgets) = &self.budgets {
            budgets.others.n_uses.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Whether others need the pool, so that a scan which looks up whole rows
    /// must not make its pages young. Without them it can have all of it.
    pub(super) fn others_use_pool(&self) -> bool {
        let Some(budgets) = &self.budgets else { return false };
        let relaxed = Ordering::Relaxed;
        let Others { n_uses, since, are_idle } = &budgets.others;
        let (now, last) =
            (self.freed_clock.load(relaxed), since.load(relaxed));
        let evicted = now.saturating_sub(last);
        if evicted >= (self.size() / OTHERS_PERIOD) as u64
            // Only one of several scans decides.
            && since.compare_exchange(last, now, relaxed, relaxed).is_ok()
        {
            let n = n_uses.swap(0, relaxed);
            are_idle.store(n * OTHERS_LEAST < evicted, relaxed);
        }
        !are_idle.load(relaxed)
    }

    /// Somebody has to read `id`. A scan with a budget counts its leaves
    /// itself.
    pub(super) fn count_miss(&self, id: PageId) {
        if let Some(budgets) = &self.budgets
            && !budgets.is_scanned(id)
        {
            budgets.count(id, self.size());
        }
    }

    #[cfg(test)]
    pub(super) fn n_budgets(&self) -> usize {
        let n = |b: &Budgets| b.n_scans.load(Ordering::Relaxed);
        self.budgets.as_ref().map_or(0, n)
    }

    /// Asserts, while nobody uses the pool, that a page belongs to a scan only
    /// if that has a budget.
    pub(super) fn check_budgets(&self) {
        let Some(budgets) = &self.budgets else { return };
        for b in 0..self.core.len() as DescId {
            if self.core.meta(b).has_flag(F_OWN) {
                let tag =
                    budgets.owners[b as usize].load(Ordering::Acquire) >> 1;
                let slot = budgets.slot(tag);
                assert!(
                    slot.is_taken.load(Ordering::Acquire)
                        && slot.tag.load(Ordering::Relaxed) == tag,
                    "desc {b} belongs to a scan that has ended"
                );
            }
        }
        let taken = |s: &&Slot| s.is_taken.load(Ordering::Acquire);
        let n_taken = budgets.slots.iter().filter(taken).count();
        assert_eq!(budgets.n_scans.load(Ordering::Relaxed), n_taken);
    }
}

/// Whether an index with `n_leaves` leaves doesn't fit in the pool, and there
/// are budgets.
pub(super) fn is_large(base: &PoolBase, n_leaves: usize) -> bool {
    base.budgets.is_some() && n_leaves * 100 > base.size() * FITS_PCT
}

/// A budget for a scan of an index with `n_leaves` leaves. `None`: it needs none
/// or can't have one now.
pub(super) fn begin<B: PoolBackend>(
    pool: &std::sync::Arc<B>,
    n_leaves: usize,
) -> Option<ScanPages> {
    let base = pool.base();
    let size = base.size();
    let free = base.free_len();
    if free > base.cfg.low_watermark(size) + pool.evict_batch()
        || !is_large(base, n_leaves)
    {
        return None;
    }
    begin_always(pool)
}

/// [`begin`], whether the scan needs it or not.
pub(super) fn begin_always<B: PoolBackend>(
    pool: &std::sync::Arc<B>,
) -> Option<ScanPages> {
    let base = pool.base();
    let budgets = base.budgets.as_ref()?;
    let least = MIN_PAGES.min(WINDOWS * base.scan_window());
    let max = (base.size() / MAX_OF_ALL).checked_div(least)?;
    let relaxed = Ordering::Relaxed;
    let one_more = |n: usize| (n < max).then_some(n + 1);
    budgets.n_scans.try_update(relaxed, relaxed, one_more).ok()?;
    let is_free = |s: &Slot| {
        !s.is_taken.load(relaxed) && !s.is_taken.swap(true, Ordering::AcqRel)
    };
    let Some(i) = budgets.slots.iter().position(is_free) else {
        budgets.n_scans.fetch_sub(1, relaxed);
        return None;
    };
    budgets.n_slots.fetch_max(i + 1, relaxed);
    let slot = &budgets.slots[i];
    let last = slot.tag.load(relaxed);
    let tag = last - last % SLOTS as u64 + (SLOTS + i) as u64;
    slot.tag.store(tag, relaxed);
    let weak: Weak<B> = std::sync::Arc::downgrade(pool);
    Some(ScanPages {
        pool: weak,
        tag,
        pages: Mutex::default(),
        #[cfg(test)]
        plant: None,
    })
}

/// Evicts up to `want` own pages of `scan`, the oldest first, and returns how
/// many. Afterwards the budget may have more room than that, because it loses
/// the pages that have to stay: those that are used more than what the evictor
/// would take instead, and dirty ones.
///
/// Pages that the scan hasn't come to yet stay its own, unless
/// `also_unread`, and so do those that somebody holds.
pub(super) fn give_back<B: PoolBackend>(
    pool: &B,
    scan: &ScanPages,
    want: usize,
    also_unread: bool,
) -> usize {
    let base = pool.base();
    let core = &base.core;
    let Some(budgets) = &base.budgets else { return 0 };
    if want == 0 {
        return 0;
    }
    // One look for all of them.
    let next = match budgets.counts {
        Some(_) => pool.evictor().next_victims(base, want),
        None => Vec::new(),
    };
    let mut next = next
        .into_iter()
        .map(|b| core.meta(b).page_id().map_or(0, |id| budgets.count_of(id)))
        .peekable();
    let mut go = Vec::new();
    {
        let mut pages = scan.pages.lock();
        let mut stay = VecDeque::new();
        while go.len() < want
            && let Some((b, id)) = pages.pop_front()
        {
            let m = core.meta(b);
            if !budgets.is_own(base, b, id, scan) {
                continue;
            }
            let is_changed = m.oldest() != 0;
            #[cfg(test)]
            let is_changed = is_changed && !scan.has(ScanPlant::KeepsChanged);
            if is_changed {
                m.clear_flag(F_OWN);
                continue;
            }
            let is_unread = m.has_flag(F_READ_AHEAD) && !also_unread;
            let here = budgets.slot(scan.tag).at[0].load(Ordering::Relaxed);
            if is_unread
                || !evictable(base, b)
                || here == encode_page_id(id) + 1
            {
                stay.push_back((b, id));
                #[cfg(test)]
                if scan.has(ScanPlant::StopsAtHeld) {
                    break;
                }
                continue;
            }
            let count = budgets.count_of(id);
            #[cfg(test)]
            let count =
                if scan.has(ScanPlant::NoComparison) { 0 } else { count };
            // In a tie the page of the scan goes.
            if next.next_if(|&other| count > other).is_some() {
                m.clear_flag(F_OWN);
                continue;
            }
            go.push((b, id));
        }
        while let Some(page) = stay.pop_back() {
            pages.push_front(page);
        }
    }
    // Others have time to change or pin such a page, which hardly happens by
    // chance.
    #[cfg(all(test, innodb_shuttle))]
    {
        let steps = shuttle::rand::thread_rng().gen_range(0..100);
        (0..steps).for_each(|_| shuttle::thread::yield_now());
    }
    // Meanwhile a frame can have got another page. Then that one goes, if it can.
    // This is harmless: under the X latch, all pools check the page that is
    // there now, as for a victim of the evictor. They also take it out of
    // `unused_ahead` if it was read ahead (`PoolCore::note_evicted`).
    let n = pool.evict(go.iter().map(|&(b, _)| b));
    base.count_evictions(n);
    if n < go.len() {
        // Somebody has latched them in the meantime.
        let is_left =
            |&(b, id): &(DescId, PageId)| budgets.is_own(base, b, id, scan);
        let mut pages = scan.pages.lock();
        for page in go.into_iter().filter(is_left).rev() {
            pages.push_front(page);
        }
    }
    n
}

impl<B: PoolBackend> ScanHost for B {
    fn scan_moves(
        &self,
        scan: &ScanPages,
        from: PageId,
        missed: bool,
        to: PageId,
    ) -> bool {
        let base = self.base();
        let Some(budgets) = &base.budgets else { return false };
        budgets.count(from, base.size());
        let mut is_new = false;
        if missed
            && let Some(found) = self.lookup(from)
            // The latch of the scan keeps it where it is.
            && base.core.meta(found.page.b).page_id() == Some(from)
        {
            is_new = scan.take(base, found.page.b, from);
        }
        let at = &budgets.slot(scan.tag).at;
        at[1].store(encode_page_id(from) + 1, Ordering::Relaxed);
        at[0].store(encode_page_id(to) + 1, Ordering::Relaxed);
        let over = || scan.pages.lock().len().saturating_sub(scan.limit(base));
        if is_new && over() > 0 {
            // Several at once are cheaper for the vmcache pool.
            let n = self.evict_batch().min(scan.limit(base) / 4);
            let also_unread = false;
            #[cfg(test)]
            let also_unread = scan.has(ScanPlant::LosesUnread);
            give_back(self, scan, over().max(n), also_unread);
            // The scan will need these, so they go only if nothing else does.
            give_back(self, scan, over(), true);
        }
        !self.peek(to)
    }

    /// Half of the budget, so that there is room for pages that the scan has
    /// read.
    fn scan_window(&self, scan: &ScanPages) -> usize {
        (scan.limit(self.base()) / 2).max(1)
    }

    /// What is left becomes common, but the evictor takes it first, unless
    /// somebody else has used it.
    fn scan_ends(&self, scan: &ScanPages) {
        let base = self.base();
        let Some(budgets) = &base.budgets else { return };
        let pages = std::mem::take(&mut *scan.pages.lock());
        #[cfg(test)]
        let pages = match scan.plant {
            Some(ScanPlant::KeepsBudget) => return,
            Some(ScanPlant::LeavesPages) => VecDeque::new(),
            _ => pages,
        };
        // The oldest page is the last to be moved, and the first to go.
        for (b, id) in pages.into_iter().rev() {
            // With the latch the page can't leave the pool. If somebody holds
            // it, it is in use.
            let shared = LatchMode::Shared;
            let is_latched =
                base.core.try_lock(b, shared) == TryLock::Acquired;
            if budgets.is_own(base, b, id, scan) {
                base.core.meta(b).clear_flag(F_OWN);
                let owner = &budgets.owners[b as usize];
                if is_latched && owner.load(Ordering::Acquire) & 1 == 0 {
                    self.evictor().make_last(base, b);
                }
            }
            if is_latched {
                base.core.release(b, shared);
            }
        }
        budgets.free(scan.tag);
    }
}

/// How often pages were used lately (a count-min sketch): each page has
/// [`ROWS`](Self::ROWS) counters of 4 bits, which it shares with others, and
/// the smallest one counts. All of them are in one cache line. Counts can get
/// lost when several tasks change a word at once.
#[derive(Debug)]
struct Counts {
    lines: Box<[Line]>,
    /// Since the last time that all were halved.
    n_added: StdAtomicU64,
}

#[derive(Debug, Default)]
#[repr(align(64))]
struct Line([StdAtomicU64; 8]);

impl Counts {
    /// Each one has a quarter of the line.
    const ROWS: usize = 4;
    const MAX: u64 = 15;

    fn new(frames: usize) -> Self {
        let n = (frames * COUNTERS_PER_FRAME).div_ceil(8 * 16);
        Self {
            lines: (0..n).map(|_| Line::default()).collect(),
            n_added: StdAtomicU64::new(0),
        }
    }

    /// The words of `id`, with the lowest bit of its counter in each.
    fn places(
        &self,
        id: PageId,
    ) -> impl Iterator<Item = (&StdAtomicU64, u32)> {
        // The end of splitmix64.
        let mut h = encode_page_id(id).wrapping_add(0x9e37_79b9_7f4a_7c15);
        h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        let line = ((h >> 32) * self.lines.len() as u64) >> 32;
        let words = &self.lines[line as usize].0;
        (0..Self::ROWS).map(move |row| {
            // One of the 32 counters in the two words of the row.
            let i = (h >> (5 * row)) as usize & 31;
            (&words[2 * row + i / 16], 4 * (i as u32 % 16))
        })
    }

    /// Counts a use of `id` in a pool of `frames` frames.
    fn add(&self, id: PageId, frames: usize) {
        let relaxed = Ordering::Relaxed;
        for (word, bit) in self.places(id) {
            let old = word.load(relaxed);
            if (old >> bit) & Self::MAX < Self::MAX {
                let new = old + (1 << bit);
                let _ = word.compare_exchange(old, new, relaxed, relaxed);
            }
        }
        let limit = COUNTS_PER_FRAME * frames as u64;
        if self.n_added.fetch_add(1, relaxed) + 1 >= limit
            && self.n_added.swap(0, relaxed) >= limit
        {
            self.halve();
        }
    }

    fn halve(&self) {
        for word in self.lines.iter().flat_map(|l| &l.0) {
            let half = |w: u64| Some((w >> 1) & 0x7777_7777_7777_7777);
            let relaxed = Ordering::Relaxed;
            let _ = word.try_update(relaxed, relaxed, half);
        }
    }

    fn get(&self, id: PageId) -> u64 {
        self.places(id)
            .map(|(w, bit)| (w.load(Ordering::Relaxed) >> bit) & Self::MAX)
            .min()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(page_no: u32) -> PageId {
        PageId { space_id: 7, page_no }
    }

    /// Pages used often have higher counts than those used once, and the
    /// counts are halved now and then.
    #[test]
    fn counts_tell_often_from_once() {
        let c = Counts::new(1024);
        assert_eq!(c.lines.len() * 64, 4 * 1024, "4 bytes for each frame");
        for n in 0..100 {
            for _ in 0..8 {
                c.add(page(n), 1024);
            }
        }
        for n in 1000..1500 {
            c.add(page(n), 1024);
        }
        assert!((0..100).all(|n| c.get(page(n)) >= 8));
        let once = (1000..1500).filter(|&n| c.get(page(n)) < 8).count();
        assert!(once > 480, "only {once} of 500 pages have a small count");

        let before: Vec<_> = (0..100).map(|n| c.get(page(n))).collect();
        c.halve();
        for (n, old) in before.into_iter().enumerate() {
            assert_eq!(c.get(page(n as u32)), old / 2);
        }
        for _ in 0..40 {
            c.add(page(1), 1024);
        }
        assert_eq!(c.get(page(1)), 15);
    }

    /// After 10 counts for each frame, all are halved.
    #[test]
    fn counts_get_old() {
        let c = Counts::new(64);
        for _ in 0..12 {
            c.add(page(1), 64);
        }
        let old = c.get(page(1));
        assert_eq!(old, 12);
        // Too high to be raised by the others: they are many, so what is
        // tested is that the sum starts again.
        for n in 0..640 - 12 {
            c.add(page(100 + n), 64);
        }
        assert_eq!(c.n_added.load(Ordering::Relaxed), 0);
        assert!(c.get(page(1)) <= 7);
    }
}
