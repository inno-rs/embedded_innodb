//! What a split takes: the new pages of a split in steps, and whether the new
//! record fits on its half of the page.

use crate::{
    btr::btr0btr::{
        btr_page_get_split_rec_to_left, btr_page_get_split_rec_to_right,
    },
    fsp::fsp0types::Direction,
    innodb::innodb0types::{DbErr, PageNo},
    page::page0key::page_rec_get_offsets,
    page::page0page::{
        page_dir_calc_reserved_space, page_get_free_space_of_empty,
        page_get_infimum_rec, page_get_middle_rec, page_get_n_recs,
        page_rec_get_next, page_rec_is_user_rec,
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
    // The bytes and records before the split record, or before the new record
    // if that is the split record, and after it.
    let mut halves = [(0, 0); 2];
    let (mut half, mut at) = (0, None);
    let mut r = page_get_infimum_rec(p);
    loop {
        if r == rec {
            at = Some(half);
            if split_rec.is_none() {
                (half, at) = (1, Some(1));
            }
        }
        r = page_rec_get_next(p, r)?;
        if !page_rec_is_user_rec(r) {
            break;
        }
        if split_rec == Some(r) {
            half = 1;
        }
        halves[half].0 +=
            page_rec_get_offsets(p, r, index, usize::MAX)?.size();
        halves[half].1 += 1;
    }
    let (data, n) = halves[at.ok_or(DbErr::Corruption)?];
    let needs = data + size + page_dir_calc_reserved_space(p, n + 1);
    Ok(needs <= page_get_free_space_of_empty(p))
}
