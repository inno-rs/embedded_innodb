//! The page numbers for the read-ahead of scans (not in 1.0.6): which leaves
//! come after a key, read from the level above them.

#[cfg(all(test, innodb_shuttle))]
use crate::{
    btr::btr0blink_shuttle_tests::LEAVES_HOLD_BOTH,
    tests::test0shuttle::bug_is_planted,
};
use crate::{
    btr::{
        btr0blink::btr_search_goes_right,
        btr0btr::{
            btr_node_ptr_get_child_page_no, btr_page_get_next,
            btr_page_get_prev, frame, seg_leaf,
        },
        btr0io::{BtrIo, PageLatch},
    },
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    fsp::fsp0fsp::{fseg_header_at, fseg_n_reserved_pages_low},
    innodb::innodb0types::{DbErr, PageId, PageNo},
    page::{
        page0cur::{MatchCache, PAGE_CUR_LE, page_cur_search_with_key},
        page0key::page_rec_get_offsets,
        page0page::{
            page_get_index_id, page_get_infimum_rec, page_get_level,
            page_get_supremum_rec, page_is_comp, page_rec_get_next,
            page_rec_get_prev, page_rec_is_user_rec,
        },
    },
    rem::{rem0cmp::TupleKey, rem0types::IndexDef},
};

/// How many pages to the right of a link to the left are looked at.
const MAX_SPLITS: usize = 16;

/// How many leaves the index has. Good for an estimate only, like
/// [`btr_leaves_from`], with the same rules for `io`.
pub(crate) async fn btr_n_leaves<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
) -> Result<usize, DbErr> {
    let (space, root) = (index.space, index.root_page_id());
    io.lock_index(index, false).await?;
    latch(io, index, root, None).await?;
    let header = fseg_header_at(io, space, seg_leaf(root.page_no)).await?;
    let inode = header.inode_addr();
    inode.slot()?;
    // A change of the tree can hold the inode and want the root.
    io.release_page(root);
    let page = PageId { space_id: space, page_no: inode.page_no };
    io.latch_page(page, PageLatch::S).await?;
    let (_, used) = fseg_n_reserved_pages_low(io, space, inode).await?;
    Ok(used as usize)
}

/// Up to `n` leaves after (`up`) or before the leaf of `key`, in the order of
/// a scan. `io` must hold nothing, and keeps the latch of the index.
///
/// They are only good for a hint. In the prefix format, the level above may
/// not know a new leaf yet. And the index can be dropped meanwhile, so the
/// pages are checked for its id: a freed page keeps it, but not one that is
/// used again.
pub(crate) async fn btr_leaves_from<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    key: &DTuple,
    up: bool,
    n: usize,
) -> Result<Vec<PageNo>, DbErr> {
    let mut leaves = Vec::new();
    let Some((mut page, mut rec)) = father_of(io, index, key).await? else {
        return Ok(leaves);
    };
    let id = |page_no| PageId { space_id: index.space, page_no };
    loop {
        let p = frame(io, page).await?;
        loop {
            rec = if up {
                page_rec_get_next(p, rec)?
            } else {
                page_rec_get_prev(p, rec)?
            };
            if !page_rec_is_user_rec(rec) {
                break;
            }
            leaves.push(child(p, index, rec)?);
            if leaves.len() == n {
                return Ok(leaves);
            }
        }
        let side =
            if up { btr_page_get_next(p) } else { btr_page_get_prev(p) };
        if side == FILL_NULL {
            return Ok(leaves);
        }
        // Pages are latched from left to right, so never both. The page can be
        // freed in between (see `btr0merge`).
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(LEAVES_HOLD_BOTH) {
            latch(io, index, id(side), Some(1)).await?;
        }
        io.release_page(page);
        let from = page.page_no;
        page = id(side);
        latch(io, index, page, Some(1)).await?;
        // In the prefix format, the link to the left can lead too far, because
        // a split doesn't change it in the page to its right.
        for _ in 0..MAX_SPLITS {
            let next = btr_page_get_next(frame(io, page).await?);
            if up || next == from || next == FILL_NULL {
                break;
            }
            io.release_page(page);
            page = id(next);
            latch(io, index, page, Some(1)).await?;
        }
        let p = frame(io, page).await?;
        rec = if up {
            page_get_infimum_rec(p)
        } else {
            page_get_supremum_rec(p)
        };
    }
}

/// The leaf of `key`, or `None` if the tree has only one page. As good as those
/// of [`btr_leaves_from`]. `io` must hold nothing, and keeps latches.
pub(crate) async fn btr_leaf_of<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    key: &DTuple,
) -> Result<Option<PageNo>, DbErr> {
    let Some((page, rec)) = father_of(io, index, key).await? else {
        return Ok(None);
    };
    child(frame(io, page).await?, index, rec).map(Some)
}

/// The page above the leaf of `key`, which stays latched, and the node pointer
/// to that leaf. `None`: the tree has only one page.
///
/// No other page is latched while it waits for one, because that one may have
/// to be read. In between, it can be freed and used again. [`latch`] refuses
/// it if it belongs to another index or level now. If it only has other keys,
/// the leaf is a wrong one, or there is none for a key below them. Both are
/// good enough for a hint.
async fn father_of<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    key: &DTuple,
) -> Result<Option<(PageId, usize)>, DbErr> {
    let root = index.root_page_id();
    io.lock_index(index, false).await?;
    let search_key = TupleKey::new(index, key)?;
    let (mut page, mut level) = (root, None);
    loop {
        latch(io, index, page, level).await?;
        let p = frame(io, page).await?;
        let h = page_get_level(p);
        if h == 0 {
            return Ok(None);
        }
        let mut m = MatchCache::default();
        let (mode, k) = (PAGE_CUR_LE, search_key.as_ref());
        let rec = page_cur_search_with_key(p, index, key, k, mode, &mut m)?;
        let right = btr_search_goes_right(p, index, key, mode, rec, &mut m)?;
        let (page_no, l) = match right {
            Some(right) => (right, h),
            None if h == 1 => return Ok(Some((page, rec))),
            None => (child(p, index, rec)?, h - 1),
        };
        io.release_page(page);
        (page, level) = (PageId { page_no, ..page }, Some(l));
    }
}

/// Latches `page`, if it is still one of `index`, on `level` if that is known.
async fn latch<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    level: Option<usize>,
) -> Result<(), DbErr> {
    io.latch_page(page, PageLatch::S).await?;
    let p = frame(io, page).await?;
    if page_get_index_id(p) != index.id
        || page_is_comp(p) != index.comp
        || level.is_some_and(|l| l != page_get_level(p))
    {
        return Err(DbErr::Corruption);
    }
    Ok(())
}

/// The page that the node pointer `rec` leads to.
fn child(p: &[u8], index: &IndexDef, rec: usize) -> Result<PageNo, DbErr> {
    let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
    btr_node_ptr_get_child_page_no(p, rec, &offsets)
}
