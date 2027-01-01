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
//! room, is followed by the next one sooner. If a task finds all its leaves in
//! the pool, the scan goes on without one until it misses a leaf again.
//!
//! A scan of a secondary index that needs the rows, too, looks up each of them
//! in the table. [`RowsAhead`] reads the leaves for these lookups ahead: a task
//! gets a copy of the leaf of the index, and searches for the keys of the next
//! entries down to the level above the leaves of the table. At the end of the
//! leaf it reads the next one, so the scan finds that in the pool, too.

use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU32, Ordering},
};

#[cfg(test)]
use crate::tests::{
    test0crash::ASKED_FOR,
    test0rules::{Plant, is_planted},
};
use crate::{
    btr::{
        btr0btr::{btr_page_get_next, btr_page_get_prev},
        btr0io::BtrIo,
        btr0rea::{btr_copy_leaf, btr_leaf_of, btr_leaves_from, btr_n_leaves},
    },
    buf::pool::{BufferPool, ScanPages},
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{DbErr, PageId, PageNo},
    mtr::mtr0env::EnvMtr,
    page::page0key::page_rec_prefix_to_dtuple,
    page::page0page::{
        page_get_infimum_rec, page_get_n_recs, page_get_supremum_rec,
        page_is_salvaged, page_rec_get_next, page_rec_get_prev,
        page_rec_is_user_rec,
    },
    rem::rem0types::IndexDef,
    row::{
        row0row::row_build_row_ref,
        row0types::{RecCopy, RowTable},
    },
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

/// The first task for the rows of a scan comes after so many lookups in leaves
/// that weren't in the pool when the scan began.
const FIRST_MISSES: u32 = 4;
/// When its tasks were of no use, the scan waits for twice as many misses as
/// before, but not for more than these.
const MAX_MISSES: u32 = 64;
/// When the tasks have found the leaves of so many rows in the pool, one after
/// the other, the scan goes on without them.
const ROWS_IN_POOL: u32 = 64;
const NEVER: u32 = u32::MAX;

/// The read-ahead of a cursor. It stays when the cursor stores its position.
#[derive(Clone, Debug, Default)]
pub struct ScanAhead {
    up: bool,
    /// How often the cursor has moved to another leaf in this direction. That
    /// is the number of the leaf it is on.
    leaf: u32,
    /// The leaf that it was on before the last move. A move that is tried
    /// again, because it had to wait, counts once.
    left: Option<PageId>,
    /// How many leaves the last task has read ahead, or 0 if the scan waits for
    /// a leaf that isn't in the pool.
    window: u32,
    /// The leaf at which the next task starts.
    next: u32,
    /// The same if this one doesn't go through all its leaves, but not before
    /// the last leaf that it reads.
    retry: u32,
    task: Option<Arc<Task>>,
    /// A task has been started, and hasn't had a chance to run yet, if there is
    /// only one thread. The scan ends its step then, or it would go through all
    /// leaves of the last task before this one begins, and read the next ones
    /// itself.
    asked: bool,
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

/// What a scan and its last task know of each other. [`RowsAhead`] counts rows
/// instead of leaves.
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

impl Task {
    /// Finds out how many leaves `index` has, if nobody knows it yet and the
    /// pool needs it. Only after the reads: the scan would wait longer for them.
    async fn count_leaves(
        &self,
        sys: &TrxSys,
        index: &IndexDef,
    ) -> Result<(), DbErr> {
        let has_budgets =
            sys.io().pool_stack().is_some_and(|s| s.pool.has_budgets());
        if has_budgets && self.n_leaves.load(Ordering::Relaxed) == 0 {
            let n = sys.io().read_step(|io| btr_n_leaves(io, index)).await?;
            self.n_leaves.store(n as u32, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// A task while it runs.
struct Running(Arc<Task>);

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

    /// Whether the scan has to let other tasks run before it goes on.
    pub(crate) fn has_asked(&self) -> bool {
        #[cfg(test)]
        if is_planted(Plant::ScanGoesOnAtOnce) {
            return false;
        }
        self.asked
    }

    /// The other tasks have run.
    pub(crate) fn gave_way(&mut self) {
        self.asked = false;
    }

    fn own_pages(&self) -> Option<Arc<ScanPages>> {
        self.pages.as_ref()?.lock().clone()
    }

    /// The cursor, on `page` of index `index` of `table`, is about to move to
    /// the next leaf (`up`) or to the one before.
    pub(crate) fn leaves<IO: BtrIo + ?Sized>(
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
        if self.left.replace(page) == Some(page) {
            return;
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
            let Ok(p) = io.held(page) else { return };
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
        let Ok(p) = io.held(page) else { return };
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
        self.asked = true;
        let request = Request {
            sys: sys.clone(),
            table: table.clone(),
            index,
            key,
            up,
            from,
            window: self.window,
            task: Running(task),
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
    task: Running,
    pages: Option<Arc<ScanPages>>,
}

impl Request {
    async fn run(&self) -> Result<(), DbErr> {
        let Some(stack) = self.sys.io().pool_stack() else { return Ok(()) };
        probe!(ScanAheadBegins { from: self.from });
        let index = &self.table.indexes[self.index].def;
        // The scan moves to the first one itself.
        let n = self.window as usize + 1;
        let step = |io: &mut EnvMtr<'_>| {
            btr_leaves_from(io, index, &self.key, self.up, n)
        };
        let leaves = self.sys.io().read_step(step).await?;
        // Nothing twice, and nothing behind the scan.
        let Task { scan, until, state, .. } = &*self.task.0;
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
        self.task.0.count_leaves(&self.sys, index).await?;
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

impl Drop for Running {
    fn drop(&mut self) {
        let state = &self.0.state;
        let _ = state.compare_exchange(
            RUNS,
            STOPPED,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }
}

/// The read-ahead of the table for a cursor on a secondary index that looks up
/// the row of each entry. It stays when the cursor stores its position.
#[derive(Clone, Debug, Default)]
pub struct RowsAhead {
    up: bool,
    /// How many rows the cursor has looked up.
    row: u32,
    /// The entry of the last one: its leaf and record. A lookup that is tried
    /// again, because it had to wait, counts once.
    entry: Option<(PageId, usize)>,
    /// The leaf of the table with the last one.
    last: Option<PageId>,
    /// Who uses a leaf for the first time from then on misses it. 0: not set.
    /// [`NEVER`]: the scan has no read-ahead.
    since: u32,
    misses: u32,
    /// How many misses the scan has waited for, or 0 if a task has found
    /// something to read since.
    waited: u32,
    /// For how many rows the last task was, or 0 if the scan waits for misses.
    window: u32,
    /// The leaf of the index that it began on, and its first and last row.
    leaf: Option<PageId>,
    first: u32,
    to: u32,
    /// For how many rows the tasks before it have found the leaves in the pool,
    /// since one of them had something to read.
    in_pool: u32,
    task: Option<Arc<Task>>,
    /// How many leaves the table has, once a task has found out.
    n_leaves: u32,
    is_large: bool,
}

impl RowsAhead {
    /// The cursor is about to look up the row of the entry `rec` on `leaf`, a
    /// leaf of the index. Then it moves to the next entry (`up`) or to the one
    /// before.
    /// Returns the first row for a task if it is time for one:
    /// [`begin`](Self::begin).
    ///
    /// For each row, so it isn't `async`: the future of the search would grow.
    pub(crate) fn next_row(
        &mut self,
        (leaf, rec): (PageId, usize),
        up: bool,
    ) -> Option<u32> {
        // A very long scan begins to count again.
        if self.up != up || self.row > u32::MAX / 2 {
            *self = Self { up, ..Self::default() };
        }
        if self.entry.replace((leaf, rec)) == Some((leaf, rec)) {
            return None;
        }
        self.row += 1;
        if self.window == 0 {
            return None;
        }
        let mut first = self.row + 1;
        if let Some(t) = &self.task {
            t.scan.store(self.row, Ordering::Relaxed);
            let state = t.state.load(Ordering::Acquire);
            let until = t.until.load(Ordering::Relaxed);
            if state == RUNS {
                return None;
            }
            let half = self.first + self.window / 2;
            let is_early = match state {
                STOPPED => self.row < half.max(until),
                // Or there are no more entries. The scan can count more rows
                // than the task, because it also looks up deleted ones that it
                // still sees.
                _ => {
                    self.row < half
                        || until < self.to
                            && (self.row <= until || self.leaf == Some(leaf))
                }
            };
            if is_early {
                return None;
            }
            first = first.max(until + 1);
            if state == ALL_CACHED {
                self.in_pool += until + 1 - self.first;
            } else {
                (self.in_pool, self.waited) = (0, 0);
            }
            if self.in_pool >= ROWS_IN_POOL {
                let waited = self.waited.max(FIRST_MISSES);
                let Self { row, entry, n_leaves, is_large, .. } = *self;
                *self = Self {
                    up,
                    row,
                    entry,
                    waited,
                    n_leaves,
                    is_large,
                    ..Self::default()
                };
                return None;
            }
        }
        Some(first)
    }

    /// Starts a task for the rows from `first` on. The cursor holds the entry
    /// `at` in index `index` of `table`.
    pub(crate) fn begin<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        sys: &TrxSys,
        table: &Arc<RowTable>,
        index: usize,
        (leaf, rec): (PageId, usize),
        first: u32,
    ) {
        let Some(stack) = sys.io().pool_stack() else { return };
        let limit = stack.pool.read_ahead_limit() as u32;
        let Ok(p) = io.held(leaf) else { return };
        if limit == 0 || page_is_salvaged(p) {
            return;
        }
        if let Some(t) = &self.task {
            self.window *= 2;
            self.n_leaves = t.n_leaves.load(Ordering::Relaxed);
        }
        self.is_large = stack.pool.is_large(self.n_leaves as usize);
        self.window = self.window.min(limit);
        self.leaf = Some(leaf);
        (self.first, self.to) = (first, first + self.window - 1);
        let task = Arc::new(Task {
            scan: AtomicU32::new(self.row),
            until: AtomicU32::new(first - 1),
            n_leaves: AtomicU32::new(self.n_leaves),
            state: AtomicU8::new(RUNS),
        });
        self.task = Some(task.clone());
        let request = RowsRequest {
            sys: sys.clone(),
            table: table.clone(),
            index,
            leaf: leaf.page_no,
            // A copy of the page is cheaper than one of each key.
            page: p.to_vec(),
            rec,
            up: self.up,
            row: self.row,
            to: self.to,
            task: Running(task),
        };
        sys.spawn(async move {
            let run = request.run();
            #[cfg(test)]
            let run = ASKED_FOR.scope(false, run);
            // As in `ScanAhead::leaves`.
            if let Err(e) = run.await {
                tracing::debug!("read-ahead for rows has ended: {e}");
            }
        });
    }

    /// Whether the scan leaves the pages of the table where they are on the
    /// list of the pool, because the table is larger.
    pub(crate) fn is_large(&self) -> bool {
        self.is_large
    }

    /// The cursor has found the leaf `page` of the table for a row, and holds
    /// it.
    pub(crate) fn looked_in<IO: BtrIo + ?Sized>(
        &mut self,
        io: &IO,
        sys: &TrxSys,
        page: PageId,
    ) {
        if self.window > 0 || self.since == NEVER {
            return;
        }
        // Most searches end in the first leaf, so they don't ask for the time.
        if self.last.replace(page).is_none_or(|last| last == page) {
            return;
        }
        if self.since == 0 {
            let pool = sys.io().pool_stack().map(|s| &s.pool);
            self.since = pool
                .filter(|p| p.read_ahead_limit() > 0)
                .map_or(NEVER, |p| p.now_ms());
            return;
        }
        if io.access_time(page) < self.since {
            return;
        }
        self.misses += 1;
        if self.misses >= (2 * self.waited).clamp(FIRST_MISSES, MAX_MISSES) {
            self.waited = self.misses;
            self.window = FIRST_WINDOW;
        }
    }
}

/// The work of one task of [`RowsAhead`].
struct RowsRequest {
    sys: TrxSys,
    table: Arc<RowTable>,
    index: usize,
    /// The leaf of the index, a copy of it, and the entry of the row `row` in
    /// it.
    leaf: PageNo,
    page: Vec<u8>,
    rec: usize,
    row: u32,
    up: bool,
    /// The last row to read ahead. The first one is in `task`.
    to: u32,
    task: Running,
}

/// What a [`RowsRequest`] has found in one leaf of the index.
struct Found {
    /// The leaves of the table, each with the first row that needs it.
    leaves: Vec<(PageId, u32)>,
    /// The last row that it has gone through.
    row: u32,
    /// Whether it has come to the end of the leaf of the index.
    is_end: bool,
}

impl RowsRequest {
    async fn run(&self) -> Result<(), DbErr> {
        let Some(stack) = self.sys.io().pool_stack() else { return Ok(()) };
        let index = &self.table.indexes[self.index].def;
        probe!(RowsAheadBegins { index: index.id, row: self.row });
        let Task { until, state, .. } = &*self.task.0;
        #[cfg(test)]
        let first = until.load(Ordering::Relaxed) + 1;
        #[cfg(test)]
        let mut pages = Vec::new();
        let mut started = 0;
        let mut leaf = self.leaf;
        let mut copy;
        let (mut p, mut rec, mut row) = (&self.page[..], self.rec, self.row);
        let mut is_stopped = false;
        // Also leaves without a row that counts have an end this way, and a
        // circle in a damaged index.
        for _ in self.row..self.to {
            let found = self.find(p, rec, row).await?;
            row = found.row;
            let ids: Vec<PageId> = found.leaves.iter().map(|l| l.0).collect();
            #[cfg(test)]
            pages.extend(ids.iter().map(|id| id.page_no));
            let r = stack.pool.read_ahead(ids, None).await;
            started += r.started;
            let stopped_at = found.leaves.get(r.until);
            let last = stopped_at.map_or(row, |l| l.1 - 1);
            until.fetch_max(last, Ordering::Relaxed);
            is_stopped = stopped_at.is_some();
            if is_stopped || !found.is_end {
                break;
            }
            let Some((to, before)) = self.next(leaf, p).await? else { break };
            let step =
                |io: &mut EnvMtr<'_>| btr_copy_leaf(io, index, to, before);
            let next = self.sys.io().read_step(step).await?;
            let Some(next) = next else { break };
            (leaf, copy) = next;
            p = &copy;
            rec = if self.up {
                page_get_infimum_rec(p)
            } else {
                page_get_supremum_rec(p)
            };
        }
        self.task.0.count_leaves(&self.sys, &self.table.clust().def).await?;
        if !is_stopped {
            // It was of no use either if the scan has overtaken it.
            let end = if started == 0 { ALL_CACHED } else { ENDED };
            state.store(end, Ordering::Release);
        }
        probe!(RowsReadAhead {
            index: index.id,
            row: self.row,
            first,
            to: self.to,
            last: until.load(Ordering::Relaxed),
            pages,
            started,
        });
        Ok(())
    }

    /// The leaf of the index that comes after `leaf`, whose frame is `p`, and
    /// what [`btr_copy_leaf`] needs for it.
    ///
    /// The link to the left isn't good enough: in the prefix format, a split
    /// doesn't change it in the page to its right, so it can lead too far by
    /// any number of leaves.
    async fn next(
        &self,
        leaf: PageNo,
        p: &[u8],
    ) -> Result<Option<(PageNo, Option<PageNo>)>, DbErr> {
        if self.up {
            let next = btr_page_get_next(p);
            return Ok((next != FILL_NULL).then_some((next, None)));
        }
        let index = &self.table.indexes[self.index].def;
        let Some(key) = key_of(p, index, false) else { return Ok(None) };
        let step =
            |io: &mut EnvMtr<'_>| btr_leaves_from(io, index, &key, false, 1);
        let leaves = self.sys.io().read_step(step).await?;
        Ok(leaves.first().map(|&to| (to, Some(leaf))))
    }

    /// The leaves for the entries of the page `p` behind `rec`, the one of
    /// `row`.
    async fn find(
        &self,
        p: &[u8],
        mut rec: usize,
        row: u32,
    ) -> Result<Found, DbErr> {
        let table = &*self.table;
        let index = &table.indexes[self.index];
        let clust = &table.clust().def;
        let Task { scan, until, .. } = &*self.task.0;
        let before = until.load(Ordering::Relaxed);
        let mut found = Found { leaves: Vec::new(), row, is_end: false };
        // A damaged page could have a circle.
        for _ in 0..=page_get_n_recs(p) {
            // Without the scan, nobody needs the rows.
            if found.row == self.to || Arc::strong_count(&self.task.0) == 1 {
                break;
            }
            rec = if self.up {
                page_rec_get_next(p, rec)?
            } else {
                page_rec_get_prev(p, rec)?
            };
            if !page_rec_is_user_rec(rec) {
                found.is_end = true;
                break;
            }
            let entry = RecCopy::from_buf(p, rec, &index.def)?;
            if entry.is_deleted() {
                continue;
            }
            found.row += 1;
            if found.row <= before {
                continue;
            }
            if found.row <= scan.load(Ordering::Relaxed) {
                continue;
            }
            let key = row_build_row_ref(table, index, &entry)?;
            let step = |io: &mut EnvMtr<'_>| btr_leaf_of(io, clust, &key);
            let leaf = self.sys.io().read_step(step).await?;
            let Some(page_no) = leaf else { break };
            let id = PageId { space_id: clust.space, page_no };
            if !found.leaves.iter().any(|l| l.0 == id) {
                found.leaves.push((id, found.row));
            }
        }
        Ok(found)
    }
}
