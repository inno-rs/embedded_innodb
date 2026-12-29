//! Versions of clustered index records (`row/row0vers.c`, and
//! `trx_undo_prev_version_build` of `trx/trx0rec.c` on the row side).
//!
//! [`ClustVersions`] implements the transaction system's
//! [`VersionBuilder`]: it reads the system columns of a clustered index
//! record and applies an update undo record to it. On top of the version
//! chain this module answers the questions of the lock system
//! ([`try_impl_x_locked`]), consistent reads
//! ([`VersionWait`]) and purge
//! ([`try_old_has_index_entry`]).

use crate::{
    btr::{btr0io::BtrIo, btr0pcur::BtrPcur, btr0types::BTR_SEARCH_LEAF},
    data::data0types::{DATA_BINARY, DTuple},
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    mtr::mtr0stop::Stop,
    page::page0page::page_rec_is_user_rec,
    read::{
        read0read::ReadView,
        row0vers::{
            Older, VersionBuilder, older_version, prev_version_build,
            try_prev_version,
        },
    },
    rem::rem0cmp::{cmp_dtuple_rec, cmp_rec_rec_with_match},
    row::{
        row0ext::{BtrExtern, ext_ref_is_empty},
        row0row::{
            row_build_index_entry, row_build_row_ref, row_get_rec_roll_ptr,
            row_get_rec_trx_id, row_rec_to_index_entry, try_row_build,
            try_search_index_entry,
        },
        row0types::{RecCopy, RowIndex, RowTable},
        row0upd::{
            row_upd_from_undo,
            row_upd_index_replace_new_col_vals_index_pos_no_ext,
        },
    },
    trx::{trx0rec::UndoRec, trx0sys::TrxSys},
};
#[cfg(all(test, innodb_shuttle))]
use crate::{row::row0shuttle_tests, tests::test0shuttle::bug_is_planted};

/// The record under `pcur`, whose page is latched, if it is a user record.
pub(crate) fn held_user_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    pcur: &BtrPcur,
) -> Result<Option<RecCopy>, DbErr> {
    if !page_rec_is_user_rec(pcur.rec()) {
        return Ok(None);
    }
    let p = io.held(pcur.page())?;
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
}

/// `row_get_clust_rec`: the clustered index record of the secondary
/// index record `rec`, if it exists, and the cursor of the search. It
/// stays latched in the current mini-transaction, also if nothing is found.
/// If this stops, `io` keeps some latches.
pub(crate) fn try_get_clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
    latch_mode: usize,
) -> Result<(Option<RecCopy>, BtrPcur), Stop> {
    let clust = table.clust();
    let r = row_build_row_ref(table, index, rec)?;
    let mut pcur = BtrPcur::new(&clust.def);
    if !try_search_index_entry(io, &clust.def, &r, latch_mode, &mut pcur)? {
        return Ok((None, pcur));
    }
    let c = held_user_rec(io, clust, &pcur)?.ok_or(DbErr::Corruption)?;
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
#[cfg(test)]
pub async fn row_vers_impl_x_locked<IO: BtrIo + ?Sized>(
    io: &mut IO,
    sys: &TrxSys,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
) -> Result<Option<u64>, DbErr> {
    let find = |io: &mut IO| try_impl_x_locked(io, sys, table, index, rec);
    crate::fut::fut0fut::waiting(io, find).await
}

/// [`row_vers_impl_x_locked`] without waiting. If it stops, `io` keeps some
/// latches.
pub(crate) fn try_impl_x_locked<IO: BtrIo + ?Sized>(
    io: &mut IO,
    sys: &TrxSys,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
) -> Result<Option<u64>, Stop> {
    let (clust_rec, mut pcur) =
        try_get_clust_rec(io, table, index, rec, BTR_SEARCH_LEAF)?;
    let holder = match clust_rec {
        Some(c) => impl_x_locked_by(io, sys, table, index, rec, c)?,
        None => None,
    };
    pcur.release_leaf(io)?;
    Ok(holder)
}

/// [`row_vers_impl_x_locked`] with the clustered index record, whose leaf
/// is latched.
fn impl_x_locked_by<IO: BtrIo + ?Sized>(
    io: &mut IO,
    sys: &TrxSys,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
    clust_rec: RecCopy,
) -> Result<Option<u64>, Stop> {
    let trx_id = row_get_rec_trx_id(table, &clust_rec)?;
    if !sys.trx_is_active(trx_id) {
        return Ok(None);
    }
    let rec_del = rec.is_deleted();
    let mut builder = ClustVersions { table };
    let mut version = clust_rec;
    loop {
        let Some(prev) = try_prev_version(sys, &mut builder, &version)? else {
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
        let mut ext = BtrExtern { io, index: &table.clust().def };
        let (row, rext) = try_row_build(table, &prev, Some(&mut ext))?;
        let Some(mut entry) =
            row_build_index_entry(&row, rext.as_ref(), index)
        else {
            return Err(DbErr::Corruption.into());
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

/// A search that waits for an undo page to build an old version of a row. It
/// has released all its latches by then, comes back to the row, and goes on
/// where it was, if it can.
#[derive(Debug, Default)]
pub(crate) struct VersionWait {
    /// The version whose undo record comes next.
    version: Option<RecCopy>,
}

impl VersionWait {
    /// `row_vers_build_for_consistent_read` for a caller that has the leaf of
    /// `rec` latched, and whose transaction has `view`. If it stops, the caller
    /// has to release its latches, to wait, and to come back to the row.
    pub(crate) fn find(
        &mut self,
        sys: &TrxSys,
        table: &RowTable,
        rec: &RecCopy,
        view: &ReadView,
    ) -> Result<Option<RecCopy>, Stop> {
        let kept = self.version.take();
        let from = kept
            .filter(|v| is_same_row(table.clust(), v, rec))
            .unwrap_or_else(|| rec.clone());
        let mut b = ClustVersions { table };
        match older_version(sys, &mut b, from, view)? {
            Older::Found(v) => Ok(v),
            Older::Stops(version, stop) => {
                // The row is latched. So if the transaction of the version has
                // ended by now, it has committed, and nobody can take the
                // version back. Its undo record stays, because `view` doesn't
                // see the transaction, and purge knows the view. A rollback of
                // one that is still active would take the version and its undo
                // record away. Then the search begins again with the row.
                let stays =
                    !sys.trx_is_active(row_get_rec_trx_id(table, &version)?);
                #[cfg(all(test, innodb_shuttle))]
                let stays = stays
                    || bug_is_planted(row0shuttle_tests::ACTIVE_VERSION_KEPT);
                self.version = stays.then_some(version);
                Err(stop)
            }
        }
    }
}

/// What a dirty read takes for the row whose newest version is `rec`: the
/// newest version with whole values. Another transaction can be storing or
/// freeing a long value of `rec`, in many steps, and the row was there before.
/// Between any two of them, the reference of the value has no length. `None`:
/// there is no row, because that version is deleted, or there was none before.
///
/// The caller has the leaf of `rec` latched. As long as a value isn't whole,
/// its transaction is active, so purge removes neither the version before nor
/// its values. Purge itself only frees values of deleted rows here. After this
/// has stopped, the caller comes back to the row, which can be whole by then.
pub(crate) fn newest_whole_version(
    sys: &TrxSys,
    table: &RowTable,
    mut rec: RecCopy,
) -> Result<Option<RecCopy>, Stop> {
    let has_part = |rec: &RecCopy| {
        rec.any_ext()
            && (0..rec.n_fields()).any(|i| {
                rec.is_ext(i) && rec.field(i).is_some_and(ext_ref_is_empty)
            })
    };
    while !rec.is_deleted() {
        if !has_part(&rec) {
            return Ok(Some(rec));
        }
        let before =
            prev_version_build(sys, &mut ClustVersions { table }, &rec)?;
        let Some(before) = before else { break };
        rec = before;
    }
    Ok(None)
}

/// Whether `a` and `b` are versions of the same row of the clustered index
/// `clust`.
fn is_same_row(clust: &RowIndex, a: &RecCopy, b: &RecCopy) -> bool {
    let (mut fields, mut bytes) = (0, 0);
    cmp_rec_rec_with_match(
        &a.buf,
        a.origin,
        &a.offsets,
        &b.buf,
        b.origin,
        &b.offsets,
        &clust.def,
        &mut fields,
        &mut bytes,
    );
    fields >= clust.n_unique()
}

/// `row_vers_old_has_index_entry`: does the clustered index record `rec`
/// (if `also_curr`) or one of its versions visible to the purge view
/// (that is, not yet purgeable) need the secondary index entry `ientry`
/// (equal by all fields) in an undeleted state? If it stops,
/// `io` keeps some latches.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_old_has_index_entry<IO: BtrIo + ?Sized>(
    io: &mut IO,
    also_curr: bool,
    sys: &TrxSys,
    table: &RowTable,
    rec: &RecCopy,
    index: &RowIndex,
    ientry: &DTuple,
) -> Result<bool, Stop> {
    if also_curr && vers_needs_entry(io, table, index, ientry, rec)? {
        return Ok(true);
    }
    let mut builder = ClustVersions { table };
    let mut version = rec.clone();
    loop {
        // In 1.0.6 any error ends the version chain (it returns FALSE). But
        // a version that can't be read may need the entry.
        let Some(prev) = try_prev_version(sys, &mut builder, &version)? else {
            return Ok(false);
        };
        if vers_needs_entry(io, table, index, ientry, &prev)? {
            return Ok(true);
        }
        version = prev;
    }
}

/// Does the version `r` need the secondary index entry `ientry`?
fn vers_needs_entry<IO: BtrIo + ?Sized>(
    io: &mut IO,
    table: &RowTable,
    index: &RowIndex,
    ientry: &DTuple,
    r: &RecCopy,
) -> Result<bool, Stop> {
    if r.is_deleted() {
        return Ok(false);
    }
    let mut ext = BtrExtern { io, index: &table.clust().def };
    let (row, rext) = try_row_build(table, r, Some(&mut ext))?;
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
