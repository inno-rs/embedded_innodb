//! Rollback and savepoints (`trx/trx0roll.c`, `ib_savepoint_*` in
//! `api/api0api.c`).
//!
//! A rollback takes the undo records of the transaction from the newest
//! (highest undo number, across the insert and update undo logs) down to
//! the savepoint, and hands each to the row layer through [`RowUndo`]
//! (`row_undo_ins` / `row_undo_mod` in 1.0.6). A record leaves the log
//! only after it was applied: if that fails, or the rollback is dropped,
//! the next rollback applies the record again (1.0.6 stops the server on
//! an error, so it pops the record first). Emptied undo pages are
//! freed as the rollback goes (`trx_roll_try_truncate`). A full rollback
//! ends with a commit (`trx_finish_rollback_off_kernel`), which releases
//! the locks; a partial one keeps them.

use std::{collections::BTreeSet, future::Future, sync::Arc, time::Duration};

use tracing::{error, info, warn};

#[cfg(any(test, feature = "test-hooks"))]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    dict::dict0dict::DictLatch,
    fsp::{fsp0ahead::ahead, fsp0io::FspIo},
    innodb::innodb0types::DbErr,
    lock::{lock0trx::TrxHandle, lock0types::LockMode},
    mtr::{mtr0env::EnvMtr, mtr0stop::Stop},
    trx::{
        trx0rec::{
            RollPtr, UndoRecPars, trx_undo_rec_get_pars,
            trx_undo_rec_get_undo_no,
        },
        trx0report::log_of,
        trx0sys::TrxSys,
        trx0trx::{NamedSavepoint, Trx},
        trx0types::{TrxSavept, TrxState},
        trx0undo::{
            TrxUndo, TrxUndoType, UndoRecPos, trx_undo_get_prev_rec,
            trx_undo_rec_copy, trx_undo_truncate_end_step, undo_page,
        },
    },
    ut::ut0probe::probe,
};

/// `TRX_ROLL_TRUNC_THRESHOLD`: truncate the undo logs after this many
/// emptied pages during a rollback.
pub const TRX_ROLL_TRUNC_THRESHOLD: u32 = 1;

/// An undo record handed to the row layer during a rollback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoRecToApply {
    /// The whole record (decode it with
    /// [`trx_undo_rec_parse`](crate::trx::trx0rec::trx_undo_rec_parse) and
    /// the `n_unique` of the table's clustered index).
    pub rec: Vec<u8>,
    /// Its general parameters (type, undo number, table id).
    pub pars: UndoRecPars,
    /// Its roll pointer.
    pub roll_ptr: RollPtr,
    /// The record before it in the same undo log, with its undo number.
    prev: Option<(UndoRecPos, u64)>,
}

/// What the row layer does with each undo record during a rollback. The
/// row layer implements it; the transaction subsystem only drives it.
///
/// A record may be handed over again after an error, a dropped future or a
/// crash, also if it was applied in part or completely.
pub trait RowUndo: Send {
    /// `row_undo_ins`: undo the insert of a row: remove its clustered
    /// index record and all its secondary index entries. The record is a
    /// `TRX_UNDO_INSERT_REC`.
    fn undo_insert(
        &mut self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> impl Future<Output = Result<(), DbErr>> + Send;

    /// `row_undo_mod`: undo an update or delete mark: restore the old
    /// version of the clustered index record (fields, info bits,
    /// `DB_TRX_ID`, `DB_ROLL_PTR` from the record) and the secondary index
    /// entries. The record is `UPD_EXIST_REC`, `UPD_DEL_REC` or
    /// `DEL_MARK_REC`.
    fn undo_modify(
        &mut self,
        trx: &Trx,
        rec: &UndoRecToApply,
    ) -> impl Future<Output = Result<(), DbErr>> + Send;

    /// All records are undone, but the transaction still has its locks.
    fn finish(
        &mut self,
        _trx: &Trx,
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        async { Ok(()) }
    }
}

/// `trx_roll_try_truncate`: frees the undo pages the rollback emptied
/// (`trx_undo_truncate_end` on both logs, up to `trx->undo_no`), each in a
/// mini-transaction of its own.
pub(super) async fn try_truncate(
    sys: &TrxSys,
    trx: &Trx,
) -> Result<(), DbErr> {
    trx.undo_logs().pages_undone = 0;
    truncate_undo_to(sys, trx, trx.get_undo_no()).await
}

/// Cuts the records from the undo number `limit` on off both logs of `trx`.
pub(crate) async fn truncate_undo_to(
    sys: &TrxSys,
    trx: &Trx,
    limit: u64,
) -> Result<(), DbErr> {
    if !trx.undo_logs().any() {
        // It may have only read, and then it has no rollback segment.
        return Ok(());
    }
    let rseg_id = trx.lock_inner().rseg_id.ok_or(DbErr::Corruption)?;
    let rseg = sys.rseg(rseg_id).ok_or(DbErr::Corruption)?;
    for undo_type in [TrxUndoType::Insert, TrxUndoType::Update] {
        let step = |m: &mut EnvMtr<'_>| {
            let undo = log_of(&mut trx.undo_logs(), undo_type).clone();
            let Some(undo) = undo else { return Ok(true) };
            let before = rseg.lock().pages;
            let (finished, undo, pages) = ahead!(m, {
                let (mut undo, mut pages) = (undo.clone(), before);
                trx_undo_truncate_end_step(m, &mut pages, &mut undo, limit)
                    .map(|finished| (finished, undo, pages))
            })?;
            rseg.lock().curr_size -= before.curr_size - pages.curr_size;
            *log_of(&mut trx.undo_logs(), undo_type) = Some(undo);
            Ok(finished)
        };
        while !sys.io().step(step).await? {}
    }
    Ok(())
}

/// A copy of the record at `pos` of `undo`, and the place and the undo number
/// of the one before it.
#[allow(clippy::type_complexity)]
fn rec_and_prev<IO: FspIo + ?Sized>(
    io: &mut IO,
    undo: &TrxUndo,
    pos: UndoRecPos,
) -> Result<(Vec<u8>, Option<(UndoRecPos, u64)>), Stop> {
    let rec = trx_undo_rec_copy(io, undo.space, pos)?;
    let (hdr, offset) = (undo.hdr_page_no, undo.hdr_offset);
    let prev = trx_undo_get_prev_rec(io, undo.space, pos, hdr, offset)?;
    let Some(prev) = prev else { return Ok((rec, None)) };
    let no = undo_page(io, undo.space, prev.page_no)?;
    let no = trx_undo_rec_get_undo_no(no.rec(prev.offset)?)?;
    Ok((rec, Some((prev, no))))
}

impl Trx {
    /// The undo record with the highest undo number `>= limit` over both
    /// undo logs, or `None` when the rollback is complete (the logs are
    /// then truncated). It stays in the log until [`Self::roll_pop_rec`].
    async fn roll_top_rec(
        &self,
        limit: u64,
    ) -> Result<Option<UndoRecToApply>, DbErr> {
        let sys = self.sys_handle()?;
        if self.undo_logs().pages_undone >= TRX_ROLL_TRUNC_THRESHOLD {
            try_truncate(sys, self).await?;
        }
        let (undo, cut) = {
            let logs = self.undo_logs();
            // The log with the higher undo number.
            let undo = logs.insert_undo.iter().chain(&logs.update_undo);
            let undo = undo.filter(|u| !u.empty).max_by_key(|u| u.top_undo_no);
            (undo.cloned(), logs.inserts_can_be_cut)
        };
        let Some(undo) = undo.filter(|u| limit <= u.top_undo_no) else {
            try_truncate(sys, self).await?;
            return Ok(None);
        };
        let pos =
            UndoRecPos { page_no: undo.top_page_no, offset: undo.top_offset };
        let roll_ptr = undo.roll_ptr(pos.page_no, pos.offset);
        let (rec, prev) =
            sys.io().read_step(|m| rec_and_prev(m, &undo, pos)).await?;
        let pars = trx_undo_rec_get_pars(&rec)?;
        let (next, undo_no) = (pars.undo_no + 1, self.lock_inner().undo_no);
        let is_next = next == undo_no || cut && next < undo_no;
        if pars.undo_no != undo.top_undo_no || !is_next {
            return Err(DbErr::Corruption);
        }
        Ok(Some(UndoRecToApply { rec, pars, roll_ptr, prev }))
    }

    /// `trx_roll_pop_top_rec_of_trx`: removes `rec`, the top record, from
    /// its log. The undo number of the transaction becomes its number.
    fn roll_pop_rec(&self, rec: &UndoRecToApply) -> Result<(), DbErr> {
        let mut logs = self.undo_logs();
        let logs = &mut *logs;
        let undo = if rec.roll_ptr.is_insert {
            logs.inserts_can_be_cut = false;
            logs.insert_undo.as_mut()
        } else {
            logs.update_undo.as_mut()
        }
        .ok_or(DbErr::Corruption)?;
        match rec.prev {
            None => undo.empty = true,
            Some((prev, undo_no)) => {
                if prev.page_no != undo.top_page_no {
                    logs.pages_undone += 1;
                }
                undo.top_page_no = prev.page_no;
                undo.top_offset = prev.offset;
                undo.top_undo_no = undo_no;
            }
        }
        self.set_undo_no_pub(&mut self.lock_inner(), rec.pars.undo_no);
        Ok(())
    }

    /// `trx_general_rollback`: rolls back the whole transaction
    /// (`savept == None`, then commits it, releasing its locks) or back to
    /// `savept` (keeping the locks). After a failure, one that doesn't go as
    /// far back gives the same error and undoes nothing.
    pub async fn general_rollback<R: RowUndo>(
        &self,
        savept: Option<TrxSavept>,
        row: &mut R,
    ) -> Result<(), DbErr> {
        match self.state() {
            TrxState::NotStarted => return Ok(()),
            TrxState::Active => {}
            TrxState::Prepared if savept.is_none() => {}
            _ => return Err(DbErr::Error),
        }
        let limit = savept.map_or(0, |s| s.least_undo_no);
        // What an earlier rollback left half undone can't be committed. Only
        // one that goes as far back repairs it.
        if let Some((e, l)) = &self.lock_inner().failure
            && limit > *l
        {
            return Err(e.clone());
        }
        self.count_undone();
        let r = async {
            if savept.is_none() {
                self.unprepare().await?;
            }
            self.undo_down_to(limit, row).await?;
            row.finish(self).await?;
            if savept.is_some() {
                return Ok(());
            }
            match self.commit().await {
                // Only the write of the log has failed, which a rollback
                // doesn't need: after a crash, the next start does it again.
                Err(_) if self.state() == TrxState::NotStarted => Ok(()),
                r => r,
            }
        }
        .await;
        self.count_undone();
        let mut i = self.lock_inner();
        let failure = match &r {
            Err(e) if i.state != TrxState::NotStarted => {
                Some((e.clone(), limit))
            }
            _ => None,
        };
        self.set_failure(&mut i, failure);
        r
    }

    /// Undoes the changes from the last one down to number `limit`.
    async fn undo_down_to<R: RowUndo>(
        &self,
        limit: u64,
        row: &mut R,
    ) -> Result<(), DbErr> {
        self.undo_logs().pages_undone = 0;
        while let Some(rec) = self.roll_top_rec(limit).await? {
            if rec.pars.rec_type == crate::trx::trx0rec::TRX_UNDO_INSERT_REC {
                row.undo_insert(self, &rec).await?;
            } else {
                row.undo_modify(self, &rec).await?;
            }
            probe!(ChangeUndone {
                trx: self.id(),
                undo_no: rec.pars.undo_no,
                recovered: self.lock_inner().is_recovered,
            });
            self.roll_pop_rec(&rec)?;
        }
        Ok(())
    }

    /// Gives a transaction that recovery found open its IX locks on the
    /// tables it has changed, so that an index is not built, and a table not
    /// truncated, before it is rolled back. 1.0.6 has nothing like it; later
    /// versions do the same (`trx_resurrect_table_locks`).
    ///
    /// If its undo logs can't be read, it gets locks on all `tables`, because
    /// it can have changed any of them. They stay until it is rolled back.
    pub(crate) async fn lock_tables_again(
        self: &Arc<Self>,
        tables: impl IntoIterator<Item = u64>,
    ) -> Result<(), DbErr> {
        if !matches!(self.state(), TrxState::Active | TrxState::Prepared) {
            return Ok(());
        }
        let mut changed = BTreeSet::new();
        if let Err(e) = self.find_changed_tables(&mut changed).await {
            warn!(
                "the undo logs of transaction {} can't be read ({e}); until it \
                 is rolled back, no index can be created or dropped, and no \
                 table truncated or dropped",
                self.id()
            );
            changed.extend(tables);
        }
        let trx: TrxHandle = self.clone();
        let lock_sys = self.sys_handle()?.lock_sys();
        for id in changed {
            // Nobody has a stronger lock yet, so this never waits.
            lock_sys.lock_table_wait(&trx, id, LockMode::IX).await?;
        }
        Ok(())
    }

    /// The ids of the tables in the undo logs of the transaction.
    async fn find_changed_tables(
        &self,
        tables: &mut BTreeSet<u64>,
    ) -> Result<(), DbErr> {
        let sys = self.sys_handle()?;
        let logs = {
            let logs = self.undo_logs();
            let logs = logs.insert_undo.iter().chain(&logs.update_undo);
            logs.filter(|u| !u.empty).cloned().collect::<Vec<_>>()
        };
        for undo in logs {
            let (hdr, offset) = (undo.hdr_page_no, undo.hdr_offset);
            let mut next = Some(UndoRecPos {
                page_no: undo.top_page_no,
                offset: undo.top_offset,
            });
            while let Some(first) = next {
                // One mini-transaction for each page.
                next = sys
                    .io()
                    .read_step(|m| {
                        let mut rec = first;
                        loop {
                            let r = trx_undo_rec_copy(m, undo.space, rec)?;
                            tables.insert(trx_undo_rec_get_pars(&r)?.table_id);
                            match trx_undo_get_prev_rec(
                                m, undo.space, rec, hdr, offset,
                            )? {
                                Some(r) if r.page_no == first.page_no => {
                                    rec = r;
                                }
                                prev => return Ok(prev),
                            }
                        }
                    })
                    .await?;
            }
        }
        Ok(())
    }

    /// `ib_trx_rollback`: rolls back the whole transaction and ends it.
    pub async fn rollback<R: RowUndo>(
        &self,
        row: &mut R,
    ) -> Result<(), DbErr> {
        self.general_rollback(None, row).await
    }

    /// [`Self::rollback`] of a transaction that nobody else would end, so its
    /// locks would stay. After an error that may pass it is tried again. If
    /// this fails for good, or a shutdown begins, the next start does it.
    ///
    /// `latch` is the dictionary latch, if the transaction had it. It is given
    /// back after the first try, whatever its result, and an undoer, which can
    /// take the latch, is only used for one try. So others can open tables
    /// during a pause. What a DDL has changed stays hidden from them, as after
    /// `ib_schema_unlock`, and the transaction keeps the DDL lock.
    pub(crate) async fn rollback_until_done<R: RowUndo>(
        &self,
        latch: Option<DictLatch>,
        mut undoer: impl FnMut() -> R,
    ) -> Result<(), DbErr> {
        let sys = self.sys_handle()?;
        let id = self.id();
        if let Some(latch) = latch {
            // The undoer may have to give it back.
            self.set_owner_latch(latch);
        }
        let mut pause = FIRST_PAUSE;
        loop {
            // Not in the condition of a `while let`: the undoer would live
            // until the end of the pause.
            let r = self.rollback(&mut undoer()).await;
            self.take_owner_latch();
            let Err(e) = r else { break };
            if pause == FIRST_PAUSE {
                warn!("the rollback of transaction {id} has failed: {e}");
            }
            let again = match sys.may_pass(&e) {
                true => sys.wait_for_next_try(&mut pause).await,
                false => Err(e),
            };
            if let Err(e) = again {
                error!(
                    "transaction {id} stays open until the next start: {e}"
                );
                return Err(e);
            }
        }
        if pause > FIRST_PAUSE {
            info!("transaction {id} is rolled back now");
        }
        Ok(())
    }

    /// Rolls back the current statement (`trx->last_sql_stat_start`), as
    /// after an error in a statement.
    pub async fn rollback_last_sql_stat<R: RowUndo>(
        &self,
        row: &mut R,
    ) -> Result<(), DbErr> {
        let savept = self.lock_inner().last_sql_stat_start;
        self.general_rollback(Some(savept), row).await
    }

    /// `ib_savepoint_take`: sets a named savepoint, replacing one of the
    /// same name. The transaction must be started.
    pub fn savepoint_take(&self, name: &[u8]) -> Result<(), DbErr> {
        let mut i = self.lock_inner();
        if i.state == TrxState::NotStarted || name.is_empty() {
            return Err(DbErr::Error);
        }
        i.savepoints.retain(|s| s.name != name);
        let savept = TrxSavept { least_undo_no: i.undo_no };
        i.savepoints.push(NamedSavepoint { name: name.to_vec(), savept });
        Ok(())
    }

    /// `ib_savepoint_release`: removes only the named savepoint
    /// (`DbErr::NoSavepoint`-like `Err(DbErr::Error)` is not used: a
    /// missing name returns `Ok(false)`, the reference's
    /// `DB_NO_SAVEPOINT`).
    pub fn savepoint_release(&self, name: &[u8]) -> bool {
        let mut i = self.lock_inner();
        match i.savepoints.iter().position(|s| s.name == name) {
            Some(p) => {
                i.savepoints.remove(p);
                true
            }
            None => false,
        }
    }

    /// `ib_savepoint_rollback`: rolls back to the named savepoint, or with
    /// `None` to the first (oldest) one, and deletes the savepoints set
    /// after it; the savepoint itself is kept, and locks are not released.
    /// Returns `Ok(false)` if there is no such savepoint
    /// (`DB_NO_SAVEPOINT`), `Err(DbErr::Error)` if the transaction is not
    /// started.
    pub async fn savepoint_rollback<R: RowUndo>(
        &self,
        name: Option<&[u8]>,
        row: &mut R,
    ) -> Result<bool, DbErr> {
        let savept = {
            let mut i = self.lock_inner();
            if i.state == TrxState::NotStarted {
                return Err(DbErr::Error);
            }
            let pos = match name {
                Some(n) => i.savepoints.iter().position(|s| s.name == n),
                None => (!i.savepoints.is_empty()).then_some(0),
            };
            let Some(pos) = pos else { return Ok(false) };
            // trx_roll_savepoints_free: those strictly later.
            i.savepoints.truncate(pos + 1);
            i.savepoints[pos].savept
        };
        self.general_rollback(Some(savept), row).await?;
        self.mark_sql_stat_end();
        Ok(true)
    }
}

/// The pause before the second try of a rollback. The next ones are longer.
const FIRST_PAUSE: Duration = Duration::from_secs(1);

/// The longest one.
const LAST_PAUSE: Duration = Duration::from_secs(60);

impl TrxSys {
    /// Whether a rollback that has failed with `e` may succeed later.
    fn may_pass(&self, e: &DbErr) -> bool {
        let env = self.io().pool_stack().map(|s| &s.env);
        if env.is_some_and(|v| v.has_stopped()) {
            return false;
        }
        match e {
            DbErr::IoError | DbErr::OutOfMemory => true,
            // Or no file can grow before the next start.
            DbErr::OutOfFileSpace => env.is_none_or(|v| !v.fil.has_failed()),
            _ => false,
        }
    }

    /// Waits for `pause` before the next try, and makes it longer.
    /// `Interrupted` if a shutdown begins.
    async fn wait_for_next_try(
        &self,
        pause: &mut Duration,
    ) -> Result<(), DbErr> {
        tokio::select! {
            () = tokio::time::sleep(*pause) => {}
            () = self.closing() => return Err(DbErr::Interrupted),
        }
        *pause = (*pause * 2).min(LAST_PAUSE);
        Ok(())
    }

    /// `trx_rollback_or_clean_recovered`: rolls back the active
    /// transactions recovered from the undo logs and cleans up the
    /// committed ones; prepared transactions are left for the client.
    /// Dropping the table of an interrupted `TRX_DICT_OP_TABLE`
    /// transaction is left to the caller (the dictionary layer).
    /// A transaction that fails stays open, and the others go on. After an
    /// error that may pass, its rollback is tried again when they are done,
    /// because nobody else would do it. The first other error is returned.
    pub async fn rollback_or_clean_recovered<R: RowUndo>(
        &self,
        recovered: &[Arc<Trx>],
        row: &mut R,
    ) -> Result<(), DbErr> {
        let mut result = Ok(());
        let mut open: Vec<_> = recovered.iter().collect();
        let mut pause = FIRST_PAUSE;
        loop {
            let mut again = Vec::new();
            for trx in open {
                let id = trx.id();
                match self.end_recovered(trx, row).await {
                    Ok(()) if pause == FIRST_PAUSE => {}
                    Ok(()) => info!("recovered transaction {id} is ended now"),
                    // A shutdown came.
                    Err(DbErr::Interrupted) => {
                        return Err(DbErr::Interrupted);
                    }
                    // One that is committed has no locks, and the next start
                    // frees its undo logs.
                    Err(e)
                        if trx.state() == TrxState::Active
                            && self.may_pass(&e) =>
                    {
                        if pause == FIRST_PAUSE {
                            warn!("can't end recovered transaction {id}: {e}");
                        }
                        again.push(trx);
                    }
                    Err(e) => {
                        error!(
                            "recovered transaction {id} can't be ended, and \
                             keeps its locks until the next start: {e}"
                        );
                        result = result.and(Err(e));
                    }
                }
            }
            if again.is_empty() {
                return result;
            }
            self.wait_for_next_try(&mut pause).await?;
            open = again;
        }
    }

    async fn end_recovered<R: RowUndo>(
        &self,
        trx: &Arc<Trx>,
        row: &mut R,
    ) -> Result<(), DbErr> {
        match trx.state() {
            TrxState::CommittedInMemory => trx.cleanup_at_db_startup().await,
            #[cfg(any(test, feature = "test-hooks"))]
            TrxState::Active if is_planted(Plant::RecoveryCommitsOpenTrx) => {
                trx.commit().await
            }
            TrxState::Active => trx.rollback(row).await,
            TrxState::Prepared | TrxState::NotStarted => Ok(()),
        }
    }
}
