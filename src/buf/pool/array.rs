//! `ArrayPool`: array translation (after Calico, arXiv 2604.00423).
//!
//! ```text
//! frames, words, meta:  as in HashPool                        (PoolCore)
//! space s:              entries [AtomicU32], one per page of the file, in
//!                       the doubling segments of vm_space     (Entries)
//! entry:                0 = not in the pool, else descriptor + 1
//! evictor:              MidpointLru { Mutex<Lru> } or Clock
//! free:                 Mutex<Vec<DescId>>                    (PoolBase)
//! ```
//!
//! The page number is an index, so a lookup is a few loads: no search, no
//! lock. Unlike in `VmPool` frames never move and eviction clears an entry,
//! without a system call. The version and the latch of a page are in its
//! `PageWord`, so an entry has only the frame.
//!
//! **Who may trust an entry.** It is read without a latch, so the frame may
//! hold another page by the time it is latched. A task that only *tries*
//! the latch checks the page afterwards. A task that *waits* must not wait
//! for the wrong page (its holder may be waiting for us), so it pins the
//! frame first ([`PoolBackend::lookup_to_wait`]):
//!
//! ```text
//! waiter:   fix + 1;              fence; entry unchanged? else retry
//! evictor:  entry |= LEAVING;     fence; fix == 0?        else undo
//! ```
//!
//! One of the two sees the other. While `LEAVING` is set nobody can publish
//! the page again, so it is never in two frames.
//!
//! **Memory.** 4 bytes per page of the file, 0.025 % of its size, and only
//! where a page has been used: the memory of a large segment comes from the
//! OS on first use. It is not given back while the space exists; that of a
//! dropped space is reused, never freed, because lookups take no lock.
//!
//! Lock order: as in `HashPool`, without the page hash (L3). The mutex of
//! the segments is taken only to add or drop segments, holding nothing
//! else.

use std::{
    alloc::Layout,
    ptr::NonNull,
    sync::{
        OnceLock,
        atomic::{AtomicPtr, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use tracing::warn;

use super::{
    api::{BufPoolConfig, LatchMode},
    backend::{Fix, Found, Place, Pool, PoolBackend, PoolBase, PoolDeps},
    buddy::BuddyBlock,
    core::PoolCore,
    evict::{Clock, Evictor, MidpointLru},
    meta::{DescId, F_BEING_WRITTEN, F_READ_IN, encode_page_id},
    sync::{AtomicU32, fence},
    vm_space::{MAX_SEGS, seg_of, seg_pages, segs_for},
    word::{LockState, TryLock},
};
use crate::innodb::innodb0types::{DbErr, PageId, SpaceId};

/// The entry of a page that isn't in the pool.
const ABSENT: u32 = 0;
/// Set in an entry while the page is being evicted.
const LEAVING: u32 = 1 << 31;

/// The descriptor in an entry.
fn desc_of(entry: u32) -> Option<DescId> {
    (entry & !LEAVING).checked_sub(1)
}

/// Marks the page in frame `b` as leaving in its entry, unless `is_pinned`
/// says that a task has pinned the frame (see the module docs).
pub(super) fn leave(
    entry: &AtomicU32,
    b: DescId,
    is_pinned: impl FnOnce() -> bool,
) -> bool {
    entry.store((b + 1) | LEAVING, Ordering::Relaxed);
    fence(Ordering::SeqCst);
    if !is_pinned() {
        return true;
    }
    entry.store(b + 1, Ordering::Release);
    false
}

/// Pins the frame in `entry` with `pin`. `Some(None)`: there is none.
/// `None`: try again, the page is leaving or has left.
pub(super) fn try_pin<P>(
    entry: &AtomicU32,
    pin: impl FnOnce(DescId) -> P,
) -> Option<Option<(DescId, P)>> {
    let e = entry.load(Ordering::Acquire);
    let Some(b) = desc_of(e) else { return Some(None) };
    if e & LEAVING != 0 {
        return None;
    }
    let pin = pin(b);
    fence(Ordering::SeqCst);
    (entry.load(Ordering::Acquire) == e).then_some(Some((b, pin)))
}

/// The memory of a segment: zeroed `AtomicU32`s.
#[derive(Debug)]
struct Segment {
    ptr: NonNull<AtomicU32>,
    layout: Layout,
}

// SAFETY: an owned allocation of atomics.
unsafe impl Send for Segment {}

impl Segment {
    fn new(s: usize) -> Result<Self, DbErr> {
        let layout = Layout::array::<AtomicU32>(seg_pages(s) as usize)
            .map_err(|_| DbErr::OutOfMemory)?;
        // SAFETY: the size isn't zero; zeroes are valid `AtomicU32`s.
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        let ptr = NonNull::new(p.cast()).ok_or(DbErr::OutOfMemory)?;
        Ok(Self { ptr, layout })
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout. `Entries` drops it
        // last, with `&mut self`.
        unsafe { std::alloc::dealloc(self.ptr.as_ptr().cast(), self.layout) }
    }
}

/// The segments of a space; null where there is none.
type Region = [AtomicPtr<AtomicU32>; MAX_SEGS];
type Leaf = Box<[OnceLock<Box<Region>>]>;

const LEAF_LEN: usize = 1 << 16;

#[derive(Debug, Default)]
struct Segments {
    /// Every segment ever allocated.
    owned: Vec<Segment>,
    /// Segments of dropped spaces, by size. All their entries are `ABSENT`.
    spare: [Vec<NonNull<AtomicU32>>; MAX_SEGS],
}

// SAFETY: the pointers in `spare` point into `owned`.
unsafe impl Send for Segments {}

/// An entry for each page of each space.
#[derive(Debug)]
struct Entries {
    dir: Box<[OnceLock<Leaf>]>,
    segments: Mutex<Segments>,
}

impl Entries {
    fn new() -> Self {
        Self {
            dir: (0..=u32::MAX as usize / LEAF_LEN)
                .map(|_| OnceLock::new())
                .collect(),
            segments: Mutex::default(),
        }
    }

    #[inline]
    fn region(&self, space: SpaceId) -> Option<&Region> {
        let leaf = self.dir[space as usize / LEAF_LEN].get()?;
        leaf[space as usize % LEAF_LEN].get().map(|r| &**r)
    }

    /// The entry of `id`, if its segment exists.
    #[inline]
    fn get(&self, id: PageId) -> Option<&AtomicU32> {
        let (s, off) = seg_of(id.page_no);
        let p = self.region(id.space_id)?[s].load(Ordering::Acquire);
        // SAFETY: a published segment has `seg_pages(s) > off` entries and
        // is freed only with `self`.
        (!p.is_null()).then(|| unsafe { &*p.add(off as usize) })
    }

    /// Makes sure that the first `pages` pages of `space` have entries.
    fn ensure(&self, space: SpaceId, pages: u64) -> Result<(), DbErr> {
        let leaf = self.dir[space as usize / LEAF_LEN]
            .get_or_init(|| (0..LEAF_LEN).map(|_| OnceLock::new()).collect());
        let region =
            leaf[space as usize % LEAF_LEN].get_or_init(Default::default);
        let need = &region[..segs_for(pages)];
        if need.iter().all(|p| !p.load(Ordering::Acquire).is_null()) {
            return Ok(());
        }
        let mut segments = self.segments.lock();
        for (s, p) in need.iter().enumerate() {
            if !p.load(Ordering::Relaxed).is_null() {
                continue;
            }
            let seg = match segments.spare[s].pop() {
                Some(seg) => seg,
                None => {
                    let seg = Segment::new(s)?;
                    let ptr = seg.ptr;
                    segments.owned.push(seg);
                    ptr
                }
            };
            p.store(seg.as_ptr(), Ordering::Release);
        }
        Ok(())
    }

    /// Takes the segments of `space`, none of whose pages is in the pool,
    /// for other spaces. A lookup that still uses one finds nothing, or a
    /// page that isn't the one it wants.
    fn recycle(&self, space: SpaceId) {
        let Some(region) = self.region(space) else { return };
        let mut segments = self.segments.lock();
        for (s, p) in region.iter().enumerate() {
            let p = p.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if let Some(p) = NonNull::new(p) {
                segments.spare[s].push(p);
            }
        }
    }
}

/// An array of frame numbers for each space over fixed frames, with the
/// policy `E`.
#[derive(Debug)]
pub struct ArrayBackend<E> {
    base: PoolBase,
    entries: Entries,
    evictor: E,
}

/// The buffer pool with array translation.
pub type ArrayPool = Pool<ArrayBackend<MidpointLru>>;

/// The buffer pool with array translation and the clock.
pub type ArrayClockPool = Pool<ArrayBackend<Clock>>;

impl<E: Evictor> Pool<ArrayBackend<E>> {
    /// A pool of `cfg.n_frames` frames over `deps`.
    pub fn new(cfg: BufPoolConfig, deps: PoolDeps) -> Result<Self, DbErr> {
        if cfg.n_frames < 2 || cfg.n_frames > u32::MAX as usize / 2 {
            return Err(DbErr::OutOfMemory);
        }
        let flusher = deps.background_flusher;
        let core = PoolCore::new(cfg.n_frames, cfg.lot_buckets);
        let base = PoolBase::new(core, cfg, deps);
        let backend = ArrayBackend {
            evictor: E::new(&base),
            base,
            entries: Entries::new(),
        };
        Ok(Self::start(backend, flusher))
    }

    /// Bytes of address space of all entries. Memory is used only for
    /// those that have been touched.
    pub fn entry_bytes(&self) -> usize {
        let segments = self.inner.entries.segments.lock();
        segments.owned.iter().map(|s| s.layout.size()).sum()
    }
}

impl<E: Evictor> ArrayBackend<E> {
    fn place(&self, b: DescId) -> Place<'_> {
        let core = &self.base.core;
        Place { b, word: core.word(b), frame: core.frame_ptr(b) }
    }

    /// The entry of the page in `b` (X held).
    fn entry_of(&self, b: DescId) -> &AtomicU32 {
        let id = self.base.core.meta(b).page_id();
        let id = id.expect("a published frame holds a page");
        self.entries.get(id).expect("a page in the pool has an entry")
    }

    /// Try to evict clean frame `b`. Never waits.
    fn try_evict(&self, b: DescId) -> bool {
        let core = &self.base.core;
        let m = core.meta(b);
        if core.word(b).try_lock_x() != TryLock::Acquired {
            return false;
        }
        let evictable = m.page_id().is_some()
            && m.oldest() == 0
            && !m.has_flag(F_BEING_WRITTEN | F_READ_IN)
            // Acquire: what a task did before it let go of its pin is done.
            && leave(self.entry_of(b), b, || {
                m.fix.load(Ordering::Acquire) != 0
            });
        if evictable {
            self.discard(b);
        } else {
            core.release(b, LatchMode::Exclusive);
        }
        evictable
    }

    /// Frees `b` (X held), whose page no entry leads to.
    fn free(&self, b: DescId) {
        let core = &self.base.core;
        core.meta(b).reset();
        // SAFETY: U3: X is held until evict_word below.
        let block = unsafe { core.zip_take_block(b) };
        core.evict_word(b);
        self.base.free_zip_block(block);
        self.base.push_free(b);
    }
}

impl<E: Evictor> PoolBackend for ArrayBackend<E> {
    type Evictor = E;

    const FREE_WAIT: Duration = Duration::from_millis(50);

    fn base(&self) -> &PoolBase {
        &self.base
    }

    fn evictor(&self) -> &E {
        &self.evictor
    }

    #[inline]
    fn find(&self, id: PageId) -> Option<DescId> {
        desc_of(self.entries.get(id)?.load(Ordering::Acquire))
    }

    #[inline]
    fn lookup(&self, id: PageId) -> Option<Found<'_>> {
        let b = self.find(id)?;
        Some(Found { page: self.place(b), pin: None })
    }

    fn lookup_to_wait(&self, id: PageId) -> Option<Found<'_>> {
        let entry = self.entries.get(id)?;
        loop {
            let pin = |b| Fix::new(&self.base.core, b);
            if let Some(found) = try_pin(entry, pin) {
                let (b, pin) = found?;
                return Some(Found { page: self.place(b), pin: Some(pin) });
            }
            // The evictor is a few instructions away from its decision.
            std::hint::spin_loop();
        }
    }

    /// Room for the entry of `id`.
    fn prepare(&self, id: PageId) -> Result<(), DbErr> {
        if self.entries.get(id).is_some() {
            return Ok(());
        }
        self.entries.ensure(id.space_id, u64::from(id.page_no) + 1)
    }

    fn publish(
        &self,
        id: PageId,
        b: DescId,
        zip: (usize, Option<BuddyBlock>),
        read_in: bool,
    ) -> Option<Found<'_>> {
        let core = &self.base.core;
        let m = core.meta(b);
        m.page_id.store(encode_page_id(id), Ordering::Release);
        if read_in {
            m.set_flag(F_READ_IN);
        }
        assert!(core.word(b).claim(), "free frame {b} is not EVICTED");
        self.base.install_zip(b, zip);
        // Either this finds that the space is being deleted, or
        // `space_dropped` finds the page and keeps the entries.
        fence(Ordering::SeqCst);
        let fil = &self.base.flush.fil;
        let entry = match fil.check_not_deleting(id.space_id) {
            Ok(()) => self.entries.get(id),
            Err(_) => None,
        };
        let published = entry.is_some_and(|entry| {
            let (new, ok) = (b + 1, Ordering::AcqRel);
            entry.compare_exchange(ABSENT, new, ok, Ordering::Relaxed).is_ok()
        });
        if !published {
            self.free(b);
            return None;
        }
        // Nobody can evict the page yet: X is held.
        let pin = Some(Fix::new(core, b));
        self.evictor.insert(&self.base, b, read_in);
        if !read_in {
            core.set_accessed(b);
        }
        Some(Found { page: self.place(b), pin })
    }

    fn discard(&self, b: DescId) {
        self.evictor.remove(&self.base, b);
        self.entry_of(b).store(ABSENT, Ordering::Release);
        self.free(b);
    }

    fn evict(&self, victims: impl Iterator<Item = DescId>) -> usize {
        victims.filter(|&b| self.try_evict(b)).count()
    }

    fn space_sized(&self, space: SpaceId, pages: u32) -> Result<(), DbErr> {
        self.entries.ensure(space, u64::from(pages))
    }

    fn space_dropped(&self, space: SpaceId) {
        // See `publish`.
        fence(Ordering::SeqCst);
        if self.base.pages_of(space).is_empty() {
            self.entries.recycle(space);
        } else {
            warn!(
                space,
                "drop_space: pages of the space were loaded again; entries kept"
            );
        }
    }

    fn check_quiescent(&self) {
        let core = &self.base.core;
        for b in 0..core.len() as DescId {
            let w = core.word(b).load();
            assert!(!w.waiters() && !w.x_waiting(), "frame {b}: {w:?}");
            let m = core.meta(b);
            assert_eq!(m.fix.load(Ordering::Acquire), 0, "frame {b} pinned");
            let Some(id) = m.page_id() else {
                assert!(w.is_evicted(), "free frame {b}: {w:?}");
                continue;
            };
            assert!(
                matches!(w.state(), LockState::Unlocked | LockState::Marked),
                "frame {b} ({id}) latched or evicted: {w:?}"
            );
            let e = self.entry_of(b).load(Ordering::Acquire);
            assert_eq!(e, b + 1, "entry of {id}");
        }
        // And no entry leads anywhere else.
        let entries = &self.entries.segments.lock().owned;
        let used: usize = entries
            .iter()
            .map(|s| {
                let n = s.layout.size() / size_of::<AtomicU32>();
                // SAFETY: `n` entries, only ever accessed atomically.
                let all =
                    unsafe { std::slice::from_raw_parts(s.ptr.as_ptr(), n) };
                let used =
                    |e: &&AtomicU32| e.load(Ordering::Acquire) != ABSENT;
                all.iter().filter(used).count()
            })
            .sum();
        let resident = (0..core.len() as DescId)
            .filter(|&b| core.meta(b).page_id().is_some())
            .count();
        assert_eq!(used, resident, "entries in use");
    }
}
