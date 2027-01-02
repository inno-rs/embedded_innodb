//! What every buffer pool has in common, and the interface to what it
//! does not.
//!
//! [`Pool<B>`] is a complete [`BufferPool`]: it reads pages in, creates
//! them, waits for free frames, tracks and writes dirty pages, reads
//! ahead, drops tablespaces, runs the background flusher and shuts down.
//! It asks its [`PoolBackend`] `B` only for the decisions in which pools
//! differ: how a page is found and where frames live. Which page leaves
//! the pool next is up to the backend's [`Evictor`].
//! [`HashPool`](super::HashPool), [`VmPool`](super::VmPool) and
//! [`ArrayPool`](super::ArrayPool) are `Pool`s over three backends.
//!
//! To add a pool here, implement [`PoolBackend`] and run
//! `conformance_suite!` on it. A pool with an architecture of its own
//! implements [`BufferPool`] directly. Either is plugged into the engine
//! with [`PoolImpl::Custom`](super::PoolImpl::Custom).

use std::{
    future::{Future, poll_fn},
    ops::RangeInclusive,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    ptr::NonNull,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use tracing::{error, warn};

#[cfg(not(test))]
use std::time::Instant;
// The clock that a simulation can pause (src/tests/test0sim.rs).
#[cfg(test)]
use tokio::time::Instant;

#[cfg(all(test, innodb_shuttle))]
use super::shuttle_tests;
#[cfg(all(test, innodb_shuttle))]
use super::word::WordState;
use super::{
    api::{
        BufPoolConfig, BufPoolStats, BufferPool, FlushReport, GetMode,
        LatchMode, ReadAhead, ReadsStarted, ResizeError, ShutdownFlush,
    },
    buddy::BuddyBlock,
    core::{Counters, Latched, PoolCore, ReadHook},
    dblwr::DoubleWrite,
    evict::{Evictor, LOOK_LATCHED, Victims},
    flush::{FlushCtx, FlushList},
    guard::{
        CoreOwner, PageGuard, PageReadGuard, PageWriteGuard, PoolRef, RawGuard,
    },
    lru::old_ratio_for_pct,
    meta::{
        DescId, F_BEING_WRITTEN, F_DAMAGED, F_OWN, F_READ_AHEAD, F_READ_IN,
        F_UNFINISHED,
    },
    rea::BUF_READ_AHEAD_PEND_LIMIT,
    resize::{Descriptors, MIN_PAGES},
    runtime::{PoolRuntime, TokioRuntime},
    scan::{Budgets, ScanPages},
    sync::{LockLevel, OrderToken, holds_no_pool_lock},
    wal::{LsnSource, NoRedo, WalFlush},
    word::{PageWord, TryLock},
};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{
    buf::{buf0checksum::buf_page_check, buf0zip::buf_zip_read_complete},
    fil::{
        fil0fil::{Fil, FilSpace},
        fil0types::{FilHeader, FilPageType},
    },
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId, UNIV_PAGE_SIZE},
    log::log0room::LogRoom,
    mtr::mtr0stop::Stop,
    os::os0io::RawBuf,
    page::{
        page0page::{page_is_leaf, page_salvage_leaf, page_simple_validate},
        page0types::{PageWrite, Unlogged, set},
    },
    ut::{
        ut0latch::Operation,
        ut0probe::probe,
        ut0sync::{
            AsyncMutex, AtomicBool, AtomicUsize, Mutex, MutexGuard, Notify,
            oneshot, select, yield_now,
        },
    },
};

/// External dependencies of a pool.
#[derive(Clone)]
pub struct PoolDeps {
    /// Data files.
    pub fil: Arc<Fil>,
    /// The log hook (interim: [`NoRedo`]).
    pub wal: Arc<dyn WalFlush>,
    /// Doublewrite area locations, if doublewrite is on.
    pub doublewrite: Option<[u32; 2]>,
    /// Runtime shim.
    pub runtime: Arc<dyn PoolRuntime>,
    /// Start the background flusher task.
    pub background_flusher: bool,
}

impl std::fmt::Debug for PoolDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolDeps")
            .field("wal", &self.wal)
            .field("doublewrite", &self.doublewrite)
            .field("runtime", &self.runtime)
            .field("background_flusher", &self.background_flusher)
            .finish_non_exhaustive()
    }
}

impl PoolDeps {
    /// Defaults: interim LSN source + [`NoRedo`], doublewrite off, the
    /// current Tokio runtime, background flusher on.
    pub fn new(fil: Arc<Fil>) -> Self {
        Self {
            fil,
            wal: Arc::new(NoRedo::new(Arc::new(LsnSource::default()))),
            doublewrite: None,
            runtime: TokioRuntime::current(),
            background_flusher: true,
        }
    }
}

/// Where a page is in the pool.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    pub(crate) b: DescId,
    pub(crate) word: &'a PageWord,
    pub(crate) frame: NonNull<u8>,
}

// SAFETY: U1-U5: the frame address points into memory that outlives `'a`;
// it is dereferenced only by the latch holder (whichever thread runs its
// task).
unsafe impl Send for Place<'_> {}

/// A pin on a descriptor (its fix count) while waiting for its latch;
/// released on drop.
#[derive(Debug)]
pub struct Fix<'a> {
    core: &'a PoolCore,
    b: DescId,
}

impl<'a> Fix<'a> {
    /// Pins `b`. The caller makes sure that it can't be evicted at this
    /// moment.
    pub(crate) fn new(core: &'a PoolCore, b: DescId) -> Self {
        core.meta(b).fix.fetch_add(1, Ordering::AcqRel);
        Self { core, b }
    }
}

impl Drop for Fix<'_> {
    fn drop(&mut self) {
        self.core.meta(self.b).fix.fetch_sub(1, Ordering::AcqRel);
        // The latch can be free already, if the wait for it was cancelled.
        self.core.notify_free_waiters();
    }
}

/// A page that [`BufferPool::keep`] has read. It isn't latched, but it stays in
/// the pool until this is dropped, unless its tablespace is dropped.
#[derive(Debug)]
pub struct KeptPage<'p> {
    pin: Option<Fix<'p>>,
}

impl KeptPage<'_> {
    /// For a pool that can't pin pages: the page can leave it at any time.
    pub fn not_pinned() -> Self {
        Self { pin: None }
    }

    /// Whether both keep the same page.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        let desc = |page: &Self| page.pin.as_ref().map(|pin| pin.b);
        desc(self).is_some_and(|b| desc(other) == Some(b))
    }
}

/// Free frames that only their owner can use, from [`BufferPool::reserve`].
/// Those that are left at the end are free for all again.
#[derive(Debug, Default)]
pub struct FreeFrames<'p> {
    pool: Option<&'p PoolBase>,
    frames: Vec<DescId>,
}

impl FreeFrames<'_> {
    /// How many are left.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    fn give_back(&mut self) {
        if let Some(pool) = self.pool {
            self.frames.drain(..).for_each(|b| pool.push_free(b));
        }
    }
}

impl Drop for FreeFrames<'_> {
    fn drop(&mut self) {
        self.give_back();
    }
}

/// A page that is going to be created, from [`BufferPool::try_new`]. It is
/// latched exclusively and still as it was. Unless [`Self::create`] is called,
/// nothing has happened: if the page came into the pool only for this, it
/// leaves it again.
pub struct NewPage<'p> {
    /// `None` only at the end.
    latched: Option<PageWriteGuard<'p>>,
    pool: &'p dyn NewPages,
    /// It wasn't in the pool before.
    is_fresh: bool,
}

/// What a [`NewPage`] needs of its pool. The caller has latched the page in `b`
/// exclusively.
trait NewPages: Send + Sync {
    /// See [`PoolBackend::discard`].
    fn discard_new(&self, b: DescId);

    /// Gives the page the contents of a new one.
    fn wipe(&self, b: DescId, is_fresh: bool);
}

impl<B: PoolBackend> NewPages for B {
    fn discard_new(&self, b: DescId) {
        self.discard(b);
    }

    fn wipe(&self, b: DescId, is_fresh: bool) {
        let core = &self.base().core;
        if is_fresh {
            Counters::inc(&core.counters.mine().created);
        } else {
            // SAFETY: U3: X held on the page.
            let (zip_size, block) = unsafe {
                let zip_size = core.zip(b).map_or(0, |z| z.data.len());
                (zip_size, core.zip_take_block(b))
            };
            self.base().install_zip(b, (zip_size, block));
            core.meta(b).clear_flag(F_UNFINISHED);
            core.end_read_ahead(b);
        }
        core.meta(b).clear_flag(F_DAMAGED);
        // SAFETY: U3: X is held on the page, and nobody uses its bytes now.
        super::init_created_frame(unsafe { core.frame_mut(b) });
    }
}

impl<'p> NewPage<'p> {
    /// Whether it wasn't in the pool, and leaves it again if it isn't created.
    pub fn is_fresh(&self) -> bool {
        self.is_fresh
    }

    /// The page id.
    pub fn page_id(&self) -> PageId {
        self.latched.as_ref().expect("until the end").page_id()
    }

    /// `buf_page_create`: the page is new from now on.
    pub fn create(mut self) -> PageWriteGuard<'p> {
        let g = self.latched.take().expect("until the end");
        self.pool.wipe(g.desc(), self.is_fresh);
        g
    }
}

impl Drop for NewPage<'_> {
    fn drop(&mut self) {
        if let Some(g) = self.latched.take()
            && self.is_fresh
        {
            let b = g.desc();
            g.into_latch();
            self.pool.discard_new(b);
        }
    }
}

/// A page that [`PoolBackend::lookup`] has found, or that
/// [`PoolBackend::publish`] has just made reachable.
#[derive(Debug)]
pub struct Found<'a> {
    /// The page.
    pub(crate) page: Place<'a>,
    /// Keeps the page from being evicted until the task that asked for it
    /// has latched it, if the backend needs that.
    pub(crate) pin: Option<Fix<'a>>,
}

/// The state that every pool built on [`Pool`] has.
#[derive(Debug)]
pub struct PoolBase {
    pub(crate) core: PoolCore,
    pub(crate) flush: FlushCtx,
    pub(crate) cfg: BufPoolConfig,
    pub(crate) rt: Arc<dyn PoolRuntime>,
    /// `buf_pool->freed_page_clock`: number of evictions so far.
    pub(crate) freed_clock: AtomicU64,
    /// With `scan_pages`: the budgets of the scans.
    pub(super) budgets: Option<Budgets>,
    /// The current size in pages; written under the lock of `descs`.
    pub(super) size: AtomicUsize,
    descs: Mutex<Descriptors>,
    /// Whoever reserves frames has this until it has them all. It is fair.
    reserving: AsyncMutex<()>,
    /// Tasks that read a page or write a batch.
    in_flight: AtomicUsize,
    in_flight_done: Notify,
    pub(super) shutdown: AtomicBool,
    flusher_wake: Notify,
    /// The background flusher is inside a round (it may hold try-latches);
    /// `shutdown` waits for it (Dekker pairing with `shutdown`, SeqCst).
    flusher_busy: AtomicBool,
    flusher_idle: Notify,
    /// The log's margin has a batch in the background ([`Preflushing`]).
    preflushing: AtomicBool,
    preflushed: Notify,
    /// Who writes a batch that the log waits for has this. It is fair, and
    /// holds the result of the last batch.
    preflush_turn: AsyncMutex<Result<(), DbErr>>,
    /// How many batches have ended in `preflush_turn`.
    preflushes: AtomicUsize,
    /// Changed pages that evictions have passed are being written
    /// ([`WritingPassed`]).
    writing_passed: AtomicBool,
}

impl PoolBase {
    /// The common state of a pool over `core`.
    pub(crate) fn new(
        core: PoolCore,
        cfg: BufPoolConfig,
        deps: PoolDeps,
    ) -> Self {
        let t = &core.tuning;
        t.lru_old_ratio.store(
            old_ratio_for_pct(cfg.lru_old_blocks_pct).0,
            Ordering::Relaxed,
        );
        t.lru_old_threshold_ms
            .store(cfg.lru_old_threshold_ms, Ordering::Relaxed);
        t.max_dirty_pct.store(cfg.max_dirty_pct, Ordering::Relaxed);
        Self {
            size: AtomicUsize::new(cfg.n_frames),
            descs: Mutex::new(Descriptors::new(cfg.n_frames, core.len())),
            reserving: AsyncMutex::new(()),
            budgets: Budgets::new(cfg.scan_pages, core.len()),
            core,
            flush: FlushCtx {
                list: FlushList::default(),
                fil: deps.fil,
                wal: deps.wal,
                dblwr: deps.doublewrite.map(|[a, b]| DoubleWrite::new(a, b)),
                use_checksums: cfg.use_checksums,
            },
            cfg,
            rt: deps.runtime,
            freed_clock: AtomicU64::new(0),
            in_flight: AtomicUsize::new(0),
            in_flight_done: Notify::new(),
            shutdown: AtomicBool::new(false),
            flusher_wake: Notify::new(),
            flusher_busy: AtomicBool::new(false),
            flusher_idle: Notify::new(),
            preflushing: AtomicBool::new(false),
            preflushed: Notify::new(),
            preflush_turn: AsyncMutex::new(Ok(())),
            preflushes: AtomicUsize::new(0),
            writing_passed: AtomicBool::new(false),
        }
    }

    pub(super) fn descs(&self) -> (OrderToken, MutexGuard<'_, Descriptors>) {
        let t = OrderToken::new(LockLevel::Lists);
        (t, self.descs.lock())
    }

    /// The largest window of the read-ahead of a scan.
    pub(super) fn scan_window(&self) -> usize {
        match self.cfg.read_ahead {
            ReadAhead::Tree => (self.size() / 16).min(256),
            _ => 0,
        }
    }

    /// `n` pages were evicted.
    pub(super) fn count_evictions(&self, n: usize) {
        Counters::add(&self.core.counters.mine().evicted, n as u64);
        self.freed_clock.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Number of free descriptors.
    pub(crate) fn free_len(&self) -> usize {
        self.descs().1.n_free()
    }

    /// Takes a free descriptor, if there is one.
    pub(super) fn pop_free(&self) -> Option<DescId> {
        self.descs().1.pop()
    }

    /// Returns `b` to the free descriptors and wakes a task that waits for
    /// one.
    pub(crate) fn push_free(&self, b: DescId) {
        self.descs().1.push(&self.core, b);
        self.core.notify_free_waiters();
    }

    /// A buddy block of `zip_size` bytes, from `chunk` (a free descriptor) if
    /// it is still needed.
    fn zip_block_with(&self, chunk: DescId, zip_size: usize) -> BuddyBlock {
        let (block, unused) = self.core.buddy_add_chunk_alloc(chunk, zip_size);
        if let Some(b) = unused {
            self.push_free(b);
        }
        block
    }

    /// Frees a buddy block; a chunk that became empty is a free descriptor
    /// again.
    pub(crate) fn free_zip_block(&self, block: Option<BuddyBlock>) {
        if let Some(chunk) = block.and_then(|b| self.core.buddy_free(b)) {
            self.push_free(chunk);
        }
    }

    /// Gives `b` (X held) the compressed image of a page of a space with
    /// compressed pages of `zip.0` bytes (none for 0), accounted to `zip.1`.
    pub(crate) fn install_zip(
        &self,
        b: DescId,
        zip: (usize, Option<BuddyBlock>),
    ) {
        // SAFETY: U3: the caller holds X on `b`.
        let old = unsafe { self.core.zip_install(b, zip.0, zip.1) };
        self.free_zip_block(old);
    }

    /// The space of a page that is about to come into the pool. An error
    /// counts as a failed read.
    async fn acquire_space(
        &self,
        space: SpaceId,
    ) -> Result<Arc<FilSpace>, DbErr> {
        let fil = &self.flush.fil;
        let acquired = match fil.check_not_deleting(space) {
            Ok(()) => fil.acquire(space).await,
            Err(e) => Err(e),
        };
        acquired.inspect_err(|_| {
            Counters::inc(&self.core.counters.mine().read_errors);
        })
    }

    /// The pages of `space` in the pool.
    pub(crate) fn pages_of(&self, space: SpaceId) -> Vec<PageId> {
        (0..self.core.len() as DescId)
            .filter_map(|b| self.core.meta(b).page_id())
            .filter(|id| id.space_id == space)
            .collect()
    }

    fn in_flight_dec(&self) {
        if self.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.in_flight_done.notify_waiters();
        }
    }

    async fn wait_in_flight(&self) {
        loop {
            let n = self.in_flight_done.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.in_flight.load(Ordering::SeqCst) == 0 {
                return;
            }
            n.await;
        }
    }

    /// From now on the pool keeps its size, and no round of the flusher
    /// begins.
    fn begin_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.cancel_shrink();
        self.flusher_wake.notify_one();
    }

    /// Waits until the batch that the log's margin has in the background now,
    /// if any, has ended.
    async fn wait_for_preflush(&self) {
        let n = self.preflushed.notified();
        tokio::pin!(n);
        n.as_mut().enable();
        if self.preflushing.load(Ordering::SeqCst) {
            n.await;
        }
    }

    /// Stop the background flusher and wait until it is out of its round.
    async fn stop_flusher(&self) {
        self.begin_shutdown();
        loop {
            let n = self.flusher_idle.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if !self.flusher_busy.load(Ordering::SeqCst) {
                return;
            }
            n.await;
        }
    }
}

/// The part of a buffer pool that differs from pool to pool: how pages
/// are found and where their frames live.
///
/// A descriptor (`DescId`) is one unit of the pool's memory limit. It is
/// free, holds a page, or backs compressed images. No method here may do
/// I/O.
pub trait PoolBackend: Send + Sync + std::fmt::Debug + 'static {
    /// How long a task waits for a free frame before it looks again,
    /// unless a latch or a write is released first.
    const FREE_WAIT: Duration = Duration::from_millis(20);

    /// Whether the pool can grow and shrink: the memory of a page goes back to
    /// the system when it is evicted, and `BufPoolConfig::max_frames` is
    /// respected.
    const RESIZES: bool = false;

    /// The policy that chooses the pages to evict. The backend tells it
    /// about pages that enter ([`Evictor::insert`]) and leave
    /// ([`Evictor::remove`]).
    type Evictor: Evictor;

    /// The common state.
    fn base(&self) -> &PoolBase;

    /// The policy.
    fn evictor(&self) -> &Self::Evictor;

    // ---- finding pages ----

    /// The descriptor that holds `id`, without a latch: a hint.
    fn find(&self, id: PageId) -> Option<DescId>;

    /// Whether `id` is in the pool or being read into it: a hint.
    fn peek(&self, id: PageId) -> bool {
        self.find(id).is_some()
    }

    /// Finds `id`, which the caller then latches. `None`: it isn't in the
    /// pool, not even being read. The page may be evicted before the latch
    /// is taken (its word tells) unless the backend returns a pin.
    fn lookup(&self, id: PageId) -> Option<Found<'_>>;

    /// [`lookup`](Self::lookup) for a caller that waits for the latch: the
    /// word must not become that of another page meanwhile.
    fn lookup_to_wait(&self, id: PageId) -> Option<Found<'_>> {
        self.lookup(id)
    }

    // ---- pages coming and going ----

    /// Before `id` is first read or created: whatever has to exist for
    /// [`publish`](Self::publish). The caller knows that its space exists.
    fn prepare(&self, _id: PageId) -> Result<(), DbErr> {
        Ok(())
    }

    /// Makes the free descriptor `b` hold `id`, X-latched by the caller,
    /// with a compressed image as `PoolBase::install_zip` takes it.
    /// `read_in`: the page is about to be read (set `F_READ_IN`), otherwise
    /// it is being created. `None`: somebody else has published `id`; `b`
    /// and the block of the image are free again.
    fn publish(
        &self,
        id: PageId,
        b: DescId,
        zip: (usize, Option<BuddyBlock>),
        read_in: bool,
    ) -> Option<Found<'_>>;

    /// Takes the page in `b` (X held, no write in progress, not in the
    /// flush list) out of the pool and frees `b`. Waiters find it evicted.
    fn discard(&self, b: DescId);

    // ---- eviction ----

    /// How many clean pages an eviction round looks for at least.
    fn evict_batch(&self) -> usize {
        1
    }

    /// Takes those of the pages in `victims` out of the pool that are
    /// clean, and that it can X-latch without waiting. Returns how many.
    /// Each of them goes through `PoolCore::note_evicted` first.
    fn evict(&self, victims: impl Iterator<Item = DescId>) -> usize;

    /// Whether another eviction round looks worthwhile right now.
    fn has_victim(&self) -> bool {
        let v = self.evictor().victims(self.base(), 1, true, usize::MAX);
        !v.clean.is_empty() || !v.dirty.is_empty()
    }

    // ---- tablespaces ----

    /// `space` has `pages` pages now.
    fn space_sized(&self, _space: SpaceId, _pages: u32) -> Result<(), DbErr> {
        Ok(())
    }

    /// The pages of `space` have been discarded: gives its memory back. `false`
    /// if one came in meanwhile, for a task that had asked just before whether
    /// the space is being deleted.
    fn space_dropped(&self, _space: SpaceId) -> bool {
        true
    }

    // ---- checks ----

    /// Asserts that the backend's own structures agree with each other
    /// while nobody uses the pool.
    fn check_quiescent(&self);
}

impl<B: PoolBackend> CoreOwner for B {
    fn core(&self) -> &PoolCore {
        &self.base().core
    }
}

impl<B: PoolBackend> super::rea::ReadAheadPool for B {
    fn n_frames(&self) -> usize {
        self.base().size()
    }

    fn pending_reads(&self) -> usize {
        self.base().in_flight.load(Ordering::Relaxed)
    }

    fn space_size(&self, space: u32) -> Option<(u32, usize)> {
        let s = self.base().flush.fil.loaded(space)?;
        Some((s.size_in_pages() as u32, s.zip_size()))
    }

    fn access_time(&self, id: PageId) -> Option<u32> {
        let m = self.base().core.meta(self.find(id)?);
        if m.has_flag(F_READ_IN) || m.page_id() != Some(id) {
            return None;
        }
        Some(m.access_time.load(Ordering::Relaxed))
    }
}

/// A buffer pool over the backend `B`.
#[derive(Debug)]
pub struct Pool<B: PoolBackend> {
    /// Kept alive by the pool, owned guards, read-in tasks and (weakly)
    /// the flusher.
    pub(crate) inner: Arc<B>,
}

impl<B: PoolBackend> Pool<B> {
    /// Puts the pool into service, with the background flusher if
    /// `flusher` is set.
    pub(crate) fn start(backend: B, flusher: bool) -> Self {
        let inner = Arc::new(backend);
        if flusher {
            let weak = Arc::downgrade(&inner);
            inner.base().rt.spawn(Box::pin(flusher_loop(weak)));
        }
        Self { inner }
    }

    pub(super) fn base(&self) -> &PoolBase {
        self.inner.base()
    }

    /// The doublewrite area in use, if any.
    pub fn doublewrite(&self) -> Option<&DoubleWrite> {
        self.base().flush.dblwr.as_ref()
    }

    /// Wake the background flusher now.
    pub fn wake_flusher(&self) {
        self.base().flusher_wake.notify_one();
    }

    /// Fix + latch path shared by `get` and `get_owned`.
    async fn acquire(
        &self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> Result<Option<Place<'_>>, DbErr> {
        debug_assert!(holds_no_pool_lock(), "L-IO: pool lock held at get");
        let core = &self.base().core;
        Counters::inc(&core.counters.mine().read_requests);
        let l = match self.try_latch(id, latch, false) {
            Ok(l) => l,
            // Boxed, so that the future of a hit stays small: it is moved
            // several times.
            Err(_) => {
                match Box::pin(self.wait_or_read(id, latch, mode, true))
                    .await?
                {
                    Some(l) => l,
                    None => return Ok(None),
                }
            }
        };
        core.debug_assert_not_held(l.b);
        if latch.is_x() && self.is_damaged(l) {
            core.release_word(l.word, latch);
            return Err(DbErr::Corruption);
        }
        self.accessed(id, l.b, mode == GetMode::ForRows);
        Ok(Some(l))
    }

    /// `id`, which the caller has latched in `b`, is used.
    #[inline(always)]
    fn accessed(&self, id: PageId, b: DescId, for_rows: bool) {
        // The pages that a scan with a budget needs come from its tasks. What
        // the linear way reads wouldn't count for the budget.
        if self.touch(b, for_rows) == 0 && !self.base().is_scanned(b) {
            self.read_ahead(id, b);
        }
    }

    /// Whether `page` may only be read (`F_DAMAGED`).
    #[inline]
    fn is_damaged(&self, page: Place<'_>) -> bool {
        let PoolBase { core, cfg, .. } = self.base();
        cfg.read_damaged && core.meta(page.b).has_flag(F_DAMAGED)
    }

    /// Latches `id` once its holders have let go of it, or reads it unless
    /// `mode` says otherwise. `may_wait`: see [`Self::make_free`].
    async fn wait_or_read(
        &self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
        may_wait: bool,
    ) -> Result<Option<Place<'_>>, DbErr> {
        loop {
            if let Some(l) = self.latch_resident(id, latch).await {
                let core = &self.base().core;
                if core.meta(l.b).has_flag(F_UNFINISHED) {
                    core.release_word(l.word, latch);
                    return Err(DbErr::IoError);
                }
                return Ok(Some(l));
            }
            if mode == GetMode::IfInPool {
                return Ok(None);
            }
            if let Some(l) = self.miss(id, latch, may_wait).await? {
                return Ok(Some(l));
            }
        }
    }

    /// The latch of `id`, which is in the pool.
    #[cfg(all(test, innodb_shuttle))]
    pub(crate) fn latch_state(&self, id: PageId) -> WordState {
        self.inner.lookup(id).unwrap().page.word.load()
    }

    /// Whether `page`, which the caller has latched, still holds `id`.
    fn holds(&self, page: Place<'_>, id: PageId) -> bool {
        self.base().core.meta(page.b).page_id() == Some(id)
    }

    /// Latches `id` if it is in the pool and that takes no waiting. (While
    /// a page is being read, the reader has it latched.) `has_waited`: see
    /// [`BufferPool::try_read`].
    #[inline]
    fn try_latch(
        &self,
        id: PageId,
        latch: LatchMode,
        has_waited: bool,
    ) -> Result<Place<'_>, Stop> {
        let page = self.try_latch_any(id, latch, has_waited)?;
        let core = &self.base().core;
        if core.meta(page.b).has_flag(F_UNFINISHED) {
            core.release_word(page.word, latch);
            return Err(Stop::Failed(DbErr::IoError));
        }
        Ok(page)
    }

    /// [`Self::try_latch`], also of a page that nobody may read
    /// ([`F_UNFINISHED`]).
    #[inline(always)]
    fn try_latch_any(
        &self,
        id: PageId,
        latch: LatchMode,
        has_waited: bool,
    ) -> Result<Place<'_>, Stop> {
        let core = &self.base().core;
        let found = self.inner.lookup(id);
        let Found { page, pin } = found.ok_or(Stop::Page(id))?;
        let r = if latch.is_x() {
            page.word.try_lock_x()
        } else {
            page.word.try_lock_s_inner(has_waited)
        };
        drop(pin);
        if r != TryLock::Acquired {
            return Err(self.why_not(page, id, latch, r));
        }
        let holds = self.holds(page, id);
        #[cfg(all(test, innodb_shuttle))]
        let holds = holds || bug_is_planted(shuttle_tests::OTHER_PAGE);
        if !holds {
            core.release_word(page.word, latch);
            return Err(Stop::Page(id));
        }
        Ok(page)
    }

    /// Why the latch of `page`, which held `id` a moment ago, wasn't free. A
    /// hint: it can have changed since.
    #[cold]
    fn why_not(
        &self,
        page: Place<'_>,
        id: PageId,
        latch: LatchMode,
        r: TryLock,
    ) -> Stop {
        if r == TryLock::Evicted || !self.holds(page, id) {
            Stop::Page(id)
        } else if self.base().core.meta(page.b).has_flag(F_READ_IN) {
            Stop::PageInIo(id)
        } else {
            Stop::PageLatch(id, latch)
        }
    }

    /// Latches `id` if it is in the pool, waiting for a read or for other
    /// holders. `None`: it isn't there, or its read failed.
    async fn latch_resident(
        &self,
        id: PageId,
        latch: LatchMode,
    ) -> Option<Place<'_>> {
        let core = &self.base().core;
        loop {
            let Found { page, pin } = self.inner.lookup_to_wait(id)?;
            if self.holds(page, id) {
                core.debug_assert_not_held(page.b);
            }
            let meta = core.meta(page.b);
            let wait = core.lot.latch_page(page.word, latch, meta, id);
            if wait.await.is_err() {
                // Evicted while we waited (failed read, eviction): look it
                // up again, once a page that is just coming in is complete.
                tokio::task::yield_now().await;
                continue;
            }
            drop(pin);
            if self.holds(page, id) {
                return Some(page);
            }
            // The page came into the pool while we looked it up.
            core.release_word(page.word, latch);
            yield_now().await;
        }
    }

    /// `buf_page_set_accessed_make_young` (L-HIT: called with no pool lock
    /// held). Returns the time of the page's first access, 0 if this is it.
    /// `for_rows`: [`GetMode::ForRows`].
    #[inline(always)]
    fn touch(&self, b: DescId, for_rows: bool) -> u32 {
        let base = self.base();
        let m = base.core.meta(b);
        let first = m.access_time.load(Ordering::Relaxed);
        // A page of a scan stays where it is on the list.
        let is_young = if m.has_flag(F_OWN) {
            base.own_page_used(b);
            false
        } else if for_rows && self.is_leaf(b) && base.others_use_pool() {
            self.inner.evictor().to_middle(base, b);
            false
        } else {
            let is_young = self.inner.evictor().accessed(base, b, first);
            if !for_rows && (is_young || first == 0) {
                base.note_other_use();
            }
            is_young
        };
        if !is_young && first == 0 {
            base.core.set_accessed(b);
        }
        if first == 0 {
            base.core.end_read_ahead(b);
        }
        first
    }

    /// Whether the page in `b` (latched by the caller) is a leaf, if it belongs
    /// to an index.
    fn is_leaf(&self, b: DescId) -> bool {
        // SAFETY: U2: the caller holds a latch on the page in `b`.
        page_is_leaf(unsafe { self.base().core.frame(b) })
    }

    /// Miss (3.3, 4.5): publish the page X-latched, read it in a detached
    /// task, then latch it. `Ok(None)`: lost a race; retry.
    async fn miss(
        &self,
        id: PageId,
        latch: LatchMode,
        may_wait: bool,
    ) -> Result<Option<Place<'_>>, DbErr> {
        let space = self.base().acquire_space(id.space_id).await?;
        // `Fil::read` refuses the same pages, but `prepare` would first
        // reserve memory up to this one, and could fail with another error.
        // If the size is 0, the file hasn't been opened yet.
        let size = space.size_in_pages();
        if size != 0 && id.page_no as usize >= size {
            error!(%id, size, "a page outside the tablespace is wanted");
            Counters::inc(&self.base().core.counters.mine().read_errors);
            return Err(DbErr::Error);
        }
        self.inner.prepare(id)?;
        let (b, zip) = self.alloc(space.zip_size(), may_wait).await?;
        let Some(Found { page, pin }) = self.inner.publish(id, b, zip, true)
        else {
            return Ok(None);
        };
        self.base().count_miss(id);
        let (tx, rx) = oneshot::channel();
        spawn_read(&self.inner, page.b, id, Some(tx), None);
        match rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(DbErr::IoError),
        }
        let l = self.latch_resident(id, latch).await;
        drop(pin);
        Ok(l)
    }

    /// A free descriptor and, in a compressed space (`zip_size` not 0), the
    /// block for the image. Evicts (and flushes) if nothing is free.
    async fn alloc(
        &self,
        zip_size: usize,
        may_wait: bool,
    ) -> Result<(DescId, (usize, Option<BuddyBlock>)), DbErr> {
        let block = self.zip_block(zip_size, may_wait).await?;
        let mut unused = UnusedZipBlock(self.base(), block);
        let b = self.alloc_desc(may_wait).await?;
        Ok((b, (zip_size, unused.1.take())))
    }

    /// A buddy block for a compressed image of `zip_size` bytes (none for
    /// 0), taking a free descriptor out of circulation as a new chunk if
    /// needed (1.0.6 `buf_buddy_alloc` with `buf_LRU_get_free_block`).
    async fn zip_block(
        &self,
        zip_size: usize,
        may_wait: bool,
    ) -> Result<Option<BuddyBlock>, DbErr> {
        if zip_size == 0 {
            return Ok(None);
        }
        let core = &self.base().core;
        if let Some(b) = core.buddy_try_alloc(zip_size) {
            return Ok(Some(b));
        }
        let chunk = self.alloc_desc(may_wait).await?;
        Ok(Some(self.base().zip_block_with(chunk, zip_size)))
    }

    /// [`Self::alloc`] without waiting.
    fn try_alloc(
        &self,
        zip_size: usize,
        frames: &mut FreeFrames<'_>,
    ) -> Result<(DescId, (usize, Option<BuddyBlock>)), Stop> {
        let base = self.base();
        let mut try_desc = || frames.frames.pop().or_else(|| self.try_desc());
        let mut n_frames = 1;
        let block = match zip_size {
            0 => None,
            _ => match base.core.buddy_try_alloc(zip_size) {
                Some(block) => Some(block),
                None => {
                    let chunk = try_desc().ok_or(Stop::Frames(2))?;
                    // It is given back if there is no second one.
                    n_frames = 2;
                    Some(base.zip_block_with(chunk, zip_size))
                }
            },
        };
        let mut unused = UnusedZipBlock(base, block);
        let b = try_desc().ok_or(Stop::Frames(n_frames))?;
        Ok((b, (zip_size, unused.1.take())))
    }

    /// A free descriptor, if need be that of a clean page that nobody uses. The
    /// caller may hold latches, so this never writes a page, and it looks at
    /// few of them.
    fn try_desc(&self) -> Option<DescId> {
        let (base, evictor) = (self.base(), self.inner.evictor());
        if let Some(b) = base.pop_free() {
            return Some(b);
        }
        let n = self.inner.evict_batch();
        let clean = evictor.victims(base, n, false, LOOK_LATCHED).clean;
        let unused =
            clean.into_iter().filter(|&b| evictor.still_victim(base, b));
        base.count_evictions(self.inner.evict(unused));
        base.pop_free()
    }

    async fn alloc_desc(&self, may_wait: bool) -> Result<DescId, DbErr> {
        if let Some(b) = self.base().pop_free() {
            return Ok(b);
        }
        let _wanted = self.base().want(1);
        loop {
            self.make_free(1, may_wait).await?;
            if let Some(b) = self.base().pop_free() {
                return Ok(b);
            }
        }
    }

    /// `ensure_free`. Without `may_wait` it evicts what it can, but doesn't wait
    /// for others to leave their pages.
    async fn make_free(
        &self,
        n: usize,
        may_wait: bool,
    ) -> Result<usize, DbErr> {
        let PoolBase { core, cfg, .. } = self.base();
        let deadline = Instant::now() + cfg.alloc_wait;
        let mut waiting = None;
        loop {
            let n = n.min(self.base().size());
            let free = self.base().free_len();
            if free >= n {
                return Ok(free);
            }
            if evict_round(&self.inner, n - free, true).await? > 0 {
                continue;
            }
            if !may_wait {
                return Err(DbErr::OutOfMemory);
            }
            // Nothing evictable: everything is latched, fixed or in I/O.
            // Wait for a guard drop or a finished batch (3.9).
            let now = Instant::now();
            if now >= deadline {
                // Without the shrink that is running there would be more.
                if self.base().take_back(n - free) {
                    continue;
                }
                warn!(
                    n,
                    frames = self.base().size(),
                    "no free frame within alloc_wait: buffer pool too small \
                     or all pages latched"
                );
                return Err(DbErr::OutOfMemory);
            }
            Counters::inc(&core.counters.mine().waited_for_free);
            probe!(NoFrameFound {});
            self.wait_for_free(&mut waiting, deadline - now, || {
                self.inner.has_victim() || self.base().free_len() >= n
            })
            .await;
        }
    }

    /// `reserve`. It keeps what it has got as long as it can evict more pages.
    /// Before it waits for others it gives all back, because they may need a
    /// frame before they leave their pages.
    async fn reserve_frames(
        &self,
        n: usize,
        may_wait: bool,
    ) -> Result<FreeFrames<'_>, DbErr> {
        let base = self.base();
        let too_many = |n| {
            let frames = base.size();
            warn!(n, frames, "the buffer pool is too small for a change");
            DbErr::OutOfMemory
        };
        if n > base.size() {
            return Err(too_many(n));
        }
        #[cfg(all(test, innodb_shuttle))]
        let holds = bug_is_planted(shuttle_tests::HOLD_AND_WAIT);
        #[cfg(not(all(test, innodb_shuttle)))]
        let holds = false;
        let _turn = match holds {
            true => None,
            false if may_wait => Some(base.reserving.lock().await),
            false => {
                let turn = base.reserving.try_lock();
                Some(turn.map_err(|_| DbErr::OutOfMemory)?)
            }
        };
        let _wanted = base.want(n);
        let deadline = Instant::now() + base.cfg.alloc_wait;
        let mut waiting = None;
        let mut got = FreeFrames { pool: Some(base), frames: Vec::new() };
        loop {
            while got.len() < n
                && let Some(b) = base.pop_free()
            {
                got.frames.push(b);
            }
            let missing = n - got.len();
            if missing == 0 {
                return Ok(got);
            }
            if evict_round(&self.inner, missing, true).await? > 0 {
                continue;
            }
            if !holds {
                got.give_back();
            }
            if !may_wait {
                return Err(DbErr::OutOfMemory);
            }
            let now = Instant::now();
            // The pool can have become smaller meanwhile.
            if now >= deadline || n > base.size() {
                // Without the shrink that is running there would be more.
                if n <= base.size() && base.take_back(missing) {
                    continue;
                }
                return Err(too_many(n));
            }
            Counters::inc(&base.core.counters.mine().waited_for_free);
            probe!(NoFrameFound {});
            self.wait_for_free(&mut waiting, deadline - now, || {
                self.inner.has_victim() || base.free_len() >= n
            })
            .await;
        }
    }

    /// `buf_page_create` (2.2): returns the X-latched page.
    async fn create_page(&self, id: PageId) -> Result<Place<'_>, DbErr> {
        debug_assert!(holds_no_pool_lock());
        let core = &self.base().core;
        let zip_size =
            self.base().acquire_space(id.space_id).await?.zip_size();
        loop {
            self.inner.prepare(id)?;
            let resident = self.latch_resident(id, LatchMode::Exclusive).await;
            #[cfg(all(test, innodb_shuttle))]
            let was_there = resident.is_some();
            let (page, is_fresh) = match resident {
                Some(page) => (page, false),
                None => {
                    let (b, zip) = self.alloc(zip_size, true).await?;
                    let Some(new) = self.inner.publish(id, b, zip, false)
                    else {
                        continue;
                    };
                    (new.page, true)
                }
            };
            #[cfg(all(test, innodb_shuttle))]
            if was_there && bug_is_planted(shuttle_tests::KEEP_OLD) {
                return Ok(page);
            }
            self.inner.wipe(page.b, is_fresh);
            return Ok(page);
        }
    }

    /// `buf_read_ahead_linear` on the first access to `id` in descriptor
    /// `b` (latched by the caller). With [`ReadAhead::Tree`] it also runs in
    /// scans: it starts few reads there, because the tasks of a scan are
    /// further ahead.
    fn read_ahead(&self, id: PageId, b: DescId) {
        let core = &self.base().core;
        if self.base().cfg.read_ahead == ReadAhead::Off {
            return;
        }
        // SAFETY: U2: the caller holds a latch on the page in `b` until it
        // returns the guard, after this call.
        let frame = unsafe { core.frame(b) };
        let ids = super::rea::linear_read_ahead_pages(&*self.inner, id, frame);
        self.read_in_background(&ids, true);
    }

    /// Begins to read those of the pages `ids` that aren't in the pool.
    /// `counts`: they count as read ahead. The caller may hold latches, so a
    /// task makes the room for them.
    fn read_in_background(&self, ids: &[PageId], counts: bool) {
        let ids = ids.iter().copied().filter(|&id| !self.inner.peek(id));
        let ids: Vec<PageId> = ids.collect();
        if ids.is_empty() {
            return;
        }
        let pool = InFlight::new(&self.inner);
        self.base().rt.spawn(Box::pin(async move {
            start_reads(&pool.0, &ids, counts, None).await;
        }));
    }

    fn guard<'p>(
        pool: PoolRef<'p>,
        l: Place<'_>,
        id: PageId,
        latch: LatchMode,
        how: Latched,
    ) -> PageGuard<'p> {
        let raw = RawGuard::new_at(pool, l.b, id, latch, how, l.word, l.frame);
        match latch {
            LatchMode::Shared => PageGuard::Read(PageReadGuard::from_raw(raw)),
            LatchMode::Exclusive => {
                PageGuard::Write(PageWriteGuard::from_raw(raw))
            }
        }
    }
}

impl<B: PoolBackend> Drop for Pool<B> {
    fn drop(&mut self) {
        self.base().begin_shutdown();
    }
}

/// A block that no page has yet, because its reader waits for a frame. Freed if
/// the reader gives up.
struct UnusedZipBlock<'a>(&'a PoolBase, Option<BuddyBlock>);

impl Drop for UnusedZipBlock<'_> {
    fn drop(&mut self) {
        self.0.free_zip_block(self.1.take());
    }
}

/// The checks of an uncompressed page just read into the frame of `b`
/// (X held by the reading task).
fn check_read(base: &PoolBase, b: DescId, id: PageId) -> Result<(), DbErr> {
    // SAFETY: U2: X held by the reading task, no writer.
    let frame: &[u8; UNIV_PAGE_SIZE] =
        unsafe { base.core.frame(b) }.try_into().expect("page sized");
    if let Err(c) = buf_page_check(frame, base.cfg.use_checksums) {
        error!(%id, "page failed the checksum check on read: {c}");
        return Err(DbErr::Corruption);
    }
    let h = FilHeader::of(frame);
    let (space, page_no) = (h.space_id.get(), h.page_no.get());
    if (space, page_no) != (id.space_id, id.page_no)
        && frame.iter().any(|&x| x != 0)
    {
        // 1.0.6 only warns here (buf_page_io_complete).
        warn!(%id, space, page_no, "page header names another page");
    }
    Ok(())
}

/// Whether the page `id`, which has failed the checks, can be read with
/// [`BufPoolConfig::read_damaged`]. A leaf page is made readable as far as
/// possible. 1.0.6 takes every page as it is. Here the pages with undo logs or
/// the space management stay errors: following their contents does more harm
/// than a missing page. The insert buffer can't lose entries, because it
/// needs an exclusive latch to delete them.
fn accept_damaged(frame: &mut [u8], id: PageId) -> Result<(), DbErr> {
    let h = FilHeader::of(frame);
    let (page_no, ty) = (h.page_no.get(), h.page_type.get());
    let blob = [FilPageType::Blob, FilPageType::ZBlob, FilPageType::ZBlob2];
    if page_no != id.page_no {
        Err(DbErr::Corruption)
    } else if ty == FilPageType::Index as u16 {
        if page_is_leaf(frame) {
            page_salvage_leaf(frame);
            Ok(())
        } else {
            page_simple_validate(frame).map_err(|_| DbErr::Corruption)
        }
    } else if blob.iter().any(|&b| ty == b as u16) {
        Ok(())
    } else {
        Err(DbErr::Corruption)
    }
}

/// The page in `b`, which a task is about to read (X held). Unless the read
/// succeeds, the page is discarded, also if the task never runs because its
/// runtime has ended.
struct UndoRead<B: PoolBackend> {
    b: DescId,
    armed: bool,
    pool: InFlight<B>,
}

impl<B: PoolBackend> Drop for UndoRead<B> {
    fn drop(&mut self) {
        if self.armed {
            let inner = &self.pool.0;
            let core = &inner.base().core;
            Counters::inc(&core.counters.mine().read_errors);
            core.end_read_ahead(self.b);
            inner.discard(self.b);
        }
    }
}

/// Reads page `id` into `b`, which it was published in. `tx` gets the result.
/// `room` is kept until the page has been read.
///
/// The read is a task of its own, so it goes on if the caller is dropped. But
/// if somebody waits for the page, it is first polled here, once: if the system
/// has the page in its cache, or this thread may wait for the disk, that is
/// all, and nobody has to be woken. Otherwise the read has begun, on the runtime
/// of the pool, while the task still waits for a thread.
fn spawn_read<B: PoolBackend>(
    inner: &Arc<B>,
    b: DescId,
    id: PageId,
    tx: Option<oneshot::Sender<Result<(), DbErr>>>,
    room: Option<LogRoom>,
) {
    let undo = UndoRead { b, armed: true, pool: InFlight::new(inner) };
    let is_awaited = tx.is_some();
    #[cfg(test)]
    let is_asked_for =
        tx.is_some() && crate::tests::test0crash::is_asked_for();
    let task = read_in(undo, id, tx);
    #[cfg(test)]
    let task = crate::tests::test0crash::ASKED_FOR.scope(is_asked_for, task);
    // It begins in the caller's task, but the caller's latches aren't its own.
    let operation = Operation::alone();
    let mut task = Box::pin(async move {
        let mut task = pin!(task);
        poll_fn(|cx| operation.within(|| task.as_mut().poll(cx))).await;
        drop(room);
    });
    if is_awaited {
        debug_assert!(holds_no_pool_lock());
        let mut cx = Context::from_waker(Waker::noop());
        // As in a task: whoever waits for `tx` notices a panic.
        let mut is_over = false;
        inner.base().rt.within(&mut || {
            let poll = AssertUnwindSafe(|| task.as_mut().poll(&mut cx));
            is_over = !matches!(catch_unwind(poll), Ok(Poll::Pending));
        });
        if is_over {
            return;
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::NOT_POLLED_AGAIN) {
            // As if the poll above could have woken the task.
            let mut is_first = true;
            let wait = std::future::poll_fn(move |_| {
                match std::mem::take(&mut is_first) {
                    true => Poll::Pending,
                    false => Poll::Ready(()),
                }
            });
            inner.base().rt.spawn(Box::pin(async move {
                wait.await;
                task.await;
            }));
            return;
        }
    }
    inner.base().rt.spawn(task);
}

/// Starts reads of the absent pages among `ids`, for which nobody waits yet.
/// `counts`: they count as read ahead.
///
/// Like `buf_page_init_for_read` in 1.0.6, it evicts pages if none are free,
/// and writes dirty ones if it finds no clean ones. But everybody else goes
/// first. It leaves as many frames free as the flusher does, and gives up if
/// nothing can be evicted at once, if somebody waits for a frame, if the log has
/// no room, or while half of the pool is being read. It evicts nothing for pages that count while a
/// quarter of the pool was read ahead and not used yet: many scans at once
/// would only evict what the others are about to use.
///
/// The pages belong to the budget of `scan`, if there is one. When that is used
/// up, the scan gives back pages that it has read, and if that isn't possible,
/// this stops, too.
async fn start_reads<B: PoolBackend>(
    inner: &Arc<B>,
    ids: &[PageId],
    counts: bool,
    scan: Option<&ScanPages>,
) -> ReadsStarted {
    let base = inner.base();
    let core = &base.core;
    let mut started = 0;
    let mut until = ids.len();
    for (i, &id) in ids.iter().enumerate() {
        if inner.peek(id) || base.flush.fil.loaded(id.space_id).is_none() {
            continue;
        }
        let size = base.size();
        let keep = base.cfg.low_watermark(size);
        let mut left = ids.len() - i;
        if let Some(scan) = scan {
            left = scan.make_room(&**inner, left);
            if left == 0 {
                until = i;
                break;
            }
        }
        let free = base.free_len();
        if free <= keep {
            // At once for all that are left.
            let mut want = left + keep - free;
            if counts {
                let unused = core.unused_ahead.load(Ordering::Relaxed);
                want = want.min((size / 4).saturating_sub(unused));
            }
            if want == 0 {
                until = i;
                break;
            }
            // The scan would overtake it during a write.
            if let Err(e) = evict_round(inner, want, false).await {
                warn!("read-ahead: eviction failed: {e}");
            }
        }
        let pending = base.in_flight.load(Ordering::Relaxed);
        if base.free_len() <= keep
            || core.free_waiters.load(Ordering::Relaxed) > 0
            || pending > size / BUF_READ_AHEAD_PEND_LIMIT
        {
            until = i;
            break;
        }
        // Making room takes time. The space may be gone by now, or a drop may
        // have begun, and then the read would fail.
        let fil = &base.flush.fil;
        let Some(space) = fil.loaded(id.space_id) else { continue };
        if fil.check_not_deleting(id.space_id).is_err() {
            continue;
        }
        if inner.prepare(id).is_err() {
            continue;
        }
        // The read doesn't wait for the log later, so without room the page
        // isn't read ahead. Whoever asked for it can ask again: the reads that
        // run give their room back.
        let hook = core.read_hook_for(id);
        let room = hook.map(|h| h.try_room());
        if matches!(room, Some(None)) {
            until = i;
            break;
        }
        let zip_size = space.zip_size();
        let block = if zip_size == 0 {
            None
        } else if let Some(z) = core.buddy_try_alloc(zip_size) {
            Some(z)
        } else {
            let Some(c) = base.pop_free() else {
                until = i;
                break;
            };
            Some(base.zip_block_with(c, zip_size))
        };
        let Some(b) = base.pop_free() else {
            base.free_zip_block(block);
            until = i;
            break;
        };
        let zip = (zip_size, block);
        if let Some(new) = inner.publish(id, b, zip, true) {
            if counts {
                core.begin_read_ahead(new.page.b);
            }
            if let Some(scan) = scan {
                scan.take(base, new.page.b, id);
            }
            spawn_read(inner, new.page.b, id, None, room.flatten());
            started += 1;
        }
    }
    if counts {
        Counters::add(&core.counters.mine().read_ahead, started as u64);
    }
    ReadsStarted { until, started }
}

/// Detached read-in task (3.3, D6). Owns the X latch of the page in `b`
/// until it is verified; on any failure, or if the task itself is dropped,
/// the page is discarded after the I/O has finished, so it never becomes
/// resident with undefined bytes.
async fn read_in<B: PoolBackend>(
    mut undo: UndoRead<B>,
    id: PageId,
    tx: Option<oneshot::Sender<Result<(), DbErr>>>,
) {
    let b = undo.b;
    let inner = &undo.pool.0;
    let base = inner.base();
    let core = &base.core;
    let fil = &base.flush.fil;
    probe!(PageComesIn { page: id });
    // SAFETY: U2: this task holds X on the page (published by the miss).
    let zip_size = unsafe { core.zip(b) }.map_or(0, |z| z.data.len());
    let mut res = if zip_size != 0 {
        // A compressed page: read zip_size bytes into the image, then
        // check and decompress it into the frame.
        let read = fil.read(id.space_id, id.page_no, 0, zip_size).await;
        read.and_then(|img| {
            // SAFETY: U3: X held by this task; no other reference.
            let (frame, zip) = unsafe { core.frame_and_zip_mut(b) };
            let zip = zip.expect("zip slot installed by the miss");
            zip.data.copy_from_slice(&img);
            buf_zip_read_complete(id, zip, frame, base.cfg.use_checksums)
        })
    } else {
        let buf = RawBuf::new(core.frame_ptr(b), UNIV_PAGE_SIZE);
        // SAFETY: U5: this task holds X on the page (published by the
        // miss), so nobody else touches the frame until we release it; its
        // memory lives as long as `inner`, which this task owns. If this
        // future is dropped mid-read, `RawIoFuture::drop` waits for the
        // operation before `undo` discards the page (never with I/O in
        // flight, U4).
        let awaited = tx.is_some();
        let res =
            unsafe { fil.read_raw(id.space_id, id.page_no, 0, buf, awaited) }
                .await;
        res.and_then(|()| check_read(base, b, id))
    };
    let damaged = base.cfg.read_damaged && res == Err(DbErr::Corruption);
    if damaged {
        // SAFETY: U3: X held by this task; no other reference.
        let (frame, zip) = unsafe { core.frame_and_zip_mut(b) };
        // A compressed page has to be decompressed first.
        res = zip
            .map_or(Ok(()), |z| buf_zip_read_complete(id, z, frame, false))
            .and_then(|()| accept_damaged(frame, id));
        if res.is_ok() {
            warn!(%id, "force_recovery: reading what is left of the page");
            core.meta(b).set_flag(F_DAMAGED);
        }
    }
    if res.is_ok() {
        undo.armed = false;
        Counters::inc(&core.counters.mine().reads);
        let l = Place { b, word: core.word(b), frame: core.frame_ptr(b) };
        // Nothing is merged into a damaged page.
        match core.read_hook_for(id).filter(|_| !damaged) {
            Some(hook) => {
                let owner: Arc<dyn CoreOwner> = inner.clone();
                let g = PageWriteGuard::from_raw(RawGuard::new_at(
                    PoolRef::Owned(owner),
                    b,
                    id,
                    LatchMode::Exclusive,
                    Latched::AtOnce,
                    l.word,
                    l.frame,
                ));
                let hook = hook.on_read(g);
                #[cfg(test)]
                let hook = crate::tests::test0event::READ_HOOK.scope((), hook);
                if let Err((g, e)) = hook.await {
                    g.into_latch();
                    undo.armed = write_unfinished(base, b, id).await;
                    res = Err(e);
                }
            }
            None => {
                core.meta(b).clear_flag(F_READ_IN);
                core.release(b, LatchMode::Exclusive);
            }
        }
        if tx.is_none() && res.is_ok() {
            inner.evictor().read_ahead(base, l.b);
        }
    }
    drop(undo);
    if let Some(tx) = tx {
        let _ = tx.send(res);
    }
}

/// The page in `b` (X held), which its reader has to leave as it is. When this
/// is dropped, nobody waits for the page any more, but nobody gets it either
/// ([`F_UNFINISHED`]): records may be missing in it.
struct Hidden<'a> {
    core: &'a PoolCore,
    b: DescId,
}

impl Drop for Hidden<'_> {
    fn drop(&mut self) {
        self.core.meta(self.b).set_flag(F_UNFINISHED);
        self.core.meta(self.b).clear_flag(F_READ_IN);
        self.core.release(self.b, LatchMode::Exclusive);
    }
}

/// The read hook has failed with the page in `b` (X held). What it has done
/// already may be only here and in the log, so this writes the page, and then
/// it can be discarded. If that fails too, or if this is dropped, the page stays
/// [`Hidden`]. Returns `false`.
async fn write_unfinished(base: &PoolBase, b: DescId, id: PageId) -> bool {
    if base.core.meta(b).oldest() == 0 {
        return true;
    }
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(crate::ibuf::ibuf0shuttle_tests::HALF_MERGE_LOST) {
        base.flush.list.discard(&base.core, b);
        return true;
    }
    let hidden = Hidden { core: &base.core, b };
    if let Err(e) = base.flush.write_latched(&base.core, b).await {
        error!(%id, "a page that was read in part can't be written: {e}");
        return false;
    }
    std::mem::forget(hidden);
    true
}

/// A task of the pool that [`BufferPool::wait_io_idle`] and a shutdown wait
/// for.
pub(super) struct InFlight<B: PoolBackend>(pub(super) Arc<B>);

impl<B: PoolBackend> InFlight<B> {
    pub(super) fn new(inner: &Arc<B>) -> Self {
        inner.base().in_flight.fetch_add(1, Ordering::SeqCst);
        Self(inner.clone())
    }
}

impl<B: PoolBackend> Drop for InFlight<B> {
    fn drop(&mut self) {
        self.0.base().in_flight_dec();
    }
}

/// Writes a batch of the pages `cands` ([`FlushCtx::write_batch`]) in a
/// task of its own: a write that has begun can't be stopped, so if the
/// caller is dropped, the pages stay `BEING_WRITTEN` and the doublewrite
/// block stays reserved until the batch has ended.
async fn write_batch<B: PoolBackend>(
    inner: &Arc<B>,
    cands: Vec<DescId>,
) -> Result<FlushReport, DbErr> {
    let pool = InFlight::new(inner);
    let (tx, rx) = oneshot::channel();
    inner.base().rt.spawn(Box::pin(async move {
        let base = pool.0.base();
        let r = base.flush.write_batch(&base.core, &cands).await;
        drop(pool);
        let _ = tx.send(r);
    }));
    rx.await.unwrap_or(Err(DbErr::IoError))
}

async fn flush_list_up_to<B: PoolBackend>(
    inner: &Arc<B>,
    lsn: Lsn,
    max_pages: usize,
) -> Result<FlushReport, DbErr> {
    let base = inner.base();
    let mut report = FlushReport::default();
    let mut left = max_pages;
    while left > 0 {
        let cands = base.flush.list.candidates(
            &base.core,
            lsn,
            left.min(base.cfg.flush_batch),
        );
        if cands.is_empty() {
            break;
        }
        let r = write_batch(inner, cands).await?;
        report.merge(r);
        if r.pages_written == 0 {
            break; // everything left is latched X; caller retries
        }
        left = left.saturating_sub(r.pages_written);
    }
    Ok(report)
}

/// The batch that the log's margin has in the background, at most one for
/// each pool. Its end, whatever the reason, is the drop of this.
struct Preflushing<B: PoolBackend>(InFlight<B>);

impl<B: PoolBackend> Drop for Preflushing<B> {
    fn drop(&mut self) {
        let base = self.0.0.base();
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::PREFLUSH_WAKES_EARLY) {
            base.preflushed.notify_waiters();
            base.preflushing.store(false, Ordering::SeqCst);
            return;
        }
        base.preflushing.store(false, Ordering::SeqCst);
        base.preflushed.notify_waiters();
    }
}

/// The oldest dirty pages, as many as fit into a batch, if some of them are
/// older than `lsn` and can be written now. While all of those are latched X or
/// written by others, each caller would write a batch of younger pages, and the
/// log gains nothing.
///
/// The log will ask for the younger ones next. The batch passes those that are
/// latched. If somebody `waits` for it, those whose log isn't safe yet stay out:
/// it would have to flush the log first only for them.
fn batch_for_log(
    base: &PoolBase,
    lsn: Lsn,
    waits: bool,
) -> Option<Vec<DescId>> {
    let (core, list) = (&base.core, &base.flush.list);
    let can_be_written = |b: DescId| {
        let latched = core.try_lock(b, LatchMode::Shared) == TryLock::Acquired;
        if latched {
            core.release(b, LatchMode::Shared);
        }
        latched
    };
    // Twice as many pages need the same fsyncs, if both blocks of the
    // doublewrite buffer are free.
    let n = 2 * base.cfg.flush_batch;
    let mut old = list.candidates(core, lsn, n).into_iter();
    if !old.any(can_be_written) {
        return None;
    }
    if !waits {
        return Some(list.candidates(core, Lsn::MAX, n));
    }
    let durable = base.flush.wal.flushed_lsn();
    // Only a few have changed since then.
    let mut cands = list.candidates(core, Lsn::MAX, 2 * n);
    cands.retain(|&b| {
        let m = core.meta(b);
        m.oldest() < lsn || m.newest() <= durable
    });
    cands.truncate(n);
    Some(cands)
}

/// Starts to write a batch of the oldest dirty pages in the background if
/// there are some older than `lsn`, unless one runs already. An error says
/// that nothing can be written any more. If the batch can't write now, its
/// pages stay dirty, and the next one tries again.
fn start_preflush<B: PoolBackend>(
    inner: &Arc<B>,
    lsn: Lsn,
) -> Result<(), DbErr> {
    let base = inner.base();
    if base.flush.fil.has_failed() {
        return Err(DbErr::IoError);
    }
    // One that the log waits for writes the oldest pages already.
    if base.preflush_turn.try_lock().is_err() {
        return Ok(());
    }
    if base.preflushing.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let running = Preflushing(InFlight::new(inner));
    // The shutdown sets this before it waits for the tasks.
    if base.shutdown.load(Ordering::SeqCst) {
        return Ok(());
    }
    let Some(cands) = batch_for_log(base, lsn, false) else { return Ok(()) };
    base.rt.spawn(Box::pin(async move {
        let base = running.0.0.base();
        if let Err(e) = base.flush.write_batch(&base.core, &cands).await {
            // The files and the log report their errors themselves.
            tracing::debug!("a batch for the log's margin failed: {e}");
        }
    }));
    Ok(())
}

/// Writes a full batch of the oldest dirty pages for a caller that can't go on
/// before those older than `lsn` are written. Only one batch runs at a time: with
/// many small ones, each would wait for the doublewrite buffer behind all the
/// others. Whoever comes meanwhile waits for its end, and gets its error, or
/// `false` if there are still such pages. Then the caller has to look again
/// whether it needs them written.
///
/// All pages of a batch are finished together, after one fsync of each file. So
/// nobody goes on before the younger ones are written: in the same file, that
/// would need another fsync.
///
/// If the caller that writes is dropped, the next one takes over.
///
/// ref: buf/buf0flu.c `buf_flush_batch`, `buf_flush_wait_batch_end`.
async fn preflush_in_turn<B: PoolBackend>(
    inner: &Arc<B>,
    lsn: Lsn,
) -> Result<bool, DbErr> {
    let base = inner.base();
    let is_done = || base.flush.list.oldest().is_none_or(|o| o >= lsn);
    let before = base.preflushes.load(Ordering::SeqCst);
    let mut last = base.preflush_turn.lock().await;
    if base.preflushes.load(Ordering::SeqCst) != before {
        last.clone()?;
        return Ok(is_done());
    }
    base.wait_for_preflush().await;
    let r = match batch_for_log(base, lsn, true) {
        Some(cands) => write_batch(inner, cands).await,
        None => Ok(FlushReport::default()),
    };
    *last = r.as_ref().map(|_| ()).map_err(DbErr::clone);
    base.preflushes.fetch_add(1, Ordering::SeqCst);
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(shuttle_tests::TURN_KEPT) {
        std::mem::forget(last);
        return Ok(true);
    }
    drop(last);
    let has_written = r?.pages_written > 0;
    if !has_written && !is_done() {
        base.rt.sleep(Duration::from_millis(1)).await;
    }
    Ok(!has_written || is_done())
}

/// The batch of changed pages that evictions have passed, at most one for each
/// pool. Its end, whatever the reason, is the drop of this.
struct WritingPassed<B: PoolBackend>(InFlight<B>);

impl<B: PoolBackend> Drop for WritingPassed<B> {
    fn drop(&mut self) {
        self.0.0.base().writing_passed.store(false, Ordering::SeqCst);
    }
}

/// An eviction has passed the changed pages `passed`, because it found enough
/// clean ones. Those that nobody has used or changed since an eviction passed
/// them long before are written in the background, unless such a batch runs
/// already. Otherwise they would stay, and pages in use would go instead.
///
/// Not the first time, because many are only between two changes, and would
/// be written more often.
fn write_passed<B: PoolBackend>(inner: &Arc<B>, mut passed: Vec<DescId>) {
    let base = inner.base();
    let now = base.freed_clock.load(Ordering::Relaxed) + 1;
    // On the list, the next eviction passes the same pages again.
    let long = (base.size() / 2) as u64;
    #[cfg(test)]
    let long = if is_planted(Plant::PassedWrittenSoon) { 0 } else { long };
    passed.retain(|&b| {
        let at = &base.core.meta(b).passed_at;
        let first = at.load(Ordering::Relaxed);
        if first == 0 {
            at.store(now, Ordering::Relaxed);
        }
        first != 0 && now.saturating_sub(first) >= long
    });
    #[cfg(test)]
    if is_planted(Plant::PassedNotWritten) {
        return;
    }
    if passed.is_empty() {
        return;
    }
    let is_running = base.writing_passed.swap(true, Ordering::SeqCst);
    #[cfg(test)]
    let is_running = is_running && !is_planted(Plant::PassedWithoutLimit);
    if is_running {
        return;
    }
    let running = WritingPassed(InFlight::new(inner));
    // The shutdown sets this before it waits for the tasks.
    if base.shutdown.load(Ordering::SeqCst) {
        return;
    }
    base.rt.spawn(Box::pin(async move {
        let base = running.0.0.base();
        if let Err(e) = base.flush.write_batch(&base.core, &passed).await {
            warn!("passed pages: flush failed: {e}");
        }
    }));
}

async fn flush_all<B: PoolBackend>(inner: &Arc<B>) -> Result<(), DbErr> {
    let base = inner.base();
    let mut last_progress = Instant::now();
    loop {
        if base.flush.list.is_empty() {
            return Ok(());
        }
        let r = flush_list_up_to(inner, Lsn::MAX, usize::MAX).await?;
        if r.pages_written > 0 {
            last_progress = Instant::now();
        } else {
            if last_progress.elapsed() > base.cfg.alloc_wait {
                error!("flush_all: dirty pages stay latched");
                return Err(DbErr::Error);
            }
            base.rt.sleep(Duration::from_millis(1)).await;
        }
    }
}

/// The flusher is in a round, which a shutdown waits for, until this is
/// dropped.
struct FlusherBusy<'a>(&'a PoolBase);

impl<'a> FlusherBusy<'a> {
    fn new(base: &'a PoolBase) -> Self {
        base.flusher_busy.store(true, Ordering::SeqCst);
        Self(base)
    }
}

impl Drop for FlusherBusy<'_> {
    fn drop(&mut self) {
        self.0.flusher_busy.store(false, Ordering::SeqCst);
        self.0.flusher_idle.notify_waiters();
    }
}

/// Background flusher (3.6): keeps free frames above the low watermark
/// and dirty pages below `max_dirty_pct`. Holds only a `Weak`, so it never
/// keeps a dropped pool alive.
async fn flusher_loop<B: PoolBackend>(weak: Weak<B>) {
    let mut has_more = false;
    loop {
        if !has_more {
            let Some(inner) = weak.upgrade() else { return };
            let base = inner.base();
            if base.shutdown.load(Ordering::SeqCst) {
                return;
            }
            select! {
                _ = base.flusher_wake.notified() => {}
                _ = base.rt.sleep(base.cfg.flush_interval) => {}
            }
        }
        let Some(inner) = weak.upgrade() else { return };
        let base = inner.base();
        let _busy = FlusherBusy::new(base);
        if base.shutdown.load(Ordering::SeqCst) {
            return;
        }
        has_more = flusher_round(&inner).await;
    }
}

/// Frees `want` descriptors, or a few more or less, writing dirty pages if
/// there aren't enough clean ones. Otherwise [`write_passed`] looks at the
/// dirty ones. Returns how many it freed. It never waits for a latch. If dirty
/// pages can't be written, that is an error only if there are no clean ones in
/// the whole pool. Without `may_wait`, one clean page is enough.
pub(super) async fn evict_round<B: PoolBackend>(
    inner: &Arc<B>,
    want: usize,
    may_wait: bool,
) -> Result<usize, DbErr> {
    let (base, evictor) = (inner.base(), inner.evictor());
    let n = want.max(inner.evict_batch());
    let can_write = !base.flush.fil.has_failed();
    let Victims { mut clean, dirty } =
        evictor.victims(base, n, can_write, usize::MAX);
    // Looked at again right before the latch.
    let unused = |b: &DescId| evictor.still_victim(base, *b);
    let mut freed = inner.evict(clean.iter().copied().filter(unused));
    if freed >= want || freed > 0 && !may_wait {
        if can_write {
            write_passed(inner, dirty);
        }
    } else if !dirty.is_empty() {
        let written = if can_write {
            write_batch(inner, dirty.clone()).await
        } else {
            Err(DbErr::IoError)
        };
        match written {
            Ok(_) => freed += inner.evict(dirty.into_iter()),
            Err(e) => {
                if can_write && freed == 0 {
                    clean = evictor.victims(base, n, false, usize::MAX).clean;
                    freed = inner.evict(clean.iter().copied().filter(unused));
                }
                if clean.is_empty() {
                    return Err(e);
                }
            }
        }
    }
    base.count_evictions(freed);
    Ok(freed)
}

/// Returns whether there were too many dirty pages and it has written some of
/// them. Then the next round follows at once.
///
/// ref: srv/srv0srv.c `srv_master_thread` (`skip_sleep`).
async fn flusher_round<B: PoolBackend>(inner: &Arc<B>) -> bool {
    let base = inner.base();
    let low = base.cfg.low_watermark(base.size());
    let free = base.free_len();
    if free < low
        && let Err(e) = evict_round(inner, low - free, true).await
    {
        warn!("background flusher: eviction failed: {e}");
    }
    let dirty = base.flush.list.len();
    if dirty * 100 <= base.size() * base.core.tuning.max_dirty_pct() {
        return false;
    }
    match flush_list_up_to(inner, Lsn::MAX, base.cfg.flush_batch).await {
        Ok(r) => r.pages_written > 0,
        Err(e) => {
            warn!("background flusher: flush failed: {e}");
            false
        }
    }
}

// The explicit `impl Future + Send` signatures mirror the trait, so the
// `Send` bound of every future stays visible here.
#[allow(clippy::manual_async_fn)]
impl<B: PoolBackend> BufferPool for Pool<B> {
    fn get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'p>>, DbErr>> + Send + 'p
    {
        async move {
            let l = self.acquire(id, latch, mode).await?;
            let pool = &self.base().core;
            let how = Latched::Waited;
            let pool = PoolRef::Borrowed(pool);
            Ok(l.map(|l| Self::guard(pool, l, id, latch, how)))
        }
    }

    fn get_owned(
        &self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'static>>, DbErr>> + Send + '_
    {
        async move {
            let l = self.acquire(id, latch, mode).await?;
            Ok(l.map(|l| {
                let owner: Arc<dyn CoreOwner> = self.inner.clone();
                let how = Latched::Waited;
                Self::guard(PoolRef::Owned(owner), l, id, latch, how)
            }))
        }
    }

    fn create<'p>(
        &'p self,
        id: PageId,
    ) -> impl Future<Output = Result<PageWriteGuard<'p>, DbErr>> + Send + 'p
    {
        async move {
            let l = self.create_page(id).await?;
            Ok(PageWriteGuard::from_raw(RawGuard::new_at(
                PoolRef::Borrowed(&self.base().core),
                l.b,
                id,
                LatchMode::Exclusive,
                Latched::Created,
                l.word,
                l.frame,
            )))
        }
    }

    fn reserve<'p>(
        &'p self,
        n: usize,
        may_wait: bool,
    ) -> impl Future<Output = Result<FreeFrames<'p>, DbErr>> + Send + 'p {
        self.reserve_frames(n, may_wait)
    }

    fn try_new<'p>(
        &'p self,
        id: PageId,
        frames: &mut FreeFrames<'_>,
    ) -> Result<NewPage<'p>, Stop> {
        let fil = &self.base().flush.fil;
        fil.check_not_deleting(id.space_id)?;
        let space = fil.loaded(id.space_id).ok_or(DbErr::TablespaceDeleted)?;
        let x = LatchMode::Exclusive;
        let (l, is_fresh) = loop {
            self.inner.prepare(id)?;
            match self.try_latch_any(id, x, false) {
                Ok(l) => break (l, false),
                Err(Stop::Page(_)) => {}
                Err(Stop::PageInIo(_) | Stop::PageLatch(..)) => {
                    return Err(Stop::NewPage(id));
                }
                Err(stop) => return Err(stop),
            }
            let (b, zip) = self.try_alloc(space.zip_size(), frames)?;
            if let Some(new) = self.inner.publish(id, b, zip, false) {
                break (new.page, true);
            }
        };
        let pool = PoolRef::Borrowed(&self.base().core);
        // Its bytes say nothing about it, whether it was in the pool or not.
        let how = Latched::Created;
        let raw = RawGuard::new_at(pool, l.b, id, x, how, l.word, l.frame);
        Ok(NewPage {
            latched: Some(PageWriteGuard::from_raw(raw)),
            pool: &*self.inner,
            is_fresh,
        })
    }

    #[inline]
    fn try_get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
    ) -> Result<PageGuard<'p>, Stop> {
        #[cfg(all(test, target_os = "linux"))]
        if crate::tests::test0missing::says_missing(id) {
            return Err(Stop::Page(id));
        }
        let l = self.try_latch(id, latch, false)?;
        if latch.is_x() && self.is_damaged(l) {
            self.base().core.release_word(l.word, latch);
            return Err(Stop::Failed(DbErr::Corruption));
        }
        self.touch(l.b, false);
        let pool = PoolRef::Borrowed(&self.base().core);
        Ok(Self::guard(pool, l, id, latch, Latched::AtOnce))
    }

    fn wait_for_new(
        &self,
        id: PageId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            let latch = LatchMode::Exclusive;
            if let Some(l) = self.latch_resident(id, latch).await {
                self.base().core.release_word(l.word, latch);
            }
            Ok(())
        }
    }

    fn keep<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
        may_wait: bool,
    ) -> impl Future<Output = Result<KeptPage<'p>, DbErr>> + Send + 'p {
        async move {
            let core = &self.base().core;
            let mode = GetMode::Always;
            let l = self.wait_or_read(id, latch, mode, may_wait).await?;
            let l = l.ok_or(DbErr::Error)?;
            // The latch keeps the page here until it is pinned.
            let pin = Fix::new(core, l.b);
            core.release_word(l.word, latch);
            Ok(KeptPage { pin: Some(pin) })
        }
    }

    fn try_read<'p>(
        &'p self,
        id: PageId,
        has_waited: bool,
    ) -> Result<PageReadGuard<'p>, Stop> {
        #[cfg(all(test, target_os = "linux"))]
        if crate::tests::test0missing::says_missing(id) {
            return Err(Stop::Page(id));
        }
        let l = self.try_latch(id, LatchMode::Shared, has_waited)?;
        let core = PoolRef::Borrowed(&self.base().core);
        let mode = LatchMode::Shared;
        let how = Latched::AtOnce;
        let raw = RawGuard::new_at(core, l.b, id, mode, how, l.word, l.frame);
        Ok(PageReadGuard::from_raw(raw))
    }

    fn spin_for(
        &self,
        id: PageId,
        latch: LatchMode,
        has_waited: bool,
        end: std::time::Instant,
    ) -> bool {
        // Without a pin, the frame can get another page meanwhile. Then this
        // looks at the wrong latch until `end` at most, and the caller looks
        // for its page again.
        let Some(Found { page, pin: _pin }) = self.inner.lookup(id) else {
            return true;
        };
        loop {
            if page.word.looks_free(latch, has_waited) {
                return true;
            }
            if cfg!(innodb_shuttle) || std::time::Instant::now() >= end {
                return false;
            }
            for _ in 0..20 {
                std::hint::spin_loop();
            }
        }
    }

    fn used(&self, g: &PageReadGuard<'_>, for_rows: bool) {
        let core = &self.base().core;
        assert!(std::ptr::eq(g.core(), core), "used: guard of another pool");
        Counters::inc(&core.counters.mine().read_requests);
        self.accessed(g.page_id(), g.desc(), for_rows);
    }

    fn peek(&self, id: PageId) -> bool {
        self.inner.peek(id)
    }

    fn prefetch(&self, ids: &[PageId]) {
        self.read_in_background(ids, false);
    }

    fn read_ahead_limit(&self) -> usize {
        self.base().scan_window()
    }

    fn now_ms(&self) -> u32 {
        self.base().core.now_ms()
    }

    fn has_budgets(&self) -> bool {
        self.base().budgets.is_some()
    }

    fn is_large(&self, n_leaves: usize) -> bool {
        super::scan::is_large(self.base(), n_leaves)
    }

    fn begin_scan(&self, n_leaves: usize) -> Option<ScanPages> {
        super::scan::begin(&self.inner, n_leaves)
    }

    fn read_ahead<'p>(
        &'p self,
        ids: Vec<PageId>,
        scan: Option<&'p ScanPages>,
    ) -> impl Future<Output = ReadsStarted> + Send + 'p {
        async move {
            // It may wait for frames, which others can only give back if they
            // get their latches.
            self.base().core.debug_assert_none_held();
            let pool = InFlight::new(&self.inner);
            start_reads(&pool.0, &ids, true, scan).await
        }
    }

    fn set_read_hook(&self, hook: Option<Arc<dyn ReadHook>>) {
        self.base().core.set_read_hook(hook);
    }

    #[inline]
    fn note_modifications(
        &self,
        pages: &mut dyn Iterator<Item = &mut PageWriteGuard<'_>>,
        start: Lsn,
        end: Lsn,
    ) {
        let PoolBase { core, flush, .. } = self.base();
        debug_assert!(start <= end);
        let pages = pages.map(|g| {
            assert!(
                std::ptr::eq(g.core(), core),
                "note_modifications: guard of another pool"
            );
            let f = g.bytes_mut_internal();
            set!(Unlogged(f), FilHeader, lsn, end);
            g.clear_dirty();
            g.desc()
        });
        flush.list.note(core, pages, start, end);
    }

    fn modify_clock_inc(&self, g: &PageWriteGuard<'_>) {
        g.meta().modify_clock.fetch_add(1, Ordering::AcqRel);
    }

    fn oldest_modification(&self) -> Option<Lsn> {
        self.base().flush.list.oldest()
    }

    fn flush_list_up_to(
        &self,
        lsn: Lsn,
        max_pages: usize,
    ) -> impl Future<Output = Result<FlushReport, DbErr>> + Send + '_ {
        flush_list_up_to(&self.inner, lsn, max_pages)
    }

    fn preflush(
        &self,
        lsn: Lsn,
        sync: bool,
    ) -> impl Future<Output = Result<bool, DbErr>> + Send + '_ {
        async move {
            if !sync {
                return start_preflush(&self.inner, lsn).map(|()| true);
            }
            // "Everything" can take long under load, so nobody waits for it.
            if lsn != Lsn::MAX {
                return preflush_in_turn(&self.inner, lsn).await;
            }
            let base = self.base();
            base.wait_for_preflush().await;
            let r = flush_list_up_to(&self.inner, lsn, usize::MAX).await?;
            if r.pages_written == 0
                && base.flush.list.oldest().is_some_and(|o| o < lsn)
            {
                base.rt.sleep(Duration::from_millis(1)).await;
            }
            Ok(true)
        }
    }

    fn ensure_free(
        &self,
        n: usize,
    ) -> impl Future<Output = Result<usize, DbErr>> + Send + '_ {
        async move {
            let _wanted = self.base().want(n);
            self.make_free(n, true).await
        }
    }

    fn flush_all(
        &self,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        flush_all(&self.inner)
    }

    fn fil(&self) -> &Arc<Fil> {
        &self.base().flush.fil
    }

    fn space_added(
        &self,
        space: SpaceId,
        size_pages: u32,
    ) -> Result<(), DbErr> {
        self.inner.space_sized(space, size_pages)
    }

    fn space_extended(
        &self,
        space: SpaceId,
        new_size_pages: u32,
    ) -> Result<(), DbErr> {
        self.inner.space_sized(space, new_size_pages)
    }

    fn drop_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            let base = self.base();
            loop {
                for id in base.pages_of(space) {
                    let x = LatchMode::Exclusive;
                    while let Some(l) = self.latch_resident(id, x).await {
                        let b = l.b;
                        // It gives the latch back if something panics.
                        let g = PageWriteGuard::from_raw(RawGuard::new_at(
                            PoolRef::Borrowed(&base.core),
                            b,
                            id,
                            x,
                            Latched::Waited,
                            l.word,
                            l.frame,
                        ));
                        // A write copied before our X may still be in flight.
                        // Wait for it without the latch.
                        let written =
                            base.core.meta(b).has_flag(F_BEING_WRITTEN);
                        #[cfg(all(test, innodb_shuttle))]
                        let written = written
                            && !bug_is_planted(shuttle_tests::DROP_WRITTEN);
                        #[cfg(test)]
                        let written =
                            written && !is_planted(Plant::DropDuringWrite);
                        if written {
                            drop(g);
                            base.rt.sleep(Duration::from_millis(1)).await;
                            continue;
                        }
                        base.flush.list.discard(&base.core, b);
                        base.core.end_read_ahead(b);
                        g.into_latch();
                        self.inner.discard(b);
                        Counters::inc(&base.core.counters.mine().evicted);
                        break;
                    }
                }
                if self.inner.space_dropped(space) {
                    return Ok(());
                }
                yield_now().await;
            }
        }
    }

    fn space_zip_size(&self, space: SpaceId) -> Option<usize> {
        self.base().flush.fil.space_zip_size(space)
    }

    fn set_lru_old_blocks_pct(&self, old_pct: usize) -> usize {
        let (ratio, pct) = old_ratio_for_pct(old_pct);
        let tuning = &self.base().core.tuning;
        tuning.lru_old_ratio.store(ratio, Ordering::Relaxed);
        self.inner.evictor().set_old_ratio(ratio);
        pct
    }

    fn set_lru_block_access_recency(&self, ms: u32) {
        let tuning = &self.base().core.tuning;
        tuning.lru_old_threshold_ms.store(ms, Ordering::Relaxed);
    }

    fn set_max_dirty_pages_pct(&self, pct: usize) {
        let base = self.base();
        base.core.tuning.max_dirty_pct.store(pct, Ordering::Relaxed);
        base.flusher_wake.notify_one();
    }

    fn resize_limits(&self) -> Result<RangeInclusive<usize>, ResizeError> {
        let PoolBase { core, cfg, .. } = self.base();
        // A pool that was smaller from the start can keep its size.
        let min = cfg.min_frames.max(MIN_PAGES).min(cfg.n_frames);
        if B::RESIZES {
            Ok(min..=core.len())
        } else {
            Err(ResizeError::NotSupported)
        }
    }

    fn resize(
        &self,
        n_pages: usize,
    ) -> impl Future<Output = Result<(), ResizeError>> + Send + '_ {
        async move {
            let limits = self.resize_limits()?;
            self.resize_within(n_pages, limits).await
        }
    }

    fn stats(&self) -> BufPoolStats {
        let PoolBase { core, flush, .. } = self.base();
        let sum = |get: fn(&Counters) -> &AtomicU64| {
            core.counters.sum(|c| get(c).load(Ordering::Relaxed))
        };
        let (size, free, taken) = {
            let (_t, d) = self.base().descs();
            (self.base().size(), d.n_free(), d.n_taken())
        };
        let chunks = core.buddy_chunks();
        BufPoolStats {
            pages_total: size,
            pages_free: free,
            zip_chunks: chunks,
            // A descriptor may turn into a chunk between the two reads.
            pages_data: size.saturating_sub(free + taken + chunks),
            pages_dirty: flush.list.len(),
            read_requests: sum(|c| &c.read_requests),
            reads: sum(|c| &c.reads),
            pages_created: sum(|c| &c.created),
            pages_written: sum(|c| &c.written),
            pages_evicted: sum(|c| &c.evicted),
            waited_for_free: sum(|c| &c.waited_for_free),
            dblwr_pages_written: sum(|c| &c.dblwr_pages),
            dblwr_writes: sum(|c| &c.dblwr_writes),
            read_errors: sum(|c| &c.read_errors),
            read_ahead_pages: sum(|c| &c.read_ahead),
            read_ahead_evicted: sum(|c| &c.read_ahead_evicted),
            pages_made_young: sum(|c| &c.made_young),
            pages_not_made_young: sum(|c| &c.not_made_young),
        }
    }

    fn wait_io_idle(&self) -> impl Future<Output = ()> + Send + '_ {
        self.base().wait_in_flight()
    }

    fn debug_check_quiescent(&self) {
        let base = self.base();
        let core = &base.core;
        assert_eq!(core.lot.waiter_count(), 0, "parked waiters remain");
        assert_eq!(
            base.in_flight.load(Ordering::Acquire),
            0,
            "reads or writes in flight"
        );
        assert_eq!(
            core.debug_held_count(),
            0,
            "latches still recorded as held"
        );
        for b in 0..core.len() as DescId {
            let m = core.meta(b);
            assert!(
                !m.has_flag(F_BEING_WRITTEN | F_READ_IN),
                "desc {b} in I/O"
            );
            assert_eq!(m.fix.load(Ordering::Acquire), 0, "desc {b} fixed");
        }
        let resident = (0..core.len() as DescId)
            .filter(|&b| core.meta(b).page_id().is_some())
            .count();
        assert!(!core.has_empty_buddy_chunk(), "a chunk without blocks");
        let unused_ahead = (0..core.len() as DescId)
            .filter(|&b| core.meta(b).has_flag(F_READ_AHEAD))
            .count();
        let counted = core.unused_ahead.load(Ordering::Relaxed);
        assert_eq!(counted, unused_ahead, "pages read ahead and not used");
        let used = resident + core.buddy_chunks();
        base.descs().1.check_quiescent(used, base.size(), core);
        base.check_budgets();
        self.inner.evictor().check_quiescent(base);
        self.inner.check_quiescent();
    }

    fn shutdown(
        &self,
        mode: ShutdownFlush,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            let base = self.base();
            base.stop_flusher().await;
            base.wait_in_flight().await;
            if mode == ShutdownFlush::Normal {
                flush_all(&self.inner).await?;
            }
            Ok(())
        }
    }
}
