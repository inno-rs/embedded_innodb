//! Read-ahead for scans (not in 1.0.6, whose linear way needs the leaves to lie
//! in the file in the order of their keys).
//!
//! A cursor that moves from leaf to leaf in one direction is a scan. When it
//! comes to a leaf that isn't in the pool, a task looks up the leaves behind it
//! in the level above ([`btr_leaves_from`]) and starts to read them. The scan
//! waits neither for the task nor for the parent page, which it couldn't
//! latch while it holds a leaf. It doesn't use the list either, so the list
//! can be wrong.
//!
//! The list grows with the scan. Once half of it is passed, the next task goes
//! on where it ended. A task that has to stop early, because the pool has no
//! room, is followed by the next one sooner. If a task finds all its leaves in the pool, the scan goes
//! on without one until it misses a leaf again.

use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU32, Ordering},
};

#[cfg(test)]
use crate::tests::test0crash::ASKED_FOR;
use crate::{
    btr::{
        btr0btr::{btr_page_get_next, btr_page_get_prev},
        btr0io::BtrIo,
        btr0rea::{btr_leaves_from, btr_n_leaves},
    },
    buf::pool::{BufferPool, ScanPages},
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{DbErr, PageId},
    page::page0key::page_rec_prefix_to_dtuple,
    page::page0page::{
        page_get_infimum_rec, page_get_supremum_rec, page_is_salvaged,
        page_rec_get_next, page_rec_get_prev, page_rec_is_user_rec,
    },
    rem::rem0types::IndexDef,
    row::row0types::RowTable,
    trx::{trx0sys::TrxSys, trx0trx::Trx},
    ut::{ut0probe::probe, ut0sync::Mutex},
};

/// A cursor is a scan when it moves to another leaf after so many moves.
const MOVES_BEFORE: u32 = 2;
/// When a task has stopped early, for example because the pool is full, the scan
/// doesn't ask again before it has moved over so many leaves.
const LEAVES_BEFORE_RETRY: u32 = 4;
/// How many leaves the first task reads ahead. Each one after it reads up to
/// twice as many as the one before.
const FIRST_WINDOW: u32 = 8;

/// The read-ahead of a cursor. It stays when the cursor stores its position.
#[derive(Clone, Debug, Default)]
pub struct ScanAhead {
    up: bool,
    /// How often the cursor has moved to another leaf in this direction. That
    /// is the number of the leaf it is on.
    leaf: u32,
    /// How many leaves the last task has read ahead, or 0 if the scan waits for
    /// a leaf that isn't in the pool.
    window: u32,
    /// The leaf at which the next task starts.
    next: u32,
    /// The same if this one doesn't go through all its leaves, but not before
    /// the last leaf that it reads.
    retry: u32,
    task: Option<Arc<Task>>,
    /// The leaves that this scan reads from the disk are its own, if it has a
    /// budget. That is only for the leaves which the scan goes through in
    /// order, because it never comes back to them. Pages of the table that are
    /// looked up from a secondary index are common.
    pages: Option<Arc<OwnPages>>,
    /// How many leaves the index has, once a task has found out.
    n_leaves: u32,
    /// The leaf that the scan is on wasn't in the pool when it moved there.
    missed: bool,
}

/// The budget of a scan. The transaction of a cursor takes it out when it ends,
/// because in C the cursor can stay open after that.
pub(crate) type OwnPages = Mutex<Option<Arc<ScanPages>>>;

/// What a scan and its last task know of each other.
#[derive(Debug)]
struct Task {
    /// The leaf that the scan is on or moves to.
    scan: AtomicU32,
    /// The last leaf that was read ahead.
    until: AtomicU32,
    /// How many leaves the index has, or 0.
    n_leaves: AtomicU32,
    state: AtomicU8,
}

const RUNS: u8 = 0;
/// It has gone through all its leaves.
const ENDED: u8 = 1;
/// It has found all leaves in the pool.
const ALL_CACHED: u8 = 2;
/// It has stopped early or failed.
const STOPPED: u8 = 3;

impl ScanAhead {
    /// The scan has come to the end of its index.
    pub(crate) fn ends(&mut self) {
        self.pages = None;
    }

    /// The scan is one of `trx`, and has no budget once that has ended.
    pub(crate) fn ends_with(&mut self, trx: &Trx) {
        if let Some(pages) = &self.pages
            // The transaction doesn't know it yet.
            && Arc::weak_count(pages) == 0
            && !trx.add_scan(pages)
        {
            self.ends();
        }
    }

    fn own_pages(&self) -> Option<Arc<ScanPages>> {
        self.pages.as_ref()?.lock().clone()
    }

    /// The cursor, on `page` of index `index` of `table`, is about to move to
    /// the next leaf (`up`) or to the one before.
    pub(crate) async fn leaves<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        sys: &TrxSys,
        table: &Arc<RowTable>,
        index: usize,
        page: PageId,
        up: bool,
    ) {
        if self.up != up {
            *self = Self { up, ..Self::default() };
        }
        let from = self.leaf;
        self.leaf += 1;
        if let Some(t) = &self.task {
            t.scan.store(self.leaf, Ordering::Relaxed);
        }
        if from < MOVES_BEFORE {
            return;
        }
        let mut own = self.own_pages();
        if let Some(own) = &own {
            let Ok(p) = io.page(page.space_id, page.page_no).await else {
                return;
            };
            let to = next_leaf(p, page, up);
            self.missed = own.moves(page, self.missed, to);
        }
        let Some(stack) = sys.io().pool_stack() else { return };
        let limit = stack.pool.read_ahead_limit() as u32;
        if limit == 0 {
            return;
        }
        let mut until = 0;
        if let Some(t) = self.task.as_ref().filter(|_| self.window > 0) {
            let state = t.state.load(Ordering::Acquire);
            until = t.until.load(Ordering::Relaxed);
            self.n_leaves = t.n_leaves.load(Ordering::Relaxed);
            match state {
                RUNS => return,
                ALL_CACHED => (self.window, until) = (0, 0),
                STOPPED if from >= self.retry.max(until) => {}
                _ if from < self.next => return,
                _ => {}
            }
        }
        let Ok(p) = io.page(page.space_id, page.page_no).await else { return };
        let to = next_leaf(p, page, up);
        let window = if self.window == 0 {
            if to.page_no == FILL_NULL || stack.pool.peek(to) {
                return;
            }
            FIRST_WINDOW
        } else {
            self.window * 2
        };
        let Some(key) = key_of(p, &table.indexes[index].def, up) else {
            return;
        };
        if own.is_none()
            && to.page_no != FILL_NULL
            && let Some(new) = stack.pool.begin_scan(self.n_leaves as usize)
        {
            self.missed = new.moves(page, false, to);
            own = Some(Arc::new(new));
            self.pages = Some(Arc::new(Mutex::new(own.clone())));
        }
        // The budget can be smaller than before, because others have come.
        let most = own.as_ref().map_or(limit, |own| own.window() as u32);
        self.window = window.min(most).min(limit);
        self.next = from + (self.window / 2).max(1);
        self.retry = from + LEAVES_BEFORE_RETRY;
        let task = Arc::new(Task {
            scan: AtomicU32::new(self.leaf),
            until: AtomicU32::new(until),
            n_leaves: AtomicU32::new(self.n_leaves),
            state: AtomicU8::new(RUNS),
        });
        self.task = Some(task.clone());
        let request = Request {
            sys: sys.clone(),
            table: table.clone(),
            index,
            key,
            up,
            from,
            window: self.window,
            task,
            pages: own,
        };
        sys.spawn(async move {
            let run = request.run();
            #[cfg(test)]
            let run = ASKED_FOR.scope(false, run);
            // An error is nothing to the scan. If it matters, the scan meets
            // it, too.
            if let Err(e) = run.await {
                tracing::debug!("read-ahead for a scan has ended: {e}");
            }
        });
    }
}

/// The leaf that follows `page`, whose frame is `p`, in the direction of the
/// scan.
fn next_leaf(p: &[u8], page: PageId, up: bool) -> PageId {
    let to = if up { btr_page_get_next(p) } else { btr_page_get_prev(p) };
    PageId { page_no: to, ..page }
}

/// The key next to where the cursor leaves the page `p`. `None`: the page is
/// empty or damaged.
fn key_of(p: &[u8], index: &IndexDef, up: bool) -> Option<DTuple> {
    if page_is_salvaged(p) {
        return None;
    }
    let rec = if up {
        page_rec_get_prev(p, page_get_supremum_rec(p))
    } else {
        page_rec_get_next(p, page_get_infimum_rec(p))
    };
    let rec = rec.ok().filter(|&r| page_rec_is_user_rec(r))?;
    page_rec_prefix_to_dtuple(p, rec, index, index.n_unique_in_tree()).ok()
}

/// The work of one task.
struct Request {
    sys: TrxSys,
    table: Arc<RowTable>,
    index: usize,
    /// A key of the leaf `from`.
    key: DTuple,
    up: bool,
    from: u32,
    window: u32,
    task: Arc<Task>,
    pages: Option<Arc<ScanPages>>,
}

impl Request {
    async fn run(&self) -> Result<(), DbErr> {
        let Some(stack) = self.sys.io().pool_stack() else { return Ok(()) };
        probe!(ScanAheadBegins { from: self.from });
        let index = &self.table.indexes[self.index].def;
        // The scan moves to the first one itself.
        let n = self.window as usize + 1;
        let leaves = {
            let mut io = self.sys.io().read().await?;
            let n_leaves = &self.task.n_leaves;
            if stack.pool.has_budgets()
                && n_leaves.load(Ordering::Relaxed) == 0
            {
                let r = btr_n_leaves(&mut io, index).await;
                io.commit().await?;
                n_leaves.store(r? as u32, Ordering::Relaxed);
            }
            let r = btr_leaves_from(&mut io, index, &self.key, self.up, n);
            let r = r.await;
            io.commit().await?;
            r?
        };
        // Nothing twice, and nothing behind the scan.
        let Task { scan, until, state, .. } = &*self.task;
        let done =
            scan.load(Ordering::Relaxed).max(until.load(Ordering::Relaxed));
        let skip = (done - self.from) as usize;
        let ids: Vec<PageId> = leaves
            .iter()
            .skip(skip)
            .map(|&page_no| PageId { space_id: index.space, page_no })
            .collect();
        let n_ids = ids.len();
        #[cfg(test)]
        let pages = ids.iter().map(|id| id.page_no).collect();
        let r = stack.pool.read_ahead(ids, self.pages.as_deref()).await;
        until.store(done + r.until as u32, Ordering::Relaxed);
        let is_overtaken = skip >= n;
        if r.until == n_ids {
            let all_cached = r.started == 0 && !is_overtaken;
            let end = if all_cached { ALL_CACHED } else { ENDED };
            state.store(end, Ordering::Release);
        }
        probe!(ScanReadsAhead {
            index: index.id,
            from: self.from,
            window: self.window,
            pages,
            until: r.until,
            started: r.started,
        });
        Ok(())
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        let state = &self.task.state;
        let _ = state.compare_exchange(
            RUNS,
            STOPPED,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }
}
