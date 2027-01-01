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
    btr::btr0io::not_latched,
    buf::pool::{BufferPool, LatchMode},
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId},
    log::log0recv::MlogRecord,
    mtr::{
        mtr0mtr::{Mtr, MtrLogSink, MtrPage},
        mtr0stop::{Kept, Stop},
        mtr0types::MtrLogMode,
    },
    ut::ut0sync::yield_now,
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

/// What [`FilePages::try_hold`] returns.
pub struct Held<'a> {
    pub frame: &'a [u8],
    /// The latch on the page.
    pub latch: PageLatch,
    /// Whether it was taken just now.
    pub is_new: bool,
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

    /// [`latch_page`](Self::latch_page), if that takes no waiting and no
    /// read. The page doesn't count as used before
    /// [`keep_only`](crate::btr::btr0io::BtrIo::keep_only).
    fn try_latch(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), Stop>;

    /// The frame of `page`, which is [latched](Self::try_latch) first if this
    /// mini-transaction holds no latch on it.
    fn try_hold(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<Held<'_>, Stop> {
        let before = self.page_latch(page);
        if before.is_none() {
            self.try_latch(page, latch)?;
        }
        Ok(Held {
            frame: self.held(page)?,
            latch: before.unwrap_or(latch),
            is_new: before.is_none(),
        })
    }

    /// The frame of `page`, which this mini-transaction has latched. For
    /// functions that never wait. It is an error if the page isn't latched.
    fn held(&mut self, page: PageId) -> Result<&[u8], DbErr>;

    /// [`held`](Self::held) for logged modification, if it is X-latched.
    fn held_mut(&mut self, page: PageId) -> Result<MtrPage<'_>, DbErr>;

    /// [`page`](Self::page), if that takes no waiting and no read.
    fn try_page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], Stop> {
        let id = PageId { space_id: space, page_no };
        Ok(self.try_hold(id, PageLatch::X)?.frame)
    }

    /// [`page_mut`](Self::page_mut), if that takes no waiting and no read.
    fn try_page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, Stop> {
        let id = PageId { space_id: space, page_no };
        self.try_latch(id, PageLatch::X)?;
        Ok(self.held_mut(id)?)
    }

    /// `mtr_set_savepoint`: marks the latches this mini-transaction holds
    /// now. None of them may be released before the end of what comes after.
    fn savepoint(&self) -> usize;

    /// Releases what was latched since `savepoint`. Nothing was changed since.
    fn release_since(&mut self, savepoint: usize);

    /// Waits for what a plain function needs, and latches nothing. If that was a
    /// page, it stays in the pool until [`forget_kept`](Self::forget_kept). In
    /// memory, nothing has to be waited for. Only for [`waiting`].
    fn wait_for(
        &mut self,
        stop: Stop,
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        async {
            match stop {
                Stop::Turn => yield_now().await,
                Stop::Failed(e) => return Err(e),
                _ => {}
            }
            Ok(())
        }
    }

    /// Lets the pages go that [`wait_for`](Self::wait_for) has kept.
    fn forget_kept(&mut self) {}

    /// How many records this mini-transaction has logged.
    fn n_logged(&self) -> usize {
        0
    }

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
    /// changes, and commits also after an error. After the first change, any
    /// error leaves half a change, and the engine stops instead
    /// ([`change_failed`](Self::change_failed)). An error before that stays one
    /// of the caller.
    fn commit_after<T>(
        &mut self,
        r: &Result<T, DbErr>,
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        self.stop_after(r);
        self.commit()
    }

    /// The check of [`commit_after`](Self::commit_after), without the commit.
    fn stop_after<T>(&self, r: &Result<T, DbErr>) {
        if let Err(e) = r {
            self.change_failed(e);
        }
    }

    /// Something ended with the error `e`. If this mini-transaction has changed
    /// something, and nobody has said that it is [whole](Self::whole_after), it
    /// is half a change, and the engine stops.
    fn change_failed(&self, e: &DbErr) {
        if self.has_half_change() {
            self.stop_engine(&format!(
                "{e} in the middle of a mini-transaction"
            ));
        }
    }

    /// The end of each step, which returned `r` and had logged `n` records
    /// before: 0, unless its caller had a mini-transaction already. If it
    /// failed or stopped after its first change, the engine stops. Nobody
    /// commits that change, waits, or calls the step again.
    fn end_of_step<T>(&self, r: Result<T, Stop>, n: usize) -> Result<T, Stop> {
        let has_changed = self.n_logged() > n;
        match r {
            Err(Stop::Failed(e)) => {
                if has_changed || n == 0 {
                    self.change_failed(&e);
                }
                Err(Stop::Failed(e))
            }
            // Also a change of the caller, or one that isn't logged.
            Err(stop) if has_changed || self.has_half_change() => {
                self.stop_engine(&format!("{stop:?} after a change"));
                debug_assert!(false, "{stop:?} after a change");
                Err(Stop::Failed(DbErr::Error))
            }
            r => r,
        }
    }

    /// Whether this mini-transaction has changed something that isn't
    /// [whole](Self::whole_after) yet. In memory there is no engine that could
    /// stop.
    fn has_half_change(&self) -> bool {
        false
    }

    /// Says that the last operation has left a change that can stay without
    /// what follows, although the caller may end with an error now. `was_half`
    /// is what [`has_half_change`](Self::has_half_change) said before the
    /// operation: it doesn't complete what others have begun.
    fn whole_after(&mut self, was_half: bool) {
        let _ = was_half;
    }

    /// Nothing works any more until the next start.
    fn stop_engine(&self, why: &str) {
        let _ = why;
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

/// Runs the plain function `f` in an async caller: waits for what it stops for,
/// and calls it again. Before each wait, everything is released that `f` has
/// latched, and the pages that were waited for only stay in the pool. So this
/// waits with the latches that `io` had before, which should be none. `f` stops
/// only before its first change ([`end_of_step`](FilePages::end_of_step)).
///
/// [`PageEnv::step`](crate::mtr::mtr0env::PageEnv::step) is this with a
/// mini-transaction for each try.
pub async fn waiting<P: FilePages + ?Sized, T: Send>(
    io: &mut P,
    f: impl FnMut(&mut P) -> Result<T, Stop> + Send,
) -> Result<T, DbErr> {
    let r = try_until_done(io, f).await;
    io.forget_kept();
    r
}

async fn try_until_done<P: FilePages + ?Sized, T: Send>(
    io: &mut P,
    mut f: impl FnMut(&mut P) -> Result<T, Stop> + Send,
) -> Result<T, DbErr> {
    let n = io.n_logged();
    let savepoint = io.savepoint();
    #[cfg(debug_assertions)]
    let mut stops = Vec::new();
    loop {
        let r = f(io);
        match io.end_of_step(r, n) {
            Ok(t) => return Ok(t),
            Err(Stop::Failed(e)) => return Err(e),
            Err(stop) => {
                #[cfg(debug_assertions)]
                {
                    stops.push(stop.clone());
                    let last = &stops[stops.len().saturating_sub(5)..];
                    assert!(
                        stops.len() < 10_000,
                        "it goes in circles: {last:?}"
                    );
                }
                io.release_since(savepoint);
                io.wait_for(stop).await?;
            }
        }
    }
}

impl From<LatchMode> for PageLatch {
    fn from(l: LatchMode) -> Self {
        match l {
            LatchMode::Exclusive => PageLatch::X,
            LatchMode::Shared => PageLatch::S,
        }
    }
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

    #[inline]
    fn held(&mut self, page: PageId) -> Result<&[u8], DbErr> {
        let s = self.slot_of(page);
        debug_assert!(s.is_some(), "{page} isn't latched");
        Ok(self.bytes(s.ok_or(DbErr::Error)?))
    }

    #[inline]
    fn try_latch(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), Stop> {
        if let held @ Some(_) = self.page_latch(page) {
            debug_assert!(held >= Some(latch), "S -> X upgrade of {page}");
            return match held >= Some(latch) {
                true => Ok(()),
                false => Err(DbErr::Error.into()),
            };
        }
        self.try_latch_new(page, latch).map(|_| ())
    }

    #[inline(always)]
    fn try_hold(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<Held<'_>, Stop> {
        let (slot, latch, is_new) = match self.slot_of(page) {
            Some(s) => (s, self.latch_at(s).into(), false),
            None => (self.try_latch_new(page, latch)?, latch, true),
        };
        Ok(Held { frame: self.bytes(slot), latch, is_new })
    }

    fn held_mut(&mut self, page: PageId) -> Result<MtrPage<'_>, DbErr> {
        match self.slot_of(page) {
            Some(s) if self.latch_at(s) == LatchMode::Exclusive => {
                Ok(Mtr::page_mut(self, s))
            }
            _ => Err(not_latched(self, page)),
        }
    }

    #[inline]
    fn try_page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, Stop> {
        let page = PageId { space_id: space, page_no };
        let slot = match self.slot_of(page) {
            Some(s) if self.latch_at(s) == LatchMode::Exclusive => s,
            Some(_) => {
                debug_assert!(false, "S -> X upgrade of {page}");
                return Err(DbErr::Error.into());
            }
            None => self.try_latch_new(page, PageLatch::X)?,
        };
        Ok(Mtr::page_mut(self, slot))
    }

    fn savepoint(&self) -> usize {
        Mtr::savepoint(self)
    }

    fn release_since(&mut self, savepoint: usize) {
        let nowhere = PageId { space_id: u32::MAX, page_no: u32::MAX };
        self.keep_only(savepoint, nowhere);
    }

    async fn wait_for(&mut self, stop: Stop) -> Result<(), DbErr> {
        Mtr::wait_for(self, stop).await
    }

    fn forget_kept(&mut self) {
        self.kept = Kept::default();
    }

    fn n_logged(&self) -> usize {
        self.n_log_recs()
    }

    fn page_latch(&self, page: PageId) -> Option<PageLatch> {
        self.latch_of(page).map(PageLatch::from)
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

    fn has_half_change(&self) -> bool {
        Mtr::has_half_change(self)
    }

    fn whole_after(&mut self, was_half: bool) {
        Mtr::whole_after(self, was_half);
    }

    fn stop_engine(&self, why: &str) {
        if let Some(env) = self.env() {
            env.stop(why);
        }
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
