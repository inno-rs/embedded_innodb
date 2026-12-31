//! Table and index schema builders: `ib_table_schema_*` and
//! `ib_index_schema_*`.
//!
//! A schema is a pure in-memory definition. Building one does no I/O, so
//! the validation rules of 1.0.6 (names, column lengths, duplicate names,
//! prefix rules) are implemented here in full. Turning a schema into a
//! table (`ib_table_create`) is a method on [`crate::api::Trx`].

use super::{
    ColAttr, ColType, DbErr, Error, GEN_CLUST_INDEX, IB_MAX_COL_NAME_LEN,
    Result, TblFmt,
};
use crate::fil::fil0fil::DDL_FILE_PREFIX;

/// `ib_table_name_check`: a table name is `"db/table"` with exactly one
/// `/`, at least 2 bytes, and no leading or trailing `/`, `./` or `../`.
/// Violations give `DB_DATA_MISMATCH`. So does a name for which
/// [`is_ddl_name`] is true, which 1.0.6 accepts.
pub fn table_name_check(name: &str) -> Result<()> {
    let b = name.as_bytes();
    let bad = b.len() < 2
        || b[0] == b'/'
        || b[b.len() - 1] == b'/'
        || b.starts_with(b"./")
        || b.starts_with(b"../")
        || is_ddl_name(name);
    if bad || b.iter().filter(|c| **c == b'/').count() != 1 {
        return Err(Error::with_context(
            DbErr::DataMismatch,
            format!("invalid table name {name:?}"),
        ));
    }
    Ok(())
}

/// Whether the file of table `name` would look like that of a table which is
/// not committed yet (`#ddl-<space id>`). The start deletes such a file if no
/// table has its space.
pub(crate) fn is_ddl_name(name: &str) -> bool {
    let table = name.rsplit('/').next().unwrap_or(name);
    table.starts_with(DDL_FILE_PREFIX)
}

/// `ib_normalize_table_name`: the last two components of a path-like
/// name, joined with `/` (`"x/test/t1"` and `"test\\t1"` are
/// `"test/t1"`). A name without a separator after its first byte is
/// returned unchanged. 1.0.6 normalizes the names given to
/// `ib_cursor_open_table`, `ib_index_get_id`, `ib_index_schema_create`,
/// `ib_table_schema_visit`, `ib_table_drop` and `ib_table_rename`, but
/// not those of `ib_table_create`, `ib_table_get_id` or
/// `ib_table_truncate`. (On Windows 1.0.6 also lowercases the result.)
pub fn normalize_table_name(name: &str) -> std::borrow::Cow<'_, str> {
    let b = name.as_bytes();
    let sep = |c: u8| c == b'/' || c == b'\\';
    // The separator before the table name, ignoring the first byte.
    let Some(p) = (1..b.len()).rev().find(|&i| sep(b[i])) else {
        return name.into();
    };
    let db_start = (0..p).rev().find(|&i| sep(b[i])).map_or(0, |i| i + 1);
    if b[p] == b'/' {
        return name[db_start..].into();
    }
    format!("{}/{}", &name[db_start..p], &name[p + 1..]).into()
}

/// The page size of a table of `format` as `ib_table_schema_check`
/// normalizes it: 0 unless compressed; for `IB_TBL_COMPRESSED` 0 means 8
/// (KiB) and only 1, 2, 4, 8 and 16 are valid (`DB_UNSUPPORTED`).
fn compressed_page_size(format: TblFmt, page_size: u32) -> Result<u32> {
    if format != TblFmt::Compressed {
        // "Page size set but table format is not set to compressed.
        // Reset to 0 since we ignore such values."
        return Ok(0);
    }
    match page_size {
        // "Set to the system default of 8K page size."
        0 => Ok(8),
        1 | 2 | 4 | 8 | 16 => Ok(page_size),
        _ => Err(Error::with_context(
            DbErr::Unsupported,
            format!("invalid compressed page size {page_size} KiB"),
        )),
    }
}

/// `ib_table_schema_check`: validates the page size of a new table of
/// `format` (see [`TableSchema::new`]) and, for a compressed table, the
/// configuration it needs: `file_per_table` on and a `file_format` of at
/// least Barracuda (`file_format` is the format id: 0 Antelope, 1
/// Barracuda). Returns the normalized page size (KiB, 0 unless
/// compressed).
///
/// Errors: `DB_UNSUPPORTED` for an invalid compressed page size, without
/// `file_per_table`, or with an Antelope `file_format`.
pub fn table_schema_check(
    format: TblFmt,
    page_size: u32,
    file_per_table: bool,
    file_format: u32,
) -> Result<u32> {
    let page_size = compressed_page_size(format, page_size)?;
    if page_size != 0 {
        if !file_per_table {
            return Err(Error::with_context(
                DbErr::Unsupported,
                "compressed tables require file_per_table",
            ));
        }
        if file_format < 1 {
            return Err(Error::with_context(
                DbErr::Unsupported,
                "compressed tables require file_format Barracuda",
            ));
        }
    }
    Ok(page_size)
}

/// `ib_utf8_strcasecmp` for the ASCII names used here.
fn name_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// One column of a [`TableSchema`] (the arguments of
/// `ib_table_schema_add_col`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    /// Column name.
    pub name: String,
    /// Main type.
    pub col_type: ColType,
    /// Attribute flags.
    pub attr: ColAttr,
    /// Opaque client type stored in `prtype`.
    pub client_type: u16,
    /// Declared length in bytes (0 = unbounded for BLOB).
    pub len: u32,
}

impl ColumnDef {
    /// True if the column has `IB_COL_NOT_NULL`.
    pub fn is_not_null(&self) -> bool {
        self.attr.contains(ColAttr::NOT_NULL)
    }

    /// True if the column has `IB_COL_UNSIGNED`.
    pub fn is_unsigned(&self) -> bool {
        self.attr.contains(ColAttr::UNSIGNED)
    }
}

/// One column of an index (`ib_index_schema_add_col`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColDef {
    /// Name of the table column.
    pub name: String,
    /// Prefix length in bytes, 0 for the whole column.
    pub prefix_len: u32,
}

/// An index definition (`ib_idx_sch_t`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSchema {
    name: String,
    table_name: String,
    cols: Vec<IndexColDef>,
    clustered: bool,
    unique: bool,
    /// Columns of the existing table, for a standalone definition created
    /// by `ib_index_schema_create`. Empty for indexes owned by a
    /// [`TableSchema`], which look columns up in the table schema.
    table_cols: Vec<(String, ColType)>,
}

impl IndexSchema {
    /// Standalone definition on an existing table whose columns are
    /// `table_cols` (the dictionary part of `ib_index_schema_create`).
    pub(crate) fn standalone(
        name: &str,
        table_name: &str,
        table_cols: Vec<(String, ColType)>,
    ) -> Result<IndexSchema> {
        let mut s = IndexSchema::new(name, table_name)?;
        s.table_cols = table_cols;
        Ok(s)
    }

    pub(crate) fn new(name: &str, table_name: &str) -> Result<IndexSchema> {
        if name_eq(name, GEN_CLUST_INDEX) {
            return Err(Error::with_context(
                DbErr::InvalidInput,
                "GEN_CLUST_INDEX is reserved",
            ));
        }
        Ok(IndexSchema {
            name: name.to_owned(),
            table_name: table_name.to_owned(),
            cols: Vec::new(),
            clustered: false,
            unique: false,
            table_cols: Vec::new(),
        })
    }

    /// Index name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Name of the table the index belongs to.
    pub fn table_name(&self) -> &str {
        &self.table_name
    }

    /// Index columns in key order.
    pub fn columns(&self) -> &[IndexColDef] {
        &self.cols
    }

    /// True if marked clustered (`ib_index_schema_set_clustered`).
    pub fn is_clustered(&self) -> bool {
        self.clustered
    }

    /// True if unique (clustered implies unique).
    pub fn is_unique(&self) -> bool {
        self.unique
    }

    /// `ib_index_schema_set_unique`.
    pub fn set_unique(&mut self) {
        self.unique = true;
    }

    /// `ib_index_schema_set_clustered` for a standalone definition.
    pub fn set_clustered(&mut self) {
        self.clustered = true;
        self.unique = true;
    }

    /// `ib_index_schema_add_col` for a standalone definition (one created
    /// by [`crate::api::Trx::index_schema_create`]). Same errors as
    /// [`IndexBuilder::add_col`].
    ///
    /// The column is looked up by exact (case-sensitive) name, as
    /// `dict_table_get_col_no` (`strcmp`) does for an existing table; only
    /// the duplicate check is case-insensitive (`ib_index_find_col`).
    pub fn add_col(&mut self, name: &str, prefix_len: u32) -> Result<()> {
        let col_type =
            self.table_cols.iter().find(|(n, _)| n == name).map(|(_, t)| *t);
        self.add_col_with(name, prefix_len, col_type)
    }

    /// Adds a column whose table definition has type `col_type` (`None`
    /// if the table has no such column).
    fn add_col_with(
        &mut self,
        name: &str,
        prefix_len: u32,
        col_type: Option<ColType>,
    ) -> Result<()> {
        if self.cols.iter().any(|c| name_eq(&c.name, name)) {
            return Err(Error::with_context(
                DbErr::ColAppearsTwiceInIndex,
                format!("column {name:?} appears twice in index"),
            ));
        }
        let Some(col_type) = col_type else {
            return Err(Error::with_context(
                DbErr::NotFound,
                format!("no column {name:?}"),
            ));
        };
        if prefix_len > 0 && !col_type.allows_prefix() {
            return Err(Error::with_context(
                DbErr::SchemaError,
                format!("prefix not allowed on {col_type:?} column {name:?}"),
            ));
        }
        self.cols.push(IndexColDef { name: name.to_owned(), prefix_len });
        Ok(())
    }
}

/// A table definition (`ib_tbl_sch_t`), built with
/// `ib_table_schema_create` / `_add_col` / `_add_index`.
///
/// Dropping it is `ib_table_schema_delete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSchema {
    name: String,
    format: TblFmt,
    page_size: u32,
    cols: Vec<ColumnDef>,
    indexes: Vec<IndexSchema>,
}

impl TableSchema {
    /// `ib_table_schema_create` without the configuration checks of
    /// `ib_table_schema_check` (see [`table_schema_check`] and
    /// [`crate::api::Engine::table_schema_create`], which does them).
    ///
    /// For `IB_TBL_COMPRESSED`, `page_size` is the compressed page size
    /// in KiB: 1, 2, 4, 8 or 16, or 0 for the default of 8. For other
    /// formats it is ignored and reported as 0.
    ///
    /// Errors: `DB_DATA_MISMATCH` for a bad name (see
    /// [`table_name_check`]); `DB_UNSUPPORTED` for any other compressed
    /// page size.
    pub fn new(name: &str, format: TblFmt, page_size: u32) -> Result<Self> {
        table_name_check(name)?;
        let page_size = compressed_page_size(format, page_size)?;
        Ok(TableSchema {
            name: name.to_owned(),
            format,
            page_size,
            cols: Vec::new(),
            indexes: Vec::new(),
        })
    }

    /// The schema of a table of the dictionary (no name checks).
    pub(crate) fn from_dict(
        name: &str,
        format: TblFmt,
        page_size: u32,
        cols: Vec<ColumnDef>,
    ) -> TableSchema {
        TableSchema {
            name: name.to_owned(),
            format,
            page_size,
            cols,
            indexes: Vec::new(),
        }
    }

    /// Table name (`"db/table"`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Row format.
    pub fn format(&self) -> TblFmt {
        self.format
    }

    /// Compressed page size in KiB, 0 if not compressed.
    pub fn page_size(&self) -> u32 {
        self.page_size
    }

    /// User columns in definition order.
    pub fn columns(&self) -> &[ColumnDef] {
        &self.cols
    }

    /// Index definitions in definition order.
    pub fn indexes(&self) -> &[IndexSchema] {
        &self.indexes
    }

    /// Position of a column by (case-insensitive) name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| name_eq(&c.name, name))
    }

    /// The clustered index definition, if one was declared.
    pub fn clustered_index(&self) -> Option<&IndexSchema> {
        self.indexes.iter().find(|i| i.clustered)
    }

    /// `ib_table_schema_add_col`.
    ///
    /// Errors: `DB_DUPLICATE_KEY` if the name is already used
    /// (case-insensitive). `DB_ERROR` if the name is longer than
    /// `IB_MAX_COL_NAME_LEN`, VARCHAR/CHAR/BINARY has `len == 0`, INT is
    /// not 1/2/4/8 bytes, FLOAT is not 4 or DOUBLE is not 8.
    pub fn add_col(
        &mut self,
        name: &str,
        col_type: ColType,
        attr: ColAttr,
        client_type: u16,
        len: u32,
    ) -> Result<()> {
        if self.column_index(name).is_some() {
            return Err(Error::with_context(
                DbErr::DuplicateKey,
                format!("duplicate column {name:?}"),
            ));
        }
        let ok = name.len() <= IB_MAX_COL_NAME_LEN
            && match col_type {
                ColType::Varchar | ColType::Char | ColType::Binary => len > 0,
                ColType::Int => matches!(len, 1 | 2 | 4 | 8),
                ColType::Float => len == 4,
                ColType::Double => len == 8,
                _ => true,
            };
        if !ok {
            return Err(Error::with_context(
                DbErr::Error,
                format!("invalid definition for column {name:?}"),
            ));
        }
        self.cols.push(ColumnDef {
            name: name.to_owned(),
            col_type,
            attr,
            client_type,
            len,
        });
        Ok(())
    }

    /// `ib_tbl_sch_add_varchar_col`.
    pub fn add_varchar_col(&mut self, name: &str, len: u32) -> Result<()> {
        self.add_col(name, ColType::Varchar, ColAttr::NONE, 0, len)
    }

    /// `ib_tbl_sch_add_text_col` (VARCHAR of `MAX_TEXT_LEN`).
    pub fn add_text_col(&mut self, name: &str) -> Result<()> {
        self.add_varchar_col(name, super::MAX_TEXT_LEN)
    }

    /// `ib_tbl_sch_add_blob_col`.
    pub fn add_blob_col(&mut self, name: &str) -> Result<()> {
        self.add_col(name, ColType::Blob, ColAttr::NONE, 0, 0)
    }

    /// `ib_tbl_sch_add_u32_col`.
    pub fn add_u32_col(&mut self, name: &str) -> Result<()> {
        self.add_col(name, ColType::Int, ColAttr::UNSIGNED, 0, 4)
    }

    /// `ib_tbl_sch_add_u64_col`.
    pub fn add_u64_col(&mut self, name: &str) -> Result<()> {
        self.add_col(name, ColType::Int, ColAttr::UNSIGNED, 0, 8)
    }

    /// `ib_tbl_sch_add_u64_notnull_col`.
    pub fn add_u64_notnull_col(&mut self, name: &str) -> Result<()> {
        let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
        self.add_col(name, ColType::Int, attr, 0, 8)
    }

    /// `ib_table_schema_add_index`: adds an index definition owned by this
    /// schema and returns a builder for it.
    ///
    /// Errors: `DB_INVALID_INPUT` for the reserved name `GEN_CLUST_INDEX`,
    /// `DB_DUPLICATE_KEY` if an index with the name exists.
    pub fn add_index(&mut self, name: &str) -> Result<IndexBuilder<'_>> {
        let index = IndexSchema::new(name, &self.name)?;
        if self.indexes.iter().any(|i| name_eq(&i.name, name)) {
            return Err(Error::with_context(
                DbErr::DuplicateKey,
                format!("duplicate index {name:?}"),
            ));
        }
        self.indexes.push(index);
        let pos = self.indexes.len() - 1;
        Ok(IndexBuilder { table: self, pos })
    }

    /// A builder for an index already added with [`Self::add_index`].
    pub fn index_mut(&mut self, name: &str) -> Option<IndexBuilder<'_>> {
        let pos = self.indexes.iter().position(|i| name_eq(&i.name, name))?;
        Some(IndexBuilder { table: self, pos })
    }
}

/// Mutable access to an index owned by a [`TableSchema`]; the receiver of
/// the `ib_index_schema_*` calls for such an index.
pub struct IndexBuilder<'a> {
    table: &'a mut TableSchema,
    pos: usize,
}

impl IndexBuilder<'_> {
    /// `ib_index_schema_add_col`.
    ///
    /// Errors: `DB_COL_APPEARS_TWICE_IN_INDEX`, `DB_NOT_FOUND` (no such
    /// table column), `DB_SCHEMA_ERROR` (prefix on INT, FLOAT, DOUBLE or
    /// DECIMAL).
    pub fn add_col(&mut self, name: &str, prefix_len: u32) -> Result<()> {
        let col_type =
            self.table.column_index(name).map(|i| self.table.cols[i].col_type);
        self.table.indexes[self.pos].add_col_with(name, prefix_len, col_type)
    }

    /// `ib_index_schema_set_clustered`: marks the index clustered and
    /// unique and clears the flag on any other index of the table.
    pub fn set_clustered(&mut self) {
        for (i, index) in self.table.indexes.iter_mut().enumerate() {
            index.clustered = i == self.pos;
        }
        self.table.indexes[self.pos].unique = true;
    }

    /// `ib_index_schema_set_unique`.
    pub fn set_unique(&mut self) {
        self.table.indexes[self.pos].unique = true;
    }

    /// The index definition being built.
    pub fn schema(&self) -> &IndexSchema {
        &self.table.indexes[self.pos]
    }
}
