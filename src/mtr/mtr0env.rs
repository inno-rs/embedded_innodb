//! Page environments: where the transaction, row and dictionary layers get
//! their mini-transactions.
//!
//! The page-access traits ([`FilePages`], [`FspIo`], [`BtrIo`]) are not
//! dyn-compatible, so state shared between tasks (the transaction system,
//! the row layer) holds a [`PageEnv`]: the buffer pool with the redo log
//! and an [`MtrEnv`] ([`PageEnv::Pool`]), or in-memory pages for tests and
//! image building ([`PageEnv::Mem`]). [`PageEnv::mtr`] starts a
//! mini-transaction ([`EnvMtr`]) that reserves room in the log
//! (`log_free_check`); every modification goes through it and is
//! redo-logged.
//!
//! With the pool, mini-transactions of different tasks run concurrently
//! and are isolated by page latches, as in 1.0.6. The in-memory variant
//! serializes them: one [`EnvMtr`] at a time holds the pages (a Tokio
//! mutex, so a waiting task parks). An operation that needs a second
//! mini-transaction while it holds one (the row layer writes undo records
//! while it holds B-tree pages) uses a second environment: the B-tree
//! and the undo pages are never behind one lock.

use std::sync::Arc;

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    btr::btr0io::{BtrIo, MemBtr},
    buf::pool::{BufPool, meta::ModifyClock},
    fsp::fsp0io::{FspIo, MemSpaces, SysAutoExtend},
    fut::fut0fut::{FilePages, PageLatch},
    innodb::innodb0types::{DbErr, Lsn, PageId, PageNo, SpaceId},
    lock::lock0lock::LockSys,
    log::{
        log0recv::MlogRecord,
        log0room::{LOG_ROOM_PER_TASK, LogRoom},
    },
    mtr::{
        mtr0mtr::{
            LogSink, Mtr, MtrEnv, MtrLogSink, MtrPage, max_log_of_values,
        },
        mtr0types::MtrLogMode,
    },
    rem::rem0types::IndexDef,
};

/// The buffer pool, the log and the mini-transaction environment of an
/// engine.
pub struct PoolStack {
    /// The buffer pool.
    pub pool: BufPool,
    /// The redo log (or an LSN counter).
    pub log: LogSink,
    /// File spaces, extent reservations, index latches, lock system.
    pub env: MtrEnv,
}

impl PoolStack {
    /// A stack.
    pub fn new(pool: BufPool, log: LogSink, env: MtrEnv) -> Self {
        PoolStack { pool, log, env }
    }

    /// `mtr_start()` on this stack, and `log_free_check()` with the first
    /// latch ([`Mtr::with_room`]).
    pub async fn mtr(&self) -> Result<Mtr<'_, BufPool, LogSink>, DbErr> {
        Ok(Mtr::with_env(&self.pool, &self.log, &self.env).with_room())
    }

    /// `log_free_check()`: room in the log for mini-transactions that don't
    /// reserve their own.
    pub async fn room(&self) -> Result<LogRoom, DbErr> {
        self.log.log_room(&self.pool, LOG_ROOM_PER_TASK).await
    }
}

/// A source of mini-transactions shared between tasks (module docs).
#[derive(Clone)]
pub enum PageEnv {
    /// In-memory pages (tests, building images).
    Mem(Arc<tokio::sync::Mutex<MemBtr>>),
    /// The buffer pool.
    Pool(Arc<PoolStack>),
}

impl From<MemSpaces> for PageEnv {
    fn from(s: MemSpaces) -> Self {
        PageEnv::mem(MemBtr::with_spaces(s))
    }
}

impl From<MemBtr> for PageEnv {
    fn from(b: MemBtr) -> Self {
        PageEnv::mem(b)
    }
}

impl From<Arc<tokio::sync::Mutex<MemBtr>>> for PageEnv {
    fn from(m: Arc<tokio::sync::Mutex<MemBtr>>) -> Self {
        PageEnv::Mem(m)
    }
}

impl From<Arc<PoolStack>> for PageEnv {
    fn from(s: Arc<PoolStack>) -> Self {
        PageEnv::Pool(s)
    }
}

impl std::fmt::Debug for PageEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PageEnv::Mem(_) => f.write_str("PageEnv::Mem"),
            PageEnv::Pool(_) => f.write_str("PageEnv::Pool"),
        }
    }
}

/// See [`PageEnv::stop_on_panic`].
pub(crate) struct StopOnPanic<'a>(&'a PageEnv, &'static str);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let PageEnv::Pool(s) = self.0
        {
            s.env.stop(self.1);
        }
    }
}

impl PageEnv {
    /// In-memory pages.
    pub fn mem(b: MemBtr) -> Self {
        PageEnv::Mem(Arc::new(tokio::sync::Mutex::new(b)))
    }

    /// `log_free_check(); mtr_start()`: a mini-transaction that may modify
    /// pages. It reserves room in the log with its first latch, also when it
    /// is used again after a commit. Must not be called while this task holds
    /// another [`EnvMtr`] of the same in-memory environment.
    pub async fn mtr(&self) -> Result<EnvMtr<'_>, DbErr> {
        Ok(match self {
            PageEnv::Mem(m) => EnvMtr::Mem(m.lock().await),
            PageEnv::Pool(s) => EnvMtr::Pool(s.mtr().await?),
        })
    }

    /// `mtr_start()`: a mini-transaction that only reads, and reads no leaves
    /// that the insert buffer can have entries for ([`Self::read_of`]). It
    /// reserves no room in the log, so it goes on while the log is full.
    /// 1.0.6 doesn't call `log_free_check` for reads either. The task may hold
    /// latches of another one.
    pub async fn read(&self) -> Result<EnvMtr<'_>, DbErr> {
        #[cfg(test)]
        if is_planted(Plant::ReadsTakeRoom) {
            return self.mtr().await;
        }
        Ok(match self {
            PageEnv::Mem(m) => EnvMtr::Mem(m.lock().await),
            PageEnv::Pool(s) => EnvMtr::Pool(
                Mtr::with_env(&s.pool, &s.log, &s.env).read_only(),
            ),
        })
    }

    /// [`Self::read`] for a search in `index`, and for the rows that its
    /// entries belong to.
    ///
    /// A leaf of a secondary index that isn't unique can have entries in the
    /// insert buffer. They are merged when the page is read, and that writes
    /// log. The reader has the page above or the last leaf latched then, so it
    /// can't wait for room: whoever has room may wait for that latch, with the
    /// page latched that the next checkpoint needs. So such a read reserves its
    /// room before its first latch. 1.0.6 doesn't, and relies on its margin.
    pub async fn read_of(
        &self,
        index: &IndexDef,
    ) -> Result<EnvMtr<'_>, DbErr> {
        if index.is_clust() || index.is_unique() {
            return self.read().await;
        }
        Ok(match self {
            PageEnv::Mem(m) => EnvMtr::Mem(m.lock().await),
            PageEnv::Pool(s) => EnvMtr::Pool(s.mtr().await?.read_only()),
        })
    }

    /// `log_free_check`: for a task that locks a rollback segment before it
    /// starts its mini-transaction with [`PageEnv::mtr_nested`]. Whoever has
    /// the segment must not wait for log space: a writer may wait for the
    /// segment with the page latched that the checkpoint needs. The caller
    /// keeps the room until the mini-transaction is committed.
    pub async fn room(&self) -> Result<LogRoom, DbErr> {
        match self {
            PageEnv::Mem(_) => Ok(LogRoom::unlimited()),
            PageEnv::Pool(s) => s.room().await,
        }
    }

    /// The most log that the large values of one row may need
    /// ([`max_log_of_values`]).
    pub fn max_log_of_values(&self) -> u64 {
        match self {
            PageEnv::Mem(_) => u64::MAX,
            PageEnv::Pool(s) => max_log_of_values(&s.log),
        }
    }

    /// `mtr_start` without `log_free_check`: for a mini-transaction that
    /// this task opens while it holds page latches of another one (the
    /// undo record written in the middle of a B-tree modification,
    /// `trx_undo_report_row_operation`). 1.0.6 runs `log_free_check` only before an operation
    /// latches anything: a preflush could wait for a page this task holds.
    pub async fn mtr_nested(&self) -> Result<EnvMtr<'_>, DbErr> {
        Ok(match self {
            PageEnv::Mem(m) => EnvMtr::Mem(m.lock().await),
            PageEnv::Pool(s) => {
                EnvMtr::Pool(Mtr::with_env(&s.pool, &s.log, &s.env))
            }
        })
    }

    /// [`Self::mtr_nested`] without waiting. In-memory pages have none.
    pub(crate) fn try_mtr_nested(&self) -> Option<Mtr<'_, BufPool, LogSink>> {
        match self {
            PageEnv::Mem(_) => None,
            PageEnv::Pool(s) => Some(Mtr::with_env(&s.pool, &s.log, &s.env)),
        }
    }

    /// Ends the use of the database until the next start ([`MtrEnv::stop`]) if
    /// the caller panics before it has dropped the result.
    pub(crate) fn stop_on_panic(&self, why: &'static str) -> StopOnPanic<'_> {
        StopOnPanic(self, why)
    }

    /// The in-memory pages, if this is [`PageEnv::Mem`] (tests).
    /// Make every mini-transaction committed so far durable (the log
    /// write and flush of a transaction commit). The in-memory pages have
    /// no log.
    pub async fn flush_log(&self) -> Result<(), DbErr> {
        match self {
            PageEnv::Mem(_) => Ok(()),
            PageEnv::Pool(s) => s.log.flush_to_end().await,
        }
    }

    /// The log write of a transaction commit or prepare with
    /// `flush_log_at_trx_commit` 0, 1 or 2 (see [`LogSink::commit_write`]).
    /// The in-memory pages have no log.
    pub async fn commit_log_write(
        &self,
        flush_log_at_trx_commit: u64,
    ) -> Result<(), DbErr> {
        match self {
            PageEnv::Mem(_) => Ok(()),
            PageEnv::Pool(s) => {
                s.log.commit_write(flush_log_at_trx_commit).await
            }
        }
    }

    /// The end LSN of the last mini-transaction (see
    /// [`LogSink::current_lsn`]); `None` for in-memory pages.
    pub fn current_lsn(&self) -> Option<Lsn> {
        match self {
            PageEnv::Mem(_) => None,
            PageEnv::Pool(s) => Some(s.log.current_lsn()),
        }
    }

    /// Whether `other` is the same page environment (the same pool, or
    /// the same in-memory pages).
    pub fn same_as(&self, other: &PageEnv) -> bool {
        match (self, other) {
            (PageEnv::Mem(a), PageEnv::Mem(b)) => Arc::ptr_eq(a, b),
            (PageEnv::Pool(a), PageEnv::Pool(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub fn mem_pages(&self) -> Option<&Arc<tokio::sync::Mutex<MemBtr>>> {
        match self {
            PageEnv::Mem(m) => Some(m),
            PageEnv::Pool(_) => None,
        }
    }

    /// The pool stack, if this is [`PageEnv::Pool`].
    pub fn pool_stack(&self) -> Option<&Arc<PoolStack>> {
        match self {
            PageEnv::Mem(_) => None,
            PageEnv::Pool(s) => Some(s),
        }
    }
}

/// A mini-transaction of a [`PageEnv`]. Dropping it without
/// [`FilePages::commit`] commits an in-memory one; a buffer-pool one must
/// be committed if it modified pages (debug assertion).
pub enum EnvMtr<'a> {
    /// In-memory pages, held for the duration of the mini-transaction.
    Mem(tokio::sync::MutexGuard<'a, MemBtr>),
    /// A buffer-pool mini-transaction.
    Pool(Mtr<'a, BufPool, LogSink>),
}

impl EnvMtr<'_> {
    /// `mtr_commit` ([`FilePages::commit`]); the mini-transaction can be
    /// used again afterwards.
    pub async fn commit(&mut self) -> Result<(), DbErr> {
        FilePages::commit(self).await
    }

    /// Like [`commit_after`](FilePages::commit_after) but returns the
    /// buffer-pool mini-transaction's `(start, end)` commit LSN (`None` for an
    /// in-memory one, which writes no log). Lets a transaction's commit be
    /// associated with an LSN.
    pub async fn commit_after_lsn<T>(
        &mut self,
        r: &Result<T, DbErr>,
    ) -> Result<Option<(Lsn, Lsn)>, DbErr> {
        self.stop_after(r);
        match self {
            EnvMtr::Mem(g) => {
                FilePages::commit(&mut **g).await?;
                Ok(None)
            }
            EnvMtr::Pool(m) => Mtr::commit(m).await,
        }
    }
}

impl Drop for EnvMtr<'_> {
    fn drop(&mut self) {
        if let EnvMtr::Mem(m) = self {
            m.commit_sync();
        }
    }
}

macro_rules! each {
    ($self:expr, $m:ident => $e:expr) => {
        match $self {
            EnvMtr::Mem(g) => {
                let $m = &mut **g;
                $e
            }
            EnvMtr::Pool($m) => $e,
        }
    };
}

macro_rules! each_ref {
    ($self:expr, $m:ident => $e:expr) => {
        match $self {
            EnvMtr::Mem(g) => {
                let $m = &**g;
                $e
            }
            EnvMtr::Pool($m) => $e,
        }
    };
}

impl FilePages for EnvMtr<'_> {
    async fn latch_page(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), DbErr> {
        each!(self, m => FilePages::latch_page(m, page, latch).await)
    }

    fn page_latch(&self, page: PageId) -> Option<PageLatch> {
        each_ref!(self, m => FilePages::page_latch(m, page))
    }

    fn release_page(&mut self, page: PageId) {
        each!(self, m => FilePages::release_page(m, page))
    }

    async fn page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr> {
        match self {
            EnvMtr::Mem(g) => FilePages::page(&mut **g, space, page_no).await,
            // Nearly always it is latched already: then there is nothing to
            // wait for, and no future to make.
            EnvMtr::Pool(m) => {
                match m.slot_of(PageId { space_id: space, page_no }) {
                    Some(s) => Ok(m.bytes(s)),
                    None => FilePages::page(m, space, page_no).await,
                }
            }
        }
    }

    async fn page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        each!(self, m => FilePages::page_mut(m, space, page_no).await)
    }

    async fn commit(&mut self) -> Result<(), DbErr> {
        each!(self, m => FilePages::commit(m).await)
    }

    fn change_failed(&self, e: &DbErr) {
        each_ref!(self, m => FilePages::change_failed(m, e))
    }

    fn log_record(&mut self, rec: MlogRecord) {
        each!(self, m => FilePages::log_record(m, rec))
    }

    fn set_log_mode(&mut self, mode: MtrLogMode) -> MtrLogMode {
        each!(self, m => FilePages::set_log_mode(m, mode))
    }

    fn space_zip_size(&self, space: SpaceId) -> Result<usize, DbErr> {
        each_ref!(self, m => FilePages::space_zip_size(m, space))
    }
}

impl FspIo for EnvMtr<'_> {
    async fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        each!(self, m => FspIo::page_create(m, space, page_no).await)
    }

    async fn space_size(&mut self, space: SpaceId) -> Result<u32, DbErr> {
        each!(self, m => FspIo::space_size(m, space).await)
    }

    async fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> Result<(bool, u32), DbErr> {
        each!(self, m => FspIo::extend_space(m, space, size_after_extend).await)
    }

    fn reserve_free_extents(
        &mut self,
        space: SpaceId,
        n_free_now: u32,
        n_to_reserve: u32,
    ) -> bool {
        each!(self, m => FspIo::reserve_free_extents(m, space, n_free_now, n_to_reserve))
    }

    fn release_free_extents(&mut self, space: SpaceId, n_reserved: u32) {
        each!(self, m => FspIo::release_free_extents(m, space, n_reserved))
    }

    fn sys_autoextend(&self) -> Option<SysAutoExtend> {
        each_ref!(self, m => FspIo::sys_autoextend(m, ))
    }

    async fn ibuf_free_excess_pages(&mut self) -> Result<(), DbErr> {
        each!(self, m => FspIo::ibuf_free_excess_pages(m).await)
    }

    async fn note_buffered_pages(
        &mut self,
        space: SpaceId,
        hint: PageNo,
    ) -> Result<bool, DbErr> {
        each!(self, m => FspIo::note_buffered_pages(m, space, hint).await)
    }

    fn has_changes(&self) -> bool {
        each_ref!(self, m => FspIo::has_changes(m, ))
    }
}

impl BtrIo for EnvMtr<'_> {
    async fn lock_index(
        &mut self,
        index: &IndexDef,
        exclusive: bool,
    ) -> Result<(), DbErr> {
        each!(self, m => BtrIo::lock_index(m, index, exclusive).await)
    }

    fn release_index(&mut self, root: PageId) {
        each!(self, m => BtrIo::release_index(m, root))
    }

    fn index_latch(&self, root: PageId) -> Option<bool> {
        each_ref!(self, m => BtrIo::index_latch(m, root))
    }

    fn savepoint(&self) -> usize {
        each_ref!(self, m => BtrIo::savepoint(m))
    }

    async fn commit_to_savepoint(
        &mut self,
        savepoint: usize,
    ) -> Result<(), DbErr> {
        each!(self, m => BtrIo::commit_to_savepoint(m, savepoint).await)
    }

    fn need_room_for_values(&mut self, bytes: u64) {
        each!(self, m => BtrIo::need_room_for_values(m, bytes))
    }

    fn max_log_of_values(&self) -> u64 {
        each_ref!(self, m => BtrIo::max_log_of_values(m))
    }

    fn try_latch_page(&mut self, page: PageId, latch: PageLatch) -> bool {
        each!(self, m => BtrIo::try_latch_page(m, page, latch))
    }

    fn modify_clock(&self, page: PageId) -> ModifyClock {
        each_ref!(self, m => BtrIo::modify_clock(m, page))
    }

    fn access_time(&self, page: PageId) -> u32 {
        each_ref!(self, m => BtrIo::access_time(m, page))
    }

    fn set_for_rows(&mut self, for_rows: bool) {
        each!(self, m => BtrIo::set_for_rows(m, for_rows))
    }

    fn modify_clock_inc(&mut self, page: PageId) {
        each!(self, m => BtrIo::modify_clock_inc(m, page))
    }

    fn lock_sys(&self) -> Option<LockSys> {
        each_ref!(self, m => BtrIo::lock_sys(m))
    }

    fn page_zip(
        &self,
        page: PageId,
    ) -> Result<(&[u8], Option<&crate::page::page0zip::PageZipDes>), DbErr>
    {
        each_ref!(self, m => BtrIo::page_zip(m, page))
    }

    fn held_mut(&mut self, page: PageId) -> Result<MtrPage<'_>, DbErr> {
        each!(self, m => BtrIo::held_mut(m, page))
    }

    fn ibuf_hooks(&self) -> Option<Arc<dyn crate::ibuf::IbufHooks>> {
        each_ref!(self, m => BtrIo::ibuf_hooks(m))
    }

    fn page_resident(&self, page: PageId) -> bool {
        each_ref!(self, m => BtrIo::page_resident(m, page))
    }

    async fn ibuf_set_free_bits_separately(
        &mut self,
        page: PageId,
        val: u8,
    ) -> Result<(), DbErr> {
        each!(self, m => BtrIo::ibuf_set_free_bits_separately(m, page, val).await)
    }
}
