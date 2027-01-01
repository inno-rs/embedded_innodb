//! Cursors: `ib_cursor_*` and the tuple constructors that take a cursor
//! (`ib_clust_read_tuple_create` and friends, `ib_tuple_get_cluster_key`).
//!
//! Positioning and row operations follow the C conventions: a move past
//! either end is `Err(DB_END_OF_INDEX)`, a failed search is
//! `Err(DB_RECORD_NOT_FOUND)`.

/// The outcome of [`Cursor::moveto`]: the search status and, whatever it
/// is, the comparison of the search key with the row the search ended on
/// (`-1`, `0` or `1`; 1.0.6 writes it to `*result` even when the search
/// fails).
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub struct MovetoOutcome {
    /// `ib_cursor_moveto`'s return code.
    pub status: Result<()>,
    /// 1.0.6's `*result`.
    pub result: i32,
}

impl MovetoOutcome {
    /// `Ok(result)` on success, else the error.
    pub fn into_result(self) -> Result<i32> {
        self.status.map(|()| self.result)
    }
}

use std::{
    borrow::Cow,
    cell::Cell,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock, atomic::Ordering},
    task::{Context, Poll, Waker},
};

use super::{
    ColAttr, ColMeta, ColType, DbErr, Engine, Error, LckMode, MatchMode,
    Result, SrchMode, TableId, TableSchema, Trx, Tuple, TupleKind,
    api0ddl::{Lookup, check_is_there, enter_dict, is_hidden, open_cached},
    api0eng::{EngineInner, TableMeta, not_yet},
    api0trx::lock_mode,
};
use crate::{
    btr::{
        btr0blob::ValueCopy,
        btr0cur::LastLeaf,
        btr0io::BtrIo,
        btr0pcur::{BtrPcur, PosState},
        btr0types::BTR_SEARCH_LEAF,
    },
    data::data0types::{DATA_CLIENT, DATA_FIXBINARY, DField, DTuple},
    innodb::innodb0types::DbErr as InnerErr,
    lock::{lock0trx::IsolationLevel, lock0types::LockMode},
    mtr::{mtr0env::Waits, mtr0stop::Stop},
    read::read0read::ReadView,
    row::{
        row0ext::ext_ref_is_empty,
        row0ins::{
            InsNode, Rest, row_insert_for_client, row_insert_from,
            row_try_insert,
        },
        row0row::row_get_rec_trx_id,
        row0sel::{
            CurOp, MatchMode as RowMatch, Prebuilt, SrchMode as RowSrch,
            row_merge_is_index_usable, row_search_for_client, row_try_search,
            try_read_again, wait_for,
        },
        row0trx::trx_handle,
        row0types::{
            RecCopy, RowIndex, RowTable, col_dtype, null_field, set_field,
            tuple_of,
        },
        row0upd::{Upd, UpdField, dfield_datas_are_binary_equal},
        row0updn::{
            RestOfDelete, UpdNode, row_try_change, row_update_for_client,
            row_update_from,
        },
        row0vers::{VersionWait, held_user_rec},
    },
    srv::Srv,
    trx::{
        trx0changes::Seen,
        trx0finish::Finish,
        trx0trx::{Trx as ITrx, TrxMoment},
        trx0types::{TrxSavept, TrxState as ITrxState},
    },
    ut::{
        ut0probe::probe,
        ut0sync::{AsyncMutexGuard, yield_now},
    },
};

/// A change of a row that has failed after its undo record was written, or
/// that isn't in all indexes yet. The transaction can't go on before
/// [`Cursor::end_change`]. If this is dropped, a task rolls the statement
/// back.
#[doc(hidden)]
#[must_use = "the statement has to end"]
pub struct HalfChange<'t> {
    rest: Finish<'t, ()>,
    /// It is given back after `rest`, which then already counts as unfinished.
    _turn: AsyncMutexGuard<'t, ()>,
}

/// What a [`HalfChange`] still has to do.
enum Left {
    /// The statement has failed.
    Failed(InnerErr),
    /// The row isn't in all indexes yet.
    Insert(InsNode),
    /// The row isn't deleted from all indexes yet.
    Delete(Box<UpdNode>),
}

impl Left {
    /// Does this, or rolls the statement back to `savept`.
    fn finish<'t>(
        self,
        trx: &'t Trx,
        t: &'t Arc<ITrx>,
        savept: TrxSavept,
    ) -> Finish<'t, ()> {
        probe!(locked, ChangeIsHalf {});
        let (engine, me) = (trx.engine.clone(), t.clone());
        t.finish_with(|| async move {
            let s = engine.started();
            let env = s.row_env();
            let e = match self {
                Left::Failed(e) => e,
                // The caller has heard of an error, or has given up.
                _ if me.is_abandoned() => InnerErr::Interrupted,
                Left::Insert(mut node) => {
                    row_insert_from(env, &me, &mut node, savept).await?;
                    let n = &s.stats.mine().rows_inserted;
                    n.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                Left::Delete(mut node) => {
                    row_update_from(env, &me, &mut node, savept).await?;
                    let n = &s.stats.mine().rows_deleted;
                    n.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
            };
            Err(env.handle_error(&me, e, Some(savept)).await)
        })
    }
}

/// The storage side of a cursor on a table of the engine.
pub(crate) struct Live {
    pub(crate) rt: Arc<RowTable>,
    pub(crate) pb: Prebuilt,
    /// The index whose records the row cache holds: the clustered index
    /// if the search that filled it had cluster access.
    pub(crate) cache_ix: usize,
    /// Whose rows the row cache holds.
    cached: Option<Cached>,
    /// The entry in the clustered index of the last row that
    /// [`Cursor::try_insert_row`] has inserted, and the leaf where it is. The
    /// next entry is made in the same memory.
    inserted: Option<(Vec<DTuple>, Option<LastLeaf>)>,
}

impl Live {
    /// Whether the rows that were read ahead are still what `t` has to see:
    /// it hasn't changed this table since, and has undone nothing. In a table
    /// that was truncated since then, there are none
    /// ([`Cursor::follow_truncate`]).
    fn are_rows_valid(&self, t: &ITrx) -> bool {
        self.cached.is_some_and(|c| {
            !t.has_undone_since(c.n_undone)
                && !t.has_changed_since(self.rt.dict.id, c.then)
        })
    }

    /// Whether the table was truncated since the cursor has opened it, or gone
    /// on with its new id ([`Cursor::follow_truncate`]).
    fn is_truncated(&self) -> bool {
        let table = &self.rt.dict;
        table.shared.truncated_id().is_some_and(|id| id != table.id)
    }
}

/// The state of the transaction in which a search has filled the row cache.
#[derive(Clone, Copy)]
struct Cached {
    /// [`ITrx::n_undone`].
    n_undone: u64,
    /// [`ITrx::now`]. (Another transaction attached to the cursor removes all
    /// of this.)
    then: TrxMoment,
    /// Whether the search has locked the row.
    is_locked: bool,
    /// What [`Cursor::try_move`] saw before it last found everything in order.
    /// As long as it is the same, it is still in order (`trx0changes`), also
    /// for [`Cursor::try_read_row`], which asks for less.
    checked: Option<Seen>,
}

impl Cached {
    fn new(t: &ITrx, is_locked: bool) -> Self {
        Cached {
            n_undone: t.n_undone(),
            then: t.now(),
            is_locked,
            checked: None,
        }
    }
}

thread_local! {
    /// Whether this thread is in [`poll_at_once`].
    static AT_ONCE: Cell<bool> = const { Cell::new(false) };
}

/// Polls `f` once, outside of the runtime. For the C interface, whose threads
/// enter that only for a call that has to wait. A call of a cursor that has to
/// is pending before it needs a runtime or takes anything, and nothing wakes it:
/// the caller has to poll it again, in the runtime.
#[doc(hidden)]
pub fn poll_at_once<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            AT_ONCE.set(self.0);
        }
    }
    let _reset = Reset(AT_ONCE.replace(true));
    f.poll(&mut Context::from_waker(Waker::noop()))
}

/// The end of [`poll_at_once`], if this is in it.
pub(super) async fn enter_runtime() {
    if AT_ONCE.get() {
        yield_now().await;
    }
}

/// How `read_tuple` gets the row.
enum Source {
    /// From the copy.
    Copy,
    /// It searches the row again, and reads it as it is now, or as the view
    /// sees it.
    Again(Option<Arc<ReadView>>),
}

/// `ib_crsr_t`: a cursor on one index of one table, optionally attached
/// to a transaction it borrows. Dropping it is `ib_cursor_close`.
pub struct Cursor<'t> {
    pub(crate) engine: Arc<EngineInner>,
    pub(crate) trx: Option<&'t Trx>,
    pub(crate) table: Arc<TableMeta>,
    /// Index into `table.indexes` (0 = clustered).
    pub(crate) index: usize,
    pub(crate) match_mode: MatchMode,
    pub(crate) lock_mode: LckMode,
    pub(crate) cluster_access: bool,
    pub(crate) simple_select: bool,
    pub(crate) positioned: bool,
    /// Whether the last transaction attached reads as of a past LSN.
    past: bool,
    /// The transaction whose last search with this cursor has found a row
    /// and X-locked it.
    locked_by: Option<u64>,
    /// `None` for a detached cursor (no storage).
    pub(crate) live: Option<Live>,
    /// The columns of the rows and of the keys of the clustered index, which
    /// the tuples of this cursor share. The cursors of a table don't share
    /// them: their threads would wait for each other at the counter of the
    /// `Arc` whenever one of them makes or deletes a tuple.
    pub(crate) row_cols: OnceLock<Arc<[ColMeta]>>,
    pub(crate) key_cols: OnceLock<Arc<[ColMeta]>>,
}

impl Cursor<'static> {
    /// A cursor on the clustered index of a table that exists only as
    /// `schema` (with id `table_id`), not in storage, and with no
    /// transaction. The tuple constructors and the other calls that need
    /// no storage work; row operations return `DB_UNSUPPORTED`. Used by
    /// the C ABI tests (`innodb-capi`) to reach the tuple functions before
    /// tables can be opened. Not part of the supported API.
    #[doc(hidden)]
    pub fn detached(
        engine: &Engine,
        table_id: TableId,
        schema: TableSchema,
    ) -> Cursor<'static> {
        let table = Arc::new(TableMeta::new(table_id, schema));
        Cursor::new(engine.inner.clone(), None, table, 0)
    }
}

fn row_srch(mode: SrchMode) -> RowSrch {
    match mode {
        SrchMode::G => RowSrch::G,
        SrchMode::Ge => RowSrch::Ge,
        SrchMode::L => RowSrch::L,
        SrchMode::Le => RowSrch::Le,
    }
}

fn row_match(mode: MatchMode) -> RowMatch {
    match mode {
        MatchMode::Closest => RowMatch::Default,
        MatchMode::Exact => RowMatch::Exact,
        MatchMode::ExactPrefix => RowMatch::ExactPrefix,
    }
}

/// `ib_btr_cursor_is_positioned`.
fn pcur_is_positioned(p: &BtrPcur) -> bool {
    p.is_stored()
        && matches!(
            p.pos_state,
            PosState::IsPositioned | PosState::WasPositioned
        )
}

impl<'t> Cursor<'t> {
    pub(crate) fn new(
        engine: Arc<EngineInner>,
        trx: Option<&'t Trx>,
        table: Arc<TableMeta>,
        index: usize,
    ) -> Cursor<'t> {
        Cursor {
            engine,
            trx,
            table,
            index,
            match_mode: MatchMode::Closest,
            lock_mode: LckMode::None,
            cluster_access: false,
            simple_select: false,
            positioned: false,
            past: trx.is_some_and(|t| t.as_of_lsn().is_some()),
            locked_by: None,
            live: None,
            row_cols: OnceLock::new(),
            key_cols: OnceLock::new(),
        }
    }

    /// `ib_create_cursor`: a cursor on index `index` of the engine's
    /// table `rt`.
    pub(crate) fn open(
        engine: Arc<EngineInner>,
        trx: Option<&'t Trx>,
        rt: Arc<RowTable>,
        index: usize,
    ) -> Result<Cursor<'t>> {
        let meta = rt.meta()?.clone();
        // dict_table_increment_handle_count: a DROP TABLE waits in the
        // background drop list until the cursor is closed.
        rt.dict.shared.inc_handles();
        let mut c = Cursor::new(engine, trx, meta, index);
        let mut pb = Prebuilt::new(rt.clone(), index);
        // `row_prebuilt_create` leaves the index unusable until a
        // transaction is attached; `ib_create_cursor` then checks it
        // against the transaction's read view, before assigning one.
        pb.index_usable = false;
        c.live = Some(Live {
            pb,
            rt,
            cache_ix: index,
            cached: None,
            inserted: None,
        });
        if let Some(t) = trx {
            c.update_index_usable(t);
            c.assign_read_view(t);
        }
        Ok(c)
    }

    /// `prebuilt->index_usable = row_merge_is_index_usable(trx, index)`.
    fn update_index_usable(&mut self, trx: &Trx) {
        let Ok(t) = trx.itrx() else { return };
        if let Some(l) = &mut self.live {
            let index = &l.rt.indexes[self.index].dict;
            l.pb.index_usable = row_merge_is_index_usable(t, index);
        }
    }

    /// `trx_assign_read_view` of an attached transaction. Not if another
    /// handle ends it: nothing can be read then, and purge would wait.
    fn assign_read_view(&self, trx: &Trx) {
        if let Ok(t) = trx.itrx() {
            let _ = t.assign_read_view_unless(|| trx.is_handed_over());
        }
    }

    /// Table id of the cursor's table.
    pub fn table_id(&self) -> TableId {
        self.table.id
    }

    /// Name of the index the cursor is on.
    pub fn index_name(&self) -> &str {
        &self.table.indexes[self.index].name
    }

    /// True if the cursor is on the clustered index.
    pub fn is_clustered(&self) -> bool {
        self.index == 0
    }

    /// `ib_cursor_open_index_using_name`: a cursor on another index of the
    /// same table sharing this cursor's transaction. `DB_TABLE_NOT_FOUND`
    /// if the table has no index with that name (compared exactly, as
    /// 1.0.6 does; a detached cursor ignores case). As in 1.0.6, which
    /// walks the cached table's index list, the table's current indexes
    /// are searched: an index created after this cursor was opened is
    /// found, and one dropped since is not.
    pub async fn open_index_using_name(
        &self,
        name: &str,
    ) -> Result<Cursor<'t>> {
        let not_found = || {
            Error::with_context(
                DbErr::TableNotFound,
                format!("no index {name:?}"),
            )
        };
        let Some(l) = &self.live else {
            let index = self
                .table
                .indexes
                .iter()
                .position(|i| i.name.eq_ignore_ascii_case(name))
                .ok_or_else(not_found)?;
            return Ok(Cursor::new(
                self.engine.clone(),
                self.trx,
                self.table.clone(),
                index,
            ));
        };
        // As in 1.0.6 the dictionary mutex covers the lookup and the new
        // table handle (it is already held under the X schema latch), so
        // DDL in progress is not seen half done. If there is none, the mutex
        // isn't needed.
        let srv = self.engine.srv()?;
        let id = || l.rt.dict.shared.truncated_id().unwrap_or(l.rt.dict.id);
        let cached = open_cached(srv, self.trx, Lookup::Id(id())).await?;
        let _entered;
        let rt = match &cached {
            Some((rt, _handle)) => rt.clone(),
            None => {
                enter_runtime().await;
                _entered = enter_dict(srv, self.trx).await?;
                // The open cursor keeps the table in the cache (its handle
                // count), so it is normally there; if not, the cursor's view
                // is used.
                srv.refresh_row_table(id()).unwrap_or_else(|| l.rt.clone())
            }
        };
        let index = rt
            .indexes
            .iter()
            .position(|i| {
                i.dict.name == name
                    && !i.is_dropped()
                    && !is_hidden(srv, self.trx, i.dict.trx_id)
            })
            .ok_or_else(not_found)?;
        Cursor::open(self.engine.clone(), self.trx, rt, index)
    }

    /// `ib_cursor_reset`: detaches the transaction and resets the
    /// statement state (`row_prebuilt_reset`): the lock mode, the cluster
    /// access and the simple-select flag are cleared, the position is
    /// kept.
    pub async fn reset(&mut self) -> Result<()> {
        self.trx = None;
        self.reset_prebuilt();
        Ok(())
    }

    /// `ib_cursor_close`.
    pub async fn close(self) -> Result<()> {
        Ok(())
    }

    /// `ib_cursor_attach_trx`: resets the statement state as
    /// [`Self::reset`] does and attaches `trx`. 1.0.6 asserts that no
    /// transaction is attached; here that is `DB_ERROR`.
    ///
    /// If this or the last transaction reads as of a past LSN, the
    /// position is not kept: it and the rows read ahead are of another
    /// state of the table.
    pub fn attach_trx(&mut self, trx: &'t Trx) -> Result<()> {
        if self.trx.is_some() {
            return Err(Error::with_context(
                DbErr::Error,
                "cursor already has a trx",
            ));
        }
        if self.live.is_some() {
            trx.require_engine(self.engine.srv()?)?;
        }
        let past = trx.as_of_lsn().is_some();
        if self.past || past {
            self.clear_prebuilt();
        }
        self.past = past;
        self.reset_prebuilt();
        self.trx = Some(trx);
        if let Some(l) = &mut self.live {
            l.pb.sql_stat_start = true;
            l.cached = None;
            // row_prebuilt_update_trx, then trx_assign_read_view.
            self.update_index_usable(trx);
            self.assign_read_view(trx);
        }
        Ok(())
    }

    /// The transaction of a call that writes or locks.
    fn require_writable(&self) -> Result<&'t Trx> {
        let trx = self.require_trx()?;
        trx.require_writable()?;
        Ok(trx)
    }

    /// Goes on with the table under its new id if it was truncated since the
    /// cursor was opened, as 1.0.6 does, and returns whether it was. The
    /// position is gone. The current row can still be read if the cursor has
    /// a copy of all of it.
    fn follow_truncate(&mut self) -> Result<bool> {
        let Some(l) = &self.live else { return Ok(false) };
        #[cfg(all(test, innodb_shuttle))]
        if crate::tests::test0shuttle::bug_is_planted(
            super::api0shuttle_tests::TRUNCATE_OVERLOOKED,
        ) {
            return Ok(false);
        }
        let shared = &l.rt.dict.shared;
        let srv = self.engine.srv()?;
        let rt = loop {
            let id = match shared.truncated_id() {
                Some(id) if id != l.rt.dict.id => id,
                _ => return Ok(false),
            };
            // If the index was dropped since then, or the table and its trees,
            // the cursor stays on the old id, which gives an error. A table
            // whose trees are still there can be read, as by a cursor that
            // has it open: the next TRUNCATE may not be committed yet.
            let gone = || Error::new(DbErr::TableNotFound);
            let rt = srv.refresh_row_table(id).ok_or_else(gone)?;
            rt.dict.shared.inc_handles();
            // Whoever truncates it again takes it out of the cache before
            // looking at the handles.
            if srv.dict.table_get_on_id_in_cache(id).is_some() {
                break rt;
            }
            #[cfg(all(test, innodb_shuttle))]
            if crate::tests::test0shuttle::bug_is_planted(
                super::api0shuttle_tests::HANDLE_KEPT,
            ) {
                continue;
            }
            rt.dict.shared.dec_handles();
        };
        // Another index can have got the name since then.
        let index = &l.rt.indexes[self.index].dict;
        let Some(index) =
            rt.indexes.iter().position(|i| i.dict.is_defined_as(index))
        else {
            rt.dict.shared.dec_handles();
            return Err(Error::new(DbErr::TableNotFound));
        };
        self.index = index;
        self.locked_by = None;
        let l = self.live()?;
        l.inserted = None;
        let old = std::mem::replace(&mut l.rt, rt);
        old.dict.shared.dec_handles();
        self.table = l.rt.meta()?.clone();
        let l = self.live()?;
        let search_tuple = l.pb.search_tuple.clone();
        let mut row_cache = l.pb.row_cache.clone();
        if row_cache.get().is_some_and(RecCopy::any_ext) {
            row_cache.reset();
        }
        row_cache.keep_copy_of_current();
        if l.cache_ix != 0 {
            l.cache_ix = index;
        }
        self.clear_prebuilt();
        if let Some(trx) = self.trx {
            // The index may have been created after the view was opened.
            self.update_index_usable(trx);
        }
        let l = self.live()?;
        l.pb.search_tuple = search_tuple;
        l.pb.row_cache = row_cache;
        Ok(true)
    }

    /// Whether a read was right, called before and after it: the index may
    /// have been dropped or the table truncated, and the pages belong to
    /// another index. For a read as of a past LSN, the rows may also have gone
    /// in a TRUNCATE since then. Read views know nothing of either.
    fn check_read(&self, srv: &Srv, trx: &Trx) -> Result<()> {
        probe!(locked, ReadIsChecked {});
        let Some(l) = &self.live else { return Ok(()) };
        let table = &l.rt.dict;
        if l.pb.select_lock_type != LockMode::None {
            check_is_there(srv, table.id, &table.shared)?;
        }
        // Only a transaction as of a past LSN has one to ask for.
        match self.past.then(|| trx.as_of_lsn()).flatten() {
            Some(lsn) if table.shared.truncate_lsn() > lsn => {
                return Err(Error::with_context(
                    DbErr::MissingHistory,
                    "the table was truncated after the LSN",
                ));
            }
            // The trees of a table that was dropped or truncated stay as they
            // are until this cursor is closed.
            _ if !table.shared.index_dropped() => return Ok(()),
            _ => {}
        }
        let index = l.rt.indexes[self.index].dict.id;
        let now = srv.dict.table_get_on_id_in_cache(table.id);
        match now.as_ref().and_then(|t| t.index_on_id(index)) {
            Some(i) if !i.to_be_dropped => Ok(()),
            _ => Err(Error::new(DbErr::TableNotFound)),
        }
    }

    fn require_trx(&self) -> Result<&'t Trx> {
        // 1.0.6 asserts a started trx on row operations.
        self.trx.ok_or_else(|| {
            Error::with_context(DbErr::Error, "no trx attached")
        })
    }

    /// The engine, for a call with the transaction `trx`, which has the same
    /// one as the cursor. It is borrowed from there, so that the cursor can
    /// change meanwhile.
    fn srv_of(&self, trx: &'t Trx) -> Result<&'t Arc<Srv>> {
        let srv = trx.engine.srv()?;
        debug_assert!(
            self.engine.srv.as_ref().is_none_or(|s| Arc::ptr_eq(s, srv))
        );
        Ok(srv)
    }

    /// Whether the table changed under the cursor (dropped, truncated or
    /// rebuilt by DDL after the cursor was opened).
    fn is_stale(&self, srv: &Srv) -> bool {
        let Some(l) = &self.live else { return false };
        match srv.row_table(l.rt.id()) {
            Some(rt) => !Arc::ptr_eq(&rt.dict, &l.rt.dict),
            None => srv.dict.table_get_on_id_in_cache(l.rt.id()).is_none(),
        }
    }

    /// An error of a row operation: one caused by DDL on the table after
    /// the cursor was opened (its old tablespace is gone, possibly while
    /// the DDL is still running) is `DB_TABLE_NOT_FOUND`, as for a table
    /// that does not exist.
    fn op_err(
        &self,
        srv: &Srv,
        e: crate::innodb::innodb0types::DbErr,
    ) -> Error {
        let e = Error::from(e);
        if e.code() == DbErr::TablespaceDeleted
            || (e.code() == DbErr::Error && self.is_stale(srv))
        {
            return Error::new(DbErr::TableNotFound);
        }
        e
    }

    fn live(&mut self) -> Result<&mut Live> {
        self.live.as_mut().ok_or_else(|| {
            Error::unsupported("no storage: the cursor is detached")
        })
    }

    /// `ib_cursor_insert_row`: inserts a row tuple.
    /// Errors include `DB_DATA_MISMATCH` (NULL in a NOT NULL column),
    /// `DB_DUPLICATE_KEY`, lock errors, and `DB_TOO_BIG_RECORD` if the part of
    /// the row that must stay in its page is too long.
    pub async fn insert_row(&mut self, row: &Tuple) -> Result<()> {
        // The short way never waits, so the thread would stay with this task.
        tokio::task::coop::consume_budget().await;
        match self.try_insert_row(row) {
            Some(Ok(())) => {
                probe!(step);
                Ok(())
            }
            Some(Err(half)) => self.end_change(half).await,
            None => self.insert_row_waiting(row).await,
        }
    }

    /// [`Self::insert_row`], if that takes no waiting and no read. `None`: go
    /// on with [`Self::insert_row_waiting`]. After an error, go on with
    /// [`Self::end_change`].
    #[doc(hidden)]
    pub fn try_insert_row(
        &mut self,
        row: &Tuple,
    ) -> Option<std::result::Result<(), HalfChange<'t>>> {
        let trx = self.require_writable().ok()?;
        let t = trx.itrx().ok()?;
        #[cfg(all(test, innodb_shuttle))]
        let was_ready = trx.is_ready();
        let turn = t.try_turn()?;
        // Not before the turn: another handle can end the transaction then.
        let is_ready = trx.is_ready();
        #[cfg(all(test, innodb_shuttle))]
        let is_ready = match crate::tests::test0shuttle::bug_is_planted(
            super::api0shuttle_tests::READY_BEFORE_TURN,
        ) {
            true => was_ready,
            false => is_ready,
        };
        if !is_ready {
            return None;
        }
        self.follow_truncate().ok()?;
        let srv = self.engine.srv_to_change().ok()?;
        let running = srv.trx_sys.begin_read().ok()?;
        let live = self.live.as_mut()?;
        let table = &live.rt;
        // If this returns `None`, the memory is given back. The row may be a
        // very long one.
        let (mut entries, mut last) = live.inserted.take().unwrap_or_default();
        // If it panics, the transaction has failed before `turn` is given back.
        let r = t.run_part(|| {
            let r = row_try_insert(
                srv.row_env(),
                t,
                table,
                |i| col_of(table, i, row).ok(),
                &mut entries,
                &mut last,
            )?;
            live.inserted = Some((entries, last));
            let (left, savept) = match r {
                Ok(None) => {
                    let n = &srv.stats.mine().rows_inserted;
                    n.fetch_add(1, Ordering::Relaxed);
                    return Some(Ok(()));
                }
                Ok(Some(Rest { index_pos, savept })) => {
                    let (rt, id) = (table.clone(), t.id());
                    let left = match row_of(table, row) {
                        Ok(r) => {
                            Left::Insert(InsNode::rest(rt, r, index_pos, id))
                        }
                        Err(_) => Left::Failed(InnerErr::Error),
                    };
                    (left, savept)
                }
                Err((e, savept)) => (Left::Failed(e), savept),
            };
            Some(Err(left.finish(trx, t, savept)))
        })?;
        // A shutdown waits for the rest before it stops to wait for this.
        drop(running);
        Some(r.map_err(|rest| HalfChange { rest, _turn: turn }))
    }

    /// The end of a change that [`Self::try_insert_row`],
    /// [`Self::try_update_row`] or [`Self::try_delete_row`] has begun: does the
    /// rest, or rolls the statement back and returns the error.
    #[doc(hidden)]
    pub async fn end_change(&mut self, half: HalfChange<'t>) -> Result<()> {
        enter_runtime().await;
        let HalfChange { rest, _turn } = half;
        #[cfg(all(test, innodb_shuttle))]
        let _turn = (!crate::tests::test0shuttle::bug_is_planted(
            super::api0shuttle_tests::HALF_WITHOUT_TURN,
        ))
        .then_some(_turn);
        match rest.await {
            Ok(()) => Ok(()),
            Err(e) => Err(self.op_err(self.engine.srv()?, e)),
        }
    }

    /// [`Self::insert_row`] after [`Self::try_insert_row`] has returned
    /// `None`.
    #[doc(hidden)]
    pub async fn insert_row_waiting(&mut self, row: &Tuple) -> Result<()> {
        enter_runtime().await;
        let trx = self.require_writable()?;
        let _turn = trx.statement().await?;
        self.follow_truncate()?;
        let mut node = InsNode::new(self.live()?.rt.clone());
        let srv = self.engine.srv_to_change()?;
        node.row = row_of(&node.table, row)?;
        srv.trx_sys.delay_dml_if_needed().await;
        let id = node.table.id();
        if srv.row_table(id).is_none()
            && srv.dict.table_get_on_id_in_cache(id).is_none()
        {
            return Err(Error::new(DbErr::TableNotFound));
        }
        let (engine, t) = (trx.engine.clone(), trx.itrx()?.clone());
        trx.itrx()?
            .finish_with(|| async move {
                let s = engine.started();
                s.trx_sys.check_open()?;
                if !node.table.clust().is_unique() {
                    node.row_id = Some(s.new_row_id().await?);
                }
                row_insert_for_client(s.row_env(), &t, &mut node).await
            })
            .await
            .map_err(|e| self.op_err(srv, e))?;
        srv.stats.mine().rows_inserted.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// The persistent cursor on the clustered record the cursor is on:
    /// its own on the clustered index, the clustered one with cluster
    /// access, else `DB_ERROR`.
    fn clust_pcur(&mut self) -> Result<BtrPcur> {
        self.require_clustered_access()?;
        let index = self.index;
        let l = self.live()?;
        l.pb.forget_ahead();
        if index == 0 || l.pb.need_to_access_clustered {
            Ok(l.pb.clust_position())
        } else {
            Err(Error::with_context(
                DbErr::Error,
                "secondary cursor without cluster access",
            ))
        }
    }

    /// The node that changes the row the cursor is on, which it X-locks if
    /// the cursor hasn't.
    fn change_node(&mut self, trx: &ITrx) -> Result<UpdNode> {
        let pcur = self.clust_pcur()?;
        let locked = self.locked_by == Some(trx.id())
            && trx.state() == ITrxState::Active;
        let mut node = UpdNode::new(self.live()?.rt.clone());
        node.has_clust_rec_x_lock = locked;
        node.set_position(&pcur).map_err(|_| DbErr::RecordNotFound)?;
        Ok(node)
    }

    /// `ib_cursor_update_row`: updates the row the cursor is on from `old`
    /// to `new`. `DB_ERROR` on a secondary index without cluster access.
    ///
    /// If the cursor has read the row without an X lock, this takes it, and
    /// may wait. Others may have changed the row since it was read: only the
    /// columns that differ between `old` and `new` are set, and the others
    /// keep their current values. `DB_RECORD_NOT_FOUND` if the row is gone or
    /// has another key, also if the transaction has done that itself. (1.0.6
    /// relies on the caller for the lock, and brings back a row that the
    /// transaction has deleted.)
    /// `DB_TOO_BIG_RECORD` as in [`Self::insert_row`].
    pub async fn update_row(
        &mut self,
        old: &Tuple,
        new: &Tuple,
    ) -> Result<()> {
        // As in `insert_row`.
        tokio::task::coop::consume_budget().await;
        match self.try_update_row(old, new) {
            Some(Ok(())) => {
                probe!(step);
                Ok(())
            }
            Some(Err(half)) => self.end_change(half).await,
            None => self.update_row_waiting(old, new).await,
        }
    }

    /// [`Self::update_row`], if that takes no waiting and no read, as
    /// [`Self::try_insert_row`].
    pub(crate) fn try_update_row(
        &mut self,
        old: &Tuple,
        new: &Tuple,
    ) -> Option<std::result::Result<(), HalfChange<'t>>> {
        self.try_change(Some((old, new)))
    }

    /// Updates the row the cursor is on, or deletes it without tuples, if that
    /// takes no waiting and no read.
    fn try_change(
        &mut self,
        tuples: Option<(&Tuple, &Tuple)>,
    ) -> Option<std::result::Result<(), HalfChange<'t>>> {
        let trx = self.require_writable().ok()?;
        let t = trx.itrx().ok()?;
        let turn = t.try_turn()?;
        // Not before the turn: another handle can end the transaction then.
        if !trx.is_ready() || self.index != 0 {
            return None;
        }
        self.follow_truncate().ok()?;
        let srv = self.engine.srv_to_change().ok()?;
        let running = srv.trx_sys.begin_read().ok()?;
        let l = self.live.as_mut()?;
        l.pb.forget_ahead();
        let update = match tuples {
            Some((old, new)) => Some(changes_of(&l.rt, old, new).ok()?),
            None if l.pb.row_cache.get().is_some_and(|r| r.is_deleted()) => {
                return None;
            }
            None => None,
        };
        let (env, update) = (srv.row_env(), update.as_ref());
        // As in `try_insert_row`.
        let r = t.run_part(|| {
            let (left, savept) =
                match row_try_change(env, t, &l.rt, &l.pb.pcur, update)? {
                    Ok(None) => {
                        let stats = srv.stats.mine();
                        let n = match update {
                            Some(_) => &stats.rows_updated,
                            None => &stats.rows_deleted,
                        };
                        n.fetch_add(1, Ordering::Relaxed);
                        return Some(Ok(()));
                    }
                    Ok(Some(RestOfDelete { row, rest })) => {
                        let Rest { index_pos, savept } = rest;
                        let (rt, id) = (l.rt.clone(), t.id());
                        let node =
                            UpdNode::rest_of_delete(rt, row, index_pos, id);
                        (Left::Delete(Box::new(node)), savept)
                    }
                    Err((e, savept)) => (Left::Failed(e), savept),
                };
            Some(Err(left.finish(trx, t, savept)))
        })?;
        drop(running);
        Some(r.map_err(|rest| HalfChange { rest, _turn: turn }))
    }

    /// [`Self::update_row`] after [`Self::try_update_row`] has returned
    /// `None`.
    pub(crate) async fn update_row_waiting(
        &mut self,
        old: &Tuple,
        new: &Tuple,
    ) -> Result<()> {
        enter_runtime().await;
        let trx = self.require_writable()?;
        let _turn = trx.statement().await?;
        self.follow_truncate()?;
        self.require_clustered_access()?;
        let rt = self.live()?.rt.clone();
        let update = changes_of(&rt, old, new)?;
        let mut node = self.change_node(trx.itrx()?)?;
        node.update = update;
        let srv = trx.engine.srv_to_change()?;
        srv.trx_sys.delay_dml_if_needed().await;
        update_or_delete(&trx.engine, trx.itrx()?, node)
            .await
            .map_err(|e| self.op_err(srv, e))?;
        srv.stats.mine().rows_updated.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// `ib_cursor_delete_row`: delete-marks the row the cursor is on.
    /// `DB_RECORD_NOT_FOUND` if not positioned, or as in
    /// [`Self::update_row`], which locks the row in the same way.
    pub async fn delete_row(&mut self) -> Result<()> {
        // As in `insert_row`.
        tokio::task::coop::consume_budget().await;
        match self.try_delete_row() {
            Some(Ok(())) => {
                probe!(step);
                Ok(())
            }
            Some(Err(half)) => self.end_change(half).await,
            None => self.delete_row_waiting().await,
        }
    }

    /// [`Self::delete_row`], if that takes no waiting and no read, as
    /// [`Self::try_insert_row`].
    pub(crate) fn try_delete_row(
        &mut self,
    ) -> Option<std::result::Result<(), HalfChange<'t>>> {
        self.try_change(None)
    }

    /// [`Self::delete_row`] after [`Self::try_delete_row`] has returned
    /// `None`.
    pub(crate) async fn delete_row_waiting(&mut self) -> Result<()> {
        enter_runtime().await;
        let trx = self.require_writable()?;
        let _turn = trx.statement().await?;
        self.follow_truncate()?;
        let pcur = self.clust_pcur()?;
        if !pcur_is_positioned(&pcur) {
            return Err(Error::new(DbErr::RecordNotFound));
        }
        let srv = trx.engine.srv_to_change()?;
        let l = self.live()?;
        let rt = l.rt.clone();
        let deleted = match l.pb.row_cache.get() {
            Some(rec) => rec.is_deleted(),
            None => {
                let mut p = pcur.clone();
                match read_at(srv, &rt, 0, &mut p).await? {
                    Some(rec) => rec.is_deleted(),
                    None => true,
                }
            }
        };
        if deleted {
            return Err(Error::new(DbErr::RecordNotFound));
        }
        let mut node = self.change_node(trx.itrx()?)?;
        node.is_delete = true;
        srv.trx_sys.delay_dml_if_needed().await;
        update_or_delete(&trx.engine, trx.itrx()?, node)
            .await
            .map_err(|e| self.op_err(srv, e))?;
        srv.stats.mine().rows_deleted.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn require_clustered_access(&self) -> Result<()> {
        let need = self
            .live
            .as_ref()
            .map_or(self.cluster_access, |l| l.pb.need_to_access_clustered);
        if self.index != 0 && !need {
            return Err(Error::with_context(
                DbErr::Error,
                "secondary cursor without cluster access",
            ));
        }
        Ok(())
    }

    /// `ib_cursor_read_row`: copies the current row into `row`.
    /// `DB_RECORD_NOT_FOUND` if the cursor is not on a row (never
    /// positioned, or a search or move failed).
    ///
    /// The row comes from the row cache, or else from the cursor's
    /// position: on a secondary index with cluster access a row tuple
    /// gets the clustered record. A row tuple is filled by column number,
    /// a key tuple by field position. 1.0.6 decodes the record with the
    /// layout of the tuple's index, which is undefined when the record is
    /// of another index (a clustered row tuple read through a secondary
    /// cursor without cluster access, a secondary row tuple with cluster
    /// access); here the record is decoded with its own index.
    ///
    /// READ UNCOMMITTED searches a row with long columns in other pages again,
    /// and returns it as it is now: all columns are from one version, which
    /// can be newer than the one that the search found. The other levels do
    /// so if the row was a version of the transaction itself, and it has
    /// undone something since the search, or if the cursor has another
    /// transaction now. They return what the transaction may see. If the row
    /// is gone, that is `DB_RECORD_NOT_FOUND`. 1.0.6 can return the value of
    /// another row then. The position of the cursor stays the same.
    pub async fn read_row(&mut self, row: &mut Tuple) -> Result<()> {
        match self.try_read_row(row) {
            Some(r) => r,
            None => self.read_row_waiting(row).await,
        }
    }

    /// [`Self::read_row`], if the row is in the row cache with all its values,
    /// and nothing has happened that makes it old. `None`: go on with
    /// [`Self::read_row_waiting`].
    #[doc(hidden)]
    pub fn try_read_row(&mut self, row: &mut Tuple) -> Option<Result<()>> {
        let trx = self.trx?;
        if let Some(r) = self.try_read_checked(trx, row) {
            return Some(r);
        }
        if !trx.is_ready() {
            return None;
        }
        let srv = self.srv_of(trx).ok()?;
        self.follow_truncate().ok()?;
        let l = self.live.as_ref()?;
        let (rec, ix) = (l.pb.current()?, l.cache_ix);
        if rec.any_ext() || rec.is_deleted() && !self.past {
            return None;
        }
        let t = trx.itrx().ok()?;
        let c = l.cached.filter(|c| c.then.n_starts == t.n_starts())?;
        // It could be a version of this transaction that has been undone.
        if t.has_undone_since(c.n_undone) {
            return None;
        }
        let r = copy_columns(&l.rt.indexes[ix], rec, row);
        if t.has_undone_since(c.n_undone) {
            // In the meantime, by another task.
            return None;
        }
        Some(self.check_read(srv, trx).and(r))
    }

    /// The usual case of [`Self::try_read_row`]: nothing has changed since
    /// [`Self::try_move`] has found everything in order. The row is a copy that
    /// belongs to the cursor. So a shutdown can't free it, and a rollback that
    /// begins now can't change it.
    fn try_read_checked(
        &self,
        trx: &Trx,
        row: &mut Tuple,
    ) -> Option<Result<()>> {
        let l = self.live.as_ref()?;
        let checked = l.cached?.checked?;
        let sys = &trx.engine.srv.as_ref()?.trx_sys;
        let t = trx.itrx().ok()?;
        let rec = l.pb.current()?;
        if t.seen(sys) != checked || rec.any_ext() || rec.is_deleted() {
            return None;
        }
        Some(copy_columns(&l.rt.indexes[l.cache_ix], rec, row))
    }

    /// [`Self::read_row`] after [`Self::try_read_row`] has returned `None`.
    #[doc(hidden)]
    pub async fn read_row_waiting(&mut self, row: &mut Tuple) -> Result<()> {
        enter_runtime().await;
        let trx = self.require_trx()?;
        trx.ready().await?;
        self.follow_truncate()?;
        let past = self.past;
        let srv = self.srv_of(trx)?;
        let index = self.index;
        let l = self.live()?;
        let rt = l.rt.clone();
        let need_clust = index != 0 && l.pb.need_to_access_clustered;
        let is_cached = l.pb.row_cache.get().is_some();
        let cached = l.cached;
        let rec = if is_cached {
            let l = self.live.as_ref();
            l.and_then(|l| Some((Cow::Borrowed(l.pb.current()?), l.cache_ix)))
        } else if past || !pcur_is_positioned(&l.pb.pcur) {
            // The record at the position is as it is now, not as of a
            // past LSN; after a search that found a row it is cached.
            None
        } else {
            let (ix, p) = if need_clust && row.kind() == TupleKind::Row {
                (0, &mut l.pb.clust_pcur)
            } else {
                (index, &mut l.pb.pcur)
            };
            if !pcur_is_positioned(p) {
                None
            } else {
                match read_at(srv, &rt, ix, p).await {
                    Ok(r) => r.map(|r| (Cow::Owned(r), ix)),
                    Err(e) => {
                        let stale = e.code() == DbErr::TablespaceDeleted
                            || self.is_stale(srv);
                        return Err(if stale {
                            Error::new(DbErr::TableNotFound)
                        } else {
                            e
                        });
                    }
                }
            }
        };
        match rec {
            // The search found the row, but an entry of a secondary index
            // is as it is now: it may be delete-marked since. 1.0.6 does
            // not find the row then; a read as of a past LSN has to.
            Some((rec, ix)) if past || !rec.is_deleted() => {
                // A rollback may have freed the pages of the long columns of
                // the copy, and another value got them.
                let t = trx.itrx()?;
                let dirty = !past
                    && t.isolation_level() == IsolationLevel::ReadUncommitted;
                let n_starts = t.n_starts();
                let cached = cached.filter(|c| c.then.n_starts == n_starts);
                // Its view or lock protects what others have written.
                let is_own =
                    ix != 0 || row_get_rec_trx_id(&rt, &rec)? == t.id();
                let is_old = || {
                    is_cached
                        && cached.is_none_or(|c| {
                            is_own && t.has_undone_since(c.n_undone)
                        })
                };
                let mut r = Ok(());
                let mut again =
                    is_old() || rec.any_ext() && (dirty || !is_cached);
                if !again {
                    let from = Source::Copy;
                    r = read_tuple(srv, &rt, ix, &rec, from, false, row).await;
                    // In the meantime, by another task.
                    again = is_old();
                }
                if again {
                    let newest = dirty
                        || !is_cached
                        || cached.is_some_and(|c| c.is_locked);
                    let ended = || trx.is_handed_over();
                    let view = match newest {
                        true => None,
                        false => Some(t.assign_read_view_unless(ended)?),
                    };
                    let is_locked = cached.is_some_and(|c| c.is_locked);
                    let bare = view.is_none() && !is_locked;
                    let from = Source::Again(view);
                    r = read_tuple(srv, &rt, ix, &rec, from, bare, row).await;
                }
                self.check_read(srv, trx)?;
                r
            }
            _ => Err(Error::new(DbErr::RecordNotFound)),
        }
    }

    async fn search(
        &mut self,
        mode: RowSrch,
        match_mode: RowMatch,
        dir: CurOp,
    ) -> Result<i32> {
        enter_runtime().await;
        let trx = self.require_trx()?;
        // A read that locks rows can end the transaction.
        let _turn = match self.live()?.pb.select_lock_type {
            LockMode::None => {
                trx.ready().await?;
                None
            }
            _ => trx.statement().await?,
        };
        let srv = self.srv_of(trx)?;
        if dir != CurOp::MoveTo {
            let t = trx.itrx()?;
            let l = self.live()?;
            let valid = l.are_rows_valid(t);
            l.pb.begin_move(dir, valid);
        }
        let r = loop {
            let moved = self.follow_truncate()?;
            if let Err(e) = self.check_read(srv, trx) {
                self.clear_prebuilt();
                return Err(e);
            }
            // After the check, or a scan as of a past LSN would seem to end
            // here.
            if moved && dir != CurOp::MoveTo {
                self.clear_prebuilt();
                return Err(Error::new(DbErr::RecordNotFound));
            }
            if self.live()?.pb.has_next(dir) {
                // The row was read with an earlier one.
                srv.trx_sys.check_open()?;
                srv.stats.mine().rows_read.fetch_add(1, Ordering::Relaxed);
                return Ok(-1);
            }
            let reading = srv.trx_sys.begin_read()?;
            let t = trx.itrx()?;
            let l = self.live()?;
            let is_locked = l.pb.select_lock_type != LockMode::None;
            let cached = Cached::new(t, is_locked);
            let r = row_search_for_client(
                srv.row_env(),
                trx.itrx()?,
                &mut l.pb,
                mode,
                match_mode,
                dir,
            )
            .await;
            drop(reading);
            // If the search is dropped, the cursor stays on its row.
            l.cached = Some(cached);
            self.locked_by = None;
            let l = self.live()?;
            // If it has waited for its table lock behind a TRUNCATE, neither
            // the lock nor the row is of the table of now.
            let now = l.rt.dict.shared.truncated_id();
            if l.pb.select_lock_type == LockMode::None
                || now.is_none_or(|id| id == l.rt.dict.id)
                || r.as_ref().is_err_and(|e| !not_found(e))
            {
                break r;
            }
        };
        self.searched(srv, trx, r)
    }

    /// A move of a scan to a row that was read ahead (locked rows never are),
    /// or that can be read now without waiting ([`row_try_search`]). `None`:
    /// nothing has changed, and [`Self::move_waiting`] has to do it.
    ///
    /// It checks what [`Self::search`] does. An error before the move is left to
    /// that, and so is a table that was truncated. One after it is returned,
    /// because the cursor isn't where it was: another try would miss a row, or
    /// find none, which looks like the end of the scan.
    #[doc(hidden)]
    pub fn try_move(&mut self, dir: CurOp) -> Option<Result<()>> {
        let trx = self.trx?;
        let l = self.live.as_ref()?;
        if !l.pb.has_row_after(dir) {
            let mode = match dir {
                CurOp::Prev => RowSrch::L,
                _ => RowSrch::G,
            };
            self.require_positioned().ok()?;
            self.empty_search_tuple().ok()?;
            let r = self.try_search(mode, RowMatch::Default, dir)?;
            return Some(r.map(drop));
        }
        // Nothing here needs the engine to be open: the row has its own copy in
        // the row cache, and the cursor keeps the engine.
        let srv = trx.engine.srv.as_ref()?;
        // Before the checks.
        let seen = trx.itrx().ok()?.seen(&srv.trx_sys);
        if l.cached.is_none_or(|c| c.checked != Some(seen)) {
            self.check_move(srv, trx)?;
            let l = self.live.as_mut()?;
            // The other checks are only for these.
            if l.pb.select_lock_type == LockMode::None
                && !l.rt.dict.shared.index_dropped()
                && let Some(c) = &mut l.cached
            {
                c.checked = Some(seen);
            }
        }
        // From here on it can't fail any more.
        self.live.as_mut()?.pb.begin_move(dir, true);
        srv.stats.mine().rows_read.fetch_add(1, Ordering::Relaxed);
        Some(Ok(()))
    }

    /// [`Cached::checked`].
    #[cfg(test)]
    pub(super) fn checked(&mut self) -> Option<&mut Option<Seen>> {
        let cached = &mut self.live.as_mut()?.cached;
        cached.as_mut().map(|c| &mut c.checked)
    }

    /// [`Cached::is_locked`], and whether `locked_by` is set.
    #[cfg(test)]
    pub(super) fn row_lock(&self) -> (bool, bool) {
        let cached = self.live.as_ref().and_then(|l| l.cached);
        (cached.is_some_and(|c| c.is_locked), self.locked_by.is_some())
    }

    /// Whether everything is in order for [`Self::try_move`], or `None`.
    fn check_move(&self, srv: &Srv, trx: &Trx) -> Option<()> {
        let l = self.live.as_ref()?;
        // Locked rows are never read ahead.
        let may_be_ahead = l.pb.select_lock_type == LockMode::None;
        if !trx.is_ready()
            || may_be_ahead && !l.are_rows_valid(trx.itrx().ok()?)
            || l.is_truncated()
            || srv.is_shut_down()
        {
            return None;
        }
        self.check_read(srv, trx).ok()?;
        srv.trx_sys.check_open().ok()
    }

    /// Whether [`Self::next`] needn't wait for anything, and has moved.
    #[cfg(test)]
    pub(super) fn try_next(&mut self) -> bool {
        matches!(self.try_move(CurOp::Next), Some(Ok(())))
    }

    /// The same for [`Self::prev`].
    #[cfg(test)]
    pub(super) fn try_prev(&mut self) -> bool {
        matches!(self.try_move(CurOp::Prev), Some(Ok(())))
    }

    /// [`Self::search`], if that takes no waiting and no read. `None`: the cursor
    /// is where it was, and [`Self::search`] has to do it.
    fn try_search(
        &mut self,
        mode: RowSrch,
        match_mode: RowMatch,
        dir: CurOp,
    ) -> Option<Result<i32>> {
        let trx = self.trx?;
        let t = trx.itrx().ok()?;
        let lock = self.live.as_ref()?.pb.select_lock_type;
        let is_locked = lock != LockMode::None;
        // As in `search`: another handle can end the transaction before the
        // turn.
        let _turn = match is_locked {
            true => Some(t.try_turn()?),
            false => None,
        };
        if !trx.is_ready() {
            return None;
        }
        let srv = self.srv_of(trx).ok()?;
        if dir == CurOp::MoveTo {
            self.follow_truncate().ok()?;
            self.check_read(srv, trx).ok()?;
        } else {
            self.check_move(srv, trx)?;
        }
        let reading = srv.trx_sys.begin_read().ok()?;
        let l = self.live.as_mut()?;
        let cached = Cached::new(t, is_locked);
        let env = srv.row_env();
        let (rt, pb) = (&l.rt, &mut l.pb);
        let r = row_try_search(env, t, rt, pb, mode, match_mode, dir)?;
        drop(reading);
        l.cached = Some(cached);
        if is_locked && l.is_truncated() {
            // The table was replaced just before this got its lock.
            return None;
        }
        self.locked_by = None;
        // From here on there is no `None` any more.
        Some(self.searched(srv, trx, r))
    }

    /// The end of a search with the result `r`.
    fn searched(
        &mut self,
        srv: &Srv,
        trx: &Trx,
        r: std::result::Result<(), crate::innodb::innodb0types::DbErr>,
    ) -> Result<i32> {
        let index = self.index;
        let l = self.live()?;
        l.cache_ix = if index != 0 && l.pb.need_to_access_clustered {
            0
        } else {
            index
        };
        let result = l.pb.result;
        if let Err(e) = self.check_read(srv, trx) {
            self.clear_prebuilt();
            return Err(e);
        }
        if let Err(e) = r {
            if !not_found(&e) {
                // The cursor is left unpositioned after a failed search.
                self.clear_prebuilt();
            }
            return Err(self.op_err(srv, e));
        }
        if self.live()?.pb.select_lock_type == LockMode::X {
            self.locked_by = Some(trx.itrx()?.id());
        }
        srv.stats.mine().rows_read.fetch_add(1, Ordering::Relaxed);
        Ok(result)
    }

    /// A fresh prebuilt that keeps only the cluster access and the lock
    /// mode: the cursor is unpositioned.
    fn clear_prebuilt(&mut self) {
        let index = self.index;
        if let Some(l) = &mut self.live {
            let need = l.pb.need_to_access_clustered;
            let lock = l.pb.select_lock_type;
            let usable = l.pb.index_usable;
            l.pb = Prebuilt::new(l.rt.clone(), index);
            l.pb.index_usable = usable;
            l.pb.need_to_access_clustered = need;
            l.pb.select_lock_type = lock;
        }
    }

    /// `row_prebuilt_reset`: a fresh statement state that keeps the
    /// cursor's position. As in 1.0.6 the persistent cursors and the row
    /// cache survive, so a cursor reset between two transactions reads on
    /// from where it was (`ib_perf1` copies a table in batches that way),
    /// while the lock mode (`LOCK_NONE`), the cluster access and the
    /// simple-select flag are reset.
    fn reset_prebuilt(&mut self) {
        self.lock_mode = LckMode::None;
        self.cluster_access = false;
        self.simple_select = false;
        if let Some(l) = &mut self.live {
            l.pb.reset();
        }
    }

    /// A move needs a positioned cursor (1.0.6 asserts). If it has lost its
    /// position because the index is gone, that is the error, and not
    /// `DB_RECORD_NOT_FOUND`, which looks like the end of a scan.
    fn require_positioned(&mut self) -> Result<()> {
        let l = self.live()?;
        if l.pb.row_cache.n_cached() > 1 || pcur_is_positioned(&l.pb.pcur) {
            return Ok(());
        }
        if let Some(trx) = self.trx {
            self.check_read(self.srv_of(trx)?, trx)?;
        }
        Err(Error::new(DbErr::RecordNotFound))
    }

    fn empty_search_tuple(&mut self) -> Result<()> {
        let l = self.live()?;
        if l.pb.search_tuple.n_fields > 0 {
            l.pb.search_tuple = tuple_of(Vec::new()).into();
        }
        Ok(())
    }

    /// `ib_cursor_prev`. `DB_END_OF_INDEX` at the start of the index.
    pub async fn prev(&mut self) -> Result<()> {
        match self.try_move(CurOp::Prev) {
            Some(r) => r,
            None => self.move_waiting(CurOp::Prev).await,
        }
    }

    /// `ib_cursor_next`. `DB_END_OF_INDEX` at the end of the index.
    pub async fn next(&mut self) -> Result<()> {
        match self.try_move(CurOp::Next) {
            Some(r) => r,
            None => self.move_waiting(CurOp::Next).await,
        }
    }

    /// The rest of [`Self::next`] and [`Self::prev`], after
    /// [`Self::try_move`].
    #[doc(hidden)]
    pub async fn move_waiting(&mut self, dir: CurOp) -> Result<()> {
        self.require_positioned()?;
        self.empty_search_tuple()?;
        let mode = match dir {
            CurOp::Prev => RowSrch::L,
            _ => RowSrch::G,
        };
        self.search(mode, RowMatch::Default, dir).await?;
        Ok(())
    }

    /// `ib_cursor_first`. `DB_END_OF_INDEX` (or `DB_RECORD_NOT_FOUND`) on
    /// an empty index.
    pub async fn first(&mut self) -> Result<()> {
        self.empty_search_tuple()?;
        self.search(RowSrch::G, RowMatch::Default, CurOp::MoveTo).await?;
        Ok(())
    }

    /// `ib_cursor_last`.
    pub async fn last(&mut self) -> Result<()> {
        self.empty_search_tuple()?;
        self.search(RowSrch::L, RowMatch::Default, CurOp::MoveTo).await?;
        Ok(())
    }

    /// `ib_cursor_moveto`: positions on `key` with `mode` and the cursor's
    /// match mode. The outcome holds the status (errors:
    /// `DB_RECORD_NOT_FOUND`, `DB_END_OF_INDEX`, lock errors) and the
    /// comparison of the key with the row the search ended on (`-1`, `0`,
    /// `1`, the C `*result`, written whatever the status). A row tuple
    /// as key is `DB_DATA_MISMATCH` (1.0.6 asserts) with result `-1`.
    pub async fn moveto(
        &mut self,
        key: &Tuple,
        mode: SrchMode,
    ) -> MovetoOutcome {
        // The short way never waits, so the thread would stay with this task.
        tokio::task::coop::consume_budget().await;
        match self.try_moveto(key, mode) {
            Some(o) => o,
            None => self.moveto_waiting(key, mode).await,
        }
    }

    /// [`Self::moveto`], if that takes no waiting and no read. `None`: go on
    /// with [`Self::moveto_waiting`].
    pub(crate) fn try_moveto(
        &mut self,
        key: &Tuple,
        mode: SrchMode,
    ) -> Option<MovetoOutcome> {
        self.live.as_ref()?;
        self.set_key(key).ok()?;
        let r = self.try_search(
            row_srch(mode),
            row_match(self.match_mode),
            CurOp::MoveTo,
        )?;
        Some(self.moved(r))
    }

    /// [`Self::moveto`] after [`Self::try_moveto`] has returned `None`.
    pub(crate) async fn moveto_waiting(
        &mut self,
        key: &Tuple,
        mode: SrchMode,
    ) -> MovetoOutcome {
        let r = match self.set_key(key) {
            Ok(()) => {
                let match_mode = row_match(self.match_mode);
                self.search(row_srch(mode), match_mode, CurOp::MoveTo).await
            }
            Err(e) => Err(e),
        };
        self.moved(r)
    }

    fn moved(&self, r: Result<i32>) -> MovetoOutcome {
        let result = self.live.as_ref().map_or(-1, |l| l.pb.result);
        MovetoOutcome { status: r.map(|_| ()), result }
    }

    /// The key of the next search.
    fn set_key(&mut self, key: &Tuple) -> Result<()> {
        if key.kind() != TupleKind::Key {
            return Err(Error::with_context(
                DbErr::DataMismatch,
                "moveto needs a key tuple",
            ));
        }
        let index = self.index;
        let l = self.live()?;
        let ri = &l.rt.indexes[index];
        let n = ri.dict.n_user_defined_cols;
        // An error leaves the key as it was.
        for i in 0..n {
            key.col_get_value(i)?;
        }
        if l.pb.search_tuple.n_fields != n {
            let col = |i: usize| ri.dict.fields[i].col();
            let field = |i| null_field(col_dtype(col(i)));
            l.pb.search_tuple = tuple_of((0..n).map(field).collect()).into();
        }
        let t = Arc::make_mut(&mut l.pb.search_tuple);
        for (i, f) in t.fields.iter_mut().enumerate() {
            set_field(f, key.col_get_value(i)?);
        }
        Ok(())
    }

    /// `ib_cursor_set_match_mode`.
    pub fn set_match_mode(&mut self, mode: MatchMode) {
        self.match_mode = mode;
    }

    /// `ib_cursor_set_simple_select`.
    pub fn set_simple_select(&mut self) {
        self.simple_select = true;
    }

    /// `ib_cursor_truncate`: needs the exclusive schema latch; closes the
    /// cursor and returns the new table id.
    pub async fn truncate(self) -> Result<TableId> {
        let trx = self.require_writable()?;
        let _turn = trx.require_exclusive().await?;
        let Some(l) = &self.live else {
            return not_yet("ib_cursor_truncate: detached cursor");
        };
        let dict = l.rt.dict.clone();
        drop(self);
        trx.truncate_low(dict, true).await
    }

    /// `ib_cursor_is_positioned`.
    pub fn is_positioned(&self) -> bool {
        match &self.live {
            Some(l) => pcur_is_positioned(&l.pb.pcur),
            None => self.positioned,
        }
    }

    /// `ib_cursor_lock`: table lock in `mode`, retried on lock waits. As
    /// in 1.0.6 every mode is accepted, `IB_LOCK_NONE` included (see
    /// `LockMode::compatible` for what such a lock conflicts with).
    pub async fn lock(&mut self, mode: LckMode) -> Result<()> {
        // As in `insert_row`.
        tokio::task::coop::consume_budget().await;
        match self.try_lock(mode) {
            true => Ok(()),
            false => self.lock_waiting(mode).await,
        }
    }

    /// [`Self::lock`], if the lock is granted at once. `false`: go on with
    /// [`Self::lock_waiting`]. The transaction may have its id now, which that
    /// needs as well.
    pub(crate) fn try_lock(&mut self, mode: LckMode) -> bool {
        self.try_lock_now(mode).is_some()
    }

    fn try_lock_now(&mut self, mode: LckMode) -> Option<()> {
        let trx = self.require_writable().ok()?;
        let t = trx.itrx().ok()?;
        let _turn = t.try_turn()?;
        // Not before the turn: another handle can end the transaction then.
        if !trx.is_ready() {
            return None;
        }
        self.follow_truncate().ok()?;
        let srv = self.engine.srv().ok()?;
        let _running = srv.trx_sys.begin_read().ok()?;
        let table = &self.live.as_ref()?.rt.dict;
        check_is_there(srv, table.id, &table.shared).ok()?;
        if !t.try_get_id() {
            return None;
        }
        #[cfg(test)]
        super::api0lock_tests::before_table_lock();
        let (me, mode) = (trx_handle(t), lock_mode(mode));
        if !srv.lock_sys.try_lock_table(&me, table.id, mode) {
            return None;
        }
        // Somebody can have dropped or truncated the table since the check, but
        // nobody can do so now.
        let is_same =
            table.shared.truncated_id().is_none_or(|i| i == table.id);
        check_is_there(srv, table.id, &table.shared).ok()?;
        is_same.then_some(())
    }

    /// [`Self::lock`] after [`Self::try_lock`] has returned `false`.
    pub(crate) async fn lock_waiting(&mut self, mode: LckMode) -> Result<()> {
        enter_runtime().await;
        let trx = self.require_writable()?;
        self.live()?;
        let _turn = trx.statement().await?;
        self.follow_truncate()?;
        let table = &self.live()?.rt.dict;
        trx.lock_table_now(table.id, &table.shared, lock_mode(mode)).await
    }

    /// `ib_cursor_set_lock_mode`: takes IX (for `IB_LOCK_X`) or IS on the
    /// table and sets the row lock mode used by reads.
    pub async fn set_lock_mode(&mut self, mode: LckMode) -> Result<()> {
        self.lock(intention(mode)).await?;
        self.now_locks(mode)
    }

    /// Reads lock rows in `mode` from now on.
    fn now_locks(&mut self, mode: LckMode) -> Result<()> {
        self.lock_mode = mode;
        let l = self.live()?;
        // They aren't locked.
        l.pb.forget_ahead();
        l.pb.select_lock_type = lock_mode(mode);
        if let Some(c) = &mut l.cached {
            c.checked = None;
        }
        Ok(())
    }

    /// `ib_cursor_set_cluster_access`: reads on a secondary index also
    /// fetch the clustered row.
    pub fn set_cluster_access(&mut self) {
        self.cluster_access = true;
        if let Some(l) = &mut self.live {
            l.pb.forget_ahead();
            l.pb.need_to_access_clustered = true;
        }
    }

    /// `ib_cursor_stmt_begin`: marks the start of a new statement.
    pub fn stmt_begin(&mut self) {
        if let Some(l) = &mut self.live {
            l.pb.sql_stat_start = true;
        }
    }

    fn tuple(
        &self,
        kind: TupleKind,
        index: usize,
        cols: Arc<[ColMeta]>,
        n_user: usize,
    ) -> Tuple {
        let index = &self.table.indexes[index];
        let (id, first) = (index.id, index.first_id);
        Tuple::new(kind, id, first, index.clustered, cols, n_user)
    }

    /// The description of these columns.
    fn cols(&self, fields: impl Iterator<Item = usize>) -> Arc<[ColMeta]> {
        fields.map(|f| self.table.field_meta(f)).collect()
    }

    /// `ib_clust_read_tuple_create`: every column of the table, user
    /// columns first, then `DB_ROW_ID`, `DB_TRX_ID`, `DB_ROLL_PTR`.
    pub fn clust_read_tuple_create(&self) -> Tuple {
        let n_user = self.table.n_user_cols();
        let n = n_user + super::IB_N_SYS_COLS;
        let cols = self.row_cols.get_or_init(|| self.cols(0..n));
        self.tuple(TupleKind::Row, 0, cols.clone(), n_user)
    }

    /// `ib_clust_search_tuple_create`: the user-defined ordering fields of
    /// the clustered index (`DB_ROW_ID` for a generated one, which has
    /// no user-defined field: `ib_tuple_get_n_user_cols` is then 0).
    pub fn clust_search_tuple_create(&self) -> Tuple {
        let fields = self.table.indexes[0].key_fields.iter().copied();
        let cols = self.key_cols.get_or_init(|| self.cols(fields));
        let n = self.n_user_ordering(0);
        self.tuple(TupleKind::Key, 0, cols.clone(), n)
    }

    /// `dict_index_get_n_ordering_defined_by_user` of index `index`.
    fn n_user_ordering(&self, index: usize) -> usize {
        let n_user = self.table.n_user_cols();
        self.table.indexes[index]
            .key_fields
            .iter()
            .filter(|f| **f < n_user)
            .count()
    }

    /// `ib_sec_read_tuple_create`: a row tuple with as many fields as the
    /// cursor's index has, typed as the table's columns in table order
    /// (`dict_table_copy_types`): [`Self::read_row`] fills a row tuple by
    /// column number, so field `i` receives column `i` if the index has
    /// it. `ib_tuple_get_n_user_cols` reports the table's user columns.
    ///
    /// A column whose number is not below the number of index fields has
    /// no field here: 1.0.6 writes it past the end of the tuple
    /// (undefined behaviour); here it is not read.
    pub fn sec_read_tuple_create(&self) -> Tuple {
        let n = self.table.index_fields(self.index).len();
        self.tuple(
            TupleKind::Row,
            self.index,
            self.cols(0..n),
            self.table.n_user_cols(),
        )
    }

    /// `ib_sec_search_tuple_create`: `n_unique_in_tree` fields of the
    /// cursor's index; `ib_tuple_get_n_user_cols` reports the user-defined
    /// ones.
    pub fn sec_search_tuple_create(&self) -> Tuple {
        let fields = self.table.unique_fields(self.index);
        let cols = self.cols(fields.into_iter());
        let n_user = self.n_user_ordering(self.index);
        self.tuple(TupleKind::Key, self.index, cols, n_user)
    }

    /// `ib_tuple_get_cluster_key`: a clustered search tuple holding a copy
    /// of the primary-key fields of the secondary key tuple `src`.
    /// `DB_ERROR` if `src` is not a key tuple or is already clustered;
    /// `DB_DATA_MISMATCH` if it belongs to another table.
    pub fn tuple_get_cluster_key(&self, src: &Tuple) -> Result<Tuple> {
        if src.kind() != TupleKind::Key || src.is_clustered() {
            return Err(Error::new(DbErr::Error));
        }
        let src_index = self
            .table
            .indexes
            .iter()
            .position(|i| i.first_id == src.first_index_id())
            .ok_or_else(|| Error::new(DbErr::DataMismatch))?;
        let src_fields = self.table.unique_fields(src_index);
        let mut dst = self.clust_search_tuple_create();
        for (i, f) in self.table.indexes[0].key_fields.iter().enumerate() {
            if let Some(pos) = src_fields.iter().position(|x| x == f) {
                dst.set_raw(i, src.col_get_value(pos)?);
            }
        }
        Ok(dst)
    }
}

/// The columns of `row` as a row of `rt`.
fn row_of(rt: &RowTable, row: &Tuple) -> Result<DTuple> {
    let mut to = rt.row_template();
    for (i, f) in to.fields.iter_mut().enumerate() {
        set_field(f, col_of(rt, i, row)?.as_deref());
    }
    Ok(to)
}

/// The value of column `col` of `rt` in `row`. It is NULL if the caller can't
/// set the column, or `row` doesn't have it.
#[inline]
fn col_of<'a>(
    rt: &RowTable,
    col: usize,
    row: &'a Tuple,
) -> Result<Option<Cow<'a, [u8]>>> {
    if col >= row.n_cols().min(rt.n_user_cols()) {
        return Ok(None);
    }
    let m = row.col_get_meta(col)?;
    if m.col_type == ColType::Sys {
        return Ok(None);
    }
    let v = row.col_get_value(col)?;
    if v.is_none() && m.attr.contains(ColAttr::NOT_NULL) {
        return Err(Error::new(DbErr::DataMismatch));
    }
    Ok(v.map(|v| padded(rt, col, v)))
}

/// The lock on the table that a row lock in `mode` needs.
fn intention(mode: LckMode) -> LckMode {
    if mode == LckMode::X { LckMode::Ix } else { LckMode::Is }
}

/// The columns that differ between the row tuples `old` and `new`, with their
/// new values.
fn changes_of(rt: &RowTable, old: &Tuple, new: &Tuple) -> Result<Upd> {
    if old.kind() != TupleKind::Row || new.kind() != TupleKind::Row {
        return Err(Error::new(DbErr::DataMismatch));
    }
    let mut update = Upd::default();
    for i in 0..rt.n_user_cols().min(new.n_cols()) {
        let m = new.col_get_meta(i)?;
        if m.col_type == ColType::Sys {
            continue;
        }
        let v = new.col_get_value(i)?;
        if v.is_none() && m.attr.contains(ColAttr::NOT_NULL) {
            return Err(Error::new(DbErr::DataMismatch));
        }
        let old = old.col_get_value(i)?;
        if v == old {
            continue;
        }
        let new_val = field_of(rt, i, v);
        if !dfield_datas_are_binary_equal(&field_of(rt, i, old), &new_val)
            && let Some(field_no) = rt.clust_pos(i)
        {
            update.fields.push(UpdField { field_no, new_val, orig_len: 0 });
        }
    }
    Ok(update)
}

/// The row field of column `col` of `rt` with value `v`.
fn field_of(rt: &RowTable, col: usize, v: Option<&[u8]>) -> DField {
    let mut f = null_field(col_dtype(&rt.dict.cols[col]));
    set_field(&mut f, v.map(|v| padded(rt, col, v)).as_deref());
    f
}

/// The value `v` as column `col` of `rt` stores it.
///
/// A value shorter than its fixed-length column (a `CHAR_ANYCHARSET` or
/// `BINARY` value set with a shorter length, which `ib_col_set_value`
/// keeps as given) is padded with zero bytes. 1.0.6 writes such a value
/// short, making a record whose following bytes are read as the rest of
/// the column; reading the row back gives zeros there in practice, and
/// the record stays well-formed here.
fn padded<'a>(rt: &RowTable, col: usize, v: &'a [u8]) -> Cow<'a, [u8]> {
    let c = &rt.dict.cols[col];
    if !matches!(c.mtype as usize, DATA_CLIENT | DATA_FIXBINARY)
        || v.len() >= c.fixed_size(true)
    {
        return Cow::Borrowed(v);
    }
    let mut v = v.to_vec();
    v.resize(c.fixed_size(true), 0);
    Cow::Owned(v)
}

/// Runs `node`, also if the returned future is dropped.
async fn update_or_delete(
    engine: &Arc<EngineInner>,
    trx: &Arc<ITrx>,
    mut node: UpdNode,
) -> std::result::Result<(), crate::innodb::innodb0types::DbErr> {
    let (engine, t) = (engine.clone(), trx.clone());
    trx.finish_with(|| async move {
        let srv = engine.started();
        srv.trx_sys.check_open()?;
        row_update_for_client(srv.row_env(), &t, &mut node).await
    })
    .await
}

/// Whether `e` is the end of a search that has worked.
fn not_found(e: &crate::innodb::innodb0types::DbErr) -> bool {
    use crate::innodb::innodb0types::DbErr;
    matches!(e, DbErr::RecordNotFound | DbErr::EndOfIndex)
}

/// `btr_pcur_restore_position` + the record: the record of index `ix`
/// the persistent cursor `p` is on, `None` if it is gone.
async fn read_at(
    srv: &Srv,
    rt: &RowTable,
    ix: usize,
    p: &mut BtrPcur,
) -> Result<Option<RecCopy>> {
    let ri = &rt.indexes[ix];
    let env = srv.row_env();
    let _reading = srv.trx_sys.begin_read()?;
    let mut waits = Waits::new(&srv.io);
    loop {
        let r = {
            let mut io = srv.io.read().await?;
            io.take_from(&mut waits);
            let r = try_read_at(&mut io, ri, p);
            io.commit().await?;
            r
        };
        match r {
            Ok(rec) => return Ok(rec),
            Err(stop) => wait_for(env, ri, &mut waits, stop).await?,
        }
    }
}

fn try_read_at<IO: BtrIo + ?Sized>(
    io: &mut IO,
    ri: &RowIndex,
    p: &mut BtrPcur,
) -> std::result::Result<Option<RecCopy>, Stop> {
    if p.try_restore_position(io, &ri.def, BTR_SEARCH_LEAF)?.is_some() {
        return Ok(None);
    }
    Ok(held_user_rec(io, ri, p)?)
}

/// `ib_read_tuple`: copies the fields of `rec` (a record of index `ix`)
/// into `tuple`, fetching externally stored columns. A row tuple is
/// filled by column number, a key tuple by field position; a field with
/// no place in the tuple is skipped.
///
/// `bare`: neither a view nor a lock protects the row, so others may be storing
/// or freeing its values.
async fn read_tuple(
    srv: &Srv,
    rt: &RowTable,
    ix: usize,
    rec: &RecCopy,
    from: Source,
    bare: bool,
    tuple: &mut Tuple,
) -> Result<()> {
    let ri = &rt.indexes[ix];
    if matches!(from, Source::Copy) && !rec.any_ext() {
        return copy_columns(ri, rec, tuple);
    }
    let _reading = srv.trx_sys.begin_read()?;
    let env = srv.row_env();
    let mut waits = Waits::new(&srv.io);
    let mut older = VersionWait::default();
    let mut long = LongValues::default();
    let now = loop {
        let r = {
            let mut io = srv.io.read().await?;
            io.take_from(&mut waits);
            let r = match &from {
                Source::Copy => Ok(None),
                Source::Again(view) => try_read_again(
                    &mut io,
                    &srv.trx_sys,
                    rt,
                    ri,
                    rec,
                    view.as_deref(),
                    bare,
                    &mut older,
                )
                .and_then(|now| {
                    Ok(Some(now.ok_or(InnerErr::RecordNotFound)?))
                }),
            };
            let r = r.and_then(|now| {
                let rec = now.as_ref().unwrap_or(rec);
                long.go_on(&mut io, ri, rec, tuple).map(|()| now)
            });
            io.commit().await?;
            r
        };
        match r {
            Ok(now) => break now,
            Err(stop) => {
                if long.row.is_some() {
                    probe!(ReadsLongValue {});
                }
                wait_for(env, ri, &mut waits, stop).await?;
            }
        }
    };
    let rec = now.as_ref().unwrap_or(rec);
    copy_columns(ri, rec, tuple)?;
    for (dst, v) in long.values {
        tuple.set_raw_owned(dst, v);
    }
    Ok(())
}

/// The long values of a row, between the steps that read them.
#[derive(Default)]
pub(super) struct LongValues {
    /// The row that they belong to. If it has been searched again and has
    /// changed since the last step, they are read from the beginning. If not,
    /// they are the same, too: a change of a value also changes its reference or
    /// the roll pointer of the row.
    row: Option<RecCopy>,
    /// Those that it has read, with their columns in the tuple.
    pub(super) values: Vec<(usize, Vec<u8>)>,
    /// The next one, as far as it has been read.
    next: Option<ValueCopy>,
}

impl LongValues {
    /// Reads the values of `rec` that have a place in `tuple`.
    pub(super) fn go_on<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        ri: &RowIndex,
        rec: &RecCopy,
        tuple: &Tuple,
    ) -> std::result::Result<(), Stop> {
        if self.row.as_ref() != Some(rec) {
            let row = Some(rec.clone());
            *self = LongValues { row, ..LongValues::default() };
        }
        let values = ri.values(rec)?;
        let n = rec.n_fields().min(ri.dict.fields.len());
        let mut n_ext = 0;
        for i in (0..n).filter(|&i| rec.is_ext(i)) {
            let Some(dst) = place_of(ri, i, tuple) else { continue };
            n_ext += 1;
            if n_ext <= self.values.len() {
                continue;
            }
            let local = values.get(i)?.ok_or(InnerErr::Corruption)?;
            if ext_ref_is_empty(local) {
                return Err(InnerErr::Corruption.into());
            }
            if self.next.is_none() {
                self.next = Some(ValueCopy::whole(local)?);
            }
            let copy = self.next.as_mut().expect("set");
            copy.go_on(io, &ri.def)?;
            let copy = self.next.take().expect("set");
            if !copy.is_whole() {
                return Err(InnerErr::Corruption.into());
            }
            self.values.push((dst, copy.into_value()));
        }
        Ok(())
    }
}

/// The part of [`read_tuple`] for the columns that aren't stored externally.
fn copy_columns(
    ri: &RowIndex,
    rec: &RecCopy,
    tuple: &mut Tuple,
) -> Result<()> {
    let values = ri.values(rec)?;
    let col_nos = ri.col_nos();
    if tuple.kind() == TupleKind::Row {
        let places = col_nos.iter().copied();
        values.copy(places, |dst, v| tuple.set_raw_if_any(dst, v))?;
    } else {
        let places = 0..col_nos.len();
        values.copy(places, |dst, v| tuple.set_raw_if_any(dst, v))?;
    }
    Ok(())
}

/// The column of `tuple` for field `i` of a record, if it has one.
fn place_of(ri: &RowIndex, i: usize, tuple: &Tuple) -> Option<usize> {
    let by_col = tuple.kind() == TupleKind::Row;
    let dst = if by_col { ri.col_no(i) } else { i };
    (dst < tuple.n_cols()).then_some(dst)
}

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        let Some(l) = self.live.take() else { return };
        // A table dropped while open is dropped by the engine's
        // background task within a second (`srv_master_thread`), as in
        // 1.0.6.
        l.rt.dict.shared.dec_handles();
    }
}
