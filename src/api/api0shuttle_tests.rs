//! Shuttle tests of DDL: tables are dropped, truncated, renamed and get or
//! lose an index, while purge works on them and others open them. How to run
//! them and replay a failure: book/reference/contributing/testing.md.
//!
//! The calls of the API, the dictionary, the transactions and purge are the
//! real ones, on a real buffer pool that only counts LSNs. All tables are in
//! the system tablespace, so that a freed page soon belongs to another table.
//! There are no background tasks: the tests run purge and the drop of queued
//! tables themselves. No lock wait has a timeout, so a transaction that nobody
//! wakes up shows up as a deadlock.

use std::{
    future::poll_fn,
    path::Path,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::Poll,
};

use parking_lot::Mutex;
use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::task::{JoinHandle, spawn};

use super::{
    api0eng::{EngineInner, srv_startup},
    api0meet_tests::{
        Row, begin, cascade, create, delete, insert, row_of, rows, schema,
        update,
    },
    *,
};
use crate::{
    buf::pool::{BufferPool, GetMode, LatchMode},
    fil::fil0types::{FilHeader, FilPageType},
    fsp::{fsp0io::FspIo, fsp0sys::create_system_tablespace},
    fut::fut0fut::waiting,
    ibuf::ibuf0shuttle_tests::in_a_run_of_its_own,
    innodb::innodb0types::{Lsn, PageId},
    lock::lock0lock::LockSys,
    log::{log0group::LogGroupGeometry, log0log::Log},
    mtr::{mtr0env::PageEnv, mtr0mtr::set_redo_verify},
    page::page0types::PageWrite,
    row::row0test::scan,
    srv::Srv,
    tests::{
        test0shuttle::{assert_bug_is_found, assert_bug_shows, check_n},
        test0shuttle_disk::{ShuttleDisk, disk_env, memory_env, pause},
    },
    trx::trx0sys::trx_sys_create_rsegs,
    ut::ut0sync::{AtomicBool, Ordering, select, yield_now},
};

const SCHEDULES: usize = 50;

/// Pages of the system tablespace.
const PAGES: u32 = 1_024;

/// The table that the DDL works on.
const T: &str = "db/t";
/// Its other name.
const NEW_T: &str = "db/new";
/// The table that gets the freed pages.
const U: &str = "db/u";
/// The parent of [`T`], if there is a foreign key.
const P: &str = "db/p";

/// The length of most values. Few rows fit on a page.
const LEN: usize = 3_000;
/// This one needs two pages of its own.
const LARGE: usize = 20_000;

const WRONG_ROWS: &str = "a table has the wrong rows";
const WRONG_ERROR: &str = "a read as of a past LSN has the wrong error";
const NOT_PURGED: &str = "an old version isn't purged";
const TREE_FREED: &str = "a tree was freed although somebody may use it";
const TREES_LEFT: &str = "the trees of a truncated table are never freed";
const NOT_UNDONE: &str = "a DDL was not undone, or not done";
pub(crate) const FORGOTTEN: &str = "an index is gone during purge";
const NOT_WAITED: &str = "a shutdown has not waited for an operation";
const WRONG_ENTRIES: &str = "an index has the wrong entries";

/// Purge has the table, but not the dictionary latch.
pub(crate) const PURGE_WITHOUT_LATCH: &str = "purge_without_latch";
/// Purge uses the table that it has found before it waited for the latch.
pub(crate) const PURGE_KEEPS_TABLE: &str = "purge_keeps_table";
/// Somebody looks a table up, and counts his handle after he has given back the
/// dictionary mutex.
pub(crate) const COUNTED_LATE: &str = "counted_late";
/// Somebody opens a table that is in the cache as it is, although a DDL is
/// changing it.
pub(crate) const CHANGE_OVERLOOKED: &str = "change_overlooked";
/// Whoever finds that a DDL transaction has ended also forgets the next one
/// that has changed the table meanwhile.
pub(crate) const NEXT_DDL_FORGOTTEN: &str = "next_ddl_forgotten";
/// Purge finds a table that somebody is still loading.
pub(crate) const HALF_LOADED_FOUND: &str = "half_loaded_found";
/// A cursor stays on the old trees of a truncated table, and they are freed
/// although it has the table open.
pub(crate) const TRUNCATE_OVERLOOKED: &str = "truncate_overlooked";
/// A cursor that goes on after a TRUNCATE meets the next one, and keeps its
/// handle on the table between the two.
pub(crate) const HANDLE_KEPT: &str = "handle_kept";
/// Whoever waits for a table lock doesn't count as a user of the table, and the
/// lock system doesn't look for the wait either.
pub(crate) const WAIT_OVERLOOKED: &str = "wait_overlooked";
/// The statements of a transaction don't wait for each other.
pub(crate) const NO_TURNS: &str = "no_turns";
/// An insert without waiting looks whether its transaction goes on before it
/// has its turn.
pub(crate) const READY_BEFORE_TURN: &str = "ready_before_turn";
/// A change that has to wait between two indexes gives the turn of its
/// transaction back.
pub(crate) const HALF_WITHOUT_TURN: &str = "half_without_turn";
/// Whoever opens a table waits for the dictionary mutex although his own
/// transaction has got it.
pub(crate) const LATCH_OVERLOOKED: &str = "latch_overlooked";
/// The tree of a dropped index is freed while cursors on the table are open.
pub(crate) const CURSORS_OVERLOOKED: &str = "cursors_overlooked";
/// A dropped index leaves the cache while purge works on it.
pub(crate) const FORGOTTEN_WITHOUT_LATCH: &str = "forgotten_without_latch";
/// A DDL whose caller has dropped the call isn't undone.
pub(crate) const DROPPED_CALL_KEPT: &str = "dropped_call_kept";
/// Between the caller of an operation and the task that takes it over, no
/// shutdown would wait for it.
pub(crate) const COUNTED_BY_NOBODY: &str = "counted_by_nobody";
/// A shutdown looks at what has begun before it looks at what has ended.
pub(crate) const BEGUN_READ_FIRST: &str = "begun_read_first";
/// Others find a table that isn't committed yet.
pub(crate) const UNCOMMITTED_SHOWN: &str = "uncommitted_shown";
/// Whoever loads a table takes the dictionary latch after the mutex.
pub(crate) const LATCH_AFTER_MUTEX: &str = "latch_after_mutex";
/// A change that begins again takes its row for locked, although nobody has
/// made a lock.
pub(crate) const LOCK_REMEMBERED: &str = "lock_remembered";
/// Purge leaves the entries of a dropped index alone.
pub(crate) const DROPPED_NOT_PURGED: &str = "dropped_not_purged";

/// The rollback of a DDL is content with the shared dictionary latch of its
/// transaction.
pub(crate) const UNDONE_WITH_SHARED_LATCH: &str = "undone_with_shared_latch";

/// The pages of a new database.
type NewDb = Vec<(u32, Arc<[u8]>)>;

fn new_disk() -> ShuttleDisk {
    // There is no log on it.
    ShuttleDisk::new(LogGroupGeometry::new(2, 1 << 17), None, |_| ())
}

async fn engine(io: PageEnv) -> Engine {
    let config = Config::new();
    let mut startup = srv_startup(&config, 0).unwrap();
    startup.file_per_table = false;
    let stack = io.pool_stack().unwrap().clone();
    // Nothing is written to this log.
    let geometry = LogGroupGeometry::new(2, 1 << 17);
    let disk = new_disk().backend();
    let log = Log::create(&*disk, Path::new(""), geometry, 8192);
    let srv = Srv::over(startup, stack, log.await.unwrap()).await.unwrap();
    let config = Mutex::new(config).into();
    Engine { inner: Arc::new(EngineInner { config, srv: Some(srv) }) }
}

/// The rows of [`T`] in the beginning.
fn first_rows() -> Vec<Row> {
    (0..8).map(|i| (i, i, if i == 2 { LARGE } else { LEN })).collect()
}

/// The rows after the changes, whose old versions purge has to remove.
fn old_rows() -> Vec<Row> {
    let rows = first_rows().into_iter().filter(|r| r.0 % 2 == 1);
    rows.map(|(a, b, len)| (a, b + 100, len)).collect()
}

/// Creates the tables. [`T`] has old versions of all rows. With `parent`, a
/// foreign key says that `T.b` is in `P.a`, and deletes go on to [`T`].
async fn create_db(parent: bool) -> NewDb {
    set_redo_verify(false);
    let disk = new_disk();
    disk.format(0, PAGES, std::iter::empty());
    let lock_sys = LockSys::with_lock_wait_timeout(None);
    let io = disk_env(&disk, &[(0, PAGES)], 1_000, Some(lock_sys));
    let mut m = io.mtr().await.unwrap();
    waiting(&mut m, |io| create_system_tablespace(io, PAGES)).await.unwrap();
    m.commit().await.unwrap();
    trx_sys_create_rsegs(&io, 3).await.unwrap();
    let e = engine(io.clone()).await;
    e.srv().unwrap().create_foreign_tables().await.unwrap();
    for name in [T, U] {
        create(&e, name, false, 0).await;
    }
    if parent {
        create(&e, P, false, 0).await;
        cascade(&e, T).await;
    }
    let trx = begin(&e).await;
    for (a, b, len) in first_rows() {
        if parent {
            insert(&e, &trx, P, (b, b, 0)).await.unwrap();
            insert(&e, &trx, P, (b + 100, b, 0)).await.unwrap();
        }
        let row = (a, b, len);
        insert(&e, &trx, T, row).await.unwrap();
    }
    trx.commit().await.unwrap();
    let trx = begin(&e).await;
    for (a, b, _) in first_rows() {
        if a % 2 == 1 {
            update(&e, &trx, T, a, (a, b + 100)).await.unwrap();
        } else {
            delete(&e, &trx, T, a).await.unwrap();
        }
    }
    trx.commit().await.unwrap();
    let pool = &io.pool_stack().unwrap().pool;
    pool.flush_all().await.unwrap();
    pool.wait_io_idle().await;
    disk.new_image(0)
}

fn new_db(parent: bool) -> &'static NewDb {
    static DBS: [OnceLock<&NewDb>; 2] = [const { OnceLock::new() }; 2];
    DBS[usize::from(parent)]
        .get_or_init(|| in_a_run_of_its_own(move || create_db(parent)))
}

/// A new engine on a disk with `db`. It has not loaded any table, and the pool
/// has room for few pages.
async fn start_small(db: &NewDb) -> Engine {
    set_redo_verify(false);
    let disk = new_disk();
    disk.format(0, PAGES, db.iter().cloned());
    let lock_sys = LockSys::with_lock_wait_timeout(None);
    engine(disk_env(&disk, &[(0, PAGES)], 24, Some(lock_sys))).await
}

async fn start(db: &NewDb) -> Engine {
    set_redo_verify(false);
    let lock_sys = LockSys::with_lock_wait_timeout(None);
    let io = memory_env(&[(0, PAGES)], 400, None, Some(lock_sys));
    let mut m = io.mtr().await.unwrap();
    for (no, bytes) in db {
        m.page_create(0, *no).unwrap().write_bytes(0, bytes);
        m.commit().await.unwrap();
    }
    drop(m);
    engine(io).await
}

/// Runs `test` on a new engine under many schedules.
fn check<F: Future<Output = ()>>(
    test: impl Fn(Engine) -> F + Copy + Send + Sync + 'static,
) {
    check_on(new_db(false), test);
}

fn check_on<F: Future<Output = ()>>(
    db: &'static NewDb,
    test: impl Fn(Engine) -> F + Copy + Send + Sync + 'static,
) {
    check_n(SCHEDULES, move || {
        block_on(async { test(start(db).await).await })
    });
}

async fn finish(tasks: Vec<JoinHandle<()>>) {
    for t in tasks {
        t.await.unwrap();
    }
}

async fn purge(e: Engine) {
    let srv = e.srv().unwrap();
    let mut purger = srv.row_env().purger();
    while srv.purge.run_batch(&mut purger).await.unwrap() > 0 {}
}

// -------------------------------------------------------------------
// Purge meets DDL.
// -------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ddl {
    Drop,
    Truncate,
    Rename,
    CreateIndex,
    DropIndex,
}

const DDLS: [Ddl; 5] =
    [Ddl::Drop, Ddl::Truncate, Ddl::Rename, Ddl::CreateIndex, Ddl::DropIndex];

async fn index_id(e: &Engine, index: &str) -> IndexId {
    e.index_get_id(T, index).await.unwrap()
}

async fn run_ddl(e: &Engine, ddl: Ddl) {
    try_ddl(e, ddl).await.unwrap();
}

async fn try_ddl(e: &Engine, ddl: Ddl) -> Result<()> {
    if ddl == Ddl::Truncate {
        return e.table_truncate(T).await.map(drop);
    }
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    match ddl {
        Ddl::Drop => trx.table_drop(T).await?,
        Ddl::Truncate => unreachable!(),
        Ddl::Rename => trx.table_rename(T, NEW_T).await?,
        Ddl::CreateIndex => {
            let mut index = trx.index_schema_create("new", T).await.unwrap();
            index.add_col("b", 0).unwrap();
            trx.index_create(&index).await?;
        }
        Ddl::DropIndex => {
            trx.index_drop(index_id(e, "by_b").await).await?;
        }
    }
    trx.commit().await
}

/// The table after `ddl`.
async fn check_table(e: &Engine, ddl: Ddl) {
    match ddl {
        Ddl::Drop => {
            let r = e.table_get_id(T).await;
            assert_eq!(r.unwrap_err(), DbErr::TableNotFound);
        }
        Ddl::Truncate => assert_eq!(rows(e, T).await, [], "{WRONG_ROWS}"),
        _ => {
            let name = if ddl == Ddl::Rename { NEW_T } else { T };
            assert_eq!(rows(e, name).await, old_rows(), "{WRONG_ROWS}");
        }
    }
}

/// Fills [`U`] with rows, on the pages that are free now.
async fn fill_u(e: &Engine) -> Vec<Row> {
    let rows: Vec<Row> =
        (0..7).map(|i| (i, i, if i == 3 { LARGE } else { LEN })).collect();
    let trx = begin(e).await;
    for &row in &rows {
        insert(e, &trx, U, row).await.unwrap();
    }
    trx.commit().await.unwrap();
    rows
}

/// Purge works on the old versions of the table, while it is dropped,
/// truncated or altered (transactions T-P16). Another table gets the pages
/// that become free.
#[test]
fn purge_meets_ddl() {
    check(async |e| {
        let ddl = DDLS[thread_rng().gen_range(0..DDLS.len())];
        let task = spawn(purge(e.clone()));
        pause(3_000).await;
        run_ddl(&e, ddl).await;
        let in_u = fill_u(&e).await;
        task.await.unwrap();
        purge(e.clone()).await;
        check_table(&e, ddl).await;
        assert_eq!(rows(&e, U).await, in_u, "{WRONG_ROWS}");
    });
}

/// Somebody loads the table while purge looks for it. Purge waits for the end,
/// or loads it itself, and leaves no old version behind.
#[test]
fn purge_meets_a_load() {
    check(async |e| {
        let srv = e.srv().unwrap();
        let id = e.table_get_id(T).await.unwrap().0;
        srv.dict.table_remove_from_cache(id).unwrap();
        let task = spawn(purge(e.clone()));
        drop(e.open_table(T, None).await.unwrap());
        task.await.unwrap();
        let table = srv.row_table(id).unwrap();
        let mut io = srv.io.mtr().await.unwrap();
        for index in &table.indexes {
            let recs = scan(&mut io, index).await;
            assert!(recs.iter().all(|r| !r.is_deleted()), "{NOT_PURGED}");
        }
        drop(io);
        assert_eq!(rows(&e, T).await, old_rows(), "{WRONG_ROWS}");
    });
}

// -------------------------------------------------------------------
// Somebody opens a table meanwhile.
// -------------------------------------------------------------------

/// The table to open.
#[derive(Clone, Copy, Debug)]
enum Key {
    Name(&'static str),
    Id(TableId),
}

/// Opens the table and reads its rows. While it is open, its trees stay.
/// `None` if it isn't there.
async fn open_and_read(e: &Engine, key: Key) -> Option<Vec<Row>> {
    let trx = begin(e).await;
    let rows = {
        let c = match key {
            Key::Name(name) => e.open_table(name, Some(&trx)).await,
            Key::Id(id) => e.open_table_using_id(id, Some(&trx)).await,
        };
        match c {
            Ok(mut c) => {
                pause(1_000).await;
                let rows = read(&mut c).await;
                let id = c.live.as_ref().unwrap().rt.clust().dict.id;
                assert!(is_there(e, id).await, "{TREE_FREED}");
                Some(rows.expect(WRONG_ROWS))
            }
            Err(e) => {
                assert_eq!(e, DbErr::TableNotFound);
                None
            }
        }
    };
    trx.commit().await.unwrap();
    rows
}

async fn read(c: &mut Cursor<'_>) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    let mut t = c.clust_read_tuple_create();
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut t).await?;
        rows.push(row_of(&t));
        r = c.next().await;
    }
    match r.unwrap_err() {
        e if e == DbErr::EndOfIndex => Ok(rows),
        e => Err(e),
    }
}

/// Opens the table a few times, while `ddl` runs.
async fn opens(e: Engine, id: TableId, ddl: Ddl) {
    for _ in 0..3 {
        pause(1_500).await;
        let keys = [Key::Name(T), Key::Name(NEW_T), Key::Id(id)];
        let key = keys[thread_rng().gen_range(0..3)];
        if let Some(rows) = open_and_read(&e, key).await {
            assert_eq!(rows, old_rows(), "{WRONG_ROWS}: {ddl:?} {key:?}");
        }
    }
}

/// The background task that frees the trees of dropped tables.
async fn drop_queued(e: Engine) {
    for _ in 0..4 {
        pause(1_000).await;
        e.srv().unwrap().free_dropped_indexes(true).await.unwrap();
    }
}

/// Nobody has a table open: all of the dropped ones go.
async fn all_dropped(e: &Engine) {
    let srv = e.srv().unwrap();
    srv.free_dropped_indexes(true).await.unwrap();
    assert!(!srv.dict.has_dropped_indexes());
}

async fn check_opened(e: &Engine, ddl: Ddl) {
    all_dropped(e).await;
    let in_u = fill_u(e).await;
    check_table(e, ddl).await;
    assert_eq!(rows(e, U).await, in_u, "{WRONG_ROWS}");
}

/// Others open the table while it is dropped or renamed. They don't find it,
/// or it stays there until they have closed it (tables A15).
#[test]
fn opens_meet_ddl() {
    check(async |e| {
        let id = e.table_get_id(T).await.unwrap();
        let ddls = [Ddl::Drop, Ddl::Drop, Ddl::Rename];
        let ddl = ddls[thread_rng().gen_range(0..3)];
        let mut tasks = vec![spawn(drop_queued(e.clone()))];
        for _ in 0..2 {
            tasks.push(spawn(opens(e.clone(), id, ddl)));
        }
        pause(3_000).await;
        run_ddl(&e, ddl).await;
        finish(tasks).await;
        check_opened(&e, ddl).await;
    });
}

/// The table was in use when it was dropped. Others can't open it again, while
/// the background task looks whether it can free its trees (tables B-6).
#[test]
fn opens_meet_the_drop_of_a_queued_table() {
    check(async |e| {
        let id = e.table_get_id(T).await.unwrap();
        let c = e.open_table(T, None).await.unwrap();
        run_ddl(&e, Ddl::Drop).await;
        drop(c);
        let mut tasks = vec![spawn(drop_queued(e.clone()))];
        for _ in 0..2 {
            tasks.push(spawn(opens(e.clone(), id, Ddl::Drop)));
        }
        finish(tasks).await;
        check_opened(&e, Ddl::Drop).await;
    });
}

/// Reads the table a few times, while it is truncated. A cursor on the table
/// with the id `old` finds all rows or gives an error, unless it has gone on
/// with the new table, which is empty.
async fn read_during_truncate(e: Engine, old: TableId) {
    for _ in 0..3 {
        pause(1_500).await;
        let trx = begin(&e).await;
        {
            let mut c = e.open_table(T, Some(&trx)).await.unwrap();
            let is_old = c.table_id() == old;
            pause(1_000).await;
            match read(&mut c).await {
                Ok(rows) if c.table_id() == old => {
                    assert_eq!(rows, old_rows(), "{WRONG_ROWS}")
                }
                Err(e) if is_old => {
                    let known = [DbErr::TableNotFound, DbErr::RecordNotFound];
                    assert!(known.contains(&e.code()), "{WRONG_ROWS}: {e:?}");
                }
                r => assert_eq!(r.unwrap(), [], "{WRONG_ROWS}"),
            }
        }
        trx.commit().await.unwrap();
    }
}

/// Others open and read the table while it is truncated, and another table
/// gets its pages. Whoever has opened it before sees all rows or none, or gets
/// an error (transactions T-R14).
#[test]
fn reads_meet_a_truncate() {
    check(async |e| {
        let id = e.table_get_id(T).await.unwrap();
        let mut tasks = Vec::new();
        for _ in 0..2 {
            tasks.push(spawn(read_during_truncate(e.clone(), id)));
        }
        pause(3_000).await;
        let u = e.clone();
        let filled = spawn(async move { fill_u(&u).await });
        run_ddl(&e, Ddl::Truncate).await;
        let in_u = filled.await.unwrap();
        finish(tasks).await;
        check_table(&e, Ddl::Truncate).await;
        assert_eq!(rows(&e, U).await, in_u, "{WRONG_ROWS}");
    });
}

/// Cursors that were opened before a TRUNCATE go on while there is another one.
/// Some have already found the table when it is taken out of the cache. In the
/// end all old trees are freed.
#[test]
fn cursors_meet_two_truncates() {
    check(async |e| {
        let mut cursors = Vec::new();
        for _ in 0..60 {
            cursors.push(e.open_table(T, None).await.unwrap());
        }
        run_ddl(&e, Ddl::Truncate).await;
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let cursors = cursors.split_off(cursors.len().saturating_sub(30));
            let e = e.clone();
            tasks.push(spawn(async move {
                let trx = begin(&e).await;
                for mut c in cursors {
                    pause(100).await;
                    c.attach_trx(&trx).unwrap();
                    let mut row = c.clust_read_tuple_create();
                    let r = c.read_row(&mut row).await;
                    let r = r.unwrap_err();
                    let known = [DbErr::TableNotFound, DbErr::RecordNotFound];
                    assert!(known.contains(&r.code()), "{r:?}");
                }
                trx.commit().await.unwrap();
            }));
        }
        run_ddl(&e, Ddl::Truncate).await;
        finish(tasks).await;
        check_table(&e, Ddl::Truncate).await;
        let srv = e.srv().unwrap();
        srv.free_dropped_indexes(true).await.unwrap();
        assert!(!srv.dict.has_dropped_indexes(), "{TREES_LEFT}");
    });
}

/// Reads the table as of `lsn` through `by_b` a few times, while it is
/// truncated. All rows of then, or the error that they are gone.
async fn read_past_during_truncate(e: Engine, lsn: Lsn) {
    for _ in 0..3 {
        pause(1_500).await;
        let past = e.trx_begin_at_lsn(lsn).await.unwrap();
        {
            let c = e.open_table(T, Some(&past)).await.unwrap();
            pause(500).await;
            let mut c = c.open_index_using_name("by_b").await.unwrap();
            c.set_cluster_access();
            pause(500).await;
            match read(&mut c).await {
                Ok(rows) => assert_eq!(rows, old_rows(), "{WRONG_ROWS}"),
                Err(e) => {
                    assert_eq!(e, DbErr::MissingHistory, "{WRONG_ERROR}")
                }
            }
        }
        past.commit().await.unwrap();
    }
}

/// The same for readers of a past LSN, who use a secondary index. The tree of
/// the clustered index is freed before that one (tables A19).
#[test]
fn past_reads_meet_a_truncate() {
    check(async |e| {
        e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
        let lsn = e.current_lsn().unwrap();
        let mut tasks = Vec::new();
        for _ in 0..2 {
            tasks.push(spawn(read_past_during_truncate(e.clone(), lsn)));
        }
        pause(3_000).await;
        let u = e.clone();
        let filled = spawn(async move { fill_u(&u).await });
        run_ddl(&e, Ddl::Truncate).await;
        // Whoever opens the table now finds the new one.
        let past = e.trx_begin_at_lsn(lsn).await.unwrap();
        let r = read(&mut e.open_table(T, Some(&past)).await.unwrap()).await;
        assert_eq!(r.unwrap_err(), DbErr::MissingHistory, "{WRONG_ERROR}");
        past.commit().await.unwrap();
        let in_u = filled.await.unwrap();
        finish(tasks).await;
        check_table(&e, Ddl::Truncate).await;
        assert_eq!(rows(&e, U).await, in_u, "{WRONG_ROWS}");
    });
}

// -------------------------------------------------------------------
// Others use the table without having it open.
// -------------------------------------------------------------------

/// Whether `r` is an error that a statement may get during DDL.
fn is_refused(r: Result<()>) -> bool {
    let Err(e) = r else { return false };
    let known = [
        DbErr::TableNotFound,
        DbErr::RecordNotFound,
        DbErr::NoReferencedRow,
        DbErr::Deadlock,
    ];
    assert!(known.contains(&e.code()), "{e:?}");
    true
}

/// Changes a row in a transaction that keeps its lock for a while.
async fn update_row(e: Engine) {
    for (a, b, _) in old_rows() {
        let trx = begin(&e).await;
        is_refused(update(&e, &trx, T, a, (a, b)).await);
        pause(1_000).await;
        trx.commit().await.unwrap();
    }
}

/// Deletes parents. That waits for the locks of [`update_row`] in [`T`], with
/// neither a cursor on that table nor the dictionary latch.
async fn delete_parents(e: Engine) {
    for (_, b, _) in old_rows().into_iter().take(2) {
        let trx = begin(&e).await;
        let refused = is_refused(delete(&e, &trx, P, b).await);
        pause(100).await;
        if refused {
            trx.release().await.unwrap();
        } else {
            trx.commit().await.unwrap();
        }
    }
}

/// A table is dropped or renamed while the delete of a row in its parent goes
/// on to it (transactions T-S15).
#[test]
fn cascades_meet_ddl() {
    check_on(new_db(true), async |e| {
        let ddls = [Ddl::Drop, Ddl::Drop, Ddl::Rename];
        let ddl = ddls[thread_rng().gen_range(0..3)];
        let tasks = vec![
            spawn(drop_queued(e.clone())),
            spawn(update_row(e.clone())),
            spawn(delete_parents(e.clone())),
        ];
        pause(3_000).await;
        run_ddl(&e, ddl).await;
        e.srv().unwrap().free_dropped_indexes(true).await.unwrap();
        let in_u = fill_u(&e).await;
        finish(tasks).await;
        all_dropped(&e).await;
        purge(e.clone()).await;
        assert_eq!(rows(&e, U).await, in_u, "{WRONG_ROWS}");
        let parents = rows(&e, P).await;
        if ddl == Ddl::Drop {
            check_table(&e, ddl).await;
        } else {
            let children = rows(&e, NEW_T).await;
            let mut old = old_rows();
            old.retain(|c| parents.iter().any(|p| p.0 == c.1));
            assert_eq!(children, old, "{WRONG_ROWS}");
        }
    });
}

/// Locks the table by its id, without a cursor.
async fn lock_table(e: Engine, id: TableId) {
    for _ in 0..3 {
        pause(1_500).await;
        let trx = begin(&e).await;
        let r = trx.table_lock(id, LckMode::Ix).await;
        pause(500).await;
        if is_refused(r) {
            trx.release().await.unwrap();
        } else {
            trx.commit().await.unwrap();
        }
    }
}

/// Some wait for a lock on the table, which somebody else has locked, and it is
/// dropped (transactions T-L12). Nobody has it open. The drop waits for those
/// who came first. Its trees stay until the end of the other waits, nobody
/// waits for ever, and no lock stays.
#[test]
fn table_locks_meet_a_drop() {
    check(async |e| {
        let id = e.table_get_id(T).await.unwrap();
        let holder = begin(&e).await;
        let mut c = e.open_table(T, Some(&holder)).await.unwrap();
        c.lock(LckMode::X).await.unwrap();
        drop(c);
        let mut tasks = vec![spawn(drop_queued(e.clone()))];
        for _ in 0..2 {
            tasks.push(spawn(lock_table(e.clone(), id)));
        }
        // The others also wait for this one, which comes after the drop.
        let e2 = e.clone();
        tasks.push(spawn(async move {
            pause(4_000).await;
            let trx = begin(&e2).await;
            is_refused(
                trx.lock_table_wait(
                    id.0,
                    crate::lock::lock0types::LockMode::X,
                )
                .await,
            );
            pause(2_000).await;
            trx.release().await.unwrap();
        }));
        pause(3_000).await;
        let e2 = e.clone();
        tasks.push(spawn(async move { run_ddl(&e2, Ddl::Drop).await }));
        pause(1_000).await;
        holder.commit().await.unwrap();
        finish(tasks).await;
        assert_eq!(e.srv().unwrap().lock_sys.n_locks(), 0);
        check_opened(&e, Ddl::Drop).await;
    });
}

// -------------------------------------------------------------------
// Statements of one transaction.
// -------------------------------------------------------------------

/// Inserts `rows` into [`U`], each with a statement of its own.
async fn insert_some(e: Engine, trx: Arc<Trx>, rows: Vec<Row>) {
    for row in rows {
        insert(&e, &trx, U, row).await.unwrap();
        pause(500).await;
    }
}

/// Two tasks insert rows in one transaction, while another statement of it
/// fails (transactions T-S12). Only the failed one is undone.
#[test]
fn statements_of_a_transaction_take_turns() {
    check(async |e| {
        let holder = begin(&e).await;
        insert(&e, &holder, U, (100, 1, LEN)).await.unwrap();
        let trx = Arc::new(begin(&e).await);
        let row = |a| (a, a, LEN);
        let (some, more) = (vec![row(1), row(2)], vec![row(3), row(4)]);
        let all = [&some[..], &more, &[(100, 1, LEN)]].concat();
        let mut tasks = vec![
            spawn(insert_some(e.clone(), trx.clone(), some)),
            spawn(insert_some(e.clone(), trx.clone(), more)),
        ];
        let (e2, trx2) = (e.clone(), trx.clone());
        tasks.push(spawn(async move {
            let r = insert(&e2, &trx2, U, (100, 2, LARGE)).await;
            assert_eq!(r.unwrap_err(), DbErr::DuplicateKey);
        }));
        pause(1_500).await;
        holder.commit().await.unwrap();
        finish(tasks).await;
        Arc::into_inner(trx).unwrap().commit().await.unwrap();
        assert_eq!(rows(&e, U).await, all, "{WRONG_ROWS}");
    });
}

/// Creates a table `(a, b, v)` with only a clustered index.
async fn create_plain(e: &Engine, name: &str) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new(name, TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    s.add_blob_col("v").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// Inserts without waiting meet a rollback by another handle of their
/// transaction. No row is left.
#[test]
fn inserts_meet_the_end_of_their_transaction() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N_SHORT: AtomicUsize = AtomicUsize::new(0);
    const V: &str = "db/v";
    check(async |e| {
        create_plain(&e, V).await;
        // They need more than one leaf.
        let all: Vec<Row> = (0..8).map(|i| (10 * i, 0, LEN)).collect();
        let trx = begin(&e).await;
        for &row in &all {
            insert(&e, &trx, V, row).await.unwrap();
        }
        trx.commit().await.unwrap();

        let trx = Arc::new(begin(&e).await);
        insert(&e, &trx, V, (1, 0, 10)).await.unwrap();
        let (e2, trx2) = (e.clone(), trx.clone());
        let inserts = spawn(async move {
            let Ok(mut c) = e2.open_table(V, Some(&trx2)).await else {
                return;
            };
            for a in 71..76 {
                let mut row = c.clust_read_tuple_create();
                row.write_u32(0, a).unwrap();
                row.write_u32(1, 0).unwrap();
                row.col_set_value(2, Some(&[0; 10])).unwrap();
                match c.try_insert_row(&row) {
                    Some(r) => {
                        assert!(r.is_ok());
                        N_SHORT.fetch_add(1, Ordering::Relaxed);
                    }
                    None if c.insert_row_waiting(&row).await.is_err() => break,
                    None => {}
                }
                yield_now().await;
            }
        });
        pause(500).await;
        trx.hand_over().await.rollback().await.unwrap();
        inserts.await.unwrap();
        assert_eq!(rows(&e, V).await, all, "{WRONG_ROWS}");
        assert_eq!(e.srv().unwrap().lock_sys.n_locks(), 0);
    });
    assert!(N_SHORT.load(Ordering::Relaxed) > 0);
}

/// Inserts without waiting have to wait at the second index, because others
/// have locked the gaps there. Then another handle rolls their transaction
/// back. It waits for the rest of the insert, so that no entry is left.
#[test]
fn half_an_insert_meets_the_end_of_its_transaction() {
    half_a_change(false, Half::Insert);
}

/// The same, if the caller gives the insert up at the second index, and the
/// other handle commits. Then the rows before that one are there.
#[test]
fn a_dropped_half_of_an_insert_meets_the_end_of_its_transaction() {
    half_a_change(true, Half::Insert);
}

/// The same for a delete, which waits for the lock of an entry.
#[test]
fn half_a_delete_meets_the_end_of_its_transaction() {
    half_a_change(false, Half::Delete);
}

/// The same for an update, which has marked the old entry and waits for the
/// place of the new one.
#[test]
fn half_an_update_meets_the_end_of_its_transaction() {
    half_a_change(false, Half::Update);
}

/// The same, if the caller gives the update up there.
#[test]
fn a_dropped_half_of_an_update_meets_the_end_of_its_transaction() {
    half_a_change(true, Half::Update);
}

/// What stops halfway.
#[derive(Clone, Copy, PartialEq)]
enum Half {
    Insert,
    Delete,
    Update,
}

fn half_a_change(drops: bool, what: Half) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let n_half: &'static AtomicUsize = Box::leak(Box::default());
    const V: &str = "db/v";
    check(move |e| async move {
        create(&e, V, false, 0).await;
        // They need more than one leaf.
        let all: Vec<Row> = (0..8).map(|i| (10 * i, i, LEN)).collect();
        let trx = begin(&e).await;
        for &row in &all {
            insert(&e, &trx, V, row).await.unwrap();
        }
        trx.commit().await.unwrap();

        let holder = begin(&e).await;
        {
            let t = e.open_table(V, Some(&holder)).await.unwrap();
            let mut c = t.open_index_using_name("by_b").await.unwrap();
            c.set_lock_mode(LckMode::S).await.unwrap();
            // An update has to find its old entry without a lock.
            let first = if what == Half::Update { 7 } else { 0 };
            let mut k = c.sec_search_tuple_create();
            k.write_u32(0, first).unwrap();
            let mut r =
                c.moveto(&k, SrchMode::Ge).await.into_result().map(drop);
            while r.is_ok() {
                r = c.next().await;
            }
        }
        let trx = Arc::new(begin(&e).await);
        let (e2, trx2) = (e.clone(), trx.clone());
        let inserts = spawn(async move {
            let Ok(mut c) = e2.open_table(V, Some(&trx2)).await else {
                return;
            };
            if c.lock(LckMode::Ix).await.is_err() {
                return;
            }
            for a in 71..76 {
                if what != Half::Insert {
                    let mut k = c.clust_search_tuple_create();
                    k.write_u32(0, 10 * (a - 71)).unwrap();
                    if c.set_lock_mode(LckMode::X).await.is_err()
                        || c.moveto(&k, SrchMode::Ge)
                            .await
                            .into_result()
                            .is_err()
                    {
                        return;
                    }
                    let mut old = c.clust_read_tuple_create();
                    if c.read_row(&mut old).await.is_err() {
                        return;
                    }
                    let mut new = old.clone();
                    new.write_u32(1, a).unwrap();
                    let r = match what {
                        Half::Update => c.try_update_row(&old, &new),
                        _ => c.try_delete_row(),
                    };
                    let r = match r {
                        Some(Ok(())) => Ok(()),
                        Some(Err(half)) => {
                            n_half.fetch_add(1, Ordering::Relaxed);
                            yield_now().await;
                            if drops {
                                return;
                            }
                            c.end_change(half).await
                        }
                        None if what == Half::Update => {
                            c.update_row_waiting(&old, &new).await
                        }
                        None => c.delete_row_waiting().await,
                    };
                    if r.is_err() {
                        return;
                    }
                    continue;
                }
                let mut row = c.clust_read_tuple_create();
                row.write_u32(0, a).unwrap();
                row.write_u32(1, a % 4).unwrap();
                row.col_set_value(2, Some(&[0; 10])).unwrap();
                let r = match c.try_insert_row(&row) {
                    Some(Ok(())) => Ok(()),
                    Some(Err(half)) => {
                        n_half.fetch_add(1, Ordering::Relaxed);
                        yield_now().await;
                        if drops {
                            return;
                        }
                        c.end_change(half).await
                    }
                    None => c.insert_row_waiting(&row).await,
                };
                if r.is_err() {
                    break;
                }
                yield_now().await;
            }
        });
        let holds = spawn(async move {
            pause(500).await;
            holder.commit().await.unwrap();
        });
        pause(500).await;
        let trx = trx.hand_over().await;
        if drops {
            trx.commit().await.unwrap();
        } else {
            trx.rollback().await.unwrap();
        }
        inserts.await.unwrap();
        holds.await.unwrap();
        let rows = rows(&e, V).await;
        assert!(drops || rows == all, "{WRONG_ROWS}");
        let srv = e.srv().unwrap();
        let id = e.table_get_id(V).await.unwrap().0;
        let mut m = srv.io.mtr().await.unwrap();
        for i in &srv.row_table(id).unwrap().indexes {
            let mut recs = scan(&mut m, i).await;
            if drops && what == Half::Update {
                // Purge may not have come to the old entries.
                recs.retain(|r| !r.is_deleted());
            }
            assert_eq!(recs.len(), rows.len(), "{WRONG_ENTRIES}");
            let marked = recs.iter().any(|r| r.is_deleted());
            assert!(!marked, "{WRONG_ENTRIES}");
        }
        m.commit().await.unwrap();
        assert_eq!(srv.lock_sys.n_locks(), 0);
    });
    assert!(n_half.load(Ordering::Relaxed) > 0);
}

/// Transactions change the same two rows, some of them without having locked
/// them before. Each one sees its own change until it ends, and no change is
/// lost.
#[test]
fn changes_without_waiting_meet_others() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N_SHORT: AtomicUsize = AtomicUsize::new(0);
    static N_LONG: AtomicUsize = AtomicUsize::new(0);
    const V: &str = "db/v";

    /// Moves to the row 0 or 1, and returns it.
    async fn find(c: &mut Cursor<'_>, a: u32) -> Result<Tuple> {
        let mut k = c.clust_search_tuple_create();
        k.write_u32(0, a).unwrap();
        c.moveto(&k, SrchMode::Ge).await.into_result()?;
        let mut t = c.clust_read_tuple_create();
        c.read_row(&mut t).await?;
        Ok(t)
    }

    /// Locks the row `a`. Nobody may change it from then on.
    async fn hold(c: &mut Cursor<'_>, a: u32) -> Result<()> {
        c.set_lock_mode(LckMode::X).await?;
        let old = find(c, a).await?.read_u32(1).unwrap();
        pause(50).await;
        let now = find(c, a).await?.read_u32(1).unwrap();
        assert_eq!(now, old, "{WRONG_ROWS}");
        Ok(())
    }

    /// Adds one to the column b of the row `a` under a lock, or sets it to
    /// `to`.
    async fn change(
        c: &mut Cursor<'_>,
        a: u32,
        to: Option<u32>,
    ) -> Result<()> {
        let mode = if to.is_none() { LckMode::X } else { LckMode::None };
        c.set_lock_mode(mode).await?;
        let old = find(c, a).await?;
        let mut new = c.clust_read_tuple_create();
        c.read_row(&mut new).await?;
        let b = old.read_u32(1).unwrap().unwrap();
        let b = to.unwrap_or(b + 1);
        new.write_u32(1, b).unwrap();
        yield_now().await;
        match c.try_update_row(&old, &new) {
            Some(r) => {
                assert!(r.is_ok());
                N_SHORT.fetch_add(1, Ordering::Relaxed);
            }
            None => {
                N_LONG.fetch_add(1, Ordering::Relaxed);
                c.update_row_waiting(&old, &new).await?;
            }
        }
        yield_now().await;
        // Nobody else has changed it since.
        c.set_lock_mode(LckMode::X).await?;
        let now = find(c, a).await?.read_u32(1).unwrap();
        assert_eq!(now, Some(b), "{WRONG_ROWS}");
        Ok(())
    }

    check(async |e| {
        create_plain(&e, V).await;
        let trx = begin(&e).await;
        for a in 0..2 {
            insert(&e, &trx, V, (a, 0, 10)).await.unwrap();
        }
        trx.commit().await.unwrap();
        let added = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for i in 0..3u32 {
            let (e, added) = (e.clone(), added.clone());
            tasks.push(spawn(async move {
                for j in 0..2 {
                    let trx = begin(&e).await;
                    let mut c = e.open_table(V, Some(&trx)).await.unwrap();
                    c.lock(LckMode::Ix).await.unwrap();
                    // Whoever changes both rows has the first one to itself.
                    // The others meet at the second.
                    let both = (i + j) % 2 == 0;
                    let mut r = Ok(());
                    if both {
                        r = change(&mut c, 0, None).await;
                    }
                    if r.is_ok() && i == 2 {
                        r = hold(&mut c, 1).await;
                    }
                    // Its old version can have another value than the row.
                    let to = Some(100 * (i + 1) + j);
                    if r.is_ok() {
                        r = change(&mut c, 1, to).await;
                    }
                    drop(c);
                    if r.is_ok() && (i + j) % 3 != 0 {
                        trx.commit().await.unwrap();
                        added.fetch_add(both.into(), Ordering::SeqCst);
                    } else {
                        trx.rollback().await.unwrap();
                    }
                }
            }));
        }
        finish(tasks).await;
        let trx = begin(&e).await;
        let mut c = e.open_table(V, Some(&trx)).await.unwrap();
        let b = find(&mut c, 0).await.unwrap().read_u32(1).unwrap();
        let n = added.load(Ordering::SeqCst);
        assert_eq!(b, Some(n as u32), "{WRONG_ROWS}");
        let b = find(&mut c, 1).await.unwrap().read_u32(1).unwrap();
        assert_ne!(b, Some(0), "{WRONG_ROWS}");
        drop(c);
        trx.commit().await.unwrap();
        assert_eq!(e.srv().unwrap().lock_sys.n_locks(), 0);
    });
    assert!(N_SHORT.load(Ordering::Relaxed) > 0);
    assert!(N_LONG.load(Ordering::Relaxed) > 0);
}

/// Two transactions change the same column of a row that neither of them has
/// locked before, and end with a commit or a rollback. Meanwhile somebody looks
/// at the pages of the undo logs, so that a change can stop between any two of
/// its latches. Nobody changes the row of the other, and in the end it has the
/// value of the last commit.
#[test]
fn changes_that_begin_again_meet_each_other() {
    const V: &str = "db/v";

    async fn value(c: &mut Cursor<'_>) -> Result<(Tuple, u32)> {
        c.first().await?;
        let mut t = c.clust_read_tuple_create();
        c.read_row(&mut t).await?;
        let b = t.read_u32(1).unwrap().unwrap();
        Ok((t, b))
    }

    /// Sets the value to `to`, and returns whether that is committed.
    async fn change(e: &Engine, last: &Mutex<u32>, to: u32) -> bool {
        let trx = begin(e).await;
        let mut c = e.open_table(V, Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let (old, _) = value(&mut c).await.unwrap();
        let mut new = c.clust_read_tuple_create();
        new.copy_from(&old).unwrap();
        new.write_u32(1, to).unwrap();
        c.update_row(&old, &new).await.unwrap();
        // The row is ours until the end.
        for _ in 0..2 {
            let before = *last.lock();
            pause(20).await;
            assert_eq!(value(&mut c).await.unwrap().1, to, "{WRONG_ROWS}");
            assert_eq!(*last.lock(), before, "{WRONG_ROWS}");
        }
        drop(c);
        let commits = thread_rng().gen_bool(0.5);
        if commits {
            *last.lock() = to;
            trx.commit().await.unwrap();
        } else {
            trx.rollback().await.unwrap();
        }
        commits
    }

    check(async |e| {
        create_plain(&e, V).await;
        let trx = begin(&e).await;
        insert(&e, &trx, V, (0, 1, 10)).await.unwrap();
        trx.commit().await.unwrap();
        let last = Arc::new(Mutex::new(1));
        // Every rollback segment has an undo log for changes from now on.
        for to in 2..5 {
            change(&e, &last, to).await;
        }
        let pool = &e.srv().unwrap().stack.pool;
        let mut undo_pages = Vec::new();
        for page_no in 0..PAGES {
            let page = PageId { space_id: 0, page_no };
            let Ok(g) = pool.try_get(page, LatchMode::Shared) else {
                continue;
            };
            if FilHeader::of(g.as_ref()).page_type.get()
                == FilPageType::UndoLog as u16
            {
                undo_pages.push(page);
            }
        }
        assert!(!undo_pages.is_empty());
        let ended = Arc::new(AtomicBool::new(false));
        let (e2, ended2) = (e.clone(), ended.clone());
        let looks = spawn(async move {
            let pool = &e2.srv().unwrap().stack.pool;
            while !ended2.load(Ordering::SeqCst) {
                let page =
                    undo_pages[thread_rng().gen_range(0..undo_pages.len())];
                let g =
                    pool.get(page, LatchMode::Shared, GetMode::Always).await;
                pause(20).await;
                drop(g);
                yield_now().await;
            }
        });
        let mut tasks = Vec::new();
        for i in 1..3 {
            let (e, last) = (e.clone(), last.clone());
            tasks.push(spawn(async move {
                for j in 0..3 {
                    change(&e, &last, 10 * i + j).await;
                }
            }));
        }
        finish(tasks).await;
        ended.store(true, Ordering::SeqCst);
        looks.await.unwrap();
        let want = *last.lock();
        assert_eq!(rows(&e, V).await, [(0, want, 10)], "{WRONG_ROWS}");
        assert_eq!(e.srv().unwrap().lock_sys.n_locks(), 0);
    });
}

/// A shutdown begins while a caller drops an operation. It waits until the task
/// has finished that.
#[test]
fn a_shutdown_waits_for_a_dropped_call() {
    check(async |e| {
        let trx = begin(&e).await;
        let t = trx.itrx().unwrap().clone();
        let [begun, ended] = [(); 2].map(|()| Arc::new(AtomicBool::default()));
        let (begun2, ended2) = (begun.clone(), ended.clone());
        let caller = spawn(async move {
            let mut call = t.finish(async move {
                yield_now().await;
                ended2.store(true, Ordering::SeqCst);
                Ok(())
            });
            begun2.store(true, Ordering::SeqCst);
            poll_fn(|cx| {
                assert!(Pin::new(&mut call).poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        });
        yield_now().await;
        let has_begun = begun.load(Ordering::SeqCst);
        e.srv().unwrap().trx_sys.close().await;
        let has_ended = ended.load(Ordering::SeqCst);
        assert!(!has_begun || has_ended, "{NOT_WAITED}");
        caller.await.unwrap();
    });
}

/// A shutdown begins while a call leaves the rest of its work to a task. It
/// waits for the task, too, although the call ends while the shutdown counts.
#[test]
fn a_shutdown_waits_for_the_task_of_a_call() {
    check(async |e| {
        let sys = e.srv().unwrap().trx_sys.clone();
        let ended = Arc::new(AtomicBool::default());
        let (sys2, ended2) = (sys.clone(), ended.clone());
        let caller = spawn(async move {
            let Ok(running) = sys2.begin_read() else { return false };
            sys2.spawn(async move {
                yield_now().await;
                ended2.store(true, Ordering::SeqCst);
            });
            drop(running);
            true
        });
        yield_now().await;
        sys.close().await;
        let has_ended = ended.load(Ordering::SeqCst);
        assert!(!caller.await.unwrap() || has_ended, "{NOT_WAITED}");
    });
}

/// A transaction opens a table while another task takes the schema latch for
/// it, and a third has the dictionary mutex for a DDL (transactions T-S12).
#[test]
fn an_open_meets_the_latch_of_its_transaction() {
    check(async |e| {
        let trx = Arc::new(begin(&e).await);
        let dict = &e.srv().unwrap().dict;
        let other = dict.mutex_enter_to_change().await;
        let (e1, trx1, trx2) = (e.clone(), trx.clone(), trx.clone());
        let tasks = vec![
            spawn(async move { trx1.schema_lock_exclusive().await.unwrap() }),
            spawn(async move {
                let c = e1.open_table(T, Some(&trx2)).await.unwrap();
                c.open_index_using_name("by_b").await.unwrap();
            }),
        ];
        pause(500).await;
        drop(other);
        finish(tasks).await;
        assert!(trx.schema_lock_is_exclusive());
        Arc::into_inner(trx).unwrap().commit().await.unwrap();
    });
}

// -------------------------------------------------------------------
// DROP INDEX, whose tree is freed after the commit.
// -------------------------------------------------------------------

/// How the transaction of a DROP INDEX ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Commit,
    /// Others get the dictionary latch before the commit.
    UnlatchedCommit,
    Rollback,
    /// Only the DROP INDEX is undone.
    Savepoint,
    /// The caller drops the call, which undoes it, and commits.
    CallDropped,
}

const ENDS: [End; 5] = [
    End::Commit,
    End::UnlatchedCommit,
    End::Rollback,
    End::Savepoint,
    End::CallDropped,
];

/// The dropped indexes whose trees are still there.
async fn dropped_indexes(e: &Engine) -> Vec<u64> {
    let srv = e.srv().unwrap();
    let g = srv.dict.mutex_enter().await;
    let left = srv.loader().dropped_indexes(&g).await.unwrap();
    left.iter().map(|i| i.id).collect()
}

/// Whether index `id` is there, dropped or not. A DDL has the mutex, so the
/// cache and the system tables agree.
async fn is_there(e: &Engine, id: u64) -> bool {
    let srv = e.srv().unwrap();
    let g = srv.dict.mutex_enter().await;
    let left = srv.loader().dropped_indexes(&g).await.unwrap();
    let cached = srv.dict.index_find_on_id(id);
    left.iter().any(|i| i.id == id)
        || cached.is_some_and(|(_, i)| !i.to_be_dropped)
}

/// Changes row 1, drops the index `by_b` and changes row 1 again. Returns `b`
/// of that row after the end of the transaction, and whether the index is gone.
async fn drop_index(e: &Engine, end: End) -> (u32, bool) {
    const OLD: (u32, bool) = (101, false);
    let id = index_id(e, "by_b").await;
    let trx = begin(e).await;
    if is_refused(update(e, &trx, T, 1, (1, 201)).await) {
        trx.release().await.unwrap();
        return OLD;
    }
    trx.schema_lock_exclusive().await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    let dropped = select! {
        biased;
        r = trx.index_drop(id) => Some(r),
        () = pause(300), if end == End::CallDropped => None,
    };
    let is_undone = dropped.is_none();
    if dropped.is_some_and(is_refused) {
        trx.release().await.unwrap();
        return OLD;
    }
    if end != End::Commit {
        trx.schema_unlock().await.unwrap();
    }
    if is_refused(update(e, &trx, T, 1, (1, 301)).await) {
        trx.release().await.unwrap();
        return OLD;
    }
    pause(500).await;
    match end {
        End::Rollback => {
            trx.rollback().await.unwrap();
            return OLD;
        }
        End::Savepoint => {
            trx.savepoint_rollback(Some(b"s")).await.unwrap();
            trx.commit().await.unwrap();
            return (201, false);
        }
        _ => trx.commit().await.unwrap(),
    }
    (301, !is_undone)
}

/// Changes the other rows, and undoes some of it. Returns the committed rows.
async fn change_rows(e: Engine) -> Vec<Row> {
    let mut rows = old_rows();
    for row in &mut rows[1..] {
        let trx = begin(&e).await;
        let refused =
            is_refused(update(&e, &trx, T, row.0, (row.0, row.1 + 100)).await);
        pause(300).await;
        if refused || thread_rng().gen_bool(0.5) {
            trx.release().await.unwrap();
        } else {
            trx.commit().await.unwrap();
            row.1 += 100;
        }
    }
    rows.split_off(1)
}

/// Reads the table through the index `by_b` a few times. The tree stays there
/// as long as the cursor is open.
async fn read_by_b(e: Engine, id: u64) {
    for _ in 0..3 {
        pause(1_000).await;
        let trx = begin(&e).await;
        {
            let c = e.open_table(T, Some(&trx)).await.unwrap();
            let Ok(mut c) = c.open_index_using_name("by_b").await else {
                break;
            };
            c.set_cluster_access();
            pause(500).await;
            match read(&mut c).await {
                Ok(mut rows) => {
                    rows.sort();
                    for r in &mut rows {
                        r.1 = r.0 + 100;
                    }
                    assert_eq!(rows, old_rows(), "{WRONG_ROWS}");
                }
                Err(e) => assert_eq!(e, DbErr::TableNotFound, "{WRONG_ROWS}"),
            }
            pause(500).await;
            assert!(is_there(&e, id).await, "{TREE_FREED}");
        }
        trx.commit().await.unwrap();
    }
}

/// The background task that frees the trees of dropped indexes.
async fn free_dropped(e: Engine) {
    for _ in 0..4 {
        pause(1_000).await;
        e.srv().unwrap().free_dropped_indexes(true).await.unwrap();
    }
}

/// Another DDL works on the table, and may be undone.
async fn create_index(e: Engine) {
    pause(3_000).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut index = trx.index_schema_create("new", T).await.unwrap();
    index.add_col("b", 0).unwrap();
    let refused = is_refused(trx.index_create(&index).await.map(drop));
    drop(index);
    if refused || thread_rng().gen_bool(0.5) {
        trx.release().await.unwrap();
    } else {
        trx.commit().await.unwrap();
    }
}

/// After the end of a DROP INDEX: the trees that nobody needs are freed, and
/// every index has the rows of the table and nothing else.
async fn check_index_drop(
    e: &Engine,
    is_gone: bool,
    want: &[Row],
    in_u: &[Row],
) {
    let srv = e.srv().unwrap();
    srv.free_dropped_indexes(true).await.unwrap();
    assert!(!srv.dict.has_dropped_indexes());
    assert!(dropped_indexes(e).await.is_empty());
    let by_b = e.index_get_id(T, "by_b").await;
    assert_eq!(by_b.is_err(), is_gone, "{NOT_UNDONE}");
    assert_eq!(rows(e, T).await, want, "{WRONG_ROWS}");
    assert_eq!(rows(e, U).await, in_u, "{WRONG_ROWS}");
    purge(e.clone()).await;
    let id = e.table_get_id(T).await.unwrap().0;
    let mut m = srv.io.mtr().await.unwrap();
    for i in &srv.row_table(id).unwrap().indexes {
        let n = scan(&mut m, i).await.len();
        assert_eq!(n, want.len(), "{WRONG_ENTRIES}");
    }
    m.commit().await.unwrap();
}

/// Purge removes the entries of an index whose drop is not committed yet, in
/// case it is undone. If not, the tree is freed meanwhile, and another table
/// gets its pages.
#[test]
fn purge_meets_an_index_drop() {
    check(async |e| {
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await.unwrap();
        trx.index_drop(index_id(&e, "by_b").await).await.unwrap();
        trx.schema_unlock().await.unwrap();
        let purge = spawn(purge(e.clone()));
        pause(3_000).await;
        let is_gone = thread_rng().gen_bool(0.7);
        if is_gone {
            trx.commit().await.unwrap();
        } else {
            trx.rollback().await.unwrap();
        }
        e.srv().unwrap().free_dropped_indexes(true).await.unwrap();
        let in_u = fill_u(&e).await;
        purge.await.unwrap();
        check_index_drop(&e, is_gone, &old_rows(), &in_u).await;
    });
}

/// An index is dropped, for good or not, while purge removes its entries,
/// others read it and change rows, one more index is created, and the
/// background task frees the tree. Another table gets its pages. In the end
/// every index has the rows of the table and nothing else.
#[test]
fn others_meet_an_index_drop() {
    check(async |e| {
        let end = ENDS[thread_rng().gen_range(0..ENDS.len())];
        let id = index_id(&e, "by_b").await.0 & 0xFFFF_FFFF;
        let changes = spawn(change_rows(e.clone()));
        let mut tasks = vec![
            spawn(purge(e.clone())),
            spawn(read_by_b(e.clone(), id)),
            spawn(free_dropped(e.clone())),
        ];
        if thread_rng().gen_bool(0.5) {
            tasks.push(spawn(create_index(e.clone())));
        }
        pause(2_000).await;
        let (b, is_gone) = drop_index(&e, end).await;
        let in_u = fill_u(&e).await;
        purge(e.clone()).await;
        let mut want = changes.await.unwrap();
        finish(tasks).await;

        want.insert(0, (1, b, LEN));
        check_index_drop(&e, is_gone, &want, &in_u).await;
    });
}

/// An index is dropped while a cursor on the table is open. As soon as that is
/// committed, another transaction creates an index and undoes it, which loads
/// the table again without the dropped one. Its tree still waits for the
/// cursor.
#[test]
fn an_undone_ddl_meets_an_index_drop() {
    check(async |e| {
        let id = index_id(&e, "by_b").await;
        let c = e.open_table(T, None).await.unwrap();
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await.unwrap();
        trx.index_drop(id).await.unwrap();
        let other = e.clone();
        let undone = spawn(async move {
            let trx = begin(&other).await;
            trx.schema_lock_exclusive().await.unwrap();
            let mut index = trx.index_schema_create("new", T).await.unwrap();
            index.add_col("b", 0).unwrap();
            trx.index_create(&index).await.unwrap();
            drop(index);
            trx.rollback().await.unwrap();
        });
        trx.schema_unlock().await.unwrap();
        trx.commit().await.unwrap();
        undone.await.unwrap();
        let srv = e.srv().unwrap();
        srv.free_dropped_indexes(true).await.unwrap();
        let id = id.0 & 0xFFFF_FFFF;
        assert!(is_there(&e, id).await, "{TREE_FREED}");
        drop(c);
        srv.free_dropped_indexes(true).await.unwrap();
        assert!(!is_there(&e, id).await);
        assert_eq!(rows(&e, T).await, old_rows(), "{WRONG_ROWS}");
    });
}

// -------------------------------------------------------------------
// DDL that is undone.
// -------------------------------------------------------------------

/// The DDL, besides DROP INDEX, that a transaction can undo.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Undoable {
    /// Creates [`NEW_T`] with [`new_rows`].
    CreateTable,
    CreateIndex,
    /// Gives [`T`] the name [`NEW_T`].
    Rename,
    /// Drops [`T`].
    DropTable,
}

fn new_rows() -> Vec<Row> {
    (0..5).map(|i| (i, i + 500, LEN)).collect()
}

async fn undoable_ddl(trx: &Trx, ddl: Undoable) -> Result<()> {
    match ddl {
        Undoable::CreateTable => {
            trx.table_create(&schema(NEW_T, false)).await.map(drop)
        }
        Undoable::CreateIndex => {
            let mut index = trx.index_schema_create("new", T).await?;
            index.add_col("b", 0).unwrap();
            trx.index_create(&index).await.map(drop)
        }
        Undoable::Rename => trx.table_rename(T, NEW_T).await,
        Undoable::DropTable => trx.table_drop(T).await,
    }
}

/// Runs `ddl` in a transaction that ends with `end`. Returns whether the DDL
/// was done for good.
async fn run_undoable(e: Engine, ddl: Undoable, end: End) -> bool {
    pause(1_500).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    let r = select! {
        biased;
        r = undoable_ddl(&trx, ddl) => Some(r),
        () = pause(100), if end == End::CallDropped => None,
    };
    let done = match r {
        None => false,
        Some(Ok(())) => true,
        Some(Err(e)) => {
            // The other one was first.
            let known = [
                DbErr::TableIsBeingUsed,
                DbErr::DuplicateKey,
                DbErr::TableNotFound,
            ];
            assert!(known.contains(&e.code()), "{ddl:?} {end:?} {e:?}");
            false
        }
    };
    if end != End::Commit {
        trx.schema_unlock().await.unwrap();
        if ddl != Undoable::CreateTable && thread_rng().gen_bool(0.5) {
            trx.schema_lock_shared().await.unwrap();
        }
    }
    if done && ddl == Undoable::CreateTable {
        for row in new_rows() {
            insert(&e, &trx, NEW_T, row).await.unwrap();
        }
    }
    pause(500).await;
    match end {
        End::Rollback => trx.rollback().await.unwrap(),
        End::Savepoint => {
            trx.savepoint_rollback(Some(b"s")).await.unwrap();
            pause(500).await;
            trx.commit().await.unwrap();
        }
        _ => trx.commit().await.unwrap(),
    }
    done && !matches!(end, End::Rollback | End::Savepoint)
}

/// Opens the tables a few times. Whoever finds one finds all of its rows.
async fn open_both(e: Engine, id: TableId) {
    for _ in 0..4 {
        pause(1_500).await;
        let keys = [Key::Name(T), Key::Name(NEW_T), Key::Id(id)];
        let key = keys[thread_rng().gen_range(0..3)];
        if let Some(rows) = open_and_read(&e, key).await {
            let is_new = matches!(key, Key::Name(NEW_T)) && rows == new_rows();
            assert!(is_new || rows == old_rows(), "{WRONG_ROWS}: {key:?}");
        }
    }
}

/// Two sessions create, rename or drop a table or create an index. Each commits
/// it or undoes it, or drops the call. Two of them want the same name. Others
/// open the tables, purge runs, and another table gets the pages that become
/// free. What isn't committed can't be seen, and what is undone leaves nothing.
#[test]
fn others_meet_an_undone_ddl() {
    check(async |e| {
        let id = e.table_get_id(T).await.unwrap();
        let ddls = [
            Undoable::CreateTable,
            Undoable::CreateIndex,
            Undoable::Rename,
            Undoable::DropTable,
        ];
        let ddl = ddls[thread_rng().gen_range(0..4)];
        let end = || ENDS[thread_rng().gen_range(0..ENDS.len())];
        let one = spawn(run_undoable(e.clone(), ddl, end()));
        let two = spawn(run_undoable(e.clone(), Undoable::CreateTable, end()));
        let tasks = vec![
            spawn(purge(e.clone())),
            spawn(open_both(e.clone(), id)),
            spawn(open_both(e.clone(), id)),
            spawn(drop_queued(e.clone())),
        ];
        let one = one.await.unwrap();
        let in_u = fill_u(&e).await;
        let two = two.await.unwrap();
        finish(tasks).await;
        purge(e.clone()).await;
        all_dropped(&e).await;

        let is_dropped = one && ddl == Undoable::DropTable;
        let is_renamed = one && ddl == Undoable::Rename;
        let is_created = two || one && ddl == Undoable::CreateTable;
        let mut want = vec![(if is_renamed { NEW_T } else { T }, old_rows())];
        if is_dropped {
            want.clear();
        }
        if is_created {
            want.push((NEW_T, new_rows()));
        }
        for name in [T, NEW_T] {
            let exists = e.table_get_id(name).await.is_ok();
            let expected = want.iter().any(|w| w.0 == name);
            assert_eq!(exists, expected, "{NOT_UNDONE}: {name}");
        }
        for (name, want) in want {
            assert_eq!(rows(&e, name).await, want, "{WRONG_ROWS}: {name}");
        }
        assert_eq!(rows(&e, U).await, in_u, "{WRONG_ROWS}");
        if !is_renamed && !is_dropped {
            let index = e.index_get_id(T, "new").await;
            let is_there = one && ddl == Undoable::CreateIndex;
            assert_eq!(index.is_ok(), is_there, "{NOT_UNDONE}");
        }
    });
}

/// Transactions rename [`T`] and back again, also in part, and undo it with
/// the schema latch in S mode or without. The table is hidden as long as a
/// rename isn't committed, and has its rows otherwise.
#[test]
fn opens_meet_renames_back_and_forth() {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    async fn opens(e: Engine, epoch: Arc<AtomicU64>, id: TableId) {
        for _ in 0..8 {
            pause(400).await;
            let keys = [Key::Name(T), Key::Name(NEW_T), Key::Id(id)];
            let key = keys[thread_rng().gen_range(0..3)];
            let before = epoch.load(SeqCst);
            let c = match key {
                Key::Name(n) => e.open_table(n, None).await,
                Key::Id(id) => e.open_table_using_id(id, None).await,
            };
            let hidden = before % 2 == 1 && epoch.load(SeqCst) == before;
            assert!(!hidden || c.is_err(), "not committed: {key:?}");
            drop(c);
            if let Some(rows) = open_and_read(&e, key).await {
                assert_eq!(rows, old_rows(), "{WRONG_ROWS}: {key:?}");
            }
        }
    }
    check(async |e| {
        let id = e.table_get_id(T).await.unwrap();
        // Odd while a rename is there that isn't committed.
        let epoch = Arc::new(AtomicU64::new(0));
        let ddl = {
            let (e, epoch) = (e.clone(), epoch.clone());
            spawn(async move {
                let mut now = T;
                for _ in 0..3 {
                    pause(600).await;
                    let trx = begin(&e).await;
                    trx.schema_lock_exclusive().await.unwrap();
                    let other = if now == T { NEW_T } else { T };
                    trx.savepoint_take(b"a").await.unwrap();
                    trx.table_rename(now, other).await.unwrap();
                    trx.savepoint_take(b"b").await.unwrap();
                    let back = thread_rng().gen_bool(0.5);
                    if back {
                        trx.table_rename(other, now).await.unwrap();
                    }
                    epoch.fetch_add(1, SeqCst);
                    trx.schema_unlock().await.unwrap();
                    pause(300).await;
                    if thread_rng().gen_bool(0.5) {
                        trx.schema_lock_shared().await.unwrap();
                    }
                    let end = thread_rng().gen_range(0..4);
                    if end == 1 {
                        trx.savepoint_rollback(Some(b"b")).await.unwrap();
                        pause(300).await;
                    }
                    epoch.fetch_add(1, SeqCst);
                    match end {
                        0 | 1 => {
                            trx.commit().await.unwrap();
                            if !back || end == 1 {
                                now = other;
                            }
                        }
                        2 => trx.rollback().await.unwrap(),
                        _ => {
                            trx.savepoint_rollback(Some(b"a")).await.unwrap();
                            pause(300).await;
                            trx.commit().await.unwrap();
                        }
                    }
                }
                now
            })
        };
        let tasks = vec![
            spawn(purge(e.clone())),
            spawn(opens(e.clone(), epoch.clone(), id)),
            spawn(opens(e.clone(), epoch.clone(), id)),
        ];
        let now = ddl.await.unwrap();
        finish(tasks).await;
        assert_eq!(rows(&e, now).await, old_rows(), "{WRONG_ROWS}");
        let other = if now == T { NEW_T } else { T };
        assert!(e.table_get_id(other).await.is_err());
        let c = e.open_table(now, None).await.unwrap();
        assert_eq!(
            c.live.as_ref().unwrap().rt.dict.shared.n_handles_opened(),
            1
        );
    });
}

/// Purge works on the old versions of a table while the creation of an index on
/// it is undone, with the shared schema latch and without. The tree stays as
/// long as purge uses it. Another transaction with the shared latch rolls back
/// at the same time, and one waits for the exclusive latch.
#[test]
fn purge_meets_an_undone_index() {
    check(async |e| {
        let trx = begin(&e).await;
        trx.savepoint_take(b"s").await.unwrap();
        run_undoable_index(&trx).await;
        let shared = thread_rng().gen_bool(0.8);
        if shared {
            trx.schema_lock_shared().await.unwrap();
        }
        let (e1, e2) = (e.clone(), e.clone());
        let tasks = vec![
            spawn(purge(e.clone())),
            spawn(async move {
                let other = begin(&e1).await;
                insert(&e1, &other, U, (50, 50, 0)).await.unwrap();
                other.schema_lock_shared().await.unwrap();
                other.rollback().await.unwrap();
            }),
            spawn(async move {
                let other = begin(&e2).await;
                other.schema_lock_exclusive().await.unwrap();
                other.commit().await.unwrap();
            }),
        ];
        pause(1_500).await;
        match thread_rng().gen_range(0..3) {
            0 => trx.rollback().await.unwrap(),
            // In the background.
            1 => drop(trx),
            _ => {
                trx.savepoint_rollback(Some(b"s")).await.unwrap();
                assert_eq!(trx.schema_lock_is_shared(), shared);
                trx.commit().await.unwrap();
            }
        }
        finish(tasks).await;
        purge(e.clone()).await;
        let r = e.index_get_id(T, "new").await;
        assert!(r.is_err(), "{NOT_UNDONE}");
        let in_u = fill_u(&e).await;
        assert_eq!(rows(&e, T).await, old_rows(), "{WRONG_ROWS}");
        assert_eq!(rows(&e, U).await, in_u, "{WRONG_ROWS}");
    });
}

async fn run_undoable_index(trx: &Trx) {
    trx.schema_lock_exclusive().await.unwrap();
    undoable_ddl(trx, Undoable::CreateIndex).await.unwrap();
    trx.schema_unlock().await.unwrap();
}

/// Nobody has loaded the tables yet, and the pool is small. Some look the
/// tables up, others insert and delete rows, for which the foreign key needs
/// the other table, and one of the tables is changed by a DDL (tables A23).
/// They all want the dictionary latch, its mutex and free frames, and none
/// waits for ever.
#[test]
fn loads_meet_ddl() {
    let db = new_db(true);
    check_n(SCHEDULES, move || {
        block_on(async {
            let e = start_small(db).await;
            let mut tasks = vec![
                spawn(purge(e.clone())),
                spawn(delete_parents(e.clone())),
            ];
            let e2 = e.clone();
            tasks.push(spawn(async move {
                let trx = begin(&e2).await;
                let r = insert(&e2, &trx, T, (20, 103, LEN)).await;
                is_refused(r);
                trx.release().await.unwrap();
            }));
            for name in [T, P, U] {
                let e = e.clone();
                tasks.push(spawn(async move {
                    pause(500).await;
                    open_and_read(&e, Key::Name(name)).await;
                }));
            }
            pause(500).await;
            let ddls = [Ddl::Rename, Ddl::CreateIndex, Ddl::DropIndex];
            let ddl = ddls[thread_rng().gen_range(0..3)];
            if ddl == Ddl::DropIndex {
                // The foreign key needs the index.
                let r = try_ddl(&e, ddl).await.unwrap_err();
                assert_eq!(r.code(), DbErr::CannotDropConstraint);
            } else {
                // It can wait in a circle with the insert and the delete.
                while is_refused(try_ddl(&e, ddl).await) {}
            }
            let in_u = fill_u(&e).await;
            finish(tasks).await;
            let pool = &e.srv().unwrap().stack.pool;
            assert!(pool.stats().pages_evicted > 0, "the pool is too large");
            let name = if ddl == Ddl::Rename { NEW_T } else { T };
            let parents = rows(&e, P).await;
            let mut old = old_rows();
            old.retain(|c| parents.iter().any(|p| p.0 == c.1));
            assert_eq!(rows(&e, name).await, old, "{WRONG_ROWS}: {ddl:?}");
            assert_eq!(rows(&e, U).await, in_u, "{WRONG_ROWS}: {ddl:?}");
        })
    });
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// Such a mistake breaks so much that several checks can notice it first.
const ANY_FAILURE: &str = "panicked at";

#[test]
fn planted_purge_without_latch_is_found() {
    let test = concat!(module_path!(), "::purge_meets_ddl");
    assert_bug_is_found(test, PURGE_WITHOUT_LATCH, ANY_FAILURE);
}

#[test]
fn planted_undo_with_the_shared_latch_is_found() {
    let test = concat!(module_path!(), "::purge_meets_an_undone_index");
    assert_bug_is_found(test, UNDONE_WITH_SHARED_LATCH, FORGOTTEN);
}

#[test]
fn planted_purge_of_an_old_table_is_found() {
    let test = concat!(module_path!(), "::purge_meets_ddl");
    assert_bug_is_found(test, PURGE_KEEPS_TABLE, ANY_FAILURE);
}

#[test]
fn planted_purge_with_a_half_loaded_table_is_found() {
    let test = concat!(module_path!(), "::purge_meets_a_load");
    assert_bug_is_found(test, HALF_LOADED_FOUND, ANY_FAILURE);
}

#[test]
fn planted_late_count_is_found() {
    let test = concat!(module_path!(), "::opens_meet_ddl");
    assert_bug_is_found(test, COUNTED_LATE, TREE_FREED);
}

#[test]
fn planted_open_during_a_truncate_is_found() {
    let test = concat!(module_path!(), "::past_reads_meet_a_truncate");
    assert_bug_is_found(test, CHANGE_OVERLOOKED, ANY_FAILURE);
}

#[test]
fn planted_forgotten_ddl_is_found() {
    let test = concat!(module_path!(), "::opens_meet_renames_back_and_forth");
    assert_bug_is_found(test, NEXT_DDL_FORGOTTEN, "not committed");
}

#[test]
fn planted_read_of_a_truncated_table_is_found() {
    let test = concat!(module_path!(), "::reads_meet_a_truncate");
    assert_bug_is_found(test, TRUNCATE_OVERLOOKED, WRONG_ROWS);
}

#[test]
fn planted_handle_that_is_kept_is_found() {
    let test = concat!(module_path!(), "::cursors_meet_two_truncates");
    assert_bug_is_found(test, HANDLE_KEPT, TREES_LEFT);
}

#[test]
fn planted_past_read_after_a_truncate_is_found() {
    let test = concat!(module_path!(), "::past_reads_meet_a_truncate");
    assert_bug_is_found(test, TRUNCATE_OVERLOOKED, ANY_FAILURE);
}

#[test]
fn planted_drop_during_a_wait_is_found() {
    let test = concat!(module_path!(), "::table_locks_meet_a_drop");
    let message = "removing a waiting lock of a dropped table";
    assert_bug_is_found(test, WAIT_OVERLOOKED, message);
}

#[test]
fn planted_statements_at_the_same_time_are_found() {
    let test =
        concat!(module_path!(), "::statements_of_a_transaction_take_turns");
    // A statement can also fail with an error that it shouldn't have.
    assert_bug_is_found(test, NO_TURNS, ANY_FAILURE);
}

#[test]
fn planted_lock_that_is_only_remembered_is_found() {
    let test =
        concat!(module_path!(), "::changes_that_begin_again_meet_each_other");
    // The two transactions can also wait for each other then.
    assert_bug_is_found(test, LOCK_REMEMBERED, WRONG_ROWS);
}

#[test]
fn planted_insert_after_the_end_is_found() {
    let test =
        concat!(module_path!(), "::inserts_meet_the_end_of_their_transaction");
    assert_bug_is_found(test, READY_BEFORE_TURN, ANY_FAILURE);
}

#[test]
fn planted_half_of_an_insert_without_its_turn_is_found() {
    let test = concat!(
        module_path!(),
        "::half_an_insert_meets_the_end_of_its_transaction"
    );
    assert_bug_is_found(test, HALF_WITHOUT_TURN, ANY_FAILURE);
}

#[test]
fn planted_shutdown_during_a_takeover_is_found() {
    let test =
        concat!(module_path!(), "::a_shutdown_waits_for_a_dropped_call");
    assert_bug_is_found(test, COUNTED_BY_NOBODY, NOT_WAITED);
}

#[test]
fn planted_shutdown_that_counts_ends_last_is_found() {
    let test =
        concat!(module_path!(), "::a_shutdown_waits_for_the_task_of_a_call");
    assert_bug_is_found(test, BEGUN_READ_FIRST, NOT_WAITED);
}

#[test]
fn planted_open_that_overlooks_its_latch_is_found() {
    let test = concat!(
        module_path!(),
        "::an_open_meets_the_latch_of_its_transaction"
    );
    assert_bug_is_found(test, LATCH_OVERLOOKED, "deadlock");
}

#[test]
fn planted_free_of_a_tree_in_use_is_found() {
    let test = concat!(module_path!(), "::an_undone_ddl_meets_an_index_drop");
    assert_bug_is_found(test, CURSORS_OVERLOOKED, TREE_FREED);
}

#[test]
fn planted_free_of_a_tree_during_purge_is_found() {
    let test = concat!(module_path!(), "::purge_meets_an_index_drop");
    assert_bug_is_found(test, FORGOTTEN_WITHOUT_LATCH, FORGOTTEN);
}

#[test]
fn planted_effect_of_a_dropped_call_is_found() {
    let test = concat!(module_path!(), "::others_meet_an_index_drop");
    assert_bug_is_found(test, DROPPED_CALL_KEPT, NOT_UNDONE);
}

#[test]
fn planted_entries_of_a_dropped_index_are_found() {
    let test = concat!(module_path!(), "::purge_meets_an_index_drop");
    assert_bug_is_found(test, DROPPED_NOT_PURGED, WRONG_ENTRIES);
}

#[test]
fn planted_look_at_an_uncommitted_table_is_found() {
    let test = concat!(module_path!(), "::others_meet_an_undone_ddl");
    assert_bug_is_found(test, UNCOMMITTED_SHOWN, ANY_FAILURE);
}

#[test]
fn planted_effect_of_a_dropped_create_is_found() {
    let test = concat!(module_path!(), "::others_meet_an_undone_ddl");
    // Others may find the new table before the end. It has no rows then.
    assert_bug_shows(test, DROPPED_CALL_KEPT, &[NOT_UNDONE, WRONG_ROWS]);
}

#[test]
fn planted_latch_after_the_mutex_is_found() {
    let test = concat!(module_path!(), "::loads_meet_ddl");
    assert_bug_is_found(test, LATCH_AFTER_MUTEX, "deadlock");
}
