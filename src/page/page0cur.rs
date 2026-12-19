//! The page cursor (`page/page0cur.c`, `include/page0cur.ic`): searching
//! a page, and inserting and deleting single records.
//!
//! A page cursor is a record offset on a page frame; the functions take
//! the frame explicitly. Insertion follows 1.0.6 exactly, so pages built
//! by this crate are byte-identical to pages built by 1.0.6 for the same
//! sequence of operations:
//!
//! - space is taken from the head of the free list if the first free
//!   record is large enough, otherwise from the top of the heap
//!   (`page_mem_alloc_heap`), which hands out the next heap number from
//!   `PAGE_N_HEAP`;
//! - `PAGE_LAST_INSERT`, `PAGE_DIRECTION` and `PAGE_N_DIRECTION` record
//!   the insert pattern that the B-tree split heuristics use;
//! - the owner of the new record's directory slot gets one more record,
//!   and a slot owning more than `PAGE_DIR_SLOT_MAX_N_OWNED` is split.

use crate::{
    data::data0types::DTuple,
    innodb::innodb0types::{
        DbErr,
        IbSearchMode::{IbCurG, IbCurGe, IbCurL, IbCurLe, IbCurrUnSupp},
    },
    page::page0page::{
        MovedRecs, PAGE_DIR_SLOT_MAX_N_OWNED, PAGE_DIR_SLOT_MIN_N_OWNED,
        PAGE_DIRECTION, PAGE_FREE, PAGE_HEAP_NO_USER_LOW, PAGE_HEAP_TOP,
        PAGE_LAST_INSERT, PAGE_LEFT, PAGE_N_DIRECTION, PAGE_N_RECS,
        PAGE_NEW_SUPREMUM_END, PAGE_NO_DIRECTION, PAGE_OLD_SUPREMUM_END,
        PAGE_RIGHT, page_dir_balance_slot, page_dir_find_owner_slot,
        page_dir_get_n_slots, page_dir_set_n_heap, page_dir_set_n_slots,
        page_dir_slot_get_n_owned, page_dir_slot_get_rec,
        page_dir_slot_set_n_owned, page_dir_slot_set_rec, page_dir_split_slot,
        page_get_infimum_rec, page_get_n_recs, page_get_supremum_rec,
        page_header_get_field, page_header_set_field, page_is_comp,
        page_mem_alloc_free, page_mem_alloc_heap, page_mem_free,
        page_rec_find_owner_rec, page_rec_get_next, page_rec_is_infimum,
        page_rec_is_supremum, page_rec_set_next,
    },
    rem::{
        rem0cmp::cmp_dtuple_rec_with_match,
        rem0rec::{
            RecOffsets, rec_convert_dtuple_to_owned, rec_copy,
            rec_get_heap_no, rec_get_n_owned, rec_get_offsets,
            rec_set_heap_no, rec_set_n_owned, rec_set_next_offs,
        },
        rem0types::IndexDef,
    },
};
use crate::{
    log::{
        log0apply::{mlog_index_desc, page_cur_insert_rec_write_log},
        log0recv::{InsertRec, MlogBody},
    },
    mtr::mtr0types::MlogType,
    page::page0types::PageRedo,
};

/// The body of `MLOG_(COMP_)REC_INSERT` / one short insert of
/// `MLOG_(COMP_)LIST_END_COPY_CREATED` for `insert_rec` after
/// `cursor_rec` (`page_cur_insert_rec_write_log`).
fn insert_log(
    p: &[u8],
    insert_rec: usize,
    cursor_rec: usize,
    index: &IndexDef,
    short: bool,
) -> Result<InsertRec, DbErr> {
    page_cur_insert_rec_write_log(p, insert_rec, cursor_rec, index, short)
        .map_err(|_| DbErr::Corruption)
}

/// `PAGE_CUR_UNSUPP`.
pub const PAGE_CUR_UNSUPP: usize = IbCurrUnSupp as usize;
/// `PAGE_CUR_G`: the first record greater than the key.
pub const PAGE_CUR_G: usize = IbCurG as usize;
/// `PAGE_CUR_GE`: the first record greater than or equal to the key.
pub const PAGE_CUR_GE: usize = IbCurGe as usize;
/// `PAGE_CUR_L`: the last record less than the key.
pub const PAGE_CUR_L: usize = IbCurL as usize;
/// `PAGE_CUR_LE`: the last record less than or equal to the key.
pub const PAGE_CUR_LE: usize = IbCurLe as usize;

/// The match state of a search: fields and bytes matched with the upper
/// and the lower limit record (`iup_matched_fields`, ...).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatchCache {
    /// Fields matched with the upper limit record.
    pub up_fields: usize,
    /// Bytes matched in the first non-matching field of the upper limit.
    pub up_bytes: usize,
    /// Fields matched with the lower limit record.
    pub low_fields: usize,
    /// Bytes matched in the first non-matching field of the lower limit.
    pub low_bytes: usize,
}

/// `ut_pair_min`.
#[inline]
fn pair_min(a: (usize, usize), b: (usize, usize)) -> (usize, usize) {
    if a.0 < b.0 || (a.0 == b.0 && a.1 < b.1) { a } else { b }
}

/// `page_cur_search_with_match`: binary search over the directory, then a
/// linear search in the slot, for the position of `tuple` in `mode`.
/// `m` gives the known matches on entry and the final ones on return.
/// Returns the record the cursor is positioned on.
pub fn page_cur_search_with_match(
    p: &[u8],
    index: &IndexDef,
    tuple: &DTuple,
    mode: usize,
    m: &mut MatchCache,
) -> Result<usize, DbErr> {
    debug_assert!(matches!(
        mode,
        PAGE_CUR_L | PAGE_CUR_LE | PAGE_CUR_G | PAGE_CUR_GE
    ));
    let n_cmp = tuple.n_fields_cmp;
    let low_on_equal = mode == PAGE_CUR_G || mode == PAGE_CUR_LE;
    let mut up = (m.up_fields, m.up_bytes);
    let mut low = (m.low_fields, m.low_bytes);

    let mut low_slot = 0;
    let mut up_slot = page_dir_get_n_slots(p) - 1;
    while up_slot - low_slot > 1 {
        let mid = (low_slot + up_slot) / 2;
        let mid_rec = page_dir_slot_get_rec(p, mid);
        let (mut cf, mut cb) = pair_min(low, up);
        let offsets = rec_get_offsets(p, mid_rec, index, n_cmp)?;
        let cmp = cmp_dtuple_rec_with_match(
            index.cmp, tuple, p, mid_rec, &offsets, &mut cf, &mut cb,
        );
        if cmp > 0 || (cmp == 0 && low_on_equal) {
            low_slot = mid;
            low = (cf, cb);
        } else {
            up_slot = mid;
            up = (cf, cb);
        }
    }
    let mut low_rec = page_dir_slot_get_rec(p, low_slot);
    let mut up_rec = page_dir_slot_get_rec(p, up_slot);
    let mut steps = 0;
    loop {
        let mid_rec = page_rec_get_next(p, low_rec)?;
        if mid_rec == up_rec {
            break;
        }
        steps += 1;
        if steps > 2 * PAGE_DIR_SLOT_MAX_N_OWNED + 2 {
            return Err(DbErr::Corruption);
        }
        let (mut cf, mut cb) = pair_min(low, up);
        let offsets = rec_get_offsets(p, mid_rec, index, n_cmp)?;
        let cmp = cmp_dtuple_rec_with_match(
            index.cmp, tuple, p, mid_rec, &offsets, &mut cf, &mut cb,
        );
        if cmp > 0 || (cmp == 0 && low_on_equal) {
            low_rec = mid_rec;
            low = (cf, cb);
        } else {
            up_rec = mid_rec;
            up = (cf, cb);
        }
    }
    m.up_fields = up.0;
    m.up_bytes = up.1;
    m.low_fields = low.0;
    m.low_bytes = low.1;
    Ok(if mode <= PAGE_CUR_GE { up_rec } else { low_rec })
}

/// `page_cur_search`.
pub fn page_cur_search(
    p: &[u8],
    index: &IndexDef,
    tuple: &DTuple,
    mode: usize,
) -> Result<usize, DbErr> {
    let mut m = MatchCache::default();
    page_cur_search_with_match(p, index, tuple, mode, &mut m)
}

/// `page_cur_move_to_next`.
pub fn page_cur_move_to_next(p: &[u8], rec: usize) -> Result<usize, DbErr> {
    page_rec_get_next(p, rec)
}

/// `page_cur_move_to_prev`.
pub fn page_cur_move_to_prev(p: &[u8], rec: usize) -> Result<usize, DbErr> {
    crate::page::page0page::page_rec_get_prev(p, rec)
}

/// `LCG_a` of `page_cur_lcg_prng`.
const LCG_A: u64 = 1_103_515_245;
/// `LCG_c` of `page_cur_lcg_prng`.
const LCG_C: u64 = 12_345;

/// The state of `page_cur_lcg_prng`; `None` until the first call seeds it.
static LCG_CURRENT: std::sync::Mutex<Option<u64>> =
    std::sync::Mutex::new(None);

/// One step of the linear congruential generator of `page_cur_lcg_prng`
/// (`a * x + c` modulo 2^64).
pub fn page_cur_lcg_next(x: u64) -> u64 {
    LCG_A.wrapping_mul(x).wrapping_add(LCG_C)
}

/// `page_cur_lcg_prng`: a process-wide linear congruential generator,
/// seeded on first use with the current time in microseconds
/// (`ut_time_us`).
// ref: page/page0cur.c page_cur_lcg_prng
pub fn page_cur_lcg_prng() -> u64 {
    let mut cur = LCG_CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    let x = cur.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64)
    });
    let next = page_cur_lcg_next(x);
    *cur = Some(next);
    next
}

/// The body of `page_cur_open_on_rnd_user_rec` for the random value
/// `rnd`: the infimum if the page has no user records, otherwise the
/// user record number `rnd % n_recs` (counted from 0).
pub fn page_cur_open_on_nth_rnd_user_rec(
    p: &[u8],
    rnd: u64,
) -> Result<usize, DbErr> {
    let mut rec = page_get_infimum_rec(p);
    let n_recs = page_get_n_recs(p) as u64;
    if n_recs == 0 {
        return Ok(rec);
    }
    let mut n = rnd % n_recs;
    loop {
        rec = page_cur_move_to_next(p, rec)?;
        if n == 0 {
            return Ok(rec);
        }
        n -= 1;
    }
}

/// `page_cur_open_on_rnd_user_rec`: a randomly chosen user record of the
/// page, or the infimum if it has none.
// ref: page/page0cur.c page_cur_open_on_rnd_user_rec
pub fn page_cur_open_on_rnd_user_rec(p: &[u8]) -> Result<usize, DbErr> {
    if page_get_n_recs(p) == 0 {
        // 1.0.6 returns before drawing a number.
        return Ok(page_get_infimum_rec(p));
    }
    page_cur_open_on_nth_rnd_user_rec(p, page_cur_lcg_prng())
}

/// `page_cur_insert_rec_low`: inserts a copy of the record `rec` of `src`
/// (with `offsets`) after `current_rec` on `p`. Returns the new record,
/// or `None` if it does not fit. The cursor stays on `current_rec`.
pub fn page_cur_insert_rec_low(
    p: &mut [u8],
    current_rec: usize,
    index: &IndexDef,
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> Result<Option<usize>, DbErr> {
    let comp = page_is_comp(p);
    if comp != index.comp || page_rec_is_supremum(current_rec) {
        return Err(DbErr::Corruption);
    }
    let rec_size = offsets.size();

    // 2. Space from the free list or the heap.
    let free_rec = page_header_get_field(p, PAGE_FREE);
    let mut alloc = None;
    if free_rec != 0 {
        let foffsets = rec_get_offsets(p, free_rec, index, usize::MAX)?;
        if foffsets.size() >= rec_size {
            let insert_buf = free_rec - foffsets.extra_size();
            let heap_no = rec_get_heap_no(p, free_rec, comp);
            let next =
                crate::rem::rem0rec::rec_get_next_offs(p, free_rec, comp);
            page_mem_alloc_free(p, next, rec_size);
            alloc = Some((insert_buf, heap_no));
        }
    }
    let (insert_buf, heap_no) = match alloc {
        Some(a) => a,
        None => match page_mem_alloc_heap(p, rec_size) {
            Some(a) => a,
            None => return Ok(None),
        },
    };

    // 3. Create the record.
    let insert_rec = rec_copy(p, insert_buf, src, rec, offsets)?;

    // 4. Link it.
    let next_rec = page_rec_get_next(p, current_rec)?;
    page_rec_set_next(p, insert_rec, next_rec);
    page_rec_set_next(p, current_rec, insert_rec);
    let n = page_get_n_recs(p);
    page_header_set_field(p, PAGE_N_RECS, n + 1);

    // 5. n_owned and heap_no.
    rec_set_n_owned(p, insert_rec, comp, 0);
    rec_set_heap_no(p, insert_rec, comp, heap_no);

    // 6. The last insertion info.
    let last_insert = page_header_get_field(p, PAGE_LAST_INSERT);
    let direction = page_header_get_field(p, PAGE_DIRECTION);
    let n_direction = page_header_get_field(p, PAGE_N_DIRECTION);
    if last_insert == 0 {
        page_header_set_field(p, PAGE_DIRECTION, PAGE_NO_DIRECTION);
        page_header_set_field(p, PAGE_N_DIRECTION, 0);
    } else if last_insert == current_rec && direction != PAGE_LEFT {
        page_header_set_field(p, PAGE_DIRECTION, PAGE_RIGHT);
        page_header_set_field(p, PAGE_N_DIRECTION, n_direction + 1);
    } else if next_rec == last_insert && direction != PAGE_RIGHT {
        page_header_set_field(p, PAGE_DIRECTION, PAGE_LEFT);
        page_header_set_field(p, PAGE_N_DIRECTION, n_direction + 1);
    } else {
        page_header_set_field(p, PAGE_DIRECTION, PAGE_NO_DIRECTION);
        page_header_set_field(p, PAGE_N_DIRECTION, 0);
    }
    page_header_set_field(p, PAGE_LAST_INSERT, insert_rec);

    // 7./8. The owner record; split its slot if it owns too many.
    let owner = page_rec_find_owner_rec(p, insert_rec)?;
    let n_owned = rec_get_n_owned(p, owner, comp);
    rec_set_n_owned(p, owner, comp, n_owned + 1);
    if n_owned == PAGE_DIR_SLOT_MAX_N_OWNED {
        let slot = page_dir_find_owner_slot(p, owner)?;
        page_dir_split_slot(p, slot)?;
    }
    Ok(Some(insert_rec))
}

/// [`page_cur_insert_rec_low`] followed by
/// `page_cur_insert_rec_write_log`: the insert is described to `r` by an
/// `MLOG_(COMP_)REC_INSERT` record.
pub fn page_cur_insert_rec_logged(
    p: &mut [u8],
    current_rec: usize,
    index: &IndexDef,
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
    r: &mut dyn PageRedo,
) -> Result<Option<usize>, DbErr> {
    let ins =
        page_cur_insert_rec_low(p, current_rec, index, src, rec, offsets)?;
    if let Some(ins) = ins
        && r.enabled()
    {
        let body = insert_log(p, ins, current_rec, index, false)?;
        r.log(
            if index.comp {
                MlogType::MLogCompRecInsert
            } else {
                MlogType::MLogRecInsert
            },
            MlogBody::RecInsert { index: mlog_index_desc(index), rec: body },
        );
    }
    Ok(ins)
}

/// `page_cur_tuple_insert`: converts `tuple` to a record and inserts it
/// after `current_rec`, described to `r`. Returns the new record, or
/// `None` if it does not fit.
pub fn page_cur_tuple_insert_logged(
    p: &mut [u8],
    current_rec: usize,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
    r: &mut dyn PageRedo,
) -> Result<Option<usize>, DbErr> {
    let (buf, rec) = rec_convert_dtuple_to_owned(index, tuple, n_ext)?;
    let offsets = rec_get_offsets(&buf, rec, index, usize::MAX)?;
    page_cur_insert_rec_logged(p, current_rec, index, &buf, rec, &offsets, r)
}

/// `page_copy_rec_list_end_to_created_page`: copies the records from
/// `rec` onwards of `src` to the empty page `dst`, laying them out
/// consecutively and building the directory directly, exactly as 1.0.6,
/// described to `r` by one
/// `MLOG_(COMP_)LIST_END_COPY_CREATED` record holding a short insert
/// record per copied record (written in the same state of the page as
/// 1.0.6 writes them).
pub fn page_copy_rec_list_end_to_created_page_logged(
    dst: &mut [u8],
    src: &[u8],
    mut rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<MovedRecs, DbErr> {
    let mut recs = Vec::new();
    let comp = page_is_comp(dst);
    if page_rec_is_infimum(rec) {
        rec = page_rec_get_next(src, rec)?;
    }
    let mut moved = Vec::new();
    if page_rec_is_supremum(rec) {
        return Ok(moved);
    }
    let mut prev_rec = page_get_infimum_rec(dst);
    let mut heap_top =
        if comp { PAGE_NEW_SUPREMUM_END } else { PAGE_OLD_SUPREMUM_END };
    let mut count = 0;
    let mut slot_index = 0;
    let mut n_recs = 0;
    let half = PAGE_DIR_SLOT_MAX_N_OWNED.div_ceil(2);
    let mut insert_rec;
    loop {
        let offsets = rec_get_offsets(src, rec, index, usize::MAX)?;
        insert_rec = rec_copy(dst, heap_top, src, rec, &offsets)?;
        rec_set_next_offs(dst, prev_rec, comp, insert_rec);
        rec_set_n_owned(dst, insert_rec, comp, 0);
        rec_set_heap_no(dst, insert_rec, comp, PAGE_HEAP_NO_USER_LOW + n_recs);
        moved.push((
            rec_get_heap_no(src, rec, comp),
            PAGE_HEAP_NO_USER_LOW + n_recs,
        ));
        count += 1;
        n_recs += 1;
        if count == half {
            slot_index += 1;
            page_dir_slot_set_rec(dst, slot_index, insert_rec);
            page_dir_slot_set_n_owned(dst, slot_index, count);
            count = 0;
        }
        heap_top += offsets.size();
        if heap_top >= dst.len() {
            return Err(DbErr::Corruption);
        }
        if r.enabled() {
            recs.push(insert_log(dst, insert_rec, prev_rec, index, true)?);
        }
        prev_rec = insert_rec;
        rec = page_rec_get_next(src, rec)?;
        if page_rec_is_supremum(rec) {
            break;
        }
    }
    if slot_index > 0 && count + 1 + half <= PAGE_DIR_SLOT_MAX_N_OWNED {
        // Merge the last two slots, imitating page_cur_insert_rec.
        count += half;
        page_dir_slot_set_n_owned(dst, slot_index, 0);
        slot_index -= 1;
    }
    let sup = page_get_supremum_rec(dst);
    rec_set_next_offs(dst, insert_rec, comp, sup);
    page_dir_slot_set_rec(dst, 1 + slot_index, sup);
    page_dir_slot_set_n_owned(dst, 1 + slot_index, count + 1);
    page_dir_set_n_slots(dst, 2 + slot_index);
    page_header_set_field(dst, PAGE_HEAP_TOP, heap_top);
    page_dir_set_n_heap(dst, PAGE_HEAP_NO_USER_LOW + n_recs);
    page_header_set_field(dst, PAGE_N_RECS, n_recs);
    page_header_set_field(dst, PAGE_LAST_INSERT, 0);
    page_header_set_field(dst, PAGE_DIRECTION, PAGE_NO_DIRECTION);
    page_header_set_field(dst, PAGE_N_DIRECTION, 0);
    if r.enabled() {
        r.log(
            if index.comp {
                MlogType::MLogCompListEndCopyCreated
            } else {
                MlogType::MLogListEndCopyCreated
            },
            MlogBody::ListEndCopyCreated {
                index: mlog_index_desc(index),
                recs,
            },
        );
    }
    Ok(moved)
}

/// [`page_cur_delete_rec`] preceded by `page_cur_delete_rec_write_log`
/// (`MLOG_(COMP_)REC_DELETE`).
pub fn page_cur_delete_rec_logged(
    p: &mut [u8],
    current_rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
    r: &mut dyn PageRedo,
) -> Result<usize, DbErr> {
    if r.enabled() {
        r.log(
            if index.comp {
                MlogType::MLogCompRecDelete
            } else {
                MlogType::MLogRecDelete
            },
            MlogBody::RecDelete {
                index: mlog_index_desc(index),
                offset: current_rec as u16,
            },
        );
    }
    page_cur_delete_rec(p, current_rec, index, offsets)
}

/// `page_cur_delete_rec`: deletes the user record `current_rec` and
/// returns its successor (where the cursor moves). The caller increments
/// the modify clock.
pub fn page_cur_delete_rec(
    p: &mut [u8],
    current_rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
) -> Result<usize, DbErr> {
    let _ = index;
    if !crate::page::page0page::page_rec_is_user_rec(current_rec) {
        return Err(DbErr::Corruption);
    }
    let cur_slot_no = page_dir_find_owner_slot(p, current_rec)?;
    if cur_slot_no == 0 {
        return Err(DbErr::Corruption);
    }
    let cur_n_owned = page_dir_slot_get_n_owned(p, cur_slot_no);

    // 1. Reset the last insert info.
    page_header_set_field(p, PAGE_LAST_INSERT, 0);

    // 2. Predecessor and successor.
    let mut rec = page_dir_slot_get_rec(p, cur_slot_no - 1);
    let mut prev_rec = None;
    let mut steps = 0;
    while rec != current_rec {
        prev_rec = Some(rec);
        rec = page_rec_get_next(p, rec)?;
        steps += 1;
        if steps > 2 * PAGE_DIR_SLOT_MAX_N_OWNED + 2 {
            return Err(DbErr::Corruption);
        }
    }
    let prev_rec = prev_rec.ok_or(DbErr::Corruption)?;
    let next_rec = page_rec_get_next(p, current_rec)?;

    // 3. Unlink.
    page_rec_set_next(p, prev_rec, next_rec);

    // 4./5. The slot.
    if current_rec == page_dir_slot_get_rec(p, cur_slot_no) {
        page_dir_slot_set_rec(p, cur_slot_no, prev_rec);
    }
    page_dir_slot_set_n_owned(p, cur_slot_no, cur_n_owned - 1);

    // 6. Free the space.
    page_mem_free(p, current_rec, offsets);

    // 7. Rebalance.
    if cur_n_owned <= PAGE_DIR_SLOT_MIN_N_OWNED {
        page_dir_balance_slot(p, cur_slot_no)?;
    }
    Ok(next_rec)
}
