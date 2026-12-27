//! The insert buffer record format (`ibuf/ibuf0ibuf.c`: structure of an
//! insert buffer record).
//!
//! An insert buffer record is a REDUNDANT record of the ibuf tree
//! ([`super::ibuf0types::ibuf_index`]). In the format written since
//! 4.1.x (the only one 1.0.6 writes):
//!
//! 1. field 0: the space id (4 bytes);
//! 2. field 1: a one-byte marker, 0, that tells this format from the
//!    older one;
//! 3. field 2: the page number (4 bytes);
//! 4. field 3: the type info: `DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE` (6)
//!    bytes per field of the buffered entry
//!    (`dtype_new_store_for_order_and_null_size`), preceded by one more
//!    marker byte 0 if the index is in COMPACT format, so the length of
//!    the field modulo 6 tells the format of the index page;
//! 5. fields 4..: the fields of the buffered secondary index entry.
//!
//! Before 4.1.x there was one ibuf tree per tablespace and a record was
//! field 0: the page number, field 1: 4 bytes of type info per field
//! (`dtype_read_for_order_and_null_size`), then the entry fields. 1.0.6
//! still reads that format (merge, volume, entry building).
//!
//! Every field of the ibuf tuple is typed `DATA_BINARY` (an SQL NULL
//! field of the entry takes no bytes in the ibuf record). The entry built
//! back from a record gets the types read from field 3, with the 1.0.6
//! quirk of `dtype_new_read_for_order_and_null_size`: string types get
//! `prtype = 1` ("FIXME: Hack for testing"), losing `DATA_NOT_NULL` and
//! `DATA_BINARY_TYPE`. The dummy index the entry is merged with
//! ([`ibuf_dummy_index`]) is built from those types, as 1.0.6 does.
//!
//! Not in 1.0.6: if the last field of the entry is the restore field of
//! normalised keys, [`RESTORE_FIELD`] is set in its type info, so that the
//! merge does not compare it.

use crate::{
    data::data0types::{
        DATA_BINARY, DATA_BINARY_TYPE, DATA_BLOB, DATA_NOT_NULL, DField,
        DTuple, DType,
    },
    dict::dict0mem::dtype_is_string_type,
    ibuf::ibuf0types::{
        DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE, DATA_ORDER_NULL_TYPE_BUF_SIZE,
        ibuf_index,
    },
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_SQL_NULL},
    page::page0page::{
        PAGE_DIR_PREFIX_SLOT_SIZE, page_dir_calc_reserved_space_low,
    },
    rem::{
        rem0cmp::dtype_get_charset_coll,
        rem0rec::{
            RecOffsets, rec_get_converted_extra_size, rec_get_converted_size,
            rec_get_n_fields_old, rec_get_nth_field, rec_get_offsets,
        },
        rem0types::{
            FieldDef, IndexDef, REC_MAX_INDEX_COL_LEN,
            dtype_get_fixed_size_low,
        },
    },
};

// ---------------------------------------------------------------------------
// Type info.

/// In byte 4 of a type info (the charset-collation there is below 256).
const RESTORE_FIELD: u8 = 64;

/// `dtype_new_store_for_order_and_null_size`: the 6-byte type info of a
/// field. `prefix_len` (the fixed length of the index field, or 0)
/// replaces the type's length.
pub fn dtype_new_store_for_order_and_null_size(
    t: &DType,
    prefix_len: usize,
) -> [u8; DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE] {
    let mut buf = [0u8; DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE];
    buf[0] = (t.m_type & 0xFF) as u8;
    if t.pr_type & DATA_BINARY_TYPE != 0 {
        buf[0] |= 128;
    }
    buf[1] = (t.pr_type & 0xFF) as u8;
    let len = if prefix_len != 0 { prefix_len } else { t.len as usize };
    buf[2..4].copy_from_slice(&((len & 0xFFFF) as u16).to_be_bytes());
    let coll = dtype_get_charset_coll(t.pr_type as u32) as u16;
    buf[4..6].copy_from_slice(&coll.to_be_bytes());
    if t.pr_type & DATA_NOT_NULL != 0 {
        buf[4] |= 128;
    }
    buf
}

/// `dtype_new_read_for_order_and_null_size` as compiled in 1.0.6: string
/// types get `prtype = 1`; `mbminlen = mbmaxlen = 0` (the embedded
/// build has no charsets).
///
/// Deviation: 1.0.6's hack also drops `DATA_NOT_NULL` of a string type.
/// The dummy index of a merge then counts a NOT NULL string column of a
/// COMPACT table as nullable: it misreads the page's records while
/// searching and writes the merged record with a null bitmap the real
/// index does not have, which corrupts the page (the C library fails an
/// assertion in `btr_page_reorganize`). We keep `DATA_NOT_NULL`. The
/// records the insert buffer stores are unchanged, and so are merges
/// into REDUNDANT pages and of nullable columns. We also keep the type of
/// a binary BLOB, which normalised keys have; it sorts as with the hack.
pub fn dtype_new_read_for_order_and_null_size(buf: &[u8]) -> DType {
    let mtype = u16::from(buf[0] & 63);
    let mut prtype = usize::from(buf[1]);
    if buf[0] & 128 != 0 {
        prtype |= DATA_BINARY_TYPE;
    }
    if buf[4] & 128 != 0 {
        prtype |= DATA_NOT_NULL;
    }
    let len = u16::from_be_bytes([buf[2], buf[3]]);
    let binary_blob = usize::from(mtype) == DATA_BLOB && buf[0] & 128 != 0;
    if dtype_is_string_type(u32::from(mtype)) && !binary_blob {
        // FIXME in 1.0.6: "Hack for testing." (NOT NULL kept, see above.)
        prtype = 1 | (prtype & DATA_NOT_NULL);
    }
    DType { m_type: mtype, len, pr_type: prtype, mb_min_len: 0, mb_max_len: 0 }
}

/// `dtype_read_for_order_and_null_size`: the 4-byte type info of the
/// < 4.1.x format (`data_client_default_charset_coll` is 0).
pub fn dtype_read_for_order_and_null_size(buf: &[u8]) -> DType {
    let mtype = u16::from(buf[0] & 63);
    let mut prtype = usize::from(buf[1]);
    if buf[0] & 128 != 0 {
        prtype |= DATA_BINARY_TYPE;
    }
    let len = u16::from_be_bytes([buf[2], buf[3]]);
    DType { m_type: mtype, len, pr_type: prtype, mb_min_len: 0, mb_max_len: 0 }
}

/// `dtype_get_sql_null_size`.
fn dtype_get_sql_null_size(t: &DType, comp: bool) -> usize {
    dtype_get_fixed_size_low(
        t.m_type,
        t.pr_type as u32,
        t.len as usize,
        t.mb_min_len,
        t.mb_max_len,
        comp,
    )
}

/// The `DATA_BINARY` type `dtuple_set_types_binary` gives every field.
const BINARY: DType = DType {
    m_type: DATA_BINARY as u16,
    len: 0,
    pr_type: 0,
    mb_min_len: 0,
    mb_max_len: 0,
};

fn binary_field(data: Vec<u8>) -> DField {
    let len = data.len();
    DField { data, len, ext: false, dtype: BINARY }
}

// ---------------------------------------------------------------------------
// Building ibuf tuples.

/// `ibuf_entry_build`: the tuple to insert into the ibuf tree for the
/// secondary index `entry` of `index`, to be inserted into page
/// `page_no` of `space`.
pub fn ibuf_entry_build(
    index: &IndexDef,
    entry: &DTuple,
    space: SpaceId,
    page_no: PageNo,
) -> DTuple {
    let n_fields = entry.n_fields;
    let mut tuple = DTuple::new(n_fields + 4);
    tuple.fields[0] = binary_field(space.to_be_bytes().to_vec());
    tuple.fields[1] = binary_field(vec![0]);
    tuple.fields[2] = binary_field(page_no.to_be_bytes().to_vec());
    let mut types = Vec::with_capacity(
        n_fields * DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE + usize::from(index.comp),
    );
    if index.comp {
        // The compact format indicator.
        types.push(0);
    }
    for i in 0..n_fields {
        let ef = &entry.fields[i];
        let mut f = ef.clone();
        f.dtype = BINARY;
        tuple.fields[i + 4] = f;
        // Prefix index columns of fixed-length columns are of fixed
        // length: store the fixed length of the index field.
        let fixed_len = index.fields.get(i).map_or(0, |f| f.fixed_len);
        types.extend_from_slice(&dtype_new_store_for_order_and_null_size(
            &ef.dtype,
            usize::from(fixed_len),
        ));
    }
    if index.restore {
        let last = types.len() - DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE;
        types[last + 4] |= RESTORE_FIELD;
    }
    tuple.fields[3] = binary_field(types);
    tuple
}

/// `ibuf_new_search_tuple_build`: the (space, marker, page) prefix of
/// the >= 4.1.x records for a page.
pub fn ibuf_new_search_tuple_build(space: SpaceId, page_no: PageNo) -> DTuple {
    let mut tuple = DTuple::new(3);
    tuple.fields[0] = binary_field(space.to_be_bytes().to_vec());
    tuple.fields[1] = binary_field(vec![0]);
    tuple.fields[2] = binary_field(page_no.to_be_bytes().to_vec());
    tuple
}

/// `ibuf_search_tuple_build`: the page-number prefix of the < 4.1.x
/// records for a page (space 0 only).
pub fn ibuf_search_tuple_build(page_no: PageNo) -> DTuple {
    let mut tuple = DTuple::new(1);
    tuple.fields[0] = binary_field(page_no.to_be_bytes().to_vec());
    tuple
}

// ---------------------------------------------------------------------------
// Reading ibuf records.

/// The format of an ibuf record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IbufRecFormat {
    /// The < 4.1.x format (page number, 4-byte type infos).
    Old,
    /// The >= 4.1.x format; `comp` if the index page is COMPACT.
    New {
        /// The buffered entry is for a COMPACT index page.
        comp: bool,
    },
}

/// A parsed ibuf record: borrowed fields of a record on an ibuf tree
/// page.
#[derive(Debug)]
pub struct IbufRec<'a> {
    b: &'a [u8],
    rec: usize,
    offsets: RecOffsets,
}

impl<'a> IbufRec<'a> {
    /// The ibuf record at `rec` of the page (or buffer) `b`.
    pub fn new(b: &'a [u8], rec: usize) -> Result<Self, DbErr> {
        if rec_get_n_fields_old(b, rec) <= 2 {
            return Err(DbErr::Corruption);
        }
        let offsets = rec_get_offsets(b, rec, &ibuf_index(), usize::MAX)?;
        Ok(IbufRec { b, rec, offsets })
    }

    /// The number of fields.
    pub fn n_fields(&self) -> usize {
        self.offsets.n_fields()
    }

    /// Field `n`: `None` for SQL NULL.
    pub fn field(&self, n: usize) -> Option<&'a [u8]> {
        rec_get_nth_field(self.b, self.rec, &self.offsets, n)
    }

    /// Field `n` with its length (`UNIV_SQL_NULL` for SQL NULL).
    fn field_len(&self, n: usize) -> (&'a [u8], usize) {
        match self.field(n) {
            Some(f) => (f, f.len()),
            None => (&[], UNIV_SQL_NULL),
        }
    }

    /// The record format (from the length of field 1).
    pub fn format(&self) -> Result<IbufRecFormat, DbErr> {
        let marker = self.field(1).ok_or(DbErr::Corruption)?;
        if marker.len() != 1 {
            return Ok(IbufRecFormat::Old);
        }
        if marker[0] != 0 || self.n_fields() <= 4 {
            return Err(DbErr::Corruption);
        }
        let types = self.field(3).ok_or(DbErr::Corruption)?;
        match types.len() % DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE {
            0 => Ok(IbufRecFormat::New { comp: false }),
            1 => Ok(IbufRecFormat::New { comp: true }),
            _ => Err(DbErr::Corruption),
        }
    }

    /// `ibuf_rec_get_page_no`.
    pub fn page_no(&self) -> Result<PageNo, DbErr> {
        let marker = self.field(1).ok_or(DbErr::Corruption)?;
        let f = if marker.len() == 1 { self.field(2) } else { self.field(0) };
        let f: [u8; 4] = f
            .ok_or(DbErr::Corruption)?
            .try_into()
            .map_err(|_| DbErr::Corruption)?;
        Ok(u32::from_be_bytes(f))
    }

    /// `ibuf_rec_get_space`: 0 for the < 4.1.x format.
    pub fn space(&self) -> Result<SpaceId, DbErr> {
        let marker = self.field(1).ok_or(DbErr::Corruption)?;
        if marker.len() != 1 {
            return Ok(0);
        }
        let f: [u8; 4] = self
            .field(0)
            .ok_or(DbErr::Corruption)?
            .try_into()
            .map_err(|_| DbErr::Corruption)?;
        Ok(u32::from_be_bytes(f))
    }

    /// `(space, page_no)`.
    pub fn space_page(&self) -> Result<(SpaceId, PageNo), DbErr> {
        Ok((self.space()?, self.page_no()?))
    }

    /// The number of buffered entry fields and their type infos (without
    /// the compact marker).
    fn entry_types(
        &self,
    ) -> Result<(usize, Vec<DType>, IbufRecFormat), DbErr> {
        let format = self.format()?;
        match format {
            IbufRecFormat::Old => {
                let n = self.n_fields() - 2;
                let types = self.field(1).ok_or(DbErr::Corruption)?;
                if types.len() != n * DATA_ORDER_NULL_TYPE_BUF_SIZE {
                    return Err(DbErr::Corruption);
                }
                let t = types
                    .chunks(DATA_ORDER_NULL_TYPE_BUF_SIZE)
                    .map(dtype_read_for_order_and_null_size)
                    .collect();
                Ok((n, t, format))
            }
            IbufRecFormat::New { comp } => {
                let n = self.n_fields() - 4;
                let mut types = self.field(3).ok_or(DbErr::Corruption)?;
                if comp {
                    if types[0] != 0 {
                        return Err(DbErr::Corruption);
                    }
                    types = &types[1..];
                }
                if types.len() != n * DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE {
                    return Err(DbErr::Corruption);
                }
                let t = types
                    .chunks(DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE)
                    .map(dtype_new_read_for_order_and_null_size)
                    .collect();
                Ok((n, t, format))
            }
        }
    }

    /// `ibuf_build_entry_from_ibuf_rec`: the secondary index entry
    /// buffered in this record, and the dummy index that describes it
    /// (`ibuf_dummy_index_create` + `ibuf_dummy_index_add_col`).
    pub fn build_entry(&self) -> Result<(DTuple, IndexDef), DbErr> {
        let (n, types, format) = self.entry_types()?;
        let first = match format {
            IbufRecFormat::Old => 2,
            IbufRecFormat::New { .. } => 4,
        };
        let comp = matches!(format, IbufRecFormat::New { comp: true });
        let mut tuple = DTuple::new(n);
        let mut fields = Vec::with_capacity(n);
        for (i, t) in types.into_iter().enumerate() {
            let (data, len) = self.field_len(first + i);
            tuple.fields[i] = DField {
                data: data.to_vec(),
                len,
                ext: false,
                dtype: t.clone(),
            };
            fields.push(dummy_field(&t, len, comp));
        }
        // ibuf_dummy_index_create: a non-clustered index of the table
        // IBUF_DUMMY in space 0. (The < 4.1.x format adds no columns in
        // 1.0.6; a REDUNDANT page needs none, so the same fields do.)
        let mut index = IndexDef::new(0, 0, 0, comp, 0, n, fields);
        index.restore = format != IbufRecFormat::Old
            && self.field(3).is_some_and(|t| {
                let last = t.len() - DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE;
                t[last + 4] & RESTORE_FIELD != 0
            });
        tuple.n_fields_cmp = index.n_unique_in_tree();
        Ok((tuple, index))
    }

    /// `ibuf_rec_get_volume`: the space the buffered entry takes as an
    /// index record, plus an upper limit of its page directory share. The
    /// entry doesn't say which format its page has, so this counts the larger
    /// slots of the prefix format.
    pub fn volume(&self) -> Result<usize, DbErr> {
        let (n, types, format) = self.entry_types()?;
        let first = match format {
            IbufRecFormat::New { comp: true } => {
                let (entry, dummy) = self.build_entry()?;
                return Ok(rec_get_converted_size(&dummy, &entry, 0)?
                    + page_dir_calc_reserved_space_low(
                        PAGE_DIR_PREFIX_SLOT_SIZE,
                        1,
                    ));
            }
            IbufRecFormat::Old => 2,
            IbufRecFormat::New { comp: false } => 4,
        };
        let mut data_size = 0;
        for (i, t) in types.iter().enumerate() {
            let (_, len) = self.field_len(first + i);
            data_size += if len == UNIV_SQL_NULL {
                dtype_get_sql_null_size(t, false)
            } else {
                len
            };
        }
        Ok(data_size
            + rec_get_converted_extra_size(data_size, n, 0)
            + page_dir_calc_reserved_space_low(PAGE_DIR_PREFIX_SLOT_SIZE, 1))
    }
}

/// `ibuf_dummy_index_add_col`: a column of type `t` added with
/// `dict_index_add_col(.., prefix_len = len)`, where `len` is the length
/// of the field in this entry (`UNIV_SQL_NULL` for NULL).
fn dummy_field(t: &DType, len: usize, comp: bool) -> FieldDef {
    let mut fixed = dtype_get_fixed_size_low(
        t.m_type,
        t.pr_type as u32,
        t.len as usize,
        t.mb_min_len,
        t.mb_max_len,
        comp,
    );
    // `prefix_len` is the entry's data length (a ulint in 1.0.6).
    let prefix = len as u64 & 0xFFFF_FFFF;
    if prefix != 0 && fixed as u64 > prefix {
        fixed = prefix as usize;
    }
    if fixed > REC_MAX_INDEX_COL_LEN {
        fixed = 0;
    }
    FieldDef {
        mtype: t.m_type,
        prtype: t.pr_type as u32,
        col_len: t.len,
        fixed_len: fixed as u16,
        prefix_len: 0,
        mbminlen: 0,
        mbmaxlen: 0,
        key: None,
    }
}

/// [`IbufRec::build_entry`] for the record at `rec` of `b`.
pub fn ibuf_build_entry_from_ibuf_rec(
    b: &[u8],
    rec: usize,
) -> Result<(DTuple, IndexDef), DbErr> {
    IbufRec::new(b, rec)?.build_entry()
}

/// [`IbufRec::volume`] for the record at `rec` of `b`.
pub fn ibuf_rec_get_volume(b: &[u8], rec: usize) -> Result<usize, DbErr> {
    IbufRec::new(b, rec)?.volume()
}

/// `(space, page_no)` of the record at `rec` of `b`.
pub fn ibuf_rec_get_space_page(
    b: &[u8],
    rec: usize,
) -> Result<(SpaceId, PageNo), DbErr> {
    IbufRec::new(b, rec)?.space_page()
}
