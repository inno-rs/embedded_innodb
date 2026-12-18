//! `BufPool`: the concrete pool type used by upper layers (design 2.1,
//! D1). It implements [`BufferPool`] by matching on the implementation;
//! the hit path costs one predictable branch. `VmPool` joins in P7.

use std::future::Future;

use super::{
    api::{
        BufPoolStats, BufferPool, FlushReport, GetMode, LatchMode,
        ShutdownFlush,
    },
    guard::{PageGuard, PageWriteGuard},
    hash::HashPool,
};
use crate::innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId};

/// The buffer pool, by implementation.
#[derive(Debug)]
pub enum BufPool {
    /// The classic hash-table pool (default everywhere).
    Hash(HashPool),
}

impl From<HashPool> for BufPool {
    fn from(p: HashPool) -> Self {
        BufPool::Hash(p)
    }
}

impl BufPool {
    /// The data files the pool reads and writes.
    pub fn fil(&self) -> &std::sync::Arc<crate::fil::fil0fil::Fil> {
        match self {
            BufPool::Hash(p) => p.fil(),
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
        }
    }

    fn peek(&self, id: PageId) -> bool {
        match self {
            BufPool::Hash(p) => p.peek(id),
        }
    }

    fn prefetch(&self, ids: &[PageId]) {
        match self {
            BufPool::Hash(p) => p.prefetch(ids),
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
        }
    }

    fn modify_clock_inc(&self, g: &PageWriteGuard<'_>) {
        match self {
            BufPool::Hash(p) => p.modify_clock_inc(g),
        }
    }

    fn oldest_modification(&self) -> Option<Lsn> {
        match self {
            BufPool::Hash(p) => p.oldest_modification(),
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
            }
        }
    }

    fn flush_all(
        &self,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            match self {
                BufPool::Hash(p) => p.flush_all().await,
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
        }
    }

    fn space_extended(
        &self,
        space: SpaceId,
        new_size_pages: u32,
    ) -> Result<(), DbErr> {
        match self {
            BufPool::Hash(p) => p.space_extended(space, new_size_pages),
        }
    }

    fn drop_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            match self {
                BufPool::Hash(p) => p.drop_space(space).await,
            }
        }
    }

    fn stats(&self) -> BufPoolStats {
        match self {
            BufPool::Hash(p) => p.stats(),
        }
    }

    fn shutdown(
        &self,
        mode: ShutdownFlush,
    ) -> impl Future<Output = Result<(), DbErr>> + Send + '_ {
        async move {
            match self {
                BufPool::Hash(p) => p.shutdown(mode).await,
            }
        }
    }
}
