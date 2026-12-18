use std::{
    cmp::Ordering,
    sync::{Arc, RwLock},
};

use tracing::debug;

use crate::{
    buf::buf0types::BufBlock,
    data::data0types::DTuple,
    dict::dict0types::Index,
    innodb::innodb0types::{
        DbErr,
        IbSearchMode::{IbCurG, IbCurGe, IbCurL, IbCurLe, IbCurrUnSupp},
    },
    mtr::mtr0mtr::Mtr,
    page::page0page::{IndexPage, PAGE_INFIMUM, PAGE_SUPREMUM},
    rem::{
        rem0cmp::cmp_dtuple_rec_with_match,
        rem0rec::{OrphanRecord, Record},
    },
    ut::ut0dbg::ut_ad,
};

pub const PAGE_CUR_UNSUPP: usize = IbCurrUnSupp as usize;

/// Position the cursor on the record greater than the search key.
/// If the search key is not found, the cursor will be placed on the first record
/// that is greater than the search key.
pub const PAGE_CUR_G: usize = IbCurG as usize;

/// Position the cursor on the record greater than or equal to the search key.
/// If the search key is found, the cursor will be placed on that record.
/// Otherwise, it will be placed on the first record greater than the search key.
pub const PAGE_CUR_GE: usize = IbCurGe as usize;

/// Position the cursor on the record less than the search key.
/// If the search key is not found, the cursor will be placed on the last record
/// that is less than the search key.
pub const PAGE_CUR_L: usize = IbCurL as usize;

/// Position the cursor on the record less than or equal to the search key.
/// If the search key is found, the cursor will be placed on that record.
/// Otherwise, it will be placed on the last record less than the search key.
pub const PAGE_CUR_LE: usize = IbCurLe as usize;

/// A struct
/// specifying the number of fields and bytes
/// already currently matched to help avoid redundant comparisons.
#[derive(Default)]
pub struct MatchCache {
    /// Already matched fields in the upper limit record.
    pub iup_matched_fields: usize,
    /// Already matched bytes in the field not yet completely matched.
    pub iup_matched_bytes: usize,
    /// Already matched fields in the lower limit record.
    pub ilow_matched_fields: usize,
    /// Already matched bytes in the field not yet completely matched.
    pub ilow_matched_bytes: usize,
}

/// A cursor structure for navigating through records in a page.
///
/// This cursor is used to traverse, insert, and delete records on a page.
/// It maintains a reference to the current record, the page, and the index.
/// A record of a buffered page: the block and the record's origin offset.
#[derive(Clone)]
pub struct BlockRec {
    pub block: Arc<RwLock<BufBlock>>,
    pub off: usize,
}

impl std::fmt::Debug for BlockRec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockRec")
            .field("block", &Arc::as_ptr(&self.block))
            .field("off", &self.off)
            .finish()
    }
}

impl PartialEq for BlockRec {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.block, &other.block) && self.off == other.off
    }
}

/// A cursor on a record of an index page.
///
/// It holds the block and the record's origin offset; each operation
/// latches the block only for its own duration.
#[derive(Clone)]
pub struct PageCur {
    rec: usize,
    block: Arc<RwLock<BufBlock>>,
}

/// Runs `f` on the index page of `block` under its read latch.
pub(crate) fn with_index_page<R>(
    block: &Arc<RwLock<BufBlock>>,
    f: impl FnOnce(&IndexPage<&[u8]>) -> Result<R, DbErr>,
) -> Result<R, DbErr> {
    let g = block.read().unwrap();
    let page = IndexPage::new_checked(g.bytes())?;
    f(&page)
}

/// Runs `f` on the index page of `block` under its write latch.
pub(crate) fn with_index_page_mut<R>(
    block: &Arc<RwLock<BufBlock>>,
    f: impl FnOnce(&mut IndexPage<&mut [u8]>) -> Result<R, DbErr>,
) -> Result<R, DbErr> {
    let mut g = block.write().unwrap();
    let mut page = IndexPage::new_checked(g.bytes_mut())?;
    f(&mut page)
}

impl PageCur {
    /// A cursor on `rec` (the infimum if `None`) of `block`.
    pub fn new(rec: Option<usize>, block: Arc<RwLock<BufBlock>>) -> Self {
        PageCur { rec: rec.unwrap_or(PAGE_INFIMUM), block }
    }

    /// The block the cursor is on.
    pub fn page_cur_get_block(&self) -> Arc<RwLock<BufBlock>> {
        self.block.clone()
    }

    /// The origin offset of the record the cursor is on.
    pub fn page_cur_get_rec(&self) -> usize {
        self.rec
    }

    /// The heap number of the record the cursor is on.
    pub fn page_cur_get_heap_no(&self) -> Result<usize, DbErr> {
        let rec = self.rec;
        with_index_page(&self.block, |p| Ok(p.rec(rec)?.rec_get_heap_no()))
    }

    pub fn page_cur_set_before_first(&mut self) {
        self.rec = PAGE_INFIMUM;
    }

    pub fn page_cur_set_after_last(&mut self) {
        self.rec = PAGE_SUPREMUM;
    }

    pub fn page_cur_is_before_first(&self) -> bool {
        self.rec == PAGE_INFIMUM
    }

    pub fn page_cur_is_after_last(&self) -> bool {
        self.rec == PAGE_SUPREMUM
    }

    /// Moves to the next record.
    pub fn page_cur_move_to_next(&mut self) -> Result<(), DbErr> {
        ut_ad!(
            !self.page_cur_is_after_last(),
            "Cursor is after the last record"
        );
        let rec = self.rec;
        self.rec = with_index_page(&self.block, |p| p.next_some(rec))?;
        Ok(())
    }

    /// Moves to the previous record.
    pub fn page_cur_move_to_prev(&mut self) -> Result<(), DbErr> {
        let rec = self.rec;
        self.rec = with_index_page(&self.block, |p| {
            p.prev(rec)?.ok_or(DbErr::Corruption)
        })?;
        Ok(())
    }

    /// Deletes the record under the cursor; the cursor moves to the next
    /// record.
    pub fn page_cur_delete_rec(
        &mut self,
        _mtr: Option<&mut Mtr>,
    ) -> Result<(), DbErr> {
        let rec = self.rec;
        self.rec = with_index_page_mut(&self.block, |p| {
            let next = p.next_some(rec)?;
            p.page_delete_rec(rec)?;
            Ok(next)
        })?;
        Ok(())
    }

    /// Converts `dtuple` to a record and inserts it after the cursor.
    /// Returns the new record's offset, or `None` if the page is full.
    pub fn page_cur_tuple_insert(
        &self,
        dtuple: &DTuple,
        index: &Index,
        n_ext: usize,
        mtr: &mut Mtr,
    ) -> Result<Option<usize>, DbErr> {
        let orphan = OrphanRecord::from_dtuple(index, dtuple, n_ext)?;
        self.page_cur_insert_rec_low(&orphan.record()?, mtr)
    }

    /// Inserts a copy of `rec` (a record of another buffer) after the
    /// cursor. Returns the new record's offset, or `None` if the page is
    /// full.
    pub fn page_cur_insert_rec_low(
        &self,
        rec: &Record<impl AsRef<[u8]>>,
        _mtr: &mut Mtr,
    ) -> Result<Option<usize>, DbErr> {
        let after = self.rec;
        with_index_page_mut(&self.block, |p| {
            p.page_insert_rec_after(after, rec)
        })
    }

    /// Positions the cursor by a binary search for `dtuple` in `mode`.
    pub fn page_cur_search_with_match(
        &mut self,
        dtuple: &DTuple,
        mode: usize,
        match_cache: &mut MatchCache,
    ) -> Result<(), DbErr> {
        ut_ad!(dtuple.dtuple_validate());
        ut_ad!(
            mode == PAGE_CUR_L
                || mode == PAGE_CUR_LE
                || mode == PAGE_CUR_G
                || mode == PAGE_CUR_GE
        );

        let found = with_index_page(&self.block, |page| {
            search_with_match(page, dtuple, mode, match_cache)
        })?;
        self.page_cur_position(found);
        Ok(())
    }

    pub fn page_cur_position(&mut self, rec: usize) {
        self.rec = rec;
    }

    pub fn positioned_at_user_rec(&self) -> bool {
        self.rec != PAGE_INFIMUM && self.rec != PAGE_SUPREMUM
    }
}

/// The binary search of [`PageCur::page_cur_search_with_match`] on `page`.
fn search_with_match(
    page: &IndexPage<&[u8]>,
    dtuple: &DTuple,
    mode: usize,
    match_cache: &mut MatchCache,
) -> Result<usize, DbErr> {
    let update_low_match =
        |m: &mut MatchCache, fields: usize, bytes: usize| {
            m.ilow_matched_fields = fields;
            m.ilow_matched_bytes = bytes;
        };
    let update_up_match = |m: &mut MatchCache, fields: usize, bytes: usize| {
        m.iup_matched_fields = fields;
        m.iup_matched_bytes = bytes;
    };

    let mut cur_matched_fields: usize = 0;
    let mut cur_matched_bytes: usize = 0;

    // Binary search over the directory slots.
    let mut low = 0;
    let mut up = page.page_dir_get_n_slots() - 1;
    debug!("bin_search low={} up={}", low, up);
    while up - low > 1 {
        let mid = (low + up) / 2;
        let slot_rec = page.rec(page.page_dir_slot_get_rec(mid)?)?;
        debug!("bin_search mid_rec={}", slot_rec);
        let cmp = cmp_dtuple_rec_with_match(
            dtuple,
            &slot_rec,
            &mut cur_matched_fields,
            &mut cur_matched_bytes,
        );
        match cmp {
            Ordering::Greater => {
                low = mid;
                update_low_match(
                    match_cache,
                    cur_matched_fields,
                    cur_matched_bytes,
                );
            }
            Ordering::Less => {
                up = mid;
                update_up_match(
                    match_cache,
                    cur_matched_fields,
                    cur_matched_bytes,
                );
            }
            Ordering::Equal => {
                if mode == PAGE_CUR_G || mode == PAGE_CUR_LE {
                    low = mid;
                } else {
                    up = mid;
                }
                update_low_match(
                    match_cache,
                    cur_matched_fields,
                    cur_matched_bytes,
                );
            }
        }
    }

    // Linear search between the two slot records.
    let mut low_rec = page.page_dir_slot_get_rec(low)?;
    let mut up_rec = page.page_dir_slot_get_rec(up)?;
    let mut steps = 0;
    while page.next_some(low_rec)? != up_rec {
        steps += 1;
        if steps > UNIV_STEPS_MAX {
            return Err(DbErr::Corruption);
        }
        let mid_rec = page.next_some(low_rec)?;
        let cmp = cmp_dtuple_rec_with_match(
            dtuple,
            &page.rec(mid_rec)?,
            &mut cur_matched_fields,
            &mut cur_matched_bytes,
        );
        match cmp {
            Ordering::Greater => {
                low_rec = mid_rec;
                update_low_match(
                    match_cache,
                    cur_matched_fields,
                    cur_matched_bytes,
                );
            }
            Ordering::Less => {
                up_rec = mid_rec;
                update_up_match(
                    match_cache,
                    cur_matched_fields,
                    cur_matched_bytes,
                );
            }
            Ordering::Equal => {
                if mode == PAGE_CUR_GE || mode == PAGE_CUR_L {
                    up_rec = mid_rec;
                    update_up_match(
                        match_cache,
                        cur_matched_fields,
                        cur_matched_bytes,
                    );
                } else {
                    low_rec = mid_rec;
                    update_low_match(
                        match_cache,
                        cur_matched_fields,
                        cur_matched_bytes,
                    );
                }
            }
        }
    }

    debug!("finished low_rec={} up_rec={}", low_rec, up_rec);
    if mode == PAGE_CUR_G || mode == PAGE_CUR_GE {
        Ok(up_rec)
    } else {
        Ok(low_rec)
    }
}

/// Bound on the linear part of the search: a page holds fewer records.
const UNIV_STEPS_MAX: usize = crate::innodb::innodb0types::UNIV_PAGE_SIZE;
