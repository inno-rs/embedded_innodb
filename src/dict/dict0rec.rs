//! The records of the dictionary system tables, as `dict0crea.c` builds
//! them (`dict_create_sys_*_tuple`) and `dict0load.c` reads them.
//!
//! The system tables are REDUNDANT tables with unique clustered indexes,
//! so a clustered record has the key fields, then `DB_TRX_ID` and
//! `DB_ROLL_PTR`, then the other columns (no `DB_ROW_ID`). A record is
//! handled as a [`SysRec`]: its fields in index order, `None` for SQL
//! NULL, and its delete mark. [`rec_encode_redundant`] /
//! [`rec_decode_redundant`] convert between a [`SysRec`] and the
//! physical REDUNDANT record.
//!
//! | table | clustered record fields |
//! |---|---|
//! | SYS_TABLES | NAME, trx, roll, ID, N_COLS, TYPE, MIX_ID, MIX_LEN, CLUSTER_NAME, SPACE |
//! | SYS_COLUMNS | TABLE_ID, POS, trx, roll, NAME, MTYPE, PRTYPE, LEN, PREC |
//! | SYS_INDEXES | TABLE_ID, ID, trx, roll, NAME, N_FIELDS, TYPE, SPACE, PAGE_NO |
//! | SYS_FIELDS | INDEX_ID, POS, trx, roll, COL_NAME |
//! | SYS_FOREIGN | ID, trx, roll, FOR_NAME, REF_NAME, N_COLS |
//! | SYS_FOREIGN_COLS | ID, POS, trx, roll, FOR_COL_NAME, REF_COL_NAME |
//!
//! Secondary records: SYS_TABLES.ID_IND is (ID, NAME); SYS_FOREIGN.FOR_IND
//! is (FOR_NAME, ID) and REF_IND is (REF_NAME, ID).

use crate::{
    data::data0types::{
        DATA_BINARY, DATA_BINARY_TYPE, DATA_BLOB, DATA_FIXBINARY,
        DATA_ROLL_PTR_LEN, DATA_TRX_ID_LEN,
    },
    dict::{
        dict0err::{DictErr, DictResult},
        dict0mem::{
            DICT_TABLE_ORDINARY, DICT_TF_BITS, DICT_TF_COMPACT,
            DICT_TF_FORMAT_MASK, DICT_TF_FORMAT_SHIFT, DICT_TF_FORMAT_ZIP,
            DICT_TF_ZSSIZE_MASK, DICT_TF_ZSSIZE_MAX, DICT_TF_ZSSIZE_SHIFT,
            DICT_TF2_BITS, DICT_TF2_SHIFT, DictForeign, DictIndex, DictName,
            DictTable, FIL_NULL, dtype_is_string_type,
        },
    },
    innodb::innodb0types::{PageNo, SpaceId},
};

/// A record of a system table index: the fields in index order (`None`
/// is SQL NULL) and the delete mark.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SysRec {
    pub deleted: bool,
    pub fields: Vec<Option<Vec<u8>>>,
}

impl SysRec {
    /// A record that is not delete-marked.
    pub fn new(fields: Vec<Option<Vec<u8>>>) -> Self {
        SysRec { deleted: false, fields }
    }

    /// Field `n`, which must not be SQL NULL.
    pub fn field(&self, n: usize) -> DictResult<&[u8]> {
        self.fields
            .get(n)
            .and_then(|f| f.as_deref())
            .ok_or(DictErr::Corruption)
    }

    /// Field `n` as a 4-byte big-endian integer (`mach_read_from_4`).
    pub fn u32(&self, n: usize) -> DictResult<u32> {
        let f = self.field(n)?;
        Ok(u32::from_be_bytes(f.try_into().map_err(|_| DictErr::Corruption)?))
    }

    /// Field `n` as an 8-byte big-endian integer (`mach_read_from_8`).
    pub fn u64(&self, n: usize) -> DictResult<u64> {
        let f = self.field(n)?;
        Ok(u64::from_be_bytes(f.try_into().map_err(|_| DictErr::Corruption)?))
    }

    /// Field `n` as a name.
    pub fn name(&self, n: usize) -> DictResult<DictName> {
        Ok(DictName::from(self.field(n)?))
    }

    fn check_n_fields(&self, n: usize) -> DictResult<()> {
        if self.fields.len() == n { Ok(()) } else { Err(DictErr::Corruption) }
    }
}

/// The system columns of a clustered record: `DB_TRX_ID` (6 bytes) and
/// `DB_ROLL_PTR` (7 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SysCols {
    pub trx_id: u64,
    pub roll_ptr: u64,
}

impl SysCols {
    fn fields(self) -> [Option<Vec<u8>>; 2] {
        [
            Some(self.trx_id.to_be_bytes()[8 - DATA_TRX_ID_LEN..].to_vec()),
            Some(
                self.roll_ptr.to_be_bytes()[8 - DATA_ROLL_PTR_LEN..].to_vec(),
            ),
        ]
    }

    /// The system columns at fields `n` and `n + 1` of `rec`.
    pub fn read(rec: &SysRec, n: usize) -> DictResult<Self> {
        let t = rec.field(n)?;
        let r = rec.field(n + 1)?;
        if t.len() != DATA_TRX_ID_LEN || r.len() != DATA_ROLL_PTR_LEN {
            return Err(DictErr::Corruption);
        }
        let mut b = [0u8; 8];
        b[8 - DATA_TRX_ID_LEN..].copy_from_slice(t);
        let trx_id = u64::from_be_bytes(b);
        let mut b = [0u8; 8];
        b[8 - DATA_ROLL_PTR_LEN..].copy_from_slice(r);
        Ok(SysCols { trx_id, roll_ptr: u64::from_be_bytes(b) })
    }
}

fn u32f(v: u32) -> Option<Vec<u8>> {
    Some(v.to_be_bytes().to_vec())
}

fn u64f(v: u64) -> Option<Vec<u8>> {
    Some(v.to_be_bytes().to_vec())
}

fn bytes(v: &[u8]) -> Option<Vec<u8>> {
    Some(v.to_vec())
}

// ---------------------------------------------------------------------------
// SYS_TABLES

/// SYS_TABLES clustered record field numbers.
pub mod sys_tables {
    pub const NAME: usize = 0;
    pub const ID: usize = 3;
    pub const N_COLS: usize = 4;
    pub const TYPE: usize = 5;
    pub const MIX_ID: usize = 6;
    pub const MIX_LEN: usize = 7;
    pub const CLUSTER_NAME: usize = 8;
    pub const SPACE: usize = 9;
    pub const N_FIELDS: usize = 10;
}

/// A SYS_TABLES row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysTablesRow {
    pub name: DictName,
    pub id: u64,
    /// `N_COLS`: the number of user columns, with the COMPACT flag in the
    /// high bit.
    pub n_cols: u32,
    /// `TYPE`: `DICT_TABLE_ORDINARY`, or the table flags of a table that
    /// has flags beyond `DICT_TF_COMPACT`.
    pub type_: u32,
    /// `MIX_ID`: unused, 8 zero bytes.
    pub mix_id: [u8; 8],
    /// `MIX_LEN`: the `DICT_TF2` flags.
    pub mix_len: u32,
    /// `CLUSTER_NAME`: unused, SQL NULL.
    pub cluster_name: Option<Vec<u8>>,
    pub space: SpaceId,
}

impl SysTablesRow {
    /// `dict_create_sys_tables_tuple` for a table that is not yet in the
    /// cache (its `n_def` is the number of user columns).
    pub fn from_table(table: &DictTable) -> Self {
        let flags = table.flags;
        let type_ =
            if flags & (!DICT_TF_COMPACT & !(!0u32 << DICT_TF_BITS)) != 0 {
                flags & !(!0u32 << DICT_TF_BITS)
            } else {
                DICT_TABLE_ORDINARY
            };
        SysTablesRow {
            name: table.name.clone(),
            id: table.id,
            n_cols: table.n_user_cols() as u32
                | ((flags & DICT_TF_COMPACT) << 31),
            type_,
            mix_id: [0; 8],
            mix_len: flags >> DICT_TF2_SHIFT,
            cluster_name: None,
            space: table.space,
        }
    }

    /// The clustered record.
    pub fn to_rec(&self, sys: SysCols) -> SysRec {
        let [t, r] = sys.fields();
        SysRec::new(vec![
            bytes(self.name.as_bytes()),
            t,
            r,
            u64f(self.id),
            u32f(self.n_cols),
            u32f(self.type_),
            bytes(&self.mix_id),
            u32f(self.mix_len),
            self.cluster_name.clone(),
            u32f(self.space),
        ])
    }

    /// Parses a clustered record.
    pub fn from_rec(rec: &SysRec) -> DictResult<Self> {
        use sys_tables::*;
        rec.check_n_fields(N_FIELDS)?;
        Ok(SysTablesRow {
            name: rec.name(NAME)?,
            id: rec.u64(ID)?,
            n_cols: rec.u32(N_COLS)?,
            type_: rec.u32(TYPE)?,
            mix_id: rec
                .field(MIX_ID)?
                .try_into()
                .map_err(|_| DictErr::Corruption)?,
            mix_len: rec.u32(MIX_LEN)?,
            cluster_name: rec.fields[CLUSTER_NAME].clone(),
            space: rec.u32(SPACE)?,
        })
    }

    /// The SYS_TABLES.ID_IND record: (ID, NAME).
    pub fn to_id_rec(&self) -> SysRec {
        SysRec::new(vec![u64f(self.id), bytes(self.name.as_bytes())])
    }

    /// `dict_sys_tables_get_flags`: the `DICT_TF` flags in `TYPE`, or
    /// `None` if they are invalid.
    pub fn tf_flags(&self) -> Option<u32> {
        let flags = self.type_;
        if flags == DICT_TABLE_ORDINARY {
            return Some(0);
        }
        if self.n_cols & 0x8000_0000 == 0 {
            return None;
        }
        if flags & (DICT_TF_FORMAT_MASK | DICT_TF_COMPACT)
            != (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT) | DICT_TF_COMPACT
        {
            return None;
        }
        if flags & DICT_TF_ZSSIZE_MASK
            > DICT_TF_ZSSIZE_MAX << DICT_TF_ZSSIZE_SHIFT
        {
            return None;
        }
        if flags & (!0u32 << DICT_TF_BITS) != 0 {
            return None;
        }
        Some(flags)
    }

    /// The table flags as `dict_load_table` computes them: `TYPE` (only
    /// for a table outside the system tablespace), plus the COMPACT bit
    /// of `N_COLS` and then the `MIX_LEN` flags (unknown ones dropped).
    /// `None` if `TYPE` is invalid.
    pub fn table_flags(&self) -> Option<u32> {
        let mut flags = if self.space != 0 { self.tf_flags()? } else { 0 };
        if self.n_cols & 0x8000_0000 != 0 {
            flags |= DICT_TF_COMPACT;
            let flags2 =
                self.mix_len & !(!0u32 << (DICT_TF2_BITS - DICT_TF2_SHIFT));
            flags |= flags2 << DICT_TF2_SHIFT;
        }
        Some(flags)
    }

    /// The number of user columns.
    pub fn n_user_cols(&self) -> usize {
        (self.n_cols & !0x8000_0000) as usize
    }
}

// ---------------------------------------------------------------------------
// SYS_COLUMNS

/// SYS_COLUMNS clustered record field numbers.
pub mod sys_columns {
    pub const TABLE_ID: usize = 0;
    pub const POS: usize = 1;
    pub const NAME: usize = 4;
    pub const MTYPE: usize = 5;
    pub const PRTYPE: usize = 6;
    pub const LEN: usize = 7;
    pub const PREC: usize = 8;
    pub const N_FIELDS: usize = 9;
}

/// A SYS_COLUMNS row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysColumnsRow {
    pub table_id: u64,
    pub pos: u32,
    pub name: DictName,
    pub mtype: u32,
    pub prtype: u32,
    pub len: u32,
    pub prec: u32,
}

/// `DATA_CLIENT_BINARY_CHARSET_COLL` (`my_charset_bin`).
pub const DATA_CLIENT_BINARY_CHARSET_COLL: u32 = 63;

impl SysColumnsRow {
    /// `dict_create_sys_columns_tuple` for column `i` of `table`.
    pub fn from_table(table: &DictTable, i: usize) -> Self {
        let col = table.col(i);
        SysColumnsRow {
            table_id: table.id,
            pos: i as u32,
            name: table.col_name(i).clone(),
            mtype: col.mtype,
            prtype: col.prtype,
            len: col.len,
            prec: 0,
        }
    }

    /// The clustered record.
    pub fn to_rec(&self, sys: SysCols) -> SysRec {
        let [t, r] = sys.fields();
        SysRec::new(vec![
            u64f(self.table_id),
            u32f(self.pos),
            t,
            r,
            bytes(self.name.as_bytes()),
            u32f(self.mtype),
            u32f(self.prtype),
            u32f(self.len),
            u32f(self.prec),
        ])
    }

    /// Parses a clustered record.
    pub fn from_rec(rec: &SysRec) -> DictResult<Self> {
        use sys_columns::*;
        rec.check_n_fields(N_FIELDS)?;
        Ok(SysColumnsRow {
            table_id: rec.u64(TABLE_ID)?,
            pos: rec.u32(POS)?,
            name: rec.name(NAME)?,
            mtype: rec.u32(MTYPE)?,
            prtype: rec.u32(PRTYPE)?,
            len: rec.u32(LEN)?,
            prec: rec.u32(PREC)?,
        })
    }

    /// The precise type as `dict_load_columns` sets it: a string column
    /// stored without a charset gets the binary collation if it is a
    /// binary string, else the default collation (0 in the embedded
    /// library, so unchanged).
    pub fn loaded_prtype(&self) -> u32 {
        let (mtype, prtype) = (self.mtype, self.prtype);
        if (prtype >> 16) & 0xFF == 0 && dtype_is_string_type(mtype) {
            let binary = mtype == DATA_FIXBINARY as u32
                || mtype == DATA_BINARY as u32
                || (mtype == DATA_BLOB as u32
                    && prtype & DATA_BINARY_TYPE as u32 != 0);
            if binary {
                return prtype + (DATA_CLIENT_BINARY_CHARSET_COLL << 16);
            }
        }
        prtype
    }
}

// ---------------------------------------------------------------------------
// SYS_INDEXES

/// SYS_INDEXES clustered record field numbers.
pub mod sys_indexes {
    pub const TABLE_ID: usize = 0;
    pub const ID: usize = 1;
    pub const NAME: usize = 4;
    pub const N_FIELDS: usize = 5;
    pub const TYPE: usize = 6;
    pub const SPACE: usize = 7;
    pub const PAGE_NO: usize = 8;
    pub const N_REC_FIELDS: usize = 9;
}

/// A SYS_INDEXES row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysIndexesRow {
    pub table_id: u64,
    pub id: u64,
    pub name: DictName,
    /// `N_FIELDS`: the number of user-defined fields (of the prototype).
    pub n_fields: u32,
    pub type_: u32,
    pub space: SpaceId,
    pub page_no: PageNo,
}

impl SysIndexesRow {
    /// `dict_create_sys_indexes_tuple` for prototype `index` of table
    /// `table_id`: `PAGE_NO` is `FIL_NULL` until the tree is created.
    pub fn from_index(table_id: u64, index: &DictIndex) -> Self {
        SysIndexesRow {
            table_id,
            id: index.id,
            name: index.name.clone(),
            n_fields: index.n_fields as u32,
            type_: index.type_,
            space: index.space,
            page_no: FIL_NULL,
        }
    }

    /// The clustered record.
    pub fn to_rec(&self, sys: SysCols) -> SysRec {
        let [t, r] = sys.fields();
        SysRec::new(vec![
            u64f(self.table_id),
            u64f(self.id),
            t,
            r,
            bytes(self.name.as_bytes()),
            u32f(self.n_fields),
            u32f(self.type_),
            u32f(self.space),
            u32f(self.page_no),
        ])
    }

    /// Whether it stands for the directory of a dropped database, and for no
    /// index.
    pub fn is_directory(&self) -> bool {
        self.n_fields == 0
    }

    /// Parses a clustered record.
    pub fn from_rec(rec: &SysRec) -> DictResult<Self> {
        use sys_indexes::*;
        rec.check_n_fields(N_REC_FIELDS)?;
        Ok(SysIndexesRow {
            table_id: rec.u64(TABLE_ID)?,
            id: rec.u64(ID)?,
            name: rec.name(NAME)?,
            n_fields: rec.u32(N_FIELDS)?,
            type_: rec.u32(TYPE)?,
            space: rec.u32(SPACE)?,
            page_no: rec.u32(PAGE_NO)?,
        })
    }
}

// ---------------------------------------------------------------------------
// SYS_FIELDS

/// SYS_FIELDS clustered record field numbers.
pub mod sys_fields {
    pub const INDEX_ID: usize = 0;
    pub const POS: usize = 1;
    pub const COL_NAME: usize = 4;
    pub const N_FIELDS: usize = 5;
}

/// A SYS_FIELDS row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysFieldsRow {
    pub index_id: u64,
    /// `POS`: the field number, or `(i << 16) + prefix_len` if any field
    /// of the index is a column prefix.
    pub pos: u32,
    pub col_name: DictName,
}

impl SysFieldsRow {
    /// `dict_create_sys_fields_tuple` for field `i` of prototype `index`.
    pub fn from_index(index: &DictIndex, i: usize) -> Self {
        let any_prefix =
            index.fields[..index.n_fields].iter().any(|f| f.prefix_len > 0);
        let field = &index.fields[i];
        let pos = if any_prefix {
            ((i as u32) << 16) + field.prefix_len as u32
        } else {
            i as u32
        };
        SysFieldsRow { index_id: index.id, pos, col_name: field.name.clone() }
    }

    /// The clustered record.
    pub fn to_rec(&self, sys: SysCols) -> SysRec {
        let [t, r] = sys.fields();
        SysRec::new(vec![
            u64f(self.index_id),
            u32f(self.pos),
            t,
            r,
            bytes(self.col_name.as_bytes()),
        ])
    }

    /// Parses a clustered record.
    pub fn from_rec(rec: &SysRec) -> DictResult<Self> {
        use sys_fields::*;
        rec.check_n_fields(N_FIELDS)?;
        Ok(SysFieldsRow {
            index_id: rec.u64(INDEX_ID)?,
            pos: rec.u32(POS)?,
            col_name: rec.name(COL_NAME)?,
        })
    }

    /// `(field number, prefix length)` as `dict_load_fields` decodes
    /// `POS` for field `i`. `None` if `POS` belongs to another field.
    pub fn decode_pos(&self, i: usize) -> Option<(usize, usize)> {
        let pos = self.pos as usize;
        if pos & 0xFFFF != i && pos & 0xFFFF_0000 != i << 16 {
            return None;
        }
        let prefix = if (i == 0 && pos > 0) || pos & 0xFFFF_0000 > 0 {
            pos & 0xFFFF
        } else {
            0
        };
        Some((i, prefix))
    }
}

// ---------------------------------------------------------------------------
// SYS_FOREIGN and SYS_FOREIGN_COLS

/// SYS_FOREIGN clustered record field numbers.
pub mod sys_foreign {
    pub const ID: usize = 0;
    pub const FOR_NAME: usize = 3;
    pub const REF_NAME: usize = 4;
    pub const N_COLS: usize = 5;
    pub const N_FIELDS: usize = 6;
}

/// A SYS_FOREIGN row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysForeignRow {
    pub id: DictName,
    pub for_name: DictName,
    pub ref_name: DictName,
    /// `N_COLS`: `n_fields + (type << 24)`.
    pub n_cols: u32,
}

impl SysForeignRow {
    /// The row of constraint `f`.
    pub fn from_foreign(f: &DictForeign) -> Self {
        SysForeignRow {
            id: f.id.clone(),
            for_name: f.foreign_table_name.clone(),
            ref_name: f.referenced_table_name.clone(),
            n_cols: f.n_fields as u32 + (f.type_ << 24),
        }
    }

    /// The clustered record.
    pub fn to_rec(&self, sys: SysCols) -> SysRec {
        let [t, r] = sys.fields();
        SysRec::new(vec![
            bytes(self.id.as_bytes()),
            t,
            r,
            bytes(self.for_name.as_bytes()),
            bytes(self.ref_name.as_bytes()),
            u32f(self.n_cols),
        ])
    }

    /// Parses a clustered record.
    pub fn from_rec(rec: &SysRec) -> DictResult<Self> {
        use sys_foreign::*;
        rec.check_n_fields(N_FIELDS)?;
        Ok(SysForeignRow {
            id: rec.name(ID)?,
            for_name: rec.name(FOR_NAME)?,
            ref_name: rec.name(REF_NAME)?,
            n_cols: rec.u32(N_COLS)?,
        })
    }

    /// `foreign->type` (`dict_load_foreign`).
    pub fn type_(&self) -> u32 {
        self.n_cols >> 24
    }

    /// `foreign->n_fields` (`dict_load_foreign`).
    pub fn n_fields(&self) -> usize {
        (self.n_cols & 0x3FF) as usize
    }

    /// The FOR_IND record: (FOR_NAME, ID).
    pub fn to_for_rec(&self) -> SysRec {
        SysRec::new(vec![
            bytes(self.for_name.as_bytes()),
            bytes(self.id.as_bytes()),
        ])
    }

    /// The REF_IND record: (REF_NAME, ID).
    pub fn to_ref_rec(&self) -> SysRec {
        SysRec::new(vec![
            bytes(self.ref_name.as_bytes()),
            bytes(self.id.as_bytes()),
        ])
    }
}

/// SYS_FOREIGN_COLS clustered record field numbers.
pub mod sys_foreign_cols {
    pub const ID: usize = 0;
    pub const POS: usize = 1;
    pub const FOR_COL_NAME: usize = 4;
    pub const REF_COL_NAME: usize = 5;
    pub const N_FIELDS: usize = 6;
}

/// A SYS_FOREIGN_COLS row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysForeignColsRow {
    pub id: DictName,
    pub pos: u32,
    pub for_col_name: DictName,
    pub ref_col_name: DictName,
}

impl SysForeignColsRow {
    /// The clustered record.
    pub fn to_rec(&self, sys: SysCols) -> SysRec {
        let [t, r] = sys.fields();
        SysRec::new(vec![
            bytes(self.id.as_bytes()),
            u32f(self.pos),
            t,
            r,
            bytes(self.for_col_name.as_bytes()),
            bytes(self.ref_col_name.as_bytes()),
        ])
    }

    /// Parses a clustered record.
    pub fn from_rec(rec: &SysRec) -> DictResult<Self> {
        use sys_foreign_cols::*;
        rec.check_n_fields(N_FIELDS)?;
        Ok(SysForeignColsRow {
            id: rec.name(ID)?,
            pos: rec.u32(POS)?,
            for_col_name: rec.name(FOR_COL_NAME)?,
            ref_col_name: rec.name(REF_COL_NAME)?,
        })
    }
}

// ---------------------------------------------------------------------------
// Physical REDUNDANT records.

/// `REC_N_OLD_EXTRA_BYTES`.
const REC_N_OLD_EXTRA_BYTES: usize = 6;
/// `REC_1BYTE_OFFS_LIMIT`.
const REC_1BYTE_OFFS_LIMIT: usize = 0x7F;
/// `REC_2BYTE_OFFS_LIMIT`.
const REC_2BYTE_OFFS_LIMIT: usize = 0x7FFF;
/// `REC_INFO_DELETED_FLAG`.
const REC_INFO_DELETED_FLAG: u8 = 0x20;

/// Builds the REDUNDANT record of `rec` as `rec_convert_dtuple_to_rec_old`
/// does for a tuple with no externally stored fields: `(bytes, origin)`.
/// SQL NULL fields take no data bytes (every system table column that may
/// be NULL is variable-length). The next-record pointer, heap number and
/// owned count are 0; they belong to the page.
pub fn rec_encode_redundant(rec: &SysRec) -> DictResult<(Vec<u8>, usize)> {
    let n = rec.fields.len();
    if n == 0 || n > 1023 {
        return Err(DictErr::Corruption);
    }
    let data_size: usize =
        rec.fields.iter().map(|f| f.as_ref().map_or(0, Vec::len)).sum();
    if data_size > REC_2BYTE_OFFS_LIMIT {
        return Err(DictErr::TooBigRecord);
    }
    let short = data_size <= REC_1BYTE_OFFS_LIMIT;
    let offs_size = if short { n } else { 2 * n };
    let origin = offs_size + REC_N_OLD_EXTRA_BYTES;
    let mut b = vec![0u8; origin + data_size];
    // origin-3: bit 0 short flag, bits 1..7 n_fields low 7 bits;
    // origin-4: bits 0..2 n_fields high 3 bits.
    let v = ((n as u16) << 1) | u16::from(short);
    b[origin - 4..origin - 2].copy_from_slice(&v.to_be_bytes());
    if rec.deleted {
        b[origin - 6] = REC_INFO_DELETED_FLAG;
    }
    let mut end = 0usize;
    for (i, f) in rec.fields.iter().enumerate() {
        let ored = match f {
            None => end | if short { 0x80 } else { 0x8000 },
            Some(d) => {
                b[origin + end..origin + end + d.len()].copy_from_slice(d);
                end += d.len();
                end
            }
        };
        if short {
            b[origin - REC_N_OLD_EXTRA_BYTES - i - 1] = ored as u8;
        } else {
            let p = origin - REC_N_OLD_EXTRA_BYTES - 2 * i - 2;
            b[p..p + 2].copy_from_slice(&(ored as u16).to_be_bytes());
        }
    }
    Ok((b, origin))
}

/// Parses the REDUNDANT record whose origin is `rec` in `page` (a whole
/// page frame or a buffer from [`rec_encode_redundant`]). Externally
/// stored fields are not expected in system tables and are reported as
/// corruption.
pub fn rec_decode_redundant(page: &[u8], rec: usize) -> DictResult<SysRec> {
    use crate::rem::rem0rec::{
        rec_get_1byte_offs_flag, rec_get_deleted_flag, rec_get_n_fields_old,
    };
    if rec < REC_N_OLD_EXTRA_BYTES || rec > page.len() {
        return Err(DictErr::Corruption);
    }
    let n = rec_get_n_fields_old(page, rec);
    let short = rec_get_1byte_offs_flag(page, rec);
    let offs_size = if short { n } else { 2 * n };
    if n == 0 || rec < REC_N_OLD_EXTRA_BYTES + offs_size {
        return Err(DictErr::Corruption);
    }
    let deleted = rec_get_deleted_flag(page, rec, false);
    let mut fields = Vec::with_capacity(n);
    let mut start = 0usize;
    for i in 0..n {
        let (end, null) = if short {
            let v = page[rec - REC_N_OLD_EXTRA_BYTES - i - 1] as usize;
            (v & 0x7F, v & 0x80 != 0)
        } else {
            let p = rec - REC_N_OLD_EXTRA_BYTES - 2 * i - 2;
            let v = u16::from_be_bytes([page[p], page[p + 1]]) as usize;
            if v & 0x4000 != 0 {
                return Err(DictErr::Corruption); // externally stored
            }
            (v & 0x3FFF, v & 0x8000 != 0)
        };
        if end < start || rec + end > page.len() {
            return Err(DictErr::Corruption);
        }
        fields.push(if null {
            None
        } else {
            Some(page[rec + start..rec + end].to_vec())
        });
        start = end;
    }
    Ok(SysRec { deleted, fields })
}
