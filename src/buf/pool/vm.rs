//! `VmPool`: the vmcache buffer pool (design section 5; [VMC] = Leis et
//! al., *Virtual-Memory Assisted Buffer Management*, SIGMOD'23).
//!
//! ```text
//! address space: arenas of [frames | PageWords | desc indices]  (vm_space)
//!                per-space doubling segments; page -> addresses is arithmetic
//! descriptors:   PoolCore in External layout: FrameMeta[N] + bound (word, frame)
//!                N = the largest size; the pool uses as many as its size
//! free:          Mutex<Descriptors>                               (L2)
//! evictor:       Clock (or MidpointLru)                          (evict)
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
//! **Eviction** (5.5). The policy chooses a batch of victims
//! ([`evict`](super::evict)). Each is *tried* X (never waited for), and the
//! memory of the batch is released in one `VmOps::release` call (adjacent
//! pages coalesced) before the words become `EVICTED` (v+1).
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
        atomic::{AtomicU64, Ordering},
    },
};

use super::{
    api::{BufPoolConfig, LatchMode},
    backend::{Fix, Found, Place, Pool, PoolBackend, PoolBase, PoolDeps},
    buddy::BuddyBlock,
    core::PoolCore,
    evict::{Clock, Evictor, MidpointLru},
    meta::{DescId, F_BEING_WRITTEN, F_READ_IN, encode_page_id},
    sync::fence,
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

/// Pages at fixed virtual addresses, with the policy `E`.
#[derive(Debug)]
pub struct VmBackend<E> {
    // Field order: `base.core` holds raw pointers into `space`'s arenas and
    // is declared first, so it is dropped first (nothing dereferences them
    // in drop either way).
    base: PoolBase,
    space: AddressSpace,
    ops: Arc<dyn VmOps>,
    evictor: E,
    release_calls: AtomicU64,
    released_pages: AtomicU64,
}

/// The vmcache buffer pool.
pub type VmPool = Pool<VmBackend<Clock>>;

/// The vmcache buffer pool with the LRU list.
pub type VmLruPool = Pool<VmBackend<MidpointLru>>;

impl VmPool {
    /// Number of "old" pages (tests).
    pub fn n_old(&self) -> usize {
        self.inner.evictor.n_old()
    }
}

impl<E: Evictor> Pool<VmBackend<E>> {
    /// A pool of `cfg.n_frames` resident pages, which can grow up to
    /// `cfg.max_frames`, over the `VmOps` chosen by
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
        if cfg.n_frames < 2 || cfg.max_frames > u32::MAX as usize / 2 {
            return Err(VmError::Config("n_frames out of range"));
        }
        let space = AddressSpace::new(ops.clone(), cfg.vm.space)?;
        let n = cfg.max_frames.max(cfg.n_frames);
        // SAFETY: U7: every word/frame bound to a descriptor lies in
        // `space`'s arenas, which live as long as the core (same struct,
        // dropped together; arenas are unmapped only after all users).
        let core = unsafe { PoolCore::new_external(n, cfg.lot_buckets) };
        let flusher = deps.background_flusher;
        let base = PoolBase::new(core, cfg, deps);
        let backend = VmBackend {
            evictor: E::new(&base),
            base,
            space,
            ops,
            release_calls: AtomicU64::new(0),
            released_pages: AtomicU64::new(0),
        };
        Ok(Self::start(backend, flusher))
    }

    /// `VmPool`-specific statistics.
    pub fn vm_stats(&self) -> VmPoolStats {
        let i = &self.inner;
        VmPoolStats {
            ops: i.ops.name(),
            space: i.space.stats(),
            resident: i.base.n_used(),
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

impl<E: Evictor> VmBackend<E> {
    /// Evict X-held descriptor `b` after its memory was released: metadata
    /// reset, unbind, `EVICTED` (v+1, wakes waiters), descriptor freed.
    fn finish_evict(&self, b: DescId) {
        let word = self.base.core.word(b);
        let m = self.base.core.meta(b);
        self.evictor.remove(&self.base, b);
        // SAFETY: U3: X is held on `b` (caller).
        let zblock = unsafe { self.base.core.zip_take_block(b) };
        self.base.free_zip_block(zblock);
        m.reset();
        self.base.core.unbind(b);
        self.base.core.evict_word_at(word);
        self.base.push_free(b);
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

    /// Try X on candidate `b` (never waits) and check it is evictable.
    fn try_evict_lock(&self, b: DescId) -> bool {
        if self.base.core.try_lock(b, LatchMode::Exclusive)
            != TryLock::Acquired
        {
            return false;
        }
        let m = self.base.core.meta(b);
        if m.page_id().is_none()
            || m.oldest() != 0
            || m.has_flag(F_BEING_WRITTEN | F_READ_IN)
            || m.fix.load(Ordering::Acquire) != 0
        {
            self.base.core.release(b, LatchMode::Exclusive);
            return false;
        }
        true
    }
}

impl<E: Evictor> PoolBackend for VmBackend<E> {
    const RESIZES: bool = true;

    type Evictor = E;

    fn base(&self) -> &PoolBase {
        &self.base
    }

    fn evictor(&self) -> &E {
        &self.evictor
    }

    fn find(&self, id: PageId) -> Option<DescId> {
        self.lookup(id).map(|f| f.page.b)
    }

    /// The descriptor index is read without the latch, so it can be that of
    /// the page's last stay in the pool while the page comes in again.
    fn lookup(&self, id: PageId) -> Option<Found<'_>> {
        let PageAddr { word, frame, desc } = self.space.locate(id)?;
        let b = desc.load(Ordering::Acquire);
        if word.load().is_evicted() || b as usize >= self.base.core.len() {
            return None;
        }
        Some(Found { page: Place { b, word, frame }, pin: None })
    }

    /// Grows the space's segments on demand (a miss or create on a page
    /// beyond the reserved range). The caller has acquired the space. If it is
    /// dropped meanwhile, they can be gone again, and `publish` finds none.
    fn prepare(&self, id: PageId) -> Result<(), DbErr> {
        if self.space.locate(id).is_some() {
            return Ok(());
        }
        self.space.ensure(id.space_id, u64::from(id.page_no) + 1)
    }

    fn publish(
        &self,
        id: PageId,
        b: DescId,
        zip: (usize, Option<BuddyBlock>),
        read_in: bool,
    ) -> Option<Found<'_>> {
        let m = self.base.core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        // Either this finds that the space is being deleted, or
        // `space_dropped` finds the page.
        fence(Ordering::SeqCst);
        let at = match self.base.flush.fil.check_not_deleting(id.space_id) {
            Ok(()) => self.space.locate(id).filter(|at| at.word.claim()),
            Err(_) => None,
        };
        let Some(at) = at else {
            m.reset();
            self.base.push_free(b);
            self.base.free_zip_block(zip.1);
            return None;
        };
        // X is held on the page `b` is about to describe.
        self.base.install_zip(b, zip);
        if read_in {
            m.set_flag(F_READ_IN);
        }
        at.desc.store(b, Ordering::Release);
        // SAFETY: X is held on `at.word` (claimed above), whose memory and
        // frame live in the arenas (U7).
        unsafe { self.base.core.bind(b, at.word, at.frame) };
        // SAFETY: U4: X held, no I/O on the frame yet.
        unsafe { self.ops.prepare_reuse(at.frame, UNIV_PAGE_SIZE) };
        // Nobody can evict the page yet: X is held. Without the pin, tasks that
        // compete for the last frame can evict each other's pages for ever,
        // each before the task that asked for the page has latched it.
        let pin = Some(Fix::new(&self.base.core, b));
        self.evictor.insert(&self.base, b, read_in);
        let page = Place { b, word: at.word, frame: at.frame };
        Some(Found { page, pin })
    }

    fn discard(&self, b: DescId) {
        self.release_frames(&[self.base.core.frame_ptr(b)]);
        self.finish_evict(b);
    }

    fn evict_batch(&self) -> usize {
        (self.base.size() / 8).clamp(1, self.base.cfg.flush_batch)
    }

    /// Releases the memory of all pages it could latch in one batch (5.5).
    fn evict(&self, victims: impl Iterator<Item = DescId>) -> usize {
        let locked: Vec<DescId> =
            victims.filter(|&b| self.try_evict_lock(b)).collect();
        let frames: Vec<_> =
            locked.iter().map(|&b| self.base.core.frame_ptr(b)).collect();
        self.release_frames(&frames);
        for &b in &locked {
            self.base.core.note_evicted(b);
            self.finish_evict(b);
        }
        locked.len()
    }

    fn space_sized(&self, space: SpaceId, pages: u32) -> Result<(), DbErr> {
        self.space.ensure(space, u64::from(pages))
    }

    /// Recycles the space's segments (3.8, 5.7).
    fn space_dropped(&self, space: SpaceId) -> bool {
        // See `publish`.
        fence(Ordering::SeqCst);
        let dropped = self.base.pages_of(space).is_empty();
        if dropped {
            // SAFETY: U4: no page of `space` is resident (checked above), and
            // `publish` refuses new ones.
            unsafe { self.space.release_space(space) };
        }
        dropped
    }

    fn check_quiescent(&self) {
        let core = &self.base.core;
        for b in 0..core.len() as DescId {
            let Some(id) = core.meta(b).page_id() else {
                assert!(!core.is_bound(b), "free desc {b} bound");
                continue;
            };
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
            assert_eq!(
                core.meta(b).fix.load(Ordering::Acquire),
                0,
                "desc {b}"
            );
        }
    }
}
