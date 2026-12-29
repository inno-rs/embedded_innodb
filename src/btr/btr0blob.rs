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

use std::{ffi::c_int, fmt};

use crate::{
    btr::{
        btr0btr::{btr_page_free_low, btr_segment_of, frame, frame_mut},
        btr0io::{BtrIo, PageLatch},
        btr0upd::Upd,
    },
    data::data0types::{BigRec, BigRecField, DTuple},
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_DATA_END, FIL_PAGE_FILE_FLUSH_LSN,
        FIL_PAGE_NEXT, FILL_NULL, FilHeader,
    },
    fsp::{
        fsp0ahead::ahead,
        fsp0fsp::{
            InodeRef, fseg_alloc_free_page_of, fsp_reserve_free_extents,
        },
        fsp0io::FspIo,
        fsp0types::{AllocType, Direction},
    },
    fut::fut0fut::waiting,
    innodb::innodb0types::{
        DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE, UNIV_SQL_NULL,
    },
    log::{
        log0recv::{MlogBody, MlogRecord},
        log0types::{LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE, LOG_BLOCK_TRL_SIZE},
    },
    mtr::{mtr0mtr::MtrPage, mtr0stop::Stop, mtr0types::MlogType},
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

/// Allocates a BLOB page, but keeps the free extents back that rollback and
/// purge may need. 1.0.6 takes the last free page, and then can't roll back
/// the insert that failed.
fn alloc_blob_page<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    inode: InodeRef,
    hint: PageNo,
) -> Result<PageNo, Stop> {
    let (ok, n) = fsp_reserve_free_extents(io, space, 1, AllocType::Normal)?;
    if !ok {
        return Err(DbErr::OutOfFileSpace.into());
    }
    let page_no =
        fseg_alloc_free_page_of(io, space, inode, hint, Direction::FspNoDir);
    io.release_free_extents(space, n);
    match page_no? {
        FILL_NULL => Err(DbErr::OutOfFileSpace.into()),
        page_no => Ok(page_no),
    }
}

/// How far the long values of a row have been stored
/// ([`btr_store_next_page`]).
pub struct BigStored {
    /// The value in [`BigRec::fields`] that is next.
    field: usize,
    /// Its last page so far.
    last: PageNo,
    /// The bytes on its pages, but in a compressed tablespace the stream knows.
    len: usize,
    stream: Deflate,
}

impl fmt::Debug for BigStored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let BigStored { field, last, len, .. } = self;
        write!(f, "BigStored({field}, {last}, {len})")
    }
}

impl BigStored {
    /// Nothing is stored yet.
    pub(crate) fn new() -> Self {
        Self::before(0)
    }

    /// The values before `field` are stored.
    fn before(field: usize) -> Self {
        // deflateReset of the stream 1.0.6 initializes once per call: a
        // fresh stream is in the same state.
        let stream = zblob_deflate_stream();
        BigStored { field, last: FILL_NULL, len: 0, stream }
    }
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
    let savepoint = io.savepoint();
    let mut at = BigStored::new();
    loop {
        let is_done = waiting(io, |io| {
            btr_store_next_page(
                io, index, rec_page, rec, offsets, big_rec, &mut at,
            )
        })
        .await?;
        io.commit_to_savepoint(savepoint).await?;
        if is_done {
            return Ok(());
        }
    }
}

/// Stores the next page of the long values `big_rec`, of which those up to `at`
/// are stored, and moves `at` on. The reference in the record then leads to
/// all pages, so a rollback finds them, also after a crash. Its length is 0
/// until the last page of the value is there, so that no reader takes a part
/// of it for the whole. Returns whether it was the last page of all.
///
/// The caller has latched `rec_page` exclusively. If this stops, it has changed
/// nothing, and `at` hasn't moved. The caller may release the page between two
/// calls, and find the record elsewhere.
pub(crate) fn btr_store_next_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    big_rec: &BigRec,
    at: &mut BigStored,
) -> Result<bool, Stop> {
    debug_assert_eq!(io.page_latch(rec_page), Some(PageLatch::X));
    let Some(field) = big_rec.fields.get(at.field) else { return Ok(true) };
    let is_stored = match io.space_zip_size(rec_page.space_id)? {
        0 => store_page(io, index, rec_page, rec, offsets, field, at)?,
        _ => store_page_zip(io, index, rec_page, rec, offsets, field, at)?,
    };
    if is_stored {
        *at = BigStored::before(at.field + 1);
    }
    Ok(at.field == big_rec.fields.len())
}

/// Allocates the next page of a value that is stored up to `at`, and latches
/// the page before it. After this, nothing stops.
fn next_blob_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    at: &BigStored,
) -> Result<PageId, Stop> {
    let space_id = rec_page.space_id;
    let hint = match at.last {
        FILL_NULL => rec_page.page_no + 1,
        last => {
            let last = PageId { space_id, page_no: last };
            io.try_latch(last, PageLatch::X)?;
            last.page_no + 1
        }
    };
    let inode = btr_segment_of(io, index, 0)?;
    let page_no = ahead!(io, alloc_blob_page(io, space_id, inode, hint))?;
    Ok(PageId { space_id, page_no })
}

/// Stores the next page of `field`, and what the reference in the record says
/// then. Returns whether it was the last one. If it stops, it has changed
/// nothing.
fn store_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    field: &BigRecField,
    at: &mut BigStored,
) -> Result<bool, Stop> {
    let space_id = rec_page.space_id;
    let field_ref = btr_rec_field_ref_offset(rec, offsets, field.field_no)?;
    if field.len == 0 {
        return Err(DbErr::Corruption.into());
    }
    let page = next_blob_page(io, index, rec_page, at)?;
    if at.last != FILL_NULL {
        let last = PageId { space_id, page_no: at.last };
        frame_mut(io, last)?.write_u32(
            FIL_PAGE_DATA + BTR_BLOB_HDR_NEXT_PAGE_NO,
            page.page_no,
        );
    }
    let store_len = (field.len - at.len).min(BLOB_PART_MAX);
    let mut p = frame_mut(io, page)?;
    set!(p, FilHeader, page_type, FIL_PAGE_TYPE_BLOB);
    p.write_bytes(
        FIL_PAGE_DATA + BTR_BLOB_HDR_SIZE,
        &field.data[at.len..at.len + store_len],
    );
    p.write_u32(FIL_PAGE_DATA + BTR_BLOB_HDR_PART_LEN, store_len as u32);
    p.write_u32(FIL_PAGE_DATA + BTR_BLOB_HDR_NEXT_PAGE_NO, FILL_NULL);
    at.len += store_len;
    let is_done = at.len == field.len;
    let is_first = at.last == FILL_NULL;
    at.last = page.page_no;
    let mut rp = frame_mut(io, rec_page)?;
    if is_first || is_done {
        // 1.0.6 writes how much is stored after each page, because nobody
        // sees the row in between.
        let len = if is_done { at.len as u32 } else { 0 };
        rp.write_u32(field_ref + BTR_EXTERN_LEN, 0);
        rp.write_u32(field_ref + BTR_EXTERN_LEN + 4, len);
    }
    if is_first {
        rp.write_u32(field_ref + BTR_EXTERN_SPACE_ID, space_id);
        rp.write_u32(field_ref + BTR_EXTERN_PAGE_NO, page.page_no);
        rp.write_u32(field_ref + BTR_EXTERN_OFFSET, FIL_PAGE_DATA as u32);
    }
    Ok(is_done)
}

/// [`store_page`] in a compressed tablespace (module docs): one deflate stream
/// per field, written with `Z_FINISH` into `zip_size - FIL_PAGE_DATA` bytes of
/// each page in turn.
fn store_page_zip<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    field: &BigRecField,
    at: &mut BigStored,
) -> Result<bool, Stop> {
    let space_id = rec_page.space_id;
    let field_ref = btr_rec_field_ref_offset(rec, offsets, field.field_no)?;
    let has_zip = frame_mut(io, rec_page)?.zip().is_some();
    if !has_zip || field.len == 0 || field.data.len() < field.len {
        return Err(DbErr::Corruption.into());
    }
    let page = next_blob_page(io, index, rec_page, at)?;
    let is_first = at.last == FILL_NULL;
    if !is_first {
        let last = PageId { space_id, page_no: at.last };
        let mut p = frame_mut(io, last)?;
        set!(p, FilHeader, next, page.page_no);
        let (f, z) = p.split_zip();
        let z = z.ok_or(DbErr::Corruption)?;
        z.data[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]
            .copy_from_slice(&f[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]);
    }
    let status = zblob_write_page(
        &mut frame_mut(io, page)?,
        &mut at.stream,
        &field.data[..field.len],
        if is_first { FIL_PAGE_TYPE_ZBLOB } else { FIL_PAGE_TYPE_ZBLOB2 },
        space_id,
        rec_page.page_no,
    )?;
    let is_done = status == Z_STREAM_END;
    if is_done || is_first {
        // The reference: complete at the end of the stream; after the first
        // page, the first page and a zero length.
        let total_in = at.stream.total_in() as u32;
        let mut rp = frame_mut(io, rec_page)?;
        write_zip_blob_ptr(
            &mut rp,
            index,
            rec,
            offsets,
            field.field_no,
            |b| {
                let len = field_ref + BTR_EXTERN_LEN;
                b[len..len + 8].fill(0);
                if is_done {
                    set_be32(b, len + 4, total_in);
                }
                if is_first {
                    set_be32(b, field_ref + BTR_EXTERN_SPACE_ID, space_id);
                    set_be32(b, field_ref + BTR_EXTERN_PAGE_NO, page.page_no);
                    set_be32(
                        b,
                        field_ref + BTR_EXTERN_OFFSET,
                        FIL_PAGE_NEXT as u32,
                    );
                }
            },
        )?;
    }
    at.last = page.page_no;
    Ok(is_done)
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
    let savepoint = io.savepoint();
    while waiting(io, |io| {
        free_page(io, index, rec_page, field_ref, rec, rb_ctx)
    })
    .await?
    {
        io.commit_to_savepoint(savepoint).await?;
        // As in `BtrPcur::move_to_next_page`: a value can have many pages.
        tokio::task::coop::consume_budget().await;
    }
    Ok(())
}

/// Frees the page `ext` of a long value, and returns the number of the next
/// one. The caller notes that in the reference. If it stops, it has changed
/// nothing.
pub(crate) fn free_value_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    ext: PageId,
) -> Result<PageNo, Stop> {
    let zip_size = io.space_zip_size(ext.space_id)?;
    io.try_latch(ext, PageLatch::X)?;
    let p = frame(io, ext)?;
    let next =
        btr_blob_page_get_next(p, zip_size, ext.space_id, ext.page_no, index)?;
    btr_page_free_low(io, index, ext, 0)?;
    Ok(next)
}

/// Frees the next page of the long values that a record owns, with `update` only
/// of those that it changes, and moves the reference on. Returns `false` if
/// nothing is left to free.
///
/// The caller has latched `rec_page` exclusively. If this stops, it has changed
/// nothing. The caller may release the page between two calls.
pub(crate) fn btr_rec_free_next_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    update: Option<&Upd>,
    rb_ctx: RbCtx,
) -> Result<bool, Stop> {
    debug_assert_eq!(io.page_latch(rec_page), Some(PageLatch::X));
    let is_changed = |i: usize| {
        update.is_none_or(|u| u.fields.iter().any(|f| f.field_no == i))
    };
    let fields = 0..offsets.n_fields();
    for i in fields.filter(|&i| offsets.nth_extern(i) && is_changed(i)) {
        let field_ref = btr_rec_field_ref_offset(rec, offsets, i)?;
        let er = ExternRec { rec, offsets, field_no: i };
        if free_page(io, index, rec_page, field_ref, Some(er), rb_ctx)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Frees the first page of the value at `field_ref`, and moves the reference
/// to the next one. Returns `false` if there is nothing to free. If it stops,
/// it has changed nothing.
fn free_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    field_ref: usize,
    rec: Option<ExternRec<'_>>,
    rb_ctx: RbCtx,
) -> Result<bool, Stop> {
    let p = frame(io, rec_page)?;
    if p[field_ref..field_ref + BTR_EXTERN_FIELD_REF_SIZE]
        .iter()
        .all(|&b| b == 0)
    {
        // The BLOB of an uncommitted insert or update that was never
        // written, because of a crash or an error. 1.0.6 allows only
        // the crash, MySQL 5.5 every rollback.
        if rb_ctx == RbCtx::None {
            return Err(DbErr::Corruption.into());
        }
        return Ok(false);
    }
    let space_id = be32(p, field_ref + BTR_EXTERN_SPACE_ID);
    let page_no = be32(p, field_ref + BTR_EXTERN_PAGE_NO);
    let flags = p[field_ref + BTR_EXTERN_LEN];
    let rec_zip = frame_mut(io, rec_page)?.zip().is_some();
    if rec_zip && rec.is_none() {
        // 1.0.6 has no page_zip without rec: the reference would change
        // on the frame only.
        debug_assert!(false, "a reference on a compressed page without rec");
        return Err(DbErr::Error.into());
    }
    if page_no == FILL_NULL
        || flags & BTR_EXTERN_OWNER_FLAG != 0
        || (matches!(rb_ctx, RbCtx::Normal | RbCtx::Recovery)
            && flags & BTR_EXTERN_INHERITED_FLAG != 0)
    {
        return Ok(false);
    }
    let next_page_no =
        free_value_page(io, index, PageId { space_id, page_no })?;
    let mut rp = frame_mut(io, rec_page)?;
    match rec {
        Some(r) if rec_zip => {
            write_zip_blob_ptr(
                &mut rp,
                index,
                r.rec,
                r.offsets,
                r.field_no,
                |b| {
                    set_be32(b, field_ref + BTR_EXTERN_PAGE_NO, next_page_no);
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
    Ok(true)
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
    free_all(io, index, rec_page, rec, offsets, None, rb_ctx).await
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
    free_all(io, index, rec_page, rec, offsets, Some(update), rb_ctx).await
}

/// Frees the long values of the record `rec` as the statements do before they
/// remove it, or change it with `update`.
#[cfg(test)]
pub(crate) async fn btr_free_values_before<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    cur: &crate::btr::btr0cur::BtrCur,
    update: Option<&Upd>,
) -> Result<(), DbErr> {
    let (page, rec) = (cur.page, cur.rec);
    let p = frame(io, page)?;
    let offsets = crate::page::page0key::page_rec_get_offsets(
        p,
        rec,
        index,
        usize::MAX,
    )?;
    if !offsets.any_extern() {
        return Ok(());
    }
    free_all(io, index, page, rec, &offsets, update, RbCtx::Normal).await
}

/// All that [`btr_rec_free_next_page`] finds, with a commit after each page.
async fn free_all<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    update: Option<&Upd>,
    rb_ctx: RbCtx,
) -> Result<(), DbErr> {
    let savepoint = io.savepoint();
    while waiting(io, |io| {
        btr_rec_free_next_page(
            io, index, rec_page, rec, offsets, update, rb_ctx,
        )
    })
    .await?
    {
        io.commit_to_savepoint(savepoint).await?;
        // As in `BtrPcur::move_to_next_page`: a value can have many pages.
        tokio::task::coop::consume_budget().await;
    }
    Ok(())
}

/// How many pages of a value one step copies at most.
const PAGES_PER_TURN: usize = 32;

/// `btr_copy_externally_stored_field` and its `_prefix`: the copy of a value
/// that is stored externally, or of its first bytes. It keeps its place between
/// steps, so it goes on after a [`Stop`]. The caller has to know then that the
/// value is still the same.
pub(crate) struct ValueCopy {
    /// The local part, and what has been copied from uncompressed pages.
    value: Vec<u8>,
    /// How many bytes of the external part the caller wants.
    len: usize,
    /// The next page, and the offset of the part on it. `None`: at the end.
    next: Option<(PageId, usize)>,
    zip: Option<ZblobCopy>,
}

/// What a [`ValueCopy`] needs for compressed pages.
struct ZblobCopy {
    stream: Inflate,
    page_type: u16,
    out: Vec<u8>,
    total_out: usize,
}

impl ValueCopy {
    /// The whole value whose local part (with the reference) is `data`.
    pub(crate) fn whole(data: &[u8]) -> Result<Self, DbErr> {
        let local_len = data
            .len()
            .checked_sub(BTR_EXTERN_FIELD_REF_SIZE)
            .ok_or(DbErr::Corruption)?;
        let len = be32(&data[local_len..], BTR_EXTERN_LEN + 4) as usize;
        Ok(Self::new(data, local_len, len))
    }

    /// Up to `len` bytes of it. Nothing if it is being or has been freed.
    fn prefix(data: &[u8], len: usize) -> Result<Self, DbErr> {
        let local_len = data
            .len()
            .checked_sub(BTR_EXTERN_FIELD_REF_SIZE)
            .ok_or(DbErr::Corruption)?;
        let r = &data[local_len..];
        if local_len >= len {
            return Ok(ValueCopy {
                value: data[..len].to_vec(),
                len: 0,
                next: None,
                zip: None,
            });
        }
        if r.iter().all(|&b| b == 0) {
            return Err(DbErr::Corruption);
        }
        if be32(r, BTR_EXTERN_LEN + 4) == 0 {
            return Ok(ValueCopy {
                value: Vec::new(),
                len: 0,
                next: None,
                zip: None,
            });
        }
        Ok(Self::new(data, local_len, len - local_len))
    }

    fn new(data: &[u8], local_len: usize, len: usize) -> Self {
        let r = &data[local_len..];
        let page = PageId {
            space_id: be32(r, BTR_EXTERN_SPACE_ID),
            page_no: be32(r, BTR_EXTERN_PAGE_NO),
        };
        let offset = be32(r, BTR_EXTERN_OFFSET) as usize;
        ValueCopy {
            value: data[..local_len].to_vec(),
            len,
            next: (len > 0).then_some((page, offset)),
            zip: None,
        }
    }

    /// Copies the pages that are in the pool, and returns the value once it has
    /// all. A value of [`Self::whole`] is shorter than its reference says if its
    /// chain ends too early: [`Self::is_whole`].
    pub(crate) fn go_on<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
    ) -> Result<(), Stop> {
        let mut n = 0;
        while let Some((page, offset)) = self.next {
            if n == PAGES_PER_TURN {
                return Err(Stop::Turn);
            }
            n += 1;
            let zip_size = io.space_zip_size(page.space_id)?;
            let held = io.page_latch(page).is_some();
            if !held {
                io.try_latch(page, PageLatch::S)?;
            }
            let p = io.held(page)?;
            let next = if zip_size == 0 {
                self.copy_page(p, page, offset, index)
            } else {
                Ok(self.inflate_page(&p[..zip_size], page, offset))
            };
            if !held {
                io.release_page(page);
            }
            self.next = next?;
        }
        if let Some(mut z) = self.zip.take() {
            z.out.truncate(z.total_out);
            self.len -= z.total_out;
            self.value.append(&mut z.out);
        }
        Ok(())
    }

    /// One page of `btr_copy_blob_prefix`.
    fn copy_page(
        &mut self,
        p: &[u8],
        page: PageId,
        offset: usize,
        index: &IndexDef,
    ) -> Result<Option<(PageId, usize)>, DbErr> {
        let PageId { space_id, page_no } = page;
        btr_check_blob_fil_page_type(space_id, page_no, p, index, true)?;
        let d = offset + BTR_BLOB_HDR_SIZE;
        if d > UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        let part_len = be32(p, offset + BTR_BLOB_HDR_PART_LEN) as usize;
        let copy_len = part_len.min(self.len);
        if d + copy_len > UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        self.value.extend_from_slice(&p[d..d + copy_len]);
        self.len -= copy_len;
        let page_no = be32(p, offset + BTR_BLOB_HDR_NEXT_PAGE_NO);
        let is_last = page_no == FILL_NULL || copy_len != part_len;
        let next = PageId { space_id, page_no };
        Ok((!is_last).then_some((next, FIL_PAGE_DATA)))
    }

    /// One page of `btr_copy_zblob_prefix`. As in 1.0.6, a page that has an
    /// unexpected type or does not inflate ends the copy with a message, so
    /// the value is shorter. 1.0.6 does the same if a page cannot be read. Here
    /// that is an error, or the caller would take the short value for the whole
    /// one.
    ///
    /// The pages are read from their frames, which hold the same bytes as
    /// their compressed images (module docs).
    fn inflate_page(
        &mut self,
        p: &[u8],
        page: PageId,
        offset: usize,
    ) -> Option<(PageId, usize)> {
        let len = self.len;
        let z = self.zip.get_or_insert_with(|| ZblobCopy {
            stream: Inflate::with_window_bits(ZBLOB_WINDOW_BITS),
            page_type: FIL_PAGE_TYPE_ZBLOB,
            out: vec![0u8; len],
            total_out: 0,
        });
        let next = zblob_inflate_page(
            &mut z.stream,
            p,
            z.page_type,
            offset,
            &mut z.out,
            &mut z.total_out,
            (page.space_id, page.page_no),
        )?;
        z.page_type = FIL_PAGE_TYPE_ZBLOB2;
        // On the other pages the reference is the page header.
        Some((PageId { page_no: next, ..page }, FIL_PAGE_NEXT))
    }

    /// Whether a copy that has ended has all the bytes that it was to get.
    pub(crate) fn is_whole(&self) -> bool {
        self.next.is_none() && self.len == 0
    }

    pub(crate) fn into_value(self) -> Vec<u8> {
        self.value
    }
}

/// Inflates the stream on the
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

/// `btr_copy_externally_stored_field_prefix`: up to `len` bytes of an
/// externally stored field whose local part (with the reference) is
/// `data`. An empty result means the BLOB is being or has been freed.
///
/// If it stops, the next call begins at the first page. So `len` has to be that
/// of a key: with more than [`PAGES_PER_TURN`] pages it would never end.
pub(crate) fn btr_try_copy_prefix<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    len: usize,
    data: &[u8],
) -> Result<Vec<u8>, Stop> {
    let mut copy = ValueCopy::prefix(data, len)?;
    copy.go_on(io, index)?;
    Ok(copy.into_value())
}

/// [`btr_try_copy_prefix`] for a caller that waits with its latches, and for a
/// `len` that needs many pages.
#[cfg(any(test, feature = "test-hooks"))]
pub async fn btr_copy_externally_stored_field_prefix<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    len: usize,
    data: &[u8],
) -> Result<Vec<u8>, DbErr> {
    let mut copy = ValueCopy::prefix(data, len)?;
    waiting(io, |io| copy.go_on(io, index)).await?;
    Ok(copy.into_value())
}

/// `btr_copy_externally_stored_field`: the whole field whose local part
/// (with the reference) is `data`, for a caller that waits with its latches.
pub async fn btr_copy_externally_stored_field<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    data: &[u8],
) -> Result<Vec<u8>, DbErr> {
    let mut copy = ValueCopy::whole(data)?;
    waiting(io, |io| copy.go_on(io, index)).await?;
    if !copy.is_whole() {
        return Err(DbErr::Corruption);
    }
    Ok(copy.into_value())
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
        frame(io, page)?[rec + start..rec + start + len].to_vec()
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
