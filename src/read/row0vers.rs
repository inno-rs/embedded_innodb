//! Building old versions of clustered index records from the undo logs
//! (`row/row0vers.c`, `trx_undo_prev_version_build` in `trx/trx0rec.c`).
//!
//! The transaction subsystem walks the version chain through the roll
//! pointers and decodes the undo records; the row layer, through
//! [`VersionBuilder`], reads the system columns of a record version and
//! applies an update undo record to it (`row_upd_rec_in_place`, or a
//! rebuild when the sizes or the external storage change).

use crate::{
    innodb::innodb0types::DbErr,
    mtr::mtr0stop::Stop,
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
}

/// `trx_purge_update_undo_must_exist`.
fn undo_must_exist(sys: &TrxSys, trx_id: u64) -> Result<(), DbErr> {
    let view = &sys.state().purge_view;
    if view.as_ref().is_some_and(|v| v.sees_trx_id(trx_id)) {
        return Err(DbErr::MissingHistory);
    }
    Ok(())
}

/// `trx_undo_get_undo_rec`: the undo record that `roll_ptr` points to, or
/// `DbErr::MissingHistory` if purge may already have removed it (the purge view
/// sees `trx_id`). It doesn't need the purge latch.
pub(crate) fn try_get_undo_rec(
    sys: &TrxSys,
    roll_ptr: RollPtr,
    trx_id: u64,
) -> Result<Vec<u8>, Stop> {
    let undo = sys.try_undo_rec(roll_ptr);
    // Only now: purge sets its view before it removes the first record that the
    // view allows. So if the record may not be removed yet, it was there.
    undo_must_exist(sys, trx_id)?;
    undo
}

/// `trx_undo_prev_version_build`: the version of a clustered index record
/// before `rec`, or `None` if `rec` is the version that inserted the row, or if
/// purge may have removed the undo record: then nobody needs the version any
/// more.
pub(crate) fn try_prev_version<V: VersionBuilder>(
    sys: &TrxSys,
    builder: &mut V,
    rec: &V::Rec,
) -> Result<Option<V::Rec>, Stop> {
    match prev_version_build(sys, builder, rec) {
        Err(Stop::Failed(DbErr::MissingHistory)) => Ok(None),
        r => r,
    }
}

/// [`try_prev_version`], but it is an error if purge may have removed the undo
/// record.
pub(crate) fn prev_version_build<V: VersionBuilder>(
    sys: &TrxSys,
    builder: &mut V,
    rec: &V::Rec,
) -> Result<Option<V::Rec>, Stop> {
    let roll_ptr = builder.roll_ptr(rec);
    if RollPtr::u64_is_insert(roll_ptr) {
        return Ok(None);
    }
    let roll_ptr = RollPtr::from_u64(roll_ptr);
    let undo = try_get_undo_rec(sys, roll_ptr, builder.trx_id(rec))?;
    Ok(Some(version_before(builder, rec, &undo)?))
}

/// The version before `rec`, which has the undo record `undo`.
fn version_before<V: VersionBuilder>(
    builder: &mut V,
    rec: &V::Rec,
    undo: &[u8],
) -> Result<V::Rec, DbErr> {
    let parsed = trx_undo_rec_parse(undo, builder.n_unique())?;
    if parsed.pars.rec_type == TRX_UNDO_INSERT_REC
        || parsed.pars.table_id != builder.table_id()
    {
        return Err(DbErr::Corruption);
    }
    builder.apply_undo(rec, &parsed)
}

/// What [`older_version`] ends with.
pub(crate) enum Older<R> {
    /// The version, or `None` if the row did not exist in the view (it was
    /// inserted later).
    Found(Option<R>),
    /// It has to wait for the undo record of this version, and then can go on
    /// from there, if the caller has the row latched all the time, or the
    /// version is of a transaction that has ended.
    Stops(R, Stop),
}

/// `row_vers_build_for_consistent_read` for the tests, which can wait: the
/// version of the clustered index record `version` that `view` sees, or `None`
/// if the row did not exist in the view (it was inserted later). Call it when
/// `view.changes_visible(DB_TRX_ID)` is false. The row is latched.
#[cfg(test)]
pub(crate) async fn row_vers_build_for_consistent_read<V: VersionBuilder>(
    sys: &TrxSys,
    builder: &mut V,
    mut version: V::Rec,
    view: &ReadView,
) -> Result<Option<V::Rec>, DbErr> {
    let mut kept = crate::mtr::mtr0stop::Got::Nothing;
    loop {
        let older = older_version(sys, builder, version, view);
        drop(kept);
        match older? {
            Older::Found(v) => return Ok(v),
            Older::Stops(v, stop) => {
                (kept, version) = (sys.io().wait_for(stop).await?, v);
            }
        }
    }
}

/// The version before `version` that `view` sees. The row is latched, and
/// `version` is one of its versions that the view doesn't see.
pub(crate) fn older_version<V: VersionBuilder>(
    sys: &TrxSys,
    builder: &mut V,
    mut version: V::Rec,
    view: &ReadView,
) -> Result<Older<V::Rec>, DbErr> {
    let mut trx_id = builder.trx_id(&version);
    loop {
        let roll_ptr = builder.roll_ptr(&version);
        // A cursor view sees its creator's changes made before the view
        // was created.
        if view.view_type == ReadViewType::HighGranularity
            && view.creator_trx_id == trx_id
        {
            match sys.try_undo_rec(RollPtr::from_u64(roll_ptr)) {
                Ok(undo)
                    if view.undo_no > trx_undo_rec_get_undo_no(&undo)? =>
                {
                    return Ok(Older::Found(Some(version)));
                }
                Ok(_) => {}
                Err(stop) => return Ok(Older::Stops(version, stop)),
            }
        }
        if RollPtr::u64_is_insert(roll_ptr) {
            return Ok(Older::Found(None));
        }
        let roll_ptr = RollPtr::from_u64(roll_ptr);
        let undo = match try_get_undo_rec(sys, roll_ptr, trx_id) {
            Ok(undo) => undo,
            Err(Stop::Failed(e)) => return Err(e),
            Err(stop) => return Ok(Older::Stops(version, stop)),
        };
        version = version_before(builder, &version, &undo)?;
        trx_id = builder.trx_id(&version);
        if view.sees_trx_id(trx_id) {
            return Ok(Older::Found(Some(version)));
        }
    }
}
