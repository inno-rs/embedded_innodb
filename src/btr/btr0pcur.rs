//! The persistent B-tree cursor (`btr/btr0pcur.c`, `btr0pcur.ic`).
//!
//! A [`BtrPcur`] is a tree cursor that can give up its latches between
//! mini-transactions: [`BtrPcur::store_position`] remembers the ordering
//! prefix of the record under the cursor and the frame and modify clock of
//! its page, and [`BtrPcur::restore_position`] gets back to it — on the same
//! page without a search if the page has not changed since (the frame and
//! the modify clock are the same), otherwise by searching the tree.

use crate::{
    btr::{
        btr0blink::{btr_page_high_key, btr_page_low_key},
        btr0btr::{btr_page_get_next, btr_page_get_prev, frame},
        btr0cur::{
            BtrCur, btr_cur_open_at_index_side, btr_cur_open_at_rnd_pos,
            btr_cur_search_to_nth_level, btr_cur_try_search,
        },
        btr0io::{BtrIo, PageLatch},
        btr0types::*,
    },
    buf::pool::{BufferPool, LatchMode, meta::ModifyClock},
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{DbErr, PageId},
    mtr::mtr0mtr::{Mtr, MtrLogSink, Slot},
    page::{
        page0cur::{PAGE_CUR_G, PAGE_CUR_L, PAGE_CUR_LE},
        page0key::{
            page_rec_cmp, page_rec_get_offsets, page_rec_prefix_to_dtuple,
        },
        page0page::{
            page_get_high_key, page_get_infimum_rec, page_get_n_recs,
            page_get_supremum_rec, page_get_user_recs, page_has_prefixes,
            page_is_salvaged, page_rec_get_next, page_rec_get_prev,
            page_rec_is_infimum, page_rec_is_supremum,
        },
    },
    rem::{
        rem0rec::{rec_copy_prefix_to_dtuple, rec_get_n_fields_old},
        rem0types::{DICT_UNIVERSAL, IndexDef},
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    btr::{btr0blink_shuttle_tests, btr0shuttle_tests},
    row::row0shuttle_tests,
    tests::test0shuttle::bug_is_planted,
};

/// `btr_pcur_t::rel_pos`: where the cursor was relative to the stored
/// record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelPos {
    /// `BTR_PCUR_ON`: on the record.
    On,
    /// `BTR_PCUR_BEFORE`: on the infimum before it.
    Before,
    /// `BTR_PCUR_AFTER`: on the supremum after it.
    After,
    /// `BTR_PCUR_BEFORE_FIRST_IN_TREE`: before the first record of an
    /// empty tree.
    BeforeFirstInTree,
    /// `BTR_PCUR_AFTER_LAST_IN_TREE`: after the last record of an empty
    /// tree.
    AfterLastInTree,
}

/// `btr_pcur_t::pos_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosState {
    /// `BTR_PCUR_NOT_POSITIONED`.
    NotPositioned,
    /// `BTR_PCUR_IS_POSITIONED`: positioned, with the page latched.
    IsPositioned,
    /// `BTR_PCUR_WAS_POSITIONED`: positioned before, latches released.
    WasPositioned,
}

/// No page has this modify clock.
const NO_CLOCK: ModifyClock = (0, u64::MAX);

/// The stored position (`old_rec`, `rel_pos`, `block_when_stored`,
/// `modify_clock`).
#[derive(Clone, Debug)]
pub(crate) struct Stored {
    /// The ordering prefix of the record, or `None` in an empty tree, or if
    /// the page is `salvaged` and the record can't be parsed, or if it is
    /// still missing ([`BtrPcur::needs_key`]).
    old_rec: Option<DTuple>,
    rel_pos: RelPos,
    page: PageId,
    modify_clock: ModifyClock,
    /// The page is damaged ([`page_is_salvaged`]). A search might not find the
    /// record again, but the page doesn't change.
    salvaged: bool,
}

/// `btr_pcur_t`: a persistent cursor.
#[derive(Clone, Debug)]
pub struct BtrPcur {
    /// The tree cursor.
    pub btr_cur: BtrCur,
    /// `latch_mode`: `BTR_SEARCH_LEAF`, `BTR_MODIFY_LEAF`, ... or
    /// `BTR_NO_LATCHES` when detached.
    pub latch_mode: usize,
    /// `search_mode` of the last open.
    pub search_mode: usize,
    /// `pos_state`.
    pub pos_state: PosState,
    stored: Option<Stored>,
}

impl BtrPcur {
    /// `btr_pcur_create` + `btr_pcur_init`: a cursor on `index`, not
    /// positioned.
    pub fn new(index: &IndexDef) -> Self {
        BtrPcur {
            btr_cur: BtrCur::for_index(index),
            latch_mode: BTR_NO_LATCHES,
            search_mode: PAGE_CUR_G,
            pos_state: PosState::NotPositioned,
            stored: None,
        }
    }

    /// The page the cursor is on.
    pub fn page(&self) -> PageId {
        self.btr_cur.page
    }

    /// The record the cursor is on (an offset in its page).
    pub fn rec(&self) -> usize {
        self.btr_cur.rec
    }

    /// `btr_pcur_get_up_match`.
    pub fn up_match(&self) -> usize {
        self.btr_cur.up_match
    }

    /// `btr_pcur_get_low_match`.
    pub fn low_match(&self) -> usize {
        self.btr_cur.low_match
    }

    /// `btr_pcur_get_rel_pos`.
    pub fn rel_pos(&self) -> Option<RelPos> {
        self.stored.as_ref().map(|s| s.rel_pos)
    }

    /// Whether a position is stored (`old_stored == BTR_PCUR_OLD_STORED`).
    pub fn is_stored(&self) -> bool {
        self.stored.is_some()
    }

    /// `btr_pcur_open_func`: searches the leaf level with `mode` and
    /// `latch_mode`.
    pub async fn open<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        tuple: &DTuple,
        mode: usize,
        latch_mode: usize,
    ) -> Result<(), DbErr> {
        self.stored = None;
        self.open_with_no_init(io, index, tuple, mode, latch_mode).await
    }

    /// `btr_pcur_open_with_no_init_func`.
    pub async fn open_with_no_init<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        tuple: &DTuple,
        mode: usize,
        latch_mode: usize,
    ) -> Result<(), DbErr> {
        self.latch_mode =
            latch_mode & !(BTR_INSERT | BTR_ESTIMATE | BTR_IGNORE_SEC_UNIQUE);
        self.search_mode = mode;
        btr_cur_search_to_nth_level(
            io,
            index,
            0,
            tuple,
            mode,
            latch_mode,
            &mut self.btr_cur,
        )
        .await?;
        self.pos_state = PosState::IsPositioned;
        self.stored = None;
        Ok(())
    }

    /// [`Self::open_with_no_init`] with `BTR_SEARCH_LEAF`, if that takes no
    /// waiting and no read ([`btr_cur_try_search`]).
    pub(crate) fn try_open<P: BufferPool, L: MtrLogSink>(
        &mut self,
        mtr: &mut Mtr<'_, P, L>,
        index: &IndexDef,
        tuple: &DTuple,
        mode: usize,
    ) -> Result<Option<Slot>, DbErr> {
        self.latch_mode = BTR_SEARCH_LEAF;
        self.search_mode = mode;
        let cur = &mut self.btr_cur;
        let leaf = btr_cur_try_search(mtr, index, tuple, mode, cur)?;
        if leaf.is_some() {
            self.pos_state = PosState::IsPositioned;
            self.stored = None;
        }
        Ok(leaf)
    }

    /// The leaf of the stored record, latched exclusively, if the record is
    /// still in the same place, and that takes no waiting and no read. After
    /// `None`, `mtr` may have latched the leaf.
    pub(crate) fn try_latch_record<P: BufferPool, L: MtrLogSink>(
        &self,
        mtr: &mut Mtr<'_, P, L>,
    ) -> Option<Slot> {
        let s = self.stored.as_ref()?;
        if s.rel_pos != RelPos::On
            || s.salvaged
            || self.pos_state == PosState::NotPositioned
        {
            return None;
        }
        let leaf = mtr.try_get(s.page, LatchMode::Exclusive)?;
        (mtr.modify_clock(leaf) == s.modify_clock).then_some(leaf)
    }

    /// `btr_pcur_open_at_index_side`: before the first (`from_left`) or
    /// after the last record of the index.
    pub async fn open_at_index_side<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        from_left: bool,
        index: &IndexDef,
        latch_mode: usize,
    ) -> Result<(), DbErr> {
        self.latch_mode = latch_mode;
        self.search_mode = if from_left { PAGE_CUR_G } else { PAGE_CUR_L };
        btr_cur_open_at_index_side(
            io,
            from_left,
            index,
            latch_mode,
            &mut self.btr_cur,
        )
        .await?;
        self.pos_state = PosState::IsPositioned;
        self.stored = None;
        Ok(())
    }

    /// `btr_pcur_open_at_rnd_pos`: on a randomly chosen record of the
    /// index (see [`btr_cur_open_at_rnd_pos`]); the search mode becomes
    /// `PAGE_CUR_G` and no position is stored.
    // ref: include/btr0pcur.ic btr_pcur_open_at_rnd_pos_func
    pub async fn open_at_rnd_pos<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        latch_mode: usize,
    ) -> Result<(), DbErr> {
        self.latch_mode = latch_mode;
        self.search_mode = PAGE_CUR_G;
        btr_cur_open_at_rnd_pos(io, index, latch_mode, &mut self.btr_cur)
            .await?;
        self.pos_state = PosState::IsPositioned;
        self.stored = None;
        Ok(())
    }

    /// `btr_pcur_open_on_user_rec_func` for `PAGE_CUR_GE` / `PAGE_CUR_G`:
    /// on the first user record satisfying the search, or after the last
    /// in the tree.
    pub async fn open_on_user_rec<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        tuple: &DTuple,
        mode: usize,
        latch_mode: usize,
    ) -> Result<(), DbErr> {
        if mode != PAGE_CUR_G && mode != crate::page::page0cur::PAGE_CUR_GE {
            // 1.0.6: "Not implemented yet".
            return Err(DbErr::Error);
        }
        self.open(io, index, tuple, mode, latch_mode).await?;
        if self.is_after_last_on_page() {
            self.move_to_next_user_rec(io).await?;
        }
        Ok(())
    }

    /// `btr_pcur_close`.
    pub fn close(&mut self) {
        self.stored = None;
        self.latch_mode = BTR_NO_LATCHES;
        self.pos_state = PosState::NotPositioned;
    }

    /// `btr_pcur_is_before_first_on_page`.
    pub fn is_before_first_on_page(&self) -> bool {
        page_rec_is_infimum(self.btr_cur.rec)
    }

    /// `btr_pcur_is_after_last_on_page`.
    pub fn is_after_last_on_page(&self) -> bool {
        page_rec_is_supremum(self.btr_cur.rec)
    }

    /// `btr_pcur_is_on_user_rec`.
    pub fn is_on_user_rec(&self) -> bool {
        !self.is_before_first_on_page() && !self.is_after_last_on_page()
    }

    /// `btr_pcur_is_before_first_in_tree`.
    pub async fn is_before_first_in_tree<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
    ) -> Result<bool, DbErr> {
        Ok(btr_page_get_prev(frame(io, self.btr_cur.page).await?) == FILL_NULL
            && self.is_before_first_on_page())
    }

    /// `btr_pcur_is_after_last_in_tree`.
    pub async fn is_after_last_in_tree<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
    ) -> Result<bool, DbErr> {
        Ok(btr_page_get_next(frame(io, self.btr_cur.page).await?) == FILL_NULL
            && self.is_after_last_on_page())
    }

    /// `btr_pcur_move_to_next_on_page`.
    pub async fn move_to_next_on_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        self.btr_cur.rec = page_rec_get_next(
            frame(io, self.btr_cur.page).await?,
            self.btr_cur.rec,
        )?;
        self.stored = None;
        Ok(())
    }

    /// To the record `rec` of the same page, for a caller that has the page.
    #[inline]
    pub(crate) fn go_to(&mut self, rec: usize) {
        self.btr_cur.rec = rec;
        self.stored = None;
    }

    /// `btr_pcur_move_to_prev_on_page`.
    pub async fn move_to_prev_on_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        self.btr_cur.rec = page_rec_get_prev(
            frame(io, self.btr_cur.page).await?,
            self.btr_cur.rec,
        )?;
        self.stored = None;
        Ok(())
    }

    /// `btr_pcur_move_to_last_on_page`: on the supremum of the page.
    pub async fn move_to_last_on_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        self.btr_cur.rec =
            page_get_supremum_rec(frame(io, self.btr_cur.page).await?);
        self.stored = None;
        Ok(())
    }

    /// `btr_pcur_move_to_next_user_rec`: to the next user record in the
    /// tree, crossing pages. Returns `false` (cursor after the last in the
    /// tree) if there is none.
    pub async fn move_to_next_user_rec<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<bool, DbErr> {
        self.stored = None;
        loop {
            if self.is_after_last_on_page() {
                if self.is_after_last_in_tree(io).await? {
                    return Ok(false);
                }
                self.move_to_next_page(io).await?;
            } else {
                self.move_to_next_on_page(io).await?;
            }
            if self.is_on_user_rec() {
                return Ok(true);
            }
        }
    }

    /// `btr_pcur_move_to_prev_user_rec`.
    pub async fn move_to_prev_user_rec<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<bool, DbErr> {
        self.stored = None;
        loop {
            if self.is_before_first_on_page() {
                if self.is_before_first_in_tree(io).await? {
                    return Ok(false);
                }
                self.move_backward_from_page(io, index).await?;
            } else {
                self.move_to_prev_on_page(io).await?;
            }
            if self.is_on_user_rec() {
                return Ok(true);
            }
        }
    }

    /// `btr_pcur_move_to_next`: to the next record (possibly the infimum
    /// of the next page). Returns `false` if the cursor was after the last
    /// record of the tree.
    pub async fn move_to_next<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<bool, DbErr> {
        self.stored = None;
        if self.is_after_last_on_page() {
            if self.is_after_last_in_tree(io).await? {
                return Ok(false);
            }
            self.move_to_next_page(io).await?;
            return Ok(true);
        }
        self.move_to_next_on_page(io).await?;
        Ok(true)
    }

    /// `btr_pcur_move_to_prev`.
    pub async fn move_to_prev<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<bool, DbErr> {
        self.stored = None;
        if self.is_before_first_on_page() {
            if self.is_before_first_in_tree(io).await? {
                return Ok(false);
            }
            self.move_backward_from_page(io, index).await?;
            return Ok(true);
        }
        self.move_to_prev_on_page(io).await?;
        Ok(true)
    }

    /// `btr_pcur_move_to_next_page`: from the supremum of a page to the
    /// infimum of the next one, latching the next page before releasing
    /// this one.
    pub async fn move_to_next_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        if self.pos_state != PosState::IsPositioned
            || self.latch_mode == BTR_NO_LATCHES
        {
            return Err(DbErr::Error);
        }
        debug_assert!(self.is_after_last_on_page());
        self.stored = None;
        let page = self.btr_cur.page;
        let next_no = btr_page_get_next(frame(io, page).await?);
        if next_no == FILL_NULL {
            return Err(DbErr::Corruption);
        }
        let next = PageId { space_id: page.space_id, page_no: next_no };
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(btr0shuttle_tests::RELEASE_FIRST) {
            io.release_page(page);
            for _ in 0..20 {
                crate::ut::ut0sync::yield_now().await;
            }
        }
        io.latch_page(next, PageLatch::from_rw(self.latch_mode)).await?;
        let inf = page_get_infimum_rec(frame(io, next).await?);
        io.release_page(page);
        self.btr_cur.low = None;
        self.btr_cur.page = next;
        self.btr_cur.rec = inf;
        // If all pages are in the pool, a scan never waits. A task that waits
        // for the page released above would then wait for the end of the scan,
        // because Tokio runs it on the same thread.
        tokio::task::coop::consume_budget().await;
        Ok(())
    }

    /// `btr_pcur_move_backward_from_page`: from the infimum of a page to
    /// the previous one. Pages must be latched left to right, so it commits
    /// the mini-transaction first. Then it searches for the last key below
    /// the lower limit of the page ([`BtrCur::low`]). The link to the
    /// previous page isn't used.
    ///
    /// The limit isn't known if the cursor came to the page from the left,
    /// or by a search that didn't keep it. In the prefix format the link can
    /// be wrong, so it takes the low key that a truncated page has stored, or
    /// searches for the limit first (`find_low`). In the
    /// other formats it does what 1.0.6 does: it stores the position and
    /// restores it with `BTR_SEARCH_PREV` / `BTR_MODIFY_PREV`, which follows
    /// the link.
    pub async fn move_backward_from_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<(), DbErr> {
        if self.pos_state != PosState::IsPositioned {
            return Err(DbErr::Error);
        }
        debug_assert!(self.is_before_first_on_page());
        let latch_mode = self.latch_mode;
        let latch_mode2 = match latch_mode {
            BTR_SEARCH_LEAF => BTR_SEARCH_PREV,
            BTR_MODIFY_LEAF => BTR_MODIFY_PREV,
            _ => return Err(DbErr::Error),
        };
        self.btr_cur.keep_low = true;
        if let Some(low) = self.btr_cur.low.take() {
            return self.move_below(io, index, &low).await;
        }
        if page_is_salvaged(frame(io, self.btr_cur.page).await?) {
            let low = self.find_low_of_salvaged(io, index).await?;
            return self.move_below(io, index, &low).await;
        }
        let p = frame(io, self.btr_cur.page).await?;
        if page_has_prefixes(p) {
            if let Some(low) = btr_page_low_key(p, index)? {
                return self.move_below(io, index, &low).await;
            }
            if self.find_low(io, index).await?
                && let Some(low) = self.btr_cur.low.take()
            {
                self.move_below(io, index, &low).await?;
            }
            return Ok(());
        }
        self.store_position(io, index).await?;
        io.commit().await?;
        self.restore_position(io, index, latch_mode2).await?;
        let page = self.btr_cur.page;
        let prev_no = btr_page_get_prev(frame(io, page).await?);
        if prev_no != FILL_NULL {
            let left = self.btr_cur.left_page.ok_or(DbErr::Corruption)?;
            let at_left_end = self.is_before_first_on_page();
            #[cfg(all(test, innodb_shuttle))]
            let at_left_end =
                at_left_end || bug_is_planted(btr0shuttle_tests::SKIP_ROWS);
            if at_left_end {
                io.release_page(page);
                let sup = page_get_supremum_rec(frame(io, left).await?);
                self.btr_cur.low = None;
                self.btr_cur.page = left;
                self.btr_cur.rec = sup;
            } else {
                // The restored cursor is not on an infimum: the latch on
                // the left page is not needed.
                io.release_page(left);
            }
        }
        self.latch_mode = latch_mode;
        self.stored = None;
        Ok(())
    }

    /// [`find_low`](Self::find_low) for a damaged page: searches for one of
    /// its keys that leads to it, and returns the limit.
    async fn find_low_of_salvaged<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<DTuple, DbErr> {
        let (latch_mode, search_mode) = (self.latch_mode, self.search_mode);
        let page = self.btr_cur.page;
        let p = frame(io, page).await?;
        let n = index.n_unique_in_tree();
        let keys: Vec<DTuple> = page_get_user_recs(p)?
            .into_iter()
            .filter(|&r| page_rec_get_offsets(p, r, index, usize::MAX).is_ok())
            .filter_map(|r| page_rec_prefix_to_dtuple(p, r, index, n).ok())
            .collect();
        for key in keys {
            io.commit().await?;
            self.open_with_no_init(io, index, &key, PAGE_CUR_LE, latch_mode)
                .await?;
            self.search_mode = search_mode;
            if self.btr_cur.page == page
                && let Some(low) = self.btr_cur.low.take()
            {
                self.btr_cur.rec =
                    page_get_infimum_rec(frame(io, page).await?);
                return Ok(low);
            }
        }
        Err(DbErr::Corruption)
    }

    /// Searches again for the infimum that the cursor is on, so that the
    /// limit of its page gets known. Commits the mini-transaction first.
    /// Returns whether the cursor is on an infimum again. If not, others have
    /// inserted rows or merged the page in between, and it is on the last
    /// record before its old position.
    async fn find_low<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<bool, DbErr> {
        let (latch_mode, search_mode) = (self.latch_mode, self.search_mode);
        self.store_position(io, index).await?;
        let stored = self.stored.take().ok_or(DbErr::Corruption)?;
        io.commit().await?;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(btr0blink_shuttle_tests::TURN_SKIPS_ROWS) {
            for _ in 0..20 {
                crate::ut::ut0sync::yield_now().await;
            }
        }
        if let Some(next) = &stored.old_rec {
            // The first record, or the high key of an empty leaf.
            self.open_with_no_init(io, index, next, PAGE_CUR_L, latch_mode)
                .await?;
        } else {
            // The last leaf, and it is empty.
            self.open_at_index_side(io, false, index, latch_mode).await?;
            let p = frame(io, self.btr_cur.page).await?;
            if page_get_n_recs(p) == 0 {
                self.btr_cur.rec = page_get_infimum_rec(p);
            }
        }
        self.search_mode = search_mode;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(btr0blink_shuttle_tests::TURN_SKIPS_ROWS) {
            let p = frame(io, self.btr_cur.page).await?;
            self.btr_cur.rec = page_get_infimum_rec(p);
        }
        Ok(self.is_before_first_on_page())
    }

    /// The step of [`move_backward_from_page`](Self::move_backward_from_page)
    /// for a page with the lower limit `low`.
    ///
    /// It ends on the same record as 1.0.6, because it matters for locking
    /// reads: with READ COMMITTED they lock a supremum that they pass. If the
    /// first record of the page has the key `low`, 1.0.6 ends on the last
    /// record of the previous page, otherwise on its supremum. On an empty
    /// page it ends on the supremum, because that has the lock of the gap.
    ///
    /// In the prefix format, `low` doesn't tell whether the first record is
    /// gone, because it can be shorter than any key. There it ends on the last
    /// record as long as the page has a record.
    async fn move_below<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        low: &DTuple,
    ) -> Result<(), DbErr> {
        let (latch_mode, search_mode) = (self.latch_mode, self.search_mode);
        let p = frame(io, self.btr_cur.page).await?;
        let first = page_rec_get_next(p, self.btr_cur.rec)?;
        let on_supremum = page_rec_is_supremum(first)
            || page_is_salvaged(p)
            || !page_has_prefixes(p) && {
                let offsets =
                    page_rec_get_offsets(p, first, index, usize::MAX)?;
                page_rec_cmp(low, p, first, &offsets) != 0
            };
        io.commit().await?;
        self.open_with_no_init(io, index, low, PAGE_CUR_L, latch_mode).await?;
        self.search_mode = search_mode;
        let p = frame(io, self.btr_cur.page).await?;
        if page_get_n_recs(p) == 0 || page_is_salvaged(p) {
            self.btr_cur.rec = page_get_supremum_rec(p);
        } else if on_supremum && self.is_on_user_rec() {
            let next = page_rec_get_next(p, self.btr_cur.rec)?;
            if page_rec_is_supremum(next) {
                self.btr_cur.rec = next;
            }
        }
        Ok(())
    }

    /// `btr_pcur_store_position`: remembers the ordering prefix of the
    /// record under the cursor (or of its neighbour if the cursor is on
    /// the infimum or supremum) and the page's modify clock.
    pub async fn store_position<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<(), DbErr> {
        if self.pos_state != PosState::IsPositioned
            || self.latch_mode == BTR_NO_LATCHES
        {
            return Err(DbErr::Error);
        }
        let page = self.btr_cur.page;
        debug_assert!(matches!(
            io.page_latch(page),
            Some(PageLatch::S | PageLatch::X)
        ));
        let clock = io.modify_clock(page);
        self.store(frame(io, page).await?, clock, index)
    }

    /// The page of a position on a user record, and the clock that it still
    /// has if the cursor can go on there without a search.
    pub(crate) fn place(&self) -> Option<(PageId, ModifyClock)> {
        let s = self.stored.as_ref()?;
        let is_place = s.rel_pos == RelPos::On
            && !s.salvaged
            && self.pos_state != PosState::NotPositioned;
        is_place.then_some((s.page, s.modify_clock))
    }

    /// Takes the stored position and the record, for [`Self::put_back`].
    pub(crate) fn take_place(&mut self) -> (usize, Option<Stored>) {
        (self.btr_cur.rec, self.stored.take())
    }

    /// Back to where the cursor was on this page.
    pub(crate) fn put_back(&mut self, place: (usize, Option<Stored>)) {
        (self.btr_cur.rec, self.stored) = place;
    }

    /// [`Self::store_position`] on a user record of the page with the frame
    /// `p` and the clock `modify_clock`, but without the key of the record.
    /// The caller has a copy of the record, and has to give the key to
    /// [`Self::set_key_of`] before it loses the copy or restores the position.
    pub(crate) fn store_without_key(
        &mut self,
        p: &[u8],
        modify_clock: ModifyClock,
    ) {
        debug_assert!(self.is_on_user_rec());
        self.stored = Some(Stored {
            old_rec: None,
            rel_pos: RelPos::On,
            page: self.btr_cur.page,
            modify_clock,
            salvaged: page_is_salvaged(p),
        });
    }

    /// Whether [`Self::store_without_key`] has stored the position, and the
    /// key is still missing.
    pub(crate) fn needs_key(&self) -> bool {
        self.stored.as_ref().is_some_and(|s| {
            s.old_rec.is_none() && s.rel_pos == RelPos::On && !s.salvaged
        })
    }

    /// Adds the key to a position that [`Self::needs_key`]. `rec` of the
    /// buffer `b` is a whole copy of the record, or of another version of it.
    pub(crate) fn set_key_of(
        &mut self,
        b: &[u8],
        rec: usize,
        index: &IndexDef,
    ) -> Result<(), DbErr> {
        debug_assert!(self.needs_key());
        let n = index.n_unique_in_tree();
        let key = rec_copy_prefix_to_dtuple(b, rec, index, n)?;
        if let Some(s) = &mut self.stored {
            s.old_rec = Some(key);
        }
        Ok(())
    }

    /// [`Self::store_position`] on the page with the frame `p` and the clock
    /// `modify_clock`.
    pub(crate) fn store(
        &mut self,
        p: &[u8],
        modify_clock: ModifyClock,
        index: &IndexDef,
    ) -> Result<(), DbErr> {
        let page = self.btr_cur.page;
        let mut rec = self.btr_cur.rec;
        let salvaged = page_is_salvaged(p);
        if page_get_n_recs(p) == 0 && !salvaged {
            // An empty leaf in the prefix format: before its high key.
            if page_has_prefixes(p) && page_get_high_key(p).is_some() {
                let old_rec = btr_page_high_key(p, index)?;
                self.stored = Some(Stored {
                    old_rec: Some(old_rec),
                    rel_pos: RelPos::Before,
                    page,
                    modify_clock,
                    salvaged,
                });
                return Ok(());
            }
            // An empty tree: no modify clock; restoring always searches.
            // The last leaf in the prefix format can also be empty. Then the
            // position is after the last record.
            let has_prev = btr_page_get_prev(p) != FILL_NULL;
            if btr_page_get_next(p) != FILL_NULL
                || (has_prev && !page_has_prefixes(p))
            {
                return Err(DbErr::Corruption);
            }
            let rel_pos = if has_prev || page_rec_is_supremum(rec) {
                RelPos::AfterLastInTree
            } else {
                RelPos::BeforeFirstInTree
            };
            let modify_clock = (0, 0);
            self.stored = Some(Stored {
                old_rec: None,
                rel_pos,
                page,
                modify_clock,
                salvaged,
            });
            return Ok(());
        }
        let rel_pos = if page_rec_is_supremum(rec) {
            rec = page_rec_get_prev(p, rec)?;
            RelPos::After
        } else if page_rec_is_infimum(rec) {
            rec = page_rec_get_next(p, rec)?;
            RelPos::Before
        } else {
            RelPos::On
        };
        // `dict_index_copy_rec_order_prefix`.
        let n = if index.type_ & DICT_UNIVERSAL != 0 {
            rec_get_n_fields_old(p, rec)
        } else {
            index.n_unique_in_tree()
        };
        let old_rec = if salvaged {
            None
        } else {
            Some(page_rec_prefix_to_dtuple(p, rec, index, n)?)
        };
        self.stored =
            Some(Stored { old_rec, rel_pos, page, modify_clock, salvaged });
        Ok(())
    }

    /// `btr_pcur_restore_position`: positions the cursor back at the
    /// stored position, latching with `latch_mode`:
    /// on a user record (`On`), the last record less than or equal to
    /// it; on an infimum (`Before`), the last record less than the
    /// stored successor; on a supremum (`After`), the first record
    /// greater than the stored predecessor; in an empty tree, at the
    /// same end of the tree. Returns `true` if the cursor is on a record
    /// whose ordering fields equal the stored ones.
    ///
    /// # When the stored place is still right
    ///
    /// The modify clock of a page changes when a record is removed or moved,
    /// so by a delete, a split, a reorganisation, and when the page is freed.
    /// It doesn't change when records only come to the page: by an insert, or
    /// at one end by the merge of a neighbour. So if it is the same:
    ///
    /// - A cursor on a record (`On`) is still on it. What has come since is
    ///   before or behind it, where the next step in that direction finds it.
    /// - A cursor on the infimum or the supremum isn't between the same two
    ///   records any more, if some have come there. A scan that goes on would
    ///   pass over them, and one that turns round would return some again. So
    ///   these places are always searched. (1.0.6 trusts the clock here too.)
    ///
    /// A scan that wants to go on without a search therefore stores its
    /// position on a record.
    pub async fn restore_position<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        latch_mode: usize,
    ) -> Result<bool, DbErr> {
        let Some(stored) = self.stored.clone() else {
            return Err(DbErr::Error);
        };
        if self.pos_state == PosState::NotPositioned {
            return Err(DbErr::Error);
        }
        if matches!(
            stored.rel_pos,
            RelPos::AfterLastInTree | RelPos::BeforeFirstInTree
        ) {
            btr_cur_open_at_index_side(
                io,
                stored.rel_pos == RelPos::BeforeFirstInTree,
                index,
                latch_mode,
                &mut self.btr_cur,
            )
            .await?;
            self.latch_mode = latch_mode;
            self.pos_state = PosState::IsPositioned;
            if let Some(s) = self.stored.as_mut() {
                s.page = self.btr_cur.page;
            }
            return Ok(false);
        }
        if stored.salvaged {
            let latch = PageLatch::from_rw(latch_mode);
            io.latch_page(stored.page, latch).await?;
            if !page_is_salvaged(frame(io, stored.page).await?) {
                return Err(DbErr::Corruption);
            }
            self.pos_state = PosState::IsPositioned;
            self.latch_mode = latch_mode;
            return Ok(stored.rel_pos == RelPos::On);
        }
        let old_rec = stored.old_rec.clone().ok_or(DbErr::Corruption)?;
        // `buf_page_optimistic_get`: the same page, unchanged. It must not
        // wait: the page may have been freed and belong to another index by
        // now, in which the caller holds a page. Purge does.
        let leaf =
            latch_mode == BTR_SEARCH_LEAF || latch_mode == BTR_MODIFY_LEAF;
        #[cfg(all(test, innodb_shuttle))]
        if leaf && bug_is_planted(btr0blink_shuttle_tests::RESTORE_WAITS) {
            io.latch_page(stored.page, PageLatch::from_rw(latch_mode)).await?;
            io.release_page(stored.page);
        }
        if leaf
            && stored.rel_pos == RelPos::On
            && io.try_latch_page(stored.page, PageLatch::from_rw(latch_mode))
        {
            let same = io.modify_clock(stored.page) == stored.modify_clock;
            #[cfg(all(test, innodb_shuttle))]
            if !same && bug_is_planted(row0shuttle_tests::OLD_POSITION) {
                self.pos_state = PosState::IsPositioned;
                self.latch_mode = latch_mode;
                return Ok(stored.rel_pos == RelPos::On);
            }
            if same {
                self.pos_state = PosState::IsPositioned;
                self.latch_mode = latch_mode;
                debug_assert_eq!(self.btr_cur.page, stored.page);
                if cfg!(debug_assertions) {
                    let p = frame(io, stored.page).await?;
                    let rec = self.btr_cur.rec;
                    let offsets =
                        page_rec_get_offsets(p, rec, index, usize::MAX)?;
                    let cmp = page_rec_cmp(&old_rec, p, rec, &offsets);
                    debug_assert_eq!(cmp, 0);
                }
                return Ok(true);
            }
            io.release_page(stored.page);
        }
        // Search anew. If this is dropped, `btr_cur` is somewhere else, and the
        // next restore has to search, too.
        if let Some(s) = &mut self.stored {
            s.modify_clock = NO_CLOCK;
        }
        let mode = match stored.rel_pos {
            RelPos::On => PAGE_CUR_LE,
            RelPos::After => PAGE_CUR_G,
            _ => PAGE_CUR_L,
        };
        let old_mode = self.search_mode;
        self.open_with_no_init(io, index, &old_rec, mode, latch_mode).await?;
        self.search_mode = old_mode;
        if stored.rel_pos == RelPos::On && self.is_on_user_rec() {
            let p = frame(io, self.btr_cur.page).await?;
            let offsets =
                page_rec_get_offsets(p, self.btr_cur.rec, index, usize::MAX)?;
            if page_rec_cmp(&old_rec, p, self.btr_cur.rec, &offsets) == 0 {
                // Keep the stored record, with the new page and clock.
                let page = self.btr_cur.page;
                let modify_clock = io.modify_clock(page);
                self.stored = Some(Stored {
                    old_rec: Some(old_rec),
                    rel_pos: RelPos::On,
                    page,
                    modify_clock,
                    salvaged: false,
                });
                return Ok(true);
            }
        }
        self.store_position(io, index).await?;
        Ok(false)
    }

    /// `btr_pcur_release_leaf`: releases the leaf latch; the cursor
    /// becomes detached.
    pub async fn release_leaf<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        if self.pos_state != PosState::IsPositioned {
            return Err(DbErr::Error);
        }
        io.release_page(self.btr_cur.page);
        self.latch_mode = BTR_NO_LATCHES;
        self.pos_state = PosState::WasPositioned;
        Ok(())
    }

    /// `btr_pcur_commit_specify_mtr`: commits the mini-transaction; the
    /// cursor becomes detached.
    pub async fn commit_specify_mtr<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        self.latch_mode = BTR_NO_LATCHES;
        io.commit().await?;
        self.pos_state = PosState::WasPositioned;
        Ok(())
    }

    /// Stores the position of the record of `index` that `rec` of the buffer
    /// `b` is a whole copy of. The next restore searches it.
    pub(crate) fn set_position_of(
        &mut self,
        b: &[u8],
        rec: usize,
        index: &IndexDef,
    ) -> Result<(), DbErr> {
        let n = index.n_unique_in_tree();
        let old_rec = rec_copy_prefix_to_dtuple(b, rec, index, n)?;
        self.stored = Some(Stored {
            old_rec: Some(old_rec),
            rel_pos: RelPos::On,
            page: self.btr_cur.page,
            modify_clock: NO_CLOCK,
            salvaged: false,
        });
        self.detach();
        Ok(())
    }

    /// `btr_pcur_detach`.
    pub fn detach(&mut self) {
        self.latch_mode = BTR_NO_LATCHES;
        self.pos_state = PosState::WasPositioned;
    }

    /// `btr_pcur_is_detached`.
    pub fn is_detached(&self) -> bool {
        self.latch_mode == BTR_NO_LATCHES
    }
}
