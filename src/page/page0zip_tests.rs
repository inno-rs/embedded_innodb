//! Tests of the compressed page codec (`page0zip`): golden round trips
//! of pages built with the page layer at every compressed page size,
//! the modification log writers mirroring `page_cur_insert_rec_zip`,
//! `page_cur_delete_rec` and the in-place updates, the redo records, and
//! property tests. The byte identity with the C library is checked
//! against the oracle in `harness/tests/c_oracle_zip.rs`.
#![cfg(test)]

use std::collections::BTreeMap;

use proptest::prelude::*;

use crate::{
    data::data0types::{
        DATA_BINARY, DATA_BLOB, DATA_FIXBINARY, DATA_INT, DATA_NOT_NULL,
        DATA_ROLL_PTR, DATA_SYS, DATA_TRX_ID, DATA_VARCHAR,
    },
    fil::fil0types::{FIL_PAGE_NEXT, FIL_PAGE_PREV},
    innodb::innodb0types::{TrxId, UNIV_PAGE_SIZE},
    log::log0recv::{MlogBody, MlogRecord, ParseError, recv_parse_log_rec},
    mtr::mtr0types::MlogType,
    page::{
        page0cur::page_cur_insert_rec_low,
        page0page::{
            PAGE_DATA, PAGE_DIR_SLOT_MAX_N_OWNED, PAGE_DIRECTION, PAGE_FREE,
            PAGE_HEADER, PAGE_LAST_INSERT, PAGE_LEFT, PAGE_N_DIRECTION,
            PAGE_N_RECS, PAGE_NEW_INFIMUM, PAGE_NEW_SUPREMUM,
            PAGE_NO_DIRECTION, PAGE_RIGHT, page_create,
            page_dir_find_owner_slot, page_dir_split_slot, page_get_n_recs,
            page_header_get_field, page_header_set_field, page_is_leaf,
            page_mem_alloc_free, page_mem_alloc_heap, page_rec_find_owner_rec,
            page_rec_get_next, page_rec_set_next, page_set_index_id,
            page_set_level, page_set_max_trx_id,
        },
        page0types::PageRedo,
        page0zip::*,
    },
    rem::{
        rem0rec::{
            BTR_EXTERN_FIELD_REF_SIZE, REC_INFO_MIN_REC_FLAG,
            REC_N_NEW_EXTRA_BYTES, REC_STATUS_NODE_PTR, REC_STATUS_ORDINARY,
            RecOffsets, rec_copy, rec_get_heap_no, rec_get_n_owned,
            rec_get_next_offs, rec_get_offsets, rec_get_offsets_reverse,
            rec_set_deleted_flag, rec_set_heap_no, rec_set_n_owned,
        },
        rem0types::{DICT_CLUSTERED, DICT_UNIQUE, FieldDef, IndexDef},
    },
};

pub(crate) const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];
pub(crate) const FIL_NULL: u32 = 0xFFFF_FFFF;

// ---------------------------------------------------------------------------
// Indexes and records.

/// A clustered index (id INT, DB_TRX_ID, DB_ROLL_PTR, a VARCHAR(100)
/// NULL, b BINARY(10) NULL, c BLOB NULL, d INT, e VARBINARY(300)).
pub(crate) fn clust_index() -> IndexDef {
    let nn = DATA_NOT_NULL as u32;
    let fields = vec![
        FieldDef::new(DATA_INT as u16, nn, 4, true),
        FieldDef::new(DATA_SYS as u16, DATA_TRX_ID as u32 | nn, 6, true),
        FieldDef::new(DATA_SYS as u16, DATA_ROLL_PTR as u32 | nn, 7, true),
        FieldDef::new(DATA_VARCHAR as u16, 0, 100, true),
        FieldDef::new(DATA_FIXBINARY as u16, 0, 10, true),
        FieldDef::new(DATA_BLOB as u16, 0, 0, true),
        FieldDef::new(DATA_INT as u16, nn, 4, true),
        FieldDef::new(DATA_BINARY as u16, nn, 300, true),
    ];
    let mut index =
        IndexDef::new(77, 5, 3, true, DICT_CLUSTERED | DICT_UNIQUE, 1, fields);
    index.format_zip = true;
    index
}

/// A secondary index (a VARCHAR(100) NULL, b BINARY(10) NULL, id INT).
pub(crate) fn sec_index() -> IndexDef {
    let fields = vec![
        FieldDef::new(DATA_VARCHAR as u16, 0, 100, true),
        FieldDef::new(DATA_FIXBINARY as u16, 0, 10, true),
        FieldDef::new(DATA_INT as u16, DATA_NOT_NULL as u32, 4, true),
    ];
    let mut index = IndexDef::new(78, 5, 4, true, 0, 3, fields);
    index.format_zip = true;
    index
}

/// One field value: `None` is SQL NULL; `ext` marks a column stored
/// externally (the value then ends with the BLOB pointer).
#[derive(Clone, Debug)]
pub(crate) struct Val {
    pub(crate) data: Option<Vec<u8>>,
    pub(crate) ext: bool,
}

pub(crate) fn v(data: &[u8]) -> Val {
    Val { data: Some(data.to_vec()), ext: false }
}

pub(crate) fn null() -> Val {
    Val { data: None, ext: false }
}

/// Builds a COMPACT record of `index` (heap_no 0, next 0): returns the
/// buffer and the origin. `child` makes it a node pointer.
pub(crate) fn build_rec(
    index: &IndexDef,
    vals: &[Val],
    child: Option<u32>,
) -> (Vec<u8>, usize) {
    let mut nulls = vec![0u8; index.n_nullable.div_ceil(8)];
    let mut lens = Vec::new();
    let mut data = Vec::new();
    let mut null_bit = 0;
    for (i, val) in vals.iter().enumerate() {
        let f = index.field(i);
        if f.nullable() {
            if val.data.is_none() {
                nulls[null_bit / 8] |= 1 << (null_bit % 8);
            }
            null_bit += 1;
        }
        let Some(d) = &val.data else { continue };
        if f.fixed_len == 0 {
            let len = d.len();
            if val.ext {
                lens.push(0xc0 | (len >> 8) as u8);
                lens.push(len as u8);
            } else if f.is_big() && len >= 128 {
                lens.push(0x80 | (len >> 8) as u8);
                lens.push(len as u8);
            } else {
                lens.push(len as u8);
            }
        } else {
            assert_eq!(d.len(), f.fixed_len as usize, "field {i}");
        }
        data.extend_from_slice(d);
    }
    let status = if let Some(c) = child {
        data.extend_from_slice(&c.to_be_bytes());
        REC_STATUS_NODE_PTR
    } else {
        REC_STATUS_ORDINARY
    };
    let mut extra: Vec<u8> = nulls.into_iter().chain(lens).collect();
    extra.reverse();
    let origin = extra.len() + REC_N_NEW_EXTRA_BYTES;
    let mut buf = extra;
    buf.extend_from_slice(&[0, 0, status, 0, 0]);
    buf.extend_from_slice(&data);
    (buf, origin)
}

/// The key of a record built by the generators: the first 4 data bytes.
pub(crate) fn rec_key(page: &[u8], rec: usize, index: &IndexDef) -> u32 {
    let offsets = rec_get_offsets(page, rec, index, usize::MAX).unwrap();
    let n = if index.is_clust() { 0 } else { 2 };
    let (s, _) = offsets.nth(n);
    u32::from_be_bytes(page[rec + s..rec + s + 4].try_into().unwrap())
}

/// Deterministic pseudo-random bytes.
pub(crate) fn bytes(seed: u32, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(12345);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            // Compressible: mostly small letters.
            b'a' + (x % 7) as u8
        })
        .collect()
}

/// The values of clustered record `key`; `ext` makes column c external.
pub(crate) fn clust_vals(key: u32, ext: bool) -> Vec<Val> {
    let k = key.to_be_bytes();
    let mut trx = [0u8; 6];
    trx[2..].copy_from_slice(&(key * 3 + 1).to_be_bytes());
    let mut roll = [0u8; 7];
    roll[3..].copy_from_slice(&(key * 7 + 5).to_be_bytes());
    let a = if key % 5 == 3 {
        null()
    } else {
        v(&bytes(key, (key % 37) as usize))
    };
    let b = if key % 4 == 1 { null() } else { v(&bytes(key + 1, 10)) };
    let c = if ext {
        let mut d = bytes(key + 2, (key % 3) as usize * 10);
        let mut r = [0u8; BTR_EXTERN_FIELD_REF_SIZE];
        r[..4].copy_from_slice(&5u32.to_be_bytes());
        r[4..8].copy_from_slice(&(1000 + key).to_be_bytes());
        r[8..12].copy_from_slice(&38u32.to_be_bytes());
        r[16..].copy_from_slice(&(key * 100).to_be_bytes());
        d.extend_from_slice(&r);
        Val { data: Some(d), ext: true }
    } else if key % 3 == 0 {
        null()
    } else {
        v(&bytes(key + 2, (key % 150) as usize))
    };
    let e = bytes(key + 3, (key * 13 % 140) as usize);
    vec![
        v(&k),
        v(&trx),
        v(&roll),
        a,
        b,
        c,
        v(&(key ^ 0x55).to_be_bytes()),
        v(&e),
    ]
}

/// The values of secondary record `key`.
pub(crate) fn sec_vals(key: u32) -> Vec<Val> {
    let a = if key % 5 == 3 {
        null()
    } else {
        v(&bytes(key, (key % 37) as usize))
    };
    let b = if key % 4 == 1 { null() } else { v(&bytes(key + 1, 10)) };
    vec![a, b, v(&key.to_be_bytes())]
}

/// The node pointer values of `key` (the unique prefix).
pub(crate) fn node_vals(index: &IndexDef, key: u32) -> Vec<Val> {
    if index.is_clust() { vec![v(&key.to_be_bytes())] } else { sec_vals(key) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Leaf page of the clustered index.
    Clust,
    /// Leaf page of the clustered index, every third record with an
    /// externally stored column.
    ClustExt,
    /// Leaf page of the secondary index.
    Sec,
    /// Node pointer page of the clustered index (leftmost: min rec flag).
    ClustNode,
    /// Node pointer page of the secondary index.
    SecNode,
}

impl Kind {
    pub(crate) const ALL: [Kind; 5] = [
        Kind::Clust,
        Kind::ClustExt,
        Kind::Sec,
        Kind::ClustNode,
        Kind::SecNode,
    ];

    pub(crate) fn index(self) -> IndexDef {
        match self {
            Kind::Clust | Kind::ClustExt | Kind::ClustNode => clust_index(),
            Kind::Sec | Kind::SecNode => sec_index(),
        }
    }

    pub(crate) fn leaf(self) -> bool {
        matches!(self, Kind::Clust | Kind::ClustExt | Kind::Sec)
    }

    /// The record of `key`.
    pub(crate) fn rec(self, index: &IndexDef, key: u32) -> (Vec<u8>, usize) {
        match self {
            Kind::Clust => build_rec(index, &clust_vals(key, false), None),
            Kind::ClustExt => {
                build_rec(index, &clust_vals(key, key % 3 == 0), None)
            }
            Kind::Sec => build_rec(index, &sec_vals(key), None),
            Kind::ClustNode | Kind::SecNode => {
                build_rec(index, &node_vals(index, key), Some(100 + key))
            }
        }
    }
}

/// An empty uncompressed page of `kind`.
pub(crate) fn new_page(kind: Kind, index: &IndexDef) -> Vec<u8> {
    let mut p = vec![0u8; UNIV_PAGE_SIZE];
    page_create(&mut p, true).unwrap();
    page_set_index_id(&mut p, index.id);
    if !kind.leaf() {
        page_set_level(&mut p, 1);
    }
    let prev = if kind == Kind::ClustNode { FIL_NULL } else { 41 };
    p[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].copy_from_slice(&prev.to_be_bytes());
    p[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4].copy_from_slice(&43u32.to_be_bytes());
    if kind == Kind::Sec {
        page_set_max_trx_id(&mut p, TrxId(0x1234));
    }
    p
}

/// The record before which `key` goes (its predecessor).
pub(crate) fn pred(map: &BTreeMap<u32, usize>, key: u32) -> usize {
    map.range(..key).next_back().map_or(PAGE_NEW_INFIMUM, |(_, &r)| r)
}

/// Sets the min rec flag of the first record of a leftmost node pointer
/// page (as btr_set_min_rec_mark does).
pub(crate) fn fix_min_rec(page: &mut [u8]) {
    if page_is_leaf(page)
        || u32::from_be_bytes(
            page[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].try_into().unwrap(),
        ) != FIL_NULL
    {
        return;
    }
    let mut r = rec_get_next_offs(page, PAGE_NEW_INFIMUM, true);
    while r != PAGE_NEW_SUPREMUM {
        page[r - REC_N_NEW_EXTRA_BYTES] &= !REC_INFO_MIN_REC_FLAG;
        r = rec_get_next_offs(page, r, true);
    }
    let first = rec_get_next_offs(page, PAGE_NEW_INFIMUM, true);
    if first != PAGE_NEW_SUPREMUM {
        page[first - REC_N_NEW_EXTRA_BYTES] |= REC_INFO_MIN_REC_FLAG;
    }
}

/// Inserts `key` into the uncompressed page (no compressed page).
fn insert_plain(
    page: &mut [u8],
    kind: Kind,
    index: &IndexDef,
    map: &mut BTreeMap<u32, usize>,
    key: u32,
) -> bool {
    let (buf, origin) = kind.rec(index, key);
    let offsets = rec_get_offsets(&buf, origin, index, usize::MAX).unwrap();
    let cur = pred(map, key);
    match page_cur_insert_rec_low(page, cur, index, &buf, origin, &offsets)
        .unwrap()
    {
        Some(r) => {
            map.insert(key, r);
            fix_min_rec(page);
            true
        }
        None => false,
    }
}

/// The page content that a round trip must reproduce: everything from
/// `PAGE_HEADER` up to the trailer (what page_zip_validate compares).
pub(crate) fn body(page: &[u8]) -> &[u8] {
    &page[PAGE_HEADER..UNIV_PAGE_SIZE - 8]
}

/// Compresses `page`, checks the round trip, and returns the image.
pub(crate) fn round_trip(
    page: &[u8],
    index: &IndexDef,
    zip_size: usize,
) -> Option<PageZipDes> {
    let mut zip = PageZipDes::new(zip_size);
    if !page_zip_compress(&mut zip, page, index, None) {
        return None;
    }
    assert!(!zip.m_nonempty);
    assert_eq!(zip.m_start, zip.m_end);
    // Decompress into a fresh (garbage-filled) frame.
    let mut frame = vec![0xa5u8; UNIV_PAGE_SIZE];
    let mut z2 = zip.clone();
    z2.reset_log();
    assert!(page_zip_decompress(&mut z2, &mut frame), "decompress");
    assert_eq!(z2, zip, "descriptor after decompress");
    assert_eq!(body(&frame), body(page), "round trip content");
    assert!(page_zip_validate(&zip, page), "validate");
    // Recompressing the decompressed frame gives the same image.
    let mut z3 = PageZipDes::new(zip_size);
    assert!(page_zip_compress(&mut z3, &frame, index, None));
    assert_eq!(z3, zip, "recompress");
    Some(zip)
}

// ---------------------------------------------------------------------------
// Golden round trips.

/// Fills a page of `kind` with keys in `order` while it still compresses
/// at `zip_size`; checks the round trip after every insert.
fn fill_and_check(kind: Kind, zip_size: usize, order: &[u32]) -> usize {
    let index = kind.index();
    let mut page = new_page(kind, &index);
    let mut map = BTreeMap::new();
    round_trip(&page, &index, zip_size).expect("empty page compresses");
    let mut n = 0;
    for &key in order {
        let before = page.clone();
        let before_map = map.clone();
        if !insert_plain(&mut page, kind, &index, &mut map, key) {
            break;
        }
        if round_trip(&page, &index, zip_size).is_none() {
            // Does not fit: failure leaves the descriptor intact.
            let mut zip = PageZipDes::new(zip_size);
            assert!(page_zip_compress(&mut zip, &before, &index, None));
            let saved = zip.clone();
            assert!(!page_zip_compress(&mut zip, &page, &index, None));
            assert_eq!(zip, saved, "failed compression changed page_zip");
            drop((before, before_map));
            break;
        }
        n += 1;
    }
    assert!(n > 0, "{kind:?} at {zip_size}: nothing fits");
    n
}

#[test]
fn round_trip_every_kind_and_size_ascending() {
    let order: Vec<u32> = (1..2000).collect();
    for kind in Kind::ALL {
        let mut last = 0;
        for zip_size in ZIP_SIZES {
            let n = fill_and_check(kind, zip_size, &order);
            assert!(n >= last, "{kind:?}: {n} records at {zip_size}");
            last = n;
        }
    }
}

#[test]
fn round_trip_every_kind_and_size_random_order() {
    for kind in Kind::ALL {
        for zip_size in ZIP_SIZES {
            let mut order: Vec<u32> = (1..2000).collect();
            // A fixed permutation.
            let mut x = zip_size as u32 + kind as u32;
            for i in (1..order.len()).rev() {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                order.swap(i, (x as usize >> 4) % (i + 1));
            }
            fill_and_check(kind, zip_size, &order);
        }
    }
}

/// Deleted records (free list garbage), delete marks, several directory
/// slots: deletes as the compressed path does them (info bits and
/// n_owned of a freed record are zeroed, BLOB pointers cleared).
#[test]
fn round_trip_with_free_list_and_delete_marks() {
    for kind in Kind::ALL {
        let index = kind.index();
        let mut page = new_page(kind, &index);
        let mut map = BTreeMap::new();
        for key in 1..60 {
            assert!(insert_plain(&mut page, kind, &index, &mut map, key));
        }
        for key in (2..60).step_by(4) {
            let rec = map.remove(&key).unwrap();
            let offsets =
                rec_get_offsets(&page, rec, &index, usize::MAX).unwrap();
            crate::page::page0cur::page_cur_delete_rec(
                &mut page, None, rec, &index, &offsets,
            )
            .unwrap();
            page[rec - REC_N_NEW_EXTRA_BYTES] = 0;
            clear_blob_ptrs(&mut page, rec, &offsets);
        }
        fix_min_rec(&mut page);
        if kind.leaf() {
            for key in (3..60).step_by(5) {
                if let Some(&rec) = map.get(&key) {
                    rec_set_deleted_flag(&mut page, rec, true, true);
                }
            }
        }
        for zip_size in [8192, 16384] {
            round_trip(&page, &index, zip_size)
                .unwrap_or_else(|| panic!("{kind:?} at {zip_size}"));
        }
    }
}

fn clear_blob_ptrs(page: &mut [u8], rec: usize, offsets: &RecOffsets) {
    for i in 0..offsets.n_fields() {
        if offsets.nth_extern(i) {
            let (s, l) = offsets.nth(i);
            let end = rec + s + l.unwrap();
            page[end - BTR_EXTERN_FIELD_REF_SIZE..end].fill(0);
        }
    }
}

#[test]
fn fields_encode_decode() {
    use super::{
        page0zip_compress::{UNDEF, page_zip_fields_encode},
        page0zip_decompress::page_zip_fields_decode,
    };
    let index = clust_index();
    let mut buf = Vec::new();
    page_zip_fields_encode(index.n_fields(), &index, 1, &mut buf);
    // id+trx_id merged? No: DB_TRX_ID starts a new column. Columns:
    // (id: fixed 4 NN), (trx+roll: fixed 13 NN), a (var NULL), b (fixed
    // 10 NULL), c (big var NULL), (d: fixed 4 NN), e (big var NN), trx=1.
    assert_eq!(
        buf,
        [4 << 1 | 1, 13 << 1 | 1, 0, 10 << 1, 0x7e, 4 << 1 | 1, 0x7f, 1]
    );
    let (d, trx) = page_zip_fields_decode(&buf, true).unwrap();
    assert_eq!(trx, 1);
    assert!(d.is_clust());
    assert_eq!(d.n_fields(), 7);
    assert_eq!(d.n_nullable, 3);
    assert_eq!(d.field(1).fixed_len, 13);
    assert!(
        d.field(4).is_big() && d.field(6).is_big() && !d.field(2).is_big()
    );

    // Node pointers: n_unique_in_tree fields and n_nullable.
    buf.clear();
    page_zip_fields_encode(index.n_unique_in_tree(), &index, UNDEF, &mut buf);
    assert_eq!(buf, [4 << 1 | 1, 3]);
    let (d, trx) = page_zip_fields_decode(&buf, false).unwrap();
    assert_eq!((d.n_fields(), d.n_nullable, trx), (1, 3, UNDEF));

    // Secondary leaf: trx_id position 0.
    let index = sec_index();
    buf.clear();
    page_zip_fields_encode(index.n_fields(), &index, 0, &mut buf);
    assert_eq!(buf, [0, 10 << 1, 4 << 1 | 1, 0]);
    let (d, trx) = page_zip_fields_decode(&buf, true).unwrap();
    assert_eq!((d.n_fields(), trx, d.is_clust()), (3, UNDEF, false));

    // Corrupt: trx_id position out of range; truncated 2-byte entry.
    assert!(page_zip_fields_decode(&[3, 9], true).is_none());
    assert!(page_zip_fields_decode(&[3, 0x81], true).is_none());
    assert!(page_zip_fields_decode(&[], true).is_none());
    // Long fixed columns: 2-byte encoding, split at 768 bytes.
    let nn = DATA_NOT_NULL as u32;
    let long = IndexDef::new(
        1,
        0,
        0,
        true,
        0,
        3,
        vec![
            FieldDef::new(DATA_FIXBINARY as u16, nn, 500, true),
            FieldDef::new(DATA_FIXBINARY as u16, nn, 500, true),
            FieldDef::new(DATA_FIXBINARY as u16, 0, 200, true),
        ],
    );
    buf.clear();
    page_zip_fields_encode(3, &long, 0, &mut buf);
    let e500 = 500 << 1 | 1;
    let e200 = 200 << 1;
    assert_eq!(
        buf,
        [
            (0x80 | e500 >> 8) as u8,
            e500 as u8,
            (0x80 | e500 >> 8) as u8,
            e500 as u8,
            (0x80 | e200 >> 8) as u8,
            e200 as u8,
            0
        ]
    );
    let (d, _) = page_zip_fields_decode(&buf, true).unwrap();
    assert_eq!(d.n_fields(), 3);
    assert_eq!(d.field(0).fixed_len, 500);
    assert_eq!(d.n_nullable, 1);
}

#[test]
fn inline_helpers() {
    let index = clust_index();
    let mut page = new_page(Kind::Clust, &index);
    let mut map = BTreeMap::new();
    for key in 1..10 {
        insert_plain(&mut page, Kind::Clust, &index, &mut map, key);
    }
    let zip = round_trip(&page, &index, 4096).unwrap();
    assert!(page_zip_simple_validate(&zip));
    // 9 records: 9 * (2 + 13) bytes of trailer.
    assert_eq!(page_zip_get_trailer_len(&zip, true), 9 * 15);
    assert_eq!(page_zip_get_trailer_len(&zip, false), 9 * 2);
    assert_eq!(page_zip_dir_size(&zip), 18);
    assert_eq!(page_zip_dir_user_size(&zip), 18);
    let max = page_zip_max_ins_size(&zip, true);
    assert_eq!(max, 4096 - 10 * 15 - zip.m_end as isize - 3);
    // length - (REC_N_NEW_EXTRA_BYTES - 2) + trailer + entry + m_end
    // < size: up to max + 5 bytes fit.
    assert!(page_zip_available(&zip, true, max as usize + 5, true));
    assert!(!page_zip_available(&zip, true, max as usize + 6, true));
    for (i, (_, &rec)) in map.iter().enumerate() {
        assert_eq!(page_zip_dir_get(&zip, i) & PAGE_ZIP_DIR_SLOT_MASK, rec);
        assert!(page_zip_dir_find(&zip, rec).is_some());
        assert!(page_zip_dir_find_free(&zip, rec).is_none());
    }
    // compressBound of this zlib: 2 * (8 + 1) = 18 bytes of input.
    let bound = compress_bound(18);
    assert!(bound >= 18 + 11);
    assert_eq!(
        page_zip_empty_size(8, 16384),
        16384 - (PAGE_DATA + 2 + 13 + 1 + 1 - 5) - bound
    );
    assert_eq!(page_zip_empty_size(8, 0), 0);
    assert!(!page_zip_rec_needs_ext(200, true, 8, 1024));
    assert!(page_zip_rec_needs_ext(1000, true, 8, 1024));
    assert!(page_zip_rec_needs_ext(8200, true, 8, 0));
    assert!(!page_zip_rec_needs_ext(7000, true, 8, 0));
    assert!(!zlib_version().is_empty());
}

#[test]
fn rec_get_offsets_reverse_matches_forward() {
    for kind in Kind::ALL {
        let index = kind.index();
        for key in [1, 2, 3, 4, 7, 9, 30, 99] {
            let (buf, origin) = kind.rec(&index, key);
            let fwd =
                rec_get_offsets(&buf, origin, &index, usize::MAX).unwrap();
            let mut extra: Vec<u8> = buf
                [origin - fwd.extra_size()..origin - REC_N_NEW_EXTRA_BYTES]
                .to_vec();
            extra.reverse();
            let rev =
                rec_get_offsets_reverse(&extra, &index, !kind.leaf()).unwrap();
            assert_eq!(rev, fwd, "{kind:?} {key}");
        }
    }
}

#[test]
fn decompress_rejects_corruption_without_panicking() {
    for kind in Kind::ALL {
        let index = kind.index();
        let mut page = new_page(kind, &index);
        let mut map = BTreeMap::new();
        for key in 1..40 {
            insert_plain(&mut page, kind, &index, &mut map, key);
        }
        let zip = round_trip(&page, &index, 8192).unwrap();
        let mut frame = vec![0u8; UNIV_PAGE_SIZE];
        let mut x = 7u32;
        for _ in 0..400 {
            let mut z = zip.clone();
            for _ in 0..1 + x % 4 {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let pos = (x >> 3) as usize % z.data.len();
                z.data[pos] ^= 1 << ((x >> 20) % 8);
            }
            let _ = page_zip_decompress(&mut z, &mut frame);
        }
        // Truncated descriptor values.
        let mut z = zip.clone();
        z.data[PAGE_HEADER + 4] = 0x7f; // n_heap huge
        assert!(!page_zip_decompress(&mut z, &mut frame));
    }
}

// ---------------------------------------------------------------------------
// The modification log: the compressed-page paths of the page layer.

/// An uncompressed page with its compressed image, kept in step.
struct ZPage {
    page: Vec<u8>,
    zip: PageZipDes,
    index: IndexDef,
    kind: Kind,
    map: BTreeMap<u32, usize>,
    /// Inserts that went through the modification log (not recompressed).
    logged: usize,
}

impl ZPage {
    fn new(kind: Kind, zip_size: usize) -> Self {
        let index = kind.index();
        let page = new_page(kind, &index);
        let mut zip = PageZipDes::new(zip_size);
        assert!(page_zip_compress(&mut zip, &page, &index, None));
        ZPage { page, zip, index, kind, map: BTreeMap::new(), logged: 0 }
    }

    fn check(&self) {
        assert!(page_zip_validate(&self.zip, &self.page), "validate");
    }

    /// The header fields page_header_set_field(page, page_zip, ..)
    /// writes to both pages.
    fn sync_header(&mut self) {
        self.zip.data[PAGE_HEADER..PAGE_DATA]
            .copy_from_slice(&self.page[PAGE_HEADER..PAGE_DATA]);
    }

    /// The owned flags rec_set_n_owned_new(.., page_zip, ..) writes.
    fn sync_owned(&mut self) {
        for i in 0..page_get_n_recs(&self.zip.data) {
            let r = page_zip_dir_get(&self.zip, i) & PAGE_ZIP_DIR_SLOT_MASK;
            let owned = rec_get_n_owned(&self.page, r, true) != 0;
            page_zip_rec_set_owned(&mut self.zip, r, owned);
        }
    }

    fn offsets(&self, rec: usize) -> RecOffsets {
        rec_get_offsets(&self.page, rec, &self.index, usize::MAX).unwrap()
    }

    /// `page_cur_insert_rec_zip`; `None` if the record does not fit.
    fn insert(&mut self, key: u32) -> Option<usize> {
        let (buf, origin) = self.kind.rec(&self.index, key);
        let offsets =
            rec_get_offsets(&buf, origin, &self.index, usize::MAX).unwrap();
        let rec_size = offsets.size();
        let cur = pred(&self.map, key);
        let clust = self.index.is_clust();

        if !page_zip_available(&self.zip, clust, rec_size, true) {
            // Insert and recompress the whole page
            // (page_cur_insert_rec_zip_reorg).
            let saved = self.page.clone();
            let ins = page_cur_insert_rec_low(
                &mut self.page,
                cur,
                &self.index,
                &buf,
                origin,
                &offsets,
            )
            .unwrap()?;
            fix_min_rec(&mut self.page);
            let mut zip = self.zip.clone();
            if !page_zip_compress(&mut zip, &self.page, &self.index, None) {
                self.page = saved;
                return None;
            }
            self.zip = zip;
            self.map.insert(key, ins);
            return Some(ins);
        }

        // 2. Space from the free list or the heap.
        let mut free_rec = page_header_get_field(&self.page, PAGE_FREE);
        let mut alloc = None;
        if free_rec != 0 {
            let foffsets = self.offsets(free_rec);
            let extra_size_diff =
                offsets.extra_size() as isize - foffsets.extra_size() as isize;
            let fits = foffsets.size() >= rec_size
                && (extra_size_diff == 0
                    || (extra_size_diff < 0
                        && foffsets.size() as isize
                            >= rec_size as isize - extra_size_diff));
            if fits {
                let insert_buf = (free_rec - foffsets.extra_size()) as isize
                    - extra_size_diff;
                let heap_no = rec_get_heap_no(&self.page, free_rec, true);
                let next = rec_get_next_offs(&self.page, free_rec, true);
                page_mem_alloc_free(&mut self.page, None, next, rec_size);
                if !page_is_leaf(&self.page) {
                    if foffsets.size() > rec_size {
                        let e = free_rec + foffsets.data_size();
                        self.page[e - 4..e].fill(0);
                    }
                } else if clust {
                    let t = foffsets.nth(1).0;
                    if 13 + t + foffsets.extra_size() > rec_size {
                        self.page[free_rec + t..free_rec + t + 13].fill(0);
                    }
                }
                alloc = Some((insert_buf as usize, heap_no));
            }
        }
        let (insert_buf, heap_no) = match alloc {
            Some(a) => a,
            None => {
                free_rec = 0;
                let a = page_mem_alloc_heap(&mut self.page, None, rec_size)?;
                self.sync_header();
                page_zip_dir_add_slot(&mut self.zip, clust);
                a
            }
        };

        // 3. Create the record.
        let ins = rec_copy(&mut self.page, insert_buf, &buf, origin, &offsets)
            .unwrap();
        // 4. Link it.
        let next = page_rec_get_next(&self.page, cur).unwrap();
        page_rec_set_next(&mut self.page, ins, next);
        page_rec_set_next(&mut self.page, cur, ins);
        let n = page_get_n_recs(&self.page);
        page_header_set_field(&mut self.page, PAGE_N_RECS, n + 1);
        // 5. n_owned and heap_no.
        rec_set_n_owned(&mut self.page, ins, true, 0);
        rec_set_heap_no(&mut self.page, ins, true, heap_no);
        self.sync_header();
        page_zip_dir_insert(
            &mut self.zip,
            cur,
            (free_rec != 0).then_some(free_rec),
            ins,
        );
        // 6. Last insert info.
        let p = &mut self.page;
        let last_insert = page_header_get_field(p, PAGE_LAST_INSERT);
        let direction = page_header_get_field(p, PAGE_DIRECTION);
        let n_direction = page_header_get_field(p, PAGE_N_DIRECTION);
        if last_insert == 0 {
            page_header_set_field(p, PAGE_DIRECTION, PAGE_NO_DIRECTION);
            page_header_set_field(p, PAGE_N_DIRECTION, 0);
        } else if last_insert == cur && direction != PAGE_LEFT {
            page_header_set_field(p, PAGE_DIRECTION, PAGE_RIGHT);
            page_header_set_field(p, PAGE_N_DIRECTION, n_direction + 1);
        } else if next == last_insert && direction != PAGE_RIGHT {
            page_header_set_field(p, PAGE_DIRECTION, PAGE_LEFT);
            page_header_set_field(p, PAGE_N_DIRECTION, n_direction + 1);
        } else {
            page_header_set_field(p, PAGE_DIRECTION, PAGE_NO_DIRECTION);
            page_header_set_field(p, PAGE_N_DIRECTION, 0);
        }
        page_header_set_field(p, PAGE_LAST_INSERT, ins);
        // 7./8. The owner record.
        let owner = page_rec_find_owner_rec(p, ins).unwrap();
        let n_owned = rec_get_n_owned(p, owner, true);
        rec_set_n_owned(p, owner, true, n_owned + 1);
        if n_owned == PAGE_DIR_SLOT_MAX_N_OWNED {
            let slot = page_dir_find_owner_slot(p, owner).unwrap();
            page_dir_split_slot(p, None, slot, &self.index).unwrap();
        }
        fix_min_rec(p);
        self.sync_header();
        self.sync_owned();
        let offsets = self.offsets(ins);
        page_zip_write_rec(
            &mut self.zip,
            &self.page,
            ins,
            &self.index,
            &offsets,
            true,
        );
        self.map.insert(key, ins);
        self.logged += 1;
        Some(ins)
    }

    /// `page_cur_delete_rec` on a compressed page.
    fn delete(&mut self, key: u32) {
        let rec = self.map.remove(&key).unwrap();
        let offsets = self.offsets(rec);
        let free = page_header_get_field(&self.page, PAGE_FREE);
        crate::page::page0cur::page_cur_delete_rec(
            &mut self.page,
            None,
            rec,
            &self.index,
            &offsets,
        )
        .unwrap();
        // page_zip_dir_delete decrements PAGE_N_RECS itself.
        let n = page_get_n_recs(&self.page);
        page_header_set_field(&mut self.page, PAGE_N_RECS, n + 1);
        page_zip_dir_delete(
            &mut self.zip,
            &mut self.page,
            rec,
            &self.index,
            &offsets,
            (free != 0).then_some(free),
        );
        fix_min_rec(&mut self.page);
        self.sync_header();
        self.sync_owned();
    }

    /// Delete-marks (or unmarks) `key`.
    fn delete_mark(&mut self, key: u32, flag: bool) {
        let rec = self.map[&key];
        rec_set_deleted_flag(&mut self.page, rec, true, flag);
        page_zip_rec_set_deleted(&mut self.zip, rec, flag);
    }

    /// Updates the data of `key` in place (same size), as
    /// btr_cur_update_in_place does with page_zip_write_rec(.., 0).
    fn update(&mut self, key: u32, salt: u8) {
        let rec = self.map[&key];
        let offsets = self.offsets(rec);
        // The last field (e, or the unique prefix on node pointers).
        let n = if self.kind.leaf() { offsets.n_fields() - 1 } else { 0 };
        let (s, l) = offsets.nth(n);
        let l = l.unwrap_or(0);
        let saved = self.page.clone();
        for b in &mut self.page[rec + s..rec + s + l] {
            *b = b.wrapping_add(salt);
        }
        if page_zip_available(
            &self.zip,
            self.index.is_clust(),
            offsets.size(),
            false,
        ) {
            page_zip_write_rec(
                &mut self.zip,
                &self.page,
                rec,
                &self.index,
                &offsets,
                false,
            );
        } else {
            // btr_cur_update_alloc_zip: recompress to make room.
            let mut zip = self.zip.clone();
            if page_zip_compress(&mut zip, &self.page, &self.index, None) {
                self.zip = zip;
            } else {
                self.page = saved;
            }
        }
    }

    fn write_trx(&mut self, key: u32, trx: u64, roll: u64) {
        let rec = self.map[&key];
        let offsets = self.offsets(rec);
        page_zip_write_trx_id_and_roll_ptr(
            &mut self.zip,
            &mut self.page,
            rec,
            &offsets,
            1,
            trx,
            roll,
        );
    }

    fn write_node_ptr(
        &mut self,
        key: u32,
        child: u32,
        redo: Option<&mut dyn PageRedo>,
    ) {
        let rec = self.map[&key];
        let size = self.offsets(rec).data_size();
        page_zip_write_node_ptr(
            &mut self.zip,
            &mut self.page,
            rec,
            size,
            child,
            redo,
        );
    }

    /// Rewrites the BLOB pointer of column c of `key`, if external.
    fn write_blob(
        &mut self,
        key: u32,
        salt: u8,
        redo: Option<&mut dyn PageRedo>,
    ) -> bool {
        let rec = self.map[&key];
        let offsets = self.offsets(rec);
        if !offsets.nth_extern(5) {
            return false;
        }
        let (s, l) = offsets.nth(5);
        let end = rec + s + l.unwrap();
        for b in &mut self.page[end - BTR_EXTERN_FIELD_REF_SIZE..end] {
            *b ^= salt;
        }
        page_zip_write_blob_ptr(
            &mut self.zip,
            &self.page,
            rec,
            &self.index,
            &offsets,
            5,
            redo,
        );
        true
    }
}

fn mlog_ops(kind: Kind, zip_size: usize, seed: u64) -> usize {
    let mut z = ZPage::new(kind, zip_size);
    z.check();
    let mut x = seed;
    let mut next = || {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (x >> 33) as u32
    };
    for step in 0..300 {
        let r = next();
        let keys: Vec<u32> = z.map.keys().copied().collect();
        let pick = |r: u32| keys[(r as usize >> 3) % keys.len()];
        match r % 8 {
            0..=2 => {
                let key = 1 + next() % 500;
                if !z.map.contains_key(&key) {
                    z.insert(key);
                }
            }
            3 if !keys.is_empty()
                && (kind != Kind::ClustNode || keys.len() > 1) =>
            {
                let key = pick(next());
                // The first record of a leftmost node pointer page keeps
                // its min rec flag; deleting it is fine too.
                z.delete(key);
            }
            4 if !keys.is_empty() && kind.leaf() => {
                let key = pick(next());
                z.delete_mark(key, next() % 2 == 0);
            }
            5 if !keys.is_empty() => {
                let key = pick(next());
                z.update(key, (next() % 200) as u8 + 1);
            }
            6 if !keys.is_empty() => {
                let key = pick(next());
                match kind {
                    Kind::Clust | Kind::ClustExt => {
                        z.write_trx(
                            key,
                            u64::from(next()),
                            u64::from(next()) << 20,
                        );
                    }
                    Kind::ClustNode | Kind::SecNode => {
                        z.write_node_ptr(key, next(), None)
                    }
                    Kind::Sec => {}
                }
            }
            7 if !keys.is_empty() && kind == Kind::ClustExt => {
                let key = pick(next());
                z.write_blob(key, (next() % 255) as u8 + 1, None);
            }
            _ => {}
        }
        if step % 7 == 0 || step > 290 {
            z.check();
        }
    }
    z.check();
    // A full recompression matches the logged image.
    let mut frame = vec![0u8; UNIV_PAGE_SIZE];
    let mut zz = z.zip.clone();
    assert!(page_zip_decompress(&mut zz, &mut frame));
    assert_eq!(body(&frame), body(&z.page));
    if let Some(zip) = round_trip(&z.page, &z.index, zip_size) {
        assert!(page_zip_validate(&zip, &z.page));
    }
    z.logged
}

#[test]
fn modification_log_mirrors_page_operations() {
    for kind in Kind::ALL {
        for zip_size in ZIP_SIZES {
            for seed in 0..3 {
                let logged =
                    mlog_ops(kind, zip_size, seed * 1000 + zip_size as u64);
                assert!(
                    logged > 0,
                    "{kind:?} at {zip_size}: no logged insert"
                );
            }
        }
    }
}

#[test]
fn heap_numbers_above_64_use_two_byte_log_entries() {
    let mut z = ZPage::new(Kind::Sec, 16384);
    for key in 1..200 {
        z.insert(key).unwrap();
    }
    z.check();
    // Updates of records with heap_no > 64 and clearing on delete.
    for key in (100..200).step_by(3) {
        z.update(key, 1);
        z.delete(key);
    }
    z.check();
    assert!(z.zip.m_nonempty);
}

// ---------------------------------------------------------------------------
// Redo records.

fn roundtrip_record(ty: MlogType, body: &MlogBody) -> usize {
    let rec = MlogRecord::new(ty, 5, 9, body.clone());
    let bytes = rec.to_bytes();
    let (parsed, len) = recv_parse_log_rec(&bytes).unwrap();
    assert_eq!(len, bytes.len());
    assert_eq!(parsed, rec);
    // Truncated: incomplete.
    for cut in 3..bytes.len() {
        assert_eq!(
            recv_parse_log_rec(&bytes[..cut]).map(|_| ()),
            Err(ParseError::Incomplete),
            "{ty:?} cut at {cut}"
        );
    }
    bytes.len()
}

#[test]
fn compress_log_parses_and_applies() {
    for kind in Kind::ALL {
        for zip_size in [1024, 4096, 16384] {
            let index = kind.index();
            let mut page = new_page(kind, &index);
            let mut map = BTreeMap::new();
            for key in 1..30 {
                insert_plain(&mut page, kind, &index, &mut map, key);
            }
            let mut zip = PageZipDes::new(zip_size);
            let mut log: Vec<(MlogType, MlogBody)> = Vec::new();
            if !page_zip_compress(&mut zip, &page, &index, Some(&mut log)) {
                continue;
            }
            assert_eq!(log.len(), 1);
            let (ty, mbody) = &log[0];
            assert_eq!(*ty, MlogType::MLogZipPageCompress);
            roundtrip_record(*ty, mbody);
            // Parse and apply onto a fresh page and compressed page.
            let mut enc = Vec::new();
            MlogRecord::new(*ty, 5, 9, mbody.clone()).encode(&mut enc);
            let body_bytes = &enc[3..]; // type, space 5, page 9
            let mut p2 = vec![0u8; UNIV_PAGE_SIZE];
            let mut z2 = PageZipDes::new(zip_size);
            let len =
                page_zip_parse_compress(body_bytes, Some((&mut p2, &mut z2)))
                    .unwrap();
            assert_eq!(len, body_bytes.len());
            assert_eq!(z2, zip);
            assert_eq!(body(&p2), body(&page));
            // Without a page: only parsed.
            assert_eq!(
                page_zip_parse_compress(body_bytes, None).unwrap(),
                len
            );
            // page_zip_copy_recs logs the same record.
            let mut p3 = new_page(kind, &index);
            let mut z3 = PageZipDes::new(zip_size);
            // page_create_zip: the destination is a compressed empty page.
            assert!(page_zip_compress(&mut z3, &p3, &index, None));
            let mut log3: Vec<(MlogType, MlogBody)> = Vec::new();
            page_zip_copy_recs(
                &mut z3, &mut p3, &zip, &page, &index, &mut log3,
            );
            assert_eq!(log3, log);
            assert!(page_zip_validate(&z3, &p3));
        }
    }
}

#[test]
fn ptr_and_header_logs_parse_and_apply() {
    // Node pointer.
    let mut z = ZPage::new(Kind::SecNode, 4096);
    for key in 1..20 {
        z.insert(key).unwrap();
    }
    let before = (z.page.clone(), z.zip.clone());
    let mut log: Vec<(MlogType, MlogBody)> = Vec::new();
    z.write_node_ptr(7, 0xdead_beef, Some(&mut log));
    z.check();
    let (ty, b) = log.pop().unwrap();
    assert_eq!(ty, MlogType::MLogZipWriteNodePtr);
    assert_eq!(roundtrip_record(ty, &b), 3 + 2 + 2 + 4);
    let (mut p, mut zz) = before;
    let enc = MlogRecord::new(ty, 5, 9, b).to_bytes();
    page_zip_parse_write_node_ptr(&enc[3..], Some((&mut p, &mut zz))).unwrap();
    assert_eq!(p, z.page);
    assert_eq!(zz, z.zip);

    // BLOB pointer.
    let mut z = ZPage::new(Kind::ClustExt, 8192);
    for key in 1..20 {
        z.insert(key).unwrap();
    }
    let before = (z.page.clone(), z.zip.clone());
    let mut log: Vec<(MlogType, MlogBody)> = Vec::new();
    assert!(z.write_blob(9, 0x5a, Some(&mut log)));
    z.check();
    let (ty, b) = log.pop().unwrap();
    assert_eq!(ty, MlogType::MLogZipWriteBlobPtr);
    assert_eq!(roundtrip_record(ty, &b), 3 + 2 + 2 + 20);
    let (mut p, mut zz) = before;
    let enc = MlogRecord::new(ty, 5, 9, b).to_bytes();
    page_zip_parse_write_blob_ptr(&enc[3..], Some((&mut p, &mut zz))).unwrap();
    assert_eq!(p, z.page);
    assert_eq!(zz, z.zip);
    // A BLOB pointer record on a node pointer page is corrupt.
    let mut np = new_page(Kind::SecNode, &sec_index());
    let mut nz = PageZipDes::new(8192);
    assert!(matches!(
        page_zip_parse_write_blob_ptr(&enc[3..], Some((&mut np, &mut nz))),
        Err(ParseError::Corrupt(_))
    ));

    // Header.
    let mut z = ZPage::new(Kind::Sec, 2048);
    z.insert(1).unwrap();
    let before = (z.page.clone(), z.zip.clone());
    page_header_set_field(&mut z.page, PAGE_N_DIRECTION, 3);
    page_header_set_field(&mut z.page, PAGE_DIRECTION, PAGE_LEFT);
    let mut log: Vec<(MlogType, MlogBody)> = Vec::new();
    let pos = PAGE_HEADER + PAGE_DIRECTION;
    page_zip_write_header(&mut z.zip, &z.page, pos, 4, Some(&mut log));
    z.check();
    let (ty, b) = log.pop().unwrap();
    assert_eq!(ty, MlogType::MLogZipWriteHeader);
    assert_eq!(roundtrip_record(ty, &b), 3 + 2 + 4);
    let (mut p, mut zz) = before;
    let enc = MlogRecord::new(ty, 5, 9, b).to_bytes();
    page_zip_parse_write_header(&enc[3..], Some((&mut p, &mut zz))).unwrap();
    assert_eq!(p, z.page);
    assert_eq!(zz, z.zip);
}

#[test]
fn zip_records_reject_corrupt_offsets() {
    // MLOG_ZIP_WRITE_NODE_PTR with an offset inside the page header.
    let bad = MlogRecord::new(
        MlogType::MLogZipWriteNodePtr,
        0,
        1,
        MlogBody::ZipWriteNodePtr {
            offset: 10,
            z_offset: 100,
            node_ptr: [1; 4],
        },
    )
    .to_bytes();
    assert!(matches!(recv_parse_log_rec(&bad), Err(ParseError::Corrupt(_))));
    // MLOG_ZIP_WRITE_HEADER reaching PAGE_DATA.
    let bad = MlogRecord::new(
        MlogType::MLogZipWriteHeader,
        0,
        1,
        MlogBody::ZipWriteHeader {
            offset: PAGE_DATA as u8 - 2,
            data: vec![1, 2],
        },
    )
    .to_bytes();
    assert!(matches!(recv_parse_log_rec(&bad), Err(ParseError::Corrupt(_))));
    // Empty header write.
    assert!(matches!(
        recv_parse_log_rec(&[50, 0, 1, 40, 0]),
        Err(ParseError::Corrupt(_))
    ));
}

// ---------------------------------------------------------------------------
// Property tests.

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, .. ProptestConfig::default() })]

    #[test]
    fn prop_random_pages_round_trip(
        kind in 0usize..5,
        zip in 0usize..5,
        keys in proptest::collection::btree_set(1u32..5000, 0..150),
        deletes in proptest::collection::vec(any::<u16>(), 0..20),
    ) {
        let kind = Kind::ALL[kind];
        let index = kind.index();
        let mut page = new_page(kind, &index);
        let mut map = BTreeMap::new();
        for &k in &keys {
            if !insert_plain(&mut page, kind, &index, &mut map, k) {
                break;
            }
        }
        for d in deletes {
            if map.is_empty() {
                break;
            }
            let k = *map.keys().nth(d as usize % map.len()).unwrap();
            let rec = map.remove(&k).unwrap();
            let offsets = rec_get_offsets(&page, rec, &index, usize::MAX).unwrap();
            crate::page::page0cur::page_cur_delete_rec(&mut page, None, rec, &index, &offsets)
                .unwrap();
            page[rec - REC_N_NEW_EXTRA_BYTES] = 0;
            clear_blob_ptrs(&mut page, rec, &offsets);
        }
        fix_min_rec(&mut page);
        // Either it fits and round-trips, or compression fails cleanly.
        let _ = round_trip(&page, &index, ZIP_SIZES[zip]);
    }

    #[test]
    fn prop_random_op_sequences(kind in 0usize..5, zip in 0usize..5, seed in any::<u64>()) {
        mlog_ops(Kind::ALL[kind], ZIP_SIZES[zip], seed);
    }
}
