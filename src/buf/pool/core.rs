//! `PoolCore`: the implementation-independent part of a pool that guards
//! talk to (state words, frames, descriptors, the parking lot, counters).

use std::{
    alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error},
    cell::UnsafeCell,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicPtr, AtomicU64, Ordering},
    },
};

#[cfg(not(test))]
use std::time::Instant;
// The clock that a simulation can pause (src/tests/test0sim.rs).
#[cfg(test)]
use tokio::time::Instant;

use super::{
    api::{LatchMode, PoolTuning},
    meta::{DescId, F_READ_AHEAD, FrameMeta},
    park::{LatchFuture, ParkingLot},
    word::{PageWord, TryLock},
};
use super::{
    buddy::{BuddyAlloc, BuddyBlock},
    guard::PageWriteGuard,
    runtime::BoxFuture,
};
use crate::{
    innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
    log::log0room::LogRoom,
    page::page0zip::PageZipDes,
    ut::ut0sync::{AtomicUsize, Notify},
};

/// The compressed image of the page of a descriptor, for a page of a
/// compressed tablespace (design "Compressed pages"): the descriptor
/// (`buf_page_t::zip`) and the buddy block its bytes are accounted to.
#[derive(Debug)]
pub(crate) struct ZipSlot {
    pub(crate) zip: PageZipDes,
    pub(crate) block: Option<BuddyBlock>,
}

/// Per-descriptor [`ZipSlot`], accessed under the page latch of the
/// descriptor exactly like its frame (U2, U3): `None` for a page of an
/// uncompressed space.
#[derive(Debug, Default)]
struct ZipCell(UnsafeCell<Option<ZipSlot>>);

// SAFETY: U2/U3: the cell is read only under an S or X latch of its
// descriptor and written only under X, like the frame.
unsafe impl Sync for ZipCell {}

/// One allocation of `n` page frames, each `UNIV_PAGE_SIZE`-aligned and
/// zero-initialized. Frame memory is only reached through raw pointers
/// (never through a reference to the whole array), so disjoint frames can
/// be borrowed independently under their own latches.
#[derive(Debug)]
pub(crate) struct FrameArray {
    ptr: NonNull<u8>,
    n: usize,
}

// SAFETY: U1-U5 (design 6.1). The array is plain memory; every access to a
// frame goes through a guard or through the X-holding read-in/create path
// of that frame's state word, which serializes writers against readers.
unsafe impl Send for FrameArray {}
// SAFETY: as above; `&FrameArray` only hands out raw pointers.
unsafe impl Sync for FrameArray {}

impl FrameArray {
    fn layout(n: usize) -> Layout {
        Layout::from_size_align(
            n.max(1).checked_mul(UNIV_PAGE_SIZE).expect("pool size overflow"),
            UNIV_PAGE_SIZE,
        )
        .expect("frame layout")
    }

    pub(crate) fn new(n: usize) -> Self {
        let layout = Self::layout(n);
        // SAFETY: the layout has a non-zero size.
        let p = unsafe { alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(p) else { handle_alloc_error(layout) };
        Self { ptr, n }
    }

    /// Address of frame `b`.
    pub(crate) fn frame(&self, b: DescId) -> NonNull<u8> {
        let b = b as usize;
        assert!(b < self.n, "frame index {b} out of range");
        // SAFETY: `b < n`, so the offset stays inside the allocation.
        unsafe { self.ptr.add(b * UNIV_PAGE_SIZE) }
    }

    pub(crate) fn len(&self) -> usize {
        self.n
    }
}

impl Drop for FrameArray {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout. U4/U5: the array is
        // dropped with the last `Arc` of its pool, so no guard or I/O can
        // still reference it.
        unsafe { dealloc(self.ptr.as_ptr(), Self::layout(self.n)) }
    }
}

/// Operation counters (design 3.10). Plain atomics; per-core sharding is a
/// later optimization.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) read_requests: AtomicU64,
    pub(crate) reads: AtomicU64,
    pub(crate) created: AtomicU64,
    pub(crate) written: AtomicU64,
    pub(crate) evicted: AtomicU64,
    pub(crate) waited_for_free: AtomicU64,
    pub(crate) dblwr_pages: AtomicU64,
    pub(crate) dblwr_writes: AtomicU64,
    pub(crate) read_errors: AtomicU64,
    /// `buf_pool->stat.n_ra_pages_read`.
    pub(crate) read_ahead: AtomicU64,
    /// `buf_pool->stat.n_ra_pages_evicted`.
    pub(crate) read_ahead_evicted: AtomicU64,
    /// `buf_pool->stat.n_pages_made_young`.
    pub(crate) made_young: AtomicU64,
    /// `buf_pool->stat.n_pages_not_made_young`.
    pub(crate) not_made_young: AtomicU64,
}

impl Counters {
    pub(crate) fn inc(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add(c: &AtomicU64, n: u64) {
        c.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn get(c: &AtomicU64) -> u64 {
        c.load(Ordering::Relaxed)
    }
}

/// Where descriptor `b`'s state word and frame live.
#[derive(Debug)]
enum FrameLayout {
    /// `HashPool`: word `b` and frame `b` are owned by the core.
    Dense { words: Box<[PageWord]>, frames: FrameArray },
    /// `VmPool`: words and frames live in the pool's address space and are
    /// bound to a descriptor while the page is resident (design 5.4).
    External {
        words: Box<[AtomicPtr<PageWord>]>,
        frames: Box<[AtomicPtr<u8>]>,
        /// Returned by `word(b)` for an unbound descriptor: always
        /// `EVICTED` (never claimed).
        unbound: PageWord,
    },
}

/// The shared core of a pool.
#[derive(Debug)]
pub struct PoolCore {
    pub(crate) lot: ParkingLot,
    /// Runs when a page has been read in (`ibuf_merge_or_delete_for_page`
    /// in `buf_page_io_complete`).
    read_hook: parking_lot::RwLock<Option<Arc<dyn ReadHook>>>,
    layout: FrameLayout,
    meta: Box<[FrameMeta]>,
    /// Compressed images, one cell per descriptor.
    zips: Box<[ZipCell]>,
    /// Accounting of the compressed images: 16 KiB chunks taken out of
    /// the pool's free descriptors (frames), split into 1..16 KiB blocks
    /// (`buf_buddy`). A leaf lock.
    buddy: parking_lot::Mutex<BuddyAlloc<DescId>>,
    /// Tasks waiting in `ensure_free`; guard drops notify only while > 0.
    pub(crate) free_waiters: AtomicUsize,
    pub(crate) free_notify: Notify,
    pub(crate) counters: Counters,
    /// Pages with [`F_READ_AHEAD`].
    pub(crate) unused_ahead: AtomicUsize,
    /// Settings that may change while the pool runs.
    pub(crate) tuning: PoolTuning,
    /// Origin of the page access times ([`PoolCore::now_ms`]).
    epoch: Instant,
    #[cfg(debug_assertions)]
    held: HeldLatches,
}

/// Work done on a page just read from disk, before anyone else can latch
/// it: 1.0.6 merges the insert buffer in `buf_page_io_complete`, in the
/// thread that completed the read, with the page still X-latched.
pub trait ReadHook: Send + Sync + std::fmt::Debug + 'static {
    /// Whether [`on_read`](Self::on_read) should run for `id`. Cheap; no
    /// latches.
    fn wants(&self, id: PageId) -> bool;
    /// Room in the log for what [`on_read`](Self::on_read) writes, for a
    /// page that is read ahead. Who reads a page with a mini-transaction has
    /// room already.
    fn try_room(&self) -> Option<LogRoom> {
        Some(LogRoom::unlimited())
    }
    /// Runs in the reading task with the page X-latched; dropping the
    /// guard releases the latch, and only then do waiters get the page.
    /// It may read other pages, but must not wait for a latch on this
    /// one, nor for anything a task waiting for this page holds.
    ///
    /// If the work can't be done, it gives the guard back with the error.
    /// Then nobody gets the page, and the read fails.
    fn on_read(
        &self,
        page: PageWriteGuard<'static>,
    ) -> BoxFuture<'static, Result<(), (PageWriteGuard<'static>, DbErr)>>;
}

impl PoolCore {
    /// Installs (or with `None` removes) the read hook.
    pub fn set_read_hook(&self, hook: Option<Arc<dyn ReadHook>>) {
        *self.read_hook.write() = hook;
    }

    /// The read hook, if one is installed and wants `id`.
    pub(crate) fn read_hook_for(
        &self,
        id: PageId,
    ) -> Option<Arc<dyn ReadHook>> {
        self.read_hook.read().as_ref().filter(|h| h.wants(id)).cloned()
    }

    /// `ut_time_ms` for page access times: milliseconds since the core
    /// was made, plus one (0 means "never accessed"). Wraps after 49
    /// days, as the 32-bit `access_time` of 1.0.6.
    pub(crate) fn now_ms(&self) -> u32 {
        (self.epoch.elapsed().as_millis() as u32).wrapping_add(1).max(1)
    }

    /// `buf_page_set_accessed`: records the first access of descriptor
    /// `b`; returns the previous access time (0: this is the first
    /// access, `buf_page_is_accessed` was false).
    pub(crate) fn set_accessed(&self, b: DescId) -> u32 {
        let m = self.meta(b);
        let t = m.access_time.load(Ordering::Relaxed);
        if t == 0 {
            m.access_time.store(self.now_ms(), Ordering::Relaxed);
        }
        t
    }

    /// The page in `b` (X held) is being read ahead.
    pub(crate) fn begin_read_ahead(&self, b: DescId) {
        self.unused_ahead.fetch_add(1, Ordering::Relaxed);
        self.meta(b).set_flag(F_READ_AHEAD);
    }

    /// The page in `b` (latched) is used for the first time, or leaves the
    /// pool. Returns whether it was read ahead and not used until now.
    pub(crate) fn end_read_ahead(&self, b: DescId) -> bool {
        let m = self.meta(b);
        let was = m.has_flag(F_READ_AHEAD) && m.take_flag(F_READ_AHEAD);
        if was {
            self.unused_ahead.fetch_sub(1, Ordering::Relaxed);
        }
        was
    }

    /// The page in `b` (X held) is evicted. Counts it if it was read ahead
    /// for nothing.
    pub(crate) fn note_evicted(&self, b: DescId) {
        if self.end_read_ahead(b) {
            Counters::inc(&self.counters.read_ahead_evicted);
        }
    }

    /// A core with `n` evicted frames and a parking lot of `lot_buckets`
    /// buckets (0 = sized for the host).
    pub fn new(n: usize, lot_buckets: usize) -> Self {
        Self {
            lot: if lot_buckets == 0 {
                ParkingLot::for_host()
            } else {
                ParkingLot::new(lot_buckets)
            },
            read_hook: parking_lot::RwLock::new(None),
            layout: FrameLayout::Dense {
                words: (0..n).map(|_| PageWord::new()).collect(),
                frames: FrameArray::new(n),
            },
            meta: (0..n).map(|_| FrameMeta::default()).collect(),
            zips: (0..n).map(|_| ZipCell::default()).collect(),
            buddy: parking_lot::Mutex::new(BuddyAlloc::new()),
            free_waiters: AtomicUsize::new(0),
            unused_ahead: AtomicUsize::new(0),
            free_notify: Notify::new(),
            counters: Counters::default(),
            tuning: PoolTuning::default(),
            epoch: Instant::now(),
            #[cfg(debug_assertions)]
            held: HeldLatches::default(),
        }
    }

    /// A core with `n` descriptors whose words and frames live elsewhere
    /// (`VmPool`): they are attached with [`PoolCore::bind`].
    ///
    /// # Safety
    ///
    /// Every word and frame later bound must stay valid (mapped, never
    /// freed) for as long as this core is alive (U7).
    pub(crate) unsafe fn new_external(n: usize, lot_buckets: usize) -> Self {
        Self {
            lot: if lot_buckets == 0 {
                ParkingLot::for_host()
            } else {
                ParkingLot::new(lot_buckets)
            },
            read_hook: parking_lot::RwLock::new(None),
            layout: FrameLayout::External {
                words: (0..n)
                    .map(|_| AtomicPtr::new(std::ptr::null_mut()))
                    .collect(),
                frames: (0..n)
                    .map(|_| AtomicPtr::new(std::ptr::null_mut()))
                    .collect(),
                unbound: PageWord::new(),
            },
            meta: (0..n).map(|_| FrameMeta::default()).collect(),
            zips: (0..n).map(|_| ZipCell::default()).collect(),
            buddy: parking_lot::Mutex::new(BuddyAlloc::new()),
            free_waiters: AtomicUsize::new(0),
            unused_ahead: AtomicUsize::new(0),
            free_notify: Notify::new(),
            counters: Counters::default(),
            tuning: PoolTuning::default(),
            epoch: Instant::now(),
            #[cfg(debug_assertions)]
            held: HeldLatches::default(),
        }
    }

    /// Attach `word` and `frame` to descriptor `b` (External layout).
    ///
    /// # Safety
    ///
    /// The caller holds X on `word`, and both satisfy the contract of
    /// [`PoolCore::new_external`].
    pub(crate) unsafe fn bind(
        &self,
        b: DescId,
        word: &PageWord,
        frame: NonNull<u8>,
    ) {
        let FrameLayout::External { words, frames, .. } = &self.layout else {
            panic!("bind on a dense pool core");
        };
        frames[b as usize].store(frame.as_ptr(), Ordering::Release);
        words[b as usize].store(
            word as *const PageWord as *mut PageWord,
            Ordering::Release,
        );
    }

    /// Detach descriptor `b` (External layout; X held on its word).
    pub(crate) fn unbind(&self, b: DescId) {
        let FrameLayout::External { words, frames, .. } = &self.layout else {
            panic!("unbind on a dense pool core");
        };
        words[b as usize].store(std::ptr::null_mut(), Ordering::Release);
        frames[b as usize].store(std::ptr::null_mut(), Ordering::Release);
    }

    /// True if descriptor `b` has a word (always true for a dense core).
    pub(crate) fn is_bound(&self, b: DescId) -> bool {
        match &self.layout {
            FrameLayout::Dense { .. } => true,
            FrameLayout::External { words, .. } => {
                !words[b as usize].load(Ordering::Acquire).is_null()
            }
        }
    }

    /// Number of descriptors in the table. A pool that can grow uses only as
    /// many as its current size (`PoolBase::size`).
    pub fn len(&self) -> usize {
        self.meta.len()
    }

    /// True if the pool has no frames.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// State word of frame `b`. For an External core this is the word
    /// currently bound to `b` (an always-`EVICTED` word if none); the
    /// binding is stable only while a latch on that word is held.
    #[inline]
    pub fn word(&self, b: DescId) -> &PageWord {
        match &self.layout {
            FrameLayout::Dense { words, .. } => &words[b as usize],
            FrameLayout::External { words, unbound, .. } => {
                let p = words[b as usize].load(Ordering::Acquire);
                // SAFETY: U7: a bound word stays valid while the core lives
                // (contract of `new_external`/`bind`).
                unsafe { p.as_ref() }.unwrap_or(unbound)
            }
        }
    }

    /// Try to latch descriptor `b` in `mode` without waiting. For an
    /// External core the binding is re-checked after the CAS, so a latch
    /// is only reported for the page `b` describes (a descriptor rebound
    /// between the load and the CAS gives `Busy`).
    pub(crate) fn try_lock(&self, b: DescId, mode: LatchMode) -> TryLock {
        let w = self.word(b);
        let r = if mode.is_x() { w.try_lock_x() } else { w.try_lock_s() };
        if r == TryLock::Acquired
            && let FrameLayout::External { words, .. } = &self.layout
            && !std::ptr::eq(words[b as usize].load(Ordering::Acquire), w)
        {
            self.release_word(w, mode);
            return TryLock::Busy;
        }
        r
    }

    /// Descriptor of frame `b`.
    #[inline]
    pub fn meta(&self, b: DescId) -> &FrameMeta {
        &self.meta[b as usize]
    }

    /// Address of frame `b` (External: the frame bound to `b`; panics if
    /// none).
    #[inline]
    pub(crate) fn frame_ptr(&self, b: DescId) -> NonNull<u8> {
        match &self.layout {
            FrameLayout::Dense { frames, .. } => frames.frame(b),
            FrameLayout::External { frames, .. } => {
                NonNull::new(frames[b as usize].load(Ordering::Acquire))
                    .unwrap_or_else(|| panic!("descriptor {b} is not bound"))
            }
        }
    }

    /// Frame `b` as a shared slice.
    ///
    /// # Safety
    ///
    /// The caller holds S or X on `word(b)` (U2) for the whole lifetime of
    /// the returned slice, or otherwise excludes writers to the frame.
    pub(crate) unsafe fn frame(&self, b: DescId) -> &[u8] {
        // SAFETY: in bounds (FrameArray::frame); no writer per the
        // caller's contract.
        unsafe {
            std::slice::from_raw_parts(
                self.frame_ptr(b).as_ptr(),
                UNIV_PAGE_SIZE,
            )
        }
    }

    /// Frame `b` as a mutable slice.
    ///
    /// # Safety
    ///
    /// The caller holds X on `word(b)` (U3) for the whole lifetime of the
    /// returned slice and creates no other reference to the frame.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn frame_mut(&self, b: DescId) -> &mut [u8] {
        // SAFETY: in bounds; X makes this the only access (caller).
        unsafe {
            std::slice::from_raw_parts_mut(
                self.frame_ptr(b).as_ptr(),
                UNIV_PAGE_SIZE,
            )
        }
    }

    /// The compressed image of descriptor `b`'s page, if it belongs to a
    /// compressed space.
    ///
    /// # Safety
    ///
    /// The caller holds S or X on `b` (U2) for the lifetime of the result.
    pub(crate) unsafe fn zip(&self, b: DescId) -> Option<&PageZipDes> {
        // SAFETY: no writer while S/X is held (caller).
        unsafe { (*self.zips[b as usize].0.get()).as_ref().map(|s| &s.zip) }
    }

    /// The zip slot of descriptor `b`, mutably.
    ///
    /// # Safety
    ///
    /// The caller holds X on `b` (U3) for the lifetime of the result and
    /// creates no other reference to the slot.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn zip_slot_mut(
        &self,
        b: DescId,
    ) -> &mut Option<ZipSlot> {
        // SAFETY: X makes this the only access (caller).
        unsafe { &mut *self.zips[b as usize].0.get() }
    }

    /// Frame and compressed image of `b`, both mutably.
    ///
    /// # Safety
    ///
    /// As [`PoolCore::frame_mut`] and [`PoolCore::zip_slot_mut`].
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn frame_and_zip_mut(
        &self,
        b: DescId,
    ) -> (&mut [u8], Option<&mut PageZipDes>) {
        // SAFETY: frame memory and the zip cell are disjoint; X held.
        unsafe {
            (
                self.frame_mut(b),
                self.zip_slot_mut(b).as_mut().map(|s| &mut s.zip),
            )
        }
    }

    /// Give descriptor `b` (X held, page being made resident) a zeroed
    /// compressed image of `zip_size` bytes accounted to `block`, or none
    /// for `zip_size == 0`. An image of the same size is reused. Returns
    /// the block the descriptor held before, which the caller frees.
    ///
    /// # Safety
    ///
    /// The caller holds X on `b`.
    pub(crate) unsafe fn zip_install(
        &self,
        b: DescId,
        zip_size: usize,
        block: Option<BuddyBlock>,
    ) -> Option<BuddyBlock> {
        // SAFETY: X held (caller).
        let slot = unsafe { self.zip_slot_mut(b) };
        if zip_size == 0 {
            return slot.take().and_then(|s| s.block);
        }
        match slot {
            Some(s) if s.zip.data.len() == zip_size => {
                s.zip.data.fill(0);
                s.zip.reset_log();
                std::mem::replace(&mut s.block, block)
            }
            _ => {
                let old = slot.take().and_then(|s| s.block);
                *slot =
                    Some(ZipSlot { zip: PageZipDes::new(zip_size), block });
                old
            }
        }
    }

    /// Detach the buddy block of descriptor `b` (X held; the page leaves
    /// the pool). The image itself is kept for reuse.
    ///
    /// # Safety
    ///
    /// The caller holds X on `b`, or `b` is free and unreachable.
    pub(crate) unsafe fn zip_take_block(
        &self,
        b: DescId,
    ) -> Option<BuddyBlock> {
        // SAFETY: X held (caller).
        unsafe { self.zip_slot_mut(b) }.as_mut().and_then(|s| s.block.take())
    }

    /// Drops the image that `b` has kept for reuse.
    ///
    /// # Safety
    ///
    /// `b` is free, and nobody else can take it.
    pub(crate) unsafe fn zip_drop(&self, b: DescId) {
        // SAFETY: nobody else can reach `b` (caller).
        *unsafe { self.zip_slot_mut(b) } = None;
    }

    /// Whether the unused `b` has kept an image, for the checks of a pool that
    /// nobody uses.
    pub(crate) fn zip_kept(&self, b: DescId) -> bool {
        // SAFETY: nobody uses the pool (caller).
        unsafe { self.zip_slot_mut(b) }.is_some()
    }

    /// A buddy block of `zip_size` bytes from the chunks held, `None` if a
    /// new chunk is needed.
    pub(crate) fn buddy_try_alloc(
        &self,
        zip_size: usize,
    ) -> Option<BuddyBlock> {
        self.buddy.lock().alloc(zip_size)
    }

    /// Allocate `zip_size` bytes, with `chunk` (a free descriptor taken out
    /// of circulation) as a new chunk. Returns `chunk` if there is a block
    /// without it meanwhile.
    pub(crate) fn buddy_add_chunk_alloc(
        &self,
        chunk: DescId,
        zip_size: usize,
    ) -> (BuddyBlock, Option<DescId>) {
        let mut a = self.buddy.lock();
        if let Some(b) = a.alloc(zip_size) {
            return (b, Some(chunk));
        }
        a.add_chunk(chunk);
        (a.alloc(zip_size).expect("a whole chunk is free"), None)
    }

    /// Free a buddy block; returns the descriptor of a chunk that became
    /// entirely free, which the caller returns to its free list.
    pub(crate) fn buddy_free(&self, block: BuddyBlock) -> Option<DescId> {
        self.buddy.lock().free(block)
    }

    /// Descriptors (frames) held as buddy chunks.
    pub fn buddy_chunks(&self) -> usize {
        self.buddy.lock().n_chunks()
    }

    /// Whether a buddy chunk is held for nothing.
    pub(crate) fn has_empty_buddy_chunk(&self) -> bool {
        self.buddy.lock().has_empty_chunk()
    }

    /// Whether `b` is held as a buddy chunk.
    pub(crate) fn is_buddy_chunk(&self, b: DescId) -> bool {
        self.buddy.lock().chunk_ids().any(|c| c == b)
    }

    /// Wait for `mode` on frame `b`'s word.
    pub(crate) fn latch(&self, b: DescId, mode: LatchMode) -> LatchFuture<'_> {
        self.lot.latch(self.word(b), mode)
    }

    /// Release a latch held in `mode` on frame `b`, waking waiters and any
    /// task waiting for a free frame.
    pub(crate) fn release(&self, b: DescId, mode: LatchMode) {
        self.release_word(self.word(b), mode);
    }

    /// Release a latch held in `mode` on `word` (a word of this pool).
    #[inline]
    pub(crate) fn release_word(&self, word: &PageWord, mode: LatchMode) {
        let old = if mode.is_x() { word.unlock_x() } else { word.unlock_s() };
        if old.waiters() {
            // An S release unparks only when it frees the word (X waiters
            // need zero holders; S waiters wait on X/XW or saturation).
            let freed = mode.is_x()
                || matches!(old.state(), super::word::LockState::Shared(1))
                || matches!(
                    old.state(),
                    super::word::LockState::Shared(super::word::MAX_SHARED)
                );
            if freed {
                self.lot.unpark(word);
            }
        }
        self.notify_free_waiters();
    }

    /// Evict frame `b` (X held): `EVICTED`, version + 1, wake everyone.
    pub(crate) fn evict_word(&self, b: DescId) {
        self.evict_word_at(self.word(b));
    }

    /// Evict `word` (X held): `EVICTED`, version + 1, wake everyone.
    pub(crate) fn evict_word_at(&self, word: &PageWord) {
        let old = word.evict();
        if old.waiters() {
            self.lot.unpark_all(word);
        }
    }

    /// Wake `ensure_free` waiters if there are any.
    pub(crate) fn notify_free_waiters(&self) {
        if self.free_waiters.load(Ordering::Acquire) > 0 {
            self.free_notify.notify_waiters();
        }
    }

    /// Debug: assert the current task does not already hold a latch on
    /// frame `b` (recursive latching deadlocks behind an X waiter, D18).
    #[inline]
    pub(crate) fn debug_assert_not_held(&self, b: DescId) {
        #[cfg(debug_assertions)]
        self.held.assert_not_held(b);
        let _ = b;
    }

    /// Debug: assert that the current task holds no latch.
    pub(crate) fn debug_assert_none_held(&self) {
        #[cfg(debug_assertions)]
        self.held.assert_none_held();
    }

    #[inline]
    pub(crate) fn debug_note_acquire(&self, b: DescId) -> HeldToken {
        #[cfg(debug_assertions)]
        return self.held.note(b);
        #[cfg(not(debug_assertions))]
        {
            let _ = b;
            HeldToken {}
        }
    }

    #[inline]
    pub(crate) fn debug_note_release(&self, b: DescId, t: HeldToken) {
        #[cfg(debug_assertions)]
        self.held.forget(b, t);
        let _ = (b, t);
    }

    /// Debug: number of latches recorded as held (quiescence checks).
    pub(crate) fn debug_held_count(&self) -> usize {
        #[cfg(debug_assertions)]
        return self.held.count();
        #[cfg(not(debug_assertions))]
        0
    }
}

/// Which task acquired a latch (debug builds).
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeldToken {
    #[cfg(debug_assertions)]
    task: Option<tokio::task::Id>,
}

/// Debug registry of (frame, task) latch holders, used to catch a task
/// latching a page it already holds. Keyed by Tokio task id: a guard may
/// move between threads, but it stays with its task (moving a guard to
/// another task makes the check conservative, never wrong in release).
#[cfg(debug_assertions)]
#[derive(Debug, Default)]
struct HeldLatches {
    map: std::sync::Mutex<
        std::collections::HashMap<DescId, Vec<Option<tokio::task::Id>>>,
    >,
}

#[cfg(debug_assertions)]
impl HeldLatches {
    fn lock(
        &self,
    ) -> std::sync::MutexGuard<
        '_,
        std::collections::HashMap<DescId, Vec<Option<tokio::task::Id>>>,
    > {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn assert_not_held(&self, b: DescId) {
        let Some(task) = tokio::task::try_id() else { return };
        let map = self.lock();
        if let Some(v) = map.get(&b) {
            assert!(
                !v.contains(&Some(task)),
                "task {task} re-latches frame {b} it already holds \
                 (recursive latching is forbidden, design 3.2 / D18)"
            );
        }
    }

    fn assert_none_held(&self) {
        let Some(task) = tokio::task::try_id() else { return };
        let map = self.lock();
        assert!(
            !map.values().any(|v| v.contains(&Some(task))),
            "task {task} still holds a latch"
        );
    }

    fn note(&self, b: DescId) -> HeldToken {
        let task = tokio::task::try_id();
        self.lock().entry(b).or_default().push(task);
        HeldToken { task }
    }

    fn forget(&self, b: DescId, t: HeldToken) {
        let mut map = self.lock();
        if let Some(v) = map.get_mut(&b) {
            if let Some(i) = v.iter().position(|x| *x == t.task) {
                v.swap_remove(i);
            }
            if v.is_empty() {
                map.remove(&b);
            }
        }
    }

    fn count(&self) -> usize {
        self.lock().values().map(Vec::len).sum()
    }
}
