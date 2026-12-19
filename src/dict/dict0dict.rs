use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use crate::{
    const_assert,
    data::data0types::DATA_N_SYS_COLS,
    dict::{
        dict0err::{DictErr, DictResult},
        dict0table::{Table, TableId},
        dict0types::{Index, IndexId},
    },
};

/// The size of a big row in InnoDB.
const BIG_ROW_SIZE: usize = 1024;

/// The `Dict` struct represents a dictionary in the InnoDB storage engine.
/// It is responsible for managing the metadata of tables and indexes.
pub struct Dict {
    /// Inner dictionary structure containing tables.
    inner: Arc<Mutex<DictInner>>,
}

/// Inner structure for the dictionary that holds the tables.
/// This structure is wrapped in a Mutex to allow safe concurrent access.
/// It contains two hashmaps:
/// - `tables`: Maps table names to their corresponding `Arc<Table>`.
/// - `tables_by_id`: Maps table IDs to their corresponding `Arc<Table>`.
///   This allows for efficient retrieval of tables by both name and ID.
///
pub struct DictInner {
    /// Hashmap of tables based on table name.
    tables: HashMap<String, Arc<Table>>,
    /// Hashmap of tables based on table id.
    tables_by_id: HashMap<TableId, Arc<Table>>,
}

/// Implementation of the Dict struct, which provides methods to manage the dictionary of tables.
/// This includes adding tables to the cache, retrieving tables by name or ID,
/// and checking if a column name is reserved in InnoDB.
///
impl Default for Dict {
    fn default() -> Self {
        Self::new()
    }
}

impl Dict {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(DictInner {
                tables: Default::default(),
                tables_by_id: Default::default(),
            })),
        }
    }

    /// Determines if a table name is reserved in InnoDB.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the table to check.
    ///
    /// /// # Returns
    ///
    /// A boolean indicating whether the table name is reserved.
    ///
    pub fn col_name_is_reserved(name: &str) -> bool {
        // Check if the column name is reserved in InnoDB.
        const_assert!(DATA_N_SYS_COLS == 3, "error DATA_N_SYS_COLS must be 3");
        matches!(name, "DB_ROW_ID" | "DB_TRX_ID" | "DB_ROLL_PTR")
    }

    /// Adds a table to the cache.
    ///
    /// Fails with `DuplicateKey` and leaves the cache unchanged if a table
    /// with the same name or id is already cached (1.0.6 asserts this with
    /// `ut_a` in `dict_table_add_to_cache`; the check used to be debug
    /// only, so release builds silently replaced the cached table).
    ///
    /// # Arguments
    ///
    /// * `table` - An `Arc<Table>` representing the table to add.
    ///
    pub fn table_add_to_cache(&self, table: Arc<Table>) -> DictResult<()> {
        let mut inner = self.inner.lock().unwrap();
        let table_name = table.get_name().to_string();
        let table_id = table.get_id();

        if inner.tables.contains_key(&table_name)
            || inner.tables_by_id.contains_key(&table_id)
        {
            return Err(DictErr::DuplicateKey);
        }

        inner.tables.insert(table_name, table.clone());
        inner.tables_by_id.insert(table_id, table.clone());

        table.set_cached();

        let row_len = table
            .get_cols()
            .iter()
            .map(|col| col.get_max_size())
            .sum::<usize>();

        if row_len > BIG_ROW_SIZE {
            table.set_big_rows();
        }
        Ok(())
    }

    /// Retrieves a table by its ID from the cache.
    ///
    /// # Arguments
    ///
    /// * `table_id` - The ID of the table to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Table>>` containing the table if found, or `None` if not found.
    ///
    pub fn table_find_by_id(&self, table_id: TableId) -> Option<Arc<Table>> {
        let inner = self.inner.lock().unwrap();
        inner.tables_by_id.get(&table_id).cloned()
    }

    /// Retrieves a table by its name from the cache.
    ///
    /// # Arguments
    ///
    /// * `table_name` - The name of the table to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Table>>` containing the table if found, or `None` if not found.
    ///
    pub fn table_find_by_name(
        &self,
        table_name: &String,
    ) -> Option<Arc<Table>> {
        let inner = self.inner.lock().unwrap();
        inner.tables.get(table_name).cloned()
    }

    /// Retrieves an index by its name from the cache.
    ///
    /// # Arguments
    ///
    /// * `index_name` - The name of the index to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Index>>` containing the table that has the index or `None` if not found.
    ///
    pub fn index_find_by_id(&self, index_id: IndexId) -> Option<Arc<Index>> {
        let inner = self.inner.lock().unwrap();
        for table in inner.tables_by_id.values() {
            for index in table.get_indexes() {
                if index.get_id() == index_id {
                    return Some(index.clone());
                }
            }
        }

        None
    }
}

// ===========================================================================
// The 1.0.6 dictionary cache (`dict_sys_t`).
//
// `Dict` above is the interim cache of the legacy `Table`/`Index` types the
// B-tree code still uses. `DictSys` is the cache of the 1.0.6 objects of
// `dict0mem.rs`; INTEGRATION(btr, row, api): the integration step moves
// every user to `DictSys` and removes `Dict`.

use std::collections::{BTreeMap, VecDeque};

use tokio::sync::{
    Mutex as AsyncMutex, OwnedMutexGuard, OwnedRwLockReadGuard,
    OwnedRwLockWriteGuard, RwLock as AsyncRwLock,
};

use crate::data::data0types::{DATA_INT, DATA_UNSIGNED};
use crate::dict::dict0mem::{
    DICT_FOREIGN_ON_DELETE_SET_NULL, DICT_FOREIGN_ON_UPDATE_SET_NULL, DictCol,
    DictForeign, DictIndex, DictName, DictTable, dict_tables_have_same_db,
    dtype_is_binary_string_type, dtype_is_non_binary_string_type,
};
use crate::{
    dict::dict0boot::{DICT_HDR_ROW_ID_WRITE_MARGIN, DictHeaderOps},
    innodb::innodb0types::PageNo,
};

/// `DICT_TABLES_ID`..`DICT_FIELDS_ID`: ids up to this one are the system
/// tables that are always cached (`dict_table_get_on_id`).
const DICT_FIELDS_ID: u64 = 4;

/// `dict_ibfk`: the infix of generated foreign key constraint ids.
pub const DICT_IBFK: &[u8] = b"_ibfk_";

/// The cache proper. Protected by `DictSys::cache`, a short-held mutex
/// that is never held across an `.await`.
#[derive(Default)]
struct DictCache {
    /// `table_id_hash`: the tables by id.
    tables: HashMap<u64, Arc<DictTable>>,
    /// `table_hash`: table ids by name.
    names: HashMap<DictName, u64>,
    /// `table_LRU`: most recently added first.
    lru: VecDeque<u64>,
    /// The foreign key constraints of cached tables, by id.
    foreigns: BTreeMap<DictName, DictForeign>,
}

/// `dict_sys_t`: the dictionary cache and its latches.
///
/// # Latches
///
/// * [`DictSys::cache`] (internal) protects the hash tables. It is a plain
///   mutex held only for the duration of one cache method, never across an
///   `.await`; every method below takes it.
/// * [`DictSys::mutex_enter`] is the 1.0.6 `dict_sys->mutex` *as a
///   protocol*: it serializes the operations that read or write the system
///   tables (loading a table definition, DDL) across `.await` points. It is
///   an async mutex, acquired after the dictionary operation latch.
/// * [`DictSys::lock_data_dictionary`] / [`DictSys::freeze_data_dictionary`]
///   take `dict_operation_lock` in X / S mode (an async RW latch); the X
///   form also enters the mutex, like `dict_lock_data_dictionary`.
///
/// Latch order: operation latch, then the dict mutex, then `cache`.
pub struct DictSys {
    cache: Mutex<DictCache>,
    mutex: Arc<AsyncMutex<()>>,
    operation_lock: Arc<AsyncRwLock<()>>,
    /// `dict_sys->row_id`: the next row id for tables without a primary
    /// key. An async mutex, as the header flush is I/O.
    row_id: AsyncMutex<u64>,
    /// `ddl_drop_list`: tables whose DROP waits for their handles to
    /// close.
    drop_list: Mutex<Vec<DictName>>,
}

/// `dict_sys->mutex` held across `.await` points.
pub struct DictMutexGuard {
    _guard: OwnedMutexGuard<()>,
}

/// The dictionary latch a transaction holds
/// (`trx->dict_operation_lock_mode`).
pub enum DictLatch {
    /// `RW_S_LATCH`: `dict_freeze_data_dictionary`.
    Shared(OwnedRwLockReadGuard<()>),
    /// `RW_X_LATCH`: `dict_lock_data_dictionary` (the operation latch in X
    /// mode and the dictionary mutex).
    Exclusive(OwnedRwLockWriteGuard<()>, DictMutexGuard),
}

impl DictLatch {
    /// Whether this is the X latch.
    pub fn is_exclusive(&self) -> bool {
        matches!(self, DictLatch::Exclusive(..))
    }

    /// The dictionary mutex guard of the X latch.
    pub fn mutex_guard(&self) -> Option<&DictMutexGuard> {
        match self {
            DictLatch::Exclusive(_, m) => Some(m),
            DictLatch::Shared(_) => None,
        }
    }
}

impl Default for DictSys {
    fn default() -> Self {
        Self::new()
    }
}

impl DictSys {
    /// `dict_init`: an empty cache.
    pub fn new() -> Self {
        DictSys {
            cache: Mutex::new(DictCache::default()),
            mutex: Arc::new(AsyncMutex::new(())),
            operation_lock: Arc::new(AsyncRwLock::new(())),
            row_id: AsyncMutex::new(0),
            drop_list: Mutex::new(Vec::new()),
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, DictCache> {
        self.cache.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `dict_mutex_enter`.
    pub async fn mutex_enter(&self) -> DictMutexGuard {
        DictMutexGuard { _guard: self.mutex.clone().lock_owned().await }
    }

    /// `dict_lock_data_dictionary`: X-latches the operation latch, then
    /// enters the dictionary mutex.
    pub async fn lock_data_dictionary(&self) -> DictLatch {
        let x = self.operation_lock.clone().write_owned().await;
        let m = self.mutex_enter().await;
        DictLatch::Exclusive(x, m)
    }

    /// `dict_freeze_data_dictionary`: S-latches the operation latch.
    pub async fn freeze_data_dictionary(&self) -> DictLatch {
        DictLatch::Shared(self.operation_lock.clone().read_owned().await)
    }

    /// Sets the row id counter (`dict_boot`).
    pub async fn set_row_id(&self, row_id: u64) {
        *self.row_id.lock().await = row_id;
    }

    /// `dict_sys_get_new_row_id`: returns the next row id. When the id is
    /// a multiple of `DICT_HDR_ROW_ID_WRITE_MARGIN` it is first written
    /// to the dictionary header, so that the counter on disk is never more
    /// than the margin behind (see `dict_boot_row_id`).
    pub async fn get_new_row_id<H: DictHeaderOps>(
        &self,
        hdr: &H,
    ) -> DictResult<u64> {
        let mut row_id = self.row_id.lock().await;
        let id = *row_id;
        if id % DICT_HDR_ROW_ID_WRITE_MARGIN == 0 {
            hdr.flush_row_id(id).await?;
        }
        *row_id += 1;
        Ok(id)
    }

    /// `ddl_add_table_to_background_drop_list`: false if the table is
    /// already in the list.
    pub fn add_to_background_drop_list(&self, name: &DictName) -> bool {
        let mut l = self.drop_list.lock().unwrap_or_else(|p| p.into_inner());
        if l.contains(name) {
            return false;
        }
        l.push(name.clone());
        true
    }

    /// The tables waiting to be dropped in the background.
    pub fn background_drop_list(&self) -> Vec<DictName> {
        self.drop_list.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Removes `name` from the background drop list.
    pub fn remove_from_background_drop_list(&self, name: &DictName) {
        self.drop_list
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|n| n != name);
    }

    /// `dict_table_replace_index_in_foreign_list`: the constraints of
    /// table `table_id` that use index `index_name` switch to another
    /// index of the table with the same leading columns, or to none.
    pub fn table_replace_index_in_foreign_list(
        &self,
        table_id: u64,
        index_name: &DictName,
    ) {
        let mut c = self.cache();
        let Some(t) = c.tables.get(&table_id).cloned() else { return };
        for id in &t.foreign_list {
            let Some(f) = c.foreigns.get_mut(id) else { continue };
            if f.foreign_index.as_ref() != Some(index_name) {
                continue;
            }
            let cols = &f.foreign_col_names[..f.n_fields];
            f.foreign_index = t
                .indexes
                .iter()
                .filter(|i| i.name != *index_name)
                .find(|i| {
                    i.n_fields >= cols.len()
                        && cols.iter().enumerate().all(|(k, n)| {
                            i.fields[k].prefix_len == 0
                                && i.fields[k]
                                    .name
                                    .as_bytes()
                                    .eq_ignore_ascii_case(n.as_bytes())
                        })
                })
                .map(|i| i.name.clone());
        }
    }

    /// `dict_col_name_is_reserved`: `DB_ROW_ID`, `DB_TRX_ID` or
    /// `DB_ROLL_PTR`, compared case-insensitively.
    pub fn col_name_is_reserved(name: &[u8]) -> bool {
        const_assert!(DATA_N_SYS_COLS == 3, "error DATA_N_SYS_COLS must be 3");
        [&b"DB_ROW_ID"[..], b"DB_TRX_ID", b"DB_ROLL_PTR"]
            .iter()
            .any(|r| r.eq_ignore_ascii_case(name))
    }

    /// `dict_table_add_to_cache`: adds the system columns, computes
    /// `big_rows` and inserts the table in the name and id hashes and at
    /// the head of the LRU list. Fails with `DuplicateKey` (the `ut_a` of
    /// 1.0.6) if a table with the same name or id is cached.
    pub fn table_add_to_cache(
        &self,
        mut table: DictTable,
    ) -> DictResult<Arc<DictTable>> {
        let mut c = self.cache();
        if c.names.contains_key(&table.name)
            || c.tables.contains_key(&table.id)
        {
            return Err(DictErr::DuplicateKey);
        }
        table.add_system_columns();
        table.cached = true;
        table.big_rows = table.compute_big_rows();
        let id = table.id;
        let name = table.name.clone();
        let table = Arc::new(table);
        c.tables.insert(id, table.clone());
        c.names.insert(name, id);
        c.lru.push_front(id);
        Ok(table)
    }

    /// `dict_table_check_if_in_cache_low`: the cached table called
    /// `name`.
    pub fn table_check_if_in_cache(
        &self,
        name: &[u8],
    ) -> Option<Arc<DictTable>> {
        let c = self.cache();
        let id = c.names.get(name)?;
        c.tables.get(id).cloned()
    }

    /// The cached table with id `id` (the hash lookup of
    /// `dict_table_get_on_id_low`).
    pub fn table_get_on_id_in_cache(&self, id: u64) -> Option<Arc<DictTable>> {
        self.cache().tables.get(&id).cloned()
    }

    /// Whether `id` is a system table that is always cached
    /// (`table_id <= DICT_FIELDS_ID` in `dict_table_get_on_id`).
    pub fn is_boot_table_id(id: u64) -> bool {
        id <= DICT_FIELDS_ID
    }

    /// Number of cached tables.
    pub fn n_tables(&self) -> usize {
        self.cache().tables.len()
    }

    /// The cached tables, most recently added first (`table_LRU`).
    pub fn tables_lru(&self) -> Vec<Arc<DictTable>> {
        let c = self.cache();
        c.lru.iter().filter_map(|id| c.tables.get(id).cloned()).collect()
    }

    /// Applies `f` to a copy of cached table `id` and publishes the copy.
    /// Returns `TableNotFound` if the table is not cached. A rename must
    /// go through [`Self::table_rename_in_cache`].
    pub fn update_table<R>(
        &self,
        id: u64,
        f: impl FnOnce(&mut DictTable) -> DictResult<R>,
    ) -> DictResult<R> {
        let mut c = self.cache();
        let old = c.tables.get(&id).ok_or(DictErr::TableNotFound)?;
        let mut t = (**old).clone();
        let r = f(&mut t)?;
        debug_assert_eq!(t.id, id);
        debug_assert_eq!(t.name, old.name);
        c.tables.insert(id, Arc::new(t));
        Ok(r)
    }

    /// `dict_index_add_to_cache`: adds prototype `index` to cached table
    /// `table_id` with root `page_no`. See [`DictTable::add_index`].
    pub fn index_add_to_cache(
        &self,
        table_id: u64,
        index: DictIndex,
        page_no: PageNo,
        strict: bool,
    ) -> DictResult<Arc<DictIndex>> {
        self.update_table(table_id, |t| t.add_index(index, page_no, strict))
    }

    /// `dict_index_remove_from_cache`.
    pub fn index_remove_from_cache(
        &self,
        table_id: u64,
        index_id: u64,
    ) -> DictResult<Arc<DictIndex>> {
        self.update_table(table_id, |t| {
            t.remove_index(index_id).ok_or(DictErr::Error)
        })
    }

    /// Sets the root page number of a cached index (`index->page`).
    pub fn index_set_page(
        &self,
        table_id: u64,
        index_id: u64,
        page: PageNo,
    ) -> DictResult<()> {
        self.update_table(table_id, |t| {
            if t.set_index_page(index_id, page) {
                Ok(())
            } else {
                Err(DictErr::Error)
            }
        })
    }

    /// `dict_index_find_on_id_low`: the cached index with id `id`, and its
    /// table.
    pub fn index_find_on_id(
        &self,
        id: u64,
    ) -> Option<(Arc<DictTable>, Arc<DictIndex>)> {
        let c = self.cache();
        c.lru.iter().find_map(|tid| {
            let t = c.tables.get(tid)?;
            let i = t.index_on_id(id)?;
            Some((t.clone(), i.clone()))
        })
    }

    /// `dict_index_get_if_in_cache_low`.
    pub fn index_get_if_in_cache(&self, id: u64) -> Option<Arc<DictIndex>> {
        self.index_find_on_id(id).map(|(_, i)| i)
    }

    /// `dict_table_increment_handle_count`.
    pub fn table_increment_handle_count(&self, table: &DictTable) {
        table.shared.inc_handles();
    }

    /// `dict_table_decrement_handle_count`. Panics on underflow (`ut_a`).
    pub fn table_decrement_handle_count(&self, table: &DictTable) {
        table.shared.dec_handles();
    }

    /// `dict_table_get` restricted to the cache: the table and, if
    /// `ref_count`, one more open handle.
    pub fn table_get_cached(
        &self,
        name: &[u8],
        ref_count: bool,
    ) -> Option<Arc<DictTable>> {
        let t = self.table_check_if_in_cache(name)?;
        if ref_count {
            t.shared.inc_handles();
        }
        Some(t)
    }

    /// `dict_table_rename_in_cache` (without the `.ibd` rename, which is
    /// the caller's: INTEGRATION(fil)). Fails with `DuplicateKey` if a
    /// table called `new_name` is cached.
    ///
    /// With `rename_also_foreigns`, the constraints of the table follow
    /// the new name (generated `<old>_ibfk_<n>` ids get the new prefix,
    /// user-named `db/name` ids get the new database); otherwise the
    /// constraints are dropped from the cache, as in an ALTER TABLE.
    pub fn table_rename_in_cache(
        &self,
        table_id: u64,
        new_name: &[u8],
        rename_also_foreigns: bool,
    ) -> DictResult<()> {
        let mut c = self.cache();
        if c.names.contains_key(new_name) {
            return Err(DictErr::DuplicateKey);
        }
        let old = c.tables.get(&table_id).ok_or(DictErr::TableNotFound)?;
        let mut t = (**old).clone();
        let old_name = t.name.clone();
        let new_name = DictName::from(new_name);
        c.names.remove(&old_name);
        c.names.insert(new_name.clone(), table_id);
        t.name = new_name.clone();
        for index in &mut t.indexes {
            Arc::make_mut(index).table_name = new_name.clone();
        }
        if !rename_also_foreigns {
            for id in std::mem::take(&mut t.foreign_list) {
                Self::foreign_remove_locked(&mut c, &id);
            }
            for id in std::mem::take(&mut t.referenced_list) {
                if let Some(f) = c.foreigns.get_mut(&id) {
                    f.referenced_index = None;
                }
            }
            c.tables.insert(table_id, Arc::new(t));
            return Ok(());
        }
        // Rename the constraints of the table.
        let mut renamed = Vec::new();
        for id in std::mem::take(&mut t.foreign_list) {
            let Some(mut f) = c.foreigns.remove(&id) else { continue };
            f.foreign_table_name = new_name.clone();
            let old_id = f.id.as_bytes().to_vec();
            if old_id.contains(&b'/') {
                let on = old_name.as_bytes();
                let new_id = if old_id.len() > on.len() + DICT_IBFK.len()
                    && old_id.starts_with(on)
                    && old_id[on.len()..].starts_with(DICT_IBFK)
                {
                    // A generated id: replace the `db/table` prefix.
                    let mut v = new_name.as_bytes().to_vec();
                    v.extend_from_slice(&old_id[on.len()..]);
                    v
                } else {
                    // A user-given id: replace the database prefix.
                    let nn = new_name.as_bytes();
                    let db_len = super::dict0mem::dict_get_db_name_len(nn) + 1;
                    let mut v = nn[..db_len.min(nn.len())].to_vec();
                    v.extend_from_slice(super::dict0mem::dict_remove_db_name(
                        &old_id,
                    ));
                    v
                };
                f.id = DictName::from(new_id);
            }
            renamed.push((id, f));
        }
        for (old_id, f) in renamed {
            // The referenced table lists the constraint by id.
            if f.referenced_table_name == old_name
                || f.referenced_table_name == new_name
            {
                for r in &mut t.referenced_list {
                    if *r == old_id {
                        *r = f.id.clone();
                    }
                }
            } else if let Some(&rid) = c.names.get(&f.referenced_table_name)
                && let Some(rt) = c.tables.get(&rid)
            {
                let mut rt = (**rt).clone();
                for r in &mut rt.referenced_list {
                    if *r == old_id {
                        *r = f.id.clone();
                    }
                }
                c.tables.insert(rid, Arc::new(rt));
            }
            t.foreign_list.push(f.id.clone());
            c.foreigns.insert(f.id.clone(), f);
        }
        for id in &t.referenced_list {
            if let Some(f) = c.foreigns.get_mut(id) {
                f.referenced_table_name = new_name.clone();
            }
        }
        c.tables.insert(table_id, Arc::new(t));
        Ok(())
    }

    /// `dict_table_change_id_in_cache`.
    pub fn table_change_id_in_cache(
        &self,
        table_id: u64,
        new_id: u64,
    ) -> DictResult<()> {
        let mut c = self.cache();
        if c.tables.contains_key(&new_id) {
            return Err(DictErr::DuplicateKey);
        }
        let old = c.tables.remove(&table_id).ok_or(DictErr::TableNotFound)?;
        let mut t = (*old).clone();
        t.id = new_id;
        for index in &mut t.indexes {
            Arc::make_mut(index).table_id = new_id;
        }
        c.names.insert(t.name.clone(), new_id);
        for id in c.lru.iter_mut() {
            if *id == table_id {
                *id = new_id;
            }
        }
        c.tables.insert(new_id, Arc::new(t));
        Ok(())
    }

    /// `dict_table_remove_from_cache`: removes the table, its indexes and
    /// its foreign key constraints; constraints of other tables that refer
    /// to it lose their referenced index.
    pub fn table_remove_from_cache(
        &self,
        table_id: u64,
    ) -> DictResult<Arc<DictTable>> {
        let mut c = self.cache();
        let t = c.tables.remove(&table_id).ok_or(DictErr::TableNotFound)?;
        for id in &t.foreign_list {
            Self::foreign_remove_locked(&mut c, id);
        }
        for id in &t.referenced_list {
            if let Some(f) = c.foreigns.get_mut(id) {
                f.referenced_index = None;
            }
        }
        c.names.remove(&t.name);
        c.lru.retain(|&id| id != table_id);
        Ok(t)
    }

    /// `dict_foreign_remove_from_cache` with the cache locked.
    fn foreign_remove_locked(c: &mut DictCache, id: &DictName) {
        let Some(f) = c.foreigns.remove(id) else { return };
        for name in [&f.referenced_table_name, &f.foreign_table_name] {
            if let Some(&tid) = c.names.get(name)
                && let Some(t) = c.tables.get(&tid)
            {
                let mut t = (**t).clone();
                t.referenced_list.retain(|x| x != id);
                t.foreign_list.retain(|x| x != id);
                c.tables.insert(tid, Arc::new(t));
            }
        }
    }

    /// `dict_foreign_remove_from_cache`.
    pub fn foreign_remove_from_cache(&self, id: &[u8]) {
        let mut c = self.cache();
        Self::foreign_remove_locked(&mut c, &DictName::from(id));
    }

    /// The cached foreign key constraint `id`.
    pub fn foreign_get(&self, id: &[u8]) -> Option<DictForeign> {
        self.cache().foreigns.get(id).cloned()
    }

    /// `dict_foreign_add_to_cache`: links the constraint to the cached
    /// referenced table and then to the cached foreign table, finding in
    /// each the index whose first fields are the constraint columns
    /// ([`dict_foreign_find_index`]; the column types must match those of
    /// the index already found on the other side, with the charsets if
    /// `check_charsets`, and for an `ON ... SET NULL` constraint no foreign
    /// column may be NOT NULL), and stores it. If the constraint is already
    /// cached, only the missing links are added. Fails with
    /// `CannotAddConstraint` if no matching index exists (nothing is
    /// changed then). Panics (`ut_a`) if neither table is cached.
    pub fn foreign_add_to_cache(
        &self,
        foreign: DictForeign,
        check_charsets: bool,
    ) -> DictResult<()> {
        let mut c = self.cache();
        let mut f = c.foreigns.get(&foreign.id).cloned().unwrap_or(foreign);
        let ref_id = c.names.get(&f.referenced_table_name).copied();
        let for_id = c.names.get(&f.foreign_table_name).copied();
        if ref_id.is_none() && for_id.is_none() {
            return Err(DictErr::CannotAddConstraint);
        }
        let n = f.n_fields;
        let mut updates: Vec<DictTable> = Vec::new();
        if let Some(rid) = ref_id
            && f.referenced_index.is_none()
        {
            let rt = (*c.tables[&rid]).clone();
            let types_idx = match (&f.foreign_index, for_id) {
                (Some(name), Some(fid)) => {
                    c.tables[&fid].index_on_name(name.as_bytes()).cloned()
                }
                _ => None,
            };
            let index = dict_foreign_find_index(
                &rt,
                &f.referenced_col_names[..n],
                types_idx.as_deref(),
                check_charsets,
                false,
            )
            .ok_or(DictErr::CannotAddConstraint)?;
            f.referenced_index = Some(index.name.clone());
            let mut rt = rt;
            if !rt.referenced_list.contains(&f.id) {
                rt.referenced_list.push(f.id.clone());
            }
            updates.push(rt);
        }
        if let Some(fid) = for_id
            && f.foreign_index.is_none()
        {
            let ft = updates
                .iter()
                .find(|t| t.id == fid)
                .cloned()
                .unwrap_or_else(|| (*c.tables[&fid]).clone());
            let types_idx = match (&f.referenced_index, ref_id) {
                (Some(name), Some(rid)) => updates
                    .iter()
                    .find(|t| t.id == rid)
                    .and_then(|t| t.index_on_name(name.as_bytes()).cloned())
                    .or_else(|| {
                        c.tables[&rid].index_on_name(name.as_bytes()).cloned()
                    }),
                _ => None,
            };
            let index = dict_foreign_find_index(
                &ft,
                &f.foreign_col_names[..n],
                types_idx.as_deref(),
                check_charsets,
                f.type_
                    & (DICT_FOREIGN_ON_DELETE_SET_NULL
                        | DICT_FOREIGN_ON_UPDATE_SET_NULL)
                    != 0,
            )
            .ok_or(DictErr::CannotAddConstraint)?;
            f.foreign_index = Some(index.name.clone());
            let mut ft = ft;
            if !ft.foreign_list.contains(&f.id) {
                ft.foreign_list.push(f.id.clone());
            }
            updates.retain(|t| t.id != fid);
            updates.push(ft);
        }
        for t in updates {
            c.tables.insert(t.id, Arc::new(t));
        }
        c.foreigns.insert(f.id.clone(), f);
        Ok(())
    }

    /// `dict_table_get_highest_foreign_id`: the highest `<n>` of the
    /// generated constraint ids `<table>_ibfk_<n>` of cached table `table`
    /// (0 if none).
    pub fn table_get_highest_foreign_id(&self, table: &DictTable) -> u64 {
        let c = self.cache();
        let name = table.name.as_bytes();
        table
            .foreign_list
            .iter()
            .filter_map(|id| {
                let id = c.foreigns.get(id)?.id.as_bytes();
                let rest = id.strip_prefix(name)?.strip_prefix(DICT_IBFK)?;
                // strtoul up to the end of the string.
                if rest.is_empty() || !rest.iter().all(u8::is_ascii_digit) {
                    return None;
                }
                std::str::from_utf8(rest).ok()?.parse::<u64>().ok()
            })
            .max()
            .unwrap_or(0)
    }

    /// The cached constraints of `table` (`foreign_list`) and those
    /// referring to it (`referenced_list`), in list order.
    pub fn table_foreigns(
        &self,
        table: &DictTable,
    ) -> (Vec<DictForeign>, Vec<DictForeign>) {
        let c = self.cache();
        let get = |ids: &[DictName]| {
            ids.iter().filter_map(|id| c.foreigns.get(id).cloned()).collect()
        };
        (get(&table.foreign_list), get(&table.referenced_list))
    }

    /// Whether table `table` is referenced by a constraint of another
    /// table that blocks a DROP/TRUNCATE (`check_foreigns`), unless
    /// `drop_db` and both tables are in the same database.
    pub fn table_referenced_by_other(
        &self,
        table: &DictTable,
        drop_db: bool,
    ) -> Option<DictName> {
        let c = self.cache();
        table.referenced_list.iter().find_map(|id| {
            let f = c.foreigns.get(id)?;
            if f.foreign_table_name == table.name {
                return None;
            }
            if drop_db
                && dict_tables_have_same_db(
                    table.name.as_bytes(),
                    f.foreign_table_name.as_bytes(),
                )
            {
                return None;
            }
            Some(f.foreign_table_name.clone())
        })
    }
}

/// `dict_foreign_find_index`: the first index of `table` (other than
/// `types_idx` and indexes to be dropped) whose first `columns.len()`
/// fields are whole columns with these names (compared
/// case-insensitively, as `ib_utf8_strcasecmp`) and, if `types_idx` is
/// given, of types comparable with its first fields
/// ([`cmp_cols_are_equal`]). With `check_null`, the search fails as soon
/// as a matching column is declared NOT NULL.
pub fn dict_foreign_find_index<'t>(
    table: &'t DictTable,
    columns: &[DictName],
    types_idx: Option<&DictIndex>,
    check_charsets: bool,
    check_null: bool,
) -> Option<&'t Arc<DictIndex>> {
    for index in &table.indexes {
        if index.to_be_dropped
            || types_idx.is_some_and(|t| {
                t.id == index.id && t.table_id == index.table_id
            })
            || index.n_fields < columns.len()
        {
            continue;
        }
        let mut matched = true;
        for (i, name) in columns.iter().enumerate() {
            let field = &index.fields[i];
            let col_name = table.col_name(field.col().ind);
            if field.prefix_len != 0
                || !col_name.as_bytes().eq_ignore_ascii_case(name.as_bytes())
            {
                matched = false;
                break;
            }
            if check_null && field.col().is_not_null() {
                return None;
            }
            if let Some(t) = types_idx
                && !cmp_cols_are_equal(
                    field.col(),
                    t.fields[i].col(),
                    check_charsets,
                )
            {
                matched = false;
                break;
            }
        }
        if matched {
            return Some(index);
        }
    }
    None
}

/// `cmp_cols_are_equal` (`rem/rem0cmp.c`): whether values of the two
/// columns can be compared: non-binary strings with the same
/// charset-collation (if `check_charsets`), binary strings, or the same
/// main type (integers also with the same signedness and length).
pub fn cmp_cols_are_equal(
    col1: &DictCol,
    col2: &DictCol,
    check_charsets: bool,
) -> bool {
    if dtype_is_non_binary_string_type(col1.mtype, col1.prtype)
        && dtype_is_non_binary_string_type(col2.mtype, col2.prtype)
    {
        return !check_charsets
            || (col1.prtype >> 16) & 0xFF == (col2.prtype >> 16) & 0xFF;
    }
    if dtype_is_binary_string_type(col1.mtype, col1.prtype)
        && dtype_is_binary_string_type(col2.mtype, col2.prtype)
    {
        return true;
    }
    if col1.mtype != col2.mtype {
        return false;
    }
    let int = col1.mtype as usize == DATA_INT;
    if int
        && (col1.prtype as usize & DATA_UNSIGNED)
            != (col2.prtype as usize & DATA_UNSIGNED)
    {
        return false;
    }
    !int || col1.len == col2.len
}
