//! Versions of clustered index records (`row/row0vers.c`, and
//! `trx_undo_prev_version_build` of `trx/trx0rec.c` on the row side).
//!
//! [`ClustVersions`] implements the transaction system's
//! [`VersionBuilder`]: it reads the system columns of a clustered index
//! record and applies an update undo record to it. On top of the version
//! chain this module answers the questions of the lock system
//! ([`row_vers_impl_x_locked`]), consistent reads
//! ([`row_vers_build_for_consistent_read`]) and purge
//! ([`row_vers_old_has_index_entry`]).

use crate::{
    btr::{btr0io::BtrIo, btr0pcur::BtrPcur, btr0types::BTR_SEARCH_LEAF},
    data::data0types::{DATA_BINARY, DTuple},
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    page::page0page::page_rec_is_user_rec,
    read::{
        read0read::ReadView,
        row0vers::{VersionBuilder, trx_undo_prev_version_build},
    },
    rem::rem0cmp::cmp_dtuple_rec,
    row::{
        row0ext::{BtrExtern, ExternRead},
        row0row::{
            row_build, row_build_index_entry, row_build_row_ref,
            row_get_rec_roll_ptr, row_get_rec_trx_id, row_rec_to_index_entry,
            row_search_index_entry,
        },
        row0types::{RecCopy, RowIndex, RowTable},
        row0upd::{
            row_upd_from_undo,
            row_upd_index_replace_new_col_vals_index_pos_no_ext,
        },
    },
    trx::{trx0rec::UndoRec, trx0sys::TrxSys},
};

/// The record under a positioned persistent cursor, if it is a user
/// record.
pub async fn pcur_user_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    pcur: &BtrPcur,
) -> Result<Option<RecCopy>, DbErr> {
    if !page_rec_is_user_rec(pcur.rec()) {
        return Ok(None);
    }
    let p = io.page(pcur.page().space_id, pcur.page().page_no).await?;
    RecCopy::from_buf(p, pcur.rec(), &index.def).map(Some)
}

/// [`VersionBuilder`] on the clustered index records of a table.
pub struct ClustVersions<'a> {
    /// The table.
    pub table: &'a RowTable,
}

impl VersionBuilder for ClustVersions<'_> {
    type Rec = RecCopy;

    fn table_id(&self) -> u64 {
        self.table.id()
    }

    fn n_unique(&self) -> usize {
        self.table.clust().n_unique()
    }

    fn trx_id(&self, rec: &RecCopy) -> u64 {
        row_get_rec_trx_id(self.table, rec).unwrap_or(0)
    }

    fn roll_ptr(&self, rec: &RecCopy) -> u64 {
        row_get_rec_roll_ptr(self.table, rec).unwrap_or(0)
    }

    fn apply_undo(
        &mut self,
        rec: &RecCopy,
        undo: &UndoRec<'_>,
    ) -> Result<RecCopy, DbErr> {
        let clust = self.table.clust();
        let (mut entry, _) = row_rec_to_index_entry(rec, clust);
        // trx_undo_update_rec_get_update + row_upd_index_replace_new_col_vals
        let upd = row_upd_from_undo(self.table, undo)?;
        row_upd_index_replace_new_col_vals_index_pos_no_ext(
            &mut entry, clust, &upd, false,
        )?;
        let n_ext = entry.fields.iter().filter(|f| f.ext).count();
        RecCopy::from_tuple(&clust.def, &entry, n_ext)
    }

    fn copy(&self, rec: &RecCopy) -> RecCopy {
        rec.clone()
    }
}

/// The version before `rec`, or `None` if there is none or purge may have
/// removed its undo record: then nobody needs it any more.
async fn prev_version(
    sys: &TrxSys,
    builder: &mut ClustVersions<'_>,
    rec: &RecCopy,
) -> Result<Option<RecCopy>, DbErr> {
    match trx_undo_prev_version_build(sys, builder, rec).await {
        Err(DbErr::MissingHistory) => Ok(None),
        r => r,
    }
}

/// `row_get_clust_rec`: the clustered index record of the secondary
/// index record `rec`, if it exists, and the cursor of the search. It
/// stays latched in the current mini-transaction, also if nothing is found.
pub async fn row_get_clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
    latch_mode: usize,
) -> Result<(Option<RecCopy>, BtrPcur), DbErr> {
    let clust = table.clust();
    let r = row_build_row_ref(table, index, rec)?;
    let mut pcur = BtrPcur::new(&clust.def);
    if !row_search_index_entry(io, &clust.def, &r, latch_mode, &mut pcur)
        .await?
    {
        return Ok((None, pcur));
    }
    let c = pcur_user_rec(io, clust, &pcur).await?.ok_or(DbErr::Corruption)?;
    Ok((Some(c), pcur))
}

/// `dtuple_set_types_binary`.
fn set_types_binary(t: &mut DTuple) {
    for f in &mut t.fields {
        f.dtype.m_type = DATA_BINARY as u16;
        f.dtype.pr_type = 0;
    }
}

/// `row_vers_impl_x_locked_off_kernel`: the id of the active transaction
/// that inserted or modified the secondary index record `rec` (it holds
/// an implicit X lock on it), if any.
///
/// Leaves no page of the clustered index latched (1.0.6 uses a
/// mini-transaction of its own): the caller may search that index next, and
/// must not wait for its tree latch with a leaf latched.
pub async fn row_vers_impl_x_locked<IO: BtrIo + ?Sized>(
    io: &mut IO,
    sys: &TrxSys,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
) -> Result<Option<u64>, DbErr> {
    let (clust_rec, mut pcur) =
        row_get_clust_rec(io, table, index, rec, BTR_SEARCH_LEAF).await?;
    let holder = match clust_rec {
        Some(c) => impl_x_locked_by(io, sys, table, index, rec, c).await,
        None => Ok(None),
    };
    pcur.release_leaf(io).await?;
    holder
}

/// [`row_vers_impl_x_locked`] with the clustered index record, whose leaf
/// is latched.
async fn impl_x_locked_by<IO: BtrIo + ?Sized>(
    io: &mut IO,
    sys: &TrxSys,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
    clust_rec: RecCopy,
) -> Result<Option<u64>, DbErr> {
    let trx_id = row_get_rec_trx_id(table, &clust_rec)?;
    if !sys.trx_is_active(trx_id) {
        return Ok(None);
    }
    let rec_del = rec.is_deleted();
    let mut builder = ClustVersions { table };
    let mut version = clust_rec;
    loop {
        let Some(prev) = prev_version(sys, &mut builder, &version).await?
        else {
            // A fresh insert by the active transaction. An entry with a
            // delete mark is of an older row with this key, which purge has
            // still to remove. 1.0.6 overlooks that.
            let modified = !rec_del && sys.trx_is_active(trx_id);
            return Ok(modified.then_some(trx_id));
        };
        let vers_del = prev.is_deleted();
        let prev_trx_id = row_get_rec_trx_id(table, &prev)?;
        if vers_del && trx_id != prev_trx_id {
            // The row was deleted, so an entry without a delete mark is new.
            // 1.0.6 overlooks it.
            let modified = !rec_del && sys.trx_is_active(trx_id);
            return Ok(modified.then_some(trx_id));
        }
        let mut ext = BtrExtern { io: &mut *io, index: &table.clust().def };
        let (row, rext) = row_build(table, &prev, Some(&mut ext)).await?;
        let Some(mut entry) =
            row_build_index_entry(&row, rext.as_ref(), index)
        else {
            return Err(DbErr::Corruption);
        };
        if !sys.trx_is_active(trx_id) {
            return Ok(None);
        }
        let cmp =
            |e: &DTuple| cmp_dtuple_rec(e, &rec.buf, rec.origin, &rec.offsets);
        if cmp(&entry) == 0 {
            if rec_del != vers_del {
                return Ok(Some(trx_id));
            }
            entry.n_fields_cmp = entry.n_fields;
            if !index.def.is_normalized() {
                set_types_binary(&mut entry);
            }
            if cmp(&entry) != 0 {
                return Ok(Some(trx_id));
            }
        } else if !rec_del {
            return Ok(Some(trx_id));
        }
        if trx_id != prev_trx_id {
            return Ok(None);
        }
        version = prev;
    }
}

/// `row_vers_build_for_consistent_read`: the version of the clustered
/// index record `rec` that `view` sees, or `None` if the row did not
/// exist for it.
pub async fn row_vers_build_for_consistent_read(
    sys: &TrxSys,
    table: &RowTable,
    rec: &RecCopy,
    view: &ReadView,
) -> Result<Option<RecCopy>, DbErr> {
    let mut b = ClustVersions { table };
    crate::read::row0vers::row_vers_build_for_consistent_read(
        sys, &mut b, rec, view,
    )
    .await
}

/// `row_vers_old_has_index_entry`: does the clustered index record `rec`
/// (if `also_curr`) or one of its versions visible to the purge view
/// (that is, not yet purgeable) need the secondary index entry `ientry`
/// (equal by all fields) in an undeleted state?
#[allow(clippy::too_many_arguments)]
pub async fn row_vers_old_has_index_entry<IO: BtrIo + ?Sized>(
    io: &mut IO,
    also_curr: bool,
    sys: &TrxSys,
    table: &RowTable,
    rec: &RecCopy,
    index: &RowIndex,
    ientry: &DTuple,
) -> Result<bool, DbErr> {
    let mut ext = BtrExtern { io, index: &table.clust().def };
    if also_curr
        && vers_needs_entry(table, index, ientry, rec, &mut ext).await?
    {
        return Ok(true);
    }
    let mut builder = ClustVersions { table };
    let mut version = rec.clone();
    loop {
        // In 1.0.6 any error ends the version chain (it returns FALSE). But
        // a version that can't be read may need the entry.
        let Some(prev) = prev_version(sys, &mut builder, &version).await?
        else {
            return Ok(false);
        };
        if vers_needs_entry(table, index, ientry, &prev, &mut ext).await? {
            return Ok(true);
        }
        version = prev;
    }
}

/// Does the version `r` need the secondary index entry `ientry`?
async fn vers_needs_entry(
    table: &RowTable,
    index: &RowIndex,
    ientry: &DTuple,
    r: &RecCopy,
    ext: &mut dyn ExternRead,
) -> Result<bool, DbErr> {
    if r.is_deleted() {
        return Ok(false);
    }
    let (row, rext) = row_build(table, r, Some(ext)).await?;
    // If the entry cannot be built (a BLOB is being written), the record
    // cannot need it yet.
    let Some(entry) = row_build_index_entry(&row, rext.as_ref(), index) else {
        return Ok(false);
    };
    Ok(dtuple_coll_eq(index, &entry, ientry))
}

/// `dtuple_coll_cmp(entry, ientry) == 0` on all fields that are compared.
fn dtuple_coll_eq(index: &RowIndex, a: &DTuple, b: &DTuple) -> bool {
    a.n_fields == b.n_fields
        && (0..a.n_fields_cmp).all(|i| {
            let (x, y) = (&a.fields[i], &b.fields[i]);
            let xd = (x.len != UNIV_SQL_NULL).then(|| &x.data[..x.len]);
            let yd = (y.len != UNIV_SQL_NULL).then(|| &y.data[..y.len]);
            crate::rem::rem0cmp::cmp_data_data(
                x.dtype.m_type,
                x.dtype.pr_type as u32,
                xd,
                yd,
            ) == 0
        })
}
