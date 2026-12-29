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
            btr_latch_ibuf_free_pages, btr_page_get_next, btr_page_get_prev,
            frame, frame_mut,
        },
        btr0cur::{
            InsertResult, btr_cur_optimistic_insert,
            btr_cur_pessimistic_insert,
        },
        btr0io::{BtrIo, PageLatch},
        btr0pcur::BtrPcur,
        btr0types::{
            BTR_MODIFY_LEAF, BTR_MODIFY_TREE, BTR_NO_LOCKING_FLAG,
            BTR_NO_UNDO_LOG_FLAG, BTR_SEARCH_LEAF,
        },
    },
    buf::pool::{
        BufPool, BufferPool, FreeFrames, GetMode, LatchMode, PageGuard,
        runtime::BoxFuture,
    },
    data::data0types::DTuple,
    fil::fil0types::{FILL_NULL, FilHeader, FilPageType},
    fsp::{
        fsp0ahead::Ahead,
        fsp0fsp::{
            FsegHeaderRef, fseg_alloc_free_page, fseg_free_page,
            fseg_n_reserved_pages, fsp_lock_space,
        },
        fsp0io::FspIo,
        fsp0types::Direction,
    },
    fut::{
        fut0fut::FilePages,
        fut0lst::{
            FilAddr, flst_add_last, flst_get_last, flst_get_len,
            flst_get_prev_addr, flst_remove,
        },
    },
    ibuf::{
        IbufHooks,
        ibuf0bitmap::{
            ibuf_bitmap_get_bits_held, ibuf_bitmap_page_id,
            ibuf_bitmap_set_bits_held,
            ibuf_index_page_calc_free_from_bits_low,
            ibuf_try_latch_bitmap_page,
        },
        ibuf0rec::{IbufRec, ibuf_entry_build},
        ibuf0types::*,
    },
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId, TrxId},
    log::log0room::LOG_ROOM_PER_TASK,
    mtr::{
        mtr0env::{PageEnv, PoolStack, Waits},
        mtr0mtr::{LogSink, Mtr, MtrLogSink},
        mtr0stop::Stop,
    },
    page::{
        page0cur::{PAGE_CUR_LE, page_cur_open_on_rnd_user_rec},
        page0page::{
            PAGE_DIR_PREFIX_SLOT_SIZE, PAGE_HEADER,
            page_dir_calc_reserved_space_low,
            page_get_free_space_of_empty_low, page_get_index_id,
            page_get_level, page_get_n_recs, page_get_supremum_rec,
            page_rec_get_next, page_rec_get_prev, page_rec_is_infimum,
            page_rec_is_supremum, page_update_max_trx_id_logged,
        },
        page0types::{PageWrite, set},
    },
    rem::{rem0rec::rec_get_converted_size, rem0types::IndexDef},
    ut::{
        ut0latch::{Level, StepMutex},
        ut0sync::{
            AtomicBool, AtomicU64, AtomicUsize, Mutex, Notify, Ordering,
        },
    },
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    ibuf::ibuf0shuttle_tests::{
        BITMAP_FIRST, FREE_LIST_EMPTY, IN_POOL_IS_MERGED, LOCKS_IGNORED,
        MERGE_IN_INSERT, ONE_LOOK,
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
#[derive(Clone, Debug, PartialEq, Eq)]
enum InsertLow {
    /// `DB_SUCCESS`.
    Success,
    /// `DB_FAIL`: the optimistic insert did not fit; retry pessimistically.
    Fail,
    /// `DB_STRONG_FAIL`: do not buffer.
    StrongFail,
    /// The same, because the page would get too full. These pages are to be
    /// read, so that their entries are merged.
    Full(Vec<PageId>),
}

/// The answer of [`Ibuf::may_buffer`].
#[derive(Debug, PartialEq, Eq)]
enum MayBuffer {
    Yes,
    No,
    /// The page has no room for the entry.
    Full,
}

/// What [`Ibuf::insert`] buffers.
#[derive(Clone, Debug)]
struct NewEntry {
    /// The record of the insert buffer.
    entry: DTuple,
    /// The size of the record in the index.
    entry_size: usize,
    /// The leaf that it is for.
    page: PageId,
    trx_id: TrxId,
}

/// The insert buffer (`ibuf_t` and its mutexes).
pub struct Ibuf {
    stack: Weak<PoolStack>,
    pub(crate) index: IndexDef,
    use_: IbufUse,
    /// `ibuf_mutex`.
    pub(crate) mutex: StepMutex<()>,
    /// `ibuf_pessimistic_insert_mutex`.
    pess_mutex: StepMutex<()>,
    pub(crate) data: Mutex<IbufData>,
    /// See [`IbufHooks::has_excess`].
    has_freed_excess: AtomicBool,
    /// Wakes the background merge. An insert that finds the insert buffer too
    /// large doesn't merge pages itself, unlike in 1.0.6: it has latches of its
    /// index, and would wait for reads with them.
    pub(crate) too_large: Arc<Notify>,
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
        ibuf.step(stack, |mtr| {
            fsp_lock_space(mtr, IBUF_SPACE_ID)?;
            mtr.try_latch(ibuf_header_page_id(), PageLatch::X)?;
            let _g = ibuf.mutex.lock();
            let (_, used) =
                fseg_n_reserved_pages(mtr, IBUF_SPACE_ID, seg_header())?;
            ibuf.data.lock().seg_size = used as usize;
            ibuf.size_update(mtr)
        })
        .await?;
        Ok(ibuf)
    }

    /// Runs `f`, which never waits, in a mini-transaction, and commits that. If
    /// `f` stops, which it does only before its first change, this waits
    /// without any latches or mutexes of `f`, and calls it again. It needs no
    /// room in the log, because the caller can still have latches.
    pub(super) async fn step<T>(
        &self,
        stack: &Arc<PoolStack>,
        mut f: impl FnMut(&mut IbufMtr<'_>) -> Result<T, Stop>,
    ) -> Result<T, DbErr> {
        let env = PageEnv::from(stack.clone());
        let mut waits = Waits::new(&env);
        loop {
            let Waits { cannot_grow, frames, .. } = &mut waits;
            match self.try_step(stack, *cannot_grow, frames, &mut f) {
                Ok(x) => return Ok(x),
                Err(stop) => waits.wait(stop).await?,
            }
        }
    }

    /// One try of [`Self::step`]. `cannot_grow`: see [`Waits::cannot_grow`]. It
    /// leaves the `frames` that it doesn't need.
    fn try_step<'s, T>(
        &self,
        stack: &'s PoolStack,
        cannot_grow: bool,
        frames: &mut FreeFrames<'s>,
        f: impl FnOnce(&mut IbufMtr<'_>) -> Result<T, Stop>,
    ) -> Result<T, Stop> {
        let mut mtr = mtr_on(stack);
        mtr.cannot_grow = cannot_grow;
        mtr.frames = std::mem::take(frames);
        let r = f(&mut mtr);
        let r = mtr.end_of_step(r, 0);
        *frames = std::mem::take(&mut mtr.frames);
        mtr.commit_now()?;
        r
    }

    /// The insert buffer without a look at its pages, which can be damaged.
    /// Only for a `force_recovery` that doesn't merge.
    pub(crate) fn unread(stack: &Arc<PoolStack>, use_: IbufUse) -> Arc<Ibuf> {
        let pool_pages = stack.pool.stats().pages_total;
        Arc::new(Ibuf {
            stack: Arc::downgrade(stack),
            index: ibuf_index(),
            use_,
            mutex: StepMutex::new(Level::IbufMutex, ()),
            pess_mutex: StepMutex::new(Level::IbufPessimistic, ()),
            data: Mutex::new(IbufData {
                max_size: pool_pages / IBUF_POOL_SIZE_PER_MAX_SIZE,
                ..IbufData::default()
            }),
            too_large: Default::default(),
            pending: Default::default(),
            force_recovery: AtomicUsize::new(0),
            hold_merges: AtomicBool::new(false),
            flush_count: AtomicU64::new(0),
            merge_enabled: AtomicBool::new(false),
            has_freed_excess: AtomicBool::new(false),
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
    pub(crate) fn size_update<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
    ) -> Result<(), Stop> {
        let root = ibuf_root_page_id();
        io.try_latch(root, PageLatch::X)?;
        let free_list_len =
            flst_get_len(io, IBUF_SPACE_ID, free_list_base())? as usize;
        let p = frame(io, root)?;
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
        self.step(&stack, |mtr| self.add_free_page_step(mtr)).await
    }

    fn add_free_page_step(&self, mtr: &mut IbufMtr<'_>) -> Result<bool, Stop> {
        // The space latch comes before the ibuf latches.
        fsp_lock_space(mtr, IBUF_SPACE_ID)?;
        mtr.try_latch(ibuf_header_page_id(), PageLatch::X)?;
        let _g = self.mutex.lock();
        mtr.try_latch(ibuf_root_page_id(), PageLatch::X)?;
        let last = flst_get_last(mtr, IBUF_SPACE_ID, free_list_base())?;
        if !last.is_null() {
            let page_no = last.page_no;
            let last = PageId { space_id: IBUF_SPACE_ID, page_no };
            mtr.try_latch(last, PageLatch::X)?;
        }
        // A dry run tells which page it will be, because its bitmap page has to
        // be latched before the first change, too.
        let (hdr, up) = (seg_header(), Direction::FspUp);
        let mut ahead = Ahead::new(mtr.beneath().ok_or(DbErr::Error)?);
        let page_no =
            fseg_alloc_free_page(&mut ahead, IBUF_SPACE_ID, hdr, 0, up)?;
        if page_no == FILL_NULL {
            return Ok(false);
        }
        ahead.finish()?;
        let page = PageId { space_id: IBUF_SPACE_ID, page_no };
        ibuf_try_latch_bitmap_page(mtr, page)?;

        let taken = fseg_alloc_free_page(mtr, IBUF_SPACE_ID, hdr, 0, up)?;
        debug_assert_eq!(taken, page_no);
        let (base, node) = (free_list_base(), free_list_node(page_no));
        flst_add_last(mtr, IBUF_SPACE_ID, base, node)?;
        let mut p = mtr.held_mut(page)?;
        set!(p, FilHeader, page_type, FilPageType::IbufFreeList as u16);
        ibuf_bitmap_set_bits_held(mtr, page, IBUF_BITMAP_IBUF, 1)?;
        let mut d = self.data.lock();
        d.seg_size += 1;
        d.free_list_len += 1;
        Ok(true)
    }

    /// `ibuf_remove_free_page`: returns the last page of the free list to
    /// the file segment, if the free list is too long.
    pub async fn remove_free_page(&self) -> Result<(), DbErr> {
        let stack = self.stack()?;
        self.step(&stack, |mtr| self.remove_free_page_step(mtr)).await
    }

    fn remove_free_page_step(
        &self,
        mtr: &mut IbufMtr<'_>,
    ) -> Result<(), Stop> {
        fsp_lock_space(mtr, IBUF_SPACE_ID)?;
        mtr.try_latch(ibuf_header_page_id(), PageLatch::X)?;
        let _pess = self.pess_mutex.lock();
        let _g = self.mutex.lock();
        if !self.data.lock().too_much_free() {
            return Ok(());
        }
        // The page, and the one before it in the list.
        mtr.try_latch(ibuf_root_page_id(), PageLatch::X)?;
        let base = free_list_base();
        let node = flst_get_last(mtr, IBUF_SPACE_ID, base)?;
        let page_no = node.page_no;
        let page = PageId { space_id: IBUF_SPACE_ID, page_no };
        mtr.try_latch(page, PageLatch::X)?;
        let before = flst_get_prev_addr(mtr, IBUF_SPACE_ID, node)?;
        if !before.is_null() {
            let before = PageId { page_no: before.page_no, ..page };
            mtr.try_latch(before, PageLatch::X)?;
        }
        ibuf_try_latch_bitmap_page(mtr, page)?;

        fseg_free_page(mtr, IBUF_SPACE_ID, seg_header(), page_no)?;
        flst_remove(mtr, IBUF_SPACE_ID, base, node)?;
        ibuf_bitmap_set_bits_held(mtr, page, IBUF_BITMAP_IBUF, 0)?;
        let mut d = self.data.lock();
        d.seg_size -= 1;
        d.free_list_len -= 1;
        Ok(())
    }

    /// `ibuf_free_excess_pages`: frees at most 4 surplus pages of the free
    /// list. Called before a segment operation takes the system
    /// tablespace latch in a mini-transaction that does not hold it.
    pub async fn free_excess_pages(&self) -> Result<(), DbErr> {
        for _ in 0..4 {
            if !self.data.lock().too_much_free() {
                return Ok(());
            }
            self.remove_free_page().await?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------
    // Inserts.

    /// The planted mistake [`BITMAP_FIRST`]: whether the bitmap allows the
    /// insert, which it then already counts.
    #[cfg(all(test, innodb_shuttle))]
    fn set_bitmap_first(
        &self,
        index: &IndexDef,
        entry: &DTuple,
        page: PageId,
        trx_id: TrxId,
        cannot_grow: bool,
    ) -> Result<bool, Stop> {
        let stack = self.stack()?;
        let entry_size = rec_get_converted_size(index, entry, 0)?;
        let new = NewEntry { entry: entry.clone(), entry_size, page, trx_id };
        let step = |mtr: &mut IbufMtr<'_>| {
            ibuf_try_latch_bitmap_page(mtr, page)?;
            let may = self.may_buffer(mtr, &stack, 0, &new)? == MayBuffer::Yes;
            if may {
                set_buffered(mtr, page)?;
            }
            Ok(may)
        };
        let mut frames = FreeFrames::default();
        let may = self.try_step(&stack, cannot_grow, &mut frames, step)?;
        let n = shuttle::rand::Rng::gen_range(
            &mut shuttle::rand::thread_rng(),
            0..=100,
        );
        (0..n).for_each(|_| shuttle::thread::yield_now());
        Ok(may)
    }

    /// `ibuf_insert`: buffers the insert of `entry` into the leaf `page`
    /// of the non-unique secondary `index`, stamping the ibuf leaf with
    /// `trx_id`. Returns `false` if it was not buffered (the caller
    /// reads the page and inserts). It has mini-transactions of its own, and
    /// the caller can have latches of the index. If it stops, `entry` isn't
    /// buffered, but the insert buffer can have got a free page. `cannot_grow`:
    /// see [`Waits::cannot_grow`]. `frames`: for its new pages.
    #[allow(clippy::too_many_arguments)]
    pub fn try_insert(
        &self,
        index: &IndexDef,
        entry: &DTuple,
        page: PageId,
        trx_id: TrxId,
        cannot_grow: bool,
        frames: FreeFrames<'_>,
    ) -> Result<bool, Stop> {
        debug_assert!(!index.is_clust());
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(BITMAP_FIRST)
            && !self.set_bitmap_first(
                index,
                entry,
                page,
                trx_id,
                cannot_grow,
            )?
        {
            return Ok(false);
        }
        if self.use_ == IbufUse::None {
            return Ok(false);
        }
        let entry_size = rec_get_converted_size(index, entry, 0)?;
        if entry_size >= page_get_free_space_of_empty_low(index.comp) / 2 {
            return Ok(false);
        }
        if self.is_too_large() {
            return Ok(false);
        }
        let stack = self.stack()?;
        // Shorter: `stack` is only borrowed here.
        let mut frames: FreeFrames<'_> = frames;
        let ibuf_entry =
            ibuf_entry_build(index, entry, page.space_id, page.page_no);
        let new = NewEntry { entry: ibuf_entry, entry_size, page, trx_id };
        let mut r =
            self.try_step(&stack, cannot_grow, &mut frames, |mtr| {
                self.insert_step(mtr, &stack, &mut new.clone())
            })?;
        if r == InsertLow::Fail {
            r = self.insert_pessimistic(&stack, new, cannot_grow, frames)?;
        }
        if r == InsertLow::Success {
            let mut d = self.data.lock();
            d.empty = false;
            d.n_inserts += 1;
        }
        if let InsertLow::Full(pages) = &mut r {
            // They are merged when they are read. The background merge finds
            // those of a dropped tablespace.
            pages.retain(|p| stack.env.fil.loaded(p.space_id).is_some());
            stack.pool.prefetch(pages);
        }
        Ok(r == InsertLow::Success)
    }

    /// Whether the insert buffer has reached the size at which it takes nothing
    /// more. Then it wakes the background merge.
    fn is_too_large(&self) -> bool {
        let d = self.data();
        let is_too_large = d.size >= d.max_size + IBUF_CONTRACT_DO_NOT_INSERT;
        if is_too_large {
            self.too_large.notify_one();
        }
        is_too_large
    }

    /// `ibuf_insert_low` on one leaf of the insert buffer
    /// (`BTR_MODIFY_PREV`): buffers `new` if there is room on its leaf of the insert buffer. The
    /// bitmap page changes in the same mini-transaction. In 1.0.6 it has one of
    /// its own, before the insert.
    fn insert_step(
        &self,
        mtr: &mut IbufMtr<'_>,
        stack: &PoolStack,
        new: &mut NewEntry,
    ) -> Result<InsertLow, Stop> {
        let mut pcur = BtrPcur::new(&self.index);
        let (mode, latch) = (PAGE_CUR_LE, BTR_MODIFY_LEAF);
        pcur.try_open(mtr, &self.index, &new.entry, mode, latch)?;
        // The volume of what is already buffered for the page.
        let buffered = ibuf_get_volume_buffered(mtr, &pcur, new.page)?;
        ibuf_try_latch_bitmap_page(mtr, new.page)?;
        #[cfg(all(test, innodb_shuttle))]
        let looks = !bug_is_planted(BITMAP_FIRST);
        #[cfg(not(all(test, innodb_shuttle)))]
        let looks = true;
        if looks {
            match self.may_buffer(mtr, stack, buffered, new)? {
                MayBuffer::Yes => {}
                MayBuffer::No => return Ok(InsertLow::StrongFail),
                MayBuffer::Full => return self.merge_instead(mtr, &pcur),
            }
        }
        // Everything that it needs is latched, so it doesn't wait.
        let inserted = btr_cur_optimistic_insert(
            mtr,
            BTR_NO_LOCKING_FLAG,
            &mut pcur.btr_cur,
            &self.index,
            &mut new.entry,
            0,
            &mut None,
            &mut None,
        )?;
        if matches!(inserted, InsertResult::Fail) {
            return Ok(InsertLow::Fail);
        }
        update_max_trx_id(mtr, pcur.page(), new.trx_id)?;
        if looks {
            set_buffered(mtr, new.page)?;
        }
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(MERGE_IN_INSERT) {
            let mut frames = FreeFrames::default();
            let step = |mtr: &mut IbufMtr<'_>| self.contract_step(mtr, None);
            self.try_step(stack, true, &mut frames, step)?;
        }
        Ok(InsertLow::Success)
    }

    /// `ibuf_insert_low` with `BTR_MODIFY_TREE`: the insert buffer may get
    /// another page.
    fn insert_pessimistic<'s>(
        &self,
        stack: &'s PoolStack,
        mut new: NewEntry,
        cannot_grow: bool,
        mut frames: FreeFrames<'s>,
    ) -> Result<InsertLow, Stop> {
        let r = loop {
            if self.is_too_large() {
                return Ok(InsertLow::StrongFail);
            }
            let step = |mtr: &mut IbufMtr<'_>| {
                self.insert_pessimistic_step(mtr, stack, &mut new)
            };
            let r = self.try_step(stack, cannot_grow, &mut frames, step)?;
            if let Some(r) = r {
                break r;
            }
            let add = |mtr: &mut IbufMtr<'_>| self.add_free_page_step(mtr);
            if !self.try_step(stack, cannot_grow, &mut frames, add)? {
                return Ok(InsertLow::StrongFail);
            }
        };
        // `ibuf_contract_after_insert`: 1.0.6 merges about `entry_size` bytes
        // itself.
        let d = self.data();
        if r == InsertLow::Success
            && d.size >= d.max_size + IBUF_CONTRACT_ON_INSERT_NON_SYNC
        {
            self.too_large.notify_one();
        }
        Ok(r)
    }

    /// `None` if there are too few free pages for it.
    fn insert_pessimistic_step(
        &self,
        mtr: &mut IbufMtr<'_>,
        stack: &PoolStack,
        new: &mut NewEntry,
    ) -> Result<Option<InsertLow>, Stop> {
        let _pess = self.pess_mutex.lock();
        let _g = self.mutex.lock();
        if !self.data.lock().enough_free_for_insert() {
            return Ok(None);
        }
        let mut pcur = BtrPcur::new(&self.index);
        let mode = BTR_MODIFY_TREE;
        pcur.try_open(mtr, &self.index, &new.entry, PAGE_CUR_LE, mode)?;
        let buffered = ibuf_get_volume_buffered(mtr, &pcur, new.page)?;
        // The root and the free pages for a split of each level. The bitmap
        // page comes after them.
        let n_new = self.data.lock().height + 1;
        btr_latch_ibuf_free_pages(mtr, &self.index, n_new)?;
        ibuf_try_latch_bitmap_page(mtr, new.page)?;
        match self.may_buffer(mtr, stack, buffered, new)? {
            MayBuffer::Yes => {}
            MayBuffer::No => return Ok(Some(InsertLow::StrongFail)),
            MayBuffer::Full => {
                return self.merge_instead(mtr, &pcur).map(Some);
            }
        }
        let cursor = &mut pcur.btr_cur;
        btr_cur_pessimistic_insert(
            mtr,
            BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG,
            cursor,
            &self.index,
            &mut new.entry,
            0,
            &mut None,
            &mut None,
        )?;
        update_max_trx_id(mtr, cursor.page, new.trx_id)?;
        set_buffered(mtr, new.page)?;
        self.size_update(mtr)?;
        Ok(Some(InsertLow::Success))
    }

    /// Whether the entry `new` can be buffered. `buffered` is the volume of the
    /// entries for its page so far. `bm` has latched the bitmap page of that.
    fn may_buffer(
        &self,
        bm: &mut IbufMtr<'_>,
        stack: &PoolStack,
        buffered: usize,
        new: &NewEntry,
    ) -> Result<MayBuffer, DbErr> {
        let page = new.page;
        let zip_size = bm.space_zip_size(page.space_id)?;
        let bits = ibuf_bitmap_get_bits_held(bm, page, IBUF_BITMAP_FREE)?;
        let Some(bits) = bits else { return Ok(MayBuffer::No) };
        // The page was read in meanwhile, or explicit record locks
        // wait for it: inserting now could mean a lock wait that
        // never ends, or a merge that misses the entry.
        let is_read = stack.pool.peek(page);
        #[cfg(all(test, innodb_shuttle))]
        let is_read = is_read && !bug_is_planted(ONE_LOOK);
        let locks = stack.env.lock_sys.as_ref();
        let is_locked = locks.is_some_and(|s| !s.rec_locks(page).is_empty());
        #[cfg(all(test, innodb_shuttle))]
        let is_locked = is_locked && !bug_is_planted(LOCKS_IGNORED);
        if is_read || is_locked {
            return Ok(MayBuffer::No);
        }
        // ibuf_index_page_calc_free_from_bits(zip_size, bits): on a
        // compressed page the units are zip_size / 32 bytes.
        let slot =
            page_dir_calc_reserved_space_low(PAGE_DIR_PREFIX_SLOT_SIZE, 1);
        let free = ibuf_index_page_calc_free_from_bits_low(zip_size, bits);
        Ok(match buffered + new.entry_size + slot > free {
            true => MayBuffer::Full,
            false => MayBuffer::Yes,
        })
    }

    /// The page would get too full: it is merged, and so are pages near it. The
    /// leaf at `pcur` has their entries.
    fn merge_instead(
        &self,
        mtr: &IbufMtr<'_>,
        pcur: &BtrPcur,
    ) -> Result<InsertLow, Stop> {
        let p = frame(mtr, pcur.page())?;
        let limit = self.merge_limit();
        let pages = ibuf_get_merge_page_nos(false, p, pcur.rec(), limit)?.0;
        Ok(InsertLow::Full(pages))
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
        let mut leaf = None;
        let found = self.step(&stack, |mtr| {
            let r = self.contract_step(mtr, leaf);
            if let Err(Stop::Page(page)) = r {
                leaf = Some(page);
            }
            r
        });
        let Some((pages, sum)) = found.await? else {
            return Ok((0, 0));
        };
        self.read_merge_pages(sync, &pages).await?;
        Ok((sum + 1, pages.len()))
    }

    /// Finds the pages whose entries are around a random place, and the bytes of
    /// these entries. `None` if there are no entries. The last try has stopped
    /// for `leaf`. If that is a leaf, this one takes it, because another random
    /// one could be missing again.
    fn contract_step(
        &self,
        mtr: &mut IbufMtr<'_>,
        leaf: Option<PageId>,
    ) -> Result<Option<(Vec<PageId>, usize)>, Stop> {
        let _g = self.mutex.lock();
        if self.data.lock().empty {
            return Ok(None);
        }
        let limit = self.merge_limit();
        if let Some(leaf) = leaf {
            mtr.try_lock_index(&self.index, false)?;
            mtr.try_latch(leaf, PageLatch::S)?;
            let p = frame(mtr, leaf)?;
            let page_type = FilHeader::of(p).page_type.get();
            if page_type == FilPageType::Index as u16
                && page_get_index_id(p) == self.index.id
                && page_get_level(p) == 0
                && page_get_n_recs(p) != 0
            {
                let rec = page_cur_open_on_rnd_user_rec(p)?;
                return Ok(Some(ibuf_get_merge_page_nos(
                    true, p, rec, limit,
                )?));
            }
        }
        let mut pcur = BtrPcur::new(&self.index);
        pcur.try_open_at_rnd_pos(mtr, &self.index, BTR_SEARCH_LEAF)?;
        let p = frame(mtr, pcur.page())?;
        if page_get_n_recs(p) == 0 {
            // The tree is empty (the last record went with an optimistic
            // delete, which does not update `empty`; without this the shutdown
            // merge would loop for ever).
            self.data.lock().empty = true;
            return Ok(None);
        }
        Ok(Some(ibuf_get_merge_page_nos(true, p, pcur.rec(), limit)?))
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

    fn try_insert(
        &self,
        index: &IndexDef,
        entry: &DTuple,
        page: PageId,
        trx_id: TrxId,
        cannot_grow: bool,
        frames: FreeFrames<'_>,
    ) -> Result<bool, Stop> {
        Ibuf::try_insert(self, index, entry, page, trx_id, cannot_grow, frames)
    }

    fn free_excess_pages(
        self: Arc<Self>,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        Box::pin(async move {
            let r = Ibuf::free_excess_pages(&self).await;
            self.has_freed_excess.store(true, Ordering::Release);
            r
        })
    }

    fn has_excess(&self) -> bool {
        self.data.lock().too_much_free()
            && !self.has_freed_excess.swap(false, Ordering::AcqRel)
    }

    fn bitmap_of(&self, page: PageId) -> Option<PageId> {
        let zip_size = self.space_zip_size(page.space_id);
        let has_none = self.force_recovery()
            >= crate::ibuf::ibuf0merge::RECOVERY_NO_IBUF_MERGE
            || trx_sys_hdr_page(page.space_id, page.page_no)
            || ibuf_page_never_buffered(page.space_id, zip_size, page.page_no);
        (!has_none).then(|| ibuf_bitmap_page_id(zip_size, page))
    }

    fn page_created(
        self: Arc<Self>,
        page: PageId,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        Box::pin(async move {
            if self.bitmap_of(page).is_none() {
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

/// The bitmap page that describes `page`.
fn bitmap_of(io: &IbufMtr<'_>, page: PageId) -> Result<PageId, DbErr> {
    Ok(ibuf_bitmap_page_id(io.space_zip_size(page.space_id)?, page))
}

/// Notes that the insert buffer has entries for `page`, whose bitmap page `bm`
/// has latched.
fn set_buffered(bm: &mut IbufMtr<'_>, page: PageId) -> Result<(), DbErr> {
    let bit = IBUF_BITMAP_BUFFERED;
    if ibuf_bitmap_get_bits_held(bm, page, bit)? == Some(0) {
        ibuf_bitmap_set_bits_held(bm, page, bit, 1)?;
    }
    Ok(())
}

/// `page_update_max_trx_id` on an ibuf tree page.
fn update_max_trx_id<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    trx_id: TrxId,
) -> Result<(), DbErr> {
    frame_mut(io, page)?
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
/// and if necessary on the pages beside it. `UNIV_PAGE_SIZE` if the entries may
/// extend past these. The left one is against the order of latches, which
/// does no harm because nobody waits for it here.
pub fn ibuf_get_volume_buffered(
    mtr: &mut IbufMtr<'_>,
    pcur: &BtrPcur,
    page: PageId,
) -> Result<usize, Stop> {
    use crate::innodb::innodb0types::UNIV_PAGE_SIZE;
    let mut volume = 0;
    let cur_page = pcur.page();
    let p = frame(mtr, cur_page)?.to_vec();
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
            mtr.try_latch(prev, PageLatch::S)?;
            let pp = frame(mtr, prev)?.to_vec();
            if btr_page_get_next(&pp) != cur_page.page_no {
                return Err(DbErr::Corruption.into());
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
    mtr.try_latch(next, PageLatch::S)?;
    let np = frame(mtr, next)?.to_vec();
    if btr_page_get_prev(&np) != cur_page.page_no {
        return Err(DbErr::Corruption.into());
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
pub(crate) async fn read_seg_used(io: &mut IbufMtr<'_>) -> Result<u32, DbErr> {
    use crate::fut::fut0fut::waiting;
    let n = waiting(io, |io| {
        fsp_lock_space(io, IBUF_SPACE_ID)?;
        fseg_n_reserved_pages(io, IBUF_SPACE_ID, seg_header())
    });
    Ok(n.await?.1)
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
