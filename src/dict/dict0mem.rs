//! The in-memory dictionary objects of 1.0.6 (`dict/dict0mem.c`,
//! `include/dict0mem.h`, and the column/index helpers of `dict0dict.c`).
//!
//! * [`DictCol`] is `dict_col_t`, a table column.
//! * [`DictField`] is `dict_field_t`, a field of an index.
//! * [`DictIndex`] is `dict_index_t`. An index is built twice, as in 1.0.6:
//!   first as a *prototype* with only the user-defined fields
//!   ([`DictIndex::new_proto`], `dict_mem_index_create`), then as the
//!   *internal representation* the cache keeps, with the system and
//!   clustered-key fields appended ([`DictTable::index_build_internal`],
//!   `dict_index_build_internal_clust` / `_non_clust`).
//! * [`DictTable`] is `dict_table_t`. The system columns `DB_ROW_ID`,
//!   `DB_TRX_ID` and `DB_ROLL_PTR` are the *last* three columns and are
//!   added when the table enters the cache
//!   ([`DictTable::add_system_columns`], `dict_table_add_system_columns`).
//! * [`DictForeign`] is `dict_foreign_t`.
//!
//! Objects in the cache are immutable snapshots behind `Arc`s; the cache
//! replaces a table's `Arc` when the table changes (copy on write, see
//! `dict0dict.rs`). The counters that 1.0.6 updates in place while users
//! hold the table (open handle count, foreign key checks, statistics) are
//! in [`TableShared`], shared by every snapshot of a table.
//!
//! Names are byte strings ([`DictName`]): 1.0.6 compares them with
//! `strcmp`, stores them unchanged in the system tables, and uses names
//! that are not UTF-8 (the `TEMP_INDEX_PREFIX` byte `0xFF`).

use std::{borrow::Borrow, fmt, sync::Arc};

use crate::{
    data::data0types::{
        DATA_BINARY, DATA_BINARY_TYPE, DATA_BLOB, DATA_CHAR, DATA_CLIENT,
        DATA_DOUBLE, DATA_FIXBINARY, DATA_FLOAT, DATA_INT, DATA_N_SYS_COLS,
        DATA_NOT_NULL, DATA_ROLL_PTR, DATA_ROLL_PTR_LEN, DATA_ROW_ID,
        DATA_ROW_ID_LEN, DATA_SYS, DATA_TRX_ID, DATA_TRX_ID_LEN,
        DATA_VARCLIENT,
    },
    dict::dict0err::{DictErr, DictResult},
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{PageNo, SpaceId, UNIV_PAGE_SIZE},
    page::page0zip::page_zip_empty_size,
    rem::rem0types::{
        DICT_NORMALIZED, DICT_PREFIX_PAGES, DICT_TRUNCATED_PAGES,
        PREFIX_MAX_NODE_PTR_SIZE, PREFIX_MAX_REC_SIZE,
    },
    trx::trx0changes::{Changes, Flag},
    ut::ut0sync::{AtomicBool, AtomicU64, AtomicUsize, Mutex, Ordering},
};

#[cfg(all(test, innodb_shuttle))]
use crate::{
    api::api0shuttle_tests::WAIT_OVERLOOKED,
    tests::test0shuttle::bug_is_planted,
};

// ---------------------------------------------------------------------------
// Constants (include/dict0mem.h, include/dict0boot.h, include/ut0ut.h).

/// `DICT_CLUSTERED`: clustered index.
pub const DICT_CLUSTERED: u32 = 1;
/// `DICT_UNIQUE`: unique index.
pub const DICT_UNIQUE: u32 = 2;
/// `DICT_UNIVERSAL`: index which can contain records from any other index.
pub const DICT_UNIVERSAL: u32 = 4;
/// `DICT_IBUF`: insert buffer tree.
pub const DICT_IBUF: u32 = 8;

/// `DICT_TABLE_ORDINARY`: the `SYS_TABLES.TYPE` of an ordinary table.
pub const DICT_TABLE_ORDINARY: u32 = 1;

/// `DICT_TF_COMPACT`: compact page format.
pub const DICT_TF_COMPACT: u32 = 1;
/// `DICT_TF_ZSSIZE_SHIFT`.
pub const DICT_TF_ZSSIZE_SHIFT: u32 = 1;
/// `DICT_TF_ZSSIZE_MASK`: compressed page size (0 = uncompressed).
pub const DICT_TF_ZSSIZE_MASK: u32 = 15 << DICT_TF_ZSSIZE_SHIFT;
/// `DICT_TF_ZSSIZE_MAX`: `UNIV_PAGE_SIZE_SHIFT - PAGE_ZIP_MIN_SIZE_SHIFT + 1`.
pub const DICT_TF_ZSSIZE_MAX: u32 = 14 - 10 + 1;
/// `DICT_TF_FORMAT_SHIFT`: file format.
pub const DICT_TF_FORMAT_SHIFT: u32 = 5;
/// `DICT_TF_BITS`: number of flag bits.
pub const DICT_TF_BITS: u32 = 6;
/// `DICT_TF_FORMAT_MASK`.
pub const DICT_TF_FORMAT_MASK: u32 = (!(!0u32
    << (DICT_TF_BITS - DICT_TF_FORMAT_SHIFT)))
    << DICT_TF_FORMAT_SHIFT;
/// `DICT_TF_FORMAT_51`: InnoDB/MySQL up to 5.1 (Antelope).
pub const DICT_TF_FORMAT_51: u32 = 0;
/// `DICT_TF_FORMAT_ZIP`: compressed tables, new BLOB treatment (Barracuda).
pub const DICT_TF_FORMAT_ZIP: u32 = 1;
/// `DICT_TF_FORMAT_MAX`.
pub const DICT_TF_FORMAT_MAX: u32 = DICT_TF_FORMAT_ZIP;
/// Not in 1.0.6: the file format number of a database that has or had an
/// index with [`DICT_PREFIX_PAGES`]. No table has it in its flags.
///
/// While the format was in work, the number was 25. Such databases have pages
/// without high keys and are refused.
pub const FILE_FORMAT_PREFIX_PAGES: u32 = 2;
/// The same for [`DICT_TRUNCATED_PAGES`]. While that format was in work, the
/// number was 26. Such databases are refused.
pub const FILE_FORMAT_TRUNCATED_PAGES: u32 = 3;

/// Whether this engine can open a database with file format number `id`.
pub fn file_format_is_known(id: u32) -> bool {
    id <= FILE_FORMAT_TRUNCATED_PAGES
}

/// The file format number that a database needs for an index with the type
/// bits `type_`, or 0.
pub fn file_format_of_index(type_: u32) -> u32 {
    if type_ & DICT_TRUNCATED_PAGES != 0 {
        FILE_FORMAT_TRUNCATED_PAGES
    } else if type_ & DICT_PREFIX_PAGES != 0 {
        FILE_FORMAT_PREFIX_PAGES
    } else {
        0
    }
}
/// `DICT_TF2_SHIFT`: shift of the additional flags in `table->flags`.
pub const DICT_TF2_SHIFT: u32 = DICT_TF_BITS;
/// `DICT_TF2_TEMPORARY`: table from `CREATE TEMPORARY TABLE`.
pub const DICT_TF2_TEMPORARY: u32 = 1;
/// `DICT_TF2_BITS`: total number of bits in `table->flags`.
pub const DICT_TF2_BITS: u32 = DICT_TF2_SHIFT + 1;

/// `DICT_MAX_INDEX_COL_LEN` (= `REC_MAX_INDEX_COL_LEN`): the longest
/// indexed column prefix. Must never change (file compatibility).
pub const DICT_MAX_INDEX_COL_LEN: usize = 768;

/// `BTR_EXTERN_FIELD_REF_SIZE`: size of an externally stored field
/// reference.
pub const BTR_EXTERN_FIELD_REF_SIZE: usize = 20;

/// `TEMP_INDEX_PREFIX`: prefix byte of the name of an index that is being
/// created or dropped.
pub const TEMP_INDEX_PREFIX: u8 = 0xFF;

/// The `TABLE_ID` of the SYS_INDEXES row of a dropped index whose tree is
/// still to be freed (not in 1.0.6). No table has this id.
pub const DROPPED_INDEX_TABLE_ID: u64 = 0;

/// The name of the generated clustered index of a table without a primary
/// key (`GEN_CLUST_INDEX` in `api0api.c`).
pub const GEN_CLUST_INDEX: &str = "GEN_CLUST_INDEX";

/// `DICT_FOREIGN_ON_DELETE_CASCADE`.
pub const DICT_FOREIGN_ON_DELETE_CASCADE: u32 = 1;
/// `DICT_FOREIGN_ON_DELETE_SET_NULL`.
pub const DICT_FOREIGN_ON_DELETE_SET_NULL: u32 = 2;
/// `DICT_FOREIGN_ON_UPDATE_CASCADE`.
pub const DICT_FOREIGN_ON_UPDATE_CASCADE: u32 = 4;
/// `DICT_FOREIGN_ON_UPDATE_SET_NULL`.
pub const DICT_FOREIGN_ON_UPDATE_SET_NULL: u32 = 8;
/// `DICT_FOREIGN_ON_DELETE_NO_ACTION`.
pub const DICT_FOREIGN_ON_DELETE_NO_ACTION: u32 = 16;
/// `DICT_FOREIGN_ON_UPDATE_NO_ACTION`.
pub const DICT_FOREIGN_ON_UPDATE_NO_ACTION: u32 = 32;

/// `REC_N_OLD_EXTRA_BYTES`.
const REC_N_OLD_EXTRA_BYTES: usize = 6;
/// `REC_N_NEW_EXTRA_BYTES`.
const REC_N_NEW_EXTRA_BYTES: usize = 5;
/// `REC_MAX_N_FIELDS`.
const REC_MAX_N_FIELDS: usize = 1024 - 1;
/// `REC_NODE_PTR_SIZE`.
const REC_NODE_PTR_SIZE: usize = 4;

/// `page_get_free_space_of_empty(comp)` for an uncompressed page:
/// the page minus the supremum end, the page trailer and two directory
/// slots (`PAGE_NEW_SUPREMUM_END` = 120, `PAGE_OLD_SUPREMUM_END` = 125).
pub const fn page_free_space_of_empty(comp: bool) -> usize {
    let supremum_end = if comp { 120 } else { 125 };
    UNIV_PAGE_SIZE - supremum_end - 8 - 2 * 2
}

// ---------------------------------------------------------------------------
// Names.

/// A dictionary name (table, column, index or constraint name): the bytes
/// 1.0.6 stores and compares with `strcmp`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct DictName(Vec<u8>);

impl DictName {
    /// The name bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The name as text, with invalid UTF-8 replaced.
    pub fn to_string_lossy(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }

    /// Byte length (`strlen`).
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the name is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the name starts with `prefix` (byte-wise).
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        self.0.starts_with(prefix)
    }
}

impl From<&str> for DictName {
    fn from(s: &str) -> Self {
        DictName(s.as_bytes().to_vec())
    }
}

impl From<String> for DictName {
    fn from(s: String) -> Self {
        DictName(s.into_bytes())
    }
}

impl From<&[u8]> for DictName {
    fn from(b: &[u8]) -> Self {
        DictName(b.to_vec())
    }
}

impl From<Vec<u8>> for DictName {
    fn from(b: Vec<u8>) -> Self {
        DictName(b)
    }
}

impl Borrow<[u8]> for DictName {
    fn borrow(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq<str> for DictName {
    fn eq(&self, other: &str) -> bool {
        self.0 == other.as_bytes()
    }
}

impl PartialEq<&str> for DictName {
    fn eq(&self, other: &&str) -> bool {
        self.0 == other.as_bytes()
    }
}

impl fmt::Display for DictName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.0))
    }
}

impl fmt::Debug for DictName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(&self.0))
    }
}

/// `dict_get_db_name_len`: the length of the database part of a
/// `db/table` name (0 if there is no `/`).
pub fn dict_get_db_name_len(name: &[u8]) -> usize {
    name.iter().position(|&b| b == b'/').unwrap_or(0)
}

/// `dict_remove_db_name`: the table part of a `db/table` name.
pub fn dict_remove_db_name(name: &[u8]) -> &[u8] {
    match name.iter().position(|&b| b == b'/') {
        Some(p) => &name[p + 1..],
        None => name,
    }
}

/// `dict_tables_have_same_db`.
pub fn dict_tables_have_same_db(a: &[u8], b: &[u8]) -> bool {
    let la = dict_get_db_name_len(a);
    la > 0 && la == dict_get_db_name_len(b) && a[..la] == b[..la]
}

// ---------------------------------------------------------------------------
// Data type size helpers (include/data0type.ic).

/// `dtype_get_fixed_size_low`: the fixed size of a type, 0 if variable.
/// `mbminlen == mbmaxlen` always holds in the embedded build (the charset
/// width callback returns 0, 0), so `DATA_CLIENT` is always fixed.
pub fn dtype_get_fixed_size_low(
    mtype: u32,
    prtype: u32,
    len: u32,
    mbminlen: u32,
    mbmaxlen: u32,
) -> usize {
    match mtype as usize {
        DATA_SYS | DATA_CHAR | DATA_FIXBINARY | DATA_INT | DATA_FLOAT
        | DATA_DOUBLE => len as usize,
        DATA_CLIENT
            if (prtype as usize & DATA_BINARY_TYPE) != 0
                || mbminlen == mbmaxlen =>
        {
            len as usize
        }
        _ => 0,
    }
}

/// `dtype_get_min_size_low`.
pub fn dtype_get_min_size_low(
    mtype: u32,
    prtype: u32,
    len: u32,
    mbminlen: u32,
    mbmaxlen: u32,
) -> usize {
    match mtype as usize {
        DATA_SYS | DATA_CHAR | DATA_FIXBINARY | DATA_INT | DATA_FLOAT
        | DATA_DOUBLE => len as usize,
        DATA_CLIENT => {
            if (prtype as usize & DATA_BINARY_TYPE) != 0
                || mbminlen == mbmaxlen
                || mbmaxlen == 0
            {
                len as usize
            } else {
                len as usize * mbminlen as usize / mbmaxlen as usize
            }
        }
        _ => 0,
    }
}

/// `dtype_get_max_size_low`: `ULINT_MAX` for BLOBs.
pub fn dtype_get_max_size_low(mtype: u32, len: u32) -> usize {
    match mtype as usize {
        DATA_BLOB => usize::MAX,
        _ => len as usize,
    }
}

/// `dtype_is_string_type`.
pub fn dtype_is_string_type(mtype: u32) -> bool {
    let m = mtype as usize;
    m <= DATA_BLOB || m == DATA_CLIENT || m == DATA_VARCLIENT
}

/// `dtype_is_binary_string_type`: FIXBINARY, BINARY or a binary BLOB.
pub fn dtype_is_binary_string_type(mtype: u32, prtype: u32) -> bool {
    match mtype as usize {
        DATA_FIXBINARY | DATA_BINARY => true,
        DATA_BLOB => prtype as usize & DATA_BINARY_TYPE != 0,
        _ => false,
    }
}

/// `dtype_is_non_binary_string_type`.
pub fn dtype_is_non_binary_string_type(mtype: u32, prtype: u32) -> bool {
    dtype_is_string_type(mtype) && !dtype_is_binary_string_type(mtype, prtype)
}

/// `dtype_get_mblen` as the embedded build computes it: the charset
/// lookup (`ib_ucode_get_charset`) returns NULL, so both are 0.
pub fn dtype_get_mblen(_mtype: u32, _prtype: u32) -> (u32, u32) {
    (0, 0)
}

// ---------------------------------------------------------------------------
// Columns and fields.

/// `dict_col_t`: a table column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DictCol {
    /// `mtype`: main data type.
    pub mtype: u32,
    /// `prtype`: precise type (`DATA_NOT_NULL`, `DATA_UNSIGNED`, ...).
    pub prtype: u32,
    /// `len`: length, or the maximum length for variable-length types.
    pub len: u32,
    /// `mbminlen`.
    pub mbminlen: u32,
    /// `mbmaxlen`.
    pub mbmaxlen: u32,
    /// `ind`: table column position, from 0.
    pub ind: usize,
    /// `ord_part`: the column is an ordering field of some index.
    pub ord_part: bool,
}

impl DictCol {
    /// `dict_col_get_fixed_size`.
    pub fn fixed_size(&self, _comp: bool) -> usize {
        dtype_get_fixed_size_low(
            self.mtype,
            self.prtype,
            self.len,
            self.mbminlen,
            self.mbmaxlen,
        )
    }

    /// `dict_col_get_min_size`.
    pub fn min_size(&self) -> usize {
        dtype_get_min_size_low(
            self.mtype,
            self.prtype,
            self.len,
            self.mbminlen,
            self.mbmaxlen,
        )
    }

    /// `dict_col_get_max_size`.
    pub fn max_size(&self) -> usize {
        dtype_get_max_size_low(self.mtype, self.len)
    }

    /// `dict_col_get_sql_null_size`: the REDUNDANT SQL NULL size (the
    /// fixed size).
    pub fn sql_null_size(&self, comp: bool) -> usize {
        self.fixed_size(comp)
    }

    /// Whether the column is declared NOT NULL.
    pub fn is_not_null(&self) -> bool {
        self.prtype as usize & DATA_NOT_NULL != 0
    }

    /// `dict_col_get_no`.
    pub fn no(&self) -> usize {
        self.ind
    }
}

/// `dict_field_t`: a field of an index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictField {
    /// `col->ind`: the table column of the field (`None` in a prototype
    /// index before `dict_index_find_cols`).
    pub col_no: Option<usize>,
    /// A copy of the column (`field->col`). `ord_part` is the value when
    /// the index was built; use the table's column for the current value.
    pub col: Option<DictCol>,
    /// `name`: the column name.
    pub name: DictName,
    /// `prefix_len`: 0 or the column prefix length in bytes.
    pub prefix_len: usize,
    /// `fixed_len`: 0 or the fixed length of the column if smaller than
    /// `DICT_MAX_INDEX_COL_LEN`.
    pub fixed_len: usize,
}

impl DictField {
    /// The column of the field. Panics on a prototype field whose column
    /// is not resolved yet.
    pub fn col(&self) -> &DictCol {
        self.col.as_ref().expect("field column resolved")
    }
}

// ---------------------------------------------------------------------------
// Indexes.

/// `dict_index_t`.
#[derive(Clone, Debug)]
pub struct DictIndex {
    /// `id`.
    pub id: u64,
    /// The id before the first TRUNCATE in this run of the engine, or 0
    /// without one. See [`Self::first_id`].
    pub(crate) id_before_truncate: u64,
    /// `name`.
    pub name: DictName,
    /// `table_name`.
    pub table_name: DictName,
    /// The id of the table (`table->id`; the C index has a pointer).
    pub table_id: u64,
    /// `space`: where the tree is placed.
    pub space: SpaceId,
    /// `page`: the root page number (`FIL_NULL` if freed).
    pub page: PageNo,
    /// `type`: `DICT_CLUSTERED | DICT_UNIQUE | DICT_UNIVERSAL | DICT_IBUF`.
    pub type_: u32,
    /// `trx_id_offset`: the offset of `DB_TRX_ID` in a clustered index
    /// record if the preceding fields have a fixed size, else 0.
    pub trx_id_offset: usize,
    /// `n_user_defined_cols`.
    pub n_user_defined_cols: usize,
    /// `n_uniq`: number of fields that identify an entry uniquely.
    pub n_uniq: usize,
    /// `n_def`: number of fields defined so far.
    pub n_def: usize,
    /// `n_fields`: number of fields in the index.
    pub n_fields: usize,
    /// `n_nullable`.
    pub n_nullable: usize,
    /// `cached`: the internal representation in the cache.
    pub cached: bool,
    /// `to_be_dropped`: a DROP INDEX that isn't committed yet, or whose
    /// index is still in the cache, has dropped the index. Only purge and the
    /// rollback of older changes still use it.
    pub to_be_dropped: bool,
    /// `dict_table_is_comp(index->table)`.
    pub comp: bool,
    /// `fields`.
    pub fields: Vec<DictField>,
    /// `trx_id`: the transaction that created the index, 0 if the index
    /// existed at startup.
    pub trx_id: u64,
    /// `stat_n_diff_key_vals` (`n_unique + 1` values).
    pub stat_n_diff_key_vals: Vec<i64>,
    /// `stat_index_size`.
    pub stat_index_size: usize,
    /// `stat_n_leaf_pages`.
    pub stat_n_leaf_pages: usize,
}

impl DictIndex {
    /// An id that stays the same when the table is truncated, as the pointer
    /// to the index does in 1.0.6.
    pub(crate) fn first_id(&self) -> u64 {
        match self.id_before_truncate {
            0 => self.id,
            id => id,
        }
    }

    /// Whether `other`, an index of another version of the same table, has the
    /// same name and definition.
    pub(crate) fn is_defined_as(&self, other: &DictIndex) -> bool {
        let fields = |i: &DictIndex| -> Vec<_> {
            i.fields.iter().map(|f| (f.name.clone(), f.prefix_len)).collect()
        };
        self.name == other.name
            && self.type_ == other.type_
            && fields(self) == fields(other)
    }

    /// `dict_mem_index_create`: a prototype index with room for `n_fields`
    /// user fields. `page` is 0, as in the zero-filled C object.
    pub fn new_proto(
        table_name: impl Into<DictName>,
        name: impl Into<DictName>,
        space: SpaceId,
        type_: u32,
        n_fields: usize,
    ) -> Self {
        DictIndex {
            id: 0,
            id_before_truncate: 0,
            name: name.into(),
            table_name: table_name.into(),
            table_id: 0,
            space,
            page: 0,
            type_,
            trx_id_offset: 0,
            n_user_defined_cols: 0,
            n_uniq: 0,
            n_def: 0,
            n_fields,
            n_nullable: 0,
            cached: false,
            to_be_dropped: false,
            comp: false,
            fields: Vec::with_capacity(n_fields),
            trx_id: 0,
            stat_n_diff_key_vals: Vec::new(),
            stat_index_size: 0,
            stat_n_leaf_pages: 0,
        }
    }

    /// `dict_mem_index_add_field`: appends a field by column name.
    pub fn add_field(&mut self, name: impl Into<DictName>, prefix_len: usize) {
        self.n_def += 1;
        self.fields.push(DictField {
            col_no: None,
            col: None,
            name: name.into(),
            prefix_len,
            fixed_len: 0,
        });
    }

    /// `dict_index_add_col`: appends a field for column `col` of `table`.
    fn add_col(
        &mut self,
        table: &DictTable,
        col: &DictCol,
        prefix_len: usize,
    ) {
        let name = table.col_name(col.ind).clone();
        self.add_field(name, prefix_len);
        let comp = table.is_comp();
        let mut fixed_len = col.fixed_size(comp);
        if prefix_len != 0 && fixed_len > prefix_len {
            fixed_len = prefix_len;
        }
        // Long fixed-length fields that need external storage are treated
        // as variable-length fields, so that the extern flag can be
        // embedded in the length word.
        if fixed_len > DICT_MAX_INDEX_COL_LEN {
            fixed_len = 0;
        }
        let field = self.fields.last_mut().expect("just added");
        field.col_no = Some(col.ind);
        field.col = Some(*col);
        field.fixed_len = fixed_len;
        if !col.is_not_null() {
            self.n_nullable += 1;
        }
    }

    /// `dict_index_is_clust`.
    pub fn is_clust(&self) -> bool {
        self.type_ & DICT_CLUSTERED != 0
    }

    /// `dict_index_is_unique`.
    pub fn is_unique(&self) -> bool {
        self.type_ & DICT_UNIQUE != 0
    }

    /// `dict_index_is_ibuf`.
    pub fn is_ibuf(&self) -> bool {
        self.type_ & DICT_IBUF != 0
    }

    /// `type & DICT_UNIVERSAL`.
    pub fn is_universal(&self) -> bool {
        self.type_ & DICT_UNIVERSAL != 0
    }

    /// `dict_index_get_n_fields`.
    pub fn n_fields(&self) -> usize {
        self.n_fields
    }

    /// `dict_index_get_n_unique`.
    pub fn n_unique(&self) -> usize {
        self.n_uniq
    }

    /// `dict_index_get_n_unique_in_tree`.
    pub fn n_unique_in_tree(&self) -> usize {
        if self.is_clust() { self.n_uniq } else { self.n_fields }
    }

    /// `dict_index_get_n_ordering_defined_by_user`.
    pub fn n_ordering_defined_by_user(&self) -> usize {
        self.n_user_defined_cols
    }

    /// `dict_index_get_nth_field`.
    pub fn field(&self, n: usize) -> &DictField {
        &self.fields[n]
    }

    /// `dict_index_get_nth_col`.
    pub fn nth_col(&self, n: usize) -> &DictCol {
        self.fields[n].col()
    }

    /// `dict_index_get_nth_col_no`.
    pub fn nth_col_no(&self, n: usize) -> usize {
        self.fields[n].col().ind
    }

    /// `dict_index_get_nth_col_pos`: the position of table column `n` in
    /// the index (a whole-column field), if any.
    pub fn nth_col_pos(&self, n: usize) -> Option<usize> {
        self.fields.iter().position(|f| {
            f.col.as_ref().is_some_and(|c| c.ind == n) && f.prefix_len == 0
        })
    }

    /// `dict_index_contains_col_or_prefix`.
    pub fn contains_col_or_prefix(&self, n: usize) -> bool {
        self.is_clust()
            || self
                .fields
                .iter()
                .any(|f| f.col.as_ref().is_some_and(|c| c.ind == n))
    }

    /// `dict_index_get_nth_field_pos`: the position in `self` of a field
    /// from which field `n` of `index2` can be built.
    pub fn nth_field_pos(
        &self,
        index2: &DictIndex,
        n: usize,
    ) -> Option<usize> {
        let f2 = &index2.fields[n];
        self.fields.iter().position(|f| {
            f.col_no == f2.col_no
                && (f.prefix_len == 0
                    || (f.prefix_len >= f2.prefix_len && f2.prefix_len != 0))
        })
    }

    /// `dict_index_get_sys_col_pos`: the position of a system column
    /// (`DATA_ROW_ID`, `DATA_TRX_ID`, `DATA_ROLL_PTR`) in the index.
    pub fn sys_col_pos(&self, table: &DictTable, ty: usize) -> Option<usize> {
        self.nth_col_pos(table.sys_col_no(ty))
    }

    /// `dict_index_calc_min_rec_len`: the minimum record length.
    pub fn calc_min_rec_len(&self) -> usize {
        let n_fields = self.n_fields;
        if self.comp {
            let mut sum = REC_N_NEW_EXTRA_BYTES;
            let mut nullable = 0usize;
            for f in &self.fields[..n_fields] {
                let col = f.col();
                let size = col.fixed_size(true);
                sum += size;
                if size == 0 {
                    sum += if col.len > 255 { 2 } else { 1 };
                }
                if !col.is_not_null() {
                    nullable += 1;
                }
            }
            return sum + nullable.div_ceil(8);
        }
        let mut sum: usize =
            self.fields[..n_fields].iter().map(|f| f.col().min_size()).sum();
        sum += if sum > 127 { 2 * n_fields } else { n_fields };
        sum + REC_N_OLD_EXTRA_BYTES
    }
}

// ---------------------------------------------------------------------------
// Foreign keys.

/// `dict_foreign_t`: a foreign key constraint. The cache links it to the
/// tables by name; the indexes are found by name in those tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictForeign {
    /// `id`: the constraint id (`db/name` for constraints >= 4.0.18).
    pub id: DictName,
    /// `n_fields`.
    pub n_fields: usize,
    /// `type`: `DICT_FOREIGN_ON_*` flags.
    pub type_: u32,
    /// `foreign_table_name`.
    pub foreign_table_name: DictName,
    /// `foreign_col_names`.
    pub foreign_col_names: Vec<DictName>,
    /// `referenced_table_name`.
    pub referenced_table_name: DictName,
    /// `referenced_col_names`.
    pub referenced_col_names: Vec<DictName>,
    /// The name of `foreign_index`, when the foreign table is cached.
    pub foreign_index: Option<DictName>,
    /// The name of `referenced_index`, when the referenced table is
    /// cached.
    pub referenced_index: Option<DictName>,
}

// ---------------------------------------------------------------------------
// Tables.

/// Table statistics (`stat_*` fields of `dict_table_t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableStats {
    /// `stat_initialized`.
    pub initialized: bool,
    /// `stat_n_rows`.
    pub n_rows: i64,
    /// `stat_clustered_index_size`.
    pub clustered_index_size: usize,
    /// `stat_sum_of_other_index_sizes`.
    pub sum_of_other_index_sizes: usize,
    /// `stat_modified_counter`.
    pub modified_counter: usize,
}

/// The parts of `dict_table_t` that change in place while users hold the
/// table, shared by every snapshot of one table.
#[derive(Debug, Default)]
pub struct TableShared {
    /// `n_handles_opened`.
    n_handles_opened: AtomicUsize,
    /// `n_foreign_key_checks_running`.
    n_foreign_key_checks_running: AtomicUsize,
    /// The statistics.
    stats: Mutex<TableStats>,
    /// See [`Self::truncate_lsn`].
    truncate_lsn: AtomicU64,
    /// See [`Self::truncated_id`]. Shared by all versions of the table.
    truncated_id: Arc<AtomicU64>,
    /// See [`Self::ddl_trx`].
    ddl_trx: AtomicU64,
    /// See [`Self::index_dropped`].
    index_dropped: Flag,
    /// See [`Self::is_gone`].
    gone: AtomicBool,
}

impl TableShared {
    /// `n_handles_opened`.
    pub fn n_handles_opened(&self) -> usize {
        self.n_handles_opened.load(Ordering::Acquire)
    }

    pub(crate) fn inc_handles(&self) {
        self.n_handles_opened.fetch_add(1, Ordering::AcqRel);
    }

    /// Decrements the open handle count; `ut_a(n_handles_opened > 0)`.
    pub(crate) fn dec_handles(&self) {
        let prev = self.n_handles_opened.fetch_sub(1, Ordering::AcqRel);
        assert!(prev > 0, "n_handles_opened underflow");
    }

    /// The LSN after the last TRUNCATE in this run of the engine, which made
    /// this version of the table: the rows of before are gone, so the table
    /// cannot be read as of an earlier LSN.
    pub(crate) fn truncate_lsn(&self) -> u64 {
        self.truncate_lsn.load(Ordering::Acquire)
    }

    /// The id that the last TRUNCATE in this run of the engine gave the
    /// table, if there was one, also after this version of it.
    pub(crate) fn truncated_id(&self) -> Option<u64> {
        Some(self.truncated_id.load(Ordering::Acquire)).filter(|id| *id != 0)
    }

    /// A TRUNCATE that ended at `lsn` has made the version `new` of the table,
    /// with this id. `number`: `TrxSys::changes`.
    pub(crate) fn set_truncated(
        &self,
        new: &TableShared,
        id: u64,
        lsn: u64,
        number: &Changes,
    ) {
        new.truncate_lsn.store(lsn, Ordering::Release);
        self.truncated_id.store(id, Ordering::Release);
        number.raise();
    }

    /// What the version of the table after a TRUNCATE begins with. It counts
    /// its own handles, because the trees of this one are freed when nobody
    /// has it open any more.
    pub(crate) fn truncated(&self) -> TableShared {
        let truncated_id = self.truncated_id.clone();
        TableShared { truncated_id, ..Default::default() }
    }

    /// Whether `other` is this table, before or after a TRUNCATE.
    pub(crate) fn is_same_table(&self, other: &TableShared) -> bool {
        Arc::ptr_eq(&self.truncated_id, &other.truncated_id)
    }

    /// The last transaction that created or renamed the table, or 0. Until
    /// it ends, the table is hidden from the others.
    pub(crate) fn ddl_trx(&self) -> u64 {
        self.ddl_trx.load(Ordering::Acquire)
    }

    pub(crate) fn set_ddl_trx(&self, trx_id: u64) {
        self.ddl_trx.store(trx_id, Ordering::Release);
    }

    /// Forgets `trx_id` of [`Self::ddl_trx`], which has ended.
    pub(crate) fn forget_ddl_trx(&self, trx_id: u64) {
        let (now, never) = (Ordering::AcqRel, Ordering::Relaxed);
        self.ddl_trx.compare_exchange(trx_id, 0, now, never).ok();
    }

    /// Whether `DictSys::table_get_on_id_in_cache` doesn't find the table, or
    /// finds it dropped. [`DictSys`](super::dict0dict::DictSys) notes that with
    /// each such change, under the same lock. So whoever has a table open needs
    /// no look into the cache as long as this is `false`. If it is `true`, the
    /// table may have come back with another [`TableShared`].
    pub(crate) fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }

    pub(super) fn set_gone(&self, gone: bool) {
        self.gone.store(gone, Ordering::Release);
    }

    /// Whether an index of the table was dropped, so that a cursor has to
    /// check that its own is still there.
    pub(crate) fn index_dropped(&self) -> bool {
        self.index_dropped.get()
    }

    pub(crate) fn set_index_dropped(&self, number: &Changes) {
        self.index_dropped.set(number);
    }

    /// `n_foreign_key_checks_running`.
    pub fn n_foreign_key_checks_running(&self) -> usize {
        self.n_foreign_key_checks_running.load(Ordering::Acquire)
    }

    /// Increments `n_foreign_key_checks_running`.
    pub fn inc_foreign_key_checks(&self) {
        self.n_foreign_key_checks_running.fetch_add(1, Ordering::AcqRel);
    }

    /// Decrements `n_foreign_key_checks_running`.
    pub fn dec_foreign_key_checks(&self) {
        let prev =
            self.n_foreign_key_checks_running.fetch_sub(1, Ordering::AcqRel);
        assert!(prev > 0, "n_foreign_key_checks_running underflow");
    }

    /// The statistics.
    pub fn stats(&self) -> TableStats {
        *self.stats.lock()
    }

    /// Replaces the statistics.
    pub fn set_stats(&self, stats: TableStats) {
        *self.stats.lock() = stats;
    }
}

/// An open handle of a table, until it is dropped.
pub(crate) struct OpenHandle(pub(crate) Arc<TableShared>);

impl OpenHandle {
    pub(crate) fn new(table: Arc<TableShared>) -> Self {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(WAIT_OVERLOOKED) {
            return OpenHandle(table);
        }
        table.inc_handles();
        OpenHandle(table)
    }
}

impl Drop for OpenHandle {
    fn drop(&mut self) {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(WAIT_OVERLOOKED) {
            return;
        }
        self.0.dec_handles();
    }
}

/// `dict_table_t`.
#[derive(Clone, Debug)]
pub struct DictTable {
    /// `id`.
    pub id: u64,
    /// `name`: `db/table`.
    pub name: DictName,
    /// `dir_path_of_temp_table`.
    pub dir_path_of_temp_table: Option<String>,
    /// `space`: the space of the clustered index.
    pub space: SpaceId,
    /// `flags`: `DICT_TF_*` and (shifted) `DICT_TF2_*`.
    pub flags: u32,
    /// `ibd_file_missing`.
    pub ibd_file_missing: bool,
    /// `tablespace_discarded`.
    pub tablespace_discarded: bool,
    /// `cached`.
    pub cached: bool,
    /// Whether a DROP TABLE has removed the table, so that nobody finds it by
    /// its name. It stays in the cache under its id until the drop is
    /// committed, for purge and rollback. Not in 1.0.6.
    pub dropped: bool,
    /// `n_cols`: number of columns, the system columns included.
    pub n_cols: usize,
    /// `cols` (`n_def` of them are defined).
    pub cols: Vec<DictCol>,
    /// `col_names`, one per defined column.
    pub col_names: Vec<DictName>,
    /// `indexes`: the clustered index first.
    pub indexes: Vec<Arc<DictIndex>>,
    /// `foreign_list`: ids of the constraints of this table.
    pub foreign_list: Vec<DictName>,
    /// `referenced_list`: ids of the constraints referring to this table.
    pub referenced_list: Vec<DictName>,
    /// `big_rows`: the maximum row length exceeds `BIG_ROW_SIZE`.
    pub big_rows: bool,
    /// Counters shared by all snapshots of the table.
    pub shared: Arc<TableShared>,
}

impl DictTable {
    /// The flags of the tablespace of a table like this one.
    pub(crate) fn space_flags(&self) -> u32 {
        match self.flags & !(!0u32 << DICT_TF_BITS) {
            DICT_TF_COMPACT => 0,
            flags => flags,
        }
    }

    /// `dict_mem_table_create`: `n_cols` is the number of user columns;
    /// room for the system columns is reserved. Panics if `flags` has
    /// bits beyond `DICT_TF2_BITS` (`ut_a`).
    pub fn new(
        name: impl Into<DictName>,
        space: SpaceId,
        n_cols: usize,
        flags: u32,
    ) -> Self {
        assert!(flags & (!0u32 << DICT_TF2_BITS) == 0, "bad table flags");
        DictTable {
            id: 0,
            name: name.into(),
            dir_path_of_temp_table: None,
            space,
            flags,
            ibd_file_missing: false,
            tablespace_discarded: false,
            cached: false,
            dropped: false,
            n_cols: n_cols + DATA_N_SYS_COLS,
            cols: Vec::with_capacity(n_cols + DATA_N_SYS_COLS),
            col_names: Vec::with_capacity(n_cols + DATA_N_SYS_COLS),
            indexes: Vec::new(),
            foreign_list: Vec::new(),
            referenced_list: Vec::new(),
            big_rows: false,
            shared: Arc::new(TableShared::default()),
        }
    }

    /// `n_def`: the number of columns defined so far.
    pub fn n_def(&self) -> usize {
        self.cols.len()
    }

    /// `dict_mem_table_add_col`. Panics if all `n_cols` columns are
    /// already defined.
    pub fn add_col(
        &mut self,
        name: impl Into<DictName>,
        mtype: u32,
        prtype: u32,
        len: u32,
    ) {
        assert!(self.cols.len() < self.n_cols, "too many columns");
        let (mbminlen, mbmaxlen) = dtype_get_mblen(mtype, prtype);
        let ind = self.cols.len();
        self.cols.push(DictCol {
            mtype,
            prtype,
            len,
            mbminlen,
            mbmaxlen,
            ind,
            ord_part: false,
        });
        self.col_names.push(name.into());
    }

    /// `dict_table_add_system_columns`: `DB_ROW_ID`, `DB_TRX_ID` and
    /// `DB_ROLL_PTR`, in that order, as the last columns.
    pub fn add_system_columns(&mut self) {
        debug_assert_eq!(self.n_def(), self.n_cols - DATA_N_SYS_COLS);
        debug_assert!(!self.cached);
        const _: () = assert!(
            DATA_ROW_ID == 0
                && DATA_TRX_ID == 1
                && DATA_ROLL_PTR == 2
                && DATA_N_SYS_COLS == 3
        );
        let sys = [
            ("DB_ROW_ID", DATA_ROW_ID, DATA_ROW_ID_LEN),
            ("DB_TRX_ID", DATA_TRX_ID, DATA_TRX_ID_LEN),
            ("DB_ROLL_PTR", DATA_ROLL_PTR, DATA_ROLL_PTR_LEN),
        ];
        for (name, ty, len) in sys {
            self.add_col(
                name,
                DATA_SYS as u32,
                (ty | DATA_NOT_NULL) as u32,
                len as u32,
            );
        }
    }

    /// `dict_table_get_n_user_cols`.
    pub fn n_user_cols(&self) -> usize {
        self.n_cols - DATA_N_SYS_COLS
    }

    /// `dict_table_get_n_cols`.
    pub fn n_cols(&self) -> usize {
        self.n_cols
    }

    /// `dict_table_get_nth_col`.
    pub fn col(&self, n: usize) -> &DictCol {
        &self.cols[n]
    }

    /// `dict_table_get_col_name`.
    pub fn col_name(&self, n: usize) -> &DictName {
        &self.col_names[n]
    }

    /// `dict_table_get_col_no`: the first column called `name`.
    pub fn col_no(&self, name: &[u8]) -> Option<usize> {
        self.col_names.iter().position(|n| n.as_bytes() == name)
    }

    /// `dict_table_get_sys_col_no`: the column number of system column
    /// `ty` (`DATA_ROW_ID` ...).
    pub fn sys_col_no(&self, ty: usize) -> usize {
        self.n_cols - DATA_N_SYS_COLS + ty
    }

    /// `dict_table_get_sys_col`.
    pub fn sys_col(&self, ty: usize) -> &DictCol {
        &self.cols[self.sys_col_no(ty)]
    }

    /// `dict_table_is_comp`.
    pub fn is_comp(&self) -> bool {
        self.flags & DICT_TF_COMPACT != 0
    }

    /// `dict_table_get_format`.
    pub fn format(&self) -> u32 {
        (self.flags & DICT_TF_FORMAT_MASK) >> DICT_TF_FORMAT_SHIFT
    }

    /// `dict_table_zip_size`: the compressed page size, 0 if uncompressed.
    pub fn zip_size(&self) -> usize {
        let ssize = (self.flags & DICT_TF_ZSSIZE_MASK) >> DICT_TF_ZSSIZE_SHIFT;
        if ssize == 0 { 0 } else { 512 << ssize }
    }

    /// `dict_table_get_first_index`: the clustered index.
    pub fn first_index(&self) -> Option<&Arc<DictIndex>> {
        self.indexes.first()
    }

    /// `dict_table_get_index_on_name` (`strcmp`), without dropped indexes.
    pub fn index_on_name(&self, name: &[u8]) -> Option<&Arc<DictIndex>> {
        self.indexes
            .iter()
            .find(|i| i.name.as_bytes() == name && !i.to_be_dropped)
    }

    /// `dict_index_get_on_id_low`.
    pub fn index_on_id(&self, id: u64) -> Option<&Arc<DictIndex>> {
        self.indexes.iter().find(|i| i.id == id)
    }

    /// `dict_table_get_index_by_max_id`-like lookup:
    /// `dict_table_get_index_on_name_and_min_id`, the index called `name`
    /// with the smallest id.
    pub fn index_on_name_and_min_id(
        &self,
        name: &[u8],
    ) -> Option<&Arc<DictIndex>> {
        self.indexes
            .iter()
            .filter(|i| i.name.as_bytes() == name)
            .min_by_key(|i| i.id)
    }

    /// `dict_table_get_nth_col_pos`: the position of column `n` in the
    /// clustered index.
    pub fn nth_col_pos(&self, n: usize) -> Option<usize> {
        self.first_index()?.nth_col_pos(n)
    }

    /// `dict_table_col_in_clustered_key`.
    pub fn col_in_clustered_key(&self, n: usize) -> bool {
        let Some(index) = self.first_index() else { return false };
        index.fields[..index.n_unique()].iter().any(|f| f.col_no == Some(n))
    }

    /// `dict_table_is_referenced_by_foreign_key`.
    pub fn is_referenced_by_foreign_key(&self) -> bool {
        !self.referenced_list.is_empty()
    }

    /// The `BIG_ROW_SIZE` rule of `dict_table_add_to_cache`.
    pub(crate) fn compute_big_rows(&self) -> bool {
        const BIG_ROW_SIZE: usize = 1024;
        let mut row_len = 0usize;
        for col in &self.cols {
            let col_len = col.max_size();
            row_len = row_len.saturating_add(col_len);
            if row_len >= BIG_ROW_SIZE || col_len >= BIG_ROW_SIZE {
                row_len = BIG_ROW_SIZE;
                break;
            }
        }
        row_len >= BIG_ROW_SIZE
    }

    /// `dict_index_find_cols`: resolves the field columns of a prototype
    /// index by name. Fails with `Corruption` if a column is missing.
    pub fn index_find_cols(&self, index: &mut DictIndex) -> DictResult<()> {
        for f in &mut index.fields {
            let Some(j) = self.col_no(f.name.as_bytes()) else {
                return Err(DictErr::Corruption);
            };
            f.col_no = Some(j);
            f.col = Some(self.cols[j]);
        }
        Ok(())
    }

    /// `dict_index_build_internal_clust` or `_non_clust` for a prototype
    /// whose columns are resolved.
    pub fn index_build_internal(&self, index: &DictIndex) -> DictIndex {
        if index.is_clust() {
            self.index_build_internal_clust(index)
        } else {
            self.index_build_internal_non_clust(index)
        }
    }

    /// `dict_index_build_internal_clust`: the user fields, then
    /// `DB_ROW_ID` (non-unique only), `DB_TRX_ID`, `DB_ROLL_PTR`, then the
    /// remaining whole user columns in table order.
    fn index_build_internal_clust(&self, index: &DictIndex) -> DictIndex {
        debug_assert!(index.is_clust());
        let mut new = DictIndex::new_proto(
            self.name.clone(),
            index.name.clone(),
            self.space,
            index.type_,
            index.n_fields + self.n_cols,
        );
        new.comp = self.is_comp();
        new.n_user_defined_cols = index.n_fields;
        new.id = index.id;
        for f in &index.fields[..index.n_fields] {
            new.add_col(self, f.col(), f.prefix_len);
        }
        new.n_uniq = if index.is_universal() {
            REC_MAX_N_FIELDS
        } else if index.is_unique() {
            new.n_def
        } else {
            1 + new.n_def
        };
        new.trx_id_offset = 0;
        if !index.is_ibuf() {
            let mut trx_id_pos = new.n_def;
            if !index.is_unique() {
                let col = *self.sys_col(DATA_ROW_ID);
                new.add_col(self, &col, 0);
                trx_id_pos += 1;
            }
            let trx = *self.sys_col(DATA_TRX_ID);
            new.add_col(self, &trx, 0);
            let roll = *self.sys_col(DATA_ROLL_PTR);
            new.add_col(self, &roll, 0);
            for i in 0..trx_id_pos {
                let fixed = new.fields[i].col().fixed_size(new.comp);
                if fixed == 0 || new.fields[i].prefix_len > 0 {
                    new.trx_id_offset = 0;
                    break;
                }
                new.trx_id_offset += fixed;
            }
        }
        let mut indexed = vec![false; self.n_cols];
        for f in &new.fields {
            if f.prefix_len == 0 {
                indexed[f.col().ind] = true;
            }
        }
        for i in 0..self.n_cols - DATA_N_SYS_COLS {
            let col = self.cols[i];
            debug_assert!(col.mtype as usize != DATA_SYS);
            if !indexed[col.ind] {
                new.add_col(self, &col, 0);
            }
        }
        new.cached = true;
        new
    }

    /// `dict_index_build_internal_non_clust`: the user fields, then the
    /// fields of the clustered key not yet contained.
    fn index_build_internal_non_clust(&self, index: &DictIndex) -> DictIndex {
        debug_assert!(!index.is_clust());
        let clust = self.first_index().expect("clustered index first");
        debug_assert!(clust.is_clust() && !clust.is_universal());
        let mut new = DictIndex::new_proto(
            self.name.clone(),
            index.name.clone(),
            index.space,
            index.type_,
            index.n_fields + 1 + clust.n_uniq,
        );
        new.comp = self.is_comp();
        new.n_user_defined_cols = index.n_fields;
        new.id = index.id;
        for f in &index.fields[..index.n_fields] {
            new.add_col(self, f.col(), f.prefix_len);
        }
        let mut indexed = vec![false; self.n_cols];
        for f in &new.fields {
            if f.prefix_len == 0 {
                indexed[f.col().ind] = true;
            }
        }
        for f in &clust.fields[..clust.n_uniq] {
            if !indexed[f.col().ind] {
                new.add_col(self, &self.cols[f.col().ind], f.prefix_len);
            }
        }
        new.n_uniq =
            if index.is_unique() { index.n_fields } else { new.n_def };
        new.n_fields = new.n_def;
        new.cached = true;
        new
    }

    /// `dict_index_too_big_for_tree`: whether a record of `new_index`
    /// might not fit in half a page (on a compressed page smaller than
    /// `UNIV_PAGE_SIZE`: two records in the modification log of an empty
    /// page), or a node pointer record in a non-leaf page. An index with
    /// [`DICT_PREFIX_PAGES`] has lower limits.
    pub fn index_too_big_for_tree(&self, new_index: &DictIndex) -> bool {
        let comp = self.is_comp();
        let zip_size = self.zip_size();
        let (page_rec_max, page_ptr_max, header) = if zip_size != 0
            && zip_size < UNIV_PAGE_SIZE
        {
            // The size of an empty compressed page minus a byte for
            // the heap number in the modification log (wraps as the
            // ulint of 1.0.6 if the page cannot hold anything); node
            // pointers get half. A record has a 2-byte dense directory
            // entry but no header.
            let rec_max = page_zip_empty_size(new_index.n_fields, zip_size)
                .wrapping_sub(1);
            (rec_max, rec_max / 2, 2)
        } else {
            let rec_max = page_free_space_of_empty(comp) / 2;
            let header = if comp {
                REC_N_NEW_EXTRA_BYTES
            } else {
                REC_N_OLD_EXTRA_BYTES
            };
            if new_index.type_ & DICT_PREFIX_PAGES != 0 {
                // These sizes themselves are allowed.
                (PREFIX_MAX_REC_SIZE + 1, PREFIX_MAX_NODE_PTR_SIZE + 1, header)
            } else {
                (rec_max, rec_max, header)
            }
        };
        let mut rec_max_size = if comp {
            header + new_index.n_nullable.div_ceil(8)
        } else {
            header + 2 * new_index.n_fields
        };
        for i in 0..new_index.n_fields {
            let field = &new_index.fields[i];
            let col = field.col();
            let mut field_max_size = col.fixed_size(comp);
            if field_max_size == 0 {
                field_max_size = col.max_size();
                let mut field_ext_max_size =
                    if field_max_size < 256 { 1 } else { 2 };
                if field.prefix_len != 0 {
                    if field.prefix_len < field_max_size {
                        field_max_size = field.prefix_len;
                    }
                } else if field_max_size > BTR_EXTERN_FIELD_REF_SIZE * 2
                    && new_index.is_clust()
                {
                    field_max_size = BTR_EXTERN_FIELD_REF_SIZE * 2;
                    field_ext_max_size = 1;
                }
                if comp {
                    rec_max_size += field_ext_max_size;
                }
            }
            rec_max_size = rec_max_size.saturating_add(field_max_size);
            if rec_max_size >= page_rec_max {
                return true;
            }
            if i + 1 == new_index.n_unique_in_tree()
                && rec_max_size + REC_NODE_PTR_SIZE >= page_ptr_max
            {
                return true;
            }
        }
        false
    }

    /// Whether an index of this table with the type bits `type_` can have
    /// pages in the prefix format ([`DICT_PREFIX_PAGES`]). The tables of the
    /// dictionary can't, because they are REDUNDANT.
    pub fn can_have_prefix_pages(&self, type_: u32) -> bool {
        type_ & DICT_NORMALIZED != 0
            && type_ & (DICT_UNIVERSAL | DICT_IBUF) == 0
            && self.is_comp()
            && self.zip_size() == 0
    }

    /// `dict_index_add_to_cache` on this table value: resolves the columns
    /// of the prototype `index`, builds the internal representation,
    /// checks the record size if `strict`, flags the ordering columns and
    /// appends the index with root `page_no`. Returns the cached index.
    ///
    /// Errors: `Corruption` (unknown column, or a clustered index when the
    /// table already has indexes), `TooBigRecord`, `Unsupported` (an
    /// undo-size check for compressed tables, not supported; or
    /// [`DICT_PREFIX_PAGES`] where it isn't allowed).
    pub fn add_index(
        &mut self,
        mut index: DictIndex,
        page_no: PageNo,
        strict: bool,
    ) -> DictResult<Arc<DictIndex>> {
        debug_assert_eq!(index.n_def, index.n_fields);
        let truncated = index.type_ & DICT_TRUNCATED_PAGES != 0;
        let prefixes = index.type_ & DICT_PREFIX_PAGES != 0;
        if truncated && !prefixes
            || prefixes && !self.can_have_prefix_pages(index.type_)
        {
            return Err(DictErr::Unsupported);
        }
        if index.is_clust() && !self.indexes.is_empty() {
            return Err(DictErr::Corruption);
        }
        if !index.is_clust() && self.indexes.is_empty() {
            return Err(DictErr::Corruption);
        }
        self.index_find_cols(&mut index)?;
        let mut new = self.index_build_internal(&index);
        new.n_fields = new.n_def;
        if strict && self.index_too_big_for_tree(&new) {
            return Err(DictErr::TooBigRecord);
        }
        let n_ord =
            if index.is_universal() { new.n_fields } else { new.n_uniq };
        if self.format() >= DICT_TF_FORMAT_ZIP {
            // dict_index_too_big_for_undo applies to prefix indexes on
            // long variable-length columns of DYNAMIC/COMPRESSED tables.
            for f in &new.fields[..n_ord.min(new.n_fields)] {
                let col = &self.cols[f.col().ind];
                if f.prefix_len != 0
                    && !col.ord_part
                    && col.fixed_size(true) == 0
                    && col.max_size() > BTR_EXTERN_FIELD_REF_SIZE * 2
                {
                    if self.index_too_big_for_undo(&new) {
                        return Err(DictErr::TooBigRecord);
                    }
                    break;
                }
            }
        }
        for f in &new.fields[..n_ord.min(new.n_fields)] {
            let ind = f.col().ind;
            self.cols[ind].ord_part = true;
        }
        // Refresh the field copies of the columns' ord_part.
        for f in &mut new.fields {
            if let Some(c) = &mut f.col {
                c.ord_part = self.cols[c.ind].ord_part;
            }
        }
        new.table_name = self.name.clone();
        new.table_id = self.id;
        new.stat_index_size = 1;
        new.stat_n_leaf_pages = 1;
        new.page = page_no;
        if !new.is_universal() {
            new.stat_n_diff_key_vals = vec![100; new.n_unique() + 1];
        }
        let new = Arc::new(new);
        self.indexes.push(new.clone());
        Ok(new)
    }

    /// `dict_index_too_big_for_undo`.
    fn index_too_big_for_undo(&self, new_index: &DictIndex) -> bool {
        // TRX_UNDO_PAGE_HDR - TRX_UNDO_PAGE_HDR_SIZE is 38 - 18 + ... the
        // fixed part below is the sum of the terms in dict0dict.c:1215.
        const TRX_UNDO_PAGE_HDR: usize = 38;
        const TRX_UNDO_PAGE_HDR_SIZE: usize = 6 + 2 * 6;
        let mut undo_page_len = TRX_UNDO_PAGE_HDR - TRX_UNDO_PAGE_HDR_SIZE
            + 2
            + 1
            + 11
            + 11
            + 1
            + 11
            + 11
            + 10
            + 8
            + 2;
        let clust = self.first_index().map(|i| &**i).unwrap_or(new_index);
        for f in &clust.fields[..clust.n_uniq] {
            undo_page_len = undo_page_len
                .saturating_add(5)
                .saturating_add(f.col().max_size());
        }
        undo_page_len = undo_page_len.saturating_add(2 * (self.n_cols + 1));
        for f in &clust.fields[..clust.n_def] {
            let col = &self.cols[f.col().ind];
            let mut max_size = col.max_size();
            let fixed = col.fixed_size(self.is_comp());
            if fixed != 0 {
                max_size = fixed;
            } else if max_size <= BTR_EXTERN_FIELD_REF_SIZE * 2 {
            } else if !col.ord_part
                && !new_index.fields[..new_index.n_uniq]
                    .iter()
                    .any(|nf| nf.col_no == Some(col.ind))
            {
                max_size = BTR_EXTERN_FIELD_REF_SIZE;
            } else {
                max_size = max_size.min(DICT_MAX_INDEX_COL_LEN)
                    + BTR_EXTERN_FIELD_REF_SIZE;
            }
            undo_page_len =
                undo_page_len.saturating_add(5).saturating_add(max_size);
        }
        undo_page_len >= UNIV_PAGE_SIZE
    }

    /// `dict_index_remove_from_cache` on this table value.
    pub fn remove_index(&mut self, id: u64) -> Option<Arc<DictIndex>> {
        let pos = self.indexes.iter().position(|i| i.id == id)?;
        Some(self.indexes.remove(pos))
    }

    /// Sets `trx_id` of cached index `id`; false if there is none.
    pub fn set_index_trx_id(&mut self, id: u64, trx_id: u64) -> bool {
        match self.indexes.iter_mut().find(|i| i.id == id) {
            Some(i) => {
                Arc::make_mut(i).trx_id = trx_id;
                true
            }
            None => false,
        }
    }

    /// Sets the root page of index `id` (`index->page = ...`).
    pub fn set_index_page(&mut self, id: u64, page: PageNo) -> bool {
        match self.indexes.iter_mut().find(|i| i.id == id) {
            Some(i) => {
                Arc::make_mut(i).page = page;
                true
            }
            None => false,
        }
    }
}

/// The root page value of a freed index tree.
pub const FIL_NULL: PageNo = FILL_NULL;
