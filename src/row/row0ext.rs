//! Caching of externally stored column prefixes (`row/row0ext.c`).
//!
//! When a secondary index is built on a prefix of a column that the
//! clustered index stores externally, the index entry needs the first
//! `REC_MAX_INDEX_COL_LEN` bytes of the column. [`RowExt`] fetches them
//! once per row.

use crate::{
    btr::{
        btr0blob::{
            btr_copy_externally_stored_field,
            btr_copy_externally_stored_field_prefix,
        },
        btr0io::BtrIo,
    },
    buf::pool::runtime::BoxFuture,
    data::data0types::DTuple,
    innodb::innodb0types::DbErr,
    rem::rem0types::IndexDef,
    rem::rem0types::REC_MAX_INDEX_COL_LEN,
    row::row0types::dfield_bytes,
};

/// Reads externally stored columns (`btr_copy_externally_stored_field*`).
pub trait ExternRead: Send {
    /// `btr_copy_externally_stored_field_prefix`: the first `len` bytes
    /// of the column whose locally stored part, ending with the 20-byte
    /// reference, is `local`.
    fn ext_prefix<'a>(
        &'a mut self,
        local: &'a [u8],
        len: usize,
    ) -> BoxFuture<'a, Result<Vec<u8>, DbErr>>;

    /// `btr_copy_externally_stored_field`: the whole column.
    fn ext_full<'a>(
        &'a mut self,
        local: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, DbErr>>;
}

/// [`ExternRead`] on the BLOB pages of a B-tree.
pub struct BtrExtern<'a, IO: BtrIo + ?Sized> {
    /// The page access.
    pub io: &'a mut IO,
    /// The clustered index the columns belong to.
    pub index: &'a IndexDef,
}

impl<IO: BtrIo + ?Sized> ExternRead for BtrExtern<'_, IO> {
    fn ext_prefix<'a>(
        &'a mut self,
        local: &'a [u8],
        len: usize,
    ) -> BoxFuture<'a, Result<Vec<u8>, DbErr>> {
        Box::pin(async move {
            if ext_ref_is_zero(local) {
                return Ok(Vec::new());
            }
            btr_copy_externally_stored_field_prefix(
                self.io, self.index, len, local,
            )
            .await
        })
    }

    fn ext_full<'a>(
        &'a mut self,
        local: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, DbErr>> {
        Box::pin(btr_copy_externally_stored_field(self.io, self.index, local))
    }
}

/// `row_ext_t`: the prefixes of the externally stored ordering columns
/// of a row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowExt {
    /// The column numbers (`ext->ext`).
    pub cols: Vec<usize>,
    /// The prefixes; `None` where the BLOB pointer is not set yet or the
    /// column could not be read (`field_ref_zero` in the reference).
    pub bufs: Vec<Option<Vec<u8>>>,
}

/// Is the 20-byte BLOB pointer at the end of `local` all zero?
pub fn ext_ref_is_zero(local: &[u8]) -> bool {
    local.len() < crate::rem::rem0rec::BTR_EXTERN_FIELD_REF_SIZE
        || local
            [local.len() - crate::rem::rem0rec::BTR_EXTERN_FIELD_REF_SIZE..]
            .iter()
            .all(|&b| b == 0)
}

use crate::rem::rem0rec::BTR_EXTERN_FIELD_REF_SIZE;

impl RowExt {
    /// `row_ext_create`: fetches the prefixes of the columns `cols` of
    /// `row` (which must be externally stored in `row`).
    pub async fn create(
        cols: &[usize],
        row: &DTuple,
        reader: &mut dyn ExternRead,
    ) -> Result<Self, DbErr> {
        let mut bufs = Vec::with_capacity(cols.len());
        for &c in cols {
            let f = &row.fields[c];
            debug_assert!(f.ext);
            let local = dfield_bytes(f).ok_or_else(|| {
                eprintln!("CORRUPT {}:{}", file!(), line!());
                DbErr::Corruption
            })?;
            // row_ext_cache_fill
            if ext_ref_is_zero(local) {
                // The BLOB pointer is not set: the record was written and
                // the server crashed before its BLOB pages were (the
                // update and the BLOB writes are separate
                // mini-transactions), and the rollback of the recovered
                // transaction builds its index entries. A REDUNDANT or
                // COMPACT record holds a local prefix of
                // REC_MAX_INDEX_COL_LEN bytes, enough for any column
                // prefix index: use it (InnoDB 5.5 builds no cache for
                // these formats; 1.0.6 fails `ut_a(entry)` in
                // `row_undo_mod_upd_exist_sec`).
                let n = local.len() - BTR_EXTERN_FIELD_REF_SIZE;
                bufs.push(
                    (n >= REC_MAX_INDEX_COL_LEN).then(|| local[..n].to_vec()),
                );
                continue;
            }
            let p = reader.ext_prefix(local, REC_MAX_INDEX_COL_LEN).await?;
            bufs.push(if p.is_empty() { None } else { Some(p) });
        }
        Ok(RowExt { cols: cols.to_vec(), bufs })
    }

    /// `row_ext_lookup`: `None` if `col_no` is not cached here,
    /// `Some(None)` if its prefix is unavailable, else the prefix.
    pub fn lookup(&self, col_no: usize) -> Option<Option<&[u8]>> {
        let i = self.cols.iter().position(|&c| c == col_no)?;
        Some(self.bufs[i].as_deref())
    }
}
