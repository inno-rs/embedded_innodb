//! Version, error strings, logging, the client compare hook, status
//! variables, database and table calls that take no transaction, and the
//! internal-SQL stubs.

use std::{
    cmp::Ordering,
    ffi::{CString, c_char, c_int},
    sync::OnceLock,
};

use innodb::api::{ColMeta, DbErr, IndexId, TableId};

use crate::{
    state::{block_on, cstr, engine, err_guard, guard, out, set_logger},
    types::*,
};

/// `ib_api_version`: `(3 << 32) | (0 << 16) | 0`.
#[unsafe(no_mangle)]
pub extern "C" fn ib_api_version() -> u64 {
    innodb::api::api_version()
}

/// `ib_strerror`: a static message; `"Unknown error"` for unknown codes.
#[unsafe(no_mangle)]
pub extern "C" fn ib_strerror(db_errno: ib_err_t) -> *const c_char {
    static MESSAGES: OnceLock<Vec<(i32, CString)>> = OnceLock::new();
    let all = MESSAGES.get_or_init(|| {
        DbErr::ALL
            .iter()
            .map(|e| (e.as_i32(), CString::new(e.message()).expect("no NUL")))
            .collect()
    });
    all.iter()
        .find(|(c, _)| *c == db_errno)
        .map_or(c"Unknown error".as_ptr(), |(_, m)| m.as_ptr())
}

/// `ib_logger_set`. A NULL logger discards messages (1.0.6 would crash).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_logger_set(
    ib_msg_log: ib_msg_log_t,
    ib_msg_stream: ib_msg_stream_t,
) {
    guard("ib_logger_set", (), || set_logger(ib_msg_log, ib_msg_stream));
}

/// `ib_default_compare` of 1.0.6: `memcmp` on the common prefix, then
/// the shorter value sorts first.
unsafe extern "C" fn default_compare_c(
    _col_meta: *const ib_col_meta_t,
    p1: *const ib_byte_t,
    p1_len: ib_ulint_t,
    p2: *const ib_byte_t,
    p2_len: ib_ulint_t,
) -> c_int {
    // SAFETY: the caller passes valid buffers of the given lengths.
    let (a, b) = unsafe { (bytes(p1, p1_len), bytes(p2, p2_len)) };
    match a.cmp(b) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// # Safety
///
/// `p` is valid for `len` bytes, or `len` is 0.
unsafe fn bytes<'a>(p: *const u8, len: ib_ulint_t) -> &'a [u8] {
    if len == 0 || p.is_null() {
        &[]
    } else {
        // SAFETY: as documented.
        unsafe { std::slice::from_raw_parts(p, len as usize) }
    }
}

/// `ib_client_compare`: the current client comparison function (a global
/// variable in 1.0.6 too). Set it with `ib_set_client_compare`.
#[unsafe(no_mangle)]
pub static mut ib_client_compare: ib_client_cmp_t = Some(default_compare_c);

/// `ib_set_client_compare`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_set_client_compare(
    client_cmp_func: ib_client_cmp_t,
) {
    guard("ib_set_client_compare", (), || {
        // SAFETY: a plain store; C programs may write the variable too.
        unsafe {
            (&raw mut ib_client_compare).write_volatile(client_cmp_func)
        };
    });
}

/// Converts column metadata to the C struct.
pub(crate) fn col_meta_c(m: &ColMeta) -> ib_col_meta_t {
    ib_col_meta_t {
        type_: m.col_type.as_u32(),
        attr: m.attr.bits(),
        type_len: m.type_len,
        client_type: m.client_type,
        charset: std::ptr::null_mut(),
    }
}

/// The comparison installed in a started engine: calls the current
/// `ib_client_compare`.
pub(crate) fn compare_trampoline(m: &ColMeta, a: &[u8], b: &[u8]) -> Ordering {
    // SAFETY: a plain load of the global.
    let f = unsafe { (&raw const ib_client_compare).read_volatile() };
    let Some(f) = f else { return a.cmp(b) };
    let meta = col_meta_c(m);
    // SAFETY: calling the user's comparison with valid buffers.
    let r = unsafe {
        f(
            &meta,
            a.as_ptr(),
            a.len() as ib_ulint_t,
            b.as_ptr(),
            b.len() as ib_ulint_t,
        )
    };
    r.cmp(&0)
}

/// `ib_status_get_i64`. `DB_NOT_FOUND` for an unknown name.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_status_get_i64(
    name: *const c_char,
    dst: *mut i64,
) -> ib_err_t {
    err_guard("ib_status_get_i64", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        // SAFETY: out-pointer argument.
        let dst = unsafe { out(dst, "dst") }?;
        *dst = engine().status_get_i64(name)?;
        Ok(())
    })
}

/// `ib_database_create`: `IB_TRUE` on success. A name with a path
/// separator is `IB_FALSE`, as in 1.0.6.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_database_create(
    dbname: *const c_char,
) -> ib_bool_t {
    let r = err_guard("ib_database_create", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(dbname, "dbname") }?;
        block_on(engine().database_create(name))?
    });
    if r == DbErr::Success.as_i32() { IB_TRUE } else { IB_FALSE }
}

/// `ib_database_drop`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_database_drop(dbname: *const c_char) -> ib_err_t {
    err_guard("ib_database_drop", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(dbname, "dbname") }?;
        block_on(engine().database_drop(name))?
    })
}

/// `ib_table_truncate`: `*table_id` is the new id, 0 if the truncation
/// fails, and as in 1.0.6 left unchanged if there is no such table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_truncate(
    table_name: *const c_char,
    table_id: *mut ib_id_t,
) -> ib_err_t {
    err_guard("ib_table_truncate", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(table_name, "table_name") }?;
        // SAFETY: out-pointer argument.
        let table_id = unsafe { out(table_id, "table_id") }?;
        match block_on(engine().table_truncate(name))? {
            Ok(id) => *table_id = id.0,
            Err(e) if e.code() == DbErr::TableNotFound => return Err(e),
            Err(e) => {
                *table_id = 0;
                return Err(e);
            }
        }
        Ok(())
    })
}

/// `ib_table_get_id`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_get_id(
    table_name: *const c_char,
    table_id: *mut ib_id_t,
) -> ib_err_t {
    err_guard("ib_table_get_id", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(table_name, "table_name") }?;
        // SAFETY: out-pointer argument.
        let table_id = unsafe { out(table_id, "table_id") }?;
        // 1.0.6 zeroes the id first.
        *table_id = 0;
        let TableId(id) = block_on(engine().table_get_id(name))??;
        *table_id = id;
        Ok(())
    })
}

/// `ib_index_get_id`: the packed id `(table id << 32) | index id`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_index_get_id(
    table_name: *const c_char,
    index_name: *const c_char,
    index_id: *mut ib_id_t,
) -> ib_err_t {
    err_guard("ib_index_get_id", || {
        // SAFETY: C string arguments.
        let table = unsafe { cstr(table_name, "table_name") }?;
        // SAFETY: as above.
        let index = unsafe { cstr(index_name, "index_name") }?;
        // SAFETY: out-pointer argument.
        let index_id = unsafe { out(index_id, "index_id") }?;
        // 1.0.6 zeroes the id first.
        *index_id = 0;
        let IndexId(id) = block_on(engine().index_get_id(table, index))??;
        *index_id = id;
        Ok(())
    })
}

/// Non-variadic half of `ib_exec_sql` / `ib_exec_ddl_sql`, called by the
/// C shim. The internal SQL parser is not ported: `DB_UNSUPPORTED`. Not
/// part of the public API.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn innodb_capi_exec_sql(
    sql: *const c_char,
    _n_args: ib_ulint_t,
    ddl: c_int,
) -> ib_err_t {
    err_guard("ib_exec_sql", || {
        // SAFETY: C string argument.
        let sql = unsafe { cstr(sql, "sql") }?;
        let e = engine();
        if ddl != 0 {
            block_on(e.exec_ddl_sql(sql))?
        } else {
            block_on(e.exec_sql(sql))?
        }
    })
}
