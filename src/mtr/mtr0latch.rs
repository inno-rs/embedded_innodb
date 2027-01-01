//! The latches of the index trees (`dict_index_t::lock`).
//!
//! Every search takes the latch of its tree shared, so all threads that use
//! an index meet here. If nobody wants it exclusively, taking and releasing
//! it changes one word, and nothing else that others use: no reference count,
//! and no mutex, in which threads would fall asleep. Tokio's `RwLock` locks
//! one at each release.
//!
//! The word and the place to wait are those of the page latches
//! ([`PageWord`], [`ParkingLot`]). A new reader waits behind a waiting writer,
//! as in InnoDB's `rw_lock_t`, and a waiter that is dropped wakes the next one.
//! With a page, it only does so after a while ([`ParkingLot::writers_first`]).

use std::{
    fmt,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    buf::pool::{
        LatchMode,
        park::ParkingLot,
        word::{PageWord, TryLock},
    },
    innodb::innodb0types::PageId,
    mtr::mtr0stop::Stop,
    rem::rem0types::IndexDef,
    ut::{
        ut0hash::IdMap,
        ut0latch::{HeldToken, Latch, enter_latch, note},
    },
};

/// The latch of one tree, on a cache line of its own.
#[derive(Debug)]
#[repr(align(64))]
pub(crate) struct IndexLatch(PageWord);

impl Default for IndexLatch {
    fn default() -> Self {
        // This runs under the mutex of the map. A task of a Shuttle test must
        // not be switched out there: it is a real mutex, and blocks the thread
        // of all tasks.
        IndexLatch(PageWord::unlocked())
    }
}

/// The latches of all trees of an engine, by the root page. None is ever
/// removed: whoever gets the root page of a dropped tree gets its latch, too.
pub struct IndexLatches {
    /// Tells them from those of other engines in the process.
    id: u64,
    map: parking_lot::Mutex<IdMap<PageId, Arc<IndexLatch>>>,
    lot: ParkingLot,
    /// How often the map was asked.
    #[cfg(test)]
    pub(crate) n_found: AtomicU64,
}

impl Default for IndexLatches {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        IndexLatches {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            map: Default::default(),
            // The address of a latch says which bucket it has, and a Shuttle
            // test must not depend on that.
            lot: ParkingLot::writers_first(if cfg!(innodb_shuttle) {
                1
            } else {
                16
            }),
            #[cfg(test)]
            n_found: AtomicU64::new(0),
        }
    }
}

impl IndexLatches {
    /// The latch of the tree of `index`. The descriptor keeps it, so the map
    /// and its mutex are only asked the first time.
    pub(crate) fn of(&self, index: &IndexDef) -> &IndexLatch {
        let root = index.root_page_id();
        #[cfg(test)]
        if is_planted(Plant::IndexLatchForgotten) {
            return self.borrow(&self.find(root));
        }
        #[cfg(test)]
        if is_planted(Plant::OwnIndexLatch) {
            let own = || (self.id, root, Arc::default());
            let latch = index.latch.0.get_or_init(own).2.clone();
            // SAFETY: it is never freed, because this reference stays.
            return unsafe { &*Arc::into_raw(latch) };
        }
        let find = || (self.id, root, self.find(root));
        let (id, of, latch) = index.latch.0.get_or_init(find);
        if (*id, *of) == (self.id, root) {
            self.borrow(latch)
        } else {
            // Of another engine, or the descriptor got another root.
            self.borrow(&self.find(root))
        }
    }

    fn find(&self, root: PageId) -> Arc<IndexLatch> {
        #[cfg(test)]
        self.n_found.fetch_add(1, Ordering::Relaxed);
        self.map.lock().entry(root).or_default().clone()
    }

    /// `latch`, which is one of the map, for as long as the map is there.
    fn borrow(&self, latch: &Arc<IndexLatch>) -> &IndexLatch {
        // SAFETY: the map has a reference to it, too, and keeps it until
        // `self` is dropped.
        unsafe { &*Arc::as_ptr(latch) }
    }

    /// Waits for the latch of the tree of `index`. Now and then it gives way to
    /// other tasks first, even if the latch is free, as Tokio's locks do.
    /// Otherwise a task that searches all the time and finds everything in the
    /// pool would never leave its thread, and one that it has woken could wait
    /// for that thread for ever.
    pub(crate) async fn lock(
        &self,
        index: &IndexDef,
        mode: LatchMode,
    ) -> IndexGuard<'_> {
        tokio::task::coop::consume_budget().await;
        let held = enter_latch(Latch::index(index, mode.is_x()));
        let latch = self.of(index);
        let r = self.lot.latch(&latch.0, mode).await;
        r.expect("the latch of an index is never evicted");
        IndexGuard { latches: self, latch, mode, _held: held }
    }

    /// Waits until the latch of the tree with this root page can be had in
    /// `mode`, for a step that has stopped for it. The caller has no latches.
    pub(crate) async fn wait(&self, root: PageId, mode: LatchMode) {
        tokio::task::coop::consume_budget().await;
        let latch = self.find(root);
        let latch = self.borrow(&latch);
        let r = self.lot.latch(&latch.0, mode).await;
        r.expect("the latch of an index is never evicted");
        let is_x = mode.is_x();
        // Which index it is doesn't matter, because it is given back at once.
        let (id, is_clust) = (u64::MAX, true);
        let _held = note(Latch::Index { id, root, is_clust, is_x });
        drop(IndexGuard { latches: self, latch, mode, _held });
    }

    /// The latch of the tree of `index`, if that takes no waiting. Shared, it
    /// comes after those who wait for it exclusively.
    pub(crate) fn try_lock(
        &self,
        index: &IndexDef,
        mode: LatchMode,
    ) -> Result<IndexGuard<'_>, Stop> {
        let latch = self.of(index);
        let r = match mode {
            LatchMode::Shared => latch.0.try_lock_s(),
            LatchMode::Exclusive => latch.0.try_lock_x(),
        };
        if r != TryLock::Acquired {
            return Err(Stop::IndexLatch(index.root_page_id(), mode));
        }
        let _held = note(Latch::index(index, mode.is_x()));
        Ok(IndexGuard { latches: self, latch, mode, _held })
    }

    /// Checks that nobody has or waits for a latch.
    #[cfg(all(test, innodb_shuttle))]
    pub(super) fn assert_unused(&self) {
        // Not under the mutex, for the reason above.
        let all: Vec<_> = self.map.lock().values().cloned().collect();
        for latch in all {
            let w = latch.0.load();
            assert_eq!(w.state(), crate::buf::pool::word::LockState::Unlocked);
            assert!(!w.waiters() && !w.x_waiting(), "{w:?}");
        }
        assert_eq!(self.lot.waiter_count(), 0);
    }
}

/// A held latch of a tree. Releases it on drop.
pub(crate) struct IndexGuard<'a> {
    latches: &'a IndexLatches,
    latch: &'a IndexLatch,
    mode: LatchMode,
    _held: HeldToken,
}

impl Drop for IndexGuard<'_> {
    fn drop(&mut self) {
        self.latches.lot.release(&self.latch.0, self.mode);
    }
}

/// The latch of an index tree, once somebody has asked for it, with the
/// [`IndexLatches`] and the root page that it belongs to. A clone doesn't take
/// it along, because its owner may give it another root.
#[derive(Default)]
pub struct TreeLatchCell(OnceLock<(u64, PageId, Arc<IndexLatch>)>);

impl Clone for TreeLatchCell {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for TreeLatchCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TreeLatchCell")
    }
}

#[cfg(all(test, not(any(bufpool_loom, innodb_shuttle))))]
mod tests {
    use std::{future::Future, pin::pin, task::Context, task::Waker};

    use super::*;

    fn index(page: u32) -> IndexDef {
        IndexDef { page, ..IndexDef::dummy(true) }
    }

    /// A writer that waits gets the latch before readers that come later, and
    /// if it gives up, they get it.
    #[test]
    fn a_waiting_writer_is_next() {
        for gives_up in [false, true] {
            let (l, i) = (IndexLatches::default(), index(3));
            let mut cx = Context::from_waker(Waker::noop());
            let first = l.try_lock(&i, LatchMode::Shared).unwrap();
            let also = l.try_lock(&i, LatchMode::Shared).unwrap();
            let mut writer = Box::pin(l.lock(&i, LatchMode::Exclusive));
            assert!(writer.as_mut().poll(&mut cx).is_pending());
            assert!(
                l.try_lock(&i, LatchMode::Shared).is_err(),
                "before the writer"
            );
            assert!(l.try_lock(&i, LatchMode::Exclusive).is_err());
            let mut reader = pin!(l.lock(&i, LatchMode::Shared));
            assert!(reader.as_mut().poll(&mut cx).is_pending());
            drop(also);
            assert!(writer.as_mut().poll(&mut cx).is_pending());
            if gives_up {
                drop(writer);
                assert!(reader.as_mut().poll(&mut cx).is_ready());
                continue;
            }
            drop(first);
            assert!(reader.as_mut().poll(&mut cx).is_pending());
            assert!(writer.as_mut().poll(&mut cx).is_ready());
            assert!(reader.as_mut().poll(&mut cx).is_ready());
        }
    }

    /// Whoever takes a free latch again and again gives way to other tasks.
    #[tokio::test]
    async fn a_free_latch_gives_way_to_other_tasks() {
        let (l, i) = (IndexLatches::default(), index(3));
        let other = tokio::spawn(async {});
        for _ in 0..10_000 {
            drop(l.lock(&i, LatchMode::Shared).await);
        }
        assert!(other.is_finished(), "the other task never had its turn");
    }

    /// A descriptor that comes to another engine, or gets another root, has the
    /// latch that belongs there. The first one keeps its own.
    #[test]
    fn a_kept_latch_belongs_to_one_tree() {
        let (a, b) = (IndexLatches::default(), IndexLatches::default());
        let mut i = index(3);
        let held = a.try_lock(&i, LatchMode::Shared).unwrap();
        assert!(std::ptr::eq(held.latch, a.of(&index(3))));
        assert!(std::ptr::eq(b.of(&i), b.of(&index(3))));
        assert!(!std::ptr::eq(b.of(&i), a.of(&i)));
        i.page = 4;
        assert!(std::ptr::eq(a.of(&i), a.of(&index(4))));
        assert!(!std::ptr::eq(a.of(&i), held.latch));
    }
}
