//! The engine is stopped, or dies, at a step that the test names, with
//! [`Machine`] and the events of [`super::test0event`].
//!
//! [`crash_after_each_step`] lets it die between any two mini-transactions
//! of some work. The other tests stop one task at a certain event, let
//! others do what meets it there, and look at the result.

use std::{
    any::Any,
    collections::BTreeMap,
    panic::{AssertUnwindSafe, UnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use rstest::rstest;
use tokio::{
    task::Id,
    time::{Instant, timeout},
};

use crate::{
    api::{
        self, ColAttr, ColType, DbErr, Engine, HistoryRetention, LckMode,
        ShutdownMode, SrchMode, TableId, TableSchema, TblFmt, Trx,
        api0meet_tests::{change_long_row, create_long_row},
    },
    btr::{btr0btr::frame, btr0io::PageLatch},
    buf::pool::LatchMode,
    buf::pool::{BufferPool, ReadAhead, runtime::BoxFuture},
    dict::dict0crea::{FkAction, ForeignKeySpec},
    fil::{
        fil0fil::{ddl_file_space, fil_initial_page0},
        fil0types::{FilHeader, FilPageType},
    },
    fsp::{
        fsp0ahead::ahead,
        fsp0fsp::{FspHeader, fsp_try_extend_data_file},
    },
    fut::fut0fut::{FilePages, waiting},
    ibuf::{
        ibuf0bitmap::{ibuf_bitmap_get_bits, ibuf_index_page_calc_free},
        ibuf0ibuf::mtr_on,
        ibuf0types::{
            IBUF_BITMAP_BUFFERED, IBUF_BITMAP_FREE, IBUF_SPACE_ID,
            IBUF_TREE_ROOT_PAGE_NO,
        },
    },
    innodb::innodb0types::{self, Lsn, PageId, UNIV_PAGE_SIZE},
    lock::lock0types::LockMode,
    log::log0room::LOG_ROOM_PER_TASK,
    mtr::mtr0mtr::MtrLogSink,
    mtr::mtr0stop::Stop,
    page::page0page::{page_get_index_id, page_is_leaf},
    row::row0test::{keys, validate_extern_pages},
    srv::{
        srv0dict::SrvDdl,
        srv0engine::{Srv, SrvShutdown},
    },
    tests::{
        test0event::{
            ChangeUndone, ChangesCommitted, CheckpointStarted, DiskWrite,
            FileExtended, FileRenamed, FileSynced, LogRecovered,
            MergedEntryDeleted, PageWritten, Trace, UndoRecPurged, WriteAsked,
        },
        test0rules::{self, Plant},
        test0sim::{Files, name_is},
        test0sim_engine::{
            Found, Machine, Op, Rows, SHARED, Special, Tables, apply,
            as_found, begin, difference, dml, dml_by, read_all, scan, v_of,
        },
    },
};

/// Work on the shared tables by one task, and what was committed.
struct Work {
    e: Engine,
    now: Tables,
    /// The tables after each commit, by its LSN.
    commits: Vec<(Lsn, Tables)>,
    /// Whether it may die now.
    dying: Arc<AtomicBool>,
}

impl Work {
    fn new(e: Engine, now: Tables) -> Work {
        let lsn = e.current_lsn().unwrap();
        let commits = vec![(lsn, now.clone())];
        Work { e, now, commits, dying: Default::default() }
    }

    /// From here on, or until here, the engine dies.
    fn die(&self, on: bool) {
        self.dying.store(on, Ordering::Relaxed);
    }
}

pub(super) fn no_rows() -> Tables {
    SHARED.iter().map(|(t, _)| (t.to_string(), (false, Rows::new()))).collect()
}

/// Does `work` once, after `prepare` and a restart. After every `stride`-th
/// of its mini-transactions (while [`Work::die`] is on) the log so far is made durable, and another
/// machine starts with the files of that moment: as if the engine had died
/// there. It must have what was committed, and valid trees and spaces.
///
/// Nothing is read ahead. Otherwise several tasks would merge buffered entries
/// at the same time, and most of their mini-transactions would become durable
/// together, without a crash in between.
///
/// `Err` says what was wrong first. With `bug` the work has that bug.
fn crash_after_each_step(
    stride: usize,
    bug: Option<Plant>,
    prepare: impl AsyncFnOnce(&mut Work) + Send,
    work: impl AsyncFnOnce(&mut Work) + Send,
) -> Result<Trace, String> {
    let n_workers = 4;
    let (send, receive) = mpsc::sync_channel::<(Lsn, Files)>(1);
    let receive = Mutex::new(receive);
    let found = Mutex::new(BTreeMap::new());
    let mut commits = Vec::new();
    let mut trace = Trace::default();
    std::thread::scope(|s| {
        for _ in 0..n_workers {
            s.spawn(|| {
                loop {
                    let next = receive.lock().unwrap().recv();
                    let Ok((lsn, files)) = next else { break };
                    let mut now = Err("no end".to_owned());
                    let run = AssertUnwindSafe(|| {
                        Machine::run_on(Some(&files), |m| {
                            m.live(async |e| now = recovered(e).await);
                        });
                    });
                    if let Err(e) = catch_unwind(run) {
                        now = Err(match e.downcast::<String>() {
                            Ok(text) => *text,
                            Err(_) => "a check failed".into(),
                        });
                    }
                    found.lock().unwrap().insert(lsn, now);
                }
            });
        }
        let commits = &mut commits;
        let trace = &mut trace;
        let special =
            Special { read_ahead: Some(ReadAhead::Off), ..Default::default() };
        Machine::run_with(None, special, move |m| {
            let mut now = no_rows();
            m.live(async |e| {
                let mut w = Work::new(e, now.clone());
                prepare(&mut w).await;
                now = w.now;
                w.e.shutdown(ShutdownMode::Normal).await.unwrap();
            });
            test0rules::plant(bug);
            m.live(async |e| {
                let mut w = Work::new(e.clone(), now);
                let events = m.events.clone();
                let dying = w.dying.clone();
                let start = e.current_lsn().unwrap();
                let next = move |last: Lsn| {
                    let mut left = stride;
                    let dying = dying.clone();
                    events.pause_at(move |c: &ChangesCommitted| {
                        let new = c.lsns.is_some_and(|(_, end)| end > last);
                        if new && dying.load(Ordering::Relaxed) {
                            left -= 1;
                        }
                        left == 0
                    })
                };
                let log = e.srv().unwrap().log.clone();
                let mut pause = next(start);
                let disk = m.disk.clone();
                let steps = async move {
                    loop {
                        let stopped = pause.reached().await;
                        log.flush_up_to(stopped.lsns.unwrap().1)
                            .await
                            .unwrap();
                        let lsn = log.flushed_to_disk_lsn();
                        send.send((lsn, disk.files())).unwrap();
                        pause = next(lsn);
                        drop(stopped);
                    }
                };
                tokio::select! {
                    _ = work(&mut w) => {}
                    () = steps => {}
                }
                *commits = w.commits;
            });
            *trace = m.events.trace();
        });
    });
    let found = found.into_inner().unwrap();
    assert!(bug.is_some() || found.len() > 20);
    for (lsn, found) in found {
        let (_, tables) = commits.iter().rfind(|(c, _)| *c <= lsn).unwrap();
        let want = as_found(tables);
        let r = match found {
            Ok(found) if found == want => continue,
            Ok(found) => difference(&want, &found),
            Err(why) => why,
        };
        return Err(format!("after a crash at LSN {lsn}: {r}"));
    }
    Ok(trace)
}

/// What the engine has after recovery, all rollbacks and a purge, or what is
/// wrong with it.
pub(super) async fn recovered(e: Engine) -> Result<Found, String> {
    let srv = e.srv().unwrap();
    srv.wait_for_recovered_rollback().await.unwrap();
    let mut purger = srv.adapters.row_env().purger();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    check_free_bits(&e).await?;
    let found = read_all(&e, true).await;
    // A read skips an entry without a row, so count them.
    for (table, _) in SHARED {
        let id = e.table_get_id(table).await.unwrap();
        let t = srv.adapters.row_env().table(id.0).unwrap();
        for index in &t.indexes {
            let mut io = srv.io.mtr().await.unwrap();
            let n = keys(&mut io, index).await.len();
            let rows = found[table].1.len();
            if n != rows {
                let name = &index.dict.name;
                return Err(format!(
                    "{table}.{name} has {n} entries for {rows} rows"
                ));
            }
        }
    }
    Ok(found)
}

/// The bitmap of the insert buffer promises no more space than the leaves
/// of the secondary indexes have.
async fn check_free_bits(e: &Engine) -> Result<(), String> {
    let srv = e.srv().unwrap();
    let mut m = mtr_on(&srv.stack);
    let fil = &srv.stack.env.fil;
    for (table, _) in SHARED {
        let id = e.table_get_id(table).await.unwrap();
        let table = srv.dict.table_get_on_id_in_cache(id.0).unwrap();
        let space_id = table.space;
        for page_no in 0..fil.space_get_size(space_id).await as u32 {
            let page = PageId { space_id, page_no };
            m.latch_page(page, PageLatch::S).await.unwrap();
            let p = frame(&m, page).unwrap();
            let index = page_get_index_id(p);
            let is_secondary =
                table.indexes.iter().any(|i| !i.is_clust() && i.id == index);
            if FilHeader::of(p).page_type.get() != FilPageType::Index as u16
                || !page_is_leaf(p)
                || !is_secondary
            {
                m.commit().await.unwrap();
                continue;
            }
            let free = ibuf_index_page_calc_free(p);
            m.commit().await.unwrap();
            let bits = waiting(&mut m, |io| {
                ibuf_bitmap_get_bits(io, page, IBUF_BITMAP_FREE)
            });
            let bits = bits.await.unwrap().unwrap();
            m.commit().await.unwrap();
            if bits > free {
                return Err(format!(
                    "{page} has free space {free}, but its bits say {bits}"
                ));
            }
        }
    }
    Ok(())
}

/// Rows `ids` with these seeds, in one of the shared tables.
pub(super) fn put(ids: impl Iterator<Item = u32>, seed: u64) -> Vec<Op> {
    let table = SHARED[0].0;
    ids.map(|id| Op::Put(table.into(), id, (seed + u64::from(id), 0)))
        .collect()
}

impl Work {
    async fn change(&self, trx: &Trx, ops: &[Op], exist: bool) {
        for op in ops {
            dml(&self.e, trx, op, exist).await.unwrap();
        }
    }

    /// Commits `trx`, which has done `ops`.
    async fn commit(&mut self, trx: Trx, ops: &[Op]) {
        for op in ops {
            apply(&mut self.now, op);
        }
        let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
        self.commits.push((lsn, self.now.clone()));
    }
}

/// The rollback to a savepoint frees undo pages on its way, and a rollback
/// removes the entries of a row from one index after the other. A crash in
/// between leaves the rest to recovery, which must do it once.
#[test]
fn a_crash_in_a_rollback() {
    let run = |stride, bug| {
        let prepare = async |w: &mut Work| {
            let trx = begin(&w.e).await;
            let ops = put(1..70, 1000);
            w.change(&trx, &ops, false).await;
            w.commit(trx, &ops).await;
        };
        crash_after_each_step(stride, bug, prepare, async |w| {
            let trx = begin(&w.e).await;
            let kept = put(1..10, 2000);
            w.change(&trx, &kept, true).await;
            trx.savepoint_take(b"s").await.unwrap();
            w.change(&trx, &put(100..120, 3000), false).await;
            w.change(&trx, &put(1..70, 3000), true).await;
            w.die(true);
            trx.savepoint_rollback(Some(b"s")).await.unwrap();
            w.die(false);
            w.commit(trx, &kept).await;
        })
    };
    run(9, None).unwrap();
    let why = run(11, Some(Plant::RowUndoneFirst)).err().unwrap();
    assert!(why.contains("by_v"), "{why}");
}

/// Splits and merges change the bitmap of the insert buffer, and they make
/// the file longer. Purge frees the undo log of the inserts page by page.
#[test]
fn a_crash_in_a_split_or_a_merge() {
    let run = |stride, bug| {
        crash_after_each_step(
            stride,
            bug,
            async |_| {},
            async |w| {
                w.die(true);
                let trx = begin(&w.e).await;
                let ops = put(1..200, 1000);
                w.change(&trx, &ops, false).await;
                w.commit(trx, &ops).await;
                let trx = begin(&w.e).await;
                let table = SHARED[0].0;
                let ops: Vec<_> =
                    (10..200).map(|id| Op::Del(table.into(), id)).collect();
                w.change(&trx, &ops, true).await;
                w.commit(trx, &ops).await;
                let srv = w.e.srv().unwrap();
                let mut purger = srv.adapters.row_env().purger();
                srv.purge.run_until_idle(&mut purger).await.unwrap();
            },
        )
    };
    run(41, None).unwrap();
    let why = run(101, Some(Plant::FreeBitsNotLowered)).err().unwrap();
    assert!(why.contains("but its bits say"), "{why}");
}

/// The insert buffer takes an entry in one mini-transaction, after another
/// has set the bit of the page. The merge moves the entries, and sometimes
/// deletes them after the mini-transaction that has inserted them.
#[test]
fn a_crash_in_the_insert_buffer() {
    let run = |stride, bug| {
        let prepare = async |w: &mut Work| {
            let trx = begin(&w.e).await;
            let ops = put(1..2000, 1000);
            w.change(&trx, &ops, false).await;
            w.commit(trx, &ops).await;
        };
        // The restart after this has emptied the buffer pool.
        crash_after_each_step(stride, bug, prepare, async |w| {
            let trx = begin(&w.e).await;
            let ops = put(2000..2200, 5000);
            w.change(&trx, &ops[..195], false).await;
            w.die(bug.is_none());
            w.change(&trx, &ops[195..], false).await;
            w.commit(trx, &ops).await;
            let ibuf = &w.e.srv().unwrap().ibuf;

            assert!(ibuf.data().n_inserts > 100);
            // Reads the pages, which merges.
            w.die(true);
            let trx = begin(&w.e).await;
            scan(&w.e, &trx, SHARED[0].0, Some("by_v")).await;
            trx.commit().await.unwrap();
            assert!(ibuf.data().n_merged_recs > 100);
        })
    };
    let trace = run(1, None).unwrap();
    assert!(trace.all::<MergedEntryDeleted>().next().is_some());
    let why = run(2, Some(Plant::MergeMarkedFirst)).err().unwrap();
    assert!(why.contains("by_v"), "{why}");
}

/// Runs `test` on a new machine.
pub(super) fn check(test: fn(Machine)) {
    Machine::run(test);
}

/// `test` fails if the engine has `bug`, and says `why`.
pub(super) fn finds(bug: Plant, why: &str, test: fn(Machine)) {
    is_found(bug, why, || {
        Machine::run(|m| {
            test0rules::plant(Some(bug));
            test(m);
        });
    });
}

/// The same with a machine whose disk can fail.
pub(super) fn finds_with_errors(bug: Plant, why: &str, test: fn(Machine)) {
    is_found(bug, why, || {
        Machine::run_with_errors(|m| {
            test0rules::plant(Some(bug));
            test(m);
        });
    });
}

fn is_found(bug: Plant, why: &str, run: impl FnOnce() + UnwindSafe) {
    let Err(e) = catch_unwind(run) else { panic!("{bug:?} is not found") };
    let text = match e.downcast::<String>() {
        Ok(text) => *text,
        Err(e) => (*e.downcast::<&str>().unwrap()).to_owned(),
    };
    assert!(text.contains(why), "{text}");
}

impl Work {
    /// Does `ops` in a transaction, and commits.
    async fn run(&mut self, ops: &[Op], exist: bool) {
        let trx = begin(&self.e).await;
        self.change(&trx, ops, exist).await;
        self.commit(trx, ops).await;
    }

    /// The tables have what was committed, once all rollbacks are done and
    /// purge has nothing left to do.
    async fn check(&self) {
        let found = recovered(self.e.clone()).await.unwrap();
        let want = as_found(&self.now);
        assert!(found == want, "{}", difference(&want, &found));
    }
}

/// The same with values that have pages of their own.
pub(super) fn large(ids: std::ops::Range<u32>, seed: u64) -> Vec<Op> {
    // `b_of` makes them large if the seed is a multiple of 6.
    ids.map(|id| {
        let seed = 6 * (seed + u64::from(id));
        Op::Put(SHARED[0].0.into(), id, (seed, seed))
    })
    .collect()
}

pub(super) fn del(ids: impl Iterator<Item = u32>) -> Vec<Op> {
    ids.map(|id| Op::Del(SHARED[0].0.into(), id)).collect()
}

/// Commits rows, and dies with a transaction open that has changed some of
/// them. Purge has not seen the deletes yet. Returns what was committed.
fn die_with_an_open_transaction(m: &Machine) -> Tables {
    let mut committed = no_rows();
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        w.run(&put(1..21, 1000), false).await;
        let old = begin(&e).await;
        scan(&e, &old, SHARED[0].0, None).await;
        w.run(&del(7..9), true).await;
        let open = begin(&e).await;
        w.change(&open, &put(2..6, 3000), true).await;
        w.change(&open, &del(6..7), true).await;
        w.change(&open, &put(7..8, 3000), false).await;
        w.change(&open, &put(30..34, 3000), false).await;
        // Makes the log of the open one durable, too.
        w.run(&put(100..101, 1000), false).await;
        committed = w.now;
        m.disk.cut_power();
        std::future::pending().await
    });
    committed
}

/// Recovery's rollback stops after its first change. Meanwhile others read,
/// want its rows, and purge.
fn a_slow_rollback_after_recovery(m: Machine) {
    let now = die_with_an_open_transaction(&m);
    let first = m.events.pause_at(|c: &ChangeUndone| c.recovered);
    m.live(async |e| {
        let stopped = first.reached().await;
        let mut w = Work::new(e.clone(), now);
        let table = SHARED[0].0;
        let want = as_found(&w.now)[table].1.clone();
        // A new view, and the past up to the crash.
        let floor = *e.readable_lsns().unwrap().start();
        let past = e.trx_begin_at_lsn(floor).await.unwrap();
        for trx in [begin(&e).await, past] {
            for index in [None, Some("by_v")] {
                assert!(scan(&e, &trx, table, index).await == want);
            }
            trx.commit().await.unwrap();
        }
        // Its locks hold.
        for (op, exists) in [
            (put(2..3, 5000), true),
            (del(6..7), true),
            (put(7..8, 5000), false),
            (put(30..31, 5000), false),
        ] {
            let trx = begin(&e).await;
            let err = dml(&e, &trx, &op[0], exists).await.unwrap_err();
            assert_eq!(err.code(), DbErr::LockWaitTimeout, "{op:?}");
            trx.rollback().await.unwrap();
        }
        // Also those that only a secondary index knows of.
        let trx = begin(&e).await;
        let rows = e.open_table(table, Some(&trx)).await.unwrap();
        let mut c = rows.open_index_using_name("by_v").await.unwrap();
        c.set_lock_mode(LckMode::S).await.unwrap();
        let mut r = c.first().await;
        while r.is_ok() {
            r = c.next().await;
        }
        let err = r.unwrap_err().code();
        assert_eq!(err, DbErr::LockWaitTimeout, "a scan of by_v");
        drop((c, rows));
        trx.rollback().await.unwrap();
        // Purge reaches the rows that it has changed.
        let srv = e.srv().unwrap();
        let mut purger = srv.adapters.row_env().purger();
        srv.purge.run_until_idle(&mut purger).await.unwrap();
        drop(stopped);
        w.check().await;
        w.run(&put(2..7, 5000), true).await;
        w.run(&put(30..34, 5000), false).await;
        w.check().await;
    });
}

#[test]
fn others_meet_the_rollback_after_recovery() {
    check(a_slow_rollback_after_recovery);
    let bug = Plant::SecondaryLocksForgotten;
    finds(bug, "a scan of by_v", a_slow_rollback_after_recovery);
}

/// Creates the index `by_v10` on the first shared table.
fn create_index(e: Engine) -> BoxFuture<'static, api::Result<()>> {
    Box::pin(async move {
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await?;
        let table = SHARED[0].0;
        let mut schema = trx.index_schema_create("by_v10", table).await?;
        schema.add_col("v", 10)?;
        trx.index_create(&schema).await?;
        trx.commit().await
    })
}

/// `ddl` comes to the first shared table when recovery's rollback has undone
/// the first change in it. `after` does the same to the expected tables.
fn ddl_meets_the_rollback_after_recovery(ddl: Call, after: fn(&mut Tables)) {
    Machine::run(|m| {
        let now = die_with_an_open_transaction(&m);
        let first = m.events.pause_at(|c: &ChangeUndone| c.recovered);
        m.live(async |e| {
            let stopped = first.reached().await;
            let mut w = Work::new(e.clone(), now);
            let mut call = tokio::spawn(ddl(e.clone()));
            // It may wait for the rollback, but not until its lock wait
            // times out.
            let early = timeout(Duration::from_secs(1), &mut call).await;
            drop(stopped);
            match early {
                Ok(r) => r.unwrap().unwrap(),
                Err(_) => call.await.unwrap().unwrap(),
            }
            after(&mut w.now);
            w.check().await;
            w.run(&put(200..220, 5000), false).await;
            w.check().await;
        });
    });
}

#[test]
fn a_truncate_meets_the_rollback_after_recovery() {
    ddl_meets_the_rollback_after_recovery(truncate, |now| {
        now.get_mut(SHARED[0].0).unwrap().1.clear();
    });
}

/// The build would pass over a row that an open transaction has deleted. The
/// rollback would find no entry to restore, and the row stay out of the
/// index. So it waits for the table lock of the transaction.
#[test]
fn an_index_is_built_after_the_rollback_after_recovery() {
    ddl_meets_the_rollback_after_recovery(create_index, |now| {
        apply(now, &Op::Index(SHARED[0].0.into()));
    });
}

/// A value of several pages is stored after its row, and a rollback and purge
/// free its pages one by one. A crash in between leaves the rest to recovery.
#[test]
fn a_crash_in_large_values() {
    let run = |stride, bug| {
        crash_after_each_step(
            stride,
            bug,
            async |_| {},
            async |w| {
                w.die(bug.is_none());
                w.run(&large(1..6, 100), false).await;
                // Keeps purge away.
                let view = begin(&w.e).await;
                scan(&w.e, &view, SHARED[0].0, None).await;
                w.run(&large(1..4, 200), true).await;
                w.run(&del(4..6), true).await;
                let trx = begin(&w.e).await;
                w.change(&trx, &large(1..3, 300), true).await;
                trx.rollback().await.unwrap();
                w.die(true);
                view.commit().await.unwrap();
                let srv = w.e.srv().unwrap().clone();
                let mut purger = srv.adapters.row_env().purger();
                srv.purge.run_until_idle(&mut purger).await.unwrap();
            },
        )
    };
    let trace = run(3, None).unwrap();
    assert!(trace.all::<UndoRecPurged>().count() > 4);
    let why = run(1, Some(Plant::ValueFreedFirst)).err().unwrap();
    assert!(why.contains("Corruption"), "{why}");
}

/// The undo record of a change is too big for a page (between N10). A crash
/// before the statement is undone leaves the earlier changes of the
/// transaction to recovery.
#[test]
fn a_crash_after_an_undo_record_that_is_too_big() {
    let prepare = async |w: &mut Work| {
        w.run(&put(1..20, 1000), false).await;
        create_long_row(&w.e).await;
    };
    crash_after_each_step(1, None, prepare, async |w| {
        w.die(true);
        let trx = begin(&w.e).await;
        w.change(&trx, &put(1..20, 2000), true).await;
        let r = change_long_row(&w.e, &trx, 1, 1).await;
        assert_eq!(r.unwrap_err().code(), DbErr::TooBigRecord);
        w.die(false);
        trx.rollback().await.unwrap();
    })
    .unwrap();
}

/// What a transaction does to a row while purge is at an older version of
/// it.
#[derive(Debug, Clone, Copy)]
struct Meeting {
    /// The old version was deleted, not updated.
    deleted: bool,
    /// The old values are back before purge starts, not at its stop.
    before: bool,
    /// What ends the transaction, at the stop of purge or after its end.
    end: End,
}

#[derive(Debug, Clone, Copy)]
enum End {
    Commit,
    Rollback,
    LateRollback,
}

/// Purge stops before it handles a row and after each of its changes, and
/// somebody else brings the old values of the row back.
fn purge_meets_a_change(m: Machine) {
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        let mut meetings = Vec::new();
        for deleted in [true, false] {
            for before in [true, false] {
                for end in [End::Commit, End::Rollback, End::LateRollback] {
                    meetings.push(Meeting { deleted, before, end });
                }
            }
        }
        let purge = purge_task(&m, &mut w).await;
        let mut id = 1;
        for meeting in meetings {
            let mut step = 0;
            loop {
                id += 1;
                let old = put(id..id + 1, 1000);
                w.run(&old, false).await;
                // Keeps purge away.
                let view = begin(&e).await;
                scan(&e, &view, SHARED[0].0, None).await;
                if meeting.deleted {
                    w.run(&del(id..id + 1), true).await;
                } else {
                    w.run(&put(id..id + 1, 9000), true).await;
                }
                let trx = begin(&e).await;
                if meeting.before {
                    w.change(&trx, &old, !meeting.deleted).await;
                }
                let stop = purge_stops(&m, purge, step);
                view.commit().await.unwrap();
                // It looks for work every second.
                let time = Duration::from_secs(3);
                let Ok(stopped) = timeout(time, stop).await else {
                    trx.rollback().await.unwrap();
                    break;
                };
                step += 1;
                let mut late = None;
                let mut meet = Box::pin(async {
                    if !meeting.before {
                        w.change(&trx, &old, !meeting.deleted).await;
                    }
                    match meeting.end {
                        End::Commit => w.commit(trx, &old).await,
                        End::Rollback => trx.rollback().await.unwrap(),
                        End::LateRollback => late = Some(trx),
                    }
                });
                // Purge can hold a mutex that the other one needs.
                let done = timeout(Duration::from_secs(1), &mut meet).await;
                drop(stopped);
                if done.is_err() {
                    meet.await;
                } else {
                    drop(meet);
                }
                tokio::time::sleep(time).await;
                if let Some(trx) = late {
                    trx.rollback().await.unwrap();
                }
            }
            assert!(step > 1, "{meeting:?}: only {step} steps");
        }
        w.check().await;
    });
}

/// The task that purges in the background.
async fn purge_task(m: &Machine, w: &mut Work) -> Id {
    let (tell, told) = mpsc::channel();
    let purges = m.events.pause_at(move |_: &UndoRecPurged| {
        tell.send(tokio::task::id()).unwrap();
        true
    });
    w.run(&put(1..2, 1000), false).await;
    w.run(&del(1..2), true).await;
    purges.reached().await;
    told.recv().unwrap()
}

/// Waits until `purge` is about to handle a row (`step` 0), or has made its
/// change number `step`.
async fn purge_stops(m: &Machine, purge: Id, step: usize) -> Box<dyn Any> {
    let is_purge = move || tokio::task::try_id() == Some(purge);
    if step == 0 {
        let stop = m.events.pause_at(move |_: &UndoRecPurged| is_purge());
        return Box::new(stop.reached().await);
    }
    let mut left = step;
    let stop = m.events.pause_at(move |c: &ChangesCommitted| {
        if c.lsns.is_some() && is_purge() {
            left -= 1;
        }
        left == 0
    });
    Box::new(stop.reached().await)
}

#[test]
fn others_change_what_purge_removes() {
    check(purge_meets_a_change);
    finds(Plant::PurgeTakesNewRow, "by_v has", purge_meets_a_change);
    finds(Plant::PurgeForgetsVersions, "by_v differs", purge_meets_a_change);
}

/// After a shutdown nothing changes any more.
async fn check_quiet(m: &Machine) {
    let n_changes = || {
        let trace = m.events.trace();
        let committed = trace.all::<ChangesCommitted>();
        let n = committed.filter(|c| c.lsns.is_some()).count();
        n + trace.all::<PageWritten>().count()
    };
    let before = n_changes();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(n_changes(), before, "changes after the shutdown");
}

const MODES: [ShutdownMode; 3] = [
    ShutdownMode::Normal,
    ShutdownMode::NoIbufmergePurge,
    ShutdownMode::NoBufpoolFlush,
];

/// The shutdown comes while recovery's rollback is slow. It waits.
fn a_shutdown_in_the_rollback(m: Machine) {
    for mode in MODES {
        let m = m.new_disk();
        let now = die_with_an_open_transaction(&m);
        let first = m.events.pause_at(|c: &ChangeUndone| c.recovered);
        m.live(async |e| {
            let stopped = first.reached().await;
            let mut end = tokio::spawn(e.shutdown(mode));
            let early = timeout(Duration::from_secs(60), &mut end).await;
            assert!(early.is_err(), "{mode:?} doesn't wait for the rollback");
            drop(stopped);
            end.await.unwrap().unwrap();
            check_quiet(&m).await;
        });
        m.live(async |e| Work::new(e, now).check().await);
    }
}

#[test]
fn a_shutdown_waits_for_the_rollback_after_recovery() {
    check(a_shutdown_in_the_rollback);
    let bug = Plant::RollbackNotAwaited;
    finds(bug, "doesn't wait for the rollback", a_shutdown_in_the_rollback);
}

/// The shutdown comes in the first of several batches of purge.
fn a_shutdown_in_a_purge(m: Machine) {
    const N: u32 = 100;
    let mut now = no_rows();
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        w.run(&put(1..N + 1, 1000), false).await;
        let view = begin(&e).await;
        scan(&e, &view, SHARED[0].0, None).await;
        for id in 1..=N {
            w.run(&del(id..id + 1), true).await;
        }
        view.commit().await.unwrap();
        let first = m.events.pause_at(|_: &UndoRecPurged| true);
        let stopped = first.reached().await;
        let end = tokio::spawn(e.shutdown(ShutdownMode::NoIbufmergePurge));
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(stopped);
        end.await.unwrap().unwrap();
        let n = m.events.trace().all::<UndoRecPurged>().count();
        assert!(n < N as usize / 2, "purge doesn't stop: {n} records");
        check_quiet(&m).await;
        now = w.now;
    });
    m.live(async |e| Work::new(e, now).check().await);
}

#[test]
fn a_shutdown_stops_purge_after_a_batch() {
    check(a_shutdown_in_a_purge);
    finds(Plant::PurgeNotStopped, "purge doesn't stop", a_shutdown_in_a_purge);
}

/// A transaction that keeps the schema latch and does nothing.
async fn idle_with_the_latch(e: &Engine) -> Trx {
    let idle = begin(e).await;
    idle.schema_lock_exclusive().await.unwrap();
    idle
}

/// The shutdown ends while `idle` keeps the latch, and nothing changes after
/// it, not even when the latch is free again.
async fn stop_without_the_latch(
    m: &Machine,
    e: Engine,
    mode: ShutdownMode,
    idle: Trx,
) {
    let end = timeout(Duration::from_secs(60), e.shutdown(mode)).await;
    end.expect("the shutdown waits for the latch").unwrap();
    drop(idle);
    check_quiet(m).await;
}

/// The undo records that purge has begun with, in their order.
fn purged(m: &Machine) -> Vec<(u64, u64)> {
    let trace = m.events.trace();
    trace.all::<UndoRecPurged>().map(|r| (r.trx_no, r.undo_no)).collect()
}

/// Commits rows and deletes some, whose history a view keeps from purge.
async fn deletes_for_purge(w: &mut Work) -> Trx {
    w.run(&put(1..21, 1000), false).await;
    let view = begin(&w.e).await;
    scan(&w.e, &view, SHARED[0].0, None).await;
    for id in 1..11 {
        w.run(&del(id..id + 1), true).await;
    }
    view
}

/// Purge waits for the schema latch of an idle transaction (which has
/// created a table) when the shutdown comes. The next start purges the rest.
fn a_shutdown_when_purge_waits_for_the_latch(m: Machine) {
    for mode in MODES {
        let m = m.new_disk();
        let mut now = no_rows();
        let mut at = None;
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            let view = deletes_for_purge(&mut w).await;
            let idle = idle_with_the_latch(&e).await;
            let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
            s.add_varchar_col("v", 10).unwrap();
            idle.table_create(&s).await.unwrap();
            let before = purged(&m).len();
            view.commit().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            at = purged(&m).get(before).copied();
            assert_eq!(purged(&m).len(), before + 1, "purge doesn't wait");
            stop_without_the_latch(&m, e, mode, idle).await;
            now = w.now;
        });
        let before = purged(&m).len();
        m.live(async |e| {
            Work::new(e.clone(), now).check().await;
            assert!(e.open_table("db/n", None).await.is_err());
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        let again = purged(&m).split_off(before);
        assert!(again.contains(&at.unwrap()), "{mode:?} passed {at:?} over");
    }
}

#[test]
fn a_shutdown_ends_when_purge_waits_for_the_latch() {
    check(a_shutdown_when_purge_waits_for_the_latch);
}

/// The latch gets free when purge has given up, and a normal shutdown purges
/// what is left. It begins again with the record that purge was at.
fn the_latch_gets_free_in_a_shutdown(m: Machine) {
    let mut now = no_rows();
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        let view = deletes_for_purge(&mut w).await;
        let idle = idle_with_the_latch(&e).await;
        let before = purged(&m).len();
        view.commit().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        let at = purged(&m)[before];
        let next = m.events.pause_at(|_: &UndoRecPurged| true);
        let end = tokio::spawn(e.shutdown(ShutdownMode::Normal));
        let stopped = next.reached().await;
        drop(idle);
        drop(stopped);
        end.await.unwrap().unwrap();
        let again = purged(&m).split_off(before + 1);
        assert_eq!(again.first(), Some(&at));
        assert!(again.len() >= 10, "{again:?}");
        now = w.now;
    });
    m.live(async |e| {
        Work::new(e.clone(), now).check().await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

#[test]
fn a_purge_that_gave_up_passes_no_record_over() {
    check(the_latch_gets_free_in_a_shutdown);
}

/// Purge waits for a DDL that runs when the shutdown comes. That one ends, so
/// a normal shutdown purges everything.
fn a_shutdown_when_purge_waits_for_a_ddl(m: Machine) {
    let mut now = no_rows();
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        let view = deletes_for_purge(&mut w).await;
        let trx = idle_with_the_latch(&e).await;
        let step = m.events.pause_at(|c: &ChangesCommitted| c.lsns.is_some());
        let ddl = tokio::spawn(async move {
            let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
            s.add_varchar_col("v", 10).unwrap();
            trx.table_create(&s).await.map(drop)
        });
        let stopped = step.reached().await;
        view.commit().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        let mut end = tokio::spawn(e.shutdown(ShutdownMode::Normal));
        let early = timeout(Duration::from_secs(60), &mut end).await;
        assert!(early.is_err(), "the shutdown doesn't wait for the DDL");
        drop(stopped);
        end.await.unwrap().unwrap();
        let _ = ddl.await.unwrap();
        check_quiet(&m).await;
        now = w.now;
    });
    let first = purged(&m);
    m.live(async |e| {
        Work::new(e.clone(), now).check().await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
    let again = purged(&m).split_off(first.len());
    let twice: Vec<_> = again.iter().filter(|r| first.contains(r)).collect();
    assert!(twice.is_empty(), "purge gave up at {twice:?}");
}

#[test]
fn a_normal_shutdown_purges_after_a_running_ddl() {
    check(a_shutdown_when_purge_waits_for_a_ddl);
}

/// The file of a dropped table waits for a cursor and then for the latch. The
/// next start deletes it.
fn a_shutdown_when_a_drop_waits_for_the_latch(m: Machine) {
    for mode in MODES {
        let m = m.new_disk();
        let table = SHARED[0].0;
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(1..21, 1000), false).await;
            let cur = e.open_table(table, None).await.unwrap();
            let trx = idle_with_the_latch(&e).await;
            trx.table_drop(table).await.unwrap();
            // Without the latch, the commit can't take the table out of the
            // cache.
            trx.schema_unlock().await.unwrap();
            trx.commit().await.unwrap();
            let dict = e.srv().unwrap().dict.clone();
            assert!(dict.has_dropped_indexes());
            let idle = idle_with_the_latch(&e).await;
            drop(cur);
            tokio::time::sleep(Duration::from_secs(5)).await;
            stop_without_the_latch(&m, e, mode, idle).await;
        });
        m.live(async |e| {
            let r = e.open_table(table, None).await.map(drop);
            assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert!(!e.srv().unwrap().dict.has_dropped_indexes());
            let file = format!("{table}.ibd");
            assert!(!m.disk.files().keys().any(|f| f.ends_with(&file)));
        });
    }
}

#[test]
fn a_shutdown_ends_when_a_drop_waits_for_the_latch() {
    check(a_shutdown_when_a_drop_waits_for_the_latch);
}

/// The rollback after recovery waits for the latch.
fn a_shutdown_when_recovery_waits_for_the_latch(m: Machine) {
    for mode in MODES {
        let m = m.new_disk();
        let now = die_with_an_open_transaction(&m);
        let first = m.events.pause_at(|c: &ChangeUndone| c.recovered);
        m.live(async |e| {
            let stopped = first.reached().await;
            let idle = idle_with_the_latch(&e).await;
            drop(stopped);
            tokio::time::sleep(Duration::from_secs(5)).await;
            stop_without_the_latch(&m, e, mode, idle).await;
        });
        m.live(async |e| Work::new(e, now).check().await);
    }
}

#[test]
fn a_shutdown_ends_when_recovery_waits_for_the_latch() {
    check(a_shutdown_when_recovery_waits_for_the_latch);
}

/// The rollback of a dropped handle waits for the latch, also to undo a DDL
/// whose latch was given back.
fn a_shutdown_when_a_rollback_waits_for_the_latch(m: Machine) {
    for (mode, ddl) in MODES.into_iter().flat_map(|m| [(m, false), (m, true)])
    {
        let m = m.new_disk();
        let mut now = no_rows();
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(1..21, 1000), false).await;
            let trx = begin(&e).await;
            w.change(&trx, &put(1..5, 2000), true).await;
            w.change(&trx, &put(30..34, 2000), false).await;
            if ddl {
                trx.schema_lock_exclusive().await.unwrap();
                trx.table_rename(SHARED[1].0, "db/renamed").await.unwrap();
                trx.schema_unlock().await.unwrap();
            }
            // After a DDL nobody else gets the X latch.
            let idle = if ddl {
                let idle = begin(&e).await;
                idle.schema_lock_shared().await.unwrap();
                idle
            } else {
                idle_with_the_latch(&e).await
            };
            drop(trx);
            tokio::time::sleep(Duration::from_secs(5)).await;
            stop_without_the_latch(&m, e, mode, idle).await;
            now = w.now;
        });
        m.live(async |e| Work::new(e, now).check().await);
    }
}

#[test]
fn a_shutdown_ends_when_a_rollback_waits_for_the_latch() {
    check(a_shutdown_when_a_rollback_waits_for_the_latch);
}

/// The second shared table gets a foreign key to the first one, with
/// `ON DELETE CASCADE`.
async fn add_foreign_key(e: &Engine) {
    let trx = idle_with_the_latch(e).await;
    let srv = e.srv().unwrap();
    let ops = SrvDdl::new(srv, trx.itrx().unwrap()).await.unwrap();
    let taken = trx.take_latch();
    let mut spec = ForeignKeySpec::new(&["id"], SHARED[0].0, &["id"]);
    spec.on_delete = FkAction::Cascade;
    ops.ddl()
        .add_foreign_constraints(
            taken.get().unwrap(),
            &ops.dtrx,
            SHARED[1].0.as_bytes(),
            &[spec],
        )
        .await
        .unwrap();
    drop(taken);
    drop(ops);
    trx.commit().await.unwrap();
}

/// A statement waits for the latch before a foreign key check: the insert of
/// a child or the delete of a parent. Or it does so after the first cascade,
/// where it lets others at the latch.
fn a_shutdown_when_a_check_waits_for_the_latch(m: Machine) {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum At {
        Insert,
        Delete,
        Cascade,
    }
    for at in [At::Insert, At::Delete, At::Cascade] {
        let m = m.new_disk();
        let mut now = no_rows();
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            add_foreign_key(&e).await;
            w.run(&put(1..3, 1000), false).await;
            let child = Op::Put(SHARED[1].0.into(), 1, (1000, 1));
            w.run(&[child], false).await;
            let (opened, open) = tokio::sync::oneshot::channel();
            let (go, start) = tokio::sync::oneshot::channel();
            let e2 = e.clone();
            let statement = tokio::spawn(async move {
                let trx = begin(&e2).await;
                let table = SHARED[usize::from(at == At::Insert)].0;
                let mut c = e2.open_table(table, Some(&trx)).await.unwrap();
                c.lock(LckMode::Ix).await.unwrap();
                let mut row = c.clust_read_tuple_create();
                row.write_u32(0, 2).unwrap();
                row.col_set_value(1, Some(&v_of(1000))).unwrap();
                if at != At::Insert {
                    c.set_lock_mode(LckMode::X).await.unwrap();
                    c.first().await.unwrap();
                }
                opened.send(()).unwrap();
                start.await.unwrap();
                match at {
                    At::Insert => c.insert_row(&row).await,
                    _ => c.delete_row().await,
                }
            });
            open.await.unwrap();
            let idle = if at == At::Cascade {
                let dict = e.srv().unwrap().dict.clone();
                let first = m.events.pause_at(move |c: &ChangesCommitted| {
                    c.lsns.is_some() && dict.is_operation_latched()
                });
                go.send(()).unwrap();
                let stopped = first.reached().await;
                let e2 = e.clone();
                let idle =
                    tokio::spawn(
                        async move { idle_with_the_latch(&e2).await },
                    );
                tokio::time::sleep(Duration::from_secs(1)).await;
                assert!(!idle.is_finished(), "the check has no latch");
                drop(stopped);
                idle.await.unwrap()
            } else {
                let idle = idle_with_the_latch(&e).await;
                go.send(()).unwrap();
                idle
            };
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert!(!statement.is_finished(), "{at:?} doesn't wait");
            let mode = ShutdownMode::Normal;
            stop_without_the_latch(&m, e, mode, idle).await;
            let err = statement.await.unwrap().unwrap_err();
            assert_eq!(err.code(), DbErr::Interrupted, "{at:?}");
            now = w.now;
        });
        m.live(async |e| Work::new(e, now).check().await);
    }
}

#[test]
fn a_shutdown_ends_when_a_check_waits_for_the_latch() {
    check(a_shutdown_when_a_check_waits_for_the_latch);
}

pub(super) async fn checkpoint(e: Engine) -> Result<(), innodb0types::DbErr> {
    let srv = e.srv().unwrap();
    srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await
}

/// Renames the first shared table, and commits.
async fn rename(e: Engine) {
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename(SHARED[0].0, "db/renamed").await.unwrap();
    trx.commit().await.unwrap();
}

/// Row 1 of the renamed table.
async fn renamed_row(e: &Engine) -> u64 {
    let trx = begin(e).await;
    let rows = scan(e, &trx, "db/renamed", None).await;
    trx.commit().await.unwrap();
    rows[&1]
}

/// Commits row 1, writes it to its file, and changes a column that no index
/// has. So only one page of the table is dirty. Returns the row.
async fn one_dirty_page(e: &Engine) -> u64 {
    let table = SHARED[0].0;
    let mut w = Work::new(e.clone(), no_rows());
    w.run(&[Op::Put(table.into(), 1, (1, 1))], false).await;
    checkpoint(e.clone()).await.unwrap();
    w.run(&[Op::Put(table.into(), 1, (1, 2))], true).await;
    as_found(&w.now)[table].1[&1]
}

pub(super) fn is_ibd(file: &Path) -> bool {
    file.extension().is_some_and(|e| e == "ibd")
}

/// The power fails before the commit of a rename, and nothing about it is in
/// the log yet (tables C6). The table is there under the old
/// name.
#[test]
fn a_power_failure_before_a_rename_is_in_the_log() {
    Machine::run(|m| {
        let (mut row, mut id) = (0, 0);
        let file = |e: &Engine, id| {
            let fil = &e.srv().unwrap().fil;
            fil.space_get_by_id(id).unwrap().name.clone()
        };
        m.live(async |e| {
            row = one_dirty_page(&e).await;
            let srv = e.srv().unwrap();
            let table = e.table_get_id(SHARED[0].0).await.unwrap().0;
            id = srv.row_table(table).unwrap().dict.space;
            let flushed = srv.log.subscribe_flushed();
            let before = *flushed.borrow();
            let trx = begin(&e).await;
            trx.schema_lock_exclusive().await.unwrap();
            trx.table_rename(SHARED[0].0, "db/renamed").await.unwrap();
            assert_eq!(*flushed.borrow(), before);
            m.disk.cut_power();
        });
        m.live(async |e| {
            let name = format!("{}.ibd", SHARED[0].0);
            assert!(file(&e, id).ends_with(&name));
            assert!(e.open_table("db/renamed", None).await.is_err());
            let trx = begin(&e).await;
            let rows = scan(&e, &trx, SHARED[0].0, None).await;
            trx.commit().await.unwrap();
            assert_eq!(rows[&1], row);
        });
    });
}

/// A page write is asked for before a rename, and ends after it, if the
/// rename doesn't wait. If the rename had synced the file before the write
/// reached it, nobody would sync it again, and the checkpoint would lose the
/// page.
#[test]
fn a_rename_during_a_page_write() {
    Machine::run(|m| {
        let mut row = 0;
        m.live(async |e| {
            row = one_dirty_page(&e).await;
            let asked = m.events.pause_at(|w: &WriteAsked| is_ibd(&w.file));
            let writer = tokio::spawn(checkpoint(e.clone()));
            let asked = asked.reached().await;
            let synced = m.events.pause_at(|s: &FileSynced| is_ibd(&s.file));
            let renamer = tokio::spawn(rename(e.clone()));
            let synced = timeout(Duration::from_secs(1), synced.reached());
            let synced = synced.await;
            let written = m.events.pause_at(|w: &DiskWrite| is_ibd(&w.file));
            drop(asked);
            let written = written.reached().await;
            drop(synced);
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(written);
            renamer.await.unwrap();
            writer.await.unwrap().unwrap();
            checkpoint(e).await.unwrap();
            m.disk.cut_power();
        });
        m.live(async |e| assert_eq!(renamed_row(&e).await, row));
    });
}

/// A page is written between the rename of the file and that of the space.
#[test]
fn a_page_write_during_a_rename() {
    Machine::run(|m| {
        let mut row = 0;
        m.live(async |e| {
            row = one_dirty_page(&e).await;
            let renamed = m.events.pause_at(|_: &FileRenamed| true);
            let renamer = tokio::spawn(rename(e.clone()));
            let renamed = renamed.reached().await;
            let writer = tokio::spawn(checkpoint(e.clone()));
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(renamed);
            renamer.await.unwrap();
            writer.await.unwrap().unwrap();
            m.disk.cut_power();
        });
        m.live(async |e| assert_eq!(renamed_row(&e).await, row));
    });
}

/// The file of a dropped table is deleted while it gets a new name, which
/// happens after the commit of the rename (tables B10). The deletion waits, and
/// then finds the file.
#[test]
fn a_deletion_during_a_rename() {
    Machine::run(|m| {
        m.live(async |e| {
            let table = e.table_get_id(SHARED[0].0).await.unwrap().0;
            let srv = e.srv().unwrap().clone();
            let id = srv.row_table(table).unwrap().dict.space;
            let renamed = m.events.pause_at(|_: &FileRenamed| true);
            let renamer = tokio::spawn(rename(e));
            let renamed = renamed.reached().await;
            // Without the rest of the drop, which could wait before this.
            let deleter = tokio::spawn(async move {
                srv.fil.delete_tablespace(id).await.unwrap()
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(renamed);
            renamer.await.unwrap();
            assert!(deleter.await.unwrap().ends_with("db/renamed.ibd"));
            let files = m.disk.files();
            assert!(!files.keys().any(|f| f.ends_with("db/renamed.ibd")));
            m.disk.cut_power();
        });
    });
}

/// A table is dropped while a batch writes its pages: to the doublewrite
/// buffer, or if `home`, to their places. The checkpoint goes on without them,
/// and so does the next one.
fn a_drop_meets_a_write(m: Machine, home: bool) {
    let table = SHARED[0].0;
    let mut now = no_rows();
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        w.run(&put(1..100, 1000), false).await;
        let asked = m.events.pause_at(move |w: &WriteAsked| match home {
            true => is_ibd(&w.file),
            false => name_is(&w.file, "ibdata"),
        });
        let writer = tokio::spawn(checkpoint(e.clone()));
        let asked = asked.reached().await;
        let its_engine = e.clone();
        let dropper = tokio::spawn(async move {
            let trx = begin(&its_engine).await;
            trx.schema_lock_exclusive().await.unwrap();
            trx.table_drop(table).await.unwrap();
            trx.commit().await.unwrap();
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(asked);
        dropper.await.unwrap();
        writer.await.unwrap().unwrap();
        // The other table still works.
        let op = Op::Put(SHARED[1].0.into(), 1, (1, 0));
        w.run(&[op], false).await;
        checkpoint(e).await.unwrap();
        now = w.now;
        m.disk.cut_power();
    });
    m.live(async |e| {
        assert!(e.open_table(table, None).await.is_err());
        let trx = begin(&e).await;
        let other = SHARED[1].0;
        let rows = scan(&e, &trx, other, None).await;
        trx.commit().await.unwrap();
        assert!(rows == as_found(&now)[other].1);
    });
}

#[test]
fn a_drop_during_a_page_write() {
    check(|m| a_drop_meets_a_write(m, true));
    check(|m| a_drop_meets_a_write(m, false));
    // The writes to their places begin together, before the drop.
    finds(Plant::DropDuringWrite, "TablespaceDeleted", |m| {
        a_drop_meets_a_write(m, false)
    });
}

/// A call that changes something and needs no transaction of the user.
type Call = fn(Engine) -> BoxFuture<'static, api::Result<()>>;

fn drop_database(e: Engine) -> BoxFuture<'static, api::Result<()>> {
    Box::pin(async move { e.database_drop("db").await })
}

fn truncate(e: Engine) -> BoxFuture<'static, api::Result<()>> {
    Box::pin(async move { e.table_truncate(SHARED[0].0).await.map(drop) })
}

fn trim(e: Engine) -> BoxFuture<'static, api::Result<()>> {
    Box::pin(async move {
        let now = e.current_lsn()?;
        e.trim_history(now).await.map(drop)
    })
}

/// Commits rows in both tables, and changes that only [`trim`] purges.
async fn rows_with_history(e: &Engine) -> Tables {
    let mut w = Work::new(e.clone(), no_rows());
    e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
    for (table, _) in SHARED {
        let op = |v| (1..21).map(move |id| Op::Put(table.into(), id, (v, 1)));
        w.run(&op(1000).collect::<Vec<_>>(), false).await;
        w.run(&op(2000).collect::<Vec<_>>(), true).await;
    }
    w.run(&del(1..11), true).await;
    w.now
}

/// The tables after `call`, which has returned Ok.
fn after_call(call: Call, now: &Tables) -> Tables {
    let mut now = now.clone();
    if std::ptr::fn_addr_eq(call, drop_database as Call) {
        now.clear();
    } else if std::ptr::fn_addr_eq(call, truncate as Call) {
        now.get_mut(SHARED[0].0).unwrap().1.clear();
    }
    now
}

/// The shutdown comes after some change of a call without a transaction. It
/// waits for the call, and both have their effect.
fn a_shutdown_in_a_call(m: Machine) {
    for call in [drop_database as Call, truncate, trim] {
        for step in (1..4).chain((4..).step_by(15)) {
            let m = m.new_disk();
            let mut now = None;
            m.live(async |e| {
                let before = rows_with_history(&e).await;
                let start = e.current_lsn().unwrap();
                let mut left = step;
                let pause = m.events.pause_at(move |c: &ChangesCommitted| {
                    if c.lsns.is_some_and(|(_, end)| end > start) {
                        left -= 1;
                    }
                    left == 0
                });
                let mut user = tokio::spawn(call(e.clone()));
                let stopped = tokio::select! {
                    biased;
                    stopped = pause.reached() => stopped,
                    r = &mut user => return r.unwrap().unwrap(),
                };
                let mode = MODES[step % MODES.len()];
                let mut end = tokio::spawn(e.shutdown(mode));
                let early = timeout(Duration::from_secs(60), &mut end).await;
                assert!(early.is_err(), "{mode:?} doesn't wait at {step}");
                drop(stopped);
                end.await.unwrap().unwrap();
                now = Some(match user.await.unwrap() {
                    Ok(()) => after_call(call, &before),
                    Err(e) => {
                        // `Error` if the engine is down already.
                        let ends = [DbErr::Interrupted, DbErr::Error];
                        assert!(ends.contains(&e.code()), "{e}");
                        before
                    }
                });
                check_quiet(&m).await;
            });
            // The call has fewer steps.
            let Some(now) = now else {
                assert!(step > 3, "only {step} steps");
                break;
            };
            m.live(async |e| {
                if !now.is_empty() {
                    return Work::new(e, now).check().await;
                }
                for (table, _) in SHARED {
                    let r = e.open_table(table, None).await;
                    assert_eq!(r.err().unwrap(), DbErr::TableNotFound);
                }
            });
        }
    }
}

#[test]
fn a_shutdown_waits_for_calls_without_a_transaction() {
    check(a_shutdown_in_a_call);
}

/// A statement goes on while the shutdown works.
fn a_statement_meets_a_shutdown(m: Machine) {
    m.live(async |e| {
        let trx = begin(&e).await;
        let step = m.events.pause_at(|c: &ChangesCommitted| c.lsns.is_some());
        let e2 = e.clone();
        let user = tokio::spawn(async move {
            for op in put(1..4, 1000) {
                dml(&e2, &trx, &op, false).await?;
            }
            Ok::<_, api::Error>(())
        });
        let stopped = step.reached().await;
        let end = tokio::spawn(e.shutdown(ShutdownMode::NoIbufmergePurge));
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(stopped);
        end.await.unwrap().unwrap();
        let _ = user.await.unwrap();
    });
}

#[test]
fn a_rule_finds_a_call_that_a_shutdown_does_not_know() {
    check(a_statement_meets_a_shutdown);
    let bug = Plant::StatementsNotAwaited;
    let why = "a call changes something";
    finds(bug, why, a_statement_meets_a_shutdown);
}

/// Such a call waits for a transaction with the schema latch when the shutdown
/// comes. It gives up, and has changed nothing.
fn a_shutdown_when_a_call_waits(m: Machine) {
    for (call, purge) in [
        (drop_database as Call, false),
        (trim, false),
        // It waits for the end of the batch of the background purge, which
        // waits for the latch.
        (trim, true),
    ] {
        for mode in MODES {
            let m = m.new_disk();
            let mut now = no_rows();
            m.live(async |e| {
                now = rows_with_history(&e).await;
                let long = api::CfgValue::Ulint(100);
                e.cfg_set("lock_wait_timeout", long).unwrap();
                let idle = begin(&e).await;
                idle.schema_lock_exclusive().await.unwrap();
                if purge {
                    e.set_history_retention(HistoryRetention::None).unwrap();
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                let user = tokio::spawn(call(e.clone()));
                tokio::time::sleep(Duration::from_secs(5)).await;
                assert!(!user.is_finished(), "the call doesn't wait");
                stop_without_the_latch(&m, e, mode, idle).await;
                let err = user.await.unwrap().unwrap_err();
                let waits = [DbErr::Interrupted, DbErr::Error];
                assert!(waits.contains(&err.code()), "{err}");
            });
            m.live(async |e| Work::new(e, now).check().await);
        }
    }
}

#[test]
fn a_shutdown_ends_when_a_call_waits() {
    check(a_shutdown_when_a_call_waits);
}

/// The shutdown comes after a change of a transaction, in the middle of a
/// statement or of the commit. It waits for that call, and the next one
/// gets an error.
fn a_shutdown_in_a_transaction(m: Machine) {
    let mut n_committed = 0;
    let mut n_refused = 0;
    for (i, mode) in MODES.into_iter().enumerate() {
        for step in (i + 1..).step_by(MODES.len()) {
            let m = m.new_disk();
            let mut now = None;
            m.live(async |e| {
                let mut w = Work::new(e.clone(), no_rows());
                w.run(&put(1..21, 1000), false).await;
                let ops = [put(1..4, 2000), put(30..34, 2000)].concat();
                let start = e.current_lsn().unwrap();
                let mut left = step;
                let pause = m.events.pause_at(move |c: &ChangesCommitted| {
                    if c.lsns.is_some_and(|(_, end)| end > start) {
                        left -= 1;
                    }
                    left == 0
                });
                let (e2, ops2) = (e.clone(), ops.clone());
                let mut user = tokio::spawn(async move {
                    let trx = begin(&e2).await;
                    for (i, op) in ops2.iter().enumerate() {
                        dml_by(&e2, &trx, op, i < 3, true).await?;
                    }
                    trx.commit().await
                });
                let stopped = tokio::select! {
                    biased;
                    stopped = pause.reached() => stopped,
                    r = &mut user => return r.unwrap().unwrap(),
                };
                let mut end = tokio::spawn(e.shutdown(mode));
                let early = timeout(Duration::from_secs(60), &mut end).await;
                assert!(early.is_err(), "{mode:?} doesn't wait at {step}");
                drop(stopped);
                end.await.unwrap().unwrap();
                match user.await.unwrap() {
                    Ok(()) => {
                        ops.iter().for_each(|op| apply(&mut w.now, op));
                        n_committed += 1;
                    }
                    Err(e) => {
                        assert_eq!(e.code(), DbErr::Error);
                        n_refused += 1;
                    }
                }
                check_quiet(&m).await;
                now = Some(w.now);
            });
            // The transaction has fewer steps.
            let Some(now) = now else { break };
            m.live(async |e| Work::new(e, now).check().await);
        }
    }
    assert!(n_committed > 0 && n_refused > 0);
}

#[test]
fn a_shutdown_waits_for_running_calls() {
    check(a_shutdown_in_a_transaction);
    let bug = Plant::StatementsNotAwaited;
    finds(bug, "doesn't wait at", a_shutdown_in_a_transaction);
}

/// Calls wait for a row and for a table, whose transaction does nothing. It
/// has the schema latch, too, which one of the calls had before its wait.
fn a_shutdown_in_a_lock_wait(m: Machine) {
    let mut now = no_rows();
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        w.run(&put(1..5, 1000), false).await;
        let idle = begin(&e).await;
        w.change(&idle, &put(1..2, 2000), true).await;
        let (e1, e2, e3) = (e.clone(), e.clone(), e.clone());
        let change = tokio::spawn(async move {
            let trx = begin(&e1).await;
            trx.schema_lock_shared().await.unwrap();
            dml(&e1, &trx, &put(1..2, 3000)[0], true).await
        });
        let read = tokio::spawn(async move {
            let trx = begin(&e2).await;
            let mut c = e2.open_table(SHARED[0].0, Some(&trx)).await.unwrap();
            c.set_lock_mode(LckMode::S).await.unwrap();
            c.first().await
        });
        let table = e.table_get_id(SHARED[0].0).await.unwrap();
        let lock = tokio::spawn(async move {
            let trx = begin(&e3).await;
            trx.lock_table_wait(table.0, LockMode::X).await
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        idle.schema_lock_exclusive().await.unwrap();
        let end = e.shutdown(ShutdownMode::Normal);
        let end = timeout(Duration::from_secs(5), end).await;
        end.expect("the shutdown waits for a lock").unwrap();
        for call in [change, read, lock] {
            let err = call.await.unwrap().unwrap_err();
            assert_eq!(err.code(), DbErr::Interrupted);
        }
        check_quiet(&m).await;
        drop(idle);
        now = w.now;
    });
    m.live(async |e| Work::new(e, now).check().await);
}

#[test]
fn a_shutdown_ends_lock_waits() {
    check(a_shutdown_in_a_lock_wait);
}

/// The handle of a transaction is dropped where there is no runtime, and
/// the shutdown comes during its rollback.
fn a_shutdown_after_a_dropped_handle(m: Machine) {
    for mode in MODES {
        let m = m.new_disk();
        let mut now = no_rows();
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(1..21, 1000), false).await;
            let trx = begin(&e).await;
            w.change(&trx, &put(1..5, 2000), true).await;
            w.change(&trx, &put(30..34, 2000), false).await;
            let first = m.events.pause_at(|c: &ChangeUndone| !c.recovered);
            std::thread::spawn(move || drop(trx)).join().unwrap();
            let stopped = first.reached().await;
            let mut end = tokio::spawn(e.shutdown(mode));
            let early = timeout(Duration::from_secs(60), &mut end).await;
            assert!(early.is_err(), "{mode:?} doesn't wait for the rollback");
            drop(stopped);
            end.await.unwrap().unwrap();
            check_quiet(&m).await;
            now = w.now;
        });
        m.live(async |e| Work::new(e, now).check().await);
    }
}

#[test]
fn a_shutdown_waits_for_the_rollback_of_a_dropped_handle() {
    check(a_shutdown_after_a_dropped_handle);
    let bug = Plant::StatementsNotAwaited;
    let why = "doesn't wait for the rollback";
    finds(bug, why, a_shutdown_after_a_dropped_handle);
}

/// The write of a transaction id to the header hangs while others go on.
/// After a crash, none of their ids is given out again.
#[test]
fn a_slow_write_of_the_transaction_id() {
    check(|m| {
        let mut last = 0;
        m.live(async |e| {
            let trx_sys = e.srv().unwrap().trx_sys.clone();
            let first = trx_sys.max_trx_id();
            let _slow = trx_sys.shared.flush_lock.lock().await;
            let mut n_blocked = 0;
            for id in 1..1000 {
                let e = e.clone();
                let one = async {
                    let trx = begin(&e).await;
                    dml(&e, &trx, &put(id..id + 1, 0)[0], false)
                        .await
                        .unwrap();
                    let trx_id = trx.itrx().unwrap().id();
                    trx.commit().await.unwrap();
                    trx_id
                };
                match timeout(Duration::from_secs(1), one).await {
                    Ok(trx_id) => last = trx_id,
                    Err(_) => n_blocked += 1,
                }
                if n_blocked == 10 {
                    break;
                }
            }
            assert!(n_blocked > 0 && last > first + 256);
            m.disk.cut_power();
            std::future::pending().await
        });
        m.live(async |e| {
            let next = e.srv().unwrap().trx_sys.max_trx_id();
            assert!(next > last, "{next} is given out after {last}");
        });
    });
}

/// Many inserts into a table without a primary key wait for the table at
/// once. After a crash, neither their row ids nor the id of the table are given
/// out again.
#[test]
fn many_inserts_that_need_a_row_id() {
    const N: u32 = 600;
    async fn insert(e: Engine, v: u32) {
        let trx = begin(&e).await;
        let mut c = e.open_table("t/no_key", Some(&trx)).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, v).unwrap();
        c.insert_row(&row).await.unwrap();
        drop(c);
        trx.commit().await.unwrap();
    }
    async fn create(e: &Engine, name: &str) -> TableId {
        let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
        let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
        s.add_col("v", ColType::Int, attr, 0, 4).unwrap();
        let trx = begin(e).await;
        trx.schema_lock_exclusive().await.unwrap();
        let table = trx.table_create(&s).await.unwrap();
        trx.commit().await.unwrap();
        table
    }
    check(|m| {
        let mut next = 0;
        let mut last = None;
        m.live(async |e| {
            e.database_create("t").await.unwrap();
            let table = create(&e, "t/no_key").await;
            last = Some(table.0);
            let owner = begin(&e).await;
            owner.lock_table_wait(table.0, LockMode::X).await.unwrap();
            let users: Vec<_> =
                (0..N).map(|v| tokio::spawn(insert(e.clone(), v))).collect();
            tokio::time::sleep(Duration::from_secs(1)).await;
            owner.commit().await.unwrap();
            for user in users {
                user.await.unwrap();
            }
            next = e.srv().unwrap().adapters.row_env().row_ids.peek();
            m.disk.cut_power();
            std::future::pending().await
        });
        m.live(async |e| {
            let now = e.srv().unwrap().adapters.row_env().row_ids.peek();
            assert!(now >= next, "{now} is given out, but {next} was next");
            let id = create(&e, "t/another").await.0;
            assert!(Some(id) > last, "table id {id} is given out twice");
        });
    });
}

/// The length of a value that is larger than the whole log, which has 4 MB.
const LARGE: usize = 5 << 20;

/// `len` bytes that zlib can't compress.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 32) as u8
    };
    (0..len).map(|_| next()).collect()
}

/// The table `db/two` with the values `a` and `b`.
async fn create_two(e: &Engine) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/two", TblFmt::Compact, 0).unwrap();
    let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
    s.add_col("id", ColType::Int, attr, 0, 4).unwrap();
    s.add_blob_col("a").unwrap();
    s.add_blob_col("b").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// What is done to a row of `db/two`. The values are `noise` with a seed and
/// a length.
#[derive(Debug, Clone, Copy)]
enum Two {
    Insert(u32, [(u64, usize); 2]),
    Update(u32, [(u64, usize); 2]),
    /// The row gets another key and keeps its values.
    Move(u32, u32),
    Delete(u32),
}

impl Two {
    async fn run(self, e: &Engine, trx: &Trx) {
        let mut c = e.open_table("db/two", Some(trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        c.set_lock_mode(LckMode::X).await.unwrap();
        let mut new = c.clust_read_tuple_create();
        if let Two::Insert(id, values) | Two::Update(id, values) = self {
            new.write_u32(0, id).unwrap();
            for (i, (seed, len)) in values.into_iter().enumerate() {
                let value = noise(seed, len);
                new.col_set_value(1 + i, Some(&value)).unwrap();
            }
        }
        let (Two::Insert(id, _)
        | Two::Update(id, _)
        | Two::Move(id, _)
        | Two::Delete(id)) = self;
        if let Two::Insert(..) = self {
            return c.insert_row(&new).await.unwrap();
        }
        let mut old = c.clust_read_tuple_create();
        c.first().await.unwrap();
        c.read_row(&mut old).await.unwrap();
        while old.read_u32(0).unwrap() != Some(id) {
            c.next().await.unwrap();
            c.read_row(&mut old).await.unwrap();
        }
        match self {
            Two::Delete(_) => c.delete_row().await.unwrap(),
            Two::Move(_, id) => {
                new.write_u32(0, id).unwrap();
                for i in 1..3 {
                    let value = old.col_get_value(i).unwrap();
                    new.col_set_value(i, value).unwrap();
                }
                c.update_row(&old, &new).await.unwrap();
            }
            _ => c.update_row(&old, &new).await.unwrap(),
        }
    }
}

/// Purges, and checks that `db/two` has these rows, and no page that belongs to
/// none of them.
async fn check_two(e: &Engine, rows: &[(u32, [(u64, usize); 2])]) {
    let srv = e.srv().unwrap();
    srv.wait_for_recovered_rollback().await.unwrap();
    let env = srv.adapters.row_env();
    srv.purge.run_until_idle(&mut env.purger()).await.unwrap();
    let id = e.table_get_id("db/two").await.unwrap();
    let table = env.table(id.0).unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    validate_extern_pages(&mut io, &table).await;
    drop(io);

    let trx = begin(e).await;
    {
        let mut c = e.open_table("db/two", Some(&trx)).await.unwrap();
        let mut there = c.first().await;
        for (id, values) in rows {
            there.unwrap();
            let mut row = c.clust_read_tuple_create();
            c.read_row(&mut row).await.unwrap();
            assert_eq!(row.read_u32(0).unwrap(), Some(*id));
            for (i, (seed, len)) in values.iter().enumerate() {
                let found = row.col_get_value(1 + i).unwrap().unwrap();
                let is_same = found == noise(*seed, *len);
                assert!(is_same, "row {id}, value {i}");
            }
            there = c.next().await;
        }
        assert!(there.is_err(), "there are more rows");
    }
    trx.commit().await.unwrap();
}

/// The long values of a row can be larger than the log, one of them or all
/// together, because each of their pages has its own room in the log. Rows
/// that others commit meanwhile survive the crash at the end, and no log that
/// recovery needs is overwritten (trees I9).
#[test]
fn values_can_be_larger_than_the_log() {
    Machine::run(|m| {
        let small = (9, 1);
        let first = [(1, LARGE), small];
        // Each of them alone would fit.
        let both = [(2, LARGE / 2), (3, LARGE / 2)];
        let mut now = no_rows();
        m.live(async |e| {
            e.database_create("db").await.unwrap();
            create_two(&e).await;
            let trx = begin(&e).await;
            let start = e.current_lsn().unwrap();
            let mut w = Work::new(e.clone(), no_rows());
            let ops = put(1..200, 1000);
            tokio::join!(
                Two::Insert(1, first).run(&e, &trx),
                w.run(&ops, false),
            );
            now = w.now;
            assert!(e.current_lsn().unwrap() - start > LARGE as u64);
            Two::Insert(2, both).run(&e, &trx).await;
            trx.commit().await.unwrap();
            check_two(&e, &[(1, first), (2, both)]).await;

            // All of it is undone.
            let trx = begin(&e).await;
            Two::Insert(3, first).run(&e, &trx).await;
            Two::Update(1, both).run(&e, &trx).await;
            Two::Move(2, 4).run(&e, &trx).await;
            Two::Delete(1).run(&e, &trx).await;
            trx.rollback().await.unwrap();
            check_two(&e, &[(1, first), (2, both)]).await;

            let trx = begin(&e).await;
            Two::Update(1, both).run(&e, &trx).await;
            Two::Move(2, 4).run(&e, &trx).await;
            trx.commit().await.unwrap();
            check_two(&e, &[(1, both), (4, both)]).await;
            m.disk.cut_power();
        });
        m.live(async |e| {
            check_two(&e, &[(1, both), (4, both)]).await;
            let trx = begin(&e).await;
            Two::Delete(1).run(&e, &trx).await;
            Two::Delete(4).run(&e, &trx).await;
            trx.commit().await.unwrap();
            check_two(&e, &[]).await;
            let found = recovered(e).await.unwrap();
            let want = as_found(&now);
            assert!(found == want, "{}", difference(&want, &found));
        });
        test0rules::check(&m.events.trace());
    });
}

/// What the power failure cuts off.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Cut {
    Insert,
    Update,
    UndoInsert,
    UndoUpdate,
    /// Of the old value after an update.
    Purge,
}

/// The power fails at the beginning, in the middle or near the end of the work
/// on a value that is larger than the log. The next start undoes the
/// change, or purges the rest, and no page is left over.
#[rstest]
fn the_power_fails_in_a_value_larger_than_the_log(
    #[values(
        Cut::Insert,
        Cut::Update,
        Cut::UndoInsert,
        Cut::UndoUpdate,
        Cut::Purge
    )]
    cut: Cut,
) {
    // One step for each.
    let n_pages = LARGE / UNIV_PAGE_SIZE;
    for n_steps in [3, n_pages / 2, n_pages - 3] {
        Machine::run(|m| {
            let old = [(1, LARGE), (9, 1)];
            let new = [(2, LARGE), (9, 1)];
            m.live(async |e| {
                e.database_create("db").await.unwrap();
                create_two(&e).await;
                let trx = begin(&e).await;
                Two::Insert(1, old).run(&e, &trx).await;
                trx.commit().await.unwrap();

                let trx = begin(&e).await;
                let change = match cut {
                    Cut::Insert | Cut::UndoInsert => Two::Insert(2, new),
                    _ => Two::Update(1, new),
                };
                let is_first = matches!(cut, Cut::Insert | Cut::Update);
                if !is_first {
                    change.run(&e, &trx).await;
                }
                let srv = e.srv().unwrap().clone();
                let work = async {
                    match cut {
                        Cut::Insert | Cut::Update => {
                            change.run(&e, &trx).await
                        }
                        Cut::UndoInsert | Cut::UndoUpdate => {
                            trx.rollback().await.unwrap()
                        }
                        Cut::Purge => {
                            trx.commit().await.unwrap();
                            let env = srv.adapters.row_env();
                            let purge = &srv.purge;
                            let mut purger = env.purger();
                            purge.run_until_idle(&mut purger).await.unwrap();
                        }
                    }
                };
                let mut left = n_steps;
                let stopped =
                    m.events.pause_at(move |c: &ChangesCommitted| {
                        left -= usize::from(c.lsns.is_some());
                        left == 0
                    });
                tokio::select! {
                    stopped = stopped.reached() => {
                        // So that recovery sees all that was done.
                        let up_to = stopped.lsns.unwrap().1;
                        srv.log.flush_up_to(up_to).await.unwrap();
                        m.disk.cut_power();
                    }
                    () = work => panic!("it has fewer than {n_steps} steps"),
                }
            });
            m.live(async |e| {
                let row = if cut == Cut::Purge { new } else { old };
                check_two(&e, &[(1, row)]).await;
            });
            test0rules::check(&m.events.trace());
        });
    }
}

/// Inserts a row with a value that is larger than the log, and commits.
async fn insert_large(e: Engine) {
    let trx = begin(&e).await;
    {
        let mut c = e.open_table(SHARED[0].0, Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, 1).unwrap();
        row.col_set_value(1, Some(b"00000001")).unwrap();
        row.col_set_value(2, Some(&noise(1, LARGE))).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    trx.commit().await.unwrap();
}

/// Others insert rows while a value is stored that is larger than the log.
/// Nobody overwrites log that recovery needs, and all of them finish.
#[test]
fn others_write_while_a_large_value_is_stored() {
    Machine::run(|m| {
        m.live(async |e| {
            let mut tasks: Vec<_> = (100..200)
                .map(|id| tokio::spawn(insert_big_row(e.clone(), id)))
                .collect();
            tasks.push(tokio::spawn(insert_large(e.clone())));
            for id in 200..300 {
                tasks.push(tokio::spawn(insert_big_row(e.clone(), id)));
            }
            for t in tasks {
                t.await.unwrap();
            }
        });
        test0rules::check(&m.events.trace());
    });
}

/// The files after a shutdown that has left [`BUFFERED`] rows in the insert
/// buffer, and what was committed.
fn with_buffered_rows() -> (Files, Tables) {
    let mut now = no_rows();
    let mut files = None;
    Machine::run(|m| {
        // The restart in between has emptied the buffer pool.
        for ops in [put(1..1500, 1000), put(BUFFERED, 5000)] {
            m.live(async |e| {
                let mut w = Work::new(e.clone(), now.clone());
                w.run(&ops, false).await;
                now = w.now;
                e.shutdown(ShutdownMode::NoIbufmergePurge).await.unwrap();
            });
        }
        files = Some(m.disk.files());
    });
    (files.unwrap(), now)
}

const BUFFERED: std::ops::Range<u32> = 2000..2150;

/// Rows were deleted, and purge still has to remove them. They are inserted
/// again, and their entries wait in the insert buffer when purge looks at
/// them. So do entries that a rollback has to remove.
#[test]
fn purge_and_rollback_meet_buffered_entries() {
    Machine::run(|m| {
        let mut now = no_rows();
        m.live(async |e| {
            let mut w = Work::new(e.clone(), now.clone());
            // Enough leaves for entries that nothing merges, in each page
            // format.
            w.run(&put(1..2500, 1000), false).await;
            let view = begin(&e).await;
            scan(&e, &view, SHARED[0].0, None).await;
            w.run(&del(100..300), true).await;
            now = w.now;
            // The next start has nothing to recover, so its buffer pool is
            // empty.
            checkpoint(e.clone()).await.unwrap();
            m.disk.cut_power();
            std::future::pending().await
        });
        let purge = m.events.pause_at(|_: &UndoRecPurged| true);
        m.live(async |e| {
            let mut w = Work::new(e.clone(), now.clone());
            let ibuf = e.srv().unwrap().ibuf.clone();
            // Then the inserts read nothing, and are done before the
            // background merge begins.
            let trx = begin(&e).await;
            scan(&e, &trx, SHARED[0].0, None).await;
            trx.commit().await.unwrap();
            w.run(&put(100..200, 1000), false).await;
            // For the purge.
            let waiting = || {
                let d = ibuf.data();
                d.n_inserts - d.n_merged_recs
            };
            let first = waiting();
            let trx = begin(&e).await;
            w.change(&trx, &put(200..300, 1000), false).await;
            w.change(&trx, &put(3000..3050, 1000), false).await;
            // Also for the rollback.
            let all = waiting();
            assert!(0 < first && first < all, "{first} and {all} wait");
            drop(purge.reached().await);
            trx.rollback().await.unwrap();
            w.check().await;
        });
    });
}

/// The background merge is between two of its mini-transactions, in a page
/// of a table that is dropped, or while a shutdown begins that merges the
/// rest itself.
#[test]
fn others_meet_the_background_merge() {
    let first_change = |c: &ChangesCommitted| c.lsns.is_some();
    let (files, now) = with_buffered_rows();
    Machine::run_on(Some(&files), |m| {
        m.live(async |e| {
            let merge = m.events.pause_at(first_change);
            let merge = merge.reached().await;
            let e2 = e.clone();
            let mut drops = tokio::spawn(async move {
                let trx = begin(&e2).await;
                trx.schema_lock_exclusive().await?;
                trx.table_drop(SHARED[0].0).await?;
                trx.commit().await
            });
            let early = timeout(Duration::from_secs(10), &mut drops).await;
            assert!(early.is_err(), "the drop doesn't wait: {early:?}");
            drop(merge);
            drops.await.unwrap().unwrap();
            let ibuf = &e.srv().unwrap().ibuf;
            assert_eq!(ibuf.max_tablespace_id().await.unwrap(), 0);
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
    });
    Machine::run_on(Some(&files), |m| {
        let mut left = no_rows();
        let purge = m.events.pause_at(|_: &UndoRecPurged| true);
        m.live(async |e| {
            let mut w = Work::new(e.clone(), now.clone());
            w.run(&del(1..4), true).await;
            left = w.now;
            let purge = purge.reached().await;
            let merge = m.events.pause_at(first_change);
            let merge = merge.reached().await;
            let ibuf = e.srv().unwrap().ibuf.clone();
            let n_merged = ibuf.data().n_merged_recs;
            let mut end = tokio::spawn(e.shutdown(ShutdownMode::Normal));
            let early = timeout(Duration::from_secs(10), &mut end).await;
            assert!(early.is_err(), "the shutdown doesn't wait");
            drop((merge, purge));
            end.await.unwrap().unwrap();
            assert!(ibuf.data().n_merged_recs > n_merged);
            check_quiet(&m).await;
        });
        m.live(async |e| {
            let ibuf = &e.srv().unwrap().ibuf;
            assert_eq!(ibuf.max_tablespace_id().await.unwrap(), 0);
            Work::new(e, left.clone()).check().await;
        });
    });
}

/// An index is built while others have changed rows and not committed, and
/// while purge has deleted rows to remove. The build waits for the first, and
/// purge waits for the build.
#[test]
fn an_index_build_meets_changes_and_purge() {
    check(|m| {
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(1..300, 1000), false).await;
            let view = begin(&e).await;
            scan(&e, &view, SHARED[0].0, None).await;
            w.run(&del(50..100), true).await;
            w.run(&put(100..150, 2000), true).await;
            let (one, two) = (begin(&e).await, begin(&e).await);
            let kept = [del(1..5), put(10..15, 3000), put(400..405, 3000)];
            let undone = [del(20..25), put(30..35, 4000), put(500..505, 4000)];
            for (trx, ops) in [(&one, &kept), (&two, &undone)] {
                w.change(trx, &ops[0], true).await;
                w.change(trx, &ops[1], true).await;
                w.change(trx, &ops[2], false).await;
            }
            let mut build = tokio::spawn(create_index(e.clone()));
            let early = timeout(Duration::from_millis(500), &mut build).await;
            assert!(early.is_err(), "the build doesn't wait: {early:?}");
            two.rollback().await.unwrap();
            // The build stops at the last leaf, and purge may begin.
            let srv = e.srv().unwrap().clone();
            let id = e.table_get_id(SHARED[0].0).await.unwrap();
            let table = srv.dict.table_get_on_id_in_cache(id.0).unwrap();
            let clust = table.indexes.iter().find(|i| i.is_clust()).unwrap();
            let mut io = mtr_on(&srv.stack);
            let mut last = None;
            for page_no in
                (3..srv.fil.space_get_size(table.space).await as u32).rev()
            {
                let page = PageId { space_id: table.space, page_no };
                io.latch_page(page, PageLatch::X).await.unwrap();
                let p = frame(&io, page).unwrap();
                if page_get_index_id(p) == clust.id && page_is_leaf(p) {
                    last = Some(page);
                    break;
                }
                io.commit().await.unwrap();
            }
            assert!(last.is_some());
            w.commit(one, &kept.concat()).await;
            view.commit().await.unwrap();
            let early = timeout(Duration::from_secs(5), &mut build).await;
            assert!(early.is_err(), "the build doesn't read the leaf");
            io.commit().await.unwrap();
            build.await.unwrap().unwrap();
            apply(&mut w.now, &Op::Index(SHARED[0].0.into()));
            w.check().await;
        });
    });
}

/// Two DDL statements come to a table while a transaction has changed it, and
/// the second finds the table as the first has left it.
#[test]
fn a_truncate_meets_another_ddl() {
    let drops: Call = |e| {
        Box::pin(async move {
            let trx = begin(&e).await;
            trx.schema_lock_exclusive().await?;
            trx.table_drop(SHARED[0].0).await?;
            trx.commit().await
        })
    };
    let renames: Call = |e| {
        Box::pin(async move {
            rename(e).await;
            Ok(())
        })
    };
    let truncate: Call = truncate;
    let gone = Err(DbErr::TableNotFound);
    // The results in the order of the calls, and how many rows the table and
    // the renamed one have then, if they are there.
    for (calls, results, left) in [
        ([truncate, truncate], [Ok(()), Ok(())], [Some(0), None]),
        ([truncate, drops], [Ok(()), Ok(())], [None, None]),
        ([drops, truncate], [Ok(()), gone], [None, None]),
        ([truncate, renames], [gone, Ok(())], [None, Some(30)]),
        ([renames, truncate], [Ok(()), gone], [None, Some(30)]),
    ] {
        Machine::run(|m| {
            let found = async |e: &Engine| {
                let mut n_rows = [None; 2];
                for (n, name) in
                    [SHARED[0].0, "db/renamed"].into_iter().enumerate()
                {
                    if e.table_get_id(name).await.is_ok() {
                        let trx = begin(e).await;
                        let rows = scan(e, &trx, name, Some("by_v")).await;
                        trx.commit().await.unwrap();
                        n_rows[n] = Some(rows.len());
                    }
                }
                n_rows
            };
            m.live(async |e| {
                let mut w = Work::new(e.clone(), no_rows());
                w.run(&put(1..30, 1000), false).await;
                let trx = begin(&e).await;
                w.change(&trx, &put(30..31, 1000), false).await;
                let mut tasks = Vec::new();
                for call in calls {
                    tasks.push(tokio::spawn(call(e.clone())));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                trx.commit().await.unwrap();
                for (task, want) in tasks.into_iter().zip(results) {
                    let r = task.await.unwrap().map_err(|e| e.code());
                    assert_eq!(r, want);
                }
                // A drop may be done later.
                tokio::time::sleep(Duration::from_secs(5)).await;
                assert_eq!(found(&e).await, left);
            });
            m.live(async |e| assert_eq!(found(&e).await, left));
        });
    }
}

/// The caller of a read drops it while the read waits for the insert buffer,
/// to merge it into its page. The shutdown waits for the merge before its last
/// checkpoint, so that the next start has nothing to recover.
#[test]
fn a_shutdown_in_a_merge() {
    let (files, now) = with_buffered_rows();
    for mode in MODES {
        Machine::run_on(Some(&files), |m| {
            let last_change = || {
                let trace = m.events.trace();
                let last = trace.all::<ChangesCommitted>();
                last.filter_map(|c| c.lsns).last().unwrap().1
            };
            m.live(async |e| {
                let trx = begin(&e).await;
                let srv = e.srv().unwrap().clone();
                let root = PageId {
                    space_id: IBUF_SPACE_ID,
                    page_no: IBUF_TREE_ROOT_PAGE_NO,
                };
                let mut io = mtr_on(&srv.stack);
                io.latch_page(root, PageLatch::X).await.unwrap();
                let e2 = e.clone();
                let user = tokio::spawn(async move {
                    scan(&e2, &trx, SHARED[0].0, Some("by_v")).await;
                });
                tokio::time::sleep(Duration::from_millis(100)).await;
                user.abort();
                let mut end = tokio::spawn(e.shutdown(mode));
                let early = timeout(Duration::from_secs(60), &mut end).await;
                assert!(early.is_err(), "{mode:?} doesn't wait");
                let before = last_change();
                io.commit().await.unwrap();
                end.await.unwrap().unwrap();
                assert!(last_change() > before, "there was no merge");
                check_quiet(&m).await;
            });
            let last = last_change();
            m.live(async |e| {
                let trace = m.events.trace();
                let log = trace.all::<LogRecovered>().last().unwrap();
                assert_eq!(log.up_to, last, "{mode:?}");
                if mode != ShutdownMode::NoBufpoolFlush {
                    assert_eq!(log.checkpoint, last, "{mode:?}");
                }
                Work::new(e, now.clone()).check().await;
            });
        });
    }
}

/// Reads look for rows that are still in the insert buffer. They wait at the
/// root while the shutdown begins. It must not take the insert buffer away
/// from them, or they don't find the rows.
#[test]
fn a_shutdown_waits_for_running_reads() {
    let (files, _) = with_buffered_rows();
    for mode in MODES {
        Machine::run_on(Some(&files), |m| {
            m.live(async |e| {
                let srv = e.srv().unwrap().clone();
                let id = e.table_get_id(SHARED[0].0).await.unwrap();
                let table = srv.dict.table_get_on_id_in_cache(id.0).unwrap();
                let by_v = table.indexes.iter().find(|i| !i.is_clust());
                let page_no = by_v.unwrap().page;
                let root = PageId { space_id: table.space, page_no };
                let mut io = mtr_on(&srv.stack);
                io.latch_page(root, PageLatch::X).await.unwrap();
                let read = async |e: Engine, id: u32| {
                    let trx = begin(&e).await;
                    let rows = e.open_table(SHARED[0].0, Some(&trx)).await?;
                    let mut c = rows.open_index_using_name("by_v").await?;
                    let mut key = c.sec_search_tuple_create();
                    key.col_set_value(0, Some(&v_of(5000 + u64::from(id))))?;
                    c.moveto(&key, SrchMode::Ge).await.into_result()
                };
                let reads: Vec<_> = BUFFERED
                    .map(|id| tokio::spawn(read(e.clone(), id)))
                    .collect();
                tokio::time::sleep(Duration::from_millis(1)).await;
                let end = tokio::spawn(e.shutdown(mode));
                tokio::time::sleep(Duration::from_secs(60)).await;
                io.commit().await.unwrap();
                for (id, read) in BUFFERED.zip(reads) {
                    let found = read.await.unwrap();
                    assert!(
                        matches!(found, Ok(0)),
                        "{mode:?} {id}: {found:?}"
                    );
                }
                end.await.unwrap().unwrap();
                check_quiet(&m).await;
            });
        });
    }
}

/// A second shutdown doesn't return before the first has ended.
#[test]
fn two_shutdowns_at_once() {
    check(|m| {
        m.live(async |e| {
            let srv = e.srv().unwrap().clone();
            let last = m.events.pause_at(|_: &CheckpointStarted| true);
            let first = tokio::spawn(e.shutdown(ShutdownMode::Normal));
            let last = last.reached().await;
            let second = srv.shutdown(SrvShutdown::Normal);
            tokio::pin!(second);
            let early = timeout(Duration::from_secs(60), &mut second).await;
            assert!(early.is_err(), "the second returns early");
            drop(last);
            second.await.unwrap();
            assert!(first.is_finished());
            first.await.unwrap().unwrap();
        });
    });
}

/// The columns of `db/wide`, each with an index.
const WIDE: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

/// Inserts `n` rows into `db/wide`. Their keys are spread evenly in each
/// index, but come in another order in each. `odd` tells them from others.
async fn put_wide(e: &Engine, n: u32, odd: u32) {
    let trx = begin(e).await;
    {
        let mut c = e.open_table("db/wide", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        for i in 0..n {
            let mut row = c.clust_read_tuple_create();
            row.write_u32(0, 2 * i + odd).unwrap();
            for k in 0..WIDE.len() {
                // (Primes that do not divide `n`.)
                let nth = i * [7, 11, 13, 17, 19, 23, 29, 31][k] % n;
                let key = u64::from(nth) * 1_000_000 / u64::from(n);
                let v = format!("{key:08}{odd}{}", "x".repeat(750));
                row.col_set_value(k + 1, Some(v.as_bytes())).unwrap();
            }
            c.insert_row(&row).await.unwrap();
        }
    }
    trx.commit().await.unwrap();
}

async fn create_wide(e: &Engine) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/wide", TblFmt::Compact, 0).unwrap();
    let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
    s.add_col("id", ColType::Int, attr, 0, 4).unwrap();
    for name in WIDE {
        s.add_varchar_col(name, 760).unwrap();
    }
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    for name in WIDE {
        s.add_index(name).unwrap().add_col(name, 0).unwrap();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// Does `work` with many entries in the insert buffer for `db/wide`, while a
/// checkpoint takes long. Once the log is full the work must wait. The table
/// has `n_rows` rows, and `n_more` with buffered entries.
fn with_a_slow_checkpoint(
    m: &Machine,
    (n_rows, n_more): (u32, u32),
    work: impl AsyncFnOnce(Engine),
) {
    m.live(async |e| {
        create_wide(&e).await;
        put_wide(&e, n_rows, 0).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
    // The restart has emptied the buffer pool.
    m.live(async |e| {
        put_wide(&e, n_more, 1).await;
        let srv = e.srv().unwrap().clone();
        let started = m.events.pause_at(|_: &CheckpointStarted| true);
        let slow = tokio::spawn(checkpoint(e.clone()));
        let started = started.reached().await;
        let look = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let age = srv.log.get_lsn() - srv.log.last_checkpoint_lsn();
            // One batch can go beyond the margin.
            let max = srv.log.ages().unwrap().max_checkpoint_age;
            assert!(age < max + 30_000, "{age} of the log is needed");
            drop(started);
        });
        work(e).await;
        slow.await.unwrap().unwrap();
        look.await.unwrap();
    });
    test0rules::check(&m.events.trace());
}

/// A shutdown merges entries for many pages.
#[test]
fn merges_wait_for_room_in_the_log() {
    let (n_rows, n_more) = (600, 80);
    Machine::run_with_small_log(|m| {
        with_a_slow_checkpoint(&m, (n_rows, n_more), async |e| {
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        m.live(async |e| {
            let trx = begin(&e).await;
            let cur = e.open_table("db/wide", Some(&trx)).await.unwrap();
            for (k, name) in WIDE.iter().enumerate() {
                let mut c = cur.open_index_using_name(name).await.unwrap();
                c.set_cluster_access();
                let mut row = cur.clust_read_tuple_create();
                let (mut n, mut last) = (0, Vec::new());
                let mut r = c.first().await;
                while r.is_ok() {
                    c.read_row(&mut row).await.unwrap();
                    let key = row.col_get_value(k + 1).unwrap().unwrap();
                    assert!(*last <= *key, "{name}: not in key order");
                    last = key.to_vec();
                    n += 1;
                    row.clear();
                    r = c.next().await;
                }
                assert_eq!(n, n_rows + n_more, "{name}");
            }
        });
    });
}

/// A table is dropped that has entries for many pages.
#[test]
fn a_drop_waits_for_room_in_the_log() {
    Machine::run_with_small_log(|m| {
        with_a_slow_checkpoint(&m, (600, 80), async |e| {
            let trx = begin(&e).await;
            trx.schema_lock_exclusive().await.unwrap();
            trx.table_drop("db/wide").await.unwrap();
            trx.commit().await.unwrap();
        });
        m.live(async |e| {
            assert!(e.open_table("db/wide", None).await.is_err());
        });
    });
}

/// Inserts a row that nearly fills half a page, and commits.
async fn insert_big_row(e: Engine, id: u32) {
    let trx = begin(&e).await;
    {
        let mut c = e.open_table(SHARED[0].0, Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, id).unwrap();
        row.col_set_value(1, Some(b"00000001")).unwrap();
        row.col_set_value(2, Some(&[1; 7000])).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    trx.commit().await.unwrap();
}

/// Many tasks wait for the root of an index at once. Then all of them change
/// their pages (log B6). 1.0.6 keeps room in the log for ten.
#[test]
fn more_tasks_than_the_log_has_room_for() {
    Machine::run_with_small_log(|m| {
        m.live(async |e| {
            for id in 0..100 {
                insert_big_row(e.clone(), id).await;
            }
            let srv = e.srv().unwrap().clone();
            let id = e.table_get_id(SHARED[0].0).await.unwrap().0;
            let table = srv.row_table(id).unwrap();
            let index = &table.indexes[0].dict;
            let root = PageId { space_id: index.space, page_no: index.page };
            let mut io = mtr_on(&srv.stack);
            io.latch_page(root, PageLatch::X).await.unwrap();
            let tasks: Vec<_> = (100..300)
                .map(|id| tokio::spawn(insert_big_row(e.clone(), id)))
                .collect();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(tasks.iter().all(|t| !t.is_finished()));
            io.commit().await.unwrap();
            for t in tasks {
                t.await.unwrap();
            }
        });
        test0rules::check(&m.events.trace());
    });
}

/// Several tasks need room in the log, but the oldest page is latched, so no
/// checkpoint can free any (log B7). They wait, and all of them go on when the
/// latch is gone.
fn tasks_wait_for_a_latched_page(m: Machine) {
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        let row = Op::Put(SHARED[1].0.into(), 1, (1000, 0));
        w.run(&[row], false).await;
        let srv = e.srv().unwrap().clone();
        let id = e.table_get_id(SHARED[1].0).await.unwrap().0;
        let table = srv.row_table(id).unwrap();
        let index = &table.indexes[0].dict;
        let root = PageId { space_id: index.space, page_no: index.page };
        let mut io = mtr_on(&srv.stack);
        io.latch_page(root, PageLatch::X).await.unwrap();
        let tasks: Vec<_> = (0..5)
            .map(|k| {
                let e = e.clone();
                tokio::spawn(async move {
                    for i in 0..200 {
                        insert_big_row(e.clone(), 1000 * k + i).await;
                    }
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_secs(120)).await;
        let n_waiting = tasks.iter().filter(|t| !t.is_finished()).count();
        assert_eq!(n_waiting, 5, "tasks don't wait for room");
        io.commit().await.unwrap();
        for t in tasks {
            let end = timeout(Duration::from_secs(120), t).await;
            end.expect("a task waits for ever").unwrap();
        }
    });
    test0rules::check(&m.events.trace());
}

#[test]
fn tasks_wait_for_a_checkpoint_that_cannot_progress() {
    check(tasks_wait_for_a_latched_page);
    let why = "tasks don't wait for room";
    finds(Plant::NoLogMargin, why, tasks_wait_for_a_latched_page);
}

/// The log is full, and the writers wait for a checkpoint that can't go on.
/// Reads don't wait with them: a scan of the rows, with old versions and large
/// values, takes no time (log B11). A scan that reads a page of an index that
/// isn't unique has to wait, because it can merge entries of the insert buffer.
fn reads_go_on_while_the_log_is_full(m: Machine) {
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        w.run(&large(0..20, 1000), false).await;
        w.run(&put(20..60, 1000), false).await;
        let view = begin(&e).await;
        let before = scan(&e, &view, SHARED[0].0, None).await;
        assert_eq!(before.len(), 60);
        w.run(&put(20..60, 5000), true).await;
        w.run(&[Op::Put(SHARED[1].0.into(), 1, (1000, 0))], false).await;
        let srv = e.srv().unwrap().clone();
        let id = e.table_get_id(SHARED[1].0).await.unwrap().0;
        let table = srv.row_table(id).unwrap();
        let index = &table.indexes[0].dict;
        let root = PageId { space_id: index.space, page_no: index.page };
        let mut io = mtr_on(&srv.stack);
        io.latch_page(root, PageLatch::X).await.unwrap();
        let writers: Vec<_> = (0..5)
            .map(|k| {
                let e = e.clone();
                tokio::spawn(async move {
                    for i in 0..200 {
                        insert_big_row(e.clone(), 1000 * (k + 1) + i).await;
                    }
                })
            })
            .collect();
        let wait = Duration::from_secs(4);
        tokio::time::sleep(wait).await;
        assert!(srv.stack.log.try_log_room(LOG_ROOM_PER_TASK).is_none());
        assert!(writers.iter().all(|t| !t.is_finished()));

        let rows = scan(&e, &view, SHARED[0].0, None);
        let rows = timeout(wait, rows).await;
        assert!(rows.expect("a read waits for the log") == before);
        let id = e.table_get_id(SHARED[0].0).await.unwrap().0;
        let table = srv.row_table(id).unwrap();
        let by_v = table.indexes.iter().find(|i| i.dict.name == "by_v");
        let by_v = by_v.unwrap().def.root_page_id();
        let is_missing = || {
            let r = srv.stack.pool.try_get(by_v, LatchMode::Shared);
            matches!(r, Err(Stop::Page(_)))
        };
        // One more than are free, until it is the page's turn. It can be among
        // the last ones.
        for _ in 0..FRAMES {
            if !is_missing() {
                let pool = &srv.stack.pool;
                let evict = pool.ensure_free(pool.stats().pages_free + 1);
                timeout(wait, evict).await.expect("no frame").unwrap();
            }
        }
        assert!(is_missing());
        let e2 = e.clone();
        let by_v = tokio::spawn(async move {
            let found = scan(&e2, &view, SHARED[0].0, Some("by_v")).await;
            view.commit().await.unwrap();
            found
        });
        tokio::time::sleep(wait).await;
        assert!(!by_v.is_finished());
        assert!(is_missing(), "it is read without room");

        io.commit().await.unwrap();
        let end = Duration::from_secs(120);
        for t in writers {
            timeout(end, t).await.expect("a writer waits").unwrap();
        }
        let rows = timeout(end, by_v).await.expect("a scan waits");
        assert!(rows.unwrap() == before);
    });
    test0rules::check(&m.events.trace());
}

#[test]
fn reads_do_not_wait_for_a_full_log() {
    check(reads_go_on_while_the_log_is_full);
    let why = "a read waits for the log";
    finds(Plant::ReadsTakeRoom, why, reads_go_on_while_the_log_is_full);
}

/// Two tasks extend a file at the same time (log D2). The second one waits
/// for the first, so the file never gets shorter, and its header has the
/// right size. The rows that follow use the new pages.
#[test]
fn two_tasks_extend_a_file() {
    async fn extend(e: Engine, space: u32) {
        let mut io = mtr_on(&e.srv().unwrap().stack);
        let (ok, _) = waiting(&mut io, |io| {
            ahead!(io, fsp_try_extend_data_file(io, space))
        })
        .await
        .unwrap();
        assert!(ok);
        io.commit().await.unwrap();
    }
    Machine::run(|m| {
        let mut now = no_rows();
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(0..300, 1000), false).await;
            let srv = e.srv().unwrap().clone();
            let id = e.table_get_id(SHARED[0].0).await.unwrap().0;
            let space = srv.row_table(id).unwrap().dict.space;
            let sizes = || {
                let trace = m.events.trace();
                let all = trace.all::<FileExtended>();
                let of_table = all.filter(|f| f.file.ends_with("t_comp.ibd"));
                of_table.map(|f| f.size).collect::<Vec<_>>()
            };
            let first = m.events.pause_at(|f: &FileExtended| is_ibd(&f.file));
            let one = tokio::spawn(extend(e.clone(), space));
            let first = first.reached().await;
            let before = sizes();
            let two = tokio::spawn(extend(e.clone(), space));
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(sizes(), before, "the second doesn't wait");
            assert!(!two.is_finished());
            drop(first);
            one.await.unwrap();
            two.await.unwrap();
            assert!(sizes().len() > before.len());
            assert!(sizes().is_sorted_by(|a, b| a < b), "{:?}", sizes());
            let mut io = mtr_on(&srv.stack);
            let page = FilePages::page(&mut io, space, 0).await.unwrap();
            let in_header = FspHeader::new_checked(page).unwrap().size();
            io.commit().await.unwrap();
            assert_eq!(
                in_header as usize,
                srv.fil.space_get_size(space).await
            );
            w.run(&put(300..900, 1000), false).await;
            now = w.now;
            m.disk.cut_power();
        });
        m.live(async |e| Work::new(e, now.clone()).check().await);
    });
}

/// The frames of the buffer pool of [`Machine`].
const FRAMES: u32 = 320;

/// Latches pages that nobody else uses, until only `free` frames of the pool
/// are left. Many tasks that each hold a few pages do the same. The pages are
/// of a tablespace of their own, because one that grows would wait for them.
pub(super) async fn occupy(srv: &Srv, free: u32) -> impl Sized + use<'_> {
    // Each read of a page looks at the bitmap page, which is page 1.
    let pages = 2..2 + FRAMES - free;
    let (fil, name) = (&srv.stack.env.fil, "db/occupied");
    let space_id = fil
        .create_new_single_table_space(0, name, 0, pages.end as usize)
        .await
        .unwrap();
    srv.stack.pool.space_added(space_id, pages.end).unwrap();
    let mut io = mtr_on(&srv.stack);
    for page_no in pages {
        let page = PageId { space_id, page_no };
        io.latch_page(page, PageLatch::S).await.unwrap();
    }
    io
}

/// The leaves of the first shared table that the insert buffer has entries
/// for, each with its free bits.
async fn buffered_leaves(e: &Engine) -> Vec<(PageId, u8)> {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(SHARED[0].0).await.unwrap().0;
    let space_id = srv.row_table(id).unwrap().dict.space;
    let mut io = mtr_on(&srv.stack);
    let mut leaves = Vec::new();
    for page_no in 3..srv.fil.space_get_size(space_id).await as u32 {
        let page = PageId { space_id, page_no };
        let mut bits = [0; 2];
        for (n, which) in
            [IBUF_BITMAP_BUFFERED, IBUF_BITMAP_FREE].into_iter().enumerate()
        {
            let b =
                waiting(&mut io, |io| ibuf_bitmap_get_bits(io, page, which))
                    .await;
            bits[n] = b.unwrap().unwrap();
        }
        if bits[0] != 0 {
            leaves.push((page, bits[1]));
        }
    }
    io.commit().await.unwrap();
    leaves
}

/// Pages with entries in the insert buffer are read while few frames are
/// free, so merges can't read what they need (trees B10). Those reads fail.
/// Once the pool has room again, all rows are there.
#[test]
fn a_merge_without_a_free_frame() {
    let (files, now) = with_buffered_rows();
    let mut n_failed = 0;
    // With 4, some merges fail after their first mini-transactions. In the
    // prefix format 4 are enough.
    for free in [1, 4] {
        Machine::run_on(Some(&files), |m| {
            m.live(async |e| {
                let srv = e.srv().unwrap().clone();
                let leaves = buffered_leaves(&e).await;
                let held = occupy(&srv, free).await;
                for &(leaf, _) in &leaves {
                    let mut io = mtr_on(&srv.stack);
                    if let Err(e) = io.latch_page(leaf, PageLatch::S).await {
                        assert_eq!(e, innodb0types::DbErr::OutOfMemory);
                        n_failed += 1;
                    }
                    io.commit().await.unwrap();
                }
                drop(held);
                let id = e.table_get_id(SHARED[0].0).await.unwrap().0;
                let table = srv.row_table(id).unwrap();
                let mut io = srv.io.mtr().await.unwrap();
                let n = keys(&mut io, &table.indexes[1]).await.len();
                drop(io);
                let n_rows = now[SHARED[0].0].1.len();
                assert_eq!(n, n_rows, "entries in the index, and rows");
                Work::new(e, now.clone()).check().await;
            });
        });
    }
    assert!(n_failed > 0, "no merge has failed");
}

/// While a merge is between two of its mini-transactions, the free bits
/// promise no room in the page. The merge may fail there, and then the page
/// leaves the pool with a part of the entries.
#[test]
fn free_bits_during_a_merge() {
    let (files, now) = with_buffered_rows();
    Machine::run_on(Some(&files), |m| {
        m.live(async |e| {
            assert!(buffered_leaves(&e).await.iter().all(|l| l.1 > 0));
            // Only merges change something now. The first change is the bits.
            let first = |c: &ChangesCommitted| c.lsns.is_some();
            let between = m.events.pause_at(first);
            let e2 = e.clone();
            let reader = tokio::spawn(async move {
                let trx = begin(&e2).await;
                scan(&e2, &trx, SHARED[0].0, Some("by_v")).await;
                trx.commit().await.unwrap();
            });
            let between = between.reached().await;
            assert!(buffered_leaves(&e).await.iter().any(|l| l.1 == 0));
            drop(between);
            reader.await.unwrap();
            Work::new(e, now.clone()).check().await;
        });
    });
}

/// Inserts that split pages run out of free frames (trees C10). A failed one
/// is undone completely, and one that has changed a page waits.
#[test]
fn inserts_without_a_free_frame() {
    let mut n_mixed = 0;
    // With 4 they fail, and with 6 and 7 one waits.
    for free in [4, 6, 7] {
        Machine::run(|m| {
            m.live(async |e| {
                let mut w = Work::new(e.clone(), no_rows());
                w.run(&put(0..300, 1000), false).await;
                let srv = e.srv().unwrap().clone();
                let held = occupy(&srv, free).await;
                let trx = begin(&e).await;
                let (mut done, mut n_failed) = (Vec::new(), 0);
                let inserts = async {
                    for op in put(300..500, 1000) {
                        match dml(&e, &trx, &op, false).await {
                            Ok(()) => done.push(op),
                            Err(e) => {
                                assert_eq!(e, DbErr::OutOfMemory);
                                n_failed += 1;
                            }
                        }
                    }
                };
                let room = async {
                    tokio::time::sleep(Duration::from_secs(100)).await;
                    drop(held);
                };
                tokio::join!(inserts, room);
                n_mixed += usize::from(n_failed > 0 && !done.is_empty());
                w.commit(trx, &done).await;
                w.check().await;
            });
        });
    }
    assert!(n_mixed > 0);
}

/// The frames run out in the middle of an insert, so that it can't be undone
/// either (trees C10). Then the transaction can't commit.
#[test]
fn a_rollback_without_a_free_frame() {
    let mut n_refused = 0;
    for n_changes in 1..=2 {
        Machine::run(|m| {
            m.live(async |e| {
                let mut w = Work::new(e.clone(), no_rows());
                w.run(&put(0..300, 1000), false).await;
                let srv = e.srv().unwrap().clone();
                let trx = begin(&e).await;
                let mut ops = put(300..311, 1000);
                w.change(&trx, &ops[..10], false).await;
                let mut n = 0;
                let between =
                    m.events.pause_at(move |c: &ChangesCommitted| {
                        n += usize::from(c.lsns.is_some());
                        n == n_changes
                    });
                let occupied = async {
                    let between = between.reached().await;
                    let held = occupy(&srv, 2).await;
                    drop(between);
                    held
                };
                let insert = dml_by(&e, &trx, &ops[10], false, true);
                let (held, r) = tokio::join!(occupied, insert);
                drop(held);
                if r.is_err() {
                    ops.pop();
                }
                if trx.commit().await.is_ok() {
                    ops.iter().for_each(|op| apply(&mut w.now, op));
                } else {
                    assert_eq!(r.unwrap_err(), DbErr::OutOfMemory);
                    n_refused += 1;
                    // The rollback of the dropped transaction.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                w.check().await;
            });
        });
    }
    assert!(n_refused > 0);
}

/// The pool has no free frame for a minute, and a transaction has to be rolled
/// back by the user, or after a recovery, when nobody else can end it (tables
/// H29). It doesn't stay open: once there are frames, its changes and its locks
/// are gone.
#[rstest]
fn a_whole_rollback_without_a_free_frame(
    #[values(false, true)] recovery: bool,
) {
    Machine::run(|m| {
        let mut now = no_rows();
        let ops = put(100..120, 5000);
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(0..120, 1000), false).await;
            now = w.now.clone();
            let trx = begin(&e).await;
            w.change(&trx, &ops, true).await;
            let srv = e.srv().unwrap();
            if recovery {
                srv.log.flush_up_to(srv.log.get_lsn()).await.unwrap();
                m.disk.cut_power();
                std::future::pending().await
            }
            let held = occupy(srv, 1).await;
            let r = trx.rollback().await;
            assert_eq!(r.unwrap_err().code(), DbErr::OutOfMemory);
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(held);
            w.run(&ops, true).await;
            w.check().await;
        });
        if !recovery {
            return;
        }
        let first = m.events.pause_at(|c: &ChangeUndone| c.recovered);
        m.live(async |e| {
            let first = first.reached().await;
            let held = occupy(e.srv().unwrap(), 1).await;
            drop(first);
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(!e.srv().unwrap().trx_sys.state().trx_list.is_empty());
            drop(held);
            let mut w = Work::new(e.clone(), now);
            w.run(&ops, true).await;
            w.check().await;
        });
    });
}

/// The same for purge. It tries again until it works.
fn a_purge_without_a_frame(m: Machine) {
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        w.run(&put(0..120, 1000), false).await;
        let view = begin(&e).await;
        scan(&e, &view, SHARED[0].0, None).await;
        w.run(&del(0..60), true).await;
        let held = occupy(e.srv().unwrap(), 1).await;
        let before = purged(&m).len();
        view.commit().await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(held);
        assert_eq!(purged(&m).len(), before);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(purged(&m).len() > before, "purge has ended");
        w.check().await;
    });
}

#[test]
fn a_purge_without_a_free_frame() {
    check(a_purge_without_a_frame);
    // Its task ends at the first error.
    finds(Plant::PurgeNotStopped, "purge has ended", a_purge_without_a_frame);
}

/// The pages of large values in the first shared table, also those that are
/// free again, and a part of what is in them.
async fn value_pages(e: &Engine) -> BTreeMap<u32, Vec<u8>> {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(SHARED[0].0).await.unwrap();
    let space_id = srv.row_table(id.0).unwrap().dict.space;
    let mut m = mtr_on(&srv.stack);
    let mut pages = BTreeMap::new();
    let n = srv.stack.env.fil.space_get_size(space_id).await as u32;
    for page_no in 0..n {
        let page = PageId { space_id, page_no };
        m.latch_page(page, PageLatch::S).await.unwrap();
        let p = frame(&m, page).unwrap();
        if FilHeader::of(p).page_type.get() == FilPageType::Blob as u16 {
            pages.insert(page_no, p[100..200].to_vec());
        }
        m.commit().await.unwrap();
    }
    pages
}

/// Purge has freed pages of old values, and new values are in them, when the
/// power fails. The undo log is still there, so purge does the same records
/// again, and must leave the new values alone (transactions T-P14).
fn purge_repeats_itself(m: Machine) {
    let mut now = no_rows();
    let (mut n_reused, mut n_repeated) = (0, 0);
    for step in 0.. {
        let mut stopped_at_all = true;
        let mut reused = false;
        let n_before = purged(&m).len();
        m.live(async |e| {
            let mut w = Work::new(e.clone(), now.clone());
            let purge = purge_task(&m, &mut w).await;
            let seed = 100 * (step as u64 + 1);
            w.run(&large(2..5, seed), step > 0).await;
            // Purge looks once a second, and removes the values before these.
            tokio::time::sleep(Duration::from_secs(2)).await;
            // Keeps purge away.
            let view = begin(&e).await;
            scan(&e, &view, SHARED[0].0, None).await;
            w.run(&large(2..5, seed + 50), true).await;
            let before = value_pages(&e).await;
            let stop = purge_stops(&m, purge, step);
            view.commit().await.unwrap();
            e.srv().unwrap().wake_purge();
            let stop = timeout(Duration::from_secs(3), stop).await;
            stopped_at_all = stop.is_ok();
            let id = 10 * (step as u32 + 1);
            w.run(&large(id..id + 3, seed), false).await;
            let after = value_pages(&e).await;
            reused = before.iter().any(|(page, v)| after[page] != *v);
            now = w.now;
            m.disk.cut_power();
            std::future::pending().await
        });
        let n_first = purged(&m).len() - n_before;
        m.live(async |e| {
            let w = Work::new(e, now.clone());
            w.check().await;
        });
        if !stopped_at_all {
            break;
        }
        // The same record in both lives.
        let purged = purged(&m);
        let (one, two) = purged[n_before..].split_at(n_first);
        let repeated = one.iter().any(|r| two.contains(r));
        n_reused += usize::from(reused);
        n_repeated += usize::from(reused && repeated);
    }
    assert!(n_reused > 0 && n_repeated > 0, "{n_reused} {n_repeated}");
}

#[test]
fn a_purge_after_a_crash_spares_new_values() {
    check(purge_repeats_itself);
    finds(Plant::ValueFreedFirst, "CORRUPTION", purge_repeats_itself);
}

/// A trim and the purge in the background want the same undo logs (tables E8).
/// First the purge stops in the middle, and then the trim. The other one waits,
/// each record is handled once, and an open view keeps what it needs.
fn a_trim_meets_the_purge(m: Machine) {
    let second = Duration::from_secs(1);
    m.live(async |e| {
        let mut w = Work::new(e.clone(), no_rows());
        let purge = purge_task(&m, &mut w).await;
        let is_purge = move || tokio::task::try_id() == Some(purge);
        let by_purge = m.events.pause_at(move |_: &UndoRecPurged| is_purge());
        w.run(&put(10..40, 1000), false).await;
        w.run(&put(10..40, 2000), true).await;
        let by_purge = by_purge.reached().await;
        // Its view doesn't see these, so they are left to the trim.
        w.run(&put(10..40, 3000), true).await;
        w.run(&del(10..15), true).await;
        let view = begin(&e).await;
        let old = scan(&e, &view, SHARED[0].0, None).await;
        w.run(&put(15..40, 4000), true).await;
        w.run(&del(15..20), true).await;

        let by_trim = m.events.pause_at(move |_: &UndoRecPurged| !is_purge());
        let mut by_trim = Box::pin(by_trim.reached());
        let its_engine = e.clone();
        let trim = tokio::spawn(async move {
            let srv = its_engine.srv().unwrap();
            srv.trim_mvcc_below_lsn(srv.log.get_lsn()).await
        });
        let early = timeout(3 * second, &mut by_trim).await;
        assert!(early.is_err(), "two purge at once");
        drop(by_purge);
        let by_trim = by_trim.await;
        let n = purged(&m).len();
        tokio::time::sleep(3 * second).await;
        assert_eq!(purged(&m).len(), n, "two purge at once");
        drop(by_trim);
        trim.await.unwrap().unwrap();
        tokio::time::sleep(3 * second).await;
        let now = scan(&e, &view, SHARED[0].0, None).await;
        assert!(now == old, "the view has lost old versions");
        view.commit().await.unwrap();
        w.check().await;
        let mut records = purged(&m);
        let n = records.len();
        records.sort();
        records.dedup();
        assert_eq!(records.len(), n, "a record was purged twice");
    });
}

#[test]
fn a_trim_and_the_purge_take_turns() {
    check(a_trim_meets_the_purge);
    finds(Plant::PurgeIgnoresViews, "MissingHistory", a_trim_meets_the_purge);
}

/// A shutdown writes only the log, and then the power fails or the engine is
/// started again (log G5). The commits before it weren't durable yet.
#[test]
fn a_shutdown_without_a_flush() {
    for power_fails in [true, false] {
        Machine::run(|m| {
            let mut now = no_rows();
            let work = async |e: Engine| {
                let srv = e.srv().unwrap().clone();
                e.cfg_set("flush_log_at_trx_commit", api::CfgValue::Ulong(0))
                    .unwrap();
                let mut w = Work::new(e.clone(), no_rows());
                w.run(&put(1..200, 1000), false).await;
                w.run(&large(200..203, 1000), false).await;
                w.run(&put(1..50, 2000), true).await;
                w.run(&del(50..60), true).await;
                assert!(
                    srv.log.flushed_to_disk_lsn()
                        < w.commits.last().unwrap().0
                );
                now = w.now;
                e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            };
            if power_fails {
                m.live(work);
            } else {
                m.live_and_kill(work);
            }
            m.live(async |e| {
                let trace = m.events.trace();
                let recovered = trace.all::<LogRecovered>().last().unwrap();
                assert!(recovered.checkpoint < recovered.up_to);
                Work::new(e, now).check().await;
            });
        });
    }
}

/// The commits that a crash takes away if they don't wait for the log (log A10).
/// They are the last ones, and at most about a second old. If only the process
/// ends, mode 2 loses none.
fn a_crash_with_unflushed_commits(m: &Machine, mode: u64, kill: bool) {
    let mut commits = Vec::new();
    let mut times = Vec::new();
    let mut end = None;
    let work = async |e: Engine| {
        let value = api::CfgValue::Ulong(mode);
        e.cfg_set("flush_log_at_trx_commit", value).unwrap();
        let mut w = Work::new(e, no_rows());
        times.push(Instant::now());
        // The last sync of the log is long ago then. With mode 2, any commits
        // after it can be on the disk by chance, but not so many.
        for i in 0..48 {
            w.run(&put(3 * i..3 * i + 3, 1000), false).await;
            times.push(Instant::now());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        commits = w.commits;
        end = Some(Instant::now());
    };
    if kill {
        m.live_and_kill(work)
    } else {
        m.live(work)
    }
    let mut found = Found::new();
    m.live(async |e| found = recovered(e).await.unwrap());
    let what = format!("mode {mode}, kill {kill}");
    let left = commits.iter().rposition(|(_, t)| as_found(t) == found);
    let left = left.unwrap_or_else(|| panic!("{what}: no prefix is left"));
    let n_lost = commits.len() - 1 - left;
    if mode == 2 && kill {
        assert_eq!(n_lost, 0, "{what}");
        return;
    }
    assert!(n_lost > 0, "{what}: nothing is lost");
    let age = end.unwrap() - times[left + 1];
    let max = Duration::from_millis(1500);
    assert!(age < max, "{what}: a commit that is {age:?} old is lost");
}

#[test]
fn a_crash_takes_only_the_last_second() {
    for mode in [0, 2] {
        for kill in [false, true] {
            Machine::run(|m| a_crash_with_unflushed_commits(&m, mode, kill));
        }
    }
    finds(Plant::LogNotFlushedInTime, "old is lost", |m| {
        a_crash_with_unflushed_commits(&m, 0, false);
    });
}

/// A shutdown stamps the first page of each file of the system tablespace. The
/// power fails, or the process is killed, when only one has the new LSN (tables
/// D17).
#[test]
fn a_crash_between_the_stamps_of_two_files() {
    let stamps = |m: &Machine| -> Vec<Lsn> {
        let files = m.disk.files();
        let system = files.iter().filter(|(f, _)| {
            f.file_name().unwrap().to_str().unwrap().starts_with("ibdata")
        });
        system.map(|(_, f)| FilHeader::of(f).file_flush_lsn.get()).collect()
    };
    let mut n_differ = 0;
    for power_fails in [true, false] {
        for n_stamped in [1, 2] {
            Machine::run_with_two_files(|m| {
                let mut now = no_rows();
                let work = async |e: Engine| {
                    let mut w = Work::new(e.clone(), no_rows());
                    w.run(&put(1..100, 1000), false).await;
                    now = w.now;
                    let old = stamps(&m)[0];
                    assert_eq!(stamps(&m), [old, old]);
                    let disk = m.clone();
                    let stamped = m.events.pause_at(move |d: &DiskWrite| {
                        d.offset == 0
                            && d.file.to_str().unwrap().contains("ibdata")
                            && stamps(&disk)
                                .iter()
                                .filter(|s| **s != old)
                                .count()
                                == n_stamped
                    });
                    tokio::spawn(async move {
                        e.shutdown(ShutdownMode::Normal).await
                    });
                    stamped.reached().await;
                    m.disk.cut_power();
                    std::future::pending().await
                };
                if power_fails {
                    m.live(work);
                } else {
                    m.live_and_kill(work);
                }
                let now_stamped = stamps(&m);
                n_differ += usize::from(now_stamped[0] != now_stamped[1]);
                m.live(async |e| Work::new(e, now).check().await);
            });
        }
    }
    assert!(n_differ > 0);
}

/// The log files are removed after a shutdown, for example to change their
/// size, and the power fails or the process ends at each step while a start makes
/// new ones (log F4). The next start has all rows and keeps new ones, or
/// it is refused until somebody removes the files again.
#[test]
fn a_crash_while_log_files_are_made_anew() {
    let mut files = Files::new();
    let mut old = no_rows();
    Machine::run(|m| {
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(1..100, 1000), false).await;
            old = w.now;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        files = m.disk.files();
    });
    let remove_log = |files: &mut Files| {
        files.retain(|f, _| !f.to_str().unwrap().contains("ib_logfile"));
    };
    remove_log(&mut files);
    // Starts with new rows, and dies. Returns whether it started.
    let starts = |m: &Machine| {
        let mut now = None;
        m.live_until(false, async |e| {
            let Ok(e) = e else { return };
            let mut w = Work::new(e, old.clone());
            w.check().await;
            w.run(&put(200..230, 2000), false).await;
            now = Some(w.now);
        });
        let Some(now) = now else { return false };
        m.live(async |e| Work::new(e, now).check().await);
        true
    };
    for kill in [false, true] {
        let (mut n_refused, mut n_started) = (0, 0);
        for n in 0.. {
            Machine::run_on(Some(&files), |m| {
                m.disk.fail_after(n);
                m.live_until(kill, async |_| panic!("the start has ended"));
                if starts(&m) {
                    n_started += 1;
                    return;
                }
                (n_refused, n_started) = (n_refused + 1, 0);
                let mut files = m.disk.files();
                remove_log(&mut files);
                Machine::run_on(Some(&files), |m| assert!(starts(&m)));
            });
            // Both checkpoints are written soon after the last refusal.
            if n_refused > 0 && n_started == 10 {
                break;
            }
        }
        assert!(n_refused > 5, "only {n_refused}");
    }
}

/// A commit writes the last block of the log again, with more in it, and the
/// blocks after it, and the power fails. Any of the sectors can be on the disk
/// or not (log A6).
#[test]
fn a_torn_write_of_the_last_log_block() {
    for n_rows in [1, 5] {
        let (mut old, mut both) = (no_rows(), no_rows());
        let (mut before, mut after) = (Files::new(), Files::new());
        Machine::run(|m| {
            m.live(async |e| {
                let mut w = Work::new(e.clone(), no_rows());
                w.run(&put(1..30, 1000), false).await;
                old = w.now.clone();
                before = m.disk.files();
                let written = m.events.pause_at(|d: &DiskWrite| {
                    d.file.to_str().unwrap().contains("ib_logfile")
                });
                let ops = put(100..100 + n_rows, 1000);
                let trx = begin(&e).await;
                w.change(&trx, &ops, false).await;
                ops.iter().for_each(|op| apply(&mut w.now, op));
                both = w.now;
                tokio::spawn(trx.commit());
                written.reached().await;
                after = m.disk.files();
                m.disk.cut_power();
            });
        });
        let mut sectors: Vec<_> = Vec::new();
        for (file, old) in &before {
            let pairs = old.chunks(512).zip(after[file].chunks(512));
            for (i, (old, new)) in pairs.enumerate() {
                if old != new {
                    sectors.push((file.clone(), 512 * i));
                }
            }
        }
        // The first one had something in it already.
        let (file, at) = &sectors[0];
        assert!(before[file][*at..*at + 512].iter().any(|b| *b != 0));
        assert!(sectors.len() > 1);
        let n = sectors.len();
        // The first `i`, all but the first `i`, and all but one.
        let mut cases: Vec<Vec<bool>> = Vec::new();
        for i in 0..=n {
            cases.push((0..n).map(|k| k < i).collect());
            cases.push((0..n).map(|k| k >= i).collect());
            cases.push((0..n).map(|k| k != i).collect());
        }
        cases.sort();
        cases.dedup();
        for case in cases {
            let mut files = before.clone();
            for ((file, at), _) in
                sectors.iter().zip(&case).filter(|(_, there)| **there)
            {
                let place = *at..*at + 512;
                files.get_mut(file).unwrap()[place.clone()]
                    .copy_from_slice(&after[file][place]);
            }
            let complete = case.iter().all(|there| *there);
            let now = if complete { &both } else { &old };
            Machine::run_on(Some(&files), |m| {
                m.live(async |e| Work::new(e, now.clone()).check().await);
            });
        }
    }
}

/// Creates a table with one row, and commits.
pub(super) async fn create_new(
    e: Engine,
    name: &'static str,
) -> api::Result<()> {
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await?;
    let mut s = TableSchema::new(name, TblFmt::Compact, 0)?;
    let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
    s.add_col("v", ColType::Int, attr, 0, 4)?;
    trx.table_create(&s).await?;
    trx.commit().await?;
    let trx = begin(&e).await;
    let mut c = e.open_table(name, Some(&trx)).await?;
    let mut row = c.clust_read_tuple_create();
    row.write_u32(0, 7)?;
    c.insert_row(&row).await?;
    drop(c);
    trx.commit().await
}

/// The row of such a table.
async fn row_of_new(e: &Engine, name: &str) -> api::Result<u32> {
    let trx = begin(e).await;
    let mut c = e.open_table(name, Some(&trx)).await?;
    let mut row = c.clust_read_tuple_create();
    c.first().await?;
    c.read_row(&mut row).await?;
    let v = row.read_u32(0)?.unwrap();
    drop(c);
    trx.commit().await?;
    Ok(v)
}

async fn drop_new(e: &Engine, name: &str) -> api::Result<()> {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await?;
    trx.table_drop(name).await?;
    trx.commit().await
}

/// The power fails after a CREATE TABLE whose commit doesn't wait for the log
/// (tables C1). Before the file gets the name of the table, the commit is
/// durable, so no such file is left without a table.
#[test]
fn a_file_has_its_name_only_after_a_durable_commit() {
    Machine::run(|m| {
        m.live(async |e| {
            e.cfg_set("flush_log_at_trx_commit", api::CfgValue::Ulong(0))
                .unwrap();
            create_new(e, "db/new").await.unwrap();
            assert!(m.disk.files().keys().any(|f| f.ends_with("db/new.ibd")));
            m.disk.cut_power();
        });
        m.live(async |e| {
            e.table_get_id("db/new").await.unwrap();
        });
    });
}

/// The engine dies while it creates the file of a table, whose first page is
/// not there yet, or only in part (tables C3, log D7). The start deletes the
/// file, and the table can be created.
#[test]
fn a_file_without_its_first_page() {
    let mut files = Files::new();
    let mut now = no_rows();
    let is_new = |f: &Path| ddl_file_space(f).is_some();
    Machine::run(|m| {
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(1..30, 1000), false).await;
            now = w.now;
            let asked =
                m.events.pause_at(move |a: &WriteAsked| is_new(&a.file));
            tokio::spawn(create_new(e, "db/new"));
            asked.reached().await;
            files = m.disk.files();
            m.disk.cut_power();
        });
    });
    let (file, empty) = files.iter().find(|(f, _)| is_new(f)).unwrap();
    let (file, full) = (file.clone(), empty.len());
    assert!(full > UNIV_PAGE_SIZE && empty.iter().all(|b| *b == 0));
    let mut left: Vec<_> =
        [0, 100, 1024, UNIV_PAGE_SIZE, full].map(|len| vec![0; len]).into();
    // The power failed during the write of the page, or right after it.
    let first = fil_initial_page0(ddl_file_space(&file).unwrap(), 0, 0);
    for n in [512, UNIV_PAGE_SIZE / 2, UNIV_PAGE_SIZE] {
        let mut part = vec![0; full];
        part[..n].copy_from_slice(&first[..n]);
        left.push(part);
    }
    for content in left {
        files.insert(file.clone(), content);
        Machine::run_on(Some(&files), |m| {
            m.live(async |e| {
                Work::new(e.clone(), now.clone()).check().await;
                let r = row_of_new(&e, "db/new").await;
                assert_eq!(r.unwrap_err(), DbErr::TableNotFound);
                assert!(!m.disk.files().keys().any(|f| is_new(f)));
                create_new(e, "db/new").await.unwrap();
                m.disk.cut_power();
                std::future::pending().await
            });
            m.live(async |e| {
                assert_eq!(row_of_new(&e, "db/new").await.unwrap(), 7);
                Work::new(e, now.clone()).check().await;
            });
        });
    }
}

/// The start deletes a file without its first page. A table in another
/// database gets the space of the file, and the power fails. The file doesn't
/// come back: the next start would take it for the file of that table.
#[test]
fn a_deleted_file_without_its_first_page_stays_away() {
    let mut files = Files::new();
    let new_file = |files: &Files| {
        files.keys().find(|f| ddl_file_space(f).is_some()).cloned()
    };
    Machine::run(|m| {
        m.live(async |e| {
            for db in ["db", "d2"] {
                e.database_create(db).await.unwrap();
            }
            create_new(e.clone(), "d2/old").await.unwrap();
            let asked = m
                .events
                .pause_at(|a: &WriteAsked| ddl_file_space(&a.file).is_some());
            tokio::spawn(create_new(e, "db/new"));
            asked.reached().await;
            files = m.disk.files();
            m.disk.cut_power();
        });
    });
    let left = new_file(&files).unwrap();
    assert!(files[&left].iter().all(|b| *b == 0));
    Machine::run_on(Some(&files), |m| {
        m.live(async |e| {
            assert_eq!(new_file(&m.disk.files()), None);
            create_new(e.clone(), "d2/new").await.unwrap();
            let srv = e.srv().unwrap();
            let t = srv.dict.table_check_if_in_cache(b"d2/new").unwrap();
            assert_eq!(Some(t.space), ddl_file_space(&left));
            m.disk.cut_power();
            std::future::pending().await
        });
        m.live(async |e| {
            assert_eq!(row_of_new(&e, "d2/new").await.unwrap(), 7);
            assert_eq!(new_file(&m.disk.files()), None);
        });
    });
}

/// The log has a new table, but the file is missing or short (tables C20). A
/// lost table can't be opened, but it is still in the dictionary, so it can be
/// dropped. A dropped one isn't. What the log has of a short file comes back.
#[test]
fn a_file_that_is_lost() {
    let mut files = Files::new();
    let mut dropped = Files::new();
    let mut now = no_rows();
    let is_new = |f: &Path| f.ends_with("db/new.ibd");
    Machine::run(|m| {
        m.live(async |e| {
            let mut w = Work::new(e.clone(), no_rows());
            w.run(&put(1..30, 1000), false).await;
            now = w.now;
            create_new(e.clone(), "db/new").await.unwrap();
            files = m.disk.files();
            drop_new(&e, "db/new").await.unwrap();
            // The drop deletes the file in the background.
            tokio::time::sleep(Duration::from_secs(5)).await;
            dropped = m.disk.files();
            m.disk.cut_power();
        });
    });
    assert!(!dropped.keys().any(|f| is_new(f)));
    let (file, full) = files.iter().find(|(f, _)| is_new(f)).unwrap();
    let (file, full) = (file.clone(), full.clone());
    let start =
        |files: &Files,
         test: &(dyn Fn(Engine) -> BoxFuture<'static, ()> + Sync)| {
            Machine::run_on(Some(files), |m| {
                m.live(async |e| {
                    let trace = m.events.trace();
                    let log = trace.all::<LogRecovered>().last().unwrap();
                    assert!(log.checkpoint < log.up_to);
                    Work::new(e.clone(), now.clone()).check().await;
                    test(e).await;
                });
            });
        };
    start(&dropped, &|e| {
        Box::pin(async move {
            let r = drop_new(&e, "db/new").await;
            assert_eq!(r.unwrap_err(), DbErr::TableNotFound);
        })
    });
    for len in [None, Some(0), Some(100)] {
        files.remove(&file);
        if let Some(len) = len {
            files.insert(file.clone(), full[..len].to_vec());
        }
        start(&files, &|e| {
            Box::pin(async move {
                assert!(row_of_new(&e, "db/new").await.is_err());
                drop_new(&e, "db/new").await.unwrap();
                create_new(e.clone(), "db/new").await.unwrap();
                assert_eq!(row_of_new(&e, "db/new").await.unwrap(), 7);
            })
        });
    }
    for n_pages in [1, 2] {
        let short = full[..n_pages * UNIV_PAGE_SIZE].to_vec();
        assert!(short.len() < full.len());
        files.insert(file.clone(), short);
        start(&files, &|e| {
            Box::pin(async move {
                assert_eq!(row_of_new(&e, "db/new").await.unwrap(), 7);
            })
        });
    }
}
