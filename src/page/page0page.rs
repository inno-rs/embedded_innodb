use tracing::info;

use crate::{
    const_assert,
    data::data0types::{DATA_ENGLISH, DATA_NOT_NULL, DATA_VARCHAR, DTuple},
    dict::dict0types::Index,
    fil::fil0types::{
        FIL_PAGE_DATA_END, FIL_PAGE_TYPE, FSEG_HEADER_SIZE, FSEG_PAGE_DATA,
        FilPageType,
    },
    innodb::innodb0types::{
        DbErr, PageId, PageNo, SpaceId, TrxId, UNIV_PAGE_SIZE,
    },
    page::page0types::Page,
    rem::rem0rec::{
        REC_N_EXTRA_BYTES, REC_STATUS_INFIMUM, REC_STATUS_SUPREMUM, Record,
    },
    ut::ut0dbg::ut_ad,
};

pub type SlotId = usize;

/* PAGE HEADER
Index page header starts at the first offset left free by the fil-module.
 */

/*
/***********************************************************************
 *                     InnoDB Page Header (56 bytes)                   *
 *                     Offset: 38 (0x26) from page start               *
 ***********************************************************************
 * Offset | Size | Name              | Description                     *
 *--------+------+-------------------+---------------------------------*
 * 0x26   |  2   | PAGE_N_DIR_SLOTS  | Number of directory slots       *
 * 0x28   |  2   | PAGE_HEAP_TOP     | Offset to start of free space   *
 * 0x2A   |  2   | PAGE_N_HEAP       | Heap records + deleted count    *
 * 0x2C   |  2   | PAGE_FREE         | Start of record free list       *
 * 0x2E   |  2   | PAGE_GARBAGE      | Fragmented space in bytes       *
 * 0x30   |  2   | PAGE_LAST_INSERT  | Offset of last insert           *
 * 0x32   |  2   | PAGE_DIRECTION    | Insert direction (0–2)          *
 * 0x34   |  2   | PAGE_N_DIRECTION  | Count of inserts in direction   *
 * 0x36   |  2   | PAGE_N_RECS       | Number of user records          *
 * 0x38   |  8   | PAGE_MAX_TRX_ID   | Purge-related trx ID (since 5.1)*
 * 0x40   |  8   | PAGE_HEADER_EXTRA | Additional metadata (if used)   *
 ***********************************************************************/

*/

/** Index page header starts at this offset. */
pub const PAGE_HEADER: usize = FSEG_PAGE_DATA;

/** Number of slots in the page-directory. */
pub const PAGE_N_DIR_SLOTS: usize = 0;

/** Pointer to the record heap top. Points to the first unused space (more like never used before).  */
pub const PAGE_HEAP_TOP: usize = 2;

/** Number of records in the heap. */
pub const PAGE_N_HEAP: usize = 4;

/** Pointer to the start of the free record list. This points to the single linked list of free-ed up records. */
pub const PAGE_FREE: usize = 6;

/** Number of bytes in deleted records. */
pub const PAGE_GARBAGE: usize = 8;

/** Pointer to the last inserted record,
or NULL if this information has been reset by a delete operation */
pub const PAGE_LAST_INSERT: usize = 10;

/** Last insert direction. Values: [PAGE_LEFT, PAGE_RIGHT, PAGE_SAME_REC, ..] */
pub const PAGE_DIRECTION: usize = 12;

/** Number of consecutive inserts to the same direction */
pub const PAGE_N_DIRECTION: usize = 14;

/** Number of user records on the page */
pub const PAGE_N_RECS: usize = 16;

/** Highest id of the transaction that may have modified a record on the page; a i64;
defined only in the secondary indexes; NOTE:
this may be modified only when the thread has an x-latch to the page. */
pub const PAGE_MAX_TRX_ID: usize = 18;

/** Level of the node in an index tree.
The leaf is at level 0.
This field should not be written to the page after creation. */
pub const PAGE_LEVEL: usize = 26;

/** IndexId of the page. This field should not be written to the page after creation. */
pub const PAGE_INDEX_ID: usize = 28;

/** File-segment-header of the leaf pages in the btree.
It is defined only on the root page of the BTree. */
pub const PAGE_BTR_SEG_LEAF: usize = 36;

/** Start of data on the page: the 36-byte header plus the two file
segment headers of the root (`include/page0page.h:100`): 38 + 36 + 20 = 94. */
pub const PAGE_DATA: usize = PAGE_HEADER + 36 + 2 * FSEG_HEADER_SIZE;

/** Offset of the page Infimum record on a page */
pub const PAGE_INFIMUM: usize = PAGE_DATA + 1 + REC_N_EXTRA_BYTES;

/** Offset of the page Supremum record on a page */
pub const PAGE_SUPREMUM: usize =
    PAGE_DATA + 1 + REC_N_EXTRA_BYTES + 8 + 1 + REC_N_EXTRA_BYTES;

/** Offset of the page Supremum record end on the page */
pub const PAGE_SUPREMUM_END: usize = PAGE_SUPREMUM + 9;

/*---------------------------------------------------------*/

/* Heap numbers */
/* Each record stored in InnoDB has a heap number. */

/** Page Infimum */
pub const PAGE_HEAP_NO_INFIMUM: usize = 0;

/** Page Supremum */
pub const PAGE_HEAP_NO_SUPREMUM: usize = 1;

/** First user record in creation (insertion) order. */
pub const PAGE_HEAP_NO_USER_LOW: usize = 2;

/* Directions of cursor movement */
/* Values 1..5 as in include/page0page.h:132-136. */
pub const PAGE_LEFT: usize = 1;
pub const PAGE_RIGHT: usize = 2;
pub const PAGE_SAME_REC: usize = 3;
pub const PAGE_SAME_PAGE: usize = 4;
pub const PAGE_NO_DIRECTION: usize = 5;

/// Data of the REDUNDANT infimum record (`infimum_supremum_redundant`,
/// page/page0page.c).
pub const INFIMUM_DATA: &[u8; 8] = b"infimum\0";
/// Data of the REDUNDANT supremum record.
pub const SUPREMUM_DATA: &[u8; 9] = b"supremum\0";

/// The maximum and the minimum number of records owned by a directory slot.
/// The number may drop below the minimum in the first and last slot in the directory.
pub const PAGE_DIR_SLOT_MAX_N_OWNED: usize = 8;
pub const PAGE_DIR_SLOT_MIN_N_OWNED: usize = 4;

/*	PAGE DIRECTORY */

/// Offset of the directory starts from the page end.
/// We call the slot with the highest file address directory start
/// as it points to the first record in the list.
pub const PAGE_DIR: usize = FIL_PAGE_DATA_END;

/// We define a slot in the page directory as two bytes.
pub const PAGE_DIR_SLOT_SIZE: usize = 2;

/// Free space on an empty index page.
pub fn page_get_free_space_of_empty() -> usize {
    const_assert!(
        UNIV_PAGE_SIZE - PAGE_SUPREMUM_END - PAGE_DIR - 2 * PAGE_DIR_SLOT_SIZE
            == 16247
    );
    UNIV_PAGE_SIZE - PAGE_SUPREMUM_END - PAGE_DIR - 2 * PAGE_DIR_SLOT_SIZE
}

/// Space reserved for the directory slots of `n_recs` records, rounded up.
#[inline(always)]
pub fn page_dir_calc_reserved_space(n_recs: usize) -> usize {
    (PAGE_DIR_SLOT_SIZE * n_recs).div_ceil(PAGE_DIR_SLOT_MIN_N_OWNED)
}

/// Whether a record of `rec_size` bytes must be stored externally.
pub fn page_rec_needs_ext(rec_size: usize) -> bool {
    ut_ad!(rec_size > REC_N_EXTRA_BYTES);
    rec_size > page_get_free_space_of_empty() / 2
}

/// Byte offset of directory slot `slot_id` in the page.
pub fn page_dir_get_nth_slot(slot_id: SlotId) -> usize {
    UNIV_PAGE_SIZE - PAGE_DIR - ((slot_id + 1) * PAGE_DIR_SLOT_SIZE)
}

/// Upper bound on the number of directory slots a page can hold.
const PAGE_DIR_MAX_SLOTS: usize =
    (UNIV_PAGE_SIZE - PAGE_DIR - PAGE_SUPREMUM_END) / PAGE_DIR_SLOT_SIZE;

/// Upper bound on the records of a page: bounds every list walk, so a
/// cyclic list on a corrupt page ends in an error instead of a hang.
const PAGE_MAX_RECS: usize = UNIV_PAGE_SIZE / (REC_N_EXTRA_BYTES + 1);

/// A typed view of a B-tree index page (`FIL_PAGE_INDEX`).
///
/// Records are addressed by their origin offset in the page. Reads work on
/// any `B: AsRef<[u8]>`; writes need `B: AsMut<[u8]>` and are crate-private
/// raw setters (INTERIM(P4): unlogged).
#[derive(Clone, Copy, Debug)]
pub struct IndexPage<B> {
    page: Page<B>,
}

impl<B: AsRef<[u8]>> IndexPage<B> {
    /// Wraps a created index page.
    ///
    /// Fails with `Corruption` unless the buffer is page sized, the
    /// directory has between 2 and the maximum number of slots and the heap
    /// top lies between the supremum and the directory.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        let page = IndexPage { page: Page::new_checked(buf)? };
        let n_slots = page.page_dir_get_n_slots();
        let heap_top = page.page_header_get_field(PAGE_HEAP_TOP);
        if !(2..=PAGE_DIR_MAX_SLOTS).contains(&n_slots)
            || heap_top < PAGE_SUPREMUM_END
            || heap_top > page_dir_get_nth_slot(n_slots - 1)
        {
            return Err(DbErr::Corruption);
        }
        Ok(page)
    }

    /// The FIL-level page view.
    pub fn page(&self) -> &Page<B> {
        &self.page
    }

    /// The page bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.page.as_bytes()
    }

    pub fn page_get_space_id(&self) -> SpaceId {
        self.page.space_id()
    }

    pub fn page_get_fil_offset(&self) -> PageNo {
        self.page.page_no()
    }

    pub fn page_get_page_id(&self) -> PageId {
        self.page.page_id()
    }

    pub fn get_prev_page(&self) -> PageNo {
        self.page.prev()
    }

    pub fn get_next_page(&self) -> PageNo {
        self.page.next()
    }

    /// The 2-byte page-header field at `PAGE_HEADER + field`.
    pub fn page_header_get_field(&self, field: usize) -> usize {
        self.page
            .u16_at(PAGE_HEADER + field)
            .expect("page header fields lie inside the page") as usize
    }

    pub fn page_get_max_trx_id(&self) -> TrxId {
        TrxId(
            self.page
                .u64_at(PAGE_HEADER + PAGE_MAX_TRX_ID)
                .expect("page header fields lie inside the page"),
        )
    }

    pub fn page_get_n_recs(&self) -> usize {
        self.page_header_get_field(PAGE_N_RECS)
    }

    pub fn page_n_get_recs(&self) -> usize {
        self.page_get_n_recs()
    }

    pub fn page_dir_get_n_slots(&self) -> usize {
        self.page_header_get_field(PAGE_N_DIR_SLOTS)
    }

    pub fn page_dir_get_n_heap(&self) -> usize {
        self.page_header_get_field(PAGE_N_HEAP) & 0x7fff
    }

    pub fn page_is_leaf(&self) -> bool {
        self.page_header_get_field(PAGE_LEVEL) == 0
    }

    /// The record whose origin is `off`, validated.
    pub fn rec(&self, off: usize) -> Result<Record<&[u8]>, DbErr> {
        if !(PAGE_INFIMUM..UNIV_PAGE_SIZE).contains(&off) {
            return Err(DbErr::Corruption);
        }
        Record::new_checked(self.page.as_bytes(), off)
    }

    pub fn page_get_infimum_rec(&self) -> usize {
        PAGE_INFIMUM
    }

    pub fn page_get_supremum_rec(&self) -> usize {
        PAGE_SUPREMUM
    }

    pub fn page_rec_is_infimum(&self, off: usize) -> bool {
        off == PAGE_INFIMUM
    }

    pub fn page_rec_is_supremum(&self, off: usize) -> bool {
        off == PAGE_SUPREMUM
    }

    pub fn page_rec_is_user_rec(&self, off: usize) -> bool {
        off != PAGE_INFIMUM && off != PAGE_SUPREMUM
    }

    /// The next record in list order, or `None` after the supremum.
    pub fn next(&self, off: usize) -> Result<Option<usize>, DbErr> {
        let next = self.rec(off)?.rec_get_next_offs();
        if next == 0 {
            return Ok(None);
        }
        // Records live between the infimum and the heap top (a record
        // with no data has its origin at the heap top).
        let heap_top = self.page_header_get_field(PAGE_HEAP_TOP);
        if !(PAGE_INFIMUM..=heap_top).contains(&next) {
            return Err(DbErr::Corruption);
        }
        Ok(Some(next))
    }

    /// The next record, which must exist (`off` is not the supremum).
    pub fn next_some(&self, off: usize) -> Result<usize, DbErr> {
        self.next(off)?.ok_or(DbErr::Corruption)
    }

    /// The record of directory slot `slot`.
    pub fn page_dir_slot_get_rec(&self, slot: SlotId) -> Result<usize, DbErr> {
        if slot >= self.page_dir_get_n_slots() {
            return Err(DbErr::Corruption);
        }
        Ok(self
            .page
            .u16_at(page_dir_get_nth_slot(slot))
            .expect("slot lies inside the page") as usize)
    }

    pub fn page_dir_get_n_owned(&self, slot: SlotId) -> Result<usize, DbErr> {
        Ok(self.rec(self.page_dir_slot_get_rec(slot)?)?.rec_get_n_owned())
    }

    /// The record that owns `off`: the first record from `off` on with a
    /// non-zero n_owned.
    pub fn page_rec_find_owner_rec(&self, off: usize) -> Result<usize, DbErr> {
        let mut cur = off;
        for _ in 0..PAGE_MAX_RECS {
            if self.rec(cur)?.rec_get_n_owned() != 0 {
                return Ok(cur);
            }
            cur = self.next_some(cur)?;
        }
        Err(DbErr::Corruption)
    }

    /// The directory slot that owns `off`.
    pub fn page_dir_find_owner_slot(
        &self,
        off: usize,
    ) -> Result<SlotId, DbErr> {
        let owner = self.page_rec_find_owner_rec(off)?;
        (0..self.page_dir_get_n_slots())
            .find(|&slot| self.page_dir_slot_get_rec(slot).ok() == Some(owner))
            .ok_or(DbErr::Corruption)
    }

    /// The record before `off` in list order.
    pub fn prev(&self, off: usize) -> Result<Option<usize>, DbErr> {
        if off == PAGE_INFIMUM {
            return Ok(None);
        }
        let slot_no = self.page_dir_find_owner_slot(off)?;
        let slot_no = slot_no.checked_sub(1).ok_or(DbErr::Corruption)?;
        let mut rec = self.page_dir_slot_get_rec(slot_no)?;
        let mut prev = rec;
        for _ in 0..PAGE_MAX_RECS {
            if rec == off {
                return Ok(Some(prev));
            }
            prev = rec;
            rec = self.next_some(rec)?;
        }
        Err(DbErr::Corruption)
    }

    /// The user records in list order.
    pub fn page_get_user_records(&self) -> Result<Vec<usize>, DbErr> {
        let mut result = Vec::new();
        let mut cur = Some(PAGE_INFIMUM);
        let mut steps = 0;
        while let Some(off) = cur {
            steps += 1;
            if steps > PAGE_MAX_RECS {
                return Err(DbErr::Corruption);
            }
            if self.page_rec_is_user_rec(off) {
                result.push(off);
            }
            cur = self.next(off)?;
        }
        Ok(result)
    }

    /// The record with heap number `heap_no`, if any.
    pub fn page_find_rec_with_heap_no(&self, heap_no: usize) -> Option<usize> {
        let mut rec = PAGE_INFIMUM;
        for _ in 0..PAGE_MAX_RECS {
            if self.rec(rec).ok()?.rec_get_heap_no() == heap_no {
                return Some(rec);
            }
            if heap_no == PAGE_HEAP_NO_SUPREMUM {
                return None;
            }
            rec = self.next(rec).ok()??;
        }
        None
    }

    /// The record in the middle of the page.
    pub fn page_get_middle_rec(&self) -> Result<Option<usize>, DbErr> {
        let n_recs = self.page_n_get_recs();
        if n_recs == 0 {
            return Ok(None);
        }

        let middle = (n_recs + PAGE_HEAP_NO_USER_LOW) / 2;
        let n_slots = self.page_dir_get_n_slots();
        let mut i: usize = 0;
        let mut count: usize = 0;
        loop {
            if i >= n_slots {
                return Err(DbErr::Corruption);
            }
            let n_owned = self.page_dir_get_n_owned(i)?;
            if (count + n_owned) > middle {
                break;
            }
            count += n_owned;
            i += 1;
        }

        let slot = i.checked_sub(1).ok_or(DbErr::Corruption)?;
        let mut rec = self.page_dir_slot_get_rec(slot)?;
        for _ in 0..(middle - count) {
            rec = self.next_some(rec)?;
        }
        Ok(Some(rec))
    }

    pub fn page_get_max_insert_size(&self, n_recs: usize) -> usize {
        ut_ad!(self.page_header_get_field(PAGE_HEAP_TOP) != 0);
        let occupied = (self.page_header_get_field(PAGE_HEAP_TOP)
            - PAGE_SUPREMUM_END)
            + page_dir_calc_reserved_space(
                (n_recs + self.page_dir_get_n_heap()).saturating_sub(2),
            );
        page_get_free_space_of_empty().saturating_sub(occupied)
    }

    pub fn page_get_data_size(&self) -> usize {
        (self.page_header_get_field(PAGE_HEAP_TOP) - PAGE_SUPREMUM_END)
            .saturating_sub(self.page_header_get_field(PAGE_GARBAGE))
    }

    pub fn page_get_max_insert_size_after_reorganize(
        &self,
        n_recs: usize,
    ) -> usize {
        let occupied = self.page_get_data_size()
            + page_dir_calc_reserved_space(n_recs + self.page_get_n_recs());
        page_get_free_space_of_empty().saturating_sub(occupied)
    }

    pub fn page_get_current_fill_factor(&self) -> usize {
        let remaining_size = self.page_get_max_insert_size(1);
        let empty = page_get_free_space_of_empty();
        ((empty - remaining_size) * 100) / empty
    }

    pub fn page_get_fill_factor_after_insert(
        &self,
        insert_size: usize,
    ) -> usize {
        let max_insert_size = self.page_get_max_insert_size(1);
        let Some(remaining_size) = max_insert_size.checked_sub(insert_size)
        else {
            return 100;
        };
        let empty = page_get_free_space_of_empty();
        ((empty - remaining_size) * 100) / empty
    }

    pub fn page_validate(&self) -> bool {
        self.page_header_get_field(PAGE_HEAP_TOP) != 0
    }

    /// Size of the user records from the first up to the one at
    /// `rec_index` (inclusive).
    pub fn page_get_rec_size_from_start_to_rec(
        &self,
        rec_index: usize,
    ) -> Result<usize, DbErr> {
        let mut sum = 0;
        for (i, off) in self.page_get_user_records()?.into_iter().enumerate() {
            if i <= rec_index {
                sum += self.rec(off)?.rec_offs_size();
            }
        }
        Ok(sum)
    }

    /// Size of the user records after the one at `rec_index`.
    pub fn page_get_rec_size_from_rec_to_end(
        &self,
        rec_index: usize,
    ) -> Result<usize, DbErr> {
        let mut sum = 0;
        for (i, off) in self.page_get_user_records()?.into_iter().enumerate() {
            if i > rec_index {
                sum += self.rec(off)?.rec_offs_size();
            }
        }
        Ok(sum)
    }

    /// The position of `off` among the user records.
    pub fn page_get_rec_index(&self, off: usize) -> Result<usize, DbErr> {
        self.page_get_user_records()?
            .iter()
            .position(|&r| r == off)
            .ok_or(DbErr::Corruption)
    }

    pub fn page_header_str(&self) -> String {
        format!(
            "\
--------------------------------\n\
PAGE HEADER INFO\n\
Page {}, n records {} \n\
n dir slots {}, heap top {}\n\
Page n heap {}, free {}, garbage {}\n\
Page last insert {}, direction {}, n direction {}\n",
            self.page_get_page_id(),
            self.page_get_n_recs(),
            self.page_header_get_field(PAGE_N_DIR_SLOTS),
            self.page_header_get_field(PAGE_HEAP_TOP),
            self.page_header_get_field(PAGE_N_HEAP),
            self.page_header_get_field(PAGE_FREE),
            self.page_header_get_field(PAGE_GARBAGE),
            self.page_header_get_field(PAGE_LAST_INSERT),
            self.page_header_get_field(PAGE_DIRECTION),
            self.page_header_get_field(PAGE_N_DIRECTION),
        )
    }

    pub fn page_header_print(&self) {
        info!("{}", self.page_header_str());
    }
}

/// Raw setters. INTERIM(P4): unlogged; they become `MtrPage` writes.
impl<B: AsRef<[u8]> + AsMut<[u8]>> IndexPage<B> {
    /// Creates an empty index page (infimum, supremum, header and a
    /// two-slot directory) in `page`.
    pub fn page_create(page: Page<B>, index: &Index) -> Result<Self, DbErr> {
        let mut page = IndexPage { page };

        // page_create_low (page/page0page.c:364,451-456): the page type,
        // a zeroed header (up to PAGE_LEVEL, which btr sets) and a zeroed
        // area between the system records and the directory.
        page.page.write_u16(FIL_PAGE_TYPE, FilPageType::Index as u16)?;
        page.page.slice_mut(PAGE_HEADER, PAGE_LEVEL)?.fill(0);
        page.page
            .slice_mut(
                PAGE_SUPREMUM_END,
                UNIV_PAGE_SIZE - PAGE_DIR - PAGE_SUPREMUM_END,
            )?
            .fill(0);

        let mut infimum_d_tuple = DTuple::new(1);
        infimum_d_tuple.dtuple_set_info_bits(REC_STATUS_INFIMUM);
        let infimum_field = infimum_d_tuple.dtuple_get_nth_field_mut(0);
        infimum_field.dfield_set_data(INFIMUM_DATA.to_vec(), 8);
        infimum_field.set_type(DATA_VARCHAR, DATA_ENGLISH | DATA_NOT_NULL, 8);

        {
            let mut infimum =
                Record::at(page.page.as_bytes_mut(), PAGE_INFIMUM)?;
            infimum.rec_convert_dtuple_to_rec(index, &infimum_d_tuple, 0)?;
            infimum.rec_set_n_owned(1);
            infimum.rec_set_heap_no(0);
        }

        let mut supremum_tuple = DTuple::new(1);
        supremum_tuple.dtuple_set_info_bits(REC_STATUS_SUPREMUM);
        let supremum_field = supremum_tuple.dtuple_get_nth_field_mut(0);
        supremum_field.dfield_set_data(SUPREMUM_DATA.to_vec(), 9);
        supremum_field.set_type(DATA_VARCHAR, DATA_ENGLISH | DATA_NOT_NULL, 9);

        {
            let mut supremum =
                Record::at(page.page.as_bytes_mut(), PAGE_SUPREMUM)?;
            supremum.rec_convert_dtuple_to_rec(index, &supremum_tuple, 0)?;
            supremum.rec_set_n_owned(1);
            supremum.rec_set_heap_no(1);
        }

        page.page_header_set_field(PAGE_N_DIR_SLOTS, 2);
        page.page_header_set_field(PAGE_HEAP_TOP, PAGE_SUPREMUM_END);
        page.page_dir_set_n_heap(PAGE_HEAP_NO_USER_LOW);
        page.page_header_set_field(PAGE_FREE, 0);
        page.page_header_set_field(PAGE_GARBAGE, 0);
        page.page_header_set_field(PAGE_LAST_INSERT, 0);
        page.page_header_set_field(PAGE_DIRECTION, PAGE_NO_DIRECTION);
        page.page_header_set_field(PAGE_N_DIRECTION, 0);
        page.page_header_set_field(PAGE_N_RECS, 0);
        page.page_set_max_trx_id(TrxId(0));

        page.page_dir_slot_set_rec(0, PAGE_INFIMUM);
        page.page_dir_slot_set_rec(1, PAGE_SUPREMUM);

        page.rec_mut(PAGE_INFIMUM)?.rec_set_next_offs(PAGE_SUPREMUM);
        page.rec_mut(PAGE_SUPREMUM)?.rec_set_next_offs(0);

        Ok(page)
    }

    /// The FIL-level page view, mutably.
    pub(crate) fn page_mut(&mut self) -> &mut Page<B> {
        &mut self.page
    }

    /// The record whose origin is `off`, validated, mutably.
    pub(crate) fn rec_mut(
        &mut self,
        off: usize,
    ) -> Result<Record<&mut [u8]>, DbErr> {
        if !(PAGE_INFIMUM..UNIV_PAGE_SIZE).contains(&off) {
            return Err(DbErr::Corruption);
        }
        Record::new_checked(self.page.as_bytes_mut(), off)
    }

    pub(crate) fn page_header_set_field(
        &mut self,
        field: usize,
        value: usize,
    ) {
        self.page
            .write_u16(PAGE_HEADER + field, value as u16)
            .expect("page header fields lie inside the page");
    }

    pub(crate) fn page_set_max_trx_id(&mut self, max_trx_id: TrxId) {
        // Not redo logged: recovery assumes the max trx id of every page is
        // the maximum assigned before the crash.
        self.page
            .write_u64(PAGE_HEADER + PAGE_MAX_TRX_ID, max_trx_id.0)
            .expect("page header fields lie inside the page");
    }

    pub(crate) fn page_update_max_trx_id(&mut self, txn_id: TrxId) {
        ut_ad!(self.page_is_leaf());
        if self.page_get_max_trx_id() < txn_id {
            self.page_set_max_trx_id(txn_id);
        }
    }

    pub(crate) fn page_dir_set_n_slots(&mut self, n_slots: usize) {
        self.page_header_set_field(PAGE_N_DIR_SLOTS, n_slots)
    }

    pub(crate) fn page_dir_set_n_heap(&mut self, n_recs: usize) {
        let prev_val = self.page_header_get_field(PAGE_N_HEAP);
        self.page_header_set_field(PAGE_N_HEAP, n_recs | (0x8000 & prev_val));
    }

    pub(crate) fn page_dir_slot_set_rec(&mut self, slot: SlotId, off: usize) {
        self.page
            .write_u16(page_dir_get_nth_slot(slot), off as u16)
            .expect("slot lies inside the page");
    }

    pub(crate) fn page_dir_set_n_owned(
        &mut self,
        slot: SlotId,
        n_owned: usize,
    ) -> Result<(), DbErr> {
        let off = self.page_dir_slot_get_rec(slot)?;
        self.rec_mut(off)?.rec_set_n_owned(n_owned);
        Ok(())
    }

    pub(crate) fn set_prev_page(&mut self, page_no: PageNo) {
        self.page.set_prev(page_no);
    }

    pub(crate) fn set_next_page(&mut self, page_no: PageNo) {
        self.page.set_next(page_no);
    }

    /// Adds a directory slot just above `slot`.
    pub(crate) fn page_dir_add_slot(
        &mut self,
        slot: SlotId,
    ) -> Result<(), DbErr> {
        let n_slots = self.page_dir_get_n_slots();
        if slot >= n_slots || n_slots + 1 > PAGE_DIR_MAX_SLOTS {
            return Err(DbErr::Corruption);
        }
        self.page_dir_set_n_slots(n_slots + 1);
        // Slots grow downwards: move slots slot+1..n_slots down by one.
        let new_last = page_dir_get_nth_slot(n_slots);
        let low = new_last + PAGE_DIR_SLOT_SIZE;
        let high = low + (n_slots - 1 - slot) * PAGE_DIR_SLOT_SIZE;
        self.page.as_bytes_mut().copy_within(low..high, new_last);
        Ok(())
    }

    /// Splits directory slot `slot`, which owns one record too many.
    pub(crate) fn page_dir_split_slot(
        &mut self,
        slot: SlotId,
    ) -> Result<(), DbErr> {
        let prev_slot = slot.checked_sub(1).ok_or(DbErr::Corruption)?;
        let n_owned = self.page_dir_get_n_owned(slot)?;
        ut_ad!(n_owned == PAGE_DIR_SLOT_MAX_N_OWNED + 1);

        // 1. Find the record about in the middle of those the slot owns.
        let mut rec = self.page_dir_slot_get_rec(prev_slot)?;
        for _ in 0..(n_owned / 2) {
            rec = self.next_some(rec)?;
        }

        // 2. Add a slot just below the one being split.
        self.page_dir_add_slot(prev_slot)?;

        // 3. The new slot is `slot`; the old one is now `slot + 1`.
        self.page_dir_slot_set_rec(slot, rec);
        self.page_dir_set_n_owned(slot, n_owned / 2)?;
        self.page_dir_set_n_owned(slot + 1, n_owned - (n_owned / 2))
    }

    /// Allocates `need` bytes at the heap top; returns their start.
    pub(crate) fn page_mem_alloc_heap(
        &mut self,
        need: usize,
    ) -> Option<usize> {
        if self.page_get_max_insert_size(1) < need {
            return None;
        }
        let block_offset = self.page_header_get_field(PAGE_HEAP_TOP);
        ut_ad!(block_offset < UNIV_PAGE_SIZE);
        self.page_header_set_field(PAGE_HEAP_TOP, block_offset + need);
        let heap_no = self.page_dir_get_n_heap();
        self.page_dir_set_n_heap(heap_no + 1);
        Some(block_offset)
    }

    /// Sets the next pointer of `off` to `next` (`None` = 0).
    pub(crate) fn page_rec_set_next(
        &mut self,
        off: usize,
        next: Option<usize>,
    ) -> Result<(), DbErr> {
        ut_ad!(!self.page_rec_is_supremum(off));
        ut_ad!(next != Some(off));
        ut_ad!(next != Some(PAGE_INFIMUM));
        self.rec_mut(off)?.rec_set_next_offs(next.unwrap_or(0));
        Ok(())
    }

    /// Puts the record at `off` on the free list.
    pub(crate) fn page_mem_free(&mut self, off: usize) -> Result<(), DbErr> {
        let free = self.page_header_get_field(PAGE_FREE);
        self.page_rec_set_next(off, (free != 0).then_some(free))?;
        self.page_header_set_field(PAGE_FREE, off);
        let size = self.rec(off)?.rec_offs_size();
        let garbage = self.page_header_get_field(PAGE_GARBAGE);
        self.page_header_set_field(PAGE_GARBAGE, garbage + size);
        let n_recs = self.page_n_get_recs();
        self.page_header_set_field(PAGE_N_RECS, n_recs.saturating_sub(1));
        Ok(())
    }

    /// Deletes the records from `off` to the end of the page.
    pub(crate) fn page_delete_rec_list_end(
        &mut self,
        off: usize,
        n_recs: Option<usize>,
        size: Option<usize>,
    ) -> Result<(), DbErr> {
        let off = if self.page_rec_is_infimum(off) {
            self.next_some(off)?
        } else {
            off
        };
        if self.page_rec_is_supremum(off) {
            return Ok(());
        }

        let (deleted_size, deleted_n_recs) = match (size, n_recs) {
            (Some(s), Some(n)) => (s, n),
            _ => (0, 0),
        };

        self.page_header_set_field(PAGE_LAST_INSERT, 0);

        let prev_rec = self.prev(off)?.ok_or(DbErr::Corruption)?;
        let last_rec = self.prev(PAGE_SUPREMUM)?.ok_or(DbErr::Corruption)?;

        let mut count = 0;
        let mut rec2 = off;
        while self.rec(rec2)?.rec_get_n_owned() == 0 {
            count += 1;
            if count > PAGE_MAX_RECS {
                return Err(DbErr::Corruption);
            }
            rec2 = self.next_some(rec2)?;
        }

        let owned = self.rec(rec2)?.rec_get_n_owned();
        let n_owned = owned.checked_sub(count).ok_or(DbErr::Corruption)?;
        let slot_id = self.page_dir_find_owner_slot(rec2)?;
        self.page_dir_slot_set_rec(slot_id, PAGE_SUPREMUM);
        self.page_dir_set_n_owned(slot_id, n_owned)?;
        self.page_dir_set_n_slots(slot_id + 1);

        self.page_rec_set_next(prev_rec, Some(PAGE_SUPREMUM))?;
        self.page_rec_set_next(last_rec, Some(PAGE_SUPREMUM))?;

        let garbage = self.page_header_get_field(PAGE_GARBAGE);
        self.page_header_set_field(PAGE_GARBAGE, deleted_size + garbage);
        let n = self.page_header_get_field(PAGE_N_RECS);
        self.page_header_set_field(
            PAGE_N_RECS,
            n.saturating_sub(deleted_n_recs),
        );
        Ok(())
    }

    /// Copies `src` (a record of another buffer) into the heap and links it
    /// after `after`. Returns the origin of the new record, or `None` if the
    /// page is full.
    pub(crate) fn page_insert_rec_after(
        &mut self,
        after: usize,
        src: &Record<impl AsRef<[u8]>>,
    ) -> Result<Option<usize>, DbErr> {
        ut_ad!(!self.page_rec_is_supremum(after));

        // 1. The size of the physical record.
        let rec_size = src.rec_offs_size();
        let extra = rec_size - src.rec_get_data_size();

        // 2. Space from the heap (the free list is not reused yet).
        let Some(heap_location) = self.page_mem_alloc_heap(rec_size) else {
            return Ok(None);
        };
        let insert_off = heap_location + extra;

        // 3. Copy the record.
        Record::at(self.page.as_bytes_mut(), insert_off)?
            .rec_copy_from(src.rec_bytes(), extra)?;

        // 4. Link it in.
        let next = self.next_some(after)?;
        self.page_rec_set_next(insert_off, Some(next))?;
        self.page_rec_set_next(after, Some(insert_off))?;

        let n_recs = self.page_header_get_field(PAGE_N_RECS);
        self.page_header_set_field(PAGE_N_RECS, 1 + n_recs);

        // 5. n_owned is 0; the owner gains one record.
        self.rec_mut(insert_off)?.rec_set_n_owned(0);
        let owner = self.page_rec_find_owner_rec(insert_off)?;
        let n_owned = self.rec(owner)?.rec_get_n_owned();
        self.rec_mut(owner)?.rec_set_n_owned(n_owned + 1);

        // 6. Split the slot if it now owns too many records.
        if n_owned == PAGE_DIR_SLOT_MAX_N_OWNED {
            let slot = self.page_dir_find_owner_slot(owner)?;
            self.page_dir_split_slot(slot)?;
        }

        Ok(Some(insert_off))
    }

    /// Removes the user record at `off` from the list and frees it.
    pub(crate) fn page_delete_rec(&mut self, off: usize) -> Result<(), DbErr> {
        if !self.page_rec_is_user_rec(off) {
            return Err(DbErr::Corruption);
        }
        let cur_slot_no = self.page_dir_find_owner_slot(off)?;
        let cur_n_owned = self.page_dir_get_n_owned(cur_slot_no)?;
        let prev_rec = self.prev(off)?.ok_or(DbErr::Corruption)?;
        let next_rec = self.next_some(off)?;

        self.page_rec_set_next(prev_rec, Some(next_rec))?;

        if off == self.page_dir_slot_get_rec(cur_slot_no)? {
            self.page_dir_slot_set_rec(cur_slot_no, prev_rec);
        }

        self.page_dir_set_n_owned(cur_slot_no, cur_n_owned.saturating_sub(1))?;
        self.page_mem_free(off)

        // todo: balance the slots once the owner count drops below
        // PAGE_DIR_SLOT_MIN_N_OWNED.
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> IndexPage<B> {
    /// Deletes the user records before `off` (exclusive).
    pub(crate) fn page_delete_rec_list_start(
        &mut self,
        off: usize,
    ) -> Result<(), DbErr> {
        if self.page_rec_is_infimum(off) {
            return Ok(());
        }
        let mut cur = self.next_some(PAGE_INFIMUM)?;
        let mut steps = 0;
        while cur != off {
            steps += 1;
            if steps > PAGE_MAX_RECS || self.page_rec_is_supremum(cur) {
                return Err(DbErr::Corruption);
            }
            let next = self.next_some(cur)?;
            self.page_delete_rec(cur)?;
            cur = next;
        }
        Ok(())
    }
}

/// Appends the records `from..until` of `src` (list order; `until`
/// exclusive) after the last record of the freshly created `dest`.
fn page_copy_recs_to_created_page(
    src: &IndexPage<impl AsRef<[u8]>>,
    dest: &mut IndexPage<impl AsRef<[u8]> + AsMut<[u8]>>,
    from: usize,
    until: usize,
) -> Result<(), DbErr> {
    ut_ad!(dest.page_dir_get_n_heap() == PAGE_HEAP_NO_USER_LOW);
    let mut after = PAGE_INFIMUM;
    let mut cur = from;
    let mut steps = 0;
    while cur != until && !src.page_rec_is_supremum(cur) {
        steps += 1;
        if steps > PAGE_MAX_RECS {
            return Err(DbErr::Corruption);
        }
        let rec = src.rec(cur)?;
        after = dest
            .page_insert_rec_after(after, &rec)?
            .ok_or(DbErr::Corruption)?;
        cur = src.next_some(cur)?;
    }
    Ok(())
}

/// Copies the records of `src` from `off` (inclusive; the infimum means the
/// first user record) to the end, into the empty page `dest`.
pub(crate) fn page_copy_rec_list_end(
    src: &IndexPage<impl AsRef<[u8]>>,
    dest: &mut IndexPage<impl AsRef<[u8]> + AsMut<[u8]>>,
    off: usize,
    index: &Index,
) -> Result<(), DbErr> {
    let from =
        if src.page_rec_is_infimum(off) { src.next_some(off)? } else { off };
    if dest.page_dir_get_n_heap() == PAGE_HEAP_NO_USER_LOW {
        page_copy_recs_to_created_page(src, dest, from, PAGE_SUPREMUM)?;
    }
    if index.is_clustered() && src.page_is_leaf() {
        dest.page_update_max_trx_id(src.page_get_max_trx_id());
    }
    Ok(())
}

/// Copies the user records of `src` before `off` (exclusive) into the
/// empty page `dest`.
pub(crate) fn page_copy_rec_list_start(
    src: &IndexPage<impl AsRef<[u8]>>,
    dest: &mut IndexPage<impl AsRef<[u8]> + AsMut<[u8]>>,
    off: usize,
    index: &Index,
) -> Result<(), DbErr> {
    ut_ad!(dest.page_is_leaf() == src.page_is_leaf());
    if src.page_rec_is_infimum(off) {
        return Ok(());
    }
    if dest.page_dir_get_n_heap() == PAGE_HEAP_NO_USER_LOW {
        let first = src.next_some(PAGE_INFIMUM)?;
        page_copy_recs_to_created_page(src, dest, first, off)?;
    }
    if index.is_clustered() && src.page_is_leaf() {
        dest.page_update_max_trx_id(src.page_get_max_trx_id());
    }
    Ok(())
}

/// Moves the records of `src` from `off` to the end into the empty page
/// `dest`.
pub(crate) fn page_move_rec_list_end(
    src: &mut IndexPage<impl AsRef<[u8]> + AsMut<[u8]>>,
    dest: &mut IndexPage<impl AsRef<[u8]> + AsMut<[u8]>>,
    off: usize,
    index: &Index,
) -> Result<(), DbErr> {
    let old_n_recs = dest.page_get_n_recs();
    let old_page_size = dest.page_get_data_size();

    page_copy_rec_list_end(src, dest, off, index)?;

    let new_n_recs = dest.page_get_n_recs();
    let new_page_size = dest.page_get_data_size();
    ut_ad!(new_page_size > old_page_size);

    src.page_delete_rec_list_end(
        off,
        Some(new_n_recs - old_n_recs),
        Some(new_page_size - old_page_size),
    )
}
