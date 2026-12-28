//! The B-tree cursor (`btr/btr0cur.c`): descending the tree, and
//! inserting records.
//!
//! A [`BtrCur`] is the page cursor (page id and record offset) plus the
//! match counts of the last search. The functions take the index
//! descriptor and the [`BtrIo`] explicitly.

use crate::buf::pool::runtime::BoxFuture;
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    btr::btr0blob::{
        RbCtx, btr_cur_unmark_extern_fields, btr_push_update_extern_fields,
        btr_rec_free_externally_stored_fields,
        btr_rec_free_updated_extern_fields, dtuple_convert_back_big_rec,
        dtuple_convert_big_rec_zip, rec_needs_ext,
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
            btr_child_before, btr_compress, btr_discard_page,
            btr_insert_on_non_leaf_level, btr_last_page_below,
            btr_node_ptr_delete, btr_node_ptr_get_child_page_no,
            btr_page_get_child_page_no, btr_page_get_next, btr_page_get_prev,
            btr_page_get_split_rec_to_left, btr_page_get_split_rec_to_right,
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
        fsp0fsp::{
            fsp_has_no_extents, fsp_note_segments,
            fsp_reserve_free_extents_or_pages,
        },
        fsp0types::AllocType,
    },
    ibuf::ibuf0bitmap::{
        ibuf_reset_free_bits, ibuf_update_free_bits_if_full,
        ibuf_update_free_bits_zip,
    },
    innodb::innodb0types::{DbErr, PageId, PageNo, TrxId, UNIV_SQL_NULL},
    log::{log0apply::mlog_index_desc, log0recv::MlogBody},
    mtr::{
        mtr0mtr::{Mtr, MtrLogSink, MtrPage, Slot},
        mtr0types::MlogType,
    },
    page::{
        page0cur::{
            MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE,
            page_cur_delete_rec_logged, page_cur_move_to_prev,
            page_cur_open_on_rnd_user_rec, page_cur_search,
            page_cur_search_with_key,
        },
        page0key::{
            page_left_out, page_rec_get_offsets, page_rec_prefix_to_dtuple,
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
            RecOffsets, btr_rec_set_deleted_flag, rec_get_converted_size,
            rec_get_converted_size_comp_prefix, rec_get_deleted_flag,
            rec_get_info_bits, rec_get_nth_field,
        },
        rem0types::IndexDef,
    },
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

    /// A cursor on the root of `index`, not positioned on a record.
    pub fn for_index(index: &IndexDef) -> Self {
        Self::new(index.root_page_id(), 0)
    }
}

/// The transaction side of B-tree modifications: record locks and undo
/// logging (`btr_cur_ins_lock_and_undo` and its siblings). The row layer
/// implements it; operations with `BTR_NO_LOCKING_FLAG |
/// BTR_NO_UNDO_LOG_FLAG` need none.
pub trait BtrTrx: Send {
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

    /// `trx_undo_report_row_operation(TRX_UNDO_INSERT_OP)` for a
    /// clustered index entry; also writes the roll pointer into `entry`
    /// unless `flags` has `BTR_KEEP_SYS_FLAG`.
    fn undo_insert<'a>(
        &'a mut self,
        flags: usize,
        index: &'a IndexDef,
        entry: &'a mut DTuple,
    ) -> BoxFuture<'a, Result<(), DbErr>>;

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

    /// `trx_undo_report_row_operation(TRX_UNDO_MODIFY_OP)` for a
    /// clustered index record about to be delete-marked (`update` is
    /// `None`) or updated. Returns the roll pointer of the undo record.
    #[allow(clippy::too_many_arguments)]
    fn undo_modify<'a>(
        &'a mut self,
        flags: usize,
        index: &'a IndexDef,
        update: Option<&'a Upd>,
        cmpl_info: usize,
        b: &'a [u8],
        rec: usize,
        offsets: &'a RecOffsets,
    ) -> BoxFuture<'a, Result<RollPtr, DbErr>>;
}

/// A [`BtrTrx`] that takes record locks in a lock system and writes no
/// undo log.
pub struct LockOnlyTrx {
    /// The lock system.
    pub lock_sys: crate::lock::lock0lock::LockSys,
    /// The transaction.
    pub trx: crate::lock::lock0trx::TrxHandle,
}

impl BtrTrx for LockOnlyTrx {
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

    fn undo_insert<'a>(
        &'a mut self,
        _: usize,
        _: &'a IndexDef,
        _: &'a mut DTuple,
    ) -> BoxFuture<'a, Result<(), DbErr>> {
        Box::pin(async { Ok(()) })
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

    fn undo_modify<'a>(
        &'a mut self,
        _: usize,
        _: &'a IndexDef,
        _: Option<&'a Upd>,
        _: usize,
        _: &'a [u8],
        _: usize,
        _: &'a RecOffsets,
    ) -> BoxFuture<'a, Result<RollPtr, DbErr>> {
        Box::pin(async { Ok(0) })
    }
}

/// `btr_cur_latch_leaves`: latches the leaf `page` (and siblings) as
/// `latch_mode` requires, left to right. For `BTR_MODIFY_TREE`, `before` is
/// the page before it, which the caller has found through the tree, or a
/// page further left if the ones in between have no node pointer: the
/// link to it isn't used or checked. The index latch must be held
/// (S or X), so the sibling links cannot change; 1.0.6 reads the left
/// sibling's number from the buffer-fixed, unlatched page. Here a page
/// that this mtr does not hold is S-latched for that read and released
/// before the left sibling is latched (never wait for a left sibling while
/// holding the page: a forward scan holds the left page and waits for
/// this one).
pub async fn btr_cur_latch_leaves<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    before: Option<PageId>,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let space = page.space_id;
    match latch_mode {
        BTR_SEARCH_LEAF | BTR_MODIFY_LEAF => {
            io.latch_page(page, PageLatch::from_rw(latch_mode)).await?;
        }
        BTR_MODIFY_SPLIT => io.latch_page(page, PageLatch::X).await?,
        BTR_MODIFY_TREE => {
            let mut left = before;
            while let Some(lp) = left {
                let held = io.page_latch(lp).is_some();
                io.latch_page(lp, PageLatch::X).await?;
                let p = frame(io, lp).await?;
                let next = btr_page_get_next(p);
                if next == page.page_no {
                    break;
                }
                // The pages in between have no node pointer yet
                // (btr0blink.rs).
                if !page_has_prefixes(p) || next == FILL_NULL {
                    return Err(DbErr::Corruption);
                }
                if !held {
                    io.release_page(lp);
                }
                left = Some(PageId { space_id: space, page_no: next });
            }
            io.latch_page(page, PageLatch::X).await?;
            let right = btr_page_get_next(frame(io, page).await?);
            if right != FILL_NULL {
                let rp = PageId { space_id: space, page_no: right };
                io.latch_page(rp, PageLatch::X).await?;
            }
        }
        BTR_SEARCH_PREV | BTR_MODIFY_PREV => {
            let latch = if latch_mode == BTR_SEARCH_PREV {
                PageLatch::S
            } else {
                PageLatch::X
            };
            let left = left_sibling(io, page).await?;
            cursor.left_page = None;
            if left != FILL_NULL {
                let lp = PageId { space_id: space, page_no: left };
                io.latch_page(lp, latch).await?;
                cursor.left_page = Some(lp);
                if btr_page_get_next(frame(io, lp).await?) != page.page_no {
                    return Err(DbErr::Corruption);
                }
            }
            io.latch_page(page, latch).await?;
            if btr_page_get_prev(frame(io, page).await?) != left {
                return Err(DbErr::Corruption);
            }
        }
        BTR_NO_LATCHES => {}
        _ => return Err(DbErr::Error),
    }
    Ok(())
}

/// The left sibling of the leaf `page`, read under the latch this mtr
/// holds on it or under a short S latch.
async fn left_sibling<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<PageNo, DbErr> {
    if io.page_latch(page).is_some() {
        return Ok(btr_page_get_prev(frame(io, page).await?));
    }
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(btr0shuttle_tests::LEFT_LAST) {
        io.latch_page(page, PageLatch::X).await?;
        return Ok(btr_page_get_prev(frame(io, page).await?));
    }
    io.latch_page(page, PageLatch::S).await?;
    let left = btr_page_get_prev(frame(io, page).await?);
    io.release_page(page);
    Ok(left)
}

/// The latches of a descent (design D7, Q1). 1.0.6 buffer-fixes the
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
/// The leaf gets the mode's latch directly when the descent knows it is
/// a leaf (`SEARCH_LEAF` S, `MODIFY_LEAF` X), else through
/// [`btr_cur_latch_leaves`] (left to right), after giving back the latch
/// the descent took on it if that is too weak or the left sibling must be
/// latched first. A latch held before the descent is never given back.
struct Descent {
    modify_tree: bool,
    latch_mode: usize,
    /// The level the descent ends on.
    level: usize,
    /// The father, S-latched by this descent, to release once the child
    /// is latched.
    coupled: Option<PageId>,
    /// For `BTR_MODIFY_TREE`: the page before the last page that has one
    /// under the same father, and its level. The page before the leaf is
    /// the last one below it.
    before: Option<(PageNo, usize)>,
}

impl Descent {
    fn new(latch_mode: usize, level: usize) -> Self {
        Descent {
            modify_tree: matches!(
                latch_mode,
                BTR_MODIFY_TREE | BTR_CONT_MODIFY_TREE
            ),
            latch_mode,
            level,
            coupled: None,
            before: None,
        }
    }

    /// Latches `page` at `height` (`None`: the root, level unknown).
    /// Returns whether this descent took the latch.
    async fn enter<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        page: PageId,
        height: Option<usize>,
    ) -> Result<bool, DbErr> {
        let latch = match (height, self.latch_mode) {
            (Some(h), BTR_MODIFY_SPLIT) if h == self.level => PageLatch::X,
            (Some(0), BTR_SEARCH_LEAF) | (Some(0), BTR_NO_LATCHES) => {
                PageLatch::S
            }
            (Some(0), BTR_MODIFY_LEAF) => PageLatch::X,
            // The leaf of a mode that latches siblings: read it under S,
            // then btr_cur_latch_leaves.
            (Some(0), _) => PageLatch::S,
            _ if self.modify_tree => PageLatch::X,
            _ => PageLatch::S,
        };
        let taken = io.page_latch(page).is_none();
        #[cfg(all(test, innodb_shuttle))]
        if crate::tests::test0shuttle::bug_is_planted(
            crate::btr::btr0blink_shuttle_tests::SEARCH_RELEASES_FIRST,
        ) && let Some(f) = self.coupled.take()
        {
            io.release_page(f);
            for _ in 0..20 {
                crate::ut::ut0sync::yield_now().await;
            }
        }
        io.latch_page(page, latch).await?;
        if let Some(f) = self.coupled.take() {
            io.release_page(f);
        }
        Ok(taken)
    }

    /// The descent goes on below the node pointer `rec` of the non-leaf page
    /// `page` at `height`. `taken` is the result of [`Descent::enter`].
    async fn leave<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        page: PageId,
        rec: usize,
        height: usize,
        taken: bool,
    ) -> Result<(), DbErr> {
        if taken && !self.modify_tree {
            self.coupled = Some(page);
        }
        if self.latch_mode == BTR_MODIFY_TREE
            && let Some(before) =
                btr_child_before(frame(io, page).await?, rec, index)?
        {
            self.before = Some((before, height - 1));
        }
        Ok(())
    }

    /// The descent goes on with `next`, the page to the right of `page` at
    /// `height`, on which the search was so far. Like on the way down, `page`
    /// is only given back when `next` is latched. Returns the new page and
    /// whether this descent took its latch.
    async fn right<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        page: PageId,
        taken: bool,
        next: PageNo,
        height: usize,
        cursor: &mut BtrCur,
    ) -> Result<(PageId, bool), DbErr> {
        let next = PageId { space_id: page.space_id, page_no: next };
        let taken = match (height, self.latch_mode) {
            (0, BTR_MODIFY_TREE) => {
                // `page` is the left sibling now, and `next` is latched.
                let right = btr_page_get_next(frame(io, next).await?);
                if right != FILL_NULL {
                    let rp =
                        PageId { space_id: page.space_id, page_no: right };
                    io.latch_page(rp, PageLatch::X).await?;
                }
                false
            }
            (0, BTR_SEARCH_PREV | BTR_MODIFY_PREV) => {
                let latch = match self.latch_mode {
                    BTR_SEARCH_PREV => PageLatch::S,
                    _ => PageLatch::X,
                };
                io.latch_page(next, latch).await?;
                if let Some(left) = cursor.left_page.replace(page) {
                    io.release_page(left);
                }
                false
            }
            _ => {
                if taken && !self.modify_tree {
                    self.coupled = Some(page);
                }
                if self.latch_mode == BTR_MODIFY_TREE {
                    self.before = Some((page.page_no, height));
                }
                self.enter(io, next, Some(height)).await?
            }
        };
        check_right(frame(io, next).await?, height)?;
        Ok((next, taken))
    }

    /// `page` is on the last level: latch it (and its siblings) for the mode.
    /// If it is the root, another thread can raise it before it is latched
    /// again, because the index latch is only shared. Then the page is
    /// released, the result is `false`, and the descent begins again.
    async fn leaf<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        page: PageId,
        taken: bool,
        cursor: &mut BtrCur,
    ) -> Result<bool, DbErr> {
        let level = page_get_level(frame(io, page).await?);
        let need = match self.latch_mode {
            BTR_NO_LATCHES => return Ok(true),
            BTR_SEARCH_LEAF | BTR_SEARCH_PREV => PageLatch::S,
            _ => PageLatch::X,
        };
        let siblings = matches!(
            self.latch_mode,
            BTR_MODIFY_TREE | BTR_SEARCH_PREV | BTR_MODIFY_PREV
        );
        if taken {
            let weak = io.page_latch(page) < Some(need);
            let left = siblings
                && btr_page_get_prev(frame(io, page).await?) != FILL_NULL;
            if weak || left {
                io.release_page(page);
            }
        }
        let before = match self.before {
            Some((no, at)) => {
                Some(btr_last_page_below(io, index, no, at, 0).await?)
            }
            None => None,
        };
        btr_cur_latch_leaves(io, page, before, self.latch_mode, cursor)
            .await?;
        if page_get_level(frame(io, page).await?) != level {
            io.release_page(page);
            return Ok(false);
        }
        Ok(true)
    }
}

/// What a search from the root to `level` does with the pages. It latches
/// nothing: its callers do that, each in its own way.
struct Walk<'a> {
    index: &'a IndexDef,
    tuple: &'a DTuple,
    key: Option<TupleKey>,
    /// The search mode on the leaf, and the one on the levels above.
    mode: usize,
    page_mode: usize,
    m: MatchCache,
    /// The page to go to, and its level (`None`: the root, level unknown).
    page_no: PageNo,
    height: Option<usize>,
}

impl<'a> Walk<'a> {
    fn new(
        index: &'a IndexDef,
        tuple: &'a DTuple,
        mode: usize,
    ) -> Result<Self, DbErr> {
        let page_mode = match mode {
            PAGE_CUR_GE => PAGE_CUR_L,
            PAGE_CUR_G => PAGE_CUR_LE,
            PAGE_CUR_L | PAGE_CUR_LE => mode,
            _ => return Err(DbErr::Error),
        };
        Ok(Walk {
            index,
            tuple,
            key: TupleKey::new(index, tuple)?,
            mode,
            page_mode,
            m: MatchCache::default(),
            page_no: index.page,
            height: None,
        })
    }

    /// The page to go to.
    fn page(&self) -> PageId {
        PageId { space_id: self.index.space, page_no: self.page_no }
    }

    /// Checks the frame `p` of [`Self::page`] and returns its level.
    fn arrive(&self, p: &[u8], cursor: &mut BtrCur) -> Result<usize, DbErr> {
        if page_is_comp(p) != self.index.comp {
            return Err(DbErr::Corruption);
        }
        let h = match self.height {
            Some(h) => h,
            None => {
                btr_root_note_segs(p, self.index);
                let h = page_get_level(p);
                cursor.tree_height = h + 1;
                h
            }
        };
        if page_get_level(p) != h {
            return Err(DbErr::Corruption);
        }
        Ok(h)
    }

    /// The record of `p`, on level `h`, where the search ends, and the page to
    /// the right if it goes on there.
    fn find(
        &mut self,
        p: &[u8],
        h: usize,
    ) -> Result<(usize, Option<PageNo>), DbErr> {
        let Self { index, tuple, m, .. } = self;
        let mode = if h == 0 { self.mode } else { self.page_mode };
        let key = self.key.as_ref();
        let rec = page_cur_search_with_key(p, index, tuple, key, mode, m)?;
        let next = btr_search_goes_right(p, index, tuple, mode, rec, m)?;
        Ok((rec, next))
    }

    /// Goes on below the node pointer `rec` of `p`, which is on level `h`.
    fn down(&mut self, p: &[u8], rec: usize, h: usize) -> Result<(), DbErr> {
        self.height = Some(h - 1);
        self.page_no = btr_page_get_child_page_no(p, rec, self.index)?;
        Ok(())
    }

    /// The search has ended on a leaf.
    fn end(&self, cursor: &mut BtrCur) {
        cursor.low_match = self.m.low_fields;
        cursor.low_bytes = self.m.low_bytes;
        cursor.up_match = self.m.up_fields;
        cursor.up_bytes = self.m.up_bytes;
    }
}

/// Whether `p`, to which a search has gone from the left, is on level `h`.
fn check_right(p: &[u8], h: usize) -> Result<(), DbErr> {
    if !page_has_prefixes(p) || page_get_level(p) != h {
        return Err(DbErr::Corruption);
    }
    Ok(())
}

/// [`btr_cur_search_to_nth_level`] to a leaf with `BTR_SEARCH_LEAF`, but only
/// if every page is in the pool and no latch has to be waited for. Returns the
/// leaf. `None`, or an error: `mtr`, which was empty, has to be dropped.
///
/// `mtr` keeps all its latches, so that the pages can count as used once the
/// caller knows that it needs no second search ([`Mtr::pages_used`]).
///
/// The design is in `docs/design/search-without-waiting.md`.
pub(crate) fn btr_cur_try_search<P: BufferPool, L: MtrLogSink>(
    mtr: &mut Mtr<'_, P, L>,
    index: &IndexDef,
    tuple: &DTuple,
    mode: usize,
    cursor: &mut BtrCur,
) -> Result<Option<Slot>, DbErr> {
    debug_assert!(!cursor.keep_low);
    if !mtr.try_lock_index(index)? {
        return Ok(None);
    }
    let mut w = Walk::new(index, tuple, mode)?;
    #[cfg(all(test, innodb_shuttle))]
    let mut last = None;
    loop {
        let page = w.page();
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(btr0blink_shuttle_tests::TRY_RELEASES_FIRST)
            && let Some(slot) = last.take()
        {
            mtr.release(slot);
            // Others have time to merge the next page, which hardly happens by
            // chance.
            let steps = shuttle::rand::thread_rng().gen_range(0..200);
            (0..steps).for_each(|_| shuttle::thread::yield_now());
        }
        let Some(mut slot) = mtr.try_read(page) else { return Ok(None) };
        let h = w.arrive(mtr.bytes(slot), cursor)?;
        let rec = loop {
            let (rec, next) = w.find(mtr.bytes(slot), h)?;
            let Some(page_no) = next else { break rec };
            let Some(right) = mtr.try_read(PageId { page_no, ..page }) else {
                return Ok(None);
            };
            slot = right;
            check_right(mtr.bytes(slot), h)?;
        };
        if h == 0 {
            (cursor.page, cursor.rec) = (mtr.page_id(slot), rec);
            w.end(cursor);
            return Ok(Some(slot));
        }
        w.down(mtr.bytes(slot), rec, h)?;
        #[cfg(all(test, innodb_shuttle))]
        {
            last = Some(slot);
        }
    }
}

/// The way of [`btr_cur_try_search`] for an insert of `entry`: the leaf is
/// latched exclusively. `None` also if the root is the leaf, which isn't known
/// before it is latched, and if the search has to go to the right, which can
/// mean that a split isn't finished.
pub(crate) fn btr_cur_try_search_to_insert<P: BufferPool, L: MtrLogSink>(
    mtr: &mut Mtr<'_, P, L>,
    index: &IndexDef,
    entry: &DTuple,
    cursor: &mut BtrCur,
) -> Result<Option<Slot>, DbErr> {
    if !mtr.try_lock_index(index)? {
        return Ok(None);
    }
    let mut w = Walk::new(index, entry, PAGE_CUR_LE)?;
    loop {
        let is_leaf = w.height == Some(0);
        let slot = match is_leaf {
            true => mtr.try_get(w.page(), LatchMode::Exclusive),
            false => mtr.try_read(w.page()),
        };
        let Some(slot) = slot else { return Ok(None) };
        let h = w.arrive(mtr.bytes(slot), cursor)?;
        if h == 0 && !is_leaf {
            return Ok(None);
        }
        let (rec, next) = w.find(mtr.bytes(slot), h)?;
        if next.is_some() {
            return Ok(None);
        }
        if h == 0 {
            (cursor.page, cursor.rec) = (mtr.page_id(slot), rec);
            w.end(cursor);
            return Ok(Some(slot));
        }
        w.down(mtr.bytes(slot), rec, h)?;
    }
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

/// [`btr_cur_try_search_to_insert`] without the way down: `entry` belongs to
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
    let Some(slot) = mtr.try_get(last.page, LatchMode::Exclusive) else {
        return Ok(None);
    };
    if mtr.modify_clock(slot) == last.clock {
        let p = mtr.bytes(slot);
        let mut w = Walk::new(index, entry, PAGE_CUR_LE)?;
        let key = w.key.as_ref();
        let rec =
            page_cur_search_with_key(p, index, entry, key, w.mode, &mut w.m)?;
        let is_past = page_rec_is_supremum(page_rec_get_next(p, rec)?)
            && btr_page_get_next(p) != FILL_NULL;
        #[cfg(all(test, innodb_shuttle))]
        let is_past = is_past && !bug_is_planted(row0shuttle_tests::PAST_LEAF);
        // Between two records of this leaf, or behind the last one of the
        // index. Elsewhere it may belong to a neighbour.
        if !page_rec_is_infimum(rec) && !is_past {
            (cursor.page, cursor.rec) = (last.page, rec);
            w.end(cursor);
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
/// and `G` with `LE`. `latch_mode` is `BTR_SEARCH_LEAF`, ... possibly
/// OR-ed with `BTR_INSERT` / `BTR_ESTIMATE` / `BTR_IGNORE_SEC_UNIQUE`.
/// The latches are those of [`Descent`].
pub async fn btr_cur_search_to_nth_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    tuple: &DTuple,
    mode: usize,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let insert_planned = latch_mode & BTR_INSERT != 0;
    let ignore_sec_unique = latch_mode & BTR_IGNORE_SEC_UNIQUE != 0;
    let latch_mode =
        latch_mode & !(BTR_INSERT | BTR_ESTIMATE | BTR_IGNORE_SEC_UNIQUE);
    // `PAGE_CUR_L` finds the father of an empty leaf by its high key.
    debug_assert!(level == 0 || matches!(mode, PAGE_CUR_L | PAGE_CUR_LE));
    debug_assert!(
        level == 0
            || matches!(latch_mode, BTR_CONT_MODIFY_TREE | BTR_MODIFY_SPLIT)
    );
    cursor.up_match = MATCH_UNDEFINED;
    cursor.low_match = MATCH_UNDEFINED;
    cursor.flag = BtrCurFlag::Binary;
    cursor.left_page = None;
    cursor.low = None;
    cursor.split = None;
    cursor.merge = None;

    let root = index.root_page_id();
    match latch_mode {
        BTR_MODIFY_TREE => io.lock_index(index, true).await?,
        BTR_CONT_MODIFY_TREE => {
            debug_assert_eq!(io.index_latch(root), Some(true));
        }
        _ => io.lock_index(index, false).await?,
    }

    let mut w = Walk::new(index, tuple, mode)?;
    let mut d = Descent::new(latch_mode, level);
    loop {
        let page = w.page();
        if w.height == Some(0)
            && level == 0
            && insert_planned
            && matches!(latch_mode, BTR_SEARCH_LEAF | BTR_MODIFY_LEAF)
            && btr_cur_try_insert_to_ibuf(
                io,
                index,
                tuple,
                page,
                ignore_sec_unique,
                cursor,
            )
            .await?
        {
            io.release_index(root);
            return Ok(());
        }
        #[cfg(all(test, innodb_shuttle))]
        if w.height.is_some()
            && !d.modify_tree
            && bug_is_planted(btr0shuttle_tests::NOTHING_HELD)
        {
            if let Some(father) = d.coupled.take() {
                io.release_page(father);
            }
            io.release_index(root);
            crate::tests::test0shuttle_disk::pause(100).await;
        }
        let mut page = page;
        let mut taken = d.enter(io, page, w.height).await?;
        let h = w.arrive(frame(io, page).await?, cursor)?;
        if (h == 0 || h == level && latch_mode == BTR_MODIFY_SPLIT)
            && !d.leaf(io, index, page, taken, cursor).await?
        {
            (w.page_no, w.height) = (index.page, None);
            continue;
        }
        if h == 0 && !d.modify_tree && latch_mode != BTR_MODIFY_SPLIT {
            io.release_index(root);
        }
        let rec = loop {
            let p = frame(io, page).await?;
            let (rec, next) = w.find(p, h)?;
            let Some(next) = next else { break rec };
            if h == 0 && cursor.keep_low {
                cursor.low = Some(btr_page_high_key(p, index)?);
            }
            if matches!(latch_mode, BTR_MODIFY_LEAF | BTR_MODIFY_SPLIT)
                && page_is_unfinished(p)
            {
                let key = btr_page_high_key(p, index)?;
                cursor.split = Some(UnfinishedSplit { level: h, key });
            }
            (page, taken) = d.right(io, page, taken, next, h, cursor).await?;
        };
        let p = frame(io, page).await?;
        cursor.page = page;
        cursor.rec = rec;
        if level == h {
            if level > 0 {
                debug_assert_eq!(io.page_latch(page), Some(PageLatch::X));
            }
            break;
        }
        if h < level {
            return Err(DbErr::Corruption);
        }
        w.down(p, rec, h)?;
        if h == 1 && cursor.keep_low {
            let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
            cursor.low = node_ptr_key(p, rec, index, &offsets)?;
        }
        d.leave(io, index, page, rec, h, taken).await?;
    }
    if level == 0 {
        w.end(cursor);
    }
    Ok(())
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
/// level: if the insert buffer should be tried for `index` and the leaf
/// `page` is not in the buffer pool, buffer `tuple` for it
/// (`ibuf_insert`). Returns whether it was buffered
/// (`BTR_CUR_INSERT_TO_IBUF`).
async fn btr_cur_try_insert_to_ibuf<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    tuple: &DTuple,
    page: PageId,
    ignore_sec_unique: bool,
    cursor: &mut BtrCur,
) -> Result<bool, DbErr> {
    let Some(trx_id) = cursor.thr_trx_id else {
        return Ok(false);
    };
    let Some(ibuf) = io.ibuf_hooks() else {
        return Ok(false);
    };
    if !ibuf.should_try(index, ignore_sec_unique) || io.page_resident(page) {
        return Ok(false);
    }
    if !ibuf.insert(index.clone(), tuple.clone(), page, trx_id).await? {
        return Ok(false);
    }
    cursor.flag = BtrCurFlag::InsertToIbuf;
    cursor.page = page;
    Ok(true)
}

/// `btr_cur_open_at_index_side`: positions `cursor` before the first
/// (`from_left`) or after the last record of the index, with the latches
/// of [`Descent`].
pub async fn btr_cur_open_at_index_side<IO: BtrIo + ?Sized>(
    io: &mut IO,
    from_left: bool,
    index: &IndexDef,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let latch_mode = latch_mode & !BTR_ESTIMATE;
    let root = index.root_page_id();
    if latch_mode == BTR_MODIFY_TREE {
        io.lock_index(index, true).await?;
    } else {
        io.lock_index(index, false).await?;
    }
    cursor.left_page = None;
    cursor.low = None;
    let mut page_no = index.page;
    let mut height: Option<usize> = None;
    let mut d = Descent::new(latch_mode, 0);
    loop {
        let page = PageId { space_id: index.space, page_no };
        let mut page = page;
        let mut taken = d.enter(io, page, height).await?;
        let h = match height {
            Some(h) => h,
            None => {
                let h = page_get_level(frame(io, page).await?);
                cursor.tree_height = h + 1;
                h
            }
        };
        if h == 0 {
            if !d.leaf(io, index, page, taken, cursor).await? {
                (page_no, height) = (index.page, None);
                continue;
            }
            if !d.modify_tree {
                io.release_index(root);
            }
        }
        // The last node pointer may lead to a page that was split since.
        loop {
            let p = frame(io, page).await?;
            let next = btr_page_get_next(p);
            if from_left
                || next == FILL_NULL
                || !page_has_prefixes(p)
                || page_is_salvaged(p)
            {
                break;
            }
            if h == 0 && cursor.keep_low {
                cursor.low = Some(btr_page_high_key(p, index)?);
            }
            (page, taken) = d.right(io, page, taken, next, h, cursor).await?;
        }
        let p = frame(io, page).await?;
        cursor.page = page;
        cursor.rec = if from_left {
            page_get_infimum_rec(p)
        } else {
            page_get_supremum_rec(p)
        };
        if h == 0 {
            break;
        }
        let rec = if from_left {
            page_rec_get_next(p, cursor.rec)?
        } else {
            page_rec_get_prev(p, cursor.rec)?
        };
        let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
        page_no = btr_node_ptr_get_child_page_no(p, rec, &offsets)?;
        if h == 1 && cursor.keep_low {
            cursor.low = node_ptr_key(p, rec, index, &offsets)?;
        }
        height = Some(h - 1);
        d.leave(io, index, page, rec, h, taken).await?;
    }
    Ok(())
}

/// `btr_cur_open_at_rnd_pos`: positions `cursor` on a randomly chosen
/// record of the index: on every level a random user record of the page
/// ([`page_cur_open_on_rnd_user_rec`]) and, above the leaf, its child.
/// On an empty tree the cursor is on the infimum of the root. The tree
/// latch (X for `BTR_MODIFY_TREE`, S otherwise) is kept until the
/// mini-transaction commits, as in 1.0.6; the leaf is latched by
/// `btr_cur_latch_leaves` for `latch_mode`.
// ref: btr/btr0cur.c btr_cur_open_at_rnd_pos_func
pub async fn btr_cur_open_at_rnd_pos<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let root = index.root_page_id();
    io.lock_index(index, latch_mode == BTR_MODIFY_TREE).await?;
    cursor.left_page = None;
    cursor.low = None;
    let mut page_no = index.page;
    let mut height: Option<usize> = None;
    let mut d = Descent::new(latch_mode, 0);
    loop {
        let page = PageId { space_id: index.space, page_no };
        let taken = d.enter(io, page, height).await?;
        let h = match height {
            Some(h) => h,
            None => {
                let h = page_get_level(frame(io, page).await?);
                cursor.tree_height = h + 1;
                h
            }
        };
        if h == 0 && !d.leaf(io, index, page, taken, cursor).await? {
            (page_no, height) = (index.page, None);
            continue;
        }
        let p = frame(io, page).await?;
        cursor.page = page;
        cursor.rec = page_cur_open_on_rnd_user_rec(p)?;
        if h == 0 {
            break;
        }
        if page_rec_is_infimum(cursor.rec) {
            // A non-leaf page always has a node pointer.
            return Err(DbErr::Corruption);
        }
        let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
        page_no = btr_node_ptr_get_child_page_no(p, cursor.rec, &offsets)?;
        height = Some(h - 1);
        d.leave(io, index, page, cursor.rec, h, taken).await?;
    }
    Ok(())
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
pub(crate) async fn btr_cur_insert_if_possible<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<Option<usize>, DbErr> {
    if let Some(rec) = tuple_insert(io, cursor, index, tuple, n_ext).await? {
        return Ok(Some(rec));
    }
    if btr_page_reorganize(io, cursor.page, index).await? {
        cursor.rec = page_cur_search(
            frame(io, cursor.page).await?,
            index,
            tuple,
            PAGE_CUR_LE,
        )?;
        return tuple_insert(io, cursor, index, tuple, n_ext).await;
    }
    Ok(None)
}

/// `page_cur_tuple_insert` after the cursor record, logged
/// (`MLOG_(COMP_)REC_INSERT`, or on a compressed page the record and, if
/// it did not fit, the reorganized page). The cursor follows a
/// reorganization of a compressed page.
async fn tuple_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<Option<usize>, DbErr> {
    btr_page_tuple_insert(io, cursor, index, tuple, n_ext).await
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

/// `btr_cur_ins_lock_and_undo`: checks the locks and writes the undo
/// log for an insert. Returns `inherit`.
async fn btr_cur_ins_lock_and_undo<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<bool, DbErr> {
    let Some(thr) = thr.as_deref_mut() else {
        return Ok(false);
    };
    let mut inherit = false;
    if flags & BTR_NO_LOCKING_FLAG == 0 {
        let p = frame(io, cursor.page).await?;
        let next = page_rec_get_next(p, cursor.rec)?;
        let next_heap_no = page_rec_get_heap_no(p, next);
        let pref = page_ref(io, cursor.page).await?;
        inherit =
            thr.insert_check_and_lock(flags, index, pref, next_heap_no)?;
    }
    if index.is_clust()
        && !index.is_ibuf()
        && flags & BTR_NO_UNDO_LOG_FLAG == 0
    {
        thr.undo_insert(flags, index, entry).await?;
    }
    Ok(inherit)
}

/// `lock_update_insert` for the record `rec` just inserted on `page`.
async fn lock_update_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    if let Some(sys) = io.lock_sys() {
        let p = frame(io, page).await?;
        let heap_no = page_rec_get_heap_no(p, rec);
        let next = page_rec_get_next(p, rec)?;
        let next_heap_no = page_rec_get_heap_no(p, next);
        let pref = page_ref(io, page).await?;
        sys.update_insert(pref, heap_no, next_heap_no);
    }
    Ok(())
}

/// `btr_cur_optimistic_insert`: inserts `entry` after the cursor if it
/// fits on the page (after a reorganization if needed). The page must be
/// X-latched. If the page has a single record the insert always succeeds
/// (so a page with one record is never split).
#[allow(clippy::too_many_arguments)]
pub async fn btr_cur_optimistic_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: usize,
    thr: &mut Option<&mut dyn BtrTrx>,
    big_rec: &mut Option<BigRec>,
) -> Result<InsertResult, DbErr> {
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
    )
    .await;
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

/// The bytes of `entry`, which is to become a record, if all of it is stored
/// in the index.
pub(crate) fn btr_cur_size_without_ext(
    index: &IndexDef,
    entry: &DTuple,
) -> Result<Option<usize>, DbErr> {
    let size = rec_get_converted_size(index, entry, 0)?;
    Ok((!rec_needs_ext(index, size, 0)).then_some(size))
}

/// Whether [`btr_cur_optimistic_insert`] would put a record of `size` bytes
/// behind `rec` on the leaf `p`, which isn't compressed, without reorganizing
/// it. `size` is that of [`btr_cur_size_without_ext`].
pub(crate) fn btr_cur_has_room(
    p: &[u8],
    index: &IndexDef,
    rec: usize,
    size: usize,
) -> Result<bool, DbErr> {
    let size = size.checked_sub(page_left_out(p).len());
    let size = size.ok_or(DbErr::Corruption)?;
    Ok(page_get_max_insert_size(p, 1) >= size
        && !splits_early(p, index, rec, size)?)
}

#[allow(clippy::too_many_arguments)]
async fn optimistic_insert_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: &mut usize,
    thr: &mut Option<&mut dyn BtrTrx>,
    big_rec_vec: &mut Option<BigRec>,
) -> Result<InsertResult, DbErr> {
    let (left_out, max_size, leaf, n_recs, zip_size) = {
        let (p, z) = io.page_zip(cursor.page).await?;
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
            None => return Err(DbErr::TooBigRecord),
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
            return Err(DbErr::TooBigRecord);
        }
    }
    {
        let p = frame(io, cursor.page).await?;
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
    if leaf && !index.is_clust() && zip_size == 0 {
        // Decrement the free bits in a separate mini-transaction: they
        // must never exceed the free space of the page. 1.0.6 does this
        // after the insert, but if the bitmap page can't be read, nothing
        // may have changed yet. Bits that are too low do no harm.
        let slot_size = page_dir_slot_size(frame(io, cursor.page).await?);
        ibuf_update_free_bits_if_full(
            io,
            cursor.page,
            max_size,
            Some(rec_size + slot_size),
        )
        .await?;
    }
    let inherit =
        btr_cur_ins_lock_and_undo(io, flags, cursor, index, entry, thr)
            .await?;
    let n_ext = *n_ext;
    let rec = match tuple_insert(io, cursor, index, entry, n_ext).await? {
        Some(rec) => rec,
        None => {
            if !btr_page_reorganize(io, cursor.page, index).await? {
                if zip_size != 0 {
                    return Ok(InsertResult::Fail);
                }
                return Err(DbErr::Corruption);
            }
            cursor.rec = page_cur_search(
                frame(io, cursor.page).await?,
                index,
                entry,
                PAGE_CUR_LE,
            )?;
            match tuple_insert(io, cursor, index, entry, n_ext).await? {
                Some(rec) => rec,
                None if zip_size != 0 => return Ok(InsertResult::Fail),
                None => {
                    tracing::error!(
                        "cannot insert tuple of {rec_size} bytes into a page with max size {max_size}"
                    );
                    return Err(DbErr::Corruption);
                }
            }
        }
    };
    if flags & BTR_NO_LOCKING_FLAG == 0 && inherit {
        lock_update_insert(io, cursor.page, rec).await?;
    }
    if leaf && !index.is_clust() && zip_size != 0 {
        // Update the free bits of the compressed page in this
        // mini-transaction: they may increase after a reorganization.
        ibuf_update_free_bits_zip(io, cursor.page).await?;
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
/// on the predecessor of the record.
#[allow(clippy::too_many_arguments)]
// Boxed: async recursion through the tree operations.
pub fn btr_cur_pessimistic_insert<'a, IO: BtrIo + ?Sized>(
    io: &'a mut IO,
    flags: usize,
    cursor: &'a mut BtrCur,
    index: &'a IndexDef,
    entry: &'a mut DTuple,
    n_ext: usize,
    thr: &'a mut Option<&mut dyn BtrTrx>,
    big_rec: &'a mut Option<BigRec>,
) -> crate::buf::pool::runtime::BoxFuture<'a, Result<usize, DbErr>> {
    Box::pin(async move {
        let in_steps = io.index_latch(index.root_page_id()) != Some(true);
        cursor.flag = BtrCurFlag::Binary;
        if let InsertResult::Inserted(rec) = btr_cur_optimistic_insert(
            io, flags, cursor, index, entry, n_ext, thr, big_rec,
        )
        .await?
        {
            return Ok(rec);
        }
        let mut n_ext = n_ext;
        btr_cur_ins_lock_and_undo(io, flags, cursor, index, entry, thr)
            .await?;
        let mut n_reserved = 0;
        if flags & BTR_NO_UNDO_LOG_FLAG == 0 {
            let n_extents = cursor.tree_height / 16 + 3;
            let (ok, n) = reserve_for_a_change(
                io,
                cursor,
                index,
                Change::Insert(entry, n_ext),
                n_extents,
                AllocType::Normal,
            )
            .await?;
            if !ok {
                return Err(DbErr::OutOfFileSpace);
            }
            n_reserved = n;
        }
        let zip_size =
            io.page_zip(cursor.page).await?.1.map_or(0, |z| z.data.len());
        let mut big_rec_vec = None;
        if rec_needs_ext(
            index,
            rec_get_converted_size(index, entry, n_ext)?,
            zip_size,
        ) {
            // Store the longest fields externally.
            match convert_big_rec(index, entry, &mut n_ext, zip_size) {
                Ok(Some(v)) => big_rec_vec = Some(v),
                r => {
                    if n_reserved > 0 {
                        io.release_free_extents(index.space, n_reserved);
                    }
                    r?;
                    return Err(DbErr::TooBigRecord);
                }
            }
        }
        let result = if in_steps {
            btr_blink_split(io, cursor, index, entry, n_ext).await.map(
                |(rec, split)| {
                    cursor.split = Some(split);
                    rec
                },
            )
        } else if cursor.page.page_no == index.page {
            btr_root_raise_and_insert(io, cursor, index, entry, n_ext).await
        } else {
            btr_page_split_and_insert(io, cursor, index, entry, n_ext).await
        };
        if n_reserved > 0 {
            io.release_free_extents(index.space, n_reserved);
        }
        // A split in steps takes its page before it changes anything but the
        // root, which it has raised.
        if !(in_steps && matches!(result, Err(DbErr::OutOfFileSpace))) {
            stop_after_half_a_change(io, &result);
        }
        let rec = result?;
        if flags & BTR_NO_LOCKING_FLAG == 0 {
            // The record is on the page the split left the cursor on.
            lock_update_insert(io, cursor.page, rec).await?;
        }
        *big_rec = big_rec_vec;
        Ok(rec)
    })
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
/// secondary index a granted lock raises `PAGE_MAX_TRX_ID`.
async fn rec_modify_check_and_lock<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<(), DbErr> {
    let Some(thr) = thr.as_deref_mut() else {
        return Ok(());
    };
    if flags & BTR_NO_LOCKING_FLAG != 0 {
        return Ok(());
    }
    let (heap_no, trx_id) = {
        let p = frame(io, cursor.page).await?;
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
    let pref = page_ref(io, cursor.page).await?;
    thr.modify_check_and_lock(flags, index, pref, heap_no, trx_id)?;
    if !index.is_clust() {
        let id = thr.trx_id();
        frame_mut(io, cursor.page)
            .await?
            .redo_zip(|p, z, r| page_update_max_trx_id_zip(p, z, id, r));
    }
    Ok(())
}

/// The change of the page by [`btr_cur_del_mark_set_clust_rec`], after its
/// undo record.
pub(crate) fn del_mark_clust_on(
    mp: &mut MtrPage<'_>,
    rec: usize,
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
            let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
            row_upd_rec_sys_fields(
                p, z, rec, index, &offsets, trx_id, roll_ptr,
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
pub async fn btr_cur_del_mark_set_clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    val: bool,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<(), DbErr> {
    debug_assert!(index.is_clust());
    rec_modify_check_and_lock(io, flags, cursor, index, thr).await?;
    let mut roll_ptr = 0;
    if let Some(t) = thr.as_deref_mut()
        && flags & BTR_NO_UNDO_LOG_FLAG == 0
    {
        let p = frame(io, cursor.page).await?;
        let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
        roll_ptr = t
            .undo_modify(flags, index, None, 0, p, cursor.rec, &offsets)
            .await?;
    }
    let trx_id = thr.as_deref().map(|t| t.trx_id());
    let mut mp = frame_mut(io, cursor.page).await?;
    del_mark_clust_on(&mut mp, cursor.rec, index, val, flags, trx_id, roll_ptr)
}

/// `btr_cur_del_mark_set_sec_rec`.
pub async fn btr_cur_del_mark_set_sec_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    val: bool,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<(), DbErr> {
    rec_modify_check_and_lock(io, flags, cursor, index, thr).await?;
    let rec = cursor.rec;
    frame_mut(io, cursor.page).await?.redo_zip(|p, z, r| {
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
pub async fn btr_cur_compress_recommendation<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    let p = frame(io, cursor.page).await?;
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
pub fn btr_cur_compress_if_useful<'a, IO: BtrIo + ?Sized>(
    io: &'a mut IO,
    cursor: &'a mut BtrCur,
    index: &'a IndexDef,
) -> crate::buf::pool::runtime::BoxFuture<'a, Result<bool, DbErr>> {
    Box::pin(async move {
        debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
        let p = frame(io, cursor.page).await?;
        if page_has_prefixes(p) {
            let first = page_rec_get_next(p, page_get_infimum_rec(p))?;
            let key = page_build_node_ptr(index, p, first, 0, 0)?;
            return btr_merge_if_useful(io, index, cursor.page, &key).await;
        }
        Ok(btr_cur_compress_recommendation(io, cursor, index).await?
            && btr_compress(io, cursor, index).await?)
    })
}

/// `lock_update_delete` for the record `rec` about to be deleted.
async fn lock_update_delete<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    if let Some(sys) = io.lock_sys() {
        let p = frame(io, page).await?;
        let heap_no = page_rec_get_heap_no(p, rec);
        let next = page_rec_get_next(p, rec)?;
        let next_heap_no = page_rec_get_heap_no(p, next);
        let pref = page_ref(io, page).await?;
        sys.update_delete(pref, heap_no, next_heap_no);
    }
    Ok(())
}

/// `page_cur_delete_rec` on the cursor record, with the modify clock
/// increment of the block. The cursor moves to the successor.
async fn cursor_delete_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    offsets: &RecOffsets,
) -> Result<(), DbErr> {
    let rec = cursor.rec;
    cursor.rec = frame_mut(io, cursor.page).await?.redo_zip(|p, z, r| {
        page_cur_delete_rec_logged(p, z, rec, index, offsets, r)
    })?;
    io.modify_clock_inc(cursor.page);
    Ok(())
}

/// `btr_cur_optimistic_delete`: removes the record under the cursor from
/// its leaf page if that does not make the page too empty. The page must
/// be X-latched. On success the cursor is on the successor.
pub async fn btr_cur_optimistic_delete<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    btr_cur_delete_on_leaf(io, cursor, index, false).await
}

/// [`btr_cur_optimistic_delete`]. With `in_steps`, for pages in the prefix
/// format, it also removes the record if the page becomes too empty. Then
/// `cursor.merge` is set, and the caller gives it to [`btr_merge_in_steps`]
/// after the commit. Only a record with columns that are stored externally
/// still needs the exclusive index latch.
///
/// [`btr_merge_in_steps`]: crate::btr::btr0merge::btr_merge_in_steps
pub(crate) async fn btr_cur_delete_on_leaf<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    in_steps: bool,
) -> Result<bool, DbErr> {
    debug_assert_eq!(io.page_latch(cursor.page), Some(PageLatch::X));
    let (offsets, ok, leaf) = {
        let p = frame(io, cursor.page).await?;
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
    if ok {
        lock_update_delete(io, cursor.page, cursor.rec).await?;
        let max_ins = page_get_max_insert_size_after_reorganize(
            frame(io, cursor.page).await?,
            1,
        );
        cursor_delete_rec(io, cursor, index, &offsets).await?;
        let zip = io.page_zip(cursor.page).await?.1.is_some();
        if zip && !index.is_clust() && !index.is_ibuf() && leaf {
            ibuf_update_free_bits_zip(io, cursor.page).await?;
        } else if !index.is_clust() && !index.is_ibuf() && leaf {
            // The insert buffer only buffers inserts to secondary leaves.
            crate::ibuf::ibuf0bitmap::ibuf_update_free_bits_low(
                io,
                cursor.page,
                max_ins,
            )
            .await?;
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
// Boxed: async recursion through the tree operations.
pub fn btr_cur_pessimistic_delete<'a, IO: BtrIo + ?Sized>(
    io: &'a mut IO,
    has_reserved_extents: bool,
    cursor: &'a mut BtrCur,
    index: &'a IndexDef,
    rb_ctx: RbCtx,
) -> crate::buf::pool::runtime::BoxFuture<'a, Result<bool, DbErr>> {
    Box::pin(async move {
        debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
        debug_assert_eq!(io.page_latch(cursor.page), Some(PageLatch::X));
        let mut n_reserved = 0;
        if !has_reserved_extents {
            let n_extents = cursor.tree_height / 32 + 1;
            let (ok, n) = reserve_for_a_change(
                io,
                cursor,
                index,
                Change::Merge,
                n_extents,
                AllocType::Cleaning,
            )
            .await?;
            if !ok {
                return Err(DbErr::OutOfFileSpace);
            }
            n_reserved = n;
        }
        let r = pessimistic_delete_low(io, cursor, index, rb_ctx).await;
        stop_after_half_a_change(io, &r);
        if n_reserved > 0 {
            io.release_free_extents(index.space, n_reserved);
        }
        r
    })
}

async fn pessimistic_delete_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    rb_ctx: RbCtx,
) -> Result<bool, DbErr> {
    let page = cursor.page;
    let (offsets, n_recs, level, prev, first) = {
        let p = frame(io, page).await?;
        let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
        (
            offsets,
            page_get_n_recs(p),
            page_get_level(p),
            btr_page_get_prev(p),
            page_rec_get_next(p, page_get_infimum_rec(p))?,
        )
    };
    if offsets.any_extern() {
        btr_rec_free_externally_stored_fields(
            io, index, page, cursor.rec, &offsets, rb_ctx,
        )
        .await?;
    }
    let p = frame(io, page).await?;
    if page_has_prefixes(p) {
        // The last record goes too, and leaves an empty page if that can't
        // be merged.
        debug_assert_eq!(level, 0);
        let key = page_build_node_ptr(index, p, cursor.rec, 0, 0)?;
        lock_update_delete(io, page, cursor.rec).await?;
        cursor_delete_rec(io, cursor, index, &offsets).await?;
        return btr_merge_if_useful(io, index, page, &key).await;
    }
    if n_recs < 2 && index.page != page.page_no {
        // The last record: drop the whole page.
        btr_discard_page(io, cursor, index).await?;
        return Ok(true);
    }
    lock_update_delete(io, page, cursor.rec).await?;
    if level > 0 && cursor.rec == first {
        let next_rec = page_rec_get_next(frame(io, page).await?, cursor.rec)?;
        if prev == FILL_NULL {
            // The new leftmost node pointer of the level becomes the
            // minimum record.
            frame_mut(io, page)
                .await?
                .redo(|p, r| btr_set_min_rec_mark(p, next_rec, r));
        } else {
            // The father's node pointer must equal the page's new first
            // node pointer.
            btr_node_ptr_delete(io, index, page).await?;
            let mut node_ptr = {
                let p = frame(io, page).await?;
                page_build_node_ptr(index, p, next_rec, page.page_no, level)?
            };
            btr_insert_on_non_leaf_level(io, index, level + 1, &mut node_ptr)
                .await?;
        }
    }
    cursor_delete_rec(io, cursor, index, &offsets).await?;
    let merged = btr_cur_compress_if_useful(io, cursor, index).await?;
    let buffers = level == 0 && !index.is_clust() && !index.is_ibuf();
    if !merged && buffers && io.page_zip(page).await?.1.is_some() {
        // A deletion takes room in the modification log. 1.0.6 leaves the
        // free bits as they are, and they can then promise too much.
        ibuf_update_free_bits_zip(io, page).await?;
    }
    Ok(merged)
}

// ---------------------------------------------------------------------------
// Update.

/// The outcome of an optimistic update that did not fail with an error.
#[derive(Debug, PartialEq, Eq)]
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
async fn btr_cur_update_alloc_zip<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    index: &IndexDef,
    length: usize,
    create: bool,
) -> Result<bool, DbErr> {
    debug_assert!(!index.is_ibuf());
    let clust = index.is_clust();
    let (leaf, avail, nonempty) = {
        let (p, z) = io.page_zip(page).await?;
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
    let compressed = frame_mut(io, page).await?.redo_zip(|p, z, r| {
        let z = z.ok_or(DbErr::Corruption)?;
        Ok::<_, DbErr>(page_zip_compress(z, p, index, Some(r)))
    })?;
    if !compressed {
        // Unable to compress the page.
        return Ok(false);
    }
    // The recompression may have taken space the free bits promise:
    // since it was only attempted because page_zip_available failed,
    // resetting them (in a separate mini-transaction) is safe.
    let avail = {
        let z = io.page_zip(page).await?.1.ok_or(DbErr::Corruption)?;
        page_zip_available(z, clust, length, create)
    };
    if !avail {
        if !clust && leaf {
            ibuf_reset_free_bits(io, page).await?;
        }
        return Ok(false);
    }
    Ok(true)
}

/// `btr_cur_upd_lock_and_undo`: the lock check and, for a clustered
/// index, the undo log record of an update. Returns the roll pointer.
async fn btr_cur_upd_lock_and_undo<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<RollPtr, DbErr> {
    rec_modify_check_and_lock(io, flags, cursor, index, thr).await?;
    if !index.is_clust() || flags & BTR_NO_UNDO_LOG_FLAG != 0 {
        return Ok(0);
    }
    let Some(t) = thr.as_deref_mut() else {
        return Ok(0);
    };
    let p = frame(io, cursor.page).await?;
    let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
    t.undo_modify(
        flags,
        index,
        Some(update),
        cmpl_info,
        p,
        cursor.rec,
        &offsets,
    )
    .await
}

/// The change of the page by [`btr_cur_update_in_place`], after its undo
/// record.
pub(crate) fn update_in_place_on(
    mp: &mut MtrPage<'_>,
    rec: usize,
    index: &IndexDef,
    update: &Upd,
    flags: usize,
    trx_id: Option<TrxId>,
    roll_ptr: RollPtr,
) -> Result<(), DbErr> {
    let (offsets, was_delete_marked) = mp.redo_zip(|p, z, r| {
        let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
        let mut log_flags = flags as u8;
        let sys = if flags & BTR_KEEP_SYS_FLAG == 0
            && index.is_clust()
            && let Some(trx_id) = trx_id
        {
            // The frame only: row_upd_rec_in_place writes the whole
            // record to the compressed page.
            row_upd_rec_sys_fields(
                p, None, rec, index, &offsets, trx_id, roll_ptr,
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
        row_upd_rec_in_place(p, z, rec, index, &offsets, update)?;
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
        Ok::<_, DbErr>((offsets, was_delete_marked))
    })?;
    if was_delete_marked && !rec_get_deleted_flag(mp.bytes(), rec, index.comp)
    {
        // The record owns its externally stored fields again.
        btr_cur_unmark_extern_fields(mp, index, rec, &offsets)?;
    }
    Ok(())
}

/// `btr_cur_update_in_place`: updates the record under the cursor in
/// place; no field may change its size. On a compressed page that has no
/// room for the change, nothing is done: `ZipOverflow`.
pub async fn btr_cur_update_in_place<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<UpdateResult, DbErr> {
    debug_assert!(!index.is_ibuf());
    let rec_size = {
        let p = frame(io, cursor.page).await?;
        page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?.size()
    };
    // Check that enough space is available on the compressed page.
    if !btr_cur_update_alloc_zip(io, cursor.page, index, rec_size, false)
        .await?
    {
        return Ok(UpdateResult::ZipOverflow);
    }
    let roll_ptr = btr_cur_upd_lock_and_undo(
        io, flags, cursor, index, update, cmpl_info, thr,
    )
    .await?;
    let trx_id = thr.as_deref().map(|t| t.trx_id());
    let mut mp = frame_mut(io, cursor.page).await?;
    let zip = mp.zip().is_some();
    update_in_place_on(
        &mut mp, cursor.rec, index, update, flags, trx_id, roll_ptr,
    )?;
    if zip && !index.is_clust() && page_is_leaf(frame(io, cursor.page).await?)
    {
        // Update the free bits in the insert buffer.
        ibuf_update_free_bits_zip(io, cursor.page).await?;
    }
    debug_zip_validate(io, cursor.page).await;
    Ok(UpdateResult::Success)
}

/// The lock system's `lock_rec_store_on_page_infimum`.
async fn lock_store_on_infimum<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    if let Some(sys) = io.lock_sys() {
        let heap_no = page_rec_get_heap_no(frame(io, page).await?, rec);
        sys.rec_store_on_page_infimum(page_ref(io, page).await?, heap_no);
    }
    Ok(())
}

/// The lock system's `lock_rec_restore_from_page_infimum`.
async fn lock_restore_from_infimum<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
    donor: PageId,
) -> Result<(), DbErr> {
    if let Some(sys) = io.lock_sys() {
        let heap_no = page_rec_get_heap_no(frame(io, page).await?, rec);
        let (pref, dref) =
            (page_ref(io, page).await?, page_ref(io, donor).await?);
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
pub async fn btr_cur_optimistic_update<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<UpdateResult, DbErr> {
    debug_assert_eq!(io.page_latch(cursor.page), Some(PageLatch::X));
    debug_assert!(!index.is_ibuf());
    let page = cursor.page;
    let (offsets, mut new_entry) = {
        let p = frame(io, page).await?;
        let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
        if !row_upd_changes_field_size_or_external(index, &offsets, update) {
            return btr_cur_update_in_place(
                io, flags, cursor, index, update, cmpl_info, thr,
            )
            .await;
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
    debug_zip_validate(io, page).await;
    if !btr_cur_update_alloc_zip(io, page, index, new_rec_size, true).await? {
        return Ok(UpdateResult::ZipOverflow);
    }
    let max_ins = {
        let p = frame(io, page).await?;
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
        max_ins
    };
    let roll_ptr = btr_cur_upd_lock_and_undo(
        io, flags, cursor, index, update, cmpl_info, thr,
    )
    .await?;
    // Park the record's explicit locks on the infimum while the record
    // is deleted and inserted again.
    lock_store_on_infimum(io, page, cursor.rec).await?;
    cursor_delete_rec(io, cursor, index, &offsets).await?;
    cursor.rec = page_cur_move_to_prev(frame(io, page).await?, cursor.rec)?;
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
    let rec = btr_cur_insert_if_possible(io, cursor, index, &new_entry, 0)
        .await?
        .ok_or(DbErr::Corruption)?;
    if !index.is_clust() {
        let (leaf, zip) = {
            let (p, z) = io.page_zip(page).await?;
            (page_is_leaf(p), z.is_some())
        };
        if zip && leaf {
            // Update the free bits in the insert buffer.
            ibuf_update_free_bits_zip(io, page).await?;
        } else if leaf {
            // The record can be longer than before. (1.0.6 forgets this.)
            ibuf_update_free_bits_if_full(io, page, max_ins, None).await?;
        }
    }
    lock_restore_from_infimum(io, page, rec, page).await?;
    cursor.rec = rec;
    Ok(UpdateResult::Success)
}

/// `btr_cur_pess_upd_restore_supremum`: if a split made a new supremum
/// the predecessor of the updated record, the supremum must have exactly
/// the gap locks of the record.
async fn btr_cur_pess_upd_restore_supremum<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    let (first, prev_no, heap_no) = {
        let p = frame(io, page).await?;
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
        let (pref, dref) =
            (page_ref(io, prev).await?, page_ref(io, page).await?);
        sys.rec_reset_and_inherit_gap_locks(
            pref,
            crate::page::page0page::PAGE_HEAP_NO_SUPREMUM,
            dref,
            heap_no,
        );
    }
    Ok(())
}

/// The space was reserved, and a page that can't be read stops the engine by
/// itself ([`Mtr::get_x`](crate::mtr::mtr0mtr::Mtr::get_x)). So what is left is
/// a damaged tree, or a reservation that was too small.
fn stop_after_half_a_change<T, IO: BtrIo + ?Sized>(
    io: &IO,
    r: &Result<T, DbErr>,
) {
    if let Err(
        e @ (DbErr::Corruption | DbErr::OutOfFileSpace | DbErr::Error),
    ) = r
    {
        io.change_failed(e);
    }
}

/// What a change of a leaf puts on it, for [`pages_of_a_change`].
enum Change<'a> {
    /// A new record.
    Insert(&'a DTuple, usize),
    /// A new version of the cursor's record. The page may be split or merged.
    Update(&'a Upd),
    /// Nothing, but the page may be merged, and then the first keys of the
    /// pages above can change.
    Merge,
}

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
async fn pages_of_a_change<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
    change: Change<'_>,
) -> Result<u32, DbErr> {
    let n_uniq = index.n_unique_in_tree();
    let insert = matches!(change, Change::Insert(..));
    let len = |f: &DField| if f.len == UNIV_SQL_NULL { 0 } else { f.len };
    let mut page = cursor.page;
    // The records that a page gets, their size, and the longest new key.
    let mut n_new = usize::from(!matches!(change, Change::Merge));
    let (mut size, new_key) = match change {
        Change::Insert(entry, n_ext) => {
            let key = &entry.fields[..n_uniq];
            let key = key.iter().map(|f| len(f) + 2).sum();
            (rec_get_converted_size(index, entry, n_ext)?, key)
        }
        Change::Update(update) => {
            let p = frame(io, page).await?;
            let old = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
            let new = update.fields.iter().map(|f| len(&f.new_val));
            let new: usize = new.sum();
            (old.size() + new, 0)
        }
        Change::Merge => (0, 0),
    };
    let mut n_pages = 0;
    loop {
        let (key, level) = {
            let (p, z) = io.page_zip(page).await?;
            let empty = page_get_free_space_of_empty(p);
            // Longer records are stored externally.
            size = size.min(empty / 2);
            let level = page_get_level(p);
            let mut longest = 0;
            let mut longest_ptr = new_key + REC_NODE_PTR_SIZE + 16;
            let mut key = None;
            let mut rec = page_rec_get_next(p, page_get_infimum_rec(p))?;
            while page_rec_is_user_rec(rec) {
                let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
                longest = longest.max(offsets.size());
                let ptr_size =
                    max_node_ptr_size(index, &offsets, n_uniq, level);
                debug_assert!(
                    page_build_node_ptr(index, p, rec, 0, level)
                        .and_then(|t| rec_get_converted_size(index, &t, 0))?
                        <= ptr_size
                );
                longest_ptr = longest_ptr.max(ptr_size);
                if key.is_none() {
                    key = Some(page_build_node_ptr(index, p, rec, 0, level)?);
                }
                rec = page_rec_get_next(p, rec)?;
            }
            let is_root = page.page_no == index.page;
            if n_new > 0 {
                let half = page_get_data_size(p) / 2 + longest;
                // A root that was raised is split in the middle.
                let once =
                    is_root && z.is_none() && half + n_new * size <= empty;
                n_new = if once { 1 } else { 2 * n_new };
                n_pages += n_new + usize::from(is_root);
            }
            size = longest_ptr;
            match key {
                Some(key) if !is_root => (key, level),
                _ => return Ok(n_pages as u32),
            }
        };
        let mut father = BtrCur::for_index(index);
        btr_cur_search_to_nth_level(
            io,
            index,
            level + 1,
            &key,
            PAGE_CUR_LE,
            BTR_CONT_MODIFY_TREE,
            &mut father,
        )
        .await?;
        page = father.page;
        let n = n_new.max(1);
        let (p, z) = io.page_zip(page).await?;
        // An insert doesn't reorganize a page for little room.
        let mut room = page_get_max_insert_size_after_reorganize(p, n);
        if room < (n - 1) * size + BTR_CUR_PAGE_REORGANIZE_LIMIT {
            room = page_get_max_insert_size(p, n);
        }
        let has_room = room >= n * size
            && z.is_none_or(|z| page_zip_available(z, false, n * size, true));
        if has_room && insert {
            return Ok(n_pages as u32);
        }
        n_new = if has_room { 0 } else { n };
    }
}

/// Reserves space for a change of the cursor's leaf, before anything is
/// changed. 1.0.6 always takes two pages in a tablespace of fewer than 32, and
/// a split can fail there after its first page.
async fn reserve_for_a_change<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
    change: Change<'_>,
    n_extents: usize,
    alloc_type: AllocType,
) -> Result<(bool, u32), DbErr> {
    let mut n_pages = 2;
    // A split in steps takes its page before its first change.
    if io.index_latch(index.root_page_id()) == Some(true)
        && fsp_has_no_extents(io, index.space).await?
    {
        let n = pages_of_a_change(io, cursor, index, change).await?;
        n_pages = n_pages.max(n);
    }
    let n_extents = n_extents as u32;
    if let Some(segs) = index.segs.get() {
        let (inodes, hint) = ([segs.leaf, segs.top], cursor.page.page_no);
        fsp_note_segments(io, index.space, &inodes, hint, n_extents).await?;
    }
    fsp_reserve_free_extents_or_pages(
        io,
        index.space,
        n_extents,
        n_pages,
        alloc_type,
    )
    .await
}

/// `btr_cur_pessimistic_update`: updates the record under the cursor,
/// splitting the page if the new version does not fit. The ordering
/// fields must not change. The tree and the page (and on the leaf level
/// its siblings) must be X-latched. The cursor ends on the new record.
/// Fields that must be stored externally are returned in `big_rec`; the
/// caller writes them with `btr_store_big_rec_extern_fields`.
#[allow(clippy::too_many_arguments)]
pub async fn btr_cur_pessimistic_update<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    update: &Upd,
    cmpl_info: usize,
    thr: &mut Option<&mut dyn BtrTrx>,
    big_rec: &mut Option<BigRec>,
) -> Result<(), DbErr> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    *big_rec = None;
    debug_assert!(!index.is_ibuf());
    let optim = btr_cur_optimistic_update(
        io, flags, cursor, index, update, cmpl_info, thr,
    )
    .await?;
    if optim == UpdateResult::Success {
        return Ok(());
    }
    let roll_ptr = btr_cur_upd_lock_and_undo(
        io, flags, cursor, index, update, cmpl_info, thr,
    )
    .await?;
    let mut n_reserved = 0;
    let mut may_merge = true;
    if optim == UpdateResult::Underflow {
        // The levels above may need pages if this page is merged. If there
        // are none, it isn't.
        let change = Change::Merge;
        if pages_of_a_change(io, cursor, index, change).await? > 0 {
            let n_extents = cursor.tree_height / 32 + 1;
            let cleaning = AllocType::Cleaning;
            let change = Change::Merge;
            let (ok, n) = reserve_for_a_change(
                io, cursor, index, change, n_extents, cleaning,
            )
            .await?;
            if ok {
                n_reserved = n;
            }
            may_merge = ok;
        }
    } else {
        // 1.0.6 reserves nothing if only the compressed page is full, and has
        // deleted the record when the split finds no page. That case takes as
        // little as a deletion, so that the file hardly grows earlier.
        let zip_only = optim == UpdateResult::ZipOverflow;
        let n_extents = match zip_only {
            true => cursor.tree_height / 32 + 1,
            false => cursor.tree_height / 16 + 3,
        };
        let for_undo = flags & BTR_NO_UNDO_LOG_FLAG != 0;
        #[cfg(test)]
        let for_undo = for_undo && !is_planted(Plant::UndoWithoutReserve);
        let reserve = match for_undo || zip_only {
            true => AllocType::Cleaning,
            false => AllocType::Normal,
        };
        let (ok, n) = reserve_for_a_change(
            io,
            cursor,
            index,
            Change::Update(update),
            n_extents,
            reserve,
        )
        .await?;
        if !ok {
            return Err(DbErr::OutOfFileSpace);
        }
        n_reserved = n;
    }
    let r = pessimistic_update_low(
        io, flags, cursor, index, update, roll_ptr, optim, may_merge, thr,
        big_rec,
    )
    .await;
    stop_after_half_a_change(io, &r);
    if n_reserved > 0 {
        io.release_free_extents(index.space, n_reserved);
    }
    r
}

#[allow(clippy::too_many_arguments)]
async fn pessimistic_update_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    update: &Upd,
    roll_ptr: RollPtr,
    optim: UpdateResult,
    may_merge: bool,
    thr: &mut Option<&mut dyn BtrTrx>,
    big_rec: &mut Option<BigRec>,
) -> Result<(), DbErr> {
    let page = cursor.page;
    let (offsets, mut new_entry, mut n_ext) = {
        let p = frame(io, page).await?;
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
    if flags & BTR_NO_UNDO_LOG_FLAG != 0 && offsets.any_extern() {
        // A rollback of an update: free the externally stored fields
        // that got new values, unless inherited.
        let rb_ctx = thr.as_deref().map_or(RbCtx::Normal, |t| t.rb_ctx());
        btr_rec_free_updated_extern_fields(
            io, index, page, cursor.rec, &offsets, update, rb_ctx,
        )
        .await?;
    }
    // Remember which fields the new version stores externally.
    n_ext += btr_push_update_extern_fields(&mut new_entry, update)?;
    let (zip_size, leaf) = {
        let (p, z) = io.page_zip(page).await?;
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
            None => return Err(DbErr::TooBigRecord),
        }
    }
    lock_store_on_infimum(io, page, cursor.rec).await?;
    cursor_delete_rec(io, cursor, index, &offsets).await?;
    cursor.rec = page_cur_move_to_prev(frame(io, page).await?, cursor.rec)?;
    if let Some(rec) =
        btr_cur_insert_if_possible(io, cursor, index, &new_entry, n_ext)
            .await?
    {
        lock_restore_from_infimum(io, cursor.page, rec, page).await?;
        cursor.rec = rec;
        unmark_extern_if_not_deleted(io, cursor.page, rec, index).await?;
        // The free bits of an uncompressed page stay right: either it has
        // less than 512 bytes, and they are 0, or it is less than half full,
        // and they are 3.
        let mut c = cursor.clone();
        let compressed =
            may_merge && btr_cur_compress_if_useful(io, &mut c, index).await?;
        if zip_size != 0 && !index.is_clust() && leaf && !compressed {
            // Update the free bits in the insert buffer (1.0.6 also does
            // this when the page was merged away and freed).
            ibuf_update_free_bits_zip(io, page).await?;
        }
        *big_rec = big_rec_vec;
        return Ok(());
    }
    debug_assert_ne!(optim, UpdateResult::Underflow);
    // Out of space: reset the free bits.
    if !index.is_clust() && leaf {
        ibuf_reset_free_bits(io, page).await?;
    }
    let was_first = page_rec_is_infimum(cursor.rec);
    let mut dummy_big_rec = None;
    let rec = btr_cur_pessimistic_insert(
        io,
        BTR_NO_UNDO_LOG_FLAG | BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG,
        cursor,
        index,
        &mut new_entry,
        n_ext,
        &mut None,
        &mut dummy_big_rec,
    )
    .await?;
    if dummy_big_rec.is_some() {
        return Err(DbErr::Corruption);
    }
    if index.is_sec_or_ibuf()
        && let Some(trx_id) = trx_id
    {
        frame_mut(io, cursor.page)
            .await?
            .redo_zip(|p, z, r| page_update_max_trx_id_zip(p, z, trx_id, r));
    }
    unmark_extern_if_not_deleted(io, cursor.page, rec, index).await?;
    lock_restore_from_infimum(io, cursor.page, rec, page).await?;
    if !was_first {
        btr_cur_pess_upd_restore_supremum(io, cursor.page, rec).await?;
    }
    cursor.rec = rec;
    *big_rec = big_rec_vec;
    Ok(())
}

/// The new version of an updated record owns its externally stored
/// fields unless it is delete-marked.
async fn unmark_extern_if_not_deleted<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
    index: &IndexDef,
) -> Result<(), DbErr> {
    let mut p = frame_mut(io, page).await?;
    if !rec_get_deleted_flag(p.bytes(), rec, index.comp) {
        let offsets = page_rec_get_offsets(p.bytes(), rec, index, usize::MAX)?;
        if offsets.any_extern() {
            btr_cur_unmark_extern_fields(&mut p, index, rec, &offsets)?;
        }
    }
    Ok(())
}
