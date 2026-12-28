//! The size of a pool: which descriptors are free, which are out of use, and
//! how that changes while the pool is used (design 3.11).
//!
//! The descriptor table has room for the largest size. A descriptor beyond
//! the current size is *out of use*: it is on no list where anybody looks for
//! a free one. Growing makes such descriptors free. Shrinking evicts pages as
//! usual and *takes* free descriptors until it has enough; only then do they
//! go out of use, all at once. Until then it can give them back.

use std::{ops::RangeInclusive, sync::atomic::Ordering, time::Duration};

#[cfg(not(test))]
use std::time::Instant;
// The clock that a simulation can pause (src/tests/test0sim.rs).
#[cfg(test)]
use tokio::time::Instant;

#[cfg(all(test, innodb_shuttle))]
use super::shuttle_tests;
use super::{
    api::ResizeError,
    backend::{InFlight, Pool, PoolBackend, PoolBase, evict_round},
    core::PoolCore,
    meta::DescId,
};
#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{
    innodb::innodb0types::DbErr,
    ut::ut0sync::{oneshot, select},
};

/// The smallest size that a pool can be given, whatever
/// `BufPoolConfig::min_frames` says. One mini-transaction needs up to about a
/// dozen pages at the same time, and can't go on without them (design 3.11).
pub const MIN_PAGES: usize = 64;

/// The descriptors that hold no page.
#[derive(Debug)]
pub(crate) struct Descriptors {
    /// The next one to use is the last.
    free: Vec<DescId>,
    out_of_use: Vec<DescId>,
    /// How many free descriptors the tasks want that found none.
    wanted: usize,
    shrink: Option<Shrink>,
}

/// A shrink that is running.
#[derive(Debug)]
struct Shrink {
    taken: Vec<DescId>,
    /// How many it needs.
    goal: usize,
    /// It got the last descriptor that became free.
    had_last: bool,
}

impl Descriptors {
    /// `n` free descriptors, and those up to `len` out of use.
    pub(crate) fn new(n: usize, len: usize) -> Self {
        Self {
            // Pop order: descriptor 0 first.
            free: (0..n as DescId).rev().collect(),
            out_of_use: (n as DescId..len as DescId).rev().collect(),
            wanted: 0,
            shrink: None,
        }
    }

    pub(crate) fn n_free(&self) -> usize {
        self.free.len()
    }

    /// How many a running shrink has taken.
    pub(crate) fn n_taken(&self) -> usize {
        self.shrink.as_ref().map_or(0, |s| s.taken.len())
    }

    pub(crate) fn pop(&mut self) -> Option<DescId> {
        self.free.pop()
    }

    /// `b` is free now. A running shrink and the tasks that want a free
    /// descriptor get them in turns, so that neither has to wait for the
    /// other to end.
    pub(crate) fn push(&mut self, core: &PoolCore, b: DescId) {
        let enough = self.free.len() >= self.wanted;
        if let Some(s) = &mut self.shrink
            && s.taken.len() < s.goal
        {
            s.had_last = enough || !s.had_last;
            if s.had_last {
                s.take(core, b);
                return;
            }
        }
        self.free.push(b);
    }

    /// Gives the shrink the free descriptors that nobody else wants. Returns
    /// how many it still needs, `None` if there is no shrink.
    fn take_spare(&mut self, core: &PoolCore) -> Option<usize> {
        let s = self.shrink.as_mut()?;
        while s.taken.len() < s.goal && self.free.len() > self.wanted {
            s.take(core, self.free.pop()?);
        }
        Some(s.goal - s.taken.len())
    }

    /// Ends the shrink without a result. Returns whether there was one.
    fn give_back(&mut self) -> bool {
        let Some(s) = self.shrink.take() else { return false };
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::SHRINK_KEEPS) {
            return true;
        }
        self.free.extend(s.taken);
        true
    }

    /// Asserts that nobody uses the lists, and that with the `used`
    /// descriptors they are all of the table in a pool of `size`. Those out of
    /// use have kept no image.
    pub(crate) fn check_quiescent(
        &self,
        used: usize,
        size: usize,
        core: &PoolCore,
    ) {
        assert!(self.shrink.is_none(), "a shrink is running");
        assert_eq!(self.wanted, 0, "tasks want free descriptors");
        assert_eq!(self.free.len() + used, size, "descriptors leaked");
        assert_eq!(self.out_of_use.len(), core.len() - size, "out of use");
        for &b in &self.out_of_use {
            assert!(!core.zip_kept(b), "desc {b} out of use has an image");
        }
    }
}

impl Shrink {
    fn take(&mut self, core: &PoolCore, b: DescId) {
        // SAFETY: `b` was free, and nobody else can get it now.
        unsafe { core.zip_drop(b) };
        self.taken.push(b);
    }
}

/// Counts in [`Descriptors::wanted`] until it is dropped.
pub(crate) struct Wanted<'a> {
    base: &'a PoolBase,
    n: usize,
}

impl Drop for Wanted<'_> {
    fn drop(&mut self) {
        self.base.descs().1.wanted -= self.n;
    }
}

/// Counts in `free_waiters` until it is dropped.
pub(super) struct Waiting<'a>(&'a PoolCore);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.free_waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Gives back what a shrink has taken, unless it has succeeded.
struct Undo<'a>(Option<&'a PoolBase>);

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        if let Some(base) = self.0 {
            base.cancel_shrink();
        }
    }
}

impl PoolBase {
    /// The number of pages the pool may hold now. `core.len()` is the length
    /// of the descriptor table, the largest size.
    pub(crate) fn size(&self) -> usize {
        self.size.load(Ordering::Relaxed)
    }

    /// Descriptors that hold a page or compressed images.
    pub(crate) fn n_used(&self) -> usize {
        let (_t, d) = self.descs();
        self.size() - d.n_free() - d.n_taken()
    }

    /// The caller wants `n` free descriptors: a shrink leaves them alone.
    pub(crate) fn want(&self, n: usize) -> Wanted<'_> {
        self.descs().1.wanted += n;
        Wanted { base: self, n }
    }

    /// Frees up to `n` descriptors again that a shrink has taken. Returns
    /// whether there were any.
    pub(crate) fn take_back(&self, n: usize) -> bool {
        let (_t, mut d) = self.descs();
        let Descriptors { free, shrink: Some(s), .. } = &mut *d else {
            return false;
        };
        let keep = s.taken.len().saturating_sub(n);
        let before = free.len();
        free.extend(s.taken.drain(keep..));
        free.len() > before
    }

    /// Ends a running shrink, which fails.
    pub(crate) fn cancel_shrink(&self) {
        let was_running = self.descs().1.give_back();
        #[cfg(all(test, innodb_shuttle))]
        let was_running =
            was_running && !bug_is_planted(shuttle_tests::SILENT_RETURN);
        if was_running {
            self.core.notify_free_waiters();
        }
    }

    /// The checks of a resize to `n` pages. Grows the pool at once. Returns
    /// whether a shrink has begun, which the caller has to finish or cancel.
    fn begin_resize(
        &self,
        n: usize,
        limits: RangeInclusive<usize>,
    ) -> Result<bool, ResizeError> {
        let (t, mut d) = self.descs();
        // Whoever sets this then locks the lists to cancel the shrink.
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(ResizeError::ShuttingDown);
        }
        if d.shrink.is_some() {
            return Err(ResizeError::InProgress);
        }
        if !limits.contains(&n) {
            let (min, max) = limits.into_inner();
            return Err(ResizeError::OutOfRange { min, max });
        }
        let size = self.size();
        if n < size {
            let goal = size - n;
            d.shrink =
                Some(Shrink { taken: Vec::new(), goal, had_last: false });
            return Ok(true);
        }
        let left = d.out_of_use.len() - (n - size);
        let new = d.out_of_use.split_off(left);
        d.free.extend(new);
        self.size.store(n, Ordering::Relaxed);
        drop((d, t));
        self.core.notify_free_waiters();
        Ok(false)
    }

    /// Takes what is free for the running shrink, and ends it if that is
    /// enough. Returns how many descriptors are missing.
    fn go_on_shrinking(&self) -> Result<usize, ResizeError> {
        let (_t, mut d) = self.descs();
        let missing = d.take_spare(&self.core);
        let missing = missing.ok_or(ResizeError::ShuttingDown)?;
        if missing == 0
            && let Some(s) = d.shrink.take()
        {
            self.size.fetch_sub(s.goal, Ordering::Relaxed);
            d.out_of_use.extend(s.taken);
        }
        Ok(missing)
    }

    /// Whether [`go_on_shrinking`](Self::go_on_shrinking) has something to
    /// do or to say.
    fn can_go_on_shrinking(&self) -> bool {
        let (_t, d) = self.descs();
        d.shrink
            .as_ref()
            .is_none_or(|s| s.taken.len() == s.goal || d.free.len() > d.wanted)
    }
}

impl<B: PoolBackend> Pool<B> {
    /// Waits until a latch is released or a write has ended, at most for
    /// `wait`. Doesn't wait if `go_on`, called when that can't be missed any
    /// more, says so. The caller keeps `waiting` until it needs nothing any
    /// more. Between two waits, read-ahead would take a frame otherwise.
    pub(super) async fn wait_for_free<'p>(
        &'p self,
        waiting: &mut Option<Waiting<'p>>,
        wait: Duration,
        go_on: impl Fn() -> bool + Send,
    ) {
        let PoolBase { core, rt, .. } = self.base();
        waiting.get_or_insert_with(|| {
            core.free_waiters.fetch_add(1, Ordering::AcqRel);
            Waiting(core)
        });
        let notified = core.free_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !go_on() {
            select! {
                _ = notified => {}
                _ = rt.sleep(wait.min(B::FREE_WAIT)) => {}
            }
        }
    }

    /// [`BufferPool::resize`](super::BufferPool::resize) for a size within
    /// `limits`, whether or not the memory of a page goes back to the system
    /// when it is evicted.
    pub(super) async fn resize_within(
        &self,
        n: usize,
        limits: RangeInclusive<usize>,
    ) -> Result<(), ResizeError> {
        let base = self.base();
        if !base.begin_resize(n, limits)? {
            return Ok(());
        }
        let mut undo = Undo(Some(base));
        let mut waiting = None;
        let mut fewest = usize::MAX;
        let mut deadline = Instant::now();
        loop {
            let missing = base.go_on_shrinking()?;
            if missing == 0 {
                undo.0 = None;
                return Ok(());
            }
            let now = Instant::now();
            if missing < fewest {
                fewest = missing;
                deadline = now + base.cfg.alloc_wait;
            } else if now >= deadline {
                return Err(ResizeError::Busy { missing });
            }
            // Each round takes as many clean pages as it finds
            // (`PoolBackend::evict_batch`). It writes dirty ones only if it
            // finds none.
            if self.evict_in_task().await? == 0 {
                self.wait_for_free(&mut waiting, deadline - now, || {
                    self.inner.has_victim() || base.can_go_on_shrinking()
                })
                .await;
            }
        }
    }

    /// [`evict_round`] in a task of its own, for which a shutdown waits even
    /// if nobody polls the caller any more.
    async fn evict_in_task(&self) -> Result<usize, ResizeError> {
        // The whole shutdown has to pass while a thread is at this step, which
        // hardly happens by chance.
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::SHRINK_GOES_ON) {
            let mut steps = 200;
            while steps > 0 {
                if self.base().shutdown.load(Ordering::SeqCst) {
                    steps -= 1;
                }
                self.base().rt.sleep(Duration::ZERO).await;
            }
        }
        let pool = InFlight::new(&self.inner);
        // The shutdown sets this before it waits for the tasks.
        let ends = self.base().shutdown.load(Ordering::SeqCst);
        #[cfg(all(test, innodb_shuttle))]
        let ends = ends && !bug_is_planted(shuttle_tests::SHRINK_GOES_ON);
        if ends {
            return Err(ResizeError::ShuttingDown);
        }
        let (tx, rx) = oneshot::channel();
        self.base().rt.spawn(Box::pin(async move {
            let r = evict_round(&pool.0, 1, true).await;
            drop(pool);
            let _ = tx.send(r);
        }));
        let r = rx.await.unwrap_or(Err(DbErr::IoError));
        r.map_err(ResizeError::Write)
    }
}
