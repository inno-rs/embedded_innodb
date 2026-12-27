//! Index pages (`page/page0page.c`, `include/page0page.ic`).
//!
//! An index page holds, after the FIL header:
//!
//! - the index page header (`PAGE_HEADER`, 56 bytes; see the field
//!   constants below), followed on a root page by the two file segment
//!   headers of the tree;
//! - from `PAGE_DATA` on, the record heap: the infimum and supremum
//!   records, then the user records in insertion order, each linked to its
//!   successor in key order (`REC_NEXT`);
//! - at the end of the page, growing downwards before the FIL trailer,
//!   the page directory: 2-byte slots pointing to every 4th to 8th record
//!   in key order. A slot's record *owns* (`n_owned`) the records after
//!   the previous slot's record up to and including itself.
//!
//! A COMPACT page can also have the *prefix format* (`PAGE_N_HEAP &
//! 0x4000`, docs/design/page-format.md): its slots have 6 bytes, the first
//! 4 of them from the key, and [`PageTail`] lies between the directory and
//! the trailer. A function that points a slot to a record needs the index
//! there, to find the end of the key. It takes nothing else from it: redo
//! and the insert buffer have only a made-up index, so the page alone says
//! which format it has. So far only tests create such pages.
//!
//! The functions work on a page frame (`&[u8]` / `&mut [u8]` of
//! `UNIV_PAGE_SIZE` bytes) and on record offsets inside it, like their
//! 1.0.6 counterparts work on `page_t*` and `rec_t*`. They support both
//! the REDUNDANT and the COMPACT page format (`PAGE_N_HEAP & 0x8000`).
//! Lock-table and modify-clock maintenance is the caller's (the B-tree
//! layer's) business: the copy and move functions return the heap numbers
//! of the records they moved.
//!
//! These are the physical operations: they write the frame directly. The
//! callers log them — the B-tree layer through `MtrPage` records
//! (`MLOG_REC_INSERT`, `MLOG_LIST_*_DELETE`, `MLOG_PAGE_REORGANIZE`, ...)
//! and redo apply replays the same functions.

use std::{
    fmt::Write as _,
    mem::{offset_of, size_of},
};

use zerocopy::{
    FromBytes, Immutable, KnownLayout, Unaligned,
    big_endian::{U16, U64},
};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    data::data0types::{
        DATA_ENGLISH, DATA_NOT_NULL, DATA_VARCHAR, DFieldBuilder, DTuple,
        DType,
    },
    fil::fil0types::{
        FIL_PAGE_DATA_END, FSEG_HEADER_SIZE, FSEG_PAGE_DATA, FilHeader,
        FilPageType,
    },
    fsp::fsp0types::SegHeader,
    innodb::innodb0types::{DbErr, TrxId, UNIV_PAGE_SIZE},
    log::{log0apply::mlog_index_desc, log0recv::MlogBody},
    mtr::mtr0types::MlogType,
    page::{
        page0key::{
            cmp_whole_recs, page_left_out, page_rec_get_offsets,
            page_rec_whole,
        },
        page0types::{
            NoLog, PageRedo, PageWrite, Unlogged, mlog_write_u16,
            mlog_write_u64, set,
        },
        page0zip::{
            PageZipDes, page_zip_compress, page_zip_decompress_low,
            page_zip_dir_delete, page_zip_write_header,
        },
    },
    rem::{
        rem0cmp::rec_key_len,
        rem0key::cmp_key,
        rem0rec::{
            REC_INFO_MIN_REC_FLAG, REC_N_NEW_EXTRA_BYTES,
            REC_N_OLD_EXTRA_BYTES, REC_NODE_PTR_SIZE, REC_STATUS_INFIMUM,
            REC_STATUS_ORDINARY, REC_STATUS_SUPREMUM, RecOffsets,
            rec_convert_dtuple_to_owned, rec_convert_dtuple_to_rec, rec_copy,
            rec_get_heap_no, rec_get_info_bits, rec_get_n_fields_old,
            rec_get_n_owned, rec_get_next_offs, rec_get_node_ptr_flag,
            rec_get_start, rec_get_status, rec_print, rec_set_heap_no,
            rec_set_n_owned, rec_set_n_owned_new, rec_set_next_offs,
            rec_validate,
        },
        rem0types::IndexDef,
    },
};

pub type SlotId = usize;

/// `PAGE_HEADER`: the index page header starts after the FIL header.
pub const PAGE_HEADER: usize = FSEG_PAGE_DATA;
/// `PAGE_N_DIR_SLOTS`: number of directory slots.
pub const PAGE_N_DIR_SLOTS: usize = 0;
/// `PAGE_HEAP_TOP`: offset of the first byte past the record heap.
pub const PAGE_HEAP_TOP: usize = 2;
/// `PAGE_N_HEAP`: records in the heap; bit 15 = COMPACT format.
pub const PAGE_N_HEAP: usize = 4;
/// `PAGE_FREE`: head of the free record list.
pub const PAGE_FREE: usize = 6;
/// `PAGE_GARBAGE`: bytes in deleted records.
pub const PAGE_GARBAGE: usize = 8;
/// `PAGE_LAST_INSERT`: the last inserted record, or 0.
pub const PAGE_LAST_INSERT: usize = 10;
/// `PAGE_DIRECTION`: the direction of the last inserts.
pub const PAGE_DIRECTION: usize = 12;
/// `PAGE_N_DIRECTION`: consecutive inserts in that direction.
pub const PAGE_N_DIRECTION: usize = 14;
/// `PAGE_N_RECS`: user records on the page.
pub const PAGE_N_RECS: usize = 16;
/// `PAGE_MAX_TRX_ID`: highest id of a trx that may have modified a
/// record (secondary index leaves only).
pub const PAGE_MAX_TRX_ID: usize = 18;
/// `PAGE_HEADER_PRIV_END`.
pub const PAGE_HEADER_PRIV_END: usize = 26;
/// `PAGE_LEVEL`: 0 for leaves.
pub const PAGE_LEVEL: usize = 26;
/// `PAGE_INDEX_ID`.
pub const PAGE_INDEX_ID: usize = 28;
/// `PAGE_BTR_SEG_LEAF`: the leaf segment header (root only).
pub const PAGE_BTR_SEG_LEAF: usize = 36;
/// `PAGE_BTR_IBUF_FREE_LIST`.
pub const PAGE_BTR_IBUF_FREE_LIST: usize = PAGE_BTR_SEG_LEAF;
/// `PAGE_BTR_IBUF_FREE_LIST_NODE`.
pub const PAGE_BTR_IBUF_FREE_LIST_NODE: usize = PAGE_BTR_SEG_LEAF;
/// `PAGE_BTR_SEG_TOP`: the non-leaf segment header (root only).
pub const PAGE_BTR_SEG_TOP: usize = 36 + FSEG_HEADER_SIZE;
/// `PAGE_DATA`: start of the record heap.
pub const PAGE_DATA: usize = PAGE_HEADER + 36 + 2 * FSEG_HEADER_SIZE;

/// The index page header (`PAGE_HEADER` to `PAGE_DATA`). [`IndexPage`]
/// has it at its place in the page.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct PageHeader {
    /// `PAGE_N_DIR_SLOTS`: number of directory slots.
    pub n_dir_slots: U16,
    /// `PAGE_HEAP_TOP`: offset of the first byte past the record heap.
    pub heap_top: U16,
    /// `PAGE_N_HEAP`: records in the heap; bit 15 = COMPACT format, bit 14
    /// = prefix format. See [`page_dir_get_n_heap`], [`page_is_comp`] and
    /// [`page_has_prefixes`].
    pub n_heap: U16,
    /// `PAGE_FREE`: head of the free record list.
    pub free: U16,
    /// `PAGE_GARBAGE`: bytes in deleted records.
    pub garbage: U16,
    /// `PAGE_LAST_INSERT`: the last inserted record, or 0.
    pub last_insert: U16,
    /// `PAGE_DIRECTION`: the direction of the last inserts.
    pub direction: U16,
    /// `PAGE_N_DIRECTION`: consecutive inserts in that direction.
    pub n_direction: U16,
    /// `PAGE_N_RECS`: user records on the page.
    pub n_recs: U16,
    /// `PAGE_MAX_TRX_ID`: highest id of a trx that may have modified a
    /// record (secondary index leaves only).
    pub max_trx_id: U64,
    /// `PAGE_LEVEL`: 0 for leaves.
    pub level: U16,
    /// `PAGE_INDEX_ID`.
    pub index_id: U64,
    /// `PAGE_BTR_SEG_LEAF`: the leaf segment header (root only). The
    /// insert buffer tree has the list addresses `PAGE_BTR_IBUF_FREE_LIST`
    /// and `PAGE_BTR_IBUF_FREE_LIST_NODE` here; use the offset for those.
    pub seg_leaf: SegHeader,
    /// `PAGE_BTR_SEG_TOP`: the non-leaf segment header (root only).
    pub seg_top: SegHeader,
}

/// The headers of an index page, from the start of the page to
/// `PAGE_DATA`.
///
/// Read it with [`IndexPage::of`], write its fields with
/// [`set!`](crate::page::page0types::set). Like [`FilHeader`], neither
/// struct may derive `IntoBytes`.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct IndexPage {
    /// The FIL header.
    pub fil: FilHeader,
    /// The index page header.
    pub page: PageHeader,
}

const _: () = {
    assert!(offset_of!(PageHeader, n_dir_slots) == PAGE_N_DIR_SLOTS);
    assert!(offset_of!(PageHeader, heap_top) == PAGE_HEAP_TOP);
    assert!(offset_of!(PageHeader, n_heap) == PAGE_N_HEAP);
    assert!(offset_of!(PageHeader, free) == PAGE_FREE);
    assert!(offset_of!(PageHeader, garbage) == PAGE_GARBAGE);
    assert!(offset_of!(PageHeader, last_insert) == PAGE_LAST_INSERT);
    assert!(offset_of!(PageHeader, direction) == PAGE_DIRECTION);
    assert!(offset_of!(PageHeader, n_direction) == PAGE_N_DIRECTION);
    assert!(offset_of!(PageHeader, n_recs) == PAGE_N_RECS);
    assert!(offset_of!(PageHeader, max_trx_id) == PAGE_MAX_TRX_ID);
    assert!(offset_of!(PageHeader, level) == PAGE_LEVEL);
    assert!(offset_of!(PageHeader, index_id) == PAGE_INDEX_ID);
    assert!(offset_of!(PageHeader, seg_leaf) == PAGE_BTR_SEG_LEAF);
    assert!(offset_of!(PageHeader, seg_top) == PAGE_BTR_SEG_TOP);
    assert!(size_of::<PageHeader>() == PAGE_DATA - PAGE_HEADER);
    assert!(offset_of!(IndexPage, fil) == 0);
    assert!(offset_of!(IndexPage, page) == PAGE_HEADER);
    assert!(size_of::<IndexPage>() == PAGE_DATA);
};

impl IndexPage {
    /// The headers of `page`, a slice that starts at a page. Panics if it
    /// is shorter than the headers (a programming error).
    #[inline]
    pub fn of(page: &[u8]) -> &Self {
        match Self::ref_from_prefix(page) {
            Ok((h, _)) => h,
            Err(_) => panic!("{} bytes are no index page", page.len()),
        }
    }
}

/// The end of a page in the prefix format, between the directory and the
/// FIL trailer.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct PageTail {
    /// What all keys of the page begin with, followed by zeros.
    pub shared: [u8; PAGE_SHARED_PREFIX_MAX],
    /// The length of the shared prefix.
    pub shared_len: u8,
    /// [`PAGE_UNFINISHED`], [`PAGE_TRUNCATED`] and [`PAGE_LOW_UNKNOWN`]; the
    /// other bits are 0.
    pub flags: u8,
    /// The length of the high key, which ends where the tail begins, or 0
    /// if there is none.
    pub high_key_len: U16,
    /// The size of the record header that the high key begins with. In the
    /// truncated format, where it has none, the number of bytes that are left
    /// out of each record ([`page_get_n_left_out`]).
    pub high_key_header: U16,
    /// The length of the rest of the low key, which ends where the high key
    /// begins. Always 0 on pages without [`PAGE_TRUNCATED`].
    pub low_key_len: U16,
}

/// The flag of a page whose right neighbour has no node pointer yet.
pub const PAGE_UNFINISHED: u8 = 1;
/// The page has the truncated format (docs/design/prefix-compression.md). Set
/// when the page is created, and never changed.
pub const PAGE_TRUNCATED: u8 = 2;
/// The page has a lower limit, but had no room to store it.
pub const PAGE_LOW_UNKNOWN: u8 = 4;
/// The longest high key: that of the longest node pointer, 3,072 bytes,
/// without the child page number.
pub const PAGE_HIGH_KEY_MAX: usize = 3072 - REC_NODE_PTR_SIZE;

/// The longest shared prefix.
pub const PAGE_SHARED_PREFIX_MAX: usize = 32;
/// Where the [`PageTail`] begins.
pub const PAGE_TAIL: usize = UNIV_PAGE_SIZE - PAGE_DIR - size_of::<PageTail>();

const _: () = assert!(PAGE_TAIL == 16336);

impl PageTail {
    /// The tail of `p`, a page in the prefix format.
    #[inline]
    pub fn of(p: &[u8]) -> &Self {
        match Self::ref_from_bytes(&p[PAGE_TAIL..UNIV_PAGE_SIZE - PAGE_DIR]) {
            Ok(t) => t,
            Err(_) => unreachable!("the range has the size of the struct"),
        }
    }

    /// The shared prefix.
    #[inline]
    pub fn shared_prefix(&self) -> &[u8] {
        let len = usize::from(self.shared_len).min(PAGE_SHARED_PREFIX_MAX);
        &self.shared[..len]
    }
}

/// `PAGE_OLD_INFIMUM`.
pub const PAGE_OLD_INFIMUM: usize = PAGE_DATA + 1 + REC_N_OLD_EXTRA_BYTES;
/// `PAGE_OLD_SUPREMUM`.
pub const PAGE_OLD_SUPREMUM: usize =
    PAGE_DATA + 2 + 2 * REC_N_OLD_EXTRA_BYTES + 8;
/// `PAGE_OLD_SUPREMUM_END`.
pub const PAGE_OLD_SUPREMUM_END: usize = PAGE_OLD_SUPREMUM + 9;
/// `PAGE_NEW_INFIMUM`.
pub const PAGE_NEW_INFIMUM: usize = PAGE_DATA + REC_N_NEW_EXTRA_BYTES;
/// `PAGE_NEW_SUPREMUM`.
pub const PAGE_NEW_SUPREMUM: usize = PAGE_DATA + 2 * REC_N_NEW_EXTRA_BYTES + 8;
/// `PAGE_NEW_SUPREMUM_END`.
pub const PAGE_NEW_SUPREMUM_END: usize = PAGE_NEW_SUPREMUM + 8;

/// The REDUNDANT infimum (kept for code written before COMPACT support).
pub const PAGE_INFIMUM: usize = PAGE_OLD_INFIMUM;
/// The REDUNDANT supremum.
pub const PAGE_SUPREMUM: usize = PAGE_OLD_SUPREMUM;
/// The end of the REDUNDANT supremum.
pub const PAGE_SUPREMUM_END: usize = PAGE_OLD_SUPREMUM_END;

/// `PAGE_HEAP_NO_INFIMUM`.
pub const PAGE_HEAP_NO_INFIMUM: usize = 0;
/// `PAGE_HEAP_NO_SUPREMUM`.
pub const PAGE_HEAP_NO_SUPREMUM: usize = 1;
/// `PAGE_HEAP_NO_USER_LOW`: the first heap number of a user record.
pub const PAGE_HEAP_NO_USER_LOW: usize = 2;

/// `PAGE_LEFT`.
pub const PAGE_LEFT: usize = 1;
/// `PAGE_RIGHT`.
pub const PAGE_RIGHT: usize = 2;
/// `PAGE_SAME_REC`.
pub const PAGE_SAME_REC: usize = 3;
/// `PAGE_SAME_PAGE`.
pub const PAGE_SAME_PAGE: usize = 4;
/// `PAGE_NO_DIRECTION`.
pub const PAGE_NO_DIRECTION: usize = 5;
/// The direction in a page that [`page_salvage_leaf`] has made. Such a page
/// is never written.
const PAGE_SALVAGED: u16 = 0xFFFF;

/// The data of the infimum record.
pub const INFIMUM_DATA: &[u8; 8] = b"infimum\0";
/// The data of the REDUNDANT supremum record (9 bytes with the NUL; the
/// COMPACT one has 8).
pub const SUPREMUM_DATA: &[u8; 9] = b"supremum\0";

/// `PAGE_DIR_SLOT_MAX_N_OWNED`.
pub const PAGE_DIR_SLOT_MAX_N_OWNED: usize = 8;
/// `PAGE_DIR_SLOT_MIN_N_OWNED`.
pub const PAGE_DIR_SLOT_MIN_N_OWNED: usize = 4;
/// `PAGE_DIR`: the directory ends this many bytes before the page end.
pub const PAGE_DIR: usize = FIL_PAGE_DATA_END;
/// `PAGE_DIR_SLOT_SIZE`.
pub const PAGE_DIR_SLOT_SIZE: usize = 2;
/// The size of a slot in the prefix format: 4 bytes of the key, then the
/// pointer.
pub const PAGE_DIR_PREFIX_SLOT_SIZE: usize = 4 + PAGE_DIR_SLOT_SIZE;

// ---------------------------------------------------------------------------
// Small helpers.

#[inline]
fn rd2(p: &[u8], off: usize) -> usize {
    u16::from_be_bytes([p[off], p[off + 1]]) as usize
}

#[inline]
fn wr2(p: &mut [u8], off: usize, v: usize) {
    p[off..off + 2].copy_from_slice(&(v as u16).to_be_bytes());
}

#[inline]
fn corrupt<T>(what: &str) -> Result<T, DbErr> {
    tracing::error!("page corruption: {what}");
    Err(DbErr::Corruption)
}

// ---------------------------------------------------------------------------
// Page header.

/// `page_header_get_field`.
#[inline]
pub fn page_header_get_field(p: &[u8], field: usize) -> usize {
    rd2(p, PAGE_HEADER + field)
}

/// `page_header_set_field`.
#[inline]
pub fn page_header_set_field(p: &mut [u8], field: usize, v: usize) {
    wr2(p, PAGE_HEADER + field, v)
}

/// `page_header_set_field` with a compressed page: the field is also
/// copied to the uncompressed page header of `page_zip` (not logged, as
/// `page_zip_write_header(.., NULL)` in 1.0.6).
#[inline]
pub fn page_header_set_field_zip(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    field: usize,
    v: usize,
) {
    page_header_set_field(p, field, v);
    if let Some(z) = page_zip {
        let o = PAGE_HEADER + field;
        z.data[o..o + 2].copy_from_slice(&p[o..o + 2]);
    }
}

/// `page_is_comp`.
#[inline]
pub fn page_is_comp(p: &[u8]) -> bool {
    IndexPage::of(p).page.n_heap.get() & 0x8000 != 0
}

/// Whether the page has the prefix format.
#[inline]
pub fn page_has_prefixes(p: &[u8]) -> bool {
    IndexPage::of(p).page.n_heap.get() & 0x4000 != 0
}

/// `page_dir_get_n_heap`.
#[inline]
pub fn page_dir_get_n_heap(p: &[u8]) -> usize {
    usize::from(IndexPage::of(p).page.n_heap.get()) & 0x3FFF
}

/// `page_dir_set_n_heap`: keeps the format flags.
#[inline]
pub fn page_dir_set_n_heap(p: &mut [u8], n: usize) {
    let flags = usize::from(IndexPage::of(p).page.n_heap.get()) & 0xC000;
    set!(Unlogged(p), IndexPage, page.n_heap, (flags | n) as u16);
}

/// `page_dir_set_n_heap` with a compressed page.
#[inline]
pub fn page_dir_set_n_heap_zip(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    n: usize,
) {
    let flags = usize::from(IndexPage::of(p).page.n_heap.get()) & 0xC000;
    page_header_set_field_zip(p, page_zip, PAGE_N_HEAP, flags | n);
}

/// `page_get_n_recs`.
#[inline]
pub fn page_get_n_recs(p: &[u8]) -> usize {
    usize::from(IndexPage::of(p).page.n_recs.get())
}

/// `page_dir_get_n_slots`.
#[inline]
pub fn page_dir_get_n_slots(p: &[u8]) -> usize {
    usize::from(IndexPage::of(p).page.n_dir_slots.get())
}

/// `page_dir_set_n_slots`.
#[inline]
pub fn page_dir_set_n_slots(p: &mut [u8], n: usize) {
    set!(Unlogged(p), IndexPage, page.n_dir_slots, n as u16)
}

/// `page_dir_set_n_slots` with a compressed page.
#[inline]
pub fn page_dir_set_n_slots_zip(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    n: usize,
) {
    page_header_set_field_zip(p, page_zip, PAGE_N_DIR_SLOTS, n)
}

/// `btr_page_get_level_low`.
#[inline]
pub fn page_get_level(p: &[u8]) -> usize {
    usize::from(IndexPage::of(p).page.level.get())
}

/// `btr_page_set_level` (unlogged).
#[inline]
pub fn page_set_level(p: &mut [u8], level: usize) {
    set!(Unlogged(p), IndexPage, page.level, level as u16)
}

/// `page_is_leaf`.
#[inline]
pub fn page_is_leaf(p: &[u8]) -> bool {
    page_get_level(p) == 0
}

/// `btr_page_get_index_id`.
#[inline]
pub fn page_get_index_id(p: &[u8]) -> u64 {
    IndexPage::of(p).page.index_id.get()
}

/// `btr_page_set_index_id` (unlogged).
#[inline]
pub fn page_set_index_id(p: &mut [u8], id: u64) {
    set!(Unlogged(p), IndexPage, page.index_id, id);
}

/// `page_get_max_trx_id`.
#[inline]
pub fn page_get_max_trx_id(p: &[u8]) -> TrxId {
    TrxId(IndexPage::of(p).page.max_trx_id.get())
}

/// `page_set_max_trx_id`.
#[inline]
pub fn page_set_max_trx_id(p: &mut [u8], id: TrxId) {
    set!(Unlogged(p), IndexPage, page.max_trx_id, id.0);
}

/// `page_update_max_trx_id`: raises `PAGE_MAX_TRX_ID` to `id`.
#[inline]
pub fn page_update_max_trx_id(p: &mut [u8], id: TrxId) {
    if page_get_max_trx_id(p) < id {
        page_set_max_trx_id(p, id);
    }
}

/// `page_set_max_trx_id` with an mtr (`mlog_write_dulint`,
/// `MLOG_8BYTES`).
pub fn page_set_max_trx_id_logged(
    p: &mut [u8],
    id: TrxId,
    r: &mut dyn PageRedo,
) {
    mlog_write_u64(p, r, PAGE_HEADER + PAGE_MAX_TRX_ID, id.0);
}

/// `page_update_max_trx_id` with an mtr.
pub fn page_update_max_trx_id_logged(
    p: &mut [u8],
    id: TrxId,
    r: &mut dyn PageRedo,
) {
    if page_get_max_trx_id(p) < id {
        page_set_max_trx_id_logged(p, id, r);
    }
}

/// `btr_page_set_level` with an mtr (`MLOG_2BYTES`).
pub fn page_set_level_logged(
    p: &mut [u8],
    level: usize,
    r: &mut dyn PageRedo,
) {
    mlog_write_u16(p, r, PAGE_HEADER + PAGE_LEVEL, level as u16);
}

/// `btr_page_set_index_id` with an mtr (`MLOG_8BYTES`).
pub fn page_set_index_id_logged(p: &mut [u8], id: u64, r: &mut dyn PageRedo) {
    mlog_write_u64(p, r, PAGE_HEADER + PAGE_INDEX_ID, id);
}

/// `btr_page_set_index_id` on a page that may be compressed: with
/// `page_zip`, the field is copied to the compressed page and logged as
/// `MLOG_ZIP_WRITE_HEADER`; otherwise logged as `MLOG_8BYTES`.
///
/// ref: include/btr0btr.ic `btr_page_set_index_id`.
pub fn page_set_index_id_zip(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    id: u64,
    r: &mut dyn PageRedo,
) {
    match page_zip {
        Some(z) => {
            page_set_index_id(p, id);
            page_zip_write_header(
                z,
                p,
                PAGE_HEADER + PAGE_INDEX_ID,
                8,
                Some(r),
            );
        }
        None => page_set_index_id_logged(p, id, r),
    }
}

/// `page_set_max_trx_id` on a page that may be compressed: with
/// `page_zip`, the field is copied to the compressed page and logged as
/// `MLOG_ZIP_WRITE_HEADER`; otherwise logged as `MLOG_8BYTES`.
///
/// ref: page/page0page.c `page_set_max_trx_id`.
pub fn page_set_max_trx_id_zip(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    id: TrxId,
    r: &mut dyn PageRedo,
) {
    match page_zip {
        Some(z) => {
            page_set_max_trx_id(p, id);
            page_zip_write_header(
                z,
                p,
                PAGE_HEADER + PAGE_MAX_TRX_ID,
                8,
                Some(r),
            );
        }
        None => page_set_max_trx_id_logged(p, id, r),
    }
}

/// `page_update_max_trx_id` on a page that may be compressed.
///
/// ref: include/page0page.ic `page_update_max_trx_id`.
pub fn page_update_max_trx_id_zip(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    id: TrxId,
    r: &mut dyn PageRedo,
) {
    if page_get_max_trx_id(p) < id {
        page_set_max_trx_id_zip(p, page_zip, id, r);
    }
}

/// `page_header_reset_last_insert` with an mtr: `MLOG_ZIP_WRITE_HEADER`
/// on a compressed page, `MLOG_2BYTES` otherwise.
///
/// ref: include/page0page.ic `page_header_reset_last_insert`.
pub fn page_header_reset_last_insert_logged(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    r: &mut dyn PageRedo,
) {
    let o = PAGE_HEADER + PAGE_LAST_INSERT;
    match page_zip {
        Some(z) => {
            wr2(p, o, 0);
            page_zip_write_header(z, p, o, 2, Some(r));
        }
        None => mlog_write_u16(p, r, o, 0),
    }
}

/// `page_header_reset_last_insert`.
pub fn page_header_reset_last_insert(p: &mut [u8]) {
    let mut w = Unlogged(p);
    set!(w, IndexPage, page.last_insert, 0u16);
    set!(w, IndexPage, page.direction, PAGE_NO_DIRECTION as u16);
    set!(w, IndexPage, page.n_direction, 0u16);
}

/// `page_get_infimum_offset`.
#[inline]
pub fn page_get_infimum_rec(p: &[u8]) -> usize {
    if page_is_comp(p) { PAGE_NEW_INFIMUM } else { PAGE_OLD_INFIMUM }
}

/// `page_get_supremum_offset`.
#[inline]
pub fn page_get_supremum_rec(p: &[u8]) -> usize {
    if page_is_comp(p) { PAGE_NEW_SUPREMUM } else { PAGE_OLD_SUPREMUM }
}

/// `page_rec_is_infimum_low`.
#[inline]
pub fn page_rec_is_infimum(rec: usize) -> bool {
    rec == PAGE_NEW_INFIMUM || rec == PAGE_OLD_INFIMUM
}

/// `page_rec_is_supremum_low`.
#[inline]
pub fn page_rec_is_supremum(rec: usize) -> bool {
    rec == PAGE_NEW_SUPREMUM || rec == PAGE_OLD_SUPREMUM
}

/// `page_rec_is_user_rec_low`.
#[inline]
pub fn page_rec_is_user_rec(rec: usize) -> bool {
    !page_rec_is_infimum(rec) && !page_rec_is_supremum(rec)
}

/// `page_rec_get_heap_no`.
#[inline]
pub fn page_rec_get_heap_no(p: &[u8], rec: usize) -> usize {
    rec_get_heap_no(p, rec, page_is_comp(p))
}

/// The smallest offset a record origin can have on a page of this format.
#[inline]
fn min_rec_offset(comp: bool) -> usize {
    if comp { PAGE_NEW_INFIMUM } else { PAGE_OLD_INFIMUM }
}

/// Checks that `rec` can be a record origin on the page.
#[inline]
fn check_rec(rec: usize, comp: bool) -> Result<usize, DbErr> {
    if rec < min_rec_offset(comp) || rec >= UNIV_PAGE_SIZE - PAGE_DIR {
        return corrupt("record offset out of range");
    }
    Ok(rec)
}

/// `page_rec_get_next`: the successor of `rec` (not the supremum).
#[inline]
pub fn page_rec_get_next(p: &[u8], rec: usize) -> Result<usize, DbErr> {
    let comp = page_is_comp(p);
    let next = rec_get_next_offs(p, rec, comp);
    if next == 0 {
        return corrupt("next of the supremum");
    }
    check_rec(next, comp)
}

/// `page_rec_set_next`.
#[inline]
pub fn page_rec_set_next(p: &mut [u8], rec: usize, next: usize) {
    let comp = page_is_comp(p);
    rec_set_next_offs(p, rec, comp, next);
}

// ---------------------------------------------------------------------------
// Directory.

/// Where the directory of a page is, which depends on its format. A loop
/// over slots asks for the format only once with this.
#[derive(Debug, Clone, Copy)]
pub struct PageDir {
    /// The end of slot 0.
    end: usize,
    slot_size: usize,
}

impl PageDir {
    /// The directory of `p`.
    #[inline]
    pub fn of(p: &[u8]) -> Self {
        if page_has_prefixes(p) {
            let tail = PageTail::of(p);
            let limits = usize::from(tail.high_key_len.get())
                + usize::from(tail.low_key_len.get());
            Self {
                end: PAGE_TAIL.saturating_sub(limits),
                slot_size: PAGE_DIR_PREFIX_SLOT_SIZE,
            }
        } else {
            Self {
                end: UNIV_PAGE_SIZE - PAGE_DIR,
                slot_size: PAGE_DIR_SLOT_SIZE,
            }
        }
    }

    /// The page offset of slot `n`.
    #[inline]
    pub fn nth_slot(self, n: SlotId) -> usize {
        self.end - (n + 1) * self.slot_size
    }

    /// The record that slot `n` of `p` points to. The pointer is at the
    /// end of the slot.
    #[inline]
    pub fn slot_get_rec(self, p: &[u8], n: SlotId) -> usize {
        rd2(p, self.end - n * self.slot_size - PAGE_DIR_SLOT_SIZE)
    }

    /// The number of slots that fit on a page.
    #[inline]
    pub fn max_slots(self) -> usize {
        self.end / self.slot_size
    }
}

/// The size of a directory slot of `p`.
#[inline]
pub fn page_dir_slot_size(p: &[u8]) -> usize {
    PageDir::of(p).slot_size
}

/// `page_dir_get_nth_slot`: the page offset of slot `n` of `p`.
#[inline]
pub fn page_dir_get_nth_slot(p: &[u8], n: SlotId) -> usize {
    PageDir::of(p).nth_slot(n)
}

/// `page_dir_slot_get_rec`.
#[inline]
pub fn page_dir_slot_get_rec(p: &[u8], n: SlotId) -> usize {
    PageDir::of(p).slot_get_rec(p, n)
}

/// `page_dir_slot_set_rec`. In the prefix format, the slot also gets the
/// prefix of the record's key.
#[inline]
pub fn page_dir_slot_set_rec(
    p: &mut [u8],
    n: SlotId,
    rec: usize,
    index: &IndexDef,
) -> Result<(), DbErr> {
    page_dir_slot_set_ptr(p, n, rec);
    if page_has_prefixes(p) {
        page_dir_slot_set_prefix(p, n, index)?;
    }
    Ok(())
}

/// [`page_dir_slot_set_rec`] without the prefix: for infimum and supremum
/// on a new page, or if [`page_dir_set_prefixes`] follows.
#[inline]
pub(crate) fn page_dir_slot_set_ptr(p: &mut [u8], n: SlotId, rec: usize) {
    let end = page_dir_get_nth_slot(p, n) + page_dir_slot_size(p);
    wr2(p, end - PAGE_DIR_SLOT_SIZE, rec)
}

/// The key of the user record `rec`: the fields that are unique in the
/// tree, which are stored back to back. What follows them must not be used
/// as a key, because it changes in place (`DB_TRX_ID`).
/// If the page leaves out the beginning, only the rest, which is what the
/// shared prefix and the slots are about.
pub(crate) fn page_rec_stored_key<'a>(
    p: &'a [u8],
    rec: usize,
    index: &IndexDef,
) -> Result<&'a [u8], DbErr> {
    rec_key_len(p, rec, index, index.n_unique_in_tree())
        .and_then(|len| len.checked_sub(page_left_out(p).len()))
        .and_then(|len| p.get(rec..rec + len))
        .map_or_else(|| corrupt("length of a key"), Ok)
}

/// The prefix in the slot of a record with `key`: the 4 bytes after the
/// first `shared` ones, filled up with zeros.
fn key_prefix(key: &[u8], shared: usize) -> [u8; 4] {
    let mut prefix = [0; 4];
    for (to, from) in prefix.iter_mut().zip(key.iter().skip(shared)) {
        *to = *from;
    }
    prefix
}

/// Writes the prefix of slot `n` for the record that it points to. It is 0
/// for infimum and supremum.
fn page_dir_slot_set_prefix(
    p: &mut [u8],
    n: SlotId,
    index: &IndexDef,
) -> Result<(), DbErr> {
    let rec = page_dir_slot_get_rec(p, n);
    let shared = PageTail::of(p).shared_prefix().len();
    let prefix = if page_rec_is_user_rec(rec) {
        let key = page_rec_stored_key(p, rec, index)?;
        #[cfg(test)]
        let key =
            if is_planted(Plant::PrefixBehindKey) { &p[rec..] } else { key };
        key_prefix(key, shared)
    } else {
        [0; 4]
    };
    let slot = page_dir_get_nth_slot(p, n);
    p[slot..slot + 4].copy_from_slice(&prefix);
    Ok(())
}

/// Writes the prefixes of all slots.
pub(crate) fn page_dir_set_prefixes(
    p: &mut [u8],
    index: &IndexDef,
) -> Result<(), DbErr> {
    (1..page_dir_get_n_slots(p) - 1)
        .try_for_each(|n| page_dir_slot_set_prefix(p, n, index))
}

/// Makes the shared prefix of a page in the prefix format right for `rec`,
/// which is about to join the record list. The `first` record sets it to
/// its own key, and any other one can only cut it. So the result doesn't
/// depend on the order of the records. Returns whether it was cut: then
/// the prefixes of all slots are wrong ([`page_dir_set_prefixes`]).
pub(crate) fn page_shared_prefix_add(
    p: &mut [u8],
    rec: usize,
    index: &IndexDef,
    first: bool,
) -> Result<bool, DbErr> {
    let key = page_rec_stored_key(p, rec, index)?;
    let old = PageTail::of(p).shared_prefix();
    let len = if first {
        key.len().min(PAGE_SHARED_PREFIX_MAX)
    } else {
        cmp_key(key, old).1
    };
    if !first && len == old.len() {
        return Ok(false);
    }
    let mut shared = [0; PAGE_SHARED_PREFIX_MAX];
    shared[..len].copy_from_slice(&key[..len]);
    p[PAGE_TAIL..PAGE_TAIL + PAGE_SHARED_PREFIX_MAX].copy_from_slice(&shared);
    let mut w = Unlogged(p);
    let mut tail = w.sub(PAGE_TAIL, size_of::<PageTail>());
    set!(tail, PageTail, shared_len, len as u8);
    Ok(!first)
}

/// `page_dir_slot_get_n_owned`.
#[inline]
pub fn page_dir_slot_get_n_owned(p: &[u8], n: SlotId) -> usize {
    rec_get_n_owned(p, page_dir_slot_get_rec(p, n), page_is_comp(p))
}

/// `page_dir_slot_set_n_owned`: with `page_zip` (COMPACT only), the
/// "owned" flag in the dense directory follows.
#[inline]
pub fn page_dir_slot_set_n_owned(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    n: SlotId,
    n_owned: usize,
) {
    let rec = page_dir_slot_get_rec(p, n);
    if page_is_comp(p) {
        rec_set_n_owned_new(p, page_zip, rec, n_owned);
    } else {
        debug_assert!(page_zip.is_none());
        rec_set_n_owned(p, rec, false, n_owned);
    }
}

/// `page_dir_calc_reserved_space`: the directory space that `n_recs`
/// records can need on `p`.
#[inline]
pub fn page_dir_calc_reserved_space(p: &[u8], n_recs: usize) -> usize {
    page_dir_calc_reserved_space_low(page_dir_slot_size(p), n_recs)
}

/// [`page_dir_calc_reserved_space`] without a page, for slots of
/// `slot_size` bytes.
#[inline]
pub fn page_dir_calc_reserved_space_low(
    slot_size: usize,
    n_recs: usize,
) -> usize {
    (slot_size * n_recs).div_ceil(PAGE_DIR_SLOT_MIN_N_OWNED)
}

/// `page_rec_find_owner_rec`.
pub fn page_rec_find_owner_rec(
    p: &[u8],
    mut rec: usize,
) -> Result<usize, DbErr> {
    let comp = page_is_comp(p);
    let mut steps = 0;
    while rec_get_n_owned(p, rec, comp) == 0 {
        rec = page_rec_get_next(p, rec)?;
        steps += 1;
        if steps > UNIV_PAGE_SIZE {
            return corrupt("owner loop");
        }
    }
    Ok(rec)
}

/// `page_dir_find_owner_slot`.
pub fn page_dir_find_owner_slot(
    p: &[u8],
    rec: usize,
) -> Result<SlotId, DbErr> {
    let owner = page_rec_find_owner_rec(p, rec)?;
    let n_slots = page_dir_get_n_slots(p);
    (0..n_slots)
        .rev()
        .find(|&s| page_dir_slot_get_rec(p, s) == owner)
        .map_or_else(|| corrupt("no dir slot owns the record"), Ok)
}

/// `page_rec_get_prev`: the predecessor of `rec` (not the infimum).
pub fn page_rec_get_prev(p: &[u8], rec: usize) -> Result<usize, DbErr> {
    if page_rec_is_infimum(rec) {
        return corrupt("prev of the infimum");
    }
    let slot_no = page_dir_find_owner_slot(p, rec)?;
    if slot_no == 0 {
        return corrupt("record owned by slot 0");
    }
    let mut rec2 = page_dir_slot_get_rec(p, slot_no - 1);
    let mut prev = None;
    let mut steps = 0;
    while rec2 != rec {
        prev = Some(rec2);
        rec2 = page_rec_get_next(p, rec2)?;
        steps += 1;
        if steps > UNIV_PAGE_SIZE {
            return corrupt("prev loop");
        }
    }
    prev.map_or_else(|| corrupt("no predecessor"), Ok)
}

/// `page_dir_delete_slot`: merges slot `slot_no` into the next one.
pub fn page_dir_delete_slot(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    slot_no: SlotId,
) {
    let n_slots = page_dir_get_n_slots(p);
    debug_assert!(slot_no > 0 && slot_no + 1 < n_slots);
    debug_assert!(page_zip.is_none() || page_is_comp(p));
    let n_owned = page_dir_slot_get_n_owned(p, slot_no);
    page_dir_slot_set_n_owned(p, page_zip.as_deref_mut(), slot_no, 0);
    let up = page_dir_slot_get_n_owned(p, slot_no + 1);
    page_dir_slot_set_n_owned(
        p,
        page_zip.as_deref_mut(),
        slot_no + 1,
        n_owned + up,
    );
    let last = page_dir_get_nth_slot(p, n_slots - 1);
    let slot_size = page_dir_slot_size(p);
    p.copy_within(last..page_dir_get_nth_slot(p, slot_no), last + slot_size);
    p[last..last + slot_size].fill(0);
    page_dir_set_n_slots_zip(p, page_zip, n_slots - 1);
}

/// `page_dir_add_slot`: makes room for a new slot above `start`.
pub fn page_dir_add_slot(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    start: SlotId,
) {
    let n_slots = page_dir_get_n_slots(p);
    debug_assert!(start < n_slots - 1);
    page_dir_set_n_slots_zip(p, page_zip, n_slots + 1);
    let dst = page_dir_get_nth_slot(p, n_slots);
    let slot_size = page_dir_slot_size(p);
    let len = (n_slots - 1 - start) * slot_size;
    p.copy_within(dst + slot_size..dst + slot_size + len, dst);
}

/// `page_dir_split_slot`: splits a slot that owns
/// `PAGE_DIR_SLOT_MAX_N_OWNED + 1` records.
pub fn page_dir_split_slot(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    slot_no: SlotId,
    index: &IndexDef,
) -> Result<(), DbErr> {
    debug_assert!(slot_no > 0);
    debug_assert!(page_zip.is_none() || page_is_comp(p));
    let n_owned = page_dir_slot_get_n_owned(p, slot_no);
    let mut rec = page_dir_slot_get_rec(p, slot_no - 1);
    for _ in 0..n_owned / 2 {
        rec = page_rec_get_next(p, rec)?;
    }
    page_dir_add_slot(p, page_zip.as_deref_mut(), slot_no - 1);
    page_dir_slot_set_rec(p, slot_no, rec, index)?;
    page_dir_slot_set_n_owned(
        p,
        page_zip.as_deref_mut(),
        slot_no,
        n_owned / 2,
    );
    page_dir_slot_set_n_owned(p, page_zip, slot_no + 1, n_owned - n_owned / 2);
    Ok(())
}

/// `page_dir_balance_slot`: a slot with too few records takes one from
/// the next slot, or merges with it.
pub fn page_dir_balance_slot(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    slot_no: SlotId,
    index: &IndexDef,
) -> Result<(), DbErr> {
    debug_assert!(slot_no > 0);
    debug_assert!(page_zip.is_none() || page_is_comp(p));
    if slot_no == page_dir_get_n_slots(p) - 1 {
        return Ok(());
    }
    let n_owned = page_dir_slot_get_n_owned(p, slot_no);
    let up_n_owned = page_dir_slot_get_n_owned(p, slot_no + 1);
    if up_n_owned > PAGE_DIR_SLOT_MIN_N_OWNED {
        let comp = page_is_comp(p);
        let old_rec = page_dir_slot_get_rec(p, slot_no);
        let new_rec = page_rec_get_next(p, old_rec)?;
        if comp {
            rec_set_n_owned_new(p, page_zip.as_deref_mut(), old_rec, 0);
            rec_set_n_owned_new(
                p,
                page_zip.as_deref_mut(),
                new_rec,
                n_owned + 1,
            );
        } else {
            rec_set_n_owned(p, old_rec, false, 0);
            rec_set_n_owned(p, new_rec, false, n_owned + 1);
        }
        page_dir_slot_set_rec(p, slot_no, new_rec, index)?;
        page_dir_slot_set_n_owned(p, page_zip, slot_no + 1, up_n_owned - 1);
    } else {
        page_dir_delete_slot(p, page_zip, slot_no);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The high key and the low key.

/// The upper limit of a page in the prefix format: a node pointer without
/// its last field, the child page number. In its header, `n_owned`, the
/// heap number and `next` are 0. In the truncated format it is only the bytes
/// of the key, and `header` is 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighKey<'a> {
    /// The header and the key fields.
    pub bytes: &'a [u8],
    /// The size of the header, so where the key begins in `bytes`.
    pub header: usize,
}

/// The bytes and the size of the header of the [`HighKey`] that is equal to
/// the node pointer `node_ptr`.
pub fn page_build_high_key(
    index: &IndexDef,
    node_ptr: &DTuple,
) -> Result<(Vec<u8>, usize), DbErr> {
    let (mut b, rec) = rec_convert_dtuple_to_owned(index, node_ptr, 0)?;
    rec_set_n_owned(&mut b, rec, true, 0);
    rec_set_heap_no(&mut b, rec, true, 0);
    rec_set_next_offs(&mut b, rec, true, 0);
    b.truncate(b.len() - REC_NODE_PTR_SIZE);
    Ok((b, rec))
}

/// The high key of `p`, a page in the prefix format. The last page of a
/// level has none.
#[inline]
pub fn page_get_high_key(p: &[u8]) -> Option<HighKey<'_>> {
    let tail = PageTail::of(p);
    let len = usize::from(tail.high_key_len.get());
    let bytes = &p[PAGE_TAIL.checked_sub(len).filter(|_| len > 0)?..PAGE_TAIL];
    let header = match tail.flags & PAGE_TRUNCATED {
        0 => tail.high_key_header.get().into(),
        _ => 0,
    };
    Some(HighKey { bytes, header })
}

/// Whether `p` has the truncated format: the prefix format, but with both
/// limits, which are strings of bytes. `page_has_prefixes` is true, too.
#[inline]
pub fn page_is_truncated(p: &[u8]) -> bool {
    page_has_prefixes(p) && PageTail::of(p).flags & PAGE_TRUNCATED != 0
}

/// `P`: how many bytes at the beginning of its key are left out of each record
/// of `p`. They are the first bytes of the high key.
#[inline]
pub fn page_get_n_left_out(p: &[u8]) -> usize {
    if page_is_truncated(p) {
        PageTail::of(p).high_key_header.get().into()
    } else {
        0
    }
}

/// The lower limit of a page, or what is known of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LowKey {
    /// No key of the page is below these bytes. Empty if there is no limit.
    pub bytes: Vec<u8>,
    /// Whether the limit is longer than `bytes`, because it had no room.
    pub cut: bool,
}

impl LowKey {
    /// What stays of the low key on a page with the high key `high` that has
    /// no room for all of it: the bytes that both have in common. They may
    /// still be left out of the records, because they are in the high key.
    pub fn without_room(&self, high: &[u8]) -> Self {
        let n =
            self.bytes.iter().zip(high).take_while(|(a, b)| a == b).count();
        LowKey { bytes: self.bytes[..n].to_vec(), cut: true }
    }
}

/// The low key of `p`: the high key of its left neighbour. The first page of a
/// level has none, and pages that aren't truncated don't store it.
pub fn page_get_low_key(p: &[u8]) -> LowKey {
    if !page_is_truncated(p) {
        return LowKey::default();
    }
    let tail = PageTail::of(p);
    let [high, rest] = [tail.high_key_len, tail.low_key_len]
        .map(|len| usize::from(len.get()));
    let high_at = PAGE_TAIL.saturating_sub(high);
    let left_out =
        &p[high_at..(high_at + page_get_n_left_out(p)).min(PAGE_TAIL)];
    let rest = &p[high_at.saturating_sub(rest)..high_at];
    LowKey {
        bytes: [left_out, rest].concat(),
        cut: tail.flags & PAGE_LOW_UNKNOWN != 0,
    }
}

/// The offset of the key of the high key on a page that isn't truncated. The
/// functions that compare a key with a record take it like a record.
#[inline]
pub fn page_get_high_key_rec(p: &[u8]) -> Option<usize> {
    debug_assert!(!page_is_truncated(p));
    page_get_high_key(p).map(|k| PAGE_TAIL - k.bytes.len() + k.header)
}

/// Whether the right neighbour of `p`, a page in the prefix format, has no
/// node pointer yet.
#[inline]
pub fn page_is_unfinished(p: &[u8]) -> bool {
    PageTail::of(p).flags & PAGE_UNFINISHED != 0
}

/// Sets the high key and the flags of a page in the prefix format, and
/// moves the directory. Returns `false`, with nothing changed, if there is
/// no room above the heap. Reorganising the page can give that room. The
/// directory keeps its reserve, or it could happen that the page can't be
/// reorganised any more.
pub fn page_set_high_key(
    p: &mut [u8],
    key: Option<HighKey<'_>>,
    flags: u8,
) -> bool {
    debug_assert!(page_has_prefixes(p) && !page_is_truncated(p));
    let HighKey { bytes, header } =
        key.unwrap_or(HighKey { bytes: &[], header: 0 });
    let old = PageDir::of(p);
    let new = PageDir { end: PAGE_TAIL - bytes.len(), ..old };
    if !page_move_dir(p, old, new) {
        return false;
    }
    p[new.end..PAGE_TAIL].copy_from_slice(bytes);
    let mut w = Unlogged(p);
    let mut tail = w.sub(PAGE_TAIL, size_of::<PageTail>());
    set!(tail, PageTail, flags, flags);
    set!(tail, PageTail, high_key_len, bytes.len() as u16);
    set!(tail, PageTail, high_key_header, header as u16);
    true
}

/// Moves the directory of `p` from `old` to `new`, if there is room above the
/// heap. It keeps its reserve.
fn page_move_dir(p: &mut [u8], old: PageDir, new: PageDir) -> bool {
    let heap_top = usize::from(IndexPage::of(p).page.heap_top.get());
    // The slots of infimum and supremum aren't part of the reserve.
    let used =
        heap_top + page_dir_calc_reserved_space(p, page_dir_get_n_heap(p) - 2);
    if used > new.nth_slot(1) {
        return false;
    }
    let first = old.nth_slot(page_dir_get_n_slots(p) - 1);
    p.copy_within(first..old.end, new.end - (old.end - first));
    true
}

/// [`page_set_high_key`], described to `r` by `MLOG_PAGE_SET_HIGH_KEY` if
/// there was room.
pub fn page_set_high_key_logged(
    p: &mut [u8],
    key: Option<HighKey<'_>>,
    flags: u8,
    r: &mut dyn PageRedo,
) -> bool {
    let done = page_set_high_key(p, key, flags);
    if done && r.enabled() {
        let key = key.unwrap_or(HighKey { bytes: &[], header: 0 });
        r.log(
            MlogType::MLogPageSetHighKey,
            MlogBody::SetHighKey {
                flags,
                header: key.header as u16,
                data: key.bytes.to_vec(),
            },
        );
    }
    done
}

/// How many bytes the records of a page with these limits leave out: what both
/// limits begin with, because all keys between them begin with it, too.
pub fn limits_left_out(low: &LowKey, high: &[u8]) -> usize {
    cmp_key(&low.bytes, high).1
}

/// Sets both limits of a truncated page and whether its split is unfinished.
/// If its records have to leave out more or less than before, they are laid
/// out anew: then the result has their heap numbers before and after, for the
/// record locks, and otherwise it is empty. `None` means that there is no
/// room, and nothing has changed. Reorganising the page can give that room, if
/// the result fits at all ([`page_limits_fit`]).
pub fn page_set_limits(
    p: &mut [u8],
    index: &IndexDef,
    low: &LowKey,
    high: &[u8],
    unfinished: bool,
) -> Result<Option<ReorgMap>, DbErr> {
    debug_assert!(page_is_truncated(p));
    let n_left_out = limits_left_out(low, high);
    let left_out = &high[..n_left_out];
    let n_recs = page_get_n_recs(p);
    // If the first and the last key begin with these bytes, all keys do.
    if n_recs > 0 && page_left_out(p) != left_out {
        let first = page_rec_get_next(p, page_get_infimum_rec(p))?;
        let last = page_rec_get_prev(p, page_get_supremum_rec(p))?;
        for rec in [first, last] {
            let key = page_rec_stored_key(p, rec, index)?;
            if ![page_left_out(p), key].concat().starts_with(left_out) {
                return corrupt("a key doesn't begin as both limits do");
            }
        }
    }
    if n_left_out == page_get_n_left_out(p) {
        let done = page_write_limits(p, low, high, unfinished);
        return Ok(done.then(ReorgMap::new));
    }
    let size = page_get_whole_data_size(p);
    if !page_limits_fit(p, low, high, size, n_recs) {
        return Ok(None);
    }
    let temp = p.to_vec();
    let map = page_lay_out_truncated(p, &temp, index, low, high, unfinished);
    if map.is_err() {
        p.copy_from_slice(&temp);
    }
    map.map(Some)
}

/// The bytes that the user records of `p` have with their whole keys.
pub fn page_get_whole_data_size(p: &[u8]) -> usize {
    page_get_data_size(p) + page_get_n_recs(p) * page_get_n_left_out(p)
}

/// Whether a truncated page has room for these limits and `n_recs` records
/// that have `whole_size` bytes with their whole keys, once it is laid out
/// anew.
pub fn page_limits_fit(
    p: &[u8],
    low: &LowKey,
    high: &[u8],
    whole_size: usize,
    n_recs: usize,
) -> bool {
    let n_left_out = limits_left_out(low, high);
    let rest = if low.cut { 0 } else { low.bytes.len() - n_left_out };
    let need = whole_size - n_recs * n_left_out
        + page_dir_calc_reserved_space(p, n_recs)
        + high.len()
        + rest;
    need <= page_get_space_without_limits(p)
}

/// Makes `p` a page with these limits and the records of `temp`, which is
/// equal to it. After an error, `p` is only half done.
pub(crate) fn page_lay_out_truncated(
    p: &mut [u8],
    temp: &[u8],
    index: &IndexDef,
    low: &LowKey,
    high: &[u8],
    unfinished: bool,
) -> Result<ReorgMap, DbErr> {
    page_create_truncated(p)?;
    if !page_write_limits(p, low, high, unfinished) {
        return corrupt("limits without room on an empty page");
    }
    let infimum = page_get_infimum_rec(temp);
    page_copy_rec_list_end_no_locks(p, temp, infimum, index)?;
    #[cfg(test)]
    if is_planted(Plant::RebuildForgetsDeleteMarks) {
        for rec in page_get_user_recs(p)? {
            crate::rem::rem0rec::rec_set_deleted_flag(p, rec, true, false);
        }
    }
    if index.is_sec_or_ibuf() && page_is_leaf(p) {
        // As in `btr_page_reorganize_block`.
        page_set_max_trx_id(p, page_get_max_trx_id(temp));
    }
    page_reorg_map(temp, p)
}

/// Writes the tail and moves the directory, for records that already leave out
/// what these limits have in common. Returns `false`, with nothing changed, if
/// there is no room above the heap.
fn page_write_limits(
    p: &mut [u8],
    low: &LowKey,
    high: &[u8],
    unfinished: bool,
) -> bool {
    let n_left_out = limits_left_out(low, high);
    // The first bytes are in the high key. A low key that is cut has no others.
    let rest: &[u8] = if low.cut { &[] } else { &low.bytes[n_left_out..] };
    let old = PageDir::of(p);
    let high_at = PAGE_TAIL - high.len();
    let new = PageDir { end: high_at - rest.len(), ..old };
    if !page_move_dir(p, old, new) {
        return false;
    }
    p[new.end..high_at].copy_from_slice(rest);
    p[high_at..PAGE_TAIL].copy_from_slice(high);
    let mut w = Unlogged(p);
    let mut tail = w.sub(PAGE_TAIL, size_of::<PageTail>());
    let flags = PAGE_TRUNCATED
        | if unfinished { PAGE_UNFINISHED } else { 0 }
        | if low.cut { PAGE_LOW_UNKNOWN } else { 0 };
    set!(tail, PageTail, flags, flags);
    set!(tail, PageTail, high_key_len, high.len() as u16);
    set!(tail, PageTail, high_key_header, n_left_out as u16);
    set!(tail, PageTail, low_key_len, rest.len() as u16);
    true
}

/// [`page_set_limits`], described to `r` by `MLOG_PAGE_SET_LIMITS` if there
/// was room, or by one byte if the limits stay as they are.
pub fn page_set_limits_logged(
    p: &mut [u8],
    index: &IndexDef,
    low: &LowKey,
    high: &[u8],
    unfinished: bool,
    r: &mut dyn PageRedo,
) -> Result<Option<ReorgMap>, DbErr> {
    let old = page_get_high_key(p).map_or(&[][..], |k| k.bytes);
    let old_low = page_get_low_key(p);
    // Two low keys that are cut can still differ in what they have in common
    // with the high key.
    let same_low = old_low == *low
        || old_low.cut
            && low.cut
            && limits_left_out(low, high) == page_get_n_left_out(p);
    if old == high && same_low {
        let at = PAGE_TAIL + offset_of!(PageTail, flags);
        p[at] = p[at] & !PAGE_UNFINISHED | u8::from(unfinished);
        let body = MlogBody::NBytes { offset: at as u16, value: p[at].into() };
        r.log(MlogType::MLog1Byte, body);
        return Ok(Some(ReorgMap::new()));
    }
    let map = page_set_limits(p, index, low, high, unfinished)?;
    if map.is_some() && r.enabled() {
        let n_left_out = page_get_n_left_out(p);
        r.log(
            MlogType::MLogPageSetLimits,
            MlogBody::SetLimits {
                index: mlog_index_desc(index),
                flags: PageTail::of(p).flags,
                n_left_out: n_left_out as u16,
                high: high.to_vec(),
                low: match low.cut {
                    true => vec![],
                    false => low.bytes[n_left_out..].to_vec(),
                },
            },
        );
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// Space accounting.

/// `page_get_free_space_of_empty`: the space for records that `p` would
/// have if it were empty.
#[inline]
pub fn page_get_free_space_of_empty(p: &[u8]) -> usize {
    if page_has_prefixes(p) {
        return page_dir_get_nth_slot(p, 1) - PAGE_NEW_SUPREMUM_END;
    }
    page_get_free_space_of_empty_low(page_is_comp(p))
}

/// [`page_get_free_space_of_empty`] of a page in the prefix format, if it had
/// no limits either.
pub fn page_get_space_without_limits(p: &[u8]) -> usize {
    page_get_free_space_of_empty(p) + PAGE_TAIL - PageDir::of(p).end
}

/// [`page_get_free_space_of_empty`] without a page, for one that doesn't
/// have the prefix format.
#[inline]
pub fn page_get_free_space_of_empty_low(comp: bool) -> usize {
    let end = if comp { PAGE_NEW_SUPREMUM_END } else { PAGE_OLD_SUPREMUM_END };
    UNIV_PAGE_SIZE - end - PAGE_DIR - 2 * PAGE_DIR_SLOT_SIZE
}

/// `page_get_data_size`: bytes of the user records.
#[inline]
pub fn page_get_data_size(p: &[u8]) -> usize {
    let end = if page_is_comp(p) {
        PAGE_NEW_SUPREMUM_END
    } else {
        PAGE_OLD_SUPREMUM_END
    };
    let h = &IndexPage::of(p).page;
    (usize::from(h.heap_top.get()) - end)
        .wrapping_sub(usize::from(h.garbage.get()))
}

/// `page_get_max_insert_size`: the space for `n_recs` new records on top
/// of the heap.
pub fn page_get_max_insert_size(p: &[u8], n_recs: usize) -> usize {
    let comp = page_is_comp(p);
    let end = if comp { PAGE_NEW_SUPREMUM_END } else { PAGE_OLD_SUPREMUM_END };
    let occupied = usize::from(IndexPage::of(p).page.heap_top.get()) - end
        + page_dir_calc_reserved_space(p, n_recs + page_dir_get_n_heap(p) - 2);
    page_get_free_space_of_empty(p).saturating_sub(occupied)
}

/// `page_get_max_insert_size_after_reorganize`.
pub fn page_get_max_insert_size_after_reorganize(
    p: &[u8],
    n_recs: usize,
) -> usize {
    let occupied = page_get_data_size(p)
        + page_dir_calc_reserved_space(p, n_recs + page_get_n_recs(p));
    page_get_free_space_of_empty(p).saturating_sub(occupied)
}

/// `page_rec_needs_ext`: whether a record of `rec_size` bytes must store
/// some columns externally.
#[inline]
pub fn page_rec_needs_ext(rec_size: usize, comp: bool) -> bool {
    rec_size >= crate::rem::rem0rec::REC_MAX_DATA_SIZE
        || rec_size >= page_get_free_space_of_empty_low(comp) / 2
}

/// `page_mem_alloc_heap`: `need` bytes from the top of the heap. Returns
/// the start of the block and its heap number, or `None` if it does not
/// fit. With `page_zip` (which must have room for the record) the header
/// fields are also written to the compressed page.
pub fn page_mem_alloc_heap(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    need: usize,
) -> Option<(usize, usize)> {
    if page_get_max_insert_size(p, 1) < need {
        return None;
    }
    let block = usize::from(IndexPage::of(p).page.heap_top.get());
    page_header_set_field_zip(
        p,
        page_zip.as_deref_mut(),
        PAGE_HEAP_TOP,
        block + need,
    );
    let heap_no = page_dir_get_n_heap(p);
    page_dir_set_n_heap_zip(p, page_zip, heap_no + 1);
    Some((block, heap_no))
}

/// `page_mem_alloc_free`: takes the head of the free list; `next_rec` is
/// its successor and `need` the size of the record put there.
pub fn page_mem_alloc_free(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    next_rec: usize,
    need: usize,
) {
    page_header_set_field_zip(p, page_zip.as_deref_mut(), PAGE_FREE, next_rec);
    let garbage = usize::from(IndexPage::of(p).page.garbage.get());
    page_header_set_field_zip(p, page_zip, PAGE_GARBAGE, garbage - need);
}

/// `page_mem_free`: puts `rec` on the free list. On a compressed page
/// (`page_zip`) its dense directory entry moves to the free list and
/// the record is cleared (`page_zip_dir_delete`).
pub fn page_mem_free(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
) {
    let free = usize::from(IndexPage::of(p).page.free.get());
    page_rec_set_next(p, rec, free);
    page_header_set_field_zip(p, page_zip.as_deref_mut(), PAGE_FREE, rec);
    let garbage = usize::from(IndexPage::of(p).page.garbage.get());
    page_header_set_field_zip(
        p,
        page_zip.as_deref_mut(),
        PAGE_GARBAGE,
        garbage + offsets.size(),
    );
    match page_zip {
        Some(z) => page_zip_dir_delete(
            z,
            p,
            rec,
            index,
            offsets,
            (free != 0).then_some(free),
        ),
        None => {
            let n = page_get_n_recs(p);
            set!(Unlogged(p), IndexPage, page.n_recs, (n - 1) as u16);
        }
    }
}

// ---------------------------------------------------------------------------
// Creation.

/// `page_create`: `page_create_write_log` (`MLOG_(COMP_)PAGE_CREATE`)
/// and [`page_create`].
pub fn page_create_logged(
    p: &mut [u8],
    comp: bool,
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    r.log(
        if comp {
            MlogType::MLogCompPageCreate
        } else {
            MlogType::MLogPageCreate
        },
        MlogBody::Empty,
    );
    page_create(p, comp)
}

/// [`page_create_prefix`], described to `r` by `MLOG_PAGE_CREATE_PREFIX`.
pub fn page_create_prefix_logged(
    p: &mut [u8],
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    r.log(MlogType::MLogPageCreatePrefix, MlogBody::Empty);
    page_create_prefix(p)
}

/// [`page_create_truncated`], described to `r` by
/// `MLOG_PAGE_CREATE_TRUNCATED`.
pub fn page_create_truncated_logged(
    p: &mut [u8],
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    r.log(MlogType::MLogPageCreateTruncated, MlogBody::Empty);
    page_create_truncated(p)
}

/// [`page_create`] for a COMPACT page in the truncated format.
pub fn page_create_truncated(p: &mut [u8]) -> Result<(), DbErr> {
    page_create_prefix(p)?;
    p[PAGE_TAIL + offset_of!(PageTail, flags)] = PAGE_TRUNCATED;
    Ok(())
}

/// [`page_create`] for a COMPACT page in the prefix format.
pub fn page_create_prefix(p: &mut [u8]) -> Result<(), DbErr> {
    page_create_low(p, true, true)
}

/// `page_create_low`: formats `p` as an empty index page of the given
/// format. Like 1.0.6 it sets `FIL_PAGE_TYPE` and the page header but not
/// `PAGE_LEVEL`, `PAGE_INDEX_ID`, the segment headers or the FIL
/// prev/next links. The caller increments the block's modify clock.
pub fn page_create(p: &mut [u8], comp: bool) -> Result<(), DbErr> {
    page_create_low(p, comp, false)
}

fn page_create_low(
    p: &mut [u8],
    comp: bool,
    prefixes: bool,
) -> Result<(), DbErr> {
    if p.len() != UNIV_PAGE_SIZE {
        return Err(DbErr::Corruption);
    }
    let index = IndexDef::dummy(comp);
    set!(Unlogged(p), IndexPage, fil.page_type, FilPageType::Index as u16);

    let typ = DType {
        m_type: DATA_VARCHAR as u16,
        len: 8,
        pr_type: DATA_ENGLISH | DATA_NOT_NULL,
        mb_min_len: 0,
        mb_max_len: 0,
    };
    let mut tuple = DTuple::new(1);
    tuple.info_bits = REC_STATUS_INFIMUM as usize;
    tuple.fields[0] = DFieldBuilder::default()
        .data(INFIMUM_DATA.to_vec())
        .len(8)
        .dtype(typ.clone())
        .build()
        .expect("all fields set");
    let infimum = rec_convert_dtuple_to_rec(p, PAGE_DATA, &index, &tuple, 0)?;
    debug_assert_eq!(infimum, page_infimum_for(comp));
    rec_set_n_owned(p, infimum, comp, 1);
    rec_set_heap_no(p, infimum, comp, PAGE_HEAP_NO_INFIMUM);
    let infimum_end = infimum + 8;

    let sup_len = if comp { 8 } else { 9 };
    let mut tuple = DTuple::new(1);
    tuple.info_bits = REC_STATUS_SUPREMUM as usize;
    tuple.fields[0] = DFieldBuilder::default()
        .data(SUPREMUM_DATA[..sup_len].to_vec())
        .len(sup_len)
        .dtype(DType { len: sup_len as u16, ..typ })
        .build()
        .expect("all fields set");
    let supremum =
        rec_convert_dtuple_to_rec(p, infimum_end, &index, &tuple, 0)?;
    debug_assert_eq!(supremum, page_supremum_for(comp));
    rec_set_n_owned(p, supremum, comp, 1);
    rec_set_heap_no(p, supremum, comp, PAGE_HEAP_NO_SUPREMUM);
    let heap_top = supremum + sup_len;

    let mut w = Unlogged(&mut *p);
    set!(w, IndexPage, page.n_dir_slots, 2u16);
    set!(w, IndexPage, page.heap_top, heap_top as u16);
    let format =
        if comp { 0x8000 } else { 0 } | if prefixes { 0x4000 } else { 0 };
    let n_heap = format | PAGE_HEAP_NO_USER_LOW;
    set!(w, IndexPage, page.n_heap, n_heap as u16);
    set!(w, IndexPage, page.free, 0u16);
    set!(w, IndexPage, page.garbage, 0u16);
    set!(w, IndexPage, page.last_insert, 0u16);
    set!(w, IndexPage, page.direction, PAGE_NO_DIRECTION as u16);
    set!(w, IndexPage, page.n_direction, 0u16);
    set!(w, IndexPage, page.n_recs, 0u16);
    page_set_max_trx_id(p, TrxId(0));
    p[heap_top..UNIV_PAGE_SIZE - PAGE_DIR].fill(0);

    page_dir_slot_set_ptr(p, 0, infimum);
    page_dir_slot_set_ptr(p, 1, supremum);
    rec_set_next_offs(p, infimum, comp, supremum);
    rec_set_next_offs(p, supremum, comp, 0);
    Ok(())
}

/// `page_create_zip`: formats `p` as an empty COMPACT index page of
/// `level` and compresses it into `page_zip`, logged as
/// `MLOG_ZIP_PAGE_COMPRESS` (there is no `MLOG_COMP_PAGE_CREATE` for a
/// compressed page). The compression of an empty page cannot fail
/// (1.0.6: `ut_error`); here that is reported as corruption.
///
/// ref: page/page0page.c `page_create_zip`.
pub fn page_create_zip(
    p: &mut [u8],
    page_zip: &mut PageZipDes,
    index: &IndexDef,
    level: usize,
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    if !index.comp {
        return corrupt("page_create_zip: not a compact index");
    }
    page_create(p, true)?;
    page_set_level(p, level);
    if !page_zip_compress(page_zip, p, index, Some(r)) {
        return corrupt("page_create_zip: an empty page does not compress");
    }
    Ok(())
}

fn page_infimum_for(comp: bool) -> usize {
    if comp { PAGE_NEW_INFIMUM } else { PAGE_OLD_INFIMUM }
}

fn page_supremum_for(comp: bool) -> usize {
    if comp { PAGE_NEW_SUPREMUM } else { PAGE_OLD_SUPREMUM }
}

// ---------------------------------------------------------------------------
// Record lists.

/// The user records of the page in key order.
pub fn page_get_user_recs(p: &[u8]) -> Result<Vec<usize>, DbErr> {
    let mut out = Vec::with_capacity(page_get_n_recs(p));
    let mut rec = page_rec_get_next(p, page_get_infimum_rec(p))?;
    while !page_rec_is_supremum(rec) {
        out.push(rec);
        if out.len() > UNIV_PAGE_SIZE {
            return corrupt("record list loop");
        }
        rec = page_rec_get_next(p, rec)?;
    }
    Ok(out)
}

/// The heap numbers of all records in list order, from the infimum to
/// the supremum (for the lock table).
pub fn page_heap_nos(p: &[u8]) -> Result<Vec<usize>, DbErr> {
    let comp = page_is_comp(p);
    let mut out = vec![PAGE_HEAP_NO_INFIMUM];
    let mut rec = page_get_infimum_rec(p);
    loop {
        rec = page_rec_get_next(p, rec)?;
        out.push(rec_get_heap_no(p, rec, comp));
        if page_rec_is_supremum(rec) {
            return Ok(out);
        }
        if out.len() > UNIV_PAGE_SIZE {
            return corrupt("record list loop");
        }
    }
}

/// `page_get_middle_rec`: the middle record (the first of the upper half
/// for an even count).
pub fn page_get_middle_rec(p: &[u8]) -> Result<usize, DbErr> {
    let middle = (page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW) / 2;
    let mut count = 0;
    let mut i = 0;
    loop {
        if i >= page_dir_get_n_slots(p) {
            return corrupt("middle record");
        }
        let n_owned = page_dir_slot_get_n_owned(p, i);
        if count + n_owned > middle {
            break;
        }
        count += n_owned;
        i += 1;
    }
    if i == 0 {
        return corrupt("middle record in slot 0");
    }
    let mut rec = page_dir_slot_get_rec(p, i - 1);
    rec = page_rec_get_next(p, rec)?;
    for _ in 0..middle - count {
        rec = page_rec_get_next(p, rec)?;
    }
    Ok(rec)
}

/// `page_rec_get_n_recs_before`: records before `rec` in the list,
/// counting the infimum.
pub fn page_rec_get_n_recs_before(
    p: &[u8],
    mut rec: usize,
) -> Result<usize, DbErr> {
    let comp = page_is_comp(p);
    let mut n: isize = 0;
    while rec_get_n_owned(p, rec, comp) == 0 {
        rec = page_rec_get_next(p, rec)?;
        n -= 1;
    }
    let mut i = 0;
    loop {
        if i >= page_dir_get_n_slots(p) {
            return corrupt("n_recs_before");
        }
        let slot_rec = page_dir_slot_get_rec(p, i);
        n += rec_get_n_owned(p, slot_rec, comp) as isize;
        if rec == slot_rec {
            break;
        }
        i += 1;
    }
    n -= 1;
    if n < 0 {
        return corrupt("n_recs_before negative");
    }
    Ok(n as usize)
}

/// `page_find_rec_with_heap_no`.
pub fn page_find_rec_with_heap_no(p: &[u8], heap_no: usize) -> Option<usize> {
    let comp = page_is_comp(p);
    let mut rec = page_get_infimum_rec(p);
    for _ in 0..UNIV_PAGE_SIZE {
        let h = rec_get_heap_no(p, rec, comp);
        if h == heap_no {
            return Some(rec);
        }
        if h == PAGE_HEAP_NO_SUPREMUM {
            return None;
        }
        rec = page_rec_get_next(p, rec).ok()?;
    }
    None
}

/// Heap numbers `(old, new)` of the records a copy or move transferred,
/// in list order.
pub type MovedRecs = Vec<(usize, usize)>;

/// `page_copy_rec_list_end_no_locks`: copies the records from `rec` (the
/// infimum meaning the first user record) to the end of `src` to the
/// start of the record list of `dst`, by repeated inserts.
pub fn page_copy_rec_list_end_no_locks(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<MovedRecs, DbErr> {
    page_copy_rec_list_end_no_locks_logged(dst, src, rec, index, &mut NoLog)
}

/// [`page_copy_rec_list_end_no_locks`] with one
/// `MLOG_(COMP_)REC_INSERT` per copied record.
pub fn page_copy_rec_list_end_no_locks_logged(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<MovedRecs, DbErr> {
    let comp = page_is_comp(src);
    let mut cur1 = rec;
    if page_rec_is_infimum(cur1) {
        cur1 = page_rec_get_next(src, cur1)?;
    }
    let mut cur2 = page_get_infimum_rec(dst);
    let mut moved = Vec::new();
    while !page_rec_is_supremum(cur1) {
        let ins = crate::page::page0cur::page_cur_insert_from_page_logged(
            dst, cur2, index, src, cur1, r,
        )?
        .ok_or(DbErr::Corruption)?;
        moved.push((
            rec_get_heap_no(src, cur1, comp),
            rec_get_heap_no(dst, ins, comp),
        ));
        cur1 = page_rec_get_next(src, cur1)?;
        cur2 = ins;
    }
    Ok(moved)
}

/// The heap numbers of the records of a page before and after
/// `page_zip_reorganize` (or `btr_page_reorganize`): `(old, new)` for
/// every record in list order from the infimum to the supremum, as
/// `LockSys::move_reorganize_page` takes them
/// (`lock_move_reorganize_page`).
pub type ReorgMap = Vec<(usize, usize)>;

/// The [`ReorgMap`] of a page whose records were laid out anew: `old`
/// and `new` hold the same records in the same order.
pub fn page_reorg_map(old: &[u8], new: &[u8]) -> Result<ReorgMap, DbErr> {
    let old = page_heap_nos(old)?;
    let new = page_heap_nos(new)?;
    if old.len() != new.len() {
        return corrupt("reorganized page has another number of records");
    }
    Ok(old.into_iter().zip(new).collect())
}

/// The result of [`page_copy_rec_list_end`] and
/// [`page_copy_rec_list_start`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopiedRecs {
    /// The record 1.0.6 returns: the original successor of the infimum
    /// (list end) or predecessor of the supremum (list start) of the
    /// destination page, at its position after a reorganization.
    pub ret: usize,
    /// `(old, new)` heap numbers of the copied records in list order, on
    /// the source page and on the final destination page
    /// (`lock_move_rec_list_end` / `lock_move_rec_list_start`).
    pub moved: MovedRecs,
    /// Set if the compressed destination page was reorganized
    /// (`page_zip_reorganize`): the heap number map of the destination
    /// page, to be applied to its record locks first
    /// (`lock_move_reorganize_page`), before `moved`.
    pub reorganized: Option<ReorgMap>,
}

/// Maps the destination heap numbers of `moved` through a
/// reorganization of the destination page.
fn remap_moved(moved: &mut MovedRecs, reorg: &ReorgMap) -> Result<(), DbErr> {
    let map: std::collections::HashMap<usize, usize> =
        reorg.iter().copied().collect();
    for m in moved.iter_mut() {
        m.1 = *map.get(&m.1).ok_or(DbErr::Corruption)?;
    }
    Ok(())
}

/// The compressed-page tail of `page_copy_rec_list_end` and
/// `page_copy_rec_list_start`: compress the destination, else reorganize
/// and compress it, else restore it from the unchanged compressed image
/// and fail (`None`). Returns the new position of `ret`, and the
/// reorganization map if the page was reorganized.
fn page_copy_rec_list_compress(
    dst: &mut [u8],
    dst_zip: &mut PageZipDes,
    ret: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<Option<(usize, Option<ReorgMap>)>, DbErr> {
    if page_zip_compress(dst_zip, dst, index, Some(&mut *r)) {
        return Ok(Some((ret, None)));
    }
    // Before trying to reorganize the page, store the number of
    // preceding records on the page.
    let ret_pos = page_rec_get_n_recs_before(dst, ret)?;
    match page_zip_reorganize(dst, dst_zip, index, r)? {
        None => {
            if !page_zip_decompress_low(dst_zip, dst, false) {
                return corrupt("page_copy_rec_list: cannot restore");
            }
            Ok(None)
        }
        Some(map) => {
            // The page was reorganized: seek to ret_pos. (1.0.6 walks
            // `ret_pos` records with a do-while loop, which would not
            // terminate for ret_pos == 0, the infimum.)
            let mut ret = PAGE_NEW_INFIMUM;
            for _ in 0..ret_pos {
                ret = page_rec_get_next(dst, ret)?;
            }
            Ok(Some((ret, Some(map))))
        }
    }
}

/// `page_copy_rec_list_end`: copies the records from `rec` onwards of
/// `src` to the start of `dst` (using the faster
/// `page_copy_rec_list_end_to_created_page` when `dst` is empty) and
/// raises `PAGE_MAX_TRX_ID` of a secondary leaf.
///
/// On an uncompressed page (`dst_zip == None`) the copy is described to
/// `r` by `MLOG_(COMP_)LIST_END_COPY_CREATED` or one
/// `MLOG_(COMP_)REC_INSERT` per record, and `MLOG_8BYTES`. On a
/// compressed page the copy is not logged; the page is compressed (or
/// reorganized and compressed, `page_zip_reorganize`) and logged as
/// `MLOG_ZIP_PAGE_COMPRESS`. If it does not compress, `dst` is restored
/// from `dst_zip` and `None` is returned (the caller must not move
/// locks). The lock table is the caller's ([`CopiedRecs`]).
///
/// ref: page/page0page.c `page_copy_rec_list_end`.
pub fn page_copy_rec_list_end(
    dst: &mut [u8],
    dst_zip: Option<&mut PageZipDes>,
    src: &[u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<Option<CopiedRecs>, DbErr> {
    let ret = page_rec_get_next(dst, page_get_infimum_rec(dst))?;
    let mut nolog = NoLog;
    // With a compressed page the copy runs with MTR_LOG_NONE.
    let rr: &mut dyn PageRedo =
        if dst_zip.is_some() { &mut nolog } else { &mut *r };
    let mut moved = if page_dir_get_n_heap(dst) == PAGE_HEAP_NO_USER_LOW {
        crate::page::page0cur::page_copy_rec_list_end_to_created_page_logged(
            dst, src, rec, index, rr,
        )?
    } else {
        page_copy_rec_list_end_no_locks_logged(dst, src, rec, index, rr)?
    };
    // Update PAGE_MAX_TRX_ID on the uncompressed page. Modifications
    // will be copied to the compressed page by page_zip_compress() or
    // page_zip_reorganize() below.
    if index.is_sec_or_ibuf() && page_is_leaf(src) {
        page_update_max_trx_id_logged(dst, page_get_max_trx_id(src), rr);
    }
    let Some(z) = dst_zip else {
        // `ret` was the successor of the infimum; records were inserted
        // before it, so it is still at the same offset.
        return Ok(Some(CopiedRecs { ret, moved, reorganized: None }));
    };
    let Some((ret, reorganized)) =
        page_copy_rec_list_compress(dst, z, ret, index, r)?
    else {
        return Ok(None);
    };
    if let Some(map) = &reorganized {
        remap_moved(&mut moved, map)?;
    }
    Ok(Some(CopiedRecs { ret, moved, reorganized }))
}

/// [`page_copy_rec_list_end`] on an uncompressed page: returns `ret`
/// and the moved heap numbers.
pub fn page_copy_rec_list_end_logged(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<(usize, MovedRecs), DbErr> {
    let c = page_copy_rec_list_end(dst, None, src, rec, index, r)?
        .ok_or(DbErr::Corruption)?;
    Ok((c.ret, c.moved))
}

/// `page_copy_rec_list_start`: copies the records of `src` before `rec`
/// to the end of `dst` and raises `PAGE_MAX_TRX_ID` of a secondary leaf.
/// Logging and compression as [`page_copy_rec_list_end`].
///
/// ref: page/page0page.c `page_copy_rec_list_start`.
pub fn page_copy_rec_list_start(
    dst: &mut [u8],
    dst_zip: Option<&mut PageZipDes>,
    src: &[u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<Option<CopiedRecs>, DbErr> {
    let comp = page_is_comp(src);
    let ret = page_rec_get_prev(dst, page_get_supremum_rec(dst))?;
    let mut moved = Vec::new();
    if page_rec_is_infimum(rec) {
        return Ok(Some(CopiedRecs { ret, moved, reorganized: None }));
    }
    let mut nolog = NoLog;
    let rr: &mut dyn PageRedo =
        if dst_zip.is_some() { &mut nolog } else { &mut *r };
    let mut cur1 = page_rec_get_next(src, page_get_infimum_rec(src))?;
    let mut cur2 = ret;
    while cur1 != rec {
        if page_rec_is_supremum(cur1) {
            return corrupt("copy_rec_list_start: rec not found");
        }
        let ins = crate::page::page0cur::page_cur_insert_from_page_logged(
            dst, cur2, index, src, cur1, rr,
        )?
        .ok_or(DbErr::Corruption)?;
        moved.push((
            rec_get_heap_no(src, cur1, comp),
            rec_get_heap_no(dst, ins, comp),
        ));
        cur2 = ins;
        cur1 = page_rec_get_next(src, cur1)?;
    }
    if index.is_sec_or_ibuf() && page_is_leaf(src) {
        page_update_max_trx_id_logged(dst, page_get_max_trx_id(src), rr);
    }
    let Some(z) = dst_zip else {
        return Ok(Some(CopiedRecs { ret, moved, reorganized: None }));
    };
    let Some((ret, reorganized)) =
        page_copy_rec_list_compress(dst, z, ret, index, r)?
    else {
        return Ok(None);
    };
    if let Some(map) = &reorganized {
        remap_moved(&mut moved, map)?;
    }
    Ok(Some(CopiedRecs { ret, moved, reorganized }))
}

/// [`page_copy_rec_list_start`] on an uncompressed page.
pub fn page_copy_rec_list_start_logged(
    dst: &mut [u8],
    src: &[u8],
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<(usize, MovedRecs), DbErr> {
    let c = page_copy_rec_list_start(dst, None, src, rec, index, r)?
        .ok_or(DbErr::Corruption)?;
    Ok((c.ret, c.moved))
}

/// `page_zip_reorganize`: rebuilds the compressed page `p` /
/// `page_zip` with its records laid out consecutively (the rebuild is
/// not logged) and compresses it, logged as `MLOG_ZIP_PAGE_COMPRESS`.
/// Returns the heap number map for the record locks
/// (`lock_move_reorganize_page`, which 1.0.6 calls here), or `None` if
/// the page does not compress: then `page_zip` is unchanged and `p` is
/// the reorganized page, which the caller restores with
/// `page_zip_decompress`.
///
/// ref: page/page0zip.c `page_zip_reorganize`.
pub fn page_zip_reorganize(
    p: &mut [u8],
    page_zip: &mut PageZipDes,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<Option<ReorgMap>, DbErr> {
    if !page_is_comp(p) {
        return corrupt("page_zip_reorganize: not a compact page");
    }
    debug_assert!(!index.is_ibuf());
    // Copy the old page to temporary space and recreate the page: the
    // global data on the page (segment headers, next page, ...) is
    // preserved.
    let temp = p.to_vec();
    page_create(p, true)?;
    page_copy_rec_list_end_no_locks(
        p,
        &temp,
        page_get_infimum_rec(&temp),
        index,
    )?;
    if !index.is_clust() && page_is_leaf(&temp) {
        // Copy max trx id to the recreated page.
        page_set_max_trx_id(p, page_get_max_trx_id(&temp));
    }
    if !page_zip_compress(page_zip, p, index, Some(r)) {
        return Ok(None);
    }
    page_reorg_map(&temp, p).map(Some)
}

/// `page_delete_rec_list_end`: deletes the records from `rec` (the
/// infimum meaning the first user record) to the end. `n_recs` and `size`
/// are their count and total size if known. On a compressed page
/// (`page_zip`) the records are deleted one by one
/// (`page_cur_delete_rec`). The caller increments the modify clock.
pub fn page_delete_rec_list_end(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    mut rec: usize,
    index: &IndexDef,
    known: Option<(usize, usize)>,
) -> Result<(), DbErr> {
    let comp = page_is_comp(p);
    if page_zip.is_some() && !comp {
        return corrupt("delete_rec_list_end: compressed redundant page");
    }
    if page_rec_is_infimum(rec) {
        rec = page_rec_get_next(p, rec)?;
    }
    if page_rec_is_supremum(rec) {
        return Ok(());
    }
    page_header_set_field_zip(p, page_zip.as_deref_mut(), PAGE_LAST_INSERT, 0);
    if let Some(z) = page_zip {
        // Individual deletes are not logged.
        let mut n = 0;
        loop {
            let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
            let next = rec_get_next_offs(p, rec, true);
            crate::page::page0cur::page_cur_delete_rec(
                p,
                Some(&mut *z),
                rec,
                index,
                &offsets,
            )?;
            rec = next;
            if rec == PAGE_NEW_SUPREMUM {
                return Ok(());
            }
            n += 1;
            if rec == 0 || n > UNIV_PAGE_SIZE {
                return corrupt("delete_rec_list_end: record list");
            }
        }
    }
    let prev_rec = page_rec_get_prev(p, rec)?;
    let last_rec = page_rec_get_prev(p, page_get_supremum_rec(p))?;
    let (n_recs, size) = match known {
        Some(k) => k,
        None => {
            let (mut n, mut s) = (0, 0);
            let mut r = rec;
            while !page_rec_is_supremum(r) {
                s += page_rec_get_offsets(p, r, index, usize::MAX)?.size();
                n += 1;
                r = page_rec_get_next(p, r)?;
            }
            (n, s)
        }
    };
    let mut rec2 = rec;
    let mut count = 0;
    while rec_get_n_owned(p, rec2, comp) == 0 {
        count += 1;
        rec2 = page_rec_get_next(p, rec2)?;
    }
    let n_owned = rec_get_n_owned(p, rec2, comp)
        .checked_sub(count)
        .ok_or(DbErr::Corruption)?;
    let slot_index = page_dir_find_owner_slot(p, rec2)?;
    let sup = page_get_supremum_rec(p);
    page_dir_slot_set_rec(p, slot_index, sup, index)?;
    page_dir_slot_set_n_owned(p, None, slot_index, n_owned);
    page_dir_set_n_slots(p, slot_index + 1);

    page_rec_set_next(p, prev_rec, sup);
    let free = usize::from(IndexPage::of(p).page.free.get());
    page_rec_set_next(p, last_rec, free);
    set!(Unlogged(p), IndexPage, page.free, rec as u16);
    let garbage = usize::from(IndexPage::of(p).page.garbage.get());
    set!(Unlogged(p), IndexPage, page.garbage, (size + garbage) as u16);
    let n = page_get_n_recs(p);
    set!(Unlogged(p), IndexPage, page.n_recs, (n - n_recs) as u16);
    Ok(())
}

/// [`page_delete_rec_list_end`] preceded by
/// `page_delete_rec_list_write_log` (`MLOG_(COMP_)LIST_END_DELETE`).
pub fn page_delete_rec_list_end_logged(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    mut rec: usize,
    index: &IndexDef,
    known: Option<(usize, usize)>,
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    if page_rec_is_infimum(rec) {
        rec = page_rec_get_next(p, rec)?;
    }
    if page_rec_is_supremum(rec) {
        return Ok(());
    }
    // 1.0.6 resets PAGE_LAST_INSERT before the record is written; the
    // order does not matter for the result.
    page_header_set_field_zip(p, page_zip.as_deref_mut(), PAGE_LAST_INSERT, 0);
    r.log(
        if index.comp {
            MlogType::MLogCompListEndDelete
        } else {
            MlogType::MLogListEndDelete
        },
        MlogBody::ListDelete {
            index: mlog_index_desc(index),
            offset: rec as u16,
        },
    );
    page_delete_rec_list_end(p, page_zip, rec, index, known)
}

/// [`page_delete_rec_list_start`] preceded by
/// `page_delete_rec_list_write_log` (`MLOG_(COMP_)LIST_START_DELETE`);
/// the individual deletes are not logged.
pub fn page_delete_rec_list_start_logged(
    p: &mut [u8],
    page_zip: Option<&mut PageZipDes>,
    rec: usize,
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    if page_rec_is_infimum(rec) {
        return Ok(());
    }
    r.log(
        if index.comp {
            MlogType::MLogCompListStartDelete
        } else {
            MlogType::MLogListStartDelete
        },
        MlogBody::ListDelete {
            index: mlog_index_desc(index),
            offset: rec as u16,
        },
    );
    page_delete_rec_list_start(p, page_zip, rec, index)
}

/// `page_delete_rec_list_start`: deletes the records before `rec`.
pub fn page_delete_rec_list_start(
    p: &mut [u8],
    mut page_zip: Option<&mut PageZipDes>,
    rec: usize,
    index: &IndexDef,
) -> Result<(), DbErr> {
    if page_rec_is_infimum(rec) {
        return Ok(());
    }
    let mut cur = page_rec_get_next(p, page_get_infimum_rec(p))?;
    while cur != rec {
        if page_rec_is_supremum(cur) {
            return corrupt("delete_rec_list_start: rec not found");
        }
        let offsets = page_rec_get_offsets(p, cur, index, usize::MAX)?;
        cur = crate::page::page0cur::page_cur_delete_rec(
            p,
            page_zip.as_deref_mut(),
            cur,
            index,
            &offsets,
        )?;
    }
    Ok(())
}

/// `page_move_rec_list_end`: moves the records from `split_rec` onwards
/// of `src` to the start of `dst` ([`page_copy_rec_list_end`], then
/// [`page_delete_rec_list_end_logged`] on `src` with the known count
/// and size). Returns `None`, with nothing moved, if the compressed
/// `dst` cannot hold them. The two pages log to `dst_r` and `src_r`.
///
/// ref: page/page0page.c `page_move_rec_list_end`.
#[allow(clippy::too_many_arguments)]
pub fn page_move_rec_list_end(
    dst: &mut [u8],
    dst_zip: Option<&mut PageZipDes>,
    src: &mut [u8],
    src_zip: Option<&mut PageZipDes>,
    split_rec: usize,
    index: &IndexDef,
    dst_r: &mut dyn PageRedo,
    src_r: &mut dyn PageRedo,
) -> Result<Option<CopiedRecs>, DbErr> {
    let old_data_size = page_get_data_size(dst);
    let old_n_recs = page_get_n_recs(dst);
    let Some(c) =
        page_copy_rec_list_end(dst, dst_zip, src, split_rec, index, dst_r)?
    else {
        return Ok(None);
    };
    let new_data_size = page_get_data_size(dst);
    let new_n_recs = page_get_n_recs(dst);
    debug_assert!(new_data_size >= old_data_size);
    page_delete_rec_list_end_logged(
        src,
        src_zip,
        split_rec,
        index,
        Some((new_n_recs - old_n_recs, new_data_size - old_data_size)),
        src_r,
    )?;
    Ok(Some(c))
}

/// `page_move_rec_list_start`: moves the records of `src` before
/// `split_rec` to the end of `dst` ([`page_copy_rec_list_start`], then
/// [`page_delete_rec_list_start_logged`] on `src`). Returns `None`, with
/// nothing moved, if the compressed `dst` cannot hold them.
///
/// ref: page/page0page.c `page_move_rec_list_start`.
#[allow(clippy::too_many_arguments)]
pub fn page_move_rec_list_start(
    dst: &mut [u8],
    dst_zip: Option<&mut PageZipDes>,
    src: &mut [u8],
    src_zip: Option<&mut PageZipDes>,
    split_rec: usize,
    index: &IndexDef,
    dst_r: &mut dyn PageRedo,
    src_r: &mut dyn PageRedo,
) -> Result<Option<CopiedRecs>, DbErr> {
    let Some(c) =
        page_copy_rec_list_start(dst, dst_zip, src, split_rec, index, dst_r)?
    else {
        return Ok(None);
    };
    page_delete_rec_list_start_logged(src, src_zip, split_rec, index, src_r)?;
    Ok(Some(c))
}

// ---------------------------------------------------------------------------
// Validation.

/// `page_rec_validate`.
fn page_rec_validate(
    p: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> Result<(), String> {
    let comp = page_is_comp(p);
    if !rec_validate(p, rec, offsets) {
        return Err(format!("record {rec} does not validate"));
    }
    let n_owned = rec_get_n_owned(p, rec, comp);
    let heap_no = rec_get_heap_no(p, rec, comp);
    if n_owned > PAGE_DIR_SLOT_MAX_N_OWNED {
        return Err(format!(
            "dir slot of rec {rec}: n owned too big {n_owned}"
        ));
    }
    if heap_no >= page_dir_get_n_heap(p) {
        return Err(format!(
            "heap no of rec {rec} too big {heap_no} {}",
            page_dir_get_n_heap(p)
        ));
    }
    Ok(())
}

/// Checks the key of the user record `rec` against the shared prefix, and
/// if it owns records, against the prefix in its slot, `slot`.
fn page_rec_validate_prefix(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
    slot: SlotId,
) -> Result<(), String> {
    let key = page_rec_stored_key(p, rec, index)
        .map_err(|e| format!("key of rec {rec}: {e:?}"))?;
    let shared = PageTail::of(p).shared_prefix();
    if !key.starts_with(shared) {
        return Err(format!("rec {rec} doesn't begin with the shared prefix"));
    }
    if rec_get_n_owned(p, rec, true) != 0 {
        let at = page_dir_get_nth_slot(p, slot);
        if p[at..at + 4] != key_prefix(key, shared.len()) {
            return Err(format!("dir slot {slot} has a wrong prefix"));
        }
    }
    Ok(())
}

/// `page_dir_slot_check`.
fn page_dir_slot_check(p: &[u8], slot: SlotId) -> Result<(), String> {
    let n_slots = page_dir_get_n_slots(p);
    let n_owned = page_dir_slot_get_n_owned(p, slot);
    let ok = if slot == 0 {
        n_owned == 1
    } else if slot == n_slots - 1 {
        (1..=PAGE_DIR_SLOT_MAX_N_OWNED).contains(&n_owned)
    } else {
        (PAGE_DIR_SLOT_MIN_N_OWNED..=PAGE_DIR_SLOT_MAX_N_OWNED)
            .contains(&n_owned)
    };
    if ok {
        Ok(())
    } else {
        Err(format!("slot {slot} owns {n_owned} records"))
    }
}

/// Whether a truncated page with `flags` can leave out `n_left_out` bytes, and
/// have a high key of `high` bytes and `low` bytes for the rest of its low key.
pub(crate) fn limit_sizes_are_possible(
    flags: u8,
    n_left_out: usize,
    high: usize,
    low: usize,
) -> bool {
    n_left_out <= high
        && high.max(low) <= PAGE_HIGH_KEY_MAX
        && (low == 0 || flags & PAGE_LOW_UNKNOWN == 0)
}

/// Whether a high key can have `len` bytes, `header` of them before the key.
pub(crate) fn high_key_size_is_possible(len: usize, header: usize) -> bool {
    match len {
        0 => header == 0,
        _ => {
            len <= PAGE_HIGH_KEY_MAX
                && (REC_N_NEW_EXTRA_BYTES..len).contains(&header)
        }
    }
}

/// Checks that the keys from `first` to `last` are within the limits of a
/// truncated page. The bytes that are left out of the records are the same in
/// the limits, so only what follows them is compared.
fn page_limits_validate(
    p: &[u8],
    index: &IndexDef,
    first: Option<usize>,
    last: Option<usize>,
) -> Result<(), String> {
    let e = |e: DbErr| format!("limits: {e:?}");
    let low = page_get_low_key(p);
    let high = page_get_high_key(p).map(|k| k.bytes);
    let n_left_out = page_get_n_left_out(p);
    if n_left_out != limits_left_out(&low, high.unwrap_or(&[])) {
        return Err(format!("the records leave out {n_left_out} bytes"));
    }
    // A low key that is cut can be the beginning of the high key.
    if !low.cut && high.is_some_and(|high| *low.bytes >= *high) {
        return Err("the low key isn't below the high key".into());
    }
    // What the records have of their keys.
    let low = &low.bytes[n_left_out..];
    let high = high.map(|high| &high[n_left_out..]);
    // The key of the leftmost node pointer doesn't count.
    let counts = |rec: &usize| {
        rec_get_info_bits(p, *rec, true) & REC_INFO_MIN_REC_FLAG == 0
    };
    if let Some(rec) = first.filter(counts)
        && *page_rec_stored_key(p, rec, index).map_err(e)? < *low
    {
        return Err(format!("rec {rec} is below the low key"));
    }
    if let Some(rec) = last.filter(counts)
        && let Some(high) = high
        && page_rec_stored_key(p, rec, index).map_err(e)? >= high
    {
        return Err(format!("rec {rec} isn't below the high key"));
    }
    Ok(())
}

/// Checks that the high key is as long as its header says, and above
/// `last`, the last user record.
fn page_high_key_validate(
    p: &[u8],
    index: &IndexDef,
    last: Option<usize>,
) -> Result<(), String> {
    let Some(at) = page_get_high_key_rec(p) else { return Ok(()) };
    let e = |e: DbErr| format!("high key: {e:?}");
    // The high key is whole.
    let high = rec_key_len(p, at, index, index.n_unique_in_tree())
        .and_then(|len| p.get(at..at + len))
        .ok_or("high key: length of a key")?;
    if at + high.len() != PAGE_TAIL {
        return Err(format!("key of {} bytes in the high key", high.len()));
    }
    // The key of the leftmost node pointer doesn't count.
    let last = last.filter(|&rec| {
        rec_get_info_bits(p, rec, true) & REC_INFO_MIN_REC_FLAG == 0
    });
    let high = high.get(page_left_out(p).len()..).unwrap_or_default();
    if let Some(rec) = last
        && page_rec_stored_key(p, rec, index).map_err(e)? >= high
    {
        return Err(format!("rec {rec} isn't below the high key"));
    }
    Ok(())
}

/// The checks of the prefix format that don't need the index.
fn page_tail_validate(p: &[u8]) -> Result<(), String> {
    if !page_is_comp(p) {
        return Err("prefix format on a redundant page".into());
    }
    let tail = PageTail::of(p);
    let len = usize::from(tail.shared_len);
    if len > PAGE_SHARED_PREFIX_MAX {
        return Err(format!("shared prefix of {len} bytes"));
    }
    let truncated = page_is_truncated(p);
    let flags = match truncated {
        true => PAGE_UNFINISHED | PAGE_TRUNCATED | PAGE_LOW_UNKNOWN,
        false => PAGE_UNFINISHED,
    };
    let low_len = usize::from(tail.low_key_len.get());
    if tail.shared[len..].iter().any(|&b| b != 0)
        || tail.flags & !flags != 0
        || !truncated && low_len != 0
    {
        return Err("unused bytes at the end of the page aren't 0".into());
    }
    let len = usize::from(tail.high_key_len.get());
    let header = usize::from(tail.high_key_header.get());
    if truncated {
        if !limit_sizes_are_possible(tail.flags, header, len, low_len) {
            return Err(format!(
                "limits of {low_len} and {len} bytes, {header} left out"
            ));
        }
    } else if !high_key_size_is_possible(len, header) {
        return Err(format!(
            "high key of {len} bytes, {header} in its header"
        ));
    }
    for n in [0, page_dir_get_n_slots(p) - 1] {
        let slot = page_dir_get_nth_slot(p, n);
        if p[slot..slot + 4] != [0; 4] {
            return Err(format!("slot {n} of infimum or supremum has a key"));
        }
    }
    Ok(())
}

/// `page_simple_validate_old` / `_new`: structural checks that do not
/// need the index.
pub fn page_simple_validate(p: &[u8]) -> Result<(), String> {
    if p.len() != UNIV_PAGE_SIZE {
        return Err("page size".into());
    }
    let comp = page_is_comp(p);
    let n_slots = page_dir_get_n_slots(p);
    if !(2..=UNIV_PAGE_SIZE / 4).contains(&n_slots)
        || n_slots > PageDir::of(p).max_slots()
    {
        return Err(format!("nonsensical number {n_slots} of page dir slots"));
    }
    if page_has_prefixes(p) {
        page_tail_validate(p)?;
    }
    let heap_top = usize::from(IndexPage::of(p).page.heap_top.get());
    if heap_top > page_dir_get_nth_slot(p, n_slots - 1) {
        return Err(format!(
            "record heap and dir overlap on a page, heap top {heap_top}, dir {}",
            page_dir_get_nth_slot(p, n_slots - 1)
        ));
    }
    if page_dir_slot_get_rec(p, 0) != page_infimum_for(comp) {
        return Err("slot 0 does not point to the infimum".into());
    }
    if page_dir_slot_get_rec(p, n_slots - 1) != page_supremum_for(comp) {
        return Err("last slot does not point to the supremum".into());
    }
    let mut count = 0usize;
    let mut own_count = 1usize;
    let mut slot_no = 0;
    let mut rec = page_infimum_for(comp);
    loop {
        if rec > heap_top || rec < page_infimum_for(comp) {
            return Err(format!("record {rec} is out of bounds"));
        }
        let rec_own = rec_get_n_owned(p, rec, comp);
        if rec_own != 0 {
            if rec_own != own_count {
                return Err(format!(
                    "wrong owned count {rec_own}, {own_count}, rec {rec}"
                ));
            }
            if page_dir_slot_get_rec(p, slot_no) != rec {
                return Err(format!(
                    "dir slot {slot_no} does not point to right rec {rec}"
                ));
            }
            own_count = 0;
            if !page_rec_is_supremum(rec) {
                slot_no += 1;
                if slot_no >= n_slots {
                    return Err("too few dir slots".into());
                }
            }
        }
        if page_rec_is_supremum(rec) {
            break;
        }
        let next = rec_get_next_offs(p, rec, comp);
        if next < page_infimum_for(comp) || next >= UNIV_PAGE_SIZE {
            return Err(format!(
                "next record offset {next} nonsensical for rec {rec}"
            ));
        }
        count += 1;
        if count > UNIV_PAGE_SIZE {
            return Err("page record list appears to be circular".into());
        }
        rec = next;
        own_count += 1;
    }
    if rec_get_n_owned(p, rec, comp) == 0 {
        return Err("n owned is zero in a supremum rec".into());
    }
    if slot_no != n_slots - 1 {
        return Err(format!("n slots wrong {slot_no}, {}", n_slots - 1));
    }
    if page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW != count + 1 {
        return Err(format!(
            "n recs wrong {} {}",
            page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW,
            count + 1
        ));
    }
    let mut rec = usize::from(IndexPage::of(p).page.free.get());
    while rec != 0 {
        // A record without data ends where it begins, also at the heap top.
        if rec < page_infimum_for(comp) || rec > heap_top {
            return Err(format!(
                "free list record has a nonsensical offset {rec}"
            ));
        }
        count += 1;
        if count > UNIV_PAGE_SIZE {
            return Err("page free list appears to be circular".into());
        }
        rec = rec_get_next_offs(p, rec, comp);
    }
    if page_dir_get_n_heap(p) != count + 1 {
        return Err(format!(
            "n heap is wrong {}, {}",
            page_dir_get_n_heap(p),
            count + 1
        ));
    }
    Ok(())
}

/// `page_validate`: checks the page against its index: the simple
/// structure, the order of the records, that records do not overlap,
/// the directory, `PAGE_N_RECS`, the data size, the free list and
/// `PAGE_N_HEAP`. Also checks (beyond 1.0.6) that every heap number below
/// `PAGE_N_HEAP` is used exactly once, and in the prefix format, that the
/// keys begin with the shared prefix (which may be shorter than possible)
/// and are below the high key, and the slots have the right prefixes.
pub fn page_validate(p: &[u8], index: &IndexDef) -> Result<(), String> {
    let comp = page_is_comp(p);
    if comp != index.comp {
        return Err("'compact format' flag mismatch".into());
    }
    page_simple_validate(p)?;
    let n_slots = page_dir_get_n_slots(p);
    let mut used = vec![false; UNIV_PAGE_SIZE];
    let mut heap_used = vec![false; page_dir_get_n_heap(p)];
    let mut count = 0usize;
    let mut data_size = 0usize;
    let mut own_count = 1usize;
    let mut slot_no = 0;
    let mut rec = page_get_infimum_rec(p);
    let mut old: Option<(usize, RecOffsets)> = None;
    let e = |e: DbErr| format!("{e:?}");
    loop {
        let offsets =
            page_rec_get_offsets(p, rec, index, usize::MAX).map_err(e)?;
        if comp
            && page_rec_is_user_rec(rec)
            && rec_get_node_ptr_flag(p, rec) == page_is_leaf(p)
        {
            return Err(format!("node_ptr flag mismatch on rec {rec}"));
        }
        page_rec_validate(p, rec, &offsets)?;
        let heap_no = rec_get_heap_no(p, rec, comp);
        if std::mem::replace(&mut heap_used[heap_no], true) {
            return Err(format!("heap no {heap_no} used twice (rec {rec})"));
        }
        if count >= PAGE_HEAP_NO_USER_LOW && !page_rec_is_supremum(rec) {
            let (orec, ooffs) = old.as_ref().expect("previous record");
            let (mut b1, mut b2) = (Vec::new(), Vec::new());
            let r1 = page_rec_whole(p, rec, &offsets, &mut b1).map_err(e)?;
            let r2 = page_rec_whole(p, *orec, ooffs, &mut b2).map_err(e)?;
            if cmp_whole_recs(&r1, &r2, index) != 1 {
                return Err(format!(
                    "records in wrong order on page {}: {} / {}",
                    crate::page::page0types::Page::new_checked(p)
                        .map(|x| x.page_no())
                        .unwrap_or(0),
                    rec_print(r2.b, r2.rec, &r2.offsets),
                    rec_print(r1.b, r1.rec, &r1.offsets)
                ));
            }
        }
        if page_rec_is_user_rec(rec) {
            data_size += offsets.size();
            if page_has_prefixes(p) {
                page_rec_validate_prefix(p, rec, index, slot_no)?;
            }
        }
        let start = rec_get_start(rec, &offsets);
        for b in &mut used[start..start + offsets.size()] {
            if std::mem::replace(b, true) {
                return Err(format!("record overlaps another: rec {rec}"));
            }
        }
        let rec_own = rec_get_n_owned(p, rec, comp);
        if rec_own != 0 {
            if rec_own != own_count {
                return Err(format!(
                    "wrong owned count {rec_own}, {own_count}"
                ));
            }
            if page_dir_slot_get_rec(p, slot_no) != rec {
                return Err(format!(
                    "dir slot {slot_no} does not point to right rec {rec}"
                ));
            }
            page_dir_slot_check(p, slot_no)?;
            own_count = 0;
            if !page_rec_is_supremum(rec) {
                slot_no += 1;
            }
        }
        if page_rec_is_supremum(rec) {
            if page_has_prefixes(p) {
                let last =
                    old.map(|o| o.0).filter(|&r| page_rec_is_user_rec(r));
                if page_is_truncated(p) {
                    let infimum = page_get_infimum_rec(p);
                    let first = page_rec_get_next(p, infimum).map_err(e)?;
                    let first =
                        Some(first).filter(|&r| page_rec_is_user_rec(r));
                    page_limits_validate(p, index, first, last)?;
                } else {
                    page_high_key_validate(p, index, last)?;
                }
            }
            break;
        }
        count += 1;
        own_count += 1;
        old = Some((rec, offsets));
        rec = page_rec_get_next(p, rec).map_err(e)?;
    }
    if rec_get_n_owned(p, rec, comp) == 0 {
        return Err("n owned is zero".into());
    }
    if slot_no != n_slots - 1 {
        return Err(format!("n slots wrong {slot_no} {}", n_slots - 1));
    }
    if page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW != count + 1 {
        return Err(format!(
            "n recs wrong {} {}",
            page_get_n_recs(p) + PAGE_HEAP_NO_USER_LOW,
            count + 1
        ));
    }
    if data_size != page_get_data_size(p) {
        return Err(format!(
            "summed data size {data_size}, returned by func {}",
            page_get_data_size(p)
        ));
    }
    let mut rec = usize::from(IndexPage::of(p).page.free.get());
    while rec != 0 {
        let offsets =
            page_rec_get_offsets(p, rec, index, usize::MAX).map_err(e)?;
        page_rec_validate(p, rec, &offsets)?;
        let heap_no = rec_get_heap_no(p, rec, comp);
        if std::mem::replace(&mut heap_used[heap_no], true) {
            return Err(format!(
                "heap no {heap_no} used twice (free rec {rec})"
            ));
        }
        count += 1;
        let start = rec_get_start(rec, &offsets);
        for b in &mut used[start..start + offsets.size()] {
            if std::mem::replace(b, true) {
                return Err(format!(
                    "free record overlaps another: rec {rec}"
                ));
            }
        }
        rec = rec_get_next_offs(p, rec, comp);
    }
    if page_dir_get_n_heap(p) != count + 1 {
        return Err(format!(
            "n heap is wrong {} {}",
            page_dir_get_n_heap(p),
            count + 1
        ));
    }
    if let Some(h) = heap_used.iter().position(|u| !u) {
        return Err(format!("heap no {h} is not used by any record"));
    }
    Ok(())
}

/// Makes what is left of a damaged leaf page readable, for `force_recovery`:
/// follows the record list as far as it makes sense, and builds the
/// directory and the header anew for the records found. 1.0.6 uses the page
/// as it is, and a cursor leaves it where the list ends; a search can crash.
///
/// The page must not be written afterwards, because the other records would
/// be lost. The records get new heap numbers, for their locks: always the
/// same ones, however often the page is read. A page in the prefix format
/// loses it, because the prefixes in its slots can't be built without the
/// index. It has the same records without it. Only a truncated page keeps its
/// format, because its tail has the beginning of all keys. The prefixes in its
/// slots are zeros then, and nobody reads them. If the tail can't be right, the
/// page loses the format, too ([`page_has_lost_format`]). Damage in the bytes
/// that are left out, or another possible number of them, gives all records
/// wrong keys, and nobody notices.
pub(crate) fn page_salvage_leaf(p: &mut [u8]) {
    let truncated =
        page_is_comp(p) && page_is_truncated(p) && page_salvage_tail(p);
    if !truncated {
        let flags = IndexPage::of(p).page.n_heap.get() & !0x4000;
        set!(Unlogged(&mut *p), IndexPage, page.n_heap, flags);
    }
    let comp = page_is_comp(p);
    let (infimum, supremum) =
        (page_infimum_for(comp), page_supremum_for(comp));
    let n_owned = PAGE_DIR_SLOT_MAX_N_OWNED;
    let extra =
        if comp { REC_N_NEW_EXTRA_BYTES } else { REC_N_OLD_EXTRA_BYTES };
    let mut recs: Vec<usize> = Vec::new();
    // The bytes of the headers so far, which must not overlap.
    let mut taken = vec![false; UNIV_PAGE_SIZE];
    taken[..supremum + 8].fill(true);
    let mut rec = infimum;
    loop {
        rec = rec_get_next_offs(p, rec, comp);
        // No record can be where the directory will be.
        let dir = page_dir_get_nth_slot(p, recs.len() / n_owned + 2);
        if rec <= supremum
            || rec >= dir
            || taken[rec - extra..rec].contains(&true)
            || comp && rec_get_status(p, rec) != REC_STATUS_ORDINARY
        {
            break;
        }
        taken[rec - extra..rec].fill(true);
        recs.push(rec);
    }
    if !comp {
        // Every record of a leaf has the same number of fields.
        let n_fields = |p: &[u8], r: usize| rec_get_n_fields_old(p, r);
        let mut all: Vec<_> = recs.iter().map(|&r| n_fields(p, r)).collect();
        all.sort_unstable();
        let usual = all.get(all.len() / 2).copied();
        recs.retain(|&r| Some(n_fields(p, r)) == usual);
    }
    let n_slots = recs.len() / n_owned + 2;
    if truncated {
        let dir = page_dir_get_nth_slot(p, n_slots - 1);
        let end = PageDir::of(p).end;
        p[dir..end].fill(0);
    }
    let mut prev = infimum;
    page_dir_slot_set_ptr(p, 0, infimum);
    rec_set_n_owned(p, infimum, comp, 1);
    for (i, &rec) in recs.iter().enumerate() {
        rec_set_next_offs(p, prev, comp, rec);
        let last = (i + 1) % n_owned == 0;
        rec_set_n_owned(p, rec, comp, if last { n_owned } else { 0 });
        if last {
            page_dir_slot_set_ptr(p, (i + 1) / n_owned, rec);
        }
        rec_set_heap_no(p, rec, comp, PAGE_HEAP_NO_USER_LOW + i);
        prev = rec;
    }
    rec_set_next_offs(p, prev, comp, supremum);
    rec_set_next_offs(p, supremum, comp, 0);
    rec_set_n_owned(p, supremum, comp, recs.len() % n_owned + 1);
    page_dir_slot_set_ptr(p, n_slots - 1, supremum);
    page_dir_set_n_slots(p, n_slots);
    page_dir_set_n_heap(p, PAGE_HEAP_NO_USER_LOW + recs.len());
    let dir = page_dir_get_nth_slot(p, n_slots - 1);
    let mut w = Unlogged(p);
    set!(w, IndexPage, page.heap_top, dir as u16);
    set!(w, IndexPage, page.n_recs, recs.len() as u16);
    set!(w, IndexPage, page.free, 0u16);
    set!(w, IndexPage, page.garbage, 0u16);
    set!(w, IndexPage, page.last_insert, 0u16);
    set!(w, IndexPage, page.direction, PAGE_SALVAGED);
}

/// Leaves only the high key and the number of bytes left out in the tail of a
/// damaged truncated page. The low key goes, because the directory would be
/// written over records if its length were wrong. Returns `false`, with nothing
/// changed, if the sizes can't be right.
fn page_salvage_tail(p: &mut [u8]) -> bool {
    let high = usize::from(PageTail::of(p).high_key_len.get());
    let n_left_out = page_get_n_left_out(p);
    if !limit_sizes_are_possible(PAGE_TRUNCATED, n_left_out, high, 0) {
        return false;
    }
    p[PAGE_TAIL..PAGE_TAIL + size_of::<PageTail>()].fill(0);
    let mut w = Unlogged(p);
    let mut tail = w.sub(PAGE_TAIL, size_of::<PageTail>());
    set!(tail, PageTail, flags, PAGE_TRUNCATED | PAGE_LOW_UNKNOWN);
    set!(tail, PageTail, high_key_len, high as u16);
    set!(tail, PageTail, high_key_header, n_left_out as u16);
    true
}

/// Whether `p` was made by [`page_salvage_leaf`]. Its records may lack their
/// order, and some can't be parsed. Nobody changes it, and it is the same
/// whenever it is read again.
#[inline]
pub(crate) fn page_is_salvaged(p: &[u8]) -> bool {
    IndexPage::of(p).page.direction.get() == PAGE_SALVAGED
}

/// Whether the damage of a salvaged page has reached the bytes that say if it
/// is truncated and how much it leaves out. Then its records would be read as
/// other rows.
pub(crate) fn page_has_lost_format(p: &[u8], index: &IndexDef) -> bool {
    page_is_salvaged(p) && page_is_truncated(p) != index.has_truncated_pages()
}

/// `page_header_print`.
pub fn page_header_print(p: &[u8]) -> String {
    let h = &IndexPage::of(p).page;
    let mut s = String::new();
    let _ = write!(
        s,
        "n_dir_slots {}, heap_top {}, n_heap {}, free {}, garbage {}, last_insert {}, \
         direction {}, n_direction {}, n_recs {}, level {}, comp {}",
        page_dir_get_n_slots(p),
        h.heap_top.get(),
        page_dir_get_n_heap(p),
        h.free.get(),
        h.garbage.get(),
        h.last_insert.get(),
        h.direction.get(),
        h.n_direction.get(),
        page_get_n_recs(p),
        page_get_level(p),
        page_is_comp(p),
    );
    s
}

/// Copies `src` and returns it; used where 1.0.6 reads one page while
/// writing another one of the same mini-transaction.
pub fn page_snapshot(src: &[u8]) -> Vec<u8> {
    src.to_vec()
}

/// Used by [`crate::page::page0cur`] for the copy helper.
pub(crate) fn copy_rec_to(
    dst: &mut [u8],
    dst_start: usize,
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> Result<usize, DbErr> {
    rec_copy(dst, dst_start, src, rec, offsets)
}
