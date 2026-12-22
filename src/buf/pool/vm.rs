//! `VmPool`: the vmcache buffer pool (design section 5; [VMC] = Leis et
//! al., *Virtual-Memory Assisted Buffer Management*, SIGMOD'23).
//!
//! ```text
//! address space: arenas of [frames | PageWords | desc indices]  (vm_space)
//!                per-space doubling segments; page -> addresses is arithmetic
//! descriptors:   PoolCore in External layout: FrameMeta[N] + bound (word, frame)
//!                N = capacity = the memory limit (resident pages)
//! free:          Mutex<Vec<DescId>>                               (L2)
//! clock:         a hand over the descriptor table, UNLOCKED -> MARKED
//! release:       VmOps (madvise / mmap remap / ...)               (vm_ops)
//! ```
//!
//! **Hit path.** Directory and segment loads, then the latch CAS on the
//! page's own word; the descriptor index is read after the latch is held.
//! No hash table and no list mutex.
//!
//! **Miss path** (3.3). Pop a free descriptor (evicting if none), claim the
//! word `EVICTED -> X`, bind the descriptor, and read in a detached task
//! that owns X (`Fil::read_raw` straight into the frame). A cancelled
//! requester leaves the read running; a failed or dropped read releases
//! the frame memory only after the I/O has finished (the raw I/O future
//! blocks in `Drop`) and evicts the word (v+1), so the page never becomes
//! resident with undefined bytes.
//!
//! **Eviction** (5.5). The clock hand marks `UNLOCKED` pages and collects
//! `MARKED` ones; dirty candidates go through the shared write path (try S,
//! staging copy, D19); then each candidate is *tried* X (never waited for),
//! and the whole batch's memory is released in one `VmOps::release` call
//! (adjacent pages coalesced) before the words become `EVICTED` (v+1).
//!
//! Lock order: L0 page latches, L2 free list, L4 flush list, L5 parking
//! lot buckets (design 4.3); the address-space mutex is only taken on
//! segment growth and drop, holding nothing else.
//!
//! Soundness rules U1-U7 (design 6.1) are cited by every `unsafe` block.

use std::{
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use parking_lot::Mutex;
use tracing::warn;

use super::{
    api::{BufPoolConfig, LatchMode},
    backend::{
        Latched, Pool, PoolBackend, PoolBase, PoolDeps, Published,
        free_zip_block, install_zip,
    },
    buddy::BuddyBlock,
    core::{Counters, PoolCore},
    meta::{
        DescId, F_BEING_WRITTEN, F_OLD, F_READ_IN, FrameMeta, encode_page_id,
    },
    sync::{LockLevel, OrderToken},
    vm_ops::{VmError, VmOps, coalesce},
    vm_space::{AddressSpace, PageAddr, VmSpaceStats},
    word::{LockState, TryLock},
};
use crate::innodb::innodb0types::{DbErr, PageId, SpaceId, UNIV_PAGE_SIZE};

/// `VmPool`-specific statistics (design 3.10, 5.8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmPoolStats {
    /// The `VmOps` implementation.
    pub ops: &'static str,
    /// Address space.
    pub space: VmSpaceStats,
    /// Resident pages (bound descriptors).
    pub resident: usize,
    /// `VmOps::release` system calls.
    pub release_calls: u64,
    /// Pages whose memory was released.
    pub released_pages: u64,
    /// Bytes of per-resident metadata (descriptor table).
    pub overhead_bytes: usize,
}

/// [`VmPool`]'s backend: pages at fixed virtual addresses and a clock over
/// the descriptors.
#[derive(Debug)]
pub struct VmBackend {
    // Field order: `base.core` holds raw pointers into `space`'s arenas and
    // is declared first, so it is dropped first (nothing dereferences them
    // in drop either way).
    base: PoolBase,
    space: AddressSpace,
    ops: Arc<dyn VmOps>,
    free: Mutex<Vec<DescId>>,
    hand: AtomicUsize,
    release_calls: AtomicU64,
    released_pages: AtomicU64,
    /// Pages with `F_OLD` (`LRU_old_len`).
    n_old: AtomicUsize,
}

/// The vmcache buffer pool.
pub type VmPool = Pool<VmBackend>;

impl VmPool {
    /// A pool of `cfg.n_frames` resident pages over the `VmOps` chosen by
    /// `cfg.vm.ops`. Fails (so the caller can fall back to `HashPool`) when
    /// the VM page is larger than 16 KiB or the first arena cannot be
    /// reserved.
    pub fn new(cfg: BufPoolConfig, deps: PoolDeps) -> Result<Self, VmError> {
        let ops = cfg.vm.ops.build()?;
        Self::with_ops(cfg, deps, ops)
    }

    /// Like [`VmPool::new`] with an explicit `VmOps`.
    pub fn with_ops(
        cfg: BufPoolConfig,
        deps: PoolDeps,
        ops: Arc<dyn VmOps>,
    ) -> Result<Self, VmError> {
        if cfg.n_frames < 2 || cfg.n_frames > u32::MAX as usize / 2 {
            return Err(VmError::Config("n_frames out of range"));
        }
        let space = AddressSpace::new(ops.clone(), cfg.vm.space)?;
        let n = cfg.n_frames;
        // SAFETY: U7: every word/frame bound to a descriptor lies in
        // `space`'s arenas, which live as long as the core (same struct,
        // dropped together; arenas are unmapped only after all users).
        let core = unsafe { PoolCore::new_external(n, cfg.lot_buckets) };
        let flusher = deps.background_flusher;
        let backend = VmBackend {
            base: PoolBase::new(core, cfg, deps),
            space,
            ops,
            // Pop order: descriptor 0 first.
            free: Mutex::new((0..n as DescId).rev().collect()),
            hand: AtomicUsize::new(0),
            release_calls: AtomicU64::new(0),
            released_pages: AtomicU64::new(0),
            n_old: AtomicUsize::new(0),
        };
        Ok(Self::start(backend, flusher))
    }

    /// Number of old pages (tests).
    pub fn n_old(&self) -> usize {
        self.inner.n_old.load(Ordering::Relaxed)
    }

    /// `VmPool`-specific statistics.
    pub fn vm_stats(&self) -> VmPoolStats {
        let i = &self.inner;
        VmPoolStats {
            ops: i.ops.name(),
            space: i.space.stats(),
            resident: i.base.core.len() - i.free_len(),
            release_calls: i.release_calls.load(Ordering::Relaxed),
            released_pages: i.released_pages.load(Ordering::Relaxed),
            overhead_bytes: i.base.core.len()
                * (std::mem::size_of::<super::meta::FrameMeta>() + 16),
        }
    }

    /// Frame address of a page whose segment exists (tests, benchmarks).
    pub fn frame_addr(&self, id: PageId) -> Option<NonNull<u8>> {
        self.inner.space.locate(id).map(|a| a.frame)
    }

    /// Pages of `space` covered by its segments.
    pub fn covered_pages(&self, space: SpaceId) -> u64 {
        self.inner.space.covered_pages(space)
    }

    /// The lock state of page `id`'s word, if its segment exists (tests).
    pub fn word_state(&self, id: PageId) -> Option<LockState> {
        self.inner.space.locate(id).map(|a| a.word.load().state())
    }
}

impl VmBackend {
    fn free_list(
        &self,
    ) -> (OrderToken, parking_lot::MutexGuard<'_, Vec<DescId>>) {
        let t = OrderToken::new(LockLevel::Lists);
        (t, self.free.lock())
    }

    /// Addresses of `id`, growing the space's segments on demand (a miss
    /// or create on a page beyond the reserved range). The space must
    /// exist in `fil`.
    fn locate_or_grow(&self, id: PageId) -> Result<PageAddr<'_>, DbErr> {
        if let Some(a) = self.space.locate(id) {
            return Ok(a);
        }
        if self.base.flush.fil.space_get_by_id(id.space_id).is_none() {
            // Counted like the failed read HashPool performs here.
            Counters::inc(&self.base.core.counters.read_errors);
            return Err(DbErr::TablespaceDeleted);
        }
        self.space.ensure(id.space_id, u64::from(id.page_no) + 1)?;
        Ok(self.space.locate(id).expect("segment just ensured"))
    }

    /// After a latch on `at.word` is held: the descriptor and whether it
    /// still holds `id` (a recycled segment of a dropped space can map the
    /// same word to another page; callers guarantee that does not happen
    /// while the space is in use, so this is defensive).
    fn check_latched(&self, at: &PageAddr<'_>, id: PageId) -> Option<DescId> {
        let b = at.desc.load(Ordering::Acquire);
        ((b as usize) < self.base.core.len()
            && self.base.core.meta(b).page_id() == Some(id))
        .then_some(b)
    }

    /// Debug check against recursive latching (D18). The descriptor index
    /// is read without the latch: it is either the page's current or last
    /// descriptor, and a descriptor this task holds is bound to the held
    /// page, so the check has no false positives.
    fn debug_not_held(&self, at: &PageAddr<'_>) {
        if cfg!(debug_assertions) && !at.word.load().is_evicted() {
            let b = at.desc.load(Ordering::Acquire);
            if (b as usize) < self.base.core.len() {
                self.base.core.debug_assert_not_held(b);
            }
        }
    }

    /// A page read from disk enters "old" (`buf_LRU_add_block(.., TRUE)`)
    /// once [`BUF_LRU_OLD_MIN_LEN`](super::lru::BUF_LRU_OLD_MIN_LEN) pages
    /// are resident and while old pages are under `lru_old_blocks_pct` of
    /// them (1.0.6 then moves the head of the old sublist to the young
    /// one; here the new page is young instead).
    fn insert_old(&self, m: &FrameMeta) {
        let resident = self.base.core.len() - self.free_len();
        let ratio = self.base.core.tuning.lru_old_ratio();
        if resident >= super::lru::BUF_LRU_OLD_MIN_LEN
            && self.n_old.load(Ordering::Relaxed)
                < resident * ratio / super::lru::BUF_LRU_OLD_RATIO_DIV
        {
            m.set_flag(F_OLD);
            self.n_old.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Evict X-held descriptor `b` after its memory was released: metadata
    /// reset, unbind, `EVICTED` (v+1, wakes waiters), descriptor freed.
    fn finish_evict(&self, b: DescId) {
        let word = self.base.core.word(b);
        let m = self.base.core.meta(b);
        if m.flags.fetch_and(!F_OLD, Ordering::AcqRel) & F_OLD != 0 {
            self.n_old.fetch_sub(1, Ordering::Relaxed);
        }
        // SAFETY: U3: X is held on `b` (caller).
        let zblock = unsafe { self.base.core.zip_take_block(b) };
        free_zip_block(self, zblock);
        self.base.core.meta(b).reset();
        self.base.core.unbind(b);
        self.base.core.evict_word_at(word);
        self.push_free(b);
    }

    /// Release the memory of X-held frames in one batch (U4).
    fn release_frames(&self, frames: &[NonNull<u8>]) {
        if frames.is_empty() {
            return;
        }
        let mut ranges: Vec<_> =
            frames.iter().map(|&f| (f, UNIV_PAGE_SIZE)).collect();
        coalesce(&mut ranges);
        // SAFETY: U4: the caller holds X on every page in `frames`, none
        // has I/O in flight (no READ_IN, no BEING_WRITTEN; writes go from a
        // staging copy), and no guard (hence no reference) exists.
        let calls = unsafe { self.ops.release(&ranges) };
        self.release_calls.fetch_add(calls as u64, Ordering::Relaxed);
        self.released_pages.fetch_add(frames.len() as u64, Ordering::Relaxed);
    }

    /// Clock sweep: mark `UNLOCKED` pages, collect `MARKED` ones as
    /// `(clean, dirty)` candidates.
    fn clock_candidates(&self, want: usize) -> (Vec<DescId>, Vec<DescId>) {
        let n = self.base.core.len();
        let mut clean = Vec::new();
        let mut dirty = Vec::new();
        for _ in 0..2 * n {
            let b = (self.hand.fetch_add(1, Ordering::Relaxed) % n) as DescId;
            let m = self.base.core.meta(b);
            if m.has_flag(F_BEING_WRITTEN | F_READ_IN) {
                continue;
            }
            let w = self.base.core.word(b);
            match w.load().state() {
                // An old page gets no second chance: it is the tail of the
                // old sublist, whatever its first access did.
                LockState::Unlocked if m.has_flag(F_OLD) && w.mark() => {
                    if m.oldest() == 0 {
                        if clean.len() < want {
                            clean.push(b);
                        }
                    } else if dirty.len() < self.base.cfg.flush_batch {
                        dirty.push(b);
                    }
                }
                LockState::Unlocked => {
                    w.mark();
                }
                LockState::Marked => {
                    if m.oldest() == 0 {
                        if clean.len() < want {
                            clean.push(b);
                        }
                    } else if dirty.len() < self.base.cfg.flush_batch {
                        dirty.push(b);
                    }
                }
                _ => {}
            }
            if clean.len() >= want {
                break;
            }
        }
        (clean, dirty)
    }

    /// Try X on candidate `b` (never waits) and check it is evictable.
    fn try_evict_lock(&self, b: DescId, marked_only: bool) -> bool {
        if marked_only
            && self.base.core.word(b).load().state() != LockState::Marked
        {
            return false; // accessed since the clock marked it
        }
        if self.base.core.try_lock(b, LatchMode::Exclusive)
            != TryLock::Acquired
        {
            return false;
        }
        let m = self.base.core.meta(b);
        if m.page_id().is_none()
            || m.oldest() != 0
            || m.has_flag(F_BEING_WRITTEN | F_READ_IN)
        {
            self.base.core.release(b, LatchMode::Exclusive);
            return false;
        }
        true
    }
}

impl PoolBackend for VmBackend {
    fn base(&self) -> &PoolBase {
        &self.base
    }

    fn free_len(&self) -> usize {
        self.free_list().1.len()
    }

    fn pop_free(&self) -> Option<DescId> {
        self.free_list().1.pop()
    }

    fn push_free(&self, b: DescId) {
        self.free_list().1.push(b);
        self.base.core.notify_free_waiters();
    }

    fn find(&self, id: PageId) -> Option<DescId> {
        let at = self.space.locate(id)?;
        if at.word.load().is_evicted() {
            return None;
        }
        let b = at.desc.load(Ordering::Acquire);
        ((b as usize) < self.base.core.len()).then_some(b)
    }

    fn peek(&self, id: PageId) -> bool {
        self.space.locate(id).is_some_and(|a| !a.word.load().is_evicted())
    }

    async fn latch_resident(
        &self,
        id: PageId,
        latch: LatchMode,
    ) -> Option<Latched<'_>> {
        let core = &self.base.core;
        loop {
            let at = self.space.locate(id)?;
            self.debug_not_held(&at);
            core.lot.latch(at.word, latch).await.ok()?;
            if let Some(b) = self.check_latched(&at, id) {
                return Some(Latched { b, word: at.word, frame: at.frame });
            }
            core.release_word(at.word, latch);
            tokio::task::yield_now().await;
        }
    }

    fn try_get(&self, id: PageId, latch: LatchMode) -> Option<Latched<'_>> {
        let at = self.space.locate(id)?;
        let r = if latch.is_x() {
            at.word.try_lock_x()
        } else {
            at.word.try_lock_s()
        };
        if r != TryLock::Acquired {
            return None;
        }
        match self.check_latched(&at, id) {
            Some(b) if !self.base.core.meta(b).has_flag(F_READ_IN) => {
                Some(Latched { b, word: at.word, frame: at.frame })
            }
            _ => {
                self.base.core.release_word(at.word, latch);
                None
            }
        }
    }

    fn prepare(&self, id: PageId) -> Result<(), DbErr> {
        self.locate_or_grow(id).map(|_| ())
    }

    fn publish(
        &self,
        id: PageId,
        b: DescId,
        zip: (usize, Option<BuddyBlock>),
        read_in: bool,
    ) -> Option<Published<'_>> {
        let at = self.space.locate(id).filter(|at| at.word.claim());
        let Some(at) = at else {
            self.push_free(b);
            free_zip_block(self, zip.1);
            return None;
        };
        // X is held on the page `b` is about to describe.
        install_zip(self, b, zip);
        let m = self.base.core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        if read_in {
            m.set_flag(F_READ_IN);
            self.insert_old(m);
        }
        at.desc.store(b, Ordering::Release);
        // SAFETY: X is held on `at.word` (claimed above), whose memory and
        // frame live in the arenas (U7).
        unsafe { self.base.core.bind(b, at.word, at.frame) };
        // SAFETY: U4: X held, no I/O on the frame yet.
        unsafe { self.ops.prepare_reuse(at.frame, UNIV_PAGE_SIZE) };
        let page = Latched { b, word: at.word, frame: at.frame };
        Some(Published { page, pin: None })
    }

    fn discard(&self, b: DescId) {
        self.release_frames(&[self.base.core.frame_ptr(b)]);
        self.finish_evict(b);
    }

    /// `buf_page_set_accessed_make_young` on an access to `b`: an old
    /// page accessed again after `lru_block_access_recency` ms since its
    /// first access (with 0, once the clock has evicted a quarter of the
    /// young share of the pool) is made young, as
    /// `buf_page_peek_if_too_old`. Returns the access time before this
    /// access (0: the first).
    fn touch(&self, b: DescId) -> u32 {
        let m = self.base.core.meta(b);
        let at = m.access_time.load(Ordering::Relaxed);
        if m.has_flag(F_OLD) {
            let clk = self.base.freed_clock.load(Ordering::Relaxed);
            let t = &self.base.core.tuning;
            let threshold = t.lru_old_threshold_ms();
            let too_old = if clk == 0 {
                false
            } else if threshold != 0 {
                let r = at > 0
                    && self.base.core.now_ms().wrapping_sub(at) >= threshold;
                if !r {
                    Counters::inc(&self.base.core.counters.not_made_young);
                }
                r
            } else {
                // An old page was put at the midpoint with a freed-page
                // clock of 0.
                clk > self.base.core.len() as u64
                    * (super::lru::BUF_LRU_OLD_RATIO_DIV - t.lru_old_ratio())
                        as u64
                    / (super::lru::BUF_LRU_OLD_RATIO_DIV as u64 * 4)
            };
            if too_old {
                if m.flags.fetch_and(!F_OLD, Ordering::AcqRel) & F_OLD != 0 {
                    self.n_old.fetch_sub(1, Ordering::Relaxed);
                    Counters::inc(&self.base.core.counters.made_young);
                }
                return at;
            }
        }
        if at == 0 {
            self.base.core.set_accessed(b);
        }
        at
    }

    fn read_ahead_done(&self, page: Latched<'_>) {
        // Read-ahead is inserted marked (D10): a first access unmarks.
        page.word.mark();
    }

    /// One batch eviction round (5.5). Returns the number of descriptors
    /// freed.
    async fn evict_round(&self, want: usize) -> Result<usize, DbErr> {
        let batch = want.max(
            (self.base.core.len() / 8).clamp(1, self.base.cfg.flush_batch),
        );
        let (clean, dirty) = self.clock_candidates(batch);
        let mut locked: Vec<DescId> = clean
            .into_iter()
            .filter(|&b| self.try_evict_lock(b, true))
            .collect();
        if locked.len() < want && !dirty.is_empty() {
            // X-locked clean candidates wait for the batch: the write path
            // only tries latches, so this cannot deadlock (L-TRY).
            if let Err(e) =
                self.base.flush.write_batch(&self.base.core, &dirty).await
            {
                for &b in &locked {
                    self.base.core.release(b, LatchMode::Exclusive);
                }
                return Err(e);
            }
            // The flusher's try-S cleared the mark: accept UNLOCKED.
            locked.extend(
                dirty.into_iter().filter(|&b| self.try_evict_lock(b, false)),
            );
        }
        let frames: Vec<_> =
            locked.iter().map(|&b| self.base.core.frame_ptr(b)).collect();
        self.release_frames(&frames);
        for &b in &locked {
            self.finish_evict(b);
        }
        Counters::add(&self.base.core.counters.evicted, locked.len() as u64);
        self.base
            .freed_clock
            .fetch_add(locked.len() as u64, Ordering::Relaxed);
        Ok(locked.len())
    }

    fn space_sized(&self, space: SpaceId, pages: u32) -> Result<(), DbErr> {
        self.space.ensure(space, u64::from(pages))
    }

    /// Recycles the space's segments (3.8, 5.7).
    fn space_dropped(&self, space: SpaceId) {
        if self.base.pages_of(space).is_empty() {
            // SAFETY: U4: no page of `space` is resident (checked above;
            // callers guarantee no new users of a space being dropped).
            unsafe { self.space.release_space(space) };
        } else {
            warn!(
                space,
                "drop_space: pages of the space were loaded again; segments kept"
            );
        }
    }

    fn check_quiescent(&self) {
        let core = &self.base.core;
        let mut bound = 0;
        for b in 0..core.len() as DescId {
            let Some(id) = core.meta(b).page_id() else {
                assert!(!core.is_bound(b), "free desc {b} bound");
                continue;
            };
            bound += 1;
            let w = core.word(b).load();
            assert!(!w.waiters() && !w.x_waiting(), "desc {b}: {w:?}");
            assert!(
                matches!(w.state(), LockState::Unlocked | LockState::Marked),
                "desc {b} ({id}) latched or evicted: {w:?}"
            );
            let at =
                self.space.locate(id).expect("resident page has a segment");
            assert!(std::ptr::eq(at.word, core.word(b)), "desc {b} word");
            assert_eq!(at.frame, core.frame_ptr(b), "desc {b} frame");
            assert_eq!(at.desc.load(Ordering::Acquire), b, "desc {b} index");
        }
        assert_eq!(
            self.free_len() + bound + core.buddy_chunks(),
            core.len(),
            "descriptors leaked"
        );
    }
}
