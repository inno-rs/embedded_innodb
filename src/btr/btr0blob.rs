//! Externally stored columns (the BLOB part of `btr/btr0cur.c`, and
//! `dtuple_convert_big_rec` of `data/data0data.c`).
//!
//! A column too long for its record keeps a local prefix (768 bytes for
//! REDUNDANT and COMPACT tables, none for the newer formats) followed by
//! a 20-byte field reference: space id, first page number, offset of the
//! BLOB header on that page, and an 8-byte length whose top byte carries
//! the owner and inherited flags. The rest of the column is stored on a
//! chain of `FIL_PAGE_TYPE_BLOB` pages allocated from the tree's leaf
//! segment; each page has an 8-byte header (part length, next page).
//!
//! BLOB pages are written as 1.0.6 writes them: `MLOG_2BYTES` for the
//! page type, `MLOG_WRITE_STRING` for the data and `MLOG_4BYTES` for the
//! headers and the field reference; ownership flags are `MLOG_1BYTE`.
//!
//! In a compressed tablespace (`ROW_FORMAT=COMPRESSED`) the column is one
//! zlib stream (`deflateInit2(Z_DEFAULT_COMPRESSION, Z_DEFLATED, 15, 7,
//! Z_DEFAULT_STRATEGY)`) spread over `zip_size`-byte pages: the first is
//! `FIL_PAGE_TYPE_ZBLOB`, the others `FIL_PAGE_TYPE_ZBLOB2`. There is no
//! BLOB header: `FIL_PAGE_NEXT` chains the pages, `FIL_PAGE_PREV` is
//! `FIL_NULL`, the 8 bytes at `FIL_PAGE_FILE_FLUSH_LSN` hold a back
//! pointer (space id, page number of the record; zeroed when the page is
//! written to disk) and the stream starts at `FIL_PAGE_DATA`, the unused
//! tail zero-filled. The field reference points at `FIL_PAGE_NEXT` of the
//! first page and its length is the uncompressed length. Each page is
//! logged as `MLOG_2BYTES` (type), four `MLOG_4BYTES` (next, prev, back
//! pointer) and one `MLOG_WRITE_STRING` from `FIL_PAGE_FILE_FLUSH_LSN` to
//! the end of the page, and copied into its compressed image (which the
//! buffer pool writes for `ZBLOB` pages; the frame and the image stay
//! equal). The record's page is a compressed index page: field references
//! on it are written to the frame and with `page_zip_write_blob_ptr`
//! (`MLOG_ZIP_WRITE_BLOB_PTR`).

use std::ffi::c_int;

use crate::{
    btr::{
        btr0btr::{btr_page_alloc, btr_page_free_low, frame, frame_mut},
        btr0io::{BtrIo, PageLatch},
        btr0upd::Upd,
    },
    data::data0types::{BigRec, BigRecField, DTuple},
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_DATA_END, FIL_PAGE_FILE_FLUSH_LSN,
        FIL_PAGE_NEXT, FILL_NULL, FilHeader,
    },
    fsp::{
        fsp0fsp::{fsp_note_segments, fsp_reserve_free_extents},
        fsp0types::{AllocType, Direction},
    },
    innodb::innodb0types::{
        DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE, UNIV_SQL_NULL,
    },
    log::{
        log0recv::{MlogBody, MlogRecord},
        log0types::{LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE, LOG_BLOCK_TRL_SIZE},
    },
    mtr::{mtr0mtr::MtrPage, mtr0types::MlogType},
    page::{
        page0types::{PageWrite, set},
        page0zip::{page_zip_rec_needs_ext, page_zip_write_blob_ptr},
        page0zip_zlib::{
            Deflate, Inflate, Z_BUF_ERROR, Z_FINISH, Z_NO_FLUSH, Z_OK,
            Z_STREAM_END,
        },
    },
    rem::{
        rem0rec::{
            BTR_EXTERN_FIELD_REF_SIZE, RecOffsets, rec_get_converted_size,
        },
        rem0types::{IndexDef, PREFIX_MAX_REC_SIZE, REC_MAX_INDEX_COL_LEN},
    },
};

/// `BTR_EXTERN_SPACE_ID`: space id where the column is stored.
pub const BTR_EXTERN_SPACE_ID: usize = 0;
/// `BTR_EXTERN_PAGE_NO`: first page of the column.
pub const BTR_EXTERN_PAGE_NO: usize = 4;
/// `BTR_EXTERN_OFFSET`: offset of the BLOB header on the first page.
pub const BTR_EXTERN_OFFSET: usize = 8;
/// `BTR_EXTERN_LEN`: 8 bytes; the high 4 are 0 (but for the flags), the
/// low 4 the externally stored length.
pub const BTR_EXTERN_LEN: usize = 12;
/// `BTR_EXTERN_OWNER_FLAG`: set if the record does *not* own the
/// externally stored column (only the owner may free it).
pub const BTR_EXTERN_OWNER_FLAG: u8 = 128;
/// `BTR_EXTERN_INHERITED_FLAG`: set if the column was inherited from an
/// earlier version of the row in an update; a rollback must not free it.
pub const BTR_EXTERN_INHERITED_FLAG: u8 = 64;
/// `BTR_BLOB_HDR_PART_LEN`: length of the part on this page.
pub const BTR_BLOB_HDR_PART_LEN: usize = 0;
/// `BTR_BLOB_HDR_NEXT_PAGE_NO`: next BLOB page, or `FIL_NULL`.
pub const BTR_BLOB_HDR_NEXT_PAGE_NO: usize = 4;
/// `BTR_BLOB_HDR_SIZE`.
pub const BTR_BLOB_HDR_SIZE: usize = 8;
/// `FIL_PAGE_TYPE_BLOB`.
pub const FIL_PAGE_TYPE_BLOB: u16 = 10;
/// `FIL_PAGE_TYPE_ZBLOB`: the first page of a compressed BLOB.
pub const FIL_PAGE_TYPE_ZBLOB: u16 = 11;
/// `FIL_PAGE_TYPE_ZBLOB2`: a subsequent page of a compressed BLOB.
pub const FIL_PAGE_TYPE_ZBLOB2: u16 = 12;

/// The zlib window of compressed BLOBs (`deflateInit2(.., 15, ..)` in
/// `btr_store_big_rec_extern_fields`, `inflateInit` in
/// `btr_copy_externally_stored_field_prefix_low`).
const ZBLOB_WINDOW_BITS: c_int = 15;
/// The deflate `memLevel` of compressed BLOBs (1.0.6 reduces it to limit
/// the memory used).
const ZBLOB_MEM_LEVEL: c_int = 7;

/// The bytes of a BLOB part that fit on one page.
const BLOB_PART_MAX: usize =
    UNIV_PAGE_SIZE - FIL_PAGE_DATA - BTR_BLOB_HDR_SIZE - FIL_PAGE_DATA_END;

/// `enum trx_rb_ctx`: why externally stored columns are being freed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RbCtx {
    /// `RB_NONE`: not a rollback (purge, or a delete).
    None,
    /// `RB_NORMAL`: a rollback of an active transaction.
    Normal,
    /// `RB_RECOVERY_PURGE_REC`: purge of a record during recovery.
    RecoveryPurgeRec,
    /// `RB_RECOVERY`: a rollback during recovery.
    Recovery,
}

fn be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(b[off..off + 4].try_into().expect("4 bytes"))
}

fn set_be32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_be_bytes());
}

/// The offset of the field reference of externally stored field `i` in
/// the page (the last 20 bytes of the field).
pub fn btr_rec_field_ref_offset(
    rec: usize,
    offsets: &RecOffsets,
    i: usize,
) -> Result<usize, DbErr> {
    let (start, len) = offsets.nth_on_page(i)?;
    let len = len.ok_or(DbErr::Corruption)?;
    if !offsets.nth_extern(i) || len < BTR_EXTERN_FIELD_REF_SIZE {
        return Err(DbErr::Corruption);
    }
    Ok(rec + start + len - BTR_EXTERN_FIELD_REF_SIZE)
}

/// `btr_rec_get_externally_stored_len`: the pages the externally stored
/// columns of the record occupy.
pub fn btr_rec_get_externally_stored_len(
    b: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> Result<usize, DbErr> {
    let mut total = 0;
    for i in 0..offsets.n_fields() {
        if offsets.nth_extern(i) {
            let r = btr_rec_field_ref_offset(rec, offsets, i)?;
            let len = be32(b, r + BTR_EXTERN_LEN + 4) as usize;
            total += len.div_ceil(UNIV_PAGE_SIZE) * UNIV_PAGE_SIZE;
        }
    }
    Ok(total / UNIV_PAGE_SIZE)
}

/// Writes the field reference of field `i` of `rec`, already changed on
/// the frame of the compressed index page `mp` by `f`, to the compressed
/// image (`page_zip_write_blob_ptr`, logged as `MLOG_ZIP_WRITE_BLOB_PTR`).
fn write_zip_blob_ptr(
    mp: &mut MtrPage<'_>,
    index: &IndexDef,
    rec: usize,
    offsets: &RecOffsets,
    i: usize,
    f: impl FnOnce(&mut [u8]),
) -> Result<(), DbErr> {
    if mp.zip().is_none() {
        return Err(DbErr::Corruption);
    }
    mp.redo_zip(|page, zip, redo| {
        let zip = zip.expect("checked above");
        f(page);
        page_zip_write_blob_ptr(zip, page, rec, index, offsets, i, Some(redo));
    });
    Ok(())
}

/// `btr_cur_set_ownership_of_extern_field`: sets or clears the owner
/// flag of externally stored field `i` of `rec` (`MLOG_1BYTE`; on a
/// compressed page, `page_zip_write_blob_ptr`).
pub fn btr_cur_set_ownership_of_extern_field(
    mp: &mut MtrPage<'_>,
    index: &IndexDef,
    rec: usize,
    offsets: &RecOffsets,
    i: usize,
    own: bool,
) -> Result<(), DbErr> {
    let field_ref = btr_rec_field_ref_offset(rec, offsets, i)?;
    let byte = mp.bytes()[field_ref + BTR_EXTERN_LEN];
    let byte = if own {
        byte & !BTR_EXTERN_OWNER_FLAG
    } else {
        byte | BTR_EXTERN_OWNER_FLAG
    };
    if mp.zip().is_some() {
        write_zip_blob_ptr(mp, index, rec, offsets, i, |page| {
            page[field_ref + BTR_EXTERN_LEN] = byte;
        })
    } else {
        mp.write_u8(field_ref + BTR_EXTERN_LEN, byte);
        Ok(())
    }
}

/// `btr_cur_mark_extern_inherited_fields`: the externally stored fields
/// not in `update` no longer belong to this record (their ownership goes
/// to the updated version inserted elsewhere).
pub fn btr_cur_mark_extern_inherited_fields(
    mp: &mut MtrPage<'_>,
    index: &IndexDef,
    rec: usize,
    offsets: &RecOffsets,
    update: Option<&Upd>,
) -> Result<(), DbErr> {
    for i in 0..offsets.n_fields() {
        if offsets.nth_extern(i)
            && update.is_none_or(|u| u.field_by_field_no(i).is_none())
        {
            btr_cur_set_ownership_of_extern_field(
                mp, index, rec, offsets, i, false,
            )?;
        }
    }
    Ok(())
}

/// `btr_cur_mark_dtuple_inherited_extern`: marks the externally stored
/// fields of `entry` that `update` does not change as inherited, so that
/// a rollback does not free them.
pub fn btr_cur_mark_dtuple_inherited_extern(entry: &mut DTuple, update: &Upd) {
    for (i, f) in entry.fields.iter_mut().enumerate() {
        if f.ext && update.field_by_field_no(i).is_none() {
            let at = f.len - BTR_EXTERN_FIELD_REF_SIZE + BTR_EXTERN_LEN;
            f.data[at] |= BTR_EXTERN_INHERITED_FLAG;
        }
    }
}

/// `btr_cur_unmark_extern_fields`: the record owns all its externally
/// stored fields (a record that is not delete-marked always does).
pub fn btr_cur_unmark_extern_fields(
    mp: &mut MtrPage<'_>,
    index: &IndexDef,
    rec: usize,
    offsets: &RecOffsets,
) -> Result<(), DbErr> {
    for i in 0..offsets.n_fields() {
        if offsets.nth_extern(i) {
            btr_cur_set_ownership_of_extern_field(
                mp, index, rec, offsets, i, true,
            )?;
        }
    }
    Ok(())
}

/// `btr_cur_unmark_dtuple_extern_fields`.
pub fn btr_cur_unmark_dtuple_extern_fields(entry: &mut DTuple) {
    for f in entry.fields.iter_mut().filter(|f| f.ext) {
        let at = f.len - BTR_EXTERN_FIELD_REF_SIZE + BTR_EXTERN_LEN;
        f.data[at] &= !BTR_EXTERN_OWNER_FLAG;
    }
}

/// `btr_push_update_extern_fields`: flags the fields of `tuple` that the
/// update stores externally, restoring their original local part.
/// Returns the number of newly flagged fields.
pub fn btr_push_update_extern_fields(
    tuple: &mut DTuple,
    update: &Upd,
) -> Result<usize, DbErr> {
    let mut n_pushed = 0;
    for uf in update.fields.iter().filter(|uf| uf.new_val.ext) {
        let field = &mut tuple.fields[uf.field_no];
        if !field.ext {
            field.ext = true;
            n_pushed += 1;
        }
        match uf.orig_len {
            0 => {}
            BTR_EXTERN_FIELD_REF_SIZE => {
                // Only the BLOB pointer was stored locally.
                let start = field.len - BTR_EXTERN_FIELD_REF_SIZE;
                field.data = field.data[start..field.len].to_vec();
                field.len = BTR_EXTERN_FIELD_REF_SIZE;
            }
            orig_len => {
                if orig_len < BTR_EXTERN_FIELD_REF_SIZE
                    || field.len < BTR_EXTERN_FIELD_REF_SIZE
                {
                    return Err(DbErr::Corruption);
                }
                // The original local prefix followed by the BLOB pointer.
                let mut buf = field.data
                    [..orig_len - BTR_EXTERN_FIELD_REF_SIZE]
                    .to_vec();
                buf.extend_from_slice(
                    &field.data
                        [field.len - BTR_EXTERN_FIELD_REF_SIZE..field.len],
                );
                field.data = buf;
                field.len = orig_len;
            }
        }
    }
    Ok(n_pushed)
}

/// `dtuple_convert_big_rec`: moves the longest variable-length fields of
/// a clustered index `entry` to a big record vector, leaving a local
/// prefix and a zeroed field reference, until the record fits on a page.
/// `None` if that is not possible (or the index is not clustered).
pub fn dtuple_convert_big_rec(
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: &mut usize,
) -> Result<Option<BigRec>, DbErr> {
    dtuple_convert_big_rec_zip(index, entry, n_ext, 0)
}

/// `page_rec_needs_ext` for a leaf record of `index` with `rec_size` bytes on
/// a page of `zip_size` (0: uncompressed): whether it must store some fields
/// externally.
pub(crate) fn rec_needs_ext(
    index: &IndexDef,
    rec_size: usize,
    zip_size: usize,
) -> bool {
    page_zip_rec_needs_ext(rec_size, index.comp, index.n_fields(), zip_size)
        || index.has_prefix_pages() && rec_size > PREFIX_MAX_REC_SIZE
}

/// `dtuple_convert_big_rec` for a table whose compressed page size is
/// `zip_size` (`dict_table_zip_size`; 0 if not compressed): on compressed
/// pages a record must also fit on an empty compressed leaf page
/// ([`rec_needs_ext`]).
pub fn dtuple_convert_big_rec_zip(
    index: &IndexDef,
    entry: &mut DTuple,
    n_ext: &mut usize,
    zip_size: usize,
) -> Result<Option<BigRec>, DbErr> {
    if !index.is_clust() {
        return Ok(None);
    }
    let local_len = if index.format_zip {
        BTR_EXTERN_FIELD_REF_SIZE
    } else {
        BTR_EXTERN_FIELD_REF_SIZE + REC_MAX_INDEX_COL_LEN
    };
    let saved = entry.clone();
    let saved_n_ext = *n_ext;
    let mut fields = vec![];
    while rec_needs_ext(
        index,
        rec_get_converted_size(index, entry, *n_ext)?,
        zip_size,
    ) {
        let mut longest = 0;
        let mut longest_i = None;
        let end = entry.fields.len() - usize::from(index.restore);
        for i in index.n_unique_in_tree()..end {
            let f = &entry.fields[i];
            let ifield = index.field(i);
            if ifield.fixed_len != 0
                || f.len == UNIV_SQL_NULL
                || f.ext
                || f.len <= local_len
                || f.len <= BTR_EXTERN_FIELD_REF_SIZE * 2
            {
                continue;
            }
            let savings = f.len - local_len;
            if longest >= savings {
                continue;
            }
            longest = savings;
            longest_i = Some(i);
        }
        let Some(i) = longest_i else {
            // Cannot shorten more.
            *entry = saved;
            *n_ext = saved_n_ext;
            return Ok(None);
        };
        let f = &mut entry.fields[i];
        let local_prefix_len = local_len - BTR_EXTERN_FIELD_REF_SIZE;
        fields.push(BigRecField {
            field_no: i,
            len: f.len - local_prefix_len,
            data: f.data[local_prefix_len..f.len].to_vec(),
        });
        let mut data = f.data[..local_prefix_len].to_vec();
        data.resize(local_len, 0);
        f.data = data;
        f.len = local_len;
        f.ext = true;
        *n_ext += 1;
    }
    Ok(Some(BigRec { n_fields: fields.len(), fields }))
}

/// `dtuple_convert_back_big_rec`: puts the fields of `vector` back into
/// `entry`.
pub fn dtuple_convert_back_big_rec(entry: &mut DTuple, vector: BigRec) {
    for b in vector.fields {
        let f = &mut entry.fields[b.field_no];
        debug_assert!(f.ext);
        let local_len = f.len - BTR_EXTERN_FIELD_REF_SIZE;
        let mut data = f.data[..local_len].to_vec();
        data.extend_from_slice(&b.data);
        f.len = data.len();
        f.data = data;
        f.ext = false;
    }
}

const LOG_BLOCK_FRAME: u64 = (LOG_BLOCK_HDR_SIZE + LOG_BLOCK_TRL_SIZE) as u64;
const LOG_BLOCK_DATA: u64 = LOG_BLOCK_SIZE as u64 - LOG_BLOCK_FRAME;

/// The log of a BLOB page besides its data: the allocation, the page headers,
/// and the reference in the record. That is about 100 bytes, and more if a
/// new extent is needed.
const BLOB_PAGE_LOG: u64 = 256;

/// The most log that [`btr_store_big_rec_extern_fields`] writes for a value
/// of these bytes, if the log has room for `max` bytes. The pages of the
/// record stay latched until all of it is written, so no checkpoint can
/// make room meanwhile.
///
/// In a compressed tablespace it depends on how well the value compresses.
/// That is only tried out if the value may be too large otherwise.
pub fn btr_blob_log_size(data: &[u8], zip_size: usize, max: u64) -> u64 {
    let log_of = |stored: usize, per_page: usize| {
        let pages = stored.div_ceil(per_page) as u64;
        let bytes = stored as u64 + pages * BLOB_PAGE_LOG;
        // Each log block has a header and a trailer.
        bytes + bytes.div_ceil(LOG_BLOCK_DATA) * LOG_BLOCK_FRAME
    };
    if zip_size == 0 {
        return log_of(data.len(), BLOB_PART_MAX);
    }
    // A page is logged as a whole.
    let per_page = zip_size - FIL_PAGE_DATA;
    let log_of =
        |stored: usize| log_of(stored.next_multiple_of(per_page), per_page);
    // zlib stores what it can't compress, with a few bytes for each block.
    let size = log_of(data.len() + data.len() / 512 + 64);
    if size <= max {
        return size;
    }
    let mut stream = zblob_deflate_stream();
    let mut page = vec![0; per_page];
    while stream
        .deflate(&data[stream.total_in()..], &mut page, Z_FINISH)
        .status
        == Z_OK
    {}
    log_of(stream.total_out())
}

/// Lets the next mini-transaction of `io` reserve room in the log for all of
/// `big_rec` ([`BtrIo::need_room_for_values`]).
pub fn need_room_for<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    big_rec: &BigRec,
) -> Result<(), DbErr> {
    let zip_size = io.space_zip_size(index.space)?;
    let max = io.max_log_of_values();
    let sizes = big_rec
        .fields
        .iter()
        .map(|f| btr_blob_log_size(&f.data[..f.len], zip_size, max));
    let bytes = sizes.sum();
    io.need_room_for_values(bytes);
    Ok(())
}

/// Allocates a BLOB page, but keeps the free extents back that rollback and
/// purge may need. 1.0.6 takes the last free page, and then can't roll back
/// the insert that failed.
async fn alloc_blob_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    hint: PageNo,
) -> Result<PageId, DbErr> {
    let space = index.space;
    if let Some(segs) = index.segs.get() {
        fsp_note_segments(io, space, &[segs.leaf], hint, 1).await?;
    }
    let (ok, n) =
        fsp_reserve_free_extents(io, space, 1, AllocType::Normal).await?;
    if !ok {
        return Err(DbErr::OutOfFileSpace);
    }
    let page = btr_page_alloc(io, index, hint, Direction::FspNoDir, 0).await;
    io.release_free_extents(space, n);
    page?.ok_or(DbErr::OutOfFileSpace)
}

/// `btr_store_big_rec_extern_fields`: writes the fields of `big_rec` to
/// BLOB pages allocated from the leaf segment and their references into
/// the record `rec` of `rec_page` (whose extern flags are already set).
/// The tree and `rec_page` must be X-latched. In a compressed tablespace
/// the fields go to compressed BLOB pages (module docs) and `rec_page`
/// must be a compressed index page (its image is updated too).
///
/// Each page is written, linked and counted in the reference in a
/// mini-transaction of its own, because the log of one must fit in half
/// of the log buffer. The latches the caller holds are kept, so nobody
/// sees the pages in between, but the caller's changes are committed with
/// the first page. After a crash, the reference leads to every page that
/// was allocated, and rollback frees them.
///
/// The caller has asked for room in the log ([`need_room_for`]) before it
/// latched the page.
pub async fn btr_store_big_rec_extern_fields<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    big_rec: &BigRec,
) -> Result<(), DbErr> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    debug_assert_eq!(io.page_latch(rec_page), Some(PageLatch::X));
    if !index.is_clust() {
        return Err(DbErr::Corruption);
    }
    let zip_size = io.space_zip_size(rec_page.space_id)?;
    if zip_size != 0 {
        return btr_store_big_rec_extern_fields_zip(
            io, index, rec_page, rec, offsets, big_rec, zip_size,
        )
        .await;
    }
    let space_id = rec_page.space_id;
    let savepoint = io.savepoint();
    for field in &big_rec.fields {
        let field_ref =
            btr_rec_field_ref_offset(rec, offsets, field.field_no)?;
        let mut extern_len = field.len;
        if extern_len == 0 {
            return Err(DbErr::Corruption);
        }
        let mut prev_page_no = FILL_NULL;
        while extern_len > 0 {
            let hint = if prev_page_no == FILL_NULL {
                rec_page.page_no + 1
            } else {
                prev_page_no + 1
            };
            let page = alloc_blob_page(io, index, hint).await?;
            if prev_page_no != FILL_NULL {
                let prev = PageId { space_id, page_no: prev_page_no };
                io.latch_page(prev, PageLatch::X).await?;
                frame_mut(io, prev).await?.write_u32(
                    FIL_PAGE_DATA + BTR_BLOB_HDR_NEXT_PAGE_NO,
                    page.page_no,
                );
            }
            let store_len = extern_len.min(BLOB_PART_MAX);
            let start = field.len - extern_len;
            {
                let mut p = frame_mut(io, page).await?;
                set!(p, FilHeader, page_type, FIL_PAGE_TYPE_BLOB);
                p.write_bytes(
                    FIL_PAGE_DATA + BTR_BLOB_HDR_SIZE,
                    &field.data[start..start + store_len],
                );
                p.write_u32(
                    FIL_PAGE_DATA + BTR_BLOB_HDR_PART_LEN,
                    store_len as u32,
                );
                p.write_u32(
                    FIL_PAGE_DATA + BTR_BLOB_HDR_NEXT_PAGE_NO,
                    FILL_NULL,
                );
            }
            extern_len -= store_len;
            let mut rp = frame_mut(io, rec_page).await?;
            rp.write_u32(field_ref + BTR_EXTERN_LEN, 0);
            rp.write_u32(
                field_ref + BTR_EXTERN_LEN + 4,
                (field.len - extern_len) as u32,
            );
            if prev_page_no == FILL_NULL {
                rp.write_u32(field_ref + BTR_EXTERN_SPACE_ID, space_id);
                rp.write_u32(field_ref + BTR_EXTERN_PAGE_NO, page.page_no);
                rp.write_u32(
                    field_ref + BTR_EXTERN_OFFSET,
                    FIL_PAGE_DATA as u32,
                );
            }
            prev_page_no = page.page_no;
            io.commit_to_savepoint(savepoint).await?;
        }
    }
    Ok(())
}

/// The compressed branch of `btr_store_big_rec_extern_fields` (module
/// docs): one deflate stream per field, written with `Z_FINISH` into
/// `zip_size - FIL_PAGE_DATA` bytes of each page in turn.
async fn btr_store_big_rec_extern_fields_zip<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    big_rec: &BigRec,
    zip_size: usize,
) -> Result<(), DbErr> {
    let space_id = rec_page.space_id;
    if frame_mut(io, rec_page).await?.zip().is_none() {
        return Err(DbErr::Corruption);
    }
    let savepoint = io.savepoint();
    for field in &big_rec.fields {
        let field_ref =
            btr_rec_field_ref_offset(rec, offsets, field.field_no)?;
        if field.len == 0 || field.data.len() < field.len {
            return Err(DbErr::Corruption);
        }
        let data = &field.data[..field.len];
        // deflateReset of the stream 1.0.6 initializes once per call: a
        // fresh stream is in the same state.
        let mut stream = zblob_deflate_stream();
        let mut prev_page_no = FILL_NULL;
        loop {
            let hint = if prev_page_no == FILL_NULL {
                rec_page.page_no + 1
            } else {
                prev_page_no + 1
            };
            let page = alloc_blob_page(io, index, hint).await?;
            if prev_page_no != FILL_NULL {
                let prev = PageId { space_id, page_no: prev_page_no };
                io.latch_page(prev, PageLatch::X).await?;
                let mut p = frame_mut(io, prev).await?;
                set!(p, FilHeader, next, page.page_no);
                let (f, z) = p.split_zip();
                let z = z.ok_or(DbErr::Corruption)?;
                z.data[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]
                    .copy_from_slice(&f[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]);
            }
            let status = {
                let mut p = frame_mut(io, page).await?;
                if p.zip_size() != zip_size {
                    return Err(DbErr::Corruption);
                }
                zblob_write_page(
                    &mut p,
                    &mut stream,
                    data,
                    if prev_page_no == FILL_NULL {
                        FIL_PAGE_TYPE_ZBLOB
                    } else {
                        FIL_PAGE_TYPE_ZBLOB2
                    },
                    space_id,
                    rec_page.page_no,
                )?
            };
            if status == Z_STREAM_END || prev_page_no == FILL_NULL {
                // The reference: complete at the end of the stream; after
                // the first page, the first page and a zero length.
                let total_in = stream.total_in() as u32;
                let first = prev_page_no == FILL_NULL;
                let mut rp = frame_mut(io, rec_page).await?;
                write_zip_blob_ptr(
                    &mut rp,
                    index,
                    rec,
                    offsets,
                    field.field_no,
                    |b| {
                        let len = field_ref + BTR_EXTERN_LEN;
                        b[len..len + 8].fill(0);
                        if status == Z_STREAM_END {
                            b[len + 4..len + 8]
                                .copy_from_slice(&total_in.to_be_bytes());
                        }
                        if first {
                            set_be32(
                                b,
                                field_ref + BTR_EXTERN_SPACE_ID,
                                space_id,
                            );
                            set_be32(
                                b,
                                field_ref + BTR_EXTERN_PAGE_NO,
                                page.page_no,
                            );
                            set_be32(
                                b,
                                field_ref + BTR_EXTERN_OFFSET,
                                FIL_PAGE_NEXT as u32,
                            );
                        }
                    },
                )?;
            }
            prev_page_no = page.page_no;
            io.commit_to_savepoint(savepoint).await?;
            if status == Z_STREAM_END {
                break;
            }
        }
    }
    Ok(())
}

/// One page of `btr_store_big_rec_extern_fields` for a compressed BLOB:
/// sets the type (`MLOG_2BYTES`), deflates the rest of `data` with
/// `Z_FINISH` into `FIL_PAGE_DATA..zip_size`, writes the next (`FIL_NULL`)
/// and previous (`FIL_NULL`) page pointers and the back pointer
/// (`space_id`, `rec_page_no`) at `FIL_PAGE_FILE_FLUSH_LSN` (`MLOG_4BYTES`
/// each), zero-fills the unused tail, logs `FIL_PAGE_FILE_FLUSH_LSN` to
/// the end of the page (`mlog_log_string`) and copies the page into the
/// compressed image. Returns the deflate status: `Z_STREAM_END` when the
/// stream ended on this page, `Z_OK` when the page is full.
///
/// `page` is the X-latched, freshly allocated page of a compressed space;
/// `stream` is the deflate stream of the field
/// ([`zblob_deflate_stream`]).
pub(crate) fn zblob_write_page(
    page: &mut MtrPage<'_>,
    stream: &mut Deflate,
    data: &[u8],
    page_type: u16,
    space_id: SpaceId,
    rec_page_no: PageNo,
) -> Result<c_int, DbErr> {
    let zip_size = page.zip_size();
    if zip_size == 0 {
        return Err(DbErr::Corruption);
    }
    // FIL_PAGE_TYPE is logged on its own before the other changes
    // (InnoDB Plugin 1.0.4 and later).
    set!(page, FilHeader, page_type, page_type);
    let step = {
        let (f, _) = page.split_zip();
        let consumed = stream.total_in();
        stream.deflate(
            &data[consumed..],
            &mut f[FIL_PAGE_DATA..zip_size],
            Z_FINISH,
        )
    };
    // ut_a(err == Z_OK || err == Z_STREAM_END);
    // ut_a(err == Z_STREAM_END || c_stream.avail_out == 0);
    let full = step.produced == zip_size - FIL_PAGE_DATA;
    if !(step.status == Z_STREAM_END || (step.status == Z_OK && full)) {
        tracing::error!(
            status = step.status,
            "deflate() of a compressed BLOB page failed"
        );
        return Err(DbErr::Error);
    }
    set!(page, FilHeader, next, FILL_NULL);
    set!(page, FilHeader, prev, FILL_NULL);
    // A back pointer to the record, for debugging (1.0.6 never reads it).
    page.write_u32(FIL_PAGE_FILE_FLUSH_LSN, space_id);
    page.write_u32(FIL_PAGE_FILE_FLUSH_LSN + 4, rec_page_no);
    let id = page.page_id();
    let logged = {
        let (f, z) = page.split_zip();
        f[FIL_PAGE_DATA + step.produced..zip_size].fill(0);
        let z = z.ok_or(DbErr::Corruption)?;
        // Copy the page to the compressed image: it is written from there.
        z.data.copy_from_slice(&f[..zip_size]);
        f[FIL_PAGE_FILE_FLUSH_LSN..zip_size].to_vec()
    };
    page.log_only(MlogRecord::new(
        MlogType::MLogWriteString,
        id.space_id,
        id.page_no,
        MlogBody::WriteString {
            offset: FIL_PAGE_FILE_FLUSH_LSN as u16,
            data: logged,
        },
    ));
    Ok(step.status)
}

/// The deflate stream of one compressed BLOB, as
/// `btr_store_big_rec_extern_fields` initializes it.
pub(crate) fn zblob_deflate_stream() -> Deflate {
    Deflate::with_params(ZBLOB_WINDOW_BITS, ZBLOB_MEM_LEVEL)
}

/// `btr_check_blob_fil_page_type`: the page `page_no` of `space_id` must
/// be that page and, but for tables in the old (Antelope) format whose
/// BLOB pages old versions of InnoDB did not type, an uncompressed BLOB
/// page. `read` tells reading from purging in the message.
fn btr_check_blob_fil_page_type(
    space_id: SpaceId,
    page_no: PageNo,
    p: &[u8],
    index: &IndexDef,
    read: bool,
) -> Result<(), DbErr> {
    let h = FilHeader::of(p);
    if h.space_id.get() != space_id || h.page_no.get() != page_no {
        return Err(DbErr::Corruption);
    }
    let type_ = h.page_type.get();
    if type_ != FIL_PAGE_TYPE_BLOB && index.format_zip {
        tracing::error!(
            "FIL_PAGE_TYPE={type_} on BLOB {} space {space_id} page \
             {page_no}",
            if read { "read" } else { "purge" }
        );
        return Err(DbErr::Corruption);
    }
    Ok(())
}

/// The next page of the BLOB chain from the BLOB page `p` (`page_no` of
/// `space_id`), checking the page type as
/// `btr_free_externally_stored_field` does: for a compressed tablespace
/// (`zip_size` != 0) a `ZBLOB` or `ZBLOB2` page and its `FIL_PAGE_NEXT`,
/// else (`btr_check_blob_fil_page_type`) the next page of its BLOB
/// header.
pub fn btr_blob_page_get_next(
    p: &[u8],
    zip_size: usize,
    space_id: SpaceId,
    page_no: PageNo,
    index: &IndexDef,
) -> Result<PageNo, DbErr> {
    if zip_size != 0 {
        let h = FilHeader::of(p);
        let type_ = h.page_type.get();
        if type_ != FIL_PAGE_TYPE_ZBLOB && type_ != FIL_PAGE_TYPE_ZBLOB2 {
            // 1.0.6: ut_error.
            tracing::error!(
                "FIL_PAGE_TYPE={type_} on compressed BLOB space {space_id} \
                 page {page_no}"
            );
            return Err(DbErr::Corruption);
        }
        return Ok(h.next.get());
    }
    btr_check_blob_fil_page_type(space_id, page_no, p, index, false)?;
    Ok(be32(p, FIL_PAGE_DATA + BTR_BLOB_HDR_NEXT_PAGE_NO))
}

/// The record whose field reference is being changed: its origin, its
/// offsets and the field number (the `rec`, `offsets`, `i` arguments of
/// `btr_free_externally_stored_field`), needed to update the reference on
/// a compressed page.
#[derive(Clone, Copy)]
pub struct ExternRec<'a> {
    /// The origin of the record on its page.
    pub rec: usize,
    /// `rec_get_offsets(rec, index)`.
    pub offsets: &'a RecOffsets,
    /// The field number of the reference.
    pub field_no: usize,
}

/// `btr_free_externally_stored_field`: frees the BLOB pages of the field
/// whose reference is at `field_ref` in `rec_page`, if the record owns
/// them (and, in a rollback, did not inherit them). The tree and
/// `rec_page` must be X-latched. On a compressed index page `rec` must
/// name the record (the reference is also updated in the compressed
/// image); the BLOB pages of a compressed tablespace are compressed BLOB
/// pages.
///
/// Each page is freed in a mini-transaction of its own, which also moves
/// the reference to the next page, as
/// [`btr_store_big_rec_extern_fields`] writes them.
pub async fn btr_free_externally_stored_field<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    field_ref: usize,
    rec: Option<ExternRec<'_>>,
    rb_ctx: RbCtx,
) -> Result<(), DbErr> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    {
        let p = frame(io, rec_page).await?;
        if p[field_ref..field_ref + BTR_EXTERN_FIELD_REF_SIZE]
            .iter()
            .all(|&b| b == 0)
        {
            // The BLOB of an uncommitted insert or update that was never
            // written, because of a crash or an error. 1.0.6 allows only
            // the crash, MySQL 5.5 every rollback.
            if rb_ctx == RbCtx::None {
                return Err(DbErr::Corruption);
            }
            return Ok(());
        }
    }
    let space_id =
        be32(frame(io, rec_page).await?, field_ref + BTR_EXTERN_SPACE_ID);
    let ext_zip_size = io.space_zip_size(space_id)?;
    let rec_zip = frame_mut(io, rec_page).await?.zip().is_some();
    if rec_zip && rec.is_none() {
        // 1.0.6 has no page_zip without rec: the reference would change
        // on the frame only.
        debug_assert!(false, "a reference on a compressed page without rec");
        return Err(DbErr::Error);
    }
    let savepoint = io.savepoint();
    loop {
        let (page_no, flags) = {
            let p = frame(io, rec_page).await?;
            (
                be32(p, field_ref + BTR_EXTERN_PAGE_NO),
                p[field_ref + BTR_EXTERN_LEN],
            )
        };
        if page_no == FILL_NULL
            || flags & BTR_EXTERN_OWNER_FLAG != 0
            || (matches!(rb_ctx, RbCtx::Normal | RbCtx::Recovery)
                && flags & BTR_EXTERN_INHERITED_FLAG != 0)
        {
            return Ok(());
        }
        let ext = PageId { space_id, page_no };
        io.latch_page(ext, PageLatch::X).await?;
        let next_page_no = {
            let p = frame(io, ext).await?;
            btr_blob_page_get_next(p, ext_zip_size, space_id, page_no, index)?
        };
        btr_page_free_low(io, index, ext, 0).await?;
        let mut rp = frame_mut(io, rec_page).await?;
        match rec {
            Some(r) if rec_zip => {
                write_zip_blob_ptr(
                    &mut rp,
                    index,
                    r.rec,
                    r.offsets,
                    r.field_no,
                    |b| {
                        set_be32(
                            b,
                            field_ref + BTR_EXTERN_PAGE_NO,
                            next_page_no,
                        );
                        set_be32(b, field_ref + BTR_EXTERN_LEN + 4, 0);
                    },
                )?;
            }
            _ => {
                rp.write_u32(field_ref + BTR_EXTERN_PAGE_NO, next_page_no);
                // Zero the length so that a half-freed BLOB is never read.
                rp.write_u32(field_ref + BTR_EXTERN_LEN + 4, 0);
            }
        }
        io.commit_to_savepoint(savepoint).await?;
        // As in `BtrPcur::move_to_next_page`: a value can have many pages.
        tokio::task::coop::consume_budget().await;
    }
}

/// `btr_rec_free_externally_stored_fields`: frees all externally stored
/// fields of a record.
pub async fn btr_rec_free_externally_stored_fields<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    rb_ctx: RbCtx,
) -> Result<(), DbErr> {
    for i in 0..offsets.n_fields() {
        if offsets.nth_extern(i) {
            let r = btr_rec_field_ref_offset(rec, offsets, i)?;
            let er = ExternRec { rec, offsets, field_no: i };
            btr_free_externally_stored_field(
                io,
                index,
                rec_page,
                r,
                Some(er),
                rb_ctx,
            )
            .await?;
        }
    }
    Ok(())
}

/// `btr_rec_free_updated_extern_fields`: frees the externally stored
/// fields of a record that `update` changes.
pub async fn btr_rec_free_updated_extern_fields<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    update: &Upd,
    rb_ctx: RbCtx,
) -> Result<(), DbErr> {
    for uf in &update.fields {
        if offsets.nth_extern(uf.field_no) {
            let r = btr_rec_field_ref_offset(rec, offsets, uf.field_no)?;
            let er = ExternRec { rec, offsets, field_no: uf.field_no };
            btr_free_externally_stored_field(
                io,
                index,
                rec_page,
                r,
                Some(er),
                rb_ctx,
            )
            .await?;
        }
    }
    Ok(())
}

/// `btr_copy_blob_prefix`: up to `len` bytes of the BLOB chain starting
/// at `page_no`, `offset`.
async fn btr_copy_blob_prefix<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    len: usize,
    space_id: SpaceId,
    mut page_no: PageNo,
    mut offset: usize,
) -> Result<Vec<u8>, DbErr> {
    let mut out = Vec::with_capacity(len);
    loop {
        let page = PageId { space_id, page_no };
        let held = io.page_latch(page).is_some();
        if !held {
            io.latch_page(page, PageLatch::S).await?;
        }
        let (part_len, copy_len, next) = {
            let p = frame(io, page).await?;
            btr_check_blob_fil_page_type(space_id, page_no, p, index, true)?;
            let part_len = be32(p, offset + BTR_BLOB_HDR_PART_LEN) as usize;
            let copy_len = part_len.min(len - out.len());
            let d = offset + BTR_BLOB_HDR_SIZE;
            if d + copy_len > UNIV_PAGE_SIZE {
                return Err(DbErr::Corruption);
            }
            out.extend_from_slice(&p[d..d + copy_len]);
            (part_len, copy_len, be32(p, offset + BTR_BLOB_HDR_NEXT_PAGE_NO))
        };
        if !held {
            io.release_page(page);
        }
        if next == FILL_NULL || copy_len != part_len {
            return Ok(out);
        }
        // As in `BtrPcur::move_to_next_page`: a value can have many pages.
        tokio::task::coop::consume_budget().await;
        page_no = next;
        offset = FIL_PAGE_DATA;
    }
}

/// `btr_copy_zblob_prefix`: inflates up to `len` bytes of the compressed
/// BLOB whose chain starts at `page_no` (reference offset `offset`, that
/// is `FIL_PAGE_NEXT`). As in 1.0.6, a page that has an unexpected type or
/// does not inflate ends the copy with a message: fewer bytes are returned.
/// 1.0.6 does the same if a page cannot be read. Here that is an error, or
/// the caller would take the short value for the whole one.
///
/// The pages are read from their frames, which hold the same bytes as
/// their compressed images (module docs).
async fn btr_copy_zblob_prefix<IO: BtrIo + ?Sized>(
    io: &mut IO,
    len: usize,
    zip_size: usize,
    space_id: SpaceId,
    mut page_no: PageNo,
    mut offset: usize,
) -> Result<Vec<u8>, DbErr> {
    let mut out = vec![0u8; len];
    let mut total_out = 0;
    let mut stream = Inflate::with_window_bits(ZBLOB_WINDOW_BITS);
    let mut page_type = FIL_PAGE_TYPE_ZBLOB;
    loop {
        let page = PageId { space_id, page_no };
        let held = io.page_latch(page).is_some();
        if !held {
            io.latch_page(page, PageLatch::S).await?;
        }
        let next_page_no = {
            let p = &frame(io, page).await?[..zip_size];
            zblob_inflate_page(
                &mut stream,
                p,
                page_type,
                offset,
                &mut out,
                &mut total_out,
                (space_id, page_no),
            )
        };
        if !held {
            io.release_page(page);
        }
        let Some(next) = next_page_no else { break };
        // As in `BtrPcur::move_to_next_page`: a value can have many pages.
        tokio::task::coop::consume_budget().await;
        // On the other pages the reference is the page header.
        page_no = next;
        offset = FIL_PAGE_NEXT;
        page_type = FIL_PAGE_TYPE_ZBLOB2;
    }
    out.truncate(total_out);
    Ok(out)
}

/// One page of `btr_copy_zblob_prefix`: inflates the stream on the
/// compressed BLOB page `p` (`zip_size` bytes) into `out[*total_out..]`.
/// Returns the next page to read, or `None` at the end of the BLOB, of
/// the output or on an error (reported as 1.0.6 does).
fn zblob_inflate_page(
    stream: &mut Inflate,
    p: &[u8],
    page_type: u16,
    offset: usize,
    out: &mut [u8],
    total_out: &mut usize,
    (space_id, page_no): (SpaceId, PageNo),
) -> Option<PageNo> {
    let zip_size = p.len();
    let type_ = FilHeader::of(p).page_type.get();
    if type_ != page_type {
        tracing::error!(
            "Unexpected type {type_} of compressed BLOB page {page_no} space \
             {space_id}"
        );
        return None;
    }
    if offset + 4 > zip_size {
        tracing::error!(
            "Bad offset {offset} of compressed BLOB page {page_no} space \
             {space_id}"
        );
        return None;
    }
    let next_page_no = be32(p, offset);
    // On the first page the stream does not follow the next page
    // pointer immediately: it starts at the page data.
    let start =
        if offset == FIL_PAGE_NEXT { FIL_PAGE_DATA } else { offset + 4 };
    let input = &p[start.min(zip_size)..];
    let step = stream.inflate(input, &mut out[*total_out..], Z_NO_FLUSH);
    *total_out += step.produced;
    let avail_in = input.len() - step.consumed;
    let inflate_error = |stream: &Inflate, err: c_int| {
        tracing::error!(
            "inflate() of compressed BLOB page {page_no} space {space_id} \
             returned {err} ({})",
            stream.msg().unwrap_or_default()
        );
    };
    match step.status {
        Z_OK => {
            if *total_out == out.len() {
                return None;
            }
        }
        Z_STREAM_END if next_page_no == FILL_NULL => return None,
        Z_BUF_ERROR => return None,
        err => {
            inflate_error(stream, err);
            return None;
        }
    }
    if next_page_no == FILL_NULL {
        if avail_in == 0 {
            tracing::error!(
                "unexpected end of compressed BLOB page {page_no} space \
                 {space_id}"
            );
        } else {
            let rest = &input[step.consumed..];
            let step = stream.inflate(rest, &mut out[*total_out..], Z_FINISH);
            *total_out += step.produced;
            if step.status != Z_STREAM_END && step.status != Z_BUF_ERROR {
                inflate_error(stream, step.status);
            }
        }
        return None;
    }
    Some(next_page_no)
}

/// `btr_copy_externally_stored_field_prefix_low`: up to `len` bytes of
/// the externally stored part of a column, from the BLOB chain at
/// `page_no`, `offset` of `space_id`: compressed BLOB pages if the space
/// is compressed.
async fn btr_copy_externally_stored_field_prefix_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    len: usize,
    space_id: SpaceId,
    page_no: PageNo,
    offset: usize,
) -> Result<Vec<u8>, DbErr> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let zip_size = io.space_zip_size(space_id)?;
    if zip_size != 0 {
        btr_copy_zblob_prefix(io, len, zip_size, space_id, page_no, offset)
            .await
    } else {
        btr_copy_blob_prefix(io, index, len, space_id, page_no, offset).await
    }
}

/// `btr_copy_externally_stored_field_prefix`: up to `len` bytes of an
/// externally stored field whose local part (with the reference) is
/// `data`. An empty result means the BLOB is being or has been freed.
pub async fn btr_copy_externally_stored_field_prefix<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    len: usize,
    data: &[u8],
) -> Result<Vec<u8>, DbErr> {
    if data.len() < BTR_EXTERN_FIELD_REF_SIZE {
        return Err(DbErr::Corruption);
    }
    let local_len = data.len() - BTR_EXTERN_FIELD_REF_SIZE;
    if local_len >= len {
        return Ok(data[..len].to_vec());
    }
    let r = &data[local_len..];
    if r.iter().all(|&b| b == 0) {
        return Err(DbErr::Corruption);
    }
    if be32(r, BTR_EXTERN_LEN + 4) == 0 {
        return Ok(Vec::new());
    }
    let mut out = data[..local_len].to_vec();
    let rest = btr_copy_externally_stored_field_prefix_low(
        io,
        index,
        len - local_len,
        be32(r, BTR_EXTERN_SPACE_ID),
        be32(r, BTR_EXTERN_PAGE_NO),
        be32(r, BTR_EXTERN_OFFSET) as usize,
    )
    .await?;
    out.extend_from_slice(&rest);
    Ok(out)
}

/// `btr_copy_externally_stored_field`: the whole field whose local part
/// (with the reference) is `data`.
pub async fn btr_copy_externally_stored_field<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    data: &[u8],
) -> Result<Vec<u8>, DbErr> {
    if data.len() < BTR_EXTERN_FIELD_REF_SIZE {
        return Err(DbErr::Corruption);
    }
    let local_len = data.len() - BTR_EXTERN_FIELD_REF_SIZE;
    let r = &data[local_len..];
    let extern_len = be32(r, BTR_EXTERN_LEN + 4) as usize;
    let mut out = data[..local_len].to_vec();
    let rest = btr_copy_externally_stored_field_prefix_low(
        io,
        index,
        extern_len,
        be32(r, BTR_EXTERN_SPACE_ID),
        be32(r, BTR_EXTERN_PAGE_NO),
        be32(r, BTR_EXTERN_OFFSET) as usize,
    )
    .await?;
    if rest.len() != extern_len {
        return Err(DbErr::Corruption);
    }
    out.extend_from_slice(&rest);
    Ok(out)
}

/// `btr_rec_copy_externally_stored_field`: field `no` of `rec` (in
/// `page`), with its externally stored part.
pub async fn btr_rec_copy_externally_stored_field<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    no: usize,
) -> Result<Vec<u8>, DbErr> {
    let data = {
        let (start, len) = offsets.nth_on_page(no)?;
        let len = len.ok_or(DbErr::Corruption)?;
        frame(io, page).await?[rec + start..rec + start + len].to_vec()
    };
    if !offsets.nth_extern(no) {
        return Ok(data);
    }
    // An externally stored field whose reference is all zero belongs to
    // a record of an uncommitted insert whose BLOB is not written yet.
    if data[data.len() - BTR_EXTERN_FIELD_REF_SIZE..].iter().all(|&b| b == 0) {
        return Err(DbErr::Corruption);
    }
    btr_copy_externally_stored_field(io, index, &data).await
}
