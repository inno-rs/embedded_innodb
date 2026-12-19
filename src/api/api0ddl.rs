//! Dictionary lookups and DDL of the API over the engine
//! (`ib_table_create` and friends in 1.0.6's `api0api.c`).

use std::sync::Arc;

use tracing::warn;

use super::{
    ColAttr, DbErr, Error, IndexSchema, Result, TableSchema, TblFmt,
    api0trx::Trx,
};
use crate::{
    data::data0types::{DATA_CUSTOM_TYPE, DATA_NOT_NULL, DATA_UNSIGNED},
    dict::{
        dict0dict::DictLatch,
        dict0mem::{
            DICT_CLUSTERED, DICT_TF_COMPACT, DICT_TF_FORMAT_SHIFT,
            DICT_TF_FORMAT_ZIP, DICT_UNIQUE, DictIndex, DictTable,
        },
    },
    srv::{
        Srv,
        srv0dict::{BtrSysReader, SrvFil},
    },
};

/// `GEN_CLUST_INDEX`.
pub(crate) const GEN_CLUST: &str = "GEN_CLUST_INDEX";

/// A table to look up.
#[derive(Clone, Copy)]
pub(crate) enum Lookup<'a> {
    Name(&'a str),
    Id(u64),
}

/// `ib_lookup_table_by_name` / `ib_open_table_by_id`: the table from the
/// cache or loaded from the system tables. The dictionary mutex is the
/// one of `trx`'s X latch when it holds it (1.0.6 then calls the lookup
/// without entering the mutex), otherwise it is entered here. A table
/// whose `.ibd` file is missing is reported as not found.
pub(crate) async fn lookup_table(
    srv: &Srv,
    trx: Option<&Trx>,
    key: Lookup<'_>,
) -> Result<Option<Arc<DictTable>>> {
    let cached = match key {
        Lookup::Name(n) => srv.dict.table_check_if_in_cache(n.as_bytes()),
        Lookup::Id(id) => srv.dict.table_get_on_id_in_cache(id),
    };
    let t = match cached {
        Some(t) => Some(t),
        None => {
            let latch = trx.and_then(Trx::take_latch);
            let r = load(srv, latch.as_ref(), key).await;
            if let (Some(t), Some(l)) = (trx, latch) {
                t.restore_latch(l);
            }
            let t = r?;
            if let Some(t) = &t {
                srv.refresh_row_table(t.id);
            }
            t
        }
    };
    Ok(t.filter(|t| {
        if t.ibd_file_missing {
            warn!("The .ibd file for table {} is missing.", t.name);
        }
        !t.ibd_file_missing
    }))
}

async fn load(
    srv: &Srv,
    latch: Option<&DictLatch>,
    key: Lookup<'_>,
) -> Result<Option<Arc<DictTable>>> {
    let own;
    let g = match latch.and_then(DictLatch::mutex_guard) {
        Some(g) => g,
        None => {
            own = srv.dict.mutex_enter().await;
            &own
        }
    };
    let reader = BtrSysReader { srv };
    let fil = SrvFil { srv };
    let l = srv.loader(&reader, &fil);
    let r = match key {
        Lookup::Name(n) => l.table_get(g, n.as_bytes(), false).await,
        Lookup::Id(id) => l.table_get_on_id(g, id).await,
    };
    r.map_err(Error::from)
}

/// `ib_table_def_get_flags`.
pub(crate) fn table_flags(schema: &TableSchema) -> u32 {
    match schema.format() {
        TblFmt::Redundant => 0,
        TblFmt::Compact => DICT_TF_COMPACT,
        _ => DICT_TF_COMPACT | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT),
    }
}

/// `ib_col_get_prtype`.
pub(crate) fn col_prtype(attr: ColAttr) -> u32 {
    let mut p = 0usize;
    if attr.contains(ColAttr::UNSIGNED) {
        p |= DATA_UNSIGNED;
    }
    if attr.contains(ColAttr::NOT_NULL) {
        p |= DATA_NOT_NULL;
    }
    if attr.contains(ColAttr::CUSTOM1) {
        p |= DATA_CUSTOM_TYPE;
    }
    if attr.contains(ColAttr::CUSTOM2) {
        p |= DATA_CUSTOM_TYPE << 1;
    }
    if attr.contains(ColAttr::CUSTOM3) {
        p |= DATA_CUSTOM_TYPE << 2;
    }
    p as u32
}

/// `ib_col_get_attr`.
pub(crate) fn col_attr(prtype: u32) -> ColAttr {
    let p = prtype as usize;
    let mut a = 0;
    if p & DATA_UNSIGNED != 0 {
        a |= ColAttr::UNSIGNED.bits();
    }
    if p & DATA_NOT_NULL != 0 {
        a |= ColAttr::NOT_NULL.bits();
    }
    if p & DATA_CUSTOM_TYPE != 0 {
        a |= ColAttr::CUSTOM1.bits();
    }
    if p & (DATA_CUSTOM_TYPE << 1) != 0 {
        a |= ColAttr::CUSTOM2.bits();
    }
    if p & (DATA_CUSTOM_TYPE << 2) != 0 {
        a |= ColAttr::CUSTOM3.bits();
    }
    ColAttr::from_bits(a)
}

/// `ib_table_get_format`.
pub(crate) fn table_format(t: &DictTable) -> (TblFmt, u32) {
    if !t.is_comp() {
        (TblFmt::Redundant, 0)
    } else if t.format() >= DICT_TF_FORMAT_ZIP {
        (TblFmt::Dynamic, 0)
    } else {
        (TblFmt::Compact, 0)
    }
}

/// The `dict_table_t` prototype of `schema` (`dict_mem_table_create` and
/// `dict_mem_table_add_col` in `ib_table_create`).
pub(crate) fn table_proto(schema: &TableSchema) -> DictTable {
    let cols = schema.columns();
    let mut t =
        DictTable::new(schema.name(), 0, cols.len(), table_flags(schema));
    for c in cols {
        t.add_col(
            c.name.as_str(),
            c.col_type.as_u32(),
            col_prtype(c.attr),
            c.len,
        );
    }
    t
}

/// `ib_copy_index_definition` + `dict_mem_index_create`.
pub(crate) fn index_proto(
    table_name: &str,
    s: &IndexSchema,
    clustered: bool,
) -> DictIndex {
    let mut type_ = if s.is_unique() { DICT_UNIQUE } else { 0 };
    if clustered {
        type_ |= DICT_CLUSTERED;
    }
    let mut i = DictIndex::new_proto(
        table_name,
        s.name(),
        0,
        type_,
        s.columns().len(),
    );
    for c in s.columns() {
        i.add_field(c.name.as_str(), c.prefix_len as usize);
    }
    i
}

/// The `GEN_CLUST_INDEX` prototype (`ib_create_default_cluster_index`).
pub(crate) fn gen_clust_proto(table_name: &str) -> DictIndex {
    DictIndex::new_proto(table_name, GEN_CLUST, 0, DICT_CLUSTERED, 0)
}

/// The packed id of an index (table id in the high 32 bits).
pub(crate) fn pack_index_id(table_id: u64, index_id: u64) -> Result<u64> {
    if table_id > u32::MAX as u64 || index_id > u32::MAX as u64 {
        return Err(Error::with_context(
            DbErr::Error,
            "table and index ids must fit in 32 bits",
        ));
    }
    Ok((table_id << 32) | index_id)
}

/// The error of a failed DDL operation.
pub(crate) fn ddl_err(e: crate::dict::dict0err::DictErr) -> Error {
    Error::from(e)
}
