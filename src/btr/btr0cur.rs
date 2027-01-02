//! The B-tree cursor (`btr/btr0cur.c`): descending the tree, and
//! inserting records.
//!
//! A [`BtrCur`] is the page cursor (page id and record offset) plus the
//! match counts of the last search. The functions take the index
//! descriptor and the [`BtrIo`] explicitly.

use std::collections::BTreeSet;

use super::{
    btr0blink::btr_blink_orders,
    btr0order::{Beside, NewPage, fits_on_its_half},
};
use crate::fsp::fsp0io::FspIo;
#[cfg(any(test, feature = "test-hooks"))]
use crate::fut::fut0fut::waiting;
use crate::ibuf::ibuf0bitmap::ibuf_bitmap_page_id;
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    btr::btr0blob::{
        RbCtx, btr_cur_unmark_extern_fields, btr_push_update_extern_fields,
        dtuple_convert_back_big_rec, dtuple_convert_big_rec_zip,
        rec_needs_ext,
    },
    btr::btr0upd::{
        RollPtr, Upd, dict_index_get_sys_col_pos, row_rec_to_index_entry,
        row_upd_changes_field_size_or_external, row_upd_index_entry_sys_field,
        row_upd_index_replace_new_col_vals_index_pos, row_upd_rec_in_place,
        row_upd_rec_sys_fields, upd_log_vector, upd_sys_vals,
        upd_sys_vals_dummy,
    },
    btr::{
        btr0blink::{
            UnfinishedSplit, btr_blink_split, btr_page_high_key,
            btr_search_goes_right,
        },
        btr0btr::{
            btr_check_expected, btr_child_before, btr_compress,
            btr_discard_page, btr_expect, btr_insert_on_non_leaf_level,
            btr_last_page_below, btr_merge_is_futile, btr_node_ptr_delete,
            btr_node_ptr_of_upper_half, btr_page_before_on_way,
            btr_page_get_child_page_no, btr_page_get_next, btr_page_get_prev,
            btr_page_get_split_rec, btr_page_get_split_rec_to_left,
            btr_page_get_split_rec_to_right, btr_page_insert_fits,
            btr_page_reorganize, btr_page_split_and_insert,
            btr_page_tuple_insert, btr_root_note_segs,
            btr_root_raise_and_insert, btr_set_min_rec_mark,
            debug_zip_validate, frame, frame_mut, page_build_node_ptr,
            page_ref,
        },
        btr0io::{BtrIo, PageLatch},
        btr0merge::{btr_merge_if_useful, btr_merge_worth_trying},
        btr0types::*,
    },
    buf::pool::{BufferPool, LatchMode, meta::ModifyClock},
    data::data0types::{
        BigRec, DATA_ROLL_PTR, DATA_TRX_ID, DATA_TRX_ID_LEN, DField, DTuple,
    },
    fil::fil0types::FILL_NULL,
    fsp::{
        fsp0ahead::{Ahead, PageCopies},
        fsp0fsp::fsp_reserve_free_extents_or_pages,
        fsp0types::AllocType,
    },
    ibuf::{
        ibuf0bitmap::{
            ibuf_bitmap_set_bits_held, ibuf_delete_changes_free_bits,
            ibuf_free_bits_fall, ibuf_set_free_bits_held,
            ibuf_try_latch_bitmap_page, ibuf_update_free_bits_zip,
        },
        ibuf0types::IBUF_BITMAP_FREE,
    },
    innodb::innodb0types::{
        DbErr, PageId, PageNo, SpaceId, TrxId, UNIV_SQL_NULL,
    },
    log::{log0apply::mlog_index_desc, log0recv::MlogBody},
    mtr::{
        mtr0mtr::{Mtr, MtrLogSink, MtrPage, Slot},
        mtr0stop::Stop,
        mtr0types::MlogType,
    },
    page::{
        page0cur::{
            MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE,
            page_cur_delete_rec_logged, page_cur_move_to_prev,
            page_cur_open_on_rnd_user_rec, page_cur_search,
            page_cur_search_with_key, page_free_rec,
        },
        page0key::{
            page_left_out, page_rec_get_offsets, page_rec_get_offsets_in,
            page_rec_prefix_to_dtuple,
        },
        page0page::{
            page_dir_slot_size, page_get_data_size,
            page_get_free_space_of_empty, page_get_infimum_rec,
            page_get_level, page_get_max_insert_size,
            page_get_max_insert_size_after_reorganize, page_get_n_recs,
            page_get_supremum_rec, page_has_prefixes, page_is_comp,
            page_is_leaf, page_is_salvaged, page_is_truncated,
            page_is_unfinished, page_rec_get_heap_no, page_rec_get_next,
            page_rec_get_prev, page_rec_is_infimum, page_rec_is_supremum,
            page_rec_is_user_rec, page_update_max_trx_id_zip,
        },
        page0zip::{
            page_zip_available, page_zip_compress, page_zip_empty_size,
        },
    },
    rem::{
        rem0cmp::TupleKey,
        rem0rec::{
            REC_INFO_MIN_REC_FLAG, REC_N_NEW_EXTRA_BYTES, REC_NODE_PTR_SIZE,
            RecOffsets, RecSizes, btr_rec_set_deleted_flag,
            rec_converted_sizes, rec_get_converted_size,
            rec_get_converted_size_comp_prefix, rec_get_deleted_flag,
            rec_get_info_bits, rec_get_nth_field,
        },
        rem0types::IndexDef,
    },
};
use crate::{
    btr::btr0btr::{btr_latch_bitmaps, btr_latch_space, btr_run_ahead},
    ibuf::ibuf0bitmap::ibuf_set_free_bits_low,
};
#[cfg(all(test, innodb_shuttle))]
use shuttle::rand::Rng;

#[cfg(all(test, innodb_shuttle))]
use crate::{
    btr::{btr0blink_shuttle_tests, btr0shuttle_tests},
    row::row0shuttle_tests,
    tests::test0shuttle::bug_is_planted,
};

/// `ULINT_UNDEFINED` for the match fields of a cursor not positioned by
/// a leaf-level search.
pub const MATCH_UNDEFINED: usize = usize::MAX;

/// `btr_cur_t`: a tree cursor.
#[derive(Clone, Debug)]
pub struct BtrCur {
    /// The page the cursor is on.
    pub page: PageId,
    /// The record the cursor is on (an offset in the page).
    pub rec: usize,
    /// How the cursor was positioned.
    pub flag: BtrCurFlag,
    /// `tree_height`: the number of levels, set by a search.
    pub tree_height: usize,
    /// Fields matched with the record above the search position.
    pub up_match: usize,
    /// Bytes matched in the next field of that record.
    pub up_bytes: usize,
    /// Fields matched with the record below the search position.
    pub low_match: usize,
    /// Bytes matched in the next field of that record.
    pub low_bytes: usize,
    /// `left_block`: the left sibling latched by `BTR_SEARCH_PREV` /
    /// `BTR_MODIFY_PREV`.
    pub left_page: Option<PageId>,
    /// Whether searches fill in [`low`](Self::low). Only backward scans
    /// need it.
    pub keep_low: bool,
    /// The lower limit of the leaf: the key of the node pointer that the
    /// last search followed to it. All keys on the pages before are below
    /// it. `None` if it isn't known, or if the leaf is the first one.
    ///
    /// It is right as long as the modify clock of the leaf stays the same,
    /// because a split that raises the limit increments the clock.
    pub low: Option<DTuple>,
    /// The transaction of `cursor->thr`: a `BTR_INSERT` search buffers
    /// the entry in the insert buffer (stamped with this id) only when it
    /// is set.
    pub thr_trx_id: Option<TrxId>,
    /// A split to be finished by [`btr_blink_finish_all`]: the one that an
    /// insert has made after a `BTR_MODIFY_SPLIT` search, or else the last
    /// one that a writer's search has met. That one may have been left behind
    /// by a crash or for want of space.
    ///
    /// [`btr_blink_finish_all`]: crate::btr::btr0blink::btr_blink_finish_all
    pub split: Option<UnfinishedSplit>,
    /// The key of a leaf that [`btr_cur_delete_on_leaf`] has left nearly
    /// empty, for [`btr_merge_in_steps`].
    ///
    /// [`btr_merge_in_steps`]: crate::btr::btr0merge::btr_merge_in_steps
    pub merge: Option<DTuple>,
}

impl BtrCur {
    /// `btr_cur_position`: a cursor on `rec` of `page`.
    pub fn new(page: PageId, rec: usize) -> Self {
        BtrCur {
            page,
            rec,
            flag: BtrCurFlag::Binary,
            tree_height: 0,
            up_match: MATCH_UNDEFINED,
            up_bytes: 0,
            low_match: MATCH_UNDEFINED,
            low_bytes: 0,
            left_page: None,
            keep_low: false,
            low: None,
            thr_trx_id: None,
            split: None,
            merge: None,
        }
    }

    /// The search has ended on a leaf with the match state `m`.
    fn set_match(&mut self, m: &MatchCache) {
        self.low_match = m.low_fields;
        self.low_bytes = m.low_bytes;
        self.up_match = m.up_fields;
        self.up_bytes = m.up_bytes;
    }

    /// A cursor on the root of `index`, not positioned on a record.
    pub fn for_index(index: &IndexDef) -> Self {
        Self::new(index.root_page_id(), 0)
    }
}

/// The change that an undo record is for.
pub enum UndoFor<'a> {
    /// The insert of this entry.
    Insert(&'a DTuple),
    /// The update of a record, or its delete mark.
    Modify {
        page: PageId,
        rec: usize,
        offsets: &'a RecOffsets,
        /// `None` for a delete mark.
        update: Option<&'a Upd>,
        cmpl_info: usize,
    },
}

/// The transaction side of B-tree modifications: record locks and undo
/// logging (`btr_cur_ins_lock_and_undo` and its siblings). The row layer
/// implements it; operations with `BTR_NO_LOCKING_FLAG |
/// BTR_NO_UNDO_LOG_FLAG` need none.
pub trait BtrTrx<IO: BtrIo + ?Sized>: Send {
    /// Builds the undo record of `what`, a change of the clustered index
    /// `index`, finds its place, and latches the pages for it. It changes
    /// nothing. The caller doesn't call it with `BTR_NO_UNDO_LOG_FLAG`.
    ///
    /// Then the caller can find out with a dry run whether the rest of its
    /// change is possible, see [`undo_ahead`](Self::undo_ahead).
    /// [`undo_write`](Self::undo_write) comes before all its other changes.
    fn undo_reserve(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        what: UndoFor<'_>,
    ) -> Result<(), Stop>;

    /// Does on `ahead` what [`undo_write`](Self::undo_write) is going to do to
    /// `space`. The dry run of an allocation in `space` begins with this,
    /// because the undo log can be in the same tablespace.
    fn undo_ahead(
        &mut self,
        ahead: &mut Ahead<'_>,
        space: SpaceId,
    ) -> Result<(), Stop>;

    /// Writes the undo record for which [`undo_reserve`](Self::undo_reserve)
    /// has found the place, and returns its roll pointer.
    fn undo_write(&mut self, io: &mut IO) -> Result<RollPtr, DbErr>;

    /// `lock_rec_insert_check_and_lock` for an insert before the record
    /// with heap number `next_heap_no` of `page`. Returns whether the new
    /// record may have to inherit gap locks of its successor, or an error
    /// such as [`DbErr::LockWait`].
    fn insert_check_and_lock(
        &mut self,
        flags: usize,
        index: &IndexDef,
        page: crate::lock::lock0types::PageRef,
        next_heap_no: usize,
    ) -> Result<bool, DbErr>;

    /// The transaction id written into modified clustered index records.
    fn trx_id(&self) -> TrxId;

    /// The rollback context for freeing externally stored fields
    /// (`trx_is_recv(trx) ? RB_RECOVERY : RB_NORMAL`).
    fn rb_ctx(&self) -> RbCtx {
        RbCtx::Normal
    }

    /// `lock_clust_rec_modify_check_and_lock` (clustered index; `rec_trx_id`
    /// is the `DB_TRX_ID` of the record, for its implicit lock) or
    /// `lock_sec_rec_modify_check_and_lock` (secondary index) for the
    /// record with heap number `heap_no` of `page`.
    fn modify_check_and_lock(
        &mut self,
        flags: usize,
        index: &IndexDef,
        page: crate::lock::lock0types::PageRef,
        heap_no: usize,
        rec_trx_id: Option<TrxId>,
    ) -> Result<(), DbErr>;
}

/// A [`BtrTrx`] that takes record locks in a lock system and writes no
/// undo log.
pub struct LockOnlyTrx {
    /// The lock system.
    pub lock_sys: crate::lock::lock0lock::LockSys,
    /// The transaction.
    pub trx: crate::lock::lock0trx::TrxHandle,
}

impl<IO: BtrIo + ?Sized> BtrTrx<IO> for LockOnlyTrx {
    fn undo_reserve(
        &mut self,
        _: &mut IO,
        _: &IndexDef,
        _: UndoFor<'_>,
    ) -> Result<(), Stop> {
        Ok(())
    }

    fn undo_ahead(
        &mut self,
        _: &mut Ahead<'_>,
        _: SpaceId,
    ) -> Result<(), Stop> {
        Ok(())
    }

    fn undo_write(&mut self, _: &mut IO) -> Result<RollPtr, DbErr> {
        Ok(0)
    }

    fn insert_check_and_lock(
        &mut self,
        flags: usize,
        index: &IndexDef,
        page: crate::lock::lock0types::PageRef,
        next_heap_no: usize,
    ) -> Result<bool, DbErr> {
        let check = self.lock_sys.rec_insert_check_and_lock(
            flags,
            &self.trx,
            page,
            next_heap_no,
            crate::lock::lock0types::LockIndex {
                table_id: index.table_id,
                index_id: index.id,
            },
        )?;
        if !check.status.is_granted() {
            return Err(DbErr::LockWait);
        }
        Ok(check.inherit)
    }

    fn trx_id(&self) -> TrxId {
        self.trx.id()
    }

    fn modify_check_and_lock(
        &mut self,
        flags: usize,
        index: &IndexDef,
        page: crate::lock::lock0types::PageRef,
        heap_no: usize,
        _rec_trx_id: Option<TrxId>,
    ) -> Result<(), DbErr> {
        let lidx = crate::lock::lock0types::LockIndex {
            table_id: index.table_id,
            index_id: index.id,
        };
        let status = if index.is_clust() {
            // Without a transaction system there are no implicit locks
            // to convert.
            self.lock_sys.clust_rec_modify_check_and_lock(
                flags, &self.trx, page, heap_no, lidx, None,
            )?
        } else {
            self.lock_sys.sec_rec_modify_check_and_lock(
                flags, &self.trx, page, heap_no, lidx,
            )?
        };
        if !status.is_granted() {
            return Err(DbErr::LockWait);
        }
        Ok(())
    }
}

/// `btr_cur_latch_leaves`: latches the leaf `page` and its siblings
/// as `latch_mode` requires, left to right. For `BTR_MODIFY_TREE`, `before` is
/// the page before it, which the caller has found through the tree, or a
/// page further left if the ones in between have no node pointer: the
/// link to it isn't used or checked. The index latch must be held
/// (S or X), so the sibling links cannot change; 1.0.6 reads the left
/// sibling's number from the buffer-fixed, unlatched page. Here a page
/// that this mtr does not hold is S-latched for that read and released
/// before the left sibling is latched: a forward scan holds the left page and
/// needs this one next.
fn btr_cur_latch_leaves<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    before: Option<PageId>,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), Stop> {
    let space = page.space_id;
    match latch_mode {
        BTR_MODIFY_TREE => {
            let mut left = before;
            while let Some(lp) = left {
                let held = io.page_latch(lp).is_some();
                io.try_latch(lp, PageLatch::X)?;
                let p = frame(io, lp)?;
                let next = btr_page_get_next(p);
                if next == page.page_no {
                    break;
                }
                // The pages in between have no node pointer yet
                // (btr0blink.rs).
                if !page_has_prefixes(p) || next == FILL_NULL {
                    return Err(DbErr::Corruption.into());
                }
                if !held {
                    io.release_page(lp);
                }
                left = Some(PageId { space_id: space, page_no: next });
            }
            io.try_latch(page, PageLatch::X)?;
            let right = btr_page_get_next(frame(io, page)?);
            if right != FILL_NULL {
                let rp = PageId { space_id: space, page_no: right };
                io.try_latch(rp, PageLatch::X)?;
            }
        }
        BTR_SEARCH_PREV | BTR_MODIFY_PREV => {
            let latch = if latch_mode == BTR_SEARCH_PREV {
                PageLatch::S
            } else {
                PageLatch::X
            };
            let left = left_sibling(io, page)?;
            cursor.left_page = None;
            if left != FILL_NULL {
                let lp = PageId { space_id: space, page_no: left };
                io.try_latch(lp, latch)?;
                cursor.left_page = Some(lp);
                if btr_page_get_next(frame(io, lp)?) != page.page_no {
                    return Err(DbErr::Corruption.into());
                }
            }
            io.try_latch(page, latch)?;
            if btr_page_get_prev(frame(io, page)?) != left {
                return Err(DbErr::Corruption.into());
            }
        }
        _ => return Err(DbErr::Error.into()),
    }
    Ok(())
}

/// The left sibling of the leaf `page`, read under the latch this mtr
/// holds on it or under a short S latch.
fn left_sibling<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<PageNo, Stop> {
    if io.page_latch(page).is_some() {
        return Ok(btr_page_get_prev(frame(io, page)?));
    }
    io.try_latch(page, PageLatch::S)?;
    let left = btr_page_get_prev(frame(io, page)?);
    io.release_page(page);
    Ok(left)
}

/// Where a search goes.
enum Aim<'a> {
    /// To the key of `tuple`, with `mode` on the leaf and with `page_mode` on
    /// the levels above.
    Key {
        tuple: &'a DTuple,
        key: Option<TupleKey>,
        mode: usize,
        page_mode: usize,
    },
    /// Before the first record of the index.
    First,
    /// Behind the last record of the index.
    Last,
    /// To some record.
    Random,
}

impl<'a> Aim<'a> {
    fn key(
        index: &IndexDef,
        tuple: &'a DTuple,
        mode: usize,
    ) -> Result<Self, DbErr> {
        let page_mode = match mode {
            PAGE_CUR_GE => PAGE_CUR_L,
            PAGE_CUR_G => PAGE_CUR_LE,
            PAGE_CUR_L | PAGE_CUR_LE => mode,
            _ => return Err(DbErr::Error),
        };
        let key = TupleKey::new(index, tuple)?;
        Ok(Aim::Key { tuple, key, mode, page_mode })
    }

    /// The record of `p`, on level `h`, where the search ends, and the page to
    /// the right if it goes on there.
    #[inline(always)]
    fn find(
        &self,
        p: &[u8],
        index: &IndexDef,
        h: usize,
        m: &mut MatchCache,
    ) -> Result<(usize, Option<PageNo>), DbErr> {
        let rec = match self {
            Aim::Key { tuple, key, mode, page_mode } => {
                let mode = if h == 0 { *mode } else { *page_mode };
                let key = key.as_ref();
                #[cfg(test)]
                if is_planted(Plant::UpperLimitForgotten) {
                    (m.up_fields, m.up_bytes) = (0, 0);
                }
                let rec =
                    page_cur_search_with_key(p, index, tuple, key, mode, m)?;
                let next =
                    btr_search_goes_right(p, index, tuple, mode, rec, m)?;
                return Ok((rec, next));
            }
            Aim::First if h == 0 => page_get_infimum_rec(p),
            Aim::First => page_rec_get_next(p, page_get_infimum_rec(p))?,
            Aim::Last => {
                let end = page_get_supremum_rec(p);
                let next = btr_page_get_next(p);
                // The last node pointer may lead to a page that was split
                // since.
                if next != FILL_NULL
                    && page_has_prefixes(p)
                    && !page_is_salvaged(p)
                {
                    return Ok((end, Some(next)));
                }
                if h == 0 { end } else { page_rec_get_prev(p, end)? }
            }
            Aim::Random => {
                let rec = page_cur_open_on_rnd_user_rec(p)?;
                if h > 0 && page_rec_is_infimum(rec) {
                    // A non-leaf page always has a node pointer.
                    return Err(DbErr::Corruption);
                }
                rec
            }
        };
        Ok((rec, None))
    }
}

/// The way of a search from the root to `level`. It never waits: if it can't get
/// a latch at once, it stops, and the next try begins at the root. The caller
/// has latched the index.
///
/// The latches of the way (design D7, Q1): 1.0.6 buffer-fixes the
/// non-leaf pages without a latch (`RW_NO_LATCH`), relying on the index
/// latch: only a tree modification, under the index X latch, changes
/// them. There is no fix-only access here, so:
///
/// * under `BTR_MODIFY_TREE` / `BTR_CONT_MODIFY_TREE` (index X held) the
///   non-leaf pages are X-latched and kept: the modification writes the
///   father pages later, and no other mtr can be on them;
/// * otherwise (index S held) they are S-latched with latch coupling: the
///   father is released once the child is latched.
///
/// The leaf gets the mode's latch directly when the search knows it is
/// a leaf (`SEARCH_LEAF` S, `MODIFY_LEAF` X). If the root turns out to be the
/// leaf, or if the mode latches siblings, the search first gives back the
/// latch that it took. A latch held before the search is never given back.
struct Search<'a> {
    index: &'a IndexDef,
    aim: Aim<'a>,
    m: MatchCache,
    latch_mode: usize,
    /// The level the search ends on.
    level: usize,
    /// The page to go to, and its level (`None`: the root, level unknown).
    page_no: PageNo,
    height: Option<usize>,
    /// Whether the search itself latches that page.
    taken: bool,
    /// Whether it comes to that page from the left.
    is_right: bool,
    /// Whether the leaf is latched together with its siblings.
    has_siblings: bool,
    /// The page that it comes from, which it has S-latched.
    from: Option<PageId>,
    /// It gives back neither the index nor a page. The pages count as used only
    /// once the caller knows that it needs no second search
    /// ([`BtrIo::keep_only`]).
    keeps_all: bool,
    /// For `BTR_MODIFY_TREE`: the page before the last page that has one
    /// under the same father, and its level. The page before the leaf is
    /// the last one below it.
    before: Option<(PageNo, usize)>,
}

impl<'a> Search<'a> {
    fn new(index: &'a IndexDef, aim: Aim<'a>, latch_mode: usize) -> Self {
        Search {
            index,
            aim,
            m: MatchCache::default(),
            latch_mode,
            level: 0,
            page_no: index.page,
            height: None,
            taken: false,
            is_right: false,
            has_siblings: false,
            from: None,
            keeps_all: false,
            before: None,
        }
    }

    /// The page to go to.
    fn page(&self) -> PageId {
        PageId { space_id: self.index.space, page_no: self.page_no }
    }

    fn modifies_tree(&self) -> bool {
        matches!(self.latch_mode, BTR_MODIFY_TREE | BTR_CONT_MODIFY_TREE)
    }

    /// Whether the mode latches the siblings of the leaf, too.
    fn wants_siblings(&self) -> bool {
        matches!(
            self.latch_mode,
            BTR_MODIFY_TREE | BTR_SEARCH_PREV | BTR_MODIFY_PREV
        )
    }

    /// The latch that the mode wants on a page of level `h`.
    fn latch_on(&self, h: usize) -> PageLatch {
        match self.latch_mode {
            BTR_MODIFY_TREE | BTR_CONT_MODIFY_TREE => PageLatch::X,
            BTR_MODIFY_LEAF | BTR_MODIFY_PREV if h == 0 => PageLatch::X,
            BTR_MODIFY_SPLIT if h == self.level => PageLatch::X,
            _ => PageLatch::S,
        }
    }

    /// The latch to take on [`Self::page`] at first.
    #[inline]
    fn first_latch(&self) -> PageLatch {
        match self.height {
            None if self.modifies_tree() => PageLatch::X,
            None => PageLatch::S,
            // The search only reads where its siblings are.
            Some(0) if self.wants_siblings() => PageLatch::S,
            Some(h) => self.latch_on(h),
        }
    }

    /// Checks the frame `p` of [`Self::page`] and returns its level.
    #[inline]
    fn arrive(&self, p: &[u8], cursor: &mut BtrCur) -> Result<usize, DbErr> {
        if let (true, Some(h)) = (self.is_right, self.height) {
            check_right(p, h)?;
            return Ok(h);
        }
        if page_is_comp(p) != self.index.comp {
            return Err(DbErr::Corruption);
        }
        let h = page_get_level(p);
        match self.height {
            Some(height) if height != h => return Err(DbErr::Corruption),
            Some(_) => {}
            None => {
                btr_root_note_segs(p, self.index);
                cursor.tree_height = h + 1;
            }
        }
        Ok(h)
    }

    /// The search goes on from `page` to the page `page_no` on level `h`.
    fn go_to(&mut self, page: PageId, page_no: PageNo, h: usize) {
        self.from = (self.taken && !self.modifies_tree()).then_some(page);
        self.is_right = self.height == Some(h);
        (self.page_no, self.height) = (page_no, Some(h));
        self.taken = false;
    }

    /// Goes on until `cursor` is on the level where the search ends.
    fn run<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        cursor: &mut BtrCur,
    ) -> Result<(), Stop> {
        let index = self.index;
        loop {
            let page = self.page();
            #[cfg(all(test, innodb_shuttle))]
            if io.page_latch(page).is_none() {
                self.release_too_early(io);
            }
            let held = io.try_hold(page, self.first_latch())?;
            let (mut p, latch) = (held.frame, held.latch);
            self.taken |= held.is_new;
            if let Some(from) = self.from.take()
                && !self.keeps_all
            {
                io.release_page(from);
                p = io.held(page)?;
            }
            let h = self.arrive(p, cursor)?;
            if h == 0 && self.wants_siblings() {
                if !self.has_siblings {
                    self.latch_siblings(io, cursor)?;
                    continue;
                }
            } else if latch < self.latch_on(h) {
                // The root is the leaf. Another thread can raise it before it
                // is latched again, because the index latch is only shared.
                if self.taken {
                    io.release_page(page);
                }
                io.try_latch(page, self.latch_on(h))?;
                continue;
            }
            if h == 0
                && !self.modifies_tree()
                && self.latch_mode != BTR_MODIFY_SPLIT
                && !self.keeps_all
            {
                io.release_index(index.root_page_id());
                p = io.held(page)?;
            }
            let (rec, next) = self.aim.find(p, index, h, &mut self.m)?;
            if let Some(next) = next {
                if h == 0 && cursor.keep_low {
                    cursor.low = Some(btr_page_high_key(p, index)?);
                }
                if matches!(
                    self.latch_mode,
                    BTR_MODIFY_LEAF | BTR_MODIFY_SPLIT
                ) && page_is_unfinished(p)
                {
                    let key = btr_page_high_key(p, index)?;
                    cursor.split = Some(UnfinishedSplit { level: h, key });
                }
                if h == 0 && self.wants_siblings() {
                    self.right_with_siblings(io, next, cursor)?;
                    continue;
                }
                if self.latch_mode == BTR_MODIFY_TREE {
                    self.before = Some((page.page_no, h));
                }
                self.height = Some(h);
                self.go_to(page, next, h);
                continue;
            }
            (cursor.page, cursor.rec) = (page, rec);
            if h == self.level {
                if h == 0 && matches!(self.aim, Aim::Key { .. }) {
                    cursor.set_match(&self.m);
                }
                return Ok(());
            }
            if h < self.level {
                return Err(DbErr::Corruption.into());
            }
            if h == 1 && cursor.keep_low {
                let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
                cursor.low = node_ptr_key(p, rec, index, &offsets)?;
            }
            if self.latch_mode == BTR_MODIFY_TREE
                && let Some(before) = btr_child_before(p, rec, index)?
            {
                self.before = Some((before, h - 1));
            }
            let child = btr_page_get_child_page_no(p, rec, index)?;
            self.go_to(page, child, h - 1);
        }
    }

    /// The planted mistakes of a search that gives up its latches before it
    /// has the next one.
    #[cfg(all(test, innodb_shuttle))]
    fn release_too_early<IO: BtrIo + ?Sized>(&mut self, io: &mut IO) {
        let holds_nothing = bug_is_planted(btr0shuttle_tests::NOTHING_HELD)
            && !self.modifies_tree()
            && self.height.is_some();
        let bug = btr0blink_shuttle_tests::SEARCH_RELEASES_FIRST;
        if !holds_nothing && !bug_is_planted(bug) {
            return;
        }
        if holds_nothing {
            io.release_index(self.index.root_page_id());
        }
        if let Some(from) = self.from.take() {
            io.release_page(from);
            // Others have time to merge the next page, which hardly happens by
            // chance.
            let steps = shuttle::rand::thread_rng().gen_range(0..200);
            (0..steps).for_each(|_| shuttle::thread::yield_now());
        }
    }

    /// [`Self::run`] to a leaf that the mode latches alone, with the latch of the
    /// index.
    fn try_run<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        cursor: &mut BtrCur,
    ) -> Result<(), Stop> {
        self.keeps_all = true;
        let savepoint = io.savepoint();
        io.try_lock_index(self.index, false)?;
        self.run(io, cursor)?;
        io.keep_only(savepoint, cursor.page);
        Ok(())
    }

    /// Latches the leaf and its siblings for the mode. If the leaf is the root,
    /// another thread can raise it before it is latched again, because the
    /// index latch is only shared. Then the search begins again.
    #[inline(never)]
    fn latch_siblings<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        cursor: &mut BtrCur,
    ) -> Result<(), Stop> {
        let page = self.page();
        let latch = io.page_latch(page);
        let p = io.held(page)?;
        let level = page_get_level(p);
        let has_left = btr_page_get_prev(p) != FILL_NULL;
        if self.taken && (has_left || latch < Some(self.latch_on(level))) {
            io.release_page(page);
        }
        let before = match self.before {
            Some((no, at)) => {
                let ways = &mut vec![];
                Some(btr_last_page_below(io, self.index, no, at, 0, ways)?)
            }
            None => None,
        };
        btr_cur_latch_leaves(io, page, before, self.latch_mode, cursor)?;
        if page_get_level(io.held(page)?) == level {
            self.has_siblings = true;
        } else {
            io.release_page(page);
            (self.page_no, self.height) = (self.index.page, None);
        }
        Ok(())
    }

    /// The search goes on with `next`, the page to the right of the leaf on
    /// which it was so far. That one becomes the left sibling.
    #[inline(never)]
    fn right_with_siblings<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        next: PageNo,
        cursor: &mut BtrCur,
    ) -> Result<(), Stop> {
        let page = self.page();
        let next = PageId { page_no: next, ..page };
        if self.latch_mode == BTR_MODIFY_TREE {
            // `next` is latched already.
            let right = btr_page_get_next(io.held(next)?);
            if right != FILL_NULL {
                let right = PageId { page_no: right, ..page };
                io.try_latch(right, PageLatch::X)?;
            }
        } else {
            io.try_latch(next, self.latch_on(0))?;
            if let Some(left) = cursor.left_page.replace(page) {
                io.release_page(left);
            }
        }
        (self.page_no, self.is_right, self.taken) =
            (next.page_no, true, false);
        Ok(())
    }
}

/// Whether `p`, to which a search has gone from the left, is on level `h`.
fn check_right(p: &[u8], h: usize) -> Result<(), DbErr> {
    if !page_has_prefixes(p) || page_get_level(p) != h {
        return Err(DbErr::Corruption);
    }
    Ok(())
}

/// `btr_cur_search_to_nth_level` to a leaf, if every page is in the pool and no
/// latch has to be waited for. Of what it latches, only the leaf stays latched,
/// if `latch_mode` latches it alone. In the other modes the latches are those of
/// [`btr_cur_search_level`]. If it stops, `io` keeps some of the latches, and
/// the caller has to end the mini-transaction. `cursor` is anywhere then.
///
/// With `BTR_INSERT`, possibly OR-ed with `BTR_IGNORE_SEC_UNIQUE`, the insert
/// buffer can take `tuple` instead, if the leaf isn't in the pool
/// (`BtrCurFlag::InsertToIbuf`). Then `io` keeps the latches above the leaf.
pub(crate) fn btr_cur_try_search<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    tuple: &DTuple,
    mode: usize,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), Stop> {
    let is_insert = latch_mode & BTR_INSERT != 0;
    let ignore_sec_unique = latch_mode & BTR_IGNORE_SEC_UNIQUE != 0;
    let latch_mode = latch_mode & !(BTR_INSERT | BTR_IGNORE_SEC_UNIQUE);
    if !matches!(latch_mode, BTR_SEARCH_LEAF | BTR_MODIFY_LEAF) {
        return btr_cur_search_level(
            io, index, 0, tuple, mode, latch_mode, cursor,
        );
    }
    cursor.low = None;
    cursor.split = None;
    cursor.flag = BtrCurFlag::Binary;
    let aim = Aim::key(index, tuple, mode)?;
    let mut s = Search::new(index, aim, latch_mode);
    let r = s.try_run(io, cursor);
    // The latch on the father makes sure that `tuple` still belongs to the
    // leaf. That isn't known for a page to the right of it.
    if let Err(Stop::Page(page)) = r
        && is_insert
        && s.height == Some(0)
        && !s.is_right
        && btr_cur_try_insert_to_ibuf(
            io,
            index,
            tuple,
            page,
            ignore_sec_unique,
            cursor,
        )?
    {
        return Ok(());
    }
    r
}

/// The same for [`btr_cur_open_at_index_side`].
pub(crate) fn btr_cur_try_open_at_index_side<IO: BtrIo + ?Sized>(
    io: &mut IO,
    from_left: bool,
    index: &IndexDef,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), Stop> {
    cursor.low = None;
    let aim = if from_left { Aim::First } else { Aim::Last };
    Search::new(index, aim, latch_mode).try_run(io, cursor)
}

/// The leaf to which the last insert of a cursor went.
#[derive(Clone, Copy)]
pub(crate) struct LastLeaf {
    page: PageId,
    clock: ModifyClock,
    /// The insert before went there, too. Only then the next one tries it, so
    /// that keys in random order don't latch a leaf for nothing.
    again: bool,
}

impl LastLeaf {
    /// Notes `leaf`, which has just got a record and is still latched: no
    /// split can come in between.
    pub(crate) fn note<P: BufferPool, L: MtrLogSink>(
        last: &mut Option<LastLeaf>,
        mtr: &Mtr<'_, P, L>,
        leaf: Slot,
    ) {
        let page = mtr.page_id(leaf);
        let again = last.is_some_and(|l| l.page == page);
        *last = Some(LastLeaf { page, clock: mtr.modify_clock(leaf), again });
    }
}

/// [`btr_cur_try_search`] for an insert, without the way down: `entry` belongs to
/// the leaf `last`, which hasn't lost a record since then. `None`: `mtr` holds
/// nothing, and the search has to start at the root.
///
/// The design is in `docs/design/insert-remembered-leaf.md`.
pub(crate) fn btr_cur_try_last_leaf<P: BufferPool, L: MtrLogSink>(
    mtr: &mut Mtr<'_, P, L>,
    index: &IndexDef,
    entry: &DTuple,
    last: Option<LastLeaf>,
    cursor: &mut BtrCur,
) -> Result<Option<Slot>, DbErr> {
    let Some(last) = last.filter(|l| l.again) else { return Ok(None) };
    let Ok(slot) = mtr.try_get(last.page, LatchMode::Exclusive) else {
        return Ok(None);
    };
    if mtr.modify_clock(slot) == last.clock {
        let p = mtr.bytes(slot);
        let key = TupleKey::new(index, entry)?;
        let (mode, mut m) = (PAGE_CUR_LE, MatchCache::default());
        let rec = page_cur_search_with_key(
            p,
            index,
            entry,
            key.as_ref(),
            mode,
            &mut m,
        )?;
        let is_past = page_rec_is_supremum(page_rec_get_next(p, rec)?)
            && btr_page_get_next(p) != FILL_NULL;
        #[cfg(all(test, innodb_shuttle))]
        let is_past = is_past && !bug_is_planted(row0shuttle_tests::PAST_LEAF);
        // Between two records of this leaf, or behind the last one of the
        // index. Elsewhere it may belong to a neighbour.
        if !page_rec_is_infimum(rec) && !is_past {
            (cursor.page, cursor.rec) = (last.page, rec);
            cursor.set_match(&m);
            return Ok(Some(slot));
        }
    }
    mtr.release(slot);
    Ok(None)
}

/// `btr_cur_search_to_nth_level`: positions `cursor` on `level` of the
/// tree by `tuple` and `mode` (`PAGE_CUR_L`, ...; inserts use
/// `PAGE_CUR_LE`). On the levels above the target the search mode is
/// mapped so the descent ends in the right child: `GE` searches with `L`
/// and `G` with `LE`. The latches are those of [`Search`]. If it stops, `io`
/// keeps what it has latched, and `cursor` is anywhere.
pub(crate) fn btr_cur_search_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    tuple: &DTuple,
    mode: usize,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), Stop> {
    // `PAGE_CUR_L` finds the father of an empty leaf by its high key.
    debug_assert!(level == 0 || matches!(mode, PAGE_CUR_L | PAGE_CUR_LE));
    debug_assert!(
        level == 0
            || matches!(latch_mode, BTR_CONT_MODIFY_TREE | BTR_MODIFY_SPLIT)
    );
    *cursor = BtrCur {
        keep_low: cursor.keep_low,
        thr_trx_id: cursor.thr_trx_id,
        ..BtrCur::for_index(index)
    };
    if latch_mode == BTR_CONT_MODIFY_TREE {
        debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    } else {
        io.try_lock_index(index, latch_mode == BTR_MODIFY_TREE)?;
    }
    let mut s = Search::new(index, Aim::key(index, tuple, mode)?, latch_mode);
    s.level = level;
    s.run(io, cursor)
}

/// If all pages are in the pool, a loop of searches never waits. Others that
/// Tokio runs on the same thread would then wait for its end.
#[cfg(any(test, feature = "test-hooks"))]
async fn others_get_a_turn() {
    tokio::task::coop::consume_budget().await;
}

/// [`btr_cur_try_search`] or, above the leaves, [`btr_cur_search_level`], for
/// tests, which wait. `latch_mode` can be OR-ed with `BTR_ESTIMATE`.
#[cfg(any(test, feature = "test-hooks"))]
pub async fn btr_cur_search_to_nth_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    tuple: &DTuple,
    mode: usize,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let latch = latch_mode & !BTR_ESTIMATE;
    others_get_a_turn().await;
    waiting(io, |io| match level {
        0 => btr_cur_try_search(io, index, tuple, mode, latch, cursor),
        _ => {
            btr_cur_search_level(io, index, level, tuple, mode, latch, cursor)
        }
    })
    .await
}

/// The key of the node pointer `rec`, without the child page number, or
/// `None` for the first one of a level: its page has no lower limit, and
/// the key stored there means nothing.
fn node_ptr_key(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
) -> Result<Option<DTuple>, DbErr> {
    if rec_get_info_bits(p, rec, index.comp) & REC_INFO_MIN_REC_FLAG != 0 {
        return Ok(None);
    }
    page_rec_prefix_to_dtuple(p, rec, index, offsets.n_fields() - 1).map(Some)
}

/// The `BUF_GET_IF_IN_POOL` step of a `BTR_INSERT` search on the leaf
/// level, whose leaf `page` is not in the buffer pool: if the insert buffer
/// should be tried for `index`, buffer `tuple` for it (`ibuf_insert`). Returns
/// whether it was buffered (`BTR_CUR_INSERT_TO_IBUF`).
fn btr_cur_try_insert_to_ibuf<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    tuple: &DTuple,
    page: PageId,
    ignore_sec_unique: bool,
    cursor: &mut BtrCur,
) -> Result<bool, Stop> {
    let Some(trx_id) = cursor.thr_trx_id else {
        return Ok(false);
    };
    let Some(ibuf) = io.ibuf_hooks() else {
        return Ok(false);
    };
    if !ibuf.should_try(index, ignore_sec_unique) {
        return Ok(false);
    }
    let cannot_grow = io.cannot_grow();
    let frames = io.take_frames();
    if !ibuf.try_insert(index, tuple, page, trx_id, cannot_grow, frames)? {
        return Ok(false);
    }
    cursor.flag = BtrCurFlag::InsertToIbuf;
    cursor.page = page;
    Ok(true)
}

/// `btr_cur_open_at_index_side`: positions `cursor` before the first
/// (`from_left`) or after the last record of the index, with the latches
/// of [`Search`].
#[cfg(any(test, feature = "test-hooks"))]
pub async fn btr_cur_open_at_index_side<IO: BtrIo + ?Sized>(
    io: &mut IO,
    from_left: bool,
    index: &IndexDef,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let latch = latch_mode & !BTR_ESTIMATE;
    others_get_a_turn().await;
    cursor.left_page = None;
    waiting(io, |io| match latch {
        BTR_SEARCH_LEAF | BTR_MODIFY_LEAF => {
            btr_cur_try_open_at_index_side(io, from_left, index, latch, cursor)
        }
        _ => {
            cursor.low = None;
            io.try_lock_index(index, latch == BTR_MODIFY_TREE)?;
            let aim = if from_left { Aim::First } else { Aim::Last };
            Search::new(index, aim, latch).run(io, cursor)
        }
    })
    .await
}

/// `btr_cur_open_at_rnd_pos`: positions `cursor` on a randomly chosen
/// record of the index: on every level a random user record of the page
/// ([`page_cur_open_on_rnd_user_rec`]) and, above the leaf, its child.
/// On an empty tree the cursor is on the infimum of the root. It latches and
/// stops as [`btr_cur_try_search`] does.
// ref: btr/btr0cur.c btr_cur_open_at_rnd_pos_func
pub(crate) fn btr_cur_try_open_at_rnd_pos<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), Stop> {
    cursor.low = None;
    Search::new(index, Aim::Random, latch_mode).try_run(io, cursor)
}

/// The outcome of an optimistic insert.
#[derive(Debug, PartialEq, Eq)]
pub enum InsertResult {
    /// The record was inserted at this offset of the cursor page.
    Inserted(usize),
    /// `DB_FAIL`: the record does not fit; retry pessimistically.
    Fail,
}

/// `btr_cur_insert_if_possible`: inserts `tuple` after the cursor if it
/// fits, reorganizing the page if needed.
pub(crate) fn btr_cur_insert_if_possible<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<Option<usize>, DbErr> {
    if let Some(rec) = tuple_insert(io, cursor, index, tuple, n_ext)? {
        return Ok(Some(rec));
    }
    if btr_page_reorganize(io, cursor.page, index)? {
        cursor.rec = page_cur_search(
            frame(io, cursor.page)?,
            index,
            tuple,
            PAGE_CUR_LE,
        )?;
        return tuple_insert(io, cursor, index, tuple, n_ext);
    }
    Ok(None)
}

/// `page_cur_tuple_insert` after the cursor record, logged
/// (`MLOG_(COMP_)REC_INSERT`, or on a compressed page the record and, if
/// it did not fit, the reorganized page). The cursor follows a
/// reorganization of a compressed page.
fn tuple_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<Option<usize>, DbErr> {
    btr_page_tuple_insert(io, cursor, index, tuple, n_ext)
}

/// `dtuple_convert_big_rec` for a page of `zip_size` (0: uncompressed;
/// `dtuple_convert_big_rec_zip`).
fn convert_big_rec(
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: &mut usize,
    zip_size: usize,
) -> Result<Option<BigRec>, DbErr> {
    dtuple_convert_big_rec_zip(index, entry, n_ext, zip_size)
}

/// The first half of `btr_cur_ins_lock_and_undo`: checks the locks for an
/// insert. Returns `inherit`.
fn ins_lock<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<bool, DbErr> {
    let Some(thr) = thr.as_deref_mut() else {
        return Ok(false);
    };
    if flags & BTR_NO_LOCKING_FLAG != 0 {
        return Ok(false);
    }
    let p = frame(io, cursor.page)?;
    let next = page_rec_get_next(p, cursor.rec)?;
    let next_heap_no = page_rec_get_heap_no(p, next);
    let pref = page_ref(io, cursor.page)?;
    thr.insert_check_and_lock(flags, index, pref, next_heap_no)
}

/// Whether a change of `index` with `flags` writes an undo record.
fn has_undo(flags: usize, index: &IndexDef) -> bool {
    index.is_clust() && !index.is_ibuf() && flags & BTR_NO_UNDO_LOG_FLAG == 0
}

/// Finds the place for the undo record of an insert. It may stop.
fn ins_undo_reserve<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    index: &IndexDef,
    entry: &DTuple,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<(), Stop> {
    match thr.as_deref_mut() {
        Some(thr) if has_undo(flags, index) => {
            thr.undo_reserve(io, index, UndoFor::Insert(entry))
        }
        _ => Ok(()),
    }
}

/// The second half of `btr_cur_ins_lock_and_undo`: writes the undo record of
/// an insert, for which [`ins_undo_reserve`] has found the place, and its roll
/// pointer into the entry.
fn ins_undo_write<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    index: &IndexDef,
    entry: &mut DTuple,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<(), DbErr> {
    let Some(thr) = thr.as_deref_mut() else { return Ok(()) };
    if has_undo(flags, index) {
        let ptr = thr.undo_write(io)?;
        if flags & BTR_KEEP_SYS_FLAG == 0 {
            row_upd_index_entry_sys_field(entry, index, DATA_ROLL_PTR, ptr);
        }
    }
    Ok(())
}

/// `lock_update_insert` for the record `rec` just inserted on `page`.
fn lock_update_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    if let Some(sys) = io.lock_sys() {
        let p = frame(io, page)?;
        let heap_no = page_rec_get_heap_no(p, rec);
        let next = page_rec_get_next(p, rec)?;
        let next_heap_no = page_rec_get_heap_no(p, next);
        let pref = page_ref(io, page)?;
        sys.update_insert(pref, heap_no, next_heap_no);
    }
    Ok(())
}

/// `btr_cur_optimistic_insert`: inserts `entry` after the cursor if it
/// fits on the page (after a reorganization if needed). The page must be
/// X-latched. If the page has a single record the insert always succeeds
/// (so a page with one record is never split).
///
/// If it stops, or fails on a page that isn't compressed, nothing has changed.
/// On a compressed page, it finds out only by trying whether the record fits,
/// after the undo record is written.
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_optimistic_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
    big_rec: &mut Option<BigRec>,
) -> Result<InsertResult, Stop> {
    debug_assert_eq!(io.page_latch(cursor.page), Some(PageLatch::X));
    *big_rec = None;
    let mut n_ext = n_ext;
    let mut big_rec_vec = None;
    let r = optimistic_insert_low(
        io,
        flags,
        cursor,
        index,
        entry,
        &mut n_ext,
        thr,
        &mut big_rec_vec,
    );
    match r {
        Ok(InsertResult::Inserted(rec)) => {
            *big_rec = big_rec_vec;
            Ok(InsertResult::Inserted(rec))
        }
        other => {
            if let Some(v) = big_rec_vec {
                dtuple_convert_back_big_rec(entry, v);
            }
            other
        }
    }
}

/// Whether an insert of `rec_size` bytes behind `rec` splits the page `p`
/// though it may have room: the rows arrive in order, and a part of the page
/// is kept free for updates.
fn splits_early(
    p: &[u8],
    index: &IndexDef,
    rec: usize,
    rec_size: usize,
) -> Result<bool, DbErr> {
    let max_size = page_get_max_insert_size_after_reorganize(p, 1);
    Ok(index.is_clust()
        && page_get_n_recs(p) >= 2
        && page_is_leaf(p)
        && BTR_SPACE_RESERVE + rec_size > max_size
        && (btr_page_get_split_rec_to_right(p, rec)?.is_some()
            || btr_page_get_split_rec_to_left(p, rec)?.is_some()))
}

/// The sizes of the record that `entry` is to become, if all of it is stored
/// in the index.
pub(crate) fn btr_cur_sizes_without_ext(
    index: &IndexDef,
    entry: &DTuple,
) -> Result<Option<RecSizes>, DbErr> {
    let sizes = rec_converted_sizes(index, entry, 0)?;
    Ok((!rec_needs_ext(index, sizes.size, 0)).then_some(sizes))
}

/// Whether [`btr_cur_optimistic_insert`] would put a record of `size` bytes
/// behind `rec` on the page `p`, which isn't compressed, without reorganizing
/// it. `size` is that of [`btr_cur_sizes_without_ext`].
pub(crate) fn btr_cur_has_room(
    p: &[u8],
    index: &IndexDef,
    rec: usize,
    size: usize,
) -> Result<bool, DbErr> {
    let size = size.checked_sub(page_left_out(p).len());
    let size = size.ok_or(DbErr::Corruption)?;
    let gap = size;
    #[cfg(test)]
    let gap = gap - usize::from(is_planted(Plant::GapOneByteTooSmall));
    // After a split, the room is that of the records that have moved away.
    let has_room = page_get_max_insert_size(p, 1) >= size
        || page_get_max_insert_size_after_reorganize(p, 1)
            >= size.max(BTR_CUR_PAGE_REORGANIZE_LIMIT)
            && page_free_rec(p, index, gap)?.is_some();
    Ok(has_room && !splits_early(p, index, rec, size)?)
}

#[allow(clippy::too_many_arguments)]
fn optimistic_insert_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: &mut usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
    big_rec_vec: &mut Option<BigRec>,
) -> Result<InsertResult, Stop> {
    let (left_out, max_size, leaf, n_recs, zip_size) = {
        let (p, z) = io.page_zip(cursor.page)?;
        (
            page_left_out(p).len(),
            page_get_max_insert_size_after_reorganize(p, 1),
            page_is_leaf(p),
            page_get_n_recs(p),
            z.map_or(0, |z| z.data.len()),
        )
    };
    let mut rec_size = rec_get_converted_size(index, entry, *n_ext)?;
    if rec_needs_ext(index, rec_size, zip_size) {
        // Store the longest fields externally.
        match convert_big_rec(index, entry, n_ext, zip_size)? {
            Some(v) => *big_rec_vec = Some(v),
            None => return Err(DbErr::TooBigRecord.into()),
        }
        rec_size = rec_get_converted_size(index, entry, *n_ext)?;
    }
    // Only now, so that what is stored externally doesn't depend on the page:
    // the record can get longer again when pages are merged.
    rec_size = rec_size.checked_sub(left_out).ok_or(DbErr::Corruption)?;
    if zip_size != 0 {
        // There must be room for two node pointer records on an empty
        // non-leaf page, or the splits would never end. On a compressed
        // page each record has a two-byte entry in the dense directory
        // but no record header; one byte is the encoded heap_no in the
        // modification log.
        let free_space_zip =
            page_zip_empty_size(index.n_fields(), zip_size).saturating_sub(1);
        let n_uniq = index.n_unique_in_tree();
        if entry.fields.len() >= n_uniq
            && REC_NODE_PTR_SIZE
                + rec_get_converted_size_comp_prefix(
                    index,
                    &entry.fields[..n_uniq],
                )?
                .0
                - (REC_N_NEW_EXTRA_BYTES - 2)
                > free_space_zip / 2
        {
            return Err(DbErr::TooBigRecord.into());
        }
    }
    {
        let p = frame(io, cursor.page)?;
        if splits_early(p, index, cursor.rec, rec_size)? {
            return Ok(InsertResult::Fail);
        }
        if (max_size < BTR_CUR_PAGE_REORGANIZE_LIMIT || max_size < rec_size)
            // A page with both limits may have no room for a second record.
            && (n_recs > 1 || page_is_truncated(p) && max_size < rec_size)
            && page_get_max_insert_size(p, 1) < rec_size
        {
            return Ok(InsertResult::Fail);
        }
    }
    // The bits must never promise more than the page has. 1.0.6 lowers them in
    // a separate mini-transaction after the insert.
    let free_bits = leaf && !index.is_clust() && !index.is_ibuf() && {
        let slot_size = page_dir_slot_size(frame(io, cursor.page)?);
        zip_size != 0
            || ibuf_free_bits_fall(
                frame(io, cursor.page)?,
                max_size,
                rec_size + slot_size,
            )
    };
    let inherit = ins_lock(io, flags, cursor, index, thr)?;
    ins_undo_reserve(io, flags, index, entry, thr)?;
    if free_bits {
        ibuf_try_latch_bitmap_page(io, cursor.page)?;
    }
    // Nothing stops any more.
    ins_undo_write(io, flags, index, entry, thr)?;
    let n_ext = *n_ext;
    let rec = match tuple_insert(io, cursor, index, entry, n_ext)? {
        Some(rec) => rec,
        None => {
            if !btr_page_reorganize(io, cursor.page, index)? {
                if zip_size != 0 {
                    return Ok(InsertResult::Fail);
                }
                return Err(DbErr::Corruption.into());
            }
            cursor.rec = page_cur_search(
                frame(io, cursor.page)?,
                index,
                entry,
                PAGE_CUR_LE,
            )?;
            match tuple_insert(io, cursor, index, entry, n_ext)? {
                Some(rec) => rec,
                None if zip_size != 0 => return Ok(InsertResult::Fail),
                None => {
                    tracing::error!(
                        "cannot insert tuple of {rec_size} bytes into a page with max size {max_size}"
                    );
                    return Err(DbErr::Corruption.into());
                }
            }
        }
    };
    if flags & BTR_NO_LOCKING_FLAG == 0 && inherit {
        lock_update_insert(io, cursor.page, rec)?;
    }
    if free_bits {
        // On a compressed page, they may also rise after a reorganization.
        ibuf_set_free_bits_held(io, cursor.page)?;
    }
    Ok(InsertResult::Inserted(rec))
}

/// `btr_cur_pessimistic_insert`: inserts `entry` after the cursor,
/// splitting the page (or raising the root) if needed. The tree and the
/// cursor page (with its siblings on the leaf level) must be X-latched,
/// as after a `BTR_MODIFY_TREE` search. After a `BTR_MODIFY_SPLIT` search
/// the page is split in steps, and `cursor.split` says how to go on; the
/// page must have the prefix format. Returns the inserted record,
/// which may be on another page than the cursor's: the cursor is left
/// on the predecessor of the record. If it stops, nothing has changed.
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_pessimistic_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
    big_rec: &mut Option<BigRec>,
) -> Result<usize, Stop> {
    cursor.flag = BtrCurFlag::Binary;
    let zip_size = io.page_zip(cursor.page)?.1.map_or(0, |z| z.data.len());
    // On a compressed page, the attempt can fail after a change. So there it
    // comes later, when everything is latched that a split needs.
    if zip_size == 0
        && let InsertResult::Inserted(rec) = btr_cur_optimistic_insert(
            io, flags, cursor, index, entry, n_ext, thr, big_rec,
        )?
    {
        return Ok(rec);
    }
    *big_rec = None;
    ins_lock(io, flags, cursor, index, thr)?;
    let change = Change::Insert(entry, n_ext);
    let plan = latch_for_a_change(io, cursor, index, change)?;
    ins_undo_reserve(io, flags, index, entry, thr)?;
    let reserve = (flags & BTR_NO_UNDO_LOG_FLAG == 0).then(|| Reserve {
        n_extents: cursor.tree_height / 16 + 3,
        alloc_type: AllocType::Normal,
        is_needed: true,
    });
    let ahead = |io: &mut Ahead<'_>, _| {
        let (mut entry, mut n_ext) = (entry.clone(), n_ext);
        let cursor = &mut cursor.clone();
        ins_convert_big_rec(index, &mut entry, &mut n_ext, zip_size)?;
        insert_and_split(io, cursor, index, &mut entry, n_ext, false)
            .map(|_| ())
    };
    let (_, n_reserved) =
        latch_space_for(io, index, &plan, reserve.as_ref(), thr, ahead)?;
    let mut big_rec_vec = None;
    let mut change = || {
        let mut n_ext = n_ext;
        big_rec_vec = ins_convert_big_rec(index, entry, &mut n_ext, zip_size)?;
        ins_undo_write(io, flags, index, entry, thr)?;
        let expected = plan.expected(io, index, |io| {
            let (cursor, entry) = (&mut cursor.clone(), &mut entry.clone());
            insert_and_split(io, cursor, index, entry, n_ext, false)
                .map(|_| ())
        });
        let root_stays = plan.root_stays;
        let result =
            insert_and_split(io, cursor, index, entry, n_ext, root_stays);
        let result = after_the_plan(result);
        io.stop_after(&result);
        let rec = result?;
        btr_check_expected(io, expected)?;
        Ok(rec)
    };
    let result: Result<usize, Stop> = change();
    if n_reserved > 0 {
        io.release_free_extents(index.space, n_reserved);
    }
    let rec = match result {
        Ok(rec) => rec,
        Err(stop) => {
            if let Some(v) = big_rec_vec {
                dtuple_convert_back_big_rec(entry, v);
            }
            return Err(stop);
        }
    };
    if flags & BTR_NO_LOCKING_FLAG == 0 {
        // The record is on the page the split left the cursor on.
        lock_update_insert(io, cursor.page, rec)?;
    }
    *big_rec = big_rec_vec;
    Ok(rec)
}

/// Takes the longest fields out of `entry`, to be stored externally, if it is
/// too long for a page.
fn ins_convert_big_rec(
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: &mut usize,
    zip_size: usize,
) -> Result<Option<BigRec>, DbErr> {
    let size = rec_get_converted_size(index, entry, *n_ext)?;
    if !rec_needs_ext(index, size, zip_size) {
        return Ok(None);
    }
    let big_rec = convert_big_rec(index, entry, n_ext, zip_size)?;
    big_rec.map(Some).ok_or(DbErr::TooBigRecord)
}

/// The change of [`btr_cur_pessimistic_insert`]. A compressed page is split
/// only if `entry` doesn't fit after all. For `root_stays` see [`SplitPlan`].
fn insert_and_split<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: usize,
    root_stays: bool,
) -> Result<usize, Stop> {
    match io.page_zip(cursor.page)?.1 {
        None if root_stays => {
            btr_page_split_and_insert(io, cursor, index, entry, n_ext, true)
        }
        None => split_and_insert(io, cursor, index, entry, n_ext),
        Some(_) => btr_cur_insert_on_level(io, cursor, index, entry, n_ext),
    }
}

/// Splits the cursor's page and inserts `entry`. In steps, the new page has no
/// node pointer yet, and `cursor.split` says so.
fn split_and_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &DTuple,
    n_ext: usize,
) -> Result<usize, Stop> {
    if io.index_latch(index.root_page_id()) != Some(true) {
        let (rec, split) = btr_blink_split(io, cursor, index, entry, n_ext)?;
        cursor.split = Some(split);
        Ok(rec)
    } else if cursor.page.page_no == index.page {
        btr_root_raise_and_insert(io, cursor, index, entry, n_ext)
    } else {
        btr_page_split_and_insert(io, cursor, index, entry, n_ext, false)
    }
}

/// Inserts a record, without locks and undo, into a tree whose pages are
/// latched for it. This is [`btr_cur_pessimistic_insert`] for the node
/// pointers, and for the new version of a record.
pub(super) fn btr_cur_insert_on_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: usize,
) -> Result<usize, Stop> {
    cursor.flag = BtrCurFlag::Binary;
    let flags = BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG | BTR_NO_UNDO_LOG_FLAG;
    let (thr, big_rec) = (&mut None, &mut None);
    let r = btr_cur_optimistic_insert(
        io, flags, cursor, index, entry, n_ext, thr, big_rec,
    )?;
    if big_rec.is_some() {
        // The caller has done that already.
        return Err(DbErr::Corruption.into());
    }
    match r {
        InsertResult::Inserted(rec) => Ok(rec),
        InsertResult::Fail => {
            split_and_insert(io, cursor, index, entry, n_ext)
        }
    }
}

// ---------------------------------------------------------------------------
// Delete marking.

/// The `DB_TRX_ID` of a clustered index record.
fn rec_trx_id(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
) -> Option<TrxId> {
    let pos = dict_index_get_sys_col_pos(index, DATA_TRX_ID)?;
    let f = rec_get_nth_field(b, rec, offsets, pos)?;
    if f.len() != DATA_TRX_ID_LEN {
        return None;
    }
    let mut id = [0u8; 8];
    id[8 - DATA_TRX_ID_LEN..].copy_from_slice(f);
    Some(TrxId(u64::from_be_bytes(id)))
}

/// `lock_clust_rec_modify_check_and_lock` /
/// `lock_sec_rec_modify_check_and_lock` for the cursor record. For a
/// secondary index, [`raise_max_trx_id`] comes with the change.
fn rec_modify_check_and_lock<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<(), DbErr> {
    let Some(thr) = thr.as_deref_mut() else {
        return Ok(());
    };
    if flags & BTR_NO_LOCKING_FLAG != 0 {
        return Ok(());
    }
    let (heap_no, trx_id) = {
        let p = frame(io, cursor.page)?;
        let heap_no = page_rec_get_heap_no(p, cursor.rec);
        let trx_id = if index.is_clust() {
            let offsets =
                page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
            rec_trx_id(p, cursor.rec, index, &offsets)
        } else {
            None
        };
        (heap_no, trx_id)
    };
    let pref = page_ref(io, cursor.page)?;
    thr.modify_check_and_lock(flags, index, pref, heap_no, trx_id)
}

/// Raises `PAGE_MAX_TRX_ID` of a leaf of a secondary index on which `thr` has
/// a lock for its change. 1.0.6 does it together with the lock.
fn raise_max_trx_id<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    thr: &Option<&mut dyn BtrTrx<IO>>,
) -> Result<(), DbErr> {
    if let Some(thr) = thr.as_deref()
        && flags & BTR_NO_LOCKING_FLAG == 0
        && !index.is_clust()
    {
        let id = thr.trx_id();
        let was_half = io.has_half_change();
        frame_mut(io, cursor.page)?
            .redo_zip(|p, z, r| page_update_max_trx_id_zip(p, z, id, r));
        // It may be higher than necessary.
        io.whole_after(was_half);
    }
    Ok(())
}

/// The change of the page by [`btr_cur_del_mark_set_clust_rec`], after its
/// undo record. The record is given with its offsets on the page.
pub(crate) fn del_mark_clust_on(
    mp: &mut MtrPage<'_>,
    (rec, offsets): (usize, &RecOffsets),
    index: &IndexDef,
    val: bool,
    flags: usize,
    trx_id: Option<TrxId>,
    roll_ptr: RollPtr,
) -> Result<(), DbErr> {
    mp.redo_zip(|p, mut z, r| {
        btr_rec_set_deleted_flag(p, z.as_deref_mut(), rec, index.comp, val);
        let mut log_flags = flags as u8;
        if flags & BTR_KEEP_SYS_FLAG == 0
            && let Some(trx_id) = trx_id
        {
            row_upd_rec_sys_fields(
                p, z, rec, index, offsets, trx_id, roll_ptr,
            )?;
        } else {
            // No system fields were written: recovery must not write any.
            log_flags |= BTR_KEEP_SYS_FLAG as u8;
        }
        // btr_cur_del_mark_set_clust_rec_write_log.
        r.log(
            if index.comp {
                MlogType::MLogCompRecClustDeleteMark
            } else {
                MlogType::MLogRecClustDeleteMark
            },
            MlogBody::ClustDeleteMark {
                index: mlog_index_desc(index),
                flags: log_flags,
                val: val as u8,
                sys: upd_sys_vals(index, trx_id.unwrap_or(TrxId(0)), roll_ptr),
                offset: rec as u16,
            },
        );
        Ok::<_, DbErr>(())
    })
}

/// `btr_cur_del_mark_set_clust_rec`: sets (`val`) or clears the delete
/// mark of the clustered index record under the cursor, after the lock
/// check and the undo log record, and writes the transaction id and roll
/// pointer into it unless `BTR_KEEP_SYS_FLAG`.
pub fn btr_cur_del_mark_set_clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    val: bool,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<(), Stop> {
    debug_assert!(index.is_clust());
    rec_modify_check_and_lock(io, flags, cursor, index, thr)?;
    upd_undo_reserve(io, flags, cursor, index, None, 0, thr)?;
    // Nothing stops any more.
    let roll_ptr = upd_undo_write(io, flags, index, thr)?;
    let trx_id = thr.as_deref().map(|t| t.trx_id());
    let mut mp = frame_mut(io, cursor.page)?;
    let rec = cursor.rec;
    let offsets = page_rec_get_offsets(mp.bytes(), rec, index, usize::MAX)?;
    let at = (rec, &offsets);
    del_mark_clust_on(&mut mp, at, index, val, flags, trx_id, roll_ptr)?;
    Ok(())
}

/// `btr_cur_del_mark_set_sec_rec`.
pub fn btr_cur_del_mark_set_sec_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    val: bool,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<(), DbErr> {
    rec_modify_check_and_lock(io, flags, cursor, index, thr)?;
    raise_max_trx_id(io, flags, cursor, index, thr)?;
    let rec = cursor.rec;
    frame_mut(io, cursor.page)?.redo_zip(|p, z, r| {
        btr_rec_set_deleted_flag(p, z, rec, index.comp, val);
        // btr_cur_del_mark_set_sec_rec_write_log: always the old type,
        // without an index description.
        r.log(
            MlogType::MLogRecSecDeleteMark,
            MlogBody::SecDeleteMark {
                index: None,
                val: val as u8,
                offset: rec as u16,
            },
        );
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Delete.

/// `btr_cur_compress_recommendation`: whether the cursor page is empty
/// enough (or alone on its level) that merging it is recommended.
pub fn btr_cur_compress_recommendation<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    let p = frame(io, cursor.page)?;
    if page_get_data_size(p) < BTR_CUR_PAGE_COMPRESS_LIMIT
        || (btr_page_get_next(p) == FILL_NULL
            && btr_page_get_prev(p) == FILL_NULL)
    {
        return Ok(index.page != cursor.page.page_no);
    }
    Ok(false)
}

/// `btr_cur_can_delete_without_compress`. In the prefix format, not every
/// delete from a small page tries to merge it ([`btr_merge_worth_trying`]),
/// but the last one always does.
fn btr_cur_can_delete_without_compress(
    p: &[u8],
    rec_size: usize,
    index: &IndexDef,
    page_no: u32,
) -> bool {
    if page_has_prefixes(p) {
        return index.page == page_no
            || (page_get_n_recs(p) >= 2
                && !btr_merge_worth_trying(p, rec_size));
    }
    if page_get_data_size(p).wrapping_sub(rec_size)
        < BTR_CUR_PAGE_COMPRESS_LIMIT
        || (btr_page_get_next(p) == FILL_NULL
            && btr_page_get_prev(p) == FILL_NULL)
        || page_get_n_recs(p) < 2
    {
        return index.page == page_no;
    }
    true
}

/// `btr_cur_compress_if_useful`: merges the cursor page with a sibling
/// (or lifts it up) if that is recommended. The tree and the page must
/// be X-latched. Returns whether the tree changed; the cursor is then
/// invalid.
// Boxed: async recursion through the tree operations.
pub fn btr_cur_compress_if_useful<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
) -> Result<bool, Stop> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let p = frame(io, cursor.page)?;
    if page_has_prefixes(p) {
        let first = page_rec_get_next(p, page_get_infimum_rec(p))?;
        let key = page_build_node_ptr(index, p, first, 0, 0)?;
        return btr_merge_if_useful(io, index, cursor.page, &key);
    }
    Ok(btr_cur_compress_recommendation(io, cursor, index)?
        && btr_compress(io, cursor, index)?)
}

/// `lock_update_delete` for the record `rec` about to be deleted.
fn lock_update_delete<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    if let Some(sys) = io.lock_sys() {
        let p = frame(io, page)?;
        let heap_no = page_rec_get_heap_no(p, rec);
        let next = page_rec_get_next(p, rec)?;
        let next_heap_no = page_rec_get_heap_no(p, next);
        let pref = page_ref(io, page)?;
        sys.update_delete(pref, heap_no, next_heap_no);
    }
    Ok(())
}

/// `page_cur_delete_rec` on the cursor record, with the modify clock
/// increment of the block. The cursor moves to the successor.
fn cursor_delete_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    offsets: &RecOffsets,
) -> Result<(), DbErr> {
    let rec = cursor.rec;
    cursor.rec = frame_mut(io, cursor.page)?.redo_zip(|p, z, r| {
        page_cur_delete_rec_logged(p, z, rec, index, offsets, r)
    })?;
    io.modify_clock_inc(cursor.page);
    Ok(())
}

/// `btr_cur_optimistic_delete`: removes the record under the cursor from
/// its leaf page if that does not make the page too empty, or if the page
/// can't be merged anyway. 1.0.6 finds that out in the pessimistic delete. The
/// page must be X-latched. On success the cursor is on the successor.
pub fn btr_cur_optimistic_delete<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
) -> Result<bool, Stop> {
    btr_cur_delete_on_leaf(io, cursor, index, false)
}

/// [`btr_cur_optimistic_delete`]. With `in_steps`, for pages in the prefix
/// format, it also removes the record if the page becomes too empty. Then
/// `cursor.merge` is set, and the caller gives it to [`btr_merge_in_steps`]
/// after the commit. Only a record with columns that are stored externally
/// still needs the exclusive index latch.
///
/// [`btr_merge_in_steps`]: crate::btr::btr0merge::btr_merge_in_steps
pub(crate) fn btr_cur_delete_on_leaf<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    in_steps: bool,
) -> Result<bool, Stop> {
    debug_assert_eq!(io.page_latch(cursor.page), Some(PageLatch::X));
    let (offsets, mut ok, leaf) = {
        let p = frame(io, cursor.page)?;
        debug_assert!(page_is_leaf(p));
        let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
        let small = !btr_cur_can_delete_without_compress(
            p,
            offsets.size(),
            index,
            cursor.page.page_no,
        );
        let ok = !offsets.any_extern() && (in_steps || !small);
        if ok && small {
            let key = page_build_node_ptr(index, p, cursor.rec, 0, 0)?;
            cursor.merge = Some(key);
        }
        (offsets, ok, page_is_leaf(p))
    };
    if !ok && !offsets.any_extern() {
        // Then the exclusive index latch isn't needed.
        ok = btr_merge_is_futile(io, cursor.page, offsets.size())?;
    }
    if ok {
        // The insert buffer only buffers inserts to secondary leaves.
        let free_bits = !index.is_clust() && !index.is_ibuf() && leaf && {
            let (p, z) = io.page_zip(cursor.page)?;
            z.is_some() || ibuf_delete_changes_free_bits(p, offsets.size())
        };
        if free_bits {
            // Before the first change, because it can stop and fail.
            ibuf_try_latch_bitmap_page(io, cursor.page)?;
        }
        lock_update_delete(io, cursor.page, cursor.rec)?;
        cursor_delete_rec(io, cursor, index, &offsets)?;
        if free_bits {
            ibuf_set_free_bits_held(io, cursor.page)?;
        }
    }
    Ok(ok)
}

/// `btr_cur_pessimistic_delete`: removes the record under the cursor,
/// discarding the page if it was the last record (unless it is the
/// root), fixing the node pointers above if the first node pointer of a
/// non-leaf page is removed, and then merging the page if it became too
/// empty. The tree and the page (and on the leaf level its siblings)
/// must be X-latched. Returns whether the tree was compressed (the
/// cursor is then invalid; otherwise it is on the successor).
///
/// The values that the record stores externally are freed already
/// ([`btr_rec_free_next_page`]). If this stops, nothing has changed.
pub fn btr_cur_pessimistic_delete<IO: BtrIo + ?Sized>(
    io: &mut IO,
    has_reserved_extents: bool,
    cursor: &mut BtrCur,
    index: &IndexDef,
) -> Result<bool, Stop> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    debug_assert_eq!(io.page_latch(cursor.page), Some(PageLatch::X));
    let plan = latch_for_a_change(io, cursor, index, Change::Merge)?;
    let reserve = (!has_reserved_extents).then(|| Reserve {
        n_extents: cursor.tree_height / 32 + 1,
        alloc_type: AllocType::Cleaning,
        is_needed: true,
    });
    let ahead = |io: &mut Ahead<'_>, _| {
        let cursor = &mut cursor.clone();
        btr_cur_delete_on_level(io, cursor, index).map(|_| ())
    };
    let reserve = reserve.as_ref();
    let (_, n_reserved) =
        latch_space_for(io, index, &plan, reserve, &mut None, ahead)?;
    let r = after_the_plan(btr_cur_delete_on_level(io, cursor, index));
    io.stop_after(&r);
    if n_reserved > 0 {
        io.release_free_extents(index.space, n_reserved);
    }
    Ok(r?)
}

/// [`btr_cur_pessimistic_delete`] on any level of a tree whose pages are
/// latched for it.
pub(super) fn btr_cur_delete_on_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
) -> Result<bool, Stop> {
    let page = cursor.page;
    let (offsets, n_recs, level, prev, first) = {
        let p = frame(io, page)?;
        let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
        (
            offsets,
            page_get_n_recs(p),
            page_get_level(p),
            btr_page_get_prev(p),
            page_rec_get_next(p, page_get_infimum_rec(p))?,
        )
    };
    let p = frame(io, page)?;
    if page_has_prefixes(p) {
        // The last record goes too, and leaves an empty page if that can't
        // be merged.
        debug_assert_eq!(level, 0);
        let key = page_build_node_ptr(index, p, cursor.rec, 0, 0)?;
        lock_update_delete(io, page, cursor.rec)?;
        cursor_delete_rec(io, cursor, index, &offsets)?;
        return btr_merge_if_useful(io, index, page, &key);
    }
    if n_recs < 2 && index.page != page.page_no {
        // The last record: drop the whole page.
        btr_discard_page(io, cursor, index)?;
        return Ok(true);
    }
    lock_update_delete(io, page, cursor.rec)?;
    if level > 0 && cursor.rec == first {
        let next_rec = page_rec_get_next(frame(io, page)?, cursor.rec)?;
        if prev == FILL_NULL {
            // The new leftmost node pointer of the level becomes the
            // minimum record.
            frame_mut(io, page)?
                .redo(|p, r| btr_set_min_rec_mark(p, next_rec, r));
        } else {
            // The father's node pointer must equal the page's new first
            // node pointer.
            btr_node_ptr_delete(io, index, page)?;
            let mut node_ptr = {
                let p = frame(io, page)?;
                page_build_node_ptr(index, p, next_rec, page.page_no, level)?
            };
            btr_insert_on_non_leaf_level(io, index, level + 1, &mut node_ptr)?;
        }
    }
    cursor_delete_rec(io, cursor, index, &offsets)?;
    let merged = btr_cur_compress_if_useful(io, cursor, index)?;
    let buffers = level == 0 && !index.is_clust() && !index.is_ibuf();
    if !merged && buffers && io.page_zip(page)?.1.is_some() {
        // A deletion takes room in the modification log. 1.0.6 leaves the
        // free bits as they are, and they can then promise too much.
        ibuf_update_free_bits_zip(io, page)?;
    }
    Ok(merged)
}

// ---------------------------------------------------------------------------
// Update.

/// The outcome of an optimistic update that did not fail with an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateResult {
    /// The record was updated.
    Success,
    /// `DB_OVERFLOW`: the new record does not fit on the page.
    Overflow,
    /// `DB_UNDERFLOW`: the page would become too empty.
    Underflow,
    /// `DB_ZIP_OVERFLOW`: the compressed page has no room for the
    /// modification, even after recompressing it.
    ZipOverflow,
}

/// `btr_cur_update_alloc_zip`: whether the compressed `page` has room
/// for a modification of `length` bytes (`create`: a delete-and-insert,
/// else an update in place), recompressing it (logged as
/// `MLOG_ZIP_PAGE_COMPRESS`) if its modification log is not empty.
/// Always true on an uncompressed page.
///
/// The caller has latched the bitmap page of a leaf of a secondary index. Its
/// free bits are reset here, because the recompression may have taken the space
/// that they promise.
fn btr_cur_update_alloc_zip<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    index: &IndexDef,
    length: usize,
    create: bool,
) -> Result<bool, DbErr> {
    debug_assert!(!index.is_ibuf());
    let clust = index.is_clust();
    let (leaf, avail, nonempty) = {
        let (p, z) = io.page_zip(page)?;
        let Some(z) = z else { return Ok(true) };
        (
            page_is_leaf(p),
            page_zip_available(z, clust, length, create),
            z.m_nonempty,
        )
    };
    if avail {
        return Ok(true);
    }
    if !nonempty {
        // Freshly compressed: recompressing will not help.
        return Ok(false);
    }
    let compressed = frame_mut(io, page)?.redo_zip(|p, z, r| {
        let z = z.ok_or(DbErr::Corruption)?;
        Ok::<_, DbErr>(page_zip_compress(z, p, index, Some(r)))
    })?;
    if !compressed {
        // Unable to compress the page.
        return Ok(false);
    }
    let avail = {
        let z = io.page_zip(page)?.1.ok_or(DbErr::Corruption)?;
        page_zip_available(z, clust, length, create)
    };
    if !avail {
        if !clust && leaf {
            ibuf_bitmap_set_bits_held(io, page, IBUF_BITMAP_FREE, 0)?;
        }
        return Ok(false);
    }
    Ok(true)
}

/// Finds the place for the undo record of an update of the cursor's record, or
/// of its delete mark. It may stop. The caller has checked the locks
/// (`btr_cur_upd_lock_and_undo`).
fn upd_undo_reserve<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    update: Option<&Upd>,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<(), Stop> {
    let Some(thr) = thr.as_deref_mut() else { return Ok(()) };
    if !has_undo(flags, index) {
        return Ok(());
    }
    let (page, rec) = (cursor.page, cursor.rec);
    let p = frame(io, page)?;
    let offsets = &page_rec_get_offsets(p, rec, index, usize::MAX)?;
    let what = UndoFor::Modify { page, rec, offsets, update, cmpl_info };
    thr.undo_reserve(io, index, what)
}

/// Writes the undo record for which [`upd_undo_reserve`] has found the place.
/// Returns the roll pointer, or 0 without one.
fn upd_undo_write<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    index: &IndexDef,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<RollPtr, DbErr> {
    match thr.as_deref_mut() {
        Some(thr) if has_undo(flags, index) => thr.undo_write(io),
        _ => Ok(0),
    }
}

/// The change of the page by [`btr_cur_update_in_place`], after its undo
/// record. The record is given with its offsets on the page.
pub(crate) fn update_in_place_on(
    mp: &mut MtrPage<'_>,
    (rec, offsets): (usize, &RecOffsets),
    index: &IndexDef,
    update: &Upd,
    flags: usize,
    trx_id: Option<TrxId>,
    roll_ptr: RollPtr,
) -> Result<(), DbErr> {
    let was_delete_marked = mp.redo_zip(|p, z, r| {
        let mut log_flags = flags as u8;
        let sys = if flags & BTR_KEEP_SYS_FLAG == 0
            && index.is_clust()
            && let Some(trx_id) = trx_id
        {
            // The frame only: row_upd_rec_in_place writes the whole
            // record to the compressed page.
            row_upd_rec_sys_fields(
                p, None, rec, index, offsets, trx_id, roll_ptr,
            )?;
            upd_sys_vals(index, trx_id, roll_ptr)
        } else {
            // Nothing written: recovery must not write the system
            // fields either (1.0.6 logs dummy values for secondary
            // indexes).
            log_flags |= BTR_KEEP_SYS_FLAG as u8;
            if index.is_clust() {
                upd_sys_vals(index, trx_id.unwrap_or(TrxId(0)), roll_ptr)
            } else {
                upd_sys_vals_dummy()
            }
        };
        let was_delete_marked = rec_get_deleted_flag(p, rec, index.comp);
        row_upd_rec_in_place(p, z, rec, index, offsets, update)?;
        // btr_cur_update_in_place_log.
        r.log(
            if index.comp {
                MlogType::MLogCompRecUpdateInPlace
            } else {
                MlogType::MLogRecUpdateInPlace
            },
            MlogBody::UpdateInPlace {
                index: mlog_index_desc(index),
                flags: log_flags,
                sys,
                offset: rec as u16,
                update: upd_log_vector(update),
            },
        );
        Ok::<_, DbErr>(was_delete_marked)
    })?;
    if was_delete_marked && !rec_get_deleted_flag(mp.bytes(), rec, index.comp)
    {
        // The record owns its externally stored fields again.
        btr_cur_unmark_extern_fields(mp, index, rec, offsets)?;
    }
    Ok(())
}

/// `btr_cur_update_in_place`: updates the record under the cursor in
/// place; no field may change its size. On a compressed page that has no
/// room for the change, nothing is done: `ZipOverflow`.
pub fn btr_cur_update_in_place<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<UpdateResult, Stop> {
    let place = UndoPlace::Find;
    update_in_place(io, flags, cursor, index, update, cmpl_info, thr, place)
}

/// Whether an update still has to find the place for its undo record.
#[derive(Clone, Copy, PartialEq)]
enum UndoPlace {
    Find,
    /// Its caller has done that in the same mini-transaction. The update can't
    /// wait any more, and a second search could find another place: a commit can
    /// put its undo segment first among the cached ones.
    Found,
}

#[allow(clippy::too_many_arguments)]
fn update_in_place<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
    place: UndoPlace,
) -> Result<UpdateResult, Stop> {
    debug_assert!(!index.is_ibuf());
    let p = frame(io, cursor.page)?;
    let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
    rec_modify_check_and_lock(io, flags, cursor, index, thr)?;
    if place == UndoPlace::Find {
        let upd = Some(update);
        upd_undo_reserve(io, flags, cursor, index, upd, cmpl_info, thr)?;
    }
    let (p, z) = io.page_zip(cursor.page)?;
    let free_bits = z.is_some() && !index.is_clust() && page_is_leaf(p);
    if free_bits {
        ibuf_try_latch_bitmap_page(io, cursor.page)?;
    }
    // Nothing stops any more. Check that enough space is available on the
    // compressed page.
    if !btr_cur_update_alloc_zip(
        io,
        cursor.page,
        index,
        offsets.size(),
        false,
    )? {
        return Ok(UpdateResult::ZipOverflow);
    }
    raise_max_trx_id(io, flags, cursor, index, thr)?;
    let roll_ptr = upd_undo_write(io, flags, index, thr)?;
    let trx_id = thr.as_deref().map(|t| t.trx_id());
    let mut mp = frame_mut(io, cursor.page)?;
    let at = (cursor.rec, &offsets);
    update_in_place_on(&mut mp, at, index, update, flags, trx_id, roll_ptr)?;
    if free_bits {
        ibuf_set_free_bits_held(io, cursor.page)?;
    }
    debug_zip_validate(io, cursor.page);
    Ok(UpdateResult::Success)
}

/// The lock system's `lock_rec_store_on_page_infimum`.
fn lock_store_on_infimum<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    if let Some(sys) = io.lock_sys() {
        let heap_no = page_rec_get_heap_no(frame(io, page)?, rec);
        sys.rec_store_on_page_infimum(page_ref(io, page)?, heap_no);
    }
    Ok(())
}

/// The lock system's `lock_rec_restore_from_page_infimum`.
fn lock_restore_from_infimum<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
    donor: PageId,
) -> Result<(), DbErr> {
    if let Some(sys) = io.lock_sys() {
        let heap_no = page_rec_get_heap_no(frame(io, page)?, rec);
        let (pref, dref) = (page_ref(io, page)?, page_ref(io, donor)?);
        sys.rec_restore_from_page_infimum(pref, heap_no, dref);
    }
    Ok(())
}

/// `btr_cur_optimistic_update`: updates the record under the cursor on
/// its page: in place if no field changes size, else by deleting it and
/// inserting the new version if that fits without making the page too
/// empty. In the prefix format, a small page is only too empty when a merge
/// is worth trying ([`btr_merge_worth_trying`]). The ordering fields must
/// not change. The page must be X-latched; the cursor stays on the (new)
/// record.
///
/// If it stops, nothing has changed. If it returns anything but `Success`, at
/// most a compressed page is recompressed.
pub fn btr_cur_optimistic_update<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
) -> Result<UpdateResult, Stop> {
    let place = UndoPlace::Find;
    optimistic_update(io, flags, cursor, index, update, cmpl_info, thr, place)
}

#[allow(clippy::too_many_arguments)]
fn optimistic_update<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
    place: UndoPlace,
) -> Result<UpdateResult, Stop> {
    debug_assert_eq!(io.page_latch(cursor.page), Some(PageLatch::X));
    debug_assert!(!index.is_ibuf());
    let page = cursor.page;
    let (offsets, mut new_entry) = {
        let p = frame(io, page)?;
        let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
        if !row_upd_changes_field_size_or_external(index, &offsets, update) {
            return update_in_place(
                io, flags, cursor, index, update, cmpl_info, thr, place,
            );
        }
        if offsets.any_extern() || update.fields.iter().any(|f| f.new_val.ext)
        {
            // Externally stored fields are handled by the pessimistic
            // update.
            return Ok(UpdateResult::Overflow);
        }
        let (mut entry, n_ext) =
            row_rec_to_index_entry(p, cursor.rec, index, &offsets)?;
        debug_assert_eq!(n_ext, 0);
        row_upd_index_replace_new_col_vals_index_pos(
            &mut entry, index, update,
        );
        (offsets, entry)
    };
    let old_rec_size = offsets.size();
    let new_rec_size = rec_get_converted_size(index, &new_entry, 0)?;
    debug_zip_validate(io, page);
    let (leaf, zip) = {
        let (p, z) = io.page_zip(page)?;
        (page_is_leaf(p), z.is_some())
    };
    let upd = Some(update);
    if zip {
        // All that can stop comes before the recompression.
        rec_modify_check_and_lock(io, flags, cursor, index, thr)?;
        if place == UndoPlace::Find {
            upd_undo_reserve(io, flags, cursor, index, upd, cmpl_info, thr)?;
        }
        if !index.is_clust() && leaf {
            ibuf_try_latch_bitmap_page(io, page)?;
        }
        // The deletion of the old record takes up to 2 bytes of the
        // modification log. (1.0.6 forgets this.)
        let length = new_rec_size + 2;
        if !btr_cur_update_alloc_zip(io, page, index, length, true)? {
            return Ok(UpdateResult::ZipOverflow);
        }
    }
    let (max_ins, growth) = {
        let p = frame(io, page)?;
        if new_rec_size >= page_get_free_space_of_empty(p) / 2
            || rec_needs_ext(index, new_rec_size, 0)
        {
            return Ok(UpdateResult::Overflow);
        }
        let new_rec_size = new_rec_size
            .checked_sub(page_left_out(p).len())
            .ok_or(DbErr::Corruption)?;
        let too_empty = if page_has_prefixes(p) {
            let loss = old_rec_size.saturating_sub(new_rec_size);
            index.page != page.page_no && btr_merge_worth_trying(p, loss)
        } else {
            page_get_data_size(p) - old_rec_size + new_rec_size
                < BTR_CUR_PAGE_COMPRESS_LIMIT
        };
        if too_empty {
            return Ok(UpdateResult::Underflow);
        }
        let max_ins = page_get_max_insert_size_after_reorganize(p, 1);
        let max_size = old_rec_size + max_ins;
        if !((max_size >= BTR_CUR_PAGE_REORGANIZE_LIMIT
            && max_size >= new_rec_size)
            || page_get_n_recs(p) <= 1)
        {
            return Ok(UpdateResult::Overflow);
        }
        // A reorganized page can compress worse, and then the new record may
        // not fit any more. So it must fit without that. (1.0.6 forgets this.)
        if zip && page_get_max_insert_size(p, 1) < new_rec_size {
            return Ok(UpdateResult::Overflow);
        }
        (max_ins, new_rec_size.saturating_sub(old_rec_size))
    };
    let mut free_bits = !index.is_clust() && leaf;
    if !zip {
        rec_modify_check_and_lock(io, flags, cursor, index, thr)?;
        upd_undo_reserve(io, flags, cursor, index, upd, cmpl_info, thr)?;
        // The record can be longer than before. (1.0.6 forgets this.)
        free_bits = free_bits
            && ibuf_free_bits_fall(frame(io, page)?, max_ins, growth);
        if free_bits {
            ibuf_try_latch_bitmap_page(io, page)?;
        }
    }
    // Nothing stops any more.
    raise_max_trx_id(io, flags, cursor, index, thr)?;
    let roll_ptr = upd_undo_write(io, flags, index, thr)?;
    // Park the record's explicit locks on the infimum while the record
    // is deleted and inserted again.
    lock_store_on_infimum(io, page, cursor.rec)?;
    cursor_delete_rec(io, cursor, index, &offsets)?;
    cursor.rec = page_cur_move_to_prev(frame(io, page)?, cursor.rec)?;
    if flags & BTR_KEEP_SYS_FLAG == 0
        && index.is_clust()
        && let Some(t) = thr.as_deref()
    {
        row_upd_index_entry_sys_field(
            &mut new_entry,
            index,
            DATA_ROLL_PTR,
            roll_ptr,
        );
        row_upd_index_entry_sys_field(
            &mut new_entry,
            index,
            DATA_TRX_ID,
            t.trx_id().0,
        );
    }
    let rec = btr_cur_insert_if_possible(io, cursor, index, &new_entry, 0)?
        .ok_or(DbErr::Corruption)?;
    if free_bits {
        ibuf_set_free_bits_held(io, page)?;
    }
    lock_restore_from_infimum(io, page, rec, page)?;
    cursor.rec = rec;
    Ok(UpdateResult::Success)
}

/// `btr_cur_pess_upd_restore_supremum`: if a split made a new supremum
/// the predecessor of the updated record, the supremum must have exactly
/// the gap locks of the record.
fn btr_cur_pess_upd_restore_supremum<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    let (first, prev_no, heap_no) = {
        let p = frame(io, page)?;
        (
            page_rec_get_next(p, page_get_infimum_rec(p))?,
            btr_page_get_prev(p),
            page_rec_get_heap_no(p, rec),
        )
    };
    if first != rec {
        return Ok(());
    }
    if prev_no == FILL_NULL {
        return Err(DbErr::Corruption);
    }
    // This split has set the link, so it is exact. The split may have
    // released the index latch, which `btr_page_before` needs.
    let prev = PageId { space_id: page.space_id, page_no: prev_no };
    debug_assert_eq!(io.page_latch(prev), Some(PageLatch::X));
    if let Some(sys) = io.lock_sys() {
        let (pref, dref) = (page_ref(io, prev)?, page_ref(io, page)?);
        sys.rec_reset_and_inherit_gap_locks(
            pref,
            crate::page::page0page::PAGE_HEAP_NO_SUPREMUM,
            dref,
            heap_no,
        );
    }
    Ok(())
}

/// What a change of a leaf puts on it, for [`pages_of_a_change`].
#[derive(Clone, Copy)]
pub(super) enum Change<'a> {
    /// A new record.
    Insert(&'a DTuple, usize),
    /// A new version of the cursor's record. The page may be split or merged.
    Update(&'a Upd),
    /// Nothing, but the page may be merged, and then the first keys of the
    /// pages above can change.
    Merge,
}

/// What the splits of a change need, from [`pages_of_a_change`].
#[derive(Debug, Default)]
pub(super) struct SplitPlan {
    /// The pages of the tree that the splits read and change: on each level
    /// that is split the page, its neighbours and the pages on the way to the
    /// left one, and then the father that has room. They are at most
    /// `3 * H - 2` in a tree of `H` levels.
    pub(super) old: BTreeSet<PageId>,
    /// The most new pages from the segment of the leaves and from that of the
    /// levels above. For compressed pages this is an estimate.
    pub(super) new_pages: [usize; 2],
    /// The old pages that may be split. The hint for a new page is the number
    /// before or after that of the page that is split. That can also be a new
    /// page: the one for a raised root, or a half that is split again.
    pub(super) split: Vec<PageId>,
    /// The first new page is for the records of the root. Its hint is 0.
    pub(super) raises_root: bool,
    /// The old leaf whose free bits change, and with them its bitmap page. The
    /// new leaves have free bits, too.
    pub(super) free_bits: Option<PageId>,
    /// If the plan names every page that the change needs: the orders in which
    /// it can take the new ones. Then only the allocations are rehearsed. `None`
    /// for all other changes: they run on copies first.
    pub(super) orders: Option<Vec<Vec<NewPage>>>,
    /// The root stays as it is, and nothing needs it after the node pointers
    /// are right. Then it is released together with the index.
    pub(super) root_stays: bool,
}

impl SplitPlan {
    /// The check for a change that hasn't run on copies, in debug builds: runs
    /// it on copies directly before. For [`btr_check_expected`] after it.
    fn expected<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
        index: &IndexDef,
        change: impl FnOnce(&mut Ahead<'_>) -> Result<(), Stop>,
    ) -> PageCopies {
        let is_split_in_steps =
            io.index_latch(index.root_page_id()) != Some(true);
        if !cfg!(debug_assertions)
            || self.orders.is_none()
            || is_split_in_steps
        {
            return Vec::new();
        }
        let root = index.root_page_id();
        let pages = self.old.iter().copied().chain([root]);
        let mut expected = btr_expect(io, pages, change);
        if self.root_stays {
            // It can't be compared after the change.
            let at = expected.iter().position(|(page, _)| *page == root);
            let (_, copy) = expected.swap_remove(at.expect("the root"));
            let p = io.held(root).expect("a page of the plan");
            assert!(p == &*copy, "{ROOT_CHANGES}");
        }
        expected
    }
}

/// What [`SplitPlan::expected`] says if a split releases a root that it changes.
pub(super) const ROOT_CHANGES: &str = "the split changes the root";

/// At least the size of the node pointer to a page that begins with a record
/// of `level`. Building it for each record of a page would take long.
fn max_node_ptr_size(
    index: &IndexDef,
    offsets: &RecOffsets,
    n_uniq: usize,
    level: usize,
) -> usize {
    if level > 0 {
        return offsets.size() + offsets.left_out();
    }
    let n = match index.type_ & crate::rem::rem0types::DICT_UNIVERSAL {
        0 => n_uniq.min(offsets.n_fields()),
        _ => offsets.n_fields(),
    };
    // At most 2 bytes for the length of each field.
    let header = 16 + index.n_nullable.div_ceil(8) + 2 * n;
    header + offsets.whole_end(n) + REC_NODE_PTR_SIZE
}

/// The most pages that a change can take from the tablespace. A full page is
/// split once, or twice if the new record doesn't fit on its half, and this
/// goes on in the father if that has no room for the node pointers. The tree
/// must be X-latched.
///
/// `plan` gets the details, but not what a merge needs.
fn pages_of_a_change<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
    change: Change<'_>,
    plan: &mut SplitPlan,
) -> Result<u32, Stop> {
    let n_uniq = index.n_unique_in_tree();
    let insert = matches!(change, Change::Insert(..));
    let len = |f: &DField| if f.len == UNIV_SQL_NULL { 0 } else { f.len };
    let mut page = cursor.page;
    // The records that a page gets, their size, and the longest new key.
    let mut n_new = usize::from(!matches!(change, Change::Merge));
    let (mut size, new_key) = match change {
        Change::Insert(entry, n_ext) => {
            // In the insert buffer, all fields are the key.
            let key = entry.fields.iter().take(n_uniq);
            let key = key.map(|f| len(f) + 2).sum();
            (rec_get_converted_size(index, entry, n_ext)?, key)
        }
        Change::Update(update) => {
            let p = frame(io, page)?;
            let old = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
            let new = update.fields.iter().map(|f| len(&f.new_val));
            let new: usize = new.sum();
            (old.size() + new, 0)
        }
        Change::Merge => (0, 0),
    };
    if let Change::Insert(entry, n_ext) = change
        && plan_simple_split(io, cursor, index, entry, n_ext, plan)?
    {
        return Ok(1);
    }
    let mut rec = cursor.rec;
    loop {
        let (key, level) = {
            let (p, z) = io.page_zip(page)?;
            let empty = page_get_free_space_of_empty(p);
            // Longer records are stored externally.
            size = size.min(empty / 2);
            let level = page_get_level(p);
            let mut longest = 0;
            let mut longest_ptr = new_key + REC_NODE_PTR_SIZE + 16;
            let mut key = None;
            let mut ends = Vec::new();
            let mut r = page_rec_get_next(p, page_get_infimum_rec(p))?;
            while page_rec_is_user_rec(r) {
                let mut offsets =
                    page_rec_get_offsets_in(p, r, index, usize::MAX, ends)?;
                longest = longest.max(offsets.size());
                let ptr_size =
                    max_node_ptr_size(index, &offsets, n_uniq, level);
                debug_assert!(
                    page_build_node_ptr(index, p, r, 0, level)
                        .and_then(|t| rec_get_converted_size(index, &t, 0))?
                        <= ptr_size
                );
                longest_ptr = longest_ptr.max(ptr_size);
                if key.is_none() {
                    key = Some(page_build_node_ptr(index, p, r, 0, level)?);
                }
                ends = offsets.take_ends();
                r = page_rec_get_next(p, r)?;
            }
            let is_root = page.page_no == index.page;
            if n_new > 0 {
                let half = page_get_data_size(p) / 2 + longest;
                // A root that was raised is split in the middle.
                let once =
                    is_root && z.is_none() && half + n_new * size <= empty;
                let fits = page_has_prefixes(p)
                    || (insert
                        && !is_root
                        && n_new == 1
                        && z.is_none()
                        && fits_on_its_half(p, index, rec, size)?);
                n_new = match fits {
                    _ if once => 1,
                    true => n_new,
                    false => 2 * n_new,
                };
                plan.new_pages[usize::from(level > 0)] +=
                    n_new + usize::from(is_root);
                plan.raises_root = is_root;
                if !is_root {
                    plan.split.push(page);
                }
                if level == 0 && !index.is_clust() {
                    plan.free_bits = Some(page);
                }
            }
            size = longest_ptr;
            plan.old.insert(page);
            match key {
                Some(key) if !is_root => (key, level),
                _ => break,
            }
        };
        if n_new > 0 || !insert {
            neighbours_of_a_split(io, index, page, &mut plan.old)?;
        }
        let mut father = BtrCur::for_index(index);
        btr_cur_search_level(
            io,
            index,
            level + 1,
            &key,
            PAGE_CUR_LE,
            BTR_CONT_MODIFY_TREE,
            &mut father,
        )?;
        let p = frame(io, father.page)?;
        if !insert && page_has_prefixes(p) {
            // A merge can take the page before, which need not have a node
            // pointer yet. Then the one found leads to the page before.
            let at = btr_page_get_child_page_no(p, father.rec, index)?;
            let before = btr_child_before(p, father.rec, index)?;
            let id = |page_no| PageId { page_no, ..page };
            plan.old.extend(before.into_iter().chain([at]).map(id));
        }
        page = father.page;
        let n = n_new.max(1);
        let (p, z) = io.page_zip(page)?;
        let has_room = has_room_for_node_ptrs(p, n, size)
            && z.is_none_or(|z| page_zip_available(z, false, n * size, true));
        if has_room && insert {
            plan.old.insert(page);
            break;
        }
        n_new = if has_room { 0 } else { n };
        rec = father.rec;
    }
    Ok(plan.new_pages.iter().sum::<usize>() as u32)
}

/// Whether an insert puts `n` node pointers of `size` bytes on the page `p`
/// without a split. It doesn't reorganize a page for little room.
fn has_room_for_node_ptrs(p: &[u8], n: usize, size: usize) -> bool {
    let mut room = page_get_max_insert_size_after_reorganize(p, n);
    if room < (n - 1) * size + BTR_CUR_PAGE_REORGANIZE_LIMIT {
        room = page_get_max_insert_size(p, n);
    }
    #[cfg(test)]
    if is_planted(Plant::FatherHasRoom) {
        return true;
    }
    room >= n * size
}

/// The plan if the split of the cursor's leaf takes one new page, and its
/// father has room for the node pointer: then [`SplitPlan::orders`] is known.
/// This asks the functions that the split itself asks, and the leaf stays
/// latched until then. Returns whether it is such a split. If not, `plan` has at
/// most pages that belong to every plan for this leaf.
fn plan_simple_split<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
    entry: &DTuple,
    n_ext: usize,
    plan: &mut SplitPlan,
) -> Result<bool, Stop> {
    let (page, rec) = (cursor.page, cursor.rec);
    let (p, z) = io.page_zip(page)?;
    let size = rec_get_converted_size(index, entry, n_ext)?;
    if page.page_no == index.page
        || z.is_some()
        || page_has_prefixes(p)
        || index.is_ibuf()
        || rec_needs_ext(index, size, 0)
        || page_get_n_recs(p) == 0
    {
        return Ok(false);
    }
    let (direction, split) = btr_page_get_split_rec(p, rec, index, entry)?;
    if !btr_page_insert_fits(p, rec, split, index, entry, n_ext)? {
        return Ok(false);
    }
    let node_ptr =
        btr_node_ptr_of_upper_half(p, split, index, entry, n_ext, 0)?;
    let size = rec_get_converted_size(index, &node_ptr, 0)?;
    let first = page_rec_get_next(p, page_get_infimum_rec(p))?;
    let key = page_build_node_ptr(index, p, first, 0, 0)?;
    plan.old.insert(page);
    neighbours_of_a_split(io, index, page, &mut plan.old)?;
    let mut father = BtrCur::for_index(index);
    btr_cur_search_level(
        io,
        index,
        1,
        &key,
        PAGE_CUR_LE,
        BTR_CONT_MODIFY_TREE,
        &mut father,
    )?;
    if !has_room_for_node_ptrs(frame(io, father.page)?, 1, size) {
        return Ok(false);
    }
    plan.old.insert(father.page);
    plan.new_pages[0] = 1;
    plan.split.push(page);
    plan.free_bits = (!index.is_clust()).then_some(page);
    plan.root_stays = father.page.page_no != index.page;
    #[cfg(all(test, innodb_shuttle))]
    {
        plan.root_stays |= bug_is_planted(btr0shuttle_tests::FATHER_RELEASED);
    }
    let beside = Beside::Old(page.page_no);
    plan.orders =
        Some(vec![vec![NewPage { is_leaf: true, beside, direction }]]);
    Ok(true)
}

/// Adds to `old` the pages beside `page` that a split of it changes, and the
/// pages that it reads to find the left one.
fn neighbours_of_a_split<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    old: &mut BTreeSet<PageId>,
) -> Result<(), Stop> {
    let p = frame(io, page)?;
    let next = btr_page_get_next(p);
    if next != FILL_NULL {
        old.insert(PageId { page_no: next, ..page });
    }
    // In the prefix format, nothing changes before the page.
    if !page_has_prefixes(p) {
        let mut way = Vec::new();
        let before = btr_page_before_on_way(io, index, page, &mut way)?;
        old.extend(way);
        old.extend(before);
    }
    Ok(())
}

/// The plan of a split. In the synchronous core, a split will latch its pages
/// before its first change.
#[cfg(test)]
pub(super) fn plan_of_a_split<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
    change: Change<'_>,
) -> Result<SplitPlan, Stop> {
    let mut plan = SplitPlan::default();
    let n = pages_of_a_change(io, cursor, index, change, &mut plan)?;
    debug_assert_eq!(n as usize, plan.new_pages.iter().sum::<usize>());
    Ok(plan)
}

/// Latches the pages of the tree that a change of the cursor's leaf needs,
/// before its first change. A split in steps changes only
/// the leaf, whose split takes its page before anything else.
fn latch_for_a_change<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
    change: Change<'_>,
) -> Result<SplitPlan, Stop> {
    let mut plan = SplitPlan::default();
    if io.index_latch(index.root_page_id()) == Some(true) {
        pages_of_a_change(io, cursor, index, change, &mut plan)?;
    } else {
        plan.old.insert(cursor.page);
        plan.new_pages[0] = 2;
        let p = frame(io, cursor.page)?;
        plan.orders = Some(btr_blink_orders(index, cursor.page, p));
    }
    // Always in the same order, so that Shuttle can replay a schedule.
    for &page in &plan.old {
        io.try_latch(page, PageLatch::X)?;
    }
    Ok(plan)
}

/// The result of a function that changes the tree after everything it needs
/// was latched. If it has to wait nevertheless, the plan was wrong, and half a
/// change is left.
fn after_the_plan<T>(r: Result<T, Stop>) -> Result<T, DbErr> {
    r.map_err(|stop| match stop {
        Stop::Failed(e) => e,
        stop => {
            tracing::error!("a change of an index needs {stop:?}");
            debug_assert!(false, "not in the plan: {stop:?}");
            DbErr::Error
        }
    })
}

/// The free extents that a change of the tree reserves
/// (`fsp_reserve_free_extents`), so that it finds its pages.
/// 1.0.6 always takes two pages in a tablespace of fewer than 32, and a split
/// can fail there after its first page.
struct Reserve {
    n_extents: usize,
    alloc_type: AllocType,
    /// Without them, there is no change.
    is_needed: bool,
}

impl Reserve {
    fn run<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        space: SpaceId,
        plan: &SplitPlan,
    ) -> Result<(bool, u32), Stop> {
        let n_pages = plan.new_pages.iter().sum::<usize>().max(2) as u32;
        let n_extents = self.n_extents as u32;
        let (ok, n) = fsp_reserve_free_extents_or_pages(
            io,
            space,
            n_extents,
            n_pages,
            self.alloc_type,
        )?;
        if self.is_needed && !ok {
            return Err(DbErr::OutOfFileSpace.into());
        }
        Ok((ok, n))
    }
}

/// Latches the rest that the change of `plan` needs, with the undo record: the
/// pages for the allocations, the new pages and those of the insert buffer
/// bitmap. Then it reserves the extents, which can make the file longer. So
/// that is the first change, and after it nothing stops any more.
///
/// `change` is the change itself, for a run on copies.
/// Returns whether there are enough extents, and how many are reserved.
fn latch_space_for<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    plan: &SplitPlan,
    reserve: Option<&Reserve>,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
    change: impl FnOnce(&mut Ahead<'_>, bool) -> Result<(), Stop>,
) -> Result<(bool, u32), Stop> {
    let space = index.space;
    let mut before = |ahead: &mut Ahead<'_>| {
        let ok = match reserve {
            Some(reserve) => reserve.run(ahead, space, plan)?.0,
            None => true,
        };
        if let Some(thr) = thr.as_deref_mut() {
            thr.undo_ahead(ahead, space)?;
        }
        Ok(ok)
    };
    let new = match &plan.orders {
        Some(orders) => btr_latch_space(io, index, None, orders, &mut |io| {
            before(io).map(|_| ())
        })?,
        None => {
            let root = index.root_page_id();
            io.try_latch(root, PageLatch::X)?;
            let pages = plan.old.iter().copied().chain([root]);
            btr_run_ahead(io, index, pages, before, change)?
        }
    };
    if !index.is_clust() && !index.is_ibuf() {
        // A page above gets the records of a leaf if the tree becomes lower.
        // The bitmap page of a new group is one of the new pages, and latched.
        let zip_size = io.space_zip_size(space)?;
        let is_old = |page: &PageId| {
            !new.contains(&ibuf_bitmap_page_id(zip_size, *page))
        };
        let pages = plan.old.iter().chain(&new).copied();
        btr_latch_bitmaps(io, index, pages.filter(is_old))?;
    }
    reserve.map_or(Ok((true, 0)), |reserve| reserve.run(io, space, plan))
}

/// `btr_cur_pessimistic_update`: updates the record under the cursor,
/// splitting the page if the new version does not fit. The ordering
/// fields must not change. The tree and the page (and on the leaf level
/// its siblings) must be X-latched. The cursor ends on the new record.
/// Values that the new version doesn't have any more are freed already if this
/// is a rollback ([`btr_rec_free_next_page`]). If it stops, nothing has changed.
/// Fields that must be stored externally are returned in `big_rec`; the
/// caller stores them with `btr_store_next_page`.
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_pessimistic_update<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
    big_rec: &mut Option<BigRec>,
) -> Result<(), Stop> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    *big_rec = None;
    debug_assert!(!index.is_ibuf());
    let zip = io.page_zip(cursor.page)?.1.is_some();
    // On a compressed page, the attempt can change the page and fail. So there
    // it comes later, when everything is latched that a split needs.
    let mut optim = UpdateResult::ZipOverflow;
    if !zip {
        optim = btr_cur_optimistic_update(
            io, flags, cursor, index, update, cmpl_info, thr,
        )?;
        if optim == UpdateResult::Success {
            return Ok(());
        }
    }
    rec_modify_check_and_lock(io, flags, cursor, index, thr)?;
    let change = match optim {
        UpdateResult::Underflow => Change::Merge,
        _ => Change::Update(update),
    };
    let plan = latch_for_a_change(io, cursor, index, change)?;
    let upd = Some(update);
    upd_undo_reserve(io, flags, cursor, index, upd, cmpl_info, thr)?;
    let reserve = if optim == UpdateResult::Underflow {
        // The levels above may need pages if this page is merged. If there
        // are none, it isn't.
        (plan.new_pages != [0, 0]).then(|| Reserve {
            n_extents: cursor.tree_height / 32 + 1,
            alloc_type: AllocType::Cleaning,
            is_needed: false,
        })
    } else {
        // 1.0.6 reserves nothing if only the compressed page is full, and has
        // deleted the record when the split finds no page. That case takes as
        // little as a deletion, so that the file hardly grows earlier.
        let n_extents = match zip {
            true => cursor.tree_height / 32 + 1,
            false => cursor.tree_height / 16 + 3,
        };
        let for_undo = flags & BTR_NO_UNDO_LOG_FLAG != 0;
        #[cfg(test)]
        let for_undo = for_undo && !is_planted(Plant::UndoWithoutReserve);
        let alloc_type = match for_undo || zip {
            true => AllocType::Cleaning,
            false => AllocType::Normal,
        };
        Some(Reserve { n_extents, alloc_type, is_needed: true })
    };
    let ahead = |io: &mut Ahead<'_>, may_merge| {
        let cursor = &mut cursor.clone();
        let (thr, big_rec, mut optim) = (&mut None, &mut None, optim);
        if zip {
            optim = btr_cur_optimistic_update(
                io, flags, cursor, index, update, cmpl_info, thr,
            )?;
            if optim == UpdateResult::Success {
                return Ok(());
            }
        }
        pessimistic_update_low(
            io, flags, cursor, index, update, 0, optim, may_merge, thr,
            big_rec,
        )
    };
    let (may_merge, n_reserved) =
        latch_space_for(io, index, &plan, reserve.as_ref(), thr, ahead)?;
    let mut change = || {
        if zip {
            let place = UndoPlace::Found;
            let r = optimistic_update(
                io, flags, cursor, index, update, cmpl_info, thr, place,
            );
            optim = after_the_plan(r)?;
            if optim == UpdateResult::Success {
                return Ok(());
            }
        }
        raise_max_trx_id(io, flags, cursor, index, thr)?;
        let roll_ptr = upd_undo_write(io, flags, index, thr)?;
        let r = after_the_plan(pessimistic_update_low(
            io, flags, cursor, index, update, roll_ptr, optim, may_merge, thr,
            big_rec,
        ));
        io.stop_after(&r);
        Ok(r?)
    };
    let r: Result<(), Stop> = change();
    if n_reserved > 0 {
        io.release_free_extents(index.space, n_reserved);
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn pessimistic_update_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    update: &Upd,
    roll_ptr: RollPtr,
    optim: UpdateResult,
    may_merge: bool,
    thr: &mut Option<&mut dyn BtrTrx<IO>>,
    big_rec: &mut Option<BigRec>,
) -> Result<(), Stop> {
    let page = cursor.page;
    let (offsets, mut new_entry, mut n_ext) = {
        let p = frame(io, page)?;
        let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
        let (mut entry, n_ext) =
            row_rec_to_index_entry(p, cursor.rec, index, &offsets)?;
        row_upd_index_replace_new_col_vals_index_pos(
            &mut entry, index, update,
        );
        (offsets, entry, n_ext)
    };
    let trx_id = thr.as_deref().map(|t| t.trx_id());
    if flags & BTR_KEEP_SYS_FLAG == 0
        && index.is_clust()
        && let Some(trx_id) = trx_id
    {
        row_upd_index_entry_sys_field(
            &mut new_entry,
            index,
            DATA_ROLL_PTR,
            roll_ptr,
        );
        row_upd_index_entry_sys_field(
            &mut new_entry,
            index,
            DATA_TRX_ID,
            trx_id.0,
        );
    }
    // Remember which fields the new version stores externally.
    n_ext += btr_push_update_extern_fields(&mut new_entry, update)?;
    let (zip_size, leaf) = {
        let (p, z) = io.page_zip(page)?;
        (z.map_or(0, |z| z.data.len()), page_is_leaf(p))
    };
    let mut big_rec_vec = None;
    if rec_needs_ext(
        index,
        rec_get_converted_size(index, &new_entry, n_ext)?,
        zip_size,
    ) {
        match convert_big_rec(index, &mut new_entry, &mut n_ext, zip_size)? {
            Some(v) => big_rec_vec = Some(v),
            None => return Err(DbErr::TooBigRecord.into()),
        }
    }
    lock_store_on_infimum(io, page, cursor.rec)?;
    cursor_delete_rec(io, cursor, index, &offsets)?;
    cursor.rec = page_cur_move_to_prev(frame(io, page)?, cursor.rec)?;
    if let Some(rec) =
        btr_cur_insert_if_possible(io, cursor, index, &new_entry, n_ext)?
    {
        lock_restore_from_infimum(io, cursor.page, rec, page)?;
        cursor.rec = rec;
        unmark_extern_if_not_deleted(io, cursor.page, rec, index)?;
        // The free bits of an uncompressed page stay right: either it has
        // less than 512 bytes, and they are 0, or it is less than half full,
        // and they are 3.
        let mut c = cursor.clone();
        let compressed =
            may_merge && btr_cur_compress_if_useful(io, &mut c, index)?;
        if zip_size != 0 && !index.is_clust() && leaf && !compressed {
            // Update the free bits in the insert buffer (1.0.6 also does
            // this when the page was merged away and freed).
            ibuf_update_free_bits_zip(io, page)?;
        }
        *big_rec = big_rec_vec;
        return Ok(());
    }
    debug_assert_ne!(optim, UpdateResult::Underflow);
    // Out of space: reset the free bits.
    if !index.is_clust() && leaf {
        ibuf_set_free_bits_low(io, page, 0)?;
    }
    let was_first = page_rec_is_infimum(cursor.rec);
    let rec =
        btr_cur_insert_on_level(io, cursor, index, &mut new_entry, n_ext)?;
    if index.is_sec_or_ibuf()
        && let Some(trx_id) = trx_id
    {
        frame_mut(io, cursor.page)?
            .redo_zip(|p, z, r| page_update_max_trx_id_zip(p, z, trx_id, r));
    }
    unmark_extern_if_not_deleted(io, cursor.page, rec, index)?;
    lock_restore_from_infimum(io, cursor.page, rec, page)?;
    if !was_first {
        btr_cur_pess_upd_restore_supremum(io, cursor.page, rec)?;
    }
    cursor.rec = rec;
    *big_rec = big_rec_vec;
    Ok(())
}

/// The new version of an updated record owns its externally stored
/// fields unless it is delete-marked.
fn unmark_extern_if_not_deleted<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
    index: &IndexDef,
) -> Result<(), DbErr> {
    let mut p = frame_mut(io, page)?;
    if !rec_get_deleted_flag(p.bytes(), rec, index.comp) {
        let offsets = page_rec_get_offsets(p.bytes(), rec, index, usize::MAX)?;
        if offsets.any_extern() {
            btr_cur_unmark_extern_fields(&mut p, index, rec, &offsets)?;
        }
    }
    Ok(())
}
