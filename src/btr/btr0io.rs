//! The page access the B-tree needs: frames and file segments
//! ([`FspIo`]) plus a mini-transaction memo of latches, block modify
//! clocks and the lock system.
//!
//! Like `fsp`, the B-tree algorithms are synchronous and generic over
//! this trait. [`MemBtr`] keeps the pages in memory ([`MemSpaces`]) and
//! records the latches of the current mini-transaction so tests can
//! check that every modification is made under the latch 1.0.6 holds.
//! A buffer-pool backed implementation comes with the buffer pool
//! rewrite.
//!
//! INTERIM(P4): page modifications are not redo-logged.

use std::collections::HashMap;

use crate::{
    fsp::fsp0io::{FspIo, MemSpaces, SysAutoExtend},
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId},
    lock::lock0lock::LockSys,
};

/// A page latch in a mini-transaction memo (`MTR_MEMO_PAGE_*_FIX`,
/// `MTR_MEMO_BUF_FIX`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PageLatch {
    /// Buffer-fixed without a latch (`RW_NO_LATCH`).
    Fix,
    /// Shared (`RW_S_LATCH`).
    S,
    /// Exclusive (`RW_X_LATCH`).
    X,
}

impl PageLatch {
    /// The latch of a `BTR_SEARCH_LEAF` / `BTR_MODIFY_LEAF` /
    /// `BTR_NO_LATCHES` mode value (`RW_S_LATCH` = 1, `RW_X_LATCH` = 2).
    pub fn from_rw(mode: usize) -> Self {
        match mode {
            1 => PageLatch::S,
            2 => PageLatch::X,
            _ => PageLatch::Fix,
        }
    }
}

/// An entry of the mini-transaction memo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memo {
    /// A page latch.
    Page(PageId, PageLatch),
    /// The index tree latch (`dict_index_get_lock`), shared; the index
    /// is named by its root page.
    IndexS(PageId),
    /// The index tree latch, exclusive.
    IndexX(PageId),
}

/// Page access for the B-tree: [`FspIo`] plus a mini-transaction memo.
pub trait BtrIo: FspIo {
    /// `buf_page_get_gen` + memo push: latches `page` in the current
    /// mini-transaction.
    fn latch_page(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), DbErr>;

    /// The strongest latch the current mini-transaction holds on `page`.
    fn page_latch(&self, page: PageId) -> Option<PageLatch>;

    /// Releases the latches on `page` (`mtr_memo_release` /
    /// `btr_leaf_page_release`).
    fn release_page(&mut self, page: PageId);

    /// `mtr_s_lock` / `mtr_x_lock` on the tree latch of the index rooted
    /// at `root`.
    fn lock_index(&mut self, root: PageId, exclusive: bool);

    /// `mtr_release_s_latch_at_savepoint` / `mtr_memo_release` of the
    /// tree latch.
    fn release_index(&mut self, root: PageId);

    /// The tree latch the current mini-transaction holds: `Some(true)`
    /// for X, `Some(false)` for S.
    fn index_latch(&self, root: PageId) -> Option<bool>;

    /// `buf_block_get_modify_clock`.
    fn modify_clock(&self, page: PageId) -> u64;

    /// `buf_block_modify_clock_inc`: invalidates optimistic restores of
    /// persistent cursors on the page.
    fn modify_clock_inc(&mut self, page: PageId);

    /// `mtr_commit`: releases every latch of the mini-transaction.
    fn commit(&mut self);

    /// The lock system whose record locks follow the records the tree
    /// moves, if any.
    fn lock_sys(&self) -> Option<LockSys>;
}

/// An in-memory [`BtrIo`]: [`MemSpaces`] plus a latch memo and modify
/// clocks.
#[derive(Default)]
pub struct MemBtr {
    /// The tablespaces.
    pub spaces: MemSpaces,
    clocks: HashMap<PageId, u64>,
    memo: Vec<Memo>,
    lock_sys: Option<LockSys>,
}

impl MemBtr {
    /// An empty set of spaces.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps existing spaces.
    pub fn with_spaces(spaces: MemSpaces) -> Self {
        MemBtr { spaces, ..Self::default() }
    }

    /// Makes the tree maintain the record locks of `lock_sys`.
    pub fn set_lock_sys(&mut self, lock_sys: Option<LockSys>) {
        self.lock_sys = lock_sys;
    }

    /// The memo of the current mini-transaction.
    pub fn memo(&self) -> &[Memo] {
        &self.memo
    }
}

impl FilePages for MemBtr {
    fn page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr> {
        self.spaces.page(space, page_no)
    }

    fn page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&mut [u8], DbErr> {
        self.spaces.page_mut(space, page_no)
    }
}

impl FspIo for MemBtr {
    fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&mut [u8], DbErr> {
        self.spaces.page_create(space, page_no)
    }

    fn space_size(&mut self, space: SpaceId) -> Result<u32, DbErr> {
        self.spaces.space_size(space)
    }

    fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> Result<(bool, u32), DbErr> {
        self.spaces.extend_space(space, size_after_extend)
    }

    fn reserve_free_extents(
        &mut self,
        space: SpaceId,
        n_free_now: u32,
        n_to_reserve: u32,
    ) -> bool {
        self.spaces.reserve_free_extents(space, n_free_now, n_to_reserve)
    }

    fn release_free_extents(&mut self, space: SpaceId, n_reserved: u32) {
        self.spaces.release_free_extents(space, n_reserved)
    }

    fn sys_autoextend(&self) -> Option<SysAutoExtend> {
        self.spaces.sys_autoextend()
    }
}

impl BtrIo for MemBtr {
    fn latch_page(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), DbErr> {
        // Make sure the page exists in the space.
        self.spaces.page(page.space_id, page.page_no)?;
        self.memo.push(Memo::Page(page, latch));
        Ok(())
    }

    fn page_latch(&self, page: PageId) -> Option<PageLatch> {
        self.memo
            .iter()
            .filter_map(|m| match m {
                Memo::Page(p, l) if *p == page => Some(*l),
                _ => None,
            })
            .max()
    }

    fn release_page(&mut self, page: PageId) {
        self.memo.retain(|m| !matches!(m, Memo::Page(p, _) if *p == page));
    }

    fn lock_index(&mut self, root: PageId, exclusive: bool) {
        self.memo.push(if exclusive {
            Memo::IndexX(root)
        } else {
            Memo::IndexS(root)
        });
    }

    fn release_index(&mut self, root: PageId) {
        self.memo.retain(
            |m| !matches!(m, Memo::IndexS(r) | Memo::IndexX(r) if *r == root),
        );
    }

    fn index_latch(&self, root: PageId) -> Option<bool> {
        let mut out = None;
        for m in &self.memo {
            match m {
                Memo::IndexX(r) if *r == root => return Some(true),
                Memo::IndexS(r) if *r == root => out = Some(false),
                _ => {}
            }
        }
        out
    }

    fn modify_clock(&self, page: PageId) -> u64 {
        self.clocks.get(&page).copied().unwrap_or(0)
    }

    fn modify_clock_inc(&mut self, page: PageId) {
        *self.clocks.entry(page).or_default() += 1;
    }

    fn commit(&mut self) {
        self.memo.clear();
    }

    fn lock_sys(&self) -> Option<LockSys> {
        self.lock_sys.clone()
    }
}
