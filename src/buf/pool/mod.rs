//! The new buffer pool (design `docs/design/buffer-pool.md`).
//!
//! Built alongside the old pool in `src/buf/buf0*.rs`, which callers keep
//! using until P5 switches them over. This module holds the shared core
//! (P2): the 64-bit page state word ([`word`]), the async parking lot
//! ([`park`]), guards ([`guard`]), per-page metadata ([`meta`]), the
//! [`BufferPool`] trait and its modes ([`api`]), and the runtime shim
//! ([`runtime`]). On top of it (P3): [`HashPool`] ([`hash`]) with the
//! midpoint LRU ([`lru`]), dirty tracking and the batch write path
//! ([`flush`]), doublewrite ([`dblwr`]), the WAL hook with the interim LSN
//! source ([`wal`]), and the [`BufPool`] dispatch enum ([`dispatch`]).
//! P7 adds [`VmPool`] ([`vm`]): the vmcache pool over reserved virtual
//! memory ([`vm_space`]) with per-OS memory release ([`vm_ops`]).
//!
//! Soundness rules U1-U7 (design 6.1) are cited by every `unsafe` block.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod api;
pub mod core;
pub mod dblwr;
pub mod dispatch;
pub mod flush;
pub mod guard;
pub mod hash;
pub mod lru;
pub mod meta;
pub mod park;
pub mod preflush;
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
    BufPoolConfig, BufPoolStats, BufferPool, FlushReport, GetMode, LatchMode,
    PoolImpl, ShutdownFlush, VmConfig,
};
pub use dblwr::DoubleWrite;
pub use dispatch::BufPool;
pub use guard::{PageGuard, PageReadGuard, PageWriteGuard};
pub use hash::{HashPool, PoolDeps};
pub use vm::{VmPool, VmPoolStats};
pub use wal::{LsnSource, NoRedo, WalFlush};
