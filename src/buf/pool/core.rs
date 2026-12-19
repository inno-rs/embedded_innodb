//! `PoolCore`: the implementation-independent part of a pool that guards
//! talk to (state words, frames, descriptors, the parking lot, counters).

use std::{
    alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error},
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering},
    },
};

use tokio::sync::Notify;

use super::{
    api::LatchMode,
    meta::{DescId, FrameMeta},
    park::{LatchFuture, ParkingLot},
    word::{PageWord, TryLock},
};
use super::{guard::PageWriteGuard, runtime::BoxFuture};
use crate::innodb::innodb0types::{PageId, UNIV_PAGE_SIZE};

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
    /// Tasks waiting in `ensure_free`; guard drops notify only while > 0.
    pub(crate) free_waiters: AtomicUsize,
    pub(crate) free_notify: Notify,
    pub(crate) counters: Counters,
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
    /// Runs in the reading task with the page X-latched; dropping the
    /// guard releases the latch, and only then do waiters get the page.
    /// It may read other pages, but must not wait for a latch on this
    /// one, nor for anything a task waiting for this page holds.
    fn on_read(&self, page: PageWriteGuard<'static>)
    -> BoxFuture<'static, ()>;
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
            free_waiters: AtomicUsize::new(0),
            free_notify: Notify::new(),
            counters: Counters::default(),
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
            free_waiters: AtomicUsize::new(0),
            free_notify: Notify::new(),
            counters: Counters::default(),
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

    /// Number of frames (descriptors).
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
    pub fn meta(&self, b: DescId) -> &FrameMeta {
        &self.meta[b as usize]
    }

    /// Address of frame `b` (External: the frame bound to `b`; panics if
    /// none).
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
