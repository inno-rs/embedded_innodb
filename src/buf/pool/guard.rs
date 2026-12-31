//! Page guards (design 2.3, D2, D3, D15).
//!
//! One set of guard types serves every pool implementation. A guard is a
//! held latch on one page's state word plus the frame address; dropping it
//! is a state-word transition and, if `W` was set, an unpark. Nothing else
//! happens at unlatch, so no per-implementation `Drop` logic exists.
//!
//! * [`PageReadGuard`] holds S and implements only `AsRef<[u8]>`.
//! * [`PageWriteGuard`] holds X and implements `AsRef<[u8]>` and
//!   `AsMut<[u8]>` (which marks it dirty).
//!
//! So `Page<PageReadGuard>` has the read accessors only, and writing under
//! S does not compile:
//!
//! ```compile_fail
//! use innodb::buf::pool::PageReadGuard;
//! fn needs_write_access<B: AsMut<[u8]>>(_b: B) {}
//! fn under_s(g: PageReadGuard<'_>) {
//!     needs_write_access(g); // error: PageReadGuard has no AsMut
//! }
//! ```
//!
//! while the same code compiles for an X guard:
//!
//! ```
//! use innodb::buf::pool::PageWriteGuard;
//! fn needs_write_access<B: AsMut<[u8]>>(_b: B) {}
//! fn under_x(g: PageWriteGuard<'_>) {
//!     needs_write_access(g);
//! }
//! ```
//!
//! Both guards are `Send + Sync` and may be held across `.await`: the latch
//! has no thread affinity. Guards from `get` borrow the pool (`'p`); guards
//! from `get_owned` are `'static` and keep the pool alive through an `Arc`.

use std::{
    fmt, marker::PhantomData, mem::ManuallyDrop, ptr::NonNull, sync::Arc,
};

use super::{
    api::LatchMode,
    core::{Latched, PoolCore},
    meta::{DescId, F_READ_IN, F_UNFINISHED, FrameMeta},
    word::PageWord,
};
use crate::{
    innodb::innodb0types::{PageId, UNIV_PAGE_SIZE},
    page::page0zip::PageZipDes,
    ut::ut0latch::HeldToken,
};

/// Something that owns a [`PoolCore`] and can be kept alive by an `Arc`
/// (the pool's shared internals). Used by `'static` guards.
pub trait CoreOwner: Send + Sync + 'static {
    /// The core.
    fn core(&self) -> &PoolCore;
}

/// How a guard reaches its pool core.
pub(crate) enum PoolRef<'p> {
    /// Borrowed from the pool (`get`): no refcount traffic.
    Borrowed(&'p PoolCore),
    /// Owned (`get_owned`): keeps the pool alive; `'static`.
    Owned(Arc<dyn CoreOwner>),
}

impl PoolRef<'_> {
    fn core(&self) -> &PoolCore {
        match self {
            PoolRef::Borrowed(c) => c,
            PoolRef::Owned(o) => o.core(),
        }
    }
}

/// A held latch on one frame. Releases it on drop.
pub(crate) struct RawGuard<'p> {
    pool: PoolRef<'p>,
    word: NonNull<PageWord>,
    frame: NonNull<u8>,
    desc: DescId,
    id: PageId,
    mode: LatchMode,
    held: HeldToken,
    _p: PhantomData<&'p PoolCore>,
}

// SAFETY: U1-U5 (design 6.1). The latch is a state-word value, not a
// thread-bound lock, so it may be released from any thread; `frame` points
// into memory kept alive by `pool` (a borrow or an `Arc`) and is accessed
// only as allowed by the held latch.
unsafe impl Send for RawGuard<'_> {}
// SAFETY: `&RawGuard` exposes only shared frame access (`&[u8]`), which the
// held latch (S or X) makes data-race free (U2, U3).
unsafe impl Sync for RawGuard<'_> {}

impl<'p> RawGuard<'p> {
    /// Wrap a latch that the caller has already acquired in `mode` on frame
    /// `desc`, which holds page `id`.
    pub(crate) fn new(
        pool: PoolRef<'p>,
        desc: DescId,
        id: PageId,
        mode: LatchMode,
        how: Latched,
    ) -> Self {
        let core = pool.core();
        let frame = core.frame_ptr(desc);
        let word = NonNull::from(core.word(desc));
        // SAFETY: U7 for the word, which belongs to the pool.
        Self::new_at(
            pool,
            desc,
            id,
            mode,
            how,
            unsafe { word.as_ref() },
            frame,
        )
    }

    /// Wrap a latch already held in `mode` on `word`, the state word of
    /// page `id` whose frame is `frame` and descriptor `desc` (`VmPool`:
    /// words and frames are not indexed by descriptor). `word` and `frame`
    /// must belong to `pool` and stay valid while it lives (U7).
    pub(crate) fn new_at(
        pool: PoolRef<'p>,
        desc: DescId,
        id: PageId,
        mode: LatchMode,
        how: Latched,
        word: &PageWord,
        frame: NonNull<u8>,
    ) -> Self {
        // SAFETY: U1/U2: the caller holds the latch.
        let bytes = unsafe {
            std::slice::from_raw_parts(frame.as_ptr(), UNIV_PAGE_SIZE)
        };
        let held = pool.core().debug_note_acquire(desc, id, how, bytes);
        let word = NonNull::from(word);
        Self { pool, word, frame, desc, id, mode, held, _p: PhantomData }
    }

    fn core(&self) -> &PoolCore {
        self.pool.core()
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: U1/U2: the latch (S or X) is held for the guard's
        // lifetime and the slice borrows the guard, so no writer exists
        // while it is alive.
        unsafe {
            std::slice::from_raw_parts(self.frame.as_ptr(), UNIV_PAGE_SIZE)
        }
    }

    fn zip(&self) -> Option<&PageZipDes> {
        // SAFETY: U2: the latch (S or X) is held for the guard's lifetime
        // and the result borrows the guard.
        unsafe { self.core().zip(self.desc) }
    }

    /// # Safety
    /// Only for X guards (U3); the `&mut self` borrow makes it unique.
    unsafe fn bytes_and_zip_mut(
        &mut self,
    ) -> (&mut [u8], Option<&mut PageZipDes>) {
        debug_assert!(self.mode.is_x());
        let desc = self.desc;
        let frame = self.frame;
        let core: &PoolCore = self.pool.core();
        // SAFETY: X is held (caller), so no other guard of this page
        // exists; frame and zip cell are disjoint, and `&mut self`
        // excludes other borrows of this guard.
        unsafe {
            (
                std::slice::from_raw_parts_mut(frame.as_ptr(), UNIV_PAGE_SIZE),
                core.zip_slot_mut(desc).as_mut().map(|s| &mut s.zip),
            )
        }
    }

    /// # Safety
    /// Only for X guards (U3); the `&mut self` borrow makes it unique.
    unsafe fn bytes_mut(&mut self) -> &mut [u8] {
        debug_assert!(self.mode.is_x());
        // SAFETY: X is held (caller), so no other guard of this frame
        // exists, and `&mut self` excludes other borrows of this guard.
        unsafe {
            std::slice::from_raw_parts_mut(self.frame.as_ptr(), UNIV_PAGE_SIZE)
        }
    }
}

impl Drop for RawGuard<'_> {
    fn drop(&mut self) {
        let core = self.pool.core();
        core.debug_note_release();
        // Only the guard of a read hook can have the flag, and it owns the pool.
        if self.mode.is_x() && matches!(self.pool, PoolRef::Owned(_)) {
            let meta = core.meta(self.desc);
            if meta.has_flag(F_READ_IN) {
                // The hook hasn't come to `PageWriteGuard::complete`: it has
                // panicked, or its runtime has ended.
                meta.set_flag(F_UNFINISHED);
                meta.clear_flag(F_READ_IN);
            }
        }
        // SAFETY: U7: the word belongs to the pool kept alive by
        // `self.pool`, and words are never freed while the pool lives.
        core.release_word(unsafe { self.word.as_ref() }, self.mode);
    }
}

/// An S-latched page. `AsRef<[u8]>` only.
pub struct PageReadGuard<'p> {
    raw: RawGuard<'p>,
}

/// An X-latched page. `AsRef<[u8]>` and `AsMut<[u8]>`.
pub struct PageWriteGuard<'p> {
    raw: RawGuard<'p>,
    dirty: bool,
}

/// Either guard, as returned by `get`.
pub enum PageGuard<'p> {
    /// Shared.
    Read(PageReadGuard<'p>),
    /// Exclusive.
    Write(PageWriteGuard<'p>),
}

impl<'p> PageReadGuard<'p> {
    pub(crate) fn from_raw(raw: RawGuard<'p>) -> Self {
        debug_assert!(!raw.mode.is_x());
        Self { raw }
    }

    /// The core this guard belongs to (pool-internal checks).
    pub(crate) fn core(&self) -> &PoolCore {
        self.raw.core()
    }

    /// The page id.
    pub fn page_id(&self) -> PageId {
        self.raw.id
    }

    /// The descriptor slot (frame index in `HashPool`).
    pub fn desc(&self) -> DescId {
        self.raw.desc
    }

    /// The page's metadata.
    pub fn meta(&self) -> &FrameMeta {
        self.raw.core().meta(self.raw.desc)
    }

    /// The compressed image (`buf_block_get_page_zip`), for a page of a
    /// compressed tablespace; `None` otherwise.
    pub fn zip(&self) -> Option<&PageZipDes> {
        self.raw.zip()
    }

    /// The compressed page size of the page's space (0 if uncompressed).
    pub fn zip_size(&self) -> usize {
        self.zip().map_or(0, |z| z.data.len())
    }
}

impl<'p> PageWriteGuard<'p> {
    pub(crate) fn from_raw(raw: RawGuard<'p>) -> Self {
        debug_assert!(raw.mode.is_x());
        Self { raw, dirty: false }
    }

    /// The page id.
    pub fn page_id(&self) -> PageId {
        self.raw.id
    }

    /// The descriptor slot (frame index in `HashPool`).
    pub fn desc(&self) -> DescId {
        self.raw.desc
    }

    /// The page's metadata.
    pub fn meta(&self) -> &FrameMeta {
        self.raw.core().meta(self.raw.desc)
    }

    /// The compressed image (`buf_block_get_page_zip`), for a page of a
    /// compressed tablespace; `None` otherwise.
    pub fn zip(&self) -> Option<&PageZipDes> {
        self.raw.zip()
    }

    /// The compressed page size of the page's space (0 if uncompressed).
    pub fn zip_size(&self) -> usize {
        self.zip().map_or(0, |z| z.data.len())
    }

    /// Mutable access to the frame and the compressed image together (the
    /// page layer keeps both in step). Marks the guard dirty, like
    /// `as_mut`.
    pub fn page_and_zip_mut(
        &mut self,
    ) -> (&mut [u8], Option<&mut PageZipDes>) {
        self.dirty = true;
        // SAFETY: X is held (U3).
        unsafe { self.raw.bytes_and_zip_mut() }
    }

    /// [`PageWriteGuard::page_and_zip_mut`] without marking the guard
    /// dirty (the mtr tracks modifications itself, see `Mtr::page_mut`).
    pub(crate) fn page_and_zip_internal(
        &mut self,
    ) -> (&mut [u8], Option<&mut PageZipDes>) {
        // SAFETY: X is held (U3).
        unsafe { self.raw.bytes_and_zip_mut() }
    }

    /// True if the frame was written through `as_mut` since the last
    /// `note_modification`.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Pool-internal write access that does not set `dirty` (page
    /// initialization in `create`, `FIL_PAGE_LSN` in `note_modification`).
    pub(crate) fn bytes_mut_internal(&mut self) -> &mut [u8] {
        // SAFETY: a PageWriteGuard always holds X (from_raw asserts it).
        unsafe { self.raw.bytes_mut() }
    }

    /// The guard without its borrow of the pool, if it owns the pool
    /// (`get_owned`, [`ReadHook`](super::core::ReadHook)).
    pub(crate) fn into_owned(self) -> Option<PageWriteGuard<'static>> {
        if !matches!(self.raw.pool, PoolRef::Owned(_)) {
            return None;
        }
        // SAFETY: only the lifetime changes. `'p` bounds the borrow in
        // `PoolRef::Borrowed`, and this is `PoolRef::Owned`, whose `Arc`
        // keeps the word and the frame alive (U7).
        Some(unsafe {
            std::mem::transmute::<PageWriteGuard<'p>, PageWriteGuard<'static>>(
                self,
            )
        })
    }

    /// Releases a page whose read hook has done all of its work. If the guard
    /// is only dropped before that, nobody gets the page.
    pub(crate) fn complete(self) {
        self.raw.core().meta(self.raw.desc).clear_flag(F_READ_IN);
    }

    /// Ends the guard, but not the latch: the caller holds it now.
    pub(crate) fn into_latch(self) {
        let this = ManuallyDrop::new(self);
        let raw = &this.raw;
        raw.core().debug_note_release();
        // SAFETY: `this` is never dropped, so this is the only drop of these
        // fields. The others have nothing to drop.
        drop(unsafe {
            (std::ptr::read(&raw.held), std::ptr::read(&raw.pool))
        });
    }

    /// Called by `note_modification`: the modification now has an LSN.
    pub(crate) fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// The core this guard belongs to (pool-internal checks).
    pub(crate) fn core(&self) -> &PoolCore {
        self.raw.core()
    }
}

impl<'p> PageGuard<'p> {
    /// The page id.
    pub fn page_id(&self) -> PageId {
        match self {
            PageGuard::Read(g) => g.page_id(),
            PageGuard::Write(g) => g.page_id(),
        }
    }

    /// The compressed image, for a page of a compressed tablespace.
    pub fn zip(&self) -> Option<&PageZipDes> {
        match self {
            PageGuard::Read(g) => g.zip(),
            PageGuard::Write(g) => g.zip(),
        }
    }

    /// The latch mode held.
    pub fn mode(&self) -> LatchMode {
        match self {
            PageGuard::Read(_) => LatchMode::Shared,
            PageGuard::Write(_) => LatchMode::Exclusive,
        }
    }

    /// The S guard; panics on an X guard.
    pub fn into_read(self) -> PageReadGuard<'p> {
        match self {
            PageGuard::Read(g) => g,
            PageGuard::Write(_) => panic!("expected an S guard"),
        }
    }

    /// The X guard; panics on an S guard.
    pub fn into_write(self) -> PageWriteGuard<'p> {
        match self {
            PageGuard::Write(g) => g,
            PageGuard::Read(_) => panic!("expected an X guard"),
        }
    }
}

impl AsRef<[u8]> for PageReadGuard<'_> {
    fn as_ref(&self) -> &[u8] {
        self.raw.bytes()
    }
}

impl AsRef<[u8]> for PageWriteGuard<'_> {
    fn as_ref(&self) -> &[u8] {
        self.raw.bytes()
    }
}

impl AsMut<[u8]> for PageWriteGuard<'_> {
    /// Mutable frame access; marks the guard dirty.
    fn as_mut(&mut self) -> &mut [u8] {
        self.dirty = true;
        // SAFETY: X is held (U3).
        unsafe { self.raw.bytes_mut() }
    }
}

impl AsRef<[u8]> for PageGuard<'_> {
    fn as_ref(&self) -> &[u8] {
        match self {
            PageGuard::Read(g) => g.as_ref(),
            PageGuard::Write(g) => g.as_ref(),
        }
    }
}

impl Drop for PageWriteGuard<'_> {
    fn drop(&mut self) {
        // A page written under X must get an LSN (note_modification)
        // before it is unlatched, or the change is never flushed (2.3).
        if self.dirty && !std::thread::panicking() {
            debug_assert!(
                false,
                "page {} written under X and released without \
                 note_modification",
                self.raw.id
            );
            tracing::error!(
                page = %self.raw.id,
                "page written under X and released without note_modification"
            );
        }
    }
}

impl fmt::Debug for PageReadGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageReadGuard")
            .field("page", &self.raw.id)
            .field("desc", &self.raw.desc)
            .finish()
    }
}

impl fmt::Debug for PageWriteGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageWriteGuard")
            .field("page", &self.raw.id)
            .field("desc", &self.raw.desc)
            .field("dirty", &self.dirty)
            .finish()
    }
}

impl fmt::Debug for PageGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PageGuard::Read(g) => g.fmt(f),
            PageGuard::Write(g) => g.fmt(f),
        }
    }
}
