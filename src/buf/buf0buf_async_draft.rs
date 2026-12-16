//! WIP DRAFT (not in the module tree, not compiled): async buffer pool with
//! a page hash, owned tokio RwLock frame latches and RAII guards. Kept for
//! reference while the vmcache-based design is worked out.
//!
//! # Guard API
//!
//! * `PageFix` — a buffer-fix (pin). Dropping it unfixes.
//! * `PageReadGuard` — fix + shared latch; `frame()` gives `&[u8]`.
//! * `PageWriteGuard` — fix + exclusive latch; `frame_mut()`, and
//!   `mark_dirty(start, end)` (ref: `buf_flush_note_modification`).
//! All guards are `Send + 'static` and release in `Drop`: latch, then fix.
//!
//! # Locks
//! Sync (parking_lot), never across `.await`, order:
//! 1. `Shared::state` (page hash, free list, LRU)
//! 2. `Block::meta` (page id, state, io_write, LSNs)
//! 3. `Shared::flush_list` (BTreeSet<(oldest_lsn, block)>)
//! Async: per-block frame latch (never awaited under a sync lock; flusher
//! only try-locks), and the doublewrite mutex (taken with no latch held).
//! Fix count is atomic, incremented from zero only under `state`; eviction
//! checks it under `state`.
//!
//! # Read-in (io-fix)
//! Miss: under `state` allocate a block, publish it as `ReadPending`, fix
//! it, `try_write_owned` its latch; release `state`; await the read into an
//! owned Vec; verify; copy into the frame; set `FilePage`. Concurrent
//! getters fix the block and wait on the latch (single load), then
//! re-validate and retry if the read failed.
//!
//! # Cancellation
//! Dropped getter -> guards' Drop. Dropped read-in (`ReadIn`) -> unpublish,
//! mark `Removed`, block reclaimed at last unfix. Frame copied only after
//! the read completed (no torn frame). Dropped flush -> `WriteClaim` clears
//! io_write; pages stay dirty.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use tokio::sync::{Notify, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tracing::{error, warn};

use crate::{
    buf::{
        buf0checksum::buf_flush_init_for_writing, buf0dblwr::DoubleWrite, buf0lru::Lru,
        buf0rea::read_page_verified,
        buf0types::{BufPoolStats, GetMode, LatchMode},
    },
    fil::fil0fil::Fil,
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId, UNIV_PAGE_SIZE},
};

pub type BlockId = u32;
pub type FrameBuf = Box<[u8; UNIV_PAGE_SIZE]>;
pub const BUF_FLUSH_LRU_BATCH: usize = 16;

/// WAL rule hook: log durable up to `lsn` before writing a page.
pub trait WalFlush: Send + Sync + fmt::Debug {
    fn flush_up_to(&self, lsn: Lsn) -> Pin<Box<dyn Future<Output = Result<(), DbErr>> + Send + '_>>;
}

#[derive(Debug, Clone)]
pub struct BufPoolConfig {
    pub n_pages: usize,
    pub use_checksums: bool,
    pub doublewrite: bool,
    pub alloc_wait: Duration,
    pub wal: Arc<dyn WalFlush>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockState { Free, ReadPending, FilePage, Memory, Removed }

struct BlockMeta {
    page_id: PageId,
    state: BlockState,
    io_write: bool,
    oldest_modification: Lsn,
    newest_modification: Lsn,
}

struct Block {
    latch: Arc<RwLock<FrameBuf>>,
    /// Stable heap address of the frame for legacy raw `Page` views.
    frame_addr: usize,
    fix: AtomicU32,
    reclaim: AtomicBool,
    meta: Mutex<BlockMeta>,
}

struct PoolState {
    page_hash: HashMap<PageId, BlockId>,
    free: Vec<BlockId>,
    lru: Lru,
}

struct Shared {
    fil: Arc<Fil>,
    cfg: BufPoolConfig,
    blocks: OnceLock<Box<[Block]>>,
    state: Mutex<PoolState>,
    flush_list: Mutex<BTreeSet<(Lsn, BlockId)>>,
    released: Notify,
    dblwr: tokio::sync::Mutex<DoubleWrite>,
    stats: BufPoolStats,
}

#[derive(Clone)]
pub struct BufPool { shared: Arc<Shared> }

pub struct PageFix { shared: Arc<Shared>, id: BlockId, page_id: PageId }
pub struct PageReadGuard { latch: OwnedRwLockReadGuard<FrameBuf>, fix: PageFix }
pub struct PageWriteGuard { latch: OwnedRwLockWriteGuard<FrameBuf>, fix: PageFix }
pub enum PageGuard { Fix(PageFix), Read(PageReadGuard), Write(PageWriteGuard) }

impl Shared {
    fn block(&self, id: BlockId) -> &Block { &self.blocks.get().unwrap()[id as usize] }

    fn unfix(&self, id: BlockId) {
        let b = self.block(id);
        if b.fix.fetch_sub(1, Ordering::AcqRel) == 1 {
            if b.reclaim.load(Ordering::Acquire) {
                let mut st = self.state.lock();
                if b.fix.load(Ordering::Acquire) == 0 && b.reclaim.load(Ordering::Acquire) {
                    let mut m = b.meta.lock();
                    m.state = BlockState::Free;
                    m.oldest_modification = 0;
                    m.newest_modification = 0;
                    b.reclaim.store(false, Ordering::Release);
                    st.free.push(id);
                }
            }
            self.released.notify_waiters();
        }
    }

    fn note_modification(&self, id: BlockId, start: Lsn, end: Lsn) {
        let mut m = self.block(id).meta.lock();
        m.newest_modification = m.newest_modification.max(end);
        if m.oldest_modification == 0 {
            m.oldest_modification = start;
            self.flush_list.lock().insert((start, id));
        }
    }

    /// Free list, else evict a clean, unfixed, not io-fixed LRU-tail page.
    fn alloc_block_locked(&self, st: &mut PoolState) -> Option<BlockId> {
        if let Some(id) = st.free.pop() { return Some(id); }
        let mut victim = None;
        for id in st.lru.iter_from_tail() {
            let b = self.block(id);
            if b.fix.load(Ordering::Acquire) != 0 { continue; }
            let m = b.meta.lock();
            if m.state == BlockState::FilePage && !m.io_write && m.oldest_modification == 0 {
                victim = Some((id, m.page_id));
                break;
            }
        }
        let (id, pid) = victim?;
        st.page_hash.remove(&pid);
        st.lru.remove(id);
        self.block(id).meta.lock().state = BlockState::Free;
        Some(id)
    }
}

enum Step { Hit(PageFix), Miss(PageFix, OwnedRwLockWriteGuard<FrameBuf>), NotInPool, NoFreeBlock }

/// In-flight read; Drop before completion unpublishes the block.
struct ReadIn {
    shared: Arc<Shared>,
    latch: Option<OwnedRwLockWriteGuard<FrameBuf>>,
    fix: Option<PageFix>,
    page_id: PageId,
}

impl ReadIn {
    async fn complete(mut self) -> Result<(OwnedRwLockWriteGuard<FrameBuf>, PageFix), DbErr> {
        let data = read_page_verified(&self.shared.fil, self.page_id, self.shared.cfg.use_checksums).await?;
        let mut latch = self.latch.take().unwrap();
        let fix = self.fix.take().unwrap();
        latch.copy_from_slice(&data); // no await after this point
        self.shared.block(fix.id).meta.lock().state = BlockState::FilePage;
        Ok((latch, fix))
    }
}

impl Drop for ReadIn {
    fn drop(&mut self) {
        let Some(fix) = self.fix.take() else { return };
        {
            let mut st = self.shared.state.lock();
            let b = self.shared.block(fix.id);
            let mut m = b.meta.lock();
            if st.page_hash.get(&self.page_id) == Some(&fix.id) { st.page_hash.remove(&self.page_id); }
            st.lru.remove(fix.id);
            m.state = BlockState::Removed;
            b.reclaim.store(true, Ordering::Release);
        }
        drop(self.latch.take());
        drop(fix);
    }
}

/// Flush claim (fix + io_write); Drop without finish clears io_write.
struct WriteClaim { fix: PageFix, done: bool }

impl Drop for WriteClaim {
    fn drop(&mut self) {
        if !self.done { self.fix.shared.block(self.fix.id).meta.lock().io_write = false; }
    }
}

impl BufPool {
    fn try_lookup(&self, page_id: PageId, if_in_pool: bool, create: bool) -> Step {
        let sh = &self.shared;
        let mut st = sh.state.lock();
        if let Some(&id) = st.page_hash.get(&page_id) {
            sh.block(id).fix.fetch_add(1, Ordering::AcqRel);
            st.lru.touch(id);
            return Step::Hit(PageFix { shared: sh.clone(), id, page_id });
        }
        if if_in_pool { return Step::NotInPool; }
        let Some(id) = sh.alloc_block_locked(&mut st) else { return Step::NoFreeBlock };
        let b = sh.block(id);
        b.fix.store(1, Ordering::Release);
        {
            let mut m = b.meta.lock();
            m.page_id = page_id;
            m.state = if create { BlockState::FilePage } else { BlockState::ReadPending };
        }
        st.page_hash.insert(page_id, id);
        if create { st.lru.insert_young(id) } else { st.lru.insert_old(id) }
        let latch = b.latch.clone().try_write_owned().expect("free block is unlatched");
        Step::Miss(PageFix { shared: sh.clone(), id, page_id }, latch)
    }

    fn validate(&self, id: BlockId, page_id: PageId) -> bool {
        let m = self.shared.block(id).meta.lock();
        m.state == BlockState::FilePage && m.page_id == page_id
    }

    async fn wait_for_free_block(&self, since: Instant) -> Result<(), DbErr> {
        if self.flush_lru_tail(BUF_FLUSH_LRU_BATCH).await? > 0 { return Ok(()); }
        if since.elapsed() > self.shared.cfg.alloc_wait {
            return Err(DbErr::Fail("buffer pool exhausted".into()));
        }
        let _ = tokio::time::timeout(Duration::from_millis(5), self.shared.released.notified()).await;
        Ok(())
    }

    pub async fn get(&self, page_id: PageId, latch: LatchMode, mode: GetMode) -> Result<Option<PageGuard>, DbErr> {
        let mut since = None;
        loop {
            match self.try_lookup(page_id, mode == GetMode::IfInPool, false) {
                Step::NotInPool => return Ok(None),
                Step::NoFreeBlock => self.wait_for_free_block(*since.get_or_insert_with(Instant::now)).await?,
                Step::Hit(fix) => {
                    let b = self.shared.block(fix.id);
                    let id = fix.id;
                    let g = match latch {
                        LatchMode::Fix => { drop(b.latch.clone().read_owned().await); PageGuard::Fix(fix) }
                        LatchMode::Shared => PageGuard::Read(PageReadGuard { latch: b.latch.clone().read_owned().await, fix }),
                        LatchMode::Exclusive => PageGuard::Write(PageWriteGuard { latch: b.latch.clone().write_owned().await, fix }),
                    };
                    if self.validate(id, page_id) { return Ok(Some(g)); }
                    drop(g);
                    tokio::task::yield_now().await;
                }
                Step::Miss(fix, l) => {
                    let (l, fix) = ReadIn { shared: self.shared.clone(), latch: Some(l), fix: Some(fix), page_id }.complete().await?;
                    return Ok(Some(match latch {
                        LatchMode::Fix => { drop(l); PageGuard::Fix(fix) }
                        LatchMode::Shared => PageGuard::Read(PageReadGuard { latch: l.downgrade(), fix }),
                        LatchMode::Exclusive => PageGuard::Write(PageWriteGuard { latch: l, fix }),
                    }));
                }
            }
        }
    }

    /// Claim, stamp under X (try-latch only), WAL, doublewrite, write home,
    /// fsync, mark clean if newest_modification unchanged.
    async fn flush_blocks(&self, ids: Vec<BlockId>) -> Result<usize, DbErr> {
        let sh = &self.shared;
        let mut claims = Vec::new();
        {
            let _st = sh.state.lock();
            for id in ids {
                let b = sh.block(id);
                let mut m = b.meta.lock();
                if m.state == BlockState::FilePage && m.oldest_modification > 0 && !m.io_write {
                    b.fix.fetch_add(1, Ordering::AcqRel);
                    m.io_write = true;
                    claims.push(WriteClaim { fix: PageFix { shared: sh.clone(), id, page_id: m.page_id }, done: false });
                }
            }
        }
        let mut work = Vec::new();
        for c in claims {
            let b = sh.block(c.fix.id);
            let Ok(mut l) = b.latch.clone().try_write_owned() else { continue };
            let newest = b.meta.lock().newest_modification;
            buf_flush_init_for_writing(&mut l, newest, sh.cfg.use_checksums);
            let copy = l.to_vec();
            drop(l);
            work.push((c, newest, copy));
        }
        if work.is_empty() { return Ok(0); }
        let max_lsn = work.iter().map(|w| w.1).max().unwrap_or(0);
        sh.cfg.wal.flush_up_to(max_lsn).await?;
        {
            let dblwr = sh.dblwr.lock().await;
            let pages: Vec<(PageId, &[u8])> = work.iter().map(|(c, _, d)| (c.fix.page_id, d.as_slice())).collect();
            dblwr.write_to_area(&sh.fil, &pages).await?;
            let mut spaces = HashSet::<SpaceId>::new();
            for (c, _, d) in &work {
                sh.fil.write(c.fix.page_id.space_id, c.fix.page_id.page_no, 0, d).await?;
                spaces.insert(c.fix.page_id.space_id);
            }
            for s in spaces { sh.fil.flush(s).await?; }
        }
        let n = work.len();
        for (mut c, newest, _) in work {
            let mut m = sh.block(c.fix.id).meta.lock();
            if m.newest_modification == newest {
                sh.flush_list.lock().remove(&(m.oldest_modification, c.fix.id));
                m.oldest_modification = 0;
            }
            m.io_write = false;
            c.done = true;
        }
        Ok(n)
    }

    pub async fn flush_lru_tail(&self, max: usize) -> Result<usize, DbErr> {
        let ids = {
            let st = self.shared.state.lock();
            st.lru.iter_from_tail().filter(|&id| {
                let b = self.shared.block(id);
                b.fix.load(Ordering::Acquire) == 0 && { let m = b.meta.lock(); m.oldest_modification > 0 && !m.io_write }
            }).take(max).collect()
        };
        self.flush_blocks(ids).await
    }

    pub fn oldest_modification(&self) -> Option<Lsn> {
        self.shared.flush_list.lock().first().map(|&(l, _)| l)
    }
}

impl Drop for PageFix {
    fn drop(&mut self) { self.shared.unfix(self.id); }
}

impl PageWriteGuard {
    pub fn frame_mut(&mut self) -> &mut [u8; UNIV_PAGE_SIZE] { &mut self.latch }
    pub fn mark_dirty(&self, start: Lsn, end: Lsn) { self.fix.shared.note_modification(self.fix.id, start, end); }
}

// Legacy bridge (sketched, partially written): `get_legacy(Request)` took a
// fix via `legacy_block_on`, pushed a second fix into the Mtr (`mtr.hold`),
// and returned an *unlatched* `BufBlock` raw view (frame_addr) that marks
// the page dirty with LSN 1 on drop if requested with X. `block_alloc`
// used `BlockState::Memory` + reclaim-on-unfix.
