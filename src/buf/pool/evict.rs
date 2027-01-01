//! Which page leaves the pool next: [`Evictor`], and the policies.
//!
//! A policy knows pages by descriptor. The pool tells it when a page
//! enters, is accessed and leaves, and asks it for victims; latching them,
//! writing the dirty ones and freeing their memory is the pool's work
//! ([`Pool`](super::Pool)). Each policy works with every
//! [`PoolBackend`](super::PoolBackend):
//!
//! * [`MidpointLru`]: the LRU list of 1.0.6, exact, under one mutex.
//! * [`Clock`]: approximates it with a sweep over the descriptors; no lock
//!   and no list to maintain on a hit.

use std::{
    fmt::Debug,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use super::{
    backend::PoolBase,
    core::Counters,
    lru::{BUF_LRU_OLD_MIN_LEN, BUF_LRU_OLD_RATIO_DIV, Lru},
    meta::{DescId, F_BEING_WRITTEN, F_OLD, F_OWN, F_READ_IN},
    sync::{LockLevel, OrderToken},
    word::LockState,
};
use crate::ut::ut0sync::{MutexGuard, SpinMutex};

/// A page replacement policy.
///
/// The methods take the state shared by all pools: page metadata, state
/// words, settings and counters.
pub trait Evictor: Send + Sync + Debug + 'static {
    /// The policy for a pool that is still empty.
    fn new(base: &PoolBase) -> Self;

    /// `b` (X held) holds a page now; `read_in`: it is being read from
    /// disk, otherwise it was created.
    fn insert(&self, base: &PoolBase, b: DescId, read_in: bool);

    /// The page in `b` (X held) is leaving the pool.
    fn remove(&self, base: &PoolBase, b: DescId);

    /// The page in `b` was accessed by a task that holds its latch; its
    /// first access was at `first` (0: this is the first). Returns whether
    /// this access made the page young.
    fn accessed(&self, base: &PoolBase, b: DescId, first: u32) -> bool;

    /// The page in `b` was read in although nobody asked for it yet.
    fn read_ahead(&self, _base: &PoolBase, _b: DescId) {}

    /// Up to `want` clean pages to evict, best first, and up to
    /// `flush_batch` dirty ones found on the way. A page counts only if
    /// [`evictable`] says so. If the dirty ones can't be written
    /// (`can_write`), the search goes on past any number of them. It ends
    /// after `look` pages.
    fn victims(
        &self,
        base: &PoolBase,
        want: usize,
        can_write: bool,
        look: usize,
    ) -> Victims;

    /// Whether `b`, which [`victims`](Self::victims) returned, has not
    /// been accessed since.
    fn still_victim(&self, _base: &PoolBase, _b: DescId) -> bool {
        true
    }

    /// The pages that [`victims`](Self::victims) would probably return next,
    /// up to `want` of them, without those that belong to scans. It changes
    /// nothing, and looks at [`LOOK`] pages at most.
    fn next_victims(&self, _base: &PoolBase, _want: usize) -> Vec<DescId> {
        Vec::new()
    }

    /// The page in `b` (latched) is the first to go from now on.
    fn make_last(&self, _base: &PoolBase, _b: DescId) {}

    /// The page in `b` (latched) was used, but that doesn't make it young. If
    /// it is old, it is the last of the old ones to go.
    fn to_middle(&self, _base: &PoolBase, _b: DescId) {}

    /// `lru_old_blocks_pct` has changed to `ratio` (in 1/1024).
    fn set_old_ratio(&self, _ratio: usize) {}

    /// Asserts, while nobody uses the pool, that the policy knows exactly
    /// the pages in it.
    fn check_quiescent(&self, base: &PoolBase);
}

/// How many pages [`Evictor::next_victims`] looks at.
pub const LOOK: usize = 1024;

/// How many pages a task looks at that needs a frame while it holds latches.
pub const LOOK_LATCHED: usize = 64;

/// A page that a scan uses again stays where it is in the old part of the LRU list
/// until this part of the old pages has been evicted since it came to the front of
/// them. Otherwise each use would take the mutex of the list.
const MOVES_AFTER: usize = 2;

/// In `lru_clock` of a page of [`MidpointLru`]: it came to the front of the old
/// part then, not to the head of the list.
const AT_MIDDLE: u64 = 1 << 63;

/// Pages to evict, clean and dirty.
#[derive(Debug, Default)]
pub struct Victims {
    /// Pages that can go at once.
    pub clean: Vec<DescId>,
    /// Pages that must be written first.
    pub dirty: Vec<DescId>,
}

impl Victims {
    /// Adds `b` to its list unless that is full.
    fn push(&mut self, base: &PoolBase, b: DescId, want: usize) {
        if base.core.meta(b).oldest() == 0 {
            if self.clean.len() < want {
                self.clean.push(b);
            }
        } else if self.dirty.len() < base.cfg.flush_batch {
            self.dirty.push(b);
        }
    }

    /// Whether the search can end: with enough clean pages, or with a full
    /// batch of dirty ones that can be written. Otherwise, once hardly any
    /// page is clean, each search would go over all pages.
    fn is_enough(
        &self,
        base: &PoolBase,
        want: usize,
        can_write: bool,
    ) -> bool {
        self.clean.len() >= want
            || can_write && self.dirty.len() >= base.cfg.flush_batch
    }
}

/// Whether the page in `b` could leave the pool right now: not latched,
/// waited for, being read or being written. A hint; the pool checks again
/// under the latch.
pub fn evictable(base: &PoolBase, b: DescId) -> bool {
    let m = base.core.meta(b);
    m.fix.load(Ordering::Relaxed) == 0
        && !m.has_flag(F_BEING_WRITTEN | F_READ_IN)
        && matches!(
            base.core.word(b).load().state(),
            LockState::Unlocked | LockState::Marked
        )
}

/// `buf_page_peek_if_too_old`: whether an access to `b`, which was first
/// accessed at `first`, should make it young.
#[inline(always)]
fn too_old(base: &PoolBase, b: DescId, first: u32, old: bool) -> bool {
    let clk = base.freed_clock.load(Ordering::Relaxed);
    // No eviction yet: the warm-up phase or an in-memory workload.
    clk != 0 && too_old_at(base, b, first, old, clk)
}

/// [`too_old`] once pages are evicted: `clk` of them until now.
#[inline(never)]
fn too_old_at(
    base: &PoolBase,
    b: DescId,
    first: u32,
    old: bool,
    clk: u64,
) -> bool {
    let t = &base.core.tuning;
    let threshold = t.lru_old_threshold_ms();
    if threshold != 0 && old {
        if first > 0 && base.core.now_ms().wrapping_sub(first) >= threshold {
            return true;
        }
        Counters::inc(&base.core.counters.mine().not_made_young);
        return false;
    }
    // The front quarter of the young sublist (in evictions since the
    // block was last put at the head) is not moved.
    let window = base.size() as u64
        * (BUF_LRU_OLD_RATIO_DIV - t.lru_old_ratio()) as u64
        / (BUF_LRU_OLD_RATIO_DIV as u64 * 4);
    let at_head = base.core.meta(b).lru_clock.load(Ordering::Relaxed);
    let at_head = if at_head & AT_MIDDLE == 0 { at_head } else { 0 };
    (clk & ((1 << 31) - 1)) > at_head + window
}

/// The LRU list with midpoint insertion of 1.0.6 ([`Lru`]).
#[derive(Debug)]
pub struct MidpointLru {
    /// All misses, and hits of pages that are no longer near the head.
    list: SpinMutex<Lru>,
    /// The list's "old" flags (`bpage->old`), read on hits without the
    /// mutex.
    old: Arc<[AtomicBool]>,
}

impl MidpointLru {
    fn list(&self) -> (OrderToken, MutexGuard<'_, Lru>) {
        let t = OrderToken::new(LockLevel::Lists);
        (t, self.list.lock())
    }

    /// The pages from the most recently used one, with their "old" flags.
    pub(crate) fn order(&self) -> Vec<(DescId, bool)> {
        let (_t, l) = self.list();
        l.iter_from_head().map(|b| (b, l.is_old(b))).collect()
    }

    /// `buf_page_make_young`, unless a scan is on the page. Returns whether it
    /// was moved.
    #[cold]
    fn make_young(&self, base: &PoolBase, b: DescId) -> bool {
        if base.is_scanned(b) {
            return false;
        }
        base.count_use(b);
        let (_t, mut l) = self.list();
        if l.make_young(b) {
            Counters::inc(&base.core.counters.mine().made_young);
        }
        let m = base.core.meta(b);
        m.forget_passed();
        let clock = base.freed_clock.load(Ordering::Relaxed);
        m.lru_clock.store(clock, Ordering::Relaxed);
        true
    }
}

impl Evictor for MidpointLru {
    fn new(base: &PoolBase) -> Self {
        let mut list = Lru::new(base.core.len());
        list.set_old_ratio(base.core.tuning.lru_old_ratio());
        let old = list.old_flags();
        Self { list: SpinMutex::new(list), old }
    }

    /// `buf_LRU_add_block`; a block put at the head records the freed-page
    /// clock.
    fn insert(&self, base: &PoolBase, b: DescId, read_in: bool) {
        let (_t, mut l) = self.list();
        let now = base.freed_clock.load(Ordering::Relaxed);
        let clock = if l.add(b, read_in) { now } else { now | AT_MIDDLE };
        base.core.meta(b).lru_clock.store(clock, Ordering::Relaxed);
    }

    fn remove(&self, _base: &PoolBase, b: DescId) {
        self.list().1.remove(b);
    }

    #[inline(always)]
    fn accessed(&self, base: &PoolBase, b: DescId, first: u32) -> bool {
        let old = self.old[b as usize].load(Ordering::Relaxed);
        too_old(base, b, first, old) && self.make_young(base, b)
    }

    /// From the tail of the list.
    fn victims(
        &self,
        base: &PoolBase,
        want: usize,
        can_write: bool,
        look: usize,
    ) -> Victims {
        let (_t, l) = self.list();
        let mut v = Victims::default();
        let last = l.iter_from_tail().take(look);
        for b in last.filter(|&b| evictable(base, b)) {
            v.push(base, b, want);
            if v.is_enough(base, want, can_write) {
                break;
            }
        }
        v
    }

    fn next_victims(&self, base: &PoolBase, want: usize) -> Vec<DescId> {
        let (_t, l) = self.list();
        l.iter_from_tail()
            .take(LOOK)
            .filter(|&b| evictable(base, b))
            .filter(|&b| !base.core.meta(b).has_flag(F_OWN))
            .take(want)
            .collect()
    }

    fn make_last(&self, base: &PoolBase, b: DescId) {
        let (_t, mut l) = self.list();
        l.make_last(b);
        base.core.meta(b).lru_clock.store(0, Ordering::Relaxed);
    }

    fn to_middle(&self, base: &PoolBase, b: DescId) {
        if !self.old[b as usize].load(Ordering::Relaxed) {
            return;
        }
        let lru_clock = &base.core.meta(b).lru_clock;
        let (now, at) = (
            base.freed_clock.load(Ordering::Relaxed),
            lru_clock.load(Ordering::Relaxed),
        );
        let n_old = base.size() * base.core.tuning.lru_old_ratio()
            / BUF_LRU_OLD_RATIO_DIV;
        if at & AT_MIDDLE != 0
            && now.saturating_sub(at & !AT_MIDDLE)
                < (n_old / MOVES_AFTER) as u64
        {
            return;
        }
        let (_t, mut l) = self.list();
        if l.is_old(b) {
            l.remove(b);
            l.insert_old(b);
            lru_clock.store(now | AT_MIDDLE, Ordering::Relaxed);
            base.core.meta(b).forget_passed();
        }
    }

    fn set_old_ratio(&self, ratio: usize) {
        self.list().1.set_old_ratio(ratio);
    }

    fn check_quiescent(&self, base: &PoolBase) {
        let (_t, l) = self.list();
        if let Err(e) = l.validate() {
            panic!("LRU invalid: {e}");
        }
        for b in 0..base.core.len() as DescId {
            let resident = base.core.meta(b).page_id().is_some();
            assert_eq!(l.contains(b), resident, "desc {b} on the LRU list");
        }
    }
}

/// A clock with second chance over the descriptors. The hand marks the
/// state word of an unlatched page, and the next access unmarks it, so a
/// page that the hand finds marked was not used for one turn. Pages read
/// from disk are "old" ([`F_OLD`]) until they prove useful, as on the LRU
/// list; an old page gets no second chance.
#[derive(Debug)]
pub struct Clock {
    hand: AtomicUsize,
    /// Pages with `F_OLD` (`LRU_old_len`).
    n_old: AtomicUsize,
    /// `freed_clock` when a scan last looked up a row for which it doesn't make
    /// the page young, plus one. 0: never.
    rows_at: AtomicU64,
}

impl Clock {
    /// Number of old pages.
    pub fn n_old(&self) -> usize {
        self.n_old.load(Ordering::Relaxed)
    }

    /// How many pages are old at most (`lru_old_blocks_pct`), except for those
    /// that a scan has used first.
    fn most_old(base: &PoolBase) -> usize {
        let ratio = base.core.tuning.lru_old_ratio();
        base.n_used() * ratio / BUF_LRU_OLD_RATIO_DIV
    }

    /// While scans look up whole rows, the others don't age, as in the young part
    /// of the LRU list, as long as there are enough old pages.
    fn spares_young(&self, base: &PoolBase) -> bool {
        let at = self.rows_at.load(Ordering::Relaxed);
        let now = base.freed_clock.load(Ordering::Relaxed) + 1;
        at > 0
            && now.saturating_sub(at) <= base.size() as u64 / 8
            && self.n_old() > Self::most_old(base) / 2
    }

    fn set_old(&self, base: &PoolBase, b: DescId) {
        let flags = &base.core.meta(b).flags;
        if flags.fetch_or(F_OLD, Ordering::AcqRel) & F_OLD == 0 {
            self.n_old.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Clears `F_OLD` of `b`; whether it was set.
    fn clear_old(&self, base: &PoolBase, b: DescId) -> bool {
        let flags = &base.core.meta(b).flags;
        let was = flags.fetch_and(!F_OLD, Ordering::AcqRel) & F_OLD != 0;
        if was {
            self.n_old.fetch_sub(1, Ordering::Relaxed);
        }
        was
    }
}

impl Evictor for Clock {
    fn new(_base: &PoolBase) -> Self {
        Self {
            hand: AtomicUsize::new(0),
            n_old: AtomicUsize::new(0),
            rows_at: AtomicU64::new(0),
        }
    }

    /// A page read from disk enters "old" (`buf_LRU_add_block(.., TRUE)`)
    /// once [`BUF_LRU_OLD_MIN_LEN`] pages are resident and while old pages
    /// are under `lru_old_blocks_pct` of them (1.0.6 then moves the head of
    /// the old sublist to the young one; here the new page is young
    /// instead).
    fn insert(&self, base: &PoolBase, b: DescId, read_in: bool) {
        if read_in
            && base.n_used() >= BUF_LRU_OLD_MIN_LEN
            && self.n_old() < Self::most_old(base)
        {
            self.set_old(base, b);
        }
    }

    fn remove(&self, base: &PoolBase, b: DescId) {
        self.clear_old(base, b);
    }

    /// The latch has already unmarked the page.
    fn accessed(&self, base: &PoolBase, b: DescId, first: u32) -> bool {
        if !base.core.meta(b).has_flag(F_OLD)
            || !too_old(base, b, first, true)
            || base.is_scanned(b)
        {
            return false;
        }
        if self.clear_old(base, b) {
            Counters::inc(&base.core.counters.mine().made_young);
        }
        true
    }

    /// Marked, so that only an access gives the page a second chance.
    fn read_ahead(&self, base: &PoolBase, b: DescId) {
        base.core.word(b).mark();
    }

    fn victims(
        &self,
        base: &PoolBase,
        want: usize,
        can_write: bool,
        look: usize,
    ) -> Victims {
        let n = base.core.len();
        let mut v = Victims::default();
        let spares_young = self.spares_young(base);
        let turns = if spares_young { 3 } else { 2 };
        for i in 0..look.min(turns * n) {
            let b = (self.hand.fetch_add(1, Ordering::Relaxed) % n) as DescId;
            if !evictable(base, b) {
                continue;
            }
            let m = base.core.meta(b);
            let is_used = base.core.word(b).mark();
            if is_used {
                m.forget_passed();
            }
            if spares_young && i < n && !m.has_flag(F_OLD) {
                // It was used since the last turn, and not by such a scan.
                if is_used {
                    base.note_other_use();
                }
                continue;
            }
            // Marking an unmarked page gives it one more turn, unless it is
            // old: then it is the tail of the old sublist, whatever its
            // first access did.
            if is_used && !m.has_flag(F_OLD) {
                if !m.has_flag(F_OWN) {
                    base.count_use(b);
                }
                continue;
            }
            v.push(base, b, want);
            if v.is_enough(base, want, can_write) {
                break;
            }
        }
        v
    }

    fn next_victims(&self, base: &PoolBase, want: usize) -> Vec<DescId> {
        let n = base.core.len();
        let hand = self.hand.load(Ordering::Relaxed);
        let goes = |&b: &DescId| {
            let m = base.core.meta(b);
            evictable(base, b)
                && !m.has_flag(F_OWN)
                && (m.has_flag(F_OLD) || self.still_victim(base, b))
        };
        (0..n.min(LOOK))
            .map(|i| (hand.wrapping_add(i) % n) as DescId)
            .filter(goes)
            .take(want)
            .collect()
    }

    /// Old, so that the hand takes it when it comes by.
    fn make_last(&self, base: &PoolBase, b: DescId) {
        self.set_old(base, b);
    }

    /// Old if it was used for the first time. A page that isn't old then came
    /// in while there were enough old ones.
    fn to_middle(&self, base: &PoolBase, b: DescId) {
        let now = base.freed_clock.load(Ordering::Relaxed) + 1;
        self.rows_at.store(now, Ordering::Relaxed);
        if base.core.meta(b).access_time.load(Ordering::Relaxed) == 0 {
            self.set_old(base, b);
        }
    }

    fn still_victim(&self, base: &PoolBase, b: DescId) -> bool {
        base.core.word(b).load().state() == LockState::Marked
    }

    fn check_quiescent(&self, base: &PoolBase) {
        let old = (0..base.core.len() as DescId)
            .filter(|&b| base.core.meta(b).has_flag(F_OLD))
            .count();
        assert_eq!(self.n_old(), old, "old pages miscounted");
    }
}
