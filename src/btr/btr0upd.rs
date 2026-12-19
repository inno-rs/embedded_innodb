//! Update vectors and the parts of `row/row0upd.c` the B-tree needs to
//! update records: the update vector (`upd_t`), the in-place test
//! (`row_upd_changes_field_size_or_external`), the in-place update
//! (`row_upd_rec_in_place`), building the new index entry
//! (`row_rec_to_index_entry` + `row_upd_index_replace_new_col_vals_index_pos`)
//! and writing the system columns.

use crate::{
    data::data0types::{
        DATA_CLIENT_TYPE_MASK, DATA_ROLL_PTR, DATA_ROLL_PTR_LEN, DATA_SYS,
        DATA_TRX_ID, DATA_TRX_ID_LEN, DField, DTuple,
    },
    innodb::innodb0types::{DbErr, TrxId, UNIV_SQL_NULL},
    rem::{
        rem0rec::{
            RecOffsets, rec_get_info_bits, rec_get_nth_field,
            rec_set_info_bits, rec_set_nth_field,
        },
        rem0types::{IndexDef, dtype_get_fixed_size_low},
    },
};

/// `roll_ptr_t`: the 7-byte undo log record pointer, as a `u64`.
pub type RollPtr = u64;

/// `upd_field_t`: a new value for one field.
#[derive(Clone, Debug)]
pub struct UpdField {
    /// `field_no`: the field position in the index.
    pub field_no: usize,
    /// `new_val`.
    pub new_val: DField,
    /// `orig_len`: the original length of the locally stored part of an
    /// externally stored column, or 0.
    pub orig_len: usize,
}

/// `upd_t`: an update vector, with field numbers that are positions in
/// the index being updated.
#[derive(Clone, Debug, Default)]
pub struct Upd {
    /// `info_bits`: the new info bits of the record.
    pub info_bits: usize,
    /// `fields`.
    pub fields: Vec<UpdField>,
}

impl Upd {
    /// `upd_get_field_by_field_no`.
    pub fn field_by_field_no(&self, no: usize) -> Option<&UpdField> {
        self.fields.iter().find(|f| f.field_no == no)
    }
}

/// `dict_index_get_sys_col_pos`: the position of the `DATA_TRX_ID` or
/// `DATA_ROLL_PTR` column in a clustered index.
pub fn dict_index_get_sys_col_pos(
    index: &IndexDef,
    type_: usize,
) -> Option<usize> {
    index.fields.iter().position(|f| {
        f.mtype as usize == DATA_SYS
            && f.prtype as usize & DATA_CLIENT_TYPE_MASK == type_
    })
}

/// `row_upd_changes_field_size_or_external`: whether the update changes
/// the stored size of a field or involves an externally stored field,
/// so that it cannot be done in place.
pub fn row_upd_changes_field_size_or_external(
    index: &IndexDef,
    offsets: &RecOffsets,
    update: &Upd,
) -> bool {
    let comp = index.comp;
    update.fields.iter().any(|uf| {
        let new_val = &uf.new_val;
        let mut new_len = new_val.len;
        if new_len == UNIV_SQL_NULL && !comp {
            // A NULL in a REDUNDANT record occupies the column's
            // fixed size (`dict_col_get_sql_null_size`).
            let f = index.field(uf.field_no);
            new_len = dtype_get_fixed_size_low(
                f.mtype,
                f.prtype,
                f.col_len as usize,
                f.mbminlen as usize,
                f.mbmaxlen as usize,
                false,
            );
        }
        let mut old_len = offsets.nth_size(uf.field_no);
        if comp && offsets.nth_sql_null(uf.field_no) {
            // An SQL NULL takes no bytes in a COMPACT record but an
            // empty string does: not the same size.
            old_len = UNIV_SQL_NULL;
        }
        new_val.ext || old_len != new_len || offsets.nth_extern(uf.field_no)
    })
}

/// `row_upd_rec_in_place`: applies the update vector (which must not
/// change any field size) to the record.
pub fn row_upd_rec_in_place(
    b: &mut [u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
    update: &Upd,
) -> Result<(), DbErr> {
    rec_set_info_bits(b, rec, index.comp, update.info_bits as u8);
    for uf in &update.fields {
        let v = &uf.new_val;
        let data = (v.len != UNIV_SQL_NULL).then(|| &v.data[..v.len]);
        rec_set_nth_field(b, rec, offsets, uf.field_no, data)?;
    }
    Ok(())
}

/// `row_rec_to_index_entry(ROW_COPY_DATA)`: the record as an index entry
/// (with the externally stored flags), and the number of externally
/// stored fields.
pub fn row_rec_to_index_entry(
    b: &[u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
) -> (DTuple, usize) {
    let n = offsets.n_fields();
    let mut t = DTuple::new(n);
    t.info_bits = rec_get_info_bits(b, rec, index.comp) as usize;
    let mut n_ext = 0;
    for i in 0..n {
        let f = &mut t.fields[i];
        if let Some(fd) = index.fields.get(i) {
            f.dtype = fd.dtype();
        }
        match rec_get_nth_field(b, rec, offsets, i) {
            Some(d) => {
                f.data = d.to_vec();
                f.len = d.len();
            }
            None => {
                f.data = Vec::new();
                f.len = UNIV_SQL_NULL;
            }
        }
        if offsets.nth_extern(i) {
            f.ext = true;
            n_ext += 1;
        }
    }
    (t, n_ext)
}

/// `row_upd_index_replace_new_col_vals_index_pos(order_only = FALSE)`:
/// replaces the updated fields of `entry`; column prefix fields get the
/// prefix of the new value.
pub fn row_upd_index_replace_new_col_vals_index_pos(
    entry: &mut DTuple,
    index: &IndexDef,
    update: &Upd,
) {
    entry.info_bits = update.info_bits;
    for i in 0..index.n_fields() {
        let Some(uf) = update.field_by_field_no(i) else { continue };
        let field = index.field(i);
        let dst = &mut entry.fields[i];
        let v = &uf.new_val;
        dst.ext = v.ext;
        if v.len == UNIV_SQL_NULL {
            dst.data = Vec::new();
            dst.len = UNIV_SQL_NULL;
            continue;
        }
        let mut len = v.len;
        if field.prefix_len > 0 && !v.ext {
            // `dtype_get_at_most_n_mbchars`: for single-byte character
            // sets and binary types the prefix is a byte prefix.
            // TODO(btr): multi-byte character prefixes need the charset.
            len = len.min(field.prefix_len as usize);
        }
        dst.data = v.data[..len].to_vec();
        dst.len = len;
    }
}

/// `trx_write_trx_id`.
pub fn trx_write_trx_id(dst: &mut [u8], id: TrxId) {
    dst[..DATA_TRX_ID_LEN]
        .copy_from_slice(&id.0.to_be_bytes()[8 - DATA_TRX_ID_LEN..]);
}

/// `trx_write_roll_ptr`.
pub fn trx_write_roll_ptr(dst: &mut [u8], roll_ptr: RollPtr) {
    dst[..DATA_ROLL_PTR_LEN]
        .copy_from_slice(&roll_ptr.to_be_bytes()[8 - DATA_ROLL_PTR_LEN..]);
}

/// `row_upd_rec_sys_fields`: writes the transaction id and roll pointer
/// into a clustered index record.
pub fn row_upd_rec_sys_fields(
    b: &mut [u8],
    rec: usize,
    index: &IndexDef,
    offsets: &RecOffsets,
    trx_id: TrxId,
    roll_ptr: RollPtr,
) -> Result<(), DbErr> {
    let pos = dict_index_get_sys_col_pos(index, DATA_TRX_ID)
        .ok_or(DbErr::Corruption)?;
    let (start, len) = offsets.nth(pos);
    if len != Some(DATA_TRX_ID_LEN) {
        return Err(DbErr::Corruption);
    }
    let off = rec + start;
    trx_write_trx_id(&mut b[off..], trx_id);
    trx_write_roll_ptr(&mut b[off + DATA_TRX_ID_LEN..], roll_ptr);
    Ok(())
}

/// `row_upd_index_entry_sys_field`.
pub fn row_upd_index_entry_sys_field(
    entry: &mut DTuple,
    index: &IndexDef,
    type_: usize,
    val: u64,
) {
    let Some(pos) = dict_index_get_sys_col_pos(index, type_) else { return };
    let f = &mut entry.fields[pos];
    if type_ == DATA_TRX_ID {
        f.data.resize(DATA_TRX_ID_LEN, 0);
        f.len = DATA_TRX_ID_LEN;
        trx_write_trx_id(&mut f.data, TrxId(val));
    } else {
        debug_assert_eq!(type_, DATA_ROLL_PTR);
        f.data.resize(DATA_ROLL_PTR_LEN, 0);
        f.len = DATA_ROLL_PTR_LEN;
        trx_write_roll_ptr(&mut f.data, val);
    }
}

/// `row_upd_write_sys_vals_to_log`: the system column values of a
/// clustered index change as logged (position of `DB_TRX_ID`, roll
/// pointer, trx id).
pub fn upd_sys_vals(
    index: &IndexDef,
    trx_id: TrxId,
    roll_ptr: RollPtr,
) -> crate::log::log0recv::SysVals {
    let mut rp = [0u8; DATA_ROLL_PTR_LEN];
    trx_write_roll_ptr(&mut rp, roll_ptr);
    crate::log::log0recv::SysVals {
        pos: dict_index_get_sys_col_pos(index, DATA_TRX_ID).unwrap_or(0)
            as u32,
        roll_ptr: rp,
        trx_id: trx_id.0,
    }
}

/// The dummy system values 1.0.6 logs for secondary index updates
/// (`btr_cur_update_in_place_log`).
pub fn upd_sys_vals_dummy() -> crate::log::log0recv::SysVals {
    crate::log::log0recv::SysVals {
        pos: 0,
        roll_ptr: [0; DATA_ROLL_PTR_LEN],
        trx_id: 0,
    }
}

/// `row_upd_index_write_log`: the update vector as logged.
pub fn upd_log_vector(update: &Upd) -> crate::log::log0recv::UpdVector {
    crate::log::log0recv::UpdVector {
        info_bits: update.info_bits as u8,
        fields: update
            .fields
            .iter()
            .map(|uf| crate::log::log0recv::UpdField {
                field_no: uf.field_no as u32,
                data: (uf.new_val.len != UNIV_SQL_NULL)
                    .then(|| uf.new_val.data[..uf.new_val.len].to_vec()),
            })
            .collect(),
    }
}
