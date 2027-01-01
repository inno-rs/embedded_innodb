//! The undo record of a change of a clustered index
//! (`trx_undo_report_row_operation` in `trx/trx0rec.c`).
//!
//! It is written in the mini-transaction of the change, and it is the first
//! thing that this changes (`docs/design/synchronous-core.md`). So there are two
//! calls. [`Trx::undo_reserve`] builds the record, latches all pages that it
//! needs, and may stop. [`Trx::undo_write`] writes it and can't stop any more.
//! In between, the caller finds out whether it can do the rest.
//!
//! A caller that already knows that uses [`Trx::undo_insert`] or
//! [`Trx::undo_modify`]. They put the record straight into its page, if the
//! transaction has its log and the page has room.
//!
//! No mutex is held in between. Only the statement that runs changes the undo
//! logs of its transaction, and the pages stay latched: the last one of the log
//! or that of a cached segment, or else the header pages of the rollback segment
//! and of the tablespace.

#[cfg(test)]
use crate::mtr::{mtr0env::EnvMtr, mtr0types::MtrLogMode};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    fsp::{fsp0ahead::Ahead, fsp0io::FspIo},
    innodb::innodb0types::{DbErr, SpaceId},
    mtr::mtr0stop::Stop,
    trx::{
        trx0rec::{
            ExtPrefix, ModifyOp, ModifyRec, ModifyReported, NewUndoRec,
            NoExtern, RollPtr, UndoField, trx_undo_page_report_insert,
            trx_undo_page_report_modify, undo_page_has_room,
        },
        trx0rseg::{RsegPages, TrxRseg},
        trx0trx::{Trx, TrxUndoLogs},
        trx0types::{TrxDictOp, TrxState},
        trx0undo::{
            TrxUndo, TrxUndoType, trx_undo_add_rec, trx_undo_create,
            trx_undo_mark_as_dict_operation, trx_undo_start_cached,
            trx_undo_start_in_cached, undo_page, undo_page_mut,
        },
    },
    ut::ut0probe::probe,
};
#[cfg(all(test, innodb_shuttle))]
use crate::{row::row0shuttle_tests, tests::test0shuttle::bug_is_planted};

/// The log that gets an undo record.
#[derive(Clone, Debug)]
enum Log {
    /// The transaction has it already.
    Own(TrxUndo),
    /// It begins in this cached segment.
    Cached(TrxUndo),
    /// It begins in a new segment.
    New,
}

/// An undo record with its place.
#[derive(Clone, Debug)]
pub(crate) struct UndoPlan {
    rec: NewUndoRec,
    undo_no: u64,
    /// The table of the row.
    changed: u64,
    log: Log,
    rseg: RsegPages,
    trx_id: u64,
    support_xa: bool,
    /// The log gets the mark of a dictionary operation with this table id.
    mark: Option<u64>,
    /// The log gets a new page, or begins in a new segment.
    grows: bool,
}

/// What [`UndoPlan::write_pages`] has made of the log and its rollback segment.
struct Written {
    undo: TrxUndo,
    rseg: RsegPages,
    roll_ptr: RollPtr,
}

impl UndoPlan {
    /// Writes the record. This changes nothing in memory, so that a dry run can
    /// call it, too.
    fn write_pages<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        rec: NewUndoRec,
    ) -> Result<Written, Stop> {
        let mut rseg = self.rseg;
        let (id, xa) = (self.trx_id, self.support_xa);
        let mut undo = match self.log.clone() {
            Log::Own(undo) => undo,
            Log::Cached(mut undo) => {
                trx_undo_start_cached(io, &mut undo, id, xa)?;
                undo
            }
            Log::New => {
                let undo_type = rec.undo_type;
                trx_undo_create(io, &mut rseg, undo_type, id, xa)?
            }
        };
        // The mark for recovery, also in a log from before the DDL (1.0.6
        // marks only a new one).
        if let Some(table_id) = self.mark {
            trx_undo_mark_as_dict_operation(io, &mut undo, table_id)?;
        }
        let roll_ptr =
            trx_undo_add_rec(io, &mut rseg, &mut undo, rec, self.undo_no)?;
        Ok(Written { undo, rseg, roll_ptr })
    }

    /// Does on `ahead` what [`Trx::undo_write`] is going to do to `space`.
    pub(crate) fn run_ahead(
        &self,
        ahead: &mut Ahead<'_>,
        space: SpaceId,
    ) -> Result<(), Stop> {
        if self.grows && self.rseg.space == space {
            self.write_pages(ahead, self.rec.clone())?;
        }
        Ok(())
    }
}

/// The log of `undo_type`.
pub(super) fn log_of(
    logs: &mut TrxUndoLogs,
    undo_type: TrxUndoType,
) -> &mut Option<TrxUndo> {
    match undo_type {
        TrxUndoType::Insert => &mut logs.insert_undo,
        TrxUndoType::Update => &mut logs.update_undo,
    }
}

/// The cached segments and the slots in use of `undo_type`.
fn segments_of(
    rseg: &mut TrxRseg,
    undo_type: TrxUndoType,
) -> (&mut Vec<TrxUndo>, &mut Vec<usize>) {
    match undo_type {
        TrxUndoType::Insert => {
            (&mut rseg.insert_undo_cached, &mut rseg.insert_undo_list)
        }
        TrxUndoType::Update => {
            (&mut rseg.update_undo_cached, &mut rseg.update_undo_list)
        }
    }
}

impl Trx {
    /// The place for the undo record of an insert into the table `table_id`,
    /// whose unique key fields (`dict_index_get_n_unique`) are `key`.
    pub(crate) fn undo_reserve_insert<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        table_id: u64,
        key: &[UndoField<'_>],
    ) -> Result<UndoPlan, Stop> {
        self.undo_reserve(
            io,
            table_id,
            self.undo_rec_of_insert(table_id, key)?,
        )
    }

    /// Writes the undo record of an insert, like [`Self::undo_reserve_insert`]
    /// and [`Self::undo_write`] together. `None` if it had to wait: then nothing
    /// has changed.
    pub(crate) fn undo_insert<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        table_id: u64,
        key: &[UndoField<'_>],
    ) -> Option<Result<RollPtr, DbErr>> {
        let len = key.iter().map(UndoField::max_undo_len).sum::<usize>() + 100;
        let put =
            self.undo_put(io, table_id, TrxUndoType::Insert, len, |p, no| {
                let r = trx_undo_page_report_insert(p, no, table_id, key)?;
                Ok(r.map(|offset| ModifyReported { offset, del_marks: false }))
            });
        if let Some(put) = put.ok()? {
            return Some(put);
        }
        let plan = self.undo_reserve_insert(io, table_id, key).ok()?;
        Some(self.undo_write(io, plan))
    }

    /// [`Self::undo_insert`] for an update or a delete mark of `rec`, which has
    /// no column that is stored externally.
    pub(crate) fn undo_modify<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        table_id: u64,
        rec: &ModifyRec<'_>,
        op: ModifyOp<'_>,
        cmpl_info: u8,
    ) -> Option<Result<RollPtr, DbErr>> {
        let (id, ext, t) = (self.id(), &mut NoExtern, TrxUndoType::Update);
        let len = rec.max_undo_len(op)?;
        let put = self.undo_put(io, table_id, t, len, |p, no| {
            trx_undo_page_report_modify(
                p, id, no, table_id, rec, op, cmpl_info, ext,
            )
        });
        if let Some(put) = put.ok()? {
            return Some(put);
        }
        let plan =
            self.undo_reserve_modify(io, table_id, rec, op, cmpl_info, ext);
        Some(self.undo_write(io, plan.ok()?))
    }

    /// Lets `write` put the next undo record straight into its page, if the
    /// transaction has the log already and the page has room for `max_len`
    /// bytes. Otherwise `None`. It stops if it doesn't get the page. In both cases
    /// nothing has changed. After the first byte nothing waits, and an error is
    /// `Some`: the page counts as changed, and the caller has to stop the engine.
    fn undo_put<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        changed: u64,
        undo_type: TrxUndoType,
        max_len: usize,
        write: impl FnOnce(&mut [u8], u64) -> Result<Option<ModifyReported>, DbErr>,
    ) -> Result<Option<Result<RollPtr, DbErr>>, Stop> {
        #[cfg(test)]
        if is_planted(Plant::UndoPlanned)
            || is_planted(Plant::UndoWrittenTwice)
            || is_planted(Plant::UndoNotLogged)
        {
            return Ok(None);
        }
        let mut logs = self.undo_logs();
        let Some(undo) = log_of(&mut logs, undo_type) else {
            return Ok(None);
        };
        let mut inner = self.lock_inner();
        // A dictionary operation may have to mark the log.
        if inner.state != TrxState::Active
            || inner.dict_operation != TrxDictOp::None
        {
            return Ok(None);
        }
        let undo_no = inner.undo_no;
        let was_half = io.has_half_change();
        // Otherwise the self-check of a debug build finds the bytes first.
        #[cfg(test)]
        if is_planted(Plant::UndoPutFails) {
            let mode = io.set_log_mode(MtrLogMode::MtrLogNone);
            io.set_log_mode(mode);
        }
        let mut page = undo_page_mut(io, undo.space, undo.last_page_no)?;
        // Before the first byte, because what is written after the last record
        // isn't logged if the new one doesn't fit.
        if !undo_page_has_room(page.page_free(), max_len) {
            return Ok(None);
        }
        let rec = page.put_rec(|frame| write(frame, undo_no));
        let ModifyReported { offset, del_marks } = match rec {
            Ok(rec) => rec,
            Err(e) => return Ok(Some(Err(e))),
        };
        undo.del_marks |= del_marks;
        undo.empty = false;
        undo.top_page_no = undo.last_page_no;
        undo.top_offset = offset;
        undo.top_undo_no = undo_no;
        let roll_ptr = undo.roll_ptr(undo.last_page_no, offset);
        self.written(&mut inner, undo_no + 1, changed);
        drop((inner, logs));
        // The rollback finds that the row hasn't changed.
        io.whole_after(was_half);
        probe!(locked, UndoPut {});
        Ok(Some(Ok(roll_ptr)))
    }

    /// The next undo record, for an insert.
    pub(crate) fn undo_rec_of_insert(
        &self,
        table_id: u64,
        key: &[UndoField<'_>],
    ) -> Result<NewUndoRec, DbErr> {
        NewUndoRec::insert(self.get_undo_no(), table_id, key)
    }

    /// The next undo record, for an update or a delete mark of `rec`.
    pub(crate) fn undo_rec_of_modify(
        &self,
        table_id: u64,
        rec: &ModifyRec<'_>,
        op: ModifyOp<'_>,
        cmpl_info: u8,
        ext: &mut dyn ExtPrefix,
    ) -> Result<NewUndoRec, DbErr> {
        let (id, no) = (self.id(), self.get_undo_no());
        NewUndoRec::modify(id, no, table_id, rec, op, cmpl_info, ext)
    }

    /// The place for the undo record of an update or delete mark of the
    /// clustered index record `rec`.
    pub(crate) fn undo_reserve_modify<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        table_id: u64,
        rec: &ModifyRec<'_>,
        op: ModifyOp<'_>,
        cmpl_info: u8,
        ext: &mut dyn ExtPrefix,
    ) -> Result<UndoPlan, Stop> {
        let rec =
            self.undo_rec_of_modify(table_id, rec, op, cmpl_info, ext)?;
        self.undo_reserve(io, table_id, rec)
    }

    /// Finds the place for `rec`, which has the next undo number, and latches
    /// all pages that its write needs. Changes nothing.
    pub(crate) fn undo_reserve<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        changed: u64,
        rec: NewUndoRec,
    ) -> Result<UndoPlan, Stop> {
        let sys = self.sys_handle()?;
        // Only the statement that runs changes these, and the undo record is a
        // part of it.
        let (rseg_id, op, table_id, undo_no, support_xa) = {
            let i = self.lock_inner();
            if i.state != TrxState::Active {
                return Err(DbErr::Error.into());
            }
            let rseg_id = i.rseg_id.ok_or(DbErr::Error)?;
            let op = i.dict_operation;
            (rseg_id, op, i.table_id, i.undo_no, i.support_xa)
        };
        let rseg = sys.rseg(rseg_id).ok_or(DbErr::Corruption)?;
        let own = log_of(&mut self.undo_logs(), rec.undo_type).clone();
        let (log, free) = match own {
            Some(undo) => {
                let p = undo_page(io, undo.space, undo.last_page_no)?;
                let free = p.page_free();
                (Log::Own(undo), free)
            }
            None => loop {
                let first = {
                    let mut rseg = rseg.lock();
                    let cached = segments_of(&mut rseg, rec.undo_type).0;
                    cached.first().cloned()
                };
                let Some(undo) = first else { break (Log::New, 0) };
                let p = undo_page(io, undo.space, undo.hdr_page_no)?;
                let free =
                    trx_undo_start_in_cached(&p, rec.undo_type, support_xa);
                // Another transaction can have taken it before it was latched.
                let mut rseg = rseg.lock();
                let cached = segments_of(&mut rseg, rec.undo_type).0;
                if cached.contains(&undo) {
                    break (Log::Cached(undo), free);
                }
            },
        };
        let grows = matches!(log, Log::New) || !rec.fits(free);
        // If others change its size until the write, that only matters for the
        // limit, and `write_and_keep` adds the difference.
        let pages = rseg.lock().pages;
        // The first table id stays.
        let id = if op == TrxDictOp::Table { table_id } else { 0 };
        let has_mark = match &log {
            Log::Own(u) => u.dict_operation && (u.table_id != 0 || id == 0),
            _ => false,
        };
        let mark = (op != TrxDictOp::None && !has_mark).then_some(id);
        if let (Some(_), Log::Own(u)) = (mark, &log) {
            undo_page(io, u.space, u.hdr_page_no)?;
        }
        let plan = UndoPlan {
            rec,
            undo_no,
            changed,
            log,
            rseg: pages,
            trx_id: self.id(),
            support_xa,
            mark,
            grows,
        };
        if plan.grows {
            let mut ahead = Ahead::new(io.beneath().ok_or(DbErr::Error)?);
            plan.write_pages(&mut ahead, plan.rec.clone())?;
            #[cfg(test)]
            if is_planted(Plant::UndoPageNotLatched) {
                return Ok(plan);
            }
            ahead.finish()?;
        }
        Ok(plan)
    }

    /// Writes the undo record of `plan`, and returns its roll pointer. It never
    /// stops, because [`Self::undo_reserve`] has latched everything in the same
    /// mini-transaction.
    pub(crate) fn undo_write<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        plan: UndoPlan,
    ) -> Result<RollPtr, DbErr> {
        #[cfg(test)]
        let mut plan = plan;
        #[cfg(test)]
        if is_planted(Plant::UndoWrittenTwice) {
            let mut again = plan.clone();
            self.write_and_keep(io, plan)?;
            let undo_type = again.rec.undo_type;
            let log = log_of(&mut self.undo_logs(), undo_type).clone();
            again.log = Log::Own(log.ok_or(DbErr::Error)?);
            // The next number. One below 128 takes one byte.
            again.rec.body[1] += 1;
            again.undo_no += 1;
            plan = again;
        }
        #[cfg(test)]
        let logged = is_planted(Plant::UndoNotLogged)
            .then(|| io.set_log_mode(MtrLogMode::MtrLogNone));
        let was_half = io.has_half_change();
        let r = self.write_and_keep(io, plan);
        if r.is_ok() {
            // The rollback finds that the row hasn't changed.
            io.whole_after(was_half);
        }
        #[cfg(test)]
        if let Some(mode) = logged {
            io.set_log_mode(mode);
        }
        r
    }

    /// Writes the undo record, and then notes in memory what that has changed.
    fn write_and_keep<IO: FspIo + ?Sized>(
        &self,
        io: &mut IO,
        mut plan: UndoPlan,
    ) -> Result<RollPtr, DbErr> {
        let undo_type = plan.rec.undo_type;
        let rec = NewUndoRec {
            undo_type,
            body: std::mem::take(&mut plan.rec.body),
            del_marks: plan.rec.del_marks,
        };
        // `undo_reserve` has run the same on copies. All pages that this read or
        // changed are still latched, also page 0 of the tablespace, so nobody
        // has changed them, and this takes the same way.
        let latched = io.savepoint();
        let r = plan.write_pages(io, rec);
        let Written { undo, rseg, roll_ptr } = r.map_err(Stop::unexpected)?;
        debug_assert_eq!(
            io.savepoint(),
            latched,
            "an undo page was latched late"
        );
        let is_own = matches!(plan.log, Log::Own(_));
        if plan.grows || !is_own {
            let sys = self.sys_handle()?;
            let mut r = sys.rseg(rseg.id).ok_or(DbErr::Corruption)?.lock();
            r.curr_size += rseg.curr_size - plan.rseg.curr_size;
            if !is_own {
                let (cached, in_use) = segments_of(&mut r, undo_type);
                let keeps = false;
                #[cfg(all(test, innodb_shuttle))]
                let keeps = bug_is_planted(row0shuttle_tests::SEGMENT_KEPT);
                cached.retain(|u| keeps || u.id != undo.id);
                in_use.insert(0, undo.id);
            }
        }
        *log_of(&mut self.undo_logs(), undo_type) = Some(undo);
        self.written(&mut self.lock_inner(), plan.undo_no + 1, plan.changed);
        Ok(roll_ptr)
    }
}

/// A change of a row for the tests of undo logs: only its undo record, in a
/// mini-transaction of its own.
#[cfg(test)]
impl Trx {
    pub(crate) async fn report_insert(
        &self,
        table_id: u64,
        key: &[UndoField<'_>],
    ) -> Result<RollPtr, DbErr> {
        self.get_id().await?;
        let sys = self.sys_handle()?;
        let io = sys.io();
        let write = |m: &mut EnvMtr<'_>| {
            let plan = self.undo_reserve_insert(m, table_id, key)?;
            Ok(self.undo_write(m, plan)?)
        };
        io.step(write).await
    }

    /// [`Self::report_insert`] for an update or a delete mark.
    pub(crate) async fn report_modify(
        &self,
        table_id: u64,
        rec: &ModifyRec<'_>,
        op: ModifyOp<'_>,
        cmpl_info: u8,
        ext: &mut (dyn ExtPrefix + Send),
    ) -> Result<RollPtr, DbErr> {
        self.get_id().await?;
        let sys = self.sys_handle()?;
        let io = sys.io();
        let write = |m: &mut EnvMtr<'_>| {
            let plan = self
                .undo_reserve_modify(m, table_id, rec, op, cmpl_info, ext)?;
            Ok(self.undo_write(m, plan)?)
        };
        io.step(write).await
    }
}
