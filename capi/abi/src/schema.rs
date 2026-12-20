//! Table and index schemas (`ib_table_schema_*`, `ib_index_schema_*`)
//! and the DDL calls that take a schema (`ib_table_create`,
//! `ib_index_create`).

use std::ffi::c_char;

use innodb::api::{
    ColAttr, ColType, DbErr, Error, IndexId, Result, TableId, TblFmt,
};

use crate::{
    state::{
        block_on, c_enum, cstr, engine, err_guard, guard, handle, invalid, out,
    },
    types::*,
};

/// `ib_table_schema_create`. Errors: `DB_DATA_MISMATCH` (bad name),
/// `DB_UNSUPPORTED` (`IB_TBL_COMPRESSED` with a page size other than
/// 0/1/2/4/8/16, without `file_per_table` or with an Antelope
/// `file_format`: `ib_table_schema_check`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_schema_create(
    name: *const c_char,
    ib_tbl_sch: *mut ib_tbl_sch_t,
    ib_tbl_fmt: ib_tbl_fmt_t,
    page_size: ib_ulint_t,
) -> ib_err_t {
    err_guard("ib_table_schema_create", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        // SAFETY: out-pointer argument.
        let out = unsafe { out(ib_tbl_sch, "ib_tbl_sch") }?;
        let fmt: TblFmt = c_enum(ib_tbl_fmt)?;
        // Out of u32 range is an unknown compressed page size, or ignored.
        let page_size = u32::try_from(page_size).unwrap_or(u32::MAX);
        let schema = engine().table_schema_create(name, fmt, page_size)?;
        *out = Box::into_raw(Box::new(ib_tbl_sch_struct {
            schema,
            indexes: Vec::new(),
        }));
        Ok(())
    })
}

/// `ib_table_schema_add_col`. Errors: `DB_DUPLICATE_KEY` (name in use),
/// `DB_ERROR` (invalid length for the type, name too long).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_schema_add_col(
    ib_tbl_sch: ib_tbl_sch_t,
    name: *const c_char,
    ib_col_type: ib_col_type_t,
    ib_col_attr: ib_col_attr_t,
    client_type: u16,
    len: ib_ulint_t,
) -> ib_err_t {
    err_guard("ib_table_schema_add_col", || {
        // SAFETY: handle argument.
        let sch = unsafe { handle(ib_tbl_sch, "ib_tbl_sch") }?;
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        let col_type: ColType = c_enum(ib_col_type)?;
        let len = u32::try_from(len).map_err(|_| {
            Error::with_context(DbErr::Error, "len out of range")
        })?;
        sch.schema.add_col(
            name,
            col_type,
            ColAttr::from_bits(ib_col_attr),
            client_type,
            len,
        )
    })
}

/// `ib_table_schema_add_index`: `*ib_idx_sch` is owned by the table
/// schema and freed with it. Errors: `DB_INVALID_INPUT`
/// (`GEN_CLUST_INDEX`), `DB_DUPLICATE_KEY`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_schema_add_index(
    ib_tbl_sch: ib_tbl_sch_t,
    name: *const c_char,
    ib_idx_sch: *mut ib_idx_sch_t,
) -> ib_err_t {
    err_guard("ib_table_schema_add_index", || {
        // SAFETY: handle argument.
        let sch = unsafe { handle(ib_tbl_sch, "ib_tbl_sch") }?;
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        // SAFETY: out-pointer argument.
        let out = unsafe { out(ib_idx_sch, "ib_idx_sch") }?;
        sch.schema.add_index(name)?;
        let mut h = Box::new(ib_idx_sch_struct::InTable {
            table: ib_tbl_sch,
            name: name.to_owned(),
        });
        *out = &mut *h as *mut ib_idx_sch_struct;
        sch.indexes.push(h);
        Ok(())
    })
}

/// `ib_table_schema_delete`: frees the schema and its index handles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_schema_delete(ib_tbl_sch: ib_tbl_sch_t) {
    guard("ib_table_schema_delete", (), || {
        if !ib_tbl_sch.is_null() {
            // SAFETY: a handle from ib_table_schema_create, freed once.
            drop(unsafe { Box::from_raw(ib_tbl_sch) });
        }
    });
}

/// Applies `f` to an index definition, wherever it lives.
///
/// # Safety
///
/// `idx` is NULL or a live index schema handle.
unsafe fn with_index<T>(
    idx: ib_idx_sch_t,
    f: impl FnOnce(IndexRef<'_>) -> Result<T>,
) -> Result<T> {
    // SAFETY: as documented.
    match unsafe { handle(idx, "ib_idx_sch") }? {
        ib_idx_sch_struct::InTable { table, name } => {
            // Copy out of the index handle before borrowing the table
            // schema that owns it.
            let (table, name) = (*table, name.clone());
            // SAFETY: the owning table schema outlives its index handles.
            let table = unsafe { handle(table, "table schema") }?;
            let b = table.schema.index_mut(&name).ok_or_else(|| {
                Error::with_context(DbErr::Error, "index not in table schema")
            })?;
            f(IndexRef::InTable(b))
        }
        ib_idx_sch_struct::Standalone { schema, .. } => {
            f(IndexRef::Standalone(schema))
        }
    }
}

enum IndexRef<'a> {
    InTable(innodb::api::IndexBuilder<'a>),
    Standalone(&'a mut innodb::api::IndexSchema),
}

/// `ib_index_schema_add_col`. Errors: `DB_COL_APPEARS_TWICE_IN_INDEX`,
/// `DB_NOT_FOUND` (no such column), `DB_SCHEMA_ERROR` (prefix on a
/// numeric column).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_index_schema_add_col(
    ib_idx_sch: ib_idx_sch_t,
    name: *const c_char,
    prefix_len: ib_ulint_t,
) -> ib_err_t {
    err_guard("ib_index_schema_add_col", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        let prefix_len = u32::try_from(prefix_len)
            .map_err(|_| invalid("prefix_len out of range"))?;
        // SAFETY: handle argument.
        unsafe {
            with_index(ib_idx_sch, |i| match i {
                IndexRef::InTable(mut b) => b.add_col(name, prefix_len),
                IndexRef::Standalone(s) => s.add_col(name, prefix_len),
            })
        }
    })
}

/// `ib_index_schema_set_clustered`: also clears the flag on the other
/// indexes of the table schema.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_index_schema_set_clustered(
    ib_idx_sch: ib_idx_sch_t,
) -> ib_err_t {
    err_guard("ib_index_schema_set_clustered", || {
        // SAFETY: handle argument.
        unsafe {
            with_index(ib_idx_sch, |i| {
                match i {
                    IndexRef::InTable(mut b) => b.set_clustered(),
                    IndexRef::Standalone(s) => s.set_clustered(),
                }
                Ok(())
            })
        }
    })
}

/// `ib_index_schema_set_unique`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_index_schema_set_unique(
    ib_idx_sch: ib_idx_sch_t,
) -> ib_err_t {
    err_guard("ib_index_schema_set_unique", || {
        // SAFETY: handle argument.
        unsafe {
            with_index(ib_idx_sch, |i| {
                match i {
                    IndexRef::InTable(mut b) => b.set_unique(),
                    IndexRef::Standalone(s) => s.set_unique(),
                }
                Ok(())
            })
        }
    })
}

/// `ib_index_schema_delete`: frees a definition from
/// `ib_index_schema_create`. For an index of a table schema it does
/// nothing (1.0.6 asserts): the table schema owns it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_index_schema_delete(ib_idx_sch: ib_idx_sch_t) {
    guard("ib_index_schema_delete", (), || {
        // SAFETY: NULL or a live handle.
        if let Some(ib_idx_sch_struct::Standalone { .. }) =
            unsafe { ib_idx_sch.as_ref() }
        {
            // SAFETY: a handle from ib_index_schema_create, freed once.
            drop(unsafe { Box::from_raw(ib_idx_sch) });
        }
    });
}

/// `ib_index_schema_create`: a definition of a new index on an existing
/// table, for `ib_index_create`. Needs the exclusive schema latch.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_index_schema_create(
    ib_usr_trx: ib_trx_t,
    name: *const c_char,
    table_name: *const c_char,
    ib_idx_sch: *mut ib_idx_sch_t,
) -> ib_err_t {
    err_guard("ib_index_schema_create", || {
        // SAFETY: handle argument.
        let trx = unsafe { handle(ib_usr_trx, "ib_usr_trx") }?;
        // SAFETY: C string arguments.
        let name = unsafe { cstr(name, "name") }?;
        // SAFETY: as above.
        let table_name = unsafe { cstr(table_name, "table_name") }?;
        // SAFETY: out-pointer argument.
        let out = unsafe { out(ib_idx_sch, "ib_idx_sch") }?;
        let schema = block_on(trx.trx.index_schema_create(name, table_name))??;
        *out = Box::into_raw(Box::new(ib_idx_sch_struct::Standalone {
            schema,
            trx: ib_usr_trx,
        }));
        Ok(())
    })
}

/// `ib_table_create`: needs the exclusive schema latch. If the table
/// exists the result is `DB_TABLE_IS_BEING_USED` and `*id` is its id, as
/// in 1.0.6.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_table_create(
    ib_trx: ib_trx_t,
    ib_tbl_sch: ib_tbl_sch_t,
    id: *mut ib_id_t,
) -> ib_err_t {
    err_guard("ib_table_create", || {
        // SAFETY: handle arguments.
        let trx = unsafe { handle(ib_trx, "ib_trx") }?;
        // SAFETY: as above.
        let sch = unsafe { handle(ib_tbl_sch, "ib_tbl_sch") }?;
        // SAFETY: out-pointer argument.
        let id = unsafe { out(id, "id") }?;
        match block_on(trx.trx.table_create(&sch.schema))? {
            Ok(TableId(t)) => {
                *id = t;
                Ok(())
            }
            Err(e) if e.code() == DbErr::TableIsBeingUsed => {
                let name = sch.schema.name();
                if let Ok(Ok(TableId(t))) =
                    block_on(engine().table_get_id(name))
                {
                    *id = t;
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
    })
}

/// `ib_index_create`: builds an index defined with
/// `ib_index_schema_create`, in that call's transaction. An index of a
/// table schema has no transaction: `DB_SCHEMA_NOT_LOCKED`, as in 1.0.6.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_index_create(
    ib_idx_sch: ib_idx_sch_t,
    index_id: *mut ib_id_t,
) -> ib_err_t {
    err_guard("ib_index_create", || {
        // SAFETY: handle argument.
        let idx = unsafe { handle(ib_idx_sch, "ib_idx_sch") }?;
        // SAFETY: out-pointer argument.
        let index_id = unsafe { out(index_id, "index_id") }?;
        match idx {
            ib_idx_sch_struct::InTable { .. } => {
                Err(Error::new(DbErr::SchemaNotLocked))
            }
            ib_idx_sch_struct::Standalone { schema, trx } => {
                // SAFETY: the creating transaction must still be alive,
                // as in 1.0.6.
                let trx = unsafe { handle(trx.cast_mut(), "transaction") }?;
                let IndexId(i) = block_on(trx.trx.index_create(schema))??;
                *index_id = i;
                Ok(())
            }
        }
    })
}
