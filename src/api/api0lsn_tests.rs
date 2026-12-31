//! Commit LSNs and reads as of an LSN.

use std::{collections::BTreeSet, sync::Arc};

use rstest::rstest;

use super::*;
use crate::{
    dict::dict0mem::DictTable,
    innodb::innodb0types::Lsn,
    srv::Srv,
    tests::test0event::{ReadIsChecked, Recorder},
    trx::trx0purge::HistoryRetention,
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

/// Transactions that commit at the same time are logged in LSN order. That
/// is the order of their numbers only within a rollback segment.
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
    let nos: BTreeSet<_> =
        log.iter().map(|c| c.trx_no).filter(|&n| n != u64::MAX).collect();
    assert_eq!(nos.len(), 8 * 24);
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

/// A new retention keeps all that is still there, also what the one before
/// it had given up but an open reader has kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_retention_keeps_what_is_left() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), true).await;
    e.database_create("db").await.unwrap();
    create_table(&e, "db/t").await;
    let srv = e.srv().unwrap().clone();
    srv.purge.set_history_retention(HistoryRetention::LogBytes(0));
    let reader = begin(&e).await;
    let hold = hold_purge(&e, &reader).await;
    for v in 0..3 {
        set(&e, 1, Some(v)).await;
    }
    purge(&srv).await;
    let before = history(&srv);
    assert_eq!(before.1.len(), 3);

    srv.purge.set_history_retention(HistoryRetention::UntilTrimmed);
    drop(hold);
    reader.commit().await.unwrap();
    purge(&srv).await;
    assert_eq!(history(&srv), before);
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
    // In no rollback segment.
    assert_eq!(srv.trx_sys.history_len(), 0);
    drop(srv);

    let e = start(dir.path(), redo).await;
    assert!(history(e.srv().unwrap()).0 >= last);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The engine with `db/t`, keeping all history from now on.
async fn start_keeping(dir: &std::path::Path) -> Engine {
    let e = start(dir, true).await;
    e.database_create("db").await.unwrap();
    create_table(&e, "db/t").await;
    e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
    e
}

fn code<T>(r: Result<T>) -> Option<DbErr> {
    r.err().map(|e| e.code())
}

/// The rows `(id, v)` of `db/t` by index `name`.
async fn rows(e: &Engine, trx: &Trx, name: &str) -> Result<Vec<(u32, u32)>> {
    let t = e.open_table("db/t", Some(trx)).await?;
    let mut c = t.open_index_using_name(name).await?;
    c.set_cluster_access();
    let mut out = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        out.push(read(&mut c).await?);
        r = c.next().await;
    }
    match code(r) {
        Some(DbErr::EndOfIndex | DbErr::RecordNotFound) => Ok(out),
        Some(e) => Err(Error::new(e)),
        None => unreachable!(),
    }
}

async fn read(c: &mut Cursor<'_>) -> Result<(u32, u32)> {
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await?;
    let col = |i| t.read_u32(i).unwrap().unwrap();
    Ok((col(0), col(1)))
}

async fn rows_at(e: &Engine, lsn: Lsn) -> Result<Vec<(u32, u32)>> {
    let trx = e.trx_begin_at_lsn(lsn).await?;
    assert_eq!(trx.as_of_lsn(), Some(lsn));
    let r = rows(e, &trx, "PRIMARY").await;
    if let Ok(r) = &r {
        assert_eq!(rows(e, &trx, "by_v").await?.len(), r.len());
    }
    trx.commit().await?;
    r
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readable_lsns_and_errors_outside() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_keeping(dir.path()).await;
    let a = set(&e, 1, Some(10)).await;
    let b = set(&e, 1, Some(20)).await;
    let c = set(&e, 1, None).await;
    let readable = e.readable_lsns().unwrap();
    assert!(*readable.start() <= a);
    assert_eq!(*readable.end(), e.current_lsn().unwrap());
    assert_eq!(rows_at(&e, a - 1).await.unwrap(), []);
    assert_eq!(rows_at(&e, a).await.unwrap(), [(1, 10)]);
    assert_eq!(rows_at(&e, b - 1).await.unwrap(), [(1, 10)]);
    assert_eq!(rows_at(&e, b).await.unwrap(), [(1, 20)]);
    assert_eq!(rows_at(&e, c).await.unwrap(), []);
    let end = e.current_lsn().unwrap();
    for lsn in [end + 1_000_000, Lsn::MAX] {
        let r = e.trx_begin_at_lsn(lsn).await;
        assert_eq!(code(r), Some(DbErr::InvalidInput));
    }

    e.trim_history(b).await.unwrap();
    assert_eq!(*e.readable_lsns().unwrap().start(), b);
    assert_eq!(code(rows_at(&e, 0).await), Some(DbErr::MissingHistory));
    assert_eq!(code(rows_at(&e, b - 1).await), Some(DbErr::MissingHistory));
    assert_eq!(rows_at(&e, b).await.unwrap(), [(1, 20)]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    // Not after a restart.
    let e = start(dir.path(), true).await;
    assert_eq!(code(rows_at(&e, b).await), Some(DbErr::MissingHistory));
    let now = e.current_lsn().unwrap();
    assert_eq!(rows_at(&e, now).await.unwrap(), []);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Writes, locks and DDL are refused, and leave the transaction usable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_past_transaction_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_keeping(dir.path()).await;
    let lsn = set(&e, 1, Some(10)).await;
    set(&e, 1, Some(20)).await;
    let id = e.table_get_id("db/t").await.unwrap();
    let index = e.index_get_id("db/t", "by_v").await.unwrap();
    let trx = e.trx_begin_at_lsn(lsn).await.unwrap();
    let readonly = Some(DbErr::Readonly);

    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await.unwrap();
    let mut new = c.clust_read_tuple_create();
    new.write_u32(0, 2).unwrap();
    new.write_u32(1, 2).unwrap();
    assert_eq!(code(c.insert_row(&new).await), readonly);
    assert_eq!(code(c.update_row(&old, &new).await), readonly);
    assert_eq!(code(c.delete_row().await), readonly);
    assert_eq!(code(c.lock(LckMode::Is).await), readonly);
    assert_eq!(code(c.set_lock_mode(LckMode::S).await), readonly);
    assert_eq!(code(c.set_lock_mode(LckMode::X).await), readonly);
    assert_eq!(read(&mut c).await.unwrap(), (1, 10));
    assert_eq!(code(c.truncate().await), readonly);

    assert_eq!(code(trx.table_lock(id, LckMode::Ix).await), readonly);
    assert_eq!(code(trx.schema_lock_exclusive().await), readonly);
    assert_eq!(code(trx.table_drop("db/t").await), readonly);
    assert_eq!(code(trx.table_rename("db/t", "db/u").await), readonly);
    assert_eq!(code(trx.index_drop(index).await), readonly);
    assert_eq!(code(trx.start(TrxLevel::RepeatableRead).await), readonly);
    let s = TableSchema::new("db/new", TblFmt::Compact, 0).unwrap();
    assert_eq!(code(trx.table_create(&s).await), readonly);

    trx.schema_lock_shared().await.unwrap();
    trx.schema_unlock().await.unwrap();
    assert_eq!(rows(&e, &trx, "by_v").await.unwrap(), [(1, 10)]);
    trx.rollback().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor never returns the current version of a row in a past
/// transaction, nor a past one after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cursors_do_not_mix_past_and_present() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_keeping(dir.path()).await;
    for id in 1..=20 {
        set(&e, id * 10, Some(1)).await;
    }
    let lsn = e.current_lsn().unwrap();
    for id in 1..=20 {
        set(&e, id * 10, Some(2)).await;
    }
    let past = e.trx_begin_at_lsn(lsn).await.unwrap();
    let now = begin(&e).await;
    let not_found = Some(DbErr::RecordNotFound);

    // A search or move that finds nothing leaves no row to read, whatever
    // the cursor was on before.
    let t = e.open_table("db/t", Some(&past)).await.unwrap();
    for name in ["PRIMARY", "by_v"] {
        let mut c = t.open_index_using_name(name).await.unwrap();
        c.set_cluster_access();
        let mut key = match name {
            "PRIMARY" => c.clust_search_tuple_create(),
            _ => c.sec_search_tuple_create(),
        };
        for (value, mode) in [
            (15, SrchMode::Ge),
            (2, SrchMode::Ge),
            (999, SrchMode::Ge),
            (0, SrchMode::Le),
        ] {
            for exact in [MatchMode::Exact, MatchMode::ExactPrefix] {
                c.first().await.unwrap();
                assert_eq!(read(&mut c).await.unwrap(), (10, 1));
                c.set_match_mode(exact);
                key.write_u32(0, value).unwrap();
                let r = c.moveto(&key, mode).await.into_result();
                assert!(r.is_err(), "{name} {value}: {r:?}");
                assert_eq!(code(read(&mut c).await), not_found);
            }
        }
        c.last().await.unwrap();
        assert_eq!(read(&mut c).await.unwrap(), (200, 1));
        assert_eq!(code(c.next().await), Some(DbErr::EndOfIndex));
        assert_eq!(code(read(&mut c).await), not_found);
        c.first().await.unwrap();
        assert_eq!(code(c.prev().await), Some(DbErr::EndOfIndex));
        assert_eq!(code(read(&mut c).await), not_found);
    }
    drop(t);

    // From a past transaction to the present and back. The cursor has
    // read ahead by then.
    let mut c = e.open_table("db/t", Some(&past)).await.unwrap();
    for (trx, v, next, next_v) in [(&past, 1, &now, 2), (&now, 2, &past, 1)] {
        c.reset().await.unwrap();
        c.attach_trx(trx).unwrap();
        c.first().await.unwrap();
        for _ in 0..8 {
            c.next().await.unwrap();
        }
        assert_eq!(read(&mut c).await.unwrap(), (90, v));
        c.reset().await.unwrap();
        c.attach_trx(next).unwrap();
        assert!(!c.is_positioned());
        assert_eq!(code(read(&mut c).await), not_found);
        assert_eq!(code(c.next().await), not_found);
        c.first().await.unwrap();
        assert_eq!(read(&mut c).await.unwrap(), (10, next_v));
    }
    // Between ordinary transactions the position is kept, as in 1.0.6.
    c.reset().await.unwrap();
    c.attach_trx(&now).unwrap();
    c.first().await.unwrap();
    c.reset().await.unwrap();
    c.attach_trx(&now).unwrap();
    c.next().await.unwrap();
    assert_eq!(read(&mut c).await.unwrap(), (20, 2));
    drop(c);
    past.commit().await.unwrap();
    now.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

async fn ddl(e: &Engine) -> Trx {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx
}

/// A TRUNCATE after the LSN is an error, not an empty table, for cursors
/// opened before it and after it; ordinary reads go on.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_reads_of_a_truncated_table(
    #[values(true, false)] file_per_table: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set("file_per_table", CfgValue::Bool(file_per_table)).unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    e.database_create("db").await.unwrap();
    create_table(&e, "db/t").await;
    e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
    let missing = Some(DbErr::MissingHistory);
    let mut before = 0;
    for id in 1..=20 {
        before = set(&e, id, Some(1)).await;
    }
    let past = e.trx_begin_at_lsn(before).await.unwrap();
    let mut open = e.open_table("db/t", Some(&past)).await.unwrap();
    open.first().await.unwrap();
    assert_eq!(read(&mut open).await.unwrap(), (1, 1));

    e.table_truncate("db/t").await.unwrap();
    let truncated = e.current_lsn().unwrap();
    // Also the rows it has read ahead.
    assert_eq!(code(read(&mut open).await), missing);
    assert_eq!(code(open.first().await), missing);
    assert_eq!(code(read(&mut open).await), Some(DbErr::RecordNotFound));
    drop(open);
    for name in ["PRIMARY", "by_v"] {
        assert_eq!(code(rows(&e, &past, name).await), missing);
    }
    past.commit().await.unwrap();
    assert_eq!(code(rows_at(&e, before).await), missing);
    let after = set(&e, 1, Some(3)).await;
    set(&e, 1, Some(4)).await;
    assert_eq!(rows_at(&e, truncated).await.unwrap(), []);
    assert_eq!(rows_at(&e, after).await.unwrap(), [(1, 3)]);
    assert_eq!(code(rows_at(&e, before).await), missing);
    let now = begin(&e).await;
    assert_eq!(rows(&e, &now, "PRIMARY").await.unwrap(), [(1, 4)]);
    now.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Tables and indexes created, dropped or renamed after the LSN.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_reads_after_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_keeping(dir.path()).await;
    let before = set(&e, 1, Some(10)).await;
    set(&e, 1, Some(20)).await;
    let past = e.trx_begin_at_lsn(before).await.unwrap();
    let missing = Some(DbErr::MissingHistory);
    let gone = Some(DbErr::TableNotFound);

    // An index of now has no entries for the row of then.
    let trx = ddl(&e).await;
    let mut s = trx.index_schema_create("new_v", "db/t").await.unwrap();
    s.add_col("v", 0).unwrap();
    trx.index_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(code(rows(&e, &past, "new_v").await), missing);
    assert_eq!(rows(&e, &past, "by_v").await.unwrap(), [(1, 10)]);
    let created = e.trx_begin_at_lsn(e.current_lsn().unwrap()).await.unwrap();
    set(&e, 1, Some(30)).await;
    assert_eq!(rows(&e, &created, "new_v").await.unwrap(), [(1, 20)]);
    created.commit().await.unwrap();

    let mut open = {
        let t = e.open_table("db/t", Some(&past)).await.unwrap();
        t.open_index_using_name("by_v").await.unwrap()
    };
    open.set_cluster_access();
    open.first().await.unwrap();
    let index = e.index_get_id("db/t", "by_v").await.unwrap();
    let trx = ddl(&e).await;
    trx.index_drop(index).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(code(read(&mut open).await), gone);
    assert_eq!(code(open.first().await), gone);
    drop(open);
    assert_eq!(code(rows(&e, &past, "by_v").await), gone);

    let trx = ddl(&e).await;
    trx.table_rename("db/t", "db/u").await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(code(rows(&e, &past, "PRIMARY").await), gone);
    let trx = ddl(&e).await;
    trx.table_rename("db/u", "db/t").await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, &past, "PRIMARY").await.unwrap(), [(1, 10)]);

    let trx = ddl(&e).await;
    trx.table_drop("db/t").await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(code(rows(&e, &past, "PRIMARY").await), gone);
    create_table(&e, "db/t").await;
    assert_eq!(code(rows(&e, &past, "PRIMARY").await), missing);
    past.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Past scans while the table is truncated or the index dropped: all the
/// rows of then or an error.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn past_scans_race_with_ddl(
    #[values(true, false)] file_per_table: bool,
    #[values(true, false)] truncate: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set("file_per_table", CfgValue::Bool(file_per_table)).unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    e.database_create("db").await.unwrap();
    e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
    for _ in 0..8 {
        create_table(&e, "db/t").await;
        let trx = begin(&e).await;
        for id in 0..1000 {
            put(&e, &trx, id, Some(id)).await;
        }
        let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
        let mut readers = tokio::task::JoinSet::new();
        for _ in 0..3 {
            let e = e.clone();
            readers.spawn(async move {
                let past = e.trx_begin_at_lsn(lsn).await.unwrap();
                let mut n = 0;
                let err = loop {
                    match rows(&e, &past, "by_v").await {
                        Ok(r) => assert_eq!(r.len(), 1000),
                        Err(e) => break e.code(),
                    }
                    n += 1;
                };
                past.commit().await.unwrap();
                (n, err)
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let want = if truncate {
            e.table_truncate("db/t").await.unwrap();
            DbErr::MissingHistory
        } else {
            let index = e.index_get_id("db/t", "by_v").await.unwrap();
            let trx = ddl(&e).await;
            trx.index_drop(index).await.unwrap();
            trx.commit().await.unwrap();
            DbErr::TableNotFound
        };
        for (_, err) in readers.join_all().await {
            assert_eq!(err, want);
        }
        let trx = ddl(&e).await;
        trx.table_drop("db/t").await.unwrap();
        trx.commit().await.unwrap();
        // The table goes in the background if a cursor was open.
        while e.table_get_id("db/t").await.is_ok() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The index is dropped while a scan moves to the next row, before each of the
/// checks of that move in turn, and the drop may be `undone` before the check
/// after that. The move returns the error or the next row:
/// `DB_RECORD_NOT_FOUND` would look like the end of the scan.
#[rstest]
#[tokio::test]
async fn a_drop_during_a_move_is_no_end(
    #[values(true, false)] past: bool,
    #[values(true, false)] up: bool,
    #[values(true, false)] undone: bool,
) {
    let gone = Some(DbErr::TableNotFound);
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), true).await;
    e.database_create("db").await.unwrap();
    e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
    let srv = e.inner.srv().unwrap().clone();
    for nth in 1.. {
        create_table(&e, "db/t").await;
        let trx = begin(&e).await;
        for id in 0..40 {
            put(&e, &trx, id, Some(id)).await;
        }
        let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
        let id = e.index_get_id("db/t", "by_v").await.unwrap().0;
        let (table, index) = (id >> 32, id & 0xFFFF_FFFF);
        let trx = match past {
            true => e.trx_begin_at_lsn(lsn).await.unwrap(),
            false => begin(&e).await,
        };
        let mut c = {
            let t = e.open_table("db/t", Some(&trx)).await.unwrap();
            t.open_index_using_name("by_v").await.unwrap()
        };
        c.set_cluster_access();
        match up {
            true => c.first().await.unwrap(),
            false => c.last().await.unwrap(),
        }
        let step = async |c: &mut Cursor<'_>| {
            code(if up { c.next().await } else { c.prev().await })
        };
        for _ in 0..10 {
            assert_eq!(step(&mut c).await, None);
        }

        let events = Recorder::default();
        let listening = events.listen();
        let (mut n_checks, s) = (0, srv.clone());
        let _never = events.pause_at(move |_: &ReadIsChecked| {
            n_checks += 1;
            if n_checks == nth {
                // What DROP INDEX does first of all.
                s.dict.index_set_dropped(table, index).unwrap();
                let t = s.dict.table_get_on_id_in_cache(table).unwrap();
                t.shared.set_index_dropped(s.trx_sys.changes());
            } else if n_checks == nth + 1 && undone {
                let undo = |t: &mut DictTable| {
                    for i in &mut t.indexes {
                        Arc::make_mut(i).to_be_dropped = false;
                    }
                    Ok(())
                };
                s.dict.update_table(table, undo).unwrap();
            }
            false
        });
        let r = step(&mut c).await;
        drop(listening);
        if events.trace().all::<ReadIsChecked>().count() < nth {
            assert_eq!(r, None);
            assert!(nth > 2, "the move checks before and after its search");
            break;
        }
        if undone && r.is_none() {
            let id = if up { 11 } else { 28 };
            assert_eq!(read(&mut c).await.unwrap(), (id, id), "{nth}");
        } else {
            assert_eq!(r, gone, "{nth}");
        }
        if !undone {
            // Not the end either, although the cursor has no position now.
            assert_eq!(step(&mut c).await, gone, "{nth}");
        }
        drop(c);
        trx.commit().await.unwrap();
        let trx = ddl(&e).await;
        trx.table_drop("db/t").await.unwrap();
        trx.commit().await.unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
