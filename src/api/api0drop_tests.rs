//! DROP TABLE and DROP DATABASE: until the commit nothing is gone, and after it
//! the trees and files go once nobody has the table open.

use std::path::Path;
use std::time::Duration;

use rstest::rstest;

use super::{
    api0meet_tests::{
        begin, cascade, create, ddl, delete, insert, insert_with, rows, start,
        update,
    },
    *,
};
use crate::srv::Srv;

/// The number of files in database `db`.
fn n_files(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("db")).map_or(0, |d| d.count())
}

/// The number of rows under table id 0, which name what is left to do.
async fn n_left(srv: &Srv) -> usize {
    let g = srv.dict.mutex_enter().await;
    srv.loader().dropped_indexes(&g).await.unwrap().len()
}

/// Waits until nothing is left to do for dropped tables.
async fn all_freed(e: &Engine) {
    let srv = e.srv().unwrap();
    let freed = async {
        while n_left(srv).await > 0 || srv.dict.has_dropped_indexes() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), freed)
        .await
        .expect("something is left of a dropped table");
}

async fn not_found(e: &Engine, name: &str) {
    let r = e.table_get_id(name).await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound, "{name}");
}

/// With a file per table (`own`), or in the system tablespace.
async fn start_with(dir: &Path, own: bool) -> Engine {
    let e = start(dir).await;
    e.cfg_set("file_per_table", CfgValue::Bool(own)).unwrap();
    e
}

/// A transaction changes rows of two tables, drops both, creates one of them
/// again, and ends in some way (tables C4, F9, F11, between N1 to N4). Either
/// all of it has happened or nothing, and the names can be used.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transaction_with_drops(
    #[values(
        "commit",
        "commit without latch",
        "rollback",
        "savepoint",
        "crash",
        "late crash"
    )]
    end: &str,
    #[values(true, false)] own: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start_with(dir.path(), own).await;
    create(&e, "db/a", false, 10).await;
    create(&e, "db/b", false, 20).await;
    create(&e, "db/c", false, 0).await;
    let before = [rows(&e, "db/a").await, rows(&e, "db/b").await];
    let n = n_files(dir.path());

    // Keeps the trees of db/b, so that something is left to do.
    let open = match end {
        "late crash" => Some(e.open_table("db/b", None).await.unwrap()),
        _ => None,
    };
    let d = ddl(&e).await;
    d.savepoint_take(b"s").await.unwrap();
    update(&e, &d, "db/a", 3, (100, 100)).await.unwrap();
    delete(&e, &d, "db/b", 4).await.unwrap();
    d.table_drop("db/a").await.unwrap();
    d.table_drop("db/b").await.unwrap();
    // Not even this transaction finds it.
    let r = e.open_table("db/a", Some(&d)).await.map(drop);
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    let r = d.table_drop("db/a").await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    let mut s = TableSchema::new("db/a", TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    d.table_create(&s).await.unwrap();
    assert_eq!(n_files(dir.path()), if own { n + 1 } else { 0 });
    let mut done = false;
    match end {
        "commit" => {
            d.commit().await.unwrap();
            done = true;
            // Nobody has the tables open, so that it is all done at once.
            assert_eq!(n_left(e.srv().unwrap()).await, 0);
        }
        "commit without latch" => {
            d.schema_unlock().await.unwrap();
            d.commit().await.unwrap();
            done = true;
        }
        "rollback" => d.rollback().await.unwrap(),
        "savepoint" => {
            d.savepoint_rollback(Some(b"s")).await.unwrap();
            d.commit().await.unwrap();
        }
        "crash" => {
            // The commit of another one writes the log.
            d.schema_unlock().await.unwrap();
            let other = begin(&e).await;
            insert(&e, &other, "db/c", (1, 1, 0)).await.unwrap();
            other.commit().await.unwrap();
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            drop(d);
            e = start_with(dir.path(), own).await;
        }
        _ => {
            d.commit().await.unwrap();
            done = true;
            assert!(n_left(e.srv().unwrap()).await > 0);
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            drop(open);
            e = start_with(dir.path(), own).await;
        }
    }
    for _ in 0..2 {
        all_freed(&e).await;
        if done {
            not_found(&e, "db/b").await;
            let a = e.srv().unwrap().dict.table_check_if_in_cache(b"db/a");
            assert_eq!(a.unwrap().indexes.len(), 1);
            assert_eq!(n_files(dir.path()), if own { n - 1 } else { 0 });
            assert_eq!(dir.path().join("db/a.ibd").exists(), own);
        } else {
            assert_eq!(rows(&e, "db/a").await, before[0]);
            assert_eq!(rows(&e, "db/b").await, before[1]);
            assert_eq!(n_files(dir.path()), if own { n } else { 0 });
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        e = start_with(dir.path(), own).await;
    }
    let d = ddl(&e).await;
    d.table_drop("db/a").await.unwrap();
    if !done {
        d.table_drop("db/b").await.unwrap();
    }
    d.commit().await.unwrap();
    for (name, n) in [("db/a", 7), ("db/b", 8)] {
        create(&e, name, false, n).await;
        assert_eq!(rows(&e, name).await.len(), n as usize);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor from before a drop reads on after the commit, and can't change
/// anything (tables B-1, B-6). A new table has the name meanwhile. When the
/// cursor is closed, the old trees go, and the file of the new table gets its
/// name.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_on_a_dropped_table(#[values(true, false)] own: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.first().await.unwrap();
    // A row is locked, and the table is changed before and after the drop.
    insert_with(&mut c, (20, 20, 0)).await.unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.schema_unlock().await.unwrap();
    insert_with(&mut c, (21, 21, 0)).await.unwrap();
    d.commit().await.unwrap();
    create(&e, "db/t", false, 5).await;
    // The background task looks each second.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = insert_with(&mut c, (22, 22, 0)).await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    c.first().await.unwrap();
    let mut n = 1;
    while c.next().await.is_ok() {
        n += 1;
    }
    assert_eq!(n, 12);
    let srv = e.srv().unwrap();
    assert_eq!(n_left(srv).await, if own { 1 } else { 2 });
    assert_eq!(n_files(dir.path()), if own { 2 } else { 0 });
    assert_eq!(rows(&e, "db/t").await.len(), 5);
    drop(c);
    all_freed(&e).await;
    // The locks of `trx` went with the pages.
    trx.rollback().await.unwrap();
    assert_eq!(srv.lock_sys.n_locks(), 0);
    if own {
        let named = async {
            while n_files(dir.path()) > 1
                || !dir.path().join("db/t.ibd").exists()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), named).await.unwrap();
        let new = srv.dict.table_check_if_in_cache(b"db/t").unwrap().space;
        let file = srv.fil.space_get_by_id(new).unwrap().name.clone();
        assert!(file.ends_with("db/t.ibd"), "{file}");
    }
    assert_eq!(rows(&e, "db/t").await.len(), 5);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start(dir.path()).await;
    assert_eq!(rows(&e, "db/t").await.len(), 5);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The engine ends while a cursor has a dropped table open (tables B-7, B-9).
/// The next start does the rest. Until then nobody gets the number of the old
/// space, even if its file is gone already (tables C15).
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_while_a_dropped_table_is_open(
    #[values(true, false)] own: bool,
    #[values(ShutdownMode::Normal, ShutdownMode::NoBufpoolFlush)]
    mode: ShutdownMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/a", false, 5).await;
    create(&e, "db/t", false, 10).await;
    let srv = e.srv().unwrap().clone();
    let space = srv.dict.table_check_if_in_cache(b"db/t").unwrap().space;
    let c = e.open_table("db/t", None).await.unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    assert!(n_left(&srv).await > 0);
    drop(srv);
    e.shutdown(mode).await.unwrap();
    drop(c);
    if own {
        std::fs::remove_file(dir.path().join("db/t.ibd")).unwrap();
    }
    let e = start_with(dir.path(), own).await;
    not_found(&e, "db/t").await;
    assert!(e.srv().unwrap().fil.max_assigned_space_id() >= space);
    all_freed(&e).await;
    assert_eq!(n_files(dir.path()), own as usize);
    create(&e, "db/t", false, 7).await;
    assert_eq!(rows(&e, "db/t").await.len(), 7);
    assert_eq!(rows(&e, "db/a").await.len(), 5);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Others change a table through an open cursor after an uncommitted drop
/// (tables A5, B-4). When the drop is undone, their rows are there or not, as
/// they have ended. Before that, nobody else finds the table.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn others_change_a_table_whose_drop_is_undone(
    #[values(true, false)] own: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    let id = e.table_get_id("db/t").await.unwrap();
    let (a, b, c) = (begin(&e).await, begin(&e).await, begin(&e).await);
    let mut open = Vec::new();
    for trx in [&a, &b, &c] {
        let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        open.push(c);
    }
    insert_with(&mut open[0], (20, 20, 0)).await.unwrap();
    insert_with(&mut open[1], (21, 21, 0)).await.unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.schema_unlock().await.unwrap();
    let r = e.open_table_using_id(id, Some(&c)).await.map(drop);
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    insert_with(&mut open[0], (22, 22, 0)).await.unwrap();
    insert_with(&mut open[1], (23, 23, 0)).await.unwrap();
    insert_with(&mut open[2], (24, 24, 0)).await.unwrap();
    drop(open);
    a.commit().await.unwrap();
    b.rollback().await.unwrap();
    d.rollback().await.unwrap();
    c.commit().await.unwrap();
    let mut want: Vec<_> = (0..10).map(|i| (i, i, 0)).collect();
    want.extend([20, 22, 24].map(|i| (i, i, 0)));
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start(dir.path()).await;
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// While a drop of a child table isn't committed, nobody can delete the
/// parents of its rows. The transaction itself can drop the parent, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drop_of_a_child_locks_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    cascade(&e, "db/c").await;
    let d = ddl(&e).await;
    let r = d.table_drop("db/p").await;
    assert_eq!(r.unwrap_err().code(), DbErr::CannotDropConstraint);
    d.table_drop("db/c").await.unwrap();
    d.schema_unlock().await.unwrap();
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    let trx = begin(&e).await;
    let r = delete(&e, &trx, "db/p", 5).await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    trx.rollback().await.unwrap();
    d.rollback().await.unwrap();
    // The foreign key works as before.
    let trx = begin(&e).await;
    delete(&e, &trx, "db/p", 5).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/c").await.len(), 9);
    let d = ddl(&e).await;
    d.table_drop("db/c").await.unwrap();
    d.table_drop("db/p").await.unwrap();
    d.commit().await.unwrap();
    all_freed(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The file of a dropped table can't be deleted (tables H24). The commit has
/// happened all the same, and the name can be used. The next start deletes
/// the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_file_of_a_dropped_table_cannot_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    // A directory has its name.
    let (file, away) = (dir.path().join("db/t.ibd"), dir.path().join("t.ibd"));
    std::fs::rename(&file, &away).unwrap();
    std::fs::create_dir(&file).unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    not_found(&e, "db/t").await;
    let srv = e.srv().unwrap();
    assert_eq!(n_left(srv).await, 1);
    assert!(!srv.dict.has_dropped_indexes());
    create(&e, "db/t", false, 5).await;
    assert_eq!(rows(&e, "db/t").await.len(), 5);
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&away, &file).unwrap();
    let e = start(dir.path()).await;
    all_freed(&e).await;
    assert_eq!(rows(&e, "db/t").await.len(), 5);
    assert_eq!(n_files(dir.path()), 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// DROP DATABASE while a cursor has a table open, and then the engine ends.
/// After the next start all tables are gone, and their names can be used.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_after_a_database_drop(
    #[values(true, false)] own: bool,
    #[values(ShutdownMode::Normal, ShutdownMode::NoBufpoolFlush)]
    mode: ShutdownMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    let names = ["db/a", "db/b", "db/c"];
    for name in names {
        create(&e, name, false, 10).await;
    }
    let c = e.open_table("db/c", None).await.unwrap();
    e.database_drop("db").await.unwrap();
    assert!(n_left(e.srv().unwrap()).await > 0);
    e.shutdown(mode).await.unwrap();
    drop(c);
    let e = start_with(dir.path(), own).await;
    for name in names {
        not_found(&e, name).await;
        create(&e, name, false, 5).await;
        assert_eq!(rows(&e, name).await.len(), 5);
    }
    e.database_drop("db").await.unwrap();
    all_freed(&e).await;
    assert!(!dir.path().join("db").exists());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
