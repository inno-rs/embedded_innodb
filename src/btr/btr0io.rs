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

pub use crate::fut::fut0fut::PageLatch;
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    buf::pool::{BufferPool, LatchMode, meta::ModifyClock},
    fsp::fsp0io::{FspIo, MemSpaces, SysAutoExtend},
    fut::fut0fut::FilePages,
    ibuf::IbufHooks,
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId},
    lock::lock0lock::LockSys,
    log::log0recv::MlogRecord,
    mtr::{
        mtr0mtr::{Mtr, MtrLogSink, MtrPage},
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

    /// `mtr_set_savepoint`: marks the latches this mini-transaction holds
    /// now. None of them may be released before
    /// [`commit_to_savepoint`](Self::commit_to_savepoint).
    fn savepoint(&self) -> usize;

    /// `mtr_commit` + `mtr_start`, keeping the latches held at `savepoint`
    /// (`Mtr::commit_to_savepoint`).
    fn commit_to_savepoint(
        &mut self,
        savepoint: usize,
    ) -> impl Future<Output = Result<(), DbErr>> + Send;

    /// The next mini-transaction also reserves room in the log for `bytes`
    /// of large values. No latches are held. In memory there is no log.
    fn need_room_for_values(&mut self, bytes: u64) {
        let _ = bytes;
    }

    /// The most log that the large values of one row may need.
    fn max_log_of_values(&self) -> u64 {
        u64::MAX
    }

    /// The latch of `buf_page_optimistic_get`: latches `page` and returns
    /// `true` if that takes no waiting and no read, and if this
    /// mini-transaction doesn't hold the page already.
    fn try_latch_page(&mut self, page: PageId, latch: PageLatch) -> bool;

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

    /// Logged write access to `page`, on which this mini-transaction must
    /// hold an X-latch, as with [`page_zip`](Self::page_zip).
    fn held_mut(&mut self, page: PageId) -> Result<MtrPage<'_>, DbErr>;

    /// The insert buffer, if one is started for these pages.
    fn ibuf_hooks(&self) -> Option<Arc<dyn IbufHooks>> {
        None
    }

    /// `buf_page_peek`: whether `page` is in the buffer pool (a hint).
    /// Pages of the in-memory spaces are always resident.
    fn page_resident(&self, page: PageId) -> bool {
        let _ = page;
        true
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
            crate::ibuf::ibuf0bitmap::ibuf_bitmap_set_bits(
                self,
                page,
                crate::ibuf::ibuf0types::IBUF_BITMAP_FREE,
                val,
            )
            .await
            .map(|_| ())
        }
    }
}

/// The error for the use of `page` without the latch for it. After a change,
/// it stops the engine.
fn not_latched<IO: FilePages + ?Sized>(io: &IO, page: PageId) -> DbErr {
    let latch = io.page_latch(page);
    debug_assert!(false, "{page} is used with the latch {latch:?}");
    tracing::error!(%page, ?latch, "a page is used without its latch");
    io.change_failed(&DbErr::Error);
    DbErr::Error
}

/// An in-memory [`BtrIo`]: [`MemSpaces`] plus a latch memo and modify
/// clocks.
#[derive(Default)]
pub struct MemBtr {
    /// The tablespaces.
    pub spaces: MemSpaces,
    clocks: HashMap<PageId, u64>,
    memo: Vec<Memo>,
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

impl FilePages for MemBtr {
    async fn latch_page(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), DbErr> {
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
    async fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        let id = PageId { space_id: space, page_no };
        if self.page_latch(id) == Some(PageLatch::S) {
            debug_assert!(false, "create of {id}, S-latched by this mtr");
            return Err(DbErr::Error);
        }
        if self.page_latch(id).is_none() {
            #[cfg(test)]
            self.latched.push(id);
            self.memo.push(Memo::Page(id, PageLatch::X));
        }
        self.spaces.page_create(space, page_no).await
    }

    async fn space_size(&mut self, space: SpaceId) -> Result<u32, DbErr> {
        self.spaces.space_size(space).await
    }

    async fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> Result<(bool, u32), DbErr> {
        self.spaces.extend_space(space, size_after_extend).await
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
        let root = index.root_page_id();
        match self.index_latch(root) {
            Some(true) => return Ok(()),
            Some(false) if !exclusive => return Ok(()),
            Some(false) => {
                debug_assert!(false, "index latch S -> X upgrade");
                return Err(DbErr::Error);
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

    fn savepoint(&self) -> usize {
        self.memo.len()
    }

    async fn commit_to_savepoint(
        &mut self,
        savepoint: usize,
    ) -> Result<(), DbErr> {
        self.memo.truncate(savepoint);
        self.spaces.commit_sync();
        Ok(())
    }

    fn try_latch_page(&mut self, page: PageId, latch: PageLatch) -> bool {
        let free = self.page_latch(page).is_none();
        if free {
            self.memo.push(Memo::Page(page, latch));
        }
        free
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

    fn held_mut(&mut self, page: PageId) -> Result<MtrPage<'_>, DbErr> {
        if self.page_latch(page) != Some(PageLatch::X) {
            return Err(not_latched(self, page));
        }
        self.spaces.mtr_page(page.space_id, page.page_no)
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

    fn savepoint(&self) -> usize {
        Mtr::savepoint(self)
    }

    async fn commit_to_savepoint(
        &mut self,
        savepoint: usize,
    ) -> Result<(), DbErr> {
        Mtr::commit_to_savepoint(self, savepoint).await
    }

    fn need_room_for_values(&mut self, bytes: u64) {
        Mtr::need_room_for_values(self, bytes)
    }

    fn max_log_of_values(&self) -> u64 {
        Mtr::max_log_of_values(self)
    }

    fn try_latch_page(&mut self, page: PageId, latch: PageLatch) -> bool {
        let latch = match latch {
            PageLatch::S => LatchMode::Shared,
            PageLatch::X => LatchMode::Exclusive,
        };
        self.try_get(page, latch).is_some()
    }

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

    fn held_mut(&mut self, page: PageId) -> Result<MtrPage<'_>, DbErr> {
        match self.slot_of(page) {
            Some(s) if self.latch_of(page) == Some(LatchMode::Exclusive) => {
                Ok(Mtr::page_mut(self, s))
            }
            _ => Err(not_latched(self, page)),
        }
    }

    fn ibuf_hooks(&self) -> Option<Arc<dyn IbufHooks>> {
        self.env().and_then(|e| e.ibuf_hooks())
    }

    fn page_resident(&self, page: PageId) -> bool {
        self.pool().peek(page)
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
        use crate::{
            buf::pool::LatchMode,
            ibuf::{ibuf0bitmap, ibuf0types::IBUF_BITMAP_FREE},
        };
        #[cfg(test)]
        if is_planted(Plant::FreeBitsNotLowered) {
            return Ok(());
        }
        let zip_size = FilePages::space_zip_size(self, page.space_id)?;
        let bm = ibuf0bitmap::ibuf_bitmap_page_id(zip_size, page);
        match self.latch_of(bm) {
            Some(LatchMode::Exclusive) => {
                ibuf0bitmap::ibuf_bitmap_set_bits(
                    self,
                    page,
                    IBUF_BITMAP_FREE,
                    val,
                )
                .await?;
                Ok(())
            }
            Some(LatchMode::Shared) => Ok(()),
            None => {
                // An error leaves the bits too high for what this one has
                // changed, so it counts as one of this one.
                let r = loop {
                    let mut m = self.nested();
                    let r = ibuf0bitmap::ibuf_bitmap_set_bits(
                        &mut m,
                        page,
                        IBUF_BITMAP_FREE,
                        val,
                    )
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
