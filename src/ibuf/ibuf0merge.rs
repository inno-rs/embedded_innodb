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

use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

#[cfg(test)]
use crate::tests::{
    test0crash::ASKED_FOR,
    test0rules::{Plant, is_planted},
};
use crate::{
    btr::{
        btr0blob::RbCtx,
        btr0btr::{
            btr_page_reorganize, btr_page_tuple_insert, btr_root_block_get,
            frame, frame_mut,
        },
        btr0cur::{
            BtrCur, btr_cur_del_mark_set_sec_rec, btr_cur_optimistic_delete,
            btr_cur_pessimistic_delete,
        },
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
            ibuf_bitmap_get_bits, ibuf_bitmap_set_bits,
            ibuf_index_page_calc_free_page,
        },
        ibuf0ibuf::{Ibuf, IbufMtr, ibuf_page_never_buffered, mtr_on},
        ibuf0rec::{IbufRec, ibuf_new_search_tuple_build},
        ibuf0types::*,
    },
    innodb::innodb0types::{DbErr, PageId, SpaceId, UNIV_PAGE_SIZE},
    log::log0room::{LOG_ROOM_PER_TASK, LogRoom},
    mtr::{mtr0env::PoolStack, mtr0mtr::MtrLogSink},
    page::{
        page0cur::{
            MatchCache, PAGE_CUR_GE, PAGE_CUR_LE, page_cur_search_with_match,
        },
        page0page::{
            page_dir_calc_reserved_space, page_get_infimum_rec,
            page_get_max_insert_size, page_get_max_trx_id, page_has_prefixes,
            page_header_reset_last_insert_logged, page_is_comp, page_is_leaf,
            page_is_truncated, page_rec_get_next, page_rec_is_supremum,
            page_update_max_trx_id_zip,
        },
    },
    rem::{
        rem0rec::{rec_get_converted_size, rec_get_n_fields_old},
        rem0types::{DICT_NORMALIZED, IndexDef},
    },
    ut::{
        ut0probe::probe,
        ut0sync::{sleep, yield_now},
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    buf::pool::{BufferPool, GetMode, LatchMode},
    ibuf::ibuf0shuttle_tests::{
        BITS_KEPT, DELETED_TWICE, DROP_DOESNT_WAIT, DROP_STOPS_EARLY,
        FAILURE_HIDDEN, MERGED_TOO_LATE, TRX_ID_LOST, ZIP_IS_EMPTY,
    },
    innodb::innodb0types::TrxId,
    tests::test0shuttle::bug_is_planted,
};

/// `IB_RECOVERY_NO_IBUF_MERGE`: from this `force_recovery` on, nothing
/// is merged.
pub const RECOVERY_NO_IBUF_MERGE: usize = 4;

/// What a buffered entry did to its page.
enum Applied {
    Inserted,
    Skipped,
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

/// `reset_bit` in `ibuf_merge_or_delete_for_page`: nothing is buffered for
/// `page` any more, and its free bits say what room it has now.
async fn reset_bits(mtr: &mut IbufMtr<'_>, page: PageId) -> Result<(), DbErr> {
    ibuf_bitmap_set_bits(mtr, page, IBUF_BITMAP_BUFFERED, 0).await?;
    if mtr.slot_of(page).is_some() {
        let old = ibuf_bitmap_get_bits(mtr, page, IBUF_BITMAP_FREE).await?;
        // ibuf_index_page_calc_free(zip_size, block): the modification log
        // room counts on a compressed page.
        let new = ibuf_index_page_calc_free_page(mtr, page).await?;
        #[cfg(all(test, innodb_shuttle))]
        let compressed = mtr.space_zip_size(page.space_id)? != 0;
        #[cfg(all(test, innodb_shuttle))]
        let new =
            if compressed && bug_is_planted(ZIP_IS_EMPTY) { 3 } else { new };
        if old != Some(new) {
            ibuf_bitmap_set_bits(mtr, page, IBUF_BITMAP_FREE, new).await?;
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
            match space.and_then(|s| self.pending_merges_inc(s.id)) {
                None => {
                    // The tablespace is gone or being dropped, and the drop
                    // deletes its entries. 1.0.6 deletes them here, too. But
                    // then one of the two can miss an entry that it wants to
                    // delete, and take that for a corruption.
                    *block = None;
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
                    let mut mtr = mtr_on(&stack);
                    let bit = ibuf_bitmap_get_bits(
                        &mut mtr,
                        page,
                        IBUF_BITMAP_BUFFERED,
                    )
                    .await;
                    // The entries leave the insert buffer before the free
                    // bits are lowered at the end. If the merge fails in
                    // between and the page leaves the pool, they would
                    // promise room that is used.
                    let lower = block.is_some();
                    #[cfg(all(test, innodb_shuttle))]
                    let lower = lower && !bug_is_planted(BITS_KEPT);
                    if matches!(bit, Ok(Some(1))) && lower {
                        let free = IBUF_BITMAP_FREE;
                        ibuf_bitmap_set_bits(&mut mtr, page, free, 0).await?;
                    }
                    mtr.commit().await?;
                    if bit? != Some(1) {
                        *block = None;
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
        stack: &'s PoolStack,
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
            let bit = IBUF_BITMAP_BUFFERED;
            ibuf_bitmap_set_bits(&mut mtr, page, bit, 0).await?;
            mtr.commit().await?;
        }
        let mut n_inserts = 0u64;
        let mut volume = 0usize;
        loop {
            let mut mtr = mtr_on(stack);
            if let Some(g) = block.take() {
                mtr.adopt(PageGuard::Write(g));
            }
            let mut pcur = BtrPcur::new(&self.index);
            let step = self.merge_step(
                &mut mtr,
                &mut pcur,
                &search,
                page,
                corruption,
                (&mut n_inserts, &mut volume),
            );
            let mut r = step.await;
            if matches!(r, Ok(Step::Done)) && update_bitmap {
                r = reset_bits(&mut mtr, page).await.map(|()| Step::Done);
            }
            if matches!(r, Ok(Step::Done)) {
                mtr.commit().await?;
                break;
            }
            // Also after an error: what was changed must be logged. It isn't
            // half a change: an entry that is there already is merged again.
            // If the directory of the page is damaged, an insert can fail with
            // the record on the page, but not in the log. The page is written
            // before anybody gets it, and the next merge finds the record.
            block = mtr.commit_keep(page).await?;
            if matches!(r, Ok(Step::DeletePessimistic)) {
                r = self
                    .delete_rec_pessimistic(stack, &mut pcur, page.space_id)
                    .await
                    .map(|()| Step::Next);
            }
            if let Err(e) = r {
                *kept = block.and_then(PageWriteGuard::into_owned);
                return Err(e);
            }
        }
        let _g = self.mutex.lock().await;
        let mut d = self.data.lock();
        d.n_merges += 1;
        d.n_merged_recs += n_inserts;
        Ok(())
    }

    /// Merges the entries for `page` that are on one page of the insert
    /// buffer, and deletes them there. `n_inserts` and `volume` count them.
    async fn merge_step(
        &self,
        mtr: &mut IbufMtr<'_>,
        pcur: &mut BtrPcur,
        search: &DTuple,
        page: PageId,
        corruption: bool,
        (n_inserts, volume): (&mut u64, &mut usize),
    ) -> Result<Step, DbErr> {
        pcur.open_on_user_rec(
            mtr,
            &self.index,
            search,
            PAGE_CUR_GE,
            BTR_MODIFY_LEAF,
        )
        .await?;
        loop {
            if !pcur.is_on_user_rec() {
                return Ok(Step::Done);
            }
            let ip = frame(mtr, pcur.page()).await?.to_vec();
            let rec = IbufRec::new(&ip, pcur.rec())?;
            if rec.space_page()? != (page.space_id, page.page_no) {
                if mtr.slot_of(page).is_some() {
                    frame_mut(mtr, page).await?.redo_zip(|p, z, r| {
                        page_header_reset_last_insert_logged(p, z, r)
                    });
                }
                return Ok(Step::Done);
            }
            if corruption {
                tracing::warn!(%page, "discarding a record from the insert buffer");
            } else if mtr.slot_of(page).is_some() {
                let max_trx_id = page_get_max_trx_id(&ip);
                #[cfg(all(test, innodb_shuttle))]
                let max_trx_id = if bug_is_planted(TRX_ID_LOST) {
                    TrxId(0)
                } else {
                    max_trx_id
                };
                frame_mut(mtr, page).await?.redo_zip(|p, z, r| {
                    page_update_max_trx_id_zip(p, z, max_trx_id, r)
                });
                let (entry, mut dummy) = rec.build_entry()?;
                if page_is_truncated(frame(mtr, page).await?) {
                    // The types of the entry don't say it, but only a page
                    // with normalised keys has this format.
                    dummy.type_ |= DICT_NORMALIZED;
                }
                *volume += rec_get_converted_size(&dummy, &entry, 0)?
                    + page_dir_calc_reserved_space(frame(mtr, page).await?, 1);
                if *volume > 4 * UNIV_PAGE_SIZE / IBUF_PAGE_SIZE_PER_FREE_SPACE
                {
                    tracing::error!(%page, volume, "buffered entries exceed the free space limit");
                }
                insert_to_index_page(mtr, page, &entry, &dummy).await?;
            }
            *n_inserts += 1;
            // ibuf_delete_rec.
            if btr_cur_optimistic_delete(mtr, &mut pcur.btr_cur, &self.index)
                .await?
            {
                if pcur.is_after_last_on_page() {
                    return Ok(Step::Next);
                }
                continue;
            }
            // A pessimistic delete: store the position, commit, and
            // restore under the tree latch and ibuf_mutex.
            pcur.store_position(mtr, &self.index).await?;
            return Ok(Step::DeletePessimistic);
        }
    }

    /// The pessimistic half of `ibuf_delete_rec`: restores `pcur` with
    /// `BTR_MODIFY_TREE` under `ibuf_mutex` in a mini-transaction of its
    /// own and deletes the record.
    async fn delete_rec_pessimistic(
        &self,
        stack: &PoolStack,
        pcur: &mut BtrPcur,
        space: SpaceId,
    ) -> Result<(), DbErr> {
        let _g = self.mutex.lock().await;
        let mut mtr = mtr_on(stack);
        let r = async {
            if !pcur
                .restore_position(&mut mtr, &self.index, BTR_MODIFY_TREE)
                .await?
            {
                match stack.env.fil.acquire(space).await {
                    // The tablespace was dropped; another thread may have
                    // deleted the entry.
                    Err(DbErr::TablespaceDeleted) => return Ok(()),
                    r => r?,
                };
                tracing::error!(space, "ibuf cursor restoration fails");
                return Err(DbErr::Corruption);
            }
            btr_root_block_get(&mut mtr, &self.index).await?;
            btr_cur_pessimistic_delete(
                &mut mtr,
                true,
                &mut pcur.btr_cur,
                &self.index,
                RbCtx::None,
            )
            .await?;
            self.size_update(&mut mtr).await
        }
        .await;
        mtr.commit_after(&r).await?;
        probe!(MergedEntryDeleted {});
        pcur.close();
        r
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
        let mut n = 0u64;
        'outer: loop {
            let _room = stack.room().await?;
            let mut mtr = mtr_on(&stack);
            let mut pcur = BtrPcur::new(&self.index);
            pcur.open_on_user_rec(
                &mut mtr,
                &self.index,
                &search,
                PAGE_CUR_GE,
                BTR_MODIFY_LEAF,
            )
            .await?;
            loop {
                if !pcur.is_on_user_rec() {
                    break;
                }
                let ip = frame(&mut mtr, pcur.page()).await?.to_vec();
                if IbufRec::new(&ip, pcur.rec())?.space()? != space {
                    break;
                }
                n += 1;
                if btr_cur_optimistic_delete(
                    &mut mtr,
                    &mut pcur.btr_cur,
                    &self.index,
                )
                .await?
                {
                    if pcur.is_after_last_on_page() {
                        mtr.commit().await?;
                        continue 'outer;
                    }
                    continue;
                }
                pcur.store_position(&mut mtr, &self.index).await?;
                mtr.commit().await?;
                self.delete_rec_pessimistic(&stack, &mut pcur, space).await?;
                #[cfg(all(test, innodb_shuttle))]
                if bug_is_planted(DROP_STOPS_EARLY) {
                    break 'outer;
                }
                continue 'outer;
            }
            mtr.commit().await?;
            break;
        }
        let _g = self.mutex.lock().await;
        let mut d = self.data.lock();
        d.n_merges += 1;
        d.n_merged_recs += n;
        Ok(())
    }

    /// `ibuf_update_max_tablespace_id`: the largest space id with
    /// buffered entries (0 if none); the caller makes new tablespaces get
    /// larger ids (`fil_set_max_space_id_if_bigger`).
    pub async fn max_tablespace_id(&self) -> Result<SpaceId, DbErr> {
        let stack = self.stack()?;
        let mut mtr = mtr_on(&stack);
        let r = async {
            let mut pcur = BtrPcur::new(&self.index);
            pcur.open_at_index_side(
                &mut mtr,
                false,
                &self.index,
                BTR_SEARCH_LEAF,
            )
            .await?;
            pcur.move_to_prev(&mut mtr, &self.index).await?;
            if pcur.is_before_first_on_page() {
                return Ok(0);
            }
            let ip = frame(&mut mtr, pcur.page()).await?;
            IbufRec::new(ip, pcur.rec())?.space()
        }
        .await;
        mtr.commit().await?;
        r
    }

    /// `fil_inc_pending_ibuf_merges`: `None` if the tablespace is being
    /// dropped; otherwise a token that keeps a merge counted until
    /// dropped.
    pub(super) fn pending_merges_inc(
        &self,
        space: SpaceId,
    ) -> Option<PendingMerge<'_>> {
        let mut m = self.pending.lock();
        if m.dropping.contains(&space) {
            return None;
        }
        *m.count.entry(space).or_default() += 1;
        Some(PendingMerge { ibuf: self, space })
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
            if self.pending.lock().count.get(&space).copied().unwrap_or(0) == 0
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        let r = self.delete_for_discarded_space(space).await;
        self.pending.lock().dropping.remove(&space);
        r
    }
}

/// Pending merge counts per space (`fil_space_t::n_pending_ibuf_merges`).
#[derive(Default)]
pub(crate) struct PendingMerges {
    count: HashMap<SpaceId, usize>,
    dropping: std::collections::HashSet<SpaceId>,
}

pub(super) struct PendingMerge<'a> {
    ibuf: &'a Ibuf,
    space: SpaceId,
}

impl Drop for PendingMerge<'_> {
    fn drop(&mut self) {
        let mut m = self.ibuf.pending.lock();
        if let Some(c) = m.count.get_mut(&self.space) {
            *c -= 1;
            if *c == 0 {
                m.count.remove(&self.space);
            }
        }
    }
}

/// `ibuf_insert_to_index_page`: inserts `entry` (described by `dummy`) into
/// the leaf `page` X-latched by `mtr`, or delete-unmarks an equal record.
pub(super) async fn insert_to_index_page(
    mtr: &mut IbufMtr<'_>,
    page: PageId,
    entry: &DTuple,
    dummy: &IndexDef,
) -> Result<(), DbErr> {
    let (comp, first_n) = {
        let p = frame(mtr, page).await?;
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
        let p = frame(mtr, page).await?;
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
        )
        .await?;
        return Ok(());
    }
    if tuple_insert(mtr, page, rec, entry, dummy).await? {
        return Ok(());
    }
    // It did not fit: reorganize and retry; this time it must fit. (On a
    // compressed page the reorganization may fail to compress; 1.0.6
    // ignores that and lets the second insert fail.)
    btr_page_reorganize(mtr, page, dummy).await?;
    let rec = {
        let p = frame(mtr, page).await?;
        page_cur_search_with_match(
            p,
            dummy,
            entry,
            PAGE_CUR_LE,
            &mut MatchCache::default(),
        )?
    };
    if !tuple_insert(mtr, page, rec, entry, dummy).await? {
        let zip_size = mtr.space_zip_size(page.space_id)?;
        let free = page_get_max_insert_size(frame(mtr, page).await?, 1);
        let bits = ibuf_bitmap_get_bits(mtr, page, IBUF_BITMAP_FREE).await?;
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
async fn tuple_insert(
    mtr: &mut IbufMtr<'_>,
    page: PageId,
    rec: usize,
    entry: &DTuple,
    dummy: &IndexDef,
) -> Result<bool, DbErr> {
    let mut cur = BtrCur::new(page, rec);
    Ok(btr_page_tuple_insert(mtr, &mut cur, dummy, entry, 0).await?.is_some())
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
            let Some(ibuf) = ibuf.upgrade() else { return Ok(()) };
            let id = page.page_id();
            #[cfg(all(test, innodb_shuttle))]
            let page = if bug_is_planted(MERGED_TOO_LATE) {
                drop(page);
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
            let Err(e) = r else { return Ok(()) };
            tracing::error!(%id, ?e, "insert buffer merge failed");
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(FAILURE_HIDDEN) {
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
    /// when the server is idle). `io_capacity` can change meanwhile. Stops
    /// when the handle is dropped or
    /// [stopped](IbufBackground::stop), or when the insert buffer is gone.
    pub fn spawn_background(
        self: &Arc<Self>,
        io_capacity: Arc<AtomicU64>,
    ) -> IbufBackground {
        let weak = Arc::downgrade(self);
        let stop = Arc::new(tokio::sync::Notify::new());
        let stop2 = stop.clone();
        let task = tokio::spawn(async move {
            probe!(EngineTaskRuns { name: "ibuf" });
            loop {
                tokio::select! {
                    _ = stop2.notified() => return,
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
