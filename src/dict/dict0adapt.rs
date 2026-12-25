//! The dictionary's integration traits over the real engine.
//!
//! The dictionary code (`dict0load`, `dict0crea`, `dict0ddl`) reaches the
//! rest of the engine through traits. [`DictAdapters`] implements them
//! over one engine's page environment (the buffer pool with the redo log),
//! its tablespace registry ([`Fil`]) and the row layer ([`RowEnv`]):
//!
//! * [`SysTableReader`]: scans of the system table indexes with a
//!   persistent cursor under `BTR_SEARCH_LEAF` (S-latched leaves), as
//!   `dict0load.c` reads them: the newest version of each record, without
//!   record locks or read views (the dictionary mutex serializes loading
//!   and DDL).
//! * [`SysTableWriter`]: row insert, delete-mark and update of system
//!   table rows through the row layer (`row_ins` / `row_upd` with undo
//!   logging and record locks, in the DDL transaction), and the in-place
//!   `PAGE_NO` write (`page_rec_write_index_page_no`, `MLOG_4BYTES`, no
//!   undo). Rolling back the insert of a SYS_INDEXES row frees the tree
//!   it names: the row layer's undo calls [`dict_drop_index_tree`], as
//!   `row_undo_ins_remove_clust_rec` does.
//! * [`DictTrx`]: [`EngineDictTrx`], a real transaction (`trx_t`) with its
//!   dictionary operation flag; commit is `trx_commit`, rollback
//!   `trx_general_rollback` with the row layer's undo.
//! * [`DictFil`] / [`DdlFil`]: single-table tablespaces
//!   (`fil_create_new_single_table_tablespace`, `fil_delete_tablespace`,
//!   `fil_rename_tablespace`, `fil_open_single_table_tablespace`), with
//!   the `MLOG_FILE_*` redo records 1.0.6 writes and the buffer pool kept
//!   in step (`buf_LRU_invalidate_tablespace`).
//!
//! # Use
//!
//! ```ignore
//! let ad = DictAdapters::new(row_env.clone(), fil.clone());
//! ad.register_sys_tables(&dict_sys); // before rolling back recovered trxs
//! let ddl = DictDdl {
//!     sys: &dict_sys,
//!     store: &ad,
//!     btr: ad.btr(),
//!     hdr: ad.hdr(),
//!     fil: &ad,
//!     file_per_table,
//! };
//! let trx = ad.dict_trx(user_trx.clone()).await?; // or ad.new_dict_trx()
//! let latch = dict_sys.lock_data_dictionary().await;
//! ddl.create_table(&latch, &trx, table).await?;
//! let loader = ad.loader(&dict_sys);
//! ```
//!
//! [`DictAdapters::new`] takes the row environment (whose page environment
//! must be the buffer pool, [`PageEnv::Pool`], for the tablespace
//! operations) and the registry the pool reads and writes through.
//! The system tables must be registered with the row environment
//! ([`DictAdapters::register_sys_tables`]) before recovered transactions
//! are rolled back, so that the undo of their rows finds them.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::Arc,
};

use tracing::{error, warn};

use crate::{
    btr::{
        btr0btr::{btr_create, btr_free_but_not_root, btr_free_root, frame},
        btr0io::BtrIo,
        btr0pcur::BtrPcur,
        btr0types::{BTR_MODIFY_LEAF, BTR_SEARCH_LEAF},
    },
    buf::pool::BufferPool,
    data::data0types::DTuple,
    dict::{
        dict0boot::{
            FspDictHeader, SYS_COLUMNS, SYS_FIELDS, SYS_FOREIGN,
            SYS_FOREIGN_COLS, SYS_INDEXES, SYS_TABLES,
        },
        dict0crea::{BtrBtreeOps, BtreeOps, DdlFil, DictTrx, SysTableWriter},
        dict0dict::{DictSys, DroppedIndex},
        dict0err::{DictErr, DictResult},
        dict0load::{DictFil, DictLoader, SysKey, SysTableReader},
        dict0mem::{
            DROPPED_INDEX_TABLE_ID, DictIndex, DictName, DictTable, FIL_NULL,
        },
        dict0rec::{SysIndexesRow, SysRec, sys_indexes},
    },
    fil::{
        fil0fil::{Fil, ddl_file_name},
        fil0types::FIL_IBD_FILE_INITIAL_SIZE,
    },
    fsp::fsp0fsp::fsp_header_init,
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId},
    log::log0recv::{MlogBody, MlogRecord},
    mtr::{mtr0env::PageEnv, mtr0types::MlogType},
    page::{
        page0cur::PAGE_CUR_GE,
        page0page::{page_get_index_id, page_is_salvaged},
        page0types::PageWrite,
    },
    rem::{
        rem0cmp::{cmp_data_data, cmp_dtuple_rec},
        rem0rec::{RecOffsets, rec_get_nth_field, rec_get_offsets},
        rem0types::IndexDef,
    },
    row::{
        row0env::RowEnv,
        row0ins::{InsNode, row_insert_for_client},
        row0row::row_search_index_entry,
        row0types::{
            RecCopy, RowIndex, RowTable, col_dtype, data_field, null_field,
            tuple_of,
        },
        row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
        row0vers::pcur_user_rec,
    },
    trx::{trx0trx::Trx, trx0types::TrxDictOp},
    ut::ut0sync::Mutex,
};

/// The dictionary's integration traits over one engine. See the module
/// docs.
pub struct DictAdapters {
    /// The row layer (its page environment holds the system tables).
    row: RowEnv,
    /// The tablespace registry of the buffer pool.
    fil: Arc<Fil>,
    /// Tree creation and freeing on the same pages.
    btr: BtrBtreeOps,
    /// The dictionary header (id allocation).
    hdr: FspDictHeader,
    /// The transactions of the live [`EngineDictTrx`]s, by
    /// [`DictTrx::id`].
    trxs: Mutex<HashMap<u64, Arc<Trx>>>,
    /// The insert buffer, whose entries for a deleted tablespace go
    /// with it ([`DictAdapters::set_ibuf`]).
    ibuf: Mutex<std::sync::Weak<crate::ibuf::Ibuf>>,
    /// The damaged pages of the system tables of which the log has a warning.
    damaged: Mutex<BTreeSet<PageNo>>,
}

impl DictAdapters {
    /// The adapters of an engine: `row` is its row environment (the page
    /// environment and the transaction system), `fil` the registry of its
    /// tablespaces.
    pub fn new(row: RowEnv, fil: Arc<Fil>) -> Self {
        DictAdapters {
            btr: BtrBtreeOps::new(row.io.clone()),
            hdr: FspDictHeader::new(row.io.clone()),
            row,
            fil,
            trxs: Mutex::new(HashMap::new()),
            ibuf: Mutex::new(std::sync::Weak::new()),
            damaged: Mutex::new(BTreeSet::new()),
        }
    }

    /// The engine's insert buffer: deleting or discarding a tablespace
    /// deletes its buffered entries (`ibuf_delete_for_discarded_space`).
    pub fn set_ibuf(&self, ibuf: &Arc<crate::ibuf::Ibuf>) {
        *self.ibuf.lock() = Arc::downgrade(ibuf);
    }

    /// The page environment.
    pub fn io(&self) -> &PageEnv {
        &self.row.io
    }

    /// The row environment.
    pub fn row_env(&self) -> &RowEnv {
        &self.row
    }

    /// The tablespace registry.
    pub fn fil(&self) -> &Arc<Fil> {
        &self.fil
    }

    /// The [`BtreeOps`](crate::dict::dict0crea::BtreeOps).
    pub fn btr(&self) -> &BtrBtreeOps {
        &self.btr
    }

    /// The [`DictHeaderOps`](crate::dict::dict0boot::DictHeaderOps).
    pub fn hdr(&self) -> &FspDictHeader {
        &self.hdr
    }

    /// A loader of the tables of `sys` from the system tables.
    pub fn loader<'a>(
        &'a self,
        sys: &'a DictSys,
    ) -> DictLoader<'a, Self, Self> {
        DictLoader::new(sys, self, self)
    }

    /// Writes a file operation record (`fil_op_write_log`) in a
    /// mini-transaction of its own. `name` and `new_name` are written
    /// NUL-terminated.
    async fn log_file_op(
        &self,
        ty: MlogType,
        space: SpaceId,
        flags: u32,
        name: &str,
        new_name: Option<&str>,
    ) -> DictResult<()> {
        let z = |s: &str| {
            let mut v = s.as_bytes().to_vec();
            v.push(0);
            v
        };
        let rec = MlogRecord::new(
            ty,
            space,
            0,
            MlogBody::FileOp {
                flags,
                name: z(name),
                new_name: new_name.map(z),
            },
        );
        // This mini-transaction latches nothing, so it reserves no room.
        let _room = self.io().room().await?;
        let mut m = self.io().mtr().await?;
        m.log_record(rec);
        m.commit().await?;
        Ok(())
    }

    /// Tells the buffer pool about a new or newly opened space.
    async fn pool_space_added(&self, space: SpaceId) -> DictResult<()> {
        if let Some(s) = self.io().pool_stack() {
            let size = self.fil.space_get_size(space).await as u32;
            s.pool.space_added(space, size)?;
        }
        Ok(())
    }

    /// `fil_create_new_single_table_tablespace` (its `MLOG_FILE_CREATE` /
    /// `MLOG_FILE_CREATE2` record included) and then `fsp_header_init`,
    /// as `dict_build_table_def_step` does. The file of table `name` has a
    /// name of its own ([`ddl_file_name`]) until the commit.
    async fn create_space(
        &self,
        name: &str,
        flags: u32,
    ) -> DictResult<SpaceId> {
        let id = self.fil.assign_new_space_id();
        let name = &ddl_file_name(name, id);
        self.fil
            .create_new_single_table_space(
                id,
                name,
                flags as usize,
                FIL_IBD_FILE_INITIAL_SIZE,
            )
            .await
            .map_err(|e| match e {
                DbErr::Error => DictErr::Error,
                e => e.into(),
            })?;
        let r = self.init_space(id, name, flags).await;
        if r.is_err() {
            // Nobody else knows of the file.
            let _ = self.delete_space(id).await;
        }
        r.map(|()| id)
    }

    /// The rest of [`Self::create_space`], once space `id` has its file.
    async fn init_space(
        &self,
        id: SpaceId,
        name: &str,
        flags: u32,
    ) -> DictResult<()> {
        self.pool_space_added(id).await?;
        let ty = if flags != 0 {
            MlogType::MLogFileCreate2
        } else {
            MlogType::MLogFileCreate
        };
        self.log_file_op(ty, id, flags, name, None).await?;
        let mut m = self.io().mtr().await?;
        let r = fsp_header_init(
            &mut m,
            id,
            FIL_IBD_FILE_INITIAL_SIZE as u32,
            flags,
        )
        .await;
        m.commit().await?;
        r?;
        Ok(())
    }

    /// `fil_rename_tablespace` (from `dict_table_rename_in_cache`), whatever
    /// the file is called now.
    pub(crate) async fn rename_tablespace(
        &self,
        space: SpaceId,
        new: &str,
    ) -> bool {
        let Some(old) = self.fil.rename_tablespace(space, new).await else {
            return false;
        };
        old == new
            || self
                .log_file_op(
                    MlogType::MLogFileRename,
                    space,
                    0,
                    &old,
                    Some(new),
                )
                .await
                .is_ok()
    }

    /// `fil_delete_tablespace`: discards the pages of `space` from the
    /// buffer pool, deletes the file and logs `MLOG_FILE_DELETE`.
    pub(crate) async fn delete_space(
        &self,
        space: SpaceId,
    ) -> DictResult<bool> {
        match self.fil.acquire(space).await {
            Ok(_) => {}
            Err(DbErr::TablespaceDeleted) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        // Deleting the file cannot be undone, so what led to it must be in
        // the log files first: after a crash a DROP that left no trace in
        // the log would leave a table without a file. (1.0.6 does not flush
        // here and has that window.)
        self.io().flush_log().await?;
        self.fil.start_delete(space);
        let ibuf = self.ibuf.lock().upgrade();
        if let Some(ibuf) = ibuf {
            ibuf.drop_space(space).await?;
        }
        if let Some(s) = self.io().pool_stack() {
            s.pool.drop_space(space).await?;
        }
        let Some(path) = self.fil.delete_tablespace(space).await else {
            return Ok(false);
        };
        self.log_file_op(MlogType::MLogFileDelete, space, 0, &path, None)
            .await?;
        Ok(true)
    }
}

/// The SQL NULL-aware first field of an index record.
fn first_field(rec: &RecCopy) -> Option<&[u8]> {
    rec.field(0)
}

/// The fields of `rec` as a [`SysRec`].
pub fn sys_rec_of(rec: &RecCopy) -> SysRec {
    SysRec {
        deleted: rec.is_deleted(),
        fields: (0..rec.n_fields())
            .map(|i| rec.field(i).map(<[u8]>::to_vec))
            .collect(),
    }
}

/// The row (all columns, by column number) of clustered record `rec` of
/// system table `table`; the system columns the record carries
/// (`DB_TRX_ID`, `DB_ROLL_PTR`) are copied too, but the row layer sets
/// them anew on insert.
pub fn sys_row_of(table: &RowTable, rec: &SysRec) -> DictResult<DTuple> {
    let clust = table.clust();
    if rec.fields.len() != clust.n_fields() {
        return Err(DictErr::Corruption);
    }
    let mut row = table.row_template();
    for (i, f) in rec.fields.iter().enumerate() {
        let col = clust.col_no(i);
        let t = col_dtype(&table.dict.cols[col]);
        row.fields[col] = match f {
            Some(d) => data_field(t, d),
            None => null_field(t),
        };
    }
    Ok(row)
}

/// `btr_pcur_open_on_user_rec` + `btr_pcur_move_to_next_user_rec` over
/// index `index` of system table `table` in `io`: the records whose first
/// field matches `key`, in index order, delete-marked ones included.
pub async fn sys_index_scan(
    io: &PageEnv,
    table: &DictTable,
    index: &DictIndex,
    key: &SysKey,
    damaged: &Mutex<BTreeSet<PageNo>>,
) -> DictResult<Vec<SysRec>> {
    let ri = RowIndex::new(table, Arc::new(index.clone()));
    let first = index.fields.first().ok_or(DictErr::Corruption)?;
    let dtype = col_dtype(first.col());
    let (bytes, eq) = match key {
        SysKey::Eq(k) => (k.as_slice(), true),
        SysKey::Prefix(k) => (k.as_slice(), false),
    };
    let tuple = tuple_of(vec![data_field(dtype.clone(), bytes)]);
    let mut m = io.mtr().await?;
    let mut pcur = BtrPcur::new(&ri.def);
    let r = async {
        if bytes.is_empty() && !eq {
            pcur.open_at_index_side(&mut m, true, &ri.def, BTR_SEARCH_LEAF)
                .await?;
        } else {
            pcur.open_on_user_rec(
                &mut m,
                &ri.def,
                &tuple,
                PAGE_CUR_GE,
                BTR_SEARCH_LEAF,
            )
            .await?;
        }
        let mut out = Vec::new();
        loop {
            let page = pcur.page();
            let salvaged = page_is_salvaged(frame(&mut m, page).await?);
            if salvaged && damaged.lock().insert(page.page_no) {
                warn!(
                    "force_recovery: page {} of {} is damaged, so tables may \
                     be missing",
                    page.page_no, table.name
                );
            }
            let rec = match pcur_user_rec(&mut m, &ri, &pcur).await {
                Err(DbErr::Corruption) if salvaged => None,
                r => r?,
            };
            if let Some(rec) = rec {
                let past = if eq {
                    cmp_dtuple_rec(&tuple, &rec.buf, rec.origin, &rec.offsets)
                        < 0
                } else {
                    // Past every record that starts with the prefix in
                    // the collation order of the column.
                    let f = first_field(&rec).unwrap_or_default();
                    let f = &f[..f.len().min(bytes.len())];
                    cmp_data_data(
                        dtype.m_type,
                        dtype.pr_type as u32,
                        Some(bytes),
                        Some(f),
                    ) < 0
                };
                if past {
                    break;
                }
                if key.matches(first_field(&rec)) {
                    out.push(sys_rec_of(&rec));
                }
            }
            if !pcur.move_to_next(&mut m).await? {
                break;
            }
        }
        Ok::<_, DbErr>(out)
    }
    .await;
    m.commit().await?;
    Ok(r?)
}

impl SysTableReader for DictAdapters {
    async fn scan(
        &self,
        table: &DictTable,
        index: &DictIndex,
        key: &SysKey,
    ) -> DictResult<Vec<SysRec>> {
        sys_index_scan(self.io(), table, index, key, &self.damaged).await
    }
}

impl DictFil for DictAdapters {
    /// `fil_space_for_table_exists_in_mem`, then (unless `temporary`)
    /// `fil_open_single_table_tablespace`.
    async fn space_for_table_exists(
        &self,
        space: SpaceId,
        name: &DictName,
        temporary: bool,
    ) -> DictResult<bool> {
        if space == 0 {
            return Ok(true);
        }
        match self.fil.acquire(space).await {
            Ok(_) => return Ok(true),
            Err(DbErr::TablespaceDeleted) => {}
            Err(e) => return Err(e.into()),
        }
        if temporary {
            return Ok(false);
        }
        let Ok(name) = std::str::from_utf8(name.as_bytes()) else {
            return Ok(false);
        };
        let found = self.fil.open_single_table_tablespace(space, name).await?;
        if found {
            self.pool_space_added(space).await?;
        }
        Ok(found)
    }

    async fn restore_file_names(&self, mut tables: Vec<(SpaceId, DictName)>) {
        tables.retain(|(space, name)| {
            let Ok(name) = std::str::from_utf8(name.as_bytes()) else {
                return false;
            };
            let path = self.fil.make_ibd_filename(name);
            *space != 0
                && self
                    .fil
                    .loaded(*space)
                    .is_some_and(|s| Path::new(&s.name) != Path::new(&path))
        });
        if tables.len() > 1 {
            // They may have each other's names, so each first gets one that
            // no table has. If this ends here, the next start goes on.
            for (space, name) in &tables {
                let tmp = ddl_file_name(&name.to_string(), *space);
                self.rename_tablespace(*space, &tmp).await;
            }
        }
        for (space, name) in &tables {
            if !self.rename_tablespace(*space, &name.to_string()).await {
                warn!(
                    "the file of table {name} (space {space}) has another name"
                );
            }
        }
    }
}

impl DdlFil for DictAdapters {
    fn remove_all_locks_on_table(
        &self,
        table_id: u64,
        remove_also_table_sx_locks: bool,
    ) {
        self.row
            .lock_sys()
            .remove_all_on_table(table_id, remove_also_table_sx_locks);
    }

    async fn create_tablespace(
        &self,
        name: &DictName,
        flags: u32,
    ) -> DictResult<SpaceId> {
        let name = std::str::from_utf8(name.as_bytes())
            .map_err(|_| DictErr::Error)?;
        self.create_space(name, flags).await
    }

    async fn delete_tablespace(&self, space: SpaceId) -> bool {
        self.delete_space(space).await.unwrap_or(false)
    }

    async fn database_exists(&self, table: &DictName) -> bool {
        self.fil.database_exists(&table.to_string()).await
    }

    /// `ddl_truncate_table` for a single-table tablespace:
    /// `fil_discard_tablespace`, then a new tablespace with the flags of
    /// the old one.
    async fn recreate_tablespace(
        &self,
        space: SpaceId,
        name: &DictName,
    ) -> DictResult<Option<SpaceId>> {
        let flags = match self.fil.acquire(space).await {
            Ok(s) => s.flags,
            Err(DbErr::TablespaceDeleted) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // delete_space deletes the buffered entries of the space
        // (ibuf_delete_for_discarded_space).
        if !self.delete_space(space).await? {
            return Ok(None);
        }
        let name = std::str::from_utf8(name.as_bytes())
            .map_err(|_| DictErr::Error)?;
        let id = self.create_space(name, flags as u32).await?;
        // The old file is gone, so its name is free.
        self.rename_tablespace(id, name).await;
        Ok(Some(id))
    }

    async fn mkdir(&self, db: &str) -> bool {
        self.fil.mkdir(db).await
    }

    async fn rmdir(&self, db: &str) -> bool {
        self.fil.rmdir(db).await
    }
}

/// A row-layer error as a dictionary error.
fn row_err(e: DbErr) -> DictErr {
    match e {
        DbErr::DuplicateKey => DictErr::DuplicateKey,
        DbErr::RecordNotFound => DictErr::RecordNotFound,
        DbErr::Unsupported => DictErr::Unsupported,
        e => e.into(),
    }
}

/// The record of the SYS_INDEXES clustered index (`index`) with key
/// `r` (`TABLE_ID`, `ID`), X-latched by `io` (`BTR_MODIFY_LEAF`): its page,
/// origin and offsets.
async fn sys_indexes_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    r: &DTuple,
) -> Result<Option<(PageId, usize, RecOffsets)>, DbErr> {
    let mut pcur = BtrPcur::new(index);
    if !row_search_index_entry(io, index, r, BTR_MODIFY_LEAF, &mut pcur)
        .await?
    {
        return Ok(None);
    }
    let page = pcur.page();
    let p = io.page(page.space_id, page.page_no).await?;
    let offsets = rec_get_offsets(p, pcur.rec(), index, usize::MAX)?;
    Ok(Some((page, pcur.rec(), offsets)))
}

/// A 4-byte field of a record latched by `io`.
async fn rec_u32<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    n: usize,
) -> Result<u32, DbErr> {
    let p = io.page(page.space_id, page.page_no).await?;
    let f = rec_get_nth_field(p, rec, offsets, n).ok_or(DbErr::Corruption)?;
    Ok(u32::from_be_bytes(f.try_into().map_err(|_| DbErr::Corruption)?))
}

/// `page_rec_write_index_page_no`: writes `page_no` into the `PAGE_NO`
/// field of the SYS_INDEXES record (`MLOG_4BYTES`).
async fn page_rec_write_index_page_no<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    page_no: PageNo,
) -> Result<(), DbErr> {
    let (start, len) = offsets.nth(sys_indexes::PAGE_NO);
    if len != Some(4) {
        return Err(DbErr::Corruption);
    }
    let mut p = io.page_mut(page.space_id, page.page_no).await?;
    p.write_u32(rec + start, page_no);
    Ok(())
}

/// The clustered key tuple (`TABLE_ID`, `ID`) of a SYS_INDEXES record,
/// typed for `table` (SYS_INDEXES).
fn sys_indexes_key(table: &RowTable, table_id: u64, index_id: u64) -> DTuple {
    let ty = |i: usize| col_dtype(&table.dict.cols[table.clust().col_no(i)]);
    tuple_of(vec![
        data_field(ty(0), &table_id.to_be_bytes()),
        data_field(ty(1), &index_id.to_be_bytes()),
    ])
}

/// `dict_drop_index_tree` for the SYS_INDEXES record with clustered key
/// `r` (of `sys_indexes`): frees every page of the tree its `PAGE_NO`
/// names and writes `PAGE_NO = FIL_NULL`, the root free and the write in
/// one mini-transaction. Nothing if the tree is already freed, its
/// tablespace is missing, or the root is that of another index. `io` holds no
/// latches on entry; every mini-transaction is committed.
///
/// The row layer calls this when it rolls back the insert of a
/// SYS_INDEXES record (`row_undo_ins_remove_clust_rec`).
pub async fn dict_drop_index_tree<IO: BtrIo + ?Sized>(
    io: &mut IO,
    sys_indexes: &RowTable,
    r: &DTuple,
) -> Result<(), DbErr> {
    let def = &sys_indexes.clust().def;
    let found = async {
        let Some((page, rec, offsets)) = sys_indexes_rec(io, def, r).await?
        else {
            return Ok(None);
        };
        let root =
            rec_u32(io, page, rec, &offsets, sys_indexes::PAGE_NO).await?;
        let space =
            rec_u32(io, page, rec, &offsets, sys_indexes::SPACE).await?;
        Ok::<_, DbErr>(Some((space, root)))
    }
    .await;
    io.commit().await?;
    let Some((space, root)) = found? else {
        return Ok(());
    };
    if root == FIL_NULL {
        // The tree has already been freed.
        return Ok(());
    }
    // A single-table tablespace whose .ibd file is missing: do nothing.
    let exists = match io.space_size(space).await {
        Ok(_) => true,
        Err(DbErr::TablespaceDeleted) => false,
        Err(e) => {
            io.commit().await?;
            return Err(e);
        }
    };
    io.commit().await?;
    if !exists {
        return Ok(());
    }
    let index_id = crate::row::row0row::mach_read_be(&r.fields[1].data);
    let found = io.page(space, root).await.map(page_get_index_id);
    io.commit().await?;
    let found = found?;
    if found != index_id {
        // Can't happen without damage. The page belongs to somebody else.
        error!(
            "page {root} of space {space} is not the root of index \
             {index_id}, but of {found}; it is not freed"
        );
        return Ok(());
    }
    let r1 = btr_free_but_not_root(io, space, root).await;
    io.commit().await?;
    r1?;
    let r2 = async {
        let Some((page, rec, offsets)) = sys_indexes_rec(io, def, r).await?
        else {
            return Err(DbErr::Corruption);
        };
        btr_free_root(io, space, root).await?;
        page_rec_write_index_page_no(io, page, rec, &offsets, FIL_NULL).await
    }
    .await;
    io.commit().await?;
    r2
}

/// The transaction of a DDL operation over a real transaction (`trx_t`):
/// [`DictAdapters::dict_trx`] makes one.
///
/// The writer finds the transaction by [`DictTrx::id`], which is the id
/// the transaction had when the wrapper was made: after a
/// [`DictTrx::commit`] inside a DDL operation the row layer starts the
/// transaction again (with a new id) at its next row operation, as
/// `trx_start_if_not_started` does in 1.0.6.
pub struct EngineDictTrx<'a> {
    ad: &'a DictAdapters,
    trx: Arc<Trx>,
    handle: u64,
    /// `trx->check_foreigns`.
    pub check_foreigns: bool,
    /// Undoes the rows in [`DictTrx::rollback`]. With a dictionary, it also
    /// brings the dictionary cache back. The dictionary latch must then be
    /// noted in the transaction ([`Trx::note_schema_latch`]).
    pub undo_env: RowEnv,
}

impl EngineDictTrx<'_> {
    /// The transaction.
    pub fn trx(&self) -> &Arc<Trx> {
        &self.trx
    }

    /// `trx->dict_operation` and `trx->table_id`.
    pub fn dict_operation(&self) -> (TrxDictOp, u64) {
        let i = self.trx.lock_inner();
        (i.dict_operation, i.table_id)
    }
}

impl Drop for EngineDictTrx<'_> {
    fn drop(&mut self) {
        let mut m = self.ad.trxs.lock();
        if m.get(&self.handle).is_some_and(|t| Arc::ptr_eq(t, &self.trx)) {
            m.remove(&self.handle);
        }
    }
}

impl DictTrx for EngineDictTrx<'_> {
    fn id(&self) -> u64 {
        self.handle
    }

    fn set_dict_operation(&self, op: TrxDictOp) {
        let table_id = self.trx.lock_inner().table_id;
        self.trx.set_dict_operation(op, table_id);
    }

    fn set_table_id(&self, table_id: u64) {
        let op = self.trx.lock_inner().dict_operation;
        self.trx.set_dict_operation(op, table_id);
    }

    fn note_ddl(&self, table_id: u64, hidden: bool) {
        self.trx.note_ddl(table_id, hidden);
    }

    fn note_new_space(&self, space: SpaceId) {
        self.trx.note_new_space(space);
    }

    fn note_dropped_index(&self, index: DroppedIndex) {
        self.trx.note_dropped_index(index);
    }

    fn check_foreigns(&self) -> bool {
        self.check_foreigns
    }

    /// `trx_commit`.
    async fn commit(&self) -> DictResult<()> {
        self.trx.commit().await.map_err(row_err)
    }

    /// `trx_general_rollback` of the whole transaction, the rows undone by
    /// the row layer (which frees the trees of rolled-back SYS_INDEXES
    /// inserts).
    async fn rollback(&self) -> DictResult<()> {
        let mut undo = self.undo_env.undoer();
        self.trx.general_rollback(None, &mut undo).await.map_err(row_err)
    }
}

impl DictAdapters {
    /// A [`DictTrx`] over `trx`, which is started if it is not.
    pub async fn dict_trx(
        &self,
        trx: Arc<Trx>,
    ) -> DictResult<EngineDictTrx<'_>> {
        trx.start_if_not_started().await.map_err(row_err)?;
        let handle = trx.id();
        self.trxs.lock().insert(handle, trx.clone());
        Ok(EngineDictTrx {
            ad: self,
            trx,
            handle,
            check_foreigns: true,
            undo_env: self.row.clone(),
        })
    }

    /// A new transaction of the engine as a [`DictTrx`].
    pub async fn new_dict_trx(&self) -> DictResult<EngineDictTrx<'_>> {
        self.dict_trx(self.row.sys.trx_allocate()).await
    }

    fn trx_of(&self, handle: u64) -> DictResult<Arc<Trx>> {
        self.trxs.lock().get(&handle).cloned().ok_or(DictErr::Error)
    }

    /// The row-layer descriptor of system table `table`, registered with
    /// the row environment (rollback and purge find tables there).
    fn row_table(&self, table: &DictTable) -> Arc<RowTable> {
        let rt = Arc::new(RowTable::new(Arc::new(table.clone())));
        self.row.add_table(rt.clone());
        rt
    }

    /// Registers the cached system tables (`SYS_*`) of `sys` with the row
    /// environment, so that rolling back recovered dictionary
    /// transactions and purging finds them. Call after `dict_boot` (and
    /// again after SYS_FOREIGN / SYS_FOREIGN_COLS are loaded or created).
    pub fn register_sys_tables(&self, sys: &DictSys) {
        for name in [
            SYS_TABLES,
            SYS_COLUMNS,
            SYS_INDEXES,
            SYS_FIELDS,
            SYS_FOREIGN,
            SYS_FOREIGN_COLS,
        ] {
            if let Some(t) = sys.table_check_if_in_cache(name.as_bytes()) {
                self.row.add_table(Arc::new(RowTable::new(t)));
            }
        }
    }

    /// The clustered record of `table` with key `key`, deleted or not.
    async fn clust_rec(
        &self,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
    ) -> DictResult<Option<SysRec>> {
        let clust = table.first_index().ok_or(DictErr::Corruption)?;
        let first =
            key.first().cloned().flatten().ok_or(DictErr::Corruption)?;
        Ok(self
            .scan(table, clust, &SysKey::Eq(first))
            .await?
            .into_iter()
            .find(|r| {
                r.fields.len() >= key.len() && r.fields[..key.len()] == *key
            }))
    }

    /// The clustered reference tuple of key `key` of `rt`.
    fn ref_of(rt: &RowTable, key: &[Option<Vec<u8>>]) -> DTuple {
        let clust = rt.clust();
        tuple_of(
            key.iter()
                .enumerate()
                .map(|(i, f)| {
                    let t = col_dtype(&rt.dict.cols[clust.col_no(i)]);
                    match f {
                        Some(d) => data_field(t, d),
                        None => null_field(t),
                    }
                })
                .collect(),
        )
    }

    /// Runs `node` (positioned on clustered key `key`) as one statement of
    /// transaction `trx`.
    async fn run_update(
        &self,
        trx: &Arc<Trx>,
        node: &mut UpdNode,
        key: &[Option<Vec<u8>>],
    ) -> DictResult<()> {
        let r = Self::ref_of(&node.table, key);
        let found = {
            let mut m = self.io().mtr().await?;
            node.position_on_ref(&mut m, &r).await?
        };
        if !found {
            return Err(DictErr::RecordNotFound);
        }
        row_update_for_client(&self.row, trx, node).await.map_err(row_err)
    }
}

impl SysTableWriter for DictAdapters {
    async fn insert(
        &self,
        trx: u64,
        table: &DictTable,
        rec: SysRec,
    ) -> DictResult<()> {
        let trx = self.trx_of(trx)?;
        let rt = self.row_table(table);
        let mut node = InsNode::new(rt.clone());
        node.row = sys_row_of(&rt, &rec)?;
        row_insert_for_client(&self.row, &trx, &mut node)
            .await
            .map_err(row_err)
    }

    async fn delete_mark(
        &self,
        trx: u64,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
    ) -> DictResult<SysRec> {
        let trx = self.trx_of(trx)?;
        let cur = match self.clust_rec(table, key).await? {
            Some(r) if !r.deleted => r,
            _ => return Err(DictErr::RecordNotFound),
        };
        let rt = self.row_table(table);
        let mut node = UpdNode::new(rt);
        node.is_delete = true;
        self.run_update(&trx, &mut node, key).await?;
        Ok(cur)
    }

    async fn update(
        &self,
        trx: u64,
        table: &DictTable,
        key: &[Option<Vec<u8>>],
        rec: SysRec,
    ) -> DictResult<()> {
        let trx = self.trx_of(trx)?;
        let old = match self.clust_rec(table, key).await? {
            Some(r) if !r.deleted => r,
            _ => return Err(DictErr::RecordNotFound),
        };
        let rt = self.row_table(table);
        let old_row = sys_row_of(&rt, &old)?;
        let new_row = sys_row_of(&rt, &rec)?;
        let mut node = UpdNode::new(rt.clone());
        node.update = row_upd_calc_diff(&rt, &old_row, &new_row);
        if node.update.fields.is_empty() {
            return Ok(());
        }
        self.run_update(&trx, &mut node, key).await
    }

    async fn write_index_page_no(
        &self,
        sys_indexes: &DictTable,
        table_id: u64,
        index_id: u64,
        page_no: PageNo,
    ) -> DictResult<()> {
        let rt = self.row_table(sys_indexes);
        let r = sys_indexes_key(&rt, table_id, index_id);
        let def = &rt.clust().def;
        let mut m = self.io().mtr().await?;
        let res = async {
            let Some((page, rec, offsets)) =
                sys_indexes_rec(&mut m, def, &r).await?
            else {
                return Ok(false);
            };
            page_rec_write_index_page_no(&mut m, page, rec, &offsets, page_no)
                .await?;
            Ok::<_, DbErr>(true)
        }
        .await;
        m.commit().await?;
        if res? { Ok(()) } else { Err(DictErr::RecordNotFound) }
    }

    async fn create_index_tree<B: BtreeOps>(
        &self,
        _btr: &B,
        sys_indexes: &DictTable,
        row: &SysIndexesRow,
        comp: bool,
    ) -> DictResult<PageNo> {
        let rt = self.row_table(sys_indexes);
        let r = sys_indexes_key(&rt, row.table_id, row.id);
        let def = &rt.clust().def;
        let mut m = self.io().mtr().await?;
        let res = async {
            let Some((page, rec, offsets)) =
                sys_indexes_rec(&mut m, def, &r).await?
            else {
                return Err(DbErr::RecordNotFound);
            };
            let root = btr_create(&mut m, row.type_, row.space, row.id, comp)
                .await?
                .unwrap_or(FIL_NULL);
            page_rec_write_index_page_no(&mut m, page, rec, &offsets, root)
                .await?;
            Ok(root)
        }
        .await;
        m.commit().await?;
        res.map_err(row_err)
    }

    async fn drop_index_tree<B: BtreeOps>(
        &self,
        _btr: &B,
        sys_indexes: &DictTable,
        row: &SysIndexesRow,
    ) -> DictResult<()> {
        let rt = self.row_table(sys_indexes);
        let r = sys_indexes_key(&rt, row.table_id, row.id);
        let mut m = self.io().mtr().await?;
        if row.table_id == DROPPED_INDEX_TABLE_ID {
            let root = m.page(row.space, row.page_no).await;
            let id = root.map(page_get_index_id);
            m.commit().await?;
            if id? != row.id {
                return Err(DictErr::Corruption);
            }
        }
        Ok(dict_drop_index_tree(&mut m, &rt, &r).await?)
    }
}
