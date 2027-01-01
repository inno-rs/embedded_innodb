//! Searching and fetching rows for the client interface
//! (`row_search_for_client` of `row/row0sel.c`) and the per-cursor
//! state it keeps (`row_prebuilt_t` of `row/row0prebuilt.c`).
//!
//! One call positions the cursor (`CurOp::MoveTo`) or moves it
//! (`Next` / `Prev`) and leaves the row found in the row cache. Locking
//! reads set record locks according to the isolation level (next-key
//! locks, gap locks before a range that is not found, record-only locks
//! on unique matches and at READ COMMITTED); consistent reads build the
//! version of the row the transaction's read view sees. Secondary index
//! records are completed from the clustered index when the cursor needs
//! whole rows or when the secondary record may not be visible. A
//! consistent read with an exact match prefetches up to
//! [`FETCH_CACHE_SIZE`] - 1 rows into the cache.
//!
//! The moves of a scan do so, too, but only from one page. 1.0.6 doesn't,
//! because the position of the cursor is then on the last of these rows, and
//! it needs the current one to update or delete it, and to turn round. Here
//! [`Prebuilt::forget_ahead`] forgets the other rows then, and sets the
//! position to the key of the current one.
//!
//! If the caller drops a search, the cursor stays where it was ([`Search`]).

use std::sync::Arc;

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(test)]
use crate::ut::ut0probe::probe;
use crate::{
    api::RecoveryLevel,
    btr::{
        btr0io::BtrIo,
        btr0pcur::{BtrPcur, PosState, RelPos},
        btr0types::BTR_SEARCH_LEAF,
    },
    data::data0types::{DField, DTuple},
    innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE, UNIV_SQL_NULL},
    lock::{
        lock0lock::LockWait,
        lock0trx::IsolationLevel,
        lock0types::{
            LOCK_GAP, LOCK_ORDINARY, LOCK_REC_NOT_GAP, LockMode, TypeMode,
        },
    },
    mtr::{mtr0env::Waits, mtr0mtr::Mtr, mtr0stop::Stop},
    page::{
        page0cur::{PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE},
        page0page::{
            page_get_max_trx_id, page_rec_get_heap_no, page_rec_get_next,
            page_rec_get_prev, page_rec_is_infimum, page_rec_is_supremum,
            page_rec_is_user_rec,
        },
    },
    read::read0read::ReadView,
    rem::{
        rem0cmp::cmp_data_data,
        rem0rec::{BTR_EXTERN_FIELD_REF_SIZE, RecMemory},
        rem0types::IndexDef,
    },
    row::{
        row0env::RowEnv,
        row0ext::{BtrExtern, ExternRead},
        row0key::{SearchKey, normalized_prtype},
        row0lock::lock_copied_rec,
        row0rea::{RowsAhead, ScanAhead},
        row0row::{
            dtype_get_at_most_n_mbchars, row_build_row_ref,
            row_get_rec_trx_id, row_rec_to_index_entry,
            try_search_index_entry,
        },
        row0trx::{RowTrx, lock_status, trx_handle},
        row0types::{RecCopy, RowIndex, RowTable},
        row0vers::{
            VersionWait, held_user_rec, newest_whole_version,
            try_get_clust_rec,
        },
    },
    trx::{trx0sys::TrxSys, trx0trx::Trx},
};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    btr::btr0io::PageLatch,
    row::row0shuttle_tests,
    tests::{test0shuttle::bug_is_planted, test0shuttle_disk},
};
#[cfg(all(test, innodb_shuttle))]
use shuttle::rand::{Rng, thread_rng};

/// `FETCH_CACHE_SIZE`: rows in the row cache.
pub const FETCH_CACHE_SIZE: usize = 16;
/// How many leaves a search passes over before others get their turn.
pub(crate) const LEAVES_PER_TURN: u32 = 32;
/// The most memory that a row leaves in the row cache for the next one, because
/// a cursor can stay open for long. With the row that a search has replaced,
/// this is at most 34 KB for each cursor. Without it, a row of 1 KB would need
/// two allocations, more than a tenth of the instructions of a scan. For a
/// longer row it is less.
const KEPT_MAX: usize = 2048;

/// `ib_srch_mode_t` (the values are the `PAGE_CUR_*` modes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SrchMode {
    /// `IB_CUR_G`.
    G,
    /// `IB_CUR_GE`.
    Ge,
    /// `IB_CUR_L`.
    L,
    /// `IB_CUR_LE`.
    Le,
}

impl SrchMode {
    /// The `PAGE_CUR_*` mode.
    pub fn page_cur(self) -> usize {
        match self {
            SrchMode::G => PAGE_CUR_G,
            SrchMode::Ge => PAGE_CUR_GE,
            SrchMode::L => PAGE_CUR_L,
            SrchMode::Le => PAGE_CUR_LE,
        }
    }
}

/// `ib_match_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchMode {
    /// `ROW_SEL_DEFAULT`: closest match.
    Default,
    /// `ROW_SEL_EXACT`: the search tuple must equal the record.
    Exact,
    /// `ROW_SEL_EXACT_PREFIX`: the search tuple must be a prefix of it.
    ExactPrefix,
}

/// `ib_cur_op_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurOp {
    /// `ROW_SEL_MOVETO`.
    MoveTo,
    /// `ROW_SEL_NEXT`.
    Next,
    /// `ROW_SEL_PREV`.
    Prev,
}

/// `ib_row_cache_t`: copies of the rows found, read from the front. The rows
/// that the cursor has left stay in their places, only for their memory.
#[derive(Clone, Debug)]
pub struct RowCache {
    ptr: Vec<Option<CachedRow>>,
    first: usize,
    n_cached: usize,
    /// The rows that a move has found so far, from the first place on. They
    /// only count as cached at its end, because the search can still fail.
    n_found: usize,
    /// The size of these rows.
    found_bytes: usize,
    n_size: usize,
    /// The row that the last search has replaced, only for its memory.
    replaced: Option<RecCopy>,
    /// The direction the rows were fetched in.
    pub direction: CurOp,
}

impl RowCache {
    fn new() -> Self {
        RowCache {
            ptr: (0..FETCH_CACHE_SIZE).map(|_| None).collect(),
            first: 0,
            n_cached: 0,
            n_found: 0,
            found_bytes: 0,
            n_size: FETCH_CACHE_SIZE,
            replaced: None,
            direction: CurOp::MoveTo,
        }
    }

    /// `row_sel_row_cache_reset`.
    pub fn reset(&mut self) {
        self.first = 0;
        self.n_cached = 0;
        (self.n_found, self.found_bytes) = (0, 0);
    }

    /// Forgets the rows after the current one.
    pub fn keep_current(&mut self) {
        self.n_cached = self.n_cached.min(1);
    }

    /// Forgets the rows after the current one, and that this one is in the
    /// table: it can be read, but is no position any more.
    pub fn keep_copy_of_current(&mut self) {
        self.keep_current();
        if !self.is_empty()
            && let Some(row) = &mut self.ptr[self.first]
        {
            row.is_only_copy = true;
        }
    }

    /// `row_sel_row_cache_is_empty`.
    pub fn is_empty(&self) -> bool {
        self.n_cached == 0
    }

    /// `row_sel_row_cache_fetch_in_progress`.
    pub fn fetch_in_progress(&self) -> bool {
        self.first > 0 && self.first < self.n_size
    }

    /// `row_sel_row_cache_is_full`.
    pub fn is_full(&self) -> bool {
        self.n_cached == self.n_size - 1
    }

    /// Rows in the cache.
    pub fn n_cached(&self) -> usize {
        self.n_cached
    }

    /// The size of the rows in the cache.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        let rows = self.ptr[self.first..][..self.n_cached].iter();
        rows.flatten().map(|r| r.rec.buf.len()).sum()
    }

    /// The rows that the cursor has left.
    #[cfg(test)]
    pub(crate) fn left(&mut self) -> impl Iterator<Item = &mut RecCopy> {
        let cached = self.first..self.first + self.n_cached;
        let rows = self.ptr.iter_mut().enumerate();
        let left = rows.filter(move |(i, _)| !cached.contains(i));
        left.filter_map(|(_, r)| Some(&mut r.as_mut()?.rec))
    }

    /// `row_sel_row_cache_get`: the current row.
    pub fn get(&self) -> Option<&RecCopy> {
        self.row().map(|r| &r.rec)
    }

    fn row(&self) -> Option<&CachedRow> {
        if self.is_empty() { None } else { self.ptr[self.first].as_ref() }
    }

    /// Takes the current row out.
    fn take(&mut self) -> Option<CachedRow> {
        let row =
            if self.is_empty() { None } else { self.ptr[self.first].take() };
        self.next();
        row
    }

    /// Leaves the current row, whose memory stays.
    fn pass(&mut self) {
        if self.row().is_some_and(|r| r.rec.memory_size() > KEPT_MAX) {
            self.ptr[self.first] = None;
        }
        self.next();
    }

    /// The memory of `rec`, which a search has replaced, is for the next one.
    fn replace(&mut self, rec: RecCopy) {
        self.replaced = Some(rec).filter(|r| r.memory_size() <= KEPT_MAX);
    }

    /// Memory for the next row that a search finds, if there is some.
    fn memory(&mut self) -> RecMemory {
        if !self.is_empty() {
            return RecMemory::default();
        }
        let row = self.ptr[self.n_found].as_mut().map(|r| &mut r.rec);
        let rec = row.or(self.replaced.as_mut());
        rec.map(|r| r.take_memory()).unwrap_or_default()
    }

    /// Puts a record where the next row goes that a move finds. If it isn't
    /// one (`is_row`), only its memory is used.
    fn find(&mut self, rec: RecCopy, is_row: bool) {
        debug_assert!(self.is_empty());
        let size = rec.buf.len();
        self.ptr[self.n_found] = Some(rec.into());
        if is_row {
            self.n_found += 1;
            self.found_bytes += size;
        }
    }

    /// The end of a move: the rows that it has found are the cached ones.
    fn use_found(&mut self) {
        self.n_cached = std::mem::take(&mut self.n_found);
        self.found_bytes = 0;
    }

    /// `row_sel_row_cache_next`: pops the current row.
    pub fn next(&mut self) {
        if !self.is_empty() {
            self.n_cached -= 1;
            self.first += 1;
            if self.is_empty() {
                self.first = 0;
            }
        }
    }

    /// `row_sel_row_cache_add`.
    fn add(&mut self, row: CachedRow) {
        debug_assert_eq!(self.first, 0);
        debug_assert!(!self.is_full());
        self.ptr[self.n_cached] = Some(row);
        self.n_cached += 1;
    }
}

/// A row in a [`RowCache`].
#[derive(Clone, Debug)]
pub(crate) struct CachedRow {
    rec: RecCopy,
    /// Its entry in the index that was searched, if `rec` is the record of the
    /// clustered index.
    entry: Option<RecCopy>,
    /// The row is from before a TRUNCATE. Another one can have its key now.
    is_only_copy: bool,
}

impl CachedRow {
    /// Positions `pcur`, a cursor on the index `def` that was searched, on the
    /// row.
    fn set_position(&self, pcur: &mut BtrPcur, def: &IndexDef) {
        let r = self.entry.as_ref().unwrap_or(&self.rec);
        let r = pcur.set_position_of(&r.buf, r.origin, def);
        debug_assert_eq!(r, Ok(()));
    }
}

impl From<RecCopy> for CachedRow {
    fn from(rec: RecCopy) -> Self {
        CachedRow { rec, entry: None, is_only_copy: false }
    }
}

/// `row_prebuilt_t`: the state of a client cursor on one index.
#[derive(Debug)]
pub struct Prebuilt {
    /// The table.
    pub table: Arc<RowTable>,
    /// The index searched (position in the table's indexes).
    pub index: usize,
    /// The cursor on `index`.
    pub pcur: Box<BtrPcur>,
    /// The cursor on the clustered index (secondary index searches).
    pub clust_pcur: Box<BtrPcur>,
    /// The boxes of the cursors of the last search, for the next one.
    spare: [Option<Box<BtrPcur>>; 2],
    /// The column values to search for (fields of `index`); empty to start
    /// from an end.
    pub search_tuple: Arc<DTuple>,
    /// The buffers of the last [`SearchKey`].
    key_buffers: Vec<DField>,
    /// `LockMode::None` (consistent read), `S` or `X`.
    pub select_lock_type: LockMode,
    /// The next search starts a statement: assign the read view or lock
    /// the table.
    pub sql_stat_start: bool,
    /// Secondary index searches return the clustered index record.
    pub need_to_access_clustered: bool,
    /// The clustered index is on the generated `DB_ROW_ID`.
    pub clust_index_was_generated: bool,
    /// The index can be used by the transaction's read view.
    pub index_usable: bool,
    /// `result`: the comparison of the search tuple with the row found. Not
    /// kept by moves that read rows ahead: only a search by a key returns it.
    pub result: i32,
    /// The rows found.
    pub row_cache: RowCache,
    /// `new_rec_locks`: record locks set by the last search that
    /// READ COMMITTED may release.
    pub new_rec_locks: usize,
    /// How many rows a move may take from a page. Each one takes up to twice
    /// as many as the one before, so that a short scan reads few for nothing.
    max_rows: usize,
    /// Whether the last search has looked for more than one row. `pcur` can be
    /// past the current row then.
    is_ahead: bool,
    /// The row that a move leaves, until it has ended.
    left: Option<CachedRow>,
    /// The read-ahead of `pcur`.
    scan: ScanAhead,
    /// The read-ahead of `clust_pcur`.
    rows: RowsAhead,
    resume: Option<Resume>,
    /// For an old version that the search has to wait for.
    older: VersionWait,
    /// What the search does at the record that is stored, when it comes back
    /// from a wait.
    step: Step,
    /// The page that the search has waited for, and couldn't get. Only with
    /// `force_recovery`, which passes over the record that needs it.
    unreadable: Option<PageId>,
}

impl Prebuilt {
    /// `row_prebuilt_create` for `index` of `table`.
    pub fn new(table: Arc<RowTable>, index: usize) -> Self {
        let pcur = Box::new(BtrPcur::new(&table.indexes[index].def));
        let clust_pcur = Box::new(BtrPcur::new(&table.clust().def));
        let generated = !table.clust().is_unique();
        Prebuilt {
            table,
            index,
            pcur,
            clust_pcur,
            spare: [None, None],
            search_tuple: crate::row::row0types::tuple_of(Vec::new()).into(),
            key_buffers: Vec::new(),
            select_lock_type: LockMode::None,
            sql_stat_start: true,
            need_to_access_clustered: index == 0,
            clust_index_was_generated: generated,
            index_usable: true,
            result: -1,
            row_cache: RowCache::new(),
            new_rec_locks: 0,
            max_rows: 0,
            is_ahead: false,
            left: None,
            scan: ScanAhead::default(),
            rows: RowsAhead::default(),
            resume: None,
            older: VersionWait::default(),
            step: Step::default(),
            unreadable: None,
        }
    }

    /// `row_prebuilt_reset`: the state of [`Self::new`], but the position, the
    /// row and the search tuple stay, and the index has to be found usable
    /// again. The table stays the same one, so nothing counts at it: all
    /// cursors on a table share its counter.
    pub(crate) fn reset(&mut self) {
        self.forget_ahead();
        // All fields, so that a new one can't be forgotten here.
        let Prebuilt {
            table: _,
            index,
            pcur: _,
            clust_pcur: _,
            spare: _,
            search_tuple: _,
            key_buffers: _,
            select_lock_type,
            sql_stat_start,
            need_to_access_clustered,
            clust_index_was_generated: _,
            index_usable,
            result: _,
            row_cache: _,
            new_rec_locks,
            max_rows,
            is_ahead,
            left,
            scan,
            rows,
            resume,
            older,
            step,
            unreadable,
        } = self;
        *select_lock_type = LockMode::None;
        *sql_stat_start = true;
        *need_to_access_clustered = *index == 0;
        *index_usable = false;
        *new_rec_locks = 0;
        *max_rows = 0;
        *is_ahead = false;
        *left = None;
        *scan = ScanAhead::default();
        *rows = RowsAhead::default();
        *resume = None;
        *older = VersionWait::default();
        *step = Step::default();
        *unreadable = None;
    }

    /// The index searched.
    pub fn index(&self) -> &RowIndex {
        &self.table.indexes[self.index]
    }

    /// The row the cursor is on, if any (`row_sel_row_cache_get`).
    pub fn current(&self) -> Option<&RecCopy> {
        self.row_cache.get()
    }

    /// Leaves the current row, to move in `direction`. The rows after it that
    /// have been read already are only used if they are `valid`.
    pub(crate) fn begin_move(&mut self, direction: CurOp, valid: bool) {
        if !valid || direction != self.row_cache.direction {
            self.forget_ahead();
            self.max_rows = 0;
        }
        self.give_key();
        if self.row_cache.n_cached > 1 {
            self.row_cache.pass();
        } else {
            self.left = self.row_cache.take();
            self.grow();
        }
    }

    /// The next visit of a page may take more rows.
    fn grow(&mut self) {
        self.max_rows = (self.max_rows * 2).clamp(1, FETCH_CACHE_SIZE - 1);
    }

    /// Whether a move that reads rows ahead has found all that it may take.
    fn has_enough(&self) -> bool {
        self.row_cache.n_found >= self.max_rows
            || self.row_cache.found_bytes >= UNIV_PAGE_SIZE
    }

    /// Whether a move in `direction` finds its row in the row cache.
    pub(crate) fn has_row_after(&self, direction: CurOp) -> bool {
        self.has_next(direction) && self.row_cache.n_cached > 1
    }

    /// Forgets the rows of the last search, and what its moves have read ahead.
    /// Each search by a key begins with this.
    fn forget_moves(&mut self) {
        self.row_cache.reset();
        (self.max_rows, self.is_ahead) = (0, false);
        self.scan = ScanAhead::default();
        self.rows = RowsAhead::default();
    }

    /// Takes the current row out of the row cache.
    #[cfg(test)]
    pub(crate) fn leave_row(&mut self) -> Option<CachedRow> {
        self.give_key();
        self.row_cache.take()
    }

    /// If the cursor is on the current row, which it is about to leave, its
    /// position may still need the key of the row.
    fn give_key(&mut self) {
        if self.pcur.needs_key()
            && let Some(row) = self.row_cache.row()
        {
            let r = row.entry.as_ref().unwrap_or(&row.rec);
            let def = &self.table.indexes[self.index].def;
            let r = self.pcur.set_key_of(&r.buf, r.origin, def);
            debug_assert_eq!(r, Ok(()));
        }
    }

    /// Forgets the rows that a search has read after the current one, and
    /// positions the cursor on the current one.
    pub(crate) fn forget_ahead(&mut self) {
        if !std::mem::take(&mut self.is_ahead) {
            return;
        }
        self.max_rows = 0;
        self.row_cache.keep_current();
        let def = &self.table.indexes[self.index].def;
        if let Some(row) = self.row_cache.row() {
            row.set_position(&mut self.pcur, def);
        }
    }

    /// The position of the current row in the clustered index, for a change.
    ///
    /// A search without a lock doesn't store it if it was for a whole key of
    /// that index, or went through another one. Then it is the key of the row.
    pub(crate) fn clust_position(&self) -> BtrPcur {
        let is_clust = self.index().is_clust();
        let mut pcur = BtrPcur::clone(if is_clust {
            &self.pcur
        } else {
            &self.clust_pcur
        });
        if !pcur.is_stored()
            && let Some(row) = self.row_cache.row()
            && !row.is_only_copy
            && (is_clust || row.entry.is_some())
        {
            let def = &self.table.clust().def;
            let r = pcur.set_position_of(&row.rec.buf, row.rec.origin, def);
            debug_assert_eq!(r, Ok(()));
        } else if pcur.needs_key()
            && let Some(row) = self.row_cache.row()
        {
            let def = &self.table.clust().def;
            let r = pcur.set_key_of(&row.rec.buf, row.rec.origin, def);
            debug_assert_eq!(r, Ok(()));
        }
        pcur
    }

    /// Whether the row to move to has been read already.
    pub(crate) fn has_next(&self, direction: CurOp) -> bool {
        self.index_usable
            && direction != CurOp::MoveTo
            && direction == self.row_cache.direction
            && !self.row_cache.is_empty()
    }
}

/// A search that runs. If it is dropped before it has ended, the cursor gets
/// back what it had before, but no rows that were read ahead.
struct Search<'a> {
    pb: &'a mut Prebuilt,
    /// What the cursor had before the search.
    row: Option<CachedRow>,
    is_ahead: bool,
    /// `None`: it was on `row`, whose key finds it again.
    pcur: Option<Box<BtrPcur>>,
    search_mode: usize,
    clust_pcur: Option<Box<BtrPcur>>,
}

/// A cursor on `index` that isn't on a row yet, in the box `spare`.
fn new_cursor(spare: Option<Box<BtrPcur>>, index: &IndexDef) -> Box<BtrPcur> {
    match spare {
        Some(mut pcur) => {
            *pcur = BtrPcur::new(index);
            pcur
        }
        None => Box::new(BtrPcur::new(index)),
    }
}

impl<'a> Search<'a> {
    fn begin(pb: &'a mut Prebuilt, direction: CurOp) -> Self {
        let is_new = direction == CurOp::MoveTo;
        let row = if is_new { pb.row_cache.take() } else { pb.left.take() };
        let search_mode = pb.pcur.search_mode;
        let pcur = if is_new {
            let def = &pb.table.indexes[pb.index].def;
            let new = new_cursor(pb.spare[0].take(), def);
            Some(std::mem::replace(&mut pb.pcur, new))
        } else if row.is_none() || pb.pcur.is_salvaged() {
            Some(pb.pcur.clone())
        } else {
            None
        };
        // The clustered index has no use for the other cursor.
        let uses_both = pb.need_to_access_clustered && !pb.index().is_clust();
        let clust_pcur = uses_both.then(|| {
            let new = new_cursor(pb.spare[1].take(), &pb.table.clust().def);
            std::mem::replace(&mut pb.clust_pcur, new)
        });
        let is_ahead = std::mem::take(&mut pb.is_ahead);
        pb.resume = None;
        pb.older = VersionWait::default();
        (pb.step, pb.unreadable) = (Step::default(), None);
        Search { pb, row, is_ahead, pcur, search_mode, clust_pcur }
    }

    fn end(mut self) {
        let pb = &mut *self.pb;
        if let Some(p) = self.clust_pcur.take() {
            if pb.clust_pcur.pos_state == PosState::NotPositioned {
                // The search has not come to a row.
                pb.clust_pcur = p;
            } else {
                pb.spare[1] = Some(p);
            }
        }
        if let Some(p) = self.pcur.take() {
            pb.spare[0] = Some(p);
        }
        if let Some(row) = self.row.take() {
            pb.row_cache.replace(row.rec);
        }
        // It has nothing left that `drop` would have to give back.
        std::mem::forget(self);
    }
}

impl Drop for Search<'_> {
    fn drop(&mut self) {
        let pb = &mut *self.pb;
        pb.resume = None;
        pb.row_cache.reset();
        if let Some(p) = self.pcur.take() {
            pb.pcur = p;
        } else if let Some(row) = &self.row {
            pb.pcur.search_mode = self.search_mode;
            row.set_position(&mut pb.pcur, &pb.table.indexes[pb.index].def);
        }
        pb.is_ahead = self.is_ahead;
        self.row.take().into_iter().for_each(|r| pb.row_cache.add(r));
        if let Some(p) = self.clust_pcur.take() {
            pb.clust_pcur = p;
        }
        pb.forget_ahead();
    }
}

/// The parameters of a search that are kept over lock waits.
#[derive(Clone, Copy, Debug)]
struct Resume {
    mode: usize,
    match_mode: MatchMode,
    direction: CurOp,
    unique_search: bool,
    unique_search_from_clust_index: bool,
    /// If the key isn't there, the cursor gets no position
    /// (`row_sel_try_search_shortcut_for_prebuilt`).
    is_shortcut: bool,
    moves_up: bool,
    set_also_gap_locks: bool,
}

impl Resume {
    /// The direction of the scan, also of one that has just begun.
    fn scans_to(&self) -> CurOp {
        if self.moves_up { CurOp::Next } else { CurOp::Prev }
    }
}

/// `row_sel_restore_position`: restores `pcur`; returns whether the
/// record it is now on is still to be processed, and whether it was
/// restored on the same user record.
pub(crate) fn sel_restore_position<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    pcur: &mut BtrPcur,
    moves_up: bool,
) -> Result<(bool, bool), Stop> {
    let rel = pcur.rel_pos();
    let old = pcur.try_restore_position(io, &index.def, BTR_SEARCH_LEAF)?;
    let Some(old) = old else { return Ok((false, true)) };
    let moved = match rel {
        Some(RelPos::On) if moves_up => pcur.try_move_to_next(io),
        Some(RelPos::On) => Ok(true),
        Some(RelPos::After | RelPos::AfterLastInTree) => {
            if !moves_up && pcur.is_on_user_rec() {
                pcur.try_move_to_prev(io, &index.def)
            } else {
                Ok(true)
            }
        }
        _ if moves_up && pcur.is_on_user_rec() => pcur.try_move_to_next(io),
        _ => Ok(true),
    };
    match moved {
        Ok(_) => Ok((true, false)),
        Err(stop) => {
            // The next try begins with the old position again.
            pcur.store_again(old);
            Err(stop)
        }
    }
}

/// `row_sel_sec_rec_is_for_clust_rec`: could the secondary index record
/// `sec` be an entry of the clustered index record (version) `clust`?
fn sec_rec_is_for_clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    table: &RowTable,
    index: &RowIndex,
    sec: &RecCopy,
    clust: &RecCopy,
) -> Result<bool, Stop> {
    if clust.is_deleted() {
        return Ok(false);
    }
    let sec_values = index.values(sec)?;
    let clust_values = table.clust().values(clust)?;
    for i in 0..index.dict.n_ordering_defined_by_user() {
        let col_no = index.col_no(i);
        let Some(pos) = table.clust_pos(col_no) else {
            return Ok(false);
        };
        let col = &table.dict.cols[col_no];
        let mut c = clust_values.get(pos)?;
        let s = sec_values.get(i)?;
        let prefix = index.prefix_len(i);
        let fetched;
        if prefix > 0
            && let Some(mut d) = c
        {
            if clust.is_ext(pos) {
                let local = d.len() - BTR_EXTERN_FIELD_REF_SIZE;
                if local < prefix {
                    // row_sel_sec_rec_is_for_blob. 1.0.6 cuts the value to
                    // the length of the key, so a key "ab" fits a value
                    // "abc", too.
                    let index = &table.clust().def;
                    fetched = BtrExtern { io, index }.ext_prefix(d, prefix)?;
                    if fetched.is_empty() {
                        // Not written yet, or being freed.
                        return Ok(false);
                    }
                    d = &fetched;
                } else {
                    d = &d[..local];
                }
            }
            let len = dtype_get_at_most_n_mbchars(
                col.prtype,
                col.mbminlen,
                col.mbmaxlen,
                prefix,
                d.len(),
                d,
            );
            c = Some(&d[..len]);
        }
        let prtype = if index.def.is_normalized() {
            normalized_prtype(col.mtype as u16, col.prtype)
        } else {
            col.prtype
        };
        if cmp_data_data(col.mtype as u16, prtype, c, s) != 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `r` of the record `rec`, or `None` if `force_recovery` passes over it
/// because it is damaged, or the page or the undo log that it needs.
/// (`DbErr::Error`: the roll pointer leads out of the tablespace.)
fn unless_damaged<T>(
    r: Result<T, Stop>,
    unreadable: Option<PageId>,
    rt: &RowTrx<'_>,
    index: &RowIndex,
    page: PageId,
    rec: usize,
) -> Result<Option<T>, Stop> {
    let r = match r {
        // The search has waited for it already.
        Err(Stop::Page(id)) if Some(id) == unreadable => {
            Err(DbErr::Corruption.into())
        }
        r => r,
    };
    match r {
        Err(Stop::Failed(e @ (DbErr::Corruption | DbErr::Error)))
            if rt.sys.forces(RecoveryLevel::IgnoreCorrupt) =>
        {
            tracing::warn!(
                index = %index.dict.name, ?page, rec,
                "force_recovery: skipping a damaged record: {e}"
            );
            Ok(None)
        }
        r => r.map(Some),
    }
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// To the record that the cursor is on. `gap_after`: a descending scan
    /// comes to it without having been on the next one before, whose lock would
    /// cover the gap between them.
    RecLoop { gap_after: bool },
    /// To the next record.
    NextRec,
}

impl Default for Step {
    fn default() -> Self {
        Step::RecLoop { gap_after: false }
    }
}

/// What one attempt of [`row_search_for_client`] ends with.
enum Outcome {
    Done(Result<(), DbErr>),
    /// `lock_wait_or_error`: the position is stored.
    Error(DbErr),
    /// It can't go on without waiting, and has to be called again. What it
    /// needs for that is in the [`Prebuilt`].
    Stopped(Stop),
}

fn rec_copy<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    page: PageId,
    rec: usize,
    memory: RecMemory,
) -> Result<RecCopy, DbErr> {
    RecCopy::from_buf_in(io.held(page)?, rec, &index.def, memory)
}

fn tuple_contains_null(t: &DTuple) -> bool {
    t.fields[..t.n_fields].iter().any(|f| f.len == UNIV_SQL_NULL)
}

/// `row_sel_get_clust_rec_with_prebuilt`: the clustered index record of
/// the secondary record `sec` (locked, or the version the read view
/// sees), or `None` if there is none for this search.
#[allow(clippy::too_many_arguments)]
fn get_clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    pb: &mut Prebuilt,
    sec: &RecCopy,
    view: Option<&ReadView>,
    iso: IsolationLevel,
) -> Result<Option<RecCopy>, Stop> {
    let table = rt.table;
    let clust = table.clust();
    let index = &table.indexes[pb.index];
    let r = row_build_row_ref(table, index, sec)?;
    io.set_for_rows(pb.rows.is_large());
    let (pcur, def) = (&mut pb.clust_pcur, &clust.def);
    let found = pcur.try_open(io, def, &r, PAGE_CUR_LE, BTR_SEARCH_LEAF);
    io.set_for_rows(false);
    found?;
    pb.rows.looked_in(io, rt.sys, pb.clust_pcur.page());
    let crec = pb.clust_pcur.rec();
    if !page_rec_is_user_rec(crec)
        || pb.clust_pcur.low_match() < clust.n_unique()
    {
        // Only a delete-marked secondary record may lack its clustered
        // record (rollback removed it while purge was still at work).
        if !sec.is_deleted() || pb.select_lock_type != LockMode::None {
            tracing::error!(
                index = %index.dict.name,
                "clustered index record for a secondary index record not found"
            );
        }
        return Ok(None);
    }
    let page = pb.clust_pcur.page();
    let mut c = rec_copy(io, clust, page, crec, RecMemory::default())?;
    if pb.select_lock_type != LockMode::None {
        let lock = pb.select_lock_type;
        lock_copied_rec(
            io,
            rt,
            clust,
            page,
            crec,
            Some(&c),
            lock,
            LOCK_REC_NOT_GAP,
        )?;
    } else {
        let mut old_vers = false;
        if iso != IsolationLevel::ReadUncommitted {
            let view = view.ok_or(Stop::Failed(DbErr::Error))?;
            if !view.changes_visible(row_get_rec_trx_id(table, &c)?) {
                match pb.older.find(rt.sys, table, &c, view)? {
                    Some(v) => {
                        c = v;
                        old_vers = true;
                    }
                    None => return Ok(None),
                }
            }
        } else {
            match newest_whole_version(rt.sys, table, c)? {
                Some(v) => c = v,
                None => return Ok(None),
            }
        }
        if (old_vers
            || iso == IsolationLevel::ReadUncommitted
            || sec.is_deleted())
            && !sec_rec_is_for_clust_rec(io, table, index, sec, &c)?
        {
            return Ok(None);
        }
    }
    if pb.select_lock_type != LockMode::None {
        pb.clust_pcur.store_here(io, &clust.def)?;
    }
    Ok(Some(c))
}

/// The record of `index` that `rec` is an old copy of, as `view` sees it, or
/// as it is now if there is no view. If no lock protects the row either
/// (`bare`), that is its [`newest_whole_version`]. `None` if there is none. The
/// row stays latched in the current mini-transaction, so that nobody can free
/// the pages of its long columns.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_read_again<IO: BtrIo + ?Sized>(
    io: &mut IO,
    sys: &TrxSys,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
    view: Option<&ReadView>,
    bare: bool,
    older: &mut VersionWait,
) -> Result<Option<RecCopy>, Stop> {
    if view.is_none() && !index.is_clust() {
        // The entry itself: a lock on it doesn't protect the row.
        let (entry, _) = row_rec_to_index_entry(rec, index);
        let mut pcur = BtrPcur::new(&index.def);
        let (def, mode) = (&index.def, BTR_SEARCH_LEAF);
        if !try_search_index_entry(io, def, &entry, mode, &mut pcur)? {
            return Ok(None);
        }
        let now = held_user_rec(io, index, &pcur)?;
        return Ok(now.filter(|r| !r.is_deleted()));
    }
    let found = try_get_clust_rec(io, table, index, rec, BTR_SEARCH_LEAF)?;
    let Some(mut c) = found.0 else { return Ok(None) };
    if let Some(view) = view
        && !view.changes_visible(row_get_rec_trx_id(table, &c)?)
    {
        let old = older.find(sys, table, &c, view)?;
        let Some(old) = old else { return Ok(None) };
        c = old;
    } else if bare {
        let whole = newest_whole_version(sys, table, c)?;
        let Some(whole) = whole else { return Ok(None) };
        c = whole;
    }
    Ok(if index.is_clust() {
        (!c.is_deleted()).then_some(c)
    } else {
        sec_rec_is_for_clust_rec(io, table, index, rec, &c)?
            .then(|| rec.clone())
    })
}

/// `row_unlock_for_client` with the records latched: releases the
/// record locks the search set at READ COMMITTED.
fn unlock_for_client<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &RowTrx<'_>,
    pb: &Prebuilt,
) -> Result<(), DbErr> {
    if pb.new_rec_locks == 0 {
        return Ok(());
    }
    let me = crate::innodb::innodb0types::TrxId(rt.trx.id());
    for (pcur, clust) in [(&pb.pcur, false), (&pb.clust_pcur, true)] {
        if clust && pb.index().is_clust() {
            break;
        }
        let page = pcur.page();
        let heap_no = page_rec_get_heap_no(io.held(page)?, pcur.rec());
        rt.lock_sys.rec_unlock(me, page, heap_no, pb.select_lock_type);
    }
    Ok(())
}

/// [`row_search_for_client`], if that takes no waiting and no read: one attempt
/// of the same search. `None`: it has to wait, or has met an error, or a move
/// has come to the end. The cursor
/// is where it was, and the caller goes the ordinary way. As after a search that
/// was dropped, the transaction keeps the locks that it has got.
///
/// The caller has checked that the rows of the cursor are valid, if it moves.
///
/// `table` is `pb.table`. All cursors on a table share its counter, so a search
/// only borrows it: many threads that write there would wait for each other.
///
/// The design is in `docs/design/search-without-waiting.md`.
pub(crate) fn row_try_search(
    env: &RowEnv,
    trx: &Arc<Trx>,
    table: &Arc<RowTable>,
    pb: &mut Prebuilt,
    mode: SrchMode,
    match_mode: MatchMode,
    direction: CurOp,
) -> Option<Result<(), DbErr>> {
    debug_assert!(Arc::ptr_eq(table, &pb.table));
    let stack = env.io.pool_stack()?;
    if pb.select_lock_type == LockMode::None {
        trx.start_to_read_if_not_started().ok()?;
    } else if trx.id() == 0 {
        // Only the ordinary way can start it.
        return None;
    }
    let max_rows = pb.max_rows;
    let is_new = direction == CurOp::MoveTo;
    if !is_new {
        pb.begin_move(direction, true);
    }
    let search = Search::begin(pb, direction);
    let mut rt = RowTrx::new(trx, &env.sys, env.sys.lock_sys(), table);
    rt.only_now = true;
    let out = {
        // What comes after the search needs no page.
        let mut io =
            Mtr::with_env(&stack.pool, &stack.log, &stack.env).read_only();
        search_low(
            &mut io, &mut rt, trx, search.pb, mode, match_mode, direction,
        )
    };
    let is_not_found =
        |r: &_| matches!(r, Err(DbErr::RecordNotFound | DbErr::EndOfIndex));
    match out {
        Outcome::Done(r) if r.is_ok() || is_new && is_not_found(&r) => {
            search.pb.resume = None;
            search.end();
            Some(r)
        }
        _ => {
            drop(search);
            pb.max_rows = max_rows;
            None
        }
    }
}

/// Goes on with a move that reads rows ahead, from the record of `pb.pcur` to
/// the next ones on its page `p`, and finds the rows that `view` sees. This
/// waits for nothing.
///
/// Returns whether the move ends here: it has enough rows, or some and the page
/// has no more records. Otherwise [`Way::go_on`] goes on from the record of
/// `pb.pcur`. The next one can then need an older version or the clustered
/// index, or be damaged, or it is on another page.
fn find_on_page(
    pb: &mut Prebuilt,
    table: &RowTable,
    view: &ReadView,
    p: &[u8],
    moves_up: bool,
) -> bool {
    let index = &table.indexes[pb.index];
    if !index.is_clust() && !view.sec_rec_visible(page_get_max_trx_id(p).0) {
        return false;
    }
    while !pb.has_enough() {
        let rec = pb.pcur.rec();
        let next = match moves_up {
            true if page_rec_is_supremum(rec) => return false,
            true => page_rec_get_next(p, rec),
            false if page_rec_is_infimum(rec) => return false,
            false => page_rec_get_prev(p, rec),
        };
        let Ok(next) = next else { return false };
        if !page_rec_is_user_rec(next) {
            return pb.row_cache.n_found > 0;
        }
        let memory = pb.row_cache.memory();
        let r = RecCopy::from_buf_in(p, next, &index.def, memory);
        let Ok(r) = r else { return false };
        let is_visible = !index.is_clust()
            || row_get_rec_trx_id(table, &r)
                .is_ok_and(|id| view.changes_visible(id));
        let is_row = is_visible && !r.is_deleted();
        pb.row_cache.find(r, is_row);
        if !is_visible {
            return false;
        }
        pb.pcur.go_to(next);
    }
    true
}

/// Whether a move of a scan may read rows ahead.
fn reads_ahead(pb: &Prebuilt, sys: &TrxSys, trx: &Trx) -> bool {
    pb.select_lock_type == LockMode::None
        // It returns each row as it is now.
        && trx.isolation_level() != IsolationLevel::ReadUncommitted
        && (pb.index().is_clust() || !pb.need_to_access_clustered)
        // The rows of a damaged page may not be found by their keys.
        && !sys.forces(RecoveryLevel::IgnoreCorrupt)
        // Its changes would not be noticed if it has begun already.
        && !trx.runs_statement()
}

/// One attempt of `row_search_for_client`, in one mini-transaction. It never
/// waits.
fn search_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    trx: &Trx,
    pb: &mut Prebuilt,
    mode: SrchMode,
    match_mode: MatchMode,
    direction: CurOp,
) -> Outcome {
    let out = attempt(io, rt, trx, pb, mode, match_mode, direction);
    #[cfg(test)]
    if let Outcome::Stopped(stop) = &out {
        probe!(locked, SearchStops { stop: stop.clone() });
    }
    out
}

/// See [`search_low`].
fn attempt<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    trx: &Trx,
    pb: &mut Prebuilt,
    mode: SrchMode,
    match_mode: MatchMode,
    direction: CurOp,
) -> Outcome {
    let (table, tuple) = (rt.table, pb.search_tuple.clone());
    let buffers = std::mem::take(&mut pb.key_buffers);
    let index = &table.indexes[pb.index];
    let key = match SearchKey::with_buffers(index, &tuple, buffers) {
        Ok(key) => key,
        Err(e) => return Outcome::Error(e),
    };
    let begun = pb.resume;
    let search = Way { table, tuple: &tuple, key: &key };
    #[cfg(test)]
    probe!(locked, SearchBegins { n_refs: Arc::strong_count(table) });
    let r = match search.begin(io, rt, trx, pb, mode, match_mode, direction) {
        Ok(Begun::At(st, step, result)) => {
            search.go_on(io, rt, trx, pb, st, step, result)
        }
        Ok(Begun::Done(r)) => Ok(Outcome::Done(r)),
        Err(Stop::Failed(e)) => Err(Stop::Failed(e)),
        Err(stop) => {
            // The next try begins as this one did.
            pb.resume = begun;
            pb.key_buffers = key.into_buffers();
            return Outcome::Stopped(stop);
        }
    };
    pb.key_buffers = key.into_buffers();
    if pb.row_cache.n_found > 0 {
        let stays = match r {
            // The move after the last row that was found waits for the page.
            Err(Stop::Failed(_)) => false,
            Err(_) => back_to_found(io, pb, direction).is_ok(),
            Ok(_) => true,
        };
        pb.is_ahead = pb.max_rows > 1;
        pb.row_cache.use_found();
        if !stays {
            // The move to the row with the error returns it.
            pb.forget_ahead();
        }
        return Outcome::Done(Ok(()));
    }
    let stop = match r {
        Ok(o) => return o,
        Err(stop) => stop,
    };
    // lock_wait_or_error
    let def = &pb.table.indexes[pb.index].def;
    // An error after the page latch was released leaves nothing to store.
    let r = match io.page_latch(pb.pcur.page()) {
        Some(_) => pb.pcur.store_here(io, def),
        None => Ok(()),
    };
    match (stop, r) {
        (Stop::Failed(e), _) | (_, Err(e)) => Outcome::Error(e),
        (stop, Ok(())) => Outcome::Stopped(stop),
    }
}

/// Moves `pb.pcur` from a record that a move in `direction` has to wait at to
/// the one before it, and stores the position there. The rows that the move has
/// found are up to that one.
fn back_to_found<IO: BtrIo + ?Sized>(
    io: &mut IO,
    pb: &mut Prebuilt,
    direction: CurOp,
) -> Result<(), DbErr> {
    let p = io.held(pb.pcur.page())?;
    let rec = pb.pcur.rec();
    pb.pcur.go_to(match direction {
        CurOp::Next => page_rec_get_prev(p, rec)?,
        _ => page_rec_get_next(p, rec)?,
    });
    pb.pcur.store_here(io, &pb.table.indexes[pb.index].def)
}

/// What a search looks for.
struct Way<'a> {
    table: &'a Arc<RowTable>,
    tuple: &'a DTuple,
    key: &'a SearchKey<'a>,
}

/// What [`Way::begin`] ends with.
enum Begun {
    /// The cursor is on a record, or on an end of a page.
    /// With how the key compares with the record, if that is known.
    At(Resume, Step, Option<i32>),
    Done(Result<(), DbErr>),
}

impl Way<'_> {
    /// Opens the cursor with the key and `mode`, a `PAGE_CUR_*` mode.
    ///
    /// If a node pointer has just the key, `PAGE_CUR_GE` goes to the leaf on
    /// its left, and ends behind the last record there. For a row by its whole
    /// key, this goes straight to its leaf, and then to the next record if the
    /// row isn't there. So a locking read doesn't lock the end of the other leaf.
    /// Then it also knows how the key compares with the record there.
    fn open_at_key<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
        pb: &mut Prebuilt,
        mode: usize,
    ) -> Result<Option<i32>, Stop> {
        let &Way { table, tuple, key } = self;
        let index = &table.indexes[pb.index];
        let is_whole = mode == PAGE_CUR_GE
            && index.is_clust()
            && index.is_unique()
            && tuple.n_fields == index.n_unique();
        let way = if is_whole { PAGE_CUR_LE } else { mode };
        let (way, latch) = (key.page_cur_mode(way), BTR_SEARCH_LEAF);
        pb.pcur.try_open(io, &index.def, key.tuple(), way, latch)?;
        if !is_whole {
            return Ok(None);
        }
        pb.pcur.search_mode = key.page_cur_mode(mode);
        if key.is_match(pb.pcur.low_match()) {
            return Ok(Some(0));
        }
        let p = io.held(pb.pcur.page())?;
        pb.pcur.go_to(page_rec_get_next(p, pb.pcur.rec())?);
        Ok(Some(-1))
    }

    /// Goes to the first record, or back to where the search has waited.
    #[allow(clippy::too_many_arguments)]
    fn begin<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
        rt: &mut RowTrx<'_>,
        trx: &Trx,
        pb: &mut Prebuilt,
        mode: SrchMode,
        match_mode: MatchMode,
        direction: CurOp,
    ) -> Result<Begun, Stop> {
        let &Way { table, tuple, key } = self;
        let index = &table.indexes[pb.index];
        let def = &index.def;
        let iso = trx.isolation_level();
        let lock = pb.select_lock_type;
        let mut step = Step::default();
        let mut result = None;
        let st = match pb.resume {
            Some(st) => {
                // Back after a wait: go on with what has waited.
                let (_, same) = sel_restore_position(
                    io,
                    index,
                    &mut pb.pcur,
                    st.moves_up,
                )?;
                step = match same {
                    true => std::mem::take(&mut pb.step),
                    false => Step::RecLoop { gap_after: true },
                };
                if iso == IsolationLevel::ReadCommitted && !same {
                    pb.new_rec_locks = 0;
                }
                Resume { mode: pb.pcur.search_mode, ..st }
            }
            None => {
                pb.result = -1;
                if !pb.index_usable {
                    return Ok(Begun::Done(Err(DbErr::MissingHistory)));
                }
                pb.new_rec_locks = 0;
                let mut mode = mode.page_cur();
                if direction == CurOp::MoveTo {
                    pb.forget_moves();
                } else {
                    if pb.row_cache.is_empty() {
                        pb.row_cache.direction = direction;
                    }
                    if direction != pb.row_cache.direction {
                        if !pb.row_cache.is_empty() {
                            // The reference asserts: no scrolling back over
                            // a filled cache.
                            return Ok(Begun::Done(Err(DbErr::Error)));
                        }
                        pb.row_cache.reset();
                    } else if pb.row_cache.fetch_in_progress() {
                        // The cache was not full when filled: no more rows.
                        return Ok(Begun::Done(Err(DbErr::RecordNotFound)));
                    }
                    mode = pb.pcur.search_mode;
                }
                let unique_search = match_mode == MatchMode::Exact
                    && index.is_unique()
                    && tuple.n_fields == index.n_unique()
                    && (index.is_clust() || !tuple_contains_null(tuple));
                let mut unique_search_from_clust_index = false;
                if direction == CurOp::MoveTo
                    && unique_search
                    && index.is_clust()
                {
                    mode = PAGE_CUR_GE;
                    unique_search_from_clust_index = true;
                }
                let moves_up = match direction {
                    CurOp::MoveTo => mode == PAGE_CUR_GE || mode == PAGE_CUR_G,
                    CurOp::Next => true,
                    CurOp::Prev => false,
                };
                let mut st = Resume {
                    mode,
                    match_mode,
                    direction,
                    unique_search,
                    unique_search_from_clust_index,
                    is_shortcut: false,
                    moves_up,
                    // trx->client_thd is NULL in the embedded library.
                    set_also_gap_locks: true,
                };
                pb.resume = Some(st);
                if direction == CurOp::MoveTo {
                    // 1.0.6 leaves the direction at ROW_SEL_MOVETO here and
                    // aborts (ut_error) on the next fetch over a prefetched
                    // cache; the rows were fetched in the cursor direction.
                    pb.row_cache.direction =
                        if moves_up { CurOp::Next } else { CurOp::Prev };
                }
                pb.pcur.btr_cur.keep_low = !moves_up;
                if direction != CurOp::MoveTo {
                    let (process, _) = sel_restore_position(
                        io,
                        index,
                        &mut pb.pcur,
                        moves_up,
                    )?;
                    step = match process {
                        true => Step::RecLoop { gap_after: true },
                        false => Step::NextRec,
                    };
                } else if tuple.n_fields > 0 {
                    result = self.open_at_key(io, pb, mode)?;
                    let rec = pb.pcur.rec();
                    st.is_shortcut = unique_search_from_clust_index
                        && lock == LockMode::None
                        && iso != IsolationLevel::ReadUncommitted
                        && trx.read_view().is_some()
                        && page_rec_is_user_rec(rec);
                    pb.resume = Some(st);
                    if !moves_up
                        && !page_rec_is_supremum(rec)
                        && st.set_also_gap_locks
                        && iso != IsolationLevel::ReadCommitted
                        && lock != LockMode::None
                    {
                        // Lock the gap after the last record to prevent
                        // phantoms in descending scans.
                        let page = pb.pcur.page();
                        let next = page_rec_get_next(io.held(page)?, rec)?;
                        lock_copied_rec(
                            io, rt, index, page, next, None, lock, LOCK_GAP,
                        )?;
                    }
                } else if mode == PAGE_CUR_G {
                    pb.pcur.try_open_at_index_side(
                        io,
                        true,
                        def,
                        BTR_SEARCH_LEAF,
                    )?;
                } else if mode == PAGE_CUR_L {
                    pb.pcur.try_open_at_index_side(
                        io,
                        false,
                        def,
                        BTR_SEARCH_LEAF,
                    )?;
                } else {
                    return Ok(Begun::Done(Err(DbErr::Error)));
                }
                if !pb.sql_stat_start {
                    if trx.read_view().is_none() && lock == LockMode::None {
                        return Ok(Begun::Done(Err(DbErr::Error)));
                    }
                } else if lock == LockMode::None {
                    trx.assign_read_view()?;
                    pb.sql_stat_start = false;
                } else {
                    let mode = if lock == LockMode::S {
                        LockMode::IS
                    } else {
                        LockMode::IX
                    };
                    pb.step = step;
                    let s = rt.lock_sys.lock_table(
                        0,
                        &trx_handle(rt.trx),
                        table.id(),
                        mode,
                    )?;
                    let locked = lock_status(s, &mut rt.wait);
                    if locked.is_err() && direction == CurOp::MoveTo {
                        // The record has no lock yet, so others can insert
                        // rows before it. 1.0.6 goes on from there after the
                        // wait, and overlooks them.
                        pb.resume = None;
                    }
                    locked?;
                    pb.sql_stat_start = false;
                }
                st
            }
        };
        Ok(Begun::At(st, step, result))
    }

    /// Goes from record to record, until the search has ended. `known`: how the
    /// key compares with the first one, if that is known.
    #[allow(clippy::too_many_arguments)]
    fn go_on<IO: BtrIo + ?Sized>(
        &self,
        io: &mut IO,
        rt: &mut RowTrx<'_>,
        trx: &Trx,
        pb: &mut Prebuilt,
        st: Resume,
        mut step: Step,
        mut known: Option<i32>,
    ) -> Result<Outcome, Stop> {
        let &Way { table, tuple, key } = self;
        let index = &table.indexes[pb.index];
        let def = &index.def;
        let iso = trx.isolation_level();
        let lock = pb.select_lock_type;
        let unreadable = pb.unreadable;
        let mut n_leaves = 0;
        let view = trx.read_view();
        let scans = pb.max_rows > 1
            && st.direction != CurOp::MoveTo
            && st.match_mode == MatchMode::Default
            && reads_ahead(pb, rt.sys, trx);
        let mut extra_clust = false;
        let err: Result<(), DbErr> = 'search: loop {
            // If it stops at the record, the next try does all of this again.
            pb.step = step;
            if let Step::NextRec = step {
                pb.new_rec_locks = 0;
                if extra_clust {
                    io.release_page(pb.clust_pcur.page());
                    extra_clust = false;
                }
                if scans && let Some(view) = view.as_deref() {
                    let p = io.held(pb.pcur.page())?;
                    if find_on_page(pb, table, view, p, st.moves_up) {
                        pb.pcur.store_here(io, def)?;
                        break 'search Ok(());
                    }
                }
                // From the first record of a page, the cursor goes to the last
                // record of the page before, and not to its supremum.
                let gap_after = page_rec_is_infimum(pb.pcur.rec());
                let (page, up) = (pb.pcur.page(), st.moves_up);
                let is_last = match up {
                    true => page_rec_is_supremum(pb.pcur.rec()),
                    false => gap_after,
                };
                if is_last {
                    if pb.row_cache.n_found > 0 {
                        // On the last row, and not behind it: then the next move
                        // needs no search (`BtrPcur::restore_position`).
                        back_to_found(io, pb, st.scans_to())?;
                        break 'search Ok(());
                    }
                    // With whole rows, there are hundreds of searches in the table
                    // before the next leaf. They would push out what was read
                    // ahead.
                    if index.is_clust() || !pb.need_to_access_clustered {
                        let i = pb.index;
                        pb.scan.leaves(io, rt.sys, table, i, page, up);
                        pb.scan.ends_with(trx);
                    }
                }
                let gives_way =
                    n_leaves == LEAVES_PER_TURN || pb.scan.has_asked();
                let moved = if is_last && gives_way {
                    Err(Stop::Turn)
                } else if up {
                    pb.pcur.try_move_to_next(io)
                } else {
                    pb.pcur.try_move_to_prev(io, def)
                };
                let moved = match moved {
                    Ok(moved) => moved,
                    Err(stop) => {
                        // Only at the end of a page. From the last record of the
                        // page, the next try finds the place without a search.
                        let p = io.held(page)?;
                        let rec = pb.pcur.rec();
                        let last = match up {
                            true => page_rec_get_prev(p, rec)?,
                            false => page_rec_get_next(p, rec)?,
                        };
                        if page_rec_is_user_rec(last) {
                            pb.pcur.go_to(last);
                        }
                        return Err(stop);
                    }
                };
                n_leaves += u32::from(pb.pcur.page() != page);
                known = None;
                step = Step::RecLoop { gap_after };
                pb.step = step;
                if !moved {
                    pb.scan.ends();
                    pb.pcur.store_here(io, def)?;
                    pb.result = -1;
                    break 'search Err(
                        if st.match_mode != MatchMode::Default {
                            DbErr::RecordNotFound
                        } else {
                            DbErr::EndOfIndex
                        },
                    );
                }
            }
            let gap_after = matches!(step, Step::RecLoop { gap_after: true });
            step = Step::NextRec;
            let page = pb.pcur.page();
            let rec = pb.pcur.rec();
            if page_rec_is_infimum(rec) {
                continue;
            }
            if page_rec_is_supremum(rec) {
                // This locks the gap after the last record of the page. 1.0.6
                // does it only at READ COMMITTED, where its comment says that
                // it doesn't, and leaves the gap open at the other levels.
                if st.set_also_gap_locks && lock != LockMode::None {
                    lock_copied_rec(
                        io,
                        rt,
                        index,
                        page,
                        rec,
                        None,
                        lock,
                        LOCK_ORDINARY,
                    )?;
                }
                continue;
            }
            if gap_after
                && !st.moves_up
                && st.set_also_gap_locks
                && iso != IsolationLevel::ReadCommitted
                && lock != LockMode::None
            {
                let next = page_rec_get_next(io.held(page)?, rec)?;
                lock_copied_rec(
                    io, rt, index, page, next, None, lock, LOCK_GAP,
                )?;
            }
            let memory = pb.row_cache.memory();
            let r = rec_copy(io, index, page, rec, memory).map_err(Stop::from);
            let r = unless_damaged(r, unreadable, rt, index, page, rec)?;
            let Some(mut r) = r else {
                continue;
            };
            // An older version of the row has the same key.
            let known = known.take();
            let compare =
                |r: &RecCopy| known.unwrap_or_else(|| key.cmp_rec(r));
            let not_found = match st.match_mode {
                MatchMode::Exact => {
                    let result = compare(&r);
                    if pb.row_cache.is_empty() {
                        pb.result = result;
                    }
                    result != 0
                }
                MatchMode::ExactPrefix => {
                    let prefix = key.is_prefix_of(&r)?;
                    if !prefix {
                        pb.result = -1;
                    }
                    !prefix
                }
                MatchMode::Default => false,
            };
            if not_found {
                if st.set_also_gap_locks
                    && iso != IsolationLevel::ReadCommitted
                    && lock != LockMode::None
                {
                    lock_copied_rec(
                        io, rt, index, page, rec, None, lock, LOCK_GAP,
                    )?;
                }
                if !pb.row_cache.is_empty() {
                    // The rows before this one were read ahead. The move after
                    // the last of them goes to this one.
                    back_to_found(io, pb, st.scans_to())?;
                } else if !st.is_shortcut {
                    pb.pcur.store_here(io, def)?;
                }
                break 'search Err(DbErr::RecordNotFound);
            }
            let mut requires_clust = false;
            if lock != LockMode::None {
                let mut result = -1;
                let lock_type: TypeMode = if !st.set_also_gap_locks
                    || iso == IsolationLevel::ReadCommitted
                    || (st.unique_search && !r.is_deleted())
                {
                    LOCK_REC_NOT_GAP
                } else if index.is_clust()
                && st.mode == PAGE_CUR_GE
                && st.direction == CurOp::MoveTo
                && tuple.n_fields_cmp == index.n_unique()
                && {
                    result = compare(&r);
                    result == 0
                }
                // Purge can remove a deleted record. Only an S lock that
                // covers the gap then goes on keeping the key away.
                && !(r.is_deleted() && lock == LockMode::S)
                {
                    // A unique key search found the key: no gap before it
                    // can hold rows of the range.
                    LOCK_REC_NOT_GAP
                } else {
                    LOCK_ORDINARY
                };
                if pb.row_cache.is_empty() {
                    pb.result = result;
                }
                let locked = lock_copied_rec(
                    io,
                    rt,
                    index,
                    page,
                    rec,
                    Some(&r),
                    lock,
                    lock_type,
                );
                if locked.is_err()
                    && st.unique_search
                    && st.direction == CurOp::MoveTo
                    && !index.is_clust()
                    && lock_type == LOCK_REC_NOT_GAP
                {
                    // The gap before the entry is open. Until the next try, its
                    // row can go, and the entry of another row with the key can
                    // come in there. 1.0.6 overlooks that one after a lock wait.
                    pb.resume = None;
                }
                locked?;
            } else if iso == IsolationLevel::ReadUncommitted {
                // The latest version is read.
            } else if index.is_clust() {
                let view =
                    view.as_deref().ok_or(Stop::Failed(DbErr::Error))?;
                if !view.changes_visible(row_get_rec_trx_id(table, &r)?) {
                    #[cfg(all(test, innodb_shuttle))]
                    if bug_is_planted(row0shuttle_tests::ROW_NOT_LATCHED) {
                        io.release_page(page);
                        let steps = thread_rng().gen_range(0..=500);
                        (0..steps).for_each(|_| shuttle::thread::yield_now());
                        while io.try_latch(page, PageLatch::S).is_err() {
                            shuttle::thread::yield_now();
                        }
                    }
                    let v = pb.older.find(rt.sys, table, &r, view);
                    let v =
                        unless_damaged(v, unreadable, rt, index, page, rec)?;
                    match v.flatten() {
                        Some(v) => r = v,
                        // The row did not exist in the read view.
                        None => continue,
                    }
                }
            } else {
                let view =
                    view.as_deref().ok_or(Stop::Failed(DbErr::Error))?;
                let max_trx_id = page_get_max_trx_id(io.held(page)?).0;
                if !view.sec_rec_visible(max_trx_id) {
                    if st.direction == CurOp::MoveTo && pb.row_cache.is_empty()
                    {
                        pb.result = compare(&r);
                    }
                    requires_clust = true;
                }
            }
            if !requires_clust {
                if r.is_deleted() {
                    if iso == IsolationLevel::ReadCommitted
                        && lock != LockMode::None
                    {
                        unlock_for_client(io, rt, pb)?;
                    }
                    if index.is_clust() && st.unique_search {
                        pb.result = -1;
                        break 'search Err(DbErr::RecordNotFound);
                    }
                    continue;
                } else if st.direction == CurOp::MoveTo
                    && pb.row_cache.is_empty()
                {
                    pb.result = compare(&r);
                }
            }
            let result_rec = if requires_clust
                || (!index.is_clust() && pb.need_to_access_clustered)
            {
                extra_clust = true;
                // Such a search is one call for a few rows, and may not need more.
                if st.match_mode == MatchMode::Default
                    && let Some(first) =
                        pb.rows.next_row((page, rec), st.moves_up)
                {
                    let (sys, i, at) = (rt.sys, pb.index, (page, rec));
                    pb.rows.begin(io, sys, table, i, at, first);
                }
                let c = get_clust_rec(io, rt, pb, &r, view.as_deref(), iso);
                let c = unless_damaged(c, unreadable, rt, index, page, rec)?;
                let Some(c) = c.flatten() else {
                    continue;
                };
                if iso == IsolationLevel::ReadCommitted
                    && lock != LockMode::None
                {
                    pb.new_rec_locks = 2;
                }
                if c.is_deleted() {
                    if iso == IsolationLevel::ReadCommitted
                        && lock != LockMode::None
                    {
                        unlock_for_client(io, rt, pb)?;
                    }
                    continue;
                }
                if pb.row_cache.is_empty() {
                    // As in 1.0.6, the search tuple is compared with the
                    // clustered index record.
                    pb.result = key.cmp_clust(table.clust(), &c)?;
                }
                if pb.need_to_access_clustered {
                    let entry = (!index.is_clust()).then_some(r);
                    CachedRow { rec: c, entry, is_only_copy: false }
                } else {
                    r.into()
                }
            } else {
                if pb.row_cache.is_empty() {
                    pb.result = compare(&r);
                }
                r.into()
            };
            if scans {
                pb.row_cache.find(result_rec.rec, true);
                if !pb.has_enough() {
                    continue;
                }
            } else if (st.match_mode == MatchMode::Exact
            || pb.row_cache.n_cached >= pb.row_cache.n_size - 1)
            && lock == LockMode::None
            && !pb.clust_index_was_generated
            // Or the rows after this one could be others by then.
            && !trx.may_undo_a_part()
            && !rt.sys.forces(RecoveryLevel::IgnoreCorrupt)
            {
                // Prefetch: a consistent read may fill the cache.
                pb.row_cache.add(result_rec);
                if !(st.unique_search || pb.row_cache.is_full()) {
                    continue;
                }
            } else {
                if pb.row_cache.is_full() {
                    return Err(DbErr::Corruption.into());
                }
                pb.row_cache.add(result_rec);
            }
            // got_row
            if !st.unique_search_from_clust_index || lock != LockMode::None {
                if pb.row_cache.n_found + pb.row_cache.n_cached == 1 {
                    // The cursor is on the row that gets into the row cache.
                    let page = pb.pcur.page();
                    let clock = io.modify_clock(page);
                    pb.pcur.store_without_key(io.held(page)?, clock);
                } else {
                    pb.pcur.store_here(io, def)?;
                }
            }
            break 'search Ok(());
        };
        // Those of an exact search.
        pb.is_ahead |= pb.row_cache.n_cached > 1;
        // normal_return
        Ok(Outcome::Done(if pb.row_cache.n_cached > 0 { Ok(()) } else { err }))
    }
}

/// `row_merge_is_index_usable`: whether a consistent read of `trx` may
/// use `index`. An index created after the transaction's read view was
/// opened (`index->trx_id` not seen by the view) lacks the old versions
/// the view needs; its searches return `DB_MISSING_HISTORY`. Without a
/// read view every index is usable.
pub fn row_merge_is_index_usable(
    trx: &Trx,
    index: &crate::dict::dict0mem::DictIndex,
) -> bool {
    trx.read_view().is_none_or(|v| v.sees_trx_id(index.trx_id))
}

/// `row_search_for_client`: positions the cursor (`MoveTo` with
/// `pb.search_tuple`, or at an end with an empty tuple and `G` / `L`)
/// or moves it (`Next` / `Prev`), leaving the row in the row cache.
/// Returns `Ok` when a row was found, or `RecordNotFound` /
/// `EndOfIndex` as the API returns them. Lock waits are waited for and
/// the search is continued; a deadlock or lock wait timeout is handled
/// as `ib_handle_errors` handles it (without a statement savepoint).
pub async fn row_search_for_client(
    env: &RowEnv,
    trx: &Arc<Trx>,
    pb: &mut Prebuilt,
    mode: SrchMode,
    match_mode: MatchMode,
    direction: CurOp,
) -> Result<(), DbErr> {
    if pb.has_next(direction) {
        // The row was fetched with an earlier one.
        pb.result = -1;
        pb.new_rec_locks = 0;
        return Ok(());
    }
    let search = Search::begin(pb, direction);
    let r = search_and_wait(env, trx, search.pb, mode, match_mode, direction);
    let r = r.await;
    search.end();
    r
}

/// [`row_search_for_client`], which can be dropped only there.
async fn search_and_wait(
    env: &RowEnv,
    trx: &Arc<Trx>,
    pb: &mut Prebuilt,
    mode: SrchMode,
    match_mode: MatchMode,
    direction: CurOp,
) -> Result<(), DbErr> {
    match pb.select_lock_type {
        LockMode::None => trx.start_to_read_if_not_started()?,
        _ => trx.start_if_not_started().await?,
    }
    let mut waits = Waits::new(&env.io);
    let table = pb.table.clone();
    loop {
        if pb.scan.has_asked() {
            // For the task of the read-ahead. The step that has started it can
            // also be one of `row_try_search`.
            pb.scan.gave_way();
            waits.wait(Stop::Turn).await?;
        }
        let (out, wait): (Outcome, Option<LockWait>) = {
            let mut io = env.io.read().await?;
            io.take_from(&mut waits);
            let mut rt =
                RowTrx::new(trx, &env.sys, env.sys.lock_sys(), &table);
            let out = search_low(
                &mut io, &mut rt, trx, pb, mode, match_mode, direction,
            );
            io.commit().await?;
            (out, rt.wait.take())
        };
        let e = match out {
            Outcome::Done(r) => {
                pb.resume = None;
                return r;
            }
            Outcome::Stopped(Stop::Turn) if pb.scan.has_asked() => continue,
            Outcome::Stopped(stop) => {
                let index = &table.indexes[pb.index];
                let r = wait_for(env, index, &mut waits, stop.clone()).await;
                // As long as reading a page, so that others can roll back.
                #[cfg(all(test, innodb_shuttle))]
                test0shuttle_disk::pause(100).await;
                match (r, stop) {
                    (Ok(()), _) => continue,
                    (Err(_), Stop::Page(id))
                        if env.sys.forces(RecoveryLevel::IgnoreCorrupt)
                            && pb.unreadable != Some(id) =>
                    {
                        pb.unreadable = Some(id);
                        continue;
                    }
                    #[cfg(test)]
                    _ if is_planted(Plant::UnreadableVersionSkipped) => {
                        pb.resume = None;
                        return Err(DbErr::EndOfIndex);
                    }
                    (Err(e), _) => e,
                }
            }
            Outcome::Error(DbErr::LockWait) => {
                // If the caller drops the search, a task takes the
                // dictionary latch again.
                let (env2, trx2) = (env.clone(), trx.clone());
                let wait =
                    trx.finish(async move { env2.suspend(&trx2, wait).await });
                match wait.await {
                    Ok(()) => continue,
                    Err(e) => e,
                }
            }
            Outcome::Error(e) => e,
        };
        pb.resume = None;
        return Err(env.handle_error(trx, e, None).await);
    }
}

/// Waits for what a search in `index` needs, which has no latches.
pub(crate) async fn wait_for(
    env: &RowEnv,
    index: &RowIndex,
    waits: &mut Waits<'_>,
    stop: Stop,
) -> Result<(), DbErr> {
    let is_page = matches!(
        stop,
        Stop::Page(_) | Stop::PageInIo(_) | Stop::PageLatch(..)
    );
    // When a page of such an index is read, entries of the insert buffer can
    // come to it, and that writes log.
    let has_entries = !index.is_clust() && !index.is_unique();
    let _room = match is_page && has_entries {
        true => Some(env.io.room().await?),
        false => None,
    };
    if is_page && !env.io.same_as(env.sys.io()) {
        env.sys.io().wait_for(stop.clone()).await?;
    }
    waits.wait(stop).await
}
