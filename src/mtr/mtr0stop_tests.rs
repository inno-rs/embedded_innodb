//! What is left of a step that fails or stops where it must not.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use rstest::rstest;

use crate::{
    btr::btr0io::PageLatch,
    buf::pool::{BufPool, BufferPool, LatchMode, PoolImpl},
    fil::fil0types::FILL_NULL,
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, fseg_alloc_free_page, fseg_create, fsp_header_init,
        },
        fsp0io::FspIo,
        fsp0types::Direction,
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{DbErr, PageId},
    log::log0room::LOG_ROOM_PER_TASK,
    mtr::{
        mtr0env::{EnvMtr, PageEnv, Waits},
        mtr0mtr::{LogSink, Mtr},
        mtr0stop::Stop,
        mtr0types::MtrLogMode,
    },
    page::page0types::PageWrite,
    tests::test0pool::PoolFixture,
    ut::ut0sync::yield_now,
};

const PAGE: PageId = PageId { space_id: 7, page_no: 9 };

/// A step fails after its first change. Half a change must not get into the
/// log, whatever the error is, so the engine stops.
#[rstest]
#[tokio::test]
async fn a_step_that_fails_after_a_change_stops_the_engine(
    #[values(DbErr::Corruption, DbErr::Error)] e: DbErr,
) {
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, 64)], 64, None).await;
    let env = PageEnv::from(fx.stack.clone());
    let r = env.step(|m| {
        m.try_latch(PAGE, PageLatch::X)?;
        m.held_mut(PAGE)?.write_u8(100, 1);
        Err::<(), _>(Stop::from(e.clone()))
    });
    assert_eq!(r.await, Err(e));
    assert!(fx.stack.env.has_stopped(), "half a change is in the log");
}

/// A file can't grow as far as an operation wants, which gives up. The others
/// still get all pages that there are, and then hear that there are no more.
#[tokio::test]
async fn an_old_failure_to_grow_is_forgotten() {
    let n = 1472;
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, n)], 64, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    waiting(&mut m, |io| fsp_header_init(io, 7, n, 0)).await.unwrap();
    let page_no = waiting(&mut m, |io| fseg_create(io, 7, 0, 1000)).await;
    let page_no = page_no.unwrap().unwrap();
    m.commit().await.unwrap();
    drop(m);

    let env = PageEnv::from(fx.stack.clone());
    let mut waits = Waits::new(&env);
    waits.wait(Stop::Grow(7, u32::MAX)).await.unwrap();
    assert!(waits.cannot_grow);
    // Its next try didn't know that.
    let r = waits.wait(Stop::Grow(7, u32::MAX)).await;
    assert_eq!(r, Err(DbErr::OutOfFileSpace));
    drop(waits);

    let header = FsegHeaderRef { page_no, off: 1000 };
    let mut last = 0;
    loop {
        let r = env.step(|m| {
            fseg_alloc_free_page(m, 7, header, last, Direction::FspUp)
        });
        match r.await.unwrap() {
            FILL_NULL => break,
            page_no => last = page_no,
        }
    }
    let (_, in_use) = fx.stack.env.fil.sizes(7).unwrap();
    assert_eq!(in_use, 31 * 64, "it could grow this far");
}

/// A step fails after a change that it calls whole, and the engine goes on. It
/// doesn't if something was changed after that, or if the change completes
/// nothing, because half of another one was there before.
#[rstest]
#[case::whole(false, false)]
#[case::changed_again(false, true)]
#[case::half_before(true, false)]
#[tokio::test]
async fn an_error_after_a_whole_change(
    #[case] was_half: bool,
    #[case] goes_on: bool,
) {
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, 64)], 64, None).await;
    let env = PageEnv::from(fx.stack.clone());
    let r = env.step(|m| {
        m.try_latch(PAGE, PageLatch::X)?;
        if was_half {
            m.held_mut(PAGE)?.write_u8(99, 1);
        }
        let half = m.has_half_change();
        m.held_mut(PAGE)?.write_u8(100, 1);
        m.whole_after(half);
        if goes_on {
            m.held_mut(PAGE)?.write_u8(101, 1);
        }
        Err::<(), _>(Stop::from(DbErr::OutOfFileSpace))
    });
    assert_eq!(r.await, Err(DbErr::OutOfFileSpace));
    assert_eq!(fx.stack.env.has_stopped(), was_half || goes_on);
    if !was_half && !goes_on {
        let mut m = fx.stack.mtr().await.unwrap();
        m.latch_page(PAGE, PageLatch::X).await.unwrap();
        assert_eq!(m.held(PAGE).unwrap()[100], 1);
        m.held_mut(PAGE).unwrap().write_u8(102, 1);
        m.commit().await.unwrap();
    }
}

/// Where a step can run.
#[derive(Debug, Clone, Copy)]
enum Loop {
    Step,
    Waiting,
}

/// A stop after a change is always a mistake. The engine stops before the
/// debug build panics, so a release build doesn't go on either.
#[rstest]
#[tokio::test]
async fn a_late_stop_stops_the_engine(
    #[values(Loop::Step, Loop::Waiting)] at: Loop,
) {
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, 64)], 64, None).await;
    let stack = fx.stack.clone();
    let n = Arc::new(AtomicUsize::new(0));
    let calls = n.clone();
    let run = tokio::spawn(async move {
        let mut m = stack.mtr().await.unwrap();
        let late = |m: &mut Mtr<'_, _, _>| late(m, &calls);
        match at {
            Loop::Step => {
                drop(m);
                let env = PageEnv::from(stack.clone());
                env.step(|m| match m {
                    EnvMtr::Pool(m) => self::late(m, &calls),
                    EnvMtr::Mem(_) => unreachable!("a pool"),
                })
                .await
            }
            Loop::Waiting => waiting(&mut m, late).await,
        }
    });
    let r = run.await;
    assert_eq!(r.is_err(), cfg!(debug_assertions), "{r:?}");
    assert!(fx.stack.env.has_stopped());
    assert_eq!(n.load(Ordering::SeqCst), 1, "it ran again");
}

fn late(
    m: &mut Mtr<'_, BufPool, LogSink>,
    calls: &AtomicUsize,
) -> Result<(), Stop> {
    m.try_latch(PAGE, PageLatch::X)?;
    calls.fetch_add(1, Ordering::SeqCst);
    m.held_mut(PAGE)?.write_u8(100, 1);
    Err(Stop::Page(PageId { page_no: 10, ..PAGE }))
}

/// A change that the step's own records don't show.
#[derive(Debug, Clone, Copy)]
enum Unseen {
    /// The caller has changed something before the step.
    Earlier,
    /// The step changes something without a record in the log.
    Unlogged,
}

/// Nobody waits in the middle of a mini-transaction, also if the step that
/// stops has written nothing to the log itself.
#[rstest]
#[tokio::test]
async fn a_stop_after_an_unseen_change_stops_the_engine(
    #[values(Unseen::Earlier, Unseen::Unlogged)] change: Unseen,
) {
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, 64)], 64, None).await;
    let stack = fx.stack.clone();
    let run = tokio::spawn(async move {
        let mut m = stack.mtr().await.unwrap();
        m.latch_page(PAGE, PageLatch::X).await.unwrap();
        if let Unseen::Earlier = change {
            m.held_mut(PAGE).unwrap().write_u8(100, 1);
        }
        let step = |m: &mut Mtr<'_, _, _>| {
            if let Unseen::Unlogged = change {
                m.set_log_mode(MtrLogMode::MtrLogNone);
                m.held_mut(PAGE)?.write_u8(100, 1);
            }
            Err::<(), _>(Stop::Page(PageId { page_no: 10, ..PAGE }))
        };
        let limit = Duration::from_millis(100);
        let r = tokio::time::timeout(limit, waiting(&mut m, step)).await;
        // Its end must not be what stops the engine.
        let has_stopped = stack.env.has_stopped();
        m.commit().await.ok();
        (r, has_stopped)
    });
    match run.await {
        Ok((r, has_stopped)) => assert!(has_stopped, "{r:?}"),
        Err(e) => {
            let e = e.into_panic();
            let why = e.downcast_ref::<String>().unwrap();
            assert!(why.contains("after a change"), "{why}");
        }
    }
    assert!(fx.stack.env.has_stopped());
}

/// The pages that a step has waited for stay in the pool until it is done, even
/// if everything else has to leave the pool before it can go on.
#[tokio::test]
async fn the_loop_keeps_its_pages() {
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, 256)], 64, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    let pool = &fx.stack.pool;
    let pages = [20, 21, 22].map(|no| PageId { page_no: no, ..PAGE });
    let mut n = 0;
    let step = |_: &mut Mtr<'_, _, _>| {
        n += 1;
        match n {
            1..=3 => Err(Stop::Page(pages[n - 1])),
            4 => Err(Stop::Frames(61)),
            _ => Ok(pages.map(|page| pool.peek(page))),
        }
    };
    let there = waiting(&mut m, step).await;
    assert_eq!(there, Ok([true; 3]));
    drop(m);
    pool.ensure_free(64).await.unwrap();
    assert_eq!(pages.map(|page| pool.peek(page)), [false; 3]);
}

/// While the loop waits, nothing is latched that the step has latched before.
#[tokio::test]
async fn a_wait_keeps_no_latch() {
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, 64)], 64, None).await;
    let pages = [20, 21].map(|no| PageId { page_no: no, ..PAGE });
    let mut other = fx.stack.mtr().await.unwrap();
    other.latch_page(pages[1], PageLatch::X).await.unwrap();
    let mut m = fx.stack.mtr().await.unwrap();
    let step = waiting(&mut m, |m| {
        for page in pages {
            m.try_latch(page, PageLatch::X)?;
        }
        Ok(())
    });
    let release = async {
        yield_now().await;
        // It waits for the second page.
        other.latch_page(pages[0], PageLatch::X).await.unwrap();
        other.commit().await.unwrap();
    };
    let limit = std::time::Duration::from_secs(5);
    let both = async { tokio::join!(step, release) };
    let r = tokio::time::timeout(limit, both).await;
    assert_eq!(r.expect("the step keeps the first page").0, Ok(()));
}

/// An operation keeps the only pages that can leave the pool, and needs another
/// one. It gives them up at once and doesn't wait for others first.
#[rstest]
#[tokio::test]
async fn kept_pages_are_given_up_without_a_wait(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    imp: PoolImpl,
) {
    let fx = PoolFixture::new(imp, &[(7, 64)], 16, None).await;
    let pool = &fx.stack.pool;
    let id = |page_no| PageId { space_id: 7, page_no };
    let env = PageEnv::from(fx.stack.clone());
    let mut waits = Waits::new(&env);
    for no in 1..4 {
        waits.wait(Stop::Page(id(no))).await.unwrap();
    }
    let mut others = Vec::new();
    for no in 10..10 + pool.stats().pages_free as u32 {
        others.push(pool.keep(id(no), LatchMode::Shared, true).await.unwrap());
    }
    let begin = Instant::now();
    waits.wait(Stop::Page(id(4))).await.unwrap();
    assert!(begin.elapsed() < Duration::from_secs(5), "it has waited");
    assert!(pool.peek(id(4)));
}

/// A step needs three pages and a new one, and the pool has only three frames
/// for it. After a few rounds it waits for all four together, until others have
/// left their pages.
#[tokio::test]
async fn a_step_in_circles_waits_for_all_its_frames() {
    let fx = PoolFixture::new(PoolImpl::Hash, &[(7, 64)], 16, None).await;
    let pool = &fx.stack.pool;
    let id = |page_no| PageId { space_id: 7, page_no };
    let mut others = Vec::new();
    for no in 10..10 + pool.stats().pages_free as u32 - 3 {
        others.push(pool.keep(id(no), LatchMode::Shared, true).await.unwrap());
    }
    let env = PageEnv::from(fx.stack.clone());
    let step = env.step(|m| {
        for no in 1..4 {
            m.try_latch(id(no), PageLatch::S)?;
        }
        FspIo::create_ahead(m, &[id(20)])
    });
    let release = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(others);
    };
    let (r, ()) = tokio::join!(step, release);
    r.unwrap();
}

/// A step that has waited for room in the log goes on with it, although others
/// wait for room at any time, and nobody overtakes them.
#[tokio::test]
async fn a_step_keeps_the_room_that_it_has_waited_for() {
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, 64)], 64, None).await;
    let env = PageEnv::from(fx.stack.clone());
    let read = env.read_step(|m| m.try_latch(PAGE, PageLatch::S));
    read.await.unwrap();
    let space = fx.log.with_state_locked(|log| log.space.clone());
    let _waiting = space.wait();
    assert!(fx.log.try_room(LOG_ROOM_PER_TASK).is_none());
    let mut n = 0;
    let step = env.step(|m| {
        n += 1;
        // Without an end, no timer would run.
        assert!(n < 10, "it gets room and gives it back");
        m.try_latch(PAGE, PageLatch::X)?;
        assert_eq!(space.reserved(), LOG_ROOM_PER_TASK);
        Ok(())
    });
    step.await.unwrap();
    assert_eq!((n, space.reserved()), (2, 0));
}

/// If it has to wait for something else then, it gives the room back.
#[tokio::test]
async fn a_step_waits_without_the_room() {
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(7, 64)], 64, None).await;
    let env = PageEnv::from(fx.stack.clone());
    let space = fx.log.with_state_locked(|log| log.space.clone());
    let mut waits = Waits::new(&env);
    waits.wait(Stop::LogRoom(LOG_ROOM_PER_TASK)).await.unwrap();
    assert_eq!(space.reserved(), LOG_ROOM_PER_TASK);
    waits.wait(Stop::Page(PAGE)).await.unwrap();
    assert_eq!(space.reserved(), 0);
}
