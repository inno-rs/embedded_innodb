//! `page_zip_compress` and the functions it uses (`page/page0zip.c`):
//! `page_zip_fields_encode`, `page_zip_dir_encode`,
//! `page_zip_compress_node_ptrs`, `page_zip_compress_sec`,
//! `page_zip_compress_clust`, `page_zip_compress_clust_ext`, plus
//! `page_zip_compress_write_log` and `page_zip_copy_recs`.
//!
//! The deflate calls (input windows, output limits, flush modes) are the
//! ones of 1.0.6, so that the compressed bytes are identical to the C
//! library's with the same zlib (see the [`super::page0zip`] module docs).
//!
//! ref: page/page0zip.c.

use std::ffi::c_int;

use super::{
    page0zip::{
        INFIMUM_DATA, INFIMUM_EXTRA, PAGE_ZIP_DIR_SLOT_DEL,
        PAGE_ZIP_DIR_SLOT_MASK, PAGE_ZIP_DIR_SLOT_OWNED,
        PAGE_ZIP_DIR_SLOT_SIZE, PAGE_ZIP_START, PageZipDes,
        SUPREMUM_EXTRA_DATA, TRX_ROLL_LEN, page_zip_dir_find_low,
        page_zip_entry_size, rd2, trx_id_col, wr2,
    },
    page0zip_zlib::{
        Deflate, Z_BUF_ERROR, Z_FINISH, Z_FULL_FLUSH, Z_NO_FLUSH, Z_OK,
        Z_STREAM_END,
    },
};
use crate::{
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_DATA_END, FIL_PAGE_LSN, FIL_PAGE_NEXT,
        FIL_PAGE_PREV, FIL_PAGE_TYPE, FilPageType,
    },
    innodb::innodb0types::UNIV_PAGE_SIZE,
    log::log0recv::MlogBody,
    mtr::mtr0types::MlogType,
    page::{
        page0page::{
            PAGE_DATA, PAGE_DIR, PAGE_DIR_SLOT_MAX_N_OWNED, PAGE_FREE,
            PAGE_HEADER, PAGE_HEADER_PRIV_END, PAGE_HEAP_NO_USER_LOW,
            PAGE_HEAP_TOP, PAGE_NEW_INFIMUM, PAGE_NEW_SUPREMUM,
            page_dir_get_n_heap, page_get_max_trx_id, page_get_n_recs,
            page_header_get_field, page_is_comp, page_is_leaf,
        },
        page0types::PageRedo,
    },
    rem::{
        rem0rec::{
            BTR_EXTERN_FIELD_REF_SIZE, REC_INFO_DELETED_FLAG,
            REC_INFO_MIN_REC_FLAG, REC_N_NEW_EXTRA_BYTES, REC_NODE_PTR_SIZE,
            REC_STATUS_NODE_PTR, REC_STATUS_ORDINARY, RecOffsets,
            rec_get_heap_no, rec_get_info_bits, rec_get_n_owned,
            rec_get_next_offs, rec_get_offsets, rec_get_status,
        },
        rem0types::{IndexDef, REC_MAX_INDEX_COL_LEN},
    },
};

/// `ULINT_UNDEFINED` for column positions.
pub(crate) const UNDEF: usize = usize::MAX;

/// `FIL_NULL`.
const FIL_NULL: u32 = 0xFFFF_FFFF;

/// `page_zip_fixed_field_encode`: the length of a fixed-length column
/// (`val >= 2`), in 1 or 2 bytes.
fn page_zip_fixed_field_encode(buf: &mut Vec<u8>, val: usize) {
    debug_assert!(val >= 2);
    if val < 126 {
        // 0 = nullable variable field of at most 255 bytes length;
        // 1 = not null variable field of at most 255 bytes length;
        // 126 = nullable variable field with maximum length >255;
        // 127 = not null variable field with maximum length >255
        buf.push(val as u8);
    } else {
        buf.push((0x80 | val >> 8) as u8);
        buf.push(val as u8);
    }
}

/// `page_zip_fields_encode`: the index information of the first `n`
/// fields of `index`. `trx_id_pos` is the position of `DB_TRX_ID` (0 on
/// a leaf page of a secondary index), or [`UNDEF`] on a node pointer
/// page, where the number of nullable fields is written instead.
pub(crate) fn page_zip_fields_encode(
    n: usize,
    index: &IndexDef,
    trx_id_pos: usize,
    buf: &mut Vec<u8>,
) {
    debug_assert!(trx_id_pos == UNDEF || trx_id_pos < n);
    let mut col = 0usize;
    let mut trx_id_col = 0usize;
    // Sum of lengths of preceding non-nullable fixed fields, or 0.
    let mut fixed_sum = 0usize;

    for i in 0..n {
        let field = index.field(i);
        let mut val: usize = if field.nullable() { 0 } else { 1 };

        if field.fixed_len == 0 {
            // Variable-length field.
            if field.is_big() {
                val |= 0x7e; // max > 255 bytes
            }
            if fixed_sum != 0 {
                // The length of any preceding non-nullable fields.
                page_zip_fixed_field_encode(buf, fixed_sum << 1 | 1);
                fixed_sum = 0;
                col += 1;
            }
            buf.push(val as u8);
            col += 1;
        } else if val != 0 {
            // Fixed-length non-nullable field.
            let fixed_len = field.fixed_len as usize;
            if fixed_sum != 0 && fixed_sum + fixed_len > REC_MAX_INDEX_COL_LEN
            {
                // Do not exceed the maximum length of a fixed-length
                // column.
                page_zip_fixed_field_encode(buf, fixed_sum << 1 | 1);
                fixed_sum = 0;
                col += 1;
            }
            if i != 0 && i == trx_id_pos {
                if fixed_sum != 0 {
                    // Start a new column at DB_TRX_ID.
                    page_zip_fixed_field_encode(buf, fixed_sum << 1 | 1);
                    col += 1;
                }
                trx_id_col = col;
                fixed_sum = fixed_len;
            } else {
                fixed_sum += fixed_len;
            }
        } else {
            // Fixed-length nullable field.
            if fixed_sum != 0 {
                page_zip_fixed_field_encode(buf, fixed_sum << 1 | 1);
                fixed_sum = 0;
                col += 1;
            }
            page_zip_fixed_field_encode(buf, (field.fixed_len as usize) << 1);
            col += 1;
        }
    }

    if fixed_sum != 0 {
        // The lengths of the last fixed-length columns.
        page_zip_fixed_field_encode(buf, fixed_sum << 1 | 1);
    }

    // The position of the trx_id column, or the number of nullable
    // fields.
    let i = if trx_id_pos != UNDEF { trx_id_col } else { index.n_nullable };
    if i < 128 {
        buf.push(i as u8);
    } else {
        buf.push((0x80 | i >> 8) as u8);
        buf.push(i as u8);
    }
}

/// `page_zip_dir_encode`: writes the dense page directory of `page`
/// backwards ending at `buf[buf_end]` (existing records in collation
/// order, then the free list), and fills `recs` (indexed by
/// `heap_no - PAGE_HEAP_NO_USER_LOW`) with the record offsets.
pub(crate) fn page_zip_dir_encode(
    page: &[u8],
    buf: &mut [u8],
    buf_end: usize,
    mut recs: Option<&mut [usize]>,
) {
    let mut min_mark = 0u8;
    let status = if page_is_leaf(page) {
        REC_STATUS_ORDINARY
    } else {
        if rd4(page, FIL_PAGE_PREV) == FIL_NULL {
            min_mark = REC_INFO_MIN_REC_FLAG;
        }
        REC_STATUS_NODE_PTR
    };
    let n_heap = page_dir_get_n_heap(page);

    // The stored records in collation order.
    let mut rec = PAGE_NEW_INFIMUM;
    let mut i = 0usize;
    loop {
        let mut offs = rec_get_next_offs(page, rec, true);
        if offs == PAGE_NEW_SUPREMUM {
            break;
        }
        rec = offs;
        let heap_no = rec_get_heap_no(page, rec, true);
        assert!(heap_no >= PAGE_HEAP_NO_USER_LOW, "dir_encode: heap_no");
        assert!(heap_no < n_heap, "dir_encode: heap_no >= n_heap");
        assert!(offs < UNIV_PAGE_SIZE - PAGE_DIR, "dir_encode: offset");
        assert!(offs >= PAGE_ZIP_START, "dir_encode: offset");
        if rec_get_n_owned(page, rec, true) != 0 {
            offs |= PAGE_ZIP_DIR_SLOT_OWNED;
        }
        let mut info_bits = rec_get_info_bits(page, rec, true);
        if info_bits & REC_INFO_DELETED_FLAG != 0 {
            info_bits &= !REC_INFO_DELETED_FLAG;
            offs |= PAGE_ZIP_DIR_SLOT_DEL;
        }
        assert_eq!(info_bits, min_mark, "dir_encode: info bits");
        // Only the smallest user record can have REC_INFO_MIN_REC_FLAG.
        min_mark = 0;
        i += 1;
        wr2(buf, buf_end - PAGE_ZIP_DIR_SLOT_SIZE * i, offs);
        if let Some(recs) = recs.as_deref_mut() {
            // Each heap_no occurs at most once.
            assert_eq!(recs[heap_no - PAGE_HEAP_NO_USER_LOW], 0);
            recs[heap_no - PAGE_HEAP_NO_USER_LOW] = rec;
        }
        assert_eq!(rec_get_status(page, rec), status, "dir_encode: status");
    }

    // The free list (deleted records).
    let mut offs = page_header_get_field(page, PAGE_FREE);
    while offs != 0 {
        debug_assert_eq!(offs & !PAGE_ZIP_DIR_SLOT_MASK, 0);
        let rec = offs;
        let heap_no = rec_get_heap_no(page, rec, true);
        assert!(heap_no >= PAGE_HEAP_NO_USER_LOW, "dir_encode: free heap_no");
        assert!(heap_no < n_heap, "dir_encode: free heap_no >= n_heap");
        // info_bits and n_owned
        assert_eq!(page[rec - REC_N_NEW_EXTRA_BYTES], 0, "dir_encode: free");
        assert_eq!(rec_get_status(page, rec), status, "dir_encode: status");
        i += 1;
        wr2(buf, buf_end - PAGE_ZIP_DIR_SLOT_SIZE * i, offs);
        if let Some(recs) = recs.as_deref_mut() {
            assert_eq!(recs[heap_no - PAGE_HEAP_NO_USER_LOW], 0);
            recs[heap_no - PAGE_HEAP_NO_USER_LOW] = rec;
        }
        offs = rec_get_next_offs(page, rec, true);
    }

    // Each heap_no occurs at least once.
    assert_eq!(i + PAGE_HEAP_NO_USER_LOW, n_heap, "dir_encode: n_heap");
}

#[inline]
fn rd4(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// The state of `c_stream` in `page_zip_compress`: the input is the
/// uncompressed page from `next_in`, the output `buf[next_out..]` limited
/// to `avail_out` bytes.
struct Comp<'p> {
    z: Deflate,
    page: &'p [u8],
    next_in: usize,
    buf: Vec<u8>,
    next_out: usize,
    avail_out: usize,
}

impl Comp<'_> {
    /// `deflate(flush)` of the page bytes `next_in..end`.
    ///
    /// When deflate cannot consume all input (the output is full), 1.0.6
    /// carries on with a lagging `next_in`, but every later deflate call
    /// then fails with `Z_BUF_ERROR` (zlib rejects `avail_out == 0`), so
    /// compression fails; this reports the failure at once.
    fn deflate_to(&mut self, end: usize, flush: c_int) -> c_int {
        if end < self.next_in {
            return Z_BUF_ERROR;
        }
        let input = &self.page[self.next_in..end];
        let out = &mut self.buf[self.next_out..self.next_out + self.avail_out];
        let step = self.z.deflate(input, out, flush);
        self.next_in += step.consumed;
        self.next_out += step.produced;
        self.avail_out -= step.produced;
        if step.consumed < input.len() && flush != Z_FINISH {
            return Z_BUF_ERROR;
        }
        step.status
    }
}

/// `page_zip_compress_node_ptrs`.
fn page_zip_compress_node_ptrs(
    c: &mut Comp<'_>,
    recs: &[usize],
    index: &IndexDef,
    storage: usize,
) -> c_int {
    let mut err = Z_OK;
    for &rec in recs {
        let Ok(offsets) = rec_get_offsets(c.page, rec, index, usize::MAX)
        else {
            panic!("page_zip_compress: bad node pointer record");
        };
        // Only leaf nodes may contain externally stored columns.
        debug_assert!(!offsets.any_extern());

        // Compress the extra bytes.
        if rec - REC_N_NEW_EXTRA_BYTES != c.next_in {
            err = c.deflate_to(rec - REC_N_NEW_EXTRA_BYTES, Z_NO_FLUSH);
            if err != Z_OK {
                break;
            }
        }

        // Compress the data bytes, except node_ptr.
        c.next_in = rec;
        err = c.deflate_to(
            rec + offsets.data_size() - REC_NODE_PTR_SIZE,
            Z_NO_FLUSH,
        );
        if err != Z_OK {
            break;
        }

        let heap_no = rec_get_heap_no(c.page, rec, true);
        let dst = storage - REC_NODE_PTR_SIZE * (heap_no - 1);
        c.buf[dst..dst + REC_NODE_PTR_SIZE].copy_from_slice(
            &c.page[c.next_in..c.next_in + REC_NODE_PTR_SIZE],
        );
        c.next_in += REC_NODE_PTR_SIZE;
    }
    err
}

/// `page_zip_compress_sec`.
fn page_zip_compress_sec(c: &mut Comp<'_>, recs: &[usize]) -> c_int {
    let mut err = Z_OK;
    for &rec in recs {
        // Compress everything up to this record.
        if rec - REC_N_NEW_EXTRA_BYTES != c.next_in {
            err = c.deflate_to(rec - REC_N_NEW_EXTRA_BYTES, Z_NO_FLUSH);
            if err != Z_OK {
                break;
            }
        }
        // Skip the REC_N_NEW_EXTRA_BYTES.
        c.next_in = rec;
    }
    err
}

/// `page_zip_compress_clust_ext`: a record with externally stored
/// columns.
#[allow(clippy::too_many_arguments)]
fn page_zip_compress_clust_ext(
    c: &mut Comp<'_>,
    rec: usize,
    offsets: &RecOffsets,
    trx_id_col: usize,
    deleted: usize,
    storage: usize,
    externs: &mut usize,
    n_blobs: &mut usize,
) -> c_int {
    let mut i = 0;
    while i < offsets.n_fields() {
        if i == trx_id_col {
            debug_assert!(!offsets.nth_extern(i));
            // Store trx_id and roll_ptr in uncompressed form.
            let src = rec + offsets.nth(i).0;
            // Compress any preceding bytes.
            if src != c.next_in {
                let err = c.deflate_to(src, Z_NO_FLUSH);
                if err != Z_OK {
                    return err;
                }
            }
            let heap_no = rec_get_heap_no(c.page, rec, true);
            let dst = storage - TRX_ROLL_LEN * (heap_no - 1);
            c.buf[dst..dst + TRX_ROLL_LEN]
                .copy_from_slice(&c.page[c.next_in..c.next_in + TRX_ROLL_LEN]);
            c.next_in += TRX_ROLL_LEN;
            // Skip also roll_ptr.
            i += 1;
        } else if offsets.nth_extern(i) {
            let (start, len) = offsets.nth(i);
            let len = len.unwrap_or(0);
            debug_assert!(len >= BTR_EXTERN_FIELD_REF_SIZE);
            let src = rec + start + len - BTR_EXTERN_FIELD_REF_SIZE;

            if src != c.next_in {
                let err = c.deflate_to(src, Z_NO_FLUSH);
                if err != Z_OK {
                    return err;
                }
            }

            // Reserve space for the data at the end of the space
            // reserved for the compressed data and the modification log.
            if c.avail_out <= BTR_EXTERN_FIELD_REF_SIZE {
                // out of space
                return Z_BUF_ERROR;
            }
            debug_assert_eq!(*externs, c.next_out + c.avail_out + 1);

            c.next_in += BTR_EXTERN_FIELD_REF_SIZE;

            // Skip deleted records.
            if page_zip_dir_find_low(&c.buf, storage, deleted, rec).is_some() {
                i += 1;
                continue;
            }

            *n_blobs += 1;
            c.avail_out -= BTR_EXTERN_FIELD_REF_SIZE;
            *externs -= BTR_EXTERN_FIELD_REF_SIZE;

            // Copy the BLOB pointer.
            let from = c.next_in - BTR_EXTERN_FIELD_REF_SIZE;
            let e = *externs;
            c.buf[e..e + BTR_EXTERN_FIELD_REF_SIZE]
                .copy_from_slice(&c.page[from..c.next_in]);
        }
        i += 1;
    }
    Z_OK
}

/// `page_zip_compress_clust`.
#[allow(clippy::too_many_arguments)]
fn page_zip_compress_clust(
    c: &mut Comp<'_>,
    recs: &[usize],
    index: &IndexDef,
    n_blobs: &mut usize,
    trx_id_col: usize,
    deleted: usize,
    storage: usize,
) -> c_int {
    // BTR_EXTERN_FIELD_REF storage
    let mut externs = storage - recs.len() * TRX_ROLL_LEN;
    debug_assert_eq!(*n_blobs, 0);

    for &rec in recs {
        let Ok(offsets) = rec_get_offsets(c.page, rec, index, usize::MAX)
        else {
            panic!("page_zip_compress: bad clustered index record");
        };
        debug_assert_eq!(offsets.n_fields(), index.n_fields());

        // Compress the extra bytes.
        if rec - REC_N_NEW_EXTRA_BYTES != c.next_in {
            let err = c.deflate_to(rec - REC_N_NEW_EXTRA_BYTES, Z_NO_FLUSH);
            if err != Z_OK {
                return err;
            }
        }

        // Compress the data bytes.
        c.next_in = rec;

        // For each externally stored column, store the
        // BTR_EXTERN_FIELD_REF separately.
        if offsets.any_extern() {
            debug_assert!(index.is_clust());
            let err = page_zip_compress_clust_ext(
                c,
                rec,
                &offsets,
                trx_id_col,
                deleted,
                storage,
                &mut externs,
                n_blobs,
            );
            if err != Z_OK {
                return err;
            }
        } else {
            // Store trx_id and roll_ptr in uncompressed form.
            let src = rec + offsets.nth(trx_id_col).0;
            // Compress any preceding bytes.
            if src != c.next_in {
                let err = c.deflate_to(src, Z_NO_FLUSH);
                if err != Z_OK {
                    return err;
                }
            }
            let heap_no = rec_get_heap_no(c.page, rec, true);
            let dst = storage - TRX_ROLL_LEN * (heap_no - 1);
            c.buf[dst..dst + TRX_ROLL_LEN]
                .copy_from_slice(&c.page[c.next_in..c.next_in + TRX_ROLL_LEN]);
            c.next_in += TRX_ROLL_LEN;
            // Skip also roll_ptr.
            debug_assert!(trx_id_col + 1 < offsets.n_fields());
        }

        // Compress the last bytes of the record.
        let end = rec + offsets.data_size();
        if end != c.next_in {
            let err = c.deflate_to(end, Z_NO_FLUSH);
            if err != Z_OK {
                return err;
            }
        }
    }
    Z_OK
}

/// `page_zip_compress`: compresses the index page `page` (`UNIV_PAGE_SIZE`
/// bytes, COMPACT format, `FIL_PAGE_INDEX`) of `index` into `page_zip`,
/// whose size (`ssize`) must be set. On success the whole compressed
/// image, `m_start`, `m_end`, `m_nonempty` and `n_blobs` are set and an
/// `MLOG_ZIP_PAGE_COMPRESS` record goes to `redo`; on failure (the page
/// does not fit) `page_zip` is left intact.
///
/// Panics if `page` violates the invariants 1.0.6 asserts (`ut_a`).
pub fn page_zip_compress(
    page_zip: &mut PageZipDes,
    page: &[u8],
    index: &IndexDef,
    redo: Option<&mut dyn PageRedo>,
) -> bool {
    assert_eq!(page.len(), UNIV_PAGE_SIZE);
    assert!(page_is_comp(page), "page_zip_compress: not compact");
    assert_eq!(
        rd2(page, FIL_PAGE_TYPE),
        FilPageType::Index as usize,
        "page_zip_compress: not an index page"
    );
    debug_assert!(!index.is_ibuf());

    // Check the data that will be omitted.
    let inf = PAGE_NEW_INFIMUM - REC_N_NEW_EXTRA_BYTES;
    assert_eq!(page[inf..inf + 3], INFIMUM_EXTRA, "infimum extra bytes");
    assert_eq!(
        page[PAGE_NEW_INFIMUM..PAGE_NEW_INFIMUM + 8],
        INFIMUM_DATA,
        "infimum data"
    );
    // info_bits == 0, n_owned <= max
    assert!(
        page[PAGE_NEW_SUPREMUM - REC_N_NEW_EXTRA_BYTES] as usize
            <= PAGE_DIR_SLOT_MAX_N_OWNED,
        "supremum n_owned"
    );
    let sup = PAGE_NEW_SUPREMUM - REC_N_NEW_EXTRA_BYTES + 1;
    assert_eq!(page[sup..sup + 12], SUPREMUM_EXTRA_DATA, "supremum");
    if page_get_n_recs(page) == 0 {
        assert_eq!(
            rec_get_next_offs(page, PAGE_NEW_INFIMUM, true),
            PAGE_NEW_SUPREMUM
        );
    }

    let leaf = page_is_leaf(page);
    let n_fields =
        if leaf { index.n_fields() } else { index.n_unique_in_tree() };

    // The dense directory excludes the infimum and supremum records.
    let n_dense = page_dir_get_n_heap(page) - PAGE_HEAP_NO_USER_LOW;
    let zip_size = page_zip.size();
    if n_dense * PAGE_ZIP_DIR_SLOT_SIZE >= zip_size {
        return false;
    }

    let mut recs = vec![0usize; n_dense];
    let buf_end = zip_size - PAGE_DATA;
    let mut c = Comp {
        z: Deflate::new(),
        page,
        next_in: 0,
        buf: vec![0u8; buf_end],
        next_out: 0,
        // The end marker of the modification log.
        avail_out: buf_end - 1,
    };

    // The dense page directory and the uncompressed columns.
    let (mut trx_id_col, slot_size) = if leaf {
        if index.is_clust() {
            let t = trx_id_col(index);
            debug_assert!(t > 0);
            (t, PAGE_ZIP_DIR_SLOT_SIZE + TRX_ROLL_LEN)
        } else {
            // Signal the absence of trx_id in page_zip_fields_encode().
            (0, PAGE_ZIP_DIR_SLOT_SIZE)
        }
    } else {
        (UNDEF, PAGE_ZIP_DIR_SLOT_SIZE + REC_NODE_PTR_SIZE)
    };

    if c.avail_out <= n_dense * slot_size + 6
    /* sizeof(zlib header and footer) */
    {
        return false;
    }
    c.avail_out -= n_dense * slot_size;

    let mut fields = Vec::with_capacity((n_fields + 2) * 2);
    page_zip_fields_encode(n_fields, index, trx_id_col, &mut fields);
    if trx_id_col == 0 {
        trx_id_col = UNDEF;
    }
    let step = c.z.deflate(
        &fields,
        &mut c.buf[c.next_out..c.next_out + c.avail_out],
        Z_FULL_FLUSH,
    );
    c.next_out += step.produced;
    c.avail_out -= step.produced;
    if step.status != Z_OK || step.consumed < fields.len() {
        return false;
    }

    page_zip_dir_encode(page, &mut c.buf, buf_end, Some(&mut recs));

    c.next_in = PAGE_ZIP_START;
    let storage = buf_end - n_dense * PAGE_ZIP_DIR_SLOT_SIZE;
    let mut n_blobs = 0usize;

    // Compress the records in heap_no order.
    let err = if n_dense == 0 {
        Z_OK
    } else if !leaf {
        page_zip_compress_node_ptrs(&mut c, &recs, index, storage)
    } else if trx_id_col == UNDEF {
        page_zip_compress_sec(&mut c, &recs)
    } else {
        page_zip_compress_clust(
            &mut c,
            &recs,
            index,
            &mut n_blobs,
            trx_id_col,
            buf_end - PAGE_ZIP_DIR_SLOT_SIZE * page_get_n_recs(page),
            storage,
        )
    };
    if err != Z_OK {
        return false;
    }

    // Compress any trailing garbage, in case the last record was
    // allocated from an originally longer space on the free list, or
    // the data of the last record from page_zip_compress_sec().
    let heap_top = page_header_get_field(page, PAGE_HEAP_TOP);
    assert!(
        heap_top >= c.next_in
            && heap_top - c.next_in
                <= UNIV_PAGE_SIZE - PAGE_ZIP_START - PAGE_DIR,
        "page_zip_compress: PAGE_HEAP_TOP"
    );
    if c.deflate_to(heap_top, Z_FINISH) != Z_STREAM_END {
        return false;
    }
    let total_out = c.z.total_out();
    debug_assert_eq!(total_out, c.next_out);
    drop(c.z);

    // Zero out the area reserved for the modification log and its end
    // marker.
    c.buf[c.next_out..c.next_out + c.avail_out + 1].fill(0);

    page_zip.m_start = (PAGE_DATA + total_out) as u16;
    page_zip.m_end = page_zip.m_start;
    page_zip.m_nonempty = false;
    page_zip.n_blobs = n_blobs as u16;
    // Copy those header fields that will not be written in
    // buf_flush_init_for_writing().
    page_zip.data[FIL_PAGE_PREV..FIL_PAGE_LSN]
        .copy_from_slice(&page[FIL_PAGE_PREV..FIL_PAGE_LSN]);
    page_zip.data[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
        .copy_from_slice(&page[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]);
    page_zip.data[FIL_PAGE_DATA..PAGE_DATA]
        .copy_from_slice(&page[FIL_PAGE_DATA..PAGE_DATA]);
    // The rest of the compressed page.
    page_zip.data[PAGE_DATA..].copy_from_slice(&c.buf);

    if let Some(r) = redo {
        page_zip_compress_write_log(page_zip, page, index, r);
    }
    true
}

/// `page_zip_compress_write_log`: the `MLOG_ZIP_PAGE_COMPRESS` record of
/// the compressed page `page_zip` (of the uncompressed page `page`):
/// `FIL_PAGE_PREV`, `FIL_PAGE_NEXT`, the bytes from `FIL_PAGE_TYPE` to
/// the end of the modification log and the uncompressed trailer.
pub fn page_zip_compress_write_log(
    page_zip: &PageZipDes,
    page: &[u8],
    index: &IndexDef,
    redo: &mut dyn PageRedo,
) {
    debug_assert!(!index.is_ibuf());
    if !redo.enabled() {
        return;
    }
    let size = page_zip.size();
    // The uncompressed size stored per record, for every record.
    let entry = if !page_is_leaf(page) {
        PAGE_ZIP_DIR_SLOT_SIZE + REC_NODE_PTR_SIZE
    } else {
        page_zip_entry_size(page_zip, index.is_clust())
    };
    let trailer_size =
        (page_dir_get_n_heap(&page_zip.data) - PAGE_HEAP_NO_USER_LOW) * entry
            + page_zip.n_blobs as usize * BTR_EXTERN_FIELD_REF_SIZE;
    let m_end = page_zip.m_end as usize;
    assert!(m_end > PAGE_DATA, "compress log: m_end");
    assert!(m_end + trailer_size <= size, "compress log: trailer");
    let d = &page_zip.data;
    redo.log(
        MlogType::MLogZipPageCompress,
        MlogBody::ZipPageCompress {
            prev: d[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].try_into().unwrap(),
            next: d[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4].try_into().unwrap(),
            data: d[FIL_PAGE_TYPE..m_end].to_vec(),
            trailer: d[size - trailer_size..size].to_vec(),
        },
    );
}

/// `page_zip_copy_recs`: copies the records of `src` and `src_zip` byte
/// for byte to `page` and `page_zip` (of the same compressed size),
/// together with the B-tree page header fields related to the records
/// and `PAGE_MAX_TRX_ID`, and logs `MLOG_ZIP_PAGE_COMPRESS`. The caller
/// updates the lock table and the adaptive hash index.
pub fn page_zip_copy_recs(
    page_zip: &mut PageZipDes,
    page: &mut [u8],
    src_zip: &PageZipDes,
    src: &[u8],
    index: &IndexDef,
    redo: &mut dyn PageRedo,
) {
    debug_assert!(!index.is_ibuf());
    assert_eq!(page_zip.size(), src_zip.size(), "copy_recs: sizes differ");
    if src_zip.n_blobs != 0 {
        assert!(page_is_leaf(src) && index.is_clust(), "copy_recs: blobs");
    }
    // PAGE_MAX_TRX_ID must be set on leaf pages of secondary indexes.
    assert!(
        index.is_clust()
            || !page_is_leaf(src)
            || page_get_max_trx_id(src).0 != 0,
        "copy_recs: PAGE_MAX_TRX_ID"
    );
    const _: () = assert!(
        crate::page::page0page::PAGE_MAX_TRX_ID + 8 == PAGE_HEADER_PRIV_END
    );

    let h = PAGE_HEADER..PAGE_HEADER + PAGE_HEADER_PRIV_END;
    page[h.clone()].copy_from_slice(&src[h.clone()]);
    let body = PAGE_DATA..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END;
    page[body.clone()].copy_from_slice(&src[body]);
    page_zip.data[h.clone()].copy_from_slice(&src_zip.data[h]);
    let size = page_zip.size();
    page_zip.data[PAGE_DATA..size]
        .copy_from_slice(&src_zip.data[PAGE_DATA..size]);

    // All fields of src_zip except the data pointer.
    page_zip.m_start = src_zip.m_start;
    page_zip.m_end = src_zip.m_end;
    page_zip.m_nonempty = src_zip.m_nonempty;
    page_zip.n_blobs = src_zip.n_blobs;
    page_zip.ssize = src_zip.ssize;

    if !page_is_leaf(src)
        && rd4(src, FIL_PAGE_PREV) == FIL_NULL
        && rd4(page, FIL_PAGE_PREV) != FIL_NULL
    {
        // Clear the REC_INFO_MIN_REC_FLAG of the first user record.
        let offs = rec_get_next_offs(page, PAGE_NEW_INFIMUM, true);
        if offs != PAGE_NEW_SUPREMUM {
            let b = offs - REC_N_NEW_EXTRA_BYTES;
            assert!(page[b] & REC_INFO_MIN_REC_FLAG != 0, "copy_recs: min");
            page[b] &= !REC_INFO_MIN_REC_FLAG;
        }
    }

    page_zip_compress_write_log(page_zip, page, index, redo);
}
