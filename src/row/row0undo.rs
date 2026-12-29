//! Rollback of row operations (`row/row0undo.c`, `row/row0uins.c`,
//! `row/row0umod.c`): [`RowUndoer`] implements the transaction system's
//! [`RowUndo`].
//!
//! A record can be applied again after an error, a drop or a crash. The
//! secondary indexes come first and the clustered index record last, and
//! every step does nothing if it was done before: a removed or marked entry
//! is not found or marked again, a freed BLOB page has left the reference,
//! and a clustered index record that was removed or restored doesn't have
//! the roll pointer of the undo record any more ([`search_clust`]). Only
//! the removal of a delete-marked record, after the undo of an insert that
//! had reused it, isn't repeated. The record stays, as in 1.0.6 after a
//! crash: reads skip it, and the next insert of the key reuses it. The same
//! goes for index entries that are only marked, and that nobody needs any more
//! once the row is back.

use std::sync::Arc;

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    api::api0shuttle_tests::UNDONE_WITH_SHARED_LATCH,
    row::row0shuttle_tests,
    tests::{test0shuttle::bug_is_planted, test0shuttle_disk::pause},
};
use crate::{
    btr::{
        btr0blob::RbCtx,
        btr0cur::{
            BtrTrx, UndoFor, UpdateResult, btr_cur_del_mark_set_sec_rec,
            btr_cur_optimistic_update, btr_cur_pessimistic_update,
        },
        btr0io::BtrIo,
        btr0pcur::BtrPcur,
        btr0types::{
            BTR_KEEP_SYS_FLAG, BTR_MODIFY_LEAF, BTR_NO_LOCKING_FLAG,
            BTR_NO_UNDO_LOG_FLAG,
        },
        btr0upd::RollPtr,
    },
    data::data0types::DTuple,
    dict::{
        dict0adapt::dict_drop_index_tree, dict0dict::DictLatch,
        dict0mem::DROPPED_INDEX_TABLE_ID,
    },
    fsp::fsp0ahead::Ahead,
    innodb::innodb0types::{DbErr, SpaceId},
    mtr::{mtr0env::PageEnv, mtr0stop::Stop},
    row::{
        row0env::RowEnv,
        row0ext::{BtrExtern, RowExt},
        row0purge::{Way, in_two_ways, remove_old_sec},
        row0row::{
            mach_read_be, row_build_index_entry, row_get_rec_roll_ptr,
            row_get_rec_trx_id, try_row_build, try_search_index_entry,
        },
        row0types::{
            RecCopy, RowIndex, RowTable, data_field, null_field, tuple_of,
        },
        row0upd::{
            Upd, row_upd_build_sec_rec_difference_binary,
            row_upd_changes_ord_field_binary, row_upd_from_undo,
            try_row_upd_replace,
        },
        row0vers::{held_user_rec, try_old_has_index_entry},
    },
    srv::PageSplit,
    trx::{
        trx0rec::{
            TRX_UNDO_DEL_MARK_REC, TRX_UNDO_UPD_DEL_REC,
            TRX_UNDO_UPD_EXIST_REC, UPD_NODE_NO_ORD_CHANGE, UndoField,
            trx_undo_rec_parse,
        },
        trx0roll::{RowUndo, UndoRecToApply},
        trx0sys::TrxSys,
        trx0trx::Trx,
    },
    ut::ut0probe::probe,
};

/// The [`RowUndo`] of a [`RowEnv`].
pub struct RowUndoer {
    /// The environment.
    pub env: RowEnv,
    /// No call waits for the end of the rollback
    /// ([`TrxSys::no_latch_any_more`]).
    pub(crate) background: bool,
    /// The X latch of the dictionary, from the undo of a row of a system
    /// table until the definitions are loaded again. If the rollback fails in
    /// between, it goes with the undoer, and others use the old definitions,
    /// without the indexes whose trees are freed ([`Self::forget_index`]).
    latch: Option<DictLatch>,
    /// The transaction has given back its S latch for the X latch, and gets it
    /// again after that ([`Self::give_back_latch`]).
    had_shared: bool,
}

/// `trx_undo_rec_get_row_ref`: the clustered index reference stored in
/// an undo record, which are stored fields.
pub fn row_ref_from_undo(
    table: &RowTable,
    fields: &[UndoField<'_>],
) -> DTuple {
    let clust = table.clust();
    tuple_of(
        fields
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let t = clust.stored_dtype(i);
                match f.data {
                    Some(d) => data_field(t, d),
                    None => null_field(t),
                }
            })
            .collect(),
    )
}

/// The clustered index record the undo record is about, as
/// `row_undo_search_clust_to_pcur` finds it.
struct Found {
    pcur: BtrPcur,
    rec: RecCopy,
    row: DTuple,
    ext: Option<RowExt>,
}

/// `row_undo_search_clust_to_pcur`: the clustered index record with the
/// reference `r` if its `DB_ROLL_PTR` is `roll_ptr` (else the
/// modification was already undone, or never reached the record).
fn search_clust<IO: BtrIo + ?Sized>(
    io: &mut IO,
    table: &RowTable,
    r: &DTuple,
    roll_ptr: u64,
) -> Result<Option<Found>, Stop> {
    let clust = table.clust();
    let def = &clust.def;
    let mut pcur = BtrPcur::new(def);
    if !try_search_index_entry(io, def, r, BTR_MODIFY_LEAF, &mut pcur)? {
        return Ok(None);
    }
    let rec = held_user_rec(io, clust, &pcur)?.ok_or(DbErr::Corruption)?;
    if row_get_rec_roll_ptr(table, &rec)? != roll_ptr {
        return Ok(None);
    }
    let (row, ext) = {
        let mut x = BtrExtern { io: &mut *io, index: def };
        try_row_build(table, &rec, Some(&mut x))?
    };
    pcur.store_position(io, def)?;
    Ok(Some(Found { pcur, rec, row, ext }))
}

/// `row_undo_ins_remove_sec`: removes the entry if found.
async fn remove_sec(
    env: &PageEnv,
    index: &RowIndex,
    entry: &DTuple,
    split: PageSplit,
) -> Result<(), DbErr> {
    let def = &index.def;
    in_two_ways(env, index, |io, way| {
        let mut pcur = BtrPcur::new(def);
        if !try_search_index_entry(io, def, entry, way.mode, &mut pcur)? {
            #[cfg(test)]
            if is_planted(Plant::UndoNeedsAllEntries) {
                return Err(DbErr::Corruption.into());
            }
            return Ok(true);
        }
        way.remove(io, index, &mut pcur, split, RbCtx::Normal)
    })
    .await
}

/// Removes the clustered index record `pcur` was stored on, unless it is
/// no longer the version that transaction `trx_id` wrote. Then the record
/// is gone, and somebody else has inserted the key again.
async fn remove_clust(
    env: &PageEnv,
    table: &RowTable,
    pcur: &mut BtrPcur,
    rb_ctx: RbCtx,
    trx_id: u64,
    split: PageSplit,
) -> Result<(), DbErr> {
    let clust = table.clust();
    in_two_ways(env, clust, |io, way| {
        let r = remove_clust_step(io, way, table, pcur, rb_ctx, trx_id, split);
        pcur.detach();
        r
    })
    .await
}

fn remove_clust_step<IO: BtrIo + ?Sized>(
    io: &mut IO,
    way: &mut Way,
    table: &RowTable,
    pcur: &mut BtrPcur,
    rb_ctx: RbCtx,
    trx_id: u64,
    split: PageSplit,
) -> Result<bool, Stop> {
    let clust = table.clust();
    if pcur.try_restore_position(io, &clust.def, way.mode)?.is_some() {
        return Ok(true);
    }
    let rec = held_user_rec(io, clust, pcur)?.ok_or(DbErr::Corruption)?;
    if row_get_rec_trx_id(table, &rec)? != trx_id {
        return Ok(true);
    }
    way.remove(io, clust, pcur, split, rb_ctx)
}

/// `row_undo_mod_del_mark_or_remove_sec`: delete-marks the entry if a
/// version of the row that purge may not remove yet needs it, else
/// removes it. Returns whether it is only marked.
async fn del_mark_or_remove_sec(
    env: &PageEnv,
    sys: &TrxSys,
    table: &RowTable,
    clust_rec: &RecCopy,
    index: &RowIndex,
    entry: &DTuple,
    split: PageSplit,
) -> Result<bool, DbErr> {
    let def = &index.def;
    let mut marked = false;
    in_two_ways(env, index, |io, way| {
        let mut pcur = BtrPcur::new(def);
        if !try_search_index_entry(io, def, entry, way.mode, &mut pcur)? {
            return Ok(true);
        }
        if !try_old_has_index_entry(
            io, false, sys, table, clust_rec, index, entry,
        )? {
            return way.remove(io, index, &mut pcur, split, RbCtx::Normal);
        }
        set_sec_mark(io, index, &pcur, true)?;
        marked = true;
        Ok(true)
    })
    .await?;
    Ok(marked)
}

/// Sets the delete mark of the entry under `pcur` to `val`.
fn set_sec_mark<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    pcur: &BtrPcur,
    val: bool,
) -> Result<(), DbErr> {
    let (flags, cur) = (BTR_NO_LOCKING_FLAG, &pcur.btr_cur);
    btr_cur_del_mark_set_sec_rec(io, flags, cur, &index.def, val, &mut None)
}

/// `row_undo_mod_del_unmark_sec_and_undo_update`: removes the delete mark
/// of the entry and restores its fields if they changed but compared
/// equal (`'abc'` -> `'aBc'`).
async fn del_unmark_sec_and_undo_update(
    env: &PageEnv,
    index: &RowIndex,
    entry: &DTuple,
) -> Result<(), DbErr> {
    let def = &index.def;
    in_two_ways(env, index, |io, way| {
        let mut pcur = BtrPcur::new(def);
        if !try_search_index_entry(io, def, entry, way.mode, &mut pcur)? {
            // The reference logs the missing entry and goes on.
            return Ok(true);
        }
        let rec = held_user_rec(io, index, &pcur)?.ok_or(DbErr::Corruption)?;
        let upd = row_upd_build_sec_rec_difference_binary(entry, &rec);
        // Before the mark, because it can stop.
        let flags = BTR_KEEP_SYS_FLAG | BTR_NO_LOCKING_FLAG;
        let done = upd.fields.is_empty()
            || way.update(io, index, &mut pcur, flags, &upd, 0, None)?;
        set_sec_mark(io, index, &pcur, false)?;
        Ok(done)
    })
    .await
}

/// The transaction side of a B-tree update done by a rollback: no
/// locks and no undo log (the flags say so), only the rollback context of
/// the BLOB freeing (`trx_is_recv(trx) ? RB_RECOVERY : RB_NORMAL` in
/// `btr_cur_pessimistic_update`), so that the rollback of a recovered
/// transaction tolerates a BLOB that was never written.
struct RollbackTrx {
    trx_id: crate::innodb::innodb0types::TrxId,
    rb_ctx: RbCtx,
}

impl<IO: BtrIo + ?Sized> crate::btr::btr0cur::BtrTrx<IO> for RollbackTrx {
    // The callers pass BTR_NO_UNDO_LOG_FLAG.
    fn undo_reserve(
        &mut self,
        _: &mut IO,
        _: &crate::rem::rem0types::IndexDef,
        _: UndoFor<'_>,
    ) -> Result<(), Stop> {
        Err(DbErr::Error.into())
    }

    fn undo_ahead(
        &mut self,
        _: &mut Ahead<'_>,
        _: SpaceId,
    ) -> Result<(), Stop> {
        Ok(())
    }

    fn undo_write(&mut self, _: &mut IO) -> Result<RollPtr, DbErr> {
        Err(DbErr::Error)
    }

    fn insert_check_and_lock(
        &mut self,
        _: usize,
        _: &crate::rem::rem0types::IndexDef,
        _: crate::lock::lock0types::PageRef,
        _: usize,
    ) -> Result<bool, DbErr> {
        Ok(false)
    }

    fn trx_id(&self) -> crate::innodb::innodb0types::TrxId {
        self.trx_id
    }

    fn rb_ctx(&self) -> RbCtx {
        self.rb_ctx
    }

    fn modify_check_and_lock(
        &mut self,
        _: usize,
        _: &crate::rem::rem0types::IndexDef,
        _: crate::lock::lock0types::PageRef,
        _: usize,
        _: Option<crate::innodb::innodb0types::TrxId>,
    ) -> Result<(), DbErr> {
        Ok(())
    }
}

/// `row_undo_mod_clust_low`: restores the old version of the clustered
/// index record.
async fn undo_clust_update(
    env: &PageEnv,
    clust: &RowIndex,
    pcur: &mut BtrPcur,
    upd: &Upd,
    cmpl_info: usize,
    rb: &mut RollbackTrx,
) -> Result<(), DbErr> {
    let flags = BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;
    in_two_ways(env, clust, |io, way| {
        let r = match pcur.try_restore_position(io, &clust.def, way.mode) {
            Ok(None) => way.update(
                io,
                clust,
                pcur,
                flags,
                upd,
                cmpl_info,
                Some(&mut *rb),
            ),
            Ok(Some(_)) => Err(DbErr::Corruption.into()),
            Err(stop) => Err(stop),
        };
        pcur.detach();
        r
    })
    .await
}

impl Way {
    /// Updates the record under `pcur`. `false`: the leaf alone isn't enough,
    /// and nothing has changed.
    #[allow(clippy::too_many_arguments)]
    fn update<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &RowIndex,
        pcur: &mut BtrPcur,
        flags: usize,
        upd: &Upd,
        cmpl_info: usize,
        rb: Option<&mut RollbackTrx>,
    ) -> Result<bool, Stop> {
        let def = &index.def;
        if let Some(rb) = &rb
            && self.free_page(io, def, pcur, Some(upd), rb.rb_ctx)?
        {
            return Ok(false);
        }
        let cur = &mut pcur.btr_cur;
        let mut thr = rb.map(|t| t as &mut dyn BtrTrx<IO>);
        if self.mode == BTR_MODIFY_LEAF {
            let r = btr_cur_optimistic_update(
                io, flags, cur, def, upd, cmpl_info, &mut thr,
            )?;
            return Ok(r == UpdateResult::Success);
        }
        let mut big = None;
        btr_cur_pessimistic_update(
            io, flags, cur, def, upd, cmpl_info, &mut thr, &mut big,
        )?;
        debug_assert!(big.is_none());
        Ok(true)
    }
}

impl RowUndoer {
    /// An undoer in `env`.
    pub fn new(env: RowEnv) -> Self {
        RowUndoer { env, background: false, latch: None, had_shared: false }
    }

    /// Prepares the undo of `rec`: the definition of a user table is the one
    /// that the record was written with, once the DDL after it is undone.
    async fn prepare(
        &mut self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        let Some(d) = &self.env.dict else { return Ok(()) };
        if !d.sys.is_system_table(rec.pars.table_id) {
            return self.reload_tables(trx, rec.pars.undo_no).await;
        }
        #[cfg(all(test, innodb_shuttle))]
        if trx.holds_dict_latch() && bug_is_planted(UNDONE_WITH_SHARED_LATCH) {
            return Ok(());
        }
        self.latch_exclusively(trx).await
    }

    /// Takes the X latch of the dictionary, unless the transaction has it: the
    /// undo of a DDL frees trees, which others use with the S latch. 1.0.6
    /// (`row_undo`) goes on with the S latch if the transaction has that one,
    /// and only a debug build notices it.
    ///
    /// The S latch of the transaction goes first, as for a lock wait, because
    /// the X latch would wait for it. No other DDL can come in between: the
    /// transaction keeps the DDL lock.
    async fn latch_exclusively(&mut self, trx: &Trx) -> Result<(), DbErr> {
        let Some(d) = &self.env.dict else { return Ok(()) };
        if self.latch.is_some() || trx.has_dict_mutex() {
            return Ok(());
        }
        trx.set_dict_latch(None);
        self.had_shared |= trx.take_owner_latch().is_some();
        let give_up = self.env.sys.no_latch_any_more(self.background);
        let l = d.sys.lock_data_dictionary_or(give_up).await?;
        self.latch = Some(l);
        Ok(())
    }

    /// Ends the use of `latch`. The transaction keeps it in S mode if it had
    /// that before.
    fn give_back_latch(&mut self, trx: &Trx, latch: Option<DictLatch>) {
        if std::mem::take(&mut self.had_shared)
            && let Some(l) = latch
        {
            trx.set_owner_latch(l.into_shared());
        }
    }

    /// Loads the tables again whose definitions the rollback of `trx` down
    /// to `undo_no` changed back.
    async fn reload_tables(
        &mut self,
        trx: &Trx,
        undo_no: u64,
    ) -> Result<(), DbErr> {
        let undone = trx.undone_ddl(undo_no);
        if !undone.is_empty() {
            self.latch_exclusively(trx).await?;
        }
        let latch = self.latch.take();
        let Some(d) = &self.env.dict else { return Ok(()) };
        if undone.is_empty() {
            self.give_back_latch(trx, latch);
            return Ok(());
        }
        let held = trx.held_dict_latch();
        let x = latch.as_ref().and_then(DictLatch::mutex_guard);
        let g = x
            .or(held.as_deref().and_then(Option::as_ref))
            .ok_or(DbErr::Error)?;
        let old = |id| d.sys.table_get_on_id_in_cache(id);
        let old: Vec<_> =
            undone.iter().filter_map(|(id, _)| old(*id)).collect();
        if let Some(l) = &d.loader {
            // The rows of the tables that were created are gone already.
            for space in trx.undone_spaces(undo_no) {
                #[cfg(test)]
                if is_planted(Plant::CreatedFileLeft) {
                    continue;
                }
                l.delete_space(space).await;
            }
            #[cfg(test)]
            let undone = match is_planted(Plant::DefinitionNotReloaded) {
                true => Vec::new(),
                false => undone.clone(),
            };
            l.reload(g, &undone).await?;
        }
        trx.forget_undone_ddl(undo_no);
        for t in old {
            let mut dropped = t.indexes.clone();
            dropped.retain(|i| trx.has_dropped_index(i.id));
            // Nothing to keep if the table is gone.
            d.sys.table_keep_dropped_indexes(t.id, dropped).ok();
        }
        for (id, hidden) in undone {
            match d.sys.table_get_on_id_in_cache(id) {
                Some(t) => {
                    if !hidden {
                        t.shared.set_ddl_trx(0);
                    }
                    self.env.row_table(&t);
                }
                None => {
                    self.env.tables.write().remove(&id);
                }
            }
        }
        #[cfg(test)]
        assert!(d.sys.is_changing(), "others can open the tables too early");
        self.give_back_latch(trx, latch);
        Ok(())
    }

    /// The table of an undo record of `trx`, and the dictionary latch for
    /// the undo of the record: in S mode, unless the transaction holds the
    /// latch already. DROP TABLE and the other DDL hold it in X mode, so
    /// they can't free the trees meanwhile. 1.0.6 (`row_undo`) takes it in
    /// X mode. A second S latch would wait behind a waiting X latch.
    ///
    /// `None` if the table is dropped or has no tablespace or index: there
    /// is nothing to undo. An environment without a dictionary is one of
    /// the dictionary itself, which holds the X latch, or of a test.
    async fn table_of(
        &self,
        trx: &Trx,
        id: u64,
    ) -> Result<Option<(Arc<RowTable>, Option<DictLatch>)>, DbErr> {
        let Some(d) = &self.env.dict else {
            return Ok(self.env.table(id).map(|t| (t, None)));
        };
        let latch = if self.latch.is_some() || trx.holds_dict_latch() {
            None
        } else {
            let give_up = self.env.sys.no_latch_any_more(self.background);
            Some(d.sys.freeze_data_dictionary_or(give_up).await?)
        };
        let held = trx.held_dict_latch();
        let x = self.latch.as_ref().and_then(DictLatch::mutex_guard);
        let g = x.or(held.as_deref().and_then(Option::as_ref));
        let Some(t) = d.table_of_undo(g, id).await? else {
            return Ok(None);
        };
        if t.ibd_file_missing || t.indexes.is_empty() {
            return Ok(None);
        }
        Ok(Some((self.env.row_table(&t), latch)))
    }

    /// Takes the secondary index whose row of SYS_INDEXES has the key `r` out
    /// of its cached table, before its tree is freed. If the rollback fails
    /// before it loads the table again, purge would look into the tree.
    fn forget_index(&self, r: &DTuple) {
        #[cfg(test)]
        if is_planted(Plant::UndoneIndexCached) {
            return;
        }
        let Some(d) = &self.env.dict else { return };
        let [table, index] = [0, 1].map(|n| mach_read_be(&r.fields[n].data));
        let Some(t) = d.sys.table_get_on_id_in_cache(table) else { return };
        if t.indexes.iter().skip(1).any(|i| i.id == index)
            && d.sys.index_remove_from_cache(table, index).is_ok()
            && let Some(t) = d.sys.table_get_on_id_in_cache(table)
        {
            self.env.row_table(&t);
        }
    }

    /// `row_undo_ins`.
    pub async fn undo_insert_rec(
        &self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        let Some((table, _latch)) =
            self.table_of(trx, rec.pars.table_id).await?
        else {
            return Ok(());
        };
        let clust = table.clust();
        let split = self.env.page_split;
        let undo = trx_undo_rec_parse(&rec.rec, clust.n_unique())?;
        let r = row_ref_from_undo(&table, &undo.row_ref);
        let env = &self.env.io;
        // A table dropped (or truncated) while the transaction was active
        // has no tablespace any more: nothing to undo, as 1.0.6 skips
        // records of a missing table (`row_undo_search_clust_to_pcur`).
        let roll_ptr = rec.roll_ptr.to_u64();
        let found = env.step(|io| search_clust(io, &table, &r, roll_ptr));
        let found = match found.await {
            Err(DbErr::TablespaceDeleted) => return Ok(()),
            r => r?,
        };
        let Some(mut found) = found else {
            return Ok(());
        };
        #[cfg(test)]
        if is_planted(Plant::RowUndoneFirst) {
            let rb = RbCtx::Normal;
            let pcur = &mut found.pcur;
            remove_clust(env, &table, pcur, rb, trx.id(), split).await?;
        }
        for index in table.secondaries() {
            // No entry: the clustered record lacks a BLOB. Either the
            // insert was interrupted, and its secondary entries were never
            // made, or an earlier try of this function was, and they are
            // removed.
            if let Some(entry) =
                row_build_index_entry(&found.row, found.ext.as_ref(), index)
            {
                remove_sec(env, index, &entry, split).await?;
            }
        }
        if table.id() == crate::dict::dict0boot::DICT_INDEXES_ID
            && r.fields[0].data != DROPPED_INDEX_TABLE_ID.to_be_bytes()
        {
            // row_undo_ins_remove_clust_rec: drop the index tree of the
            // SYS_INDEXES row (in mini-transactions of its own). Not that of
            // a dropped index, which the table gets back.
            self.forget_index(&r);
            dict_drop_index_tree(env, &table, &r).await?;
        }
        let rb = if trx.lock_inner().is_recovered {
            RbCtx::Recovery
        } else {
            RbCtx::Normal
        };
        remove_clust(env, &table, &mut found.pcur, rb, trx.id(), split).await
    }

    /// `row_undo_mod`.
    pub async fn undo_modify_rec(
        &self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        let Some((table, _latch)) =
            self.table_of(trx, rec.pars.table_id).await?
        else {
            return Ok(());
        };
        let clust = table.clust();
        let sys = &self.env.sys;
        let split = self.env.page_split;
        let undo = trx_undo_rec_parse(&rec.rec, clust.n_unique())?;
        let upd = row_upd_from_undo(&table, &undo)?;
        let r = row_ref_from_undo(&table, &undo.row_ref);
        let env = &self.env.io;
        // A table dropped (or truncated) while the transaction was active
        // has no tablespace any more: nothing to undo, as 1.0.6 skips
        // records of a missing table (`row_undo_search_clust_to_pcur`).
        let roll_ptr = rec.roll_ptr.to_u64();
        let found = env.step(|io| search_clust(io, &table, &r, roll_ptr));
        let found = match found.await {
            Err(DbErr::TablespaceDeleted) => return Ok(()),
            r => r?,
        };
        let Some(mut found) = found else {
            return Ok(());
        };
        let rec_type = rec.pars.rec_type;
        let cmpl_info = rec.pars.cmpl_info;
        let mut undo_row = found.row.clone();
        let undo_ext = env.read_step(|io| {
            let mut x = BtrExtern { io, index: &clust.def };
            try_row_upd_replace(&table, &mut undo_row, &upd, Some(&mut x))
        });
        let undo_ext = undo_ext.await?;
        let mut marked = Vec::new();
        for index in table.secondaries() {
            match rec_type {
                TRX_UNDO_UPD_EXIST_REC => {
                    if cmpl_info & UPD_NODE_NO_ORD_CHANGE != 0
                        || !row_upd_changes_ord_field_binary(
                            &table,
                            Some(&found.row),
                            index,
                            &upd,
                        )
                    {
                        continue;
                    }
                    // No entry: the BLOB of the new version is
                    // incomplete, because the update stopped while it was
                    // written (the new entry was not inserted yet) or an
                    // earlier rollback while it freed it (the entry was
                    // removed before). 1.0.6 fails `ut_a(entry)`, later
                    // versions skip it as here.
                    if let Some(entry) = row_build_index_entry(
                        &found.row,
                        found.ext.as_ref(),
                        index,
                    ) && del_mark_or_remove_sec(
                        env, sys, &table, &found.rec, index, &entry, split,
                    )
                    .await?
                    {
                        marked.push((index, entry));
                    }
                    let entry = row_build_index_entry(
                        &undo_row,
                        undo_ext.as_ref(),
                        index,
                    )
                    .ok_or(DbErr::Corruption)?;
                    del_unmark_sec_and_undo_update(env, index, &entry).await?;
                }
                TRX_UNDO_DEL_MARK_REC => {
                    let entry = row_build_index_entry(
                        &found.row,
                        found.ext.as_ref(),
                        index,
                    )
                    .ok_or(DbErr::Corruption)?;
                    del_unmark_sec_and_undo_update(env, index, &entry).await?;
                }
                TRX_UNDO_UPD_DEL_REC => {
                    if let Some(entry) = row_build_index_entry(
                        &found.row,
                        found.ext.as_ref(),
                        index,
                    ) && del_mark_or_remove_sec(
                        env, sys, &table, &found.rec, index, &entry, split,
                    )
                    .await?
                    {
                        marked.push((index, entry));
                    }
                }
                _ => return Err(DbErr::Corruption),
            }
        }
        // Purge may look at the entries now.
        #[cfg(all(test, innodb_shuttle))]
        pause(100).await;
        let mut rb = RollbackTrx {
            trx_id: crate::innodb::innodb0types::TrxId(trx.id()),
            rb_ctx: if trx.lock_inner().is_recovered {
                RbCtx::Recovery
            } else {
                RbCtx::Normal
            },
        };
        undo_clust_update(
            env,
            clust,
            &mut found.pcur,
            &upd,
            cmpl_info as usize,
            &mut rb,
        )
        .await?;
        if rec_type == TRX_UNDO_UPD_DEL_REC {
            // row_undo_mod_remove_clust_low: the insert by modify of a
            // delete-marked record is rolled back by purging the record,
            // once no read view needs the delete-marked version.
            probe!(DeletedRowRestored { trx: trx.id() });
            let preserve = match sys.state().purge_view.clone() {
                Some(v) => !v.sees_trx_id(undo.trx_id),
                None => true,
            };
            if !preserve {
                let rb = if trx.lock_inner().is_recovered {
                    RbCtx::RecoveryPurgeRec
                } else {
                    RbCtx::None
                };
                remove_clust(
                    env,
                    &table,
                    &mut found.pcur,
                    rb,
                    undo.trx_id,
                    split,
                )
                .await?;
            }
        }
        // Until now the row needed the entries that were only marked. If purge
        // came by, it left them, and it doesn't come back. 1.0.6 leaves them
        // for ever.
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(row0shuttle_tests::ENTRY_LEFT) {
            return Ok(());
        }
        for (index, entry) in &marked {
            let r = row_ref_from_undo(&table, &undo.row_ref);
            remove_old_sec(env, sys, &table, r, index, entry, split).await?;
        }
        Ok(())
    }
}

impl RowUndo for RowUndoer {
    async fn undo_insert(
        &mut self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        self.prepare(trx, rec).await?;
        self.undo_insert_rec(trx, rec).await
    }

    async fn undo_modify(
        &mut self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        self.prepare(trx, rec).await?;
        self.undo_modify_rec(trx, rec).await
    }

    async fn finish(&mut self, trx: &Trx) -> Result<(), DbErr> {
        self.reload_tables(trx, trx.get_undo_no()).await
    }
}
