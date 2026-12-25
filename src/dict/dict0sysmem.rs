//! System table stores outside the B-tree layer: [`MemSysTables`], an
//! in-memory store for tests, and [`PageSysTableReader`], a reader of the
//! system table index pages of a tablespace image (for example an
//! `ibdata1` written by the 1.0.6 C library).

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use crate::fut::fut0fut::FilePages;
use crate::{
    btr::btr0io::MemBtr,
    dict::{
        dict0boot::SYS_INDEXES,
        dict0crea::{BtreeOps, DdlFil, DictTrx, SysTableWriter, key_of},
        dict0err::{DictErr, DictResult},
        dict0load::{DictFil, SysKey, SysTableReader},
        dict0mem::{
            DROPPED_INDEX_TABLE_ID, DictIndex, DictName, DictTable, FIL_NULL,
        },
        dict0rec::{SysIndexesRow, SysRec, rec_decode_redundant, sys_indexes},
    },
    fil::fil0types::{FIL_IBD_FILE_INITIAL_SIZE, FilHeader},
    fsp::fsp0fsp::fsp_header_init,
    innodb::innodb0types::{PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::page0page::{
        page_get_index_id, page_get_infimum_rec, page_is_comp, page_is_leaf,
        page_rec_get_next, page_rec_is_supremum,
    },
    trx::trx0types::TrxDictOp,
};

/// The sort key of an entry of `index`: its first `n_uniq` fields for a
/// clustered index, all fields for a secondary index.
fn entry_key(index: &DictIndex, rec: &SysRec) -> Vec<Option<Vec<u8>>> {
    let n = if index.is_clust() { index.n_uniq } else { rec.fields.len() };
    rec.fields[..n.min(rec.fields.len())].to_vec()
}

/// Builds the entry of secondary index `index` from clustered record
/// `clust_rec` of `table` (`row_build_index_entry`).
pub fn sys_build_entry(
    table: &DictTable,
    index: &DictIndex,
    clust_rec: &SysRec,
) -> DictResult<SysRec> {
    let clust = table.first_index().ok_or(DictErr::Corruption)?;
    let fields = index
        .fields
        .iter()
        .map(|f| {
            let col = f.col_no.ok_or(DictErr::Corruption)?;
            let pos = clust.nth_col_pos(col).ok_or(DictErr::Corruption)?;
            clust_rec.fields.get(pos).cloned().ok_or(DictErr::Corruption)
        })
        .collect::<DictResult<_>>()?;
    Ok(SysRec { deleted: clust_rec.deleted, fields })
}

/// The entries of each index, by index id and then by key.
type MemIndexes = HashMap<u64, BTreeMap<Vec<Option<Vec<u8>>>, SysRec>>;

/// An in-memory store of system table records, keyed by index id.
/// Records sort by the binary order of their key fields, which is the
/// 1.0.6 order for every system table column except the case-insensitive
/// CHAR columns of SYS_FOREIGN.
#[derive(Default)]
pub struct MemSysTables {
    indexes: Mutex<MemIndexes>,
    /// The undo log of each active transaction, oldest first.
    journal: Mutex<HashMap<u64, Vec<MemUndo>>>,
}

/// An undo entry of [`MemSysTables`] (the `row0uins` / `row0umod` work).
enum MemUndo {
    /// A fresh insert (or one over a delete-marked record `prev`).
    Insert {
        table: DictTable,
        key: Vec<Option<Vec<u8>>>,
        prev: Option<SysRec>,
    },
    /// A delete-mark.
    DeleteMark { table: DictTable, key: Vec<Option<Vec<u8>>> },
    /// An update from `old` to the record with key `key`.
    Update { table: DictTable, old: SysRec, key: Vec<Option<Vec<u8>>> },
}

impl MemSysTables {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemIndexes> {
        self.indexes.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Inserts clustered record `rec` of system table `table` and the
    /// entries of its secondary indexes. Fails with `DuplicateKey` if an
    /// entry with the same key exists in a unique index.
    pub fn insert(&self, table: &DictTable, rec: SysRec) -> DictResult<()> {
        let mut entries = Vec::with_capacity(table.indexes.len());
        for index in &table.indexes {
            let e = if index.is_clust() {
                rec.clone()
            } else {
                sys_build_entry(table, index, &rec)?
            };
            entries.push((index.id, entry_key(index, &e), e));
        }
        let mut m = self.lock();
        for (index, (id, key, _)) in table.indexes.iter().zip(&entries) {
            let unique_key = &key[..index.n_uniq.min(key.len())];
            if index.is_unique()
                && m.get(id).is_some_and(|t| {
                    t.iter()
                        .any(|(k, r)| !r.deleted && k.starts_with(unique_key))
                })
            {
                return Err(DictErr::DuplicateKey);
            }
        }
        for (id, key, e) in entries {
            m.entry(id).or_default().insert(key, e);
        }
        Ok(())
    }

    /// Replaces the clustered record with the key of `rec` (and the
    /// secondary entries derived from the old and new records).
    pub fn update(&self, table: &DictTable, rec: SysRec) -> DictResult<()> {
        let clust = table.first_index().ok_or(DictErr::Corruption)?;
        let key = entry_key(clust, &rec);
        let old = self
            .lock()
            .get(&clust.id)
            .and_then(|t| t.get(&key).cloned())
            .ok_or(DictErr::RecordNotFound)?;
        self.remove(table, &old)?;
        self.insert(table, rec)
    }

    /// Removes clustered record `rec` of `table` and its secondary
    /// entries.
    pub fn remove(&self, table: &DictTable, rec: &SysRec) -> DictResult<()> {
        let mut keys = Vec::new();
        for index in &table.indexes {
            let e = if index.is_clust() {
                rec.clone()
            } else {
                sys_build_entry(table, index, rec)?
            };
            keys.push((index.id, entry_key(index, &e)));
        }
        let mut m = self.lock();
        for (id, key) in keys {
            if let Some(t) = m.get_mut(&id) {
                t.remove(&key);
            }
        }
        Ok(())
    }

    /// The records of index `index_id`, in order.
    pub fn records(&self, index_id: u64) -> Vec<SysRec> {
        self.lock()
            .get(&index_id)
            .map(|t| t.values().cloned().collect())
            .unwrap_or_default()
    }
}

impl MemSysTables {
    /// The clustered record of `table` with key `key`, deleted or not.
    fn get(
        &self,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
    ) -> Option<SysRec> {
        let clust = table.first_index()?;
        self.lock().get(&clust.id).and_then(|t| t.get(key).cloned())
    }

    /// Stores `rec` and its secondary entries without a duplicate check.
    fn put(&self, table: &DictTable, rec: SysRec) -> DictResult<()> {
        let mut entries = Vec::with_capacity(table.indexes.len());
        for index in &table.indexes {
            let e = if index.is_clust() {
                rec.clone()
            } else {
                sys_build_entry(table, index, &rec)?
            };
            entries.push((index.id, entry_key(index, &e), e));
        }
        let mut m = self.lock();
        for (id, key, e) in entries {
            m.entry(id).or_default().insert(key, e);
        }
        Ok(())
    }

    fn log(&self, trx: u64, u: MemUndo) {
        self.journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(trx)
            .or_default()
            .push(u);
    }

    fn take_log(&self, trx: u64) -> Vec<MemUndo> {
        self.journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&trx)
            .unwrap_or_default()
    }

    /// Whether transaction `trx` has undo entries.
    pub fn has_undo(&self, trx: u64) -> bool {
        self.journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&trx)
            .is_some_and(|v| !v.is_empty())
    }

    /// Commits `trx`: purges the records it delete-marked.
    pub fn commit(&self, trx: u64) -> DictResult<()> {
        for u in self.take_log(trx) {
            if let MemUndo::DeleteMark { table, key } = u
                && let Some(r) = self.get(&table, &key)
                && r.deleted
            {
                self.remove(&table, &r)?;
            }
        }
        Ok(())
    }

    /// Rolls back `trx`, newest change first. Undoing the insert of a
    /// SYS_INDEXES record frees the tree at its current `PAGE_NO`
    /// (`row_undo_ins_remove_clust_rec`); undoing an update of one keeps
    /// the `PAGE_NO` written in place.
    pub async fn rollback<B: BtreeOps>(
        &self,
        trx: u64,
        btr: &B,
    ) -> DictResult<()> {
        for u in self.take_log(trx).into_iter().rev() {
            match u {
                MemUndo::Insert { table, key, prev } => {
                    let cur =
                        self.get(&table, &key).ok_or(DictErr::Corruption)?;
                    if table.name.as_bytes() == SYS_INDEXES.as_bytes() {
                        let row = SysIndexesRow::from_rec(&cur)?;
                        if row.page_no != FIL_NULL
                            && row.table_id != DROPPED_INDEX_TABLE_ID
                        {
                            btr.free_tree(row.space, row.page_no).await?;
                        }
                    }
                    self.remove(&table, &cur)?;
                    if let Some(p) = prev {
                        self.put(&table, p)?;
                    }
                }
                MemUndo::DeleteMark { table, key } => {
                    let mut cur =
                        self.get(&table, &key).ok_or(DictErr::Corruption)?;
                    self.remove(&table, &cur)?;
                    cur.deleted = false;
                    self.put(&table, cur)?;
                }
                MemUndo::Update { table, mut old, key } => {
                    let cur =
                        self.get(&table, &key).ok_or(DictErr::Corruption)?;
                    self.remove(&table, &cur)?;
                    if table.name.as_bytes() == SYS_INDEXES.as_bytes() {
                        old.fields[sys_indexes::PAGE_NO] =
                            cur.fields[sys_indexes::PAGE_NO].clone();
                    }
                    self.put(&table, old)?;
                }
            }
        }
        Ok(())
    }
}

impl SysTableWriter for MemSysTables {
    async fn insert(
        &self,
        trx: u64,
        table: &DictTable,
        rec: SysRec,
    ) -> DictResult<()> {
        let key = key_of(table, &rec);
        let prev = self.get(table, &key);
        match &prev {
            Some(p) if !p.deleted => return Err(DictErr::DuplicateKey),
            Some(p) => self.remove(table, p)?,
            None => {}
        }
        if let Err(e) = MemSysTables::insert(self, table, rec) {
            if let Some(p) = prev {
                self.put(table, p)?;
            }
            return Err(e);
        }
        self.log(trx, MemUndo::Insert { table: table.clone(), key, prev });
        Ok(())
    }

    async fn delete_mark(
        &self,
        trx: u64,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
    ) -> DictResult<SysRec> {
        let cur = match self.get(table, key) {
            Some(r) if !r.deleted => r,
            _ => return Err(DictErr::RecordNotFound),
        };
        self.remove(table, &cur)?;
        let mut marked = cur.clone();
        marked.deleted = true;
        self.put(table, marked)?;
        self.log(
            trx,
            MemUndo::DeleteMark { table: table.clone(), key: key.to_vec() },
        );
        Ok(cur)
    }

    async fn update(
        &self,
        trx: u64,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
        rec: SysRec,
    ) -> DictResult<()> {
        let old = match self.get(table, key) {
            Some(r) if !r.deleted => r,
            _ => return Err(DictErr::RecordNotFound),
        };
        let new_key = key_of(table, &rec);
        self.remove(table, &old)?;
        if new_key.as_slice() != key
            && let Some(p) = self.get(table, &new_key)
        {
            if !p.deleted {
                self.put(table, old)?;
                return Err(DictErr::DuplicateKey);
            }
            // Purge the delete-marked record in the way.
            self.remove(table, &p)?;
        }
        self.put(table, rec)?;
        self.log(
            trx,
            MemUndo::Update { table: table.clone(), old, key: new_key },
        );
        Ok(())
    }

    async fn write_index_page_no(
        &self,
        sys_indexes: &DictTable,
        table_id: u64,
        index_id: u64,
        page_no: PageNo,
    ) -> DictResult<()> {
        let clust = sys_indexes.first_index().ok_or(DictErr::Corruption)?;
        let key = vec![
            Some(table_id.to_be_bytes().to_vec()),
            Some(index_id.to_be_bytes().to_vec()),
        ];
        let mut m = self.lock();
        let r = m
            .get_mut(&clust.id)
            .and_then(|t| t.get_mut(&key))
            .ok_or(DictErr::RecordNotFound)?;
        r.fields[sys_indexes::PAGE_NO] = Some(page_no.to_be_bytes().to_vec());
        Ok(())
    }
}

/// A [`DictTrx`] over a [`MemSysTables`] journal, for tests and tools.
pub struct MemDictTrx<'a, B> {
    id: u64,
    store: &'a MemSysTables,
    btr: &'a B,
    state: Mutex<(TrxDictOp, u64)>,
    /// `trx->check_foreigns`.
    pub check_foreigns: bool,
}

impl<'a, B: BtreeOps> MemDictTrx<'a, B> {
    /// Transaction `id` on `store`, freeing trees through `btr` on
    /// rollback.
    pub fn new(id: u64, store: &'a MemSysTables, btr: &'a B) -> Self {
        MemDictTrx {
            id,
            store,
            btr,
            state: Mutex::new((TrxDictOp::None, 0)),
            check_foreigns: true,
        }
    }

    /// The dictionary operation and `trx->table_id`.
    pub fn dict_operation(&self) -> (TrxDictOp, u64) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl<B: BtreeOps> DictTrx for MemDictTrx<'_, B> {
    fn id(&self) -> u64 {
        self.id
    }

    fn set_dict_operation(&self, op: TrxDictOp) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).0 = op;
    }

    fn set_table_id(&self, table_id: u64) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).1 = table_id;
    }

    fn check_foreigns(&self) -> bool {
        self.check_foreigns
    }

    async fn commit(&self) -> DictResult<()> {
        self.store.commit(self.id)
    }

    async fn rollback(&self) -> DictResult<()> {
        self.store.rollback(self.id, self.btr).await
    }
}

/// The next space id and the live tablespaces (table name, flags).
type MemFilState = (SpaceId, HashMap<SpaceId, (DictName, u32)>);

/// Single-table tablespaces in a [`MemBtr`]: each gets
/// `FIL_IBD_FILE_INITIAL_SIZE` pages and an initialized header.
pub struct MemFil {
    io: Arc<tokio::sync::Mutex<MemBtr>>,
    /// Live single-table tablespaces and their table names.
    spaces: Mutex<MemFilState>,
}

impl MemFil {
    /// Tablespaces from id 1 in `io`.
    pub fn new(io: Arc<tokio::sync::Mutex<MemBtr>>) -> Self {
        MemFil { io, spaces: Mutex::new((1, HashMap::new())) }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, MemFilState> {
        self.spaces.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The table name of live tablespace `space`.
    pub fn space_name(&self, space: SpaceId) -> Option<DictName> {
        self.st().1.get(&space).map(|(n, _)| n.clone())
    }

    async fn create(
        &self,
        name: &DictName,
        flags: u32,
    ) -> DictResult<SpaceId> {
        let id = {
            let mut st = self.st();
            let id = st.0;
            st.0 += 1;
            id
        };
        {
            let mut io = self.io.lock().await;
            io.spaces.create_space(id, FIL_IBD_FILE_INITIAL_SIZE as u32);
            fsp_header_init(
                &mut *io,
                id,
                FIL_IBD_FILE_INITIAL_SIZE as u32,
                flags,
            )
            .await?;
            io.commit().await?;
        }
        self.st().1.insert(id, (name.clone(), flags));
        Ok(id)
    }
}

impl DictFil for MemFil {
    async fn space_for_table_exists(
        &self,
        space: SpaceId,
        _name: &DictName,
        _temporary: bool,
    ) -> DictResult<bool> {
        Ok(space == 0 || self.st().1.contains_key(&space))
    }
}

impl DdlFil for MemFil {
    async fn create_tablespace(
        &self,
        name: &DictName,
        flags: u32,
    ) -> DictResult<SpaceId> {
        self.create(name, flags).await
    }

    async fn delete_tablespace(&self, space: SpaceId) -> bool {
        self.st().1.remove(&space).is_some()
    }

    async fn rename_tablespace(&self, space: SpaceId, new: &DictName) -> bool {
        match self.st().1.get_mut(&space) {
            Some(e) => {
                e.0 = new.clone();
                true
            }
            None => false,
        }
    }

    async fn recreate_tablespace(
        &self,
        space: SpaceId,
        name: &DictName,
    ) -> DictResult<Option<SpaceId>> {
        let Some((_, flags)) = self.st().1.remove(&space) else {
            return Ok(None);
        };
        self.create(name, flags).await.map(Some)
    }
}

impl SysTableReader for MemSysTables {
    async fn scan(
        &self,
        _table: &DictTable,
        index: &DictIndex,
        key: &SysKey,
    ) -> DictResult<Vec<SysRec>> {
        Ok(self
            .lock()
            .get(&index.id)
            .map(|t| {
                t.values()
                    .filter(|r| {
                        key.matches(
                            r.fields.first().and_then(|f| f.as_deref()),
                        )
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }
}

/// Reads system table indexes from tablespace images: walks from the
/// root (`index.page`) down the leftmost node pointers to the first leaf
/// and then along `FIL_PAGE_NEXT`. Only REDUNDANT pages (the format of the
/// system tables) are accepted.
#[derive(Default)]
pub struct PageSysTableReader {
    spaces: HashMap<SpaceId, Vec<u8>>,
}

impl PageSysTableReader {
    /// A reader with no tablespaces.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the image of tablespace `space` (whole pages, starting at
    /// page 0).
    pub fn add_space(&mut self, space: SpaceId, image: Vec<u8>) {
        self.spaces.insert(space, image);
    }

    fn page(&self, space: SpaceId, page_no: PageNo) -> DictResult<&[u8]> {
        let img = self.spaces.get(&space).ok_or(DictErr::TablespaceDeleted)?;
        let start = page_no as usize * UNIV_PAGE_SIZE;
        img.get(start..start + UNIV_PAGE_SIZE).ok_or(DictErr::Corruption)
    }

    /// The user records of page `p`, in order.
    fn page_recs(p: &[u8]) -> DictResult<Vec<SysRec>> {
        let mut out = Vec::new();
        let mut rec = page_rec_get_next(p, page_get_infimum_rec(p))?;
        while !page_rec_is_supremum(rec) {
            if out.len() > UNIV_PAGE_SIZE / 5 {
                return Err(DictErr::Corruption); // a cycle
            }
            out.push(rec_decode_redundant(p, rec)?);
            rec = page_rec_get_next(p, rec)?;
        }
        Ok(out)
    }

    /// The leaf pages of `index`, from left to right.
    pub fn leaf_pages(&self, index: &DictIndex) -> DictResult<Vec<PageNo>> {
        let check = |p: &[u8]| {
            if page_is_comp(p) || page_get_index_id(p) != index.id {
                Err(DictErr::Corruption)
            } else {
                Ok(())
            }
        };
        let mut page_no = index.page;
        let mut p = self.page(index.space, page_no)?;
        for _ in 0..64 {
            check(p)?;
            if page_is_leaf(p) {
                break;
            }
            // The child page number is the last field of a node pointer.
            let first = Self::page_recs(p)?
                .into_iter()
                .next()
                .ok_or(DictErr::Corruption)?;
            let child = first
                .fields
                .last()
                .and_then(|f| f.as_deref())
                .and_then(|f| <[u8; 4]>::try_from(f).ok())
                .ok_or(DictErr::Corruption)?;
            page_no = u32::from_be_bytes(child);
            p = self.page(index.space, page_no)?;
        }
        if !page_is_leaf(p) {
            return Err(DictErr::Corruption);
        }
        let n_pages = self.spaces.get(&index.space).map_or(0, |i| i.len())
            / UNIV_PAGE_SIZE;
        let mut out = vec![page_no];
        loop {
            let next = FilHeader::of(p).next.get();
            if next == FIL_NULL {
                return Ok(out);
            }
            if out.len() > n_pages {
                return Err(DictErr::Corruption); // a cycle
            }
            p = self.page(index.space, next)?;
            check(p)?;
            out.push(next);
        }
    }

    /// All records of `index`, in order.
    pub fn index_records(&self, index: &DictIndex) -> DictResult<Vec<SysRec>> {
        let mut out = Vec::new();
        for page_no in self.leaf_pages(index)? {
            out.extend(Self::page_recs(self.page(index.space, page_no)?)?);
        }
        Ok(out)
    }
}

impl SysTableReader for PageSysTableReader {
    async fn scan(
        &self,
        _table: &DictTable,
        index: &DictIndex,
        key: &SysKey,
    ) -> DictResult<Vec<SysRec>> {
        Ok(self
            .index_records(index)?
            .into_iter()
            .filter(|r| {
                key.matches(r.fields.first().and_then(|f| f.as_deref()))
            })
            .collect())
    }
}
