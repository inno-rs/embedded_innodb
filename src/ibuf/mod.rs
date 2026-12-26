//! The insert buffer (`ibuf/ibuf0ibuf.c`).
//!
//! Inserts into non-unique secondary index leaves that are not in the
//! buffer pool are buffered in a B-tree of the system tablespace (the
//! ibuf tree, root page 4, header page 3) and merged into the leaf when
//! it is next read. Bitmap pages track, per page, its free space, whether
//! entries are buffered for it and whether it belongs to the ibuf tree.
//!
//! # Wiring it into the engine
//!
//! The engine starts and stops the insert buffer like this (1.0.6:
//! `innobase_start_or_create`, `srv_master_thread`,
//! `logs_empty_and_mark_files_at_shutdown`):
//!
//! 1. After the system tablespace exists (and after `fsp_header_init` on
//!    a new database), before crash recovery applies the log:
//!    [`Ibuf::init_at_db_start`]`(&stack, IbufUse::Insert)` (`IbufUse::None`
//!    for `insert_buffer=none`), [`Ibuf::set_force_recovery`], then
//!    [`Ibuf::install`]. Install sets the B-tree / fsp hooks in the stack's
//!    `MtrEnv` and the buffer pool's read hook.
//! 2. Once the redo log is applied and the transaction system and the
//!    dictionary are up (`recv_no_ibuf_operations = FALSE`):
//!    [`Ibuf::update_max_tablespace_id`], then
//!    [`Ibuf::set_merge_enabled`]`(true)`. Before that nothing is buffered
//!    or merged.
//! 3. [`Ibuf::spawn_background`]`(io_capacity)` starts the master-thread
//!    merge. Keep the returned
//!    [`IbufBackground`](ibuf0merge::IbufBackground).
//! 4. To drop or discard a tablespace: [`Ibuf::drop_space`]`(space)`. It
//!    waits for pending merges of the space and deletes its entries
//!    (`ibuf_delete_for_discarded_space`).
//! 5. At shutdown: stop the background task
//!    ([`IbufBackground::stop`](ibuf0merge::IbufBackground::stop)). Unless
//!    the mode is `IB_SHUTDOWN_NO_IBUFMERGE_PURGE`, call
//!    [`Ibuf::shutdown_merge`]`(io_capacity)` while the pool is still up.
//!    Then call [`Ibuf::uninstall`], before the pool shuts down.

pub mod ibuf0bitmap;
pub mod ibuf0rec;
pub mod ibuf0types;

#[cfg(test)]
mod ibuf0bitmap_tests;
#[cfg(test)]
mod ibuf0ibuf_tests;
#[cfg(test)]
mod ibuf0merge_tests;
#[cfg(test)]
mod ibuf0rec_tests;
#[cfg(all(test, innodb_shuttle))]
pub(crate) mod ibuf0shuttle_tests;
#[cfg(test)]
mod ibuf0zip_tests;

pub mod ibuf0ibuf;
pub mod ibuf0merge;

use std::sync::Arc;

use crate::{
    buf::pool::runtime::BoxFuture,
    data::data0types::DTuple,
    innodb::innodb0types::{DbErr, PageId, PageNo, TrxId},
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

    /// The pages of a bitmap page that have entries.
    fn buffered_pages(
        self: Arc<Self>,
        bitmap: PageId,
    ) -> BoxFuture<'static, Result<Vec<PageNo>, DbErr>>;

    /// The part of `buf_page_create` that deletes the entries left for
    /// `page` (of a dropped index) before it is reused. The creating
    /// mini-transaction does not hold the page's bitmap page.
    fn page_created(
        self: Arc<Self>,
        page: PageId,
    ) -> BoxFuture<'static, Result<(), DbErr>>;
}
