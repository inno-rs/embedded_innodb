//! The new buffer pool (design `docs/design/buffer-pool.md`).
//!
//! Built alongside the old pool in `src/buf/buf0*.rs`, which callers keep
//! using until P5 switches them over. This module holds the shared core
//! (P2): the 64-bit page state word ([`word`]), the async parking lot
//! ([`park`]), guards ([`guard`]), per-page metadata ([`meta`]), the
//! [`BufferPool`] trait and its modes ([`api`]), and the runtime shim
//! ([`runtime`]).
//!
//! Soundness rules U1-U7 (design 6.1) are cited by every `unsafe` block.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod api;
pub mod core;
pub mod guard;
pub mod meta;
pub mod park;
pub mod runtime;
pub(crate) mod sync;
pub mod word;

#[cfg(all(test, bufpool_loom))]
mod loom_tests;
#[cfg(all(test, not(bufpool_loom)))]
mod tests;

pub use api::{
    BufPoolConfig, BufPoolStats, BufferPool, FlushReport, GetMode, LatchMode,
    ShutdownFlush,
};
pub use guard::{PageGuard, PageReadGuard, PageWriteGuard};
