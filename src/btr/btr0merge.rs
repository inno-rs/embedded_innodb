//! Merging pages in the prefix format ("Merging and shifting" in
//! docs/design/blink-split.md). In today's format, `btr_compress` and
//! `btr_discard_page` do this.
//!
//! The rule that everything here follows: a page never loses its first node
//! pointer while it exists. So the key where a page begins doesn't change,
//! except by a [`shift`], and the father has to be changed in one place
//! only. The price is that only neighbours with the same father are merged,
//! and that a leaf can stay empty for a while.
//!
//! There are two ways to get here. [`btr_merge_if_useful`] does everything in
//! the mini-transaction of its caller, who holds the index latch exclusively,
//! and has the leaf and both its neighbours latched (`BTR_MODIFY_TREE`).
//! [`btr_merge_in_steps`] begins with nothing latched and takes the index
//! latch shared. Each step latches the father, and then up to three of its
//! children from left to right. So it waits for everybody who has read the
//! number of a page that it frees: they hold the page they read it from until
//! they have latched the other one.
//!
//! The one exception is `btr_leaves_from`, which reads page numbers for the
//! read-ahead of scans. On the level above the leaves it lets go of a page
//! before it latches a neighbour, because it also goes to the left. A page may
//! be freed in between. That is safe: the list is only a hint, and nobody
//! follows it to a row. A freed page keeps its index id and its level, and if
//! it is another page by now, it either differs in them and the search stops,
//! or it gives a wrong hint. And as it holds no page while it waits, nobody can
//! wait for it.
//!
//! As a leaf may be empty, father pages are found with a key of the leaf and
//! not with its records.

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    btr::btr0blink_shuttle_tests, tests::test0shuttle::bug_is_planted,
};
use crate::{
    btr::{
        btr0blink::btr_search_father,
        btr0btr::*,
        btr0cur::{BtrCur, btr_cur_search_to_nth_level},
        btr0io::{BtrIo, PageLatch},
        btr0types::*,
    },
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    ibuf::ibuf0bitmap::{ibuf_reset_free_bits, ibuf_update_free_bits_if_full},
    innodb::innodb0types::{DbErr, PageId, PageNo, UNIV_PAGE_SIZE},
    page::{
        page0cur::{
            PAGE_CUR_LE, page_cur_delete_rec_logged,
            page_cur_insert_from_page_logged, page_cur_search,
            page_cur_tuple_insert_logged,
        },
        page0key::page_rec_get_offsets,
        page0page::*,
    },
    rem::{rem0rec::rec_convert_dtuple_to_owned, rem0types::IndexDef},
};

/// Two neighbours with the same father.
#[derive(Clone, Copy)]
struct Pair {
    left: PageId,
    right: PageId,
    /// The node pointer to `right` in the father, if it is there. (A split
    /// that isn't finished has not inserted it yet.)
    right_ptr: Option<usize>,
}

/// Whether a change that takes `loss` bytes from the leaf `p` is a good moment
/// to try a merge, if it doesn't empty the leaf. Two neighbours are merged if
/// they fill three quarters of a page together ([`merge`]). If both have lost
/// about the same, that is so when each fills 3/8. After a try in vain, the
/// next change hardly matters. So the next try is when another sixteenth of
/// the page is gone. If a neighbour has become smaller meanwhile, it has tried
/// itself.
pub(crate) fn btr_merge_worth_trying(p: &[u8], loss: usize) -> bool {
    const STEP: usize = UNIV_PAGE_SIZE / 16;
    let old = page_get_data_size(p);
    let new = old.saturating_sub(loss);
    new < 6 * STEP && new / STEP < old / STEP
}

/// Merges the leaf `page` with a neighbour if it has little data, then the
/// same with the pages above it. `key` is the node pointer for a row that
/// the leaf has or had. Returns whether the tree was changed; `page` may
/// then be freed.
pub(crate) async fn btr_merge_if_useful<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    mut page: PageId,
    key: &DTuple,
) -> Result<bool, DbErr> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let root = btr_root_block_get(io, index).await?;
    let mut changed = false;
    let mut level = 0;
    loop {
        if page == root {
            while lift(io, index).await? {
                changed = true;
            }
            return Ok(changed);
        }
        let small = page_get_data_size(frame(io, page).await?)
            < BTR_CUR_PAGE_COMPRESS_LIMIT;
        if !small || !merge_page(io, index, page, level, key).await? {
            return Ok(changed);
        }
        changed = true;
        level += 1;
        // Lifting may have made the tree lower than that.
        page = if page_get_level(frame(io, root).await?) <= level {
            root
        } else {
            search(io, index, level, key).await?.page
        };
    }
}

/// What [`merge_step`] has done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// A page was merged.
    Merged,
    /// A page above got a second child, or the tree is one level lower. The
    /// page below can be tried again.
    Changed,
    /// The page is an only child.
    OnlyChild,
    /// The root is on this level or below.
    IsRoot,
    Nothing,
}

/// Merges the leaf for `key` with a neighbour if it has little data, then the
/// same with the pages above it. This is [`btr_merge_if_useful`] without the
/// exclusive index latch: each merge, shift or lift is a mini-transaction of
/// its own. `io` must hold nothing. Others can change the tree in between, so
/// each step looks at it again, and gives up if there is nothing to do.
pub(crate) async fn btr_merge_in_steps<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    key: &DTuple,
) -> Result<(), DbErr> {
    // The page on `level` is to go. `at` is above it as long as there are
    // only children.
    let (mut level, mut at) = (0, 0);
    // More than a merge on each level needs. If others undo our work again and
    // again, a later delete will go on.
    for _ in 0..50 {
        let step = merge_step(io, index, level, at, key).await;
        io.commit_after(&step).await?;
        let step = match step? {
            Step::IsRoot => {
                io.lock_index(index.root_page_id(), false).await?;
                let lifted = lift(io, index).await;
                io.commit_after(&lifted).await?;
                if lifted? { Step::Changed } else { Step::Nothing }
            }
            step => step,
        };
        (level, at) = match step {
            Step::Merged if at == level => (level + 1, level + 1),
            Step::Merged | Step::Changed => (level, level),
            Step::OnlyChild => (level, at + 1),
            Step::IsRoot | Step::Nothing => return Ok(()),
        };
    }
    Ok(())
}

/// One step for the page on level `at` that `key` belongs to: merges it with
/// a neighbour, or, if it is above `level`, shifts a node pointer to it.
async fn merge_step<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    at: usize,
    key: &DTuple,
) -> Result<Step, DbErr> {
    let Some(father) = btr_search_father(io, index, at, key).await? else {
        return Ok(Step::IsRoot);
    };
    let id = |page_no| PageId { space_id: index.space, page_no };
    let (before, page) = {
        let p = frame(io, father.page).await?;
        (
            btr_child_before(p, father.rec, index)?.map(id),
            id(child_no(p, father.rec, index)?),
        )
    };
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(btr0blink_shuttle_tests::MERGE_LATCHES_FATHER_LAST) {
        io.release_page(father.page);
        io.latch_page(page, PageLatch::X).await?;
        for _ in 0..20 {
            crate::ut::ut0sync::yield_now().await;
        }
        io.latch_page(father.page, PageLatch::X).await?;
    }
    // From left to right, like everybody else.
    if let Some(before) = before {
        io.latch_page(before, PageLatch::X).await?;
    }
    io.latch_page(page, PageLatch::X).await?;
    if at == level
        && page_get_data_size(frame(io, page).await?)
            >= BTR_CUR_PAGE_COMPRESS_LIMIT
    {
        return Ok(Step::Nothing);
    }
    let (only, pairs) = pairs(io, index, &father, page).await?;
    if only {
        if father.page.page_no != index.page {
            return Ok(Step::OnlyChild);
        }
        let lifted = lift(io, index).await?;
        return Ok(if lifted { Step::Changed } else { Step::Nothing });
    }
    for &pair in &pairs {
        if merge(io, index, father.page, pair).await? {
            return Ok(Step::Merged);
        }
    }
    if at > level {
        for &pair in &pairs {
            if shift(io, index, father.page, pair, page).await? {
                return Ok(Step::Changed);
            }
        }
    }
    Ok(Step::Nothing)
}

/// The last record on `level` that isn't above `key`.
async fn search<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    key: &DTuple,
) -> Result<BtrCur, DbErr> {
    let mut cursor = BtrCur::for_index(index);
    btr_cur_search_to_nth_level(
        io,
        index,
        level,
        key,
        PAGE_CUR_LE,
        BTR_CONT_MODIFY_TREE,
        &mut cursor,
    )
    .await?;
    Ok(cursor)
}

/// Merges `page` on `level`, which isn't the root, with a neighbour. If it
/// is an only child, the page above it gets another one first. Returns
/// `false` if nothing could be done with `page` itself.
async fn merge_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    level: usize,
    key: &DTuple,
) -> Result<bool, DbErr> {
    loop {
        // Go up to the topmost only child. Its father has another child.
        let (mut child, mut at) = (page, level);
        let (father, pairs) = loop {
            let father = search(io, index, at + 1, key).await?;
            let (only, pairs) = pairs(io, index, &father, child).await?;
            if !only {
                break (father.page, pairs);
            }
            if father.page.page_no == index.page {
                if !lift(io, index).await? {
                    return Ok(false);
                }
                if at == level {
                    return Ok(true);
                }
                // The tree is one level lower. Begin again.
                (child, at) = (page, level);
                continue;
            }
            (child, at) = (father.page, at + 1);
        };
        let mut done = false;
        for &pair in &pairs {
            if merge(io, index, father, pair).await? {
                done = true;
                break;
            }
        }
        if at == level {
            return Ok(done);
        }
        for &pair in &pairs {
            done = done || shift(io, index, father, pair, child).await?;
        }
        if !done {
            return Ok(false);
        }
    }
}

/// The pairs that `page` makes with its neighbours, the left one first.
/// `father` is on the last node pointer that isn't above the key of `page`.
/// Also whether `page` is an only child: the limits say so, because a node
/// pointer can be missing.
async fn pairs<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    father: &BtrCur,
    page: PageId,
) -> Result<(bool, Vec<Pair>), DbErr> {
    let id = |page_no| PageId { space_id: index.space, page_no };
    let (child, before, after, father_limit) = {
        let p = frame(io, father.page).await?;
        let after = page_rec_get_next(p, father.rec)?;
        let after = match page_rec_is_supremum(after) {
            true => None,
            false => Some((after, child_no(p, after, index)?)),
        };
        (
            child_no(p, father.rec, index)?,
            btr_child_before(p, father.rec, index)?,
            after,
            limit(p),
        )
    };
    let (next, own_limit) = {
        let p = frame(io, page).await?;
        (btr_page_get_next(p), limit(p))
    };
    let mut pairs = Vec::new();
    let has_ptr = child == page.page_no;
    // Without a node pointer to `page`, the one found leads to a page left
    // of it.
    let left = if has_ptr { before } else { Some(child) };
    if let Some(left) = left.map(id) {
        // Pages are latched from left to right, so it must be latched
        // already. Only with the exclusive index latch, nobody waits for an
        // inner page. A left leaf isn't latched if there is a page without a
        // node pointer in between.
        let leaf = page_is_leaf(frame(io, page).await?);
        let exclusive = io.index_latch(index.root_page_id()) == Some(true);
        if !leaf && exclusive {
            io.latch_page(left, PageLatch::X).await?;
        }
        if io.page_latch(left) == Some(PageLatch::X)
            && btr_page_get_next(frame(io, left).await?) == page.page_no
        {
            let right_ptr = has_ptr.then_some(father.rec);
            pairs.push(Pair { left, right: page, right_ptr });
        }
    }
    let last = own_limit == father_limit;
    if !last {
        let right = id(next);
        io.latch_page(right, PageLatch::X).await?;
        let right_ptr =
            after.filter(|&(_, child)| child == next).map(|(rec, _)| rec);
        pairs.push(Pair { left: page, right, right_ptr });
    }
    Ok((left.is_none() && last, pairs))
}

/// The bytes of the high key, or nothing on the last page of a level.
fn limit(p: &[u8]) -> Vec<u8> {
    page_get_high_key(p).map_or(vec![], |k| k.bytes.to_vec())
}

fn child_no(p: &[u8], rec: usize, index: &IndexDef) -> Result<PageNo, DbErr> {
    let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
    btr_node_ptr_get_child_page_no(p, rec, &offsets)
}

/// The space that `data` bytes in `n_recs` records need on a page like `p`
/// with a high key of `high_key` bytes, and the space that there is.
fn need_and_room(
    p: &[u8],
    data: usize,
    n_recs: usize,
    high_key: usize,
) -> (usize, usize) {
    (
        data + page_dir_calc_reserved_space(p, n_recs) + high_key,
        page_get_space_without_limits(p),
    )
}

/// Moves the records of the right page to the left one and frees it. Does
/// nothing and returns `false` if they don't fit, or if they would leave so
/// little room that the page would soon be split again.
async fn merge<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    father: PageId,
    Pair { left, right, right_ptr }: Pair,
) -> Result<bool, DbErr> {
    let r = frame(io, right).await?.to_vec();
    let (n_recs, size) = (page_get_n_recs(&r), page_get_whole_data_size(&r));
    let high_key = page_get_high_key(&r);
    let flags = PageTail::of(&r).flags;
    #[cfg(all(test, innodb_shuttle))]
    let flags = match bug_is_planted(btr0blink_shuttle_tests::MERGE_LOSES_FLAG)
    {
        true => 0,
        false => flags,
    };
    let low = page_get_low_key(frame(io, left).await?);
    // With both ranges, the page can leave out less of each key.
    let left_out = limits_left_out(&low, high_key.map_or(&[], |k| k.bytes));
    #[cfg(test)]
    let left_out = match is_planted(Plant::MergeCountsOldLength) {
        true => page_get_n_left_out(&r),
        false => left_out,
    };
    let max_ins = {
        let l = frame(io, left).await?;
        let all = page_get_n_recs(l) + n_recs;
        let (need, room) = need_and_room(
            l,
            page_get_whole_data_size(l) + size - all * left_out,
            all,
            high_key.map_or(0, |k| k.bytes.len()),
        );
        let one_is_empty = n_recs == 0 || page_get_n_recs(l) == 0;
        if need > if one_is_empty { room } else { room / 4 * 3 } {
            return Ok(false);
        }
        page_get_max_insert_size_after_reorganize(l, 1)
    };

    // The left page takes over the whole range of the right one. The page
    // after that keeps its low key.
    #[cfg(test)]
    let skip = is_planted(Plant::MergeLeavesHighKey);
    #[cfg(not(test))]
    let skip = false;
    let coming = (size, n_recs);
    if !skip
        && !btr_set_limits(io, index, left, low, high_key, flags, coming)
            .await?
    {
        return Ok(false);
    }
    let size = size - n_recs * left_out;
    if page_get_max_insert_size(frame(io, left).await?, n_recs) < size {
        btr_page_reorganize(io, left, index).await?;
    }
    let copied = frame_mut(io, left)
        .await?
        .redo(|p, redo| {
            let end = page_get_supremum_rec(&r);
            page_copy_rec_list_start(p, None, &r, end, index, redo)
        })?
        .ok_or(DbErr::Corruption)?;
    // A cursor that stored its position behind the last record would
    // otherwise pass over the rows that came.
    io.modify_clock_inc(left);
    let next = btr_page_get_next(&r);
    btr_page_set_next(&mut frame_mut(io, left).await?, next);
    // The link back of the page after that now leads to a page that is free.
    // In this format, nobody follows it (btr0blink.rs).
    if let Some(rec) = right_ptr {
        delete_rec(io, index, father, rec).await?;
    }

    lock_move_copied(io, left, right, &copied, false).await?;
    if let Some(sys) = io.lock_sys() {
        let l = frame(io, left).await?;
        let first = page_rec_get_next(l, copied.ret)?;
        let first = (!page_rec_is_supremum(first))
            .then(|| page_rec_get_heap_no(l, first));
        let (lref, rref) =
            (page_ref(io, left).await?, page_ref(io, right).await?);
        sys.update_merge_left(lref, first, rref);
    }
    #[cfg(test)]
    let keep_bits = is_planted(Plant::MergeKeepsFreeBits);
    #[cfg(not(test))]
    let keep_bits = false;
    if !index.is_clust() && page_is_leaf(&r) {
        // In a mini-transaction of their own, like in `btr_compress`. That
        // is safe because they only go down. The insert buffer finds the
        // page of a row through the node pointers, so it must keep away
        // from a page if the pointer to its neighbour is missing.
        if flags & PAGE_UNFINISHED != 0 {
            ibuf_reset_free_bits(io, left).await?;
        } else if !keep_bits {
            ibuf_update_free_bits_if_full(io, left, max_ins, None).await?;
        }
    }
    debug_assert_eq!(page_validate(frame(io, left).await?, index), Ok(()));
    btr_page_free(io, index, right).await?;
    Ok(true)
}

/// Gives `child`, one of two inner pages, a node pointer of the other one,
/// so that the page below it isn't an only child any more. Then the right
/// page begins with another key, which becomes the high key of the left one
/// and the key of the pointer in the father. Does nothing and returns
/// `false` if there is no room for that key.
async fn shift<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    father: PageId,
    Pair { left, right, right_ptr }: Pair,
    child: PageId,
) -> Result<bool, DbErr> {
    let to_left = child == left;
    let (from, to) = if to_left { (right, left) } else { (left, right) };
    let l = frame(io, left).await?.to_vec();
    let r = frame(io, right).await?.to_vec();
    let src = if to_left { &r } else { &l };
    // An unfinished split is found by the key where the right page begins.
    let Some(right_ptr) = right_ptr.filter(|_| !page_is_unfinished(&l)) else {
        return Ok(false);
    };
    if page_get_n_recs(src) < 2 {
        return Ok(false);
    }
    // The pointer that moves, and the first one on the right page then.
    let (rec, first) = if to_left {
        let rec = page_rec_get_next(src, page_get_infimum_rec(src))?;
        (rec, page_rec_get_next(src, rec)?)
    } else {
        let rec = page_rec_get_prev(src, page_get_supremum_rec(src))?;
        (rec, rec)
    };
    let whole_size = |p: &[u8], rec: usize| {
        page_rec_get_offsets(p, rec, index, usize::MAX)
            .map(|o| o.size() + o.left_out())
    };
    let size = whole_size(src, rec)?;
    let level = page_get_level(src);
    let ptr = page_build_node_ptr(index, src, first, right.page_no, level)?;
    let (bytes, header) = btr_limit_of_node_ptr(index, &ptr)?;

    // Look for room on all three pages before the first change.
    // Each page can do without its low key, but what its records leave out
    // follows from both limits.
    let fits = |p: &[u8], low: &LowKey, high: &[u8], data, n_recs| {
        page_limits_fit(p, &low.without_room(high), high, data, n_recs)
    };
    let l_low = page_get_low_key(&l);
    let r_low = match page_is_truncated(&r) {
        true => LowKey { bytes: bytes.clone(), cut: false },
        false => LowKey::default(),
    };
    let (l_data, l_recs) = (page_get_whole_data_size(&l), page_get_n_recs(&l));
    let left_fits = if to_left {
        fits(&l, &l_low, &bytes, l_data + size, l_recs + 1)
    } else {
        fits(&l, &l_low, &bytes, l_data - size, l_recs - 1)
    };
    let right_fits = to_left || {
        let data = page_get_whole_data_size(&r) + size;
        fits(&r, &r_low, &limit(&r), data, page_get_n_recs(&r) + 1)
    };
    let father_fits = {
        let f = frame(io, father).await?;
        let old = whole_size(f, right_ptr)?;
        let new = rec_convert_dtuple_to_owned(index, &ptr, 0)?.0.len();
        let data = page_get_whole_data_size(f) - old + new;
        let low = page_get_low_key(f);
        page_limits_fit(f, &low, &limit(f), data, page_get_n_recs(f))
    };
    if !(left_fits && right_fits && father_fits) {
        return Ok(false);
    }

    delete_rec(io, index, from, rec).await?;
    // What will still come to the left page and to the right one.
    let (l_coming, r_coming) = match to_left {
        true => ((size, 1), (0, 0)),
        false => ((0, 0), (size, 1)),
    };
    let high = Some(HighKey { bytes: &bytes, header });
    if !btr_set_limits(io, index, left, l_low, high, 0, l_coming).await? {
        return Err(DbErr::Corruption);
    }
    #[cfg(test)]
    let skip = is_planted(Plant::ShiftKeepsLowKey);
    #[cfg(not(test))]
    let skip = false;
    if page_is_truncated(&r) && !skip {
        let (high, flags) = (page_get_high_key(&r), PageTail::of(&r).flags);
        if !btr_set_limits(io, index, right, r_low, high, flags, r_coming)
            .await?
        {
            return Err(DbErr::Corruption);
        }
    }
    for reorganized in [false, true] {
        if reorganized {
            btr_page_reorganize(io, to, index).await?;
        }
        let done = frame_mut(io, to).await?.redo(|p, redo| {
            let at = if to_left {
                page_rec_get_prev(p, page_get_supremum_rec(p))?
            } else {
                page_get_infimum_rec(p)
            };
            page_cur_insert_from_page_logged(p, at, index, src, rec, redo)
        })?;
        if done.is_some() {
            break;
        } else if reorganized {
            return Err(DbErr::Corruption);
        }
    }

    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(btr0blink_shuttle_tests::SHIFT_KEEPS_KEY) {
        return Ok(true);
    }
    // The pointer to the right page gets its new key.
    delete_rec(io, index, father, right_ptr).await?;
    for reorganized in [false, true] {
        if reorganized {
            btr_page_reorganize(io, father, index).await?;
        }
        let done = frame_mut(io, father).await?.redo(|p, redo| {
            let at = page_cur_search(p, index, &ptr, PAGE_CUR_LE)?;
            page_cur_tuple_insert_logged(p, at, index, &ptr, 0, redo)
        })?;
        if done.is_some() {
            break;
        } else if reorganized {
            return Err(DbErr::Corruption);
        }
    }
    for page in [left, right, father] {
        debug_assert_eq!(page_validate(frame(io, page).await?, index), Ok(()));
    }
    Ok(true)
}

/// If the root has only one child, and this is the only page on its level,
/// moves its records into the root and frees it. Returns whether it did.
async fn lift<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    let root = index.root_page_id();
    io.latch_page(root, PageLatch::X).await?;
    let child = {
        let p = frame(io, root).await?;
        if page_is_leaf(p) || page_get_n_recs(p) != 1 {
            return Ok(false);
        }
        let rec = page_rec_get_next(p, page_get_infimum_rec(p))?;
        PageId { page_no: child_no(p, rec, index)?, ..root }
    };
    io.latch_page(child, PageLatch::X).await?;
    let src = frame(io, child).await?.to_vec();
    if btr_page_get_next(&src) != FILL_NULL {
        // Its neighbour has no node pointer yet.
        return Ok(false);
    }
    btr_page_empty(io, root, index, page_get_level(&src)).await?;
    let copied = frame_mut(io, root)
        .await?
        .redo(|p, redo| {
            let start = page_get_infimum_rec(&src);
            page_copy_rec_list_end(p, None, &src, start, index, redo)
        })?
        .ok_or(DbErr::Corruption)?;
    lock_move_copied(io, root, child, &copied, true).await?;
    if let Some(sys) = io.lock_sys() {
        let (new, old) =
            (page_ref(io, root).await?, page_ref(io, child).await?);
        sys.update_copy_and_discard(new, old);
    }
    if !index.is_clust() {
        ibuf_reset_free_bits(io, root).await?;
    }
    debug_assert_eq!(page_validate(frame(io, root).await?, index), Ok(()));
    btr_page_free(io, index, child).await?;
    Ok(true)
}

/// Deletes the node pointer `rec` of `page`. Node pointers have no locks.
async fn delete_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    rec: usize,
) -> Result<(), DbErr> {
    frame_mut(io, page).await?.redo(|p, redo| {
        let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
        page_cur_delete_rec_logged(p, None, rec, index, &offsets, redo)
    })?;
    io.modify_clock_inc(page);
    Ok(())
}
