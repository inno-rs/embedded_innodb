//! Building old versions of clustered index records from the undo logs
//! (`row/row0vers.c`, `trx_undo_prev_version_build` in `trx/trx0rec.c`).
//!
//! The transaction subsystem walks the version chain through the roll
//! pointers and decodes the undo records; the row layer, through
//! [`VersionBuilder`], reads the system columns of a record version and
//! applies an update undo record to it (`row_upd_rec_in_place`, or a
//! rebuild when the sizes or the external storage change).

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    innodb::innodb0types::DbErr,
    read::read0read::{ReadView, ReadViewType},
    trx::{
        trx0rec::{
            RollPtr, TRX_UNDO_INSERT_REC, UndoRec, trx_undo_rec_get_undo_no,
            trx_undo_rec_parse,
        },
        trx0sys::TrxSys,
    },
};

/// The row layer's view of versions of clustered index records of one
/// index.
pub trait VersionBuilder {
    /// A record version (for example an owned copy of the record bytes
    /// with its offsets).
    type Rec;

    /// The table id the undo records must carry.
    fn table_id(&self) -> u64;

    /// `dict_index_get_n_unique` of the clustered index.
    fn n_unique(&self) -> usize;

    /// `DB_TRX_ID` of a version (`row_get_rec_trx_id`).
    fn trx_id(&self, rec: &Self::Rec) -> u64;

    /// `DB_ROLL_PTR` of a version (`row_get_rec_roll_ptr`).
    fn roll_ptr(&self, rec: &Self::Rec) -> u64;

    /// The previous version: `rec` with the old values of the update undo
    /// record `undo` applied (`trx_undo_update_rec_get_update`): the old
    /// field values in `undo.update` (empty for a delete mark),
    /// `DB_TRX_ID = undo.trx_id`, `DB_ROLL_PTR = undo.roll_ptr` and the
    /// info bits `undo.info_bits`. A field
    /// stored externally in `rec` that the update does not touch stays
    /// external.
    fn apply_undo(
        &mut self,
        rec: &Self::Rec,
        undo: &UndoRec<'_>,
    ) -> Result<Self::Rec, DbErr>;

    /// A copy of a version (`rec_copy`).
    fn copy(&self, rec: &Self::Rec) -> Self::Rec;
}

/// `trx_undo_get_undo_rec`: the undo record that `roll_ptr` points to,
/// or `DbErr::MissingHistory` if purge may already have removed it (the
/// purge view sees `trx_id`).
pub async fn trx_undo_get_undo_rec(
    sys: &TrxSys,
    roll_ptr: u64,
    trx_id: u64,
) -> Result<Vec<u8>, DbErr> {
    // Purge must not go on between the check and the read, or the undo page
    // could belong to somebody else by then.
    let _latch = sys.shared.purge_latch.read().await;
    // trx_purge_update_undo_must_exist
    if let Some(pv) = sys.state().purge_view.clone()
        && pv.sees_trx_id(trx_id)
    {
        return Err(DbErr::MissingHistory);
    }
    sys.undo_rec(RollPtr::from_u64(roll_ptr)).await
}

/// `trx_undo_prev_version_build`: the version of a clustered index record
/// before `rec`, or `None` if `rec` is the version that inserted the row.
pub async fn trx_undo_prev_version_build<V: VersionBuilder>(
    sys: &TrxSys,
    builder: &mut V,
    rec: &V::Rec,
) -> Result<Option<V::Rec>, DbErr> {
    let roll_ptr = builder.roll_ptr(rec);
    if RollPtr::u64_is_insert(roll_ptr) {
        return Ok(None);
    }
    let undo =
        trx_undo_get_undo_rec(sys, roll_ptr, builder.trx_id(rec)).await?;
    let parsed = trx_undo_rec_parse(&undo, builder.n_unique())?;
    if parsed.pars.rec_type == TRX_UNDO_INSERT_REC
        || parsed.pars.table_id != builder.table_id()
    {
        return Err(DbErr::Corruption);
    }
    builder.apply_undo(rec, &parsed).map(Some)
}

/// `row_vers_build_for_consistent_read`: the version of the clustered
/// index record `rec` that `view` sees, or `None` if the row did not
/// exist in the view (it was inserted later). Call it when
/// `view.changes_visible(DB_TRX_ID)` is false.
pub async fn row_vers_build_for_consistent_read<V: VersionBuilder>(
    sys: &TrxSys,
    builder: &mut V,
    rec: &V::Rec,
    view: &ReadView,
) -> Result<Option<V::Rec>, DbErr> {
    let mut version = builder.copy(rec);
    let mut trx_id = builder.trx_id(&version);
    loop {
        // A cursor view sees its creator's changes made before the view
        // was created.
        if view.view_type == ReadViewType::HighGranularity
            && view.creator_trx_id == trx_id
        {
            let undo = sys
                .undo_rec(RollPtr::from_u64(builder.roll_ptr(&version)))
                .await?;
            if view.undo_no > trx_undo_rec_get_undo_no(&undo)? {
                return Ok(Some(version));
            }
        }
        let prev = trx_undo_prev_version_build(sys, builder, &version).await;
        #[cfg(test)]
        if prev.is_err() && is_planted(Plant::UnreadableVersionSkipped) {
            return Ok(None);
        }
        let Some(prev) = prev? else {
            return Ok(None);
        };
        trx_id = builder.trx_id(&prev);
        if view.sees_trx_id(trx_id) {
            return Ok(Some(prev));
        }
        version = prev;
    }
}
