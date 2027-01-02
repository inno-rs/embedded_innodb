//! Record-layer types (`include/rem0types.h`) and the record descriptor
//! the record, page and B-tree layers work with.
//!
//! In 1.0.6 `rec_get_offsets`, `rec_convert_dtuple_to_rec`, the comparison
//! functions and the whole B-tree layer take a `dict_index_t`. They only
//! need a small part of it: the row format of the table, the index type
//! flags, `n_uniq`, and per field the column type, the fixed length and
//! nullability. [`IndexDef`] carries exactly that, as plain data, so the
//! lower layers do not depend on the dictionary cache. The dictionary
//! builds an [`IndexDef`] for each index it loads.

use std::sync::OnceLock;

use crate::{
    data::data0types::{
        DATA_BINARY_TYPE, DATA_BLOB, DATA_CHAR, DATA_CLIENT, DATA_DOUBLE,
        DATA_FIXBINARY, DATA_FLOAT, DATA_INT, DATA_NOT_NULL, DATA_SYS,
        DATA_SYS_CHILD, DType,
    },
    fsp::fsp0fsp::InodeRef,
    innodb::innodb0types::{PageId, PageNo, SpaceId},
    mtr::mtr0latch::TreeLatchCell,
    rem::rem0key::KeyCol,
};

/// `REC_MAX_N_FIELDS`.
pub const REC_MAX_N_FIELDS: usize = 1024 - 1;
/// `REC_MAX_HEAP_NO`.
pub const REC_MAX_HEAP_NO: usize = 2 * 8192 - 1;
/// `REC_MAX_N_OWNED`.
pub const REC_MAX_N_OWNED: usize = 16 - 1;
/// `REC_MAX_INDEX_COL_LEN`: the longest column prefix stored locally in
/// an index record when the column is stored externally.
pub const REC_MAX_INDEX_COL_LEN: usize = 768;

/// `DICT_CLUSTERED`.
pub const DICT_CLUSTERED: u32 = 1;
/// `DICT_UNIQUE`.
pub const DICT_UNIQUE: u32 = 2;
/// `DICT_UNIVERSAL`: index which can contain records from any table.
pub const DICT_UNIVERSAL: u32 = 4;
/// `DICT_IBUF`: the insert buffer tree.
pub const DICT_IBUF: u32 = 8;
/// Not in 1.0.6: the key fields hold normalised keys
/// ([`rem0key`](crate::rem::rem0key)), so `memcmp` orders the records.
pub const DICT_NORMALIZED: u32 = 16;
/// Not in 1.0.6: the pages have the prefix format
/// (docs/design/page-format.md). Only together with [`DICT_NORMALIZED`], in
/// a COMPACT or DYNAMIC table.
pub const DICT_PREFIX_PAGES: u32 = 32;
/// Not in 1.0.6: the pages have the truncated format
/// (docs/design/prefix-compression.md). Only together with
/// [`DICT_PREFIX_PAGES`].
pub const DICT_TRUNCATED_PAGES: u32 = 64;

/// With [`DICT_PREFIX_PAGES`]: the longest node pointer, header and child
/// page number included.
pub const PREFIX_MAX_NODE_PTR_SIZE: usize = 3072;
/// With [`DICT_PREFIX_PAGES`]: the longest leaf record, header included. Two
/// of them and the longest high key fit on a page.
pub const PREFIX_MAX_REC_SIZE: usize = 6500;

/// One field of an index: `dict_field_t` plus the `dict_col_t` it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDef {
    /// `col->mtype`.
    pub mtype: u16,
    /// `col->prtype` (contains `DATA_NOT_NULL`, `DATA_UNSIGNED`, ...).
    pub prtype: u32,
    /// `col->len`: the maximum length of the column in bytes.
    pub col_len: u16,
    /// `field->fixed_len`: 0, or the fixed length of the field in the
    /// physical record (`dict_index_add_col`).
    pub fixed_len: u16,
    /// `field->prefix_len`: 0, or the length of the column prefix.
    pub prefix_len: u16,
    /// `col->mbminlen`.
    pub mbminlen: u8,
    /// `col->mbmaxlen`.
    pub mbmaxlen: u8,
    /// How the values are encoded, for a key field of an index with
    /// normalised keys. `None` if that isn't known: a redo record and an
    /// entry of the insert buffer don't say it.
    pub key: Option<KeyCol>,
}

impl FieldDef {
    /// A field on a column of type `(mtype, prtype, len)` with no prefix;
    /// the fixed length is derived as `dict_index_add_col` does for a
    /// table in `comp` format.
    pub fn new(mtype: u16, prtype: u32, col_len: u16, comp: bool) -> Self {
        let mut f = FieldDef {
            mtype,
            prtype,
            col_len,
            fixed_len: 0,
            prefix_len: 0,
            mbminlen: 0,
            mbmaxlen: 0,
            key: None,
        };
        f.fixed_len = f.derive_fixed_len(comp);
        f
    }

    /// A field holding a normalised key of `fixed_len` bytes, or of any
    /// length if that is 0. Both types compare as plain bytes, without
    /// padding: `DATA_BINARY` would be padded with spaces, because the
    /// comparison of records does not see the charset that tells
    /// otherwise. The type also gives the right length wherever it is
    /// derived again (insert buffer, record validation): fixed for
    /// `DATA_INT`, variable and stored in up to 2 bytes for `DATA_BLOB`.
    pub fn encoded(fixed_len: u16) -> Self {
        let (mtype, prtype) = if fixed_len > 0 {
            (DATA_INT, DATA_NOT_NULL)
        } else {
            (DATA_BLOB, DATA_NOT_NULL | DATA_BINARY_TYPE)
        };
        FieldDef::new(mtype as u16, prtype as u32, fixed_len, true)
    }

    /// A field on a column prefix of `prefix_len` bytes.
    pub fn with_prefix(mut self, prefix_len: u16, comp: bool) -> Self {
        self.prefix_len = prefix_len;
        self.fixed_len = self.derive_fixed_len(comp);
        self
    }

    /// Sets the multi-byte character lengths of the column's charset.
    pub fn with_mb(mut self, mbminlen: u8, mbmaxlen: u8, comp: bool) -> Self {
        self.mbminlen = mbminlen;
        self.mbmaxlen = mbmaxlen;
        self.fixed_len = self.derive_fixed_len(comp);
        self
    }

    /// `dict_index_add_col`: `field->fixed_len` =
    /// `dict_col_get_fixed_size(col, comp)`, capped by the prefix length,
    /// and 0 when longer than `DICT_MAX_INDEX_COL_LEN`.
    fn derive_fixed_len(&self, comp: bool) -> u16 {
        let mut fixed = dtype_get_fixed_size_low(
            self.mtype,
            self.prtype,
            self.col_len as usize,
            self.mbminlen as usize,
            self.mbmaxlen as usize,
            comp,
        );
        if self.prefix_len != 0 && fixed > self.prefix_len as usize {
            fixed = self.prefix_len as usize;
        }
        if fixed > REC_MAX_INDEX_COL_LEN {
            fixed = 0;
        }
        fixed as u16
    }

    /// Whether the column may be SQL NULL (no `DATA_NOT_NULL`).
    pub fn nullable(&self) -> bool {
        self.prtype & DATA_NOT_NULL as u32 == 0
    }

    /// Whether a length of 128 bytes or more is stored in 2 bytes in a
    /// COMPACT record (`col->len > 255 || col->mtype == DATA_BLOB`).
    pub fn is_big(&self) -> bool {
        self.col_len > 255 || self.mtype as usize == DATA_BLOB
    }

    /// The column type as a [`DType`] (`dict_col_copy_type`).
    pub fn dtype(&self) -> DType {
        DType {
            m_type: self.mtype,
            len: self.col_len,
            pr_type: self.prtype as usize,
            mb_min_len: self.mbminlen as usize,
            mb_max_len: self.mbmaxlen as usize,
        }
    }
}

/// `dtype_get_fixed_size_low`: the fixed size of a type in a record of
/// the given format, or 0 for variable-length types.
pub fn dtype_get_fixed_size_low(
    mtype: u16,
    prtype: u32,
    len: usize,
    mbminlen: usize,
    mbmaxlen: usize,
    _comp: bool,
) -> usize {
    match mtype as usize {
        DATA_SYS | DATA_CHAR | DATA_FIXBINARY | DATA_INT | DATA_FLOAT
        | DATA_DOUBLE => len,
        DATA_CLIENT => {
            if prtype & crate::data::data0types::DATA_BINARY_TYPE as u32 != 0
                || mbminlen == mbmaxlen
            {
                len
            } else {
                0
            }
        }
        // DATA_SYS_CHILD is only used for the node pointer field, which
        // never goes through this function in 1.0.6; treat it as fixed.
        DATA_SYS_CHILD => len,
        _ => 0,
    }
}

/// The inodes of the two file segments of an index tree, as the segment
/// headers on its root name them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeSegs {
    /// `PAGE_BTR_SEG_LEAF`.
    pub leaf: InodeRef,
    /// `PAGE_BTR_SEG_TOP`.
    pub top: InodeRef,
}

/// The [`TreeSegs`] of an index, once they are known. They stay the same as
/// long as the tree exists, so nothing resets them: a new tree gets a new
/// [`IndexDef`], also if it has the id and the root page of the old one.
/// A clone of an `IndexDef` doesn't take them along, because it may be
/// given another root.
#[derive(Debug, Default)]
pub struct TreeSegsCell(OnceLock<TreeSegs>);

impl TreeSegsCell {
    /// The segments, if they are known.
    pub fn get(&self) -> Option<TreeSegs> {
        self.0.get().copied()
    }

    /// Keeps `segs`, unless they are known already.
    pub fn set(&self, segs: TreeSegs) {
        let _ = self.0.set(segs);
    }
}

impl Clone for TreeSegsCell {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// How the log describes the fields of an index, once a record needs it. The
/// fields and the type of an index don't change after that: a new definition
/// or another page format makes a new [`IndexDef`]. A clone doesn't take the
/// bytes along, because it may be changed first.
#[derive(Debug, Default)]
pub struct LogDescCell(OnceLock<Box<[u8]>>);

impl LogDescCell {
    /// The bytes, which `make` returns the first time.
    pub(crate) fn get_or_init(
        &self,
        make: impl FnOnce() -> Box<[u8]>,
    ) -> &[u8] {
        self.0.get_or_init(make)
    }
}

impl Clone for LogDescCell {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// What is the same in all records of an index without SQL NULL. A field ends
/// behind the fixed lengths up to it and the variable ones up to it.
#[derive(Clone, Debug)]
pub(crate) struct FixedLens {
    /// The sum of the fixed lengths up to each field.
    pub(crate) sums: Box<[u32]>,
    /// The fields of variable length, and whether each is [`FieldDef::is_big`].
    pub(crate) variable: Box<[(usize, bool)]>,
}

impl FixedLens {
    fn of(fields: &[FieldDef]) -> Self {
        let sums = fields.iter().scan(0, |sum, f| {
            *sum += u32::from(f.fixed_len);
            Some(*sum)
        });
        let variable = fields.iter().enumerate();
        let variable = variable
            .filter(|(_, f)| f.fixed_len == 0)
            .map(|(i, f)| (i, f.is_big()));
        FixedLens { sums: sums.collect(), variable: variable.collect() }
    }
}

/// The record descriptor: the part of `dict_index_t` the record, page and
/// B-tree layers use.
#[derive(Clone, Debug)]
pub struct IndexDef {
    /// `index->id`.
    pub id: u64,
    /// `index->table->id`.
    pub table_id: u64,
    /// `index->space`.
    pub space: SpaceId,
    /// `index->page`: the root page number.
    pub page: PageNo,
    /// `dict_table_is_comp(index->table)`: ROW_FORMAT=COMPACT.
    pub comp: bool,
    /// `index->type`: `DICT_CLUSTERED | DICT_UNIQUE | ...`.
    pub type_: u32,
    /// `index->n_uniq`: number of fields that determine an entry
    /// uniquely.
    pub n_uniq: usize,
    /// `index->fields`.
    pub fields: Vec<FieldDef>,
    /// `index->n_nullable`.
    pub n_nullable: usize,
    /// `dict_table_get_format(index->table) >= DICT_TF_FORMAT_ZIP`
    /// (`ROW_FORMAT=DYNAMIC` or `COMPRESSED`): externally stored columns
    /// keep no local prefix. Otherwise 768 bytes stay in the record.
    pub format_zip: bool,
    /// The last field is the restore field of normalised keys: it is not
    /// compared and not in node pointers.
    pub restore: bool,
    /// The file segments of the tree.
    pub segs: TreeSegsCell,
    /// The latch of the tree (`dict_index_t::lock`).
    pub latch: TreeLatchCell,
    /// The description of the fields in the log.
    pub log_desc: LogDescCell,
    /// Only for an index that stays ([`Self::note_fixed_lens`]).
    pub(crate) fixed_lens: Option<FixedLens>,
}

impl IndexDef {
    /// A descriptor for index `id` with `fields`, `n_uniq` unique fields
    /// and the type flags `type_`, rooted at `space:page`.
    pub fn new(
        id: u64,
        space: SpaceId,
        page: PageNo,
        comp: bool,
        type_: u32,
        n_uniq: usize,
        fields: Vec<FieldDef>,
    ) -> Self {
        let n_nullable = fields.iter().filter(|f| f.nullable()).count();
        IndexDef {
            id,
            table_id: 0,
            space,
            page,
            comp,
            type_,
            n_uniq,
            fields,
            n_nullable,
            format_zip: false,
            restore: false,
            segs: TreeSegsCell::default(),
            latch: TreeLatchCell::default(),
            log_desc: LogDescCell::default(),
            fixed_lens: None,
        }
    }

    /// Notes what makes it faster to read many records. After this, the fields
    /// must not change any more. A description for a single record, such as one
    /// from the log, does without.
    pub(crate) fn note_fixed_lens(&mut self) {
        self.fixed_lens = Some(FixedLens::of(&self.fields));
    }

    /// `dict_index_is_clust`.
    pub fn is_clust(&self) -> bool {
        self.type_ & DICT_CLUSTERED != 0
    }

    /// `dict_index_is_unique`.
    pub fn is_unique(&self) -> bool {
        self.type_ & DICT_UNIQUE != 0
    }

    /// Whether the key fields hold normalised keys ([`DICT_NORMALIZED`]).
    pub fn is_normalized(&self) -> bool {
        self.type_ & DICT_NORMALIZED != 0
    }

    /// Whether the pages have the prefix format ([`DICT_PREFIX_PAGES`]).
    pub fn has_prefix_pages(&self) -> bool {
        self.type_ & DICT_PREFIX_PAGES != 0
    }

    /// Whether the pages have the truncated format
    /// ([`DICT_TRUNCATED_PAGES`]).
    pub fn has_truncated_pages(&self) -> bool {
        self.type_ & DICT_TRUNCATED_PAGES != 0
    }

    /// `dict_index_is_ibuf`.
    pub fn is_ibuf(&self) -> bool {
        self.type_ & DICT_IBUF != 0
    }

    /// `dict_index_is_sec_or_ibuf`.
    pub fn is_sec_or_ibuf(&self) -> bool {
        self.type_ & DICT_CLUSTERED == 0 || self.is_ibuf()
    }

    /// `dict_index_get_n_fields`.
    pub fn n_fields(&self) -> usize {
        self.fields.len()
    }

    /// `dict_index_get_n_unique`.
    pub fn n_unique(&self) -> usize {
        self.n_uniq
    }

    /// `dict_index_get_n_unique_in_tree`: the number of fields in a node
    /// pointer before the child page number.
    pub fn n_unique_in_tree(&self) -> usize {
        if self.is_clust() {
            self.n_uniq
        } else {
            self.fields.len() - usize::from(self.restore)
        }
    }

    /// `dict_index_get_nth_field`.
    pub fn field(&self, n: usize) -> &FieldDef {
        &self.fields[n]
    }

    /// The `(mtype, prtype)` used to compare field `n` of two records
    /// (`dict_index_get_nth_col`, binary for the insert buffer tree and
    /// for fields past the end of the index, such as the node pointer).
    pub fn cmp_type(&self, n: usize) -> (u16, u32) {
        if self.type_ & DICT_UNIVERSAL != 0 {
            return (crate::data::data0types::DATA_BINARY as u16, 0);
        }
        match self.fields.get(n) {
            Some(f) => (f.mtype, f.prtype),
            None => (crate::data::data0types::DATA_BINARY as u16, 0),
        }
    }

    /// The page id of the root.
    pub fn root_page_id(&self) -> PageId {
        PageId { space_id: self.space, page_no: self.page }
    }

    /// `dict_ind_redundant` / `dict_ind_compact`: the dummy index used
    /// for the infimum and supremum records (one `CHAR(8)` field).
    pub fn dummy(comp: bool) -> Self {
        IndexDef::new(
            0,
            0,
            0,
            comp,
            0,
            1,
            vec![FieldDef::new(
                DATA_CHAR as u16,
                (crate::data::data0types::DATA_ENGLISH | DATA_NOT_NULL) as u32,
                8,
                comp,
            )],
        )
    }
}
