//! [`CustomPool`]: any [`BufferPool`] behind a pointer, so that the engine
//! runs with pools it doesn't know.
//!
//! Each asynchronous call allocates its future. The built-in pools don't
//! go through here ([`BufPool`](super::BufPool) has a variant for each).

use std::{fmt::Debug, future::Future, ops::RangeInclusive, sync::Arc};

use super::{
    api::{
        BufPoolStats, BufferPool, FlushReport, GetMode, LatchMode,
        ReadsStarted, ResizeError, ShutdownFlush,
    },
    backend::{FreeFrames, KeptPage, NewPage},
    core::ReadHook,
    guard::{PageGuard, PageReadGuard, PageWriteGuard},
    runtime::BoxFuture,
    scan::ScanPages,
};
use crate::{
    fil::fil0fil::Fil,
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId},
    mtr::mtr0stop::Stop,
};

/// Declares the object-safe twin of [`BufferPool`], its implementation for
/// every pool, and [`BufferPool`] for [`CustomPool`] on top of it.
macro_rules! dynamic_pool {
    (
        async { $(
            fn $a:ident / $da:ident<$p:lifetime>(
                $($x:ident: $xt:ty),*
            ) -> $r:ty;
        )* }
        sync { $(
            fn $s:ident / $ds:ident<$q:lifetime>(
                $($y:ident: $yt:ty),*
            ) -> $t:ty;
        )* }
    ) => {
        trait DynPool: Debug + Send + Sync + 'static {
            $( fn $da<$p>(&$p self, $($x: $xt),*) -> BoxFuture<$p, $r>; )*
            $( fn $ds<$q>(&$q self, $($y: $yt),*) -> $t; )*
        }

        impl<P: BufferPool + Debug> DynPool for P {
            $( fn $da<$p>(&$p self, $($x: $xt),*) -> BoxFuture<$p, $r> {
                Box::pin(BufferPool::$a(self, $($x),*))
            } )*
            $( fn $ds<$q>(&$q self, $($y: $yt),*) -> $t {
                BufferPool::$s(self, $($y),*)
            } )*
        }

        impl BufferPool for CustomPool {
            $( fn $a<$p>(
                &$p self,
                $($x: $xt),*
            ) -> impl Future<Output = $r> + Send + $p {
                (*self.0).$da($($x),*)
            } )*
            $( fn $s<$q>(&$q self, $($y: $yt),*) -> $t {
                (*self.0).$ds($($y),*)
            } )*
        }
    };
}

/// A buffer pool of any type.
#[derive(Debug)]
pub struct CustomPool(Box<dyn DynPool>);

impl CustomPool {
    /// Wraps `pool`.
    pub fn new(pool: impl BufferPool + Debug) -> Self {
        Self(Box::new(pool))
    }
}

dynamic_pool! {
    async {
        fn get / dyn_get<'p>(id: PageId, latch: LatchMode, mode: GetMode)
            -> Result<Option<PageGuard<'p>>, DbErr>;
        fn get_owned / dyn_get_owned<'p>(
            id: PageId, latch: LatchMode, mode: GetMode
        ) -> Result<Option<PageGuard<'static>>, DbErr>;
        fn create / dyn_create<'p>(id: PageId)
            -> Result<PageWriteGuard<'p>, DbErr>;
        fn wait_for_new / dyn_wait_for_new<'p>(id: PageId)
            -> Result<(), DbErr>;
        fn keep / dyn_keep<'p>(id: PageId, latch: LatchMode, may_wait: bool)
            -> Result<KeptPage<'p>, DbErr>;
        fn flush_list_up_to / dyn_flush_list_up_to<'p>(
            lsn: Lsn, max_pages: usize
        ) -> Result<FlushReport, DbErr>;
        fn preflush / dyn_preflush<'p>(lsn: Lsn, sync: bool) -> Result<bool, DbErr>;
        fn reserve / dyn_reserve<'p>(n: usize, may_wait: bool) -> Result<FreeFrames<'p>, DbErr>;
        fn ensure_free / dyn_ensure_free<'p>(n: usize)
            -> Result<usize, DbErr>;
        fn flush_all / dyn_flush_all<'p>() -> Result<(), DbErr>;
        fn drop_space / dyn_drop_space<'p>(space: SpaceId)
            -> Result<(), DbErr>;
        fn resize / dyn_resize<'p>(n_pages: usize) -> Result<(), ResizeError>;
        fn read_ahead / dyn_read_ahead<'p>(
            ids: Vec<PageId>, scan: Option<&'p ScanPages>
        ) -> ReadsStarted;
        fn wait_io_idle / dyn_wait_io_idle<'p>() -> ();
        fn shutdown / dyn_shutdown<'p>(mode: ShutdownFlush)
            -> Result<(), DbErr>;
    }
    sync {
        fn try_new / dyn_try_new<'p>(
            id: PageId, frames: &mut FreeFrames<'_>
        ) -> Result<NewPage<'p>, Stop>;
        fn try_get / dyn_try_get<'p>(id: PageId, latch: LatchMode)
            -> Result<PageGuard<'p>, Stop>;
        fn try_read / dyn_try_read<'p>(id: PageId, has_waited: bool)
            -> Result<PageReadGuard<'p>, Stop>;
        fn spin_for / dyn_spin_for<'p>(
            id: PageId, latch: LatchMode, has_waited: bool,
            end: std::time::Instant
        ) -> bool;
        fn used / dyn_used<'p>(g: &PageReadGuard<'_>, for_rows: bool) -> ();
        fn peek / dyn_peek<'p>(id: PageId) -> bool;
        fn prefetch / dyn_prefetch<'p>(ids: &[PageId]) -> ();
        fn read_ahead_limit / dyn_read_ahead_limit<'p>() -> usize;
        fn has_budgets / dyn_has_budgets<'p>() -> bool;
        fn is_large / dyn_is_large<'p>(n_leaves: usize) -> bool;
        fn begin_scan / dyn_begin_scan<'p>(n_leaves: usize)
            -> Option<ScanPages>;
        fn now_ms / dyn_now_ms<'p>() -> u32;
        fn set_read_hook / dyn_set_read_hook<'p>(
            hook: Option<Arc<dyn ReadHook>>
        ) -> ();
        fn note_modifications / dyn_note_modifications<'p>(
            pages: &mut dyn Iterator<Item = &mut PageWriteGuard<'_>>,
            start: Lsn, end: Lsn
        ) -> ();
        fn modify_clock_inc / dyn_modify_clock_inc<'p>(
            g: &PageWriteGuard<'_>
        ) -> ();
        fn oldest_modification / dyn_oldest_modification<'p>() -> Option<Lsn>;
        fn fil / dyn_fil<'p>() -> &'p Arc<Fil>;
        fn space_added / dyn_space_added<'p>(space: SpaceId, pages: u32)
            -> Result<(), DbErr>;
        fn space_extended / dyn_space_extended<'p>(
            space: SpaceId, pages: u32
        ) -> Result<(), DbErr>;
        fn space_zip_size / dyn_space_zip_size<'p>(space: SpaceId)
            -> Option<usize>;
        fn set_lru_old_blocks_pct / dyn_set_lru_old_blocks_pct<'p>(
            old_pct: usize
        ) -> usize;
        fn set_lru_block_access_recency / dyn_set_recency<'p>(ms: u32) -> ();
        fn set_max_dirty_pages_pct / dyn_set_max_dirty<'p>(pct: usize) -> ();
        fn resize_limits / dyn_resize_limits<'p>()
            -> Result<RangeInclusive<usize>, ResizeError>;
        fn stats / dyn_stats<'p>() -> BufPoolStats;
        fn debug_check_quiescent / dyn_check_quiescent<'p>() -> ();
    }
}
