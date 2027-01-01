//! An undo record is written without waiting if that is possible, and in the
//! ordinary way if not. Nobody can see which one it was.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
};

use pretty_assertions::assert_eq;
use rstest::rstest;

use super::trx0free_tests::Db;
use crate::{
    fsp::fsp0fsp::fsp_validate,
    fut::fut0fut::{FilePages, PageLatch, waiting},
    innodb::innodb0types::{DbErr, PageId},
    lock::lock0trx::LockTrx,
    mtr::mtr0env::EnvMtr,
    tests::{
        test0event::{Recorder, UndoPut},
        test0rules::{Plant, plant},
    },
    trx::{
        trx0rec::{
            ModifyOp, ModifyRec, RollPtr, UPD_NODE_NO_ORD_CHANGE, UndoField,
        },
        trx0roll::{RowUndo, UndoRecToApply},
        trx0trx::Trx,
    },
};

/// What somebody else has when the undo record is written.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Busy {
    Nothing,
    Page,
}

fn poll_once<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}

fn key(i: usize) -> Vec<u8> {
    vec![i as u8; 1 + i * 37 % 900]
}

/// Writes undo record `i`, while somebody has `busy` at first.
async fn write(db: &Db, trx: &Trx, i: usize, busy: Busy) -> RollPtr {
    let key = key(i);
    let key = [UndoField::new(&key)];
    // As a change of a row does. It waits for a full log buffer.
    let _room = db.sys.io().room().await.unwrap();
    let mut f = pin!(trx.report_insert(42, &key));
    let polled = match busy {
        Busy::Nothing => Poll::Pending,
        Busy::Page => {
            let logs = trx.undo_logs();
            let page_no = logs.insert_undo.as_ref().unwrap().last_page_no;
            drop(logs);
            let mut m = db.sys.io().mtr().await.unwrap();
            m.page_mut(0, page_no).await.unwrap();
            let polled = poll_once(f.as_mut());
            m.commit().await.unwrap();
            polled
        }
    };
    assert!(polled.is_pending(), "record {i} didn't wait");
    f.await.unwrap()
}

/// The undo numbers and keys that a rollback finds.
#[derive(Default)]
struct Undone(Vec<(u64, Vec<u8>)>);

impl RowUndo for Undone {
    async fn undo_insert(
        &mut self,
        _: &Trx,
        r: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        let rec = crate::trx::trx0rec::trx_undo_rec_parse(&r.rec, 1)?;
        let key = rec.row_ref[0].data.unwrap().to_vec();
        self.0.push((rec.pars.undo_no, key));
        Ok(())
    }
    async fn undo_modify(
        &mut self,
        _: &Trx,
        _: &UndoRecToApply,
    ) -> Result<(), DbErr> {
        unreachable!()
    }
}

/// The records fill several pages and more than the log buffer. The pages, the
/// log and what a restart undoes are the same, whoever has something.
#[tokio::test]
async fn an_undo_record_is_the_same_in_both_ways() {
    const N: usize = 120;
    const BUF: usize = 16 << 10;
    let mut results = Vec::new();
    for busy in [Busy::Nothing, Busy::Page] {
        // Creating a database needs a larger buffer.
        let files = Db::create(256 << 10).await.files().await;
        let db = Db::start(files, BUF).await;
        let trx = db.begin().await;
        let mut ptrs = vec![write(&db, &trx, 0, Busy::Nothing).await];
        for i in 1..N {
            ptrs.push(write(&db, &trx, i, busy).await);
        }
        assert_eq!(trx.undo_no(), N as u64);
        let logs = trx.undo_logs();
        let undo = logs.insert_undo.as_ref().unwrap();
        assert_ne!(undo.last_page_no, undo.hdr_page_no);
        drop(logs);
        let mut pages = Vec::new();
        let mut m = db.sys.io().mtr().await.unwrap();
        for page_no in 0..100 {
            pages.push(m.page(0, page_no).await.unwrap().to_vec());
        }
        m.commit().await.unwrap();
        let lsn = db.fx.log.get_lsn();
        // The engine dies, and the next start undoes the transaction.
        let db = Db::start(db.files().await, 256 << 10).await;
        let mut undone = Undone::default();
        let sys = &db.sys;
        let r = sys.rollback_or_clean_recovered(&db.recovered, &mut undone);
        r.await.unwrap();
        undone.0.reverse();
        let all: Vec<_> = (0..N).map(|i| (i as u64, key(i))).collect();
        assert!(undone.0 == all, "undone: {} records", undone.0.len());
        results.push((ptrs, pages, lsn));
    }
    let [free, waited] = results.try_into().unwrap();
    assert_eq!(free.0, waited.0);
    assert_eq!(free.2, waited.2);
    for (page_no, (a, b)) in free.1.iter().zip(&waited.1).enumerate() {
        assert!(a == b, "page {page_no} is different");
    }
}

/// Inserts, updates and delete marks in turn, whose records fill several pages.
/// The pages, the log and the memory are the same whether the records go
/// straight into their pages or not.
#[tokio::test]
async fn a_record_that_goes_straight_into_its_page_is_the_same() {
    const N: usize = 300;
    let mut results = Vec::new();
    for way in [None, Some(Plant::UndoPlanned)] {
        let events = Recorder::default();
        let _listening = events.listen();
        let n_put = Arc::new(AtomicUsize::new(0));
        let n = n_put.clone();
        let _ = events.pause_at(move |_: &UndoPut| {
            n.fetch_add(1, Ordering::Relaxed);
            false
        });
        let db = Db::create(256 << 10).await;
        let trx = db.begin().await;
        trx.get_id().await.unwrap();
        plant(way);
        let mut ptrs = Vec::new();
        for i in 0..N {
            let (key, old) = (key(i), key(i + 7));
            let fields = vec![
                UndoField::new(&key),
                UndoField::new(&[0, 0, 0, 0, 0, 7]),
                UndoField::new(&[0x80, 0, 0, 0, 6, 0, 0x56]),
                UndoField::new(&old),
                UndoField::null(),
            ];
            let rec = ModifyRec {
                n_unique: 1,
                info_bits: 0,
                trx_id: 7,
                roll_ptr: RollPtr::new(true, 0, 6, 0x56).to_u64(),
                ord_part: vec![true, false, false, true, false],
                ord_fields: vec![0, 3],
                fields,
            };
            let _room = db.sys.io().room().await.unwrap();
            let step = |m: &mut EnvMtr<'_>| {
                let ptr = match i % 4 {
                    0 | 1 => trx.undo_insert(m, 42, &rec.fields[..1]),
                    2 => {
                        let op = ModifyOp::Update(&[3, 4]);
                        let cmpl = (i % 8 / 4) as u8 * UPD_NODE_NO_ORD_CHANGE;
                        trx.undo_modify(m, 42, &rec, op, cmpl)
                    }
                    _ => trx.undo_modify(m, 42, &rec, ModifyOp::DelMark, 0),
                };
                Ok(ptr.expect("nobody else has the pages")?)
            };
            ptrs.push(db.sys.io().step(step).await.unwrap());
        }
        plant(None);
        assert_eq!(trx.undo_no(), N as u64);
        let logs = {
            let logs = trx.undo_logs();
            (logs.insert_undo.clone(), logs.update_undo.clone())
        };
        for log in [&logs.0, &logs.1] {
            assert!(log.as_ref().unwrap().size > 3);
        }
        let mut pages = Vec::new();
        let mut m = db.sys.io().mtr().await.unwrap();
        for page_no in 0..100 {
            pages.push(m.page(0, page_no).await.unwrap().to_vec());
        }
        m.commit().await.unwrap();
        let n = n_put.load(Ordering::Relaxed);
        results.push((ptrs, logs, db.fx.log.get_lsn(), pages, n));
    }
    let [put, planned] = results.try_into().unwrap();
    assert!(put.4 > N * 3 / 4, "{} records", put.4);
    assert_eq!(planned.4, 0);
    assert_eq!((put.0, put.1, put.2), (planned.0, planned.1, planned.2));
    for (page_no, (a, b)) in put.3.iter().zip(&planned.3).enumerate() {
        assert!(a == b, "page {page_no} is different");
    }
}

/// A step that wants a page for itself waits for those who read it. It doesn't
/// try again and again meanwhile, which nobody else in this thread would
/// survive.
#[tokio::test]
async fn a_step_waits_for_the_readers_of_its_page() {
    let db = Db::start(Db::create(256 << 10).await.files().await, 256 << 10);
    let db = db.await;
    let io = db.sys.io();
    let page = PageId { space_id: 0, page_no: 5 };
    let mut reader = io.read().await.unwrap();
    reader.latch_page(page, PageLatch::S).await.unwrap();
    let mut f = pin!(io.step(|m| m.try_latch(page, PageLatch::X)));
    assert!(poll_once(f.as_mut()).is_pending());
    reader.commit().await.unwrap();
    f.await.unwrap();
}

/// The record is written without another run on copies, so its place must have
/// all pages: those of a new segment, and a new page of a log.
#[rstest]
#[case::new_segment(0)]
#[case::new_page(1)]
fn the_place_of_an_undo_record_has_all_pages(#[case] first: usize) {
    let run = |bug| {
        let mut b = tokio::runtime::Builder::new_current_thread();
        let rt = b.enable_all().build().unwrap();
        rt.block_on(async {
            let db = Db::create(256 << 10).await;
            let trx = db.begin().await;
            for i in 0..60 {
                if i == first {
                    plant(bug);
                }
                write(&db, &trx, i, Busy::Nothing).await;
            }
            let logs = trx.undo_logs();
            let undo = logs.insert_undo.as_ref().unwrap();
            assert!(undo.size > 1);
        });
    };
    run(None);
    let bug = Some(Plant::UndoPageNotLatched);
    let r = catch_unwind(AssertUnwindSafe(|| run(bug)));
    plant(None);
    let why = r.unwrap_err();
    let why = why.downcast_ref::<String>().unwrap();
    assert!(why.contains("an undo page was latched late"), "{why}");
}

/// A step has found the place for a record, and stops for something else.
/// Before the next try, another transaction takes the cached segment. Pages
/// that a reservation has taken for nothing are still free afterwards.
#[tokio::test]
async fn a_step_finds_another_place_at_its_second_try() {
    let db = Db::create(256 << 10).await;
    let reserve = async |trx: &Trx, i: usize| {
        trx.get_id().await.unwrap();
        let key = key(i);
        let step = |m: &mut EnvMtr<'_>| {
            let key = [UndoField::new(&key)];
            trx.undo_reserve_insert(m, 42, &key).map(drop)
        };
        db.sys.io().step(step).await.unwrap();
    };
    let page_and_size = |trx: &Trx| {
        let logs = trx.undo_logs();
        let undo = logs.insert_undo.as_ref().unwrap();
        (undo.hdr_page_no, undo.size)
    };
    let first = db.begin().await;
    write(&db, &first, 0, Busy::Nothing).await;
    let (cached, _) = page_and_size(&first);
    first.commit().await.unwrap();

    let (a, b) = (db.begin().await, db.begin().await);
    reserve(&a, 0).await;
    write(&db, &b, 0, Busy::Nothing).await;
    for i in 0..60 {
        reserve(&a, i).await;
        write(&db, &a, i, Busy::Nothing).await;
        if i > 0 {
            write(&db, &b, i, Busy::Nothing).await;
        }
    }
    let ((page_a, size_a), (page_b, size_b)) =
        (page_and_size(&a), page_and_size(&b));
    assert_eq!(page_b, cached);
    assert_ne!(page_a, cached);
    assert!(size_a > 1);
    assert_eq!(size_a, size_b);
    let mut m = db.sys.io().mtr().await.unwrap();
    waiting(&mut m, |io| fsp_validate(io, 0)).await.unwrap();
    m.commit().await.unwrap();
}
