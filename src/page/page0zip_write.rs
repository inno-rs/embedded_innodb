//! Keeping the compressed page in step with modifications of the
//! uncompressed page (`page/page0zip.c`): the modification log writers
//! (`page_zip_write_rec`, `page_zip_clear_rec`), the uncompressed columns
//! (`page_zip_write_blob_ptr`, `page_zip_write_node_ptr`,
//! `page_zip_write_trx_id_and_roll_ptr`), the dense directory
//! (`page_zip_rec_set_deleted`, `page_zip_rec_set_owned`,
//! `page_zip_dir_insert`, `page_zip_dir_delete`, `page_zip_dir_add_slot`)
//! and the redo records `MLOG_ZIP_*` (`page_zip_parse_*` and the
//! functions that apply a parsed body).
//!
//! In every function the change has already been made on the
//! uncompressed page `page`, as in 1.0.6.
//!
//! ref: page/page0zip.c.

use super::{
    page0zip::{
        PAGE_ZIP_DIR_SLOT_DEL, PAGE_ZIP_DIR_SLOT_MASK,
        PAGE_ZIP_DIR_SLOT_OWNED, PAGE_ZIP_DIR_SLOT_SIZE, PAGE_ZIP_START,
        PageZipDes, TRX_ROLL_LEN, page_zip_dir_find, page_zip_dir_find_free,
        page_zip_dir_find_low, page_zip_dir_get, page_zip_dir_user_size,
        page_zip_get_trailer_len, wr2,
    },
    page0zip_decompress::page_zip_decompress,
};
use crate::{
    fil::fil0types::{FIL_PAGE_NEXT, FIL_PAGE_PREV, FIL_PAGE_TYPE},
    innodb::innodb0types::UNIV_PAGE_SIZE,
    log::log0recv::{MlogBody, ParseError, recv_parse_log_rec_body},
    mtr::mtr0types::MlogType,
    page::{
        page0page::{
            PAGE_DATA, PAGE_HEAP_NO_USER_LOW, PAGE_N_RECS, PAGE_NEW_INFIMUM,
            page_dir_get_n_heap, page_get_n_recs, page_header_set_field,
            page_is_leaf,
        },
        page0types::PageRedo,
    },
    rem::{
        rem0rec::{
            BTR_EXTERN_FIELD_REF_SIZE, REC_N_NEW_EXTRA_BYTES,
            REC_NODE_PTR_SIZE, RecOffsets, rec_get_deleted_flag,
            rec_get_heap_no, rec_get_offsets,
        },
        rem0types::IndexDef,
    },
};

type PResult<T> = Result<T, ParseError>;

/// The `DB_TRX_ID` position of a clustered index.
fn trx_id_col(index: &IndexDef) -> usize {
    super::page0zip::trx_id_col(index)
}

/// `rec_get_n_extern_new(rec, index, n)`: the externally stored columns
/// among the first `n` fields (`usize::MAX`: all) of the leaf record
/// `rec`. As in 1.0.6 the first field is always scanned.
fn rec_get_n_extern_new(
    page: &[u8],
    rec: usize,
    index: &IndexDef,
    n: usize,
) -> usize {
    let n = n.clamp(1, index.n_fields());
    let offsets = rec_get_offsets(page, rec, index, n)
        .expect("rec_get_n_extern_new: bad record");
    (0..offsets.n_fields()).filter(|&i| offsets.nth_extern(i)).count()
}

/// `page_zip_get_n_prev_extern`: the externally stored columns of the
/// existing records with a smaller heap number than `rec`.
fn page_zip_get_n_prev_extern(
    page_zip: &PageZipDes,
    page: &[u8],
    rec: usize,
    index: &IndexDef,
) -> usize {
    debug_assert!(page_is_leaf(page) && index.is_clust());
    let heap_no = rec_get_heap_no(page, rec, true);
    debug_assert!(heap_no >= PAGE_HEAP_NO_USER_LOW);
    let mut left = heap_no - PAGE_HEAP_NO_USER_LOW;
    if left == 0 {
        return 0;
    }
    let mut n_ext = 0;
    for i in 0..page_get_n_recs(&page_zip.data) {
        let r = page_zip_dir_get(page_zip, i) & PAGE_ZIP_DIR_SLOT_MASK;
        if rec_get_heap_no(page, r, true) < heap_no {
            n_ext += rec_get_n_extern_new(page, r, index, usize::MAX);
            left -= 1;
            if left == 0 {
                break;
            }
        }
    }
    n_ext
}

/// The end of the uncompressed columns (`storage`): the start of the
/// dense directory, for `n_heap` of the uncompressed page.
fn storage_end(page_zip: &PageZipDes, page: &[u8]) -> usize {
    page_zip.size()
        - (page_dir_get_n_heap(page) - PAGE_HEAP_NO_USER_LOW)
            * PAGE_ZIP_DIR_SLOT_SIZE
}

/// `memcpy(page_zip->data + dst, page + src, len)`.
fn put(
    page_zip: &mut PageZipDes,
    dst: usize,
    page: &[u8],
    src: usize,
    len: usize,
) {
    page_zip.data[dst..dst + len].copy_from_slice(&page[src..src + len]);
}

/// `page_zip_write_rec_ext`: the data bytes of a record with externally
/// stored columns, appended to the modification log at `data`; returns
/// the new end of the log.
#[allow(clippy::too_many_arguments)]
fn page_zip_write_rec_ext(
    page_zip: &mut PageZipDes,
    page: &[u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
    create: bool,
    trx_id_col: usize,
    heap_no: usize,
    storage: usize,
    mut data: usize,
) -> usize {
    let mut start = rec;
    let n_ext = offsets.n_extern();
    let mut externs = storage
        - TRX_ROLL_LEN * (page_dir_get_n_heap(page) - PAGE_HEAP_NO_USER_LOW);

    {
        let blob_no = page_zip_get_n_prev_extern(page_zip, page, rec, index);
        let ext_end =
            externs - page_zip.n_blobs as usize * BTR_EXTERN_FIELD_REF_SIZE;
        debug_assert!(blob_no <= page_zip.n_blobs as usize);
        externs -= blob_no * BTR_EXTERN_FIELD_REF_SIZE;
        if create {
            page_zip.n_blobs += n_ext as u16;
            page_zip.data.copy_within(
                ext_end..externs,
                ext_end - n_ext * BTR_EXTERN_FIELD_REF_SIZE,
            );
        }
        assert!(
            blob_no + n_ext <= page_zip.n_blobs as usize,
            "page_zip_write_rec_ext: n_blobs"
        );
    }

    let mut i = 0;
    while i < offsets.n_fields() {
        if i == trx_id_col {
            debug_assert!(
                !offsets.nth_extern(i) && !offsets.nth_extern(i + 1)
            );
            // Locate trx_id and roll_ptr.
            let src = rec + offsets.nth(i).0;
            // Log the preceding fields.
            put(page_zip, data, page, start, src - start);
            data += src - start;
            start = src + TRX_ROLL_LEN;
            // Store trx_id and roll_ptr.
            put(
                page_zip,
                storage - TRX_ROLL_LEN * (heap_no - 1),
                page,
                src,
                TRX_ROLL_LEN,
            );
            i += 1; // skip also roll_ptr
        } else if offsets.nth_extern(i) {
            let (off, len) = offsets.nth(i);
            let len = len.unwrap_or(0);
            debug_assert!(
                index.is_clust() && len >= BTR_EXTERN_FIELD_REF_SIZE
            );
            let src = rec + off + len - BTR_EXTERN_FIELD_REF_SIZE;
            put(page_zip, data, page, start, src - start);
            data += src - start;
            start = src + BTR_EXTERN_FIELD_REF_SIZE;
            // Store the BLOB pointer.
            externs -= BTR_EXTERN_FIELD_REF_SIZE;
            debug_assert!(data < externs);
            put(page_zip, externs, page, src, BTR_EXTERN_FIELD_REF_SIZE);
        }
        i += 1;
    }

    // Log the last bytes of the record.
    let len = offsets.data_size() - (start - rec);
    put(page_zip, data, page, start, len);
    data + len
}

/// `page_zip_write_rec`: appends the record `rec` (already written on
/// `page`, with `offsets`) to the modification log; `create` if it was
/// inserted (else updated). The uncompressed columns go to the trailer.
pub fn page_zip_write_rec(
    page_zip: &mut PageZipDes,
    page: &[u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
    create: bool,
) {
    debug_assert!(offsets.comp());
    let slot =
        page_zip_dir_find(page_zip, rec).expect("page_zip_write_rec: no slot");
    // Copy the delete mark.
    if rec_get_deleted_flag(page, rec, true) {
        page_zip.data[slot] |= (PAGE_ZIP_DIR_SLOT_DEL >> 8) as u8;
    } else {
        page_zip.data[slot] &= !((PAGE_ZIP_DIR_SLOT_DEL >> 8) as u8);
    }

    let heap_no = rec_get_heap_no(page, rec, true);
    debug_assert!(heap_no >= PAGE_HEAP_NO_USER_LOW);
    debug_assert!(heap_no < page_dir_get_n_heap(page));

    // Append to the modification log.
    let mut data = page_zip.m_end as usize;
    debug_assert_eq!(page_zip.data[data], 0);

    // Identify the record by its heap number - 1. 0 is reserved for the
    // end of the modification log.
    if heap_no > 64 {
        page_zip.data[data] = (0x80 | (heap_no - 1) >> 7) as u8;
        data += 1;
    }
    page_zip.data[data] = ((heap_no - 1) << 1) as u8;
    data += 1;

    // The extra bytes backwards, so that rec_get_offsets_reverse() can
    // compute the extra size in page_zip_apply_log().
    {
        let start = rec - offsets.extra_size();
        let mut b = rec - REC_N_NEW_EXTRA_BYTES;
        while b != start {
            b -= 1;
            page_zip.data[data] = page[b];
            data += 1;
        }
    }

    // The data bytes. The uncompressed bytes are stored separately.
    let storage = storage_end(page_zip, page);

    if page_is_leaf(page) {
        if index.is_clust() {
            let trx_id_col = trx_id_col(index);
            // trx_id, roll_ptr and the BTR_EXTERN_FIELD_REF of each BLOB
            // column are stored separately.
            if offsets.any_extern() {
                data = page_zip_write_rec_ext(
                    page_zip, page, rec, index, offsets, create, trx_id_col,
                    heap_no, storage, data,
                );
            } else {
                // Locate trx_id and roll_ptr.
                let src = rec + offsets.nth(trx_id_col).0;
                // Log the preceding fields.
                put(page_zip, data, page, rec, src - rec);
                data += src - rec;
                // Store trx_id and roll_ptr.
                put(
                    page_zip,
                    storage - TRX_ROLL_LEN * (heap_no - 1),
                    page,
                    src,
                    TRX_ROLL_LEN,
                );
                let src = src + TRX_ROLL_LEN;
                // Log the last bytes of the record.
                let len = offsets.data_size() - (src - rec);
                put(page_zip, data, page, src, len);
                data += len;
            }
        } else {
            // Leaf page of a secondary index: no externally stored
            // columns. Log the entire record.
            debug_assert!(!offsets.any_extern());
            let len = offsets.data_size();
            put(page_zip, data, page, rec, len);
            data += len;
        }
    } else {
        // A node pointer page: no externally stored columns.
        debug_assert!(!offsets.any_extern());
        // The data bytes, except node_ptr.
        let len = offsets.data_size() - REC_NODE_PTR_SIZE;
        put(page_zip, data, page, rec, len);
        data += len;
        // The node pointer goes to the uncompressed area.
        put(
            page_zip,
            storage - REC_NODE_PTR_SIZE * (heap_no - 1),
            page,
            rec + len,
            REC_NODE_PTR_SIZE,
        );
    }

    assert_eq!(page_zip.data[data], 0, "page_zip_write_rec: log overflow");
    debug_assert!(data < page_zip.size());
    page_zip.m_end = data as u16;
    page_zip.m_nonempty = true;
}

/// `page_zip_write_blob_ptr`: the BLOB pointer of field `n` of `rec`
/// (leaf page of a clustered index; already updated on `page`), logged
/// as `MLOG_ZIP_WRITE_BLOB_PTR` if `redo` is given.
pub fn page_zip_write_blob_ptr(
    page_zip: &mut PageZipDes,
    page: &[u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
    n: usize,
    redo: Option<&mut dyn PageRedo>,
) {
    debug_assert!(offsets.any_extern() && offsets.nth_extern(n));
    debug_assert!(page_is_leaf(page) && index.is_clust());

    let blob_no = page_zip_get_n_prev_extern(page_zip, page, rec, index)
        + rec_get_n_extern_new(page, rec, index, n);
    assert!(
        blob_no < page_zip.n_blobs as usize,
        "page_zip_write_blob_ptr: blob_no"
    );

    let externs = page_zip.size()
        - (page_dir_get_n_heap(page) - PAGE_HEAP_NO_USER_LOW)
            * (PAGE_ZIP_DIR_SLOT_SIZE + TRX_ROLL_LEN)
        - (blob_no + 1) * BTR_EXTERN_FIELD_REF_SIZE;
    let (off, len) = offsets.nth(n);
    let field = rec + off + len.unwrap_or(0) - BTR_EXTERN_FIELD_REF_SIZE;
    put(page_zip, externs, page, field, BTR_EXTERN_FIELD_REF_SIZE);

    if let Some(r) = redo
        && r.enabled()
    {
        let mut blob_ptr = [0u8; BTR_EXTERN_FIELD_REF_SIZE];
        blob_ptr.copy_from_slice(
            &page_zip.data[externs..externs + BTR_EXTERN_FIELD_REF_SIZE],
        );
        r.log(
            MlogType::MLogZipWriteBlobPtr,
            MlogBody::ZipWriteBlobPtr {
                offset: field as u16,
                z_offset: externs as u16,
                blob_ptr,
            },
        );
    }
}

/// `page_zip_write_node_ptr`: sets the child page number `ptr` of the
/// node pointer `rec` (data size `size`) on `page` and on the compressed
/// page, logged as `MLOG_ZIP_WRITE_NODE_PTR` if `redo` is given.
pub fn page_zip_write_node_ptr(
    page_zip: &mut PageZipDes,
    page: &mut [u8],
    rec: usize,
    size: usize,
    ptr: u32,
    redo: Option<&mut dyn PageRedo>,
) {
    debug_assert!(!page_is_leaf(page));
    let storage = storage_end(page_zip, page)
        - (rec_get_heap_no(page, rec, true) - 1) * REC_NODE_PTR_SIZE;
    let field = rec + size - REC_NODE_PTR_SIZE;
    debug_assert_eq!(
        page_zip.data[storage..storage + REC_NODE_PTR_SIZE],
        page[field..field + REC_NODE_PTR_SIZE]
    );
    page[field..field + REC_NODE_PTR_SIZE].copy_from_slice(&ptr.to_be_bytes());
    put(page_zip, storage, page, field, REC_NODE_PTR_SIZE);

    if let Some(r) = redo
        && r.enabled()
    {
        r.log(
            MlogType::MLogZipWriteNodePtr,
            MlogBody::ZipWriteNodePtr {
                offset: field as u16,
                z_offset: storage as u16,
                node_ptr: ptr.to_be_bytes(),
            },
        );
    }
}

/// `page_zip_write_trx_id_and_roll_ptr`: sets `DB_TRX_ID` (field
/// `trx_id_col`) and `DB_ROLL_PTR` of `rec` on a leaf page, on `page` and
/// on the compressed page. Not logged (the caller logs the update).
pub fn page_zip_write_trx_id_and_roll_ptr(
    page_zip: &mut PageZipDes,
    page: &mut [u8],
    rec: usize,
    offsets: &RecOffsets,
    trx_id_col: usize,
    trx_id: u64,
    roll_ptr: u64,
) {
    debug_assert!(page_is_leaf(page));
    let storage = storage_end(page_zip, page)
        - (rec_get_heap_no(page, rec, true) - 1) * TRX_ROLL_LEN;
    let field = rec + offsets.nth(trx_id_col).0;
    debug_assert_eq!(
        page_zip.data[storage..storage + TRX_ROLL_LEN],
        page[field..field + TRX_ROLL_LEN]
    );
    page[field..field + 6].copy_from_slice(&trx_id.to_be_bytes()[2..]);
    page[field + 6..field + TRX_ROLL_LEN]
        .copy_from_slice(&roll_ptr.to_be_bytes()[1..]);
    put(page_zip, storage, page, field, TRX_ROLL_LEN);
}

/// `page_zip_clear_rec`: clears the data of the deleted record `rec` on
/// `page` and its uncompressed columns, and logs the clearing in the
/// modification log, if there is room; otherwise (leaf page of a
/// clustered index) only clears its BLOB pointers on `page`.
pub fn page_zip_clear_rec(
    page_zip: &mut PageZipDes,
    page: &mut [u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
) {
    debug_assert!(page_zip_dir_find(page_zip, rec).is_none());
    debug_assert!(page_zip_dir_find_free(page_zip, rec).is_some());
    let heap_no = rec_get_heap_no(page, rec, true);
    debug_assert!(heap_no >= PAGE_HEAP_NO_USER_LOW);

    if page_zip.m_end as usize
        + 1
        + usize::from(heap_no > 64) // size of the log entry
        + page_zip_get_trailer_len(page_zip, index.is_clust())
        < page_zip.size()
    {
        // Clear only the data bytes: the allocator and the decompressor
        // depend on the extra bytes.
        page[rec..rec + offsets.data_size()].fill(0);

        let storage = storage_end(page_zip, page);
        if !page_is_leaf(page) {
            // Clear node_ptr on the compressed page.
            let s = storage - (heap_no - 1) * REC_NODE_PTR_SIZE;
            page_zip.data[s..s + REC_NODE_PTR_SIZE].fill(0);
        } else if index.is_clust() {
            // Clear trx_id and roll_ptr on the compressed page.
            let s = storage - (heap_no - 1) * TRX_ROLL_LEN;
            page_zip.data[s..s + TRX_ROLL_LEN].fill(0);
        }

        // Log that the data was zeroed out.
        let mut data = page_zip.m_end as usize;
        debug_assert_eq!(page_zip.data[data], 0);
        if heap_no > 64 {
            page_zip.data[data] = (0x80 | (heap_no - 1) >> 7) as u8;
            data += 1;
        }
        page_zip.data[data] = ((heap_no - 1) << 1 | 1) as u8;
        data += 1;
        debug_assert!(data < page_zip.size());
        page_zip.m_end = data as u16;
        page_zip.m_nonempty = true;
    } else if page_is_leaf(page) && index.is_clust() {
        // Do not clear the record: there is no room to log it. Clear the
        // BLOB pointers so that page_zip_validate() passes.
        if offsets.any_extern() {
            for i in (0..offsets.n_fields()).rev() {
                if offsets.nth_extern(i) {
                    let (off, len) = offsets.nth(i);
                    let end = rec + off + len.unwrap_or(0);
                    page[end - BTR_EXTERN_FIELD_REF_SIZE..end].fill(0);
                }
            }
        }
    }
}

/// `page_zip_rec_set_deleted`: the delete mark of `rec` (already written
/// on the uncompressed page) in the dense directory.
pub fn page_zip_rec_set_deleted(
    page_zip: &mut PageZipDes,
    rec: usize,
    flag: bool,
) {
    let slot = page_zip_dir_find(page_zip, rec)
        .expect("page_zip_rec_set_deleted: no slot");
    if flag {
        page_zip.data[slot] |= (PAGE_ZIP_DIR_SLOT_DEL >> 8) as u8;
    } else {
        page_zip.data[slot] &= !((PAGE_ZIP_DIR_SLOT_DEL >> 8) as u8);
    }
}

/// `page_zip_rec_set_owned`: the "owned" flag of `rec` (its n_owned is
/// already written on the uncompressed page) in the dense directory.
pub fn page_zip_rec_set_owned(
    page_zip: &mut PageZipDes,
    rec: usize,
    flag: bool,
) {
    let slot = page_zip_dir_find(page_zip, rec)
        .expect("page_zip_rec_set_owned: no slot");
    if flag {
        page_zip.data[slot] |= (PAGE_ZIP_DIR_SLOT_OWNED >> 8) as u8;
    } else {
        page_zip.data[slot] &= !((PAGE_ZIP_DIR_SLOT_OWNED >> 8) as u8);
    }
}

/// `page_zip_dir_insert`: the dense directory entry of the record `rec`
/// inserted after `prev_rec`, allocated from the free list record
/// `free_rec` or (`None`) from the heap. `PAGE_N_RECS` and, for a heap
/// allocation, `PAGE_N_HEAP` were already incremented on the compressed
/// page.
pub fn page_zip_dir_insert(
    page_zip: &mut PageZipDes,
    prev_rec: usize,
    free_rec: Option<usize>,
    rec: usize,
) {
    debug_assert_ne!(prev_rec, rec);
    let size = page_zip.size();
    let slot_rec = if prev_rec == PAGE_NEW_INFIMUM {
        // Use the first slot.
        size
    } else {
        let end = size;
        let mut start = end - page_zip_dir_user_size(page_zip);
        if free_rec.is_none() {
            // PAGE_N_RECS was already incremented in
            // page_cur_insert_rec_zip(), but the dense directory slot at
            // that position contains garbage. Skip it.
            start += PAGE_ZIP_DIR_SLOT_SIZE;
        }
        page_zip_dir_find_low(&page_zip.data, start, end, prev_rec)
            .expect("page_zip_dir_insert: prev_rec not found")
    };

    // The old n_dense (n_heap may have been incremented).
    let n_dense =
        page_dir_get_n_heap(&page_zip.data) - (PAGE_HEAP_NO_USER_LOW + 1);

    let slot_free = if let Some(free_rec) = free_rec {
        // The record was allocated from the free list. Shift the dense
        // directory only up to that slot. (n_dense is off by one here:
        // n_heap was not incremented.)
        page_zip_dir_find(page_zip, free_rec)
            .expect("page_zip_dir_insert: free_rec not found")
            + PAGE_ZIP_DIR_SLOT_SIZE
    } else {
        // Allocated from the heap: shift the entire dense directory.
        size - PAGE_ZIP_DIR_SLOT_SIZE * n_dense
    };

    // Shift the dense directory to allocate place for rec.
    page_zip
        .data
        .copy_within(slot_free..slot_rec, slot_free - PAGE_ZIP_DIR_SLOT_SIZE);

    // The entry of the inserted record; "owned" and "deleted" are 0.
    wr2(&mut page_zip.data, slot_rec - PAGE_ZIP_DIR_SLOT_SIZE, rec);
}

/// `page_zip_dir_delete`: moves the dense directory entry of the deleted
/// record `rec` (already unlinked on `page`; `free` is the previous head
/// of the free list) to the head of the free list, decrements
/// `PAGE_N_RECS` on both pages, shifts the BLOB pointers, and clears the
/// record ([`page_zip_clear_rec`]).
pub fn page_zip_dir_delete(
    page_zip: &mut PageZipDes,
    page: &mut [u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
    free: Option<usize>,
) {
    debug_assert!(offsets.comp());
    let slot_rec = page_zip_dir_find(page_zip, rec)
        .expect("page_zip_dir_delete: no slot");

    // This could not be done before page_zip_dir_find().
    let n_recs = page_get_n_recs(page) - 1;
    page_header_set_field(page, PAGE_N_RECS, n_recs);
    page_header_set_field(&mut page_zip.data, PAGE_N_RECS, n_recs);

    let size = page_zip.size();
    let slot_free = match free {
        None => {
            // Make the last slot the start of the free list.
            size - PAGE_ZIP_DIR_SLOT_SIZE
                * (page_dir_get_n_heap(&page_zip.data) - PAGE_HEAP_NO_USER_LOW)
        }
        Some(free) => {
            let s = page_zip_dir_find_free(page_zip, free)
                .expect("page_zip_dir_delete: free not found");
            assert!(s < slot_rec, "page_zip_dir_delete: slot order");
            // Grow the free list by one slot by moving the start.
            s + PAGE_ZIP_DIR_SLOT_SIZE
        }
    };

    if slot_rec > slot_free {
        page_zip.data.copy_within(
            slot_free..slot_rec,
            slot_free + PAGE_ZIP_DIR_SLOT_SIZE,
        );
    }

    // The entry of the deleted record; "owned" and "deleted" cleared.
    wr2(&mut page_zip.data, slot_free, rec);

    if page_is_leaf(page) && index.is_clust() {
        let n_ext = offsets.n_extern();
        if n_ext != 0 {
            // Shift and zero fill the array of BLOB pointers.
            let blob_no =
                page_zip_get_n_prev_extern(page_zip, page, rec, index);
            assert!(
                blob_no + n_ext <= page_zip.n_blobs as usize,
                "page_zip_dir_delete: n_blobs"
            );
            let externs = size
                - (page_dir_get_n_heap(page) - PAGE_HEAP_NO_USER_LOW)
                    * (PAGE_ZIP_DIR_SLOT_SIZE + TRX_ROLL_LEN);
            let ext_end = externs
                - page_zip.n_blobs as usize * BTR_EXTERN_FIELD_REF_SIZE;
            page_zip.n_blobs -= n_ext as u16;
            let n = (page_zip.n_blobs as usize - blob_no)
                * BTR_EXTERN_FIELD_REF_SIZE;
            page_zip.data.copy_within(
                ext_end..ext_end + n,
                ext_end + n_ext * BTR_EXTERN_FIELD_REF_SIZE,
            );
            page_zip.data
                [ext_end..ext_end + n_ext * BTR_EXTERN_FIELD_REF_SIZE]
                .fill(0);
        }
    } else {
        debug_assert!(!offsets.any_extern());
    }

    // The compression algorithm expects info_bits and n_owned to be 0
    // for deleted records.
    page[rec - REC_N_NEW_EXTRA_BYTES] = 0;

    page_zip_clear_rec(page_zip, page, rec, index, offsets);
}

/// `page_zip_dir_add_slot`: makes room for one more dense directory entry
/// (`PAGE_N_HEAP` was already incremented on the compressed page) by
/// moving the uncompressed columns and BLOB pointers.
pub fn page_zip_dir_add_slot(page_zip: &mut PageZipDes, is_clustered: bool) {
    // The old n_dense (n_heap has already been incremented).
    let n_dense =
        page_dir_get_n_heap(&page_zip.data) - (PAGE_HEAP_NO_USER_LOW + 1);
    let dir = page_zip.size() - PAGE_ZIP_DIR_SLOT_SIZE * n_dense;

    let stored = if !page_is_leaf(&page_zip.data) {
        debug_assert_eq!(page_zip.n_blobs, 0);
        dir - n_dense * REC_NODE_PTR_SIZE
    } else if is_clustered {
        // Move the BLOB pointer array backwards to make space for the
        // roll_ptr and trx_id columns and the dense directory slot.
        let stored = dir - n_dense * TRX_ROLL_LEN;
        let externs =
            stored - page_zip.n_blobs as usize * BTR_EXTERN_FIELD_REF_SIZE;
        page_zip.data.copy_within(
            externs..stored,
            externs - (PAGE_ZIP_DIR_SLOT_SIZE + TRX_ROLL_LEN),
        );
        stored
    } else {
        dir - page_zip.n_blobs as usize * BTR_EXTERN_FIELD_REF_SIZE
    };

    // Move the uncompressed area backwards to make space for one
    // directory slot.
    page_zip.data.copy_within(stored..dir, stored - PAGE_ZIP_DIR_SLOT_SIZE);
}

// ---------------------------------------------------------------------------
// Redo records.

/// The `MLOG_ZIP_WRITE_BLOB_PTR` and `MLOG_ZIP_WRITE_NODE_PTR` checks of
/// the record offsets (`recv_sys->found_corrupt_log`).
pub(crate) fn check_ptr_offsets(offset: u16, z_offset: u16) -> PResult<()> {
    if (offset as usize) < PAGE_ZIP_START
        || offset as usize >= UNIV_PAGE_SIZE
        || z_offset as usize >= UNIV_PAGE_SIZE
    {
        return Err(ParseError::Corrupt("zip ptr: offset"));
    }
    Ok(())
}

/// Applies a parsed `MLOG_ZIP_WRITE_BLOB_PTR` body to `page` and
/// `page_zip` (the part of `page_zip_parse_write_blob_ptr` after
/// parsing).
pub fn page_zip_apply_write_blob_ptr(
    page: &mut [u8],
    page_zip: &mut PageZipDes,
    offset: u16,
    z_offset: u16,
    blob_ptr: &[u8; BTR_EXTERN_FIELD_REF_SIZE],
) -> PResult<()> {
    check_ptr_offsets(offset, z_offset)?;
    let (o, z) = (offset as usize, z_offset as usize);
    if !page_is_leaf(page)
        || o + BTR_EXTERN_FIELD_REF_SIZE > page.len()
        || z + BTR_EXTERN_FIELD_REF_SIZE > page_zip.size()
    {
        return Err(ParseError::Corrupt("zip blob ptr"));
    }
    page[o..o + BTR_EXTERN_FIELD_REF_SIZE].copy_from_slice(blob_ptr);
    page_zip.data[z..z + BTR_EXTERN_FIELD_REF_SIZE].copy_from_slice(blob_ptr);
    Ok(())
}

/// Applies a parsed `MLOG_ZIP_WRITE_NODE_PTR` body (the part of
/// `page_zip_parse_write_node_ptr` after parsing).
pub fn page_zip_apply_write_node_ptr(
    page: &mut [u8],
    page_zip: &mut PageZipDes,
    offset: u16,
    z_offset: u16,
    node_ptr: &[u8; REC_NODE_PTR_SIZE],
) -> PResult<()> {
    check_ptr_offsets(offset, z_offset)?;
    if page_is_leaf(page) {
        return Err(ParseError::Corrupt("zip node ptr: leaf page"));
    }
    let (o, z) = (offset as usize, z_offset as usize);
    let storage_end = storage_end(page_zip, page) as isize;
    let diff = storage_end - z as isize;
    let heap_no = 1 + diff.div_euclid(REC_NODE_PTR_SIZE as isize);
    if diff.rem_euclid(REC_NODE_PTR_SIZE as isize) != 0
        || heap_no < PAGE_HEAP_NO_USER_LOW as isize
        || heap_no >= page_dir_get_n_heap(page) as isize
        || o + REC_NODE_PTR_SIZE > page.len()
        || z + REC_NODE_PTR_SIZE > page_zip.size()
    {
        return Err(ParseError::Corrupt("zip node ptr: storage"));
    }
    page[o..o + REC_NODE_PTR_SIZE].copy_from_slice(node_ptr);
    page_zip.data[z..z + REC_NODE_PTR_SIZE].copy_from_slice(node_ptr);
    Ok(())
}

/// Applies a parsed `MLOG_ZIP_WRITE_HEADER` body (the part of
/// `page_zip_parse_write_header` after parsing).
pub fn page_zip_apply_write_header(
    page: &mut [u8],
    page_zip: &mut PageZipDes,
    offset: u8,
    data: &[u8],
) -> PResult<()> {
    let o = offset as usize;
    if data.is_empty() || o + data.len() >= PAGE_DATA {
        return Err(ParseError::Corrupt("zip header: range"));
    }
    page[o..o + data.len()].copy_from_slice(data);
    page_zip.data[o..o + data.len()].copy_from_slice(data);
    Ok(())
}

/// Applies a parsed `MLOG_ZIP_PAGE_COMPRESS` body: restores the
/// compressed page and decompresses it into `page` (the part of
/// `page_zip_parse_compress` after parsing).
pub fn page_zip_apply_compress(
    page: &mut [u8],
    page_zip: &mut PageZipDes,
    prev: &[u8; 4],
    next: &[u8; 4],
    data: &[u8],
    trailer: &[u8],
) -> PResult<()> {
    let zip_size = page_zip.size();
    let size = data.len();
    if zip_size < size || FIL_PAGE_TYPE + size + trailer.len() > zip_size {
        return Err(ParseError::Corrupt("zip compress: size"));
    }
    let d = &mut page_zip.data;
    d[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].copy_from_slice(prev);
    d[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4].copy_from_slice(next);
    d[FIL_PAGE_TYPE..FIL_PAGE_TYPE + size].copy_from_slice(data);
    d[FIL_PAGE_TYPE + size..zip_size - trailer.len()].fill(0);
    d[zip_size - trailer.len()..].copy_from_slice(trailer);
    if !page_zip_decompress(page_zip, page) {
        return Err(ParseError::Corrupt("zip compress: decompress"));
    }
    Ok(())
}

/// Applies the body of a parsed `MLOG_ZIP_*` record to `page` and
/// `page_zip` (`recv_parse_or_apply_log_rec_body` with a compressed
/// block). Other bodies are rejected as corrupt.
pub fn page_zip_apply_log_rec_body(
    body: &MlogBody,
    page: &mut [u8],
    page_zip: &mut PageZipDes,
) -> PResult<()> {
    match body {
        MlogBody::ZipWriteNodePtr { offset, z_offset, node_ptr } => {
            page_zip_apply_write_node_ptr(
                page, page_zip, *offset, *z_offset, node_ptr,
            )
        }
        MlogBody::ZipWriteBlobPtr { offset, z_offset, blob_ptr } => {
            page_zip_apply_write_blob_ptr(
                page, page_zip, *offset, *z_offset, blob_ptr,
            )
        }
        MlogBody::ZipWriteHeader { offset, data } => {
            page_zip_apply_write_header(page, page_zip, *offset, data)
        }
        MlogBody::ZipPageCompress { prev, next, data, trailer } => {
            page_zip_apply_compress(page, page_zip, prev, next, data, trailer)
        }
        _ => Err(ParseError::Corrupt("not a compressed page record")),
    }
}

/// Parses the body of a record of type `ty` at the start of `ptr` and,
/// if `target` is given, applies it. Returns the body length.
fn parse_and_apply(
    ty: MlogType,
    ptr: &[u8],
    target: Option<(&mut [u8], &mut PageZipDes)>,
) -> PResult<usize> {
    let (body, len) = recv_parse_log_rec_body(ty, ptr)?;
    if let Some((page, page_zip)) = target {
        page_zip_apply_log_rec_body(&body, page, page_zip)?;
    }
    Ok(len)
}

/// `page_zip_parse_write_blob_ptr`: parses an `MLOG_ZIP_WRITE_BLOB_PTR`
/// body at the start of `ptr` and applies it to `(page, page_zip)` if
/// given. Returns the body length; `Incomplete` if `ptr` is too short,
/// `Corrupt` where 1.0.6 sets `recv_sys->found_corrupt_log`.
pub fn page_zip_parse_write_blob_ptr(
    ptr: &[u8],
    target: Option<(&mut [u8], &mut PageZipDes)>,
) -> PResult<usize> {
    parse_and_apply(MlogType::MLogZipWriteBlobPtr, ptr, target)
}

/// `page_zip_parse_write_node_ptr`: as
/// [`page_zip_parse_write_blob_ptr`] for `MLOG_ZIP_WRITE_NODE_PTR`.
pub fn page_zip_parse_write_node_ptr(
    ptr: &[u8],
    target: Option<(&mut [u8], &mut PageZipDes)>,
) -> PResult<usize> {
    parse_and_apply(MlogType::MLogZipWriteNodePtr, ptr, target)
}

/// `page_zip_parse_write_header`: as [`page_zip_parse_write_blob_ptr`]
/// for `MLOG_ZIP_WRITE_HEADER`.
pub fn page_zip_parse_write_header(
    ptr: &[u8],
    target: Option<(&mut [u8], &mut PageZipDes)>,
) -> PResult<usize> {
    parse_and_apply(MlogType::MLogZipWriteHeader, ptr, target)
}

/// `page_zip_parse_compress`: as [`page_zip_parse_write_blob_ptr`] for
/// `MLOG_ZIP_PAGE_COMPRESS`; applying it decompresses the page.
pub fn page_zip_parse_compress(
    ptr: &[u8],
    target: Option<(&mut [u8], &mut PageZipDes)>,
) -> PResult<usize> {
    parse_and_apply(MlogType::MLogZipPageCompress, ptr, target)
}
