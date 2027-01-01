//! DROP INDEX as a part of a transaction: until the commit it only marks the
//! index, and the tree is freed once nobody can use it any more.

use std::{
    pin::pin,
    sync::{Arc, atomic::Ordering},
    task::Poll,
    time::Duration,
};

use rstest::rstest;

use super::{
    api0meet_tests::{
        begin, create, ddl, delete, delete_with, foreign_key, index_id,
        insert, n_indexes, rows, start, update, update_with, waits,
    },
    *,
};
use crate::{
    btr::btr0btr::btr_free_but_not_root,
    dict::{dict0boot::SYS_INDEXES, dict0crea::SysTableWriter},
    fil::fil0types::FILL_NULL,
    fsp::{
        fsp0fsp::{fseg_inode_get, fseg_n_reserved_pages_low, fsp_validate},
        fsp0io::FspIo,
    },
    fut::fut0fut::{FilePages, waiting},
    row::row0test::scan,
    tests::test0rules::{Plant, finds},
    trx::{
        trx0rseg::{RsegHeader, TRX_RSEG_N_SLOTS},
        trx0undo::fseg_hdr,
    },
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

/// Searches, scans, all changes of rows and purge know the latches of the
/// indexes from the first time on, and don't ask the map of all latches again.
async fn work_again_with_known_latches() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let srv = e.srv().unwrap().clone();
    let latches = &srv.io.pool_stack().unwrap().env.index_latches;
    let mut n_found = Vec::new();
    for round in 0..3 {
        let trx = begin(&e).await;
        for i in 0..20 {
            let a = 100 + 20 * round + i;
            insert(&e, &trx, "db/t", (a, a, 0)).await.unwrap();
        }
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        for a in 20 * round..20 * round + 10 {
            update_with(&mut c, a, (a, 1000 + a)).await.unwrap();
            delete_with(&mut c, a + 10).await.unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();
        assert_eq!(rows(&e, "db/t").await.len(), 110 + 10 * round as usize);
        purge_all(&e).await;
        n_found.push(latches.n_found.load(Ordering::Relaxed));
    }
    assert!(n_found[0] > 0);
    assert_eq!(n_found[1], n_found[2], "asked again: {n_found:?}");
    drop(srv);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[test]
fn the_latch_of_an_index_is_found_once() {
    finds(Plant::IndexLatchForgotten, work_again_with_known_latches);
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

/// A thread without a runtime opens a cursor at once, unless it needs the
/// dictionary mutex: then it has not taken it. All cursors share the
/// description of the table, and a changed table has a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_opens_at_once_until_the_table_changes() {
    fn at_once<T>(f: impl Future<Output = T> + Send) -> Option<T>
    where
        T: Send,
    {
        let poll = || match poll_at_once(pin!(f)) {
            Poll::Ready(v) => Some(v),
            Poll::Pending => None,
        };
        std::thread::scope(|s| s.spawn(poll).join().unwrap())
    }
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let trx = begin(&e).await;
    let first = e.open_table("db/t", Some(&trx)).await.unwrap();
    let names = |c: &Cursor<'_>| -> Vec<String> {
        c.table.indexes.iter().map(|i| i.name.clone()).collect()
    };
    assert_eq!(names(&first), ["PRIMARY", "by_b"]);
    let id = index_id(&e, "db/t", "by_b").await;
    let shares = |c: Option<Result<Cursor<'_>>>, index| {
        let c = c.expect("it waits").unwrap();
        assert!(Arc::ptr_eq(&c.table, &first.table));
        assert_eq!(c.index_name(), index);
    };
    shares(at_once(e.open_table("db/t", Some(&trx))), "PRIMARY");
    let t = first.table_id();
    shares(at_once(e.open_table_using_id(t, Some(&trx))), "PRIMARY");
    shares(at_once(e.open_index_using_id(id, Some(&trx))), "by_b");
    shares(at_once(first.open_index_using_name("by_b")), "by_b");

    let d = ddl(&e).await;
    d.index_drop(id).await.unwrap();
    d.commit().await.unwrap();
    let now = e.open_table("db/t", Some(&trx)).await.unwrap();
    assert_eq!(names(&now), ["PRIMARY"]);
    assert_eq!(names(&first), ["PRIMARY", "by_b"]);
    let d = ddl(&e).await;
    d.table_rename("db/t", "db/m").await.unwrap();
    d.schema_unlock().await.unwrap();
    // The mutex is free again, but these would have to take it.
    assert!(at_once(e.open_table_using_id(t, Some(&trx))).is_none());
    assert!(at_once(now.open_index_using_name("PRIMARY")).is_none());
    d.commit().await.unwrap();
    let renamed = e.open_table("db/m", Some(&trx)).await.unwrap();
    assert_eq!(renamed.table.schema.name(), "db/m");
    assert_eq!(now.table.schema.name(), "db/t");
    drop((first, now, renamed));
    trx.commit().await.unwrap();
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
        let n = waiting(&mut io, |io| io.space_size(space)).await.unwrap();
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

/// The row of a new index names the root of another index (which can't happen
/// without damage). The rollback doesn't free that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_index_with_a_wrong_root_is_undone() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let srv = e.srv().unwrap().clone();
    let t = e.table_get_id("db/t").await.unwrap().0;
    let primary = srv.row_table(t).unwrap().clust().def.root_page_id();
    let d = ddl(&e).await;
    create_on(&d, "db/t", "by_b2", &["b"]).await;
    let id = srv.dict.table_get_on_id_in_cache(t).unwrap().indexes[2].id;
    let si = srv.dict.table_check_if_in_cache(SYS_INDEXES.as_bytes());
    srv.adapters
        .write_index_page_no(&si.unwrap(), t, id, primary.page_no)
        .await
        .unwrap();
    d.rollback().await.unwrap();
    assert_eq!(n_indexes(&e).await, 2);
    // The tree still has its segments, and nobody else gets its root.
    let trx = begin(&e).await;
    for n in 10..2000 {
        insert(&e, &trx, "db/t", (n, n, 100)).await.unwrap();
    }
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await.len(), 2000);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Each undo segment that a rollback segment names has its header page, and no
/// other one has the same.
async fn undo_segments_are_there(e: &Engine) {
    let srv = e.srv().unwrap();
    let mut pages = std::collections::BTreeSet::new();
    for &id in srv.trx_sys.rseg_ids() {
        let rseg = srv.trx_sys.rseg(id).unwrap().lock();
        let mut io = srv.io.mtr_nested().await.unwrap();
        for n in 0..TRX_RSEG_N_SLOTS {
            let page = io.page(rseg.space, rseg.page_no).await.unwrap();
            let page = RsegHeader::new_checked(page).unwrap().undo_slot(n);
            if page != FILL_NULL {
                assert!(pages.insert(page), "undo segment {page} twice");
                let inode = waiting(&mut io, |io| {
                    fseg_inode_get(io, 0, fseg_hdr(page))
                })
                .await;
                let n = waiting(&mut io, |io| {
                    fseg_n_reserved_pages_low(io, 0, *inode.as_ref().unwrap())
                });
                assert!(n.await.unwrap().1 > 0, "undo segment {page}");
            }
        }
    }
}

/// The first try to free the tree of a dropped index ends just before it frees
/// the root. Then other transactions make undo segments, and the second try,
/// maybe after a crash, leaves those alone (trees H8). Before the crash the
/// transactions commit, and the start finds their segments cached.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_segments_between_two_tries_to_free_a_tree(
    #[values(false, true)] crash: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
    create(&e, "db/t", false, 3000).await;
    create(&e, "db/u", false, 10).await;
    let c = e.open_table("db/t", None).await.unwrap();
    let srv = e.srv().unwrap().clone();
    let t = e.table_get_id("db/t").await.unwrap().0;
    let root = srv.row_table(t).unwrap().indexes[1].def.root_page_id();
    assert_eq!(root.space_id, 0);
    let d = ddl(&e).await;
    d.index_drop(index_id(&e, "db/t", "by_b").await).await.unwrap();
    d.commit().await.unwrap();
    assert_eq!(left(&e).await.len(), 1);
    let mut io = srv.io.mtr().await.unwrap();
    btr_free_but_not_root(&mut io, 0, root.page_no).await.unwrap();
    drop(io);

    // More than there are cached undo segments.
    let mut open = Vec::new();
    for n in 0..6 {
        let trx = begin(&e).await;
        insert(&e, &trx, "db/u", (100 + n, 100, 0)).await.unwrap();
        update(&e, &trx, "db/u", n, (n, 50)).await.unwrap();
        open.push(trx);
    }
    let mut want: Vec<_> = (0..10).map(|n| (n, n, 0)).collect();
    if crash {
        for (n, trx) in (0..).zip(open) {
            trx.commit().await.unwrap();
            want[n as usize].1 = 50;
            want.push((100 + n, 100, 0));
        }
        srv.log.flush_up_to(srv.log.get_lsn()).await.unwrap();
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        drop((c, srv));
        e = start(dir.path()).await;
        e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
        all_freed(&e).await;
    } else {
        drop((c, srv));
        all_freed(&e).await;
        for trx in open {
            trx.rollback().await.unwrap();
        }
    }
    undo_segments_are_there(&e).await;
    // They use the undo segments and the pages of the tree.
    create(&e, "db/v", false, 300).await;
    let d = ddl(&e).await;
    create_by_b(&d).await;
    d.commit().await.unwrap();
    for _ in 0..2 {
        assert_eq!(rows(&e, "db/u").await, want);
        assert_eq!(rows(&e, "db/v").await.len(), 300);
        assert_eq!(rows(&e, "db/t").await.len(), 3000);
        let mut io = e.srv().unwrap().io.mtr().await.unwrap();
        waiting(&mut io, |io| fsp_validate(io, 0)).await.unwrap();
        drop(io);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        e = start(dir.path()).await;
    }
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

/// Adds the index `name` on `cols` to `table`.
async fn create_on(trx: &Trx, table: &str, name: &str, cols: &[&str]) {
    let mut i = trx.index_schema_create(name, table).await.unwrap();
    for col in cols {
        i.add_col(col, 0).unwrap();
    }
    trx.index_create(&i).await.unwrap();
}

/// The foreign key from `child` to `db/p` works: there is no child without a
/// parent, and a parent takes its children along. `kind` is the case of
/// [`an_index_drop_that_a_foreign_key_forbids`].
async fn assert_enforced(e: &Engine, child: &str, kind: &str) {
    let trx = begin(e).await;
    // For a pair, there is a parent with this `b`, but with another `a`.
    let orphan = (90, if kind == "pair" { 3 } else { 77 }, 0);
    let r = insert(e, &trx, child, orphan).await;
    if kind == "same" {
        // The row is its own parent.
        r.unwrap();
        delete(e, &trx, child, 90).await.unwrap();
    } else {
        assert_eq!(r.unwrap_err().code(), DbErr::NoReferencedRow);
    }
    if kind != "pair" {
        insert(e, &trx, child, (91, 3, 0)).await.unwrap();
    }
    delete(e, &trx, "db/p", 3).await.unwrap();
    trx.commit().await.unwrap();
    assert!(rows(e, child).await.iter().all(|r| r.1 != 3));
    let trx = begin(e).await;
    insert(e, &trx, "db/p", (3, 3, 0)).await.unwrap();
    if child != "db/p" {
        insert(e, &trx, child, (3, 3, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();
}

/// An index that a foreign key needs, in the child or the parent, is only
/// dropped if another one can take over. A refusal changes nothing and waits
/// for nobody.
///
/// `pair`: from (a, b) to (a, b), where the primary key has only the first
/// column, and other indexes have both the other way round. `same`: from b to
/// b in one table, which takes two indexes.
#[rstest]
#[case::child("one", "db/t", "db/t")]
#[case::parent("one", "db/t", "db/p")]
#[case::itself("one", "db/p", "db/p")]
#[case::pair_child("pair", "db/t", "db/t")]
#[case::pair_parent("pair", "db/t", "db/p")]
#[case::same("same", "db/p", "db/p")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_drop_that_a_foreign_key_forbids(
    #[case] kind: &str,
    #[case] child: &str,
    #[case] table: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    let cols: &[&str] = if kind == "pair" { &["a", "b"] } else { &["b"] };
    for name in ["db/p", "db/t"] {
        create(&e, name, false, 6).await;
        let d = ddl(&e).await;
        if kind == "pair" {
            create_on(&d, name, "ba", &["b", "a"]).await;
        }
        if kind != "one" {
            create_on(&d, name, "k", cols).await;
        }
        d.commit().await.unwrap();
    }
    let itself = kind == "one" && child == "db/p";
    foreign_key(&e, child, cols, if itself { &["a"] } else { cols }).await;
    let needed: &[&str] = match kind {
        "one" => &["by_b"],
        "pair" => &["k"],
        _ => &["by_b", "k"],
    };
    let refused = async |e: &Engine, d: &Trx, names: &[&str]| {
        for name in names {
            let id = index_id(e, table, name).await;
            let r = d.index_drop(id);
            let r = tokio::time::timeout(Duration::from_secs(20), r).await;
            let e = r.expect("waits").unwrap_err();
            assert_eq!(e.code(), DbErr::CannotDropConstraint);
        }
    };
    let holder = begin(&e).await;
    insert(&e, &holder, "db/p", (50, 50, 0)).await.unwrap();
    if table != "db/p" {
        insert(&e, &holder, table, (50, 50, 0)).await.unwrap();
    }
    let d = ddl(&e).await;
    refused(&e, &d, needed).await;
    d.itrx().unwrap().set_check_foreigns(false);
    refused(&e, &d, needed).await;
    d.commit().await.unwrap();
    holder.rollback().await.unwrap();
    assert_enforced(&e, child, kind).await;

    let mut now = needed.to_vec();
    now[0] = "new";
    for commit in [false, true] {
        let d = ddl(&e).await;
        create_on(&d, table, "new", cols).await;
        let id = index_id(&e, table, needed[0]).await;
        d.index_drop(id).await.unwrap();
        refused(&e, &d, &now).await;
        if commit {
            d.commit().await.unwrap();
        } else {
            d.rollback().await.unwrap();
        }
        assert_eq!(e.index_get_id(table, needed[0]).await.is_ok(), !commit);
        assert_eq!(e.index_get_id(table, "new").await.is_ok(), commit);
        assert_enforced(&e, child, kind).await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    e = start(dir.path()).await;
    assert_enforced(&e, child, kind).await;
    let d = ddl(&e).await;
    refused(&e, &d, &now).await;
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
    foreign_key(&e, "db/t", &["b"], &["b"]).await;
    let d = ddl(&e).await;
    create_on(&d, table, "b2", &["b"]).await;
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
