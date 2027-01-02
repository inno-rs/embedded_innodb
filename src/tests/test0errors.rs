//! I/O errors on the simulated machine, one at a time: each read, write or
//! fsync of a piece of work fails in its turn.
//!
//! An operation of the engine may fail then. But nothing that was confirmed
//! is lost, nothing hangs, and after a restart the database holds the
//! confirmed transactions, and perhaps some of the others as a whole.
//! [`super::test0sim_engine`] checks the same with random errors.

use std::{
    any::Any,
    collections::{BTreeSet, HashSet},
    future::poll_fn,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    task::Poll,
    time::Duration,
};

use parking_lot::Mutex;
use rstest::rstest;
use tokio::{
    sync::oneshot,
    task::{Id, JoinHandle},
    time::timeout,
};

use super::{
    DBLWR_PAGES,
    test0event::{
        CommitBegins, DiskWrite, EngineTaskRuns, FileSynced, LogRecovered,
        PageWritten, TornPageRestored,
    },
    test0rules::{self, Plant},
    test0sim::name_is,
    test0sim_engine::{
        Found, HOME, Machine, Op, SHARED, Special, begin, create_table, dml,
        fill, read_tables, scan,
    },
};
use crate::{
    api::{self, Engine, Error, IndexId, LckMode, ShutdownMode, TblFmt, Trx},
    buf::pool::api::{BufferPool, GetMode, LatchMode},
    dict::dict0mem::FILE_FORMAT_PREFIX_PAGES,
    innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE},
    lock::lock0types::LockMode,
    srv::{PageFormat, PageSplit},
    tests::test0logged::Logged,
    trx::trx0sys::{TRX_SYS_PAGE_NO, TrxSysHeader},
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
    /// See [`Rows::next`].
    last: u32,
    truncated: Option<Truncated>,
}

/// A table with the rows 1 to 3 that the transaction which inserts row `id`
/// into the shared tables truncates.
struct Truncated {
    table: String,
    id: u32,
    /// Another transaction has inserted row [`WAITED`] after it.
    has_waited: bool,
}

const WAITED: u32 = 50;

impl Rows {
    /// A new id.
    fn next(&mut self) -> u32 {
        self.last += 1;
        self.last
    }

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
        let mut tables = found.values().map(|(_, rows)| rows);
        let first = tables.next().unwrap();
        assert!(tables.all(|t| t == first), "half a transaction: {found:?}");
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
        if let Some(id) = self.truncated.as_ref().map(|t| t.id) {
            let there = self.confirmed.contains(&id);
            self.check_truncated(e, there).await.unwrap();
        }
    }

    /// The table is truncated if the rest of the transaction is `there`, else
    /// as before. It can be locked and changed.
    async fn check_truncated(
        &mut self,
        e: &Engine,
        there: bool,
    ) -> Result<(), Error> {
        let new = 1000 + self.next();
        let t = self.truncated.as_ref().unwrap();
        let trx = begin(e).await;
        let mut c = e.open_table(&t.table, Some(&trx)).await?;
        c.lock(LckMode::X).await?;
        drop(c);
        let found = scan(e, &trx, &t.table, None).await;
        assert_eq!(found, scan(e, &trx, &t.table, Some("by_v")).await);
        for id in 1..=3 {
            assert_eq!(found.contains_key(&id), !there, "{found:?}");
        }
        assert!(!t.has_waited || found.contains_key(&WAITED), "{found:?}");
        let op = Op::Put(t.table.clone(), new, (1, 1));
        dml(e, &trx, &op, false).await?;
        trx.commit().await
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

/// All writes of tables fail from one of them on, so several pages of one
/// batch are torn. Only the process ends, so no other page is. The next start
/// restores all of them.
#[test]
fn several_writes_of_a_batch_fail() {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        let mut id = 0;
        let mut most = 0;
        for skip in 0..12 {
            m.live_until(true, async |e| {
                let e = e.unwrap();
                for _ in 0..3 {
                    id += 1;
                    rows.insert(&e, id).await.unwrap();
                }
                // Neighbours share a write, so there can be just two.
                m.disk.fail("write", ".ibd", skip % 2, u64::MAX);
                checkpoint(&e).await.unwrap_err();
            });
            id += 1;
            let count = || m.events.trace().all::<TornPageRestored>().count();
            let before = count();
            check_after(&m, &mut rows, id);
            most = most.max(count() - before);
        }
        assert!(most > 1, "{most} torn pages");
    });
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

/// Without a redo log, the number of a new file format is durable before an
/// index can be created in it. Otherwise an older engine would take the
/// database after a power failure.
#[rstest]
fn the_file_format_without_a_redo_log(
    #[values(true, false)] doublewrite: bool,
) {
    let pages = Some((PageFormat::Plain, PageSplit::Old));
    let special = Special { no_log: true, pages, ..Default::default() };
    Machine::run_with(None, special, |mut m| {
        m.doublewrite = doublewrite;
        let new = FILE_FORMAT_PREFIX_PAGES;
        m.live(async |e| {
            let srv = e.srv().unwrap();
            assert!(srv.file_format_max_upgrade(new).await.unwrap());
        });
        let files = m.disk.files();
        let (_, file) =
            files.iter().find(|f| name_is(f.0, "ibdata1")).unwrap();
        let at = TRX_SYS_PAGE_NO as usize * UNIV_PAGE_SIZE;
        let page = &file[at..at + UNIV_PAGE_SIZE];
        let number = TrxSysHeader::new_checked(page).unwrap().file_format_id();
        assert_eq!(number, Some(new));
    });
}

/// Creates table `to`, or renames `from` to it.
async fn ddl(e: &Engine, from: Option<&str>, to: &str) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    match from {
        Some(from) => trx.table_rename(from, to).await.unwrap(),
        None => create_table(&trx, to, SHARED[0].1).await.unwrap(),
    }
    trx.commit().await.unwrap();
}

/// A table moves to another database, and the fsync of the new directory
/// fails. A later statement syncs the old directory. If the power fails then,
/// the file must not be missing in both.
#[rstest]
fn a_table_is_not_lost_between_two_directories(
    #[values("create", "rename", "database", "drop")] next: &str,
) {
    Machine::run_with_errors(|m| {
        m.live_until(false, async |e| {
            let e = e.unwrap();
            for db in ["n", "o", "p", "d"] {
                e.database_create(db).await.unwrap();
            }
            ddl(&e, None, "o/a").await;
            ddl(&e, None, "o/b").await;
            m.disk.fail("sync_dir", "/n", 0, 1);
            ddl(&e, Some("o/a"), "n/a").await;
            assert_eq!(m.disk.n_errors(), 1);
            match next {
                "rename" => ddl(&e, Some("o/b"), "p/b").await,
                "database" => e.database_create("q").await.unwrap(),
                "drop" => e.database_drop("d").await.unwrap(),
                _ => {}
            }
            ddl(&e, None, "o/c").await;
        });
        m.live_until(false, async |e| {
            let e = e.unwrap();
            let b = if next == "rename" { "p/b" } else { "o/b" };
            for t in ["n/a", b, "o/c"] {
                let r = e.open_table(t, None).await;
                r.map(|_| ()).unwrap_or_else(|x| panic!("{t}: {x}"));
            }
        });
    });
}

/// A table moves to a database, whose directory can't be synced, and the
/// database is dropped. That doesn't block what comes later.
#[test]
fn a_dropped_database_needs_no_fsync() {
    Machine::run_with_errors(|m| {
        m.live_until(false, async |e| {
            let e = e.unwrap();
            for db in ["n", "o"] {
                e.database_create(db).await.unwrap();
            }
            ddl(&e, None, "o/a").await;
            m.disk.fail("sync_dir", "/n", 0, u64::MAX);
            ddl(&e, Some("o/a"), "n/a").await;
            e.database_drop("n").await.unwrap();
            assert!(m.disk.n_errors() > 1);
            m.disk.repair();
            ddl(&e, None, "o/b").await;
            e.database_create("n").await.unwrap();
            ddl(&e, None, "n/a").await;
        });
        m.live_until(false, async |e| {
            let e = e.unwrap();
            for t in ["o/b", "n/a"] {
                let r = e.open_table(t, None).await;
                r.map(|_| ()).unwrap_or_else(|x| panic!("{t}: {x}"));
            }
        });
    });
}

/// The directory of a new database is there, but its name is not durable, and
/// the call fails. It fails again as long as that is so. Once it succeeds, the
/// database and its tables survive a power failure.
#[test]
fn the_creation_of_a_database_is_repeated() {
    Machine::run_with_errors(|m| {
        m.live_until(false, async |e| {
            let e = e.unwrap();
            m.disk.fail("sync_dir", "", 0, 3);
            for _ in 0..3 {
                e.database_create("n").await.unwrap_err();
            }
            e.database_create("n").await.unwrap();
            ddl(&e, None, "n/a").await;
        });
        m.live_until(false, async |e| {
            e.unwrap().open_table("n/a", None).await.unwrap();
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
fn fill_the_disk(doublewrite: bool, quota: bool) {
    Machine::run_on_sparse_files(|mut m| {
        m.doublewrite = doublewrite;
        let m = if doublewrite { m } else { m.new_disk() };
        if quota {
            m.disk.full_by_quota();
        }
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
    fill_the_disk(true, false);
}

/// An exceeded quota is the same to the engine.
#[test]
fn the_quota_is_exceeded() {
    fill_the_disk(true, true);
}

/// Then a part of a page can have no copy, as if another batch had used the
/// doublewrite buffer meanwhile. The log has all of such a page.
#[test]
fn the_disk_is_full_without_copies() {
    fill_the_disk(false, false);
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

/// Updates rows until the log is nearly full, and then until
/// a page can't be written, because the disk is full. No file has to grow.
/// Returns the transaction of the statement that has failed, or with
/// `at_once` the open one when the first write has. Then the disk has space
/// again.
async fn update_until_full(m: &Machine, e: &Engine, at_once: bool) -> Trx {
    let before = m.disk.n_errors();
    let log = &e.srv().unwrap().log;
    checkpoint(e).await.unwrap();
    let limit = log.ages().unwrap().max_modified_age_async;
    let (mut trx, mut armed) = (begin(e).await, false);
    for n in 0u64.. {
        let age = log.get_lsn() - log.last_checkpoint_lsn();
        if !armed && age + 50_000 > limit {
            m.disk.fill_with_copies(".ibd", 0);
            armed = true;
        }
        let id = (n % 200) as u32;
        let op = Op::Put(SHARED[0].0.into(), id, (1, n % 7));
        if let Err(x) = dml(e, &trx, &op, true).await {
            assert_eq!(x.code(), api::DbErr::OutOfFileSpace);
            assert!(armed);
            break;
        }
        if at_once && m.disk.n_errors() > before {
            break;
        }
        // The pages are written meanwhile.
        tokio::time::sleep(Duration::from_micros(100)).await;
        if n % 20 == 19 && !armed {
            trx.commit().await.unwrap();
            trx = begin(e).await;
        }
    }
    m.disk.repair();
    trx
}

async fn rows_to_update(e: &Engine) {
    let trx = begin(e).await;
    for id in 0..200 {
        let op = Op::Put(SHARED[0].0.into(), id, (1, 1));
        dml(e, &trx, &op, false).await.unwrap();
    }
    trx.commit().await.unwrap();
}

/// As soon as a statement says that the disk is full, there is
/// space again. So the rollback of its transaction has no reason to fail.
#[test]
fn a_rollback_after_a_moment_without_space() {
    Machine::run_with_errors(|m| {
        m.live(async |e| {
            rows_to_update(&e).await;
            let mut results = Vec::new();
            for _ in 0..8 {
                let trx = update_until_full(&m, &e, false).await;
                let errors = m.disk.n_errors();
                results.push(trx.rollback().await.map_err(|x| x.code()));
                assert_eq!(m.disk.n_errors(), errors, "the disk has space");
                e.srv().unwrap().stack.pool.wait_io_idle().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            println!("lost: {results:?}");
            assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        });
    });
}

/// A batch of the log's margin finds no space. Then there is
/// some, a checkpoint writes every page, and a minute passes. No statement
/// fails after that.
#[test]
fn an_error_of_a_minute_ago() {
    Machine::run_with_errors(|m| {
        m.live(async |e| {
            rows_to_update(&e).await;
            let log = &e.srv().unwrap().log;
            let mut failed = Vec::new();
            for round in 0..8 {
                let trx = update_until_full(&m, &e, true).await;
                e.srv().unwrap().stack.pool.wait_io_idle().await;
                checkpoint(&e).await.unwrap();
                let errors = m.disk.n_errors();
                trx.commit().await.unwrap();
                tokio::time::sleep(Duration::from_secs(60)).await;
                let end = log.get_lsn() + log.geometry().capacity();
                for n in 0u64.. {
                    if log.get_lsn() > end {
                        break;
                    }
                    let trx = begin(&e).await;
                    let id = (n % 200) as u32;
                    let op = Op::Put(SHARED[0].0.into(), id, (1, n % 7));
                    if let Err(x) = dml(&e, &trx, &op, true).await {
                        failed.push((round, n, x.code()));
                        let _ = trx.rollback().await;
                        continue;
                    }
                    if let Err(x) = trx.commit().await {
                        failed.push((round, n, x.code()));
                    }
                }
                assert_eq!(m.disk.n_errors(), errors, "the disk has space");
            }
            // The background task of the log can get the error, too.
            assert!(failed.is_empty(), "after it: {failed:?}");
        });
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
            let mut has_failed = false;
            let log = Logged::of(tracing::Level::ERROR, || {
                m.live_until(skip % 2 == 0, async |e| {
                    // For the tasks in the background.
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    n_errors = m.disk.n_errors();
                    assert!(n_errors > 0 || e.is_ok());
                    has_failed = e.is_err();
                    if let Ok(e) = e {
                        // Afterwards the log before it can't help any more.
                        let _ = checkpoint(&e).await;
                    }
                });
            });
            // The caller gets only a code.
            let says_why = log.contains("os error");
            assert!(!has_failed || says_why, "{skip} times {op}: {log}");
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
            let log = Logged::of(tracing::Level::ERROR, || {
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
        let log = Logged::of(tracing::Level::ERROR, || {
            m.live_until(false, async |e| assert!(e.is_err()));
        });
        assert_eq!(m.files(), old);
        assert!(
            log.contains("ib_logfile0") && log.contains("delete"),
            "{log}"
        );
    });
}

/// Every error of the system that becomes a [`DbErr`] is logged. But it is no
/// error that a file is missing or there when the engine expects that.
#[test]
fn a_normal_life_logs_no_error() {
    async fn live(e: &Engine, n: u32) {
        for db in ["n", "o", "p"] {
            e.database_create(db).await.unwrap();
        }
        for t in ["n/a", "n/b", "n/c", "n/d", "o/e"] {
            ddl(e, None, t).await;
            let trx = begin(e).await;
            for id in 1..=n {
                let op = Op::Put(t.into(), id, (1, 1));
                dml(e, &trx, &op, false).await.unwrap();
            }
            trx.commit().await.unwrap();
        }
        ddl(e, Some("n/a"), "n/x").await;
        ddl(e, Some("n/b"), "p/b").await;
        e.table_truncate("n/c").await.unwrap();
        let trx = begin(e).await;
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_drop("n/d").await.unwrap();
        create_table(&trx, "n/y", TblFmt::Compact).await.unwrap();
        trx.rollback().await.unwrap();
        // A table and a database that don't exist, and one that does.
        e.open_table("n/z", None).await.map(|_| ()).unwrap_err();
        e.database_drop("z").await.unwrap();
        e.database_create("n").await.unwrap();
        e.database_drop("o").await.unwrap();
        // For the tasks in the background.
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
    async fn end(e: &Engine) {
        for db in ["n", "p"] {
            e.database_drop(db).await.unwrap();
        }
    }

    Machine::run(|m| {
        let m = m.empty_disk();
        let mut stray = None;
        let log = Logged::of(tracing::Level::ERROR, || {
            m.live(async |e| {
                live(&e, 3).await;
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            stray = Some(m.disk.files());
            m.live(async |e| {
                end(&e).await;
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            // After the kill, and then after the power failure, recovery
            // repeats what was done with the files.
            m.live_and_kill(async |e| live(&e, 300).await);
            m.live(async |e| {
                end(&e).await;
                live(&e, 300).await;
            });
            m.live(async |e| {
                e.open_table("p/b", None).await.unwrap();
                end(&e).await;
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
        });
        assert_eq!(log, "");

        // A file without a table, and ones that are no tablespaces.
        let mut files = stray.unwrap();
        let of = |t: &str| Path::new(HOME).join(t);
        let d = files[&of("n/d.ibd")].clone();
        files.insert(of("n/stray.ibd"), vec![0; 3]);
        files.insert(of("n/text.ibd"), vec![b'x'; 5 * UNIV_PAGE_SIZE]);
        files.insert(of("p/copy.ibd"), d);
        let m = m.with_files(&files);
        let log = Logged::of(tracing::Level::ERROR, || {
            for _ in 0..2 {
                m.live_and_kill(async |e| {
                    ddl(&e, None, "n/new").await;
                    e.table_truncate("n/new").await.unwrap();
                    let trx = begin(&e).await;
                    trx.schema_lock_exclusive().await.unwrap();
                    trx.table_drop("n/new").await.unwrap();
                    trx.commit().await.unwrap();
                });
            }
        });
        assert_eq!(log, "");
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

/// Where a call goes wrong.
#[derive(Debug, Clone, Copy)]
struct Bad {
    /// The events of the call count from its commit on.
    in_commit: bool,
    /// It is dropped where it waits next after this event.
    drop: Option<usize>,
    /// It panics at this event, counted from the drop if there is one.
    panic: usize,
}

#[derive(Default)]
struct Counts {
    /// A call is running, and wasn't dropped.
    in_call: bool,
    /// The tasks before the drop. The first new one finishes the call.
    others: HashSet<Option<Id>>,
    finisher: Option<Option<Id>>,
    /// The program has reported an event after the drop, and the finisher
    /// none.
    goes_on: bool,
    /// The events of the calls, and those after the drop.
    events: usize,
    after_drop: usize,
    go_on: Option<oneshot::Sender<()>>,
    dropped: bool,
    panicked: bool,
    /// A commit has begun in a call.
    commits: bool,
}

impl Counts {
    /// Whether an event counts now that comes before the drop.
    fn counts(&self, bad: Bad) -> bool {
        self.in_call && (self.commits || !bad.in_commit)
    }
}

/// Runs the calls of a program, and lets one go [`Bad`]. As in the C API, the
/// program gets an error if it panics.
struct Calls<'m> {
    m: &'m Machine,
    counts: Arc<Mutex<Counts>>,
}

impl<'m> Calls<'m> {
    fn new(m: &'m Machine, bad: Bad) -> Self {
        let counts = Arc::new(Mutex::new(Counts::default()));
        let c = counts.clone();
        let _ = m.events.pause_at(move |_: &CommitBegins| {
            let mut c = c.lock();
            c.commits |= c.in_call;
            false
        });
        let c = counts.clone();
        m.events.at_each(move || {
            let mut c = c.lock();
            let at = if c.dropped {
                let task = tokio::task::try_id();
                c.goes_on |= task.is_none() && c.finisher.is_none();
                if c.goes_on || c.others.contains(&task) {
                    return None;
                }
                if *c.finisher.get_or_insert(task) != task {
                    return None;
                }
                c.after_drop += 1;
                c.after_drop
            } else if c.counts(bad) && bad.drop.is_none() {
                c.events += 1;
                c.events
            } else {
                return None;
            };
            if at == bad.panic + 1 {
                c.panicked = true;
                drop(c);
                panic!("a planned panic");
            }
            None
        });
        if let Some(at) = bad.drop {
            let c = counts.clone();
            m.events.at_each(move || {
                let mut c = c.lock();
                if !c.counts(bad) {
                    return None;
                }
                c.events += 1;
                (c.events > at).then(|| {
                    let (go_on, wait) = oneshot::channel();
                    c.go_on = Some(go_on);
                    wait
                })
            });
        }
        Calls { m, counts }
    }

    /// `None` if the call was dropped.
    async fn run<T>(
        &self,
        f: impl Future<Output = Result<T, Error>>,
    ) -> Option<Result<T, Error>> {
        let mut f = Some(Box::pin(f));
        poll_fn(|cx| {
            self.counts.lock().in_call = true;
            let r = catch_unwind(AssertUnwindSafe(|| {
                f.as_mut().unwrap().as_mut().poll(cx)
            }));
            let mut c = self.counts.lock();
            c.in_call = false;
            match r {
                Ok(Poll::Ready(r)) => Poll::Ready(Some(r)),
                Err(_) => Poll::Ready(Some(Err(DbErr::Error.into()))),
                Ok(Poll::Pending) if c.go_on.is_some() => {
                    let trace = self.m.events.trace();
                    let n = trace.iter().count();
                    c.others = (0..n).map(|i| trace.origin(i).1).collect();
                    c.dropped = true;
                    let go_on = c.go_on.take();
                    drop(c);
                    drop(f.take());
                    drop(go_on);
                    Poll::Ready(None)
                }
                Ok(Poll::Pending) => Poll::Pending,
            }
        })
        .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Work {
    Insert,
    Update,
    Delete,
    CreateIndex,
    Truncate,
}

impl Work {
    /// Which events get their turn: whether they count from the commit on, and
    /// every how many. DDL has more than a hundred. A TRUNCATE commits in the
    /// same call, and there each event gets its turn.
    fn steps(self) -> Vec<(bool, usize)> {
        match self {
            Work::CreateIndex => vec![(false, 11)],
            Work::Truncate => vec![(false, 40), (true, 1)],
            _ => vec![(false, 1)],
        }
    }

    /// How many tables it changes.
    fn n_tables(self) -> usize {
        if self == Work::CreateIndex { 1 } else { SHARED.len() }
    }

    /// The statement for table number `k`.
    async fn run(
        self,
        e: &Engine,
        trx: &Trx,
        k: usize,
        id: u32,
    ) -> Result<(), Error> {
        let table = SHARED[k].0;
        let row = |x| Op::Put(table.into(), id, (x, x));
        match self {
            Work::Insert => dml(e, trx, &row(u64::from(id)), false).await,
            Work::Update => dml(e, trx, &row(u64::from(id) + 9), true).await,
            Work::Delete => {
                dml(e, trx, &Op::Del(table.into(), id), true).await
            }
            Work::CreateIndex => {
                trx.schema_lock_exclusive().await?;
                let mut i = trx.index_schema_create("by_v10", table).await?;
                i.add_col("v", 10)?;
                trx.index_create(&i).await.map(drop)
            }
            Work::Truncate => unreachable!("see `truncate_goes_bad`"),
        }
    }
}

/// Drops the indexes that [`Work::CreateIndex`] has created.
async fn drop_indexes(e: &Engine) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    for (table, _) in SHARED {
        let id = e.table_get_id(table).await.unwrap().0;
        let rt = e.srv().unwrap().adapters.row_env().table(id).unwrap();
        for i in rt.indexes.iter().filter(|i| i.dict.name == "by_v10") {
            trx.index_drop(IndexId(id << 32 | i.dict.id)).await.unwrap();
        }
    }
    trx.commit().await.unwrap();
}

/// Does `work` in the tables and commits, and one of these calls goes
/// `bad`. The program may still try to commit, but never commits half a
/// statement. Later calls work or give an error, and none waits for ever.
/// After a restart each transaction is whole.
fn one_goes_bad(m: &Machine, rows: &mut Rows, work: Work, bad: Bad) -> Counts {
    if work == Work::Truncate {
        return truncate_goes_bad(m, rows, bad);
    }
    let id = rows.next();
    let next = rows.next();
    let mut counts = None;
    m.live_until(bad.panic % 2 > 0, async |e| {
        let e = e.unwrap();
        match work {
            Work::Insert => drop(rows.others.insert(id)),
            Work::CreateIndex => drop_indexes(&e).await,
            _ => rows.insert(&e, id).await.unwrap(),
        }
        let look = async |table| {
            let trx = begin(&e).await;
            let found = scan(&e, &trx, table, None).await;
            assert_eq!(found, scan(&e, &trx, table, Some("by_v")).await);
            let c = e.open_table(table, Some(&trx)).await.unwrap();
            let index = c.open_index_using_name("by_v10").await.is_ok();
            if index {
                let by_v10 = scan(&e, &trx, table, Some("by_v10")).await;
                assert_eq!(found, by_v10);
            }
            drop(c);
            trx.commit().await.unwrap();
            (found, index)
        };
        let before = [look(SHARED[0].0).await, look(SHARED[1].0).await];

        let calls = Calls::new(m, bad);
        let trx = begin(&e).await;
        let mut done = Vec::new();
        for k in 0..work.n_tables() {
            let r = calls.run(work.run(&e, &trx, k, id)).await;
            done.push(r.map(|r| r.is_ok()));
        }
        let failed = done.iter().any(|d| *d != Some(true));
        let r = calls.run(trx.commit()).await;
        if r.is_none() {
            // The task that finishes it begins.
            tokio::task::yield_now().await;
        }
        match r {
            Some(Ok(())) if failed => {
                for (k, done) in done.iter().enumerate() {
                    let table = SHARED[k].0;
                    let now = look(table).await;
                    // One that was dropped is there or not.
                    if let Some(done) = done {
                        assert_eq!(now != before[k], *done, "{bad:?}");
                    }
                    if now.0.contains_key(&id) {
                        let trx = begin(&e).await;
                        let del = Op::Del(table.into(), id);
                        dml(&e, &trx, &del, true).await.unwrap();
                        trx.commit().await.unwrap();
                    }
                }
                rows.others.remove(&id);
                rows.confirmed.remove(&id);
            }
            Some(Ok(())) => {
                rows.others.remove(&id);
                match work {
                    Work::Insert => drop(rows.confirmed.insert(id)),
                    Work::Delete => drop(rows.confirmed.remove(&id)),
                    _ => {}
                }
            }
            // It was rolled back.
            _ if failed => drop(rows.others.remove(&id)),
            // Nobody knows.
            _ if work == Work::Delete => {
                rows.confirmed.remove(&id);
                rows.others.insert(id);
            }
            _ => {}
        }

        println!("{work:?} {bad:?}: {done:?}, commit {r:?}");
        counts = Some(ends_well(&e, rows, next, bad, &calls).await);
    });
    let id = rows.next();
    check_after(m, rows, id);
    counts.unwrap()
}

/// After a call has gone `bad`: later calls work or give an error, no lock
/// stays, and the engine shuts down.
async fn ends_well(
    e: &Engine,
    rows: &mut Rows,
    next: u32,
    bad: Bad,
    calls: &Calls<'_>,
) -> Counts {
    let mut locked = false;
    let later = async {
        for (table, _) in SHARED {
            let trx = begin(e).await;
            let mut c = e.open_table(table, Some(&trx)).await?;
            let r = c.lock(LckMode::X).await;
            let waited = api::DbErr::LockWaitTimeout;
            locked |= r.is_err_and(|x| x.code() == waited);
            drop(c);
            trx.rollback().await?;
        }
        rows.insert(e, next).await?;
        // Else the next start checks it.
        if let Some(id) = rows.truncated.as_ref().map(|t| t.id) {
            let trx = begin(e).await;
            let found = scan(e, &trx, SHARED[0].0, None).await;
            trx.rollback().await?;
            let there = found.contains_key(&id);
            // Nothing stops the engine any more.
            rows.check_truncated(e, there).await.unwrap();
        }
        Ok::<_, Error>(())
    };
    let limit = Duration::from_secs(300);
    let r = timeout(limit, later).await;
    let r = r.unwrap_or_else(|_| panic!("{bad:?}: a call hangs"));
    // Nobody would ever end the transaction before.
    assert!(!locked || r.is_err(), "{bad:?}: its locks stay");
    let c = std::mem::take(&mut *calls.counts.lock());
    assert!(c.panicked || r.is_ok(), "{bad:?}: {r:?}");
    let down = e.clone().shutdown(ShutdownMode::Normal);
    let r = timeout(limit, down).await;
    let _ = r.unwrap_or_else(|_| panic!("{bad:?}: the shutdown hangs"));
    c
}

/// [`one_goes_bad`] for a TRUNCATE, which commits the changes of its
/// transaction in the same call. While it has the lock on the table, or
/// another transaction keeps that for it, a third one begins to wait for it.
fn truncate_goes_bad(m: &Machine, rows: &mut Rows, bad: Bad) -> Counts {
    let (id, next) = (rows.next(), rows.next());
    let table = format!("db/x{id}");
    let mut counts = None;
    m.live_until(bad.panic % 2 > 0, async |e| {
        let e = e.unwrap();
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await.unwrap();
        create_table(&trx, &table, TblFmt::Compact).await.unwrap();
        trx.commit().await.unwrap();
        let trx = begin(&e).await;
        for id in 1..=3 {
            let op = Op::Put(table.clone(), id, (1, 1));
            dml(&e, &trx, &op, false).await.unwrap();
        }
        trx.commit().await.unwrap();

        rows.others.insert(id);
        let trx = insert(&e, id).await.unwrap();
        // Not after a drop, because the task that finishes the call is the
        // first new one.
        let waits = match bad.drop {
            None => Some(insert_after_lock(&e, &table).await),
            Some(_) => None,
        };
        trx.schema_lock_exclusive().await.unwrap();
        let c = e.open_table(&table, Some(&trx)).await.unwrap();
        let calls = Calls::new(m, bad);
        let r = calls.run(c.truncate()).await;
        let done = r.map(|r| r.is_ok());
        let ended = match done {
            Some(_) => trx.commit().await,
            // Else the first insert alone could be committed.
            None => trx.rollback().await,
        };
        if done == Some(true) {
            rows.others.remove(&id);
            rows.confirmed.insert(id);
        }
        let mut has_waited = false;
        if let Some((has_lock, task)) = waits {
            if has_lock.load(SeqCst) {
                let r = timeout(Duration::from_secs(300), task).await;
                has_waited = r.expect("it waits for ever").unwrap().is_ok();
            } else {
                task.abort();
            }
        }
        println!("{bad:?}: {done:?}, end {ended:?}, waited {has_waited}");
        rows.truncated =
            Some(Truncated { table: table.clone(), id, has_waited });
        counts = Some(ends_well(&e, rows, next, bad, &calls).await);
    });
    let id = rows.next();
    check_after(m, rows, id);
    rows.truncated = None;
    counts.unwrap()
}

/// A task that inserts row [`WAITED`] with a cursor of now, as soon as somebody
/// has an X lock on the table; and whether that has happened.
async fn insert_after_lock(
    e: &Engine,
    table: &str,
) -> (Arc<AtomicBool>, JoinHandle<Result<(), Error>>) {
    let locked = Arc::new(AtomicBool::new(false));
    let (opened, is_open) = oneshot::channel();
    let (e, table, told) = (e.clone(), table.to_owned(), locked.clone());
    let task = tokio::spawn(async move {
        let trx = begin(&e).await;
        let mut c = e.open_table(&table, Some(&trx)).await?;
        let id = e.table_get_id(&table).await?.0;
        opened.send(()).unwrap();
        let srv = e.srv().unwrap().clone();
        let has_x = || {
            let locks = srv.lock_sys.table_locks(id);
            locks.iter().any(|l| l.mode() == LockMode::X)
        };
        while !has_x() {
            tokio::time::sleep(Duration::from_micros(10)).await;
        }
        told.store(true, SeqCst);
        c.lock(LckMode::Ix).await?;
        let mut row = c.clust_read_tuple_create();
        fill(&mut row, WAITED, (1, 1))?;
        c.insert_row(&row).await?;
        drop(c);
        trx.commit().await
    });
    is_open.await.unwrap();
    (locked, task)
}

/// A call panics, at each of its events in turn (tables G10). After a panic in
/// the middle of a commit, the transaction isn't rolled back.
#[rstest]
fn a_call_panics(
    #[values(
        Work::Insert,
        Work::Update,
        Work::Delete,
        Work::CreateIndex,
        Work::Truncate
    )]
    work: Work,
) {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        for (in_commit, step) in work.steps() {
            for panic in (0..).step_by(step) {
                let bad = Bad { in_commit, drop: None, panic };
                if !one_goes_bad(&m, &mut rows, work, bad).panicked {
                    println!("{panic} events");
                    assert!(panic > 5);
                    break;
                }
            }
        }
    });
}

/// A call is dropped at each event in turn, and the task that finishes it
/// panics at every second one of the later ones (tables G10). Creating an
/// index is dropped at a few events only, and a TRUNCATE at its first one and
/// at each one of its commit.
#[rstest]
fn a_dropped_call_panics(
    #[values(
        Work::Insert,
        Work::Update,
        Work::Delete,
        Work::CreateIndex,
        Work::Truncate
    )]
    work: Work,
) {
    Machine::run_with_errors(|m| {
        let mut rows = Rows::default();
        for (in_commit, step) in work.steps() {
            let (mut n, mut at, mut turn) = (0, 0, 0);
            loop {
                let mut next = None;
                for panic in (turn % 2..).step_by(2.max(step)) {
                    let bad = Bad { in_commit, drop: Some(at), panic };
                    let c = one_goes_bad(&m, &mut rows, work, bad);
                    if c.dropped {
                        next = Some(c.events);
                    }
                    if !c.panicked {
                        break;
                    }
                    n += 1;
                }
                turn += 1;
                match next {
                    Some(_) if work == Work::CreateIndex => at = 2 * at + 11,
                    Some(next) if work != Work::Truncate || in_commit => {
                        at = next;
                    }
                    _ => break,
                }
            }
            println!("{n} panics after a drop at one of {at} events");
            assert!(n > 5);
        }
    });
}
