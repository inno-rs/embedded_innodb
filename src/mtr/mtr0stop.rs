//! Why a plain function could not go on without waiting.
//!
//! Such a function never waits. It says what it needs, and has released its
//! latches by then or leaves that to its caller. The layer around it waits, and
//! calls it again. The design is in `docs/design/synchronous-core.md`.

use std::collections::VecDeque;

use crate::{
    buf::pool::{BufferPool, FreeFrames, KeptPage, LatchMode},
    innodb::innodb0types::{DbErr, PageId, SpaceId},
    mtr::mtr0mtr::{MtrEnv, MtrLogSink},
    ut::ut0sync::yield_now,
};

/// How many pages that it has waited for an operation keeps in the pool.
const MAX_KEPT: usize = 16;

/// How often an operation can give up its pages because the pool has no frame.
/// Others can take the frames before it has read its pages again.
const MAX_GIVEN_UP: usize = 100;

/// After so many times an operation goes in circles: the pool evicts its own
/// pages for the frames that it still needs.
const FEW_GIVEN_UP: usize = 10;

/// What an operation has got by waiting.
#[derive(Default)]
pub(crate) struct Kept<'p> {
    /// The last pages. They stay in the pool.
    pages: VecDeque<KeptPage<'p>>,
    n_given_up: usize,
    /// The last wait was for the shared latch of this page, and nothing has
    /// tried to latch it since.
    pub(super) waited_for: Option<PageId>,
}

impl<'p> Kept<'p> {
    pub(crate) fn add(&mut self, page: KeptPage<'p>) {
        if self.pages.iter().any(|p| p.is_same(&page)) {
            return;
        }
        if self.pages.len() == MAX_KEPT {
            self.pages.pop_front();
        }
        self.pages.push_back(page);
    }

    /// Whether the operation has just waited for the shared latch of `page`.
    /// Then it may pass a waiting writer, but only once: the next time it has to
    /// wait behind that one.
    pub(super) fn has_waited_for(&mut self, page: PageId) -> bool {
        self.waited_for.take_if(|p| *p == page).is_some()
    }

    /// Gives up the pages, because the pool can't evict any other for `stop`.
    /// Returns the frames to wait for then. The operation can have kept pages
    /// that it doesn't need any more. Only if it goes in circles, it waits for
    /// frames for all of them, too. `None` if it has done this too often.
    fn give_up(&mut self, stop: &Stop) -> Option<Stop> {
        if self.n_given_up == MAX_GIVEN_UP {
            return None;
        }
        self.n_given_up += 1;
        let n = if let Stop::Frames(n) = stop { *n } else { 1 };
        let in_circles = self.n_given_up > FEW_GIVEN_UP;
        let n_pages = if in_circles { self.pages.len() } else { 0 };
        self.pages.clear();
        Some(Stop::Frames(n + n_pages))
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

impl From<DbErr> for Stop {
    fn from(e: DbErr) -> Self {
        Stop::Failed(e)
    }
}

/// The one place where an operation waits for what a step needs. The callers know
/// what to do if a file can't grow. `may_wait`: see [`BufferPool::keep`].
pub(super) async fn wait_for_stop<'p, P: BufferPool, L: MtrLogSink>(
    pool: &'p P,
    log: &L,
    env: Option<&MtrEnv>,
    stop: Stop,
    may_wait: bool,
) -> Result<Got<'p>, DbErr> {
    #[cfg(debug_assertions)]
    crate::ut::ut0latch::may_wait_for(&format!("what a step needs, {stop:?}"));
    #[cfg(test)]
    crate::tests::test0event::random_pause().await;
    let env = || env.ok_or(DbErr::Error);
    match stop {
        Stop::Page(id) | Stop::PageInIo(id) => {
            let latch = LatchMode::Shared;
            return pool.keep(id, latch, may_wait).await.map(Got::Page);
        }
        // In this mode, or the next try could stop again and again while
        // others only read the page.
        Stop::PageLatch(id, latch) => {
            return pool.keep(id, latch, may_wait).await.map(Got::Page);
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
        Stop::Frames(n) => {
            return pool.reserve(n, may_wait).await.map(Got::Frames);
        }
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

/// [`wait_for_stop`] for an operation that keeps pages, which gets another one if
/// that was it. Returns the frames for its next try. If the pool can't evict
/// anything, the operation gives up its pages before it waits for a frame, or
/// several could wait for each other's pages.
pub(super) async fn wait_keeping<'p, P: BufferPool, L: MtrLogSink>(
    kept: &mut Kept<'p>,
    pool: &'p P,
    log: &L,
    env: Option<&MtrEnv>,
    mut stop: Stop,
) -> Result<FreeFrames<'p>, DbErr> {
    kept.waited_for = None;
    loop {
        let may_wait = kept.pages.is_empty();
        let r = wait_for_stop(pool, log, env, stop.clone(), may_wait).await;
        if !may_wait
            && matches!(r, Err(DbErr::OutOfMemory))
            && let Some(frames) = kept.give_up(&stop)
        {
            if matches!(stop, Stop::Frames(_)) {
                stop = frames;
            } else {
                drop(wait_for_stop(pool, log, env, frames, true).await?);
            }
            continue;
        }
        match r? {
            Got::Nothing => {}
            Got::Page(page) => {
                kept.add(page);
                if let Stop::PageLatch(id, LatchMode::Shared) = stop {
                    kept.waited_for = Some(id);
                }
            }
            Got::Frames(frames) => return Ok(frames),
        }
        return Ok(FreeFrames::default());
    }
}

/// The error of a function that can't have stopped for anything else.
#[cfg(test)]
pub(crate) fn failure(stop: Stop) -> DbErr {
    match stop {
        Stop::Failed(e) => e,
        stop => panic!("it waits for {stop:?}"),
    }
}
