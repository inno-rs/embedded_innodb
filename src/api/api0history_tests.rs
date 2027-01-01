//! Purge leaves the undo logs that it has read in the history for a while.

use std::time::Duration;

use rstest::rstest;
use tokio::time::{sleep, timeout};

use super::{
    api0ahead_tests::Setup,
    api0force_tests,
    api0insert_tests::{Kind, LIMIT, begin, create, fill, insert, open},
    *,
};
use crate::{
    buf::pool::{BufferPool, ReadAhead},
    trx::trx0purge::PURGE_BATCH_PAGES,
};

/// Moves the cursor to the row `a`, and returns it.
async fn at(c: &mut Cursor<'_>, a: u32) -> Tuple {
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, a).unwrap();
    let r = c.moveto(&k, SrchMode::Ge).await.into_result();
    assert_eq!(r.unwrap(), 0, "{a}");
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    t
}

/// Deletes the row `a` in a transaction of its own, or gives it a value of
/// `len` bytes 9. Returns the number of the commit.
async fn change(e: &Engine, name: &str, a: u32, len: Option<usize>) -> u64 {
    let trx = begin(e).await;
    let mut c = open(e, &trx, name).await;
    c.set_lock_mode(LckMode::X).await.unwrap();
    let old = at(&mut c, a).await;
    match len {
        None => c.delete_row().await.unwrap(),
        Some(len) => {
            let mut new = c.clust_read_tuple_create();
            new.write_u32(0, a).unwrap();
            new.col_set_value(1, Some(&vec![9; len])).unwrap();
            c.update_row(&old, &new).await.unwrap();
        }
    }
    drop(c);
    let itrx = trx.itrx().unwrap().clone();
    trx.commit().await.unwrap();
    itrx.no()
}

/// Key and length of the value of each row.
async fn rows(e: &Engine, name: &str) -> Vec<(u32, usize)> {
    let trx = begin(e).await;
    let mut c = e.open_table(name, Some(&trx)).await.unwrap();
    let mut all = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        let mut t = c.clust_read_tuple_create();
        c.read_row(&mut t).await.unwrap();
        let v = t.col_get_value(1).unwrap().unwrap();
        all.push((t.read_u32(0).unwrap().unwrap(), v.len()));
        r = c.next().await;
    }
    drop(c);
    trx.commit().await.unwrap();
    all
}

/// The engine dies when purge has read many logs and cut off none. Their rows
/// and long values are gone, and so is one of the tables. The next start
/// purges all of them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_leaves_logs_that_purge_has_read() {
    const LONG: usize = 40_000;
    // With a small one, purge cuts them off earlier.
    const POOL: u64 = 64 << 20;
    let dir = tempfile::tempdir().unwrap();
    let db = api0force_tests::start_with(dir.path(), 0, POOL, true);
    let db = db.await.unwrap();
    let e = &db.engine;
    let srv = e.srv().unwrap().clone();
    fill(e, "db/by_v", Kind::Secondary).await;
    fill(e, "db/gone", Kind::Plain).await;
    create(e, "db/long", Kind::Plain).await;
    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/long").await;
    for a in 0..60 {
        insert(&mut c, a, LONG).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();

    // The task cuts them off after a second, or after many batches, and each
    // time that it is woken counts as one.
    srv.stop_purge_task().await;
    let mut purger = srv.row_env().purger();
    // This finds nothing more, so the count begins again.
    while srv.purge.run_batch(&mut purger).await.unwrap() > 0 {}
    // Purge goes on when all is changed.
    let reader = begin(e).await;
    let mut c = open(e, &reader, "db/gone").await;
    c.first().await.unwrap();
    let mut last = 0;
    for i in 0..20 {
        change(e, "db/by_v", 20 * i, None).await;
        change(e, "db/by_v", 20 * i + 10, Some(50)).await;
        change(e, "db/gone", 20 * i, None).await;
        let len = (i % 2 == 0).then_some(LONG + 1);
        last = change(e, "db/long", i, len).await;
    }
    drop(c);
    reader.commit().await.unwrap();
    while srv.purge.position().0 <= last {
        assert!(srv.purge.run_batch(&mut purger).await.unwrap() > 0);
    }
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/gone").await.unwrap();
    trx.commit().await.unwrap();
    srv.stack.log.flush_to_end().await.unwrap();
    let n_left = srv.trx_sys.history_len();
    db.io.crash_now();
    assert!(n_left >= 80, "{n_left}");
    drop((purger, srv));
    let expected = [rows(e, "db/by_v").await, rows(e, "db/long").await];
    db.crash().await;

    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    let e = &db.engine;
    let srv = e.srv().unwrap().clone();
    let wait = async {
        while srv.trx_sys.history_len() > 0 {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(LIMIT, wait).await.unwrap();
    let now = [rows(e, "db/by_v").await, rows(e, "db/long").await];
    assert_eq!(now, expected);
    let r = e.open_table("db/gone", None).await;
    assert_eq!(r.err().unwrap().code(), DbErr::TableNotFound);
    drop(srv);
    db.shutdown().await.unwrap();
}

/// The logs that purge has read, but not cut off, take at most a sixteenth of
/// the pool, and after some more batches they are cut in any case. A slow
/// shutdown leaves none.
///
/// The test runs the batches itself and looks after each one: beside the purge
/// task, a slow reader would miss the highest numbers.
#[rstest]
#[case::small_pool(320)]
#[case::medium_pool(1600)]
#[case::large_pool(8192)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_that_are_not_cut_off_stay_few(#[case] frames: u64) {
    const BATCH: usize = PURGE_BATCH_PAGES as usize;
    let part = frames as usize / 16;
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup { frames, ..Setup::new(ReadAhead::Off) };
    let (e, _) = setup.start(dir.path()).await;
    let srv = e.srv().unwrap().clone();
    assert_eq!(srv.stack.pool.stats().pages_total as u64, frames);
    fill(&e, "db/t", Kind::Plain).await;
    srv.stop_purge_task().await;
    let mut purger = srv.row_env().purger();
    while srv.purge.run_batch(&mut purger).await.unwrap() > 0 {}
    // Purge has to wait for this one.
    let reader = begin(&e).await;
    assert!(!rows(&e, "db/t").await.is_empty());
    let mut c = e.open_table("db/t", Some(&reader)).await.unwrap();
    c.first().await.unwrap();
    let mut nos = Vec::new();
    for i in 0..800 {
        nos.push(change(&e, "db/t", 10 * i, Some(60)).await);
    }
    drop(c);
    let trx_sys = srv.trx_sys.clone();
    assert_eq!(trx_sys.history_len(), 800);
    reader.commit().await.unwrap();
    let (mut most, mut most_at_the_end) = (0, 0);
    loop {
        assert!(srv.purge.run_batch(&mut purger).await.unwrap() > 0);
        let read = srv.purge.position().0;
        let unread = nos.iter().filter(|n| **n >= read).count();
        let uncut = trx_sys.history_len() as usize - unread;
        most = most.max(uncut);
        if (1..200).contains(&unread) {
            most_at_the_end = most_at_the_end.max(uncut);
        }
        if unread == 0 {
            break;
        }
    }
    println!("{most} logs, {most_at_the_end} at the end");
    assert!(most <= part, "{most}");
    if frames > 1000 {
        // Also after it has been cut for the first time.
        let end = most_at_the_end;
        assert!(end > 3 * BATCH, "{most} logs, {end} at the end");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert_eq!(trx_sys.history_len(), 0);
}
