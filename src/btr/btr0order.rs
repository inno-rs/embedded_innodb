//! What a split takes: the new pages of a split in steps, and whether the new
//! record fits on its half of the page.

use crate::{
    btr::btr0btr::{
        btr_page_get_split_rec_to_left, btr_page_get_split_rec_to_right,
    },
    fsp::fsp0types::Direction,
    innodb::innodb0types::{DbErr, PageNo},
    page::page0key::page_rec_get_sizes,
    page::page0page::{
        page_dir_calc_reserved_space, page_get_free_space_of_empty,
        page_get_infimum_rec, page_get_middle_rec, page_get_n_recs,
        page_get_supremum_rec, page_rec_get_next, page_rec_is_user_rec,
    },
    rem::rem0types::IndexDef,
};

/// Which page is split, so that the new one belongs beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Beside {
    /// None: the new page is for the records of the root.
    Nothing,
    Old(PageNo),
    /// The page of that allocation in the order.
    New(usize),
}

/// One allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NewPage {
    /// Whether it is from the segment of the leaves.
    pub(super) is_leaf: bool,
    pub(super) beside: Beside,
    pub(super) direction: Direction,
}

/// Whether a record of `size` bytes behind `rec` fits on its half when `p`, a
/// page without prefixes, is split.
pub(super) fn fits_on_its_half(
    p: &[u8],
    index: &IndexDef,
    rec: usize,
    size: usize,
) -> Result<bool, DbErr> {
    let split_rec = match btr_page_get_split_rec_to_right(p, rec)? {
        Some(s) => s,
        None => match btr_page_get_split_rec_to_left(p, rec)? {
            Some(s) => s,
            // The record goes alone to the new page, or before the only one.
            None if page_get_n_recs(p) == 1 => return Ok(false),
            None => Some(page_get_middle_rec(p)?),
        },
    };
    // The bytes and records of a half, from `r` up to `end`, and whether `rec`
    // is in it.
    let half = |mut r: usize, end: usize| {
        let (mut data, mut n, mut has_rec) = (0, 0, false);
        while r != end {
            has_rec |= r == rec;
            if page_rec_is_user_rec(r) {
                data += page_rec_get_sizes(p, r, index)?.size;
                n += 1;
            }
            r = page_rec_get_next(p, r)?;
        }
        Ok::<_, DbErr>((data, n, has_rec))
    };
    let end = page_get_supremum_rec(p);
    let (data, n, _) = match split_rec {
        // The new record begins the upper half.
        None => half(page_rec_get_next(p, rec)?, end)?,
        Some(s) => match half(page_get_infimum_rec(p), s)? {
            lower @ (_, _, true) => lower,
            _ => half(s, end)?,
        },
    };
    let needs = data + size + page_dir_calc_reserved_space(p, n + 1);
    Ok(needs <= page_get_free_space_of_empty(p))
}
