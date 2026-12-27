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
        atomic::{AtomicBool, AtomicUsize, Ordering},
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
use crate::ut::ut0sync::{Mutex, MutexGuard};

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
    /// (`can_write`), the search goes on past any number of them.
    fn victims(
        &self,
        base: &PoolBase,
        want: usize,
        can_write: bool,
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

    /// `lru_old_blocks_pct` has changed to `ratio` (in 1/1024).
    fn set_old_ratio(&self, _ratio: usize) {}

    /// Asserts, while nobody uses the pool, that the policy knows exactly
    /// the pages in it.
    fn check_quiescent(&self, base: &PoolBase);
}

/// How many pages [`Evictor::next_victims`] looks at.
pub const LOOK: usize = 1024;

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
fn too_old(base: &PoolBase, b: DescId, first: u32, old: bool) -> bool {
    let clk = base.freed_clock.load(Ordering::Relaxed);
    if clk == 0 {
        // No eviction yet: the warm-up phase or an in-memory workload.
        return false;
    }
    let t = &base.core.tuning;
    let threshold = t.lru_old_threshold_ms();
    if threshold != 0 && old {
        if first > 0 && base.core.now_ms().wrapping_sub(first) >= threshold {
            return true;
        }
        Counters::inc(&base.core.counters.not_made_young);
        return false;
    }
    // The front quarter of the young sublist (in evictions since the
    // block was last put at the head) is not moved.
    let window = base.size() as u64
        * (BUF_LRU_OLD_RATIO_DIV - t.lru_old_ratio()) as u64
        / (BUF_LRU_OLD_RATIO_DIV as u64 * 4);
    let at_head = base.core.meta(b).lru_clock.load(Ordering::Relaxed);
    (clk & ((1 << 31) - 1)) > at_head + window
}

/// The LRU list with midpoint insertion of 1.0.6 ([`Lru`]).
#[derive(Debug)]
pub struct MidpointLru {
    list: Mutex<Lru>,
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
}

impl Evictor for MidpointLru {
    fn new(base: &PoolBase) -> Self {
        let mut list = Lru::new(base.core.len());
        list.set_old_ratio(base.core.tuning.lru_old_ratio());
        let old = list.old_flags();
        Self { list: Mutex::new(list), old }
    }

    /// `buf_LRU_add_block`; a block put at the head records the freed-page
    /// clock.
    fn insert(&self, base: &PoolBase, b: DescId, read_in: bool) {
        let (_t, mut l) = self.list();
        let clock = if l.add(b, read_in) {
            base.freed_clock.load(Ordering::Relaxed)
        } else {
            0
        };
        base.core.meta(b).lru_clock.store(clock, Ordering::Relaxed);
    }

    fn remove(&self, _base: &PoolBase, b: DescId) {
        self.list().1.remove(b);
    }

    fn accessed(&self, base: &PoolBase, b: DescId, first: u32) -> bool {
        let old = self.old[b as usize].load(Ordering::Relaxed);
        if !too_old(base, b, first, old) || base.is_scanned(b) {
            return false;
        }
        base.count_use(b);
        let (_t, mut l) = self.list();
        if l.make_young(b) {
            Counters::inc(&base.core.counters.made_young);
        }
        base.core.meta(b).lru_clock.store(
            base.freed_clock.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        true
    }

    /// From the tail of the list.
    fn victims(
        &self,
        base: &PoolBase,
        want: usize,
        can_write: bool,
    ) -> Victims {
        let (_t, l) = self.list();
        let mut v = Victims::default();
        for b in l.iter_from_tail().filter(|&b| evictable(base, b)) {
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
}

impl Clock {
    /// Number of old pages.
    pub fn n_old(&self) -> usize {
        self.n_old.load(Ordering::Relaxed)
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
        Self { hand: AtomicUsize::new(0), n_old: AtomicUsize::new(0) }
    }

    /// A page read from disk enters "old" (`buf_LRU_add_block(.., TRUE)`)
    /// once [`BUF_LRU_OLD_MIN_LEN`] pages are resident and while old pages
    /// are under `lru_old_blocks_pct` of them (1.0.6 then moves the head of
    /// the old sublist to the young one; here the new page is young
    /// instead).
    fn insert(&self, base: &PoolBase, b: DescId, read_in: bool) {
        let resident = base.n_used();
        let ratio = base.core.tuning.lru_old_ratio();
        if read_in
            && resident >= BUF_LRU_OLD_MIN_LEN
            && self.n_old() < resident * ratio / BUF_LRU_OLD_RATIO_DIV
        {
            base.core.meta(b).set_flag(F_OLD);
            self.n_old.fetch_add(1, Ordering::Relaxed);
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
            Counters::inc(&base.core.counters.made_young);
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
    ) -> Victims {
        let n = base.core.len();
        let mut v = Victims::default();
        for _ in 0..2 * n {
            let b = (self.hand.fetch_add(1, Ordering::Relaxed) % n) as DescId;
            if !evictable(base, b) {
                continue;
            }
            // Marking an unmarked page gives it one more turn, unless it is
            // old: then it is the tail of the old sublist, whatever its
            // first access did.
            if base.core.word(b).mark() && !base.core.meta(b).has_flag(F_OLD) {
                if !base.core.meta(b).has_flag(F_OWN) {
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
        let flags = &base.core.meta(b).flags;
        if flags.fetch_or(F_OLD, Ordering::AcqRel) & F_OLD == 0 {
            self.n_old.fetch_add(1, Ordering::Relaxed);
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
