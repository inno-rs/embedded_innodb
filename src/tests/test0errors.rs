//! I/O errors on the simulated machine, one at a time: each read, write or
//! fsync of a piece of work fails in its turn.
//!
//! An operation of the engine may fail then. But nothing that was confirmed
//! is lost, nothing hangs, and after a restart the database holds the
//! confirmed transactions, and perhaps some of the others as a whole.
//! [`super::test0sim_engine`] checks the same with random errors.

use std::{collections::BTreeSet, time::Duration};

use super::{
    test0event::{DiskWrite, PageWritten},
    test0sim::DBLWR_PAGES,
    test0sim_engine::{
        Found, Machine, Op, SHARED, begin, create_table, dml, read_tables,
    },
};
use crate::{
    api::{Engine, Error, ShutdownMode, Trx},
    innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE},
};

/// Inserts row `id` into both shared tables.
async fn insert(e: &Engine, id: u32) -> Result<Trx, Error> {
    let trx = begin(e).await;
    for (table, _) in SHARED {
        let row = (u64::from(id), u64::from(id));
        let op = Op::Put(table.into(), id, row);
        if let Err(x) = dml(e, &trx, &op, false).await {
            trx.rollback().await?;
            return Err(x);
        }
    }
    Ok(trx)
}

async fn checkpoint(e: &Engine) -> Result<(), DbErr> {
    let srv = e.srv().unwrap();
    srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await
}

/// The rows that must be there, and those that may be.
#[derive(Default)]
struct Rows {
    confirmed: BTreeSet<u32>,
    others: BTreeSet<u32>,
}

impl Rows {
    async fn insert(&mut self, e: &Engine, id: u32) -> Result<(), Error> {
        self.others.insert(id);
        insert(e, id).await?.commit().await?;
        self.others.remove(&id);
        self.confirmed.insert(id);
        Ok(())
    }

    /// Checks the shared tables. What is there now has to stay.
    async fn check(&mut self, e: &Engine) {
        let srv = e.srv().unwrap();
        srv.wait_for_recovered_rollback().await.unwrap();
        let mut found = Found::new();
        let names = SHARED.map(|(name, _)| name.to_owned());
        read_tables(e, names.into(), true, &mut found).await;
        for (name, (_, rows)) in found {
            let mut rows: BTreeSet<u32> = rows.into_keys().collect();
            let lost: Vec<_> = self.confirmed.difference(&rows).collect();
            assert!(lost.is_empty(), "{name}: rows {lost:?} are lost");
            rows.retain(|id| !self.confirmed.contains(id));
            assert!(rows.is_subset(&self.others), "{name}: {rows:?}");
            // The same in the next table: a transaction is whole.
            self.confirmed.extend(&rows);
            self.others.clear();
        }
    }
}

/// After errors, only the process ends. The next one reads what is in the
/// page cache, also if it never reached the disk, and works with it. Then
/// the power fails.
fn check_after(m: &Machine, rows: &mut Rows, id: u32) {
    m.live_until(false, async |e| {
        let e = e.unwrap();
        rows.check(&e).await;
        rows.insert(&e, id).await.unwrap();
        // From now on the log before is not used any more.
        checkpoint(&e).await.unwrap();
    });
    m.live_until(false, async |e| {
        let e = e.unwrap();
        rows.check(&e).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// Lets each `op` on `file` fail that a few transactions and checkpoints do,
/// in its turn: once, and from then on always. Then the engine shuts down, or
/// it dies.
fn fail_each(op: &'static str, file: &'static str) {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        let mut id = 0;
        // After these errors the engine writes no checkpoint any more.
        let is_final = op == "fsync" || file == "ib_logfile";
        for times in [1, u64::MAX] {
            for skip in 0.. {
                let mut n_errors = 0;
                m.live_until(skip % 3 > 0, async |e| {
                    let e = e.unwrap();
                    m.disk.fail(op, file, skip, times);
                    let mut failed = false;
                    for _ in 0..3 {
                        id += 1;
                        let r = rows.insert(&e, id).await;
                        // The log never works again. Without the data files
                        // only those transactions fail that need them.
                        assert!(!failed || r.is_err() || file != "ib_logfile");
                        failed |= r.is_err();
                        let r = checkpoint(&e).await;
                        let stopped = is_final && m.disk.n_errors() > 0;
                        assert!(!stopped || r.is_err());
                    }
                    if skip % 2 == 0 {
                        let r = e.shutdown(ShutdownMode::Normal).await;
                        let stopped = is_final && m.disk.n_errors() > 0;
                        assert!(!stopped || r.is_err());
                    }
                    n_errors = m.disk.n_errors();
                });
                id += 1;
                check_after(&m, &mut rows, id);
                if n_errors == 0 {
                    println!("{skip} times {op} on {file}");
                    break;
                }
            }
        }
    });
}

#[test]
fn each_write_of_the_log_fails() {
    fail_each("write", "ib_logfile");
}

#[test]
fn each_fsync_of_the_log_fails() {
    fail_each("fsync", "ib_logfile");
}

#[test]
fn each_write_of_the_system_tablespace_fails() {
    fail_each("write", "ibdata");
}

#[test]
fn each_fsync_of_the_system_tablespace_fails() {
    fail_each("fsync", "ibdata");
}

#[test]
fn each_write_of_a_table_fails() {
    fail_each("write", ".ibd");
}

#[test]
fn each_fsync_of_a_table_fails() {
    fail_each("fsync", ".ibd");
}

/// Each fsync of a directory fails in its turn, during DDL and at a start.
/// The statement returns an error and is undone, except for DROP: its file is
/// gone already. Then the power fails, and exactly the confirmed tables are
/// there.
#[test]
fn each_fsync_of_a_directory_fails() {
    Machine::run_with_errors(|m| {
        let mut tables = BTreeSet::new();
        let mut errors = 0;
        for skip in 0.. {
            let mut n_errors = 0;
            m.live_until(false, async |e| {
                let e = e.unwrap();
                m.disk.fail("sync_dir", "", skip, 1);
                e.database_create(&format!("n{skip}")).await.ok();
                let [a, b, c] =
                    ["a", "b", "c"].map(|t| format!("n{skip}/{t}"));
                for (from, to) in [
                    (None, Some(&a)),
                    (Some(&a), Some(&b)),
                    (None, Some(&c)),
                    (Some(&c), None),
                ] {
                    if from.is_some_and(|t| !tables.contains(t)) {
                        continue;
                    }
                    let trx = begin(&e).await;
                    trx.schema_lock_exclusive().await.unwrap();
                    let r = match (from, to) {
                        (None, Some(new)) => {
                            create_table(&trx, new, SHARED[0].1).await
                        }
                        (Some(old), Some(new)) => {
                            trx.table_rename(old, new).await
                        }
                        (Some(old), None) => trx.table_drop(old).await,
                        (None, None) => unreachable!(),
                    };
                    if r.is_err() {
                        errors += 1;
                        trx.rollback().await.unwrap();
                        continue;
                    }
                    trx.commit().await.unwrap();
                    tables.extend(to.cloned());
                    from.map(|t| tables.remove(t));
                }
                n_errors = m.disk.n_errors();
            });
            m.live_until(false, async |e| {
                let e = e.unwrap();
                for t in ["a", "b", "c"].map(|t| format!("n{skip}/{t}")) {
                    let there = e.open_table(&t, None).await.is_ok();
                    assert_eq!(there, tables.contains(&t), "{skip}: {t}");
                }
            });
            if n_errors == 0 {
                break;
            }
        }
        assert!(errors >= 3, "{errors}");
        for skip in 0.. {
            m.disk.fail("sync_dir", "", skip, 1);
            let mut started = false;
            m.live_until(false, async |e| {
                started = e.is_ok();
                assert_eq!(started, m.disk.n_errors() == 0);
            });
            if started {
                assert!(skip > 2, "{skip}");
                break;
            }
        }
        m.live_until(false, async |e| {
            let e = e.unwrap();
            for t in &tables {
                e.open_table(t, None).await.unwrap();
            }
        });
    });
}

/// A checkpoint has written a page, and then another fsync of that file
/// fails. The checkpoint's own fsync succeeds, but the page is lost.
#[test]
fn another_fsync_gets_the_error_of_a_page() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        m.live_until(false, async |e| {
            let e = e.unwrap();
            rows.insert(&e, 1).await.unwrap();
            let srv = e.srv().unwrap().clone();
            let id = e.table_get_id(SHARED[0].0).await.unwrap();
            let table = srv.adapters.row_env().table(id.0).unwrap();
            let space = table.dict.space;
            let written = m
                .events
                .pause_at(move |w: &PageWritten| w.page.space_id == space);
            let c = tokio::spawn(async move { checkpoint(&e).await });
            let stopped = written.reached().await;
            m.disk.fail("fsync", "t_comp", 0, 1);
            srv.fil.flush(space).await.unwrap_err();
            drop(stopped);
            let _ = c.await.unwrap();
        });
        check_after(&m, &mut rows, 2);
    });
}

/// A commit has written its log, and then the fsync of a checkpoint in the
/// same file fails. The commit's own fsync succeeds, but the log is lost.
#[test]
fn a_checkpoint_gets_the_error_of_the_log() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        m.live_until(false, async |e| {
            let e = e.unwrap();
            let log = e.srv().unwrap().log.clone();
            rows.others.insert(1);
            let trx = insert(&e, 1).await.unwrap();
            let written = m.events.pause_at(|w: &DiskWrite| {
                w.file.ends_with("ib_logfile0") && w.offset >= 2048
            });
            let last = log.last_checkpoint_lsn();
            let disk = m.disk.clone();
            let c = tokio::spawn(async move {
                let _stopped = written.reached().await;
                disk.fail("fsync", "ib_logfile0", 0, 1);
                // It can also wait until the log is written.
                let c = log.checkpoint(Some(last), true);
                let _ = tokio::time::timeout(Duration::from_secs(1), c).await;
            });
            if trx.commit().await.is_ok() {
                rows.confirmed.insert(1);
            }
            c.await.unwrap();
            assert!(m.disk.n_errors() > 0);
        });
        check_after(&m, &mut rows, 2);
    });
}

/// An fsync of pages fails, the process ends, and then the power fails while
/// recovery writes to the doublewrite buffer. Until then the disk can have
/// had the only good copies there, although the pages in the page cache
/// looked fine.
#[test]
fn the_power_fails_in_the_recovery_after_a_failed_fsync() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        for id in 1..=20 {
            m.live_until(true, async |e| {
                let e = e.unwrap();
                rows.check(&e).await;
                rows.insert(&e, id).await.unwrap();
                m.disk.fail("fsync", ".ibd", 0, 1);
                checkpoint(&e).await.unwrap_err();
            });
            let mut n = 0;
            let copied = m.events.pause_at(move |w: &DiskWrite| {
                let page = w.offset / UNIV_PAGE_SIZE as u64;
                n += u32::from(
                    w.file.ends_with("ibdata1") && DBLWR_PAGES.contains(&page),
                );
                n == id
            });
            m.cut_power_in_start(copied.reached());
        }
        m.live_until(false, async |e| rows.check(&e.unwrap()).await);
    });
}

/// The same without a doublewrite buffer, from which recovery would write
/// the pages again anyway.
#[test]
fn recovery_writes_pages_that_only_the_page_cache_has() {
    Machine::run_with_errors(|mut m| {
        m.doublewrite = false;
        let m = m.new_disk();
        let mut rows = Rows::default();
        m.live_until(true, async |e| {
            let e = e.unwrap();
            rows.insert(&e, 1).await.unwrap();
            m.disk.fail("fsync", ".ibd", 0, 1);
            checkpoint(&e).await.unwrap_err();
        });
        m.live_until(false, async |e| {
            let e = e.unwrap();
            // (Without a change to the same pages.)
            rows.check(&e).await;
            checkpoint(&e).await.unwrap();
        });
        m.live_until(false, async |e| rows.check(&e.unwrap()).await);
    });
}
