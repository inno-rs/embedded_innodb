//! Tuples and columns: `ib_tuple_*` and `ib_col_*`.

use std::ffi::{c_int, c_void};

use innodb::api::{DbErr, Result, Tuple};

use crate::{
    misc::col_meta_c,
    state::{err_guard, guard, handle, invalid, out},
    types::*,
};

/// A column number argument.
fn col(i: ib_ulint_t) -> usize {
    usize::try_from(i).unwrap_or(usize::MAX)
}

/// A signed column number argument (`ib_tuple_write_*`).
fn col_int(i: c_int) -> Result<usize> {
    usize::try_from(i).map_err(|_| invalid("negative column number"))
}

/// Runs `f` on a tuple handle.
fn with_tuple(
    func: &str,
    ib_tpl: ib_tpl_t,
    f: impl FnOnce(&mut Tuple) -> Result<()>,
) -> ib_err_t {
    err_guard(func, || {
        // SAFETY: handle argument.
        let t = unsafe { handle(ib_tpl, "ib_tpl") }?;
        f(&mut t.tpl)
    })
}

/// Runs `f` on a tuple handle and returns its value; `fail` on any error
/// (NULL handle, column out of range, panic).
fn tuple_value<R: Copy>(
    func: &str,
    ib_tpl: ib_tpl_t,
    fail: R,
    f: impl FnOnce(&mut Tuple) -> Result<R>,
) -> R {
    let mut r = fail;
    with_tuple(func, ib_tpl, |t| {
        r = f(t)?;
        Ok(())
    });
    r
}

/// The value of column `i`, in a few instructions: this can neither fail nor
/// panic. `None`: no tuple or no such column. Then the caller goes the ordinary
/// way, which says what is wrong.
///
/// # Safety
///
/// `ib_tpl` is NULL or a live tuple handle.
#[inline]
unsafe fn value<'a>(
    ib_tpl: ib_tpl_t,
    i: ib_ulint_t,
) -> Option<Option<&'a [u8]>> {
    // SAFETY: as documented.
    unsafe { ib_tpl.as_ref() }?.tpl.try_col_get_value(col(i))
}

/// The ordinary way after [`value`] or the like has failed. In a function of its
/// own, so that the short way needn't save the registers that only this uses.
#[cold]
#[inline(never)]
fn ordinary<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// `ib_col_set_value`: `len == IB_SQL_NULL` sets SQL NULL. Integers are
/// in host byte order and must be exactly the column length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_col_set_value(
    ib_tpl: ib_tpl_t,
    col_no: ib_ulint_t,
    src: *const c_void,
    len: ib_ulint_t,
) -> ib_err_t {
    // It may be the value of another column of the same tuple.
    let mut short = [0; Tuple::SHORT_MAX];
    let short = match short.get_mut(..len as usize) {
        Some(to) if !src.is_null() => {
            // SAFETY: `src` is valid for `len` bytes.
            unsafe {
                src.cast::<u8>()
                    .copy_to_nonoverlapping(to.as_mut_ptr(), to.len());
            }
            Some(&*to)
        }
        _ => None,
    };
    with_tuple("ib_col_set_value", ib_tpl, |t| {
        let v = if len == IB_SQL_NULL {
            None
        } else if short.is_some() {
            short
        } else if len == 0 {
            Some(&[][..])
        } else if src.is_null() {
            return Err(invalid("src is NULL"));
        } else {
            // SAFETY: `src` is valid for `len` bytes.
            Some(unsafe {
                std::slice::from_raw_parts(src.cast::<u8>(), len as usize)
            })
        };
        t.col_set_value(col(col_no), v)
    })
}

/// `ib_col_get_len`: the stored length, `IB_SQL_NULL` for SQL NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_col_get_len(
    ib_tpl: ib_tpl_t,
    i: ib_ulint_t,
) -> ib_ulint_t {
    // SAFETY: handle argument.
    if let Some(v) = unsafe { value(ib_tpl, i) } {
        return v.map_or(IB_SQL_NULL, |v| v.len() as ib_ulint_t);
    }
    ordinary(|| {
        tuple_value("ib_col_get_len", ib_tpl, IB_SQL_NULL, |t| {
            Ok(t.col_get_len(col(i))?.map_or(IB_SQL_NULL, |n| n as ib_ulint_t))
        })
    })
}

/// `ib_col_copy_value`: copies up to `len` bytes (integers converted to
/// host order) and returns the number copied, `IB_SQL_NULL` for SQL
/// NULL. An integer read into a buffer of the wrong size copies nothing
/// and returns 0 (1.0.6 asserts).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_col_copy_value(
    ib_tpl: ib_tpl_t,
    i: ib_ulint_t,
    dst: *mut c_void,
    len: ib_ulint_t,
) -> ib_ulint_t {
    tuple_value("ib_col_copy_value", ib_tpl, 0, |t| {
        let buf: &mut [u8] = if len == 0 {
            &mut []
        } else if dst.is_null() {
            return Err(invalid("dst is NULL"));
        } else {
            // SAFETY: `dst` is valid for `len` bytes.
            unsafe {
                std::slice::from_raw_parts_mut(dst.cast::<u8>(), len as usize)
            }
        };
        match t.col_copy_value(col(i), buf) {
            Ok(n) => Ok(n.map_or(IB_SQL_NULL, |n| n as ib_ulint_t)),
            Err(e) if e.code() == DbErr::DataMismatch => Ok(0),
            Err(e) => Err(e),
        }
    })
}

/// `ib_col_get_value`: a pointer to the stored bytes (InnoDB format),
/// NULL for SQL NULL. Valid until the column is changed or the tuple is
/// cleared or deleted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_col_get_value(
    ib_tpl: ib_tpl_t,
    i: ib_ulint_t,
) -> *const c_void {
    // SAFETY: handle argument.
    if let Some(v) = unsafe { value(ib_tpl, i) } {
        return v.map_or(std::ptr::null(), |v| v.as_ptr().cast());
    }
    ordinary(|| {
        tuple_value("ib_col_get_value", ib_tpl, std::ptr::null(), |t| {
            Ok(t.col_get_value(col(i))?
                .map_or(std::ptr::null(), |v| v.as_ptr().cast::<c_void>()))
        })
    })
}

/// `ib_col_get_meta`: fills `*ib_col_meta` and returns the data length
/// (`IB_SQL_NULL` for SQL NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_col_get_meta(
    ib_tpl: ib_tpl_t,
    i: ib_ulint_t,
    ib_col_meta: *mut ib_col_meta_t,
) -> ib_ulint_t {
    tuple_value("ib_col_get_meta", ib_tpl, IB_SQL_NULL, |t| {
        // SAFETY: out-pointer argument.
        let m = unsafe { out(ib_col_meta, "ib_col_meta") }?;
        let (meta, len) = t.col_get_meta_len(col(i))?;
        *m = col_meta_c(&meta);
        Ok(len.map_or(IB_SQL_NULL, |n| n as ib_ulint_t))
    })
}

macro_rules! read_fns {
    ($($cname:ident, $rust:ident, $try:ident, $t:ty;)+) => {$(
        #[doc = concat!("`", stringify!($cname), "`: SQL NULL leaves `*ival` unchanged. ",
            "`DB_DATA_MISMATCH` if the column type does not match.")]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $cname(
            ib_tpl: ib_tpl_t,
            i: ib_ulint_t,
            ival: *mut $t,
        ) -> ib_err_t {
            // As in [`value`].
            // SAFETY: a handle and an out-pointer argument.
            if let Some(t) = unsafe { ib_tpl.as_ref() }
                && let Some(to) = unsafe { ival.as_mut() }
                && let Some(v) = t.tpl.$try(col(i))
            {
                if let Some(v) = v {
                    *to = v;
                }
                return DbErr::Success.as_i32();
            }
            ordinary(|| with_tuple(stringify!($cname), ib_tpl, |t| {
                // SAFETY: out-pointer argument.
                let ival = unsafe { out(ival, "ival") }?;
                if let Some(v) = t.$rust(col(i))? {
                    *ival = v;
                }
                Ok(())
            }))
        }
    )+};
}

read_fns! {
    ib_tuple_read_i8, read_i8, try_read_i8, i8;
    ib_tuple_read_u8, read_u8, try_read_u8, u8;
    ib_tuple_read_i16, read_i16, try_read_i16, i16;
    ib_tuple_read_u16, read_u16, try_read_u16, u16;
    ib_tuple_read_i32, read_i32, try_read_i32, i32;
    ib_tuple_read_u32, read_u32, try_read_u32, u32;
    ib_tuple_read_i64, read_i64, try_read_i64, i64;
    ib_tuple_read_u64, read_u64, try_read_u64, u64;
    ib_tuple_read_float, read_float, try_read_float, f32;
    ib_tuple_read_double, read_double, try_read_double, f64;
}

macro_rules! write_fns {
    ($($cname:ident, $rust:ident, $try:ident, $t:ty;)+) => {$(
        #[doc = concat!("`", stringify!($cname), "`. `DB_DATA_MISMATCH` if the ",
            "column type does not match.")]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $cname(
            ib_tpl: ib_tpl_t,
            col_no: c_int,
            val: $t,
        ) -> ib_err_t {
            // As in [`value`]. A negative number is no column.
            // SAFETY: handle argument.
            if let Some(t) = unsafe { ib_tpl.as_mut() }
                && t.tpl.$try(col_no as usize, val)
            {
                return DbErr::Success.as_i32();
            }
            ordinary(|| with_tuple(stringify!($cname), ib_tpl, |t| t.$rust(col_int(col_no)?, val)))
        }
    )+};
}

write_fns! {
    ib_tuple_write_i8, write_i8, try_write_i8, i8;
    ib_tuple_write_i16, write_i16, try_write_i16, i16;
    ib_tuple_write_i32, write_i32, try_write_i32, i32;
    ib_tuple_write_i64, write_i64, try_write_i64, i64;
    ib_tuple_write_u8, write_u8, try_write_u8, u8;
    ib_tuple_write_u16, write_u16, try_write_u16, u16;
    ib_tuple_write_u32, write_u32, try_write_u32, u32;
    ib_tuple_write_u64, write_u64, try_write_u64, u64;
    ib_tuple_write_float, write_float, try_write_float, f32;
    ib_tuple_write_double, write_double, try_write_double, f64;
}

/// `ib_tuple_clear`: sets every column to SQL NULL and returns the handle
/// to use from now on (the same one here; 1.0.6 may return another).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_tuple_clear(ib_tpl: ib_tpl_t) -> ib_tpl_t {
    let r = with_tuple("ib_tuple_clear", ib_tpl, |t| {
        t.clear();
        Ok(())
    });
    if r == DbErr::Success.as_i32() { ib_tpl } else { std::ptr::null_mut() }
}

/// `ib_tuple_copy`: deep copy. `DB_DATA_MISMATCH` if the tuples are of
/// different kinds or indexes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_tuple_copy(
    ib_dst_tpl: ib_tpl_t,
    ib_src_tpl: ib_tpl_t,
) -> ib_err_t {
    err_guard("ib_tuple_copy", || {
        if ib_dst_tpl == ib_src_tpl {
            return if ib_dst_tpl.is_null() {
                Err(invalid("ib_dst_tpl is NULL"))
            } else {
                Ok(())
            };
        }
        // SAFETY: distinct live handles.
        let src = unsafe { ib_src_tpl.as_ref() }
            .ok_or_else(|| invalid("ib_src_tpl is NULL"))?;
        // SAFETY: as above.
        let dst = unsafe { handle(ib_dst_tpl, "ib_dst_tpl") }?;
        dst.tpl.copy_from(&src.tpl)
    })
}

/// `ib_tuple_get_n_user_cols`. 0 for NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_tuple_get_n_user_cols(
    ib_tpl: ib_tpl_t,
) -> ib_ulint_t {
    tuple_value("ib_tuple_get_n_user_cols", ib_tpl, 0, |t| {
        Ok(t.n_user_cols() as ib_ulint_t)
    })
}

/// `ib_tuple_get_n_cols`. 0 for NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_tuple_get_n_cols(ib_tpl: ib_tpl_t) -> ib_ulint_t {
    tuple_value("ib_tuple_get_n_cols", ib_tpl, 0, |t| {
        Ok(t.n_cols() as ib_ulint_t)
    })
}

/// `ib_tuple_delete`: frees the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_tuple_delete(ib_tpl: ib_tpl_t) {
    guard("ib_tuple_delete", (), || {
        if !ib_tpl.is_null() {
            // SAFETY: a live handle the caller gives up.
            drop(unsafe { Box::from_raw(ib_tpl) });
        }
    });
}
