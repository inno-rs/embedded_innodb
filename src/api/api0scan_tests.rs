//! Scans whose moves read rows ahead, against a model: one cursor moves both
//! ways while its transaction and others change the table, and some of its moves
//! are dropped.
//!
//! Each combination of the parameters runs a few seeds, and
//! `INNODB_SCAN_SEEDS=n` runs the seeds below `n` with each instead.

use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use super::{
    api0eng::{EngineInner, srv_startup},
    api0lsn_tests::config_in,
    *,
};
use crate::{
    btr::btr0btr::{btr_page_get_next, btr_page_get_prev},
    buf::pool::{GetMode, LatchMode, api::BufferPool},
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{Lsn, PageId},
    page::page0page::page_get_n_recs,
    srv::KeyFormat,
    srv::srv0engine::Srv,
    tests::{
        test0cancel::{Cut, drop_at},
        test0crash::CrashIo,
    },
    trx::trx0purge::HistoryRetention,
};

/// `(n, body)`.
type Row = (u32, Arc<Vec<u8>>);
/// The rows by `id`.
type Model = BTreeMap<u32, Row>;
/// Where a cursor is: `(0, id)`, or `(n, id)` in the index `by_n`.
type Pos = (u32, u32);

const IDS: u32 = 700;
/// The table has `id * STEP`. Between two ids is room for rows that are
/// rolled back.
const STEP: u32 = 100;
/// The transactions of the cursor in a run.
const TRXS: usize = 12;

async fn start(dir: &std::path::Path, format: KeyFormat) -> Engine {
    let c = config_in(dir);
    let file_format = Some("Barracuda");
    let e =
        Engine::startup_impl(c, file_format, None, None, Some(format), None);
    let e = e.await.unwrap();
    create(&e).await;
    e
}

/// The same with a buffer pool that is much smaller than the table.
async fn start_small(
    dir: &std::path::Path,
    format: KeyFormat,
    io: &CrashIo,
) -> Engine {
    let mut c = config_in(dir);
    c.set_text("file_format", "Barracuda").unwrap();
    let mut s = srv_startup(&c, 1).unwrap();
    s.cfg.buf_pool_size = 200 * 16384;
    s.cfg.key_format = format;
    let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
    c.mark_started();
    let config = parking_lot::Mutex::new(c);
    let inner = Arc::new(EngineInner { config, srv: Some(srv) });
    let e = Engine { inner };
    create(&e).await;
    e
}

async fn create(e: &Engine) {
    e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_u32_col("n").unwrap();
    s.add_blob_col("body").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    s.add_index("by_n").unwrap().add_col("n", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

fn random_row(rng: &mut ChaCha8Rng) -> Row {
    let len = match rng.random_range(0..40) {
        0 => rng.random_range(9_000..30_000),
        1 => rng.random_range(3_000..7_000),
        _ => rng.random_range(0..200),
    };
    (rng.random_range(0..60), vec![rng.random(); len].into())
}

fn write(c: &Cursor<'_>, id: u32, (n, body): &Row) -> Tuple {
    let mut t = c.clust_read_tuple_create();
    t.write_u32(0, id).unwrap();
    t.write_u32(1, *n).unwrap();
    t.col_set_value(2, Some(body)).unwrap();
    t
}

/// Inserts, updates or deletes the row `id` as `trx`.
async fn change(
    e: &Engine,
    trx: &Trx,
    id: u32,
    old: Option<&Row>,
    new: Option<&Row>,
) {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let Some(old) = old else {
        let Some(new) = new else { return };
        return c.insert_row(&write(&c, id, new)).await.unwrap();
    };
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, id).unwrap();
    assert_eq!(c.moveto(&key, SrchMode::Ge).await.into_result(), Ok(0));
    match new {
        Some(new) => {
            let (old, new) = (write(&c, id, old), write(&c, id, new));
            c.update_row(&old, &new).await.unwrap();
        }
        None => c.delete_row().await.unwrap(),
    }
}

/// Takes back the last `n` rows of `trx` one by one, which has a savepoint
/// `[i]` before each row `i`. Stops when a merge has brought rows to `page`,
/// before it loses one of them: that would change its modify clock. Returns
/// how many are left, and whether rows have come.
async fn undo_until_a_merge(
    e: &Engine,
    trx: &Trx,
    n_rows: u8,
    n: u8,
    page: PageId,
) -> (u8, bool) {
    let srv = e.srv().unwrap().clone();
    let n_recs = async || {
        let g = srv.stack.pool.get(page, LatchMode::Shared, GetMode::Always);
        page_get_n_recs(g.await.unwrap().unwrap().as_ref())
    };
    let left = n_rows.saturating_sub(n);
    for i in (left..n_rows).rev() {
        let before = n_recs().await;
        trx.savepoint_rollback(Some(&[i])).await.unwrap();
        if n_recs().await > before {
            return (i, true);
        }
    }
    (left, false)
}

/// What the test does with the cursor and around it.
struct Run<'t> {
    e: &'t Engine,
    rng: ChaCha8Rng,
    c: Cursor<'t>,
    trx: &'t Trx,
    /// The cursor is on `by_n`, and gets the whole row.
    by_n: bool,
    whole: bool,
    up: bool,
    pos: Option<Pos>,
    /// The row there, when the cursor came to it, and whether it got all of
    /// it.
    row: Option<Row>,
    has_whole: bool,
    /// Its reads lock the rows, and the last one did, in both indexes.
    locks: bool,
    is_locked: bool,
    /// It reads the rows as they are now, or not later than at an LSN.
    dirty: bool,
    past: bool,
    /// The rows of now, and those that the transaction sees. It changes only
    /// even ids, and the others only odd ones.
    now: Model,
    view: Model,
    committed: Vec<(Lsn, Model)>,
    /// The transaction's changes since the savepoint: the rows before.
    undo: Option<Vec<(u32, Option<Row>)>>,
    /// Its own rows when it began.
    before: Model,
    /// Another transaction that has inserted rows between those of the model,
    /// and how many. It is rolled back in steps. Then pages are merged, while
    /// the cursor is there.
    filler: Option<(Trx, u8)>,
    /// How often rows waited in the cache at each kind of step.
    met: BTreeMap<&'static str, u32>,
}

impl<'t> Run<'t> {
    fn sees(&self) -> &Model {
        if self.locks || self.dirty { &self.now } else { &self.view }
    }

    fn pos_of(&self, id: u32, n: u32) -> Pos {
        (if self.by_n { n } else { 0 }, id)
    }

    fn meets(&mut self, step: &'static str) {
        let waiting =
            self.c.live.as_ref().unwrap().pb.row_cache.n_cached() > 1;
        *self.met.entry(step).or_default() += u32::from(waiting);
    }

    async fn check_row(&mut self, pos: Pos, what: &str) {
        let row = self.sees()[&pos.1].clone();
        if self.by_n && !self.whole {
            let mut t = self.c.sec_search_tuple_create();
            let r = self.c.read_row(&mut t).await.map_err(|e| e.code());
            // The entry can be as it is now, unless the read is as of an LSN.
            let is_there = self.now.get(&pos.1).is_some_and(|r| r.0 == pos.0);
            if !self.past && !is_there && r == Err(DbErr::RecordNotFound) {
                return;
            }
            assert_eq!(r, Ok(()), "{what}: {pos:?}");
            let got = (t.read_u32(0).unwrap(), t.read_u32(1).unwrap());
            assert_eq!(got, (Some(pos.0), Some(pos.1 * STEP)), "{what}");
            return;
        }
        let mut t = self.c.clust_read_tuple_create();
        self.c.read_row(&mut t).await.unwrap();
        let got = (t.read_u32(0).unwrap(), t.read_u32(1).unwrap());
        assert_eq!(got, (Some(pos.1 * STEP), Some(row.0)), "{what}");
        let body = t.col_get_value(2).unwrap().unwrap();
        assert!(body == &row.1[..], "{what}: the body of {pos:?}");
    }

    /// The end of a search or a move that should be on `want`.
    async fn arrives(&mut self, r: Result<()>, want: Option<Pos>, what: &str) {
        (self.pos, self.is_locked) = (want, self.locks && self.whole);
        self.has_whole = self.whole;
        self.row = want.map(|(_, id)| self.sees()[&id].clone());
        match want {
            Some(pos) => {
                assert_eq!(r, Ok(()), "{what}: no {pos:?}");
                self.check_row(pos, what).await;
            }
            None => {
                let e = r.map_err(|e| e.code());
                assert_eq!(e, Err(DbErr::EndOfIndex), "{what}");
            }
        }
    }

    /// The next row in a direction, or the first one there.
    fn next_pos(&self, up: bool, from: Option<Pos>) -> Option<Pos> {
        let rows = self.sees().iter();
        let all = rows.map(|(id, r)| self.pos_of(*id, r.0));
        match (up, from) {
            (true, None) => all.min(),
            (false, None) => all.max(),
            (true, Some(pos)) => all.filter(|p| *p > pos).min(),
            (false, Some(pos)) => all.filter(|p| *p < pos).max(),
        }
    }

    /// A move or a search from an end is dropped. The cursor stays on its row.
    async fn drops(&mut self, what: &str) {
        // It waits for its page or the next one, or for a page that is read.
        let srv = self.e.srv().unwrap().clone();
        let (mut held, mut n) = (None, self.rng.random_range(1..5));
        let page = self.c.live.as_ref().unwrap().pb.pcur.page();
        if self.pos.is_some() && self.rng.random_bool(0.5) {
            let pool = &srv.stack.pool;
            let get = |p| pool.get(p, LatchMode::Exclusive, GetMode::Always);
            let mut g = get(page).await.unwrap().unwrap();
            let next = match self.up {
                true => btr_page_get_next(g.as_ref()),
                false => btr_page_get_prev(g.as_ref()),
            };
            if next != FILL_NULL && self.rng.random_bool(0.5) {
                drop(g);
                let next = PageId { page_no: next, ..page };
                g = get(next).await.unwrap().unwrap();
            }
            (held, n) = (Some(g), 1);
        }
        let (r, want) = match (self.rng.random_range(0..16), self.pos) {
            (0, _) => {
                (drop_at(self.c.first(), n).await, self.next_pos(true, None))
            }
            (1, _) => {
                (drop_at(self.c.last(), n).await, self.next_pos(false, None))
            }
            (_, None) => return,
            (_, pos) => {
                let want = self.next_pos(self.up, pos);
                let r = match self.up {
                    true => drop_at(self.c.next(), n).await,
                    false => drop_at(self.c.prev(), n).await,
                };
                (r, want)
            }
        };
        drop(held);
        match r {
            // It had nothing to wait for.
            Cut::Done(r) => self.arrives(r, want, what).await,
            Cut::Dropped => {
                *self.met.entry("is dropped").or_default() += 1;
                let Some(pos) = self.pos else { return };
                if self.sees().get(&pos.1) == self.row.as_ref()
                    && self.has_whole == self.whole
                {
                    self.check_row(pos, what).await;
                }
                match self.rng.random_range(0..8) {
                    0 => self.up = !self.up,
                    1 => self.change_current(what).await,
                    _ => {}
                }
            }
            Cut::Panicked(e) => panic!("{what}: {e}"),
        }
    }

    /// Another transaction inserts rows close to the cursor, on the side where
    /// it goes.
    async fn fill(&mut self) {
        let Some((_, id)) = self.pos else { return };
        if self.locks || self.dirty || self.filler.is_some() {
            return;
        }
        let by = self.rng.random_range(1..25);
        let id = if self.up { id + by } else { id.saturating_sub(by) };
        let trx = self.e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let n = self.rng.random_range(20..90);
        for i in 0..n {
            trx.savepoint_take(&[i]).await.unwrap();
            let row = (self.rng.random_range(0..60), vec![1; 400].into());
            let id = id * STEP + 1 + u32::from(i);
            change(self.e, &trx, id, None, Some(&row)).await;
        }
        self.filler = Some((trx, n));
    }

    async fn unfill(&mut self) {
        if let Some((trx, _)) = self.filler.take() {
            trx.rollback().await.unwrap();
        }
    }

    /// Undoes the last rows of [`Self::fill`].
    async fn unfill_some(&mut self) {
        let Some((trx, n)) = self.filler.take() else { return };
        let page = self.c.live.as_ref().unwrap().pb.pcur.page();
        let some = self.rng.random_range(1..40);
        let (n, has_merged) =
            undo_until_a_merge(self.e, &trx, n, some, page).await;
        if has_merged {
            self.meets("pages are merged");
        }
        if n > 0 {
            self.filler = Some((trx, n));
        } else {
            trx.rollback().await.unwrap();
        }
    }

    async fn moves(&mut self, what: &str) {
        if self.rng.random_bool(0.1) {
            self.unfill_some().await;
        }
        if self.rng.random_bool(0.2) {
            self.drops(what).await;
        }
        let want = self.next_pos(self.up, self.pos);
        let r = match (self.up, self.pos) {
            (true, None) => self.c.first().await,
            (false, None) => self.c.last().await,
            (true, _) => self.c.next().await,
            (false, _) => self.c.prev().await,
        };
        self.arrives(r, want, what).await;
    }

    /// Notes a change of the transaction.
    fn note(&mut self, id: u32, new: Option<Row>) {
        let old = self.now.get(&id).cloned();
        if let Some(undo) = &mut self.undo {
            undo.push((id, old));
        }
        self.set(id, new);
    }

    fn set(&mut self, id: u32, new: Option<Row>) {
        for m in [&mut self.now, &mut self.view] {
            match &new {
                Some(r) => drop(m.insert(id, r.clone())),
                None => drop(m.remove(&id)),
            }
        }
    }

    /// Updates or deletes the row that the cursor is on through it.
    async fn change_current(&mut self, what: &str) {
        let Some((_, id)) = self.pos.filter(|p| p.1 % 2 == 0) else { return };
        // A cursor on an index only knows where the row is if it has locked
        // it.
        if self.past || self.by_n && !self.is_locked {
            return;
        }
        let Some(old) = self.now.get(&id).cloned() else { return };
        let new = random_row(&mut self.rng);
        let new = self.rng.random_bool(0.7).then_some(new);
        self.meets("changes the row");
        self.c.lock(LckMode::Ix).await.unwrap();
        let r = match &new {
            Some(new) => {
                let old = write(&self.c, id * STEP, &old);
                let new = write(&self.c, id * STEP, new);
                self.c.update_row(&old, &new).await
            }
            None => self.c.delete_row().await,
        };
        assert_eq!(r, Ok(()), "{what}");
        self.note(id, new);
    }

    /// Half of an id, often near the cursor, where rows can wait.
    fn random_id(&mut self) -> u32 {
        match self.pos {
            Some((_, id)) if self.rng.random_bool(0.6) => {
                (id / 2 + self.rng.random_range(0..9)).saturating_sub(4)
            }
            _ => self.rng.random_range(0..IDS / 2),
        }
    }

    /// The transaction changes a row without the cursor.
    async fn change_own(&mut self) {
        if self.past {
            return;
        }
        let id = self.random_id() * 2;
        let old = self.now.get(&id).cloned();
        let new = random_row(&mut self.rng);
        let new = (old.is_none() || self.rng.random_bool(0.6)).then_some(new);
        self.meets("changes another row");
        change(self.e, self.trx, id * STEP, old.as_ref(), new.as_ref()).await;
        self.note(id, new);
    }

    /// Others change rows, and commit.
    async fn others(&mut self) {
        if self.locks {
            return;
        }
        self.meets("others change rows");
        let trx = self.e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        for _ in 0..self.rng.random_range(1..30) {
            let id = self.random_id() * 2 + 1;
            let old = self.now.get(&id).cloned();
            let new = random_row(&mut self.rng);
            let new = self.rng.random_bool(0.7).then_some(new);
            change(self.e, &trx, id * STEP, old.as_ref(), new.as_ref()).await;
            match new {
                Some(r) => drop(self.now.insert(id, r)),
                None => drop(self.now.remove(&id)),
            }
        }
        let lsn = trx.commit_with_lsn().await.unwrap();
        let is_even = |(id, _): &(&u32, _)| *id % 2 == 0;
        // Without what the open transaction has changed.
        let mut m = self.now.clone();
        m.retain(|id, _| id % 2 == 1);
        m.extend(
            (self.before.iter().filter(is_even))
                .map(|(id, r)| (*id, r.clone())),
        );
        self.committed.extend(lsn.map(|lsn| (lsn, m)));
    }

    async fn savepoint(&mut self) {
        if self.past {
            return;
        }
        match self.undo.take() {
            None => {
                self.trx.savepoint_take(b"s").await.unwrap();
                self.undo = Some(Vec::new());
                self.change_own().await;
            }
            Some(undo) => {
                self.meets("undoes a part");
                self.trx.savepoint_rollback(Some(b"s")).await.unwrap();
                let n = undo.len();
                for (id, old) in undo.into_iter().rev() {
                    self.set(id, old);
                }
                // The transaction may write just as much again.
                if self.rng.random() {
                    for _ in 0..n {
                        self.change_own().await;
                    }
                }
            }
        }
    }

    /// Ends the transaction. The cursor goes on with the next one.
    async fn next_trx(&mut self, next: &'t OnceLock<Trx>) {
        self.meets("ends the transaction");
        self.c.reset().await.unwrap();
        let trx = self.trx.hand_over().await;
        if self.rng.random_bool(0.3) {
            trx.rollback().await.unwrap();
            self.now.retain(|id, _| id % 2 == 1);
            let own = self.before.iter().filter(|(id, _)| *id % 2 == 0);
            self.now.extend(own.map(|(id, r)| (*id, r.clone())));
        } else {
            let lsn = trx.commit_with_lsn().await.unwrap();
            self.committed.extend(lsn.map(|lsn| (lsn, self.now.clone())));
        }
        let was_past = self.past;
        let (trx, view) = begin(self).await;
        self.trx = next.get_or_init(|| trx);
        (self.before, self.view) = (self.now.clone(), view);
        (self.undo, self.locks, self.whole) = (None, false, !self.by_n);
        self.is_locked = false;
        if self.past || was_past {
            self.pos = None;
        }
        self.c.attach_trx(self.trx).unwrap();
    }
}

/// A transaction of a random kind, and what it sees.
async fn begin(run: &mut Run<'_>) -> (Trx, Model) {
    let past = &run.committed[run.committed.len().saturating_sub(4)..];
    let kind = run.rng.random_range(0..6);
    (run.dirty, run.past) = (kind == 0, kind == 1);
    let level = match kind {
        0 => TrxLevel::ReadUncommitted,
        2 => TrxLevel::ReadCommitted,
        _ => TrxLevel::RepeatableRead,
    };
    if run.past {
        let (lsn, m) = &past[run.rng.random_range(0..past.len())];
        return (run.e.trx_begin_at_lsn(*lsn).await.unwrap(), m.clone());
    }
    (run.e.trx_begin(level).await.unwrap(), run.now.clone())
}

async fn run(seed: u64, format: KeyFormat, by_n: bool) -> Vec<&'static str> {
    let dir = tempfile::tempdir().unwrap();
    let io = CrashIo::new();
    let e = start_small(dir.path(), format, &io).await;
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut now = Model::new();
    for id in 0..IDS {
        if rng.random_bool(0.8) {
            let row = random_row(&mut rng);
            change(&e, &trx, id * STEP, None, Some(&row)).await;
            now.insert(id, row);
        }
    }
    let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
    // Every read of a page is a chance to drop the move.
    io.suspend();
    let trxs: [OnceLock<Trx>; TRXS] = Default::default();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let trx = trxs[0].get_or_init(|| trx);
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    if by_n {
        c = c.open_index_using_name("by_n").await.unwrap();
    }
    let mut r = Run {
        e: &e,
        rng,
        c,
        trx,
        by_n,
        whole: !by_n,
        up: true,
        pos: None,
        row: None,
        has_whole: false,
        locks: false,
        is_locked: false,
        dirty: false,
        past: false,
        view: now.clone(),
        committed: vec![(lsn, now.clone())],
        undo: None,
        before: now.clone(),
        filler: None,
        now,
        met: BTreeMap::new(),
    };
    for next in &trxs[1..] {
        for step in 0..40 {
            let what = format!("seed {seed} step {step} by_n {by_n}");
            match r.rng.random_range(0..100) {
                0..12 => r.fill().await,
                12..50 => {
                    for _ in 0..r.rng.random_range(1..60) {
                        r.moves(&what).await;
                    }
                }
                50..60 => {
                    r.meets("turns round");
                    r.up = !r.up;
                    r.moves(&what).await;
                }
                60..72 => r.change_current(&what).await,
                72..82 => r.change_own().await,
                82..90 => r.others().await,
                90..94 => r.savepoint().await,
                94 | 95 if !r.past => {
                    r.others().await;
                    r.unfill().await;
                    r.meets("locks");
                    r.c.set_lock_mode(LckMode::X).await.unwrap();
                    r.locks = true;
                }
                96 | 97 => r.c.stmt_begin(),
                98 => {
                    r.meets("reads the whole row");
                    r.c.set_cluster_access();
                    r.whole = true;
                }
                _ => r.pos = None,
            }
        }
        // Often, rows wait then.
        for _ in 0..r.rng.random_range(0..12) {
            r.moves("before the end").await;
        }
        r.unfill().await;
        r.next_trx(next).await;
    }
    let Run { c, now, met, .. } = r;
    drop(c);
    // What was changed through the cursor went to the right rows.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    c.set_match_mode(MatchMode::Exact);
    for id in 0..IDS + 10 {
        key.write_u32(0, id * STEP).unwrap();
        let found = c.moveto(&key, SrchMode::Ge).await.into_result();
        assert_eq!(found.is_ok(), now.contains_key(&id), "seed {seed}: {id}");
        if let Some(row) = now.get(&id) {
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            assert_eq!(t.read_u32(1).unwrap(), Some(row.0), "seed {seed}");
            assert!(t.col_get_value(2).unwrap().unwrap() == &row.1[..]);
        }
    }
    drop(c);
    trx.commit().await.unwrap();
    met.into_iter().filter(|(_, n)| *n > 0).map(|(step, _)| step).collect()
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scans_match_the_model(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    #[values(false, true)] by_n: bool,
) {
    let seeds = std::env::var("INNODB_SCAN_SEEDS");
    let seeds = seeds.map_or(4, |n| n.parse().unwrap());
    let mut met = std::collections::BTreeSet::new();
    for seed in 0..seeds {
        met.extend(run(seed, format, by_n).await);
    }
    // Rows have waited in the cache at each of these steps.
    let mut all = vec![
        "changes another row",
        "ends the transaction",
        "is dropped",
        "locks",
        "others change rows",
        "reads the whole row",
        "turns round",
        "undoes a part",
    ];
    if !by_n {
        all.insert(1, "changes the row");
        all.insert(6, "pages are merged");
    } else {
        // The index has few pages.
        met.remove("pages are merged");
    }
    assert_eq!(met.into_iter().collect::<Vec<_>>(), all);
}

/// Rows wait in the cache when the table is truncated or dropped. A move
/// doesn't return them after a TRUNCATE. The rows of a dropped table stay until
/// the cursor is closed.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_table_goes_during_a_scan(#[values(true, false)] truncate: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    for id in 0..200 {
        change(&e, &trx, id, None, Some(&(id, vec![1; 50].into()))).await;
    }
    trx.commit().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    for _ in 0..20 {
        c.next().await.unwrap();
    }
    assert!(c.live.as_ref().unwrap().pb.row_cache.n_cached() > 5);
    let ddl = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    ddl.schema_lock_exclusive().await.unwrap();
    if truncate {
        let c = e.open_table("db/t", Some(&ddl)).await.unwrap();
        c.truncate().await.unwrap();
    } else {
        ddl.table_drop("db/t").await.unwrap();
    }
    ddl.commit().await.unwrap();
    let mut t = c.clust_read_tuple_create();
    for id in 21..200 {
        let r = c.next().await;
        if truncate {
            assert_eq!(r.unwrap_err().code(), DbErr::RecordNotFound);
            break;
        }
        r.unwrap();
        c.read_row(&mut t).await.unwrap();
        assert_eq!(t.read_u32(0).unwrap(), Some(id));
    }
}

/// The copies of the rows that wait.
fn waiting(c: &Cursor<'_>) -> (usize, usize) {
    let cache = &c.live.as_ref().unwrap().pb.row_cache;
    (cache.n_cached(), cache.bytes())
}

/// The old versions of the rows on a page need much more room than the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_old_versions_need_little_memory() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let level = TrxLevel::RepeatableRead;
    let trx = e.trx_begin(level).await.unwrap();
    let (long, short): (Row, Row) =
        ((1, vec![1; 5000].into()), (1, vec![2; 10].into()));
    for id in 0..300 {
        change(&e, &trx, id, None, Some(&long)).await;
    }
    trx.commit().await.unwrap();
    let reader = e.trx_begin(level).await.unwrap();
    let mut c = e.open_table("db/t", Some(&reader)).await.unwrap();
    let trx = e.trx_begin(level).await.unwrap();
    for id in 0..300 {
        change(&e, &trx, id, Some(&long), Some(&short)).await;
    }
    trx.commit().await.unwrap();
    c.first().await.unwrap();
    let (mut n, mut most) = (1, 0);
    let mut row = c.clust_read_tuple_create();
    while c.next().await.is_ok() {
        c.read_row(&mut row).await.unwrap();
        assert_eq!(row.col_get_value(2).unwrap(), Some(&long.1[..]));
        most = most.max(waiting(&c).1);
        n += 1;
    }
    assert_eq!(n, 300);
    assert!((10_000..25_000).contains(&most), "{most}");
}

/// While another task runs a statement in the same transaction, a scan reads
/// nothing ahead: it couldn't notice afterwards which changes it has missed.
#[tokio::test]
async fn nothing_is_read_ahead_beside_a_statement() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    for id in 0..200 {
        change(&e, &trx, id, None, Some(&(id, vec![1; 50].into()))).await;
    }
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let mut most = [0; 2];
    for i in 0..100 {
        let turn = match i {
            40..80 => Some(trx.statement().await.unwrap()),
            _ => None,
        };
        c.next().await.unwrap();
        let n = &mut most[usize::from(i > 60 && turn.is_some())];
        *n = (*n).max(waiting(&c).0);
    }
    assert_eq!(most, [15, 1]);
}

/// With `force_recovery`, a page can be damaged so that a search doesn't find
/// its rows. Then the cursor has to keep its position on the page.
#[tokio::test]
async fn nothing_is_read_ahead_with_force_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    for id in 0..100 {
        change(&e, &trx, id, None, Some(&(1, vec![1; 50].into()))).await;
    }
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let mut c = config_in(dir.path());
    c.set_int("force_recovery", 1).unwrap();
    let e = Engine::startup(c, None).await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    for _ in 1..100 {
        c.next().await.unwrap();
        assert_eq!(waiting(&c).0, 1);
    }
    let mut c = c.open_index_using_name("by_n").await.unwrap();
    let mut key = c.sec_search_tuple_create();
    key.write_u32(0, 1).unwrap();
    c.set_match_mode(MatchMode::Exact);
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    assert_eq!(waiting(&c).0, 1);
}

/// A statement still runs if its caller has dropped it. Its changes may be
/// counted before they are made.
#[tokio::test]
async fn a_dropped_statement_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let t = trx.itrx().unwrap().clone();
    assert!(!t.runs_statement());
    let (go, wait) = tokio::sync::oneshot::channel::<()>();
    {
        let _turn = trx.statement().await.unwrap();
        let f = t.finish(async move {
            wait.await.ok();
            Ok(())
        });
        assert!(matches!(drop_at(f, 1).await, Cut::Dropped));
    }
    assert!(t.runs_statement() && t.may_undo_a_part());
    go.send(()).unwrap();
    t.wait_unfinished().await;
    assert!(!t.runs_statement());
}

/// What happens between two rows of an exact search.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Between {
    /// The transaction deletes a row.
    Change,
    /// Another one deletes a row, and the cursor gets a new transaction.
    NewTrx,
    /// The cursor goes back.
    Turn,
}

/// The rows that an exact search has read ahead follow the same rules.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_of_an_exact_search(
    #[values(Between::Change, Between::NewTrx, Between::Turn)] what: Between,
    #[values(false, true)] whole: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let level = TrxLevel::RepeatableRead;
    let trx = e.trx_begin(level).await.unwrap();
    let row = |id| (id / 10, Arc::new(vec![1; 10]));
    for id in 0..30 {
        change(&e, &trx, id, None, Some(&row(id))).await;
    }
    trx.commit().await.unwrap();
    let one = e.trx_begin(level).await.unwrap();
    let two;
    let c = e.open_table("db/t", Some(&one)).await.unwrap();
    let mut c = c.open_index_using_name("by_n").await.unwrap();
    if whole {
        c.set_cluster_access();
    }
    let mut key = c.sec_search_tuple_create();
    key.write_u32(0, 1).unwrap();
    c.set_match_mode(MatchMode::Exact);
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    c.next().await.unwrap();
    assert!(waiting(&c).0 > 1);
    let mut want: Vec<u32> = (12..30).filter(|id| *id != 14).collect();
    match what {
        Between::Change => change(&e, &one, 14, Some(&row(14)), None).await,
        Between::NewTrx => {
            let other = e.trx_begin(level).await.unwrap();
            change(&e, &other, 14, Some(&row(14)), None).await;
            other.commit().await.unwrap();
            c.reset().await.unwrap();
            two = e.trx_begin(level).await.unwrap();
            c.attach_trx(&two).unwrap();
            if whole {
                c.set_cluster_access();
            }
        }
        Between::Turn => want = (0..11).rev().collect(),
    }
    let mut ids = Vec::new();
    loop {
        let r = match what {
            Between::Turn => c.prev().await,
            _ => c.next().await,
        };
        if let Err(e) = r {
            assert_eq!(e.code(), DbErr::EndOfIndex);
            break;
        }
        let id = if whole {
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            t.read_u32(0)
        } else {
            let mut t = c.sec_search_tuple_create();
            c.read_row(&mut t).await.unwrap();
            t.read_u32(1)
        };
        ids.push(id.unwrap().unwrap());
    }
    assert_eq!(ids, want);
}

/// READ UNCOMMITTED returns each row as it is when the cursor comes to it.
#[tokio::test]
async fn nothing_is_read_ahead_at_read_uncommitted() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    for id in 0..100 {
        change(&e, &trx, id, None, Some(&(1, vec![1; 50].into()))).await;
    }
    let reader = e.trx_begin(TrxLevel::ReadUncommitted).await.unwrap();
    let mut c = e.open_table("db/t", Some(&reader)).await.unwrap();
    c.first().await.unwrap();
    for _ in 1..100 {
        c.next().await.unwrap();
        assert_eq!(waiting(&c).0, 1);
    }
}

/// A move has read the last rows of a page. Then the rows of the next page are
/// merged into it, because others are rolled back there. The page itself has
/// lost no row, so its modify clock is the same. The scan finds the new ones.
///
/// This is a backward scan, for which only the first page of the table gets
/// rows in this way. The model test finds the same mistake in forward scans.
#[tokio::test]
async fn a_page_gets_rows_during_a_backward_scan() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let level = TrxLevel::RepeatableRead;
    let row = |id: u32| (id, Arc::new(vec![1; 400]));
    // In this order, no page is full.
    let trx = e.trx_begin(level).await.unwrap();
    for i in 0..160 {
        let id = i * 37 % 160 * 100;
        change(&e, &trx, id, None, Some(&row(id))).await;
    }
    trx.commit().await.unwrap();
    let (mut bad, mut n_merged) = (Vec::new(), 0);
    for stop in 1..150 {
        // A bit further on, as the page can end after the current row or after
        // rows that wait.
        let next = 153 - stop;
        let writer = e.trx_begin(level).await.unwrap();
        for i in 0..60 {
            writer.savepoint_take(&[i]).await.unwrap();
            let id = next * 100 + 1 + u32::from(i);
            change(&e, &writer, id, None, Some(&row(id))).await;
        }
        let reader = e.trx_begin(level).await.unwrap();
        let mut c = e.open_table("db/t", Some(&reader)).await.unwrap();
        c.last().await.unwrap();
        let mut found = 1;
        loop {
            if found == stop {
                let page = c.live.as_ref().unwrap().pb.pcur.page();
                let r = undo_until_a_merge(&e, &writer, 60, 60, page).await;
                n_merged += u32::from(r.1);
            }
            if let Err(e) = c.prev().await {
                assert_eq!(e.code(), DbErr::EndOfIndex);
                break;
            }
            found += 1;
        }
        writer.rollback().await.unwrap();
        if found != 160 {
            bad.push((stop, found));
        }
    }
    assert_eq!(bad, [], "the rows found after the merge at a row");
    assert!(n_merged > 5, "{n_merged}");
}

/// A move with locks is dropped while it reads the row of an index entry. The
/// cursor still changes the row that it is on.
#[tokio::test]
async fn a_change_after_a_dropped_move() {
    let dir = tempfile::tempdir().unwrap();
    let io = CrashIo::new();
    let e = start_small(dir.path(), KeyFormat::Typed, &io).await;
    let level = TrxLevel::RepeatableRead;
    // Neighbours in the index are far from each other in the table.
    let row = |id: u32, len| (id * 37 % 700, Arc::new(vec![1; len]));
    let trx = e.trx_begin(level).await.unwrap();
    for id in 0..700 {
        change(&e, &trx, id, None, Some(&row(id, 7000))).await;
    }
    trx.commit().await.unwrap();
    io.suspend();
    let trx = e.trx_begin(level).await.unwrap();
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = c.open_index_using_name("by_n").await.unwrap();
    c.set_cluster_access();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.first().await.unwrap();
    let mut n_dropped = 0;
    for _ in 0..200 {
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await.unwrap();
        let id = old.read_u32(0).unwrap().unwrap();
        if matches!(drop_at(c.next(), 1).await, Cut::Dropped) {
            n_dropped += 1;
            let new = write(&c, id, &row(id, 6000));
            c.update_row(&old, &new).await.unwrap();
            c.read_row(&mut old).await.unwrap();
            assert_eq!(old.read_u32(0).unwrap(), Some(id));
        }
        c.next().await.unwrap();
    }
    assert!(n_dropped > 10, "{n_dropped}");
}

/// The cursor has read a long column that is undone then. A dropped move
/// doesn't make the copy of the row valid again.
#[tokio::test]
async fn an_undone_row_after_a_dropped_move() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let row = |b| (1, Arc::new(vec![b; 20_000]));
    for id in 0..3 {
        change(&e, &trx, id, None, Some(&row(1))).await;
    }
    trx.savepoint_take(b"s").await.unwrap();
    change(&e, &trx, 0, Some(&row(1)), Some(&row(2))).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    // The move waits for its page.
    let srv = e.srv().unwrap().clone();
    let page = c.live.as_ref().unwrap().pb.pcur.page();
    let pool = &srv.stack.pool;
    let held = pool.get(page, LatchMode::Exclusive, GetMode::Always);
    let held = held.await.unwrap();
    assert!(matches!(drop_at(c.next(), 1).await, Cut::Dropped));
    drop(held);
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    assert!(t.col_get_value(2).unwrap().unwrap() == &row(1).1[..]);
}

/// After the end of the table, a transaction inserts a row there. The next move
/// finds it, in both directions.
#[rstest]
#[tokio::test]
async fn a_row_comes_at_the_end(#[values(true, false)] up: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), KeyFormat::Typed).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let row = (1, Arc::new(vec![1; 10]));
    for id in 10..20 {
        change(&e, &trx, id, None, Some(&row)).await;
    }
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut found = Vec::new();
    for round in 0..3 {
        loop {
            let r = match (up, round, found.len()) {
                (true, 0, 0) => c.first().await,
                (false, 0, 0) => c.last().await,
                (true, ..) => c.next().await,
                (false, ..) => c.prev().await,
            };
            if let Err(e) = r {
                assert_eq!(e.code(), DbErr::EndOfIndex);
                break;
            }
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            found.push(t.read_u32(0).unwrap().unwrap());
        }
        let id = if up { 20 + round } else { 9 - round };
        change(&e, &trx, id, None, Some(&row)).await;
    }
    let want: Vec<u32> =
        if up { (10..22).collect() } else { (8..20).rev().collect() };
    assert_eq!(found, want);
}
