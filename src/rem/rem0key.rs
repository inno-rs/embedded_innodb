//! Normalised keys: index keys stored so that `memcmp` orders them.
//!
//! In an index with [`DICT_NORMALIZED`](super::rem0types::DICT_NORMALIZED)
//! every key field holds the output of [`KeyCol::encode`] instead of the
//! column value. The encodings are self-delimiting (no encoding of a
//! column is a proper prefix of another one), and the fields of a record
//! are stored back to back, so two keys compare as the concatenation of
//! their key fields, without the types or the field offsets.
//!
//! Some encodings lose information that does not take part in the order,
//! such as trailing spaces. It is kept in one extra field at the end of
//! the leaf records, the *restore* field, which is never compared. Node
//! pointers do not have it.
//!
//! | Kind | Key bytes | Restore |
//! |---|---|---|
//! | `Raw` (fixed length: integers, `CHAR(n)`, system columns) | the value | |
//! | `Binary` | `00` becomes `00 01`; ends with `00 00` | |
//! | `PadText` (trailing spaces ignored) | a space becomes `20 00` or `20 02`; ends with `20 01` | number of trailing spaces |
//! | `Float`, `Double` | big-endian, sign bit flipped, negatives inverted | 1 for `-0.0` |
//! | `Decimal` (ASCII) | sign, length, digits; inverted if negative | the characters before the first digit |
//!
//! A nullable column has a leading `00` (NULL, nothing follows) or `01`.

use std::cmp::Ordering;

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    data::data0types::{
        DATA_BINARY, DATA_DECIMAL, DATA_DOUBLE, DATA_FIXBINARY, DATA_FLOAT,
    },
    innodb::innodb0types::DbErr,
    rem::{rem0cmp::key_pad_char, rem0types::FieldDef},
};

/// How the values of a key column are encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    /// A fixed-length value whose bytes are already ordered.
    Raw(u16),
    /// A variable-length byte string; a prefix sorts first.
    Binary,
    /// A variable-length string compared as if padded with spaces.
    PadText,
    /// A little-endian `f32`.
    Float,
    /// A little-endian `f64`.
    Double,
    /// An ASCII number.
    Decimal,
}

/// The encoding of one key column of an index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyCol {
    /// The encoding of the values.
    pub kind: KeyKind,
    /// Whether a NULL marker precedes the value.
    pub nullable: bool,
}

const NULL: u8 = 0;
const NOT_NULL: u8 = 1;
const PAD: u8 = 0x20;
const PAD_BEFORE_LOW: u8 = 0;
const PAD_END: u8 = 1;
const PAD_BEFORE_HIGH: u8 = 2;

impl KeyCol {
    /// The encoding of the index field `f` (described by its column type).
    pub fn of(f: &FieldDef) -> Self {
        let kind = match f.mtype as usize {
            DATA_FLOAT => KeyKind::Float,
            DATA_DOUBLE => KeyKind::Double,
            DATA_DECIMAL => KeyKind::Decimal,
            _ if f.fixed_len > 0 => KeyKind::Raw(f.fixed_len),
            // Exact bytes. Typed comparisons pad these with spaces or not,
            // depending on a charset that `prtype` only has after a restart.
            DATA_BINARY | DATA_FIXBINARY => KeyKind::Binary,
            _ if key_pad_char(f.mtype, f.prtype).is_some() => KeyKind::PadText,
            _ => KeyKind::Binary,
        };
        KeyCol { kind, nullable: f.nullable() }
    }

    /// The length of every encoding of the column, or 0 if it varies.
    pub fn fixed_len(&self) -> u16 {
        match self.kind {
            _ if self.nullable => 0,
            KeyKind::Raw(n) => n,
            KeyKind::Float => 4,
            KeyKind::Double => 8,
            _ => 0,
        }
    }

    /// The bytes that end every value, if the length varies with its content.
    fn terminator(&self) -> Option<[u8; 2]> {
        match self.kind {
            KeyKind::Binary => Some([0, 0]),
            KeyKind::PadText => Some([PAD, PAD_END]),
            _ => None,
        }
    }

    /// The shortest encoding of the column, or `None` if all have the same
    /// length.
    fn shortest(&self) -> Option<&'static [u8]> {
        match self.kind {
            _ if self.nullable => Some(&[NULL]),
            KeyKind::Binary => Some(&[0, 0]),
            KeyKind::PadText => Some(&[PAD, PAD_END]),
            // No digits: the number 0.
            KeyKind::Decimal => Some(&[1, 0, 0]),
            KeyKind::Raw(_) | KeyKind::Float | KeyKind::Double => None,
        }
    }

    /// The beginning of `above` as a whole value that is greater than `below`
    /// and less than `above`: up to the first character that differs, or a
    /// little further. `None` if that isn't shorter than `above`. All are
    /// encodings of this column, and `below` is less than `above`.
    fn cut(&self, below: &[u8], above: &[u8]) -> Option<Vec<u8>> {
        let end = self.terminator()?;
        let same = below.iter().zip(above).take_while(|(a, b)| a == b).count();
        #[cfg(test)]
        let same = match is_planted(Plant::SeparatorTooShort) {
            true => same.saturating_sub(1),
            false => same,
        };
        let mut at = usize::from(self.nullable);
        // The terminator of `above` isn't cut off to be appended again.
        while at + end.len() < above.len() {
            if at > same && end[..] < above[at..] {
                return Some([&above[..at], &end].concat());
            }
            // The terminator begins like an escape sequence.
            at += if above[at] == end[0] { 2 } else { 1 };
        }
        None
    }

    /// Whether [`Self::encode`] may write restore information.
    pub fn is_lossy(&self) -> bool {
        !matches!(self.kind, KeyKind::Raw(_) | KeyKind::Binary)
    }

    /// Appends the key bytes of `v` (`None` is SQL NULL) to `key`, and
    /// what [`Self::decode`] needs besides them to `restore`.
    pub fn encode(
        &self,
        v: Option<&[u8]>,
        key: &mut Vec<u8>,
        restore: &mut Vec<u8>,
    ) -> Result<(), DbErr> {
        let v = match v {
            None if !self.nullable => return Err(DbErr::Corruption),
            None => {
                key.push(NULL);
                return Ok(());
            }
            Some(v) => v,
        };
        if self.nullable {
            key.push(NOT_NULL);
        }
        match self.kind {
            KeyKind::Raw(n) => {
                if v.len() != n as usize {
                    return Err(DbErr::Corruption);
                }
                key.extend_from_slice(v);
            }
            KeyKind::Binary => {
                for &b in v {
                    key.push(b);
                    if b == 0 {
                        key.push(1);
                    }
                }
                key.extend_from_slice(&[0, 0]);
            }
            KeyKind::PadText => {
                let len =
                    v.iter().rposition(|&b| b != PAD).map_or(0, |i| i + 1);
                encode_pad_text(&v[..len], key);
                write_varint((v.len() - len) as u64, restore);
            }
            KeyKind::Float => {
                let b: [u8; 4] =
                    v.try_into().map_err(|_| DbErr::Corruption)?;
                let bits = u32::from_le_bytes(b);
                let minus_zero = bits == 1 << 31;
                let bits = if minus_zero { 0 } else { bits };
                let flip = if bits >> 31 != 0 { u32::MAX } else { 1 << 31 };
                key.extend_from_slice(&(bits ^ flip).to_be_bytes());
                restore.push(minus_zero.into());
            }
            KeyKind::Double => {
                let b: [u8; 8] =
                    v.try_into().map_err(|_| DbErr::Corruption)?;
                let bits = u64::from_le_bytes(b);
                let minus_zero = bits == 1 << 63;
                let bits = if minus_zero { 0 } else { bits };
                let flip = if bits >> 63 != 0 { u64::MAX } else { 1 << 63 };
                key.extend_from_slice(&(bits ^ flip).to_be_bytes());
                restore.push(minus_zero.into());
            }
            KeyKind::Decimal => {
                let (negative, start) = decimal_digits(v);
                let digits = &v[start..];
                let len = u16::try_from(digits.len())
                    .map_err(|_| DbErr::Corruption)?
                    .to_be_bytes();
                let inv = if negative { 0xFF } else { 0 };
                key.push(u8::from(!negative));
                key.extend(len.iter().chain(digits).map(|b| b ^ inv));
                write_varint(start as u64, restore);
                restore.extend_from_slice(&v[..start]);
            }
        }
        Ok(())
    }

    /// The value whose encoding is `key`. Takes the restore information of
    /// the column from the front of `restore`.
    pub fn decode(
        &self,
        key: &[u8],
        restore: &mut &[u8],
    ) -> Result<Option<Vec<u8>>, DbErr> {
        let mut k = key;
        if self.nullable {
            match k.split_first() {
                Some((&NULL, [])) => return Ok(None),
                Some((&NOT_NULL, rest)) => k = rest,
                _ => return Err(DbErr::Corruption),
            }
        }
        Ok(Some(match self.kind {
            KeyKind::Raw(n) if k.len() == n as usize => k.to_vec(),
            KeyKind::Raw(_) => return Err(DbErr::Corruption),
            KeyKind::Binary => decode_binary(k)?,
            KeyKind::PadText => {
                let mut v = decode_pad_text(k)?;
                let n = read_varint(restore)? as usize;
                if n > u16::MAX as usize {
                    return Err(DbErr::Corruption);
                }
                v.resize(v.len() + n, PAD);
                v
            }
            KeyKind::Float => {
                let b: [u8; 4] =
                    k.try_into().map_err(|_| DbErr::Corruption)?;
                let x = u32::from_be_bytes(b);
                let flip = if x >> 31 != 0 { 1 << 31 } else { u32::MAX };
                let sign = u32::from(read_byte(restore) != 0) << 31;
                ((x ^ flip) | sign).to_le_bytes().to_vec()
            }
            KeyKind::Double => {
                let b: [u8; 8] =
                    k.try_into().map_err(|_| DbErr::Corruption)?;
                let x = u64::from_be_bytes(b);
                let flip = if x >> 63 != 0 { 1 << 63 } else { u64::MAX };
                let sign = u64::from(read_byte(restore) != 0) << 63;
                ((x ^ flip) | sign).to_le_bytes().to_vec()
            }
            KeyKind::Decimal => {
                if k.len() < 3 {
                    return Err(DbErr::Corruption);
                }
                let inv = if k[0] == 0 { 0xFF } else { 0 };
                let len = u16::from_be_bytes([k[1] ^ inv, k[2] ^ inv]);
                let n = read_varint(restore)? as usize;
                if k.len() != 3 + len as usize || n > restore.len() {
                    return Err(DbErr::Corruption);
                }
                let (head, rest) = restore.split_at(n);
                *restore = rest;
                head.iter()
                    .copied()
                    .chain(k[3..].iter().map(|b| b ^ inv))
                    .collect()
            }
        }))
    }

    /// The length of the encoding that `b` begins with, or `None` if it goes
    /// on behind `b`.
    pub fn encoded_len(&self, b: &[u8]) -> Option<usize> {
        let marker = usize::from(self.nullable);
        if self.nullable && *b.first()? == NULL {
            return Some(1);
        }
        let v = b.get(marker..)?;
        // The end of a string: `esc` and then `end`. With another byte after
        // it, `esc` is part of the value.
        let string = |esc: u8, end: u8| {
            let mut i = 0;
            loop {
                i += match *v.get(i)? == esc {
                    true if *v.get(i + 1)? == end => return Some(i + 2),
                    true => 2,
                    false => 1,
                };
            }
        };
        let len = match self.kind {
            KeyKind::Raw(n) => n.into(),
            KeyKind::Binary => string(0, 0)?,
            KeyKind::PadText => string(PAD, PAD_END)?,
            KeyKind::Float => 4,
            KeyKind::Double => 8,
            KeyKind::Decimal => {
                let inv = if *v.first()? == 0 { 0xFF } else { 0 };
                let len = [*v.get(1)? ^ inv, *v.get(2)? ^ inv];
                3 + usize::from(u16::from_be_bytes(len))
            }
        };
        (len <= v.len()).then_some(marker + len)
    }

    /// The value whose encoding is `key`, if it is there as it is: that of
    /// a `Raw` column. `None` for other columns.
    #[inline]
    pub fn raw_value<'a>(
        &self,
        key: &'a [u8],
    ) -> Option<Result<Option<&'a [u8]>, DbErr>> {
        let KeyKind::Raw(n) = self.kind else { return None };
        let v = match key.split_first() {
            _ if self.is_null(key) => return Some(Ok(None)),
            Some((&NOT_NULL, v)) if self.nullable => v,
            _ if !self.nullable => key,
            _ => return Some(Err(DbErr::Corruption)),
        };
        let fits = v.len() == n as usize;
        Some(if fits { Ok(Some(v)) } else { Err(DbErr::Corruption) })
    }

    /// Whether `key`, an encoding of this column, is SQL NULL.
    pub fn is_null(&self, key: &[u8]) -> bool {
        self.nullable && key == [NULL]
    }
}

/// Cuts `above`, the key fields of the first record of a leaf, to a short key
/// that is still greater than `below`, those of the last record of the leaf
/// before. `cols` are the encodings of the fields.
///
/// The first field that differs ends after the character that differs, and
/// each one after it gets the shortest value of its column. So the result is a
/// key like any other: no whole key begins with it, and it can be stored in a
/// record of the index. It doesn't have to be the key of a row.
pub fn shorten_separator<'a>(
    cols: impl Iterator<Item = Option<KeyCol>>,
    below: impl Iterator<Item = &'a [u8]>,
    above: &mut [Vec<u8>],
) {
    // Whether the fields so far are greater than those of `below`, and less
    // than they were.
    let (mut differs, mut is_less) = (false, false);
    for ((col, below), above) in cols.zip(below).zip(above) {
        let Some(col) = col else { return };
        if !differs {
            match below.cmp(&above[..]) {
                Ordering::Equal => continue,
                // The tree is damaged.
                Ordering::Greater => return,
                Ordering::Less => differs = true,
            }
            if let Some(cut) = col.cut(below, above) {
                *above = cut;
                is_less = true;
            }
        } else if let Some(shortest) = col.shortest()
            && shortest.len() < above.len()
            && (is_less || shortest < &above[..])
        {
            *above = shortest.to_vec();
            is_less = true;
        }
    }
}

/// Drops the zeros at the end of a finished restore field: reading past
/// the end gives zeros, so a key that lost nothing has an empty one.
pub fn trim_restore(restore: &mut Vec<u8>) {
    let n = restore.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    restore.truncate(n);
}

/// Compares the key bytes of a search tuple with a record whose first key
/// field starts at `rec_key[0]`; `rec_key` may extend past the key. Also
/// returns the length of the common prefix. As the encodings are
/// self-delimiting, `Equal` means equal in all fields of the tuple.
#[inline]
pub fn cmp_key(tuple_key: &[u8], rec_key: &[u8]) -> (Ordering, usize) {
    let n = tuple_key.len().min(rec_key.len());
    let (a, b) = (&tuple_key[..n], &rec_key[..n]);
    let mut i = 0;
    while i + 8 <= n {
        let x = u64::from_be_bytes(a[i..i + 8].try_into().expect("8 bytes"));
        let y = u64::from_be_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        if x != y {
            return (x.cmp(&y), i + ((x ^ y).leading_zeros() / 8) as usize);
        }
        i += 8;
    }
    while i < n {
        if a[i] != b[i] {
            return (a[i].cmp(&b[i]), i);
        }
        i += 1;
    }
    (tuple_key.len().cmp(&n), n)
}

/// A space sorts like the end of the string (which stands for spaces
/// without end) unless a later character differs from a space, so each
/// space of a run tells on which side of a space that character is.
fn encode_pad_text(v: &[u8], key: &mut Vec<u8>) {
    let mut i = 0;
    while i < v.len() {
        let run = v[i..].iter().take_while(|&&b| b == PAD).count();
        if run == 0 {
            key.push(v[i]);
            i += 1;
            continue;
        }
        i += run;
        // `v` does not end with a space.
        let mark = if v[i] < PAD { PAD_BEFORE_LOW } else { PAD_BEFORE_HIGH };
        for _ in 0..run {
            key.extend_from_slice(&[PAD, mark]);
        }
    }
    key.extend_from_slice(&[PAD, PAD_END]);
}

fn decode_pad_text(k: &[u8]) -> Result<Vec<u8>, DbErr> {
    let mut v = Vec::with_capacity(k.len());
    let mut it = k.iter();
    while let Some(&b) = it.next() {
        v.push(b);
        if b == PAD {
            match it.next() {
                Some(&PAD_END) if it.as_slice().is_empty() => {
                    v.pop();
                    return Ok(v);
                }
                Some(&(PAD_BEFORE_LOW | PAD_BEFORE_HIGH)) => {}
                _ => return Err(DbErr::Corruption),
            }
        }
    }
    Err(DbErr::Corruption)
}

fn decode_binary(k: &[u8]) -> Result<Vec<u8>, DbErr> {
    let mut v = Vec::with_capacity(k.len());
    let mut it = k.iter();
    while let Some(&b) = it.next() {
        if b == 0 {
            match it.next() {
                Some(0) if it.as_slice().is_empty() => return Ok(v),
                Some(1) => {}
                _ => return Err(DbErr::Corruption),
            }
        }
        v.push(b);
    }
    Err(DbErr::Corruption)
}

/// Whether the ASCII number is negative, and where the digits that take
/// part in the comparison start (`cmp_decimal`).
fn decimal_digits(v: &[u8]) -> (bool, usize) {
    let mut i = v.iter().take_while(|&&b| b == b' ').count();
    let negative = v.get(i) == Some(&b'-');
    i += usize::from(negative);
    i += v[i..].iter().take_while(|&&b| b == b'+' || b == b'0').count();
    (negative, i)
}

fn write_varint(mut n: u64, out: &mut Vec<u8>) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn read_byte(b: &mut &[u8]) -> u8 {
    match b.split_first() {
        Some((&x, rest)) => {
            *b = rest;
            x
        }
        None => 0,
    }
}

fn read_varint(b: &mut &[u8]) -> Result<u64, DbErr> {
    let mut n = 0;
    for shift in (0..35).step_by(7) {
        let x = read_byte(b);
        n |= u64::from(x & 0x7F) << shift;
        if x & 0x80 == 0 {
            return Ok(n);
        }
    }
    Err(DbErr::Corruption)
}
