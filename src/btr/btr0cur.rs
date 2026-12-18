//! The B-tree cursor (`btr/btr0cur.c`): descending the tree, and
//! inserting records.
//!
//! A [`BtrCur`] is the page cursor (page id and record offset) plus the
//! match counts of the last search. The functions take the index
//! descriptor and the [`BtrIo`] explicitly.

use crate::{
    btr::{
        btr0btr::{
            btr_node_ptr_get_child_page_no, btr_page_get_next,
            btr_page_get_prev, btr_page_get_split_rec_to_left,
            btr_page_get_split_rec_to_right, btr_page_reorganize,
            btr_page_split_and_insert, btr_root_raise_and_insert, frame,
            frame_mut, page_ref,
        },
        btr0io::{BtrIo, PageLatch},
        btr0types::*,
    },
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    fsp::{fsp0fsp::fsp_reserve_free_extents, fsp0types::AllocType},
    innodb::innodb0types::{DbErr, PageId},
    page::{
        page0cur::{
            MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE,
            page_cur_search, page_cur_search_with_match,
            page_cur_tuple_insert,
        },
        page0page::{
            PAGE_DIR_SLOT_SIZE, page_get_infimum_rec, page_get_level,
            page_get_max_insert_size,
            page_get_max_insert_size_after_reorganize, page_get_n_recs,
            page_get_supremum_rec, page_is_comp, page_is_leaf,
            page_rec_get_heap_no, page_rec_get_next, page_rec_get_prev,
            page_rec_needs_ext,
        },
    },
    rem::{
        rem0rec::{rec_get_converted_size, rec_get_offsets},
        rem0types::IndexDef,
    },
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
pub trait BtrTrx {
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
    fn undo_insert(
        &mut self,
        flags: usize,
        index: &IndexDef,
        entry: &mut DTuple,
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

    fn undo_insert(
        &mut self,
        _: usize,
        _: &IndexDef,
        _: &mut DTuple,
    ) -> Result<(), DbErr> {
        Ok(())
    }
}

/// `btr_cur_latch_leaves`: latches the leaf `page_no` (and siblings) as
/// `latch_mode` requires.
pub fn btr_cur_latch_leaves<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let space = page.space_id;
    match latch_mode {
        BTR_SEARCH_LEAF | BTR_MODIFY_LEAF => {
            io.latch_page(page, PageLatch::from_rw(latch_mode))?;
        }
        BTR_MODIFY_TREE => {
            let left = btr_page_get_prev(frame(io, page)?);
            if left != FILL_NULL {
                let lp = PageId { space_id: space, page_no: left };
                io.latch_page(lp, PageLatch::X)?;
                if btr_page_get_next(frame(io, lp)?) != page.page_no {
                    return Err(DbErr::Corruption);
                }
            }
            io.latch_page(page, PageLatch::X)?;
            let right = btr_page_get_next(frame(io, page)?);
            if right != FILL_NULL {
                let rp = PageId { space_id: space, page_no: right };
                io.latch_page(rp, PageLatch::X)?;
                if btr_page_get_prev(frame(io, rp)?) != page.page_no {
                    return Err(DbErr::Corruption);
                }
            }
        }
        BTR_SEARCH_PREV | BTR_MODIFY_PREV => {
            let latch = if latch_mode == BTR_SEARCH_PREV {
                PageLatch::S
            } else {
                PageLatch::X
            };
            let left = btr_page_get_prev(frame(io, page)?);
            cursor.left_page = None;
            if left != FILL_NULL {
                let lp = PageId { space_id: space, page_no: left };
                io.latch_page(lp, latch)?;
                cursor.left_page = Some(lp);
                if btr_page_get_next(frame(io, lp)?) != page.page_no {
                    return Err(DbErr::Corruption);
                }
            }
            io.latch_page(page, latch)?;
        }
        BTR_NO_LATCHES => {}
        _ => return Err(DbErr::Error),
    }
    Ok(())
}

/// `btr_cur_search_to_nth_level`: positions `cursor` on `level` of the
/// tree by `tuple` and `mode` (`PAGE_CUR_L`, ...; inserts use
/// `PAGE_CUR_LE`). On the levels above the target the search mode is
/// mapped so the descent ends in the right child: `GE` searches with `L`
/// and `G` with `LE`. `latch_mode` is `BTR_SEARCH_LEAF`, ... possibly
/// OR-ed with `BTR_INSERT` / `BTR_ESTIMATE` / `BTR_IGNORE_SEC_UNIQUE`.
pub fn btr_cur_search_to_nth_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    tuple: &DTuple,
    mode: usize,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let latch_mode =
        latch_mode & !(BTR_INSERT | BTR_ESTIMATE | BTR_IGNORE_SEC_UNIQUE);
    debug_assert!(level == 0 || mode == PAGE_CUR_LE);
    cursor.up_match = MATCH_UNDEFINED;
    cursor.low_match = MATCH_UNDEFINED;
    cursor.flag = BtrCurFlag::Binary;
    cursor.left_page = None;

    let root = index.root_page_id();
    match latch_mode {
        BTR_MODIFY_TREE => io.lock_index(root, true),
        BTR_CONT_MODIFY_TREE => {
            debug_assert_eq!(io.index_latch(root), Some(true));
        }
        _ => io.lock_index(root, false),
    }

    let mut page_mode = match mode {
        PAGE_CUR_GE => PAGE_CUR_L,
        PAGE_CUR_G => PAGE_CUR_LE,
        PAGE_CUR_L | PAGE_CUR_LE => mode,
        _ => return Err(DbErr::Error),
    };
    let mut m = MatchCache::default();
    let mut page_no = index.page;
    let mut height: Option<usize> = None;
    loop {
        let page = PageId { space_id: index.space, page_no };
        let leaf_latch =
            matches!(height, Some(0)) && latch_mode <= BTR_MODIFY_LEAF;
        io.latch_page(
            page,
            if leaf_latch {
                PageLatch::from_rw(latch_mode)
            } else {
                PageLatch::Fix
            },
        )?;
        let p = frame(io, page)?;
        if page_is_comp(p) != index.comp {
            return Err(DbErr::Corruption);
        }
        let h = match height {
            Some(h) => h,
            None => {
                let h = page_get_level(p);
                cursor.tree_height = h + 1;
                h
            }
        };
        if page_get_level(p) != h {
            return Err(DbErr::Corruption);
        }
        if h == 0 {
            if !leaf_latch {
                btr_cur_latch_leaves(io, page, latch_mode, cursor)?;
            }
            if latch_mode != BTR_MODIFY_TREE
                && latch_mode != BTR_CONT_MODIFY_TREE
            {
                io.release_index(root);
            }
            page_mode = mode;
        }
        let p = frame(io, page)?;
        let rec =
            page_cur_search_with_match(p, index, tuple, page_mode, &mut m)?;
        cursor.page = page;
        cursor.rec = rec;
        if level == h {
            if level > 0 {
                io.latch_page(page, PageLatch::X)?;
            }
            break;
        }
        if h < level {
            return Err(DbErr::Corruption);
        }
        height = Some(h - 1);
        let offsets = rec_get_offsets(p, rec, index, usize::MAX)?;
        page_no = btr_node_ptr_get_child_page_no(p, rec, &offsets)?;
    }
    if level == 0 {
        cursor.low_match = m.low_fields;
        cursor.low_bytes = m.low_bytes;
        cursor.up_match = m.up_fields;
        cursor.up_bytes = m.up_bytes;
    }
    Ok(())
}

/// `btr_cur_open_at_index_side`: positions `cursor` before the first
/// (`from_left`) or after the last record of the index.
pub fn btr_cur_open_at_index_side<IO: BtrIo + ?Sized>(
    io: &mut IO,
    from_left: bool,
    index: &IndexDef,
    latch_mode: usize,
    cursor: &mut BtrCur,
) -> Result<(), DbErr> {
    let latch_mode = latch_mode & !BTR_ESTIMATE;
    let root = index.root_page_id();
    if latch_mode == BTR_MODIFY_TREE {
        io.lock_index(root, true);
    } else {
        io.lock_index(root, false);
    }
    cursor.left_page = None;
    let mut page_no = index.page;
    let mut height: Option<usize> = None;
    loop {
        let page = PageId { space_id: index.space, page_no };
        io.latch_page(page, PageLatch::Fix)?;
        let h = match height {
            Some(h) => h,
            None => {
                let h = page_get_level(frame(io, page)?);
                cursor.tree_height = h + 1;
                h
            }
        };
        if h == 0 {
            btr_cur_latch_leaves(io, page, latch_mode, cursor)?;
            if latch_mode != BTR_MODIFY_TREE
                && latch_mode != BTR_CONT_MODIFY_TREE
            {
                io.release_index(root);
            }
        }
        let p = frame(io, page)?;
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
        let offsets = rec_get_offsets(p, rec, index, usize::MAX)?;
        page_no = btr_node_ptr_get_child_page_no(p, rec, &offsets)?;
        height = Some(h - 1);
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
pub(crate) fn btr_cur_insert_if_possible<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<Option<usize>, DbErr> {
    let p = frame_mut(io, cursor.page)?;
    if let Some(rec) =
        page_cur_tuple_insert(p, cursor.rec, index, tuple, n_ext)?
    {
        return Ok(Some(rec));
    }
    if btr_page_reorganize(io, cursor.page, index)? {
        let p = frame_mut(io, cursor.page)?;
        cursor.rec = page_cur_search(p, index, tuple, PAGE_CUR_LE)?;
        return page_cur_tuple_insert(p, cursor.rec, index, tuple, n_ext);
    }
    Ok(None)
}

/// `btr_cur_ins_lock_and_undo`: checks the locks and writes the undo
/// log for an insert. Returns `inherit`.
fn btr_cur_ins_lock_and_undo<IO: BtrIo + ?Sized>(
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
        let p = frame(io, cursor.page)?;
        let next = page_rec_get_next(p, cursor.rec)?;
        let next_heap_no = page_rec_get_heap_no(p, next);
        let pref = page_ref(io, cursor.page)?;
        inherit =
            thr.insert_check_and_lock(flags, index, pref, next_heap_no)?;
    }
    if index.is_clust()
        && !index.is_ibuf()
        && flags & BTR_NO_UNDO_LOG_FLAG == 0
    {
        thr.undo_insert(flags, index, entry)?;
    }
    Ok(inherit)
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
pub fn btr_cur_optimistic_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: usize,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<InsertResult, DbErr> {
    debug_assert_eq!(io.page_latch(cursor.page), Some(PageLatch::X));
    let (max_size, leaf, n_recs, comp) = {
        let p = frame(io, cursor.page)?;
        (
            page_get_max_insert_size_after_reorganize(p, 1),
            page_is_leaf(p),
            page_get_n_recs(p),
            page_is_comp(p),
        )
    };
    let rec_size = rec_get_converted_size(index, entry, n_ext)?;
    if page_rec_needs_ext(rec_size, comp) {
        // TODO(btr-blob): dtuple_convert_big_rec and external storage.
        return Err(DbErr::TooBigRecord);
    }
    {
        let p = frame(io, cursor.page)?;
        if index.is_clust()
            && n_recs >= 2
            && leaf
            && BTR_SPACE_RESERVE + rec_size > max_size
            && (btr_page_get_split_rec_to_right(p, cursor.rec)?.is_some()
                || btr_page_get_split_rec_to_left(p, cursor.rec)?.is_some())
        {
            return Ok(InsertResult::Fail);
        }
        if (max_size < BTR_CUR_PAGE_REORGANIZE_LIMIT || max_size < rec_size)
            && n_recs > 1
            && page_get_max_insert_size(p, 1) < rec_size
        {
            return Ok(InsertResult::Fail);
        }
    }
    let inherit =
        btr_cur_ins_lock_and_undo(io, flags, cursor, index, entry, thr)?;
    let p = frame_mut(io, cursor.page)?;
    let rec = match page_cur_tuple_insert(p, cursor.rec, index, entry, n_ext)?
    {
        Some(rec) => rec,
        None => {
            if !btr_page_reorganize(io, cursor.page, index)? {
                return Err(DbErr::Corruption);
            }
            let p = frame_mut(io, cursor.page)?;
            cursor.rec = page_cur_search(p, index, entry, PAGE_CUR_LE)?;
            match page_cur_tuple_insert(p, cursor.rec, index, entry, n_ext)? {
                Some(rec) => rec,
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
        lock_update_insert(io, cursor.page, rec)?;
    }
    // TODO(ibuf): ibuf_update_free_bits_if_full for secondary leaves.
    let _ = PAGE_DIR_SLOT_SIZE;
    Ok(InsertResult::Inserted(rec))
}

/// `btr_cur_pessimistic_insert`: inserts `entry` after the cursor,
/// splitting the page (or raising the root) if needed. The tree and the
/// cursor page (with its siblings on the leaf level) must be X-latched,
/// as after a `BTR_MODIFY_TREE` search. Returns the inserted record,
/// which may be on another page than the cursor's: the cursor is left
/// on the predecessor of the record.
pub fn btr_cur_pessimistic_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    flags: usize,
    cursor: &mut BtrCur,
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: usize,
    thr: &mut Option<&mut dyn BtrTrx>,
) -> Result<usize, DbErr> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    cursor.flag = BtrCurFlag::Binary;
    if let InsertResult::Inserted(rec) =
        btr_cur_optimistic_insert(io, flags, cursor, index, entry, n_ext, thr)?
    {
        return Ok(rec);
    }
    btr_cur_ins_lock_and_undo(io, flags, cursor, index, entry, thr)?;
    let mut n_reserved = 0;
    if flags & BTR_NO_UNDO_LOG_FLAG == 0 {
        let n_extents = (cursor.tree_height / 16 + 3) as u32;
        let (ok, n) = fsp_reserve_free_extents(
            io,
            index.space,
            n_extents,
            AllocType::Normal,
        )?;
        if !ok {
            return Err(DbErr::OutOfFileSpace);
        }
        n_reserved = n;
    }
    let comp = index.comp;
    if page_rec_needs_ext(rec_get_converted_size(index, entry, n_ext)?, comp) {
        if n_reserved > 0 {
            io.release_free_extents(index.space, n_reserved);
        }
        return Err(DbErr::TooBigRecord);
    }
    let result = if cursor.page.page_no == index.page {
        btr_root_raise_and_insert(io, cursor, index, entry, n_ext)
    } else {
        btr_page_split_and_insert(io, cursor, index, entry, n_ext)
    };
    if n_reserved > 0 {
        io.release_free_extents(index.space, n_reserved);
    }
    let rec = result?;
    if flags & BTR_NO_LOCKING_FLAG == 0 {
        // The record is on the page the split left the cursor on.
        lock_update_insert(io, cursor.page, rec)?;
    }
    Ok(rec)
}
