//! `BufPool`: the concrete pool type used by upper layers (design 2.1,
//! D1). It implements [`BufferPool`] by matching on the implementation;
//! the hit path costs one predictable branch.

use std::{
    fmt::Debug,
    future::Future,
    ops::RangeInclusive,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use super::{
    api::{
        BufPoolConfig, BufPoolStats, BufferPool, Eviction, FlushReport,
        GetMode, LatchMode, PoolImpl, ReadsStarted, ResizeError,
        ShutdownFlush,
    },
    array::{ArrayClockPool, ArrayPool},
    backend::{FreeFrames, KeptPage, NewPage, PoolDeps},
    core::ReadHook,
    dynamic::CustomPool,
    guard::{PageGuard, PageReadGuard, PageWriteGuard},
    hash::{HashClockPool, HashPool},
    scan::ScanPages,
    vm::{VmLruPool, VmPool},
};
use crate::{
    fil::fil0fil::Fil,
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId},
    mtr::mtr0stop::Stop,
};

/// The future of one implementation's method, chosen by the match in the
/// `BufPool` method. Polling forwards to the variant, so dispatch costs one
/// branch per poll and no extra async state machine around the inner
/// future (measured in `benches/buf_pool.rs`, design 2.1 / Q2).
enum Either<A, B, C, D, E, F, G> {
    Hash(A),
    HashClock(B),
    Vm(C),
    VmLru(D),
    Array(E),
    ArrayClock(F),
    Custom(G),
}

impl<A, B, C, D, E, F, G> Future for Either<A, B, C, D, E, F, G>
where
    A: Future,
    B: Future<Output = A::Output>,
    C: Future<Output = A::Output>,
    D: Future<Output = A::Output>,
    E: Future<Output = A::Output>,
    F: Future<Output = A::Output>,
    G: Future<Output = A::Output>,
{
    type Output = A::Output;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<A::Output> {
        // SAFETY: structural pinning: the variant's future is never moved
        // out of `self` and `Either` has no `Drop` or `Unpin` impl of its
        // own that could move it.
        unsafe {
            match self.get_unchecked_mut() {
                Either::Hash(f) => Pin::new_unchecked(f).poll(cx),
                Either::HashClock(f) => Pin::new_unchecked(f).poll(cx),
                Either::Vm(f) => Pin::new_unchecked(f).poll(cx),
                Either::VmLru(f) => Pin::new_unchecked(f).poll(cx),
                Either::Array(f) => Pin::new_unchecked(f).poll(cx),
                Either::ArrayClock(f) => Pin::new_unchecked(f).poll(cx),
                Either::Custom(f) => Pin::new_unchecked(f).poll(cx),
            }
        }
    }
}

/// The buffer pool, by implementation.
#[derive(Debug)]
pub enum BufPool {
    /// The classic hash-table pool (default everywhere).
    Hash(HashPool),
    /// The hash-table pool with `Eviction::Clock`.
    HashClock(HashClockPool),
    /// The vmcache pool (P7; opt-in through `PoolImpl::VmCache`).
    Vm(VmPool),
    /// The vmcache pool with `Eviction::Lru`.
    VmLru(VmLruPool),
    /// The pool with array translation (`PoolImpl::Array`).
    Array(ArrayPool),
    /// The pool with array translation and `Eviction::Clock`.
    ArrayClock(ArrayClockPool),
    /// Any other pool ([`BufPool::custom`]).
    Custom(CustomPool),
}

/// Evaluates `$e` with `$p` bound to the implementation.
macro_rules! each {
    ($pool:expr, $p:ident => $e:expr) => {
        match $pool {
            BufPool::Hash($p) => $e,
            BufPool::HashClock($p) => $e,
            BufPool::Vm($p) => $e,
            BufPool::VmLru($p) => $e,
            BufPool::Array($p) => $e,
            BufPool::ArrayClock($p) => $e,
            BufPool::Custom($p) => $e,
        }
    };
}

impl From<VmPool> for BufPool {
    fn from(p: VmPool) -> Self {
        BufPool::Vm(p)
    }
}

impl From<HashPool> for BufPool {
    fn from(p: HashPool) -> Self {
        BufPool::Hash(p)
    }
}

impl BufPool {
    /// How many scans have a budget.
    #[cfg(test)]
    pub(crate) fn n_budgets(&self) -> usize {
        use super::backend::PoolBackend;
        match self {
            BufPool::Hash(p) => p.inner.base().n_budgets(),
            BufPool::Vm(p) => p.inner.base().n_budgets(),
            BufPool::Array(p) => p.inner.base().n_budgets(),
            _ => panic!("another pool: {self:?}"),
        }
    }

    /// Tests: resizes the vmcache pool also to less than its `min_frames`.
    #[cfg(test)]
    pub(crate) async fn resize_to_few(
        &self,
        n_pages: usize,
    ) -> Result<(), ResizeError> {
        let BufPool::Vm(p) = self else { panic!("another pool: {self:?}") };
        let max = *p.resize_limits()?.end();
        p.resize_within(n_pages, super::resize::MIN_PAGES..=max).await
    }

    /// Build the pool selected by `cfg.pool_impl` and `cfg.eviction`
    /// (design 7.4): `Auto` is `HashPool` until the `VmPool` gates pass;
    /// `VmCache` falls back to the hash table, with a warning, when the
    /// host cannot run it (VM page larger than 16 KiB, address-space
    /// reservation refused).
    pub fn new(cfg: BufPoolConfig, deps: PoolDeps) -> Result<Self, DbErr> {
        match cfg.pool_impl {
            PoolImpl::Hash | PoolImpl::Auto => Self::new_hash(cfg, deps),
            PoolImpl::VmCache => {
                let (c, d) = (cfg.clone(), deps.clone());
                let vm = match cfg.eviction {
                    Eviction::Auto | Eviction::Clock => {
                        VmPool::new(c, d).map(BufPool::Vm)
                    }
                    Eviction::Lru => VmLruPool::new(c, d).map(BufPool::VmLru),
                };
                vm.or_else(|e| {
                    tracing::warn!(
                        "vmcache buffer pool unavailable ({e}); \
                         falling back to the hash pool"
                    );
                    Self::new_hash(cfg, deps)
                })
            }
            PoolImpl::Array => Ok(match cfg.eviction {
                Eviction::Auto | Eviction::Lru => {
                    BufPool::Array(ArrayPool::new(cfg, deps)?)
                }
                Eviction::Clock => {
                    BufPool::ArrayClock(ArrayClockPool::new(cfg, deps)?)
                }
            }),
            PoolImpl::Custom(b) => (b.build)(cfg, deps),
        }
    }

    fn new_hash(cfg: BufPoolConfig, deps: PoolDeps) -> Result<Self, DbErr> {
        Ok(match cfg.eviction {
            Eviction::Auto | Eviction::Lru => {
                BufPool::Hash(HashPool::new(cfg, deps)?)
            }
            Eviction::Clock => {
                BufPool::HashClock(HashClockPool::new(cfg, deps)?)
            }
        })
    }

    /// True for the vmcache implementation.
    pub fn is_vm(&self) -> bool {
        matches!(self, BufPool::Vm(_) | BufPool::VmLru(_))
    }

    /// Any pool. It is called through a pointer, and each asynchronous
    /// call allocates.
    pub fn custom(pool: impl BufferPool + Debug) -> Self {
        BufPool::Custom(CustomPool::new(pool))
    }
}

// The explicit `impl Future + Send` signatures mirror the trait, so the
// `Send` bound of every future stays visible here.
#[allow(clippy::manual_async_fn)]
impl BufferPool for BufPool {
    fn get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'p>>, DbErr>> + Send + 'p
    {
        match self {
            BufPool::Hash(p) => Either::Hash(p.get(id, latch, mode)),
            BufPool::HashClock(p) => Either::HashClock(p.get(id, latch, mode)),
            BufPool::Vm(p) => Either::Vm(p.get(id, latch, mode)),
            BufPool::VmLru(p) => Either::VmLru(p.get(id, latch, mode)),
            BufPool::Array(p) => Either::Array(p.get(id, latch, mode)),
            BufPool::ArrayClock(p) => {
                Either::ArrayClock(p.get(id, latch, mode))
            }
            BufPool::Custom(p) => Either::Custom(p.get(id, latch, mode)),
        }
    }

    fn get_owned(
        &self,
        id: PageId,
        latch: LatchMode,
        mode: GetMode,
    ) -> impl Future<Output = Result<Option<PageGuard<'static>>, DbErr>> + Send + '_
    {
        async move { each!(self, p => p.get_owned(id, latch, mode).await) }
    }

    fn create<'p>(
        &'p self,
        id: PageId,
    ) -> impl Future<Output = Result<PageWriteGuard<'p>, DbErr>> + Send + 'p
    {
        async move { each!(self, p => p.create(id).await) }
    }

    fn wait_for_new(
        &self,
        id: PageId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move { each!(self, p => p.wait_for_new(id).await) }
    }

    fn keep<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
        may_wait: bool,
    ) -> impl Future<Output = Result<KeptPage<'p>, DbErr>> + Send + 'p {
        async move { each!(self, p => p.keep(id, latch, may_wait).await) }
    }

    fn try_new<'p>(
        &'p self,
        id: PageId,
        frames: &mut FreeFrames<'_>,
    ) -> Result<NewPage<'p>, Stop> {
        each!(self, p => p.try_new(id, frames))
    }

    fn reserve<'p>(
        &'p self,
        n: usize,
        may_wait: bool,
    ) -> impl Future<Output = Result<FreeFrames<'p>, DbErr>> + Send + 'p {
        async move { each!(self, p => p.reserve(n, may_wait).await) }
    }

    #[inline]
    fn try_get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
    ) -> Result<PageGuard<'p>, Stop> {
        each!(self, p => p.try_get(id, latch))
    }

    fn try_read<'p>(
        &'p self,
        id: PageId,
        has_waited: bool,
    ) -> Result<PageReadGuard<'p>, Stop> {
        each!(self, p => p.try_read(id, has_waited))
    }

    fn spin_for(
        &self,
        id: PageId,
        latch: LatchMode,
        has_waited: bool,
        end: std::time::Instant,
    ) -> bool {
        each!(self, p => p.spin_for(id, latch, has_waited, end))
    }

    fn used(&self, g: &PageReadGuard<'_>, for_rows: bool) {
        each!(self, p => p.used(g, for_rows))
    }

    fn peek(&self, id: PageId) -> bool {
        each!(self, p => p.peek(id))
    }

    fn prefetch(&self, ids: &[PageId]) {
        each!(self, p => p.prefetch(ids))
    }

    fn read_ahead_limit(&self) -> usize {
        each!(self, p => p.read_ahead_limit())
    }

    fn now_ms(&self) -> u32 {
        each!(self, p => p.now_ms())
    }

    fn read_ahead<'p>(
        &'p self,
        ids: Vec<PageId>,
        scan: Option<&'p ScanPages>,
    ) -> impl Future<Output = ReadsStarted> + Send + 'p {
        async move { each!(self, p => p.read_ahead(ids, scan).await) }
    }

    fn has_budgets(&self) -> bool {
        each!(self, p => p.has_budgets())
    }

    fn is_large(&self, n_leaves: usize) -> bool {
        each!(self, p => p.is_large(n_leaves))
    }

    fn begin_scan(&self, n_leaves: usize) -> Option<ScanPages> {
        each!(self, p => p.begin_scan(n_leaves))
    }

    fn set_read_hook(&self, hook: Option<Arc<dyn ReadHook>>) {
        each!(self, p => p.set_read_hook(hook))
    }

    #[inline]
    fn note_modifications(
        &self,
        pages: &mut dyn Iterator<Item = &mut PageWriteGuard<'_>>,
        start: Lsn,
        end: Lsn,
    ) {
        each!(self, p => p.note_modifications(pages, start, end))
    }

    fn modify_clock_inc(&self, g: &PageWriteGuard<'_>) {
        each!(self, p => p.modify_clock_inc(g))
    }

    fn oldest_modification(&self) -> Option<Lsn> {
        each!(self, p => p.oldest_modification())
    }

    fn flush_list_up_to(
        &self,
        lsn: Lsn,
        max_pages: usize,
    ) -> impl Future<Output = Result<FlushReport, DbErr>> + Send + '_ {
        async move { each!(self, p => p.flush_list_up_to(lsn, max_pages).await) }
    }

    fn preflush(
        &self,
        lsn: Lsn,
        sync: bool,
    ) -> impl Future<Output = Result<bool, DbErr>> + Send + '_ {
        async move { each!(self, p => p.preflush(lsn, sync).await) }
    }

    fn ensure_free(
        &self,
        n: usize,
    ) -> impl Future<Output = Result<usize, DbErr>> + Send + '_ {
        async move { each!(self, p => p.ensure_free(n).await) }
    }

    fn flush_all(
        &self,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move { each!(self, p => p.flush_all().await) }
    }

    fn fil(&self) -> &Arc<Fil> {
        each!(self, p => p.fil())
    }

    fn space_added(
        &self,
        space: SpaceId,
        size_pages: u32,
    ) -> Result<(), DbErr> {
        each!(self, p => p.space_added(space, size_pages))
    }

    fn space_extended(
        &self,
        space: SpaceId,
        new_size_pages: u32,
    ) -> Result<(), DbErr> {
        each!(self, p => p.space_extended(space, new_size_pages))
    }

    fn drop_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move { each!(self, p => p.drop_space(space).await) }
    }

    fn space_zip_size(&self, space: SpaceId) -> Option<usize> {
        each!(self, p => p.space_zip_size(space))
    }

    fn set_lru_old_blocks_pct(&self, old_pct: usize) -> usize {
        each!(self, p => p.set_lru_old_blocks_pct(old_pct))
    }

    fn set_lru_block_access_recency(&self, ms: u32) {
        each!(self, p => p.set_lru_block_access_recency(ms))
    }

    fn set_max_dirty_pages_pct(&self, pct: usize) {
        each!(self, p => p.set_max_dirty_pages_pct(pct))
    }

    fn resize_limits(&self) -> Result<RangeInclusive<usize>, ResizeError> {
        each!(self, p => p.resize_limits())
    }

    fn resize(
        &self,
        n_pages: usize,
    ) -> impl Future<Output = Result<(), ResizeError>> + Send + '_ {
        async move { each!(self, p => p.resize(n_pages).await) }
    }

    fn wait_io_idle(&self) -> impl Future<Output = ()> + Send + '_ {
        async move { each!(self, p => p.wait_io_idle().await) }
    }

    fn debug_check_quiescent(&self) {
        each!(self, p => p.debug_check_quiescent())
    }

    fn stats(&self) -> BufPoolStats {
        each!(self, p => p.stats())
    }

    fn shutdown(
        &self,
        mode: ShutdownFlush,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move { each!(self, p => p.shutdown(mode).await) }
    }
}
