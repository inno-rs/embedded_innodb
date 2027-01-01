//! Undo log records (`trx/trx0rec.c`, `include/trx0rec.h`) and roll
//! pointers (`include/trx0undo.ic`), byte-compatible with Embedded InnoDB
//! 1.0.6 (ON_DISK.md section 8).
//!
//! # Record layout
//!
//! An undo record occupies `[start, end)` of an undo page:
//!
//! ```text
//! u16 next            absolute offset of the following record (= end)
//! u8  type_cmpl       type | cmpl_info * 16 [| 128 TRX_UNDO_UPD_EXTERN]
//! much_compressed(undo_no)
//! much_compressed(table_id)
//! [update types:] u8 info_bits, dulint_compressed(trx_id),
//!                 dulint_compressed(roll_ptr)
//! n_unique x (compressed(len), bytes)          the row reference
//! [UPD_EXIST/UPD_DEL:] compressed(n), n x (compressed(pos), column)
//! [DEL_MARK, or cmpl_info without UPD_NODE_NO_ORD_CHANGE:]
//!      u16 total_len, then (compressed(pos), column) per ordering column
//! u16 start           absolute offset of this record
//! ```
//!
//! After the record is written, `TRX_UNDO_PAGE_FREE` is set to `end`.
//!
//! # Interface for the row layer
//!
//! The writers take the clustered index record as plain field slices
//! ([`UndoField`]) instead of `rec_t` + offsets, so the encoding is
//! independent of the record and dictionary types: the row layer builds a
//! [`ModifyRec`] from the clustered record it is about to modify. The
//! space checks mirror the reference's `trx_undo_left` tests. Because a record
//! is built on an empty page, it may go on a page that 1.0.6 finds too full for
//! it.
//!
//! The writers build the record on an empty page in memory ([`NewUndoRec`]),
//! because a step has to know its size before the first change.
//! [`trx_undo_add_rec`](crate::trx::trx0undo::trx_undo_add_rec) copies it to
//! its place and logs that as 1.0.6 does: `MLOG_UNDO_INSERT` with the bytes
//! `[start + 2, end - 2)` ([`trx_undo_parse_add_undo_rec`] applies it), or
//! `MLOG_UNDO_ERASE_END` when the record did not fit.

use std::cell::RefCell;

use crate::{
    fil::fil0types::FIL_PAGE_DATA_END,
    innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE},
    mach::mach0data::{
        mach_dulint_get_compressed_size, mach_dulint_get_much_compressed_size,
        mach_dulint_parse_compressed, mach_dulint_parse_much_compressed,
        mach_dulint_write_compressed, mach_dulint_write_much_compressed,
        mach_get_compressed_size, mach_parse_compressed,
        mach_write_compressed,
    },
    page::page0types::{PageWrite, Unlogged, be, set},
    trx::trx0undo::{
        TRX_UNDO_INSERT, TRX_UNDO_PAGE_HDR, TRX_UNDO_PAGE_HDR_SIZE,
        TRX_UNDO_UPDATE, TrxUndoType, UndoFrame,
    },
};

/// Undo record type: insert of a clustered index record.
pub const TRX_UNDO_INSERT_REC: u8 = 11;
/// Undo record type: update of a non-delete-marked record.
pub const TRX_UNDO_UPD_EXIST_REC: u8 = 12;
/// Undo record type: update of a delete-marked record to a
/// non-delete-marked one.
pub const TRX_UNDO_UPD_DEL_REC: u8 = 13;
/// Undo record type: delete marking of a record; fields do not change.
pub const TRX_UNDO_DEL_MARK_REC: u8 = 14;
/// `cmpl_info` is stored multiplied by this in the type byte.
pub const TRX_UNDO_CMPL_INFO_MULT: u8 = 16;
/// Flag in the type byte: an externally stored field was updated.
pub const TRX_UNDO_UPD_EXTERN: u8 = 128;

/// `trx_undo_report_row_operation` operation: insert.
pub const TRX_UNDO_INSERT_OP: usize = 1;
/// `trx_undo_report_row_operation` operation: update or delete mark.
pub const TRX_UNDO_MODIFY_OP: usize = 2;

/// `UPD_NODE_NO_ORD_CHANGE`: no ordering field of any index changes.
pub const UPD_NODE_NO_ORD_CHANGE: u8 = 1;
/// `UPD_NODE_NO_SIZE_CHANGE`: no field changes size.
pub const UPD_NODE_NO_SIZE_CHANGE: u8 = 2;

/// `UNIV_SQL_NULL` as stored in undo records (32 bits).
pub const UNDO_SQL_NULL: u32 = 0xFFFF_FFFF;
/// `UNIV_EXTERN_STORAGE_FIELD = UNIV_SQL_NULL - UNIV_PAGE_SIZE`: lengths at
/// or above it mark an externally stored column.
pub const UNIV_EXTERN_STORAGE_FIELD: u32 =
    UNDO_SQL_NULL - UNIV_PAGE_SIZE as u32;
/// `REC_MAX_INDEX_COL_LEN`: the longest column prefix in an index.
pub const REC_MAX_INDEX_COL_LEN: usize = 768;
/// `BTR_EXTERN_FIELD_REF_SIZE`: size of the external field reference.
pub const BTR_EXTERN_FIELD_REF_SIZE: usize = 20;

/// `REC_INFO_DELETED_FLAG` in the info bits.
pub const REC_INFO_DELETED_FLAG: u8 = 0x20;

/// `DATA_ROLL_PTR_LEN`.
pub const DATA_ROLL_PTR_LEN: usize = 7;
/// `DATA_TRX_ID_LEN`.
pub const DATA_TRX_ID_LEN: usize = 6;

// ---------------------------------------------------------------------------
// Roll pointers.

/// A decoded roll pointer (`trx_undo_build_roll_ptr` /
/// `trx_undo_decode_roll_ptr`). On disk it is 7 bytes:
/// `is_insert << 7 | rseg_id`, the page number (4 bytes BE) and the offset
/// (2 bytes BE).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RollPtr {
    /// The record is in an insert undo log.
    pub is_insert: bool,
    /// Rollback segment id (`< 128`).
    pub rseg_id: u8,
    /// Undo page number.
    pub page_no: u32,
    /// Byte offset of the undo record on the page.
    pub offset: u16,
}

impl RollPtr {
    /// `trx_undo_build_roll_ptr`.
    pub fn new(
        is_insert: bool,
        rseg_id: u8,
        page_no: u32,
        offset: u16,
    ) -> Self {
        debug_assert!(rseg_id < 128);
        RollPtr { is_insert, rseg_id, page_no, offset }
    }

    /// The 56-bit value as a dulint `{high, low}` packed into a `u64`.
    pub fn to_u64(self) -> u64 {
        let high = (self.is_insert as u64) << 23
            | ((self.rseg_id as u64) & 0x7F) << 16
            | (self.page_no as u64) >> 16;
        let low = ((self.page_no as u64) & 0xFFFF) << 16 | self.offset as u64;
        high << 32 | low
    }

    /// `trx_undo_decode_roll_ptr`.
    pub fn from_u64(v: u64) -> Self {
        let high = (v >> 32) as u32;
        let low = v as u32;
        RollPtr {
            is_insert: high / (256 * 256 * 128) != 0,
            rseg_id: ((high / (256 * 256)) % 128) as u8,
            page_no: (high % (256 * 256)) * 256 * 256 + low / (256 * 256),
            offset: (low % (256 * 256)) as u16,
        }
    }

    /// `trx_undo_roll_ptr_is_insert` on a raw value.
    pub fn u64_is_insert(v: u64) -> bool {
        (v >> 32) as u32 / (256 * 256 * 128) != 0
    }

    /// `trx_write_roll_ptr` (`mach_write_to_7`).
    pub fn write(self, buf: &mut [u8]) {
        let v = self.to_u64();
        buf[..DATA_ROLL_PTR_LEN].copy_from_slice(&v.to_be_bytes()[1..]);
    }

    /// `trx_read_roll_ptr` (`mach_read_from_7`).
    pub fn read(buf: &[u8]) -> Self {
        let mut b = [0u8; 8];
        b[1..].copy_from_slice(&buf[..DATA_ROLL_PTR_LEN]);
        Self::from_u64(u64::from_be_bytes(b))
    }
}

// ---------------------------------------------------------------------------
// Writing.

/// One field of a clustered index record (or of an index entry), as the
/// undo writers and readers see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct UndoField<'a> {
    /// The bytes, or `None` for SQL NULL. For an externally stored column
    /// these are the locally stored bytes, ending in the 20-byte reference.
    pub data: Option<&'a [u8]>,
    /// The column is stored externally.
    pub ext: bool,
    /// Reader only: the original length of the locally stored part when
    /// the record holds a longer BLOB prefix (`orig_len` of
    /// `trx_undo_rec_get_col_val`), else 0.
    pub orig_len: u32,
}

impl<'a> UndoField<'a> {
    /// At least its bytes in an undo record, with its position and its length.
    pub(crate) fn max_undo_len(&self) -> usize {
        10 + self.data.map_or(0, <[u8]>::len)
    }

    /// A non-NULL, locally stored field.
    pub fn new(data: &'a [u8]) -> Self {
        UndoField { data: Some(data), ext: false, orig_len: 0 }
    }

    /// SQL NULL.
    pub fn null() -> Self {
        UndoField { data: None, ext: false, orig_len: 0 }
    }

    /// An externally stored field: `local` is the locally stored part
    /// including the 20-byte reference.
    pub fn ext(local: &'a [u8]) -> Self {
        UndoField { data: Some(local), ext: true, orig_len: 0 }
    }

    /// The length as `dfield_get_len` (`UNDO_SQL_NULL` for NULL).
    fn len(&self) -> u32 {
        self.data.map_or(UNDO_SQL_NULL, |d| d.len() as u32)
    }
}

/// Fetches the prefix of an externally stored column for the undo log
/// (`btr_copy_externally_stored_field_prefix` with
/// `REC_MAX_INDEX_COL_LEN`). Needed only when an ordering column is stored
/// externally.
pub trait ExtPrefix {
    /// The first `REC_MAX_INDEX_COL_LEN` bytes (or fewer, if the column is
    /// shorter) of the column whose locally stored part, ending with the
    /// 20-byte reference, is `local`. Must not be empty.
    fn prefix(&mut self, local: &[u8]) -> Result<Vec<u8>, DbErr>;
}

/// An [`ExtPrefix`] for tables without externally stored columns: any call
/// is an error.
pub struct NoExtern;

impl ExtPrefix for NoExtern {
    fn prefix(&mut self, _local: &[u8]) -> Result<Vec<u8>, DbErr> {
        Err(DbErr::Corruption)
    }
}

/// The clustered index record an update or delete mark is about to modify
/// (the inputs of `trx_undo_page_report_modify` that come from `rec`,
/// `offsets` and the dictionary).
#[derive(Clone, Debug)]
pub struct ModifyRec<'a> {
    /// All fields of the record in index order (`rec_get_nth_field`).
    pub fields: Vec<UndoField<'a>>,
    /// `dict_index_get_n_unique(index)`.
    pub n_unique: usize,
    /// `rec_get_info_bits(rec)`.
    pub info_bits: u8,
    /// `DB_TRX_ID` of the record.
    pub trx_id: u64,
    /// `DB_ROLL_PTR` of the record.
    pub roll_ptr: u64,
    /// Per index field: the column is an ordering column of some index
    /// (`dict_index_get_nth_col(index, pos)->ord_part`).
    pub ord_part: &'a [bool],
    /// The index positions of the table's ordering columns, in table
    /// column order (`dict_index_get_nth_col_pos(index, col_no)` for each
    /// column with `ord_part`).
    pub ord_fields: &'a [usize],
}

impl ModifyRec<'_> {
    /// At least the bytes that [`trx_undo_page_report_modify`] asks for, if no
    /// column is stored externally. `None` if a field doesn't exist.
    pub(crate) fn max_undo_len(&self, op: ModifyOp<'_>) -> Option<usize> {
        let len = |i: usize| self.fields.get(i).map(UndoField::max_undo_len);
        let updated = match op {
            ModifyOp::DelMark => &[],
            ModifyOp::Update(fields) => fields,
        };
        let mut n = 100;
        for i in 0..self.n_unique {
            n += len(i)?;
        }
        for &i in updated.iter().chain(self.ord_fields) {
            n += len(i)?;
        }
        Some(n)
    }

    /// `rec_get_deleted_flag`.
    pub fn is_deleted(&self) -> bool {
        self.info_bits & REC_INFO_DELETED_FLAG != 0
    }
}

/// What `trx_undo_page_report_modify` writes: a delete mark, or an update
/// of the given index field positions (`upd_get_nth_field(update,
/// i)->field_no`, in update vector order).
#[derive(Clone, Copy, Debug)]
pub enum ModifyOp<'a> {
    /// `update == NULL`: delete marking.
    DelMark,
    /// The positions of the updated fields.
    Update(&'a [usize]),
}

/// Result of a successful modify report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModifyReported {
    /// Offset of the new record on the page.
    pub offset: usize,
    /// The report set `trx->update_undo->del_marks` (delete mark, ordering
    /// field change, or an externally stored field was updated).
    pub del_marks: bool,
}

/// A write cursor on an undo page, with the reference's space checks.
struct Writer<'p> {
    page: &'p mut [u8],
    ptr: usize,
}

impl Writer<'_> {
    /// `trx_undo_left`: bytes left for extending the record, with a
    /// 10-byte safety margin.
    fn left(&self) -> usize {
        UNIV_PAGE_SIZE.saturating_sub(self.ptr + 10 + FIL_PAGE_DATA_END)
    }

    fn byte(&mut self, b: u8) {
        self.page[self.ptr] = b;
        self.ptr += 1;
    }

    fn compressed(&mut self, n: u32) {
        self.ptr += mach_write_compressed(&mut self.page[self.ptr..], n);
    }

    #[inline]
    fn much_compressed(&mut self, n: u64) {
        self.ptr +=
            mach_dulint_write_much_compressed(&mut self.page[self.ptr..], n);
    }

    fn dulint_compressed(&mut self, n: u64) {
        self.ptr +=
            mach_dulint_write_compressed(&mut self.page[self.ptr..], n);
    }

    fn bytes(&mut self, b: &[u8]) {
        self.page[self.ptr..self.ptr + b.len()].copy_from_slice(b);
        self.ptr += b.len();
    }

    fn u16_at(&mut self, off: usize, v: usize) {
        self.page[off..off + 2].copy_from_slice(&(v as u16).to_be_bytes());
    }

    /// Writes a column value: the length, then the bytes. Returns `false`
    /// if it does not fit. The length is already written for externally
    /// stored columns (`len_written`).
    fn col_data(&mut self, data: Option<&[u8]>) -> bool {
        if let Some(d) = data {
            if self.left() < d.len() {
                return false;
            }
            self.bytes(d);
        }
        true
    }
}

/// Reads `TRX_UNDO_PAGE_FREE`, checking the page size and the page type.
fn first_free(page: &[u8], undo_type: u16) -> Result<usize, DbErr> {
    if page.len() != UNIV_PAGE_SIZE {
        return Err(DbErr::Corruption);
    }
    let h = &UndoFrame::of(page).page;
    if h.undo_type.get() != undo_type {
        return Err(DbErr::Corruption);
    }
    let free = h.free.get() as usize;
    if free > UNIV_PAGE_SIZE - FIL_PAGE_DATA_END {
        return Err(DbErr::Corruption);
    }
    Ok(free)
}

/// `trx_undo_page_set_next_prev_and_add`: writes the trailing start
/// offset, the leading next offset and the new `TRX_UNDO_PAGE_FREE`.
/// Returns the start offset, or `None` if the 2 bytes do not fit.
fn set_next_prev_and_add(
    w: &mut Writer<'_>,
    first_free: usize,
) -> Option<usize> {
    if w.left() < 2 {
        return None;
    }
    let start = first_free;
    let ptr = w.ptr;
    w.u16_at(ptr, start);
    w.ptr += 2;
    let end = w.ptr;
    w.u16_at(start, end);
    set!(Unlogged(w.page), UndoFrame, page.free, end as u16);
    Some(start)
}

/// `trx_undo_page_report_insert`: writes the insert undo record of a
/// clustered index entry whose first `key.len()` (`n_unique`) fields are
/// `key`. Returns the offset of the record, or `None` if it does not fit
/// on the page (the page may then hold a partial record past
/// `TRX_UNDO_PAGE_FREE`, as in the reference).
pub fn trx_undo_page_report_insert(
    page: &mut [u8],
    undo_no: u64,
    table_id: u64,
    key: &[UndoField<'_>],
) -> Result<Option<usize>, DbErr> {
    let first_free = first_free(page, TRX_UNDO_INSERT)?;
    let mut w = Writer { page, ptr: first_free };
    if w.left() < 2 + 1 + 11 + 11 {
        return Ok(None);
    }
    w.ptr += 2;
    w.byte(TRX_UNDO_INSERT_REC);
    w.much_compressed(undo_no);
    w.much_compressed(table_id);
    for f in key {
        if w.left() < 5 {
            return Ok(None);
        }
        w.compressed(f.len());
        if !w.col_data(f.data) {
            return Ok(None);
        }
    }
    Ok(set_next_prev_and_add(&mut w, first_free))
}

/// `trx_undo_page_report_modify_ext`: writes the length of an externally
/// stored column; with `fetch`, a longer prefix is fetched and becomes the
/// stored data. Returns the bytes to store after the length.
fn report_modify_ext(
    w: &mut Writer<'_>,
    fetch: Option<&mut dyn ExtPrefix>,
    local: &[u8],
) -> Result<Vec<u8>, DbErr> {
    match fetch {
        Some(ext) => {
            w.compressed(UNIV_EXTERN_STORAGE_FIELD);
            w.compressed(local.len() as u32);
            let mut buf = ext.prefix(local)?;
            if buf.is_empty()
                || buf.len() > REC_MAX_INDEX_COL_LEN
                || local.len() < BTR_EXTERN_FIELD_REF_SIZE
            {
                return Err(DbErr::Corruption);
            }
            buf.extend_from_slice(
                &local[local.len() - BTR_EXTERN_FIELD_REF_SIZE..],
            );
            w.compressed(buf.len() as u32);
            Ok(buf)
        }
        None => {
            w.compressed(UNIV_EXTERN_STORAGE_FIELD + local.len() as u32);
            Ok(local.to_vec())
        }
    }
}

/// Writes the old value of field `pos` (an update vector field or an
/// ordering field). Returns `false` if it does not fit.
fn report_old_field(
    w: &mut Writer<'_>,
    f: &UndoField<'_>,
    want_prefix: bool,
    ext: &mut dyn ExtPrefix,
) -> Result<bool, DbErr> {
    if f.ext {
        let local = f.data.ok_or(DbErr::Corruption)?;
        let fetch: Option<&mut dyn ExtPrefix> =
            if want_prefix { Some(ext) } else { None };
        let data = report_modify_ext(w, fetch, local)?;
        Ok(w.col_data(Some(&data)))
    } else {
        w.compressed(f.len());
        Ok(w.col_data(f.data))
    }
}

/// `trx_undo_page_report_modify`: writes the update undo record of an
/// update or delete marking of the clustered index record `rec`, made by
/// transaction `trx_id` as its undo record number `undo_no`. Returns the
/// record offset, or `None` if it does not fit on the page.
#[allow(clippy::too_many_arguments)]
pub fn trx_undo_page_report_modify(
    page: &mut [u8],
    trx_id: u64,
    undo_no: u64,
    table_id: u64,
    rec: &ModifyRec<'_>,
    op: ModifyOp<'_>,
    cmpl_info: u8,
    ext: &mut dyn ExtPrefix,
) -> Result<Option<ModifyReported>, DbErr> {
    if rec.fields.len() != rec.ord_part.len()
        || rec.n_unique > rec.fields.len()
    {
        return Err(DbErr::Corruption);
    }
    let first_free = first_free(page, TRX_UNDO_UPDATE)?;
    let mut w = Writer { page, ptr: first_free };
    if w.left() < 50 {
        return Ok(None);
    }
    w.ptr += 2;

    let mut ignore_prefix = false;
    let mut type_cmpl = match op {
        ModifyOp::DelMark => TRX_UNDO_DEL_MARK_REC,
        ModifyOp::Update(_) if rec.is_deleted() => {
            // Updating a delete-marked record: the BLOB prefixes are only
            // needed if this transaction did the delete marking.
            ignore_prefix = true;
            TRX_UNDO_UPD_DEL_REC
        }
        ModifyOp::Update(_) => TRX_UNDO_UPD_EXIST_REC,
    };
    type_cmpl |= cmpl_info.wrapping_mul(TRX_UNDO_CMPL_INFO_MULT);
    let type_cmpl_pos = w.ptr;
    w.byte(type_cmpl);
    w.much_compressed(undo_no);
    w.much_compressed(table_id);
    w.byte(rec.info_bits);
    if ignore_prefix {
        ignore_prefix = rec.trx_id != trx_id;
    }
    w.dulint_compressed(rec.trx_id);
    w.dulint_compressed(rec.roll_ptr);

    for f in &rec.fields[..rec.n_unique] {
        if f.ext {
            // Ordering columns are never stored externally.
            return Err(DbErr::Corruption);
        }
        if w.left() < 5 {
            return Ok(None);
        }
        w.compressed(f.len());
        if !w.col_data(f.data) {
            return Ok(None);
        }
    }

    let mut del_marks = false;
    if let ModifyOp::Update(fields) = op {
        if w.left() < 5 {
            return Ok(None);
        }
        w.compressed(fields.len() as u32);
        for &pos in fields {
            let f = rec.fields.get(pos).ok_or(DbErr::Corruption)?;
            if w.left() < 5 {
                return Ok(None);
            }
            w.compressed(pos as u32);
            if w.left() < 15 {
                return Ok(None);
            }
            let want_prefix = rec.ord_part[pos]
                && !ignore_prefix
                && (f.len() as usize) < REC_MAX_INDEX_COL_LEN;
            if f.ext {
                // Purge must eventually free the old external field.
                del_marks = true;
                w.page[type_cmpl_pos] |= TRX_UNDO_UPD_EXTERN;
            }
            if !report_old_field(&mut w, f, want_prefix, ext)? {
                return Ok(None);
            }
        }
    }

    if matches!(op, ModifyOp::DelMark)
        || cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0
    {
        del_marks = true;
        if w.left() < 5 {
            return Ok(None);
        }
        let old_ptr = w.ptr;
        w.ptr += 2;
        for &pos in rec.ord_fields {
            let f = rec.fields.get(pos).ok_or(DbErr::Corruption)?;
            if w.left() < 5 + 15 {
                return Ok(None);
            }
            w.compressed(pos as u32);
            let want_prefix =
                (f.len() as usize) < REC_MAX_INDEX_COL_LEN && !ignore_prefix;
            if !report_old_field(&mut w, f, want_prefix, ext)? {
                return Ok(None);
            }
        }
        let len = w.ptr - old_ptr;
        w.u16_at(old_ptr, len);
    }

    Ok(set_next_prev_and_add(&mut w, first_free)
        .map(|offset| ModifyReported { offset, del_marks }))
}

/// An undo record that is built, but not written yet.
#[derive(Clone, Debug)]
pub(crate) struct NewUndoRec {
    pub(crate) undo_type: TrxUndoType,
    /// The record without its first and its last two bytes, which depend on its
    /// place on the page.
    pub(crate) body: Vec<u8>,
    /// See [`ModifyReported::del_marks`].
    pub(crate) del_marks: bool,
}

impl NewUndoRec {
    /// The record of an insert ([`trx_undo_page_report_insert`]).
    pub(crate) fn insert(
        undo_no: u64,
        table_id: u64,
        key: &[UndoField<'_>],
    ) -> Result<Self, DbErr> {
        Self::build(TrxUndoType::Insert, |page| {
            let r = trx_undo_page_report_insert(page, undo_no, table_id, key);
            Ok(r?.map(|offset| ModifyReported { offset, del_marks: false }))
        })
    }

    /// The record of an update or a delete mark
    /// ([`trx_undo_page_report_modify`]).
    pub(crate) fn modify(
        trx_id: u64,
        undo_no: u64,
        table_id: u64,
        rec: &ModifyRec<'_>,
        op: ModifyOp<'_>,
        cmpl_info: u8,
        ext: &mut dyn ExtPrefix,
    ) -> Result<Self, DbErr> {
        Self::build(TrxUndoType::Update, |page| {
            trx_undo_page_report_modify(
                page, trx_id, undo_no, table_id, rec, op, cmpl_info, ext,
            )
        })
    }

    /// Runs `write` on an empty undo page. If the record doesn't fit there, it
    /// is too big: 1.0.6 adds pages until the tablespace is full.
    fn build(
        undo_type: TrxUndoType,
        write: impl FnOnce(&mut [u8]) -> Result<Option<ModifyReported>, DbErr>,
    ) -> Result<Self, DbErr> {
        thread_local! {
            static PAGE: RefCell<Vec<u8>> =
                RefCell::new(vec![0; UNIV_PAGE_SIZE]);
        }
        PAGE.with_borrow_mut(|page| {
            let start = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE;
            let mut p = Unlogged(&mut page[..]);
            set!(p, UndoFrame, page.undo_type, undo_type.raw());
            set!(p, UndoFrame, page.free, start as u16);
            let r = write(page)?.ok_or(DbErr::TooBigRecord)?;
            let end = UndoFrame::of(page).page.free.get() as usize;
            if r.offset != start || end < start + 4 {
                return Err(DbErr::Corruption);
            }
            Ok(NewUndoRec {
                undo_type,
                body: page[start + 2..end - 2].to_vec(),
                del_marks: r.del_marks,
            })
        })
    }

    /// Whether it fits on an undo page that is free from offset `free`.
    pub(crate) fn fits(&self, free: usize) -> bool {
        undo_page_has_room(free, self.body.len() + 4)
    }
}

/// Whether `len` bytes fit on an undo page that is free from offset `free`, with
/// the margin of `trx_undo_left`.
pub(crate) fn undo_page_has_room(free: usize, len: usize) -> bool {
    free + len + 10 + FIL_PAGE_DATA_END <= UNIV_PAGE_SIZE
}

/// Adds the undo record with the bytes `body` ([`NewUndoRec::body`]) at the end
/// of the undo page `page`, and returns its offset. The caller has checked that
/// it fits.
pub(crate) fn trx_undo_page_add_rec(
    page: &mut [u8],
    body: &[u8],
) -> Result<usize, DbErr> {
    if page.len() != UNIV_PAGE_SIZE {
        return Err(DbErr::Corruption);
    }
    let first_free = UndoFrame::of(page).page.free.get() as usize;
    let end = first_free + 4 + body.len();
    if end > UNIV_PAGE_SIZE {
        return Err(DbErr::Corruption);
    }
    be::set_u16(page, first_free, end as u16)?;
    be::set_u16(page, end - 2, first_free as u16)?;
    set!(Unlogged(page), UndoFrame, page.free, end as u16);
    page[first_free + 2..end - 2].copy_from_slice(body);
    Ok(first_free)
}

/// `trx_undo_erase_page_end`: fills the page from `TRX_UNDO_PAGE_FREE` to
/// the trailer with `0xFF`, after a record did not fit (redo:
/// `MLOG_UNDO_ERASE_END`).
pub fn trx_undo_erase_page_end(page: &mut [u8]) -> Result<(), DbErr> {
    if page.len() != UNIV_PAGE_SIZE {
        return Err(DbErr::Corruption);
    }
    let free = UndoFrame::of(page).page.free.get() as usize;
    let end = UNIV_PAGE_SIZE - FIL_PAGE_DATA_END;
    if free > end {
        return Err(DbErr::Corruption);
    }
    page[free..end].fill(0xFF);
    Ok(())
}

/// `trx_undo_parse_add_undo_rec` with a page: applies the body of an
/// `MLOG_UNDO_INSERT` redo record (`u16 len` + `len` bytes) and returns the
/// number of bytes consumed, or `None` if `body` is truncated.
pub fn trx_undo_parse_add_undo_rec(
    body: &[u8],
    page: Option<&mut [u8]>,
) -> Result<Option<usize>, DbErr> {
    let Some(len) =
        body.get(..2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize)
    else {
        return Ok(None);
    };
    let Some(data) = body.get(2..2 + len) else { return Ok(None) };
    if let Some(page) = page {
        trx_undo_page_add_rec(page, data)?;
    }
    Ok(Some(2 + len))
}

// ---------------------------------------------------------------------------
// Reading.

/// The general parameters of an undo record (`trx_undo_rec_get_pars`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UndoRecPars {
    /// `TRX_UNDO_INSERT_REC`, ...
    pub rec_type: u8,
    /// Compiler info of an update record.
    pub cmpl_info: u8,
    /// `TRX_UNDO_UPD_EXTERN` was set.
    pub updated_extern: bool,
    /// The undo number.
    pub undo_no: u64,
    /// The table id.
    pub table_id: u64,
}

/// A bounds-checked read cursor on an undo record.
struct Reader<'a> {
    rec: &'a [u8],
    ptr: usize,
}

impl<'a> Reader<'a> {
    fn rest(&self) -> Result<&'a [u8], DbErr> {
        self.rec.get(self.ptr..).ok_or(DbErr::Corruption)
    }

    fn u8(&mut self) -> Result<u8, DbErr> {
        let b = *self.rest()?.first().ok_or(DbErr::Corruption)?;
        self.ptr += 1;
        Ok(b)
    }

    fn u16(&mut self) -> Result<u16, DbErr> {
        let v = be::u16_at(self.rec, self.ptr)?;
        self.ptr += 2;
        Ok(v)
    }

    fn compressed(&mut self) -> Result<u32, DbErr> {
        let (v, n) =
            mach_parse_compressed(self.rest()?).ok_or(DbErr::Corruption)?;
        // The reference advances by mach_get_compressed_size(v).
        debug_assert!(n == mach_get_compressed_size(v) || n == 5);
        self.ptr += mach_get_compressed_size(v);
        Ok(v)
    }

    fn much_compressed(&mut self) -> Result<u64, DbErr> {
        let (v, n) = mach_dulint_parse_much_compressed(self.rest()?)
            .ok_or(DbErr::Corruption)?;
        debug_assert_eq!(n, mach_dulint_get_much_compressed_size(v));
        self.ptr += n;
        Ok(v)
    }

    fn dulint_compressed(&mut self) -> Result<u64, DbErr> {
        let (v, _) = mach_dulint_parse_compressed(self.rest()?)
            .ok_or(DbErr::Corruption)?;
        self.ptr += mach_dulint_get_compressed_size(v);
        Ok(v)
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], DbErr> {
        let b = self.rest()?.get(..n).ok_or(DbErr::Corruption)?;
        self.ptr += n;
        Ok(b)
    }

    /// `trx_undo_rec_get_col_val`.
    fn col_val(&mut self) -> Result<UndoField<'a>, DbErr> {
        let len = self.compressed()?;
        if len == UNDO_SQL_NULL {
            return Ok(UndoField::null());
        }
        if len == UNIV_EXTERN_STORAGE_FIELD {
            let orig_len = self.compressed()?;
            let len = self.compressed()?;
            let data = self.bytes(len as usize)?;
            return Ok(UndoField { data: Some(data), ext: true, orig_len });
        }
        if len >= UNIV_EXTERN_STORAGE_FIELD {
            let data =
                self.bytes((len - UNIV_EXTERN_STORAGE_FIELD) as usize)?;
            return Ok(UndoField { data: Some(data), ext: true, orig_len: 0 });
        }
        let data = self.bytes(len as usize)?;
        Ok(UndoField::new(data))
    }

    fn pars(&mut self) -> Result<UndoRecPars, DbErr> {
        self.ptr = 2;
        let mut type_cmpl = self.u8()?;
        let updated_extern = type_cmpl & TRX_UNDO_UPD_EXTERN != 0;
        if updated_extern {
            type_cmpl -= TRX_UNDO_UPD_EXTERN;
        }
        let undo_no = self.much_compressed()?;
        let table_id = self.much_compressed()?;
        Ok(UndoRecPars {
            rec_type: type_cmpl & (TRX_UNDO_CMPL_INFO_MULT - 1),
            cmpl_info: type_cmpl / TRX_UNDO_CMPL_INFO_MULT,
            updated_extern,
            undo_no,
            table_id,
        })
    }
}

/// `trx_undo_rec_get_pars`: `rec` starts at the record (at its 2-byte next
/// pointer).
pub fn trx_undo_rec_get_pars(rec: &[u8]) -> Result<UndoRecPars, DbErr> {
    Reader { rec, ptr: 0 }.pars()
}

/// `trx_undo_rec_get_undo_no`.
pub fn trx_undo_rec_get_undo_no(rec: &[u8]) -> Result<u64, DbErr> {
    let mut r = Reader { rec, ptr: 3 };
    r.much_compressed()
}

/// A fully decoded undo record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoRec<'a> {
    /// The general parameters.
    pub pars: UndoRecPars,
    /// Update types: the info bits of the old version.
    pub info_bits: u8,
    /// Update types: `DB_TRX_ID` of the old version.
    pub trx_id: u64,
    /// Update types: `DB_ROLL_PTR` of the old version.
    pub roll_ptr: u64,
    /// The `n_unique` fields of the row reference.
    pub row_ref: Vec<UndoField<'a>>,
    /// `UPD_EXIST_REC`/`UPD_DEL_REC`: the old values of the updated
    /// fields, as `(index field position, value)`.
    pub update: Vec<(usize, UndoField<'a>)>,
    /// The old values of all ordering columns, as `(index field position,
    /// value)`, if the record has them (delete marks and updates that
    /// change an ordering field).
    pub ord_fields: Option<Vec<(usize, UndoField<'a>)>>,
    /// The offset in `rec` where the trailing 2-byte start pointer is.
    pub end: usize,
}

impl UndoRec<'_> {
    /// The record is of an update type (not an insert).
    pub fn is_update(&self) -> bool {
        self.pars.rec_type != TRX_UNDO_INSERT_REC
    }
}

/// Decodes a whole undo record. `rec` starts at the record; `n_unique` is
/// `dict_index_get_n_unique` of the clustered index. Covers
/// `trx_undo_rec_get_pars`, `trx_undo_update_rec_get_sys_cols`,
/// `trx_undo_rec_get_row_ref`, `trx_undo_update_rec_get_update` (the
/// stored fields; the trx id and roll ptr fields it adds are
/// [`UndoRec::trx_id`] and [`UndoRec::roll_ptr`]) and
/// `trx_undo_rec_get_partial_row`.
pub fn trx_undo_rec_parse(
    rec: &[u8],
    n_unique: usize,
) -> Result<UndoRec<'_>, DbErr> {
    let mut r = Reader { rec, ptr: 0 };
    let pars = r.pars()?;
    let (mut info_bits, mut trx_id, mut roll_ptr) = (0, 0, 0);
    match pars.rec_type {
        TRX_UNDO_INSERT_REC => {}
        TRX_UNDO_UPD_EXIST_REC
        | TRX_UNDO_UPD_DEL_REC
        | TRX_UNDO_DEL_MARK_REC => {
            info_bits = r.u8()?;
            trx_id = r.dulint_compressed()?;
            roll_ptr = r.dulint_compressed()?;
        }
        _ => return Err(DbErr::Corruption),
    }
    let mut row_ref = Vec::with_capacity(n_unique);
    for _ in 0..n_unique {
        row_ref.push(r.col_val()?);
    }
    let mut update = Vec::new();
    let mut ord_fields = None;
    if pars.rec_type != TRX_UNDO_INSERT_REC {
        if pars.rec_type != TRX_UNDO_DEL_MARK_REC {
            let n = r.compressed()?;
            for _ in 0..n {
                let pos = r.compressed()? as usize;
                update.push((pos, r.col_val()?));
            }
        }
        if pars.rec_type == TRX_UNDO_DEL_MARK_REC
            || pars.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0
        {
            let start = r.ptr;
            let end = start + r.u16()? as usize;
            let mut v = Vec::new();
            while r.ptr < end {
                let pos = r.compressed()? as usize;
                v.push((pos, r.col_val()?));
            }
            if r.ptr != end {
                return Err(DbErr::Corruption);
            }
            ord_fields = Some(v);
        }
    }
    Ok(UndoRec {
        pars,
        info_bits,
        trx_id,
        roll_ptr,
        row_ref,
        update,
        ord_fields,
        end: r.ptr,
    })
}
