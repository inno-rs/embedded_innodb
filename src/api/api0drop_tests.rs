//! DROP TABLE and DROP DATABASE: until the commit nothing is gone, and after it
//! the trees and files go once nobody has the table open.

use std::path::Path;
use std::{sync::Arc, time::Duration};

use rstest::rstest;

use super::{
    api0meet_tests::{
        begin, cascade, create, ddl, delete, delete_with, find, index_id,
        insert, insert_with, rows, start, update, update_with, waits,
    },
    *,
};
use crate::{
    dict::dict0crea::{FkAction, ForeignKeySpec},
    srv::{Srv, srv0dict::SrvDdl},
};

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
    // The row goes before the commit, which releases the locks.
    drop(srv.dict.freeing().await);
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
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    e.cfg_set("rollback_on_timeout", CfgValue::Bool(false)).unwrap();
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.schema_unlock().await.unwrap();
    let r = insert_with(&mut c, (21, 21, 0)).await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    d.commit().await.unwrap();
    create(&e, "db/t", false, 5).await;
    // The background task looks each second.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = insert_with(&mut c, (22, 22, 0)).await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    let r = c.set_lock_mode(LckMode::S).await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    c.first().await.unwrap();
    let mut n = 1;
    while c.next().await.is_ok() {
        n += 1;
    }
    assert_eq!(n, 10);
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
        // The file is renamed first, and then its name in memory.
        let new = srv.dict.table_check_if_in_cache(b"db/t").unwrap().space;
        let name = || srv.fil.space_get_by_id(new).unwrap().name.clone();
        let named = async {
            while !name().ends_with("db/t.ibd") {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), named).await.unwrap();
        assert_eq!(n_files(dir.path()), 1);
        assert!(dir.path().join("db/t.ibd").exists());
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

/// A DROP TABLE waits for those who have changed rows of the table, and others
/// wait for it. When it is undone, their changes go on, and there is a row of
/// everybody who has committed. When it is committed, there is no table.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drop_and_changes_wait_for_each_other(
    #[values("insert", "update", "delete", "lock")] what: &str,
    #[values(true, false)] undone: bool,
    #[values(true, false)] own: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    let (a, b, c) = (begin(&e).await, begin(&e).await, begin(&e).await);
    let mut open = e.open_table("db/t", Some(&c)).await.unwrap();
    insert(&e, &a, "db/t", (20, 20, 0)).await.unwrap();
    insert(&e, &b, "db/t", (21, 21, 0)).await.unwrap();
    let d = ddl(&e).await;
    let task = tokio::spawn(async move {
        d.table_drop("db/t").await.unwrap();
        d.schema_unlock().await.unwrap();
        d
    });
    assert!(waits(&e, &task, 1).await);
    a.commit().await.unwrap();
    assert!(waits(&e, &task, 1).await);
    b.rollback().await.unwrap();
    let d = task.await.unwrap();
    let change = async {
        match what {
            "insert" => insert_with(&mut open, (24, 24, 0)).await,
            "update" => update_with(&mut open, 3, (3, 33)).await,
            "delete" => delete_with(&mut open, 3).await,
            _ => open.set_lock_mode(LckMode::S).await,
        }
    };
    let locks = &e.srv().unwrap().lock_sys;
    let end = async {
        while locks.n_suspended() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        match undone {
            true => d.rollback().await.unwrap(),
            false => d.commit().await.unwrap(),
        }
    };
    let both = async { tokio::join!(change, end) };
    let both = tokio::time::timeout(Duration::from_secs(20), both).await;
    let (r, ()) = both.expect("nobody waits for the drop");
    drop(open);
    c.commit().await.unwrap();
    if undone {
        r.unwrap();
        let mut want: Vec<_> = (0..10).map(|i| (i, i, 0)).collect();
        want.push((20, 20, 0));
        match what {
            "insert" => want.push((24, 24, 0)),
            "update" => want[3].1 = 33,
            "delete" => drop(want.remove(3)),
            _ => {}
        }
        assert_eq!(rows(&e, "db/t").await, want);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        let e = start(dir.path()).await;
        assert_eq!(rows(&e, "db/t").await, want);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    } else {
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
        all_freed(&e).await;
        let unlocked = async {
            // The transaction that has freed it ends, too.
            while locks.n_locks() > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let unlocked = tokio::time::timeout(Duration::from_secs(20), unlocked);
        unlocked.await.expect("a lock stays");
        let db = std::fs::read_dir(dir.path().join("db"));
        let left: Vec<_> = db.into_iter().flatten().flatten().collect();
        assert!(left.is_empty(), "{left:?}");
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// A transaction can't change or lock rows of a table that it has dropped
/// itself, through a cursor from before: the undo of the drop after a crash
/// brings the table back after the undo of the rows. After a rollback of the
/// drop it can.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_after_the_own_drop(
    #[values("rollback", "savepoint", "crash")] end: &str,
    #[values(true, false)] own: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start_with(dir.path(), own).await;
    create(&e, "db/o", false, 1).await;
    create(&e, "db/t", false, 10).await;
    let mut before = rows(&e, "db/t").await;
    let d = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&d)).await.unwrap();
    let mut at = e.open_table("db/t", Some(&d)).await.unwrap();
    find(&mut at, 5).await.unwrap();
    d.schema_lock_exclusive().await.unwrap();
    d.savepoint_take(b"s").await.unwrap();
    update_with(&mut c, 7, (7, 77)).await.unwrap();
    d.table_drop("db/t").await.unwrap();
    for r in [
        insert_with(&mut c, (30, 30, 0)).await,
        update_with(&mut c, 3, (3, 33)).await,
        delete_with(&mut c, 5).await,
        at.delete_row().await,
        at.next().await,
        at.set_lock_mode(LckMode::S).await,
    ] {
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    }
    insert(&e, &d, "db/o", (5, 5, 0)).await.unwrap();
    drop(at);
    match end {
        "rollback" => {
            drop(c);
            d.rollback().await.unwrap();
        }
        "savepoint" => {
            d.savepoint_rollback(Some(b"s")).await.unwrap();
            update_with(&mut c, 3, (3, 33)).await.unwrap();
            before[3].1 = 33;
            drop(c);
            d.commit().await.unwrap();
        }
        _ => {
            drop(c);
            d.schema_unlock().await.unwrap();
            // Its commit writes the log.
            let other = begin(&e).await;
            insert(&e, &other, "db/o", (1, 1, 0)).await.unwrap();
            other.commit().await.unwrap();
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            drop(d);
            e = start(dir.path()).await;
        }
    }
    assert_eq!(rows(&e, "db/t").await, before);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `ALTER TABLE <child> ADD FOREIGN KEY (b) REFERENCES <parent> (a)`.
async fn refers(e: &Engine, child: &str, parent: &str) {
    let d = ddl(e).await;
    {
        let srv = e.srv().unwrap().clone();
        let ops = SrvDdl::new(&srv, d.itrx().unwrap()).await.unwrap();
        let taken = d.take_latch();
        let latch = taken.get().unwrap();
        let mut spec = ForeignKeySpec::new(&["b"], parent, &["a"]);
        spec.on_delete = FkAction::Restrict;
        spec.on_update = FkAction::Restrict;
        let child = child.as_bytes();
        let ddl = ops.ddl();
        ddl.add_foreign_constraints(latch, &ops.dtrx, child, &[spec])
            .await
            .unwrap();
        drop(taken);
    }
    d.commit().await.unwrap();
}

/// Another transaction changes a table through an open cursor while its drop
/// isn't committed. The foreign keys hold after the drop is undone.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_keys_while_a_table_is_dropped(
    #[values("insert", "update", "delete a parent in the same table")]
    what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    let own = what.starts_with("delete");
    if own {
        let trx = begin(&e).await;
        insert(&e, &trx, "db/c", (20, 5, 0)).await.unwrap();
        trx.commit().await.unwrap();
    }
    refers(&e, "db/c", if own { "db/c" } else { "db/p" }).await;
    let before = rows(&e, "db/c").await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/c", Some(&trx)).await.unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/c").await.unwrap();
    d.schema_unlock().await.unwrap();
    let change = async {
        match what {
            "insert" => insert_with(&mut c, (30, 99, 0)).await,
            "update" => update_with(&mut c, 3, (3, 99)).await,
            _ => delete_with(&mut c, 5).await,
        }
    };
    let undo = async {
        while e.srv().unwrap().lock_sys.n_suspended() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        d.rollback().await.unwrap();
    };
    let both = async { tokio::join!(change, undo) };
    let both = tokio::time::timeout(Duration::from_secs(20), both).await;
    let (r, ()) = both.expect("nobody waits for the drop");
    let want =
        if own { DbErr::RowIsReferenced } else { DbErr::NoReferencedRow };
    assert_eq!(r.unwrap_err().code(), want);
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/c").await, before);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// While a DROP waits for the lock on a parent, the table gets a foreign key to
/// another one. The drop locks that, too.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_key_added_while_a_drop_waits(
    #[values(true, false)] database: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.database_create("d2").await.unwrap();
    for name in ["db/p", "db/q", "d2/c"] {
        create(&e, name, false, 10).await;
    }
    refers(&e, "d2/c", "db/p").await;
    let holder = begin(&e).await;
    insert(&e, &holder, "db/p", (50, 50, 0)).await.unwrap();
    let d = ddl(&e).await;
    let task = tokio::spawn(async move {
        match database {
            true => d.drop_tables_of("d2/".into()).await.unwrap(),
            false => d.table_drop("d2/c").await.unwrap(),
        }
        d
    });
    assert!(waits(&e, &task, 1).await);
    refers(&e, "d2/c", "db/q").await;
    holder.commit().await.unwrap();
    let d = task.await.unwrap();
    d.schema_unlock().await.unwrap();
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    for parent in ["db/p", "db/q"] {
        let trx = begin(&e).await;
        let r = delete(&e, &trx, parent, 5).await;
        assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout, "{parent}");
        trx.rollback().await.unwrap();
    }
    d.rollback().await.unwrap();
    assert_eq!(rows(&e, "d2/c").await.len(), 10);
    let trx = begin(&e).await;
    let r = delete(&e, &trx, "db/q", 5).await;
    assert_eq!(r.unwrap_err().code(), DbErr::RowIsReferenced);
    trx.rollback().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// While a DROP waits for the lock on a parent, the parent gets another name.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_renamed_while_a_drop_waits(
    #[values(true, false)] database: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    cascade(&e, "db/c").await;
    let holder = begin(&e).await;
    insert(&e, &holder, "db/p", (50, 50, 0)).await.unwrap();
    let e2 = e.clone();
    let task = tokio::spawn(async move {
        if database {
            return e2.database_drop("db").await;
        }
        let d = ddl(&e2).await;
        d.table_drop("db/c").await?;
        d.commit().await
    });
    assert!(waits(&e, &task, 1).await);
    let d = ddl(&e).await;
    d.table_rename("db/p", "db/p2").await.unwrap();
    d.commit().await.unwrap();
    holder.commit().await.unwrap();
    task.await.unwrap().unwrap();
    not_found(&e, "db/c").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// While a DROP waits for the lock on a parent, another one drops the table.
/// The first one doesn't wait for a lock on the table that is gone: the
/// background would find it while it frees the trees.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_dropped_while_a_drop_waits() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    cascade(&e, "db/c").await;
    let id = e.table_get_id("db/c").await.unwrap();
    // Keeps the trees until the first drop has gone on.
    let open = e.open_table("db/c", None).await.unwrap();
    let second = begin(&e).await;
    insert(&e, &second, "db/p", (50, 50, 0)).await.unwrap();
    let e2 = e.clone();
    let first = tokio::spawn(async move {
        let d = ddl(&e2).await;
        let r = d.table_drop("db/c").await;
        d.rollback().await.unwrap();
        r
    });
    assert!(waits(&e, &first, 1).await);
    let mut c = e.open_table("db/c", Some(&second)).await.unwrap();
    c.lock(LckMode::X).await.unwrap();
    drop(c);
    // Gets its lock after the drop, and keeps it.
    let e2 = e.clone();
    let writer = tokio::spawn(async move {
        let trx = begin(&e2).await;
        let r = trx.table_lock(id, LckMode::Ix).await;
        (trx, r)
    });
    assert!(waits(&e, &writer, 2).await);
    second.schema_lock_exclusive().await.unwrap();
    second.table_drop("db/c").await.unwrap();
    second.commit().await.unwrap();
    let (trx, r) = writer.await.unwrap();
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    waits(&e, &first, 1).await;
    drop(open);
    all_freed(&e).await;
    let first = tokio::time::timeout(Duration::from_secs(20), first);
    let r = first.await.expect("the drop waits").unwrap();
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    trx.release().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Cursors from before a drop ask for locks on the table after its commit.
/// They get none, so that nobody waits for a table that is gone.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locks_through_cursors_on_a_dropped_table(
    #[values(true, false)] database: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/c", false, 10).await;
    let (a, b) = (begin(&e).await, begin(&e).await);
    let mut old = e.open_table("db/c", Some(&a)).await.unwrap();
    let mut other = e.open_table("db/c", Some(&b)).await.unwrap();
    if database {
        e.database_drop("db").await.unwrap();
    } else {
        let d = ddl(&e).await;
        d.table_drop("db/c").await.unwrap();
        d.commit().await.unwrap();
    }
    for (c, mode) in [(&mut old, LckMode::Ix), (&mut other, LckMode::X)] {
        let r = c.lock(mode).await;
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
        assert_eq!(e.srv().unwrap().lock_sys.n_locks(), 0);
    }
    drop((old, other));
    all_freed(&e).await;
    a.commit().await.unwrap();
    b.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Inserts a row into table db/p in a transaction of its own.
fn change_parent(e: &Engine) -> tokio::task::JoinHandle<Result<()>> {
    let e = e.clone();
    tokio::spawn(async move {
        let trx = begin(&e).await;
        let r = insert(&e, &trx, "db/p", (60, 60, 0)).await;
        match r {
            Ok(()) => trx.commit().await,
            Err(_) => trx.rollback().await.and(r),
        }
    })
}

/// DROP DATABASE while others are waiting to change a parent. It locks each
/// table once and for good, parents first, so that there is no deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_waits_for_a_database_drop() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/c", false, 10).await;
    create(&e, "db/p", false, 10).await;
    cascade(&e, "db/c").await;
    let holder = begin(&e).await;
    find(&mut e.open_table("db/c", Some(&holder)).await.unwrap(), 5)
        .await
        .unwrap();
    let e2 = e.clone();
    let drops = tokio::spawn(async move { e2.database_drop("db").await });
    assert!(waits(&e, &drops, 1).await);
    let change = change_parent(&e);
    assert!(waits(&e, &change, 2).await);
    holder.commit().await.unwrap();
    let ends = async { (drops.await.unwrap(), change.await.unwrap()) };
    let ends = tokio::time::timeout(Duration::from_secs(20), ends).await;
    let (drops, change) = ends.expect("they wait for ever");
    drops.unwrap();
    assert_eq!(change.unwrap_err().code(), DbErr::TableNotFound);
    all_freed(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The check of an insert waits for a row of the parent while a DROP DATABASE of
/// both tables begins. The DROP waits for it, so that no check runs on a table
/// that is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_waits_during_a_drop_of_both() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    cascade(&e, "db/c").await;
    let holder = begin(&e).await;
    find(&mut e.open_table("db/p", Some(&holder)).await.unwrap(), 5)
        .await
        .unwrap();
    let e2 = e.clone();
    let check = tokio::spawn(async move {
        let trx = begin(&e2).await;
        insert(&e2, &trx, "db/c", (50, 5, 0)).await?;
        trx.commit().await
    });
    assert!(waits(&e, &check, 1).await);
    let e2 = e.clone();
    let drops = tokio::spawn(async move { e2.database_drop("db").await });
    assert!(waits(&e, &drops, 2).await);
    holder.commit().await.unwrap();
    let ends = async { (check.await.unwrap(), drops.await.unwrap()) };
    let ends = tokio::time::timeout(Duration::from_secs(20), ends).await;
    let (check, drops) = ends.expect("they wait for ever");
    check.unwrap();
    drops.unwrap();
    all_freed(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Two statements drop a child and its parent while another transaction is
/// waiting to change the parent. The second one needs a stronger lock on it
/// than the first, which is a deadlock, but nobody waits for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_drops_and_a_change_of_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/c", false, 10).await;
    create(&e, "db/p", false, 10).await;
    cascade(&e, "db/c").await;
    let d = ddl(&e).await;
    d.table_drop("db/c").await.unwrap();
    d.schema_unlock().await.unwrap();
    let change = change_parent(&e);
    assert!(waits(&e, &change, 1).await);
    let ends = async {
        d.schema_lock_exclusive().await.unwrap();
        let r = d.table_drop("db/p").await;
        let r = match r {
            Ok(()) => d.commit().await,
            Err(_) => d.rollback().await.and(r),
        };
        (r, change.await.unwrap())
    };
    let ends = tokio::time::timeout(Duration::from_secs(20), ends).await;
    let (drops, change) = ends.expect("they wait for ever");
    match (drops.map_err(|e| e.code()), change.map_err(|e| e.code())) {
        (Ok(()), Err(DbErr::Deadlock)) => not_found(&e, "db/p").await,
        (Err(DbErr::Deadlock), Ok(())) => {
            assert_eq!(rows(&e, "db/p").await.len(), 11);
            assert_eq!(rows(&e, "db/c").await.len(), 10);
        }
        r => panic!("{r:?}"),
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The directory of a dropped database goes with the last file, when the
/// cursor is closed, or after the next start. It stays if the database is
/// created again, or if there is a new table in it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_directory_of_a_dropped_database(
    #[values("close", "restart", "crash")] end: &str,
    #[values("nothing", "database", "table")] new: &str,
    #[values(true, false)] table_first: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 10).await;
    let c = e.open_table("db/t", None).await.unwrap();
    if table_first {
        let d = ddl(&e).await;
        d.table_drop("db/t").await.unwrap();
        d.commit().await.unwrap();
    }
    e.database_drop("db").await.unwrap();
    assert_eq!(n_files(dir.path()), 1);
    match new {
        "nothing" => {}
        "database" => e.database_create("db").await.unwrap(),
        _ => create(&e, "db/n", false, 3).await,
    }
    match end {
        "close" => drop(c),
        _ => {
            let mode = match end {
                "crash" => ShutdownMode::NoBufpoolFlush,
                _ => ShutdownMode::Normal,
            };
            e.shutdown(mode).await.unwrap();
            drop(c);
            e = start(dir.path()).await;
        }
    }
    all_freed(&e).await;
    assert_eq!(dir.path().join("db").exists(), new != "nothing");
    assert_eq!(n_files(dir.path()), (new == "table") as usize);
    if new != "nothing" {
        create(&e, "db/m", false, 4).await;
        assert_eq!(rows(&e, "db/m").await.len(), 4);
    }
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

/// A drop is committed, and its work is left to do. Starts with
/// `force_recovery` leave it alone, and a new table can have the name.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_recovery_with_a_drop_that_is_left(
    #[values(1, 2, 3, 4, 5, 6)] level: u64,
    #[values(true, false)] own: bool,
    #[values(true, false)] crash: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.cfg_set("file_per_table", CfgValue::Bool(own)).unwrap();
    create(&e, "db/a", false, 5).await;
    create(&e, "db/t", false, 10).await;
    let c = e.open_table("db/t", None).await.unwrap();
    // A transaction is still open when the engine ends.
    let trx = begin(&e).await;
    insert(&e, &trx, "db/a", (40, 40, 0)).await.unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    let mode = match crash {
        true => ShutdownMode::NoBufpoolFlush,
        false => ShutdownMode::Normal,
    };
    if !crash {
        trx.rollback().await.unwrap();
    }
    e.shutdown(mode).await.unwrap();
    drop(c);

    let mut cfg = super::api0lsn_tests::config_in(dir.path());
    cfg.set_int("force_recovery", level).unwrap();
    let e = Engine::startup(cfg, Some("Barracuda")).await.unwrap();
    e.cfg_set("file_per_table", CfgValue::Bool(own)).unwrap();
    let gone = level < 6 || !crash;
    if gone {
        let r = e.table_get_id("db/t").await;
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
        // Without the undo logs, nobody knows that the change is open.
        let n = 5 + (crash && level == 5) as usize;
        assert_eq!(rows(&e, "db/a").await.len(), n);
    }
    let new = level < 4;
    if new {
        create(&e, "db/t", false, 7).await;
        assert_eq!(rows(&e, "db/t").await.len(), 7);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    for _ in 0..2 {
        let e = start(dir.path()).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let srv = e.srv().unwrap();
        assert!(!srv.dict.has_dropped_indexes());
        assert_eq!(rows(&e, "db/a").await.len(), 5);
        let n =
            std::fs::read_dir(dir.path().join("db")).map_or(0, |d| d.count());
        assert_eq!(n, if own { 1 + new as usize } else { 0 });
        if new {
            assert_eq!(rows(&e, "db/t").await.len(), 7);
            assert_eq!(dir.path().join("db/t.ibd").exists(), own);
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// Cursors from before two TRUNCATEs lock the table and read with locks.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locks_after_two_truncates(
    #[values(true, false)] own: bool,
    #[values("lock", "read", "insert")] what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.cfg_set("file_per_table", CfgValue::Bool(own)).unwrap();
    create(&e, "db/t", false, 10).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let old = e.table_get_id("db/t").await.unwrap();
    for _ in 0..2 {
        e.table_truncate("db/t").await.unwrap();
        let o = begin(&e).await;
        insert(&e, &o, "db/t", (1, 1, 0)).await.unwrap();
        o.commit().await.unwrap();
    }
    match what {
        "lock" => c.lock(LckMode::X).await.unwrap(),
        "read" => {
            c.set_lock_mode(LckMode::X).await.unwrap();
            c.first().await.unwrap();
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            assert_eq!(t.read_u32(0).unwrap(), Some(1));
        }
        _ => insert_with(&mut c, (2, 2, 0)).await.unwrap(),
    }
    let r = trx.table_lock(old, LckMode::Ix).await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    drop(c);
    trx.commit().await.unwrap();
    let n = if what == "insert" { 2 } else { 1 };
    assert_eq!(rows(&e, "db/t").await.len(), n);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction drops a table that its own cursor has open, and undoes that
/// with a savepoint. The cursor is refused in between and works again after.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_own_cursor_after_an_undone_drop(
    #[values("commit", "rollback", "crash")] end: &str,
    #[values(true, false)] database: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    insert_with(&mut c, (100, 100, 0)).await.unwrap();
    for i in 0..3 {
        trx.savepoint_take(b"s").await.unwrap();
        match database {
            true => trx.drop_tables_of("db/".into()).await.unwrap(),
            false => trx.table_drop("db/t").await.unwrap(),
        }
        let r = insert_with(&mut c, (200, 200, 0)).await;
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
        c.lock(LckMode::X).await.unwrap_err();
        trx.savepoint_rollback(Some(b"s")).await.unwrap();
        insert_with(&mut c, (101 + i, 101, 0)).await.unwrap();
        c.lock(LckMode::X).await.unwrap();
    }
    drop(c);
    match end {
        "commit" => trx.commit().await.unwrap(),
        "rollback" => trx.rollback().await.unwrap(),
        _ => std::mem::forget(trx),
    }
    let mode = match end {
        "crash" => ShutdownMode::NoBufpoolFlush,
        _ => ShutdownMode::Normal,
    };
    for mode in [mode, ShutdownMode::Normal] {
        if end != "crash" {
            let n = if end == "commit" { 14 } else { 10 };
            assert_eq!(rows(&e, "db/t").await.len(), n);
        }
        let _ = e.shutdown(mode).await;
        e = start(dir.path()).await;
    }
    let n = if end == "commit" { 14 } else { 10 };
    assert_eq!(rows(&e, "db/t").await.len(), n);
    assert!(!e.srv().unwrap().dict.has_dropped_indexes());
}

/// A table is truncated twice while cursors have it open. What a cursor has
/// open stays until the last one has gone on to the new table or is closed,
/// also after a crash, and then the new file gets the name.
#[rstest]
#[tokio::test]
async fn cursors_on_a_truncated_table(
    #[values(true, false)] own: bool,
    #[values(true, false)] crash: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    let other = e.open_table("db/t", None).await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    let srv = e.srv().unwrap().clone();
    let n_rows = if own { 1 } else { 2 };
    assert_eq!(n_left(&srv).await, 2 * n_rows);
    assert_eq!(n_files(dir.path()), if own { 3 } else { 0 });
    if crash {
        drop(srv);
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        drop((c, other));
        drop(trx);
    } else {
        assert_eq!(c.first().await.unwrap_err(), DbErr::EndOfIndex);
        srv.free_dropped_indexes(true).await.unwrap();
        assert_eq!(n_left(&srv).await, n_rows);
        drop(other);
        srv.free_dropped_indexes(true).await.unwrap();
        assert_eq!(n_left(&srv).await, 0);
        c.lock(LckMode::Ix).await.unwrap();
        insert_with(&mut c, (1, 1, 0)).await.unwrap();
        drop((c, srv));
        trx.commit().await.unwrap();
        assert_eq!(rows(&e, "db/t").await.len(), 1);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    let e = start_with(dir.path(), own).await;
    all_freed(&e).await;
    assert_eq!(rows(&e, "db/t").await.len(), !crash as usize);
    assert_eq!(n_files(dir.path()), own as usize);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert_eq!(dir.path().join("db/t.ibd").exists(), own);
}

/// A TRUNCATE without its commit, also of a table that others refer to.
async fn truncate_low(e: &Engine, d: &Trx, name: &str) {
    let trx = d.itrx().unwrap();
    let mut ops = SrvDdl::new(e.srv().unwrap(), trx).await.unwrap();
    ops.dtrx.check_foreigns = false;
    let taken = d.take_latch();
    let (ddl, latch) = (ops.ddl(), taken.get().unwrap());
    let name = name.as_bytes();
    ddl.truncate_table(latch, &ops.dtrx, name).await.unwrap();
}

/// A transaction changes a row, drops an index and truncates the table. Undone,
/// all of it is back, with the tree of the index. Committed, all of it is gone,
/// and a new index can have the name.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_truncate_after_an_index_drop(
    #[values(true, false)] undone: bool,
    #[values(true, false)] own: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    let before = rows(&e, "db/t").await;
    let by_b = index_id(&e, "db/t", "by_b").await;
    let d = ddl(&e).await;
    update(&e, &d, "db/t", 3, (100, 100)).await.unwrap();
    d.index_drop(by_b).await.unwrap();
    if undone {
        truncate_low(&e, &d, "db/t").await;
        d.rollback().await.unwrap();
    } else {
        let t = e.open_table("db/t", Some(&d)).await.unwrap();
        t.truncate().await.unwrap();
        // There is nothing left to undo.
        d.rollback().await.unwrap();
    }
    for _ in 0..2 {
        all_freed(&e).await;
        let want = if undone { &before[..] } else { &[] };
        assert_eq!(rows(&e, "db/t").await, want);
        let t = e.srv().unwrap().dict.table_check_if_in_cache(b"db/t");
        let there = t.unwrap().indexes.iter().any(|i| i.name == "by_b");
        assert_eq!(there, undone);
        assert_eq!(n_files(dir.path()), own as usize);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        e = start_with(dir.path(), own).await;
    }
    if !undone {
        let d = ddl(&e).await;
        let mut s = d.index_schema_create("by_b", "db/t").await.unwrap();
        s.add_col("b", 0).unwrap();
        d.index_create(&s).await.unwrap();
        d.commit().await.unwrap();
    }
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (50, 50, 0)).await.unwrap();
    trx.commit().await.unwrap();
    let n = if undone { 11 } else { 1 };
    assert_eq!(rows(&e, "db/t").await.len(), n);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Parents without children are truncated with the check off, which is
/// committed or undone. The constraint then links both tables of now in the
/// cache, without a restart.
#[rstest]
#[tokio::test]
async fn a_truncate_of_the_parents(#[values(true, false)] undone: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 0).await;
    cascade(&e, "db/c").await;
    let d = ddl(&e).await;
    truncate_low(&e, &d, "db/p").await;
    if undone {
        d.rollback().await.unwrap();
    } else {
        d.commit().await.unwrap();
    }
    let trx = begin(&e).await;
    if !undone {
        let r = insert(&e, &trx, "db/c", (20, 5, 0)).await;
        assert_eq!(r.unwrap_err().code(), DbErr::NoReferencedRow);
        insert(&e, &trx, "db/p", (5, 5, 0)).await.unwrap();
    }
    insert(&e, &trx, "db/c", (20, 5, 0)).await.unwrap();
    delete(&e, &trx, "db/p", 5).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/c").await, []);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A table that refers to itself is truncated, and that is committed or undone.
/// The constraint holds for the rows of now.
#[rstest]
#[tokio::test]
async fn a_truncate_of_parents_and_children(
    #[values(true, false)] undone: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    cascade(&e, "db/p").await;
    let d = ddl(&e).await;
    if undone {
        truncate_low(&e, &d, "db/p").await;
        d.rollback().await.unwrap();
    } else {
        let t = e.open_table("db/p", Some(&d)).await.unwrap();
        t.truncate().await.unwrap();
        d.commit().await.unwrap();
    }
    let trx = begin(&e).await;
    let r = insert(&e, &trx, "db/p", (20, 5, 0)).await;
    assert_eq!(r.is_ok(), undone);
    if !undone {
        assert_eq!(r.unwrap_err().code(), DbErr::NoReferencedRow);
        insert(&e, &trx, "db/p", (5, 5, 0)).await.unwrap();
        insert(&e, &trx, "db/p", (20, 5, 0)).await.unwrap();
    }
    // Its child goes with it.
    delete(&e, &trx, "db/p", 5).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/p").await.len(), if undone { 9 } else { 0 });
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The constraint of a table holds after a TRUNCATE of the children, which is
/// committed or undone.
#[rstest]
#[tokio::test]
async fn a_foreign_key_after_a_truncate(#[values(true, false)] undone: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    cascade(&e, "db/c").await;
    if undone {
        let d = ddl(&e).await;
        truncate_low(&e, &d, "db/c").await;
        d.rollback().await.unwrap();
    } else {
        e.table_truncate("db/c").await.unwrap();
        let trx = begin(&e).await;
        insert(&e, &trx, "db/c", (3, 3, 0)).await.unwrap();
        trx.commit().await.unwrap();
    }
    let n = rows(&e, "db/c").await.len();
    assert_eq!(n, if undone { 10 } else { 1 });
    let trx = begin(&e).await;
    let r = insert(&e, &trx, "db/c", (50, 50, 0)).await;
    assert_eq!(r.unwrap_err().code(), DbErr::NoReferencedRow);
    delete(&e, &trx, "db/p", 3).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/c").await.len(), n - 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A table gets children while its TRUNCATE waits for a lock. They keep their
/// parents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_key_comes_while_a_truncate_waits() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    let holder = begin(&e).await;
    insert(&e, &holder, "db/p", (50, 50, 0)).await.unwrap();
    let other = e.clone();
    let task = tokio::spawn(async move { other.table_truncate("db/p").await });
    assert!(waits(&e, &task, 1).await);
    cascade(&e, "db/c").await;
    holder.commit().await.unwrap();
    assert_eq!(task.await.unwrap().unwrap_err().code(), DbErr::Error);
    assert_eq!(rows(&e, "db/p").await.len(), 11);
    assert_eq!(rows(&e, "db/c").await.len(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A dropped table with the highest space id still has a row for its file when
/// the engine crashes, and the log doesn't name the space any more. A new table
/// gets another space, so that freeing the old one leaves its file alone.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_space_of_a_dropped_file_is_not_given_out_again(
    #[values(true, false)] file_is_gone: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), true).await;
    create(&e, "db/t", false, 10).await;
    let srv = e.srv().unwrap().clone();
    let space = |srv: &Srv, name: &str| {
        srv.dict.table_check_if_in_cache(name.as_bytes()).unwrap().space
    };
    let old = space(&srv, "db/t");
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    assert_eq!(n_left(&srv).await, 1);
    srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await.unwrap();
    drop(srv);
    let _ = e.shutdown(ShutdownMode::NoBufpoolFlush).await;
    drop(c);
    drop(trx);
    if file_is_gone {
        for f in std::fs::read_dir(dir.path().join("db")).unwrap() {
            std::fs::remove_file(f.unwrap().path()).unwrap();
        }
    }
    let e = start_with(dir.path(), true).await;
    create(&e, "db/u", false, 20).await;
    let new = space(e.srv().unwrap(), "db/u");
    assert!(new > old, "{new} after {old}");
    all_freed(&e).await;
    assert_eq!(n_files(dir.path()), 1);
    assert_eq!(rows(&e, "db/u").await.len(), 20);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_with(dir.path(), true).await;
    assert_eq!(rows(&e, "db/u").await.len(), 20);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor that locks rows has lost its table lock, because its transaction
/// has committed with a TRUNCATE of another table. Its next read takes the lock,
/// and waits behind somebody else's TRUNCATE.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locking_read_waits_behind_a_truncate(
    #[values(LckMode::S, LckMode::X)] mode: LckMode,
    #[values(true, false)] own: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/v", false, 1).await;
    let trx = Arc::new(begin(&e).await);
    let holder = begin(&e).await;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (ready, is_ready) = tokio::sync::oneshot::channel::<()>();
    let (e2, trx2) = (e.clone(), trx.clone());
    let read = tokio::spawn(async move {
        let mut c = e2.open_table("db/t", Some(&trx2)).await.unwrap();
        c.set_lock_mode(mode).await.unwrap();
        trx2.schema_lock_exclusive().await.unwrap();
        let v = e2.open_table("db/v", Some(&trx2)).await.unwrap();
        v.truncate().await.unwrap();
        trx2.schema_unlock().await.unwrap();
        c.stmt_begin();
        ready.send(()).unwrap();
        rx.await.unwrap();
        c.first().await.map_err(|e| e.code())
    });
    is_ready.await.unwrap();
    insert(&e, &holder, "db/t", (50, 50, 0)).await.unwrap();
    let e2 = e.clone();
    let truncate =
        tokio::spawn(async move { e2.table_truncate("db/t").await });
    assert!(waits(&e, &truncate, 1).await);
    tx.send(()).unwrap();
    assert!(waits(&e, &read, 2).await, "it doesn't wait");
    holder.commit().await.unwrap();
    truncate.await.unwrap().unwrap();
    // It has read the table of now, and has locked that one.
    assert_eq!(read.await.unwrap(), Err(DbErr::EndOfIndex));
    let id = e.table_get_id("db/t").await.unwrap().0;
    let locks = e.srv().unwrap().lock_sys.table_locks(id);
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].trx_id.0, trx.itrx().unwrap().id());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// After a TRUNCATE, an index is dropped, and another one with other columns
/// gets its name. A cursor of before doesn't go on with that one.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_meets_another_index_of_the_name(
    #[values(true, false)] truncated: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let trx = e.trx_begin(TrxLevel::ReadCommitted).await.unwrap();
    let table = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = table.open_index_using_name("by_b").await.unwrap();
    c.set_cluster_access();
    let mut key = c.sec_search_tuple_create();
    key.write_u32(0, 700).unwrap();
    if truncated {
        e.table_truncate("db/t").await.unwrap();
    }
    let d = ddl(&e).await;
    d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
    let mut s = d.index_schema_create("by_b", "db/t").await.unwrap();
    s.add_col("a", 0).unwrap();
    d.index_create(&s).await.unwrap();
    d.commit().await.unwrap();
    let other = begin(&e).await;
    insert(&e, &other, "db/t", (70, 700, 0)).await.unwrap();
    insert(&e, &other, "db/t", (700, 70, 0)).await.unwrap();
    other.commit().await.unwrap();
    c.set_match_mode(MatchMode::Exact);
    let r = c.moveto(&key, SrchMode::Ge).await.into_result();
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    drop((c, table));
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Tuples of before a TRUNCATE still belong to their index, as in 1.0.6: a copy
/// works in both directions, and so does the way to the primary key. An index
/// that was created again under the name is another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tuples_of_before_a_truncate() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let table = e.open_table("db/t", None).await.unwrap();
    let c = table.open_index_using_name("by_b").await.unwrap();
    let mut old = (c.clust_read_tuple_create(), c.sec_search_tuple_create());
    old.0.write_u32(0, 7).unwrap();
    old.1.write_u32(0, 70).unwrap();
    for _ in 0..2 {
        e.table_truncate("db/t").await.unwrap();
        // The undo of this loads the table again.
        let d = ddl(&e).await;
        d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
        d.rollback().await.unwrap();
        let table = e.open_table("db/t", None).await.unwrap();
        let c = table.open_index_using_name("by_b").await.unwrap();
        let mut new =
            (c.clust_read_tuple_create(), c.sec_search_tuple_create());
        assert_ne!(new.1.index_id(), old.1.index_id());
        new.0.copy_from(&old.0).unwrap();
        new.1.copy_from(&old.1).unwrap();
        assert_eq!(new.0.read_u32(0).unwrap(), Some(7));
        assert_eq!(new.1.read_u32(0).unwrap(), Some(70));
        old.0.copy_from(&new.0).unwrap();
        old.1.copy_from(&new.1).unwrap();
        c.tuple_get_cluster_key(&old.1).unwrap();
    }
    drop((c, table));

    let d = ddl(&e).await;
    d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
    let mut s = d.index_schema_create("by_b", "db/t").await.unwrap();
    s.add_col("b", 0).unwrap();
    d.index_create(&s).await.unwrap();
    d.commit().await.unwrap();
    let table = e.open_table("db/t", None).await.unwrap();
    let c = table.open_index_using_name("by_b").await.unwrap();
    let r = c.sec_search_tuple_create().copy_from(&old.1);
    assert_eq!(r.unwrap_err().code(), DbErr::DataMismatch);
    let r = c.tuple_get_cluster_key(&old.1);
    assert_eq!(r.unwrap_err().code(), DbErr::DataMismatch);
    drop((c, table));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor of before a TRUNCATE goes to an index that was dropped and created
/// again. The transaction's view is older than that index, which has no entry
/// for the row as the view sees it. That is an error, as for a new cursor.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_cursor_on_an_index_newer_than_the_view(
    #[values(true, false)] old_cursor: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let table = e.open_table("db/t", None).await.unwrap();
    let c = table.open_index_using_name("by_b").await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    let w = begin(&e).await;
    insert(&e, &w, "db/t", (1, 1, 0)).await.unwrap();
    w.commit().await.unwrap();
    // It sees b = 1.
    let trx = begin(&e).await;
    let other;
    let mut c = c;
    c.attach_trx(&trx).unwrap();
    let w = begin(&e).await;
    update(&e, &w, "db/t", 1, (1, 2)).await.unwrap();
    w.commit().await.unwrap();
    let d = ddl(&e).await;
    d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
    let mut s = d.index_schema_create("by_b", "db/t").await.unwrap();
    s.add_col("b", 0).unwrap();
    d.index_create(&s).await.unwrap();
    d.commit().await.unwrap();
    if !old_cursor {
        other = e.open_table("db/t", Some(&trx)).await.unwrap();
        c = other.open_index_using_name("by_b").await.unwrap();
    }
    c.set_cluster_access();
    let r = c.first().await.map_err(|e| e.code());
    assert_eq!(r, Err(DbErr::MissingHistory));
    let mut p = e.open_table("db/t", Some(&trx)).await.unwrap();
    p.first().await.unwrap();
    let mut t = p.clust_read_tuple_create();
    p.read_row(&mut t).await.unwrap();
    assert_eq!(t.read_u32(1).unwrap(), Some(1));
}

/// An index is created with a schema from before a TRUNCATE by the same
/// transaction, which still has its schema latch.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_schema_of_before_a_truncate(
    #[values(true, false)] own: bool,
    #[values(true, false)] undone: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    let d = ddl(&e).await;
    let mut s = d.index_schema_create("new", "db/t").await.unwrap();
    s.add_col("b", 0).unwrap();
    let c = e.open_table("db/t", Some(&d)).await.unwrap();
    c.truncate().await.unwrap();
    d.index_create(&s).await.unwrap();
    if undone {
        d.rollback().await.unwrap();
    } else {
        d.commit().await.unwrap();
    }
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (1, 7, 0)).await.unwrap();
    insert(&e, &trx, "db/t", (2, 3, 0)).await.unwrap();
    if undone {
        let t = e.open_table("db/t", Some(&trx)).await.unwrap();
        assert!(t.open_index_using_name("new").await.is_err());
    } else {
        let t = e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut i = t.open_index_using_name("new").await.unwrap();
        i.set_cluster_access();
        i.first().await.unwrap();
        let mut r = i.clust_read_tuple_create();
        i.read_row(&mut r).await.unwrap();
        assert_eq!(r.read_u32(0).unwrap(), Some(2));
    }
    trx.commit().await.unwrap();
    all_freed(&e).await;
    assert_eq!(rows(&e, "db/t").await.len(), 2);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Tuples of before two TRUNCATEs, of which the second is undone, still belong
/// to their index.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tuples_after_an_undone_truncate(#[values(true, false)] own: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    let table = e.open_table("db/t", None).await.unwrap();
    let c = table.open_index_using_name("by_b").await.unwrap();
    let mut old = c.sec_search_tuple_create();
    old.write_u32(0, 70).unwrap();
    e.table_truncate("db/t").await.unwrap();
    let d = ddl(&e).await;
    truncate_low(&e, &d, "db/t").await;
    d.rollback().await.unwrap();
    let table = e.open_table("db/t", None).await.unwrap();
    let c = table.open_index_using_name("by_b").await.unwrap();
    let mut new = c.sec_search_tuple_create();
    new.copy_from(&old).unwrap();
    c.tuple_get_cluster_key(&old).unwrap();
}
