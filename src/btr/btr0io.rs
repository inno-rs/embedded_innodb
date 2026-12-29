//! The page access the B-tree needs: frames, latches and file segments
//! ([`FspIo`]) plus the index tree latch, block modify clocks and the lock
//! system.
//!
//! The B-tree algorithms are async and generic over [`BtrIo`]. It is
//! implemented by the mini-transaction over the buffer pool ([`Mtr`] with
//! an [`MtrEnv`](crate::mtr::mtr0mtr::MtrEnv)) and by [`MemBtr`], which
//! keeps the pages in memory ([`MemSpaces`]) and records the latches of
//! the current mini-transaction so tests can check that every
//! modification is made under the latch 1.0.6 holds. [`MemBtr`] follows
//! the rules of the buffer-pool mtr: a page or index latch held S cannot
//! be upgraded to X in the same mini-transaction, and a page accessed
//! without a latch is X-latched.

use std::{collections::HashMap, future::Future, sync::Arc};

use crate::fsp::fsp0ahead::{Ahead, no_wait};
pub use crate::fut::fut0fut::PageLatch;
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    buf::pool::{BufferPool, FreeFrames, LatchMode, meta::ModifyClock},
    fsp::fsp0ahead::Beneath,
    fsp::fsp0io::{FspIo, MemSpaces, SysAutoExtend},
    fut::fut0fut::{FilePages, waiting},
    ibuf::IbufHooks,
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId},
    lock::lock0lock::LockSys,
    log::log0recv::MlogRecord,
    mtr::{
        mtr0mtr::{Mtr, MtrLogSink, MtrPage},
        mtr0stop::{NoWait, Stop},
        mtr0types::MtrLogMode,
    },
    page::page0zip::PageZipDes,
    rem::rem0types::IndexDef,
};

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

/// Page access for the B-tree: [`FspIo`] plus the index tree latch,
/// modify clocks and the lock system.
pub trait BtrIo: FspIo {
    /// `mtr_s_lock` / `mtr_x_lock` on the tree latch of `index`.
    fn lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> impl Future<Output = Result<(), DbErr>> + Send;

    /// `mtr_release_s_latch_at_savepoint` / `mtr_memo_release` of the
    /// tree latch.
    fn release_index(&mut self, root: PageId);

    /// The tree latch the current mini-transaction holds: `Some(true)`
    /// for X, `Some(false)` for S.
    fn index_latch(&self, root: PageId) -> Option<bool>;

    /// `mtr_commit` + `mtr_start`, keeping the latches held at `savepoint`
    /// (`Mtr::commit_to_savepoint`).
    fn commit_to_savepoint(
        &mut self,
        savepoint: usize,
    ) -> impl Future<Output = Result<(), DbErr>> + Send;

    /// The most log that the large values of one row may need.
    fn max_log_of_values(&self) -> u64 {
        u64::MAX
    }

    /// [`lock_index`](Self::lock_index) if that takes no waiting.
    fn try_lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> Result<(), Stop>;

    /// Whether its async functions may wait.
    fn no_wait(&mut self) -> &mut NoWait;

    /// A function that doesn't wait has come to `page`: of what this
    /// mini-transaction has latched since `savepoint`, it needs only that one.
    /// The pages S-latched since then have been used.
    fn keep_only(&mut self, savepoint: usize, page: PageId);

    /// The frame of a page this mini-transaction holds and its
    /// `buf_block_get_modify_clock`.
    fn modify_clock(&self, page: PageId) -> ModifyClock;

    /// When `page`, which this mini-transaction holds, was first used since it
    /// came into the pool ([`BufferPool::now_ms`]).
    fn access_time(&self, page: PageId) -> u32;

    /// Whether the pages that are S-latched from now on are for a scan that
    /// looks up a row ([`GetMode::ForRows`](crate::buf::pool::GetMode)).
    fn set_for_rows(&mut self, for_rows: bool) {
        let _ = for_rows;
    }

    /// `buf_block_modify_clock_inc`: invalidates optimistic restores of
    /// persistent cursors on the page (X-latched by this
    /// mini-transaction).
    fn modify_clock_inc(&mut self, page: PageId);

    /// The lock system whose record locks follow the records the tree
    /// moves, if any.
    fn lock_sys(&self) -> Option<LockSys>;

    /// The frame of `page` and, for a page of a compressed tablespace,
    /// its compressed image (`buf_block_get_page_zip`). This
    /// mini-transaction must hold the page. If it doesn't, that is a mistake
    /// in the B-tree: debug builds panic, and others return an error.
    fn page_zip(
        &self,
        page: PageId,
    ) -> Result<(&[u8], Option<&PageZipDes>), DbErr>;

    /// The insert buffer, if one is started for these pages.
    fn ibuf_hooks(&self) -> Option<Arc<dyn IbufHooks>> {
        None
    }

    /// Whether a file couldn't grow for this mini-transaction
    /// (`Waits::cannot_grow`).
    fn cannot_grow(&self) -> bool {
        false
    }

    /// The frames that are reserved for this try, for a mini-transaction inside
    /// of this one.
    fn take_frames(&mut self) -> FreeFrames<'_> {
        FreeFrames::default()
    }

    /// `ibuf_set_free_bits` (`ibuf/ibuf0ibuf.c`): sets the ibuf bitmap
    /// free bits of the leaf `page` (latched by this mini-transaction) to
    /// `val` in a separate mini-transaction, committed before this one.
    /// The default writes the bitmap page in this mini-transaction (the
    /// in-memory spaces have no separate mini-transactions).
    fn ibuf_set_free_bits_separately(
        &mut self,
        page: PageId,
        val: u8,
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        async move {
            use crate::ibuf::{ibuf0bitmap, ibuf0types::IBUF_BITMAP_FREE};
            waiting(self, |io| {
                let bit = IBUF_BITMAP_FREE;
                ibuf0bitmap::ibuf_bitmap_set_bits(io, page, bit, val)
            })
            .await
            .map(|_| ())
        }
    }
}

/// The error for the use of `page` without the latch for it. After a change,
/// it stops the engine.
pub(crate) fn not_latched<IO: FilePages + ?Sized>(
    io: &IO,
    page: PageId,
) -> DbErr {
    let latch = io.page_latch(page);
    debug_assert!(false, "{page} is used with the latch {latch:?}");
    tracing::error!(%page, ?latch, "a page is used without its latch");
    io.change_failed(&DbErr::Error);
    DbErr::Error
}

/// For [`Ahead::begin_tree`]. The locks, the cursors and the insert buffer have no
/// part in a dry run.
impl BtrIo for Ahead<'_> {
    async fn lock_index(
        &mut self,
        _: &IndexDef,
        _: bool,
    ) -> Result<(), DbErr> {
        Err(no_wait())
    }

    fn release_index(&mut self, _: PageId) {}

    fn index_latch(&self, _: PageId) -> Option<bool> {
        Some(true)
    }

    async fn commit_to_savepoint(&mut self, _: usize) -> Result<(), DbErr> {
        Err(no_wait())
    }

    fn try_lock_index(&mut self, _: &IndexDef, _: bool) -> Result<(), Stop> {
        Ok(())
    }

    fn no_wait(&mut self) -> &mut NoWait {
        &mut self.no_wait
    }

    fn keep_only(&mut self, _: usize, _: PageId) {}

    fn modify_clock(&self, _: PageId) -> ModifyClock {
        (0, 0)
    }

    fn access_time(&self, _: PageId) -> u32 {
        0
    }

    fn modify_clock_inc(&mut self, _: PageId) {}

    fn lock_sys(&self) -> Option<LockSys> {
        None
    }

    fn page_zip(
        &self,
        page: PageId,
    ) -> Result<(&[u8], Option<&PageZipDes>), DbErr> {
        self.copy_of(page).ok_or_else(|| not_latched(self, page))
    }

    async fn ibuf_set_free_bits_separately(
        &mut self,
        _: PageId,
        _: u8,
    ) -> Result<(), DbErr> {
        Ok(())
    }
}

/// An in-memory [`BtrIo`]: [`MemSpaces`] plus a latch memo and modify
/// clocks.
#[derive(Default)]
pub struct MemBtr {
    /// The tablespaces.
    pub spaces: MemSpaces,
    clocks: HashMap<PageId, u64>,
    memo: Vec<Memo>,
    no_wait: NoWait,
    /// The pages latched so far, in order, also those released again.
    #[cfg(test)]
    pub(crate) latched: Vec<PageId>,
    /// Those of them that were latched while no other page was.
    #[cfg(test)]
    pub(crate) latched_alone: Vec<PageId>,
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

    /// `mtr_commit` of the current mini-transaction (in-memory commits
    /// never wait).
    pub fn commit_sync(&mut self) {
        self.memo.clear();
        self.spaces.commit_sync();
    }

    /// The memo of the current mini-transaction.
    pub fn memo(&self) -> &[Memo] {
        &self.memo
    }
}

impl MemBtr {
    fn latch(&mut self, page: PageId, latch: PageLatch) -> Result<(), DbErr> {
        // Make sure the page exists in the space.
        self.spaces.frame(page.space_id, page.page_no)?;
        match self.page_latch(page) {
            Some(PageLatch::X) => Ok(()),
            Some(PageLatch::S) if latch == PageLatch::S => Ok(()),
            Some(PageLatch::S) => {
                // Mtr::get_x refuses the upgrade (it would deadlock).
                debug_assert!(false, "S -> X upgrade of {page} in one mtr");
                Err(DbErr::Error)
            }
            None => {
                #[cfg(test)]
                {
                    self.latched.push(page);
                    if !self.memo.iter().any(|m| matches!(m, Memo::Page(..))) {
                        self.latched_alone.push(page);
                    }
                }
                self.memo.push(Memo::Page(page, latch));
                Ok(())
            }
        }
    }
}

impl FilePages for MemBtr {
    async fn latch_page(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), DbErr> {
        self.latch(page, latch)
    }

    fn held(&mut self, page: PageId) -> Result<&[u8], DbErr> {
        debug_assert!(self.page_latch(page).is_some(), "{page} isn't latched");
        self.spaces.frame(page.space_id, page.page_no)
    }

    fn try_latch(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), Stop> {
        Ok(self.latch(page, latch)?)
    }

    fn held_mut(&mut self, page: PageId) -> Result<MtrPage<'_>, DbErr> {
        if self.page_latch(page) != Some(PageLatch::X) {
            return Err(not_latched(self, page));
        }
        self.spaces.mtr_page(page.space_id, page.page_no)
    }

    fn savepoint(&self) -> usize {
        self.memo.len()
    }

    fn release_since(&mut self, savepoint: usize) {
        self.memo.truncate(savepoint);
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

    async fn page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr> {
        let id = PageId { space_id: space, page_no };
        if self.page_latch(id).is_none() {
            // Like Mtr: an unlatched page is X-latched.
            self.latch_page(id, PageLatch::X).await?;
        }
        self.spaces.frame(space, page_no)
    }

    async fn page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        self.latch_page(PageId { space_id: space, page_no }, PageLatch::X)
            .await?;
        self.spaces.page_mut(space, page_no).await
    }

    async fn commit(&mut self) -> Result<(), DbErr> {
        self.commit_sync();
        Ok(())
    }

    fn log_record(&mut self, rec: MlogRecord) {
        self.spaces.log_record(rec)
    }

    fn set_log_mode(&mut self, mode: MtrLogMode) -> MtrLogMode {
        self.spaces.set_log_mode(mode)
    }

    fn space_zip_size(&self, space: SpaceId) -> Result<usize, DbErr> {
        self.spaces.space_zip_size(space)
    }
}

impl FspIo for MemBtr {
    fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, Stop> {
        let id = PageId { space_id: space, page_no };
        if self.page_latch(id) == Some(PageLatch::S) {
            debug_assert!(false, "create of {id}, S-latched by this mtr");
            return Err(DbErr::Error.into());
        }
        if self.page_latch(id).is_none() {
            #[cfg(test)]
            self.latched.push(id);
            self.memo.push(Memo::Page(id, PageLatch::X));
        }
        self.spaces.page_create(space, page_no)
    }

    fn create_ahead(&mut self, pages: &[PageId]) -> Result<(), Stop> {
        for &page in pages {
            if self.page_latch(page).is_none() {
                #[cfg(test)]
                self.latched.push(page);
                self.memo.push(Memo::Page(page, PageLatch::X));
            }
        }
        Ok(())
    }

    fn size_ahead(&mut self, space: SpaceId, size: u32) -> Result<u32, Stop> {
        FspIo::size_ahead(&mut self.spaces, space, size)
    }

    fn n_reserved_extents(&self, space: SpaceId) -> u32 {
        self.spaces.n_reserved_extents(space)
    }

    fn beneath(&mut self) -> Option<&mut dyn Beneath> {
        Some(self)
    }

    fn space_size(&mut self, space: SpaceId) -> Result<u32, Stop> {
        self.spaces.space_size(space)
    }

    fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> Result<(bool, u32), Stop> {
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
    async fn lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> Result<(), DbErr> {
        BtrIo::try_lock_index(self, index, exclusive).map_err(
            |stop| match stop {
                Stop::Failed(e) => e,
                _ => DbErr::Error,
            },
        )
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

    async fn commit_to_savepoint(
        &mut self,
        savepoint: usize,
    ) -> Result<(), DbErr> {
        self.memo.truncate(savepoint);
        self.spaces.commit_sync();
        Ok(())
    }

    fn try_lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> Result<(), Stop> {
        let root = index.root_page_id();
        match self.index_latch(root) {
            Some(true) => return Ok(()),
            Some(false) if !exclusive => return Ok(()),
            Some(false) => {
                debug_assert!(false, "index latch S -> X upgrade");
                return Err(Stop::Failed(DbErr::Error));
            }
            None => {}
        }
        self.memo.push(if exclusive {
            Memo::IndexX(root)
        } else {
            Memo::IndexS(root)
        });
        Ok(())
    }

    fn no_wait(&mut self) -> &mut NoWait {
        &mut self.no_wait
    }

    fn keep_only(&mut self, savepoint: usize, page: PageId) {
        let since = self.memo.split_off(savepoint);
        let is_page = |m: &Memo| matches!(m, Memo::Page(p, _) if *p == page);
        self.memo.extend(since.into_iter().filter(is_page));
    }

    fn modify_clock(&self, page: PageId) -> ModifyClock {
        (0, self.clocks.get(&page).copied().unwrap_or(0))
    }

    fn access_time(&self, _page: PageId) -> u32 {
        0
    }

    fn modify_clock_inc(&mut self, page: PageId) {
        *self.clocks.entry(page).or_default() += 1;
    }

    fn lock_sys(&self) -> Option<LockSys> {
        self.lock_sys.clone()
    }

    fn page_zip(
        &self,
        page: PageId,
    ) -> Result<(&[u8], Option<&PageZipDes>), DbErr> {
        if self.page_latch(page).is_none() {
            return Err(not_latched(self, page));
        }
        self.spaces.page_and_zip(page.space_id, page.page_no)
    }
}

impl<P: BufferPool, L: MtrLogSink> BtrIo for Mtr<'_, P, L> {
    async fn lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> Result<(), DbErr> {
        Mtr::lock_index(self, index, exclusive).await
    }

    fn release_index(&mut self, root: PageId) {
        Mtr::release_index(self, root)
    }

    fn index_latch(&self, root: PageId) -> Option<bool> {
        Mtr::index_latch(self, root)
    }

    async fn commit_to_savepoint(
        &mut self,
        savepoint: usize,
    ) -> Result<(), DbErr> {
        Mtr::commit_to_savepoint(self, savepoint).await
    }

    fn max_log_of_values(&self) -> u64 {
        Mtr::max_log_of_values(self)
    }

    #[inline]
    fn try_lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> Result<(), Stop> {
        Mtr::try_lock_index(self, index, exclusive)
    }

    fn no_wait(&mut self) -> &mut NoWait {
        &mut self.no_wait
    }

    #[inline]
    fn keep_only(&mut self, savepoint: usize, page: PageId) {
        Mtr::keep_only(self, savepoint, page)
    }

    #[inline]
    fn modify_clock(&self, page: PageId) -> ModifyClock {
        self.slot_of(page).map_or((0, 0), |s| Mtr::modify_clock(self, s))
    }

    fn access_time(&self, page: PageId) -> u32 {
        self.slot_of(page).map_or(0, |s| Mtr::access_time(self, s))
    }

    fn set_for_rows(&mut self, for_rows: bool) {
        self.for_rows = for_rows;
    }

    fn modify_clock_inc(&mut self, page: PageId) {
        if let Some(s) = self.slot_of(page) {
            Mtr::modify_clock_inc(self, s)
        }
    }

    fn lock_sys(&self) -> Option<LockSys> {
        self.env().and_then(|e| e.lock_sys.clone())
    }

    fn page_zip(
        &self,
        page: PageId,
    ) -> Result<(&[u8], Option<&PageZipDes>), DbErr> {
        let s = self.slot_of(page).ok_or_else(|| not_latched(self, page))?;
        Ok((self.bytes(s), self.zip(s)))
    }

    fn ibuf_hooks(&self) -> Option<Arc<dyn IbufHooks>> {
        self.env().and_then(|e| e.ibuf_hooks())
    }

    fn cannot_grow(&self) -> bool {
        self.cannot_grow
    }

    fn take_frames(&mut self) -> FreeFrames<'_> {
        std::mem::take(&mut self.frames)
    }

    /// A nested mini-transaction writes the bitmap page and commits
    /// first, unless this one already latches the bitmap page: then it
    /// is written here if X-latched (the bits change atomically with the
    /// page), and left alone if S-latched (a nested X latch would wait
    /// for this mini-transaction).
    async fn ibuf_set_free_bits_separately(
        &mut self,
        page: PageId,
        val: u8,
    ) -> Result<(), DbErr> {
        use crate::ibuf::{ibuf0bitmap, ibuf0types::IBUF_BITMAP_FREE};
        #[cfg(test)]
        if is_planted(Plant::FreeBitsNotLowered) {
            return Ok(());
        }
        let zip_size = FilePages::space_zip_size(self, page.space_id)?;
        let bm = ibuf0bitmap::ibuf_bitmap_page_id(zip_size, page);
        match self.latch_of(bm) {
            Some(LatchMode::Exclusive) => {
                let bit = IBUF_BITMAP_FREE;
                ibuf0bitmap::ibuf_bitmap_set_bits_held(self, page, bit, val)?;
                Ok(())
            }
            Some(LatchMode::Shared) => Ok(()),
            None => {
                // An error leaves the bits too high for what this one has
                // changed, so it counts as one of this one.
                let r = loop {
                    let mut m = self.nested();
                    let r = waiting(&mut m, |io| {
                        let bit = IBUF_BITMAP_FREE;
                        ibuf0bitmap::ibuf_bitmap_set_bits(io, page, bit, val)
                    })
                    .await;
                    let r = match r {
                        Ok(_) => m.commit().await.map(|_| ()),
                        Err(e) => Err(e),
                    };
                    if !self.waits_on(&r) {
                        break r;
                    }
                };
                self.accessed(r)
            }
        }
    }
}
