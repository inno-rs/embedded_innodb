//! Reading the keys of records on a page.
//!
//! A page in the prefix format will leave out the bytes that all its keys
//! begin with. So code that reads a record *on a page* goes through this
//! module, and `rem0rec` and `rem0cmp` are for whole records: private copies,
//! records built from tuples, and high keys.
//!
//! | Needed | Function |
//! |---|---|
//! | the order of a key | [`page_rec_cmp`] |
//! | the whole key | [`page_rec_prefix_to_dtuple`] |
//! | the whole record | [`page_rec_whole`], [`page_rec_to_owned`] |
//! | a column behind the key | `rec_get_nth_field` with [`page_rec_get_offsets`] |
//!
//! The header of a record has the lengths of the whole fields. Only pages
//! with normalised keys can leave something out. Their keys are bytes in a
//! COMPACT record, never NULL.

use std::{borrow::Cow, cmp::Ordering};

use crate::{
    data::data0types::DTuple,
    innodb::innodb0types::DbErr,
    page::page0page::{
        page_get_high_key, page_get_n_left_out, page_rec_is_user_rec,
    },
    rem::{
        rem0cmp::{cmp_dtuple_rec, cmp_rec_rec},
        rem0rec::{
            REC_INFO_MIN_REC_FLAG, REC_NODE_PTR_SIZE, RecMemory, RecOffsets,
            RecSizes, rec_copy_left_out, rec_copy_prefix_into,
            rec_get_info_bits, rec_get_node_ptr_child, rec_get_offsets_in,
            rec_get_offsets_left_out, rec_get_sizes, rec_size_left_out,
        },
        rem0types::IndexDef,
    },
};

/// The bytes at the beginning of each key of `p` that its records don't
/// have. They are the first bytes of the high key.
#[inline]
pub fn page_left_out(p: &[u8]) -> &[u8] {
    match page_get_n_left_out(p) {
        0 => &[],
        n => {
            page_get_high_key(p).and_then(|k| k.bytes.get(..n)).unwrap_or(&[])
        }
    }
}

/// `rec_get_offsets` for the record `rec` of `p`: the positions and the size
/// on the page.
#[inline]
pub fn page_rec_get_offsets(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
    n_limit: usize,
) -> Result<RecOffsets, DbErr> {
    rec_get_offsets_left_out(p, rec, index, n_limit, rec_left_out(p, rec))
}

/// [`page_rec_get_offsets`] in the memory of `ends`.
#[inline]
pub(crate) fn page_rec_get_offsets_in(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
    n_limit: usize,
    ends: Vec<u32>,
) -> Result<RecOffsets, DbErr> {
    rec_get_offsets_in(p, rec, index, n_limit, rec_left_out(p, rec), ends)
}

/// `rec_get_sizes` for the record `rec` of `p`.
#[inline]
pub fn page_rec_get_sizes(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<RecSizes, DbErr> {
    rec_get_sizes(p, rec, index, rec_left_out(p, rec))
}

/// `rec_get_node_ptr_child` for the record `rec` of `p`.
#[inline]
pub fn page_rec_get_child(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<Option<[u8; REC_NODE_PTR_SIZE]>, DbErr> {
    rec_get_node_ptr_child(p, rec, index, rec_left_out(p, rec))
}

/// How many bytes `p` leaves out of its record `rec`.
#[inline]
fn rec_left_out(p: &[u8], rec: usize) -> usize {
    match page_left_out(p) {
        // Infimum and supremum are the same on all pages.
        [_, ..] if !page_rec_is_user_rec(rec) => 0,
        left_out => left_out.len(),
    }
}

/// `cmp_dtuple_rec` for the record `rec` of `p`.
#[inline]
pub fn page_rec_cmp(
    tuple: &DTuple,
    p: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> i32 {
    match page_left_out(p) {
        [] => cmp_dtuple_rec(tuple, p, rec, offsets),
        left_out => rec_cmp_with(tuple, p, rec, offsets, left_out),
    }
}

/// Compares the key fields of `tuple` with a record that lacks `left_out`.
pub(super) fn rec_cmp_with(
    tuple: &DTuple,
    p: &[u8],
    rec: usize,
    offsets: &RecOffsets,
    left_out: &[u8],
) -> i32 {
    let is_min = |info: usize| info as u8 & REC_INFO_MIN_REC_FLAG != 0;
    let tuple_is_min = is_min(tuple.info_bits);
    if is_min(rec_get_info_bits(p, rec, true).into()) {
        return i32::from(!tuple_is_min);
    } else if tuple_is_min {
        return -1;
    }
    // Checked, and 0 for infimum and supremum.
    let missing = offsets.left_out();
    for (i, f) in tuple.fields[..tuple.n_fields_cmp].iter().enumerate() {
        let (start, end) = (offsets.whole_end(i), offsets.whole_end(i + 1));
        // The field up to `cut` is missing, and the rest is on the page.
        let cut = missing.clamp(start, end);
        let stored = if cut < end {
            &p[rec + cut - missing..rec + end - missing]
        } else {
            &[]
        };
        let field = left_out
            .get(start.min(missing)..cut.min(missing))
            .unwrap_or_default()
            .iter()
            .chain(stored);
        match f.data[..f.len].iter().cmp(field) {
            Ordering::Less => return -1,
            Ordering::Equal => (),
            Ordering::Greater => return 1,
        }
    }
    0
}

/// A record with its whole key.
pub struct WholeRec<'a> {
    /// The page itself, or a buffer with the record.
    pub b: &'a [u8],
    /// The origin of the record in `b`.
    pub rec: usize,
    /// Its offsets, with nothing left out.
    pub offsets: Cow<'a, RecOffsets>,
}

/// `cmp_rec_rec`.
pub fn cmp_whole_recs(
    a: &WholeRec<'_>,
    b: &WholeRec<'_>,
    index: &IndexDef,
) -> i32 {
    cmp_rec_rec(a.b, a.rec, &a.offsets, b.b, b.rec, &b.offsets, index)
}

/// The record `rec` of `p` with its whole key. It is on the page if nothing
/// is missing, or else it is put together in `buf`. With `offsets` of the
/// first fields only, it can end behind them.
#[inline]
pub fn page_rec_whole<'a>(
    p: &'a [u8],
    rec: usize,
    offsets: &'a RecOffsets,
    buf: &'a mut Vec<u8>,
) -> Result<WholeRec<'a>, DbErr> {
    if offsets.left_out() == 0 {
        return Ok(WholeRec { b: p, rec, offsets: Cow::Borrowed(offsets) });
    }
    let (origin, whole);
    (*buf, origin, whole) = page_rec_to_owned(p, rec, offsets.clone())?;
    Ok(WholeRec { b: buf, rec: origin, offsets: Cow::Owned(whole) })
}

/// [`page_rec_whole`], but always a copy in `buf`, because the page is going to
/// change. `buf` is empty.
pub(crate) fn page_rec_whole_copy<'a>(
    p: &[u8],
    rec: usize,
    offsets: &'a RecOffsets,
    buf: &'a mut Vec<u8>,
) -> Result<WholeRec<'a>, DbErr> {
    let (origin, whole);
    if offsets.left_out() == 0 {
        origin = offsets.extra_size();
        let start = rec.checked_sub(origin).ok_or(DbErr::Corruption)?;
        let bytes = p.get(start..rec + offsets.data_size());
        buf.extend_from_slice(bytes.ok_or(DbErr::Corruption)?);
        whole = Cow::Borrowed(offsets);
    } else {
        let (copy, at, of_copy) = page_rec_to_owned(p, rec, offsets.clone())?;
        (*buf, origin, whole) = (copy, at, Cow::Owned(of_copy));
    }
    Ok(WholeRec { b: buf, rec: origin, offsets: whole })
}

/// A copy of the record `rec` of `p` with its whole key, its origin, and the
/// offsets of the copy. `offsets` are those on the page.
#[inline]
pub fn page_rec_to_owned(
    p: &[u8],
    rec: usize,
    offsets: RecOffsets,
) -> Result<(Vec<u8>, usize, RecOffsets), DbErr> {
    rec_to_owned_in(p, rec, offsets, Vec::new())
}

/// The same with `rec_get_offsets` for all fields, in memory that is there.
#[inline]
pub(crate) fn page_rec_copy_in(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
    memory: RecMemory,
) -> Result<(Vec<u8>, usize, RecOffsets), DbErr> {
    let (left_out, n) = (rec_left_out(p, rec), usize::MAX);
    let RecMemory { buf, ends } = memory;
    let offsets = rec_get_offsets_in(p, rec, index, n, left_out, ends)?;
    rec_to_owned_in(p, rec, offsets, buf)
}

fn rec_to_owned_in(
    p: &[u8],
    rec: usize,
    offsets: RecOffsets,
    buf: Vec<u8>,
) -> Result<(Vec<u8>, usize, RecOffsets), DbErr> {
    // Infimum and supremum lack nothing.
    let left_out = page_left_out(p).get(..offsets.left_out());
    let left_out = left_out.ok_or(DbErr::Corruption)?;
    rec_to_owned_with(p, rec, offsets, left_out, buf)
}

/// The record that lacks `left_out`, in the memory of `buf`.
pub(super) fn rec_to_owned_with(
    p: &[u8],
    rec: usize,
    offsets: RecOffsets,
    left_out: &[u8],
    mut buf: Vec<u8>,
) -> Result<(Vec<u8>, usize, RecOffsets), DbErr> {
    let origin = offsets.extra_size();
    let start = rec.checked_sub(origin).ok_or(DbErr::Corruption)?;
    let end = rec + offsets.data_size();
    buf.clear();
    if left_out.is_empty() {
        let bytes = p.get(start..end).ok_or(DbErr::Corruption)?;
        buf.reserve_exact(bytes.len());
        buf.extend_from_slice(bytes);
        return Ok((buf, origin, offsets));
    }
    // `offsets` can be those of the first fields only.
    let whole = offsets.whole_end(offsets.n_fields());
    let left_out = &left_out[..left_out.len().min(whole)];
    buf.reserve_exact(origin + whole);
    buf.extend_from_slice(p.get(start..rec).ok_or(DbErr::Corruption)?);
    buf.extend_from_slice(left_out);
    buf.extend_from_slice(p.get(rec..end).ok_or(DbErr::Corruption)?);
    Ok((buf, origin, offsets.with_left_out(0)))
}

/// Whether the key of the record `rec` of `src` begins with `left_out`, so
/// that a page can store it that leaves these bytes out.
pub(super) fn page_rec_begins_with(
    src: &[u8],
    rec: usize,
    left_out: &[u8],
) -> bool {
    let missing = page_left_out(src);
    let n = missing.len().min(left_out.len());
    let (above, on_page) = left_out.split_at(n);
    missing[..n] == *above
        && src.get(rec..).is_some_and(|k| k.starts_with(on_page))
}

/// The record `rec` of `src` as a page stores it that leaves out `left_out`
/// bytes: a buffer, its origin and offsets.
pub fn page_rec_left_out(
    src: &[u8],
    rec: usize,
    offsets: &RecOffsets,
    left_out: usize,
) -> Result<(Vec<u8>, usize, RecOffsets), DbErr> {
    let missing = page_left_out(src);
    let mut buf = vec![0; rec_size_left_out(offsets, left_out)?];
    let origin =
        rec_copy_left_out(&mut buf, 0, src, rec, offsets, missing, left_out)?;
    Ok((buf, origin, offsets.clone().with_left_out(left_out)))
}

/// `rec_copy_prefix_to_dtuple` for the record `rec` of `p`.
#[inline]
pub fn page_rec_prefix_to_dtuple(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
    n_fields: usize,
) -> Result<DTuple, DbErr> {
    let mut tuple = DTuple::new(n_fields);
    page_rec_prefix_into(p, rec, index, &mut tuple)?;
    Ok(tuple)
}

/// [`rec_copy_prefix_into`] for the record `rec` of `p`.
#[inline]
pub(crate) fn page_rec_prefix_into(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
    tuple: &mut DTuple,
) -> Result<(), DbErr> {
    if page_left_out(p).is_empty() {
        return rec_copy_prefix_into(p, rec, index, tuple);
    }
    let offsets = page_rec_get_offsets(p, rec, index, tuple.fields.len())?;
    let (buf, origin, _) = page_rec_to_owned(p, rec, offsets)?;
    rec_copy_prefix_into(&buf, origin, index, tuple)
}
