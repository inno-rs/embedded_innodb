//! The data dictionary header (`dict/dict0boot.c`, `include/dict0boot.h`):
//! page 7 of the system tablespace, holding the id counters and the roots
//! of the clustered indexes of the system tables (ON_DISK.md section 7).
//!
//! INTERIM(P4): raw, unlogged writes through [`FspIo`] (resolved Q14).

use crate::{
    fil::fil0types::FIL_PAGE_DATA,
    fsp::{
        fsp0fsp::{FsegHeader, fseg_create},
        fsp0io::FspIo,
        fsp0sys::{TreeType, btr_create},
        fsp0types::{FSEG_HEADER_SIZE, FSP_DICT_HDR_PAGE_NO},
    },
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::page0types::be,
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

impl<B: AsRef<[u8]> + AsMut<[u8]>> DictHeader<B> {
    // INTERIM(P4): raw, unlogged setters (MLOG_8BYTES / MLOG_4BYTES).

    pub(crate) fn set_id(&mut self, which: DictHdrId, v: u64) {
        be::set_u64(self.page.as_mut(), DICT_HDR + which.offset(), v)
            .expect("sized")
    }

    pub(crate) fn set_root(&mut self, which: DictHdrRoot, page_no: PageNo) {
        be::set_u32(self.page.as_mut(), DICT_HDR + which.offset(), page_no)
            .expect("sized")
    }
}

fn dict_hdr<IO: FspIo + ?Sized>(
    io: &mut IO,
) -> Result<DictHeader<&mut [u8]>, DbErr> {
    DictHeader::new_checked(io.page_mut(DICT_HDR_SPACE, DICT_HDR_PAGE_NO)?)
}

/// `dict_hdr_create`: the dictionary header page (7) in a new segment, the
/// counters at `DICT_HDR_FIRST_ID`, and the empty B-trees of
/// SYS_TABLES.CLUST_IND (8), SYS_TABLES.ID_IND (9), SYS_COLUMNS (10),
/// SYS_INDEXES (11) and SYS_FIELDS (12) in a fresh system tablespace.
pub fn dict_hdr_create<IO: FspIo + ?Sized>(io: &mut IO) -> Result<(), DbErr> {
    let page =
        fseg_create(io, DICT_HDR_SPACE, 0, DICT_HDR + DICT_HDR_FSEG_HEADER)?
            .ok_or(DbErr::OutOfFileSpace)?;
    if page != DICT_HDR_PAGE_NO {
        return Err(DbErr::Corruption);
    }
    {
        let mut h = dict_hdr(io)?;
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
        let page_no = btr_create(io, DICT_HDR_SPACE, index_id, tree)?
            .ok_or(DbErr::OutOfFileSpace)?;
        dict_hdr(io)?.set_root(root, page_no);
    }
    Ok(())
}

/// `dict_hdr_get_new_id` for table and index ids: increments the stored
/// counter and returns the new value (so the first user table id is 11).
pub fn dict_hdr_get_new_id<IO: FspIo + ?Sized>(
    io: &mut IO,
    which: DictHdrId,
) -> Result<u64, DbErr> {
    let mut h = dict_hdr(io)?;
    let id = h.id(which) + 1;
    h.set_id(which, id);
    Ok(id)
}

/// `dict_hdr_flush_row_id`: stores the in-memory row id counter.
pub fn dict_hdr_flush_row_id<IO: FspIo + ?Sized>(
    io: &mut IO,
    row_id: u64,
) -> Result<(), DbErr> {
    dict_hdr(io)?.set_id(DictHdrId::Row, row_id);
    Ok(())
}

/// The row id to start from at boot: the stored value rounded up to
/// `DICT_HDR_ROW_ID_WRITE_MARGIN`, plus the margin (`dict_boot`).
pub fn dict_boot_row_id(stored: u64) -> u64 {
    stored.next_multiple_of(DICT_HDR_ROW_ID_WRITE_MARGIN)
        + DICT_HDR_ROW_ID_WRITE_MARGIN
}
