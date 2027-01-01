//! The rows that a cursor has read ahead, while its own transaction changes
//! tables. They stay if it only changes others, and go if they can be wrong.

use std::sync::Arc;

use pretty_assertions::assert_eq;
use rstest::rstest;

use super::{
    api0meet_tests::{
        begin, cascade, create, ddl, delete, find, index_id, insert,
        insert_with, row_of, start, update_with,
    },
    *,
};
use crate::{
    btr::btr0pcur::RelPos,
    buf::pool::{BufferPool, GetMode, LatchMode, PageGuard},
    innodb::innodb0types::DbErr as InnerErr,
    tests::{
        test0cancel::{Cut, drop_at},
        test0event::{Recorder, SearchBegins},
    },
};

/// The current row, and the ones that wait behind it.
fn n_cached(c: &Cursor<'_>) -> usize {
    c.live.as_ref().unwrap().pb.row_cache.n_cached()
}

async fn current(c: &mut Cursor<'_>) -> (u32, u32) {
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    let (a, b, _) = row_of(&t);
    (a, b)
}

/// Moves on from the first row until at least six rows wait. Returns the
/// current one.
async fn read_ahead(c: &mut Cursor<'_>) -> u32 {
    c.first().await.unwrap();
    while n_cached(c) < 7 {
        c.next().await.unwrap();
    }
    current(c).await.0
}

/// The rows behind the current one, and the most that have waited.
async fn rest(c: &mut Cursor<'_>) -> (Vec<(u32, u32)>, usize) {
    let (mut all, mut most) = (Vec::new(), 0);
    loop {
        if let Err(e) = c.next().await {
            assert_eq!(e.code(), DbErr::EndOfIndex);
            return (all, most);
        }
        most = most.max(n_cached(c));
        all.push(current(c).await);
    }
}

/// A transaction copies a table, row by row.
#[tokio::test]
async fn rows_stay_beside_changes_of_other_tables() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 200).await;
    create(&e, "db/u", false, 0).await;
    let trx = begin(&e).await;
    // Its own change of the table itself is older than the scan.
    insert(&e, &trx, "db/t", (200, 200, 0)).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut to = e.open_table("db/u", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let mut n_visits = 0;
    for i in 0..=200 {
        let (a, b) = current(&mut c).await;
        assert_eq!((a, b), (i, i));
        insert_with(&mut to, (a, b, 0)).await.unwrap();
        n_visits += u32::from(n_cached(&c) == 1);
        assert_eq!(c.next().await.is_ok(), i < 200);
    }
    // Up to 15 rows at a time.
    assert!(n_visits < 30, "{n_visits}");
}

/// How a transaction changes a row that waits in its cursor.
#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    Insert,
    /// [`Cursor::try_insert_row`].
    ShortInsert,
    /// [`Cursor::try_update_row`].
    ShortUpdate,
    /// [`Cursor::try_delete_row`].
    ShortDelete,
    Update,
    Delete,
    /// With the row that it refers to.
    CascadedUpdate,
    CascadedDelete,
}

/// A table with the columns of the others, but without an index `by_b`.
async fn create_without_index(e: &Engine, name: &str) {
    let trx = ddl(e).await;
    let mut s = TableSchema::new(name, TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    s.add_blob_col("v").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("a", 0).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// The next moves of the cursor return what its transaction has changed through
/// other cursors, whichever way the undo record was written: the first one of
/// a transaction (`first`) begins an undo log.
#[rstest]
#[tokio::test]
async fn own_changes_replace_the_rows_that_wait(
    #[values(
        How::Insert,
        How::ShortInsert,
        How::ShortUpdate,
        How::ShortDelete,
        How::Update,
        How::Delete,
        How::CascadedUpdate,
        How::CascadedDelete
    )]
    how: How,
    #[values(true, false)] first: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 100).await;
    create(&e, "db/u", false, 0).await;
    let is_short =
        matches!(how, How::ShortInsert | How::ShortUpdate | How::ShortDelete);
    if is_short {
        create_without_index(&e, "db/t").await;
    } else {
        create(&e, "db/t", false, 0).await;
        cascade(&e, "db/t").await;
    }
    let trx = begin(&e).await;
    let is_there = |a: u32| a % 5 != 3;
    for a in (0..100).filter(|a| is_there(*a)) {
        // More than one leaf, as the short insert needs it.
        let len = if a < 50 { 0 } else { 500 };
        insert(&e, &trx, "db/t", (a, a, len)).await.unwrap();
    }
    trx.commit().await.unwrap();
    // Then each rollback segment has cached undo logs, as the first short
    // change needs them.
    for a in 0..e.srv().unwrap().trx_sys.shared.rseg_list.len() as u32 {
        let trx = begin(&e).await;
        insert(&e, &trx, "db/u", (100 + a, 100 + a, 0)).await.unwrap();
        trx.commit().await.unwrap();
        let trx = begin(&e).await;
        let mut u = e.open_table("db/u", Some(&trx)).await.unwrap();
        update_with(&mut u, 100 + a, (100 + a, 7)).await.unwrap();
        drop(u);
        trx.commit().await.unwrap();
    }

    let trx = begin(&e).await;
    if !first {
        insert(&e, &trx, "db/u", (1, 1, 0)).await.unwrap();
    }
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let at = read_ahead(&mut c).await;
    let mut want: Vec<_> =
        (at + 1..100).filter(|a| is_there(*a)).map(|a| (a, a)).collect();
    let mut other = e.open_table("db/t", Some(&trx)).await.unwrap();
    let new = (at + 1..).find(|a| !is_there(*a)).unwrap();
    match how {
        How::Insert => {
            insert_with(&mut other, (new, new, 0)).await.unwrap();
            want.push((new, new));
            want.sort();
        }
        How::ShortInsert => {
            other.lock(LckMode::Ix).await.unwrap();
            let mut t = other.clust_read_tuple_create();
            t.write_u32(0, new).unwrap();
            t.write_u32(1, new).unwrap();
            t.col_set_value(2, Some(b"")).unwrap();
            assert!(matches!(other.try_insert_row(&t), Some(Ok(()))));
            want.push((new, new));
            want.sort();
        }
        How::ShortUpdate | How::ShortDelete => {
            other.set_lock_mode(LckMode::X).await.unwrap();
            find(&mut other, want[1].0).await.unwrap();
            let mut old = other.clust_read_tuple_create();
            other.read_row(&mut old).await.unwrap();
            let r = if how == How::ShortUpdate {
                let mut new = old.clone();
                new.write_u32(1, 7).unwrap();
                want[1].1 = 7;
                other.try_update_row(&old, &new)
            } else {
                want.remove(1);
                other.try_delete_row()
            };
            assert!(matches!(r, Some(Ok(()))));
        }
        How::Update => {
            update_with(&mut other, want[1].0, (want[1].0, 7)).await.unwrap();
            want[1].1 = 7;
        }
        How::Delete => {
            delete(&e, &trx, "db/t", want[1].0).await.unwrap();
            want.remove(1);
        }
        How::CascadedUpdate => {
            let mut p = e.open_table("db/p", Some(&trx)).await.unwrap();
            update_with(&mut p, want[1].0, (1000, 1000)).await.unwrap();
            want[1].1 = 1000;
        }
        How::CascadedDelete => {
            delete(&e, &trx, "db/p", want[1].0).await.unwrap();
            want.remove(1);
        }
    }
    let (rows, most) = rest(&mut c).await;
    assert_eq!(rows, want);
    // The scan reads ahead again.
    assert!(most > 7, "{most}");
}

/// The rows wait as the transaction has changed them, and then that is undone.
/// More changes of another table bring the undo number back to what it was.
#[rstest]
#[tokio::test]
async fn undone_changes_replace_the_rows_that_wait(
    #[values(true, false)] same_number: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    create(&e, "db/u", false, 0).await;
    let trx = begin(&e).await;
    insert(&e, &trx, "db/u", (1, 1, 0)).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let at = read_ahead(&mut c).await;
    trx.savepoint_take(b"s").await.unwrap();
    let mut other = e.open_table("db/t", Some(&trx)).await.unwrap();
    update_with(&mut other, at + 2, (at + 2, 7)).await.unwrap();
    // This one is missing among those that wait.
    delete(&e, &trx, "db/t", at + 3).await.unwrap();
    assert_eq!(read_ahead(&mut c).await, at);
    let t = trx.itrx().unwrap();
    let number = t.get_undo_no();
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    assert!(t.get_undo_no() < number);
    if same_number {
        while t.get_undo_no() < number {
            let a = 2 + t.get_undo_no() as u32;
            insert(&e, &trx, "db/u", (a, a, 0)).await.unwrap();
        }
    }
    let (rows, most) = rest(&mut c).await;
    let want: Vec<_> = (at + 1..100).map(|a| (a, a)).collect();
    assert_eq!(rows, want);
    assert!(most > 7, "{most}");
}

/// A statement that fails is undone. The scan goes on, and has the changes from
/// before and after.
#[tokio::test]
async fn a_failed_statement_during_a_scan() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", true, 100).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let at = read_ahead(&mut c).await;
    let mut other = e.open_table("db/t", Some(&trx)).await.unwrap();
    update_with(&mut other, at + 1, (at + 1, 700)).await.unwrap();
    // The entry of the primary key is there before the other index refuses it.
    let mut last = e.open_table("db/t", Some(&trx)).await.unwrap();
    let r = insert_with(&mut last, (200, 700, 0)).await;
    assert_eq!(r.unwrap_err().code(), DbErr::DuplicateKey);
    update_with(&mut other, at + 2, (at + 2, 701)).await.unwrap();
    let mut want: Vec<_> = (at + 1..100).map(|a| (a, a)).collect();
    (want[0].1, want[1].1) = (700, 701);
    assert_eq!(rest(&mut c).await.0, want);
}

/// A transaction truncates a table that another of its cursors has open. That
/// commits it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_truncate_during_a_scan() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let trx = ddl(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let at = read_ahead(&mut c).await;
    let mut other = e.open_table("db/t", Some(&trx)).await.unwrap();
    update_with(&mut other, at + 2, (at + 2, 7)).await.unwrap();
    other.truncate().await.unwrap();
    let r = c.next().await;
    assert_eq!(r.unwrap_err().code(), DbErr::RecordNotFound);
    assert_eq!(c.first().await.unwrap_err().code(), DbErr::EndOfIndex);
    drop(c);
    trx.commit().await.unwrap();
}

/// A transaction drops an index during its own scans. The one of the index
/// ends, and the one of the table goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_index_drop_during_a_scan() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let by_b = index_id(&e, "db/t", "by_b").await;
    let trx = ddl(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut b = c.open_index_using_name("by_b").await.unwrap();
    let at = read_ahead(&mut c).await;
    b.first().await.unwrap();
    while n_cached(&b) < 7 {
        b.next().await.unwrap();
    }
    trx.index_drop(by_b).await.unwrap();
    let r = b.next().await;
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    let want: Vec<_> = (at + 1..100).map(|a| (a, a)).collect();
    assert_eq!(rest(&mut c).await.0, want);
}

/// The cursor changes the row that it is on, while others wait behind it.
#[tokio::test]
async fn a_cursor_changes_its_own_row() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let at = read_ahead(&mut c).await;
    let mut other = e.open_table("db/t", Some(&trx)).await.unwrap();
    find(&mut other, at).await.unwrap();
    other.delete_row().await.unwrap();
    c.next().await.unwrap();
    assert_eq!(current(&mut c).await, (at + 1, at + 1));
    c.prev().await.unwrap();
    assert_eq!(current(&mut c).await, (at - 1, at - 1));
}

/// What is in the way of a move to a row that waits.
#[derive(Clone, Copy, Debug, PartialEq)]
enum InTheWay {
    Nothing,
    OwnChange,
    Rollback,
    Lock,
    /// A statement whose caller has dropped it still runs.
    Unfinished,
    /// A statement has failed, and only a rollback can go on.
    Failed,
    /// The transaction has ended and started again.
    Restart,
    /// Another handle ends the transaction.
    HandedOver,
    Truncate,
    IndexDrop,
    /// It has only begun, and the calls that run can go on.
    BeginShutdown,
    Shutdown,
}

/// [`Cursor::try_next`] either moves to a row that waits, or changes nothing.
/// The ordinary way then goes on, or finds the error.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_without_waiting(
    #[values(
        InTheWay::Nothing,
        InTheWay::OwnChange,
        InTheWay::Rollback,
        InTheWay::Lock,
        InTheWay::Unfinished,
        InTheWay::Failed,
        InTheWay::Restart,
        InTheWay::HandedOver,
        InTheWay::Truncate,
        InTheWay::IndexDrop,
        InTheWay::BeginShutdown,
        InTheWay::Shutdown
    )]
    what: InTheWay,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let by_b = index_id(&e, "db/t", "by_b").await;
    let trx = begin(&e).await;
    trx.savepoint_take(b"s").await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    if what == InTheWay::IndexDrop {
        c = c.open_index_using_name("by_b").await.unwrap();
    }
    c.first().await.unwrap();
    while n_cached(&c) < 7 {
        c.next().await.unwrap();
    }
    let n = n_cached(&c);
    assert!(c.try_next());
    assert_eq!(n_cached(&c), n - 1);

    // Now the cursor remembers that everything is in order.
    let seen = *c.checked().unwrap();
    assert!(seen.is_some());

    let t = trx.itrx().unwrap().clone();
    let (go, wait) = tokio::sync::oneshot::channel::<()>();
    let mut error = None;
    match what {
        InTheWay::Nothing => {}
        InTheWay::OwnChange => {
            insert(&e, &trx, "db/t", (500, 500, 0)).await.unwrap();
        }
        InTheWay::Rollback => {
            trx.savepoint_rollback(Some(b"s")).await.unwrap();
        }
        InTheWay::Lock => {
            c.set_lock_mode(LckMode::S).await.unwrap();
            assert_eq!(c.checked().map(|s| *s), Some(None));
        }
        InTheWay::Unfinished => {
            let _turn = trx.statement().await.unwrap();
            let f = t.finish(async move {
                wait.await.ok();
                Ok(())
            });
            assert!(matches!(drop_at(f, 1).await, Cut::Dropped));
        }
        InTheWay::Failed => {
            let failure = Some((InnerErr::Corruption, 0));
            t.set_failure(&mut t.lock_inner(), failure);
            error = Some(DbErr::Corruption);
        }
        InTheWay::Restart => {
            t.commit().await.unwrap();
            t.start_to_read().unwrap();
            // The cursor has no view of the new transaction.
            error = Some(DbErr::Error);
        }
        InTheWay::HandedOver => {
            drop(trx.hand_over().await);
            error = Some(DbErr::Error);
        }
        InTheWay::Truncate => {
            e.table_truncate("db/t").await.unwrap();
            error = Some(DbErr::RecordNotFound);
        }
        InTheWay::IndexDrop => {
            let d = ddl(&e).await;
            d.index_drop(by_b).await.unwrap();
            d.commit().await.unwrap();
            error = Some(DbErr::TableNotFound);
        }
        InTheWay::BeginShutdown => {
            e.srv().unwrap().begin_shutdown();
            error = Some(DbErr::Error);
        }
        InTheWay::Shutdown => {
            e.srv().unwrap().trx_sys.close().await;
            error = Some(DbErr::Error);
        }
    }
    // The key ends with a big-endian number in each format.
    let key = |c: &Cursor<'_>| {
        let row = c.live.as_ref().unwrap().pb.current().unwrap();
        u32::from_be_bytes(*row.field(0).unwrap().last_chunk().unwrap())
    };
    let before = key(&c);
    let n = n_cached(&c);
    let moves = matches!(what, InTheWay::Nothing | InTheWay::Lock);
    assert_eq!(c.try_next(), moves);
    if moves {
        assert_eq!(key(&c), before + 1);
    }
    if what == InTheWay::Nothing {
        assert_eq!(c.checked().map(|s| *s), Some(seen));
        assert_eq!(n_cached(&c), n - 1);
    }
    if moves {
        return;
    }
    assert_eq!(n_cached(&c), n);
    // Reading the row gives the same with and without what it remembers.
    let read = |c: &mut Cursor<'_>| {
        let mut t = c.clust_read_tuple_create();
        let r = c.try_read_row(&mut t)?;
        Some(r.map(|()| row_of(&t)).map_err(|e| e.code()))
    };
    let remembered = read(&mut c);
    if let Some(checked) = c.checked() {
        *checked = None;
    }
    assert_eq!(remembered, read(&mut c));
    go.send(()).ok();
    let r = c.next().await;
    match error {
        Some(code) => assert_eq!(r.unwrap_err().code(), code),
        None => {
            r.unwrap();
            assert_eq!(key(&c), before + 1);
        }
    }
}

/// A row gets the memory of one that the scan has left, unless that is large.
/// Each row is longer or shorter than the one that had the memory before.
#[tokio::test]
async fn rows_get_the_memory_of_others() {
    const SIZE: usize = 777;
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    let len = |a: u32| match a {
        0..200 => (a % 7 * 20) as usize,
        200..250 => 1500,
        _ => 3000,
    };
    for a in 0..300 {
        insert(&e, &trx, "db/t", (a, a, len(a))).await.unwrap();
    }
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let (mut t, mut n) = (c.clust_read_tuple_create(), 0);
    for a in 0..300 {
        c.read_row(&mut t).await.unwrap();
        assert_eq!(row_of(&t), (a, a, len(a)));
        let pb = &mut c.live.as_mut().unwrap().pb;
        n += u32::from(pb.current().unwrap().buf.capacity() == SIZE);
        if a >= 100 && n == 0 && pb.row_cache.n_cached() == 1 {
            for r in pb.row_cache.left() {
                r.buf = Vec::with_capacity(SIZE);
            }
        }
        if a == 249 {
            let mut left = pb.row_cache.left();
            assert!(left.any(|r| r.memory_size() > 1500));
        }
        assert_eq!(c.next().await.is_ok(), a < 299);
    }
    assert!(n > 40, "{n}");
    let cache = &mut c.live.as_mut().unwrap().pb.row_cache;
    assert!(cache.left().all(|r| r.memory_size() <= 2048));
}

/// All cursors on a table share the counter of its descriptor. Searches and
/// moves that needn't wait only borrow it, or many threads would write to one
/// cache line for each row.
#[tokio::test]
async fn searches_count_no_reference_to_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 300).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    for by_b in [false, true] {
        if by_b {
            c = c.open_index_using_name("by_b").await.unwrap();
            c.set_cluster_access();
        }
        c.first().await.unwrap();
        let refs = Arc::strong_count(&c.live.as_ref().unwrap().rt);
        let events = Recorder::default();
        let _listening = events.listen();
        for _ in 0..100 {
            c.next().await.unwrap();
        }
        for a in [7, 250, 100].into_iter().filter(|_| !by_b) {
            let mut key = c.clust_search_tuple_create();
            key.write_u32(0, a).unwrap();
            c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
            c.next().await.unwrap();
        }
        let trace = events.trace();
        let n: Vec<_> =
            trace.all::<SearchBegins>().map(|e| e.n_refs).collect();
        assert!(n.len() > 5, "{n:?}");
        assert!(n.iter().all(|&n| n == refs), "{refs}: {n:?}");
    }
}

/// Deleted rows that the scan sees as deleted lie at the ends of pages. A move
/// that has found rows before them stops on the last record of the page, and
/// not behind it, so the next one needs no search. Now and then, the scan
/// turns round.
#[rstest]
#[tokio::test]
async fn deleted_rows_end_the_pages(#[values(true, false)] up: bool) {
    const N: u32 = 1500;
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, N).await;
    // Purge has to leave the deleted rows for this one.
    let old = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&old)).await.unwrap();
    c.first().await.unwrap();
    drop(c);
    let is_there = |a: u32| (20..40).contains(&(a % 60));
    let trx = begin(&e).await;
    for a in (0..N).filter(|a| !is_there(*a)) {
        delete(&e, &trx, "db/t", a).await.unwrap();
    }
    trx.commit().await.unwrap();

    let mut want: Vec<_> =
        (0..N).filter(|a| is_there(*a)).map(|a| (a, a)).collect();
    if !up {
        want.reverse();
    }
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    if up { c.first().await } else { c.last().await }.unwrap();
    assert_eq!(current(&mut c).await, want[0]);
    for i in 1..want.len() {
        if up { c.next().await } else { c.prev().await }.unwrap();
        assert_eq!(current(&mut c).await, want[i]);
        let pcur = &c.live.as_ref().unwrap().pb.pcur;
        assert_eq!(pcur.rel_pos(), Some(RelPos::On), "{i}");
        if i % 37 == 0 {
            if up { c.prev().await } else { c.next().await }.unwrap();
            assert_eq!(current(&mut c).await, want[i - 1]);
            if up { c.next().await } else { c.prev().await }.unwrap();
            assert_eq!(current(&mut c).await, want[i]);
        }
    }
    let r = if up { c.next().await } else { c.prev().await };
    assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
}

/// A page of a secondary index has changed after the read view was made. Its
/// entries don't tell who changed them, so the scan has to look for each row.
#[rstest]
#[tokio::test]
async fn a_newer_change_on_a_page_of_an_index(
    #[values(true, false)] up: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let old = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&old)).await.unwrap();
    c.first().await.unwrap();
    drop(c);
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (200, 30, 0)).await.unwrap();
    trx.commit().await.unwrap();

    let new = begin(&e).await;
    let before: Vec<_> = (0..100).map(|b| (b, b)).collect();
    let mut after = before.clone();
    after.push((30, 200));
    after.sort();
    for (trx, mut want) in [(&old, before), (&new, after)] {
        if !up {
            want.reverse();
        }
        let c = e.open_table("db/t", Some(trx)).await.unwrap();
        let mut c = c.open_index_using_name("by_b").await.unwrap();
        let mut t = c.sec_read_tuple_create();
        let mut found = Vec::new();
        let mut r = if up { c.first().await } else { c.last().await };
        while r.is_ok() {
            c.read_row(&mut t).await.unwrap();
            let col = |i| t.read_u32(i).unwrap().unwrap();
            found.push((col(1), col(0)));
            r = if up { c.next().await } else { c.prev().await };
        }
        assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
        assert_eq!(found, want);
    }
}

/// The columns of a row tuple are in the order of the table, those of a key
/// tuple in the order of the index.
#[tokio::test]
async fn a_key_tuple_has_the_order_of_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (1, 20, 0)).await.unwrap();
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = c.open_index_using_name("by_b").await.unwrap();
    c.first().await.unwrap();
    let mut row = c.sec_read_tuple_create();
    let mut key = c.sec_search_tuple_create();
    c.read_row(&mut row).await.unwrap();
    c.read_row(&mut key).await.unwrap();
    let cols = |t: &Tuple| [0, 1].map(|i| t.read_u32(i).unwrap().unwrap());
    assert_eq!((cols(&row), cols(&key)), ([1, 20], [20, 1]));
}

/// What a scan meets when it has no more rows that wait.
#[derive(Clone, Copy, Debug, PartialEq)]
enum AtTheLastRow {
    Nothing,
    /// Another transaction has changed the next row.
    NewerRow,
    /// The same at READ COMMITTED, where the scan keeps its read view, too, also
    /// if a statement begins.
    ReadCommitted,
    /// Someone has the page latched.
    Latch,
    /// A row has been moved on the page, or removed from it.
    OtherClock,
    /// The scan locks its rows from now on.
    Lock,
    /// The transaction has changed the next row.
    OwnChange,
}

/// [`Cursor::try_next`] and [`Cursor::try_prev`] find all rows of a table that
/// is in the pool, also behind the end of a page. Only a latch and a change of
/// the transaction itself need the ordinary way.
#[rstest]
#[tokio::test]
async fn a_scan_reads_on_without_waiting(
    #[values(true, false)] up: bool,
    #[values(
        AtTheLastRow::Nothing,
        AtTheLastRow::NewerRow,
        AtTheLastRow::ReadCommitted,
        AtTheLastRow::Latch,
        AtTheLastRow::OtherClock,
        AtTheLastRow::Lock,
        AtTheLastRow::OwnChange
    )]
    what: AtTheLastRow,
) {
    const N: u32 = 1500;
    let is_there = |a: u32| a % 5 != 3;
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, N).await;
    // Purge has to leave the deleted rows for this one.
    let old = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&old)).await.unwrap();
    c.first().await.unwrap();
    drop(c);
    let trx = begin(&e).await;
    for a in (0..N).filter(|a| !is_there(*a)) {
        delete(&e, &trx, "db/t", a).await.unwrap();
    }
    trx.commit().await.unwrap();
    let mut want: Vec<_> =
        (0..N).filter(|a| is_there(*a)).map(|a| (a, a)).collect();
    if !up {
        want.reverse();
    }

    let level = match what {
        AtTheLastRow::ReadCommitted => TrxLevel::ReadCommitted,
        _ => TrxLevel::RepeatableRead,
    };
    let trx = e.trx_begin(level).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let pool = &e.srv().unwrap().stack.pool;
    if up { c.first().await } else { c.last().await }.unwrap();
    let mut found = vec![current(&mut c).await];
    let mut waited = Vec::new();
    let mut met = 0;
    while found.len() < want.len() {
        let place = c.live.as_ref().unwrap().pb.pcur.place();
        // Far from both ends of a page.
        if met == 0 && n_cached(&c) == 1 && found.len() > 50 {
            met = found.len();
            let before = current(&mut c).await;
            let (next, _) = want[found.len()];
            let (page, _) = place.unwrap();
            let mut latch = None;
            match what {
                AtTheLastRow::Nothing => {}
                AtTheLastRow::NewerRow | AtTheLastRow::ReadCommitted => {
                    let other = begin(&e).await;
                    let t = e.open_table("db/t", Some(&other)).await;
                    let mut t = t.unwrap();
                    // The second one lies behind rows that haven't changed.
                    for a in [next, want[found.len() + 5].0] {
                        update_with(&mut t, a, (a, 5000)).await.unwrap();
                    }
                    drop(t);
                    other.commit().await.unwrap();
                    if what == AtTheLastRow::ReadCommitted {
                        c.stmt_begin();
                    }
                }
                AtTheLastRow::Latch | AtTheLastRow::OtherClock => {
                    let x = LatchMode::Exclusive;
                    let g = pool.get(page, x, GetMode::Always).await;
                    let Some(PageGuard::Write(g)) = g.unwrap() else {
                        panic!("no page")
                    };
                    if what == AtTheLastRow::OtherClock {
                        pool.modify_clock_inc(&g);
                    } else {
                        latch = Some(g);
                    }
                }
                AtTheLastRow::Lock => {
                    c.set_lock_mode(LckMode::S).await.unwrap();
                }
                AtTheLastRow::OwnChange => {
                    let t = e.open_table("db/t", Some(&trx)).await;
                    let to = (next, 5000);
                    update_with(&mut t.unwrap(), next, to).await.unwrap();
                    want[found.len()].1 = 5000;
                }
            }
            let moved = if up { c.try_next() } else { c.try_prev() };
            let has_to_wait =
                matches!(what, AtTheLastRow::Latch | AtTheLastRow::OwnChange);
            assert_eq!(moved, !has_to_wait);
            if !moved {
                assert_eq!(n_cached(&c), 1);
                // Without the copy, it would be read from the page.
                assert!(c.live.as_ref().unwrap().pb.current().is_some());
                assert_eq!(current(&mut c).await, before);
                drop(latch);
                if up { c.next().await } else { c.prev().await }.unwrap();
            }
        } else if !(if up { c.try_next() } else { c.try_prev() }) {
            if up { c.next().await } else { c.prev().await }.unwrap();
            waited.push(found.len());
        }
        found.push(current(&mut c).await);
    }
    assert_ne!(met, 0);
    assert_eq!(found, want);
    assert!(!if up { c.try_next() } else { c.try_prev() });
    assert!(waited.is_empty(), "{waited:?}");
}

/// A locking cursor that has found a row by its key and changed it moves on
/// without waiting, also after a change of another row and after a rollback.
#[tokio::test]
async fn a_scan_changes_its_rows_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    for (from, up) in [(10, true), (50, false)] {
        let mut key = c.clust_search_tuple_create();
        key.write_u32(0, from).unwrap();
        c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        for i in 1..20 {
            let mut old = c.clust_read_tuple_create();
            c.read_row(&mut old).await.unwrap();
            let mut new = old.clone();
            new.write_u32(1, 7000 + i).unwrap();
            c.update_row(&old, &new).await.unwrap();
            if i == 5 {
                insert(&e, &trx, "db/t", (from + 500, 500, 0)).await.unwrap();
            }
            if i == 10 {
                trx.savepoint_take(b"s").await.unwrap();
                insert(&e, &trx, "db/t", (600, 600, 0)).await.unwrap();
                trx.savepoint_rollback(Some(b"s")).await.unwrap();
            }
            assert!(if up { c.try_next() } else { c.try_prev() }, "{i}");
            let at = if up { from + i } else { from - i };
            assert_eq!(current(&mut c).await, (at, at));
        }
    }
}

/// A scan that has locked its rows goes on without locks. It hasn't locked the
/// rows that it finds now, so a change has to lock them.
#[tokio::test]
async fn a_scan_stops_locking() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.first().await.unwrap();
    for _ in 0..5 {
        c.next().await.unwrap();
        assert_eq!(n_cached(&c), 1);
    }
    assert_eq!(c.row_lock(), (true, true));
    c.set_lock_mode(LckMode::None).await.unwrap();
    assert!(c.try_next());
    assert!(n_cached(&c) > 1);
    assert_eq!(current(&mut c).await, (6, 6));
    assert_eq!(c.row_lock(), (false, false));
}

/// A scan of a secondary index that returns whole rows reads one at a time.
#[tokio::test]
async fn whole_rows_of_an_index_are_not_read_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 100).await;
    let trx = begin(&e).await;
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = c.open_index_using_name("by_b").await.unwrap();
    c.set_cluster_access();
    c.first().await.unwrap();
    for i in 1..100 {
        if !c.try_next() {
            c.next().await.unwrap();
        }
        assert_eq!((n_cached(&c), current(&mut c).await), (1, (i, i)));
    }
}
