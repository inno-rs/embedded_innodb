//! Commits without waiting (`docs/design/commit-without-waiting.md`): they
//! leave the same behind as the others, and where they would have to wait,
//! they change nothing.

use std::{future::Future, pin::pin, task::Poll, time::Duration};

use rand::{Rng, SeedableRng, rngs::StdRng};
use rstest::rstest;

use super::{
    api0ahead_tests::{Setup, table},
    api0insert_tests::{
        Kind, begin, cached_undo_pages, create, insert, log, open, pages, row,
        rows, start, undo_page,
    },
    *,
};
use crate::{
    buf::pool::{BufferPool, GetMode, LatchMode, ReadAhead},
    mtr::mtr0mtr::MtrLogSink,
    srv::Srv,
    tests::{
        test0event::{ChangesCommitted, Recorder, TrxCommitted},
        test0rules::{Plant, plant},
    },
};

/// What a commit changes in memory: the LSN, what is reserved in the log, the
/// number of locks and of transactions, and the undo logs of each segment.
type InMemory = (u64, u64, usize, usize, Vec<(Vec<usize>, Vec<usize>)>);

async fn in_memory(srv: &Srv) -> InMemory {
    let sys = &srv.trx_sys;
    let mut undo = Vec::new();
    for &id in &sys.shared.rseg_list {
        let rseg = sys.rseg(id).unwrap().lock();
        let cached = rseg.insert_undo_cached.iter().map(|u| u.id);
        undo.push((rseg.insert_undo_list.clone(), cached.collect()));
    }
    let (n_locks, n_trx) = (srv.lock_sys.n_locks(), sys.trx_list().len());
    let log = log(srv);
    (log.get_lsn(), log.reserved(), n_locks, n_trx, undo)
}

/// Each thing that a commit would have to wait for, alone: nothing changes.
/// Once it is free, the commit goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_changes_nothing_if_it_would_have_to_wait() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    let pool = &srv.stack.pool;
    let mut next = 1;

    macro_rules! refuses {
        ($what:literal, |$undo:ident| $hold:expr) => {{
            let trx = begin(&e).await;
            let mut c = open(&e, &trx, "db/t").await;
            insert(&mut c, next, 60).await.unwrap();
            drop(c);
            let itrx = trx.itrx().unwrap();
            let $undo = undo_page(&trx).await;
            let frame = async || {
                let g = pool.get($undo, LatchMode::Shared, GetMode::Always);
                g.await.unwrap().unwrap().as_ref().to_vec()
            };
            let before = (in_memory(srv).await, frame().await);
            let held = $hold;
            assert!(itrx.try_commit().is_none(), $what);
            drop(held);
            assert_eq!((in_memory(srv).await, frame().await), before, $what);
            assert_eq!(itrx.state(), crate::trx::trx0types::TrxState::Active);
            itrx.try_commit().expect($what).unwrap();
            let (lsn, reserved, n_locks, n_trx, _) = in_memory(srv).await;
            assert!(lsn > before.0.0);
            assert_eq!((reserved, n_locks, n_trx), (0, 0, 0), $what);
            assert_ne!(frame().await, before.1, $what);
            trx.commit().await.unwrap();
            assert!(rows(&e, "db/t").await.contains(&(next, 60)), $what);
            next += 10;
        }};
    }
    refuses!("the undo page", |undo| {
        pool.try_get(undo, LatchMode::Shared).unwrap()
    });
    refuses!("the log files", |_undo| {
        let mut rooms = Vec::new();
        while let Some(room) = srv.stack.log.try_log_room(16 << 10) {
            rooms.push(room);
        }
        rooms
    });

    // An engine that has stopped writing. The ordinary way says so.
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    insert(&mut c, next, 60).await.unwrap();
    drop(c);
    let before = in_memory(srv).await;
    srv.stack.env.stop("on purpose");
    assert!(trx.itrx().unwrap().try_commit().is_none());
    assert_eq!(in_memory(srv).await, before);
    trx.commit().await.unwrap_err();
}

/// The commit of a transaction that has only read or locked rows needs no
/// mini-transaction. It gives back its locks and its place in the list.
#[tokio::test]
async fn a_commit_without_changes_has_no_mini_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    for locks in [false, true] {
        let trx = begin(&e).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        if locks {
            c.lock(LckMode::Ix).await.unwrap();
            c.set_lock_mode(LckMode::X).await.unwrap();
        }
        c.first().await.unwrap();
        drop(c);
        assert_eq!(srv.lock_sys.n_locks() > 0, locks);
        let events = Recorder::default();
        {
            let _listening = events.listen();
            trx.commit().await.unwrap();
        }
        let trace = events.trace();
        assert_eq!(trace.all::<TrxCommitted>().count(), 1);
        assert_eq!(trace.all::<ChangesCommitted>().count(), 0);
        assert_eq!(srv.lock_sys.n_locks(), 0);
        assert_eq!(srv.trx_sys.trx_list().len(), 0);
    }
}

/// Transactions that need something rarer take the ordinary way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rarer_commits_take_the_ordinary_way() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    create(&e, "db/big", Kind::Plain).await;
    let n = rows(&e, "db/t").await.len();

    let check = async |what: &str, trx: Trx, is_short: bool| {
        let r = trx.itrx().unwrap().try_commit();
        assert_eq!(r.is_some(), is_short, "{what}");
        trx.commit().await.unwrap();
        assert_eq!(srv.trx_sys.trx_list().len(), 0, "{what}");
        assert_eq!(srv.lock_sys.n_locks(), 0, "{what}");
    };
    check("nothing", begin(&e).await, false).await;

    for (what, inserts, deletes) in [
        ("an insert", true, false),
        ("a delete", false, true),
        ("both", true, true),
    ] {
        let trx = begin(&e).await;
        let mut c = open(&e, &trx, "db/t").await;
        if inserts {
            insert(&mut c, 7 + 10 * u32::from(deletes), 60).await.unwrap();
        }
        if deletes {
            c.set_lock_mode(LckMode::X).await.unwrap();
            let mut k = c.clust_search_tuple_create();
            k.write_u32(0, 100 + 10 * u32::from(inserts)).unwrap();
            c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
            c.delete_row().await.unwrap();
        }
        drop(c);
        check(what, trx, !deletes).await;
    }
    assert_eq!(rows(&e, "db/t").await.len(), n);

    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/new", TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    trx.table_create(&s).await.unwrap();
    check("a DDL", trx, false).await;
    e.open_table("db/new", None).await.unwrap();

    // The first number is a log that is cached again, the second one a page
    // that is too full for that, and the third one several pages.
    let mut first = 0;
    for (n_rows, is_short) in [(300, true), (1_050, false), (4_000, false)] {
        let trx = begin(&e).await;
        let mut c = open(&e, &trx, "db/big").await;
        for a in first..first + n_rows {
            insert(&mut c, a, 10).await.unwrap();
        }
        first += n_rows;
        drop(c);
        let size = {
            let logs = trx.itrx().unwrap().undo_logs();
            logs.insert_undo.as_ref().unwrap().size
        };
        assert_eq!(size > 1, n_rows == 4_000, "{size}");
        check(&format!("{n_rows} rows"), trx, is_short).await;
    }
    assert_eq!(rows(&e, "db/big").await.len(), first as usize);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Both ways leave the same pages, undo logs and rows.
#[rstest]
#[tokio::test]
async fn both_ways_leave_the_same(#[values(0, 1, 2)] flush_mode: u64) {
    let mut results = Vec::new();
    for is_short in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (e, _) = Setup::new(ReadAhead::Off).start(dir.path()).await;
        create(&e, "db/t", Kind::Plain).await;
        let srv = e.srv().unwrap();
        srv.trx_sys.set_flush_log_at_trx_commit(flush_mode);
        let mut rng = StdRng::seed_from_u64(9);
        let (mut a, mut lsns) = (0, Vec::new());
        for i in 0..400 {
            let trx = begin(&e).await;
            let mut c = open(&e, &trx, "db/t").await;
            for _ in 0..[1, 1, 3, 40][i % 4] {
                let row = row(&c, a, rng.random_range(0..300));
                c.insert_row(&row).await.unwrap();
                a += 1;
            }
            drop(c);
            if i % 7 == 3 {
                trx.rollback().await.unwrap();
                continue;
            }
            let t = trx.itrx().unwrap().clone();
            if is_short {
                // This checks that it is possible, and the next one uses it.
                assert!(i % 5 != 0 || t.try_commit().unwrap().is_ok());
            } else {
                plant(Some(Plant::CommitsWait));
            }
            lsns.push(trx.commit_with_lsn().await.unwrap());
            plant(None);
            assert_eq!(srv.lock_sys.n_locks(), 0);
            assert_eq!(srv.trx_sys.trx_list().len(), 0);
        }
        if !is_short {
            assert!(lsns.iter().all(Option::is_some));
        }
        let space = table(&e, "db/t").await.clust().def.space;
        let n =
            e.srv().unwrap().stack.env.fil.space_get_size(space).await as u32;
        let mut all = pages(&e, space, n).await;
        all.extend(cached_undo_pages(&e).await);
        let undo = in_memory(srv).await.4;
        results.push((rows(&e, "db/t").await, undo, all));
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    let (long, short) = (results.pop().unwrap(), results.pop().unwrap());
    assert_eq!(short.0, long.0);
    assert_eq!(short.1, long.1);
    let differs = short.2.iter().zip(&long.2).position(|(a, b)| a != b);
    assert_eq!((differs, short.2.len()), (None, long.2.len()));
}

/// The caller drops a commit while its log is written. A shutdown waits for
/// that, and the rows are there afterwards.
#[rstest]
#[tokio::test]
async fn a_commit_is_dropped_during_its_log_write(
    #[values(1, 2)] flush_mode: u64,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap().clone();
    srv.trx_sys.set_flush_log_at_trx_commit(flush_mode);
    for a in [1, 11, 21] {
        let trx = begin(&e).await;
        let mut c = open(&e, &trx, "db/t").await;
        insert(&mut c, a, 60).await.unwrap();
        drop(c);
        assert!(!srv.trx_sys.has_unfinished());
        {
            let mut commit = pin!(trx.commit());
            let first = std::future::poll_fn(|cx| {
                Poll::Ready(commit.as_mut().poll(cx).is_pending())
            });
            assert!(first.await, "the log is written by a task");
            assert_eq!(srv.trx_sys.trx_list().len(), 0);
            assert_eq!(srv.lock_sys.n_locks(), 0);
            assert!(srv.trx_sys.has_unfinished());
        }
        assert!(srv.trx_sys.has_unfinished(), "after the drop");
        if a == 21 {
            break;
        }
        let ended = async {
            while srv.trx_sys.has_unfinished() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), ended).await.unwrap();
        let log = log(&srv);
        assert_eq!(log.written_to_all_lsn(), log.get_lsn());
        assert!(flush_mode == 2 || log.flushed_to_disk_lsn() == log.get_lsn());
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    drop(srv);
    let (e, _) = Setup::new(ReadAhead::Off).start(dir.path()).await;
    let rows = rows(&e, "db/t").await;
    assert!([1, 11, 21].iter().all(|a| rows.contains(&(*a, 60))));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
