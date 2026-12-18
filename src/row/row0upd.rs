//! Updates of rows (`row/row0upd.c`).
//!
//! The update vector type ([`Upd`]) and the record-level helpers the
//! B-tree needs live in [`btr0upd`](crate::btr::btr0upd); this module
//! has the row-level parts.

use crate::{
    data::data0types::{DField, DTuple},
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    rem::rem0rec::BTR_EXTERN_FIELD_REF_SIZE,
    row::{
        row0ext::ExternRead, row0row::dtype_get_at_most_n_mbchars,
        row0types::RowIndex,
    },
};

pub use crate::btr::btr0upd::{Upd, UpdField};

/// `row_upd_index_replace_new_col_val`: writes the new value of `uf` to
/// `dfield`, field `pos` of an entry of `index`, taking a column prefix
/// if the field is one and rebuilding the original local part of an
/// externally stored column from an undo record value (`orig_len`).
pub fn row_upd_index_replace_new_col_val(
    dfield: &mut DField,
    index: &RowIndex,
    pos: usize,
    uf: &UpdField,
    ext: &mut Option<&mut dyn ExternRead>,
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
            let ext = ext.as_mut().ok_or(DbErr::Corruption)?;
            data = ext.ext_prefix(&data, prefix_len)?;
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
pub fn row_upd_index_replace_new_col_vals_index_pos(
    entry: &mut DTuple,
    index: &RowIndex,
    update: &Upd,
    order_only: bool,
    mut ext: Option<&mut dyn ExternRead>,
) -> Result<(), DbErr> {
    entry.info_bits = update.info_bits;
    let n = if order_only { index.n_unique() } else { index.n_fields() };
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
