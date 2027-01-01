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

/// The value of a column. A short one is in the field itself, so that a
/// program that makes a tuple for each row needs no memory of its own for each
/// number. The buffer of a longer one stays for the next value, or a program
/// that reads row after row into the same tuple would allocate and free one
/// for each column. 1.0.6 has a heap for the whole tuple.
///
/// [`Tuple::col_get_value`] gives out a pointer in C, which is valid until this
/// column changes. So the fields of a tuple stay where they are.
#[derive(Debug)]
struct Field {
    /// SQL NULL: `buf` means nothing, and can still have the value before.
    is_null: bool,
    /// The length of a value in [`Buf::Short`].
    short_len: u8,
    /// In InnoDB column format.
    buf: Buf,
}

#[derive(Debug)]
enum Buf {
    Short([u8; Tuple::SHORT_MAX]),
    Long(Vec<u8>),
}

// Not more than with a `Vec` for each value.
const _: () = assert!(size_of::<Field>() == 32);

impl Field {
    fn null() -> Self {
        Field {
            is_null: true,
            short_len: 0,
            buf: Buf::Short([0; Tuple::SHORT_MAX]),
        }
    }

    #[inline]
    fn get(&self) -> Option<&[u8]> {
        if self.is_null {
            return None;
        }
        match &self.buf {
            // It is never longer than the array.
            Buf::Short(b) => b.get(..usize::from(self.short_len)),
            Buf::Long(b) => Some(b),
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        match &mut self.buf {
            Buf::Short(b) => &mut b[..usize::from(self.short_len)],
            Buf::Long(b) => b,
        }
    }

    /// [`Self::set`] for a value that isn't in the buffer of the column.
    #[inline]
    fn set_from_record(&mut self, v: Option<&[u8]>) {
        // The next value of a column of a fixed length.
        if let Some(v) = v {
            let to = self.bytes_mut();
            if to.len() == v.len() {
                copy(to, v);
                self.is_null = false;
                return;
            }
        }
        self.set(v);
    }

    fn set(&mut self, v: Option<&[u8]>) {
        self.is_null = v.is_none();
        let v = v.unwrap_or_default();
        if let Buf::Long(b) = &mut self.buf
            // In C, a column can be set to a part of its own value.
            && !b.as_ptr_range().contains(&v.as_ptr())
            && b.capacity() <= KEPT_MAX.max(2 * v.len())
        {
            b.clear();
            b.extend_from_slice(v);
        } else {
            self.set_new(v);
        }
    }

    /// SQL NULL, until the program or a record gives the column a value. The
    /// one before stays where it is, because the next one is often as long, and
    /// [`Self::set_from_record`] then only has to copy it. A large buffer is
    /// freed.
    #[inline]
    fn clear(&mut self) {
        self.is_null = true;
        if let Buf::Long(b) = &self.buf
            && b.capacity() > KEPT_MAX
        {
            self.set_new(&[]);
        }
    }

    /// [`Self::set`] for the bytes of a number.
    #[inline]
    fn set_number<const N: usize>(&mut self, v: [u8; N]) {
        self.is_null = false;
        if let Buf::Short(b) = &mut self.buf
            && let Some(to) = b.first_chunk_mut()
        {
            *to = v;
            self.short_len = N as u8;
        } else {
            self.set_new(&v);
        }
    }

    /// Stores `v`, and frees the buffer of the value before.
    fn set_new(&mut self, v: &[u8]) {
        self.buf = if v.len() <= Tuple::SHORT_MAX {
            let mut b = [0; Tuple::SHORT_MAX];
            match (b.first_chunk_mut::<4>(), v.as_array::<4>()) {
                (Some(to), Some(v)) => *to = *v,
                _ => b[..v.len()].copy_from_slice(v),
            }
            self.short_len = v.len() as u8;
            Buf::Short(b)
        } else {
            Buf::Long(v.to_vec())
        };
    }

    /// Pads the value with spaces to `len` bytes.
    fn pad(&mut self, len: usize) {
        let old = self.bytes_mut().len();
        match &mut self.buf {
            _ if len <= old => {}
            Buf::Short(b) if len <= b.len() => {
                b[old..len].fill(b' ');
                self.short_len = len as u8;
            }
            Buf::Short(b) => {
                let mut long = Vec::with_capacity(len);
                long.extend_from_slice(&b[..old]);
                long.resize(len, b' ');
                self.buf = Buf::Long(long);
            }
            Buf::Long(b) => b.resize(len, b' '),
        }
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

/// Copies `v` into `to`, which is as long. For an integer or a system column
/// this needs no call of `memcpy`: the first and the last four bytes are all.
#[inline(always)]
fn copy(to: &mut [u8], v: &[u8]) {
    let (first, last) = (v.first_chunk::<4>(), v.last_chunk::<4>());
    if v.len() <= 8
        && let (Some(first), Some(last)) = (first, last)
        && let Some(to_first) = to.first_chunk_mut()
    {
        *to_first = *first;
        if let Some(to_last) = to.last_chunk_mut() {
            *to_last = *last;
        }
    } else {
        to.copy_from_slice(v);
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
    ($( $read:ident, $try_read:ident, $write:ident, $try_write:ident, $t:ty, $signed:expr; )+) => {
        $(
            #[doc = concat!("[`Self::", stringify!($read), "`], with `None` for an error.")]
            #[doc(hidden)]
            #[inline]
            pub fn $try_read(&self, col: usize) -> Option<Option<$t>> {
                const N: usize = std::mem::size_of::<$t>();
                let (m, f) = (self.cols.get(col)?, self.fields.get(col)?);
                let unsigned = m.attr.contains(ColAttr::UNSIGNED);
                if m.col_type != ColType::Int
                    || m.type_len as usize != N
                    || ($signed && unsigned)
                {
                    return None;
                }
                let Some(v) = f.get() else { return Some(None) };
                let mut be = *v.first_chunk::<N>()?;
                if unsigned {
                    be[0] ^= 0x80;
                }
                Some(Some(<$t>::from_be_bytes(be)))
            }

            #[doc = concat!(
                "`ib_tuple_", stringify!($read), "`: reads an `", stringify!($t),
                "` column. `Ok(None)` is SQL NULL (1.0.6 leaves the output ",
                "unchanged and returns `DB_SUCCESS`). `DB_DATA_MISMATCH` if ",
                "the column is not an INT of this width, or is UNSIGNED and ",
                "a signed read is requested."
            )]
            pub fn $read(&self, col: usize) -> Result<Option<$t>> {
                self.$try_read(col).ok_or_else(|| self.type_error(col))
            }

            #[doc = concat!(
                "`ib_tuple_", stringify!($write), "`: writes an `",
                stringify!($t), "` through `ib_col_set_value`. ",
                "`DB_DATA_MISMATCH` unless the column is an INT of this width."
            )]
            pub fn $write(&mut self, col: usize, val: $t) -> Result<()> {
                if self.$try_write(col, val) {
                    return Ok(());
                }
                self.col_set_value(col, Some(&val.to_ne_bytes()))
            }

            #[doc = concat!("[`Self::", stringify!($write), "`] if the column is ",
                "an INT of this width. If not, nothing has changed, and it ",
                "returns `false`.")]
            #[doc(hidden)]
            #[inline]
            pub fn $try_write(&mut self, col: usize, val: $t) -> bool {
                let mut be = val.to_be_bytes();
                let (Some(m), Some(f)) =
                    (self.cols.get(col), self.fields.get_mut(col))
                else {
                    return false;
                };
                if m.col_type != ColType::Int || m.type_len as usize != be.len() {
                    return false;
                }
                // As in `col_set_value`.
                if m.attr.contains(ColAttr::UNSIGNED) {
                    be[0] ^= 0x80;
                }
                f.set_number(be);
                true
            }
        )+
    };
}

impl Tuple {
    /// A value of up to so many bytes is in the tuple itself. A caller with
    /// raw pointers has to copy such a value before it borrows the tuple to
    /// change it: it may be the value of another column.
    pub const SHORT_MAX: usize = 16;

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

    /// The same, unless the tuple doesn't have the column.
    #[inline(always)]
    pub(crate) fn set_raw_if_any<E>(
        &mut self,
        col: usize,
        v: std::result::Result<Option<&[u8]>, E>,
    ) -> std::result::Result<(), E> {
        if let Some(f) = self.fields.get_mut(col) {
            f.set_from_record(v?);
        }
        Ok(())
    }

    /// The same for a value of its own.
    pub(crate) fn set_raw_owned(&mut self, col: usize, bytes: Vec<u8>) {
        self.fields[col] =
            Field { is_null: false, short_len: 0, buf: Buf::Long(bytes) };
    }

    #[cfg(test)]
    pub(crate) fn buffer_size(&self, col: usize) -> usize {
        match &self.fields[col].buf {
            Buf::Short(_) => 0,
            Buf::Long(b) => b.capacity(),
        }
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

    /// Why column `col` doesn't have the type that the caller wants.
    #[cold]
    fn type_error(&self, col: usize) -> Error {
        let no_col = self.check_col(col).err();
        no_col.unwrap_or_else(|| Error::new(DbErr::DataMismatch))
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
                    field.bytes_mut().reverse();
                }
                if m.attr.contains(ColAttr::UNSIGNED) {
                    field.bytes_mut()[0] ^= 0x80;
                }
            }
            ColType::Float | ColType::Double => {
                let want = if m.col_type == ColType::Float { 4 } else { 8 };
                if len != want {
                    return Err(Error::new(DbErr::DataMismatch));
                }
                field.set(Some(src));
                if cfg!(target_endian = "big") {
                    field.bytes_mut().reverse();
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
                field.pad(type_len);
            }
            _ => field.set(Some(src)),
        }
        Ok(())
    }

    /// `ib_col_get_len`: stored length, `None` for SQL NULL
    /// (`IB_SQL_NULL`).
    pub fn col_get_len(&self, col: usize) -> Result<Option<usize>> {
        Ok(self.col_get_value(col)?.map(<[u8]>::len))
    }

    /// `ib_col_get_value`: the stored bytes (InnoDB format for numbers),
    /// `None` for SQL NULL.
    pub fn col_get_value(&self, col: usize) -> Result<Option<&[u8]>> {
        self.try_col_get_value(col).ok_or_else(|| self.type_error(col))
    }

    /// [`Self::col_get_value`], with `None` if there is no such column.
    #[doc(hidden)]
    #[inline]
    pub fn try_col_get_value(&self, col: usize) -> Option<Option<&[u8]>> {
        self.fields.get(col).map(Field::get)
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
        read_i8, try_read_i8, write_i8, try_write_i8, i8, true;
        read_u8, try_read_u8, write_u8, try_write_u8, u8, false;
        read_i16, try_read_i16, write_i16, try_write_i16, i16, true;
        read_u16, try_read_u16, write_u16, try_write_u16, u16, false;
        read_i32, try_read_i32, write_i32, try_write_i32, i32, true;
        read_u32, try_read_u32, write_u32, try_write_u32, u32, false;
        read_i64, try_read_i64, write_i64, try_write_i64, i64, true;
        read_u64, try_read_u64, write_u64, try_write_u64, u64, false;
    }

    /// `ib_tuple_read_float`. `DB_DATA_MISMATCH` unless the column is
    /// FLOAT; `Ok(None)` is SQL NULL.
    pub fn read_float(&self, col: usize) -> Result<Option<f32>> {
        self.try_read_float(col).ok_or_else(|| self.type_error(col))
    }

    /// [`Self::read_float`], with `None` for an error.
    #[doc(hidden)]
    #[inline]
    pub fn try_read_float(&self, col: usize) -> Option<Option<f32>> {
        let v = self.try_read_bytes(col, ColType::Float)?;
        Some(v.map(f32::from_le_bytes))
    }

    /// The value of a column of type `t`, which has `N` bytes.
    #[inline]
    fn try_read_bytes<const N: usize>(
        &self,
        col: usize,
        t: ColType,
    ) -> Option<Option<[u8; N]>> {
        let (m, f) = (self.cols.get(col)?, self.fields.get(col)?);
        if m.col_type != t {
            return None;
        }
        match f.get() {
            Some(v) => Some(Some(*v.first_chunk()?)),
            None => Some(None),
        }
    }

    /// `ib_tuple_read_double`. `DB_DATA_MISMATCH` unless the column is
    /// DOUBLE; `Ok(None)` is SQL NULL.
    pub fn read_double(&self, col: usize) -> Result<Option<f64>> {
        self.try_read_double(col).ok_or_else(|| self.type_error(col))
    }

    /// [`Self::read_double`], with `None` for an error.
    #[doc(hidden)]
    #[inline]
    pub fn try_read_double(&self, col: usize) -> Option<Option<f64>> {
        let v = self.try_read_bytes(col, ColType::Double)?;
        Some(v.map(f64::from_le_bytes))
    }

    /// `ib_tuple_write_float`. `DB_DATA_MISMATCH` unless the column is
    /// FLOAT.
    pub fn write_float(&mut self, col: usize, val: f32) -> Result<()> {
        match self.try_write_float(col, val) {
            true => Ok(()),
            false => Err(self.type_error(col)),
        }
    }

    /// [`Self::write_float`], with `false` for an error.
    #[doc(hidden)]
    #[inline]
    pub fn try_write_float(&mut self, col: usize, val: f32) -> bool {
        self.try_write_bytes(col, ColType::Float, val.to_le_bytes())
    }

    /// `ib_tuple_write_double`. `DB_DATA_MISMATCH` unless the column is
    /// DOUBLE.
    pub fn write_double(&mut self, col: usize, val: f64) -> Result<()> {
        match self.try_write_double(col, val) {
            true => Ok(()),
            false => Err(self.type_error(col)),
        }
    }

    /// [`Self::write_double`], with `false` for an error.
    #[doc(hidden)]
    #[inline]
    pub fn try_write_double(&mut self, col: usize, val: f64) -> bool {
        self.try_write_bytes(col, ColType::Double, val.to_le_bytes())
    }

    /// Stores the value of a column of type `t`, which has `N` bytes.
    #[inline]
    fn try_write_bytes<const N: usize>(
        &mut self,
        col: usize,
        t: ColType,
        v: [u8; N],
    ) -> bool {
        match (self.cols.get(col), self.fields.get_mut(col)) {
            (Some(m), Some(f)) if m.col_type == t => {
                f.set_number(v);
                true
            }
            _ => false,
        }
    }

    /// `ib_tuple_clear`: resets every field to SQL NULL. In C this returns
    /// a new handle; here the tuple is reset in place.
    pub fn clear(&mut self) {
        self.fields.iter_mut().for_each(Field::clear);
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
