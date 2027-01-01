//! Dictionary lookups and DDL of the API over the engine
//! (`ib_table_create` and friends in 1.0.6's `api0api.c`).

use std::sync::Arc;

use tracing::warn;

use super::{
    ColAttr, DbErr, Error, IndexSchema, Result, TableSchema, TblFmt,
    api0cur::enter_runtime,
    api0trx::{TakenLatch, Trx},
};
pub(crate) use crate::dict::dict0dict::Lookup;
use crate::{
    data::data0types::{DATA_CUSTOM_TYPE, DATA_NOT_NULL, DATA_UNSIGNED},
    dict::{
        dict0dict::{DictLatch, DictMutexGuard},
        dict0mem::{
            DICT_CLUSTERED, DICT_TF_COMPACT, DICT_TF_FORMAT_SHIFT,
            DICT_TF_FORMAT_ZIP, DICT_TF_ZSSIZE_MAX, DICT_TF_ZSSIZE_SHIFT,
            DICT_UNIQUE, DictIndex, DictTable, OpenHandle, TableShared,
            file_format_of_index,
        },
    },
    rem::rem0types::DICT_NORMALIZED,
    row::row0types::RowTable,
    srv::{KeyFormat, Srv},
    ut::ut0sync::{AsyncMutexGuard, select},
};

#[cfg(all(test, innodb_shuttle))]
use crate::{
    api::api0shuttle_tests::{
        CHANGE_OVERLOOKED, COUNTED_LATE, LATCH_AFTER_MUTEX, LATCH_OVERLOOKED,
        NEXT_DDL_FORGOTTEN, UNCOMMITTED_SHOWN,
    },
    tests::test0shuttle::bug_is_planted,
};

/// `GEN_CLUST_INDEX`.
pub(crate) const GEN_CLUST: &str = "GEN_CLUST_INDEX";

/// Whether `ddl_trx`, the transaction that created or renamed a table or
/// created an index, is another one than `trx` and has not committed yet.
/// Nobody else finds the table or the index then.
pub(crate) fn is_hidden(srv: &Srv, trx: Option<&Trx>, ddl_trx: u64) -> bool {
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(UNCOMMITTED_SHOWN) {
        return false;
    }
    let own = trx.and_then(|t| t.trx.as_ref()).map(|t| t.id());
    ddl_trx != 0 && own != Some(ddl_trx) && srv.trx_sys.trx_is_active(ddl_trx)
}

/// `DB_TABLE_NOT_FOUND` if table `id` is dropped, also if that is not
/// committed. For whoever changes or locks its rows, after a wait for the
/// table lock: the drop keeps an X lock on the table until it is committed or
/// undone.
pub(crate) fn check_is_there(
    srv: &Srv,
    id: u64,
    table: &TableShared,
) -> Result<()> {
    let id = match table.truncated_id() {
        None if !table.is_gone() => return Ok(()),
        None => id,
        Some(new) => new,
    };
    match srv.dict.table_get_on_id_in_cache(id) {
        Some(t) if !t.dropped => Ok(()),
        _ => Err(Error::new(DbErr::TableNotFound)),
    }
}

/// [`lookup_any_table`], but a table that another transaction created or
/// renamed is not found before the commit.
pub(crate) async fn lookup_table(
    srv: &Srv,
    trx: Option<&Trx>,
    key: Lookup<'_>,
) -> Result<Option<Arc<DictTable>>> {
    let t = lookup_any_table(srv, trx, key).await?;
    Ok(t.filter(|t| !is_hidden(srv, trx, t.shared.ddl_trx())))
}

/// `ib_lookup_table_by_name` / `ib_open_table_by_id`: the table from the
/// cache or loaded from the system tables. The dictionary mutex is the
/// one of `trx`'s X latch when it holds it (1.0.6 then calls the lookup
/// without entering the mutex), otherwise it is entered here. A table
/// whose `.ibd` file is missing is reported as not found.
pub(crate) async fn lookup_any_table(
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
            let taken = trx.map(Trx::take_latch);
            let latch = taken.as_ref().and_then(TakenLatch::get);
            let t = load(srv, latch, key).await?;
            drop(taken);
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
        !t.ibd_file_missing && !t.dropped
    }))
}

/// `dict_table_get(name, TRUE)` and the cursor creation after it: looks
/// the table up and runs `open` on its row-layer descriptor (which takes
/// the table handle) in one dictionary mutex section. Without it a cursor
/// could be opened on a table that TRUNCATE has half rebuilt: the new
/// tablespace with the old table id, or before its trees exist. The mutex
/// is the one of `trx`'s X latch when it holds it.
///
/// A table that nobody changes is opened without the mutex ([`open_cached`]).
///
/// This isn't a statement, so it doesn't wait for one ([`enter_dict`]).
pub(crate) async fn with_open_table<T>(
    srv: &Srv,
    trx: Option<&Trx>,
    key: Lookup<'_>,
    open: impl FnOnce(Arc<RowTable>) -> Result<T>,
) -> Result<T> {
    if let Some(t) = trx {
        t.require_engine(srv)?;
    }
    if let Some((table, _handle)) = open_cached(srv, trx, key).await? {
        return open(table);
    }
    enter_runtime().await;
    let (_turn, mutex) = enter_dict(srv, trx).await?;
    open_table_low(srv, trx, mutex, key, open).await
}

/// The row-layer descriptor of a cached table that everybody may see and
/// nobody changes, with a handle of it. Doesn't take the dictionary mutex.
/// `None` if the caller has to look the table up with it.
///
/// Like [`enter_dict`], this waits for a call that `trx` has not finished.
pub(crate) async fn open_cached(
    srv: &Srv,
    trx: Option<&Trx>,
    key: Lookup<'_>,
) -> Result<Option<(Arc<RowTable>, OpenHandle)>> {
    if let Some(trx) = trx
        && !trx.itrx()?.has_dict_mutex()
    {
        trx.wait_unfinished().await;
    }
    Ok(find_cached(srv, key))
}

/// [`open_cached`] for a statement.
fn find_cached(
    srv: &Srv,
    key: Lookup<'_>,
) -> Option<(Arc<RowTable>, OpenHandle)> {
    let (t, handle) = srv.dict.table_open_cached(key)?;
    let ddl_trx = t.shared.ddl_trx();
    if ddl_trx != 0 {
        if srv.trx_sys.trx_is_active(ddl_trx) {
            return None;
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(NEXT_DDL_FORGOTTEN) {
            (0..1_000).for_each(|_| shuttle::thread::yield_now());
            t.shared.set_ddl_trx(0);
        }
        // The next one doesn't have to ask.
        t.shared.forget_ddl_trx(ddl_trx);
    }
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(CHANGE_OVERLOOKED) {
        return Some((srv.refresh_row_table(t.id)?, handle));
    }
    // The row layer has only tables whose load is finished. After a change it
    // can have another version of this one.
    let table = srv.row_table(t.id).filter(|r| Arc::ptr_eq(&r.dict, &t))?;
    #[cfg(all(test, innodb_shuttle))]
    let handle = if bug_is_planted(COUNTED_LATE) {
        drop(handle);
        (0..1_000).for_each(|_| shuttle::thread::yield_now());
        OpenHandle::new(t.shared.clone())
    } else {
        handle
    };
    Some((table, handle))
}

/// The dictionary mutex for a call that opens a table, or `None` if `trx` has
/// it with the X schema latch. A running statement may use that latch, so then
/// this waits for its turn as well.
///
/// Another statement of `trx` can get the latch while this waits for the mutex.
/// Then the mutex stays with `trx`, and this doesn't wait for it any more.
pub(crate) async fn enter_dict<'t>(
    srv: &Srv,
    trx: Option<&'t Trx>,
) -> Result<(Option<AsyncMutexGuard<'t, ()>>, Option<DictMutexGuard>)> {
    let Some(trx) = trx else {
        return Ok((None, Some(enter_mutex(srv).await?)));
    };
    let t = trx.itrx()?;
    if !t.has_dict_mutex() {
        trx.wait_unfinished().await;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(LATCH_OVERLOOKED) && !t.has_dict_mutex() {
            return Ok((None, Some(enter_mutex(srv).await?)));
        }
        select! {
            biased;
            () = t.latched() => {}
            m = enter_mutex(srv) => return Ok((None, Some(m?))),
        }
    }
    let turn = trx.turn().await?;
    Ok((turn, mutex_in_turn(srv, trx).await?))
}

/// [`enter_dict`] for a statement of `trx`, which has the turn.
async fn mutex_in_turn(
    srv: &Srv,
    trx: &Trx,
) -> Result<Option<DictMutexGuard>> {
    match trx.schema_lock_is_exclusive() {
        true => Ok(None),
        false => Ok(Some(enter_mutex(srv).await?)),
    }
}

/// [`with_open_table`] as a part of a statement of `trx`.
pub(crate) async fn with_open_table_in_turn<T>(
    srv: &Srv,
    trx: &Trx,
    key: Lookup<'_>,
    open: impl FnOnce(Arc<RowTable>) -> Result<T>,
) -> Result<T> {
    trx.require_engine(srv)?;
    if let Some((table, _handle)) = find_cached(srv, key) {
        return open(table);
    }
    let mutex = mutex_in_turn(srv, trx).await?;
    open_table_low(srv, Some(trx), mutex, key, open).await
}

async fn open_table_low<T>(
    srv: &Srv,
    trx: Option<&Trx>,
    mutex: Option<DictMutexGuard>,
    key: Lookup<'_>,
    open: impl FnOnce(Arc<RowTable>) -> Result<T>,
) -> Result<T> {
    let r = match &mutex {
        // The latch, if there is one, stays where other statements find it.
        Some(g) => load_low(srv, g, key).await,
        None => {
            let taken = trx.map(Trx::take_latch);
            load(srv, taken.as_ref().and_then(TakenLatch::get), key).await
        }
    };
    let t = r?
        .filter(|t| {
            if t.ibd_file_missing {
                warn!("The .ibd file for table {} is missing.", t.name);
            }
            !t.ibd_file_missing
                && !t.dropped
                && !t.indexes.is_empty()
                && !is_hidden(srv, trx, t.shared.ddl_trx())
        })
        .ok_or_else(|| Error::new(DbErr::TableNotFound))?;
    let table = srv.refresh_row_table(t.id).ok_or(DbErr::TableNotFound)?;
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(COUNTED_LATE) {
        drop(mutex);
        crate::tests::test0shuttle_disk::pause(1_000).await;
    }
    open(table)
}

/// The dictionary mutex, or `DB_INTERRUPTED` if a shutdown begins: an idle
/// transaction may keep the schema latch for ever.
async fn enter_mutex(srv: &Srv) -> Result<DictMutexGuard> {
    Ok(srv.dict.mutex_enter_or(srv.trx_sys.closing()).await?)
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
            own = enter_mutex(srv).await?;
            &own
        }
    };
    load_low(srv, g, key).await
}

async fn load_low(
    srv: &Srv,
    g: &DictMutexGuard,
    key: Lookup<'_>,
) -> Result<Option<Arc<DictTable>>> {
    #[cfg(all(test, innodb_shuttle))]
    if bug_is_planted(LATCH_AFTER_MUTEX) {
        drop(srv.dict.freeze_data_dictionary().await);
    }
    let l = srv.loader();
    let r = match key {
        Lookup::Name(n) => l.table_get(g, n.as_bytes(), false).await,
        Lookup::Id(id) => l.table_get_on_id(g, id).await,
    };
    r.map_err(Error::from)
}

/// `ib_table_def_get_flags`.
pub(crate) fn table_flags(schema: &TableSchema) -> u32 {
    let dynamic =
        DICT_TF_COMPACT | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT);
    match schema.format() {
        TblFmt::Redundant => 0,
        TblFmt::Compact => DICT_TF_COMPACT,
        TblFmt::Dynamic => dynamic,
        TblFmt::Compressed => {
            // zip ssize: 1 for 1 KiB .. DICT_TF_ZSSIZE_MAX for 16 KiB.
            let kib = schema.page_size();
            debug_assert!(kib.is_power_of_two() && kib <= 16, "{kib} KiB");
            let ssize = kib.trailing_zeros() + 1;
            debug_assert!(ssize <= DICT_TF_ZSSIZE_MAX);
            dynamic | (ssize << DICT_TF_ZSSIZE_SHIFT)
        }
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

/// `ib_table_get_format`: the format of `t` and, for a compressed table,
/// its page size in **bytes** (`(PAGE_ZIP_MIN_SIZE >> 1) << ssize`), as
/// 1.0.6 reports it to `ib_table_schema_visit` (while
/// `ib_table_schema_create` takes KiB).
pub(crate) fn table_format(t: &DictTable) -> (TblFmt, u32) {
    if t.zip_size() != 0 {
        (TblFmt::Compressed, t.zip_size() as u32)
    } else if !t.is_comp() {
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

/// `ib_copy_index_definition` + `dict_mem_index_create`. `format` has the
/// type bits of [`new_index_format`].
pub(crate) fn index_proto(
    table_name: &str,
    s: &IndexSchema,
    clustered: bool,
    format: u32,
) -> DictIndex {
    let mut type_ = if s.is_unique() { DICT_UNIQUE } else { 0 };
    type_ |= format;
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
pub(crate) fn gen_clust_proto(table_name: &str, format: u32) -> DictIndex {
    let type_ = DICT_CLUSTERED | format;
    DictIndex::new_proto(table_name, GEN_CLUST, 0, type_, 0)
}

/// The index type bits of the key format and the page format that a new index
/// of `table` gets by the settings. For the prefix and the truncated page
/// format, the file format number is raised first, so that it is durable before
/// the index has a page.
pub(crate) async fn new_index_format(
    srv: &Srv,
    table: &DictTable,
) -> Result<u32> {
    let type_ = match srv.cfg.key_format {
        KeyFormat::Normalized => DICT_NORMALIZED,
        KeyFormat::Typed => 0,
    };
    let page_format = srv.cfg.page_format.index_type();
    if page_format == 0 || !table.can_have_prefix_pages(type_) {
        return Ok(type_);
    }
    let type_ = type_ | page_format;
    srv.file_format_max_upgrade(file_format_of_index(type_)).await?;
    Ok(type_)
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
