//! General row routines (`row/row0row.c`): building index entries from
//! rows and rows from clustered index records, row references, the
//! system columns, and allocating row ids.

use std::ops::Deref;

use crate::{
    btr::{btr0io::BtrIo, btr0pcur::BtrPcur},
    data::data0types::{
        DATA_ROLL_PTR, DATA_ROLL_PTR_LEN, DATA_ROW_ID, DATA_ROW_ID_LEN,
        DATA_TRX_ID, DATA_TRX_ID_LEN, DTuple,
    },
    dict::dict0boot::DICT_HDR_ROW_ID_WRITE_MARGIN,
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    mtr::mtr0stop::Stop,
    page::{page0cur::PAGE_CUR_LE, page0page::page_rec_is_infimum},
    rem::{
        rem0key::trim_restore,
        rem0rec::BTR_EXTERN_FIELD_REF_SIZE,
        rem0types::{DICT_UNIVERSAL, IndexDef},
    },
    row::{
        row0ext::{ExternRead, RowExt},
        row0key::Values,
        row0types::{RecCopy, RowIndex, RowTable, dfield_bytes, set_field},
        row0upd::Upd,
    },
    ut::ut0sync::Mutex,
};

pub use crate::data::data0type::dtype_get_at_most_n_mbchars;

/// `row_build_index_entry`: the entry of `index` for `row` (a tuple of
/// all table columns, indexed by column number). Column prefixes are cut;
/// for a secondary index, externally stored columns are replaced by their
/// prefixes from `ext`. The key fields of an index with normalised keys
/// are encoded. Returns `None` if a needed prefix is not available (the
/// BLOB is not written yet) or a value can't be in the column.
pub fn row_build_index_entry(
    row: &DTuple,
    ext: Option<&RowExt>,
    index: &RowIndex,
) -> Option<DTuple> {
    let mut entry = index.entry_template();
    row_set_index_entry(row, ext, index, &mut entry)?;
    Some(entry)
}

/// [`row_build_index_entry`] in `entry`, which was one of this index before,
/// or is a new one ([`RowIndex::entry_template`]). After `None` it is one that
/// can only be set again.
pub(crate) fn row_set_index_entry(
    row: &DTuple,
    ext: Option<&RowExt>,
    index: &RowIndex,
    entry: &mut DTuple,
) -> Option<()> {
    // Externally stored columns of the clustered index are handled at a higher
    // level.
    let ext = ext.filter(|_| {
        index.def.type_ & DICT_UNIVERSAL != 0 || !index.is_clust()
    });
    row_set_index_entry_of(index, entry, |col_no| {
        let from = &row.fields[col_no];
        let v = dfield_bytes(from);
        match ext.and_then(|e| e.lookup(col_no)) {
            // dfield_set_data clears the external flag.
            Some(e) if v.is_some() => Some((Some(e?), false)),
            _ => Some((v, from.ext)),
        }
    })
}

/// [`row_set_index_entry`] of the row whose columns `value` returns: each one
/// with its external flag, or `None` if the entry can't be made.
pub(crate) fn row_set_index_entry_of<V: Deref<Target = [u8]>>(
    index: &RowIndex,
    entry: &mut DTuple,
    value: impl Fn(usize) -> Option<(Option<V>, bool)>,
) -> Option<()> {
    let restore_pos = index.restore_pos();
    let mut restore = match restore_pos {
        Some(pos) => std::mem::take(&mut entry.fields[pos].data),
        None => Vec::new(),
    };
    restore.clear();
    for i in 0..index.n_fields() {
        let (v, mut is_ext) = value(index.col_no(i))?;
        let mut v = v.as_deref();
        let prefix_len = index.prefix_len(i);
        if let Some(data) = &mut v {
            let mut len = data.len();
            if is_ext {
                assert!(len >= BTR_EXTERN_FIELD_REF_SIZE);
                len -= BTR_EXTERN_FIELD_REF_SIZE;
                // A local part shorter than any index prefix is either empty,
                // or the whole value with its reference, from the undo log.
                // 1.0.6 fails `ut_a` for the latter.
                assert!(prefix_len <= len || len > 0 || index.is_clust());
            }
            if prefix_len > 0 {
                let col = index.dict.fields[i].col();
                let n = dtype_get_at_most_n_mbchars(
                    col.prtype,
                    col.mbminlen,
                    col.mbmaxlen,
                    prefix_len,
                    len,
                    data,
                );
                // dfield_set_len clears the external flag.
                *data = &data[..n];
                is_ext = false;
            }
        }
        let f = &mut entry.fields[i];
        index.set_stored_field(i, v, &mut restore, f).ok()?;
        f.ext = is_ext && index.keys.get(i).is_none();
    }
    if let Some(pos) = restore_pos {
        trim_restore(&mut restore);
        let f = &mut entry.fields[pos];
        f.len = restore.len();
        f.data = restore;
    }
    Some(())
}

/// [`row_build_index_entry`] for the row whose record in the clustered index
/// has `values`, all of them in the record, with the new ones of `update`.
pub(crate) fn row_build_index_entry_of_rec(
    table: &RowTable,
    values: &Values<'_>,
    update: Option<&Upd>,
    index: &RowIndex,
) -> Option<DTuple> {
    let mut entry = index.entry_template();
    row_set_index_entry_of(index, &mut entry, |col_no| {
        let pos = table.clust_pos(col_no)?;
        let v = match update.and_then(|u| u.field_by_field_no(pos)) {
            Some(new) => dfield_bytes(&new.new_val),
            None => values.get(pos).ok()?,
        };
        Some((v, false))
    })?;
    Some(entry)
}

/// `row_build` (`ROW_COPY_DATA`): the row of a clustered index record,
/// with its info bits. Externally stored columns keep their local part
/// (with the BLOB pointer) and the external flag. With `reader`, also the
/// prefixes of the externally stored columns that are ordering columns of
/// some index ([`RowExt`]).
pub(crate) fn try_row_build(
    table: &RowTable,
    rec: &RecCopy,
    reader: Option<&mut dyn ExternRead>,
) -> Result<(DTuple, Option<RowExt>), Stop> {
    let index = table.clust();
    let mut row = table.row_template();
    row.info_bits = rec.info_bits() as usize;
    let mut ext_cols = Vec::new();
    let values = index.values(rec)?;
    for i in 0..index.n_fields() {
        let col_no = index.col_no(i);
        let f = &mut row.fields[col_no];
        if index.prefix_len(i) == 0 {
            match values.get(i)? {
                Some(d) => {
                    f.data = d.to_vec();
                    f.len = d.len();
                }
                None => {
                    f.data.clear();
                    f.len = UNIV_SQL_NULL;
                }
            }
        }
        if rec.is_ext(i) {
            f.ext = true;
            if table.dict.cols[col_no].ord_part {
                ext_cols.push(col_no);
            }
        }
    }
    let ext = match reader {
        Some(r) if !ext_cols.is_empty() => {
            Some(RowExt::create(&ext_cols, &row, r)?)
        }
        _ => None,
    };
    Ok((row, ext))
}

/// `row_rec_to_index_entry` (`ROW_COPY_DATA`): the record as an entry
/// typed with the index field types, with its info bits: the stored
/// fields, not the column values. Returns the number of externally stored
/// fields too.
pub fn row_rec_to_index_entry(
    rec: &RecCopy,
    index: &RowIndex,
) -> (DTuple, usize) {
    let n = rec.n_fields();
    let mut n_ext = 0;
    let mut fields = Vec::with_capacity(n);
    for i in 0..n {
        let dtype = index.stored_dtype(i);
        let mut f = match rec.field(i) {
            Some(d) => crate::row::row0types::data_field(dtype, d),
            None => crate::row::row0types::null_field(dtype),
        };
        if rec.is_ext(i) {
            f.ext = true;
            n_ext += 1;
        }
        fields.push(f);
    }
    let mut t = DTuple {
        info_bits: rec.info_bits() as usize,
        n_fields: n,
        n_fields_cmp: index.n_unique_in_tree().min(n),
        fields,
    };
    t.n_fields_cmp = t.n_fields_cmp.min(t.n_fields);
    (t, n_ext)
}

/// Cuts `f` to the clustered index column prefix of field `i`.
fn cut_to_clust_prefix(
    clust: &RowIndex,
    i: usize,
    f: &mut crate::data::data0types::DField,
) {
    let prefix = clust.prefix_len(i);
    if prefix > 0 && f.len != UNIV_SQL_NULL {
        let col = clust.dict.fields[i].col();
        let n = dtype_get_at_most_n_mbchars(
            col.prtype,
            col.mbminlen,
            col.mbmaxlen,
            prefix,
            f.len,
            &f.data,
        );
        f.len = n;
        f.data.truncate(n);
    }
}

/// `row_build_row_ref`: the clustered index key (its `n_unique` fields)
/// of the secondary index record `rec` of `index`.
pub fn row_build_row_ref(
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
) -> Result<DTuple, DbErr> {
    let clust = table.clust();
    let ref_len = clust.n_unique();
    let mut fields = Vec::with_capacity(ref_len);
    let mut values = None;
    for i in 0..ref_len {
        let pos = index
            .dict
            .nth_field_pos(&clust.dict, i)
            .ok_or(DbErr::Corruption)?;
        if clust.keys.get(i) == index.keys.get(pos)
            && clust.prefix_len(i) == index.prefix_len(pos)
        {
            // Stored the same way in both.
            let dtype = clust.stored_dtype(i);
            fields.push(match rec.field(pos) {
                Some(d) => crate::row::row0types::data_field(dtype, d),
                None => crate::row::row0types::null_field(dtype),
            });
            continue;
        }
        if values.is_none() {
            values =
                Some(index.value_tuple(index.n_fields(), |i| rec.field(i))?);
        }
        let mut f = values.as_ref().expect("set").fields[pos].clone();
        cut_to_clust_prefix(clust, i, &mut f);
        fields.push(clust.stored_field(
            i,
            dfield_bytes(&f),
            &mut Vec::new(),
        )?);
    }
    Ok(crate::row::row0types::tuple_of(fields))
}

/// `row_build_row_ref_from_row`: the clustered index key of `row`.
pub fn row_build_row_ref_from_row(
    table: &RowTable,
    row: &DTuple,
) -> Result<DTuple, DbErr> {
    let clust = table.clust();
    let ref_len = clust.n_unique();
    let mut fields = Vec::with_capacity(ref_len);
    for i in 0..ref_len {
        let col_no = clust.col_no(i);
        let mut f = row.fields[col_no].clone();
        f.ext = false;
        cut_to_clust_prefix(clust, i, &mut f);
        fields.push(clust.stored_field(
            i,
            dfield_bytes(&f),
            &mut Vec::new(),
        )?);
    }
    Ok(crate::row::row0types::tuple_of(fields))
}

/// Reads a big-endian unsigned integer of up to 8 bytes.
pub fn mach_read_be(b: &[u8]) -> u64 {
    b.iter().fold(0u64, |v, &x| v << 8 | x as u64)
}

/// The low `n` bytes of `v`, big-endian (`mach_write_to_n`).
pub fn mach_write_be(v: u64, n: usize) -> Vec<u8> {
    v.to_be_bytes()[8 - n..].to_vec()
}

/// `row_get_rec_trx_id`: `DB_TRX_ID` of a clustered index record.
pub fn row_get_rec_trx_id(
    table: &RowTable,
    rec: &RecCopy,
) -> Result<u64, DbErr> {
    let pos = table.clust_sys_pos(DATA_TRX_ID).ok_or(DbErr::Corruption)?;
    let f = rec.field(pos).ok_or(DbErr::Corruption)?;
    if f.len() != DATA_TRX_ID_LEN {
        return Err(DbErr::Corruption);
    }
    Ok(mach_read_be(f))
}

/// `row_get_rec_roll_ptr`: `DB_ROLL_PTR` of a clustered index record.
pub fn row_get_rec_roll_ptr(
    table: &RowTable,
    rec: &RecCopy,
) -> Result<u64, DbErr> {
    let pos = table.clust_sys_pos(DATA_ROLL_PTR).ok_or(DbErr::Corruption)?;
    let f = rec.field(pos).ok_or(DbErr::Corruption)?;
    if f.len() != DATA_ROLL_PTR_LEN {
        return Err(DbErr::Corruption);
    }
    Ok(mach_read_be(f))
}

/// Writes system column `ty` (`DATA_ROW_ID`, `DATA_TRX_ID` or
/// `DATA_ROLL_PTR`) of a row tuple.
pub fn row_set_sys_col(
    table: &RowTable,
    row: &mut DTuple,
    ty: usize,
    val: u64,
) {
    let n = match ty {
        DATA_ROW_ID => DATA_ROW_ID_LEN,
        DATA_TRX_ID => DATA_TRX_ID_LEN,
        _ => DATA_ROLL_PTR_LEN,
    };
    let f = &mut row.fields[table.sys_col_no(ty)];
    set_field(f, Some(&val.to_be_bytes()[8 - n..]));
    f.ext = false;
}

/// `row_search_index_entry`: positions `pcur` with `PAGE_CUR_LE` on
/// `entry` and tells whether a record equal in all the fields the entry
/// compares was found. If it stops, `io` keeps some latches, and the caller has
/// to end the mini-transaction.
pub(crate) fn try_search_index_entry<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    entry: &DTuple,
    latch_mode: usize,
    pcur: &mut BtrPcur,
) -> Result<bool, Stop> {
    pcur.try_open(io, index, entry, PAGE_CUR_LE, latch_mode)?;
    Ok(!page_rec_is_infimum(pcur.rec())
        && pcur.low_match() == entry.n_fields_cmp)
}

/// [`try_search_index_entry`] for the tests, which can wait.
#[cfg(test)]
pub(crate) async fn row_search_index_entry<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    entry: &DTuple,
    latch_mode: usize,
    pcur: &mut BtrPcur,
) -> Result<bool, DbErr> {
    pcur.open(io, index, entry, PAGE_CUR_LE, latch_mode).await?;
    Ok(!page_rec_is_infimum(pcur.rec())
        && pcur.low_match() == entry.n_fields_cmp)
}

/// The bytes of a field as an [`UndoField`](crate::trx::trx0rec::UndoField).
pub fn undo_field_of(
    data: Option<&[u8]>,
    ext: bool,
) -> crate::trx::trx0rec::UndoField<'_> {
    use crate::trx::trx0rec::UndoField;
    match data {
        None => UndoField::null(),
        Some(d) if ext => UndoField::ext(d),
        Some(d) => UndoField::new(d),
    }
}

/// The unique key fields (`n_unique`) of a clustered index entry as undo
/// fields (the row reference of an insert undo record).
pub fn entry_ref_undo_fields<'a>(
    entry: &'a DTuple,
    n_unique: usize,
) -> impl Iterator<Item = crate::trx::trx0rec::UndoField<'a>> {
    entry.fields[..n_unique]
        .iter()
        .map(|f| undo_field_of(dfield_bytes(f), false))
}

/// The row id counter (`dict_sys->row_id`), flushed to the dictionary
/// header every `DICT_HDR_ROW_ID_WRITE_MARGIN` ids.
pub struct RowIdAlloc {
    next: Mutex<u64>,
    #[allow(clippy::type_complexity)]
    flush: Option<Box<dyn Fn(u64) -> Result<(), DbErr> + Send + Sync>>,
}

impl std::fmt::Debug for RowIdAlloc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowIdAlloc").field("next", &*self.next.lock()).finish()
    }
}

impl RowIdAlloc {
    /// A counter starting at `start` (`dict_boot_row_id` of the stored
    /// value at startup); `flush` writes the header
    /// (`dict_hdr_flush_row_id`).
    #[allow(clippy::type_complexity)]
    pub fn new(
        start: u64,
        flush: Option<Box<dyn Fn(u64) -> Result<(), DbErr> + Send + Sync>>,
    ) -> Self {
        RowIdAlloc { next: Mutex::new(start), flush }
    }

    /// `dict_sys_get_new_row_id`.
    pub fn next(&self) -> Result<u64, DbErr> {
        let mut g = self.next.lock();
        let id = *g;
        if id.is_multiple_of(DICT_HDR_ROW_ID_WRITE_MARGIN)
            && let Some(f) = &self.flush
        {
            f(id)?;
        }
        *g += 1;
        Ok(id)
    }

    /// The next id that will be assigned.
    pub fn peek(&self) -> u64 {
        *self.next.lock()
    }
}
