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

use std::sync::Arc;

use crate::{
    api::RecoveryLevel,
    btr::{
        btr0io::BtrIo,
        btr0pcur::{BtrPcur, RelPos},
        btr0types::BTR_SEARCH_LEAF,
    },
    data::data0types::DTuple,
    innodb::innodb0types::{DbErr, PageId, UNIV_SQL_NULL},
    lock::{
        lock0lock::LockWait,
        lock0trx::IsolationLevel,
        lock0types::{
            LOCK_GAP, LOCK_ORDINARY, LOCK_REC_NOT_GAP, LockMode, TypeMode,
        },
    },
    page::{
        page0cur::{PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE},
        page0page::{
            page_get_max_trx_id, page_rec_get_heap_no, page_rec_get_next,
            page_rec_is_infimum, page_rec_is_supremum, page_rec_is_user_rec,
        },
    },
    read::read0read::ReadView,
    rem::{rem0cmp::cmp_data_data, rem0rec::BTR_EXTERN_FIELD_REF_SIZE},
    row::{
        row0env::RowEnv,
        row0ext::{BtrExtern, ExternRead},
        row0key::{SearchKey, normalized_prtype},
        row0lock::set_rec_lock,
        row0rea::ScanAhead,
        row0row::{
            dtype_get_at_most_n_mbchars, row_build_row_ref,
            row_get_rec_trx_id, row_rec_to_index_entry,
            row_search_index_entry,
        },
        row0trx::{RowTrx, lock_status, trx_handle},
        row0types::{RecCopy, RowIndex, RowTable},
        row0vers::{
            pcur_user_rec, row_get_clust_rec,
            row_vers_build_for_consistent_read,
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

/// `FETCH_CACHE_SIZE`: rows in the row cache.
pub const FETCH_CACHE_SIZE: usize = 16;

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

/// `ib_row_cache_t`: copies of the rows found, read from the front.
#[derive(Clone, Debug)]
pub struct RowCache {
    ptr: Vec<Option<RecCopy>>,
    first: usize,
    n_cached: usize,
    n_size: usize,
    /// The direction the rows were fetched in.
    pub direction: CurOp,
}

impl RowCache {
    fn new() -> Self {
        RowCache {
            ptr: vec![None; FETCH_CACHE_SIZE],
            first: 0,
            n_cached: 0,
            n_size: FETCH_CACHE_SIZE,
            direction: CurOp::MoveTo,
        }
    }

    /// `row_sel_row_cache_reset`.
    pub fn reset(&mut self) {
        self.first = 0;
        self.n_cached = 0;
    }

    /// Forgets the rows after the current one.
    pub fn keep_current(&mut self) {
        self.n_cached = self.n_cached.min(1);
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

    /// `row_sel_row_cache_get`: the current row.
    pub fn get(&self) -> Option<&RecCopy> {
        if self.is_empty() { None } else { self.ptr[self.first].as_ref() }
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
    fn add(&mut self, rec: RecCopy) {
        debug_assert_eq!(self.first, 0);
        debug_assert!(!self.is_full());
        self.ptr[self.n_cached] = Some(rec);
        self.n_cached += 1;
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
    pub pcur: BtrPcur,
    /// The cursor on the clustered index (secondary index searches).
    pub clust_pcur: BtrPcur,
    /// The column values to search for (fields of `index`); empty to start
    /// from an end.
    pub search_tuple: Arc<DTuple>,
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
    /// `result`: the comparison of the search tuple with the row found.
    pub result: i32,
    /// The rows found.
    pub row_cache: RowCache,
    /// `new_rec_locks`: record locks set by the last search that
    /// READ COMMITTED may release.
    pub new_rec_locks: usize,
    /// The read-ahead of `pcur`.
    scan: ScanAhead,
    resume: Option<Resume>,
}

impl Prebuilt {
    /// `row_prebuilt_create` for `index` of `table`.
    pub fn new(table: Arc<RowTable>, index: usize) -> Self {
        let pcur = BtrPcur::new(&table.indexes[index].def);
        let clust_pcur = BtrPcur::new(&table.clust().def);
        let generated = !table.clust().is_unique();
        Prebuilt {
            table,
            index,
            pcur,
            clust_pcur,
            search_tuple: crate::row::row0types::tuple_of(Vec::new()).into(),
            select_lock_type: LockMode::None,
            sql_stat_start: true,
            need_to_access_clustered: index == 0,
            clust_index_was_generated: generated,
            index_usable: true,
            result: -1,
            row_cache: RowCache::new(),
            new_rec_locks: 0,
            scan: ScanAhead::default(),
            resume: None,
        }
    }

    /// The index searched.
    pub fn index(&self) -> &RowIndex {
        &self.table.indexes[self.index]
    }

    /// The row the cursor is on, if any (`row_sel_row_cache_get`).
    pub fn current(&self) -> Option<&RecCopy> {
        self.row_cache.get()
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
    moves_up: bool,
    set_also_gap_locks: bool,
}

/// `row_sel_restore_position`: restores `pcur`; returns whether the
/// record it is now on is still to be processed, and whether it was
/// restored on the same user record.
async fn sel_restore_position<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    pcur: &mut BtrPcur,
    moves_up: bool,
) -> Result<(bool, bool), DbErr> {
    let rel = pcur.rel_pos();
    let success =
        pcur.restore_position(io, &index.def, BTR_SEARCH_LEAF).await?;
    match rel {
        Some(RelPos::On) => {
            if success {
                return Ok((false, true));
            }
            if moves_up {
                pcur.move_to_next(io).await?;
            }
        }
        Some(RelPos::After) | Some(RelPos::AfterLastInTree) => {
            if !moves_up && pcur.is_on_user_rec() {
                pcur.move_to_prev(io, &index.def).await?;
            }
        }
        _ => {
            if moves_up && pcur.is_on_user_rec() {
                pcur.move_to_next(io).await?;
            }
        }
    }
    Ok((true, success))
}

/// `row_sel_sec_rec_is_for_clust_rec`: could the secondary index record
/// `sec` be an entry of the clustered index record (version) `clust`?
async fn sec_rec_is_for_clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    table: &RowTable,
    index: &RowIndex,
    sec: &RecCopy,
    clust: &RecCopy,
) -> Result<bool, DbErr> {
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
                    fetched =
                        BtrExtern { io: &mut *io, index: &table.clust().def }
                            .ext_prefix(d, prefix)
                            .await?;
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
    r: Result<T, DbErr>,
    rt: &RowTrx<'_>,
    index: &RowIndex,
    page: PageId,
    rec: usize,
) -> Result<Option<T>, DbErr> {
    match r {
        Err(e @ (DbErr::Corruption | DbErr::Error))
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

enum Step {
    RecLoop,
    NextRec,
}

/// What one attempt of [`row_search_for_client`] ends with.
enum Outcome {
    Done(Result<(), DbErr>),
    /// `lock_wait_or_error`: the position is stored.
    Error(DbErr),
}

async fn rec_copy<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    page: PageId,
    rec: usize,
) -> Result<RecCopy, DbErr> {
    let p = io.page(page.space_id, page.page_no).await?;
    RecCopy::from_buf(p, rec, &index.def)
}

fn tuple_contains_null(t: &DTuple) -> bool {
    t.fields[..t.n_fields].iter().any(|f| f.len == UNIV_SQL_NULL)
}

/// `row_sel_get_clust_rec_with_prebuilt`: the clustered index record of
/// the secondary record `sec` (locked, or the version the read view
/// sees), or `None` if there is none for this search.
#[allow(clippy::too_many_arguments)]
async fn get_clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    pb: &mut Prebuilt,
    sec: &RecCopy,
    view: Option<&ReadView>,
    iso: IsolationLevel,
) -> Result<Option<RecCopy>, DbErr> {
    let table = pb.table.clone();
    let clust = table.clust();
    let index = &table.indexes[pb.index];
    let r = row_build_row_ref(&table, index, sec)?;
    pb.clust_pcur
        .open_with_no_init(io, &clust.def, &r, PAGE_CUR_LE, BTR_SEARCH_LEAF)
        .await?;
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
    let mut c = rec_copy(io, clust, pb.clust_pcur.page(), crec).await?;
    if pb.select_lock_type != LockMode::None {
        set_rec_lock(
            io,
            rt,
            clust,
            pb.clust_pcur.page(),
            crec,
            pb.select_lock_type,
            LOCK_REC_NOT_GAP,
        )
        .await?;
    } else {
        let mut old_vers = false;
        if iso != IsolationLevel::ReadUncommitted {
            let view = view.ok_or(DbErr::Error)?;
            if !view.changes_visible(row_get_rec_trx_id(&table, &c)?) {
                match row_vers_build_for_consistent_read(
                    rt.sys, &table, &c, view,
                )
                .await?
                {
                    Some(v) => {
                        c = v;
                        old_vers = true;
                    }
                    None => return Ok(None),
                }
            }
        }
        if (old_vers
            || iso == IsolationLevel::ReadUncommitted
            || sec.is_deleted())
            && !sec_rec_is_for_clust_rec(io, &table, index, sec, &c).await?
        {
            return Ok(None);
        }
    }
    if pb.select_lock_type != LockMode::None {
        pb.clust_pcur.store_position(io, &clust.def).await?;
    }
    Ok(Some(c))
}

/// The record of `index` that `rec` is an old copy of, as `view` sees it, or
/// as it is now if there is no view. `None` if there is none. The row stays
/// latched in the current mini-transaction, so that nobody can free the pages
/// of its long columns.
pub async fn row_read_again<IO: BtrIo + ?Sized>(
    io: &mut IO,
    sys: &TrxSys,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
    view: Option<&ReadView>,
) -> Result<Option<RecCopy>, DbErr> {
    if view.is_none() && !index.is_clust() {
        // The entry itself: a lock on it doesn't protect the row.
        let (entry, _) = row_rec_to_index_entry(rec, index);
        let mut pcur = BtrPcur::new(&index.def);
        let (def, mode) = (&index.def, BTR_SEARCH_LEAF);
        if !row_search_index_entry(io, def, &entry, mode, &mut pcur).await? {
            return Ok(None);
        }
        let now = pcur_user_rec(io, index, &pcur).await?;
        return Ok(now.filter(|r| !r.is_deleted()));
    }
    let found = row_get_clust_rec(io, table, index, rec, BTR_SEARCH_LEAF);
    let Some(mut c) = found.await?.0 else { return Ok(None) };
    if let Some(view) = view
        && !view.changes_visible(row_get_rec_trx_id(table, &c)?)
    {
        let old = row_vers_build_for_consistent_read(sys, table, &c, view);
        let Some(old) = old.await? else { return Ok(None) };
        c = old;
    }
    Ok(if index.is_clust() {
        (!c.is_deleted()).then_some(c)
    } else {
        sec_rec_is_for_clust_rec(io, table, index, rec, &c)
            .await?
            .then(|| rec.clone())
    })
}

/// `row_unlock_for_client` with the records latched: releases the
/// record locks the search set at READ COMMITTED.
async fn unlock_for_client<IO: BtrIo + ?Sized>(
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
        let heap_no = page_rec_get_heap_no(
            io.page(page.space_id, page.page_no).await?,
            pcur.rec(),
        );
        rt.lock_sys.rec_unlock(me, page, heap_no, pb.select_lock_type);
    }
    Ok(())
}

/// One attempt of `row_search_for_client`, in one mini-transaction.
#[allow(clippy::too_many_arguments)]
async fn search_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    trx: &Trx,
    pb: &mut Prebuilt,
    mode: SrchMode,
    match_mode: MatchMode,
    direction: CurOp,
) -> Outcome {
    match search_mtr(io, rt, trx, pb, mode, match_mode, direction).await {
        Ok(o) => o,
        Err(e) => {
            // lock_wait_or_error
            let def = &pb.table.indexes[pb.index].def;
            // An error after the page latch was released (a failed page
            // read, e.g. of a dropped tablespace) leaves nothing to store.
            if io.page_latch(pb.pcur.page()).is_some() {
                let _ = pb.pcur.store_position(io, def).await;
            }
            Outcome::Error(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn search_mtr<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    trx: &Trx,
    pb: &mut Prebuilt,
    mode: SrchMode,
    match_mode: MatchMode,
    direction: CurOp,
) -> Result<Outcome, DbErr> {
    if pb.resume.is_none()
        && pb.index_usable
        && direction != CurOp::MoveTo
        && direction == pb.row_cache.direction
        && !pb.row_cache.is_empty()
    {
        // The row was fetched with an earlier one.
        pb.result = -1;
        pb.new_rec_locks = 0;
        return Ok(Outcome::Done(Ok(())));
    }
    let table = pb.table.clone();
    let index = &table.indexes[pb.index];
    let def = &index.def;
    let tuple = pb.search_tuple.clone();
    let key = SearchKey::new(index, &tuple)?;
    let iso = trx.isolation_level();
    let lock = pb.select_lock_type;
    let mut step = Step::RecLoop;
    // A descending scan is on a record without having been on the next one
    // before, whose lock would cover the gap between them.
    let mut gap_after = false;
    let st = match pb.resume {
        Some(st) => {
            // Back after a lock wait: process the record we waited for.
            let (_, same) =
                sel_restore_position(io, index, &mut pb.pcur, st.moves_up)
                    .await?;
            gap_after = !same;
            if iso == IsolationLevel::ReadCommitted && !same {
                pb.new_rec_locks = 0;
            }
            Resume { mode: pb.pcur.search_mode, ..st }
        }
        None => {
            pb.result = -1;
            if !pb.index_usable {
                return Ok(Outcome::Done(Err(DbErr::MissingHistory)));
            }
            pb.new_rec_locks = 0;
            let mut mode = mode.page_cur();
            if direction == CurOp::MoveTo {
                pb.row_cache.reset();
                pb.scan = ScanAhead::default();
            } else {
                if pb.row_cache.is_empty() {
                    pb.row_cache.direction = direction;
                }
                if direction != pb.row_cache.direction {
                    if !pb.row_cache.is_empty() {
                        // The reference asserts: no scrolling back over
                        // a filled cache.
                        return Ok(Outcome::Done(Err(DbErr::Error)));
                    }
                    pb.row_cache.reset();
                } else if pb.row_cache.fetch_in_progress() {
                    // The cache was not full when filled: no more rows.
                    return Ok(Outcome::Done(Err(DbErr::RecordNotFound)));
                }
                mode = pb.pcur.search_mode;
            }
            let unique_search = match_mode == MatchMode::Exact
                && index.is_unique()
                && tuple.n_fields == index.n_unique()
                && (index.is_clust() || !tuple_contains_null(&tuple));
            let mut unique_search_from_clust_index = false;
            if direction == CurOp::MoveTo && unique_search && index.is_clust()
            {
                mode = PAGE_CUR_GE;
                unique_search_from_clust_index = true;
                if lock == LockMode::None
                    && iso != IsolationLevel::ReadUncommitted
                    && let Some(view) = trx.read_view()
                {
                    // row_sel_try_search_shortcut_for_prebuilt
                    pb.pcur
                        .open_with_no_init(
                            io,
                            def,
                            key.tuple(),
                            key.page_cur_mode(PAGE_CUR_GE),
                            BTR_SEARCH_LEAF,
                        )
                        .await?;
                    let rec = pb.pcur.rec();
                    if page_rec_is_user_rec(rec) {
                        if !key.is_match(pb.pcur.up_match()) {
                            return Ok(Outcome::Done(Err(
                                DbErr::RecordNotFound,
                            )));
                        }
                        let r =
                            rec_copy(io, index, pb.pcur.page(), rec).await?;
                        if view
                            .changes_visible(row_get_rec_trx_id(&table, &r)?)
                        {
                            if r.is_deleted() {
                                return Ok(Outcome::Done(Err(
                                    DbErr::RecordNotFound,
                                )));
                            }
                            if match_mode == MatchMode::Exact {
                                pb.row_cache.add(r);
                            }
                            pb.result = 0;
                            return Ok(Outcome::Done(Ok(())));
                        }
                    }
                    io.commit().await?;
                }
            }
            let moves_up = match direction {
                CurOp::MoveTo => mode == PAGE_CUR_GE || mode == PAGE_CUR_G,
                CurOp::Next => true,
                CurOp::Prev => false,
            };
            let st = Resume {
                mode,
                match_mode,
                direction,
                unique_search,
                unique_search_from_clust_index,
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
                let (process, _) =
                    sel_restore_position(io, index, &mut pb.pcur, moves_up)
                        .await?;
                gap_after = process;
                if !process {
                    step = Step::NextRec;
                }
            } else if tuple.n_fields > 0 {
                pb.pcur
                    .open_with_no_init(
                        io,
                        def,
                        key.tuple(),
                        key.page_cur_mode(mode),
                        BTR_SEARCH_LEAF,
                    )
                    .await?;
                let rec = pb.pcur.rec();
                if !moves_up
                    && !page_rec_is_supremum(rec)
                    && st.set_also_gap_locks
                    && iso != IsolationLevel::ReadCommitted
                    && lock != LockMode::None
                {
                    // Lock the gap after the last record to prevent
                    // phantoms in descending scans.
                    let page = pb.pcur.page();
                    let next = page_rec_get_next(
                        io.page(page.space_id, page.page_no).await?,
                        rec,
                    )?;
                    set_rec_lock(io, rt, index, page, next, lock, LOCK_GAP)
                        .await?;
                }
            } else if mode == PAGE_CUR_G {
                pb.pcur
                    .open_at_index_side(io, true, def, BTR_SEARCH_LEAF)
                    .await?;
            } else if mode == PAGE_CUR_L {
                pb.pcur
                    .open_at_index_side(io, false, def, BTR_SEARCH_LEAF)
                    .await?;
            } else {
                return Ok(Outcome::Done(Err(DbErr::Error)));
            }
            if !pb.sql_stat_start {
                if trx.read_view().is_none() && lock == LockMode::None {
                    return Ok(Outcome::Done(Err(DbErr::Error)));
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
                let s = rt.lock_sys.lock_table(
                    0,
                    &trx_handle(rt.trx),
                    table.id(),
                    mode,
                )?;
                lock_status(s, &mut rt.wait)?;
                pb.sql_stat_start = false;
            }
            st
        }
    };
    let view = trx.read_view();
    let mut extra_clust = false;
    let err: Result<(), DbErr> = 'search: loop {
        if let Step::NextRec = step {
            pb.new_rec_locks = 0;
            if extra_clust {
                pb.pcur.store_position(io, def).await?;
                io.commit().await?;
                extra_clust = false;
                if sel_restore_position(io, index, &mut pb.pcur, st.moves_up)
                    .await?
                    .0
                {
                    gap_after = true;
                    step = Step::RecLoop;
                    continue;
                }
            }
            // From the first record of a page, the cursor goes to the last
            // record of the page before, and not to its supremum.
            gap_after = page_rec_is_infimum(pb.pcur.rec());
            let (page, up) = (pb.pcur.page(), st.moves_up);
            if gap_after && !up || up && page_rec_is_supremum(pb.pcur.rec()) {
                let i = pb.index;
                pb.scan.leaves(io, rt.sys, &table, i, page, up).await;
            }
            let moved = if st.moves_up {
                pb.pcur.move_to_next(io).await?
            } else {
                pb.pcur.move_to_prev(io, def).await?
            };
            if !moved {
                pb.pcur.store_position(io, def).await?;
                pb.result = -1;
                break 'search Err(if st.match_mode != MatchMode::Default {
                    DbErr::RecordNotFound
                } else {
                    DbErr::EndOfIndex
                });
            }
        }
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
                set_rec_lock(io, rt, index, page, rec, lock, LOCK_ORDINARY)
                    .await?;
            }
            continue;
        }
        if gap_after
            && !st.moves_up
            && st.set_also_gap_locks
            && iso != IsolationLevel::ReadCommitted
            && lock != LockMode::None
        {
            let next = page_rec_get_next(
                io.page(page.space_id, page.page_no).await?,
                rec,
            )?;
            set_rec_lock(io, rt, index, page, next, lock, LOCK_GAP).await?;
        }
        let r = rec_copy(io, index, page, rec).await;
        let Some(mut r) = unless_damaged(r, rt, index, page, rec)? else {
            continue;
        };
        let not_found = match st.match_mode {
            MatchMode::Exact => {
                let result = key.cmp_rec(&r);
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
                set_rec_lock(io, rt, index, page, rec, lock, LOCK_GAP).await?;
            }
            if !pb.row_cache.is_empty() {
                // The rows before this one were read ahead. The move after
                // the last of them goes to this one.
                if st.moves_up {
                    pb.pcur.move_to_prev(io, def).await?;
                } else {
                    pb.pcur.move_to_next(io).await?;
                }
            }
            pb.pcur.store_position(io, def).await?;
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
                    result = key.cmp_rec(&r);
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
            set_rec_lock(io, rt, index, page, rec, lock, lock_type).await?;
        } else if iso == IsolationLevel::ReadUncommitted {
            // The latest version is read.
        } else if index.is_clust() {
            let view = view.as_deref().ok_or(DbErr::Error)?;
            if !view.changes_visible(row_get_rec_trx_id(&table, &r)?) {
                #[cfg(all(test, innodb_shuttle))]
                if bug_is_planted(row0shuttle_tests::ROW_NOT_LATCHED) {
                    io.commit().await?;
                    test0shuttle_disk::pause(500).await;
                    io.latch_page(page, PageLatch::S).await?;
                }
                let v = row_vers_build_for_consistent_read(
                    rt.sys, &table, &r, view,
                )
                .await;
                match unless_damaged(v, rt, index, page, rec)?.flatten() {
                    Some(v) => r = v,
                    // The row did not exist in the read view.
                    None => continue,
                }
            }
        } else {
            let view = view.as_deref().ok_or(DbErr::Error)?;
            let max_trx_id = page_get_max_trx_id(
                io.page(page.space_id, page.page_no).await?,
            )
            .0;
            if !view.sec_rec_visible(max_trx_id) {
                if st.direction == CurOp::MoveTo && pb.row_cache.is_empty() {
                    pb.result = key.cmp_rec(&r);
                }
                requires_clust = true;
            }
        }
        if !requires_clust {
            if r.is_deleted() {
                if iso == IsolationLevel::ReadCommitted
                    && lock != LockMode::None
                {
                    unlock_for_client(io, rt, pb).await?;
                }
                if index.is_clust() && st.unique_search {
                    pb.result = -1;
                    break 'search Err(DbErr::RecordNotFound);
                }
                continue;
            } else if st.direction == CurOp::MoveTo && pb.row_cache.is_empty()
            {
                pb.result = key.cmp_rec(&r);
            }
        }
        let result_rec = if requires_clust
            || (!index.is_clust() && pb.need_to_access_clustered)
        {
            extra_clust = true;
            let c = get_clust_rec(io, rt, pb, &r, view.as_deref(), iso).await;
            let Some(c) = unless_damaged(c, rt, index, page, rec)?.flatten()
            else {
                continue;
            };
            if iso == IsolationLevel::ReadCommitted && lock != LockMode::None {
                pb.new_rec_locks = 2;
            }
            if c.is_deleted() {
                if iso == IsolationLevel::ReadCommitted
                    && lock != LockMode::None
                {
                    unlock_for_client(io, rt, pb).await?;
                }
                continue;
            }
            if pb.row_cache.is_empty() {
                // As in 1.0.6, the search tuple is compared with the
                // clustered index record.
                pb.result = key.cmp_clust(table.clust(), &c)?;
            }
            if pb.need_to_access_clustered { c } else { r }
        } else {
            if pb.row_cache.is_empty() {
                pb.result = key.cmp_rec(&r);
            }
            r
        };
        if (st.match_mode == MatchMode::Exact
            || pb.row_cache.n_cached >= pb.row_cache.n_size - 1)
            && lock == LockMode::None
            && !pb.clust_index_was_generated
            // Or the rows after this one could be others by then.
            && !trx.may_undo_a_part()
        {
            // Prefetch: a consistent read may fill the cache.
            pb.row_cache.add(result_rec);
            if !(st.unique_search || pb.row_cache.is_full()) {
                continue;
            }
        } else {
            if pb.row_cache.is_full() {
                return Err(DbErr::Corruption);
            }
            pb.row_cache.add(result_rec);
        }
        // got_row
        if !st.unique_search_from_clust_index || lock != LockMode::None {
            pb.pcur.store_position(io, def).await?;
        }
        break 'search Ok(());
    };
    // normal_return
    Ok(Outcome::Done(if pb.row_cache.n_cached > 0 { Ok(()) } else { err }))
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
    match pb.select_lock_type {
        LockMode::None => trx.start_to_read_if_not_started()?,
        _ => trx.start_if_not_started().await?,
    }
    pb.resume = None;
    let table = pb.table.clone();
    loop {
        let (out, wait): (Outcome, Option<LockWait>) = {
            let index = &table.indexes[pb.index];
            let mut io = env.io.read_of(&index.def).await?;
            let mut rt =
                RowTrx::new(trx, &env.sys, env.sys.lock_sys(), &table);
            let out = search_low(
                &mut io, &mut rt, trx, pb, mode, match_mode, direction,
            )
            .await;
            io.commit().await?;
            (out, rt.wait.take())
        };
        match out {
            Outcome::Done(r) => {
                pb.resume = None;
                return r;
            }
            Outcome::Error(DbErr::LockWait) => {
                // If the caller drops the search, a task takes the
                // dictionary latch again.
                let (env2, trx2) = (env.clone(), trx.clone());
                let wait =
                    trx.finish(async move { env2.suspend(&trx2, wait).await });
                if let Err(e) = wait.await {
                    pb.resume = None;
                    return Err(env.handle_error(trx, e, None).await);
                }
            }
            Outcome::Error(e) => {
                pb.resume = None;
                return Err(env.handle_error(trx, e, None).await);
            }
        }
    }
}
