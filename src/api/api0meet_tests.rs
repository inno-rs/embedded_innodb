//! Sessions that meet: statements against the DDL of others, and statements
//! that fail in the middle.

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use rstest::rstest;
use tokio::{sync::oneshot, task::JoinHandle};

use super::{
    api0eng::{STATUS_VARIABLES, status_value},
    api0lsn_tests::config_in,
    *,
};
use crate::{
    btr::btr0btr::{btr_get_size, btr_validate_index},
    buf::pool::BufferPool,
    dict::dict0crea::{FkAction, ForeignKeySpec},
    fsp::fsp0fsp::fsp_validate,
    fut::fut0fut::waiting,
    row::row0test::scan,
    srv::srv0engine::Srv,
    tests::{
        test0event::{
            DdlCommitted, NextIndex, NoDuplicateFound, PurgeHasTable, Recorder,
        },
        test0fsync::FsyncCounter,
        test0locks::add_foreign_key,
        test0rules::{Plant, plant},
    },
};

#[cfg(target_os = "linux")]
use crate::tests::test0sim_ddl::nothing_left;

/// A row of a table of [`create`].
pub(super) type Row = (u32, u32, usize);

pub(super) async fn start(dir: &std::path::Path) -> Engine {
    let e = Engine::startup(config_in(dir), Some("Barracuda")).await.unwrap();
    e.srv().unwrap().wait_for_recovered_rollback().await.unwrap();
    e
}

pub(super) async fn begin(e: &Engine) -> Trx {
    e.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
}

/// `CREATE TABLE <name> (a INT UNSIGNED PRIMARY KEY, b INT UNSIGNED,
/// v BLOB, KEY by_b (b))` with the rows (i, i, 0) for each i below `n`.
/// `unique`: whether `by_b` is.
pub(super) async fn create(e: &Engine, name: &str, unique: bool, n: u32) {
    e.database_create("db").await.ok();
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema(name, unique)).await.unwrap();
    trx.commit().await.unwrap();
    let trx = begin(e).await;
    for i in 0..n {
        insert(e, &trx, name, (i, i, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();
}

/// The table of [`create`].
pub(super) fn schema(name: &str, unique: bool) -> TableSchema {
    let mut s = TableSchema::new(name, TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    s.add_blob_col("v").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    {
        let mut by_b = s.add_index("by_b").unwrap();
        by_b.add_col("b", 0).unwrap();
        if unique {
            by_b.set_unique();
        }
    }
    s
}

fn fill(t: &mut Tuple, (a, b, len): Row) {
    t.write_u32(0, a).unwrap();
    t.write_u32(1, b).unwrap();
    t.col_set_value(2, Some(&vec![a as u8; len])).unwrap();
}

pub(super) async fn insert(
    e: &Engine,
    trx: &Trx,
    name: &str,
    row: Row,
) -> Result<()> {
    insert_with(&mut e.open_table(name, Some(trx)).await?, row).await
}

/// Without a lock of its own: the insert takes it.
pub(super) async fn insert_with(c: &mut Cursor<'_>, row: Row) -> Result<()> {
    let mut t = c.clust_read_tuple_create();
    fill(&mut t, row);
    c.insert_row(&t).await
}

/// Positions `c` on the row with the key `a`, and locks it.
pub(super) async fn find(c: &mut Cursor<'_>, a: u32) -> Result<()> {
    c.lock(LckMode::Ix).await?;
    c.set_lock_mode(LckMode::X).await?;
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, a)?;
    c.set_match_mode(MatchMode::Exact);
    c.moveto(&key, SrchMode::Ge).await.into_result().map(drop)
}

/// Changes `a` and `b` of the row with the key `from`.
pub(super) async fn update_with(
    c: &mut Cursor<'_>,
    from: u32,
    (a, b): (u32, u32),
) -> Result<()> {
    find(c, from).await?;
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await?;
    let mut new = c.clust_read_tuple_create();
    c.read_row(&mut new).await?;
    new.write_u32(0, a)?;
    new.write_u32(1, b)?;
    c.update_row(&old, &new).await
}

pub(super) async fn delete_with(c: &mut Cursor<'_>, a: u32) -> Result<()> {
    find(c, a).await?;
    c.delete_row().await
}

pub(super) fn row_of(t: &Tuple) -> Row {
    let (a, b) =
        (t.read_u32(0).unwrap().unwrap(), t.read_u32(1).unwrap().unwrap());
    (a, b, t.col_get_value(2).unwrap().map_or(0, <[u8]>::len))
}

/// The rows for a new transaction. The trees and the tablespace are valid,
/// and every index has the same rows.
pub(super) async fn rows(e: &Engine, name: &str) -> Vec<Row> {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(name).await.unwrap().0;
    let table = srv.adapters.row_env().table(id).unwrap();
    let trx = begin(e).await;
    let mut all = Vec::new();
    for index in &table.indexes {
        let mut m = srv.io.mtr().await.unwrap();
        btr_validate_index(&mut m, &index.def).await.unwrap();
        m.commit().await.unwrap();
        let c = e.open_table(name, Some(&trx)).await.unwrap();
        let index = index.dict.name.to_string();
        let mut c = c.open_index_using_name(&index).await.unwrap();
        c.set_cluster_access();
        let mut found = Vec::new();
        let mut t = c.clust_read_tuple_create();
        let mut r = c.first().await;
        while r.is_ok() {
            c.read_row(&mut t).await.unwrap();
            let v = t.col_get_value(2).unwrap().unwrap_or_default();
            let row = row_of(&t);
            assert!(v.windows(2).all(|w| w[0] == w[1]), "{row:?}");
            found.push(row);
            r = c.next().await;
        }
        assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
        found.sort();
        all.push(found);
    }
    trx.commit().await.unwrap();
    let mut m = srv.io.mtr().await.unwrap();
    waiting(&mut m, |io| fsp_validate(io, table.dict.space)).await.unwrap();
    m.commit().await.unwrap();
    let first = all.swap_remove(0);
    assert!(all.iter().all(|i| *i == first), "{first:?} {all:?}");
    first
}

/// Waits until `gone` says that the files of a dropped database are gone. If the
/// background task looks for dropped tables just after the commit, it deletes
/// them, and the DROP doesn't wait for it.
pub(super) async fn files_gone(e: &Engine, gone: impl Fn() -> bool) {
    let all = async {
        while !gone() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), all)
        .await
        .expect("the file of a dropped table is still there");
    // The directory above is synced after that.
    drop(e.srv().unwrap().dict.freeing().await);
}

/// Whether `task` waits for a lock, as number `n` of those who do. Else it
/// has ended.
pub(super) async fn waits<T>(
    e: &Engine,
    task: &JoinHandle<T>,
    n: usize,
) -> bool {
    let locks = &e.srv().unwrap().lock_sys;
    while !task.is_finished() {
        if locks.n_suspended() == n {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    false
}

pub(super) async fn index_id(e: &Engine, table: &str, index: &str) -> IndexId {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap().0;
    let t = srv.dict.table_get_on_id_in_cache(id).unwrap();
    let index = t.indexes.iter().find(|i| i.name == index).unwrap();
    IndexId(id << 32 | index.id)
}

pub(super) async fn ddl(e: &Engine) -> Trx {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx
}

/// Row `(20, 20)` is inserted, or row 5 is changed or deleted.
async fn change(e: &Engine, trx: &Trx, what: &str) -> Result<()> {
    change_with(&mut e.open_table("db/t", Some(trx)).await?, what).await
}

async fn change_with(c: &mut Cursor<'_>, what: &str) -> Result<()> {
    match what {
        "insert" => insert_with(c, (20, 20, 0)).await,
        "update" => update_with(c, 5, (5, 50)).await,
        _ => delete_with(c, 5).await,
    }
}

/// [`change`] in a task and a transaction of its own.
fn changes(e: &Engine, what: &'static str) -> JoinHandle<Result<()>> {
    let e = e.clone();
    tokio::spawn(async move {
        let trx = begin(&e).await;
        change(&e, &trx, what).await?;
        trx.commit().await
    })
}

/// [`change`] with a cursor that is open already, once the sender says so. The
/// transaction then commits or rolls back.
async fn changes_later(
    e: &Engine,
    what: &'static str,
    commit: bool,
) -> (oneshot::Sender<()>, JoinHandle<Result<()>>) {
    let (go, wait) = oneshot::channel();
    let (opened, is_open) = oneshot::channel();
    let e = e.clone();
    let task = tokio::spawn(async move {
        let trx = begin(&e).await;
        let r = {
            let mut c = e.open_table("db/t", Some(&trx)).await?;
            opened.send(()).unwrap();
            wait.await.unwrap();
            change_with(&mut c, what).await
        };
        if commit {
            trx.commit().await?
        } else {
            trx.rollback().await?
        }
        r
    });
    is_open.await.unwrap();
    (go, task)
}

/// The rows (i, i) below 10, after [`change`].
fn changed(what: &str) -> Vec<Row> {
    let mut rows: Vec<Row> = (0..10).map(|i| (i, i, 0)).collect();
    match what {
        "insert" => rows.push((20, 20, 0)),
        "update" => rows[5].1 = 50,
        _ => drop(rows.remove(5)),
    }
    rows
}

/// Drops `by_b` of `db/t` in a task.
async fn drops(e: &Engine) -> JoinHandle<Result<()>> {
    let id = index_id(e, "db/t", "by_b").await;
    let e = e.clone();
    tokio::spawn(async move {
        let d = ddl(&e).await;
        d.index_drop(id).await?;
        d.commit().await
    })
}

pub(super) async fn n_indexes(e: &Engine) -> usize {
    let id = e.table_get_id("db/t").await.unwrap().0;
    let srv = e.srv().unwrap();
    srv.dict.table_get_on_id_in_cache(id).unwrap().indexes.len()
}

/// A change is about to write into the index that is dropped (tables A4).
/// The drop waits until the transaction has ended.
#[rstest]
#[tokio::test]
async fn an_index_drop_waits_for_a_running_change(
    #[values("insert", "update", "delete")] what: &'static str,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let stopped = events.pause_at(|i: &NextIndex| i.pos > 0);
    let task = changes(&e, what);
    let stopped = stopped.reached().await;
    let dropping = drops(&e).await;
    assert!(waits(&e, &dropping, 1).await);
    drop(stopped);
    task.await.unwrap().unwrap();
    dropping.await.unwrap().unwrap();
    assert_eq!(n_indexes(&e).await, 1);
    assert_eq!(rows(&e, "db/t").await, changed(what));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Purge is about to remove the entries of a row, and holds no lock. The
/// drop gets the schema latch only after that.
#[tokio::test]
async fn an_index_drop_waits_for_purge() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let id = e.table_get_id("db/t").await.unwrap().0;
    let dropping = drops(&e);
    let stopped = events.pause_at(move |p: &PurgeHasTable| p.table == id);
    changes(&e, "delete").await.unwrap().unwrap();
    e.srv().unwrap().wake_purge();
    let stopped = stopped.reached().await;
    let dropping = dropping.await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!dropping.is_finished());
    assert_eq!(n_indexes(&e).await, 2);
    drop(stopped);
    dropping.await.unwrap().unwrap();
    assert_eq!(rows(&e, "db/t").await, changed("delete"));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The same for a DROP TABLE and a TRUNCATE. Purge keeps the schema latch while
/// it works on a record (`row_purge_parse_undo_rec`), so nobody frees the
/// trees under it.
#[rstest]
#[tokio::test]
async fn a_drop_or_truncate_waits_for_purge(
    #[values(true, false)] is_dropped: bool,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let id = e.table_get_id("db/t").await.unwrap().0;
    let stopped = events.pause_at(move |p: &PurgeHasTable| p.table == id);
    changes(&e, "delete").await.unwrap().unwrap();
    e.srv().unwrap().wake_purge();
    let stopped = stopped.reached().await;
    let e2 = e.clone();
    let ending = tokio::spawn(async move {
        if is_dropped {
            let d = ddl(&e2).await;
            d.table_drop("db/t").await?;
            d.commit().await
        } else {
            e2.table_truncate("db/t").await.map(drop)
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!ending.is_finished());
    drop(stopped);
    ending.await.unwrap().unwrap();
    if !is_dropped {
        assert!(rows(&e, "db/t").await.is_empty());
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction that has changed the table stays open, and the drop gives
/// up. The index is as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_drop_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    let idle = begin(&e).await;
    change(&e, &idle, "insert").await.unwrap();
    let r = drops(&e).await.await.unwrap();
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    assert_eq!(n_indexes(&e).await, 2);
    idle.commit().await.unwrap();
    changes(&e, "update").await.unwrap().unwrap();
    let mut want = changed("update");
    want.push((20, 20, 0));
    assert_eq!(rows(&e, "db/t").await, want);
    drops(&e).await.await.unwrap().unwrap();
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// While a drop waits, the transaction that it waits for runs another
/// statement and commits: the schema latch is free. Others may drop the
/// index or the table before the first one goes on.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_index_drop_is_in_nobodys_way(
    #[values("", "index", "table")] also: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let idle = begin(&e).await;
    change(&e, &idle, "insert").await.unwrap();
    let first = drops(&e).await;
    assert!(waits(&e, &first, 1).await);
    let mut second = None;
    if also == "index" {
        let task = drops(&e).await;
        assert!(waits(&e, &task, 2).await);
        second = Some(task);
    } else if also == "table" {
        let e2 = e.clone();
        let task = tokio::spawn(async move {
            let d = ddl(&e2).await;
            let r = d.table_drop("db/t").await;
            match r {
                Ok(()) => d.commit().await,
                Err(_) => d.rollback().await.and(r),
            }
        });
        assert!(waits(&e, &task, 2).await);
        second = Some(task);
    }
    idle.schema_lock_shared().await.unwrap();
    idle.schema_unlock().await.unwrap();
    change(&e, &idle, "delete").await.unwrap();
    idle.commit().await.unwrap();
    let first = first.await.unwrap();
    if also == "table" {
        first.unwrap();
        second.unwrap().await.unwrap().unwrap();
        assert!(e.table_get_id("db/t").await.is_err());
        return e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    first.unwrap();
    if let Some(task) = second {
        let r = task.await.unwrap();
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    }
    let mut want = changed("delete");
    want.push((20, 20, 0));
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The transaction of the drop has changed the table itself. It waits for
/// others only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_drop_after_own_changes() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let other = begin(&e).await;
    change(&e, &other, "delete").await.unwrap();
    let id = index_id(&e, "db/t", "by_b").await;
    let e2 = e.clone();
    let task = tokio::spawn(async move {
        let d = begin(&e2).await;
        change(&e2, &d, "insert").await?;
        d.schema_lock_exclusive().await?;
        d.index_drop(id).await?;
        d.commit().await
    });
    assert!(waits(&e, &task, 1).await);
    other.commit().await.unwrap();
    task.await.unwrap().unwrap();
    let mut want = changed("delete");
    want.push((20, 20, 0));
    assert_eq!(rows(&e, "db/t").await, want);
    assert_eq!(n_indexes(&e).await, 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A change with a cursor from before a DROP INDEX waits for the end of its
/// transaction. If that rolls back, the change is in the index.
#[rstest]
#[tokio::test]
async fn a_change_waits_for_the_end_of_an_index_drop(
    #[values("insert", "update", "delete")] what: &'static str,
    #[values(true, false)] commit: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let (go, task) = changes_later(&e, what, true).await;
    let d = ddl(&e).await;
    d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
    d.schema_unlock().await.unwrap();
    go.send(()).unwrap();
    assert!(waits(&e, &task, 1).await);
    if commit {
        d.commit().await.unwrap();
    } else {
        d.rollback().await.unwrap();
    }
    task.await.unwrap().unwrap();
    while e.srv().unwrap().dict.has_dropped_indexes() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(n_indexes(&e).await, if commit { 1 } else { 2 });
    assert_eq!(rows(&e, "db/t").await, changed(what));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The same for TRUNCATE, which commits before the table has its new id. The
/// change then fails, because nobody could undo it under the old id.
#[rstest]
#[tokio::test]
async fn a_change_waits_for_the_end_of_a_truncate(
    #[values(true, false)] file_per_table: bool,
    #[values(true, false)] commit: bool,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.cfg_set("file_per_table", CfgValue::Bool(file_per_table)).unwrap();
    create(&e, "db/t", false, 10).await;
    let (go, task) = changes_later(&e, "insert", commit).await;
    let committed = events.pause_at(|_: &DdlCommitted| true);
    let e2 = e.clone();
    let truncate =
        tokio::spawn(async move { e2.table_truncate("db/t").await });
    let committed = committed.reached().await;
    go.send(()).unwrap();
    assert!(waits(&e, &task, 1).await);
    drop(committed);
    truncate.await.unwrap().unwrap();
    let r = task.await.unwrap();
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    assert_eq!(rows(&e, "db/t").await, []);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Somebody waits for a lock on a table behind a TRUNCATE. The lock is then on
/// the table of now, so that another one has to wait for its end.
#[rstest]
#[tokio::test]
async fn a_lock_waits_for_the_end_of_a_truncate(
    #[values(true, false)] by_id: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let id = e.table_get_id("db/t").await.unwrap();
    let holder = begin(&e).await;
    insert(&e, &holder, "db/t", (50, 50, 0)).await.unwrap();
    let e2 = e.clone();
    let truncate =
        tokio::spawn(async move { e2.table_truncate("db/t").await });
    assert!(waits(&e, &truncate, 1).await);
    let trx = Arc::new(begin(&e).await);
    let (e2, trx2) = (e.clone(), trx.clone());
    let locks = tokio::spawn(async move {
        if by_id {
            return trx2.table_lock(id, LckMode::Ix).await;
        }
        let mut c = e2.open_table("db/t", Some(&trx2)).await?;
        c.lock(LckMode::Ix).await
    });
    assert!(waits(&e, &locks, 2).await);
    holder.commit().await.unwrap();
    truncate.await.unwrap().unwrap();
    locks.await.unwrap().unwrap();
    let e2 = e.clone();
    let other = tokio::spawn(async move {
        let trx = begin(&e2).await;
        let mut c = e2.open_table("db/t", Some(&trx)).await?;
        c.lock(LckMode::X).await?;
        drop(c);
        trx.commit().await
    });
    assert!(waits(&e, &other, 1).await, "the lock is on the old table");
    Arc::into_inner(trx).unwrap().commit().await.unwrap();
    other.await.unwrap().unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// An index is dropped while a cursor stands on it, and its pages are used
/// for something else (tables A4). The cursor gets an error.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_on_a_dropped_index(#[values(true, false)] reuse: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 3000).await;
    let trx = begin(&e).await;
    let mut c = {
        let c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.open_index_using_name("by_b").await.unwrap()
    };
    c.set_cluster_access();
    c.first().await.unwrap();
    for _ in 0..200 {
        c.next().await.unwrap();
    }
    let d = ddl(&e).await;
    d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
    d.commit().await.unwrap();
    if reuse {
        let other = begin(&e).await;
        for i in 5000..8000 {
            insert(&e, &other, "db/t", (i, 1, 40)).await.unwrap();
        }
        other.commit().await.unwrap();
    }
    let mut t = c.clust_read_tuple_create();
    let mut n = 200;
    let end = loop {
        if let Err(e) = c.next().await {
            break e.code();
        }
        n += 1;
        match c.read_row(&mut t).await {
            Ok(()) => assert_eq!(row_of(&t), (n, n, 0)),
            Err(e) => break e.code(),
        }
    };
    assert_eq!((end, n), (DbErr::TableNotFound, 200));
    drop(c);
    trx.commit().await.unwrap();
    rows(&e, "db/t").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Changes with a cursor that was opened before one of the indexes was
/// dropped, whose pages belong to another index now (tables A4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_with_a_cursor_from_before_an_index_drop() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 1000).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let d = ddl(&e).await;
    d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
    let mut idx = d.index_schema_create("new", "db/t").await.unwrap();
    idx.add_col("b", 0).unwrap();
    d.index_create(&idx).await.unwrap();
    d.commit().await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut t = c.clust_read_tuple_create();
    for i in 2000..2500 {
        fill(&mut t, (i, i, 0));
        c.insert_row(&t).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await.len(), 1500);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The process dies around a rename (tables C6). The start gives the table
/// back its old name if the rename wasn't committed. The table can be used.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_around_a_rename(#[values(true, false)] committed: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 0).await;
    let d = ddl(&e).await;
    d.table_rename("db/t", "db/n").await.unwrap();
    d.schema_unlock().await.unwrap();
    let mut open = None;
    if committed {
        d.commit().await.unwrap();
    } else {
        // Its commit writes the log, and with it what `d` did.
        let other = begin(&e).await;
        insert(&e, &other, "db/u", (1, 1, 0)).await.unwrap();
        other.commit().await.unwrap();
        open = Some(d);
    }
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(open);
    let (name, gone) =
        if committed { ("db/n", "db/t") } else { ("db/t", "db/n") };
    let mut want: Vec<Row> = (0..10).map(|i| (i, i, 0)).collect();
    // The second start is one after a clean shutdown.
    for a in [100, 101] {
        let e = start(dir.path()).await;
        assert_eq!(rows(&e, name).await, want);
        let r = e.table_get_id(gone).await;
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
        let trx = begin(&e).await;
        insert(&e, &trx, name, (a, a, 0)).await.unwrap();
        trx.commit().await.unwrap();
        want.push((a, a, 0));
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// The table can be renamed again after a rename that a crash undid (tables
/// C6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_after_an_undone_one() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let d = ddl(&e).await;
    d.table_rename("db/t", "db/n").await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(d);
    let e = start(dir.path()).await;
    let d = ddl(&e).await;
    d.table_rename("db/t", "db/n").await.unwrap();
    d.commit().await.unwrap();
    assert_eq!(rows(&e, "db/n").await.len(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A table can be renamed to a name without a database. Its file is then in
/// the data directory itself, where a start after a crash has to find it,
/// because committed rows may only be in the log.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_after_a_rename_out_of_the_database(
    #[values(true, false)] committed: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let d = ddl(&e).await;
    d.table_rename("db/t", "n").await.unwrap();
    let mut open = None;
    if committed {
        d.commit().await.unwrap();
        assert!(dir.path().join("n.ibd").exists());
        let trx = begin(&e).await;
        insert(&e, &trx, "n", (10, 10, 0)).await.unwrap();
        trx.commit().await.unwrap();
    } else {
        open = Some(d);
    }
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(open);
    let e = start(dir.path()).await;
    let (name, n) = if committed { ("n", 11) } else { ("db/t", 10) };
    assert_eq!(rows(&e, name).await.len(), n);
    assert!(dir.path().join(format!("{name}.ibd")).exists());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Each start syncs the directories of all databases, because an engine that
/// was killed may have changed a name and not have come to the sync. `DROP
/// DATABASE` syncs the data directory when the database has left it. If the
/// fsync of a directory fails, the shutdown repeats it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_start_and_a_database_drop_sync_directories() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let e = start(home).await;
    create(&e, "db/t", false, 0).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let io = FsyncCounter::default();
    let mut c = config_in(home);
    super::api0eng::settings_from_env(&mut c).unwrap();
    let s = super::api0eng::srv_startup(&c, 1).unwrap();
    let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
    c.mark_started();
    let inner = super::api0eng::EngineInner {
        config: parking_lot::Mutex::new(c).into(),
        srv: Some(srv),
    };
    let e = Engine { inner: std::sync::Arc::new(inner) };
    let db = home.join("db");
    // The data files, then the log files.
    assert_eq!(io.dir_syncs(), [home, &db, home]);
    // A commit syncs none.
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (1, 1, 0)).await.unwrap();
    trx.commit().await.unwrap();
    assert!(io.dir_syncs().is_empty());
    e.database_drop("db").await.unwrap();
    files_gone(&e, || !db.exists()).await;
    assert_eq!(io.dir_syncs(), [&*db, home]);
    // The shutdown repeats what has failed.
    e.database_create("n").await.unwrap();
    e.database_create("o").await.unwrap();
    create(&e, "o/t", false, 0).await;
    io.fail(Some("sync_dir /n"));
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("o/t", "n/t").await.unwrap();
    trx.commit().await.unwrap();
    io.fail(None);
    io.dir_syncs();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert_eq!(io.dir_syncs(), [home.join("n"), home.join("o")]);
}

/// The status variables of calls that are pending, and of a full log buffer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_calls_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let io = FsyncCounter::default();
    let mut c = config_in(dir.path());
    c.set_int("log_buffer_size", 256 << 10).unwrap();
    super::api0eng::settings_from_env(&mut c).unwrap();
    let s = super::api0eng::srv_startup(&c, 1).unwrap();
    let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
    c.mark_started();
    let inner = super::api0eng::EngineInner {
        config: parking_lot::Mutex::new(c).into(),
        srv: Some(srv.clone()),
    };
    let e = Engine { inner: std::sync::Arc::new(inner) };
    let status = |name: &str| status_value(&srv, name);
    // Waits until each of `names` is at least 1, and lets the calls go on.
    let pending = async |names: &[&str]| {
        for name in names {
            let end = Instant::now() + Duration::from_secs(60);
            while status(name) == 0 {
                assert!(Instant::now() < end, "{name} is 0");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        io.hold(None);
    };

    // The first access to the table reads its pages.
    let trx = begin(&e).await;
    io.hold(Some("read"));
    let insert_one = insert(&e, &trx, "db/t", (0, 0, 0));
    let (r, ()) = tokio::join!(insert_one, pending(&["read_req_pending"]));
    r.unwrap();
    io.hold(Some("write"));
    let names = ["log_write_req_pending", "write_req_pending"];
    let (r, ()) = tokio::join!(trx.commit(), pending(&names));
    r.unwrap();
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (1, 1, 1)).await.unwrap();
    io.hold(Some("fsync"));
    let names = ["log_fsync_req_pending", "fsync_req_pending"];
    let (r, ()) = tokio::join!(trx.commit(), pending(&names));
    r.unwrap();

    // While no log can be written, the buffer runs full.
    let trx = begin(&e).await;
    io.hold(Some("write"));
    let inserts = async {
        for n in 2..1000 {
            insert(&e, &trx, "db/t", (n, n, 400)).await.unwrap();
        }
    };
    tokio::join!(inserts, pending(&["log_buffer_slot_waits"]));
    trx.commit().await.unwrap();

    // Pages of a data file.
    let fil = srv.stack.pool.fil();
    for (what, n) in
        [("write", &fil.pending_writes), ("fsync", &*fil.pending_fsyncs)]
    {
        io.hold(Some(what));
        let flush = srv.stack.pool.flush_all();
        let seen = async {
            let end = Instant::now() + Duration::from_secs(60);
            while n.load(Ordering::Relaxed) == 0 {
                assert!(Instant::now() < end, "no {what} is pending");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            io.hold(None);
        };
        let (r, ()) = tokio::join!(flush, seen);
        r.unwrap();
        // For the next turn.
        let trx = begin(&e).await;
        insert(&e, &trx, "db/t", (5000, 0, 0)).await.ok();
        trx.commit().await.unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    for name in STATUS_VARIABLES.iter().filter(|n| n.contains("pending")) {
        assert_eq!(status(name), 0, "{name}");
    }
}

pub(super) async fn delete(
    e: &Engine,
    trx: &Trx,
    name: &str,
    a: u32,
) -> Result<()> {
    delete_with(&mut e.open_table(name, Some(trx)).await?, a).await
}

/// `ALTER TABLE <child> ADD FOREIGN KEY (b) REFERENCES db/p (a) ON DELETE
/// CASCADE ON UPDATE CASCADE`, for which the API has no call.
pub(super) async fn cascade(e: &Engine, child: &str) {
    foreign_key(e, child, &["b"], &["a"]).await;
}

/// The same with `RESTRICT`.
pub(super) async fn restrict(e: &Engine, child: &str) {
    constraint(e, child, "p", (&["b"], &["a"]), FkAction::Restrict).await;
}

/// `CASCADE` from the columns `cols` to `parent_cols`.
pub(super) async fn foreign_key(
    e: &Engine,
    child: &str,
    cols: &[&str],
    parent_cols: &[&str],
) {
    constraint(e, child, "p", (cols, parent_cols), FkAction::Cascade).await;
}

/// From columns of `child` to some of the table `parent` in its database.
pub(super) async fn constraint(
    e: &Engine,
    child: &str,
    parent: &str,
    (cols, parent_cols): (&[&str], &[&str]),
    action: FkAction,
) {
    let mut spec = ForeignKeySpec::new(cols, parent, parent_cols);
    spec.on_delete = action;
    spec.on_update = action;
    add_foreign_key(e, child, spec).await;
}

/// A table is renamed while a foreign key check on it, or on another table
/// before it, waits for a lock (transactions T-S15). The check goes on with it
/// under its new name.
#[rstest]
#[case::child("delete", "db/c", "db/c")]
#[case::next_child("delete", "db/c", "db/d")]
#[case::updated_child("update", "db/c", "db/c")]
#[case::updated_next_child("update", "db/c", "db/d")]
#[case::parent("insert", "db/p", "db/p")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_during_a_foreign_key_check(
    #[case] what: &'static str,
    #[case] locked: &'static str,
    #[case] renamed: &'static str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    for name in ["db/p", "db/c", "db/d"] {
        create(&e, name, false, 10).await;
    }
    cascade(&e, "db/c").await;
    cascade(&e, "db/d").await;
    let holder = begin(&e).await;
    find(&mut e.open_table(locked, Some(&holder)).await.unwrap(), 5)
        .await
        .unwrap();
    let e2 = e.clone();
    let task = tokio::spawn(async move {
        let trx = begin(&e2).await;
        let r = match what {
            "insert" => insert(&e2, &trx, "db/c", (50, 5, 0)).await,
            "update" => update(&e2, &trx, "db/p", 5, (50, 5)).await,
            _ => delete(&e2, &trx, "db/p", 5).await,
        };
        trx.commit().await.unwrap();
        r
    });
    assert!(waits(&e, &task, 1).await);
    let d = ddl(&e).await;
    d.table_rename(renamed, "db/new").await.unwrap();
    d.commit().await.unwrap();
    assert!(!task.is_finished());
    holder.commit().await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(20), task).await;
    r.expect("hangs").unwrap().unwrap();
    for name in ["db/p", "db/c", "db/d"] {
        let now = if name == renamed { "db/new" } else { name };
        let mut want: Vec<Row> = (0..10).map(|i| (i, i, 0)).collect();
        match (what, name) {
            ("insert", "db/c") => want.push((50, 5, 0)),
            ("update", "db/p") => {
                want.remove(5);
                want.push((50, 5, 0));
            }
            ("update", _) => want[5].1 = 50,
            ("delete", _) => drop(want.remove(5)),
            _ => {}
        }
        assert_eq!(rows(&e, now).await, want, "{name}");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The child, or its database, is dropped while the delete of a parent waits
/// for a lock on a row of the child (tables A13, A14). The drop waits for the
/// delete, which has a lock on the parent.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drop_during_a_cascade(#[values(false, true)] database: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    cascade(&e, "db/c").await;
    let holder = begin(&e).await;
    find(&mut e.open_table("db/c", Some(&holder)).await.unwrap(), 5)
        .await
        .unwrap();
    let e2 = e.clone();
    let task = tokio::spawn(async move {
        let trx = begin(&e2).await;
        let r = delete(&e2, &trx, "db/p", 5).await;
        trx.commit().await.unwrap();
        r
    });
    assert!(waits(&e, &task, 1).await);
    let e2 = e.clone();
    let mut drop = tokio::spawn(async move {
        if database {
            return e2.database_drop("db").await;
        }
        let d = ddl(&e2).await;
        d.table_drop("db/c").await?;
        d.commit().await
    });
    let early = Duration::from_millis(1500);
    let early = tokio::time::timeout(early, &mut drop).await;
    assert!(early.is_err(), "the drop doesn't wait: {early:?}");
    assert!(!task.is_finished());
    holder.commit().await.unwrap();
    let ends = async { (task.await.unwrap(), drop.await.unwrap()) };
    let ends = tokio::time::timeout(Duration::from_secs(20), ends).await;
    let (deleted, dropped) = ends.expect("hangs");
    deleted.unwrap();
    dropped.unwrap();
    let r = e.table_get_id("db/c").await;
    assert_eq!(r.unwrap_err(), DbErr::TableNotFound);
    if database {
        let r = e.table_get_id("db/p").await;
        assert_eq!(r.unwrap_err(), DbErr::TableNotFound);
    } else {
        assert_eq!(rows(&e, "db/p").await.len(), 9);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

pub(super) async fn update(
    e: &Engine,
    trx: &Trx,
    name: &str,
    from: u32,
    to: (u32, u32),
) -> Result<()> {
    update_with(&mut e.open_table(name, Some(trx)).await?, from, to).await
}

/// A change waits for a lock on the table, and its holder renames
/// the table (tables A3).
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_waits_for_a_rename(
    #[values("insert", "update", "delete")] what: &'static str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let d = begin(&e).await;
    let mut lock = e.open_table("db/t", Some(&d)).await.unwrap();
    lock.lock(LckMode::X).await.unwrap();
    let e2 = e.clone();
    let task = tokio::spawn(async move {
        let trx = begin(&e2).await;
        let r = change(&e2, &trx, what).await;
        trx.commit().await.unwrap();
        r
    });
    assert!(waits(&e, &task, 1).await);
    drop(lock);
    d.schema_lock_exclusive().await.unwrap();
    d.table_rename("db/t", "db/n").await.unwrap();
    d.commit().await.unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(rows(&e, "db/n").await, changed(what));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A DDL waits for a lock on its table. Meanwhile that table is renamed, and
/// another one gets its name (tables A18). A statement with a name works on
/// the table that has it now. The cursor's table is another one, unless it was
/// only truncated.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ddl_waits_while_its_table_is_replaced(
    #[values("cursor", "cursor_again", "truncate", "index")]
    what: &'static str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/other", false, 3).await;
    let holder = begin(&e).await;
    insert(&e, &holder, "db/t", (20, 20, 0)).await.unwrap();
    let e2 = e.clone();
    let task = tokio::spawn(async move {
        if what == "truncate" {
            return e2.table_truncate("db/t").await.map(drop);
        }
        let trx = ddl(&e2).await;
        let r = if what != "index" {
            let c = e2.open_table("db/t", Some(&trx)).await.unwrap();
            c.truncate().await.map(drop)
        } else {
            let mut i = trx.index_schema_create("new", "db/t").await.unwrap();
            i.add_col("b", 0).unwrap();
            trx.index_create(&i).await.map(drop)
        };
        trx.commit().await.unwrap();
        r
    });
    assert!(waits(&e, &task, 1).await);
    if what == "cursor_again" {
        let e2 = e.clone();
        let truncate =
            tokio::spawn(async move { e2.table_truncate("db/t").await });
        assert!(waits(&e, &truncate, 2).await);
        holder.commit().await.unwrap();
        truncate.await.unwrap().unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(rows(&e, "db/t").await, []);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        return;
    }
    let d = ddl(&e).await;
    d.table_rename("db/t", "db/old").await.unwrap();
    d.table_rename("db/other", "db/t").await.unwrap();
    d.commit().await.unwrap();
    holder.commit().await.unwrap();

    let r = task.await.unwrap();
    let n = rows(&e, "db/t").await.len();
    if what == "cursor" {
        assert_eq!((r.unwrap_err().code(), n), (DbErr::TableNotFound, 3));
    } else {
        r.unwrap();
        assert_eq!(n, if what == "truncate" { 0 } else { 3 });
        assert_eq!(n_indexes(&e).await, if what == "index" { 3 } else { 2 });
    }
    assert_eq!(rows(&e, "db/old").await.len(), 11);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `DROP DATABASE` doesn't wait for a handle that is open (tables A25). The
/// file of that table and the directory stay until the handle is closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_drop_with_an_open_handle() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    for name in ["db/a", "db/b", "db/c"] {
        create(&e, name, false, 10).await;
    }
    let trx = begin(&e).await;
    let mut c = e.open_table("db/b", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    e.database_drop("db").await.unwrap();
    let db = dir.path().join("db");
    let n_files = || std::fs::read_dir(&db).unwrap().count();
    files_gone(&e, || n_files() < 2).await;
    assert_eq!(n_files(), 1);
    let mut n = 1;
    while c.next().await.is_ok() {
        n += 1;
    }
    assert_eq!(n, 10);
    drop(c);
    trx.commit().await.unwrap();
    let gone = async {
        while db.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), gone).await.unwrap();
    for name in ["db/a", "db/b", "db/c"] {
        assert!(e.table_get_id(name).await.is_err());
        create(&e, name, false, 5).await;
        assert_eq!(rows(&e, name).await.len(), 5);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `CREATE TABLE` in a database that has just been dropped (tables A26). While
/// a cursor has a table of it open, its directory stays, with the file, and the
/// new table can use it. Without a cursor the directory is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_is_created_in_a_database_that_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let new = async || {
        let trx = ddl(&e).await;
        let mut s = TableSchema::new("db/new", TblFmt::Dynamic, 0).unwrap();
        s.add_u32_col("a").unwrap();
        let r = trx.table_create(&s).await;
        trx.rollback().await.unwrap();
        r
    };
    for name in ["db/a", "db/b"] {
        create(&e, name, false, 10).await;
    }
    e.database_drop("db").await.unwrap();
    assert_eq!(new().await.unwrap_err(), DbErr::TablespaceDeleted);
    for name in ["db/a", "db/b"] {
        create(&e, name, false, 10).await;
    }
    let c = e.open_table("db/b", None).await.unwrap();
    e.database_drop("db").await.unwrap();
    new().await.unwrap();
    create(&e, "db/new", false, 10).await;
    drop(c);
    let gone = async || {
        while dir.path().join("db/b.ibd").exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), gone()).await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start(dir.path()).await;
    for name in ["db/a", "db/b"] {
        assert!(e.table_get_id(name).await.is_err());
    }
    assert_eq!(rows(&e, "db/new").await.len(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The handle of a DDL that has failed, or has committed by itself, goes on
/// with rows, and the process dies (between N2). Recovery undoes the rows and
/// drops no table.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_in_the_rows_after_a_ddl(
    #[values("rename", "drop index")] what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 10).await;
    let d = ddl(&e).await;
    if what == "rename" {
        d.table_rename("db/t", "db/u").await.unwrap_err();
    } else {
        let id = index_id(&e, "db/t", "by_b").await;
        d.index_drop(id).await.unwrap();
    }
    d.schema_unlock().await.unwrap();
    if d.state() == TrxState::NotStarted {
        d.start(TrxLevel::RepeatableRead).await.unwrap();
    }
    for name in ["db/t", "db/u"] {
        insert(&e, &d, name, (50, 50, 0)).await.unwrap();
        delete(&e, &d, name, 5).await.unwrap();
    }
    // Its commit writes the log, and with it what `d` did.
    let other = begin(&e).await;
    insert(&e, &other, "db/u", (60, 60, 0)).await.unwrap();
    other.commit().await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(d);
    let e = start(dir.path()).await;
    assert_eq!(rows(&e, "db/t").await.len(), 10);
    assert_eq!(rows(&e, "db/u").await.len(), 11);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The system tablespace, which has a fixed size, is full: no undo page and
/// no value has room (T-C19, T-S5). The statement is undone, and the
/// transaction can go on or roll back.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_system_tablespace(#[values(true, false)] commit: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_text("data_file_path", "ibdata1:10M").unwrap();
    let e = Engine::startup(c.clone(), Some("Barracuda")).await.unwrap();
    create(&e, "db/t", false, 100).await;
    e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
    create(&e, "db/s", false, 2).await;
    // Large values, then small ones, until nothing fits.
    let trx = begin(&e).await;
    let mut kept = vec![(0, 0, 0), (1, 1, 0)];
    let mut a = 10;
    for len in [1_000_000, 100_000, 9_000, 4_000] {
        loop {
            match insert(&e, &trx, "db/s", (a, a, len)).await {
                Ok(()) => kept.push((a, a, len)),
                Err(e) => {
                    assert_eq!(e.code(), DbErr::OutOfFileSpace);
                    break;
                }
            }
            a += 1;
        }
    }
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/s").await, kept);
    // Now the undo log of a transaction that changes another tablespace.
    let trx = begin(&e).await;
    let mut want: Vec<Row> = (0..100).map(|i| (i, i, 0)).collect();
    let mut failed = 0;
    for i in 0..3000 {
        let a = i % 100;
        match update(&e, &trx, "db/t", a, (a, i + 1000)).await {
            Ok(()) => want[a as usize].1 = i + 1000,
            Err(e) => {
                assert_eq!(e.code(), DbErr::OutOfFileSpace);
                failed += 1;
                if failed == 20 {
                    break;
                }
            }
        }
    }
    assert_eq!(failed, 20);
    if commit {
        trx.commit().await.unwrap();
    } else {
        trx.rollback().await.unwrap();
        want = (0..100).map(|i| (i, i, 0)).collect();
    }
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    assert_eq!(rows(&e, "db/t").await, want);
    assert_eq!(rows(&e, "db/s").await, kept);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The system tablespace is full, and does not grow by itself. A second data
/// file in the configuration gives it room (log F5).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_data_file_makes_room_in_a_full_tablespace() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_text("data_file_path", "ibdata1:10M").unwrap();
    let e = Engine::startup(c.clone(), Some("Barracuda")).await.unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
    create(&e, "db/s", false, 2).await;
    let mut kept = vec![(0, 0, 0), (1, 1, 0)];
    let mut a = 10;
    let trx = begin(&e).await;
    let full =
        async |e: &Engine, trx: &Trx, kept: &mut Vec<Row>, a: &mut u32| {
            for len in [100_000, 9_000, 4_000] {
                loop {
                    *a += 1;
                    match insert(e, trx, "db/s", (*a, *a, len)).await {
                        Ok(()) => kept.push((*a, *a, len)),
                        Err(e) => {
                            assert_eq!(e.code(), DbErr::OutOfFileSpace);
                            break;
                        }
                    }
                }
            }
        };
    full(&e, &trx, &mut kept, &mut a).await;
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    let old: i64 = kept.iter().map(|r| r.2 as i64).sum();
    c.set_text("data_file_path", "ibdata1:10M;ibdata2:4M").unwrap();
    for start in 0..2 {
        let e = Engine::startup(c.clone(), Some("Barracuda")).await.unwrap();
        assert_eq!(rows(&e, "db/s").await, kept);
        let trx = begin(&e).await;
        full(&e, &trx, &mut kept, &mut a).await;
        trx.commit().await.unwrap();
        let new = kept.iter().map(|r| r.2 as i64).sum::<i64>() - old;
        assert!(new > 2_000_000, "start {start}: {new} new bytes");
        let srv = e.srv().unwrap().clone();
        let mut m = srv.io.mtr().await.unwrap();
        waiting(&mut m, |io| fsp_validate(io, 0)).await.unwrap();
        m.commit().await.unwrap();
        drop(m);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// A transaction has made rows shorter, others have used their room, and the
/// system tablespace is full. The rollback has to split the pages (T-S5), for
/// which it may use the extents that others can't have.
#[rstest]
#[case(None)]
#[should_panic(expected = "DB_OUT_OF_FILE_SPACE")]
#[case(Some(Plant::UndoWithoutReserve))]
#[tokio::test]
async fn a_rollback_needs_pages_in_a_full_tablespace(
    #[case] bug: Option<Plant>,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_text("data_file_path", "ibdata1:20M").unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
    create(&e, "db/s", false, 0).await;
    create(&e, "db/full", false, 0).await;
    let trx = begin(&e).await;
    let mut want: Vec<Row> = (0..100).map(|i| (10 * i, i, 1500)).collect();
    for row in &want {
        insert(&e, &trx, "db/s", *row).await.unwrap();
    }
    trx.commit().await.unwrap();
    // Few enough that no page gets so empty that it is merged.
    let shorter = begin(&e).await;
    for (a, b, _) in want.iter().filter(|r| r.0 % 30 == 0) {
        let mut c = e.open_table("db/s", Some(&shorter)).await.unwrap();
        find(&mut c, *a).await.unwrap();
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await.unwrap();
        let mut new = c.clust_read_tuple_create();
        fill(&mut new, (*a, *b, 0));
        c.update_row(&old, &new).await.unwrap();
    }
    let trx = begin(&e).await;
    for i in 0..100 {
        let row = (10 * i + 5, 1000 + i, 450);
        insert(&e, &trx, "db/s", row).await.unwrap();
        want.push(row);
    }
    let mut a = 0;
    for len in [1_000_000, 100_000, 9_000, 4_000] {
        while insert(&e, &trx, "db/full", (a, a, len)).await.is_ok() {
            a += 1;
        }
    }
    trx.commit().await.unwrap();
    want.sort();
    let leaves = async || {
        let srv = e.srv().unwrap();
        let id = e.table_get_id("db/s").await.unwrap().0;
        let table = srv.adapters.row_env().table(id).unwrap();
        let mut m = srv.io.mtr().await.unwrap();
        let index = &table.indexes[0].def;
        let n = btr_get_size(&mut m, index, true).await.unwrap();
        m.commit().await.unwrap();
        n
    };
    let before = leaves().await;
    plant(bug);
    let r = shorter.rollback().await;
    plant(None);
    r.unwrap();
    let after = leaves().await;
    assert!(after > before, "{after} leaves, {before} before");
    assert_eq!(rows(&e, "db/s").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Two inserts have both found no entry with their key in a unique index,
/// and purge removes the deleted one that carries their locks (T-L8). Only
/// one of them gets through.
#[tokio::test]
async fn two_inserts_of_a_key_that_is_purged() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", true, 3).await;
    let old = begin(&e).await;
    e.open_table("db/t", Some(&old)).await.unwrap().first().await.unwrap();
    let trx = begin(&e).await;
    update(&e, &trx, "db/t", 1, (1, 50)).await.unwrap();
    trx.commit().await.unwrap();

    let mut tasks = Vec::new();
    let mut stopped = Vec::new();
    for a in [10, 11] {
        let trx = begin(&e).await;
        let checked = events.pause_at(|_: &NoDuplicateFound| true);
        let e2 = e.clone();
        tasks.push(tokio::spawn(async move {
            insert(&e2, &trx, "db/t", (a, 1, 0)).await?;
            trx.commit().await
        }));
        stopped.push(checked.reached().await);
    }
    assert_ne!(stopped[0].trx, stopped[1].trx);
    old.commit().await.unwrap();
    let srv = e.srv().unwrap().clone();
    srv.wake_purge();
    let id = e.table_get_id("db/t").await.unwrap().0;
    let by_b = &srv.row_table(id).unwrap().indexes[1];
    while scan(&mut srv.io.mtr().await.unwrap(), by_b).await.len() > 3 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    drop(stopped);
    let mut errors = Vec::new();
    for task in tasks {
        errors.extend(task.await.unwrap().err());
    }
    assert_eq!(errors, [DbErr::Deadlock]);
    assert_eq!(rows(&e, "db/t").await.len(), 4);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The columns of `db/w`, without its key and its last one.
const COLS: usize = 18;

fn fill_long(t: &mut Tuple, v: u8, n: u32) {
    t.write_u32(0, 1).unwrap();
    for i in 1..=COLS {
        t.col_set_value(i, Some(&[v; 2000])).unwrap();
    }
    t.write_u32(COLS + 1, n).unwrap();
}

/// Creates `db/w` with one row. It has many long columns, each with an index,
/// so that the undo log record of a change of all of them needs more than a
/// page. The database `db` exists.
pub(crate) async fn create_long_row(e: &Engine) {
    let d = ddl(e).await;
    let mut s = TableSchema::new("db/w", TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    for i in 0..COLS {
        s.add_blob_col(&format!("v{i}")).unwrap();
    }
    s.add_u32_col("n").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    for i in 0..COLS {
        let mut by_v = s.add_index(&format!("by_v{i}")).unwrap();
        by_v.add_col(&format!("v{i}"), 767).unwrap();
    }
    d.table_create(&s).await.unwrap();
    d.commit().await.unwrap();
    let trx = begin(e).await;
    {
        let mut c = e.open_table("db/w", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut t = c.clust_read_tuple_create();
        fill_long(&mut t, 0, 0);
        c.insert_row(&t).await.unwrap();
    }
    trx.commit().await.unwrap();
}

/// Changes the row of [`create_long_row`]. Only a new `v`, which has an
/// index, needs the long record.
pub(crate) async fn change_long_row(
    e: &Engine,
    trx: &Trx,
    v: u8,
    n: u32,
) -> Result<()> {
    let mut c = e.open_table("db/w", Some(trx)).await?;
    find(&mut c, 1).await?;
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await?;
    let mut new = c.clust_read_tuple_create();
    fill_long(&mut new, v, n);
    c.update_row(&old, &new).await
}

/// The undo log record of a change that needs more than a page (between
/// N10). The statement fails, and the earlier ones can be undone.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_record_that_is_too_big(
    #[values("commit", "rollback", "crash")] end: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.database_create("db").await.unwrap();
    create_long_row(&e).await;
    let trx = begin(&e).await;
    change_long_row(&e, &trx, 0, 1).await.unwrap();
    let r = change_long_row(&e, &trx, 1, 2).await;
    assert_eq!(r.unwrap_err().code(), DbErr::TooBigRecord);
    if end == "crash" {
        // Its commits write the log, and with it what `trx` did.
        create(&e, "db/other", false, 1).await;
    } else {
        change_long_row(&e, &trx, 0, 3).await.unwrap();
    }
    let e = match end {
        "commit" => {
            trx.commit().await.unwrap();
            e
        }
        "rollback" => {
            trx.rollback().await.unwrap();
            e
        }
        _ => {
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            drop(trx);
            start(dir.path()).await
        }
    };
    let trx = begin(&e).await;
    {
        let mut c = e.open_table("db/w", Some(&trx)).await.unwrap();
        c.first().await.unwrap();
        let mut t = c.clust_read_tuple_create();
        c.read_row(&mut t).await.unwrap();
        for i in 1..=COLS {
            assert_eq!(t.col_get_value(i).unwrap(), Some(&[0; 2000][..]));
        }
        let n = if end == "commit" { 3 } else { 0 };
        assert_eq!(t.read_u32(COLS + 1).unwrap(), Some(n));
    }
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A statement that has changed the clustered index times out in the check
/// of a unique one (T-S8). Only it is undone.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timeout_in_the_middle_of_a_statement(
    #[values("insert", "update", "key")] what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", true, 10).await;
    let holder = begin(&e).await;
    insert(&e, &holder, "db/t", (70, 70, 0)).await.unwrap();
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    e.cfg_set("rollback_on_timeout", CfgValue::Bool(false)).unwrap();
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (20, 20, 9000)).await.unwrap();
    let r = match what {
        "insert" => insert(&e, &trx, "db/t", (30, 70, 9000)).await,
        "update" => update(&e, &trx, "db/t", 20, (20, 70)).await,
        _ => update(&e, &trx, "db/t", 20, (21, 70)).await,
    };
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    // The earlier statement is still there, with its lock.
    let e2 = e.clone();
    let other = tokio::spawn(async move {
        let trx = begin(&e2).await;
        let r = insert(&e2, &trx, "db/t", (20, 0, 0)).await;
        trx.rollback().await.unwrap();
        r
    });
    assert!(waits(&e, &other, 1).await);
    insert(&e, &trx, "db/t", (30, 30, 0)).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(other.await.unwrap().unwrap_err(), DbErr::DuplicateKey);
    holder.rollback().await.unwrap();
    let mut want: Vec<Row> = (0..10).map(|i| (i, i, 0)).collect();
    want.extend([(20, 20, 9000), (30, 30, 0)]);
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Purge removes the old entries from an index that was added when they had
/// a history already (T-P17).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purge_knows_a_new_index() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 50).await;
    let old = begin(&e).await;
    e.open_table("db/t", Some(&old)).await.unwrap().first().await.unwrap();
    let change = async |by: u32| {
        let trx = begin(&e).await;
        for a in 0..40 {
            update(&e, &trx, "db/t", a, (a, a + by)).await.unwrap();
        }
        trx.commit().await.unwrap();
    };
    change(1000).await;
    let d = ddl(&e).await;
    let mut idx = d.index_schema_create("new", "db/t").await.unwrap();
    idx.add_col("b", 0).unwrap();
    d.index_create(&idx).await.unwrap();
    d.commit().await.unwrap();
    change(2000).await;
    let trx = begin(&e).await;
    for a in 0..10 {
        delete(&e, &trx, "db/t", a).await.unwrap();
    }
    trx.commit().await.unwrap();
    let srv = e.srv().unwrap().clone();
    let id = e.table_get_id("db/t").await.unwrap().0;
    let table = srv.row_table(id).unwrap();
    let entries = async || {
        let mut n = Vec::new();
        for i in &table.indexes {
            n.push(scan(&mut srv.io.mtr().await.unwrap(), i).await.len());
        }
        n
    };
    assert_eq!(table.indexes.len(), 3);
    assert!(entries().await[2] > 50);
    old.commit().await.unwrap();
    srv.wake_purge();
    tokio::time::timeout(Duration::from_secs(20), async {
        while entries().await != [40; 3] {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("purge leaves entries");
    assert_eq!(rows(&e, "db/t").await.len(), 40);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The key of a row with a large value changes, which passes the value on
/// to a new record (T-X4, trees I10).
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_moves_to_another_key(
    #[values("commit", "rollback", "savepoint", "crash")] end: &str,
    #[values(1, 2, 3)] times: u32,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    create(&e, "db/t", false, 3).await;
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (10, 10, 50_000)).await.unwrap();
    trx.commit().await.unwrap();
    let trx = begin(&e).await;
    trx.savepoint_take(b"s").await.unwrap();
    // The last time back to the first key.
    let keys = [10, 11, if times == 2 { 10 } else { 12 }, 10];
    for i in 0..times as usize {
        update(&e, &trx, "db/t", keys[i], (keys[i + 1], 10)).await.unwrap();
    }
    let mut key = 10;
    match end {
        "commit" => {
            trx.commit().await.unwrap();
            key = keys[times as usize];
        }
        "rollback" => trx.rollback().await.unwrap(),
        "savepoint" => {
            trx.savepoint_rollback(Some(b"s")).await.unwrap();
            trx.commit().await.unwrap();
        }
        _ => {
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            drop(trx);
            e = start(dir.path()).await;
        }
    }
    e.srv().unwrap().wake_purge();
    let check = async |e: &Engine| {
        let trx = begin(e).await;
        let mut c = {
            let c = e.open_table("db/t", Some(&trx)).await.unwrap();
            c.open_index_using_name("by_b").await.unwrap()
        };
        c.set_cluster_access();
        let mut t = c.clust_read_tuple_create();
        c.last().await.unwrap();
        c.read_row(&mut t).await.unwrap();
        assert_eq!(row_of(&t), (key, 10, 50_000));
        assert!(t.col_get_value(2).unwrap().unwrap().iter().all(|b| *b == 10));
        drop(c);
        trx.commit().await.unwrap();
    };
    check(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    // Purge is done, and what it has freed is used again.
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (4, 4, 200_000)).await.unwrap();
    trx.commit().await.unwrap();
    check(&e).await;
    let trx = begin(&e).await;
    delete(&e, &trx, "db/t", key).await.unwrap();
    trx.commit().await.unwrap();
    let left = rows(&e, "db/t").await;
    assert_eq!(left, [(0, 0, 0), (1, 1, 0), (2, 2, 0), (4, 4, 200_000)]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor takes no transaction of another engine (tables G4). Its writes
/// would have no undo log in the engine of the cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transaction_of_another_engine_is_refused() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let (a, b) = (start(dirs[0].path()).await, start(dirs[1].path()).await);
    create(&a, "db/t", false, 1).await;
    create(&b, "db/t", false, 1).await;
    let trx = begin(&a).await;
    // With its latch, `b` would be opened without a latch at all.
    for exclusive in [false, true] {
        if exclusive {
            trx.schema_lock_exclusive().await.unwrap();
        }
        let r = b.open_table("db/t", Some(&trx)).await;
        assert_eq!(r.err().unwrap(), DbErr::InvalidInput);
        let mut c = b.open_table("db/t", None).await.unwrap();
        assert_eq!(c.attach_trx(&trx).unwrap_err(), DbErr::InvalidInput);
        assert_eq!(
            insert_with(&mut c, (9, 9, 0)).await.unwrap_err(),
            DbErr::Error
        );
    }
    trx.rollback().await.unwrap();
    assert_eq!(rows(&b, "db/t").await.len(), 1);
    for e in [a, b] {
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// A cursor is open on a table that is truncated, and another table gets the
/// pages (transactions T-R14). The cursor finds neither the old rows nor those
/// of the other table, but the new row.
#[rstest]
#[tokio::test]
async fn a_reader_meets_a_truncate(
    #[values(true, false)] file_per_table: bool,
    #[values("PRIMARY", "by_b")] index: &str,
    #[values(1, 2)] before: u32,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set("file_per_table", CfgValue::Bool(file_per_table)).unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    for i in 0..before {
        create(&e, &format!("db/before{i}"), false, 1).await;
    }
    create(&e, "db/t", false, 10).await;
    create(&e, "db/other", false, 0).await;
    // The new trees get these pages, and others can have the old ones.
    let d = ddl(&e).await;
    for i in 0..before {
        d.table_drop(&format!("db/before{i}")).await.unwrap();
    }
    d.commit().await.unwrap();

    let reader;
    let c = e.open_table("db/t", None).await.unwrap();
    let mut c = c.open_index_using_name(index).await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    let trx = begin(&e).await;
    for i in 0..40 {
        insert(&e, &trx, "db/other", (100 + i, i, 3_000)).await.unwrap();
    }
    insert(&e, &trx, "db/t", (7, 7, 0)).await.unwrap();
    trx.commit().await.unwrap();
    reader = begin(&e).await;
    c.attach_trx(&reader).unwrap();
    c.set_cluster_access();
    c.first().await.unwrap();
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    assert_eq!(row_of(&t), (7, 7, 0));
    assert_eq!(c.next().await.unwrap_err(), DbErr::EndOfIndex);
    drop(c);
    reader.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, [(7, 7, 0)]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor stands on a row when its table is truncated twice. It has lost its
/// position, but its copy of the row can be read, unless a part of the row was
/// in pages of its own. Then it reads and changes the new table.
#[rstest]
#[tokio::test]
async fn a_cursor_goes_on_after_a_truncate(
    #[values(true, false)] file_per_table: bool,
    #[values(10, 20_000)] len: usize,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set("file_per_table", CfgValue::Bool(file_per_table)).unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    for a in 1..4 {
        insert(&e, &trx, "db/t", (a, a, len)).await.unwrap();
    }
    trx.commit().await.unwrap();

    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    let id = e.table_truncate("db/t").await.unwrap();
    let mut t = c.clust_read_tuple_create();
    let r = c.read_row(&mut t).await;
    if len == 10 {
        r.unwrap();
        assert_eq!(row_of(&t), (1, 1, 10));
    } else {
        assert_eq!(r.unwrap_err(), DbErr::RecordNotFound);
    }
    assert_eq!(c.table_id(), id);
    assert_eq!(c.next().await.unwrap_err(), DbErr::RecordNotFound);
    assert_eq!(c.delete_row().await.unwrap_err(), DbErr::RecordNotFound);
    assert_eq!(c.first().await.unwrap_err(), DbErr::EndOfIndex);
    e.table_truncate("db/t").await.unwrap();
    for a in 5..8 {
        insert_with(&mut c, (a, a, len)).await.unwrap();
    }
    update_with(&mut c, 6, (6, 60)).await.unwrap();
    find(&mut c, 7).await.unwrap();
    c.delete_row().await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, [(5, 5, len), (6, 60, len)]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor has read a row before its table is truncated, and the new table
/// gets a row with the same key. The cursor doesn't change that one.
#[rstest]
#[tokio::test]
async fn a_row_from_before_a_truncate_is_no_position(
    #[values(true, false)] by_key: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (1, 1, 10)).await.unwrap();
    trx.commit().await.unwrap();

    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    if by_key {
        let mut key = c.clust_search_tuple_create();
        key.write_u32(0, 1).unwrap();
        c.set_match_mode(MatchMode::Exact);
        c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    } else {
        c.first().await.unwrap();
    }
    e.table_truncate("db/t").await.unwrap();
    let other = begin(&e).await;
    insert(&e, &other, "db/t", (1, 2, 20)).await.unwrap();
    other.commit().await.unwrap();

    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await.unwrap();
    assert_eq!(row_of(&old), (1, 1, 10));
    let mut new = c.clust_read_tuple_create();
    c.read_row(&mut new).await.unwrap();
    new.write_u32(1, 60).unwrap();
    let r = c.update_row(&old, &new).await;
    assert_eq!(r.unwrap_err(), DbErr::RecordNotFound);
    assert_eq!(c.delete_row().await.unwrap_err(), DbErr::RecordNotFound);
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, [(1, 2, 20)]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The program ends the runtime that has started the engine, and goes on with
/// another one (between N15). Calls fail then, or work, but none waits for
/// ever. The next start has all rows.
#[test]
fn the_engine_outlives_its_runtime() {
    let new_rt = || tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let first = new_rt();
    let e = first.block_on(async {
        let e = start(dir.path()).await;
        create(&e, "db/t", false, 1000).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        start(dir.path()).await
    });
    first.shutdown_background();
    let rows = async |e: &Engine| -> Result<usize> {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await?;
        let mut c = e.open_table("db/t", Some(&trx)).await?;
        let mut n = 0;
        let mut r = c.first().await;
        while r.is_ok() {
            n += 1;
            r = c.next().await;
        }
        match r {
            Err(e) if e.code() == DbErr::EndOfIndex => Ok(n),
            r => r.map(|_| n),
        }
    };
    new_rt().block_on(async {
        let limit = Duration::from_secs(60);
        for _ in 0..2 {
            let r = tokio::time::timeout(limit, rows(&e)).await;
            if let Ok(n) = r.expect("a read waits for ever") {
                assert_eq!(n, 1000);
            }
        }
        let end =
            tokio::time::timeout(limit, e.shutdown(ShutdownMode::Normal));
        let _ = end.await.expect("the shutdown waits for ever");
        let e = start(dir.path()).await;
        assert_eq!(rows(&e).await.unwrap(), 1000);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// The runtime ends while a commit waits for a write or an fsync of the log
/// (log A14). That commit is not acknowledged. Later ones work, or say that the
/// log can't be written any more. The next start has all that were
/// acknowledged.
#[rstest]
fn the_runtime_ends_in_a_log_write(
    #[values("write", "fsync")] held: &'static str,
) {
    let limit = Duration::from_secs(60);
    let new_rt = || tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let io = FsyncCounter::default();
    let first = new_rt();
    let (e, commit) = first.block_on(async {
        let e = Engine::startup_with_backend(
            config_in(dir.path()),
            Some("Barracuda"),
            None,
            io.backend(),
        );
        let e = e.await.unwrap();
        create(&e, "db/t", false, 10).await;
        let trx = begin(&e).await;
        insert(&e, &trx, "db/t", (10, 10, 0)).await.unwrap();
        io.hold(Some(held));
        let commit = tokio::spawn(trx.commit());
        while io.n_held() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        (e, commit)
    });
    // Its tasks are gone then, and the call that is held never goes on.
    first.shutdown_timeout(limit);
    io.hold(None);
    new_rt().block_on(async {
        assert!(commit.await.is_err(), "the commit was acknowledged");
        let next = async {
            let trx = e.trx_begin(TrxLevel::RepeatableRead).await?;
            insert(&e, &trx, "db/t", (11, 11, 0)).await?;
            trx.commit().await
        };
        let r = tokio::time::timeout(limit, next).await;
        let r = r.expect("a commit waits for ever").map_err(|e| e.code());
        assert!(matches!(r, Ok(()) | Err(DbErr::Error)), "{r:?}");
        drop(e);
        let e = tokio::time::timeout(limit, start(dir.path())).await.unwrap();
        let n = rows(&e, "db/t").await.len();
        assert!(n >= 10 + usize::from(r.is_ok()), "{n}");
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// The same during a batch of page writes: in the doublewrite buffer, in a file
/// or in an fsync. The pages stay dirty, because all batches run on the runtime
/// that has ended. So no checkpoint passes them, and none writes over their
/// copies.
#[rstest]
fn the_runtime_ends_in_a_page_write(
    #[values("write ibdata1", "write .ibd", "fsync .ibd")] held: &'static str,
) {
    let limit = Duration::from_secs(60);
    let new_rt = || tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let io = FsyncCounter::default();
    let first = new_rt();
    let e = first.block_on(async {
        let e = Engine::startup_with_backend(
            config_in(dir.path()),
            Some("Barracuda"),
            None,
            io.backend(),
        );
        let e = e.await.unwrap();
        create(&e, "db/t", false, 300).await;
        // So that one batch writes all the pages.
        let srv = e.srv().unwrap().clone();
        let pool = &srv.stack.pool;
        srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
        let trx = begin(&e).await;
        insert(&e, &trx, "db/t", (300, 300, 0)).await.unwrap();
        trx.commit().await.unwrap();
        io.hold(Some(held));
        tokio::spawn(async move {
            crate::log::log0log::Preflush::flush_list(
                &srv.stack.pool,
                u64::MAX,
                true,
            )
            .await
        });
        while io.n_held() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        e
    });
    // Its tasks are gone then, and the call that is held never goes on.
    first.shutdown_timeout(limit);
    io.hold(None);
    new_rt().block_on(async {
        let srv = e.srv().unwrap().clone();
        let old = srv.log.last_checkpoint_lsn();
        let pool = &srv.stack.pool;
        let checkpoint = srv.log.make_checkpoint_at(pool, None, true);
        let r = tokio::time::timeout(limit, checkpoint).await;
        r.expect("a checkpoint waits for ever").unwrap_err();
        assert_eq!(srv.log.last_checkpoint_lsn(), old);
        drop((e, srv));
        let e = tokio::time::timeout(limit, start(dir.path())).await.unwrap();
        assert_eq!(rows(&e, "db/t").await.len(), 301);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// The rows of `by_v` in order, up to an error. Each has the number that it
/// should have.
async fn read_by_v(e: &Engine) -> (u32, Result<()>) {
    let mut n = 0;
    let r = async {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await?;
        let c = e.open_table("db/t", Some(&trx)).await?;
        let mut c = c.open_index_using_name("by_v").await?;
        let mut t = c.sec_read_tuple_create();
        c.first().await?;
        loop {
            c.read_row(&mut t).await?;
            let v = t.col_get_value(1)?.unwrap();
            let v = std::str::from_utf8(&v[..8]).unwrap().parse::<u32>();
            assert_eq!(v, Ok(n), "a row is missing");
            n += 1;
            t.clear();
            c.next().await?;
        }
    };
    let r = r.await;
    (n, r)
}

/// A leaf has been read and is latched, and the entries that the insert buffer
/// has for it are being merged. Then the caller of the read is dropped, or the
/// runtime ends. Nobody gets the leaf without the entries.
#[rstest]
fn a_merge_loses_its_reader(
    #[values("caller", "runtime")] ends: &'static str,
) {
    const N: u32 = 12_000;
    let limit = Duration::from_secs(60);
    let new_rt = || tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let io = FsyncCounter::default();
    let start = async |level| {
        let mut cfg = config_in(dir.path());
        cfg.set_int("force_recovery", level).unwrap();
        cfg.set_int("buffer_pool_size", 5 << 20).unwrap();
        let (format, io) = (Some("Barracuda"), io.backend());
        Engine::startup_with_backend(cfg, format, None, io).await.unwrap()
    };
    let first = new_rt();
    let (e, reader) = first.block_on(async {
        // Level 2 merges nothing in the background, which could empty the insert
        // buffer. A new database ignores it.
        let e = start(0).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        let e = start(2).await;
        e.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
        e.database_create("db").await.unwrap();
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
        s.add_u32_col("id").unwrap();
        s.add_varchar_col("v", 400).unwrap();
        {
            let mut pk = s.add_index("PRIMARY").unwrap();
            pk.add_col("id", 0).unwrap();
            pk.set_clustered();
        }
        s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
        trx.table_create(&s).await.unwrap();
        trx.commit().await.unwrap();
        let trx = begin(&e).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        for i in 0..N {
            let v = format!("{:08}{}", i * 7919 % N, "x".repeat(300));
            row.clear();
            row.write_u32(0, i).unwrap();
            row.col_set_value(1, Some(v.as_bytes())).unwrap();
            c.insert_row(&row).await.unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();
        e.shutdown(ShutdownMode::NoIbufmergePurge).await.unwrap();

        let e = start(2).await;
        let srv = e.srv().unwrap().clone();
        assert!(!srv.ibuf.data().empty);
        e.open_table("db/t", None).await.unwrap();
        io.hold(Some("read ibdata1"));
        // No page of the insert buffer may be in the pool.
        let pool = &srv.stack.pool;
        srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
        pool.ensure_free(usize::MAX).await.unwrap();
        let other = e.clone();
        io.page_reads();
        let reader = tokio::spawn(async move { read_by_v(&other).await });
        // Until the reader has a leaf, and that one waits for its merge.
        let (mut n_reads, mut still) = (0, 0);
        while still < 200 {
            assert!(!reader.is_finished(), "no merge");
            tokio::time::sleep(Duration::from_millis(1)).await;
            let n = io.page_reads().len();
            n_reads += n;
            let waits = n == 0 && n_reads > 0 && io.n_held() > 0;
            still = if waits { still + 1 } else { 0 };
        }
        (e, reader)
    });
    let next = if ends == "caller" {
        reader.abort();
        first
    } else {
        first.shutdown_timeout(limit);
        new_rt()
    };
    next.block_on(async {
        assert!(reader.await.is_err());
        io.hold(None);
        let r = tokio::time::timeout(limit, read_by_v(&e)).await;
        let (n, r) = r.expect("a reader waits for ever");
        let code = r.unwrap_err().code();
        if ends == "caller" {
            assert_eq!((n, code), (N, DbErr::EndOfIndex));
        } else {
            assert_eq!(code, DbErr::Error);
        }
        drop(e);
        let e = tokio::time::timeout(limit, start(0)).await.unwrap();
        let (n, r) = read_by_v(&e).await;
        assert_eq!((n, r.unwrap_err().code()), (N, DbErr::EndOfIndex));
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// The runtime ends while a transaction is open, so nothing rolls it back
/// (between N18). Once the engine is dropped, the same process can open the
/// database again, and that start does it.
#[rstest]
fn the_engine_is_freed_without_its_runtime(
    #[values("insert", "wait", "cursor", "ddl")] what: &'static str,
) {
    let limit = Duration::from_secs(60);
    let new_rt = || tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let first = new_rt();
    let (e, trx) = first.block_on(async {
        let e = start(dir.path()).await;
        create(&e, "db/t", false, 10).await;
        let trx = begin(&e).await;
        insert(&e, &trx, "db/t", (10, 10, 0)).await.unwrap();
        (e, trx)
    });
    let mut cursor = None;
    first.block_on(async {
        match what {
            "wait" => {
                let other = e.clone();
                let task = tokio::spawn(async move {
                    let trx = begin(&other).await;
                    insert(&other, &trx, "db/t", (11, 11, 0)).await?;
                    insert(&other, &trx, "db/t", (10, 11, 0)).await
                });
                assert!(waits(&e, &task, 1).await);
            }
            "cursor" => {
                let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
                c.set_lock_mode(LckMode::X).await.unwrap();
                c.first().await.unwrap();
                cursor = Some(c);
            }
            "ddl" => {
                trx.schema_lock_exclusive().await.unwrap();
                trx.table_create(&schema("db/new", false)).await.unwrap();
            }
            _ => {}
        }
    });
    let srv = std::sync::Arc::downgrade(e.srv().unwrap());
    let log = std::sync::Arc::downgrade(&e.srv().unwrap().log);
    first.shutdown_timeout(limit);
    drop(cursor);
    drop(trx);
    drop(e);
    assert_eq!((srv.strong_count(), log.strong_count()), (0, 0));
    new_rt().block_on(async {
        let e = tokio::time::timeout(limit, start(dir.path())).await.unwrap();
        assert_eq!(rows(&e, "db/t").await.len(), 10);
        assert!(e.open_table("db/new", None).await.is_err());
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// After DROP INDEX and TRUNCATE, new rows have nothing to do with the dropped
/// index. It stayed in the definition of the table, with its root page in the
/// old file, and that page was the root of the next index in the new file. So
/// the rollback of the row (1, 2) removed the entry of the row (2, 1) there.
#[cfg(target_os = "linux")]
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_truncate_forgets_dropped_indexes(
    #[values(true, false)] own_file: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.cfg_set("file_per_table", CfgValue::Bool(own_file)).unwrap();
    create(&e, "db/d", false, 300).await;
    // Purge finds the old rows only after the TRUNCATE.
    let reader = begin(&e).await;
    let mut c = e.open_table("db/d", Some(&reader)).await.unwrap();
    c.first().await.unwrap();
    let trx = begin(&e).await;
    for a in 0..100 {
        delete(&e, &trx, "db/d", a).await.unwrap();
    }
    trx.commit().await.unwrap();

    // The second transaction waits for the latch before the background task
    // does, which frees the index. So the TRUNCATE comes first.
    let drops = begin(&e).await;
    drops.schema_lock_exclusive().await.unwrap();
    let by_b = index_id(&e, "db/d", "by_b").await;
    drops.index_drop(by_b).await.unwrap();
    // A commit without the latch leaves the index in the cache.
    drops.schema_unlock().await.unwrap();
    let trx = begin(&e).await;
    let (latch, ()) = tokio::join!(trx.schema_lock_exclusive(), async {
        drops.commit().await.unwrap();
    });
    latch.unwrap();
    let table = e.open_table("db/d", Some(&trx)).await.unwrap();
    table.truncate().await.unwrap();
    let mut by_ab = trx.index_schema_create("by_ab", "db/d").await.unwrap();
    by_ab.add_col("a", 0).unwrap();
    by_ab.add_col("b", 0).unwrap();
    trx.index_create(&by_ab).await.unwrap();
    insert(&e, &trx, "db/d", (2, 1, 0)).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    insert(&e, &trx, "db/d", (1, 2, 0)).await.unwrap();
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    let table = e.open_table("db/d", Some(&trx)).await.unwrap();
    let mut by_ab = table.open_index_using_name("by_ab").await.unwrap();
    by_ab.first().await.expect("the rollback removed the entry of (2, 1)");
    drop((table, by_ab));
    trx.commit().await.unwrap();

    drop(c);
    reader.commit().await.unwrap();
    // The same rows in all indexes, and the tree of `by_b` is freed.
    assert_eq!(rows(&e, "db/d").await, [(2, 1, 0)]);
    nothing_left(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The engine takes a dropped index out of the cache while another transaction
/// has dropped its table and not committed yet (tables A34). Purge still finds
/// the table, or the deleted rows would stay for ever after the rollback. An
/// open cursor still counts, too.
#[cfg(target_os = "linux")]
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_index_of_a_table_that_is_being_dropped(
    #[values(true, false)] own_file: bool,
    #[values(true, false)] undone: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.cfg_set("file_per_table", CfgValue::Bool(own_file)).unwrap();
    create(&e, "db/d", false, 300).await;
    let srv = e.srv().unwrap();
    let id = e.table_get_id("db/d").await.unwrap().0;
    let shared = srv.dict.table_get_on_id_in_cache(id).unwrap().shared.clone();
    // Purge comes to the deleted rows only after the DROP TABLE.
    let reader = begin(&e).await;
    let mut c = e.open_table("db/d", Some(&reader)).await.unwrap();
    c.first().await.unwrap();
    let open = e.open_table("db/d", None).await.unwrap();
    let trx = begin(&e).await;
    for a in 0..100 {
        delete(&e, &trx, "db/d", a).await.unwrap();
    }
    trx.commit().await.unwrap();

    // As in `a_truncate_forgets_dropped_indexes`, the DROP TABLE comes before
    // the background task.
    let drops = begin(&e).await;
    drops.schema_lock_exclusive().await.unwrap();
    let by_b = index_id(&e, "db/d", "by_b").await;
    drops.index_drop(by_b).await.unwrap();
    drops.schema_unlock().await.unwrap();
    let trx = begin(&e).await;
    let (latch, ()) = tokio::join!(trx.schema_lock_exclusive(), async {
        drops.commit().await.unwrap();
    });
    latch.unwrap();
    trx.table_drop("db/d").await.unwrap();
    let cached = || {
        let t = srv.dict.table_get_on_id_in_cache(id);
        t.map(|t| t.indexes.len())
    };
    assert_eq!(cached(), Some(2));
    trx.schema_unlock().await.unwrap();
    let forgotten = async {
        while cached() == Some(2) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), forgotten).await.unwrap();
    assert_eq!(cached(), Some(1), "the table is gone before the commit");

    drop(c);
    reader.commit().await.unwrap();
    let mut purger = srv.row_env().purger();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    if undone {
        trx.rollback().await.unwrap();
        assert_eq!(rows(&e, "db/d").await.len(), 200);
        let t = srv.dict.table_get_on_id_in_cache(id).unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&t.shared, &shared),
            "the cursor doesn't count"
        );
    } else {
        trx.commit().await.unwrap();
    }
    drop(open);
    nothing_left(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The same transaction drops an index and then the table, and undoes only the
/// second one. Purge runs in between, and finds the table each time.
#[cfg(target_os = "linux")]
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undone_drop_after_the_drop_of_an_index(
    #[values(true, false)] own_file: bool,
    #[values("commit", "rollback", "drop again")] end: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.cfg_set("file_per_table", CfgValue::Bool(own_file)).unwrap();
    create(&e, "db/d", false, 300).await;
    let srv = e.srv().unwrap();
    let mut purger = srv.row_env().purger();
    // Purge comes to each half of the deleted rows at another time.
    let mut readers = Vec::new();
    for from in [0, 50] {
        let reader = begin(&e).await;
        let mut c = e.open_table("db/d", Some(&reader)).await.unwrap();
        c.first().await.unwrap();
        drop(c);
        readers.push(reader);
        let trx = begin(&e).await;
        for a in from..from + 50 {
            delete(&e, &trx, "db/d", a).await.unwrap();
        }
        trx.commit().await.unwrap();
    }
    let mut readers = readers.into_iter();

    let trx = ddl(&e).await;
    let by_b = index_id(&e, "db/d", "by_b").await;
    trx.index_drop(by_b).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    trx.table_drop("db/d").await.unwrap();
    // Purge needs the latch.
    trx.schema_unlock().await.unwrap();
    readers.next().unwrap().commit().await.unwrap();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    readers.next().unwrap().commit().await.unwrap();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    let left = match end {
        "commit" => {
            trx.commit().await.unwrap();
            1
        }
        "rollback" => {
            trx.rollback().await.unwrap();
            2
        }
        _ => {
            trx.schema_lock_exclusive().await.unwrap();
            trx.table_drop("db/d").await.unwrap();
            trx.commit().await.unwrap();
            0
        }
    };
    nothing_left(&e).await;
    if left > 0 {
        let id = e.table_get_id("db/d").await.unwrap().0;
        let t = srv.dict.table_get_on_id_in_cache(id).unwrap();
        assert_eq!(t.indexes.len(), left);
        // The same rows in all indexes.
        assert_eq!(rows(&e, "db/d").await.len(), 200);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
