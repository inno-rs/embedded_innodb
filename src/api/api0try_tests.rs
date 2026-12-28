//! Searches without waiting (`docs/design/search-without-waiting.md`): they
//! find the same as the others, and where they would have to wait, they
//! change nothing.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use rstest::rstest;
use tokio::time::timeout;

use super::{
    api0ahead_tests::{
        Setup, create, delete, evict, find, insert, key, leaves, number, table,
    },
    *,
};
use crate::{
    buf::pool::{BufferPool, GetMode, LatchMode, PoolImpl, ReadAhead},
    innodb::innodb0types::PageId,
    srv::PageFormat,
};

const LIMIT: Duration = Duration::from_secs(60);
/// The table has the even numbers below this, without those that are deleted.
const END: u32 = 400;

/// An engine with the table `db/t`, all of it in the pool.
async fn start(s: &Setup, dir: &std::path::Path) -> Engine {
    let (e, _) = s.start(dir).await;
    create(&e, "db/t").await;
    insert(&e, "db/t", (0..END / 2).map(|i| 2 * i)).await;
    delete(&e, "db/t", (0..END / 20).map(|i| 20 * i)).await;
    e
}

fn key_of(c: &Cursor<'_>, i: u32) -> Tuple {
    let mut k = c.clust_search_tuple_create();
    k.col_set_value(0, Some(&key(i))).unwrap();
    k
}

/// What a search has found: its outcome, the row, and the one behind it.
async fn found(
    c: &mut Cursor<'_>,
    o: MovetoOutcome,
) -> (MovetoOutcome, Option<(u32, Option<u32>)>) {
    if o.status.is_err() {
        return (o, None);
    }
    let row = number(c).await;
    let next = match c.next().await {
        Ok(()) => Some(number(c).await),
        Err(_) => None,
    };
    (o, Some((row, next)))
}

/// Each search gives the same in both ways, and so does what follows it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_ways_find_the_same(
    #[values(PoolImpl::Hash, PoolImpl::VmCache)] pool: PoolImpl,
    #[values(PageFormat::Plain, PageFormat::Truncated)] format: PageFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { pool, format, ..Setup::new(ReadAhead::Tree) };
    let e = start(&s, dir.path()).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut a = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut b = e.open_table("db/t", Some(&trx)).await.unwrap();
    for matches in [MatchMode::Closest, MatchMode::Exact] {
        a.set_match_mode(matches);
        b.set_match_mode(matches);
        for mode in [SrchMode::Ge, SrchMode::G, SrchMode::Le, SrchMode::L] {
            let (mut n, mut n_there) = (0, 0);
            for i in 0..END + 2 {
                let k = key_of(&a, i);
                let Some(o) = a.try_moveto(&k, mode) else { continue };
                n += 1;
                n_there += u32::from(i % 2 == 0 && i % 20 != 0 && i < END);
                let short = found(&mut a, o).await;
                let o = b.moveto_waiting(&k, mode).await;
                let long = found(&mut b, o).await;
                assert_eq!(short, long, "{i} {mode:?} {matches:?}");
            }
            // The others look at more than one record, and so does a search for
            // a key that isn't there. Purge can have a latch now and then.
            let is_short = matches == MatchMode::Exact || mode == SrchMode::Ge;
            let n_rows = END / 2 - END / 20;
            let least = if is_short { n_rows * 9 / 10 } else { 0 };
            assert!(n_there >= least, "{n_there} {mode:?} {matches:?}");
            assert!(is_short || n == 0, "{n} {mode:?} {matches:?}");
        }
    }
    drop((a, b));
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A row that has changed after the read view was opened is not for the short
/// way. The ordinary one finds the old version.
#[tokio::test]
async fn an_old_version_takes_the_ordinary_way() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    delete(&e, "db/t", [2].into_iter()).await;
    let k = key_of(&c, 2);
    assert_eq!(c.try_moveto(&k, SrchMode::Ge), None);
    assert_eq!(c.moveto(&k, SrchMode::Ge).await.into_result(), Ok(0));
    assert_eq!(number(&mut c).await, 2);
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// If a latch isn't free or the leaf isn't in the pool, the short way changes
/// nothing: the cursor stays on its row and goes on from there. Then the
/// ordinary way finds the row once it can.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_changes_nothing_if_it_would_have_to_wait() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(&Setup::new(ReadAhead::Off), dir.path()).await;
    let srv = e.srv().unwrap();
    let pool = &srv.stack.pool;
    let of_table = leaves(&e).await;
    let root = table(&e, "db/t").await.clust().def.root_page_id();
    let first_leaf = PageId { page_no: of_table[0], ..root };
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let k = key_of(&c, 2);

    for page in [root, first_leaf] {
        find(&mut c, 302, SrchMode::Ge).await.unwrap();
        let x = LatchMode::Exclusive;
        let latch = pool.get(page, x, GetMode::Always).await.unwrap();
        assert_eq!(c.try_moveto(&k, SrchMode::Ge), None, "{page}");
        assert_eq!(number(&mut c).await, 302);
        {
            let mut search = Box::pin(c.moveto(&k, SrchMode::Ge));
            let early = timeout(Duration::from_millis(20), &mut search).await;
            assert!(early.is_err(), "it didn't wait for {page}");
            drop(latch);
            let o = timeout(LIMIT, search).await.unwrap();
            assert_eq!(o.into_result(), Ok(0));
        }
        assert_eq!(number(&mut c).await, 2);
    }

    find(&mut c, 302, SrchMode::Ge).await.unwrap();
    let mut io = srv.io.read().await.unwrap();
    crate::btr::btr0io::BtrIo::lock_index(&mut io, root, true).await.unwrap();
    assert_eq!(c.try_moveto(&k, SrchMode::Ge), None, "index latch");
    drop(io);
    c.next().await.unwrap();
    assert_eq!(number(&mut c).await, 304);

    evict(&e, &of_table).await;
    assert_eq!(c.try_moveto(&k, SrchMode::Ge), None, "not in the pool");
    assert_eq!(number(&mut c).await, 304);
    assert_eq!(c.moveto(&k, SrchMode::Ge).await.into_result(), Ok(0));
    assert_eq!(number(&mut c).await, 2);
    // Now it is.
    assert!(c.try_moveto(&k, SrchMode::Ge).is_some());
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A try that fails counts none of the pages that it has passed, and one that
/// succeeds counts the same as the ordinary way.
#[tokio::test]
async fn pages_count_once() {
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = Setup::new(ReadAhead::Off).start(dir.path()).await;
    create(&e, "db/t").await;
    insert(&e, "db/t", 0..END).await;
    let pool = &e.srv().unwrap().stack.pool;
    let requests = || pool.stats().read_requests;
    let first_leaf = leaves(&e).await[0];
    let root = table(&e, "db/t").await.clust().def.root_page_id();
    let first_leaf = PageId { page_no: first_leaf, ..root };
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let k = key_of(&c, 0);

    let start = requests();
    c.moveto_waiting(&k, SrchMode::Ge).await.into_result().unwrap();
    let n = requests() - start;
    assert!(n >= 2, "{n}");
    assert!(c.try_moveto(&k, SrchMode::Ge).is_some());
    assert_eq!(requests() - start, 2 * n);

    let latch = pool.try_get(first_leaf, LatchMode::Exclusive).unwrap();
    assert_eq!(c.try_moveto(&k, SrchMode::Ge), None);
    assert_eq!(requests() - start, 2 * n);
    drop(latch);
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A task that finds all its rows in memory lets the others run.
#[tokio::test]
async fn searches_give_way_to_other_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    static HAS_RUN: AtomicBool = AtomicBool::new(false);
    let other = tokio::spawn(async { HAS_RUN.store(true, Ordering::Relaxed) });
    let mut n = 0;
    while !HAS_RUN.load(Ordering::Relaxed) {
        find(&mut c, 2, SrchMode::Ge).await.unwrap();
        n += 1;
        assert!(n < 10_000, "the other task doesn't run");
    }
    other.await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
