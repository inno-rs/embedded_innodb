//! DROP INDEX as a part of a transaction: until the commit it only marks the
//! index, and the tree is freed once nobody can use it any more.

use std::time::Duration;

use rstest::rstest;

use super::{
    api0meet_tests::{
        begin, create, ddl, delete, delete_with, foreign_key, index_id,
        insert, n_indexes, rows, start, update_with, waits,
    },
    *,
};
use crate::{
    dict::{dict0boot::SYS_INDEXES, dict0crea::SysTableWriter},
    fsp::fsp0io::FspIo,
    row::row0test::scan,
};

async fn create_by_b(trx: &Trx) {
    let mut i = trx.index_schema_create("by_b", "db/t").await.unwrap();
    i.add_col("b", 0).unwrap();
    trx.index_create(&i).await.unwrap();
}

/// The dropped indexes that the system tables still name.
async fn left(e: &Engine) -> Vec<u64> {
    let srv = e.srv().unwrap();
    let g = srv.dict.mutex_enter().await;
    let rows = srv.loader().dropped_indexes(&g).await.unwrap();
    rows.iter().map(|r| r.id).collect()
}

/// Waits until the trees of all dropped indexes are freed.
async fn all_freed(e: &Engine) {
    let freed = async {
        while !left(e).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), freed).await.unwrap();
}

async fn purge_all(e: &Engine) {
    let srv = e.srv().unwrap();
    let mut purger = srv.row_env().purger();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
}

/// A transaction changes rows, drops an index, may create it again, and
/// changes rows, too. Purge removes older rows between them. However it ends,
/// each index has the rows of the table and no others.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_drop_and_rows(
    #[values("commit", "rollback", "savepoint", "crash")] end: &str,
    #[values(true, false)] again: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    // Purge can't remove the row yet.
    let view = begin(&e).await;
    let old = e.open_table("db/t", Some(&view)).await.unwrap();
    let other = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&other)).await.unwrap();
    delete_with(&mut c, 3).await.unwrap();
    drop(c);
    other.commit().await.unwrap();

    let d = begin(&e).await;
    insert(&e, &d, "db/t", (20, 20, 0)).await.unwrap();
    let mut c = e.open_table("db/t", Some(&d)).await.unwrap();
    update_with(&mut c, 7, (7, 70)).await.unwrap();
    d.schema_lock_exclusive().await.unwrap();
    d.savepoint_take(b"s").await.unwrap();
    d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
    assert!(c.open_index_using_name("by_b").await.is_err());
    if again {
        create_by_b(&d).await;
    }
    d.schema_unlock().await.unwrap();
    insert(&e, &d, "db/t", (30, 30, 0)).await.unwrap();
    update_with(&mut c, 5, (5, 50)).await.unwrap();
    update_with(&mut c, 20, (21, 20)).await.unwrap();
    delete_with(&mut c, 6).await.unwrap();
    update_with(&mut c, 30, (30, 31)).await.unwrap();
    drop((c, old));
    view.commit().await.unwrap();
    purge_all(&e).await;

    let mut want: Vec<_> = (0..10).map(|i| (i, i, 0)).collect();
    want.remove(3);
    if end == "commit" || end == "savepoint" {
        want.retain(|r| r.0 != 7);
        want.extend([(7, 70, 0), (20, 20, 0)]);
    }
    match end {
        "commit" => {
            d.commit().await.unwrap();
            want.retain(|r| ![5, 6, 20].contains(&r.0));
            want.extend([(5, 50, 0), (21, 20, 0), (30, 31, 0)]);
        }
        "rollback" => d.rollback().await.unwrap(),
        "savepoint" => {
            d.savepoint_rollback(Some(b"s")).await.unwrap();
            insert(&e, &d, "db/t", (40, 40, 0)).await.unwrap();
            want.push((40, 40, 0));
            d.commit().await.unwrap();
        }
        _ => {
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            drop(d);
            e = start(dir.path()).await;
        }
    }
    want.sort();
    all_freed(&e).await;
    let n = if end == "commit" && !again { 1 } else { 2 };
    assert_eq!(n_indexes(&e).await, n);
    assert_eq!(rows(&e, "db/t").await, want);
    purge_all(&e).await;
    let srv = e.srv().unwrap().clone();
    let id = e.table_get_id("db/t").await.unwrap().0;
    let mut io = srv.io.mtr().await.unwrap();
    for i in &srv.row_table(id).unwrap().indexes {
        let n = scan(&mut io, i).await.len();
        assert_eq!(n, want.len(), "{}", i.dict.name);
    }
    io.commit().await.unwrap();
    drop(io);
    drop(srv);
    // New pages, which must not be those of an index that is there.
    let more = begin(&e).await;
    for i in 1000..1200 {
        insert(&e, &more, "db/t", (i, i, 3000)).await.unwrap();
        want.push((i, i, 3000));
    }
    more.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start(dir.path()).await;
    assert_eq!(rows(&e, "db/t").await, want);
    assert_eq!(n_indexes(&e).await, n);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The first index that a transaction drops stays dropped when the drop of a
/// second one is undone, and purge still removes its entries. Then the first
/// drop is undone, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_index_drops_undone_one_by_one() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let d = ddl(&e).await;
    let mut i = d.index_schema_create("b2", "db/t").await.unwrap();
    i.add_col("b", 0).unwrap();
    d.index_create(&i).await.unwrap();
    d.commit().await.unwrap();
    let view = begin(&e).await;
    let old = e.open_table("db/t", Some(&view)).await.unwrap();
    let other = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&other)).await.unwrap();
    delete_with(&mut c, 3).await.unwrap();
    drop(c);
    other.commit().await.unwrap();

    let d = ddl(&e).await;
    let (by_b, b2) =
        (index_id(&e, "db/t", "by_b").await, index_id(&e, "db/t", "b2").await);
    d.savepoint_take(b"0").await.unwrap();
    d.index_drop(by_b).await.unwrap();
    d.savepoint_take(b"1").await.unwrap();
    d.index_drop(b2).await.unwrap();
    d.savepoint_rollback(Some(b"1")).await.unwrap();
    let r = d.index_drop(by_b).await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    drop(old);
    view.commit().await.unwrap();
    d.schema_unlock().await.unwrap();
    purge_all(&e).await;
    insert(&e, &d, "db/t", (20, 20, 0)).await.unwrap();
    d.savepoint_rollback(Some(b"0")).await.unwrap();
    insert(&e, &d, "db/t", (30, 30, 0)).await.unwrap();
    d.commit().await.unwrap();

    assert_eq!(n_indexes(&e).await, 3);
    let n = rows(&e, "db/t").await.len();
    assert_eq!(n, 10);
    let srv = e.srv().unwrap().clone();
    let id = e.table_get_id("db/t").await.unwrap().0;
    let mut io = srv.io.mtr().await.unwrap();
    for i in &srv.row_table(id).unwrap().indexes {
        assert_eq!(scan(&mut io, i).await.len(), n, "{}", i.dict.name);
    }
    io.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Before the commit nobody can use the dropped index, and others can still
/// read the table. After a rollback a cursor from before goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uncommitted_index_drop_for_others() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let other = begin(&e).await;
    let t = e.open_table("db/t", Some(&other)).await.unwrap();
    let mut old = t.open_index_using_name("by_b").await.unwrap();
    old.first().await.unwrap();
    let id = index_id(&e, "db/t", "by_b").await;
    let d = ddl(&e).await;
    d.index_drop(id).await.unwrap();
    let not_found = |r: Result<()>| {
        assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    };
    not_found(d.index_drop(id).await);
    not_found(e.index_get_id("db/t", "by_b").await.map(drop));
    d.schema_unlock().await.unwrap();
    not_found(old.first().await);
    not_found(t.open_index_using_name("by_b").await.map(drop));
    not_found(e.open_index_using_id(id, Some(&other)).await.map(drop));
    let mut t2 = e.open_table("db/t", Some(&other)).await.unwrap();
    t2.first().await.unwrap();
    d.rollback().await.unwrap();
    old.first().await.unwrap();
    assert_eq!(e.index_get_id("db/t", "by_b").await.unwrap().0, id.0);
    drop((t, t2, old));
    other.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await.len(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The tree of a dropped index waits for a cursor that may use it, or for the
/// next start.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tree_of_a_dropped_index_waits_for_cursors(
    #[values("close", "restart", "crash")] then: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    create(&e, "db/t", false, 3000).await;
    let reader = begin(&e).await;
    let c = e.open_table("db/t", Some(&reader)).await.unwrap();
    let id = index_id(&e, "db/t", "by_b").await;
    let d = ddl(&e).await;
    d.index_drop(id).await.unwrap();
    d.commit().await.unwrap();
    // The background task looks once a second.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(left(&e).await, [id.0 & 0xFFFF_FFFF]);
    assert!(e.srv().unwrap().dict.has_dropped_indexes());
    assert_eq!(n_indexes(&e).await, 1);
    if then == "close" {
        drop(c);
        reader.commit().await.unwrap();
    } else {
        let mode = match then {
            "crash" => ShutdownMode::NoBufpoolFlush,
            _ => ShutdownMode::Normal,
        };
        e.shutdown(mode).await.unwrap();
        drop(c);
        drop(reader);
        e = start(dir.path()).await;
        assert_eq!(left(&e).await.len(), 1);
    }
    all_freed(&e).await;
    assert_eq!(rows(&e, "db/t").await.len(), 3000);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The pages of dropped indexes are used again: the file doesn't grow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_indexes_leave_their_pages() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 3000).await;
    let size = async || {
        let t = e.table_get_id("db/t").await.unwrap().0;
        let srv = e.srv().unwrap();
        let space = srv.row_table(t).unwrap().dict.space;
        let mut io = srv.io.mtr().await.unwrap();
        let n = io.space_size(space).await.unwrap();
        io.commit().await.unwrap();
        n
    };
    let mut sizes = Vec::new();
    for _ in 0..8 {
        let d = ddl(&e).await;
        d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
        d.commit().await.unwrap();
        assert!(left(&e).await.is_empty(), "nothing had to wait");
        let d = ddl(&e).await;
        create_by_b(&d).await;
        d.commit().await.unwrap();
        sizes.push(size().await);
    }
    assert!(sizes.windows(2).all(|w| w[0] == w[1]), "{sizes:?}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The row of a dropped index names a page that belongs to another index
/// (which can't happen without damage). The page is not freed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_index_with_a_wrong_root_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let srv = e.srv().unwrap().clone();
    let t = e.table_get_id("db/t").await.unwrap().0;
    let primary = srv.row_table(t).unwrap().clust().def.root_page_id();
    let reader = begin(&e).await;
    let c = e.open_table("db/t", Some(&reader)).await.unwrap();
    let id = index_id(&e, "db/t", "by_b").await;
    let d = ddl(&e).await;
    d.index_drop(id).await.unwrap();
    d.commit().await.unwrap();
    let si = srv.dict.table_check_if_in_cache(SYS_INDEXES.as_bytes());
    let id = id.0 & 0xFFFF_FFFF;
    srv.adapters
        .write_index_page_no(&si.unwrap(), 0, id, primary.page_no)
        .await
        .unwrap();
    drop(c);
    reader.commit().await.unwrap();
    while srv.dict.has_dropped_indexes() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(left(&e).await, [id]);
    assert_eq!(rows(&e, "db/t").await.len(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Adds the index `name` on `b` to `table`.
async fn create_on_b(trx: &Trx, table: &str, name: &str) {
    let mut i = trx.index_schema_create(name, table).await.unwrap();
    i.add_col("b", 0).unwrap();
    trx.index_create(&i).await.unwrap();
}

/// The foreign key from `child` to `db/p` works: there is no child without a
/// parent, and a parent takes its children along.
async fn assert_enforced(e: &Engine, child: &str) {
    let trx = begin(e).await;
    let r = insert(e, &trx, child, (90, 77, 0)).await;
    assert_eq!(r.unwrap_err().code(), DbErr::NoReferencedRow);
    insert(e, &trx, child, (91, 3, 0)).await.unwrap();
    delete(e, &trx, "db/p", 3).await.unwrap();
    trx.commit().await.unwrap();
    assert!(rows(e, child).await.iter().all(|r| r.1 != 3));
    let trx = begin(e).await;
    insert(e, &trx, "db/p", (3, 3, 0)).await.unwrap();
    trx.commit().await.unwrap();
}

/// An index that a foreign key needs, in the child or the parent, is only
/// dropped if another one can take over. A refusal changes nothing and waits
/// for nobody.
#[rstest]
#[case::child("db/t", "db/t")]
#[case::parent("db/t", "db/p")]
#[case::itself("db/p", "db/p")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_drop_that_a_foreign_key_forbids(
    #[case] child: &str,
    #[case] table: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    create(&e, "db/p", false, 6).await;
    if child != "db/p" {
        create(&e, child, false, 6).await;
    }
    // A table that references itself needs another column for that.
    let parent_col = if child == "db/p" { "a" } else { "b" };
    foreign_key(&e, child, parent_col).await;
    let refused = async |d: &Trx, id: IndexId| {
        let r =
            tokio::time::timeout(Duration::from_secs(20), d.index_drop(id));
        let e = r.await.expect("waits").unwrap_err();
        assert_eq!(e.code(), DbErr::CannotDropConstraint);
    };
    let by_b = index_id(&e, table, "by_b").await;
    let holder = begin(&e).await;
    insert(&e, &holder, table, (50, 5, 0)).await.unwrap();
    let d = ddl(&e).await;
    refused(&d, by_b).await;
    d.itrx().unwrap().set_check_foreigns(false);
    refused(&d, by_b).await;
    d.commit().await.unwrap();
    holder.rollback().await.unwrap();
    assert_enforced(&e, child).await;

    for commit in [false, true] {
        let d = ddl(&e).await;
        create_on_b(&d, table, "b2").await;
        d.index_drop(by_b).await.unwrap();
        refused(&d, index_id(&e, table, "b2").await).await;
        if commit {
            d.commit().await.unwrap();
        } else {
            d.rollback().await.unwrap();
        }
        assert_eq!(e.index_get_id(table, "by_b").await.is_ok(), !commit);
        assert_eq!(e.index_get_id(table, "b2").await.is_ok(), commit);
        assert_enforced(&e, child).await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    e = start(dir.path()).await;
    assert_enforced(&e, child).await;
    let d = ddl(&e).await;
    refused(&d, index_id(&e, table, "b2").await).await;
    d.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A foreign key check waits for the lock on the other table, and meanwhile
/// another index of that table takes over.
#[rstest]
#[case::child("db/t")]
#[case::parent("db/p")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_takes_over_during_a_foreign_key_check(#[case] table: &str) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 6).await;
    create(&e, "db/t", false, 6).await;
    foreign_key(&e, "db/t", "b").await;
    let d = ddl(&e).await;
    create_on_b(&d, table, "b2").await;
    d.commit().await.unwrap();
    let by_b = index_id(&e, table, "by_b").await;
    let holder = begin(&e).await;
    insert(&e, &holder, table, (50, 5, 0)).await.unwrap();
    let e2 = e.clone();
    let drops = tokio::spawn(async move {
        let d = ddl(&e2).await;
        d.index_drop(by_b).await.unwrap();
        d.commit().await.unwrap();
    });
    assert!(waits(&e, &drops, 1).await);
    let (e2, of_parent) = (e.clone(), table == "db/p");
    let task = tokio::spawn(async move {
        let trx = begin(&e2).await;
        let r = if of_parent {
            insert(&e2, &trx, "db/t", (60, 4, 0)).await
        } else {
            delete(&e2, &trx, "db/p", 4).await
        };
        trx.commit().await.unwrap();
        r
    });
    assert!(waits(&e, &task, 2).await);
    holder.commit().await.unwrap();
    drops.await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(20), task).await;
    r.expect("hangs").unwrap().unwrap();
    let children = rows(&e, "db/t").await;
    let n = children.iter().filter(|r| r.1 == 4).count();
    assert_eq!(n, if of_parent { 2 } else { 0 });
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
