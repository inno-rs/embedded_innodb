//! The insert buffer (`ibuf/ibuf0ibuf.c`).
//!
//! Inserts into non-unique secondary index leaves that are not in the
//! buffer pool are buffered in a B-tree of the system tablespace (the
//! ibuf tree, root page 4, header page 3) and merged into the leaf when
//! it is next read. Bitmap pages track, per page, its free space, whether
//! entries are buffered for it and whether it belongs to the ibuf tree.

pub mod ibuf0bitmap;
pub mod ibuf0rec;
pub mod ibuf0types;

#[cfg(test)]
mod ibuf0bitmap_tests;
#[cfg(test)]
mod ibuf0ibuf_tests;
#[cfg(test)]
mod ibuf0rec_tests;

pub mod ibuf0ibuf;

use std::sync::Arc;

use crate::{
    buf::pool::runtime::BoxFuture,
    data::data0types::DTuple,
    innodb::innodb0types::{DbErr, PageId, TrxId},
    rem::rem0types::IndexDef,
};

pub use ibuf0ibuf::Ibuf;

/// What the B-tree and the file space layer call in the insert buffer
/// (installed in the pool's `MtrEnv` by [`Ibuf::install`]). Object safe:
/// the futures own their arguments.
pub trait IbufHooks: Send + Sync {
    /// `ibuf_should_try`.
    fn should_try(&self, index: &IndexDef, ignore_sec_unique: bool) -> bool;

    /// `ibuf_insert`: buffers `entry` for the leaf `page` of `index`,
    /// which is not in the buffer pool. `false` if not buffered.
    fn insert(
        self: Arc<Self>,
        index: IndexDef,
        entry: DTuple,
        page: PageId,
        trx_id: TrxId,
    ) -> BoxFuture<'static, Result<bool, DbErr>>;

    /// `ibuf_free_excess_pages`.
    fn free_excess_pages(
        self: Arc<Self>,
    ) -> BoxFuture<'static, Result<(), DbErr>>;
}
