//! Shuttle tests of the row layer: transactions lock, change and roll back
//! rows while others split and merge the pages. How to run them and replay a
//! failure: book/reference/contributing/testing.md.
//!
//! The table, its trees, the record locks and the undo logs are real, on a
//! real buffer pool that only counts LSNs. No lock wait has a timeout, so a
//! transaction that nobody wakes up shows up as a deadlock.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use shuttle::{
    Config, Runner,
    future::block_on,
    rand::{Rng, thread_rng},
    scheduler::RandomScheduler,
};
use shuttle_tokio::task::spawn;

use crate::{
    btr::{
        btr0cur::{BtrCur, LastLeaf, btr_cur_try_search},
        btr0io::MemBtr,
        btr0types::BTR_SEARCH_LEAF,
    },
    data::data0types::{
        DATA_BLOB, DATA_INT, DATA_NOT_NULL, DATA_UNSIGNED, DATA_VARCHAR,
        DTuple,
    },
    dict::dict0mem::{
        DICT_CLUSTERED, DICT_TF_COMPACT, DICT_UNIQUE, DictTable,
    },
    fsp::{
        fsp0fsp::fsp_header_init, fsp0io::FspIo, fsp0sys::ibuf_tree_create,
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
    lock::{
        lock0lock::LockSys, lock0trx::IsolationLevel, lock0types::LockMode,
    },
    mtr::{
        mtr0env::PageEnv,
        mtr0mtr::{Mtr, set_redo_verify},
    },
    page::{
        page0cur::PAGE_CUR_LE,
        page0page::{page_rec_get_heap_no, page_rec_get_next},
        page0types::PageWrite,
    },
    row::{
        row0env::RowEnv,
        row0ext::BtrExtern,
        row0ins::{InsNode, row_insert_for_client, row_try_insert},
        row0sel::{
            CurOp, MatchMode, Prebuilt, SrchMode, row_search_for_client,
            row_try_search,
        },
        row0test::{
            Env, Formats, IndexSpec, PREFIX, SPACE, TRUNCATED, TYPED, key1,
            t1_row, validate_extern_pages,
        },
        row0trx::trx_handle,
        row0types::{RowTable, dfield_bytes},
        row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
    },
    tests::{
        test0rules::{Plant, plant},
        test0shuttle::{assert_bug_is_found, bug_is_planted, check_n},
        test0shuttle_disk::{memory_env, pause},
    },
    trx::{
        trx0purge::TrxPurge, trx0rseg::trx_rseg_header_create,
        trx0sys::trx_sysf_create, trx0trx::Trx,
    },
};

/// A schedule takes some ten milliseconds.
const SCHEDULES: usize = 100;

/// The rows that are there all the time, two or three on a page. Other rows
/// come in between.
const ROWS: std::ops::Range<u32> = 0..8;
const STEP: u32 = 10;
/// The length of the third column. At most two of the longest rows fit on a
/// page, and they are not stored off the page.
const LENGTHS: [usize; 3] = [1_000, 4_000, 6_000];

/// Pages of each of the two tablespaces.
const PAGES: u32 = 640;

const RR: IsolationLevel = IsolationLevel::RepeatableRead;

const NOT_REPEATED: &str = "locked rows have changed";
const WRONG_ROWS: &str = "a transaction sees the wrong rows";
const OLD_ENTRY: &str = "purge has left an old index entry";
const LOST_UPDATE: &str = "a row doesn't have the committed changes";

// -------------------------------------------------------------------
// The table.
// -------------------------------------------------------------------

/// A row has a number that updates increment.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    key: u32,
    /// In the secondary index, if the table has one. Long there, so that few
    /// entries fit on a page.
    c2: Option<u32>,
    n: u32,
    len: usize,
}

/// Its secondary index entries are this long.
const C2_LEN: usize = 3_000;

/// The number at the beginning of a field.
fn number(field: &[u8]) -> u32 {
    u32::from_be_bytes(*field.first_chunk().expect(WRONG_ROWS))
}

/// The indexes of a table.
#[derive(Clone, Copy, PartialEq)]
enum Indexes {
    Clustered,
    /// One on the second column, too.
    Second,
    /// One on the second column, in which each value is there only once, and
    /// one on the beginning of the third.
    UniqueSecond,
}

/// What a table is like.
#[derive(Clone, Copy, PartialEq)]
struct Kind {
    formats: Formats,
    indexes: Indexes,
    /// The number of rows in the beginning.
    rows: u32,
}

type Pages = Vec<(SpaceId, PageNo, Vec<u8>)>;

/// A new database with the first of the [`ROWS`].
struct NewDb {
    table: Arc<RowTable>,
    pages: Pages,
}

struct Db {
    e: Env,
    env: RowEnv,
    table: Arc<RowTable>,
    /// The first of the few rows at which the transactions of a schedule
    /// meet.
    near: u32,
    /// The number of each row of [`ROWS`], as committed. A `std` mutex: this
    /// is not part of what is tested, and needs no schedules of its own.
    committed: StdMutex<[u32; ROWS.end as usize]>,
    /// The inserts that didn't wait.
    n_short: AtomicUsize,
    /// The searches that have locked their row without waiting.
    n_short_locks: AtomicUsize,
}

/// Creates the database in a Shuttle run of its own. In the first schedule of
/// a test, it would take part in the schedule, which a replay couldn't repeat.
fn new_db(kind: Kind) -> &'static NewDb {
    // Tests that run at the same time may want the same database.
    static DBS: StdMutex<Vec<(Kind, &NewDb)>> = StdMutex::new(Vec::new());
    let mut dbs = DBS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, db)) = dbs.iter().find(|(k, _)| *k == kind) {
        return db;
    }
    static CREATED: StdMutex<Option<NewDb>> = StdMutex::new(None);
    let mut config = Config::new();
    config.silence_warnings = true;
    let scheduler = RandomScheduler::new_from_seed(0, 1);
    Runner::new(scheduler, config).run(move || {
        *CREATED.lock().unwrap() = Some(block_on(create_db(kind)));
    });
    let db = CREATED.lock().unwrap().take().unwrap();
    let db: &NewDb = Box::leak(Box::new(db));
    dbs.push((kind, db));
    db
}

async fn create_db(kind: Kind) -> NewDb {
    set_redo_verify(false);
    // An undo record is written in the mini-transaction of its change, so all
    // spaces are in one environment.
    let mut sys = MemBtr::new();
    sys.spaces.create_space(0, PAGES);
    waiting(&mut sys, |io| fsp_header_init(io, 0, PAGES, 0)).await.unwrap();
    waiting(&mut sys, |io| ibuf_tree_create(io)).await.unwrap();
    waiting(&mut sys, |io| trx_sysf_create(io)).await.unwrap();
    // Three rollback segments. Transactions use all but the first.
    for _ in 0..2 {
        let max_size = u32::MAX - 1;
        waiting(&mut sys, |io| trx_rseg_header_create(io, 0, max_size))
            .await
            .unwrap();
    }
    sys.commit().await.unwrap();
    let lock_sys = LockSys::with_lock_wait_timeout(None);
    sys.spaces.create_space(SPACE, PAGES);
    waiting(&mut sys, |io| fsp_header_init(io, SPACE, PAGES, 0))
        .await
        .unwrap();
    sys.commit().await.unwrap();
    sys.set_lock_sys(Some(lock_sys.clone()));
    let io = PageEnv::mem(sys);
    let mut e = Env::over(io.clone(), io, lock_sys).await;
    (e.key_format, e.page_format) = kind.formats;
    let mut t = DictTable::new("db/t1", SPACE, 3, DICT_TF_COMPACT);
    t.id = 21;
    let not_null = (DATA_NOT_NULL | DATA_UNSIGNED) as u32;
    t.add_col("c1", DATA_INT as u32, not_null, 4);
    t.add_col("c2", DATA_VARCHAR as u32, 0, C2_LEN as u32);
    t.add_col("c3", DATA_BLOB as u32, 0, 0);
    let (n, c2) = match kind.indexes {
        Indexes::Clustered => (1, 0),
        Indexes::Second => (2, 0),
        Indexes::UniqueSecond => (3, DICT_UNIQUE),
    };
    let indexes: [IndexSpec<'_>; 3] = [
        ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0)]),
        ("c2", c2, &[("c2", 0)]),
        ("c3", 0, &[("c3", 10)]),
    ];
    let table = Arc::new(e.create_table(t, &indexes[..n]).await);
    let db = Db::over(e, table.clone());
    let trx = db.e.sys.trx_begin(RR).await.unwrap();
    for i in 0..kind.rows {
        let mut row = Row { key: i * STEP, c2: None, n: 0, len: LENGTHS[1] };
        if n > 1 {
            (row.c2, row.len) = (Some(c2_of(i, 0)), VIEW_LENGTHS[1]);
        }
        db.insert(&trx, &row).await.unwrap();
    }
    trx.commit().await.unwrap();
    let mut pages = Pages::new();
    for space in [0, SPACE] {
        let image =
            db.e.io.mem_pages().unwrap().lock().await.spaces.image(space);
        for (no, page) in
            (0..).zip(image.unwrap().as_chunks::<UNIV_PAGE_SIZE>().0)
        {
            if page.iter().any(|&b| b != 0) {
                pages.push((space, no, page.to_vec()));
            }
        }
    }
    NewDb { table, pages }
}

impl Db {
    fn over(e: Env, table: Arc<RowTable>) -> Self {
        let mut env = e.row_env(&[&table]);
        // Only pages in the prefix format can be split and merged in steps.
        env.page_split = if thread_rng().gen_bool(0.5) {
            crate::srv::PageSplit::New
        } else {
            crate::srv::PageSplit::Old
        };
        let near = thread_rng().gen_range(0..ROWS.end - 2);
        Db {
            e,
            env,
            table,
            near,
            committed: StdMutex::default(),
            n_short: AtomicUsize::new(0),
            n_short_locks: AtomicUsize::new(0),
        }
    }

    async fn new(db: &NewDb) -> Arc<Self> {
        set_redo_verify(false);
        let lock_sys = LockSys::with_lock_wait_timeout(None);
        let spaces = [(0, PAGES), (SPACE, PAGES)];
        let io = memory_env(&spaces, 256, None, Some(lock_sys.clone()));
        let mut m = io.mtr().await.unwrap();
        for (space, no, bytes) in &db.pages {
            m.page_create(*space, *no).unwrap().write_bytes(0, bytes);
            m.commit().await.unwrap();
        }
        drop(m);
        let e = Env::over(io.clone(), io, lock_sys).await;
        Arc::new(Self::over(e, db.table.clone()))
    }

    /// One of the rows that others use too.
    fn any_row(&self) -> u32 {
        self.near + thread_rng().gen_range(0..3)
    }

    /// The row under the cursor.
    async fn row(&self, pb: &Prebuilt) -> Row {
        let r = pb.current().unwrap();
        let mut c3 = r.field(4).unwrap().to_vec();
        if r.is_ext(4) {
            let mut io = self.e.io.mtr().await.unwrap();
            let index = &self.table.clust().def;
            let mut value = BtrExtern { io: &mut io, index };
            c3 = value.ext_full(&c3).await.expect(WRONG_ROWS);
            io.commit().await.unwrap();
        }
        let n = number(&c3);
        assert!(c3[4..].iter().all(|&b| b == n as u8), "{WRONG_ROWS}");
        Row {
            key: number(r.field(0).unwrap()),
            c2: r.field(3).map(number),
            n,
            len: c3.len(),
        }
    }

    fn tuple(&self, row: &Row) -> DTuple {
        let mut c3 = vec![row.n as u8; row.len];
        c3[..4].copy_from_slice(&row.n.to_be_bytes());
        let c2 = row.c2.map(|c2| {
            let mut c2 = c2.to_be_bytes().to_vec();
            c2.resize(C2_LEN, 0);
            c2
        });
        t1_row(&self.table, row.key, c2.as_deref(), Some(&c3))
    }

    async fn insert(&self, trx: &Arc<Trx>, row: &Row) -> Result<(), DbErr> {
        self.insert_after(trx, row, &mut None).await
    }

    /// [`Self::insert`] as with a cursor whose last row went to the leaf
    /// `last`.
    async fn insert_after(
        &self,
        trx: &Arc<Trx>,
        row: &Row,
        last: &mut Option<LastLeaf>,
    ) -> Result<(), DbErr> {
        let tuple = self.tuple(row);
        let mut entry = self.table.clust().entry_template();
        let r = row_try_insert(
            &self.env,
            trx,
            &self.table,
            |i| Some(dfield_bytes(&tuple.fields[i])),
            &mut entry,
            last,
        );
        let r = match r {
            Some(Ok(())) => {
                self.n_short.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Some(Err((e, _))) => panic!("{e:?}"),
            None => {
                let mut node = InsNode::new(self.table.clone());
                node.row = tuple;
                row_insert_for_client(&self.env, trx, &mut node).await
            }
        };
        trx.mark_sql_stat_end();
        r
    }

    /// Reads up to `n` rows from `key` on, forward or `back`, and locks them if
    /// `mode` says so.
    /// The cursor is on the last one.
    async fn read(
        &self,
        trx: &Arc<Trx>,
        key: u32,
        n: usize,
        back: bool,
        mode: LockMode,
    ) -> Result<(Vec<Row>, Prebuilt), DbErr> {
        if mode == LockMode::X {
            // As `ib_cursor_set_lock_mode`.
            let sys = &self.e.lock_sys;
            let (trx, table) = (trx_handle(trx), self.table.id());
            sys.lock_table_wait(&trx, table, LockMode::IX).await?;
        }
        let mut pb = Prebuilt::new(self.table.clone(), 0);
        pb.select_lock_type = mode;
        pb.search_tuple =
            key1(&self.table, 0, Some(&key.to_be_bytes())).into();
        let (search, next) = match back {
            false => (SrchMode::Ge, CurOp::Next),
            true => (SrchMode::Le, CurOp::Prev),
        };
        let (mut rows, mut op) = (Vec::new(), CurOp::MoveTo);
        while rows.len() < n {
            let r = row_search_for_client(
                &self.env,
                trx,
                &mut pb,
                search,
                MatchMode::Default,
                op,
            );
            match r.await {
                Ok(()) => {}
                Err(DbErr::EndOfIndex | DbErr::RecordNotFound) => break,
                Err(e) => return Err(e),
            }
            rows.push(self.row(&pb).await);
            if rows.len() < n {
                pb.leave_row();
                op = next;
                pause(100).await;
            }
        }
        trx.mark_sql_stat_end();
        Ok((rows, pb))
    }

    /// Updates the row `old` under the cursor.
    async fn update(
        &self,
        trx: &Arc<Trx>,
        pb: &Prebuilt,
        old: &Row,
        new: &Row,
    ) -> Result<(), DbErr> {
        let mut node = UpdNode::new(self.table.clone());
        node.set_position(&pb.clust_position()).unwrap();
        let (old, new) = (self.tuple(old), self.tuple(new));
        node.update = row_upd_calc_diff(&self.table, &old, &new);
        let r = row_update_for_client(&self.env, trx, &mut node).await;
        trx.mark_sql_stat_end();
        r
    }

    /// Deletes the row under the cursor.
    async fn delete(
        &self,
        trx: &Arc<Trx>,
        pb: &Prebuilt,
    ) -> Result<(), DbErr> {
        let mut node = UpdNode::new(self.table.clone());
        node.set_position(&pb.clust_position()).unwrap();
        node.is_delete = true;
        let r = row_update_for_client(&self.env, trx, &mut node).await;
        trx.mark_sql_stat_end();
        r
    }

    async fn rollback(&self, trx: &Trx) {
        trx.rollback(&mut self.env.undoer()).await.unwrap();
    }

    /// Checks the trees and the lock table at the end of a test.
    async fn check_pages(&self) {
        assert_eq!(
            (self.e.lock_sys.n_locks(), self.e.lock_sys.n_trxs()),
            (0, 0)
        );
        self.e.validate(&self.table).await;
    }

    /// Finds the row with `key` and locks it, if that needs no waiting.
    async fn try_lock(
        &self,
        trx: &Arc<Trx>,
        key: u32,
    ) -> Option<(Row, Prebuilt)> {
        let mut pb = Prebuilt::new(self.table.clone(), 0);
        pb.select_lock_type = LockMode::X;
        let key = key.to_be_bytes();
        pb.search_tuple = key1(&self.table, 0, Some(&key)).into();
        let (mode, exact) = (SrchMode::Ge, MatchMode::Exact);
        let new = CurOp::MoveTo;
        let (env, table) = (&self.env, &self.table);
        row_try_search(env, trx, table, &mut pb, mode, exact, new)?.unwrap();
        self.n_short_locks.fetch_add(1, Ordering::Relaxed);
        Some((self.row(&pb).await, pb))
    }

    /// Checks the rows at the end of [`locks_meet_splits`].
    async fn check_numbers(&self) {
        let trx = self.e.sys.trx_begin(RR).await.unwrap();
        let (rows, _) =
            self.read(&trx, 0, 100, false, LockMode::None).await.unwrap();
        trx.commit().await.unwrap();
        let want = *self.committed.lock().unwrap();
        let want: Vec<_> = (0..).step_by(STEP as usize).zip(want).collect();
        let rows = rows.iter().filter(|r| r.key % STEP == 0);
        let rows: Vec<_> = rows.map(|r| (r.key, r.n)).collect();
        assert_eq!(rows, want, "{LOST_UPDATE}");
    }
}

// -------------------------------------------------------------------
// Record locks meet splits and merges.
// -------------------------------------------------------------------

/// Locks some rows and the gaps before them. They stay as they are. Then
/// updates one of them, which may split its page or merge it with another.
async fn lock_and_update(db: Arc<Db>) {
    for _ in 0..2 {
        let trx = db.e.sys.trx_begin(RR).await.unwrap();
        match lock_and_update_in(&db, &trx).await {
            // The rollback has been done.
            Err(DbErr::Deadlock) => trx.commit().await.unwrap(),
            r => r.unwrap(),
        }
    }
}

async fn lock_and_update_in(db: &Db, trx: &Arc<Trx>) -> Result<(), DbErr> {
    let back = thread_rng().gen_bool(0.5);
    // Backward from the gap behind a row.
    let from = db.any_row() * STEP + if back { STEP - 1 } else { 0 };
    let n = thread_rng().gen_range(1..4);
    let (rows, _) = db.read(trx, from, n, back, LockMode::X).await?;
    // An insert takes some hundred turns.
    pause(1_000).await;
    let (again, _) = db.read(trx, from, n, back, LockMode::X).await?;
    assert_eq!(rows, again, "{NOT_REPEATED}");

    let i = db.any_row();
    let (old, pb) = match db.try_lock(trx, i * STEP).await {
        Some(found) => found,
        None => {
            let x = LockMode::X;
            let (rows, pb) = db.read(trx, i * STEP, 1, false, x).await?;
            (rows[0].clone(), pb)
        }
    };
    let old = &old;
    let len = LENGTHS[thread_rng().gen_range(0..LENGTHS.len())];
    let new = Row { n: old.n + 1, len, ..*old };
    db.update(trx, &pb, old, &new).await?;
    pause(30).await;
    if thread_rng().gen_bool(0.3) {
        db.rollback(trx).await;
    } else {
        trx.commit().await?;
        db.committed.lock().unwrap()[i as usize] += 1;
    }
    Ok(())
}

/// Inserts long rows. A rollback removes them, and merges pages.
async fn insert_rows(db: Arc<Db>, id: u32) {
    let trx = db.e.sys.trx_begin(RR).await.unwrap();
    for i in 0..3 {
        let key = db.any_row() * STEP + 1 + 3 * id + i;
        let row = Row { key, c2: None, n: 0, len: LENGTHS[2] };
        match db.insert(&trx, &row).await {
            Err(DbErr::Deadlock) => return trx.commit().await.unwrap(),
            r => r.unwrap(),
        }
    }
    pause(30).await;
    if thread_rng().gen_bool(0.5) {
        db.rollback(&trx).await;
    } else {
        trx.commit().await.unwrap();
    }
}

fn locks_meet_splits(formats: Formats) {
    let new =
        new_db(Kind { formats, indexes: Indexes::Clustered, rows: ROWS.end });
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let mut tasks = Vec::new();
            for _ in 0..2 {
                tasks.push(spawn(lock_and_update(db.clone())));
            }
            for id in 0..3 {
                tasks.push(spawn(insert_rows(db.clone(), id)));
            }
            for t in tasks {
                t.await.unwrap();
            }
            db.check_pages().await;
            db.check_numbers().await;
        })
    });
}

/// Transactions wait for rows and gaps, while others split and merge the
/// pages. Everybody keeps his locks, and everybody gets his turn.
#[test]
fn record_locks_meet_splits_and_merges() {
    locks_meet_splits(TYPED);
}

#[test]
fn record_locks_meet_splits_and_merges_of_prefix_pages() {
    locks_meet_splits(PREFIX);
}

#[test]
fn record_locks_meet_splits_and_merges_of_truncated_pages() {
    locks_meet_splits(TRUNCATED);
}

/// Inserts short rows, most of them without waiting.
async fn insert_short_rows(db: Arc<Db>, id: u32) {
    let trx = db.e.sys.trx_begin(RR).await.unwrap();
    let mut last = None;
    for i in 0..4 {
        let key = db.any_row() * STEP + 1 + 4 * id + i;
        let row = Row { key, c2: None, n: 0, len: 10 };
        match db.insert_after(&trx, &row, &mut last).await {
            Err(DbErr::Deadlock) => return trx.commit().await.unwrap(),
            r => r.unwrap(),
        }
        pause(30).await;
    }
    if thread_rng().gen_bool(0.3) {
        db.rollback(&trx).await;
    } else {
        trx.commit().await.unwrap();
    }
}

/// Inserts without waiting go on beside splits, merges and locks on the gaps.
/// Nobody inserts into a gap that somebody else has locked.
#[test]
fn inserts_without_waiting_meet_locks_and_splits() {
    static N_SHORT: AtomicUsize = AtomicUsize::new(0);
    static N_LOCKS: AtomicUsize = AtomicUsize::new(0);
    let kind = Kind {
        formats: TRUNCATED,
        indexes: Indexes::Clustered,
        rows: ROWS.end,
    };
    let new = new_db(kind);
    check_n(2 * SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let mut tasks = Vec::new();
            for _ in 0..2 {
                tasks.push(spawn(lock_and_update(db.clone())));
            }
            for id in 0..2 {
                tasks.push(spawn(insert_short_rows(db.clone(), id)));
            }
            for t in tasks {
                t.await.unwrap();
            }
            db.check_pages().await;
            db.check_numbers().await;
            let n = db.n_short.load(Ordering::Relaxed);
            N_SHORT.fetch_add(n, Ordering::Relaxed);
            let n = db.n_short_locks.load(Ordering::Relaxed);
            N_LOCKS.fetch_add(n, Ordering::Relaxed);
        })
    });
    // The others meet a lock or a latch, or are the first of a transaction.
    let n = N_SHORT.load(Ordering::Relaxed);
    assert!(n > SCHEDULES, "only {n} inserts didn't wait");
    let n = N_LOCKS.load(Ordering::Relaxed);
    assert!(n > SCHEDULES, "only {n} row locks didn't wait");
}

/// Finds single rows without waiting, and goes on from there after a while. The
/// position that such a search leaves gets its key only then.
async fn find_and_go_on(db: Arc<Db>) {
    let trx = db.e.sys.trx_begin(RR).await.unwrap();
    // This opens the read view.
    let (rows, _) =
        db.read(&trx, 0, 100, false, LockMode::None).await.unwrap();
    for _ in 0..4 {
        let i = thread_rng().gen_range(0..rows.len());
        let mut pb = Prebuilt::new(db.table.clone(), 0);
        let key = rows[i].key.to_be_bytes();
        pb.search_tuple = key1(&db.table, 0, Some(&key)).into();
        let (mode, exact) = (SrchMode::Ge, MatchMode::Default);
        let new = CurOp::MoveTo;
        let (env, table) = (&db.env, &db.table);
        let r = row_try_search(env, &trx, table, &mut pb, mode, exact, new);
        pause(1_000).await;
        // `None`: a latch wasn't free, or the row has a newer version.
        if let Some(r) = r {
            r.unwrap();
            assert_eq!(db.row(&pb).await, rows[i], "{WRONG_ROWS}");
            pb.leave_row();
            let next = CurOp::Next;
            let r = row_search_for_client(
                &db.env, &trx, &mut pb, mode, exact, next,
            )
            .await;
            match rows.get(i + 1) {
                Some(row) => {
                    r.unwrap();
                    assert_eq!(db.row(&pb).await, *row, "{WRONG_ROWS}");
                }
                None => assert_eq!(r, Err(DbErr::EndOfIndex)),
            }
        }
    }
    trx.commit().await.unwrap();
}

/// Rows that were found without waiting are the place to go on from, also after
/// others have split and merged the pages.
#[test]
fn positions_without_a_key_meet_splits_and_merges() {
    let formats = TRUNCATED;
    let new =
        new_db(Kind { formats, indexes: Indexes::Clustered, rows: ROWS.end });
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let mut tasks = vec![spawn(find_and_go_on(db.clone()))];
            for id in 0..3 {
                tasks.push(spawn(insert_rows(db.clone(), id)));
            }
            for t in tasks {
                t.await.unwrap();
            }
            db.check_pages().await;
        })
    });
}

/// Transactions that insert one row each, and commit or roll back. Returns the
/// keys that stay.
async fn insert_one_each(db: Arc<Db>, id: u32) -> Vec<u32> {
    let mut stay = Vec::new();
    for i in 0..3 {
        let trx = db.e.sys.trx_begin(RR).await.unwrap();
        let key = db.any_row() * STEP + 1 + 3 * id + i;
        let row = Row { key, c2: None, n: 0, len: 10 };
        db.insert(&trx, &row).await.unwrap();
        pause(20).await;
        if thread_rng().gen_bool(0.4) {
            db.rollback(&trx).await;
        } else {
            trx.commit().await.unwrap();
            stay.push(key);
        }
    }
    stay
}

/// Locks the whole table for a while. No row comes or goes.
async fn lock_table_and_read(db: Arc<Db>) {
    let trx = db.e.sys.trx_begin(RR).await.unwrap();
    let handle = crate::row::row0trx::trx_handle(&trx);
    let locks = &db.e.lock_sys;
    locks.lock_table_wait(&handle, db.table.id(), LockMode::X).await.unwrap();
    let read =
        async || db.read(&trx, 0, 100, false, LockMode::X).await.unwrap().0;
    let rows = read().await;
    pause(50).await;
    assert_eq!(rows, read().await, "{NOT_REPEATED}");
    trx.commit().await.unwrap();
}

/// The first inserts of transactions take cached undo segments and the lock on
/// the table without waiting, beside others that give their segments back
/// or lock the whole table.
#[test]
fn first_inserts_share_the_undo_segments() {
    static N_SHORT: AtomicUsize = AtomicUsize::new(0);
    let kind = Kind {
        formats: TRUNCATED,
        indexes: Indexes::Clustered,
        rows: ROWS.end,
    };
    let new = new_db(kind);
    check_n(2 * SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let tasks: Vec<_> = (0..3)
                .map(|id| spawn(insert_one_each(db.clone(), id)))
                .collect();
            let locks = spawn(lock_table_and_read(db.clone()));
            let mut want = Vec::new();
            for t in tasks {
                want.extend(t.await.unwrap());
            }
            locks.await.unwrap();
            db.check_pages().await;
            let trx = db.e.sys.trx_begin(RR).await.unwrap();
            let rows = db.read(&trx, 0, 100, false, LockMode::None).await;
            trx.commit().await.unwrap();
            let keys = rows.unwrap().0.into_iter().map(|r| r.key);
            let keys: Vec<_> = keys.filter(|k| k % STEP != 0).collect();
            want.sort();
            assert_eq!(keys, want, "{WRONG_ROWS}");
            let n = db.n_short.load(Ordering::Relaxed);
            N_SHORT.fetch_add(n, Ordering::Relaxed);
        })
    });
    let n = N_SHORT.load(Ordering::Relaxed);
    assert!(n > SCHEDULES, "only {n} inserts didn't wait");
}

/// Locks all rows and gaps from some key on. They stay as they are.
async fn lock_all(db: Arc<Db>) {
    for _ in 0..2 {
        let trx = db.e.sys.trx_begin(RR).await.unwrap();
        let back = thread_rng().gen_bool(0.5);
        let key = thread_rng().gen_range(0..4 * STEP);
        let r = async {
            let (rows, _) = db.read(&trx, key, 100, back, LockMode::X).await?;
            pause(1_000).await;
            let (again, _) =
                db.read(&trx, key, 100, back, LockMode::X).await?;
            assert_eq!(rows, again, "{NOT_REPEATED}");
            Ok(())
        };
        assert!(matches!(r.await, Ok(()) | Err(DbErr::Deadlock)));
        trx.commit().await.unwrap();
    }
}

/// Inserts rows for which the tree gets a new root, and removes them again.
/// Or inserts a short row, which stays.
async fn insert_and_undo(db: Arc<Db>, id: u32) {
    for _ in 0..2 {
        let trx = db.e.sys.trx_begin(RR).await.unwrap();
        let stays = thread_rng().gen_bool(0.4);
        let (n, len) = if stays { (1, 10) } else { (3, LENGTHS[2]) };
        let mut r = Ok(());
        for _ in 0..n {
            let key = thread_rng().gen_range(0..4) * STEP + 1 + id;
            r = db.insert(&trx, &Row { key, c2: None, n: 0, len }).await;
            if r.is_err() {
                break;
            }
        }
        match r {
            // The rollback has been done.
            Err(DbErr::Deadlock) => trx.commit().await.unwrap(),
            Ok(()) if stays => trx.commit().await.unwrap(),
            Ok(()) | Err(DbErr::DuplicateKey) => {
                pause(30).await;
                db.rollback(&trx).await;
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}

fn locks_meet_a_low_tree(formats: Formats) {
    let new = new_db(Kind { formats, indexes: Indexes::Clustered, rows: 1 });
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let mut tasks = Vec::new();
            for id in 0..3 {
                tasks.push(spawn(insert_and_undo(db.clone(), id)));
            }
            for _ in 0..2 {
                tasks.push(spawn(lock_all(db.clone())));
            }
            for t in tasks {
                t.await.unwrap();
            }
            db.check_pages().await;
        })
    });
}

/// The tree has only a root again and again, and the locks go there.
#[test]
fn record_locks_meet_a_tree_that_becomes_lower() {
    locks_meet_a_low_tree(TYPED);
}

#[test]
fn record_locks_meet_a_tree_of_prefix_pages_that_becomes_lower() {
    locks_meet_a_low_tree(PREFIX);
}

#[test]
fn record_locks_meet_a_tree_of_truncated_pages_that_becomes_lower() {
    locks_meet_a_low_tree(TRUNCATED);
}

/// Inserts rows in the order of the key, each beside the last one if it can.
async fn insert_in_order(db: Arc<Db>) -> Vec<u32> {
    let trx = db.e.sys.trx_begin(RR).await.unwrap();
    let mut last = None;
    let keys: Vec<_> = (0..8).map(|i| 100 + 2 * i).collect();
    for &key in &keys {
        let row = Row { key, c2: None, n: 0, len: 10 };
        db.insert_after(&trx, &row, &mut last).await.unwrap();
        pause(30).await;
    }
    trx.commit().await.unwrap();
    keys
}

/// Splits their leaf with long rows, and merges the pages again.
async fn split_and_merge(db: Arc<Db>) {
    for _ in 0..3 {
        let trx = db.e.sys.trx_begin(RR).await.unwrap();
        for _ in 0..3 {
            let key = 101 + 2 * thread_rng().gen_range(0..10);
            let row = Row { key, c2: None, n: 0, len: LENGTHS[2] };
            match db.insert(&trx, &row).await {
                Ok(()) | Err(DbErr::DuplicateKey) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        pause(30).await;
        db.rollback(&trx).await;
    }
}

/// The leaf that a cursor remembers is split, merged with another one, and
/// freed. No row goes to a page that isn't in the tree any more.
#[test]
fn a_remembered_leaf_meets_splits_and_merges() {
    let kind = Kind {
        formats: TRUNCATED,
        indexes: Indexes::Clustered,
        rows: ROWS.end,
    };
    let new = new_db(kind);
    check_n(2 * SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let rows = spawn(insert_in_order(db.clone()));
            split_and_merge(db.clone()).await;
            let want = rows.await.unwrap();
            db.check_pages().await;
            let trx = db.e.sys.trx_begin(RR).await.unwrap();
            let rows = db.read(&trx, 100, 100, false, LockMode::None).await;
            trx.commit().await.unwrap();
            let keys: Vec<_> =
                rows.unwrap().0.into_iter().map(|r| r.key).collect();
            assert_eq!(keys, want, "{WRONG_ROWS}");
        })
    });
}

// -------------------------------------------------------------------
// Statements that wait between two indexes.
// -------------------------------------------------------------------

struct Statements {
    db: Arc<Db>,
    purge: TrxPurge,
    /// The rows by their keys. A transaction adds its changes before it
    /// commits, with the rows still locked. A `std` mutex, as in [`Db`].
    rows: StdMutex<BTreeMap<u32, Row>>,
}

type Changes = BTreeMap<u32, Option<Row>>;

impl Statements {
    async fn new(db: &NewDb) -> Arc<Self> {
        let db = Db::new(db).await;
        let trx = db.e.sys.trx_begin(RR).await.unwrap();
        let (rows, _) =
            db.read(&trx, 0, 100, false, LockMode::None).await.unwrap();
        trx.commit().await.unwrap();
        Arc::new(Statements {
            purge: TrxPurge::new(&db.e.sys),
            db,
            rows: StdMutex::new(
                rows.into_iter().map(|r| (r.key, r)).collect(),
            ),
        })
    }

    /// The rows as a transaction with these changes finds them.
    fn with(&self, changes: &Changes) -> BTreeMap<u32, Row> {
        let mut rows = self.rows.lock().unwrap().clone();
        for (&key, row) in changes {
            match row {
                Some(row) => rows.insert(key, row.clone()),
                None => rows.remove(&key),
            };
        }
        rows
    }

    /// Transactions of two statements each. They want the same few keys and
    /// values of the second column, so they wait for each other in each index.
    async fn write(self: Arc<Self>, id: u32) {
        for round in 0..2 {
            let trx = self.db.e.sys.trx_begin(RR).await.unwrap();
            let mut changes = Changes::new();
            let mut r = Ok(());
            for i in 0..2 {
                let n = 1 + id * 10 + round * 2 + i;
                r = self.statement(&trx, &mut changes, n).await;
                if r.is_err() {
                    break;
                }
            }
            pause(100).await;
            match r {
                // The rollback has been done.
                Err(DbErr::Deadlock) => {}
                Err(e) => panic!("{e:?}"),
                Ok(()) if thread_rng().gen_bool(0.3) => {
                    self.db.rollback(&trx).await;
                    continue;
                }
                Ok(()) => {
                    let rows = self.with(&changes);
                    *self.rows.lock().unwrap() = rows;
                }
            }
            trx.commit().await.unwrap();
        }
    }

    /// Inserts, updates or deletes a row. An update can change its key.
    async fn statement(
        &self,
        trx: &Arc<Trx>,
        changes: &mut Changes,
        n: u32,
    ) -> Result<(), DbErr> {
        let db = &self.db;
        let key = db.any_row() * STEP;
        let (rows, pb) = db.read(trx, key, 1, false, LockMode::X).await?;
        let old = rows.into_iter().next().filter(|r| r.key == key);
        let rows = self.with(changes);
        assert_eq!(old.as_ref(), rows.get(&key), "{WRONG_ROWS}");
        let mut new = Row {
            key,
            c2: Some(c2_of(db.any_row(), 0)),
            n,
            len: VIEW_LENGTHS[thread_rng().gen_range(0..3)],
        };
        let mut delete = false;
        let r = if let Some(old) = &old {
            delete = thread_rng().gen_bool(0.3);
            if thread_rng().gen_bool(0.3) {
                new.key = db.any_row() * STEP;
            }
            if delete {
                db.delete(trx, &pb).await
            } else {
                db.update(trx, &pb, old, &new).await
            }
        } else {
            db.insert(trx, &new).await
        };
        if r == Err(DbErr::DuplicateKey) {
            // The other row is locked now.
            let rows = self.with(changes);
            let mut others = rows.values().filter(|r| r.key != key);
            assert!(
                others.any(|r| r.key == new.key || r.c2 == new.c2),
                "{WRONG_ROWS}: no other row is like {new:?}"
            );
            return Ok(());
        }
        r?;
        changes.insert(key, None);
        if !delete {
            changes.insert(new.key, Some(new));
        }
        Ok(())
    }

    async fn purge(self: Arc<Self>) {
        for _ in 0..4 {
            pause(500).await;
            let mut purger = self.db.env.purger();
            self.purge.run_batch(&mut purger).await.unwrap();
        }
    }

    /// All indexes have the entries of the last rows, and nothing else.
    async fn check_end(&self) {
        let mut purger = self.db.env.purger();
        self.purge.run_until_idle(&mut purger).await.unwrap();
        self.db.check_pages().await;
        let trx = self.db.e.sys.trx_begin(RR).await.unwrap();
        let (rows, _) =
            self.db.read(&trx, 0, 100, false, LockMode::None).await.unwrap();
        trx.commit().await.unwrap();
        let want = self.rows.lock().unwrap().clone();
        assert!(rows.iter().eq(want.values()), "{WRONG_ROWS}: {rows:?}");
        for (i, index) in self.db.table.indexes.iter().enumerate().skip(1) {
            let mut entries: Vec<_> = (self.db.e.scan(index).await.iter())
                .map(|r| {
                    assert!(!r.is_deleted(), "{OLD_ENTRY}");
                    let v = index.values(r).unwrap();
                    let field = |i| number(v.get(i).unwrap().unwrap());
                    (field(1), field(0))
                })
                .collect();
            entries.sort_unstable();
            let first = |r: &Row| if i == 1 { r.c2.unwrap() } else { r.n };
            let want = want.values().map(|r| (r.key, first(r)));
            assert!(want.eq(entries), "{WRONG_ROWS}: index {i}");
        }
    }
}

fn statements_wait(formats: Formats) {
    let new = new_db(Kind {
        formats,
        indexes: Indexes::UniqueSecond,
        rows: ROWS.end,
    });
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Statements::new(new).await;
            let mut tasks = Vec::new();
            for id in 0..3 {
                tasks.push(spawn(db.clone().write(id)));
            }
            tasks.push(spawn(db.clone().purge()));
            for t in tasks {
                t.await.unwrap();
            }
            db.check_end().await;
        })
    });
}

/// Statements have changed some indexes and wait for a lock in the next one.
/// Meanwhile others change the same pages, and purge removes records there.
#[test]
fn statements_wait_between_two_indexes() {
    statements_wait(TYPED);
}

#[test]
fn statements_wait_between_two_indexes_in_prefix_pages() {
    statements_wait(PREFIX);
}

#[test]
fn statements_wait_between_two_indexes_in_truncated_pages() {
    statements_wait(TRUNCATED);
}

// -------------------------------------------------------------------
// Consistent reads meet purge and rollbacks.
// -------------------------------------------------------------------

/// The lengths of the third column, next to a long second one.
const VIEW_LENGTHS: [usize; 3] = [10, 1_000, 3_000];
/// The longest ones need one and two pages of their own.
const LARGE_LENGTHS: [usize; 3] = [10, 15_000, 25_000];

/// One of three values that only row `i` has. With another one, its entry
/// goes to another part of the index.
fn c2_of(i: u32, value: u32) -> u32 {
    value * 1_000 + i
}

/// The versions of a row, `None` for a deleted one. A transaction adds its
/// version before it commits, with the row still locked.
struct Versions {
    all: Vec<Option<Row>>,
    committed: usize,
}

struct Snapshots {
    db: Arc<Db>,
    purge: TrxPurge,
    /// The lengths of the third column.
    lengths: [usize; 3],
    /// A `std` mutex, as in [`Db`].
    rows: StdMutex<Vec<Versions>>,
}

impl Snapshots {
    async fn new(db: &NewDb, lengths: [usize; 3]) -> Arc<Self> {
        let db = Db::new(db).await;
        let trx = db.e.sys.trx_begin(RR).await.unwrap();
        let (rows, _) =
            db.read(&trx, 0, 100, false, LockMode::None).await.unwrap();
        trx.commit().await.unwrap();
        let mut rows = rows.into_iter();
        let rows =
            ROWS.map(|_| Versions { all: vec![rows.next()], committed: 1 });
        Arc::new(Snapshots {
            purge: TrxPurge::new(&db.e.sys),
            db,
            lengths,
            rows: StdMutex::new(rows.collect()),
        })
    }

    /// Updates, deletes or inserts two rows, and commits or rolls back.
    async fn write(self: Arc<Self>, id: u32) {
        for round in 0..2 {
            let trx = self.db.e.sys.trx_begin(RR).await.unwrap();
            let first = self.db.near + thread_rng().gen_range(0..2);
            let mut changed = Vec::new();
            for i in [first, first + 1] {
                let row = (!thread_rng().gen_bool(0.3)).then(|| Row {
                    key: i * STEP,
                    c2: Some(c2_of(i, thread_rng().gen_range(0..3))),
                    // A number that no other version has.
                    n: 1 + 4 * i + 100 * (2 * round + id),
                    len: self.lengths[thread_rng().gen_range(0..3)],
                });
                match self.put(&trx, i, &row).await {
                    Ok(()) => changed.push((i, row)),
                    // The rollback has been done.
                    Err(DbErr::Deadlock) => break,
                    Err(e) => panic!("{e:?}"),
                }
            }
            if changed.len() < 2 {
                trx.commit().await.unwrap();
            } else if thread_rng().gen_bool(0.4) {
                self.db.rollback(&trx).await;
            } else {
                self.commit(&trx, &changed).await;
            }
        }
    }

    /// Inserts, updates or deletes row `i`, so that it is `new` afterwards.
    async fn put(
        &self,
        trx: &Arc<Trx>,
        i: u32,
        new: &Option<Row>,
    ) -> Result<(), DbErr> {
        let db = &self.db;
        let key = i * STEP;
        let (rows, pb) = db.read(trx, key, 1, false, LockMode::X).await?;
        let old = rows.into_iter().next().filter(|r| r.key == key);
        let last = self.rows.lock().unwrap()[i as usize].all.last().cloned();
        assert_eq!(old, last.unwrap(), "{WRONG_ROWS}");
        match (old, new) {
            (None, None) => Ok(()),
            (None, Some(new)) => db.insert(trx, new).await,
            (Some(_), None) => db.delete(trx, &pb).await,
            (Some(old), Some(new)) => db.update(trx, &pb, &old, new).await,
        }
    }

    async fn commit(&self, trx: &Trx, changed: &[(u32, Option<Row>)]) {
        for (i, row) in changed {
            let rows = &mut *self.rows.lock().unwrap();
            rows[*i as usize].all.push(row.clone());
        }
        trx.commit().await.unwrap();
        for (i, _) in changed {
            self.rows.lock().unwrap()[*i as usize].committed += 1;
        }
    }

    /// Updates the second column of row `i`.
    async fn set_c2(&self, i: u32, value: u32) {
        let trx = self.db.e.sys.trx_begin(RR).await.unwrap();
        let c2 = Some(c2_of(i, value));
        let row = Row { key: i * STEP, c2, n: value, len: VIEW_LENGTHS[0] };
        let changed = (i, Some(row));
        self.put(&trx, i, &changed.1).await.unwrap();
        self.commit(&trx, &[changed]).await;
    }

    /// All rows that `trx` sees through index `index`, which are read in the
    /// clustered index, or only `(c2, c1)` as the secondary index has them.
    async fn scan(
        &self,
        trx: &Arc<Trx>,
        index: usize,
        clustered: bool,
    ) -> Vec<Row> {
        let db = &self.db;
        let mut pb = Prebuilt::new(db.table.clone(), index);
        pb.need_to_access_clustered = clustered;
        let (mut rows, mut op) = (Vec::new(), CurOp::MoveTo);
        loop {
            let (mode, exact) = (SrchMode::G, MatchMode::Default);
            let r =
                row_search_for_client(&db.env, trx, &mut pb, mode, exact, op);
            match r.await {
                Ok(()) => {}
                Err(DbErr::EndOfIndex | DbErr::RecordNotFound) => break,
                Err(e) => panic!("{WRONG_ROWS}: {e:?}"),
            }
            rows.push(if index == 0 || clustered {
                db.row(&pb).await
            } else {
                let r = pb.current().unwrap();
                let v = db.table.indexes[1].values(r).unwrap();
                let c2 = v.get(0).unwrap().unwrap();
                let key = v.get(1).unwrap().unwrap();
                Row { key: number(key), c2: Some(number(c2)), n: 0, len: 0 }
            });
            pb.leave_row();
            op = CurOp::Next;
        }
        rows.sort_by_key(|r| r.key);
        rows
    }

    /// Reads all rows several times in one transaction, through both
    /// indexes. Each time they are the same, and they are as a transaction
    /// left them that committed before the first read ended.
    async fn read(self: Arc<Self>) {
        for _ in 0..2 {
            pause(500).await;
            let trx = self.db.e.sys.trx_begin(RR).await.unwrap();
            let count = |f: &dyn Fn(&Versions) -> usize| {
                self.rows.lock().unwrap().iter().map(f).collect::<Vec<_>>()
            };
            let first = count(&|v| v.committed);
            trx.assign_read_view().unwrap();
            let last = count(&|v| v.all.len());
            let entries = self.scan(&trx, 1, false).await;
            let rows = self.scan(&trx, 1, true).await;
            assert_eq!(rows, self.scan(&trx, 0, true).await, "{WRONG_ROWS}");
            let in_rows = rows.iter().map(|r| (r.key, r.c2));
            assert!(
                entries.iter().map(|r| (r.key, r.c2)).eq(in_rows),
                "{WRONG_ROWS}: {entries:?} in the index, {rows:?} in the table"
            );
            trx.commit().await.unwrap();

            for (i, v) in self.rows.lock().unwrap().iter().enumerate() {
                let key = i as u32 * STEP;
                let row = rows.iter().find(|r| r.key == key).cloned();
                assert!(
                    v.all[first[i] - 1..last[i]].contains(&row),
                    "{WRONG_ROWS}: {row:?}"
                );
            }
        }
    }

    async fn purge(self: Arc<Self>) {
        for _ in 0..4 {
            pause(500).await;
            let mut purger = self.db.env.purger();
            self.purge.run_batch(&mut purger).await.unwrap();
        }
    }

    /// Purge removes all old versions. What is left are the last ones.
    async fn check_end(&self) {
        let mut purger = self.db.env.purger();
        self.purge.run_until_idle(&mut purger).await.unwrap();
        self.db.check_pages().await;
        let trx = self.db.e.sys.trx_begin(RR).await.unwrap();
        let rows = self.scan(&trx, 0, true).await;
        assert_eq!(rows, self.scan(&trx, 1, true).await, "{WRONG_ROWS}");
        trx.commit().await.unwrap();
        for (i, v) in self.rows.lock().unwrap().iter().enumerate() {
            let row = rows.iter().find(|r| r.key == i as u32 * STEP);
            let last = v.all.last().unwrap();
            assert_eq!(row, last.as_ref(), "{WRONG_ROWS}");
        }
        for index in &self.db.table.indexes {
            let recs = self.db.e.scan(index).await;
            let live = recs.iter().filter(|r| !r.is_deleted()).count();
            assert_eq!(live, rows.len());
            assert_eq!(recs.len(), live, "{OLD_ENTRY}");
        }
        let mut m = self.db.e.io.mtr().await.unwrap();
        validate_extern_pages(&mut m, &self.db.table).await;
    }
}

/// With `rows` of the [`ROWS`] in the beginning. The others are inserted.
fn views_meet_purge(formats: Formats, rows: u32, lengths: [usize; 3]) {
    let new = new_db(Kind { formats, indexes: Indexes::Second, rows });
    check_n(SCHEDULES / 2, move || {
        if bug_is_planted(FORGOTTEN_VERSIONS) {
            plant(Some(Plant::PurgeForgetsVersions));
        } else if bug_is_planted(NEW_ROW_PURGED) {
            plant(Some(Plant::PurgeTakesNewRow));
        }
        block_on(async {
            let db = Snapshots::new(new, lengths).await;
            let mut tasks = Vec::new();
            for id in 0..2 {
                tasks.push(spawn(db.clone().write(id)));
                tasks.push(spawn(db.clone().read()));
            }
            tasks.push(spawn(db.clone().purge()));
            for t in tasks {
                t.await.unwrap();
            }
            db.check_end().await;
        })
    });
}

/// Rows are updated, deleted, inserted again, rolled back and purged, while
/// others read them in one view through both indexes.
#[test]
fn views_meet_purge_and_rollbacks() {
    views_meet_purge(TYPED, ROWS.end, VIEW_LENGTHS);
}

#[test]
fn views_meet_purge_and_rollbacks_in_prefix_pages() {
    views_meet_purge(PREFIX, ROWS.end, VIEW_LENGTHS);
}

#[test]
fn views_meet_purge_and_rollbacks_in_truncated_pages() {
    views_meet_purge(TRUNCATED, ROWS.end, VIEW_LENGTHS);
}

/// Values are stored on pages of their own, after the row was inserted or
/// updated. Before that the row has a reference that is zero, which nobody
/// else may see.
#[test]
fn views_and_locks_meet_values_that_are_being_stored() {
    views_meet_purge(TYPED, 1, LARGE_LENGTHS);
}

/// Purge removes an index entry, for which it has to merge pages. That takes
/// two tries, and between them the row gets its old value back.
#[test]
fn purge_meets_a_value_that_comes_back() {
    let new = new_db(Kind {
        formats: TYPED,
        indexes: Indexes::Second,
        rows: ROWS.end,
    });
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Snapshots::new(new, VIEW_LENGTHS).await;
            let i = thread_rng().gen_range(ROWS);
            // The second try is only needed if the next page has room, so some
            // other entries go first. Often it isn't needed even then.
            for other in ROWS.filter(|other| *other != i) {
                if thread_rng().gen_bool(0.5) {
                    db.set_c2(other, 1).await;
                }
            }
            db.clone().purge().await;
            db.set_c2(i, 1).await;
            let purge = spawn(db.clone().purge());
            pause(1_000).await;
            db.set_c2(i, 0).await;
            purge.await.unwrap();
            db.check_end().await;
        })
    });
}

/// A row gets its old value back and that is rolled back, while purge looks
/// whether the index entry with that value is needed.
#[test]
fn purge_meets_the_rollback_of_a_value() {
    let new = new_db(Kind {
        formats: TYPED,
        indexes: Indexes::Second,
        rows: ROWS.end,
    });
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Snapshots::new(new, VIEW_LENGTHS).await;
            db.set_c2(1, 1).await;
            let trx = db.db.e.sys.trx_begin(RR).await.unwrap();
            let c2 = Some(c2_of(1, 0));
            let row = Row { key: STEP, c2, n: 2, len: VIEW_LENGTHS[0] };
            db.put(&trx, 1, &Some(row)).await.unwrap();
            let purge = spawn(db.clone().purge());
            pause(1_000).await;
            db.db.rollback(&trx).await;
            purge.await.unwrap();
            db.check_end().await;
        })
    });
}

/// Increments a row that another transaction has inserted, if it is there.
async fn increment(db: Arc<Db>, key: u32) -> bool {
    let trx = db.e.sys.trx_begin(RR).await.unwrap();
    let (rows, pb) = db.read(&trx, key, 1, false, LockMode::X).await.unwrap();
    let found = rows.first().filter(|r| r.key == key);
    if let Some(old) = found {
        let new = Row { n: old.n + 1, ..*old };
        db.update(&trx, &pb, old, &new).await.unwrap();
    }
    trx.commit().await.unwrap();
    found.is_some()
}

/// A transaction has inserted a row, and has only an implicit lock on it. While
/// it commits or rolls back, two others want the row. Each of them finds the
/// lock or a finished transaction, and nobody gets a lock that stays. A view
/// sees the row or doesn't, but the same each time.
#[test]
fn an_implicit_lock_meets_the_end_of_its_transaction() {
    let new = new_db(Kind {
        formats: TYPED,
        indexes: Indexes::Clustered,
        rows: ROWS.end,
    });
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let key = db.any_row() * STEP + 1;
            let trx = db.e.sys.trx_begin(RR).await.unwrap();
            let row = Row { key, c2: None, n: 0, len: LENGTHS[0] };
            db.insert(&trx, &row).await.unwrap();
            let others: Vec<_> =
                (0..2).map(|_| spawn(increment(db.clone(), key))).collect();
            let reader = {
                let db = db.clone();
                spawn(async move {
                    let trx = db.e.sys.trx_begin(RR).await.unwrap();
                    let none = LockMode::None;
                    let read = || db.read(&trx, key, 1, false, none);
                    let (rows, _) = read().await.unwrap();
                    pause(100).await;
                    let (again, _) = read().await.unwrap();
                    assert_eq!(rows, again, "{WRONG_ROWS}");
                    trx.commit().await.unwrap();
                })
            };
            pause(300).await;
            let commits = thread_rng().gen_bool(0.7);
            if commits {
                trx.commit().await.unwrap();
            } else {
                db.rollback(&trx).await;
            }
            let mut n = 0;
            for t in others {
                n += u32::from(t.await.unwrap());
            }
            reader.await.unwrap();
            db.check_pages().await;
            let trx = db.e.sys.trx_begin(RR).await.unwrap();
            let read = db.read(&trx, key, 1, false, LockMode::None);
            let (rows, _) = read.await.unwrap();
            trx.commit().await.unwrap();
            let found = rows.first().filter(|r| r.key == key).map(|r| r.n);
            assert_eq!(found, commits.then_some(n), "{LOST_UPDATE}");
            // The row was there from the beginning.
            assert_eq!(n, if commits { 2 } else { 0 }, "{LOST_UPDATE}");
        })
    });
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// An insert without waiting looks at the locks before it has latched the leaf
/// for the change.
const LOCKS_BEFORE_LATCH: &str = "locks_before_latch";

/// What the mistake [`LOCKS_BEFORE_LATCH`] finds, if it is planted.
pub(super) fn looks_early(
    env: &RowEnv,
    trx: &Trx,
    table: &RowTable,
    entry: &DTuple,
) -> Option<bool> {
    if !bug_is_planted(LOCKS_BEFORE_LATCH) {
        return None;
    }
    let def = &table.clust().def;
    let stack = env.io.pool_stack()?;
    let mut mtr = Mtr::with_env(&stack.pool, &stack.log, &stack.env);
    let mut cur = BtrCur::for_index(def);
    let (mode, latch) = (PAGE_CUR_LE, BTR_SEARCH_LEAF);
    btr_cur_try_search(&mut mtr, def, entry, mode, latch, &mut cur).ok()?;
    let p = mtr.bytes(mtr.slot_of(cur.page)?);
    let next = page_rec_get_next(p, cur.rec).ok()?;
    let heap_no = page_rec_get_heap_no(p, next);
    let (trx_id, id) = (trx.trx_get_id(), table.id());
    Some(env.sys.lock_sys().may_insert(trx_id, id, cur.page, heap_no))
}

/// A cached undo segment stays among the cached ones when a transaction takes
/// it, so another one can take it, too.
pub(crate) const SEGMENT_KEPT: &str = "segment_kept";

/// The requests that wait for a record are lost when a split or merge moves
/// it.
pub(crate) const WAITERS_LOST: &str = "waiters_lost";
/// The gap at the end of the left page isn't locked after a split.
pub(crate) const SPLIT_OPENS_GAP: &str = "split_opens_gap";
/// The locks stay at the old heap numbers when a page that gets other limits
/// is laid out anew.
pub(crate) const LIMITS_LEAVE_LOCKS: &str = "limits_leave_locks";
/// The locks of the gap between two pages are gone after a merge.
pub(crate) const MERGE_OPENS_GAP: &str = "merge_opens_gap";
/// A transaction that commits gets a lock of its own for a row that it has
/// inserted, which nobody releases.
pub(crate) const LOCK_AFTER_COMMIT: &str = "lock_after_commit";

/// A new index entry doesn't raise the highest transaction id of its page.
pub(crate) const OLD_MAX_TRX_ID: &str = "old_max_trx_id";
/// A read lets go of the page before it builds the old version of a row.
pub(crate) const ROW_NOT_LATCHED: &str = "row_not_latched";
/// A read that waits for an undo page keeps the version of a transaction that
/// can still roll back.
pub(crate) const ACTIVE_VERSION_KEPT: &str = "active_version_kept";
/// Purge doesn't look whether a later version needs an index entry.
const FORGOTTEN_VERSIONS: &str = "forgotten_versions";
/// The same, but only when it tries again under the index latch.
pub(crate) const NOT_LOOKED_AGAIN: &str = "not_looked_again";
/// A cursor goes on at its old place on a page that has changed.
pub(crate) const OLD_POSITION: &str = "old_position";
/// An insert goes behind the last record of the leaf it remembers, although the
/// row belongs to the next one.
pub(crate) const PAST_LEAF: &str = "past_leaf";
/// Purge removes a row that was inserted again.
const NEW_ROW_PURGED: &str = "new_row_purged";

/// The locks of the gap at the end of the only leaf are lost when it becomes
/// the root.
pub(crate) const LIFT_OPENS_GAP: &str = "lift_opens_gap";
/// A statement that has waited goes on with the next index.
pub(crate) const INDEX_SKIPPED: &str = "index_skipped";
/// An update that has waited begins again with the clustered index.
pub(crate) const BEGINS_AGAIN: &str = "begins_again";
/// A rollback leaves an index entry that purge has kept for the row it undoes.
pub(crate) const ENTRY_LEFT: &str = "entry_left";
/// A locking read doesn't see that the row belongs to a transaction that has
/// inserted or changed it.
pub(crate) const HOLDER_OVERLOOKED: &str = "holder_overlooked";

/// A locking read that waits for a page has no lock on the gap that it has come
/// over.
pub(crate) const GAP_LEFT_OPEN: &str = "gap_left_open";

/// A commit releases the locks while its transaction is still in the list.
pub(crate) const UNLOCKED_EARLY: &str = "unlocked_early";
/// The same, but only of a commit without waiting.
pub(crate) const SHORT_UNLOCKED_EARLY: &str = "short_unlocked_early";
/// The lowest id of a transaction that can be active is one too high.
pub(crate) const MIN_TOO_HIGH: &str = "min_too_high";

/// Shuttle finds that nobody makes progress any more.
const STUCK: &str = "deadlock!";
/// Such a mistake breaks so much that several checks can notice it first.
const ANY_FAILURE: &str = "panicked at";

fn finds(bug: &str, message: &str) {
    let test =
        concat!(module_path!(), "::record_locks_meet_splits_and_merges");
    assert_bug_is_found(test, bug, message);
}

#[test]
fn planted_lost_waiters_are_found() {
    finds(WAITERS_LOST, STUCK);
}

#[test]
fn planted_look_at_locks_before_the_latch_is_found() {
    let test = concat!(
        module_path!(),
        "::inserts_without_waiting_meet_locks_and_splits"
    );
    assert_bug_is_found(test, LOCKS_BEFORE_LATCH, NOT_REPEATED);
}

#[test]
fn planted_row_past_its_leaf_is_found() {
    let test =
        concat!(module_path!(), "::a_remembered_leaf_meets_splits_and_merges");
    assert_bug_is_found(test, PAST_LEAF, ANY_FAILURE);
}

#[test]
fn planted_undo_segment_for_two_is_found() {
    let test =
        concat!(module_path!(), "::first_inserts_share_the_undo_segments");
    assert_bug_is_found(test, SEGMENT_KEPT, "panicked at");
}

#[test]
fn planted_gap_after_a_split_is_found() {
    finds(SPLIT_OPENS_GAP, NOT_REPEATED);
}

#[test]
fn planted_gap_after_a_merge_is_found() {
    finds(MERGE_OPENS_GAP, NOT_REPEATED);
}

#[test]
fn planted_gap_after_a_merge_of_prefix_pages_is_found() {
    let test = concat!(
        module_path!(),
        "::record_locks_meet_splits_and_merges_of_prefix_pages"
    );
    assert_bug_is_found(test, MERGE_OPENS_GAP, NOT_REPEATED);
}

#[test]
fn planted_locks_at_old_heap_numbers_are_found() {
    let test = concat!(
        module_path!(),
        "::record_locks_meet_splits_and_merges_of_truncated_pages"
    );
    assert_bug_is_found(test, LIMITS_LEAVE_LOCKS, ANY_FAILURE);
}

#[test]
fn planted_lock_after_a_commit_is_found() {
    finds(LOCK_AFTER_COMMIT, ANY_FAILURE);
}

#[test]
fn planted_old_position_is_found() {
    finds(OLD_POSITION, ANY_FAILURE);
}

#[test]
fn planted_old_position_without_a_key_is_found() {
    let test = concat!(
        module_path!(),
        "::positions_without_a_key_meet_splits_and_merges"
    );
    assert_bug_is_found(test, OLD_POSITION, ANY_FAILURE);
}

#[test]
fn planted_gap_after_a_lift_is_found() {
    let test = concat!(
        module_path!(),
        "::record_locks_meet_a_tree_that_becomes_lower"
    );
    assert_bug_is_found(test, LIFT_OPENS_GAP, NOT_REPEATED);
}

fn statement_test_finds(bug: &str) {
    let test =
        concat!(module_path!(), "::statements_wait_between_two_indexes");
    assert_bug_is_found(test, bug, ANY_FAILURE);
}

#[test]
fn planted_skipped_index_is_found() {
    statement_test_finds(INDEX_SKIPPED);
}

#[test]
fn planted_update_that_begins_again_is_found() {
    statement_test_finds(BEGINS_AGAIN);
}

#[test]
fn planted_entry_after_a_rollback_is_found() {
    let test =
        concat!(module_path!(), "::purge_meets_the_rollback_of_a_value");
    assert_bug_is_found(test, ENTRY_LEFT, OLD_ENTRY);
}

#[test]
fn planted_read_that_overlooks_a_holder_is_found() {
    let test = concat!(
        module_path!(),
        "::views_and_locks_meet_values_that_are_being_stored"
    );
    assert_bug_is_found(test, HOLDER_OVERLOOKED, WRONG_ROWS);
}

fn end_test_finds(bug: &str) {
    let test = concat!(
        module_path!(),
        "::an_implicit_lock_meets_the_end_of_its_transaction"
    );
    assert_bug_is_found(test, bug, ANY_FAILURE);
}

#[test]
fn planted_early_release_of_the_locks_is_found() {
    end_test_finds(UNLOCKED_EARLY);
}

#[test]
fn planted_early_release_in_a_commit_without_waiting_is_found() {
    end_test_finds(SHORT_UNLOCKED_EARLY);
}

#[test]
fn planted_lock_after_the_end_is_found() {
    end_test_finds(LOCK_AFTER_COMMIT);
}

#[test]
fn planted_id_above_an_active_one_is_found() {
    let test = concat!(
        module_path!(),
        "::views_and_locks_meet_values_that_are_being_stored"
    );
    assert_bug_is_found(test, MIN_TOO_HIGH, WRONG_ROWS);
}

fn view_test_finds(bug: &str, message: &str) {
    let test = concat!(module_path!(), "::views_meet_purge_and_rollbacks");
    assert_bug_is_found(test, bug, message);
}

#[test]
fn planted_old_max_trx_id_is_found() {
    view_test_finds(OLD_MAX_TRX_ID, WRONG_ROWS);
}

#[test]
fn planted_read_without_latch_is_found() {
    view_test_finds(ROW_NOT_LATCHED, ANY_FAILURE);
}

#[test]
fn planted_version_of_an_active_transaction_is_found() {
    view_test_finds(ACTIVE_VERSION_KEPT, ANY_FAILURE);
}

#[test]
fn planted_purge_of_a_needed_entry_is_found() {
    view_test_finds(FORGOTTEN_VERSIONS, WRONG_ROWS);
}

#[test]
fn planted_second_try_of_purge_is_found() {
    let test =
        concat!(module_path!(), "::purge_meets_a_value_that_comes_back");
    assert_bug_is_found(test, NOT_LOOKED_AGAIN, WRONG_ROWS);
}

#[test]
fn planted_purge_of_a_new_row_is_found() {
    view_test_finds(NEW_ROW_PURGED, ANY_FAILURE);
}
