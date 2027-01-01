//! Record locks and lock waits against the 1.0.6 C library.
//!
//! Two or three transactions, each on its own thread, run a small random
//! schedule in both engines: locking reads, inserts, updates and deletes in a
//! table with a unique secondary index and in a child that references it. A
//! step goes to one transaction, and has ended when each statement that still
//! runs waits for a lock. Then both engines must have the same transactions
//! that wait, results of the statements that have ended (rows, errors, who is
//! the victim of a deadlock), and lists of locks. A record in a lock list is
//! named by its key, not by its heap number.
//!
//! An old read view stays open during a schedule, so that purge, whose moments
//! nobody can predict, removes nothing. If a step lets several statements go
//! on at once, the result can depend on which of them is faster; such a
//! schedule may differ if it doesn't differ each time.
//!
//! One such race is so uneven that the test knows it ([`CHECKED_AGAIN`]). The
//! victim of a deadlock is being rolled back, and the cascade of another
//! statement comes to a row that it had locked. If the lock is still there, the
//! cascade waits and begins again, and then also locks the gap before the
//! entries that it has deleted itself. Both engines do that, but the rollback of
//! 1.0.6 is mostly the slower one.
//!
//! `LOCK_SCHEDULES=<n>` runs n schedules, and `LOCK_SEED=<n>` begins at another
//! seed.
//!
//! What is known to differ on purpose. A schedule ends where the first of these
//! comes up, because the engines may go on differently, and
//! `the_known_differences` shows each of them:
//!
//! * [`END`]: 1.0.6 locks the gap after the last row only at READ COMMITTED,
//!   where it shouldn't. Others can insert there after a locking search.
//! * [`GAP_KEPT`]: when a record is removed, the next one gets the locks on the
//!   gap before it. 1.0.6 forgets the S locks, and others can insert there. So
//!   two inserts that wait for a third one with the same unique key deadlock
//!   here if that is rolled back, and in 1.0.6 one of them gets on.
//! * [`DELETED_ROW`]: 1.0.6 locks only the record of a deleted row with S, not
//!   the gap. When purge removes the record, the key is free.
//! * [`NEW_ENTRY`]: a transaction inserts a row whose key a deleted row has. It
//!   has a lock on the new entries of the secondary indexes, which 1.0.6
//!   overlooks.
//! * [`UNDONE`]: 1.0.6 puts the lock of a change into its list when somebody
//!   comes who only wants the gap before the record. If the change is undone,
//!   the lock goes to the gap, where nobody needs it. We don't put it there.
//! * [`AGAIN`]: a search that has waited for the entry with a unique key begins
//!   again, and finds another row that has got the key, with an entry before the
//!   old one. 1.0.6 goes on from there and overlooks it. It does the same after
//!   a wait for the lock on the table, but through the API a cursor has that
//!   lock before it searches.
//! * [`VICTIM`]: of two transactions in a deadlock, the one with fewer changes
//!   and locks goes. That lock in the list counts, too.
//!
//! One more can't come up with three transactions. If the chain of those who wait
//! for each other gets too long to follow, both engines roll back the one that
//! asked. Ours doesn't if nobody can wait for that one, because all its locks are
//! on tables and nobody waits for a table: then there is no deadlock to look for.
//!
//! Three differences don't end a schedule: that lock in the list, as long as
//! nothing is undone; the granted lock of an insert that has waited for a gap,
//! which keeps nobody out; and a lock on a gap beside one that covers it.
//! Whether the last two are there can depend on the moment: if the page that
//! tells who holds an entry is latched, our engine locks the gap and tries
//! again, where 1.0.6 waits for the latch.
//!
//! In 1.0.6 an insert doesn't lock its table with IX; here the programs do it
//! for both engines.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_locks
//! ```
#![cfg(feature = "c-oracle")]

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fmt,
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use harness::formats::{FORMATS, rerun_in};
use innodb::{
    api::{self as ib, DbErr, LckMode, MatchMode, SrchMode, TblFmt, TrxLevel},
    dict::dict0crea::{FkAction, ForeignKeySpec},
    fut::fut0fut::FilePages,
    lock::lock0types::{
        LOCK_GAP, LOCK_INSERT_INTENTION, LOCK_REC, LOCK_REC_NOT_GAP,
        LOCK_WAIT, LockMode,
    },
    page::page0page::page_find_rec_with_heap_no,
    row::row0types::RecCopy,
    tests::test0locks::{LocksOf, add_foreign_key},
};
use innodb_oracle::{self as ora, IbErr, Oracle};
use rand::{Rng, SeedableRng, seq::IndexedRandom};
use rand_chacha::ChaCha8Rng;
use tokio::runtime::Runtime;

/// `(a INT UNSIGNED PRIMARY KEY, b INT UNSIGNED, c INT UNSIGNED)`.
type Row = [Option<u32>; 3];

/// The indexes of both tables. That on `b` is unique in the parent only.
const INDEXES: [&str; 3] = ["PRIMARY", "by_b", "by_c"];

const PARENT: [Row; 7] = [
    [Some(2), Some(4), Some(1)],
    [Some(4), Some(2), None],
    [Some(6), None, Some(1)],
    [Some(8), Some(8), Some(2)],
    [Some(LAST), Some(LAST), Some(LAST)],
    [Some(LAST + 1), Some(LAST + 1), Some(LAST + 1)],
    [Some(LAST + 2), Some(LAST + 2), Some(LAST + 2)],
];
const CHILD: [Row; 7] = [
    [Some(1), Some(2), Some(1)],
    [Some(3), Some(4), Some(2)],
    [Some(5), None, Some(1)],
    [Some(7), Some(4), None],
    [Some(LAST), Some(LAST), Some(LAST)],
    [Some(LAST + 1), Some(LAST + 1), Some(LAST + 1)],
    [Some(LAST + 2), Some(LAST + 2), Some(LAST + 2)],
];

/// The last rows of each index have at least this value. Nobody changes them,
/// so that no search comes to the end of an index, where the locks differ from
/// 1.0.6 ([`END`]).
const LAST: u32 = 100;

// ---------------------------------------------------------------------------
// Schedules.

/// Where a cursor begins, and which way it goes.
#[derive(Clone, Debug)]
struct Search {
    child: bool,
    /// Of [`INDEXES`].
    index: usize,
    lock: LckMode,
    /// `None` begins at an end of the index.
    key: Option<(Option<u32>, SrchMode)>,
    exact: bool,
    back: bool,
    limit: usize,
}

#[derive(Clone, Debug)]
enum Op {
    Read(Search),
    Insert {
        child: bool,
        row: Row,
    },
    /// Changes these columns of the first row of the search.
    Update(Search, [Option<Option<u32>>; 3]),
    /// Deletes the first row of the search.
    Delete(Search),
    LockTable {
        child: bool,
        mode: LckMode,
    },
    Commit,
    Rollback,
}

#[derive(Clone)]
struct Schedule {
    /// The isolation level of each transaction.
    levels: Vec<TrxLevel>,
    /// What a change of the parent does to the child.
    action: FkAction,
    /// The column of the parent that `b` of the child references.
    parent_col: usize,
    /// The number of a transaction, and what it does. A transaction that
    /// waits skips its step, and one that has ended begins again.
    steps: Vec<(usize, Op)>,
}

impl fmt::Display for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let col = ["a", "b"][self.parent_col];
        writeln!(
            f,
            "levels {:?}, child(b) references parent({col}) {:?}",
            self.levels, self.action
        )?;
        for (n, (s, op)) in self.steps.iter().enumerate() {
            writeln!(f, "  {n}: T{s} {op:?}")?;
        }
        Ok(())
    }
}

fn column(rng: &mut ChaCha8Rng, col: usize) -> Option<u32> {
    match col {
        0 => Some(rng.random_range(1..10)),
        1 => rng.random_bool(0.85).then(|| rng.random_range(1..10)),
        _ => rng.random_bool(0.8).then(|| rng.random_range(1..4)),
    }
}

fn search(rng: &mut ChaCha8Rng) -> Search {
    let index = *[0, 0, 1, 1, 2].choose(rng).unwrap();
    let modes = [SrchMode::Ge, SrchMode::Ge, SrchMode::G, SrchMode::Le];
    let mode = *modes.choose(rng).unwrap();
    let key = rng.random_bool(0.8).then(|| (column(rng, index), mode));
    let exact = key.is_some() && mode == SrchMode::Ge && rng.random_bool(0.6);
    Search {
        child: rng.random_bool(0.4),
        index,
        lock: LckMode::X,
        key,
        exact,
        back: key.is_some() && !exact && rng.random_bool(0.3),
        limit: rng.random_range(1..4),
    }
}

impl Schedule {
    fn new(seed: u64) -> Schedule {
        let rng = &mut ChaCha8Rng::seed_from_u64(seed);
        let levels = [
            TrxLevel::ReadUncommitted,
            TrxLevel::ReadCommitted,
            TrxLevel::RepeatableRead,
            TrxLevel::RepeatableRead,
            TrxLevel::Serializable,
        ];
        let actions =
            [FkAction::Restrict, FkAction::Cascade, FkAction::SetNull];
        let n = rng.random_range(2..4);
        Schedule {
            levels: (0..n).map(|_| *levels.choose(rng).unwrap()).collect(),
            action: *actions.choose(rng).unwrap(),
            parent_col: rng.random_range(0..2),
            steps: (0..rng.random_range(6..20))
                .map(|_| (rng.random_range(0..n), Self::op(rng)))
                .collect(),
        }
    }

    fn op(rng: &mut ChaCha8Rng) -> Op {
        let child = rng.random_bool(0.5);
        match rng.random_range(0..100) {
            0..32 => {
                let lock = [LckMode::None, LckMode::S, LckMode::X, LckMode::X];
                let lock = *lock.choose(rng).unwrap();
                let s = search(rng);
                // 1.0.6 crashes when a cursor goes on after such a read.
                let exact = s.exact && lock != LckMode::None;
                Op::Read(Search { lock, exact, ..s })
            }
            32..54 => {
                let row = [0, 1, 2].map(|c| column(rng, c));
                Op::Insert { child, row }
            }
            54..72 => {
                let mut set = [None; 3];
                for (c, v) in set.iter_mut().enumerate() {
                    if rng.random_bool([0.25, 0.6, 0.4][c]) {
                        *v = Some(column(rng, c));
                    }
                }
                Op::Update(Search { limit: 1, ..search(rng) }, set)
            }
            72..86 => Op::Delete(Search { limit: 1, ..search(rng) }),
            86..89 => {
                let modes = [LckMode::Is, LckMode::Ix, LckMode::S, LckMode::X];
                Op::LockTable { child, mode: *modes.choose(rng).unwrap() }
            }
            89..96 => Op::Commit,
            _ => Op::Rollback,
        }
    }
}

// ---------------------------------------------------------------------------
// The engines.

/// What a statement gave, and whether its transaction is still open.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Outcome {
    result: Result<Vec<Row>, DbErr>,
    open: bool,
}

/// One transaction after the other, on one thread.
trait Session {
    /// Begins a transaction, and returns what [`Db`] calls it.
    fn begin(&mut self, level: TrxLevel) -> u64;
    fn run(&mut self, op: &Op) -> Result<Vec<Row>, DbErr>;
    fn is_open(&self) -> bool;
    fn end(&mut self, commit: bool) -> Result<(), DbErr>;
}

trait Db: Sync {
    fn name(&self) -> &'static str;
    /// Creates the tables of schedule `n` and their rows.
    fn create(&self, n: usize, schedule: &Schedule);
    fn drop_tables(&self, n: usize);
    /// A session that works on the tables of schedule `n`.
    fn session(&self, n: usize) -> Box<dyn Session + '_>;
    /// Whether all of these transactions, and no others, wait for a lock.
    fn all_wait(&self, trxs: &[u64]) -> bool;
    /// The locks of a transaction, or `None` if it isn't at rest yet.
    fn locks(&self, trx: u64) -> Option<Locks>;
}

fn table(n: usize, child: bool) -> String {
    format!("{}{n}", if child { "child" } else { "parent" })
}

/// The locks of a transaction.
#[derive(Clone, Debug, Default)]
struct Locks {
    list: BTreeSet<Lock>,
    /// The number of locks with some records in each. The one of two
    /// transactions with fewer changes and locks is the victim of a deadlock.
    n: usize,
}

/// A table lock, or a record lock on one record.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Lock {
    /// `table`, or `table.index`.
    on: String,
    rec: String,
    type_mode: u32,
}

impl Lock {
    fn new(
        table: &str,
        index: Option<&str>,
        type_mode: u32,
        heap_no: usize,
        rec: Option<(bool, Vec<Option<Vec<u8>>>)>,
    ) -> Lock {
        let table = table.rsplit('/').next().unwrap();
        let table = table.trim_end_matches(|c: char| c.is_ascii_digit());
        let Some(index) = index else {
            return Lock { on: table.into(), rec: String::new(), type_mode };
        };
        let rec = match (heap_no, rec) {
            (0, _) => "infimum".into(),
            (1, _) => "supremum".into(),
            (n, None) => format!("no record {n}"),
            (_, Some((deleted, key))) => {
                let key = Vec::from_iter(key.iter().map(|f| match f {
                    None => "NULL".into(),
                    Some(b) => {
                        // The API stores an unsigned number like a signed
                        // one, with its first bit changed.
                        let v = b.as_slice().try_into().unwrap();
                        (u32::from_be_bytes(v) ^ 1 << 31).to_string()
                    }
                }));
                let mark = if deleted { " deleted" } else { "" };
                format!("({}){mark}", key.join(","))
            }
        };
        Lock { on: format!("{table}.{index}"), rec, type_mode }
    }

    fn is_waiting(&self) -> bool {
        self.type_mode & LOCK_WAIT != 0
    }

    /// Whether an insert has waited for this gap, and got it. That keeps
    /// nobody out.
    fn is_past_insert(&self) -> bool {
        self.type_mode & LOCK_INSERT_INTENTION != 0 && !self.is_waiting()
    }

    /// Whether this is a lock on a gap, and the transaction, whose locks are
    /// `all`, also has one on the gap and its record, or waits for it.
    fn is_covered(&self, all: &BTreeSet<Lock>) -> bool {
        let type_mode = self.type_mode & !LOCK_GAP;
        type_mode != self.type_mode
            && [type_mode, type_mode | LOCK_WAIT]
                .into_iter()
                .any(|m| all.contains(&Lock { type_mode: m, ..self.clone() }))
    }

    /// Whether it is in a clustered index.
    fn is_of_row(&self) -> bool {
        self.on.ends_with("PRIMARY")
    }

    fn is_deleted(&self) -> bool {
        self.rec.ends_with("deleted")
    }
}

impl fmt::Display for Lock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = LockMode::from_type_mode(self.type_mode).as_str();
        write!(f, "{mode} {} {}", self.on, self.rec)?;
        for (flag, text) in [
            (LOCK_GAP, "gap"),
            (LOCK_REC_NOT_GAP, "record only"),
            (LOCK_INSERT_INTENTION, "insert"),
            (LOCK_WAIT, "WAITS"),
        ] {
            if self.type_mode & flag != 0 {
                write!(f, " {text}")?;
            }
        }
        Ok(())
    }
}

fn changed(old: Row, set: &[Option<Option<u32>>; 3]) -> Row {
    [0, 1, 2].map(|c| set[c].unwrap_or(old[c]))
}

fn not_found(e: DbErr) -> bool {
    matches!(e, DbErr::RecordNotFound | DbErr::EndOfIndex)
}

// ---------------------------------------------------------------------------
// Our engine.

struct Ours {
    rt: Runtime,
    engine: ib::Engine,
    /// The transactions of the current schedule; 1 is the first.
    trxs: Mutex<Vec<LocksOf>>,
    _dir: tempfile::TempDir,
}

struct OurSession<'a> {
    db: &'a Ours,
    n: usize,
    trx: Option<ib::Trx>,
}

impl Ours {
    fn new() -> Ours {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut cfg = ib::Config::new();
        let home = format!("{}/", dir.path().display());
        cfg.set_text("data_home_dir", &home).unwrap();
        cfg.set_text("log_group_home_dir", &home).unwrap();
        let engine = rt.block_on(async {
            let start = ib::Engine::startup(cfg, Some("Barracuda"));
            let e = start.await.unwrap();
            e.database_create("test").await.unwrap();
            e
        });
        engine.srv().unwrap().lock_sys.set_lock_wait_timeout(None);
        Ours { rt, engine, trxs: Mutex::default(), _dir: dir }
    }

    async fn create_table(&self, n: usize, child: bool) {
        let name = format!("test/{}", table(n, child));
        let mut s = ib::TableSchema::new(&name, TblFmt::Compact, 0).unwrap();
        for c in ["a", "b", "c"] {
            let attr = if c == "a" {
                ib::ColAttr::UNSIGNED | ib::ColAttr::NOT_NULL
            } else {
                ib::ColAttr::UNSIGNED
            };
            s.add_col(c, ib::ColType::Int, attr, 0, 4).unwrap();
        }
        for (i, index) in INDEXES.iter().enumerate() {
            let mut index = s.add_index(index).unwrap();
            index.add_col(["a", "b", "c"][i], 0).unwrap();
            if i == 0 {
                index.set_clustered();
            }
            if i == 1 && !child {
                index.set_unique();
            }
        }
        let trx = self.engine.trx_begin(TrxLevel::RepeatableRead);
        let trx = trx.await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_create(&s).await.unwrap();
        trx.commit().await.unwrap();
    }
}

impl Db for Ours {
    fn name(&self) -> &'static str {
        "ours"
    }

    fn create(&self, n: usize, schedule: &Schedule) {
        self.rt.block_on(async {
            self.create_table(n, false).await;
            self.create_table(n, true).await;
            let parent = format!("test/{}", table(n, false));
            let col = ["a", "b"][schedule.parent_col];
            let mut key = ForeignKeySpec::new(&["b"], &parent, &[col]);
            key.on_delete = schedule.action;
            key.on_update = schedule.action;
            let child = format!("test/{}", table(n, true));
            add_foreign_key(&self.engine, &child, key).await;
        });
        fill(&mut *self.session(n));
    }

    fn drop_tables(&self, n: usize) {
        self.trxs.lock().unwrap().clear();
        self.rt.block_on(async {
            for child in [true, false] {
                let trx = self.engine.trx_begin(TrxLevel::RepeatableRead);
                let trx = trx.await.unwrap();
                trx.schema_lock_exclusive().await.unwrap();
                let name = format!("test/{}", table(n, child));
                trx.table_drop(&name).await.unwrap();
                trx.commit().await.unwrap();
            }
        });
    }

    fn session(&self, n: usize) -> Box<dyn Session + '_> {
        Box::new(OurSession { db: self, n, trx: None })
    }

    fn all_wait(&self, trxs: &[u64]) -> bool {
        self.engine.srv().unwrap().lock_sys.n_suspended() == trxs.len()
    }

    fn locks(&self, trx: u64) -> Option<Locks> {
        let srv = self.engine.srv().unwrap();
        let mut locks = Vec::new();
        let infos =
            self.trxs.lock().unwrap()[trx as usize - 1].get(&self.engine);
        let n = infos.len();
        for lock in infos {
            let table = srv.adapters.row_env().table(lock.table_id)?;
            let name = table.dict.name.to_string();
            let Some(index) = lock.index else {
                locks.push(Lock::new(&name, None, lock.type_mode, 0, None));
                continue;
            };
            let index = table
                .indexes
                .iter()
                .find(|i| i.dict.id == index.index_id)
                .unwrap();
            let index_name = index.dict.name.to_string();
            let page = self.rt.block_on(async {
                let mut io = srv.io.mtr().await.unwrap();
                let id = lock.page_id.unwrap();
                io.page(id.space_id, id.page_no).await.unwrap().to_vec()
            });
            // `dict_index_get_n_unique_in_tree`.
            let n_unique = if index_name == "PRIMARY" { 1 } else { 2 };
            for heap_no in lock.heap_nos {
                let rec = page_find_rec_with_heap_no(&page, heap_no)
                    .filter(|_| heap_no > 1)
                    .map(|rec| {
                        let rec = RecCopy::from_buf(&page, rec, &index.def);
                        let rec = rec.unwrap();
                        let values = index.values(&rec).unwrap();
                        let key = (0..n_unique)
                            .map(|i| values.get(i).unwrap().map(Vec::from))
                            .collect();
                        (rec.is_deleted(), key)
                    });
                locks.push(Lock::new(
                    &name,
                    Some(&index_name),
                    lock.type_mode,
                    heap_no,
                    rec,
                ));
            }
        }
        Some(Locks { list: locks.into_iter().collect(), n })
    }
}

fn our_row(t: &ib::Tuple) -> Row {
    [0, 1, 2].map(|c| t.read_u32(c).unwrap())
}

fn set_ours(t: &mut ib::Tuple, c: usize, v: Option<u32>) {
    match v {
        Some(v) => t.write_u32(c, v).unwrap(),
        None => t.col_set_value(c, None).unwrap(),
    }
}

impl<'a> OurSession<'a> {
    async fn open(&self, child: bool) -> ib::Result<ib::Cursor<'_>> {
        let name = format!("test/{}", table(self.n, child));
        self.db.engine.open_table(&name, self.trx.as_ref()).await
    }

    /// A cursor on the first row of a search.
    async fn seek(&self, s: &Search) -> ib::Result<ib::Cursor<'_>> {
        let mut cur = self.open(s.child).await?;
        if s.index != 0 {
            cur = cur.open_index_using_name(INDEXES[s.index]).await?;
            cur.set_cluster_access();
        }
        if s.lock != LckMode::None {
            cur.set_lock_mode(s.lock).await?;
        }
        if s.exact {
            cur.set_match_mode(MatchMode::Exact);
        }
        match s.key {
            None if s.back => cur.last().await?,
            None => cur.first().await?,
            Some((v, mode)) => {
                let mut key = if s.index == 0 {
                    cur.clust_search_tuple_create()
                } else {
                    cur.sec_search_tuple_create()
                };
                set_ours(&mut key, 0, v);
                cur.moveto(&key, mode).await.into_result()?;
            }
        }
        Ok(cur)
    }

    async fn read(&self, s: &Search, rows: &mut Vec<Row>) -> ib::Result<()> {
        let mut cur = self.seek(s).await?;
        let mut t = cur.clust_read_tuple_create();
        loop {
            cur.read_row(&mut t).await?;
            rows.push(our_row(&t));
            t.clear();
            if rows.len() == s.limit {
                return Ok(());
            }
            if s.back { cur.prev().await? } else { cur.next().await? }
        }
    }

    async fn statement(&self, op: &Op) -> ib::Result<Vec<Row>> {
        let mut rows = Vec::new();
        match op {
            Op::Read(s) => match self.read(s, &mut rows).await {
                Err(e) if !not_found(e.code()) => return Err(e),
                _ => {}
            },
            Op::Insert { child, row } => {
                let mut cur = self.open(*child).await?;
                cur.lock(LckMode::Ix).await?;
                let mut t = cur.clust_read_tuple_create();
                for (c, v) in row.iter().enumerate() {
                    set_ours(&mut t, c, *v);
                }
                cur.insert_row(&t).await?;
            }
            Op::Update(s, set) => {
                let mut cur = self.seek(s).await?;
                let mut old = cur.clust_read_tuple_create();
                cur.read_row(&mut old).await?;
                rows.push(our_row(&old));
                if rows[0][0] >= Some(LAST) {
                    return Ok(rows);
                }
                let mut new = cur.clust_read_tuple_create();
                for (c, v) in changed(rows[0], set).into_iter().enumerate() {
                    set_ours(&mut new, c, v);
                }
                cur.update_row(&old, &new).await?;
            }
            Op::Delete(s) => {
                let mut cur = self.seek(s).await?;
                let mut old = cur.clust_read_tuple_create();
                cur.read_row(&mut old).await?;
                rows.push(our_row(&old));
                if rows[0][0] < Some(LAST) {
                    cur.delete_row().await?;
                }
            }
            Op::LockTable { child, mode } => {
                self.open(*child).await?.lock(*mode).await?;
            }
            Op::Commit | Op::Rollback => unreachable!(),
        }
        Ok(rows)
    }
}

impl Session for OurSession<'_> {
    fn begin(&mut self, level: TrxLevel) -> u64 {
        let begin = self.db.engine.trx_begin(level);
        let trx = self.trx.insert(self.db.rt.block_on(begin).unwrap());
        let mut trxs = self.db.trxs.lock().unwrap();
        trxs.push(LocksOf::new(trx));
        trxs.len() as u64
    }

    fn run(&mut self, op: &Op) -> Result<Vec<Row>, DbErr> {
        self.db.rt.block_on(self.statement(op)).map_err(|e| e.code())
    }

    fn is_open(&self) -> bool {
        self.trx.as_ref().unwrap().state() == ib::TrxState::Active
    }

    fn end(&mut self, commit: bool) -> Result<(), DbErr> {
        let trx = self.trx.take().unwrap();
        self.db
            .rt
            .block_on(async {
                if commit { trx.commit().await } else { trx.rollback().await }
            })
            .map_err(|e| e.code())
    }
}

// ---------------------------------------------------------------------------
// 1.0.6.

struct Theirs(Oracle);

struct TheirSession<'a> {
    db: &'a Oracle,
    n: usize,
    trx: Option<ora::Trx<'a>>,
}

impl Theirs {
    fn new() -> Theirs {
        let oracle = Oracle::acquire();
        oracle.cfg_set_int("lock_wait_timeout", 1 << 30).unwrap();
        Theirs(oracle)
    }

    fn create_table(&self, name: &str, child: bool) {
        let name = self.0.table_name(name);
        let s = self.0.table_schema(&name, ora::TableFormat::Compact, 0);
        let mut s = s.unwrap();
        for c in ["a", "b", "c"] {
            let attr = if c == "a" {
                ora::ColAttr::UNSIGNED | ora::ColAttr::NOT_NULL
            } else {
                ora::ColAttr::UNSIGNED
            };
            s.add_col(c, ora::ColType::Int, attr, 4).unwrap();
        }
        for (i, index) in INDEXES.iter().enumerate() {
            let mut index = s.add_index(index).unwrap();
            index.add_col(["a", "b", "c"][i], 0).unwrap();
            if i == 0 {
                index.set_clustered().unwrap();
            }
            if i == 1 && !child {
                index.set_unique().unwrap();
            }
        }
        self.0.create_table(&s).unwrap();
    }
}

impl Db for Theirs {
    fn name(&self) -> &'static str {
        "1.0.6"
    }

    fn create(&self, n: usize, schedule: &Schedule) {
        let o = &self.0;
        self.create_table(&table(n, false), false);
        // Renaming the child loads its constraint.
        let tmp = format!("tmp{n}");
        self.create_table(&tmp, true);
        let col = ["a", "b"][schedule.parent_col];
        let mut key = ForeignKeySpec::new(&["b"], "", &[col]);
        key.on_delete = schedule.action;
        key.on_update = schedule.action;
        let id = format!("{}/fk{n}", o.db());
        o.exec_ddl_sql(&format!(
            "PROCEDURE P () IS\nBEGIN\n\
             INSERT INTO SYS_FOREIGN VALUES('{id}', '{}', '{}', {});\n\
             INSERT INTO SYS_FOREIGN_COLS VALUES('{id}', 0, 'b', '{col}');\n\
             END;\n",
            o.table_name(&tmp),
            o.table_name(&table(n, false)),
            1 + (key.type_() << 24)
        ))
        .unwrap();
        o.rename_table(&o.table_name(&tmp), &o.table_name(&table(n, true)))
            .unwrap();
        fill(&mut *self.session(n));
    }

    fn drop_tables(&self, n: usize) {
        for child in [true, false] {
            self.0.drop_table(&self.0.table_name(&table(n, child))).unwrap();
        }
    }

    fn session(&self, n: usize) -> Box<dyn Session + '_> {
        Box::new(TheirSession { db: &self.0, n, trx: None })
    }

    fn all_wait(&self, trxs: &[u64]) -> bool {
        let trxs =
            Vec::from_iter(trxs.iter().map(|t| *t as ora::sys::ib_trx_t));
        // SAFETY: `Side` only asks for transactions that have not ended.
        unsafe { self.0.all_wait(&trxs) }
    }

    fn locks(&self, trx: u64) -> Option<Locks> {
        // SAFETY: as above.
        let lines = unsafe { self.0.locks(trx as ora::sys::ib_trx_t) }?;
        let n = lines.iter().map(|l| l.lock).collect::<BTreeSet<_>>().len();
        let lock = |l: ora::LockLine| {
            Lock::new(
                &l.table,
                l.index.as_deref(),
                l.type_mode,
                l.heap_no as usize,
                l.rec,
            )
        };
        Some(Locks { list: lines.into_iter().map(lock).collect(), n })
    }
}

fn their_mode(m: LckMode) -> ora::LockMode {
    match m {
        LckMode::Is => ora::LockMode::IntentionShared,
        LckMode::Ix => ora::LockMode::IntentionExclusive,
        LckMode::S => ora::LockMode::Shared,
        LckMode::X => ora::LockMode::Exclusive,
        LckMode::None | LckMode::NotUsed => ora::LockMode::None,
    }
}

fn their_row(t: &ora::Tuple<'_>) -> Row {
    [0, 1, 2].map(|c| {
        (t.col_len(c) != ora::SQL_NULL).then(|| t.read_u32(c).unwrap())
    })
}

fn set_theirs(t: &mut ora::Tuple<'_>, c: usize, v: Option<u32>) {
    match v {
        Some(v) => t.write_u32(c, v).unwrap(),
        None => t.set_null(c).unwrap(),
    }
}

impl TheirSession<'_> {
    fn open(&self, child: bool) -> Result<ora::Cursor<'_>, IbErr> {
        let name = self.db.table_name(&table(self.n, child));
        self.trx.as_ref().unwrap().open_table(&name)
    }

    fn seek(&self, s: &Search) -> Result<ora::Cursor<'_>, IbErr> {
        let mut cur = self.open(s.child)?;
        if s.index != 0 {
            cur = cur.open_index(INDEXES[s.index])?;
            cur.set_cluster_access();
        }
        if s.lock != LckMode::None {
            cur.set_lock_mode(their_mode(s.lock))?;
        }
        if s.exact {
            cur.set_match_mode(ora::MatchMode::ExactMatch);
        }
        match s.key {
            None if s.back => cur.last()?,
            None => cur.first()?,
            Some((v, mode)) => {
                let mut key = if s.index == 0 {
                    cur.clust_search_tuple()
                } else {
                    cur.sec_search_tuple()
                };
                set_theirs(&mut key, 0, v);
                let mode = match mode {
                    SrchMode::G => ora::SearchMode::G,
                    SrchMode::Ge => ora::SearchMode::Ge,
                    SrchMode::L => ora::SearchMode::L,
                    SrchMode::Le => ora::SearchMode::Le,
                };
                cur.moveto(&key, mode)?;
            }
        }
        Ok(cur)
    }

    fn read(&self, s: &Search, rows: &mut Vec<Row>) -> Result<(), IbErr> {
        let cur = self.seek(s)?;
        let mut t = cur.clust_read_tuple();
        loop {
            cur.read_row(&mut t)?;
            rows.push(their_row(&t));
            t.clear();
            if rows.len() == s.limit {
                return Ok(());
            }
            if s.back { cur.prev()? } else { cur.next()? }
        }
    }

    fn statement(&self, op: &Op) -> Result<Vec<Row>, IbErr> {
        let mut rows = Vec::new();
        match op {
            Op::Read(s) => match self.read(s, &mut rows) {
                Ok(()) | Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => {}
                Err(e) => return Err(e),
            },
            Op::Insert { child, row } => {
                let cur = self.open(*child)?;
                cur.lock(ora::LockMode::IntentionExclusive)?;
                let mut t = cur.clust_read_tuple();
                for (c, v) in row.iter().enumerate() {
                    set_theirs(&mut t, c, *v);
                }
                cur.insert_row(&t)?;
            }
            Op::Update(s, set) => {
                let cur = self.seek(s)?;
                let mut old = cur.clust_read_tuple();
                cur.read_row(&mut old)?;
                rows.push(their_row(&old));
                if rows[0][0] >= Some(LAST) {
                    return Ok(rows);
                }
                let mut new = cur.clust_read_tuple();
                for (c, v) in changed(rows[0], set).into_iter().enumerate() {
                    set_theirs(&mut new, c, v);
                }
                cur.update_row(&old, &new)?;
            }
            Op::Delete(s) => {
                let cur = self.seek(s)?;
                let mut old = cur.clust_read_tuple();
                cur.read_row(&mut old)?;
                rows.push(their_row(&old));
                if rows[0][0] < Some(LAST) {
                    cur.delete_row()?;
                }
            }
            Op::LockTable { child, mode } => {
                self.open(*child)?.lock(their_mode(*mode))?;
            }
            Op::Commit | Op::Rollback => unreachable!(),
        }
        Ok(rows)
    }
}

fn their_err(e: IbErr) -> DbErr {
    DbErr::from_i32(e.raw() as i32).expect("1.0.6 error code")
}

impl Session for TheirSession<'_> {
    fn begin(&mut self, level: TrxLevel) -> u64 {
        let trx = self.db.begin(match level {
            TrxLevel::ReadUncommitted => ora::TrxLevel::ReadUncommitted,
            TrxLevel::ReadCommitted => ora::TrxLevel::ReadCommitted,
            TrxLevel::RepeatableRead => ora::TrxLevel::RepeatableRead,
            TrxLevel::Serializable => ora::TrxLevel::Serializable,
        });
        self.trx.insert(trx).as_raw() as u64
    }

    fn run(&mut self, op: &Op) -> Result<Vec<Row>, DbErr> {
        self.statement(op).map_err(their_err)
    }

    fn is_open(&self) -> bool {
        self.trx.as_ref().unwrap().state() == ora::TrxState::Active
    }

    fn end(&mut self, commit: bool) -> Result<(), DbErr> {
        let trx = self.trx.take().unwrap();
        let r = if commit { trx.commit() } else { trx.rollback() };
        r.map_err(their_err)
    }
}

// ---------------------------------------------------------------------------
// Running a schedule.

/// Writes the first rows.
fn fill(s: &mut dyn Session) {
    s.begin(TrxLevel::RepeatableRead);
    for (child, rows) in [(false, PARENT), (true, CHILD)] {
        for row in rows {
            s.run(&Op::Insert { child, row }).unwrap();
        }
    }
    s.end(true).unwrap();
}

/// All rows in the order of an index.
fn all_rows(child: bool, index: usize) -> Op {
    let lock = LckMode::None;
    let limit = usize::MAX;
    let (key, exact, back) = (None, false, false);
    Op::Read(Search { child, index, lock, key, exact, back, limit })
}

/// What a transaction does after a step.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Now {
    /// Nothing, since an earlier step.
    Idle,
    Waits,
    Ended(Outcome),
}

/// An engine after a step.
#[derive(Clone, Debug)]
struct State {
    now: Vec<Now>,
    locks: Vec<Locks>,
}

impl State {
    /// Whether a transaction waits as in [`AGAIN`].
    fn may_search_again(&self, s: usize) -> bool {
        self.locks[s].list.iter().any(|l| {
            l.on == "parent.by_b"
                && l.is_waiting()
                && l.type_mode & (LOCK_REC_NOT_GAP | LOCK_INSERT_INTENTION)
                    == LOCK_REC_NOT_GAP
        })
    }

    fn has_victim(&self) -> bool {
        self.now.iter().any(|now| {
            matches!(now, Now::Ended(o) if o.result == Err(DbErr::Deadlock))
        })
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (s, (now, locks)) in self.now.iter().zip(&self.locks).enumerate() {
            writeln!(f, "    T{s} {now:?}, {} locks", locks.n)?;
            for lock in &locks.list {
                writeln!(f, "        {lock}")?;
            }
        }
        Ok(())
    }
}

/// How the two engines compare after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Same,
    /// They differ in a way that is known (see the head of this file), and may
    /// go on differently.
    Known(&'static str),
    Differs,
}

const END: &str = "a search locks the gap at the end of an index";
const GAP_KEPT: &str = "the gap before a removed record stays locked";
const DELETED_ROW: &str = "an S lock on a deleted row covers the gap";
const NEW_ENTRY: &str = "a new entry of a row that was deleted is locked";
const UNDONE: &str = "a change that was undone leaves no lock on the gap";
const AGAIN: &str = "a search begins again after a wait";
const CHECKED_AGAIN: &str = "a cascade has begun again in one engine";
const VICTIM: &str = "another victim, because 1.0.6 counts one more lock";

/// Compares the engines after the step `op`. `before` is their state before.
fn compare(
    op: &Op,
    before: Option<&[State; 2]>,
    [ours, theirs]: &[State; 2],
) -> Verdict {
    let x_record = LOCK_REC | LOCK_REC_NOT_GAP | LockMode::X.bits();
    let sides = ours.locks.iter().zip(&theirs.locks);
    let only = Vec::from_iter(sides.map(|(ours, theirs)| {
        let only = |a: &BTreeSet<Lock>, b: &BTreeSet<Lock>| {
            let counts = |l: &&Lock| !l.is_past_insert() && !l.is_covered(a);
            Vec::from_iter(a.difference(b).filter(counts).cloned())
        };
        (only(&ours.list, &theirs.list), only(&theirs.list, &ours.list))
    }));
    let s_lock = LOCK_REC | LockMode::S.bits();
    // Beside the S lock on the entry alone, which both engines have.
    let checked_again =
        |(s, (ours_only, theirs_only)): (usize, &(Vec<_>, Vec<_>))| {
            ours_only.iter().chain(theirs_only).any(|l: &Lock| {
                let type_mode = s_lock | LOCK_REC_NOT_GAP;
                let entry = Lock { type_mode, ..l.clone() };
                l.type_mode == s_lock
                    && l.on == "child.by_b"
                    && l.is_deleted()
                    && ours.locks[s].list.contains(&entry)
                    && theirs.locks[s].list.contains(&entry)
            })
        };
    if ours.now == theirs.now
        && ours.has_victim()
        && only.iter().enumerate().any(checked_again)
    {
        return Verdict::Known(CHECKED_AGAIN);
    }
    // Who has changed an entry of a secondary index has a lock on it that
    // isn't in the lists until somebody comes to it. The statement of the
    // holder that has come to it can have deleted it since then; 1.0.6 has
    // given it another lock on the entry instead.
    for ((ours, _), theirs) in only.iter().zip(&theirs.locks) {
        let new = |l: &Lock| {
            let has = |type_mode| {
                theirs.list.contains(&Lock { type_mode, ..l.clone() })
            };
            l.type_mode == x_record
                && !l.is_of_row()
                && (!l.is_deleted()
                    || has(s_lock | LOCK_REC_NOT_GAP)
                    || has(LOCK_REC | LockMode::X.bits()))
        };
        if ours.iter().any(new) {
            return Verdict::Known(NEW_ENTRY);
        }
    }
    let undone = matches!(op, Op::Rollback)
        || ours
            .now
            .iter()
            .any(|now| matches!(now, Now::Ended(o) if o.result.is_err()));
    if ours.now != theirs.now {
        let n = |s: &State| Vec::from_iter(s.locks.iter().map(|l| l.n));
        // The lock that counts was there before, or has come in this step.
        let counts = |[ours, before]: &[State; 2]| {
            let new = |(now, before): (&Locks, &Locks)| {
                now.list
                    .difference(&before.list)
                    .any(|l| l.type_mode == x_record && !l.is_of_row())
            };
            n(ours) != n(before)
                || theirs.locks.iter().zip(&before.locks).any(new)
        };
        if before.is_some_and(counts)
            && ours.has_victim()
            && theirs.has_victim()
        {
            return Verdict::Known(VICTIM);
        }
        let kept = |l: &Lock| l.type_mode == s_lock | LOCK_GAP;
        if undone && only.iter().any(|(ours, _)| ours.iter().any(kept)) {
            return Verdict::Known(GAP_KEPT);
        }
        if let Some([before, _]) = before
            && (0..ours.now.len()).all(|s| {
                ours.now[s] == theirs.now[s] || before.may_search_again(s)
            })
        {
            return Verdict::Known(AGAIN);
        }
        return Verdict::Differs;
    }
    // The victim of a deadlock can have deleted the row, which is back now.
    let was_deleted = |lock: &Lock| {
        let rec = format!("{} deleted", lock.rec);
        lock.is_deleted()
            || before.is_some_and(|[ours, _]| {
                let mut locks = ours.locks.iter().flat_map(|l| &l.list);
                locks.any(|l| l.on == lock.on && l.rec == rec)
            })
    };
    let mut verdict = Verdict::Same;
    for (s, (ours_only, mut theirs_only)) in only.into_iter().enumerate() {
        // 1.0.6 also puts the lock of the last change into the list for
        // somebody who only wants the gap before the record.
        theirs_only.retain(|l| l.type_mode != x_record);
        // The S lock on a deleted row for which we have one with the gap.
        theirs_only.retain(|l| {
            let with_gap = Lock { type_mode: s_lock, ..l.clone() };
            let is_covered = l.type_mode == s_lock | LOCK_REC_NOT_GAP
                && l.is_of_row()
                && l.is_deleted()
                && ours.locks[s].list.contains(&with_gap);
            if is_covered && !ours_only.contains(&with_gap) {
                verdict = Verdict::Known(DELETED_ROW);
            }
            !is_covered || ours_only.contains(&with_gap)
        });
        for lock in ours_only {
            let with = |type_mode| Lock { type_mode, ..lock.clone() };
            let mut instead = |type_mode| {
                let i = theirs_only.iter().position(|l| *l == with(type_mode));
                i.map(|i| theirs_only.remove(i)).is_some()
            };
            let wait = lock.type_mode & LOCK_WAIT;
            if lock.rec == "supremum" && lock.type_mode & LOCK_GAP == 0 {
                verdict = Verdict::Known(END);
            } else if lock.type_mode == s_lock | LOCK_GAP && undone {
                instead(LOCK_REC | LOCK_GAP | LockMode::X.bits());
                verdict = Verdict::Known(GAP_KEPT);
            } else if lock.type_mode == s_lock | wait
                && lock.is_of_row()
                && was_deleted(&lock)
                && (instead(s_lock | wait | LOCK_REC_NOT_GAP)
                    || [x_record, s_lock | LOCK_REC_NOT_GAP]
                        .map(with)
                        .iter()
                        .any(|l| theirs.locks[s].list.contains(l)))
            {
                verdict = Verdict::Known(DELETED_ROW);
            } else {
                return Verdict::Differs;
            }
        }
        // The lock that was put into the list goes to the gap when the change
        // is undone.
        let x_gap = LOCK_REC | LOCK_GAP | LockMode::X.bits();
        if undone && theirs_only.iter().any(|l| l.type_mode == x_gap) {
            theirs_only.retain(|l| l.type_mode != x_gap);
            verdict = Verdict::Known(UNDONE);
        }
        if !theirs_only.is_empty() {
            return Verdict::Differs;
        }
    }
    verdict
}

/// The transactions of a schedule in one engine.
struct Side<'a> {
    db: &'a dyn Db,
    ops: Vec<mpsc::Sender<Op>>,
    ended: mpsc::Receiver<(usize, Outcome)>,
    /// The open transaction of each session; 0 if there is none. A session
    /// removes its own before it ends, so that nobody looks at it any more.
    trxs: &'a [Mutex<u64>],
    running: Vec<bool>,
}

impl<'a> Side<'a> {
    fn new<'s>(
        scope: &'s thread::Scope<'s, 'a>,
        db: &'a dyn Db,
        n: usize,
        levels: &'a [TrxLevel],
        trxs: &'a [Mutex<u64>],
    ) -> Side<'a> {
        let (tell, ended) = mpsc::channel();
        let ops = levels.iter().zip(trxs).enumerate();
        let ops = ops
            .map(|(s, (level, trx))| {
                let (send, ops) = mpsc::channel();
                let tell = tell.clone();
                scope.spawn(move || {
                    let mut session = db.session(n);
                    for op in ops {
                        let outcome = step(&mut *session, *level, trx, &op);
                        tell.send((s, outcome)).unwrap();
                    }
                });
                send
            })
            .collect();
        Side { db, ops, ended, trxs, running: vec![false; levels.len()] }
    }

    /// Whether a transaction is open and doesn't wait.
    fn may_step(&self, s: usize) -> bool {
        !self.running[s] && *self.trxs[s].lock().unwrap() != 0
    }

    /// Gives `op` to a session, and waits until each session has ended its
    /// statement or waits for a lock.
    fn step(&mut self, s: usize, op: &Op) -> State {
        let mut now = vec![Now::Idle; self.running.len()];
        self.running[s] = true;
        self.ops[s].send(op.clone()).unwrap();
        let start = Instant::now();
        let mut tries = 0;
        loop {
            while let Ok((s, outcome)) = self.ended.try_recv() {
                self.running[s] = false;
                now[s] = Now::Ended(outcome);
            }
            if self.all_wait() {
                break;
            }
            tries += 1;
            if tries < 100 {
                thread::yield_now();
            } else {
                thread::sleep(Duration::from_micros(50));
            }
            if start.elapsed() > Duration::from_secs(30) {
                panic!("{} doesn't come to rest: {now:?}", self.db.name());
            }
        }
        for (now, running) in now.iter_mut().zip(&self.running) {
            if *running {
                *now = Now::Waits;
            }
        }
        State { now, locks: self.trxs.iter().map(|t| self.locks(t)).collect() }
    }

    fn all_wait(&self) -> bool {
        let trxs = self.trxs.iter().zip(&self.running);
        let trxs = trxs.filter(|(_, running)| **running);
        let trxs = Vec::from_iter(trxs.map(|(t, _)| t.lock().unwrap()));
        let ids = Vec::from_iter(trxs.iter().map(|t| **t));
        !ids.contains(&0) && self.db.all_wait(&ids)
    }

    fn locks(&self, trx: &Mutex<u64>) -> Locks {
        let trx = trx.lock().unwrap();
        if *trx == 0 {
            return Locks::default();
        }
        for _ in 0..10_000 {
            if let Some(locks) = self.db.locks(*trx) {
                return locks;
            }
            thread::sleep(Duration::from_micros(100));
        }
        panic!("{}: a page stays latched", self.db.name());
    }
}

/// Runs `op` in a session, which begins a transaction if it has none.
fn step(
    session: &mut dyn Session,
    level: TrxLevel,
    trx: &Mutex<u64>,
    op: &Op,
) -> Outcome {
    let is_new = *trx.lock().unwrap() == 0;
    if let Op::Commit | Op::Rollback = op {
        if is_new {
            return Outcome { result: Ok(Vec::new()), open: false };
        }
        *trx.lock().unwrap() = 0;
        let r = session.end(matches!(op, Op::Commit));
        return Outcome { result: r.map(|()| Vec::new()), open: false };
    }
    if is_new {
        *trx.lock().unwrap() = session.begin(level);
    }
    let result = session.run(op);
    let open = session.is_open();
    if !open {
        *trx.lock().unwrap() = 0;
        session.end(false).ok();
    }
    Outcome { result, open }
}

/// How a schedule has gone in both engines.
#[derive(Default)]
struct Played {
    /// What differed first.
    differs: Option<String>,
    /// The known difference at which the schedule ended.
    known: Option<&'static str>,
    /// A step let several statements go on at once.
    raced: bool,
    waits: usize,
    deadlocks: usize,
}

fn play(dbs: [&dyn Db; 2], n: usize, schedule: &Schedule) -> Played {
    let mut played = Played::default();
    let keepers = dbs.map(|db| {
        db.create(n, schedule);
        let mut keeper = db.session(n);
        keeper.begin(TrxLevel::RepeatableRead);
        keeper.run(&all_rows(false, 0)).unwrap();
        keeper
    });
    let levels = &schedule.levels;
    let trxs =
        [(); 2].map(|()| Vec::from_iter(levels.iter().map(|_| Mutex::new(0))));
    thread::scope(|scope| {
        let mut sides =
            [0, 1].map(|i| Side::new(scope, dbs[i], n, levels, &trxs[i]));
        let mut before: Option<[State; 2]> = None;
        let mut steps = schedule.steps.iter().cloned();
        for i in 0.. {
            // At the end, the open transactions commit in turn.
            let commit = |s| (sides[0].may_step(s)).then_some((s, Op::Commit));
            let next = steps.next();
            let next = next.or_else(|| (0..levels.len()).find_map(commit));
            let Some((s, op)) = &next else { break };
            if sides[0].running[*s] {
                continue;
            }
            let [ours, theirs] = &mut sides;
            let states = [ours.step(*s, op), theirs.step(*s, op)];
            for (e, state) in states.iter().enumerate() {
                let before = before.as_ref().map(|b| &b[e]);
                played.raced |= n_moved(before, state, *s, op) > 1;
            }
            played.waits += usize::from(states[1].now[*s] == Now::Waits);
            let deadlock = |now: &&Now| matches!(now, Now::Ended(o) if o.result == Err(DbErr::Deadlock));
            played.deadlocks += states[1].now.iter().filter(deadlock).count();
            match compare(op, before.as_ref(), &states) {
                Verdict::Same => {}
                Verdict::Known(what) => {
                    played.known = Some(what);
                    break;
                }
                Verdict::Differs => {
                    let what = format!("after step {i}, T{s} {op:?}");
                    played.differs =
                        Some(report(&what, before.as_ref(), &states));
                    break;
                }
            }
            before = Some(states);
        }
        for side in &mut sides {
            finish(side);
        }
    });
    let rows = dbs.map(|db| {
        let mut s = db.session(n);
        s.begin(TrxLevel::RepeatableRead);
        let mut locks = Vec::new();
        for (child, index) in
            [false, true].into_iter().flat_map(|t| (0..3).map(move |i| (t, i)))
        {
            let result = s.run(&all_rows(child, index));
            locks.push(Now::Ended(Outcome { result, open: true }));
        }
        s.end(true).unwrap();
        State { now: locks, locks: vec![Locks::default(); 6] }
    });
    if played.differs.is_none()
        && played.known.is_none()
        && rows[0].now != rows[1].now
    {
        let end = schedule.steps.len();
        let what = format!("the rows at the end, after step {end}");
        played.differs = Some(report(&what, None, &rows));
    }
    for (db, mut keeper) in dbs.into_iter().zip(keepers) {
        keeper.end(true).unwrap();
        db.drop_tables(n);
    }
    played
}

/// Commits or rolls back all that is still open.
fn finish(side: &mut Side<'_>) {
    while let Some(s) = (0..side.running.len()).find(|s| side.may_step(*s)) {
        side.step(s, &Op::Commit);
    }
    let name = side.db.name();
    assert!(!side.running.contains(&true), "{name}: all wait, no deadlock");
    side.ops.clear();
}

/// The states of both engines before and after a step.
fn report(
    what: &str,
    before: Option<&[State; 2]>,
    [ours, theirs]: &[State; 2],
) -> String {
    let before = before.map_or(String::new(), |[ours, theirs]| {
        format!("  before:\n  ours\n{ours}  1.0.6\n{theirs}")
    });
    format!("{before}  {what}:\n  ours\n{ours}  1.0.6\n{theirs}")
}

/// The number of statements that ran at the same time in the step `op` of
/// session `s`.
fn n_moved(before: Option<&State>, after: &State, s: usize, op: &Op) -> usize {
    // Who has gone on and waits again has got a lock.
    let others = (0..after.now.len()).filter(|&t| {
        t != s
            && before.is_some_and(|b| {
                b.locks[t].list.iter().any(Lock::is_waiting)
                    && b.locks[t].list != after.locks[t].list
            })
    });
    // Only a commit does nothing any more when others go on.
    others.count() + usize::from(!matches!(op, Op::Commit))
}

// ---------------------------------------------------------------------------
// The comparison.

/// Whether a schedule differs, for the shortest one: nine times if a race may
/// be the reason.
fn differs(
    dbs: [&dyn Db; 2],
    n: &mut usize,
    schedule: &Schedule,
) -> Option<Played> {
    for _ in 0..9 {
        *n += 1;
        let played = play(dbs, *n, schedule);
        played.differs.as_ref()?;
        if !played.raced {
            return Some(played);
        }
    }
    *n += 1;
    let played = play(dbs, *n, schedule);
    played.differs.is_some().then_some(played)
}

/// Leaves out what a schedule doesn't need to differ.
fn shorten(
    dbs: [&dyn Db; 2],
    n: &mut usize,
    mut schedule: Schedule,
    mut played: Played,
) -> String {
    let mut i = schedule.steps.len();
    while i > 0 {
        i -= 1;
        let mut shorter = schedule.clone();
        shorter.steps.remove(i);
        if let Some(p) = differs(dbs, n, &shorter) {
            (schedule, played) = (shorter, p);
            i = i.min(schedule.steps.len());
        }
    }
    let again = differs(dbs, n, &schedule);
    let note = if again.is_none() { "  (not each time)\n" } else { "" };
    format!("{schedule}{note}{}", played.differs.unwrap())
}

fn number(name: &str, default: u64) -> u64 {
    env::var(name).map_or(default, |v| v.parse().unwrap())
}

#[test]
fn locks_and_waits_match_c() {
    if rerun_in(FORMATS, "locks_and_waits_match_c") {
        return;
    }
    let ours = Ours::new();
    let theirs = Theirs::new();
    let dbs: [&dyn Db; 2] = [&ours, &theirs];
    let first = number("LOCK_SEED", 0);
    let mut n = 0;
    let mut total = BTreeMap::<&str, usize>::new();
    let mut found = Vec::new();
    for seed in first..first + number("LOCK_SCHEDULES", 100) {
        n += 1;
        let schedule = Schedule::new(seed);
        // 1.0.6 can abort the process.
        println!("seed {seed}");
        let mut played = play(dbs, n, &schedule);
        for (what, count) in [
            ("schedules", 1),
            ("waits", played.waits),
            ("deadlocks", played.deadlocks),
            ("raced", usize::from(played.raced)),
        ] {
            *total.entry(what).or_default() += count;
        }
        if let Some(known) = played.known {
            *total.entry(known).or_default() += 1;
        }
        if played.raced && played.differs.is_some() {
            *total.entry("differed in a race").or_default() += 1;
            match differs(dbs, &mut n, &schedule) {
                Some(p) => played = p,
                None => played.differs = None,
            }
        }
        if played.differs.is_some() {
            let text = shorten(dbs, &mut n, schedule, played);
            println!("seed {seed}: {text}");
            found.push(seed);
        }
    }
    println!("{total:?}");
    assert!(found.is_empty(), "these seeds differ: {found:?}");
}

/// The first row whose `index` is at `key` or after it, locked with X.
fn at(child: bool, index: usize, key: u32) -> Search {
    let (lock, key) = (LckMode::X, Some((Some(key), SrchMode::Ge)));
    Search { child, index, lock, key, exact: false, back: false, limit: 1 }
}

/// Each of the known differences is still there.
#[test]
fn the_known_differences() {
    if rerun_in(FORMATS, "the_known_differences") {
        return;
    }
    let ours = Ours::new();
    let theirs = Theirs::new();
    let shared = |s: Search| Search { lock: LckMode::S, exact: true, ..s };
    let parent = |a, b, c| {
        let row = [Some(a), b, Some(c)];
        Op::Insert { child: false, row }
    };
    // This also locks the gap after row 7.
    let key = Some((Some(7), SrchMode::Le));
    let before = Search { key, ..at(true, 0, 7) };
    let cases = [
        (END, vec![(0, Op::Read(at(false, 0, LAST + 3)))]),
        (
            AGAIN,
            vec![
                (0, Op::Read(at(false, 1, 4))),
                (1, Op::Read(shared(at(false, 1, 4)))),
                (0, Op::Delete(at(false, 0, 2))),
                (0, parent(1, Some(4), 1)),
                (0, Op::Commit),
            ],
        ),
        (
            VICTIM,
            vec![
                (0, Op::Update(at(false, 0, 4), [None, Some(Some(6)), None])),
                // Locks the gap before the new entry of row 4.
                (0, Op::Read(shared(at(false, 1, 5)))),
                (1, Op::Read(at(false, 0, 6))),
                (1, Op::Read(at(true, 0, 1))),
                (1, Op::Read(at(false, 0, 4))),
                (0, Op::Read(at(false, 0, 6))),
            ],
        ),
        // The new key is refused after the child has got it.
        (
            GAP_KEPT,
            vec![(
                0,
                Op::Update(at(false, 0, 2), [None, Some(Some(8)), None]),
            )],
        ),
        (
            GAP_KEPT,
            vec![
                (0, parent(1, Some(5), 1)),
                (1, parent(3, Some(5), 1)),
                (2, parent(5, Some(5), 1)),
                (0, Op::Rollback),
            ],
        ),
        (
            DELETED_ROW,
            vec![
                (0, Op::Delete(at(false, 0, 6))),
                (0, Op::Read(shared(at(false, 0, 6)))),
            ],
        ),
        (
            NEW_ENTRY,
            vec![
                (0, Op::Delete(at(false, 0, 6))),
                (0, Op::Commit),
                (0, parent(6, Some(6), 1)),
                (1, Op::Read(at(false, 1, 6))),
            ],
        ),
        (
            UNDONE,
            vec![
                (1, Op::Delete(at(false, 0, 8))),
                (0, Op::Insert { child: true, row: [Some(9), Some(8), None] }),
                (1, Op::Read(before)),
                // Now the child has no parent.
                (1, Op::Commit),
            ],
        ),
    ];
    for (n, (known, steps)) in cases.into_iter().enumerate() {
        let schedule = Schedule {
            levels: vec![TrxLevel::RepeatableRead; 3],
            action: FkAction::Cascade,
            parent_col: usize::from(known == GAP_KEPT),
            steps,
        };
        let played = play([&ours, &theirs], n, &schedule);
        if let Some(differs) = &played.differs {
            panic!("{known}: {schedule}{differs}");
        }
        assert_eq!(played.known, Some(known), "{schedule}");
    }
}
