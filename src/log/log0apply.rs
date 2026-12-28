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

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    data::data0types::{
        DATA_BINARY, DATA_BLOB, DATA_FIXBINARY, DATA_NOT_NULL, DATA_SYS,
    },
    fil::fil0types::{
        FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_DATA_END,
        FIL_PAGE_END_LSN_OLD_CHKSUM, FIL_PAGE_LSN, FIL_PAGE_OFFSET, FilHeader,
        FilPageType,
    },
    innodb::innodb0types::{DbErr, Lsn, TrxId, UNIV_PAGE_SIZE},
    log::log0recv::{
        DATA_ROLL_PTR_LEN, DATA_TRX_ID_LEN, IndexDesc, InsertInfo, InsertRec,
        MlogBody, MlogRecord, SysVals, UpdVector, desc_has_restore,
    },
    mach::mach0data::{
        mach_read_from_8, mach_write_to_2, mach_write_to_4, mach_write_to_8,
    },
    mtr::mtr0types::MlogType,
    page::{
        page0cur::{page_cur_delete_rec, page_cur_rec_insert},
        page0key::{page_left_out, page_rec_get_offsets},
        page0page::{
            HighKey, LowKey, PAGE_DATA, PAGE_DIRECTION, PAGE_LAST_INSERT,
            PAGE_LOW_UNKNOWN, PAGE_N_DIRECTION, PAGE_NO_DIRECTION,
            PAGE_UNFINISHED, PageTail, ReorgMap, limits_left_out,
            page_copy_rec_list_end_no_locks, page_create, page_create_prefix,
            page_create_truncated, page_delete_rec_list_end,
            page_delete_rec_list_start, page_get_high_key,
            page_get_infimum_rec, page_get_low_key, page_get_max_trx_id,
            page_get_supremum_rec, page_has_prefixes,
            page_header_set_field_zip, page_is_comp, page_is_leaf,
            page_is_truncated, page_is_unfinished, page_lay_out_truncated,
            page_rec_get_prev, page_rec_is_user_rec, page_reorg_map,
            page_set_high_key, page_set_limits, page_set_max_trx_id,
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
            rec_get_info_and_status_bits, rec_get_info_bits,
            rec_get_offsets_left_out, rec_get_start,
            rec_set_info_and_status_bits, rec_set_info_bits,
            rec_set_nth_field,
        },
        rem0types::{DICT_CLUSTERED, FieldDef, IndexDef},
    },
    trx::trx0undo::{
        TRX_UNDO_ACTIVE, TRX_UNDO_CACHED, TRX_UNDO_INSERT,
        TRX_UNDO_LOG_OLD_HDR_SIZE, TRX_UNDO_PAGE_HDR, TRX_UNDO_PAGE_HDR_SIZE,
        TRX_UNDO_SEG_HDR, TRX_UNDO_SEG_HDR_SIZE, UlogHeader, UndoFrame,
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
    let fields = index.fields.iter().map(mlog_field_len).collect();
    Some(IndexDesc { n_uniq: index.n_unique_in_tree() as u16, fields })
}

/// What [`mlog_index_desc`] has for field `f`.
pub(crate) fn mlog_field_len(f: &FieldDef) -> u16 {
    let mut len = f.fixed_len;
    if len == 0 && (f.col_len > 255 || f.mtype as usize == DATA_BLOB) {
        len = 0x7FFF;
    }
    if f.prtype & DATA_NOT_NULL as u32 != 0 {
        len |= 0x8000;
    }
    len
}

// ---------------------------------------------------------------------------
// Record writers (the bodies the apply functions consume).

/// The body of `MLOG_(COMP_)REC_INSERT` (or of one short insert inside
/// `MLOG_(COMP_)LIST_END_COPY_CREATED`, `short == true`) for the record
/// `insert_rec`, just inserted on page `p` after `cursor_rec`: only the
/// end segment of the new record that differs from the cursor record is
/// logged, plus the header info when the two records' headers differ.
/// `ins_offs` are the offsets of the new record.
///
/// ref: page/page0cur.c `page_cur_insert_rec_write_log`.
pub fn page_cur_insert_rec_write_log<'p>(
    p: &'p [u8],
    insert_rec: usize,
    ins_offs: &RecOffsets,
    cursor_rec: usize,
    index: &IndexDef,
    short: bool,
) -> AResult<InsertRec<&'p [u8]>> {
    let comp = page_is_comp(p);
    let cur_offs = page_rec_get_offsets(p, cursor_rec, index, usize::MAX)?;
    debug_assert_eq!(
        page_rec_get_offsets(p, insert_rec, index, usize::MAX).as_ref(),
        Ok(ins_offs)
    );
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
        data: &p[ins_ptr..ins_ptr + (rec_size - i)],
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
    let offsets = page_rec_get_offsets(p, cursor_rec, index, usize::MAX)?;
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
    // The log has the bytes as they are on the page.
    let left_out = page_left_out(p).len();
    let new_offsets =
        rec_get_offsets_left_out(&buf, origin, index, usize::MAX, left_out)?;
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
    let (start, len) = offsets.nth_on_page(pos)?;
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
/// compressed, without the redo record (`MLOG_(COMP_)PAGE_REORGANIZE`, which
/// the caller writes) and the lock table: copy the page aside, recreate
/// it in the same format (`page_create`, which keeps the level, the index id
/// and the segment headers), copy the records back in order and restore the
/// limits and `PAGE_MAX_TRX_ID` of a secondary leaf. A compressed page
/// (`page_zip`) is then compressed (not logged); if it does not fit, `None` is
/// returned. Otherwise returns the heap number map for
/// `lock_move_reorganize_page`. After `None` or an error, the page is as it
/// was: 1.0.6 only knows the first.
///
/// ref: btr/btr0btr.c `btr_page_reorganize_low`.
pub fn btr_page_reorganize_block(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    index: &IndexDef,
) -> Result<Option<ReorgMap>, DbErr> {
    let temp = p.to_vec();
    let r = lay_out_anew(p, &temp, page_zip, index);
    if !matches!(r, Ok(Some(_))) {
        p.copy_from_slice(&temp);
    }
    r
}

/// [`btr_page_reorganize_block`] of `p`, which is equal to `temp`. After
/// `None` or an error, `p` is only half done.
fn lay_out_anew(
    p: &mut [u8],
    temp: &[u8],
    page_zip: Option<&mut PageZipDes>,
    index: &IndexDef,
) -> Result<Option<ReorgMap>, DbErr> {
    if page_is_truncated(temp) {
        let high = page_get_high_key(temp).map_or(&[][..], |k| k.bytes);
        let low = page_get_low_key(temp);
        #[cfg(test)]
        let low = match is_planted(Plant::LowKeyLost) {
            true => LowKey::default(),
            false => low,
        };
        let unfinished = page_is_unfinished(temp);
        let map =
            page_lay_out_truncated(p, temp, index, &low, high, unfinished)?;
        return Ok(Some(map));
    } else if page_has_prefixes(temp) {
        page_create_prefix(p)?;
        let high_key = page_get_high_key(temp);
        #[cfg(test)]
        let high_key = high_key.filter(|_| !is_planted(Plant::HighKeyLost));
        page_set_high_key(p, high_key, PageTail::of(temp).flags);
    } else {
        page_create(p, index.comp)?;
    }
    page_copy_rec_list_end_no_locks(
        p,
        temp,
        page_get_infimum_rec(temp),
        index,
    )?;
    if index.is_sec_or_ibuf() && page_is_leaf(p) {
        // In crash recovery the dummy index of a compact redundant record
        // is secondary unless it carries DB_TRX_ID; max_trx_id is unused
        // on clustered index pages.
        page_set_max_trx_id(p, page_get_max_trx_id(temp));
    }
    let map = page_reorg_map(temp, p)?;
    if let Some(z) = page_zip
        && !page_zip_compress(z, p, index, None)
    {
        return Ok(None);
    }
    Ok(Some(map))
}

// ---------------------------------------------------------------------------
// Undo log pages (include/trx0undo.h).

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
    let first_free = UndoFrame::of(p).page.free.get() as usize;
    let rec = undo_offset(first_free, data.len() + 4)?;
    let new_free = first_free + 4 + data.len();
    wr2(p, rec, new_free);
    wr2(p, rec + 2 + data.len(), first_free);
    set!(Unlogged(p), UndoFrame, page.free, new_free as u16);
    p[rec + 2..rec + 2 + data.len()].copy_from_slice(data);
    Ok(())
}

/// Fill the page from `TRX_UNDO_PAGE_FREE` to the trailer with `0xFF`.
///
/// ref: trx/trx0rec.c `trx_undo_erase_page_end`.
pub fn trx_undo_erase_page_end(p: &mut [u8]) -> AResult<()> {
    let first_free = UndoFrame::of(p).page.free.get() as usize;
    if first_free > UNIV_PAGE_SIZE - FIL_PAGE_DATA_END {
        return corrupt("undo erase: free offset");
    }
    p[first_free..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END].fill(0xFF);
    Ok(())
}

/// ref: trx/trx0undo.c `trx_undo_page_init`.
pub fn trx_undo_page_init(p: &mut [u8], undo_type: u32) {
    let start = (TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE) as u16;
    let mut p = Unlogged(p);
    set!(p, UndoFrame, page.undo_type, undo_type as u16);
    set!(p, UndoFrame, page.start, start);
    set!(p, UndoFrame, page.free, start);
    set!(p, UndoFrame, fil.page_type, FilPageType::UndoLog as u16);
}

/// Create an undo log header at `TRX_UNDO_PAGE_FREE`. Returns its offset.
///
/// ref: trx/trx0undo.c `trx_undo_header_create`.
pub fn trx_undo_header_create(p: &mut [u8], trx_id: TrxId) -> AResult<usize> {
    let free = UndoFrame::of(p).page.free.get() as usize;
    undo_offset(free, TRX_UNDO_LOG_OLD_HDR_SIZE)?;
    let new_free = (free + TRX_UNDO_LOG_OLD_HDR_SIZE) as u16;
    let prev_log = UndoFrame::of(p).seg.last_log.get();
    let mut p = Unlogged(p);
    set!(p, UndoFrame, page.start, new_free);
    set!(p, UndoFrame, page.free, new_free);
    set!(p, UndoFrame, seg.state, TRX_UNDO_ACTIVE);
    if prev_log != 0 {
        undo_offset(prev_log as usize, TRX_UNDO_LOG_OLD_HDR_SIZE)?;
        let mut prev = p.sub(prev_log as usize, TRX_UNDO_LOG_OLD_HDR_SIZE);
        set!(prev, UlogHeader, next_log, free as u16);
    }
    set!(p, UndoFrame, seg.last_log, free as u16);
    let mut log = p.sub(free, TRX_UNDO_LOG_OLD_HDR_SIZE);
    set!(log, UlogHeader, del_marks, 1u16);
    set!(log, UlogHeader, trx_id, trx_id.0);
    set!(log, UlogHeader, log_start, new_free);
    set!(log, UlogHeader, xid_exists, 0u8);
    set!(log, UlogHeader, dict_trans, 0u8);
    set!(log, UlogHeader, next_log, 0u16);
    set!(log, UlogHeader, prev_log, prev_log);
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
    let free = TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE;
    let new_free = (free + TRX_UNDO_LOG_OLD_HDR_SIZE) as u16;
    if UndoFrame::of(p).page.undo_type.get() != TRX_UNDO_INSERT {
        return corrupt("undo header reuse: not an insert undo page");
    }
    let mut p = Unlogged(p);
    set!(p, UndoFrame, page.start, new_free);
    set!(p, UndoFrame, page.free, new_free);
    set!(p, UndoFrame, seg.state, TRX_UNDO_ACTIVE);
    let mut log = p.sub(free, TRX_UNDO_LOG_OLD_HDR_SIZE);
    set!(log, UlogHeader, trx_id, trx_id.0);
    set!(log, UlogHeader, log_start, new_free);
    set!(log, UlogHeader, xid_exists, 0u8);
    set!(log, UlogHeader, dict_trans, 0u8);
    Ok(free)
}

/// Discard the latest (update) undo log of the page and cache the page.
///
/// ref: trx/trx0undo.c `trx_undo_discard_latest_update_undo`.
pub fn trx_undo_discard_latest_update_undo(p: &mut [u8]) -> AResult<()> {
    let free = UndoFrame::of(p).seg.last_log.get();
    undo_offset(free as usize, TRX_UNDO_LOG_OLD_HDR_SIZE)?;
    let prev = UlogHeader::of(&p[free as usize..]).prev_log.get();
    if prev != 0 {
        undo_offset(prev as usize, TRX_UNDO_LOG_OLD_HDR_SIZE)?;
        let start = UlogHeader::of(&p[prev as usize..]).log_start.get();
        let mut p = Unlogged(p);
        set!(p, UndoFrame, page.start, start);
        let mut log = p.sub(prev as usize, TRX_UNDO_LOG_OLD_HDR_SIZE);
        set!(log, UlogHeader, next_log, 0u16);
    }
    let mut p = Unlogged(p);
    set!(p, UndoFrame, page.free, free);
    set!(p, UndoFrame, seg.state, TRX_UNDO_CACHED);
    set!(p, UndoFrame, seg.last_log, prev);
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
                let offsets = page_rec_get_offsets(p, r, &index, usize::MAX)?;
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
            let offsets = page_rec_get_offsets(p, r, &index, usize::MAX)?;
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
            let offsets = page_rec_get_offsets(p, r, &index, usize::MAX)?;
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
            MLogPageCreate
            | MLogCompPageCreate
            | MLogPageCreatePrefix
            | MLogPageCreateTruncated => {
                // ref: page/page0page.c `page_parse_create`;
                // ut_a(!page_zip): a compressed page is created with
                // MLOG_ZIP_PAGE_COMPRESS.
                if page_zip.is_some() {
                    return corrupt("page create: compressed page");
                }
                match ty {
                    MLogPageCreatePrefix => page_create_prefix(p)?,
                    MLogPageCreateTruncated => page_create_truncated(p)?,
                    _ => page_create(p, ty == MLogCompPageCreate)?,
                }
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
        (MlogBody::SetHighKey { flags, header, data }, _) => {
            let truncated = page_is_truncated(p);
            if !page_has_prefixes(p) || truncated || page_zip.is_some() {
                return corrupt("set high key: page format");
            }
            let key = HighKey { bytes: data, header: *header as usize };
            let key = (!data.is_empty()).then_some(key);
            if !page_set_high_key(p, key, *flags) {
                return corrupt("set high key: no room");
            }
        }
        (MlogBody::SetLimits { index, flags, n_left_out, high, low }, _) => {
            let index = &mlog_parse_index(index.as_ref());
            check_comp(p, index)?;
            if !page_is_truncated(p) || page_zip.is_some() {
                return corrupt("set limits: page format");
            }
            let cut = flags & PAGE_LOW_UNKNOWN != 0;
            let n_left_out = usize::from(*n_left_out);
            let left_out = high.get(..n_left_out).unwrap_or(&[]);
            let low = LowKey { bytes: [left_out, low].concat(), cut };
            if limits_left_out(&low, high) != n_left_out {
                return corrupt("set limits: number of bytes left out");
            }
            #[cfg(test)]
            if is_planted(Plant::LimitsReplayedWithoutRebuild)
                && n_left_out != page_left_out(p).len()
            {
                return Ok(());
            }
            let unfinished = flags & PAGE_UNFINISHED != 0;
            if page_set_limits(p, index, &low, high, unfinished)?.is_none() {
                return corrupt("set limits: no room");
            }
        }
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
