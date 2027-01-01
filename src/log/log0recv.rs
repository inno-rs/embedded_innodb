//! Redo record model, encoder and parser.
//!
//! [`MlogRecord`] is a typed redo log record. [`MlogRecord::encode`] writes
//! the exact bytes 1.0.6 writes, and [`recv_parse_log_rec`] parses one
//! record the way `recv_parse_log_rec` + `recv_parse_or_apply_log_rec_body`
//! do (without a page, i.e. the scan pass of recovery). It is bounds-checked
//! throughout: truncated input is [`ParseError::Incomplete`] (the reference's
//! NULL return) and input the reference rejects or asserts on is
//! [`ParseError::Corrupt`] (`recv_sys->found_corrupt_log`, or a `ut_a`).
//!
//! The compressed-page types 48..=51 (`MLOG_ZIP_*`) are parsed like the
//! others; applying them needs the compressed page image
//! (`crate::page::page0zip::page_zip_apply_log_rec_body`).
//!
//! ref: log/log0recv.c `recv_parse_log_rec`,
//! `recv_parse_or_apply_log_rec_body`, `recv_parse_log_recs`; the
//! `*_parse_*` function of each record type cited below.

use crate::{
    innodb::innodb0types::{Lsn, PageId, UNIV_PAGE_SIZE},
    log::{
        log0apply::mlog_field_len,
        log0block::{
            log_block_checksum_is_ok_or_old_format,
            log_block_convert_lsn_to_no, log_block_get_data_len,
            log_block_get_hdr_no,
        },
        log0group::LogGroupGeometry,
        log0types::{
            LOG_BLOCK_DATA_SIZE, LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE,
            LOG_BLOCK_TRL_SIZE,
        },
    },
    mach::mach0data::{
        mach_dulint_parse_compressed, mach_parse_compressed,
        mach_push_compressed, mach_push_dulint_compressed, mach_read_from_2,
        mach_read_from_4, mach_write_compressed,
    },
    mtr::mtr0types::{MLOG_SINGLE_REC_FLAG, MlogType},
    page::page0page::{
        PAGE_LOW_UNKNOWN, PAGE_TRUNCATED, PAGE_UNFINISHED,
        high_key_size_is_possible, limit_sizes_are_possible,
    },
    rem::rem0types::IndexDef,
};

/// `UNIV_SQL_NULL` as stored in redo and undo records.
pub const UNIV_SQL_NULL_U32: u32 = 0xFFFF_FFFF;
/// `DATA_ROLL_PTR_LEN`.
pub const DATA_ROLL_PTR_LEN: usize = 7;
/// `DATA_TRX_ID_LEN`.
pub const DATA_TRX_ID_LEN: u16 = 6;

/// Why a record could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// The buffer ends inside the record: more log is needed.
    Incomplete,
    /// The record is corrupt (the reference sets `found_corrupt_log` or
    /// fails an assertion).
    Corrupt(&'static str),
    /// A valid record type this port does not parse (none at present).
    Unsupported(MlogType),
}

type PResult<T> = Result<T, ParseError>;

/// The field description that prefixes the body of compact-format records.
///
/// ref: mtr/mtr0log.c `mlog_open_and_write_index`, `mlog_parse_index`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDesc {
    /// `dict_index_get_n_unique_in_tree`.
    pub n_uniq: u16,
    /// One entry per field: bit 15 is NOT NULL; the rest is the fixed
    /// length, or 0 / 0x7FFF for variable-length fields.
    pub fields: Vec<u16>,
}

/// System column values logged with clustered-index changes.
///
/// ref: row/row0upd.c `row_upd_write_sys_vals_to_log`,
/// `row_upd_parse_sys_vals`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SysVals {
    /// Position of `DB_TRX_ID` in the record.
    pub pos: u32,
    /// `DB_ROLL_PTR`, 7 bytes as stored.
    pub roll_ptr: [u8; DATA_ROLL_PTR_LEN],
    /// `DB_TRX_ID`.
    pub trx_id: u64,
}

/// The optional part of an insert record, present when the inserted
/// record's header differs from the cursor record's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InsertInfo {
    /// Info and status bits of the new record.
    pub info_and_status_bits: u8,
    /// Extra size (offset of the origin) of the new record.
    pub origin_offset: u32,
    /// Bytes shared with the cursor record.
    pub mismatch_index: u32,
}

/// An inserted record.
///
/// ref: page/page0cur.c `page_cur_insert_rec_write_log`,
/// `page_cur_parse_insert_rec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertRec<D = Vec<u8>> {
    /// Page offset of the cursor record. `None` in the short form used
    /// inside `MLOG_LIST_END_COPY_CREATED`, where the cursor is the last
    /// record on the page.
    pub cursor_offset: Option<u16>,
    /// Present iff bit 0 of the encoded `end_seg_len` is set.
    pub info: Option<InsertInfo>,
    /// The end segment of the record that differs from the cursor record.
    pub data: D,
}

impl InsertRec<&[u8]> {
    /// With a copy of the data.
    pub fn to_owned(&self) -> InsertRec {
        InsertRec {
            cursor_offset: self.cursor_offset,
            info: self.info,
            data: self.data.to_vec(),
        }
    }
}

/// One field of an update vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdField {
    /// Field number in the index.
    pub field_no: u32,
    /// New value; `None` is SQL NULL.
    pub data: Option<Vec<u8>>,
}

/// An update vector.
///
/// ref: row/row0upd.c `row_upd_index_write_log`, `row_upd_index_parse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdVector {
    /// New info bits.
    pub info_bits: u8,
    /// Updated fields.
    pub fields: Vec<UpdField>,
}

/// The type-specific part of a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MlogBody {
    /// No body: `MULTI_REC_END`, `DUMMY_RECORD`, `PAGE_CREATE`,
    /// `COMP_PAGE_CREATE`, `PAGE_CREATE_PREFIX`, `UNDO_ERASE_END`,
    /// `UNDO_HDR_DISCARD`, `IBUF_BITMAP_INIT`, `INIT_FILE_PAGE`.
    Empty,
    /// `MLOG_1BYTE`, `MLOG_2BYTES`, `MLOG_4BYTES`: u16 offset, compressed
    /// value. ref: mtr/mtr0log.c `mlog_write_ulint`, `mlog_parse_nbytes`.
    NBytes { offset: u16, value: u32 },
    /// `MLOG_8BYTES`: u16 offset, dulint-compressed value.
    /// ref: mtr/mtr0log.c `mlog_write_dulint`.
    EightBytes { offset: u16, value: u64 },
    /// `MLOG_WRITE_STRING`: u16 offset, u16 length, bytes.
    /// ref: mtr/mtr0log.c `mlog_log_string`, `mlog_parse_string`.
    WriteString { offset: u16, data: Vec<u8> },
    /// `MLOG_(COMP_)REC_INSERT`.
    RecInsert { index: Option<IndexDesc>, rec: InsertRec },
    /// `MLOG_(COMP_)REC_CLUST_DELETE_MARK`: flags, value, sys values,
    /// record offset. ref: btr/btr0cur.c
    /// `btr_cur_del_mark_set_clust_rec_write_log`.
    ClustDeleteMark {
        index: Option<IndexDesc>,
        flags: u8,
        val: u8,
        sys: SysVals,
        offset: u16,
    },
    /// `MLOG_REC_SEC_DELETE_MARK` (and the obsolete
    /// `MLOG_COMP_REC_SEC_DELETE_MARK`): value, record offset.
    /// ref: btr/btr0cur.c `btr_cur_del_mark_set_sec_rec_write_log`.
    SecDeleteMark { index: Option<IndexDesc>, val: u8, offset: u16 },
    /// `MLOG_(COMP_)REC_UPDATE_IN_PLACE`.
    /// ref: btr/btr0cur.c `btr_cur_update_in_place_log`.
    UpdateInPlace {
        index: Option<IndexDesc>,
        flags: u8,
        sys: SysVals,
        offset: u16,
        update: UpdVector,
    },
    /// `MLOG_(COMP_)REC_DELETE`: record offset.
    /// ref: page/page0cur.c `page_cur_delete_rec_write_log`.
    RecDelete { index: Option<IndexDesc>, offset: u16 },
    /// `MLOG_(COMP_)LIST_{END,START}_DELETE`: record offset.
    /// ref: page/page0page.c `page_delete_rec_list_write_log`.
    ListDelete { index: Option<IndexDesc>, offset: u16 },
    /// `MLOG_(COMP_)LIST_END_COPY_CREATED`: u32 length, then short-form
    /// insert records. ref: page/page0cur.c
    /// `page_copy_rec_list_to_created_page_write_log`.
    ListEndCopyCreated { index: Option<IndexDesc>, recs: Vec<InsertRec> },
    /// `MLOG_(COMP_)PAGE_REORGANIZE`: only the index description.
    PageReorganize { index: Option<IndexDesc> },
    /// `MLOG_(COMP_)REC_MIN_MARK`: record offset.
    /// ref: btr/btr0btr.c `btr_set_min_rec_mark_log`.
    MinMark { offset: u16 },
    /// `MLOG_UNDO_INSERT`: u16 length, undo record bytes.
    /// ref: trx/trx0rec.c `trx_undof_page_add_undo_rec_log`.
    UndoInsert { data: Vec<u8> },
    /// `MLOG_UNDO_INIT`: compressed undo log type.
    /// ref: trx/trx0undo.c `trx_undo_page_init_log`.
    UndoInit { undo_type: u32 },
    /// `MLOG_UNDO_HDR_CREATE` / `MLOG_UNDO_HDR_REUSE`: dulint-compressed
    /// trx id. ref: trx/trx0undo.c `trx_undo_header_create_log`.
    UndoHdr { trx_id: u64 },
    /// `MLOG_FILE_CREATE` / `RENAME` / `DELETE` / `CREATE2`: (u32 flags for
    /// `CREATE2`), u16 length + NUL-terminated name, (rename: u16 length +
    /// new name). ref: fil/fil0fil.c `fil_op_write_log`.
    FileOp { flags: u32, name: Vec<u8>, new_name: Option<Vec<u8>> },
    /// `MLOG_ZIP_WRITE_NODE_PTR`: u16 page offset of the node pointer
    /// field, u16 offset of its copy on the compressed page, the 4 bytes.
    /// ref: page/page0zip.c `page_zip_write_node_ptr`,
    /// `page_zip_parse_write_node_ptr`.
    ZipWriteNodePtr { offset: u16, z_offset: u16, node_ptr: [u8; 4] },
    /// `MLOG_ZIP_WRITE_BLOB_PTR`: u16 page offset of the BLOB pointer,
    /// u16 offset on the compressed page, the 20 bytes.
    /// ref: page/page0zip.c `page_zip_write_blob_ptr`,
    /// `page_zip_parse_write_blob_ptr`.
    ZipWriteBlobPtr { offset: u16, z_offset: u16, blob_ptr: [u8; 20] },
    /// `MLOG_ZIP_WRITE_HEADER`: u8 offset in the page header, u8 length,
    /// the bytes. ref: page/page0zip.c `page_zip_write_header_log`,
    /// `page_zip_parse_write_header`.
    ZipWriteHeader { offset: u8, data: Vec<u8> },
    /// `MLOG_ZIP_PAGE_COMPRESS`: u16 length of `data`, u16 length of
    /// `trailer`, `FIL_PAGE_PREV`, `FIL_PAGE_NEXT`, the compressed page
    /// from `FIL_PAGE_TYPE` to the end of the modification log, and the
    /// uncompressed trailer. ref: page/page0zip.c
    /// `page_zip_compress_write_log`, `page_zip_parse_compress`.
    ZipPageCompress {
        prev: [u8; 4],
        next: [u8; 4],
        data: Vec<u8>,
        trailer: Vec<u8>,
    },
    /// `MLOG_PAGE_SET_HIGH_KEY`, not in 1.0.6: u8 flags, u16 size of the
    /// record header, u16 length, the header and the key. No bytes if the
    /// page has no high key.
    SetHighKey { flags: u8, header: u16, data: Vec<u8> },
    /// `MLOG_PAGE_SET_LIMITS`, not in 1.0.6: the index, u8 flags, u16 number
    /// of bytes left out of each record, u16 length of the high key, u16
    /// length of the rest of the low key, and the two.
    SetLimits {
        index: Option<IndexDesc>,
        flags: u8,
        n_left_out: u16,
        high: Vec<u8>,
        low: Vec<u8>,
    },
}

/// A redo log record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MlogRecord {
    /// Record type.
    pub ty: MlogType,
    /// `MLOG_SINGLE_REC_FLAG` was set in the type byte.
    pub single_rec: bool,
    /// Space id (0 for `MULTI_REC_END` and `DUMMY_RECORD`, which have no
    /// space and page). For file operations this is the tablespace id.
    pub space: u32,
    /// Page number (for file operations: the log flags, 0).
    pub page_no: u32,
    /// The body.
    pub body: MlogBody,
}

impl MlogRecord {
    /// A page record.
    pub fn new(
        ty: MlogType,
        space: u32,
        page_no: u32,
        body: MlogBody,
    ) -> Self {
        Self { ty, single_rec: false, space, page_no, body }
    }

    /// `MLOG_MULTI_REC_END`.
    pub fn multi_rec_end() -> Self {
        Self::new(MlogType::MLogMultiRecEnd, 0, 0, MlogBody::Empty)
    }

    /// Append the record's bytes to `out`.
    ///
    /// # Panics
    ///
    /// If the body does not fit the type (a programming error).
    pub fn encode(&self, out: &mut Vec<u8>) {
        use MlogType::*;
        let flag = if self.single_rec { MLOG_SINGLE_REC_FLAG } else { 0 };
        if matches!(self.ty, MLogMultiRecEnd | MLogDummyRecord) {
            out.push(self.ty as u8 | flag);
            assert!(!self.single_rec, "1-byte records carry no flag");
            assert_eq!(self.body, MlogBody::Empty);
            return;
        }
        push_initial(out, self.ty as u8 | flag, self.space, self.page_no);
        let comp = self.ty.is_compact();
        match &self.body {
            MlogBody::Empty => assert!(matches!(
                self.ty,
                MLogPageCreate
                    | MLogCompPageCreate
                    | MLogPageCreatePrefix
                    | MLogPageCreateTruncated
                    | MLogUndoEraseEnd
                    | MLogUndoHdrDiscard
                    | MLogIbufBitmapInit
                    | MLogInitFilePage
            )),
            MlogBody::NBytes { offset, value } => {
                assert!(matches!(
                    self.ty,
                    MLog1Byte | MLog2Bytes | MLog4Bytes
                ));
                push_u16(out, *offset);
                mach_push_compressed(out, *value);
            }
            MlogBody::EightBytes { offset, value } => {
                assert_eq!(self.ty, MLog8Bytes);
                push_u16(out, *offset);
                mach_push_dulint_compressed(out, *value);
            }
            MlogBody::WriteString { offset, data } => {
                assert_eq!(self.ty, MLogWriteString);
                push_u16(out, *offset);
                push_u16(out, data.len() as u16);
                out.extend_from_slice(data);
            }
            MlogBody::RecInsert { index, rec } => {
                assert!(matches!(self.ty, MLogRecInsert | MLogCompRecInsert));
                encode_index(out, comp, index);
                encode_insert(out, rec);
            }
            MlogBody::ClustDeleteMark { index, flags, val, sys, offset } => {
                assert!(matches!(
                    self.ty,
                    MLogRecClustDeleteMark | MLogCompRecClustDeleteMark
                ));
                encode_index(out, comp, index);
                out.push(*flags);
                out.push(*val);
                encode_sys_vals(out, sys);
                push_u16(out, *offset);
            }
            MlogBody::SecDeleteMark { index, val, offset } => {
                assert!(matches!(
                    self.ty,
                    MLogRecSecDeleteMark | MLogCompRecSecDeleteMark
                ));
                encode_index(out, comp, index);
                out.push(*val);
                push_u16(out, *offset);
            }
            MlogBody::UpdateInPlace { index, flags, sys, offset, update } => {
                assert!(matches!(
                    self.ty,
                    MLogRecUpdateInPlace | MLogCompRecUpdateInPlace
                ));
                encode_index(out, comp, index);
                out.push(*flags);
                encode_sys_vals(out, sys);
                push_u16(out, *offset);
                out.push(update.info_bits);
                mach_push_compressed(out, update.fields.len() as u32);
                for f in &update.fields {
                    mach_push_compressed(out, f.field_no);
                    match &f.data {
                        Some(d) => {
                            mach_push_compressed(out, d.len() as u32);
                            out.extend_from_slice(d);
                        }
                        None => mach_push_compressed(out, UNIV_SQL_NULL_U32),
                    }
                }
            }
            MlogBody::RecDelete { index, offset } => {
                assert!(matches!(self.ty, MLogRecDelete | MLogCompRecDelete));
                encode_index(out, comp, index);
                push_u16(out, *offset);
            }
            MlogBody::ListDelete { index, offset } => {
                assert!(matches!(
                    self.ty,
                    MLogListEndDelete
                        | MLogListStartDelete
                        | MLogCompListEndDelete
                        | MLogCompListStartDelete
                ));
                encode_index(out, comp, index);
                push_u16(out, *offset);
            }
            MlogBody::ListEndCopyCreated { index, recs } => {
                assert!(matches!(
                    self.ty,
                    MLogListEndCopyCreated | MLogCompListEndCopyCreated
                ));
                encode_index(out, comp, index);
                let mut inner = Vec::new();
                for r in recs {
                    assert!(r.cursor_offset.is_none(), "short inserts only");
                    encode_insert(&mut inner, r);
                }
                out.extend_from_slice(&(inner.len() as u32).to_be_bytes());
                out.extend_from_slice(&inner);
            }
            MlogBody::PageReorganize { index } => {
                assert!(matches!(
                    self.ty,
                    MLogPageReorganize | MLogCompPageReorganize
                ));
                encode_index(out, comp, index);
            }
            MlogBody::MinMark { offset } => {
                assert!(matches!(
                    self.ty,
                    MLogRecMinMark | MLogCompRecMinMark
                ));
                push_u16(out, *offset);
            }
            MlogBody::UndoInsert { data } => {
                assert_eq!(self.ty, MLogUndoInsert);
                push_u16(out, data.len() as u16);
                out.extend_from_slice(data);
            }
            MlogBody::UndoInit { undo_type } => {
                assert_eq!(self.ty, MLogUndoInit);
                mach_push_compressed(out, *undo_type);
            }
            MlogBody::UndoHdr { trx_id } => {
                assert!(matches!(
                    self.ty,
                    MLogUndoHdrCreate | MLogUndoHdrReuse
                ));
                mach_push_dulint_compressed(out, *trx_id);
            }
            MlogBody::FileOp { flags, name, new_name } => {
                assert!(matches!(
                    self.ty,
                    MLogFileCreate
                        | MLogFileCreate2
                        | MLogFileRename
                        | MLogFileDelete
                ));
                if self.ty == MLogFileCreate2 {
                    out.extend_from_slice(&flags.to_be_bytes());
                } else {
                    assert_eq!(*flags, 0);
                }
                push_u16(out, name.len() as u16);
                out.extend_from_slice(name);
                assert_eq!(new_name.is_some(), self.ty == MLogFileRename);
                if let Some(n) = new_name {
                    push_u16(out, n.len() as u16);
                    out.extend_from_slice(n);
                }
            }
            MlogBody::ZipWriteNodePtr { offset, z_offset, node_ptr } => {
                assert_eq!(self.ty, MLogZipWriteNodePtr);
                push_u16(out, *offset);
                push_u16(out, *z_offset);
                out.extend_from_slice(node_ptr);
            }
            MlogBody::ZipWriteBlobPtr { offset, z_offset, blob_ptr } => {
                assert_eq!(self.ty, MLogZipWriteBlobPtr);
                push_u16(out, *offset);
                push_u16(out, *z_offset);
                out.extend_from_slice(blob_ptr);
            }
            MlogBody::ZipWriteHeader { offset, data } => {
                assert_eq!(self.ty, MLogZipWriteHeader);
                out.push(*offset);
                out.push(data.len() as u8);
                out.extend_from_slice(data);
            }
            MlogBody::SetHighKey { flags, header, data } => {
                assert_eq!(self.ty, MLogPageSetHighKey);
                out.push(*flags);
                push_u16(out, *header);
                push_u16(out, data.len() as u16);
                out.extend_from_slice(data);
            }
            MlogBody::SetLimits { index, flags, n_left_out, high, low } => {
                assert_eq!(self.ty, MLogPageSetLimits);
                encode_index(out, true, index);
                out.push(*flags);
                push_u16(out, *n_left_out);
                push_u16(out, high.len() as u16);
                push_u16(out, low.len() as u16);
                out.extend_from_slice(high);
                out.extend_from_slice(low);
            }
            MlogBody::ZipPageCompress { prev, next, data, trailer } => {
                assert_eq!(self.ty, MLogZipPageCompress);
                push_u16(out, data.len() as u16);
                push_u16(out, trailer.len() as u16);
                out.extend_from_slice(prev);
                out.extend_from_slice(next);
                out.extend_from_slice(data);
                out.extend_from_slice(trailer);
            }
        }
    }

    /// The encoded bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.encode(&mut v);
        v
    }
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// `mlog_write_initial_log_record_fast` (include/mtr0log.ic).
#[inline]
fn push_initial(out: &mut Vec<u8>, ty: u8, space: u32, page_no: u32) {
    let mut b = [0; 16];
    b[0] = ty;
    let mut n = 1;
    n += mach_write_compressed(&mut b[n..], space);
    n += mach_write_compressed(&mut b[n..], page_no);
    push_numbers(out, &b, n);
}

/// Appends the first `n` bytes of `b`. Several numbers are put together in `b`
/// first, because `out` checks its room for each piece. The copy has a fixed
/// length, so it needs no call.
#[inline]
fn push_numbers<const N: usize>(out: &mut Vec<u8>, b: &[u8; N], n: usize) {
    out.extend_from_slice(b);
    out.truncate(out.len() - N + n);
}

/// Appends the same bytes as [`MlogRecord::encode`] of an
/// [`NBytes`](MlogBody::NBytes).
#[inline]
pub(crate) fn encode_number(
    out: &mut Vec<u8>,
    ty: MlogType,
    page: PageId,
    offset: usize,
    value: u32,
) {
    push_initial(out, ty as u8, page.space_id, page.page_no);
    push_u16(out, offset as u16);
    mach_push_compressed(out, value);
}

/// The same as [`encode_number`] of the page number of a file address, and then
/// of its offset.
pub(crate) fn encode_addr(
    out: &mut Vec<u8>,
    page: PageId,
    offset: usize,
    page_no: u32,
    byte_off: u16,
) {
    let mut b = [0; 40];
    b[0] = MlogType::MLog4Bytes as u8;
    let mut n = 1;
    n += mach_write_compressed(&mut b[n..], page.space_id);
    n += mach_write_compressed(&mut b[n..], page.page_no);
    let same = 1..n;
    b[n..n + 2].copy_from_slice(&(offset as u16).to_be_bytes());
    n += 2;
    n += mach_write_compressed(&mut b[n..], page_no);
    b[n] = MlogType::MLog2Bytes as u8;
    b.copy_within(same.clone(), n + 1);
    n += 1 + same.len();
    b[n..n + 2].copy_from_slice(&(offset as u16 + 4).to_be_bytes());
    n += 2;
    n += mach_write_compressed(&mut b[n..], byte_off.into());
    push_numbers(out, &b, n);
}

/// The same for an [`EightBytes`](MlogBody::EightBytes).
pub(crate) fn encode_eight_bytes(
    out: &mut Vec<u8>,
    page: PageId,
    offset: usize,
    value: u64,
) {
    push_initial(out, MlogType::MLog8Bytes as u8, page.space_id, page.page_no);
    push_u16(out, offset as u16);
    mach_push_dulint_compressed(out, value);
}

/// The same for an [`UndoInsert`](MlogBody::UndoInsert).
pub(crate) fn encode_undo_insert(
    out: &mut Vec<u8>,
    page: PageId,
    data: &[u8],
) {
    let ty = MlogType::MLogUndoInsert as u8;
    push_initial(out, ty, page.space_id, page.page_no);
    push_u16(out, data.len() as u16);
    out.extend_from_slice(data);
}

/// Appends the same bytes as [`MlogRecord::encode`] of the insert `rec` into
/// `index`, without a copy of the data and of the index description.
pub(crate) fn encode_rec_insert(
    out: &mut Vec<u8>,
    (space, page_no): (u32, u32),
    index: &IndexDef,
    rec: &InsertRec<&[u8]>,
) {
    push_initial(out, rec_insert_type(index) as u8, space, page_no);
    encode_index_def(out, index);
    encode_insert(out, rec);
}

/// Appends the same bytes as [`MlogRecord::encode`] of a
/// [`MlogBody::ListEndCopyCreated`] whose inserts are `inserts`, written one
/// after the other by [`encode_insert`].
pub(crate) fn encode_list_end_copy(
    out: &mut Vec<u8>,
    (space, page_no): (u32, u32),
    index: &IndexDef,
    inserts: &[u8],
) {
    push_initial(out, list_end_copy_type(index) as u8, space, page_no);
    encode_index_def(out, index);
    out.extend_from_slice(&(inserts.len() as u32).to_be_bytes());
    out.extend_from_slice(inserts);
}

/// Appends the description of `index`, if its records have one.
fn encode_index_def(out: &mut Vec<u8>, index: &IndexDef) {
    if index.comp {
        let desc = index.log_desc.get_or_init(|| index_desc_bytes(index));
        debug_assert_eq!(*desc, *index_desc_bytes(index), "index has changed");
        out.extend_from_slice(desc);
    }
}

/// What [`encode_index`] appends for the description of `index`.
fn index_desc_bytes(index: &IndexDef) -> Box<[u8]> {
    let mut out = Vec::with_capacity(4 + 2 * index.fields.len());
    push_u16(&mut out, index.fields.len() as u16);
    push_u16(&mut out, index.n_unique_in_tree() as u16);
    for f in &index.fields {
        push_u16(&mut out, mlog_field_len(f));
    }
    out.into()
}

/// The type of the record of an insert into `index`.
pub(crate) fn rec_insert_type(index: &IndexDef) -> MlogType {
    if index.comp {
        MlogType::MLogCompRecInsert
    } else {
        MlogType::MLogRecInsert
    }
}

/// The type of the record of a copy of records of `index` to an empty page.
pub(crate) fn list_end_copy_type(index: &IndexDef) -> MlogType {
    if index.comp {
        MlogType::MLogCompListEndCopyCreated
    } else {
        MlogType::MLogListEndCopyCreated
    }
}

fn encode_index(out: &mut Vec<u8>, comp: bool, index: &Option<IndexDesc>) {
    assert_eq!(index.is_some(), comp, "index description iff compact type");
    if let Some(ix) = index {
        push_u16(out, ix.fields.len() as u16);
        push_u16(out, ix.n_uniq);
        for f in &ix.fields {
            push_u16(out, *f);
        }
    }
}

fn encode_sys_vals(out: &mut Vec<u8>, sys: &SysVals) {
    mach_push_compressed(out, sys.pos);
    out.extend_from_slice(&sys.roll_ptr);
    mach_push_dulint_compressed(out, sys.trx_id);
}

pub(crate) fn encode_insert<D: AsRef<[u8]>>(
    out: &mut Vec<u8>,
    rec: &InsertRec<D>,
) {
    let (mut b, mut n) = ([0; 24], 0);
    if let Some(off) = rec.cursor_offset {
        b[..2].copy_from_slice(&off.to_be_bytes());
        n = 2;
    }
    let data = rec.data.as_ref();
    let end_seg_len = ((data.len() as u32) << 1) | rec.info.is_some() as u32;
    n += mach_write_compressed(&mut b[n..], end_seg_len);
    if let Some(info) = &rec.info {
        b[n] = info.info_and_status_bits;
        n += 1;
        n += mach_write_compressed(&mut b[n..], info.origin_offset);
        n += mach_write_compressed(&mut b[n..], info.mismatch_index);
    }
    push_numbers(out, &b, n);
    out.extend_from_slice(data);
}

// ---------------------------------------------------------------------------
// Parsing.

/// A bounds-checked read cursor.
struct Cur<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn need(&self, n: usize) -> PResult<()> {
        if self.buf.len() - self.pos < n {
            Err(ParseError::Incomplete)
        } else {
            Ok(())
        }
    }
    fn u8(&mut self) -> PResult<u8> {
        self.need(1)?;
        self.pos += 1;
        Ok(self.buf[self.pos - 1])
    }
    fn u16(&mut self) -> PResult<u16> {
        self.need(2)?;
        self.pos += 2;
        Ok(mach_read_from_2(&self.buf[self.pos - 2..]))
    }
    fn u32(&mut self) -> PResult<u32> {
        self.need(4)?;
        self.pos += 4;
        Ok(mach_read_from_4(&self.buf[self.pos - 4..]))
    }
    fn bytes(&mut self, n: usize) -> PResult<&'a [u8]> {
        self.need(n)?;
        self.pos += n;
        Ok(&self.buf[self.pos - n..self.pos])
    }
    fn compressed(&mut self) -> PResult<u32> {
        let (v, n) = mach_parse_compressed(&self.buf[self.pos..])
            .ok_or(ParseError::Incomplete)?;
        self.pos += n;
        Ok(v)
    }
    fn dulint(&mut self) -> PResult<u64> {
        let (v, n) = mach_dulint_parse_compressed(&self.buf[self.pos..])
            .ok_or(ParseError::Incomplete)?;
        self.pos += n;
        Ok(v)
    }
}

fn corrupt<T>(why: &'static str) -> PResult<T> {
    Err(ParseError::Corrupt(why))
}

/// Not in 1.0.6: one field after the unique ones is the restore field of
/// a secondary index with normalised keys (a clustered index has at least
/// two, the system columns).
pub(crate) fn desc_has_restore(n_uniq: u16, n: u16) -> bool {
    n_uniq.checked_add(1) == Some(n)
}

/// ref: mtr/mtr0log.c `mlog_parse_index`.
fn parse_index(c: &mut Cur<'_>, comp: bool) -> PResult<Option<IndexDesc>> {
    if !comp {
        return Ok(None);
    }
    let n = c.u16()?;
    let n_uniq = c.u16()?;
    c.need(n as usize * 2)?;
    let fields: Vec<u16> = (0..n).map(|_| c.u16()).collect::<PResult<_>>()?;
    if n_uniq != n && !desc_has_restore(n_uniq, n) {
        // ut_a(n_uniq + DATA_ROLL_PTR <= n), and the system columns must
        // have the DB_TRX_ID / DB_ROLL_PTR lengths.
        let u = n_uniq as usize;
        if u + 2 > n as usize {
            return corrupt("index: n_uniq + 2 > n");
        }
        if fields[u] & 0x7FFF != DATA_TRX_ID_LEN
            || fields[u + 1] & 0x7FFF != DATA_ROLL_PTR_LEN as u16
        {
            return corrupt("index: bad DB_TRX_ID/DB_ROLL_PTR length");
        }
    }
    Ok(Some(IndexDesc { n_uniq, fields }))
}

/// ref: row/row0upd.c `row_upd_parse_sys_vals`.
fn parse_sys_vals(c: &mut Cur<'_>) -> PResult<SysVals> {
    let pos = c.compressed()?;
    let mut roll_ptr = [0u8; DATA_ROLL_PTR_LEN];
    roll_ptr.copy_from_slice(c.bytes(DATA_ROLL_PTR_LEN)?);
    let trx_id = c.dulint()?;
    Ok(SysVals { pos, roll_ptr, trx_id })
}

/// ref: page/page0cur.c `page_cur_parse_insert_rec`.
fn parse_insert(c: &mut Cur<'_>, is_short: bool) -> PResult<InsertRec> {
    let cursor_offset = if is_short {
        None
    } else {
        let off = c.u16()?;
        if off as usize >= UNIV_PAGE_SIZE {
            return corrupt("insert: cursor offset");
        }
        Some(off)
    };
    let end_seg_len = c.compressed()?;
    if end_seg_len as usize >= UNIV_PAGE_SIZE << 1 {
        return corrupt("insert: end_seg_len");
    }
    let info = if end_seg_len & 1 != 0 {
        let info_and_status_bits = c.u8()?;
        let origin_offset = c.compressed()?;
        if origin_offset as usize >= UNIV_PAGE_SIZE {
            return corrupt("insert: origin offset");
        }
        let mismatch_index = c.compressed()?;
        if mismatch_index as usize >= UNIV_PAGE_SIZE {
            return corrupt("insert: mismatch index");
        }
        Some(InsertInfo {
            info_and_status_bits,
            origin_offset,
            mismatch_index,
        })
    } else {
        None
    };
    let data = c.bytes((end_seg_len >> 1) as usize)?.to_vec();
    Ok(InsertRec { cursor_offset, info, data })
}

/// The inserts of a [`MlogBody::ListEndCopyCreated`].
pub(crate) fn parse_short_inserts(inner: &[u8]) -> PResult<Vec<InsertRec>> {
    let mut ic = Cur { buf: inner, pos: 0 };
    let mut recs = Vec::new();
    while ic.pos < inner.len() {
        match parse_insert(&mut ic, true) {
            Ok(r) => recs.push(r),
            Err(ParseError::Incomplete) => {
                return corrupt("copy created: truncated insert");
            }
            Err(e) => return Err(e),
        }
    }
    Ok(recs)
}

fn offset_le_page(off: u16, what: &'static str) -> PResult<u16> {
    // The reference has ut_a(offset <= UNIV_PAGE_SIZE) here.
    if off as usize > UNIV_PAGE_SIZE { corrupt(what) } else { Ok(off) }
}

/// Parse the body of a record of type `ty`.
///
/// ref: log/log0recv.c `recv_parse_or_apply_log_rec_body` (with
/// `block == NULL`).
fn parse_body(ty: MlogType, c: &mut Cur<'_>) -> PResult<MlogBody> {
    use MlogType::*;
    let comp = ty.is_compact();
    Ok(match ty {
        MLog1Byte | MLog2Bytes | MLog4Bytes | MLog8Bytes => {
            // ref: mtr/mtr0log.c `mlog_parse_nbytes`.
            let offset = c.u16()?;
            if offset as usize >= UNIV_PAGE_SIZE {
                return corrupt("nbytes: offset");
            }
            if ty == MLog8Bytes {
                MlogBody::EightBytes { offset, value: c.dulint()? }
            } else {
                let value = c.compressed()?;
                if (ty == MLog1Byte && value > 0xFF)
                    || (ty == MLog2Bytes && value > 0xFFFF)
                {
                    return corrupt("nbytes: value too big");
                }
                MlogBody::NBytes { offset, value }
            }
        }
        MLogRecInsert | MLogCompRecInsert => {
            let index = parse_index(c, comp)?;
            MlogBody::RecInsert { index, rec: parse_insert(c, false)? }
        }
        MLogRecClustDeleteMark | MLogCompRecClustDeleteMark => {
            // ref: btr/btr0cur.c `btr_cur_parse_del_mark_set_clust_rec`.
            let index = parse_index(c, comp)?;
            c.need(2)?;
            let flags = c.u8()?;
            let val = c.u8()?;
            let sys = parse_sys_vals(c)?;
            let offset = offset_le_page(c.u16()?, "del mark: offset")?;
            MlogBody::ClustDeleteMark { index, flags, val, sys, offset }
        }
        MLogRecSecDeleteMark | MLogCompRecSecDeleteMark => {
            // ref: btr/btr0cur.c `btr_cur_parse_del_mark_set_sec_rec`.
            let index = parse_index(c, comp)?;
            c.need(3)?;
            let val = c.u8()?;
            let offset = offset_le_page(c.u16()?, "sec del mark: offset")?;
            MlogBody::SecDeleteMark { index, val, offset }
        }
        MLogRecUpdateInPlace | MLogCompRecUpdateInPlace => {
            // ref: btr/btr0cur.c `btr_cur_parse_update_in_place`,
            // row/row0upd.c `row_upd_index_parse`.
            let index = parse_index(c, comp)?;
            let flags = c.u8()?;
            let sys = parse_sys_vals(c)?;
            let offset = offset_le_page(c.u16()?, "update: offset")?;
            let info_bits = c.u8()?;
            let n_fields = c.compressed()?;
            let mut fields = Vec::new();
            for _ in 0..n_fields {
                let field_no = c.compressed()?;
                let len = c.compressed()?;
                let data = if len == UNIV_SQL_NULL_U32 {
                    None
                } else {
                    Some(c.bytes(len as usize)?.to_vec())
                };
                fields.push(UpdField { field_no, data });
            }
            MlogBody::UpdateInPlace {
                index,
                flags,
                sys,
                offset,
                update: UpdVector { info_bits, fields },
            }
        }
        MLogListEndDelete
        | MLogListStartDelete
        | MLogCompListEndDelete
        | MLogCompListStartDelete => {
            // ref: page/page0page.c `page_parse_delete_rec_list`.
            let index = parse_index(c, comp)?;
            MlogBody::ListDelete { index, offset: c.u16()? }
        }
        MLogListEndCopyCreated | MLogCompListEndCopyCreated => {
            // ref: page/page0cur.c `page_parse_copy_rec_list_to_created_page`.
            let index = parse_index(c, comp)?;
            let len = c.u32()? as usize;
            let recs = parse_short_inserts(c.bytes(len)?)?;
            MlogBody::ListEndCopyCreated { index, recs }
        }
        MLogPageReorganize | MLogCompPageReorganize => {
            MlogBody::PageReorganize { index: parse_index(c, comp)? }
        }
        MLogPageCreate
        | MLogCompPageCreate
        | MLogPageCreatePrefix
        | MLogPageCreateTruncated
        | MLogUndoEraseEnd
        | MLogUndoHdrDiscard
        | MLogIbufBitmapInit
        | MLogInitFilePage => MlogBody::Empty,
        MLogUndoInsert => {
            // ref: trx/trx0rec.c `trx_undo_parse_add_undo_rec`.
            let len = c.u16()? as usize;
            MlogBody::UndoInsert { data: c.bytes(len)?.to_vec() }
        }
        MLogUndoInit => MlogBody::UndoInit { undo_type: c.compressed()? },
        MLogUndoHdrCreate | MLogUndoHdrReuse => {
            MlogBody::UndoHdr { trx_id: c.dulint()? }
        }
        MLogRecMinMark | MLogCompRecMinMark => {
            // ref: btr/btr0btr.c `btr_parse_set_min_rec_mark`.
            MlogBody::MinMark { offset: c.u16()? }
        }
        MLogRecDelete | MLogCompRecDelete => {
            // ref: page/page0cur.c `page_cur_parse_delete_rec`.
            let index = parse_index(c, comp)?;
            let offset = offset_le_page(c.u16()?, "delete: offset")?;
            MlogBody::RecDelete { index, offset }
        }
        MLogWriteString => {
            let offset = c.u16()?;
            let len = c.u16()?;
            if offset as usize >= UNIV_PAGE_SIZE
                || offset as usize + len as usize > UNIV_PAGE_SIZE
            {
                return corrupt("write string: range");
            }
            MlogBody::WriteString {
                offset,
                data: c.bytes(len as usize)?.to_vec(),
            }
        }
        MLogFileCreate | MLogFileRename | MLogFileDelete | MLogFileCreate2 => {
            // ref: fil/fil0fil.c `fil_op_log_parse_or_replay`.
            let flags = if ty == MLogFileCreate2 { c.u32()? } else { 0 };
            let len = c.u16()? as usize;
            let name = c.bytes(len)?.to_vec();
            let new_name = if ty == MLogFileRename {
                let len = c.u16()? as usize;
                Some(c.bytes(len)?.to_vec())
            } else {
                None
            };
            MlogBody::FileOp { flags, name, new_name }
        }
        MLogZipWriteNodePtr | MLogZipWriteBlobPtr => {
            // ref: page/page0zip.c `page_zip_parse_write_node_ptr`,
            // `page_zip_parse_write_blob_ptr`.
            let n = if ty == MLogZipWriteNodePtr { 4 } else { 20 };
            c.need(2 + 2 + n)?;
            let offset = c.u16()?;
            let z_offset = c.u16()?;
            if (offset as usize) < ZIP_START
                || offset as usize >= UNIV_PAGE_SIZE
                || z_offset as usize >= UNIV_PAGE_SIZE
            {
                return corrupt("zip ptr: offset");
            }
            let b = c.bytes(n)?;
            if ty == MLogZipWriteNodePtr {
                MlogBody::ZipWriteNodePtr {
                    offset,
                    z_offset,
                    node_ptr: b.try_into().expect("4 bytes"),
                }
            } else {
                MlogBody::ZipWriteBlobPtr {
                    offset,
                    z_offset,
                    blob_ptr: b.try_into().expect("20 bytes"),
                }
            }
        }
        MLogZipWriteHeader => {
            // ref: page/page0zip.c `page_zip_parse_write_header`.
            c.need(2)?;
            let offset = c.u8()?;
            let len = c.u8()? as usize;
            if len == 0 || offset as usize + len >= ZIP_PAGE_DATA {
                return corrupt("zip header: range");
            }
            MlogBody::ZipWriteHeader { offset, data: c.bytes(len)?.to_vec() }
        }
        MLogPageSetHighKey => {
            let flags = c.u8()?;
            let header = c.u16()?;
            let len = c.u16()?.into();
            if flags & !PAGE_UNFINISHED != 0
                || !high_key_size_is_possible(len, header.into())
            {
                return corrupt("set high key: flags or size");
            }
            MlogBody::SetHighKey {
                flags,
                header,
                data: c.bytes(len)?.to_vec(),
            }
        }
        MLogPageSetLimits => {
            let index = parse_index(c, true)?;
            let flags = c.u8()?;
            let n_left_out = c.u16()?;
            let (high, low) = (c.u16()?.into(), c.u16()?.into());
            let others = PAGE_UNFINISHED | PAGE_LOW_UNKNOWN;
            if flags & !others != PAGE_TRUNCATED
                || !limit_sizes_are_possible(
                    flags,
                    n_left_out.into(),
                    high,
                    low,
                )
            {
                return corrupt("set limits: flags or sizes");
            }
            MlogBody::SetLimits {
                index,
                flags,
                n_left_out,
                high: c.bytes(high)?.to_vec(),
                low: c.bytes(low)?.to_vec(),
            }
        }
        MLogZipPageCompress => {
            // ref: page/page0zip.c `page_zip_parse_compress`.
            c.need(2 + 2)?;
            let size = c.u16()? as usize;
            let trailer_size = c.u16()? as usize;
            c.need(8 + size + trailer_size)?;
            let prev = c.bytes(4)?.try_into().expect("4 bytes");
            let next = c.bytes(4)?.try_into().expect("4 bytes");
            let data = c.bytes(size)?.to_vec();
            let trailer = c.bytes(trailer_size)?.to_vec();
            MlogBody::ZipPageCompress { prev, next, data, trailer }
        }
        MLogMultiRecEnd | MLogDummyRecord => {
            // Only reached with the single-record flag set or after a
            // space/page header, which the reference rejects.
            return corrupt("1-byte record type in a page record");
        }
    })
}

/// `PAGE_ZIP_START` (`PAGE_NEW_SUPREMUM_END`).
const ZIP_START: usize = crate::page::page0zip::PAGE_ZIP_START;
/// `PAGE_DATA`.
const ZIP_PAGE_DATA: usize = crate::page::page0page::PAGE_DATA;

/// Parse the body of a record of type `ty` at the start of `buf` (after
/// the type, space id and page number). Returns the body and its length.
///
/// ref: log/log0recv.c `recv_parse_or_apply_log_rec_body` (with
/// `block == NULL`).
pub fn recv_parse_log_rec_body(
    ty: MlogType,
    buf: &[u8],
) -> PResult<(MlogBody, usize)> {
    let mut c = Cur { buf, pos: 0 };
    let body = parse_body(ty, &mut c)?;
    Ok((body, c.pos))
}

/// Parse one record at the start of `buf`. Returns the record and its
/// length.
///
/// ref: log/log0recv.c `recv_parse_log_rec`.
pub fn recv_parse_log_rec(buf: &[u8]) -> PResult<(MlogRecord, usize)> {
    let first = *buf.first().ok_or(ParseError::Incomplete)?;
    if first == MlogType::MLogMultiRecEnd as u8 {
        return Ok((MlogRecord::multi_rec_end(), 1));
    }
    if first == MlogType::MLogDummyRecord as u8 {
        let r =
            MlogRecord::new(MlogType::MLogDummyRecord, 0, 0, MlogBody::Empty);
        return Ok((r, 1));
    }
    // ref: mtr/mtr0log.c `mlog_parse_initial_log_record`.
    let ty = MlogType::from_u8(first & !MLOG_SINGLE_REC_FLAG)
        .ok_or(ParseError::Corrupt("unknown record type"))?;
    let single_rec = first & MLOG_SINGLE_REC_FLAG != 0;
    if buf.len() < 3 {
        return Err(ParseError::Incomplete);
    }
    let mut c = Cur { buf, pos: 1 };
    let space = c.compressed()?;
    let page_no = c.compressed()?;
    if page_no > 0x8FFF_FFFF {
        return corrupt("page number out of range");
    }
    let body = parse_body(ty, &mut c)?;
    Ok((MlogRecord { ty, single_rec, space, page_no, body }, c.pos))
}

/// The records of one mini-transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtrGroup {
    /// The records, including the closing `MLOG_MULTI_REC_END` of a
    /// multi-record group.
    pub records: Vec<MlogRecord>,
    /// Encoded length in bytes.
    pub len: usize,
}

/// Parse the mtr record group at the start of `buf`: one record if its
/// type byte has `MLOG_SINGLE_REC_FLAG` or it is `MLOG_DUMMY_RECORD`,
/// otherwise records up to and including `MLOG_MULTI_REC_END`.
///
/// ref: log/log0recv.c `recv_parse_log_recs`.
pub fn recv_parse_mtr_group(buf: &[u8]) -> PResult<MtrGroup> {
    let first = *buf.first().ok_or(ParseError::Incomplete)?;
    if first & MLOG_SINGLE_REC_FLAG != 0
        || first == MlogType::MLogDummyRecord as u8
    {
        let (r, len) = recv_parse_log_rec(buf)?;
        return Ok(MtrGroup { records: vec![r], len });
    }
    let mut records = Vec::new();
    let mut pos = 0;
    loop {
        let (r, len) = recv_parse_log_rec(&buf[pos..])?;
        pos += len;
        if r.single_rec {
            // ut_a(!(type & MLOG_SINGLE_REC_FLAG)) in the reference.
            return corrupt("single-record flag inside a multi-record group");
        }
        let end = r.ty == MlogType::MLogMultiRecEnd;
        records.push(r);
        if end {
            return Ok(MtrGroup { records, len: pos });
        }
    }
}

/// Encode the records of one mtr as `mtr_commit` does: a single record
/// gets `MLOG_SINGLE_REC_FLAG`, several are followed by
/// `MLOG_MULTI_REC_END`.
///
/// ref: mtr/mtr0mtr.c `mtr_log_reserve_and_write`.
pub fn encode_mtr_group(records: &[MlogRecord]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in records {
        r.encode(&mut out);
    }
    if records.len() > 1 {
        MlogRecord::multi_rec_end().encode(&mut out);
    } else if let Some(b) = out.first_mut() {
        *b |= MLOG_SINGLE_REC_FLAG;
    }
    out
}

// ---------------------------------------------------------------------------
// Scanning log blocks.

/// LSN after adding `len` record bytes at `lsn`, block headers and trailers
/// included.
///
/// ref: log/log0recv.c `recv_calc_lsn_on_data_add`.
pub fn recv_calc_lsn_on_data_add(lsn: Lsn, len: u64) -> Lsn {
    let frag_len = (lsn % LOG_BLOCK_SIZE as Lsn) - LOG_BLOCK_HDR_SIZE as Lsn;
    debug_assert!(frag_len < LOG_BLOCK_DATA_SIZE as Lsn);
    let lsn_len = len
        + (len + frag_len) / LOG_BLOCK_DATA_SIZE as u64
            * (LOG_BLOCK_HDR_SIZE + LOG_BLOCK_TRL_SIZE) as u64;
    lsn + lsn_len
}

/// An mtr group found by [`recv_scan_log`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedGroup {
    /// LSN of the group's first byte.
    pub start_lsn: Lsn,
    /// LSN just past the group.
    pub end_lsn: Lsn,
    /// The group's records.
    pub group: MtrGroup,
    /// The group's encoded bytes.
    pub bytes: Vec<u8>,
}

/// The result of scanning a log group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedLog {
    /// The LSN parsing started at.
    pub start_lsn: Lsn,
    /// The LSN up to which valid blocks were found (`recv_sys->scanned_lsn`).
    pub scanned_lsn: Lsn,
    /// LSN after the last complete mtr group
    /// (`recv_sys->recovered_lsn`).
    pub recovered_lsn: Lsn,
    /// Number of blocks read.
    pub n_blocks: usize,
    /// The complete mtr groups, in log order.
    pub groups: Vec<ScannedGroup>,
}

/// Why a scan stopped with an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanError {
    /// `start_lsn` points into a block header or trailer.
    BadStartLsn(Lsn),
    /// A record at this LSN is corrupt or unsupported.
    Record { lsn: Lsn, error: ParseError },
}

/// Scan the log group whose file contents are `files`, starting at
/// `start_lsn` (an mtr group boundary, e.g. a checkpoint LSN), with
/// `anchor_lsn` at group offset `anchor_offset` (e.g. a checkpoint's
/// `lsn` and `offset`). Reading stops at the first block whose number or
/// checksum does not match its position, or whose `DATA_LEN` is below 512;
/// an incomplete mtr group at the end is ignored, as in recovery.
///
/// ref: log/log0recv.c `recv_scan_log_recs`, `recv_sys_add_to_parsing_buf`,
/// `recv_parse_log_recs`. Not ported: the checkpoint-number plausibility
/// check of `recv_scan_log_recs` and the `recv_sys` buffer limits.
pub fn recv_scan_log(
    files: &[&[u8]],
    geometry: &LogGroupGeometry,
    anchor_lsn: Lsn,
    anchor_offset: u64,
    start_lsn: Lsn,
) -> Result<ScannedLog, ScanError> {
    let in_block = (start_lsn % LOG_BLOCK_SIZE as Lsn) as usize;
    if !(LOG_BLOCK_HDR_SIZE..LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE)
        .contains(&in_block)
    {
        return Err(ScanError::BadStartLsn(start_lsn));
    }
    let mut stream = Vec::new();
    let mut block_lsn = start_lsn - in_block as Lsn;
    let mut scanned_lsn = start_lsn;
    let mut n_blocks = 0;
    loop {
        let off =
            geometry.calc_lsn_offset(block_lsn, anchor_lsn, anchor_offset);
        let (file, in_file) = geometry.file_and_offset(off);
        let Some(block) = files.get(file as usize).and_then(|f| {
            f.get(in_file as usize..in_file as usize + LOG_BLOCK_SIZE)
        }) else {
            break;
        };
        if log_block_get_hdr_no(block)
            != log_block_convert_lsn_to_no(block_lsn)
            || !log_block_checksum_is_ok_or_old_format(block)
        {
            break;
        }
        n_blocks += 1;
        let data_len = log_block_get_data_len(block);
        let from = if n_blocks == 1 { in_block } else { LOG_BLOCK_HDR_SIZE };
        let to = data_len.min(LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE);
        if from < to {
            stream.extend_from_slice(&block[from..to]);
        }
        scanned_lsn = scanned_lsn.max(block_lsn + data_len as Lsn);
        if data_len < LOG_BLOCK_SIZE {
            break;
        }
        block_lsn += LOG_BLOCK_SIZE as Lsn;
    }

    let mut groups = Vec::new();
    let mut pos = 0;
    let mut lsn = start_lsn;
    while pos < stream.len() {
        match recv_parse_mtr_group(&stream[pos..]) {
            Ok(group) => {
                let end_lsn = recv_calc_lsn_on_data_add(lsn, group.len as u64);
                if end_lsn > scanned_lsn {
                    break;
                }
                let bytes = stream[pos..pos + group.len].to_vec();
                pos += group.len;
                groups.push(ScannedGroup {
                    start_lsn: lsn,
                    end_lsn,
                    group,
                    bytes,
                });
                lsn = end_lsn;
            }
            Err(ParseError::Incomplete) => break,
            Err(error) => return Err(ScanError::Record { lsn, error }),
        }
    }
    Ok(ScannedLog {
        start_lsn,
        scanned_lsn,
        recovered_lsn: lsn,
        n_blocks,
        groups,
    })
}
