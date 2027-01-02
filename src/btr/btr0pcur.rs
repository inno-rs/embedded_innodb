//! The persistent B-tree cursor (`btr/btr0pcur.c`, `btr0pcur.ic`).
//!
//! A [`BtrPcur`] is a tree cursor that can give up its latches between
//! mini-transactions: [`BtrPcur::store_position`] remembers the ordering
//! prefix of the record under the cursor and the frame and modify clock of
//! its page, and [`BtrPcur::restore_position`] gets back to it — on the same
//! page without a search if the page has not changed since (the frame and
//! the modify clock are the same), otherwise by searching the tree.

#[cfg(any(test, feature = "test-hooks"))]
use crate::btr::btr0cur::{
    btr_cur_open_at_index_side, btr_cur_search_to_nth_level,
};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    btr::{
        btr0blink::{btr_page_high_key, btr_page_low_key},
        btr0btr::{btr_page_get_next, btr_page_get_prev, frame},
        btr0cur::{
            BtrCur, btr_cur_try_open_at_index_side,
            btr_cur_try_open_at_rnd_pos, btr_cur_try_search,
        },
        btr0io::{BtrIo, PageLatch},
        btr0types::*,
    },
    buf::pool::{BufferPool, LatchMode, meta::ModifyClock},
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{DbErr, PageId},
    mtr::{
        mtr0mtr::{Mtr, MtrLogSink, Slot},
        mtr0stop::Stop,
    },
    page::{
        page0cur::{PAGE_CUR_G, PAGE_CUR_L, PAGE_CUR_LE},
        page0key::{
            page_rec_cmp, page_rec_get_offsets, page_rec_prefix_into,
            page_rec_prefix_to_dtuple,
        },
        page0page::{
            page_get_high_key, page_get_infimum_rec, page_get_n_recs,
            page_get_supremum_rec, page_get_user_recs, page_has_prefixes,
            page_is_salvaged, page_rec_get_next, page_rec_get_prev,
            page_rec_is_infimum, page_rec_is_supremum,
        },
    },
    rem::{
        rem0rec::{rec_copy_prefix_into, rec_get_n_fields_old},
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
    place: StoredPlace,
    /// [`BtrPcur::stored_key`].
    old_rec: Option<DTuple>,
}

/// A stored position without its key, which the cursor has.
#[derive(Clone, Copy, Debug)]
struct StoredPlace {
    /// Not in an empty tree, or if the page is `salvaged` and the record can't
    /// be parsed, or if the key is still missing ([`BtrPcur::needs_key`]).
    has_key: bool,
    rel_pos: RelPos,
    page: PageId,
    modify_clock: ModifyClock,
    /// The page is damaged ([`page_is_salvaged`]). A search might not find the
    /// record again, but the page doesn't change.
    salvaged: bool,
}

/// Where a restore finds the stored position.
enum Place {
    /// The cursor is there. Whether it is on the stored record.
    Here(bool),
    /// At this end of the index (`true`: the left one).
    Side(bool),
    /// Where a search for the key with the mode ends.
    Key(DTuple, usize),
}

/// The page that a function which doesn't wait has stopped at.
#[cfg(any(test, feature = "test-hooks"))]
fn page_of(stop: Stop) -> Result<PageId, DbErr> {
    match stop {
        Stop::Page(id) | Stop::PageInIo(id) | Stop::PageLatch(id, _) => Ok(id),
        Stop::Failed(e) => Err(e),
        // The index latch, or room in the log.
        _ => Err(DbErr::Error),
    }
}

/// Whether a cursor that turns round goes below its page without looking
/// whether rows came to it.
#[cfg(all(test, innodb_shuttle))]
fn skips_rows() -> bool {
    bug_is_planted(btr0shuttle_tests::SKIP_ROWS)
        || bug_is_planted(btr0blink_shuttle_tests::TURN_SKIPS_ROWS)
}

/// `btr_pcur_t`: a persistent cursor.
#[derive(Debug)]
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
    stored: Option<StoredPlace>,
    /// The ordering prefix of the stored record, if the position has a key.
    /// Otherwise it is the one from before, and only its memory is of use, for
    /// the next key: a scan stores one for each batch of rows.
    key: DTuple,
}

impl Clone for BtrPcur {
    fn clone(&self) -> Self {
        BtrPcur {
            btr_cur: self.btr_cur.clone(),
            latch_mode: self.latch_mode,
            search_mode: self.search_mode,
            pos_state: self.pos_state,
            stored: self.stored,
            key: self.stored_key().cloned().unwrap_or_else(|| DTuple::new(0)),
        }
    }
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
            key: DTuple::new(0),
        }
    }

    /// The key of the stored position, if it has one.
    fn stored_key(&self) -> Option<&DTuple> {
        self.stored.is_some_and(|s| s.has_key).then_some(&self.key)
    }

    fn stored(&self) -> Option<Stored> {
        let old_rec = self.stored_key().cloned();
        self.stored.map(|place| Stored { place, old_rec })
    }

    /// Makes a key of `n` fields with `copy`, in the memory of the one before
    /// unless that is long. `copy` changes nothing if it fails, and so the
    /// stored position stays as it was.
    fn make_key(
        &mut self,
        n: usize,
        copy: impl FnOnce(&mut DTuple) -> Result<(), DbErr>,
    ) -> Result<(), DbErr> {
        if self.key.fields.len() == n && self.key.is_worth_keeping() {
            return copy(&mut self.key);
        }
        let mut key = DTuple::new(n);
        copy(&mut key)?;
        self.key = key;
        Ok(())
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

    /// Whether the stored position is on a damaged page. A search by its key
    /// might not find it again.
    pub(crate) fn is_salvaged(&self) -> bool {
        self.stored.as_ref().is_some_and(|s| s.salvaged)
    }

    /// `btr_pcur_open_func`: searches the leaf level with `mode` and
    /// `latch_mode`.
    #[cfg(any(test, feature = "test-hooks"))]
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
    #[cfg(any(test, feature = "test-hooks"))]
    pub async fn open_with_no_init<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        tuple: &DTuple,
        mode: usize,
        latch_mode: usize,
    ) -> Result<(), DbErr> {
        self.latch_mode = latch_mode & !BTR_ESTIMATE;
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

    /// [`Self::open_with_no_init`] on a leaf that `latch_mode` latches alone, if
    /// that takes no waiting and no read ([`btr_cur_try_search`]). Otherwise
    /// the cursor stays as it was.
    pub(crate) fn try_open<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        tuple: &DTuple,
        mode: usize,
        latch_mode: usize,
    ) -> Result<(), Stop> {
        let mut cur = self.new_cur(index);
        btr_cur_try_search(io, index, tuple, mode, latch_mode, &mut cur)?;
        self.search_mode = mode;
        self.opened(cur, latch_mode);
        Ok(())
    }

    /// The same for [`Self::open_at_index_side`].
    pub(crate) fn try_open_at_index_side<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        from_left: bool,
        index: &IndexDef,
        latch_mode: usize,
    ) -> Result<(), Stop> {
        let mut cur = self.new_cur(index);
        let (io, cursor) = (&mut *io, &mut cur);
        btr_cur_try_open_at_index_side(
            io, from_left, index, latch_mode, cursor,
        )?;
        self.search_mode = if from_left { PAGE_CUR_G } else { PAGE_CUR_L };
        self.opened(cur, latch_mode);
        Ok(())
    }

    /// The tree cursor for a search that may have to be tried again.
    fn new_cur(&self, index: &IndexDef) -> BtrCur {
        let mut cur = BtrCur::for_index(index);
        cur.keep_low = self.btr_cur.keep_low;
        cur
    }

    fn opened(&mut self, cur: BtrCur, latch_mode: usize) {
        self.btr_cur = cur;
        self.latch_mode = latch_mode;
        self.pos_state = PosState::IsPositioned;
        self.stored = None;
    }

    /// The leaf of the stored record, latched exclusively, if the record is
    /// still in the same place. After `None`, `mtr` may have latched the leaf.
    /// It is an error if that takes waiting or a read.
    pub(crate) fn try_latch_record<P: BufferPool, L: MtrLogSink>(
        &self,
        mtr: &mut Mtr<'_, P, L>,
    ) -> Result<Option<Slot>, Stop> {
        let Some(s) = self.stored.as_ref() else { return Ok(None) };
        if s.rel_pos != RelPos::On
            || s.salvaged
            || self.pos_state == PosState::NotPositioned
        {
            return Ok(None);
        }
        let leaf = mtr.try_get(s.page, LatchMode::Exclusive)?;
        Ok((mtr.modify_clock(leaf) == s.modify_clock).then_some(leaf))
    }

    /// `btr_pcur_open_at_index_side`: before the first (`from_left`) or
    /// after the last record of the index.
    #[cfg(any(test, feature = "test-hooks"))]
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
    /// index (see [`btr_cur_try_open_at_rnd_pos`]); the search mode becomes
    /// `PAGE_CUR_G` and no position is stored.
    // ref: include/btr0pcur.ic btr_pcur_open_at_rnd_pos_func
    pub(crate) fn try_open_at_rnd_pos<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        latch_mode: usize,
    ) -> Result<(), Stop> {
        let mut cur = self.new_cur(index);
        btr_cur_try_open_at_rnd_pos(io, index, latch_mode, &mut cur)?;
        self.search_mode = PAGE_CUR_G;
        self.opened(cur, latch_mode);
        Ok(())
    }

    /// `btr_pcur_open_on_user_rec_func` for `PAGE_CUR_GE` / `PAGE_CUR_G`:
    /// on the first user record satisfying the search, or after the last
    /// in the tree.
    #[cfg(any(test, feature = "test-hooks"))]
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
        if !self.key.is_worth_keeping() {
            self.key = DTuple::new(0);
        }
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
    pub fn is_before_first_in_tree<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
    ) -> Result<bool, DbErr> {
        Ok(btr_page_get_prev(frame(io, self.btr_cur.page)?) == FILL_NULL
            && self.is_before_first_on_page())
    }

    /// `btr_pcur_is_after_last_in_tree`.
    pub fn is_after_last_in_tree<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
    ) -> Result<bool, DbErr> {
        Ok(btr_page_get_next(frame(io, self.btr_cur.page)?) == FILL_NULL
            && self.is_after_last_on_page())
    }

    /// To the record `rec` of the same page, for a caller that has the page.
    #[inline]
    pub(crate) fn go_to(&mut self, rec: usize) {
        self.btr_cur.rec = rec;
        self.stored = None;
    }

    /// `btr_pcur_move_to_last_on_page`: on the supremum of the page.
    pub fn move_to_last_on_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        self.btr_cur.rec =
            page_get_supremum_rec(frame(io, self.btr_cur.page)?);
        self.stored = None;
        Ok(())
    }

    /// `btr_pcur_move_to_next_user_rec`: to the next user record in the
    /// tree, crossing pages. Returns `false` (cursor after the last in the
    /// tree) if there is none.
    #[cfg(any(test, feature = "test-hooks"))]
    pub async fn move_to_next_user_rec<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<bool, DbErr> {
        while self.move_to_next(io).await? {
            if self.is_on_user_rec() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `btr_pcur_move_to_prev_user_rec`.
    #[cfg(any(test, feature = "test-hooks"))]
    pub async fn move_to_prev_user_rec<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<bool, DbErr> {
        while self.move_to_prev(io, index).await? {
            if self.is_on_user_rec() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `btr_pcur_move_to_next`: to the next record (possibly the infimum
    /// of the next page). Returns `false` if the cursor was after the last
    /// record of the tree.
    #[cfg(any(test, feature = "test-hooks"))]
    pub async fn move_to_next<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<bool, DbErr> {
        let page = self.btr_cur.page;
        let latch = PageLatch::from_rw(self.latch_mode);
        loop {
            match self.try_move_to_next(io) {
                Ok(moved) => {
                    if self.btr_cur.page != page {
                        // If all pages are in the pool, a scan never waits. A
                        // task that waits for the page released above would
                        // then wait for the end of the scan, because Tokio
                        // runs it on the same thread.
                        tokio::task::coop::consume_budget().await;
                    }
                    return Ok(moved);
                }
                Err(stop) => io.latch_page(page_of(stop)?, latch).await?,
            }
        }
    }

    /// [`Self::move_to_next`] without waiting. If it stops, the cursor is where
    /// it was.
    pub(crate) fn try_move_to_next<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<bool, Stop> {
        let page = self.btr_cur.page;
        let p = io.held(page)?;
        if !self.is_after_last_on_page() {
            self.go_to(page_rec_get_next(p, self.btr_cur.rec)?);
            return Ok(true);
        }
        if self.pos_state != PosState::IsPositioned
            || self.latch_mode == BTR_NO_LATCHES
        {
            return Err(DbErr::Error.into());
        }
        let next_no = btr_page_get_next(p);
        if next_no == FILL_NULL {
            self.stored = None;
            return Ok(false);
        }
        // Latched before this one is released.
        let next = PageId { space_id: page.space_id, page_no: next_no };
        let latch = PageLatch::from_rw(self.latch_mode);
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(btr0shuttle_tests::RELEASE_FIRST) {
            io.release_page(page);
            (0..20).for_each(|_| shuttle::thread::yield_now());
            while io.try_latch(next, latch).is_err() {
                shuttle::thread::yield_now();
            }
        }
        let savepoint = io.savepoint();
        io.try_latch(next, latch)?;
        io.keep_only(savepoint, next);
        let inf = page_get_infimum_rec(io.held(next)?);
        io.release_page(page);
        self.btr_cur.low = None;
        self.btr_cur.page = next;
        self.go_to(inf);
        Ok(true)
    }

    /// `btr_pcur_move_to_prev`. If the move to another page has to wait, it
    /// commits the mini-transaction, because whoever waits must not have a page
    /// latched that is to the right of the one it waits for.
    #[cfg(any(test, feature = "test-hooks"))]
    pub async fn move_to_prev<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<bool, DbErr> {
        loop {
            let stop = match self.try_move_to_prev(io, index) {
                Ok(moved) => return Ok(moved),
                Err(Stop::Failed(e)) => return Err(e),
                Err(stop) => stop,
            };
            let (latch_mode, search_mode) =
                (self.latch_mode, self.search_mode);
            self.store_here(io, index)?;
            io.commit().await?;
            if let Stop::IndexLatch(..) = stop {
                io.lock_index(index, false).await?;
            } else {
                // A shared latch could be free at once, although the next try
                // needs an exclusive one.
                let latch = match &stop {
                    Stop::PageLatch(_, mode) if mode.is_x() => PageLatch::X,
                    _ => PageLatch::S,
                };
                io.latch_page(page_of(stop)?, latch).await?;
            }
            io.commit().await?;
            #[cfg(all(test, innodb_shuttle))]
            if skips_rows() {
                for _ in 0..20 {
                    crate::ut::ut0sync::yield_now().await;
                }
            }
            self.restore_position(io, index, latch_mode).await?;
            self.search_mode = search_mode;
            #[cfg(all(test, innodb_shuttle))]
            if skips_rows() {
                let p = io.held(self.btr_cur.page)?;
                self.btr_cur.rec = page_get_infimum_rec(p);
            }
            if !self.is_before_first_on_page() {
                // Others have inserted rows or merged the page in between. So
                // it is on the last record before its old position.
                return Ok(true);
            }
        }
    }

    /// [`Self::move_to_prev`] without waiting. If it stops, the cursor is where
    /// it was.
    pub(crate) fn try_move_to_prev<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<bool, Stop> {
        let p = io.held(self.btr_cur.page)?;
        if !self.is_before_first_on_page() {
            self.go_to(page_rec_get_prev(p, self.btr_cur.rec)?);
            return Ok(true);
        }
        if btr_page_get_prev(p) == FILL_NULL {
            self.stored = None;
            return Ok(false);
        }
        self.try_move_backward_from_page(io, index)?;
        Ok(true)
    }

    /// `btr_pcur_move_backward_from_page`: from the infimum of a page to
    /// the previous one. It searches for the last key below the lower limit of
    /// the page ([`BtrCur::low`]), which stays latched until then, so that no
    /// record can come in between. The link to the previous page isn't used: in
    /// the prefix format it can be wrong. (1.0.6 follows it, from the left page
    /// to the right one, after it has released the page.)
    ///
    /// The limit isn't known if the cursor came to the page from the left,
    /// or by a search that didn't keep it. Then it takes the low key that a
    /// truncated page has stored, or searches for the first record of the page.
    /// That one leads to the page, and to its limit, or to the previous page.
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
    fn try_move_backward_from_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<(), Stop> {
        let page = self.btr_cur.page;
        if self.pos_state != PosState::IsPositioned
            || !matches!(self.latch_mode, BTR_SEARCH_LEAF | BTR_MODIFY_LEAF)
        {
            return Err(DbErr::Error.into());
        }
        self.btr_cur.keep_low = true;
        let p = io.held(page)?;
        let is_salvaged = page_is_salvaged(p);
        let has_prefixes = page_has_prefixes(p);
        let mut low = self.btr_cur.low.clone();
        if low.is_none() && !is_salvaged && has_prefixes {
            low = btr_page_low_key(p, index)?;
        }
        if low.is_none() {
            let prev = if is_salvaged {
                low = Some(self.try_low_of_salvaged(io, index)?);
                None
            } else {
                self.try_find_low(io, index, &mut low)?
            };
            if let Some(mut prev) = prev {
                let p = io.held(prev.page)?;
                if page_is_salvaged(p) {
                    // Its last records can have greater keys.
                    prev.rec = page_get_supremum_rec(p);
                }
                self.came_to(io, prev);
                return Ok(());
            }
        }
        let low = low.ok_or(DbErr::Corruption)?;
        let p = io.held(page)?;
        let first = page_rec_get_next(p, self.btr_cur.rec)?;
        let on_supremum = page_rec_is_supremum(first)
            || is_salvaged
            || !has_prefixes && {
                let offsets =
                    page_rec_get_offsets(p, first, index, usize::MAX)?;
                page_rec_cmp(&low, p, first, &offsets) != 0
            };
        let mut prev = self.new_cur(index);
        let mode = self.latch_mode;
        btr_cur_try_search(io, index, &low, PAGE_CUR_L, mode, &mut prev)?;
        if prev.page == page {
            return Err(DbErr::Corruption.into());
        }
        let p = io.held(prev.page)?;
        if page_get_n_recs(p) == 0 || page_is_salvaged(p) {
            prev.rec = page_get_supremum_rec(p);
        } else if on_supremum && !page_rec_is_infimum(prev.rec) {
            let next = page_rec_get_next(p, prev.rec)?;
            if page_rec_is_supremum(next) {
                prev.rec = next;
            }
        }
        self.came_to(io, prev);
        Ok(())
    }

    /// Moves to `cur`, whose page is latched, and releases the page before.
    fn came_to<IO: BtrIo + ?Sized>(&mut self, io: &mut IO, cur: BtrCur) {
        io.release_page(self.btr_cur.page);
        self.btr_cur = cur;
        self.stored = None;
    }

    /// Searches for the first record of the page that the cursor is on. If that
    /// leads to the page, `low` gets its limit. Otherwise it returns where the
    /// search has ended: on the last record before the page.
    fn try_find_low<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        low: &mut Option<DTuple>,
    ) -> Result<Option<BtrCur>, Stop> {
        let page = self.btr_cur.page;
        // The first record, or the high key of an empty leaf.
        let mut here = self.clone();
        here.store_here(io, index)?;
        let mut cur = self.new_cur(index);
        let mode = self.latch_mode;
        if let Some(key) = here.stored_key() {
            btr_cur_try_search(io, index, key, PAGE_CUR_L, mode, &mut cur)?;
        } else {
            // The last leaf, and it is empty.
            btr_cur_try_open_at_index_side(io, false, index, mode, &mut cur)?;
        }
        if cur.page != page {
            return Ok(Some(cur));
        }
        *low = cur.low;
        Ok(None)
    }

    /// The same for a damaged page: searches for one of its keys that leads to
    /// it, and returns the limit.
    fn try_low_of_salvaged<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<DTuple, Stop> {
        let (page, mode) = (self.btr_cur.page, self.latch_mode);
        let p = io.held(page)?;
        let n = index.n_unique_in_tree();
        let keys: Vec<DTuple> = page_get_user_recs(p)?
            .into_iter()
            .filter(|&r| page_rec_get_offsets(p, r, index, usize::MAX).is_ok())
            .filter_map(|r| page_rec_prefix_to_dtuple(p, r, index, n).ok())
            .collect();
        for key in keys {
            let mut cur = self.new_cur(index);
            btr_cur_try_search(io, index, &key, PAGE_CUR_LE, mode, &mut cur)?;
            if cur.page != page {
                io.release_page(cur.page);
            } else if let Some(low) = cur.low {
                return Ok(low);
            }
        }
        Err(DbErr::Corruption.into())
    }

    /// `btr_pcur_store_position`: remembers the ordering prefix of the
    /// record under the cursor (or of its neighbour if the cursor is on
    /// the infimum or supremum) and the page's modify clock.
    pub fn store_position<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<(), DbErr> {
        self.store_here(io, index)
    }

    /// [`Self::store_position`] for functions that never wait.
    pub(crate) fn store_here<IO: BtrIo + ?Sized>(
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
        if self.is_where_stored() {
            return Ok(());
        }
        let clock = io.modify_clock(page);
        self.store(io.held(page)?, clock, index)
    }

    /// Whether the cursor is at the end of a page, and hasn't moved since it was
    /// restored there. Then the stored key stays: the record that it is of can be
    /// gone, and the one that is next to the cursor now is further away. If the
    /// position were stored with that one, a row that comes in between the two
    /// would be found by a scan that has passed its place already.
    fn is_where_stored(&self) -> bool {
        #[cfg(test)]
        if is_planted(Plant::NeighbourStoredAgain) {
            return false;
        }
        self.stored.as_ref().is_some_and(|s| {
            s.has_key
                && s.page == self.btr_cur.page
                && match s.rel_pos {
                    RelPos::Before => self.is_before_first_on_page(),
                    RelPos::After => self.is_after_last_on_page(),
                    _ => false,
                }
        })
    }

    /// The stored key, and the memory for the next one.
    #[cfg(test)]
    pub(crate) fn keys(&self) -> (Option<&DTuple>, &DTuple) {
        (self.stored_key(), &self.key)
    }

    /// The page of a position on a user record, and the clock that it still
    /// has if the cursor can go on there without a search.
    #[cfg(test)]
    pub(crate) fn place(&self) -> Option<(PageId, ModifyClock)> {
        let s = self.stored.as_ref()?;
        let is_place = s.rel_pos == RelPos::On
            && !s.salvaged
            && self.pos_state != PosState::NotPositioned;
        is_place.then_some((s.page, s.modify_clock))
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
        self.stored = Some(StoredPlace {
            has_key: false,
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
            !s.has_key && s.rel_pos == RelPos::On && !s.salvaged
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
        self.make_key(n, |key| rec_copy_prefix_into(b, rec, index, key))?;
        if let Some(s) = &mut self.stored {
            s.has_key = true;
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
                self.key = btr_page_high_key(p, index)?;
                self.stored = Some(StoredPlace {
                    has_key: true,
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
            self.stored = Some(StoredPlace {
                has_key: false,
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
        let has_key = !salvaged;
        if has_key {
            self.make_key(n, |key| page_rec_prefix_into(p, rec, index, key))?;
        }
        self.stored = Some(StoredPlace {
            has_key,
            rel_pos,
            page,
            modify_clock,
            salvaged,
        });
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
    #[cfg(any(test, feature = "test-hooks"))]
    pub async fn restore_position<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        latch_mode: usize,
    ) -> Result<bool, DbErr> {
        #[cfg(all(test, innodb_shuttle))]
        if let Some(stored) = &self.stored
            && matches!(latch_mode, BTR_SEARCH_LEAF | BTR_MODIFY_LEAF)
            && bug_is_planted(btr0blink_shuttle_tests::RESTORE_WAITS)
        {
            let page = stored.page;
            io.latch_page(page, PageLatch::from_rw(latch_mode)).await?;
            io.release_page(page);
        }
        let place = loop {
            match self.restore_on_page(io, index, latch_mode) {
                Ok(place) => break place,
                // Only for a damaged page.
                Err(stop) => {
                    let latch = PageLatch::from_rw(latch_mode);
                    io.latch_page(page_of(stop)?, latch).await?;
                }
            }
        };
        let old_mode = self.search_mode;
        match place {
            Place::Here(same) => return Ok(same),
            Place::Side(from_left) => {
                let stored = self.stored.take();
                self.open_at_index_side(io, from_left, index, latch_mode)
                    .await?;
                self.stored = stored;
            }
            Place::Key(ref key, mode) => {
                self.open_with_no_init(io, index, key, mode, latch_mode)
                    .await?;
            }
        }
        self.search_mode = old_mode;
        self.restored(io, index, place)
    }

    /// [`Self::restore_position`] on a leaf that `latch_mode` latches alone,
    /// without waiting. If it stops, it can be tried again. If the cursor isn't
    /// on the stored record, it returns the old position, for a caller that may
    /// have to begin again ([`Self::store_again`]).
    pub(crate) fn try_restore_position<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        latch_mode: usize,
    ) -> Result<Option<Stored>, Stop> {
        let place = self.restore_on_page(io, index, latch_mode)?;
        let old_mode = self.search_mode;
        match &place {
            Place::Here(true) => return Ok(None),
            Place::Here(false) => return Ok(self.stored()),
            Place::Side(from_left) => {
                let stored = self.stored;
                self.try_open_at_index_side(
                    io, *from_left, index, latch_mode,
                )?;
                self.stored = stored;
            }
            Place::Key(key, mode) => {
                let old = self.stored();
                self.try_open(io, index, key, *mode, latch_mode)?;
                self.search_mode = old_mode;
                let same = self.restored(io, index, place)?;
                return Ok(old.filter(|_| !same));
            }
        }
        self.search_mode = old_mode;
        self.restored(io, index, place)?;
        Ok(self.stored())
    }

    /// Back to the position `old`, which the next restore has to search.
    pub(crate) fn store_again(&mut self, old: Stored) {
        self.stored =
            Some(StoredPlace { modify_clock: NO_CLOCK, ..old.place });
        if let Some(key) = old.old_rec {
            self.key = key;
        }
    }

    /// Goes back to the stored position without a search, if it is still right,
    /// or says where to search. It stops only for a damaged page, because
    /// that one can't be searched.
    fn restore_on_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        latch_mode: usize,
    ) -> Result<Place, Stop> {
        let Some(stored) = &self.stored else {
            return Err(DbErr::Error.into());
        };
        if self.pos_state == PosState::NotPositioned {
            return Err(DbErr::Error.into());
        }
        let (page, rel_pos) = (stored.page, stored.rel_pos);
        match rel_pos {
            RelPos::BeforeFirstInTree => return Ok(Place::Side(true)),
            RelPos::AfterLastInTree => return Ok(Place::Side(false)),
            _ => {}
        }
        let latch = PageLatch::from_rw(latch_mode);
        if stored.salvaged {
            io.try_latch(page, latch)?;
            if !page_is_salvaged(io.held(page)?) {
                return Err(DbErr::Corruption.into());
            }
            self.pos_state = PosState::IsPositioned;
            self.latch_mode = latch_mode;
            return Ok(Place::Here(rel_pos == RelPos::On));
        }
        let old_rec = self.stored_key().ok_or(DbErr::Corruption)?;
        // `buf_page_optimistic_get`: the same page, unchanged. It must not
        // wait: the page may have been freed and belong to another index by
        // now, in which the caller holds a page. Purge does.
        let savepoint = io.savepoint();
        if matches!(latch_mode, BTR_SEARCH_LEAF | BTR_MODIFY_LEAF)
            && rel_pos == RelPos::On
            && io.page_latch(page).is_none()
            && io.try_latch(page, latch).is_ok()
        {
            let same = io.modify_clock(page) == stored.modify_clock;
            #[cfg(all(test, innodb_shuttle))]
            let is_planted = bug_is_planted(row0shuttle_tests::OLD_POSITION);
            #[cfg(not(all(test, innodb_shuttle)))]
            let is_planted = false;
            if same || is_planted {
                io.keep_only(savepoint, page);
                debug_assert_eq!(self.btr_cur.page, page);
                if cfg!(debug_assertions) && !is_planted {
                    let rec = self.btr_cur.rec;
                    let p = io.held(page)?;
                    let offsets =
                        page_rec_get_offsets(p, rec, index, usize::MAX)?;
                    let cmp = page_rec_cmp(old_rec, p, rec, &offsets);
                    debug_assert_eq!(cmp, 0);
                }
                self.pos_state = PosState::IsPositioned;
                self.latch_mode = latch_mode;
                return Ok(Place::Here(true));
            }
            io.release_page(page);
        }
        let mode = match rel_pos {
            RelPos::On => PAGE_CUR_LE,
            RelPos::After => PAGE_CUR_G,
            _ => PAGE_CUR_L,
        };
        let place = Place::Key(old_rec.clone(), mode);
        // Search anew. If this is dropped, `btr_cur` is somewhere else, and the
        // next restore has to search, too.
        if let Some(s) = &mut self.stored {
            s.modify_clock = NO_CLOCK;
        }
        Ok(place)
    }

    /// The search for a stored position has ended, and `place` is what it has
    /// searched. Returns what [`Self::restore_position`] does.
    fn restored<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        place: Place,
    ) -> Result<bool, DbErr> {
        let page = self.btr_cur.page;
        let Place::Key(old_rec, mode) = place else {
            if let Some(s) = self.stored.as_mut() {
                s.page = page;
            }
            return Ok(false);
        };
        if mode == PAGE_CUR_LE && self.is_on_user_rec() {
            let rec = self.btr_cur.rec;
            let modify_clock = io.modify_clock(page);
            let p = io.held(page)?;
            let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
            if page_rec_cmp(&old_rec, p, rec, &offsets) == 0 {
                // Keep the stored record, with the new page and clock.
                self.key = old_rec;
                self.stored = Some(StoredPlace {
                    has_key: true,
                    rel_pos: RelPos::On,
                    page,
                    modify_clock,
                    salvaged: false,
                });
                return Ok(true);
            }
        }
        if mode != PAGE_CUR_LE && !self.is_on_user_rec() {
            self.key = old_rec;
            self.stored = Some(StoredPlace {
                has_key: true,
                rel_pos: match mode {
                    PAGE_CUR_L => RelPos::Before,
                    _ => RelPos::After,
                },
                page,
                modify_clock: NO_CLOCK,
                salvaged: false,
            });
        }
        // It keeps that if the cursor is at the right end of the page.
        self.store_here(io, index)?;
        Ok(false)
    }

    /// `btr_pcur_release_leaf`: releases the leaf latch; the cursor
    /// becomes detached.
    pub fn release_leaf<IO: BtrIo + ?Sized>(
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
    #[cfg(any(test, feature = "test-hooks"))]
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
        self.make_key(n, |key| rec_copy_prefix_into(b, rec, index, key))?;
        self.stored = Some(StoredPlace {
            has_key: true,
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
