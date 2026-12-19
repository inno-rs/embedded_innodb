//! Index pages (`page/page0page.c`, `include/page0page.ic`).
//!
//! An index page holds, after the FIL header:
//!
//! - the index page header (`PAGE_HEADER`, 56 bytes; see the field
//!   constants below), followed on a root page by the two file segment
//!   headers of the tree;
//! - from `PAGE_DATA` on, the record heap: the infimum and supremum
//!   records, then the user records in insertion order, each linked to its
//!   successor in key order (`REC_NEXT`);
//! - at the end of the page, growing downwards before the FIL trailer,
//!   the page directory: 2-byte slots pointing to every 4th to 8th record
//!   in key order. A slot's record *owns* (`n_owned`) the records after
//!   the previous slot's record up to and including itself.
//!
//! The functions work on a page frame (`&[u8]` / `&mut [u8]` of
//! `UNIV_PAGE_SIZE` bytes) and on record offsets inside it, like their
//! 1.0.6 counterparts work on `page_t*` and `rec_t*`. They support both
//! the REDUNDANT and the COMPACT page format (`PAGE_N_HEAP & 0x8000`).
//! Lock-table and modify-clock maintenance is the caller's (the B-tree
//! layer's) business: the copy and move functions return the heap numbers
//! of the records they moved.
//!
//! INTERIM(P4): modifications are raw, unlogged writes to the frame.

use std::fmt::Write as _;

use crate::{
    data::data0types::{
        DATA_ENGLISH, DATA_NOT_NULL, DATA_VARCHAR, DFieldBuilder, DTuple,
        DType,
    },
    dict::dict0types::Index,
    fil::fil0types::{
        FIL_PAGE_DATA_END, FIL_PAGE_TYPE, FSEG_HEADER_SIZE, FSEG_PAGE_DATA,
        FilPageType,
    },
    innodb::innodb0types::{DbErr, TrxId, UNIV_PAGE_SIZE},
    log::{log0apply::mlog_index_desc, log0recv::MlogBody},
    mtr::mtr0types::MlogType,
    page::page0types::{
        NoLog, Page, PageRedo, mlog_write_u16, mlog_write_u64,
    },
    rem::{
        rem0cmp::cmp_rec_rec,
        rem0rec::{
            REC_N_NEW_EXTRA_BYTES, REC_N_OLD_EXTRA_BYTES, REC_STATUS_INFIMUM,
            REC_STATUS_SUPREMUM, RecOffsets, rec_convert_dtuple_to_rec,
            rec_copy, rec_get_heap_no, rec_get_n_owned, rec_get_next_offs,
            rec_get_node_ptr_flag, rec_get_offsets, rec_get_start, rec_print,
            rec_set_heap_no, rec_set_n_owned, rec_set_next_offs, rec_validate,
        },
        rem0types::IndexDef,
    },
};

pub type SlotId = usize;

/// `PAGE_HEADER`: the index page header starts after the FIL header.
pub const PAGE_HEADER: usize = FSEG_PAGE_DATA;
/// `PAGE_N_DIR_SLOTS`: number of directory slots.
pub const PAGE_N_DIR_SLOTS: usize = 0;
/// `PAGE_HEAP_TOP`: offset of the first byte past the record heap.
pub const PAGE_HEAP_TOP: usize = 2;
/// `PAGE_N_HEAP`: records in the heap; bit 15 = COMPACT format.
pub const PAGE_N_HEAP: usize = 4;
/// `PAGE_FREE`: head of the free record list.
pub const PAGE_FREE: usize = 6;
/// `PAGE_GARBAGE`: bytes in deleted records.
pub const PAGE_GARBAGE: usize = 8;
/// `PAGE_LAST_INSERT`: the last inserted record, or 0.
pub const PAGE_LAST_INSERT: usize = 10;
/// `PAGE_DIRECTION`: the direction of the last inserts.
pub const PAGE_DIRECTION: usize = 12;
/// `PAGE_N_DIRECTION`: consecutive inserts in that direction.
pub const PAGE_N_DIRECTION: usize = 14;
/// `PAGE_N_RECS`: user records on the page.
pub const PAGE_N_RECS: usize = 16;
/// `PAGE_MAX_TRX_ID`: highest id of a trx that may have modified a
/// record (secondary index leaves only).
pub const PAGE_MAX_TRX_ID: usize = 18;
/// `PAGE_HEADER_PRIV_END`.
pub const PAGE_HEADER_PRIV_END: usize = 26;
/// `PAGE_LEVEL`: 0 for leaves.
pub const PAGE_LEVEL: usize = 26;
/// `PAGE_INDEX_ID`.
pub const PAGE_INDEX_ID: usize = 28;
/// `PAGE_BTR_SEG_LEAF`: the leaf segment header (root only).
pub const PAGE_BTR_SEG_LEAF: usize = 36;
/// `PAGE_BTR_IBUF_FREE_LIST`.
pub const PAGE_BTR_IBUF_FREE_LIST: usize = PAGE_BTR_SEG_LEAF;
/// `PAGE_BTR_IBUF_FREE_LIST_NODE`.
pub const PAGE_BTR_IBUF_FREE_LIST_NODE: usize = PAGE_BTR_SEG_LEAF;
/// `PAGE_BTR_SEG_TOP`: the non-leaf segment header (root only).
pub const PAGE_BTR_SEG_TOP: usize = 36 + FSEG_HEADER_SIZE;
/// `PAGE_DATA`: start of the record heap.
pub const PAGE_DATA: usize = PAGE_HEADER + 36 + 2 * FSEG_HEADER_SIZE;

/// `PAGE_OLD_INFIMUM`.
pub const PAGE_OLD_INFIMUM: usize = PAGE_DATA + 1 + REC_N_OLD_EXTRA_BYTES;
/// `PAGE_OLD_SUPREMUM`.
pub const PAGE_OLD_SUPREMUM: usize =
    PAGE_DATA + 2 + 2 * REC_N_OLD_EXTRA_BYTES + 8;
/// `PAGE_OLD_SUPREMUM_END`.
pub const PAGE_OLD_SUPREMUM_END: usize = PAGE_OLD_SUPREMUM + 9;
/// `PAGE_NEW_INFIMUM`.
pub const PAGE_NEW_INFIMUM: usize = PAGE_DATA + REC_N_NEW_EXTRA_BYTES;
/// `PAGE_NEW_SUPREMUM`.
pub const PAGE_NEW_SUPREMUM: usize = PAGE_DATA + 2 * REC_N_NEW_EXTRA_BYTES + 8;
/// `PAGE_NEW_SUPREMUM_END`.
pub const PAGE_NEW_SUPREMUM_END: usize = PAGE_NEW_SUPREMUM + 8;

/// The REDUNDANT infimum (kept for code written before COMPACT support).
pub const PAGE_INFIMUM: usize = PAGE_OLD_INFIMUM;
/// The REDUNDANT supremum.
pub const PAGE_SUPREMUM: usize = PAGE_OLD_SUPREMUM;
/// The end of the REDUNDANT supremum.
pub const PAGE_SUPREMUM_END: usize = PAGE_OLD_SUPREMUM_END;

/// `PAGE_HEAP_NO_INFIMUM`.
pub const PAGE_HEAP_NO_INFIMUM: usize = 0;
/// `PAGE_HEAP_NO_SUPREMUM`.
pub const PAGE_HEAP_NO_SUPREMUM: usize = 1;
/// `PAGE_HEAP_NO_USER_LOW`: the first heap number of a user record.
pub const PAGE_HEAP_NO_USER_LOW: usize = 2;

/// `PAGE_LEFT`.
pub const PAGE_LEFT: usize = 1;
/// `PAGE_RIGHT`.
pub const PAGE_RIGHT: usize = 2;
/// `PAGE_SAME_REC`.
pub const PAGE_SAME_REC: usize = 3;
/// `PAGE_SAME_PAGE`.
pub const PAGE_SAME_PAGE: usize = 4;
/// `PAGE_NO_DIRECTION`.
pub const PAGE_NO_DIRECTION: usize = 5;

/// The data of the infimum record.
pub const INFIMUM_DATA: &[u8; 8] = b"infimum\0";
/// The data of the REDUNDANT supremum record (9 bytes with the NUL; the
/// COMPACT one has 8).
pub const SUPREMUM_DATA: &[u8; 9] = b"supremum\0";

/// `PAGE_DIR_SLOT_MAX_N_OWNED`.
pub const PAGE_DIR_SLOT_MAX_N_OWNED: usize = 8;
/// `PAGE_DIR_SLOT_MIN_N_OWNED`.
pub const PAGE_DIR_SLOT_MIN_N_OWNED: usize = 4;
/// `PAGE_DIR`: the directory ends this many bytes before the page end.
pub const PAGE_DIR: usize = FIL_PAGE_DATA_END;
/// `PAGE_DIR_SLOT_SIZE`.
pub const PAGE_DIR_SLOT_SIZE: usize = 2;
/// `PAGE_EMPTY_DIR_START`.
pub const PAGE_EMPTY_DIR_START: usize = PAGE_DIR + 2 * PAGE_DIR_SLOT_SIZE;

// ---------------------------------------------------------------------------
// Small helpers.

#[inline]
fn rd2(p: &[u8], off: usize) -> usize {
    u16::from_be_bytes([p[off], p[off + 1]]) as usize
}

#[inline]
fn wr2(p: &mut [u8], off: usize, v: usize) {
    p[off..off + 2].copy_from_slice(&(v as u16).to_be_bytes());
}

#[inline]
fn corrupt<T>(what: &str) -> Result<T, DbErr> {
    tracing::error!("page corruption: {what}");
    Err(DbErr::Corruption)
}

// ---------------------------------------------------------------------------
// Page header.

/// `page_header_get_field`.
#[inline]
pub fn page_header_get_field(p: &[u8], field: usize) -> usize {
    rd2(p, PAGE_HEADER + field)
}

/// `page_header_set_field`.
#[inline]
pub fn page_header_set_field(p: &mut [u8], field: usize, v: usize) {
    wr2(p, PAGE_HEADER + field, v)
}

/// `page_is_comp`.
#[inline]
pub fn page_is_comp(p: &[u8]) -> bool {
    page_header_get_field(p, PAGE_N_HEAP) & 0x8000 != 0
}

/// `page_dir_get_n_heap`.
#[inline]
pub fn page_dir_get_n_heap(p: &[u8]) -> usize {
    page_header_get_field(p, PAGE_N_HEAP) & 0x7FFF
}

/// `page_dir_set_n_heap`: keeps the format flag.
#[inline]
pub fn page_dir_set_n_heap(p: &mut [u8], n: usize) {
    let flag = page_header_get_field(p, PAGE_N_HEAP) & 0x8000;
    page_header_set_field(p, PAGE_N_HEAP, flag | n);
}

/// `page_get_n_recs`.
#[inline]
pub fn page_get_n_recs(p: &[u8]) -> usize {
    page_header_get_field(p, PAGE_N_RECS)
}

/// `page_dir_get_n_slots`.
#[inline]
pub fn page_dir_get_n_slots(p: &[u8]) -> usize {
    page_header_get_field(p, PAGE_N_DIR_SLOTS)
}

/// `page_dir_set_n_slots`.
#[inline]
pub fn page_dir_set_n_slots(p: &mut [u8], n: usize) {
    page_header_set_field(p, PAGE_N_DIR_SLOTS, n)
}

/// `btr_page_get_level_low`.
#[inline]
pub fn page_get_level(p: &[u8]) -> usize {
    page_header_get_field(p, PAGE_LEVEL)
}

/// `btr_page_set_level` (unlogged).
#[inline]
pub fn page_set_level(p: &mut [u8], level: usize) {
    page_header_set_field(p, PAGE_LEVEL, level)
}

/// `page_is_leaf`.
#[inline]
pub fn page_is_leaf(p: &[u8]) -> bool {
    page_get_level(p) == 0
}

/// `btr_page_get_index_id`.
#[inline]
pub fn page_get_index_id(p: &[u8]) -> u64 {
    u64::from_be_bytes(
        p[PAGE_HEADER + PAGE_INDEX_ID..PAGE_HEADER + PAGE_INDEX_ID + 8]
            .try_into()
            .expect("8 bytes"),
    )
}

/// `btr_page_set_index_id` (unlogged).
#[inline]
pub fn page_set_index_id(p: &mut [u8], id: u64) {
    p[PAGE_HEADER + PAGE_INDEX_ID..PAGE_HEADER + PAGE_INDEX_ID + 8]
        .copy_from_slice(&id.to_be_bytes());
}

/// `page_get_max_trx_id`.
#[inline]
pub fn page_get_max_trx_id(p: &[u8]) -> TrxId {
    TrxId(u64::from_be_bytes(
        p[PAGE_HEADER + PAGE_MAX_TRX_ID..PAGE_HEADER + PAGE_MAX_TRX_ID + 8]
            .try_into()
            .expect("8 bytes"),
    ))
}

/// `page_set_max_trx_id`.
#[inline]
pub fn page_set_max_trx_id(p: &mut [u8], id: TrxId) {
    p[PAGE_HEADER + PAGE_MAX_TRX_ID..PAGE_HEADER + PAGE_MAX_TRX_ID + 8]
        .copy_from_slice(&id.0.to_be_bytes());
}

/// `page_update_max_trx_id`: raises `PAGE_MAX_TRX_ID` to `id`.
#[inline]
pub fn page_update_max_trx_id(p: &mut [u8], id: TrxId) {
    if page_get_max_trx_id(p) < id {
        page_set_max_trx_id(p, id);
    }
}

/// `page_set_max_trx_id` with an mtr (`mlog_write_dulint`,
/// `MLOG_8BYTES`).
pub fn page_set_max_trx_id_logged(
    p: &mut [u8],
    id: TrxId,
    r: &mut dyn PageRedo,
) {
    mlog_write_u64(p, r, PAGE_HEADER + PAGE_MAX_TRX_ID, id.0);
}

/// `page_update_max_trx_id` with an mtr.
pub fn page_update_max_trx_id_logged(
    p: &mut [u8],
    id: TrxId,
    r: &mut dyn PageRedo,
) {
    if page_get_max_trx_id(p) < id {
        page_set_max_trx_id_logged(p, id, r);
    }
}

/// `btr_page_set_level` with an mtr (`MLOG_2BYTES`).
pub fn page_set_level_logged(
    p: &mut [u8],
    level: usize,
    r: &mut dyn PageRedo,
) {
    mlog_write_u16(p, r, PAGE_HEADER + PAGE_LEVEL, level as u16);
}

/// `btr_page_set_index_id` with an mtr (`MLOG_8BYTES`).
pub fn page_set_index_id_logged(p: &mut [u8], id: u64, r: &mut dyn PageRedo) {
    mlog_write_u64(p, r, PAGE_HEADER + PAGE_INDEX_ID, id);
}

/// `page_header_reset_last_insert`.
pub fn page_header_reset_last_insert(p: &mut [u8]) {
    page_header_set_field(p, PAGE_LAST_INSERT, 0);
    page_header_set_field(p, PAGE_DIRECTION, PAGE_NO_DIRECTION);
    page_header_set_field(p, PAGE_N_DIRECTION, 0);
}

/// `page_get_infimum_offset`.
#[inline]
pub fn page_get_infimum_rec(p: &[u8]) -> usize {
    if page_is_comp(p) { PAGE_NEW_INFIMUM } else { PAGE_OLD_INFIMUM }
}

/// `page_get_supremum_offset`.
#[inline]
pub fn page_get_supremum_rec(p: &[u8]) -> usize {
    if page_is_comp(p) { PAGE_NEW_SUPREMUM } else { PAGE_OLD_SUPREMUM }
}

/// `page_rec_is_infimum_low`.
#[inline]
pub fn page_rec_is_infimum(rec: usize) -> bool {
    rec == PAGE_NEW_INFIMUM || rec == PAGE_OLD_INFIMUM
}

/// `page_rec_is_supremum_low`.
#[inline]
pub fn page_rec_is_supremum(rec: usize) -> bool {
    rec == PAGE_NEW_SUPREMUM || rec == PAGE_OLD_SUPREMUM
}

/// `page_rec_is_user_rec_low`.
#[inline]
pub fn page_rec_is_user_rec(rec: usize) -> bool {
    !page_rec_is_infimum(rec) && !page_rec_is_supremum(rec)
}

/// `page_rec_get_heap_no`.
#[inline]
pub fn page_rec_get_heap_no(p: &[u8], rec: usize) -> usize {
    rec_get_heap_no(p, rec, page_is_comp(p))
}

/// The smallest offset a record origin can have on a page of this format.
#[inline]
fn min_rec_offset(comp: bool) -> usize {
    if comp { PAGE_NEW_INFIMUM } else { PAGE_OLD_INFIMUM }
}

/// Checks that `rec` can be a record origin on the page.
#[inline]
fn check_rec(rec: usize, comp: bool) -> Result<usize, DbErr> {
    if rec < min_rec_offset(comp) || rec >= UNIV_PAGE_SIZE - PAGE_DIR {
        return corrupt("record offset out of range");
    }
    Ok(rec)
}

/// `page_rec_get_next`: the successor of `rec` (not the supremum).
#[inline]
pub fn page_rec_get_next(p: &[u8], rec: usize) -> Result<usize, DbErr> {
    let comp = page_is_comp(p);
    let next = rec_get_next_offs(p, rec, comp);
    if next == 0 {
        return corrupt("next of the supremum");
    }
    check_rec(next, comp)
}

/// `page_rec_set_next`.
#[inline]
pub fn page_rec_set_next(p: &mut [u8], rec: usize, next: usize) {
    let comp = page_is_comp(p);
    rec_set_next_offs(p, rec, comp, next);
}

// ---------------------------------------------------------------------------
// Directory.

/// `page_dir_get_nth_slot`: the page offset of slot `n`.
#[inline]
pub fn page_dir_get_nth_slot(n: SlotId) -> usize {
    UNIV_PAGE_SIZE - PAGE_DIR - (n + 1) * PAGE_DIR_SLOT_SIZE
}

/// `page_dir_slot_get_rec`.
#[inline]
pub fn page_dir_slot_get_rec(p: &[u8], n: SlotId) -> usize {
    rd2(p, page_dir_get_nth_slot(n))
}

/// `page_dir_slot_set_rec`.
#[inline]
pub fn page_dir_slot_set_rec(p: &mut [u8], n: SlotId, rec: usize) {
    wr2(p, page_dir_get_nth_slot(n), rec)
}

/// `page_dir_slot_get_n_owned`.
#[inline]
pub fn page_dir_slot_get_n_owned(p: &[u8], n: SlotId) -> usize {
    rec_get_n_owned(p, page_dir_slot_get_rec(p, n), page_is_comp(p))
}

/// `page_dir_slot_set_n_owned`.
#[inline]
pub fn page_dir_slot_set_n_owned(p: &mut [u8], n: SlotId, n_owned: usize) {
    let rec = page_dir_slot_get_rec(p, n);
    let comp = page_is_comp(p);
    rec_set_n_owned(p, rec, comp, n_owned);
}

/// `page_dir_calc_reserved_space`.
#[inline]
pub fn page_dir_calc_reserved_space(n_recs: usize) -> usize {
    (PAGE_DIR_SLOT_SIZE * n_recs).div_ceil(PAGE_DIR_SLOT_MIN_N_OWNED)
}

/// `page_rec_find_owner_rec`.
pub fn page_rec_find_owner_rec(
    p: &[u8],
    mut rec: usize,
) -> Result<usize, DbErr> {
    let comp = page_is_comp(p);
    let mut steps = 0;
    while rec_get_n_owned(p, rec, comp) == 0 {
        rec = page_rec_get_next(p, rec)?;
        steps += 1;
        if steps > UNIV_PAGE_SIZE {
            return corrupt("owner loop");
        }
    }
    Ok(rec)
}

/// `page_dir_find_owner_slot`.
pub fn page_dir_find_owner_slot(
    p: &[u8],
    rec: usize,
) -> Result<SlotId, DbErr> {
    let owner = page_rec_find_owner_rec(p, rec)?;
    let n_slots = page_dir_get_n_slots(p);
    (0..n_slots)
        .rev()
        .find(|&s| page_dir_slot_get_rec(p, s) == owner)
        .map_or_else(|| corrupt("no dir slot owns the record"), Ok)
}

/// `page_rec_get_prev`: the predecessor of `rec` (not the infimum).
pub fn page_rec_get_prev(p: &[u8], rec: usize) -> Result<usize, DbErr> {
    if page_rec_is_infimum(rec) {
        return corrupt("prev of the infimum");
    }
    let slot_no = page_dir_find_owner_slot(p, rec)?;
    if slot_no == 0 {
        return corrupt("record owned by slot 0");
    }
    let mut rec2 = page_dir_slot_get_rec(p, slot_no - 1);
    let mut prev = None;
    let mut steps = 0;
    while rec2 != rec {
        prev = Some(rec2);
        rec2 = page_rec_get_next(p, rec2)?;
        steps += 1;
        if steps > UNIV_PAGE_SIZE {
            return corrupt("prev loop");
        }
    }
    prev.map_or_else(|| corrupt("no predecessor"), Ok)
}

/// `page_dir_delete_slot`: merges slot `slot_no` into the next one.
pub fn page_dir_delete_slot(p: &mut [u8], slot_no: SlotId) {
    let n_slots = page_dir_get_n_slots(p);
    debug_assert!(slot_no > 0 && slot_no + 1 < n_slots);
    let n_owned = page_dir_slot_get_n_owned(p, slot_no);
    page_dir_slot_set_n_owned(p, slot_no, 0);
    let up = page_dir_slot_get_n_owned(p, slot_no + 1);
    page_dir_slot_set_n_owned(p, slot_no + 1, n_owned + up);
    for i in slot_no + 1..n_slots {
        let rec = page_dir_slot_get_rec(p, i);
        page_dir_slot_set_rec(p, i - 1, rec);
    }
    wr2(p, page_dir_get_nth_slot(n_slots - 1), 0);
    page_dir_set_n_slots(p, n_slots - 1);
}

/// `page_dir_add_slot`: makes room for a new slot above `start`.
pub fn page_dir_add_slot(p: &mut [u8], start: SlotId) {
    let n_slots = page_dir_get_n_slots(p);
    debug_assert!(start < n_slots - 1);
    page_dir_set_n_slots(p, n_slots + 1);
    let dst = page_dir_get_nth_slot(n_slots);
    let len = (n_slots - 1 - start) * PAGE_DIR_SLOT_SIZE;
    p.copy_within(
        dst + PAGE_DIR_SLOT_SIZE..dst + PAGE_DIR_SLOT_SIZE + len,
        dst,
    );
}

/// `page_dir_split_slot`: splits a slot that owns
/// `PAGE_DIR_SLOT_MAX_N_OWNED + 1` records.
pub fn page_dir_split_slot(
    p: &mut [u8],
    slot_no: SlotId,
) -> Result<(), DbErr> {
    debug_assert!(slot_no > 0);
    let n_owned = page_dir_slot_get_n_owned(p, slot_no);
    let mut rec = page_dir_slot_get_rec(p, slot_no - 1);
    for _ in 0..n_owned / 2 {
        rec = page_rec_get_next(p, rec)?;
    }
    page_dir_add_slot(p, slot_no - 1);
    page_dir_slot_set_rec(p, slot_no, rec);
    page_dir_slot_set_n_owned(p, slot_no, n_owned / 2);
    page_dir_slot_set_n_owned(p, slot_no + 1, n_owned - n_owned / 2);
    Ok(())
}

/// `page_dir_balance_slot`: a slot with too few records takes one from
/// the next slot, or merges with it.
pub fn page_dir_balance_slot(
    p: &mut [u8],
    slot_no: SlotId,
) -> Result<(), DbErr> {
    debug_assert!(slot_no > 0);
    if slot_no == page_dir_get_n_slots(p) - 1 {
        return Ok(());
    }
    let n_owned = page_dir_slot_get_n_owned(p, slot_no);
    let up_n_owned = page_dir_slot_get_n_owned(p, slot_no + 1);
    if up_n_owned > PAGE_DIR_SLOT_MIN_N_OWNED {
        let comp = page_is_comp(p);
        let old_rec = page_dir_slot_get_rec(p, slot_no);
        let new_rec = page_rec_get_next(p, old_rec)?;
        rec_set_n_owned(p, old_rec, comp, 0);
        rec_set_n_owned(p, new_rec, comp, n_owned + 1);
        page_dir_slot_set_rec(p, slot_no, new_rec);
        page_dir_slot_set_n_owned(p, slot_no + 1, up_n_owned - 1);
    } else {
        page_dir_delete_slot(p, slot_no);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Space accounting.

/// `page_get_free_space_of_empty`.
#[inline]
pub fn page_get_free_space_of_empty(comp: bool) -> usize {
    let end = if comp { PAGE_NEW_SUPREMUM_END } else { PAGE_OLD_SUPREMUM_END };
    UNIV_PAGE_SIZE - end - PAGE_DIR - 2 * PAGE_DIR_SLOT_SIZE
}

/// `page_get_data_size`: bytes of the user records.
#[inline]
pub fn page_get_data_size(p: &[u8]) -> usize {
    let end = if page_is_comp(p) {
        PAGE_NEW_SUPREMUM_END
    } else {
        PAGE_OLD_SUPREMUM_END
    };
    (page_header_get_field(p, PAGE_HEAP_TOP) - end)
        .wrapping_sub(page_header_get_field(p, PAGE_GARBAGE))
}

/// `page_get_max_insert_size`: the space for `n_recs` new records on top
/// of the heap.
pub fn page_get_max_insert_size(p: &[u8], n_recs: usize) -> usize {
    let comp = page_is_comp(p);
    let end = if comp { PAGE_NEW_SUPREMUM_END } else { PAGE_OLD_SUPREMUM_END };
    let occupied = page_header_get_field(p, PAGE_HEAP_TOP) - end
        + page_dir_calc_reserved_space(n_recs + page_dir_get_n_heap(p) - 2);
    page_get_free_space_of_empty(comp).saturating_sub(occupied)
}

/// `page_get_max_insert_size_after_reorganize`.
pub fn page_get_max_insert_size_after_reorganize(
    p: &[u8],
    n_recs: usize,
) -> usize {
    let occupied = page_get_data_size(p)
        + page_dir_calc_reserved_space(n_recs + page_get_n_recs(p));
    page_get_free_space_of_empty(page_is_comp(p)).saturating_sub(occupied)
}

/// `page_rec_needs_ext`: whether a record of `rec_size` bytes must store
/// some columns externally.
#[inline]
pub fn page_rec_needs_ext(rec_size: usize, comp: bool) -> bool {
    rec_size >= crate::rem::rem0rec::REC_MAX_DATA_SIZE
        || rec_size >= page_get_free_space_of_empty(comp) / 2
}

/// `page_mem_alloc_heap`: `need` bytes from the top of the heap. Returns
/// the start of the block and its heap number, or `None` if it does not
/// fit.
pub fn page_mem_alloc_heap(
    p: &mut [u8],
    need: usize,
) -> Option<(usize, usize)> {
    if page_get_max_insert_size(p, 1) < need {
        return None;
    }
    let block = page_header_get_field(p, PAGE_HEAP_TOP);
    page_header_set_field(p, PAGE_HEAP_TOP, block + need);
    let heap_no = page_dir_get_n_heap(p);
    page_dir_set_n_heap(p, heap_no + 1);
    Some((block, heap_no))
}

/// `page_mem_alloc_free`: takes the head of the free list; `next_rec` is
/// its successor and `need` the size of the record put there.
pub fn page_mem_alloc_free(p: &mut [u8], next_rec: usize, need: usize) {
    page_header_set_field(p, PAGE_FREE, next_rec);
    let garbage = page_header_get_field(p, PAGE_GARBAGE);
    page_header_set_field(p, PAGE_GARBAGE, garbage - need);
}

/// `page_mem_free`: puts `rec` on the free list.
pub fn page_mem_free(p: &mut [u8], rec: usize, offsets: &RecOffsets) {
    let free = page_header_get_field(p, PAGE_FREE);
    page_rec_set_next(p, rec, free);
    page_header_set_field(p, PAGE_FREE, rec);
    let garbage = page_header_get_field(p, PAGE_GARBAGE);
    page_header_set_field(p, PAGE_GARBAGE, garbage + offsets.size());
    let n = page_get_n_recs(p);
    page_header_set_field(p, PAGE_N_RECS, n - 1);
}

// ---------------------------------------------------------------------------
// Creation.

/// `page_create`: `page_create_write_log` (`MLOG_(COMP_)PAGE_CREATE`)
/// and [`page_create`].
pub fn page_create_logged(
    p: &mut [u8],
    comp: bool,
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    r.log(
        if comp {
            MlogType::MLogCompPageCreate
        } else {
            MlogType::MLogPageCreate
        },
        MlogBody::Empty,
    );
    page_create(p, comp)
}

/// `page_create_low`: formats `p` as an empty index page of the given
/// format. Like 1.0.6 it sets `FIL_PAGE_TYPE` and the page header but not
/// `PAGE_LEVEL`, `PAGE_INDEX_ID`, the segment headers or the FIL
/// prev/next links. The caller increments the block's modify clock.
pub fn page_create(p: &mut [u8], comp: bool) -> Result<(), DbErr> {
    if p.len() != UNIV_PAGE_SIZE {
        return Err(DbErr::Corruption);
    }
    let index = IndexDef::dummy(comp);
    p[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
        .copy_from_slice(&(FilPageType::Index as u16).to_be_bytes());

    let typ = DType {
        m_type: DATA_VARCHAR as u16,
        len: 8,
        pr_type: DATA_ENGLISH | DATA_NOT_NULL,
        mb_min_len: 0,
        mb_max_len: 0,
    };
    let mut tuple = DTuple::new(1);
    tuple.info_bits = REC_STATUS_INFIMUM as usize;
    tuple.fields[0] = DFieldBuilder::default()
        .data(INFIMUM_DATA.to_vec())
        .len(8)
        .dtype(typ.clone())
        .build()
        .expect("all fields set");
    let infimum = rec_convert_dtuple_to_rec(p, PAGE_DATA, &index, &tuple, 0)?;
    debug_assert_eq!(infimum, page_infimum_for(comp));
    rec_set_n_owned(p, infimum, comp, 1);
    rec_set_heap_no(p, infimum, comp, PAGE_HEAP_NO_INFIMUM);
    let infimum_end = infimum + 8;

    let sup_len = if comp { 8 } else { 9 };
    let mut tuple = DTuple::new(1);
    tuple.info_bits = REC_STATUS_SUPREMUM as usize;
    tuple.fields[0] = DFieldBuilder::default()
        .data(SUPREMUM_DATA[..sup_len].to_vec())
        .len(sup_len)
        .dtype(DType { len: sup_len as u16, ..typ })
        .build()
        .expect("all fields set");
    let supremum =
        rec_convert_dtuple_to_rec(p, infimum_end, &index, &tuple, 0)?;
    debug_assert_eq!(supremum, page_supremum_for(comp));
    rec_set_n_owned(p, supremum, comp, 1);
    rec_set_heap_no(p, supremum, comp, PAGE_HEAP_NO_SUPREMUM);
    let heap_top = supremum + sup_len;

    page_header_set_field(p, PAGE_N_DIR_SLOTS, 2);
    page_header_set_field(p, PAGE_HEAP_TOP, heap_top);
    page_header_set_field(
        p,
        PAGE_N_HEAP,
        if comp {
            0x8000 | PAGE_HEAP_NO_USER_LOW
        } else {
            PAGE_HEAP_NO_USER_LOW
        },
    );
    page_header_set_field(p, PAGE_FREE, 0);
    page_header_set_field(p, PAGE_GARBAGE, 0);
    page_header_set_field(p, PAGE_LAST_INSERT, 0);
    page_header_set_field(p, PAGE_DIRECTION, PAGE_NO_DIRECTION);
    page_header_set_field(p, PAGE_N_DIRECTION, 0);
    page_header_set_field(p, PAGE_N_RECS, 0);
    page_set_max_trx_id(p, TrxId(0));
    p[heap_top..UNIV_PAGE_SIZE - PAGE_EMPTY_DIR_START].fill(0);

    page_dir_slot_set_rec(p, 0, infimum);
    page_dir_slot_set_rec(p, 1, supremum);
    rec_set_next_offs(p, infimum, comp, supremum);
    rec_set_next_offs(p, supremum, comp, 0);
    Ok(())
}

fn page_infimum_for(comp: bool) -> usize {
    if comp { PAGE_NEW_INFIMUM } else { PAGE_OLD_INFIMUM }
}

fn page_supremum_for(comp: bool) -> usize {
    if comp { PAGE_NEW_SUPREMUM } else { PAGE_OLD_SUPREMUM }
}

// ---------------------------------------------------------------------------
// Record lists.

/// The user records of the page in key order.
pub fn page_get_user_recs(p: &[u8]) -> Result<Vec<usize>, DbErr> {
    let mut out = Vec::with_capacity(page_get_n_recs(p));
    let mut rec = page_rec_get_next(p, page_get_infimum_rec(p))?;
    while !page_rec_is_supremum(rec) {
        out.push(rec);
        if out.len() > UNIV_PAGE_SIZE {
            return corrupt("record list loop");
        }
        rec = page_rec_get_next(p, rec)?;
    }
    Ok(out)
}

/// The heap numbers of all records in list order, from the infimum to
/// the supremum (for the lock table).
pub fn page_heap_nos(p: &[u8]) -> Result<Vec<usize>, DbErr> {
    let comp = page_is_comp(p);
    let mut out = vec![PAGE_HEAP_NO_INFIMUM];
    let mut rec = page_get_infimum_rec(p);
    loop {
        rec = page_rec_get_next(p, rec)?;
        out.push(rec_get_heap_no(p, rec, comp));
        if page_rec_is_supremum(rec) {
            return Ok(out);
        }
        if out.len() > UNIV_PAGE_SIZE {
            return corrupt("record list loop");
        }
    }
}

/// `page_get_middle_rec`: the middle record (the first of the upper half
/// for an even count).
pub fn page_get_middle_rec(p: &[u8]) -> Result<usize, DbErr> {
    let middle = (page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW) / 2;
    let mut count = 0;
    let mut i = 0;
    loop {
        if i >= page_dir_get_n_slots(p) {
            return corrupt("middle record");
        }
        let n_owned = page_dir_slot_get_n_owned(p, i);
        if count + n_owned > middle {
            break;
        }
        count += n_owned;
        i += 1;
    }
    if i == 0 {
        return corrupt("middle record in slot 0");
    }
    let mut rec = page_dir_slot_get_rec(p, i - 1);
    rec = page_rec_get_next(p, rec)?;
    for _ in 0..middle - count {
        rec = page_rec_get_next(p, rec)?;
    }
    Ok(rec)
}

/// `page_rec_get_n_recs_before`: records before `rec` in the list,
/// counting the infimum.
pub fn page_rec_get_n_recs_before(
    p: &[u8],
    mut rec: usize,
) -> Result<usize, DbErr> {
    let comp = page_is_comp(p);
    let mut n: isize = 0;
    while rec_get_n_owned(p, rec, comp) == 0 {
        rec = page_rec_get_next(p, rec)?;
        n -= 1;
    }
    let mut i = 0;
    loop {
        if i >= page_dir_get_n_slots(p) {
            return corrupt("n_recs_before");
        }
        let slot_rec = page_dir_slot_get_rec(p, i);
        n += rec_get_n_owned(p, slot_rec, comp) as isize;
        if rec == slot_rec {
            break;
        }
        i += 1;
    }
    n -= 1;
    if n < 0 {
        return corrupt("n_recs_before negative");
    }
    Ok(n as usize)
}

/// `page_find_rec_with_heap_no`.
pub fn page_find_rec_with_heap_no(p: &[u8], heap_no: usize) -> Option<usize> {
    let comp = page_is_comp(p);
    let mut rec = page_get_infimum_rec(p);
    for _ in 0..UNIV_PAGE_SIZE {
        let h = rec_get_heap_no(p, rec, comp);
        if h == heap_no {
            return Some(rec);
        }
        if h == PAGE_HEAP_NO_SUPREMUM {
            return None;
        }
        rec = page_rec_get_next(p, rec).ok()?;
    }
    None
}

/// Heap numbers `(old, new)` of the records a copy or move transferred,
/// in list order.
pub type MovedRecs = Vec<(usize, usize)>;

/// `page_copy_rec_list_end_no_locks`: copies the records from `rec` (the
/// infimum meaning the first user record) to the end of `src` to the
/// start of the record list of `dst`, by repeated inserts.
pub fn page_copy_rec_list_end_no_locks(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<MovedRecs, DbErr> {
    page_copy_rec_list_end_no_locks_logged(dst, src, rec, index, &mut NoLog)
}

/// [`page_copy_rec_list_end_no_locks`] with one
/// `MLOG_(COMP_)REC_INSERT` per copied record.
pub fn page_copy_rec_list_end_no_locks_logged(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<MovedRecs, DbErr> {
    let comp = page_is_comp(src);
    let mut cur1 = rec;
    if page_rec_is_infimum(cur1) {
        cur1 = page_rec_get_next(src, cur1)?;
    }
    let mut cur2 = page_get_infimum_rec(dst);
    let mut moved = Vec::new();
    while !page_rec_is_supremum(cur1) {
        let offsets = rec_get_offsets(src, cur1, index, usize::MAX)?;
        let ins = crate::page::page0cur::page_cur_insert_rec_logged(
            dst, cur2, index, src, cur1, &offsets, r,
        )?
        .ok_or(DbErr::Corruption)?;
        moved.push((
            rec_get_heap_no(src, cur1, comp),
            rec_get_heap_no(dst, ins, comp),
        ));
        cur1 = page_rec_get_next(src, cur1)?;
        cur2 = ins;
    }
    Ok(moved)
}

/// `page_copy_rec_list_end`: copies the records from `rec` onwards of
/// `src` to the start of `dst` (using the faster
/// `page_copy_rec_list_end_to_created_page` when `dst` is empty). Updates
/// `PAGE_MAX_TRX_ID` of secondary index leaves. Returns the original
/// successor of the infimum of `dst` and the moved heap numbers; the
/// caller updates the lock table (`lock_move_rec_list_end`).
pub fn page_copy_rec_list_end(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<(usize, MovedRecs), DbErr> {
    page_copy_rec_list_end_logged(dst, src, rec, index, &mut NoLog)
}

/// [`page_copy_rec_list_end`] with its records:
/// `MLOG_(COMP_)LIST_END_COPY_CREATED` or one `MLOG_(COMP_)REC_INSERT`
/// per record, and `MLOG_8BYTES` for `PAGE_MAX_TRX_ID`.
pub fn page_copy_rec_list_end_logged(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<(usize, MovedRecs), DbErr> {
    let ret = page_rec_get_next(dst, page_get_infimum_rec(dst))?;
    let moved = if page_dir_get_n_heap(dst) == PAGE_HEAP_NO_USER_LOW {
        crate::page::page0cur::page_copy_rec_list_end_to_created_page_logged(
            dst, src, rec, index, r,
        )?
    } else {
        page_copy_rec_list_end_no_locks_logged(dst, src, rec, index, r)?
    };
    if index.is_sec_or_ibuf() && page_is_leaf(src) {
        page_update_max_trx_id_logged(dst, page_get_max_trx_id(src), r);
    }
    // `ret` was the successor of the infimum; records were inserted
    // before it, so it is still at the same offset.
    Ok((ret, moved))
}

/// `page_copy_rec_list_start`: copies the records of `src` before `rec`
/// to the end of `dst`. Returns the original predecessor of the supremum
/// of `dst` and the moved heap numbers (`lock_move_rec_list_start`).
pub fn page_copy_rec_list_start(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<(usize, MovedRecs), DbErr> {
    page_copy_rec_list_start_logged(dst, src, rec, index, &mut NoLog)
}

/// [`page_copy_rec_list_start`] with one `MLOG_(COMP_)REC_INSERT` per
/// record and `MLOG_8BYTES` for `PAGE_MAX_TRX_ID`.
pub fn page_copy_rec_list_start_logged(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<(usize, MovedRecs), DbErr> {
    let comp = page_is_comp(src);
    let ret = page_rec_get_prev(dst, page_get_supremum_rec(dst))?;
    let mut moved = Vec::new();
    if page_rec_is_infimum(rec) {
        return Ok((ret, moved));
    }
    let mut cur1 = page_rec_get_next(src, page_get_infimum_rec(src))?;
    let mut cur2 = ret;
    while cur1 != rec {
        if page_rec_is_supremum(cur1) {
            return corrupt("copy_rec_list_start: rec not found");
        }
        let offsets = rec_get_offsets(src, cur1, index, usize::MAX)?;
        let ins = crate::page::page0cur::page_cur_insert_rec_logged(
            dst, cur2, index, src, cur1, &offsets, r,
        )?
        .ok_or(DbErr::Corruption)?;
        moved.push((
            rec_get_heap_no(src, cur1, comp),
            rec_get_heap_no(dst, ins, comp),
        ));
        cur2 = ins;
        cur1 = page_rec_get_next(src, cur1)?;
    }
    if index.is_sec_or_ibuf() && page_is_leaf(src) {
        page_update_max_trx_id_logged(dst, page_get_max_trx_id(src), r);
    }
    Ok((ret, moved))
}

/// `page_delete_rec_list_end`: deletes the records from `rec` (the
/// infimum meaning the first user record) to the end. `n_recs` and `size`
/// are their count and total size if known. The caller increments the
/// modify clock.
pub fn page_delete_rec_list_end(
    p: &mut [u8],
    mut rec: usize,
    index: &IndexDef,
    known: Option<(usize, usize)>,
) -> Result<(), DbErr> {
    let comp = page_is_comp(p);
    if page_rec_is_infimum(rec) {
        rec = page_rec_get_next(p, rec)?;
    }
    if page_rec_is_supremum(rec) {
        return Ok(());
    }
    page_header_set_field(p, PAGE_LAST_INSERT, 0);
    let prev_rec = page_rec_get_prev(p, rec)?;
    let last_rec = page_rec_get_prev(p, page_get_supremum_rec(p))?;
    let (n_recs, size) = match known {
        Some(k) => k,
        None => {
            let (mut n, mut s) = (0, 0);
            let mut r = rec;
            while !page_rec_is_supremum(r) {
                s += rec_get_offsets(p, r, index, usize::MAX)?.size();
                n += 1;
                r = page_rec_get_next(p, r)?;
            }
            (n, s)
        }
    };
    let mut rec2 = rec;
    let mut count = 0;
    while rec_get_n_owned(p, rec2, comp) == 0 {
        count += 1;
        rec2 = page_rec_get_next(p, rec2)?;
    }
    let n_owned = rec_get_n_owned(p, rec2, comp)
        .checked_sub(count)
        .ok_or(DbErr::Corruption)?;
    let slot_index = page_dir_find_owner_slot(p, rec2)?;
    let sup = page_get_supremum_rec(p);
    page_dir_slot_set_rec(p, slot_index, sup);
    page_dir_slot_set_n_owned(p, slot_index, n_owned);
    page_dir_set_n_slots(p, slot_index + 1);

    page_rec_set_next(p, prev_rec, sup);
    let free = page_header_get_field(p, PAGE_FREE);
    page_rec_set_next(p, last_rec, free);
    page_header_set_field(p, PAGE_FREE, rec);
    let garbage = page_header_get_field(p, PAGE_GARBAGE);
    page_header_set_field(p, PAGE_GARBAGE, size + garbage);
    let n = page_get_n_recs(p);
    page_header_set_field(p, PAGE_N_RECS, n - n_recs);
    Ok(())
}

/// [`page_delete_rec_list_end`] preceded by
/// `page_delete_rec_list_write_log` (`MLOG_(COMP_)LIST_END_DELETE`).
pub fn page_delete_rec_list_end_logged(
    p: &mut [u8],
    mut rec: usize,
    index: &IndexDef,
    known: Option<(usize, usize)>,
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    if page_rec_is_infimum(rec) {
        rec = page_rec_get_next(p, rec)?;
    }
    if page_rec_is_supremum(rec) {
        return Ok(());
    }
    r.log(
        if index.comp {
            MlogType::MLogCompListEndDelete
        } else {
            MlogType::MLogListEndDelete
        },
        MlogBody::ListDelete {
            index: mlog_index_desc(index),
            offset: rec as u16,
        },
    );
    page_delete_rec_list_end(p, rec, index, known)
}

/// [`page_delete_rec_list_start`] preceded by
/// `page_delete_rec_list_write_log` (`MLOG_(COMP_)LIST_START_DELETE`);
/// the individual deletes are not logged.
pub fn page_delete_rec_list_start_logged(
    p: &mut [u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    if page_rec_is_infimum(rec) {
        return Ok(());
    }
    r.log(
        if index.comp {
            MlogType::MLogCompListStartDelete
        } else {
            MlogType::MLogListStartDelete
        },
        MlogBody::ListDelete {
            index: mlog_index_desc(index),
            offset: rec as u16,
        },
    );
    page_delete_rec_list_start(p, rec, index)
}

/// `page_delete_rec_list_start`: deletes the records before `rec`.
pub fn page_delete_rec_list_start(
    p: &mut [u8],
    rec: usize,
    index: &IndexDef,
) -> Result<(), DbErr> {
    if page_rec_is_infimum(rec) {
        return Ok(());
    }
    let mut cur = page_rec_get_next(p, page_get_infimum_rec(p))?;
    while cur != rec {
        if page_rec_is_supremum(cur) {
            return corrupt("delete_rec_list_start: rec not found");
        }
        let offsets = rec_get_offsets(p, cur, index, usize::MAX)?;
        cur = crate::page::page0cur::page_cur_delete_rec(
            p, cur, index, &offsets,
        )?;
    }
    Ok(())
}

/// `page_move_rec_list_end`: moves the records from `split_rec` onwards
/// of `src` to the start of `dst`.
pub fn page_move_rec_list_end(
    dst: &mut [u8],
    src: &mut [u8],
    split_rec: usize,
    index: &IndexDef,
) -> Result<MovedRecs, DbErr> {
    let old_data_size = page_get_data_size(dst);
    let old_n_recs = page_get_n_recs(dst);
    let (_, moved) = page_copy_rec_list_end(dst, src, split_rec, index)?;
    let new_data_size = page_get_data_size(dst);
    let new_n_recs = page_get_n_recs(dst);
    page_delete_rec_list_end(
        src,
        split_rec,
        index,
        Some((new_n_recs - old_n_recs, new_data_size - old_data_size)),
    )?;
    Ok(moved)
}

/// `page_move_rec_list_start`: moves the records of `src` before
/// `split_rec` to the end of `dst`.
pub fn page_move_rec_list_start(
    dst: &mut [u8],
    src: &mut [u8],
    split_rec: usize,
    index: &IndexDef,
) -> Result<MovedRecs, DbErr> {
    let (_, moved) = page_copy_rec_list_start(dst, src, split_rec, index)?;
    page_delete_rec_list_start(src, split_rec, index)?;
    Ok(moved)
}

// ---------------------------------------------------------------------------
// Validation.

/// `page_rec_validate`.
fn page_rec_validate(
    p: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> Result<(), String> {
    let comp = page_is_comp(p);
    if !rec_validate(p, rec, offsets) {
        return Err(format!("record {rec} does not validate"));
    }
    let n_owned = rec_get_n_owned(p, rec, comp);
    let heap_no = rec_get_heap_no(p, rec, comp);
    if n_owned > PAGE_DIR_SLOT_MAX_N_OWNED {
        return Err(format!(
            "dir slot of rec {rec}: n owned too big {n_owned}"
        ));
    }
    if heap_no >= page_dir_get_n_heap(p) {
        return Err(format!(
            "heap no of rec {rec} too big {heap_no} {}",
            page_dir_get_n_heap(p)
        ));
    }
    Ok(())
}

/// `page_dir_slot_check`.
fn page_dir_slot_check(p: &[u8], slot: SlotId) -> Result<(), String> {
    let n_slots = page_dir_get_n_slots(p);
    let n_owned = page_dir_slot_get_n_owned(p, slot);
    let ok = if slot == 0 {
        n_owned == 1
    } else if slot == n_slots - 1 {
        (1..=PAGE_DIR_SLOT_MAX_N_OWNED).contains(&n_owned)
    } else {
        (PAGE_DIR_SLOT_MIN_N_OWNED..=PAGE_DIR_SLOT_MAX_N_OWNED)
            .contains(&n_owned)
    };
    if ok {
        Ok(())
    } else {
        Err(format!("slot {slot} owns {n_owned} records"))
    }
}

/// `page_simple_validate_old` / `_new`: structural checks that do not
/// need the index.
pub fn page_simple_validate(p: &[u8]) -> Result<(), String> {
    if p.len() != UNIV_PAGE_SIZE {
        return Err("page size".into());
    }
    let comp = page_is_comp(p);
    let n_slots = page_dir_get_n_slots(p);
    if !(2..=UNIV_PAGE_SIZE / 4).contains(&n_slots) {
        return Err(format!("nonsensical number {n_slots} of page dir slots"));
    }
    let heap_top = page_header_get_field(p, PAGE_HEAP_TOP);
    if heap_top > page_dir_get_nth_slot(n_slots - 1) {
        return Err(format!(
            "record heap and dir overlap on a page, heap top {heap_top}, dir {}",
            page_dir_get_nth_slot(n_slots - 1)
        ));
    }
    if page_dir_slot_get_rec(p, 0) != page_infimum_for(comp) {
        return Err("slot 0 does not point to the infimum".into());
    }
    if page_dir_slot_get_rec(p, n_slots - 1) != page_supremum_for(comp) {
        return Err("last slot does not point to the supremum".into());
    }
    let mut count = 0usize;
    let mut own_count = 1usize;
    let mut slot_no = 0;
    let mut rec = page_infimum_for(comp);
    loop {
        if rec > heap_top || rec < page_infimum_for(comp) {
            return Err(format!("record {rec} is out of bounds"));
        }
        let rec_own = rec_get_n_owned(p, rec, comp);
        if rec_own != 0 {
            if rec_own != own_count {
                return Err(format!(
                    "wrong owned count {rec_own}, {own_count}, rec {rec}"
                ));
            }
            if page_dir_slot_get_rec(p, slot_no) != rec {
                return Err(format!(
                    "dir slot {slot_no} does not point to right rec {rec}"
                ));
            }
            own_count = 0;
            if !page_rec_is_supremum(rec) {
                slot_no += 1;
                if slot_no >= n_slots {
                    return Err("too few dir slots".into());
                }
            }
        }
        if page_rec_is_supremum(rec) {
            break;
        }
        let next = rec_get_next_offs(p, rec, comp);
        if next < page_infimum_for(comp) || next >= UNIV_PAGE_SIZE {
            return Err(format!(
                "next record offset {next} nonsensical for rec {rec}"
            ));
        }
        count += 1;
        if count > UNIV_PAGE_SIZE {
            return Err("page record list appears to be circular".into());
        }
        rec = next;
        own_count += 1;
    }
    if rec_get_n_owned(p, rec, comp) == 0 {
        return Err("n owned is zero in a supremum rec".into());
    }
    if slot_no != n_slots - 1 {
        return Err(format!("n slots wrong {slot_no}, {}", n_slots - 1));
    }
    if page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW != count + 1 {
        return Err(format!(
            "n recs wrong {} {}",
            page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW,
            count + 1
        ));
    }
    let mut rec = page_header_get_field(p, PAGE_FREE);
    while rec != 0 {
        if rec < page_infimum_for(comp) || rec >= heap_top {
            return Err(format!(
                "free list record has a nonsensical offset {rec}"
            ));
        }
        count += 1;
        if count > UNIV_PAGE_SIZE {
            return Err("page free list appears to be circular".into());
        }
        rec = rec_get_next_offs(p, rec, comp);
    }
    if page_dir_get_n_heap(p) != count + 1 {
        return Err(format!(
            "n heap is wrong {}, {}",
            page_dir_get_n_heap(p),
            count + 1
        ));
    }
    Ok(())
}

/// `page_validate`: checks the page against its index: the simple
/// structure, the order of the records, that records do not overlap,
/// the directory, `PAGE_N_RECS`, the data size, the free list and
/// `PAGE_N_HEAP`. Also checks (beyond 1.0.6) that every heap number below
/// `PAGE_N_HEAP` is used exactly once.
pub fn page_validate(p: &[u8], index: &IndexDef) -> Result<(), String> {
    let comp = page_is_comp(p);
    if comp != index.comp {
        return Err("'compact format' flag mismatch".into());
    }
    page_simple_validate(p)?;
    let n_slots = page_dir_get_n_slots(p);
    let mut used = vec![false; UNIV_PAGE_SIZE];
    let mut heap_used = vec![false; page_dir_get_n_heap(p)];
    let mut count = 0usize;
    let mut data_size = 0usize;
    let mut own_count = 1usize;
    let mut slot_no = 0;
    let mut rec = page_get_infimum_rec(p);
    let mut old: Option<(usize, RecOffsets)> = None;
    let e = |e: DbErr| format!("{e:?}");
    loop {
        let offsets = rec_get_offsets(p, rec, index, usize::MAX).map_err(e)?;
        if comp
            && page_rec_is_user_rec(rec)
            && rec_get_node_ptr_flag(p, rec) == page_is_leaf(p)
        {
            return Err(format!("node_ptr flag mismatch on rec {rec}"));
        }
        page_rec_validate(p, rec, &offsets)?;
        let heap_no = rec_get_heap_no(p, rec, comp);
        if std::mem::replace(&mut heap_used[heap_no], true) {
            return Err(format!("heap no {heap_no} used twice (rec {rec})"));
        }
        if count >= PAGE_HEAP_NO_USER_LOW && !page_rec_is_supremum(rec) {
            let (orec, ooffs) = old.as_ref().expect("previous record");
            if cmp_rec_rec(p, rec, &offsets, p, *orec, ooffs, index) != 1 {
                return Err(format!(
                    "records in wrong order on page {}: {} / {}",
                    crate::page::page0types::Page::new_checked(p)
                        .map(|x| x.page_no())
                        .unwrap_or(0),
                    rec_print(p, *orec, ooffs),
                    rec_print(p, rec, &offsets)
                ));
            }
        }
        if page_rec_is_user_rec(rec) {
            data_size += offsets.size();
        }
        let start = rec_get_start(rec, &offsets);
        for b in &mut used[start..start + offsets.size()] {
            if std::mem::replace(b, true) {
                return Err(format!("record overlaps another: rec {rec}"));
            }
        }
        let rec_own = rec_get_n_owned(p, rec, comp);
        if rec_own != 0 {
            if rec_own != own_count {
                return Err(format!(
                    "wrong owned count {rec_own}, {own_count}"
                ));
            }
            if page_dir_slot_get_rec(p, slot_no) != rec {
                return Err(format!(
                    "dir slot {slot_no} does not point to right rec {rec}"
                ));
            }
            page_dir_slot_check(p, slot_no)?;
            own_count = 0;
            if !page_rec_is_supremum(rec) {
                slot_no += 1;
            }
        }
        if page_rec_is_supremum(rec) {
            break;
        }
        count += 1;
        own_count += 1;
        old = Some((rec, offsets));
        rec = page_rec_get_next(p, rec).map_err(e)?;
    }
    if rec_get_n_owned(p, rec, comp) == 0 {
        return Err("n owned is zero".into());
    }
    if slot_no != n_slots - 1 {
        return Err(format!("n slots wrong {slot_no} {}", n_slots - 1));
    }
    if page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW != count + 1 {
        return Err(format!(
            "n recs wrong {} {}",
            page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW,
            count + 1
        ));
    }
    if data_size != page_get_data_size(p) {
        return Err(format!(
            "summed data size {data_size}, returned by func {}",
            page_get_data_size(p)
        ));
    }
    let mut rec = page_header_get_field(p, PAGE_FREE);
    while rec != 0 {
        let offsets = rec_get_offsets(p, rec, index, usize::MAX).map_err(e)?;
        page_rec_validate(p, rec, &offsets)?;
        let heap_no = rec_get_heap_no(p, rec, comp);
        if std::mem::replace(&mut heap_used[heap_no], true) {
            return Err(format!(
                "heap no {heap_no} used twice (free rec {rec})"
            ));
        }
        count += 1;
        let start = rec_get_start(rec, &offsets);
        for b in &mut used[start..start + offsets.size()] {
            if std::mem::replace(b, true) {
                return Err(format!(
                    "free record overlaps another: rec {rec}"
                ));
            }
        }
        rec = rec_get_next_offs(p, rec, comp);
    }
    if page_dir_get_n_heap(p) != count + 1 {
        return Err(format!(
            "n heap is wrong {} {}",
            page_dir_get_n_heap(p),
            count + 1
        ));
    }
    if let Some(h) = heap_used.iter().position(|u| !u) {
        return Err(format!("heap no {h} is not used by any record"));
    }
    Ok(())
}

/// `page_header_print`.
pub fn page_header_print(p: &[u8]) -> String {
    let mut s = String::new();
    let _ = write!(
        s,
        "n_dir_slots {}, heap_top {}, n_heap {}, free {}, garbage {}, last_insert {}, \
         direction {}, n_direction {}, n_recs {}, level {}, comp {}",
        page_dir_get_n_slots(p),
        page_header_get_field(p, PAGE_HEAP_TOP),
        page_dir_get_n_heap(p),
        page_header_get_field(p, PAGE_FREE),
        page_header_get_field(p, PAGE_GARBAGE),
        page_header_get_field(p, PAGE_LAST_INSERT),
        page_header_get_field(p, PAGE_DIRECTION),
        page_header_get_field(p, PAGE_N_DIRECTION),
        page_get_n_recs(p),
        page_get_level(p),
        page_is_comp(p),
    );
    s
}

// ---------------------------------------------------------------------------
// Compatibility view for code that formats pages through `Page<B>`.

/// A thin wrapper used by the system tablespace bootstrap
/// (`fsp0sys::index_root_page_init`) to create REDUNDANT index pages.
pub struct IndexPage<B> {
    page: Page<B>,
}

impl<B: AsRef<[u8]>> IndexPage<B> {
    /// Wraps a page that must already be an index page.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        Ok(IndexPage { page: Page::new_checked(buf)? })
    }

    /// The wrapped page.
    pub fn page(&self) -> &Page<B> {
        &self.page
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> IndexPage<B> {
    /// `page_create(.., comp = dict_table_is_comp(index->table))`. The
    /// dictionary's [`Index`] only describes REDUNDANT tables.
    pub fn page_create(
        mut page: Page<B>,
        _index: &Index,
    ) -> Result<Self, DbErr> {
        page_create(page.as_bytes_mut(), false)?;
        Ok(IndexPage { page })
    }

    /// The wrapped page, mutably.
    pub(crate) fn page_mut(&mut self) -> &mut Page<B> {
        &mut self.page
    }
}

/// Copies `src` and returns it; used where 1.0.6 reads one page while
/// writing another one of the same mini-transaction.
pub fn page_snapshot(src: &[u8]) -> Vec<u8> {
    src.to_vec()
}

/// Used by [`crate::page::page0cur`] for the copy helper.
pub(crate) fn copy_rec_to(
    dst: &mut [u8],
    dst_start: usize,
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> Result<usize, DbErr> {
    rec_copy(dst, dst_start, src, rec, offsets)
}
