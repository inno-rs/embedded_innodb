//! Transactions (`ib_trx_*`), savepoints, the schema latch, table locks,
//! and the DDL and introspection calls that run in a user transaction.

use std::{
    ffi::{CString, c_char, c_int, c_void},
    ops::ControlFlow,
    sync::Arc,
};

use innodb::api::{
    ColAttr, ColType, DbErr, Error, IndexId, LckMode, SchemaVisitor,
    SchemaVisitorVersion, TableId, TblFmt, Trx, TrxLevel, TrxState,
};

use crate::{
    state::{
        CallbackFuture, ThreadRuntime, block_on, block_on_if_it_waits, c_enum,
        cstr, current, err_guard, guard, has_stack, invalid,
        needs_helper_thread,
    },
    types::*,
};

/// `ib_trx_begin`: a started transaction, or NULL on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_trx_begin(
    ib_trx_level: ib_trx_level_t,
) -> ib_trx_t {
    let mut trx = std::ptr::null_mut();
    err_guard("ib_trx_begin", || {
        let level: TrxLevel = c_enum(ib_trx_level)?;
        let (rt, engine) = current()?;
        let t = block_on_if_it_waits(&rt, engine.trx_begin(level))??;
        trx = into_handle(t, rt);
        Ok(())
    });
    trx
}

/// A new handle of a transaction.
pub(crate) fn into_handle(trx: Trx, rt: Arc<ThreadRuntime>) -> ib_trx_t {
    let trx = Arc::new(OwnTrx { trx, rt });
    Box::into_raw(Box::new(ib_trx_struct { trx }))
}

/// `ib_trx_start`: restarts a transaction in `IB_TRX_NOT_STARTED` state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_trx_start(
    ib_trx: ib_trx_t,
    ib_trx_level: ib_trx_level_t,
) -> ib_err_t {
    err_guard("ib_trx_start", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        let level: TrxLevel = c_enum(ib_trx_level)?;
        block_on(&trx.rt, trx.start(level))?
    })
}

/// `ib_trx_state`. NULL reports `IB_TRX_NOT_STARTED`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_trx_state(ib_trx: ib_trx_t) -> ib_trx_state_t {
    guard("ib_trx_state", TrxState::NotStarted.as_u32(), || {
        // SAFETY: NULL or a live handle.
        unsafe { trx_of(ib_trx) }
            .map_or(TrxState::NotStarted, |t| t.state())
            .as_u32()
    })
}

/// The transaction of a handle, or `None` for NULL. Unlike other handles, this
/// one may be used by several threads, and by a callback inside of a call that
/// uses it. Every call has the transaction itself until it returns, so that
/// [`take`] in another thread neither frees it nor ends it under the call.
///
/// A borrow would not be enough. No call may begin with the handle once
/// another one has begun to free it, but a call that runs already goes on, and
/// [`take`] can only wait for it because the call counts. Threads with
/// transactions of their own don't meet at this counter. The runtime and the
/// engine are borrowed from what is counted here: they live as long as the
/// transaction, also if `ib_shutdown` ends during the call.
///
/// # Safety
///
/// `p` is NULL or a live handle. No other thread has begun to free it.
pub(crate) unsafe fn trx_of(p: ib_trx_t) -> Option<Arc<OwnTrx>> {
    // SAFETY: as documented.
    unsafe { p.as_ref() }.map(|t| t.trx.clone())
}

/// [`trx_of`]. NULL is `DB_INVALID_INPUT`.
///
/// # Safety
///
/// As for [`trx_of`].
pub(crate) unsafe fn trx_handle(
    p: ib_trx_t,
    what: &str,
) -> Result<Arc<OwnTrx>, Error> {
    // SAFETY: as documented.
    unsafe { trx_of(p) }.ok_or_else(|| invalid(&format!("{what} is NULL")))
}

/// Frees a transaction handle, and returns the transaction for its last call.
/// This waits for a statement that runs in another thread. Cursors and index
/// schemas that still have it get errors from now on.
///
/// # Safety
///
/// `p` is NULL or a live handle, not used afterwards.
pub(crate) unsafe fn take(p: ib_trx_t) -> Result<OwnTrx, Error> {
    if p.is_null() {
        return Err(invalid("ib_trx is NULL"));
    }
    // SAFETY: as documented.
    let t = unsafe { Box::from_raw(p) };
    match Arc::try_unwrap(t.trx) {
        Ok(t) => Ok(t),
        Err(t) => {
            let trx = block_on(&t.rt, t.hand_over())?;
            Ok(OwnTrx { trx, rt: t.rt.clone() })
        }
    }
}

/// `ib_trx_release`: frees the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_trx_release(ib_trx: ib_trx_t) -> ib_err_t {
    err_guard("ib_trx_release", || {
        // SAFETY: the caller gives up the handle.
        let t = unsafe { take(ib_trx) }?;
        block_on(&t.rt, t.trx.release())?
    })
}

/// The last call of a transaction that has only read is one of the most
/// frequent. Most others have nothing to wait for but the log, and only that
/// needs the runtime.
pub(crate) fn commit(t: OwnTrx) -> Result<Option<u64>, Error> {
    let OwnTrx { mut trx, rt } = t;
    if trx.has_only_read() {
        return block_on_if_it_waits(&rt, trx.commit_with_lsn())?;
    }
    // Once the commit has begun, its log write must not fail for want of a
    // thread: the error would say that it was rolled back.
    if has_stack()
        && !needs_helper_thread()
        && let Some(r) = trx.commit_now(|write| block_on(&rt, write))
    {
        return r;
    }
    block_on(&rt, trx.commit_with_lsn())?
}

/// `ib_trx_commit`: commits and frees the handle (whatever the result).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_trx_commit(ib_trx: ib_trx_t) -> ib_err_t {
    err_guard("ib_trx_commit", || {
        // SAFETY: the caller gives up the handle.
        let t = unsafe { take(ib_trx) }?;
        commit(t)?;
        Ok(())
    })
}

/// `ib_trx_rollback`: rolls back and frees the handle (whatever the
/// result).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_trx_rollback(ib_trx: ib_trx_t) -> ib_err_t {
    err_guard("ib_trx_rollback", || {
        // SAFETY: the caller gives up the handle.
        let t = unsafe { take(ib_trx) }?;
        block_on(&t.rt, t.trx.rollback())?
    })
}

/// Savepoint name bytes.
///
/// # Safety
///
/// `name` is valid for `len` bytes (or NULL with `len == 0`).
unsafe fn name_bytes<'a>(name: *const c_void, len: ib_ulint_t) -> &'a [u8] {
    if name.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: as documented.
        unsafe { std::slice::from_raw_parts(name.cast(), len as usize) }
    }
}

/// `ib_savepoint_take`. Returns nothing in 1.0.6; failures are logged.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_savepoint_take(
    ib_trx: ib_trx_t,
    name: *const c_void,
    name_len: ib_ulint_t,
) {
    let r = err_guard("ib_savepoint_take", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        // SAFETY: name buffer argument.
        let name = unsafe { name_bytes(name, name_len) };
        block_on(&trx.rt, trx.savepoint_take(name))?
    });
    if r != DbErr::Success.as_i32() {
        tracing::warn!(
            "ib_savepoint_take failed: {}",
            innodb::api::strerror(r)
        );
    }
}

/// `ib_savepoint_release`. `DB_NO_SAVEPOINT` if there is none.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_savepoint_release(
    ib_trx: ib_trx_t,
    name: *const c_void,
    name_len: ib_ulint_t,
) -> ib_err_t {
    err_guard("ib_savepoint_release", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        // SAFETY: name buffer argument.
        let name = unsafe { name_bytes(name, name_len) };
        block_on(&trx.rt, trx.savepoint_release(name))?
    })
}

/// `ib_savepoint_rollback`. A NULL name rolls back to the first
/// savepoint.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_savepoint_rollback(
    ib_trx: ib_trx_t,
    name: *const c_void,
    name_len: ib_ulint_t,
) -> ib_err_t {
    err_guard("ib_savepoint_rollback", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        let name = if name.is_null() {
            None
        } else {
            // SAFETY: name buffer argument.
            Some(unsafe { name_bytes(name, name_len) })
        };
        block_on(&trx.rt, trx.savepoint_rollback(name))?
    })
}

/// `ib_table_lock`: only `IB_LOCK_IS` and `IB_LOCK_IX` are accepted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_lock(
    ib_trx: ib_trx_t,
    table_id: ib_id_t,
    ib_lck_mode: ib_lck_mode_t,
) -> ib_err_t {
    err_guard("ib_table_lock", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        let mode: LckMode = c_enum(ib_lck_mode)?;
        block_on(&trx.rt, trx.table_lock(TableId(table_id), mode))?
    })
}

/// `ib_schema_lock_shared`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_schema_lock_shared(ib_trx: ib_trx_t) -> ib_err_t {
    err_guard("ib_schema_lock_shared", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        block_on(&trx.rt, trx.schema_lock_shared())?
    })
}

/// `ib_schema_lock_exclusive`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_schema_lock_exclusive(
    ib_trx: ib_trx_t,
) -> ib_err_t {
    err_guard("ib_schema_lock_exclusive", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        block_on(&trx.rt, trx.schema_lock_exclusive())?
    })
}

/// `ib_schema_lock_is_exclusive`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_schema_lock_is_exclusive(
    ib_trx: ib_trx_t,
) -> ib_bool_t {
    guard("ib_schema_lock_is_exclusive", IB_FALSE, || {
        // SAFETY: NULL or a live handle.
        match unsafe { trx_of(ib_trx) } {
            Some(t) if t.schema_lock_is_exclusive() => IB_TRUE,
            _ => IB_FALSE,
        }
    })
}

/// `ib_schema_lock_is_shared`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_schema_lock_is_shared(
    ib_trx: ib_trx_t,
) -> ib_bool_t {
    guard("ib_schema_lock_is_shared", IB_FALSE, || {
        // SAFETY: NULL or a live handle.
        match unsafe { trx_of(ib_trx) } {
            Some(t) if t.schema_lock_is_shared() => IB_TRUE,
            _ => IB_FALSE,
        }
    })
}

/// `ib_schema_unlock`. `DB_SCHEMA_NOT_LOCKED` if no latch is held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_schema_unlock(ib_trx: ib_trx_t) -> ib_err_t {
    err_guard("ib_schema_unlock", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        block_on(&trx.rt, trx.schema_unlock())?
    })
}

/// `ib_table_rename`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_rename(
    ib_trx: ib_trx_t,
    old_name: *const c_char,
    new_name: *const c_char,
) -> ib_err_t {
    err_guard("ib_table_rename", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        // SAFETY: C string arguments.
        let old = unsafe { cstr(old_name, "old_name") }?;
        // SAFETY: as above.
        let new = unsafe { cstr(new_name, "new_name") }?;
        block_on(&trx.rt, trx.table_rename(old, new))?
    })
}

/// `ib_table_drop`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_drop(
    trx: ib_trx_t,
    name: *const c_char,
) -> ib_err_t {
    err_guard("ib_table_drop", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(trx, "trx") }?;
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        block_on(&trx.rt, trx.table_drop(name))?
    })
}

/// `ib_index_drop`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_index_drop(
    trx: ib_trx_t,
    index_id: ib_id_t,
) -> ib_err_t {
    err_guard("ib_index_drop", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(trx, "trx") }?;
        block_on(&trx.rt, trx.index_drop(IndexId(index_id)))?
    })
}

/// Adapts a C `ib_schema_visitor_t` to [`SchemaVisitor`].
struct CVisitor {
    v: ib_schema_visitor_t,
    version: SchemaVisitorVersion,
    arg: *mut c_void,
    /// The names passed to the callbacks. In 1.0.6 they point into the
    /// dictionary cache and stay valid for the whole visit (`ib_dict`
    /// keeps the table name for its index callbacks), so they live as
    /// long as the visitor.
    names: Vec<CString>,
}

impl CVisitor {
    fn name(&mut self, s: &str) -> *const c_char {
        self.names.push(c_name(s));
        self.names.last().expect("pushed").as_ptr()
    }
}

fn flow(r: c_int) -> ControlFlow<()> {
    if r == 0 { ControlFlow::Continue(()) } else { ControlFlow::Break(()) }
}

fn c_name(s: &str) -> CString {
    CString::new(s.replace('\0', "")).expect("NULs removed")
}

impl SchemaVisitor for CVisitor {
    fn version(&self) -> SchemaVisitorVersion {
        // 1.0.6 skips the whole index walk, index columns included, when
        // the index callback is NULL.
        if self.v.index.is_none() {
            self.version.min(SchemaVisitorVersion::TableCol)
        } else {
            self.version
        }
    }

    fn table(
        &mut self,
        name: &str,
        format: TblFmt,
        page_size: u32,
        n_cols: usize,
        n_indexes: usize,
    ) -> ControlFlow<()> {
        let Some(f) = self.v.table else { return ControlFlow::Continue(()) };
        let name = self.name(name);
        // SAFETY: calling the user's visitor with valid arguments.
        flow(unsafe {
            f(
                self.arg,
                name,
                format.as_u32(),
                page_size as ib_ulint_t,
                n_cols as c_int,
                n_indexes as c_int,
            )
        })
    }

    fn table_col(
        &mut self,
        name: &str,
        col_type: ColType,
        len: u32,
        attr: ColAttr,
    ) -> ControlFlow<()> {
        let Some(f) = self.v.table_col else {
            return ControlFlow::Continue(());
        };
        let name = self.name(name);
        // SAFETY: calling the user's visitor with valid arguments.
        flow(unsafe {
            f(
                self.arg,
                name,
                col_type.as_u32(),
                len as ib_ulint_t,
                attr.bits(),
            )
        })
    }

    fn index(
        &mut self,
        name: &str,
        clustered: bool,
        unique: bool,
        n_cols: usize,
    ) -> ControlFlow<()> {
        let Some(f) = self.v.index else { return ControlFlow::Continue(()) };
        let name = self.name(name);
        let b = |x: bool| if x { IB_TRUE } else { IB_FALSE };
        // SAFETY: calling the user's visitor with valid arguments.
        flow(unsafe {
            f(self.arg, name, b(clustered), b(unique), n_cols as c_int)
        })
    }

    fn index_col(&mut self, name: &str, prefix_len: u32) -> ControlFlow<()> {
        let Some(f) = self.v.index_col else {
            return ControlFlow::Continue(());
        };
        let name = self.name(name);
        // SAFETY: calling the user's visitor with valid arguments.
        flow(unsafe { f(self.arg, name, prefix_len as ib_ulint_t) })
    }
}

/// `ib_table_schema_visit`: needs the exclusive schema latch; a non-zero
/// return from a callback ends the walk with `DB_ERROR`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_schema_visit(
    ib_trx: ib_trx_t,
    name: *const c_char,
    visitor: *const ib_schema_visitor_t,
    arg: *mut c_void,
) -> ib_err_t {
    err_guard("ib_table_schema_visit", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        // SAFETY: NULL or a valid visitor struct.
        let v = *unsafe { visitor.as_ref() }
            .ok_or_else(|| invalid("visitor is NULL"))?;
        let version = c_enum(v.version)?;
        let mut cv = CVisitor { v, version, arg, names: Vec::new() };
        block_on(
            &trx.rt,
            CallbackFuture(trx.table_schema_visit(name, &mut cv)),
        )?
    })
}

/// `ib_schema_tables_iterate`: calls `visitor` with every table name; a
/// non-zero return stops the scan (not an error).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_schema_tables_iterate(
    ib_trx: ib_trx_t,
    visitor: ib_schema_visitor_table_all_t,
    arg: *mut c_void,
) -> ib_err_t {
    err_guard("ib_schema_tables_iterate", || {
        // SAFETY: handle argument.
        let trx = unsafe { trx_handle(ib_trx, "ib_trx") }?;
        let f = visitor.ok_or_else(|| invalid("visitor is NULL"))?;
        let mut call = |name: &str| {
            let c = c_name(name);
            // SAFETY: calling the user's visitor with valid arguments.
            flow(unsafe { f(arg, c.as_ptr(), name.len() as c_int) })
        };
        block_on(
            &trx.rt,
            CallbackFuture(trx.schema_tables_iterate(&mut call)),
        )?
    })
}
