//! The B-link tree (docs/design/blink-split.md), for pages in the prefix
//! format.
//!
//! A split links the new page first and adds its node pointer in a
//! mini-transaction of its own ([`btr_blink_split`], [`btr_blink_finish`]).
//! Until then, the page to the left leads to it: its high key says which
//! keys belong further right. So a search compares its key with the high key
//! and goes right if it has to. Pages in the older formats have no high key,
//! and a search never goes right from them.
//!
//! All this happens under the shared index latch, so splits, searches and
//! scans run side by side. The latches on pages are taken from top to bottom
//! and from left to right, and those of the tablespace after them. Nobody
//! goes up while holding a page. A merge can come between the two steps of a
//! split ([`btr_merge_in_steps`]), so the second one looks for the pages
//! again. The index latch is kept until the split is finished. So whoever has
//! it exclusively only meets splits that were left behind by a crash or for
//! want of space. An insert that has to go right because of such a split
//! finishes it. It can't tell it from a split under way, but then it only
//! does the work of the other thread.
//!
//! [`btr_merge_in_steps`]: super::btr0merge::btr_merge_in_steps

use super::btr0order::{Beside, NewPage};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    btr::btr0blink_shuttle_tests, tests::test0shuttle::bug_is_planted,
};
use crate::{
    btr::{
        btr0btr::{btr_latch_bitmaps, btr_latch_space},
        btr0cur::{btr_cur_has_room, btr_cur_search_level},
    },
    mtr::mtr0stop::Stop,
};
use std::cmp::Ordering;

use crate::{
    btr::{
        btr0btr::{
            btr_limit_of_node_ptr, btr_node_ptr_get_child_page_no,
            btr_page_alloc, btr_page_create, btr_page_fit_split_rec,
            btr_page_get_next, btr_page_get_split_rec, btr_page_reorganize,
            btr_page_set_next, btr_page_set_prev, btr_page_tuple_insert,
            btr_root_raise, btr_set_high_key, btr_set_limits,
            btr_size_of_recs, debug_split_validate, first_user_heap_no, frame,
            frame_mut, key_field_ends, key_to_tuple, lock_move_copied,
            node_ptr_with_key, page_ref, split_update_free_bits,
        },
        btr0cur::{BtrCur, InsertResult, btr_cur_optimistic_insert},
        btr0io::{BtrIo, PageLatch},
        btr0types::{
            BTR_KEEP_SYS_FLAG, BTR_MODIFY_SPLIT, BTR_NO_LOCKING_FLAG,
            BTR_NO_UNDO_LOG_FLAG,
        },
    },
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    fsp::fsp0types::Direction,
    fut::fut0fut::waiting,
    ibuf::ibuf0bitmap::{
        ibuf_index_page_calc_free_page, ibuf_set_free_bits_low,
    },
    innodb::innodb0types::{DbErr, PageId, PageNo},
    page::{
        page0cur::{
            MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_LE, page_cur_search,
        },
        page0key::{page_rec_cmp, page_rec_get_offsets},
        page0page::{
            HighKey, LowKey, PAGE_UNFINISHED, page_copy_rec_list_end,
            page_delete_rec_list_end_logged, page_get_high_key,
            page_get_high_key_rec, page_get_level, page_get_low_key,
            page_get_n_left_out, page_get_n_recs, page_get_supremum_rec,
            page_get_whole_data_size, page_has_prefixes, page_is_leaf,
            page_is_salvaged, page_is_truncated, page_is_unfinished,
            page_rec_get_next, page_rec_is_supremum, page_rec_is_user_rec,
        },
    },
    rem::{
        rem0cmp::{TupleKey, cmp_dtuple_rec_with_match},
        rem0key::cmp_key,
        rem0rec::{
            REC_INFO_MIN_REC_FLAG, rec_copy_prefix_to_dtuple,
            rec_get_converted_size, rec_get_offsets,
        },
        rem0types::IndexDef,
    },
};

/// A split whose node pointer may be missing. It has no page numbers: both
/// pages may be split again before it is finished.
#[derive(Clone, Debug)]
pub struct UnfinishedSplit {
    /// The level of the page that was split.
    pub level: usize,
    /// Where the new page begins.
    pub key: DTuple,
}

/// The page to the right of `p` if a search for `tuple` has to go on there.
/// `rec` is where the search on `p` has ended, in the same `mode`. If the high
/// key was compared, `m` gets the match with it, which is what the node pointer
/// to the next page would have given: as that of the lower limit if the search
/// goes right, and otherwise as that of the upper one. An insert into a unique
/// index learns from it that the next page may begin with a duplicate.
///
/// `PAGE_CUR_LE` and `PAGE_CUR_G` go right if the key is equal to the high
/// key. `PAGE_CUR_L` and `PAGE_CUR_GE` look for the last record below the key,
/// so they don't.
pub(crate) fn btr_search_goes_right(
    p: &[u8],
    index: &IndexDef,
    tuple: &DTuple,
    mode: usize,
    rec: usize,
    m: &mut MatchCache,
) -> Result<Option<PageNo>, DbErr> {
    if !page_has_prefixes(p) {
        return Ok(None);
    }
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(btr0blink_shuttle_tests::NEVER_RIGHT) {
        return Ok(None);
    }
    let above = match mode {
        PAGE_CUR_G | PAGE_CUR_GE => rec,
        _ => page_rec_get_next(p, rec)?,
    };
    if !page_rec_is_supremum(above) {
        // The key is below a record of this page.
        return Ok(None);
    }
    if page_is_salvaged(p) {
        // The high key may be damaged.
        return Ok(None);
    }
    let (mut fields, mut bytes) = (0, 0);
    let cmp = cmp_with_high_key(p, index, tuple, &mut fields, &mut bytes)?;
    let Some(cmp) = cmp else { return Ok(None) };
    let right_on_equal = matches!(mode, PAGE_CUR_LE | PAGE_CUR_G);
    if cmp < 0 || cmp == 0 && !right_on_equal {
        (m.up_fields, m.up_bytes) = (fields, bytes);
        return Ok(None);
    }
    (m.low_fields, m.low_bytes) = (fields, bytes);
    match btr_page_get_next(p) {
        FILL_NULL => Err(DbErr::Corruption),
        next => Ok(Some(next)),
    }
}

/// Compares `tuple` with the high key of `p`, if there is one, and gives the
/// matched fields and bytes, like `cmp_dtuple_rec_with_match`.
fn cmp_with_high_key(
    p: &[u8],
    index: &IndexDef,
    tuple: &DTuple,
    fields: &mut usize,
    bytes: &mut usize,
) -> Result<Option<i32>, DbErr> {
    let Some(high) = page_get_high_key(p) else { return Ok(None) };
    let n = index.n_unique_in_tree();
    if !page_is_truncated(p) {
        // The high key ends where a node pointer has the child page number.
        let high = page_get_high_key_rec(p).ok_or(DbErr::Corruption)?;
        let offsets = rec_get_offsets(p, high, index, n)?;
        return Ok(Some(cmp_dtuple_rec_with_match(
            tuple, p, high, &offsets, fields, bytes,
        )));
    }
    if tuple.info_bits & REC_INFO_MIN_REC_FLAG as usize != 0 {
        return Ok(Some(-1));
    }
    let key = TupleKey::new(index, tuple)?.ok_or(DbErr::Corruption)?;
    let (order, matched) = cmp_key(key.bytes(), high.bytes);
    let mut cmp = order as i32;
    // A key that the limit begins with is only equal if its last field is
    // whole. Otherwise it is a prefix of a value, and below the limit.
    let complete = order != Ordering::Equal || {
        let ends = key_field_ends(index, high.bytes)?;
        ends[..tuple.n_fields_cmp.min(n)].last().unwrap_or(&0) == &matched
    };
    if !complete {
        cmp = -1;
    }
    (*fields, *bytes) = key.matched_fields(tuple, matched, complete);
    Ok(Some(cmp))
}

/// The high key of `p`: the lower limit of the next page.
pub(crate) fn btr_page_high_key(
    p: &[u8],
    index: &IndexDef,
) -> Result<DTuple, DbErr> {
    if page_is_truncated(p) {
        let high = page_get_high_key(p).ok_or(DbErr::Corruption)?;
        return key_to_tuple(index, high.bytes);
    }
    let high = page_get_high_key_rec(p).ok_or(DbErr::Corruption)?;
    rec_copy_prefix_to_dtuple(p, high, index, index.n_unique_in_tree())
}

/// The lower limit of `p` as a search key, if the page has stored all of it.
pub(crate) fn btr_page_low_key(
    p: &[u8],
    index: &IndexDef,
) -> Result<Option<DTuple>, DbErr> {
    let low = page_get_low_key(p);
    if low.cut || low.bytes.is_empty() {
        return Ok(None);
    }
    key_to_tuple(index, &low.bytes).map(Some)
}

/// The order in which [`btr_blink_split`] of `page`, with the frame `p`, takes
/// its pages.
pub(super) fn btr_blink_orders(
    index: &IndexDef,
    page: PageId,
    p: &[u8],
) -> Vec<Vec<NewPage>> {
    let is_leaf = page_is_leaf(p);
    let one = |beside, direction| NewPage { is_leaf, beside, direction };
    vec![if page.page_no == index.page {
        vec![
            one(Beside::Nothing, Direction::FspNoDir),
            one(Beside::New(0), Direction::FspUp),
        ]
    } else {
        vec![one(Beside::Old(page.page_no), Direction::FspUp)]
    }]
}

/// Splits the page of `cursor`, which is X-latched, and inserts `tuple`
/// after the cursor. A full root is raised first. The upper part goes to a
/// new page on the right, which only the page itself leads to until
/// [`btr_blink_finish`]. The page after that is not touched, so its link
/// back becomes inexact. Returns the inserted record; the cursor ends on the
/// one before it.
pub(crate) fn btr_blink_split<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<(usize, UnfinishedSplit), Stop> {
    if cursor.page.page_no == index.page {
        let was_half = io.has_half_change();
        btr_root_raise(io, cursor, index, tuple)?;
        // There may be no second page for the split.
        io.whole_after(was_half);
    }
    let page = cursor.page;
    debug_assert_eq!(io.page_latch(page), Some(PageLatch::X));
    let p = frame(io, page)?.to_vec();
    if !page_has_prefixes(&p) || page_get_n_recs(&p) == 0 {
        return Err(DbErr::Corruption.into());
    }
    let level = page_get_level(&p);
    let (_, wanted) = btr_page_get_split_rec(&p, cursor.rec, index, tuple)?;
    let (split_rec, node_ptr) =
        btr_page_fit_split_rec(&p, cursor.rec, wanted, index, tuple, n_ext)?;
    let high_key = btr_limit_of_node_ptr(index, &node_ptr)?;
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(btr0blink_shuttle_tests::ALLOC_LATCHES_ROOT) {
        io.try_latch(index.root_page_id(), PageLatch::X)?;
    }
    let new =
        btr_page_alloc(io, index, page.page_no + 1, Direction::FspUp, level)?
            .ok_or(DbErr::OutOfFileSpace)?;
    btr_page_create(io, new, index, level)?;

    // The first record of the upper part, and the first one that moves.
    let (insert_left, first_moved) = match split_rec {
        Some(rec) => {
            let offsets = page_rec_get_offsets(
                &p,
                rec,
                index,
                index.n_unique_in_tree(),
            )?;
            (page_rec_cmp(tuple, &p, rec, &offsets) < 0, rec)
        }
        None => (false, page_rec_get_next(&p, cursor.rec)?),
    };
    // The new page takes over what the page knew about the next one. That one
    // keeps its low key, because it is still the high key of the page before.
    let flags = if page_is_unfinished(&p) { PAGE_UNFINISHED } else { 0 };
    #[cfg(all(test, innodb_shuttle))]
    let flags = match bug_is_planted(btr0blink_shuttle_tests::FLAG_LOST) {
        true => 0,
        false => flags,
    };
    let low = LowKey { bytes: high_key.0.clone(), cut: false };
    #[cfg(test)]
    let low = match is_planted(Plant::SplitWithoutLowKey)
        || is_planted(Plant::LowKeyWhenFinished)
    {
        true => LowKey::default(),
        false => low,
    };
    let tuple_size = rec_get_converted_size(index, tuple, n_ext)?;
    let end = page_get_supremum_rec(&p);
    let mut coming = btr_size_of_recs(&p, first_moved, end, index)?;
    if !insert_left {
        coming = (coming.0 + tuple_size, coming.1 + 1);
    }
    let high = page_get_high_key(&p);
    if !btr_set_limits(io, index, new, low, high, flags, coming)? {
        return Err(DbErr::Corruption.into());
    }
    let copied = frame_mut(io, new)?
        .redo_zip(|np, z, r| {
            page_copy_rec_list_end(np, z, &p, first_moved, index, r)
        })?
        .ok_or(DbErr::Corruption)?;
    let moved = {
        let np = frame(io, new)?;
        let n = page_get_n_recs(np);
        // The new page can leave out more of its keys.
        (n, page_get_whole_data_size(np) - n * page_get_n_left_out(&p))
    };
    frame_mut(io, page)?.redo_zip(|p, z, r| {
        page_delete_rec_list_end_logged(
            p,
            z,
            first_moved,
            index,
            Some(moved),
            r,
        )
    })?;
    lock_move_copied(io, new, page, &copied, true)?;
    io.modify_clock_inc(page);
    if let Some(sys) = io.lock_sys() {
        let first = first_user_heap_no(io, new)?;
        sys.update_split_right(page_ref(io, new)?, page_ref(io, page)?, first);
    }

    let mut np = frame_mut(io, new)?;
    btr_page_set_prev(&mut np, page.page_no);
    btr_page_set_next(&mut np, btr_page_get_next(&p));
    btr_page_set_next(&mut frame_mut(io, page)?, new.page_no);
    let key = Some(HighKey { bytes: &high_key.0, header: high_key.1 });
    let (low, flags) = (page_get_low_key(&p), PAGE_UNFINISHED);
    let coming = if insert_left { (tuple_size, 1) } else { (0, 0) };
    if !btr_set_limits(io, index, page, low, key, flags, coming)? {
        return Err(DbErr::Corruption.into());
    }

    cursor.page = if insert_left { page } else { new };
    let mut inserted = None;
    for reorganized in [false, true] {
        if reorganized {
            btr_page_reorganize(io, cursor.page, index)?;
        }
        cursor.rec = page_cur_search(
            frame(io, cursor.page)?,
            index,
            tuple,
            PAGE_CUR_LE,
        )?;
        inserted = btr_page_tuple_insert(io, cursor, index, tuple, n_ext)?;
        if inserted.is_some() {
            break;
        }
    }
    let rec = inserted.ok_or(DbErr::Corruption)?;
    split_update_free_bits(io, index, level, page, new)?;
    debug_split_validate(io, page, new, index);
    let key = btr_page_high_key(frame(io, page)?, index)?;
    Ok((rec, UnfinishedSplit { level, key }))
}

/// The father of the page on `level` that `key` belongs to: a cursor on the
/// last node pointer that isn't above the key. The father is latched
/// exclusively, and no other page is. `None` if the root is on `level` or
/// below. Then some page may be latched shared, and there is nothing to do but
/// to commit.
pub(crate) fn btr_search_father<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    key: &DTuple,
) -> Result<Option<BtrCur>, Stop> {
    let mut father = BtrCur::for_index(index);
    let r = btr_cur_search_level(
        io,
        index,
        level + 1,
        key,
        PAGE_CUR_LE,
        BTR_MODIFY_SPLIT,
        &mut father,
    );
    // The search sets the height when it is on the root. The tree can become
    // lower at any time before that.
    if (1..=level + 1).contains(&father.tree_height) {
        return Ok(None);
    }
    r?;
    if !page_rec_is_user_rec(father.rec) {
        return Err(DbErr::Corruption.into());
    }
    Ok(Some(father))
}

/// Adds the missing node pointer of `split` and clears the flag, both in
/// this mini-transaction, which must hold no page yet. There is nothing to
/// do if somebody else has done it. If the father is full, it is split in the
/// same way, and that split is returned, to be finished next.
pub(crate) fn btr_blink_finish<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    split: &UnfinishedSplit,
) -> Result<Option<UnfinishedSplit>, Stop> {
    let UnfinishedSplit { level, key } = split;
    let Some(mut father) = btr_search_father(io, index, *level, key)? else {
        // The two pages were merged, and the tree became lower.
        return Ok(None);
    };
    let p = frame(io, father.page)?;
    let offsets = page_rec_get_offsets(p, father.rec, index, usize::MAX)?;
    let mut page_no = btr_node_ptr_get_child_page_no(p, father.rec, &offsets)?;
    #[cfg(all(test, innodb_shuttle))]
    let child = PageId { space_id: index.space, page_no };

    // From there to the page that ends at the key.
    let mut before = None;
    let left = loop {
        let page = PageId { space_id: index.space, page_no };
        io.try_latch(page, PageLatch::X)?;
        if let Some(before) = before.replace(page) {
            io.release_page(before);
        }
        let p = frame(io, page)?;
        if !page_has_prefixes(p) || page_get_level(p) != *level {
            return Err(DbErr::Corruption.into());
        }
        let cmp = cmp_with_high_key(p, index, key, &mut 0, &mut 0)?;
        let Some(cmp) = cmp else { return Ok(None) };
        match cmp {
            0 if page_is_unfinished(p) => break page,
            1.. => page_no = btr_page_get_next(p),
            // The page goes on behind the key if the node pointer is there.
            _ => return Ok(None),
        }
    };

    let p = frame(io, left)?.to_vec();
    let next = btr_page_get_next(&p);
    let mut node_ptr = node_ptr_with_key(&btr_page_high_key(&p, index)?, next);
    // What this step needs besides, before its first change.
    let size = rec_get_converted_size(index, &node_ptr, 0)?;
    let f = frame(io, father.page)?;
    if !btr_cur_has_room(f, index, father.rec, size)? {
        let orders = btr_blink_orders(index, father.page, f);
        btr_latch_space(io, index, None, &orders, &mut |_| Ok(()))?;
    }
    if !index.is_clust() && *level == 0 {
        btr_latch_bitmaps(io, index, [left])?;
    }
    let inserted = btr_cur_optimistic_insert(
        io,
        BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG | BTR_NO_UNDO_LOG_FLAG,
        &mut father,
        index,
        &mut node_ptr,
        0,
        &mut None,
        &mut None,
    )?;
    let father_split = match inserted {
        InsertResult::Inserted(_) => None,
        InsertResult::Fail => {
            let (_, split) =
                btr_blink_split(io, &mut father, index, &node_ptr, 0)?;
            Some(split)
        }
    };
    #[cfg(all(test, innodb_shuttle))]
    let (left, p) = if child != left
        && bug_is_planted(btr0blink_shuttle_tests::FLAG_OF_CHILD)
        // Waiting for it here would be another mistake.
        && io.try_latch(child, PageLatch::X).is_ok()
    {
        io.release_page(left);
        (child, frame(io, child)?.to_vec())
    } else {
        (left, p)
    };
    if !btr_set_high_key(io, index, left, page_get_high_key(&p), 0)? {
        return Err(DbErr::Corruption.into());
    }
    #[cfg(test)]
    if is_planted(Plant::LowKeyWhenFinished) {
        let right = PageId { space_id: index.space, page_no: next };
        io.try_latch(right, PageLatch::X)?;
        let r = frame(io, right)?.to_vec();
        let key = page_get_high_key(&p).map_or(vec![], |k| k.bytes.to_vec());
        let low = LowKey { bytes: key, cut: false };
        let flags = if page_is_unfinished(&r) { PAGE_UNFINISHED } else { 0 };
        let high = page_get_high_key(&r);
        btr_set_limits(io, index, right, low, high, flags, (0, 0))?;
    }
    if !index.is_clust() && *level == 0 {
        let free = ibuf_index_page_calc_free_page(io, left)?;
        ibuf_set_free_bits_low(io, left, free)?;
    }
    Ok(father_split)
}

/// Finishes `split`, and those of the pages above that it leads to. Before
/// each step it commits, and then holds nothing. The caller commits the last
/// step. Without
/// space for a new father, the split stays unfinished, and the tree is right
/// all the same.
pub(crate) async fn btr_blink_finish_all<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    split: UnfinishedSplit,
) -> Result<(), DbErr> {
    #[cfg(test)]
    if is_planted(Plant::SplitsLeftBehind) {
        return Ok(());
    }
    let mut unfinished = Some(split);
    while let Some(split) = unfinished {
        io.commit().await?;
        let step = |io: &mut IO| btr_blink_finish(io, index, &split);
        unfinished = match waiting(io, step).await {
            Err(DbErr::OutOfFileSpace) => None,
            r => r?,
        };
    }
    Ok(())
}
