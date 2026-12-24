//! `page_zip_decompress` and the functions it uses (`page/page0zip.c`):
//! `page_zip_fields_decode`, `page_zip_dir_decode`,
//! `page_zip_set_extra_bytes`, `page_zip_apply_log`,
//! `page_zip_apply_log_ext`, `page_zip_decompress_node_ptrs`,
//! `page_zip_decompress_sec`, `page_zip_decompress_clust`,
//! `page_zip_decompress_clust_ext`, plus `page_zip_validate`.
//!
//! Decompression tolerates corrupt compressed pages: instead of failing
//! an assertion (or, where 1.0.6 does not check, reading or writing out
//! of bounds) it returns `false`. On valid pages the result is that of
//! 1.0.6 byte for byte.
//!
//! ref: page/page0zip.c.

use std::ffi::c_int;

use super::{
    page0zip::{
        INFIMUM_DATA, INFIMUM_EXTRA, PAGE_ZIP_DIR_SLOT_DEL,
        PAGE_ZIP_DIR_SLOT_MASK, PAGE_ZIP_DIR_SLOT_OWNED,
        PAGE_ZIP_DIR_SLOT_SIZE, PAGE_ZIP_START, PageZipDes,
        SUPREMUM_EXTRA_DATA, TRX_ROLL_LEN, page_zip_dir_find_free,
        page_zip_dir_get, page_zip_get_trailer_len, page_zip_simple_validate,
        wr2,
    },
    page0zip_compress::UNDEF,
    page0zip_zlib::{
        Inflate, Z_BLOCK, Z_BUF_ERROR, Z_FINISH, Z_OK, Z_STREAM_END,
        Z_SYNC_FLUSH,
    },
};
use crate::{
    data::data0types::{DATA_BINARY, DATA_FIXBINARY, DATA_NOT_NULL},
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_DATA_END, FIL_PAGE_LSN, FIL_PAGE_PREV,
        FIL_PAGE_TYPE,
    },
    innodb::innodb0types::UNIV_PAGE_SIZE,
    page::page0page::{
        PAGE_DATA, PAGE_DIR, PAGE_DIR_SLOT_SIZE, PAGE_HEADER,
        PAGE_HEAP_NO_USER_LOW, PAGE_HEAP_TOP, PAGE_LEVEL, PAGE_N_DIR_SLOTS,
        PAGE_NEW_INFIMUM, PAGE_NEW_SUPREMUM, page_dir_get_n_heap,
        page_dir_get_n_slots, page_dir_get_nth_slot, page_get_n_recs,
        page_header_get_field, page_is_comp, page_is_leaf,
    },
    rem::{
        rem0rec::{
            BTR_EXTERN_FIELD_REF_SIZE, REC_INFO_DELETED_FLAG,
            REC_INFO_MIN_REC_FLAG, REC_N_NEW_EXTRA_BYTES, REC_NODE_PTR_SIZE,
            REC_STATUS_NODE_PTR, REC_STATUS_ORDINARY, RecOffsets, rec_get_end,
            rec_get_next_offs, rec_get_offsets, rec_get_offsets_reverse,
            rec_set_next_offs,
        },
        rem0types::{DICT_CLUSTERED, FieldDef, IndexDef, REC_MAX_N_FIELDS},
    },
};

/// `page_zip_fail`: a decompression or validation failure, logged at
/// debug level (1.0.6 prints these in debug builds only).
macro_rules! zip_fail {
    ($($arg:tt)*) => {{
        tracing::debug!(target: "page_zip", $($arg)*);
        false
    }};
}

/// `REC_HEAP_NO_SHIFT`.
const REC_HEAP_NO_SHIFT: usize = 3;
/// `REC_NEW_HEAP_NO`.
const REC_NEW_HEAP_NO: usize = 4;
/// `FIL_NULL`.
const FIL_NULL: u32 = 0xFFFF_FFFF;
/// The longest stretch of the uncompressed page that is compressed.
const MAX_AVAIL: usize = UNIV_PAGE_SIZE - PAGE_ZIP_START - PAGE_DIR;

/// `page_zip_fields_decode`: the dummy index described by the index
/// information `buf`, and on leaf pages (`leaf`) the position of the
/// `DB_TRX_ID` column ([`UNDEF`] for a secondary index). `None` if the
/// information is corrupt.
pub(crate) fn page_zip_fields_decode(
    buf: &[u8],
    leaf: bool,
) -> Option<(IndexDef, usize)> {
    // The number of fields.
    let mut b = 0usize;
    let mut n = 0usize;
    while b < buf.len() {
        if buf[b] & 0x80 != 0 {
            b += 1; // the second byte
        }
        b += 1;
        n += 1;
    }
    // n_nullable or trx_id
    let Some(n) = n.checked_sub(1).filter(|&n| n <= REC_MAX_N_FIELDS) else {
        zip_fail!("page_zip_fields_decode: n = {n}");
        return None;
    };
    if b > buf.len() {
        zip_fail!("page_zip_fields_decode: {b} > {}", buf.len());
        return None;
    }

    let mut fields = Vec::with_capacity(n);
    b = 0;
    for _ in 0..n {
        let mut val = buf[b] as usize;
        b += 1;
        let (mtype, len) = if val & 0x80 != 0 {
            // fixed length > 62 bytes
            val = (val & 0x7f) << 8 | buf[b] as usize;
            b += 1;
            (DATA_FIXBINARY, val >> 1)
        } else if val >= 126 {
            // variable length with max > 255 bytes
            (DATA_BINARY, 0x7fff)
        } else if val <= 1 {
            // variable length with max <= 255 bytes
            (DATA_BINARY, 0)
        } else {
            // fixed length < 62 bytes
            (DATA_FIXBINARY, val >> 1)
        };
        let prtype = if val & 1 != 0 { DATA_NOT_NULL as u32 } else { 0 };
        fields.push(FieldDef::new(mtype as u16, prtype, len as u16, true));
    }

    let mut val = buf[b] as usize;
    b += 1;
    if val & 0x80 != 0 {
        val = (val & 0x7f) << 8 | buf[b] as usize;
    }

    let mut index = IndexDef::new(0, 0, 0, true, 0, n, fields);
    if leaf {
        // The position of the trx_id column.
        if val == 0 {
            Some((index, UNDEF))
        } else if val >= n {
            None
        } else {
            index.type_ = DICT_CLUSTERED;
            Some((index, val))
        }
    } else if index.n_nullable > val {
        // The number of nullable fields.
        None
    } else {
        index.n_nullable = val;
        Some((index, UNDEF))
    }
}

/// `page_zip_dir_decode`: the sparse page directory of `page` from the
/// dense directory, and `recs` (the dense directory sorted by address).
fn page_zip_dir_decode(
    page_zip: &PageZipDes,
    page: &mut [u8],
    recs: &mut [usize],
) -> bool {
    let n_dense = recs.len();
    let n_recs = page_get_n_recs(page);
    if n_recs > n_dense {
        return zip_fail!("page_zip_dir_decode 1: {n_recs} > {n_dense}");
    }

    // The list of stored records, from the first user record.
    let mut slot = UNIV_PAGE_SIZE - PAGE_DIR - PAGE_DIR_SLOT_SIZE;
    // Zero out the page trailer.
    page[slot + PAGE_DIR_SLOT_SIZE..].fill(0);
    wr2(page, slot, PAGE_NEW_INFIMUM);
    slot -= PAGE_DIR_SLOT_SIZE;

    // The sparse directory, and the dense directory.
    for (i, r) in recs.iter_mut().enumerate().take(n_recs) {
        let offs = page_zip_dir_get(page_zip, i);
        if offs & PAGE_ZIP_DIR_SLOT_OWNED != 0 {
            if slot < PAGE_ZIP_START {
                return zip_fail!("page_zip_dir_decode: too many slots");
            }
            wr2(page, slot, offs & PAGE_ZIP_DIR_SLOT_MASK);
            slot -= PAGE_DIR_SLOT_SIZE;
        }
        if offs & PAGE_ZIP_DIR_SLOT_MASK
            < PAGE_ZIP_START + REC_N_NEW_EXTRA_BYTES
        {
            return zip_fail!("page_zip_dir_decode 2: {i} {n_recs} {offs:x}");
        }
        *r = offs & PAGE_ZIP_DIR_SLOT_MASK;
    }

    wr2(page, slot, PAGE_NEW_SUPREMUM);
    let n_slots = page_dir_get_n_slots(page);
    if n_slots == 0 || slot != page_dir_get_nth_slot(page, n_slots - 1) {
        return zip_fail!("page_zip_dir_decode 3: slot {slot}, {n_slots}");
    }

    // The rest of the dense directory.
    for (i, r) in recs.iter_mut().enumerate().skip(n_recs) {
        let offs = page_zip_dir_get(page_zip, i);
        if offs & !PAGE_ZIP_DIR_SLOT_MASK != 0 {
            return zip_fail!("page_zip_dir_decode 4: {i} {n_dense} {offs:x}");
        }
        *r = offs;
    }

    recs.sort_unstable();
    true
}

/// `page_zip_set_extra_bytes`: the `REC_N_NEW_EXTRA_BYTES` of every
/// record (next pointers, n_owned and info bits; heap numbers and status
/// are written during decompression).
fn page_zip_set_extra_bytes(
    page_zip: &PageZipDes,
    page: &mut [u8],
    mut info_bits: usize,
) -> bool {
    let n = page_get_n_recs(page);
    let mut rec = PAGE_NEW_INFIMUM;
    let mut n_owned = 1usize;
    let mut i = 0;
    while i < n {
        let mut offs = page_zip_dir_get(page_zip, i);
        if offs & PAGE_ZIP_DIR_SLOT_DEL != 0 {
            info_bits |= REC_INFO_DELETED_FLAG as usize;
        }
        if offs & PAGE_ZIP_DIR_SLOT_OWNED != 0 {
            info_bits |= n_owned;
            n_owned = 1;
        } else {
            n_owned += 1;
        }
        offs &= PAGE_ZIP_DIR_SLOT_MASK;
        if offs < PAGE_ZIP_START + REC_N_NEW_EXTRA_BYTES {
            return zip_fail!("page_zip_set_extra_bytes 1: {i} {n} {offs:x}");
        }
        rec_set_next_offs(page, rec, true, offs);
        rec = offs;
        page[rec - REC_N_NEW_EXTRA_BYTES] = info_bits as u8;
        info_bits = 0;
        i += 1;
    }

    // The next pointer of the last user record.
    rec_set_next_offs(page, rec, true, PAGE_NEW_SUPREMUM);
    // n_owned of the supremum record.
    page[PAGE_NEW_SUPREMUM - REC_N_NEW_EXTRA_BYTES] = n_owned as u8;

    // The dense directory excludes the infimum and supremum records.
    let n = page_dir_get_n_heap(page) - PAGE_HEAP_NO_USER_LOW;
    if i >= n {
        if i == n {
            return true;
        }
        return zip_fail!("page_zip_set_extra_bytes 2: {i} != {n}");
    }

    // The extra bytes of the deleted records on the free list.
    let mut offs = page_zip_dir_get(page_zip, i);
    loop {
        if offs == 0
            || offs & !PAGE_ZIP_DIR_SLOT_MASK != 0
            || offs < REC_N_NEW_EXTRA_BYTES
        {
            return zip_fail!("page_zip_set_extra_bytes 3: {offs:x}");
        }
        rec = offs;
        page[rec - REC_N_NEW_EXTRA_BYTES] = 0; // info_bits and n_owned
        i += 1;
        if i == n {
            break;
        }
        offs = page_zip_dir_get(page_zip, i);
        rec_set_next_offs(page, rec, true, offs);
    }

    // Terminate the free list.
    page[rec - REC_N_NEW_EXTRA_BYTES] = 0;
    rec_set_next_offs(page, rec, true, 0);
    true
}

/// `memcpy(page + dst, data + src, len)` with bounds checks.
fn copy_in(
    page: &mut [u8],
    dst: usize,
    data: &[u8],
    src: usize,
    len: usize,
) -> bool {
    if dst + len > page.len() || src + len > data.len() {
        return false;
    }
    page[dst..dst + len].copy_from_slice(&data[src..src + len]);
    true
}

/// `page_zip_apply_log_ext`: applies the log entry at `data[p..]` to the
/// record `rec` with externally stored columns, skipping `DB_TRX_ID`,
/// `DB_ROLL_PTR` and the BLOB pointers. Returns the end of the entry.
fn page_zip_apply_log_ext(
    page: &mut [u8],
    rec: usize,
    offsets: &RecOffsets,
    trx_id_col: usize,
    data: &[u8],
    mut p: usize,
    end: usize,
) -> Option<usize> {
    let mut next_out = rec;
    for i in 0..offsets.n_fields() {
        if i == trx_id_col {
            // Skip trx_id and roll_ptr.
            let (start, len) = offsets.nth(i);
            let dst = rec + start;
            let len = len.unwrap_or(usize::MAX);
            if dst - next_out >= end - p
                || len < TRX_ROLL_LEN
                || offsets.nth_extern(i)
            {
                zip_fail!("page_zip_apply_log_ext: trx_id len {len}");
                return None;
            }
            if !copy_in(page, next_out, data, p, dst - next_out) {
                return None;
            }
            p += dst - next_out;
            next_out = dst + TRX_ROLL_LEN;
        } else if offsets.nth_extern(i) {
            let (start, len) = offsets.nth(i);
            let dst = rec + start;
            let len = (len.unwrap_or(0) + (dst - next_out))
                .checked_sub(BTR_EXTERN_FIELD_REF_SIZE)?;
            if p + len >= end {
                zip_fail!("page_zip_apply_log_ext: ext {p}+{len} >= {end}");
                return None;
            }
            if !copy_in(page, next_out, data, p, len) {
                return None;
            }
            p += len;
            next_out += len + BTR_EXTERN_FIELD_REF_SIZE;
        }
    }

    // The last bytes of the record.
    let len = rec_get_end(rec, offsets).checked_sub(next_out)?;
    if p + len >= end {
        zip_fail!("page_zip_apply_log_ext: last {p}+{len} >= {end}");
        return None;
    }
    if !copy_in(page, next_out, data, p, len) {
        return None;
    }
    Some(p + len)
}

/// `page_zip_apply_log`: applies the modification log `data[start..]`
/// (at most `size` bytes) to the uncompressed page, without the columns
/// that are stored uncompressed. `recs` is the dense directory sorted by
/// address, `heap_status` the heap number and status bits of the next
/// record to be created. Returns the end of the log (its 0 byte).
#[allow(clippy::too_many_arguments)]
fn page_zip_apply_log(
    data: &[u8],
    start: usize,
    size: usize,
    page: &mut [u8],
    recs: &[usize],
    trx_id_col: usize,
    mut heap_status: usize,
    index: &IndexDef,
) -> Option<usize> {
    let end = start + size;
    let n_dense = recs.len();
    let mut p = start;
    loop {
        let mut val = *data.get(p)? as usize;
        p += 1;
        if val == 0 {
            return Some(p - 1);
        }
        if val & 0x80 != 0 {
            val = (val & 0x7f) << 8 | *data.get(p)? as usize;
            p += 1;
            if val == 0 {
                zip_fail!("page_zip_apply_log: invalid val");
                return None;
            }
        }
        if p >= end {
            zip_fail!("page_zip_apply_log: {p} >= {end}");
            return None;
        }
        if val >> 1 > n_dense || val >> 1 == 0 {
            zip_fail!("page_zip_apply_log: {val}>>1 > {n_dense}");
            return None;
        }

        // The heap number and status bits of the record.
        let rec = recs[(val >> 1) - 1];
        let mut hs = ((val >> 1) + 1) << REC_HEAP_NO_SHIFT;
        hs |= heap_status & ((1 << REC_HEAP_NO_SHIFT) - 1);

        // An old record that is being overwritten (updated in place, or
        // allocated from the free list), or a new record, with the next
        // available heap_no.
        if hs > heap_status {
            zip_fail!("page_zip_apply_log: {hs} > {heap_status}");
            return None;
        } else if hs == heap_status {
            // A new record was allocated from the heap.
            if val & 1 != 0 {
                // Only existing records may be cleared.
                zip_fail!("page_zip_apply_log: clearing new rec {hs}");
                return None;
            }
            heap_status += 1 << REC_HEAP_NO_SHIFT;
        }

        wr2(page, rec - REC_NEW_HEAP_NO, hs);

        if val & 1 != 0 {
            // Clear the data bytes of the record.
            let offs = rec_get_offsets(page, rec, index, usize::MAX).ok()?;
            page[rec..rec + offs.data_size()].fill(0);
            continue;
        }

        let node_ptr = hs & REC_STATUS_NODE_PTR as usize != 0;
        let offsets =
            rec_get_offsets_reverse(&data[p..], index, node_ptr).ok()?;
        if rec < offsets.extra_size()
            || rec + offsets.data_size() > UNIV_PAGE_SIZE
        {
            return None;
        }

        // Copy the extra bytes (backwards).
        {
            let start = rec - offsets.extra_size();
            let mut b = rec - REC_N_NEW_EXTRA_BYTES;
            while b != start {
                b -= 1;
                page[b] = *data.get(p)?;
                p += 1;
            }
        }

        // Copy the data bytes.
        if offsets.any_extern() {
            // Non-leaf nodes should not contain externally stored
            // columns.
            if node_ptr {
                zip_fail!("page_zip_apply_log: {hs}&REC_STATUS_NODE_PTR");
                return None;
            }
            p = page_zip_apply_log_ext(
                page, rec, &offsets, trx_id_col, data, p, end,
            )?;
        } else if node_ptr {
            let len = offsets.data_size().checked_sub(REC_NODE_PTR_SIZE)?;
            // Copy the data bytes, except node_ptr.
            if p + len >= end {
                zip_fail!("page_zip_apply_log: node_ptr {p}+{len} >= {end}");
                return None;
            }
            if !copy_in(page, rec, data, p, len) {
                return None;
            }
            p += len;
        } else if trx_id_col == UNDEF {
            let len = offsets.data_size();
            // Copy all data bytes of a record in a secondary index.
            if p + len >= end {
                zip_fail!("page_zip_apply_log: sec {p}+{len} >= {end}");
                return None;
            }
            if !copy_in(page, rec, data, p, len) {
                return None;
            }
            p += len;
        } else {
            // Skip DB_TRX_ID and DB_ROLL_PTR.
            if trx_id_col >= offsets.n_fields() {
                return None;
            }
            let (l, len) = offsets.nth(trx_id_col);
            let len = len.unwrap_or(usize::MAX);
            if p + l >= end || len < TRX_ROLL_LEN {
                zip_fail!("page_zip_apply_log: trx_id {p}+{l} >= {end}");
                return None;
            }
            // Any preceding data bytes.
            if !copy_in(page, rec, data, p, l) {
                return None;
            }
            p += l;
            // Any bytes following DB_TRX_ID, DB_ROLL_PTR.
            let b = rec + l + TRX_ROLL_LEN;
            let len = rec_get_end(rec, &offsets).checked_sub(b)?;
            if p + len >= end {
                zip_fail!("page_zip_apply_log: clust {p}+{len} >= {end}");
                return None;
            }
            if !copy_in(page, b, data, p, len) {
                return None;
            }
            p += len;
        }
    }
}

/// The state of `d_stream` in `page_zip_decompress`: the input is the
/// compressed page from `next_in` (`avail_in` bytes), the output the
/// uncompressed page from `next_out`.
struct Decomp {
    z: Inflate,
    next_in: usize,
    avail_in: usize,
    next_out: usize,
}

impl Decomp {
    /// `inflate(flush)` into `page[next_out..next_out + avail_out]`.
    /// Returns the status and the remaining `avail_out`, or `None` if
    /// the window does not lie inside the page.
    fn inflate(
        &mut self,
        data: &[u8],
        page: &mut [u8],
        avail_out: usize,
        flush: c_int,
    ) -> Option<(c_int, usize)> {
        if self.next_out + avail_out > page.len()
            || self.next_in + self.avail_in > data.len()
        {
            return None;
        }
        let step = self.z.inflate(
            &data[self.next_in..self.next_in + self.avail_in],
            &mut page[self.next_out..self.next_out + avail_out],
            flush,
        );
        self.next_in += step.consumed;
        self.avail_in -= step.consumed;
        self.next_out += step.produced;
        Some((step.status, avail_out - step.produced))
    }

    /// `inflate(Z_SYNC_FLUSH)` that must fill the window: `Z_OK` or
    /// `Z_BUF_ERROR` (or, if `end_ok`, `Z_STREAM_END`) with
    /// `avail_out == 0`.
    fn fill(
        &mut self,
        data: &[u8],
        page: &mut [u8],
        upto: usize,
        end_ok: bool,
    ) -> bool {
        let Some(avail_out) = upto.checked_sub(self.next_out) else {
            return false;
        };
        match self.inflate(data, page, avail_out, Z_SYNC_FLUSH) {
            Some((Z_OK | Z_BUF_ERROR, 0)) => true,
            Some((Z_STREAM_END, 0)) => end_ok,
            _ => false,
        }
    }

    /// The `inflate(Z_SYNC_FLUSH)` up to a record header: `Some(true)` to
    /// go on, `Some(false)` at `Z_STREAM_END` (the dense directory grew
    /// since the page was last compressed), `None` on failure.
    fn fill_header(
        &mut self,
        data: &[u8],
        page: &mut [u8],
        upto: usize,
    ) -> Option<bool> {
        let avail_out = upto.checked_sub(self.next_out)?;
        if avail_out >= MAX_AVAIL {
            return None;
        }
        match self.inflate(data, page, avail_out, Z_SYNC_FLUSH)? {
            (Z_STREAM_END, _) => Some(false),
            (Z_OK | Z_BUF_ERROR, 0) => Some(true),
            _ => None,
        }
    }

    /// Decompresses the trailing garbage up to `PAGE_HEAP_TOP` with
    /// `Z_FINISH`, which must end the stream.
    fn finish(&mut self, page_zip: &PageZipDes, page: &mut [u8]) -> bool {
        let heap_top = page_header_get_field(&page_zip.data, PAGE_HEAP_TOP);
        let Some(avail_out) =
            heap_top.checked_sub(self.next_out).filter(|&a| a <= MAX_AVAIL)
        else {
            return zip_fail!("page_zip_decompress: avail_out");
        };
        matches!(
            self.inflate(&page_zip.data, page, avail_out, Z_FINISH),
            Some((Z_STREAM_END, _))
        )
    }

    /// `zlib_done`: clears the unused heap space, sets `m_start` and
    /// applies the modification log.
    fn done(
        &mut self,
        page_zip: &mut PageZipDes,
        page: &mut [u8],
        recs: &[usize],
        trx_id_col: usize,
        heap_status: usize,
        index: &IndexDef,
    ) -> bool {
        // Clear the unused heap space on the uncompressed page.
        let n_slots = page_dir_get_n_slots(page);
        let last_slot = page_dir_get_nth_slot(page, n_slots - 1);
        if last_slot < self.next_out {
            return zip_fail!("page_zip_decompress: heap overlaps directory");
        }
        page[self.next_out..last_slot].fill(0);

        page_zip.m_start = (PAGE_DATA + self.z.total_in()) as u16;

        // Apply the modification log.
        let Some(mod_log_end) = page_zip_apply_log(
            &page_zip.data,
            self.next_in,
            self.avail_in + 1,
            page,
            recs,
            trx_id_col,
            heap_status,
            index,
        ) else {
            return false;
        };
        page_zip.m_end = mod_log_end as u16;
        page_zip.m_nonempty = mod_log_end != self.next_in;
        true
    }
}

/// `page_zip_decompress_node_ptrs`.
fn page_zip_decompress_node_ptrs(
    page_zip: &mut PageZipDes,
    d: &mut Decomp,
    page: &mut [u8],
    recs: &[usize],
    index: &IndexDef,
) -> bool {
    let n_dense = recs.len();
    let mut heap_status = REC_STATUS_NODE_PTR as usize
        | PAGE_HEAP_NO_USER_LOW << REC_HEAP_NO_SHIFT;

    // Subtract the space reserved for uncompressed data.
    let Some(a) = d
        .avail_in
        .checked_sub(n_dense * (PAGE_ZIP_DIR_SLOT_SIZE + REC_NODE_PTR_SIZE))
    else {
        return false;
    };
    d.avail_in = a;

    // Decompress the records in heap_no order.
    let mut stream_end = false;
    for &rec in recs {
        match d.fill_header(&page_zip.data, page, rec - REC_N_NEW_EXTRA_BYTES)
        {
            None => return zip_fail!("page_zip_decompress_node_ptrs: 1"),
            Some(false) => {
                stream_end = true;
                break;
            }
            Some(true) => {}
        }

        // Prepare to decompress the data bytes.
        d.next_out = rec;
        // Set heap_no and the status bits.
        wr2(page, rec - REC_NEW_HEAP_NO, heap_status);
        heap_status += 1 << REC_HEAP_NO_SHIFT;

        // Read the offsets. The status bits are needed here.
        let Ok(offsets) = rec_get_offsets(page, rec, index, usize::MAX) else {
            return false;
        };
        // Decompress the data bytes, except node_ptr.
        let Some(len) = offsets.data_size().checked_sub(REC_NODE_PTR_SIZE)
        else {
            return false;
        };
        match d.inflate(&page_zip.data, page, len, Z_SYNC_FLUSH) {
            Some((Z_STREAM_END, _)) => {
                stream_end = true;
                break;
            }
            Some((Z_OK | Z_BUF_ERROR, 0)) => {}
            _ => return zip_fail!("page_zip_decompress_node_ptrs: 2"),
        }

        // Clear the node pointer in case the record will be deleted and
        // the space will be reallocated to a smaller record.
        page[d.next_out..d.next_out + REC_NODE_PTR_SIZE].fill(0);
        d.next_out += REC_NODE_PTR_SIZE;
    }

    // Decompress any trailing garbage, in case the last record was
    // allocated from an originally longer space on the free list.
    if !stream_end && !d.finish(page_zip, page) {
        return zip_fail!("page_zip_decompress_node_ptrs: inflate(Z_FINISH)");
    }

    if !d.done(page_zip, page, recs, UNDEF, heap_status, index) {
        return false;
    }

    let size = page_zip.size();
    if page_zip_get_trailer_len(page_zip, index.is_clust())
        + page_zip.m_end as usize
        >= size
    {
        return zip_fail!("page_zip_decompress_node_ptrs: trailer");
    }

    // Restore the uncompressed columns in heap_no order.
    let mut storage = size - n_dense * PAGE_ZIP_DIR_SLOT_SIZE;
    for &rec in recs {
        let Ok(offsets) = rec_get_offsets(page, rec, index, usize::MAX) else {
            return false;
        };
        storage -= REC_NODE_PTR_SIZE;
        let dst = rec_get_end(rec, &offsets) - REC_NODE_PTR_SIZE;
        page[dst..dst + REC_NODE_PTR_SIZE].copy_from_slice(
            &page_zip.data[storage..storage + REC_NODE_PTR_SIZE],
        );
    }
    true
}

/// `page_zip_decompress_sec`.
fn page_zip_decompress_sec(
    page_zip: &mut PageZipDes,
    d: &mut Decomp,
    page: &mut [u8],
    recs: &[usize],
    index: &IndexDef,
) -> bool {
    let n_dense = recs.len();
    let mut heap_status = REC_STATUS_ORDINARY as usize
        | PAGE_HEAP_NO_USER_LOW << REC_HEAP_NO_SHIFT;
    if index.is_clust() {
        return false;
    }

    // Subtract the space reserved for uncompressed data.
    let Some(a) = d.avail_in.checked_sub(n_dense * PAGE_ZIP_DIR_SLOT_SIZE)
    else {
        return false;
    };
    d.avail_in = a;

    let mut stream_end = false;
    for &rec in recs {
        // Decompress everything up to this record.
        if rec - REC_N_NEW_EXTRA_BYTES != d.next_out {
            match d.fill_header(
                &page_zip.data,
                page,
                rec - REC_N_NEW_EXTRA_BYTES,
            ) {
                None => return zip_fail!("page_zip_decompress_sec: inflate"),
                Some(false) => {
                    stream_end = true;
                    break;
                }
                Some(true) => {}
            }
        }

        // Skip the REC_N_NEW_EXTRA_BYTES.
        d.next_out = rec;
        // Set heap_no and the status bits.
        wr2(page, rec - REC_NEW_HEAP_NO, heap_status);
        heap_status += 1 << REC_HEAP_NO_SHIFT;
    }

    // The data of the last record and any trailing garbage.
    if !stream_end && !d.finish(page_zip, page) {
        return zip_fail!("page_zip_decompress_sec: inflate(Z_FINISH)");
    }

    if !d.done(page_zip, page, recs, UNDEF, heap_status, index) {
        return false;
    }

    if page_zip_get_trailer_len(page_zip, false) + page_zip.m_end as usize
        >= page_zip.size()
    {
        return zip_fail!("page_zip_decompress_sec: trailer");
    }
    // There are no uncompressed columns on leaf pages of secondary
    // indexes.
    true
}

/// `page_zip_decompress_clust_ext`: a record with externally stored
/// columns.
fn page_zip_decompress_clust_ext(
    d: &mut Decomp,
    data: &[u8],
    page: &mut [u8],
    rec: usize,
    offsets: &RecOffsets,
    trx_id_col: usize,
) -> bool {
    for i in 0..offsets.n_fields() {
        if i == trx_id_col {
            // Skip trx_id and roll_ptr.
            let (start, len) = offsets.nth(i);
            let dst = rec + start;
            if len.is_none_or(|l| l < TRX_ROLL_LEN) {
                return zip_fail!("page_zip_decompress_clust_ext: len[{i}]");
            }
            if offsets.nth_extern(i) {
                return zip_fail!("page_zip_decompress_clust_ext: ext {i}");
            }
            if !d.fill(data, page, dst, true) {
                return zip_fail!("page_zip_decompress_clust_ext: 1");
            }
            // Clear DB_TRX_ID and DB_ROLL_PTR in order to avoid
            // uninitialized bytes in case the record is affected by
            // page_zip_apply_log().
            page[dst..dst + TRX_ROLL_LEN].fill(0);
            d.next_out += TRX_ROLL_LEN;
        } else if offsets.nth_extern(i) {
            let (start, len) = offsets.nth(i);
            let Some(dst) = (rec + start + len.unwrap_or(0))
                .checked_sub(BTR_EXTERN_FIELD_REF_SIZE)
            else {
                return false;
            };
            if !d.fill(data, page, dst, true) {
                return zip_fail!("page_zip_decompress_clust_ext: 2");
            }
            // Clear the BLOB pointer in case the record will be deleted
            // and the space will not be reused. The final initialization
            // of the BLOB pointers happens after the modification log
            // has been applied.
            page[dst..dst + BTR_EXTERN_FIELD_REF_SIZE].fill(0);
            d.next_out += BTR_EXTERN_FIELD_REF_SIZE;
        }
    }
    true
}

/// `page_zip_decompress_clust`.
fn page_zip_decompress_clust(
    page_zip: &mut PageZipDes,
    d: &mut Decomp,
    page: &mut [u8],
    recs: &[usize],
    index: &IndexDef,
    trx_id_col: usize,
) -> bool {
    let n_dense = recs.len();
    let mut heap_status = REC_STATUS_ORDINARY as usize
        | PAGE_HEAP_NO_USER_LOW << REC_HEAP_NO_SHIFT;
    if !index.is_clust() {
        return false;
    }

    // Subtract the space reserved for uncompressed data.
    let Some(a) = d
        .avail_in
        .checked_sub(n_dense * (PAGE_ZIP_DIR_SLOT_SIZE + TRX_ROLL_LEN))
    else {
        return false;
    };
    d.avail_in = a;

    // Decompress the records in heap_no order.
    let mut stream_end = false;
    for &rec in recs {
        match d.fill_header(&page_zip.data, page, rec - REC_N_NEW_EXTRA_BYTES)
        {
            None => return zip_fail!("page_zip_decompress_clust: 1"),
            Some(false) => {
                stream_end = true;
                break;
            }
            Some(true) => {}
        }

        // Prepare to decompress the data bytes.
        d.next_out = rec;
        // Set heap_no and the status bits.
        wr2(page, rec - REC_NEW_HEAP_NO, heap_status);
        heap_status += 1 << REC_HEAP_NO_SHIFT;

        // Read the offsets. The status bits are needed here.
        let Ok(offsets) = rec_get_offsets(page, rec, index, usize::MAX) else {
            return false;
        };

        // For each externally stored column, restore the
        // BTR_EXTERN_FIELD_REF separately.
        if offsets.any_extern() {
            if !page_zip_decompress_clust_ext(
                d,
                &page_zip.data,
                page,
                rec,
                &offsets,
                trx_id_col,
            ) {
                return false;
            }
        } else {
            // Skip trx_id and roll_ptr.
            if trx_id_col >= offsets.n_fields() {
                return false;
            }
            let (start, len) = offsets.nth(trx_id_col);
            let dst = rec + start;
            if len.is_none_or(|l| l < TRX_ROLL_LEN) {
                return zip_fail!("page_zip_decompress_clust: len");
            }
            if !d.fill(&page_zip.data, page, dst, true) {
                return zip_fail!("page_zip_decompress_clust: 2");
            }
            // Clear DB_TRX_ID and DB_ROLL_PTR in order to avoid
            // uninitialized bytes in case the record is affected by
            // page_zip_apply_log().
            page[dst..dst + TRX_ROLL_LEN].fill(0);
            d.next_out += TRX_ROLL_LEN;
        }

        // Decompress the last bytes of the record.
        if !d.fill(&page_zip.data, page, rec_get_end(rec, &offsets), true) {
            return zip_fail!("page_zip_decompress_clust: 3");
        }
    }

    // Decompress any trailing garbage, in case the last record was
    // allocated from an originally longer space on the free list.
    if !stream_end && !d.finish(page_zip, page) {
        return zip_fail!("page_zip_decompress_clust: inflate(Z_FINISH)");
    }

    if !d.done(page_zip, page, recs, trx_id_col, heap_status, index) {
        return false;
    }

    let size = page_zip.size();
    if page_zip_get_trailer_len(page_zip, true) + page_zip.m_end as usize
        >= size
    {
        return zip_fail!("page_zip_decompress_clust: trailer");
    }

    let mut storage = size - n_dense * PAGE_ZIP_DIR_SLOT_SIZE;
    let mut externs = storage - n_dense * TRX_ROLL_LEN;

    // Restore the uncompressed columns in heap_no order.
    for &rec in recs {
        let exists = page_zip_dir_find_free(page_zip, rec).is_none();
        let Ok(offsets) = rec_get_offsets(page, rec, index, usize::MAX) else {
            return false;
        };
        if trx_id_col >= offsets.n_fields() {
            return false;
        }
        let dst = rec + offsets.nth(trx_id_col).0;
        storage -= TRX_ROLL_LEN;
        page[dst..dst + TRX_ROLL_LEN]
            .copy_from_slice(&page_zip.data[storage..storage + TRX_ROLL_LEN]);

        // For each externally stored column, restore or clear the
        // BTR_EXTERN_FIELD_REF.
        if !offsets.any_extern() {
            continue;
        }
        for i in 0..offsets.n_fields() {
            if !offsets.nth_extern(i) {
                continue;
            }
            let (start, len) = offsets.nth(i);
            let len = len.unwrap_or(0);
            if len < BTR_EXTERN_FIELD_REF_SIZE {
                return zip_fail!("page_zip_decompress_clust: {len} < 20");
            }
            let dst = rec + start + len - BTR_EXTERN_FIELD_REF_SIZE;
            if exists {
                // Existing record: restore the BLOB pointer.
                if externs
                    < page_zip.m_end as usize + BTR_EXTERN_FIELD_REF_SIZE
                {
                    return zip_fail!("page_zip_decompress_clust: externs");
                }
                externs -= BTR_EXTERN_FIELD_REF_SIZE;
                page[dst..dst + BTR_EXTERN_FIELD_REF_SIZE].copy_from_slice(
                    &page_zip.data
                        [externs..externs + BTR_EXTERN_FIELD_REF_SIZE],
                );
                page_zip.n_blobs += 1;
            } else {
                // Deleted record: clear the BLOB pointer.
                page[dst..dst + BTR_EXTERN_FIELD_REF_SIZE].fill(0);
            }
        }
    }
    true
}

/// `page_zip_decompress(page_zip, page, TRUE)`: decompresses `page_zip`
/// into the uncompressed frame `page` (`UNIV_PAGE_SIZE` bytes, any prior
/// content is overwritten) and sets `m_start`, `m_end`, `m_nonempty` and
/// `n_blobs`. Returns `false` if the compressed page is corrupt (`page`
/// may then be trashed).
pub fn page_zip_decompress(
    page_zip: &mut PageZipDes,
    page: &mut [u8],
) -> bool {
    page_zip_decompress_low(page_zip, page, true)
}

/// `page_zip_decompress`: as [`page_zip_decompress`]; with `all ==
/// false` the page header fields that never change after the page was
/// created (`FIL_PAGE_TYPE..PAGE_HEADER` and `PAGE_LEVEL..PAGE_DATA`)
/// are expected to be on `page` already and are not copied.
pub fn page_zip_decompress_low(
    page_zip: &mut PageZipDes,
    page: &mut [u8],
    all: bool,
) -> bool {
    if page.len() != UNIV_PAGE_SIZE || !page_zip_simple_validate(page_zip) {
        return zip_fail!("page_zip_decompress: bad descriptor");
    }
    let size = page_zip.size();

    // The dense directory excludes the infimum and supremum records.
    let Some(n_dense) =
        page_dir_get_n_heap(&page_zip.data).checked_sub(PAGE_HEAP_NO_USER_LOW)
    else {
        return zip_fail!("page_zip_decompress: n_heap");
    };
    if n_dense * PAGE_ZIP_DIR_SLOT_SIZE >= size {
        return zip_fail!("page_zip_decompress 1: {n_dense} {size}");
    }

    if all {
        // Copy the page header.
        page[..PAGE_DATA].copy_from_slice(&page_zip.data[..PAGE_DATA]);
    } else {
        // Copy the mutable parts of the page header.
        page[..FIL_PAGE_TYPE].copy_from_slice(&page_zip.data[..FIL_PAGE_TYPE]);
        let h = PAGE_HEADER + PAGE_N_DIR_SLOTS..PAGE_HEADER + PAGE_LEVEL;
        page[h.clone()].copy_from_slice(&page_zip.data[h]);
    }

    // The page directory.
    let mut recs = vec![0usize; n_dense];
    if !page_zip_dir_decode(page_zip, page, &mut recs) {
        return false;
    }

    // The infimum and supremum records.
    let inf = PAGE_NEW_INFIMUM - REC_N_NEW_EXTRA_BYTES;
    page[inf..inf + 3].copy_from_slice(&INFIMUM_EXTRA);
    if page_get_n_recs(page) == 0 {
        rec_set_next_offs(page, PAGE_NEW_INFIMUM, true, PAGE_NEW_SUPREMUM);
    } else {
        let first = page_zip_dir_get(page_zip, 0) & PAGE_ZIP_DIR_SLOT_MASK;
        rec_set_next_offs(page, PAGE_NEW_INFIMUM, true, first);
    }
    page[PAGE_NEW_INFIMUM..PAGE_NEW_INFIMUM + 8]
        .copy_from_slice(&INFIMUM_DATA);
    let sup = PAGE_NEW_SUPREMUM - REC_N_NEW_EXTRA_BYTES + 1;
    page[sup..sup + 12].copy_from_slice(&SUPREMUM_EXTRA_DATA);

    let mut d = Decomp {
        z: Inflate::new(),
        next_in: PAGE_DATA,
        // The page header and the end marker of the modification log.
        avail_in: size - (PAGE_DATA + 1),
        next_out: PAGE_ZIP_START,
    };

    // The zlib header and the index information.
    for _ in 0..2 {
        if !matches!(
            d.inflate(
                &page_zip.data,
                page,
                UNIV_PAGE_SIZE - d.next_out,
                Z_BLOCK
            ),
            Some((Z_OK, _))
        ) {
            return zip_fail!("page_zip_decompress: inflate(Z_BLOCK)");
        }
    }

    let leaf = page_is_leaf(page);
    let Some((index, trx_id_col)) =
        page_zip_fields_decode(&page[PAGE_ZIP_START..d.next_out], leaf)
    else {
        return zip_fail!("page_zip_decompress: fields");
    };

    // Decompress the user records.
    page_zip.n_blobs = 0;
    d.next_out = PAGE_ZIP_START;

    let ok = if !leaf {
        // A node pointer page.
        page_zip_decompress_node_ptrs(page_zip, &mut d, page, &recs, &index)
            && {
                let info_bits = if rd4(page, FIL_PAGE_PREV) == FIL_NULL {
                    REC_INFO_MIN_REC_FLAG as usize
                } else {
                    0
                };
                page_zip_set_extra_bytes(page_zip, page, info_bits)
            }
    } else if trx_id_col == UNDEF {
        // A leaf page of a secondary index.
        page_zip_decompress_sec(page_zip, &mut d, page, &recs, &index)
            && page_zip_set_extra_bytes(page_zip, page, 0)
    } else {
        // A leaf page of a clustered index.
        page_zip_decompress_clust(
            page_zip, &mut d, page, &recs, &index, trx_id_col,
        ) && page_zip_set_extra_bytes(page_zip, page, 0)
    };
    ok && page_is_comp(page)
}

#[inline]
fn rd4(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// `page_zip_validate`: whether `page_zip` decompresses to `page`
/// (strict; see [`page_zip_validate_low`]).
pub fn page_zip_validate(page_zip: &PageZipDes, page: &[u8]) -> bool {
    page_zip_validate_low(page_zip, page, false)
}

/// `page_zip_validate_low`: whether the compressed and uncompressed
/// pages match: the uncompressed header fields stored on the compressed
/// page are equal, `page_zip` decompresses, its `n_blobs`, `m_start`,
/// `m_end` and `m_nonempty` agree with decompression, and the page
/// contents from `PAGE_HEADER` up to the trailer are equal. `sloppy`
/// (1.0.6: during crash recovery) tolerates a difference in the
/// `REC_INFO_MIN_REC_FLAG` of the first user record.
pub fn page_zip_validate_low(
    page_zip: &PageZipDes,
    page: &[u8],
    sloppy: bool,
) -> bool {
    if page.len() != UNIV_PAGE_SIZE {
        return false;
    }
    let d = &page_zip.data;
    if d[FIL_PAGE_PREV..FIL_PAGE_LSN] != page[FIL_PAGE_PREV..FIL_PAGE_LSN]
        || d[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
            != page[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
        || d[FIL_PAGE_DATA..PAGE_DATA] != page[FIL_PAGE_DATA..PAGE_DATA]
    {
        return zip_fail!("page_zip_validate: page header");
    }
    if !page_is_comp(page) {
        return false;
    }

    let mut temp_page_zip = page_zip.clone();
    let mut temp_page = vec![0u8; UNIV_PAGE_SIZE];
    if !page_zip_decompress(&mut temp_page_zip, &mut temp_page) {
        tracing::debug!("page_zip_validate(): failed to decompress");
        return false;
    }
    let mut valid = true;
    if page_zip.n_blobs != temp_page_zip.n_blobs {
        valid = zip_fail!(
            "page_zip_validate: n_blobs: {}!={}",
            page_zip.n_blobs,
            temp_page_zip.n_blobs
        );
    }
    if page_zip.m_start != temp_page_zip.m_start {
        valid = zip_fail!(
            "page_zip_validate: m_start: {}!={}",
            page_zip.m_start,
            temp_page_zip.m_start
        );
    }
    if page_zip.m_end != temp_page_zip.m_end {
        valid = zip_fail!(
            "page_zip_validate: m_end: {}!={}",
            page_zip.m_end,
            temp_page_zip.m_end
        );
    }
    if page_zip.m_nonempty != temp_page_zip.m_nonempty {
        valid = zip_fail!(
            "page_zip_validate(): m_nonempty: {}!={}",
            page_zip.m_nonempty,
            temp_page_zip.m_nonempty
        );
    }
    let body = PAGE_HEADER..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END;
    if page[body.clone()] != temp_page[body.clone()] {
        // In crash recovery, the "minimum record" flag may be set
        // incorrectly until the mini-transaction is committed.
        if sloppy {
            let offset = rec_get_next_offs(page, PAGE_NEW_INFIMUM, true);
            if offset >= PAGE_NEW_SUPREMUM {
                let offset = offset - REC_N_NEW_EXTRA_BYTES;
                if page[offset] ^ temp_page[offset] == REC_INFO_MIN_REC_FLAG {
                    temp_page[offset] = page[offset];
                    if page[body.clone()] == temp_page[body.clone()] {
                        // Only the minimum record flag differed.
                        zip_fail!("page_zip_validate: min_rec_flag (ignored)");
                        return valid;
                    }
                }
            }
        }
        valid = zip_fail!("page_zip_validate: content");
    }
    valid
}
