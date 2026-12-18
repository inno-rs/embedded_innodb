//! System table stores outside the B-tree layer: [`MemSysTables`], an
//! in-memory store for tests, and [`PageSysTableReader`], a reader of the
//! system table index pages of a tablespace image (for example an
//! `ibdata1` written by the 1.0.6 C library).

use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
};

use crate::{
    dict::{
        dict0err::{DictErr, DictResult},
        dict0load::{SysKey, SysTableReader},
        dict0mem::{DictIndex, DictTable, FIL_NULL},
        dict0rec::{SysRec, rec_decode_redundant},
    },
    fil::fil0types::FIL_PAGE_NEXT,
    innodb::innodb0types::{PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::page0page::{
        page_get_index_id, page_get_infimum_rec, page_is_comp, page_is_leaf,
        page_rec_get_next, page_rec_is_supremum,
    },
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
                    t.keys().any(|k| k.starts_with(unique_key))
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
            let next = u32::from_be_bytes(
                p[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4].try_into().expect("4"),
            );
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
