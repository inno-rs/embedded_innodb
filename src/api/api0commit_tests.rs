//! Commits without waiting (`docs/design/commit-without-waiting.md`): they
//! leave the same behind as the others, and where they would have to wait,
//! they change nothing.

use std::{future::Future, pin::pin, task::Poll, time::Duration};

use rand::{Rng, SeedableRng, rngs::StdRng};
use rstest::rstest;

use super::{
    api0ahead_tests::{Setup, table},
    api0insert_tests::{
        Kind, begin, cached_undo_pages, create, insert, log, open, page,
        pages, row, rows, start, undo_page,
    },
    *,
};
use crate::{
    buf::pool::{BufferPool, GetMode, LatchMode, ReadAhead},
    innodb::innodb0types::PageId,
    mtr::mtr0mtr::MtrLogSink,
    srv::Srv,
    tests::{
        test0event::{ChangesCommitted, Recorder, TrxCommitted},
        test0rules::{Plant, plant},
    },
    trx::{
        trx0rseg::{TRX_RSEG, TRX_RSEG_HISTORY},
        trx0types::TrxState,
        trx0undo::TrxUndo,
    },
    ut::ut0sync::Ordering::{Relaxed, SeqCst},
};

/// What a commit changes in memory: the LSN, what is reserved in the log, the
/// number of locks and of transactions, the undo logs of each segment, the
/// next number of a transaction, and the lengths of the history.
type InMemory = (u64, u64, usize, usize, Vec<[Vec<usize>; 4]>, [u64; 4]);

async fn in_memory(srv: &Srv) -> InMemory {
    let sys = &srv.trx_sys;
    let mut undo = Vec::new();
    for &id in &sys.shared.rseg_list {
        let rseg = sys.rseg(id).unwrap().lock();
        let ids = |undo: &[TrxUndo]| undo.iter().map(|u| u.id).collect();
        undo.push([
            rseg.insert_undo_list.clone(),
            ids(&rseg.insert_undo_cached),
            rseg.update_undo_list.clone(),
            ids(&rseg.update_undo_cached),
        ]);
    }
    let shared = &sys.shared;
    let history = [
        sys.state().max_trx_id,
        shared.rseg_history_len.load(Relaxed),
        shared.n_uncut_logs.load(Relaxed),
        shared.n_logs_added.load(Relaxed),
    ];
    let (n_locks, n_trx) = (srv.lock_sys.n_locks(), sys.trx_list().len());
    let log = log(srv);
    (log.get_lsn(), log.reserved(), n_locks, n_trx, undo, history)
}

/// The pages that a commit writes for an undo log of updates: that of the log,
/// the header of the segment, and the first page of its history.
async fn history_pages(srv: &Srv, trx: &Trx) -> [PageId; 3] {
    let (undo, id) = {
        let logs = trx.itrx().unwrap().undo_logs();
        let undo = logs.update_undo.as_ref().unwrap();
        let page = PageId { space_id: undo.space, page_no: undo.hdr_page_no };
        (page, undo.rseg_id)
    };
    let pages = srv.trx_sys.rseg(id).unwrap().lock().pages;
    let header = PageId { space_id: pages.space, page_no: pages.page_no };
    let page_no = history_first(srv, header).await;
    [undo, header, PageId { page_no, ..header }]
}

/// The page of the first log in the history of the segment with this `header`.
async fn history_first(srv: &Srv, header: PageId) -> u32 {
    let g = srv.stack.pool.get(header, LatchMode::Shared, GetMode::Always);
    let g = g.await.unwrap().unwrap();
    // The first address in the list comes after its length.
    let first = &g.as_ref()[TRX_RSEG + TRX_RSEG_HISTORY + 4..][..4];
    u32::from_be_bytes(first.try_into().unwrap())
}

/// Changes the value of the row `a`, or deletes it.
async fn change(e: &Engine, trx: &Trx, a: u32, len: Option<usize>) {
    let mut c = open(e, trx, "db/t").await;
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.set_match_mode(MatchMode::Exact);
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, a).unwrap();
    c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
    let Some(len) = len else {
        return c.delete_row().await.unwrap();
    };
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await.unwrap();
    let new = row(&c, a, len);
    c.update_row(&old, &new).await.unwrap();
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
            assert_eq!(itrx.state(), TrxState::Active);
            itrx.try_commit().expect($what).unwrap();
            let (lsn, reserved, n_locks, n_trx, ..) = in_memory(srv).await;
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

/// A caller that is no future, as in C. It waits only for the write of the log,
/// when the transaction has ended already, and not at all if nothing is to be
/// written. If the commit has to wait for something else, it isn't begun.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_waits_only_for_the_log(#[values(0, 1, 2)] flush_mode: u64) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap().clone();
    srv.trx_sys.set_flush_log_at_trx_commit(flush_mode);
    let mut trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    insert(&mut c, 1, 60).await.unwrap();
    drop(c);
    let undo = undo_page(&trx).await;
    let before = in_memory(&srv).await;
    let held = srv.stack.pool.try_get(undo, LatchMode::Shared).unwrap();
    assert!(trx.commit_now(|_| unreachable!("it has begun")).is_none());
    drop(held);
    assert_eq!(in_memory(&srv).await, before);

    let mut waits = 0;
    let lsn = trx.commit_now(|write| {
        waits += 1;
        assert_eq!(srv.trx_sys.trx_list().len(), 0);
        assert_eq!(srv.lock_sys.n_locks(), 0);
        assert!(srv.trx_sys.has_unfinished(), "a shutdown waits");
        let rt = tokio::runtime::Handle::current();
        Ok(tokio::task::block_in_place(|| rt.block_on(write)))
    });
    let lsn = lsn.unwrap().unwrap().unwrap();
    assert_eq!(waits, u32::from(flush_mode != 0));
    assert!(lsn > before.0);
    assert!(!srv.trx_sys.has_unfinished());
    assert_eq!((srv.trx_sys.trx_list().len(), srv.lock_sys.n_locks()), (0, 0));
    let log = log(&srv);
    assert!(flush_mode == 0 || log.written_to_all_lsn() >= lsn);
    assert!(flush_mode != 1 || log.flushed_to_disk_lsn() >= lsn);
    drop(trx);
    assert!(rows(&e, "db/t").await.contains(&(1, 60)));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The same for a transaction that has updated or deleted a row. It takes its
/// number only if it has all pages.
async fn a_change_waits_for_each_page() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    srv.stop_purge_task().await;
    let (pool, sys) = (&srv.stack.pool, &srv.trx_sys);
    let rooms = || {
        let mut rooms = Vec::new();
        while let Some(room) = srv.stack.log.try_log_room(16 << 10) {
            rooms.push(room);
        }
        rooms
    };
    let mut a = 0;
    for what in ["log", "header", "history", "room", "number"] {
        for deletes in [false, true] {
            // The first and the last transaction get the same segment. They are
            // open at the same time, so their undo logs are on different pages.
            // That of the first one is the newest of the history then.
            let len = (!deletes).then_some(70);
            let first = begin(&e).await;
            change(&e, &first, a, len).await;
            let mut others = Vec::new();
            for i in 1..sys.shared.rseg_list.len() as u32 {
                let other = begin(&e).await;
                change(&e, &other, 1_000 + 10 * i, len).await;
                others.push(other);
            }
            let trx = begin(&e).await;
            change(&e, &trx, a + 10, len).await;
            first.commit().await.unwrap();
            for other in others {
                other.rollback().await.unwrap();
            }
            a += 20;
            let ids = history_pages(srv, &trx).await;
            assert!(ids[0] != ids[1] && ids[0] != ids[2] && ids[1] != ids[2]);
            let frames = async || {
                let mut all = Vec::new();
                for id in ids {
                    let g = pool.get(id, LatchMode::Shared, GetMode::Always);
                    all.push(g.await.unwrap().unwrap().as_ref().to_vec());
                }
                all
            };
            let before = (in_memory(srv).await, frames().await);
            let t = trx.itrx().unwrap();
            let held = |i: usize| pool.try_get(ids[i], LatchMode::Shared);
            let r = match what {
                "log" => held(0).map(|_g| t.try_commit()).unwrap(),
                "header" => held(1).map(|_g| t.try_commit()).unwrap(),
                "history" => held(2).map(|_g| t.try_commit()).unwrap(),
                "room" => {
                    let _rooms = rooms();
                    t.try_commit()
                }
                _ => {
                    let reserved = &sys.shared.reserved_trx_ids;
                    let n = reserved.swap(0, SeqCst);
                    let r = t.try_commit();
                    reserved.store(n, SeqCst);
                    r
                }
            };
            assert!(r.is_none(), "{what}");
            let after = (in_memory(srv).await, frames().await);
            assert_eq!(after.0, before.0, "{what}");
            assert!(after.1 == before.1, "{what}: a page has changed");
            assert_eq!(t.state(), TrxState::Active);

            let lsn = t.try_commit().expect(what).unwrap();
            let after = in_memory(srv).await;
            assert!(lsn > before.0.0);
            assert_eq!((after.1, after.2, after.3), (0, 0, 0), "{what}");
            let [no, n_logs, n_uncut, n_added] = before.0.5;
            let one_more = [no + 1, n_logs + 1, n_uncut, n_added + 1];
            assert_eq!(after.5, one_more, "{what}");
            // The log is the first one of the history now.
            assert_eq!(history_first(srv, ids[1]).await, ids[0].page_no);
            trx.commit().await.unwrap();
            let row = rows(&e, "db/t").await;
            let row = row.iter().find(|r| r.0 == a - 10).map(|r| r.1);
            assert_eq!(row, len, "{what}");
        }
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_commits_only_with_all_pages() {
    a_change_waits_for_each_page().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[should_panic(expected = "assertion `left == right` failed: log")]
async fn a_number_before_the_pages_is_found() {
    plant(Some(Plant::NumberBeforePages));
    a_change_waits_for_each_page().await;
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
        check(what, trx, true).await;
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

    // An undo log of updates that isn't cached again goes to purge.
    for n_rows in [100, 300, 1_050] {
        let trx = begin(&e).await;
        let mut c = open(&e, &trx, "db/big").await;
        c.set_lock_mode(LckMode::X).await.unwrap();
        c.first().await.unwrap();
        for _ in 0..n_rows {
            c.delete_row().await.unwrap();
            c.next().await.unwrap();
        }
        drop(c);
        let size = {
            let logs = trx.itrx().unwrap().undo_logs();
            logs.update_undo.as_ref().unwrap().size
        };
        assert_eq!(size > 1, n_rows == 1_050, "{size}");
        check(&format!("{n_rows} deletes"), trx, true).await;
        first -= n_rows;
        assert_eq!(rows(&e, "db/big").await.len(), first as usize);
    }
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
        // It would take pages out of the history at any moment.
        srv.stop_purge_task().await;
        srv.trx_sys.set_flush_log_at_trx_commit(flush_mode);
        let mut rng = StdRng::seed_from_u64(9);
        let (mut a, mut lsns, mut there) = (0, Vec::new(), Vec::new());
        for i in 0..400 {
            let trx = begin(&e).await;
            let mut c = open(&e, &trx, "db/t").await;
            let first = a;
            for _ in 0..[1, 1, 3, 40, 1, 0][i % 6] {
                let row = row(&c, a, rng.random_range(0..300));
                c.insert_row(&row).await.unwrap();
                a += 1;
            }
            drop(c);
            let new = first..a;
            // Some with an undo log for each, and some only with that for
            // updates.
            let changed =
                (i % 3 == 2).then(|| rng.random_range(0..there.len()));
            if let Some(n) = changed {
                change(&e, &trx, there[n], (i % 2 == 0).then_some(90)).await;
            }
            if i % 7 == 3 {
                trx.rollback().await.unwrap();
                continue;
            }
            if let Some(n) = changed.filter(|_| i % 2 != 0) {
                there.remove(n);
            }
            there.extend(new);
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
        for &id in &srv.trx_sys.shared.rseg_list {
            let ids: Vec<_> = {
                let rseg = srv.trx_sys.rseg(id).unwrap().lock();
                let undo = rseg.update_undo_cached.iter();
                undo.map(|u| (u.space, u.hdr_page_no))
                    .chain([(rseg.pages.space, rseg.pages.page_no)])
                    .collect()
            };
            for (space_id, page_no) in ids {
                all.push(page(&e, PageId { space_id, page_no }).await);
            }
        }
        let (.., undo, history) = in_memory(srv).await;
        results.push((rows(&e, "db/t").await, (undo, history), all));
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
