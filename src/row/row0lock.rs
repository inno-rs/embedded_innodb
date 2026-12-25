//! Record locks set by the row layer for reads (`sel_set_rec_lock`,
//! `row_ins_set_shared_rec_lock`, `row_ins_set_exclusive_rec_lock`),
//! with the implicit-lock conversion of
//! `lock_clust_rec_read_check_and_lock` and
//! `lock_sec_rec_read_check_and_lock`.

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    btr::{btr0btr::page_ref, btr0io::BtrIo},
    innodb::innodb0types::{DbErr, PageId},
    lock::lock0types::{LockMode, TypeMode},
    page::page0page::{
        page_get_max_trx_id, page_rec_get_heap_no, page_rec_is_supremum,
    },
    row::{
        row0row::row_get_rec_trx_id,
        row0trx::{RowTrx, impl_lock_holder, lock_status, trx_handle},
        row0types::{RecCopy, RowIndex},
        row0vers::row_vers_impl_x_locked,
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    row::row0shuttle_tests,
    tests::{test0shuttle::bug_is_planted, test0shuttle_disk::pause},
};

/// Locks the record `rec` (or the supremum) of `page` of `index` in
/// `mode` (`LOCK_S` / `LOCK_X`) with `gap_mode` (`LOCK_ORDINARY`,
/// `LOCK_GAP`, `LOCK_REC_NOT_GAP`), converting an implicit lock of
/// another active transaction first. A wait is left in `rt.wait`.
pub async fn set_rec_lock<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    page: PageId,
    rec: usize,
    mode: LockMode,
    gap_mode: TypeMode,
) -> Result<(), DbErr> {
    let pref = page_ref(io, page).await?;
    let (heap_no, max_trx_id) = {
        let p = io.page(page.space_id, page.page_no).await?;
        (page_rec_get_heap_no(p, rec), page_get_max_trx_id(p).0)
    };
    let mut holder = None;
    if !page_rec_is_supremum(rec) {
        let r = {
            let p = io.page(page.space_id, page.page_no).await?;
            RecCopy::from_buf(p, rec, &index.def)?
        };
        let holder_id = if index.is_clust() {
            Some(row_get_rec_trx_id(rt.table, &r)?)
        } else if max_trx_id >= rt.sys.min_trx_id() {
            row_vers_impl_x_locked(io, rt.sys, rt.table, index, &r).await?
        } else {
            None
        };
        #[cfg(test)]
        let holder_id = holder_id.filter(|_| {
            index.is_clust() || !is_planted(Plant::SecondaryLocksForgotten)
        });
        holder = holder_id.and_then(|id| impl_lock_holder(rt.sys, rt.trx, id));
        // The holder may commit now. The tests with Shuttle wait for that.
        #[cfg(all(test, innodb_shuttle))]
        if holder.is_some() {
            if bug_is_planted(row0shuttle_tests::HOLDER_OVERLOOKED) {
                holder = None;
            }
            pause(100).await;
        }
    }
    let me = trx_handle(rt.trx);
    let lidx = index.lock_index();
    let status = if index.is_clust() {
        rt.lock_sys.clust_rec_read_check_and_lock(
            0,
            &me,
            pref,
            heap_no,
            lidx,
            mode,
            gap_mode,
            holder.as_ref(),
        )?
    } else {
        rt.lock_sys.sec_rec_read_check_and_lock(
            0,
            &me,
            pref,
            heap_no,
            lidx,
            mode,
            gap_mode,
            holder.as_ref(),
        )?
    };
    lock_status(status, &mut rt.wait)
}
