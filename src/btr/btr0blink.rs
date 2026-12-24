//! The B-link tree (docs/design/blink-split.md), for pages in the prefix
//! format.
//!
//! A split links the new page first and adds its node pointer later. Until
//! then, the page to the left leads to it: its high key says which keys
//! belong further right. So a search compares its key with the high key and
//! goes right if it has to. Pages in the older formats have no high key, and
//! a search never goes right from them.

use crate::{
    btr::btr0btr::btr_page_get_next,
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{DbErr, PageNo},
    page::{
        page0cur::{MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_LE},
        page0page::{
            page_get_high_key_rec, page_has_prefixes, page_rec_get_next,
            page_rec_is_supremum,
        },
    },
    rem::{
        rem0cmp::cmp_dtuple_rec_with_match,
        rem0rec::{rec_copy_prefix_to_dtuple, rec_get_offsets},
        rem0types::IndexDef,
    },
};

/// The page to the right of `p` if a search for `tuple` has to go on there.
/// `rec` is where the search on `p` has ended, in the same `mode`. Then `m`
/// gets the match with the high key as that of the lower limit, which is what
/// the node pointer to the next page would have given.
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
    let above = match mode {
        PAGE_CUR_G | PAGE_CUR_GE => rec,
        _ => page_rec_get_next(p, rec)?,
    };
    if !page_rec_is_supremum(above) {
        // The key is below a record of this page.
        return Ok(None);
    }
    let Some(high) = page_get_high_key_rec(p) else { return Ok(None) };
    // The high key ends where a node pointer has the child page number.
    let offsets = rec_get_offsets(p, high, index, index.n_unique_in_tree())?;
    let (mut fields, mut bytes) = (0, 0);
    let cmp = cmp_dtuple_rec_with_match(
        tuple,
        p,
        high,
        &offsets,
        &mut fields,
        &mut bytes,
    );
    let right_on_equal = matches!(mode, PAGE_CUR_LE | PAGE_CUR_G);
    if cmp < 0 || cmp == 0 && !right_on_equal {
        return Ok(None);
    }
    (m.low_fields, m.low_bytes) = (fields, bytes);
    match btr_page_get_next(p) {
        FILL_NULL => Err(DbErr::Corruption),
        next => Ok(Some(next)),
    }
}

/// The high key of `p`: the lower limit of the next page.
pub(crate) fn btr_page_high_key(
    p: &[u8],
    index: &IndexDef,
) -> Result<DTuple, DbErr> {
    let high = page_get_high_key_rec(p).ok_or(DbErr::Corruption)?;
    rec_copy_prefix_to_dtuple(p, high, index, index.n_unique_in_tree())
}
