//! Why a plain function could not go on without waiting.
//!
//! Such a function never waits. It says what it needs, and has released its
//! latches by then or leaves that to its caller. The layer around it waits, and
//! calls it again. The design is in `docs/design/synchronous-core.md`.

use std::{
    collections::VecDeque,
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};

use crate::{
    btr::btr0io::BtrIo,
    buf::pool::{BufferPool, FreeFrames, KeptPage, LatchMode},
    innodb::innodb0types::{DbErr, PageId, SpaceId},
    mtr::mtr0mtr::{MtrEnv, MtrLogSink},
    ut::{ut0latch::may_wait_for, ut0sync::yield_now},
};

/// How many pages that it has waited for an operation keeps in the pool.
const MAX_KEPT: usize = 16;

/// How often an operation can wait for frames. One that waits this often needs
/// more pages at the same time than the pool has.
const MAX_FRAME_WAITS: usize = 100;

/// How often an operation gives up its pages because the pool had no frame for
/// another one. Each time it has waited for `BufPoolConfig::alloc_wait`.
const MAX_GIVEN_UP: usize = 3;

/// What an operation has got by waiting.
#[derive(Default)]
pub(crate) struct Kept<'p> {
    /// The last pages. They stay in the pool.
    pages: VecDeque<KeptPage<'p>>,
    n_frame_waits: usize,
    n_given_up: usize,
}

impl<'p> Kept<'p> {
    pub(crate) fn add(&mut self, page: KeptPage<'p>) {
        if self.pages.len() == MAX_KEPT {
            self.pages.pop_front();
        }
        self.pages.push_back(page);
    }

    /// Before a wait for `stop`. Two operations that wait for frames must not
    /// keep pages meanwhile, or they could wait for each other.
    pub(crate) fn before(&mut self, stop: &Stop) -> Result<(), DbErr> {
        if matches!(stop, Stop::Frames(_)) {
            self.pages.clear();
            self.n_frame_waits += 1;
            if self.n_frame_waits > MAX_FRAME_WAITS {
                return Err(DbErr::OutOfMemory);
            }
        }
        Ok(())
    }

    /// Whether to wait once more after the result `r` of a wait. If there was
    /// no frame for a page, several operations can wait for each other's pages.
    /// So this one gives up those that it keeps.
    pub(crate) fn gives_up<T>(&mut self, r: &Result<T, DbErr>) -> bool {
        let again = matches!(r, Err(DbErr::OutOfMemory))
            && !self.pages.is_empty()
            && self.n_given_up < MAX_GIVEN_UP;
        if again {
            self.pages.clear();
            self.n_given_up += 1;
        }
        again
    }
}

/// The result of a wait.
pub(crate) enum Got<'p> {
    /// The next try takes it itself, or needs nothing more.
    Nothing,
    /// It stays in the pool as long as this exists.
    Page(KeptPage<'p>),
    /// They are for the mini-transaction of the next try ([`Mtr::frames`]).
    ///
    /// [`Mtr::frames`]: crate::mtr::mtr0mtr::Mtr::frames
    Frames(FreeFrames<'p>),
}

/// What a plain function needs before it can go on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum Stop {
    /// The page isn't in the pool.
    Page(PageId),
    /// The page is being read, or the insert buffer is being merged into it.
    /// Its latch is free only when that has ended.
    PageInIo(PageId),
    /// Others have latched the page. They may wait with the latch as long as
    /// not all of the engine is plain, so no thread may block for it.
    PageLatch(PageId, LatchMode),
    /// Others still have this page latched, which is about to be created. It is
    /// waited for without a look at what it was, and never read.
    NewPage(PageId),
    /// Others have the latch of the index with this root page, or wait for it.
    IndexLatch(PageId, LatchMode),
    /// This many bytes aren't free in the log files.
    LogRoom(u64),
    /// The files of the tablespace aren't this many pages long. If they can't
    /// grow, the next try finds out and goes on without. With 0, only its size
    /// isn't known yet.
    Grow(SpaceId, u32),
    /// The pool doesn't have this many free frames. They are for all new pages
    /// of the step, which has given back those that it had.
    Frames(usize),
    /// The insert buffer has entries of a dropped index for this page, which is
    /// about to be used again.
    OldEntries(PageId),
    /// The insert buffer has more free pages than it needs.
    IbufExcess,
    /// It has worked for long. The others get their turn before it goes on.
    Turn,
    /// It has failed, and waiting doesn't help.
    Failed(DbErr),
}

impl Stop {
    /// The error of a function that can't stop any more, because everything is
    /// latched that it needs.
    pub(crate) fn unexpected(self) -> DbErr {
        match self {
            Stop::Failed(e) => e,
            stop => {
                debug_assert!(false, "{stop:?} after the first change");
                DbErr::Error
            }
        }
    }
}

/// How an async function runs in a caller that must not wait ([`now`]): what it
/// would wait for is an error, and stands here.
///
/// Such functions are the ones that readers have in common with those who still
/// wait. Once nobody does, they become plain functions, and this goes.
#[derive(Debug, Default)]
pub struct NoWait {
    /// Whether the mini-transaction may not wait.
    pub(crate) is_on: bool,
    stop: Option<Box<Stop>>,
}

impl NoWait {
    /// Notes `stop`, and returns the error that leads to [`now`].
    pub(crate) fn stops(&mut self, stop: Stop) -> DbErr {
        if let Stop::Failed(e) = stop {
            return e;
        }
        self.stop = Some(Box::new(stop));
        DbErr::LockWait
    }
}

/// Runs `f` with `io`, but only as long as it doesn't have to wait.
pub(crate) fn now<IO: BtrIo + ?Sized, T>(
    io: &mut IO,
    f: impl AsyncFnOnce(&mut IO) -> Result<T, DbErr>,
) -> Result<T, Stop> {
    io.no_wait().is_on = true;
    let r = {
        // Tokio's budget would make it wait, too.
        let mut run = pin!(tokio::task::coop::unconstrained(f(io)));
        let mut cx = Context::from_waker(Waker::noop());
        let r = run.as_mut().poll(&mut cx);
        // A test gives others a turn.
        #[cfg(all(test, innodb_shuttle))]
        let r = {
            let mut r = r;
            while r.is_pending() {
                shuttle::thread::yield_now();
                r = run.as_mut().poll(&mut cx);
            }
            r
        };
        debug_assert!(r.is_ready(), "it waits");
        match r {
            Poll::Ready(r) => r,
            Poll::Pending => Err(DbErr::Error),
        }
    };
    let no_wait = io.no_wait();
    no_wait.is_on = false;
    let stop = no_wait.stop.take();
    r.map_err(|e| stop.map_or(Stop::Failed(e), |stop| *stop))
}

impl Stop {
    /// The error of a function that has nothing left to wait for, because its
    /// caller has latched all that it needs.
    pub(crate) fn into_error(self) -> DbErr {
        match self {
            Stop::Failed(e) => e,
            stop => {
                debug_assert!(false, "nobody waits for {stop:?}");
                DbErr::Error
            }
        }
    }
}

impl From<DbErr> for Stop {
    fn from(e: DbErr) -> Self {
        Stop::Failed(e)
    }
}

/// The one place where an operation waits for what a step needs. The callers know
/// what to do if a file can't grow.
pub(super) async fn wait_for_stop<'p, P: BufferPool, L: MtrLogSink>(
    pool: &'p P,
    log: &L,
    env: Option<&MtrEnv>,
    stop: Stop,
) -> Result<Got<'p>, DbErr> {
    may_wait_for("what a step needs");
    let env = || env.ok_or(DbErr::Error);
    match stop {
        Stop::Page(id) | Stop::PageInIo(id) => {
            return pool.keep(id, LatchMode::Shared).await.map(Got::Page);
        }
        // In this mode, or the next try could stop again and again while
        // others only read the page.
        Stop::PageLatch(id, latch) => {
            return pool.keep(id, latch).await.map(Got::Page);
        }
        Stop::NewPage(id) => pool.wait_for_new(id).await?,
        Stop::IndexLatch(root, mode) => {
            env()?.index_latches.wait(root, mode).await;
        }
        // The next try takes it itself.
        Stop::LogRoom(bytes) => drop(log.log_room(pool, bytes).await?),
        Stop::Grow(space, 0) => {
            env()?.fil.acquire(space).await?;
        }
        Stop::Grow(..) => return Err(DbErr::OutOfFileSpace),
        Stop::Frames(n) => return pool.reserve(n).await.map(Got::Frames),
        Stop::OldEntries(page) => {
            let hooks = env()?.ibuf_hooks().ok_or(DbErr::Error)?;
            hooks.page_created(page).await?;
        }
        Stop::IbufExcess => {
            let hooks = env()?.ibuf_hooks().ok_or(DbErr::Error)?;
            hooks.free_excess_pages().await?;
        }
        Stop::Turn => yield_now().await,
        Stop::Failed(e) => return Err(e),
    }
    Ok(Got::Nothing)
}

/// The error of a function that can't have stopped for anything else.
#[cfg(test)]
pub(crate) fn failure(stop: Stop) -> DbErr {
    match stop {
        Stop::Failed(e) => e,
        stop => panic!("it waits for {stop:?}"),
    }
}
