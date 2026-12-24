//! Comparison of data tuples and physical records (`rem/rem0cmp.c`).
//!
//! The alphabetical order of 1.0.6:
//!
//! - SQL NULL is smaller than any other value;
//! - `DATA_FLOAT`, `DATA_DOUBLE` and `DATA_DECIMAL` compare as numbers,
//!   `DATA_VARCLIENT`, `DATA_CLIENT` and non-binary `DATA_BLOB` through
//!   the client compare function (`ib_client_compare`, [`ClientCmp`]);
//! - everything else compares byte by byte, the shorter value padded with
//!   the type's pad character (a space for character types), or, if the
//!   type has none, the shorter value being smaller. The latin1 collation
//!   hook of 1.0.6 (`cmp_collate`) is the identity.
//!
//! As in 1.0.6, the record-side comparisons report how many fields and
//! bytes matched ([`cmp_dtuple_rec_with_match`]); the page cursor search
//! uses that to skip already-compared prefixes. An externally stored
//! field ends a comparison with "equal".

use std::cmp::Ordering;

use crate::{
    data::data0types::{
        DATA_BINARY, DATA_BINARY_TYPE, DATA_BLOB, DATA_CHAR, DATA_CLIENT,
        DATA_DECIMAL, DATA_DOUBLE, DATA_FIXBINARY, DATA_FLOAT, DATA_VARCHAR,
        DATA_VARCLIENT, DField, DTuple,
    },
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    rem::{
        rem0rec::{
            REC_1BYTE_SQL_NULL_MASK, REC_2BYTE_EXTERN_MASK,
            REC_2BYTE_SQL_NULL_MASK, REC_INFO_MIN_REC_FLAG,
            REC_N_NEW_EXTRA_BYTES, REC_N_OLD_EXTRA_BYTES, RecOffsets,
            rec_get_1byte_offs_flag, rec_get_info_bits, rec_get_nth_field,
        },
        rem0types::IndexDef,
    },
};

/// `DATA_CLIENT_LATIN1_SWEDISH_CHARSET_COLL`.
pub const DATA_CLIENT_LATIN1_SWEDISH_CHARSET_COLL: u32 = 8;
/// `DATA_CLIENT_BINARY_CHARSET_COLL`.
pub const DATA_CLIENT_BINARY_CHARSET_COLL: u32 = 63;

/// `ib_client_compare`: compares two non-NULL values of a client type
/// `(mtype, prtype)`.
pub type ClientCmp =
    fn(mtype: u16, prtype: u32, a: &[u8], b: &[u8]) -> Ordering;

/// The installed `ib_client_compare` (a process-wide function pointer, as
/// in 1.0.6): [`default_client_cmp`] until [`set_client_cmp`] replaces it.
static CLIENT_CMP: std::sync::RwLock<ClientCmp> =
    std::sync::RwLock::new(default_client_cmp);

/// `ib_set_client_compare` at the record layer: every later comparison of
/// a client type, a non-latin1 character BLOB or a `DATA_VARCLIENT` /
/// `DATA_CLIENT` column (`cmp_whole_field`) goes through `f`.
pub fn set_client_cmp(f: ClientCmp) {
    *CLIENT_CMP.write().unwrap_or_else(|p| p.into_inner()) = f;
}

/// Calls the installed client comparison ([`set_client_cmp`]); the
/// [`ClientCmp`] of every index ([`IndexDef`]) unless a caller sets
/// another.
pub fn client_cmp(mtype: u16, prtype: u32, a: &[u8], b: &[u8]) -> Ordering {
    let f = *CLIENT_CMP.read().unwrap_or_else(|p| p.into_inner());
    f(mtype, prtype, a, b)
}

/// `ib_default_compare`: `memcmp` on the common prefix, then the length.
pub fn default_client_cmp(
    _mtype: u16,
    _prtype: u32,
    a: &[u8],
    b: &[u8],
) -> Ordering {
    a.cmp(b)
}

/// `dtype_get_charset_coll`.
#[inline]
pub fn dtype_get_charset_coll(prtype: u32) -> u32 {
    (prtype >> 16) & 0xFF
}

/// `dtype_get_pad_char`: the pad byte of a type, or `None`.
#[inline]
pub fn dtype_get_pad_char(mtype: u16, prtype: u32) -> Option<u8> {
    match mtype as usize {
        DATA_FIXBINARY | DATA_BINARY => {
            if dtype_get_charset_coll(prtype)
                == DATA_CLIENT_BINARY_CHARSET_COLL
            {
                None
            } else {
                Some(0x20)
            }
        }
        DATA_CHAR | DATA_VARCHAR | DATA_CLIENT | DATA_VARCLIENT => Some(0x20),
        DATA_BLOB if prtype & DATA_BINARY_TYPE as u32 == 0 => Some(0x20),
        _ => None,
    }
}

/// The character a variable-length key column is padded with when it is
/// compared, or `None` if a shorter value that is a prefix sorts first.
pub(crate) fn key_pad_char(mtype: u16, prtype: u32) -> Option<u8> {
    if is_whole_field(mtype, prtype) {
        None
    } else {
        dtype_get_pad_char(mtype, prtype)
    }
}

/// `cmp_collate`: the latin1 ordering hook; 1.0.6 defaults to ASCII.
#[inline]
fn cmp_collate(code: u8) -> u8 {
    code
}

/// Whether the type is compared as a whole field (numbers, decimals,
/// client types) rather than byte by byte.
#[inline]
pub(crate) fn is_whole_field(mtype: u16, prtype: u32) -> bool {
    mtype as usize >= DATA_FLOAT
        || (mtype as usize == DATA_BLOB
            && prtype & DATA_BINARY_TYPE as u32 == 0
            && dtype_get_charset_coll(prtype)
                != DATA_CLIENT_LATIN1_SWEDISH_CHARSET_COLL)
}

/// Whether differing bytes go through [`cmp_collate`].
#[inline]
fn collates(mtype: u16, prtype: u32) -> bool {
    mtype as usize <= DATA_CHAR
        || (mtype as usize == DATA_BLOB
            && prtype & DATA_BINARY_TYPE as u32 == 0)
}

fn sign(o: Ordering) -> i32 {
    match o {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// `cmp_whole_field`.
fn cmp_whole_field(
    cmp: ClientCmp,
    mtype: u16,
    prtype: u32,
    a: &[u8],
    b: &[u8],
) -> i32 {
    match mtype as usize {
        DATA_DECIMAL => cmp_decimal(a, b),
        DATA_DOUBLE => {
            let x = f64::from_le_bytes(
                a.get(..8).and_then(|s| s.try_into().ok()).unwrap_or([0; 8]),
            );
            let y = f64::from_le_bytes(
                b.get(..8).and_then(|s| s.try_into().ok()).unwrap_or([0; 8]),
            );
            if x > y {
                1
            } else if y > x {
                -1
            } else {
                0
            }
        }
        DATA_FLOAT => {
            let x = f32::from_le_bytes(
                a.get(..4).and_then(|s| s.try_into().ok()).unwrap_or([0; 4]),
            );
            let y = f32::from_le_bytes(
                b.get(..4).and_then(|s| s.try_into().ok()).unwrap_or([0; 4]),
            );
            if x > y {
                1
            } else if y > x {
                -1
            } else {
                0
            }
        }
        _ => sign(cmp(mtype, prtype, a, b)),
    }
}

/// The `DATA_DECIMAL` case of `cmp_whole_field`: ASCII numbers.
fn cmp_decimal(mut a: &[u8], mut b: &[u8]) -> i32 {
    while let [b' ', rest @ ..] = a {
        a = rest;
    }
    while let [b' ', rest @ ..] = b {
        b = rest;
    }
    let mut swap = 1;
    match (a.first(), b.first()) {
        (Some(b'-'), Some(b'-')) => {
            a = &a[1..];
            b = &b[1..];
            swap = -1;
        }
        (Some(b'-'), _) => return -1,
        (_, Some(b'-')) => return 1,
        _ => {}
    }
    while let [b'+' | b'0', rest @ ..] = a {
        a = rest;
    }
    while let [b'+' | b'0', rest @ ..] = b {
        b = rest;
    }
    if a.len() != b.len() {
        return if a.len() < b.len() { -swap } else { swap };
    }
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return if x > y { swap } else { -swap };
        }
    }
    0
}

/// `cmp_data_data_slow`: compares two fields of type `(mtype, prtype)`;
/// `None` is SQL NULL.
pub fn cmp_data_data(
    cmp: ClientCmp,
    mtype: u16,
    prtype: u32,
    a: Option<&[u8]>,
    b: Option<&[u8]>,
) -> i32 {
    let (a, b) = match (a, b) {
        (None, None) => return 0,
        (None, _) => return -1,
        (_, None) => return 1,
        (Some(a), Some(b)) => (a, b),
    };
    if is_whole_field(mtype, prtype) {
        return cmp_whole_field(cmp, mtype, prtype, a, b);
    }
    let pad = dtype_get_pad_char(mtype, prtype);
    let mut i = 0;
    loop {
        let x = if i >= a.len() {
            if i >= b.len() {
                return 0;
            }
            match pad {
                Some(p) => p,
                None => return -1,
            }
        } else {
            a[i]
        };
        let y = if i >= b.len() {
            match pad {
                Some(p) => p,
                None => return 1,
            }
        } else {
            b[i]
        };
        if x != y {
            let (x, y) = if collates(mtype, prtype) {
                (cmp_collate(x), cmp_collate(y))
            } else {
                (x, y)
            };
            if x > y {
                return 1;
            } else if x < y {
                return -1;
            }
        }
        i += 1;
    }
}

/// Byte-wise comparison of `a` and `b` starting at byte `*cur_bytes`;
/// on return `*cur_bytes` is the number of matched bytes. Returns 0 if
/// the fields are equal.
fn cmp_bytes_from(
    mtype: u16,
    prtype: u32,
    a: &[u8],
    b: &[u8],
    cur_bytes: &mut usize,
) -> i32 {
    let pad = dtype_get_pad_char(mtype, prtype);
    loop {
        let i = *cur_bytes;
        let y = if b.len() <= i {
            if a.len() <= i {
                return 0;
            }
            match pad {
                Some(p) => p,
                None => return 1,
            }
        } else {
            b[i]
        };
        let x = if a.len() <= i {
            match pad {
                Some(p) => p,
                None => return -1,
            }
        } else {
            a[i]
        };
        if x != y {
            let (x, y) = if collates(mtype, prtype) {
                (cmp_collate(x), cmp_collate(y))
            } else {
                (x, y)
            };
            if x != y {
                return if x < y { -1 } else { 1 };
            }
        }
        *cur_bytes += 1;
    }
}

/// `cmp_dtuple_rec_with_match`: compares the first
/// `dtuple.n_fields_cmp` fields of `dtuple` with the record `rec` of
/// `b`. `matched_fields` / `matched_bytes` give the already known common
/// prefix on entry and the common prefix on return. Returns 1, 0 or -1
/// as the tuple is greater, equal or smaller (equal also when an
/// externally stored field is reached).
pub fn cmp_dtuple_rec_with_match(
    cmp: ClientCmp,
    dtuple: &DTuple,
    b: &[u8],
    rec: usize,
    offsets: &RecOffsets,
    matched_fields: &mut usize,
    matched_bytes: &mut usize,
) -> i32 {
    let mut cur_field = *matched_fields;
    let mut cur_bytes = *matched_bytes;
    let n_cmp = dtuple.n_fields_cmp;
    let ret = 'resolved: {
        if cur_bytes == 0 && cur_field == 0 {
            let rec_info = rec_get_info_bits(b, rec, offsets.comp());
            let tup_info = dtuple.info_bits as u8;
            if rec_info & REC_INFO_MIN_REC_FLAG != 0 {
                break 'resolved if tup_info & REC_INFO_MIN_REC_FLAG != 0 {
                    0
                } else {
                    1
                };
            } else if tup_info & REC_INFO_MIN_REC_FLAG != 0 {
                break 'resolved -1;
            }
        }
        while cur_field < n_cmp {
            let f = &dtuple.fields[cur_field];
            let mtype = f.dtype.m_type;
            // 1.0.6 narrows prtype to 16 bits here (ib_u16_t).
            let prtype = (f.dtype.pr_type as u32) & 0xFFFF;
            let rec_f = rec_get_nth_field(b, rec, offsets, cur_field);
            if cur_bytes == 0 {
                if offsets.nth_extern(cur_field) {
                    break 'resolved 0;
                }
                if f.len == UNIV_SQL_NULL {
                    if rec_f.is_none() {
                        cur_field += 1;
                        cur_bytes = 0;
                        continue;
                    }
                    break 'resolved -1;
                } else if rec_f.is_none() {
                    break 'resolved 1;
                }
            }
            let rec_f = rec_f.unwrap_or(&[]);
            let tup_f = &f.data[..f.len.min(f.data.len())];
            if is_whole_field(mtype, prtype) {
                let r = cmp_whole_field(cmp, mtype, prtype, tup_f, rec_f);
                if r != 0 {
                    cur_bytes = 0;
                    break 'resolved r;
                }
            } else {
                let r = cmp_bytes_from(
                    mtype,
                    prtype,
                    tup_f,
                    rec_f,
                    &mut cur_bytes,
                );
                if r != 0 {
                    break 'resolved r;
                }
            }
            cur_field += 1;
            cur_bytes = 0;
        }
        0
    };
    *matched_fields = cur_field;
    *matched_bytes = cur_bytes;
    ret
}

/// `cmp_dtuple_rec`.
pub fn cmp_dtuple_rec(
    cmp: ClientCmp,
    dtuple: &DTuple,
    b: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> i32 {
    let (mut f, mut by) = (0, 0);
    cmp_dtuple_rec_with_match(cmp, dtuple, b, rec, offsets, &mut f, &mut by)
}

/// `cmp_dtuple_is_prefix_of_rec`: whether `dtuple` is a prefix of the
/// record (its last field may be a prefix of the record's field).
pub fn cmp_dtuple_is_prefix_of_rec(
    cmp: ClientCmp,
    dtuple: &DTuple,
    b: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> bool {
    let n_fields = dtuple.n_fields;
    if n_fields > offsets.n_fields() {
        return false;
    }
    let (mut mf, mut mb) = (0, 0);
    cmp_dtuple_rec_with_match(cmp, dtuple, b, rec, offsets, &mut mf, &mut mb);
    if mf == n_fields {
        return true;
    }
    mf + 1 == n_fields && mb == dtuple.fields[n_fields - 1].len
}

/// `cmp_rec_rec_with_match`: compares two records of `index`, only the
/// common first fields, and only the key fields of a normalised index.
/// Returns 1, 0 or -1 as `rec1` is greater, equal or smaller.
#[allow(clippy::too_many_arguments)]
pub fn cmp_rec_rec_with_match(
    b1: &[u8],
    rec1: usize,
    offsets1: &RecOffsets,
    b2: &[u8],
    rec2: usize,
    offsets2: &RecOffsets,
    index: &IndexDef,
    matched_fields: &mut usize,
    matched_bytes: &mut usize,
) -> i32 {
    let comp = offsets1.comp();
    let n_key = if index.is_normalized() {
        index.n_unique_in_tree()
    } else {
        usize::MAX
    };
    let n1 = offsets1.n_fields().min(n_key);
    let n2 = offsets2.n_fields();
    let mut cur_field = *matched_fields;
    let mut cur_bytes = *matched_bytes;
    let ret = 'resolved: {
        while cur_field < n1 && cur_field < n2 {
            let (mtype, prtype) = index.cmp_type(cur_field);
            let prtype = prtype & 0xFFFF;
            let f1 = rec_get_nth_field(b1, rec1, offsets1, cur_field);
            let f2 = rec_get_nth_field(b2, rec2, offsets2, cur_field);
            if cur_bytes == 0 {
                if cur_field == 0 {
                    let i1 = rec_get_info_bits(b1, rec1, comp);
                    let i2 = rec_get_info_bits(b2, rec2, comp);
                    if i1 & REC_INFO_MIN_REC_FLAG != 0 {
                        break 'resolved if i2 & REC_INFO_MIN_REC_FLAG == 0 {
                            -1
                        } else {
                            0
                        };
                    } else if i2 & REC_INFO_MIN_REC_FLAG != 0 {
                        break 'resolved 1;
                    }
                }
                if offsets1.nth_extern(cur_field)
                    || offsets2.nth_extern(cur_field)
                {
                    break 'resolved 0;
                }
                match (f1, f2) {
                    (None, None) => {
                        cur_field += 1;
                        continue;
                    }
                    (_, None) => break 'resolved 1,
                    (None, _) => break 'resolved -1,
                    _ => {}
                }
            }
            let f1 = f1.unwrap_or(&[]);
            let f2 = f2.unwrap_or(&[]);
            if is_whole_field(mtype, prtype) {
                let r = cmp_whole_field(index.cmp, mtype, prtype, f1, f2);
                if r != 0 {
                    cur_bytes = 0;
                    break 'resolved r;
                }
            } else {
                let r = cmp_bytes_from(mtype, prtype, f1, f2, &mut cur_bytes);
                if r != 0 {
                    break 'resolved r;
                }
            }
            cur_field += 1;
            cur_bytes = 0;
        }
        0
    };
    *matched_fields = cur_field;
    *matched_bytes = cur_bytes;
    ret
}

/// `cmp_rec_rec`.
pub fn cmp_rec_rec(
    b1: &[u8],
    rec1: usize,
    offsets1: &RecOffsets,
    b2: &[u8],
    rec2: usize,
    offsets2: &RecOffsets,
    index: &IndexDef,
) -> i32 {
    let (mut f, mut by) = (0, 0);
    cmp_rec_rec_with_match(
        b1, rec1, offsets1, b2, rec2, offsets2, index, &mut f, &mut by,
    )
}

/// `cmp_dfield_dfield`-like helper: compares two tuple fields of the
/// type of `a`.
pub fn cmp_dfield_dfield(
    cmp: ClientCmp,
    a: &crate::data::data0types::DField,
    b: &crate::data::data0types::DField,
) -> i32 {
    let da = if a.dfield_is_null() { None } else { Some(&a.data[..a.len]) };
    let db = if b.dfield_is_null() { None } else { Some(&b.data[..b.len]) };
    cmp_data_data(cmp, a.dtype.m_type, a.dtype.pr_type as u32, da, db)
}

/// The key bytes of a search tuple of a normalised index: its first
/// `n_fields_cmp` fields (never more than the key), back to back. Keys of
/// up to [`TUPLE_KEY_INLINE`] bytes need no allocation.
pub struct TupleKey {
    n_fields: usize,
    len: usize,
    inline: [u8; TUPLE_KEY_INLINE],
    /// The key if it is longer than `inline`.
    heap: Vec<u8>,
}

/// The longest key a [`TupleKey`] holds without an allocation.
const TUPLE_KEY_INLINE: usize = 64;

fn field_bytes(f: &DField) -> &[u8] {
    &f.data[..f.len.min(f.data.len())]
}

impl TupleKey {
    /// The key of `tuple`, or `None` if `index` is not normalised.
    pub fn new(
        index: &IndexDef,
        tuple: &DTuple,
    ) -> Result<Option<Self>, DbErr> {
        if !index.is_normalized() {
            return Ok(None);
        }
        let n_fields = tuple.n_fields_cmp.min(index.n_unique_in_tree());
        let fields = tuple.fields.get(..n_fields).ok_or(DbErr::Corruption)?;
        if fields.iter().any(|f| f.len == UNIV_SQL_NULL) {
            // NULL has an encoding too: this tuple is not encoded.
            return Err(DbErr::Corruption);
        }
        let len = fields.iter().map(|f| field_bytes(f).len()).sum();
        let mut key = TupleKey {
            n_fields,
            len,
            inline: [0; TUPLE_KEY_INLINE],
            heap: Vec::new(),
        };
        if len <= TUPLE_KEY_INLINE {
            let mut at = 0;
            for f in fields.iter().map(field_bytes) {
                key.inline[at..at + f.len()].copy_from_slice(f);
                at += f.len();
            }
        } else {
            key.heap.reserve_exact(len);
            for f in fields {
                key.heap.extend_from_slice(field_bytes(f));
            }
        }
        Ok(Some(key))
    }

    /// The key bytes.
    pub fn bytes(&self) -> &[u8] {
        if self.len <= TUPLE_KEY_INLINE {
            &self.inline[..self.len]
        } else {
            &self.heap
        }
    }

    /// The matched fields of `tuple`, and the bytes matched in the next
    /// one, if `len` bytes of the key match. The last field counts as
    /// matched only if it is `complete`, not just a prefix of a value.
    pub fn matched_fields(
        &self,
        tuple: &DTuple,
        mut len: usize,
        complete: bool,
    ) -> (usize, usize) {
        for (i, f) in tuple.fields[..self.n_fields].iter().enumerate() {
            let n = field_bytes(f).len();
            let prefix = i + 1 == self.n_fields && !complete;
            if len < n || (len == n && prefix) {
                return (i, len);
            }
            len -= n;
        }
        (self.n_fields, 0)
    }

    /// Whether the key, known to be a prefix of the record's bytes, ends
    /// where a field of the record ends. If not, the last field of the
    /// tuple is a prefix of a value and sorts before the record.
    pub fn is_complete(&self, b: &[u8], rec: usize, index: &IndexDef) -> bool {
        rec_key_len(b, rec, index, self.n_fields) == Some(self.len)
    }
}

/// The length of the first `n` fields of a record of a normalised index,
/// which must be key fields: neither NULL nor stored externally. `None`
/// if the header is damaged.
fn rec_key_len(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    n: usize,
) -> Option<usize> {
    if n == 0 {
        return Some(0);
    }
    if !index.comp {
        // The header has the end offset of every field.
        let ends = rec.checked_sub(REC_N_OLD_EXTRA_BYTES)?;
        return Some(if rec_get_1byte_offs_flag(b, rec) {
            let end = *b.get(ends.checked_sub(n)?)?;
            end as usize & !REC_1BYTE_SQL_NULL_MASK
        } else {
            let p = ends.checked_sub(2 * n)?;
            let end = u16::from_be_bytes([*b.get(p)?, *b.get(p + 1)?]);
            end as usize & !(REC_2BYTE_SQL_NULL_MASK | REC_2BYTE_EXTERN_MASK)
        });
    }
    // The lengths go down from the NULL bits.
    let mut at =
        rec.checked_sub(REC_N_NEW_EXTRA_BYTES + index.n_nullable.div_ceil(8))?;
    let mut next = || {
        at = at.checked_sub(1)?;
        b.get(at).map(|&x| x as usize)
    };
    let mut sum = 0;
    for f in index.fields.get(..n)? {
        sum += if f.fixed_len != 0 {
            f.fixed_len as usize
        } else {
            let len = next()?;
            if f.is_big() && len & 0x80 != 0 {
                (len & 0x3F) << 8 | next()?
            } else {
                len
            }
        };
    }
    Some(sum)
}
