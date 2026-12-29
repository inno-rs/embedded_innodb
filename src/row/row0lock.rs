//! Record locks set by the row layer for reads (`sel_set_rec_lock`,
//! `row_ins_set_shared_rec_lock`, `row_ins_set_exclusive_rec_lock`),
//! with the implicit-lock conversion of
//! `lock_clust_rec_read_check_and_lock` and
//! `lock_sec_rec_read_check_and_lock`.

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    btr::btr0io::BtrIo,
    innodb::innodb0types::{DbErr, PageId},
    lock::{
        lock0lock::LOCK_ONLY_NOW_FLAG,
        lock0trx::TrxHandle,
        lock0types::{
            LOCK_GAP, LOCK_REC_NOT_GAP, LockMode, PageRef, TypeMode,
        },
    },
    mtr::mtr0stop::Stop,
    page::page0page::{
        page_dir_get_n_heap, page_get_max_trx_id, page_rec_get_heap_no,
        page_rec_is_supremum,
    },
    row::{
        row0row::row_get_rec_trx_id,
        row0trx::{RowTrx, impl_lock_holder, lock_status, trx_handle},
        row0types::{RecCopy, RowIndex},
        row0vers::try_impl_x_locked,
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{row::row0shuttle_tests, tests::test0shuttle::bug_is_planted};
#[cfg(all(test, innodb_shuttle))]
use shuttle::rand::{Rng, thread_rng};

/// Locks the record `rec` (or the supremum) of `page` of `index` in
/// `mode` (`LOCK_S` / `LOCK_X`) with `gap_mode` (`LOCK_ORDINARY`,
/// `LOCK_GAP`, `LOCK_REC_NOT_GAP`), converting an implicit lock of
/// another active transaction first. A wait is left in `rt.wait`.
///
/// If it stops, `io` keeps some
/// latches, and the record isn't locked, but the gap before it is, if the lock
/// covers that: whoever goes on from this record would miss a row that comes
/// before it in the meantime.
pub(crate) fn try_set_rec_lock<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    page: PageId,
    rec: usize,
    mode: LockMode,
    gap_mode: TypeMode,
) -> Result<(), Stop> {
    let p = io.held(page)?;
    // For these, it doesn't matter who has changed the record.
    let r = match page_rec_is_supremum(rec) || gap_mode == LOCK_GAP {
        true => None,
        false => Some(RecCopy::from_buf(p, rec, &index.def)?),
    };
    lock_copied_rec(io, rt, index, page, rec, r.as_ref(), mode, gap_mode)
}

/// [`try_set_rec_lock`] for a caller that has the copy `r` of the record, or
/// `None` for a lock on the gap alone or on the supremum.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lock_copied_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    page: PageId,
    rec: usize,
    r: Option<&RecCopy>,
    mode: LockMode,
    gap_mode: TypeMode,
) -> Result<(), Stop> {
    debug_assert!(
        r.is_some() || gap_mode == LOCK_GAP || page_rec_is_supremum(rec)
    );
    let holder_id = match r {
        None => Ok(None),
        Some(r) if index.is_clust() => {
            row_get_rec_trx_id(rt.table, r).map(Some).map_err(Stop::from)
        }
        Some(_)
            if page_get_max_trx_id(io.held(page)?).0 < rt.sys.min_trx_id() =>
        {
            Ok(None)
        }
        Some(r) => try_impl_x_locked(io, rt.sys, rt.table, index, r),
    };
    let holder_id = match holder_id {
        Ok(id) => id,
        Err(stop) => {
            let covers_gap = gap_mode != LOCK_REC_NOT_GAP;
            #[cfg(all(test, innodb_shuttle))]
            let covers_gap = covers_gap
                && !bug_is_planted(row0shuttle_tests::GAP_LEFT_OPEN);
            if covers_gap && !matches!(stop, Stop::Failed(_)) {
                // That never has to wait.
                let p = io.held(page)?;
                lock_held_rec(p, rt, index, page, rec, None, mode, LOCK_GAP)?;
            }
            return Err(stop);
        }
    };
    #[cfg(test)]
    let holder_id = holder_id.filter(|_| {
        index.is_clust() || !is_planted(Plant::SecondaryLocksForgotten)
    });
    let holder = holder_id.and_then(|id| holder_of(rt, id));
    let (p, holder) = (io.held(page)?, holder.as_ref());
    Ok(lock_held_rec(p, rt, index, page, rec, holder, mode, gap_mode)?)
}

/// The transaction `id`, if it is another one that is still active, and so has
/// an implicit lock on the record that it has changed last.
pub(crate) fn holder_of(rt: &RowTrx<'_>, id: u64) -> Option<TrxHandle> {
    let holder = impl_lock_holder(rt.sys, rt.trx, id);
    // The holder may commit now. The tests with Shuttle wait for that.
    #[cfg(all(test, innodb_shuttle))]
    if holder.is_some() {
        let steps = thread_rng().gen_range(0..=100);
        (0..steps).for_each(|_| shuttle::thread::yield_now());
        if bug_is_planted(row0shuttle_tests::HOLDER_OVERLOOKED) {
            return None;
        }
    }
    holder
}

/// [`set_rec_lock`] on the page with the frame `p`, for a caller that knows the
/// `holder` of an implicit lock on the record. For `LOCK_GAP` and the supremum,
/// that doesn't matter.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lock_held_rec(
    p: &[u8],
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    page: PageId,
    rec: usize,
    holder: Option<&TrxHandle>,
    mode: LockMode,
    gap_mode: TypeMode,
) -> Result<(), DbErr> {
    let me = trx_handle(rt.trx);
    let flags = if rt.only_now { LOCK_ONLY_NOW_FLAG } else { 0 };
    let page = PageRef::new(page, page_dir_get_n_heap(p));
    let (heap_no, lidx) = (page_rec_get_heap_no(p, rec), index.lock_index());
    let status = if index.is_clust() {
        rt.lock_sys.clust_rec_read_check_and_lock(
            flags, &me, page, heap_no, lidx, mode, gap_mode, holder,
        )?
    } else {
        rt.lock_sys.sec_rec_read_check_and_lock(
            flags, &me, page, heap_no, lidx, mode, gap_mode, holder,
        )?
    };
    lock_status(status, &mut rt.wait)
}
