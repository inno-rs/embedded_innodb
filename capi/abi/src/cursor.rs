//! Cursors (`ib_cursor_*`) and the tuple constructors that take a cursor.

use std::{
    ffi::{c_char, c_int},
    sync::Arc,
};

use innodb::api::{
    Cursor, IndexId, LckMode, MatchMode, Result, SrchMode, TableId, Trx,
};

use crate::{
    state::{
        OwnRuntime, ThreadRuntime, block_on, block_on_if_it_waits, c_enum,
        cstr, current, err_guard, guard, handle, has_stack, invalid, out,
    },
    trx::trx_of,
    types::*,
};

/// `trx` for a [`Cursor`] in an [`ib_crsr_struct`].
///
/// # Safety
///
/// The struct also gets `trx`, and keeps it as long as the cursor has this.
unsafe fn borrow(trx: &Arc<OwnTrx>) -> &'static Trx {
    // SAFETY: as documented, the `Arc` outlives the reference.
    unsafe { &(*Arc::as_ptr(trx)).trx }
}

/// Shared body of the `ib_cursor_open_*` calls.
fn open(
    ib_crsr: *mut ib_crsr_t,
    rt: Arc<ThreadRuntime>,
    trx: Option<Arc<OwnTrx>>,
    open: impl FnOnce(
        &OwnRuntime,
        Option<&'static Trx>,
    ) -> Result<Result<Cursor<'static>>>,
) -> Result<()> {
    // SAFETY: out-pointer argument.
    let out = unsafe { out(ib_crsr, "ib_crsr") }?;
    *out = std::ptr::null_mut();
    // SAFETY: the new struct gets both.
    let cur = open(&rt, trx.as_ref().map(|t| unsafe { borrow(t) }))??;
    *out = Box::into_raw(Box::new(ib_crsr_struct { cur, trx, rt }));
    Ok(())
}

/// `ib_cursor_open_table`. `ib_trx` may be NULL (attach one later).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_open_table(
    name: *const c_char,
    ib_trx: ib_trx_t,
    ib_crsr: *mut ib_crsr_t,
) -> ib_err_t {
    err_guard("ib_cursor_open_table", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        // SAFETY: NULL or a live transaction handle.
        let trx = unsafe { trx_of(ib_trx) };
        let (rt, engine) = current()?;
        open(ib_crsr, rt, trx, |rt, trx| {
            block_on(rt, engine.open_table(name, trx))
        })
    })
}

/// `ib_cursor_open_table_using_id`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_open_table_using_id(
    table_id: ib_id_t,
    ib_trx: ib_trx_t,
    ib_crsr: *mut ib_crsr_t,
) -> ib_err_t {
    err_guard("ib_cursor_open_table_using_id", || {
        // SAFETY: NULL or a live transaction handle.
        let trx = unsafe { trx_of(ib_trx) };
        let (rt, engine) = current()?;
        open(ib_crsr, rt, trx, |rt, trx| {
            block_on(rt, engine.open_table_using_id(TableId(table_id), trx))
        })
    })
}

/// `ib_cursor_open_index_using_id`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_open_index_using_id(
    index_id: ib_id_t,
    ib_trx: ib_trx_t,
    ib_crsr: *mut ib_crsr_t,
) -> ib_err_t {
    err_guard("ib_cursor_open_index_using_id", || {
        // SAFETY: NULL or a live transaction handle.
        let trx = unsafe { trx_of(ib_trx) };
        let (rt, engine) = current()?;
        open(ib_crsr, rt, trx, |rt, trx| {
            block_on(rt, engine.open_index_using_id(IndexId(index_id), trx))
        })
    })
}

/// `ib_cursor_open_index_using_name`: a cursor on another index of the
/// table of `ib_open_crsr`, sharing its transaction.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_open_index_using_name(
    ib_open_crsr: ib_crsr_t,
    index_name: *const c_char,
    ib_crsr: *mut ib_crsr_t,
) -> ib_err_t {
    err_guard("ib_cursor_open_index_using_name", || {
        // SAFETY: handle argument.
        let c = unsafe { handle(ib_open_crsr, "ib_open_crsr") }?;
        // SAFETY: C string argument.
        let name = unsafe { cstr(index_name, "index_name") }?;
        open(ib_crsr, c.rt.clone(), c.trx.clone(), |rt, _| {
            block_on(rt, c.cur.open_index_using_name(name))
        })
    })
}

/// Runs `f` on a cursor handle, with the runtime for its calls.
fn with_cursor(
    func: &str,
    ib_crsr: ib_crsr_t,
    f: impl FnOnce(&mut Cursor<'static>, &OwnRuntime) -> Result<()>,
) -> ib_err_t {
    err_guard(func, || {
        // SAFETY: handle argument.
        let c = unsafe { handle(ib_crsr, "ib_crsr") }?;
        f(&mut c.cur, &c.rt)
    })
}

/// `ib_cursor_reset`: detaches the transaction.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_reset(ib_crsr: ib_crsr_t) -> ib_err_t {
    err_guard("ib_cursor_reset", || {
        // SAFETY: handle argument.
        let c = unsafe { handle(ib_crsr, "ib_crsr") }?;
        block_on_if_it_waits(&c.rt, c.cur.reset())??;
        c.trx = None;
        Ok(())
    })
}

/// `ib_cursor_close`: frees the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_close(ib_crsr: ib_crsr_t) -> ib_err_t {
    err_guard("ib_cursor_close", || {
        if ib_crsr.is_null() {
            return Err(invalid("ib_crsr is NULL"));
        }
        // SAFETY: a live handle the caller gives up.
        let c = unsafe { Box::from_raw(ib_crsr) };
        block_on(&c.rt, c.cur.close())?
    })
}

/// A tuple argument.
///
/// # Safety
///
/// `p` is NULL or a live tuple handle.
unsafe fn tuple<'a>(p: ib_tpl_t, what: &str) -> Result<&'a mut ib_tpl_struct> {
    // SAFETY: as documented.
    unsafe { handle(p, what) }
}

/// `ib_cursor_insert_row`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_insert_row(
    ib_crsr: ib_crsr_t,
    ib_tpl: ib_tpl_t,
) -> ib_err_t {
    with_cursor("ib_cursor_insert_row", ib_crsr, |c, rt| {
        // SAFETY: handle argument.
        let t = unsafe { tuple(ib_tpl, "ib_tpl") }?;
        match has_stack().then(|| c.try_insert_row(&t.tpl)).flatten() {
            Some(Ok(())) => Ok(()),
            Some(Err(failed)) => block_on(rt, c.undo_failed(failed))?,
            None => block_on(rt, c.insert_row_waiting(&t.tpl))?,
        }
    })
}

/// `ib_cursor_update_row`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_update_row(
    ib_crsr: ib_crsr_t,
    ib_old_tpl: ib_tpl_t,
    ib_new_tpl: ib_tpl_t,
) -> ib_err_t {
    with_cursor("ib_cursor_update_row", ib_crsr, |c, rt| {
        // SAFETY: handle arguments (read only, so they may alias).
        let old = unsafe { ib_old_tpl.as_ref() }
            .ok_or_else(|| invalid("ib_old_tpl is NULL"))?;
        // SAFETY: as above.
        let new = unsafe { ib_new_tpl.as_ref() }
            .ok_or_else(|| invalid("ib_new_tpl is NULL"))?;
        let (old, new) = (&old.tpl, &new.tpl);
        match has_stack().then(|| c.try_update_row(old, new)).flatten() {
            Some(Ok(())) => Ok(()),
            Some(Err(failed)) => block_on(rt, c.undo_failed(failed))?,
            None => block_on(rt, c.update_row_waiting(old, new))?,
        }
    })
}

/// `ib_cursor_delete_row`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_delete_row(ib_crsr: ib_crsr_t) -> ib_err_t {
    with_cursor("ib_cursor_delete_row", ib_crsr, |c, rt| {
        match has_stack().then(|| c.try_delete_row()).flatten() {
            Some(Ok(())) => Ok(()),
            Some(Err(failed)) => block_on(rt, c.undo_failed(failed))?,
            None => block_on(rt, c.delete_row_waiting())?,
        }
    })
}

/// `ib_cursor_read_row`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_read_row(
    ib_crsr: ib_crsr_t,
    ib_tpl: ib_tpl_t,
) -> ib_err_t {
    with_cursor("ib_cursor_read_row", ib_crsr, |c, rt| {
        // SAFETY: handle argument.
        let t = unsafe { tuple(ib_tpl, "ib_tpl") }?;
        if has_stack()
            && let Some(r) = c.try_read_row(&mut t.tpl)
        {
            return r;
        }
        block_on(rt, c.read_row_waiting(&mut t.tpl))?
    })
}

/// `ib_cursor_prev`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_prev(ib_crsr: ib_crsr_t) -> ib_err_t {
    with_cursor("ib_cursor_prev", ib_crsr, |c, rt| {
        if has_stack() && c.try_prev() {
            return Ok(());
        }
        block_on(rt, c.prev())?
    })
}

/// `ib_cursor_next`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_next(ib_crsr: ib_crsr_t) -> ib_err_t {
    with_cursor("ib_cursor_next", ib_crsr, |c, rt| {
        if has_stack() && c.try_next() {
            return Ok(());
        }
        block_on(rt, c.next())?
    })
}

/// `ib_cursor_first`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_first(ib_crsr: ib_crsr_t) -> ib_err_t {
    with_cursor("ib_cursor_first", ib_crsr, |c, rt| block_on(rt, c.first())?)
}

/// `ib_cursor_last`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_last(ib_crsr: ib_crsr_t) -> ib_err_t {
    with_cursor("ib_cursor_last", ib_crsr, |c, rt| block_on(rt, c.last())?)
}

/// `ib_cursor_moveto`: `*result` is the comparison of the key with the
/// row landed on.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_moveto(
    ib_crsr: ib_crsr_t,
    ib_tpl: ib_tpl_t,
    ib_srch_mode: ib_srch_mode_t,
    result: *mut c_int,
) -> ib_err_t {
    with_cursor("ib_cursor_moveto", ib_crsr, |c, rt| {
        // SAFETY: handle argument.
        let t = unsafe { tuple(ib_tpl, "ib_tpl") }?;
        let mode: SrchMode = c_enum(ib_srch_mode)?;
        // SAFETY: out-pointer argument.
        let result = unsafe { out(result, "result") }?;
        let o = match has_stack().then(|| c.try_moveto(&t.tpl, mode)).flatten()
        {
            Some(o) => o,
            None => block_on(rt, c.moveto_waiting(&t.tpl, mode))?,
        };
        // 1.0.6 writes `*result` whatever the outcome.
        *result = o.result;
        o.status
    })
}

/// `ib_cursor_attach_trx`. 1.0.6 asserts that no transaction is attached;
/// here that is logged and ignored.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_attach_trx(
    ib_crsr: ib_crsr_t,
    ib_trx: ib_trx_t,
) {
    let r = err_guard("ib_cursor_attach_trx", || {
        // SAFETY: handle argument.
        let c = unsafe { handle(ib_crsr, "ib_crsr") }?;
        // SAFETY: NULL or a live transaction handle.
        let trx = unsafe { trx_of(ib_trx) }
            .ok_or_else(|| invalid("ib_trx is NULL"))?;
        // SAFETY: the struct gets it, too, if this succeeds.
        c.cur.attach_trx(unsafe { borrow(&trx) })?;
        c.trx = Some(trx);
        Ok(())
    });
    if r != innodb::api::DbErr::Success.as_i32() {
        tracing::warn!(
            "ib_cursor_attach_trx failed: {}",
            innodb::api::strerror(r)
        );
    }
}

/// `ib_cursor_set_match_mode`. An invalid mode is ignored.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_set_match_mode(
    ib_crsr: ib_crsr_t,
    match_mode: ib_match_mode_t,
) {
    with_cursor("ib_cursor_set_match_mode", ib_crsr, |c, _| {
        c.set_match_mode(c_enum::<MatchMode>(match_mode)?);
        Ok(())
    });
}

/// `ib_cursor_set_simple_select`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_set_simple_select(ib_crsr: ib_crsr_t) {
    with_cursor("ib_cursor_set_simple_select", ib_crsr, |c, _| {
        c.set_simple_select();
        Ok(())
    });
}

/// `ib_cursor_set_cluster_access`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_set_cluster_access(ib_crsr: ib_crsr_t) {
    with_cursor("ib_cursor_set_cluster_access", ib_crsr, |c, _| {
        c.set_cluster_access();
        Ok(())
    });
}

/// `ib_cursor_stmt_begin`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_stmt_begin(ib_crsr: ib_crsr_t) {
    with_cursor("ib_cursor_stmt_begin", ib_crsr, |c, _| {
        c.stmt_begin();
        Ok(())
    });
}

/// `ib_cursor_is_positioned`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_is_positioned(
    ib_crsr: ib_crsr_t,
) -> ib_bool_t {
    guard("ib_cursor_is_positioned", IB_FALSE, || {
        // SAFETY: NULL or a live handle.
        match unsafe { ib_crsr.as_ref() } {
            Some(c) if c.cur.is_positioned() => IB_TRUE,
            _ => IB_FALSE,
        }
    })
}

/// `ib_cursor_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_lock(
    ib_crsr: ib_crsr_t,
    ib_lck_mode: ib_lck_mode_t,
) -> ib_err_t {
    with_cursor("ib_cursor_lock", ib_crsr, |c, rt| {
        let mode: LckMode = c_enum(ib_lck_mode)?;
        if has_stack() && c.try_lock(mode) {
            return Ok(());
        }
        block_on(rt, c.lock_waiting(mode))?
    })
}

/// `ib_cursor_set_lock_mode`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_set_lock_mode(
    ib_crsr: ib_crsr_t,
    ib_lck_mode: ib_lck_mode_t,
) -> ib_err_t {
    with_cursor("ib_cursor_set_lock_mode", ib_crsr, |c, rt| {
        let mode: LckMode = c_enum(ib_lck_mode)?;
        if has_stack() && c.try_set_lock_mode(mode) {
            return Ok(());
        }
        block_on(rt, c.set_lock_mode(mode))?
    })
}

/// `ib_cursor_truncate`: truncates the cursor's table, frees the cursor
/// and sets `*ib_crsr` to NULL; `*table_id` is the new id (0 on failure).
/// Unlike 1.0.6 the cursor is freed even when the call fails.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cursor_truncate(
    ib_crsr: *mut ib_crsr_t,
    table_id: *mut ib_id_t,
) -> ib_err_t {
    err_guard("ib_cursor_truncate", || {
        // SAFETY: in/out-pointer arguments.
        let crsr = unsafe { out(ib_crsr, "ib_crsr") }?;
        // SAFETY: as above.
        let table_id = unsafe { out(table_id, "table_id") }?;
        if crsr.is_null() {
            return Err(invalid("*ib_crsr is NULL"));
        }
        *table_id = 0;
        // SAFETY: a live handle that this call consumes.
        let c = unsafe { Box::from_raw(*crsr) };
        *crsr = std::ptr::null_mut();
        let TableId(id) = block_on(&c.rt, c.cur.truncate())??;
        *table_id = id;
        Ok(())
    })
}

/// Shared body of the tuple constructors: NULL on failure.
fn tuple_create(
    func: &str,
    ib_crsr: ib_crsr_t,
    f: impl FnOnce(&Cursor<'static>) -> innodb::api::Tuple,
) -> ib_tpl_t {
    let mut t = std::ptr::null_mut();
    with_cursor(func, ib_crsr, |c, _| {
        t = Box::into_raw(Box::new(ib_tpl_struct { tpl: f(c) }));
        Ok(())
    });
    t
}

/// `ib_sec_search_tuple_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_sec_search_tuple_create(
    ib_crsr: ib_crsr_t,
) -> ib_tpl_t {
    tuple_create("ib_sec_search_tuple_create", ib_crsr, |c| {
        c.sec_search_tuple_create()
    })
}

/// `ib_sec_read_tuple_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_sec_read_tuple_create(
    ib_crsr: ib_crsr_t,
) -> ib_tpl_t {
    tuple_create("ib_sec_read_tuple_create", ib_crsr, |c| {
        c.sec_read_tuple_create()
    })
}

/// `ib_clust_search_tuple_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_clust_search_tuple_create(
    ib_crsr: ib_crsr_t,
) -> ib_tpl_t {
    tuple_create("ib_clust_search_tuple_create", ib_crsr, |c| {
        c.clust_search_tuple_create()
    })
}

/// `ib_clust_read_tuple_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_clust_read_tuple_create(
    ib_crsr: ib_crsr_t,
) -> ib_tpl_t {
    tuple_create("ib_clust_read_tuple_create", ib_crsr, |c| {
        c.clust_read_tuple_create()
    })
}

/// `ib_tuple_get_cluster_key`: `*ib_dst_tpl` is a new clustered search
/// tuple holding the primary key of the secondary key tuple
/// `ib_src_tpl`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_tuple_get_cluster_key(
    ib_crsr: ib_crsr_t,
    ib_dst_tpl: *mut ib_tpl_t,
    ib_src_tpl: ib_tpl_t,
) -> ib_err_t {
    with_cursor("ib_tuple_get_cluster_key", ib_crsr, |c, _| {
        // SAFETY: out-pointer argument.
        let dst = unsafe { out(ib_dst_tpl, "ib_dst_tpl") }?;
        // SAFETY: handle argument.
        let src = unsafe { tuple(ib_src_tpl, "ib_src_tpl") }?;
        let t = c.tuple_get_cluster_key(&src.tpl)?;
        *dst = Box::into_raw(Box::new(ib_tpl_struct { tpl: t }));
        Ok(())
    })
}

/// Test hook (feature `test-hooks`, not part of 1.0.6): a cursor on the
/// clustered index of a table that exists only as the schema
/// `ib_tbl_sch`, so that C tests can create and use tuples before tables
/// can be opened. Row operations on it return `DB_UNSUPPORTED`.
#[cfg(feature = "test-hooks")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn innodb_capi_test_cursor_from_schema(
    ib_tbl_sch: ib_tbl_sch_t,
    table_id: ib_id_t,
    ib_crsr: *mut ib_crsr_t,
) -> ib_err_t {
    err_guard("innodb_capi_test_cursor_from_schema", || {
        // SAFETY: handle argument.
        let sch = unsafe { handle(ib_tbl_sch, "ib_tbl_sch") }?;
        let schema = sch.schema.clone();
        let (rt, engine) = current()?;
        open(ib_crsr, rt, None, |_, _| {
            Ok(Ok(Cursor::detached(&engine, TableId(table_id), schema)))
        })
    })
}
