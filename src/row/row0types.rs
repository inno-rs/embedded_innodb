//! Shared types of the row layer: owned record copies and the table and
//! index descriptors the row operations work with.
//!
//! The row layer reads the dictionary objects of
//! [`dict0mem`](crate::dict::dict0mem) ([`DictTable`], [`DictIndex`]) and
//! derives from each index the record-format descriptor
//! [`IndexDef`](crate::rem::rem0types::IndexDef) that the record, page and
//! B-tree code take.

use std::sync::{Arc, OnceLock};

use crate::{
    api::{self, TableMeta},
    data::data0types::{
        DATA_N_SYS_COLS, DATA_ROLL_PTR, DATA_ROW_ID, DATA_TRX_ID, DField,
        DTuple, DType,
    },
    dict::dict0mem::{DictCol, DictIndex, DictTable},
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    page::{page0key::page_rec_copy_in, page0page::page_has_lost_format},
    rem::{
        rem0key::{KeyCol, KeyKind},
        rem0rec::{
            REC_INFO_DELETED_FLAG, RecMemory, RecOffsets,
            rec_convert_dtuple_to_owned, rec_get_info_bits, rec_get_nth_field,
            rec_get_offsets,
        },
        rem0types::{DICT_NORMALIZED, DICT_UNIVERSAL, FieldDef, IndexDef},
    },
    srv::PageSplit,
};

/// An owned copy of a record with its offsets (`rec_copy` plus
/// `rec_get_offsets`). Used for records handed out of the B-tree layer,
/// for old versions built for consistent reads, and for the row cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecCopy {
    /// The record bytes, header first.
    pub buf: Vec<u8>,
    /// The record origin in `buf`.
    pub origin: usize,
    /// `rec_get_offsets` of the record.
    pub offsets: RecOffsets,
}

impl RecCopy {
    /// Copies the record at `rec` of the page `p`, with its whole key.
    pub fn from_buf(
        p: &[u8],
        rec: usize,
        index: &IndexDef,
    ) -> Result<Self, DbErr> {
        Self::from_buf_in(p, rec, index, RecMemory::default())
    }

    /// [`Self::from_buf`] in `memory`.
    pub(crate) fn from_buf_in(
        p: &[u8],
        rec: usize,
        index: &IndexDef,
        memory: RecMemory,
    ) -> Result<Self, DbErr> {
        if page_has_lost_format(p, index) {
            return Err(DbErr::Corruption);
        }
        let (buf, origin, offsets) = page_rec_copy_in(p, rec, index, memory)?;
        Ok(RecCopy { buf, origin, offsets })
    }

    /// The memory of a copy that isn't used any more, for another one.
    pub(crate) fn take_memory(&mut self) -> RecMemory {
        let buf = std::mem::take(&mut self.buf);
        RecMemory { buf, ends: self.offsets.take_ends() }
    }

    /// The size of [`Self::take_memory`].
    pub(crate) fn memory_size(&self) -> usize {
        self.buf.capacity() + self.offsets.memory_size()
    }

    /// The record `rec_convert_dtuple_to_rec` builds from `tuple`.
    pub fn from_tuple(
        index: &IndexDef,
        tuple: &DTuple,
        n_ext: usize,
    ) -> Result<Self, DbErr> {
        let (buf, origin) = rec_convert_dtuple_to_owned(index, tuple, n_ext)?;
        let offsets = rec_get_offsets(&buf, origin, index, usize::MAX)?;
        Ok(RecCopy { buf, origin, offsets })
    }

    /// `rec_offs_n_fields`.
    pub fn n_fields(&self) -> usize {
        self.offsets.n_fields()
    }

    /// `rec_get_nth_field`: the bytes of field `n`, `None` for SQL NULL.
    pub fn field(&self, n: usize) -> Option<&[u8]> {
        rec_get_nth_field(&self.buf, self.origin, &self.offsets, n)
    }

    /// [`Self::field`] for all fields.
    pub fn fields(&self) -> impl Iterator<Item = Option<&[u8]>> {
        self.offsets.fields(&self.buf[self.origin..])
    }

    /// `rec_offs_nth_extern`.
    pub fn is_ext(&self, n: usize) -> bool {
        self.offsets.nth_extern(n)
    }

    /// `rec_offs_any_extern`.
    pub fn any_ext(&self) -> bool {
        self.offsets.any_extern()
    }

    /// `rec_get_info_bits`.
    pub fn info_bits(&self) -> u8 {
        rec_get_info_bits(&self.buf, self.origin, self.offsets.comp())
    }

    /// `rec_get_deleted_flag`.
    pub fn is_deleted(&self) -> bool {
        self.info_bits() & REC_INFO_DELETED_FLAG != 0
    }

    /// `rec_offs_comp`.
    pub fn comp(&self) -> bool {
        self.offsets.comp()
    }
}

/// `dict_col_copy_type`: the data type of a column.
pub fn col_dtype(col: &DictCol) -> DType {
    DType {
        m_type: col.mtype as u16,
        len: col.len as u16,
        pr_type: col.prtype as usize,
        mb_min_len: col.mbminlen as usize,
        mb_max_len: col.mbmaxlen as usize,
    }
}

/// A typed SQL NULL field of type `dtype`.
pub fn null_field(dtype: DType) -> DField {
    DField { data: Vec::new(), len: UNIV_SQL_NULL, ext: false, dtype }
}

/// A typed field holding `data`.
pub fn data_field(dtype: DType, data: &[u8]) -> DField {
    DField { data: data.to_vec(), len: data.len(), ext: false, dtype }
}

/// Sets the value of `f`, whose type stays, in the buffer that it has.
pub fn set_field(f: &mut DField, v: Option<&[u8]>) {
    f.data.clear();
    f.data.extend_from_slice(v.unwrap_or_default());
    f.len = v.map_or(UNIV_SQL_NULL, <[u8]>::len);
}

/// A tuple of `fields`, comparing all of them.
pub fn tuple_of(fields: Vec<DField>) -> DTuple {
    let n = fields.len();
    DTuple { info_bits: 0, n_fields: n, n_fields_cmp: n, fields }
}

/// The bytes of a tuple field, `None` for SQL NULL.
pub fn dfield_bytes(f: &DField) -> Option<&[u8]> {
    if f.len == UNIV_SQL_NULL { None } else { Some(&f.data[..f.len]) }
}

/// One index of a table as the row layer uses it: the dictionary object
/// and its record-format descriptor.
#[derive(Clone, Debug)]
pub struct RowIndex {
    /// The dictionary index (`dict_index_t`).
    pub dict: Arc<DictIndex>,
    /// The record format and comparison descriptor.
    pub def: IndexDef,
    /// The encodings of the first fields: the key fields of an index with
    /// normalised keys, none for a typed one.
    pub keys: Vec<KeyCol>,
    /// The number of the column of each field.
    col_nos: Vec<usize>,
    /// How the values of [`keys`](Self::keys) are in a record.
    pub(super) stored_keys: StoredKeys,
}

/// How the values of the key columns of an index are in a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StoredKeys {
    /// As they are. In a COMPACT record, they also have the right lengths.
    Values,
    /// As they are, but some can be behind a marker for SQL NULL or have a wrong
    /// length.
    Unchecked,
    /// Some have to be decoded.
    Encoded,
}

impl StoredKeys {
    fn of(keys: &[KeyCol], comp: bool) -> Self {
        if !keys.iter().all(|k| matches!(k.kind, KeyKind::Raw(_))) {
            StoredKeys::Encoded
        } else if !comp || keys.iter().any(|k| k.nullable) {
            StoredKeys::Unchecked
        } else {
            StoredKeys::Values
        }
    }
}

impl RowIndex {
    /// Builds the descriptor of `index` of `table`.
    pub fn new(table: &DictTable, index: Arc<DictIndex>) -> Self {
        let comp = table.is_comp();
        let mut fields: Vec<FieldDef> = index
            .fields
            .iter()
            .map(|f| {
                let col = f.col();
                let mut fd = FieldDef::new(
                    col.mtype as u16,
                    col.prtype,
                    col.len as u16,
                    comp,
                )
                .with_mb(col.mbminlen as u8, col.mbmaxlen as u8, comp)
                .with_prefix(f.prefix_len as u16, comp);
                // The dictionary is authoritative for the stored length.
                fd.fixed_len = f.fixed_len as u16;
                fd
            })
            .collect();
        let mut keys = Vec::new();
        let mut restore = false;
        if index.type_ & DICT_NORMALIZED != 0 {
            for f in &mut fields[..index.n_unique_in_tree()] {
                // Without the charset: it is not set yet in a new table,
                // only when the dictionary loads the table again.
                f.prtype &= 0xFFFF;
                let k = KeyCol::of(f);
                *f = FieldDef::encoded(k.fixed_len());
                f.key = Some(k);
                keys.push(k);
            }
            restore = keys.iter().any(KeyCol::is_lossy);
            if restore {
                fields.push(FieldDef::encoded(0));
            }
        }
        let mut def = IndexDef::new(
            index.id,
            index.space,
            index.page,
            comp,
            index.type_,
            index.n_uniq,
            fields,
        );
        def.table_id = table.id;
        def.restore = restore;
        def.format_zip =
            table.format() >= crate::dict::dict0mem::DICT_TF_FORMAT_ZIP;
        def.note_fixed_lens();
        let col_nos = index.fields.iter().map(|f| f.col().ind).collect();
        let stored_keys = StoredKeys::of(&keys, comp);
        RowIndex { dict: index, def, keys, col_nos, stored_keys }
    }

    /// `dict_index_is_clust`.
    pub fn is_clust(&self) -> bool {
        self.dict.is_clust()
    }

    /// `dict_index_is_unique`.
    pub fn is_unique(&self) -> bool {
        self.dict.is_unique()
    }

    /// Whether DROP INDEX has dropped the index, so that the statements leave
    /// it alone ([`DictIndex::to_be_dropped`]).
    pub fn is_dropped(&self) -> bool {
        self.dict.to_be_dropped
    }

    /// `dict_index_get_n_fields`: without the restore field.
    pub fn n_fields(&self) -> usize {
        self.dict.n_fields
    }

    /// An entry of SQL NULLs, for [`row_set_index_entry`].
    ///
    /// [`row_set_index_entry`]: super::row0row::row_set_index_entry
    pub(crate) fn entry_template(&self) -> DTuple {
        let field = |i| {
            null_field(match i < self.keys.len() || i >= self.n_fields() {
                true => self.stored_dtype(i),
                false => col_dtype(self.dict.fields[i].col()),
            })
        };
        let mut entry =
            tuple_of((0..self.def.n_fields()).map(field).collect());
        if self.def.type_ & DICT_UNIVERSAL == 0 {
            entry.n_fields_cmp = self.n_unique_in_tree();
        }
        entry
    }

    /// `dict_index_get_n_unique`.
    pub fn n_unique(&self) -> usize {
        self.dict.n_unique()
    }

    /// `dict_index_get_n_unique_in_tree`.
    pub fn n_unique_in_tree(&self) -> usize {
        self.dict.n_unique_in_tree()
    }

    /// `dict_index_get_nth_col_no`.
    pub fn col_no(&self, n: usize) -> usize {
        self.col_nos[n]
    }

    /// [`Self::col_no`] of all fields.
    pub fn col_nos(&self) -> &[usize] {
        &self.col_nos
    }

    /// The prefix length of field `n` (0 for the whole column).
    pub fn prefix_len(&self, n: usize) -> usize {
        self.dict.fields.get(n).map_or(0, |f| f.prefix_len)
    }

    /// `dict_index_get_nth_col_pos`: the position of the field on the
    /// whole column `col_no` (not a prefix), if any.
    pub fn col_pos(&self, col_no: usize) -> Option<usize> {
        self.dict.nth_col_pos(col_no)
    }

    /// Whether pages are split and merged in steps, without the exclusive
    /// index latch, if the setting is `split`.
    pub fn in_steps(&self, split: PageSplit) -> bool {
        split == PageSplit::New && self.def.has_prefix_pages()
    }

    /// The lock system's name of the index.
    pub fn lock_index(&self) -> crate::lock::lock0types::LockIndex {
        crate::lock::lock0types::LockIndex {
            table_id: self.def.table_id,
            index_id: self.def.id,
        }
    }
}

/// A table as the row layer uses it: the dictionary object and its
/// indexes, the clustered index first.
#[derive(Clone, Debug)]
pub struct RowTable {
    /// The dictionary table (`dict_table_t`).
    pub dict: Arc<DictTable>,
    /// The indexes in dictionary order; index 0 is the clustered index.
    pub indexes: Vec<RowIndex>,
    /// Per field of the clustered index: whether it is a column by which an
    /// index is ordered (`ModifyRec::ord_part`).
    pub(crate) ord_part: Vec<bool>,
    /// The fields of the clustered index with these columns
    /// (`ModifyRec::ord_fields`).
    pub(crate) ord_fields: Vec<usize>,
    /// What the cursors on the table share ([`Self::meta`]).
    meta: OnceLock<Arc<TableMeta>>,
}

impl RowTable {
    /// Builds the descriptors of all indexes of `table`.
    pub fn new(table: Arc<DictTable>) -> Self {
        let indexes: Vec<_> = table
            .indexes
            .iter()
            .map(|i| RowIndex::new(&table, i.clone()))
            .collect();
        let (mut ord_part, mut ord_fields) = (Vec::new(), Vec::new());
        if let Some(clust) = indexes.first() {
            let restore = clust.restore_pos();
            let is_ordering = |i| table.cols[clust.col_no(i)].ord_part;
            ord_part = (0..clust.def.fields.len())
                .map(|i| Some(i) != restore && is_ordering(i))
                .collect();
            let ordering = table.cols.iter().filter(|c| c.ord_part);
            ord_fields = ordering
                .filter_map(|c| clust.col_pos(c.ind))
                .chain(restore)
                .collect();
        }
        let meta = OnceLock::new();
        RowTable { dict: table, indexes, ord_part, ord_fields, meta }
    }

    /// The table as the API describes it. The first cursor makes that: a
    /// changed table gets a new descriptor here, so it stays right.
    pub(crate) fn meta(&self) -> api::Result<&Arc<TableMeta>> {
        if let Some(meta) = self.meta.get() {
            return Ok(meta);
        }
        let meta = Arc::new(TableMeta::from_dict(&self.dict)?);
        Ok(self.meta.get_or_init(|| meta))
    }

    /// `dict_table_get_first_index`.
    pub fn clust(&self) -> &RowIndex {
        &self.indexes[0]
    }

    /// The secondary indexes.
    pub fn secondaries(&self) -> &[RowIndex] {
        &self.indexes[1..]
    }

    /// `dict_table_is_comp`.
    pub fn comp(&self) -> bool {
        self.dict.is_comp()
    }

    /// Table id.
    pub fn id(&self) -> u64 {
        self.dict.id
    }

    /// `dict_table_get_n_cols` (with the system columns).
    pub fn n_cols(&self) -> usize {
        self.dict.n_cols()
    }

    /// `dict_table_get_n_user_cols`.
    pub fn n_user_cols(&self) -> usize {
        self.dict.n_cols() - DATA_N_SYS_COLS
    }

    /// The index with id `id`.
    pub fn index_by_id(&self, id: u64) -> Option<&RowIndex> {
        self.indexes.iter().find(|i| i.def.id == id)
    }

    /// `dict_table_get_sys_col_no`.
    pub fn sys_col_no(&self, ty: usize) -> usize {
        debug_assert!(matches!(ty, DATA_ROW_ID | DATA_TRX_ID | DATA_ROLL_PTR));
        self.dict.sys_col_no(ty)
    }

    /// `dict_index_get_sys_col_pos(clust, ty)`.
    pub fn clust_sys_pos(&self, ty: usize) -> Option<usize> {
        self.clust().col_pos(self.sys_col_no(ty))
    }

    /// `dict_col_get_clust_pos`: the position of column `col_no` in the
    /// clustered index (a field on the whole column).
    pub fn clust_pos(&self, col_no: usize) -> Option<usize> {
        self.clust().col_pos(col_no)
    }

    /// `dict_table_copy_types`: a row tuple of SQL NULLs typed with the
    /// column types.
    pub fn row_template(&self) -> DTuple {
        tuple_of(
            self.dict.cols.iter().map(|c| null_field(col_dtype(c))).collect(),
        )
    }

    /// The table has foreign key constraints (on either side).
    pub fn has_foreign_keys(&self) -> bool {
        !self.dict.foreign_list.is_empty()
            || !self.dict.referenced_list.is_empty()
    }
}
