//! LRU replacement list with midpoint insertion.
//!
//! ref: buf/buf0lru.c. The list is split into a *young* sublist (head of
//! the LRU) and an *old* sublist (tail). Pages read from disk enter at the
//! head of the old sublist (the "midpoint"), so a one-off scan cannot flush
//! the working set out of the pool; a page that is accessed again while
//! old is moved to the head of the young sublist. The old sublist is kept
//! at about [`OLD_RATIO`]/[`OLD_RATIO_DIV`] of the list (3/8, the
//! reference's default `innodb_old_blocks_pct = 37`).
//!
//! The list is index based (block ids into the pool's block array), with
//! O(1) insert/remove/move and no `unsafe`. In `HashPool` it lives under
//! the `Lists` mutex (lock level L2). Reused from the WIP branch
//! `wip/buf-guards-hashtable` (design 1.2, D10).

use super::meta::DescId as BlockId;

/// Numerator of the old-sublist share.
pub const OLD_RATIO: usize = 3;
/// Denominator of the old-sublist share.
pub const OLD_RATIO_DIV: usize = 8;

const NIL: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sub {
    None,
    Young,
    Old,
}

#[derive(Debug, Clone, Copy)]
struct List {
    head: u32,
    tail: u32,
    len: usize,
}

impl List {
    const EMPTY: List = List { head: NIL, tail: NIL, len: 0 };
}

/// The LRU list. Head = most recently used.
#[derive(Debug)]
pub struct Lru {
    prev: Vec<u32>,
    next: Vec<u32>,
    sub: Vec<Sub>,
    young: List,
    old: List,
}

impl Lru {
    /// An empty list able to hold block ids `0..capacity`.
    pub fn new(capacity: usize) -> Self {
        Self {
            prev: vec![NIL; capacity],
            next: vec![NIL; capacity],
            sub: vec![Sub::None; capacity],
            young: List::EMPTY,
            old: List::EMPTY,
        }
    }

    /// Number of blocks on the list.
    pub fn len(&self) -> usize {
        self.young.len + self.old.len
    }

    /// True if the list is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of blocks on the old sublist.
    pub fn old_len(&self) -> usize {
        self.old.len
    }

    /// True if `id` is on the list.
    pub fn contains(&self, id: BlockId) -> bool {
        self.sub[id as usize] != Sub::None
    }

    /// True if `id` is on the old sublist.
    pub fn is_old(&self, id: BlockId) -> bool {
        self.sub[id as usize] == Sub::Old
    }

    fn list_mut(&mut self, s: Sub) -> &mut List {
        match s {
            Sub::Young => &mut self.young,
            Sub::Old => &mut self.old,
            Sub::None => unreachable!("block is not on a sublist"),
        }
    }

    fn unlink(&mut self, id: u32) {
        let s = self.sub[id as usize];
        let (p, n) = (self.prev[id as usize], self.next[id as usize]);
        if p != NIL {
            self.next[p as usize] = n;
        }
        if n != NIL {
            self.prev[n as usize] = p;
        }
        let l = self.list_mut(s);
        if l.head == id {
            l.head = n;
        }
        if l.tail == id {
            l.tail = p;
        }
        l.len -= 1;
        self.prev[id as usize] = NIL;
        self.next[id as usize] = NIL;
        self.sub[id as usize] = Sub::None;
    }

    fn push_head(&mut self, s: Sub, id: u32) {
        let old_head = self.list_mut(s).head;
        self.prev[id as usize] = NIL;
        self.next[id as usize] = old_head;
        if old_head != NIL {
            self.prev[old_head as usize] = id;
        }
        let l = self.list_mut(s);
        l.head = id;
        if l.tail == NIL {
            l.tail = id;
        }
        l.len += 1;
        self.sub[id as usize] = s;
    }

    fn push_tail(&mut self, s: Sub, id: u32) {
        let old_tail = self.list_mut(s).tail;
        self.next[id as usize] = NIL;
        self.prev[id as usize] = old_tail;
        if old_tail != NIL {
            self.next[old_tail as usize] = id;
        }
        let l = self.list_mut(s);
        l.tail = id;
        if l.head == NIL {
            l.head = id;
        }
        l.len += 1;
        self.sub[id as usize] = s;
    }

    /// Insert a newly read page at the midpoint (head of the old sublist).
    ///
    /// ref: buf/buf0lru.c `buf_LRU_add_block(bpage, old = TRUE)`.
    pub fn insert_old(&mut self, id: BlockId) {
        debug_assert!(!self.contains(id));
        self.push_head(Sub::Old, id);
        self.rebalance();
    }

    /// Insert a page at the head of the young sublist (created pages).
    pub fn insert_young(&mut self, id: BlockId) {
        debug_assert!(!self.contains(id));
        self.push_head(Sub::Young, id);
        self.rebalance();
    }

    /// Record an access. A page on the old sublist is made young; returns
    /// true if it was moved. ref: `buf_page_make_young`.
    pub fn touch(&mut self, id: BlockId) -> bool {
        if self.sub[id as usize] == Sub::Old {
            self.unlink(id);
            self.push_head(Sub::Young, id);
            self.rebalance();
            true
        } else {
            false
        }
    }

    /// Move a block to the head of the young sublist, wherever it is
    /// (no-op if absent). ref: buf/buf0lru.c `buf_LRU_make_block_young`.
    pub fn make_young(&mut self, id: BlockId) {
        if self.contains(id) {
            self.unlink(id);
            self.push_head(Sub::Young, id);
            self.rebalance();
        }
    }

    /// Remove a block from the list (no-op if absent).
    pub fn remove(&mut self, id: BlockId) {
        if self.contains(id) {
            self.unlink(id);
            self.rebalance();
        }
    }

    /// Keep the old sublist at ~3/8 of the list.
    /// ref: buf/buf0lru.c `buf_LRU_old_adjust_len`.
    fn rebalance(&mut self) {
        let target = self.len() * OLD_RATIO / OLD_RATIO_DIV;
        while self.old.len < target && self.young.len > 0 {
            let id = self.young.tail;
            self.unlink(id);
            self.push_head(Sub::Old, id);
        }
        while self.old.len > target + 1 && self.old.len > 0 {
            let id = self.old.head;
            self.unlink(id);
            self.push_tail(Sub::Young, id);
        }
    }

    /// Iterate from the least recently used end (old tail first, then the
    /// young tail), i.e. in eviction order.
    pub fn iter_from_tail(&self) -> impl Iterator<Item = BlockId> + '_ {
        let mut cur =
            if self.old.tail != NIL { self.old.tail } else { self.young.tail };
        std::iter::from_fn(move || {
            if cur == NIL {
                return None;
            }
            let id = cur;
            cur = self.prev[id as usize];
            if cur == NIL && self.sub[id as usize] == Sub::Old {
                cur = self.young.tail;
            }
            Some(id)
        })
    }

    /// Iterate from the most recently used end.
    pub fn iter_from_head(&self) -> impl Iterator<Item = BlockId> + '_ {
        let mut cur = if self.young.head != NIL {
            self.young.head
        } else {
            self.old.head
        };
        std::iter::from_fn(move || {
            if cur == NIL {
                return None;
            }
            let id = cur;
            cur = self.next[id as usize];
            if cur == NIL && self.sub[id as usize] == Sub::Young {
                cur = self.old.head;
            }
            Some(id)
        })
    }

    /// Check internal invariants (tests).
    pub fn validate(&self) -> Result<(), String> {
        let fwd: Vec<_> = self.iter_from_head().collect();
        let mut back: Vec<_> = self.iter_from_tail().collect();
        back.reverse();
        if fwd != back {
            return Err("forward and backward iteration disagree".into());
        }
        if fwd.len() != self.len() {
            return Err(format!("length {} != {}", fwd.len(), self.len()));
        }
        let n_old = fwd.iter().filter(|&&id| self.is_old(id)).count();
        if n_old != self.old.len {
            return Err("old length mismatch".into());
        }
        // Young entries come first, then old ones.
        if let Some(first_old) = fwd.iter().position(|&id| self.is_old(id))
            && fwd[first_old..].iter().any(|&id| !self.is_old(id))
        {
            return Err("young block after old blocks".into());
        }
        let target = self.len() * OLD_RATIO / OLD_RATIO_DIV;
        if (self.old.len < target && self.young.len > 0)
            || self.old.len > target + 1
        {
            return Err(format!(
                "old len {} far from target {}",
                self.old.len, target
            ));
        }
        Ok(())
    }
}
