//! Physical records in both 1.0.6 row formats (`rem/rem0rec.c`,
//! `include/rem0rec.ic`).
//!
//! A record is addressed like in 1.0.6: by its *origin*, the byte offset
//! in a buffer (normally a page frame) where the header ends and the data
//! starts. The header grows downwards from the origin, the data upwards.
//!
//! **REDUNDANT** (old-style) records have a 6-byte fixed header
//! (`REC_N_OLD_EXTRA_BYTES`) preceded by an array of 1- or 2-byte field end
//! offsets, one per field, in reverse order:
//!
//! ```text
//! origin-1..-2  next record: absolute page offset (REC_NEXT)
//! origin-3      bit 0: 1-byte offsets flag; bits 1..7: n_fields (low)
//! origin-4      bits 0..2: n_fields (high); bits 3..7: heap_no (low)
//! origin-5      heap_no (high)            [heap_no: 13 bits]
//! origin-6      bits 0..3: n_owned; bits 4..7: info bits
//! ```
//!
//! **COMPACT** (new-style) records have a 5-byte fixed header
//! (`REC_N_NEW_EXTRA_BYTES`) preceded by the SQL NULL bitmap of the
//! nullable fields and then the lengths of the variable-length fields,
//! both in reverse order:
//!
//! ```text
//! origin-1..-2  next record: offset relative to this origin, mod page size
//! origin-3      bits 0..2: status (ORDINARY, NODE_PTR, INFIMUM, SUPREMUM);
//!               bits 3..7: heap_no (low)
//! origin-4      heap_no (high)            [heap_no: 13 bits]
//! origin-5      bits 0..3: n_owned; bits 4..7: info bits
//! ```
//!
//! A COMPACT record cannot be parsed without its index ([`IndexDef`]): the
//! number of fields, which fields are nullable and which have a fixed
//! length all come from the index. [`rec_get_offsets`] does the parsing
//! and returns [`RecOffsets`], the equivalent of the 1.0.6 `offsets`
//! array; every field access goes through it.
//!
//! All functions are bounds-checked: a record whose header or fields do
//! not lie inside the buffer is reported as [`DbErr::Corruption`].

use std::fmt::Write as _;

use crate::{
    data::data0types::{DATA_BLOB, DField, DTuple},
    innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE, UNIV_SQL_NULL},
    rem::rem0types::{
        FixedLens, IndexDef, REC_MAX_INDEX_COL_LEN, REC_MAX_N_FIELDS,
        dtype_get_fixed_size_low,
    },
};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};

/// `REC_INFO_MIN_REC_FLAG`: set on the first record of the leftmost page
/// of each non-leaf level.
pub const REC_INFO_MIN_REC_FLAG: u8 = 0x10;
/// `REC_INFO_DELETED_FLAG`: the record is delete-marked.
pub const REC_INFO_DELETED_FLAG: u8 = 0x20;
/// `REC_INFO_BITS_MASK`.
pub const REC_INFO_BITS_MASK: u8 = 0xF0;

/// `REC_N_OLD_EXTRA_BYTES`.
pub const REC_N_OLD_EXTRA_BYTES: usize = 6;
/// `REC_N_NEW_EXTRA_BYTES`.
pub const REC_N_NEW_EXTRA_BYTES: usize = 5;

/// `REC_STATUS_ORDINARY`: a leaf record.
pub const REC_STATUS_ORDINARY: u8 = 0;
/// `REC_STATUS_NODE_PTR`: a node pointer.
pub const REC_STATUS_NODE_PTR: u8 = 1;
/// `REC_STATUS_INFIMUM`.
pub const REC_STATUS_INFIMUM: u8 = 2;
/// `REC_STATUS_SUPREMUM`.
pub const REC_STATUS_SUPREMUM: u8 = 3;
/// `REC_NEW_STATUS_MASK`.
pub const REC_NEW_STATUS_MASK: u8 = 0x7;

/// `REC_NODE_PTR_SIZE`: the child page number in a node pointer.
pub const REC_NODE_PTR_SIZE: usize = 4;

/// `REC_1BYTE_OFFS_LIMIT`.
pub const REC_1BYTE_OFFS_LIMIT: usize = 0x7F;
/// `REC_2BYTE_OFFS_LIMIT`.
pub const REC_2BYTE_OFFS_LIMIT: usize = 0x7FFF;
/// `REC_1BYTE_SQL_NULL_MASK`.
pub const REC_1BYTE_SQL_NULL_MASK: usize = 0x80;
/// `REC_2BYTE_SQL_NULL_MASK`.
pub const REC_2BYTE_SQL_NULL_MASK: usize = 0x8000;
/// `REC_2BYTE_EXTERN_MASK`: the field is stored externally.
pub const REC_2BYTE_EXTERN_MASK: usize = 0x4000;
/// `REC_MAX_DATA_SIZE`.
pub const REC_MAX_DATA_SIZE: usize = 16 * 1024;

/// `BTR_EXTERN_FIELD_REF_SIZE`: the reference to an externally stored
/// column at the end of the locally stored prefix.
pub const BTR_EXTERN_FIELD_REF_SIZE: usize = 20;

// Header field positions (bytes before the origin) and masks.
const REC_NEXT: usize = 2;
const REC_OLD_SHORT: usize = 3;
const REC_OLD_SHORT_MASK: u8 = 0x1;
const REC_OLD_N_FIELDS: usize = 4;
const REC_OLD_N_FIELDS_MASK: u16 = 0x7FE;
const REC_OLD_N_FIELDS_SHIFT: u32 = 1;
const REC_OLD_HEAP_NO: usize = 5;
const REC_NEW_HEAP_NO: usize = 4;
const REC_HEAP_NO_MASK: u16 = 0xFFF8;
const REC_HEAP_NO_SHIFT: u32 = 3;
const REC_OLD_N_OWNED: usize = 6;
const REC_NEW_N_OWNED: usize = 5;
const REC_N_OWNED_MASK: u8 = 0xF;
const REC_OLD_INFO_BITS: usize = 6;
const REC_NEW_INFO_BITS: usize = 5;
const REC_NEW_STATUS: usize = 3;

// ---------------------------------------------------------------------------
// Fixed header fields. `rec` must have the fixed header inside `b`
// (`rec >= REC_N_OLD_EXTRA_BYTES` resp. `REC_N_NEW_EXTRA_BYTES`); the page
// layer only hands out such offsets.

#[inline]
fn get_1(b: &[u8], rec: usize, offs: usize) -> u8 {
    b[rec - offs]
}

#[inline]
fn get_2(b: &[u8], rec: usize, offs: usize) -> u16 {
    u16::from_be_bytes([b[rec - offs], b[rec - offs + 1]])
}

#[inline]
fn set_1(b: &mut [u8], rec: usize, offs: usize, mask: u8, val: u8) {
    let p = rec - offs;
    b[p] = (b[p] & !mask) | (val & mask);
}

#[inline]
fn set_2(b: &mut [u8], rec: usize, offs: usize, mask: u16, val: u16) {
    let p = rec - offs;
    let old = u16::from_be_bytes([b[p], b[p + 1]]);
    let new = (old & !mask) | (val & mask);
    b[p..p + 2].copy_from_slice(&new.to_be_bytes());
}

/// `rec_get_next_offs`: the page offset of the next record, or 0.
#[inline]
pub fn rec_get_next_offs(b: &[u8], rec: usize, comp: bool) -> usize {
    let v = get_2(b, rec, REC_NEXT) as usize;
    if comp {
        if v == 0 { 0 } else { (rec + v) & (UNIV_PAGE_SIZE - 1) }
    } else {
        v
    }
}

/// `rec_set_next_offs_old` / `rec_set_next_offs_new`: `next` is a page
/// offset, or 0 for none.
#[inline]
pub fn rec_set_next_offs(b: &mut [u8], rec: usize, comp: bool, next: usize) {
    let v = if comp && next != 0 {
        (next.wrapping_sub(rec & (UNIV_PAGE_SIZE - 1))) as u16
    } else {
        next as u16
    };
    set_2(b, rec, REC_NEXT, 0xFFFF, v);
}

/// `rec_get_n_owned_old` / `rec_get_n_owned_new`.
#[inline]
pub fn rec_get_n_owned(b: &[u8], rec: usize, comp: bool) -> usize {
    let offs = if comp { REC_NEW_N_OWNED } else { REC_OLD_N_OWNED };
    (get_1(b, rec, offs) & REC_N_OWNED_MASK) as usize
}

/// `rec_set_n_owned_old` / `rec_set_n_owned_new`.
#[inline]
pub fn rec_set_n_owned(b: &mut [u8], rec: usize, comp: bool, n: usize) {
    let offs = if comp { REC_NEW_N_OWNED } else { REC_OLD_N_OWNED };
    set_1(b, rec, offs, REC_N_OWNED_MASK, n as u8);
}

/// `rec_get_heap_no_old` / `rec_get_heap_no_new`.
#[inline]
pub fn rec_get_heap_no(b: &[u8], rec: usize, comp: bool) -> usize {
    let offs = if comp { REC_NEW_HEAP_NO } else { REC_OLD_HEAP_NO };
    ((get_2(b, rec, offs) & REC_HEAP_NO_MASK) >> REC_HEAP_NO_SHIFT) as usize
}

/// `rec_set_heap_no_old` / `rec_set_heap_no_new`.
#[inline]
pub fn rec_set_heap_no(b: &mut [u8], rec: usize, comp: bool, heap_no: usize) {
    let offs = if comp { REC_NEW_HEAP_NO } else { REC_OLD_HEAP_NO };
    set_2(
        b,
        rec,
        offs,
        REC_HEAP_NO_MASK,
        (heap_no as u16) << REC_HEAP_NO_SHIFT,
    );
}

/// `rec_get_info_bits`: the info bits (`REC_INFO_*`, high nibble).
#[inline]
pub fn rec_get_info_bits(b: &[u8], rec: usize, comp: bool) -> u8 {
    let offs = if comp { REC_NEW_INFO_BITS } else { REC_OLD_INFO_BITS };
    get_1(b, rec, offs) & REC_INFO_BITS_MASK
}

/// `rec_set_info_bits_old` / `rec_set_info_bits_new`.
#[inline]
pub fn rec_set_info_bits(b: &mut [u8], rec: usize, comp: bool, bits: u8) {
    let offs = if comp { REC_NEW_INFO_BITS } else { REC_OLD_INFO_BITS };
    set_1(b, rec, offs, REC_INFO_BITS_MASK, bits);
}

/// `rec_get_status`: the status bits of a COMPACT record.
#[inline]
pub fn rec_get_status(b: &[u8], rec: usize) -> u8 {
    get_1(b, rec, REC_NEW_STATUS) & REC_NEW_STATUS_MASK
}

/// `rec_set_status`.
#[inline]
pub fn rec_set_status(b: &mut [u8], rec: usize, status: u8) {
    set_1(b, rec, REC_NEW_STATUS, REC_NEW_STATUS_MASK, status);
}

/// `rec_get_info_and_status_bits`.
pub fn rec_get_info_and_status_bits(b: &[u8], rec: usize, comp: bool) -> u8 {
    if comp {
        rec_get_status(b, rec) | rec_get_info_bits(b, rec, true)
    } else {
        rec_get_info_bits(b, rec, false)
    }
}

/// `rec_set_info_and_status_bits` (COMPACT).
pub fn rec_set_info_and_status_bits(b: &mut [u8], rec: usize, bits: u8) {
    rec_set_status(b, rec, bits & REC_NEW_STATUS_MASK);
    rec_set_info_bits(b, rec, true, bits & !REC_NEW_STATUS_MASK);
}

/// `rec_get_deleted_flag`.
#[inline]
pub fn rec_get_deleted_flag(b: &[u8], rec: usize, comp: bool) -> bool {
    rec_get_info_bits(b, rec, comp) & REC_INFO_DELETED_FLAG != 0
}

/// `rec_set_deleted_flag_old` / `rec_set_deleted_flag_new`.
pub fn rec_set_deleted_flag(b: &mut [u8], rec: usize, comp: bool, on: bool) {
    let bits = rec_get_info_bits(b, rec, comp);
    let bits = if on {
        bits | REC_INFO_DELETED_FLAG
    } else {
        bits & !REC_INFO_DELETED_FLAG
    };
    rec_set_info_bits(b, rec, comp, bits);
}

/// `rec_set_n_owned_new` with a compressed page: the "owned" flag of
/// `rec` in the dense directory of `page_zip` follows (not for the
/// supremum, which has no entry).
///
/// ref: include/rem0rec.ic `rec_set_n_owned_new`.
pub fn rec_set_n_owned_new(
    b: &mut [u8],
    page_zip: Option<&mut crate::page::page0zip::PageZipDes>,
    rec: usize,
    n: usize,
) {
    rec_set_n_owned(b, rec, true, n);
    if let Some(z) = page_zip
        && rec_get_status(b, rec) != REC_STATUS_SUPREMUM
    {
        crate::page::page0zip::page_zip_rec_set_owned(z, rec, n != 0);
    }
}

/// `rec_set_deleted_flag_new` with a compressed page: the delete mark of
/// `rec` in the dense directory of `page_zip` follows.
///
/// ref: include/rem0rec.ic `rec_set_deleted_flag_new`.
pub fn rec_set_deleted_flag_new(
    b: &mut [u8],
    page_zip: Option<&mut crate::page::page0zip::PageZipDes>,
    rec: usize,
    on: bool,
) {
    rec_set_deleted_flag(b, rec, true, on);
    if let Some(z) = page_zip {
        crate::page::page0zip::page_zip_rec_set_deleted(z, rec, on);
    }
}

/// `btr_rec_set_deleted_flag`: the delete mark of a record of either
/// format; `page_zip` only for COMPACT records.
///
/// ref: btr/btr0cur.c `btr_rec_set_deleted_flag`.
pub fn btr_rec_set_deleted_flag(
    b: &mut [u8],
    page_zip: Option<&mut crate::page::page0zip::PageZipDes>,
    rec: usize,
    comp: bool,
    on: bool,
) {
    if comp {
        rec_set_deleted_flag_new(b, page_zip, rec, on);
    } else {
        debug_assert!(page_zip.is_none());
        rec_set_deleted_flag(b, rec, false, on);
    }
}

/// `rec_get_node_ptr_flag`: whether a COMPACT record is a node pointer.
pub fn rec_get_node_ptr_flag(b: &[u8], rec: usize) -> bool {
    rec_get_status(b, rec) == REC_STATUS_NODE_PTR
}

/// `rec_get_n_fields_old`.
#[inline]
pub fn rec_get_n_fields_old(b: &[u8], rec: usize) -> usize {
    ((get_2(b, rec, REC_OLD_N_FIELDS) & REC_OLD_N_FIELDS_MASK)
        >> REC_OLD_N_FIELDS_SHIFT) as usize
}

/// `rec_set_n_fields_old`.
#[inline]
pub fn rec_set_n_fields_old(b: &mut [u8], rec: usize, n: usize) {
    set_2(
        b,
        rec,
        REC_OLD_N_FIELDS,
        REC_OLD_N_FIELDS_MASK,
        (n as u16) << REC_OLD_N_FIELDS_SHIFT,
    );
}

/// `rec_get_1byte_offs_flag`.
#[inline]
pub fn rec_get_1byte_offs_flag(b: &[u8], rec: usize) -> bool {
    get_1(b, rec, REC_OLD_SHORT) & REC_OLD_SHORT_MASK != 0
}

/// `rec_set_1byte_offs_flag`.
#[inline]
pub fn rec_set_1byte_offs_flag(b: &mut [u8], rec: usize, on: bool) {
    set_1(b, rec, REC_OLD_SHORT, REC_OLD_SHORT_MASK, on as u8);
}

/// `rec_get_n_fields`: the number of fields of a record (for COMPACT
/// records as stored for the record's status in `index`).
pub fn rec_get_n_fields(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<usize, DbErr> {
    if !index.comp {
        return Ok(rec_get_n_fields_old(b, rec));
    }
    match rec_get_status(b, rec) {
        REC_STATUS_ORDINARY => Ok(index.n_fields()),
        REC_STATUS_NODE_PTR => Ok(index.n_unique_in_tree() + 1),
        REC_STATUS_INFIMUM | REC_STATUS_SUPREMUM => Ok(1),
        _ => Err(DbErr::Corruption),
    }
}

// ---------------------------------------------------------------------------
// Field offsets.

const OFFS_SQL_NULL: u32 = 1 << 31;
const OFFS_EXTERNAL: u32 = 1 << 30;
const OFFS_MASK: u32 = OFFS_EXTERNAL - 1;

/// The parsed layout of one record: `rec_get_offsets`.
///
/// Field positions are relative to the record origin. If a page leaves out
/// the first bytes of its keys, they are the positions on the page
/// (`page_rec_get_offsets`), and only fields behind these bytes have one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecOffsets {
    comp: bool,
    extra: usize,
    any_ext: bool,
    /// The bytes that are missing at the beginning of the first field.
    left_out: usize,
    /// Per field: end offset, plus `OFFS_SQL_NULL` / `OFFS_EXTERNAL`.
    ends: Vec<u32>,
}

/// The memory of a copy of a record and of its offsets, for the next copy.
#[derive(Debug, Default)]
pub(crate) struct RecMemory {
    pub(crate) buf: Vec<u8>,
    pub(crate) ends: Vec<u32>,
}

impl RecOffsets {
    /// The memory of offsets that aren't used any more.
    pub(crate) fn take_ends(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.ends)
    }

    /// The size of [`Self::take_ends`].
    pub(crate) fn memory_size(&self) -> usize {
        size_of::<u32>() * self.ends.capacity()
    }

    /// `rec_offs_comp`.
    pub fn comp(&self) -> bool {
        self.comp
    }

    /// `rec_offs_n_fields`.
    pub fn n_fields(&self) -> usize {
        self.ends.len()
    }

    /// `rec_offs_extra_size`: bytes before the origin.
    pub fn extra_size(&self) -> usize {
        self.extra
    }

    /// `rec_offs_data_size`: bytes from the origin to the end.
    pub fn data_size(&self) -> usize {
        self.whole_end(self.n_fields()).saturating_sub(self.left_out)
    }

    /// The bytes that the first `n` fields have in the whole record.
    #[inline]
    pub fn whole_end(&self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.ends[n - 1] & OFFS_MASK) as usize }
    }

    /// The number of bytes that the page leaves out of the record.
    pub fn left_out(&self) -> usize {
        self.left_out
    }

    /// These offsets for a record that lacks its first `left_out` bytes.
    pub(crate) fn with_left_out(self, left_out: usize) -> Self {
        RecOffsets { left_out, ..self }
    }

    /// `rec_offs_size`.
    pub fn size(&self) -> usize {
        self.extra + self.data_size()
    }

    /// The sizes of the record.
    pub fn sizes(&self) -> RecSizes {
        RecSizes { size: self.size(), extra: self.extra }
    }

    /// `rec_get_nth_field_offs`: `(start, len)` of field `n`, relative to
    /// the origin; `len` is `None` for SQL NULL. A field that begins in the
    /// bytes that are left out has no position: asking for it is a mistake
    /// in the program.
    pub fn nth(&self, n: usize) -> (usize, Option<usize>) {
        self.nth_on_page(n).expect("field isn't whole")
    }

    /// [`Self::nth`] for an `n` that a damaged page or log can determine:
    /// `Corruption` if the field has no position.
    pub fn nth_on_page(
        &self,
        n: usize,
    ) -> Result<(usize, Option<usize>), DbErr> {
        let start = self.whole_end(n);
        let pos = start.checked_sub(self.left_out).ok_or(DbErr::Corruption)?;
        let e = self.ends[n];
        let len =
            (e & OFFS_SQL_NULL == 0).then(|| (e & OFFS_MASK) as usize - start);
        Ok((pos, len))
    }

    /// All fields of a whole record, whose data begins with `data`. `None` for
    /// SQL NULL.
    pub fn fields<'a>(
        &'a self,
        data: &'a [u8],
    ) -> impl Iterator<Item = Option<&'a [u8]>> {
        debug_assert_eq!(self.left_out, 0);
        let mut start = 0;
        self.ends.iter().map(move |e| {
            let end = (e & OFFS_MASK) as usize;
            let from = std::mem::replace(&mut start, end);
            (e & OFFS_SQL_NULL == 0).then(|| &data[from..end])
        })
    }

    /// `rec_offs_nth_size`: the stored size of field `n` (0 for a NULL
    /// field of a COMPACT record).
    pub fn nth_size(&self, n: usize) -> usize {
        self.whole_end(n + 1) - self.whole_end(n)
    }

    /// `rec_offs_nth_sql_null`.
    pub fn nth_sql_null(&self, n: usize) -> bool {
        self.ends[n] & OFFS_SQL_NULL != 0
    }

    /// `rec_offs_nth_extern`.
    pub fn nth_extern(&self, n: usize) -> bool {
        self.ends[n] & OFFS_EXTERNAL != 0
    }

    /// `rec_offs_any_extern`.
    pub fn any_extern(&self) -> bool {
        self.any_ext
    }

    /// `rec_offs_n_extern`.
    pub fn n_extern(&self) -> usize {
        if !self.any_ext {
            return 0;
        }
        (0..self.n_fields()).filter(|&i| self.nth_extern(i)).count()
    }

    /// `rec_offs_make_nth_extern`: marks field `n` as stored externally
    /// in the offsets (the record itself is changed separately).
    pub fn make_nth_extern(&mut self, n: usize) {
        self.ends[n] |= OFFS_EXTERNAL;
        self.any_ext = true;
    }
}

/// How large a record is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecSizes {
    /// All bytes.
    pub size: usize,
    /// Those before the origin.
    pub extra: usize,
}

/// Reads a byte at `p`, or fails if it lies outside the buffer.
#[inline]
fn byte_at(b: &[u8], p: isize) -> Result<u8, DbErr> {
    if p < 0 {
        return Err(DbErr::Corruption);
    }
    b.get(p as usize).copied().ok_or(DbErr::Corruption)
}

/// `rec_get_offsets`: parses the header of the record at `rec` for at
/// most `n_limit` fields (`usize::MAX` for all). The record is whole: for one
/// on a page, use `page_rec_get_offsets`.
pub fn rec_get_offsets(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n_limit: usize,
) -> Result<RecOffsets, DbErr> {
    rec_get_offsets_left_out(b, rec, index, n_limit, 0)
}

/// [`rec_get_offsets`] for a record that lacks its first `left_out` bytes.
#[inline]
pub fn rec_get_offsets_left_out(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n_limit: usize,
    left_out: usize,
) -> Result<RecOffsets, DbErr> {
    rec_get_offsets_in(b, rec, index, n_limit, left_out, Vec::new())
}

/// [`rec_get_offsets_left_out`] in the memory of `ends`.
#[inline]
pub(crate) fn rec_get_offsets_in(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n_limit: usize,
    left_out: usize,
    mut ends: Vec<u32>,
) -> Result<RecOffsets, DbErr> {
    ends.clear();
    let offs = if index.comp {
        rec_init_offsets_comp(b, rec, index, n_limit, ends)?
    } else {
        rec_init_offsets_old(b, rec, n_limit, ends)?
    }
    .with_left_out(left_out);
    if left_out > 0 {
        // Only bytes of a normalised key can be missing. So each column
        // behind it has a position. An index from the log doesn't say that
        // it is normalised.
        let n = index.n_unique_in_tree();
        if offs.n_fields() >= n && offs.whole_end(n) < left_out {
            return Err(DbErr::Corruption);
        }
    }
    if rec < offs.extra || rec + offs.data_size() > b.len() {
        return Err(DbErr::Corruption);
    }
    Ok(offs)
}

fn rec_init_offsets_old(
    b: &[u8],
    rec: usize,
    n_limit: usize,
    mut ends: Vec<u32>,
) -> Result<RecOffsets, DbErr> {
    if rec < REC_N_OLD_EXTRA_BYTES || rec > b.len() {
        return Err(DbErr::Corruption);
    }
    let n_stored = rec_get_n_fields_old(b, rec);
    if n_stored == 0 || n_stored > REC_MAX_N_FIELDS {
        return Err(DbErr::Corruption);
    }
    let n = n_stored.min(n_limit);
    let short = rec_get_1byte_offs_flag(b, rec);
    ends.reserve_exact(n);
    let mut any_ext = false;
    let extra;
    if short {
        extra = REC_N_OLD_EXTRA_BYTES + n_stored;
        if rec < extra {
            return Err(DbErr::Corruption);
        }
        for i in 0..n {
            let v = b[rec - (REC_N_OLD_EXTRA_BYTES + i + 1)] as usize;
            let mut e = (v & !REC_1BYTE_SQL_NULL_MASK) as u32;
            if v & REC_1BYTE_SQL_NULL_MASK != 0 {
                e |= OFFS_SQL_NULL;
            }
            ends.push(e);
        }
    } else {
        extra = REC_N_OLD_EXTRA_BYTES + 2 * n_stored;
        if rec < extra {
            return Err(DbErr::Corruption);
        }
        for i in 0..n {
            let p = rec - (REC_N_OLD_EXTRA_BYTES + 2 * i + 2);
            let v = u16::from_be_bytes([b[p], b[p + 1]]) as usize;
            let mut e = (v & !(REC_2BYTE_SQL_NULL_MASK
                | REC_2BYTE_EXTERN_MASK)) as u32;
            if v & REC_2BYTE_SQL_NULL_MASK != 0 {
                e |= OFFS_SQL_NULL;
            }
            if v & REC_2BYTE_EXTERN_MASK != 0 {
                e |= OFFS_EXTERNAL;
                any_ext = true;
            }
            ends.push(e);
        }
    }
    // In 1.0.6 the extra size is computed from the *limited* number of
    // fields (rec_init_offsets uses rec_offs_n_fields(offsets)); keep that.
    let extra = if short {
        REC_N_OLD_EXTRA_BYTES + n
    } else {
        REC_N_OLD_EXTRA_BYTES + 2 * n
    };
    let mut prev = 0u32;
    for e in &ends {
        let v = e & OFFS_MASK;
        if v < prev {
            return Err(DbErr::Corruption);
        }
        prev = v;
    }
    Ok(RecOffsets { comp: false, extra, any_ext, left_out: 0, ends })
}

fn rec_init_offsets_comp(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n_limit: usize,
    mut ends: Vec<u32>,
) -> Result<RecOffsets, DbErr> {
    let (extra, any_ext) = rec_ends_comp(b, rec, index, n_limit, &mut ends)?;
    Ok(RecOffsets { comp: true, extra, any_ext, left_out: 0, ends })
}

/// Where the ends of the fields of a record go.
trait Ends {
    /// `n` ends will come.
    fn expect(&mut self, n: usize);
    fn add(&mut self, end: u32);
    /// Adds each of `ends`, plus `shift`.
    fn add_shifted(&mut self, ends: &[u32], shift: u32);
}

impl Ends for Vec<u32> {
    fn expect(&mut self, n: usize) {
        self.reserve_exact(n);
    }

    #[inline]
    fn add(&mut self, end: u32) {
        self.push(end);
    }

    #[inline]
    fn add_shifted(&mut self, ends: &[u32], shift: u32) {
        self.extend(ends.iter().map(|end| end + shift));
    }
}

/// Only the ends of the last two fields.
#[derive(Default)]
struct LastEnds([u32; 2]);

impl Ends for LastEnds {
    fn expect(&mut self, _: usize) {}

    #[inline]
    fn add(&mut self, end: u32) {
        self.0 = [self.0[1], end];
    }

    #[inline]
    fn add_shifted(&mut self, ends: &[u32], shift: u32) {
        for end in &ends[ends.len().saturating_sub(2)..] {
            self.add(end + shift);
        }
    }
}

/// Reads the ends of the first `n_limit` fields of a COMPACT record. Returns
/// its extra size, and whether a field is stored externally.
#[inline]
fn rec_ends_comp(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n_limit: usize,
    ends: &mut impl Ends,
) -> Result<(usize, bool), DbErr> {
    if rec < REC_N_NEW_EXTRA_BYTES || rec > b.len() {
        return Err(DbErr::Corruption);
    }
    let status = rec_get_status(b, rec);
    let (n_all, node_ptr_field) = match status {
        REC_STATUS_INFIMUM | REC_STATUS_SUPREMUM => {
            ends.expect(1);
            ends.add(8);
            return Ok((REC_N_NEW_EXTRA_BYTES, false));
        }
        REC_STATUS_NODE_PTR => {
            let n = index.n_unique_in_tree();
            (n + 1, Some(n))
        }
        REC_STATUS_ORDINARY => (index.n_fields(), None),
        _ => return Err(DbErr::Corruption),
    };
    let n = n_all.min(n_limit);
    ends.expect(n);
    // Node pointers have few fields.
    let fixed = index.fixed_lens.as_ref().filter(|_| node_ptr_field.is_none());
    let Some(fixed) = fixed else {
        return ends_one_by_one(b, rec, index, n, node_ptr_field, ends);
    };
    let nulls_end = rec - REC_N_NEW_EXTRA_BYTES;
    let has_no_null = nulls_end
        .checked_sub(index.n_nullable.div_ceil(8))
        .is_some_and(|from| b[from..nulls_end].iter().all(|&x| x == 0));
    #[cfg(test)]
    let has_no_null = has_no_null || is_planted(Plant::NullNotSeen);
    if !has_no_null {
        return ends_one_by_one(b, rec, index, n, None, ends);
    }
    #[cfg(debug_assertions)]
    {
        let (mut quick, mut one_by_one) = (Vec::new(), Vec::new());
        let a = ends_without_null(b, rec, index, fixed, n, &mut quick);
        let b = ends_one_by_one(b, rec, index, n, None, &mut one_by_one);
        assert_eq!((a, quick), (b, one_by_one), "ends of the fields");
    }
    ends_without_null(b, rec, index, fixed, n, ends)
}

/// [`rec_ends_comp`] for the first `n` fields of an ordinary record without SQL
/// NULL. It looks only at the fields of variable length.
#[inline]
fn ends_without_null(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    fixed: &FixedLens,
    n: usize,
    ends: &mut impl Ends,
) -> Result<(usize, bool), DbErr> {
    let mut lens = rec as isize
        - (REC_N_NEW_EXTRA_BYTES + 1 + index.n_nullable.div_ceil(8)) as isize;
    let sums = &fixed.sums[..n];
    // The sum of the variable lengths so far, and the next field.
    let (mut variable, mut next) = (0, 0);
    let mut any_ext = false;
    for &(i, is_big) in &fixed.variable {
        if i >= n {
            break;
        }
        ends.add_shifted(&sums[next..i], variable);
        let (len, is_ext) = var_len(b, &mut lens, is_big)?;
        variable += len;
        let end = sums[i] + variable;
        ends.add(if is_ext { end | OFFS_EXTERNAL } else { end });
        any_ext |= is_ext;
        next = i + 1;
    }
    ends.add_shifted(&sums[next..], variable);
    let extra = (rec as isize - (lens + 1)) as usize;
    Ok((extra, any_ext))
}

/// The length of a field of variable length, which is at `lens`, and whether it
/// is stored externally. `lens` goes on to the next length. For `is_big`, see
/// `FieldDef::is_big`.
#[inline]
fn var_len(
    b: &[u8],
    lens: &mut isize,
    is_big: bool,
) -> Result<(u32, bool), DbErr> {
    let len = byte_at(b, *lens)? as u32;
    *lens -= 1;
    if !is_big || len & 0x80 == 0 {
        return Ok((len, false));
    }
    let len = (len << 8) | byte_at(b, *lens)? as u32;
    *lens -= 1;
    Ok((len & 0x3FFF, len & 0x4000 != 0))
}

/// [`rec_ends_comp`] for the first `n` fields of any record.
fn ends_one_by_one(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n: usize,
    node_ptr_field: Option<usize>,
    ends: &mut impl Ends,
) -> Result<(usize, bool), DbErr> {
    let mut nulls = rec as isize - (REC_N_NEW_EXTRA_BYTES as isize + 1);
    let mut lens = nulls - index.n_nullable.div_ceil(8) as isize;
    let mut offs: u32 = 0;
    let mut null_mask: u32 = 1;
    let mut any_ext = false;
    for i in 0..n {
        if Some(i) == node_ptr_field {
            offs += REC_NODE_PTR_SIZE as u32;
            ends.add(offs);
            continue;
        }
        let field = index.fields.get(i).ok_or(DbErr::Corruption)?;
        if field.nullable() {
            if null_mask & 0xFF == 0 {
                nulls -= 1;
                null_mask = 1;
            }
            let is_null = byte_at(b, nulls)? as u32 & null_mask != 0;
            null_mask <<= 1;
            if is_null {
                ends.add(offs | OFFS_SQL_NULL);
                continue;
            }
        }
        if field.fixed_len == 0 {
            let (len, is_ext) = var_len(b, &mut lens, field.is_big())?;
            offs += len;
            if is_ext {
                if node_ptr_field.is_some() {
                    // Node pointers never contain external fields.
                    return Err(DbErr::Corruption);
                }
                any_ext = true;
                ends.add(offs | OFFS_EXTERNAL);
                continue;
            }
        } else {
            offs += field.fixed_len as u32;
        }
        ends.add(offs);
    }
    let extra = (rec as isize - (lens + 1)) as usize;
    Ok((extra, any_ext))
}

/// The child page number in the COMPACT node pointer `rec`, which lacks its
/// first `left_out` bytes, with the checks of [`rec_get_offsets_left_out`].
/// `None`: `rec` isn't such a record.
pub fn rec_get_node_ptr_child(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    left_out: usize,
) -> Result<Option<[u8; REC_NODE_PTR_SIZE]>, DbErr> {
    if !index.comp
        || !(REC_N_NEW_EXTRA_BYTES..=b.len()).contains(&rec)
        || rec_get_status(b, rec) != REC_STATUS_NODE_PTR
    {
        return Ok(None);
    }
    let mut ends = LastEnds::default();
    let (extra, _) = rec_ends_comp(b, rec, index, usize::MAX, &mut ends)?;
    // The page number is behind the key.
    let key_end = (ends.0[0] & OFFS_MASK) as usize;
    let at = key_end.checked_sub(left_out).ok_or(DbErr::Corruption)?;
    if rec < extra {
        return Err(DbErr::Corruption);
    }
    let child = b.get(rec + at..).and_then(|b| b.first_chunk());
    child.copied().map(Some).ok_or(DbErr::Corruption)
}

/// The [`RecSizes`] of the record `rec`, which lacks its first `left_out`
/// bytes, as those of [`rec_get_offsets_left_out`].
pub fn rec_get_sizes(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    left_out: usize,
) -> Result<RecSizes, DbErr> {
    if !index.comp || left_out > 0 {
        let offsets =
            rec_get_offsets_left_out(b, rec, index, usize::MAX, left_out)?;
        return Ok(offsets.sizes());
    }
    let mut ends = LastEnds::default();
    let (extra, _) = rec_ends_comp(b, rec, index, usize::MAX, &mut ends)?;
    let data = (ends.0[1] & OFFS_MASK) as usize;
    if rec < extra || rec + data > b.len() {
        return Err(DbErr::Corruption);
    }
    Ok(RecSizes { size: extra + data, extra })
}

/// `rec_get_offsets_reverse`: the offsets of a COMPACT record whose
/// extra bytes, without the fixed `REC_N_NEW_EXTRA_BYTES`, are stored in
/// reverse order at the start of `extra` (as in the modification log of
/// a compressed page). `node_ptr` selects the node pointer layout. The
/// extra size of the result includes `REC_N_NEW_EXTRA_BYTES`.
pub fn rec_get_offsets_reverse(
    extra: &[u8],
    index: &IndexDef,
    node_ptr: bool,
) -> Result<RecOffsets, DbErr> {
    let (n, node_ptr_field) = if node_ptr {
        let n = index.n_unique_in_tree();
        (n + 1, Some(n))
    } else {
        (index.n_fields(), None)
    };
    let at = |p: usize| extra.get(p).copied().ok_or(DbErr::Corruption);
    let mut nulls = 0usize;
    let mut lens = index.n_nullable.div_ceil(8);
    let mut offs: u32 = 0;
    let mut null_mask: u32 = 1;
    let mut any_ext = false;
    let mut ends = Vec::with_capacity(n);
    for i in 0..n.max(1) {
        if Some(i) == node_ptr_field {
            offs += REC_NODE_PTR_SIZE as u32;
            ends.push(offs);
            continue;
        }
        let field = index.fields.get(i).ok_or(DbErr::Corruption)?;
        if field.nullable() {
            if null_mask & 0xFF == 0 {
                nulls += 1;
                null_mask = 1;
            }
            let is_null = at(nulls)? as u32 & null_mask != 0;
            null_mask <<= 1;
            if is_null {
                ends.push(offs | OFFS_SQL_NULL);
                continue;
            }
        }
        if field.fixed_len == 0 {
            let mut len = at(lens)? as u32;
            lens += 1;
            if field.is_big() && len & 0x80 != 0 {
                len = (len << 8) | at(lens)? as u32;
                lens += 1;
                offs += len & 0x3FFF;
                if len & 0x4000 != 0 {
                    any_ext = true;
                    ends.push(offs | OFFS_EXTERNAL);
                } else {
                    ends.push(offs);
                }
                continue;
            }
            offs += len;
        } else {
            offs += field.fixed_len as u32;
        }
        ends.push(offs);
    }
    Ok(RecOffsets {
        comp: true,
        extra: lens + REC_N_NEW_EXTRA_BYTES,
        any_ext,
        left_out: 0,
        ends,
    })
}

/// `rec_get_nth_field`: the bytes of field `n`, or `None` for SQL NULL.
/// `offsets` must come from [`rec_get_offsets`] on the same record.
#[inline]
pub fn rec_get_nth_field<'a>(
    b: &'a [u8],
    rec: usize,
    offsets: &RecOffsets,
    n: usize,
) -> Option<&'a [u8]> {
    let (start, len) = offsets.nth(n);
    len.map(|l| &b[rec + start..rec + start + l])
}

/// `rec_get_start`: the offset of the first header byte.
pub fn rec_get_start(rec: usize, offsets: &RecOffsets) -> usize {
    rec - offsets.extra_size()
}

/// `rec_get_end`: the offset just past the data.
pub fn rec_get_end(rec: usize, offsets: &RecOffsets) -> usize {
    rec + offsets.data_size()
}

/// `rec_copy`: copies the record (header and data) to `dst` so that it
/// starts at `dst_start`. Returns the origin of the copy.
pub fn rec_copy(
    dst: &mut [u8],
    dst_start: usize,
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> Result<usize, DbErr> {
    let size = offsets.size();
    let start = rec_get_start(rec, offsets);
    let d =
        dst.get_mut(dst_start..dst_start + size).ok_or(DbErr::Corruption)?;
    d.copy_from_slice(src.get(start..start + size).ok_or(DbErr::Corruption)?);
    Ok(dst_start + offsets.extra_size())
}

/// The size that a record with the given `offsets` has on a page that leaves
/// out the first `left_out` bytes of its keys.
pub fn rec_size_left_out(
    offsets: &RecOffsets,
    left_out: usize,
) -> Result<usize, DbErr> {
    let whole = offsets.whole_end(offsets.n_fields());
    if left_out > whole {
        return Err(DbErr::Corruption);
    }
    Ok(offsets.extra_size() + whole - left_out)
}

/// [`rec_copy`] between places that leave out another number of bytes at the
/// beginning of the key. At `rec` the bytes `missing` are left out, and the
/// copy leaves out the first `left_out` ones. A whole record has none missing.
/// The header stays the same, because it always has the lengths of the whole
/// fields.
pub fn rec_copy_left_out(
    dst: &mut [u8],
    dst_start: usize,
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
    missing: &[u8],
    left_out: usize,
) -> Result<usize, DbErr> {
    if missing.len() != offsets.left_out() {
        return Err(DbErr::Corruption);
    }
    let size = rec_size_left_out(offsets, left_out)?;
    let end = rec + offsets.data_size();
    let header =
        src.get(rec_get_start(rec, offsets)..rec).ok_or(DbErr::Corruption)?;
    // Either some bytes come back, or some more go away, or neither.
    let back = missing.get(left_out..).unwrap_or(&[]);
    let away = left_out.saturating_sub(missing.len());
    let rest = src.get(rec + away..end).ok_or(DbErr::Corruption)?;
    let d =
        dst.get_mut(dst_start..dst_start + size).ok_or(DbErr::Corruption)?;
    let (to_header, d) = d.split_at_mut(header.len());
    let (to_back, to_rest) = d.split_at_mut(back.len());
    to_header.copy_from_slice(header);
    to_back.copy_from_slice(back);
    to_rest.copy_from_slice(rest);
    Ok(dst_start + offsets.extra_size())
}

/// `rec_copy` within one buffer: copies the record at `rec` to
/// `dst_start`. The areas may overlap.
pub fn rec_copy_within(
    b: &mut [u8],
    dst_start: usize,
    rec: usize,
    offsets: &RecOffsets,
) -> Result<usize, DbErr> {
    let size = offsets.size();
    let start = rec_get_start(rec, offsets);
    if start + size > b.len() || dst_start + size > b.len() {
        return Err(DbErr::Corruption);
    }
    b.copy_within(start..start + size, dst_start);
    Ok(dst_start + offsets.extra_size())
}

/// The record as an owned buffer: `(bytes, origin)`.
pub fn rec_to_owned(
    b: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> (Vec<u8>, usize) {
    let start = rec_get_start(rec, offsets);
    (b[start..rec + offsets.data_size()].to_vec(), offsets.extra_size())
}

// ---------------------------------------------------------------------------
// Building records from tuples.

/// `dtype_get_sql_null_size` for a field of a REDUNDANT record.
fn sql_null_size(f: &DField) -> usize {
    let t = &f.dtype;
    dtype_get_fixed_size_low(
        t.m_type,
        t.pr_type as u32,
        t.len as usize,
        t.mb_min_len,
        t.mb_max_len,
        false,
    )
}

/// `dtuple_get_data_size(tuple, 0)`: the data size of `fields` in a
/// REDUNDANT record.
pub fn dtuple_get_data_size_old(fields: &[DField]) -> usize {
    fields
        .iter()
        .map(|f| if f.dfield_is_null() { sql_null_size(f) } else { f.len })
        .sum()
}

/// `rec_get_converted_extra_size` (REDUNDANT).
pub fn rec_get_converted_extra_size(
    data_size: usize,
    n_fields: usize,
    n_ext: usize,
) -> usize {
    if n_ext == 0 && data_size <= REC_1BYTE_OFFS_LIMIT {
        REC_N_OLD_EXTRA_BYTES + n_fields
    } else {
        REC_N_OLD_EXTRA_BYTES + 2 * n_fields
    }
}

/// `rec_get_converted_size_comp_prefix`: `(total size, extra size)` of
/// the first fields of a COMPACT record.
pub fn rec_get_converted_size_comp_prefix(
    index: &IndexDef,
    fields: &[DField],
) -> Result<(usize, usize), DbErr> {
    let mut extra = REC_N_NEW_EXTRA_BYTES + index.n_nullable.div_ceil(8);
    let mut data = 0;
    for (i, f) in fields.iter().enumerate() {
        let field = index.fields.get(i).ok_or(DbErr::Corruption)?;
        if f.dfield_is_null() {
            continue;
        }
        let len = f.len;
        if field.fixed_len != 0 {
            // dict_index_add_col guarantees len == fixed_len.
        } else if f.dfield_is_ext() {
            extra += 2;
        } else if len < 128
            || (field.col_len < 256 && field.mtype as usize != DATA_BLOB)
        {
            extra += 1;
        } else {
            extra += 2;
        }
        data += len;
    }
    Ok((extra + data, extra))
}

/// `rec_get_converted_size_comp`: `(total size, extra size)`.
pub fn rec_get_converted_size_comp(
    index: &IndexDef,
    status: u8,
    fields: &[DField],
) -> Result<(usize, usize), DbErr> {
    match status {
        REC_STATUS_ORDINARY => {
            rec_get_converted_size_comp_prefix(index, fields)
        }
        REC_STATUS_NODE_PTR => {
            let n = fields.len().checked_sub(1).ok_or(DbErr::Corruption)?;
            let (s, e) =
                rec_get_converted_size_comp_prefix(index, &fields[..n])?;
            Ok((s + REC_NODE_PTR_SIZE, e))
        }
        REC_STATUS_INFIMUM | REC_STATUS_SUPREMUM => {
            Ok((REC_N_NEW_EXTRA_BYTES + 8, REC_N_NEW_EXTRA_BYTES))
        }
        _ => Err(DbErr::Corruption),
    }
}

fn tuple_fields(dtuple: &DTuple) -> &[DField] {
    &dtuple.fields[..dtuple.n_fields]
}

/// `rec_get_converted_size`: the size of the record `dtuple` converts to.
pub fn rec_get_converted_size(
    index: &IndexDef,
    dtuple: &DTuple,
    n_ext: usize,
) -> Result<usize, DbErr> {
    Ok(rec_converted_sizes(index, dtuple, n_ext)?.size)
}

/// The sizes of the record `dtuple` converts to.
pub(crate) fn rec_converted_sizes(
    index: &IndexDef,
    dtuple: &DTuple,
    n_ext: usize,
) -> Result<RecSizes, DbErr> {
    let fields = tuple_fields(dtuple);
    if index.comp {
        let status = dtuple.info_bits as u8 & REC_NEW_STATUS_MASK;
        let (size, extra) =
            rec_get_converted_size_comp(index, status, fields)?;
        return Ok(RecSizes { size, extra });
    }
    let data = dtuple_get_data_size_old(fields);
    let extra = rec_get_converted_extra_size(data, fields.len(), n_ext);
    Ok(RecSizes { size: data + extra, extra })
}

/// `rec_convert_dtuple_to_rec`: writes the record for `dtuple` into
/// `buf` starting at `start` and returns its origin. `buf[start..]` must
/// have room for [`rec_get_converted_size`] bytes.
pub fn rec_convert_dtuple_to_rec(
    buf: &mut [u8],
    start: usize,
    index: &IndexDef,
    dtuple: &DTuple,
    n_ext: usize,
) -> Result<usize, DbErr> {
    let sizes = rec_converted_sizes(index, dtuple, n_ext)?;
    rec_convert_with_sizes(buf, start, index, dtuple, n_ext, sizes)
}

/// [`rec_convert_dtuple_to_rec`] with the result of [`rec_converted_sizes`].
pub(crate) fn rec_convert_with_sizes(
    buf: &mut [u8],
    start: usize,
    index: &IndexDef,
    dtuple: &DTuple,
    n_ext: usize,
    RecSizes { size, extra }: RecSizes,
) -> Result<usize, DbErr> {
    let fields = tuple_fields(dtuple);
    if fields.is_empty() || fields.len() > REC_MAX_N_FIELDS {
        return Err(DbErr::Corruption);
    }
    if start + size > buf.len() {
        return Err(DbErr::Corruption);
    }
    if index.comp {
        let status = dtuple.info_bits as u8 & REC_NEW_STATUS_MASK;
        let rec = start + extra;
        rec_convert_dtuple_to_rec_comp(
            buf,
            rec,
            REC_N_NEW_EXTRA_BYTES,
            index,
            status,
            fields,
        )?;
        rec_set_info_and_status_bits(buf, rec, dtuple.info_bits as u8);
        Ok(rec)
    } else {
        Ok(rec_convert_dtuple_to_rec_old(buf, start, dtuple, n_ext))
    }
}

fn rec_convert_dtuple_to_rec_old(
    buf: &mut [u8],
    start: usize,
    dtuple: &DTuple,
    n_ext: usize,
) -> usize {
    let fields = tuple_fields(dtuple);
    let n_fields = fields.len();
    let data_size = dtuple_get_data_size_old(fields);
    let rec = start + rec_get_converted_extra_size(data_size, n_fields, n_ext);
    // The fixed header bytes that are bit fields start from zero.
    buf[rec - REC_N_OLD_EXTRA_BYTES..rec].fill(0);
    rec_set_n_fields_old(buf, rec, n_fields);
    rec_set_info_bits(
        buf,
        rec,
        false,
        dtuple.info_bits as u8 & REC_INFO_BITS_MASK,
    );
    let short = n_ext == 0 && data_size <= REC_1BYTE_OFFS_LIMIT;
    rec_set_1byte_offs_flag(buf, rec, short);
    let mut end = 0usize;
    for (i, f) in fields.iter().enumerate() {
        let ored = if f.dfield_is_null() {
            let len = sql_null_size(f);
            buf[rec + end..rec + end + len].fill(0);
            end += len;
            end | if short {
                REC_1BYTE_SQL_NULL_MASK
            } else {
                REC_2BYTE_SQL_NULL_MASK
            }
        } else {
            let len = f.len;
            buf[rec + end..rec + end + len].copy_from_slice(&f.data[..len]);
            end += len;
            if !short && f.dfield_is_ext() {
                end | REC_2BYTE_EXTERN_MASK
            } else {
                end
            }
        };
        if short {
            buf[rec - (REC_N_OLD_EXTRA_BYTES + i + 1)] = ored as u8;
        } else {
            let p = rec - (REC_N_OLD_EXTRA_BYTES + 2 * i + 2);
            buf[p..p + 2].copy_from_slice(&(ored as u16).to_be_bytes());
        }
    }
    rec
}

/// `rec_convert_dtuple_to_rec_comp`: writes the null bitmap, the lengths
/// and the data of a COMPACT record whose origin is `rec`; `extra` is the
/// size of the fixed header (`REC_N_NEW_EXTRA_BYTES`, or 0 for the
/// header-less copies used by `row0merge`).
pub fn rec_convert_dtuple_to_rec_comp(
    buf: &mut [u8],
    rec: usize,
    extra: usize,
    index: &IndexDef,
    status: u8,
    fields: &[DField],
) -> Result<(), DbErr> {
    let node_ptr_field = match status {
        REC_STATUS_ORDINARY | REC_STATUS_INFIMUM | REC_STATUS_SUPREMUM => None,
        REC_STATUS_NODE_PTR => Some(fields.len() - 1),
        _ => return Err(DbErr::Corruption),
    };
    // As in 1.0.6, `nulls` and `lens` point one byte below the area they
    // fill downwards; they may point below the buffer (wrapping) when
    // the record has no nullable or variable-length fields.
    let mut nulls = rec.wrapping_sub(extra + 1);
    let n_null_bytes = index.n_nullable.div_ceil(8);
    let mut lens = nulls.wrapping_sub(n_null_bytes);
    if n_null_bytes > 0 {
        buf[rec - extra - n_null_bytes..rec - extra].fill(0);
    }
    let mut end = rec;
    let mut null_mask: u32 = 1;
    for (i, f) in fields.iter().enumerate() {
        let len = f.len;
        if Some(i) == node_ptr_field {
            buf[end..end + 4].copy_from_slice(&f.data[..4]);
            break;
        }
        if f.dtype.pr_type & crate::data::data0types::DATA_NOT_NULL == 0 {
            if null_mask & 0xFF == 0 {
                nulls = nulls.wrapping_sub(1);
                null_mask = 1;
            }
            if f.dfield_is_null() {
                buf[nulls] |= null_mask as u8;
                null_mask <<= 1;
                continue;
            }
            null_mask <<= 1;
        }
        if f.dfield_is_null() {
            return Err(DbErr::Corruption);
        }
        let fixed_len = index.fields.get(i).map_or(0, |fd| fd.fixed_len);
        if fixed_len != 0 {
            // len == fixed_len
        } else if f.dfield_is_ext() {
            if len > REC_MAX_INDEX_COL_LEN + BTR_EXTERN_FIELD_REF_SIZE {
                return Err(DbErr::Corruption);
            }
            buf[lens] = ((len >> 8) as u8) | 0xC0;
            lens = lens.wrapping_sub(1);
            buf[lens] = len as u8;
            lens = lens.wrapping_sub(1);
        } else if len < 128
            || (f.dtype.len < 256 && f.dtype.m_type as usize != DATA_BLOB)
        {
            buf[lens] = len as u8;
            lens = lens.wrapping_sub(1);
        } else {
            buf[lens] = ((len >> 8) as u8) | 0x80;
            lens = lens.wrapping_sub(1);
            buf[lens] = len as u8;
            lens = lens.wrapping_sub(1);
        }
        buf[end..end + len].copy_from_slice(&f.data[..len]);
        end += len;
    }
    Ok(())
}

/// Builds the record for `dtuple` in a new buffer: `(bytes, origin)`.
pub fn rec_convert_dtuple_to_owned(
    index: &IndexDef,
    dtuple: &DTuple,
    n_ext: usize,
) -> Result<(Vec<u8>, usize), DbErr> {
    let sizes = rec_converted_sizes(index, dtuple, n_ext)?;
    let mut buf = vec![0u8; sizes.size];
    let rec =
        rec_convert_with_sizes(&mut buf, 0, index, dtuple, n_ext, sizes)?;
    Ok((buf, rec))
}

/// [`rec_convert_dtuple_to_owned`] for a page that leaves out the bytes
/// `left_out`, with the offsets of the record. The key must begin with them:
/// otherwise the tuple doesn't belong to the page.
pub fn rec_convert_dtuple_left_out(
    index: &IndexDef,
    dtuple: &DTuple,
    n_ext: usize,
    left_out: &[u8],
) -> Result<(Vec<u8>, usize, RecOffsets), DbErr> {
    let (mut buf, rec) = rec_convert_dtuple_to_owned(index, dtuple, n_ext)?;
    let mut offsets = rec_get_offsets(&buf, rec, index, usize::MAX)?;
    if !left_out.is_empty() {
        let key = offsets.whole_end(index.n_unique_in_tree());
        if !buf[rec..rec + key].starts_with(left_out) {
            return Err(DbErr::Corruption);
        }
        buf.drain(rec..rec + left_out.len());
        offsets.left_out = left_out.len();
    }
    Ok((buf, rec, offsets))
}

// ---------------------------------------------------------------------------
// Copying prefixes.

/// `rec_copy_prefix_to_dtuple`: a tuple of the first `n_fields` fields of
/// the record, typed with the index field types (`dict_index_copy_types`)
/// and with the record's info bits.
pub fn rec_copy_prefix_to_dtuple(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n_fields: usize,
) -> Result<DTuple, DbErr> {
    let mut tuple = DTuple::new(n_fields);
    rec_copy_prefix_into(b, rec, index, &mut tuple)?;
    Ok(tuple)
}

/// The same for as many fields as `tuple` has, in the memory of the values that
/// it had before. An error leaves `tuple` as it was.
pub(crate) fn rec_copy_prefix_into(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    tuple: &mut DTuple,
) -> Result<(), DbErr> {
    let n_fields = tuple.fields.len();
    let offsets = rec_get_offsets(b, rec, index, n_fields)?;
    if offsets.n_fields() < n_fields {
        return Err(DbErr::Corruption);
    }
    tuple.info_bits = rec_get_info_bits(b, rec, index.comp) as usize;
    (tuple.n_fields, tuple.n_fields_cmp) = (n_fields, n_fields);
    // dict_index_copy_types: a universal index (the insert buffer tree)
    // has every field typed DATA_BINARY (dtuple_set_types_binary).
    let universal = index.type_ & crate::rem::rem0types::DICT_UNIVERSAL != 0;
    for i in 0..n_fields {
        let f = &mut tuple.fields[i];
        f.ext = false;
        if universal {
            f.dtype = crate::data::data0types::DType {
                m_type: crate::data::data0types::DATA_BINARY as u16,
                len: 0,
                pr_type: 0,
                mb_min_len: 0,
                mb_max_len: 0,
            };
        } else if let Some(fd) = index.fields.get(i) {
            f.dtype = fd.dtype();
        }
        match rec_get_nth_field(b, rec, &offsets, i) {
            Some(data) => {
                f.data.clear();
                f.data.extend_from_slice(data);
                f.len = data.len();
            }
            None => {
                f.data.clear();
                f.len = UNIV_SQL_NULL;
            }
        }
    }
    Ok(())
}

/// `rec_copy_prefix_to_buf`: copies the header and the first `n_fields`
/// fields of a user record (or node pointer, without the child page
/// number) to a new buffer. Returns `(bytes, origin)`; for REDUNDANT
/// records the copy's field count is set to `n_fields`.
pub fn rec_copy_prefix_to_buf(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n_fields: usize,
) -> Result<(Vec<u8>, usize), DbErr> {
    if !index.comp {
        let offsets = rec_get_offsets(b, rec, index, usize::MAX)?;
        if n_fields == 0 || n_fields > offsets.n_fields() {
            return Err(DbErr::Corruption);
        }
        let area_start = if rec_get_1byte_offs_flag(b, rec) {
            REC_N_OLD_EXTRA_BYTES + n_fields
        } else {
            REC_N_OLD_EXTRA_BYTES + 2 * n_fields
        };
        let area_end =
            offsets.nth(n_fields - 1).0 + offsets.nth_size(n_fields - 1);
        let mut buf = b
            .get(rec - area_start..rec + area_end)
            .ok_or(DbErr::Corruption)?
            .to_vec();
        rec_set_n_fields_old(&mut buf, area_start, n_fields);
        return Ok((buf, area_start));
    }
    match rec_get_status(b, rec) {
        REC_STATUS_ORDINARY => {
            if n_fields > index.n_fields() {
                return Err(DbErr::Corruption);
            }
        }
        REC_STATUS_NODE_PTR => {
            if n_fields > index.n_unique_in_tree() {
                return Err(DbErr::Corruption);
            }
        }
        _ => return Err(DbErr::Corruption),
    }
    let mut nulls = rec as isize - (REC_N_NEW_EXTRA_BYTES as isize + 1);
    let mut lens = nulls - index.n_nullable.div_ceil(8) as isize;
    let mut prefix_len = 0usize;
    let mut null_mask: u32 = 1;
    for i in 0..n_fields {
        let field = &index.fields[i];
        if field.nullable() {
            if null_mask & 0xFF == 0 {
                nulls -= 1;
                null_mask = 1;
            }
            let is_null = byte_at(b, nulls)? as u32 & null_mask != 0;
            null_mask <<= 1;
            if is_null {
                continue;
            }
        }
        if field.fixed_len != 0 {
            prefix_len += field.fixed_len as usize;
        } else {
            let mut len = byte_at(b, lens)? as usize;
            lens -= 1;
            if field.is_big() && len & 0x80 != 0 {
                len = ((len & 0x3F) << 8) | byte_at(b, lens)? as usize;
                lens -= 1;
            }
            prefix_len += len;
        }
    }
    let header = (rec as isize - (lens + 1)) as usize;
    let start = (lens + 1) as usize;
    let buf =
        b.get(start..rec + prefix_len).ok_or(DbErr::Corruption)?.to_vec();
    Ok((buf, header))
}

// ---------------------------------------------------------------------------
// In-place updates.

/// `rec_set_nth_field`: overwrites field `n` with `data` of the same
/// stored length (`None` = SQL NULL, only for REDUNDANT records, where
/// the space is kept and zero-filled).
pub fn rec_set_nth_field(
    b: &mut [u8],
    rec: usize,
    offsets: &RecOffsets,
    n: usize,
    data: Option<&[u8]>,
) -> Result<(), DbErr> {
    let (start, len) = offsets.nth_on_page(n)?;
    match data {
        None => {
            if len.is_some() {
                if offsets.comp() {
                    return Err(DbErr::Corruption);
                }
                let size = offsets.nth_size(n);
                b[rec + start..rec + start + size].fill(0);
                rec_set_nth_field_null_bit_old(b, rec, n, true);
            }
        }
        Some(d) => {
            if len.is_none() {
                if offsets.comp() {
                    return Err(DbErr::Corruption);
                }
                rec_set_nth_field_null_bit_old(b, rec, n, false);
            }
            if d.len() != offsets.nth_size(n) {
                return Err(DbErr::Corruption);
            }
            b[rec + start..rec + start + d.len()].copy_from_slice(d);
        }
    }
    Ok(())
}

/// `rec_set_nth_field_null_bit` (REDUNDANT).
fn rec_set_nth_field_null_bit_old(
    b: &mut [u8],
    rec: usize,
    n: usize,
    on: bool,
) {
    if rec_get_1byte_offs_flag(b, rec) {
        let p = rec - (REC_N_OLD_EXTRA_BYTES + n + 1);
        if on {
            b[p] |= REC_1BYTE_SQL_NULL_MASK as u8;
        } else {
            b[p] &= !(REC_1BYTE_SQL_NULL_MASK as u8);
        }
    } else {
        let p = rec - (REC_N_OLD_EXTRA_BYTES + 2 * n + 2);
        if on {
            b[p] |= (REC_2BYTE_SQL_NULL_MASK >> 8) as u8;
        } else {
            b[p] &= !((REC_2BYTE_SQL_NULL_MASK >> 8) as u8);
        }
    }
}

/// Sets or clears the "stored externally" flag of field `n` in the
/// record header (`rec_set_nth_field_extern_bit` of the InnoDB plugin;
/// 1.0.6 does this inside `btr_cur_mark_extern_inherited_fields` and
/// `rec_offs_make_nth_extern`). REDUNDANT records need 2-byte offsets.
pub fn rec_set_nth_field_extern_bit(
    b: &mut [u8],
    rec: usize,
    index: &IndexDef,
    offsets: &mut RecOffsets,
    n: usize,
) -> Result<(), DbErr> {
    if !offsets.comp() {
        if rec_get_1byte_offs_flag(b, rec) {
            return Err(DbErr::Corruption);
        }
        let p = rec - (REC_N_OLD_EXTRA_BYTES + 2 * n + 2);
        b[p] |= (REC_2BYTE_EXTERN_MASK >> 8) as u8;
        offsets.make_nth_extern(n);
        return Ok(());
    }
    // COMPACT: find the length bytes of field n.
    let mut nulls = rec as isize - (REC_N_NEW_EXTRA_BYTES as isize + 1);
    let mut lens = nulls - index.n_nullable.div_ceil(8) as isize;
    let mut null_mask: u32 = 1;
    for i in 0..=n {
        let field = &index.fields[i];
        if field.nullable() {
            if null_mask & 0xFF == 0 {
                nulls -= 1;
                null_mask = 1;
            }
            let is_null = byte_at(b, nulls)? as u32 & null_mask != 0;
            null_mask <<= 1;
            if is_null {
                if i == n {
                    return Err(DbErr::Corruption);
                }
                continue;
            }
        }
        if field.fixed_len != 0 {
            if i == n {
                return Err(DbErr::Corruption);
            }
            continue;
        }
        let len = byte_at(b, lens)?;
        if field.is_big() && len & 0x80 != 0 {
            if i == n {
                b[lens as usize] |= 0x40;
                offsets.make_nth_extern(n);
                return Ok(());
            }
            lens -= 2;
        } else {
            if i == n {
                // A 1-byte length cannot carry the flag.
                return Err(DbErr::Corruption);
            }
            lens -= 1;
        }
    }
    Err(DbErr::Corruption)
}

// ---------------------------------------------------------------------------
// Validation and printing.

/// `rec_validate`: the field lengths are sane and add up.
pub fn rec_validate(b: &[u8], rec: usize, offsets: &RecOffsets) -> bool {
    let n = offsets.n_fields();
    if n == 0 || n > REC_MAX_N_FIELDS {
        return false;
    }
    if !offsets.comp() {
        let stored = rec_get_n_fields_old(b, rec);
        if stored == 0 || stored > REC_MAX_N_FIELDS || n > stored {
            return false;
        }
    }
    let mut len_sum = 0;
    for i in 0..n {
        let size = offsets.nth_size(i);
        if size >= UNIV_PAGE_SIZE {
            return false;
        }
        len_sum += size;
    }
    len_sum == offsets.data_size() + offsets.left_out()
        && rec + offsets.data_size() <= b.len()
        && rec >= offsets.extra_size()
}

/// `rec_print`: a human-readable dump of the record.
pub fn rec_print(b: &[u8], rec: usize, offsets: &RecOffsets) -> String {
    let mut s = String::new();
    let comp = offsets.comp();
    let _ = write!(
        s,
        "PHYSICAL RECORD: n_fields {}; {}; info bits {}",
        offsets.n_fields(),
        if comp { "compact format" } else { "redundant format" },
        rec_get_info_bits(b, rec, comp)
    );
    for i in 0..offsets.n_fields() {
        let _ = write!(s, " {i}:");
        match rec_get_nth_field(b, rec, offsets, i) {
            None => s.push_str(" SQL NULL;"),
            Some(d) => {
                s.push_str(" len ");
                let _ = write!(s, "{}; hex ", d.len());
                for byte in d.iter().take(30) {
                    let _ = write!(s, "{byte:02x}");
                }
                if offsets.nth_extern(i) {
                    s.push_str(" (external)");
                }
                s.push(';');
            }
        }
    }
    s
}
