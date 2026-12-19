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
//! * [`DictFil`] / [`DdlFil`]: single-table tablespaces
//!   (`fil_create_new_single_table_tablespace`, `fil_delete_tablespace`,
//!   `fil_rename_tablespace`, `fil_open_single_table_tablespace`), with
//!   the `MLOG_FILE_*` redo records 1.0.6 writes and the buffer pool kept
//!   in step (`buf_LRU_invalidate_tablespace`).
//!
//! # Use
//!
//! ```ignore
//! let adapters = DictAdapters::new(row_env.clone(), fil.clone());
//! let loader = adapters.loader(&dict_sys);
//! ```
//!
//! [`DictAdapters::new`] takes the row environment (whose page environment
//! must be the buffer pool, [`PageEnv::Pool`], for the tablespace
//! operations) and the registry the pool reads and writes through.

use std::sync::Arc;

use crate::{
    btr::{btr0pcur::BtrPcur, btr0types::BTR_SEARCH_LEAF},
    buf::pool::BufferPool,
    data::data0types::DTuple,
    dict::{
        dict0boot::FspDictHeader,
        dict0crea::{BtrBtreeOps, DdlFil},
        dict0dict::DictSys,
        dict0err::{DictErr, DictResult},
        dict0load::{DictFil, DictLoader, SysKey, SysTableReader},
        dict0mem::{DictIndex, DictName, DictTable},
        dict0rec::SysRec,
    },
    fil::{fil0fil::Fil, fil0types::FIL_IBD_FILE_INITIAL_SIZE},
    fsp::fsp0fsp::fsp_header_init,
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr, SpaceId},
    log::log0recv::{MlogBody, MlogRecord},
    mtr::{mtr0env::PageEnv, mtr0types::MlogType},
    page::page0cur::PAGE_CUR_GE,
    rem::rem0cmp::{cmp_data_data, cmp_dtuple_rec},
    row::{
        row0env::RowEnv,
        row0types::{
            RecCopy, RowIndex, RowTable, col_dtype, data_field, null_field,
            tuple_of,
        },
        row0vers::pcur_user_rec,
    },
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
        }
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
    /// as `dict_build_table_def_step` does.
    async fn create_space(
        &self,
        name: &str,
        flags: u32,
    ) -> DictResult<SpaceId> {
        let id = self
            .fil
            .create_new_single_table_space(
                0,
                name,
                flags as usize,
                FIL_IBD_FILE_INITIAL_SIZE,
            )
            .await
            .map_err(|e| match e {
                DbErr::Error => DictErr::Error,
                e => e.into(),
            })?;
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
        Ok(id)
    }

    /// `fil_delete_tablespace`: discards the pages of `space` from the
    /// buffer pool, deletes the file and logs `MLOG_FILE_DELETE`.
    async fn delete_space(&self, space: SpaceId) -> DictResult<bool> {
        if !self.fil.space_exists_in_mem(space) {
            return Ok(false);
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
            if let Some(rec) = pcur_user_rec(&mut m, &ri, &pcur).await? {
                let past = if eq {
                    cmp_dtuple_rec(
                        ri.def.cmp,
                        &tuple,
                        &rec.buf,
                        rec.origin,
                        &rec.offsets,
                    ) < 0
                } else {
                    // Past every record that starts with the prefix in
                    // the collation order of the column.
                    let f = first_field(&rec).unwrap_or_default();
                    let f = &f[..f.len().min(bytes.len())];
                    cmp_data_data(
                        ri.def.cmp,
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
        sys_index_scan(self.io(), table, index, key).await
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
    ) -> bool {
        if space == 0 || self.fil.space_exists_in_mem(space) {
            return true;
        }
        if temporary {
            return false;
        }
        let Ok(name) = std::str::from_utf8(name.as_bytes()) else {
            return false;
        };
        self.fil.open_single_table_tablespace(space, name).await
            && self.pool_space_added(space).await.is_ok()
    }
}

impl DdlFil for DictAdapters {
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

    async fn rename_tablespace(
        &self,
        space: SpaceId,
        old: &DictName,
        new: &DictName,
    ) -> bool {
        let (Ok(old), Ok(new)) = (
            std::str::from_utf8(old.as_bytes()),
            std::str::from_utf8(new.as_bytes()),
        ) else {
            return false;
        };
        if !self.fil.rename_tablespace(Some(old), space, new).await {
            return false;
        }
        self.log_file_op(MlogType::MLogFileRename, space, 0, old, Some(new))
            .await
            .is_ok()
    }

    /// `ddl_truncate_table` for a single-table tablespace:
    /// `fil_discard_tablespace`, then a new tablespace with the flags of
    /// the old one.
    async fn recreate_tablespace(
        &self,
        space: SpaceId,
        name: &DictName,
    ) -> DictResult<Option<SpaceId>> {
        let Some(flags) = self.fil.space_get_by_id(space).map(|s| s.flags)
        else {
            return Ok(None);
        };
        // INTEGRATION(ibuf): ibuf_delete_for_discarded_space(space).
        if !self.delete_space(space).await? {
            return Ok(None);
        }
        let name = std::str::from_utf8(name.as_bytes())
            .map_err(|_| DictErr::Error)?;
        self.create_space(name, flags as u32).await.map(Some)
    }

    async fn mkdir(&self, db: &str) -> bool {
        self.fil.mkdir(db).await
    }
}
