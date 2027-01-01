//! The power fails at chosen steps of the engine, many times in one run.
//!
//! [`power_failures`] lets the engine work. Whenever the test wants it, a
//! [`Cutter`] takes the files that a power failure would leave at that
//! moment, with any part of what is not synced. Another machine starts with
//! each of them. It must have the commits up to the end of the log that it
//! finds, and that log must have all that was durable.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    time::Duration,
};

use tokio::{sync::watch, task::JoinHandle, time::timeout};

use crate::{
    api::{CfgValue, DbErr, Engine, ShutdownMode, TblFmt},
    buf::pool::{BufferPool, runtime::BoxFuture},
    fsp::fsp0fsp::fsp_header_get_tablespace_size,
    fut::fut0fut::waiting,
    innodb::innodb0types::Lsn,
    log::log0types::LOG_FILE_HDR_SIZE,
    srv::{PageFormat, PageSplit},
    tests::{
        test0event::{
            ChangesCommitted, DiskWrite, FileExtended, FileSynced,
            LogRecovered, Trace,
        },
        test0moments::to_doublewrite_buffer,
        test0rules::{self, Plant, plant},
        test0sim::{Disk, Files, Rng, name_is},
        test0sim_engine::{
            Found, LOG_FILE_SIZE, Machine, Op, SHARED, Special, Tables, apply,
            as_found, begin, create_table, difference, dml, scan,
        },
        test0steps::{
            check, checkpoint, create_new, del, finds, is_ibd, large, no_rows,
            occupy, put, recovered,
        },
    },
};

/// The formats of pages, and the ways to split them.
const PAGES: [(PageFormat, PageSplit); 5] = [
    (PageFormat::Plain, PageSplit::Old),
    (PageFormat::Prefix, PageSplit::Old),
    (PageFormat::Prefix, PageSplit::New),
    (PageFormat::Truncated, PageSplit::Old),
    (PageFormat::Truncated, PageSplit::New),
];

/// What [`start_with`] says of a machine that didn't get to the end.
const NO_END: &str = "no end";
/// The panic of a simulation in which nothing goes on.
const HANGS: &str = "the engine hangs";

/// The files that a power failure has left.
struct Cut {
    n: u64,
    /// When it was.
    when: String,
    /// The log was durable up to here.
    durable: Lsn,
    files: Files,
}

/// Lets the power fail, but the machine runs on.
#[derive(Clone)]
struct Cutter {
    m: Machine,
    e: Engine,
    n: Arc<AtomicU64>,
    send: SyncSender<Cut>,
}

impl Cutter {
    fn cut(&self, when: impl Into<String>) {
        self.cut_with(when, Disk::files_after_power_failure);
    }

    /// Nothing is there of what isn't synced.
    fn cut_all_unsynced(&self, when: impl Into<String>) {
        self.cut_with(when, Disk::files_without_unsynced_writes);
    }

    fn cut_with(
        &self,
        when: impl Into<String>,
        files: impl FnOnce(&Disk, &mut Rng) -> Files,
    ) {
        let n = self.n.fetch_add(1, Ordering::Relaxed);
        let durable = self.e.srv().unwrap().log.flushed_to_disk_lsn();
        let files = files(&self.m.disk, &mut Rng::new(n));
        self.send.send(Cut { n, when: when.into(), durable, files }).unwrap();
    }
}

/// The transactions that have committed, each with its LSN.
type Commits = Arc<Mutex<Vec<(Lsn, Vec<Op>)>>>;

/// Does `ops` in a transaction, and commits.
async fn run(e: &Engine, commits: &Commits, ops: Vec<Op>, exist: bool) {
    let trx = begin(e).await;
    for op in &ops {
        dml(e, &trx, op, exist).await.unwrap();
    }
    let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
    commits.lock().unwrap().push((lsn, ops));
}

/// Does `prepare`, restarts the engine, and does `work` with a [`Cutter`].
/// `Err` says what was wrong first after one of the power failures. With
/// `bug` the engine that works has that bug.
fn power_failures(
    special: Special,
    bug: Option<Plant>,
    prepare: impl AsyncFnOnce(&Engine, &Commits) + Send,
    work: impl AsyncFnOnce(&Engine, &Commits, &Cutter) + Send,
) -> Result<Trace, String> {
    let (send, receive) = sync_channel::<Cut>(1);
    let receive = Mutex::new(receive);
    let found = Mutex::new(Vec::new());
    let commits = Commits::default();
    let mut trace = Trace::default();
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let next = receive.lock().unwrap().recv();
                    let Ok(cut) = next else { break };
                    let result = start_with(&cut.files, special);
                    let Cut { n, when, durable, .. } = cut;
                    let result = (n, when, durable, result);
                    found.lock().unwrap().push(result);
                }
            });
        }
        let trace = &mut trace;
        let commits = &commits;
        Machine::run_with(None, special, move |m| {
            m.live(async |e| {
                prepare(&e, commits).await;
                e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            m.disk.remember_replaced();
            plant(bug);
            m.live(async |e| {
                let (m, n) = (m.clone(), Default::default());
                let cutter = Cutter { m, e: e.clone(), n, send };
                work(&e, commits, &cutter).await;
            });
            *trace = m.events.trace();
        });
    });
    let mut commits = std::mem::take(&mut *commits.lock().unwrap());
    commits.sort_by_key(|(lsn, _)| *lsn);
    let mut found = found.into_inner().unwrap();
    found.sort_by_key(|(n, ..)| *n);
    assert!(bug.is_some() || found.len() > 3, "{}", found.len());
    for (n, when, durable, result) in found {
        let wrong = |why| Err(format!("power failure {n}, {when}: {why}"));
        let (up_to, found) = match result {
            Ok(r) => r,
            Err(why) => return wrong(why),
        };
        if up_to < durable {
            return wrong(format!("log up to {up_to}, not {durable}"));
        }
        let want = as_found(&tables_at(&commits, up_to));
        if found != want {
            return wrong(difference(&want, &found));
        }
    }
    Ok(trace)
}

/// The planted mistake was found. Which damage is met first depends on the
/// moments of the power failures, so any will do, but a machine that hangs or
/// doesn't get to the end has not shown one.
fn is_found(result: Result<Trace, String>) {
    let Err(text) = result else { panic!("the mistake is not found") };
    let no_damage = [NO_END, HANGS].iter().any(|w| text.ends_with(w));
    assert!(!no_damage, "{text}");
}

/// What the commits up to `lsn` have made.
fn tables_at(commits: &[(Lsn, Vec<Op>)], lsn: Lsn) -> Tables {
    let mut tables = no_rows();
    let until = commits.iter().take_while(|(c, _)| *c <= lsn);
    until.flat_map(|(_, ops)| ops).for_each(|op| apply(&mut tables, op));
    tables
}

/// Starts a machine with `files`. Returns the end of its log and what it has,
/// or what is wrong with it.
fn start_with(
    files: &Files,
    special: Special,
) -> Result<(Lsn, Found), String> {
    let mut now = Err(NO_END.to_owned());
    let mut stack = None;
    let run = AssertUnwindSafe(|| {
        Machine::run_with(Some(files), special, |m| {
            let events = m.events.clone();
            m.look(async |e| {
                stack = Some(e.srv().unwrap().stack.clone());
                let trace = events.trace();
                let up_to = trace.all::<LogRecovered>().last().unwrap().up_to;
                now = recovered(e).await.map(|found| (up_to, found));
            });
        });
    });
    match catch_unwind(run) {
        Ok(()) => now,
        Err(e) => {
            let text = match e.downcast::<String>() {
                Ok(text) => *text,
                Err(e) => match e.downcast::<&str>() {
                    Ok(text) => (*text).to_owned(),
                    Err(_) => "a check failed".into(),
                },
            };
            // A task in the background can be the first that meets a damaged
            // page in the middle of a change. Others only get an `IoError`.
            Err(match stack {
                Some(s) if s.env.has_stopped() => {
                    format!("the engine has stopped ({text})")
                }
                _ => text,
            })
        }
    }
}

fn to_log(w: &DiskWrite) -> bool {
    name_is(&w.file, "ib_logfile")
}

/// To the place of a checkpoint.
fn to_checkpoint(w: &DiskWrite) -> bool {
    to_log(w) && (1..LOG_FILE_HDR_SIZE as u64).contains(&w.offset)
}

/// Does `work`, and lets the power fail around those of its mini-transactions
/// that `is_it` wants, by the size of their log: when it ends and when the
/// next one ends, but at most at `max` such ends. At every third of them the
/// power fails while the log up to there is written, and when it is synced. At
/// the others it fails while a checkpoint writes the pages, and when it has
/// synced them.
///
/// Only one task may do the work.
async fn cut_around(
    c: &Cutter,
    is_it: impl Fn(u64) -> bool + Clone + Send + 'static,
    max: usize,
    work: impl Future<Output = ()>,
) {
    let log = c.e.srv().unwrap().log.clone();
    let events = &c.m.events;
    // What is waited for can need a latch of the stopped task.
    let short = Duration::from_secs(1);
    let mut last = c.e.current_lsn().unwrap();
    let cuts = async {
        for n in 0..max {
            let is_it = is_it.clone();
            // After one that is wanted comes the next, whatever it is.
            let any = n % 2 == 1;
            let end = events.pause_at(move |c: &ChangesCommitted| {
                c.lsns.is_some_and(|(start, end)| {
                    start >= last && (any || is_it(end - start))
                })
            });
            let end = end.reached().await;
            let lsn = end.lsns.unwrap().1;
            last = lsn;
            if n % 3 == 0 {
                let begun = events.pause_at(to_log);
                let log = log.clone();
                let flush =
                    tokio::spawn(async move { log.flush_up_to(lsn).await });
                let begun = timeout(short, begun.reached()).await;
                c.cut(format!("the log is written up to {lsn}"));
                drop(begun);
                flush.await.unwrap().unwrap();
                c.cut(format!("the log is synced up to {lsn}"));
            } else {
                let _checkpoint = tokio::spawn(checkpoint(c.e.clone()));
                // Of the copies and of the pages. All pages of a batch are
                // written at the same time, so there is only one moment.
                for _ in 0..2 {
                    let written =
                        events.pause_at(|w: &DiskWrite| !w.pages.is_empty());
                    let written = timeout(short, written.reached()).await;
                    c.cut(format!("pages are written, the log is at {lsn}"));
                    if written.is_err() {
                        break;
                    }
                }
                let synced =
                    events.pause_at(|f: &FileSynced| !f.pages.is_empty());
                let _synced = timeout(short, synced.reached()).await;
                c.cut(format!("pages are synced, the log is at {lsn}"));
            }
            drop(end);
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = work => {}
        () = cuts => {}
    }
}

/// The log of a mini-transaction that moves half a page of rows. No other one
/// of the tests here has as much.
fn moves_rows(log: u64) -> bool {
    log > 3000
}

/// The power fails in splits and merges (trees L2), in mini-transactions that
/// `when` picks by the size of their logs.
fn power_failures_in_splits_and_merges(
    pages: (PageFormat, PageSplit),
    when: impl Fn(u64) -> bool + Clone + Send + Sync + 'static,
    bug: Plant,
) {
    let run_one = |bug: Option<Plant>, max| {
        let special = Special { pages: Some(pages), ..Default::default() };
        power_failures(
            special,
            bug,
            async |_, _| {},
            async |e, commits, c| {
                // A lost row is only noticed if it was committed.
                let inserts = async {
                    for ops in put(1..400, 1000).chunks(5) {
                        run(e, commits, ops.to_vec(), false).await;
                    }
                };
                cut_around(c, when.clone(), max, inserts).await;
                let deletes = async {
                    run(e, commits, del(10..400), true).await;
                    let srv = e.srv().unwrap();
                    let mut purger = srv.adapters.row_env().purger();
                    srv.purge.run_until_idle(&mut purger).await.unwrap();
                };
                cut_around(c, when.clone(), max, deletes).await;
            },
        )
    };
    run_one(None, 16).unwrap();
    is_found(run_one(Some(bug), 16));
}

#[test]
fn power_failures_in_plain_pages() {
    // The changes of a page without its log are only half of a split.
    let bug = Plant::PageBeforeLog;
    power_failures_in_splits_and_merges(PAGES[0], moves_rows, bug);
}

#[test]
fn power_failures_in_prefix_pages() {
    let bug = Plant::PageBeforeLog;
    power_failures_in_splits_and_merges(PAGES[1], moves_rows, bug);
}

#[test]
fn power_failures_in_splits_in_steps() {
    let bug = Plant::PageBeforeLog;
    power_failures_in_splits_and_merges(PAGES[2], moves_rows, bug);
}

#[test]
fn power_failures_in_truncated_pages() {
    let bug = Plant::PageBeforeLog;
    for pages in [PAGES[3], PAGES[4]] {
        power_failures_in_splits_and_merges(pages, moves_rows, bug);
    }
}

/// The log of a page that is rebuilt has only its new limits, so that a cut
/// comes after some of the small mini-transactions, too.
#[test]
fn power_failures_in_rebuilt_pages() {
    let bug = Plant::PageBeforeLog;
    for pages in [PAGES[3], PAGES[4]] {
        power_failures_in_splits_and_merges(pages, every(150), bug);
    }
}

/// True for each `n`th that it is asked for.
fn every(n: u64) -> impl Fn(u64) -> bool + Clone + Send + Sync + 'static {
    let asked = Arc::new(AtomicU64::new(0));
    move |_| asked.fetch_add(1, Ordering::Relaxed) % n == n - 1
}

/// The power fails while inserts are buffered, and while the entries are
/// merged into their pages (trees L2).
#[test]
fn power_failures_in_the_insert_buffer() {
    let run_one = |pages, bug| {
        let special = Special { pages: Some(pages), ..Default::default() };
        power_failures(
            special,
            bug,
            async |e, commits| {
                run(e, commits, put(1..2000, 1000), false).await;
            },
            // The restart before this has emptied the buffer pool.
            async |e, commits, c| {
                let inserts = run(e, commits, put(2000..2200, 5000), false);
                cut_around(c, every(60), 12, inserts).await;
                let ibuf = &e.srv().unwrap().ibuf;
                let n = ibuf.data().n_inserts;
                assert!(n > 50, "{n} buffered inserts");
                // Reads the pages, which merges.
                let merges = async {
                    let trx = begin(e).await;
                    scan(e, &trx, SHARED[0].0, Some("by_v")).await;
                    trx.commit().await.unwrap();
                };
                cut_around(c, every(3), 16, merges).await;
                assert!(ibuf.data().n_merged_recs > 50);
            },
        )
    };
    for pages in [PAGES[0], PAGES[2], PAGES[4]] {
        run_one(pages, None).unwrap();
        let bug = run_one(pages, Some(Plant::MergeMarkedFirst));
        is_found(bug);
    }
}

/// Flushes all changes up to now, and makes a checkpoint. (Without a limit it
/// also waits for the changes that others make meanwhile.)
async fn checkpoint_now(e: Engine) {
    let srv = e.srv().unwrap();
    let now = Some(srv.log.get_lsn());
    srv.log.make_checkpoint_at(&srv.stack.pool, now, true).await.unwrap();
}

/// Creates the index `by_v10` on `table`.
async fn create_index(e: &Engine, commits: &Commits, table: &str) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut schema = trx.index_schema_create("by_v10", table).await.unwrap();
    schema.add_col("v", 10).unwrap();
    trx.index_create(&schema).await.unwrap();
    let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
    commits.lock().unwrap().push((lsn, vec![Op::Index(table.into())]));
}

/// The power fails at each step of the disk while a forced checkpoint is
/// made, and meanwhile two tasks change rows and a third one creates an index
/// (log B10). Of the many writes of single pages and of the log, only each
/// eighth is a step.
#[test]
fn power_failures_in_forced_checkpoints() {
    let run_one = |bug| {
        power_failures(
            Special::default(),
            bug,
            async |e, commits| {
                run(e, commits, put(1..300, 1000), false).await;
            },
            async |e, commits, c| {
                let done = Arc::new(AtomicBool::new(false));
                let mut tasks = Vec::new();
                for k in 0..2 {
                    let (e, commits) = (e.clone(), commits.clone());
                    let done = done.clone();
                    tasks.push(tokio::spawn(async move {
                        for i in 0.. {
                            let old = 1 + 150 * k + 5 * (i % 25);
                            let ops = put(old..old + 5, 7000 + u64::from(i));
                            run(&e, &commits, ops, true).await;
                            let new = 1000 + 10_000 * k + 5 * i;
                            let ops = put(new..new + 5, 1000);
                            run(&e, &commits, ops, false).await;
                            if done.load(Ordering::Relaxed) {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(30))
                                .await;
                        }
                    }));
                }
                let events = &c.m.events;
                let mut n_in_ddl = 0;
                for (table, _) in SHARED {
                    let its = (e.clone(), commits.clone());
                    let ddl = tokio::spawn(async move {
                        create_index(&its.0, &its.1, table).await;
                    });
                    let mut checkpoint =
                        tokio::spawn(checkpoint_now(e.clone()));
                    let (pages, syncs) = (every(8), every(4));
                    loop {
                        let pages = pages.clone();
                        let syncs = syncs.clone();
                        // Commits write the log all the time.
                        let write = events.pause_at(move |w: &DiskWrite| {
                            let one = w.pages.len() == 1;
                            let log = to_log(w) && !to_checkpoint(w);
                            if one || log { pages(0) } else { true }
                        });
                        let sync = events.pause_at(move |s: &FileSynced| {
                            !name_is(&s.file, "ib_logfile") || syncs(0)
                        });
                        tokio::select! {
                            w = write.reached() => {
                                let file = w.file.display();
                                c.cut(format!("{file} is being written"));
                                n_in_ddl += u32::from(!ddl.is_finished());
                            }
                            s = sync.reached() => {
                                let file = s.file.display();
                                c.cut(format!("{file} is synced"));
                            }
                            r = &mut checkpoint => {
                                r.unwrap();
                                break;
                            }
                        }
                    }
                    c.cut("the checkpoint is done");
                    ddl.await.unwrap();
                }
                // On a busy machine, the indexes can be ready before the
                // first write.
                println!("{n_in_ddl} power failures during CREATE INDEX");
                done.store(true, Ordering::Relaxed);
                for t in tasks {
                    t.await.unwrap();
                }
            },
        )
    };
    run_one(None).unwrap();
    let bug = run_one(Some(Plant::CheckpointTooFar));
    is_found(bug);
}

/// Pages are changed while a batch writes them, and a checkpoint follows at
/// once (log C2). The power fails during the writes, when some of the pages
/// are whole and others are only in the doublewrite buffer, and after each
/// checkpoint. Then the other pages are written one by one, each with a
/// checkpoint.
#[test]
fn a_checkpoint_after_changes_during_a_page_write() {
    let run_one = |bug| {
        let rows = |seed| put(1..20, seed);
        power_failures(
            Special::default(),
            bug,
            async |e, commits| run(e, commits, rows(0), false).await,
            async |e, commits, c| {
                let srv = e.srv().unwrap().clone();
                let (log, pool) = (&srv.log, &srv.stack.pool);
                for i in 1..6 {
                    run(e, commits, rows(1000 * i), true).await;
                    let write =
                        c.m.events.pause_at(|w: &DiskWrite| is_ibd(&w.file));
                    // No second batch, which would write the changes.
                    let n = pool.stats().pages_dirty;
                    let its_srv = srv.clone();
                    let batch = tokio::spawn(async move {
                        let pool = &its_srv.stack.pool;
                        pool.flush_list_up_to(Lsn::MAX, n).await.unwrap()
                    });
                    let write = write.reached().await;
                    for j in 1..4 {
                        run(e, commits, rows(1000 * i + 100 * j), true).await;
                    }
                    // So that none of the pages outside the batch is older.
                    pool.flush_list_up_to(Lsn::MAX, 64).await.unwrap();
                    log.checkpoint_at_oldest(pool, true, true).await.unwrap();
                    c.cut("a checkpoint is made during the write");
                    drop(write);
                    assert!(batch.await.unwrap().pages_redirtied > 0);
                    // Each page is the oldest one once.
                    while pool.oldest_modification().is_some() {
                        let checkpoint =
                            log.checkpoint_at_oldest(pool, true, true);
                        checkpoint.await.unwrap();
                        c.cut("a checkpoint is made after the write");
                        pool.flush_list_up_to(Lsn::MAX, 1).await.unwrap();
                    }
                }
            },
        )
    };
    run_one(None).unwrap();
    is_found(run_one(Some(Plant::OldestTooNew)));
}

/// Waits for `batch`, and lets the power fail at each write to the doublewrite
/// buffer, at every eighth write of pages to their own places, and after each
/// fsync of a data file.
async fn cut_in_batch<T>(c: &Cutter, batch: JoinHandle<T>) -> T {
    let events = &c.m.events;
    let n = Arc::new(AtomicU64::new(0));
    let write = || {
        let n = n.clone();
        events.pause_at(move |w: &DiskWrite| {
            !w.pages.is_empty()
                && (to_doublewrite_buffer(w)
                    || n.fetch_add(1, Ordering::Relaxed) % 8 == 0)
        })
    };
    let sync =
        || events.pause_at(|f: &FileSynced| !name_is(&f.file, "ib_log"));
    let mut written = Box::pin(write().reached());
    let mut synced = Box::pin(sync().reached());
    let mut batch = batch;
    loop {
        // The next stop is there before this one goes on.
        let _stopped: Box<dyn Send> = tokio::select! {
            w = &mut written => {
                written = Box::pin(write().reached());
                let is_copy = to_doublewrite_buffer(&w);
                c.cut(format!("pages are written (copies: {is_copy})"));
                Box::new(w)
            }
            f = &mut synced => {
                synced = Box::pin(sync().reached());
                c.cut(format!("{:?} is synced", f.file));
                Box::new(f)
            }
            r = &mut batch => return r.unwrap(),
        };
    }
}

/// A batch that the log waits for has more pages than fit into one block of the
/// doublewrite buffer. With both blocks free, it needs one fsync for all copies.
/// If another batch has one of them, it doesn't wait for it, and writes its
/// pages in two rounds. The power fails at each step, when any part of the copies
/// in both blocks, or of the pages, can be on the disk.
#[test]
fn a_batch_in_both_blocks_of_the_doublewrite_buffer() {
    let run_one = |bug| {
        let rows = |seed| large(1..60, seed);
        power_failures(
            Special::default(),
            bug,
            async |e, commits| run(e, commits, rows(0), false).await,
            async |e, commits, c| {
                let srv = e.srv().unwrap().clone();
                let pool = &srv.stack.pool;
                for i in 1..5 {
                    let is_busy = i % 2 == 0;
                    checkpoint(e.clone()).await.unwrap();
                    run(e, commits, rows(1000 * i), true).await;
                    let other = if is_busy {
                        let home = c.m.events.pause_at(|w: &DiskWrite| {
                            !w.pages.is_empty() && !to_doublewrite_buffer(w)
                        });
                        let srv = srv.clone();
                        let other = tokio::spawn(async move {
                            let pool = &srv.stack.pool;
                            pool.flush_list_up_to(Lsn::MAX, 3).await.unwrap()
                        });
                        Some((home.reached().await, other))
                    } else {
                        None
                    };
                    let before = pool.stats();
                    let srv = srv.clone();
                    let batch = tokio::spawn(async move {
                        let pool = &srv.stack.pool;
                        let oldest = pool.oldest_modification().unwrap();
                        pool.preflush(oldest + 1, true).await.unwrap()
                    });
                    cut_in_batch(c, batch).await;
                    let now = pool.stats();
                    let pages =
                        now.dblwr_pages_written - before.dblwr_pages_written;
                    let writes = now.dblwr_writes - before.dblwr_writes;
                    assert!(pages > 64, "{pages}");
                    assert_eq!(writes, 1 + u64::from(is_busy));
                    if let Some((home, other)) = other {
                        drop(home);
                        other.await.unwrap();
                    }
                }
            },
        )
    };
    run_one(None).unwrap();
    is_found(run_one(Some(Plant::SecondBlockLate)));
}

/// To the first log file.
fn is_log_0(file: &Path) -> bool {
    name_is(file, "ib_logfile0")
}

/// The log goes on in the first file while a checkpoint is written there (log
/// A5). Both are written with an fsync of their own. One of the two is stopped
/// after its write, and the other one waits for that.
#[test]
fn the_log_wraps_during_a_checkpoint() {
    let run_one = |bug| {
        let special = Special { small_log: true, ..Default::default() };
        let work = async |e: &Engine, commits: &Commits, c: &Cutter| {
            let events = &c.m.events;
            let mut i = 0;
            let mut ops = || {
                i += 1;
                let id = 1 + 5 * (i % 20);
                put(id..id + 5, 5000 + u64::from(i))
            };
            for log_first in [false, true, false] {
                // Until the log is nearly at the end of the last file.
                let near_end = Arc::new(AtomicBool::new(false));
                let set = near_end.clone();
                // Nobody waits for it: this only looks at the writes.
                drop(events.pause_at(move |w: &DiskWrite| {
                    let end = LOG_FILE_SIZE / 2;
                    let near = name_is(&w.file, "ib_logfile1")
                        && w.offset > end - 60_000;
                    set.fetch_or(near, Ordering::Relaxed);
                    near
                }));
                while !near_end.load(Ordering::Relaxed) {
                    run(e, commits, ops(), true).await;
                }
                // So that nobody has to wait for the one below.
                checkpoint_now(e.clone()).await;
                run(e, commits, ops(), true).await;
                let srv = e.srv().unwrap().clone();
                // Without a flush of the pages, for which the log would have
                // to be written.
                let checkpoint = async move {
                    let pool = &srv.stack.pool;
                    srv.log.checkpoint_at_oldest(pool, true, true).await
                };
                let slot = events.pause_at(to_checkpoint);
                let wraps = |w: &DiskWrite| {
                    is_log_0(&w.file) && w.offset >= LOG_FILE_HDR_SIZE as u64
                };
                let wrapped = events.pause_at(wraps);
                let short = Duration::from_millis(100);
                if log_first {
                    let done = AtomicBool::new(false);
                    let work = async {
                        while !done.load(Ordering::Relaxed) {
                            run(e, commits, ops(), true).await;
                        }
                    };
                    tokio::join!(work, async {
                        let wrapped = wrapped.reached().await;
                        done.store(true, Ordering::Relaxed);
                        c.cut("the log is written to the first file");
                        let checkpoint = tokio::spawn(checkpoint);
                        let early = timeout(short, slot.reached()).await;
                        assert!(early.is_err(), "the checkpoint didn't wait");
                        let slot = events.pause_at(to_checkpoint);
                        drop(wrapped);
                        let slot = slot.reached().await;
                        c.cut("then a checkpoint is, too");
                        drop(slot);
                        checkpoint.await.unwrap().unwrap();
                        c.cut("the checkpoint is synced");
                    });
                } else {
                    let checkpoint = tokio::spawn(checkpoint);
                    let slot = slot.reached().await;
                    c.cut("a checkpoint is written");
                    let work = async {
                        // Beyond the end of the last file.
                        for _ in 0..30 {
                            run(e, commits, ops(), true).await;
                        }
                    };
                    tokio::join!(work, async {
                        let early = timeout(short, wrapped.reached()).await;
                        assert!(early.is_err(), "the log didn't wait");
                        let wrapped = events.pause_at(wraps);
                        drop(slot);
                        checkpoint.await.unwrap().unwrap();
                        c.cut("the checkpoint is synced");
                        let _wrapped = wrapped.reached().await;
                        c.cut("then the log is written, too");
                    });
                    for _ in 0..4 {
                        run(e, commits, ops(), true).await;
                        c.cut("the log is synced");
                    }
                }
                for _ in 0..2 {
                    run(e, commits, ops(), true).await;
                    c.cut("another commit has returned");
                }
            }
        };
        let prepare = async |e: &Engine, commits: &Commits| {
            run(e, commits, put(1..110, 1000), false).await;
        };
        power_failures(special, bug, prepare, work)
    };
    test0rules::check(&run_one(None).unwrap());
    // Pages are there whose log is not.
    is_found(run_one(Some(Plant::SyncLeftToOthers)));
}

/// Tables of one task each.
const MANY: [&str; 14] = [
    "db/d0", "db/d1", "db/d2", "db/d3", "db/d4", "db/d5", "db/d6", "db/d7",
    "db/d8", "db/d9", "db/da", "db/db", "db/dc", "db/dd",
];

/// More files have writes that aren't synced than may be open, and several
/// tasks need them (tables H20). A file is only closed when it is synced.
#[test]
fn more_dirty_files_than_may_be_open() {
    const OPEN_FILES: u64 = 10;
    let run_one = |bug| {
        let special =
            Special { open_files: Some(OPEN_FILES), ..Default::default() };
        let prepare = async |e: &Engine, commits: &Commits| {
            let trx = begin(e).await;
            trx.schema_lock_exclusive().await.unwrap();
            for table in MANY {
                create_table(&trx, table, TblFmt::Compact).await.unwrap();
            }
            let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
            let ops = MANY.map(|table| Op::Create(table.into()));
            commits.lock().unwrap().push((lsn, ops.into()));
        };
        let work = async |e: &Engine, commits: &Commits, c: &Cutter| {
            let done = Arc::new(AtomicBool::new(false));
            let mut tasks = Vec::new();
            for tables in MANY.chunks(4) {
                let (e, commits) = (e.clone(), commits.clone());
                let done = done.clone();
                tasks.push(tokio::spawn(async move {
                    let mut id = 0;
                    while !done.load(Ordering::Relaxed) {
                        for table in tables {
                            id += 1;
                            let row = (u64::from(id), 0);
                            let op = Op::Put((*table).into(), id, row);
                            run(&e, &commits, vec![op], false).await;
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                }));
            }
            let fil = &e.srv().unwrap().fil;
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                // Two at once.
                tokio::join!(
                    checkpoint_now(e.clone()),
                    checkpoint_now(e.clone())
                );
                c.cut("a checkpoint is done");
                // A batch also writes pages that only have changes after the
                // checkpoint, and the log has those. So few files are left
                // whose writes are missed, and chance could spare them.
                c.cut_all_unsynced("a checkpoint is done");
                assert_eq!(fil.n_open() as u64, OPEN_FILES);
            }
            done.store(true, Ordering::Relaxed);
            for t in tasks {
                t.await.unwrap();
            }
        };
        power_failures(special, bug, prepare, work)
    };
    let trace = run_one(None).unwrap();
    test0rules::check(&trace);
    is_found(run_one(Some(Plant::DirtyFileClosed)));
}

/// The system tablespace gets longer, and the power fails when the log says so
/// but nothing was synced after that (log E13). The next start reads the
/// length first, and then recovery finds the header of the tablespace in the
/// log. The new pages can be used.
fn the_system_tablespace_grows(m: Machine) {
    let table = MANY[0];
    let rows = |ids| {
        let mut ops = large(ids, 1000);
        for op in &mut ops {
            let Op::Put(name, ..) = op else { unreachable!() };
            *name = table.into();
        }
        ops
    };
    let insert = async |e: &Engine, commits: &Commits, ids| {
        for ops in rows(ids).chunks(10) {
            run(e, commits, ops.to_vec(), false).await;
        }
    };
    let commits = Commits::default();
    let mut cuts = Vec::new();
    m.live(async |e| {
        e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await.unwrap();
        create_table(&trx, table, TblFmt::Compact).await.unwrap();
        let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
        let ops = vec![Op::Create(table.into())];
        commits.lock().unwrap().push((lsn, ops));
        insert(&e, &commits, 0..100).await;
        checkpoint(e.clone()).await.unwrap();
        m.disk.remember_replaced();
        let events = &m.events;
        let longer =
            events.pause_at(|f: &FileExtended| name_is(&f.file, "ibdata1"));
        let done = AtomicBool::new(false);
        let work = async {
            let mut id = 100;
            while !done.load(Ordering::Relaxed) {
                insert(&e, &commits, id..id + 1).await;
                id += 1;
            }
        };
        tokio::join!(work, async {
            let longer = longer.reached().await;
            // An fsync that is on its way would do for the length, too.
            tokio::time::sleep(Duration::from_millis(100)).await;
            // The file grows before the header of the space does. Its header
            // has the new length, and then the log has that.
            let srv = e.srv().unwrap();
            let old = srv.fil.space_size_in_use(0).await;
            let next =
                || events.pause_at(|c: &ChangesCommitted| c.lsns.is_some());
            let mut changed = next();
            drop(longer);
            let changed = loop {
                let reached = changed.reached().await;
                if srv.fil.space_size_in_use(0).await > old {
                    break reached;
                }
                changed = next();
            };
            let written = events.pause_at(to_log);
            let log = srv.log.clone();
            let lsn = changed.lsns.unwrap().1;
            tokio::spawn(async move { log.flush_up_to(lsn).await });
            let _written = written.reached().await;
            // Two in which all of the log is there, and one in which not.
            let now = m.disk.files();
            let mut rng = Rng::new(1);
            let mut wanted = vec![true, true, false];
            while let Some(whole) = wanted.last() {
                let files = m.disk.files_after_power_failure(&mut rng);
                let same = |(f, bytes): (&PathBuf, &Vec<u8>)| {
                    !is_log_0(f) || now[f] == *bytes
                };
                if files.iter().all(same) == *whole {
                    cuts.push(files);
                    wanted.pop();
                }
            }
            done.store(true, Ordering::Relaxed);
        });
    });
    let commits = std::mem::take(&mut *commits.lock().unwrap());
    for files in cuts {
        Machine::run_on(Some(&files), |m| {
            let events = m.events.clone();
            m.look(async |e| {
                let trace = events.trace();
                let up_to = trace.all::<LogRecovered>().last().unwrap().up_to;
                let srv = e.srv().unwrap();
                let mut io = srv.io.mtr().await.unwrap();
                let size = waiting(&mut io, fsp_header_get_tablespace_size)
                    .await
                    .unwrap();
                drop(io);
                let have = srv.fil.space_get_size(0).await;
                assert!(have >= size as usize, "ibdata1 has {have} pages");
                let until = commits.partition_point(|(lsn, _)| *lsn <= up_to);
                let now = Commits::default();
                now.lock().unwrap().extend_from_slice(&commits[..until]);
                // Into the new pages.
                insert(&e, &now, 1000..1300).await;
                let want =
                    as_found(&tables_at(&now.lock().unwrap(), Lsn::MAX));
                let found = recovered(e).await.unwrap();
                assert!(found == want, "{}", difference(&want, &found));
            });
        });
    }
}

#[test]
fn a_power_failure_when_the_system_tablespace_grows() {
    check(the_system_tablespace_grows);
    finds(
        Plant::ExtensionNotSynced,
        "ibdata1 has",
        the_system_tablespace_grows,
    );
}

/// Four tasks change rows, and the pool has too few frames for all of them
/// (trees L5). What fails is undone, and the rest can be committed once there
/// are frames again. Returns how many statements have failed, and how many
/// transactions are committed.
fn tasks_without_a_free_frame(m: Machine, free: u32) -> (u64, usize) {
    let mut numbers = (0, 0);
    m.live(async |e| {
        let commits = Commits::default();
        run(&e, &commits, put(0..400, 1000), false).await;
        let srv = e.srv().unwrap().clone();
        let held = occupy(&srv, free).await;
        let n_failed = Arc::new(AtomicU64::new(0));
        let (free, _) = watch::channel(false);
        let mut tasks = Vec::new();
        for k in 0..4 {
            let (e, commits) = (e.clone(), commits.clone());
            let (n_failed, mut free) = (n_failed.clone(), free.subscribe());
            tasks.push(tokio::spawn(async move {
                let mut open = Vec::new();
                // More would need the undo pages that are occupied.
                for i in 0..8 {
                    let trx = begin(&e).await;
                    let (old, new) = (100 * k + 2 * i, 1000 * (k + 1) + i);
                    let mut ops = put(old..old + 2, 5000);
                    ops.extend(put(new..new + 1, 1000));
                    let mut done = Vec::new();
                    for (op, exists) in
                        ops.into_iter().zip([true, true, false])
                    {
                        match dml(&e, &trx, &op, exists).await {
                            Ok(()) => done.push(op),
                            Err(e) => {
                                assert_eq!(e, DbErr::OutOfMemory);
                                n_failed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    if i % 4 == 3 {
                        // Its rollback finds no free frame at first.
                        drop(trx);
                        continue;
                    }
                    open.push((trx, done));
                    if i < 6 {
                        continue;
                    }
                    free.wait_for(|free| *free).await.unwrap();
                    for (trx, done) in open.drain(..) {
                        // Not if a statement couldn't be undone. Then the
                        // transaction is rolled back later.
                        if let Ok(Some(lsn)) = trx.commit_with_lsn().await {
                            commits.lock().unwrap().push((lsn, done));
                        }
                    }
                }
            }));
        }
        // Until all of them wait, which takes no time but that.
        tokio::time::sleep(Duration::from_secs(1200)).await;
        drop(held);
        free.send_replace(true);
        // For the rollbacks, too.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(tasks.iter().all(|t| t.is_finished()));
        let n_failed = n_failed.load(Ordering::Relaxed);
        let commits = commits.lock().unwrap().clone();
        numbers = (n_failed, commits.len());
        let want = as_found(&tables_at(&commits, Lsn::MAX));
        let found = recovered(e).await.unwrap();
        assert!(found == want, "{}", difference(&want, &found));
    });
    numbers
}

/// How many of them fail depends on the pool, the page format, and the number
/// of frames.
#[test]
fn several_tasks_without_a_free_frame() {
    let frames = 7..=10;
    let (mut n_failed, mut n_commits) = (0, 0);
    for free in frames.clone() {
        Machine::run(|m| {
            let (failed, commits) = tasks_without_a_free_frame(m, free);
            n_failed += failed;
            n_commits += commits;
        });
    }
    assert!(n_failed > 20 && n_commits > 40, "{n_failed}, {n_commits}");
    let found = frames.into_iter().any(|free| {
        let run = || {
            Machine::run(|m| {
                test0rules::plant(Some(Plant::NoFrameNotUndone));
                tasks_without_a_free_frame(m, free);
            });
        };
        let Err(e) = catch_unwind(run) else { return false };
        let text = e.downcast_ref::<String>().expect("a message");
        assert!(text.contains("db/t_comp"), "{text}");
        true
    });
    assert!(found, "NoFrameNotUndone is not found");
}

/// Commits need their undo pages, and some find no free frame for them. Then
/// nothing has changed yet. The transaction is rolled back as soon as there
/// are frames, although nobody has a handle to it.
#[test]
fn a_commit_without_a_free_frame() {
    check(|m| {
        m.live(async |e| {
            let commits = Commits::default();
            run(&e, &commits, put(0..400, 1000), false).await;
            let mut open = Vec::new();
            for i in 0..8 {
                let trx = begin(&e).await;
                let mut ops = put(2 * i..2 * i + 2, 5000);
                ops.extend(put(1000 + i..1001 + i, 1000));
                for (op, exists) in ops.iter().zip([true, true, false]) {
                    dml(&e, &trx, op, exists).await.unwrap();
                }
                open.push((trx, ops));
            }
            let srv = e.srv().unwrap().clone();
            let held = occupy(&srv, 9).await;
            let mut tasks = Vec::new();
            for (trx, ops) in open {
                tasks.push(tokio::spawn(async move {
                    trx.commit_with_lsn().await.map(|lsn| (lsn.unwrap(), ops))
                }));
            }
            let mut n_failed = 0;
            for t in tasks {
                match t.await.unwrap() {
                    Ok(done) => commits.lock().unwrap().push(done),
                    Err(e) => {
                        assert_eq!(e.code(), DbErr::OutOfMemory);
                        n_failed += 1;
                    }
                }
            }
            println!("{n_failed} commits failed");
            assert!(n_failed > 0);
            assert!(!srv.trx_sys.state().trx_list.is_empty());
            drop(held);
            // The rollbacks are repeated every second.
            tokio::time::sleep(Duration::from_secs(60)).await;
            let n_open = srv.trx_sys.state().trx_list.len();
            assert_eq!((n_open, srv.lock_sys.n_locks()), (0, 0));
            let commits = commits.lock().unwrap().clone();
            let want = as_found(&tables_at(&commits, Lsn::MAX));
            let found = recovered(e).await.unwrap();
            assert!(found == want, "{}", difference(&want, &found));
        });
    });
}

/// The file of a table is missing at one start, for example because its disk
/// isn't mounted, and it is back at the next one (log E9). In between a
/// checkpoint has let go of the log that the file still needs.
#[test]
#[ignore = "as in 1.0.6: the file is taken for dropped, and lacks changes"]
fn bug_a_file_is_missing_at_one_start() {
    let new = "db/new";
    let is_new = |f: &Path| f.ends_with("db/new.ibd");
    let mut files = Files::new();
    Machine::run(|m| {
        m.live(async |e| {
            create_new(e.clone(), new).await.unwrap();
            checkpoint(e.clone()).await.unwrap();
            let trx = begin(&e).await;
            {
                let mut c = e.open_table(new, Some(&trx)).await.unwrap();
                let mut row = c.clust_read_tuple_create();
                row.write_u32(0, 8).unwrap();
                c.insert_row(&row).await.unwrap();
            }
            trx.commit().await.unwrap();
            files = m.disk.files();
        });
    });
    let (path, file) = files.iter().find(|(f, _)| is_new(f)).unwrap();
    let (path, file) = (path.clone(), file.clone());
    files.remove(&path);
    let mut next = Files::new();
    Machine::run_on(Some(&files), |m| {
        m.live(async |e| {
            assert!(e.open_table(new, None).await.is_err());
            checkpoint(e.clone()).await.unwrap();
            next = m.disk.files();
        });
    });
    next.insert(path, file);
    Machine::run_on(Some(&next), |m| {
        m.live(async |e| {
            let r = e.open_table(new, None).await;
            assert!(r.is_err(), "it is opened without its newest row");
        });
    });
}

/// The power fails right after a call has created, renamed or dropped a table
/// or a database (log D8). Then the files have the names that it gave them.
/// The directories are not synced in the call `bug`.
fn names(m: Machine, bug: Option<&str>) {
    let ibd_files = |files: &Files| -> Vec<String> {
        let names = files.keys().map(|f| f.to_str().unwrap());
        let names = names.filter(|f| f.ends_with(".ibd"));
        names.map(|f| f.trim_start_matches("/data/").to_owned()).collect()
    };
    let mut cuts = Vec::new();
    m.live(async |e| {
        let before = ibd_files(&m.disk.files());
        m.disk.remember_replaced();
        let mut rng = Rng::new(1);
        let mut call =
            async |name: &str, new: &'static [&str], work: BoxFuture<_>| {
                plant((bug == Some(name)).then_some(Plant::NamesNotSynced));
                work.await;
                plant(None);
                let mut want = before.clone();
                want.extend(new.iter().map(|f| (*f).to_owned()));
                want.sort();
                for _ in 0..4 {
                    let files = m.disk.files_after_power_failure(&mut rng);
                    assert_eq!(ibd_files(&files), want, "after {name}");
                    cuts.push((files, new));
                }
            };
        let ddl = async |drop: Option<&str>, new: Option<&str>| {
            let trx = begin(&e).await;
            trx.schema_lock_exclusive().await.unwrap();
            match (drop, new) {
                (Some(old), Some(new)) => {
                    trx.table_rename(old, new).await.unwrap();
                }
                (Some(old), None) => trx.table_drop(old).await.unwrap(),
                (None, Some(new)) => {
                    create_table(&trx, new, TblFmt::Compact).await.unwrap();
                }
                (None, None) => unreachable!(),
            }
            trx.commit().await.unwrap();
        };
        call("create", &["db/a.ibd"], Box::pin(ddl(None, Some("db/a")))).await;
        let work = Box::pin(ddl(Some("db/a"), Some("db/b")));
        call("rename", &["db/b.ibd"], work).await;
        call("drop", &[], Box::pin(ddl(Some("db/b"), None))).await;
        let work = Box::pin(async {
            e.database_create("other").await.unwrap();
            ddl(None, Some("other/c")).await;
        });
        call("create database", &["other/c.ibd"], work).await;
        let work = Box::pin(async { e.database_drop("other").await.unwrap() });
        call("drop database", &[], work).await;
    });
    for (files, new) in cuts {
        Machine::run_on(Some(&files), |m| {
            m.look(async |e| {
                for file in new {
                    let table = file.trim_end_matches(".ibd");
                    e.open_table(table, None).await.unwrap();
                }
                recovered(e).await.unwrap();
            });
        });
    }
}

#[test]
fn names_after_a_power_failure() {
    Machine::run(|m| names(m, None));
    for call in
        ["create", "rename", "drop", "create database", "drop database"]
    {
        let run = || Machine::run(|m| names(m, Some(call)));
        let why =
            *catch_unwind(run).unwrap_err().downcast::<String>().unwrap();
        assert!(why.contains(&format!("after {call}")), "{why}");
    }
}
