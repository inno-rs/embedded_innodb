//! Scans whose moves read rows ahead, against a model: one cursor moves both
//! ways while its transaction and others change the table, and some of its moves
//! are dropped.
//!
//! Each combination of the parameters runs a few seeds, and
//! `INNODB_SCAN_SEEDS=n` runs the seeds below `n` with each instead.

use std::{
    cell::Cell,
    collections::BTreeMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;
use tokio::time::timeout;

use super::{
    api0ahead_tests as ahead,
    api0eng::{EngineInner, srv_startup},
    api0lsn_tests::config_in,
    *,
};
use crate::{
    btr::btr0btr::{
        btr_node_ptr_get_child_page_no, btr_page_get_next, btr_page_get_prev,
    },
    buf::pool::{GetMode, LatchMode, ReadAhead, api::BufferPool},
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{Lsn, PageId, TrxId},
    lock::{lock0lock::LockInfo, lock0trx::IsolationLevel},
    page::page0key::page_rec_get_offsets,
    page::page0page::{
        PAGE_HEAP_NO_SUPREMUM, page_get_high_key, page_get_infimum_rec,
        page_get_level, page_get_low_key, page_get_n_left_out,
        page_get_n_recs, page_has_prefixes, page_rec_get_next,
    },
    srv::srv0engine::Srv,
    srv::{KeyFormat, PageFormat},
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
/// What the column `id` has. The other two are in the truncated page format,
/// and many neighbours begin with the same bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Keys {
    Number,
    Url,
    /// Version 7: the time in milliseconds comes first.
    Uuid,
    /// Of 150,000 neighbours, the first 604 bytes are the same. So an inner
    /// page has room for few pointers.
    Long,
}

const SECTIONS: [&str; 8] =
    ["books", "films", "games", "music", "news", "radio", "sport", "travel"];
const TIME: u64 = 0x0194_0000_0000;

impl Keys {
    /// The key with the number `id`. All kinds sort like the numbers.
    fn of(self, id: u32) -> Vec<u8> {
        match self {
            Keys::Number => id.to_ne_bytes().to_vec(),
            Keys::Url => {
                let section = SECTIONS[(id as usize / 9000).min(7)];
                format!("https://www.example.org/{section}/articles/{id:06}")
                    .into_bytes()
            }
            Keys::Uuid => {
                let time = (TIME + u64::from(id) * 37) << 16 | 0x7000;
                let rest = u64::from(id).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                [time.to_be_bytes(), rest.to_be_bytes()].concat()
            }
            Keys::Long => {
                let same = "x".repeat(600);
                format!("{:04}{same}{id:08}", id / 150_000).into_bytes()
            }
        }
    }

    fn of_column(t: &Tuple, col: usize) -> Self {
        match t.col_get_meta(col).unwrap().col_type {
            ColType::Int => Keys::Number,
            ColType::Varchar => Keys::Url,
            ColType::Binary => Keys::Uuid,
            _ => Keys::Long,
        }
    }
}

fn put_id(t: &mut Tuple, col: usize, id: u32) {
    let key = Keys::of_column(t, col).of(id);
    t.col_set_value(col, Some(&key)).unwrap();
}

/// The number in the key, which has to be the whole key.
fn get_id(t: &Tuple, col: usize) -> Option<u32> {
    let keys = Keys::of_column(t, col);
    if keys == Keys::Number {
        return t.read_u32(col).unwrap();
    }
    let key = t.col_get_value(col).unwrap()?;
    let id = match keys {
        Keys::Url => {
            let text = std::str::from_utf8(key).unwrap();
            text.rsplit('/').next().unwrap().parse().unwrap()
        }
        Keys::Long => {
            let text = std::str::from_utf8(key).unwrap();
            text[604..].parse().unwrap()
        }
        _ => {
            let time = u64::from_be_bytes(key[..8].try_into().unwrap()) >> 16;
            ((time - TIME) / 37) as u32
        }
    };
    assert_eq!(key, keys.of(id));
    Some(id)
}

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
    create(&e, Keys::Number).await;
    e
}

/// The same with a buffer pool that is much smaller than the table.
async fn start_small(
    dir: &std::path::Path,
    format: KeyFormat,
    keys: Keys,
    io: &CrashIo,
) -> Engine {
    start_small_with(dir, format, keys, io, None).await
}

/// [`start_small`], with another `read_ahead` than the setting.
async fn start_small_with(
    dir: &std::path::Path,
    format: KeyFormat,
    keys: Keys,
    io: &CrashIo,
    read_ahead: Option<ReadAhead>,
) -> Engine {
    let mut c = config_in(dir);
    c.set_text("file_format", "Barracuda").unwrap();
    if keys != Keys::Number {
        c.set_text("page_format", "truncated").unwrap();
    }
    super::api0eng::settings_from_env(&mut c).unwrap();
    let mut s = srv_startup(&c, 1).unwrap();
    s.cfg.buf_pool_size = 200 * 16384;
    s.cfg.read_ahead = read_ahead.unwrap_or(s.cfg.read_ahead);
    s.cfg.key_format = format;
    let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
    c.mark_started();
    let config = parking_lot::Mutex::new(c).into();
    let inner = Arc::new(EngineInner { config, srv: Some(srv) });
    let e = Engine { inner };
    create(&e, keys).await;
    e
}

async fn create(e: &Engine, keys: Keys) {
    e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    match keys {
        Keys::Number => s.add_u32_col("id"),
        Keys::Url => s.add_varchar_col("id", 100),
        Keys::Uuid => s.add_col("id", ColType::Binary, ColAttr::NONE, 0, 16),
        Keys::Long => {
            s.add_col("id", ColType::Varbinary, ColAttr::NONE, 0, 700)
        }
    }
    .unwrap();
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
    put_id(&mut t, 0, id);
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
    try_change(e, trx, id, old, new).await.unwrap();
}

/// The same. The error is that of an insert.
async fn try_change(
    e: &Engine,
    trx: &Trx,
    id: u32,
    old: Option<&Row>,
    new: Option<&Row>,
) -> Result<()> {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let Some(old) = old else {
        let Some(new) = new else { return Ok(()) };
        return c.insert_row(&write(&c, id, new)).await;
    };
    let mut key = c.clust_search_tuple_create();
    put_id(&mut key, 0, id);
    assert_eq!(c.moveto(&key, SrchMode::Ge).await.into_result(), Ok(0));
    match new {
        Some(new) => {
            let (old, new) = (write(&c, id, old), write(&c, id, new));
            c.update_row(&old, &new).await.unwrap();
        }
        None => c.delete_row().await.unwrap(),
    }
    Ok(())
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

/// Whether the pages of a table with these keys leave out bytes. The format in
/// the environment is stronger than that of the test.
fn leaves_out(keys: Keys) -> bool {
    keys != Keys::Number
        && (std::env::var("INNODB_PAGE_FORMAT").is_err()
            || PageFormat::from_env() == PageFormat::Truncated)
}

const LEFT_OUT: &str = "bytes are left out";
const MERGE: &str = "a merge rebuilds the page";
const SPLIT: &str = "a split rebuilds the page";

/// The page of a cursor in the truncated format.
struct Limits {
    page: PageId,
    n_left_out: usize,
    low: Vec<u8>,
    high: Vec<u8>,
    next: u32,
}

/// The limits of the leaf that `c` is on.
async fn limits(e: &Engine, c: &Cursor<'_>) -> Limits {
    let page = c.live.as_ref().unwrap().pb.pcur.page();
    let srv = e.srv().unwrap().clone();
    let g = srv.stack.pool.get(page, LatchMode::Shared, GetMode::Always);
    let g = g.await.unwrap().unwrap();
    let p = g.as_ref();
    let is_leaf = page_has_prefixes(p) && page_get_level(p) == 0;
    let high = page_get_high_key(p).filter(|_| is_leaf);
    Limits {
        page,
        n_left_out: page_get_n_left_out(p),
        low: page_get_low_key(p).bytes,
        high: high.map_or(vec![], |k| k.bytes.to_vec()),
        next: btr_page_get_next(p),
    }
}

/// What has changed the number of bytes that the page of a cursor leaves out,
/// if it has changed.
fn rebuilt_by(old: &Limits, new: &Limits) -> Option<&'static str> {
    assert_eq!(old.page, new.page);
    if old.n_left_out == new.n_left_out {
        None
    } else if new.high.is_empty()
        || new.high > old.high && !old.high.is_empty()
    {
        Some(MERGE)
    } else {
        Some(SPLIT)
    }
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
    /// Its reads lock the rows.
    locks: bool,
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
    truncated: bool,
    /// How often rows waited in the cache at each kind of step, and what
    /// happened to the page of the cursor.
    met: BTreeMap<&'static str, u32>,
    /// How many inserts of others the transaction has kept out.
    kept_out: u32,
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

    /// The page that the position is stored on, before a change.
    async fn limits(&self) -> Option<Limits> {
        if !self.truncated || self.pos.is_none() {
            return None;
        }
        Some(limits(self.e, &self.c).await)
    }

    /// Notes what a change has done to this page.
    async fn compare(&mut self, before: Option<Limits>) {
        let Some(old) = before else { return };
        if self.c.live.as_ref().unwrap().pb.pcur.page() != old.page {
            return;
        }
        let new = limits(self.e, &self.c).await;
        if old.n_left_out > 0 {
            *self.met.entry(LEFT_OUT).or_default() += 1;
        }
        if let Some(how) = rebuilt_by(&old, &new) {
            *self.met.entry(how).or_default() += 1;
        }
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
            let got = (t.read_u32(0).unwrap(), get_id(&t, 1));
            assert_eq!(got, (Some(pos.0), Some(pos.1 * STEP)), "{what}");
            return;
        }
        let mut t = self.c.clust_read_tuple_create();
        self.c.read_row(&mut t).await.unwrap();
        let got = (get_id(&t, 0), t.read_u32(1).unwrap());
        assert_eq!(got, (Some(pos.1 * STEP), Some(row.0)), "{what}");
        let body = t.col_get_value(2).unwrap().unwrap();
        assert!(body == &row.1[..], "{what}: the body of {pos:?}");
    }

    /// The end of a search or a move that should be on `want`.
    async fn arrives(&mut self, r: Result<()>, want: Option<Pos>, what: &str) {
        self.pos = want;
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

    /// Another transaction changes a row. `false`: its insert has to wait. The
    /// changes of the cursor's transaction lock rows, and page splits and
    /// merges can hand such a lock to the gap before a row, as in 1.0.6. No
    /// other wait is right.
    async fn other_changes(
        &mut self,
        trx: &Trx,
        id: u32,
        old: Option<&Row>,
        new: Option<&Row>,
    ) -> bool {
        let locks = &self.e.srv().unwrap().lock_sys;
        // Nobody ends the wait: this is the only task with transactions.
        let timeout = locks.lock_wait_timeout();
        locks.set_lock_wait_timeout(Some(Duration::from_millis(200)));
        let r = try_change(self.e, trx, id, old, new).await;
        locks.set_lock_wait_timeout(timeout);
        let Err(e) = r else { return true };
        assert_eq!(e.code(), DbErr::LockWaitTimeout);
        let own = self.trx.itrx().unwrap();
        assert_ne!(own.isolation_level(), IsolationLevel::ReadCommitted);
        let own = locks.trx_locks(TrxId(own.id()));
        let is_on_gap = |l: &LockInfo| {
            l.is_rec()
                && !l.is_waiting()
                && (l.is_gap() || l.heap_nos.contains(&PAGE_HEAP_NO_SUPREMUM))
        };
        assert!(own.iter().any(is_on_gap), "{id} waits for {own:?}");
        self.kept_out += 1;
        false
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
            if !self.other_changes(&trx, id, None, Some(&row)).await {
                return trx.rollback().await.unwrap();
            }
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
            let before = self.limits().await;
            self.unfill_some().await;
            self.compare(before).await;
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
        // A cursor on an index only knows where the row is if it has read it.
        if self.past || self.by_n && !(self.whole && self.has_whole) {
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
        let before = self.now.clone();
        for _ in 0..self.rng.random_range(1..30) {
            let id = self.random_id() * 2 + 1;
            let old = self.now.get(&id).cloned();
            let new = random_row(&mut self.rng);
            let new = self.rng.random_bool(0.7).then_some(new);
            let (old, id_) = (old.as_ref(), id * STEP);
            if !self.other_changes(&trx, id_, old, new.as_ref()).await {
                self.now = before;
                return trx.rollback().await.unwrap();
            }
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

async fn run(
    seed: u64,
    format: KeyFormat,
    keys: Keys,
    by_n: bool,
) -> (Vec<&'static str>, u32) {
    let dir = tempfile::tempdir().unwrap();
    let io = CrashIo::new();
    let e = start_small(dir.path(), format, keys, &io).await;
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
        dirty: false,
        past: false,
        view: now.clone(),
        committed: vec![(lsn, now.clone())],
        undo: None,
        before: now.clone(),
        filler: None,
        now,
        truncated: leaves_out(keys),
        met: BTreeMap::new(),
        kept_out: 0,
    };
    for next in &trxs[1..] {
        for step in 0..40 {
            let what = format!("seed {seed} step {step} by_n {by_n}");
            let kind = r.rng.random_range(0..100);
            // Only these steps change rows and leave the cursor where it is.
            let before = match kind {
                0..12 | 72..94 => r.limits().await,
                _ => None,
            };
            match kind {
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
            r.compare(before).await;
        }
        // Often, rows wait then.
        for _ in 0..r.rng.random_range(0..12) {
            r.moves("before the end").await;
        }
        r.unfill().await;
        r.next_trx(next).await;
    }
    let Run { c, now, met, kept_out, .. } = r;
    drop(c);
    // What was changed through the cursor went to the right rows.
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    c.set_match_mode(MatchMode::Exact);
    for id in 0..IDS + 10 {
        put_id(&mut key, 0, id * STEP);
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
    let met = met.into_iter().filter(|(_, n)| *n > 0);
    (met.map(|(step, _)| step).collect(), kept_out)
}

#[rstest]
#[case(KeyFormat::Typed, Keys::Number, false)]
#[case(KeyFormat::Typed, Keys::Number, true)]
#[case(KeyFormat::Normalized, Keys::Number, false)]
#[case(KeyFormat::Normalized, Keys::Number, true)]
#[case(KeyFormat::Normalized, Keys::Url, false)]
// With UUIDs, `by_n` is too small to have a leaf with two limits.
#[case(KeyFormat::Normalized, Keys::Url, true)]
#[case(KeyFormat::Normalized, Keys::Uuid, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scans_match_the_model(
    #[case] format: KeyFormat,
    #[case] keys: Keys,
    #[case] by_n: bool,
) {
    let seeds = std::env::var("INNODB_SCAN_SEEDS");
    let seeds = seeds.map_or(4, |n| n.parse().unwrap());
    let mut met = std::collections::BTreeSet::new();
    let mut kept_out: u64 = 0;
    for seed in 0..seeds {
        let (steps, n) = run(seed, format, keys, by_n).await;
        met.extend(steps);
        kept_out += u64::from(n);
    }
    // One in 40 seeds of all cases.
    assert!(kept_out <= 1 + seeds / 10, "{kept_out} inserts had to wait");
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
    if leaves_out(keys) {
        all.extend([SPLIT, LEFT_OUT]);
        if !by_n {
            all.push(MERGE);
        }
        all.sort_unstable();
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

/// While a cursor is on a row, another transaction inserts rows further on and
/// takes them back. So the page of the cursor is split, or gets the rows of its
/// neighbour, and then leaves out another number of bytes:
/// all its records move. The cursor still finds each row once.
#[rstest]
#[tokio::test]
async fn the_page_of_a_cursor_is_rebuilt(
    #[values(Keys::Url, Keys::Uuid)] keys: Keys,
    #[values(true, false)] up: bool,
    #[values(true, false)] locks: bool,
) {
    const N: u32 = 160;
    let dir = tempfile::tempdir().unwrap();
    let io = CrashIo::new();
    let e = start_small(dir.path(), KeyFormat::Normalized, keys, &io).await;
    let level = TrxLevel::RepeatableRead;
    let row = |id: u32| (id, Arc::new(vec![1; 400]));
    // In this order, no page is full.
    let trx = e.trx_begin(level).await.unwrap();
    for i in 0..N {
        let id = i * 37 % N * 100;
        change(&e, &trx, id, None, Some(&row(id))).await;
    }
    trx.commit().await.unwrap();
    let mut met = BTreeMap::new();
    for stop in 1..N - 10 {
        let reader = e.trx_begin(level).await.unwrap();
        let mut c = e.open_table("db/t", Some(&reader)).await.unwrap();
        if locks {
            c.lock(LckMode::Ix).await.unwrap();
            c.set_lock_mode(LckMode::X).await.unwrap();
        }
        let id_at = |i: u32| (if up { i } else { N - 1 - i }) * 100;
        let mut t = c.clust_read_tuple_create();
        for i in 0..N {
            let r = match (i, up) {
                (0, true) => c.first().await,
                (0, false) => c.last().await,
                (_, true) => c.next().await,
                (_, false) => c.prev().await,
            };
            assert_eq!(r, Ok(()), "stop {stop}: row {i}");
            c.read_row(&mut t).await.unwrap();
            assert_eq!(get_id(&t, 0), Some(id_at(i)), "stop {stop}");
            if i != stop {
                continue;
            }
            // The gap there isn't locked yet.
            let writer = e.trx_begin(level).await.unwrap();
            let first = id_at(i + 5) + 1;
            for n in 0..60 {
                writer.savepoint_take(&[n]).await.unwrap();
                let id = first + u32::from(n);
                let old = limits(&e, &c).await;
                change(&e, &writer, id, None, Some(&row(id))).await;
                let how = rebuilt_by(&old, &limits(&e, &c).await);
                *met.entry(how).or_insert(0) += 1;
            }
            for n in (0..60).rev() {
                let old = limits(&e, &c).await;
                writer.savepoint_rollback(Some(&[n])).await.unwrap();
                let how = rebuilt_by(&old, &limits(&e, &c).await);
                *met.entry(how).or_insert(0) += 1;
            }
            writer.commit().await.unwrap();
        }
        let r = if up { c.next().await } else { c.prev().await };
        assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
        drop(c);
        reader.commit().await.unwrap();
    }
    if leaves_out(keys) {
        for how in [MERGE, SPLIT] {
            assert!(met.contains_key(&Some(how)), "{how}: {met:?}");
        }
    }
}

/// The pages above the leaves of the index of `c`, with their high keys.
async fn inner_pages(e: &Engine, c: &Cursor<'_>) -> Vec<(u32, Vec<u8>)> {
    let srv = e.srv().unwrap().clone();
    let pb = &c.live.as_ref().unwrap().pb;
    let def = &pb.table.indexes[pb.index].def;
    let mut page = def.root_page_id();
    let mut all = Vec::new();
    loop {
        let g = srv.stack.pool.get(page, LatchMode::Shared, GetMode::Always);
        let g = g.await.unwrap().unwrap();
        let p = g.as_ref();
        page.page_no = if page_get_level(p) > 1 {
            let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
            let o = page_rec_get_offsets(p, rec, def, usize::MAX).unwrap();
            btr_node_ptr_get_child_page_no(p, rec, &o).unwrap()
        } else {
            let high = page_get_high_key(p);
            all.push((
                page.page_no,
                high.map_or(vec![], |k| k.bytes.to_vec()),
            ));
            btr_page_get_next(p)
        };
        if page.page_no == FILL_NULL {
            return all;
        }
    }
}

/// While a cursor is on a row, inner pages of the tree give pointers to each
/// other, because another transaction takes back many rows. The cursor, whose
/// way to the next pages goes through them, still finds each row once.
#[rstest]
#[tokio::test]
async fn inner_pages_shift_pointers_during_a_scan(
    #[values(true, false)] up: bool,
) {
    const N: u32 = 1500;
    const NEW: u32 = 900;
    if std::env::var("INNODB_PAGE_FORMAT").is_ok_and(|f| f == "plain") {
        // Inner pages of this format don't shift pointers.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let io = CrashIo::new();
    let format = KeyFormat::Normalized;
    let e = start_small(dir.path(), format, Keys::Long, &io).await;
    let level = TrxLevel::RepeatableRead;
    let row = |id: u32| (id, Arc::new(vec![1; 400]));
    // In this order, the inner pages are full.
    let trx = e.trx_begin(level).await.unwrap();
    for i in 0..N {
        change(&e, &trx, i * 1000, None, Some(&row(i))).await;
    }
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    // The last row below each inner page. A high key can end early.
    let mut ends = Vec::new();
    for (_, high) in inner_pages(&e, &c).await {
        let digits = high.iter().filter(|b| b.is_ascii_digit()).skip(4);
        let digits = digits.map(|&b| char::from(b)).collect::<String>();
        if !digits.is_empty() {
            let id: u32 = format!("{digits:0<8}").parse().unwrap();
            ends.push((id - 1) / 1000);
        }
    }
    drop(c);
    trx.commit().await.unwrap();
    let mut n_shifts = 0;
    for end in ends {
        let at = if up { end } else { N - 1 - end };
        let stop = at.saturating_sub(20);
        let reader = e.trx_begin(level).await.unwrap();
        let mut c = e.open_table("db/t", Some(&reader)).await.unwrap();
        let id_at = |i: u32| (if up { i } else { N - 1 - i }) * 1000;
        let writer = e.trx_begin(level).await.unwrap();
        for n in 0..NEW {
            if n % 30 == 0 {
                writer.savepoint_take(&n.to_be_bytes()).await.unwrap();
            }
            // The new pointers come to an inner page of their own.
            let id = end * 1000 + 1 + n;
            change(&e, &writer, id, None, Some(&row(id))).await;
        }
        let mut t = c.clust_read_tuple_create();
        for i in 0..N {
            let r = match (i, up) {
                (0, true) => c.first().await,
                (0, false) => c.last().await,
                (_, true) => c.next().await,
                (_, false) => c.prev().await,
            };
            assert_eq!(r, Ok(()), "stop {stop}: row {i}");
            c.read_row(&mut t).await.unwrap();
            assert_eq!(get_id(&t, 0), Some(id_at(i)), "stop {stop}");
            // Some rows are taken back at each row from there.
            let n = (i.wrapping_sub(stop) < NEW / 30)
                .then(|| NEW - 30 - (i - stop) * 30);
            if let Some(n) = n {
                let old = inner_pages(&e, &c).await;
                let n = n.to_be_bytes();
                writer.savepoint_rollback(Some(&n)).await.unwrap();
                let new = inner_pages(&e, &c).await;
                let is_same =
                    old.iter().map(|p| p.0).eq(new.iter().map(|p| p.0));
                n_shifts += u32::from(is_same && old != new);
            }
        }
        let r = if up { c.next().await } else { c.prev().await };
        assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
        writer.rollback().await.unwrap();
        drop(c);
        reader.commit().await.unwrap();
    }
    assert!(n_shifts > 0);
}

/// A move with locks is dropped while it reads the row of an index entry. The
/// cursor still changes the row that it is on. With read-ahead fewer moves wait
/// for a page, so fewer can be dropped.
#[rstest]
#[tokio::test]
async fn a_change_after_a_dropped_move(
    #[values((ReadAhead::Off, 10), (ReadAhead::Tree, 0))] (way, at_least): (
        ReadAhead,
        usize,
    ),
) {
    let dir = tempfile::tempdir().unwrap();
    let io = CrashIo::new();
    let (format, keys) = (KeyFormat::Typed, Keys::Number);
    let e = start_small_with(dir.path(), format, keys, &io, Some(way)).await;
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
    assert!(n_dropped > at_least, "{n_dropped}");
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

/// A reader waits for the undo page with the old version of a row. Meanwhile
/// others can change the row, because the reader has its page not latched, and
/// it finds the version all the same.
#[tokio::test]
async fn a_row_changes_while_a_read_waits_for_its_old_version() {
    let dir = tempfile::tempdir().unwrap();
    let (e, io) = ahead::Setup::new(ReadAhead::Off).start(dir.path()).await;
    // It looks for work once a second, and would read the undo page again.
    e.srv().unwrap().stop_purge_task().await;
    ahead::create(&e, "db/t").await;
    ahead::insert(&e, "db/t", 0..60).await;
    let reader = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&reader)).await.unwrap();
    ahead::find(&mut c, 50, SrchMode::Ge).await.unwrap();
    // More than one undo page, so that no other transaction gets them.
    ahead::delete(&e, "db/t", 0..50).await;
    let writer = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut w = e.open_table("db/t", Some(&writer)).await.unwrap();
    w.lock(LckMode::Ix).await.unwrap();
    let mut insert = async |i| {
        let mut row = w.clust_read_tuple_create();
        row.col_set_value(0, Some(&ahead::key(i))).unwrap();
        row.col_set_value(1, Some(b"new")).unwrap();
        w.insert_row(&row).await.unwrap();
    };
    insert(1).await;
    let pool = &e.srv().unwrap().stack.pool;
    let n = pool.stats().pages_total;
    pool.ensure_free(n - 16).await.unwrap();
    // The writer has its pages again, also that of row 0.
    insert(2).await;
    io.hold(Some("read ibdata1"));
    let has_read = Cell::new(false);
    let read = async {
        let found = ahead::find(&mut c, 0, SrchMode::Ge).await;
        has_read.set(true);
        found
    };
    let changes = async {
        while io.n_held() == 0 {
            assert!(!has_read.get(), "the undo page was in the pool");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let inserted = timeout(Duration::from_secs(10), insert(0)).await;
        io.hold(None);
        inserted.expect("the reader has the page of the row latched");
    };
    let (found, ()) = tokio::join!(read, changes);
    assert_eq!(found.unwrap(), 0);
    assert_eq!(ahead::number(&mut c).await, 0);
    drop((c, insert));
    drop(w);
    writer.commit().await.unwrap();
    reader.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
