use std::fmt;

use tracing::{debug, error};

use crate::{
    data::data0types::DTuple,
    dict::dict0types::Index,
    innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE, UNIV_SQL_NULL},
    rem::rem0types::REC_MAX_N_FIELDS,
    ut::ut0dbg::ut_ad,
    ut_panic,
};

/// Info bit denoting the predefined minimum record:
/// this bit is set if and only if the record
/// is the first user record on a non-leaf B-Tree page that is the leftmost page on its level.
pub const REC_INFO_MIN_REC_FLAG: usize = 0x10;

/** Number of extra bytes in a record in addition to the data and offsets. */
/** Record status values */
pub const REC_STATUS_ORDINARY: usize = 0;
/// Non-leaf record.
/// The first n fields are from record, and the last one is the pointer to child node page no.
pub const REC_STATUS_NODE_PTR: usize = 1;
pub const REC_STATUS_INFIMUM: usize = 2;
pub const REC_STATUS_SUPREMUM: usize = 3;

/// When the bit is set, the record has been marked as deleted.
pub const REC_INFO_DELETED_FLAG: usize = 0x20;

pub const REC_N_EXTRA_BYTES: usize = 6;

/// Maximum length of the data in the physical record if the offsets are in 1-byte format.
pub const REC_1BYTE_OFFS_LIMIT: usize = 0x7F;

/// The record header is 6 bytes long and contains the following fields:
///
/// 1. Next record pointer (2 bytes)
/// 2. Short flag (1 bit)
/// 3. Number of fields (7 bits)
/// 4. Heap number (5 bits)
/// 5. Number of records owned (4 bits)
/// 6. Info bits (4 bits)
///
/// Row Format: [... record header | data]
///
/// The layout of the record header is as follows:
/// ```text
/// ╔══════════════╦══════════════════════════════════════════════╗
/// ║ Byte Offset  ║ Bit Usage (within byte)                      ║
/// ╠══════════════╬══════════════════════════════════════════════╣
/// ║ -1           ║ [0..7] → Next record pointer (low byte)      ║
/// ║ -2           ║ [0..7] → Next record pointer (high byte)     ║
/// ║ -3           ║ [7]    → Short flag                          ║
/// ║              ║ [0..6] → Number of fields (bits 0–6)         ║
/// ║ -4           ║ [6..7] → Number of fields (bits 6–7)         ║
/// ║              ║ [0..5] → Heap number (bits 0–5)              ║
/// ║ -5           ║ [0..7] → Heap number (bits 5–12)             ║
/// ║ -6           ║ [4..7] → Number of records owned (n_owned)   ║
/// ║              ║ [0..3] → Info bits (e.g., delete mark, etc.) ║
/// ╚══════════════╩══════════════════════════════════════════════╝
/// ```
/// Read the table upwards.
///
/// [ info_bits (4) | n_owned (4) | heap_no (13) | n_fields (10) | short_flag (1) | next_rec_ptr (16) ]
pub const REC_NEXT: usize = 2;
pub const REC_NEXT_MASK: usize = 0xFFFF;
pub const REC_NEXT_SHIFT: usize = 0;

pub const REC_SHORT: usize = 3;
pub const REC_SHORT_MASK: usize = 0x1;
pub const REC_SHORT_SHIFT: usize = 0;

pub const REC_N_FIELDS: usize = 4;
pub const REC_N_FIELDS_MASK: usize = 0x7FE;
pub const REC_N_FIELDS_SHIFT: usize = 1;

pub const REC_N_OWNED: usize = 6;
pub const REC_N_OWNED_MASK: usize = 0xF;
pub const REC_N_OWNED_SHIFT: usize = 0;

pub const REC_HEAP_NO: usize = 5;
pub const REC_HEAP_NO_MASK: usize = 0xFFF8;
pub const REC_HEAP_NO_SHIFT: usize = 3;

pub const REC_INFO_BITS: usize = 6;
pub const REC_INFO_BITS_MASK: usize = 0xF0;
pub const REC_INFO_BITS_SHIFT: usize = 0;

/// The following masks are used to filter the SQL null bit from the one byte and two byte offsets.
pub const REC_1BYTE_SQL_NULL_MASK: usize = 0x80;
pub const REC_2BYTE_SQL_NULL_MASK: usize = 0x8000;

/// Bit to specify that the column is stored externally.
/// 1 byte format (aka REC_SHORT) does not support external fields.
/// We have to use 2 byte format if we want to store fields externally.
/// This is a flag bit in the 2-byte field end info (REC_2BYTE_EXTERN_MASK in
/// the original InnoDB); it must be tested with `& REC_OFFS_EXTERNAL != 0`.
pub const REC_OFFS_EXTERNAL: u16 = 0x4000;
pub const REC_OFFS_EXTERNAL_MASK: u16 = 0x3FFF;

/// Both flag bits that can be ORed into a 2-byte field end info.
const REC_2BYTE_FLAGS_MASK: usize =
    REC_2BYTE_SQL_NULL_MASK | REC_OFFS_EXTERNAL as usize;

/// Record data enum.
#[derive(Debug)]
pub enum RecordFieldData {
    Data(String),
    SqlNullData(),
}

impl RecordFieldData {
    /// Check if the data is SQL null.
    ///
    /// # Returns
    ///
    /// A bool specifying if the record field data is null or not.
    pub fn is_sql_null(&self) -> bool {
        match self {
            RecordFieldData::Data(_) => false,
            RecordFieldData::SqlNullData() => true,
        }
    }

    /// Get data from RecordData or panic if SQL null.
    ///
    /// # Returns
    ///
    /// String representation of the record data.
    /// Panic otherwise.
    pub fn data_or_panic(&self) -> String {
        match self {
            RecordFieldData::Data(d) => d.to_string(),
            RecordFieldData::SqlNullData() => {
                ut_panic!("field has data and is not null")
            }
        }
    }
}

/// A record with no backing page: its own buffer, sized for the record.
///
/// The origin leaves room for the 2-byte offset format (2 bytes per
/// field), because the format is only chosen when the tuple is converted.
pub struct OrphanRecord {
    data: Vec<u8>,
    origin: usize,
}

impl OrphanRecord {
    /// Creates an orphan record buffer for a record of `n_fields` fields.
    /// `data` must hold the header and the data; the record starts at
    /// `REC_N_EXTRA_BYTES + 2 * n_fields`.
    pub fn new(data: Vec<u8>, n_fields: usize) -> Self {
        let origin = REC_N_EXTRA_BYTES + 2 * n_fields;
        OrphanRecord { data, origin }
    }

    /// Builds an orphan record from `dtuple`.
    pub fn from_dtuple(
        index: &Index,
        dtuple: &DTuple,
        n_ext: usize,
    ) -> Result<Self, DbErr> {
        let n_fields = dtuple.dtuple_get_n_fields();
        let size = REC_N_EXTRA_BYTES
            + 2 * n_fields
            + dtuple.dtuple_get_data_size()
            + 1;
        let mut orphan = OrphanRecord::new(vec![0; size], n_fields);
        orphan
            .record_mut()?
            .rec_convert_dtuple_to_rec(index, dtuple, n_ext)?;
        Ok(orphan)
    }

    /// Byte offset of the record origin in the buffer.
    pub fn origin(&self) -> usize {
        self.origin
    }

    /// The validated record.
    pub fn record(&self) -> Result<Record<&[u8]>, DbErr> {
        Record::new_checked(&self.data[..], self.origin)
    }

    /// The record, positioned but not validated, for building it in place.
    pub fn record_mut(&mut self) -> Result<Record<&mut [u8]>, DbErr> {
        Record::at(&mut self.data[..], self.origin)
    }
}

/// A typed view of a REDUNDANT-format physical record.
///
/// `buf` holds the record (usually the whole page) and `origin` is the
/// offset of the record origin in it: the header and the field-end array
/// lie before `origin`, the data after it. Records are addressed by
/// `(buffer, origin)`, never by pointer.
///
/// [`Record::new_checked`] validates the header and the offsets, so every
/// read accessor of a validated record stays inside `buf`.
#[derive(Clone, Copy, Debug)]
pub struct Record<B> {
    buf: B,
    origin: usize,
}

impl<B: AsRef<[u8]>> PartialEq for Record<B> {
    /// Two records are equal when they are the same record of the same
    /// buffer.
    fn eq(&self, other: &Self) -> bool {
        self.origin == other.origin
            && std::ptr::eq(self.buf.as_ref(), other.buf.as_ref())
    }
}

impl<B: AsRef<[u8]>> fmt::Display for Record<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n_fields = self.rec_get_n_fields();
        let info_bits = self.rec_get_info_bits();
        let byte_format = if self.rec_get_1byte_offs_flag() { 1 } else { 2 };

        write!(
            f,
            "PHYSICAL RECORD: n_fields {}; {}-byte offsets; info bits {}; n owned {};",
            n_fields,
            byte_format,
            info_bits,
            self.rec_get_n_owned()
        )?;

        write!(f, " fields ")?;
        for n_field in 0..n_fields {
            write!(f, " {}: ", n_field)?;
            match self.rec_get_data(n_field) {
                None => write!(f, " <corrupt>")?,
                Some(RecordFieldData::Data(data)) => {
                    write!(f, " {}; len: {} ", data, data.len())?;
                }
                Some(RecordFieldData::SqlNullData()) => {
                    write!(f, " SQL NULL, len: {}", 5)?;
                }
            }
        }

        Ok(())
    }
}

impl<B: AsRef<[u8]>> Record<B> {
    /// Positions a record at `origin` without validating its contents.
    ///
    /// Only the origin is checked (room for the fixed header before it).
    /// Use it to build a record in place; read records through
    /// [`Record::new_checked`].
    pub(crate) fn at(buf: B, origin: usize) -> Result<Self, DbErr> {
        if origin < REC_N_EXTRA_BYTES || origin > buf.as_ref().len() {
            return Err(DbErr::Corruption);
        }
        Ok(Record { buf, origin })
    }

    /// Wraps the record at `origin` of `buf` after validating it.
    ///
    /// Checks that the header, the field-end array and the data all lie
    /// inside `buf`, that the field count is in range and that the field
    /// ends do not decrease. Fails with [`DbErr::Corruption`] otherwise.
    pub fn new_checked(buf: B, origin: usize) -> Result<Self, DbErr> {
        let rec = Self::at(buf, origin)?;
        rec.check()?;
        Ok(rec)
    }

    fn check(&self) -> Result<(), DbErr> {
        let n_fields = self.rec_get_n_fields();
        if n_fields == 0 || n_fields > REC_MAX_N_FIELDS {
            return Err(DbErr::Corruption);
        }
        let width = if self.rec_get_1byte_offs_flag() { 1 } else { 2 };
        if self.origin < REC_N_EXTRA_BYTES + n_fields * width {
            return Err(DbErr::Corruption);
        }
        let room = self.buf.as_ref().len() - self.origin;
        let mut prev = 0;
        for i in 0..n_fields {
            let end = self.field_end(i);
            if end < prev || end > room {
                return Err(DbErr::Corruption);
            }
            prev = end;
        }
        Ok(())
    }

    /// The record origin: its byte offset in the buffer.
    pub fn origin(&self) -> usize {
        self.origin
    }

    /// The underlying buffer.
    pub fn buf(&self) -> &[u8] {
        self.buf.as_ref()
    }

    /// Byte `n` before the origin.
    fn before(&self, n: usize) -> u8 {
        self.buf.as_ref()[self.origin - n]
    }

    /// Big-endian `u16` whose first byte is `n` bytes before the origin.
    fn before_u16(&self, n: usize) -> u16 {
        let b = self.buf.as_ref();
        u16::from_be_bytes([b[self.origin - n], b[self.origin - n + 1]])
    }

    /// The 2-byte field-end entry of field `field_no`.
    fn end_info_2(&self, field_no: usize) -> usize {
        let p = self.origin - (REC_N_EXTRA_BYTES + field_no * 2 + 2);
        let b = self.buf.as_ref();
        field_end_2_decode([b[p], b[p + 1]]) as usize
    }

    /// The end offset of field `field_no` (flags masked).
    fn field_end(&self, field_no: usize) -> usize {
        if self.rec_get_1byte_offs_flag() {
            self.rec_1_get_field_end_info(field_no) & !REC_1BYTE_SQL_NULL_MASK
        } else {
            self.rec_2_get_field_end_info(field_no) & !REC_2BYTE_FLAGS_MASK
        }
    }

    /// The offset of the next record in the page, or 0 if there is none.
    pub fn rec_get_next_offs(&self) -> usize {
        self.rec_get_bit_field_2(REC_NEXT, REC_NEXT_MASK, REC_NEXT_SHIFT)
    }

    /// The next record of the same buffer, or `None` at the end of the
    /// list. Fails if the next record does not validate.
    pub fn rec_get_next(&self) -> Result<Option<Record<B>>, DbErr>
    where
        B: Copy,
    {
        let offset = self.rec_get_next_offs();
        if offset == 0 {
            return Ok(None);
        }
        Record::new_checked(self.buf, offset).map(Some)
    }

    /// Copies the first `n_fields` fields (and their header) to a new
    /// buffer; returns the buffer and the origin of the copy in it. The
    /// copy's field count is set to `n_fields`.
    pub fn rec_copy_prefix_to_buf(
        &self,
        n_fields: usize,
    ) -> Result<(Vec<u8>, usize), DbErr> {
        if n_fields == 0 || n_fields > self.rec_get_n_fields() {
            return Err(DbErr::Corruption);
        }
        let area_start = if self.rec_get_1byte_offs_flag() {
            REC_N_EXTRA_BYTES + n_fields
        } else {
            REC_N_EXTRA_BYTES + 2 * n_fields
        };
        let area_end = self.rec_get_field_start_offs(n_fields);
        let src = &self.buf.as_ref()[self.origin - area_start..];
        // The kept field-end entries and the fixed header are contiguous
        // just before the origin.
        let mut buf = src[..area_start + area_end].to_vec();
        let mut rec = Record::at(&mut buf[..], area_start)?;
        rec.rec_set_n_fields(n_fields);
        Ok((buf, area_start))
    }

    fn rec_get_extra_size_at(&self) -> usize {
        let n = self.rec_get_n_fields();
        if self.rec_get_1byte_offs_flag() {
            REC_N_EXTRA_BYTES + n
        } else {
            REC_N_EXTRA_BYTES + 2 * n
        }
    }

    /// The bytes of the record: its header and field-end array, then the
    /// data.
    pub fn rec_bytes(&self) -> &[u8] {
        let extra = self.rec_get_extra_size_at();
        let data = self.rec_get_data_size();
        &self.buf.as_ref()[self.origin - extra..self.origin + data]
    }

    pub fn rec_get_n_fields(&self) -> usize {
        self.rec_get_bit_field_2(
            REC_N_FIELDS,
            REC_N_FIELDS_MASK,
            REC_N_FIELDS_SHIFT,
        )
    }

    pub fn rec_get_n_owned(&self) -> usize {
        self.rec_get_bit_field_1(
            REC_N_OWNED,
            REC_N_OWNED_MASK,
            REC_N_OWNED_SHIFT,
        )
    }

    pub fn rec_get_info_bits(&self) -> usize {
        self.rec_get_bit_field_1(
            REC_INFO_BITS,
            REC_INFO_BITS_MASK,
            REC_INFO_BITS_SHIFT,
        )
    }

    pub fn rec_get_heap_no(&self) -> usize {
        self.rec_get_bit_field_2(
            REC_HEAP_NO,
            REC_HEAP_NO_MASK,
            REC_HEAP_NO_SHIFT,
        )
    }

    /// The start offset of field `field_no`, relative to the origin.
    pub fn rec_get_field_start_offs(&self, field_no: usize) -> usize {
        if self.rec_get_1byte_offs_flag() {
            self.rec_1_get_field_start_offs(field_no)
        } else {
            self.rec_2_get_field_start_offs(field_no)
        }
    }

    pub fn rec_2_get_field_end_info(&self, field_no: usize) -> usize {
        self.end_info_2(field_no)
    }

    pub fn rec_1_get_prev_field_end_info(&self, field_no: usize) -> usize {
        self.before(REC_N_EXTRA_BYTES + field_no) as usize
    }

    pub fn rec_2_get_prev_field_end_info(&self, field_no: usize) -> usize {
        self.end_info_2(field_no - 1)
    }

    pub fn rec_1_get_field_start_offs(&self, field_no: usize) -> usize {
        if field_no == 0 {
            return 0;
        }
        self.rec_1_get_prev_field_end_info(field_no) & !REC_1BYTE_SQL_NULL_MASK
    }

    pub fn rec_2_get_field_start_offs(&self, field_no: usize) -> usize {
        if field_no == 0 {
            return 0;
        }
        self.rec_2_get_prev_field_end_info(field_no) & !REC_2BYTE_FLAGS_MASK
    }

    pub fn rec_1_get_field_end_info(&self, field_no: usize) -> usize {
        self.before(REC_N_EXTRA_BYTES + field_no + 1) as usize
    }

    /// The offset (from the origin) and length of field `n_field`; the
    /// length is `UNIV_SQL_NULL` for an SQL NULL.
    pub fn rec_get_nth_field_offs(&self, n_field: usize) -> (usize, usize) {
        let fields_count = self.rec_get_n_fields();
        if n_field >= fields_count {
            ut_panic!(
                "rec_get_nth_field_offs: n_field out of range. fields_count={}",
                fields_count
            );
        }

        if self.rec_get_1byte_offs_flag() {
            let offset = self.rec_1_get_field_start_offs(n_field);
            let next_offset = self.rec_1_get_field_end_info(n_field);
            if next_offset & REC_1BYTE_SQL_NULL_MASK != 0 {
                return (offset, UNIV_SQL_NULL);
            }
            return (offset, next_offset - offset);
        }

        let offset = self.rec_2_get_field_start_offs(n_field);
        let next_offset = self.rec_2_get_field_end_info(n_field);
        if next_offset & REC_2BYTE_SQL_NULL_MASK != 0 {
            return (offset, UNIV_SQL_NULL);
        }
        let next_offset = next_offset & !REC_2BYTE_FLAGS_MASK;
        (offset, next_offset - offset)
    }

    pub fn rec_get_nth_field(&self, n_field: usize) -> (usize, usize) {
        self.rec_get_nth_field_offs(n_field)
    }

    /// The bytes of field `n_field`, or `None` for an SQL NULL or an
    /// out-of-range field.
    pub fn rec_get_nth_field_bytes(&self, n_field: usize) -> Option<&[u8]> {
        if n_field >= self.rec_get_n_fields() {
            return None;
        }
        let (offset, length) = self.rec_get_nth_field_offs(n_field);
        if length == UNIV_SQL_NULL {
            return None;
        }
        let start = self.origin + offset;
        self.buf.as_ref().get(start..start + length)
    }

    pub fn rec_get_data_size(&self) -> usize {
        self.rec_get_field_start_offs(self.rec_get_n_fields())
    }

    /// Field `n_field` as text (lossy UTF-8), `SqlNullData` for an SQL
    /// NULL, or `None` if the field is out of range.
    pub fn rec_get_data(&self, n_field: usize) -> Option<RecordFieldData> {
        if n_field >= self.rec_get_n_fields() {
            return None;
        }
        let (offset, length) = self.rec_get_nth_field_offs(n_field);
        debug!(
            "rec_get_data: origin={} offset={}, length={}",
            self.origin, offset, length
        );

        if length == UNIV_SQL_NULL {
            return Some(RecordFieldData::SqlNullData());
        }

        let start = self.origin + offset;
        let bytes = self.buf.as_ref().get(start..start + length)?;
        Some(RecordFieldData::Data(
            String::from_utf8_lossy(bytes).into_owned(),
        ))
    }

    pub fn rec_get_extra_size(&self) -> usize {
        let data_size = self.rec_get_data_size();
        let n_fields = self.rec_get_n_fields();
        rec_get_converted_extra_size(data_size, n_fields, 0)
    }

    /// Total size of the record: header, field-end array and data.
    pub fn rec_offs_size(&self) -> usize {
        self.rec_get_extra_size_at() + self.rec_get_data_size()
    }

    pub fn rec_get_1byte_offs_flag(&self) -> bool {
        self.rec_get_bit_field_1(REC_SHORT, REC_SHORT_MASK, REC_SHORT_SHIFT)
            == 1
    }

    pub fn rec_nth_external(&self, n_field: usize) -> bool {
        ut_ad!(n_field < self.rec_get_n_fields());

        if self.rec_get_1byte_offs_flag() {
            false
        } else {
            self.rec_2_get_field_end_info(n_field) & REC_OFFS_EXTERNAL as usize
                != 0
        }
    }

    pub fn rec_copy_prefix_to_dtuple(
        &self,
        n_fields: usize,
        dtuple: &mut DTuple,
    ) {
        ut_ad!(self.rec_validate());
        dtuple.dtuple_set_info_bits(self.rec_get_info_bits());
        ut_ad!(dtuple.dtuple_type_checked());

        for field_index in 0..n_fields {
            let dfield = dtuple.dtuple_get_nth_field_mut(field_index);
            match self.rec_get_nth_field_bytes(field_index) {
                Some(d) => dfield.dfield_set_data(d.to_vec(), d.len()),
                None => dfield.dfield_set_null(),
            }
        }
    }

    pub fn rec_get_nth_field_size(&self, n: usize) -> usize {
        self.rec_get_nth_field_offs(n).1
    }

    pub fn rec_validate(&self) -> bool {
        let n_fields = self.rec_get_n_fields();
        if n_fields == 0 || n_fields >= REC_MAX_N_FIELDS {
            error!("record has {} fields", n_fields);
            return false;
        }

        let mut length_sum: usize = 0;
        for field_index in 0..n_fields {
            let size = self.rec_get_nth_field_size(field_index);
            if !(size < UNIV_PAGE_SIZE || size == UNIV_SQL_NULL) {
                error!("record field {} length {}", field_index, size);
                return false;
            }
            if size != UNIV_SQL_NULL {
                length_sum += size;
            }
        }

        if length_sum != self.rec_get_data_size() {
            error!(
                "record length should be {} but is {}",
                length_sum,
                self.rec_get_data_size()
            );
            return false;
        }

        true
    }

    /// Byte `offset` of field `n_field`.
    pub fn get_nth_field_byte_at_offset(
        &self,
        n_field: usize,
        offset: usize,
    ) -> u8 {
        ut_ad!(self.rec_get_n_fields() > n_field);
        let (field_offset, _size) = self.rec_get_nth_field_offs(n_field);
        self.buf.as_ref()[self.origin + field_offset + offset]
    }

    pub fn rec_get_bit_field_1(
        &self,
        offset: usize,
        mask: usize,
        shift: usize,
    ) -> usize {
        ut_ad!(offset <= REC_N_EXTRA_BYTES);
        ut_ad!((mask >> shift) << shift == mask);
        (self.before(offset) as usize & mask) >> shift
    }

    pub fn rec_get_bit_field_2(
        &self,
        offset: usize,
        mask: usize,
        shift: usize,
    ) -> usize {
        ut_ad!(offset <= REC_N_EXTRA_BYTES);
        ut_ad!((mask >> shift) << shift == mask);
        (self.before_u16(offset) as usize & mask) >> shift
    }

    pub fn rec_get_deleted_flag(&self) -> bool {
        self.rec_get_bit_field_1(
            REC_INFO_BITS,
            REC_INFO_DELETED_FLAG,
            REC_INFO_BITS_SHIFT,
        ) != 0
    }
}

/// Writers for record buffers that are not buffer pool pages: an
/// [`OrphanRecord`] and the prefix copies built here
/// (`rec_convert_dtuple_to_rec` into a private buffer). Records on a page
/// are written through `PageWrite` / `page_cur_insert_rec`, which log.
impl<B: AsRef<[u8]> + AsMut<[u8]>> Record<B> {
    fn before_mut(&mut self, n: usize) -> &mut u8 {
        let o = self.origin;
        &mut self.buf.as_mut()[o - n]
    }

    /// Builds the record from `dtuple` at the origin. Fails with
    /// `Corruption` if the record does not fit in the buffer.
    pub(crate) fn rec_convert_dtuple_to_rec(
        &mut self,
        _index: &Index,
        dtuple: &DTuple,
        n_ext: usize,
    ) -> Result<(), DbErr> {
        ut_ad!(dtuple.dtuple_validate());
        ut_ad!(dtuple.dtuple_type_checked());

        let n_fields = dtuple.dtuple_get_n_fields();
        let data_size = dtuple.dtuple_get_data_size();
        // Same rule as rec_get_converted_extra_size (rem0rec.c:962).
        let one_byte = n_ext == 0 && data_size <= REC_1BYTE_OFFS_LIMIT;
        let extra =
            REC_N_EXTRA_BYTES + n_fields * if one_byte { 1 } else { 2 };
        if n_fields == 0
            || n_fields > REC_MAX_N_FIELDS
            || self.origin < extra
            || self.origin + data_size > self.buf.as_ref().len()
        {
            return Err(DbErr::Corruption);
        }

        self.rec_set_n_fields(n_fields);
        // Old-style records keep no status bits: only the info bits are
        // stored (rem0rec.c:955).
        self.rec_set_info_bits(
            dtuple.dtuple_get_info_bits() & REC_INFO_BITS_MASK,
        );
        self.rec_set_1byte_offs_flag(one_byte);

        let origin = self.origin;
        let mut end_offset = 0;
        for i in 0..n_fields {
            let field = dtuple.dtuple_get_nth_field(i);
            let start = origin + end_offset;
            let ored_offset = if field.dfield_is_null() {
                let length = field.dfield_get_type().dtype_get_sql_null_size();
                let dst = self
                    .buf
                    .as_mut()
                    .get_mut(start..start + length)
                    .ok_or(DbErr::Corruption)?;
                dst.fill(0);
                end_offset += length;
                end_offset
                    | if one_byte {
                        REC_1BYTE_SQL_NULL_MASK
                    } else {
                        REC_2BYTE_SQL_NULL_MASK
                    }
            } else {
                let length = field.dfield_get_len();
                let src = field.dfield_get_data();
                let dst = self
                    .buf
                    .as_mut()
                    .get_mut(start..start + length)
                    .ok_or(DbErr::Corruption)?;
                dst.copy_from_slice(
                    src.get(..length).ok_or(DbErr::Corruption)?,
                );
                end_offset += length;
                if !one_byte && field.dfield_is_ext() {
                    end_offset | REC_OFFS_EXTERNAL as usize
                } else {
                    end_offset
                }
            };

            if one_byte {
                self.rec_1_set_field_end_info(i, ored_offset);
                ut_ad!(self.rec_1_get_field_end_info(i) == ored_offset)
            } else {
                self.rec_2_set_field_end_info(i, ored_offset);
                ut_ad!(self.rec_2_get_field_end_info(i) == ored_offset)
            }
        }

        Ok(())
    }

    pub(crate) fn rec_set_n_fields(&mut self, n_fields: usize) {
        self.rec_set_bit_field_2(
            n_fields,
            REC_N_FIELDS,
            REC_N_FIELDS_MASK,
            REC_N_FIELDS_SHIFT,
        );
    }

    pub(crate) fn rec_set_info_bits(&mut self, info_bits: usize) {
        self.rec_set_bit_field_1(
            info_bits,
            REC_INFO_BITS,
            REC_INFO_BITS_MASK,
            REC_INFO_BITS_SHIFT,
        )
    }

    pub(crate) fn rec_set_n_owned(&mut self, n_owned: usize) {
        self.rec_set_bit_field_1(
            n_owned,
            REC_N_OWNED,
            REC_N_OWNED_MASK,
            REC_N_OWNED_SHIFT,
        );
    }

    pub(crate) fn rec_set_heap_no(&mut self, heap_no: usize) {
        self.rec_set_bit_field_2(
            heap_no,
            REC_HEAP_NO,
            REC_HEAP_NO_MASK,
            REC_HEAP_NO_SHIFT,
        );
    }

    pub(crate) fn rec_set_next_offs(&mut self, next: usize) {
        ut_ad!(next < UNIV_PAGE_SIZE);
        self.rec_set_bit_field_2(
            next,
            REC_NEXT,
            REC_NEXT_MASK,
            REC_NEXT_SHIFT,
        );
    }

    pub(crate) fn rec_2_set_field_end_info(
        &mut self,
        field_no: usize,
        field_end: usize,
    ) {
        let p = self.origin - (REC_N_EXTRA_BYTES + field_no * 2 + 2);
        let bytes = field_end_2_encode(field_end as u16);
        self.buf.as_mut()[p..p + 2].copy_from_slice(&bytes);
    }

    pub(crate) fn rec_1_set_field_end_info(
        &mut self,
        field_no: usize,
        field_end: usize,
    ) {
        *self.before_mut(REC_N_EXTRA_BYTES + field_no + 1) = field_end as u8;
    }

    pub(crate) fn rec_set_1byte_offs_flag(&mut self, flag: bool) {
        self.rec_set_bit_field_1(
            usize::from(flag),
            REC_SHORT,
            REC_SHORT_MASK,
            REC_SHORT_SHIFT,
        );
    }

    pub(crate) fn rec_set_bit_field_1(
        &mut self,
        val: usize,
        offset: usize,
        mask: usize,
        shift: usize,
    ) {
        ut_ad!(offset <= REC_N_EXTRA_BYTES);
        ut_ad!((mask >> shift) << shift == mask);
        let b = self.before_mut(offset);
        *b = (*b & !(mask as u8)) | (val << shift) as u8;
    }

    pub(crate) fn rec_set_bit_field_2(
        &mut self,
        val: usize,
        offset: usize,
        mask: usize,
        shift: usize,
    ) {
        ut_ad!(offset <= REC_N_EXTRA_BYTES);
        ut_ad!((mask >> shift) << shift == mask);
        ut_ad!((val << shift) & mask == (val << shift));
        let old = self.before_u16(offset);
        let new = (old & !(mask as u16)) | (val << shift) as u16;
        let o = self.origin - offset;
        self.buf.as_mut()[o..o + 2].copy_from_slice(&new.to_be_bytes());
    }

    pub(crate) fn rec_set_deleted_flag(&mut self, deleted: bool) {
        let val = self.rec_get_info_bits();
        if deleted {
            self.rec_set_info_bits(val | REC_INFO_DELETED_FLAG);
        } else {
            self.rec_set_info_bits(val & !REC_INFO_DELETED_FLAG);
        }
    }

    /// Copies `src` (a record's [`Record::rec_bytes`], with `extra` header
    /// bytes) so that its origin lands at this record's origin.
    pub(crate) fn rec_copy_from(
        &mut self,
        src: &[u8],
        extra: usize,
    ) -> Result<(), DbErr> {
        let start = self.origin.checked_sub(extra).ok_or(DbErr::Corruption)?;
        let dst = self
            .buf
            .as_mut()
            .get_mut(start..start + src.len())
            .ok_or(DbErr::Corruption)?;
        dst.copy_from_slice(src);
        Ok(())
    }
}

/// Encodes a 2-byte field-end entry: big-endian, like every 1.0.6
/// multi-byte field (`rec_2_set_field_end_info` uses `mach_write_to_2`;
/// ON_DISK.md section 5).
fn field_end_2_encode(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}

/// Decodes a 2-byte field-end entry; see [`field_end_2_encode`].
fn field_end_2_decode(b: [u8; 2]) -> u16 {
    u16::from_be_bytes(b)
}

/// The header size (fixed header plus field-end array) a record of
/// `n_fields` fields and `data_size` bytes of data is written with.
pub fn rec_get_converted_extra_size(
    data_size: usize,
    n_fields: usize,
    n_ext: usize,
) -> usize {
    if n_ext == 0 && data_size <= REC_1BYTE_OFFS_LIMIT {
        return REC_N_EXTRA_BYTES + n_fields;
    }
    REC_N_EXTRA_BYTES + n_fields * 2
}
