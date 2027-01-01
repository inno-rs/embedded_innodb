//! DROP TABLE and DROP DATABASE: until the commit nothing is gone, and after it
//! the trees and files go once nobody has the table open.

use std::path::Path;
use std::{sync::Arc, time::Duration};

use rstest::rstest;

use super::{
    api0ddl::check_is_there,
    api0meet_tests::{
        begin, cascade, constraint, create, ddl, delete, delete_with,
        files_gone, find, index_id, insert, insert_with, rows, schema, start,
        update, update_with, waits,
    },
    *,
};
use crate::{
    dict::{
        dict0boot::{SYS_COLUMNS, SYS_INDEXES, SYS_TABLES},
        dict0crea::{FkAction, ForeignKeySpec, SysTableWriter},
        dict0load::{SysKey, SysTableReader},
        dict0mem::{DictTable, FIL_NULL},
        dict0rec::{SysCols, SysIndexesRow, SysTablesRow},
    },
    ibuf::ibuf0types::ibuf_index,
    lock::lock0types::LockMode,
    rem::rem0types::IndexDef,
    srv::{Srv, srv0dict::SrvDdl},
    tests::test0rules::{Plant, plant},
};

/// The number of files in database `db`.
fn n_files(dir: &Path) -> usize {
    n_files_of(dir, "db")
}

fn n_files_of(dir: &Path, db: &str) -> usize {
    std::fs::read_dir(dir.join(db)).map_or(0, |d| d.count())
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

/// A table is dropped or created, and that is committed or undone. Who has had
/// it open since before learns from the mark that it may be gone, and then from
/// the dictionary that it is. So does a statement of a cursor.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_table_learns_that_it_is_gone(
    #[values("commit", "rollback", "savepoint")] end: &str,
    #[values("whole", "missing")] file: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let whole = file == "whole";
    if !whole {
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        std::fs::remove_file(dir.path().join("db/t.ibd")).unwrap();
        e = start(dir.path()).await;
        assert!(e.open_table("db/t", None).await.is_err());
    }
    let srv = e.srv().unwrap().clone();
    let t = srv.dict.table_check_if_in_cache(b"db/t").unwrap();
    assert_eq!(t.ibd_file_missing, !whole);
    let trx = begin(&e).await;
    let mut c = match whole {
        true => Some(e.open_table("db/t", Some(&trx)).await.unwrap()),
        false => None,
    };
    let seen = |t: &DictTable| {
        (t.shared.is_gone(), check_is_there(&srv, t.id, &t.shared).is_ok())
    };
    let (there, gone) = ((false, true), (true, false));
    assert_eq!(seen(&t), there);

    let d = ddl(&e).await;
    d.savepoint_take(b"s").await.unwrap();
    d.table_drop("db/t").await.unwrap();
    assert_eq!(seen(&t), gone);
    let mut s = TableSchema::new("db/new", TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    d.table_create(&s).await.unwrap();
    let new = srv.dict.table_check_if_in_cache(b"db/new").unwrap();
    assert_eq!(seen(&new), there);
    if end == "savepoint" {
        d.savepoint_rollback(Some(b"s")).await.unwrap();
        assert_eq!((seen(&t), seen(&new)), (there, gone));
    }
    match end {
        "rollback" => d.rollback().await.unwrap(),
        _ => d.commit().await.unwrap(),
    }
    let committed = end == "commit";
    let (old, new) = (seen(&t), seen(&new));
    assert_eq!(
        (old, new),
        if committed { (gone, there) } else { (there, gone) }
    );
    if let Some(c) = &mut c {
        let r = c.lock(LckMode::Ix).await.map_err(|e| e.code());
        let want = if committed { Err(DbErr::TableNotFound) } else { Ok(()) };
        assert_eq!(r, want);
    }
    drop(c);
    trx.commit().await.unwrap();
    drop((t, srv));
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

/// DROP DATABASE of two tables that refer to each other, so that neither can
/// be locked first as the parent. It locks both: if somebody has changed one, it
/// fails, and both stay.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_drop_of_a_circle(#[values("db/a", "db/b")] name: &str) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    for t in ["db/a", "db/b"] {
        create(&e, t, false, 10).await;
    }
    for (child, parent) in [("db/a", "b"), ("db/b", "a")] {
        let cols: (&[&str], &[&str]) = (&["b"], &["a"]);
        constraint(&e, child, parent, cols, FkAction::Restrict).await;
    }
    let holder = begin(&e).await;
    find(&mut e.open_table(name, Some(&holder)).await.unwrap(), 5)
        .await
        .unwrap();
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    let limit = Duration::from_secs(20);
    let r = tokio::time::timeout(limit, e.database_drop("db")).await;
    let r = r.expect("it runs for ever");
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    for t in ["db/a", "db/b"] {
        assert_eq!(rows(&e, t).await.len(), 10);
    }
    holder.commit().await.unwrap();
    e.database_drop("db").await.unwrap();
    all_freed(&e).await;
    assert!(!dir.path().join("db").exists());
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
    files_gone(&e, || n_files(dir.path()) < 2).await;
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
        all_freed(&e).await;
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

/// All descriptors of a tree have the same latch, however they came about: with
/// the table, for a new version of it after another DDL, by the load after an
/// undone DDL or because it had left the cache, and after a TRUNCATE. Other
/// trees have other latches.
async fn one_latch_for_each_tree(own: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    let srv = e.srv().unwrap().clone();
    let latches = &srv.io.pool_stack().unwrap().env.index_latches;
    let mut tables = Vec::new();
    create(&e, "db/t", false, 10).await;
    for step in [
        "", "index", "undone", "rename", "back", "load", "drop", "truncate",
        "truncate", "new", "",
    ] {
        let id = e.table_get_id("db/t").await.unwrap().0;
        match step {
            "" => {}
            "truncate" => drop(e.table_truncate("db/t").await.unwrap()),
            "load" => {
                let g = srv.dict.mutex_enter().await;
                srv.dict.table_remove_from_cache(id).unwrap();
                srv.unregister_table(id);
                drop(g);
            }
            _ => {
                let d = ddl(&e).await;
                match step {
                    "index" | "undone" => {
                        let mut s =
                            d.index_schema_create(step, "db/t").await.unwrap();
                        s.add_col("a", 0).unwrap();
                        d.index_create(&s).await.unwrap();
                    }
                    "rename" => {
                        d.table_rename("db/t", "db/u").await.unwrap();
                        d.table_rename("db/u", "db/t").await.unwrap();
                    }
                    "back" => d.table_rename("db/t", "db/u").await.unwrap(),
                    "drop" => {
                        let id = index_id(&e, "db/t", "index").await;
                        d.index_drop(id).await.unwrap();
                    }
                    _ => d.table_drop("db/t").await.unwrap(),
                }
                if matches!(step, "undone" | "back") {
                    d.rollback().await.unwrap();
                } else {
                    d.commit().await.unwrap();
                }
            }
        }
        if step == "new" {
            create(&e, "db/t", false, 0).await;
        }
        let trx = begin(&e).await;
        insert(&e, &trx, "db/t", (100 + tables.len() as u32, 1, 0))
            .await
            .unwrap();
        trx.commit().await.unwrap();
        let id = e.table_get_id("db/t").await.unwrap().0;
        tables.push(srv.row_table(id).unwrap());
    }
    let mut defs = Vec::new();
    for t in &tables {
        defs.extend(t.indexes.iter().map(|i| i.def.clone()));
    }
    defs.push(srv.ibuf.index().clone());
    defs.push(ibuf_index());
    let mut all: Vec<&IndexDef> = defs.iter().collect();
    all.extend(tables.iter().flat_map(|t| &t.indexes).map(|i| &i.def));
    all.push(srv.ibuf.index());
    let mut trees = 0;
    for (i, a) in all.iter().enumerate() {
        let first = all.iter().position(|b| same_root(a, b)).unwrap();
        trees += usize::from(first == i);
        for b in &all {
            let same = std::ptr::eq(latches.of(a), latches.of(b));
            assert_eq!(same, same_root(a, b), "{a:?} {b:?}");
        }
    }
    // The table has two indexes, and one more for a while. Pages can be used
    // again in the system tablespace.
    let versions = tables.iter().enumerate();
    let new = versions
        .filter(|(i, t)| !tables[..*i].iter().any(|o| Arc::ptr_eq(o, t)))
        .count();
    assert!(trees >= 6 && new >= 8, "{trees} trees, {new} versions");
    drop((tables, srv));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

fn same_root(a: &IndexDef, b: &IndexDef) -> bool {
    a.root_page_id() == b.root_page_id()
}

#[rstest]
fn every_tree_has_one_latch(#[values(true, false)] own: bool) {
    let run = || {
        let mut b = tokio::runtime::Builder::new_current_thread();
        let rt = b.enable_all().build().unwrap();
        rt.block_on(one_latch_for_each_tree(own));
    };
    run();
    plant(Some(Plant::OwnIndexLatch));
    let r = std::panic::catch_unwind(run);
    plant(None);
    assert!(r.is_err(), "a latch of its own isn't found");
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

/// Damages the definition of table `name`, and forgets the tables `cached`.
/// Either its primary index has no root, or the root of `db/u`, or its column
/// `b` has no row, or its primary index has the tablespace of `db/u`. In the
/// last three cases a column has no row, too.
pub(super) async fn damage(
    e: &Engine,
    name: &str,
    what: &str,
    cached: &[&str],
) {
    let srv = e.srv().unwrap().clone();
    let cache = |n: &str| srv.dict.table_check_if_in_cache(n.as_bytes());
    let table = cache(name).unwrap();
    let sys_indexes = cache(SYS_INDEXES).unwrap();
    let (id, primary) = (table.id, table.indexes[0].id);
    let page_no = match what {
        "no root" => Some(FIL_NULL),
        "root of another" => Some(cache("db/u").unwrap().indexes[0].page),
        _ => None,
    };
    if let Some(page_no) = page_no {
        srv.adapters
            .write_index_page_no(&sys_indexes, id, primary, page_no)
            .await
            .unwrap();
    }
    let t = srv.trx_sys.trx_allocate();
    let ops = SrvDdl::new(&srv, &t).await.unwrap();
    let first = Some(id.to_be_bytes().to_vec());
    if what == "space of another" {
        let key = SysKey::Eq(first.clone().unwrap());
        let clust = &sys_indexes.indexes[0];
        let rows = srv.adapters.scan(&sys_indexes, clust, &key).await;
        let mut row = SysIndexesRow::from_rec(&rows.unwrap()[0]).unwrap();
        row.space = cache("db/u").unwrap().space;
        let key = [first.clone(), Some(primary.to_be_bytes().to_vec())];
        let rec = row.to_rec(SysCols { trx_id: t.id(), roll_ptr: 0 });
        srv.adapters.update(t.id(), &sys_indexes, &key, rec).await.unwrap();
    }
    if what != "no root" {
        let cols = cache(SYS_COLUMNS).unwrap();
        let key = [first, Some(1u32.to_be_bytes().to_vec())];
        srv.adapters.delete_mark(t.id(), &cols, &key).await.unwrap();
    }
    drop(ops);
    t.commit().await.unwrap();
    for name in cached {
        srv.dict.table_remove_from_cache(cache(name).unwrap().id).unwrap();
    }
}

async fn is_damaged(e: &Engine, name: &str) {
    let r = e.open_table(name, None).await.map(drop);
    assert_eq!(r.unwrap_err().code(), DbErr::Corruption, "{name}");
}

async fn rename(e: &Engine, from: &str, to: &str) {
    let d = ddl(e).await;
    d.table_rename(from, to).await.unwrap();
    d.commit().await.unwrap();
}

/// A table with a damaged definition is dropped, alone or with its database.
/// After the commit its name is free, and nothing of `db/u` is gone. After a rollback, the table is there as it was. 1.0.6 can't drop it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_table_is_dropped(
    #[values("no root", "root of another", "no column", "space of another")]
    what: &str,
    #[values(true, false)] own: bool,
    #[values("commit", "rollback", "crash", "database")] end: &str,
) {
    if what == "space of another" && !own {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    let n = n_files(dir.path());
    let d = begin(&e).await;
    if end != "database" {
        // Its own lock doesn't keep it from the drop.
        let t = e.srv().unwrap().dict.table_check_if_in_cache(b"db/t");
        d.lock_table_wait(t.unwrap().id, LockMode::IX).await.unwrap();
    }
    damage(&e, "db/t", what, &["db/t"]).await;
    is_damaged(&e, "db/t").await;
    if end == "database" {
        // It has the root or the space of a table in another database.
        e.database_create("db2").await.unwrap();
        rename(&e, "db/u", "db2/u").await;
        e.database_drop("db").await.unwrap();
        e.database_create("db").await.unwrap();
        rename(&e, "db2/u", "db/u").await;
    } else {
        d.schema_lock_exclusive().await.unwrap();
        d.table_drop("db/t").await.unwrap();
        let r = d.table_drop("db/t").await;
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
        d.table_create(&schema("db/t", false)).await.unwrap();
        match end {
            "commit" => d.commit().await.unwrap(),
            "rollback" => d.rollback().await.unwrap(),
            _ => {
                d.schema_unlock().await.unwrap();
                let other = begin(&e).await;
                insert(&e, &other, "db/u", (100, 1, 0)).await.unwrap();
                other.commit().await.unwrap();
                e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
                drop(d);
                e = start_with(dir.path(), own).await;
            }
        }
    }
    let undone = matches!(end, "rollback" | "crash");
    for _ in 0..2 {
        assert_eq!(
            rows(&e, "db/u").await.len(),
            if end == "crash" { 21 } else { 20 }
        );
        if undone {
            is_damaged(&e, "db/t").await;
            assert_eq!(n_files(dir.path()), if own { n } else { 0 });
        } else {
            all_freed(&e).await;
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        e = start_with(dir.path(), own).await;
    }
    if undone {
        let d = ddl(&e).await;
        d.table_drop("db/t").await.unwrap();
        d.commit().await.unwrap();
    }
    if end == "commit" {
        assert_eq!(rows(&e, "db/t").await, []);
    } else {
        create(&e, "db/t", false, 7).await;
        assert_eq!(rows(&e, "db/t").await.len(), 7);
    }
    assert_eq!(rows(&e, "db/u").await[0], (0, 0, 0));
    assert_eq!(n_files(dir.path()), if own { n } else { 0 });
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A damaged table can't be dropped while a table refers to it, also not with
/// its database if that table is in another one.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_parent(#[values("db/c", "db/x", "db2/c")] child: &str) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.database_create("db2").await.unwrap();
    create(&e, "db/a", false, 5).await;
    create(&e, "db/p", false, 10).await;
    create(&e, child, false, 10).await;
    refers(&e, child, "db/p").await;
    damage(&e, "db/p", "no column", &["db/p", child]).await;
    is_damaged(&e, "db/p").await;
    let d = ddl(&e).await;
    let r = d.table_drop("db/p").await;
    assert_eq!(r.unwrap_err().code(), DbErr::CannotDropConstraint);
    d.rollback().await.unwrap();
    let r = e.database_drop("db").await;
    if child != "db2/c" {
        r.unwrap();
        not_found(&e, child).await;
    } else {
        assert_eq!(r.unwrap_err().code(), DbErr::CannotDropConstraint);
        is_damaged(&e, "db/p").await;
        assert_eq!(rows(&e, "db/a").await.len(), 5);
        assert_eq!(rows(&e, child).await.len(), 10);
        let d = ddl(&e).await;
        d.table_drop(child).await.unwrap();
        d.table_drop("db/p").await.unwrap();
        d.commit().await.unwrap();
    }
    all_freed(&e).await;
    create(&e, "db/p", false, 3).await;
    assert_eq!(rows(&e, "db/p").await.len(), 3);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The file of a table is missing, or is no tablespace, at two starts. The
/// table keeps its rows for the time when the file is back. Only a DROP
/// removes it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_without_its_file(#[values("missing", "empty")] file: &str) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let path = dir.path().join("db/t.ibd");
    let whole = std::fs::read(&path).unwrap();
    let lose = || match file {
        "missing" => std::fs::remove_file(&path).unwrap(),
        _ => std::fs::write(&path, vec![0; whole.len()]).unwrap(),
    };
    lose();
    for _ in 0..2 {
        let e = start(dir.path()).await;
        assert!(e.open_table("db/t", None).await.is_err());
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    std::fs::write(&path, &whole).unwrap();
    let e = start(dir.path()).await;
    assert_eq!(rows(&e, "db/t").await.len(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    lose();
    let e = start(dir.path()).await;
    // A transaction from before a crash can have a lock on it.
    let holder = begin(&e).await;
    assert!(e.open_table("db/t", None).await.is_err());
    let t = e.srv().unwrap().dict.table_check_if_in_cache(b"db/t").unwrap();
    holder.lock_table_wait(t.id, LockMode::IX).await.unwrap();
    let d = ddl(&e).await;
    d.savepoint_take(b"s").await.unwrap();
    let drops = tokio::spawn(async move {
        d.table_drop("db/t").await.unwrap();
        d.savepoint_rollback(Some(b"s")).await.unwrap();
        d.table_drop("db/t").await.unwrap();
        d.commit().await.unwrap();
    });
    assert!(waits(&e, &drops, 1).await);
    holder.commit().await.unwrap();
    drops.await.unwrap();
    all_freed(&e).await;
    create(&e, "db/t", false, 7).await;
    assert_eq!(rows(&e, "db/t").await.len(), 7);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// All undeleted rows of the system tables.
pub(super) async fn system_rows(e: &Engine) -> Vec<String> {
    use crate::dict::dict0boot::*;
    let srv = e.srv().unwrap().clone();
    let mut all = Vec::new();
    for name in [
        SYS_TABLES,
        SYS_COLUMNS,
        SYS_INDEXES,
        SYS_FIELDS,
        SYS_FOREIGN,
        SYS_FOREIGN_COLS,
    ] {
        let t = srv.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
        let rows = srv
            .adapters
            .scan(&t, &t.indexes[0], &SysKey::Prefix(vec![]))
            .await;
        for r in rows.unwrap().iter().filter(|r| !r.deleted) {
            all.push(format!("{name} {:?}", r.fields));
        }
    }
    all
}

/// Damages `db/t` so that a row names something of `db/u`, or nothing at all.
/// With `loads`, all of its columns stay.
async fn damage_more(e: &Engine, what: &str, loads: bool) {
    let srv = e.srv().unwrap().clone();
    let cache = |n: &str| srv.dict.table_check_if_in_cache(n.as_bytes());
    let (t, u) = (cache("db/t").unwrap(), cache("db/u").unwrap());
    let st = cache(SYS_TABLES).unwrap();
    let si = cache(SYS_INDEXES).unwrap();
    let cols = cache(SYS_COLUMNS).unwrap();
    let trx = srv.trx_sys.trx_allocate();
    let ops = SrvDdl::new(&srv, &trx).await.unwrap();
    let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
    let id = |id: u64| Some(id.to_be_bytes().to_vec());
    if matches!(what, "unknown type" | "file of another") {
        let key = SysKey::Eq(b"db/t".to_vec());
        let rows = srv.adapters.scan(&st, &st.indexes[0], &key).await;
        let mut row = SysTablesRow::from_rec(&rows.unwrap()[0]).unwrap();
        match what {
            "unknown type" => row.type_ = 0x7000_0000,
            _ => row.space = u.space,
        }
        let key = [Some(b"db/t".to_vec())];
        srv.adapters
            .update(trx.id(), &st, &key, row.to_rec(sc))
            .await
            .unwrap();
    }
    let from = if what == "index of another" { &u } else { &t };
    let key = SysKey::Eq(from.id.to_be_bytes().to_vec());
    let rows = srv.adapters.scan(&si, &si.indexes[0], &key).await.unwrap();
    for rec in rows.iter().filter(|r| !r.deleted) {
        let mut row = SysIndexesRow::from_rec(rec).unwrap();
        let first = row.id == from.indexes[0].id;
        let key = [id(from.id), id(row.id)];
        match what {
            "file of another" => row.space = u.space,
            "index id of another" if first => row.id = u.indexes[1].id,
            // The table can still be loaded.
            "id of by_b of another" if !first => row.id = u.indexes[1].id,
            "root far away" if first => row.page_no = 1_000_000,
            "index of another" if first => row.table_id = t.id,
            "no primary" if first => {
                let r = srv.adapters.delete_mark(trx.id(), &si, &key).await;
                r.unwrap();
                continue;
            }
            _ => continue,
        }
        // The key can change.
        srv.adapters.delete_mark(trx.id(), &si, &key).await.unwrap();
        srv.adapters.insert(trx.id(), &si, row.to_rec(sc)).await.unwrap();
    }
    if !loads && !matches!(what, "unknown type" | "no primary") {
        let key = [id(t.id), Some(1u32.to_be_bytes().to_vec())];
        srv.adapters.delete_mark(trx.id(), &cols, &key).await.unwrap();
    }
    drop(ops);
    trx.commit().await.unwrap();
    srv.dict.table_remove_from_cache(t.id).unwrap();
}

/// Drops `db/t`, once with a rollback, and makes a new one.
async fn drop_after_a_rollback(e: &Engine) {
    let before = system_rows(e).await;
    let d = ddl(e).await;
    d.table_drop("db/t").await.unwrap();
    d.rollback().await.unwrap();
    assert_eq!(system_rows(e).await, before, "the rollback");
    let d = ddl(e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    all_freed(e).await;
    create(e, "db/t", false, 7).await;
    assert_eq!(rows(e, "db/t").await.len(), 7);
}

async fn start_forced(dir: &Path) -> Engine {
    let mut cfg = super::api0lsn_tests::config_in(dir);
    cfg.set_int("force_recovery", 1).unwrap();
    Engine::startup(cfg, Some("Barracuda")).await.unwrap()
}

/// A row of a damaged table names something of `db/u`. The DROP takes nothing
/// away from `db/u`, and the name can be used again.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_row_names_another_table(
    #[values(
        "file of another",
        "root far away",
        "index of another",
        "no primary",
        "index id of another",
        "id of by_b of another",
        "unknown type"
    )]
    what: &str,
    #[values(true, false)] own: bool,
    // The table is loaded all the same, or a part of it.
    #[values(true, false)] forced: bool,
) {
    if what == "file of another" && !own {
        return;
    }
    // The pages of such a tree can't be freed, and the shutdown says so.
    if what == "root far away" && !own && forced {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    let srv = e.srv().unwrap().clone();
    let u = srv.dict.table_check_if_in_cache(b"db/u").unwrap();
    damage_more(&e, what, forced).await;
    if what != "index of another" {
        // The damage alone doesn't hurt `db/u`.
        srv.dict.table_remove_from_cache(u.id).unwrap();
        e.open_table("db/u", None).await.unwrap();
    }
    if forced {
        drop(srv);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        e = start_forced(dir.path()).await;
        let d = ddl(&e).await;
        d.table_drop("db/t").await.unwrap();
        d.commit().await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        e = start_with(dir.path(), own).await;
        all_freed(&e).await;
        create(&e, "db/t", false, 7).await;
    } else {
        drop(srv);
        drop_after_a_rollback(&e).await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    e = start_with(dir.path(), own).await;
    all_freed(&e).await;
    let file = dir.path().join("db/u.ibd").exists();
    let srv = e.srv().unwrap().clone();
    let root = {
        use crate::fut::fut0fut::FilePages as _;
        let mut m = srv.io.mtr().await.unwrap();
        let i = &u.indexes[0];
        let r = m.page(i.space, i.page).await;
        let r = r.map(crate::page::page0page::page_get_index_id);
        m.commit().await.unwrap();
        r.map(|r| r == i.id)
    };
    assert_eq!(file, own, "the file of db/u is gone");
    assert_eq!(root, Ok(true), "the pages of db/u are freed");
    if what != "index of another" {
        assert_eq!(rows(&e, "db/u").await.len(), 20);
    }
    assert_eq!(rows(&e, "db/t").await.len(), 7);
    drop(srv);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Somebody has a lock on a damaged table. Neither it nor its database is
/// dropped, and the other tables of the database are as before.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_on_a_damaged_table(
    #[values(true, false)] own: bool,
    #[values("db/t", "db/z")] name: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/u", false, 20).await;
    create(&e, name, false, 10).await;
    let holder = begin(&e).await;
    let id = e.table_get_id(name).await.unwrap().0;
    holder.lock_table_wait(id, LockMode::IX).await.unwrap();
    damage(&e, name, "no column", &[name]).await;
    let before = system_rows(&e).await;
    let d = ddl(&e).await;
    let r = d.table_drop(name).await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableIsBeingUsed);
    d.commit().await.unwrap();
    assert_eq!(system_rows(&e).await, before);
    let r = e.database_drop("db").await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableIsBeingUsed);
    assert_eq!(system_rows(&e).await, before);
    assert_eq!(rows(&e, "db/u").await.len(), 20);
    assert_eq!(dir.path().join("db").exists(), own);
    holder.commit().await.unwrap();
    e.database_drop("db").await.unwrap();
    all_freed(&e).await;
    assert!(!dir.path().join("db").exists());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A damaged child, and a damaged table that refers to itself, are dropped with
/// the rows of their constraints. New tables of the names have none.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_constraints_of_a_damaged_table(
    #[values("commit", "rollback", "database")] end: &str,
    #[values(true, false)] parent_cached: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.database_create("db2").await.unwrap();
    create(&e, "db2/p", false, 10).await;
    create(&e, "db/c", false, 10).await;
    refers(&e, "db/c", "db2/p").await;
    refers(&e, "db/c", "db/c").await;
    let cached: &[&str] =
        if parent_cached { &["db/c"] } else { &["db/c", "db2/p"] };
    damage(&e, "db/c", "no column", cached).await;
    is_damaged(&e, "db/c").await;
    let before = system_rows(&e).await;
    let n = |rows: &[String]| {
        rows.iter().filter(|r| r.starts_with("SYS_FOREIGN")).count()
    };
    assert_eq!(n(&before), 4);
    match end {
        "database" => e.database_drop("db").await.unwrap(),
        _ => {
            let d = ddl(&e).await;
            d.table_drop("db/c").await.unwrap();
            if end == "rollback" {
                d.rollback().await.unwrap();
                assert_eq!(system_rows(&e).await, before);
                is_damaged(&e, "db/c").await;
                let d = ddl(&e).await;
                d.table_drop("db/c").await.unwrap();
                d.commit().await.unwrap();
            } else {
                d.commit().await.unwrap();
            }
        }
    }
    assert_eq!(n(&system_rows(&e).await), 0);
    create(&e, "db/c", false, 0).await;
    let trx = begin(&e).await;
    insert(&e, &trx, "db/c", (1, 777, 0)).await.unwrap();
    delete(&e, &trx, "db2/p", 3).await.unwrap();
    trx.commit().await.unwrap();
    let d = ddl(&e).await;
    d.table_drop("db2/p").await.unwrap();
    d.commit().await.unwrap();
    all_freed(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Gives the row of table `name` in SYS_TABLES the space `space`.
async fn set_space(e: &Engine, name: &str, space: u32) {
    let srv = e.srv().unwrap().clone();
    let st = srv.dict.table_check_if_in_cache(SYS_TABLES.as_bytes()).unwrap();
    let key = SysKey::Eq(name.as_bytes().to_vec());
    let row = srv.adapters.scan(&st, &st.indexes[0], &key).await.unwrap();
    let mut row = SysTablesRow::from_rec(&row[0]).unwrap();
    row.space = space;
    let trx = srv.trx_sys.trx_allocate();
    let ops = SrvDdl::new(&srv, &trx).await.unwrap();
    let rec = row.to_rec(SysCols { trx_id: trx.id(), roll_ptr: 0 });
    let key = [Some(name.as_bytes().to_vec())];
    srv.adapters.update(trx.id(), &st, &key, rec).await.unwrap();
    drop(ops);
    trx.commit().await.unwrap();
}

/// Gives the rows of table `name` in SYS_INDEXES the space `space`.
async fn set_index_space(e: &Engine, name: &str, space: u32) {
    let srv = e.srv().unwrap().clone();
    let cache = |n: &str| srv.dict.table_check_if_in_cache(n.as_bytes());
    let id = cache(name).unwrap().id.to_be_bytes().to_vec();
    let si = cache(SYS_INDEXES).unwrap();
    let key = SysKey::Eq(id.clone());
    let all = srv.adapters.scan(&si, &si.indexes[0], &key).await.unwrap();
    let trx = srv.trx_sys.trx_allocate();
    let ops = SrvDdl::new(&srv, &trx).await.unwrap();
    for rec in all.iter().filter(|r| !r.deleted) {
        let mut row = SysIndexesRow::from_rec(rec).unwrap();
        row.space = space;
        let key = [Some(id.clone()), Some(row.id.to_be_bytes().to_vec())];
        let rec = row.to_rec(SysCols { trx_id: trx.id(), roll_ptr: 0 });
        srv.adapters.update(trx.id(), &si, &key, rec).await.unwrap();
    }
    drop(ops);
    trx.commit().await.unwrap();
}

/// The file of `db/u` stays when the damaged table `db/t` is dropped, which has
/// the same space in its row. In one case the row of `db/u` is wrong, too, so
/// that only the name of the file shows whose it is. In another, `db/u` was
/// dropped before, but a cursor still reads it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_table_and_a_file_of_two(
    #[values("space of t", "space of u", "only the name", "open file")]
    what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    let srv = e.srv().unwrap().clone();
    let cache = |n: &str| srv.dict.table_check_if_in_cache(n.as_bytes());
    let (t, u) = (cache("db/t").unwrap(), cache("db/u").unwrap());
    let trx = begin(&e).await;
    let mut c = e.open_table("db/u", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let d = ddl(&e).await;
    if what == "only the name" {
        set_space(&e, "db/u", 900).await;
    }
    match what {
        "space of t" => set_space(&e, "db/u", t.space).await,
        _ => set_space(&e, "db/t", u.space).await,
    }
    if what == "open file" {
        d.table_drop("db/u").await.unwrap();
    }
    damage(&e, "db/t", "no column", &["db/t"]).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    srv.free_dropped_indexes(true).await.unwrap();
    let mut n = 1;
    while c.next().await.is_ok() {
        n += 1;
    }
    assert_eq!(n, 20);
    drop(c);
    trx.commit().await.unwrap();
    all_freed(&e).await;
    assert!(dir.path().join("db/t.ibd").exists());
    let u_stays = what != "open file";
    assert_eq!(dir.path().join("db/u.ibd").exists(), u_stays);
    create(&e, "db/t", false, 7).await;
    assert_eq!(rows(&e, "db/t").await.len(), 7);
    drop(srv);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The rows of `db/t` name the file of `db/u`, but the table can be loaded. A
/// DROP leaves the file alone, and a TRUNCATE is refused.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loadable_table_names_the_file_of_another(
    #[values(true, false)] own: bool,
    #[values(true, false)] indexes_only: bool,
    #[values("drop", "start", "rollback", "database", "truncate")] what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    e.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
    e.database_create("db2").await.unwrap();
    create(&e, "db2/u", false, 20).await;
    let srv = e.srv().unwrap().clone();
    let cache = |n: &str| srv.dict.table_check_if_in_cache(n.as_bytes());
    let (t, u) = (cache("db/t").unwrap(), cache("db2/u").unwrap());
    set_index_space(&e, "db/t", u.space).await;
    if !indexes_only {
        set_space(&e, "db/t", u.space).await;
    }
    srv.dict.table_remove_from_cache(t.id).unwrap();
    if what == "start" {
        // It gives the files the names of their tables.
        drop(srv);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        e = start(dir.path()).await;
    }
    let srv = e.srv().unwrap().clone();
    let cache = |n: &str| srv.dict.table_check_if_in_cache(n.as_bytes());
    let trx = begin(&e).await;
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let d = ddl(&e).await;
    match what {
        "truncate" => {
            d.rollback().await.unwrap();
            let r = e.table_truncate("db/t").await.map(drop);
            assert_eq!(r.unwrap_err().code(), DbErr::Corruption);
        }
        "database" => {
            d.rollback().await.unwrap();
            e.database_drop("db").await.unwrap();
        }
        _ => {
            d.table_drop("db/t").await.unwrap();
            match what {
                "rollback" => d.rollback().await.unwrap(),
                _ => d.commit().await.unwrap(),
            }
        }
    }
    // A file that goes waits for the cursor.
    srv.free_dropped_indexes(true).await.unwrap();
    let n = n_files(dir.path()) + n_files_of(dir.path(), "db2");
    assert_eq!(n, 1 + usize::from(own));
    drop(c);
    trx.commit().await.unwrap();
    all_freed(&e).await;
    let there = matches!(what, "rollback" | "truncate");
    assert_eq!(cache("db/t").is_some_and(|t| !t.dropped), there);
    if !there {
        create(&e, "db/t", false, 7).await;
    }
    drop(srv);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start(dir.path()).await;
    all_freed(&e).await;
    assert_eq!(rows(&e, "db2/u").await.len(), 20);
    if there {
        let d = ddl(&e).await;
        d.table_drop("db/t").await.unwrap();
        d.commit().await.unwrap();
        all_freed(&e).await;
        assert_eq!(rows(&e, "db2/u").await.len(), 20);
    } else {
        assert_eq!(rows(&e, "db/t").await.len(), 7);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// As before, but the file has kept its temporary name, which has no table in
/// it, and `db/u` is damaged, too, so that it isn't in the cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loadable_table_names_a_file_with_a_temporary_name() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    std::fs::write(dir.path().join("db/u.ibd"), b"another file").unwrap();
    create(&e, "db/u", false, 20).await;
    let srv = e.srv().unwrap().clone();
    let cache = |n: &str| srv.dict.table_check_if_in_cache(n.as_bytes());
    let (t, u) = (cache("db/t").unwrap(), cache("db/u").unwrap());
    let file = dir.path().join(format!("db/#ddl-{}.ibd", u.space));
    assert!(file.exists());
    set_index_space(&e, "db/t", u.space).await;
    set_space(&e, "db/t", u.space).await;
    srv.dict.table_remove_from_cache(t.id).unwrap();
    damage(&e, "db/u", "no column", &["db/u"]).await;
    e.open_table("db/t", None).await.map(drop).unwrap();
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    all_freed(&e).await;
    assert!(file.exists(), "the file of db/u is gone");
    drop(srv);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The file of a dropped table has another name than the table, because it was
/// renamed or created by the same transaction, or because another file has the
/// name. It is deleted all the same.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_table_whose_file_has_another_name(
    #[values("renamed", "created", "taken")] what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    e.database_create("db2").await.unwrap();
    let taken = dir.path().join("db2/v.ibd");
    let mut d = ddl(&e).await;
    if what == "created" {
        d.table_create(&schema("db/n", false)).await.unwrap();
        d.table_rename("db/n", "db2/v").await.unwrap();
    } else {
        if what == "taken" {
            std::fs::write(&taken, b"another file").unwrap();
        }
        d.table_rename("db/t", "db2/v").await.unwrap();
    }
    if what == "taken" {
        d.commit().await.unwrap();
        assert!(dir.path().join("db/t.ibd").exists());
        d = ddl(&e).await;
    }
    d.table_drop("db2/v").await.unwrap();
    d.commit().await.unwrap();
    all_freed(&e).await;
    assert_eq!(n_files(dir.path()), usize::from(what == "created"));
    assert_eq!(taken.exists(), what == "taken");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Changes rows of `db/t` in the system tables so that they name something of
/// `db/u` or something wrong. The table can still be loaded, unless `hidden`,
/// which takes away a column, too.
async fn misname(e: &Engine, what: &str, hidden: bool) {
    let srv = e.srv().unwrap().clone();
    let cache = |n: &str| srv.dict.table_check_if_in_cache(n.as_bytes());
    let (t, u) = (cache("db/t").unwrap(), cache("db/u").unwrap());
    let (si, cols) =
        (cache(SYS_INDEXES).unwrap(), cache(SYS_COLUMNS).unwrap());
    if what == "space of another" {
        set_space(e, "db/t", u.space).await;
    }
    let trx = srv.trx_sys.trx_allocate();
    let ops = SrvDdl::new(&srv, &trx).await.unwrap();
    let sc = SysCols { trx_id: trx.id(), roll_ptr: 0 };
    let id = |id: u64| Some(id.to_be_bytes().to_vec());
    let from = if what == "index of another" { &u } else { &t };
    let key = SysKey::Eq(from.id.to_be_bytes().to_vec());
    let recs = srv.adapters.scan(&si, &si.indexes[0], &key).await.unwrap();
    for rec in recs.iter().filter(|r| !r.deleted) {
        let mut row = SysIndexesRow::from_rec(rec).unwrap();
        let key = [id(from.id), id(row.id)];
        let first = row.id == from.indexes[0].id;
        match what {
            "space of another" => row.space = u.space,
            "id of another" if !first => row.id = u.indexes[1].id,
            "root of another" if first => row.page_no = u.indexes[0].page,
            "root of by_b" if first => row.page_no = t.indexes[1].page,
            "root far away" if first => row.page_no = 1_000_000,
            "index of another" if first => row.table_id = t.id,
            "no root" if first => row.page_no = FIL_NULL,
            _ => continue,
        }
        srv.adapters.delete_mark(trx.id(), &si, &key).await.unwrap();
        srv.adapters.insert(trx.id(), &si, row.to_rec(sc)).await.unwrap();
    }
    if hidden {
        let key = [id(t.id), Some(1u32.to_be_bytes().to_vec())];
        srv.adapters.delete_mark(trx.id(), &cols, &key).await.unwrap();
    }
    drop(ops);
    trx.commit().await.unwrap();
}

fn files(dir: &Path) -> Vec<String> {
    let Ok(d) = std::fs::read_dir(dir.join("db")) else { return vec![] };
    let mut all: Vec<_> =
        d.map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
    all.sort();
    all
}

/// `db/t`, whose rows or file are wrong, is dropped. The rows of `db/u` stay,
/// and a new table can have the name, now and after the next start.
/// `level`: the DROP comes with this `force_recovery`.
async fn review_drop(
    dir: &Path,
    label: &str,
    level: u32,
    own: bool,
    u: usize,
) {
    use super::api0force_tests as force;
    let wait = Duration::from_secs(20);
    let db = force::start(dir, level).await.unwrap();
    let e = &db.engine;
    e.cfg_set("file_per_table", CfgValue::Bool(own)).unwrap();
    let r = e.open_table("db/t", None).await.map(drop);
    println!("RESULT {label}: open {:?}", r.map_err(|e| e.code()));
    let r = e.open_table("db/u", None).await.map(drop);
    println!("RESULT {label}: before db/u {:?}", r.map_err(|e| e.code()));
    let d = ddl(e).await;
    let r = d.table_drop("db/t").await.map_err(|e| e.code());
    let c = d.commit().await.map_err(|e| e.code());
    let srv = e.srv().unwrap().clone();
    let freed =
        tokio::time::timeout(wait, srv.free_dropped_indexes(true)).await;
    println!("RESULT {label}: drop {r:?} {c:?} freed {freed:?}");
    println!("RESULT {label}: left {} {:?}", n_left(&srv).await, files(dir));
    drop(srv);
    if level == 0 && r.is_ok() {
        create(e, "db/t", false, 7).await;
        assert_eq!(rows(e, "db/t").await.len(), 7);
    }
    let down = db.engine.shutdown(ShutdownMode::Normal);
    let down = tokio::time::timeout(wait, down).await;
    println!("RESULT {label}: end {down:?}");
    for i in 0..2 {
        let e = start_with(dir, own).await;
        let srv = e.srv().unwrap().clone();
        let r =
            tokio::time::timeout(wait, srv.free_dropped_indexes(true)).await;
        let left = n_left(&srv).await;
        println!(
            "RESULT {label}: start {i} {r:?} left {left} {:?}",
            files(dir)
        );
        drop(srv);
        if i == 0 && level > 0 && r_is_not_there(&e, "db/t").await {
            create(&e, "db/t", false, 7).await;
        }
        let t = e.open_table("db/t", None).await.map(drop);
        println!("RESULT {label}: db/t {:?}", t.map_err(|e| e.code()));
        let r = e.open_table("db/u", None).await.map(drop);
        println!("RESULT {label}: db/u {:?}", r.map_err(|e| e.code()));
        if u > 0 {
            assert_eq!(rows(&e, "db/u").await.len(), u, "{label}");
        }
        assert_eq!(rows(&e, "db/t").await.len(), 7, "{label}");
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

async fn r_is_not_there(e: &Engine, name: &str) -> bool {
    e.table_get_id(name).await.is_err()
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_wrong_row_and_a_drop(
    #[values(
        "space of another",
        "id of another",
        "root of another",
        "root of by_b",
        "root far away",
        "index of another",
        "no root"
    )]
    what: &str,
    #[values(true, false)] own: bool,
    #[values(true, false)] hidden: bool,
    #[values(0, 1)] level: u32,
) {
    if what == "space of another" && !own {
        return;
    }
    // The pages of such a tree can't be freed, and the shutdown says so.
    if what == "root far away" && !own && !hidden {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    let srv = e.srv().unwrap().clone();
    let u = srv.dict.table_check_if_in_cache(b"db/u").unwrap();
    misname(&e, what, hidden).await;
    drop(srv);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let label = format!("{what} own {own} hidden {hidden} level {level}");
    // Without its index row it can't be opened anyway. Its pages must stay.
    let n = if what == "index of another" { 0 } else { 20 };
    review_drop(dir.path(), &label, level, own, n).await;
    let e = start_with(dir.path(), own).await;
    let root = {
        use crate::fut::fut0fut::FilePages as _;
        let srv = e.srv().unwrap();
        let mut m = srv.io.mtr().await.unwrap();
        let i = &u.indexes[0];
        let r = m.page(i.space, i.page).await;
        let r = r.map(crate::page::page0page::page_get_index_id);
        m.commit().await.unwrap();
        r.map(|r| r == i.id)
    };
    assert_eq!(root, Ok(true), "{label}: the root of db/u");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The file of a healthy table is damaged when it is dropped.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_wrong_file_and_a_drop(
    #[values("zero root", "garbage root", "short", "first page only")]
    what: &str,
) {
    use std::os::unix::fs::FileExt as _;
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), true).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    let t = e.srv().unwrap().dict.table_check_if_in_cache(b"db/t").unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let root = u64::from(t.indexes[0].page) * 16384;
    let path = dir.path().join("db/t.ibd");
    let f = std::fs::File::options().write(true).open(&path).unwrap();
    match what {
        "zero root" => f.write_all_at(&[0; 16384], root).unwrap(),
        "garbage root" => f.write_all_at(&[7; 16384], root).unwrap(),
        "short" => f.set_len(root).unwrap(),
        _ => f.set_len(16384).unwrap(),
    }
    drop(f);
    review_drop(dir.path(), what, 0, true, 20).await;
}

/// `db/t` names the space of `db/u`, and the read of the root fails when the
/// file is to be deleted.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_an_unreadable_root_and_a_drop(
    #[values(true, false)] foreign: bool,
    #[values(true, false)] lasting: bool,
) {
    use super::api0force_tests as force;
    use crate::buf::pool::api::BufferPool as _;
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), true).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    if foreign {
        misname(&e, "space of another", false).await;
    }
    let t = e.srv().unwrap().dict.table_check_if_in_cache(b"db/t").unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let db = force::start(dir.path(), 0).await.unwrap();
    let srv = db.engine.srv().unwrap().clone();
    let d = ddl(&db.engine).await;
    d.table_drop("db/t").await.unwrap();
    srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await.unwrap();
    srv.stack.pool.ensure_free(400).await.ok();
    if lasting {
        db.io.fail_reads_of(Some(t.indexes[0].page));
    } else {
        db.io.fail_read_of(t.indexes[0].page);
    }
    d.commit().await.unwrap();
    let r = srv.free_dropped_indexes(true).await;
    let failed = db.io.read_of_failed();
    db.io.fail_reads_of(None);
    println!("RESULT foreign {foreign} lasting {lasting}: {failed} {r:?}");
    all_freed(&db.engine).await;
    println!("RESULT files {:?}", files(dir.path()));
    drop(srv);
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_with(dir.path(), true).await;
    println!("RESULT files {:?}", files(dir.path()));
    assert!(dir.path().join("db/u.ibd").exists(), "the file of db/u is gone");
    assert_eq!(rows(&e, "db/u").await.len(), 20);
    assert_eq!(dir.path().join("db/t.ibd").exists(), foreign);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The clean-up at a start after a crash of an older version drops a table
/// that has no root any more. Its file goes, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_the_clean_up_of_a_table_without_a_root() {
    use crate::trx::trx0types::TrxDictOp;
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), true).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    let srv = e.srv().unwrap().clone();
    let id = e.table_get_id("db/t").await.unwrap().0;
    damage(&e, "db/t", "no root", &["db/t"]).await;
    let trx = srv.trx_sys.trx_allocate();
    let latch = srv.dict.lock_data_dictionary().await;
    let ops = SrvDdl::new(&srv, &trx).await.unwrap();
    let ddl = ops.ddl();
    ddl.cleanup_after_rollback(&latch, &ops.dtrx, TrxDictOp::Table, id)
        .await
        .unwrap();
    drop((ops, latch));
    drop(srv);
    drop(trx);
    println!("RESULT left {}", n_left(e.srv().unwrap()).await);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_with(dir.path(), true).await;
    all_freed(&e).await;
    println!("RESULT files {:?}", files(dir.path()));
    let gone = !dir.path().join("db/t.ibd").exists();
    create(&e, "db/t", false, 7).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_with(dir.path(), true).await;
    assert_eq!(rows(&e, "db/t").await.len(), 7);
    println!("RESULT files {:?}", files(dir.path()));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert!(gone, "the file stays");
}

/// A crash at the `n`-th write of a CREATE TABLE leaves either the table or
/// nothing, also no file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_crash_in_a_create() {
    use super::api0force_tests as force;
    let setup = tempfile::tempdir().unwrap();
    let e = start_with(setup.path(), true).await;
    create(&e, "db/u", false, 20).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let (mut made, mut bad) = (0, Vec::new());
    for n in 1..60 {
        let dir = tempfile::tempdir().unwrap();
        for f in std::fs::read_dir(setup.path()).unwrap() {
            let f = f.unwrap();
            if f.file_type().unwrap().is_file() {
                std::fs::copy(f.path(), dir.path().join(f.file_name()))
                    .unwrap();
            }
        }
        std::fs::create_dir(dir.path().join("db")).unwrap();
        let u = "db/u.ibd";
        std::fs::copy(setup.path().join(u), dir.path().join(u)).unwrap();
        let db = force::start(dir.path(), 0).await.unwrap();
        db.engine.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
        let srv = db.engine.srv().unwrap().clone();
        let d = ddl(&db.engine).await;
        db.io.crash_after(n, n, false);
        let _ = d.table_create(&schema("db/t", false)).await;
        // The log has all of the CREATE so far, but it isn't committed.
        let _ = srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await;
        if n % 2 == 0 {
            let _ = d.commit().await;
        }
        let crashed = db.io.crashed();
        db.io.crash_now();
        drop(srv);
        let _ = db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
        let e = start_with(dir.path(), true).await;
        let there = !r_is_not_there(&e, "db/t").await;
        e.srv().unwrap().free_dropped_indexes(true).await.unwrap();
        let left = n_left(e.srv().unwrap()).await;
        let f = files(dir.path());
        println!("RESULT create {n} {crashed} {there} {left} {f:?}");
        made += u32::from(there);
        // `CrashIo` loses the writes of the commit, but not the new name that
        // the file gets after it.
        let renamed = crashed && n % 2 == 0;
        if left != 0 || !renamed && f.len() != 1 + usize::from(there) {
            bad.push((n, there, f));
        }
        if !there {
            create(&e, "db/t", false, 7).await;
            assert_eq!(rows(&e, "db/t").await.len(), 7);
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    println!("RESULT made {made}");
    assert!(bad.is_empty(), "{bad:?}");
}

/// The file of a dropped table stayed. The table that has its name now is
/// renamed and dropped, and then the database.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_the_name_of_a_file_that_stayed() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), true).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    misname(&e, "root of by_b", false).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_with(dir.path(), true).await;
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    all_freed(&e).await;
    create(&e, "db/t", false, 7).await;
    println!("RESULT stayed {:?}", files(dir.path()));
    rename(&e, "db/t", "db/v").await;
    assert_eq!(rows(&e, "db/v").await.len(), 7);
    rename(&e, "db/v", "db/t").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_with(dir.path(), true).await;
    assert_eq!(rows(&e, "db/t").await.len(), 7);
    let r = e.table_truncate("db/t").await.map(drop);
    println!("RESULT stayed truncate {:?}", r.map_err(|e| e.code()));
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    all_freed(&e).await;
    println!("RESULT stayed after a drop {:?}", files(dir.path()));
    let r = e.database_drop("db").await.map_err(|e| e.code());
    println!("RESULT stayed database {r:?} {:?}", files(dir.path()));
    create(&e, "db/t", false, 5).await;
    assert_eq!(rows(&e, "db/t").await.len(), 5);
    println!("RESULT stayed at the end {:?}", files(dir.path()));
    let down = e.shutdown(ShutdownMode::Normal);
    tokio::time::timeout(Duration::from_secs(20), down)
        .await
        .unwrap()
        .unwrap();
}

/// As `review_a_wrong_row_and_a_drop`, but nobody has opened `db/u` since the
/// start, so that it isn't cached. `u_first`: it is older than `db/t`.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_drop_without_the_other_table(
    #[values("id of another", "index of another", "space of another")]
    what: &str,
    #[values(true, false)] own: bool,
    #[values(true, false)] u_first: bool,
    #[values(0, 1)] level: u32,
) {
    use super::api0force_tests as force;
    if what == "space of another" && !own {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    if u_first {
        create(&e, "db/u", false, 20).await;
    }
    create(&e, "db/t", false, 10).await;
    if !u_first {
        create(&e, "db/u", false, 20).await;
    }
    let u = e.srv().unwrap().dict.table_check_if_in_cache(b"db/u").unwrap();
    misname(&e, what, false).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    let db = force::start(dir.path(), level).await.unwrap();
    let srv = db.engine.srv().unwrap().clone();
    let cached = srv.dict.table_check_if_in_cache(b"db/u").is_some();
    let d = ddl(&db.engine).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    println!("RESULT {what} {own} {u_first} {level}: cached {cached}");
    drop(srv);
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();

    let e = start_with(dir.path(), own).await;
    all_freed(&e).await;
    let root = {
        use crate::fut::fut0fut::FilePages as _;
        let srv = e.srv().unwrap();
        let mut m = srv.io.mtr().await.unwrap();
        let i = &u.indexes[0];
        let r = m.page(i.space, i.page).await;
        let r = r.map(crate::page::page0page::page_get_index_id);
        m.commit().await.unwrap();
        r.map(|r| r == i.id)
    };
    let open = e.open_table("db/u", None).await.map(drop);
    println!(
        "RESULT {what} {own} {u_first} {level}: root {root:?} db/u {:?}",
        open.map_err(|e| e.code())
    );
    assert_eq!(root, Ok(true), "the root of db/u");
    if what != "index of another" {
        assert_eq!(rows(&e, "db/u").await.len(), 20);
    }
    create(&e, "db/t", false, 7).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The file of `db/u` has kept its temporary name, because another file has
/// the right one. The rows of `db/t` name this file.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_file_with_a_temporary_name(
    #[values(true, false)] cached: bool,
    #[values(true, false)] hidden: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), true).await;
    create(&e, "db/t", false, 10).await;
    std::fs::write(dir.path().join("db/u.ibd"), b"another file").unwrap();
    create(&e, "db/u", false, 20).await;
    misname(&e, "space of another", hidden).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    println!("RESULT temporary {cached} {hidden}: {:?}", files(dir.path()));
    let e = start_with(dir.path(), true).await;
    if cached {
        assert_eq!(rows(&e, "db/u").await.len(), 20);
    }
    let d = ddl(&e).await;
    d.table_drop("db/t").await.unwrap();
    d.commit().await.unwrap();
    all_freed(&e).await;
    println!("RESULT temporary {cached} {hidden}: {:?}", files(dir.path()));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_with(dir.path(), true).await;
    assert_eq!(rows(&e, "db/u").await.len(), 20);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Other DDL of the transaction comes before the DROP of a healthy table. All
/// of its trees are noted, and go.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_healthy_drop_frees_all(
    #[values(true, false)] own: bool,
    #[values(
        "nothing",
        "create index",
        "drop index",
        "undone index",
        "undone drop index",
        "truncate",
        "rename"
    )]
    what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), own).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 20).await;
    // The trees stay until it is closed.
    let open = e.open_table("db/t", None).await.unwrap();
    let d = ddl(&e).await;
    let by_b = index_id(&e, "db/t", "by_b").await;
    d.savepoint_take(b"s").await.unwrap();
    let mut name = "db/t";
    let mut left = if own { 1 } else { 2 };
    match what {
        "create index" | "undone index" => {
            let mut s = d.index_schema_create("by_b2", "db/t").await.unwrap();
            s.add_col("b", 0).unwrap();
            d.index_create(&s).await.unwrap();
            left += usize::from(!own && what == "create index");
        }
        "drop index" | "undone drop index" => {
            d.index_drop(by_b).await.unwrap();
        }
        "rename" => {
            d.table_rename("db/t", "db/r").await.unwrap();
            name = "db/r";
        }
        "truncate" => {
            let t = e.srv().unwrap().dict.table_check_if_in_cache(b"db/t");
            d.truncate_low(t.unwrap(), false).await.unwrap();
        }
        _ => {}
    }
    if what.starts_with("undone") {
        d.savepoint_rollback(Some(b"s")).await.unwrap();
    }
    d.table_drop(name).await.unwrap();
    d.commit().await.unwrap();
    let srv = e.srv().unwrap().clone();
    let n = n_left(&srv).await;
    println!("RESULT healthy {own} {what}: {n} of {left}");
    drop(open);
    all_freed(&e).await;
    assert_eq!(files(dir.path()).len(), usize::from(own));
    assert_eq!(rows(&e, "db/u").await.len(), 20);
    drop(srv);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    // With a file of its own, a dropped index has a row, too.
    assert!(n >= left, "{n} of {left}");
}
