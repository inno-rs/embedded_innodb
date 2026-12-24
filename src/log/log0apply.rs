//! Applying redo records to pages: the `block != NULL` half of
//! `recv_parse_or_apply_log_rec_body`, and `recv_recover_page`.
//!
//! [`recv_apply_log_rec_body`] applies one parsed [`MlogRecord`] to a page
//! frame (a `&mut [u8]` of `UNIV_PAGE_SIZE` bytes) exactly as 1.0.6 does in
//! crash recovery, so a page recovered here is byte-identical to the page
//! 1.0.6 recovers from the same log. It is a pure function of the record
//! and the page: no buffer pool, no latches, no mini-transaction (1.0.6
//! applies records in an mtr with `MTR_LOG_NONE`, so nothing it does is
//! logged).
//!
//! [`recv_recover_page`] applies the records hashed for one page in LSN
//! order and stamps the page LSN the way `recv_recover_page_func` does: a
//! record is applied only if its start LSN is at least the page LSN read
//! before the first record, and after each applied record `FIL_PAGE_LSN`
//! and the 8-byte trailer get `start_lsn + body_len` (the body length, not
//! the record length: a 1.0.6 quirk kept for byte compatibility; the flush
//! that writes the page later stamps the mtr end LSN).
//!
//! The index record operations (insert, delete, list delete, copy, page
//! create and reorganize) reuse the page and record layer
//! (`crate::page`, `crate::rem`); the redo log index description is
//! turned into an [`IndexDef`] by [`mlog_parse_index`]. The undo page
//! operations are implemented here on the raw bytes.
//! CONSOLIDATE(trx): the undo log page writers in `crate::trx` should use
//! [`trx_undo_page_init`], [`trx_undo_header_create`] and friends once
//! they are byte-exact (docs/compat/ON_DISK.md section 10, row 31).
//!
//! A page of a compressed tablespace is applied to with its compressed
//! image ([`recv_apply_log_rec_body_page`], [`recv_recover_page_zip`]):
//! as in 1.0.6 every record type then updates both the frame and the
//! compressed page (`MLOG_ZIP_*` through
//! `crate::page::page0zip::page_zip_apply_log_rec_body`, record inserts
//! through `page_cur_insert_rec_zip`, deletes through
//! `page_zip_dir_delete`, ...). File operation records are never applied to
//! pages: like 1.0.6 crash recovery, they are parsed and skipped (see
//! [`fil_op_replay`] for the backup-restore replay).
//!
//! ref: log/log0recv.c `recv_parse_or_apply_log_rec_body`,
//! `recv_recover_page_func`; the `*_parse_*` function of each record type
//! cited below.

use crate::{
    data::data0types::{
        DATA_BINARY, DATA_BLOB, DATA_FIXBINARY, DATA_NOT_NULL, DATA_SYS,
    },
    fil::fil0types::{
        FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_DATA_END,
        FIL_PAGE_END_LSN_OLD_CHKSUM, FIL_PAGE_LSN, FIL_PAGE_OFFSET,
        FIL_PAGE_TYPE, FSEG_PAGE_DATA, FilHeader, FilPageType,
    },
    innodb::innodb0types::{DbErr, Lsn, TrxId, UNIV_PAGE_SIZE},
    log::log0recv::{
        DATA_ROLL_PTR_LEN, DATA_TRX_ID_LEN, IndexDesc, InsertInfo, InsertRec,
        MlogBody, MlogRecord, SysVals, UpdVector, desc_has_restore,
    },
    mach::mach0data::{
        mach_read_from_2, mach_read_from_8, mach_write_to_2, mach_write_to_4,
        mach_write_to_8,
    },
    mtr::mtr0types::MlogType,
    page::{
        page0cur::{page_cur_delete_rec, page_cur_rec_insert},
        page0page::{
            PAGE_DATA, PAGE_DIRECTION, PAGE_HEADER, PAGE_LAST_INSERT,
            PAGE_N_DIR_SLOTS, PAGE_N_DIRECTION, PAGE_N_RECS,
            PAGE_NO_DIRECTION, ReorgMap, page_copy_rec_list_end_no_locks,
            page_create, page_delete_rec_list_end, page_delete_rec_list_start,
            page_get_infimum_rec, page_get_max_trx_id, page_get_supremum_rec,
            page_header_set_field_zip, page_is_comp, page_is_leaf,
            page_rec_get_prev, page_rec_is_user_rec, page_reorg_map,
            page_set_max_trx_id,
        },
        page0types::{NoLog, PageWrite, Unlogged, set},
        page0zip::{
            PageZipDes, page_zip_apply_log_rec_body, page_zip_compress,
            page_zip_write_rec, page_zip_write_trx_id_and_roll_ptr,
        },
    },
    rem::{
        rem0rec::{
            REC_INFO_MIN_REC_FLAG, RecOffsets, btr_rec_set_deleted_flag,
            rec_get_info_and_status_bits, rec_get_info_bits, rec_get_offsets,
            rec_get_start, rec_set_info_and_status_bits, rec_set_info_bits,
            rec_set_nth_field,
        },
        rem0types::{DICT_CLUSTERED, FieldDef, IndexDef},
    },
};

/// `BTR_KEEP_SYS_FLAG`: the update did not change `DB_TRX_ID` and
/// `DB_ROLL_PTR`.
pub const BTR_KEEP_SYS_FLAG: u8 = 4;

/// Why a record could not be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// The page does not match the record (1.0.6 fails an assertion or
    /// reads garbage here).
    Corrupt(&'static str),
}

impl From<DbErr> for ApplyError {
    fn from(_: DbErr) -> Self {
        ApplyError::Corrupt("page or record layer reported corruption")
    }
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::Corrupt(why) => write!(f, "corrupt: {why}"),
        }
    }
}

type AResult<T> = Result<T, ApplyError>;

fn corrupt<T>(why: &'static str) -> AResult<T> {
    Err(ApplyError::Corrupt(why))
}

// ---------------------------------------------------------------------------
// Index descriptions.

/// The dummy index 1.0.6 builds from a redo record's index description:
/// for a compact record one `DATA_BINARY` (variable length) or
/// `DATA_FIXBINARY` (fixed length) column per field, `DATA_NOT_NULL` from
/// bit 15; for a redundant record (`desc == None`) an index of one
/// field, which the redundant record format never consults. The index is
/// clustered iff `n_uniq != n`, and then the two fields after the unique
/// ones are `DB_TRX_ID` and `DB_ROLL_PTR`. (Not in 1.0.6: a single field
/// after them is the restore field of a secondary index.)
///
/// ref: mtr/mtr0log.c `mlog_parse_index`.
pub fn mlog_parse_index(desc: Option<&IndexDesc>) -> IndexDef {
    let Some(desc) = desc else {
        return IndexDef::new(0, 0, 0, false, 0, 1, Vec::new());
    };
    let n = desc.fields.len();
    let n_uniq = desc.n_uniq as usize;
    let mut fields: Vec<FieldDef> = desc
        .fields
        .iter()
        .map(|&len| {
            let col_len = len & 0x7FFF;
            let mtype = if (col_len + 1) & 0x7FFF <= 1 {
                DATA_BINARY
            } else {
                DATA_FIXBINARY
            };
            let prtype = if len & 0x8000 != 0 { DATA_NOT_NULL } else { 0 };
            FieldDef::new(mtype as u16, prtype as u32, col_len, true)
        })
        .collect();
    let restore = desc_has_restore(desc.n_uniq, n as u16);
    let type_ = if n_uniq != n && !restore { DICT_CLUSTERED } else { 0 };
    let mut index = IndexDef::new(0, 0, 0, true, type_, n_uniq, Vec::new());
    index.restore = restore;
    // `dict_index_add_col` counted the nullable columns as logged.
    index.n_nullable = fields.iter().filter(|f| f.nullable()).count();
    if n_uniq != n && n_uniq + 2 <= n {
        // The fields now point at the table's DB_TRX_ID and DB_ROLL_PTR
        // system columns: DATA_SYS, NOT NULL, the fixed length as logged.
        for f in &mut fields[n_uniq..n_uniq + 2] {
            f.mtype = DATA_SYS as u16;
            f.prtype |= DATA_NOT_NULL as u32;
        }
    }
    index.fields = fields;
    index
}

/// The index description `mlog_open_and_write_index` writes for `index`:
/// per field the fixed length, `0x7FFF` for a variable-length field whose
/// column can be longer than 255 bytes or is a BLOB, and bit 15 for NOT
/// NULL; `n_uniq` is `dict_index_get_n_unique_in_tree`. `None` for a
/// redundant index (no description is written).
///
/// ref: mtr/mtr0log.c `mlog_open_and_write_index`.
pub fn mlog_index_desc(index: &IndexDef) -> Option<IndexDesc> {
    if !index.comp {
        return None;
    }
    let fields = index
        .fields
        .iter()
        .map(|f| {
            let mut len = f.fixed_len;
            if len == 0 && (f.col_len > 255 || f.mtype as usize == DATA_BLOB) {
                len = 0x7FFF;
            }
            if f.prtype & DATA_NOT_NULL as u32 != 0 {
                len |= 0x8000;
            }
            len
        })
        .collect();
    Some(IndexDesc { n_uniq: index.n_unique_in_tree() as u16, fields })
}

// ---------------------------------------------------------------------------
// Record writers (the bodies the apply functions consume).

/// The body of `MLOG_(COMP_)REC_INSERT` (or of one short insert inside
/// `MLOG_(COMP_)LIST_END_COPY_CREATED`, `short == true`) for the record
/// `insert_rec`, just inserted on page `p` after `cursor_rec`: only the
/// end segment of the new record that differs from the cursor record is
/// logged, plus the header info when the two records' headers differ.
///
/// ref: page/page0cur.c `page_cur_insert_rec_write_log`.
pub fn page_cur_insert_rec_write_log(
    p: &[u8],
    insert_rec: usize,
    cursor_rec: usize,
    index: &IndexDef,
    short: bool,
) -> AResult<InsertRec> {
    let comp = page_is_comp(p);
    let cur_offs = rec_get_offsets(p, cursor_rec, index, usize::MAX)?;
    let ins_offs = rec_get_offsets(p, insert_rec, index, usize::MAX)?;
    let extra_size = ins_offs.extra_size();
    let cur_extra_size = cur_offs.extra_size();
    let rec_size = ins_offs.size();
    let cur_rec_size = cur_offs.size();
    if rec_size >= UNIV_PAGE_SIZE {
        return corrupt("insert: record too big");
    }
    let base_extra = if comp { 5 } else { 6 };

    let mut i = 0;
    let mut ins_ptr = insert_rec - extra_size;
    if cur_extra_size == extra_size {
        let min_rec_size = cur_rec_size.min(rec_size);
        let mut cur_ptr = cursor_rec - cur_extra_size;
        loop {
            if p[ins_ptr] == p[cur_ptr] {
                i += 1;
                ins_ptr += 1;
                cur_ptr += 1;
            } else if i < extra_size && i >= extra_size - base_extra {
                i = extra_size;
                ins_ptr = insert_rec;
                cur_ptr = cursor_rec;
            } else {
                break;
            }
            if i >= min_rec_size {
                break;
            }
        }
    }

    let ins_bits = rec_get_info_and_status_bits(p, insert_rec, comp);
    let cur_bits = rec_get_info_and_status_bits(p, cursor_rec, comp);
    let info = if ins_bits != cur_bits
        || extra_size != cur_extra_size
        || rec_size != cur_rec_size
    {
        Some(InsertInfo {
            info_and_status_bits: ins_bits,
            origin_offset: extra_size as u32,
            mismatch_index: i as u32,
        })
    } else {
        None
    };
    Ok(InsertRec {
        cursor_offset: if short { None } else { Some(cursor_rec as u16) },
        info,
        data: p[ins_ptr..ins_ptr + (rec_size - i)].to_vec(),
    })
}

// ---------------------------------------------------------------------------
// Applying index page records.

fn check_comp(p: &[u8], index: &IndexDef) -> AResult<()> {
    // ut_a(!!page_is_comp(page) == dict_table_is_comp(index->table))
    if page_is_comp(p) != index.comp {
        return corrupt("record format does not match the page format");
    }
    Ok(())
}

fn rec_at(off: u16) -> AResult<usize> {
    let off = off as usize;
    if !(PAGE_DATA..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END).contains(&off) {
        return corrupt("record offset outside the page records");
    }
    Ok(off)
}

/// Apply one insert: rebuild the record from the cursor record's prefix
/// and the logged end segment, and insert it after the cursor record.
///
/// ref: page/page0cur.c `page_cur_parse_insert_rec` (with a block).
fn apply_insert(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    index: &IndexDef,
    ins: &InsertRec,
) -> AResult<()> {
    let comp = page_is_comp(p);
    let cursor_rec = match ins.cursor_offset {
        Some(off) => rec_at(off)?,
        None => page_rec_get_prev(p, page_get_supremum_rec(p))?,
    };
    let offsets = rec_get_offsets(p, cursor_rec, index, usize::MAX)?;
    let end_seg_len = ins.data.len();
    let (bits, origin, mismatch) = match &ins.info {
        Some(i) => (
            i.info_and_status_bits,
            i.origin_offset as usize,
            i.mismatch_index as usize,
        ),
        None => (
            rec_get_info_and_status_bits(p, cursor_rec, comp),
            offsets.extra_size(),
            offsets
                .size()
                .checked_sub(end_seg_len)
                .ok_or(ApplyError::Corrupt("insert: mismatch index"))?,
        ),
    };
    if mismatch >= UNIV_PAGE_SIZE {
        return corrupt("insert: mismatch index");
    }
    let start = rec_get_start(cursor_rec, &offsets);
    let mut buf = Vec::with_capacity(mismatch + end_seg_len);
    buf.extend_from_slice(
        p.get(start..start + mismatch)
            .ok_or(ApplyError::Corrupt("insert: cursor record prefix"))?,
    );
    buf.extend_from_slice(&ins.data);
    if origin < if comp { 5 } else { 6 } || origin > buf.len() {
        return corrupt("insert: origin offset");
    }
    if comp {
        rec_set_info_and_status_bits(&mut buf, origin, bits);
    } else {
        rec_set_info_bits(&mut buf, origin, false, bits);
    }
    let new_offsets = rec_get_offsets(&buf, origin, index, usize::MAX)?;
    if new_offsets.size() != buf.len() {
        return corrupt("insert: rebuilt record has the wrong size");
    }
    let mut cursor_rec = cursor_rec;
    // page_cur_rec_insert: page_cur_insert_rec_zip on a compressed page.
    match page_cur_rec_insert(
        p,
        page_zip,
        &mut cursor_rec,
        index,
        &buf,
        origin,
        &new_offsets,
        &mut NoLog,
    )? {
        Some(_) => Ok(()),
        // "The redo log record should only have been written after the
        // write was successful."
        None => corrupt("insert: the record does not fit"),
    }
}

/// ref: row/row0upd.c `row_upd_rec_sys_fields_in_recovery`.
fn upd_sys_fields(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    rec: usize,
    offsets: &RecOffsets,
    sys: &SysVals,
) -> AResult<()> {
    let pos = sys.pos as usize;
    if pos >= offsets.n_fields() {
        return corrupt("sys fields: position past the record");
    }
    let (start, len) = offsets.nth(pos);
    if len != Some(DATA_TRX_ID_LEN as usize) {
        return corrupt("sys fields: DB_TRX_ID length");
    }
    let f = rec + start;
    if f + DATA_TRX_ID_LEN as usize + DATA_ROLL_PTR_LEN > p.len() {
        return corrupt("sys fields: outside the page");
    }
    if let Some(z) = page_zip {
        if !page_is_leaf(p) || z.data.len() <= PAGE_DATA {
            return corrupt("sys fields: not a compressed leaf page");
        }
        let mut roll = [0u8; 8];
        roll[1..].copy_from_slice(&sys.roll_ptr);
        page_zip_write_trx_id_and_roll_ptr(
            z,
            p,
            rec,
            offsets,
            pos,
            sys.trx_id,
            u64::from_be_bytes(roll),
        );
        return Ok(());
    }
    // trx_write_trx_id: 6 bytes; the roll pointer is logged as stored.
    let id = sys.trx_id.to_be_bytes();
    p[f..f + 6].copy_from_slice(&id[2..]);
    p[f + 6..f + 13].copy_from_slice(&sys.roll_ptr);
    Ok(())
}

/// ref: row/row0upd.c `row_upd_rec_in_place`.
fn upd_rec_in_place(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
    update: &UpdVector,
) -> AResult<()> {
    rec_set_info_bits(p, rec, offsets.comp(), update.info_bits);
    for f in &update.fields {
        let n = f.field_no as usize;
        if n >= offsets.n_fields() {
            return corrupt("update: field number past the record");
        }
        rec_set_nth_field(p, rec, offsets, n, f.data.as_deref())?;
    }
    if let Some(z) = page_zip {
        page_zip_write_rec(z, p, rec, index, offsets, false);
    }
    Ok(())
}

/// Reorganize an index page in recovery: copy it aside, recreate it and
/// insert the records back in order.
///
/// ref: btr/btr0btr.c `btr_page_reorganize_low` (`recovery == TRUE`).
pub fn btr_page_reorganize_low(p: &mut [u8], index: &IndexDef) -> AResult<()> {
    btr_page_reorganize_block(p, None, index)?;
    Ok(())
}

/// The physical part of `btr_page_reorganize_low` on a page that may be
/// compressed, without the redo record (`MLOG_(COMP_)PAGE_REORGANIZE`,
/// which the caller writes first) and the lock table: copy the page
/// aside, recreate it (`page_create`, which keeps the level, the index
/// id and the segment headers), copy the records back in order and
/// restore `PAGE_MAX_TRX_ID` of a secondary leaf. A compressed page
/// (`page_zip`) is then compressed (not logged); if it does not fit,
/// the old page is restored and `None` is returned. Otherwise returns
/// the heap number map for `lock_move_reorganize_page`.
///
/// ref: btr/btr0btr.c `btr_page_reorganize_low`.
pub fn btr_page_reorganize_block(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    index: &IndexDef,
) -> Result<Option<ReorgMap>, DbErr> {
    let temp = p.to_vec();
    page_create(p, index.comp)?;
    page_copy_rec_list_end_no_locks(
        p,
        &temp,
        page_get_infimum_rec(&temp),
        index,
    )?;
    if index.is_sec_or_ibuf() && page_is_leaf(p) {
        // In crash recovery the dummy index of a compact redundant record
        // is secondary unless it carries DB_TRX_ID; max_trx_id is unused
        // on clustered index pages.
        page_set_max_trx_id(p, page_get_max_trx_id(&temp));
    }
    if let Some(z) = page_zip
        && !page_zip_compress(z, p, index, None)
    {
        // Restore the old page and exit.
        let h = PAGE_HEADER + PAGE_N_DIR_SLOTS..PAGE_HEADER + PAGE_N_RECS;
        p[h.clone()].copy_from_slice(&temp[h]);
        let b = PAGE_DATA..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END;
        p[b.clone()].copy_from_slice(&temp[b]);
        debug_assert_eq!(p, &temp[..]);
        return Ok(None);
    }
    page_reorg_map(&temp, p).map(Some)
}

// ---------------------------------------------------------------------------
// Undo log pages (include/trx0undo.h).

/// `TRX_UNDO_PAGE_HDR`.
pub const TRX_UNDO_PAGE_HDR: usize = FSEG_PAGE_DATA;
/// `TRX_UNDO_PAGE_TYPE`.
pub const TRX_UNDO_PAGE_TYPE: usize = 0;
/// `TRX_UNDO_PAGE_START`.
pub const TRX_UNDO_PAGE_START: usize = 2;
/// `TRX_UNDO_PAGE_FREE`.
pub const TRX_UNDO_PAGE_FREE: usize = 4;
/// `TRX_UNDO_PAGE_HDR_SIZE` (`6 + FLST_NODE_SIZE`).
pub const TRX_UNDO_PAGE_HDR_SIZE: usize = 18;
/// `TRX_UNDO_SEG_HDR`.
pub const TRX_UNDO_SEG_HDR: usize = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE;
/// `TRX_UNDO_STATE`.
pub const TRX_UNDO_STATE: usize = 0;
/// `TRX_UNDO_LAST_LOG`.
pub const TRX_UNDO_LAST_LOG: usize = 2;
/// `TRX_UNDO_SEG_HDR_SIZE` (`4 + FSEG_HEADER_SIZE + FLST_BASE_NODE_SIZE`).
pub const TRX_UNDO_SEG_HDR_SIZE: usize = 30;
/// `TRX_UNDO_TRX_ID` in an undo log header.
pub const TRX_UNDO_TRX_ID: usize = 0;
/// `TRX_UNDO_DEL_MARKS`.
pub const TRX_UNDO_DEL_MARKS: usize = 16;
/// `TRX_UNDO_LOG_START`.
pub const TRX_UNDO_LOG_START: usize = 18;
/// `TRX_UNDO_XID_EXISTS`.
pub const TRX_UNDO_XID_EXISTS: usize = 20;
/// `TRX_UNDO_DICT_TRANS`.
pub const TRX_UNDO_DICT_TRANS: usize = 21;
/// `TRX_UNDO_NEXT_LOG`.
pub const TRX_UNDO_NEXT_LOG: usize = 30;
/// `TRX_UNDO_PREV_LOG`.
pub const TRX_UNDO_PREV_LOG: usize = 32;
/// `TRX_UNDO_LOG_OLD_HDR_SIZE` (`34 + FLST_NODE_SIZE`).
pub const TRX_UNDO_LOG_OLD_HDR_SIZE: usize = 46;
/// `TRX_UNDO_ACTIVE`.
pub const TRX_UNDO_ACTIVE: u16 = 1;
/// `TRX_UNDO_CACHED`.
pub const TRX_UNDO_CACHED: u16 = 2;
/// `TRX_UNDO_INSERT`.
pub const TRX_UNDO_INSERT: u16 = 1;

fn rd2(p: &[u8], off: usize) -> usize {
    mach_read_from_2(&p[off..]) as usize
}

fn wr2(p: &mut [u8], off: usize, v: usize) {
    mach_write_to_2(&mut p[off..], v as u16);
}

fn undo_offset(off: usize, len: usize) -> AResult<usize> {
    if off < TRX_UNDO_SEG_HDR || off + len > UNIV_PAGE_SIZE - FIL_PAGE_DATA_END
    {
        return corrupt("undo page offset out of range");
    }
    Ok(off)
}

/// Append an undo record body at `TRX_UNDO_PAGE_FREE`: a 2-byte next
/// offset, the body, a 2-byte start offset.
///
/// ref: trx/trx0rec.c `trx_undo_parse_add_undo_rec` (with a page).
pub fn trx_undo_page_add_undo_rec(p: &mut [u8], data: &[u8]) -> AResult<()> {
    let first_free = rd2(p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE);
    let rec = undo_offset(first_free, data.len() + 4)?;
    wr2(p, rec, first_free + 4 + data.len());
    wr2(p, rec + 2 + data.len(), first_free);
    wr2(
        p,
        TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE,
        first_free + 4 + data.len(),
    );
    p[rec + 2..rec + 2 + data.len()].copy_from_slice(data);
    Ok(())
}

/// Fill the page from `TRX_UNDO_PAGE_FREE` to the trailer with `0xFF`.
///
/// ref: trx/trx0rec.c `trx_undo_erase_page_end`.
pub fn trx_undo_erase_page_end(p: &mut [u8]) -> AResult<()> {
    let first_free = rd2(p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE);
    if first_free > UNIV_PAGE_SIZE - FIL_PAGE_DATA_END {
        return corrupt("undo erase: free offset");
    }
    p[first_free..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END].fill(0xFF);
    Ok(())
}

/// ref: trx/trx0undo.c `trx_undo_page_init`.
pub fn trx_undo_page_init(p: &mut [u8], undo_type: u32) {
    let h = TRX_UNDO_PAGE_HDR;
    wr2(p, h + TRX_UNDO_PAGE_TYPE, undo_type as usize);
    wr2(
        p,
        h + TRX_UNDO_PAGE_START,
        TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE,
    );
    wr2(p, h + TRX_UNDO_PAGE_FREE, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE);
    wr2(p, FIL_PAGE_TYPE, FilPageType::UndoLog as usize);
}

/// Create an undo log header at `TRX_UNDO_PAGE_FREE`. Returns its offset.
///
/// ref: trx/trx0undo.c `trx_undo_header_create`.
pub fn trx_undo_header_create(p: &mut [u8], trx_id: TrxId) -> AResult<usize> {
    let ph = TRX_UNDO_PAGE_HDR;
    let sh = TRX_UNDO_SEG_HDR;
    let free = rd2(p, ph + TRX_UNDO_PAGE_FREE);
    undo_offset(free, TRX_UNDO_LOG_OLD_HDR_SIZE)?;
    let new_free = free + TRX_UNDO_LOG_OLD_HDR_SIZE;
    wr2(p, ph + TRX_UNDO_PAGE_START, new_free);
    wr2(p, ph + TRX_UNDO_PAGE_FREE, new_free);
    wr2(p, sh + TRX_UNDO_STATE, TRX_UNDO_ACTIVE as usize);
    let prev_log = rd2(p, sh + TRX_UNDO_LAST_LOG);
    if prev_log != 0 {
        undo_offset(prev_log, TRX_UNDO_LOG_OLD_HDR_SIZE)?;
        wr2(p, prev_log + TRX_UNDO_NEXT_LOG, free);
    }
    wr2(p, sh + TRX_UNDO_LAST_LOG, free);
    wr2(p, free + TRX_UNDO_DEL_MARKS, 1);
    mach_write_to_8(&mut p[free + TRX_UNDO_TRX_ID..], trx_id.0);
    wr2(p, free + TRX_UNDO_LOG_START, new_free);
    p[free + TRX_UNDO_XID_EXISTS] = 0;
    p[free + TRX_UNDO_DICT_TRANS] = 0;
    wr2(p, free + TRX_UNDO_NEXT_LOG, 0);
    wr2(p, free + TRX_UNDO_PREV_LOG, prev_log);
    Ok(free)
}

/// Reinitialize a cached insert undo log header page for a new
/// transaction. Returns the header offset.
///
/// ref: trx/trx0undo.c `trx_undo_insert_header_reuse`.
pub fn trx_undo_insert_header_reuse(
    p: &mut [u8],
    trx_id: TrxId,
) -> AResult<usize> {
    let ph = TRX_UNDO_PAGE_HDR;
    let sh = TRX_UNDO_SEG_HDR;
    let free = TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE;
    let new_free = free + TRX_UNDO_LOG_OLD_HDR_SIZE;
    if rd2(p, ph + TRX_UNDO_PAGE_TYPE) != TRX_UNDO_INSERT as usize {
        return corrupt("undo header reuse: not an insert undo page");
    }
    wr2(p, ph + TRX_UNDO_PAGE_START, new_free);
    wr2(p, ph + TRX_UNDO_PAGE_FREE, new_free);
    wr2(p, sh + TRX_UNDO_STATE, TRX_UNDO_ACTIVE as usize);
    mach_write_to_8(&mut p[free + TRX_UNDO_TRX_ID..], trx_id.0);
    wr2(p, free + TRX_UNDO_LOG_START, new_free);
    p[free + TRX_UNDO_XID_EXISTS] = 0;
    p[free + TRX_UNDO_DICT_TRANS] = 0;
    Ok(free)
}

/// Discard the latest (update) undo log of the page and cache the page.
///
/// ref: trx/trx0undo.c `trx_undo_discard_latest_update_undo`.
pub fn trx_undo_discard_latest_update_undo(p: &mut [u8]) -> AResult<()> {
    let ph = TRX_UNDO_PAGE_HDR;
    let sh = TRX_UNDO_SEG_HDR;
    let free = rd2(p, sh + TRX_UNDO_LAST_LOG);
    undo_offset(free, TRX_UNDO_LOG_OLD_HDR_SIZE)?;
    let prev = rd2(p, free + TRX_UNDO_PREV_LOG);
    if prev != 0 {
        undo_offset(prev, TRX_UNDO_LOG_OLD_HDR_SIZE)?;
        let start = rd2(p, prev + TRX_UNDO_LOG_START);
        wr2(p, ph + TRX_UNDO_PAGE_START, start);
        wr2(p, prev + TRX_UNDO_NEXT_LOG, 0);
    }
    wr2(p, ph + TRX_UNDO_PAGE_FREE, free);
    wr2(p, sh + TRX_UNDO_STATE, TRX_UNDO_CACHED as usize);
    wr2(p, sh + TRX_UNDO_LAST_LOG, prev);
    Ok(())
}

// ---------------------------------------------------------------------------
// Other page initializations.

/// `IBUF_BITMAP`: the bitmap starts at `PAGE_DATA`.
pub const IBUF_BITMAP: usize = PAGE_DATA;
/// `IBUF_BITS_PER_PAGE`.
pub const IBUF_BITS_PER_PAGE: usize = 4;

/// ref: ibuf/ibuf0ibuf.c `ibuf_bitmap_page_init` (uncompressed pages).
pub fn ibuf_bitmap_page_init(p: &mut [u8]) {
    set!(Unlogged(p), FilHeader, page_type, FilPageType::IbufBitmap as u16);
    let n = (UNIV_PAGE_SIZE * IBUF_BITS_PER_PAGE).div_ceil(8);
    p[IBUF_BITMAP..IBUF_BITMAP + n].fill(0);
}

/// Set the page number and space id and clear both LSN fields; the rest
/// of the page is left as it was.
///
/// ref: fsp/fsp0fsp.c `fsp_init_file_page_low` (uncompressed pages).
pub fn fsp_init_file_page_low(p: &mut [u8], space: u32, page_no: u32) {
    set!(Unlogged(p), FilHeader, page_no, page_no);
    set!(Unlogged(p), FilHeader, lsn, 0u64);
    set!(Unlogged(p), FilHeader, space_id, space);
    p[UNIV_PAGE_SIZE - FIL_PAGE_END_LSN_OLD_CHKSUM..].fill(0);
}

/// `ibuf_bitmap_page_init` on a page of a compressed space of
/// `zip_size`: page type `IBUF_BITMAP` and `zip_size * 4` zeroed bits.
///
/// ref: ibuf/ibuf0ibuf.c `ibuf_bitmap_page_init` (`zip_size != 0`).
pub fn ibuf_bitmap_page_init_zip(p: &mut [u8], zip_size: usize) {
    if zip_size == 0 {
        return ibuf_bitmap_page_init(p);
    }
    set!(Unlogged(p), FilHeader, page_type, FilPageType::IbufBitmap as u16);
    let n = (zip_size * IBUF_BITS_PER_PAGE).div_ceil(8);
    p[IBUF_BITMAP..IBUF_BITMAP + n].fill(0);
}

/// `fsp_init_file_page_low` for a page of a compressed space: the whole
/// frame is zeroed, then the page number and space id are set. (1.0.6 also
/// zeroes the compressed image and copies the two fields into it; a
/// file-space page is written from the frame, so the frame is what
/// matters.)
///
/// ref: fsp/fsp0fsp.c `fsp_init_file_page_low` (`page_zip` branch).
pub fn fsp_init_file_page_low_zip(p: &mut [u8], space: u32, page_no: u32) {
    p.fill(0);
    set!(Unlogged(p), FilHeader, page_no, page_no);
    set!(Unlogged(p), FilHeader, space_id, space);
}

/// [`recv_apply_log_rec_body`] for a page of a space whose compressed
/// page size is `zip_size` (0: uncompressed), when only the frame is at
/// hand: `MLOG_INIT_FILE_PAGE` and `MLOG_IBUF_BITMAP_INIT` take their
/// compressed-space form; other records change the frame as on an
/// uncompressed page. Compressed index pages need their image: see
/// [`recv_apply_log_rec_body_page`].
pub fn recv_apply_log_rec_body_zip(
    rec: &MlogRecord,
    p: &mut [u8],
    zip_size: usize,
) -> AResult<()> {
    if zip_size != 0 {
        match rec.ty {
            MlogType::MLogInitFilePage => {
                fsp_init_file_page_low_zip(p, rec.space, rec.page_no);
                return Ok(());
            }
            MlogType::MLogIbufBitmapInit => {
                ibuf_bitmap_page_init_zip(p, zip_size);
                return Ok(());
            }
            _ => {}
        }
    }
    recv_apply_log_rec_body(rec, p)
}

// ---------------------------------------------------------------------------
// The dispatcher.

/// Apply the body of `rec` to the page frame `p` (`UNIV_PAGE_SIZE`
/// bytes) of an uncompressed tablespace. The page LSN is not touched: see
/// [`recv_recover_page`].
///
/// ref: log/log0recv.c `recv_parse_or_apply_log_rec_body` (with a block).
pub fn recv_apply_log_rec_body(rec: &MlogRecord, p: &mut [u8]) -> AResult<()> {
    recv_apply_log_rec_body_page(rec, p, None)
}

/// Copy `p[o..o + n]` to the compressed page too, where it lies within
/// it (`mlog_parse_nbytes`, `mlog_parse_string` with a `page_zip`).
fn mirror_zip(
    p: &[u8],
    page_zip: Option<&mut PageZipDes>,
    o: usize,
    n: usize,
) {
    if let Some(z) = page_zip
        && o + n <= z.data.len()
    {
        z.data[o..o + n].copy_from_slice(&p[o..o + n]);
    }
}

/// Apply the body of `rec` to the page frame `p` (`UNIV_PAGE_SIZE`
/// bytes) and, for a page of a compressed tablespace, its compressed
/// image `page_zip`, as 1.0.6 applies it to a block with (or without)
/// a `page_zip`. The page LSN is not touched: see
/// [`recv_recover_page_zip`].
///
/// ref: log/log0recv.c `recv_parse_or_apply_log_rec_body` (with a block).
pub fn recv_apply_log_rec_body_page(
    rec: &MlogRecord,
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
) -> AResult<()> {
    use MlogType::*;
    if p.len() != UNIV_PAGE_SIZE {
        return corrupt("page frame has the wrong size");
    }
    let is_index =
        || FilHeader::of(p).page_type.get() == FilPageType::Index as u16;
    match (&rec.body, rec.ty) {
        (MlogBody::NBytes { offset, value }, ty) => {
            let o = *offset as usize;
            if page_zip.is_some() && is_index() {
                // ut_a(!page_zip || page type != FIL_PAGE_INDEX)
                return corrupt("nbytes: compressed index page");
            }
            let n = match ty {
                MLog1Byte => {
                    p[o] = *value as u8;
                    1
                }
                MLog2Bytes => {
                    mach_write_to_2(&mut p[o..], *value as u16);
                    2
                }
                MLog4Bytes => {
                    mach_write_to_4(&mut p[o..], *value);
                    4
                }
                _ => return corrupt("nbytes: type"),
            };
            mirror_zip(p, page_zip, o, n);
        }
        (MlogBody::EightBytes { offset, value }, _) => {
            let o = *offset as usize;
            if o + 8 > UNIV_PAGE_SIZE {
                return corrupt("8bytes: offset");
            }
            if page_zip.is_some() && is_index() {
                return corrupt("8bytes: compressed index page");
            }
            mach_write_to_8(&mut p[o..], *value);
            mirror_zip(p, page_zip, o, 8);
        }
        (MlogBody::WriteString { offset, data }, _) => {
            let o = *offset as usize;
            if page_zip.is_some() && is_index() {
                return corrupt("write string: compressed index page");
            }
            p[o..o + data.len()].copy_from_slice(data);
            mirror_zip(p, page_zip, o, data.len());
        }
        (MlogBody::RecInsert { index, rec: ins }, _) => {
            let index = mlog_parse_index(index.as_ref());
            check_comp(p, &index)?;
            apply_insert(p, page_zip, &index, ins)?;
        }
        (MlogBody::ClustDeleteMark { index, flags, val, sys, offset }, _) => {
            // ref: btr/btr0cur.c `btr_cur_parse_del_mark_set_clust_rec`.
            let index = mlog_parse_index(index.as_ref());
            check_comp(p, &index)?;
            let r = rec_at(*offset)?;
            let comp = page_is_comp(p);
            btr_rec_set_deleted_flag(
                p,
                page_zip.as_deref_mut(),
                r,
                comp,
                *val != 0,
            );
            if flags & BTR_KEEP_SYS_FLAG == 0 {
                let offsets = rec_get_offsets(p, r, &index, usize::MAX)?;
                upd_sys_fields(p, page_zip, r, &offsets, sys)?;
            }
        }
        (MlogBody::SecDeleteMark { index, val, offset }, ty) => {
            // ref: btr/btr0cur.c `btr_cur_parse_del_mark_set_sec_rec`.
            if ty == MLogCompRecSecDeleteMark
                && (!page_is_comp(p) || page_zip.is_some())
            {
                return corrupt("sec delete mark: page format");
            }
            let _ = index;
            let r = rec_at(*offset)?;
            let comp = page_is_comp(p);
            btr_rec_set_deleted_flag(p, page_zip, r, comp, *val != 0);
        }
        (MlogBody::UpdateInPlace { index, flags, sys, offset, update }, _) => {
            // ref: btr/btr0cur.c `btr_cur_parse_update_in_place`.
            let index = mlog_parse_index(index.as_ref());
            check_comp(p, &index)?;
            let r = rec_at(*offset)?;
            let offsets = rec_get_offsets(p, r, &index, usize::MAX)?;
            if flags & BTR_KEEP_SYS_FLAG == 0 {
                upd_sys_fields(p, page_zip.as_deref_mut(), r, &offsets, sys)?;
            }
            upd_rec_in_place(p, page_zip, r, &index, &offsets, update)?;
        }
        (MlogBody::RecDelete { index, offset }, _) => {
            // ref: page/page0cur.c `page_cur_parse_delete_rec`.
            let index = mlog_parse_index(index.as_ref());
            check_comp(p, &index)?;
            let r = rec_at(*offset)?;
            if !page_rec_is_user_rec(r) {
                return corrupt("delete: not a user record");
            }
            let offsets = rec_get_offsets(p, r, &index, usize::MAX)?;
            page_cur_delete_rec(p, page_zip, r, &index, &offsets)?;
        }
        (MlogBody::ListDelete { index, offset }, ty) => {
            // ref: page/page0page.c `page_parse_delete_rec_list`.
            let index = mlog_parse_index(index.as_ref());
            check_comp(p, &index)?;
            let r = rec_at(*offset)?;
            if matches!(ty, MLogListEndDelete | MLogCompListEndDelete) {
                page_delete_rec_list_end(p, page_zip, r, &index, None)?;
            } else {
                page_delete_rec_list_start(p, page_zip, r, &index)?;
            }
        }
        (MlogBody::ListEndCopyCreated { index, recs }, _) => {
            // ref: page/page0cur.c `page_parse_copy_rec_list_to_created_page`.
            let index = mlog_parse_index(index.as_ref());
            check_comp(p, &index)?;
            for ins in recs {
                apply_insert(p, page_zip.as_deref_mut(), &index, ins)?;
            }
            page_header_set_field_zip(
                p,
                page_zip.as_deref_mut(),
                PAGE_LAST_INSERT,
                0,
            );
            page_header_set_field_zip(
                p,
                page_zip.as_deref_mut(),
                PAGE_DIRECTION,
                PAGE_NO_DIRECTION,
            );
            page_header_set_field_zip(p, page_zip, PAGE_N_DIRECTION, 0);
        }
        (MlogBody::PageReorganize { index }, _) => {
            // ref: btr/btr0btr.c `btr_parse_page_reorganize`.
            let index = mlog_parse_index(index.as_ref());
            check_comp(p, &index)?;
            btr_page_reorganize_block(p, page_zip, &index)?;
        }
        (MlogBody::MinMark { offset }, ty) => {
            // ref: btr/btr0btr.c `btr_parse_set_min_rec_mark`. On a
            // compressed page only the frame is marked: the record is
            // followed by MLOG_COMP_REC_DELETE or MLOG_ZIP_WRITE_HEADER
            // in the same mini-transaction.
            let comp = ty == MLogCompRecMinMark;
            if page_is_comp(p) != comp || (!comp && page_zip.is_some()) {
                return corrupt("min rec mark: page format");
            }
            let r = rec_at(*offset)?;
            let bits = rec_get_info_bits(p, r, comp);
            rec_set_info_bits(p, r, comp, bits | REC_INFO_MIN_REC_FLAG);
        }
        (MlogBody::UndoInsert { data }, _) => {
            trx_undo_page_add_undo_rec(p, data)?;
        }
        (MlogBody::UndoInit { undo_type }, _) => {
            // ref: trx/trx0undo.c `trx_undo_parse_page_init`.
            trx_undo_page_init(p, *undo_type);
        }
        (MlogBody::UndoHdr { trx_id }, ty) => {
            // ref: trx/trx0undo.c `trx_undo_parse_page_header`.
            if ty == MLogUndoHdrCreate {
                trx_undo_header_create(p, TrxId(*trx_id))?;
            } else {
                trx_undo_insert_header_reuse(p, TrxId(*trx_id))?;
            }
        }
        (MlogBody::Empty, ty) => match ty {
            MLogPageCreate | MLogCompPageCreate => {
                // ref: page/page0page.c `page_parse_create`;
                // ut_a(!page_zip): a compressed page is created with
                // MLOG_ZIP_PAGE_COMPRESS.
                if page_zip.is_some() {
                    return corrupt("page create: compressed page");
                }
                page_create(p, ty == MLogCompPageCreate)?;
            }
            MLogUndoEraseEnd => trx_undo_erase_page_end(p)?,
            MLogUndoHdrDiscard => trx_undo_discard_latest_update_undo(p)?,
            MLogIbufBitmapInit => match page_zip {
                Some(z) => ibuf_bitmap_page_init_zip(p, z.data.len()),
                None => ibuf_bitmap_page_init(p),
            },
            MLogInitFilePage => match page_zip {
                // ref: fsp/fsp0fsp.c `fsp_init_file_page_low`: both
                // images are zeroed before the page number and space id
                // are set.
                Some(z) => {
                    fsp_init_file_page_low_zip(p, rec.space, rec.page_no);
                    z.data.fill(0);
                    z.reset_log();
                    for f in
                        [FIL_PAGE_OFFSET, FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID]
                    {
                        z.data[f..f + 4].copy_from_slice(&p[f..f + 4]);
                    }
                }
                None => fsp_init_file_page_low(p, rec.space, rec.page_no),
            },
            _ => return corrupt("record without a page body"),
        },
        // A file operation inside a multi-record mtr is hashed like a
        // page record (recv_parse_log_recs) and "applied" by parsing it
        // with space id 0, which replays nothing: the page is untouched,
        // but recv_recover_page still stamps its LSN.
        (MlogBody::FileOp { .. }, _) => {}
        // Compressed page records (page_zip_parse_*): a page without a
        // compressed image is corrupt.
        (
            MlogBody::ZipWriteNodePtr { .. }
            | MlogBody::ZipWriteBlobPtr { .. }
            | MlogBody::ZipWriteHeader { .. }
            | MlogBody::ZipPageCompress { .. },
            _,
        ) => {
            let Some(z) = page_zip else {
                return corrupt("compressed page record: page not compressed");
            };
            page_zip_apply_log_rec_body(&rec.body, p, z)
                .map_err(|_| ApplyError::Corrupt("compressed page record"))?;
        }
    }
    Ok(())
}

/// A log record hashed for a page (`recv_t`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecvRecord {
    /// The parsed record.
    pub rec: MlogRecord,
    /// LSN of the record's first byte.
    pub start_lsn: Lsn,
    /// End LSN of the record's mtr group.
    pub end_lsn: Lsn,
    /// Length of the record body (after type, space and page number).
    pub body_len: usize,
}

/// The result of [`recv_recover_page`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveredPage {
    /// `Some((start, end))` if any record was applied: the start LSN of
    /// the first applied record and the end LSN of the last hashed one,
    /// as passed to `buf_flush_recv_note_modification`. The page must
    /// then be written with `end` as its newest modification.
    pub modified: Option<(Lsn, Lsn)>,
    /// The page LSN the records were compared with (`recv_max_page_lsn`
    /// candidate).
    pub page_lsn: Lsn,
}

/// Apply `recs` (in log order) to page `p`. A record is applied iff its
/// start LSN is at least the LSN of the page before recovery (or
/// `page_newest_lsn`, the buffer pool's newest modification, if
/// non-zero); `MLOG_INIT_FILE_PAGE` resets the page LSN first.
///
/// ref: log/log0recv.c `recv_recover_page_func`.
pub fn recv_recover_page(
    p: &mut [u8],
    recs: &[RecvRecord],
    page_newest_lsn: Lsn,
) -> AResult<RecoveredPage> {
    recv_recover_page_zip(p, None, recs, page_newest_lsn)
}

/// [`recv_recover_page`] for a page that may belong to a compressed
/// tablespace: the records are applied to the frame `p` and the
/// compressed image `page_zip` ([`recv_apply_log_rec_body_page`]), and
/// the page LSN is stamped in both.
///
/// ref: log/log0recv.c `recv_recover_page_func`.
pub fn recv_recover_page_zip(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    recs: &[RecvRecord],
    page_newest_lsn: Lsn,
) -> AResult<RecoveredPage> {
    if p.len() != UNIV_PAGE_SIZE {
        return corrupt("page frame has the wrong size");
    }
    let trailer = UNIV_PAGE_SIZE - FIL_PAGE_END_LSN_OLD_CHKSUM;
    let mut page_lsn = mach_read_from_8(&p[FIL_PAGE_LSN..]);
    if page_newest_lsn != 0 {
        page_lsn = page_newest_lsn;
    }
    let mut modified = None;
    let mut end_lsn = 0;
    for r in recs {
        end_lsn = r.end_lsn;
        if r.rec.ty == MlogType::MLogInitFilePage {
            page_lsn = page_newest_lsn;
            p[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].fill(0);
            p[trailer..].fill(0);
            if let Some(z) = page_zip.as_deref_mut() {
                z.data[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].fill(0);
            }
        }
        if r.start_lsn >= page_lsn {
            if modified.is_none() {
                modified = Some(r.start_lsn);
            }
            recv_apply_log_rec_body_page(&r.rec, p, page_zip.as_deref_mut())?;
            let lsn = r.start_lsn + r.body_len as Lsn;
            mach_write_to_8(&mut p[FIL_PAGE_LSN..], lsn);
            mach_write_to_8(&mut p[trailer..], lsn);
            if let Some(z) = page_zip.as_deref_mut() {
                mach_write_to_8(&mut z.data[FIL_PAGE_LSN..], lsn);
            }
        }
    }
    Ok(RecoveredPage { modified: modified.map(|s| (s, end_lsn)), page_lsn })
}

/// What [`fil_op_replay`] asks of the tablespace layer.
pub trait TablespaceOps {
    /// Whether tablespace `space` is known (`fil_tablespace_exists_in_mem`).
    fn exists(&self, space: u32) -> bool;
    /// The id of the tablespace named `name`, if any
    /// (`fil_get_space_id_for_table`).
    fn space_id_for_name(&self, name: &[u8]) -> Option<u32>;
    /// Delete tablespace `space` (`fil_delete_tablespace`).
    fn delete(&mut self, space: u32) -> Result<(), DbErr>;
    /// Rename tablespace `space` to `new_name`, creating its database
    /// directory (`fil_rename_tablespace`).
    fn rename(&mut self, space: u32, new_name: &[u8]) -> Result<(), DbErr>;
    /// Create a single-table tablespace `space` named `name` with `flags`
    /// (`fil_create_new_single_table_tablespace`).
    fn create(
        &mut self,
        space: u32,
        name: &[u8],
        flags: u32,
    ) -> Result<(), DbErr>;
}

/// `MLOG_FILE_FLAG_TEMP`: the tablespace is temporary.
pub const MLOG_FILE_FLAG_TEMP: u32 = 1;

/// Replay a file operation record, as `ibbackup --apply-log` does. 1.0.6
/// crash recovery does not call this: it parses file operations and skips
/// them. `log_flags` is the record's page number field.
///
/// ref: fil/fil0fil.c `fil_op_log_parse_or_replay` (`space_id != 0`).
pub fn fil_op_replay(
    rec: &MlogRecord,
    ops: &mut impl TablespaceOps,
) -> Result<(), DbErr> {
    let MlogBody::FileOp { flags, name, new_name } = &rec.body else {
        return Err(DbErr::Corruption);
    };
    let space = rec.space;
    if space == 0 {
        return Ok(());
    }
    match rec.ty {
        MlogType::MLogFileDelete => {
            if ops.exists(space) {
                ops.delete(space)?;
            }
        }
        MlogType::MLogFileRename => {
            let new_name = new_name.as_deref().ok_or(DbErr::Corruption)?;
            if ops.exists(space) && ops.space_id_for_name(new_name).is_none() {
                ops.rename(space, new_name)?;
            }
        }
        MlogType::MLogFileCreate | MlogType::MLogFileCreate2 => {
            if !ops.exists(space)
                && ops.space_id_for_name(name).is_none()
                && rec.page_no & MLOG_FILE_FLAG_TEMP == 0
            {
                ops.create(space, name, *flags)?;
            }
        }
        _ => return Err(DbErr::Corruption),
    }
    Ok(())
}
