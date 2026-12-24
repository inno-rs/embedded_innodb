//! Commit LSNs and reads as of an LSN.

use rstest::rstest;

use super::*;
use crate::{
    innodb::innodb0types::Lsn, srv::Srv, trx::trx0purge::HistoryRetention,
};

pub(super) fn config_in(dir: &std::path::Path) -> Config {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_int("log_file_size", 4 << 20).unwrap();
    c
}

async fn start(dir: &std::path::Path, redo: bool) -> Engine {
    let c = config_in(dir);
    if redo {
        Engine::startup(c, Some("Barracuda")).await.unwrap()
    } else {
        Engine::startup_no_redo(c, Some("Barracuda")).await.unwrap()
    }
}

/// `CREATE TABLE <name> (id INT UNSIGNED PRIMARY KEY, v INT UNSIGNED,
/// KEY by_v (v))`; returns the commit LSN.
async fn create_table(e: &Engine, name: &str) -> Lsn {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_u32_col("v").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit_with_lsn().await.unwrap().unwrap()
}

async fn begin(e: &Engine) -> Trx {
    e.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
}

/// `REPLACE INTO db/t VALUES (id, v)`, or `DELETE` if `v` is `None`. The
/// row is found without a lock, as a locked gap would make concurrent
/// inserts deadlock.
async fn put(e: &Engine, trx: &Trx, id: u32, v: Option<u32>) {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, id).unwrap();
    let found = c.moveto(&key, SrchMode::Ge).await.into_result() == Ok(0);
    let mut new = c.clust_read_tuple_create();
    new.write_u32(0, id).unwrap();
    match (found, v) {
        (true, Some(v)) => {
            let mut old = c.clust_read_tuple_create();
            c.read_row(&mut old).await.unwrap();
            new.write_u32(1, v).unwrap();
            c.update_row(&old, &new).await.unwrap();
        }
        (false, Some(v)) => {
            new.write_u32(1, v).unwrap();
            c.insert_row(&new).await.unwrap();
        }
        (true, None) => c.delete_row().await.unwrap(),
        (false, None) => {}
    }
}

/// [`put`] in a transaction of its own; returns the commit LSN.
async fn set(e: &Engine, id: u32, v: Option<u32>) -> Lsn {
    let trx = begin(e).await;
    put(e, &trx, id, v).await;
    trx.commit_with_lsn().await.unwrap().unwrap()
}

/// An open reader, which keeps purge away from everything after it.
async fn hold_purge<'t>(e: &Engine, trx: &'t Trx) -> Cursor<'t> {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    let _ = c.first().await;
    c
}

/// Every commit that wrote something has a commit LSN and an entry in the
/// commit log: insert-only transactions and rolled back ones too.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writing_commits_are_logged(#[values(true, false)] redo: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), redo).await;
    e.database_create("db").await.unwrap();
    let created = create_table(&e, "db/t").await;
    let reader = begin(&e).await;
    let hold = hold_purge(&e, &reader).await;

    let mut lsns = vec![created];
    for v in [Some(1), Some(2), None] {
        let before = e.current_lsn().unwrap();
        let lsn = set(&e, 7, v).await;
        assert!(before < lsn && lsn <= e.current_lsn().unwrap());
        lsns.push(lsn);
    }
    assert!(lsns.is_sorted_by(|a, b| a < b), "{lsns:?}");

    // Nothing written: no commit LSN.
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let _ = c.first().await;
    drop(c);
    assert_eq!(trx.commit_with_lsn().await.unwrap(), None);

    let trx = begin(&e).await;
    put(&e, &trx, 8, Some(1)).await;
    trx.rollback().await.unwrap();

    let sys = &e.srv().unwrap().trx_sys;
    let log = sys.state().commit_log.clone();
    let tail: Vec<_> = log.iter().filter(|c| c.lsn > created).collect();
    assert_eq!(tail.len(), 4, "3 commits and a rollback: {tail:?}");
    assert_eq!(tail[..3].iter().map(|c| c.lsn).collect::<Vec<_>>(), lsns[1..]);
    // Only the update and the delete have update undo, and so a number.
    assert_eq!(
        tail.iter().map(|c| c.trx_no != u64::MAX).collect::<Vec<_>>(),
        [false, true, true, false]
    );
    drop(hold);
    reader.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Transactions that commit at the same time are logged in LSN order,
/// which is also the order of their transaction numbers.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_commits_are_logged_in_lsn_order(
    #[values(true, false)] redo: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), redo).await;
    e.database_create("db").await.unwrap();
    let created = create_table(&e, "db/t").await;
    let reader = begin(&e).await;
    let hold = hold_purge(&e, &reader).await;
    let mut tasks = tokio::task::JoinSet::new();
    for id in 0..8 {
        let e = e.clone();
        tasks.spawn(async move {
            let mut lsns = Vec::new();
            for v in 0..25 {
                lsns.push(set(&e, id * 100, Some(v)).await);
            }
            lsns
        });
    }
    let mut lsns = tasks.join_all().await.concat();
    lsns.sort();
    let sys = &e.srv().unwrap().trx_sys;
    let log = sys.state().commit_log.clone();
    let log: Vec<_> = log.iter().filter(|c| c.lsn > created).collect();
    assert_eq!(log.iter().map(|c| c.lsn).collect::<Vec<_>>(), lsns);
    let nos: Vec<_> =
        log.iter().map(|c| c.trx_no).filter(|&n| n != u64::MAX).collect();
    assert_eq!(nos.len(), 8 * 24);
    assert!(nos.is_sorted());
    drop(hold);
    reader.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Runs purge until it has nothing to do.
async fn purge(srv: &Srv) {
    let mut row = srv.row_env().purger();
    srv.purge.run_until_idle(&mut row).await.unwrap();
}

/// The history floor and the commit LSNs in the commit log.
fn history(srv: &Srv) -> (Lsn, Vec<Lsn>) {
    let st = srv.trx_sys.state();
    (st.history_floor, st.commit_log.iter().map(|c| c.lsn).collect())
}

/// Purge moves the history floor: to the last commit without retention,
/// not at all until a trim, or keeping some bytes of log.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_and_trim_move_the_floor(#[values(true, false)] redo: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), redo).await;
    e.database_create("db").await.unwrap();
    create_table(&e, "db/t").await;
    let srv = e.srv().unwrap().clone();

    let lsn = set(&e, 1, Some(0)).await;
    purge(&srv).await;
    assert_eq!(history(&srv), (lsn, vec![]));

    srv.purge.set_history_retention(HistoryRetention::UntilTrimmed);
    let mut lsns = Vec::new();
    for v in 1..=10 {
        lsns.push(set(&e, 1, Some(v)).await);
    }
    purge(&srv).await;
    assert_eq!(history(&srv), (lsn, lsns.clone()));
    assert!(srv.trx_sys.history_len() >= 10);

    // To the third commit, by its LSN and by one just before the fourth.
    for to in [lsns[2], lsns[3] - 1] {
        srv.trim_mvcc_below_lsn(to).await.unwrap();
        assert_eq!(history(&srv), (lsns[2], lsns[3..].to_vec()));
        assert_eq!(srv.trx_sys.history_len(), 7);
    }
    // Backwards: nothing.
    srv.trim_mvcc_below_lsn(lsns[0]).await.unwrap();
    assert_eq!(history(&srv).0, lsns[2]);

    // An open reader holds back the trim, which goes on once it is gone.
    let reader = begin(&e).await;
    let hold = hold_purge(&e, &reader).await;
    let last = set(&e, 1, Some(11)).await;
    srv.trim_mvcc_below_lsn(Lsn::MAX).await.unwrap();
    assert_eq!(history(&srv), (lsns[9], vec![last]));
    drop(hold);
    reader.commit().await.unwrap();
    purge(&srv).await;
    assert_eq!(history(&srv), (last, vec![]));
    // A trim to the end does not switch the retention off.
    let next = set(&e, 1, Some(12)).await;
    purge(&srv).await;
    assert_eq!(history(&srv), (last, vec![next]));

    let keep = 10_000;
    srv.purge.set_history_retention(HistoryRetention::LogBytes(keep));
    for v in 0..200 {
        set(&e, 1, Some(v)).await;
        purge(&srv).await;
        let kept = e.current_lsn().unwrap() - history(&srv).0;
        // One commit is less than 1000 bytes of log.
        assert!(kept <= keep + keep / 16 + 1000, "{kept}");
        assert!(v < 100 || kept >= keep, "{kept}");
    }

    srv.purge.set_history_retention(HistoryRetention::None);
    purge(&srv).await;
    assert!(history(&srv).1.is_empty());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A normal shutdown purges the retained history; the floor of the next
/// run is not below the end of this one.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_lifts_the_retention(#[values(true, false)] redo: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), redo).await;
    e.database_create("db").await.unwrap();
    create_table(&e, "db/t").await;
    let srv = e.srv().unwrap().clone();
    srv.purge.set_history_retention(HistoryRetention::UntilTrimmed);
    set(&e, 1, Some(0)).await;
    let mut last = 0;
    for v in 1..=10 {
        last = set(&e, 1, Some(v)).await;
    }
    purge(&srv).await;
    assert!(history(&srv).0 < last);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert_eq!(history(&srv), (last, vec![]));
    drop(srv);

    let e = start(dir.path(), redo).await;
    assert!(history(e.srv().unwrap()).0 >= last);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
