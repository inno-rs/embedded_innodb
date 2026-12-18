//! `BufPool`: the concrete pool type used by upper layers (design 2.1,
//! D1). It implements [`BufferPool`] by matching on the implementation;
//! the hit path costs one predictable branch.

use std::future::Future;

use super::{
    api::{
        BufPoolConfig, BufPoolStats, BufferPool, FlushReport, GetMode,
        LatchMode, PoolImpl, ShutdownFlush,
    },
    guard::{PageGuard, PageWriteGuard},
    hash::{HashPool, PoolDeps},
    vm::VmPool,
};
use crate::innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId};

/// The buffer pool, by implementation.
#[derive(Debug)]
pub enum BufPool {
    /// The classic hash-table pool (default everywhere).
    Hash(HashPool),
    /// The vmcache pool (P7; opt-in through `PoolImpl::VmCache`).
    Vm(VmPool),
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
    /// Build the implementation selected by `cfg.pool_impl` (design 7.4):
    /// `Auto` is `HashPool` until the `VmPool` gates pass; `VmCache` falls
    /// back to `HashPool`, with a warning, when the host cannot run it (VM
    /// page larger than 16 KiB, address-space reservation refused).
    pub fn new(cfg: BufPoolConfig, deps: PoolDeps) -> Result<Self, DbErr> {
        match cfg.pool_impl {
            PoolImpl::Hash | PoolImpl::Auto => {
                Ok(BufPool::Hash(HashPool::new(cfg, deps)?))
            }
            PoolImpl::VmCache => {
                match VmPool::new(cfg.clone(), deps.clone()) {
                    Ok(p) => Ok(BufPool::Vm(p)),
                    Err(e) => {
                        tracing::warn!(
                            "vmcache buffer pool unavailable ({e}); \
                             falling back to the hash pool"
                        );
                        Ok(BufPool::Hash(HashPool::new(cfg, deps)?))
                    }
                }
            }
        }
    }

    /// True for the vmcache implementation.
    pub fn is_vm(&self) -> bool {
        matches!(self, BufPool::Vm(_))
    }

    /// The data files the pool reads and writes.
    pub fn fil(&self) -> &std::sync::Arc<crate::fil::fil0fil::Fil> {
        match self {
            BufPool::Hash(p) => p.fil(),
            BufPool::Vm(p) => p.fil(),
        }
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
        async move {
            match self {
                BufPool::Hash(p) => p.get(id, latch, mode).await,
                BufPool::Vm(p) => p.get(id, latch, mode).await,
            }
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
            match self {
                BufPool::Hash(p) => p.get_owned(id, latch, mode).await,
                BufPool::Vm(p) => p.get_owned(id, latch, mode).await,
            }
        }
    }

    fn create<'p>(
        &'p self,
        id: PageId,
    ) -> impl Future<Output = Result<PageWriteGuard<'p>, DbErr>> + Send + 'p
    {
        async move {
            match self {
                BufPool::Hash(p) => p.create(id).await,
                BufPool::Vm(p) => p.create(id).await,
            }
        }
    }

    fn try_get<'p>(
        &'p self,
        id: PageId,
        latch: LatchMode,
    ) -> Option<PageGuard<'p>> {
        match self {
            BufPool::Hash(p) => p.try_get(id, latch),
            BufPool::Vm(p) => p.try_get(id, latch),
        }
    }

    fn peek(&self, id: PageId) -> bool {
        match self {
            BufPool::Hash(p) => p.peek(id),
            BufPool::Vm(p) => p.peek(id),
        }
    }

    fn prefetch(&self, ids: &[PageId]) {
        match self {
            BufPool::Hash(p) => p.prefetch(ids),
            BufPool::Vm(p) => p.prefetch(ids),
        }
    }

    fn note_modification(
        &self,
        g: &mut PageWriteGuard<'_>,
        start: Lsn,
        end: Lsn,
    ) {
        match self {
            BufPool::Hash(p) => p.note_modification(g, start, end),
            BufPool::Vm(p) => p.note_modification(g, start, end),
        }
    }

    fn modify_clock_inc(&self, g: &PageWriteGuard<'_>) {
        match self {
            BufPool::Hash(p) => p.modify_clock_inc(g),
            BufPool::Vm(p) => p.modify_clock_inc(g),
        }
    }

    fn oldest_modification(&self) -> Option<Lsn> {
        match self {
            BufPool::Hash(p) => p.oldest_modification(),
            BufPool::Vm(p) => p.oldest_modification(),
        }
    }

    fn flush_list_up_to(
        &self,
        lsn: Lsn,
        max_pages: usize,
    ) -> impl Future<Output = Result<FlushReport, DbErr>> + Send + '_ {
        async move {
            match self {
                BufPool::Hash(p) => p.flush_list_up_to(lsn, max_pages).await,
                BufPool::Vm(p) => p.flush_list_up_to(lsn, max_pages).await,
            }
        }
    }

    fn ensure_free(
        &self,
        n: usize,
    ) -> impl Future<Output = Result<usize, DbErr>> + Send + '_ {
        async move {
            match self {
                BufPool::Hash(p) => p.ensure_free(n).await,
                BufPool::Vm(p) => p.ensure_free(n).await,
            }
        }
    }

    fn flush_all(
        &self,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            match self {
                BufPool::Hash(p) => p.flush_all().await,
                BufPool::Vm(p) => p.flush_all().await,
            }
        }
    }

    fn space_added(
        &self,
        space: SpaceId,
        size_pages: u32,
    ) -> Result<(), DbErr> {
        match self {
            BufPool::Hash(p) => p.space_added(space, size_pages),
            BufPool::Vm(p) => p.space_added(space, size_pages),
        }
    }

    fn space_extended(
        &self,
        space: SpaceId,
        new_size_pages: u32,
    ) -> Result<(), DbErr> {
        match self {
            BufPool::Hash(p) => p.space_extended(space, new_size_pages),
            BufPool::Vm(p) => p.space_extended(space, new_size_pages),
        }
    }

    fn drop_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            match self {
                BufPool::Hash(p) => p.drop_space(space).await,
                BufPool::Vm(p) => p.drop_space(space).await,
            }
        }
    }

    fn stats(&self) -> BufPoolStats {
        match self {
            BufPool::Hash(p) => p.stats(),
            BufPool::Vm(p) => p.stats(),
        }
    }

    fn shutdown(
        &self,
        mode: ShutdownFlush,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            match self {
                BufPool::Hash(p) => p.shutdown(mode).await,
                BufPool::Vm(p) => p.shutdown(mode).await,
            }
        }
    }
}
