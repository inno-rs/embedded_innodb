//! Shuttle tests of read views, the commit log, the history floor and purge.
//! How to run them and replay a failure:
//! book/reference/contributing/testing.md.
//!
//! The transactions, undo logs, history lists and purge are real, on a real
//! buffer pool that only counts LSNs. The table is not: it is a map behind a
//! latch, which stands for the leaf page of a clustered index.

use std::{
    collections::BTreeMap,
    ops::RangeInclusive,
    sync::{Mutex as StdMutex, OnceLock},
    time::Duration,
};

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::{
    sync::Mutex as Latch,
    task::{JoinHandle, spawn, yield_now},
};

use super::*;
use crate::{
    buf::pool::{
        BufPool, BufPoolConfig, LsnSource, NoRedo, PoolDeps, PoolImpl,
        runtime::{BoxFuture, Sleeper, Spawner},
    },
    fil::{fil0fil::Fil, fil0types::FilType},
    fsp::{
        fsp0fsp::{fsp_header_init, fsp_lock_space},
        fsp0io::{FspIo, MemSpaces},
        fsp0sys::ibuf_tree_create,
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{PageNo, SpaceId, UNIV_PAGE_SIZE},
    lock::{
        lock0lock::LockSys, lock0trx::IsolationLevel, lock0types::LockMode,
    },
    mtr::mtr0stop::Stop,
    mtr::{
        mtr0env::{EnvMtr, PageEnv, PoolStack},
        mtr0mtr::{LogSink, MtrEnv, set_redo_verify},
    },
    page::page0types::PageWrite,
    read::{
        read0read_tests::tests::{Row, Rows, insert, modify},
        row0vers::{prev_version_build, row_vers_build_for_consistent_read},
    },
    row::{row0shuttle_tests::UNLOCKED_EARLY, row0trx::trx_handle},
    tests::test0shuttle::{assert_bug_is_found, assert_bug_shows, check_n},
    trx::{
        trx0purge::{HistoryRetention, PurgeRec, RowPurge, TrxPurge},
        trx0rec::{TRX_UNDO_DEL_MARK_REC, trx_undo_rec_parse},
        trx0rseg::trx_rseg_header_create,
        trx0sys::trx_sysf_create,
        trx0types::TrxState,
    },
};

/// A schedule takes some milliseconds, most of them for the undo logs.
const SCHEDULES: usize = 1_500;

/// Each writer has a row of its own, so writers never wait for a row lock.
const ROWS: usize = 2;

/// The versions of a row: 0 is no row, then it is inserted, updated and
/// deleted, each by a transaction of its own.
const DELETED: usize = 3;

const LOST: &str = "the history of an open view was purged";
const BROKEN_PROMISE: &str = "history was purged that the retention keeps";
const WRONG_VERSION: &str = "the view sees the wrong version";
const WRONG_ORDER: &str = "purge went back to an older log";
const OWN_HIDDEN: &str = "a transaction doesn't see its own change";
const REUSED: &str = "the undo page belongs to somebody else";
const WRONG_RECORDS: &str = "purge got the wrong records";
const OVERLOOKED: &str = "purge has overlooked a log";
const WRONG_END: &str = "the end of a transaction is seen in a wrong order";

/// Runs the background work of the pool, which only reads pages, at once.
#[derive(Debug)]
struct Inline;

impl Spawner for Inline {
    fn spawn(&self, f: BoxFuture<'static, ()>) {
        block_on(f)
    }
}

impl Sleeper for Inline {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// Pages of the system tablespace.
const PAGES: u32 = 640;

/// The pages of a new database with three rollback segments. They never
/// change, so all schedules can use the same.
fn new_database() -> &'static [(PageNo, Vec<u8>)] {
    static IMAGE: OnceLock<Vec<(PageNo, Vec<u8>)>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let mut io = MemSpaces::new();
        io.create_space(0, PAGES);
        block_on(async {
            waiting(&mut io, |io| fsp_header_init(io, 0, PAGES, 0))
                .await
                .unwrap();
            waiting(&mut io, ibuf_tree_create).await.unwrap();
            waiting(&mut io, trx_sysf_create).await.unwrap();
            for _ in 0..2 {
                let max_size = u32::MAX - 1;
                waiting(&mut io, |io| trx_rseg_header_create(io, 0, max_size))
                    .await
                    .unwrap();
            }
            io.commit().await.unwrap();
        });
        let image = io.image(0).unwrap();
        (0..)
            .zip(image.as_chunks::<UNIV_PAGE_SIZE>().0)
            .filter(|(_, page)| page.iter().any(|&b| b != 0))
            .map(|(no, page)| (no, page.to_vec()))
            .collect()
    })
}

/// A new transaction system. With three rollback segments, transactions use
/// two of them (not the system one), and can commit at the same time.
async fn trx_sys() -> TrxSys {
    // The self-check of the redo log takes most of the time.
    set_redo_verify(false);
    let fil = Arc::new(Fil::new(10));
    assert!(fil.space_create("sys", 0, 0, FilType::FilTablespace));
    // There is no such file. The pool is large enough to keep all pages.
    assert!(fil.node_create("none", PAGES as usize, 0, false));
    let mut config = BufPoolConfig::with_frames(64);
    config.pool_impl = PoolImpl::Hash;
    let lsn = Arc::new(LsnSource::default());
    let deps = PoolDeps {
        fil: fil.clone(),
        wal: Arc::new(NoRedo::new(lsn.clone())),
        doublewrite: None,
        runtime: Arc::new(Inline),
        background_flusher: false,
    };
    let pool = BufPool::new(config, deps).unwrap();
    let lock_sys = LockSys::with_lock_wait_timeout(None);
    let env = MtrEnv::new(fil, None, Some(lock_sys.clone()));
    let io = PageEnv::from(Arc::new(PoolStack::new(
        pool,
        LogSink::NoRedo(lsn),
        env,
    )));
    let mut m = io.mtr().await.unwrap();
    for (page_no, bytes) in new_database() {
        let mut page = m.page_create(0, *page_no).unwrap();
        page.write_bytes(0, bytes);
    }
    m.commit().await.unwrap();
    drop(m);
    TrxSys::open(io, lock_sys).await.unwrap().0
}

/// What the test knows about the transactions of one row. Index `v - 1` is
/// the transaction that wrote version `v`.
#[derive(Default)]
struct Commits {
    started: usize,
    /// The commit LSNs, added when the commit has returned.
    lsns: Vec<Lsn>,
}

/// What the retention promises to keep.
#[derive(Default)]
struct Promise {
    /// Everything from here on. Nothing is promised without it.
    from: Option<Lsn>,
    /// Only so many bytes of log.
    bytes: Option<u64>,
}

impl Promise {
    fn keeps(&self, lsn: Lsn, now: Lsn) -> bool {
        self.from.is_some_and(|from| lsn >= from)
            && self.bytes.is_none_or(|n| lsn >= now.saturating_sub(n))
    }
}

struct Db {
    sys: TrxSys,
    purge: TrxPurge,
    rows: Latch<BTreeMap<u8, Row>>,
    // `std` mutexes: these are not part of what is tested, and need no
    // schedules of their own.
    commits: StdMutex<[Commits; ROWS]>,
    max_floor: StdMutex<Lsn>,
    promise: StdMutex<Promise>,
}

/// The rows a read returned.
type Seen = [Option<u8>; ROWS];

/// What a read returns that sees version `v` of a row.
fn visible(v: usize) -> Option<u8> {
    (1..DELETED).contains(&v).then_some(v as u8)
}

impl Db {
    async fn new() -> Arc<Self> {
        let sys = trx_sys().await;
        Arc::new(Db {
            purge: TrxPurge::new(&sys),
            sys,
            rows: Latch::default(),
            commits: StdMutex::default(),
            max_floor: StdMutex::default(),
            promise: StdMutex::default(),
        })
    }

    /// The history floor. It must never be lower than before, nor above
    /// what the retention keeps.
    fn floor(&self) -> Lsn {
        let st = self.sys.state();
        let mut max = self.max_floor.lock().unwrap();
        assert!(st.history_floor >= *max, "the history floor moved down");
        *max = st.history_floor;
        let kept = self.promise.lock().unwrap().keeps(*max - 1, self.now());
        assert!(!kept, "{BROKEN_PROMISE}");
        *max
    }

    fn now(&self) -> Lsn {
        self.sys.current_lsn().unwrap()
    }

    /// Writes the given versions of row `row`.
    async fn write(&self, row: usize, versions: RangeInclusive<usize>) {
        let key = row as u8;
        for v in versions {
            let level = IsolationLevel::RepeatableRead;
            let trx = self.sys.trx_begin(level).await.unwrap();
            {
                let mut rows = self.rows.lock().await;
                let val = [v as u8];
                let new = match rows.get(&key) {
                    None => insert(&trx, &[key], &val).await,
                    Some(r) => {
                        let val = (v < DELETED).then_some(&val[..]);
                        modify(&trx, r, val).await
                    }
                };
                rows.insert(key, new);
            }
            self.commits.lock().unwrap()[row].started = v;
            let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
            self.commits.lock().unwrap()[row].lsns.push(lsn);
        }
    }

    /// A transaction reads all rows, and then writes `versions` of row `row`,
    /// so its view is older than its id. After each it sees its own change,
    /// and the rest as before.
    async fn read_and_write(
        self: Arc<Self>,
        row: usize,
        versions: RangeInclusive<usize>,
    ) {
        let key = row as u8;
        let trx = self.sys.trx_allocate();
        trx.start_to_read().unwrap();
        let mut seen = self.read(&trx.assign_read_view().unwrap()).await;
        for v in versions {
            trx.start_if_not_started().await.unwrap();
            {
                let mut rows = self.rows.lock().await;
                let new = modify(&trx, &rows[&key], Some(&[v as u8])).await;
                rows.insert(key, new);
            }
            seen[row] = Some(v as u8);
            let view = trx.assign_read_view().unwrap();
            assert_eq!(self.read(&view).await, seen, "{OWN_HIDDEN}");
        }
        trx.commit().await.unwrap();
    }

    /// Reads all rows in `view`.
    async fn read(&self, view: &ReadView) -> Seen {
        let mut seen = Seen::default();
        for (key, seen) in seen.iter_mut().enumerate() {
            let rows = self.rows.lock().await;
            let Some(r) = rows.get(&(key as u8)) else { continue };
            let version = if view.changes_visible(r.trx_id) {
                Some(r.clone())
            } else {
                row_vers_build_for_consistent_read(
                    &self.sys,
                    &mut Rows,
                    r.clone(),
                    view,
                )
                .await
                .expect(LOST)
            };
            *seen = version.filter(|r| !r.deleted).map(|r| r.val[0]);
        }
        seen
    }

    /// Opens a view as of `lsn` and reads twice in it. `None` if the
    /// history is gone.
    async fn read_at(&self, lsn: Lsn) -> Option<(Lsn, Seen)> {
        let view = match self.sys.read_view_open_at_lsn(lsn).await {
            Ok(view) => view,
            Err(e) => {
                assert_eq!(e, DbErr::MissingHistory);
                assert!(lsn < self.floor(), "refused {lsn} without a reason");
                return None;
            }
        };
        let seen = self.read(&view).await;
        assert_eq!(self.read(&view).await, seen, "{WRONG_VERSION}");
        assert!(self.floor() <= lsn, "{LOST}");
        Some((lsn, seen))
    }

    /// Checks reads as of an LSN, once all writers are done.
    fn check_reads(&self, reads: &[(Lsn, Seen)]) {
        let commits = self.commits.lock().unwrap();
        for (lsn, seen) in reads {
            for (c, &seen) in commits.iter().zip(seen) {
                let v = c.lsns.partition_point(|l| l <= lsn);
                assert_eq!(
                    seen,
                    visible(v),
                    "{WRONG_VERSION} as of {lsn}, commits {:?}",
                    c.lsns
                );
            }
        }
    }

    /// Reads twice in an ordinary transaction. It sees all commits that had
    /// returned before its view was opened, and none that started after.
    async fn read_now(&self) {
        pause().await;
        let level = IsolationLevel::RepeatableRead;
        let trx = self.sys.trx_begin(level).await.unwrap();
        self.read_in(|| trx.assign_read_view().unwrap()).await;
        trx.commit().await.unwrap();
    }

    /// The same in views without a transaction, one after the other.
    async fn read_often(self: Arc<Self>) {
        for _ in 0..4 {
            pause().await;
            let mut open = None;
            self.read_in(|| {
                open.insert(self.sys.read_view_open_now(0)).view().clone()
            })
            .await;
        }
    }

    /// Reads twice in the view that `open` opens.
    async fn read_in(&self, open: impl FnOnce() -> Arc<ReadView>) {
        let first =
            self.commits.lock().unwrap().each_ref().map(|c| c.lsns.len());
        let view = open();
        let last = self.commits.lock().unwrap().each_ref().map(|c| c.started);
        let seen = self.read(&view).await;
        for row in 0..ROWS {
            assert!(
                (first[row]..=last[row]).any(|v| visible(v) == seen[row]),
                "{WRONG_VERSION}: {seen:?}, not {first:?} to {last:?}"
            );
        }
        assert_eq!(self.read(&view).await, seen, "{WRONG_VERSION}");
    }

    async fn purge(self: Arc<Self>) {
        for _ in 0..3 {
            pause().await;
            let mut rows = PurgeRows(self.clone());
            self.purge.run_batch(&mut rows).await.unwrap();
            self.floor();
        }
    }
}

/// Removes deleted rows, as `row_purge_del_mark`.
struct PurgeRows(Arc<Db>);

impl RowPurge for PurgeRows {
    async fn purge(
        &mut self,
        rec: &PurgeRec,
        _: &ReadView,
    ) -> Result<(), DbErr> {
        if rec.pars.rec_type == TRX_UNDO_DEL_MARK_REC {
            let undo = trx_undo_rec_parse(&rec.rec, 1)?;
            let key = undo.row_ref[0].data.unwrap()[0];
            let mut rows = self.0.rows.lock().await;
            // Only the purge of its last delete removes a row.
            let row = rows.get(&key).expect(WRONG_ORDER);
            if row.roll_ptr == rec.roll_ptr.to_u64() {
                rows.remove(&key);
            }
        }
        Ok(())
    }
}

/// Starts a writer for each row, see [`Db::write`].
fn spawn_writers(db: &Arc<Db>, last: usize) -> Vec<JoinHandle<()>> {
    (0..ROWS)
        .map(|row| {
            let db = db.clone();
            spawn(async move { db.write(row, 1..=last).await })
        })
        .collect()
}

/// Lets the other tasks go on for a while. Without it the readers are
/// often done before the first commit.
async fn pause() {
    for _ in 0..thread_rng().gen_range(0..100) {
        yield_now().await;
    }
}

/// A view as of an LSN sees the commits up to that LSN, also those that are
/// not finished when it is opened.
#[test]
fn views_meet_commits() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            let writers = spawn_writers(&db, DELETED);
            let mut reads = Vec::new();
            for _ in 0..3 {
                pause().await;
                reads.push(db.read_at(db.now()).await.unwrap());
            }
            for w in writers {
                w.await.unwrap();
            }
            db.check_reads(&reads);
        })
    });
}

/// A transaction that commits leaves the list, releases its locks, closes its
/// read view, and then can start again. Nobody sees a later one of these
/// without the earlier ones.
#[test]
fn the_end_of_a_transaction_is_seen_in_order() {
    check_n(SCHEDULES, || {
        block_on(async {
            let sys = trx_sys().await;
            let level = IsolationLevel::RepeatableRead;
            let trx = sys.trx_begin(level).await.unwrap();
            trx.assign_read_view().unwrap();
            insert(&trx, &[0], &[1]).await;
            let me = trx_handle(&trx);
            assert!(sys.lock_sys().try_lock_table(&me, 1, LockMode::IX));
            drop(me);
            let (sys2, trx2) = (sys.clone(), trx.clone());
            let watcher = spawn(async move {
                let has_list = || !sys2.trx_list().is_empty();
                let has_locks = || sys2.lock_sys().n_locks() != 0;
                let has_view = || sys2.n_read_views() != 0;
                let is_begun = || trx2.state() != TrxState::NotStarted;
                loop {
                    let ended = !is_begun();
                    assert!(!ended || !has_view(), "{WRONG_END}: view");
                    assert!(has_view() || !has_locks(), "{WRONG_END}: locks");
                    assert!(has_locks() || !has_list(), "{WRONG_END}: list");
                    if ended {
                        break;
                    }
                    yield_now().await;
                }
            });
            trx.commit().await.unwrap();
            watcher.await.unwrap();
        })
    });
}

/// The floor only moves up, also if a commit gets into the commit log after
/// one with a higher LSN. That takes a switch at one exact moment, which only
/// the PCT scheduler hits often enough.
#[test]
fn floor_meets_commits() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            let writers = spawn_writers(&db, 1);
            for _ in 0..3 {
                db.sys.purge_view_open();
                db.floor();
            }
            for w in writers {
                w.await.unwrap();
            }
            db.sys.purge_view_open();
            let last =
                db.commits.lock().unwrap().each_ref().map(|c| c.lsns[0]);
            assert_eq!(Some(db.floor()), last.into_iter().max());
        })
    });
}

/// Purge keeps what the open views need, whatever the order they are opened
/// in. A view whose history is gone is refused.
#[test]
fn views_meet_purge() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            let mut tasks = spawn_writers(&db, DELETED);
            tasks.push(spawn(db.clone().purge()));
            let db2 = db.clone();
            tasks.push(spawn(async move { db2.read_now().await }));
            let mut reads = Vec::new();
            for _ in 0..2 {
                pause().await;
                let lsn = thread_rng().gen_range(db.floor()..=db.now());
                reads.extend(db.read_at(lsn).await);
            }
            for t in tasks {
                t.await.unwrap();
            }
            db.check_reads(&reads);
        })
    });
}

/// Views that are copies of the last one in their slot see all commits that
/// had returned, and purge keeps what they need.
#[test]
fn copied_views_meet_purge() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            let mut tasks = spawn_writers(&db, DELETED);
            for _ in 0..2 {
                tasks.push(spawn(db.clone().read_often()));
                tasks.push(spawn(db.clone().purge()));
            }
            for t in tasks {
                t.await.unwrap();
            }
        })
    });
}

/// A view is copied while the one transaction that the copy doesn't see
/// commits, and purge comes right after it.
#[test]
fn a_copied_view_meets_one_commit() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            db.write(0, 1..=1).await;
            // The slot has a view from now on.
            drop(db.sys.read_view_open_now(0));
            let db2 = db.clone();
            let writer = spawn(async move {
                db2.write(0, 2..=2).await;
                db2.sys.purge_view_open();
            });
            let mut open = None;
            db.read_in(|| {
                open.insert(db.sys.read_view_open_now(0)).view().clone()
            })
            .await;
            writer.await.unwrap();
        })
    });
}

/// A view is a copy of that of a transaction that had its id before, and has
/// a change that isn't committed. The copy doesn't see it.
#[test]
fn a_copied_view_meets_its_first_creator() {
    check_n(SCHEDULES / 5, || {
        block_on(async {
            let db = Db::new().await;
            db.write(0, 1..=1).await;
            let other = spawn(db.clone().read_often());
            let level = IsolationLevel::RepeatableRead;
            let trx = db.sys.trx_begin(level).await.unwrap();
            trx.assign_read_view().unwrap();
            {
                let mut rows = db.rows.lock().await;
                let new = modify(&trx, &rows[&0], Some(&[2])).await;
                rows.insert(0, new);
            }
            db.clone().read_often().await;
            db.commits.lock().unwrap()[0].started = 2;
            trx.commit().await.unwrap();
            other.await.unwrap();
        })
    });
}

/// Transactions get their ids after their views, while others commit and
/// purge works.
#[test]
fn late_ids_meet_purge() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            for row in 0..ROWS {
                db.write(row, 1..=1).await;
            }
            let mut tasks = vec![spawn(db.clone().purge())];
            for row in 0..ROWS {
                let db = db.clone();
                tasks.push(spawn(async move {
                    for first in [2, 4] {
                        let versions = first..=first + 1;
                        db.clone().read_and_write(row, versions).await;
                    }
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
        })
    });
}

/// A view as of an older LSN is opened after one of now, and purge respects
/// it, too. All transactions have ended, so that only purge can meet the
/// reads.
#[test]
fn older_views_meet_purge() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            for row in 0..ROWS {
                db.write(row, 1..=DELETED).await;
            }
            let newer = db.sys.read_view_open_at_lsn(db.now()).await.unwrap();
            let purge = spawn(db.clone().purge());
            let mut reads = Vec::new();
            for _ in 0..2 {
                pause().await;
                let lsn = thread_rng().gen_range(db.floor()..=db.now());
                reads.extend(db.read_at(lsn).await);
            }
            purge.await.unwrap();
            drop(newer);
            db.check_reads(&reads);
        })
    });
}

/// Changes the retention and trims a few times. A promise is taken back
/// before purge may go on, and given when the retention is in place.
async fn change_retention(db: Arc<Db>) {
    let promise = &db.promise;
    for _ in 0..3 {
        match thread_rng().gen_range(0..4) {
            0 => {
                *promise.lock().unwrap() = Promise::default();
                db.purge.set_history_retention(HistoryRetention::None);
            }
            1 => {
                let n = thread_rng().gen_range(0..1000);
                {
                    let mut p = promise.lock().unwrap();
                    p.bytes = Some(p.bytes.map_or(n, |old| old.min(n)));
                }
                let policy = HistoryRetention::LogBytes(n);
                db.purge.set_history_retention(policy);
                let floor = db.floor();
                *promise.lock().unwrap() =
                    Promise { from: Some(floor), bytes: Some(n) };
            }
            2 => {
                let policy = HistoryRetention::UntilTrimmed;
                db.purge.set_history_retention(policy);
                let floor = db.floor();
                *promise.lock().unwrap() =
                    Promise { from: Some(floor), bytes: None };
            }
            _ => {
                let lsn = thread_rng().gen_range(db.floor()..=db.now());
                if let Some(from) = &mut promise.lock().unwrap().from {
                    *from = lsn.max(*from);
                }
                let mut rows = PurgeRows(db.clone());
                db.purge.trim_below_lsn(&mut rows, lsn).await.unwrap();
            }
        }
        db.floor();
    }
}

/// Views as of an LSN that the retention keeps can be opened, while it
/// changes and history is trimmed.
#[test]
fn views_meet_retention_and_trim() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            let mut tasks = spawn_writers(&db, DELETED);
            tasks.push(spawn(db.clone().purge()));
            tasks.push(spawn(change_retention(db.clone())));
            let mut reads = Vec::new();
            for _ in 0..3 {
                pause().await;
                let lsn = thread_rng().gen_range(db.floor()..=db.now());
                reads.extend(db.read_at(lsn).await);
            }
            for t in tasks {
                t.await.unwrap();
            }
            db.check_reads(&reads);
        })
    });
}

/// Checks that purge reads the logs by transaction number.
struct PurgeInOrder(PurgeRows, u64);

impl RowPurge for PurgeInOrder {
    async fn purge(
        &mut self,
        rec: &PurgeRec,
        view: &ReadView,
    ) -> Result<(), DbErr> {
        assert!(self.1 < rec.trx_no, "{WRONG_ORDER}");
        self.1 = rec.trx_no;
        self.0.purge(rec, view).await
    }
}

/// Purge takes the logs of all rollback segments in the order of their
/// numbers, and overlooks none that comes while it is looking.
#[test]
fn purge_meets_commits() {
    check_n(SCHEDULES, || {
        block_on(async {
            let db = Db::new().await;
            let mut writers = Vec::new();
            for row in 0..ROWS {
                db.write(row, 1..=DELETED - 1).await;
                let db = db.clone();
                writers.push(spawn(async move {
                    db.write(row, DELETED..=DELETED).await;
                    // The row comes back and is deleted once more.
                    db.write(row, DELETED - 1..=DELETED).await;
                }));
            }
            let mut rows = PurgeInOrder(PurgeRows(db.clone()), 0);
            while writers.iter().any(|w| !w.is_finished()) {
                db.purge.run_batch(&mut rows).await.unwrap();
                yield_now().await;
            }
            db.purge.run_until_idle(&mut rows).await.unwrap();
            for &id in db.sys.rseg_ids() {
                let hint = db.sys.rseg_hint(id).unwrap();
                assert_eq!(hint.oldest(), None, "{OVERLOOKED}");
            }
            assert!(db.rows.lock().await.is_empty(), "{OVERLOOKED}");
            assert_eq!(db.sys.history_len(), 0, "{OVERLOOKED}");
        })
    });
}

/// Remembers the keys of the records that purge got, with the numbers of the
/// transactions.
#[derive(Default)]
struct Got(Vec<(u64, u8)>);

impl RowPurge for Got {
    async fn purge(
        &mut self,
        rec: &PurgeRec,
        _: &ReadView,
    ) -> Result<(), DbErr> {
        let undo = trx_undo_rec_parse(&rec.rec, 1)?;
        self.0.push((rec.trx_no, undo.row_ref[0].data.unwrap()[0]));
        Ok(())
    }
}

/// Transactions write their undo logs one after the other into the same
/// cached segments, while purge stands on the last record of the log before.
/// It gets every record once, with the right number.
#[test]
fn purge_gets_each_record_once() {
    check_n(SCHEDULES / 5, || {
        block_on(async {
            let db = Db::new().await;
            let deleted = Arc::new(StdMutex::new(Vec::new()));
            let mut writers = Vec::new();
            for id in 0..2 {
                let (db, deleted) = (db.clone(), deleted.clone());
                writers.push(spawn(async move {
                    for i in 0..4 {
                        let level = IsolationLevel::RepeatableRead;
                        let trx = db.sys.trx_begin(level).await.unwrap();
                        let key = 40 * id + 10 * i;
                        let keys = key..=key + thread_rng().gen_range(0..2);
                        for key in keys.clone() {
                            let row = insert(&trx, &[key], &[0]).await;
                            modify(&trx, &row, None).await;
                        }
                        trx.commit().await.unwrap();
                        let no = trx.no();
                        let recs = keys.map(|key| (no, key));
                        deleted.lock().unwrap().extend(recs);
                    }
                }));
            }
            let mut got = Got::default();
            while writers.iter().any(|w| !w.is_finished()) {
                db.purge.run_batch(&mut got).await.unwrap();
                yield_now().await;
            }
            db.purge.run_until_idle(&mut got).await.unwrap();
            let mut deleted = deleted.lock().unwrap().clone();
            deleted.sort_unstable();
            assert_eq!(got.0, deleted, "{WRONG_RECORDS}");
        })
    });
}

/// A segment has two undo pages, both with a log that purge has not read. While
/// purge goes from the first to the second one, a transaction commits that has
/// its log on the second page, and the newest log before it is on the first.
#[test]
fn purge_meets_a_commit_on_the_same_pages() {
    check_n(SCHEDULES / 5, || {
        block_on(async {
            let sys = trx_sys().await;
            let begin = async |key: u8| {
                let level = IsolationLevel::RepeatableRead;
                let trx = sys.trx_begin(level).await.unwrap();
                let row = insert(&trx, &[key], &[0]).await;
                modify(&trx, &row, None).await;
                let logs = trx.undo_logs();
                let page_no = logs.update_undo.as_ref().unwrap().hdr_page_no;
                drop(logs);
                (trx, page_no)
            };
            // The transactions take turns with two segments.
            let (first, page_1) = begin(0).await;
            let (other_1, _) = begin(1).await;
            let (second, page_2) = begin(2).await;
            for trx in [&first, &other_1, &second] {
                trx.commit().await.unwrap();
            }
            let (other_2, _) = begin(3).await;
            let (last, page_of_last) = begin(4).await;
            let (other_3, _) = begin(5).await;
            let (newest, page_of_newest) = begin(6).await;
            assert_eq!((page_of_newest, page_of_last), (page_1, page_2));
            for trx in [&other_2, &other_3, &newest] {
                trx.commit().await.unwrap();
            }
            let purge = TrxPurge::new(&sys);
            let task = {
                let purge = purge.clone();
                spawn(async move {
                    let mut got = Got::default();
                    purge.run_batch(&mut got).await.unwrap();
                    got
                })
            };
            last.commit().await.unwrap();
            let mut got = task.await.unwrap();
            purge.run_until_idle(&mut got).await.unwrap();
            let keys: Vec<u8> = got.0.iter().map(|(_, key)| *key).collect();
            assert_eq!(keys, [0, 1, 2, 3, 5, 6, 4], "{WRONG_RECORDS}");
        })
    });
}

/// Reads an older version without a view of its own, as the search for an
/// implicit lock does, while the writer commits, purge frees the undo log and
/// another transaction uses its page.
#[test]
fn undo_reads_meet_purge() {
    check_n(SCHEDULES, || {
        block_on(async {
            let sys = trx_sys().await;
            // So large that each update has an undo page of its own, which
            // purge frees.
            let val = |v: u8| vec![v; UNIV_PAGE_SIZE * 4 / 5];
            let level = IsolationLevel::RepeatableRead;
            let mut rows = Vec::new();
            for key in 0..=1 {
                let trx = sys.trx_begin(level).await.unwrap();
                rows.push(insert(&trx, &[key], &val(key)).await);
                trx.commit().await.unwrap();
            }
            let writer = sys.trx_begin(level).await.unwrap();
            let rec = modify(&writer, &rows[0], Some(&[9])).await;
            let sys2 = sys.clone();
            let reader = spawn(async move {
                loop {
                    match prev_version_build(&sys2, &mut Rows, &rec) {
                        Ok(v) => return Ok(v),
                        Err(Stop::Failed(e)) => return Err(e),
                        Err(stop) => {
                            sys2.io().wait_for(stop).await.unwrap();
                        }
                    }
                }
            });
            writer.commit().await.unwrap();
            let purge = TrxPurge::new(&sys);
            purge.run_until_idle(&mut NoRows).await.unwrap();
            // The second one has the same rollback segment as the writer.
            for _ in 0..2 {
                let trx = sys.trx_begin(level).await.unwrap();
                modify(&trx, &rows[1], Some(&[9])).await;
                trx.commit().await.unwrap();
            }
            match reader.await.unwrap() {
                Ok(prev) => assert_eq!(prev.unwrap().val, val(0), "{REUSED}"),
                Err(e) => assert_eq!(e, DbErr::MissingHistory, "{REUSED}"),
            }
        })
    });
}

/// The cut frees undo segments while transactions create new ones in the same
/// rollback segments. Both need the header page of the space and that of the
/// rollback segment, and take them in different orders.
#[test]
fn the_cut_meets_new_undo_segments() {
    check_n(SCHEDULES / 5, || {
        block_on(async {
            let sys = trx_sys().await;
            // So large that each update has an undo segment of its own.
            let val = vec![1; UNIV_PAGE_SIZE * 4 / 5];
            let level = IsolationLevel::RepeatableRead;
            let mut rows = Vec::new();
            for key in 0..6 {
                let trx = sys.trx_begin(level).await.unwrap();
                rows.push(insert(&trx, &[key], &val).await);
                trx.commit().await.unwrap();
            }
            let update = async |sys: &TrxSys, row: &Row| {
                let trx = sys.trx_begin(level).await.unwrap();
                modify(&trx, row, Some(&[9])).await;
                trx.commit().await.unwrap();
            };
            // Two in each rollback segment, which are freed together.
            for row in &rows[..4] {
                update(&sys, row).await;
            }
            let purge = TrxPurge::new(&sys);
            let task = {
                let purge = purge.clone();
                spawn(async move { purge.run_until_idle(&mut NoRows).await })
            };
            for row in &rows[4..] {
                update(&sys, row).await;
            }
            task.await.unwrap().unwrap();
            purge.run_until_idle(&mut NoRows).await.unwrap();
            assert_eq!(sys.history_len(), 0);
        })
    });
}

/// There is nothing to purge in the table.
struct NoRows;

impl RowPurge for NoRows {
    async fn purge(
        &mut self,
        _: &PurgeRec,
        _: &ReadView,
    ) -> Result<(), DbErr> {
        Ok(())
    }
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// A view as of an LSN doesn't wait for the commits in progress.
pub(super) const NO_WAIT: &str = "no_wait";
/// Purge copies the oldest view, as 1.0.6 does.
pub(super) const OLDEST_VIEW: &str = "oldest_view";
/// The history floor is moved after the purge view was published.
pub(super) const LATE_FLOOR: &str = "late_floor";
/// The end of a transaction isn't counted, so old views are reused.
pub(super) const END_NOT_COUNTED: &str = "end_not_counted";
/// The last view of a slot is compared, and copied when the mutex of the slot
/// was free in between.
pub(super) const COMPARED_TOO_EARLY: &str = "compared_too_early";
/// Purge doesn't look into the first slot, which is that of the main task.
pub(super) const SLOT_SKIPPED: &str = "slot_skipped";
/// A view doesn't learn the id that its transaction gets later.
pub(crate) const OWN_CHANGES_HIDDEN: &str = "own_changes_hidden";
/// The end of a transaction is counted after others can see it.
pub(crate) const COUNTED_LATE: &str = "counted_late";
/// A transaction leaves the list after it has released its rollback segment.
pub(crate) const LEFT_LATE: &str = "left_late";
/// A transaction leaves the list before its log is in the history.
pub(crate) const LEFT_EARLY: &str = "left_early";
/// A transaction gets its id, and only then its place in the list.
pub(crate) const LISTED_LATE: &str = "listed_late";
/// The view that a slot keeps for copies lacks the id of the transaction that
/// has opened it.
pub(super) const CREATOR_COPIED: &str = "creator_copied";
/// Purge looks into the slots before it has the trx system mutex.
pub(super) const SLOTS_FIRST: &str = "slots_first";
/// Purge notes that it has read all after it has released the page of the last
/// log.
pub(crate) const LATE_HINT: &str = "late_hint";
/// The number of the oldest log comes before its place.
pub(crate) const LATE_PLACE: &str = "late_place";
/// A commit counts its log in the history after others can see it.
pub(crate) const LOG_COUNTED_LATE: &str = "log_counted_late";
/// A transaction closes its read view before it releases its locks.
pub(crate) const VIEW_CLOSED_EARLY: &str = "view_closed_early";
/// A transaction can start again before its read view is closed.
pub(crate) const VIEW_CLOSED_LATE: &str = "view_closed_late";
/// Purge chooses the next log without a look at its view, as 1.0.6 does.
pub(crate) const NO_LIMIT: &str = "no_limit";
/// Purge looks for the oldest log of each segment before it opens its view.
pub(crate) const EARLY_HEAP: &str = "early_heap";
/// A step of purge that has to wait for the next log passes one more log when it
/// is repeated.
pub(crate) const PASSED_TWICE: &str = "passed_twice";
/// The end of a log is that of the page, although another log follows there.
pub(crate) const END_OF_PAGE: &str = "end_of_page";
/// A step of the cut that has to wait keeps the header page of the space.
pub(crate) const SPACE_KEPT: &str = "space_kept";

/// `read_view_oldest_copy_or_open_new`.
pub(super) fn oldest_view(
    st: &TrxSysState,
    open: &[Arc<ReadView>],
) -> ReadView {
    // The test opens all its views in one slot.
    let Some(oldest) = open.first() else {
        return ReadView::open_now(st, 0, ReadViewType::Normal, 0);
    };
    let mut v = ReadView { creator_trx_id: 0, ..(**oldest).clone() };
    if oldest.creator_trx_id != 0 {
        v.trx_ids.push(oldest.creator_trx_id);
    }
    v.normalize()
}

/// Time for others to come in between.
pub(crate) fn let_others_run(n: usize) {
    for _ in 0..n {
        shuttle::thread::yield_now();
    }
}

/// Latches the header page of `space` for good, if it is free once `m` has
/// released its pages.
pub(crate) fn keep_space(io: &PageEnv, m: &mut EnvMtr<'_>, space: SpaceId) {
    m.release_since(0);
    let mut other = block_on(io.mtr()).unwrap();
    if fsp_lock_space(&mut other, space).is_ok() {
        std::mem::forget(other);
    }
}

pub(super) fn purge_view_open_in_two_steps(sys: &TrxSys) -> Arc<ReadView> {
    let v = {
        let st = sys.state();
        Arc::new(ReadView::for_purge(&st, &sys.shared.views.all()))
    };
    sys.state().purge_view = Some(v.clone());
    let_others_run(20);
    sys.state().advance_history_floor(&v);
    v
}

#[test]
fn planted_no_wait_is_found() {
    let test = concat!(module_path!(), "::views_meet_commits");
    assert_bug_is_found(test, NO_WAIT, WRONG_VERSION);
}

#[test]
fn planted_oldest_view_is_found() {
    let test = concat!(module_path!(), "::older_views_meet_purge");
    assert_bug_is_found(test, OLDEST_VIEW, LOST);
}

#[test]
fn planted_end_not_counted_is_found() {
    let test = concat!(module_path!(), "::copied_views_meet_purge");
    assert_bug_shows(test, END_NOT_COUNTED, &[WRONG_VERSION, LOST]);
}

#[test]
fn planted_compared_too_early_is_found() {
    let test = concat!(module_path!(), "::a_copied_view_meets_one_commit");
    assert_bug_is_found(test, COMPARED_TOO_EARLY, LOST);
}

#[test]
fn planted_slot_skipped_is_found() {
    let test = concat!(module_path!(), "::a_copied_view_meets_one_commit");
    assert_bug_is_found(test, SLOT_SKIPPED, LOST);
}

#[test]
fn planted_own_changes_hidden_is_found() {
    let test = concat!(module_path!(), "::late_ids_meet_purge");
    assert_bug_is_found(test, OWN_CHANGES_HIDDEN, OWN_HIDDEN);
}

#[test]
fn planted_late_floor_is_found() {
    let test = concat!(module_path!(), "::views_meet_purge");
    assert_bug_is_found(test, LATE_FLOOR, LOST);
}

#[test]
fn planted_late_hint_is_found() {
    let test = concat!(module_path!(), "::purge_meets_commits");
    assert_bug_is_found(test, LATE_HINT, OVERLOOKED);
}

#[test]
fn planted_late_place_is_found() {
    let test = concat!(module_path!(), "::purge_gets_each_record_once");
    let shows = [WRONG_RECORDS, "Corruption"];
    assert_bug_shows(test, LATE_PLACE, &shows);
}

#[test]
fn planted_log_counted_late_is_found() {
    let test = concat!(module_path!(), "::purge_meets_commits");
    assert_bug_is_found(test, LOG_COUNTED_LATE, "Corruption");
}

#[test]
fn planted_view_closed_early_is_found() {
    end_test_finds(VIEW_CLOSED_EARLY);
}

#[test]
fn planted_view_closed_late_is_found() {
    end_test_finds(VIEW_CLOSED_LATE);
}

#[test]
fn planted_early_release_of_the_locks_is_found() {
    end_test_finds(UNLOCKED_EARLY);
}

fn end_test_finds(bug: &str) {
    let test =
        concat!(module_path!(), "::the_end_of_a_transaction_is_seen_in_order");
    assert_bug_is_found(test, bug, WRONG_END);
}

#[test]
fn planted_no_limit_is_found() {
    let test = concat!(module_path!(), "::purge_meets_commits");
    // Or the heap names a log that purge has already passed.
    let shows = [WRONG_ORDER, OVERLOOKED, "Corruption"];
    assert_bug_shows(test, NO_LIMIT, &shows);
}

#[test]
fn planted_early_heap_is_found() {
    let test = concat!(module_path!(), "::purge_meets_commits");
    assert_bug_shows(test, EARLY_HEAP, &[WRONG_ORDER, OVERLOOKED]);
}

#[test]
fn planted_passed_twice_is_found() {
    let test =
        concat!(module_path!(), "::purge_meets_a_commit_on_the_same_pages");
    let shows = [WRONG_RECORDS, "Corruption"];
    assert_bug_shows(test, PASSED_TWICE, &shows);
}

#[test]
fn planted_end_of_page_is_found() {
    let test = concat!(module_path!(), "::purge_gets_each_record_once");
    let shows = [WRONG_RECORDS, "Corruption"];
    assert_bug_shows(test, END_OF_PAGE, &shows);
}

#[test]
fn planted_space_kept_is_found() {
    let test = concat!(module_path!(), "::the_cut_meets_new_undo_segments");
    assert_bug_is_found(test, SPACE_KEPT, "a wait with latches");
}

#[test]
fn planted_counted_late_is_found() {
    let test = concat!(module_path!(), "::copied_views_meet_purge");
    assert_bug_shows(test, COUNTED_LATE, &[WRONG_VERSION, LOST]);
}

#[test]
fn planted_left_late_is_found() {
    let test = concat!(module_path!(), "::views_meet_commits");
    assert_bug_is_found(test, LEFT_LATE, WRONG_VERSION);
}

#[test]
fn planted_left_early_is_found() {
    let test = concat!(module_path!(), "::purge_meets_commits");
    assert_bug_shows(test, LEFT_EARLY, &[WRONG_ORDER, OVERLOOKED]);
}

#[test]
fn planted_listed_late_is_found() {
    let test = concat!(module_path!(), "::copied_views_meet_purge");
    assert_bug_shows(test, LISTED_LATE, &[WRONG_VERSION, LOST]);
}

#[test]
fn planted_creator_copied_is_found() {
    let test =
        concat!(module_path!(), "::a_copied_view_meets_its_first_creator");
    assert_bug_is_found(test, CREATOR_COPIED, WRONG_VERSION);
}

#[test]
fn planted_slots_first_is_found() {
    let test = concat!(module_path!(), "::copied_views_meet_purge");
    assert_bug_shows(test, SLOTS_FIRST, &[WRONG_VERSION, LOST]);
}
