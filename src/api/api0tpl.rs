//! Tuples: `ib_tpl_t`, the `ib_tuple_*` and `ib_col_*` functions.
//!
//! A tuple is a value buffer shaped like one index of one table. Row
//! tuples (`TPL_ROW`) hold every column of the index (for the clustered
//! index: all user columns followed by the 3 system columns); key tuples
//! (`TPL_KEY`) hold the ordering fields used to search.
//!
//! Values are stored in the InnoDB column format, so that
//! [`Tuple::col_get_value`] returns the same bytes as 1.0.6:
//! integers are big-endian, and the top bit is flipped for **UNSIGNED**
//! columns, not signed ones (`mach_write_int_type` flips when its `usign`
//! argument is true). Because index comparison is a byte comparison, 1.0.6
//! therefore orders a signed `-1` after `1`, and an unsigned value with
//! the top bit set before `0`. This was confirmed against the C library
//! by the differential harness and is reproduced for on-disk and
//! behavioural compatibility. FLOAT and DOUBLE are little-endian
//! (`mach_float_write` / `mach_double_write`), CHAR (not CHAR_ANYCHARSET)
//! is padded with spaces to the column length, and the other string types
//! are truncated to the declared length when it is non-zero
//! (`ib_col_is_capped`).
//!
//! Tuples do no I/O; dropping one is `ib_tuple_delete`.

use std::sync::Arc;

use super::{ColAttr, ColMeta, ColType, DbErr, Error, IndexId, Result};

/// `ib_tuple_type_t`: what a tuple is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TupleKind {
    /// `TPL_ROW`: a full row of the index, used to read and write rows.
    Row,
    /// `TPL_KEY`: search key for `ib_cursor_moveto`.
    Key,
}

/// A larger buffer of a column isn't kept for the next value, unless that
/// needs at least half of it.
const KEPT_MAX: usize = 1024;

/// The value of a column. Its buffer stays for the next value, or a program
/// that reads row after row into the same tuple would allocate and free one
/// for each column. 1.0.6 has a heap for the whole tuple.
///
/// Each column has its own buffer, because [`Tuple::col_get_value`] gives out
/// a pointer in C, which is valid until this column changes.
#[derive(Debug)]
struct Field {
    /// SQL NULL: `bytes` means nothing.
    is_null: bool,
    /// In InnoDB column format.
    bytes: Vec<u8>,
}

impl Field {
    fn null() -> Self {
        Field { is_null: true, bytes: Vec::new() }
    }

    fn get(&self) -> Option<&[u8]> {
        (!self.is_null).then_some(&*self.bytes)
    }

    /// [`Self::set`] for a value that isn't in the buffer of the column.
    #[inline]
    fn set_from_record(&mut self, v: Option<&[u8]>) {
        // The next value of a column of a fixed length.
        if let Some(v) = v
            && self.bytes.len() == v.len()
        {
            self.is_null = false;
            // An integer needs no call of `memcpy`.
            match (self.bytes.as_mut_array::<4>(), v.as_array::<4>()) {
                (Some(to), Some(v)) => *to = *v,
                _ => self.bytes.copy_from_slice(v),
            }
            return;
        }
        self.set(v);
    }

    fn set(&mut self, v: Option<&[u8]>) {
        self.is_null = v.is_none();
        let v = v.unwrap_or_default();
        // In C, a column can be set to a part of its own value.
        if self.bytes.as_ptr_range().contains(&v.as_ptr()) {
            self.bytes = v.to_vec();
            return;
        }
        // The next value of a column of a fixed length.
        if self.bytes.len() == v.len() {
            self.bytes.copy_from_slice(v);
            return;
        }
        if self.bytes.capacity() > KEPT_MAX.max(2 * v.len()) {
            self.bytes = Vec::new();
        }
        self.bytes.clear();
        self.bytes.extend_from_slice(v);
    }
}

impl PartialEq for Field {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl Clone for Field {
    fn clone(&self) -> Self {
        let mut f = Field::null();
        f.clone_from(self);
        f
    }

    fn clone_from(&mut self, src: &Self) {
        self.set(src.get());
    }
}

/// `ib_tpl_t`.
#[derive(Debug, Clone, PartialEq)]
pub struct Tuple {
    kind: TupleKind,
    index_id: IndexId,
    /// Identifies the index the tuple was created for, also after a TRUNCATE;
    /// tuples of different indexes are not interchangeable
    /// (`DB_DATA_MISMATCH`).
    first_index_id: u64,
    /// True if `index_id` names a clustered index.
    clustered: bool,
    cols: Arc<[ColMeta]>,
    n_user_cols: usize,
    fields: Vec<Field>,
}

macro_rules! int_accessors {
    ($( $read:ident, $write:ident, $t:ty, $signed:expr; )+) => {
        $(
            #[doc = concat!(
                "`ib_tuple_", stringify!($read), "`: reads an `", stringify!($t),
                "` column. `Ok(None)` is SQL NULL (1.0.6 leaves the output ",
                "unchanged and returns `DB_SUCCESS`). `DB_DATA_MISMATCH` if ",
                "the column is not an INT of this width, or is UNSIGNED and ",
                "a signed read is requested."
            )]
            pub fn $read(&self, col: usize) -> Result<Option<$t>> {
                const N: usize = std::mem::size_of::<$t>();
                self.check_int(col, N, $signed)?;
                Ok(self.fields[col].get().map(|v| {
                    let mut be = [0u8; N];
                    be.copy_from_slice(&v[..N]);
                    if self.cols[col].attr.contains(ColAttr::UNSIGNED) {
                        be[0] ^= 0x80;
                    }
                    <$t>::from_be_bytes(be)
                }))
            }

            #[doc = concat!(
                "`ib_tuple_", stringify!($write), "`: writes an `",
                stringify!($t), "` through `ib_col_set_value`. ",
                "`DB_DATA_MISMATCH` unless the column is an INT of this width."
            )]
            pub fn $write(&mut self, col: usize, val: $t) -> Result<()> {
                self.col_set_value(col, Some(&val.to_ne_bytes()))
            }
        )+
    };
}

impl Tuple {
    /// Creates an all-NULL tuple. `cols` describes every field;
    /// `n_user_cols` is what `ib_tuple_get_n_user_cols` reports.
    pub(crate) fn new(
        kind: TupleKind,
        index_id: IndexId,
        first_index_id: u64,
        clustered: bool,
        cols: Arc<[ColMeta]>,
        n_user_cols: usize,
    ) -> Tuple {
        let fields = vec![Field::null(); cols.len()];
        Tuple {
            kind,
            index_id,
            first_index_id,
            clustered,
            cols,
            n_user_cols,
            fields,
        }
    }

    /// Stores a copy of bytes of a record, which are already in InnoDB format.
    #[inline]
    pub(crate) fn set_raw(&mut self, col: usize, v: Option<&[u8]>) {
        self.fields[col].set_from_record(v);
    }

    /// The same for a value of its own.
    pub(crate) fn set_raw_owned(&mut self, col: usize, bytes: Vec<u8>) {
        self.fields[col] = Field { is_null: false, bytes };
    }

    #[cfg(test)]
    pub(crate) fn buffer_size(&self, col: usize) -> usize {
        self.fields[col].bytes.capacity()
    }

    /// Row or key tuple.
    pub fn kind(&self) -> TupleKind {
        self.kind
    }

    /// The (packed) id that the index of the tuple had when the tuple was
    /// made. A TRUNCATE gives the index a new one, but the tuple can still be
    /// used.
    pub fn index_id(&self) -> IndexId {
        self.index_id
    }

    /// The id by which the indexes of tuples are compared.
    pub(crate) fn first_index_id(&self) -> u64 {
        self.first_index_id
    }

    /// True if the tuple belongs to a clustered index.
    pub fn is_clustered(&self) -> bool {
        self.clustered
    }

    fn check_col(&self, col: usize) -> Result<()> {
        if col >= self.fields.len() {
            // 1.0.6 asserts; the Rust API reports it instead.
            return Err(Error::with_context(
                DbErr::InvalidInput,
                format!("column {col} out of range ({})", self.fields.len()),
            ));
        }
        Ok(())
    }

    fn check_int(&self, col: usize, size: usize, signed: bool) -> Result<()> {
        self.check_col(col)?;
        let m = &self.cols[col];
        if m.col_type != ColType::Int
            || m.type_len as usize != size
            || (signed && m.attr.contains(ColAttr::UNSIGNED))
        {
            return Err(Error::new(DbErr::DataMismatch));
        }
        Ok(())
    }

    /// `ib_col_set_value`. `None` sets SQL NULL (`len == IB_SQL_NULL`).
    ///
    /// For INT columns `src` is the value in host byte order and must be
    /// exactly the column length; FLOAT and DOUBLE need 4 and 8 bytes.
    /// Errors: `DB_DATA_MISMATCH` for those size rules and for system
    /// columns.
    pub fn col_set_value(
        &mut self,
        col: usize,
        src: Option<&[u8]>,
    ) -> Result<()> {
        self.check_col(col)?;
        let Some(src) = src else {
            self.fields[col].set(None);
            return Ok(());
        };
        let m = self.cols[col];
        let type_len = m.type_len as usize;
        let mut len = src.len();
        if m.col_type.is_capped() && type_len > 0 {
            len = len.min(type_len);
        }
        let src = &src[..len];
        let field = &mut self.fields[col];
        match m.col_type {
            ColType::Sys => return Err(Error::new(DbErr::DataMismatch)),
            ColType::Int => {
                if len != type_len {
                    return Err(Error::new(DbErr::DataMismatch));
                }
                // Host order to big-endian; the top bit is flipped for
                // UNSIGNED columns only (`mach_write_int_type`, see the
                // module docs).
                field.set(Some(src));
                if cfg!(target_endian = "little") {
                    field.bytes.reverse();
                }
                if m.attr.contains(ColAttr::UNSIGNED) {
                    field.bytes[0] ^= 0x80;
                }
            }
            ColType::Float | ColType::Double => {
                let want = if m.col_type == ColType::Float { 4 } else { 8 };
                if len != want {
                    return Err(Error::new(DbErr::DataMismatch));
                }
                field.set(Some(src));
                if cfg!(target_endian = "big") {
                    field.bytes.reverse();
                }
            }
            // 1.0.6 pads CHAR (with spaces) but not CHAR_ANYCHARSET
            // (`DATA_CLIENT`), which keeps the given length. For a short
            // CHAR value 1.0.6 then copies the column length from the
            // source buffer, overwriting the padding with whatever
            // follows the value (reading past it): here the padding
            // stays.
            ColType::Char => {
                field.set(Some(src));
                field.bytes.resize(type_len.max(len), b' ');
            }
            _ => field.set(Some(src)),
        }
        Ok(())
    }

    /// `ib_col_get_len`: stored length, `None` for SQL NULL
    /// (`IB_SQL_NULL`).
    pub fn col_get_len(&self, col: usize) -> Result<Option<usize>> {
        self.check_col(col)?;
        Ok(self.fields[col].get().map(<[u8]>::len))
    }

    /// `ib_col_get_value`: the stored bytes (InnoDB format for numbers),
    /// `None` for SQL NULL.
    pub fn col_get_value(&self, col: usize) -> Result<Option<&[u8]>> {
        self.check_col(col)?;
        Ok(self.fields[col].get())
    }

    /// `ib_col_copy_value`: copies the value into `dst` and returns the
    /// number of bytes copied, `None` for SQL NULL.
    ///
    /// INT values are converted to host order and `dst` must be exactly
    /// the stored length (1.0.6 asserts; here `DB_DATA_MISMATCH`). FLOAT
    /// and DOUBLE are converted when `dst` has the right size, else 0
    /// bytes are copied. Other types copy `min(dst.len(), len)` bytes.
    pub fn col_copy_value(
        &self,
        col: usize,
        dst: &mut [u8],
    ) -> Result<Option<usize>> {
        self.check_col(col)?;
        let Some(v) = self.fields[col].get() else { return Ok(None) };
        let m = self.cols[col];
        match m.col_type {
            ColType::Int => {
                if dst.len() != v.len() {
                    return Err(Error::new(DbErr::DataMismatch));
                }
                dst.copy_from_slice(v);
                if m.attr.contains(ColAttr::UNSIGNED) {
                    dst[0] ^= 0x80;
                }
                if cfg!(target_endian = "little") {
                    dst.reverse();
                }
                Ok(Some(dst.len()))
            }
            ColType::Float | ColType::Double => {
                if dst.len() != v.len() {
                    return Ok(Some(0));
                }
                dst.copy_from_slice(v);
                if cfg!(target_endian = "big") {
                    dst.reverse();
                }
                Ok(Some(dst.len()))
            }
            _ => {
                let n = dst.len().min(v.len());
                dst[..n].copy_from_slice(&v[..n]);
                Ok(Some(n))
            }
        }
    }

    /// `ib_col_get_meta`: column metadata. The C function also returns
    /// the data length: see [`Self::col_get_meta_len`].
    pub fn col_get_meta(&self, col: usize) -> Result<ColMeta> {
        self.check_col(col)?;
        Ok(self.cols[col])
    }

    /// `ib_col_get_meta` with its return value: the metadata and the data
    /// length (`None` for SQL NULL, as [`Self::col_get_len`]).
    pub fn col_get_meta_len(
        &self,
        col: usize,
    ) -> Result<(ColMeta, Option<usize>)> {
        Ok((self.col_get_meta(col)?, self.col_get_len(col)?))
    }

    int_accessors! {
        read_i8, write_i8, i8, true;
        read_u8, write_u8, u8, false;
        read_i16, write_i16, i16, true;
        read_u16, write_u16, u16, false;
        read_i32, write_i32, i32, true;
        read_u32, write_u32, u32, false;
        read_i64, write_i64, i64, true;
        read_u64, write_u64, u64, false;
    }

    fn check_type(&self, col: usize, t: ColType) -> Result<()> {
        self.check_col(col)?;
        if self.cols[col].col_type != t {
            return Err(Error::new(DbErr::DataMismatch));
        }
        Ok(())
    }

    /// `ib_tuple_read_float`. `DB_DATA_MISMATCH` unless the column is
    /// FLOAT; `Ok(None)` is SQL NULL.
    pub fn read_float(&self, col: usize) -> Result<Option<f32>> {
        self.check_type(col, ColType::Float)?;
        Ok(self.fields[col]
            .get()
            .map(|v| f32::from_le_bytes(v[..4].try_into().expect("4 bytes"))))
    }

    /// `ib_tuple_read_double`. `DB_DATA_MISMATCH` unless the column is
    /// DOUBLE; `Ok(None)` is SQL NULL.
    pub fn read_double(&self, col: usize) -> Result<Option<f64>> {
        self.check_type(col, ColType::Double)?;
        Ok(self.fields[col]
            .get()
            .map(|v| f64::from_le_bytes(v[..8].try_into().expect("8 bytes"))))
    }

    /// `ib_tuple_write_float`. `DB_DATA_MISMATCH` unless the column is
    /// FLOAT.
    pub fn write_float(&mut self, col: usize, val: f32) -> Result<()> {
        self.check_type(col, ColType::Float)?;
        self.col_set_value(col, Some(&val.to_ne_bytes()))
    }

    /// `ib_tuple_write_double`. `DB_DATA_MISMATCH` unless the column is
    /// DOUBLE.
    pub fn write_double(&mut self, col: usize, val: f64) -> Result<()> {
        self.check_type(col, ColType::Double)?;
        self.col_set_value(col, Some(&val.to_ne_bytes()))
    }

    /// `ib_tuple_clear`: resets every field to SQL NULL. In C this returns
    /// a new handle; here the tuple is reset in place.
    pub fn clear(&mut self) {
        self.fields.iter_mut().for_each(|f| f.set(None));
    }

    /// `ib_tuple_copy`: deep copy of `src` into `self`.
    /// `DB_DATA_MISMATCH` if the kind or the index differs.
    pub fn copy_from(&mut self, src: &Tuple) -> Result<()> {
        if self.kind != src.kind || self.first_index_id != src.first_index_id {
            return Err(Error::new(DbErr::DataMismatch));
        }
        self.fields.clone_from(&src.fields);
        Ok(())
    }

    /// `ib_tuple_get_n_user_cols`: user columns for a row tuple, user
    /// ordering fields for a key tuple.
    pub fn n_user_cols(&self) -> usize {
        self.n_user_cols
    }

    /// `ib_tuple_get_n_cols`: all fields, including system columns.
    pub fn n_cols(&self) -> usize {
        self.fields.len()
    }
}
