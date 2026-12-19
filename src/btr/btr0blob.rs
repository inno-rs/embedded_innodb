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
//! Compressed BLOB pages (`ROW_FORMAT=COMPRESSED`) are not supported.

use crate::{
    btr::{
        btr0btr::{btr_page_alloc, btr_page_free_low, frame, frame_mut},
        btr0io::{BtrIo, PageLatch},
        btr0upd::Upd,
    },
    data::data0types::{BigRec, BigRecField, DTuple},
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_DATA_END, FIL_PAGE_OFFSET, FIL_PAGE_SPACE_ID,
        FIL_PAGE_TYPE, FILL_NULL,
    },
    fsp::fsp0types::Direction,
    innodb::innodb0types::{
        DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE, UNIV_SQL_NULL,
    },
    page::{page0page::page_rec_needs_ext, page0types::PageWrite},
    rem::{
        rem0rec::{
            BTR_EXTERN_FIELD_REF_SIZE, RecOffsets, rec_get_converted_size,
        },
        rem0types::{IndexDef, REC_MAX_INDEX_COL_LEN},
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
    let (start, len) = offsets.nth(i);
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

/// `btr_cur_set_ownership_of_extern_field` (`MLOG_1BYTE`).
fn set_ownership(b: &mut impl PageWrite, field_ref: usize, own: bool) {
    let byte = b.as_ref()[field_ref + BTR_EXTERN_LEN];
    let byte = if own {
        byte & !BTR_EXTERN_OWNER_FLAG
    } else {
        byte | BTR_EXTERN_OWNER_FLAG
    };
    b.write_u8(field_ref + BTR_EXTERN_LEN, byte);
}

/// `btr_cur_mark_extern_inherited_fields`: the externally stored fields
/// not in `update` no longer belong to this record (their ownership goes
/// to the updated version inserted elsewhere).
pub fn btr_cur_mark_extern_inherited_fields(
    b: &mut impl PageWrite,
    rec: usize,
    offsets: &RecOffsets,
    update: Option<&Upd>,
) -> Result<(), DbErr> {
    for i in 0..offsets.n_fields() {
        if offsets.nth_extern(i)
            && update.is_none_or(|u| u.field_by_field_no(i).is_none())
        {
            let r = btr_rec_field_ref_offset(rec, offsets, i)?;
            set_ownership(b, r, false);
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
    b: &mut impl PageWrite,
    rec: usize,
    offsets: &RecOffsets,
) -> Result<(), DbErr> {
    for i in 0..offsets.n_fields() {
        if offsets.nth_extern(i) {
            let r = btr_rec_field_ref_offset(rec, offsets, i)?;
            set_ownership(b, r, true);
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
    while page_rec_needs_ext(
        rec_get_converted_size(index, entry, *n_ext)?,
        index.comp,
    ) {
        let mut longest = 0;
        let mut longest_i = None;
        for i in index.n_unique_in_tree()..entry.fields.len() {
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

/// `btr_store_big_rec_extern_fields`: writes the fields of `big_rec` to
/// BLOB pages allocated from the leaf segment and their references into
/// the record `rec` of `rec_page` (whose extern flags are already set).
/// The tree and `rec_page` must be X-latched.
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
    let space_id = rec_page.space_id;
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
            let Some(page) =
                btr_page_alloc(io, index, hint, Direction::FspNoDir, 0)
                    .await?
            else {
                return Err(DbErr::OutOfFileSpace);
            };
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
                p.write_u16(FIL_PAGE_TYPE, FIL_PAGE_TYPE_BLOB);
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
        }
    }
    Ok(())
}

/// `btr_check_blob_fil_page_type`.
fn btr_check_blob_fil_page_type(
    space_id: SpaceId,
    page_no: PageNo,
    p: &[u8],
    index: &IndexDef,
) -> Result<(), DbErr> {
    if be32(p, FIL_PAGE_SPACE_ID) != space_id
        || be32(p, FIL_PAGE_OFFSET) != page_no
    {
        return Err(DbErr::Corruption);
    }
    let type_ = u16::from_be_bytes([p[FIL_PAGE_TYPE], p[FIL_PAGE_TYPE + 1]]);
    // Old versions of InnoDB did not set the type of BLOB pages; 1.0.6
    // accepts that for tables in the old (Antelope) format.
    if type_ != FIL_PAGE_TYPE_BLOB && index.format_zip {
        tracing::error!(
            "FIL_PAGE_TYPE={type_} on BLOB space {space_id} page {page_no}"
        );
        return Err(DbErr::Corruption);
    }
    Ok(())
}

/// `btr_free_externally_stored_field`: frees the BLOB pages of the field
/// whose reference is at `field_ref` in `rec_page`, if the record owns
/// them (and, in a rollback, did not inherit them). The tree and
/// `rec_page` must be X-latched.
pub async fn btr_free_externally_stored_field<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    field_ref: usize,
    rb_ctx: RbCtx,
) -> Result<(), DbErr> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    {
        let p = frame(io, rec_page).await?;
        if p[field_ref..field_ref + BTR_EXTERN_FIELD_REF_SIZE]
            .iter()
            .all(|&b| b == 0)
        {
            // The BLOB of an uncommitted insert that was never written.
            if !matches!(rb_ctx, RbCtx::Recovery | RbCtx::RecoveryPurgeRec) {
                return Err(DbErr::Corruption);
            }
            return Ok(());
        }
    }
    let space_id =
        be32(frame(io, rec_page).await?, field_ref + BTR_EXTERN_SPACE_ID);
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
            btr_check_blob_fil_page_type(space_id, page_no, p, index)?;
            be32(p, FIL_PAGE_DATA + BTR_BLOB_HDR_NEXT_PAGE_NO)
        };
        btr_page_free_low(io, index, ext, 0).await?;
        let mut rp = frame_mut(io, rec_page).await?;
        rp.write_u32(field_ref + BTR_EXTERN_PAGE_NO, next_page_no);
        // Zero the length so that a half-freed BLOB is never read.
        rp.write_u32(field_ref + BTR_EXTERN_LEN + 4, 0);
        io.release_page(ext);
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
            btr_free_externally_stored_field(io, index, rec_page, r, rb_ctx)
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
            btr_free_externally_stored_field(io, index, rec_page, r, rb_ctx)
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
            btr_check_blob_fil_page_type(space_id, page_no, p, index)?;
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
        page_no = next;
        offset = FIL_PAGE_DATA;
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
    let rest = btr_copy_blob_prefix(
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
    let rest = btr_copy_blob_prefix(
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
        let (start, len) = offsets.nth(no);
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
