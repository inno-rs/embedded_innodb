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
    path::Path,
    sync::{Arc, OnceLock},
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
        Row, begin, cascade, create, delete, insert, row_of, rows, update,
    },
    *,
};
use crate::{
    buf::pool::BufferPool,
    fsp::{fsp0io::FspIo, fsp0sys::create_system_tablespace},
    ibuf::ibuf0shuttle_tests::in_a_run_of_its_own,
    lock::lock0lock::LockSys,
    log::{log0group::LogGroupGeometry, log0log::Log},
    mtr::{mtr0env::PageEnv, mtr0mtr::set_redo_verify},
    page::page0types::PageWrite,
    srv::Srv,
    tests::{
        test0shuttle::{assert_bug_is_found, check_n},
        test0shuttle_disk::{ShuttleDisk, disk_env, memory_env, pause},
    },
    trx::trx0sys::trx_sys_create_rsegs,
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
const NOT_KEPT: &str = "a table was dropped although somebody has it open";

/// Purge has the table, but not the dictionary latch.
pub(crate) const PURGE_WITHOUT_LATCH: &str = "purge_without_latch";
/// Purge uses the table that it has found before it waited for the latch.
pub(crate) const PURGE_KEEPS_TABLE: &str = "purge_keeps_table";
/// Somebody looks a table up, and counts his handle after he has given back the
/// dictionary mutex.
pub(crate) const COUNTED_LATE: &str = "counted_late";
/// A cursor reads on although its table was truncated.
pub(crate) const TRUNCATE_OVERLOOKED: &str = "truncate_overlooked";
/// A DDL doesn't see that a foreign key check uses the table.
pub(crate) const CHECKS_OVERLOOKED: &str = "checks_overlooked";
/// Whoever waits for a table lock doesn't count as a user of the table.
pub(crate) const WAIT_UNCOUNTED: &str = "wait_uncounted";
/// The statements of a transaction don't wait for each other.
pub(crate) const NO_TURNS: &str = "no_turns";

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
    let config = Mutex::new(config);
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
    create_system_tablespace(&mut m, PAGES).await.unwrap();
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

async fn start(db: &NewDb) -> Engine {
    set_redo_verify(false);
    let lock_sys = LockSys::with_lock_wait_timeout(None);
    let io = memory_env(&[(0, PAGES)], 400, None, Some(lock_sys));
    let mut m = io.mtr().await.unwrap();
    for (no, bytes) in db {
        m.page_create(0, *no).await.unwrap().write_bytes(0, bytes);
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
    if ddl == Ddl::Truncate {
        e.table_truncate(T).await.unwrap();
        return;
    }
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    match ddl {
        Ddl::Drop => trx.table_drop(T).await.unwrap(),
        Ddl::Truncate => unreachable!(),
        Ddl::Rename => trx.table_rename(T, NEW_T).await.unwrap(),
        Ddl::CreateIndex => {
            let mut index = trx.index_schema_create("new", T).await.unwrap();
            index.add_col("b", 0).unwrap();
            trx.index_create(&index).await.unwrap();
        }
        Ddl::DropIndex => {
            trx.index_drop(index_id(e, "by_b").await).await.unwrap();
        }
    }
    trx.commit().await.unwrap();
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

// -------------------------------------------------------------------
// Somebody opens a table meanwhile.
// -------------------------------------------------------------------

/// The table to open.
#[derive(Clone, Copy, Debug)]
enum Key {
    Name(&'static str),
    Id(TableId),
}

/// Opens the table and reads its rows. While it is open, nobody drops it.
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
                let dict = &e.srv().unwrap().dict;
                let table = dict.table_get_on_id_in_cache(c.table_id().0);
                assert!(table.is_some(), "{NOT_KEPT}");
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

/// The background task that drops the queued tables.
async fn drop_queued(e: Engine) {
    for _ in 0..4 {
        pause(1_000).await;
        e.srv().unwrap().drop_tables_in_background().await.unwrap();
    }
}

async fn check_opened(e: &Engine, ddl: Ddl) {
    let left = e.srv().unwrap().drop_tables_in_background().await;
    assert_eq!(left.unwrap(), 0);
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

/// The table was in use when it was dropped. Others open it again, while the
/// background task looks whether it can drop it (tables B-6).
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
/// with the id `old` finds all rows or gives an error.
async fn read_during_truncate(e: Engine, old: TableId) {
    for _ in 0..3 {
        pause(1_500).await;
        let trx = begin(&e).await;
        {
            let mut c = e.open_table(T, Some(&trx)).await.unwrap();
            let is_old = c.table_id() == old;
            pause(1_000).await;
            match read(&mut c).await {
                Ok(rows) if is_old => {
                    assert_eq!(rows, old_rows(), "{WRONG_ROWS}")
                }
                Err(e) if is_old => {
                    assert_eq!(e, DbErr::TableNotFound, "{WRONG_ROWS}")
                }
                r => assert_eq!(r.unwrap(), [], "{WRONG_ROWS}"),
            }
        }
        trx.commit().await.unwrap();
    }
}

/// Others open and read the table while it is truncated, and another table
/// gets its pages. Whoever has opened it before sees all rows or gets an error
/// (transactions T-R14).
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
        let in_u = fill_u(&e).await;
        finish(tasks).await;
        let left = e.srv().unwrap().drop_tables_in_background().await;
        assert_eq!(left.unwrap(), 0);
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
/// dropped (transactions T-L12). Nobody has it open. The drop is put off until
/// the end of the waits, nobody waits for ever, and no lock stays.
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
        pause(3_000).await;
        run_ddl(&e, Ddl::Drop).await;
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
fn planted_purge_of_an_old_table_is_found() {
    let test = concat!(module_path!(), "::purge_meets_ddl");
    assert_bug_is_found(test, PURGE_KEEPS_TABLE, ANY_FAILURE);
}

#[test]
fn planted_late_count_is_found() {
    let test = concat!(module_path!(), "::opens_meet_ddl");
    assert_bug_is_found(test, COUNTED_LATE, NOT_KEPT);
}

#[test]
fn planted_late_count_of_a_queued_table_is_found() {
    let test =
        concat!(module_path!(), "::opens_meet_the_drop_of_a_queued_table");
    assert_bug_is_found(test, COUNTED_LATE, NOT_KEPT);
}

#[test]
fn planted_read_of_a_truncated_table_is_found() {
    let test = concat!(module_path!(), "::reads_meet_a_truncate");
    assert_bug_is_found(test, TRUNCATE_OVERLOOKED, WRONG_ROWS);
}

#[test]
fn planted_drop_during_a_cascade_is_found() {
    let test = concat!(module_path!(), "::cascades_meet_ddl");
    assert_bug_is_found(test, CHECKS_OVERLOOKED, ANY_FAILURE);
}

#[test]
fn planted_drop_during_a_wait_is_found() {
    let test = concat!(module_path!(), "::table_locks_meet_a_drop");
    let message = "removing a waiting lock of a dropped table";
    assert_bug_is_found(test, WAIT_UNCOUNTED, message);
}

#[test]
fn planted_statements_at_the_same_time_are_found() {
    let test =
        concat!(module_path!(), "::statements_of_a_transaction_take_turns");
    assert_bug_is_found(test, NO_TURNS, WRONG_ROWS);
}
