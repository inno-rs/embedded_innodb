//! File-based utilities (`fut/fut0fut.c`): access to pages by
//! `(space, page)` address within a mini-transaction.
//!
//! [`FilePages`] is the page source the on-disk list code ([`super::fut0lst`]),
//! file-space management (`fsp`), the B-tree and the undo logs run on. It
//! plays the role of `buf_page_get(.., latch, mtr)` / `fut_get_ptr` plus
//! the mtr memo and log of 1.0.6:
//!
//! * [`FilePages::page`] returns the frame of a page this mini-transaction
//!   latched, X-latching it first if it holds no latch on it (`fut_get_ptr`
//!   with `RW_X_LATCH`, which is what `fut`, `fsp` and the undo code use);
//!   [`FilePages::latch_page`] takes an explicit S or X latch first (the
//!   B-tree's latch modes).
//! * [`FilePages::page_mut`] returns an [`MtrPage`]: every write through it
//!   is redo-logged with the record 1.0.6 writes for it.
//! * [`FilePages::commit`] is `mtr_commit` followed by `mtr_start`: the
//!   records go to the log, the pages get their LSNs and every latch is
//!   released.
//!
//! The implementations are the mini-transaction over the buffer pool
//! ([`crate::mtr::mtr0mtr::Mtr`] with an [`crate::mtr::mtr0mtr::MtrEnv`])
//! and the in-memory test spaces ([`crate::fsp::fsp0io::MemSpaces`]).

use std::future::Future;

use crate::{
    buf::pool::{BufferPool, LatchMode},
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId},
    log::log0recv::MlogRecord,
    mtr::{
        mtr0mtr::{Mtr, MtrLogSink, MtrPage},
        mtr0types::MtrLogMode,
    },
};

/// A page latch in a mini-transaction memo (`MTR_MEMO_PAGE_S_FIX`,
/// `MTR_MEMO_PAGE_X_FIX`). There is no buffer-fix-only mode: 1.0.6's
/// `RW_NO_LATCH` accesses take S (design D7, Q1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PageLatch {
    /// Shared (`RW_S_LATCH`, and `RW_NO_LATCH` under the index latch).
    S,
    /// Exclusive (`RW_X_LATCH`).
    X,
}

impl PageLatch {
    /// The latch of a `BTR_SEARCH_LEAF` / `BTR_MODIFY_LEAF` /
    /// `BTR_NO_LATCHES` mode value (`RW_S_LATCH` = 1, `RW_X_LATCH` = 2;
    /// `RW_NO_LATCH` becomes S).
    pub fn from_rw(mode: usize) -> Self {
        match mode {
            2 => PageLatch::X,
            _ => PageLatch::S,
        }
    }
}

/// A source of page frames addressed by `(space, page_no)`, with the memo
/// and the redo log of one mini-transaction (module docs).
pub trait FilePages: Send {
    /// `buf_page_get_gen` + memo push: latches `page` in this
    /// mini-transaction. A page it already holds is not latched again;
    /// asking for X on a page it holds S is an error.
    fn latch_page(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> impl Future<Output = Result<(), DbErr>> + Send;

    /// The latch this mini-transaction holds on `page`.
    fn page_latch(&self, page: PageId) -> Option<PageLatch>;

    /// Releases the latch on `page` (`mtr_memo_release` /
    /// `btr_leaf_page_release`); the page must not have been modified.
    fn release_page(&mut self, page: PageId);

    /// The frame of page `page_no` of `space`, for reading; X-latched first
    /// if this mini-transaction holds no latch on it.
    fn page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> impl Future<Output = Result<&[u8], DbErr>> + Send;

    /// The frame of page `page_no` of `space`, for logged modification
    /// (X-latched).
    fn page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> impl Future<Output = Result<MtrPage<'_>, DbErr>> + Send;

    /// `mtr_commit` + `mtr_start`.
    fn commit(&mut self) -> impl Future<Output = Result<(), DbErr>> + Send;

    /// [`commit`](Self::commit) for a caller that keeps the result `r` of its
    /// changes, and commits also after an error. If the contents of a page
    /// turned out to be wrong after the first change, it is half a change, and
    /// the engine stops instead ([`change_failed`](Self::change_failed)).
    /// Damage that was found before that stays an error of the caller.
    fn commit_after<T>(
        &mut self,
        r: &Result<T, DbErr>,
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        self.stop_after(r);
        self.commit()
    }

    /// The check of [`commit_after`](Self::commit_after), without the commit.
    fn stop_after<T>(&self, r: &Result<T, DbErr>) {
        if let Err(e @ DbErr::Corruption) = r {
            self.change_failed(e);
        }
    }

    /// A change ended with an error that nothing before it has ruled out. If
    /// this mini-transaction has changed something, it is half a change, and
    /// the engine stops. In memory there is no engine.
    fn change_failed(&self, e: &DbErr) {
        let _ = e;
    }

    /// Appends a record that is not a page write (`MLOG_FILE_*`).
    fn log_record(&mut self, rec: MlogRecord);

    /// `mtr_set_log_mode`; returns the old mode.
    fn set_log_mode(&mut self, mode: MtrLogMode) -> MtrLogMode;

    /// `fil_space_get_zip_size`: the compressed page size of `space` in
    /// bytes, 0 if it is not compressed (`DbErr::TablespaceDeleted` if the
    /// space does not exist). Sizes and page numbers of descriptor, inode
    /// and insert buffer bitmap pages depend on it.
    fn space_zip_size(&self, space: SpaceId) -> Result<usize, DbErr>;
}

impl<P: BufferPool, L: MtrLogSink> FilePages for Mtr<'_, P, L> {
    async fn latch_page(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), DbErr> {
        match latch {
            PageLatch::S => self.get_s(page).await.map(|_| ()),
            PageLatch::X => self.get_x(page).await.map(|_| ()),
        }
    }

    fn page_latch(&self, page: PageId) -> Option<PageLatch> {
        self.latch_of(page).map(|l| match l {
            LatchMode::Exclusive => PageLatch::X,
            LatchMode::Shared => PageLatch::S,
        })
    }

    fn release_page(&mut self, page: PageId) {
        if let Some(s) = self.slot_of(page) {
            self.release(s);
        }
    }

    async fn page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr> {
        let id = PageId { space_id: space, page_no };
        let s = match self.slot_of(id) {
            Some(s) => s,
            None => self.get_x(id).await?,
        };
        Ok(self.bytes(s))
    }

    async fn page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        let id = PageId { space_id: space, page_no };
        let s = self.get_x(id).await?;
        Ok(Mtr::page_mut(self, s))
    }

    async fn commit(&mut self) -> Result<(), DbErr> {
        Mtr::commit(self).await.map(|_| ())
    }

    fn change_failed(&self, e: &DbErr) {
        self.stop_if_changed(e);
    }

    fn log_record(&mut self, rec: MlogRecord) {
        Mtr::log_record(self, rec)
    }

    fn set_log_mode(&mut self, mode: MtrLogMode) -> MtrLogMode {
        Mtr::set_log_mode(self, mode)
    }

    fn space_zip_size(&self, space: SpaceId) -> Result<usize, DbErr> {
        self.pool().space_zip_size(space).ok_or(DbErr::TablespaceDeleted)
    }
}
