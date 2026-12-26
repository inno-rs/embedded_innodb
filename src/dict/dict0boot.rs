//! The data dictionary header (`dict/dict0boot.c`, `include/dict0boot.h`):
//! page 7 of the system tablespace, holding the id counters and the roots
//! of the clustered indexes of the system tables (ON_DISK.md section 7).
//!
//! The header fields are written with `MLOG_8BYTES` / `MLOG_4BYTES`, as in
//! 1.0.6.
//!
//! [`dict_boot`] puts the hard-coded definitions of SYS_TABLES,
//! SYS_COLUMNS, SYS_INDEXES and SYS_FIELDS in the cache.
//! [`DictHeaderOps`] is how the dictionary reaches the header page at run
//! time; [`FspDictHeader`] implements it over an [`FspIo`].

use crate::{
    data::data0types::{DATA_BINARY, DATA_INT},
    dict::{
        dict0dict::DictSys,
        dict0err::{DictErr, DictResult},
        dict0mem::{DICT_CLUSTERED, DICT_UNIQUE, DictIndex, DictTable},
    },
};
use crate::{
    fil::fil0types::FIL_PAGE_DATA,
    fsp::{
        fsp0fsp::{FsegHeader, fseg_create},
        fsp0io::FspIo,
        fsp0sys::{TreeType, btr_create},
        fsp0types::{FSEG_HEADER_SIZE, FSP_DICT_HDR_PAGE_NO},
    },
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
    mtr::{mtr0env::PageEnv, mtr0mtr::MtrPage},
    page::page0types::{PageWrite, be},
};

/// `DICT_HDR_SPACE`.
pub const DICT_HDR_SPACE: SpaceId = 0;
/// `DICT_HDR_PAGE_NO`.
pub const DICT_HDR_PAGE_NO: PageNo = FSP_DICT_HDR_PAGE_NO;
/// `DICT_HDR`: the header starts after the FIL header.
pub const DICT_HDR: usize = FIL_PAGE_DATA;
/// `DICT_HDR_ROW_ID`: the latest assigned row id.
pub const DICT_HDR_ROW_ID: usize = 0;
/// `DICT_HDR_TABLE_ID`: the latest assigned table id.
pub const DICT_HDR_TABLE_ID: usize = 8;
/// `DICT_HDR_INDEX_ID`: the latest assigned index id.
pub const DICT_HDR_INDEX_ID: usize = 16;
/// `DICT_HDR_MIX_ID`: obsolete, always `DICT_HDR_FIRST_ID`.
pub const DICT_HDR_MIX_ID: usize = 24;
/// `DICT_HDR_TABLES`: root of SYS_TABLES.CLUST_IND.
pub const DICT_HDR_TABLES: usize = 32;
/// `DICT_HDR_TABLE_IDS`: root of SYS_TABLES.ID_IND.
pub const DICT_HDR_TABLE_IDS: usize = 36;
/// `DICT_HDR_COLUMNS`: root of SYS_COLUMNS.CLUST_IND.
pub const DICT_HDR_COLUMNS: usize = 40;
/// `DICT_HDR_INDEXES`: root of SYS_INDEXES.CLUST_IND.
pub const DICT_HDR_INDEXES: usize = 44;
/// `DICT_HDR_FIELDS`: root of SYS_FIELDS.CLUST_IND.
pub const DICT_HDR_FIELDS: usize = 48;
/// `DICT_HDR_FSEG_HEADER`.
pub const DICT_HDR_FSEG_HEADER: usize = 56;
/// `DICT_HDR_FIRST_ID`: the first id the counters start from.
pub const DICT_HDR_FIRST_ID: u64 = 10;
/// `DICT_HDR_ROW_ID_WRITE_MARGIN`.
pub const DICT_HDR_ROW_ID_WRITE_MARGIN: u64 = 256;

/// `DICT_TABLES_ID`: SYS_TABLES and its clustered index.
pub const DICT_TABLES_ID: u64 = 1;
/// `DICT_COLUMNS_ID`.
pub const DICT_COLUMNS_ID: u64 = 2;
/// `DICT_INDEXES_ID`.
pub const DICT_INDEXES_ID: u64 = 3;
/// `DICT_FIELDS_ID`.
pub const DICT_FIELDS_ID: u64 = 4;
/// `DICT_TABLE_IDS_ID`: the secondary index SYS_TABLES.ID_IND.
pub const DICT_TABLE_IDS_ID: u64 = 5;

/// The dictionary header page (page 7).
pub struct DictHeader<B> {
    page: B,
}

/// The id counters of the dictionary header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DictHdrId {
    Row,
    Table,
    Index,
    Mix,
}

impl DictHdrId {
    const fn offset(self) -> usize {
        match self {
            DictHdrId::Row => DICT_HDR_ROW_ID,
            DictHdrId::Table => DICT_HDR_TABLE_ID,
            DictHdrId::Index => DICT_HDR_INDEX_ID,
            DictHdrId::Mix => DICT_HDR_MIX_ID,
        }
    }
}

/// The system index roots stored in the dictionary header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DictHdrRoot {
    Tables,
    TableIds,
    Columns,
    Indexes,
    Fields,
}

impl DictHdrRoot {
    const fn offset(self) -> usize {
        match self {
            DictHdrRoot::Tables => DICT_HDR_TABLES,
            DictHdrRoot::TableIds => DICT_HDR_TABLE_IDS,
            DictHdrRoot::Columns => DICT_HDR_COLUMNS,
            DictHdrRoot::Indexes => DICT_HDR_INDEXES,
            DictHdrRoot::Fields => DICT_HDR_FIELDS,
        }
    }

    /// The roots in `dict_hdr_create` order, with their index id and kind.
    pub const ALL: [(DictHdrRoot, u64, TreeType); 5] = [
        (DictHdrRoot::Tables, DICT_TABLES_ID, TreeType::Clustered),
        (DictHdrRoot::TableIds, DICT_TABLE_IDS_ID, TreeType::Secondary),
        (DictHdrRoot::Columns, DICT_COLUMNS_ID, TreeType::Clustered),
        (DictHdrRoot::Indexes, DICT_INDEXES_ID, TreeType::Clustered),
        (DictHdrRoot::Fields, DICT_FIELDS_ID, TreeType::Clustered),
    ];
}

impl<B: AsRef<[u8]>> DictHeader<B> {
    /// Wraps a whole page.
    pub fn new_checked(page: B) -> Result<Self, DbErr> {
        if page.as_ref().len() != UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(DictHeader { page })
    }

    /// An id counter.
    pub fn id(&self, which: DictHdrId) -> u64 {
        be::u64_at(self.page.as_ref(), DICT_HDR + which.offset())
            .expect("sized")
    }

    /// A system index root page.
    pub fn root(&self, which: DictHdrRoot) -> PageNo {
        be::u32_at(self.page.as_ref(), DICT_HDR + which.offset())
            .expect("sized")
    }

    /// `DICT_HDR_FSEG_HEADER`.
    pub fn fseg_header(&self) -> FsegHeader<&[u8]> {
        let s = DICT_HDR + DICT_HDR_FSEG_HEADER;
        FsegHeader::new_checked(&self.page.as_ref()[s..s + FSEG_HEADER_SIZE])
            .expect("sized")
    }
}

impl<W: PageWrite> DictHeader<W> {
    /// `mlog_write_dulint` of an id counter (`MLOG_8BYTES`).
    pub(crate) fn set_id(&mut self, which: DictHdrId, v: u64) {
        self.page.write_u64(DICT_HDR + which.offset(), v)
    }

    /// `mlog_write_ulint(.., MLOG_4BYTES)` of a root page number.
    pub(crate) fn set_root(&mut self, which: DictHdrRoot, page_no: PageNo) {
        self.page.write_u32(DICT_HDR + which.offset(), page_no)
    }
}

async fn dict_hdr<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<DictHeader<MtrPage<'_>>, DbErr> {
    DictHeader::new_checked(
        io.page_mut(DICT_HDR_SPACE, DICT_HDR_PAGE_NO).await?,
    )
}

/// `dict_hdr_create`: the dictionary header page (7) in a new segment, the
/// counters at `DICT_HDR_FIRST_ID`, and the empty B-trees of
/// SYS_TABLES.CLUST_IND (8), SYS_TABLES.ID_IND (9), SYS_COLUMNS (10),
/// SYS_INDEXES (11) and SYS_FIELDS (12) in a fresh system tablespace.
pub async fn dict_hdr_create<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<(), DbErr> {
    let page =
        fseg_create(io, DICT_HDR_SPACE, 0, DICT_HDR + DICT_HDR_FSEG_HEADER)
            .await?
            .ok_or(DbErr::OutOfFileSpace)?;
    if page != DICT_HDR_PAGE_NO {
        return Err(DbErr::Corruption);
    }
    {
        let mut h = dict_hdr(io).await?;
        for id in [
            DictHdrId::Row,
            DictHdrId::Table,
            DictHdrId::Index,
            DictHdrId::Mix,
        ] {
            h.set_id(id, DICT_HDR_FIRST_ID);
        }
    }
    for (root, index_id, tree) in DictHdrRoot::ALL {
        let page_no = btr_create(io, DICT_HDR_SPACE, index_id, tree)
            .await?
            .ok_or(DbErr::OutOfFileSpace)?;
        dict_hdr(io).await?.set_root(root, page_no);
    }
    Ok(())
}

/// `dict_hdr_get_new_id` for table and index ids: increments the stored
/// counter and returns the new value (so the first user table id is 11).
pub async fn dict_hdr_get_new_id<IO: FspIo + ?Sized>(
    io: &mut IO,
    which: DictHdrId,
) -> Result<u64, DbErr> {
    let mut h = dict_hdr(io).await?;
    let id = h.id(which) + 1;
    h.set_id(which, id);
    Ok(id)
}

/// `dict_hdr_flush_row_id`: stores the in-memory row id counter.
pub async fn dict_hdr_flush_row_id<IO: FspIo + ?Sized>(
    io: &mut IO,
    row_id: u64,
) -> Result<(), DbErr> {
    dict_hdr(io).await?.set_id(DictHdrId::Row, row_id);
    Ok(())
}

/// The row id to start from at boot: the stored value rounded up to
/// `DICT_HDR_ROW_ID_WRITE_MARGIN`, plus the margin (`dict_boot`).
pub fn dict_boot_row_id(stored: u64) -> u64 {
    stored.next_multiple_of(DICT_HDR_ROW_ID_WRITE_MARGIN)
        + DICT_HDR_ROW_ID_WRITE_MARGIN
}

/// The counters and roots of the dictionary header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DictHdrSnapshot {
    pub row_id: u64,
    pub table_id: u64,
    pub index_id: u64,
    pub mix_id: u64,
    /// The roots, in [`DictHdrRoot::ALL`] order.
    pub roots: [PageNo; 5],
}

impl DictHdrSnapshot {
    /// The root page of `which`.
    pub fn root(&self, which: DictHdrRoot) -> PageNo {
        let i = DictHdrRoot::ALL
            .iter()
            .position(|(r, _, _)| *r == which)
            .expect("listed");
        self.roots[i]
    }
}

impl<B: AsRef<[u8]>> DictHeader<B> {
    /// All the counters and roots.
    pub fn snapshot(&self) -> DictHdrSnapshot {
        DictHdrSnapshot {
            row_id: self.id(DictHdrId::Row),
            table_id: self.id(DictHdrId::Table),
            index_id: self.id(DictHdrId::Index),
            mix_id: self.id(DictHdrId::Mix),
            roots: DictHdrRoot::ALL.map(|(r, _, _)| self.root(r)),
        }
    }
}

/// Access to the dictionary header page (`dict_hdr_get` under a
/// mini-transaction): [`FspDictHeader`] x-latches page 7 and logs the
/// writes (`MLOG_8BYTES`).
pub trait DictHeaderOps: Send + Sync {
    /// Reads the counters and roots.
    fn read_header(
        &self,
    ) -> impl Future<Output = DictResult<DictHdrSnapshot>> + Send;

    /// `dict_hdr_get_new_id` for a table, index or mix id: increments the
    /// stored counter and returns the new value.
    fn get_new_id(
        &self,
        which: DictHdrId,
    ) -> impl Future<Output = DictResult<u64>> + Send;

    /// `dict_hdr_flush_row_id`: stores the row id counter.
    fn flush_row_id(
        &self,
        row_id: u64,
    ) -> impl Future<Output = DictResult<()>> + Send;
}

/// [`DictHeaderOps`] over a [`PageEnv`]: each call is one
/// mini-transaction on the header page.
pub struct FspDictHeader {
    io: PageEnv,
}

impl FspDictHeader {
    /// Uses the header page of `io`.
    pub fn new(io: impl Into<PageEnv>) -> Self {
        FspDictHeader { io: io.into() }
    }
}

impl DictHeaderOps for FspDictHeader {
    async fn read_header(&self) -> DictResult<DictHdrSnapshot> {
        let mut m = self.io.read().await?;
        let page = m.page(DICT_HDR_SPACE, DICT_HDR_PAGE_NO).await?;
        Ok(DictHeader::new_checked(page)?.snapshot())
    }

    async fn get_new_id(&self, which: DictHdrId) -> DictResult<u64> {
        if which == DictHdrId::Row {
            return Err(DictErr::InvalidInput);
        }
        let mut m = self.io.mtr().await?;
        let id = dict_hdr_get_new_id(&mut m, which).await;
        m.commit_after(&id).await?;
        Ok(id?)
    }

    async fn flush_row_id(&self, row_id: u64) -> DictResult<()> {
        let mut m = self.io.mtr().await?;
        let r = dict_hdr_flush_row_id(&mut m, row_id).await;
        m.commit_after(&r).await?;
        Ok(r?)
    }
}

/// The name of SYS_TABLES.
pub const SYS_TABLES: &str = "SYS_TABLES";
/// The name of SYS_COLUMNS.
pub const SYS_COLUMNS: &str = "SYS_COLUMNS";
/// The name of SYS_INDEXES.
pub const SYS_INDEXES: &str = "SYS_INDEXES";
/// The name of SYS_FIELDS.
pub const SYS_FIELDS: &str = "SYS_FIELDS";
/// The name of SYS_FOREIGN.
pub const SYS_FOREIGN: &str = "SYS_FOREIGN";
/// The name of SYS_FOREIGN_COLS.
pub const SYS_FOREIGN_COLS: &str = "SYS_FOREIGN_COLS";

/// The four boot tables as `dict_boot` defines them: `(name, id,
/// columns as (name, mtype, len), clustered key columns, root)`.
type BootTable = (
    &'static str,
    u64,
    &'static [(&'static str, usize, u32)],
    &'static [&'static str],
    DictHdrRoot,
);

const BOOT_TABLES: [BootTable; 4] = [
    (
        SYS_TABLES,
        DICT_TABLES_ID,
        &[
            ("NAME", DATA_BINARY, 0),
            ("ID", DATA_BINARY, 0),
            ("N_COLS", DATA_INT, 4),
            ("TYPE", DATA_INT, 4),
            ("MIX_ID", DATA_BINARY, 0),
            ("MIX_LEN", DATA_INT, 4),
            ("CLUSTER_NAME", DATA_BINARY, 0),
            ("SPACE", DATA_INT, 4),
        ],
        &["NAME"],
        DictHdrRoot::Tables,
    ),
    (
        SYS_COLUMNS,
        DICT_COLUMNS_ID,
        &[
            ("TABLE_ID", DATA_BINARY, 0),
            ("POS", DATA_INT, 4),
            ("NAME", DATA_BINARY, 0),
            ("MTYPE", DATA_INT, 4),
            ("PRTYPE", DATA_INT, 4),
            ("LEN", DATA_INT, 4),
            ("PREC", DATA_INT, 4),
        ],
        &["TABLE_ID", "POS"],
        DictHdrRoot::Columns,
    ),
    (
        SYS_INDEXES,
        DICT_INDEXES_ID,
        &[
            ("TABLE_ID", DATA_BINARY, 0),
            ("ID", DATA_BINARY, 0),
            ("NAME", DATA_BINARY, 0),
            ("N_FIELDS", DATA_INT, 4),
            ("TYPE", DATA_INT, 4),
            ("SPACE", DATA_INT, 4),
            ("PAGE_NO", DATA_INT, 4),
        ],
        &["TABLE_ID", "ID"],
        DictHdrRoot::Indexes,
    ),
    (
        SYS_FIELDS,
        DICT_FIELDS_ID,
        &[
            ("INDEX_ID", DATA_BINARY, 0),
            ("POS", DATA_INT, 4),
            ("COL_NAME", DATA_BINARY, 0),
        ],
        &["INDEX_ID", "POS"],
        DictHdrRoot::Fields,
    ),
];

/// `dict_boot` (the cache part): sets the row id counter from the header
/// and adds SYS_TABLES (with CLUST_IND and ID_IND), SYS_COLUMNS,
/// SYS_INDEXES and SYS_FIELDS with their hard-coded definitions and the
/// roots in the header. The other indexes of these tables, if any, are
/// loaded by `dict_load_sys_table` ([`crate::dict::dict0load`]).
pub async fn dict_boot(
    sys: &DictSys,
    hdr: &DictHdrSnapshot,
) -> DictResult<()> {
    sys.set_row_id(dict_boot_row_id(hdr.row_id)).await;
    for (name, id, cols, key, root) in BOOT_TABLES {
        let mut table = DictTable::new(name, DICT_HDR_SPACE, cols.len(), 0);
        for &(col, mtype, len) in cols {
            table.add_col(col, mtype as u32, 0, len);
        }
        table.id = id;
        sys.table_add_to_cache(table)?;
        let mut index = DictIndex::new_proto(
            name,
            "CLUST_IND",
            DICT_HDR_SPACE,
            DICT_UNIQUE | DICT_CLUSTERED,
            key.len(),
        );
        for &k in key {
            index.add_field(k, 0);
        }
        index.id = id;
        sys.index_add_to_cache(id, index, hdr.root(root), false)?;
        if name == SYS_TABLES {
            let mut index = DictIndex::new_proto(
                name,
                "ID_IND",
                DICT_HDR_SPACE,
                DICT_UNIQUE,
                1,
            );
            index.add_field("ID", 0);
            index.id = DICT_TABLE_IDS_ID;
            sys.index_add_to_cache(
                id,
                index,
                hdr.root(DictHdrRoot::TableIds),
                false,
            )?;
        }
    }
    Ok(())
}
