//! Rollback and savepoints (`trx/trx0roll.c`, `ib_savepoint_*` in
//! `api/api0api.c`).
//!
//! A rollback pops the undo records of the transaction from the newest
//! (highest undo number, across the insert and update undo logs) down to
//! the savepoint, and hands each to the row layer through [`RowUndo`]
//! (`row_undo_ins` / `row_undo_mod` in 1.0.6). Emptied undo pages are
//! freed as the rollback goes (`trx_roll_try_truncate`). A full rollback
//! ends with a commit (`trx_finish_rollback_off_kernel`), which releases
//! the locks; a partial one keeps them.

use std::future::Future;

use crate::{
    fsp::fsp0io::FspIo,
    innodb::innodb0types::DbErr,
    trx::{
        trx0rec::{
            RollPtr, UndoRecPars, trx_undo_rec_get_pars,
            trx_undo_rec_get_undo_no,
        },
        trx0sys::TrxSys,
        trx0trx::{NamedSavepoint, Trx, TrxUndoLogs},
        trx0types::{TrxSavept, TrxState},
        trx0undo::{
            TrxUndo, UndoRecPos, trx_undo_get_prev_rec, trx_undo_rec_copy,
            trx_undo_truncate_end,
        },
    },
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
}

/// What the row layer does with each undo record during a rollback. The
/// row layer implements it; the transaction subsystem only drives it.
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
    fn finish(&mut self, _trx: &Trx) -> impl Future<Output = ()> + Send {
        async {}
    }
}

/// `trx_roll_try_truncate`: frees the undo pages the rollback emptied
/// (`trx_undo_truncate_end` on both logs, up to `trx->undo_no`).
async fn try_truncate(
    sys: &TrxSys,
    trx: &Trx,
    logs: &mut TrxUndoLogs,
) -> Result<(), DbErr> {
    logs.pages_undone = 0;
    let limit = trx.get_undo_no();
    let rseg_id = trx.lock_inner().rseg_id.ok_or(DbErr::Corruption)?;
    let rseg = sys.rseg(rseg_id).ok_or(DbErr::Corruption)?.clone();
    let mut rseg = rseg.lock().await;
    let mut m = sys.io().mtr().await?;
    let r = async {
        for undo in [logs.insert_undo.as_mut(), logs.update_undo.as_mut()]
            .into_iter()
            .flatten()
        {
            trx_undo_truncate_end(&mut m, &mut rseg, undo, limit).await?;
        }
        Ok::<_, DbErr>(())
    }
    .await;
    m.commit().await?;
    r
}

/// `trx_roll_pop_top_rec`: moves the top of `undo` to the previous record
/// and returns the position of the old top.
async fn pop_top_rec<IO: FspIo + ?Sized>(
    io: &mut IO,
    pages_undone: &mut u32,
    undo: &mut TrxUndo,
) -> Result<UndoRecPos, DbErr> {
    let top =
        UndoRecPos { page_no: undo.top_page_no, offset: undo.top_offset };
    match trx_undo_get_prev_rec(
        io,
        undo.space,
        top,
        undo.hdr_page_no,
        undo.hdr_offset,
    )
    .await?
    {
        None => undo.empty = true,
        Some(prev) => {
            if prev.page_no != top.page_no {
                *pages_undone += 1;
            }
            let rec = trx_undo_rec_copy(io, undo.space, prev).await?;
            undo.top_page_no = prev.page_no;
            undo.top_offset = prev.offset;
            undo.top_undo_no = trx_undo_rec_get_undo_no(&rec)?;
        }
    }
    Ok(top)
}

impl Trx {
    /// `trx_roll_pop_top_rec_of_trx`: the undo record with the highest
    /// undo number `>= limit` over both undo logs, removed from the log
    /// (the undo number of the transaction becomes its number), or `None`
    /// when the rollback is complete (the logs are then truncated).
    pub async fn roll_pop_top_rec(
        &self,
        limit: u64,
    ) -> Result<Option<UndoRecToApply>, DbErr> {
        let sys = self.sys_handle()?;
        let mut logs = self.undo_logs().await;
        if logs.pages_undone >= TRX_ROLL_TRUNC_THRESHOLD {
            try_truncate(sys, self, &mut logs).await?;
        }
        let ins = logs
            .insert_undo
            .as_ref()
            .filter(|u| !u.empty)
            .map(|u| u.top_undo_no);
        let upd = logs
            .update_undo
            .as_ref()
            .filter(|u| !u.empty)
            .map(|u| u.top_undo_no);
        let use_update = match (ins, upd) {
            (None, None) => None,
            (Some(_), None) => Some(false),
            (None, Some(_)) => Some(true),
            (Some(i), Some(u)) => Some(u > i),
        };
        let top = match use_update {
            Some(true) => upd,
            Some(false) => ins,
            None => None,
        };
        let Some(top_no) = top.filter(|&t| limit <= t) else {
            try_truncate(sys, self, &mut logs).await?;
            return Ok(None);
        };
        let logs = &mut *logs;
        let mut pages_undone = logs.pages_undone;
        let undo = if use_update == Some(true) {
            logs.update_undo.as_mut()
        } else {
            logs.insert_undo.as_mut()
        }
        .ok_or(DbErr::Corruption)?;
        let roll_ptr = undo.roll_ptr(undo.top_page_no, undo.top_offset);
        let mut m = sys.io().mtr().await?;
        let r = async {
            let pos = pop_top_rec(&mut m, &mut pages_undone, undo).await?;
            trx_undo_rec_copy(&mut m, undo.space, pos).await
        }
        .await;
        m.commit().await?;
        let rec = r?;
        logs.pages_undone = pages_undone;
        let pars = trx_undo_rec_get_pars(&rec)?;
        let mut inner = self.lock_inner();
        if pars.undo_no != top_no || pars.undo_no + 1 != inner.undo_no {
            return Err(DbErr::Corruption);
        }
        self.set_undo_no_pub(&mut inner, pars.undo_no);
        Ok(Some(UndoRecToApply { rec, pars, roll_ptr }))
    }

    /// `trx_general_rollback`: rolls back the whole transaction
    /// (`savept == None`, then commits it, releasing its locks) or back to
    /// `savept` (keeping the locks).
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
        self.undo_logs().await.pages_undone = 0;
        while let Some(rec) = self.roll_pop_top_rec(limit).await? {
            if rec.pars.rec_type == crate::trx::trx0rec::TRX_UNDO_INSERT_REC {
                row.undo_insert(self, &rec).await?;
            } else {
                row.undo_modify(self, &rec).await?;
            }
        }
        row.finish(self).await;
        if savept.is_none() {
            self.commit().await?;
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

impl TrxSys {
    /// `trx_rollback_or_clean_recovered`: rolls back the active
    /// transactions recovered from the undo logs and cleans up the
    /// committed ones; prepared transactions are left for the client.
    /// Dropping the table of an interrupted `TRX_DICT_OP_TABLE`
    /// transaction is left to the caller (the dictionary layer).
    pub async fn rollback_or_clean_recovered<R: RowUndo>(
        &self,
        recovered: &[std::sync::Arc<Trx>],
        row: &mut R,
    ) -> Result<(), DbErr> {
        for trx in recovered {
            match trx.state() {
                TrxState::CommittedInMemory => {
                    trx.cleanup_at_db_startup().await?
                }
                TrxState::Active => trx.rollback(row).await?,
                TrxState::Prepared | TrxState::NotStarted => {}
            }
        }
        Ok(())
    }
}
