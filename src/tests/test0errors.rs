//! I/O errors on the simulated machine, one at a time: each read, write or
//! fsync of a piece of work fails in its turn.
//!
//! An operation of the engine may fail then. But nothing that was confirmed
//! is lost, nothing hangs, and after a restart the database holds the
//! confirmed transactions, and perhaps some of the others as a whole.
//! [`super::test0sim_engine`] checks the same with random errors.

use std::{
    any::Any,
    collections::BTreeSet,
    future::poll_fn,
    io::Write,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use rstest::rstest;
use tokio::time::timeout;

use super::{
    test0event::{
        DiskWrite, EngineTaskRuns, FileSynced, LogRecovered, PageWritten,
    },
    test0rules::{self, Plant},
    test0sim::{DBLWR_PAGES, name_is},
    test0sim_engine::{
        Found, HOME, Machine, Op, SHARED, begin, create_table, dml,
        read_tables, scan,
    },
};
use crate::{
    api::{self, Engine, Error, LckMode, ShutdownMode, Trx},
    buf::pool::api::{BufferPool, GetMode, LatchMode},
    innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE},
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

/// How often something was written to a data file.
fn n_data_writes(m: &Machine) -> usize {
    let trace = m.events.trace();
    let is_log = |w: &&DiskWrite| name_is(&w.file, "ib_logfile");
    trace.all::<DiskWrite>().filter(|w| !is_log(w)).count()
}

/// Lets each `op` on `file` fail that a few transactions and checkpoints do,
/// in its turn: once, and from then on always. Then the engine shuts down, or
/// it dies.
fn fail_each(op: &'static str, file: &'static str) {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        let mut id = 0;
        for times in [1, u64::MAX] {
            for skip in 0.. {
                let mut n_errors = 0;
                m.live_until(skip % 3 > 0, async |e| {
                    let e = e.unwrap();
                    m.disk.fail(op, file, skip, times);
                    let mut failed = false;
                    // From then on.
                    let mut n_writes = None;
                    for _ in 0..3 {
                        id += 1;
                        let r = rows.insert(&e, id).await;
                        // The log never works again. Without the data files
                        // only those transactions fail that need them.
                        assert!(!failed || r.is_err() || file != "ib_logfile");
                        failed |= r.is_err();
                        let r = checkpoint(&e).await;
                        if m.disk.n_errors() > 0 {
                            r.unwrap_err();
                            // Something may have been written meanwhile.
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            let n = n_data_writes(&m);
                            assert_eq!(*n_writes.get_or_insert(n), n);
                        }
                    }
                    if skip % 2 == 0 {
                        let r = e.shutdown(ShutdownMode::Normal).await;
                        assert!(m.disk.n_errors() == 0 || r.is_err());
                    }
                    n_errors = m.disk.n_errors();
                    assert!(n_writes.is_none_or(|n| n == n_data_writes(&m)));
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

/// No page of a data file can be written any more, while transactions go on
/// until the log or the pool is full (tables H7). Then they get an error, in a
/// time with a limit, and so do all later ones and the shutdown. The next start
/// finds what was confirmed.
#[rstest]
fn no_data_page_can_be_written(#[values("", ".ibd")] file: &str) {
    let limit = Duration::from_secs(60);
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        m.live_until(true, async |e| {
            let e = e.unwrap();
            rows.insert(&e, 0).await.unwrap();
            checkpoint(&e).await.unwrap();
            for f in ["ibdata", ".ibd"] {
                if f.contains(file) {
                    m.disk.fail("write", f, 0, u64::MAX);
                }
            }
            let mut n = 0;
            for id in 1.. {
                let r = timeout(limit, rows.insert(&e, id)).await;
                if r.expect("it takes too long").is_err() {
                    n = id;
                    break;
                }
            }
            println!("{n} transactions, {} errors", m.disk.n_errors());
            assert!(m.disk.n_errors() > 0);
            for id in n + 1..n + 5 {
                let r = timeout(limit, rows.insert(&e, id)).await;
                r.expect("it takes too long").unwrap_err();
            }
            let end = timeout(limit, e.shutdown(ShutdownMode::Normal)).await;
            end.expect("the shutdown takes too long").unwrap_err();
        });
        check_after(&m, &mut rows, 1_000_000);
    });
}

/// Each fsync of a directory fails in its turn, during DDL and at a start.
/// The statement returns an error and is undone, or it is after the commit,
/// and the file follows later. Then the power fails, and exactly the confirmed
/// tables are there.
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
        // Both CREATEs. A file is renamed after the commit, and that may fail.
        assert!(errors >= 2, "{errors}");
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

/// A directory can't be read at a start, the first time or later. Then the
/// engine doesn't know which tables there are, or whether their names are
/// durable. So it doesn't start, and the next start has everything. Only the
/// last read may fail: it looks for files that a CREATE has left, which the
/// next start can do, too.
#[test]
fn each_read_of_a_directory_in_a_start_fails() {
    Machine::run_with_errors(|m| {
        const N: u64 = 9;
        let mut rows = Rows::default();
        let mut n_started = 0;
        for skip in 0.. {
            m.live_until(true, async |e| {
                let id = skip as u32;
                rows.insert(&e.unwrap(), id).await.unwrap();
            });
            m.disk.fail("read_dir", "", skip, 1);
            let mut n_errors = 0;
            m.live_until(false, async |e| {
                n_errors = m.disk.n_errors();
                n_started += u32::from(n_errors > 0 && e.is_ok());
            });
            m.live_until(false, async |e| rows.check(&e.unwrap()).await);
            if n_errors == 0 {
                assert_eq!((skip, n_started), (N, 1));
                break;
            }
            assert!(n_started == 0 || skip == N - 1, "{skip}");
        }
    });
}

/// The directory of a database can't be created: the call fails, and works
/// later. Or it can't be deleted: its tables are gone all the same, and the
/// name is free.
#[test]
fn a_directory_is_not_created_or_deleted() {
    Machine::run_with_errors(|m| {
        let create = async |e: &Engine| {
            let trx = begin(e).await;
            trx.schema_lock_exclusive().await.unwrap();
            create_table(&trx, "n/t", SHARED[0].1).await.unwrap();
            trx.commit().await.unwrap();
        };
        m.live_until(false, async |e| {
            let e = e.unwrap();
            m.disk.fail("create_dir", "", 0, 1);
            e.database_create("n").await.unwrap_err();
            e.database_create("n").await.unwrap();
            create(&e).await;
            m.disk.fail("remove_dir", "", 0, 1);
            e.database_drop("n").await.unwrap();
            assert_eq!(m.disk.n_errors(), 2);
        });
        m.live_until(false, async |e| {
            let e = e.unwrap();
            e.open_table("n/t", None).await.map(|_| ()).unwrap_err();
            e.database_create("n").await.unwrap();
            create(&e).await;
        });
        m.live_until(false, async |e| {
            e.unwrap().open_table("n/t", None).await.unwrap();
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

/// The disk has space for `n` more blocks of tables, for each `n` until all
/// fits. The file system can't reserve space for files, so only the write of a
/// page finds out, and it can write a part of the page. The log goes on, no checkpoint passes
/// the pages, and there can be space again, now or after a restart.
fn fill_the_disk(doublewrite: bool) {
    Machine::run_on_sparse_files(|mut m| {
        m.doublewrite = doublewrite;
        let m = if doublewrite { m } else { m.new_disk() };
        let mut rows = Rows::default();
        let mut id = 0;
        for n in (0..).step_by(3) {
            let mut n_errors = 0;
            m.live_until(!doublewrite || n % 4 == 1, async |e| {
                let e = e.unwrap();
                m.disk.fill(".ibd", n);
                for _ in 0..12 {
                    id += 1;
                    rows.insert(&e, id).await.unwrap();
                }
                let r = checkpoint(&e).await;
                n_errors = m.disk.n_errors();
                if n_errors == 0 {
                    return r.unwrap();
                }
                assert_eq!(r, Err(DbErr::OutOfFileSpace));
                // The slot of the pages in the doublewrite buffer is free
                // again. So those that were written must be durable.
                let trace = m.events.trace();
                let last = |is_it: fn(&dyn Any) -> bool| {
                    trace.iter().filter(|(_, e)| is_it(*e)).last().unwrap().0
                };
                let written = last(|e| e.is::<PageWritten>());
                assert!(written < last(|e| e.is::<FileSynced>()));
                if n % 2 == 0 {
                    m.disk.repair();
                    checkpoint(&e).await.unwrap();
                    id += 1;
                    rows.insert(&e, id).await.unwrap();
                    e.shutdown(ShutdownMode::Normal).await.unwrap();
                }
            });
            id += 1;
            check_after(&m, &mut rows, id);
            if n_errors == 0 {
                // At least a few pages were new.
                assert!(n > 20, "{n} blocks");
                break;
            }
        }
    });
}

#[test]
fn the_disk_is_full() {
    fill_the_disk(true);
}

/// Then a part of a page can have no copy, as if another batch had used the
/// doublewrite buffer meanwhile. The log has all of such a page.
#[test]
fn the_disk_is_full_without_copies() {
    fill_the_disk(false);
}

/// The same on a file system that never writes in place, so that a page that
/// was there before can be torn too. While the disk stays full, there are
/// batches without that page, and then the power fails.
#[test]
fn the_disk_is_full_for_old_pages() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        let mut id = 0;
        for n in 1..16 {
            m.live_until(false, async |e| {
                let e = e.unwrap();
                for _ in 0..3 {
                    id += 1;
                    rows.insert(&e, id).await.unwrap();
                }
                checkpoint(&e).await.unwrap();
                for _ in 0..3 {
                    id += 1;
                    rows.insert(&e, id).await.unwrap();
                }
                m.disk.fill_with_copies(".ibd", n);
                let full = Err(DbErr::OutOfFileSpace);
                assert_eq!(checkpoint(&e).await, full);
                // The last page of which something was written.
                let trace = m.events.trace();
                let writes = trace.all::<DiskWrite>();
                let is_table = |w: &&DiskWrite| {
                    w.file.extension().is_some_and(|x| x == "ibd")
                };
                let writes: Vec<_> = writes.filter(is_table).collect();
                let last = writes.last().unwrap();
                let of_file = writes.iter().filter(|w| w.file == last.file);
                let space_id = of_file
                    .flat_map(|w| &w.pages)
                    .map(|p| p.page.space_id)
                    .next()
                    .unwrap();
                let page_no = (last.offset / UNIV_PAGE_SIZE as u64) as u32;
                let page = PageId { space_id, page_no };
                // Batches leave out a page that is latched.
                let pool = &e.srv().unwrap().stack.pool;
                let x = LatchMode::Exclusive;
                let latched = pool.get(page, x, GetMode::Always).await;
                for _ in 0..3 {
                    let r = pool.flush_list_up_to(Lsn::MAX, usize::MAX).await;
                    assert_eq!(r.map(|_| ()), full);
                }
                drop(latched.unwrap());
                if n % 4 == 0 {
                    m.disk.repair();
                    checkpoint(&e).await.unwrap();
                    e.shutdown(ShutdownMode::Normal).await.unwrap();
                }
            });
            id += 1;
            check_after(&m, &mut rows, id);
        }
    });
}

/// A file that grows takes its space at once. So the statement finds out that
/// the disk is full, and every page can be written. The file can have grown in
/// part, and is used all the same, now or after a restart.
#[test]
fn a_statement_finds_no_space() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        let mut id = 0;
        for (i, n) in [0, 1, 3, 6, 50, 255, 300].into_iter().enumerate() {
            m.live_until(i % 3 == 1, async |e| {
                let e = e.unwrap();
                m.disk.fill(".ibd", n);
                let r = loop {
                    id += 1;
                    let r = rows.insert(&e, id).await;
                    if r.is_err() {
                        break r;
                    }
                };
                assert_eq!(r.unwrap_err().code(), api::DbErr::OutOfFileSpace);
                checkpoint(&e).await.unwrap();
                rows.check(&e).await;
                if i % 2 == 0 {
                    m.disk.repair();
                    for _ in 0..50 {
                        id += 1;
                        rows.insert(&e, id).await.unwrap();
                    }
                    e.shutdown(ShutdownMode::Normal).await.unwrap();
                }
            });
            id += 1;
            check_after(&m, &mut rows, id);
        }
    });
}

/// The same when a table is created. Nothing is left of it.
#[test]
fn a_new_table_finds_no_space() {
    Machine::run_with_errors(|m| {
        let create = async |e: &Engine| {
            let trx = begin(e).await;
            trx.schema_lock_exclusive().await.unwrap();
            let r = create_table(&trx, "db/new", SHARED[0].1).await;
            match r {
                Ok(_) => trx.commit().await,
                Err(x) => trx.rollback().await.and(Err(x)),
            }
        };
        m.live(async |e| {
            for n in [0, 1, 5, 15] {
                m.disk.fill(".ibd", n);
                let r = create(&e).await;
                assert_eq!(r.unwrap_err().code(), api::DbErr::OutOfFileSpace);
            }
            m.disk.repair();
            create(&e).await.unwrap();
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
    });
}

/// The log files have their space from the start, so the log goes on when the
/// disk is full.
#[test]
fn the_log_has_its_space() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        m.live(async |e| {
            m.disk.fill("ib_logfile", 0);
            for id in 0..300 {
                rows.insert(&e, id).await.unwrap();
            }
            assert_eq!(m.disk.n_errors(), 0);
        });
        check_after(&m, &mut rows, 300);
    });
}

/// No file can grow, and a rollback needs space before it merges pages. If it
/// fails, the transaction stays, with its locks, and nobody sees its rows.
/// The next start undoes the rest. (1.0.6 ends the process.) The merge in
/// steps goes on without space, so the rollback succeeds with it.
#[test]
fn a_rollback_on_a_full_disk() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        m.live_until(false, async |e| {
            let e = e.unwrap();
            rows.insert(&e, 1).await.unwrap();
            let trx = begin(&e).await;
            for id in 1000..1300 {
                let op = Op::Put(SHARED[0].0.into(), id, (1, 0));
                dml(&e, &trx, &op, false).await.unwrap();
            }
            m.disk.fail("set_len", ".ibd", 0, u64::MAX);
            if let Err(err) = trx.rollback().await {
                assert_eq!(err.code(), api::DbErr::OutOfFileSpace);
            }
            rows.check(&e).await;
            checkpoint(&e).await.unwrap();
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        check_after(&m, &mut rows, 2);
    });
}

/// The same with a dropped handle. The rollback is tried again until the disk
/// has space, even if that takes long. After an fsync that failed, no file can
/// grow until the next start, so it ends.
#[rstest]
fn a_rollback_in_the_background_on_a_full_disk(
    #[values(false, true)] fsync: bool,
) {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        m.live_until(false, async |e| {
            let e = e.unwrap();
            rows.insert(&e, 1).await.unwrap();
            let trx = begin(&e).await;
            for id in 1000..1300 {
                let op = Op::Put(SHARED[0].0.into(), id, (1, 0));
                dml(&e, &trx, &op, false).await.unwrap();
            }
            if fsync {
                m.disk.fail("fsync", ".ibd", 0, 1);
                checkpoint(&e).await.unwrap_err();
            } else {
                m.disk.fail("set_len", ".ibd", 0, u64::MAX);
            }
            drop(trx);
            tokio::time::sleep(Duration::from_secs(300)).await;
            let sys = &e.srv().unwrap().trx_sys;
            let (open, goes_on) = (sys.trx_list().len(), sys.has_unfinished());
            println!("fsync {fsync}: {open} open, goes on: {goes_on}");
            assert_eq!(goes_on, open > 0 && !fsync);
            m.disk.repair();
            if fsync {
                rows.check(&e).await;
                return;
            }
            tokio::time::sleep(Duration::from_secs(61)).await;
            assert!(sys.trx_list().is_empty());
            rows.check(&e).await;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        check_after(&m, &mut rows, 2);
    });
}

/// Lets an `op` of a start fail in its turn, each or only one in `step`. There is log to apply, and a
/// transaction to undo. Such a start fails, or does without what failed, but
/// the next one has everything.
fn fail_each_in_a_start(op: &'static str, step: usize) {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        let mut id = 0;
        for skip in (0..).step_by(step) {
            m.live_until(true, async |e| {
                let e = e.unwrap();
                id += 1;
                rows.insert(&e, id).await.unwrap();
                std::mem::forget(insert(&e, id + 1).await.unwrap());
            });
            m.disk.fail(op, "", skip, 1);
            let mut n_errors = 0;
            m.live_until(skip % 2 == 0, async |e| {
                // For the tasks in the background.
                tokio::time::sleep(Duration::from_secs(2)).await;
                n_errors = m.disk.n_errors();
                assert!(n_errors > 0 || e.is_ok());
                if let Ok(e) = e {
                    // Afterwards the log before it can't help any more.
                    let _ = checkpoint(&e).await;
                }
            });
            id += 2;
            check_after(&m, &mut rows, id);
            if n_errors == 0 {
                println!("{skip} times {op}");
                break;
            }
        }
    });
}

#[test]
fn each_open_in_a_start_fails() {
    fail_each_in_a_start("open", 1);
}

#[test]
fn reads_in_a_start_fail() {
    fail_each_in_a_start("read", 7);
}

#[test]
fn writes_in_a_start_fail() {
    fail_each_in_a_start("write", 3);
}

#[test]
fn each_fsync_in_a_start_fails() {
    fail_each_in_a_start("fsync", 1);
}

/// The end of the log is in the page cache only, because its fsync has failed.
/// Then each fsync of the log in the recovery fails. That start fails, too,
/// before it writes a page with changes from there, and the next one begins at
/// the same checkpoint and finds them.
fn fsyncs_of_the_log_fail_in_a_recovery(bug: Option<Plant>) {
    Machine::run_with_errors(|m| {
        test0rules::plant(bug);
        let mut rows = Rows::default();
        let mut id = 0;
        // Of each of the two files, and of the first one for the checkpoint.
        for skip in 0..3 {
            let mut last = 0;
            m.live_until(true, async |e| {
                let e = e.unwrap();
                rows.insert(&e, id + 1).await.unwrap();
                m.disk.fail("fsync", "ib_logfile", 0, 1);
                rows.insert(&e, id + 2).await.unwrap_err();
                last = e.srv().unwrap().log.last_checkpoint_lsn();
            });
            m.disk.fail("fsync", "ib_logfile", skip, 1);
            m.live_until(true, async |e| {
                assert_eq!(m.disk.n_errors(), 1);
                test0rules::check(&m.events.trace());
                assert!(e.is_err());
            });
            let n_recovered = m.events.trace().all::<LogRecovered>().count();
            id += 3;
            check_after(&m, &mut rows, id);
            let trace = m.events.trace();
            let next = trace.all::<LogRecovered>().nth(n_recovered).unwrap();
            assert_eq!(next.checkpoint, last);
            assert!(rows.confirmed.contains(&(id - 1)));
        }
    });
}

#[test]
fn each_fsync_of_the_log_in_a_recovery_fails() {
    fsyncs_of_the_log_fail_in_a_recovery(None);
}

#[test]
#[should_panic = "but the log is only synced up to"]
fn an_ignored_fsync_of_the_log_in_a_recovery_is_found() {
    fsyncs_of_the_log_fail_in_a_recovery(Some(Plant::RecoveryIgnoresLogSync));
}

/// Something fails while a start creates the database, each `op` or only one in
/// `step`. Such a start leaves no file, and the next one creates everything.
fn fail_each_in_a_creation(op: &'static str, step: usize) {
    Machine::run_with_errors(|m| {
        for skip in (0..).step_by(step) {
            for times in [1, u64::MAX] {
                let m = m.empty_disk();
                if op == "full" {
                    m.disk.fill("", skip);
                } else {
                    m.disk.fail(op, "", skip, times);
                }
                let mut n_errors = 0;
                m.live_until(true, async |e| {
                    n_errors = m.disk.n_errors();
                    assert!(n_errors > 0 || e.is_ok());
                    if e.is_err() {
                        let left = m.files();
                        assert!(left.is_empty(), "{op} {skip}: {left:?}");
                    }
                });
                m.disk.repair();
                m.live_until(false, async |e| {
                    let e = e.unwrap();
                    e.shutdown(ShutdownMode::Normal).await.unwrap();
                });
                if n_errors == 0 {
                    println!("{skip} times {op}");
                    return;
                }
            }
        }
    });
}

#[test]
fn a_creation_on_a_full_disk() {
    fail_each_in_a_creation("full", 97);
}

#[test]
fn writes_in_a_creation_fail() {
    fail_each_in_a_creation("write", 3);
}

#[test]
fn each_fsync_in_a_creation_fails() {
    fail_each_in_a_creation("fsync", 1);
}

#[test]
fn each_open_in_a_creation_fails() {
    fail_each_in_a_creation("open", 1);
}

#[test]
fn each_sync_of_a_directory_in_a_creation_fails() {
    fail_each_in_a_creation("sync_dir", 1);
}

/// The errors that the engine logs on this thread.
#[derive(Clone, Default)]
pub(crate) struct Logged(Arc<Mutex<Vec<u8>>>);

impl Write for Logged {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().write(b)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logged {
    pub(crate) fn of(work: impl FnOnce()) -> String {
        let out = Logged::default();
        let w = out.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .with_ansi(false)
            .with_writer(move || w.clone())
            .finish();
        tracing::subscriber::with_default(sub, work);
        String::from_utf8(out.0.lock().clone()).unwrap()
    }
}

/// The process or the power ends at a step of the start that creates the
/// database. The next start works, or it names all files that have to go. It
/// never says so once there can be data.
fn cut_a_creation(kill: bool) {
    Machine::run_with_errors(|m| {
        let (mut named, mut after) = (0, 0);
        for n in (0..40).chain((40..).step_by(37)) {
            let m = m.empty_disk();
            let mut created = false;
            m.disk.fail_after(n);
            m.live_until(kill, async |e| created = e.is_ok());
            let left = m.files();
            let mut works = false;
            let log = Logged::of(|| {
                m.live_until(true, async |e| works = e.is_ok());
            });
            assert!(works || !created, "step {n}: {log}");
            let says_so = log.contains("delete what there is of");
            assert_eq!(says_so, !works, "step {n}: {log}");
            if works {
                after += usize::from(!left.is_empty());
            } else {
                named += 1;
                for file in left {
                    assert!(log.contains(&format!("{HOME}/{file}\"")));
                    m.remove(&file);
                }
                m.live_until(true, async |e| drop(e.unwrap()));
            }
            if created {
                break;
            }
        }
        assert!(named > 20 && after > 0, "{named} {after}");
    });
}

#[test]
fn a_creation_is_killed() {
    cut_a_creation(true);
}

#[test]
fn the_power_fails_in_a_creation() {
    cut_a_creation(false);
}

/// A start adds a file to the system tablespace, and an `op` fails. It takes
/// back only that file, unless the engine has begun to use it. The next start
/// has all rows either way.
#[rstest]
fn each_error_while_a_file_is_added(
    #[values("open", "set_len", "write", "fsync", "sync_dir")]
    op: &'static str,
) {
    Machine::run_with_errors(|m| {
        let mut removed = 0;
        for skip in 0.. {
            let mut m = m.new_disk();
            let mut rows = Rows::default();
            m.live_until(skip % 2 == 0, async |e| {
                rows.insert(&e.unwrap(), 1).await.unwrap();
            });
            let old = m.files();
            m.add_a_file();
            m.disk.fail(op, "", skip, 1);
            let mut n_errors = 0;
            m.live_until(true, async |e| {
                n_errors = m.disk.n_errors();
                assert!(n_errors > 0 || e.is_ok());
                if e.is_err() {
                    let now = m.files();
                    assert!(old.is_subset(&now), "{op} {skip}: {now:?}");
                    removed += usize::from(old == now);
                }
            });
            m.disk.repair();
            check_after(&m, &mut rows, 2);
            if n_errors == 0 {
                break;
            }
        }
        assert!(removed > 0);
    });
}

/// The data files are gone, and the log files are not. They are still there
/// after the start that has failed, and it says what to do.
#[test]
fn a_failed_creation_keeps_older_files() {
    Machine::run_with_errors(|m| {
        m.remove("ibdata1");
        let old = m.files();
        let log = Logged::of(|| {
            m.live_until(false, async |e| assert!(e.is_err()));
        });
        assert_eq!(m.files(), old);
        assert!(
            log.contains("ib_logfile0") && log.contains("delete"),
            "{log}"
        );
    });
}

/// The log fails in a commit whose locks are gone already. Others can read its
/// row, but no commit after that says that all is well, because the row is
/// lost (tables F13).
#[test]
fn a_reader_of_a_lost_commit() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        m.live(async |e| {
            let srv = e.srv().unwrap().clone();
            let read = async |trx: &Trx| {
                trx.table_lock(
                    e.table_get_id(SHARED[0].0).await.unwrap(),
                    LckMode::Is,
                )
                .await
                .unwrap();
                scan(&e, trx, SHARED[0].0, None).await.len()
            };
            // The log works.
            let trx = begin(&e).await;
            assert_eq!(read(&trx).await, 0);
            trx.commit().await.unwrap();

            let before = begin(&e).await;
            assert_eq!(read(&before).await, 0);
            m.disk.fail("write", "ib_logfile", 0, u64::MAX);
            let lost = rows.insert(&e, 1).await.unwrap_err();
            let after = begin(&e).await;
            assert_eq!(read(&after).await, 1);
            for trx in [before, after] {
                let r = trx.commit().await;
                assert_eq!(r.unwrap_err().code(), lost.code());
            }
            // They have ended all the same.
            assert_eq!(srv.lock_sys.n_locks(), 0);
            assert_eq!(srv.trx_sys.n_read_views(), 0);

            // These promise nothing.
            let trx = begin(&e).await;
            assert_eq!(read(&trx).await, 1);
            trx.rollback().await.unwrap();
            let trx = begin(&e).await;
            assert_eq!(read(&trx).await, 1);
            trx.release().await.unwrap();
            // As after a deadlock: the handle has no transaction.
            let trx = begin(&e).await;
            trx.itrx().unwrap().commit().await.unwrap();
            trx.commit().await.unwrap();
        });
        m.disk.repair();
        m.live(async |e| {
            let trx = begin(&e).await;
            let found = scan(&e, &trx, SHARED[0].0, None).await;
            assert!(found.is_empty(), "nothing was lost: {found:?}");
            trx.commit().await.unwrap();
        });
        check_after(&m, &mut rows, 2);
    });
}

/// A task in the background panics. The engine goes on, but its shutdown says
/// so. Nothing that was confirmed is lost (tables E3).
#[rstest]
fn a_background_task_panics(
    #[values("purge", "log", "ibuf", "drop")] name: &'static str,
) {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        // This runs in the task that reports the event.
        let task = m.events.pause_at(move |t: &EngineTaskRuns| {
            assert_ne!(t.name, name, "this task panics");
            false
        });
        m.live_until(true, async |e| {
            let e = e.unwrap();
            rows.insert(&e, 1).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            rows.insert(&e, 2).await.unwrap();
            e.shutdown(ShutdownMode::Normal).await.unwrap_err();
        });
        drop(task);
        check_after(&m, &mut rows, 3);
    });
}

/// Counts the events of the calls that it runs, and lets one call panic at the
/// one with the number `at`. As in the C API, the program gets an error then.
struct Panicking {
    in_call: Arc<AtomicBool>,
    n: Arc<AtomicUsize>,
    at: usize,
}

impl Panicking {
    fn new(m: &Machine, at: usize) -> Self {
        let in_call = Arc::new(AtomicBool::new(false));
        let n = Arc::new(AtomicUsize::new(0));
        let (i, c) = (in_call.clone(), n.clone());
        m.events.panic_at(move || {
            i.load(Ordering::Relaxed)
                && c.fetch_add(1, Ordering::Relaxed) == at
        });
        Panicking { in_call, n, at }
    }

    fn happened(&self) -> bool {
        self.n.load(Ordering::Relaxed) > self.at
    }

    async fn call<T>(
        &self,
        f: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        let mut f = pin!(f);
        poll_fn(|cx| {
            self.in_call.store(true, Ordering::Relaxed);
            let r = catch_unwind(AssertUnwindSafe(|| f.as_mut().poll(cx)));
            self.in_call.store(false, Ordering::Relaxed);
            r.unwrap_or_else(|_| Err(DbErr::Error.into()).into())
        })
        .await
    }
}

/// A call panics, at each of its events in turn (tables G10). A program may
/// still try to commit, but never commits half a statement. Later calls work
/// or give an error, and none waits for ever. After a restart each transaction
/// is whole.
#[test]
fn a_call_panics() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        let mut id = 0;
        let (mut went_on, mut no_change) = (0, 0);
        for at in 0.. {
            let mut happened = false;
            m.live_until(at % 2 > 0, async |e| {
                let e = e.unwrap();
                let p = Panicking::new(&m, at);
                id += 1;
                rows.others.insert(id);
                let trx = begin(&e).await;
                let mut done = Vec::new();
                for (table, _) in SHARED {
                    let row = (u64::from(id), u64::from(id));
                    let put = Op::Put(table.into(), id, row);
                    done.push(
                        p.call(dml(&e, &trx, &put, false)).await.is_ok(),
                    );
                }
                let failed = done.contains(&false);
                assert_eq!(failed, p.happened());
                let r = p.call(trx.commit()).await;
                happened = p.happened();
                match r {
                    Ok(()) if failed => {
                        // The statement had changed nothing.
                        let trx = begin(&e).await;
                        for ((table, _), done) in SHARED.iter().zip(done) {
                            for index in [None, Some("by_v")] {
                                let found = scan(&e, &trx, table, index).await;
                                assert_eq!(found.contains_key(&id), done);
                            }
                            if done {
                                let del = Op::Del((*table).into(), id);
                                dml(&e, &trx, &del, true).await.unwrap();
                            }
                        }
                        trx.commit().await.unwrap();
                        rows.others.remove(&id);
                        no_change += 1;
                    }
                    Ok(()) => {
                        assert!(!happened, "event {at}");
                        rows.others.remove(&id);
                        rows.confirmed.insert(id);
                    }
                    Err(_) => {
                        assert!(happened);
                        if failed {
                            rows.others.remove(&id);
                        }
                    }
                }

                // The same row and pages.
                let later = async {
                    let trx = begin(&e).await;
                    let op = Op::Put(SHARED[0].0.into(), id, (0, 0));
                    let r = dml(&e, &trx, &op, false).await;
                    // Else nobody would ever end the transaction before.
                    let locked = api::DbErr::LockWaitTimeout;
                    assert!(!r.as_ref().is_err_and(|x| x.code() == locked));
                    trx.rollback().await?;
                    if failed {
                        r?;
                    }
                    id += 1;
                    rows.insert(&e, id).await
                };
                let r = tokio::time::timeout(Duration::from_secs(300), later);
                let r = r.await.unwrap_or_else(|_| panic!("event {at} hangs"));
                went_on += usize::from(happened && r.is_ok());
                assert!(happened || r.is_ok());
                let down = e.shutdown(ShutdownMode::Normal);
                let r = tokio::time::timeout(Duration::from_secs(300), down);
                let r = r.await.unwrap_or_else(|_| panic!("event {at} hangs"));
                println!("event {at}: {r:?}");
            });
            id += 1;
            check_after(&m, &mut rows, id);
            if !happened {
                println!(
                    "{at} events; {went_on} times others went on, \
                     {no_change} times the statement had changed nothing"
                );
                assert!(went_on > no_change);
                break;
            }
        }
    });
}
