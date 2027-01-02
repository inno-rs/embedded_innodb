//! Updates of rows (`row/row0upd.c`).
//!
//! The update vector type ([`Upd`]) and the record-level helpers the
//! B-tree needs live in [`btr0upd`](crate::btr::btr0upd); this module
//! has the row-level parts.

use std::borrow::Cow;

use crate::{
    data::data0types::{DField, DTuple},
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    mtr::mtr0stop::Stop,
    rem::rem0rec::BTR_EXTERN_FIELD_REF_SIZE,
    row::{
        row0ext::{ExternRead, RowExt},
        row0row::dtype_get_at_most_n_mbchars,
        row0types::{RowIndex, RowTable},
    },
};

pub use crate::btr::btr0upd::{Upd, UpdField};

/// `row_upd_index_replace_new_col_val`: writes the new value of `uf` to
/// `dfield`, field `pos` of an entry of `index`, taking a column prefix
/// if the field is one and rebuilding the original local part of an
/// externally stored column from an undo record value (`orig_len`).
pub(crate) fn row_upd_index_replace_new_col_val(
    dfield: &mut DField,
    index: &RowIndex,
    pos: usize,
    uf: &UpdField,
    ext: &mut Option<&mut dyn ExternRead>,
) -> Result<(), Stop> {
    let fetched = match fetch_prefix_len(index, pos, uf) {
        Some(prefix_len) => {
            let ext = ext.as_mut().ok_or(DbErr::Corruption)?;
            let v = &uf.new_val;
            Some(ext.ext_prefix(&v.data[..v.len], prefix_len)?)
        }
        None => None,
    };
    Ok(replace_new_col_val(dfield, index, pos, uf, fetched)?)
}

/// The prefix length to fetch from the externally stored column of `uf`
/// if the new value of field `pos` is a column prefix whose locally
/// stored part is too short.
fn fetch_prefix_len(
    index: &RowIndex,
    pos: usize,
    uf: &UpdField,
) -> Option<usize> {
    let v = &uf.new_val;
    if v.len == UNIV_SQL_NULL {
        return None;
    }
    let prefix_len = index.prefix_len(pos);
    (prefix_len > 0 && v.ext && v.len < prefix_len + BTR_EXTERN_FIELD_REF_SIZE)
        .then_some(prefix_len)
}

/// [`row_upd_index_replace_new_col_val`] with the prefix already fetched
/// (`fetched`, needed iff [`fetch_prefix_len`] says so).
fn replace_new_col_val(
    dfield: &mut DField,
    index: &RowIndex,
    pos: usize,
    uf: &UpdField,
    fetched: Option<Vec<u8>>,
) -> Result<(), DbErr> {
    let dtype = dfield.dtype.clone();
    *dfield = uf.new_val.clone();
    dfield.dtype = dtype;
    if dfield.len == UNIV_SQL_NULL {
        return Ok(());
    }
    let len = dfield.len;
    let prefix_len = index.prefix_len(pos);
    if prefix_len > 0 {
        let fetch_ext =
            dfield.ext && len < prefix_len + BTR_EXTERN_FIELD_REF_SIZE;
        let mut data = dfield.data[..len].to_vec();
        if fetch_ext {
            data = fetched.ok_or(DbErr::Corruption)?;
        }
        let col = index.dict.fields[pos].col();
        let n = dtype_get_at_most_n_mbchars(
            col.prtype,
            col.mbminlen,
            col.mbmaxlen,
            prefix_len,
            data.len(),
            &data,
        );
        data.truncate(n);
        dfield.len = data.len();
        dfield.data = data;
        dfield.ext = false;
        return Ok(());
    }
    match uf.orig_len {
        0 => {}
        BTR_EXTERN_FIELD_REF_SIZE => {
            let d = dfield.data[len - BTR_EXTERN_FIELD_REF_SIZE..len].to_vec();
            dfield.data = d;
            dfield.len = BTR_EXTERN_FIELD_REF_SIZE;
            dfield.ext = true;
        }
        orig => {
            if orig <= BTR_EXTERN_FIELD_REF_SIZE || len < orig {
                return Err(DbErr::Corruption);
            }
            let mut buf =
                dfield.data[..orig - BTR_EXTERN_FIELD_REF_SIZE].to_vec();
            buf.extend_from_slice(
                &dfield.data[len - BTR_EXTERN_FIELD_REF_SIZE..len],
            );
            dfield.len = orig;
            dfield.data = buf;
            dfield.ext = true;
        }
    }
    Ok(())
}

/// `row_upd_index_replace_new_col_vals_index_pos`: applies `update`
/// (built for `index`, field numbers are positions in it) to `entry`,
/// also its info bits. With `order_only` only the first `n_unique`
/// fields.
pub(crate) fn row_upd_index_replace_new_col_vals_index_pos(
    entry: &mut DTuple,
    index: &RowIndex,
    update: &Upd,
    order_only: bool,
    mut ext: Option<&mut dyn ExternRead>,
) -> Result<(), Stop> {
    entry.info_bits = update.info_bits;
    let n = if order_only { index.n_unique() } else { index.def.n_fields() };
    for i in 0..n {
        if let Some(uf) = update.field_by_field_no(i) {
            row_upd_index_replace_new_col_val(
                &mut entry.fields[i],
                index,
                i,
                uf,
                &mut ext,
            )?;
        }
    }
    Ok(())
}

/// [`row_upd_index_replace_new_col_vals_index_pos`] without access to
/// externally stored columns: an update that needs a column prefix
/// fetched is an error ([`DbErr::Corruption`]).
pub fn row_upd_index_replace_new_col_vals_index_pos_no_ext(
    entry: &mut DTuple,
    index: &RowIndex,
    update: &Upd,
    order_only: bool,
) -> Result<(), DbErr> {
    entry.info_bits = update.info_bits;
    let n = if order_only { index.n_unique() } else { index.def.n_fields() };
    for i in 0..n {
        if let Some(uf) = update.field_by_field_no(i) {
            replace_new_col_val(&mut entry.fields[i], index, i, uf, None)?;
        }
    }
    Ok(())
}

/// `dfield_data_is_binary_equal`.
fn binary_equal(f: &DField, data: Option<&[u8]>) -> bool {
    match data {
        None => f.len == crate::innodb::innodb0types::UNIV_SQL_NULL,
        Some(d) => {
            f.len != crate::innodb::innodb0types::UNIV_SQL_NULL
                && &f.data[..f.len] == d
        }
    }
}

/// `row_upd_build_difference_binary`: the update vector that turns the
/// clustered index record `rec` into `entry` (fields compared as binary
/// strings; `DB_TRX_ID` and `DB_ROLL_PTR` are left out).
pub fn row_upd_build_difference_binary(
    trx_id_pos: usize,
    entry: &DTuple,
    rec: &crate::row::row0types::RecCopy,
) -> Upd {
    let mut upd = Upd::default();
    for i in 0..entry.n_fields {
        if i == trx_id_pos || i == trx_id_pos + 1 {
            continue;
        }
        let f = &entry.fields[i];
        if f.ext != rec.is_ext(i) || !binary_equal(f, rec.field(i)) {
            upd.fields.push(UpdField {
                field_no: i,
                new_val: f.clone(),
                orig_len: 0,
            });
        }
    }
    upd
}

/// `row_upd_build_sec_rec_difference_binary`: the update vector that
/// turns the secondary index record `rec` into `entry`.
pub fn row_upd_build_sec_rec_difference_binary(
    entry: &DTuple,
    rec: &crate::row::row0types::RecCopy,
) -> Upd {
    let mut upd = Upd::default();
    for i in 0..entry.n_fields {
        let f = &entry.fields[i];
        if !binary_equal(f, rec.field(i)) {
            upd.fields.push(UpdField {
                field_no: i,
                new_val: f.clone(),
                orig_len: 0,
            });
        }
    }
    upd
}

/// `trx_undo_update_rec_get_update`: the update vector of an update undo
/// record, for the clustered index of `table`: the old values of the
/// updated fields plus the old `DB_TRX_ID` and `DB_ROLL_PTR`, with the
/// old info bits.
///
/// The values are stored fields, which only differ from column values in
/// the key fields and the restore field. An update never changes a key
/// field of an index with normalised keys (see [`stored_update`]), and
/// changes the restore field only when an insert reuses a delete-marked
/// record (`TRX_UNDO_UPD_DEL_REC`). So the update of a
/// `TRX_UNDO_UPD_EXIST_REC` can be applied to a row as well.
pub fn row_upd_from_undo(
    table: &crate::row::row0types::RowTable,
    undo: &crate::trx::trx0rec::UndoRec<'_>,
) -> Result<Upd, DbErr> {
    use crate::{
        data::data0types::{DATA_ROLL_PTR, DATA_TRX_ID},
        row::row0row::mach_write_be,
    };
    let clust = table.clust();
    let dtype_of = |pos: usize| clust.stored_dtype(pos);
    let mut upd =
        Upd { info_bits: undo.info_bits as usize, fields: Vec::new() };
    for (ty, v, n) in
        [(DATA_TRX_ID, undo.trx_id, 6), (DATA_ROLL_PTR, undo.roll_ptr, 7)]
    {
        let pos = table.clust_sys_pos(ty).ok_or(DbErr::Corruption)?;
        let data = mach_write_be(v, n);
        upd.fields.push(UpdField {
            field_no: pos,
            new_val: DField {
                len: data.len(),
                data,
                ext: false,
                dtype: dtype_of(pos),
            },
            orig_len: 0,
        });
    }
    for (pos, f) in &undo.update {
        if *pos >= clust.def.n_fields() {
            return Err(DbErr::Corruption);
        }
        let new_val = match f.data {
            None => DField {
                data: Vec::new(),
                len: UNIV_SQL_NULL,
                ext: false,
                dtype: dtype_of(*pos),
            },
            Some(d) => DField {
                data: d.to_vec(),
                len: d.len(),
                ext: f.ext,
                dtype: dtype_of(*pos),
            },
        };
        upd.fields.push(UpdField {
            field_no: *pos,
            new_val,
            orig_len: f.orig_len as usize,
        });
    }
    Ok(upd)
}

/// The update of a clustered index record of `clust` in place that sets
/// the column values of `update`, which changes no key column: the same
/// fields without those of the normalised key, whose values stay equal.
pub fn stored_update<'a>(clust: &RowIndex, update: &'a Upd) -> Cow<'a, Upd> {
    let is_key = |uf: &UpdField| uf.field_no < clust.keys.len();
    if !update.fields.iter().any(is_key) {
        return Cow::Borrowed(update);
    }
    let mut stored = update.clone();
    stored.fields.retain(|uf| !is_key(uf));
    Cow::Owned(stored)
}

/// `dfield_datas_are_binary_equal`.
pub fn dfield_datas_are_binary_equal(a: &DField, b: &DField) -> bool {
    a.len == b.len
        && (a.len == UNIV_SQL_NULL || a.data[..a.len] == b.data[..b.len])
}

/// `row_upd_changes_ord_field_binary`: may `update` (on the clustered
/// index) change an ordering field of `index`? `row` is the row before
/// the update, if known.
pub fn row_upd_changes_ord_field_binary(
    table: &crate::row::row0types::RowTable,
    row: Option<&DTuple>,
    index: &RowIndex,
    update: &Upd,
) -> bool {
    row_upd_changes_ord_field_of(table, index, update, |col_no, new| {
        row.is_some_and(|row| {
            dfield_datas_are_binary_equal(&row.fields[col_no], new)
        })
    })
}

/// [`row_upd_changes_ord_field_binary`] of the row that `has` a value in a
/// column or not.
pub(crate) fn row_upd_changes_ord_field_of(
    table: &crate::row::row0types::RowTable,
    index: &RowIndex,
    update: &Upd,
    has: impl Fn(usize, &DField) -> bool,
) -> bool {
    (0..index.n_unique()).any(|i| {
        let col_no = index.col_no(i);
        let Some(col_pos) = table.clust_pos(col_no) else { return false };
        update.fields.iter().any(|uf| {
            uf.field_no == col_pos
                && (index.prefix_len(i) > 0 || !has(col_no, &uf.new_val))
        })
    })
}

/// `row_upd_replace`: applies `update` (on the clustered index) to `row`
/// and returns the prefixes of the externally stored ordering columns.
pub(crate) fn try_row_upd_replace(
    table: &RowTable,
    row: &mut DTuple,
    update: &Upd,
    reader: Option<&mut dyn ExternRead>,
) -> Result<Option<RowExt>, Stop> {
    row.info_bits = update.info_bits;
    let mut ext_cols = Vec::new();
    for col_no in 0..row.n_fields {
        let Some(pos) = table.clust_pos(col_no) else { continue };
        let f = &mut row.fields[col_no];
        if let Some(uf) = update.field_by_field_no(pos) {
            let dtype = f.dtype.clone();
            *f = uf.new_val.clone();
            f.dtype = dtype;
        }
        if f.ext && table.dict.cols[col_no].ord_part {
            ext_cols.push(col_no);
        }
    }
    match reader {
        Some(r) if !ext_cols.is_empty() => {
            Ok(Some(RowExt::create(&ext_cols, row, r)?))
        }
        _ => Ok(None),
    }
}
