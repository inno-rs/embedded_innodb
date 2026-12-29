//! Guards: AsRef/AsMut, Page<Guard> views, Send/Sync, release on drop,
//! owned ('static) guards, debug checks.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Duration,
};

use tokio::sync::oneshot;

use super::park_tests::{assert_quiescent, resident_core};
use crate::{
    buf::pool::{
        api::LatchMode::{Exclusive as X, Shared as S},
        core::{Latched, PoolCore},
        guard::{CoreOwner, PageReadGuard, PageWriteGuard, PoolRef, RawGuard},
        meta::{F_READ_IN, encode_page_id},
        word::{LockState, TryLock},
    },
    innodb::innodb0types::{PageId, UNIV_PAGE_SIZE},
    page::page0types::Page,
};

struct Owner(Arc<PoolCore>);
impl CoreOwner for Owner {
    fn core(&self) -> &PoolCore {
        &self.0
    }
}

fn pid(n: u32) -> PageId {
    PageId { space_id: 7, page_no: n }
}

async fn read(core: &PoolCore, b: u32) -> PageReadGuard<'_> {
    core.debug_assert_not_held(b);
    core.latch(b, S).await.unwrap();
    PageReadGuard::from_raw(RawGuard::new(
        PoolRef::Borrowed(core),
        b,
        pid(b),
        S,
        Latched::Waited,
    ))
}

async fn write(core: &PoolCore, b: u32) -> PageWriteGuard<'_> {
    core.debug_assert_not_held(b);
    core.latch(b, X).await.unwrap();
    PageWriteGuard::from_raw(RawGuard::new(
        PoolRef::Borrowed(core),
        b,
        pid(b),
        X,
        Latched::Waited,
    ))
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn guards_are_send_and_sync() {
    assert_send_sync::<PageReadGuard<'static>>();
    assert_send_sync::<PageWriteGuard<'static>>();
    assert_send_sync::<crate::buf::pool::PageGuard<'static>>();
}

#[tokio::test]
async fn write_then_read_through_page_views() {
    let core = resident_core(2);
    {
        let mut g = write(&core, 1).await;
        assert_eq!(g.as_ref().len(), UNIV_PAGE_SIZE);
        assert!(!g.is_dirty());
        g.as_mut()[4..8].copy_from_slice(&42u32.to_be_bytes());
        assert!(g.is_dirty());
        assert_eq!(core.word(1).load().state(), LockState::Exclusive);
        g.clear_dirty(); // stands in for note_modification
    }
    assert_eq!(core.word(1).load().state(), LockState::Unlocked);
    assert_eq!(core.word(1).load().version(), 2, "X release bumped v");
    let g = read(&core, 1).await;
    let page = Page::new_checked(g).unwrap();
    assert_eq!(page.page_no(), 42);
    let g = page.into_inner();
    assert_eq!(core.word(1).load().state(), LockState::Shared(1));
    drop(g);
    assert_quiescent(&core);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guard_held_across_await_and_threads() {
    let core = resident_core(1);
    let c2 = core.clone();
    tokio::spawn(async move {
        let g = read(&c2, 0).await;
        for _ in 0..20 {
            tokio::task::yield_now().await; // may resume on another worker
            tokio::time::sleep(Duration::from_micros(10)).await;
            assert_eq!(g.as_ref()[0], 0);
        }
    })
    .await
    .unwrap();
    assert_quiescent(&core);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owned_guard_is_static_and_keeps_pool_alive() {
    let core = resident_core(1);
    let owner: Arc<dyn CoreOwner> = Arc::new(Owner(core.clone()));
    core.latch(0, X).await.unwrap();
    let g: PageWriteGuard<'static> = PageWriteGuard::from_raw(RawGuard::new(
        PoolRef::Owned(owner),
        0,
        pid(0),
        X,
        Latched::Waited,
    ));
    let weak = Arc::downgrade(&core);
    drop(core);
    let h = tokio::spawn(async move {
        let mut g = g;
        g.as_mut()[100] = 9;
        g.clear_dirty();
        g.as_ref()[100]
    });
    assert_eq!(h.await.unwrap(), 9);
    // The owned guard was the last user besides `weak`.
    assert!(weak.upgrade().is_none(), "guard drop released the pool");
}

#[tokio::test]
async fn x_waits_for_s_guard_drop() {
    let core = resident_core(1);
    let g = read(&core, 0).await;
    let fut = write(&core, 0);
    tokio::pin!(fut);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut fut)
            .await
            .is_err()
    );
    drop(g);
    let mut w = fut.await;
    w.as_mut()[0] = 1;
    w.clear_dirty();
    drop(w);
    assert_quiescent(&core);
}

#[cfg(debug_assertions)]
#[tokio::test]
#[should_panic(expected = "without note_modification")]
async fn dirty_guard_without_lsn_is_a_debug_error() {
    let core = resident_core(1);
    let mut g = write(&core, 0).await;
    g.as_mut()[0] = 1;
    drop(g);
}

#[cfg(debug_assertions)]
#[tokio::test]
#[should_panic(expected = "recursive latching is forbidden")]
async fn recursive_s_is_a_debug_error() {
    let core = resident_core(1);
    let core2 = core.clone();
    let r = tokio::spawn(async move {
        let _a = read(&core2, 0).await;
        let _b = read(&core2, 0).await;
    })
    .await;
    if let Err(e) = r {
        std::panic::resume_unwind(e.into_panic());
    }
}

/// A plain function that needs a latch blocks its thread. With other threads
/// the holder goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_thread_gets_the_latch() {
    let core = resident_core(1);
    for (held, wanted) in [(X, X), (X, S), (S, X)] {
        let holder = core.clone();
        let (tell, told) = oneshot::channel();
        let holder = tokio::spawn(async move {
            holder.latch(0, held).await.unwrap();
            tell.send(()).unwrap();
            // Until the other thread waits.
            while holder.lot.waiter_count() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            holder.release(0, held);
        });
        told.await.unwrap();
        let waits = core.clone();
        tokio::task::spawn_blocking(move || {
            assert_eq!(waits.word(0).try_lock_x(), TryLock::Busy);
            waits.latch_blocking(0, wanted).unwrap();
            waits.release(0, wanted);
        })
        .await
        .unwrap();
        holder.await.unwrap();
    }
    assert_quiescent(&core);
}

/// With one thread the holder can't. The test says so instead of hanging.
#[tokio::test]
async fn a_latch_that_would_block_for_ever_is_reported() {
    let core = resident_core(2);
    for b in 0..2 {
        core.meta(b).page_id.store(encode_page_id(pid(b)), Relaxed);
    }
    let latch = |b| {
        let wait = AssertUnwindSafe(|| core.latch_blocking(b, S));
        *catch_unwind(wait).unwrap_err().downcast::<String>().unwrap()
    };
    let (holder, (tell, told)) = (core.clone(), oneshot::channel());
    let holder = tokio::spawn(async move {
        let _g = write(&holder, 1).await;
        tell.send(tokio::task::id()).unwrap();
        std::future::pending::<()>().await;
    });
    let task = told.await.unwrap();
    let why = latch(1);
    if cfg!(debug_assertions) {
        let held = format!("the latch of {}, held by Task({task:?})", pid(1));
        assert!(why.contains(&held), "{why}");
    }
    holder.abort();
    let _ = holder.await;
    // While a page is read, no guard exists.
    core.latch(0, X).await.unwrap();
    core.meta(0).set_flag(F_READ_IN);
    let why = latch(0);
    let held = format!("the latch of {}, held by its read", pid(0));
    assert!(why.contains(&held), "{why}");
    core.release(0, X);
    core.latch_blocking(0, S).unwrap();
    core.release(0, S);
}
