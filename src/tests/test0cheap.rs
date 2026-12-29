//! Scenarios with a medium or low risk that need no more than a few lines,
//! with the tools of the other modules. Each test names its scenario in
//! `docs/design/simulation/`.

use std::{path::PathBuf, time::Duration};

use tokio::time::timeout;
use tracing::Level;

use super::{
    test0event::{ChangeUndone, CheckpointStarted, TrxCommitted},
    test0logged::Logged,
    test0rules::Plant,
    test0sim::Files,
    test0sim_engine::{
        Machine, Op, SHARED, begin, create_table, dml, read_all, scan,
    },
    test0steps::{finds, finds_with_errors},
};
use crate::api::{
    CfgValue, ColAttr, ColType, Config, DbErr, Engine, LckMode, ShutdownMode,
    SrchMode, TableSchema, TblFmt, Trx, TrxLevel, TrxState,
};
use crate::{
    buf::pool::{BufferPool, PoolImpl},
    fsp::fsp0fsp::{FspHeader, fsp_validate},
    fut::fut0fut::{FilePages, waiting},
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

/// Rows are inserted until the log was full several times. The margin of the
/// log writes the old pages in the background, in whole batches, and not each
/// one alone while a statement waits (#774).
#[tokio::test]
async fn the_margin_of_the_log_writes_whole_batches() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_int("buffer_pool_size", 32 << 20).unwrap();
    c.set_int("log_file_size", 1 << 20).unwrap();
    let e = Engine::startup(c, None).await.unwrap();
    let before = e.srv().unwrap().stack.pool.stats();
    create_rows(&e, 4_000, 3_000).await;
    let after = e.srv().unwrap().stack.pool.stats();
    let pages = after.pages_written - before.pages_written;
    let batches = after.dblwr_writes - before.dblwr_writes;
    println!("{pages} pages in {batches} batches");
    assert!(pages > 500 && pages / batches >= 20, "{pages} in {batches}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// *Log A16:* with the smallest log buffer, no operation writes a
/// mini-transaction that is too large for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_smallest_log_buffer_is_large_enough() {
    large_values(256 << 10).await;
}

/// *Log E11:* with a large log buffer too, a value of 3 MiB is not one large
/// group of log records, but has a group for each page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_reads_what_a_large_log_buffer_writes() {
    large_values(16 << 20).await;
}

/// Large values with this `log_buffer_size`, which recovery has to read.
async fn large_values(log_buffer_size: u64) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_int("log_buffer_size", log_buffer_size).unwrap();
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

/// *Log F1, tables D1 to D3:* the power fails at each step while a database is
/// created. The next start creates it again or refuses the files. It never
/// takes half of a database for a whole one.
#[test]
fn the_power_fails_while_a_database_is_created() {
    Machine::run(|m| {
        let (mut refused, mut used) = (0, 0);
        for n in (0..).step_by(10) {
            let m = m.with_files(&Files::new());
            m.disk.fail_after(n);
            let mut created = false;
            m.live_until(false, async |e| {
                e.unwrap();
                created = true;
            });
            let mut starts = false;
            m.live_until(false, async |e| {
                let Ok(e) = e else { return };
                starts = true;
                let tables = e.srv().unwrap().dict.tables_lru();
                for name in ["SYS_FOREIGN", "SYS_FOREIGN_COLS"] {
                    assert!(tables.iter().any(|t| t.name == name), "{n}");
                }
                make_tables(&e).await;
                insert_row(&e, 1).await;
            });
            m.live_until(false, async |e| {
                assert_eq!(e.is_ok(), starts, "{n}");
                let Ok(e) = e else { return };
                assert_eq!(ids(&e).await, [1]);
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            *(if starts { &mut used } else { &mut refused }) += 1;
            if created {
                break;
            }
        }
        assert!(refused > 0 && used > 1, "{refused} refused, {used} used");
    });
}

async fn make_tables(e: &Engine) {
    e.database_create("db").await.unwrap();
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    for (name, fmt) in SHARED {
        create_table(&trx, name, fmt).await.unwrap();
    }
    trx.commit().await.unwrap();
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
                        waiting(&mut io, |io| fsp_validate(io, 0))
                            .await
                            .unwrap();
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

/// *Log J3:* a commit is durable with each `flush_method`, except with
/// `nosync`, where it survives only the end of the process.
#[test]
fn commits_with_each_flush_method() {
    Machine::run(|m| {
        for method in ["fsync", "O_DSYNC", "O_DIRECT", "littlesync", "nosync"]
        {
            let mut m = m.new_disk();
            m.flush_method = method;
            // A write that isn't synced can survive a power failure by luck.
            for id in 1..15 {
                m.live_until(method == "nosync", async |e| {
                    let e = e.unwrap();
                    assert_eq!(
                        ids(&e).await.len(),
                        id as usize - 1,
                        "{method}"
                    );
                    insert_row(&e, id).await;
                });
            }
        }
    });
}

/// *Tables B-5 and B-9:* a table is dropped while a cursor has it open. The
/// cursor closes, and before the background task deletes the file, the engine
/// shuts down, which deletes it, or dies, and then the next start does it.
#[test]
fn a_queued_drop_and_the_end_of_the_engine() {
    Machine::run(|m| {
        for shut_down in [true, false] {
            let m = m.new_disk();
            let name = SHARED[0].0;
            m.live(async |e| {
                insert_row(&e, 1).await;
                let c = e.open_table(name, None).await.unwrap();
                let trx = begin(&e).await;
                trx.schema_lock_exclusive().await.unwrap();
                trx.table_drop(name).await.unwrap();
                trx.commit().await.unwrap();
                let srv = e.srv().unwrap().clone();
                assert!(srv.dict.has_dropped_indexes());
                drop(c);
                if shut_down {
                    e.shutdown(ShutdownMode::Normal).await.unwrap();
                }
            });
            let has_file =
                || m.disk.files().keys().any(|f| f.ends_with("t_comp.ibd"));
            assert_eq!(has_file(), !shut_down);
            m.live(async |e| {
                let r = e.open_table(name, None).await;
                assert_eq!(r.err().unwrap(), DbErr::TableNotFound);
                tokio::time::sleep(Duration::from_secs(5)).await;
                assert!(!has_file());
            });
        }
    });
}

/// *Tables H19:* the file of a table can't be opened for a while. The
/// statement fails, and later ones work, also those of the background tasks.
#[test]
fn a_file_cannot_be_opened_for_a_while() {
    Machine::run_with_errors(|m| {
        m.live(async |e| {
            insert_row(&e, 1).await;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        m.live(async |e| {
            m.disk.fail("open", "t_comp", 0, 3);
            let trx = begin(&e).await;
            let mut failed = 0;
            while insert(&e, &trx, 2).await.is_err() {
                failed += 1;
                assert!(failed < 10, "it stays unusable");
            }
            assert!(failed > 0, "nothing failed");
            trx.commit().await.unwrap();
            assert_eq!(ids(&e).await, [1, 2]);
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        m.live(async |e| assert_eq!(ids(&e).await, [1, 2]));
    });
}

/// *Log H2 and H5:* the power fails at each step of a shutdown without a log,
/// which also resets the log over the checkpoints of an earlier run. The next
/// start refuses the database, or has everything, and then the log can be used
/// again.
#[test]
fn the_power_fails_in_a_shutdown_without_a_log() {
    Machine::run(|m| {
        m.live(async |e| {
            for _ in 0..5 {
                let srv = e.srv().unwrap();
                let pool = &srv.stack.pool;
                srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
            }
            insert_row(&e, 1).await;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        let files = m.disk.files();
        let (mut refused, mut complete) = (0, 0);
        for n in 0.. {
            let m = m.with_files(&files);
            let mut without = m.clone();
            without.special.no_log = true;
            let mut shut_down = false;
            without.live(async |e| {
                insert_row(&e, 2).await;
                m.disk.fail_after(n);
                e.shutdown(ShutdownMode::Normal).await.unwrap();
                shut_down = true;
            });
            let mut starts = false;
            m.live_until(false, async |e| {
                let Ok(e) = e else { return };
                starts = true;
                assert_eq!(ids(&e).await, [1, 2], "{n}");
                insert_row(&e, 3).await;
            });
            m.live_until(false, async |e| {
                assert_eq!(e.is_ok(), starts, "{n}");
                let Ok(e) = e else { return };
                assert_eq!(ids(&e).await, [1, 2, 3], "{n}");
            });
            *(if starts { &mut complete } else { &mut refused }) += 1;
            if shut_down {
                assert!(starts);
                break;
            }
        }
        assert!(refused > 0 && complete > 1, "{refused}, {complete}");
    });
}

/// *Tables C11:* the power fails at each step of a CREATE INDEX. The table has
/// all its rows then, and the index as a whole or not at all.
#[test]
fn the_power_fails_during_a_create_index() {
    let name = SHARED[0].0;
    let build = async |e: &Engine| {
        let trx = begin(e).await;
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = trx.index_schema_create("by_v2", name).await.unwrap();
        s.add_col("v", 0).unwrap();
        trx.index_create(&s).await.unwrap();
        trx.commit().await.unwrap();
    };
    Machine::run(|m| {
        m.live(async |e| {
            let trx = begin(&e).await;
            for id in 0..300 {
                insert(&e, &trx, id).await.unwrap();
            }
            trx.commit().await.unwrap();
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        let files = m.disk.files();
        let (mut with, mut without) = (0, 0);
        for n in 0.. {
            let m = m.with_files(&files);
            let mut built = false;
            m.live(async |e| {
                m.disk.fail_after(n);
                build(&e).await;
                built = true;
            });
            m.live(async |e| {
                // Checks each index and the space.
                let found = read_all(&e, true).await;
                assert_eq!(found[name].1.len(), 300, "{n}");
                let id = e.table_get_id(name).await.unwrap().0;
                let table = e.srv().unwrap().row_table(id).unwrap();
                match table.indexes.len() {
                    2 => {
                        without += 1;
                        build(&e).await;
                    }
                    3 => with += 1,
                    i => panic!("{n}: {i} indexes"),
                }
                insert_row(&e, 1000).await;
                read_all(&e, true).await;
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            if built {
                break;
            }
        }
        assert!(with > 0 && without > 0, "{with} with, {without} without");
    });
}

/// *Log C13:* the file of one table can't be written, and there are changes
/// for it that a checkpoint needs. Then work on another table fails too, but it
/// changes nothing, and after a restart both tables have all their rows.
#[test]
fn a_table_whose_file_cannot_be_written_meets_work_on_another() {
    let (broken, other) = (SHARED[0].0, SHARED[1].0);
    let put = async |e: &Engine, table: &str, id: u32| {
        let trx = begin(e).await;
        let op = Op::Put(table.into(), id, (1, 5));
        match dml(e, &trx, &op, false).await {
            Ok(()) => trx.commit().await,
            Err(x) => trx.rollback().await.and(Err(x)),
        }
    };
    let rows = async |e: &Engine, table: &str| {
        let trx = begin(e).await;
        let rows = scan(e, &trx, table, None).await;
        assert!(scan(e, &trx, table, Some("by_v")).await == rows);
        trx.commit().await.unwrap();
        rows.into_keys().collect::<Vec<_>>()
    };
    Machine::run_with_errors(|mut m| {
        m.special.small_log = true;
        let m = m.new_disk();
        let mut there = Vec::new();
        m.live_until(true, async |e| {
            let e = e.unwrap();
            put(&e, broken, 1).await.unwrap();
            let file = broken.strip_prefix("db/").unwrap();
            m.disk.fail("write", file, 0, u64::MAX);
            let mut failed = 0;
            for id in 0..20_000 {
                match put(&e, other, id).await {
                    Ok(()) => there.push(id),
                    Err(x) => {
                        assert_eq!(x.code(), DbErr::Error);
                        failed += 1;
                    }
                }
                if failed == 5 {
                    break;
                }
            }
            assert_eq!(failed, 5, "nothing fails");
        });
        m.live(async |e| {
            assert!(rows(&e, other).await == there);
            assert_eq!(rows(&e, broken).await, [1]);
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
    });
}

/// *Log D3:* the disk is full when a table grows. The statement fails, and the
/// header of the space has the size that the engine uses, which the file has.
#[test]
fn the_header_of_a_space_on_a_full_disk() {
    Machine::run_with_errors(header_on_a_full_disk);
    finds_with_errors(
        Plant::FailedGrowthCounted,
        "space 1 has no 9 pages",
        header_on_a_full_disk,
    );
}

fn header_on_a_full_disk(m: Machine) {
    for n in [0, 1, 6, 50, 255] {
        let m = m.new_disk();
        let mut n_rows = 0;
        m.live_until(true, async |e| {
            let e = e.unwrap();
            m.disk.fill(".ibd", n);
            let trx = begin(&e).await;
            let mut id = 0;
            let r = loop {
                id += 1;
                let op = Op::Put(SHARED[0].0.into(), id, (1, 5));
                if let Err(x) = dml(&e, &trx, &op, false).await {
                    break x.code();
                }
            };
            assert_eq!(r, DbErr::OutOfFileSpace);
            let table = e.table_get_id(SHARED[0].0).await.unwrap().0;
            let srv = e.srv().unwrap().clone();
            let space = srv.row_table(table).unwrap().dict.space;
            let mut io = srv.io.mtr().await.unwrap();
            waiting(&mut io, |io| fsp_validate(io, space)).await.unwrap();
            let p = io.page(space, 0).await.unwrap();
            let size = FspHeader::new_checked(p).unwrap().size() as usize;
            io.commit().await.unwrap();
            let in_use = srv.fil.space_size_in_use(space).await;
            assert_eq!(in_use, size, "{n}");
            let files = m.disk.files();
            let file = SHARED[0].0.strip_prefix("db/").unwrap();
            let (_, file) = files
                .iter()
                .find(|(f, _)| f.to_str().unwrap().contains(file))
                .unwrap();
            assert!(file.len() >= size * UNIV_PAGE_SIZE, "{n}");
            // It can need space to undo the statement (transactions
            // T-S5). Then the next start undoes everything.
            match trx.commit().await {
                Ok(()) => n_rows = id as usize - 1,
                Err(x) => assert_eq!(x.code(), DbErr::OutOfFileSpace),
            }
            assert_eq!(ids(&e).await.len(), n_rows);
        });
        m.live(async |e| {
            let srv = e.srv().unwrap().clone();
            srv.wait_for_recovered_rollback().await.unwrap();
            assert_eq!(ids(&e).await.len(), n_rows);
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
    }
}

/// *Log I6:* the file of a table that is dropped can't be deleted. The table
/// is gone with its file at the latest after the next start, or it is whole.
#[test]
fn a_file_cannot_be_deleted() {
    let name = SHARED[0].0;
    let file = name.strip_prefix("db/").unwrap();
    Machine::run_with_errors(|m| {
        m.live(async |e| {
            insert_row(&e, 1).await;
            m.disk.fail("delete", file, 0, u64::MAX);
            let trx = begin(&e).await;
            trx.schema_lock_exclusive().await.unwrap();
            match trx.table_drop(name).await {
                Ok(()) => trx.commit().await.unwrap(),
                Err(_) => trx.rollback().await.unwrap(),
            }
            assert!(m.disk.n_errors() > 0);
            m.disk.repair();
        });
        m.live(async |e| match e.open_table(name, None).await.map(drop) {
            Ok(()) => assert_eq!(ids(&e).await, [1]),
            Err(x) => {
                assert_eq!(x, DbErr::TableNotFound);
                // The background task deletes the file after the start.
                tokio::time::sleep(Duration::from_secs(5)).await;
                let files = m.disk.files();
                let has =
                    |f: &std::path::Path| f.to_str().unwrap().contains(file);
                assert!(!files.keys().any(|f| has(f)), "the file is left");
            }
        });
    });
}

/// *Log I9:* the power fails at each step while the background drops a table
/// that was in use.
#[test]
fn the_power_fails_during_a_drop_in_the_background() {
    the_power_fails_during_a_drop(false);
}

/// *Log I9:* the same with a DROP DATABASE. Its transaction drops all tables,
/// but its undo log named only the first one for recovery.
#[test]
fn the_power_fails_during_a_drop_database() {
    the_power_fails_during_a_drop(true);
}

/// Each table is whole afterwards, or gone with its file.
fn the_power_fails_during_a_drop(database: bool) {
    Machine::run(|m| {
        m.live(async |e| {
            insert_row(&e, 1).await;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        let files = m.disk.files();
        let (mut bad, mut whole, mut gone) = (Vec::new(), 0, 0);
        for n in 0.. {
            let m = m.with_files(&files);
            let mut dropped = false;
            m.live(async |e| {
                if database {
                    m.disk.fail_after(n);
                    e.database_drop("db").await.unwrap();
                } else {
                    let name = SHARED[0].0;
                    let c = e.open_table(name, None).await.unwrap();
                    let trx = begin(&e).await;
                    trx.schema_lock_exclusive().await.unwrap();
                    trx.table_drop(name).await.unwrap();
                    trx.commit().await.unwrap();
                    drop(c);
                    m.disk.fail_after(n);
                    let srv = e.srv().unwrap().clone();
                    while srv.dict.has_dropped_indexes() {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                dropped = true;
            });
            m.live_until(false, async |e| {
                let Ok(e) = e else {
                    bad.push(format!("{n}: no start"));
                    return;
                };
                // The background task deletes the file after the start.
                tokio::time::sleep(Duration::from_secs(5)).await;
                for (k, (name, _)) in SHARED.into_iter().enumerate() {
                    let file = name.strip_prefix("db/").unwrap();
                    let has = |f: &std::path::Path| {
                        f.to_str().unwrap().contains(file)
                    };
                    let file = m.disk.files().keys().any(|f| has(f));
                    match e.open_table(name, None).await.map(drop) {
                        Ok(()) => {
                            let trx = begin(&e).await;
                            let rows = scan(&e, &trx, name, None).await;
                            trx.commit().await.unwrap();
                            if rows.len() != usize::from(k == 0) || !file {
                                bad.push(format!("{n} {name}: {rows:?}"));
                            }
                            whole += 1;
                        }
                        Err(x) if x == DbErr::TableNotFound && !file => {
                            gone += 1;
                        }
                        Err(x) => bad.push(format!("{n} {name}: {x} {file}")),
                    }
                }
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            if dropped {
                break;
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
        assert!(whole > 0 && gone > 0, "{whole} whole, {gone} gone");
    });
}

/// *Tables C8 to C10:* the power fails at each step of a transaction with a new
/// row and a TRUNCATE, which commits it. The table is empty then, or as before
/// the transaction, and can be used.
#[test]
fn the_power_fails_during_a_truncate() {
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
                let mut log = Logged::of(Level::WARN, || {
                    m.live(async |e| {
                        m.disk.fail_after(n);
                        let trx = begin(&e).await;
                        let op = Op::Put("db/x".into(), 9, (1, 0));
                        dml(&e, &trx, &op, false).await.unwrap();
                        trx.schema_lock_exclusive().await.unwrap();
                        let x =
                            e.open_table("db/x", Some(&trx)).await.unwrap();
                        x.truncate().await.unwrap();
                        trx.commit().await.unwrap();
                        truncated = true;
                    })
                });
                log += &Logged::of(Level::WARN, || {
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
                    })
                });
                // The new file waits for the name, and that is no fault.
                assert!(!log.contains("has another name"), "{n}: {log}");
                if truncated {
                    break;
                }
            }
            assert!(whole > 0 && empty > 0, "{whole} whole, {empty} empty");
        }
        assert!(bad.is_empty(), "{bad:#?}");
    });
}

/// What a transaction does without waiting while the power fails.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Short {
    Insert,
    Update,
    Delete,
}

/// *Transactions T-X1:* the power fails at each step while one transaction
/// inserts rows without waiting, and others commit and write its log and its
/// pages. Its rows are all there if it was committed, and otherwise none, with
/// each buffer pool.
#[test]
fn the_power_fails_during_inserts_without_waiting() {
    Machine::run(|m| power_failures_in_short_changes(m, Short::Insert));
}

/// The same for updates: all rows have the new value, or all the old one.
#[test]
fn the_power_fails_during_updates_without_waiting() {
    Machine::run(|m| power_failures_in_short_changes(m, Short::Update));
}

/// The same for deletes.
#[test]
fn the_power_fails_during_deletes_without_waiting() {
    Machine::run(|m| power_failures_in_short_changes(m, Short::Delete));
}

/// The row is logged without its undo record. The undo segment is made in the
/// same step and is missing, too, so nothing undoes the row after a crash.
#[test]
fn a_row_logged_without_its_undo_record_is_found() {
    finds(Plant::UndoNotLogged, "rows of an open transaction", |m| {
        power_failures_in_short_changes(m, Short::Insert)
    });
}

/// Nothing undoes the change after a crash.
#[test]
fn an_update_logged_without_its_undo_record_is_found() {
    finds(Plant::UndoNotLogged, "rows of an open transaction", |m| {
        power_failures_in_short_changes(m, Short::Update)
    });
}

#[test]
fn a_delete_logged_without_its_undo_record_is_found() {
    finds(Plant::UndoNotLogged, "rows of an open transaction", |m| {
        power_failures_in_short_changes(m, Short::Delete)
    });
}

fn power_failures_in_short_changes(mut m: Machine, what: Short) {
    const ROWS: u32 = 120;
    let old: Vec<_> = (0..ROWS).map(|id| (id, id as u8)).collect();
    let new: Vec<_> = (0..ROWS).map(|id| (id, 255 - id as u8)).collect();
    let (before, after) = match what {
        Short::Insert => (vec![], old.clone()),
        Short::Update => (old.clone(), new),
        Short::Delete => (old.clone(), vec![]),
    };
    m.live(async |e| {
        // A table with one index.
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = TableSchema::new("db/y", TblFmt::Compact, 0).unwrap();
        let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
        s.add_col("id", ColType::Int, attr, 0, 4).unwrap();
        s.add_blob_col("b").unwrap();
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
        trx.table_create(&s).await.unwrap();
        trx.commit().await.unwrap();
        let trx = begin(&e).await;
        let mut c = e.open_table("db/y", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        for &(id, v) in &before {
            let mut t = c.clust_read_tuple_create();
            t.write_u32(0, id).unwrap();
            t.col_set_value(1, Some(&[v; 300])).unwrap();
            c.insert_row(&t).await.unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
    let files = m.disk.files();
    let pools = [PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array];
    for (first, pool) in (0..).zip(pools) {
        m.special.pool = Some(pool);
        let (mut whole, mut gone, mut n_short) = (0, 0, 0);
        // Each has every third step.
        for n in (first..).step_by(3) {
            let m = m.with_files(&files);
            let (mut others, mut asked, mut committed) = (0, false, false);
            m.live(async |e| {
                m.disk.fail_after(n);
                let trx = begin(&e).await;
                let mut c = e.open_table("db/y", Some(&trx)).await.unwrap();
                c.lock(LckMode::Ix).await.unwrap();
                c.set_lock_mode(LckMode::X).await.unwrap();
                for (id, v) in old.iter().copied() {
                    let mut t = c.clust_read_tuple_create();
                    t.write_u32(0, id).unwrap();
                    t.col_set_value(1, Some(&[v; 300])).unwrap();
                    if what != Short::Insert {
                        let mut k = c.clust_search_tuple_create();
                        k.write_u32(0, id).unwrap();
                        let r = c.moveto(&k, SrchMode::Ge).await;
                        assert_eq!(r.into_result().unwrap(), 0);
                    }
                    let mut u = c.clust_read_tuple_create();
                    u.write_u32(0, id).unwrap();
                    u.col_set_value(1, Some(&[255 - v; 300])).unwrap();
                    let r = match what {
                        Short::Insert => c.try_insert_row(&t),
                        Short::Update => c.try_update_row(&t, &u),
                        Short::Delete => c.try_delete_row(),
                    };
                    if let Some(r) = &r {
                        assert!(r.is_ok());
                        n_short += 1;
                    } else {
                        let r = match what {
                            Short::Insert => c.insert_row_waiting(&t).await,
                            Short::Update => {
                                c.update_row_waiting(&t, &u).await
                            }
                            Short::Delete => c.delete_row_waiting().await,
                        };
                        r.unwrap();
                    }
                    if id % 25 == 20 {
                        // Its commit writes the log of both.
                        insert_row(&e, id).await;
                        others += 1;
                    }
                    if id % 50 == 30 {
                        let srv = e.srv().unwrap();
                        let pool = &srv.stack.pool;
                        srv.log
                            .make_checkpoint_at(pool, None, true)
                            .await
                            .unwrap();
                    }
                }
                drop(c);
                asked = true;
                trx.commit().await.unwrap();
                committed = true;
            });
            m.live_until(false, async |e| {
                let e = e.unwrap();
                let rollback = e.srv().unwrap().wait_for_recovered_rollback();
                rollback.await.expect("the rollback after the recovery");
                let trx = begin(&e).await;
                let mut c = e.open_table("db/y", Some(&trx)).await.unwrap();
                let mut found = Vec::new();
                let mut r = c.first().await;
                while r.is_ok() {
                    let mut t = c.clust_read_tuple_create();
                    c.read_row(&mut t).await.unwrap();
                    let id = t.read_u32(0).unwrap().unwrap();
                    let b = t.col_get_value(1).unwrap().unwrap();
                    assert_eq!(b, [b[0]; 300]);
                    found.push((id, b[0]));
                    r = c.next().await;
                }
                assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
                drop(c);
                trx.commit().await.unwrap();
                assert!(ids(&e).await.len() >= others, "{pool:?} {n}");
                if found == before {
                    assert!(!committed, "{pool:?} {n}");
                    gone += 1;
                } else {
                    assert!(
                        asked,
                        "{pool:?} {n}: rows of an open transaction: {found:?}"
                    );
                    assert_eq!(found, after);
                    whole += 1;
                }
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            if committed {
                break;
            }
        }
        assert!(whole > 0 && gone > 20, "{whole} whole, {gone} gone");
        assert!(n_short > 500, "{n_short}");
    }
}

/// *Transactions T-X13, tables C14:* the power fails at each step of a DROP
/// TABLE, and again in the next start, at its first commit. That is the end of
/// the rollback of the drop, or of the work that a committed drop has left. The
/// table is whole or gone.
#[test]
fn the_power_fails_after_the_start_undid_a_drop() {
    Machine::run(|m| {
        m.live(async |e| {
            let trx = begin(&e).await;
            trx.schema_lock_exclusive().await.unwrap();
            create_table(&trx, "db/x", TblFmt::Compact).await.unwrap();
            trx.commit().await.unwrap();
            put_x(&e, 1).await;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        let files = m.disk.files();
        let (mut whole, mut gone, mut undone) = (0, 0, 0);
        let mut bad = Vec::new();
        for n in 0.. {
            let m = m.with_files(&files);
            let mut dropped = false;
            m.live(async |e| {
                let trx = begin(&e).await;
                trx.schema_lock_exclusive().await.unwrap();
                m.disk.fail_after(n);
                trx.table_drop("db/x").await.unwrap();
                trx.commit().await.unwrap();
                dropped = true;
            });
            let commit = m.events.pause_at(|_: &TrxCommitted| true);
            m.cut_power_in_start(async {
                let _stopped = commit.reached().await;
                undone += 1;
            });
            m.live(async |e| {
                match e.open_table("db/x", None).await.map(|_| ()) {
                    Ok(()) => {
                        let trx = begin(&e).await;
                        let rows = scan(&e, &trx, "db/x", None).await;
                        trx.commit().await.unwrap();
                        assert_eq!(rows.len(), 1, "{n}");
                        whole += 1;
                    }
                    Err(e) if e.code() == DbErr::TableNotFound => gone += 1,
                    Err(e) => bad.push(format!("{n}: {e}")),
                }
            });
            if dropped {
                break;
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
        assert!(whole > 0 && gone > 0 && undone > 0);
    });
}

/// Drops `db/x` and another table in one transaction, and commits that or not.
async fn drop_x(e: &Engine, commit: bool) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/x").await.unwrap();
    trx.table_drop(SHARED[1].0).await.unwrap();
    match commit {
        true => trx.commit().await.unwrap(),
        false => trx.rollback().await.unwrap(),
    }
}

/// Creates `db/x` with one row.
async fn new_x(e: &Engine, own_file: bool) {
    e.cfg_set("file_per_table", CfgValue::Bool(own_file)).unwrap();
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    create_table(&trx, "db/x", TblFmt::Compact).await.unwrap();
    trx.commit().await.unwrap();
    put_x(e, 1).await;
}

/// How many rows `db/x` has, if it is there.
async fn n_rows_of_x(e: &Engine) -> Option<usize> {
    if let Err(e) = e.open_table("db/x", None).await {
        assert_eq!(e.code(), DbErr::TableNotFound);
        return None;
    }
    let trx = begin(e).await;
    let rows = scan(e, &trx, "db/x", None).await;
    trx.commit().await.unwrap();
    Some(rows.len())
}

/// *Tables C4, log I8:* the power fails at each step of a transaction with two
/// DROP TABLE, which is committed or rolled back. Both tables are whole or gone
/// then, with their files, and the names are free.
#[test]
fn the_power_fails_during_a_drop_table() {
    Machine::run(|m| {
        for (own_file, commit) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let m = m.new_disk();
            m.live(async |e| {
                new_x(&e, own_file).await;
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            let files = m.disk.files();
            let (mut whole, mut gone) = (0, 0);
            for n in 0.. {
                let m = m.with_files(&files);
                let (mut done, mut cut) = (false, true);
                m.live(async |e| {
                    m.disk.fail_after(n);
                    drop_x(&e, commit).await;
                    done = true;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    cut = false;
                });
                m.live(async |e| {
                    let found = n_rows_of_x(&e).await;
                    match found {
                        None => gone += 1,
                        Some(rows) => {
                            assert_eq!(rows, 1, "{n}");
                            assert!(!(done && commit), "{n}: it is back");
                            whole += 1;
                        }
                    }
                    assert!(commit || found.is_some(), "{n}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let ibd = |f: &&PathBuf| {
                        f.extension().is_some_and(|e| e == "ibd")
                            && f.parent().is_some_and(|d| d.ends_with("db"))
                    };
                    let n_files = m.disk.files().keys().filter(ibd).count();
                    let other = e.open_table(SHARED[1].0, None).await;
                    assert_eq!(other.is_ok(), found.is_some(), "{n}");
                    drop(other);
                    let want = match found {
                        Some(_) => 2 + usize::from(own_file),
                        None => 1,
                    };
                    assert_eq!(n_files, want, "{n}");
                    if found.is_none() {
                        new_x(&e, own_file).await;
                    }
                    put_x(&e, 2).await;
                    e.shutdown(ShutdownMode::Normal).await.unwrap();
                });
                if !cut {
                    break;
                }
            }
            assert!(whole > 0 && (gone > 0) == commit, "{whole} {gone}");
        }
    });
}

/// *Log I10:* each operation on a file fails in its turn during a TRUNCATE,
/// once or from then on. The table is whole after an error, unless that came
/// after the commit, and else it is empty, in the running engine and at the next
/// start.
#[test]
fn each_error_during_a_truncate() {
    for (op, file) in [
        ("write", "ib_logfile"),
        ("fsync", "ib_logfile"),
        ("write", "ibdata"),
        ("write", ".ibd"),
        ("fsync", ".ibd"),
        ("open", ".ibd"),
        ("set_len", ".ibd"),
        ("delete", ".ibd"),
        ("rename", ""),
        ("sync_dir", ""),
    ] {
        for times in [1, u64::MAX] {
            truncate_with_errors(op, file, times);
        }
    }
}

fn truncate_with_errors(op: &'static str, file: &'static str, times: u64) {
    Machine::run_with_errors(|m| {
        m.live(async |e| {
            new_x(&e, true).await;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        let files = m.disk.files();
        for skip in 0.. {
            let at = format!("{times} times {op} on {file} after {skip}");
            let m = m.with_files(&files);
            let (mut n_errors, mut done) = (0, false);
            m.live(async |e| {
                m.disk.fail(op, file, skip, times);
                let r = e.table_truncate("db/x").await;
                n_errors = m.disk.n_errors();
                assert!(r.is_ok() || n_errors > 0, "{at}: {r:?}");
                done = r.is_ok();
                m.disk.repair();
                // Without its log the engine has stopped.
                if file != "ib_logfile" || n_errors == 0 {
                    let want = if done { 0 } else { 1 };
                    assert_eq!(n_rows_of_x(&e).await, Some(want), "{at}");
                    put_x(&e, 2).await;
                }
            });
            m.live(async |e| {
                let n = n_rows_of_x(&e).await.unwrap();
                match file {
                    "ib_logfile" if n_errors > 0 => {
                        assert!(n == 0 || n == 1 && !done, "{at}: {n}")
                    }
                    _ => assert_eq!(n, if done { 1 } else { 2 }, "{at}"),
                }
                put_x(&e, 3).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                let temp = |f: &PathBuf| {
                    let name = f.file_name().unwrap().to_str().unwrap();
                    name.starts_with("#ddl")
                };
                assert!(!m.disk.files().keys().any(temp), "{at}");
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            if n_errors == 0 {
                break;
            }
        }
    });
}

/// *Log I8:* the pages of a dropped or truncated table have left the pool
/// without being written, its file can't be deleted, and a checkpoint passes
/// the log of these pages. After a power failure nobody uses the file, and it
/// goes.
#[test]
fn a_checkpoint_before_the_file_of_a_table_is_deleted() {
    checkpoint_before_the_deletion(true);
    checkpoint_before_the_deletion(false);
}

fn checkpoint_before_the_deletion(drops: bool) {
    let found = |n| (n > 0 || !drops).then_some(n);
    Machine::run_with_errors(|m| {
        let has_file =
            || m.disk.files().keys().any(|f| f.ends_with("db/x.ibd"));
        m.live(async |e| {
            new_x(&e, true).await;
            m.disk.fail("delete", "x.ibd", 0, 1);
            if drops {
                drop_x(&e, true).await;
            } else {
                e.table_truncate("db/x").await.unwrap();
            }
            assert_eq!(m.disk.n_errors(), 1);
            let srv = e.srv().unwrap();
            let pool = &srv.stack.pool;
            srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
            m.disk.cut_power();
        });
        assert!(has_file());
        m.live(async |e| {
            assert_eq!(n_rows_of_x(&e).await, found(0));
            if drops {
                new_x(&e, true).await;
            } else {
                put_x(&e, 1).await;
            }
            put_x(&e, 2).await;
            assert_eq!(n_rows_of_x(&e).await, Some(2));
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        m.live(async |e| assert_eq!(n_rows_of_x(&e).await, Some(2)));
        assert!(has_file());
    });
}

/// *Tables C15:* the table with the highest space id is dropped, and after a
/// power failure a new table is created. The power fails again before the
/// first checkpoint, so the log has changes of both files.
#[test]
fn a_space_id_in_the_log_is_not_used_again() {
    async fn create_x(e: &Engine) -> u32 {
        let trx = begin(e).await;
        trx.schema_lock_exclusive().await.unwrap();
        create_table(&trx, "db/x", TblFmt::Compact).await.unwrap();
        trx.commit().await.unwrap();
        e.srv().unwrap().dict.table_check_if_in_cache(b"db/x").unwrap().space
    }
    Machine::run(|m| {
        let mut old = 0;
        m.live(async |e| {
            old = create_x(&e).await;
            put_x(&e, 1).await;
            let srv = e.srv().unwrap();
            let pool = &srv.stack.pool;
            srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
            // Recovery applies this to the page that the checkpoint wrote.
            put_x(&e, 2).await;
            let trx = begin(&e).await;
            trx.schema_lock_exclusive().await.unwrap();
            trx.table_drop("db/x").await.unwrap();
            trx.commit().await.unwrap();
            // Until the file is deleted, the system tables name the id.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let files = m.disk.file_names();
            assert!(!files.iter().any(|f| f.ends_with("db/x.ibd")));
        });
        let checkpoint = m.events.pause_at(|_: &CheckpointStarted| true);
        m.live(async |e| {
            assert_eq!(create_x(&e).await, old + 1);
            put_x(&e, 3).await;
        });
        drop(checkpoint);
        m.live(async |e| {
            let trx = begin(&e).await;
            let rows = scan(&e, &trx, "db/x", None).await;
            trx.commit().await.unwrap();
            assert_eq!(rows.into_keys().collect::<Vec<_>>(), [3]);
        });
    });
}

async fn put_x(e: &Engine, id: u32) {
    let trx = begin(e).await;
    let op = Op::Put("db/x".into(), id, (1, 0));
    dml(e, &trx, &op, false).await.unwrap();
    trx.commit().await.unwrap();
}
