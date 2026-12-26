//! The insert buffer tree and its insert path (`ibuf/ibuf0ibuf.c`).
//!
//! [`Ibuf`] is `ibuf_t` with its mutexes. It works on the engine's
//! [`PoolStack`] in mini-transactions of its own: the B-tree reaches it
//! through [`IbufHooks`] installed in the stack's `MtrEnv`.
//!
//! # Latching order (1.0.6)
//!
//! `ibuf_pessimistic_insert_mutex` < `ibuf_mutex` < ibuf tree pages and
//! free list < ibuf bitmap pages. The system tablespace latch (page 0 of
//! space 0) and the ibuf header page come before the ibuf mutexes
//! ([`Ibuf::add_free_page`], [`Ibuf::remove_free_page`]). Non-ibuf
//! B-tree pages and index latches come before all of these: the insert
//! runs inside the caller's B-tree search.
//!
//! The mutexes are Tokio mutexes held across page latches, taken in this
//! order only.

use std::sync::{Arc, Weak};

use crate::{
    btr::{
        btr0btr::{
            btr_page_get_next, btr_page_get_prev, btr_root_block_get, frame,
            frame_mut,
        },
        btr0cur::{
            InsertResult, btr_cur_optimistic_insert,
            btr_cur_pessimistic_insert,
        },
        btr0io::{BtrIo, PageLatch},
        btr0pcur::BtrPcur,
        btr0types::{
            BTR_MODIFY_PREV, BTR_MODIFY_TREE, BTR_NO_LOCKING_FLAG,
            BTR_NO_UNDO_LOG_FLAG, BTR_SEARCH_LEAF,
        },
    },
    buf::pool::{
        BufPool, BufferPool, GetMode, LatchMode, PageGuard, runtime::BoxFuture,
    },
    data::data0types::DTuple,
    fil::fil0types::{FILL_NULL, FilHeader, FilPageType},
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, fseg_alloc_free_page, fseg_free_page,
            fseg_n_reserved_pages, fsp_lock_space,
        },
        fsp0types::Direction,
    },
    fut::{
        fut0fut::FilePages,
        fut0lst::{
            FilAddr, flst_add_last, flst_get_last, flst_get_len, flst_remove,
        },
    },
    ibuf::{
        IbufHooks,
        ibuf0bitmap::{
            ibuf_bitmap_get_bits, ibuf_bitmap_page_buffered,
            ibuf_bitmap_set_bits, ibuf_index_page_calc_free_from_bits_low,
            is_bitmap_page,
        },
        ibuf0rec::{IbufRec, ibuf_entry_build},
        ibuf0types::*,
    },
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId, TrxId},
    log::log0room::LOG_ROOM_PER_TASK,
    mtr::{
        mtr0env::PoolStack,
        mtr0mtr::{LogSink, Mtr, MtrLogSink},
    },
    page::{
        page0cur::PAGE_CUR_LE,
        page0page::{
            PAGE_DIR_PREFIX_SLOT_SIZE, PAGE_HEADER,
            page_dir_calc_reserved_space_low,
            page_get_free_space_of_empty_low, page_get_level, page_get_n_recs,
            page_get_supremum_rec, page_rec_get_next, page_rec_get_prev,
            page_rec_is_infimum, page_rec_is_supremum,
            page_update_max_trx_id_logged,
        },
        page0types::{PageWrite, set},
    },
    rem::{rem0rec::rec_get_converted_size, rem0types::IndexDef},
    ut::ut0sync::{
        AsyncMutex, AtomicBool, AtomicU64, AtomicUsize, Mutex, Ordering,
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    ibuf::ibuf0shuttle_tests::{
        BITMAP_FIRST, FREE_LIST_EMPTY, IN_POOL_IS_MERGED, INSERT_FAILS,
        LOCKS_IGNORED, MERGE_IN_INSERT, MUTEX_FIRST, OLD_ENTRIES_KEPT,
        ONE_LOOK,
    },
    tests::test0shuttle::bug_is_planted,
};

/// The pool mini-transaction the insert buffer works in.
pub type IbufMtr<'a> = Mtr<'a, BufPool, LogSink>;

/// The size and statistics of the insert buffer (`ibuf_t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IbufData {
    /// `size`: pages in the tree, without the header and root... as
    /// 1.0.6 counts it: `seg_size - (1 + free_list_len)`.
    pub size: usize,
    /// `max_size`: the size at which the insert buffer stops growing.
    pub max_size: usize,
    /// `seg_size`: used pages of the ibuf segment (header page included).
    pub seg_size: usize,
    /// `empty`: the tree has no records (a hint).
    pub empty: bool,
    /// `free_list_len`.
    pub free_list_len: usize,
    /// `height`: tree height.
    pub height: usize,
    /// `n_inserts`: entries buffered.
    pub n_inserts: u64,
    /// `n_merges`: pages merged.
    pub n_merges: u64,
    /// `n_merged_recs`: entries merged.
    pub n_merged_recs: u64,
}

impl IbufData {
    /// `ibuf_data_enough_free_for_insert`: the free list must hold enough
    /// pages to delete every buffered record without running out (the
    /// tree can grow on deletes, as node pointers change).
    pub fn enough_free_for_insert(&self) -> bool {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(FREE_LIST_EMPTY) {
            return true;
        }
        self.free_list_len >= self.size / 2 + 3 * self.height
    }

    /// `ibuf_data_too_much_free`.
    pub fn too_much_free(&self) -> bool {
        self.free_list_len >= 3 + self.size / 2 + 3 * self.height
    }
}

/// How an `ibuf_insert_low` attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InsertLow {
    /// `DB_SUCCESS`.
    Success,
    /// `DB_FAIL`: the optimistic insert did not fit; retry pessimistically.
    Fail,
    /// `DB_STRONG_FAIL`: do not buffer.
    StrongFail,
}

/// The insert buffer (`ibuf_t` and its mutexes).
pub struct Ibuf {
    stack: Weak<PoolStack>,
    pub(crate) index: IndexDef,
    use_: IbufUse,
    /// `ibuf_mutex`.
    pub(crate) mutex: AsyncMutex<()>,
    /// `ibuf_pessimistic_insert_mutex`.
    pess_mutex: AsyncMutex<()>,
    pub(crate) data: Mutex<IbufData>,
    /// `fil_space_t::n_pending_ibuf_merges`, and the spaces being dropped.
    pub(crate) pending: Mutex<crate::ibuf::ibuf0merge::PendingMerges>,
    /// `srv_force_recovery`.
    force_recovery: AtomicUsize,
    /// Tests: merges held back.
    hold_merges: AtomicBool,
    /// `ibuf_flush_count`.
    flush_count: AtomicU64,
    /// Merges are allowed (after recovery, trx and dict are ready).
    merge_enabled: AtomicBool,
    /// The buffer pool size in pages.
    pool_pages: AtomicUsize,
}

impl std::fmt::Debug for Ibuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ibuf").field("data", &*self.data.lock()).finish()
    }
}

impl Ibuf {
    /// `ibuf_init_at_db_start`: reads the size of the insert buffer of
    /// the system tablespace (which `fsp_header_init` created). The
    /// maximum size is half the buffer pool.
    pub async fn init_at_db_start(
        stack: &Arc<PoolStack>,
        use_: IbufUse,
    ) -> Result<Arc<Ibuf>, DbErr> {
        let ibuf = Self::unread(stack, use_);
        let mut mtr = mtr_on(stack);
        let r = async {
            let _g = ibuf.mutex.lock().await;
            fsp_lock_space(&mut mtr, IBUF_SPACE_ID).await?;
            mtr.latch_page(ibuf_header_page_id(), PageLatch::X).await?;
            let (_, used) =
                fseg_n_reserved_pages(&mut mtr, IBUF_SPACE_ID, seg_header())
                    .await?;
            ibuf.data.lock().seg_size = used as usize;
            ibuf.size_update(&mut mtr).await
        }
        .await;
        mtr.commit().await?;
        r?;
        Ok(ibuf)
    }

    /// The insert buffer without a look at its pages, which can be damaged.
    /// Only for a `force_recovery` that doesn't merge.
    pub(crate) fn unread(stack: &Arc<PoolStack>, use_: IbufUse) -> Arc<Ibuf> {
        let pool_pages = stack.pool.stats().pages_total;
        Arc::new(Ibuf {
            stack: Arc::downgrade(stack),
            index: ibuf_index(),
            use_,
            mutex: AsyncMutex::new(()),
            pess_mutex: AsyncMutex::new(()),
            data: Mutex::new(IbufData {
                max_size: pool_pages / IBUF_POOL_SIZE_PER_MAX_SIZE,
                ..IbufData::default()
            }),
            pending: Default::default(),
            force_recovery: AtomicUsize::new(0),
            hold_merges: AtomicBool::new(false),
            flush_count: AtomicU64::new(0),
            merge_enabled: AtomicBool::new(false),
            pool_pages: AtomicUsize::new(pool_pages),
        })
    }

    /// Installs the insert buffer in the stack's mini-transaction
    /// environment: from now on `BTR_INSERT` searches buffer inserts and
    /// segment operations on the system tablespace free excess ibuf
    /// pages.
    /// It also installs the pool's read hook, which merges buffered
    /// entries into a page read from disk once merges are
    /// [enabled](Self::set_merge_enabled).
    pub fn install(self: &Arc<Self>) -> Result<(), DbErr> {
        let stack = self.stack()?;
        stack.env.set_ibuf_hooks(Some(self.clone() as Arc<dyn IbufHooks>));
        stack.pool.set_read_hook(Some(Arc::new(
            crate::ibuf::ibuf0merge::IbufReadHook(Arc::downgrade(self)),
        )));
        Ok(())
    }

    /// Removes the insert buffer from the stack's environment and the
    /// pool's read hook.
    pub fn uninstall(&self) {
        if let Some(stack) = self.stack.upgrade() {
            stack.env.set_ibuf_hooks(None);
            stack.pool.set_read_hook(None);
        }
    }

    /// A copy of the size and statistics.
    pub fn data(&self) -> IbufData {
        *self.data.lock()
    }

    /// `ibuf_use`.
    pub fn use_(&self) -> IbufUse {
        self.use_
    }

    /// The descriptor of the ibuf tree.
    pub fn index(&self) -> &IndexDef {
        &self.index
    }

    /// Allows or forbids merges and buffering (`!recv_no_ibuf_operations`:
    /// 1.0.6 has no insert buffer operations before the redo log is
    /// applied; the engine enables them once the transaction system and
    /// the dictionary are up).
    pub fn set_merge_enabled(&self, on: bool) {
        self.merge_enabled.store(on, Ordering::Release);
    }

    /// Sets `srv_force_recovery`: from
    /// [`RECOVERY_NO_IBUF_MERGE`](crate::ibuf::ibuf0merge::RECOVERY_NO_IBUF_MERGE)
    /// on, nothing is merged.
    pub fn set_force_recovery(&self, level: usize) {
        self.force_recovery.store(level, Ordering::Release);
    }

    /// `srv_force_recovery`.
    pub fn force_recovery(&self) -> usize {
        self.force_recovery.load(Ordering::Acquire)
    }

    /// The buffer pool has `pages` pages now. The insert buffer may have
    /// half of them (`IBUF_POOL_SIZE_PER_MAX_SIZE`).
    pub(crate) fn pool_resized(&self, pages: usize) {
        self.data.lock().max_size = pages / IBUF_POOL_SIZE_PER_MAX_SIZE;
        self.pool_pages.store(pages, Ordering::Relaxed);
    }

    /// Tests: the limits of [`Self::pool_resized`].
    #[cfg(test)]
    pub(crate) fn pool_limits(&self) -> (usize, usize) {
        let pages = self.pool_pages.load(Ordering::Relaxed);
        (self.data.lock().max_size, pages)
    }

    /// Tests: holds merges back while buffering stays on.
    #[cfg(test)]
    pub(crate) fn set_hold_merges(&self, on: bool) {
        self.hold_merges.store(on, Ordering::Release);
    }

    /// Tests: the size at which the insert buffer stops growing.
    #[cfg(test)]
    pub(crate) fn set_max_size(&self, pages: usize) {
        self.data.lock().max_size = pages;
    }

    /// Whether buffered entries may be merged now: merges enabled and
    /// `force_recovery` below
    /// [`RECOVERY_NO_IBUF_MERGE`](crate::ibuf::ibuf0merge::RECOVERY_NO_IBUF_MERGE).
    pub fn merges_allowed(&self) -> bool {
        self.merge_enabled()
            && self.force_recovery()
                < crate::ibuf::ibuf0merge::RECOVERY_NO_IBUF_MERGE
            && !self.hold_merges.load(Ordering::Acquire)
    }

    /// Whether merges are allowed.
    pub fn merge_enabled(&self) -> bool {
        self.merge_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn stack(&self) -> Result<Arc<PoolStack>, DbErr> {
        self.stack.upgrade().ok_or(DbErr::Error)
    }

    /// `ibuf_size_update`: re-reads the free list length, height and
    /// emptiness from the root (X-latched by `mtr`). The caller holds
    /// `ibuf_mutex`.
    pub(crate) async fn size_update<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        let root = ibuf_root_page_id();
        io.latch_page(root, PageLatch::X).await?;
        let free_list_len =
            flst_get_len(io, IBUF_SPACE_ID, free_list_base()).await? as usize;
        let p = frame(io, root).await?;
        let height = 1 + page_get_level(p);
        let empty = page_get_n_recs(p) == 0;
        let mut d = self.data.lock();
        d.free_list_len = free_list_len;
        d.height = height;
        d.size = d.seg_size.saturating_sub(1 + free_list_len);
        d.empty = empty;
        Ok(())
    }

    /// `ibuf_should_try`: whether a `BTR_INSERT` search should try to
    /// buffer the insert (non-clustered, non-unique unless the unique
    /// check is off).
    pub fn should_try(
        &self,
        index: &IndexDef,
        ignore_sec_unique: bool,
    ) -> bool {
        // ibuf_insert must not run while recv_no_ibuf_operations is set
        // (merges disabled), nor (unlike 1.0.6) with force_recovery >= 4:
        // a page read unmerged and then changed may no longer be the
        // right place for its buffered entries.
        if self.use_ != IbufUse::None
            && self.merge_enabled()
            && self.force_recovery()
                < crate::ibuf::ibuf0merge::RECOVERY_NO_IBUF_MERGE
            && !index.is_clust()
            && !index.is_ibuf()
            && (ignore_sec_unique || !index.is_unique())
        {
            // 1.0.6 also tries to free flushed blocks every 4th call
            // (buf_LRU_try_free_flushed_blocks); the pools evict on their
            // own.
            self.flush_count.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    // -----------------------------------------------------------------
    // The free list.

    /// `ibuf_add_free_page`: allocates a page to the ibuf segment and
    /// puts it on the free list. `false` if the system tablespace is
    /// full (`DB_STRONG_FAIL`).
    pub async fn add_free_page(&self) -> Result<bool, DbErr> {
        let stack = self.stack()?;
        let mut mtr = mtr_on(&stack);
        let r = async {
            // The space latch comes before the ibuf latches. The
            // allocation may create a page that has stale buffered
            // entries of a dropped index; deleting them is possible
            // because no ibuf tree page is latched yet (the reason for a
            // separate header page).
            fsp_lock_space(&mut mtr, IBUF_SPACE_ID).await?;
            mtr.latch_page(ibuf_header_page_id(), PageLatch::X).await?;
            let page_no = fseg_alloc_free_page(
                &mut mtr,
                IBUF_SPACE_ID,
                seg_header(),
                0,
                Direction::FspUp,
            )
            .await?;
            if page_no == FILL_NULL {
                return Ok(None);
            }
            let page = PageId { space_id: IBUF_SPACE_ID, page_no };
            mtr.latch_page(page, PageLatch::X).await?;
            let g = self.mutex.lock().await;
            mtr.latch_page(ibuf_root_page_id(), PageLatch::X).await?;
            flst_add_last(
                &mut mtr,
                IBUF_SPACE_ID,
                free_list_base(),
                free_list_node(page_no),
            )
            .await?;
            let mut p =
                FilePages::page_mut(&mut mtr, IBUF_SPACE_ID, page_no).await?;
            set!(p, FilHeader, page_type, FilPageType::IbufFreeList as u16);
            {
                let mut d = self.data.lock();
                d.seg_size += 1;
                d.free_list_len += 1;
            }
            // The bitmap page has a lower rank than the root (level 2).
            ibuf_bitmap_set_bits(&mut mtr, page, IBUF_BITMAP_IBUF, 1).await?;
            Ok(Some(g))
        }
        .await;
        match r {
            Ok(Some(g)) => {
                mtr.commit().await?;
                drop(g);
                Ok(true)
            }
            Ok(None) => {
                mtr.commit().await?;
                Ok(false)
            }
            Err(e) => {
                let r = Err(e);
                mtr.commit_after(&r).await?;
                r
            }
        }
    }

    /// `ibuf_remove_free_page`: returns the last page of the free list to
    /// the file segment, if the free list is too long.
    pub async fn remove_free_page(&self) -> Result<(), DbErr> {
        let stack = self.stack()?;
        let mut mtr = mtr_on(&stack);
        let r = self.remove_free_page_low(&mut mtr).await;
        mtr.commit_after(&r).await?;
        r
    }

    async fn remove_free_page_low(
        &self,
        mtr: &mut IbufMtr<'_>,
    ) -> Result<(), DbErr> {
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(MUTEX_FIRST) {
            let _g = self.mutex.lock().await;
            fsp_lock_space(mtr, IBUF_SPACE_ID).await?;
        }
        fsp_lock_space(mtr, IBUF_SPACE_ID).await?;
        mtr.latch_page(ibuf_header_page_id(), PageLatch::X).await?;
        let pess = self.pess_mutex.lock().await;
        let g = self.mutex.lock().await;
        if !self.data.lock().too_much_free() {
            return Ok(());
        }
        // Read the last free page in a mini-transaction of its own: the
        // segment code below latches level 1 pages, and the root is a
        // level 2 page.
        let page_no = {
            let mut m2 = mtr.nested();
            let r = async {
                m2.latch_page(ibuf_root_page_id(), PageLatch::X).await?;
                flst_get_last(&mut m2, IBUF_SPACE_ID, free_list_base()).await
            }
            .await;
            m2.commit().await?;
            r?.page_no
        };
        drop(g);
        // The page is still on the free list: deletes take pages from
        // the start of the list, and the list is long.
        fseg_free_page(mtr, IBUF_SPACE_ID, seg_header(), page_no).await?;
        let g = self.mutex.lock().await;
        mtr.latch_page(ibuf_root_page_id(), PageLatch::X).await?;
        let last = flst_get_last(mtr, IBUF_SPACE_ID, free_list_base()).await?;
        if last.page_no != page_no {
            return Err(DbErr::Corruption);
        }
        let page = PageId { space_id: IBUF_SPACE_ID, page_no };
        mtr.latch_page(page, PageLatch::X).await?;
        flst_remove(
            mtr,
            IBUF_SPACE_ID,
            free_list_base(),
            free_list_node(page_no),
        )
        .await?;
        {
            let mut d = self.data.lock();
            d.seg_size -= 1;
            d.free_list_len -= 1;
        }
        drop(pess);
        ibuf_bitmap_set_bits(mtr, page, IBUF_BITMAP_IBUF, 0).await?;
        // ibuf_mutex is released after the commit, as in 1.0.6; the
        // caller commits right away.
        drop(g);
        Ok(())
    }

    /// `ibuf_free_excess_pages`: frees at most 4 surplus pages of the free
    /// list. Called before a segment operation takes the system
    /// tablespace latch in a mini-transaction that does not hold it.
    pub async fn free_excess_pages(&self) -> Result<(), DbErr> {
        for _ in 0..4 {
            {
                let _g = self.mutex.lock().await;
                if !self.data.lock().too_much_free() {
                    return Ok(());
                }
            }
            self.remove_free_page().await?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------
    // Inserts.

    /// `ibuf_insert`: buffers the insert of `entry` into the leaf `page`
    /// of the non-unique secondary `index`, stamping the ibuf leaf with
    /// `trx_id`. Returns `false` if it was not buffered (the caller
    /// reads the page and inserts).
    pub async fn insert(
        &self,
        index: &IndexDef,
        entry: &DTuple,
        page: PageId,
        trx_id: TrxId,
    ) -> Result<bool, DbErr> {
        debug_assert!(!index.is_clust());
        if self.use_ == IbufUse::None {
            return Ok(false);
        }
        let entry_size = rec_get_converted_size(index, entry, 0)?;
        if entry_size >= page_get_free_space_of_empty_low(index.comp) / 2 {
            return Ok(false);
        }
        let mut r = self
            .insert_low(
                BTR_MODIFY_PREV,
                entry,
                entry_size,
                index,
                page,
                trx_id,
            )
            .await?;
        if r == InsertLow::Fail {
            r = self
                .insert_low(
                    BTR_MODIFY_TREE,
                    entry,
                    entry_size,
                    index,
                    page,
                    trx_id,
                )
                .await?;
        }
        Ok(r == InsertLow::Success)
    }

    async fn insert_low(
        &self,
        mode: usize,
        entry: &DTuple,
        entry_size: usize,
        index: &IndexDef,
        page: PageId,
        trx_id: TrxId,
    ) -> Result<InsertLow, DbErr> {
        let stack = self.stack()?;
        {
            let _g = self.mutex.lock().await;
            let d = *self.data.lock();
            if d.size >= d.max_size + IBUF_CONTRACT_DO_NOT_INSERT {
                // Too big: contract instead of inserting.
                drop(_g);
                self.contract_for_insert(true).await;
                return Ok(InsertLow::StrongFail);
            }
        }
        let mut guards = None;
        if mode == BTR_MODIFY_TREE {
            loop {
                let pess = self.pess_mutex.lock().await;
                let g = self.mutex.lock().await;
                if self.data.lock().enough_free_for_insert() {
                    guards = Some((pess, g));
                    break;
                }
                drop(g);
                drop(pess);
                if !self.add_free_page().await? {
                    return Ok(InsertLow::StrongFail);
                }
            }
        }
        let mut ibuf_entry =
            ibuf_entry_build(index, entry, page.space_id, page.page_no);
        let mut mtr = mtr_on(&stack);
        let mut merge = Vec::new();
        let r = self
            .insert_low_mtr(
                &mut mtr,
                &stack,
                mode,
                &mut ibuf_entry,
                entry_size,
                page,
                trx_id,
                &mut merge,
            )
            .await;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(MERGE_IN_INSERT) && mode == BTR_MODIFY_PREV {
            self.contract(true).await?;
        }
        let c = mtr.commit_after(&r).await;
        drop(guards);
        let r = r?;
        c?;
        if r == InsertLow::Success {
            {
                let mut d = self.data.lock();
                d.empty = false;
                d.n_inserts += 1;
            }
            if mode == BTR_MODIFY_TREE {
                self.contract_after_insert(entry_size).await;
            }
        }
        if !merge.is_empty() {
            self.read_merge_pages(false, &merge).await?;
        }
        Ok(r)
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_low_mtr<'s>(
        &self,
        mtr: &mut IbufMtr<'s>,
        stack: &'s PoolStack,
        mode: usize,
        ibuf_entry: &mut DTuple,
        entry_size: usize,
        page: PageId,
        trx_id: TrxId,
        merge: &mut Vec<PageId>,
    ) -> Result<InsertLow, DbErr> {
        let mut pcur = BtrPcur::new(&self.index);
        pcur.open(mtr, &self.index, ibuf_entry, PAGE_CUR_LE, mode).await?;
        // The volume of what is already buffered for the page.
        let buffered = ibuf_get_volume_buffered(mtr, &pcur, page).await?;

        // Check and set the bitmap in a mini-transaction of its own.
        let mut bm = mtr.nested();
        let r = async {
            let Some(bits) =
                ibuf_bitmap_get_bits(&mut bm, page, IBUF_BITMAP_FREE).await?
            else {
                return Ok(Some(false));
            };
            // The page was read in meanwhile, or explicit record locks
            // wait for it: inserting now could mean a lock wait that
            // never ends, or a merge that misses the entry.
            let is_read = stack.pool.peek(page);
            #[cfg(all(test, innodb_shuttle))]
            let is_read = is_read && !bug_is_planted(ONE_LOOK);
            let locks = stack.env.lock_sys.as_ref();
            let is_locked =
                locks.is_some_and(|s| !s.rec_locks(page).is_empty());
            #[cfg(all(test, innodb_shuttle))]
            let is_locked = is_locked && !bug_is_planted(LOCKS_IGNORED);
            if is_read || is_locked {
                return Ok(Some(false));
            }
            // ibuf_index_page_calc_free_from_bits(zip_size, bits): on a
            // compressed page the units are zip_size / 32 bytes.
            if buffered
                + entry_size
                + page_dir_calc_reserved_space_low(
                    PAGE_DIR_PREFIX_SLOT_SIZE,
                    1,
                )
                > ibuf_index_page_calc_free_from_bits_low(
                    bm.space_zip_size(page.space_id)?,
                    bits,
                )
            {
                return Ok(None);
            }
            if ibuf_bitmap_get_bits(&mut bm, page, IBUF_BITMAP_BUFFERED)
                .await?
                == Some(0)
            {
                ibuf_bitmap_set_bits(&mut bm, page, IBUF_BITMAP_BUFFERED, 1)
                    .await?;
            }
            Ok::<_, DbErr>(Some(true))
        }
        .await;
        bm.commit().await?;
        match r? {
            Some(true) => {}
            Some(false) => return Ok(InsertLow::StrongFail),
            None => {
                // The page would get too full: merge it (and pages near
                // it) instead.
                let p = frame(mtr, pcur.page()).await?;
                *merge = ibuf_get_merge_page_nos(
                    false,
                    p,
                    pcur.rec(),
                    self.merge_limit(),
                )?
                .0;
                return Ok(InsertLow::StrongFail);
            }
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(BITMAP_FIRST) && mode == BTR_MODIFY_PREV {
            mtr.commit().await?;
            *mtr = mtr_on(stack);
            crate::tests::test0shuttle_disk::pause(100).await;
            pcur.open(mtr, &self.index, ibuf_entry, PAGE_CUR_LE, mode).await?;
        }
        let cursor = &mut pcur.btr_cur;
        if mode == BTR_MODIFY_PREV {
            match btr_cur_optimistic_insert(
                mtr,
                BTR_NO_LOCKING_FLAG,
                cursor,
                &self.index,
                ibuf_entry,
                0,
                &mut None,
                &mut None,
            )
            .await?
            {
                InsertResult::Inserted(_) => {
                    update_max_trx_id(mtr, cursor.page, trx_id).await?;
                    Ok(InsertLow::Success)
                }
                InsertResult::Fail => Ok(InsertLow::Fail),
            }
        } else {
            // X-latch the root first: the pessimistic insert releases the
            // tree latch, after which latching the root would break the
            // latching order.
            btr_root_block_get(mtr, &self.index).await?;
            btr_cur_pessimistic_insert(
                mtr,
                BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG,
                cursor,
                &self.index,
                ibuf_entry,
                0,
                &mut None,
                &mut None,
            )
            .await?;
            update_max_trx_id(mtr, cursor.page, trx_id).await?;
            self.size_update(mtr).await?;
            Ok(InsertLow::Success)
        }
    }

    /// The most pages one merge batch reads: `IBUF_MAX_N_PAGES_MERGED`,
    /// at most a quarter of the buffer pool.
    fn merge_limit(&self) -> usize {
        IBUF_MAX_N_PAGES_MERGED
            .min(self.pool_pages.load(Ordering::Relaxed) / 4)
    }

    // -----------------------------------------------------------------
    // Contraction.

    /// `ibuf_contract_ext`: reads up to 8 pages that have buffered
    /// entries, around a random ibuf leaf position, so that they get
    /// merged. Returns `(bytes, pages)`: roughly the bytes merged plus
    /// one, and the pages read; `(0, 0)` if the insert buffer is empty.
    pub async fn contract_ext(
        &self,
        sync: bool,
    ) -> Result<(usize, usize), DbErr> {
        if !self.merges_allowed() {
            return Ok((0, 0));
        }
        let stack = self.stack()?;
        let g = self.mutex.lock().await;
        if self.data.lock().empty {
            return Ok((0, 0));
        }
        let mut mtr = mtr_on(&stack);
        let r = async {
            let mut pcur = BtrPcur::new(&self.index);
            pcur.open_at_rnd_pos(&mut mtr, &self.index, BTR_SEARCH_LEAF)
                .await?;
            let p = frame(&mut mtr, pcur.page()).await?;
            if page_get_n_recs(p) == 0 {
                // The tree is empty (the last record went with an
                // optimistic delete, which does not update `empty`;
                // without this the shutdown merge would loop for ever).
                self.data.lock().empty = true;
                return Ok(None);
            }
            Ok::<_, DbErr>(Some(ibuf_get_merge_page_nos(
                true,
                p,
                pcur.rec(),
                self.merge_limit(),
            )?))
        }
        .await;
        mtr.commit().await?;
        drop(g);
        let Some((pages, sum)) = r? else {
            return Ok((0, 0));
        };
        self.read_merge_pages(sync, &pages).await?;
        Ok((sum + 1, pages.len()))
    }

    /// `ibuf_contract`: [`Ibuf::contract_ext`], the bytes only.
    pub async fn contract(&self, sync: bool) -> Result<usize, DbErr> {
        Ok(self.contract_ext(sync).await?.0)
    }

    /// `ibuf_contract_for_n_pages`: contracts until at least `n_pages`
    /// pages were read or the insert buffer is empty. Returns the bytes.
    /// The caller holds no page latches: before each batch this waits for
    /// room in the log. (1.0.6 only checks once a second and after each
    /// `PCT_IO(100)` pages, in the master thread.)
    pub async fn contract_for_n_pages(
        &self,
        sync: bool,
        n_pages: usize,
    ) -> Result<usize, DbErr> {
        let stack = self.stack()?;
        let (mut sum_bytes, mut sum_pages) = (0, 0);
        while sum_pages < n_pages {
            // The pages are read by tasks of their own. Each reserves room
            // again, and does without its page if there is none.
            let n = self.merge_limit() as u64 + 1;
            drop(
                stack.log.log_room(&stack.pool, n * LOG_ROOM_PER_TASK).await?,
            );
            let _room = stack.room().await?;
            let (b, p) = self.contract_ext(sync).await?;
            if b == 0 {
                break;
            }
            sum_bytes += b;
            sum_pages += p;
        }
        Ok(sum_bytes)
    }

    /// `ibuf_contract_after_insert`: once the insert buffer is at its
    /// maximum size, contracts by about `entry_size` bytes after each
    /// pessimistic insert (synchronously if it is 5 pages over).
    async fn contract_after_insert(&self, entry_size: usize) {
        let sync = {
            let _g = self.mutex.lock().await;
            let d = *self.data.lock();
            if d.size < d.max_size + IBUF_CONTRACT_ON_INSERT_NON_SYNC {
                return;
            }
            d.size >= d.max_size + IBUF_CONTRACT_ON_INSERT_SYNC
        };
        let mut sum = 0;
        loop {
            let size = self.contract_for_insert(sync).await;
            sum += size;
            if size == 0 || sum >= entry_size {
                return;
            }
        }
    }

    /// [`Ibuf::contract`] on behalf of an insert. The pages belong to any
    /// table: to one that is being dropped, or to a damaged one. The insert
    /// doesn't fail for that. Returns 0 then.
    async fn contract_for_insert(&self, sync: bool) -> usize {
        self.contract(sync).await.unwrap_or_else(|e| {
            #[cfg(all(test, innodb_shuttle))]
            assert!(!bug_is_planted(INSERT_FAILS), "an insert fails: {e:?}");
            tracing::warn!(?e, "insert buffer merge failed");
            0
        })
    }

    /// `buf_read_ibuf_merge_pages`: reads the pages so that the read
    /// completion merges their buffered entries; if `sync`, waits for the
    /// last one. Pages of dropped tablespaces are skipped.
    pub async fn read_merge_pages(
        &self,
        sync: bool,
        pages: &[PageId],
    ) -> Result<(), DbErr> {
        let stack = self.stack()?;
        let mut live = Vec::with_capacity(pages.len());
        for &p in pages {
            let space = stack.env.fil.acquire(p.space_id).await;
            if matches!(space, Err(DbErr::TablespaceDeleted)) {
                // buf_read_ibuf_merge_pages: the tablespace was deleted;
                // remove the page's entries.
                self.merge_or_delete_for_page(&mut None, p, false).await?;
                continue;
            }
            // After any other error the entries stay.
            space?;
            if sync && self.merges_allowed() && stack.pool.peek(p) {
                // Resident already (1.0.6 skips it; the entries would
                // wait for its next read): merge now. Only without
                // latches, which the synchronous contraction holds.
                #[cfg(all(test, innodb_shuttle))]
                if bug_is_planted(IN_POOL_IS_MERGED) {
                    self.merge_or_delete_for_page(&mut None, p, true).await?;
                    continue;
                }
                if let Some(PageGuard::Write(g)) = stack
                    .pool
                    .get_owned(p, LatchMode::Exclusive, GetMode::IfInPool)
                    .await?
                {
                    self.merge_or_delete_for_page(&mut Some(g), p, true)
                        .await?;
                }
            } else {
                live.push(p);
            }
        }
        let Some((last, rest)) = live.split_last() else {
            return Ok(());
        };
        stack.pool.prefetch(rest);
        if sync {
            let g = stack
                .pool
                .get(*last, LatchMode::Shared, GetMode::Always)
                .await?;
            drop(g);
        } else {
            stack.pool.prefetch(&[*last]);
        }
        Ok(())
    }
}

impl IbufHooks for Ibuf {
    fn should_try(&self, index: &IndexDef, ignore_sec_unique: bool) -> bool {
        Ibuf::should_try(self, index, ignore_sec_unique)
    }

    fn insert(
        self: Arc<Self>,
        index: IndexDef,
        entry: DTuple,
        page: PageId,
        trx_id: TrxId,
    ) -> BoxFuture<'static, Result<bool, DbErr>> {
        Box::pin(async move {
            Ibuf::insert(&self, &index, &entry, page, trx_id).await
        })
    }

    fn free_excess_pages(
        self: Arc<Self>,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        Box::pin(async move { Ibuf::free_excess_pages(&self).await })
    }

    fn buffered_pages(
        self: Arc<Self>,
        bitmap: PageId,
    ) -> BoxFuture<'static, Result<Vec<PageNo>, DbErr>> {
        Box::pin(async move {
            if self.force_recovery()
                >= crate::ibuf::ibuf0merge::RECOVERY_NO_IBUF_MERGE
            {
                return Ok(Vec::new());
            }
            let stack = self.stack()?;
            let mut mtr = mtr_on(&stack);
            let zip_size = mtr.space_zip_size(bitmap.space_id)?;
            let s = mtr.get_s(bitmap).await?;
            let b = mtr.bytes(s);
            let pages = match is_bitmap_page(b) {
                true => ibuf_bitmap_page_buffered(b, zip_size, bitmap.page_no),
                false => Vec::new(),
            };
            mtr.commit().await?;
            Ok(pages)
        })
    }

    fn page_created(
        self: Arc<Self>,
        page: PageId,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        Box::pin(async move {
            #[cfg(all(test, innodb_shuttle))]
            if bug_is_planted(OLD_ENTRIES_KEPT) {
                return Ok(());
            }
            if self.force_recovery()
                >= crate::ibuf::ibuf0merge::RECOVERY_NO_IBUF_MERGE
                || trx_sys_hdr_page(page.space_id, page.page_no)
                || ibuf_page_never_buffered(
                    page.space_id,
                    self.space_zip_size(page.space_id),
                    page.page_no,
                )
            {
                return Ok(());
            }
            self.merge_or_delete_for_page(&mut None, page, true).await
        })
    }
}

/// A pool mini-transaction without `log_free_check`: the insert buffer
/// runs inside B-tree operations that hold latches.
pub(crate) fn mtr_on(stack: &PoolStack) -> IbufMtr<'_> {
    Mtr::with_env(&stack.pool, &stack.log, &stack.env)
}

/// The ibuf tree segment header on the header page.
pub(crate) fn seg_header() -> FsegHeaderRef {
    FsegHeaderRef {
        page_no: IBUF_HEADER_PAGE_NO,
        off: IBUF_HEADER + IBUF_TREE_SEG_HEADER,
    }
}

/// The free list base node on the root.
pub(crate) fn free_list_base() -> FilAddr {
    FilAddr::new(IBUF_TREE_ROOT_PAGE_NO, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST)
}

/// The free list node of `page_no`.
fn free_list_node(page_no: PageNo) -> FilAddr {
    FilAddr::new(page_no, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST_NODE)
}

/// `page_update_max_trx_id` on an ibuf tree page.
async fn update_max_trx_id<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    trx_id: TrxId,
) -> Result<(), DbErr> {
    frame_mut(io, page)
        .await?
        .redo(|p, r| page_update_max_trx_id_logged(p, trx_id, r));
    Ok(())
}

/// Whether the ibuf record at `rec` of `p` is for `page`.
fn rec_is_for(p: &[u8], rec: usize, page: PageId) -> Result<bool, DbErr> {
    let (space, no) = IbufRec::new(p, rec)?.space_page()?;
    Ok(space == page.space_id && no == page.page_no)
}

/// `ibuf_get_volume_buffered`: an upper limit of the space the entries
/// buffered for `page` take in it, counted around the cursor position
/// (the left sibling is X-latched by `BTR_MODIFY_PREV` /
/// `BTR_MODIFY_TREE`). `UNIV_PAGE_SIZE` if the entries may extend past
/// the latched pages.
pub async fn ibuf_get_volume_buffered(
    mtr: &mut IbufMtr<'_>,
    pcur: &BtrPcur,
    page: PageId,
) -> Result<usize, DbErr> {
    use crate::innodb::innodb0types::UNIV_PAGE_SIZE;
    let mut volume = 0;
    let cur_page = pcur.page();
    let p = frame(mtr, cur_page).await?.to_vec();
    let mut rec = pcur.rec();
    if page_rec_is_supremum(rec) {
        rec = page_rec_get_prev(&p, rec)?;
    }
    let mut count_later = false;
    while !page_rec_is_infimum(rec) {
        if !rec_is_for(&p, rec, page)? {
            count_later = true;
            break;
        }
        volume += IbufRec::new(&p, rec)?.volume()?;
        rec = page_rec_get_prev(&p, rec)?;
    }
    if !count_later {
        let prev_no = btr_page_get_prev(&p);
        if prev_no != FILL_NULL {
            let prev = PageId { space_id: IBUF_SPACE_ID, page_no: prev_no };
            mtr.latch_page(prev, PageLatch::X).await?;
            let pp = frame(mtr, prev).await?.to_vec();
            if btr_page_get_next(&pp) != cur_page.page_no {
                return Err(DbErr::Corruption);
            }
            let mut rec = page_rec_get_prev(&pp, page_get_supremum_rec(&pp))?;
            loop {
                if page_rec_is_infimum(rec) {
                    // The entries may go on to the page before, which is
                    // not latched and cannot be in the latching order.
                    return Ok(UNIV_PAGE_SIZE);
                }
                if !rec_is_for(&pp, rec, page)? {
                    break;
                }
                volume += IbufRec::new(&pp, rec)?.volume()?;
                rec = page_rec_get_prev(&pp, rec)?;
            }
        }
    }
    // count_later:
    let mut rec = pcur.rec();
    if !page_rec_is_supremum(rec) {
        rec = page_rec_get_next(&p, rec)?;
    }
    while !page_rec_is_supremum(rec) {
        if !rec_is_for(&p, rec, page)? {
            return Ok(volume);
        }
        volume += IbufRec::new(&p, rec)?.volume()?;
        rec = page_rec_get_next(&p, rec)?;
    }
    let next_no = btr_page_get_next(&p);
    if next_no == FILL_NULL {
        return Ok(volume);
    }
    let next = PageId { space_id: IBUF_SPACE_ID, page_no: next_no };
    mtr.latch_page(next, PageLatch::X).await?;
    let np = frame(mtr, next).await?.to_vec();
    if btr_page_get_prev(&np) != cur_page.page_no {
        return Err(DbErr::Corruption);
    }
    let mut rec = page_rec_get_next(
        &np,
        crate::page::page0page::page_get_infimum_rec(&np),
    )?;
    loop {
        if page_rec_is_supremum(rec) {
            // The entries may go on to the page after.
            return Ok(UNIV_PAGE_SIZE);
        }
        if !rec_is_for(&np, rec, page)? {
            return Ok(volume);
        }
        volume += IbufRec::new(&np, rec)?.volume()?;
        rec = page_rec_get_next(&np, rec)?;
    }
}

/// `ibuf_get_merge_page_nos`: the pages (of one space, in one merge area
/// of 8 pages, at most `limit`) whose entries are around `rec` on the
/// ibuf leaf `p`, in ascending order, and the sum of their volumes. For
/// `contract`, all of them; otherwise the page of `rec` and the pages
/// with enough buffered to be worth reading.
pub fn ibuf_get_merge_page_nos(
    contract: bool,
    p: &[u8],
    rec: usize,
    limit: usize,
) -> Result<(Vec<PageId>, usize), DbErr> {
    let mut out = Vec::new();
    let mut rec = rec;
    if page_rec_is_supremum(rec) {
        rec = page_rec_get_prev(p, rec)?;
    }
    if page_rec_is_infimum(rec) {
        rec = page_rec_get_next(p, rec)?;
    }
    if page_rec_is_supremum(rec) {
        return Ok((out, 0));
    }
    let (first_space, first_page) = IbufRec::new(p, rec)?.space_page()?;
    let area = |no: PageNo| no / IBUF_MERGE_AREA;
    // Go back to the start of the merge area, the page start or the
    // limit.
    let (mut prev_space, mut prev_page) = (0, 0);
    let mut n_pages = 0;
    while !page_rec_is_infimum(rec) && n_pages < limit {
        let (s, no) = IbufRec::new(p, rec)?.space_page()?;
        if s != first_space || area(no) != area(first_page) {
            break;
        }
        if no != prev_page || s != prev_space {
            n_pages += 1;
        }
        (prev_space, prev_page) = (s, no);
        rec = page_rec_get_prev(p, rec)?;
    }
    rec = page_rec_get_next(p, rec)?;
    // (0, 0) and (0, 1) cannot have buffered entries: they serve as
    // "none" and "end of page".
    let (mut prev_space, mut prev_page) = (0u32, 0u32);
    let mut sum_volumes = 0;
    let mut volume_for_page = 0;
    let threshold = ((IBUF_MERGE_THRESHOLD - 1)
        * crate::innodb::innodb0types::UNIV_PAGE_SIZE
        / IBUF_PAGE_SIZE_PER_FREE_SPACE)
        / IBUF_MERGE_THRESHOLD;
    while out.len() < limit {
        let (s, no): (SpaceId, PageNo) = if page_rec_is_supremum(rec) {
            (0, 1)
        } else {
            IbufRec::new(p, rec)?.space_page()?
        };
        if (s != prev_space || no != prev_page)
            && (prev_space != 0 || prev_page != 0)
        {
            if (prev_page == first_page && prev_space == first_space)
                || contract
                || volume_for_page > threshold
            {
                out.push(PageId { space_id: prev_space, page_no: prev_page });
                sum_volumes += volume_for_page;
            }
            if s != first_space || area(no) != area(first_page) {
                break;
            }
            volume_for_page = 0;
        }
        if no == 1 && s == 0 {
            break;
        }
        volume_for_page += IbufRec::new(p, rec)?.volume()?;
        (prev_space, prev_page) = (s, no);
        rec = page_rec_get_next(p, rec)?;
    }
    Ok((out, sum_volumes))
}

/// The used pages of the ibuf segment, for tests.
#[cfg(test)]
pub(crate) async fn read_seg_used<IO: FilePages + ?Sized>(
    io: &mut IO,
) -> Result<u32, DbErr> {
    Ok(fseg_n_reserved_pages(io, IBUF_SPACE_ID, seg_header()).await?.1)
}

impl Ibuf {
    /// The compressed page size of `space`, 0 if it is uncompressed or not
    /// loaded. Then [`ibuf_page_never_buffered`] can say no by mistake, but
    /// never yes.
    pub(crate) fn space_zip_size(&self, space: SpaceId) -> usize {
        self.stack
            .upgrade()
            .and_then(|s| s.env.fil.space_zip_size(space))
            .unwrap_or(0)
    }
}

/// `ibuf_fixed_addr_page` or a descriptor page: never has buffered
/// entries.
pub fn ibuf_page_never_buffered(
    space: SpaceId,
    zip_size: usize,
    page_no: PageNo,
) -> bool {
    ibuf_fixed_addr_page(space, zip_size, page_no)
        || fsp_descr_page(zip_size, page_no)
}
