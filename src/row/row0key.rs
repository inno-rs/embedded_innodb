//! Column values and stored fields of an index.
//!
//! An index with normalised keys ([`rem0key`](crate::rem::rem0key)) stores
//! encodings of its key columns and, at the end of a leaf record, what
//! restores the values. This module converts between the two: entries and
//! records on one side, rows, API tuples and search tuples on the other.
//! For a typed index a stored field is the column value.

use crate::{
    data::data0types::{DATA_BINARY, DATA_FIXBINARY, DField, DTuple, DType},
    dict::dict0rec::DATA_CLIENT_BINARY_CHARSET_COLL,
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    page::page0cur::{PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE},
    rem::{
        rem0cmp::{
            cmp_data_data, cmp_dtuple_is_prefix_of_rec, cmp_dtuple_rec,
            is_whole_field, key_pad_char,
        },
        rem0key::{KeyCol, KeyKind},
    },
    row::row0types::{
        RecCopy, RowIndex, StoredKeys, col_dtype, dfield_bytes, null_field,
        set_field, tuple_of,
    },
};

/// The column values of a record ([`RowIndex::values`]).
pub struct Values<'a> {
    rec: &'a RecCopy,
    /// The key columns whose fields aren't just the values.
    cols: &'a [KeyCol],
    /// The decoded key columns; empty if all can be read in place
    /// ([`KeyCol::raw_value`]).
    decoded: Vec<Option<Vec<u8>>>,
}

impl Values<'_> {
    /// The value of field `i`, `None` for SQL NULL.
    pub fn get(&self, i: usize) -> Result<Option<&[u8]>, DbErr> {
        if let Some(v) = self.decoded.get(i) {
            return Ok(v.as_deref());
        }
        self.in_place(i, self.rec.field(i))
    }

    /// The values of all fields. This is cheaper than [`Self::get`] for each.
    pub fn iter(&self) -> impl Iterator<Item = Result<Option<&[u8]>, DbErr>> {
        self.rec.fields().enumerate().map(move |(i, f)| {
            match self.decoded.get(i) {
                Some(v) => Ok(v.as_deref()),
                None => self.in_place(i, f),
            }
        })
    }

    /// Calls `set` with the value of each field and its place, the next one of
    /// `places`. Fields without a place are left out.
    #[inline(always)]
    pub(crate) fn copy(
        &self,
        places: impl Iterator<Item = usize>,
        mut set: impl FnMut(
            usize,
            Result<Option<&[u8]>, DbErr>,
        ) -> Result<(), DbErr>,
    ) -> Result<(), DbErr> {
        let mut fields = self.rec.fields().zip(places);
        for (i, (_, (f, dst))) in
            self.cols.iter().zip(fields.by_ref()).enumerate()
        {
            let v = match self.decoded.get(i) {
                Some(v) => Ok(v.as_deref()),
                None => self.in_place(i, f),
            };
            set(dst, v)?;
        }
        // The rest is stored as it is.
        fields.try_for_each(|(f, dst)| set(dst, Ok(f)))
    }

    /// The value in `f`, the stored field `i`.
    #[inline]
    fn in_place<'b>(
        &self,
        i: usize,
        f: Option<&'b [u8]>,
    ) -> Result<Option<&'b [u8]>, DbErr> {
        match self.cols.get(i) {
            Some(k) => k
                .raw_value(f.ok_or(DbErr::Corruption)?)
                .ok_or(DbErr::Corruption)?,
            None => Ok(f),
        }
    }
}

impl RowIndex {
    /// The type of field `i` as it is stored.
    pub fn stored_dtype(&self, i: usize) -> DType {
        self.def.fields[i].dtype()
    }

    /// The position of the restore field, if the index has one.
    pub fn restore_pos(&self) -> Option<usize> {
        self.def.restore.then(|| self.def.fields.len() - 1)
    }

    /// Whether `f`, field `i` of an entry of the index, is SQL NULL.
    pub fn is_null(&self, i: usize, f: &DField) -> bool {
        match self.keys.get(i) {
            Some(k) => k.is_null(&f.data[..f.len]),
            None => f.len == UNIV_SQL_NULL,
        }
    }

    /// Field `i` of an entry for the column value `v`; what the encoding
    /// loses is appended to `restore`.
    pub fn stored_field(
        &self,
        i: usize,
        v: Option<&[u8]>,
        restore: &mut Vec<u8>,
    ) -> Result<DField, DbErr> {
        let mut f = null_field(self.stored_dtype(i));
        self.set_stored_field(i, v, restore, &mut f)?;
        Ok(f)
    }

    /// [`Self::stored_field`] in `f`, which has the type of field `i`.
    pub(crate) fn set_stored_field(
        &self,
        i: usize,
        v: Option<&[u8]>,
        restore: &mut Vec<u8>,
        f: &mut DField,
    ) -> Result<(), DbErr> {
        let Some(k) = self.keys.get(i) else {
            set_field(f, v);
            return Ok(());
        };
        f.data.clear();
        f.data.reserve_exact(v.map_or(0, <[u8]>::len) + 3);
        k.encode(v, &mut f.data, restore)?;
        f.len = f.data.len();
        Ok(())
    }

    /// The column values of the encoded fields of a leaf record or entry
    /// whose fields are given by `field`; empty for a typed index.
    pub fn decode_keys<'a>(
        &self,
        field: impl Fn(usize) -> Option<&'a [u8]>,
    ) -> Result<Vec<Option<Vec<u8>>>, DbErr> {
        let mut restore = self.restore_pos().and_then(&field).unwrap_or(&[]);
        let decode = |(i, k): (usize, &KeyCol)| {
            k.decode(field(i).ok_or(DbErr::Corruption)?, &mut restore)
        };
        self.keys.iter().enumerate().map(decode).collect()
    }

    /// The values of the key columns of `rec`.
    #[inline(never)]
    fn decoded_keys(
        &self,
        rec: &RecCopy,
    ) -> Result<Vec<Option<Vec<u8>>>, DbErr> {
        self.decode_keys(|i| rec.field(i))
    }

    /// The column values of `rec`.
    #[inline]
    pub fn values<'a>(
        &'a self,
        rec: &'a RecCopy,
    ) -> Result<Values<'a>, DbErr> {
        let (cols, decoded): (&[KeyCol], _) = match self.stored_keys {
            StoredKeys::Values => (&[], Vec::new()),
            StoredKeys::Unchecked => (&self.keys, Vec::new()),
            StoredKeys::Encoded => (&self.keys, self.decoded_keys(rec)?),
        };
        Ok(Values { rec, cols, decoded })
    }

    /// The first `n` column values, typed as the columns, of a record or
    /// entry whose fields are given by `field`.
    pub fn value_tuple<'a>(
        &self,
        n: usize,
        field: impl Fn(usize) -> Option<&'a [u8]>,
    ) -> Result<DTuple, DbErr> {
        let mut keys = self.decode_keys(&field)?;
        let value = |i: usize| {
            let dtype = col_dtype(self.dict.fields[i].col());
            let v = match keys.get_mut(i) {
                Some(v) => v.take(),
                None => field(i).map(<[u8]>::to_vec),
            };
            v.map_or_else(
                || null_field(dtype.clone()),
                |data| DField {
                    len: data.len(),
                    data,
                    ext: false,
                    dtype: dtype.clone(),
                },
            )
        };
        Ok(tuple_of((0..n).map(value).collect()))
    }
}

/// A tuple of column values to search for, with the key that finds it in
/// one index.
///
/// In a typed index the values are the key. In an index with normalised
/// keys a value may have no encoding, because it can't be in the column: a
/// wrong length in a fixed-length column, NULL in a `NOT NULL` one. The key
/// then ends at that field, and `side` tells whether the values sort before
/// or after all records that start with the key.
pub struct SearchKey<'a> {
    index: &'a RowIndex,
    values: &'a DTuple,
    /// `None` for a typed index.
    key: Option<DTuple>,
    side: i32,
}

impl<'a> SearchKey<'a> {
    /// The key of the first `n_fields_cmp` fields of `values`.
    pub fn new(
        index: &'a RowIndex,
        values: &'a DTuple,
    ) -> Result<Self, DbErr> {
        Self::with_buffers(index, values, Vec::new())
    }

    /// [`Self::new`] with the buffers of an earlier key of the same index
    /// ([`Self::into_buffers`]).
    pub fn with_buffers(
        index: &'a RowIndex,
        values: &'a DTuple,
        mut fields: Vec<DField>,
    ) -> Result<Self, DbErr> {
        if !index.def.is_normalized() {
            return Ok(SearchKey { index, values, key: None, side: 0 });
        }
        let (mut n, mut side) = (0, 0);
        for (i, f) in values.fields[..values.n_fields_cmp].iter().enumerate() {
            let mut v = dfield_bytes(f);
            let fitted;
            if let Some(k) = index.keys.get(i) {
                match (v, k.kind) {
                    (None, _) if !k.nullable => {
                        side = -1;
                        break;
                    }
                    (Some(d), KeyKind::Raw(n)) if d.len() != n as usize => {
                        let m = f.dtype.m_type;
                        let p = normalized_prtype(m, f.dtype.pr_type as u32);
                        (fitted, side) =
                            fit(d, n as usize, key_pad_char(m, p));
                        v = Some(&fitted);
                    }
                    _ => {}
                }
            }
            if i == fields.len() {
                fields.push(null_field(index.stored_dtype(i)));
            }
            let field = &mut fields[i];
            index.set_stored_field(i, v, &mut Vec::new(), field)?;
            n = i + 1;
            if side != 0 {
                break;
            }
        }
        fields.truncate(n);
        Ok(SearchKey { index, values, key: Some(tuple_of(fields)), side })
    }

    /// The buffers of the key, for the next one.
    pub fn into_buffers(self) -> Vec<DField> {
        self.key.map_or_else(Vec::new, |k| k.fields)
    }

    /// The type to compare the value `f` with: in a typed index that of
    /// `cmp_dtuple_rec_with_match`, which cuts the charset off.
    fn cmp_type(&self, f: &DField) -> (u16, u32) {
        let (mtype, prtype) = (f.dtype.m_type, f.dtype.pr_type as u32);
        if self.key.is_some() {
            (mtype, normalized_prtype(mtype, prtype))
        } else {
            (mtype, prtype & 0xFFFF)
        }
    }

    /// The tuple to position a cursor with, in the mode
    /// [`Self::page_cur_mode`].
    pub fn tuple(&self) -> &DTuple {
        self.key.as_ref().unwrap_or(self.values)
    }

    /// The `PAGE_CUR_*` mode that finds with [`Self::tuple`] what `mode`
    /// finds with the values.
    pub fn page_cur_mode(&self, mode: usize) -> usize {
        match (self.side, mode) {
            (..=-1, PAGE_CUR_G) => PAGE_CUR_GE,
            (..=-1, PAGE_CUR_LE) => PAGE_CUR_L,
            (1.., PAGE_CUR_GE) => PAGE_CUR_G,
            (1.., PAGE_CUR_L) => PAGE_CUR_LE,
            _ => mode,
        }
    }

    /// Whether a record that matches `n` fields of [`Self::tuple`] equals
    /// the values.
    pub fn is_match(&self, n: usize) -> bool {
        self.side == 0 && n >= self.tuple().n_fields
    }

    /// Compares the values with `rec`, a record of the index.
    pub fn cmp_rec(&self, rec: &RecCopy) -> i32 {
        let r =
            cmp_dtuple_rec(self.tuple(), &rec.buf, rec.origin, &rec.offsets);
        if r == 0 { self.side } else { r }
    }

    /// `cmp_dtuple_is_prefix_of_rec`: whether the values equal those of
    /// `rec`, a record of the index, or do so but for the last one, which
    /// is a prefix.
    pub fn is_prefix_of(&self, rec: &RecCopy) -> Result<bool, DbErr> {
        let Some(key) = &self.key else {
            return Ok(cmp_dtuple_is_prefix_of_rec(
                self.values,
                &rec.buf,
                rec.origin,
                &rec.offsets,
            ));
        };
        if self.cmp_rec(rec) == 0 {
            return Ok(true);
        }
        let last = self.values.n_fields_cmp - 1;
        let same = |i: usize| {
            key.fields.get(i).is_some_and(|f| dfield_bytes(f) == rec.field(i))
        };
        let f = &self.values.fields[last];
        let Some(v) = dfield_bytes(f) else { return Ok(false) };
        let cut = self.side != 0 && key.n_fields <= last;
        if cut || !(0..last).all(same) {
            return Ok(false);
        }
        // What the encoding loses makes no difference to a prefix.
        let r = match self.index.keys.get(last) {
            Some(k) => k.decode(
                rec.field(last).ok_or(DbErr::Corruption)?,
                &mut &[][..],
            )?,
            None => rec.field(last).map(<[u8]>::to_vec),
        };
        let (mtype, prtype) = self.cmp_type(f);
        Ok(match r {
            Some(r) if !is_whole_field(mtype, prtype) => {
                let pad = key_pad_char(mtype, prtype);
                let matches = |(i, b)| r.get(i).copied().or(pad) == Some(b);
                // 1.0.6 wants the comparison to end right after `v`, not
                // at a later byte, after spaces of `r` that equal padding.
                v.iter().copied().enumerate().all(matches)
                    && r.get(v.len()).is_none_or(|&b| Some(b) != pad)
            }
            _ => v.is_empty(),
        })
    }

    /// Compares the values with the first fields of `rec`, a record of the
    /// clustered index `clust`, whichever columns those are (as 1.0.6 does
    /// when it fetches the clustered record of a secondary index record).
    pub fn cmp_clust(
        &self,
        clust: &RowIndex,
        rec: &RecCopy,
    ) -> Result<i32, DbErr> {
        let values = clust.values(rec)?;
        for (i, f) in
            self.values.fields[..self.values.n_fields_cmp].iter().enumerate()
        {
            if rec.is_ext(i) {
                break;
            }
            let (mtype, prtype) = self.cmp_type(f);
            let r =
                cmp_data_data(mtype, prtype, dfield_bytes(f), values.get(i)?);
            if r != 0 {
                return Ok(r);
            }
        }
        Ok(0)
    }
}

/// The `prtype` that compares values of a column as the normalised keys do:
/// without the charset (a new table does not have it yet, as in `KeyCol`),
/// but with the one that makes binary strings compare as exact bytes.
pub fn normalized_prtype(mtype: u16, prtype: u32) -> u32 {
    let binary = matches!(mtype as usize, DATA_BINARY | DATA_FIXBINARY);
    let charset = if binary { DATA_CLIENT_BINARY_CHARSET_COLL } else { 0 };
    prtype & 0xFFFF | charset << 16
}

/// Makes `v` a value of `n` bytes, by padding or cutting it. Also returns
/// how `v` compares with the values of `n` bytes that start like the
/// result: 0 if it equals the result.
fn fit(v: &[u8], n: usize, pad: Option<u8>) -> (Vec<u8>, i32) {
    let mut out = v[..v.len().min(n)].to_vec();
    out.resize(n, pad.unwrap_or(0));
    let side = match pad {
        None if v.len() < n => -1,
        None => 1,
        Some(p) => v
            .iter()
            .skip(n)
            .find(|&&b| b != p)
            .map_or(0, |&b| if b < p { -1 } else { 1 }),
    };
    (out, side)
}
