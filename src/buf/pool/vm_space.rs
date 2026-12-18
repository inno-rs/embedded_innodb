//! `VmPool` address space: arenas, a buddy allocator, per-tablespace
//! doubling segments and the space directory (design 5.2, 5.3).
//!
//! ```text
//! arena (one reservation, MAP_NORESERVE):
//!   [ data: N x 16 KiB ][ words: N x PageWord ][ descs: N x AtomicU32 ]
//!   slot i <-> data[i], words[i], descs[i]
//!
//! space s, segment k covers pages [B(2^k - 1), B(2^(k+1) - 1)), B = 64,
//!   and owns 2^k buddy units of B slots in one arena.
//!
//! addr(space, p):  r = dir[space >> 16][space & 0xFFFF]   (two loads)
//!                  k = ilog2(p / B + 1); off = p - B(2^k - 1)
//!                  v = r.segs[k]  -> (arena, first slot)
//!                  slot = first + off; data/word/desc = arena bases + slot
//! ```
//!
//! The parallel `words`/`descs` arrays are never released (U7): their
//! memory is zero (= `EVICTED`) or a valid word, and a recycled segment
//! keeps the versions of its previous owner (5.7). Arenas are unmapped
//! only when the address space is dropped. Regions (one per space id ever
//! seen) are never freed before that either, so the lock-free directory
//! needs no reclamation.

use std::{
    collections::BTreeSet,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
};

use parking_lot::Mutex;

use super::{
    vm_ops::{VmError, VmOps, check_page_size},
    word::PageWord,
};
use crate::innodb::innodb0types::{DbErr, PageId, SpaceId, UNIV_PAGE_SIZE};

/// Pages in segment 0 (one extent, 1 MiB): the buddy unit.
pub const SEG_BASE_PAGES: u64 = 64;
/// Maximum segments per space (2^32 pages need 27).
pub const MAX_SEGS: usize = 32;
/// Bytes of address space per slot: frame + state word + descriptor index.
const SLOT_BYTES: usize = UNIV_PAGE_SIZE + 8 + 4;
const LEAF_BITS: u32 = 16;
const LEAF_LEN: usize = 1 << LEAF_BITS;
const SLOT_MASK: u64 = (1 << 40) - 1;

/// Segment of page `page_no` and the page's offset inside it.
#[inline]
pub fn seg_of(page_no: u32) -> (usize, u64) {
    let q = u64::from(page_no) / SEG_BASE_PAGES + 1;
    let s = q.ilog2();
    (s as usize, u64::from(page_no) - SEG_BASE_PAGES * ((1 << s) - 1))
}

/// Pages in segment `s`.
#[inline]
pub fn seg_pages(s: usize) -> u64 {
    SEG_BASE_PAGES << s
}

/// Pages covered by segments `0..k`.
#[inline]
pub fn pages_covered(k: usize) -> u64 {
    SEG_BASE_PAGES * ((1u64 << k) - 1)
}

/// Number of segments needed to cover `n_pages` pages.
pub fn segs_for(n_pages: u64) -> usize {
    if n_pages == 0 {
        return 0;
    }
    let (s, _) = seg_of((n_pages - 1).min(u64::from(u32::MAX)) as u32);
    s + 1
}

/// Address-space sizing (design 5.2, resolved Q6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmSpaceConfig {
    /// Size of one arena's data range (power of two, at least 1 MiB).
    pub arena_bytes: usize,
    /// Total data address space the pool may reserve; beyond it, growing a
    /// tablespace fails with `DB_OUT_OF_FILE_SPACE`.
    pub reserve_bytes: usize,
}

impl Default for VmSpaceConfig {
    fn default() -> Self {
        Self { arena_bytes: 1 << 40, reserve_bytes: 16 << 40 }
    }
}

impl VmSpaceConfig {
    fn validate(&self) -> Result<(), VmError> {
        let min = SEG_BASE_PAGES as usize * UNIV_PAGE_SIZE;
        if !self.arena_bytes.is_power_of_two() || self.arena_bytes < min {
            return Err(VmError::Config(
                "vm arena size must be a power of two of at least 1 MiB",
            ));
        }
        if self.reserve_bytes < self.arena_bytes {
            return Err(VmError::Config(
                "vm address reserve must be at least one arena",
            ));
        }
        if (self.arena_bytes / UNIV_PAGE_SIZE) as u64 > SLOT_MASK {
            return Err(VmError::Config("vm arena too large"));
        }
        Ok(())
    }
}

/// Power-of-two buddy allocator over `1 << max_order` units.
#[derive(Debug)]
pub(crate) struct Buddy {
    free: Vec<BTreeSet<u64>>,
}

impl Buddy {
    pub(crate) fn new(max_order: usize) -> Self {
        let mut free = vec![BTreeSet::new(); max_order + 1];
        free[max_order].insert(0);
        Self { free }
    }

    fn max_order(&self) -> usize {
        self.free.len() - 1
    }

    /// Allocate `1 << order` units; returns the first unit.
    pub(crate) fn alloc(&mut self, order: usize) -> Option<u64> {
        if order > self.max_order() {
            return None;
        }
        let o =
            (order..=self.max_order()).find(|&o| !self.free[o].is_empty())?;
        let off = self.free[o].pop_first()?;
        for o2 in (order..o).rev() {
            self.free[o2].insert(off + (1 << o2));
        }
        Some(off)
    }

    /// Free a block from [`Buddy::alloc`], merging with free buddies.
    pub(crate) fn free(&mut self, mut off: u64, mut order: usize) {
        while order < self.max_order() {
            let buddy = off ^ (1 << order);
            if !self.free[order].remove(&buddy) {
                break;
            }
            off = off.min(buddy);
            order += 1;
        }
        let fresh = self.free[order].insert(off);
        debug_assert!(fresh, "buddy double free at {off} order {order}");
    }

    /// True if everything is free (one block of the maximum order).
    pub(crate) fn is_empty(&self) -> bool {
        self.free[self.max_order()].len() == 1
    }
}

/// One reservation.
#[derive(Debug)]
struct Arena {
    base: NonNull<u8>,
    bytes: usize,
    buddy: Buddy,
}

/// Arena base addresses, published once (before any segment that uses the
/// arena) and constant afterwards.
#[derive(Debug, Default)]
struct ArenaPtrs {
    data: AtomicPtr<u8>,
    words: AtomicPtr<PageWord>,
    descs: AtomicPtr<AtomicU32>,
}

/// A tablespace's segment table. `segs[k]` is 0 (absent) or
/// `((arena + 1) << 40) | first_slot`.
#[derive(Debug)]
pub(crate) struct SpaceRegion {
    segs: [AtomicU64; MAX_SEGS],
}

impl SpaceRegion {
    fn new() -> Self {
        Self { segs: std::array::from_fn(|_| AtomicU64::new(0)) }
    }

    /// Pages covered by the leading present segments.
    pub(crate) fn covered_pages(&self) -> u64 {
        let k = self
            .segs
            .iter()
            .take_while(|s| s.load(Ordering::Acquire) != 0)
            .count();
        pages_covered(k)
    }
}

struct Leaf([AtomicPtr<SpaceRegion>; LEAF_LEN]);

/// Addresses of one page.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageAddr<'a> {
    /// The page's state word.
    pub(crate) word: &'a PageWord,
    /// The page's frame.
    pub(crate) frame: NonNull<u8>,
    /// The page's descriptor index (valid while not `EVICTED`).
    pub(crate) desc: &'a AtomicU32,
}

// SAFETY: U1-U5: a `PageAddr` is a set of addresses into arenas that stay
// mapped while the address space lives (its borrow); the frame is only
// dereferenced under the page's latch, from whichever thread holds it.
unsafe impl Send for PageAddr<'_> {}
// SAFETY: as above; shared access exposes only atomics and the address.
unsafe impl Sync for PageAddr<'_> {}

#[derive(Debug, Default)]
struct AllocState {
    arenas: Vec<Arena>,
}

/// Address-space statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmSpaceStats {
    /// Arenas reserved.
    pub arenas: usize,
    /// Bytes of address space reserved (data plus state arrays).
    pub reserved_bytes: usize,
    /// Segments in use.
    pub segments: usize,
    /// Data bytes of address space owned by tablespaces.
    pub segment_bytes: usize,
}

/// The pool's address space.
pub(crate) struct AddressSpace {
    ops: Arc<dyn VmOps>,
    cfg: VmSpaceConfig,
    slots: u64,
    max_arenas: usize,
    ptrs: Box<[ArenaPtrs]>,
    dir: Box<[AtomicPtr<Leaf>]>,
    alloc: Mutex<AllocState>,
    segments: AtomicUsize,
    segment_bytes: AtomicUsize,
}

// SAFETY: U7 (design 6.1). The raw pointers are arena bases and directory
// nodes owned by this value; arenas stay mapped and regions allocated until
// drop. Shared mutable state is atomic or behind `alloc`.
unsafe impl Send for AddressSpace {}
// SAFETY: as above; `&AddressSpace` hands out `&PageWord`/`&AtomicU32`
// (atomics) and raw frame pointers whose use is governed by U1-U5.
unsafe impl Sync for AddressSpace {}

impl std::fmt::Debug for AddressSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddressSpace")
            .field("ops", &self.ops.name())
            .field("cfg", &self.cfg)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl AddressSpace {
    /// Validate `cfg` and `ops`, and probe by reserving the first arena.
    pub(crate) fn new(
        ops: Arc<dyn VmOps>,
        cfg: VmSpaceConfig,
    ) -> Result<Self, VmError> {
        cfg.validate()?;
        check_page_size(&*ops)?;
        let max_arenas = cfg.reserve_bytes / cfg.arena_bytes;
        let top = 1usize << (32 - LEAF_BITS);
        let s = Self {
            slots: (cfg.arena_bytes / UNIV_PAGE_SIZE) as u64,
            max_arenas,
            ptrs: (0..max_arenas).map(|_| ArenaPtrs::default()).collect(),
            dir: (0..top)
                .map(|_| AtomicPtr::new(std::ptr::null_mut()))
                .collect(),
            alloc: Mutex::new(AllocState::default()),
            segments: AtomicUsize::new(0),
            segment_bytes: AtomicUsize::new(0),
            ops,
            cfg,
        };
        s.add_arena(&mut s.alloc.lock())?;
        Ok(s)
    }

    /// The release implementation.
    pub(crate) fn ops(&self) -> &Arc<dyn VmOps> {
        &self.ops
    }

    fn arena_reservation(&self) -> usize {
        (self.slots as usize * SLOT_BYTES).next_multiple_of(UNIV_PAGE_SIZE)
    }

    fn add_arena(&self, st: &mut AllocState) -> Result<usize, VmError> {
        let i = st.arenas.len();
        if i >= self.max_arenas {
            return Err(VmError::Config("vm address reserve exhausted"));
        }
        let bytes = self.arena_reservation();
        let base = self.ops.reserve(bytes)?;
        let slots = self.slots as usize;
        // SAFETY: the three ranges lie inside the reservation of `bytes`
        // (slots * (16 KiB + 8 + 4) <= bytes); the word range starts at a
        // multiple of 16 KiB and the desc range at a multiple of 8, so both
        // are aligned for their element types.
        let (words, descs) = unsafe {
            let w = base.as_ptr().add(slots * UNIV_PAGE_SIZE);
            (w.cast::<PageWord>(), w.add(slots * 8).cast::<AtomicU32>())
        };
        let p = &self.ptrs[i];
        p.data.store(base.as_ptr(), Ordering::Release);
        p.words.store(words, Ordering::Release);
        p.descs.store(descs, Ordering::Release);
        let units = self.slots / SEG_BASE_PAGES;
        st.arenas.push(Arena {
            base,
            bytes,
            buddy: Buddy::new(units.ilog2() as usize),
        });
        tracing::debug!(
            arena = i,
            bytes,
            ops = self.ops.name(),
            "vm arena reserved"
        );
        Ok(i)
    }

    #[inline]
    fn region(&self, space: SpaceId) -> Option<&SpaceRegion> {
        let leaf =
            self.dir[(space >> LEAF_BITS) as usize].load(Ordering::Acquire);
        // SAFETY: leaves and regions are published with Release after full
        // initialization and freed only in `drop` (&self excludes it).
        let leaf = unsafe { leaf.as_ref() }?;
        let r =
            leaf.0[space as usize & (LEAF_LEN - 1)].load(Ordering::Acquire);
        // SAFETY: as above.
        unsafe { r.as_ref() }
    }

    /// Addresses of page `id`, if its segment exists.
    #[inline]
    pub(crate) fn locate(&self, id: PageId) -> Option<PageAddr<'_>> {
        let r = self.region(id.space_id)?;
        let (s, off) = seg_of(id.page_no);
        let v = r.segs[s].load(Ordering::Acquire);
        if v == 0 {
            return None;
        }
        let arena = (v >> 40) as usize - 1;
        let slot = ((v & SLOT_MASK) + off) as usize;
        let p = &self.ptrs[arena];
        // The Acquire load of `v` orders these after the arena's publication.
        let data = p.data.load(Ordering::Relaxed);
        let words = p.words.load(Ordering::Relaxed);
        let descs = p.descs.load(Ordering::Relaxed);
        debug_assert!(slot < self.slots as usize && !data.is_null());
        // SAFETY: `slot < slots` (segments lie inside their arena), so all
        // three addresses are inside the arena's reservation, which stays
        // mapped while `self` lives. Zeroed memory is a valid (EVICTED)
        // `PageWord` / `AtomicU32` (U7), and these arrays are only ever
        // accessed atomically.
        unsafe {
            Some(PageAddr {
                word: &*words.add(slot),
                frame: NonNull::new_unchecked(data.add(slot * UNIV_PAGE_SIZE)),
                desc: &*descs.add(slot),
            })
        }
    }

    /// Pages of `space` currently covered by segments.
    pub(crate) fn covered_pages(&self, space: SpaceId) -> u64 {
        self.region(space).map_or(0, SpaceRegion::covered_pages)
    }

    fn region_or_create(&self, space: SpaceId) -> &SpaceRegion {
        let li = (space >> LEAF_BITS) as usize;
        let mut leaf = self.dir[li].load(Ordering::Acquire);
        if leaf.is_null() {
            let layout = std::alloc::Layout::new::<Leaf>();
            // SAFETY: non-zero size; all-zero bytes are valid null
            // `AtomicPtr`s.
            let p = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<Leaf>();
            if p.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            self.dir[li].store(p, Ordering::Release);
            leaf = p;
        }
        // SAFETY: published above or earlier; freed only in drop.
        let leaf = unsafe { &*leaf };
        let slot = &leaf.0[space as usize & (LEAF_LEN - 1)];
        let mut r = slot.load(Ordering::Acquire);
        if r.is_null() {
            r = Box::into_raw(Box::new(SpaceRegion::new()));
            slot.store(r, Ordering::Release);
        }
        // SAFETY: as above.
        unsafe { &*r }
    }

    /// Make sure `space` has segments covering pages `0..n_pages`
    /// (`DB_OUT_OF_FILE_SPACE` when the reserve is exhausted).
    pub(crate) fn ensure(
        &self,
        space: SpaceId,
        n_pages: u64,
    ) -> Result<(), DbErr> {
        if n_pages <= self.covered_pages(space) {
            return Ok(());
        }
        let mut st = self.alloc.lock();
        let r = self.region_or_create(space);
        // All or nothing: segments are allocated first and published only
        // when every one of them succeeded.
        let mut fresh = Vec::new();
        for s in 0..segs_for(n_pages) {
            if r.segs[s].load(Ordering::Acquire) != 0 {
                continue;
            }
            match self.alloc_segment(&mut st, s) {
                Ok(a) => fresh.push((s, a)),
                Err(e) => {
                    for (s, (arena, unit)) in fresh {
                        st.arenas[arena].buddy.free(unit, s);
                    }
                    return Err(e);
                }
            }
        }
        for (s, (arena, unit)) in fresh {
            let v = ((arena as u64 + 1) << 40) | (unit * SEG_BASE_PAGES);
            r.segs[s].store(v, Ordering::Release);
            self.segments.fetch_add(1, Ordering::Relaxed);
            self.segment_bytes.fetch_add(
                seg_pages(s) as usize * UNIV_PAGE_SIZE,
                Ordering::Relaxed,
            );
        }
        Ok(())
    }

    fn alloc_segment(
        &self,
        st: &mut AllocState,
        s: usize,
    ) -> Result<(usize, u64), DbErr> {
        if seg_pages(s) > self.slots {
            tracing::warn!(
                segment = s,
                arena_bytes = self.cfg.arena_bytes,
                "tablespace segment larger than a vm arena"
            );
            return Err(DbErr::OutOfFileSpace);
        }
        for (i, a) in st.arenas.iter_mut().enumerate() {
            if let Some(u) = a.buddy.alloc(s) {
                return Ok((i, u));
            }
        }
        match self.add_arena(st) {
            Ok(i) => {
                let u = st.arenas[i].buddy.alloc(s).expect("fresh arena");
                Ok((i, u))
            }
            Err(e) => {
                tracing::warn!(
                    reserve = self.cfg.reserve_bytes,
                    "vm address space exhausted: {e}"
                );
                Err(DbErr::OutOfFileSpace)
            }
        }
    }

    /// Return every segment of `space` to the allocator, releasing its data
    /// range. The state and descriptor arrays are kept (U7, 5.7).
    ///
    /// # Safety
    /// No page of `space` is resident (every word in its segments is
    /// `EVICTED`) and nothing references its frames.
    pub(crate) unsafe fn release_space(&self, space: SpaceId) -> usize {
        let Some(r) = self.region(space) else { return 0 };
        let mut st = self.alloc.lock();
        let mut n = 0;
        for s in 0..MAX_SEGS {
            let v = r.segs[s].swap(0, Ordering::AcqRel);
            if v == 0 {
                continue;
            }
            let arena = (v >> 40) as usize - 1;
            let first = v & SLOT_MASK;
            let a = &mut st.arenas[arena];
            // SAFETY: inside the arena's data range (first + seg_pages(s) <=
            // slots); no resident page per the caller's contract (U4).
            unsafe {
                let p = a.base.as_ptr().add(first as usize * UNIV_PAGE_SIZE);
                self.ops.release(&[(
                    NonNull::new_unchecked(p),
                    seg_pages(s) as usize * UNIV_PAGE_SIZE,
                )]);
            }
            a.buddy.free(first / SEG_BASE_PAGES, s);
            self.segments.fetch_sub(1, Ordering::Relaxed);
            self.segment_bytes.fetch_sub(
                seg_pages(s) as usize * UNIV_PAGE_SIZE,
                Ordering::Relaxed,
            );
            n += 1;
        }
        n
    }

    /// Statistics.
    pub(crate) fn stats(&self) -> VmSpaceStats {
        let arenas = self.alloc.lock().arenas.len();
        VmSpaceStats {
            arenas,
            reserved_bytes: arenas * self.arena_reservation(),
            segments: self.segments.load(Ordering::Relaxed),
            segment_bytes: self.segment_bytes.load(Ordering::Relaxed),
        }
    }

    /// True if no segment is allocated (tests).
    #[cfg(test)]
    pub(crate) fn all_free(&self) -> bool {
        self.alloc.lock().arenas.iter().all(|a| a.buddy.is_empty())
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        for leaf in self.dir.iter() {
            let l = leaf.load(Ordering::Acquire);
            if l.is_null() {
                continue;
            }
            // SAFETY: allocated in `region_or_create` with this layout; we
            // are the last user (`&mut self`).
            let lr = unsafe { &*l };
            for r in lr.0.iter() {
                let r = r.load(Ordering::Acquire);
                if !r.is_null() {
                    // SAFETY: from `Box::into_raw`; last user.
                    drop(unsafe { Box::from_raw(r) });
                }
            }
            // SAFETY: as above.
            unsafe {
                std::alloc::dealloc(
                    l.cast(),
                    std::alloc::Layout::new::<Leaf>(),
                )
            };
        }
        for a in self.alloc.get_mut().arenas.drain(..) {
            // SAFETY: U4/U7: the pool is gone, so no guard, task or I/O
            // references arena memory any more.
            unsafe { self.ops.unreserve(a.base, a.bytes) };
        }
    }
}
