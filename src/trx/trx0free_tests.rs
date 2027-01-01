//! Tests of the freeing of large undo segments: it takes many
//! mini-transactions, and the engine can die between any two of them.

use std::sync::Arc;

use pretty_assertions::assert_eq;
use rstest::rstest;
use tempfile::TempDir;

use crate::{
    fil::fil0types::FILL_NULL,
    fsp::{
        fsp0ahead::ahead,
        fsp0fsp::{FspHeader, FspList, fsp_validate},
        fsp0sys::create_system_tablespace,
        fsp0types::FSP_EXTENT_SIZE,
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::DbErr,
    lock::{lock0lock::LockSys, lock0trx::IsolationLevel},
    mtr::mtr0env::EnvMtr,
    read::read0read::ReadView,
    tests::{
        test0event::{ChangesCommitted, Recorder},
        test0pool::{BIG_SPACE_POOL, PoolFixture, PoolOpts},
    },
    trx::{
        trx0purge::{MAX_FREED, PurgeRec, RowPurge, TrxPurge},
        trx0rec::{
            ModifyOp, ModifyRec, NoExtern, RollPtr, UPD_NODE_NO_ORD_CHANGE,
            UndoField,
        },
        trx0roll::{RowUndo, UndoRecToApply, try_truncate},
        trx0rseg::RsegHeader,
        trx0sys::TrxSys,
        trx0trx::{Trx, TrxUndoLogs},
        trx0types::TrxSavept,
        trx0undo::trx_undo_add_page,
    },
};

const RSEG_PAGE: u32 = 6;

/// Counts the records that purge hands over. Nothing is ever undone.
#[derive(Default)]
struct Rows(usize);

impl RowPurge for Rows {
    async fn purge(
        &mut self,
        _: &PurgeRec,
        _: &ReadView,
    ) -> Result<(), DbErr> {
        self.0 += 1;
        Ok(())
    }
}

impl RowUndo for Rows {
    async fn undo_insert(
        &mut self,
        _: &Trx,
        _: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        unreachable!()
    }
    async fn undo_modify(
        &mut self,
        _: &Trx,
        _: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        unreachable!()
    }
}

/// A database with nothing but the system tablespace.
pub(super) struct Db {
    pub(super) fx: PoolFixture,
    pub(super) sys: TrxSys,
    pub(super) recovered: Vec<Arc<Trx>>,
}

impl Db {
    fn opts(log_buf: usize) -> PoolOpts {
        let mut opts = PoolOpts::new(BIG_SPACE_POOL, 256);
        opts.log_file_size = 1 << 20;
        opts.log_buf = log_buf;
        opts
    }

    pub(super) async fn create(log_buf: usize) -> Db {
        let fx = PoolFixture::create(&Self::opts(log_buf), &[(0, 640)]).await;
        let io = fx.env();
        let mut m = io.mtr().await.unwrap();
        waiting(&mut m, |io| create_system_tablespace(io, 640)).await.unwrap();
        m.commit().await.unwrap();
        Self::on(fx).await
    }

    async fn on(fx: PoolFixture) -> Db {
        let r = TrxSys::open(fx.env(), LockSys::new()).await;
        let (sys, recovered) = r.unwrap();
        Db { fx, sys, recovered }
    }

    /// Starts with the files that a killed engine has left.
    pub(super) async fn start(files: TempDir, log_buf: usize) -> Db {
        let r = PoolFixture::open(files, &[0], &Self::opts(log_buf)).await;
        Self::on(r.unwrap().0).await
    }

    /// The files as they are now, with all of the log.
    pub(super) async fn files(&self) -> TempDir {
        let log = &self.fx.log;
        log.flush_up_to(log.get_lsn()).await.unwrap();
        let copy = tempfile::tempdir().unwrap();
        for f in std::fs::read_dir(self.fx.dir.path()).unwrap() {
            let f = f.unwrap();
            std::fs::copy(f.path(), copy.path().join(f.file_name())).unwrap();
        }
        copy
    }

    async fn clean_up_recovered(&self) {
        let mut rows = Rows::default();
        let sys = &self.sys;
        let r = sys.rollback_or_clean_recovered(&self.recovered, &mut rows);
        r.await.unwrap();
    }

    /// Returns the number of records that were purged.
    async fn purge(&self) -> usize {
        let mut rows = Rows::default();
        TrxPurge::new(&self.sys).run_until_idle(&mut rows).await.unwrap();
        rows.0
    }

    /// The extents and the pages of shared extents that are in use, and the
    /// size of the rollback segment. Its history and its slots are empty.
    async fn used(&self) -> (u32, u32, u32) {
        let mut m = self.sys.io().mtr().await.unwrap();
        waiting(&mut m, |io| fsp_validate(io, 0)).await.unwrap();
        let p = m.page(0, RSEG_PAGE).await.unwrap();
        let h = RsegHeader::new_checked(p).unwrap();
        assert_eq!((h.history().len(), h.history_size()), (0, 0));
        assert!((0..1024).all(|n| h.undo_slot(n) == FILL_NULL));
        assert_eq!(self.sys.history_len(), 0);
        let h = FspHeader::new_checked(m.page(0, 0).await.unwrap()).unwrap();
        let n_extents = h.free_limit() / FSP_EXTENT_SIZE as u32
            - h.list(FspList::Free).len();
        let n_pages = h.frag_n_used();
        m.commit().await.unwrap();
        let curr_size = self.sys.rseg(0).unwrap().lock().curr_size;
        (n_extents, n_pages, curr_size)
    }

    pub(super) async fn begin(&self) -> Arc<Trx> {
        self.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap()
    }

    /// Runs `work`, and returns the files after each of its
    /// mini-transactions.
    async fn files_after_each_step(
        &self,
        work: impl Future<Output = ()>,
    ) -> Vec<TempDir> {
        let events = Recorder::default();
        let _listening = events.listen();
        let mut all = Vec::new();
        let next = || events.pause_at(|c: &ChangesCommitted| c.lsns.is_some());
        let mut pause = next();
        let steps = async {
            loop {
                let stopped = pause.reached().await;
                all.push(self.files().await);
                pause = next();
                drop(stopped);
            }
        };
        tokio::select! {
            () = work => {}
            () = steps => {}
        }
        all
    }
}

async fn insert(trx: &Trx) {
    trx.report_insert(42, &[UndoField::new(b"a")]).await.unwrap();
}

/// An update that purge has nothing to do for, or a delete mark, of a row
/// with an old value of `size` bytes.
async fn update(trx: &Trx, del_mark: bool, size: usize) {
    let old = vec![1; size];
    let rec = ModifyRec {
        fields: vec![
            UndoField::new(b"a"),
            UndoField::new(&[0, 0, 0, 0, 0, 7]),
            UndoField::new(&[0x80, 0, 0, 0, 6, 0, 0x56]),
            UndoField::new(&old),
        ],
        n_unique: 1,
        info_bits: 0,
        trx_id: 7,
        roll_ptr: RollPtr::new(true, 0, 6, 0x56).to_u64(),
        ord_part: &[true, false, false, true],
        ord_fields: &[0, 3],
    };
    let (op, cmpl) = match del_mark {
        true => (ModifyOp::DelMark, 0),
        false => (ModifyOp::Update(&[3]), UPD_NODE_NO_ORD_CHANGE),
    };
    trx.report_modify(42, &rec, op, cmpl, &mut NoExtern).await.unwrap();
}

/// Gives the undo log of `trx` `n` more pages.
async fn grow(sys: &TrxSys, trx: &Trx, n: u32) {
    for _ in 0..n {
        let step = |m: &mut EnvMtr<'_>| {
            let mut logs = trx.undo_logs();
            let logs = &mut *logs;
            let undo = logs.insert_undo.as_mut().or(logs.update_undo.as_mut());
            let undo = undo.unwrap();
            let mut rseg = sys.rseg(0).unwrap().lock();
            let (page, new, pages) = ahead!(m, {
                let (mut new, mut pages) = (undo.clone(), rseg.pages);
                trx_undo_add_page(m, &mut pages, &mut new)
                    .map(|page| (page, new, pages))
            })?;
            assert_ne!(page, FILL_NULL);
            (*undo, rseg.pages) = (new, pages);
            Ok(())
        };
        sys.io().step(step).await.unwrap();
    }
}

/// The engine dies after each mini-transaction that frees a part of an undo
/// segment. The next start, and the purge after it, must free the rest, and
/// purge must not read the log again (T-P15, T-X12).
#[rstest]
#[case::commit("commit")]
#[case::start("start")]
#[case::purge("purge")]
#[case::purge_of_delete_marks("purge of delete marks")]
#[tokio::test]
async fn a_crash_while_an_undo_segment_is_freed(#[case] op: &str) {
    const BUF: usize = 256 << 10;
    let mut db = Db::create(BUF).await;
    let empty = db.used().await;
    let work = match op {
        "commit" | "start" => {
            let trx = db.begin().await;
            insert(&trx).await;
            grow(&db.sys, &trx, 200).await;
            let commit = async { trx.commit().await.unwrap() };
            let mut files = db.files_after_each_step(commit).await;
            if op == "start" {
                // The first one is the commit itself.
                db = Db::start(files.swap_remove(1), BUF).await;
                assert_eq!(db.recovered.len(), 1);
                files =
                    db.files_after_each_step(db.clean_up_recovered()).await;
            }
            files
        }
        _ => {
            // Purge passes this log, and cuts it off with the next one, which
            // is in the same segment.
            let trx = db.begin().await;
            update(&trx, false, 10).await;
            trx.commit().await.unwrap();
            let trx = db.begin().await;
            if op == "purge" {
                update(&trx, false, 10).await;
                grow(&db.sys, &trx, 200).await;
            } else {
                // One batch reads all of it, and then frees it as a whole.
                for _ in 0..30 {
                    update(&trx, true, 7000).await;
                }
            }
            trx.commit().await.unwrap();
            let n = if op == "purge" { 0 } else { 30 };
            let purge = async { assert_eq!(db.purge().await, n) };
            db.files_after_each_step(purge).await
        }
    };
    assert_eq!(db.used().await, empty);
    assert!(work.len() > 12, "{} steps", work.len());
    for (i, files) in work.into_iter().enumerate() {
        let db = Db::start(files, BUF).await;
        db.clean_up_recovered().await;
        assert_eq!(db.purge().await, 0, "purged again after step {i}");
        assert_eq!(db.used().await, empty, "after step {i}");
    }
}

/// The cut frees [`MAX_FREED`] undo segments in one mini-transaction. If the
/// engine dies after any of these, or in the middle of the log of one, the next
/// purge frees the rest.
#[tokio::test]
async fn a_crash_while_undo_segments_are_freed_together() {
    const BUF: usize = 256 << 10;
    const SEGMENTS: usize = 3 * MAX_FREED + 1;
    let db = Db::create(BUF).await;
    let empty = db.used().await;
    for _ in 0..SEGMENTS {
        let trx = db.begin().await;
        // So large that no other log comes into the same segment.
        update(&trx, false, 13_000).await;
        trx.commit().await.unwrap();
    }
    let before = db.files().await;
    let begin = db.fx.log.get_lsn();
    let purge = async { assert_eq!(db.purge().await, 0) };
    let mut files = db.files_after_each_step(purge).await;
    assert_eq!(db.used().await, empty);
    // Each group is one step, and the last one may only find the end.
    assert!((4..=5).contains(&files.len()), "{} steps", files.len());
    let bytes = (db.fx.log.get_lsn() - begin) / 4;
    println!("{bytes} bytes of log for each group");
    assert!(bytes < 8 << 10, "{bytes}");

    // The log as it is if only a part of a group's last blocks has come to the
    // disk. No page has been written since.
    files.insert(0, before);
    let mut n_torn = 0;
    for i in 1..files.len() {
        let read = |dir: &TempDir| {
            std::fs::read(dir.path().join("ib_logfile0")).unwrap()
        };
        let (old, mut log) = (read(&files[i - 1]), read(&files[i]));
        let changed: Vec<usize> = (0..log.len() / 512)
            .filter(|b| old[b * 512..][..512] != log[b * 512..][..512])
            .collect();
        for b in &changed[changed.len() / 2..] {
            let block = b * 512..(b + 1) * 512;
            log[block.clone()].copy_from_slice(&old[block]);
        }
        if changed.len() > 1 {
            n_torn += 1;
            let dir = tempfile::tempdir().unwrap();
            for f in std::fs::read_dir(files[i].path()).unwrap() {
                let f = f.unwrap();
                std::fs::copy(f.path(), dir.path().join(f.file_name()))
                    .unwrap();
            }
            std::fs::write(dir.path().join("ib_logfile0"), log).unwrap();
            let db = Db::start(dir, BUF).await;
            assert!(db.sys.history_len() > 0, "nothing was torn in step {i}");
            assert_eq!(db.purge().await, 0);
            assert_eq!(db.used().await, empty, "in the middle of step {i}");
        }
    }
    assert!(n_torn >= 3, "{n_torn}");
    for (i, files) in files.into_iter().enumerate() {
        let db = Db::start(files, BUF).await;
        assert_eq!(db.purge().await, 0);
        assert_eq!(db.used().await, empty, "after step {i}");
    }
}

/// The numbers of the undo records that a rollback has undone.
#[derive(Default)]
struct Undone(Vec<u64>);

impl RowUndo for Undone {
    async fn undo_insert(
        &mut self,
        _: &Trx,
        r: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        self.0.push(r.pars.undo_no);
        Ok(())
    }
    async fn undo_modify(
        &mut self,
        _: &Trx,
        r: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        self.0.push(r.pars.undo_no);
        Ok(())
    }
}

/// Writes `n` large undo records, in turn for an insert and an update.
async fn fill_both_logs(trx: &Trx, n: u64) {
    for i in 0..n {
        if i % 2 == 0 {
            let key = [UndoField::new(&[1; 3000])];
            trx.report_insert(42, &key).await.unwrap();
        } else {
            update(trx, false, 3000).await;
        }
    }
}

/// A rollback frees each page of both undo logs in a mini-transaction of its
/// own, and the engine dies after each of them. The next start undoes the
/// rest, also what the rollback has kept because it went only to a savepoint,
/// and all pages are free. Mostly a page is freed as soon as its records are
/// undone. `all_at_the_end`: that has failed so far, for example because a page
/// couldn't be read.
#[rstest]
#[tokio::test]
async fn a_crash_while_a_rollback_frees_undo_pages(
    #[values(0, 5)] savept: u64,
    #[values(false, true)] all_at_the_end: bool,
) {
    const BUF: usize = 256 << 10;
    const N: u64 = 40;
    let db = Db::create(BUF).await;
    let empty = db.used().await;
    let trx = db.begin().await;
    fill_both_logs(&trx, N).await;
    let sizes = |logs: &TrxUndoLogs| {
        [&logs.insert_undo, &logs.update_undo]
            .map(|u| u.as_ref().unwrap().size)
    };
    let sum = |sizes: [u32; 2]| sizes.iter().sum::<u32>();
    let before = sizes(&trx.undo_logs());
    assert!(before.iter().all(|n| *n >= 4), "{before:?} pages");
    let mut undone = Undone::default();
    let limit = Some(TrxSavept { least_undo_no: savept });
    let rollback = async {
        if all_at_the_end {
            trx.set_undo_no_pub(&mut trx.lock_inner(), savept);
            try_truncate(&db.sys, &trx).await.unwrap();
        } else {
            trx.general_rollback(limit, &mut undone).await.unwrap();
            assert!(undone.0.iter().copied().eq((savept..N).rev()));
        }
    };
    let steps = db.files_after_each_step(rollback).await;
    let after = sum(sizes(&trx.undo_logs()));
    let mut left_pages = sum(before);
    assert!(after < left_pages);
    for (i, files) in steps.into_iter().enumerate() {
        let db = Db::start(files, BUF).await;
        let n = sum(sizes(&db.recovered[0].undo_logs()));
        assert!(left_pages - n <= 1, "step {i} freed {}", left_pages - n);
        left_pages = n;
        let mut undone = Undone::default();
        let sys = &db.sys;
        let r = sys.rollback_or_clean_recovered(&db.recovered, &mut undone);
        r.await.unwrap();
        let left = undone.0;
        assert!(left.is_sorted_by(|a, b| a > b), "step {i}: {left:?}");
        let kept: Vec<_> = (0..savept).rev().collect();
        assert!(left.ends_with(&kept), "step {i}: {left:?}");
        // The empty update log is in the history, and both segments can be
        // cached. Purge cuts the log off with the next one, and the segments
        // are then too large to be cached.
        let trx = db.begin().await;
        fill_both_logs(&trx, N).await;
        trx.commit().await.unwrap();
        assert_eq!(db.purge().await, 0, "step {i}");
        assert_eq!(db.used().await, empty, "after step {i}");
    }
    assert_eq!(left_pages, after);
}

/// An undo record is lost. A rollback finds that, but for one case: after a
/// crash, a record that is above all inserts can be an insert that the rollback
/// before the crash has cut off.
#[rstest]
#[case::above_the_inserts(3, true)]
#[case::above_an_insert(1, false)]
#[tokio::test]
async fn a_lost_undo_record_is_found(
    #[case] lost: u64,
    #[case] passes: bool,
    #[values(false, true)] recovered: bool,
) {
    const BUF: usize = 256 << 10;
    let mut db = Db::create(BUF).await;
    let trx = db.begin().await;
    for i in 0..5 {
        if i == lost {
            trx.set_undo_no_pub(&mut trx.lock_inner(), i + 1);
        } else if i == 2 {
            insert(&trx).await;
        } else {
            update(&trx, false, 10).await;
        }
    }
    let mut undone = Undone::default();
    let r = if recovered {
        db = Db::start(db.files().await, BUF).await;
        let sys = &db.sys;
        sys.rollback_or_clean_recovered(&db.recovered, &mut undone).await
    } else {
        trx.rollback(&mut undone).await
    };
    if passes && recovered {
        assert_eq!((r, undone.0), (Ok(()), vec![4, 2, 1, 0]));
    } else {
        let before: Vec<_> = (lost + 1..5).rev().collect();
        assert_eq!((r, undone.0), (Err(DbErr::Corruption), before));
    }
}

/// The log of freeing the segment is larger than what one mini-transaction
/// may write, which is half the log buffer (log A16).
#[rstest]
#[case::commit("commit")]
#[case::start("start")]
#[case::purge("purge")]
#[tokio::test]
async fn an_undo_segment_larger_than_the_log_buffer(#[case] op: &str) {
    const BUF: usize = 16 << 10;
    // Creating a database needs a larger one.
    let files = Db::create(256 << 10).await.files().await;
    let mut db = Db::start(files, BUF).await;
    let empty = db.used().await;
    let trx = db.begin().await;
    if op == "purge" {
        update(&trx, false, 10).await;
    } else {
        insert(&trx).await;
    }
    grow(&db.sys, &trx, 5000).await;
    if op == "start" {
        let events = Recorder::default();
        let _listening = events.listen();
        let committed =
            events.pause_at(|c: &ChangesCommitted| c.lsns.is_some());
        let files = tokio::select! {
            _ = trx.commit() => unreachable!(),
            files = async {
                let _stopped = committed.reached().await;
                db.files().await
            } => files,
        };
        db = Db::start(files, BUF).await;
        assert_eq!(db.recovered.len(), 1);
        db.clean_up_recovered().await;
    } else {
        trx.commit().await.unwrap();
    }
    let before = db.fx.log.get_lsn();
    db.purge().await;
    if op == "purge" {
        let written = db.fx.log.get_lsn() - before;
        assert!(written > BUF as u64 / 2, "only {written} bytes of log");
    }
    assert_eq!(db.used().await, empty);
}
