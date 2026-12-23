//! The new buffer pool (design `docs/design/buffer-pool.md`).
//!
//! The engine's only buffer pool (the old `src/buf/buf0*.rs` pool was
//! removed in P5). This module holds the shared core
//! (P2): the 64-bit page state word ([`word`]), the async parking lot
//! ([`park`]), guards ([`guard`]), per-page metadata ([`meta`]), the
//! [`BufferPool`] trait and its modes ([`api`]), and the runtime shim
//! ([`runtime`]). On top of it: [`Pool`] ([`backend`]), a whole pool but
//! for the choices a [`PoolBackend`] and its [`Evictor`] ([`evict`]) make;
//! [`HashPool`] ([`hash`]) with the
//! midpoint LRU ([`lru`]), dirty tracking and the batch write path
//! ([`flush`]), doublewrite ([`dblwr`]), the WAL hook with the interim LSN
//! source ([`wal`]), and the [`BufPool`] dispatch enum ([`dispatch`]), which
//! also takes pools from elsewhere ([`dynamic`]).
//! P7 adds [`VmPool`] ([`vm`]): the vmcache pool over reserved virtual
//! memory ([`vm_space`]) with per-OS memory release ([`vm_ops`]).
//! [`ArrayPool`] ([`mod@array`]) finds pages through an array per tablespace.
//!
//! Soundness rules U1-U7 (design 6.1) are cited by every `unsafe` block.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod api;
pub mod array;
pub mod backend;
pub mod buddy;
pub mod core;
pub mod dblwr;
pub mod dispatch;
pub mod dynamic;
pub mod evict;
pub mod flush;
pub mod guard;
pub mod hash;
pub mod lru;
pub mod meta;
pub mod park;
pub mod preflush;
pub mod rea;
pub mod runtime;
pub mod store;
pub(crate) mod sync;
pub mod vm;
#[doc(hidden)]
pub mod vm_bench;
pub mod vm_ops;
pub mod vm_space;
pub mod wal;
pub mod word;

#[cfg(all(test, bufpool_loom))]
mod loom_tests;
#[cfg(all(test, not(bufpool_loom)))]
pub(crate) mod tests;

pub use api::{
    BufPoolConfig, BufPoolStats, BufferPool, Eviction, FlushReport, GetMode,
    LatchMode, PoolBuilder, PoolImpl, ShutdownFlush, VmConfig,
};
pub use array::{ArrayClockPool, ArrayPool};
pub use backend::{Pool, PoolBackend, PoolDeps};
pub use core::ReadHook;
pub use dblwr::DoubleWrite;
pub use dispatch::BufPool;
pub use evict::Evictor;
pub use guard::{PageGuard, PageReadGuard, PageWriteGuard};
pub use hash::{HashClockPool, HashPool};
pub use vm::{VmLruPool, VmPool, VmPoolStats};
pub use wal::{LsnSource, NoRedo, WalFlush};

/// `buf_page_create`'s frame initialization: zero the frame, then FIL
/// PREV/NEXT = FIL_NULL, type ALLOCATED, FLUSH_LSN 0 (ON_DISK.md section
/// 2).
pub fn init_created_frame(f: &mut [u8]) {
    use crate::fil::fil0types::{
        FIL_PAGE_FILE_FLUSH_LSN, FIL_PAGE_NEXT, FIL_PAGE_PREV, FIL_PAGE_TYPE,
        FILL_NULL as FIL_NULL, FilPageType,
    };
    const FIL_PAGE_TYPE_ALLOCATED: u16 = FilPageType::Allocated as u16;
    f.fill(0);
    f[FIL_PAGE_PREV..FIL_PAGE_PREV + 4]
        .copy_from_slice(&FIL_NULL.to_be_bytes());
    f[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]
        .copy_from_slice(&FIL_NULL.to_be_bytes());
    f[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
        .copy_from_slice(&FIL_PAGE_TYPE_ALLOCATED.to_be_bytes());
    f[FIL_PAGE_FILE_FLUSH_LSN..FIL_PAGE_FILE_FLUSH_LSN + 8].fill(0);
}
