//! LRU replacement list with midpoint insertion, as 1.0.6.
//!
//! ref: buf/buf0lru.c. The list runs from the most recently used block
//! (head) to the least recently used one (tail). Once it holds
//! [`BUF_LRU_OLD_MIN_LEN`] blocks, its tail part is the *old* sublist,
//! starting at `LRU_old`: about `old_ratio / BUF_LRU_OLD_RATIO_DIV` of the
//! list (`lru_old_blocks_pct`, default 3/8), kept within
//! [`BUF_LRU_OLD_TOLERANCE`] of that length and leaving at least
//! [`BUF_LRU_NON_OLD_MIN_LEN`] young blocks (`buf_LRU_old_adjust_len`).
//! Pages read from disk enter at the head of the old sublist (the
//! "midpoint", `buf_LRU_add_block(bpage, TRUE)`); created pages and pages
//! made young (`buf_LRU_make_block_young`) enter at the head. A one-off
//! scan stays in the old sublist only if `lru_block_access_recency` is set:
//! with its default of 0, the first access to a page read after the pool
//! has warmed up makes it young, as in 1.0.6. A shorter list
//! has no old sublist and every block enters at the head.
//!
//! The list is index based (block ids into the pool's block array), with
//! O(1) insert, remove and move and no `unsafe`. It lives in
//! [`MidpointLru`](super::evict::MidpointLru) under a mutex (lock level L2); the "old" flags are atomics
//! shared with the pool ([`Lru::old_flags`]) so the hit path can read them
//! without that mutex, as 1.0.6 reads `bpage->old` without the pool mutex
//! in `buf_page_peek_if_too_old`.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::meta::DescId as BlockId;

/// `BUF_LRU_OLD_RATIO_DIV`: the old ratio is in units of 1/1024.
pub const BUF_LRU_OLD_RATIO_DIV: usize = 1024;
/// `BUF_LRU_OLD_RATIO_MIN`.
pub const BUF_LRU_OLD_RATIO_MIN: usize = 51;
/// `BUF_LRU_OLD_RATIO_MAX`.
pub const BUF_LRU_OLD_RATIO_MAX: usize = BUF_LRU_OLD_RATIO_DIV;
/// `BUF_LRU_OLD_MIN_LEN`: the old sublist exists only in a list of at
/// least this many blocks (8 MiB of 16 KiB pages).
pub const BUF_LRU_OLD_MIN_LEN: usize = 512;
/// `BUF_LRU_OLD_TOLERANCE`.
pub const BUF_LRU_OLD_TOLERANCE: usize = 20;
/// `BUF_LRU_NON_OLD_MIN_LEN`.
pub const BUF_LRU_NON_OLD_MIN_LEN: usize = 5;
/// The default `lru_old_blocks_pct` (`3 * 100 / 8`).
pub const DEFAULT_OLD_BLOCKS_PCT: usize = 37;

/// `buf_LRU_old_ratio_update`: the old ratio (in 1/1024) for
/// `lru_old_blocks_pct = old_pct`, clamped to
/// `BUF_LRU_OLD_RATIO_MIN..=MAX`, and the percentage it stands for (what
/// `ib_cfg_get` then returns).
pub fn old_ratio_for_pct(old_pct: usize) -> (usize, usize) {
    let ratio = (old_pct * BUF_LRU_OLD_RATIO_DIV / 100)
        .clamp(BUF_LRU_OLD_RATIO_MIN, BUF_LRU_OLD_RATIO_MAX);
    let pct =
        (ratio as f64 * 100.0 / BUF_LRU_OLD_RATIO_DIV as f64 + 0.5) as usize;
    (ratio, pct)
}

const NIL: u32 = u32::MAX;

/// The LRU list. Head = most recently used.
#[derive(Debug)]
pub struct Lru {
    prev: Vec<u32>,
    next: Vec<u32>,
    in_list: Vec<bool>,
    /// `bpage->old`, readable without the list's mutex.
    old: Arc<[AtomicBool]>,
    head: u32,
    tail: u32,
    len: usize,
    /// `buf_pool->LRU_old`: the first old block, `NIL` while the list is
    /// shorter than `min_len`.
    lru_old: u32,
    /// `buf_pool->LRU_old_len`.
    old_len: usize,
    /// `buf_LRU_old_ratio`.
    ratio: usize,
    /// [`BUF_LRU_OLD_MIN_LEN`] (smaller in unit tests).
    min_len: usize,
}

impl Lru {
    /// An empty list able to hold block ids `0..capacity`, with the
    /// default old ratio.
    pub fn new(capacity: usize) -> Self {
        Self::with_min_len(capacity, BUF_LRU_OLD_MIN_LEN)
    }

    /// Like [`Lru::new`] with another `BUF_LRU_OLD_MIN_LEN` (at least
    /// `BUF_LRU_OLD_TOLERANCE + BUF_LRU_NON_OLD_MIN_LEN + 1`; tests).
    pub fn with_min_len(capacity: usize, min_len: usize) -> Self {
        assert!(min_len > BUF_LRU_OLD_TOLERANCE + BUF_LRU_NON_OLD_MIN_LEN);
        Self {
            prev: vec![NIL; capacity],
            next: vec![NIL; capacity],
            in_list: vec![false; capacity],
            old: (0..capacity).map(|_| AtomicBool::new(false)).collect(),
            head: NIL,
            tail: NIL,
            len: 0,
            lru_old: NIL,
            old_len: 0,
            ratio: old_ratio_for_pct(DEFAULT_OLD_BLOCKS_PCT).0,
            min_len,
        }
    }

    /// The "old" flags, by block id, for lock-free reads.
    pub fn old_flags(&self) -> Arc<[AtomicBool]> {
        self.old.clone()
    }

    /// Number of blocks on the list.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True if the list is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of blocks on the old sublist.
    pub fn old_len(&self) -> usize {
        self.old_len
    }

    /// The old ratio in 1/1024.
    pub fn old_ratio(&self) -> usize {
        self.ratio
    }

    /// True if `id` is on the list.
    pub fn contains(&self, id: BlockId) -> bool {
        self.in_list[id as usize]
    }

    /// True if `id` is on the old sublist.
    pub fn is_old(&self, id: BlockId) -> bool {
        self.old[id as usize].load(Ordering::Relaxed)
    }

    fn set_old(&self, id: u32, old: bool) {
        self.old[id as usize].store(old, Ordering::Relaxed);
    }

    /// `buf_LRU_old_ratio_update(.., adjust = TRUE)` with a ratio from
    /// [`old_ratio_for_pct`].
    pub fn set_old_ratio(&mut self, ratio: usize) {
        let ratio = ratio.clamp(BUF_LRU_OLD_RATIO_MIN, BUF_LRU_OLD_RATIO_MAX);
        if ratio != self.ratio {
            self.ratio = ratio;
            if self.len >= self.min_len {
                self.adjust_len();
            }
        }
    }

    fn unlink(&mut self, id: u32) {
        let (p, n) = (self.prev[id as usize], self.next[id as usize]);
        if p != NIL {
            self.next[p as usize] = n;
        } else {
            self.head = n;
        }
        if n != NIL {
            self.prev[n as usize] = p;
        } else {
            self.tail = p;
        }
        self.prev[id as usize] = NIL;
        self.next[id as usize] = NIL;
        self.in_list[id as usize] = false;
        self.len -= 1;
    }

    fn push_head(&mut self, id: u32) {
        self.prev[id as usize] = NIL;
        self.next[id as usize] = self.head;
        if self.head != NIL {
            self.prev[self.head as usize] = id;
        } else {
            self.tail = id;
        }
        self.head = id;
        self.in_list[id as usize] = true;
        self.len += 1;
    }

    fn insert_after(&mut self, at: u32, id: u32) {
        let n = self.next[at as usize];
        self.prev[id as usize] = at;
        self.next[id as usize] = n;
        self.next[at as usize] = id;
        if n != NIL {
            self.prev[n as usize] = id;
        } else {
            self.tail = id;
        }
        self.in_list[id as usize] = true;
        self.len += 1;
    }

    /// `buf_LRU_old_adjust_len`.
    fn adjust_len(&mut self) {
        debug_assert!(self.lru_old != NIL);
        let new_len = (self.len * self.ratio / BUF_LRU_OLD_RATIO_DIV)
            .min(self.len - (BUF_LRU_OLD_TOLERANCE + BUF_LRU_NON_OLD_MIN_LEN));
        loop {
            let at = self.lru_old;
            if self.old_len + BUF_LRU_OLD_TOLERANCE < new_len {
                let p = self.prev[at as usize];
                debug_assert!(p != NIL && !self.is_old(p));
                self.lru_old = p;
                self.old_len += 1;
                self.set_old(p, true);
            } else if self.old_len > new_len + BUF_LRU_OLD_TOLERANCE {
                self.lru_old = self.next[at as usize];
                self.old_len -= 1;
                self.set_old(at, false);
            } else {
                return;
            }
        }
    }

    /// `buf_LRU_old_init`: the list just reached `min_len` blocks.
    fn old_init(&mut self) {
        let mut b = self.head;
        while b != NIL {
            self.set_old(b, true);
            b = self.next[b as usize];
        }
        self.lru_old = self.head;
        self.old_len = self.len;
        self.adjust_len();
    }

    /// `buf_LRU_add_block_low`: adds `id` at the head of the old sublist
    /// (`old`) or of the list. Returns true if it went to the head of the
    /// list (the caller then records the pool's freed-page clock in the
    /// block, `bpage->freed_page_clock`).
    pub fn add(&mut self, id: BlockId, old: bool) -> bool {
        debug_assert!(!self.contains(id));
        let at_head = !old || self.len < self.min_len;
        if at_head {
            self.push_head(id);
        } else {
            self.insert_after(self.lru_old, id);
            self.old_len += 1;
        }
        if self.len > self.min_len {
            self.set_old(id, old);
            self.adjust_len();
        } else if self.len == self.min_len {
            self.old_init();
        } else {
            self.set_old(id, self.lru_old != NIL);
        }
        at_head
    }

    /// A page read from disk: at the midpoint (`buf_LRU_add_block(..,
    /// TRUE)`). See [`Lru::add`] for the result.
    pub fn insert_old(&mut self, id: BlockId) -> bool {
        self.add(id, true)
    }

    /// A created page: at the head.
    pub fn insert_young(&mut self, id: BlockId) -> bool {
        self.add(id, false)
    }

    /// `buf_LRU_make_block_young` (no-op if absent). Returns whether the
    /// block was old (`n_pages_made_young`).
    pub fn make_young(&mut self, id: BlockId) -> bool {
        if !self.contains(id) {
            return false;
        }
        let was_old = self.is_old(id);
        self.remove(id);
        self.add(id, false);
        was_old
    }

    /// Puts the block at the end of the list, so that it is the next to be
    /// evicted (no-op if absent; not in 1.0.6).
    pub fn make_last(&mut self, id: BlockId) {
        if !self.contains(id) {
            return;
        }
        self.remove(id);
        if self.tail == NIL {
            self.push_head(id);
        } else {
            self.insert_after(self.tail, id);
        }
        if self.len > self.min_len {
            self.set_old(id, true);
            self.old_len += 1;
            self.adjust_len();
        } else if self.len == self.min_len {
            self.old_init();
        }
    }

    /// `buf_LRU_remove_block` (no-op if absent).
    pub fn remove(&mut self, id: BlockId) {
        if !self.contains(id) {
            return;
        }
        if id == self.lru_old {
            // The tolerance keeps a young block in front of LRU_old.
            let p = self.prev[id as usize];
            assert!(p != NIL, "LRU_old is the head of the LRU list");
            self.lru_old = p;
            self.set_old(p, true);
            self.old_len += 1;
        }
        self.unlink(id);
        if self.len < self.min_len {
            let mut b = self.head;
            while b != NIL {
                self.set_old(b, false);
                b = self.next[b as usize];
            }
            self.set_old(id, false);
            self.lru_old = NIL;
            self.old_len = 0;
            return;
        }
        if self.is_old(id) {
            self.old_len -= 1;
        }
        self.set_old(id, false);
        self.adjust_len();
    }

    /// Iterate from the least recently used end (the tail), i.e. in
    /// eviction order.
    pub fn iter_from_tail(&self) -> impl Iterator<Item = BlockId> + '_ {
        let mut cur = self.tail;
        std::iter::from_fn(move || {
            (cur != NIL).then(|| {
                let id = cur;
                cur = self.prev[id as usize];
                id
            })
        })
    }

    /// Iterate from the most recently used end.
    pub fn iter_from_head(&self) -> impl Iterator<Item = BlockId> + '_ {
        let mut cur = self.head;
        std::iter::from_fn(move || {
            (cur != NIL).then(|| {
                let id = cur;
                cur = self.next[id as usize];
                id
            })
        })
    }

    /// Check internal invariants (`buf_LRU_validate`; tests).
    pub fn validate(&self) -> Result<(), String> {
        let fwd: Vec<_> = self.iter_from_head().collect();
        let mut back: Vec<_> = self.iter_from_tail().collect();
        back.reverse();
        if fwd != back {
            return Err("forward and backward iteration disagree".into());
        }
        if fwd.len() != self.len {
            return Err(format!("length {} != {}", fwd.len(), self.len));
        }
        let n_old = fwd.iter().filter(|&&id| self.is_old(id)).count();
        if n_old != self.old_len {
            return Err(format!("old length {n_old} != {}", self.old_len));
        }
        if self.len < self.min_len {
            return if self.old_len == 0 && self.lru_old == NIL {
                Ok(())
            } else {
                Err("old sublist in a short list".into())
            };
        }
        // Young entries come first, then old ones, from LRU_old on.
        let first_old = fwd.iter().position(|&id| self.is_old(id));
        if first_old.map(|i| fwd[i]) != Some(self.lru_old) {
            return Err("LRU_old is not the first old block".into());
        }
        if fwd[first_old.unwrap()..].iter().any(|&id| !self.is_old(id)) {
            return Err("young block after old blocks".into());
        }
        let new_len = (self.len * self.ratio / BUF_LRU_OLD_RATIO_DIV)
            .min(self.len - (BUF_LRU_OLD_TOLERANCE + BUF_LRU_NON_OLD_MIN_LEN));
        if self.old_len + BUF_LRU_OLD_TOLERANCE < new_len
            || self.old_len > new_len + BUF_LRU_OLD_TOLERANCE
        {
            return Err(format!(
                "old len {} far from target {new_len}",
                self.old_len
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_round_trips_as_1_0_6() {
        assert_eq!(old_ratio_for_pct(37), (378, 37));
        assert_eq!(old_ratio_for_pct(5), (51, 5));
        assert_eq!(old_ratio_for_pct(95), (972, 95));
        assert_eq!(old_ratio_for_pct(1).0, BUF_LRU_OLD_RATIO_MIN);
        assert_eq!(old_ratio_for_pct(100), (1024, 100));
    }

    #[test]
    fn a_short_list_has_no_old_sublist() {
        let mut l = Lru::with_min_len(100, 50);
        for b in 0..49 {
            assert!(l.insert_old(b));
        }
        assert_eq!(l.old_len(), 0);
        assert!(l.iter_from_head().eq((0..49).rev()));
        l.validate().unwrap();
        l.insert_old(49);
        // Init: about 3/8 of 50 = 18 old blocks, within the tolerance.
        assert!(l.old_len() > 0);
        l.validate().unwrap();
        l.remove(0);
        assert_eq!(l.old_len(), 0);
        l.validate().unwrap();
    }

    #[test]
    fn reads_enter_at_the_midpoint_and_old_pct_moves_it() {
        let mut l = Lru::with_min_len(2000, 100);
        for b in 0..1000 {
            l.insert_young(b);
        }
        l.validate().unwrap();
        let target = 1000 * 378 / 1024;
        assert!(l.old_len().abs_diff(target) <= BUF_LRU_OLD_TOLERANCE);
        // A scan: read pages go to the old sublist, the young part stays.
        let young: Vec<_> =
            l.iter_from_head().take(1000 - l.old_len() - 30).collect();
        for b in 1000..1500 {
            assert!(!l.insert_old(b));
            assert!(l.is_old(b) || l.old_len() <= target + 20);
            l.validate().unwrap();
        }
        let head: Vec<_> = l.iter_from_head().take(young.len()).collect();
        assert!(
            head.iter().filter(|b| **b < 1000).count() >= young.len() / 2,
            "the scan flushed the young sublist"
        );
        // Making a block young moves it to the head.
        let b = l.iter_from_tail().next().unwrap();
        assert!(l.make_young(b));
        assert_eq!(l.iter_from_head().next(), Some(b));
        assert!(!l.is_old(b));
        l.validate().unwrap();
        // lru_old_blocks_pct = 5 and 95.
        for pct in [5, 95, 37] {
            l.set_old_ratio(old_ratio_for_pct(pct).0);
            l.validate().unwrap();
            let want =
                (l.len() * old_ratio_for_pct(pct).0 / 1024).min(l.len() - 25);
            assert!(l.old_len().abs_diff(want) <= 20, "{pct}");
        }
        loop {
            let Some(b) = l.iter_from_tail().nth(l.len() / 3) else { break };
            l.remove(b);
            l.validate().unwrap();
            if l.len() < 50 {
                break;
            }
        }
    }
}
