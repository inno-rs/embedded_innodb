//! The 1.0.6 dictionary cache (`dict_sys_t`) of the objects of
//! `dict0mem.rs` (`dict/dict0dict.c`).

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Weak},
};

use crate::data::data0types::{DATA_INT, DATA_UNSIGNED};
use crate::dict::dict0mem::{
    DICT_CLUSTERED, DICT_FOREIGN_ON_DELETE_SET_NULL,
    DICT_FOREIGN_ON_UPDATE_SET_NULL, DICT_UNIQUE, DictCol, DictForeign,
    DictIndex, DictName, DictTable, OpenHandle, TableShared,
    dict_tables_have_same_db, dtype_is_binary_string_type,
    dtype_is_non_binary_string_type, file_format_of_index,
};
use crate::trx::trx0types::DbErr;
use crate::{
    const_assert,
    data::data0types::DATA_N_SYS_COLS,
    dict::dict0err::{DictErr, DictResult},
};
use crate::{
    dict::dict0boot::{
        DICT_HDR_ROW_ID_WRITE_MARGIN, DictHeaderOps, SYS_FOREIGN,
        SYS_FOREIGN_COLS,
    },
    innodb::innodb0types::{PageNo, SpaceId},
    rem::rem0types::{
        DICT_NORMALIZED, DICT_PREFIX_PAGES, DICT_TRUNCATED_PAGES,
    },
    ut::ut0hash::IdMap,
    ut::ut0sync::{
        AsyncMutex, AsyncMutexGuard, AsyncRwLock, AtomicBool, AtomicU32,
        Mutex, MutexGuard, Ordering, OwnedMutexGuard, OwnedRwLockReadGuard,
        OwnedRwLockWriteGuard, select,
    },
};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    api::api0shuttle_tests::{CHANGE_OVERLOOKED, HALF_LOADED_FOUND},
    tests::test0shuttle::bug_is_planted,
};

/// The bits of `SYS_INDEXES.TYPE` that this build knows.
const KNOWN_INDEX_TYPES: u32 = DICT_CLUSTERED
    | DICT_UNIQUE
    | DICT_NORMALIZED
    | DICT_PREFIX_PAGES
    | DICT_TRUNCATED_PAGES;

/// `DICT_TABLES_ID`..`DICT_FIELDS_ID`: ids up to this one are the system
/// tables that are always cached (`dict_table_get_on_id`).
const DICT_FIELDS_ID: u64 = 4;

/// `dict_ibfk`: the infix of generated foreign key constraint ids.
pub const DICT_IBFK: &[u8] = b"_ibfk_";

/// A table to look up.
#[derive(Clone, Copy)]
pub(crate) enum Lookup<'a> {
    Name(&'a str),
    Id(u64),
}

/// The cache proper. Protected by `DictSys::cache`, a short-held mutex
/// that is never held across an `.await`.
#[derive(Clone, Default)]
struct DictCache {
    /// `table_id_hash`: the tables by id.
    tables: IdMap<u64, Arc<DictTable>>,
    /// `table_hash`: table ids by name.
    names: HashMap<DictName, u64>,
    /// `table_LRU`: most recently added first.
    lru: VecDeque<u64>,
    /// The foreign key constraints of cached tables, by id.
    foreigns: BTreeMap<DictName, DictForeign>,
    /// The ids of the tables whose load isn't finished: that of a table, and
    /// those of tables that its constraints need.
    loading: Vec<u64>,
}

impl DictCache {
    /// Takes table `id` out, whose load has failed. Its constraints stay if
    /// the other table is cached, but without the index of this one.
    fn remove_half_loaded(&mut self, id: u64) {
        let Some(t) = self.tables.remove(&id) else { return };
        self.names.remove(&t.name);
        self.lru.retain(|i| *i != id);
        for id in &t.foreign_list {
            if let Some(f) = self.foreigns.get_mut(id) {
                f.foreign_index = None;
            }
        }
        for id in &t.referenced_list {
            if let Some(f) = self.foreigns.get_mut(id) {
                f.referenced_index = None;
            }
        }
        for id in t.foreign_list.iter().chain(&t.referenced_list) {
            if self.foreigns.get(id).is_some_and(|f| {
                !self.names.contains_key(&f.foreign_table_name)
                    && !self.names.contains_key(&f.referenced_table_name)
            }) {
                self.foreigns.remove(id);
            }
        }
    }
}

/// A table that is being loaded. If this is dropped before
/// [`Loading::finish`], because the load fails or its future is dropped, the
/// table leaves the cache.
pub(crate) struct Loading<'a> {
    sys: &'a DictSys,
    id: u64,
}

impl Loading<'_> {
    /// Shows the table to everybody.
    pub(crate) fn finish(self) {
        let mut c = self.sys.cache();
        c.loading.retain(|id| *id != self.id);
        if let Some(t) = c.tables.get(&self.id) {
            t.shared.set_gone(t.dropped);
        }
    }
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        let mut c = self.sys.cache();
        if c.loading.contains(&self.id) {
            c.loading.retain(|id| *id != self.id);
            #[cfg(test)]
            if is_planted(Plant::HalfLoadedTableStays) {
                return;
            }
            c.remove_half_loaded(self.id);
        }
    }
}

/// A dropped index whose drop is committed, but whose tree is still there, or
/// the file of a table whose creation was undone.
#[derive(Clone, Debug)]
pub struct DroppedIndex {
    /// The index id: that of its row under table id 0 in SYS_INDEXES. 0 for
    /// only a file.
    pub id: u64,
    /// Its table, whose open cursors may still use the tree. `None` for a
    /// drop before the start of the engine.
    pub table: Option<Arc<TableShared>>,
    /// The id of the table, if the whole table was dropped, or 0.
    pub table_id: u64,
    /// The tablespace whose file goes with the index, or 0.
    pub space: SpaceId,
    /// Not an index, but the directory of a dropped database, whose name ends
    /// in `/`.
    pub directory: Option<DictName>,
}

impl DroppedIndex {
    /// Whether an open cursor or a foreign key check may use the tree.
    pub fn is_in_use(&self) -> bool {
        #[cfg(all(test, innodb_shuttle))]
        if [
            crate::api::api0shuttle_tests::CURSORS_OVERLOOKED,
            crate::api::api0shuttle_tests::TRUNCATE_OVERLOOKED,
        ]
        .into_iter()
        .any(crate::tests::test0shuttle::bug_is_planted)
        {
            return false;
        }
        self.table.as_ref().is_some_and(|t| {
            t.n_handles_opened() > 0 || t.n_foreign_key_checks_running() > 0
        })
    }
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
/// * [`DictSys::table_open_cached`] (not in 1.0.6) takes none of them. As long
///   as somebody has the X form, it finds nothing.
/// * [`DictSys::lock_ddl`] (not in 1.0.6) lets only one transaction at a
///   time have uncommitted DDL. Two could wait for each other's rows in the
///   system tables, while one of them holds the operation latch.
///
/// Latch order: the DDL lock, the operation latch, then the dict mutex, then
/// `cache`.
pub struct DictSys {
    cache: Mutex<DictCache>,
    ddl_lock: Arc<AsyncMutex<()>>,
    mutex: Arc<AsyncMutex<()>>,
    /// Whether a [`Changing`] is there. Set with `cache` locked.
    changing: Arc<AtomicBool>,
    operation_lock: Arc<AsyncRwLock<()>>,
    /// `dict_sys->row_id`: the next row id for tables without a primary
    /// key. An async mutex, as the header flush is I/O.
    row_id: AsyncMutex<u64>,
    /// Dropped indexes whose trees are still to be freed.
    dropped_indexes: Mutex<Vec<DroppedIndex>>,
    /// Held while the tree or the file of a dropped index is removed.
    freeing: AsyncMutex<()>,
    /// Held while files get the names of their tables.
    file_names: AsyncMutex<()>,
    /// The file format number that is durable in the system tablespace.
    file_format: AtomicU32,
    /// The index types that this build knows, see
    /// [`Self::check_index_type`]. Tests play an older build with it.
    #[cfg(test)]
    pub(crate) known_index_types: AtomicU32,
}

/// `dict_sys->mutex` held across `.await` points.
pub struct DictMutexGuard {
    /// Dropped first, because the next owner may change tables, too.
    _changing: Option<Changing>,
    _guard: OwnedMutexGuard<()>,
}

/// Whoever has the dictionary mutex may change tables, in several steps. Until
/// this is dropped, nobody opens a table without the mutex.
struct Changing(Arc<AtomicBool>);

impl Drop for Changing {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The DDL lock ([`DictSys::lock_ddl`]), until the last clone is dropped. The
/// X latch of a transaction has one, and the transaction another once it has
/// changed something by DDL.
pub type DdlLock = Arc<OwnedMutexGuard<()>>;

/// What the rollback of a transaction needs of the dictionary latch that
/// is held for it: the dictionary mutex, which is part of the X latch.
pub type HeldDictMutex = Option<DictMutexGuard>;

/// The dictionary latch a transaction holds
/// (`trx->dict_operation_lock_mode`).
pub enum DictLatch {
    /// `RW_S_LATCH`: `dict_freeze_data_dictionary`.
    Shared(OwnedRwLockReadGuard<()>, Arc<HeldDictMutex>),
    /// `RW_X_LATCH`: `dict_lock_data_dictionary` (the operation latch in X
    /// mode and the dictionary mutex), and the DDL lock if it is held for a
    /// transaction of the API.
    Exclusive(OwnedRwLockWriteGuard<()>, Arc<HeldDictMutex>, Option<DdlLock>),
}

impl DictLatch {
    /// Whether this is the X latch.
    pub fn is_exclusive(&self) -> bool {
        matches!(self, DictLatch::Exclusive(..))
    }

    /// The dictionary mutex guard of the X latch.
    pub fn mutex_guard(&self) -> Option<&DictMutexGuard> {
        match self {
            DictLatch::Exclusive(_, m, _) | DictLatch::Shared(_, m) => {
                (**m).as_ref()
            }
        }
    }

    /// The X latch together with `lock`, which was taken before it.
    pub fn with_ddl_lock(self, lock: DdlLock) -> Self {
        match self {
            DictLatch::Exclusive(x, m, _) => {
                DictLatch::Exclusive(x, m, Some(lock))
            }
            s => s,
        }
    }

    /// The latch in S mode. Nobody gets the X latch in between.
    pub fn into_shared(self) -> Self {
        match self {
            DictLatch::Exclusive(x, m, _) => {
                drop(m);
                DictLatch::Shared(x.downgrade(), Arc::new(None))
            }
            s => s,
        }
    }

    /// The DDL lock that came with the X latch.
    pub fn ddl_lock(&self) -> Option<&DdlLock> {
        match self {
            DictLatch::Exclusive(_, _, l) => l.as_ref(),
            DictLatch::Shared(..) => None,
        }
    }

    /// A reference that lives as long as the latch is held.
    pub fn held(&self) -> Weak<HeldDictMutex> {
        match self {
            DictLatch::Exclusive(_, m, _) | DictLatch::Shared(_, m) => {
                Arc::downgrade(m)
            }
        }
    }
}

/// Waits for `latch` until `give_up` ends.
async fn unless<T>(
    give_up: impl Future<Output = ()>,
    latch: impl Future<Output = T>,
) -> Result<T, DbErr> {
    select! {
        biased;
        // Tokio's budget could make a free latch look taken.
        l = tokio::task::unconstrained(latch) => Ok(l),
        () = give_up => Err(DbErr::Interrupted),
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
            ddl_lock: Arc::new(AsyncMutex::new(())),
            mutex: Arc::new(AsyncMutex::new(())),
            changing: Arc::new(AtomicBool::new(false)),
            operation_lock: Arc::new(AsyncRwLock::new(())),
            row_id: AsyncMutex::new(0),
            dropped_indexes: Mutex::new(Vec::new()),
            freeing: AsyncMutex::new(()),
            file_names: AsyncMutex::new(()),
            file_format: AtomicU32::new(0),
            #[cfg(test)]
            known_index_types: AtomicU32::new(KNOWN_INDEX_TYPES),
        }
    }

    /// Notes that file format `id` is durable in the system tablespace.
    pub fn set_file_format(&self, id: u32) {
        self.file_format.store(id, Ordering::Release);
    }

    /// Checks `SYS_INDEXES.TYPE` of an index that is loaded or about to be
    /// created: `Unsupported` for a bit that this build doesn't know, and
    /// `Corruption` for pages in the prefix format in a database whose file
    /// format number doesn't tell older versions about them.
    pub fn check_index_type(&self, type_: u32) -> DictResult<()> {
        #[cfg(not(test))]
        let known = KNOWN_INDEX_TYPES;
        #[cfg(test)]
        let known = self.known_index_types.load(Ordering::Relaxed);
        if type_ & !known != 0 {
            return Err(DictErr::Unsupported);
        }
        if self.file_format.load(Ordering::Acquire)
            < file_format_of_index(type_)
        {
            return Err(DictErr::Corruption);
        }
        Ok(())
    }

    fn cache(&self) -> MutexGuard<'_, DictCache> {
        self.cache.lock()
    }

    /// Waits until no other transaction has uncommitted DDL. Not to be called
    /// with the operation latch held.
    pub async fn lock_ddl(&self) -> DdlLock {
        Arc::new(self.ddl_lock.clone().lock_owned().await)
    }

    /// [`Self::lock_ddl`], or `Interrupted` if the lock isn't free when
    /// `give_up` ends.
    pub async fn lock_ddl_or(
        &self,
        give_up: impl Future<Output = ()>,
    ) -> Result<DdlLock, DbErr> {
        unless(give_up, self.lock_ddl()).await
    }

    /// `dict_mutex_enter`.
    pub async fn mutex_enter(&self) -> DictMutexGuard {
        let guard = self.mutex.clone().lock_owned().await;
        DictMutexGuard { _changing: None, _guard: guard }
    }

    /// [`Self::mutex_enter`] of somebody who changes tables.
    pub(crate) async fn mutex_enter_to_change(&self) -> DictMutexGuard {
        let mut m = self.mutex_enter().await;
        // Whoever opens a table has counted its handle before this, or sees
        // the flag.
        let _c = self.cache();
        self.changing.store(true, Ordering::Release);
        m._changing = Some(Changing(self.changing.clone()));
        m
    }

    /// [`Self::mutex_enter`], or `Interrupted` if the mutex isn't free when
    /// `give_up` ends. Whoever has the X latch has it, too.
    pub async fn mutex_enter_or(
        &self,
        give_up: impl Future<Output = ()>,
    ) -> Result<DictMutexGuard, DbErr> {
        unless(give_up, self.mutex_enter()).await
    }

    /// `dict_lock_data_dictionary`: X-latches the operation latch, then
    /// enters the dictionary mutex.
    pub async fn lock_data_dictionary(&self) -> DictLatch {
        let x = self.operation_lock.clone().write_owned().await;
        let m = self.mutex_enter_to_change().await;
        DictLatch::Exclusive(x, Arc::new(Some(m)), None)
    }

    /// `dict_freeze_data_dictionary`: S-latches the operation latch.
    pub async fn freeze_data_dictionary(&self) -> DictLatch {
        let s = self.operation_lock.clone().read_owned().await;
        DictLatch::Shared(s, Arc::new(None))
    }

    /// [`Self::lock_data_dictionary`], or `Interrupted` if the latch isn't
    /// free when `give_up` ends.
    pub async fn lock_data_dictionary_or(
        &self,
        give_up: impl Future<Output = ()>,
    ) -> Result<DictLatch, DbErr> {
        let x = self.operation_lock.clone().write_owned();
        let x = unless(give_up, x).await?;
        // Nobody keeps the mutex alone.
        let m = self.mutex_enter_to_change().await;
        Ok(DictLatch::Exclusive(x, Arc::new(Some(m)), None))
    }

    /// [`Self::freeze_data_dictionary`], or `Interrupted` if the latch isn't
    /// free when `give_up` ends.
    pub async fn freeze_data_dictionary_or(
        &self,
        give_up: impl Future<Output = ()>,
    ) -> Result<DictLatch, DbErr> {
        unless(give_up, self.freeze_data_dictionary()).await
    }

    /// Whether somebody may be changing tables, so that others need the
    /// dictionary mutex to open one.
    #[cfg(test)]
    pub(crate) fn is_changing(&self) -> bool {
        self.changing.load(Ordering::Acquire)
    }

    /// Whether anyone holds the operation latch, in either mode.
    #[cfg(test)]
    pub fn is_operation_latched(&self) -> bool {
        self.operation_lock.try_write().is_err()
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

    /// For whoever frees the tree of a dropped index or deletes its file: a
    /// file must not go while a tree in it is being freed.
    pub(crate) async fn freeing(&self) -> AsyncMutexGuard<'_, ()> {
        self.freeing.lock().await
    }

    /// For whoever gives files the names of their tables. The names are read
    /// from the cache under it, so that the last one to come has the last
    /// names.
    pub(crate) async fn file_names(&self) -> AsyncMutexGuard<'_, ()> {
        self.file_names.lock().await
    }

    /// Whether trees of dropped indexes are still to be freed.
    pub fn has_dropped_indexes(&self) -> bool {
        !self.dropped_indexes.lock().is_empty()
    }

    /// Queues a dropped index, unless it is there already.
    pub fn add_dropped_index(&self, index: DroppedIndex) {
        let mut l = self.dropped_indexes.lock();
        if l.iter().all(|i| (i.id, i.space) != (index.id, index.space)) {
            l.push(index);
        }
    }

    /// Takes all queued indexes out.
    pub fn take_dropped_indexes(&self) -> Vec<DroppedIndex> {
        std::mem::take(&mut *self.dropped_indexes.lock())
    }

    /// The constraints that use `index` of `table`, in the child or the
    /// parent, each with the index that takes over
    /// (`dict_foreign_find_equiv_index`). `CannotDropConstraint` if there is
    /// none for one of them. 1.0.6 stops the process then
    /// (`ut_a(new_index)`), and doesn't look at the constraints for which the
    /// table is the parent.
    ///
    /// The indexes are those that [`Self::foreign_add_to_cache`] finds when
    /// the table is loaded without `index`. So a constraint from columns to
    /// the same columns needs two that are left.
    pub fn foreigns_without_index(
        &self,
        table: &DictTable,
        index: &DictIndex,
    ) -> DictResult<Vec<DictForeign>> {
        let mut left = table.clone();
        left.indexes.retain(|i| i.id != index.id);
        let find = |cols: &[DictName], not: Option<&DictIndex>| {
            dict_foreign_find_index(&left, cols, not, false, false)
                .ok_or(DictErr::CannotDropConstraint)
        };
        let uses = |t: &DictName, i: &Option<DictName>| {
            *t == table.name && i.as_ref() == Some(&index.name)
        };
        let (foreign, referenced) = self.table_foreigns(table);
        // A table that references itself has a constraint in both lists.
        let mut changed = BTreeMap::new();
        for mut f in foreign.into_iter().chain(referenced) {
            if !uses(&f.foreign_table_name, &f.foreign_index)
                && !uses(&f.referenced_table_name, &f.referenced_index)
            {
                continue;
            }
            let n = f.n_fields;
            let mut parent = None;
            if f.referenced_table_name == table.name {
                let i = find(&f.referenced_col_names[..n], None)?;
                f.referenced_index = Some(i.name.clone());
                parent = Some(&**i);
            }
            if f.foreign_table_name == table.name {
                let i = find(&f.foreign_col_names[..n], parent)?;
                f.foreign_index = Some(i.name.clone());
            }
            changed.insert(f.id.clone(), f);
        }
        Ok(changed.into_values().collect())
    }

    /// Puts the constraints of [`Self::foreigns_without_index`] into the
    /// cache (`dict_table_replace_index_in_foreign_list`).
    pub fn foreigns_replace(&self, foreigns: Vec<DictForeign>) {
        let new = foreigns.into_iter().map(|f| (f.id.clone(), f));
        self.cache().foreigns.extend(new);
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
        table: DictTable,
    ) -> DictResult<Arc<DictTable>> {
        Self::table_add_locked(&mut self.cache(), table)
    }

    /// [`Self::table_add_to_cache`] for a table that has no indexes and
    /// constraints yet. [`Self::table_get_on_id_in_cache`], which rollback and
    /// purge use without the dictionary mutex, doesn't find it until the load
    /// is finished: they would skip its undo records.
    pub(crate) fn table_add_loading(
        &self,
        _g: &DictMutexGuard,
        table: DictTable,
    ) -> DictResult<(Arc<DictTable>, Loading<'_>)> {
        let mut c = self.cache();
        let table = Self::table_add_locked(&mut c, table)?;
        c.loading.push(table.id);
        table.shared.set_gone(true);
        Ok((table.clone(), Loading { sys: self, id: table.id }))
    }

    fn table_add_locked(
        c: &mut DictCache,
        mut table: DictTable,
    ) -> DictResult<Arc<DictTable>> {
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
    /// `name`. Only who has the dictionary mutex can rely on its indexes and
    /// constraints being there.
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
        let c = self.cache();
        let is_loading = c.loading.contains(&id);
        #[cfg(test)]
        let is_loading =
            is_loading && !is_planted(Plant::HalfLoadedTableFound);
        #[cfg(all(test, innodb_shuttle))]
        let is_loading = is_loading && !bug_is_planted(HALF_LOADED_FOUND);
        let t = if is_loading { None } else { c.tables.get(&id).cloned() };
        #[cfg(test)]
        if let Some(t) = &t
            && !c.loading.contains(&id)
            && !is_planted(Plant::HalfLoadedTableStays)
        {
            assert_eq!(t.shared.is_gone(), t.dropped, "the mark of {id}");
        }
        t
    }

    /// Finds a cached table and counts a handle of it, in one step and without
    /// the dictionary mutex. `None` if that isn't possible: the table is not
    /// there, can't be opened, or somebody may be changing it. Whoever has the
    /// mutex knows more then.
    ///
    /// The table can be one that is still being loaded.
    pub(crate) fn table_open_cached(
        &self,
        key: Lookup<'_>,
    ) -> Option<(Arc<DictTable>, OpenHandle)> {
        let c = self.cache();
        let is_changing = self.changing.load(Ordering::Acquire);
        #[cfg(all(test, innodb_shuttle))]
        let is_changing = is_changing && !bug_is_planted(CHANGE_OVERLOOKED);
        if is_changing {
            return None;
        }
        let id = match key {
            Lookup::Name(n) => *c.names.get(n.as_bytes())?,
            Lookup::Id(id) => id,
        };
        let t = c.tables.get(&id)?;
        if t.dropped || t.ibd_file_missing || t.indexes.is_empty() {
            return None;
        }
        Some((t.clone(), OpenHandle::new(t.shared.clone())))
    }

    /// [`Self::table_get_on_id_in_cache`] for the loader, which also finds
    /// tables that aren't complete.
    pub(crate) fn table_being_loaded(
        &self,
        _g: &DictMutexGuard,
        id: u64,
    ) -> Option<Arc<DictTable>> {
        self.cache().tables.get(&id).cloned()
    }

    /// Whether `id` is a system table that is always cached
    /// (`table_id <= DICT_FIELDS_ID` in `dict_table_get_on_id`).
    pub fn is_boot_table_id(id: u64) -> bool {
        id <= DICT_FIELDS_ID
    }

    /// Whether `id` is a system table, also one of the two for foreign keys,
    /// which have no fixed id.
    pub fn is_system_table(&self, id: u64) -> bool {
        let c = self.cache();
        let mut foreign = [SYS_FOREIGN, SYS_FOREIGN_COLS].into_iter();
        Self::is_boot_table_id(id)
            || foreign.any(|n| c.names.get(n.as_bytes()) == Some(&id))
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

    /// Marks a cached index as dropped ([`DictIndex::to_be_dropped`]).
    pub fn index_set_dropped(
        &self,
        table_id: u64,
        index_id: u64,
    ) -> DictResult<()> {
        self.update_table(table_id, |t| {
            for i in t.indexes.iter_mut().filter(|i| i.id == index_id) {
                Arc::make_mut(i).to_be_dropped = true;
            }
            Ok(())
        })
    }

    /// Takes a table that is being dropped out of the name hash, together with
    /// its constraints ([`DictTable::dropped`]). A rollback loads it again.
    pub fn table_set_dropped(&self, table_id: u64) -> DictResult<()> {
        let mut c = self.cache();
        let t = c.tables.get(&table_id).ok_or(DictErr::TableNotFound)?;
        let mut t = (**t).clone();
        Self::forget_name_and_foreigns(&mut c, &t);
        t.dropped = true;
        t.shared.set_gone(true);
        t.foreign_list.clear();
        t.referenced_list.clear();
        c.tables.insert(table_id, Arc::new(t));
        Ok(())
    }

    /// Takes the name of cached table `t` and its constraints out of the
    /// cache. Another table may have the name of a dropped one.
    fn forget_name_and_foreigns(c: &mut DictCache, t: &DictTable) {
        for id in &t.foreign_list {
            Self::foreign_remove_locked(c, id);
        }
        for id in &t.referenced_list {
            if let Some(f) = c.foreigns.get_mut(id) {
                f.referenced_index = None;
            }
        }
        if !t.dropped {
            c.names.remove(&t.name);
        }
    }

    /// Puts dropped indexes back into a table that was loaded again: the
    /// system tables don't have them any more, but purge needs them.
    pub fn table_keep_dropped_indexes(
        &self,
        table_id: u64,
        dropped: Vec<Arc<DictIndex>>,
    ) -> DictResult<()> {
        self.update_table(table_id, |t| {
            t.indexes.extend(dropped);
            Ok(())
        })
    }

    /// Sets `trx_id` of a cached index (the transaction that created it,
    /// `row_merge_create_index`).
    pub fn index_set_trx_id(
        &self,
        table_id: u64,
        index_id: u64,
        trx_id: u64,
    ) -> DictResult<()> {
        self.update_table(table_id, |t| {
            if t.set_index_trx_id(index_id, trx_id) {
                Ok(())
            } else {
                Err(DictErr::Error)
            }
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

    /// Gives table `new_id`, just loaded, what is not in the system tables but
    /// stays the same when it replaces the truncated table `old`.
    pub fn table_set_truncated(
        &self,
        old: &DictTable,
        new_id: u64,
    ) -> DictResult<()> {
        let mut c = self.cache();
        let t = c.tables.get_mut(&new_id).ok_or(DictErr::TableNotFound)?;
        let t = Arc::make_mut(t);
        t.shared = Arc::new(old.shared.truncated());
        for i in &mut t.indexes {
            if let Some(old) = old.index_on_name(i.name.as_bytes()) {
                let i = Arc::make_mut(i);
                i.trx_id = old.trx_id;
                i.id_before_truncate = old.first_id();
            }
        }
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
        t.shared.set_gone(true);
        Self::forget_name_and_foreigns(&mut c, &t);
        c.lru.retain(|&id| id != table_id);
        Ok(t)
    }

    /// A copy of the cache without the tables `ids` and their constraints,
    /// to load them again, and the names of the other tables of these
    /// constraints. The copy has latches of its own.
    pub(crate) fn copy_without(
        &self,
        ids: &[u64],
    ) -> (DictSys, Vec<DictName>) {
        let mut c = self.cache().clone();
        let mut others = Vec::new();
        for id in ids {
            let Some(t) = c.tables.get(id).cloned() else { continue };
            for f in t.foreign_list.iter().chain(&t.referenced_list) {
                if let Some(f) = c.foreigns.get(f) {
                    others.push(f.foreign_table_name.clone());
                    others.push(f.referenced_table_name.clone());
                }
                Self::foreign_remove_locked(&mut c, f);
            }
            c.tables.remove(id);
            if !t.dropped {
                c.names.remove(&t.name);
            }
            c.lru.retain(|i| i != id);
        }
        others.sort();
        others.dedup();
        others.retain(|n| c.names.contains_key(n));
        let copy = DictSys::new();
        copy.set_file_format(self.file_format.load(Ordering::Acquire));
        *copy.cache() = c;
        (copy, others)
    }

    /// Replaces the cache by `copy`, made by [`Self::copy_without`], in
    /// which the tables `ids` were loaded again. They keep what is not in
    /// the system tables: the object shared by all versions of a table,
    /// which counts the open handles, and the creators of the indexes. The
    /// caller has held the dictionary mutex since the copy was made.
    pub(crate) fn publish(&self, copy: DictSys, ids: &[u64]) {
        let mut new = copy.cache.into_inner();
        let mut c = self.cache();
        for id in ids {
            let Some(old) = c.tables.get(id) else { continue };
            let Some(t) = new.tables.get_mut(id) else {
                old.shared.set_gone(true);
                continue;
            };
            let t = Arc::make_mut(t);
            t.shared = old.shared.clone();
            t.shared.set_gone(t.dropped);
            for i in &mut t.indexes {
                if let Some(old) = old.index_on_id(i.id) {
                    let i = Arc::make_mut(i);
                    i.trx_id = old.trx_id;
                    i.id_before_truncate = old.first_id();
                }
            }
        }
        *c = new;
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
    /// referring to it (`referenced_list`), in list order. Those of today, if
    /// `table` is from before a rename, which changes the ids.
    pub fn table_foreigns(
        &self,
        table: &DictTable,
    ) -> (Vec<DictForeign>, Vec<DictForeign>) {
        let c = self.cache();
        let table = c.tables.get(&table.id).map_or(table, |t| t);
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
