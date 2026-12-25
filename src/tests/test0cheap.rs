//! Scenarios with a medium or low risk that need no more than a few lines,
//! with the tools of the other modules. Each test names its scenario in
//! `docs/design/simulation/`.

use std::time::Duration;

use tokio::time::timeout;

use super::{
    test0event::{ChangeUndone, TrxCommitted},
    test0sim_engine::{Machine, Op, SHARED, begin, create_table, dml, scan},
};
use crate::api::{
    CfgValue, ColAttr, ColType, Config, DbErr, Engine, LckMode, ShutdownMode,
    TableSchema, TblFmt, Trx, TrxLevel, TrxState,
};
use crate::{
    buf::pool::BufferPool,
    fsp::fsp0fsp::{FspHeader, fsp_validate},
    fut::fut0fut::FilePages,
    innodb::innodb0types::UNIV_PAGE_SIZE,
};

fn put(id: u32, v: u64) -> Op {
    Op::Put(SHARED[0].0.into(), id, (v, 0))
}

async fn insert(e: &Engine, trx: &Trx, id: u32) -> Result<(), DbErr> {
    dml(e, trx, &put(id, 1), false).await.map_err(|e| e.code())
}

async fn update(e: &Engine, trx: &Trx, id: u32) -> Result<(), DbErr> {
    dml(e, trx, &put(id, 2), true).await.map_err(|e| e.code())
}

/// The ids of the rows, by both indexes.
async fn ids(e: &Engine) -> Vec<u32> {
    let trx = begin(e).await;
    let rows = scan(e, &trx, SHARED[0].0, None).await;
    assert!(scan(e, &trx, SHARED[0].0, Some("by_v")).await == rows);
    trx.commit().await.unwrap();
    rows.into_keys().collect()
}

/// *Transactions T-S9:* the victim of a deadlock has no savepoint any more,
/// also not when it starts again, and can be ended once more.
#[test]
fn a_deadlock_victim_has_no_savepoint() {
    Machine::run(|m| {
        for commit in [true, false] {
            let m = m.new_disk();
            m.live(async |e| {
                let (one, two) = (begin(&e).await, begin(&e).await);
                for (trx, id) in [(&one, 1), (&two, 2)] {
                    insert(&e, trx, id + 10).await.unwrap();
                    trx.savepoint_take(b"s").await.unwrap();
                    insert(&e, trx, id).await.unwrap();
                }
                let (a, b) =
                    tokio::join!(insert(&e, &one, 2), insert(&e, &two, 1));
                assert_eq!(a.and(b), Err(DbErr::Deadlock));
                let (victim, other, left) = match a {
                    Err(_) => (one, two, [1, 2, 12]),
                    Ok(()) => (two, one, [1, 2, 11]),
                };
                assert_eq!(victim.state(), TrxState::NotStarted);
                let r = victim.savepoint_rollback(Some(b"s")).await;
                assert_eq!(r.unwrap_err(), DbErr::Error);
                let r = victim.savepoint_take(b"s").await;
                assert_eq!(r.unwrap_err(), DbErr::Error);
                victim.start(TrxLevel::RepeatableRead).await.unwrap();
                let r = victim.savepoint_rollback(Some(b"s")).await;
                assert_eq!(r.unwrap_err(), DbErr::NoSavepoint);
                victim.rollback().await.unwrap();
                other.commit().await.unwrap();
                // The next one gets the same treatment, but is not started
                // again.
                let (one, two) = (begin(&e).await, begin(&e).await);
                insert(&e, &one, 21).await.unwrap();
                insert(&e, &two, 22).await.unwrap();
                let (a, b) =
                    tokio::join!(insert(&e, &one, 22), insert(&e, &two, 21));
                assert_eq!(a.and(b), Err(DbErr::Deadlock));
                let (victim, other) = match a {
                    Err(_) => (one, two),
                    Ok(()) => (two, one),
                };
                match commit {
                    true => victim.commit().await.unwrap(),
                    false => victim.rollback().await.unwrap(),
                }
                other.rollback().await.unwrap();
                assert_eq!(ids(&e).await, left);
            });
        }
    });
}

/// *Transactions T-C15:* the handle of a transaction is dropped, and while its
/// rollback runs in the background, the next transaction changes the same row.
#[test]
fn the_rollback_of_a_dropped_handle_meets_the_next_change() {
    Machine::run(|m| {
        m.live(async |e| {
            let trx = begin(&e).await;
            insert(&e, &trx, 1).await.unwrap();
            trx.commit().await.unwrap();
            let before = scan(&e, &begin(&e).await, SHARED[0].0, None).await;

            let trx = begin(&e).await;
            update(&e, &trx, 1).await.unwrap();
            insert(&e, &trx, 2).await.unwrap();
            // The undo of the insert comes first.
            let first = m.events.pause_at(|c: &ChangeUndone| !c.recovered);
            drop(trx);
            let stopped = first.reached().await;
            let next = begin(&e).await;
            let seen = scan(&e, &next, SHARED[0].0, None).await;
            assert!(seen == before, "it sees half of the rollback");
            let mut change = Box::pin(update(&e, &next, 1));
            let early = timeout(Duration::from_secs(1), &mut change).await;
            assert!(early.is_err(), "it doesn't wait: {early:?}");
            drop(stopped);
            change.await.unwrap();
            next.rollback().await.unwrap();
            let after = scan(&e, &begin(&e).await, SHARED[0].0, None).await;
            assert!(after == before);
            assert_eq!(ids(&e).await, [1]);
        });
    });
}

/// *Log A11:* `flush_log_at_trx_commit` is changed to 1 while the engine runs.
/// The first commit after that is durable when it returns, with all before it.
#[test]
fn a_commit_is_durable_once_the_setting_says_so() {
    Machine::run(|m| {
        for before in [0, 2] {
            let m = m.new_disk();
            m.live(async |e| {
                let set = |n| {
                    let n = CfgValue::Ulong(n);
                    e.cfg_set("flush_log_at_trx_commit", n).unwrap();
                };
                set(before);
                for id in [1, 2] {
                    let trx = begin(&e).await;
                    insert(&e, &trx, id).await.unwrap();
                    trx.commit().await.unwrap();
                }
                let log = e.srv().unwrap().log.clone();
                let lsn = e.current_lsn().unwrap();
                assert!(log.flushed_to_disk_lsn() < lsn, "flushed already");
                set(1);
                let trx = begin(&e).await;
                insert(&e, &trx, 3).await.unwrap();
                trx.commit().await.unwrap();
                // The power fails.
            });
            m.live(async |e| assert_eq!(ids(&e).await, [1, 2, 3]));
        }
    });
}

/// *Transactions T-C5:* a transaction has given its locks away, but its log is
/// not written yet. Another one reads its row and changes it. If the commit of
/// the second is confirmed, a power failure takes neither of them away.
#[test]
fn a_commit_depends_on_one_that_is_not_durable() {
    Machine::run(|m| {
        let mut changed = Default::default();
        m.live(async |e| {
            let set = |n| {
                let n = CfgValue::Ulong(n);
                e.cfg_set("flush_log_at_trx_commit", n).unwrap();
            };
            set(0);
            let trx = begin(&e).await;
            insert(&e, &trx, 1).await.unwrap();
            let first = m.events.pause_at(|_: &TrxCommitted| true);
            let e2 = e.clone();
            let commit = tokio::spawn(async move {
                trx.commit().await.unwrap();
                drop(e2);
            });
            let stopped = first.reached().await;
            let log = e.srv().unwrap().log.clone();
            let lsn = e.current_lsn().unwrap();
            assert!(log.flushed_to_disk_lsn() < lsn, "flushed already");
            set(1);
            let trx = begin(&e).await;
            update(&e, &trx, 1).await.unwrap();
            changed = scan(&e, &trx, SHARED[0].0, None).await;
            trx.commit().await.unwrap();
            commit.abort();
            drop(stopped);
        });
        m.live(async |e| {
            assert_eq!(ids(&e).await, [1]);
            let found = scan(&e, &begin(&e).await, SHARED[0].0, None).await;
            assert!(found == changed, "the second commit is lost");
        });
    });
}

fn config_in(dir: &std::path::Path) -> Config {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_bool_on("file_per_table").unwrap();
    c.set_int("buffer_pool_size", 5 << 20).unwrap();
    c
}

/// Creates `db/t` with `n` rows: a number, and `len` bytes.
async fn create_rows(e: &Engine, n: u32, len: usize) {
    e.database_create("db").await.unwrap();
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
    s.add_col("id", ColType::Int, attr, 0, 4).unwrap();
    s.add_blob_col("b").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = begin(e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut t = c.clust_read_tuple_create();
    for id in 0..n {
        t.write_u32(0, id).unwrap();
        t.col_set_value(1, Some(&value(id, len))).unwrap();
        c.insert_row(&t).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}

fn value(id: u32, len: usize) -> Vec<u8> {
    let mut v = id.reverse_bits().to_be_bytes().to_vec();
    v.resize(len, id as u8);
    v
}

/// Checks the rows that [`create_rows`] has made; `index` has `b` first.
async fn check_rows(e: &Engine, index: Option<&str>, n: u32, len: usize) {
    let trx = begin(e).await;
    let table = e.open_table("db/t", Some(&trx)).await.unwrap();
    let index = index.unwrap_or("PRIMARY");
    let mut c = table.open_index_using_name(index).await.unwrap();
    c.set_cluster_access();
    let mut t = table.clust_read_tuple_create();
    let mut found = 0;
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut t).await.unwrap();
        let id = t.read_u32(0).unwrap().unwrap();
        assert_eq!(t.col_get_value(1).unwrap(), Some(&value(id, len)[..]));
        found += 1;
        t.clear();
        r = c.next().await;
    }
    assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
    assert_eq!(found, n, "{index}");
    drop((c, table));
    trx.commit().await.unwrap();
}

/// *Log A16:* with the smallest log buffer, no operation writes a
/// mini-transaction that is too large for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_smallest_log_buffer_is_large_enough() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_int("log_buffer_size", 256 << 10).unwrap();
    let e = Engine::startup(c.clone(), None).await.unwrap();
    let len = 3 << 20;
    create_rows(&e, 3, len).await;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = Engine::startup(c.clone(), None).await.unwrap();
    check_rows(&e, None, 3, len).await;
    let trx = begin(&e).await;
    let mut c2 = e.open_table("db/t", Some(&trx)).await.unwrap();
    c2.lock(LckMode::Ix).await.unwrap();
    c2.set_lock_mode(LckMode::X).await.unwrap();
    c2.first().await.unwrap();
    c2.delete_row().await.unwrap();
    drop(c2);
    trx.commit().await.unwrap();
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/t").await.unwrap();
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// *Tables H30:* an index is built on a table that is larger than the pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_on_a_table_that_is_larger_than_the_pool() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    let (n, len) = (3000, 4000);
    create_rows(&e, n, len).await;
    let pages = e.srv().unwrap().stack.pool.stats().pages_total;
    let file = std::fs::metadata(dir.path().join("db/t.ibd")).unwrap();
    assert!(file.len() > 2 * (pages * UNIV_PAGE_SIZE) as u64);
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = trx.index_schema_create("by_b", "db/t").await.unwrap();
    s.add_col("b", 700).unwrap();
    trx.index_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    check_rows(&e, None, n, len).await;
    check_rows(&e, Some("by_b"), n, len).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// *Tables D21:* `pre_rollback_hook` panics. The start fails, and the next one
/// can use the files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_the_hook_ends_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    let e = Engine::startup(c.clone(), None).await.unwrap();
    create_rows(&e, 10, 10).await;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let hook: Option<fn()> = Some(|| panic!("the hook"));
    c.set_callback("pre_rollback_hook", hook).unwrap();
    let start = tokio::spawn(Engine::startup(c.clone(), None));
    let r = timeout(Duration::from_secs(20), start).await.expect("it hangs");
    assert!(!matches!(r, Ok(Ok(_))));
    drop(r);
    c.set_callback("pre_rollback_hook", None).unwrap();
    let mut n = 0;
    let e = loop {
        match Engine::startup(c.clone(), None).await {
            Ok(e) => break e,
            Err(e) if n == 100 => panic!("{e}"),
            Err(_) => n += 1,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    check_rows(&e, None, 10, 10).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// *Transactions T-S12:* two statements of one transaction run at the same
/// time, and one of them fails. The other one is not undone.
#[test]
fn a_failed_statement_and_another_of_the_same_transaction() {
    Machine::run(|m| {
        m.live(async |e| {
            let other = begin(&e).await;
            insert(&e, &other, 1).await.unwrap();
            let trx = begin(&e).await;
            let second = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                insert(&e, &trx, 2).await.unwrap();
            };
            // The second one waits for the first, so it can't do this.
            let end = async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                other.commit().await.unwrap();
            };
            let (first, (), ()) =
                tokio::join!(insert(&e, &trx, 1), second, end);
            assert_eq!(first, Err(DbErr::DuplicateKey));
            trx.commit().await.unwrap();
            assert_eq!(ids(&e).await, [1, 2]);
        });
    });
}

async fn insert_row(e: &Engine, id: u32) {
    let trx = begin(e).await;
    insert(e, &trx, id).await.unwrap();
    trx.commit().await.unwrap();
}

/// *Log F5, tables D4:* the power fails during a start that adds a data
/// file to the system tablespace. A later start has the file once, and
/// can use its space.
#[test]
fn the_power_fails_while_a_data_file_is_added() {
    Machine::run(|m| {
        for shut_down in [true, false] {
            let mut m = m.new_disk();
            m.live_and_kill(async |e| {
                insert_row(&e, 1).await;
                if shut_down {
                    e.shutdown(ShutdownMode::Normal).await.unwrap();
                }
            });
            let files = m.disk.files();
            m.special.two_files = true;
            // The file is made in the first steps.
            for n in (0..40).chain((40..).step_by(20)) {
                let m = m.with_files(&files);
                m.disk.fail_after(n);
                let mut added = false;
                m.live_until(false, async |e| {
                    e.unwrap();
                    added = true;
                });
                for id in [2, 3] {
                    m.live_until(false, async |e| {
                        let e = e.unwrap();
                        let expected: Vec<_> = (1..id).collect();
                        assert_eq!(ids(&e).await, expected, "{n}");
                        insert_row(&e, id).await;
                        let srv = e.srv().unwrap().clone();
                        let mut io = srv.io.mtr().await.unwrap();
                        fsp_validate(&mut io, 0).await.unwrap();
                        let p = io.page(0, 0).await.unwrap();
                        let size = FspHeader::new_checked(p).unwrap().size();
                        io.commit().await.unwrap();
                        assert_eq!(
                            size,
                            11 << 6,
                            "{n}: the new file isn't used"
                        );
                        e.shutdown(ShutdownMode::Normal).await.unwrap();
                    });
                }
                if added {
                    break;
                }
            }
        }
    });
}

/// *Tables C8 to C10:* the power fails at each step of a TRUNCATE. The table
/// is whole or empty then, and can be used.
#[test]
#[ignore = "known bug, #366: a TRUNCATE is not crash safe"]
fn bug_the_power_fails_during_a_truncate() {
    Machine::run(|m| {
        let mut bad = Vec::new();
        for own_file in [true, false] {
            let m = m.new_disk();
            m.live(async |e| {
                e.cfg_set("file_per_table", CfgValue::Bool(own_file)).unwrap();
                let trx = begin(&e).await;
                trx.schema_lock_exclusive().await.unwrap();
                create_table(&trx, "db/x", TblFmt::Compact).await.unwrap();
                trx.commit().await.unwrap();
                put_x(&e, 1).await;
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            let files = m.disk.files();
            let (mut whole, mut empty) = (0, 0);
            for n in 0.. {
                let m = m.with_files(&files);
                let mut truncated = false;
                m.live(async |e| {
                    m.disk.fail_after(n);
                    e.table_truncate("db/x").await.unwrap();
                    truncated = true;
                });
                m.live_until(false, async |e| {
                    let Ok(e) = e else {
                        bad.push(format!("{own_file} {n}: no start"));
                        return;
                    };
                    if let Err(e) = e.open_table("db/x", None).await {
                        bad.push(format!("{own_file} {n}: {e}"));
                        return;
                    }
                    let trx = begin(&e).await;
                    let rows = scan(&e, &trx, "db/x", None).await;
                    trx.commit().await.unwrap();
                    match rows.len() {
                        0 => empty += 1,
                        1 => whole += 1,
                        _ => bad.push(format!("{own_file} {n}: {rows:?}")),
                    }
                    put_x(&e, 2).await;
                    e.shutdown(ShutdownMode::Normal).await.unwrap();
                });
                if truncated {
                    break;
                }
            }
            assert!(whole > 0 && empty > 0, "{whole} whole, {empty} empty");
        }
        assert!(bad.is_empty(), "{bad:#?}");
    });
}

async fn put_x(e: &Engine, id: u32) {
    let trx = begin(e).await;
    let op = Op::Put("db/x".into(), id, (1, 0));
    dml(e, &trx, &op, false).await.unwrap();
    trx.commit().await.unwrap();
}
