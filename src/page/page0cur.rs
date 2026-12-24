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

use std::cmp::Ordering;

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    data::data0types::DTuple,
    innodb::innodb0types::{
        DbErr,
        IbSearchMode::{IbCurG, IbCurGe, IbCurL, IbCurLe, IbCurrUnSupp},
    },
    page::page0page::{
        IndexPage, MovedRecs, PAGE_DIR_SLOT_MAX_N_OWNED,
        PAGE_DIR_SLOT_MIN_N_OWNED, PAGE_DIRECTION, PAGE_HEAP_NO_USER_LOW,
        PAGE_LAST_INSERT, PAGE_LEFT, PAGE_N_DIRECTION, PAGE_N_RECS,
        PAGE_NEW_INFIMUM, PAGE_NEW_SUPREMUM_END, PAGE_NO_DIRECTION,
        PAGE_OLD_SUPREMUM_END, PAGE_RIGHT, PageDir, ReorgMap,
        page_dir_balance_slot, page_dir_find_owner_slot, page_dir_get_n_slots,
        page_dir_set_n_heap, page_dir_set_n_slots, page_dir_set_prefixes,
        page_dir_slot_get_n_owned, page_dir_slot_get_rec,
        page_dir_slot_set_n_owned, page_dir_slot_set_ptr,
        page_dir_slot_set_rec, page_dir_split_slot, page_get_infimum_rec,
        page_get_n_recs, page_get_supremum_rec, page_has_prefixes,
        page_header_set_field_zip, page_is_comp, page_is_leaf,
        page_mem_alloc_free, page_mem_alloc_heap, page_mem_free,
        page_rec_find_owner_rec, page_rec_get_n_recs_before,
        page_rec_get_next, page_rec_is_infimum, page_rec_is_supremum,
        page_rec_set_next, page_shared_prefix_add, page_zip_reorganize,
    },
    page::page0zip::{
        PageZipDes, page_zip_available, page_zip_compress,
        page_zip_decompress_low, page_zip_dir_add_slot, page_zip_dir_insert,
        page_zip_write_rec,
    },
    rem::{
        rem0cmp::{TupleKey, cmp_dtuple_rec_with_match},
        rem0key::cmp_key,
        rem0rec::{
            REC_INFO_MIN_REC_FLAG, REC_N_OLD_EXTRA_BYTES, REC_NODE_PTR_SIZE,
            RecOffsets, rec_convert_dtuple_to_owned, rec_copy,
            rec_get_heap_no, rec_get_info_bits, rec_get_n_owned,
            rec_get_offsets, rec_set_heap_no, rec_set_n_owned,
            rec_set_n_owned_new, rec_set_next_offs,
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
    page::page0types::{PageRedo, PageWrite, Unlogged, set},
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

/// `DATA_TRX_ID_LEN + DATA_ROLL_PTR_LEN`.
const TRX_ROLL_PTR_LEN: usize = 13;

/// `dict_index_get_sys_col_pos(index, DATA_TRX_ID)` of a clustered index.
fn trx_id_col(index: &IndexDef) -> usize {
    crate::page::page0zip::trx_id_col(index)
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
    let key = TupleKey::new(index, tuple)?;
    page_cur_search_with_key(p, index, tuple, key.as_ref(), mode, m)
}

/// [`page_cur_search_with_match`] for a caller that searches several
/// pages for `tuple`: `key` is its [`TupleKey::new`].
pub fn page_cur_search_with_key(
    p: &[u8],
    index: &IndexDef,
    tuple: &DTuple,
    key: Option<&TupleKey>,
    mode: usize,
    m: &mut MatchCache,
) -> Result<usize, DbErr> {
    debug_assert!(matches!(
        mode,
        PAGE_CUR_L | PAGE_CUR_LE | PAGE_CUR_G | PAGE_CUR_GE
    ));
    match key {
        Some(key) => search_normalized(p, index, tuple, key, mode, m),
        None => search_typed(p, index, tuple, mode, m),
    }
}

/// The search that compares field by field, by type.
pub(super) fn search_typed(
    p: &[u8],
    index: &IndexDef,
    tuple: &DTuple,
    mode: usize,
    m: &mut MatchCache,
) -> Result<usize, DbErr> {
    let n_cmp = tuple.n_fields_cmp;
    let low_on_equal = mode == PAGE_CUR_G || mode == PAGE_CUR_LE;
    let mut up = (m.up_fields, m.up_bytes);
    let mut low = (m.low_fields, m.low_bytes);

    let dir = PageDir::of(p);
    let mut low_slot = 0;
    let mut up_slot = page_dir_get_n_slots(p) - 1;
    while up_slot - low_slot > 1 {
        let mid = (low_slot + up_slot) / 2;
        let mid_rec = dir.slot_get_rec(p, mid);
        let (mut cf, mut cb) = pair_min(low, up);
        let offsets = rec_get_offsets(p, mid_rec, index, n_cmp)?;
        let cmp = cmp_dtuple_rec_with_match(
            tuple, p, mid_rec, &offsets, &mut cf, &mut cb,
        );
        if cmp > 0 || (cmp == 0 && low_on_equal) {
            low_slot = mid;
            low = (cf, cb);
        } else {
            up_slot = mid;
            up = (cf, cb);
        }
    }
    let mut low_rec = dir.slot_get_rec(p, low_slot);
    let mut up_rec = dir.slot_get_rec(p, up_slot);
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
            tuple, p, mid_rec, &offsets, &mut cf, &mut cb,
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

/// The search in a normalised index. It gives the record and matches of
/// [`search_typed`], but compares the key as one byte string and needs no
/// record offsets.
fn search_normalized(
    p: &[u8],
    index: &IndexDef,
    tuple: &DTuple,
    key: &TupleKey,
    mode: usize,
    m: &mut MatchCache,
) -> Result<usize, DbErr> {
    let low_on_equal = mode == PAGE_CUR_G || mode == PAGE_CUR_LE;
    let tuple_is_min = tuple.info_bits as u8 & REC_INFO_MIN_REC_FLAG != 0;
    let bytes = key.bytes();
    // Whether the last field of the tuple is a whole value; set when all
    // bytes of the key match.
    let mut complete = false;

    // Whether `rec` is a lower limit, and the number of bytes matched.
    let mut cmp = |rec: usize| {
        if rec < REC_N_OLD_EXTRA_BYTES || rec > p.len() {
            return Err(DbErr::Corruption);
        }
        let info = rec_get_info_bits(p, rec, index.comp);
        if info & REC_INFO_MIN_REC_FLAG != 0 {
            return Ok((!tuple_is_min || low_on_equal, 0));
        } else if tuple_is_min {
            return Ok((false, 0));
        }
        let (order, n) = cmp_key(bytes, &p[rec..]);
        let is_low = match order {
            Ordering::Less => false,
            Ordering::Greater => true,
            Ordering::Equal => {
                complete = key.is_complete(p, rec, index);
                complete && low_on_equal
            }
        };
        Ok((is_low, n))
    };

    let n_slots = page_dir_get_n_slots(p);
    let dir = PageDir::of(p);
    if !(2..=dir.max_slots()).contains(&n_slots) {
        return Err(DbErr::Corruption);
    }
    let mut low_slot = 0;
    let mut up_slot = n_slots - 1;
    let mut low_rec = dir.slot_get_rec(p, low_slot);
    let mut up_rec = dir.slot_get_rec(p, up_slot);
    if low_rec < REC_N_OLD_EXTRA_BYTES || low_rec > p.len() {
        return Err(DbErr::Corruption);
    }
    // Bytes matched with the limit records, if they are not those of the
    // caller.
    let (mut low, mut up) = (None, None);
    let mut steps = 0;
    // First halve the directory, then walk through the slot that is left.
    // One loop, so that the comparison is inlined.
    loop {
        let mid_slot = (low_slot + up_slot) / 2;
        let in_slot = mid_slot == low_slot;
        let mid_rec = if in_slot {
            page_rec_get_next(p, low_rec)?
        } else {
            dir.slot_get_rec(p, mid_slot)
        };
        if in_slot {
            if mid_rec == up_rec {
                break;
            }
            steps += 1;
            if steps > 2 * PAGE_DIR_SLOT_MAX_N_OWNED + 2 {
                return Err(DbErr::Corruption);
            }
        }
        let (is_low, n) = cmp(mid_rec)?;
        if is_low {
            (low_slot, low_rec, low) = (mid_slot, mid_rec, Some(n));
        } else {
            if !in_slot {
                up_slot = mid_slot;
            }
            (up_rec, up) = (mid_rec, Some(n));
        }
    }
    if let Some(n) = up {
        (m.up_fields, m.up_bytes) = key.matched_fields(tuple, n, complete);
    }
    if let Some(n) = low {
        (m.low_fields, m.low_bytes) = key.matched_fields(tuple, n, complete);
    }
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
    // A simulation has a generator of its own, with a seed.
    #[cfg(all(any(test, feature = "test-hooks"), target_os = "linux"))]
    if let Some(x) = crate::tests::test0sim::lcg_step(page_cur_lcg_next) {
        return x;
    }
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
    let free_rec = usize::from(IndexPage::of(p).page.free.get());
    let mut alloc = None;
    if free_rec != 0 {
        let foffsets = rec_get_offsets(p, free_rec, index, usize::MAX)?;
        if foffsets.size() >= rec_size {
            let insert_buf = free_rec - foffsets.extra_size();
            let heap_no = rec_get_heap_no(p, free_rec, comp);
            let next =
                crate::rem::rem0rec::rec_get_next_offs(p, free_rec, comp);
            page_mem_alloc_free(p, None, next, rec_size);
            alloc = Some((insert_buf, heap_no));
        }
    }
    let (insert_buf, heap_no) = match alloc {
        Some(a) => a,
        None => match page_mem_alloc_heap(p, None, rec_size) {
            Some(a) => a,
            None => return Ok(None),
        },
    };

    // 3. Create the record.
    let insert_rec = rec_copy(p, insert_buf, src, rec, offsets)?;

    let n = page_get_n_recs(p);
    if page_has_prefixes(p) {
        let cut = page_shared_prefix_add(p, insert_rec, index, n == 0)?;
        #[cfg(test)]
        let cut = cut && !is_planted(Plant::SlotsNotComputedAgain);
        if cut {
            page_dir_set_prefixes(p, index)?;
        }
    }

    // 4. Link it.
    let next_rec = page_rec_get_next(p, current_rec)?;
    page_rec_set_next(p, insert_rec, next_rec);
    page_rec_set_next(p, current_rec, insert_rec);
    set!(Unlogged(p), IndexPage, page.n_recs, (n + 1) as u16);

    // 5. n_owned and heap_no.
    rec_set_n_owned(p, insert_rec, comp, 0);
    rec_set_heap_no(p, insert_rec, comp, heap_no);

    // 6. The last insertion info.
    let h = &IndexPage::of(p).page;
    let last_insert = usize::from(h.last_insert.get());
    let direction = usize::from(h.direction.get());
    let n_direction = usize::from(h.n_direction.get());
    let mut w = Unlogged(&mut *p);
    if last_insert == 0 {
        set!(w, IndexPage, page.direction, PAGE_NO_DIRECTION as u16);
        set!(w, IndexPage, page.n_direction, 0u16);
    } else if last_insert == current_rec && direction != PAGE_LEFT {
        set!(w, IndexPage, page.direction, PAGE_RIGHT as u16);
        set!(w, IndexPage, page.n_direction, (n_direction + 1) as u16);
    } else if next_rec == last_insert && direction != PAGE_RIGHT {
        set!(w, IndexPage, page.direction, PAGE_LEFT as u16);
        set!(w, IndexPage, page.n_direction, (n_direction + 1) as u16);
    } else {
        set!(w, IndexPage, page.direction, PAGE_NO_DIRECTION as u16);
        set!(w, IndexPage, page.n_direction, 0u16);
    }
    set!(w, IndexPage, page.last_insert, insert_rec as u16);

    // 7./8. The owner record; split its slot if it owns too many.
    let owner = page_rec_find_owner_rec(p, insert_rec)?;
    let n_owned = rec_get_n_owned(p, owner, comp);
    rec_set_n_owned(p, owner, comp, n_owned + 1);
    if n_owned == PAGE_DIR_SLOT_MAX_N_OWNED {
        let slot = page_dir_find_owner_slot(p, owner)?;
        page_dir_split_slot(p, None, slot, index)?;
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

/// A record inserted by [`page_cur_insert_rec_zip`] (or
/// [`page_cur_rec_insert`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageInsert {
    /// The inserted record.
    pub rec: usize,
    /// Set if the compressed page was reorganized to make room
    /// (`page_zip_reorganize`): the heap number map the caller applies
    /// to the record locks of the page (`lock_move_reorganize_page`),
    /// before the lock updates of the insert itself. The cursor record
    /// (`current_rec`) was moved to its new position.
    pub reorganized: Option<ReorgMap>,
}

/// `page_cur_insert_rec_zip_reorg`: after an insert into the
/// uncompressed page `p` only, compress the page, or reorganize and
/// compress it (moving `current_rec` and `rec` to their new positions);
/// if it does not fit, restore `p` from the unchanged `page_zip` and
/// return `None`.
///
/// ref: page/page0cur.c `page_cur_insert_rec_zip_reorg`.
fn page_cur_insert_rec_zip_reorg(
    current_rec: &mut usize,
    p: &mut [u8],
    page_zip: &mut PageZipDes,
    index: &IndexDef,
    rec: usize,
    r: &mut dyn PageRedo,
) -> Result<Option<PageInsert>, DbErr> {
    // Recompress or reorganize and recompress the page.
    if page_zip_compress(page_zip, p, index, Some(&mut *r)) {
        return Ok(Some(PageInsert { rec, reorganized: None }));
    }
    // Before trying to reorganize the page, store the number of
    // preceding records on the page.
    let pos = page_rec_get_n_recs_before(p, rec)?;
    if let Some(map) = page_zip_reorganize(p, page_zip, index, r)? {
        // The page was reorganized: find rec by seeking to pos, and
        // update current_rec.
        let mut cur = PAGE_NEW_INFIMUM;
        for _ in 1..pos {
            cur = page_rec_get_next(p, cur)?;
        }
        *current_rec = cur;
        let rec = page_rec_get_next(p, cur)?;
        return Ok(Some(PageInsert { rec, reorganized: Some(map) }));
    }
    // Out of space: restore the page.
    if !page_zip_decompress_low(page_zip, p, false) {
        return Err(DbErr::Corruption);
    }
    Ok(None)
}

/// `page_cur_insert_rec_zip`: inserts a copy of the record `rec` of
/// `src` (with `offsets`) after `*current_rec` on the compressed page
/// `p` / `page_zip`, as 1.0.6:
///
/// - if the modification log has room (`page_zip_available`), the
///   record is put on the free list head (only if it fits without moving
///   its header) or the heap, both images are updated (dense directory,
///   modification log via `page_zip_write_rec`) and the insert is
///   described to `r` by `MLOG_COMP_REC_INSERT`;
/// - otherwise it is inserted into `p` only and the page is compressed,
///   or reorganized and compressed (`page_zip_reorganize`), logged as
///   `MLOG_ZIP_PAGE_COMPRESS` (no insert record); if that fails `p` is
///   restored and `None` returned.
///
/// Returns `None` if the record does not fit. The cursor stays on the
/// same logical record; `*current_rec` changes if the page was
/// reorganized ([`PageInsert::reorganized`]).
///
/// ref: page/page0cur.c `page_cur_insert_rec_zip`.
#[allow(clippy::too_many_arguments)]
pub fn page_cur_insert_rec_zip(
    p: &mut [u8],
    page_zip: &mut PageZipDes,
    current_rec: &mut usize,
    index: &IndexDef,
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
    r: &mut dyn PageRedo,
) -> Result<Option<PageInsert>, DbErr> {
    if !index.comp || !page_is_comp(p) || page_rec_is_supremum(*current_rec) {
        return Err(DbErr::Corruption);
    }
    let clust = index.is_clust();
    // 1. The size of the physical record.
    let rec_size = offsets.size();

    // 2. Try to find suitable space from page memory management.
    if !page_zip_available(page_zip, clust, rec_size, true) {
        // Try compressing the whole page afterwards.
        let Some(ins) = page_cur_insert_rec_low(
            p,
            *current_rec,
            index,
            src,
            rec,
            offsets,
        )?
        else {
            return Ok(None);
        };
        return page_cur_insert_rec_zip_reorg(
            current_rec,
            p,
            page_zip,
            index,
            ins,
            r,
        );
    }

    let mut free_rec = usize::from(IndexPage::of(p).page.free.get());
    let mut alloc = None;
    if free_rec != 0 {
        // Try to allocate from the head of the free list.
        let foffsets = rec_get_offsets(p, free_rec, index, usize::MAX)?;
        let fsize = foffsets.size();
        let mut insert_buf = free_rec - foffsets.extra_size();
        // On compressed pages, do not relocate records from the free
        // list. If extra_size would grow, use the heap.
        let extra_size_diff =
            offsets.extra_size() as isize - foffsets.extra_size() as isize;
        let fits = if fsize < rec_size {
            false
        } else if extra_size_diff < 0 {
            // Add an offset to the extra_size.
            if (fsize as isize) < rec_size as isize - extra_size_diff {
                false
            } else {
                insert_buf = (insert_buf as isize - extra_size_diff) as usize;
                true
            }
        } else {
            // Do not allow extra_size to grow.
            extra_size_diff == 0
        };
        if fits {
            let heap_no = rec_get_heap_no(p, free_rec, true);
            let next =
                crate::rem::rem0rec::rec_get_next_offs(p, free_rec, true);
            page_mem_alloc_free(p, Some(&mut *page_zip), next, rec_size);
            if !page_is_leaf(p) {
                // Zero out the node pointer of free_rec, in case it will
                // not be overwritten by insert_rec.
                if foffsets.extra_size() + foffsets.data_size() > rec_size {
                    let end = free_rec + foffsets.data_size();
                    p[end - REC_NODE_PTR_SIZE..end].fill(0);
                }
            } else if clust {
                // Zero out DB_TRX_ID and DB_ROLL_PTR of free_rec, in case
                // they will not be overwritten by insert_rec.
                let trx_id_offs = foffsets.nth(trx_id_col(index)).0;
                if TRX_ROLL_PTR_LEN + trx_id_offs + foffsets.extra_size()
                    > rec_size
                {
                    p[free_rec + trx_id_offs
                        ..free_rec + trx_id_offs + TRX_ROLL_PTR_LEN]
                        .fill(0);
                }
            }
            alloc = Some((insert_buf, heap_no));
        }
    }
    let (insert_buf, heap_no) = match alloc {
        Some(a) => a,
        None => {
            free_rec = 0;
            let Some(a) =
                page_mem_alloc_heap(p, Some(&mut *page_zip), rec_size)
            else {
                return Ok(None);
            };
            page_zip_dir_add_slot(page_zip, clust);
            a
        }
    };

    // 3. Create the record.
    let insert_rec = rec_copy(p, insert_buf, src, rec, offsets)?;

    // 4. Insert the record in the linked list of records.
    let next_rec = page_rec_get_next(p, *current_rec)?;
    page_rec_set_next(p, insert_rec, next_rec);
    page_rec_set_next(p, *current_rec, insert_rec);
    let n = page_get_n_recs(p);
    page_header_set_field_zip(p, Some(&mut *page_zip), PAGE_N_RECS, n + 1);

    // 5. n_owned and heap_no of the inserted record.
    rec_set_n_owned(p, insert_rec, true, 0);
    rec_set_heap_no(p, insert_rec, true, heap_no);
    page_zip_dir_insert(
        page_zip,
        *current_rec,
        (free_rec != 0).then_some(free_rec),
        insert_rec,
    );

    // 6. The last insertion info.
    let h = &IndexPage::of(p).page;
    let last_insert = usize::from(h.last_insert.get());
    let direction = usize::from(h.direction.get());
    let n_direction = usize::from(h.n_direction.get());
    let (dir, n_dir) = if last_insert == 0 {
        (PAGE_NO_DIRECTION, 0)
    } else if last_insert == *current_rec && direction != PAGE_LEFT {
        (PAGE_RIGHT, n_direction + 1)
    } else if next_rec == last_insert && direction != PAGE_RIGHT {
        (PAGE_LEFT, n_direction + 1)
    } else {
        (PAGE_NO_DIRECTION, 0)
    };
    page_header_set_field_zip(p, Some(&mut *page_zip), PAGE_DIRECTION, dir);
    page_header_set_field_zip(
        p,
        Some(&mut *page_zip),
        PAGE_N_DIRECTION,
        n_dir,
    );
    page_header_set_field_zip(
        p,
        Some(&mut *page_zip),
        PAGE_LAST_INSERT,
        insert_rec,
    );

    // 7. The owner record; 8. split its slot if it owns too many.
    let owner = page_rec_find_owner_rec(p, insert_rec)?;
    let n_owned = rec_get_n_owned(p, owner, true);
    rec_set_n_owned_new(p, Some(&mut *page_zip), owner, n_owned + 1);
    if n_owned == PAGE_DIR_SLOT_MAX_N_OWNED {
        let slot = page_dir_find_owner_slot(p, owner)?;
        page_dir_split_slot(p, Some(&mut *page_zip), slot, index)?;
    }

    page_zip_write_rec(page_zip, p, insert_rec, index, offsets, true);

    // 9. The log record of the insert.
    if r.enabled() {
        let body = insert_log(p, insert_rec, *current_rec, index, false)?;
        r.log(
            MlogType::MLogCompRecInsert,
            MlogBody::RecInsert { index: mlog_index_desc(index), rec: body },
        );
    }
    Ok(Some(PageInsert { rec: insert_rec, reorganized: None }))
}

/// `page_cur_rec_insert`: inserts a copy of `rec` of `src` after
/// `*current_rec`, on a compressed page ([`page_cur_insert_rec_zip`])
/// or an uncompressed one ([`page_cur_insert_rec_logged`]). Returns
/// `None` if it does not fit.
///
/// ref: include/page0cur.ic `page_cur_rec_insert`.
#[allow(clippy::too_many_arguments)]
pub fn page_cur_rec_insert(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    current_rec: &mut usize,
    index: &IndexDef,
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
    r: &mut dyn PageRedo,
) -> Result<Option<PageInsert>, DbErr> {
    match page_zip {
        Some(z) => page_cur_insert_rec_zip(
            p,
            z,
            current_rec,
            index,
            src,
            rec,
            offsets,
            r,
        ),
        None => Ok(page_cur_insert_rec_logged(
            p,
            *current_rec,
            index,
            src,
            rec,
            offsets,
            r,
        )?
        .map(|rec| PageInsert { rec, reorganized: None })),
    }
}

/// `page_cur_tuple_insert`: converts `tuple` to a record and inserts it
/// after `*current_rec` ([`page_cur_rec_insert`]).
///
/// ref: include/page0cur.ic `page_cur_tuple_insert`.
pub fn page_cur_tuple_insert(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    current_rec: &mut usize,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
    r: &mut dyn PageRedo,
) -> Result<Option<PageInsert>, DbErr> {
    let (buf, rec) = rec_convert_dtuple_to_owned(index, tuple, n_ext)?;
    let offsets = rec_get_offsets(&buf, rec, index, usize::MAX)?;
    page_cur_rec_insert(
        p,
        page_zip,
        current_rec,
        index,
        &buf,
        rec,
        &offsets,
        r,
    )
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
    let prefixes = page_has_prefixes(dst);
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
        if prefixes {
            page_shared_prefix_add(dst, insert_rec, index, n_recs == 0)?;
        }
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
            page_dir_slot_set_ptr(dst, slot_index, insert_rec);
            page_dir_slot_set_n_owned(dst, None, slot_index, count);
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
        page_dir_slot_set_n_owned(dst, None, slot_index, 0);
        slot_index -= 1;
    }
    let sup = page_get_supremum_rec(dst);
    rec_set_next_offs(dst, insert_rec, comp, sup);
    page_dir_slot_set_ptr(dst, 1 + slot_index, sup);
    page_dir_slot_set_n_owned(dst, None, 1 + slot_index, count + 1);
    page_dir_set_n_slots(dst, 2 + slot_index);
    if prefixes {
        // Only now is the shared prefix known.
        page_dir_set_prefixes(dst, index)?;
    }
    set!(Unlogged(dst), IndexPage, page.heap_top, heap_top as u16);
    page_dir_set_n_heap(dst, PAGE_HEAP_NO_USER_LOW + n_recs);
    let mut w = Unlogged(&mut *dst);
    set!(w, IndexPage, page.n_recs, n_recs as u16);
    set!(w, IndexPage, page.last_insert, 0u16);
    set!(w, IndexPage, page.direction, PAGE_NO_DIRECTION as u16);
    set!(w, IndexPage, page.n_direction, 0u16);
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
/// (`MLOG_(COMP_)REC_DELETE`, also on a compressed page).
pub fn page_cur_delete_rec_logged(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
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
    page_cur_delete_rec(p, page_zip, current_rec, index, offsets)
}

/// `page_cur_delete_rec`: deletes the user record `current_rec` and
/// returns its successor (where the cursor moves). On a compressed page
/// (`page_zip`) the dense directory entry moves to the free list and the
/// record is cleared in the compressed image (`page_zip_dir_delete`).
/// The caller increments the modify clock.
///
/// ref: page/page0cur.c `page_cur_delete_rec`.
pub fn page_cur_delete_rec(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    current_rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
) -> Result<usize, DbErr> {
    if !crate::page::page0page::page_rec_is_user_rec(current_rec) {
        return Err(DbErr::Corruption);
    }
    if page_zip.is_some() && !page_is_comp(p) {
        return Err(DbErr::Corruption);
    }
    let cur_slot_no = page_dir_find_owner_slot(p, current_rec)?;
    if cur_slot_no == 0 {
        return Err(DbErr::Corruption);
    }
    let cur_n_owned = page_dir_slot_get_n_owned(p, cur_slot_no);

    // 1. Reset the last insert info.
    page_header_set_field_zip(p, page_zip.as_deref_mut(), PAGE_LAST_INSERT, 0);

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
        page_dir_slot_set_rec(p, cur_slot_no, prev_rec, index)?;
    }
    page_dir_slot_set_n_owned(
        p,
        page_zip.as_deref_mut(),
        cur_slot_no,
        cur_n_owned - 1,
    );

    // 6. Free the space.
    page_mem_free(p, page_zip.as_deref_mut(), current_rec, index, offsets);

    // 7. Rebalance.
    if cur_n_owned <= PAGE_DIR_SLOT_MIN_N_OWNED {
        page_dir_balance_slot(p, page_zip, cur_slot_no, index)?;
    }
    Ok(next_rec)
}
