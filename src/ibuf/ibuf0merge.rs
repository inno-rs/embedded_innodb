//! Merging buffered entries into index pages (`ibuf_merge_or_delete_for_page`
//! and friends, `ibuf/ibuf0ibuf.c`), the read hook that runs it when a
//! page is read into the buffer pool, and the background merge.
//!
//! # The read hook
//!
//! 1.0.6 merges in `buf_page_io_complete`, in the I/O handler thread that
//! holds the X latch of the page it just read: no other thread can see
//! the page before its buffered entries are in it. The pools call
//! [`IbufReadHook`] from the task that read the page, with the page still
//! X-latched by that task, before any waiter gets the latch. The merge
//! then carries the latch through its mini-transactions
//! ([`Mtr::commit_keep`]), as 1.0.6 re-latches the block recursively in
//! each one.

use crate::{
    btr::{
        btr0btr::{
            btr_page_reorganize, btr_page_tuple_insert, frame, frame_mut,
        },
        btr0cur::{
            BtrCur, btr_cur_del_mark_set_sec_rec, btr_cur_optimistic_delete,
            btr_cur_pessimistic_delete,
        },
        btr0io::{BtrIo, PageLatch},
        btr0pcur::BtrPcur,
        btr0types::{
            BTR_MODIFY_LEAF, BTR_MODIFY_TREE, BTR_NO_LOCKING_FLAG,
            BTR_SEARCH_LEAF,
        },
    },
    buf::pool::{PageGuard, PageWriteGuard, ReadHook, runtime::BoxFuture},
    data::data0types::DTuple,
    fil::fil0types::{FilHeader, FilPageType},
    fut::fut0fut::FilePages,
    ibuf::{
        ibuf0bitmap::{
            ibuf_bitmap_get_bits_held, ibuf_bitmap_set_bits_held,
            ibuf_index_page_calc_free_page, ibuf_try_latch_bitmap_page,
        },
        ibuf0ibuf::{Ibuf, IbufMtr, ibuf_page_never_buffered, mtr_on},
        ibuf0rec::{IbufRec, ibuf_new_search_tuple_build},
        ibuf0types::*,
    },
    innodb::innodb0types::{DbErr, PageId, SpaceId, UNIV_PAGE_SIZE},
    log::log0room::{LOG_ROOM_PER_TASK, LogRoom},
    mtr::{
        mtr0env::{EnvMtr, PageEnv, PoolStack, Waits},
        mtr0mtr::MtrLogSink,
        mtr0stop::Stop,
    },
    page::{
        page0cur::{
            MatchCache, PAGE_CUR_GE, PAGE_CUR_LE, page_cur_search_with_match,
        },
        page0page::{
            page_dir_calc_reserved_space, page_get_infimum_rec,
            page_get_max_insert_size, page_get_max_trx_id,
            page_get_supremum_rec, page_has_prefixes,
            page_header_reset_last_insert_logged, page_is_comp, page_is_leaf,
            page_is_truncated, page_rec_get_next, page_rec_get_prev,
            page_rec_is_infimum, page_rec_is_supremum,
            page_update_max_trx_id_zip,
        },
    },
    rem::{
        rem0rec::{rec_get_converted_size, rec_get_n_fields_old},
        rem0types::{DICT_NORMALIZED, IndexDef},
    },
    ut::{
        ut0latch::{Latch, may_wait_for, note},
        ut0probe::probe,
        ut0sync::{sleep, yield_now},
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    buf::pool::{BufferPool, GetMode, LatchMode},
    ibuf::ibuf0shuttle_tests::{
        BITS_KEPT, DELETED_TWICE, DROP_DOESNT_WAIT, DROP_STOPS_EARLY,
        FAILURE_HIDDEN, MERGED_BY_TWO, MERGED_TOO_LATE, READ_TOO_LATE,
        TRX_ID_LOST, ZIP_IS_EMPTY,
    },
    innodb::innodb0types::TrxId,
    tests::test0shuttle::bug_is_planted,
};
#[cfg(test)]
use crate::{
    fut::fut0fut::waiting,
    tests::{
        test0crash::ASKED_FOR,
        test0rules::{Plant, is_planted},
    },
};
use std::{
    collections::HashSet,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// `IB_RECOVERY_NO_IBUF_MERGE`: from this `force_recovery` on, nothing
/// is merged.
pub const RECOVERY_NO_IBUF_MERGE: usize = 4;

/// What a buffered entry did to its page.
enum Applied {
    Inserted,
    Skipped,
}

/// What [`Ibuf::merge_step`] merges.
struct Merge {
    page: PageId,
    /// The first possible entry for it.
    search: DTuple,
    /// `page` isn't a leaf of an index, so its entries are only deleted.
    corruption: bool,
    /// See [`Ibuf::merge_or_delete_for_page`].
    update_bitmap: bool,
    n_inserts: u64,
    volume: usize,
}

/// How a merge goes on after one of its mini-transactions.
enum Step {
    /// With the next page of the insert buffer.
    Next,
    /// It has to delete the entry at the cursor in a mini-transaction of its
    /// own.
    DeletePessimistic,
    Done,
}

/// Whether the bitmap says that there are entries for `page`. Then `lower` sets
/// its free bits to 0: the entries leave the insert buffer before the bits are
/// set at the end. If the merge fails in between and the page leaves the pool,
/// they would promise room that is used.
fn begin_merge(
    mtr: &mut IbufMtr<'_>,
    page: PageId,
    lower: bool,
) -> Result<bool, Stop> {
    ibuf_try_latch_bitmap_page(mtr, page)?;
    let bit = ibuf_bitmap_get_bits_held(mtr, page, IBUF_BITMAP_BUFFERED)?;
    let has_entries = bit == Some(1);
    if has_entries && lower {
        ibuf_bitmap_set_bits_held(mtr, page, IBUF_BITMAP_FREE, 0)?;
    }
    Ok(has_entries)
}

/// `reset_bit` in `ibuf_merge_or_delete_for_page`: nothing is buffered for
/// `page` any more, and its free bits say what room it has now.
fn reset_bits(mtr: &mut IbufMtr<'_>, page: PageId) -> Result<(), DbErr> {
    ibuf_bitmap_set_bits_held(mtr, page, IBUF_BITMAP_BUFFERED, 0)?;
    if mtr.slot_of(page).is_some() {
        let old = ibuf_bitmap_get_bits_held(mtr, page, IBUF_BITMAP_FREE)?;
        // ibuf_index_page_calc_free(zip_size, block): the modification log
        // room counts on a compressed page.
        let new = ibuf_index_page_calc_free_page(mtr, page)?;
        #[cfg(all(test, innodb_shuttle))]
        let compressed = mtr.space_zip_size(page.space_id)? != 0;
        #[cfg(all(test, innodb_shuttle))]
        let new =
            if compressed && bug_is_planted(ZIP_IS_EMPTY) { 3 } else { new };
        if old != Some(new) {
            ibuf_bitmap_set_bits_held(mtr, page, IBUF_BITMAP_FREE, new)?;
        }
    }
    Ok(())
}

impl Ibuf {
    /// `ibuf_merge_or_delete_for_page`: applies the entries buffered for
    /// `page` to it (`block`: the page, X-latched, just read) and deletes
    /// them from the insert buffer; without a block only deletes them
    /// (the page is being created for another use, or its tablespace is
    /// gone). With `update_bitmap`, clears the BUFFERED bit and sets the
    /// free bits of the merged page.
    ///
    /// If it fails, `block` is still there (unless the log has failed), with
    /// a part of the entries. The others are still buffered, and the
    /// BUFFERED bit is set. The free bits promise nothing meanwhile.
    pub async fn merge_or_delete_for_page(
        &self,
        block: &mut Option<PageWriteGuard<'static>>,
        page: PageId,
        update_bitmap: bool,
    ) -> Result<(), DbErr> {
        if self.force_recovery() >= RECOVERY_NO_IBUF_MERGE
            || trx_sys_hdr_page(page.space_id, page.page_no)
        {
            return Ok(());
        }
        let _merge = block.is_some().then(|| note(Latch::Merge(page)));
        let stack = self.stack()?;
        // A failure says nothing about the entries: they stay.
        let space = match stack.env.fil.acquire(page.space_id).await {
            Ok(s) => Some(s),
            Err(DbErr::TablespaceDeleted) => None,
            Err(e) => return Err(e),
        };
        let zip_size = space.as_ref().map_or(0, |s| s.zip_size());
        if ibuf_page_never_buffered(page.space_id, zip_size, page.page_no) {
            return Ok(());
        }
        let mut pending = None;
        if update_bitmap {
            let merge = match space {
                Some(_) => self.pending_merges_inc(page).await,
                None => None,
            };
            match merge {
                None => {
                    // The tablespace is gone or being dropped, and the drop
                    // deletes its entries. 1.0.6 deletes them here, too. But
                    // then one of the two can miss an entry that it wants to
                    // delete, and take that for a corruption.
                    if let Some(g) = block.take() {
                        g.complete();
                    }
                    #[cfg(all(test, innodb_shuttle))]
                    if bug_is_planted(DELETED_TWICE) {
                        return self
                            .merge_or_delete_low(&stack, block, page, false)
                            .await;
                    }
                    return Ok(());
                }
                Some(p) => {
                    pending = Some(p);
                    let lower = block.is_some();
                    #[cfg(all(test, innodb_shuttle))]
                    let lower = lower && !bug_is_planted(BITS_KEPT);
                    let env = PageEnv::from(stack.clone());
                    let mut waits = Waits::new(&env);
                    let has_entries = loop {
                        let mut mtr = mtr_on(&stack);
                        let r = begin_merge(&mut mtr, page, lower);
                        let r = mtr.end_of_step(r, 0);
                        mtr.commit().await?;
                        match r {
                            Ok(has_entries) => break has_entries,
                            Err(stop) => waits.wait(stop).await?,
                        }
                    };
                    if !has_entries {
                        if let Some(g) = block.take() {
                            g.complete();
                        }
                        return Ok(());
                    }
                }
            }
        }
        // Often the page is read by its caller up to here. The rest is work for
        // a task (`spawn_read` in the buffer pool).
        yield_now().await;
        let r =
            self.merge_or_delete_low(&stack, block, page, update_bitmap).await;
        drop(pending);
        r
    }

    async fn merge_or_delete_low<'s>(
        &self,
        stack: &'s Arc<PoolStack>,
        kept: &mut Option<PageWriteGuard<'static>>,
        page: PageId,
        update_bitmap: bool,
    ) -> Result<(), DbErr> {
        let search = ibuf_new_search_tuple_build(page.space_id, page.page_no);
        let mut corruption = false;
        let mut block: Option<PageWriteGuard<'s>> = kept.take();
        if let Some(g) = &block {
            let b: &[u8] = g.as_ref();
            let ty = FilHeader::of(b).page_type.get();
            if ty != FilPageType::Index as u16 || !page_is_leaf(b) {
                corruption = true;
                tracing::error!(
                    %page,
                    page_type = ty,
                    "corruption in the tablespace: the ibuf bitmap shows \
                     buffered entries for a page that is not an index \
                     leaf; discarding them (run CHECK TABLE)"
                );
            }
        }
        #[cfg(test)]
        if update_bitmap && is_planted(Plant::MergeMarkedFirst) {
            let mut mtr = mtr_on(stack);
            waiting(&mut mtr, |io| ibuf_try_latch_bitmap_page(io, page))
                .await?;
            let bit = IBUF_BITMAP_BUFFERED;
            ibuf_bitmap_set_bits_held(&mut mtr, page, bit, 0)?;
            mtr.commit().await?;
        }
        let (n_inserts, volume) = (0, 0);
        let mut merge = Merge {
            page,
            search,
            corruption,
            update_bitmap,
            n_inserts,
            volume,
        };
        let env = PageEnv::from(stack.clone());
        let mut waits = Waits::new(&env);
        loop {
            let mut mtr = mtr_on(stack);
            if let Some(g) = block.take() {
                mtr.adopt(PageGuard::Write(g));
            }
            let mut pcur = BtrPcur::new(&self.index);
            let r = self.merge_step(&mut mtr, &mut pcur, &mut merge);
            if matches!(r, Err(Stop::Failed(_))) {
                // See below.
                mtr.whole_after(false);
            }
            let r = mtr.end_of_step(r, 0);
            if matches!(r, Ok(Step::Done)) {
                let block = mtr.commit_keep(page)?;
                if let Some(g) = block {
                    g.complete();
                }
                probe!(stop);
                break;
            }
            // Also after an error: what was changed must be logged. It isn't
            // half a change: an entry that is there already is merged again.
            // If the directory of the page is damaged, an insert can fail with
            // the record on the page, but not in the log. The page is written
            // before anybody gets it, and the next merge finds the record.
            block = mtr.commit_keep(page)?;
            probe!(stop);
            // The page stays latched during these waits, because nobody may see
            // it before all of its entries are merged.
            let r = match r {
                Ok(Step::DeletePessimistic) => {
                    // The other task has more time to delete the entry.
                    #[cfg(all(test, innodb_shuttle))]
                    if bug_is_planted(MERGED_BY_TWO) {
                        for _ in 0..50 {
                            yield_now().await;
                        }
                    }
                    let space = page.space_id;
                    self.delete_rec_pessimistic(stack, &pcur, space).await
                }
                Ok(_) => Ok(()),
                Err(stop) => waits.wait(stop).await,
            };
            if let Err(e) = r {
                *kept = block.and_then(PageWriteGuard::into_owned);
                return Err(e);
            }
        }
        let mut d = self.data.lock();
        d.n_merges += 1;
        d.n_merged_recs += merge.n_inserts;
        Ok(())
    }

    /// Merges the entries for the page that are on one page of the insert
    /// buffer, and deletes them there. After the last one the bits of the page
    /// are set. The bitmap page is latched before the first change, though only
    /// the last step changes it.
    fn merge_step(
        &self,
        mtr: &mut IbufMtr<'_>,
        pcur: &mut BtrPcur,
        merge: &mut Merge,
    ) -> Result<Step, Stop> {
        self.try_open_on_entry(mtr, pcur, &merge.search)?;
        if merge.update_bitmap {
            ibuf_try_latch_bitmap_page(mtr, merge.page)?;
        }
        let step = self.merge_entries(mtr, pcur, merge)?;
        if matches!(step, Step::Done) && merge.update_bitmap {
            reset_bits(mtr, merge.page)?;
        }
        Ok(step)
    }

    /// Opens `pcur` on the first entry from `search` on, or behind the last one
    /// of the insert buffer.
    fn try_open_on_entry<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
        pcur: &mut BtrPcur,
        search: &DTuple,
    ) -> Result<(), Stop> {
        let (mode, latch) = (PAGE_CUR_GE, BTR_MODIFY_LEAF);
        pcur.try_open(io, &self.index, search, mode, latch)?;
        while !pcur.is_on_user_rec() && pcur.try_move_to_next(io)? {}
        Ok(())
    }

    /// [`Self::merge_step`] with everything latched.
    fn merge_entries(
        &self,
        mtr: &mut IbufMtr<'_>,
        pcur: &mut BtrPcur,
        merge: &mut Merge,
    ) -> Result<Step, DbErr> {
        let page = merge.page;
        loop {
            if !pcur.is_on_user_rec() {
                return Ok(Step::Done);
            }
            let ip = frame(mtr, pcur.page())?;
            let rec = IbufRec::new(ip, pcur.rec())?;
            if rec.space_page()? != (page.space_id, page.page_no) {
                if mtr.slot_of(page).is_some() {
                    frame_mut(mtr, page)?.redo_zip(|p, z, r| {
                        page_header_reset_last_insert_logged(p, z, r)
                    });
                }
                return Ok(Step::Done);
            }
            if merge.corruption {
                tracing::warn!(%page, "discarding a record from the insert buffer");
            } else if mtr.slot_of(page).is_some() {
                let max_trx_id = page_get_max_trx_id(ip);
                let (entry, mut dummy) = rec.build_entry()?;
                #[cfg(all(test, innodb_shuttle))]
                let max_trx_id = if bug_is_planted(TRX_ID_LOST) {
                    TrxId(0)
                } else {
                    max_trx_id
                };
                frame_mut(mtr, page)?.redo_zip(|p, z, r| {
                    page_update_max_trx_id_zip(p, z, max_trx_id, r)
                });
                if page_is_truncated(frame(mtr, page)?) {
                    // The types of the entry don't say it, but only a page
                    // with normalised keys has this format.
                    dummy.type_ |= DICT_NORMALIZED;
                }
                merge.volume += rec_get_converted_size(&dummy, &entry, 0)?
                    + page_dir_calc_reserved_space(frame(mtr, page)?, 1);
                if merge.volume
                    > 4 * UNIV_PAGE_SIZE / IBUF_PAGE_SIZE_PER_FREE_SPACE
                {
                    tracing::error!(%page, merge.volume, "buffered entries exceed the free space limit");
                }
                insert_to_index_page(mtr, page, &entry, &dummy)?;
            }
            merge.n_inserts += 1;
            // ibuf_delete_rec.
            let cursor = &mut pcur.btr_cur;
            let delete = btr_cur_optimistic_delete(mtr, cursor, &self.index);
            if delete.map_err(Stop::unexpected)? {
                if pcur.is_after_last_on_page() {
                    return Ok(Step::Next);
                }
                continue;
            }
            // A pessimistic delete: store the position, commit, and
            // restore under the tree latch and ibuf_mutex.
            pcur.store_position(mtr, &self.index)?;
            return Ok(Step::DeletePessimistic);
        }
    }

    /// The pessimistic half of `ibuf_delete_rec`: restores `pcur` with
    /// `BTR_MODIFY_TREE` under `ibuf_mutex` in a mini-transaction of its
    /// own and deletes the record.
    async fn delete_rec_pessimistic(
        &self,
        stack: &Arc<PoolStack>,
        pcur: &BtrPcur,
        space: SpaceId,
    ) -> Result<(), DbErr> {
        let found = self.step(stack, |mtr| {
            let _g = self.mutex.lock();
            // A try that stops leaves the cursor anywhere.
            let mut pcur = pcur.clone();
            let mode = BTR_MODIFY_TREE;
            let old = pcur.try_restore_position(mtr, &self.index, mode)?;
            if old.is_some() {
                return Ok(false);
            }
            mtr.try_latch(self.index.root_page_id(), PageLatch::X)?;
            let cursor = &mut pcur.btr_cur;
            btr_cur_pessimistic_delete(mtr, true, cursor, &self.index)?;
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(READ_TOO_LATE) {
                let page = PageId { space_id: space, page_no: 0 };
                ibuf_try_latch_bitmap_page(mtr, page)?;
            }
            self.size_update(mtr)?;
            Ok(true)
        });
        let found = found.await;
        probe!(MergedEntryDeleted {});
        if found? {
            return Ok(());
        }
        match stack.env.fil.acquire(space).await {
            // The tablespace was dropped; another thread may have deleted the
            // entry.
            Err(DbErr::TablespaceDeleted) => Ok(()),
            Err(e) => Err(e),
            Ok(_) => {
                tracing::error!(space, "ibuf cursor restoration fails");
                Err(DbErr::Corruption)
            }
        }
    }

    /// `ibuf_delete_for_discarded_space`: deletes every entry buffered
    /// for `space` (dropped or discarded), without touching its bitmap.
    /// The caller holds no page latches: this waits for room in the log
    /// before each page of entries, which 1.0.6 does not.
    pub async fn delete_for_discarded_space(
        &self,
        space: SpaceId,
    ) -> Result<(), DbErr> {
        let stack = self.stack()?;
        let search = ibuf_new_search_tuple_build(space, 0);
        let env = PageEnv::from(stack.clone());
        let mut n = 0u64;
        loop {
            let step =
                |mtr: &mut EnvMtr<'_>| self.discard_step(mtr, &search, space);
            let (n_deleted, step, pcur) = env.step(step).await?;
            n += n_deleted;
            match step {
                Step::Next => {}
                Step::Done => break,
                Step::DeletePessimistic => {
                    self.delete_rec_pessimistic(&stack, &pcur, space).await?;
                    #[cfg(all(test, innodb_shuttle))]
                    if bug_is_planted(DROP_STOPS_EARLY) {
                        break;
                    }
                }
            }
        }
        let mut d = self.data.lock();
        d.n_merges += 1;
        d.n_merged_recs += n;
        Ok(())
    }

    /// Deletes the entries for `space` that are on one page of the insert
    /// buffer, and says how many, how to go on, and where it is.
    fn discard_step<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
        search: &DTuple,
        space: SpaceId,
    ) -> Result<(u64, Step, BtrPcur), Stop> {
        let mut pcur = BtrPcur::new(&self.index);
        self.try_open_on_entry(io, &mut pcur, search)?;
        let mut n = 0;
        while pcur.is_on_user_rec() {
            let p = frame(io, pcur.page())?;
            if IbufRec::new(p, pcur.rec())?.space()? != space {
                return Ok((n, Step::Done, pcur));
            }
            n += 1;
            let cursor = &mut pcur.btr_cur;
            let delete = btr_cur_optimistic_delete(io, cursor, &self.index);
            if !delete? {
                pcur.store_position(io, &self.index)?;
                return Ok((n, Step::DeletePessimistic, pcur));
            }
        }
        let step = if n == 0 { Step::Done } else { Step::Next };
        Ok((n, step, pcur))
    }

    /// `ibuf_update_max_tablespace_id`: the largest space id with
    /// buffered entries (0 if none); the caller makes new tablespaces get
    /// larger ids (`fil_set_max_space_id_if_bigger`).
    pub async fn max_tablespace_id(&self) -> Result<SpaceId, DbErr> {
        let env = PageEnv::from(self.stack()?);
        env.read_step(|io| {
            let mut pcur = BtrPcur::new(&self.index);
            let latch = BTR_SEARCH_LEAF;
            pcur.try_open_at_index_side(io, false, &self.index, latch)?;
            let p = frame(io, pcur.page())?;
            // Only the root can be empty.
            let last = page_rec_get_prev(p, page_get_supremum_rec(p))?;
            if page_rec_is_infimum(last) {
                return Ok(0);
            }
            Ok(IbufRec::new(p, last)?.space()?)
        })
        .await
    }

    /// `fil_inc_pending_ibuf_merges`: `None` if the tablespace is being
    /// dropped; otherwise a token that keeps the merge pending until dropped.
    ///
    /// If the entries of `page` are being merged or deleted already, it waits
    /// for the end of that, or both would delete the same entry. The latch of
    /// the page doesn't keep them apart: whoever uses a freed page again
    /// deletes its entries before they latch it, while others still read it.
    pub(super) async fn pending_merges_inc(
        &self,
        page: PageId,
    ) -> Option<PendingMerge<'_>> {
        loop {
            let ended = self.merge_ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            {
                let mut m = self.pending.lock();
                if m.dropping.contains(&page.space_id) {
                    return None;
                }
                let is_first = m.pages.insert(page);
                #[cfg(all(test, innodb_shuttle))]
                let is_first = is_first || bug_is_planted(MERGED_BY_TWO);
                if is_first {
                    return Some(PendingMerge { ibuf: self, page });
                }
            }
            may_wait_for("another merge of the page");
            ended.await;
        }
    }

    /// Marks `space` as being dropped (no new merges read its bitmap) and
    /// waits until its pending merges are done (`fil_delete_tablespace`
    /// waits for `n_pending_ibuf_merges`). Then deletes its entries.
    pub async fn drop_space(&self, space: SpaceId) -> Result<(), DbErr> {
        self.pending.lock().dropping.insert(space);
        loop {
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(DROP_DOESNT_WAIT) {
                break;
            }
            let any_left = |m: &PendingMerges| {
                m.pages.iter().any(|p| p.space_id == space)
            };
            if !any_left(&self.pending.lock()) {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        let r = self.delete_for_discarded_space(space).await;
        self.pending.lock().dropping.remove(&space);
        r
    }
}

/// Pending merges (`fil_space_t::n_pending_ibuf_merges`).
#[derive(Default)]
pub(crate) struct PendingMerges {
    /// The pages whose entries are being merged or deleted.
    pages: HashSet<PageId>,
    dropping: HashSet<SpaceId>,
}

pub(super) struct PendingMerge<'a> {
    ibuf: &'a Ibuf,
    page: PageId,
}

impl Drop for PendingMerge<'_> {
    fn drop(&mut self) {
        self.ibuf.pending.lock().pages.remove(&self.page);
        self.ibuf.merge_ended.notify_waiters();
    }
}

/// `ibuf_insert_to_index_page`: inserts `entry` (described by `dummy`) into
/// the leaf `page` X-latched by `mtr`, or delete-unmarks an equal record.
pub(super) fn insert_to_index_page(
    mtr: &mut IbufMtr<'_>,
    page: PageId,
    entry: &DTuple,
    dummy: &IndexDef,
) -> Result<(), DbErr> {
    let (comp, first_n) = {
        let p = frame(mtr, page)?;
        let first = page_rec_get_next(p, page_get_infimum_rec(p))?;
        let n = if !dummy.comp {
            rec_get_n_fields_old(p, first)
        } else if page_rec_is_supremum(first) && !page_has_prefixes(p) {
            // Only in the prefix format can there be empty leaves.
            1
        } else {
            dummy.fields.len()
        };
        (page_is_comp(p), n)
    };
    if comp != dummy.comp {
        tracing::error!(%page, "insert buffer entry: the compact flag does not match the page; the table is probably corrupt");
        return Ok(());
    }
    if first_n != entry.n_fields {
        tracing::error!(%page, "insert buffer entry: the number of fields does not match the page; the table is probably corrupt");
        return Ok(());
    }
    let (rec, low_match) = {
        let p = frame(mtr, page)?;
        let mut m = MatchCache::default();
        let rec =
            page_cur_search_with_match(p, dummy, entry, PAGE_CUR_LE, &mut m)?;
        (rec, m.low_fields)
    };
    if low_match == entry.n_fields_cmp {
        // btr_cur_del_unmark_for_ibuf.
        let cur = BtrCur::new(page, rec);
        btr_cur_del_mark_set_sec_rec(
            mtr,
            BTR_NO_LOCKING_FLAG,
            &cur,
            dummy,
            false,
            &mut None,
        )?;
        return Ok(());
    }
    if tuple_insert(mtr, page, rec, entry, dummy)? {
        return Ok(());
    }
    // It did not fit: reorganize and retry; this time it must fit. (On a
    // compressed page the reorganization may fail to compress; 1.0.6
    // ignores that and lets the second insert fail.)
    btr_page_reorganize(mtr, page, dummy)?;
    let rec = {
        let p = frame(mtr, page)?;
        page_cur_search_with_match(
            p,
            dummy,
            entry,
            PAGE_CUR_LE,
            &mut MatchCache::default(),
        )?
    };
    if !tuple_insert(mtr, page, rec, entry, dummy)? {
        let zip_size = mtr.space_zip_size(page.space_id)?;
        let free = page_get_max_insert_size(frame(mtr, page)?, 1);
        let bits = ibuf_bitmap_get_bits_held(mtr, page, IBUF_BITMAP_FREE)?;
        tracing::error!(
            %page,
            free,
            dtuple_size = rec_get_converted_size(dummy, entry, 0)?,
            zip_size,
            ?bits,
            "insert buffer insert fails: the page does not have the space \
             the bitmap promised; the table is probably corrupt"
        );
        // The entry is lost. Tests must not pass over that. A panic isn't
        // enough: nobody waits for the task that reads the page. Shuttle
        // sees it.
        #[cfg(innodb_shuttle)]
        panic!("a buffered entry for {page} is lost: no room");
        #[cfg(all(any(test, feature = "test-hooks"), not(innodb_shuttle)))]
        {
            use std::io::Write;
            // Unlike `eprintln`, this isn't captured by the test.
            let _ = writeln!(
                std::io::stderr(),
                "a buffered entry for {page} is lost: no room"
            );
            std::process::abort();
        }
    }
    Ok(())
}

/// `page_cur_tuple_insert` of `entry` after `rec` of `page` (with the
/// compressed image of a compressed page: `page_cur_insert_rec_zip`,
/// which may reorganize the page), logged. `false` if it does not fit.
fn tuple_insert(
    mtr: &mut IbufMtr<'_>,
    page: PageId,
    rec: usize,
    entry: &DTuple,
    dummy: &IndexDef,
) -> Result<bool, DbErr> {
    let mut cur = BtrCur::new(page, rec);
    Ok(btr_page_tuple_insert(mtr, &mut cur, dummy, entry, 0)?.is_some())
}

/// The read hook the insert buffer installs in the buffer pool.
#[derive(Debug)]
pub struct IbufReadHook(pub Weak<Ibuf>);

impl ReadHook for IbufReadHook {
    fn wants(&self, id: PageId) -> bool {
        let Some(ibuf) = self.0.upgrade() else { return false };
        ibuf.merges_allowed()
            && !trx_sys_hdr_page(id.space_id, id.page_no)
            && !ibuf_page_never_buffered(
                id.space_id,
                ibuf.space_zip_size(id.space_id),
                id.page_no,
            )
    }

    fn try_room(&self) -> Option<LogRoom> {
        let stack = self.0.upgrade()?.stack().ok()?;
        stack.log.try_log_room(LOG_ROOM_PER_TASK)
    }

    fn on_read(
        &self,
        page: PageWriteGuard<'static>,
    ) -> BoxFuture<'static, Result<(), (PageWriteGuard<'static>, DbErr)>> {
        let ibuf = self.0.clone();
        Box::pin(async move {
            let Some(ibuf) = ibuf.upgrade() else {
                page.complete();
                return Ok(());
            };
            let id = page.page_id();
            #[cfg(all(test, innodb_shuttle))]
            let page = if bug_is_planted(MERGED_TOO_LATE) {
                page.complete();
                crate::tests::test0shuttle_disk::pause(100).await;
                let stack = ibuf.stack().unwrap();
                let (x, get) = (LatchMode::Exclusive, GetMode::IfInPool);
                match stack.pool.get_owned(id, x, get).await.unwrap() {
                    Some(PageGuard::Write(page)) => page,
                    _ => return Ok(()),
                }
            } else {
                page
            };
            let mut block = Some(page);
            let r = ibuf.merge_or_delete_for_page(&mut block, id, true).await;
            let Err(e) = r else {
                if let Some(g) = block {
                    g.complete();
                }
                return Ok(());
            };
            tracing::error!(%id, ?e, "insert buffer merge failed");
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(FAILURE_HIDDEN) {
                if let Some(g) = block {
                    g.complete();
                }
                return Ok(());
            }
            match block {
                Some(page) => Err((page, e)),
                None => Ok(()),
            }
        })
    }
}

/// `PCT_IO(p)`: `p` percent of the I/O capacity, in pages.
pub fn pct_io(io_capacity: usize, p: usize) -> usize {
    io_capacity * p / 100
}

impl Ibuf {
    /// `ibuf_update_max_tablespace_id`: new tablespaces get ids above
    /// every space id with buffered entries.
    pub async fn update_max_tablespace_id(&self) -> Result<(), DbErr> {
        let id = self.max_tablespace_id().await?;
        self.stack()?.env.fil.set_max_space_id_if_bigger(id);
        Ok(())
    }

    /// The insert buffer merge of a slow shutdown (`srv_master_thread`
    /// with `srv_fast_shutdown == 0`): contracts by `PCT_IO(100)` pages
    /// until nothing is left. The caller skips it for
    /// `IB_SHUTDOWN_NO_IBUFMERGE_PURGE`. Returns the bytes merged.
    pub async fn shutdown_merge(
        &self,
        io_capacity: usize,
    ) -> Result<usize, DbErr> {
        if !self.merges_allowed() {
            return Ok(0);
        }
        let n = pct_io(io_capacity, 100).max(1);
        let mut total = 0;
        // Bounded: a page that cannot be read keeps its entries.
        for _ in 0..1_000_000 {
            let bytes = self.contract_for_n_pages(true, n).await?;
            if bytes == 0 {
                break;
            }
            total += bytes;
        }
        Ok(total)
    }

    /// Starts the background merge of `srv_master_thread`: every second
    /// `ibuf_contract_for_n_pages(TRUE, PCT_IO(5))`, or `PCT_IO(100)` when
    /// the insert buffer is over half its maximum size (1.0.6 does that
    /// when the server is idle). It doesn't wait for the next second when an
    /// insert finds the insert buffer too large. `io_capacity` can change
    /// meanwhile. Stops when the handle is dropped or
    /// [stopped](IbufBackground::stop), or when the insert buffer is gone.
    pub fn spawn_background(
        self: &Arc<Self>,
        io_capacity: Arc<AtomicU64>,
    ) -> IbufBackground {
        let weak = Arc::downgrade(self);
        let stop = Arc::new(tokio::sync::Notify::new());
        let stop2 = stop.clone();
        let too_large = self.too_large.clone();
        let task = tokio::spawn(async move {
            probe!(EngineTaskRuns { name: "ibuf" });
            loop {
                tokio::select! {
                    _ = stop2.notified() => return,
                    _ = too_large.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                let Some(ibuf) = weak.upgrade() else { return };
                if !ibuf.merges_allowed() {
                    continue;
                }
                let d = ibuf.data();
                let pct = if d.size > d.max_size / 2 { 100 } else { 5 };
                let io_capacity = io_capacity.load(Ordering::Relaxed);
                let n = pct_io(io_capacity as usize, pct).max(1);
                let merge = ibuf.contract_for_n_pages(true, n);
                #[cfg(test)]
                let merge = ASKED_FOR.scope(false, merge);
                if let Err(e) = merge.await {
                    tracing::warn!(
                        ?e,
                        "background insert buffer merge failed"
                    );
                }
            }
        });
        IbufBackground { stop, task: Some(task) }
    }
}

/// The background merge task ([`Ibuf::spawn_background`]).
#[derive(Debug)]
pub struct IbufBackground {
    stop: Arc<tokio::sync::Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl IbufBackground {
    /// Stops the task and waits for it (a merge in progress completes). An
    /// error if it has panicked.
    pub async fn stop(mut self) -> Result<(), DbErr> {
        self.stop.notify_one();
        match self.task.take() {
            Some(t) => t.await.map_err(|_| DbErr::Panic),
            None => Ok(()),
        }
    }
}

impl Drop for IbufBackground {
    fn drop(&mut self) {
        self.stop.notify_one();
    }
}
